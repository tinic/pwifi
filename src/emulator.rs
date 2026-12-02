use crate::radiotap::{read_pcap_records, RATE_CCK, RATE_OFDM};
use std::io;
use std::time::Instant;

const RING: usize = 2048;
const WINDOW: u16 = 1024;
const MASK: u16 = (RING - 1) as u16;

const SEARCH_COUNTDOWNS: [u16; 14] = [
    4984, 5072, 4625, 4360, 3913, 3648, 3201, 2936, 2489, 2224, 1777, 1512, 1065, 800,
];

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
    pub bits: [u8; RING / 8],
    pub cursor: Option<u16>,
    pub highest: Option<u16>,
}

impl Default for Received {
    fn default() -> Self {
        Self {
            bits: [0u8; RING / 8],
            cursor: None,
            highest: None,
        }
    }
}

impl Received {
    pub fn accept(&mut self, unit: u16, span: u16) {
        for i in 0..span {
            let u = (unit.wrapping_add(i)) & MASK;
            let cur = *self.cursor.get_or_insert(u);
            if self.highest.is_none() {
                self.highest = Some(u);
            }
            if (u.wrapping_sub(cur) & MASK) >= WINDOW {
                continue;
            }
            self.bits[(u >> 3) as usize] |= 1 << (u & 7);
            if let Some(hi) = self.highest {
                let d = u.wrapping_sub(hi) & MASK;
                if d != 0 && d < WINDOW {
                    self.highest = Some(u);
                }
            }
        }
        self.advance();
    }

    fn advance(&mut self) {
        while let Some(cur) = self.cursor {
            let idx = (cur >> 3) as usize;
            let bit = 1u8 << (cur & 7);
            if (self.bits[idx] & bit) == 0 {
                return;
            }
            self.bits[idx] &= !bit;
            self.cursor = Some((cur.wrapping_add(1)) & MASK);
        }
    }

    pub fn ack(&self) -> Option<u16> {
        self.cursor.map(|c| c.wrapping_sub(1) & MASK)
    }

    pub fn sack_bytes(&self, cursor: u16) -> [u8; 36] {
        let base = cursor & !7;
        let mut out = [0u8; 36];
        for k in 0..288u16 {
            let u = (base.wrapping_add(k)) & MASK;
            if (self.bits[(u >> 3) as usize] & (1 << (u & 7))) != 0 {
                out[(k >> 3) as usize] |= 1 << (k & 7);
            }
        }
        out
    }
}

pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let hex: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != 12 {
        return Err(format!("invalid 6-byte address '{}'", s));
    }
    let mut out = [0u8; 6];
    for i in 0..6 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("invalid hex in '{}'", s))?;
    }
    Ok(out)
}

pub fn parse_pair_id(s: &str) -> Result<[u8; 4], String> {
    let hex: String = s.chars().filter(|c| *c != ':' && *c != '-').collect();
    if hex.len() != 8 {
        return Err(format!("invalid 4-byte pair id '{}'", s));
    }
    let mut out = [0u8; 4];
    for i in 0..4 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("invalid hex in '{}'", s))?;
    }
    Ok(out)
}

#[derive(Clone)]
pub struct Templates {
    pub discovery: Vec<Vec<u8>>,
    pub search: Vec<u8>,
    pub heard: Vec<u8>,
    pub linked: Vec<u8>,
    pub cts: Vec<u8>,
}

