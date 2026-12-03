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
};
use fmp4::{
    build_frame_fragment, build_init_segment, frame_duration_90k, strip_start_code, us_to_90k,
};
use radio::{
    discover_mt7601u, open_raw_socket, run_radio_loop, setup_monitor_ch14, AppState, RadioConfig,
};
use radiotap::{parse_radiotap, read_pcap_records};
use reasm::Reassembler;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "pwifi",
    version,
    about = "Single-binary receiver, monitor emulator, recorder, RTSP and web server for VEKOOTO VK7Pro / Mars pWiFi cameras (MT7601U)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the live MT7601U receiver, optional monitor emulator, recorder, web UI, and RTSP server.
    Run {
        /// MT7601U wireless interface name (auto-detected if omitted).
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
        /// Enable in-process monitor emulator targeting this camera addr1 (e.g. aa:bb:cc:dd:ee:ff).
        #[arg(long)]
        emulate: Option<String>,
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
        /// Output file path (omit to only print stats; `-` for stdout).
        out: Option<String>,
        /// Missing-unit hold timeout in seconds.
        #[arg(long, default_value_t = 0.25)]
        hold: f64,
        /// Write fragmented MP4 (`hvc1`) instead of raw Annex-B H.265.
        #[arg(long)]
        mp4: bool,
    },
    /// Passively listen on MT7601U ch14 and report heard cameras and vendor monitors.
    Listen {
        /// MT7601U wireless interface name (auto-detected if omitted).
        #[arg(long)]
        iface: Option<String>,
        /// Listen duration in seconds.
        #[arg(long, default_value_t = 10.0)]
        seconds: f64,
    },
}

#[tokio::main]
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
        } => cmd_extract(&pcap, out.as_deref(), hold, mp4),
        Command::Listen { iface, seconds } => cmd_listen(iface.as_deref(), seconds),
    };

    if let Err(e) = res {
        eprintln!("pwifi: error: {}", e);
        std::process::exit(1);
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
    emulate: Option<String>,
    emulate_pcap: Option<String>,
    emulate_pair_id: Option<String>,
    emulate_slot: u8,
    request_idr: bool,
    no_sack: bool,
    interval_us: u64,
) -> Result<(), String> {
    let emulate_cfg = if let Some(cam_str) = emulate {
        let cam = parse_mac(&cam_str)?;
        let templates = if let Some(pcap) = emulate_pcap {
            load_templates_from_pcap(&pcap, cam)
                .map_err(|e| format!("failed to load emulate pcap '{}': {}", pcap, e))?
        } else if let Some(pair_str) = emulate_pair_id {
            let pair = parse_pair_id(&pair_str)?;
            synthesize_templates(cam, pair, emulate_slot)
        } else {
            return Err(
                "--emulate requires either --emulate-pcap <file> or --emulate-pair-id <8-hex>"
                    .into(),
            );
        };
        let cfg = EmulatorConfig {
            request_idr,
            sack_on: !no_sack,
            interval_us,
        };
        eprintln!(
            "pwifi: monitor emulator enabled for {} (sack={}, interval={}us)",
            cam_str, cfg.sack_on, cfg.interval_us
        );
        Some((templates, cfg))
    } else {
        None
    };

    let rt_handle = tokio::runtime::Handle::current();
    let state = AppState::new(data_dir, retain_hours, segment_secs, rt_handle);

    let radio_state = Arc::clone(&state);
    let radio_cfg = RadioConfig {
        iface,
        hold,
        emulate: emulate_cfg,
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

fn cmd_extract(pcap: &str, out_path: Option<&str>, hold: f64, as_mp4: bool) -> Result<(), String> {
    let recs = read_pcap_records(pcap).map_err(|e| format!("read pcap: {}", e))?;
    let mut reasm = Reassembler::new(hold);
    let mut frames = Vec::new();
    let mut vid_pkts = 0u64;

    for r in &recs {
        if reasm.add_packet(r.ts, &r.frame, &mut frames) > 0 {
            vid_pkts += 1;
        }
    }
    reasm.close(&mut frames);

    if let Some(path) = out_path {
        let mut writer: Box<dyn Write> = if path == "-" {
            Box::new(BufWriter::new(io::stdout()))
        } else {
            Box::new(BufWriter::new(
                File::create(path).map_err(|e| format!("create '{}': {}", path, e))?,
            ))
        };

        if as_mp4 {
            let mut init_written = false;
            let mut seq = 1u32;
            let mut last_pts_90k: Option<u64> = None;
            for f in &frames {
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
            for f in &frames {
                if f.is_idr {
                    writer.write_all(&f.vps).map_err(|e| e.to_string())?;
                    writer.write_all(&f.sps).map_err(|e| e.to_string())?;
                    writer.write_all(&f.pps).map_err(|e| e.to_string())?;
                }
                writer.write_all(&f.annexb).map_err(|e| e.to_string())?;
            }
        }
        writer.flush().map_err(|e| e.to_string())?;
    }

    let st = &reasm.stats;
    eprintln!(
        "{} video packets -> {} frames ({} written, {} IDR, {} incomplete, {} units lost, {} retrans)",
        vid_pkts, st.frames, st.written, st.idr, st.broken, st.skipped_units, st.retrans
    );
    Ok(())
}

fn cmd_listen(iface_opt: Option<&str>, seconds: f64) -> Result<(), String> {
    let iface = match iface_opt {
        Some(i) => i.to_string(),
        None => discover_mt7601u().ok_or_else(|| "no MT7601U interface found".to_string())?,
    };
    setup_monitor_ch14(&iface).map_err(|e| format!("setup {}: {}", iface, e))?;
    let fd = open_raw_socket(&iface).map_err(|e| format!("open socket {}: {}", iface, e))?;
    eprintln!("Listening on {} (ch14) for {:.1}s...", iface, seconds);

    let end = Instant::now() + Duration::from_secs_f64(seconds.max(0.5));
    let mut buf = vec![0u8; 4096];
    let mut seen: HashMap<String, (u64, Vec<i8>)> = HashMap::new();
    let mut cam_status: HashMap<String, proto::CameraStatus> = HashMap::new();
    let mut monitor_image: HashMap<String, proto::ImageSettings> = HashMap::new();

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
        println!(
            "camera pair={} battery={} solar={} firmware={}",
            pair,
            battery,
            if cs.solar { "yes" } else { "no" },
            cs.firmware
        );
    }
    let mut pairs: Vec<_> = monitor_image.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    for (pair, img) in pairs {
        println!(
            "monitor -> pair={} brightness={}/{} contrast={}/{}",
            pair,
            img.brightness,
            proto::IMAGE_LEVEL_MAX,
            img.contrast,
            proto::IMAGE_LEVEL_MAX
        );
    }
    Ok(())
}
