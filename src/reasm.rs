use std::collections::BTreeMap;

pub const UNITS: u16 = 2048;
pub const UNIT_MASK: u16 = UNITS - 1;
const FRAME_MAGIC: [u8; 3] = [0xcc, 0x99, 0x66];

#[derive(Debug, Default, Clone)]
pub struct ReasmStats {
    pub frames: u64,
    pub written: u64,
    pub broken: u64,
    pub idr: u64,
    pub skipped_units: u64,
    pub retrans: u64,
}

#[derive(Debug, Clone)]
pub struct CompletedFrame {
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub annexb: Vec<u8>,
    pub nalus: Vec<Vec<u8>>,
    pub is_idr: bool,
    pub pts_us: u64,
}

struct PendingUnit {
    first_t: f64,
    raw: [u8; 512],
}

struct FrameAcc {
    kind: u8,
    size: usize,
    ts_raw: u32,
    data: Vec<u8>,
    broken: bool,
}

/// Extract raw 512-byte units from a camera video frame (`addr3 = BK7231`, `body[8..10] = c0 c0`).
pub fn extract_video_units(frame: &[u8]) -> Option<(u16, usize, &[u8])> {
    if frame.len() < 24 + 512 || frame[0] != 0x08 || &frame[16..22] != b"BK7231" {
        return None;
    }
    let b = &frame[24..];
    if b.len() < 16 + 512 || &b[8..10] != b"\xc0\xc0" {
        return None;
    }
    let u0 = u16::from_le_bytes([b[0], b[1]]) & UNIT_MASK;
    let n_units = (b.len() - 16) / 512;
    if n_units == 0 {
        return None;
    }
    Some((u0, n_units, &b[16..16 + n_units * 512]))
}

