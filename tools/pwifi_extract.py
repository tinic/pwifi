#!/usr/bin/env python3
"""Extract the H.265 video stream from a VEKOOTO VK7Pro (Mars "pWiFi") camera.

Input is an 802.11 monitor-mode capture with radiotap headers (pcap), either a
file or a live pipe from tcpdump. Output is a raw H.265 Annex-B elementary
stream that ffmpeg/ffplay/VLC can play.

    # from a file
    python3 pwifi_extract.py capture.pcap > video.h265

    # live, from a monitor interface tuned to channel 14 (2484 MHz)
    tcpdump -i wlan1 -U -w - | python3 pwifi_extract.py - | ffplay -flags2 +showall -

See docs/protocol.md for the packet format this parser implements.
"""
import argparse
import struct
import sys
import time
import zlib

UNITS = 2048                       # the 512-byte unit counter wraps at 2048
MAGIC = b'\xcc\x99\x66'            # start of a video frame: cc 99 66 33 (P) / cc 99 66 44 (IDR)
HOLD = 0.4                         # seconds to wait for a retransmission before giving up on a unit


# --------------------------------------------------------------------------- pcap input
def read_exact(f, n):
    b = b''
    while len(b) < n:
        c = f.read(n - len(b))
        if not c:
            return None
        b += c
    return b


def pcap_records(f):
    """Yield (timestamp, 802.11 frame without FCS) for frames whose FCS is good."""
    gh = read_exact(f, 24)
    if gh is None:
        return
    magic = struct.unpack('<I', gh[:4])[0]
    if magic not in (0xa1b2c3d4, 0xa1b23c4d):
        sys.exit('not a little-endian pcap file (pcapng is not supported; use tcpdump -w)')
    nano = magic == 0xa1b23c4d
    if struct.unpack('<I', gh[20:24])[0] != 127:
        sys.exit('capture is not radiotap (linktype 127); capture on a monitor-mode interface')
    while True:
        rh = read_exact(f, 16)
        if rh is None:
            return
        ts, tu, incl, _ = struct.unpack('<IIII', rh)
        pkt = read_exact(f, incl)
        if pkt is None:
            return
        frame = radiotap_strip(pkt)
        if frame is not None:
            yield ts + tu / (1e9 if nano else 1e6), frame


def radiotap_info(pkt):
    """Parse radiotap header and return (802.11 frame without FCS, dBm RSSI or None, rate_500k or None)."""
    if len(pkt) < 8:
        return None, None, None
    rtlen = struct.unpack('<H', pkt[2:4])[0]
    if rtlen > len(pkt):
        return None, None, None
    present = struct.unpack('<I', pkt[4:8])[0]
    p, q = 8, present
    while q & 0x80000000:                       # extended presence bitmaps
        if p + 4 > rtlen:
            return None, None, None
        q = struct.unpack('<I', pkt[p:p + 4])[0]
        p += 4
    flags = 0
    rate = None
    dbm = None
    if present & (1 << 0):                      # TSFT, 8-byte aligned
        p = ((p + 7) & ~7) + 8
    if present & (1 << 1):                      # Flags
        flags = pkt[p] if p < rtlen else 0
        p += 1
    if present & (1 << 2):                      # Rate (units of 500 kbps)
        rate = pkt[p] if p < rtlen else None
        p += 1
    if present & (1 << 3):                      # Channel (2-byte aligned, 4 bytes)
        p = ((p + 1) & ~1) + 4
    if present & (1 << 4):                      # FHSS (2-byte aligned, 2 bytes)
        p = ((p + 1) & ~1) + 2
    if present & (1 << 5):                      # Antenna signal (signed dBm)
        if p < rtlen:
            dbm = struct.unpack('<b', pkt[p:p + 1])[0]
        p += 1
    f = pkt[rtlen:]
    if flags & 0x40:                            # driver says bad FCS
        return None, dbm, rate
    if flags & 0x10:                            # FCS included: check it ourselves
        if len(f) < 28 or zlib.crc32(f[:-4]) != struct.unpack('<I', f[-4:])[0]:
            return None, dbm, rate
        f = f[:-4]
    return f, dbm, rate


def radiotap_strip(pkt):
    return radiotap_info(pkt)[0]


