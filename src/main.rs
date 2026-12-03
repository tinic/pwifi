mod emulator;
mod fmp4;
mod proto;
mod radio;
mod radiotap;
mod reasm;
mod rtsp;
mod web;

use clap::{Parser, Subcommand};
use emulator::{
    load_templates_from_pcap, parse_mac, parse_pair_id, synthesize_templates, EmulatorConfig,
    Templates,
};
use fmp4::{
    build_frame_fragment, build_init_segment, frame_duration_90k, strip_start_code, us_to_90k,
};
use radio::{
    discover_wifi_iface, open_raw_socket, run_radio_loop, setup_monitor_ch14, AppState, RadioConfig,
};
use radiotap::{parse_radiotap, read_pcap_records, PcapRecord};
use reasm::{CompletedFrame, Reassembler};

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "pwifi",
    version,
    about = "Single-binary receiver, monitor emulator, recorder, RTSP and web server for VEKOOTO VK7Pro / Mars pWiFi cameras"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the live WiFi receiver, optional monitor emulator, recorder, web UI, and RTSP server.
    Run {
        /// Wireless interface name (auto-detected if omitted).
        #[arg(long)]
        iface: Option<String>,
        /// HTTP / WebSocket / HLS listen port.
        #[arg(long, default_value_t = 80)]
        port: u16,
        /// RTSP/TCP listen port (0 disables RTSP).
        #[arg(long, default_value_t = 8554)]
        rtsp_port: u16,
        /// Persistent data directory (cameras.json, settings.json, recordings/).
        #[arg(long, default_value = "/var/lib/pwifi")]
        data_dir: PathBuf,
        /// Reassembler missing-unit hold timeout in seconds.
        #[arg(long, default_value_t = 0.25)]
        hold: f64,
        /// Recording retention in hours (0 disables continuous disk recording).
        #[arg(long, default_value_t = 24.0)]
        retain_hours: f64,
        /// Recording file rotation interval in seconds.
        #[arg(long, default_value_t = 600)]
        segment_secs: u64,
        /// Enable in-process monitor emulator for a camera: `<addr1>` (with --emulate-pcap / --emulate-pair-id)
        /// or `<addr1>,<pair_id>[,<slot>]`. Repeat for multiple cameras.
        #[arg(long)]
        emulate: Vec<String>,
        /// Pcap containing a linked MR6612 frame for the emulated camera.
        #[arg(long)]
        emulate_pcap: Option<String>,
        /// 4-byte pair ID (hex) to synthesize monitor templates without a pcap.
        #[arg(long)]
        emulate_pair_id: Option<String>,
        /// Camera slot index (0-15) when synthesizing templates.
        #[arg(long, default_value_t = 0)]
        emulate_slot: u8,
        /// Ask the camera for a fresh IDR keyframe in every poll.
        #[arg(long)]
        request_idr: bool,
        /// Leave the 288-bit SACK bitmap zero (matches vendor monitor default).
        #[arg(long)]
        no_sack: bool,
        /// Poll interval in microseconds while linked.
        #[arg(long, default_value_t = 7500)]
        interval_us: u64,
    },
    /// Extract H.265 video (raw Annex-B or fMP4) from a radiotap pcap capture.
    Extract {
        /// Input radiotap pcap file (or `-` for stdin).
        pcap: String,
        /// Output file or directory path (omit to only print stats; `-` for stdout).
        out: Option<String>,
        /// Missing-unit hold timeout in seconds.
        #[arg(long, default_value_t = 0.25)]
        hold: f64,
        /// Write fragmented MP4 (`hvc1`) instead of raw Annex-B H.265.
        #[arg(long)]
        mp4: bool,
        /// List cameras found in the capture with per-camera stats and exit.
        #[arg(long)]
        list: bool,
        /// Extract only the camera matching this hex pair ID (or unique prefix).
        #[arg(long)]
        camera: Option<String>,
    },
    /// Passively listen on ch14 and report heard cameras and vendor monitors.
    Listen {
        /// Wireless interface name (auto-detected if omitted).
        #[arg(long)]
        iface: Option<String>,
        /// Listen duration in seconds.
        #[arg(long, default_value_t = 10.0)]
        seconds: f64,
    },
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let cli = Cli::parse();
    let res = match cli.cmd {
        Command::Run {
            iface,
            port,
            rtsp_port,
            data_dir,
            hold,
            retain_hours,
            segment_secs,
            emulate,
            emulate_pcap,
            emulate_pair_id,
            emulate_slot,
            request_idr,
            no_sack,
            interval_us,
        } => {
            cmd_run(
                iface,
                port,
                rtsp_port,
                data_dir,
                hold,
                retain_hours,
                segment_secs,
                emulate,
                emulate_pcap,
                emulate_pair_id,
                emulate_slot,
                request_idr,
                no_sack,
                interval_us,
            )
            .await
        }
        Command::Extract {
            pcap,
            out,
            hold,
            mp4,
            list,
            camera,
        } => cmd_extract(&pcap, out.as_deref(), hold, mp4, list, camera.as_deref()),
        Command::Listen { iface, seconds } => cmd_listen(iface.as_deref(), seconds),
    };

    if let Err(e) = res {
        eprintln!("pwifi: error: {}", e);
        std::process::exit(1);
    }
}

