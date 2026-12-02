use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

pub const RADIOTAP_FLAGS: u32 = 1 << 1;
pub const RADIOTAP_RATE: u32 = 1 << 2;
pub const RADIOTAP_TX_FLAGS: u32 = 1 << 15;
pub const TX_FLAG_NOACK: u16 = 0x0008;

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
/// the 4-byte FCS when `flags & 0x10` is set.
pub fn parse_radiotap(pkt: &[u8]) -> Option<RadiotapInfo<'_>> {
    if pkt.len() < 8 {
        return None;
    }
    let rtlen = u16::from_le_bytes([pkt[2], pkt[3]]) as usize;
    if rtlen < 8 || rtlen > pkt.len() {
        return None;
    }
    let present = u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let mut p = 8usize;
    let mut q = present;
    while (q & 0x8000_0000) != 0 {
        if p + 4 > rtlen {
            return None;
        }
        q = u32::from_le_bytes([pkt[p], pkt[p + 1], pkt[p + 2], pkt[p + 3]]);
        p += 4;
    }
    let mut flags = 0u8;
    let mut rate = None;
    let mut dbm = None;
    if (present & (1 << 0)) != 0 {
        // TSFT: 8-byte aligned, 8 bytes
        p = ((p + 7) & !7) + 8;
    }
    if (present & (1 << 1)) != 0 {
        if p < rtlen {
            flags = pkt[p];
        }
        p += 1;
    }
    if (present & (1 << 2)) != 0 {
        if p < rtlen {
            rate = Some(pkt[p]);
        }
        p += 1;
    }
    if (present & (1 << 3)) != 0 {
        // Channel: 2-byte aligned, 4 bytes
        p = ((p + 1) & !1) + 4;
    }
    if (present & (1 << 4)) != 0 {
        // FHSS: 2-byte aligned, 2 bytes
        p = ((p + 1) & !1) + 2;
    }
    if (present & (1 << 5)) != 0 {
        if p < rtlen {
            dbm = Some(pkt[p] as i8);
        }
    }

    if (flags & 0x40) != 0 {
        return None; // driver flagged bad FCS
    }

    let mut frame = &pkt[rtlen..];
    if (flags & 0x10) != 0 {
        if frame.len() < 28 {
            return None;
        }
        let body = &frame[..frame.len() - 4];
        let want = u32::from_le_bytes([
            frame[frame.len() - 4],
            frame[frame.len() - 3],
            frame[frame.len() - 2],
            frame[frame.len() - 1],
        ]);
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

    let total_len = (8 + body.len()) as u16;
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

/// Read all valid radiotap 802.11 records from a little-endian pcap file or stdin (`-`).
pub fn read_pcap_records(path: &str) -> io::Result<Vec<PcapRecord>> {
    let mut reader: Box<dyn Read> = if path == "-" {
        Box::new(BufReader::new(io::stdin()))
    } else {
        Box::new(BufReader::new(File::open(Path::new(path))?))
    };
    let mut gh = [0u8; 24];
    reader.read_exact(&mut gh)?;
    let magic = u32::from_le_bytes([gh[0], gh[1], gh[2], gh[3]]);
    let nano = match magic {
        0xa1b2_c3d4 => false,
        0xa1b2_3c4d => true,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a little-endian pcap file (pcapng is not supported)",
            ))
        }
    };
    let linktype = u32::from_le_bytes([gh[20], gh[21], gh[22], gh[23]]);
    if linktype != 127 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture is not radiotap (linktype 127)",
        ));
    }

    let mut out = Vec::new();
    let mut rh = [0u8; 16];
    let mut pkt = Vec::new();
    loop {
        match reader.read_exact(&mut rh) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let ts = u32::from_le_bytes([rh[0], rh[1], rh[2], rh[3]]) as f64;
        let tu = u32::from_le_bytes([rh[4], rh[5], rh[6], rh[7]]) as f64;
        let incl = u32::from_le_bytes([rh[8], rh[9], rh[10], rh[11]]) as usize;
        if incl > 65536 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized pcap record",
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
