use crate::emulator::{
    parse_mac, parse_pair_id, synthesize_templates, EmulatorConfig, EmulatorTarget,
    MonitorEmulator, Templates,
};
use crate::fmp4::{
    build_frame_fragment, build_init_segment, build_media_fragment, frame_duration_90k,
    strip_start_code, us_to_90k, FragSample, SpsInfo,
};
use crate::proto;
use crate::radiotap::{parse_radiotap, write_tx_radiotap};
use crate::reasm::{CompletedFrame, ReasmStats, Reassembler};

use bytes::Bytes;
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};

/// Built-in Raspberry Pi WiFi driver (used for the AP/LAN — never hijack it by default).
const BUILTIN_PI_DRIVER: &str = "brcmfmac";
/// Preferred driver when multiple USB WiFi adapters are plugged in.
const PREFERRED_DRIVER: &str = "mt7601u";
/// Channel 14 center frequency (MHz).
const CH14_FREQ_MHZ: &str = "2484";

// Live view
const MAX_GOP_FRAMES: usize = 600;
const MAX_HLS_SEGMENTS: usize = 18;
const HLS_TARGET_FRAMES: usize = 30; // ~1 s per fMP4 HLS segment
const LIVE_CHANNEL_CAPACITY: usize = 256;
/// Frames/s and kb/s are averaged over this window.
const THROUGHPUT_WINDOW: Duration = Duration::from_secs(2);
/// A camera with no frame (or no video) for this long is shown offline (or idle).
const CAMERA_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LABEL_CHARS: usize = 40;

// Recording
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);
/// Automatically delete oldest recordings across all cameras once disk usage reaches this percent.
const MAX_DISK_USAGE_PCT: f64 = 80.0;
/// A recording waits for a key frame to rotate, but no longer than this past its length.
const MAX_SEGMENT_OVERRUN_SECS: u64 = 60;
/// Files smaller than this hold no video and are not listed.
const MIN_RECORDING_BYTES: u64 = 1024;

// Radio loop
const RETRY_DELAY: Duration = Duration::from_secs(2);
const RX_BUF_LEN: usize = 4096;
const SOCKET_RCVBUF: libc::c_int = 4 * 1024 * 1024;
const SOCKET_SNDBUF: libc::c_int = 8192;
/// poll() timeout when the emulator is off.
const IDLE_POLL_MS: i32 = 5;
const FLUSH_INTERVAL: Duration = Duration::from_millis(20);
const STATUS_INTERVAL: Duration = Duration::from_millis(500);
/// Signal strength is the median over the last this-many camera frames.
const RSSI_WINDOW: usize = 64;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CameraSettings {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub mirror: bool,
    #[serde(default)]
    pub flip: bool,
    #[serde(default)]
    pub guides: bool,
    /// On-screen picture adjustment in percent (CSS filter); `None` is 100.
    /// This only changes how the web player shows the video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contrast: Option<u16>,
    /// Whether to emulate the vendor monitor for this camera (`None` = inherit CLI `--emulate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulate: Option<bool>,
    /// Camera hardware ISP settings sent in poll body +16 when emulating (0..=9, 5 default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cam_brightness: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cam_contrast: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cam_saturation: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flicker_50hz: Option<bool>,
}

impl CameraSettings {
    pub fn isp_settings(&self) -> proto::ImageSettings {
        proto::ImageSettings {
            brightness: self
                .cam_brightness
                .unwrap_or(proto::IMAGE_LEVEL_DEFAULT)
                .min(proto::IMAGE_LEVEL_MAX),
            contrast: self
                .cam_contrast
                .unwrap_or(proto::IMAGE_LEVEL_DEFAULT)
                .min(proto::IMAGE_LEVEL_MAX),
            saturation: self
                .cam_saturation
                .unwrap_or(proto::IMAGE_LEVEL_DEFAULT)
                .min(proto::IMAGE_LEVEL_MAX),
            flicker_50hz: self.flicker_50hz.unwrap_or(false),
        }
    }
}

/// Auto-learned vendor monitor identity for one camera, persisted in `learned.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedCamera {
    pub cam_addr1: String,
    pub pair_id: String,
    pub slot: u8,
}

/// On-screen brightness and contrast are limited to this range (percent).
pub const VIEW_ADJUST_MIN: u16 = 50;
pub const VIEW_ADJUST_MAX: u16 = 200;
pub const VIEW_ADJUST_DEFAULT: u16 = 100;

