//! Single-port async HTTP/1.1 + WebSocket (HEVC MSE & on-demand H.264 MSE) + fMP4 HLS server.

use crate::fmp4::build_frame_fragment;
use crate::radio::{
    is_safe_cam_name, is_safe_filename, list_recordings, AppState, CameraHub, LiveFrame,
    SettingsPatch,
};
use base64::Engine as _;
use bytes::Bytes;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio::time::{interval, timeout, Duration};

const STATIC_INDEX: &[u8] = include_bytes!("../pi/web/index.html");
const STATIC_APP_JS: &[u8] = include_bytes!("../pi/web/app.js");
const STATIC_STYLE_CSS: &[u8] = include_bytes!("../pi/web/style.css");
const STATIC_ICON_SVG: &[u8] = include_bytes!("../pi/web/icon.svg");
const STATIC_MANIFEST: &[u8] = include_bytes!("../pi/web/manifest.webmanifest");

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// RFC 6455 frame opcodes and bits.
const WS_FIN: u8 = 0x80;
const WS_OPCODE_MASK: u8 = 0x0f;
const WS_TEXT: u8 = 0x01;
const WS_BINARY: u8 = 0x02;
const WS_CLOSE: u8 = 0x08;
const WS_PING: u8 = 0x09;

struct H264Bridge {
    init: Mutex<Option<Bytes>>,
    last_key_frag: Mutex<Option<Bytes>>,
    tx: broadcast::Sender<Bytes>,
}

type H264Pool = Arc<Mutex<HashMap<String, Arc<H264Bridge>>>>;

pub async fn serve_web(state: Arc<AppState>, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("pwifi: web server listening on :{}", port);
    let h264_pool: H264Pool = Arc::new(Mutex::new(HashMap::new()));

    loop {
        let (stream, _addr) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let st = Arc::clone(&state);
        let pool = Arc::clone(&h264_pool);
        tokio::spawn(async move {
            let _ = handle_http(st, pool, stream).await;
        });
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                16,
            ) {
                out.push(v);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        } else {
            map.insert(percent_decode(pair), String::new());
        }
    }
    map
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 32_768 {
            return Ok(None);
        }
        let n = match timeout(Duration::from_secs(15), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => return Ok(None),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
        };
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/");
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let path = percent_decode(raw_path);
    let query = parse_query(raw_query);

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
        .min(65_536);

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = match timeout(Duration::from_secs(10), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
        };
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        status,
        content_type,
        body.len()
    );
    for (k, v) in extra {
        hdr.push_str(&format!("{}: {}\r\n", k, v));
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    Ok(())
}

