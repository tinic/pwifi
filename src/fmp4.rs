//! Minimal pure-Rust HEVC (H.265) fragmented MP4 (ISO BMFF) muxer.
//!
//! Produces spec-compliant `hvc1` initialization segments (`ftyp` + `moov` + `mvex`)
//! and media fragments (`moof` + `mdat`) suitable for:
//! - Browser Media Source Extensions (MSE) over WebSocket
//! - Native fMP4 HLS (iOS Safari)
//! - Continuous `.mp4` disk recordings (playable with HTML5 `<video>`, VLC, ffmpeg)

/// Strip a leading Annex-B start code (`00 00 00 01` or `00 00 01`) if present.
pub fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[0..4] == [0, 0, 0, 1] {
        &nal[4..]
    } else if nal.len() >= 3 && nal[0..3] == [0, 0, 1] {
        &nal[3..]
    } else {
        nal
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile_space: u8,
    pub tier_flag: u8,
    pub profile_idc: u8,
    pub profile_compatibility_flags: u32,
    pub constraint_indicator_flags: [u8; 6],
    pub level_idc: u8,
    pub chroma_format_idc: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub width: u16,
    pub height: u16,
}

impl Default for SpsInfo {
    fn default() -> Self {
        Self {
            profile_space: 0,
            tier_flag: 0,
            profile_idc: 1, // Main
            profile_compatibility_flags: 0x6000_0000,
            constraint_indicator_flags: [0xb0, 0, 0, 0, 0, 0],
            level_idc: 93, // Level 3.1 (720p30)
            chroma_format_idc: 1,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            width: 1280,
            height: 720,
        }
    }
}

impl SpsInfo {
    /// RFC 6381 / ISO 14496-15 Annex E.3 codec string, e.g. `hvc1.1.6.L93.B0`.
    pub fn codec_string(&self) -> String {
        let space = match self.profile_space {
            1 => "A",
            2 => "B",
            3 => "C",
            _ => "",
        };
        let compat_rev = self.profile_compatibility_flags.reverse_bits();
        let tier = if self.tier_flag != 0 { 'H' } else { 'L' };
        let mut last_nz = 0usize;
        for (i, &b) in self.constraint_indicator_flags.iter().enumerate() {
            if b != 0 {
                last_nz = i;
            }
        }
        let mut constraints = String::new();
        for &b in &self.constraint_indicator_flags[..=last_nz] {
            constraints.push('.');
            constraints.push_str(&format!("{:X}", b));
        }
        format!(
            "hvc1.{}{}.{:X}.{}{}{}",
            space, self.profile_idc, compat_rev, tier, self.level_idc, constraints
        )
    }
}

fn ebsp_to_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &b in ebsp {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> shift) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit()?;
        }
        Some(v)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1).wrapping_add(suffix))
    }
}

