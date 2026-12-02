use crate::proto::{
    get_u16, ring_add, ring_dist, FrameHeader, VideoPacket, BLOCK_FIRST_PAYLOAD, BLOCK_HDR_LEN,
    BLOCK_LEN, BLOCK_TAG, FRAME_HDR_LEN, FRAME_KIND_KEY, NAL_PPS, NAL_SPS, NAL_VPS, RING_UNITS,
    RING_WINDOW, TAG_DATA, TAG_RING_END, TAG_SKIP, UNIT_LEN,
};
use std::collections::BTreeMap;

/// A unit waiting at the cursor is held at most this long, so that a
/// retransmitted copy can still replace it.
const PRESENT_HOLD_MAX_S: f64 = 0.03;
/// A second copy of a unit arriving later than this counts as a retransmission
/// even when its bytes are identical (the same packet heard twice is not).
const RETRANS_GAP_S: f64 = 0.004;
/// Data blocks claiming a longer payload are treated as corrupt.
const MAX_BLOCK_PAYLOAD: usize = 65_000;
/// Upper bound on the initial allocation for one frame.
const MAX_FRAME_PREALLOC: usize = 256 * 1024;
/// Timestamp steps at least this large are treated as glitches...
const MAX_TS_STEP_US: u64 = 2_000_000;
/// ...and replaced by one frame at 30 fps.
const DEFAULT_FRAME_US: u64 = 33_333;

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
    raw: [u8; UNIT_LEN],
}

struct FrameAcc {
    kind: u8,
    size: usize,
    ts_raw: u32,
    data: Vec<u8>,
    broken: bool,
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

/// HEVC `nal_unit_type` of the first NAL unit in an Annex-B buffer.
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
            present_hold: hold.min(PRESENT_HOLD_MAX_S),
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

    /// Feed one 802.11 frame; returns the number of video units it carried.
    pub fn add_packet(&mut self, t: f64, frame: &[u8], out: &mut Vec<CompletedFrame>) -> usize {
        let Some(pkt) = VideoPacket::parse(frame) else {
            return 0;
        };
        for k in 0..pkt.n_units() {
            let u = ring_add(pkt.first_unit, k as u16);
            self.add_unit(t, u, *pkt.unit(k), out);
        }
        pkt.n_units()
    }

    pub fn add_unit(
        &mut self,
        t: f64,
        unit: u16,
        raw: [u8; UNIT_LEN],
        out: &mut Vec<CompletedFrame>,
    ) {
        let cur = *self.cursor.get_or_insert(unit);
        if ring_dist(cur, unit) > RING_WINDOW {
            return; // late copy of an already-consumed unit
        }
        if let Some(prev) = self.pending.get_mut(&unit) {
            if prev.raw != raw || (t - prev.first_t) > RETRANS_GAP_S {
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
                let new_cur = ring_add(cur, step);
                self.cursor = Some(new_cur);
                if step > 1 {
                    // Purge any tail units jumped over by a 'Mend' wrap to 0.
                    self.pending
                        .retain(|&u, _| ring_dist(new_cur, u) <= RING_WINDOW);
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
                    .min_by_key(|&&u| ring_dist(cur, u))
                    .unwrap();
                self.stats.skipped_units += ring_dist(cur, nxt) as u64;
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

    /// Consume the unit at the cursor; returns how many units to advance.
    fn consume_unit(&mut self, u: u16, raw: &[u8; UNIT_LEN], out: &mut Vec<CompletedFrame>) -> u16 {
        if self.blk_rem > 0 {
            let take = self.blk_rem.min(UNIT_LEN);
            self.append_payload(&raw[..take], out);
            self.blk_rem -= take;
            return 1;
        }
        let tag: &[u8; 4] = raw[BLOCK_TAG].try_into().expect("tag is 4 bytes");
        match tag {
            TAG_DATA => {
                let n = get_u16(raw, BLOCK_LEN) as usize;
                if n == 0 || n > MAX_BLOCK_PAYLOAD {
                    return 1;
                }
                let first_take = n.min(BLOCK_FIRST_PAYLOAD);
                let pl = &raw[BLOCK_HDR_LEN..BLOCK_HDR_LEN + first_take];
                self.blk_rem = n - first_take;
                if let Some(hdr) = FrameHeader::parse(pl) {
                    self.finish_frame(out);
                    let mut data = Vec::with_capacity(hdr.size.min(MAX_FRAME_PREALLOC));
                    data.extend_from_slice(&pl[FRAME_HDR_LEN..]);
                    let done = data.len() >= hdr.size;
                    self.frame = Some(FrameAcc {
                        kind: hdr.kind,
                        size: hdr.size,
                        ts_raw: hdr.ts_us,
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
            TAG_RING_END => RING_UNITS - u, // the next block starts at unit 0
            TAG_SKIP => 1,                  // alignment padding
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

        // VPS, SPS and PPS travel as separate tiny frames before each key frame.
        match hevc_nal_type_annexb(&f.data) {
            Some(NAL_VPS) => {
                self.vps = Some(f.data);
                return;
            }
            Some(NAL_SPS) => {
                self.sps = Some(f.data);
                return;
            }
            Some(NAL_PPS) => {
                self.pps = Some(f.data);
                return;
            }
            _ => {}
        }

        let is_idr = f.kind == FRAME_KIND_KEY;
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

        // Unwrap the 32-bit microsecond timestamp into a monotonic 64-bit pts.
        let pts_us = match self.last_ts_raw {
            None => {
                self.last_ts_raw = Some(f.ts_raw);
                self.pts_us_acc = 0;
                0
            }
            Some(prev) => {
                let delta = f.ts_raw.wrapping_sub(prev) as u64;
                let step = if delta > 0 && delta < MAX_TS_STEP_US {
                    delta
                } else {
                    DEFAULT_FRAME_US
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
