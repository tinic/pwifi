"""Tests for tools/pwifi_extract.py on synthetic pWiFi captures.

The fixtures are real pcap records: a radiotap header, an 802.11 data frame and
the camera's own transport / rdhM block format as described in
docs/protocol.md. That exercises the whole path (pcap -> radiotap -> blocks ->
units -> H.265) without a camera or a capture from one.
"""
import io
import struct
import subprocess
import sys
import zlib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'tools'))
import pwifi_extract as px  # noqa: E402

TOOL = str(ROOT / 'tools' / 'pwifi_extract.py')

# VPS / SPS / PPS exactly as the camera sends them (Annex-B, 4-byte start code)
VPS = b'\x00\x00\x00\x01\x40\x01\x0c\x01\xff\xff\x01\x60\x00\x00\x03\x00'
SPS = b'\x00\x00\x00\x01\x42\x01\x01\x01\x60\x00\x00\x03\x00\x90\x00\x00'
PPS = b'\x00\x00\x00\x01\x44\x01\xc0\x73\xc0\x89'
PS = VPS + SPS + PPS

PAIR_A = b'\x11\x22\x33\x44'
PAIR_B = b'\xaa\xbb\xcc\xdd'

IDR_HEVC = b'\x00\x00\x00\x01\x26\x01' + bytes(range(256)) * 2
IDR_HEVC_B = b'\x00\x00\x00\x01\x26\x01' + b'B' * 300


def p_hevc(i, n=200):
    return b'\x00\x00\x00\x01\x02\x01' + bytes([i & 0xff]) * n


def standard_frames(n_p=3):
    return ([(0x33, VPS), (0x33, SPS), (0x33, PPS), (0x44, IDR_HEVC)]
            + [(0x33, p_hevc(i)) for i in range(n_p)])


def expected_from(frames):
    """What the extractor must write: PS in front of the first complete IDR, then every frame."""
    out = bytearray()
    started = False
    for kind, hevc in frames:
        if kind == 0x44 and not started:
            out += PS
            started = True
        if started:
            out += hevc
    return bytes(out)


# --------------------------------------------------------------------------- fixture builders
def frame_header(kind, size, ts=0, counter=0):
    assert kind in (0x33, 0x44)
    return (struct.pack('<I', (kind << 24) | 0x6699CC) + bytes([0])
            + size.to_bytes(3, 'little') + struct.pack('<II', ts, counter))


def block(payload, counter=0, ts=0):
    return b'rdhM' + struct.pack('<HHI', len(payload), counter, ts) + b'\x00\x00\x00\x00' + payload