/// A change to one camera's settings, as posted to `/api/settings`.
#[derive(Debug, Deserialize)]
pub struct SettingsPatch {
    pub cam: String,
    pub label: Option<String>,
    pub mirror: Option<bool>,
    pub flip: Option<bool>,
    pub guides: Option<bool>,
    pub brightness: Option<u16>,
    pub contrast: Option<u16>,
    pub emulate: Option<bool>,
    pub cam_brightness: Option<u8>,
    pub cam_contrast: Option<u8>,
    pub cam_saturation: Option<u8>,
    pub flicker_50hz: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmulatorStatus {
    pub phase: String,
    pub ack: Option<u16>,
    pub sent: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InterfaceStatus {
    pub name: String,
    pub packets: u64,
    pub video: u64,
    pub rssi_dbm: Option<i8>,
    pub ready: bool,
    pub error: Option<String>,
    pub emulator: Option<EmulatorStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CameraStatusJson {
    pub name: String,
    pub pair_id: String,
    pub label: String,
    pub mirror: bool,
    pub flip: bool,
    pub guides: bool,
    pub online: bool,
    pub streaming: bool,
    pub codec: String,
    pub width: u16,
    pub height: u16,
    pub fps: f64,
    pub kbps: f64,
    pub frames: u64,
    pub kbytes: u64,
    pub idr: u64,
    pub incomplete: u64,
    pub units_lost: u64,
    pub retrans: u64,
    /// From the camera's status frames while it is online:
    /// 0 (low) ..= `battery_max` (full); null while unknown.
    pub battery_level: Option<u8>,
    pub battery_max: u8,
    /// The solar panel reports sun.
    pub solar: Option<bool>,
    pub firmware: Option<String>,
    /// Camera's own transmit PHY rate (e.g. "OFDM 36M") while online.
    pub tx_rate: Option<String>,
    /// Camera uptime in seconds (wraps every ~71.6 min) and detected reboot count.
    pub uptime_s: Option<u32>,
    pub reboots: u32,
    /// On-screen picture adjustment, percent.
    pub brightness: u16,
    pub contrast: u16,
    /// What the vendor monitor is sending this camera (0..=`monitor_image_max`),
    /// while one is heard polling it.
    pub monitor_brightness: Option<u8>,
    pub monitor_contrast: Option<u8>,
    pub monitor_saturation: Option<u8>,
    pub monitor_image_max: u8,
    /// Whether this camera's monitor identity is known (auto-learned or via CLI).
    pub learned: bool,
    /// Whether our built-in monitor emulator is actively polling this camera.
    pub emulating: bool,
    /// Per-camera emulator link phase ("searching", "heard", "linked") while emulating.
    pub emu_phase: Option<String>,
    /// Hardware ISP settings sent by our emulator (0..=9, 5 default).
    pub cam_brightness: u8,
    pub cam_contrast: u8,
    pub cam_saturation: u8,
    pub flicker_50hz: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub avail_bytes: u64,
    pub used_pct: f64,
    pub limit_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusResponse {
    pub ts: f64,
    pub interfaces: HashMap<String, u64>,
    pub radio: InterfaceStatus,
    pub disk: Option<DiskUsage>,
    pub cameras: Vec<CameraStatusJson>,
}

#[derive(Debug, Clone)]
pub struct LiveFrame {
    pub frame: Arc<CompletedFrame>,
    pub pts_90k: u64,
    pub duration_90k: u32,
    pub seq: u32,
}

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub seq: u64,
    pub duration_secs: f64,
    pub is_independent: bool,
    pub data: Bytes,
}

pub struct CameraHubInner {
    pub init_segment: Option<Bytes>,
    pub sps_info: Option<SpsInfo>,
    pub vps_raw: Vec<u8>,
    pub sps_raw: Vec<u8>,
    pub pps_raw: Vec<u8>,
    pub gop: Vec<Arc<LiveFrame>>,
    pub hls_segments: VecDeque<HlsSegment>,
    pub hls_accum: Vec<Arc<LiveFrame>>,
    pub hls_next_seq: u64,
    pub frag_seq: u32,
    pub last_pts_90k: Option<u64>,
    pub last_seen: Instant,
    pub last_video: Instant,
    pub kbytes: u64,
    pub stats: ReasmStats,
    pub recent_frames: VecDeque<(Instant, usize)>,
    /// Latest status frame from the camera.
    pub camera_status: Option<proto::CameraStatus>,
    /// Previous uptime reading and detected reboot count.
    pub last_uptime_us: Option<u32>,
    pub reboots: u32,
    /// Image settings in the latest poll heard from a vendor monitor.
    pub monitor_image: Option<(Instant, proto::ImageSettings)>,
}

pub struct CameraHub {
    pub name: String,
    pub pair_id: String,
    pub tx: broadcast::Sender<Arc<LiveFrame>>,
    pub inner: RwLock<CameraHubInner>,
    rec_tx: Option<mpsc::UnboundedSender<Arc<LiveFrame>>>,
}

impl CameraHub {
    pub fn new(
        name: String,
        pair_id: String,
        rec_tx: Option<mpsc::UnboundedSender<Arc<LiveFrame>>>,
    ) -> Self {
        let (tx, _) = broadcast::channel(LIVE_CHANNEL_CAPACITY);
        let now = Instant::now();
        Self {
            name,
            pair_id,
            tx,
            inner: RwLock::new(CameraHubInner {
                init_segment: None,
                sps_info: None,
                vps_raw: Vec::new(),
                sps_raw: Vec::new(),
                pps_raw: Vec::new(),
                gop: Vec::new(),
                hls_segments: VecDeque::new(),
                hls_accum: Vec::new(),
                hls_next_seq: 1,
                frag_seq: 1,
                last_pts_90k: None,
                last_seen: now,
                last_video: now - Duration::from_secs(60),
                kbytes: 0,
                stats: ReasmStats::default(),
                recent_frames: VecDeque::new(),
                camera_status: None,
                last_uptime_us: None,
                reboots: 0,
                monitor_image: None,
            }),
            rec_tx,
        }
    }

    pub fn touch_seen(&self, now: Instant, stats: &ReasmStats) {
        if let Ok(mut g) = self.inner.write() {
            g.last_seen = now;
            g.stats = stats.clone();
        }
    }

    /// Keep the latest telemetry the camera reported and detect unexpected reboots.
    pub fn set_camera_status(&self, status: proto::CameraStatus) {
        if let Ok(mut g) = self.inner.write() {
            if let Some(prev) = g.last_uptime_us {
                // Uptime is a u32 microsecond counter (wraps at ~4295 s). A backwards
                // jump well away from the wrap boundary indicates a camera reboot.
                let near_wrap = prev > u32::MAX - 10_000_000 && status.uptime_us < 10_000_000;
                if status.uptime_us + 1_000_000 < prev && !near_wrap {
                    g.reboots = g.reboots.saturating_add(1);
                }
            }
            g.last_uptime_us = Some(status.uptime_us);
            g.camera_status = Some(status);
        }
    }

    pub fn set_monitor_image(&self, image: proto::ImageSettings, now: Instant) {
        if let Ok(mut g) = self.inner.write() {
            g.monitor_image = Some((now, image));
        }
    }

    pub fn push_frame(&self, frame: CompletedFrame, stats: &ReasmStats, now: Instant) {
        let frame = Arc::new(frame);
        let pts_90k = us_to_90k(frame.pts_us);

        let live = {
            let mut g = self.inner.write().unwrap();
            g.last_seen = now;
            g.last_video = now;
            g.stats = stats.clone();
            g.kbytes += (frame.annexb.len() as u64) / 1024;

            let vps_s = strip_start_code(&frame.vps);
            let sps_s = strip_start_code(&frame.sps);
            let pps_s = strip_start_code(&frame.pps);
            if !vps_s.is_empty()
                && !sps_s.is_empty()
                && !pps_s.is_empty()
                && (g.init_segment.is_none()
                    || g.vps_raw != vps_s
                    || g.sps_raw != sps_s
                    || g.pps_raw != pps_s)
            {
                let (init, info) = build_init_segment(vps_s, sps_s, pps_s);
                g.init_segment = Some(Bytes::from(init));
                g.sps_info = Some(info);
                g.vps_raw = vps_s.to_vec();
                g.sps_raw = sps_s.to_vec();
                g.pps_raw = pps_s.to_vec();
            }

            let duration_90k = frame_duration_90k(g.last_pts_90k, pts_90k);
            g.last_pts_90k = Some(pts_90k);

            let seq = g.frag_seq;
            g.frag_seq = g.frag_seq.wrapping_add(1).max(1);

            let live = Arc::new(LiveFrame {
                frame: Arc::clone(&frame),
                pts_90k,
                duration_90k,
                seq,
            });

            // Maintain current GOP for instant <0.5 s startup
            if frame.is_idr {
                g.gop.clear();
            }
            if g.gop.len() < MAX_GOP_FRAMES {
                g.gop.push(Arc::clone(&live));
            }

            // Maintain rolling fMP4 HLS segments
            if frame.is_idr && !g.hls_accum.is_empty() {
                Self::flush_hls_locked(&mut g);
            }
            g.hls_accum.push(Arc::clone(&live));
            if g.hls_accum.len() >= HLS_TARGET_FRAMES {
                Self::flush_hls_locked(&mut g);
            }

            g.recent_frames.push_back((now, frame.annexb.len()));
            while let Some(&(t0, _)) = g.recent_frames.front() {
                if now.saturating_duration_since(t0) > THROUGHPUT_WINDOW {
                    g.recent_frames.pop_front();
                } else {
                    break;
                }
            }

            live
        };

        let _ = self.tx.send(Arc::clone(&live));
        if let Some(ref rtx) = self.rec_tx {
            let _ = rtx.send(live);
        }
    }

    fn flush_hls_locked(g: &mut CameraHubInner) {
        if g.hls_accum.is_empty() {
            return;
        }
        let base_pts = g.hls_accum[0].pts_90k;
        let is_indep = g.hls_accum[0].frame.is_idr;
        let mut total_ticks: u64 = 0;
        let samples: Vec<FragSample<'_>> = g
            .hls_accum
            .iter()
            .map(|lf| {
                total_ticks += lf.duration_90k as u64;
                FragSample {
                    duration_90k: lf.duration_90k,
                    is_idr: lf.frame.is_idr,
                    nalus: &lf.frame.nalus,
                }
            })
            .collect();
        let seq = g.hls_next_seq;
        g.hls_next_seq += 1;
        let data = build_media_fragment(seq as u32, base_pts, &samples);
        g.hls_segments.push_back(HlsSegment {
            seq,
            duration_secs: (total_ticks as f64 / 90_000.0).max(0.1),
            is_independent: is_indep,
            data: Bytes::from(data),
        });
        while g.hls_segments.len() > MAX_HLS_SEGMENTS {
            g.hls_segments.pop_front();
        }
        g.hls_accum.clear();
    }

    /// Snapshot `(init_segment, gop_frames)` plus a live receiver so a new client
    /// starts playing immediately with zero gaps.
    pub fn subscribe_with_gop(
        &self,
    ) -> (Option<Bytes>, Vec<Arc<LiveFrame>>, broadcast::Receiver<Arc<LiveFrame>>) {
        let rx = self.tx.subscribe();
        let g = self.inner.read().unwrap();
        (g.init_segment.clone(), g.gop.clone(), rx)
    }

    pub fn sprop_params(&self) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let g = self.inner.read().unwrap();
        if g.vps_raw.is_empty() || g.sps_raw.is_empty() || g.pps_raw.is_empty() {
            None
        } else {
            Some((g.vps_raw.clone(), g.sps_raw.clone(), g.pps_raw.clone()))
        }
    }

    pub fn hls_snapshot(&self) -> (Option<Bytes>, Vec<HlsSegment>) {
        let g = self.inner.read().unwrap();
        (g.init_segment.clone(), g.hls_segments.iter().cloned().collect())
    }

    pub fn status_json(
        &self,
        settings: &CameraSettings,
        learned: bool,
        emu_phase: Option<String>,
        now: Instant,
    ) -> CameraStatusJson {
        let g = self.inner.read().unwrap();
        let online = now.saturating_duration_since(g.last_seen) < CAMERA_TIMEOUT;
        let streaming = now.saturating_duration_since(g.last_video) < CAMERA_TIMEOUT;
        let (fps, kbps) = if streaming && g.recent_frames.len() >= 2 {
            let span = now
                .saturating_duration_since(g.recent_frames.front().unwrap().0)
                .as_secs_f64()
                .max(0.2);
            let bytes: usize = g.recent_frames.iter().map(|&(_, b)| b).sum();
            (
                (g.recent_frames.len() as f64 / span * 10.0).round() / 10.0,
                (bytes as f64 * 8.0 / 1000.0 / span).round(),
            )
        } else {
            (0.0, 0.0)
        };
        let info = g.sps_info.clone().unwrap_or_default();
        let cam = g.camera_status.as_ref().filter(|_| online);
        let monitor = g
            .monitor_image
            .filter(|(t, _)| now.saturating_duration_since(*t) < CAMERA_TIMEOUT)
            .map(|(_, img)| img);
        let isp = settings.isp_settings();
        CameraStatusJson {
            name: self.name.clone(),
            pair_id: self.pair_id.clone(),
            label: settings.label.clone(),
            mirror: settings.mirror,
            flip: settings.flip,
            guides: settings.guides,
            online,
            streaming,
            codec: info.codec_string(),
            width: info.width,
            height: info.height,
            fps,
            kbps,
            frames: g.stats.written,
            kbytes: g.kbytes,
            idr: g.stats.idr,
            incomplete: g.stats.broken,
            units_lost: g.stats.skipped_units,
            retrans: g.stats.retrans,
            battery_level: cam.and_then(|c| c.battery_level),
            battery_max: proto::BATTERY_LEVEL_MAX,
            solar: cam.map(|c| c.solar),
            firmware: cam.map(|c| c.firmware.clone()),
            tx_rate: cam.and_then(|c| proto::tx_rate_name(c.tx_rate).map(str::to_string)),
            uptime_s: cam.map(|c| c.uptime_us / 1_000_000),
            reboots: g.reboots,
            brightness: settings.brightness.unwrap_or(VIEW_ADJUST_DEFAULT),
            contrast: settings.contrast.unwrap_or(VIEW_ADJUST_DEFAULT),
            monitor_brightness: monitor.map(|m| m.brightness),
            monitor_contrast: monitor.map(|m| m.contrast),
            monitor_saturation: monitor.map(|m| m.saturation),
            monitor_image_max: proto::IMAGE_LEVEL_MAX,
            learned,
            emulating: emu_phase.is_some(),
            emu_phase,
            cam_brightness: isp.brightness,
            cam_contrast: isp.contrast,
            cam_saturation: isp.saturation,
            flicker_50hz: isp.flicker_50hz,
        }
    }
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub retain_hours: f64,
    pub record_segment_secs: u64,
    pub settings: RwLock<HashMap<String, CameraSettings>>,
    pub pair_to_name: RwLock<HashMap<String, String>>,
    pub learned: RwLock<HashMap<String, LearnedCamera>>,
    pub active_emu: RwLock<HashMap<String, EmulatorStatus>>,
    pub hubs: RwLock<HashMap<String, Arc<CameraHub>>>,
    pub radio: RwLock<InterfaceStatus>,
    pub settings_gen: AtomicU64,
    pub rec_clear_gen: Arc<AtomicU64>,
    pub shutdown: AtomicBool,
    rt_handle: tokio::runtime::Handle,
}

impl AppState {
    pub fn new(
        data_dir: PathBuf,
        retain_hours: f64,
        record_segment_secs: u64,
        rt_handle: tokio::runtime::Handle,
    ) -> Arc<Self> {
        let _ = fs::create_dir_all(&data_dir);
        let settings = load_json(&data_dir.join("settings.json")).unwrap_or_default();
        let pair_to_name: HashMap<String, String> =
            load_json(&data_dir.join("cameras.json")).unwrap_or_default();
        let learned: HashMap<String, LearnedCamera> =
            load_json(&data_dir.join("learned.json")).unwrap_or_default();

        let st = Arc::new(Self {
            data_dir,
            retain_hours,
            record_segment_secs,
            settings: RwLock::new(settings),
            pair_to_name: RwLock::new(pair_to_name),
            learned: RwLock::new(learned),
            active_emu: RwLock::new(HashMap::new()),
            hubs: RwLock::new(HashMap::new()),
            radio: RwLock::new(InterfaceStatus::default()),
            settings_gen: AtomicU64::new(1),
            rec_clear_gen: Arc::new(AtomicU64::new(0)),
            shutdown: AtomicBool::new(false),
            rt_handle,
        });

        // Pre-create hubs for previously learned cameras so they appear in Settings
        // (and can be toggled into monitorless emulation even before they wake up).
        let learned_pairs: Vec<String> = st.learned.read().unwrap().keys().cloned().collect();
        for pair in learned_pairs {
            st.get_or_create_hub(&pair);
        }
        st
    }

    /// Record a camera's monitor identity heard passively from a linked vendor monitor poll.
    pub fn record_learned_monitor(&self, ident: proto::MonitorIdentity) {
        let pair = ident.pair_id_hex();
        let entry = LearnedCamera {
            cam_addr1: ident.addr1_string(),
            pair_id: pair.clone(),
            slot: ident.slot,
        };
        let changed = {
            let mut map = self.learned.write().unwrap();
            if map.get(&pair) == Some(&entry) {
                false
            } else {
                map.insert(pair.clone(), entry.clone());
                let _ = save_json_atomic(&self.data_dir.join("learned.json"), &*map);
                true
            }
        };
        if changed {
            eprintln!(
                "pwifi: learned monitor identity for pair {} (addr1 {}, slot {})",
                entry.pair_id, entry.cam_addr1, entry.slot
            );
            self.settings_gen.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Seed a learned camera identity from CLI `--emulate` arguments.
    pub fn seed_cli_emulate(&self, pair_id: String, cam_addr1: String, slot: u8) {
        let entry = LearnedCamera {
            cam_addr1,
            pair_id: pair_id.clone(),
            slot,
        };
        let mut map = self.learned.write().unwrap();
        if map.get(&pair_id) != Some(&entry) {
            map.insert(pair_id.clone(), entry);
            let _ = save_json_atomic(&self.data_dir.join("learned.json"), &*map);
        }
        drop(map);
        self.get_or_create_hub(&pair_id);
        self.settings_gen.fetch_add(1, Ordering::Relaxed);
    }

    /// Resolve all cameras that should be emulated right now, along with their
    /// templates and current per-camera ISP image settings.
    pub fn desired_emulators(&self, cli_emus: &[Templates]) -> Vec<EmulatorTarget> {
        let settings = self.settings.read().unwrap();
        let pair_to_name = self.pair_to_name.read().unwrap();
        let learned = self.learned.read().unwrap();

        let cli_by_pair: HashMap<String, &Templates> = cli_emus
            .iter()
            .map(|t| (proto::pair_id_hex(&t.linked), t))
            .collect();

        let mut out: Vec<EmulatorTarget> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // 1. All cameras known in `cameras.json`, sorted by camera name (`cam1`, `cam2`, ...).
        let mut by_name: Vec<(&String, &String)> = pair_to_name.iter().collect();
        by_name.sort_by(|a, b| a.1.cmp(b.1));
        for (pair, name) in by_name {
            let st = settings.get(name);
            let want = match st.and_then(|s| s.emulate) {
                Some(true) => true,
                Some(false) => false,
                None => cli_by_pair.contains_key(pair),
            };
            if !want {
                continue;
            }
            let isp = st.map(CameraSettings::isp_settings).unwrap_or_default();
            let tmpl = if let Some(t) = cli_by_pair.get(pair) {
                Some((*t).clone())
            } else if let Some(lc) = learned.get(pair) {
                if let (Ok(cam), Ok(p)) = (parse_mac(&lc.cam_addr1), parse_pair_id(&lc.pair_id)) {
                    Some(synthesize_templates(cam, p, lc.slot))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(templates) = tmpl {
                if seen.insert(pair.clone()) {
                    out.push(EmulatorTarget {
                        pair_id: pair.clone(),
                        templates,
                        image_ctrl: isp,
                    });
                }
            }
        }

        // 2. Any CLI `--emulate` camera not yet present in `pair_to_name`.
        for t in cli_emus {
            let pair = proto::pair_id_hex(&t.linked);
            if seen.insert(pair.clone()) {
                out.push(EmulatorTarget {
                    pair_id: pair,
                    templates: t.clone(),
                    image_ctrl: proto::ImageSettings::default(),
                });
            }
        }

        out
    }

    /// The hub of an already-discovered camera, without creating one.
    pub fn hub_for_pair(&self, pair_id: &str) -> Option<Arc<CameraHub>> {
        let name = self.pair_to_name.read().unwrap().get(pair_id)?.clone();
        self.hubs.read().unwrap().get(&name).cloned()
    }

    pub fn get_or_create_hub(&self, pair_id: &str) -> Arc<CameraHub> {
        let cam_name = {
            let mut map = self.pair_to_name.write().unwrap();
            if let Some(existing) = map.get(pair_id) {
                existing.clone()
            } else {
                let mut idx = 1usize;
                let existing_names: std::collections::HashSet<&String> = map.values().collect();
                while existing_names.contains(&format!("cam{}", idx)) {
                    idx += 1;
                }
                let name = format!("cam{}", idx);
                map.insert(pair_id.to_string(), name.clone());
                let _ = save_json_atomic(&self.data_dir.join("cameras.json"), &*map);
                eprintln!("pwifi: discovered camera {} (pair {})", name, pair_id);
                name
            }
        };

        if let Some(hub) = self.hubs.read().unwrap().get(&cam_name) {
            return Arc::clone(hub);
        }

        let mut hubs = self.hubs.write().unwrap();
        if let Some(hub) = hubs.get(&cam_name) {
            return Arc::clone(hub);
        }

        let rec_tx = if self.retain_hours > 0.0 {
            let (tx, rx) = mpsc::unbounded_channel();
            let rec_root = self.data_dir.join("recordings");
            let rec_dir = rec_root.join(&cam_name);
            let seg_secs = self.record_segment_secs;
            let retain_h = self.retain_hours;
            let name_clone = cam_name.clone();
            let clear_gen = Arc::clone(&self.rec_clear_gen);
            self.rt_handle.spawn(async move {
                recorder_task(name_clone, rec_root, rec_dir, seg_secs, retain_h, clear_gen, rx)
                    .await;
            });
            Some(tx)
        } else {
            None
        };

        let hub = Arc::new(CameraHub::new(cam_name.clone(), pair_id.to_string(), rec_tx));
        hubs.insert(cam_name, Arc::clone(&hub));
        hub
    }

    pub fn get_hub(&self, name: &str) -> Option<Arc<CameraHub>> {
        self.hubs.read().unwrap().get(name).cloned()
    }

    pub fn update_camera_settings(&self, p: SettingsPatch) -> io::Result<()> {
        let adjust = |v: u16| {
            let v = v.clamp(VIEW_ADJUST_MIN, VIEW_ADJUST_MAX);
            (v != VIEW_ADJUST_DEFAULT).then_some(v)
        };
        let isp_lvl = |v: u8| {
            let v = v.min(proto::IMAGE_LEVEL_MAX);
            (v != proto::IMAGE_LEVEL_DEFAULT).then_some(v)
        };
        let mut s = self.settings.write().unwrap();
        let entry = s.entry(p.cam).or_default();
        if let Some(l) = p.label {
            entry.label = l.chars().take(MAX_LABEL_CHARS).collect();
        }
        if let Some(m) = p.mirror {
            entry.mirror = m;
        }
        if let Some(f) = p.flip {
            entry.flip = f;
        }
        if let Some(g) = p.guides {
            entry.guides = g;
        }
        if let Some(b) = p.brightness {
            entry.brightness = adjust(b);
        }
        if let Some(c) = p.contrast {
            entry.contrast = adjust(c);
        }
        if let Some(em) = p.emulate {
            entry.emulate = Some(em);
        }
        if let Some(cb) = p.cam_brightness {
            entry.cam_brightness = isp_lvl(cb);
        }
        if let Some(cc) = p.cam_contrast {
            entry.cam_contrast = isp_lvl(cc);
        }
        if let Some(cs) = p.cam_saturation {
            entry.cam_saturation = isp_lvl(cs);
        }
        if let Some(fl) = p.flicker_50hz {
            entry.flicker_50hz = fl.then_some(true);
        }
        let res = save_json_atomic(&self.data_dir.join("settings.json"), &*s);
        self.settings_gen.fetch_add(1, Ordering::Relaxed);
        res
    }

    pub fn status_snapshot(&self) -> StatusResponse {
        let now = Instant::now();
        let radio = self.radio.read().unwrap().clone();
        let settings = self.settings.read().unwrap().clone();
        let learned = self.learned.read().unwrap().clone();
        let active_emu = self.active_emu.read().unwrap().clone();
        let hubs: Vec<Arc<CameraHub>> = self.hubs.read().unwrap().values().cloned().collect();

        let mut cameras: Vec<CameraStatusJson> = hubs
            .iter()
            .map(|h| {
                let st = settings.get(&h.name).cloned().unwrap_or_default();
                let is_learned = learned.contains_key(&h.pair_id);
                let emu_phase = active_emu.get(&h.pair_id).map(|e| e.phase.clone());
                h.status_json(&st, is_learned, emu_phase, now)
            })
            .collect();
        cameras.sort_by(|a, b| a.name.cmp(&b.name));

        let mut interfaces = HashMap::new();
        if !radio.name.is_empty() {
            interfaces.insert(radio.name.clone(), radio.packets);
        }

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();

        let rec_root = self.data_dir.join("recordings");
        let disk = disk_usage(&rec_root).or_else(|| disk_usage(&self.data_dir));

        StatusResponse {
            ts,
            interfaces,
            radio,
            disk,
            cameras,
        }
    }

    /// Delete one recorded `.mp4` file for `cam`, returning freed bytes.
    pub fn delete_recording(&self, cam: &str, file: &str) -> io::Result<u64> {
        if !is_safe_cam_name(cam) || !is_safe_filename(file) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid recording parameters",
            ));
        }
        let path = self.data_dir.join("recordings").join(cam).join(file);
        let size = fs::metadata(&path)?.len();
        fs::remove_file(&path)?;
        self.rec_clear_gen.fetch_add(1, Ordering::Relaxed);
        Ok(size)
    }

    /// Delete all recorded `.mp4` files for one camera (or all cameras if `cam` is `None`).
    /// Bumps `rec_clear_gen` so active recorder tasks close open handles and reclaim disk space immediately.
    pub fn clear_recordings(&self, cam: Option<&str>) -> io::Result<(usize, u64)> {
        let rec_root = self.data_dir.join("recordings");
        let dirs: Vec<PathBuf> = match cam {
            Some(c) => {
                if !is_safe_cam_name(c) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid camera name",
                    ));
                }
                vec![rec_root.join(c)]
            }
            None => match fs::read_dir(&rec_root) {
                Ok(rd) => rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e),
            },
        };

