use crate::proto::{
    get_u32, is_camera, is_monitor, put_u16, put_u32, ring_add, ring_dist, VideoPacket, ADDR1,
    ADDR2, ADDR2_ROLE, ADDR2_SEQ, ADDR3, CAMERA_STATUS_ECHO, CAMERA_STATUS_LEN, DOT11_HDR_LEN,
    DURATION, FC_CTS, FC_MONITOR, MONITOR_TAG, PAIR_ID, RING_UNITS, RING_WINDOW, TAG_RING_END,
    UNIT_MASK,
};
use crate::radiotap::{read_pcap_records, RATE_CCK, RATE_OFDM};
use std::io;
use std::time::{Duration, Instant};

/// Layout of the monitor's poll frame (148 bytes, management subtype 11).
/// Offsets are from the start of the body; `docs/protocol.md` has the table.
mod poll {
    use std::ops::Range;

    pub const LEN: usize = 148;

    /// u8 poll counter at +0; +1 is RF command code (must be 0 during normal polling).
    pub const COUNTER: usize = 0;
    /// `0xc0 | slot`.
    pub const SLOT: usize = 4;
    pub const SLOT_BASE: u8 = 0xc0;
    /// `1` once the camera has been heard.
    pub const HEARD: usize = 5;
    /// Two u16 of unknown meaning: `0` while searching, `0x0ffe` and `0x1000` once linked.
    pub const UNKNOWN_6: usize = 6;
    pub const UNKNOWN_8: usize = 8;
    /// u16: microseconds until the camera's reply window.
    pub const REPLY_COUNTDOWN: usize = 10;
    /// u16: `0x0555` while searching, `0x1555` once linked. The camera firmware
    /// reads this as its image-control field.
    pub const IMAGE_CTRL: usize = 16;
    /// u32 microsecond timer.
    pub const TIMER_US: usize = 20;
    /// Unknown, `0x0d` in every capture.
    pub const UNKNOWN_24: usize = 24;
    /// Bit `0x20` asks the camera for a key frame about once a second.
    pub const IDR_REQUEST: usize = 26;
    pub const IDR_REQUEST_BIT: u8 = 0x20;
    /// Link state for this slot.
    pub const LINK_STATE: usize = 28;
    /// `0x0d` while searching, `0x8d` once linked.
    pub const LINK_FLAGS: usize = 30;
    /// u32 down-counter; the camera echoes it in its status frames.
    pub const TOKEN: usize = 32;
    /// u16 video height, then u16 width.
    pub const VIDEO_HEIGHT: usize = 36;
    pub const VIDEO_WIDTH: usize = 38;
    /// Eight bytes, `ff 00 0a ff 00 80 00 00` when linked; byte 41 is the echo.
    pub const TRAILER: Range<usize> = 40..48;
    /// The byte at body +53 of the camera's latest status frame, echoed back.
    pub const ECHO: usize = 41;
    /// u16: the next unit expected (first hole), with `ACK_VALID` set.
    pub const ACK_CURSOR: usize = 44;
    pub const ACK_VALID: u16 = 0x8000;
    /// u16: the highest unit received so far.
    pub const ACK_HIGHEST: usize = 46;
    /// Selective-ACK bitmap.
    pub const SACK: Range<usize> = 48..48 + super::SACK_LEN;

    pub const LINK_NONE: u8 = 0;
    pub const LINK_HEARD: u8 = 1;
    pub const LINK_UP: u8 = 3;

    pub const FLAGS_SEARCHING: u8 = 0x0d;
    pub const FLAGS_LINKED: u8 = 0x8d;
    pub const IMAGE_CTRL_SEARCHING: u16 = 0x0555;
    pub const IMAGE_CTRL_LINKED: u16 = 0x1555;

    /// Each poll goes out twice: at 5.5 Mb/s CCK with countdown 712 and the
    /// long duration, then at 6 Mb/s OFDM with countdown 800 and the short one.
    pub const COUNTDOWN_CCK: u16 = 712;
    pub const COUNTDOWN_OFDM: u16 = 800;
    pub const DURATION_LONG: u16 = 0x013a;
    pub const DURATION_SHORT: u16 = 0x003c;

    /// addr2[0] steps by this every poll; the camera re-reads the control
    /// block only when its high nibble changes.
    pub const SEQ_STEP: u8 = 0x10;
    /// addr2[1] of every monitor frame.
    pub const ROLE_MONITOR: u8 = 0xa0;

    /// Discovery polls go to this addr1 and carry an all-zero pair ID.
    pub const DISCOVERY_ADDR1: [u8; 6] = [0x01, 0, 0, 0, 0, 0];
    pub const DISCOVERY_ADDR2: [u8; 6] = [0x00, ROLE_MONITOR, 0, 0, 0, 0];
    pub const DISCOVERY_TRAILER: [u8; 8] = [0xff, 0x00, 0x00, 0xff, 0x00, 0x80, 0x00, 0x00];
}

/// The monitor's CTS that follows each linked poll.
mod cts {
    pub const LEN: usize = 10;
    /// Duration field: the time reserved for the camera's answer.
    pub const DURATION_US: u16 = 354;
}

/// Reply-window countdowns (µs) of the 14-poll search burst, in order.
const SEARCH_COUNTDOWNS: [u16; 14] = [
    4984, 5072, 4625, 4360, 3913, 3648, 3201, 2936, 2489, 2224, 1777, 1512, 1065, 800,
];

/// 288-bit selective-ACK bitmap, aligned down to a multiple of 8 units.
const SACK_LEN: usize = 36;
const SACK_UNITS: u16 = (SACK_LEN * 8) as u16;

/// Discovery frames kept from a template capture.
const MAX_DISCOVERY_TEMPLATES: usize = 32;

/// Values copied from a linked poll in a capture, used when synthesizing
/// templates without one. Their meaning is not known.
mod synth {
    pub const COUNTER: u32 = 211;
    pub const ADDR2_SEQ: u8 = 0xe0;
    pub const UNKNOWN_6: u16 = 0x0ffe;
    pub const UNKNOWN_8: u16 = 0x1000;
    pub const TIMER_US: u32 = 0x0010_0000;
    pub const TOKEN: u32 = 0xffef_ffff;
    pub const TRAILER: [u8; 8] = [0xff, 0x00, 0x0a, 0xff, 0x00, 0x80, 0x00, 0x00];
    pub const VIDEO_HEIGHT: u16 = 720;
    pub const VIDEO_WIDTH: u16 = 1280;
}