def transport(unit, blocks, marker=b'\xc0\xc0'):
    body = struct.pack('<H2sHH2sHHH', unit, b'ir', (unit + len(blocks) - 1) % 2048,
                       (unit + len(blocks)) % 2048, marker, 0, 0xFFFF, 0)
    for b in blocks:
        span = -(-len(b) // 512)
        body += b + b'\x00' * (span * 512 - len(b))
    return body


def dot11(body, pair=PAIR_A, role=0x50, n=0, addr3=b'BK7231'):
    return (bytes([0x08, 0x00, 0x00, 0x00])          # data frame, no DS bits
            + b'\x02\x00\x00\x00\x00\x09'            # addr1: the monitor
            + bytes([(n << 4) & 0xF0, role]) + pair  # addr2: counter, role, pair ID
            + addr3 + b'\x00\x00' + body)


def radiotap(frame, flags=0, fcs=False, tsft=False):
    present = 0
    fields = b''
    if tsft:
        present |= 1
        fields += struct.pack('<Q', 123456)          # 8-byte aligned at offset 8
    if flags or fcs:
        present |= 2
        fields += bytes([flags | (0x10 if fcs else 0)])
    hdr = struct.pack('<BBHI', 0, 0, 8 + len(fields), present) + fields
    data = frame + (struct.pack('<I', zlib.crc32(frame)) if fcs else b'')
    return hdr + data


def write_pcap(path, records, nano=False, endian='<', linktype=127):
    magic = 0xA1B23C4D if nano else 0xA1B2C3D4
    with open(path, 'wb') as f:
        f.write(struct.pack(endian + 'IHHiIII', magic, 2, 4, 0, 0, 65535, linktype))
        for ts, pkt in records:
            sec = int(ts)
            frac = ts - sec
            f.write(struct.pack(endian + 'IIII', sec,
                                int(round(frac * (1e9 if nano else 1e6))), len(pkt), len(pkt)))
            f.write(pkt)


def camera_records(pair, frames, t0=0.0, dt=0.5, start_unit=0):
    """Pack this camera's frames into 1-3 unit video packets, one block per 496-byte chunk."""
    records = []
    unit = start_unit
    ts = t0
    for kind, hevc in frames:
        payload = frame_header(kind, len(hevc)) + hevc
        chunks = [payload[i:i + 496] for i in range(0, len(payload), 496)]
        blocks = [block(c) for c in chunks]
        for i in range(0, len(blocks), 3):
            group = blocks[i:i + 3]
            records.append((ts, radiotap(dot11(transport(unit, group), pair))))
            unit = (unit + len(group)) % 2048
            ts += dt
    return records


def filler_frame(pair=PAIR_A):
    return dot11(transport(0, [], marker=b'\xc0\x00'), pair)


def run_tool(*args, data=None):
    return subprocess.run([sys.executable, TOOL] + list(args), input=data, capture_output=True)


@pytest.fixture
def capture(tmp_path):
    def make(records, **kw):
        p = tmp_path / ('cap%d.pcap' % len(list(tmp_path.iterdir())))
        write_pcap(p, records, **kw)
        return p
    return make


# --------------------------------------------------------------------------- radiotap
GOOD_FRAME = b'\x08' + b'\x00' * 23 + b'x' * 600


def test_radiotap_minimal_header():
    assert px.radiotap_strip(radiotap(GOOD_FRAME)) == GOOD_FRAME


def test_radiotap_tsft_then_flags():
    pkt = radiotap(GOOD_FRAME, flags=0x00, fcs=True, tsft=True)
    assert len(pkt) == 8 + 8 + 1 + len(GOOD_FRAME) + 4
    assert px.radiotap_strip(pkt) == GOOD_FRAME


def test_radiotap_extended_presence_bitmap():
    pkt = struct.pack('<BBHII', 0, 0, 12, 0x80000000, 0) + GOOD_FRAME
    assert px.radiotap_strip(pkt) == GOOD_FRAME


def test_radiotap_truncated_header_is_none():
    assert px.radiotap_strip(b'') is None
    assert px.radiotap_strip(b'\x00\x00\x10\x00') is None              # rtlen past the record
    assert px.radiotap_strip(struct.pack('<BBHI', 0, 0, 10, 0x80000000)) is None


def test_radiotap_driver_bad_fcs_flag():
    assert px.radiotap_strip(radiotap(GOOD_FRAME, flags=0x40, fcs=True)) is None


def test_radiotap_checks_fcs_itself():
    frame = dot11(transport(0, [block(b'x' * 100)]))
    assert px.radiotap_strip(radiotap(frame, fcs=True)) == frame
    bad = bytearray(radiotap(frame, fcs=True))
    bad[-1] ^= 0xFF
    assert px.radiotap_strip(bytes(bad)) is None


def test_radiotap_fcs_flag_on_a_short_frame():
    frame = b'\x08' + b'\x00' * 20                        # 21 bytes, cannot hold an FCS
    assert px.radiotap_strip(radiotap(frame, fcs=True)) is None


# --------------------------------------------------------------------------- pcap container
def test_pcap_rejects_pcapng(tmp_path):
    p = tmp_path / 'x.pcapng'
    p.write_bytes(b'\x0a\x0d\x0d\x0a' + b'\x00' * 40)
    with pytest.raises(SystemExit) as e:
        list(px.pcap_records(open(p, 'rb')))
    assert e.value.code == 2


def test_pcap_rejects_non_radiotap(tmp_path):
    p = tmp_path / 'eth.pcap'
    write_pcap(p, [], linktype=1)
    with pytest.raises(SystemExit) as e:
        list(px.pcap_records(open(p, 'rb')))
    assert e.value.code == 2


def test_pcap_rejects_empty_input(tmp_path):
    p = tmp_path / 'empty.pcap'
    p.write_bytes(b'')
    with pytest.raises(SystemExit) as e:
        list(px.pcap_records(open(p, 'rb')))
    assert e.value.code == 2


def test_pcap_rejects_absurd_record_length(tmp_path):
    p = tmp_path / 'bad.pcap'
    write_pcap(p, [])
    with open(p, 'ab') as f:
        f.write(struct.pack('<IIII', 1, 0, 4 << 20, 4 << 20))
    with pytest.raises(SystemExit) as e:
        list(px.pcap_records(open(p, 'rb')))
    assert e.value.code == 2


def test_pcap_short_final_record_is_counted(capture):
    cap = capture(camera_records(PAIR_A, standard_frames()))
    cap.write_bytes(cap.read_bytes()[:-4])
    counters = {}
    records = list(px.pcap_records(open(cap, 'rb'), counters))
    assert counters['short_records'] == 1
    assert records                                     # everything before the tear still parsed


def test_pcap_nanosecond_timestamps(capture):
    recs = camera_records(PAIR_A, standard_frames(1))
    cap = capture(recs, nano=True)
    parsed = list(px.pcap_records(open(cap, 'rb')))
    assert len(parsed) == len(recs)
    assert parsed[1][0] - parsed[0][0] == pytest.approx(0.5, abs=1e-6)


def test_pcap_big_endian_file(capture):
    recs = camera_records(PAIR_A, standard_frames(1))
    cap = capture(recs, endian='>')
    parsed = list(px.pcap_records(open(cap, 'rb')))
    assert len(parsed) == len(recs)
    assert parsed[0][1] == recs[0][1][8:]              # radiotap stripped, frame intact


# --------------------------------------------------------------------------- pWiFi framing
def test_camera_key_is_the_pair_id():
    assert px.camera_key(dot11(b'', pair=b'\xde\xad\xbe\xef')) == 'deadbeef'


def test_nal_type_accepts_both_start_code_lengths():
    assert px.nal_type(VPS) == 32
    assert px.nal_type(b'\x00\x00\x01\x40\x01') == 32
    assert px.nal_type(b'\x00\x00\x01\x42\x01') == 33
    assert px.nal_type(b'\x40\x01') == -1
    assert px.nal_type(b'') == -1
    assert px.nal_type(b'\x00\x00\x00\x01') == -1


def test_video_blocks_ignores_filler():
    assert list(px.video_blocks(filler_frame())) == []


def test_video_blocks_requires_the_camera_addr3():
    frame = dot11(transport(0, [block(b'x' * 32)]), addr3=b'MR6612')
    assert list(px.video_blocks(frame)) == []


def test_video_blocks_ignores_short_frames():
    assert list(px.video_blocks(dot11(b'\x00' * 100))) == []
    assert list(px.video_blocks(b'')) == []


def test_video_blocks_reads_every_block_in_a_packet():
    blocks = [block(b'\x00' * 10), block(b'\x01' * 10), block(b'\x02' * 10)]
    got = list(px.video_blocks(dot11(transport(9, blocks))))
    assert [(u, s, len(p)) for u, s, p in got] == [(9, 1, 10), (10, 1, 10), (11, 1, 10)]
    assert [p[0] for _, _, p in got] == [0, 1, 2]


def test_video_blocks_spans_whole_units_for_a_big_block():
    got = list(px.video_blocks(dot11(transport(0, [block(b'x' * 1000)]))))
    assert [(u, s) for u, s, _ in got] == [(0, 2)]


def test_video_blocks_clamps_a_truncated_block():
    body = struct.pack('<H2sHH2sHHH', 0, b'ir', 0, 10, b'\xc0\xc0', 0, 0xFFFF, 0)
    body += b'rdhM' + struct.pack('<HHI', 5000, 0, 0) + b'\x00' * 4 + b'x' * 496
    counters = {}
    got = list(px.video_blocks(dot11(body), counters))
    assert len(got) == 1
    assert len(got[0][2]) == 496                        # clamped to what the packet holds
    assert got[0][1] == 10                              # the layout span still comes from the header
    assert counters['truncated_blocks'] == 1


# --------------------------------------------------------------------------- reassembler
def add_frame(r, t, unit, kind, hevc):
    payload = frame_header(kind, len(hevc)) + hevc
    chunks = [payload[i:i + 496] for i in range(0, len(payload), 496)]
    for c in chunks:
        r.add(t, unit, 1, c)
        unit = (unit + 1) % 2048
    return unit


def test_reassembler_writes_ps_before_every_idr():
    frames = standard_frames(2)
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    unit, t = 0, 0.0
    for kind, hevc in frames:
        unit = add_frame(r, t, unit, kind, hevc)
        t += 1
    r.close()
    assert buf.getvalue() == expected_from(frames)
    assert r.n['written'] == 3                           # IDR + two P frames


def test_reassembler_waits_for_all_three_parameter_sets():
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    unit = 0
    unit = add_frame(r, 0, unit, 0x33, VPS)
    unit = add_frame(r, 1, unit, 0x33, SPS)
    unit = add_frame(r, 2, unit, 0x44, IDR_HEVC)
    r.close()
    assert buf.getvalue() == b''
    assert r.n['idr'] == 1


def test_reassembler_ignores_frames_until_the_first_idr():
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    unit = 0
    unit = add_frame(r, 0, unit, 0x33, p_hevc(0))
    unit = add_frame(r, 1, unit, 0x33, p_hevc(1))
    r.close()
    assert buf.getvalue() == b''


def test_reassembler_retransmission_newest_copy_wins():
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0.5)
    unit = 0
    unit = add_frame(r, 0.0, unit, 0x33, VPS)
    unit = add_frame(r, 0.1, unit, 0x33, SPS)
    unit = add_frame(r, 0.2, unit, 0x33, PPS)
    # a two-unit IDR whose second unit is retransmitted with different bytes
    payload = frame_header(0x44, len(IDR_HEVC)) + IDR_HEVC
    first, second = payload[:496], payload[496:]
    r.add(0.3, 3, 1, first)
    r.add(0.4, 4, 1, b'Z' * len(second))
    r.add(0.5, 4, 1, second)
    r.flush(2.0)
    r.close()
    assert r.n['retrans'] == 1
    assert buf.getvalue() == PS + IDR_HEVC