        let mut deleted = 0usize;
        let mut freed = 0u64;
        for dir in dirs {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("mp4") {
                    continue;
                }
                let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if fs::remove_file(&p).is_ok() {
                    deleted += 1;
                    freed += sz;
                }
            }
        }
        self.rec_clear_gen.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "pwifi: cleared {} recording(s) ({:.1} MB) for {}",
            deleted,
            freed as f64 / 1_048_576.0,
            cam.unwrap_or("all cameras")
        );
        Ok((deleted, freed))
    }
}

fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_json_atomic<T: Serialize>(path: &Path, val: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Background continuous fMP4 recorder for one camera. Runs off the radio thread.
async fn recorder_task(
    cam_name: String,
    rec_root: PathBuf,
    dir: PathBuf,
    seg_secs: u64,
    retain_hours: f64,
    clear_gen: Arc<AtomicU64>,
    mut rx: mpsc::UnboundedReceiver<Arc<LiveFrame>>,
) {
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("pwifi: recorder {} mkdir {:?} failed: {}", cam_name, dir, e);
        return;
    }

    struct ActiveFile {
        path: PathBuf,
        file: BufWriter<File>,
        started_at: Instant,
        last_flush: Instant,
        base_pts_90k: u64,
        seq: u32,
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    }

    let mut active: Option<ActiveFile> = None;
    let mut last_clear = clear_gen.load(Ordering::Relaxed);
    let mut last_prune = Instant::now() - 2 * PRUNE_INTERVAL;

    while let Some(lf) = rx.recv().await {
        let now = Instant::now();

        // If recordings were cleared from the UI, close our current file handle immediately
        // so unlinked disk blocks are reclaimed right away and start fresh at the next IDR.
        let cur_clear = clear_gen.load(Ordering::Relaxed);
        if cur_clear != last_clear {
            last_clear = cur_clear;
            if let Some(af) = active.take() {
                drop(af);
            }
        }

        if now.saturating_duration_since(last_prune) >= PRUNE_INTERVAL {
            let active_path = active.as_ref().map(|a| a.path.as_path());
            prune_recordings(&rec_root, &dir, retain_hours, MAX_DISK_USAGE_PCT, active_path);
            last_prune = now;
        }

        let need_rotate = match &active {
            None => lf.frame.is_idr,
            Some(af) => {
                let elapsed = now.saturating_duration_since(af.started_at).as_secs();
                (elapsed >= seg_secs && lf.frame.is_idr)
                    || elapsed >= seg_secs + MAX_SEGMENT_OVERRUN_SECS
                    || (lf.frame.is_idr
                        && (af.vps != lf.frame.vps
                            || af.sps != lf.frame.sps
                            || af.pps != lf.frame.pps))
            }
        };

        if need_rotate {
            if let Some(mut af) = active.take() {
                let _ = af.file.flush();
            }
            prune_recordings(&rec_root, &dir, retain_hours, MAX_DISK_USAGE_PCT, None);
            last_prune = now;

            if lf.frame.is_idr {
                let vps = strip_start_code(&lf.frame.vps);
                let sps = strip_start_code(&lf.frame.sps);
                let pps = strip_start_code(&lf.frame.pps);
                if !vps.is_empty() && !sps.is_empty() && !pps.is_empty() {
                    let fname = format!("{}.mp4", Local::now().format("%Y-%m-%d_%H-%M-%S"));
                    let path = dir.join(&fname);
                    match File::create(&path) {
                        Ok(raw_file) => {
                            let mut file = BufWriter::with_capacity(64 * 1024, raw_file);
                            let (init, _) = build_init_segment(vps, sps, pps);
                            if file.write_all(&init).is_ok() {
                                active = Some(ActiveFile {
                                    path,
                                    file,
                                    started_at: now,
                                    last_flush: now,
                                    base_pts_90k: lf.pts_90k,
                                    seq: 1,
                                    vps: lf.frame.vps.clone(),
                                    sps: lf.frame.sps.clone(),
                                    pps: lf.frame.pps.clone(),
                                });
                            } else {
                                let _ = fs::remove_file(&path);
                            }
                        }
                        Err(e) => {
                            eprintln!("pwifi: recorder {} create {:?}: {}", cam_name, path, e);
                        }
                    }
                }
            }
        }

        if let Some(af) = active.as_mut() {
            let rel_pts = lf.pts_90k.saturating_sub(af.base_pts_90k);
            let frag = build_frame_fragment(
                af.seq,
                rel_pts,
                lf.duration_90k,
                lf.frame.is_idr,
                &lf.frame.nalus,
            );
            af.seq = af.seq.wrapping_add(1).max(1);
            if let Err(e) = af.file.write_all(&frag) {
                eprintln!("pwifi: recorder {} write error: {}", cam_name, e);
                active = None;
            } else if now.saturating_duration_since(af.last_flush) >= Duration::from_secs(2) {
                if let Err(e) = af.file.flush() {
                    eprintln!("pwifi: recorder {} flush error: {}", cam_name, e);
                    active = None;
                } else {
                    af.last_flush = now;
                }
            }
        }
    }
}