// Timing.
/// Gap between the frames of a search or discovery burst.
const BURST_GAP: Duration = Duration::from_micros(500);
/// Gap between the CCK and the OFDM copy of a linked poll...
const COPY_GAP: Duration = Duration::from_micros(550);
/// ...and between the OFDM copy and the CTS.
const CTS_GAP: Duration = Duration::from_micros(400);
/// Poll period while searching or heard when no other camera is linked.
const SEARCH_PERIOD: Duration = Duration::from_micros(7300);
/// Search probe period for an offline slot while another camera is actively streaming.
/// Keeps a missing 2nd/3rd/4th camera to <7% airtime while still linking within ~150 ms on power-on.
const BACKGROUND_SEARCH_PERIOD: Duration = Duration::from_millis(100);
/// Minimum air-time window reserved after polling one slot before switching to a different slot,
/// so the polled camera has time to begin replying inside its 800 µs + CTS window.
const MULTI_REPLY_GUARD: Duration = Duration::from_micros(3500);
/// Time spent in the heard state before switching to linked polls.
const HEARD_DWELL: Duration = Duration::from_millis(50);
/// Pause before the first linked poll.
const LINK_SETTLE: Duration = Duration::from_millis(25);
/// A linked camera silent this long is searched for again.
const QUIET_TIMEOUT: Duration = Duration::from_millis(2000);
/// Before transmitting a poll, wait until the previous one has left the radio and
/// no camera frame has arrived for this long...
const CHANNEL_QUIET: Duration = Duration::from_micros(1000);
/// ...but never longer than this.
const MAX_TX_WAIT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Search,
    Heard,
    Linked,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Search => "searching",
            Phase::Heard => "heard",
            Phase::Linked => "linked",
        }
    }
}

/// 2048-unit in-order received bitmap, matching the vendor monitor's receiver.
#[derive(Debug, Clone)]
pub struct Received {
    pub bits: [u8; RING_UNITS as usize / 8],
    pub cursor: Option<u16>,
    pub highest: Option<u16>,
}

impl Default for Received {
    fn default() -> Self {
        Self {
            bits: [0u8; RING_UNITS as usize / 8],
            cursor: None,
            highest: None,
        }
    }
}

impl Received {
    fn is_set(&self, u: u16) -> bool {
        (self.bits[(u >> 3) as usize] & (1 << (u & 7))) != 0
    }

    pub fn accept(&mut self, unit: u16, span: u16) {
        for i in 0..span {
            let u = ring_add(unit, i);
            let cur = *self.cursor.get_or_insert(u);
            if self.highest.is_none() {
                self.highest = Some(u);
            }
            if ring_dist(cur, u) >= RING_WINDOW {
                continue;
            }
            self.bits[(u >> 3) as usize] |= 1 << (u & 7);
            if let Some(hi) = self.highest {
                let d = ring_dist(hi, u);
                if d != 0 && d < RING_WINDOW {
                    self.highest = Some(u);
                }
            }
        }
        self.advance();
    }

    fn advance(&mut self) {
        while let Some(cur) = self.cursor {
            if !self.is_set(cur) {
                return;
            }
            self.bits[(cur >> 3) as usize] &= !(1u8 << (cur & 7));
            self.cursor = Some(ring_add(cur, 1));
        }
    }

    /// The last unit of the contiguous run (cursor - 1).
    pub fn ack(&self) -> Option<u16> {
        self.cursor.map(|c| c.wrapping_sub(1) & UNIT_MASK)
    }

    pub fn sack_bytes(&self, cursor: u16) -> [u8; SACK_LEN] {
        let base = cursor & !7;
        let mut out = [0u8; SACK_LEN];
        for k in 0..SACK_UNITS {
            if self.is_set(ring_add(base, k)) {
                out[(k >> 3) as usize] |= 1 << (k & 7);
            }
        }
        out
    }
}

/// Parse `N` hex bytes, allowing `:` or `-` separators.
fn parse_hex_bytes<const N: usize>(s: &str, what: &str) -> Result<[u8; N], String> {
    let hex: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != N * 2 {
        return Err(format!("invalid {}-byte {} '{}'", N, what, s));
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("invalid hex in '{}'", s))?;
    }
    Ok(out)
}

pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    parse_hex_bytes(s, "address")
}

pub fn parse_pair_id(s: &str) -> Result<[u8; 4], String> {
    parse_hex_bytes(s, "pair id")
}

#[derive(Clone)]
pub struct Templates {
    pub discovery: Vec<Vec<u8>>,
    pub search: Vec<u8>,
    pub heard: Vec<u8>,
    pub linked: Vec<u8>,
    pub cts: Vec<u8>,
}

fn body(f: &[u8]) -> &[u8] {
    &f[DOT11_HDR_LEN..]
}

fn body_mut(f: &mut [u8]) -> &mut [u8] {
    &mut f[DOT11_HDR_LEN..]
}

/// Bursts alternate CCK (long duration) and OFDM (short duration) frames.
fn alternate_duration(i: usize) -> u16 {
    match i % 2 {
        0 => poll::DURATION_LONG,
        _ => poll::DURATION_SHORT,
    }
}

fn alternate_rate(i: usize) -> u8 {
    match i % 2 {
        0 => RATE_CCK,
        _ => RATE_OFDM,
    }
}