/// Parse an HEVC SPS NALU (with or without Annex-B start code).
pub fn parse_hevc_sps(raw_sps: &[u8]) -> Option<SpsInfo> {
    let sps = strip_start_code(raw_sps);
    if sps.len() < 16 {
        return None;
    }
    // 2-byte HEVC NAL unit header
    let rbsp = ebsp_to_rbsp(&sps[2..]);
    let mut br = BitReader::new(&rbsp);

    let _vps_id = br.read_bits(4)?;
    let max_sub_layers_minus1 = br.read_bits(3)? as usize;
    let _temporal_id_nesting = br.read_bit()?;

    // profile_tier_level(1, max_sub_layers_minus1)
    let profile_space = br.read_bits(2)? as u8;
    let tier_flag = br.read_bit()? as u8;
    let profile_idc = br.read_bits(5)? as u8;
    let profile_compatibility_flags = br.read_bits(32)?;
    let mut constraint_indicator_flags = [0u8; 6];
    for b in &mut constraint_indicator_flags {
        *b = br.read_bits(8)? as u8;
    }
    let level_idc = br.read_bits(8)? as u8;

    if max_sub_layers_minus1 > 0 {
        let mut sub_profile = [false; 8];
        let mut sub_level = [false; 8];
        for i in 0..max_sub_layers_minus1.min(8) {
            sub_profile[i] = br.read_bit()? != 0;
            sub_level[i] = br.read_bit()? != 0;
        }
        for _ in max_sub_layers_minus1..8 {
            br.read_bits(2)?;
        }
        for i in 0..max_sub_layers_minus1.min(8) {
            if sub_profile[i] {
                br.read_bits(32)?;
                br.read_bits(32)?;
                br.read_bits(24)?;
            }
            if sub_level[i] {
                br.read_bits(8)?;
            }
        }
    }

    let _sps_id = br.read_ue()?;
    let chroma_format_idc = br.read_ue()? as u8;
    if chroma_format_idc == 3 {
        let _separate_colour_plane = br.read_bit()?;
    }
    let pic_w = br.read_ue()?;
    let pic_h = br.read_ue()?;
    let mut width = pic_w;
    let mut height = pic_h;

    if br.read_bit()? != 0 {
        let left = br.read_ue()?;
        let right = br.read_ue()?;
        let top = br.read_ue()?;
        let bottom = br.read_ue()?;
        let (sub_w, sub_h) = match chroma_format_idc {
            1 => (2u32, 2u32),
            2 => (2u32, 1u32),
            _ => (1u32, 1u32),
        };
        width = width.saturating_sub(sub_w * (left + right));
        height = height.saturating_sub(sub_h * (top + bottom));
    }

    let bit_depth_luma_minus8 = br.read_ue()? as u8;
    let bit_depth_chroma_minus8 = br.read_ue()? as u8;

    Some(SpsInfo {
        profile_space,
        tier_flag,
        profile_idc,
        profile_compatibility_flags,
        constraint_indicator_flags,
        level_idc,
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        width: width.clamp(16, 8192) as u16,
        height: height.clamp(16, 8192) as u16,
    })
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.push(((flags >> 16) & 0xff) as u8);
    body.push(((flags >> 8) & 0xff) as u8);
    body.push((flags & 0xff) as u8);
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

fn identity_matrix() -> [u8; 36] {
    let mut m = [0u8; 36];
    m[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[32..36].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    m
}

fn build_hvcc(info: &SpsInfo, vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(64 + vps.len() + sps.len() + pps.len());
    b.push(1); // configurationVersion
    b.push(
        ((info.profile_space & 0x03) << 6)
            | ((info.tier_flag & 0x01) << 5)
            | (info.profile_idc & 0x1f),
    );
    b.extend_from_slice(&info.profile_compatibility_flags.to_be_bytes());
    b.extend_from_slice(&info.constraint_indicator_flags);
    b.push(info.level_idc);
    b.extend_from_slice(&0xf000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
    b.push(0xfc); // parallelismType = 0
    b.push(0xfc | (info.chroma_format_idc & 0x03));
    b.push(0xf8 | (info.bit_depth_luma_minus8 & 0x07));
    b.push(0xf8 | (info.bit_depth_chroma_minus8 & 0x07));
    b.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
    // constantFrameRate(2)=0, numTemporalLayers(3)=1, temporalIdNested(1)=1, lengthSizeMinusOne(2)=3
    b.push(0x0f);
    b.push(3); // numOfArrays: VPS, SPS, PPS

    for (nal_type, data) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        b.push(0x80 | nal_type); // array_completeness=1
        b.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
        b.extend_from_slice(&(data.len() as u16).to_be_bytes());
        b.extend_from_slice(data);
    }

    mp4_box(b"hvcC", &b)
}

/// Build an fMP4 initialization segment (`ftyp` + `moov` with `hvc1` and `mvex`).
/// Timescale is 90,000 Hz.
pub fn build_init_segment(vps_in: &[u8], sps_in: &[u8], pps_in: &[u8]) -> (Vec<u8>, SpsInfo) {
    let vps = strip_start_code(vps_in);
    let sps = strip_start_code(sps_in);
    let pps = strip_start_code(pps_in);
    let info = parse_hevc_sps(sps).unwrap_or_default();

    // ftyp
    let mut ftyp_body = Vec::with_capacity(24);
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    for brand in [b"isom", b"iso5", b"iso6", b"mp41"] {
        ftyp_body.extend_from_slice(brand);
    }
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    // mvhd (version 0)
    let mut mvhd_body = Vec::with_capacity(96);
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mvhd_body.extend_from_slice(&90_000u32.to_be_bytes()); // timescale
    mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // duration
    mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_body.extend_from_slice(&[0u8; 10]); // reserved
    mvhd_body.extend_from_slice(&identity_matrix());
    mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_body.extend_from_slice(&2u32.to_be_bytes()); // next_track_id
    let mvhd = full_box(b"mvhd", 0, 0, &mvhd_body);

    // tkhd (version 0, flags = 3: enabled | in_movie)
    let mut tkhd_body = Vec::with_capacity(80);
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    tkhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // duration
    tkhd_body.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // volume (video = 0)
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&identity_matrix());
    tkhd_body.extend_from_slice(&((info.width as u32) << 16).to_be_bytes());
    tkhd_body.extend_from_slice(&((info.height as u32) << 16).to_be_bytes());
    let tkhd = full_box(b"tkhd", 0, 3, &tkhd_body);

    // mdhd (version 0)
    let mut mdhd_body = Vec::with_capacity(20);
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&90_000u32.to_be_bytes());
    mdhd_body.extend_from_slice(&0u32.to_be_bytes());
    mdhd_body.extend_from_slice(&0x55c4u16.to_be_bytes()); // 'und'
    mdhd_body.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);

    // hdlr
    let mut hdlr_body = Vec::with_capacity(33);
    hdlr_body.extend_from_slice(&0u32.to_be_bytes());
    hdlr_body.extend_from_slice(b"vide");
    hdlr_body.extend_from_slice(&[0u8; 12]);
    hdlr_body.extend_from_slice(b"VideoHandler\0");
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);

    // vmhd
    let vmhd = full_box(b"vmhd", 0, 1, &[0u8; 8]);

    // dinf -> dref -> url
    let url = full_box(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(4 + url.len());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let dref = full_box(b"dref", 0, 0, &dref_body);
    let dinf = mp4_box(b"dinf", &dref);

    // stsd -> hvc1 -> hvcC
    let hvcc = build_hvcc(&info, vps, sps, pps);
    let mut hvc1_body = Vec::with_capacity(78 + hvcc.len());
    hvc1_body.extend_from_slice(&[0u8; 6]); // reserved
    hvc1_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    hvc1_body.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    hvc1_body.extend_from_slice(&info.width.to_be_bytes());
    hvc1_body.extend_from_slice(&info.height.to_be_bytes());
    hvc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    hvc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    hvc1_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    hvc1_body.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    hvc1_body.extend_from_slice(&[0u8; 32]); // compressorname
    hvc1_body.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24
    hvc1_body.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    hvc1_body.extend_from_slice(&hvcc);
    let hvc1 = mp4_box(b"hvc1", &hvc1_body);

    let mut stsd_body = Vec::with_capacity(4 + hvc1.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&hvc1);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);

    let stts = full_box(b"stts", 0, 0, &0u32.to_be_bytes());
    let stsc = full_box(b"stsc", 0, 0, &0u32.to_be_bytes());
    let stsz = full_box(b"stsz", 0, 0, &[0u8; 8]);
    let stco = full_box(b"stco", 0, 0, &0u32.to_be_bytes());

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
    let stbl = mp4_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    let trak = mp4_box(b"trak", &trak_body);

    // mvex -> trex
    let mut trex_body = Vec::with_capacity(20);
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex_body.extend_from_slice(&3000u32.to_be_bytes()); // default_sample_duration (33.3ms @ 90kHz)
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex_body.extend_from_slice(&0x0101_0000u32.to_be_bytes()); // default_sample_flags (non-sync)
    let trex = full_box(b"trex", 0, 0, &trex_body);
    let mvex = mp4_box(b"mvex", &trex);

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak);
    moov_body.extend_from_slice(&mvex);
    let moov = mp4_box(b"moov", &moov_body);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    (out, info)
}