/// Query filesystem capacity/usage for `path` (matches `df`'s percentage calculation).
pub fn disk_usage(path: &Path) -> Option<DiskUsage> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut vfs) } != 0 {
            return None;
        }
        let frsize = if vfs.f_frsize > 0 {
            vfs.f_frsize as u64
        } else {
            vfs.f_bsize as u64
        };
        let total = (vfs.f_blocks as u64).saturating_mul(frsize);
        let free = (vfs.f_bfree as u64).saturating_mul(frsize);
        let avail = (vfs.f_bavail as u64).saturating_mul(frsize);
        let used = total.saturating_sub(free);
        let df_denom = used.saturating_add(avail);
        if df_denom == 0 {
            return None;
        }
        let used_pct = ((used as f64 / df_denom as f64) * 1000.0).round() / 10.0;
        Some(DiskUsage {
            total_bytes: total,
            used_bytes: used,
            avail_bytes: avail,
            used_pct,
            limit_pct: MAX_DISK_USAGE_PCT,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Prune recordings by retention age (in `cam_dir`) and by 80% disk-usage ceiling
/// (oldest `.mp4` files across all cameras under `rec_root`).
fn prune_recordings(
    rec_root: &Path,
    cam_dir: &Path,
    retain_hours: f64,
    max_disk_pct: f64,
    active_path: Option<&Path>,
) {
    let now = SystemTime::now();
    let cutoff = now
        .checked_sub(Duration::from_secs_f64(retain_hours * 3600.0))
        .unwrap_or(UNIX_EPOCH);
    let empty_cutoff = now.checked_sub(Duration::from_secs(30)).unwrap_or(UNIX_EPOCH);

    if let Ok(rd) = fs::read_dir(cam_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("mp4") {
                continue;
            }
            if active_path == Some(p.as_path()) {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(mtime) = meta.modified() {
                    if mtime < cutoff || (meta.len() == 0 && mtime < empty_cutoff) {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
    }

    let initial_pct = disk_usage(rec_root).map(|d| d.used_pct).unwrap_or(0.0);
    if initial_pct >= max_disk_pct {
        let (deleted, freed) = prune_oldest_while_over_limit(rec_root, active_path, || {
            disk_usage(rec_root)
                .map(|d| d.used_pct >= max_disk_pct)
                .unwrap_or(false)
        });
        if deleted > 0 {
            let after_pct = disk_usage(rec_root).map(|d| d.used_pct).unwrap_or(0.0);
            eprintln!(
                "pwifi: disk usage {:.1}% >= {:.0}%, pruned {} oldest recording(s) ({:.1} MB, now {:.1}%)",
                initial_pct,
                max_disk_pct,
                deleted,
                freed as f64 / 1_048_576.0,
                after_pct
            );
        }
    }
}

/// Delete the oldest `.mp4` recordings across all camera subdirectories under `rec_root`
/// while `is_over_limit()` returns `true`, skipping `active_path` (and files modified
/// within the last 3 seconds so another camera's open file isn't unlinked mid-write).
fn prune_oldest_while_over_limit<F>(
    rec_root: &Path,
    active_path: Option<&Path>,
    mut is_over_limit: F,
) -> (usize, u64)
where
    F: FnMut() -> bool,
{
    if !is_over_limit() {
        return (0, 0);
    }

    let active_guard = SystemTime::now()
        .checked_sub(Duration::from_secs(3))
        .unwrap_or(UNIX_EPOCH);

    let mut candidates: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let Ok(cam_dirs) = fs::read_dir(rec_root) else {
        return (0, 0);
    };
    for cam_entry in cam_dirs.flatten() {
        let cam_path = cam_entry.path();
        if !cam_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&cam_path) else {
            continue;
        };
        for entry in files.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("mp4") {
                continue;
            }
            if active_path == Some(p.as_path()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            if mtime > active_guard {
                continue;
            }
            candidates.push((mtime, meta.len(), p));
        }
    }

    // Oldest first across all cameras (tie-break by path for deterministic order).
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

    let mut deleted = 0usize;
    let mut freed = 0u64;
    for (_, sz, path) in candidates {
        if !is_over_limit() {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            deleted += 1;
            freed += sz;
        }
    }
    (deleted, freed)
}

fn iface_driver_name(iface: &str) -> Option<String> {
    let drv = PathBuf::from("/sys/class/net")
        .join(iface)
        .join("device/driver");
    fs::read_link(&drv)
        .ok()?
        .file_name()?
        .to_str()
        .map(|s| s.to_string())
}

fn is_wireless_iface(iface: &str) -> bool {
    let base = PathBuf::from("/sys/class/net").join(iface);
    base.join("wireless").exists() || base.join("phy80211").exists()
}

fn is_usb_iface(iface: &str) -> bool {
    let dev = PathBuf::from("/sys/class/net").join(iface).join("device");
    if let Ok(sub) = fs::read_link(dev.join("subsystem")) {
        if sub.file_name().and_then(|s| s.to_str()) == Some("usb") {
            return true;
        }
    }
    fs::canonicalize(&dev)
        .ok()
        .and_then(|p| p.to_str().map(|s| s.contains("/usb")))
        .unwrap_or(false)
}

/// Discover a single wireless interface suitable for channel-14 monitor mode.
/// Skips built-in Raspberry Pi WiFi (`brcmfmac`) so the AP/LAN stays up, prefers
/// `mt7601u` if multiple USB adapters are plugged in, and otherwise picks the
/// first USB (or non-Pi) wireless interface found. Use `--iface` to override.
pub fn discover_wifi_iface() -> Option<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/net")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    let mut best: Option<(u8, String)> = None;
    for name in names {
        if !is_wireless_iface(&name) {
            continue;
        }
        let drv = iface_driver_name(&name);
        if drv.as_deref() == Some(BUILTIN_PI_DRIVER) {
            continue;
        }
        let usb = is_usb_iface(&name);
        let rank = if usb && drv.as_deref() == Some(PREFERRED_DRIVER) {
            0
        } else if usb {
            1
        } else {
            2
        };
        if best.as_ref().map_or(true, |(r, _)| rank < *r) {
            best = Some((rank, name));
        }
    }
    best.map(|(_, name)| name)
}

/// Run `iw` or `ip`. The explicit PATH (which Command also uses to find the
/// program) covers the sbin directories when started from a minimal environment.
fn run_net_tool(bin: &str, args: &[&str]) -> io::Result<()> {
    let status = Command::new(bin)
        .env("PATH", "/usr/local/sbin:/usr/sbin:/sbin:/usr/local/bin:/usr/bin:/bin")
        .args(args)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Other,
            format!("{} {:?} exited with {}", bin, args, status),
        ))
    }
}

