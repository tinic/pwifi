use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use crate::proto::{get_u32, DOT11_HDR_LEN};

// Radiotap "present" bits (https://www.radiotap.org/fields/defined).
pub const RADIOTAP_TSFT: u32 = 1 << 0;
pub const RADIOTAP_FLAGS: u32 = 1 << 1;
pub const RADIOTAP_RATE: u32 = 1 << 2;
pub const RADIOTAP_CHANNEL: u32 = 1 << 3;
pub const RADIOTAP_FHSS: u32 = 1 << 4;
pub const RADIOTAP_DBM_ANTSIGNAL: u32 = 1 << 5;
pub const RADIOTAP_TX_FLAGS: u32 = 1 << 15;
/// Another `present` word follows.
pub const RADIOTAP_EXT: u32 = 1 << 31;

/// Radiotap header: version, pad, u16 length, u32 present.
const RADIOTAP_MIN_LEN: usize = 8;

// Radiotap "flags" field bits.
/// The frame ends in its 4-byte FCS.
pub const FLAG_FCS_AT_END: u8 = 0x10;
/// The driver saw a bad FCS.
pub const FLAG_BAD_FCS: u8 = 0x40;

pub const TX_FLAG_NOACK: u16 = 0x0008;

const FCS_LEN: usize = 4;

// pcap file format.
const PCAP_MAGIC_LE_US: u32 = 0xa1b2_c3d4;
const PCAP_MAGIC_LE_NS: u32 = 0xa1b2_3c4d;
const PCAP_MAGIC_BE_US: u32 = 0xd4c3_b2a1;
const PCAP_MAGIC_BE_NS: u32 = 0x4d3c_b2a1;
const PCAPNG_MAGIC: u32 = 0x0a0d_0d0a;
const PCAP_GLOBAL_HDR_LEN: usize = 24;
const PCAP_RECORD_HDR_LEN: usize = 16;
const LINKTYPE_IEEE802_11_RADIOTAP: u32 = 127;
const PCAP_MAX_RECORD: usize = 65_536;

pub const RATE_CCK: u8 = 11; // 5.5 Mb/s
pub const RATE_OFDM: u8 = 12; // 6 Mb/s

#[derive(Debug, Clone, Copy)]
pub struct RadiotapInfo<'a> {
    pub frame: &'a [u8],
    pub dbm: Option<i8>,
    pub is_tx_echo: bool,
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ b as u32) & 0xff) as usize];
    }
    !crc
}

/// Parse a radiotap-encapsulated 802.11 frame. Drops bad-FCS frames and strips
/// the 4-byte FCS when the frame carries one.
pub fn parse_radiotap(pkt: &[u8]) -> Option<RadiotapInfo<'_>> {
    if pkt.len() < RADIOTAP_MIN_LEN {
        return None;
    }
    let rtlen = u16::from_le_bytes([pkt[2], pkt[3]]) as usize;
    if rtlen < RADIOTAP_MIN_LEN || rtlen > pkt.len() {
        return None;
    }
    let present = get_u32(pkt, 4);
    let mut p = RADIOTAP_MIN_LEN;
    let mut q = present;
    while (q & RADIOTAP_EXT) != 0 {
        if p + 4 > rtlen {
            return None;
        }
        q = get_u32(pkt, p);
        p += 4;
    }
    let mut flags = 0u8;
    let mut rate = None;
    let mut dbm = None;
    if (present & RADIOTAP_TSFT) != 0 {
        // TSFT: 8-byte aligned, 8 bytes
        p = ((p + 7) & !7) + 8;
    }
    if (present & RADIOTAP_FLAGS) != 0 {
        if p < rtlen {
            flags = pkt[p];
        }
        p += 1;
    }
    if (present & RADIOTAP_RATE) != 0 {
        if p < rtlen {
            rate = Some(pkt[p]);
        }
        p += 1;
    }
    if (present & RADIOTAP_CHANNEL) != 0 {
        // Channel: 2-byte aligned, 4 bytes
        p = ((p + 1) & !1) + 4;
    }
    if (present & RADIOTAP_FHSS) != 0 {
        // FHSS: 2-byte aligned, 2 bytes
        p = ((p + 1) & !1) + 2;
    }
    if (present & RADIOTAP_DBM_ANTSIGNAL) != 0 {
        if p < rtlen {
            dbm = Some(pkt[p] as i8);
        }
    }

    if (flags & FLAG_BAD_FCS) != 0 {
        return None;
    }

    let mut frame = &pkt[rtlen..];
    if (flags & FLAG_FCS_AT_END) != 0 {
        if frame.len() < DOT11_HDR_LEN + FCS_LEN {
            return None;
        }
        let body = &frame[..frame.len() - FCS_LEN];
        let want = get_u32(frame, frame.len() - FCS_LEN);
        if crc32_ieee(body) != want {
            return None;
        }
        frame = body;
    }

    // On mac80211, TX-completion echoes carry TX_FLAGS without RATE.
    let is_tx_echo = rate.is_none();

    Some(RadiotapInfo {
        frame,
        dbm,
        is_tx_echo,
    })
}

