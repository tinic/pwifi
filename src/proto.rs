//! The pWiFi air format: field offsets and fixed values.
//!
//! Every name here matches a field in `docs/protocol.md`. Offsets are in bytes;
//! "frame" offsets count from the start of the 802.11 header, "body" offsets
//! from the first byte after the 24-byte header.

use std::ops::Range;

// ---------------------------------------------------------------------------
// 802.11 header
// ---------------------------------------------------------------------------

/// Length of the 802.11 header every pWiFi frame uses (no QoS, no addr4).
pub const DOT11_HDR_LEN: usize = 24;

/// Frame control byte 0 of the frames we care about.
pub const FC_DATA: u8 = 0x08;
/// Monitor status / ACK frame: management subtype 11.
pub const FC_MONITOR: u8 = 0xb0;
/// Clear-to-send.
pub const FC_CTS: u8 = 0xc4;

pub const DURATION: Range<usize> = 2..4;
pub const ADDR1: Range<usize> = 4..10;
pub const ADDR2: Range<usize> = 10..16;
pub const ADDR3: Range<usize> = 16..22;

/// addr2 is `[n] a0 PP PP PP PP`: the first byte steps per poll on the
/// monitor, the second is `a0`, and the last four are the pair ID.
pub const ADDR2_SEQ: usize = 10;
pub const ADDR2_ROLE: usize = 11;
pub const PAIR_ID: Range<usize> = 12..16;

/// addr3 of every camera frame.
pub const CAMERA_TAG: &[u8; 6] = b"BK7231";
/// addr3 of every monitor frame.
pub const MONITOR_TAG: &[u8; 6] = b"MR6612";

pub fn has_tag(frame: &[u8], tag: &[u8; 6]) -> bool {
    frame.len() >= DOT11_HDR_LEN && frame[ADDR3] == tag[..]
}

pub fn is_camera(frame: &[u8]) -> bool {
    has_tag(frame, CAMERA_TAG)
}

pub fn is_monitor(frame: &[u8]) -> bool {
    has_tag(frame, MONITOR_TAG)
}

/// The 4-byte pair ID from addr2, as 8 lowercase hex digits.
/// The caller must have checked `frame.len() >= DOT11_HDR_LEN`.
pub fn pair_id_hex(frame: &[u8]) -> String {
    hex(&frame[PAIR_ID], "")
}

/// addr1 as `aa:bb:cc:dd:ee:ff`.
pub fn addr1_string(frame: &[u8]) -> String {
    hex(&frame[ADDR1], ":")
}

fn hex(bytes: &[u8], sep: &str) -> String {
    bytes
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join(sep)
}

// ---------------------------------------------------------------------------
// Little-endian field access
// ---------------------------------------------------------------------------

pub fn get_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

pub fn get_u24(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], 0])
}

pub fn get_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

pub fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

// ---------------------------------------------------------------------------
// The unit ring
// ---------------------------------------------------------------------------

/// Video travels in 512-byte units.
pub const UNIT_LEN: usize = 512;
/// Unit numbers wrap at 2048.
pub const RING_UNITS: u16 = 2048;
pub const UNIT_MASK: u16 = RING_UNITS - 1;
/// The vendor receiver accepts units up to 1024 ahead of its cursor.
pub const RING_WINDOW: u16 = RING_UNITS / 2;

/// `u + n` on the ring.
pub fn ring_add(u: u16, n: u16) -> u16 {
    u.wrapping_add(n) & UNIT_MASK
}

/// How far `to` is ahead of `from` on the ring (0..2047).
pub fn ring_dist(from: u16, to: u16) -> u16 {
    to.wrapping_sub(from) & UNIT_MASK
}

// ---------------------------------------------------------------------------
// Video packets: transport header, then whole units
// ---------------------------------------------------------------------------

pub const TRANSPORT_HDR_LEN: usize = 16;
/// Body offset of the u16 number of the packet's first unit.
pub const TRANSPORT_FIRST_UNIT: usize = 0;
/// Body offset of the 2-byte packet kind.
pub const TRANSPORT_KIND: Range<usize> = 8..10;
/// Packet kind of video (`c0 00` is filler).
pub const KIND_VIDEO: [u8; 2] = [0xc0, 0xc0];

/// A camera video packet: the first unit number and the units it carries.
pub struct VideoPacket<'a> {
    pub first_unit: u16,
    /// `n_units() * UNIT_LEN` bytes.
    pub units: &'a [u8],
}