fn derive_from_linked(linked: &[u8], cam: [u8; 6]) -> Templates {
    let linked = linked[..poll::LEN].to_vec();
    let make_state = |link_state: u8| {
        let mut g = linked.clone();
        put_u16(&mut g, DURATION.start, poll::DURATION_LONG);
        let b = body_mut(&mut g);
        b[poll::HEARD] = 0;
        b[poll::UNKNOWN_8 + 1] = 0; // high byte: 0x1000 becomes 0
        put_u16(b, poll::REPLY_COUNTDOWN, SEARCH_COUNTDOWNS[0]);
        b[poll::LINK_STATE] = link_state;
        b[poll::LINK_FLAGS] = poll::FLAGS_SEARCHING;
        g
    };

    let mut discovery = Vec::with_capacity(SEARCH_COUNTDOWNS.len());
    for (i, &cd) in SEARCH_COUNTDOWNS.iter().enumerate() {
        let mut g = linked.clone();
        put_u16(&mut g, DURATION.start, alternate_duration(i));
        g[ADDR1].copy_from_slice(&poll::DISCOVERY_ADDR1);
        g[ADDR2].copy_from_slice(&poll::DISCOVERY_ADDR2);
        let b = body_mut(&mut g);
        b[poll::HEARD] = 0;
        b[poll::UNKNOWN_6..poll::UNKNOWN_8 + 2].fill(0);
        put_u16(b, poll::REPLY_COUNTDOWN, cd);
        put_u16(b, poll::IMAGE_CTRL, poll::IMAGE_CTRL_SEARCHING);
        b[poll::LINK_STATE] = poll::LINK_NONE;
        b[poll::LINK_FLAGS] = poll::FLAGS_SEARCHING;
        b[poll::TRAILER].copy_from_slice(&poll::DISCOVERY_TRAILER);
        discovery.push(g);
    }

    // CTS to the camera: frame control, duration, receiver address (group bit clear).
    let mut cts = Vec::with_capacity(cts::LEN);
    cts.extend_from_slice(&[FC_CTS, 0x00]);
    cts.extend_from_slice(&cts::DURATION_US.to_le_bytes());
    cts.push(cam[0] & !1);
    cts.extend_from_slice(&cam[1..6]);

    Templates {
        discovery,
        search: make_state(poll::LINK_NONE),
        heard: make_state(poll::LINK_HEARD),
        linked,
        cts,
    }
}

pub fn load_templates_from_pcap(path: &str, cam: [u8; 6]) -> io::Result<Templates> {
    let recs = read_pcap_records(path)?;
    let mut discovery = Vec::new();
    let mut search = None;
    let mut heard = None;
    let mut linked = None;
    let mut cts = None;

    for r in recs {
        let f = r.frame;
        if f.len() >= poll::LEN && is_monitor(&f) {
            if f[ADDR1] == poll::DISCOVERY_ADDR1 {
                if discovery.len() < MAX_DISCOVERY_TEMPLATES {
                    discovery.push(f[..poll::LEN].to_vec());
                }
                continue;
            }
            if f[ADDR1] != cam {
                continue;
            }
            let b = body(&f);
            let (state, heard_flag) = (b[poll::LINK_STATE], b[poll::HEARD]);
            if state == poll::LINK_NONE && heard_flag == 0 && search.is_none() {
                search = Some(f[..poll::LEN].to_vec());
            } else if state == poll::LINK_HEARD && heard.is_none() {
                heard = Some(f[..poll::LEN].to_vec());
            } else if heard_flag == 1 && state == poll::LINK_UP && linked.is_none() {
                linked = Some(f[..poll::LEN].to_vec());
            }
        } else if f.len() >= cts::LEN && f[0] == FC_CTS && cts.is_none() {
            let mut target_cts = cam;
            target_cts[0] &= !1;
            if f[4..10] == target_cts {
                cts = Some(f[..cts::LEN].to_vec());
            }
        }
    }

    let linked = linked.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no linked MR6612 frame for target camera in {}", path),
        )
    })?;

    let mut t = derive_from_linked(&linked, cam);
    if !discovery.is_empty() {
        t.discovery = discovery;
    }
    if let Some(s) = search {
        t.search = s;
    }
    if let Some(h) = heard {
        t.heard = h;
    }
    if let Some(c) = cts {
        t.cts = c;
    }
    Ok(t)
}

/// Synthesize templates directly from camera addr1 + 4-byte pair ID (no pcap required).
pub fn synthesize_templates(cam: [u8; 6], pair: [u8; 4], slot: u8) -> Templates {
    let mut f = vec![0u8; poll::LEN];
    f[0] = FC_MONITOR;
    f[1] = 0x00;
    put_u16(&mut f, DURATION.start, poll::DURATION_LONG);
    f[ADDR1].copy_from_slice(&cam);
    f[ADDR2_SEQ] = synth::ADDR2_SEQ;
    f[ADDR2_ROLE] = poll::ROLE_MONITOR;
    f[PAIR_ID].copy_from_slice(&pair);
    f[ADDR3].copy_from_slice(MONITOR_TAG);
    let b = body_mut(&mut f);
    put_u32(b, poll::COUNTER, synth::COUNTER);
    b[poll::SLOT] = poll::SLOT_BASE | (slot & 0x0f);
    b[poll::HEARD] = 1;
    put_u16(b, poll::UNKNOWN_6, synth::UNKNOWN_6);
    put_u16(b, poll::UNKNOWN_8, synth::UNKNOWN_8);
    put_u16(b, poll::REPLY_COUNTDOWN, poll::COUNTDOWN_CCK);
    put_u16(b, poll::IMAGE_CTRL, poll::IMAGE_CTRL_LINKED);
    put_u32(b, poll::TIMER_US, synth::TIMER_US);
    b[poll::UNKNOWN_24] = 0x0d;
    b[poll::IDR_REQUEST] = 0x00;
    b[poll::LINK_STATE] = poll::LINK_UP;
    b[poll::LINK_FLAGS] = poll::FLAGS_LINKED;
    put_u32(b, poll::TOKEN, synth::TOKEN);
    put_u16(b, poll::VIDEO_HEIGHT, synth::VIDEO_HEIGHT);
    put_u16(b, poll::VIDEO_WIDTH, synth::VIDEO_WIDTH);
    b[poll::TRAILER].copy_from_slice(&synth::TRAILER);
    derive_from_linked(&f, cam)
}

#[derive(Clone)]
pub struct EmulatorConfig {
    pub request_idr: bool,
    pub sack_on: bool,
    pub interval_us: u64,
}