async fn handle_http(
    state: Arc<AppState>,
    h264_pool: H264Pool,
    mut stream: TcpStream,
) -> std::io::Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    // WebSocket endpoints: /ws/<cam> and /ws/<cam>_h264
    if req.method == "GET" && req.path.starts_with("/ws/") {
        let target = &req.path[4..];
        let is_ws = req
            .headers
            .get("upgrade")
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);
        let Some(ws_key) = req.headers.get("sec-websocket-key").cloned() else {
            return write_response(&mut stream, "400 Bad Request", "text/plain", &[], b"Missing Sec-WebSocket-Key").await;
        };
        if !is_ws {
            return write_response(&mut stream, "426 Upgrade Required", "text/plain", &[], b"WebSocket required").await;
        }
        if let Some(cam) = target.strip_suffix("_h264") {
            return handle_ws_h264(state, h264_pool, stream, cam, &ws_key).await;
        }
        return handle_ws_hevc(state, stream, target, &ws_key).await;
    }

    // HLS endpoints: /hls/<cam>/{index.m3u8, init.mp4, seg_<n>.m4s}
    if req.method == "GET" && req.path.starts_with("/hls/") {
        return handle_hls(state, &mut stream, &req.path[5..]).await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[("Cache-Control", "no-store")],
                STATIC_INDEX,
            )
            .await
        }
        ("GET", "/app.js") => {
            write_response(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[("Cache-Control", "no-store")],
                STATIC_APP_JS,
            )
            .await
        }
        ("GET", "/style.css") => {
            write_response(
                &mut stream,
                "200 OK",
                "text/css; charset=utf-8",
                &[("Cache-Control", "no-store")],
                STATIC_STYLE_CSS,
            )
            .await
        }
        ("GET", "/icon.svg") => {
            write_response(&mut stream, "200 OK", "image/svg+xml", &[], STATIC_ICON_SVG).await
        }
        ("GET", "/manifest.webmanifest") => {
            write_response(
                &mut stream,
                "200 OK",
                "application/manifest+json",
                &[],
                STATIC_MANIFEST,
            )
            .await
        }
        ("GET", "/api/status") => {
            let snap = state.status_snapshot();
            let json = serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[("Cache-Control", "no-store")],
                &json,
            )
            .await
        }
        ("POST", "/api/settings") => {
            match serde_json::from_slice::<SettingsPatch>(&req.body) {
                Ok(p) if is_safe_cam_name(&p.cam) => {
                    let _ = state.update_camera_settings(p);
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        b"{\"ok\":true}",
                    )
                    .await
                }
                _ => {
                    write_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[],
                        b"{\"error\":\"invalid settings payload\"}",
                    )
                    .await
                }
            }
        }
        ("GET", "/api/recordings") => {
            let cam = req.query.get("cam").map(|s| s.as_str()).unwrap_or("");
            let recs = list_recordings(&state.data_dir, cam);
            let json = serde_json::to_vec(&recs).unwrap_or_else(|_| b"[]".to_vec());
            write_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[("Cache-Control", "no-store")],
                &json,
            )
            .await
        }
        ("POST", "/api/recordings/clear") | ("DELETE", "/api/recordings") => {
            #[derive(serde::Deserialize, Default)]
            struct ClearReq {
                cam: Option<String>,
            }
            let body_cam = if !req.body.is_empty() {
                serde_json::from_slice::<ClearReq>(&req.body)
                    .ok()
                    .and_then(|r| r.cam)
            } else {
                None
            };
            let cam_raw = req
                .query
                .get("cam")
                .cloned()
                .or(body_cam)
                .unwrap_or_default();
            let cam_opt = if cam_raw.is_empty() || cam_raw == "all" {
                None
            } else {
                Some(cam_raw.as_str())
            };
            match state.clear_recordings(cam_opt) {
                Ok((deleted, freed_bytes)) => {
                    let body = format!(
                        "{{\"ok\":true,\"deleted\":{},\"freed_bytes\":{}}}",
                        deleted, freed_bytes
                    );
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await
                }
                Err(e) => {
                    let body = format!("{{\"error\":\"{}\"}}", e);
                    write_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await
                }
            }
        }
        ("GET", "/api/recording") => handle_recording_file(&state, &mut stream, &req).await,
        ("DELETE", "/api/recording") => {
            let cam = req.query.get("cam").map(|s| s.as_str()).unwrap_or("");
            let file = req.query.get("file").map(|s| s.as_str()).unwrap_or("");
            match state.delete_recording(cam, file) {
                Ok(freed_bytes) => {
                    let body = format!(
                        "{{\"ok\":true,\"deleted\":1,\"freed_bytes\":{}}}",
                        freed_bytes
                    );
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    write_response(
                        &mut stream,
                        "404 Not Found",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        b"{\"error\":\"recording not found\"}",
                    )
                    .await
                }
                Err(e) => {
                    let body = format!("{{\"error\":\"{}\"}}", e);
                    write_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        body.as_bytes(),
                    )
                    .await
                }
            }
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", &[], b"Not Found").await,
    }
}