impl<'a> VideoPacket<'a> {
    /// Parse a camera data frame carrying at least one whole unit of video.
    pub fn parse(frame: &'a [u8]) -> Option<Self> {
        if frame.len() < DOT11_HDR_LEN + TRANSPORT_HDR_LEN + UNIT_LEN
            || frame[0] != FC_DATA
            || !is_camera(frame)
        {
            return None;
        }
        let body = &frame[DOT11_HDR_LEN..];
        if body[TRANSPORT_KIND] != KIND_VIDEO {
            return None;
        }
        let first_unit = get_u16(body, TRANSPORT_FIRST_UNIT) & UNIT_MASK;
        let n_units = (body.len() - TRANSPORT_HDR_LEN) / UNIT_LEN;
        let units = &body[TRANSPORT_HDR_LEN..TRANSPORT_HDR_LEN + n_units * UNIT_LEN];
        Some(Self { first_unit, units })
    }

    pub fn n_units(&self) -> usize {
        self.units.len() / UNIT_LEN
    }

    pub fn unit(&self, k: usize) -> &'a [u8; UNIT_LEN] {
        self.units[k * UNIT_LEN..(k + 1) * UNIT_LEN]
            .try_into()
            .expect("unit slice is UNIT_LEN long")
    }
}

// ---------------------------------------------------------------------------
// Blocks inside the unit stream
// ---------------------------------------------------------------------------

pub const BLOCK_HDR_LEN: usize = 16;
/// Unit offset of the 4-byte block tag.
pub const BLOCK_TAG: Range<usize> = 0..4;
/// Unit offset of the u16 payload length of an `rdhM` block.
pub const BLOCK_LEN: usize = 4;

/// Data block: header, then payload that may run on into later units.
pub const TAG_DATA: &[u8; 4] = b"rdhM";
/// End of the ring: the next block starts at unit 0.
pub const TAG_RING_END: &[u8; 4] = b"dneM";
/// Alignment padding: skip this unit.
pub const TAG_SKIP: &[u8; 4] = b"pmjM";

/// Payload bytes of a data block that fit in its first unit.
pub const BLOCK_FIRST_PAYLOAD: usize = UNIT_LEN - BLOCK_HDR_LEN;

// ---------------------------------------------------------------------------
// Video frame header (start of the first block of each frame)
// ---------------------------------------------------------------------------

pub const FRAME_HDR_LEN: usize = 16;
pub const FRAME_MAGIC: [u8; 3] = [0xcc, 0x99, 0x66];
/// Byte 3 of the frame header: `0x44` for a key frame, `0x33` otherwise.
pub const FRAME_KIND_KEY: u8 = 0x44;

pub struct FrameHeader {
    pub kind: u8,
    /// Bytes of H.265 that follow the header, across all blocks.
    pub size: usize,
    /// Microseconds; wraps at 2^32.
    pub ts_us: u32,
}

impl FrameHeader {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < FRAME_HDR_LEN || b[0..3] != FRAME_MAGIC {
            return None;
        }
        Some(Self {
            kind: b[3],
            size: get_u24(b, 5) as usize,
            ts_us: get_u32(b, 8),
        })
    }
}

// ---------------------------------------------------------------------------
// Camera status frame
// ---------------------------------------------------------------------------

/// Total length of a camera status frame (header included, FCS stripped).
pub const CAMERA_STATUS_LEN: usize = 96;
/// addr2 role byte of a camera status frame.
pub const ROLE_CAMERA_STATUS: u8 = 0x90;

// Body offsets. The camera firmware builds this body in one block (FUN_a00b7798
// in the 0xA005C000 app image); the names below follow what it copies where.

/// 1 while the solar panel reports sun ("SUN" in the firmware's debug line).
pub const CAMERA_STATUS_SOLAR: usize = 2;
/// Index into the camera's transmit-rate table (`DSSS_1M`, ...).
pub const CAMERA_STATUS_TX_RATE: usize = 13;
/// Body offset of the byte the monitor echoes back at poll body +41.
pub const CAMERA_STATUS_ECHO: usize = 53;
pub const CAMERA_STATUS_MAGIC: Range<usize> = 48..52;
pub const CAMERA_STATUS_MAGIC_VALUE: [u8; 4] = [0x78, 0x56, 0x34, 0x12];
/// NUL-padded firmware version, e.g. `V0.33-250220`.
pub const CAMERA_STATUS_FIRMWARE: Range<usize> = 58..71;
/// Battery level 0..=3 ("BAT_LV"); `0xff` until the camera has classified it.
pub const CAMERA_STATUS_BATTERY: usize = 71;