impl Default for EmulatorConfig {
    fn default() -> Self {
        Self {
            request_idr: false,
            sack_on: true,
            interval_us: 7500,
        }
    }
}

/// Desired state for one emulated camera, passed into `MonitorEmulator::sync_targets`.
#[derive(Clone)]
pub struct EmulatorTarget {
    pub pair_id: String,
    pub templates: Templates,
    pub image_ctrl: crate::proto::ImageSettings,
}

/// Snapshot of one emulated camera slot for `/api/status`.
#[derive(Debug, Clone)]
pub struct SlotSnapshot {
    pub pair_id: String,
    pub phase: Phase,
    pub ack: Option<u16>,
    pub sent: u64,
}

/// Per-camera link state, ACK bitmap, and counters inside `MonitorEmulator`.
struct EmulatorSlot {
    pair_bytes: [u8; 4],
    pair_id: String,
    cam_addr1: [u8; 6],
    tmap: Templates,
    slot_num: u8,
    image_ctrl: crate::proto::ImageSettings,
    cnt: u8,
    n: u8,
    echo: u8,
    rx_state: Received,
    phase: Phase,
    phase_at: Instant,
    quiet_since: Instant,
    next_poll: Instant,
    seen_since_tick: bool,
    sent: u64,
}

impl EmulatorSlot {
    fn new(target: &EmulatorTarget, now: Instant) -> Self {
        let b = body(&target.templates.linked);
        let slot_num = b[poll::SLOT] & 0x0f;
        let n = target.templates.linked[ADDR2_SEQ];
        let echo = b[poll::ECHO];
        let mut pair_bytes = [0u8; 4];
        pair_bytes.copy_from_slice(&target.templates.linked[PAIR_ID]);
        let mut cam_addr1 = [0u8; 6];
        cam_addr1.copy_from_slice(&target.templates.linked[ADDR1]);
        Self {
            pair_bytes,
            pair_id: target.pair_id.clone(),
            cam_addr1,
            tmap: target.templates.clone(),
            slot_num,
            image_ctrl: target.image_ctrl,
            cnt: 1,
            n,
            echo,
            rx_state: Received::default(),
            phase: Phase::Search,
            phase_at: now,
            quiet_since: now,
            next_poll: now,
            seen_since_tick: false,
            sent: 0,
        }
    }

    fn patch_poll(
        &self,
        base: &[u8],
        countdown: Option<u16>,
        n: u8,
        ack: Option<u16>,
        us: u32,
        token: u32,
        cfg: &EmulatorConfig,
    ) -> [u8; poll::LEN] {
        let mut f = [0u8; poll::LEN];
        f.copy_from_slice(&base[..poll::LEN]);
        if let Some(cd) = countdown {
            let dur = if cd == poll::COUNTDOWN_CCK {
                poll::DURATION_LONG
            } else {
                poll::DURATION_SHORT
            };
            put_u16(&mut f, DURATION.start, dur);
            put_u16(body_mut(&mut f), poll::REPLY_COUNTDOWN, cd);
        }
        f[ADDR2_SEQ] = n;
        let b = body_mut(&mut f);
        b[poll::SLOT] = poll::SLOT_BASE | (self.slot_num & 0x0f);
        // Body +0 is a u8 poll counter; body +1 is the RF command code (must be 0
        // during normal polling or the camera's FUN_a00b5248 skips ISP settings).
        b[poll::COUNTER] = self.cnt;
        b[poll::COUNTER + 1] = 0;
        b[poll::COUNTER + 2] = 0;
        b[poll::COUNTER + 3] = 0;
        put_u32(b, poll::TIMER_US, us);
        put_u32(b, poll::TOKEN, token);
        b[poll::ECHO] = self.echo;
        if b[poll::LINK_STATE] == poll::LINK_UP {
            put_u16(b, poll::IMAGE_CTRL, self.image_ctrl.encode_linked());
        }
        if cfg.request_idr {
            b[poll::IDR_REQUEST] |= poll::IDR_REQUEST_BIT;
        }
        if let Some(a) = ack {
            let a = a & UNIT_MASK;
            let cur = ring_add(a, 1);
            let hi = self.rx_state.highest.unwrap_or(a) & UNIT_MASK;
            put_u16(b, poll::ACK_CURSOR, poll::ACK_VALID | cur);
            put_u16(b, poll::ACK_HIGHEST, hi);
            if cfg.sack_on {
                if hi != a {
                    b[poll::SACK].copy_from_slice(&self.rx_state.sack_bytes(cur));
                } else {
                    b[poll::SACK].fill(0);
                }
            }
        }
        f
    }
}

/// Single-radio TDMA monitor emulator supporting 1..N cameras simultaneously.
///
/// With a single camera, timing is identical to the original single-slot emulator.
/// With multiple cameras, slots are polled round-robin on the shared channel-14 medium:
/// - Every camera keeps its own link state (`Search -> Heard -> Linked`), 2048-unit
///   ACK/SACK bitmap, poll counter, sequence nibble, echo byte, and ISP settings.
/// - Channel quiet detection and TX-completion echo gating are shared across the radio
///   so polling one camera never collides with another camera's video burst.
/// - Offline/searching slots back off to `BACKGROUND_SEARCH_PERIOD` while any other
///   camera is actively linked so they don't starve live video.
pub struct MonitorEmulator {
    cfg: EmulatorConfig,
    slots: Vec<EmulatorSlot>,
    rr_idx: usize,
    us: u32,
    token: u32,
    last_tick: Instant,
    last_air_rx: Instant,
    air_busy_until: Instant,
    last_tx_us: Option<u32>,
    tx_done_us: Option<u32>,
    last_tx_at: Instant,
    need_discovery: bool,
    pub sent: u64,
}

impl MonitorEmulator {
    pub fn new(cfg: EmulatorConfig) -> Self {
        let now = Instant::now();
        Self {
            cfg,
            slots: Vec::new(),
            rr_idx: 0,
            us: synth::TIMER_US,
            token: synth::TOKEN,
            last_tick: now,
            last_air_rx: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            air_busy_until: now,
            last_tx_us: None,
            tx_done_us: None,
            last_tx_at: now,
            need_discovery: false,
            sent: 0,
        }
    }