def test_reassembler_gap_drops_the_frame_but_not_the_stream():
    frames = standard_frames(3)
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    unit, t = 0, 0.0
    for i, (kind, hevc) in enumerate(frames):
        if i == len(frames) - 1:                         # lose the last P frame entirely
            r.add(t, unit, 1, frame_header(0x33, len(hevc)) + hevc[:10])
            r.add(t + 1, (unit + 2) % 2048, 1, p_hevc(9))  # a later unit arrives, so the gap is seen
            t += 2
            continue
        unit = add_frame(r, t, unit, kind, hevc)
        t += 1
    r.close()
    assert r.n['broken'] == 1
    assert r.n['skipped_units'] >= 1
    assert buf.getvalue() == expected_from(frames[:-1])


def test_reassembler_survives_the_unit_counter_wrapping():
    frames = standard_frames(2)
    big = [(kind, hevc) for kind, hevc in frames]
    big[3] = (0x44, b'\x00\x00\x00\x01\x26\x01' + b'I' * 2000)
    big[4] = (0x33, b'\x00\x00\x00\x01\x02\x01' + b'P' * 900)
    big[5] = (0x33, b'\x00\x00\x00\x01\x02\x01' + b'Q' * 900)
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    unit, t = 2040, 0.0
    for kind, hevc in big:
        unit = add_frame(r, t, unit, kind, hevc)
        t += 1
    r.close()
    assert buf.getvalue() == expected_from(big)
    assert r.n['skipped_units'] == 0