/// Put the wireless interface into monitor mode on channel 14 (2484 MHz).
pub fn setup_monitor_ch14(iface: &str) -> io::Result<()> {
    let _ = run_net_tool("iw", &["reg", "set", "JP"]);
    run_net_tool("ip", &["link", "set", iface, "down"])?;
    run_net_tool("iw", &["dev", iface, "set", "type", "monitor"])?;
    run_net_tool("ip", &["link", "set", iface, "up"])?;
    run_net_tool("iw", &["dev", iface, "set", "freq", CH14_FREQ_MHZ])?;
    Ok(())
}

/// Open a non-blocking `AF_PACKET` `SOCK_RAW` socket bound to `iface`.
pub fn open_raw_socket(iface: &str) -> io::Result<RawFd> {
    unsafe {
        let proto = (libc::ETH_P_ALL as u16).to_be() as libc::c_int;
        let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, proto);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let cname = CString::new(iface)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid iface name"))?;
        let ifindex = libc::if_nametoindex(cname.as_ptr());
        if ifindex == 0 {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }

        let rcvbuf: libc::c_int = SOCKET_RCVBUF;
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &rcvbuf as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let sndbuf: libc::c_int = SOCKET_SNDBUF;
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            &sndbuf as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );

        let mut sll: libc::sockaddr_ll = std::mem::zeroed();
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        sll.sll_ifindex = ifindex as i32;

        if libc::bind(
            fd,
            &sll as *const libc::sockaddr_ll as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        ) < 0
        {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }

        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }

        Ok(fd)
    }
}