# --------------------------------------------------------------------------- pWiFi video layer
def video_blocks(frame):
    """Yield (unit, span, payload) for every block in a camera video frame.

    Normal 'Mhdr' (rdhM) blocks carry payload bytes. Ring-buffer end markers
    'Mend' (dneM) jump directly to unit 0 (payload=None), and 'Mjmp' (pmjM)
    alignment padding skips 1 unit (payload=None).
    """
    if len(frame) < 24 + 512 or frame[0] != 0x08 or frame[16:22] != b'BK7231':
        return
    b = frame[24:]
    if b[8:10] != b'\xc0\xc0':                  # filler / status aggregates use c0 00
        return
    unit = struct.unpack('<H', b[0:2])[0]
    off = 16
    if b[off:off + 4] not in (b'rdhM', b'dneM', b'pmjM'):
        # A packet can begin in the middle of a block that started in an earlier
        # packet: there is no block header here, and these bytes are simply the
        # rest of that block. Dropping such packets loses their units and makes
        # a receiver's view diverge from what it acknowledges.
        span = (len(b) - off) // 512
        if span:
            yield unit, span, b[off:off + span * 512]
        return
    while off + 16 <= len(b):
        tag = b[off:off + 4]
        if tag == b'rdhM':
            n = struct.unpack('<H', b[off + 4:off + 6])[0]
            span = -(-(16 + n) // 512)          # a block occupies whole 512-byte units
            if span < 1 or off + 16 + n > len(b):
                break
            yield unit, span, b[off + 16:off + 16 + n]
            off += 512 * span
            unit = (unit + span) % UNITS
        elif tag == b'dneM':                    # 'Mend': end of 2048-unit ring buffer -> wrap to 0
            yield unit, UNITS - unit, None
            break                               # any remaining units in this packet are stale RAM
        elif tag == b'pmjM':                    # 'Mjmp': 512-byte alignment skip
            yield unit, 1, None
            off += 512
            unit = (unit + 1) % UNITS
        else:
            break


class Reassembler:
    """Orders blocks by unit number, lets retransmissions replace earlier copies,
    and writes complete frames (starting at the first VPS) to `out`."""

    def __init__(self, out, stats, hold=HOLD):
        self.out = out
        self.hold = hold
        self.stats = stats
        self.pending = {}          # unit -> [t, span, payload]
        self.cursor = None
        self.frame = None
        self.started = False
        self.ps = {}               # latest VPS/SPS/PPS, written in front of every IDR
        self.n = dict(frames=0, written=0, broken=0, idr=0, skipped_units=0, retrans=0)

    def add(self, t, unit, span, payload):
        if self.cursor is None:
            self.cursor = unit
        if (unit - self.cursor) % UNITS > UNITS // 2:
            return                                  # late copy of a unit already consumed
        if unit in self.pending:
            prev = self.pending[unit]
            if prev[2] != payload or t - prev[0] > 0.004:
                self.n['retrans'] += 1              # real retransmission (not an immediate dual-dongle duplicate)
            prev[1] = span
            prev[2] = payload                       # newest copy wins
        else:
            self.pending[unit] = [t, span, payload]
        self.flush(t)

    def flush(self, now, final=False):
        while self.pending:
            if self.cursor in self.pending:
                t, span, pl = self.pending[self.cursor]
                if not final and now - t < self.hold:
                    return                           # still inside the retransmission window
                del self.pending[self.cursor]
                self.consume(pl)
                self.cursor = (self.cursor + span) % UNITS
                # purge any queued units jumped over by a multi-unit span (e.g. Mend wrap)
                stale = [u for u in self.pending if (u - self.cursor) % UNITS > UNITS // 2]
                for u in stale:
                    del self.pending[u]
            else:
                oldest = min(v[0] for v in self.pending.values())
                if not final and now - oldest < self.hold:
                    return
                nxt = min(self.pending, key=lambda u: (u - self.cursor) % UNITS)
                self.n['skipped_units'] += (nxt - self.cursor) % UNITS
                self.cursor = nxt
                if self.frame is not None:
                    self.frame['broken'] = True      # the gap fell inside this frame

    def consume(self, pl):
        if pl is None:                               # ring-buffer wrap ('Mend') or alignment ('Mjmp')
            return
        if pl[:3] == MAGIC and len(pl) >= 16:
            self.finish()
            size = pl[5] | pl[6] << 8 | pl[7] << 16
            self.frame = dict(kind=pl[3], size=size, data=bytearray(pl[16:]), broken=False)
            if len(self.frame['data']) >= self.frame['size']:
                self.finish()
        elif self.frame is not None:
            self.frame['data'] += pl
            if len(self.frame['data']) >= self.frame['size']:
                self.finish()

    def finish(self):
        f = self.frame
        self.frame = None
        if f is None:
            return
        self.n['frames'] += 1
        ok = not f['broken'] and len(f['data']) == f['size']
        if not ok:
            self.n['broken'] += 1
            return
        nal_type = (f['data'][4] >> 1) & 0x3f if len(f['data']) > 4 else -1
        if 32 <= nal_type <= 34:                     # VPS / SPS / PPS travel as their own tiny frames
            self.ps[nal_type] = bytes(f['data'])
            return
        if f['kind'] == 0x44:
            self.n['idr'] += 1
            if len(self.ps) < 3:
                return
            if not self.started:
                self.started = True                  # begin output at the first complete IDR
            for k in sorted(self.ps):
                self.out.write(self.ps[k])
        if not self.started:
            return
        self.out.write(f['data'])
        self.out.flush()
        self.n['written'] += 1

    def close(self):
        self.flush(0, final=True)
        self.finish()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('pcap', help="pcap file, or '-' for stdin (tcpdump -U -w -)")
    ap.add_argument('-o', '--output', default='-', help="output .h265 file (default: stdout)")
    ap.add_argument('-q', '--quiet', action='store_true', help='no statistics on stderr')
    a = ap.parse_args()
    src = sys.stdin.buffer if a.pcap == '-' else open(a.pcap, 'rb')
    out = sys.stdout.buffer if a.output == '-' else open(a.output, 'wb')
    r = Reassembler(out, not a.quiet)
    last = time.time()
    try:
        for t, frame in pcap_records(src):
            for unit, span, pl in video_blocks(frame):
                r.add(t, unit, span, pl)
            if not a.quiet and time.time() - last > 5:
                last = time.time()
                print('pwifi: %(frames)d frames, %(written)d written, %(broken)d incomplete, '
                      '%(idr)d IDR, %(retrans)d retransmissions' % r.n, file=sys.stderr)
    except (BrokenPipeError, KeyboardInterrupt):
        pass
    finally:
        try:
            r.close()
        except BrokenPipeError:
            pass
        if not a.quiet:
            print('pwifi: done: %(frames)d frames, %(written)d written, %(broken)d incomplete, '
                  '%(idr)d IDR, %(retrans)d retransmissions, %(skipped_units)d units lost' % r.n, file=sys.stderr)


if __name__ == '__main__':
    main()