/// Parse one `--emulate` argument: either `<addr1>,<pair_id>[,<slot>]` or `<addr1>`
/// combined with `--emulate-pcap` / `--emulate-pair-id` / `--emulate-slot`.
fn parse_emulate_spec(
    spec: &str,
    default_pcap: Option<&str>,
    default_pair: Option<&str>,
    default_slot: u8,
) -> Result<Templates, String> {
    let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
    match parts.as_slice() {
        [cam_str] => {
            let cam = parse_mac(cam_str)?;
            if let Some(pcap) = default_pcap {
                load_templates_from_pcap(pcap, cam)
                    .map_err(|e| format!("failed to load emulate pcap '{}': {}", pcap, e))
            } else if let Some(pair_str) = default_pair {
                let pair = parse_pair_id(pair_str)?;
                Ok(synthesize_templates(cam, pair, default_slot))
            } else {
                Err(
                    "--emulate requires `<addr1>,<pair_id>[,<slot>]`, or --emulate-pcap <file>, or --emulate-pair-id <8-hex>"
                        .into(),
                )
            }
        }
        [cam_str, pair_str] => {
            let cam = parse_mac(cam_str)?;
            let pair = parse_pair_id(pair_str)?;
            Ok(synthesize_templates(cam, pair, default_slot))
        }
        [cam_str, pair_str, slot_str] => {
            let cam = parse_mac(cam_str)?;
            let pair = parse_pair_id(pair_str)?;
            let slot: u8 = slot_str
                .parse()
                .map_err(|_| format!("invalid emulate slot '{}'", slot_str))?;
            Ok(synthesize_templates(cam, pair, slot))
        }
        _ => Err(format!(
            "invalid --emulate value '{}' (expected <addr1> or <addr1>,<pair_id>[,<slot>])",
            spec
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    iface: Option<String>,
    port: u16,
    rtsp_port: u16,
    data_dir: PathBuf,
    hold: f64,
    retain_hours: f64,
    segment_secs: u64,
    emulate: Vec<String>,
    emulate_pcap: Option<String>,
    emulate_pair_id: Option<String>,
    emulate_slot: u8,
    request_idr: bool,
    no_sack: bool,
    interval_us: u64,
) -> Result<(), String> {
    let emulate_cfg = EmulatorConfig {
        request_idr,
        sack_on: !no_sack,
        interval_us,
    };
    let mut emulate_targets: Vec<Templates> = Vec::with_capacity(emulate.len());
    for spec in &emulate {
        let tmpl = parse_emulate_spec(
            spec,
            emulate_pcap.as_deref(),
            emulate_pair_id.as_deref(),
            emulate_slot,
        )?;
        emulate_targets.push(tmpl);
    }
    if !emulate_targets.is_empty() {
        eprintln!(
            "pwifi: monitor emulator configured via CLI for {} camera(s) (sack={}, interval={}us)",
            emulate_targets.len(),
            emulate_cfg.sack_on,
            emulate_cfg.interval_us
        );
    }

    let rt_handle = tokio::runtime::Handle::current();
    let state = AppState::new(data_dir, retain_hours, segment_secs, rt_handle);

    for tmpl in &emulate_targets {
        if let Some(ident) = proto::MonitorIdentity::from_poll(&tmpl.linked) {
            state.seed_cli_emulate(ident.pair_id_hex(), ident.addr1_string(), ident.slot);
        }
    }

    let radio_state = Arc::clone(&state);
    let radio_cfg = RadioConfig {
        iface,
        hold,
        emulate_targets,
        emulate_cfg,
    };
    let radio_thread = std::thread::Builder::new()
        .name("pwifi-radio".into())
        .spawn(move || run_radio_loop(radio_state, radio_cfg))
        .map_err(|e| format!("failed to spawn radio thread: {}", e))?;

    let web_state = Arc::clone(&state);
    let web_task = tokio::spawn(async move {
        if let Err(e) = web::serve_web(web_state, port).await {
            eprintln!("pwifi: web server failed: {}", e);
        }
    });

    let rtsp_task = if rtsp_port > 0 {
        let rtsp_state = Arc::clone(&state);
        Some(tokio::spawn(async move {
            if let Err(e) = rtsp::serve_rtsp(rtsp_state, rtsp_port).await {
                eprintln!("pwifi: RTSP server failed: {}", e);
            }
        }))
    } else {
        None
    };

    // Wait for Ctrl-C / SIGTERM
    shutdown_signal().await;
    eprintln!("pwifi: shutting down...");
    state.shutdown.store(true, Ordering::Relaxed);
    web_task.abort();
    if let Some(t) = rtsp_task {
        t.abort();
    }
    let _ = radio_thread.join();
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("sigterm handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

struct CameraExtract {
    pair_id: String,
    vid_pkts: u64,
    reasm: Reassembler,
    frames: Vec<CompletedFrame>,
}

fn extract_by_camera(recs: &[PcapRecord], hold: f64) -> Vec<CameraExtract> {
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut cams: Vec<CameraExtract> = Vec::new();

    for r in recs {
        if proto::VideoPacket::parse(&r.frame).is_none() {
            continue;
        }
        let pair_id = proto::pair_id_hex(&r.frame);
        let idx = match index.get(&pair_id) {
            Some(&i) => i,
            None => {
                let i = cams.len();
                index.insert(pair_id.clone(), i);
                cams.push(CameraExtract {
                    pair_id,
                    vid_pkts: 0,
                    reasm: Reassembler::new(hold),
                    frames: Vec::new(),
                });
                i
            }
        };
        let cam = &mut cams[idx];
        if cam.reasm.add_packet(r.ts, &r.frame, &mut cam.frames) > 0 {
            cam.vid_pkts += 1;
        }
    }
    for cam in &mut cams {
        cam.reasm.close(&mut cam.frames);
    }
    cams
}

fn select_cameras<'a>(
    cams: &'a [CameraExtract],
    filter: Option<&str>,
) -> Result<Vec<&'a CameraExtract>, String> {
    let Some(raw) = filter else {
        return Ok(cams.iter().collect());
    };
    let needle: String = raw
        .chars()
        .filter(|c| *c != ':' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return Err("empty --camera filter".into());
    }
    let matches: Vec<&CameraExtract> = cams
        .iter()
        .filter(|c| c.pair_id.starts_with(&needle))
        .collect();
    match matches.len() {
        1 => Ok(matches),
        0 => {
            let avail: Vec<&str> = cams.iter().map(|c| c.pair_id.as_str()).collect();
            Err(format!(
                "no camera matching '{}' (available: {})",
                raw,
                if avail.is_empty() {
                    "none".into()
                } else {
                    avail.join(", ")
                }
            ))
        }
        _ => {
            let amb: Vec<&str> = matches.iter().map(|c| c.pair_id.as_str()).collect();
            Err(format!(
                "ambiguous --camera prefix '{}' matches: {}",
                raw,
                amb.join(", ")
            ))
        }
    }
}

fn output_path_for_camera(out: &Path, pair_id: &str, idx: usize, as_mp4: bool) -> PathBuf {
    if out.is_dir() {
        let ext = if as_mp4 { "mp4" } else { "h265" };
        return out.join(format!("{}.{}", pair_id, ext));
    }
    if idx == 0 {
        return out.to_path_buf();
    }
    let parent = out.parent().unwrap_or_else(|| Path::new(""));
    let stem = out
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    match out.extension().and_then(|e| e.to_str()) {
        Some(ext) => parent.join(format!("{}-{}.{}", stem, pair_id, ext)),
        None => parent.join(format!("{}-{}", stem, pair_id)),
    }
}

fn write_extracted_frames<W: Write>(
    writer: &mut W,
    frames: &[CompletedFrame],
    as_mp4: bool,
) -> Result<(), String> {
    if as_mp4 {
        let mut init_written = false;
        let mut seq = 1u32;
        let mut last_pts_90k: Option<u64> = None;
        for f in frames {
            if !init_written {
                if !f.is_idr {
                    continue;
                }
                let (init, _) = build_init_segment(
                    strip_start_code(&f.vps),
                    strip_start_code(&f.sps),
                    strip_start_code(&f.pps),
                );
                writer
                    .write_all(&init)
                    .map_err(|e| format!("write init: {}", e))?;
                init_written = true;
            }
            let pts = us_to_90k(f.pts_us);
            let dur = frame_duration_90k(last_pts_90k, pts);
            last_pts_90k = Some(pts);
            let frag = build_frame_fragment(seq, pts, dur, f.is_idr, &f.nalus);
            seq += 1;
            writer
                .write_all(&frag)
                .map_err(|e| format!("write frag: {}", e))?;
        }
    } else {
        for f in frames {
            if f.is_idr {
                writer.write_all(&f.vps).map_err(|e| e.to_string())?;
                writer.write_all(&f.sps).map_err(|e| e.to_string())?;
                writer.write_all(&f.pps).map_err(|e| e.to_string())?;
            }
            writer.write_all(&f.annexb).map_err(|e| e.to_string())?;
        }
    }
    writer.flush().map_err(|e| e.to_string())
}

fn cmd_extract(
    pcap: &str,
    out_path: Option<&str>,
    hold: f64,
    as_mp4: bool,
    list: bool,
    camera: Option<&str>,
) -> Result<(), String> {
    let recs = read_pcap_records(pcap).map_err(|e| format!("read pcap: {}", e))?;
    let cams = extract_by_camera(&recs, hold);

    if list {
        if cams.is_empty() {
            println!("No camera video streams found.");
            return Ok(());
        }
        println!(
            "{:<10} {:>8} {:>7} {:>8} {:>4} {:>10} {:>8} {:>8}",
            "PAIR", "VID_PKTS", "FRAMES", "WRITTEN", "IDR", "INCOMPLETE", "LOST", "RETRANS"
        );
        for c in &cams {
            let st = &c.reasm.stats;
            println!(
                "{:<10} {:>8} {:>7} {:>8} {:>4} {:>10} {:>8} {:>8}",
                c.pair_id,
                c.vid_pkts,
                st.frames,
                st.written,
                st.idr,
                st.broken,
                st.skipped_units,
                st.retrans
            );
        }
        return Ok(());
    }

    if cams.is_empty() {
        return Err("no camera video packets found in capture".into());
    }

    let selected = select_cameras(&cams, camera)?;

    if let Some(path) = out_path {
        if path == "-" {
            let first = selected[0];
            if selected.len() > 1 {
                let others: Vec<&str> = selected[1..].iter().map(|c| c.pair_id.as_str()).collect();
                eprintln!(
                    "pwifi: stdout carries one stream; extracting {} and skipping {} (use --camera <pair_id> to choose)",
                    first.pair_id,
                    others.join(", ")
                );
            }
            let mut writer = BufWriter::new(io::stdout());
            write_extracted_frames(&mut writer, &first.frames, as_mp4)?;
        } else {
            let out_p = Path::new(path);
            for (idx, cam) in selected.iter().enumerate() {
                let target = output_path_for_camera(out_p, &cam.pair_id, idx, as_mp4);
                let mut writer = BufWriter::new(
                    File::create(&target)
                        .map_err(|e| format!("create '{}': {}", target.display(), e))?,
                );
                write_extracted_frames(&mut writer, &cam.frames, as_mp4)?;
                if selected.len() > 1 || out_p.is_dir() {
                    eprintln!("pwifi: wrote {} -> {}", cam.pair_id, target.display());
                }
            }
        }
    }

    let multi = selected.len() > 1;
    for cam in &selected {
        let st = &cam.reasm.stats;
        if multi {
            eprintln!(
                "[{}] {} video packets -> {} frames ({} written, {} IDR, {} incomplete, {} units lost, {} retrans)",
                cam.pair_id,
                cam.vid_pkts,
                st.frames,
                st.written,
                st.idr,
                st.broken,
                st.skipped_units,
                st.retrans
            );
        } else {
            eprintln!(
                "{} video packets -> {} frames ({} written, {} IDR, {} incomplete, {} units lost, {} retrans)",
                cam.vid_pkts, st.frames, st.written, st.idr, st.broken, st.skipped_units, st.retrans
            );
        }
    }
    Ok(())
}

fn cmd_listen(iface_opt: Option<&str>, seconds: f64) -> Result<(), String> {
    let iface = match iface_opt {
        Some(i) => i.to_string(),
        None => discover_wifi_iface().ok_or_else(|| "no usable WiFi interface found".to_string())?,
    };
    setup_monitor_ch14(&iface).map_err(|e| format!("setup {}: {}", iface, e))?;
    let fd = open_raw_socket(&iface).map_err(|e| format!("open socket {}: {}", iface, e))?;
    eprintln!("Listening on {} (ch14) for {:.1}s...", iface, seconds);

    let end = Instant::now() + Duration::from_secs_f64(seconds.max(0.5));
    let mut buf = vec![0u8; 4096];
    let mut seen: HashMap<String, (u64, Vec<i8>)> = HashMap::new();
    let mut cam_status: HashMap<String, proto::CameraStatus> = HashMap::new();
    let mut monitor_image: HashMap<String, proto::ImageSettings> = HashMap::new();
    let mut monitor_ids: HashMap<String, proto::MonitorIdentity> = HashMap::new();

    while Instant::now() < end {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
        if pr <= 0 {
            continue;
        }
        loop {
            let n = unsafe {
                libc::recv(
                    fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                break;
            }
            let Some(rt) = parse_radiotap(&buf[..n as usize]) else {
                continue;
            };
            if rt.is_tx_echo {
                continue;
            }
            let f = rt.frame;
            let tag = if proto::is_camera(f) {
                "CAM"
            } else if proto::is_monitor(f) {
                "MON"
            } else {
                continue;
            };
            let a1 = proto::addr1_string(f);
            let pair = proto::pair_id_hex(f);
            if let Some(cs) = proto::CameraStatus::parse(f) {
                cam_status.insert(pair.clone(), cs);
            }
            if let Some(img) = proto::ImageSettings::from_poll(f) {
                monitor_image.insert(pair.clone(), img);
            }
            if let Some(ident) = proto::MonitorIdentity::from_poll(f) {
                monitor_ids.insert(ident.pair_id_hex(), ident);
            }
            let key = format!("{} addr1={} pair={} len={}", tag, a1, pair, f.len());
            let entry = seen.entry(key).or_insert_with(|| (0, Vec::new()));
            entry.0 += 1;
            if let Some(dbm) = rt.dbm {
                entry.1.push(dbm);
            }
        }
    }

    unsafe {
        libc::close(fd);
    }

    let mut items: Vec<(String, u64, Option<i8>)> = seen
        .into_iter()
        .map(|(k, (cnt, mut rssis))| {
            let med = if rssis.is_empty() {
                None
            } else {
                rssis.sort_unstable();
                Some(rssis[rssis.len() / 2])
            };
            (k, cnt, med)
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1));

    if items.is_empty() {
        println!("No BK7231 or MR6612 frames heard.");
    } else {
        for (k, cnt, med) in items {
            let rssi_str = med
                .map(|m| format!(" rssi={}dBm", m))
                .unwrap_or_default();
            println!("{:6}x {}{}", cnt, k, rssi_str);
        }
    }
    let mut pairs: Vec<_> = cam_status.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    for (pair, cs) in pairs {
        let battery = cs
            .battery_level
            .map(|l| format!("{}/{}", l, proto::BATTERY_LEVEL_MAX))
            .unwrap_or_else(|| "unknown".to_string());
        let rate = proto::tx_rate_name(cs.tx_rate).unwrap_or("unknown");
        let up_s = cs.uptime_us / 1_000_000;
        println!(
            "camera pair={} battery={} solar={} rate=\"{}\" uptime={}m{:02}s firmware={}",
            pair,
            battery,
            if cs.solar { "yes" } else { "no" },
            rate,
            up_s / 60,
            up_s % 60,
            cs.firmware
        );
    }
    let mut pairs: Vec<_> = monitor_image.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    for (pair, img) in pairs {
        println!(
            "monitor -> pair={} brightness={}/{} contrast={}/{} saturation={}/{}",
            pair,
            img.brightness,
            proto::IMAGE_LEVEL_MAX,
            img.contrast,
            proto::IMAGE_LEVEL_MAX,
            img.saturation,
            proto::IMAGE_LEVEL_MAX
        );
    }
    let mut ids: Vec<_> = monitor_ids.into_iter().collect();
    ids.sort_by(|a, b| a.0.cmp(&b.0));
    for (pair, ident) in &ids {
        println!(
            "emulate pair={}: PWIFI_ARGS=\"--emulate {} --emulate-pair-id {} --emulate-slot {}\"",
            pair,
            ident.addr1_string(),
            ident.pair_id_hex(),
            ident.slot
        );
    }
    if ids.len() > 1 {
        let joined: Vec<String> = ids
            .iter()
            .map(|(_, ident)| {
                format!(
                    "--emulate {},{},{}",
                    ident.addr1_string(),
                    ident.pair_id_hex(),
                    ident.slot
                )
            })
            .collect();
        println!("emulate all ({} cameras): PWIFI_ARGS=\"{}\"", ids.len(), joined.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_video_unit_pkt(pair: [u8; 4], unit: u16, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame =
            vec![0u8; proto::DOT11_HDR_LEN + proto::TRANSPORT_HDR_LEN + proto::UNIT_LEN];
        frame[0] = proto::FC_DATA;
        frame[proto::PAIR_ID].copy_from_slice(&pair);
        frame[proto::ADDR3].copy_from_slice(proto::CAMERA_TAG);
        let b = proto::DOT11_HDR_LEN;
        frame[b..b + 2].copy_from_slice(&unit.to_le_bytes());
        frame[b + 2..b + 4].copy_from_slice(b"ir");
        frame[b + 8..b + 10].copy_from_slice(&proto::KIND_VIDEO);

        let u = b + proto::TRANSPORT_HDR_LEN;
        let blk_len = (16 + payload.len()) as u16;
        frame[u..u + 4].copy_from_slice(proto::TAG_DATA);
        frame[u + 4..u + 6].copy_from_slice(&blk_len.to_le_bytes());
        let fh = u + 16;
        frame[fh..fh + 3].copy_from_slice(&proto::FRAME_MAGIC);
        frame[fh + 3] = kind;
        let sz = payload.len() as u32;
        frame[fh + 5] = (sz & 0xff) as u8;
        frame[fh + 6] = ((sz >> 8) & 0xff) as u8;
        frame[fh + 7] = ((sz >> 16) & 0xff) as u8;
        frame[fh + 16..fh + 16 + payload.len()].copy_from_slice(payload);
        frame
    }

    #[test]
    fn extracts_two_interleaved_cameras_independently() {
        let cam_a = [0x11, 0x22, 0x33, 0x44];
        let cam_b = [0x11, 0x22, 0xaa, 0xbb];
        let vps = [0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01];
        let sps = [0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01];
        let pps = [0, 0, 0, 1, 0x44, 0x01, 0xc1, 0x73];
        let idr_a = [0, 0, 0, 1, 0x26, 0x01, 0xaa, 0xaa];
        let idr_b = [0, 0, 0, 1, 0x26, 0x01, 0xbb, 0xbb];

        // Interleave both cameras starting from different unit counters (0 vs 500).
        let recs = vec![
            PcapRecord { ts: 1.00, frame: make_video_unit_pkt(cam_a, 0, 0x33, &vps) },
            PcapRecord { ts: 1.01, frame: make_video_unit_pkt(cam_b, 500, 0x33, &vps) },
            PcapRecord { ts: 1.02, frame: make_video_unit_pkt(cam_a, 1, 0x33, &sps) },
            PcapRecord { ts: 1.03, frame: make_video_unit_pkt(cam_b, 501, 0x33, &sps) },
            PcapRecord { ts: 1.04, frame: make_video_unit_pkt(cam_a, 2, 0x33, &pps) },
            PcapRecord { ts: 1.05, frame: make_video_unit_pkt(cam_b, 502, 0x33, &pps) },
            PcapRecord { ts: 1.06, frame: make_video_unit_pkt(cam_a, 3, proto::FRAME_KIND_KEY, &idr_a) },
            PcapRecord { ts: 1.07, frame: make_video_unit_pkt(cam_b, 503, proto::FRAME_KIND_KEY, &idr_b) },
        ];

        let cams = extract_by_camera(&recs, 0.25);
        assert_eq!(cams.len(), 2);
        assert_eq!(cams[0].pair_id, "11223344");
        assert_eq!(cams[0].frames.len(), 1);
        assert_eq!(cams[0].frames[0].annexb, idr_a);
        assert_eq!(cams[0].reasm.stats.skipped_units, 0);

        assert_eq!(cams[1].pair_id, "1122aabb");
        assert_eq!(cams[1].frames.len(), 1);
        assert_eq!(cams[1].frames[0].annexb, idr_b);
        assert_eq!(cams[1].reasm.stats.skipped_units, 0);

        // Prefix selection: unique match, ambiguous prefix, missing prefix.
        assert_eq!(select_cameras(&cams, Some("1122aa")).unwrap()[0].pair_id, "1122aabb");
        assert!(matches!(select_cameras(&cams, Some("1122")), Err(e) if e.contains("ambiguous")));
        assert!(matches!(select_cameras(&cams, Some("dead")), Err(e) if e.contains("no camera")));
    }

    #[test]
    fn output_paths_for_multi_camera() {
        let base = Path::new("/tmp/video.h265");
        assert_eq!(
            output_path_for_camera(base, "11223344", 0, false),
            PathBuf::from("/tmp/video.h265")
        );
        assert_eq!(
            output_path_for_camera(base, "55667788", 1, false),
            PathBuf::from("/tmp/video-55667788.h265")
        );
    }

    #[test]
    fn parses_single_and_multi_camera_emulate_specs() {
        // Legacy split flags
        let t1 = parse_emulate_spec("11:22:33:44:55:01", None, Some("aabbcc01"), 2).unwrap();
        let id1 = proto::MonitorIdentity::from_poll(&t1.linked).unwrap();
        assert_eq!(id1.addr1_string(), "11:22:33:44:55:01");
        assert_eq!(id1.pair_id_hex(), "aabbcc01");
        assert_eq!(id1.slot, 2);

        // Multi-camera inline form with explicit slot
        let t2 = parse_emulate_spec("11:22:33:44:55:02,aabbcc02,3", None, None, 0).unwrap();
        let id2 = proto::MonitorIdentity::from_poll(&t2.linked).unwrap();
        assert_eq!(id2.addr1_string(), "11:22:33:44:55:02");
        assert_eq!(id2.pair_id_hex(), "aabbcc02");
        assert_eq!(id2.slot, 3);

        // Multi-camera inline form inheriting default slot
        let t3 = parse_emulate_spec("11:22:33:44:55:03,aabbcc03", None, None, 1).unwrap();
        let id3 = proto::MonitorIdentity::from_poll(&t3.linked).unwrap();
        assert_eq!(id3.slot, 1);

        // Missing pair id and pcap should fail
        assert!(parse_emulate_spec("11:22:33:44:55:04", None, None, 0).is_err());
    }
}