    /// Synchronize active camera slots with `targets`, preserving live link state
    /// and ACK bitmaps for cameras that remain enabled.
    pub fn sync_targets(&mut self, targets: &[EmulatorTarget], cfg: EmulatorConfig, now: Instant) {
        self.cfg = cfg;
        let was_empty = self.slots.is_empty();

        // Drop slots no longer in targets.
        self.slots
            .retain(|s| targets.iter().any(|t| t.pair_id == s.pair_id));

        // Update existing slots in-place or append newly added ones.
        for t in targets {
            if let Some(existing) = self.slots.iter_mut().find(|s| s.pair_id == t.pair_id) {
                existing.image_ctrl = t.image_ctrl;
                let new_slot = body(&t.templates.linked)[poll::SLOT] & 0x0f;
                let mut new_addr1 = [0u8; 6];
                new_addr1.copy_from_slice(&t.templates.linked[ADDR1]);
                if existing.slot_num != new_slot || existing.cam_addr1 != new_addr1 {
                    existing.slot_num = new_slot;
                    existing.cam_addr1 = new_addr1;
                    existing.tmap = t.templates.clone();
                }
            } else {
                if was_empty && self.slots.is_empty() {
                    let b = body(&t.templates.linked);
                    self.us = get_u32(b, poll::TIMER_US);
                    self.token = get_u32(b, poll::TOKEN);
                    self.last_tick = now;
                }
                let slot = EmulatorSlot::new(t, now);
                eprintln!(
                    "pwifi: monitor emulator added camera pair {} (slot {})",
                    slot.pair_id, slot.slot_num
                );
                self.slots.push(slot);
            }
        }

        if self.slots.is_empty() {
            self.need_discovery = false;
            self.last_tx_us = None;
            self.rr_idx = 0;
        } else {
            if was_empty {
                self.need_discovery = true;
            }
            self.rr_idx %= self.slots.len();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn summary_phase(&self) -> Phase {
        if self.slots.iter().any(|s| s.phase == Phase::Linked) {
            Phase::Linked
        } else if self.slots.iter().any(|s| s.phase == Phase::Heard) {
            Phase::Heard
        } else {
            Phase::Search
        }
    }

    pub fn first_ack(&self) -> Option<u16> {
        self.slots.iter().find_map(|s| s.rx_state.ack())
    }

    pub fn slot_snapshots(&self) -> Vec<SlotSnapshot> {
        self.slots
            .iter()
            .map(|s| SlotSnapshot {
                pair_id: s.pair_id.clone(),
                phase: s.phase,
                ack: s.rx_state.ack(),
                sent: s.sent,
            })
            .collect()
    }

    /// Feed every received frame (and mac80211 TX-completion echo) from the radio socket.
    pub fn on_rx_frame(&mut self, frame: &[u8], is_tx_echo: bool, now: Instant) {
        if frame.len() < DOT11_HDR_LEN {
            return;
        }
        if is_tx_echo && frame.len() >= poll::LEN && is_monitor(frame) {
            let b = body(frame);
            self.tx_done_us = Some(get_u32(b, poll::TIMER_US));
            return;
        }
        if !is_camera(frame) {
            return;
        }

        // Any camera packet on ch14 means the radio medium is currently active.
        let is_status = frame.len() == CAMERA_STATUS_LEN;
        let vid = if is_status {
            None
        } else {
            VideoPacket::parse(frame)
        };
        if is_status || vid.is_some() {
            self.last_air_rx = now;
        }

        // Route to the matching camera slot by 4-byte pair ID (zero allocation).
        let pk = &frame[PAIR_ID];
        let Some(slot) = self.slots.iter_mut().find(|s| s.pair_bytes[..] == *pk) else {
            return;
        };

        slot.quiet_since = now;
        slot.seen_since_tick = true;

        if is_status {
            slot.echo = body(frame)[CAMERA_STATUS_ECHO];
        } else if let Some(pkt) = vid {
            let unit = pkt.first_unit;
            let mut span = pkt.n_units() as u16;
            for k in 0..pkt.n_units() {
                if pkt.unit(k).starts_with(TAG_RING_END) {
                    // The rest of the ring up to unit 0 is padding: count it as received.
                    span = span.max(RING_UNITS - unit);
                    break;
                }
            }
            if span > 0 {
                slot.rx_state.accept(unit, span);
            }
        }
    }

    fn send_burst<F, W>(
        slot: &mut EmulatorSlot,
        tmpl: &[u8],
        us: u32,
        token: u32,
        cfg: &EmulatorConfig,
        send_fn: &mut F,
        wait_fn: &mut W,
    ) -> (u64, Instant)
    where
        F: FnMut(&[u8], Option<u8>),
        W: FnMut(Duration) -> Instant,
    {
        let mut count = 0u64;
        let mut cur_now = Instant::now();
        for (i, &cd) in SEARCH_COUNTDOWNS.iter().enumerate() {
            let mut f = slot.patch_poll(tmpl, Some(cd), slot.n, None, us, token, cfg);
            put_u16(&mut f, DURATION.start, alternate_duration(i));
            send_fn(&f, Some(alternate_rate(i)));
            slot.n = slot.n.wrapping_add(poll::SEQ_STEP);
            slot.sent += 1;
            count += 1;
            cur_now = wait_fn(BURST_GAP);
        }
        (count, cur_now)
    }

    /// Run one step of the multi-camera monitor state machine when due.
    /// Returns the exact poll timeout hint in microseconds (never busy-spins).
    pub fn tick<F>(&mut self, now: Instant, send_fn: F) -> u64
    where
        F: FnMut(&[u8], Option<u8>),
    {
        self.tick_with_clock(now, send_fn, |d| {
            std::thread::sleep(d);
            Instant::now()
        })
    }

    fn tick_with_clock<F, W>(&mut self, now: Instant, mut send_fn: F, mut wait_fn: W) -> u64
    where
        F: FnMut(&[u8], Option<u8>),
        W: FnMut(Duration) -> Instant,
    {
        if self.slots.is_empty() {
            return 5_000;
        }

        // 1. Broadcast discovery burst on startup (or if all cameras dropped).
        if self.need_discovery {
            self.need_discovery = false;
            let disc = self.slots[0].tmap.discovery.clone();
            let mut cur_now = now;
            for (i, f) in disc.iter().enumerate() {
                let pkt = self.slots[0].patch_poll(
                    f,
                    None,
                    f[ADDR2_SEQ],
                    None,
                    self.us,
                    self.token,
                    &self.cfg,
                );
                send_fn(&pkt, Some(alternate_rate(i)));
                cur_now = wait_fn(BURST_GAP);
            }
            for s in &mut self.slots {
                s.next_poll = cur_now;
            }
            self.air_busy_until = cur_now;
            return 500;
        }

        // 2. Check quiet timeouts on any linked slot.
        let mut any_dropped = false;
        for s in &mut self.slots {
            if s.phase == Phase::Linked
                && now.saturating_duration_since(s.quiet_since) > QUIET_TIMEOUT
            {
                eprintln!(
                    "pwifi: emulator camera {} (slot {}) went quiet, searching again",
                    s.pair_id, s.slot_num
                );
                s.phase = Phase::Search;
                s.phase_at = now;
                s.rx_state = Received::default();
                s.next_poll = now;
                any_dropped = true;
            }
        }
        let any_linked = self.slots.iter().any(|s| s.phase == Phase::Linked);
        if any_dropped && !any_linked {
            self.last_tx_us = None;
            self.need_discovery = true;
            return 500;
        }

        // 3. Find the next due slot in round-robin order (or earliest upcoming deadline).
        let n_slots = self.slots.len();
        let mut due_idx: Option<usize> = None;
        let mut earliest_next: Option<Instant> = None;
        for offset in 0..n_slots {
            let idx = (self.rr_idx + offset) % n_slots;
            let np = self.slots[idx].next_poll;
            if now >= np {
                due_idx = Some(idx);
                break;
            }
            earliest_next = Some(match earliest_next {
                Some(e) => e.min(np),
                None => np,
            });
        }

        let Some(idx) = due_idx else {
            let wake = earliest_next.unwrap_or(now);
            let rem_us = wake.saturating_duration_since(now).as_micros() as u64;
            return rem_us.clamp(100, 10_000);
        };

        // 4. Shared radio medium gating (prevent collisions between slots and stale TX queues).
        if n_slots > 1 && now < self.air_busy_until {
            let rem_us = self
                .air_busy_until
                .saturating_duration_since(now)
                .as_micros() as u64;
            return rem_us.clamp(150, 5_000);
        }

        if any_linked {
            let tx_clear = self.last_tx_us.is_none() || self.tx_done_us == self.last_tx_us;
            let quiet_elapsed = now.saturating_duration_since(self.last_air_rx);
            let chan_quiet = quiet_elapsed >= CHANNEL_QUIET;
            let wait_expired = now.saturating_duration_since(self.last_tx_at) >= MAX_TX_WAIT;
            if !(tx_clear && chan_quiet) && !wait_expired {
                if !chan_quiet {
                    let rem = CHANNEL_QUIET.saturating_sub(quiet_elapsed).as_micros() as u64;
                    return rem.clamp(150, 1000);
                }
                return 500; // wait for TX-completion echo without spinning
            }
        }

        // 5. Advance shared monitor clock (guarantee unique `us` per poll for TX-echo matching).
        let dt_us = (now.saturating_duration_since(self.last_tick).as_micros() as u32).max(1);
        self.last_tick = now;
        self.us = self.us.wrapping_add(dt_us);
        self.token = self.token.wrapping_sub(dt_us);

        let other_linked = self
            .slots
            .iter()
            .enumerate()
            .any(|(i, s)| i != idx && s.phase == Phase::Linked);
        let cfg = self.cfg.clone();
        let us = self.us;
        let token = self.token;

        // 6. Execute state machine step for `self.slots[idx]`.
        let slot = &mut self.slots[idx];
        let seen = slot.seen_since_tick;
        slot.seen_since_tick = false;

        let end_now: Instant;
        let sent_now: u64;

        match slot.phase {
            Phase::Search => {
                let tmpl = slot.tmap.search.clone();
                let (c1, mut t1) =
                    Self::send_burst(slot, &tmpl, us, token, &cfg, &mut send_fn, &mut wait_fn);
                let mut total_c = c1;
                if seen {
                    let htmpl = slot.tmap.heard.clone();
                    let (c2, t2) = Self::send_burst(
                        slot,
                        &htmpl,
                        us,
                        token,
                        &cfg,
                        &mut send_fn,
                        &mut wait_fn,
                    );
                    total_c += c2;
                    t1 = t2;
                    slot.phase = Phase::Heard;
                    slot.phase_at = t1;
                    eprintln!(
                        "pwifi: emulator camera {} (slot {}) answered -> heard",
                        slot.pair_id, slot.slot_num
                    );
                }
                slot.cnt = slot.cnt.wrapping_add(1);
                slot.n = slot.n.wrapping_add(poll::SEQ_STEP);
                let period = if slot.phase == Phase::Search && other_linked {
                    BACKGROUND_SEARCH_PERIOD
                } else {
                    SEARCH_PERIOD
                };
                slot.next_poll = t1 + period;
                end_now = t1;
                sent_now = total_c;
            }
            Phase::Heard => {
                let htmpl = slot.tmap.heard.clone();
                let (c1, t1) =
                    Self::send_burst(slot, &htmpl, us, token, &cfg, &mut send_fn, &mut wait_fn);
                if now.saturating_duration_since(slot.phase_at) > HEARD_DWELL {
                    slot.phase = Phase::Linked;
                    slot.phase_at = t1;
                    slot.quiet_since = t1;
                    slot.next_poll = t1 + LINK_SETTLE;
                    eprintln!(
                        "pwifi: emulator camera {} (slot {}) linked, polling and acking",
                        slot.pair_id, slot.slot_num
                    );
                } else {
                    slot.next_poll = t1 + SEARCH_PERIOD;
                }
                slot.cnt = slot.cnt.wrapping_add(1);
                slot.n = slot.n.wrapping_add(poll::SEQ_STEP);
                end_now = t1;
                sent_now = c1;
            }
            Phase::Linked => {
                let ack = slot.rx_state.ack();
                let p_cck = slot.patch_poll(
                    &slot.tmap.linked,
                    Some(poll::COUNTDOWN_CCK),
                    slot.n,
                    ack,
                    us,
                    token,
                    &cfg,
                );
                let p_ofdm = slot.patch_poll(
                    &slot.tmap.linked,
                    Some(poll::COUNTDOWN_OFDM),
                    slot.n,
                    ack,
                    us,
                    token,
                    &cfg,
                );
                send_fn(&p_cck, Some(RATE_CCK));
                slot.sent += 1;
                let _ = wait_fn(COPY_GAP);
                send_fn(&p_ofdm, Some(RATE_OFDM));
                slot.sent += 1;
                let t_end = wait_fn(CTS_GAP);
                send_fn(&slot.tmap.cts, None);

                slot.cnt = slot.cnt.wrapping_add(1);
                slot.n = slot.n.wrapping_add(poll::SEQ_STEP);
                slot.next_poll = t_end + Duration::from_micros(cfg.interval_us);
                end_now = t_end;
                sent_now = 2;
            }
        }

        self.sent += sent_now;
        self.last_tx_us = Some(us);
        self.last_tx_at = end_now;
        self.air_busy_until = if n_slots > 1 {
            end_now + MULTI_REPLY_GUARD
        } else {
            end_now
        };
        // Advance round-robin pointer past the slot we just served.
        self.rr_idx = (idx + 1) % n_slots;

        // Compute exact next sleep timeout across all slots and the reply guard.
        let mut wake = self
            .slots
            .iter()
            .map(|s| s.next_poll)
            .min()
            .unwrap_or(end_now + Duration::from_micros(cfg.interval_us));
        if n_slots > 1 && wake < self.air_busy_until {
            wake = self.air_busy_until;
        }
        let rem_us = wake.saturating_duration_since(end_now).as_micros() as u64;
        rem_us.clamp(100, 10_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        CAMERA_TAG, FC_DATA, ImageSettings, KIND_VIDEO, TRANSPORT_FIRST_UNIT, TRANSPORT_HDR_LEN,
        TRANSPORT_KIND, UNIT_LEN,
    };

    fn make_target(mac: [u8; 6], pair: [u8; 4], slot: u8, isp: ImageSettings) -> EmulatorTarget {
        let templates = synthesize_templates(mac, pair, slot);
        let pair_id = crate::proto::pair_id_hex(&templates.linked);
        EmulatorTarget {
            pair_id,
            templates,
            image_ctrl: isp,
        }
    }

    fn fake_cam_status(pair: [u8; 4], echo_byte: u8) -> Vec<u8> {
        let mut f = vec![0u8; CAMERA_STATUS_LEN];
        f[0] = FC_DATA;
        f[PAIR_ID].copy_from_slice(&pair);
        f[ADDR3].copy_from_slice(CAMERA_TAG);
        f[DOT11_HDR_LEN + CAMERA_STATUS_ECHO] = echo_byte;
        f
    }

    fn fake_cam_video(pair: [u8; 4], first_unit: u16, n_units: usize) -> Vec<u8> {
        let mut f = vec![0u8; DOT11_HDR_LEN + TRANSPORT_HDR_LEN + n_units * UNIT_LEN];
        f[0] = FC_DATA;
        f[PAIR_ID].copy_from_slice(&pair);
        f[ADDR3].copy_from_slice(CAMERA_TAG);
        let b = &mut f[DOT11_HDR_LEN..];
        put_u16(b, TRANSPORT_FIRST_UNIT, first_unit);
        b[TRANSPORT_KIND].copy_from_slice(&KIND_VIDEO);
        f
    }

    #[test]
    fn two_cameras_link_and_round_robin_independently() {
        let mut sim = Instant::now();
        let t1 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x01],
            [0xaa, 0xbb, 0xcc, 0x01],
            0,
            ImageSettings {
                brightness: 7,
                ..Default::default()
            },
        );
        let t2 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x02],
            [0xaa, 0xbb, 0xcc, 0x02],
            1,
            ImageSettings {
                brightness: 3,
                flicker_50hz: true,
                ..Default::default()
            },
        );