fn derive_from_linked(linked: &[u8], cam: [u8; 6]) -> Templates {
    let make_state = |link_state: u8| {
        let mut g = linked.to_vec();
        g[2..4].copy_from_slice(&0x013au16.to_le_bytes());
        g[24 + 5] = 0;
        g[24 + 9] = 0;
        g[24 + 10..24 + 12].copy_from_slice(&4984u16.to_le_bytes());
        g[24 + 28] = link_state;
        g[24 + 30] = 0x0d;
        g
    };

    let mut discovery = Vec::with_capacity(SEARCH_COUNTDOWNS.len());
    for (i, &cd) in SEARCH_COUNTDOWNS.iter().enumerate() {
        let mut g = linked.to_vec();
        let dur: u16 = if i % 2 == 0 { 0x013a } else { 0x003c };
        g[2..4].copy_from_slice(&dur.to_le_bytes());
        g[4..10].copy_from_slice(&[0x01, 0, 0, 0, 0, 0]);
        g[10..16].copy_from_slice(&[0x00, 0xa0, 0, 0, 0, 0]);
        g[24 + 5] = 0;
        g[24 + 6..24 + 10].copy_from_slice(&[0, 0, 0, 0]);
        g[24 + 10..24 + 12].copy_from_slice(&cd.to_le_bytes());
        g[24 + 16..24 + 18].copy_from_slice(&0x0555u16.to_le_bytes());
        g[24 + 28] = 0;
        g[24 + 30] = 0x0d;
        g[24 + 40..24 + 48].copy_from_slice(&[0xff, 0x00, 0x00, 0xff, 0x00, 0x80, 0x00, 0x00]);
        discovery.push(g);
    }

    let mut cts = Vec::with_capacity(10);
    cts.extend_from_slice(&[0xc4, 0x00]);
    cts.extend_from_slice(&354u16.to_le_bytes());
    cts.push(cam[0] & !1);
    cts.extend_from_slice(&cam[1..6]);

    Templates {
        discovery,
        search: make_state(0),
        heard: make_state(1),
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
        if f.len() >= 148 && &f[16..22] == b"MR6612" {
            let b = &f[24..];
            if f[4..10] == [1, 0, 0, 0, 0, 0] {
                if discovery.len() < 32 {
                    discovery.push(f);
                }
                continue;
            }
            if f[4..10] != cam {
                continue;
            }
            if b[28] == 0 && b[5] == 0 && search.is_none() {
                search = Some(f);
            } else if b[28] == 1 && heard.is_none() {
                heard = Some(f);
            } else if b[5] == 1 && b[28] == 3 && linked.is_none() {
                linked = Some(f);
            }
        } else if f.len() >= 10 && f[0] == 0xc4 && cts.is_none() {
            cts = Some(f[..10].to_vec());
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
    let mut f = vec![0u8; 148];
    f[0] = 0xb0;
    f[1] = 0x00;
    f[2..4].copy_from_slice(&0x013au16.to_le_bytes());
    f[4..10].copy_from_slice(&cam);
    f[10] = 0xe0;
    f[11] = 0xa0;
    f[12..16].copy_from_slice(&pair);
    f[16..22].copy_from_slice(b"MR6612");
    let b = &mut f[24..];
    b[0..4].copy_from_slice(&211u32.to_le_bytes());
    b[4] = 0xc0 | (slot & 0x0f);
    b[5] = 1;
    b[6..8].copy_from_slice(&0x0ffeu16.to_le_bytes());
    b[8..10].copy_from_slice(&0x1000u16.to_le_bytes());
    b[10..12].copy_from_slice(&712u16.to_le_bytes());
    b[16..18].copy_from_slice(&0x1555u16.to_le_bytes());
    b[20..24].copy_from_slice(&0x0010_0000u32.to_le_bytes());
    b[24] = 0x0d;
    b[26] = 0x00;
    b[28] = 3;
    b[30] = 0x8d;
    b[32..36].copy_from_slice(&0xffef_ffffu32.to_le_bytes());
    b[36..38].copy_from_slice(&720u16.to_le_bytes());
    b[38..40].copy_from_slice(&1280u16.to_le_bytes());
    b[40..48].copy_from_slice(&[0xff, 0x00, 0x0a, 0xff, 0x00, 0x80, 0x00, 0x00]);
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
    last_linked_cnt: u32,
    last_linked_tx: Instant,
    tx_done_cnt: u32,
    pub sent: u64,
    need_discovery: bool,
    seen_since_tick: bool,
}

impl MonitorEmulator {
    pub fn new(tmap: Templates, cfg: EmulatorConfig) -> Self {
        let now = Instant::now();
        let b = &tmap.linked[24..];
        let slot = b[4] & 0x0f;
        let us = u32::from_le_bytes([b[20], b[21], b[22], b[23]]);
        let token = u32::from_le_bytes([b[32], b[33], b[34], b[35]]);
        let n = tmap.linked[10];
        let echo = b[41];
        Self {
            tmap,
            cfg,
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
            last_linked_cnt: 0,
            last_linked_tx: now,
            tx_done_cnt: 0,
            sent: 0,
            need_discovery: true,
            seen_since_tick: false,
        }
    }

    /// Feed every received frame (and mac80211 TX-completion echo) from the radio socket.
    pub fn on_rx_frame(&mut self, frame: &[u8], is_tx_echo: bool, now: Instant) {
        if frame.len() < 24 {
            return;
        }
        if is_tx_echo && frame.len() >= 148 && &frame[16..22] == b"MR6612" {
            let c = u32::from_le_bytes([frame[24], frame[25], frame[26], frame[27]]);
            if c > self.tx_done_cnt {
                self.tx_done_cnt = c;
            }
            return;
        }
        if &frame[16..22] != b"BK7231" {
            return;
        }
        self.quiet_since = now;
        self.seen_since_tick = true;

        if frame.len() == 96 && frame.len() > 24 + 53 {
            self.echo = frame[24 + 53];
        } else if frame.len() >= 24 + 528 && frame[0] == 0x08 {
            let b = &frame[24..];
            if &b[8..10] == b"\xc0\xc0" {
                let unit = u16::from_le_bytes([b[0], b[1]]) & MASK;
                let mut span = ((b.len() - 16) / 512) as u16;
                for k in 0..span as usize {
                    let off = 16 + k * 512;
                    if off + 4 <= b.len() && &b[off..off + 4] == b"dneM" {
                        span = span.max((RING as u16) - unit);
                        break;
                    }
                }
                if span > 0 {
                    self.rx_state.accept(unit, span);
                    self.last_vid = now;
                }
            }
        }
    }

    fn patch_poll(
        &self,
        base: &[u8],
        countdown: Option<u16>,
        n: u8,
        ack: Option<u16>,
    ) -> Vec<u8> {
        let mut f = base.to_vec();
        if let Some(cd) = countdown {
            let dur: u16 = if cd == 712 { 0x013a } else { 0x003c };
            f[2..4].copy_from_slice(&dur.to_le_bytes());
            f[24 + 10..24 + 12].copy_from_slice(&cd.to_le_bytes());
        }
        f[10] = n;
        f[24 + 4] = 0xc0 | (self.slot & 0x0f);
        f[24..28].copy_from_slice(&self.cnt.to_le_bytes());
        f[24 + 20..24 + 24].copy_from_slice(&self.us.to_le_bytes());
        f[24 + 32..24 + 36].copy_from_slice(&self.token.to_le_bytes());
        f[24 + 41] = self.echo;
        if self.cfg.request_idr {
            f[24 + 26] |= 0x20;
        }
        if let Some(a) = ack {
            let a = a & MASK;
            let cur = a.wrapping_add(1) & MASK;
            let hi = self.rx_state.highest.unwrap_or(a) & MASK;
            f[24 + 44..24 + 46].copy_from_slice(&(0x8000 | cur).to_le_bytes());
            f[24 + 46..24 + 48].copy_from_slice(&hi.to_le_bytes());
            if self.cfg.sack_on {
                if hi != a {
                    let sack = self.rx_state.sack_bytes(cur);
                    f[24 + 48..24 + 84].copy_from_slice(&sack);
                } else {
                    f[24 + 48..24 + 84].fill(0);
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
            let dur: u16 = if i % 2 == 0 { 0x013a } else { 0x003c };
            f[2..4].copy_from_slice(&dur.to_le_bytes());
            send_fn(&f, Some(if i % 2 == 0 { RATE_CCK } else { RATE_OFDM }));
            self.n = self.n.wrapping_add(0x10);
            self.sent += 1;
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
    }

    /// Run one step of the monitor state machine when due. Returns the poll timeout hint in ms.
    pub fn tick<F>(&mut self, now: Instant, mut send_fn: F) -> i32
    where
        F: FnMut(&[u8], Option<u8>),
    {
        if self.need_discovery {
            self.need_discovery = false;
            let disc = self.tmap.discovery.clone();
            for (i, f) in disc.iter().enumerate() {
                let pkt = self.patch_poll(f, None, f[10], None);
                send_fn(&pkt, Some(if i % 2 == 0 { RATE_CCK } else { RATE_OFDM }));
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
            self.next_poll = Instant::now();
            return 1;
        }

        if self.phase == Phase::Linked
            && now.saturating_duration_since(self.quiet_since).as_millis() > 2000
        {
            eprintln!("pwifi: emulator camera went quiet, searching again");
            self.phase = Phase::Search;
            self.phase_at = now;
            self.rx_state = Received::default();
            self.last_linked_cnt = 0;
            self.need_discovery = true;
            return 1;
        }

        if now < self.next_poll {
            let rem_us = self.next_poll.saturating_duration_since(now).as_micros();
            return if rem_us > 1000 { 1 } else { 0 };
        }

        if self.phase == Phase::Linked {
            let tx_clear = self.last_linked_cnt == 0 || self.tx_done_cnt >= self.last_linked_cnt;
            let chan_quiet = now.saturating_duration_since(self.last_vid).as_micros() >= 1000;
            let wait_expired = now.saturating_duration_since(self.last_linked_tx).as_millis() >= 150;
            if !(tx_clear && chan_quiet) && !wait_expired {
                return 1; // let radio loop drain RX packets & TX echoes first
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
                self.n = self.n.wrapping_add(0x10);
                self.next_poll = Instant::now() + std::time::Duration::from_micros(7300);
                1
            }
            Phase::Heard => {
                let htmpl = self.tmap.heard.clone();
                self.send_burst(&htmpl, &mut send_fn);
                if now.saturating_duration_since(self.phase_at).as_millis() > 50 {
                    self.phase = Phase::Linked;
                    self.phase_at = Instant::now();
                    self.last_linked_cnt = 0;
                    self.last_linked_tx = Instant::now();
                    self.next_poll = Instant::now() + std::time::Duration::from_millis(25);
                    eprintln!("pwifi: emulator linked, polling and acking");
                } else {
                    self.next_poll = Instant::now() + std::time::Duration::from_micros(7300);
                }
                self.cnt = self.cnt.wrapping_add(1);
                self.n = self.n.wrapping_add(0x10);
                1
            }
            Phase::Linked => {
                let ack = self.rx_state.ack();
                let p712 = self.patch_poll(&self.tmap.linked, Some(712), self.n, ack);
                let p800 = self.patch_poll(&self.tmap.linked, Some(800), self.n, ack);
                send_fn(&p712, Some(RATE_CCK));
                self.sent += 1;
                std::thread::sleep(std::time::Duration::from_micros(550));
                send_fn(&p800, Some(RATE_OFDM));
                self.sent += 1;
                std::thread::sleep(std::time::Duration::from_micros(400));
                send_fn(&self.tmap.cts, None);

                self.last_linked_cnt = self.cnt;
                self.last_linked_tx = Instant::now();
                self.cnt = self.cnt.wrapping_add(1);
                self.n = self.n.wrapping_add(0x10);
                self.next_poll =
                    self.last_linked_tx + std::time::Duration::from_micros(self.cfg.interval_us);
                1
            }
        }
    }
}