/// Highest battery level the camera reports (full).
pub const BATTERY_LEVEL_MAX: u8 = 3;

/// What a camera reports about itself in its status frames.
///
/// The camera reads its battery through an ADC and sends only a 0..=3 level,
/// never the raw value. From the firmware (FUN_a00b5530, with some hysteresis):
/// ADC >= 1280 is level 3, 1200..1279 level 2, 1165..1199 level 1, 1135..1164
/// level 0, and below 1135 is level 0 plus a "low bat" warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraStatus {
    /// 0 (low) ..= `BATTERY_LEVEL_MAX` (full); `None` while not yet known.
    pub battery_level: Option<u8>,
    pub solar: bool,
    pub tx_rate: u8,
    pub firmware: String,
}

impl CameraStatus {
    /// Parse a camera status frame (FCS stripped or not).
    pub fn parse(frame: &[u8]) -> Option<Self> {
        if frame.len() < CAMERA_STATUS_LEN
            || frame[0] != FC_DATA
            || !is_camera(frame)
            || frame[ADDR2_ROLE] != ROLE_CAMERA_STATUS
        {
            return None;
        }
        let body = &frame[DOT11_HDR_LEN..CAMERA_STATUS_LEN];
        if body[CAMERA_STATUS_MAGIC] != CAMERA_STATUS_MAGIC_VALUE {
            return None;
        }
        let level = body[CAMERA_STATUS_BATTERY];
        let fw = &body[CAMERA_STATUS_FIRMWARE];
        let fw_len = fw.iter().position(|&b| b == 0).unwrap_or(fw.len());
        Some(Self {
            battery_level: (level <= BATTERY_LEVEL_MAX).then_some(level),
            solar: body[CAMERA_STATUS_SOLAR] != 0,
            tx_rate: body[CAMERA_STATUS_TX_RATE],
            firmware: String::from_utf8_lossy(&fw[..fw_len]).into_owned(),
        })
    }
}

// ---------------------------------------------------------------------------
// Monitor poll frame (read-only here; the emulator builds its own)
// ---------------------------------------------------------------------------

/// Total length of a monitor poll frame (header included, FCS stripped).
pub const MONITOR_POLL_LEN: usize = 148;
/// Body offset of the image-control byte: brightness in the low nibble,
/// contrast in the high nibble. The camera applies it live (FUN_a00b5248:
/// `mars_SetBrightness` / `mars_SetContrast`).
pub const POLL_IMAGE_CTRL: usize = 16;
/// Body offset of the slot's link state; `POLL_LINK_UP` once linked.
pub const POLL_LINK_STATE: usize = 28;
pub const POLL_LINK_UP: u8 = 3;
/// Brightness and contrast run 0..=9; the camera ignores larger values.
pub const IMAGE_LEVEL_MAX: u8 = 9;

/// The picture settings a monitor is sending to a linked camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSettings {
    /// 0..=`IMAGE_LEVEL_MAX`; 5 is the default.
    pub brightness: u8,
    pub contrast: u8,
}

impl ImageSettings {
    /// Read the image settings from a monitor poll to a linked camera. Polls
    /// for empty or not-yet-linked slots return `None`.
    pub fn from_poll(frame: &[u8]) -> Option<Self> {
        if frame.len() < MONITOR_POLL_LEN || frame[0] != FC_MONITOR || !is_monitor(frame) {
            return None;
        }
        let body = &frame[DOT11_HDR_LEN..];
        if body[POLL_LINK_STATE] != POLL_LINK_UP {
            return None;
        }
        let b = body[POLL_IMAGE_CTRL];
        let s = Self {
            brightness: b & 0x0f,
            contrast: b >> 4,
        };
        (s.brightness <= IMAGE_LEVEL_MAX && s.contrast <= IMAGE_LEVEL_MAX).then_some(s)
    }
}

// ---------------------------------------------------------------------------
// HEVC NAL unit types the stream carries as separate frames
// ---------------------------------------------------------------------------

pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;

#[cfg(test)]
mod tests {
    use super::*;

    fn video_frame(first_unit: u16, n_units: usize) -> Vec<u8> {
        let mut f = vec![0u8; DOT11_HDR_LEN + TRANSPORT_HDR_LEN + n_units * UNIT_LEN];
        f[0] = FC_DATA;
        f[ADDR3].copy_from_slice(CAMERA_TAG);
        put_u16(&mut f, DOT11_HDR_LEN + TRANSPORT_FIRST_UNIT, first_unit);
        f[DOT11_HDR_LEN + 8..DOT11_HDR_LEN + 10].copy_from_slice(&KIND_VIDEO);
        for k in 0..n_units {
            f[DOT11_HDR_LEN + TRANSPORT_HDR_LEN + k * UNIT_LEN] = k as u8 + 1;
        }
        f
    }