        let mut emu = MonitorEmulator::new(EmulatorConfig::default());
        emu.sync_targets(&[t1.clone(), t2.clone()], EmulatorConfig::default(), sim);
        assert_eq!(emu.len(), 2);

        let mut tx_log: Vec<Vec<u8>> = Vec::new();
        fn step(
            emu: &mut MonitorEmulator,
            sim: &mut Instant,
            dt: Duration,
            tx_log: &mut Vec<Vec<u8>>,
        ) {
            *sim += dt;
            let now = *sim;
            let mut local_tx = Vec::new();
            emu.tick_with_clock(
                now,
                |frame, _| local_tx.push(frame.to_vec()),
                |d| {
                    *sim += d;
                    *sim
                },
            );
            // Echo back monitor polls as TX-completion so TX gate clears.
            for f in &local_tx {
                if f.len() >= poll::LEN && is_monitor(f) {
                    emu.on_rx_frame(f, true, *sim);
                }
            }
            tx_log.extend(local_tx);
        }

        // Discovery burst
        step(&mut emu, &mut sim, Duration::from_millis(1), &mut tx_log);
        assert!(tx_log.iter().any(|f| f[ADDR1] == poll::DISCOVERY_ADDR1));
        tx_log.clear();

        // Feed status frame from cam1 only; cam1 should move to Heard while cam2 stays Search.
        emu.on_rx_frame(&fake_cam_status([0xaa, 0xbb, 0xcc, 0x01], 0x42), false, sim);
        step(&mut emu, &mut sim, Duration::from_millis(5), &mut tx_log);
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps[0].phase, Phase::Heard);
        assert_eq!(snaps[1].phase, Phase::Search);

        // Advance past HEARD_DWELL -> cam1 becomes Linked, cam2 still Search.
        step(&mut emu, &mut sim, Duration::from_millis(60), &mut tx_log);
        // Second step serves cam1 (after rr_idx may have served cam2 first).
        step(&mut emu, &mut sim, Duration::from_millis(10), &mut tx_log);
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps[0].phase, Phase::Linked);
        assert_eq!(snaps[1].phase, Phase::Search);

        // Now cam2 wakes up and answers!
        emu.on_rx_frame(&fake_cam_status([0xaa, 0xbb, 0xcc, 0x02], 0x99), false, sim);
        for _ in 0..8 {
            step(&mut emu, &mut sim, Duration::from_millis(35), &mut tx_log);
        }
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps[0].phase, Phase::Linked);
        assert_eq!(snaps[1].phase, Phase::Linked);

        // Feed distinct video units to cam1 (units 0..3) and cam2 (units 10..12).
        emu.on_rx_frame(&fake_cam_video([0xaa, 0xbb, 0xcc, 0x01], 0, 3), false, sim);
        emu.on_rx_frame(&fake_cam_video([0xaa, 0xbb, 0xcc, 0x02], 10, 2), false, sim);
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps[0].ack, Some(2));
        assert_eq!(snaps[1].ack, Some(11));

        // Verify both cameras get linked polls with their own ISP settings, echo, and ACK.
        tx_log.clear();
        for _ in 0..4 {
            step(&mut emu, &mut sim, Duration::from_millis(6), &mut tx_log);
        }
        let c1_poll = tx_log
            .iter()
            .find(|f| f.len() == poll::LEN && f[PAIR_ID] == [0xaa, 0xbb, 0xcc, 0x01])
            .expect("cam1 linked poll");
        let c2_poll = tx_log
            .iter()
            .find(|f| f.len() == poll::LEN && f[PAIR_ID] == [0xaa, 0xbb, 0xcc, 0x02])
            .expect("cam2 linked poll");

        assert_eq!(body(c1_poll)[poll::ECHO], 0x42);
        assert_eq!(body(c2_poll)[poll::ECHO], 0x99);
        assert_eq!(
            crate::proto::get_u16(body(c1_poll), poll::IMAGE_CTRL),
            t1.image_ctrl.encode_linked()
        );
        assert_eq!(
            crate::proto::get_u16(body(c2_poll), poll::IMAGE_CTRL),
            t2.image_ctrl.encode_linked()
        );
        assert_eq!(
            crate::proto::get_u16(body(c1_poll), poll::ACK_CURSOR),
            poll::ACK_VALID | 3
        );
        assert_eq!(
            crate::proto::get_u16(body(c2_poll), poll::ACK_CURSOR),
            poll::ACK_VALID | 12
        );
    }

    #[test]
    fn sync_targets_hot_adds_and_removes_without_dropping_linked_camera() {
        let mut sim = Instant::now();
        let t1 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x01],
            [0xaa, 0xbb, 0xcc, 0x01],
            0,
            ImageSettings::default(),
        );
        let t2 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x02],
            [0xaa, 0xbb, 0xcc, 0x02],
            1,
            ImageSettings::default(),
        );

        let mut emu = MonitorEmulator::new(EmulatorConfig::default());
        emu.sync_targets(&[t1.clone()], EmulatorConfig::default(), sim);

        // Link cam1
        emu.tick_with_clock(sim, |_, _| {}, |d| {
            sim += d;
            sim
        });
        emu.on_rx_frame(&fake_cam_status([0xaa, 0xbb, 0xcc, 0x01], 0x11), false, sim);
        sim += Duration::from_millis(10);
        emu.tick_with_clock(sim, |_, _| {}, |d| {
            sim += d;
            sim
        });
        sim += Duration::from_millis(60);
        emu.tick_with_clock(sim, |_, _| {}, |d| {
            sim += d;
            sim
        });
        emu.on_rx_frame(&fake_cam_video([0xaa, 0xbb, 0xcc, 0x01], 5, 3), false, sim);
        assert_eq!(emu.slot_snapshots()[0].phase, Phase::Linked);
        assert_eq!(emu.slot_snapshots()[0].ack, Some(7));

        // Hot-add cam2 + update cam1 brightness: cam1 must stay Linked with ack=7!
        let mut t1_updated = t1.clone();
        t1_updated.image_ctrl.brightness = 9;
        emu.sync_targets(&[t1_updated, t2], EmulatorConfig::default(), sim);
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].phase, Phase::Linked);
        assert_eq!(snaps[0].ack, Some(7));
        assert_eq!(snaps[1].phase, Phase::Search);

        // Hot-remove cam2: cam1 stays Linked!
        emu.sync_targets(&[t1], EmulatorConfig::default(), sim);
        let snaps = emu.slot_snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].phase, Phase::Linked);
        assert_eq!(snaps[0].ack, Some(7));
    }

    #[test]
    fn searching_second_camera_backs_off_while_first_is_linked() {
        let mut sim = Instant::now();
        let t1 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x01],
            [0xaa, 0xbb, 0xcc, 0x01],
            0,
            ImageSettings::default(),
        );
        let t2 = make_target(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x02],
            [0xaa, 0xbb, 0xcc, 0x02],
            1,
            ImageSettings::default(),
        );
        let mut emu = MonitorEmulator::new(EmulatorConfig::default());
        emu.sync_targets(&[t1, t2], EmulatorConfig::default(), sim);

        // Force cam1 Linked, cam2 Search.
        sim += Duration::from_millis(5);
        emu.need_discovery = false;
        emu.slots[0].phase = Phase::Linked;
        emu.slots[0].quiet_since = sim;
        emu.slots[1].phase = Phase::Search;
        emu.rr_idx = 1; // let cam2 run its search probe first

        let mut sent = 0usize;
        emu.tick_with_clock(
            sim,
            |_, _| sent += 1,
            |d| {
                sim += d;
                sim
            },
        );
        assert_eq!(sent, SEARCH_COUNTDOWNS.len());
        // cam2 should have scheduled its next probe ~100 ms out (BACKGROUND_SEARCH_PERIOD).
        let delay = emu.slots[1].next_poll.saturating_duration_since(sim);
        assert!(
            delay >= Duration::from_millis(90),
            "expected background search backoff >= 90ms, got {:?}",
            delay
        );
    }
}