fn send_raw_frame(fd: RawFd, frame: &[u8], rate: Option<u8>) {
    let mut rt_buf = [0u8; 16];
    let rt_len = write_tx_radiotap(&mut rt_buf, rate, 0);
    let total = rt_len + frame.len();
    let mut stack_buf = [0u8; 256];
    let ptr = if total <= stack_buf.len() {
        stack_buf[..rt_len].copy_from_slice(&rt_buf[..rt_len]);
        stack_buf[rt_len..total].copy_from_slice(frame);
        stack_buf.as_ptr()
    } else {
        // Fallback for unexpectedly large frames (polls are 148 B, CTS is 10 B).
        let mut heap = Vec::with_capacity(total);
        heap.extend_from_slice(&rt_buf[..rt_len]);
        heap.extend_from_slice(frame);
        unsafe {
            let _ = libc::send(
                fd,
                heap.as_ptr() as *const libc::c_void,
                heap.len(),
                libc::MSG_DONTWAIT,
            );
        }
        return;
    };
    unsafe {
        let _ = libc::send(fd, ptr as *const libc::c_void, total, libc::MSG_DONTWAIT);
    }
}

pub struct RadioConfig {
    pub iface: Option<String>,
    pub hold: f64,
    pub emulate_targets: Vec<Templates>,
    pub emulate_cfg: EmulatorConfig,
}