async fn handle_recording_file(
    state: &AppState,
    stream: &mut TcpStream,
    req: &HttpRequest,
) -> std::io::Result<()> {
    let cam = req.query.get("cam").map(|s| s.as_str()).unwrap_or("");
    let file_name = req.query.get("file").map(|s| s.as_str()).unwrap_or("");
    if !is_safe_cam_name(cam) || !is_safe_filename(file_name) {
        return write_response(stream, "400 Bad Request", "text/plain", &[], b"Invalid recording parameters").await;
    }
    let path = state.data_dir.join("recordings").join(cam).join(file_name);
    let Ok(mut f) = File::open(&path).await else {
        return write_response(stream, "404 Not Found", "text/plain", &[], b"Recording not found").await;
    };
    let Ok(meta) = f.metadata().await else {
        return write_response(stream, "404 Not Found", "text/plain", &[], b"Recording not found").await;
    };
    let total = meta.len();
    let download = req.query.get("download").map(|s| s == "1").unwrap_or(false);

    let (start, end, partial) = if let Some(rng) = req.headers.get("range") {
        parse_byte_range(rng, total)
    } else {
        (0, total.saturating_sub(1), false)
    };

    if total == 0 || start > end || end >= total {
        return write_response(
            stream,
            "416 Range Not Satisfiable",
            "text/plain",
            &[("Content-Range", &format!("bytes */{}", total))],
            b"",
        )
        .await;
    }

    let length = end - start + 1;
    let status = if partial { "206 Partial Content" } else { "200 OK" };
    let mut hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n",
        status, length
    );
    if partial {
        hdr.push_str(&format!("Content-Range: bytes {}-{}/{}\r\n", start, end, total));
    }
    if download {
        hdr.push_str(&format!(
            "Content-Disposition: attachment; filename=\"{}_{}\"\r\n",
            cam, file_name
        ));
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;

    f.seek(SeekFrom::Start(start)).await?;
    let mut remaining = length;
    let mut buf = vec![0u8; 65_536];
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = f.read(&mut buf[..to_read]).await?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n]).await?;
        remaining -= n as u64;
    }
    Ok(())
}

fn parse_byte_range(hdr: &str, total: u64) -> (u64, u64, bool) {
    let Some(spec) = hdr.strip_prefix("bytes=") else {
        return (0, total.saturating_sub(1), false);
    };
    let part = spec.split(',').next().unwrap_or("");
    let Some((a, b)) = part.split_once('-') else {
        return (0, total.saturating_sub(1), false);
    };
    if a.is_empty() {
        let suffix: u64 = b.parse().unwrap_or(0);
        let start = total.saturating_sub(suffix);
        return (start, total.saturating_sub(1), true);
    }
    let start: u64 = a.parse().unwrap_or(0);
    let end: u64 = if b.is_empty() {
        total.saturating_sub(1)
    } else {
        b.parse().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
    };
    (start, end, true)
}

async fn handle_hls(
    state: Arc<AppState>,
    stream: &mut TcpStream,
    rest: &str,
) -> std::io::Result<()> {
    let Some((cam, item)) = rest.split_once('/') else {
        return write_response(stream, "404 Not Found", "text/plain", &[], b"Not Found").await;
    };
    let Some(hub) = state.get_hub(cam) else {
        return write_response(stream, "404 Not Found", "text/plain", &[], b"Unknown camera").await;
    };
    let (init, segs) = hub.hls_snapshot();

    if item == "init.mp4" {
        return match init {
            Some(b) => write_response(stream, "200 OK", "video/mp4", &[], &b).await,
            None => write_response(stream, "503 Service Unavailable", "text/plain", &[], b"No stream yet").await,
        };
    }

    if item == "index.m3u8" {
        if init.is_none() || segs.is_empty() {
            return write_response(
                stream,
                "503 Service Unavailable",
                "text/plain",
                &[("Cache-Control", "no-store")],
                b"Waiting for stream",
            )
            .await;
        }
        // Start from the most recent independent (IDR) segment if available so Safari decodes cleanly
        let start_idx = segs
            .iter()
            .rposition(|s| s.is_independent)
            .unwrap_or(0);
        let window = &segs[start_idx..];
        let max_dur = window
            .iter()
            .map(|s| s.duration_secs.ceil() as u64)
            .max()
            .unwrap_or(2)
            .max(1);
        let mut m3u8 = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-MAP:URI=\"init.mp4\"\n",
            max_dur, window[0].seq
        );
        for s in window {
            m3u8.push_str(&format!("#EXTINF:{:.3},\nseg_{}.m4s\n", s.duration_secs, s.seq));
        }
        return write_response(
            stream,
            "200 OK",
            "application/vnd.apple.mpegurl",
            &[("Cache-Control", "no-store")],
            m3u8.as_bytes(),
        )
        .await;
    }

    if let Some(seq_str) = item.strip_prefix("seg_").and_then(|s| s.strip_suffix(".m4s")) {
        if let Ok(seq) = seq_str.parse::<u64>() {
            if let Some(seg) = segs.iter().find(|s| s.seq == seq) {
                return write_response(
                    stream,
                    "200 OK",
                    "video/iso.segment",
                    &[("Cache-Control", "no-store")],
                    &seg.data,
                )
                .await;
            }
        }
    }

    write_response(stream, "404 Not Found", "text/plain", &[], b"Segment not found").await
}