def test_reassembler_ignores_a_late_copy_of_a_consumed_unit():
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    r.add(0, 0, 1, frame_header(0x33, 4) + b'aaaa')
    r.add(1, 2050, 1, b'late')                          # 2050 is "behind" unit 1 by the counter
    assert r.pending == {}
    assert r.n['retrans'] == 0


def test_reassembler_close_writes_the_last_frame():
    frames = standard_frames(1)
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=10)        # nothing is released by time alone
    unit = 0
    for kind, hevc in frames:
        unit = add_frame(r, 0, unit, kind, hevc)
    r.close()
    assert buf.getvalue() == expected_from(frames)


def test_reassembler_drops_a_frame_whose_size_does_not_match():
    buf = io.BytesIO()
    r = px.Reassembler(buf, stats=False, hold=0)
    r.add(0, 0, 1, frame_header(0x33, len(VPS)) + VPS)
    r.add(1, 1, 1, frame_header(0x33, len(SPS)) + SPS)
    r.add(2, 2, 1, frame_header(0x33, len(PPS)) + PPS)
    r.add(3, 3, 1, frame_header(0x44, 500) + IDR_HEVC)   # header claims more than arrived
    r.add(4, 4, 1, frame_header(0x33, 4) + b'next')
    r.close()
    assert r.n['broken'] == 1
    assert IDR_HEVC not in buf.getvalue()


