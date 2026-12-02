//! Minimal async RTSP/1.0 TCP-interleaved HEVC (RFC 7798) server.
//!
//! Allows standard clients (`ffplay`, `ffprobe`, VLC, NVR) to play
//! `rtsp://<host>:8554/cam1` with instant cached-GOP startup.

use crate::fmp4::strip_start_code;
use crate::radio::{AppState, LiveFrame};
use base64::Engine as _;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::{timeout, Duration};

const MAX_RTP_PAYLOAD: usize = 1380;

const RTP_HDR_LEN: usize = 12;
/// RTP version 2, no padding, no extension, no CSRCs.
const RTP_V2: u8 = 0x80;
const RTP_MARKER: u8 = 0x80;
/// Dynamic payload type announced for H.265 in the SDP.
const RTP_PT_H265: u8 = 96;
const RTP_SSRC: u32 = 0x7077_6966; // "pwif"

/// RFC 7798 fragmentation unit: NAL type 49, a 3-byte prefix, start/end bits.
const FU_NAL_TYPE: u8 = 49;
const FU_PREFIX_LEN: usize = 3;
const FU_START: u8 = 0x80;
const FU_END: u8 = 0x40;
/// Bits of the 2-byte HEVC NAL header kept in the FU's payload header:
/// forbidden_zero_bit and the top bit of nuh_layer_id.
const NAL_HDR_KEEP: u8 = 0x81;

pub async fn serve_rtsp(state: Arc<AppState>, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("pwifi: RTSP server listening on :{}", port);
    loop {
        let (stream, _addr) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let _ = handle_client(st, stream).await;
        });
    }
}

struct RtspRequest {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
}