// ---------------------------------------------------------------- WebSocket framing

async fn ws_accept(stream: &mut TcpStream, key: &str) -> std::io::Result<()> {
    let mut hasher = Sha1::new();
    hasher.update(key.as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let accept = base64::engine::general_purpose::STANDARD.encode(hasher.finalize());
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept
    );
    stream.write_all(resp.as_bytes()).await
}

async fn ws_send(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = Vec::with_capacity(10);
    hdr.push(WS_FIN | (opcode & WS_OPCODE_MASK));
    let len = payload.len();
    if len < 126 {
        hdr.push(len as u8);
    } else if len <= 65535 {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&hdr).await?;
    if !payload.is_empty() {
        stream.write_all(payload).await?;
    }
    Ok(())
}

async fn handle_ws_hevc(
    state: Arc<AppState>,
    mut stream: TcpStream,
    cam: &str,
    ws_key: &str,
) -> std::io::Result<()> {
    let Some(hub) = state.get_hub(cam) else {
        return write_response(&mut stream, "404 Not Found", "text/plain", &[], b"Unknown camera").await;
    };
    ws_accept(&mut stream, ws_key).await?;

    let (init_opt, gop, mut rx) = hub.subscribe_with_gop();
    let codec_str = {
        let g = hub.inner.read().unwrap();
        g.sps_info
            .as_ref()
            .map(|i| i.codec_string())
            .unwrap_or_else(|| "hvc1.1.6.L93.B0".into())
    };
    let meta = format!("{{\"codec\":\"{}\"}}", codec_str);
    ws_send(&mut stream, WS_TEXT, meta.as_bytes()).await?;

    let mut base_pts_90k: Option<u64> = None;
    let mut out_seq: u32 = 1;
    let mut last_sent_seq: u32 = 0;
    let mut sent_init = false;

    if let Some(init) = init_opt {
        ws_send(&mut stream, WS_BINARY, &init).await?;
        sent_init = true;
        if !gop.is_empty() {
            let mut gop_blob = Vec::with_capacity(gop.len() * 4096);
            for lf in &gop {
                let bpts = *base_pts_90k.get_or_insert(lf.pts_90k);
                let rel = lf.pts_90k.saturating_sub(bpts);
                let frag = build_frame_fragment(
                    out_seq,
                    rel,
                    lf.duration_90k,
                    lf.frame.is_idr,
                    &lf.frame.nalus,
                );
                out_seq = out_seq.wrapping_add(1).max(1);
                last_sent_seq = lf.seq;
                gop_blob.extend_from_slice(&frag);
            }
            if !gop_blob.is_empty() {
                ws_send(&mut stream, WS_BINARY, &gop_blob).await?;
            }
        }
    }

    let mut ping_iv = interval(Duration::from_secs(15));
    let mut rbuf = [0u8; 256];

    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(lf) => {
                        if lf.seq == last_sent_seq {
                            continue;
                        }
                        if !sent_init {
                            if !lf.frame.is_idr {
                                continue;
                            }
                            let init = { hub.inner.read().unwrap().init_segment.clone() };
                            if let Some(ib) = init {
                                ws_send(&mut stream, WS_BINARY, &ib).await?;
                                sent_init = true;
                            } else {
                                continue;
                            }
                        }
                        let bpts = *base_pts_90k.get_or_insert(lf.pts_90k);
                        let rel = lf.pts_90k.saturating_sub(bpts);
                        let frag = build_frame_fragment(
                            out_seq,
                            rel,
                            lf.duration_90k,
                            lf.frame.is_idr,
                            &lf.frame.nalus,
                        );
                        out_seq = out_seq.wrapping_add(1).max(1);
                        last_sent_seq = lf.seq;
                        ws_send(&mut stream, WS_BINARY, &frag).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = ping_iv.tick() => {
                ws_send(&mut stream, WS_PING, &[]).await?;
            }
            rd = stream.read(&mut rbuf) => {
                match rd {
                    Ok(0) | Err(_) => return Ok(()),
                    Ok(n) => {
                        if n >= 2 && (rbuf[0] & WS_OPCODE_MASK) == WS_CLOSE {
                            let _ = ws_send(&mut stream, WS_CLOSE, &[]).await;
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- On-demand H.264 transcoder

async fn handle_ws_h264(
    state: Arc<AppState>,
    pool: H264Pool,
    mut stream: TcpStream,
    cam: &str,
    ws_key: &str,
) -> std::io::Result<()> {
    let Some(hub) = state.get_hub(cam) else {
        return write_response(&mut stream, "404 Not Found", "text/plain", &[], b"Unknown camera").await;
    };
    ws_accept(&mut stream, ws_key).await?;

    let bridge = get_or_spawn_h264_bridge(pool, hub);
    let mut rx = bridge.tx.subscribe();

    ws_send(&mut stream, WS_TEXT, br#"{"codec":"avc1.42E01F"}"#).await?;

    let init_opt = bridge.init.lock().unwrap().clone();
    let key_opt = bridge.last_key_frag.lock().unwrap().clone();
    let mut sent_init = false;
    if let Some(init) = init_opt {
        ws_send(&mut stream, WS_BINARY, &init).await?;
        sent_init = true;
        if let Some(kf) = key_opt {
            ws_send(&mut stream, WS_BINARY, &kf).await?;
        }
    }

    let mut ping_iv = interval(Duration::from_secs(15));
    let mut rbuf = [0u8; 256];

    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(chunk) => {
                        if !sent_init {
                            let init_now = { bridge.init.lock().unwrap().clone() };
                            if let Some(init) = init_now {
                                ws_send(&mut stream, WS_BINARY, &init).await?;
                                sent_init = true;
                            } else {
                                continue;
                            }
                        }
                        ws_send(&mut stream, WS_BINARY, &chunk).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = ping_iv.tick() => {
                ws_send(&mut stream, WS_PING, &[]).await?;
            }
            rd = stream.read(&mut rbuf) => {
                match rd {
                    Ok(0) | Err(_) => return Ok(()),
                    Ok(n) => {
                        if n >= 2 && (rbuf[0] & WS_OPCODE_MASK) == WS_CLOSE {
                            let _ = ws_send(&mut stream, WS_CLOSE, &[]).await;
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

fn get_or_spawn_h264_bridge(pool: H264Pool, hub: Arc<CameraHub>) -> Arc<H264Bridge> {
    let mut map = pool.lock().unwrap();
    if let Some(b) = map.get(&hub.name) {
        return Arc::clone(b);
    }
    let (tx, _) = broadcast::channel(128);
    let bridge = Arc::new(H264Bridge {
        init: Mutex::new(None),
        last_key_frag: Mutex::new(None),
        tx,
    });
    map.insert(hub.name.clone(), Arc::clone(&bridge));
    let pool_cleanup = Arc::clone(&pool);
    let cam_name = hub.name.clone();
    let bridge_task = Arc::clone(&bridge);

    tokio::spawn(async move {
        run_h264_transcoder(hub, bridge_task).await;
        pool_cleanup.lock().unwrap().remove(&cam_name);
    });

    bridge
}

async fn write_annexb_frame(stdin: &mut tokio::process::ChildStdin, lf: &LiveFrame) -> std::io::Result<()> {
    if lf.frame.is_idr {
        stdin.write_all(&lf.frame.vps).await?;
        stdin.write_all(&lf.frame.sps).await?;
        stdin.write_all(&lf.frame.pps).await?;
    }
    stdin.write_all(&lf.frame.annexb).await
}

async fn run_h264_transcoder(hub: Arc<CameraHub>, bridge: Arc<H264Bridge>) {
    eprintln!("pwifi: starting on-demand H.264 transcoder for {}", hub.name);
    let Ok(mut child) = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-f",
            "hevc",
            "-i",
            "pipe:0",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-profile:v",
            "baseline",
            "-level",
            "3.1",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "30",
            "-keyint_min",
            "30",
            "-f",
            "mp4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof+omit_tfhd_offset",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        eprintln!("pwifi: failed to spawn ffmpeg for H.264 fallback");
        return;
    };

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    // Writer task: feed cached GOP then live frames into ffmpeg stdin until idle
    let bridge_in = Arc::clone(&bridge);
    let writer = tokio::spawn(async move {
        let (_init, gop, mut rx) = hub.subscribe_with_gop();
        let mut last_seq = 0u32;
        for lf in &gop {
            if write_annexb_frame(&mut stdin, lf).await.is_err() {
                return;
            }
            last_seq = lf.seq;
        }
        let mut idle_since: Option<tokio::time::Instant> = None;
        loop {
            if bridge_in.tx.receiver_count() == 0 {
                let start = *idle_since.get_or_insert_with(tokio::time::Instant::now);
                if start.elapsed() > Duration::from_secs(10) {
                    return;
                }
            } else {
                idle_since = None;
            }
            match timeout(Duration::from_secs(1), rx.recv()).await {
                Ok(Ok(lf)) => {
                    if lf.seq == last_seq {
                        continue;
                    }
                    last_seq = lf.seq;
                    if write_annexb_frame(&mut stdin, &lf).await.is_err() {
                        return;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => return,
                Err(_) => continue,
            }
        }
    });

    // Reader loop: parse ISO BMFF boxes from ffmpeg stdout (ftyp+moov, then moof+mdat pairs)
    let mut init_buf = Vec::new();
    let mut pending_moof: Option<Vec<u8>> = None;
    let mut hdr = [0u8; 8];
    loop {
        if stdout.read_exact(&mut hdr).await.is_err() {
            break;
        }
        let sz = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        if sz < 8 || sz > 16 * 1024 * 1024 {
            break;
        }
        let mut box_bytes = vec![0u8; sz];
        box_bytes[..8].copy_from_slice(&hdr);
        if stdout.read_exact(&mut box_bytes[8..]).await.is_err() {
            break;
        }
        match &hdr[4..8] {
            b"ftyp" => {
                init_buf.clear();
                init_buf.extend_from_slice(&box_bytes);
            }
            b"moov" => {
                init_buf.extend_from_slice(&box_bytes);
                *bridge.init.lock().unwrap() = Some(Bytes::from(init_buf.clone()));
            }
            b"moof" => {
                pending_moof = Some(box_bytes);
            }
            b"mdat" => {
                if let Some(mut frag) = pending_moof.take() {
                    frag.extend_from_slice(&box_bytes);
                    let b = Bytes::from(frag);
                    *bridge.last_key_frag.lock().unwrap() = Some(b.clone());
                    let _ = bridge.tx.send(b);
                }
            }
            _ => {}
        }
    }

    writer.abort();
    let _ = child.kill().await;
    eprintln!("pwifi: stopped on-demand H.264 transcoder");
}