# --------------------------------------------------------------------------- CLI end to end
def test_cli_single_camera_to_stdout(capture):
    frames = standard_frames()
    cap = capture(camera_records(PAIR_A, frames))
    r = run_tool(str(cap))
    assert r.returncode == 0, r.stderr
    assert r.stdout == expected_from(frames)
    assert b'done:' in r.stderr


def test_cli_writes_the_output_file(capture, tmp_path):
    frames = standard_frames()
    cap = capture(camera_records(PAIR_A, frames))
    out = tmp_path / 'video.h265'
    r = run_tool(str(cap), '-o', str(out))
    assert r.returncode == 0, r.stderr
    assert out.read_bytes() == expected_from(frames)
    assert r.stdout == b''


def test_cli_keeps_two_cameras_apart(capture, tmp_path):
    a = camera_records(PAIR_A, standard_frames())
    b = camera_records(PAIR_B, [(0x33, VPS), (0x33, SPS), (0x33, PPS), (0x44, IDR_HEVC_B),
                                (0x33, p_hevc(7, 150))], t0=0.25)
    cap = capture(sorted(a + b, key=lambda rec: rec[0]))
    out = tmp_path / 'video.h265'
    r = run_tool(str(cap), '-o', str(out))
    assert r.returncode == 0, r.stderr
    files = sorted(p.name for p in tmp_path.glob('*.h265'))
    assert files == ['video-11223344.h265'] or files == ['video-aabbccdd.h265', 'video.h265']
    # the first camera in the file owns the plain name
    assert out.read_bytes() == expected_from(standard_frames())
    assert (tmp_path / 'video-aabbccdd.h265').read_bytes() == PS + IDR_HEVC_B + p_hevc(7, 150)


def test_cli_second_camera_on_stdout_is_reported_not_mixed(capture):
    a = camera_records(PAIR_A, standard_frames(1))
    b = camera_records(PAIR_B, standard_frames(1), t0=0.25)
    cap = capture(sorted(a + b, key=lambda rec: rec[0]))
    r = run_tool(str(cap))
    assert r.returncode == 0
    assert r.stdout == expected_from(standard_frames(1))     # only the first camera
    assert b'ignoring it' in r.stderr


def test_cli_list_shows_each_camera(capture):
    a = camera_records(PAIR_A, standard_frames(1))
    b = camera_records(PAIR_B, standard_frames(1), t0=0.25)
    cap = capture(sorted(a + b, key=lambda rec: rec[0]))
    r = run_tool(str(cap), '--list')
    assert r.returncode == 0, r.stderr
    text = r.stdout.decode()
    assert '11223344' in text and 'aabbccdd' in text
    assert 'pair id' in text and 'written' in text


def test_cli_camera_filter_writes_only_that_camera(capture, tmp_path):
    a = camera_records(PAIR_A, standard_frames(1))
    b = camera_records(PAIR_B, standard_frames(1), t0=0.25)
    cap = capture(sorted(a + b, key=lambda rec: rec[0]))
    out = tmp_path / 'one.h265'
    r = run_tool(str(cap), '--camera', 'aabb', '-o', str(out))
    assert r.returncode == 0, r.stderr
    assert out.read_bytes() == expected_from(standard_frames(1))