async fn read_rtsp_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<RtspRequest>> {
    loop {
        // Discard any interleaved RTCP packets (`$` + 1 byte channel + 2 byte len + payload)
        while !buf.is_empty() && buf[0] == b'$' {
            if buf.len() < 4 {
                break;
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            if buf.len() < 4 + len {
                break;
            }
            buf.drain(..4 + len);
        }

        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_bytes = buf.drain(..pos + 4).collect::<Vec<u8>>();
            let text = String::from_utf8_lossy(&head_bytes);
            let mut lines = text.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let uri = parts.next().unwrap_or("").to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            return Ok(Some(RtspRequest {
                method,
                uri,
                headers,
            }));
        }

        if buf.len() > 16_384 {
            return Ok(None);
        }
        let mut tmp = [0u8; 2048];
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn extract_cam_name(uri: &str) -> String {
    // Handles rtsp://host:8554/cam1, rtsp://host:8554/cam1/trackID=0, /cam1
    let path = if let Some(idx) = uri.find("://") {
        let rest = &uri[idx + 3..];
        rest.find('/').map(|i| &rest[i..]).unwrap_or("/")
    } else {
        uri
    };
    let clean = path.split('?').next().unwrap_or(path).trim_matches('/');
    clean.split('/').next().unwrap_or("").to_string()
}

async fn send_resp(
    stream: &mut TcpStream,
    status: &str,
    cseq: &str,
    extra_headers: &[(&str, String)],
    body: Option<&str>,
) -> std::io::Result<()> {
    let mut out = format!("RTSP/1.0 {}\r\nCSeq: {}\r\n", status, cseq);
    for (k, v) in extra_headers {
        out.push_str(&format!("{}: {}\r\n", k, v));
    }
    if let Some(b) = body {
        out.push_str(&format!("Content-Length: {}\r\n\r\n{}", b.len(), b));
    } else {
        out.push_str("\r\n");
    }
    stream.write_all(out.as_bytes()).await
}

async fn handle_client(state: Arc<AppState>, mut stream: TcpStream) -> std::io::Result<()> {
    let mut rbuf = Vec::with_capacity(2048);
    let session_id = format!("{:08x}", rand_session_id());
    let mut rtp_channel: u8 = 0;
    let mut cam_name = String::new();
    let mut playing = false;

    loop {
        if !playing {
            let req = match timeout(Duration::from_secs(30), read_rtsp_request(&mut stream, &mut rbuf)).await {
                Ok(Ok(Some(r))) => r,
                _ => return Ok(()),
            };
            let cseq = req.headers.get("cseq").cloned().unwrap_or_else(|| "1".into());
            match req.method.as_str() {
                "OPTIONS" => {
                    send_resp(
                        &mut stream,
                        "200 OK",
                        &cseq,
                        &[("Public", "OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN".into())],
                        None,
                    )
                    .await?;
                }
                "DESCRIBE" => {
                    cam_name = extract_cam_name(&req.uri);
                    let Some(hub) = state.get_hub(&cam_name) else {
                        send_resp(&mut stream, "404 Not Found", &cseq, &[], None).await?;
                        continue;
                    };
                    let mut params = hub.sprop_params();
                    if params.is_none() {
                        for _ in 0..20 {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            params = hub.sprop_params();
                            if params.is_some() {
                                break;
                            }
                        }
                    }
                    let Some((vps, sps, pps)) = params else {
                        send_resp(&mut stream, "503 Service Unavailable", &cseq, &[], None).await?;
                        continue;
                    };
                    let b64 = base64::engine::general_purpose::STANDARD;
                    let sdp = format!(
                        "v=0\r\n\
                         o=- 0 0 IN IP4 0.0.0.0\r\n\
                         s={cam}\r\n\
                         c=IN IP4 0.0.0.0\r\n\
                         t=0 0\r\n\
                         m=video 0 RTP/AVP 96\r\n\
                         a=rtpmap:96 H265/90000\r\n\
                         a=fmtp:96 sprop-vps={vps}; sprop-sps={sps}; sprop-pps={pps}\r\n\
                         a=control:trackID=0\r\n",
                        cam = cam_name,
                        vps = b64.encode(&vps),
                        sps = b64.encode(&sps),
                        pps = b64.encode(&pps),
                    );
                    send_resp(
                        &mut stream,
                        "200 OK",
                        &cseq,
                        &[
                            ("Content-Type", "application/sdp".into()),
                            ("Content-Base", format!("{}/", req.uri.trim_end_matches('/'))),
                        ],
                        Some(&sdp),
                    )
                    .await?;
                }
                "SETUP" => {
                    if cam_name.is_empty() {
                        cam_name = extract_cam_name(&req.uri);
                    }
                    let transport = req.headers.get("transport").cloned().unwrap_or_default();
                    if !transport.contains("TCP") {
                        send_resp(
                            &mut stream,
                            "461 Unsupported Transport",
                            &cseq,
                            &[],
                            None,
                        )
                        .await?;
                        continue;
                    }
                    if let Some(idx) = transport.find("interleaved=") {
                        let rest = &transport[idx + 12..];
                        let ch_str = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("0");
                        rtp_channel = ch_str.parse::<u8>().unwrap_or(0);
                    }
                    let reply_tr = format!(
                        "RTP/AVP/TCP;unicast;interleaved={}-{}",
                        rtp_channel,
                        rtp_channel.saturating_add(1)
                    );
                    send_resp(
                        &mut stream,
                        "200 OK",
                        &cseq,
                        &[
                            ("Transport", reply_tr),
                            ("Session", session_id.clone()),
                        ],
                        None,
                    )
                    .await?;
                }
                "PLAY" => {
                    send_resp(
                        &mut stream,
                        "200 OK",
                        &cseq,
                        &[
                            ("Session", session_id.clone()),
                            ("Range", "npt=0.000-".into()),
                        ],
                        None,
                    )
                    .await?;
                    playing = true;
                }
                "TEARDOWN" => {
                    let _ = send_resp(
                        &mut stream,
                        "200 OK",
                        &cseq,
                        &[("Session", session_id.clone())],
                        None,
                    )
                    .await;
                    return Ok(());
                }
                _ => {
                    send_resp(&mut stream, "501 Not Implemented", &cseq, &[], None).await?;
                }
            }
        } else {
            let Some(hub) = state.get_hub(&cam_name) else {
                return Ok(());
            };
            let (_init, gop, mut rx) = hub.subscribe_with_gop();
            let mut seq: u16 = 1;
            let ssrc: u32 = RTP_SSRC;
            let mut last_sent_seq: u32 = 0;

            // Replay cached GOP immediately for instant playback
            for lf in &gop {
                send_hevc_frame_rtp(&mut stream, rtp_channel, ssrc, &mut seq, lf).await?;
                last_sent_seq = lf.seq;
            }

            let mut read_tmp = [0u8; 512];
            loop {
                tokio::select! {
                    recv = rx.recv() => {
                        match recv {
                            Ok(lf) => {
                                if lf.seq == last_sent_seq {
                                    continue;
                                }
                                last_sent_seq = lf.seq;
                                send_hevc_frame_rtp(&mut stream, rtp_channel, ssrc, &mut seq, &lf).await?;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => return Ok(()),
                        }
                    }
                    rd = stream.read(&mut read_tmp) => {
                        match rd {
                            Ok(0) | Err(_) => return Ok(()),
                            Ok(n) => {
                                rbuf.extend_from_slice(&read_tmp[..n]);
                                if rbuf.windows(8).any(|w| w == b"TEARDOWN") {
                                    return Ok(());
                                }
                                // Keep rbuf bounded against RTCP chatter
                                if rbuf.len() > 8192 {
                                    rbuf.clear();
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn send_hevc_frame_rtp(
    stream: &mut TcpStream,
    channel: u8,
    ssrc: u32,
    seq: &mut u16,
    lf: &LiveFrame,
) -> std::io::Result<()> {
    let ts = lf.pts_90k as u32;
    let mut nalus: Vec<&[u8]> = Vec::new();
    if lf.frame.is_idr {
        for ps in [&lf.frame.vps, &lf.frame.sps, &lf.frame.pps] {
            let s = strip_start_code(ps);
            if !s.is_empty() {
                nalus.push(s);
            }
        }
    }
    for n in &lf.frame.nalus {
        let s = strip_start_code(n);
        if !s.is_empty() {
            nalus.push(s);
        }
    }
    if nalus.is_empty() {
        return Ok(());
    }

    let mut out = Vec::with_capacity(4096);
    let last_idx = nalus.len() - 1;

    for (idx, nalu) in nalus.iter().enumerate() {
        let is_last_nalu = idx == last_idx;
        if nalu.len() <= MAX_RTP_PAYLOAD {
            append_rtp_interleaved(&mut out, channel, is_last_nalu, *seq, ts, ssrc, nalu, None);
            *seq = seq.wrapping_add(1);
        } else if nalu.len() > 2 {
            let nal_type = (nalu[0] >> 1) & 0x3f;
            let fu_hdr0 = (nalu[0] & NAL_HDR_KEEP) | (FU_NAL_TYPE << 1);
            let fu_hdr1 = nalu[1];
            let payload = &nalu[2..];
            let chunk_size = MAX_RTP_PAYLOAD - FU_PREFIX_LEN;
            let total_chunks = (payload.len() + chunk_size - 1) / chunk_size;
            for (ci, chunk) in payload.chunks(chunk_size).enumerate() {
                let start_bit = if ci == 0 { FU_START } else { 0 };
                let end_bit = if ci + 1 == total_chunks { FU_END } else { 0 };
                let fu_header = [fu_hdr0, fu_hdr1, start_bit | end_bit | nal_type];
                let marker = is_last_nalu && (ci + 1 == total_chunks);
                append_rtp_interleaved(
                    &mut out,
                    channel,
                    marker,
                    *seq,
                    ts,
                    ssrc,
                    chunk,
                    Some(fu_header),
                );
                *seq = seq.wrapping_add(1);
            }
        }
    }

    stream.write_all(&out).await
}

#[allow(clippy::too_many_arguments)]
fn append_rtp_interleaved(
    out: &mut Vec<u8>,
    channel: u8,
    marker: bool,
    seq: u16,
    ts: u32,
    ssrc: u32,
    payload: &[u8],
    fu_prefix: Option<[u8; FU_PREFIX_LEN]>,
) {
    let rtp_len = RTP_HDR_LEN + fu_prefix.map_or(0, |_| FU_PREFIX_LEN) + payload.len();
    out.push(b'$');
    out.push(channel);
    out.extend_from_slice(&(rtp_len as u16).to_be_bytes());
    out.push(RTP_V2);
    let marker_bit = if marker { RTP_MARKER } else { 0 };
    out.push(marker_bit | RTP_PT_H265);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
    if let Some(fp) = fu_prefix {
        out.extend_from_slice(&fp);
    }
    out.extend_from_slice(payload);
}

fn rand_session_id() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        ^ 0x5a3c_91e7
}