    #[test]
    fn ring_wraps() {
        assert_eq!(ring_add(2047, 1), 0);
        assert_eq!(ring_dist(2047, 1), 2);
        assert_eq!(ring_dist(5, 5), 0);
        assert_eq!(ring_dist(6, 5), 2047);
    }

    #[test]
    fn parses_video_packet() {
        let f = video_frame(2047 | 0x8000, 3);
        let p = VideoPacket::parse(&f).unwrap();
        assert_eq!(p.first_unit, 2047);
        assert_eq!(p.n_units(), 3);
        assert_eq!(p.unit(2)[0], 3);
    }

    #[test]
    fn rejects_filler_and_short_frames() {
        let mut f = video_frame(0, 1);
        f[DOT11_HDR_LEN + 9] = 0x00;
        assert!(VideoPacket::parse(&f).is_none());
        let f = video_frame(0, 1);
        assert!(VideoPacket::parse(&f[..f.len() - 1]).is_none());
    }

    fn status_frame(battery: u8, solar: u8) -> Vec<u8> {
        let mut f = vec![0u8; CAMERA_STATUS_LEN];
        f[0] = FC_DATA;
        f[ADDR2_ROLE] = ROLE_CAMERA_STATUS;
        f[ADDR3].copy_from_slice(CAMERA_TAG);
        let b = DOT11_HDR_LEN;
        f[b + CAMERA_STATUS_SOLAR] = solar;
        f[b + CAMERA_STATUS_TX_RATE] = 9;
        f[b + 48..b + 52].copy_from_slice(&CAMERA_STATUS_MAGIC_VALUE);
        f[b + 58..b + 70].copy_from_slice(b"V0.33-250220");
        f[b + CAMERA_STATUS_BATTERY] = battery;
        f
    }

    #[test]
    fn parses_camera_status() {
        let s = CameraStatus::parse(&status_frame(2, 0)).unwrap();
        assert_eq!(s.battery_level, Some(2));
        assert!(!s.solar);
        assert_eq!(s.tx_rate, 9);
        assert_eq!(s.firmware, "V0.33-250220");

        let s = CameraStatus::parse(&status_frame(0xff, 1)).unwrap();
        assert_eq!(s.battery_level, None);
        assert!(s.solar);

        // Trailing FCS is fine; a video-role or short frame is not a status frame.
        let mut f = status_frame(3, 0);
        f.extend_from_slice(&[0; 4]);
        assert_eq!(CameraStatus::parse(&f).unwrap().battery_level, Some(3));
        let mut f = status_frame(3, 0);
        f[ADDR2_ROLE] = 0x50;
        assert!(CameraStatus::parse(&f).is_none());
        assert!(CameraStatus::parse(&status_frame(3, 0)[..95]).is_none());
    }

    #[test]
    fn reads_image_settings_from_linked_poll() {
        let mut f = vec![0u8; MONITOR_POLL_LEN];
        f[0] = FC_MONITOR;
        f[ADDR3].copy_from_slice(MONITOR_TAG);
        f[DOT11_HDR_LEN + POLL_IMAGE_CTRL] = 0x37;
        assert!(ImageSettings::from_poll(&f).is_none()); // not linked
        f[DOT11_HDR_LEN + POLL_LINK_STATE] = POLL_LINK_UP;
        let s = ImageSettings::from_poll(&f).unwrap();
        assert_eq!((s.brightness, s.contrast), (7, 3));
        f[DOT11_HDR_LEN + POLL_IMAGE_CTRL] = 0x5a;
        assert!(ImageSettings::from_poll(&f).is_none()); // out of range
    }

    #[test]
    fn parses_frame_header() {
        let h = [
            0xcc, 0x99, 0x66, 0x44, 0, 0x34, 0x12, 0x01, 0x78, 0x56, 0x34, 0x12, 0, 0, 0, 0,
        ];
        let fh = FrameHeader::parse(&h).unwrap();
        assert_eq!(fh.kind, FRAME_KIND_KEY);
        assert_eq!(fh.size, 0x011234);
        assert_eq!(fh.ts_us, 0x1234_5678);
        assert!(FrameHeader::parse(&h[..15]).is_none());
    }
}