def test_cli_camera_prefix_with_colons(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '--camera', '11:22:33:44')
    assert r.returncode == 0, r.stderr
    assert r.stdout == expected_from(standard_frames(1))


def test_cli_unknown_camera_exits_1(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '--camera', '0000')
    assert r.returncode == 1
    assert b'no video from camera 0000' in r.stderr


def test_cli_capture_without_video_exits_1(capture):
    cap = capture([(0.0, radiotap(filler_frame()))])
    r = run_tool(str(cap))
    assert r.returncode == 1
    assert b'no video' in r.stderr


def test_cli_list_without_video_exits_1(capture):
    cap = capture([(0.0, radiotap(filler_frame()))])
    r = run_tool(str(cap), '--list')
    assert r.returncode == 1


def test_cli_missing_file_exits_2(tmp_path):
    r = run_tool(str(tmp_path / 'nope.pcap'))
    assert r.returncode == 2
    assert b'cannot open' in r.stderr


def test_cli_negative_hold_exits_2(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '--hold', '-1')
    assert r.returncode == 2
    assert b'--hold' in r.stderr


def test_cli_bad_camera_id_exits_2(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '--camera', 'not-hex')
    assert r.returncode == 2
    assert b'--camera' in r.stderr


def test_cli_list_with_output_exits_2(capture, tmp_path):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '--list', '-o', str(tmp_path / 'x.h265'))
    assert r.returncode == 2


def test_cli_help_exits_0():
    r = run_tool('--help')
    assert r.returncode == 0
    assert b'--camera' in r.stdout and b'--list' in r.stdout


def test_cli_output_directory_gets_one_file_per_camera(capture, tmp_path):
    a = camera_records(PAIR_A, standard_frames(1))
    b = camera_records(PAIR_B, standard_frames(1), t0=0.25)
    cap = capture(sorted(a + b, key=lambda rec: rec[0]))
    outdir = tmp_path / 'cams'
    outdir.mkdir()
    r = run_tool(str(cap), '-o', str(outdir))
    assert r.returncode == 0, r.stderr
    assert sorted(p.name for p in outdir.iterdir()) == ['11223344.h265', 'aabbccdd.h265']


def test_cli_reports_a_truncated_capture(capture):
    cap = capture(camera_records(PAIR_A, standard_frames()))
    cap.write_bytes(cap.read_bytes()[:-4])
    r = run_tool(str(cap))
    assert r.returncode == 0
    assert b'partial record' in r.stderr


def test_cli_pcapng_message(capture):
    cap = capture([])
    cap.write_bytes(b'\x0a\x0d\x0d\x0a' + b'\x00' * 40)
    r = run_tool(str(cap))
    assert r.returncode == 2
    assert b'pcapng' in r.stderr


def test_cli_non_radiotap_linktype(capture):
    cap = capture([], linktype=1)
    r = run_tool(str(cap))
    assert r.returncode == 2
    assert b'radiotap' in r.stderr


def test_cli_quiet_suppresses_statistics(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool(str(cap), '-q')
    assert r.returncode == 0
    assert r.stderr == b''


def test_cli_reads_a_live_pipe(capture):
    cap = capture(camera_records(PAIR_A, standard_frames(1)))
    r = run_tool('-', data=cap.read_bytes())
    assert r.returncode == 0, r.stderr
    assert r.stdout == expected_from(standard_frames(1))


# --------------------------------------------------------------------------- the Pi receiver
def test_rx_module_uses_the_same_pair_id():
    sys.path.insert(0, str(ROOT / 'pi'))
    import pwifi_rx  # noqa: F401  (imports pwifi_extract from pi/)
    cam = pwifi_rx.Camera('cam1', 'aabbccdd', 'rtsp://127.0.0.1:8554/cam1', 0.1, lambda m: None)
    st = cam.status(now=100.0)
    assert st['name'] == 'cam1' and st['key'] == 'aabbccdd'
    assert st['frames'] == 0 and st['streaming'] is False
