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

    /// u32, +1 per poll cycle.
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
/// Poll period while searching or heard.
const SEARCH_PERIOD: Duration = Duration::from_micros(7300);
/// Time spent in the heard state before switching to linked polls.
const HEARD_DWELL: Duration = Duration::from_millis(50);
/// Pause before the first linked poll.
const LINK_SETTLE: Duration = Duration::from_millis(25);
/// A linked camera silent this long is searched for again.
const QUIET_TIMEOUT: Duration = Duration::from_millis(2000);
/// Before a linked poll, wait until the previous one has left the radio and
/// no video has arrived for this long...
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
    let make_state = |link_state: u8| {
        let mut g = linked.to_vec();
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
        let mut g = linked.to_vec();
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
        linked: linked.to_vec(),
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
                    discovery.push(f);
                }
                continue;
            }
            if f[ADDR1] != cam {
                continue;
            }
            let b = body(&f);
            let (state, heard_flag) = (b[poll::LINK_STATE], b[poll::HEARD]);
            if state == poll::LINK_NONE && heard_flag == 0 && search.is_none() {
                search = Some(f);
            } else if state == poll::LINK_HEARD && heard.is_none() {
                heard = Some(f);
            } else if heard_flag == 1 && state == poll::LINK_UP && linked.is_none() {
                linked = Some(f);
            }
        } else if f.len() >= cts::LEN && f[0] == FC_CTS && cts.is_none() {
            cts = Some(f[..cts::LEN].to_vec());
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

pub struct MonitorEmulator {
    tmap: Templates,
    cfg: EmulatorConfig,
    image_ctrl: crate::proto::ImageSettings,
    pair_id: String,
    slot: u8,
    cnt: u32,
    us: u32,
    token: u32,
    n: u8,
    echo: u8,
    pub rx_state: Received,
    pub phase: Phase,
    phase_at: Instant,
    quiet_since: Instant,
    last_vid: Instant,
    last_tick: Instant,
    next_poll: Instant,
    last_linked_us: Option<u32>,
    last_linked_tx: Instant,
    tx_done_us: Option<u32>,
    pub sent: u64,
    need_discovery: bool,
    seen_since_tick: bool,
}

impl MonitorEmulator {
    pub fn new(tmap: Templates, cfg: EmulatorConfig) -> Self {
        let now = Instant::now();
        let b = body(&tmap.linked);
        let slot = b[poll::SLOT] & 0x0f;
        let us = get_u32(b, poll::TIMER_US);
        let token = get_u32(b, poll::TOKEN);
        let n = tmap.linked[ADDR2_SEQ];
        let echo = b[poll::ECHO];
        let pair_id = crate::proto::pair_id_hex(&tmap.linked);
        Self {
            tmap,
            cfg,
            image_ctrl: crate::proto::ImageSettings::default(),
            pair_id,
            slot,
            cnt: 1,
            us,
            token,
            n,
            echo,
            rx_state: Received::default(),
            phase: Phase::Search,
            phase_at: now,
            quiet_since: now,
            last_vid: now,
            last_tick: now,
            next_poll: now,
            last_linked_us: None,
            last_linked_tx: now,
            tx_done_us: None,
            sent: 0,
            need_discovery: true,
            seen_since_tick: false,
        }
    }

    pub fn pair_id_hex(&self) -> &str {
        &self.pair_id
    }

    pub fn set_image_control(&mut self, img: crate::proto::ImageSettings) {
        self.image_ctrl = img;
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
        self.quiet_since = now;
        self.seen_since_tick = true;

        if frame.len() == CAMERA_STATUS_LEN {
            self.echo = body(frame)[CAMERA_STATUS_ECHO];
        } else if let Some(pkt) = VideoPacket::parse(frame) {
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
                self.rx_state.accept(unit, span);
                self.last_vid = now;
            }
        }
    }

    fn patch_poll(&self, base: &[u8], countdown: Option<u16>, n: u8, ack: Option<u16>) -> Vec<u8> {
        let mut f = base.to_vec();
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
        b[poll::SLOT] = poll::SLOT_BASE | (self.slot & 0x0f);
        // Body +0 is a u8 poll counter; body +1 is the RF command code (must be 0
        // during normal polling or the camera's FUN_a00b5248 skips ISP settings).
        b[poll::COUNTER] = (self.cnt & 0xff) as u8;
        b[poll::COUNTER + 1] = 0;
        b[poll::COUNTER + 2] = 0;
        b[poll::COUNTER + 3] = 0;
        put_u32(b, poll::TIMER_US, self.us);
        put_u32(b, poll::TOKEN, self.token);
        b[poll::ECHO] = self.echo;
        if b[poll::LINK_STATE] == poll::LINK_UP {
            put_u16(b, poll::IMAGE_CTRL, self.image_ctrl.encode_linked());
        }
        if self.cfg.request_idr {
            b[poll::IDR_REQUEST] |= poll::IDR_REQUEST_BIT;
        }
        if let Some(a) = ack {
            let a = a & UNIT_MASK;
            let cur = ring_add(a, 1);
            let hi = self.rx_state.highest.unwrap_or(a) & UNIT_MASK;
            put_u16(b, poll::ACK_CURSOR, poll::ACK_VALID | cur);
            put_u16(b, poll::ACK_HIGHEST, hi);
            if self.cfg.sack_on {
                if hi != a {
                    b[poll::SACK].copy_from_slice(&self.rx_state.sack_bytes(cur));
                } else {
                    b[poll::SACK].fill(0);
                }
            }
        }
        f
    }

    fn send_burst<F>(&mut self, tmpl: &[u8], send_fn: &mut F)
    where
        F: FnMut(&[u8], Option<u8>),
    {
        for (i, &cd) in SEARCH_COUNTDOWNS.iter().enumerate() {
            let mut f = self.patch_poll(tmpl, Some(cd), self.n, None);
            put_u16(&mut f, DURATION.start, alternate_duration(i));
            send_fn(&f, Some(alternate_rate(i)));
            self.n = self.n.wrapping_add(poll::SEQ_STEP);
            self.sent += 1;
            std::thread::sleep(BURST_GAP);
        }
    }

    /// Run one step of the monitor state machine when due.
    /// Returns the exact poll timeout hint in microseconds (never busy-spins).
    pub fn tick<F>(&mut self, now: Instant, mut send_fn: F) -> u64
    where
        F: FnMut(&[u8], Option<u8>),
    {
        if self.need_discovery {
            self.need_discovery = false;
            let disc = self.tmap.discovery.clone();
            for (i, f) in disc.iter().enumerate() {
                let pkt = self.patch_poll(f, None, f[ADDR2_SEQ], None);
                send_fn(&pkt, Some(alternate_rate(i)));
                std::thread::sleep(BURST_GAP);
            }
            self.next_poll = Instant::now();
            return 500;
        }

        if self.phase == Phase::Linked
            && now.saturating_duration_since(self.quiet_since) > QUIET_TIMEOUT
        {
            eprintln!("pwifi: emulator camera went quiet, searching again");
            self.phase = Phase::Search;
            self.phase_at = now;
            self.rx_state = Received::default();
            self.last_linked_us = None;
            self.need_discovery = true;
            return 500;
        }

        if now < self.next_poll {
            let rem_us = self.next_poll.saturating_duration_since(now).as_micros() as u64;
            return rem_us.clamp(100, 10_000);
        }

        if self.phase == Phase::Linked {
            let tx_clear = self.last_linked_us.is_none() || self.tx_done_us == self.last_linked_us;
            let quiet_elapsed = now.saturating_duration_since(self.last_vid);
            let chan_quiet = quiet_elapsed >= CHANNEL_QUIET;
            let wait_expired = now.saturating_duration_since(self.last_linked_tx) >= MAX_TX_WAIT;
            if !(tx_clear && chan_quiet) && !wait_expired {
                if !chan_quiet {
                    let rem = CHANNEL_QUIET.saturating_sub(quiet_elapsed).as_micros() as u64;
                    return rem.clamp(150, 1000);
                }
                return 500; // wait for TX-completion echo without spinning
            }
        }

        let dt_us = now.saturating_duration_since(self.last_tick).as_micros() as u32;
        self.last_tick = now;
        self.us = self.us.wrapping_add(dt_us);
        self.token = self.token.wrapping_sub(dt_us);

        let seen = self.seen_since_tick;
        self.seen_since_tick = false;

        match self.phase {
            Phase::Search => {
                let tmpl = self.tmap.search.clone();
                self.send_burst(&tmpl, &mut send_fn);
                if seen {
                    let htmpl = self.tmap.heard.clone();
                    self.send_burst(&htmpl, &mut send_fn);
                    self.phase = Phase::Heard;
                    self.phase_at = Instant::now();
                    eprintln!("pwifi: emulator camera answered -> heard");
                }
                self.cnt = self.cnt.wrapping_add(1);
                self.n = self.n.wrapping_add(poll::SEQ_STEP);
                self.next_poll = Instant::now() + SEARCH_PERIOD;
                SEARCH_PERIOD.as_micros() as u64
            }
            Phase::Heard => {
                let htmpl = self.tmap.heard.clone();
                self.send_burst(&htmpl, &mut send_fn);
                let next_wait = if now.saturating_duration_since(self.phase_at) > HEARD_DWELL {
                    self.phase = Phase::Linked;
                    self.phase_at = Instant::now();
                    self.last_linked_us = None;
                    self.last_linked_tx = Instant::now();
                    self.next_poll = self.last_linked_tx + LINK_SETTLE;
                    eprintln!("pwifi: emulator linked, polling and acking");
                    LINK_SETTLE
                } else {
                    self.next_poll = Instant::now() + SEARCH_PERIOD;
                    SEARCH_PERIOD
                };
                self.cnt = self.cnt.wrapping_add(1);
                self.n = self.n.wrapping_add(poll::SEQ_STEP);
                next_wait.as_micros() as u64
            }
            Phase::Linked => {
                let ack = self.rx_state.ack();
                let p_cck =
                    self.patch_poll(&self.tmap.linked, Some(poll::COUNTDOWN_CCK), self.n, ack);
                let p_ofdm =
                    self.patch_poll(&self.tmap.linked, Some(poll::COUNTDOWN_OFDM), self.n, ack);
                send_fn(&p_cck, Some(RATE_CCK));
                self.sent += 1;
                std::thread::sleep(COPY_GAP);
                send_fn(&p_ofdm, Some(RATE_OFDM));
                self.sent += 1;
                std::thread::sleep(CTS_GAP);
                send_fn(&self.tmap.cts, None);

                self.last_linked_us = Some(self.us);
                self.last_linked_tx = Instant::now();
                self.cnt = self.cnt.wrapping_add(1);
                self.n = self.n.wrapping_add(poll::SEQ_STEP);
                self.next_poll = self.last_linked_tx + Duration::from_micros(self.cfg.interval_us);
                self.cfg.interval_us
            }
        }
    }
}