pub struct FragSample<'a> {
    pub duration_90k: u32,
    pub is_idr: bool,
    pub nalus: &'a [Vec<u8>],
}

/// Convert raw NALU slices into 4-byte big-endian length-prefixed AVCC/HVCC sample bytes,
/// omitting out-of-band parameter sets (VPS=32, SPS=33, PPS=34) for strict `hvc1` compliance.
fn pack_hvcc_sample(nalus: &[Vec<u8>], out: &mut Vec<u8>) -> usize {
    let start = out.len();
    for nalu in nalus {
        let n = strip_start_code(nalu);
        if n.is_empty() {
            continue;
        }
        let nal_type = (n[0] >> 1) & 0x3f;
        if nal_type == 32 || nal_type == 33 || nal_type == 34 {
            continue;
        }
        out.extend_from_slice(&(n.len() as u32).to_be_bytes());
        out.extend_from_slice(n);
    }
    out.len() - start
}

/// Build a single- or multi-sample fMP4 media fragment (`moof` + `mdat`).
pub fn build_media_fragment(
    seq: u32,
    base_decode_time_90k: u64,
    samples: &[FragSample<'_>],
) -> Vec<u8> {
    let est_mdat: usize = samples
        .iter()
        .flat_map(|s| s.nalus.iter())
        .map(|n| n.len() + 4)
        .sum();
    let mut mdat_payload = Vec::with_capacity(est_mdat);
    let mut sample_sizes = Vec::with_capacity(samples.len());
    for s in samples {
        let sz = pack_hvcc_sample(s.nalus, &mut mdat_payload);
        sample_sizes.push(sz as u32);
    }

    let mfhd = full_box(b"mfhd", 0, 0, &seq.to_be_bytes());
    // tfhd: flags = 0x020000 (default-base-is-moof)
    let tfhd = full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
    // tfdt: version 1 (64-bit baseMediaDecodeTime)
    let tfdt = full_box(b"tfdt", 1, 0, &base_decode_time_90k.to_be_bytes());

    // trun: flags = 0x000701 (data-offset | sample-duration | sample-size | sample-flags)
    let trun_payload_len = 8 + samples.len() * 12;
    let trun_box_len = 12 + trun_payload_len;
    let traf_box_len = 8 + tfhd.len() + tfdt.len() + trun_box_len;
    let moof_box_len = 8 + mfhd.len() + traf_box_len;
    let data_offset = (moof_box_len + 8) as i32; // start of mdat payload relative to moof

    let mut trun_body = Vec::with_capacity(trun_payload_len);
    trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for (s, &sz) in samples.iter().zip(sample_sizes.iter()) {
        let flags: u32 = if s.is_idr { 0x0200_0000 } else { 0x0101_0000 };
        trun_body.extend_from_slice(&s.duration_90k.to_be_bytes());
        trun_body.extend_from_slice(&sz.to_be_bytes());
        trun_body.extend_from_slice(&flags.to_be_bytes());
    }
    let trun = full_box(b"trun", 0, 0x000701, &trun_body);

    let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = mp4_box(b"traf", &traf_body);

    let mut moof_body = Vec::with_capacity(mfhd.len() + traf.len());
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    let moof = mp4_box(b"moof", &moof_body);

    let mdat = mp4_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}

/// Convenience helper for a single-frame fragment (MSE low-latency streaming).
pub fn build_frame_fragment(
    seq: u32,
    pts_90k: u64,
    duration_90k: u32,
    is_idr: bool,
    nalus: &[Vec<u8>],
) -> Vec<u8> {
    build_media_fragment(
        seq,
        pts_90k,
        &[FragSample {
            duration_90k,
            is_idr,
            nalus,
        }],
    )
}

/// Convert microseconds to 90 kHz ticks.
pub fn us_to_90k(us: u64) -> u64 {
    (us as u128 * 90_000 / 1_000_000) as u64
}

/// One frame at 30 fps, in 90 kHz ticks.
pub const DEFAULT_FRAME_90K: u32 = 3000;
/// Gaps of 2 s or more between frames are not trusted as durations.
const MAX_FRAME_GAP_90K: u64 = 180_000;

/// Duration of the previous frame given its pts and this frame's, falling back
/// to one frame at 30 fps when there is no usable previous pts.
pub fn frame_duration_90k(prev_pts: Option<u64>, pts: u64) -> u32 {
    match prev_pts {
        Some(prev) if pts > prev && pts - prev < MAX_FRAME_GAP_90K => (pts - prev) as u32,
        _ => DEFAULT_FRAME_90K,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_string_default_720p() {
        let info = SpsInfo::default();
        assert_eq!(info.codec_string(), "hvc1.1.6.L93.B0");
    }

    #[test]
    fn init_and_fragment_boxes_valid() {
        let vps = [0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0xac, 0x09];
        let sps = [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0x80];
        let pps = [0x44, 0x01, 0xc1, 0x73, 0xd1, 0x89];
        let (init, info) = build_init_segment(&vps, &sps, &pps);
        assert_eq!(&init[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes([init[0], init[1], init[2], init[3]]) as usize;
        assert_eq!(&init[ftyp_len + 4..ftyp_len + 8], b"moov");
        assert_eq!(info.width, 1280);
        assert_eq!(info.height, 720);
        assert_eq!(info.profile_idc, 1);
        assert_eq!(info.level_idc, 93);
        assert_eq!(info.codec_string(), "hvc1.1.6.L93.B0");

        let frag = build_frame_fragment(1, 0, 3000, true, &[vec![0x26, 0x01, 0xde, 0xad]]);
        let moof_len = u32::from_be_bytes([frag[0], frag[1], frag[2], frag[3]]) as usize;
        assert_eq!(&frag[4..8], b"moof");
        assert_eq!(&frag[moof_len + 4..moof_len + 8], b"mdat");
        // Verify mdat contains 4-byte length (4) + 4-byte NALU
        assert_eq!(frag.len() - (moof_len + 8), 8);
    }
}