/// Split an Annex-B buffer (`00 00 00 01` or `00 00 01`) into raw NALU payloads (without start codes).
pub fn split_annexb_nalus(data: &[u8]) -> Vec<Vec<u8>> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut cur_start: Option<usize> = None;
    while i < data.len() {
        let sc_len = if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if i + 3 <= data.len() && data[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(st) = cur_start {
                if i > st {
                    nalus.push(data[st..i].to_vec());
                }
            }
            i += sc_len;
            cur_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(st) = cur_start {
        if data.len() > st {
            nalus.push(data[st..].to_vec());
        }
    }
    nalus
}

pub fn hevc_nal_type_annexb(data: &[u8]) -> Option<u8> {
    if data.len() > 4 && data[0..4] == [0, 0, 0, 1] {
        Some((data[4] >> 1) & 0x3f)
    } else if data.len() > 3 && data[0..3] == [0, 0, 1] {
        Some((data[3] >> 1) & 0x3f)
    } else {
        None
    }
}

pub struct Reassembler {
    hold: f64,
    present_hold: f64,
    pending: BTreeMap<u16, PendingUnit>,
    cursor: Option<u16>,
    blk_rem: usize,
    frame: Option<FrameAcc>,
    started: bool,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    last_ts_raw: Option<u32>,
    pts_us_acc: u64,
    pub stats: ReasmStats,
}

impl Reassembler {
    pub fn new(hold: f64) -> Self {
        Self {
            hold,
            present_hold: hold.min(0.03),
            pending: BTreeMap::new(),
            cursor: None,
            blk_rem: 0,
            frame: None,
            started: false,
            vps: None,
            sps: None,
            pps: None,
            last_ts_raw: None,
            pts_us_acc: 0,
            stats: ReasmStats::default(),
        }
    }

    pub fn add_packet(&mut self, t: f64, frame: &[u8], out: &mut Vec<CompletedFrame>) -> usize {
        let Some((u0, n_units, payload)) = extract_video_units(frame) else {
            return 0;
        };
        for k in 0..n_units {
            let u = (u0 + k as u16) & UNIT_MASK;
            let mut raw = [0u8; 512];
            raw.copy_from_slice(&payload[k * 512..(k + 1) * 512]);
            self.add_unit(t, u, raw, out);
        }
        n_units
    }

    pub fn add_unit(&mut self, t: f64, unit: u16, raw: [u8; 512], out: &mut Vec<CompletedFrame>) {
        let cur = *self.cursor.get_or_insert(unit);
        if ((unit.wrapping_sub(cur)) & UNIT_MASK) > (UNITS / 2) {
            return; // late copy of already-consumed unit
        }
        if let Some(prev) = self.pending.get_mut(&unit) {
            if prev.raw != raw || (t - prev.first_t) > 0.004 {
                self.stats.retrans += 1;
            }
            prev.raw = raw; // newest copy wins
        } else {
            self.pending.insert(unit, PendingUnit { first_t: t, raw });
        }
        self.flush(t, false, out);
    }

    pub fn flush(&mut self, now: f64, final_flush: bool, out: &mut Vec<CompletedFrame>) {
        while !self.pending.is_empty() {
            let Some(cur) = self.cursor else {
                break;
            };
            if let Some(p) = self.pending.get(&cur) {
                if !final_flush && (now - p.first_t) < self.present_hold {
                    return;
                }
                let raw = self.pending.remove(&cur).unwrap().raw;
                let step = self.consume_unit(cur, &raw, out);
                let new_cur = (cur.wrapping_add(step)) & UNIT_MASK;
                self.cursor = Some(new_cur);
                if step > 1 {
                    // Purge any tail units jumped over by a 'Mend' wrap to 0.
                    self.pending
                        .retain(|&u, _| ((u.wrapping_sub(new_cur)) & UNIT_MASK) <= (UNITS / 2));
                }
            } else {
                let oldest = self
                    .pending
                    .values()
                    .map(|v| v.first_t)
                    .fold(f64::INFINITY, f64::min);
                if !final_flush && (now - oldest) < self.hold {
                    return;
                }
                let nxt = *self
                    .pending
                    .keys()
                    .min_by_key(|&&u| (u.wrapping_sub(cur)) & UNIT_MASK)
                    .unwrap();
                self.stats.skipped_units += ((nxt.wrapping_sub(cur)) & UNIT_MASK) as u64;
                self.cursor = Some(nxt);
                self.blk_rem = 0;
                if let Some(f) = self.frame.as_mut() {
                    f.broken = true;
                }
            }
        }
    }

    pub fn close(&mut self, out: &mut Vec<CompletedFrame>) {
        self.flush(0.0, true, out);
        self.finish_frame(out);
    }

    fn append_payload(&mut self, chunk: &[u8], out: &mut Vec<CompletedFrame>) {
        if chunk.is_empty() {
            return;
        }
        let done = if let Some(f) = self.frame.as_mut() {
            f.data.extend_from_slice(chunk);
            f.data.len() >= f.size
        } else {
            false
        };
        if done {
            self.finish_frame(out);
        }
    }

    fn consume_unit(&mut self, u: u16, raw: &[u8; 512], out: &mut Vec<CompletedFrame>) -> u16 {
        if self.blk_rem > 0 {
            let take = self.blk_rem.min(512);
            self.append_payload(&raw[..take], out);
            self.blk_rem -= take;
            return 1;
        }
        match &raw[0..4] {
            b"rdhM" => {
                let n = u16::from_le_bytes([raw[4], raw[5]]) as usize;
                if n == 0 || n > 65000 {
                    return 1;
                }
                let first_take = n.min(512 - 16);
                let pl = &raw[16..16 + first_take];
                self.blk_rem = n - first_take;
                if pl.len() >= 16 && pl[0..3] == FRAME_MAGIC {
                    self.finish_frame(out);
                    let size =
                        (pl[5] as usize) | ((pl[6] as usize) << 8) | ((pl[7] as usize) << 16);
                    let ts_raw = u32::from_le_bytes([pl[8], pl[9], pl[10], pl[11]]);
                    let mut data = Vec::with_capacity(size.min(262_144));
                    data.extend_from_slice(&pl[16..]);
                    let done = data.len() >= size;
                    self.frame = Some(FrameAcc {
                        kind: pl[3],
                        size,
                        ts_raw,
                        data,
                        broken: false,
                    });
                    if done {
                        self.finish_frame(out);
                    }
                } else {
                    self.append_payload(pl, out);
                }
                1
            }
            b"dneM" => UNITS - u, // 'Mend': jump directly to unit 0
            b"pmjM" => 1,         // 'Mjmp': alignment skip
            _ => 1,
        }
    }

    fn finish_frame(&mut self, out: &mut Vec<CompletedFrame>) {
        let Some(f) = self.frame.take() else {
            return;
        };
        self.stats.frames += 1;
        let ok = !f.broken && f.data.len() == f.size && f.size > 4;
        if !ok {
            self.stats.broken += 1;
            return;
        }

        if let Some(nal_type) = hevc_nal_type_annexb(&f.data) {
            match nal_type {
                32 => {
                    self.vps = Some(f.data);
                    return;
                }
                33 => {
                    self.sps = Some(f.data);
                    return;
                }
                34 => {
                    self.pps = Some(f.data);
                    return;
                }
                _ => {}
            }
        }

        let is_idr = f.kind == 0x44;
        if is_idr {
            self.stats.idr += 1;
            if self.vps.is_none() || self.sps.is_none() || self.pps.is_none() {
                return;
            }
            self.started = true;
        }
        if !self.started {
            return;
        }

        // Unwrap 32-bit microsecond timestamp into monotonic 64-bit pts_us.
        let pts_us = match self.last_ts_raw {
            None => {
                self.last_ts_raw = Some(f.ts_raw);
                self.pts_us_acc = 0;
                0
            }
            Some(prev) => {
                let delta = f.ts_raw.wrapping_sub(prev) as u64;
                // Guard against bogus jump > 2 s by falling back to 33,333 us (30 fps)
                let step = if delta > 0 && delta < 2_000_000 {
                    delta
                } else {
                    33_333
                };
                self.last_ts_raw = Some(f.ts_raw);
                self.pts_us_acc += step;
                self.pts_us_acc
            }
        };

        let nalus = split_annexb_nalus(&f.data);
        if nalus.is_empty() {
            return;
        }

        self.stats.written += 1;
        out.push(CompletedFrame {
            vps: self.vps.clone().unwrap_or_default(),
            sps: self.sps.clone().unwrap_or_default(),
            pps: self.pps.clone().unwrap_or_default(),
            annexb: f.data,
            nalus,
            is_idr,
            pts_us,
        });
    }
}