/// Build a transmit radiotap header with `F_TX_NOACK` set (prevents 8x hardware
/// retries on unicast injected frames such as CTS).
pub fn build_tx_radiotap(rate: Option<u8>, flags: u8) -> Vec<u8> {
    let mut present = RADIOTAP_TX_FLAGS;
    let mut body = Vec::with_capacity(4);
    if flags != 0 {
        present |= RADIOTAP_FLAGS;
        body.push(flags);
    }
    if let Some(r) = rate {
        present |= RADIOTAP_RATE;
        body.push(r);
    }
    if (body.len() & 1) != 0 {
        body.push(0); // TX_FLAGS (u16) is 2-byte aligned
    }
    body.extend_from_slice(&TX_FLAG_NOACK.to_le_bytes());

    let total_len = (RADIOTAP_MIN_LEN + body.len()) as u16;
    let mut out = Vec::with_capacity(total_len as usize);
    out.push(0);
    out.push(0);
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&present.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

pub struct PcapRecord {
    pub ts: f64,
    pub frame: Vec<u8>,
}

/// Read all valid radiotap 802.11 records from a pcap file (little- or big-endian,
/// microsecond or nanosecond) or stdin (`-`).
pub fn read_pcap_records(path: &str) -> io::Result<Vec<PcapRecord>> {
    let mut reader: Box<dyn Read> = if path == "-" {
        Box::new(BufReader::new(io::stdin()))
    } else {
        Box::new(BufReader::new(File::open(Path::new(path))?))
    };
    read_pcap_records_from(&mut reader)
}

/// Read all valid radiotap 802.11 records from any byte stream.
pub fn read_pcap_records_from<R: Read>(reader: &mut R) -> io::Result<Vec<PcapRecord>> {
    let mut gh = [0u8; PCAP_GLOBAL_HDR_LEN];
    reader.read_exact(&mut gh)?;
    let (big_endian, nano) = match get_u32(&gh, 0) {
        PCAP_MAGIC_LE_US => (false, false),
        PCAP_MAGIC_LE_NS => (false, true),
        PCAP_MAGIC_BE_US => (true, false),
        PCAP_MAGIC_BE_NS => (true, true),
        PCAPNG_MAGIC => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pcapng is not supported; convert to classic pcap first (e.g. editcap -F pcap)",
            ))
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a pcap file",
            ))
        }
    };
    let read_u32 = |buf: &[u8], off: usize| -> u32 {
        let bytes = [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]];
        if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    };
    if read_u32(&gh, 20) != LINKTYPE_IEEE802_11_RADIOTAP {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture is not radiotap (linktype 127)",
        ));
    }

    let mut out = Vec::new();
    let mut rh = [0u8; PCAP_RECORD_HDR_LEN];
    let mut pkt = Vec::new();
    loop {
        match reader.read_exact(&mut rh) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let ts = read_u32(&rh, 0) as f64;
        let tu = read_u32(&rh, 4) as f64;
        let incl = read_u32(&rh, 8) as usize;
        if incl > PCAP_MAX_RECORD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt or oversized pcap record ({} bytes)", incl),
            ));
        }
        pkt.resize(incl, 0);
        match reader.read_exact(&mut pkt) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        if let Some(rt) = parse_radiotap(&pkt) {
            out.push(PcapRecord {
                ts: ts + tu / if nano { 1e9 } else { 1e6 },
                frame: rt.frame.to_vec(),
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_pcap(big_endian: bool, nano: bool, pkt: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let w32 = |v: u32, buf: &mut Vec<u8>| {
            if big_endian {
                buf.extend_from_slice(&v.to_be_bytes());
            } else {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        };
        // Magic is written as native 0xa1b2c3d4 / 0xa1b23c4d in the file's endianness.
        w32(if nano { PCAP_MAGIC_LE_NS } else { PCAP_MAGIC_LE_US }, &mut out);
        out.extend_from_slice(&[0u8; 16]); // version, tz, sigfigs, snaplen
        w32(LINKTYPE_IEEE802_11_RADIOTAP, &mut out);
        w32(100, &mut out);
        w32(if nano { 500_000_000 } else { 500_000 }, &mut out);
        w32(pkt.len() as u32, &mut out);
        w32(pkt.len() as u32, &mut out);
        out.extend_from_slice(pkt);
        out
    }

    #[test]
    fn reads_le_and_be_pcaps_and_rejects_pcapng() {
        // Minimal 8-byte radiotap header + 24-byte 802.11 frame.
        let mut pkt = vec![0u8; 8 + 24];
        pkt[2] = 8;
        pkt[8] = 0x08;
        for be in [false, true] {
            for nano in [false, true] {
                let raw = make_pcap(be, nano, &pkt);
                let recs = read_pcap_records_from(&mut Cursor::new(raw)).unwrap();
                assert_eq!(recs.len(), 1);
                assert!((recs[0].ts - 100.5).abs() < 1e-6);
                assert_eq!(recs[0].frame.len(), 24);
            }
        }
        let mut ng = vec![0u8; 24];
        ng[0..4].copy_from_slice(&PCAPNG_MAGIC.to_le_bytes());
        let err = read_pcap_records_from(&mut Cursor::new(ng))
            .err()
            .expect("pcapng should fail");
        assert!(err.to_string().contains("pcapng"));
    }
}