struct RadioCam {
    hub: Arc<CameraHub>,
    reasm: Reassembler,
    last_touch: Instant,
    last_cam_status: Instant,
}

fn publish_emu_snapshots(state: &AppState, emu: &MonitorEmulator) {
    let mut map = HashMap::new();
    for snap in emu.slot_snapshots() {
        map.insert(
            snap.pair_id,
            EmulatorStatus {
                phase: snap.phase.as_str().to_string(),
                ack: snap.ack,
                sent: snap.sent,
            },
        );
    }
    *state.active_emu.write().unwrap() = map;
}

/// Main dedicated OS thread for single-adapter WiFi capture, monitor emulation, and reassembly.
pub fn run_radio_loop(state: Arc<AppState>, cfg: RadioConfig) {
    let mut cams: HashMap<[u8; 4], RadioCam> = HashMap::new();
    let mut emulator = MonitorEmulator::new(cfg.emulate_cfg.clone());
    let mut applied_gen: u64 = 0;

    let sync_emulator = |emu: &mut MonitorEmulator, last_gen: &mut u64| {
        let gen = state.settings_gen.load(Ordering::Relaxed);
        if gen == *last_gen {
            return;
        }
        *last_gen = gen;
        let was_active = !emu.is_empty();
        let targets = state.desired_emulators(&cfg.emulate_targets);
        emu.sync_targets(&targets, cfg.emulate_cfg.clone(), Instant::now());
        if was_active && emu.is_empty() {
            eprintln!("pwifi: stopping monitor emulator (passive mode)");
        }
        publish_emu_snapshots(&state, emu);
    };

    sync_emulator(&mut emulator, &mut applied_gen);

    let start_epoch = Instant::now();
    let mut buf = vec![0u8; RX_BUF_LEN];
    let mut frames_out = Vec::with_capacity(8);

    while !state.shutdown.load(Ordering::Relaxed) {
        let iface = match &cfg.iface {
            Some(i) => i.clone(),
            None => match discover_wifi_iface() {
                Some(i) => i,
                None => {
                    {
                        let mut r = state.radio.write().unwrap();
                        r.ready = false;
                        r.error = Some("no usable WiFi adapter found".to_string());
                    }
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
            },
        };

        let drv = iface_driver_name(&iface).unwrap_or_else(|| "unknown".into());
        eprintln!(
            "pwifi: configuring interface {} ({}) on channel 14",
            iface, drv
        );
        if let Err(e) = setup_monitor_ch14(&iface) {
            eprintln!("pwifi: monitor setup on {} failed: {}", iface, e);
            {
                let mut r = state.radio.write().unwrap();
                r.name = iface.clone();
                r.ready = false;
                r.error = Some(format!("monitor setup failed: {}", e));
            }
            std::thread::sleep(RETRY_DELAY);
            continue;
        }

        let fd = match open_raw_socket(&iface) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("pwifi: raw socket on {} failed: {}", iface, e);
                {
                    let mut r = state.radio.write().unwrap();
                    r.name = iface.clone();
                    r.ready = false;
                    r.error = Some(format!("raw socket failed: {}", e));
                }
                std::thread::sleep(RETRY_DELAY);
                continue;
            }
        };

        eprintln!(
            "pwifi: listening on {} (ch14, {} MHz)",
            iface, CH14_FREQ_MHZ
        );
        {
            let mut r = state.radio.write().unwrap();
            r.name = iface.clone();
            r.ready = true;
            r.error = None;
        }

        let mut packets: u64 = 0;
        let mut video_pkts: u64 = 0;
        let mut rssi_window: VecDeque<i8> = VecDeque::with_capacity(RSSI_WINDOW);
        let mut last_flush = Instant::now();
        let mut last_status = Instant::now();
        let mut fatal_err = false;

        while !state.shutdown.load(Ordering::Relaxed) && !fatal_err {
            sync_emulator(&mut emulator, &mut applied_gen);
            let mut now = Instant::now();
            let timeout_us: u64 = if !emulator.is_empty() {
                emulator.tick(now, |frame, rate| {
                    send_raw_frame(fd, frame, rate);
                })
            } else {
                (IDLE_POLL_MS as u64) * 1000
            };

            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ts = libc::timespec {
                tv_sec: (timeout_us / 1_000_000) as _,
                tv_nsec: ((timeout_us % 1_000_000) * 1000) as _,
            };
            let pr = unsafe { libc::ppoll(&mut pfd, 1, &ts, std::ptr::null()) };
            if pr < 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    eprintln!("pwifi: poll error on {}: {}", iface, err);
                    fatal_err = true;
                }
                continue;
            }

            if pr > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                eprintln!("pwifi: interface {} socket error/hangup, reopening", iface);
                fatal_err = true;
                continue;
            }

            now = Instant::now();
            if pr > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let t_sec = now.saturating_duration_since(start_epoch).as_secs_f64();
                loop {
                    let n = unsafe {
                        libc::recv(
                            fd,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::WouldBlock
                            || err.kind() == io::ErrorKind::Interrupted
                        {
                            break;
                        }
                        eprintln!("pwifi: recv error on {}: {}", iface, err);
                        fatal_err = true;
                        break;
                    }
                    if n == 0 {
                        break;
                    }
                    let pkt = &buf[..n as usize];
                    let Some(rt) = parse_radiotap(pkt) else {
                        continue;
                    };

                    if !emulator.is_empty() {
                        emulator.on_rx_frame(rt.frame, rt.is_tx_echo, now);
                    }
                    if rt.is_tx_echo {
                        continue;
                    }
                    if let Some(ident) = proto::MonitorIdentity::from_poll(rt.frame) {
                        state.record_learned_monitor(ident);
                    }
                    if let Some(img) = proto::ImageSettings::from_poll(rt.frame) {
                        let pk: [u8; 4] = rt.frame[proto::PAIR_ID].try_into().unwrap();
                        if let Some(rc) = cams.get(&pk) {
                            rc.hub.set_monitor_image(img, now);
                        } else if let Some(hub) = state.hub_for_pair(&proto::pair_id_hex(rt.frame)) {
                            hub.set_monitor_image(img, now);
                        }
                        continue;
                    }
                    if !proto::is_camera(rt.frame) {
                        continue;
                    }

                    packets += 1;
                    if let Some(dbm) = rt.dbm {
                        if rssi_window.len() >= RSSI_WINDOW {
                            rssi_window.pop_front();
                        }
                        rssi_window.push_back(dbm);
                    }

                    let pk: [u8; 4] = rt.frame[proto::PAIR_ID].try_into().unwrap();
                    let rc = cams.entry(pk).or_insert_with(|| {
                        let pair_id = proto::pair_id_hex(rt.frame);
                        RadioCam {
                            hub: state.get_or_create_hub(&pair_id),
                            reasm: Reassembler::new(cfg.hold),
                            last_touch: now - Duration::from_secs(1),
                            last_cam_status: now - Duration::from_secs(1),
                        }
                    });

                    if now.saturating_duration_since(rc.last_cam_status) >= Duration::from_millis(250) {
                        if let Some(cs) = proto::CameraStatus::parse(rt.frame) {
                            rc.hub.set_camera_status(cs);
                            rc.last_cam_status = now;
                        }
                    }

                    frames_out.clear();
                    let units = rc.reasm.add_packet(t_sec, rt.frame, &mut frames_out);
                    if units > 0 {
                        video_pkts += 1;
                    } else if now.saturating_duration_since(rc.last_touch) >= Duration::from_millis(250) {
                        rc.hub.touch_seen(now, &rc.reasm.stats);
                        rc.last_touch = now;
                    }

                    for cf in frames_out.drain(..) {
                        rc.hub.push_frame(cf, &rc.reasm.stats, now);
                    }
                }
            }

            if now.saturating_duration_since(last_flush) >= FLUSH_INTERVAL {
                last_flush = now;
                let t_sec = now.saturating_duration_since(start_epoch).as_secs_f64();
                for rc in cams.values_mut() {
                    frames_out.clear();
                    rc.reasm.flush(t_sec, false, &mut frames_out);
                    for cf in frames_out.drain(..) {
                        rc.hub.push_frame(cf, &rc.reasm.stats, now);
                    }
                }
            }

            if now.saturating_duration_since(last_status) >= STATUS_INTERVAL {
                last_status = now;
                let rssi_med = if rssi_window.is_empty() {
                    None
                } else {
                    let mut v: Vec<i8> = rssi_window.iter().copied().collect();
                    v.sort_unstable();
                    Some(v[v.len() / 2])
                };
                publish_emu_snapshots(&state, &emulator);
                let emu_st = if emulator.is_empty() {
                    None
                } else {
                    Some(EmulatorStatus {
                        phase: emulator.summary_phase().as_str().to_string(),
                        ack: emulator.first_ack(),
                        sent: emulator.sent,
                    })
                };
                let mut r = state.radio.write().unwrap();
                r.packets = packets;
                r.video = video_pkts;
                r.rssi_dbm = rssi_med;
                r.emulator = emu_st;
            }
        }

        unsafe {
            libc::close(fd);
        }
        if !state.shutdown.load(Ordering::Relaxed) {
            std::thread::sleep(RETRY_DELAY);
        }
    }
}

/// List recorded `.mp4` files for a camera under `<data_dir>/recordings/<cam>/`.
#[derive(Debug, Clone, Serialize)]
pub struct RecordingInfo {
    pub file: String,
    pub start: String,
    pub size: u64,
    pub duration: f64,
}

pub fn list_recordings(data_dir: &Path, cam: &str) -> Vec<RecordingInfo> {
    if !is_safe_cam_name(cam) {
        return Vec::new();
    }
    let dir = data_dir.join("recordings").join(cam);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("mp4") {
            continue;
        }
        let Ok(fname) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size = meta.len();
        if size < MIN_RECORDING_BYTES {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::now());
        let start_dt = parse_recording_filename_time(&fname).unwrap_or_else(|| {
            DateTime::<Utc>::from(mtime)
        });
        let end_dt = DateTime::<Utc>::from(mtime);
        let dur = (end_dt - start_dt).num_seconds().max(1) as f64;
        out.push(RecordingInfo {
            file: fname,
            start: start_dt.to_rfc3339(),
            size,
            duration: dur,
        });
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    out
}

fn parse_recording_filename_time(fname: &str) -> Option<DateTime<Utc>> {
    let stem = fname.strip_suffix(".mp4")?;
    // Supports "2026-04-16_12-00-00" or MediaMTX-style "2026-04-16_12-00-00-123456"
    let base = if stem.len() >= 19 { &stem[..19] } else { stem };
    let naive = chrono::NaiveDateTime::parse_from_str(base, "%Y-%m-%d_%H-%M-%S").ok()?;
    naive
        .and_local_timezone(Local)
        .single()
        .map(|dt| dt.with_timezone(&Utc))
}

pub fn is_safe_cam_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn is_safe_filename(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.ends_with(".mp4")
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn disk_limit_prunes_oldest_across_cameras_and_skips_active() {
        let base = std::env::temp_dir().join(format!(
            "pwifi_prune_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cam1 = base.join("cam1");
        let cam2 = base.join("cam2");
        fs::create_dir_all(&cam1).unwrap();
        fs::create_dir_all(&cam2).unwrap();

        let f_oldest = cam2.join("2026-01-01_00-00-00.mp4");
        let f_second = cam1.join("2026-01-01_00-10-00.mp4");
        let f_third = cam1.join("2026-01-01_00-20-00.mp4");
        let f_active = cam1.join("2026-01-01_00-30-00.mp4");
        for (p, sz) in [
            (&f_oldest, 2000usize),
            (&f_second, 3000usize),
            (&f_third, 4000usize),
            (&f_active, 5000usize),
        ] {
            fs::write(p, vec![0xab; sz]).unwrap();
        }

        // Backdate files with distinct mtimes (via libc::utimes on unix) so ordering is deterministic.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let set_age = |p: &Path, secs_ago: i64| {
                let c = CString::new(p.as_os_str().as_bytes()).unwrap();
                let now_s = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64;
                let tv = [
                    libc::timeval {
                        tv_sec: (now_s - secs_ago) as _,
                        tv_usec: 0,
                    },
                    libc::timeval {
                        tv_sec: (now_s - secs_ago) as _,
                        tv_usec: 0,
                    },
                ];
                unsafe {
                    libc::utimes(c.as_ptr(), tv.as_ptr());
                }
            };
            set_age(&f_oldest, 400);
            set_age(&f_second, 300);
            set_age(&f_third, 200);
            set_age(&f_active, 100);
        }

        // Simulate filesystem starting at 84% used and dropping 3% per deleted file:
        // needs 2 deletions (84 -> 81 -> 78 < 80).
        let used_pct = Cell::new(84.0f64);
        let calls = Cell::new(0usize);
        let (deleted, freed) =
            prune_oldest_while_over_limit(&base, Some(&f_active), || {
                let n = calls.get();
                // First call is entry check; subsequent calls happen before each candidate.
                let over = used_pct.get() >= 80.0;
                if n > 0 && over {
                    used_pct.set(used_pct.get() - 3.0);
                }
                calls.set(n + 1);
                over
            });

        assert_eq!(deleted, 2);
        assert_eq!(freed, 5000);
        assert!(!f_oldest.exists(), "oldest file (cam2) should be pruned first");
        assert!(!f_second.exists(), "second oldest (cam1) should be pruned second");
        assert!(f_third.exists(), "newer file should remain once under 80%");
        assert!(f_active.exists(), "active file must never be pruned");

        let _ = fs::remove_dir_all(&base);
    }
}
