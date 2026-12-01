#!/usr/bin/env python3
"""Extract the H.265 video stream from a VEKOOTO VK7Pro (Mars "pWiFi") camera.

Input is an 802.11 monitor-mode capture with radiotap headers (pcap), either a
file or a live pipe from tcpdump. Output is a raw H.265 Annex-B elementary
stream that ffmpeg/ffplay/VLC can play.

    # from a file
    python3 pwifi_extract.py capture.pcap > video.h265

    # live, from a monitor interface tuned to channel 14 (2484 MHz)
    tcpdump -i wlan1 -U -w - | python3 pwifi_extract.py - | ffplay -flags2 +showall -

    # more than one camera on the air: who is there, then pick one
    python3 pwifi_extract.py capture.pcap --list
    python3 pwifi_extract.py capture.pcap --camera 1a2b3c4d -o cam1.h265

Each camera has its own 512-byte unit counter, so every camera is reassembled
on its own (the pair ID in addr2 tells them apart). With a file output and
several cameras, the first one gets the name you asked for and the others get
a "-<pair id>" suffix.

See docs/protocol.md for the packet format this parser implements.
"""
import argparse
import os
import struct
import sys
import time
import zlib

UNITS = 2048                       # the 512-byte unit counter wraps at 2048
MAGIC = b'\xcc\x99\x66'            # start of a video frame: cc 99 66 33 (P) / cc 99 66 44 (IDR)
HOLD = 0.4                         # seconds to wait for a retransmission before giving up on a unit
MAX_RECORD = 1 << 20               # no radiotap record is anywhere near 1 MiB; more is corruption

# pcap magic -> (byte order, nanosecond timestamps)
PCAP_MAGICS = {
    b'\xd4\xc3\xb2\xa1': ('<', False),
    b'\x4d\x3c\xb2\xa1': ('<', True),
    b'\xa1\xb2\xc3\xd4': ('>', False),
    b'\xa1\xb2\x3c\x4d': ('>', True),
}
PCAPNG_MAGIC = b'\x0a\x0d\x0d\x0a'


def fail(message):
    """Report a problem with the input and exit 2 (argparse's usage status)."""
    print('pwifi: error: %s' % message, file=sys.stderr)
    raise SystemExit(2)


# --------------------------------------------------------------------------- pcap input
def read_exact(f, n):
    b = b''
    while len(b) < n:
        c = f.read(n - len(b))
        if not c:
            return None
        b += c
    return b


def pcap_records(f, counters=None):
    """Yield (timestamp, 802.11 frame without FCS) for frames whose FCS is good."""
    if counters is None:
        counters = {}
    gh = read_exact(f, 24)
    if gh is None:
        fail('input is empty; expected a pcap capture from tcpdump -w')
    if gh[:4] == PCAPNG_MAGIC:
        fail('this is a pcapng file; pcapng is not supported - capture with tcpdump -w')
    order = PCAP_MAGICS.get(gh[:4])
    if order is None:
        fail('not a pcap file (magic %s); expected a tcpdump -w capture' % gh[:4].hex())
    endian, nano = order
    linktype = struct.unpack(endian + 'I', gh[20:24])[0]
    if linktype != 127:
        fail('capture is not radiotap (linktype %d); capture on a monitor-mode interface' % linktype)
    div = 1e9 if nano else 1e6
    while True:
        rh = read_exact(f, 16)
        if rh is None:
            return
        ts, tu, incl, _orig = struct.unpack(endian + 'IIII', rh)
        if incl > MAX_RECORD:
            fail('corrupt pcap record (length %d); the capture is damaged' % incl)
        pkt = read_exact(f, incl)
        if pkt is None:
            counters['short_records'] = counters.get('short_records', 0) + 1
            return
        counters['records'] = counters.get('records', 0) + 1
        frame = radiotap_strip(pkt)
        if frame is not None:
            yield ts + tu / div, frame


def radiotap_strip(pkt):
    """Return the 802.11 frame inside a radiotap record, or None if it is unusable."""
    if len(pkt) < 8:
        return None
    rtlen = struct.unpack('<H', pkt[2:4])[0]
    if rtlen < 8 or rtlen > len(pkt):
        return None
    present = struct.unpack('<I', pkt[4:8])[0]
    p, q = 8, present
    while q & 0x80000000:                       # extended presence bitmaps
        if p + 4 > rtlen:
            return None
        q = struct.unpack('<I', pkt[p:p + 4])[0]
        p += 4
    if present & 1:                             # TSFT, 8-byte aligned
        p = ((p + 7) & ~7) + 8
    if present & 2:                             # flags
        if p >= rtlen:
            return None
        flags = pkt[p]
    else:
        flags = 0
    f = pkt[rtlen:]
    if flags & 0x40:                            # driver says bad FCS
        return None
    if flags & 0x10:                            # FCS included: check it ourselves
        if len(f) < 28 or zlib.crc32(f[:-4]) != struct.unpack('<I', f[-4:])[0]:
            return None
        f = f[:-4]
    return f


# --------------------------------------------------------------------------- pWiFi video layer
def camera_key(frame):
    """Pair ID (hex) of the camera that sent this 802.11 frame: addr2 bytes 2..5."""
    return frame[12:16].hex()


def nal_type(data):
    """H.265 NAL unit type from an Annex-B frame, or -1 if it is not Annex-B."""
    if data[:4] == b'\x00\x00\x00\x01':
        hdr = 4
    elif data[:3] == b'\x00\x00\x01':
        hdr = 3
    else:
        return -1
    return (data[hdr] >> 1) & 0x3f if len(data) > hdr else -1


def video_blocks(frame, counters=None):
    """Yield (unit, span, payload) for every rdhM block in a camera video frame."""
    if counters is None:
        counters = {}
    if len(frame) < 24 + 512 or frame[0] != 0x08 or frame[16:22] != b'BK7231':
        return
    b = frame[24:]
    if b[8:10] != b'\xc0\xc0':                  # filler / status aggregates use c0 00
        return
    unit = struct.unpack('<H', b[0:2])[0]
    off = 16
    while off + 16 <= len(b) and b[off:off + 4] == b'rdhM':
        n = struct.unpack('<H', b[off + 4:off + 6])[0]
        span = -(-(16 + n) // 512)              # a block occupies whole 512-byte units
        avail = len(b) - off - 16
        if n > avail:                           # capture cut the block short
            counters['truncated_blocks'] = counters.get('truncated_blocks', 0) + 1
            n = avail
        yield unit, span, b[off + 16:off + 16 + n]
        off += 512 * span
        unit = (unit + span) % UNITS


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
            self.pending[unit][2] = payload          # retransmission: newest copy wins
            self.n['retrans'] += 1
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
            else:
                oldest = min(v[0] for v in self.pending.values())
                if not final and now - oldest < self.hold:
                    return
                nxt = min(self.pending, key=lambda u: (u - self.cursor) % UNITS)
                self.n['skipped_units'] += (nxt - self.cursor) % UNITS
                self.cursor = nxt
                if self.frame and len(self.frame['data']) < self.frame['size']:
                    self.frame['broken'] = True      # the gap fell inside this frame

    def consume(self, pl):
        if pl[:3] == MAGIC and len(pl) >= 16:
            self.finish()
            size = pl[5] | pl[6] << 8 | pl[7] << 16
            self.frame = dict(kind=pl[3], size=size, data=bytearray(pl[16:]), broken=False)
        elif self.frame is not None:
            self.frame['data'] += pl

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
        kind = nal_type(f['data'])
        if 32 <= kind <= 34:                         # VPS / SPS / PPS travel as their own tiny frames
            self.ps[kind] = bytes(f['data'])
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


class Stream:
    """One camera: its reassembler, its output and its packet count."""

    def __init__(self, key, out, path, hold):
        self.key = key
        self.out = out
        self.path = path
        self.owns_out = out is not sys.stdout.buffer
        self.reasm = Reassembler(out, stats=True, hold=hold)
        self.packets = 0

    def close(self):
        self.reasm.close()
        if self.owns_out:
            try:
                self.out.close()
            except OSError:
                pass


class Extractor:
    """Feeds pcap records to one reassembler per camera and opens outputs lazily."""

    def __init__(self, output='-', camera=None, listing=False, quiet=False, hold=HOLD):
        self.output = output
        self.camera = camera
        self.listing = listing
        self.quiet = quiet
        self.hold = hold
        self.streams = {}          # pair id -> Stream
        self.ignored = set()       # cameras we warned about and do not write
        self.counters = {}
        self.warned = set()

    # -- output plumbing -----------------------------------------------------
    def _path_for(self, key):
        if self.listing or self.output == '-':
            return None
        if os.path.isdir(self.output):
            return os.path.join(self.output, key + '.h265')
        if not self.streams:
            return self.output
        stem, ext = os.path.splitext(self.output)
        return '%s-%s%s' % (stem, key, ext or '.h265')

    def _open(self, key):
        if self.listing:
            return Stream(key, open(os.devnull, 'wb'), None, self.hold)
        if self.output == '-':
            if self.streams:
                if key not in self.ignored:
                    self.ignored.add(key)
                    self.warn('camera %s: stdout already carries another camera, ignoring it '
                              '(use --camera or -o FILE)' % key)
                return None
            return Stream(key, sys.stdout.buffer, '-', self.hold)
        path = self._path_for(key)
        if path is None:                            # only stdin/stdout reach here, handled above
            fail('internal error: no output path for camera %s' % key)
        try:
            out = open(path, 'wb')
        except OSError as e:
            fail('cannot write %s: %s' % (path, e))
        if not self.quiet:
            print('pwifi: camera %s: writing %s' % (key, path), file=sys.stderr)
        return Stream(key, out, path, self.hold)

    def warn(self, message):
        if message not in self.warned:
            self.warned.add(message)
            if not self.quiet:
                print('pwifi: %s' % message, file=sys.stderr)

    # -- data path -----------------------------------------------------------
    def feed(self, t, frame):
        blocks = list(video_blocks(frame, self.counters))
        if not blocks:
            return
        key = camera_key(frame)
        if self.camera is not None and not key.startswith(self.camera):
            return
        st = self.streams.get(key)
        if st is None:
            st = self._open(key)
            if st is None:
                return
            self.streams[key] = st
        st.packets += 1
        for unit, span, pl in blocks:
            st.reasm.add(t, unit, span, pl)

    def close(self):
        for st in self.streams.values():
            st.close()

    # -- reporting -----------------------------------------------------------
    @staticmethod
    def _row(key, packets, n):
        return ('%-10s %7d %7d %8d %6d %6d %7d %7d' %
                (key, packets, n['frames'], n['written'], n['idr'], n['broken'],
                 n['retrans'], n['skipped_units']))

    @staticmethod
    def _head():
        return ('%-10s %7s %7s %8s %6s %6s %7s %7s' %
                ('pair id', 'packets', 'frames', 'written', 'idr', 'broken', 'retrans', 'lost'))

    @staticmethod
    def _totals(streams):
        n = dict(frames=0, written=0, broken=0, idr=0, skipped_units=0, retrans=0)
        for st in streams:
            for k in n:
                n[k] += st.reasm.n[k]
        return n

    def progress_lines(self):
        lines = []
        for key in sorted(self.streams):
            n = self.streams[key].reasm.n
            lines.append('pwifi: %s: %d frames, %d written, %d incomplete, %d IDR, %d retransmissions'
                         % (key, n['frames'], n['written'], n['broken'], n['idr'], n['retrans']))
        return lines

    def report(self):
        """Write the end-of-run table to stderr (or nothing when quiet)."""
        if self.quiet or not self.streams:
            return
        if len(self.streams) == 1:
            key, st = next(iter(self.streams.items()))
            n = st.reasm.n
            print('pwifi: done: %(frames)d frames, %(written)d written, %(broken)d incomplete, '
                  '%(idr)d IDR, %(retrans)d retransmissions, %(skipped_units)d units lost' % n,
                  file=sys.stderr)
            print('pwifi: camera %s: %d packets, %s' %
                  (key, st.packets, os.path.basename(st.path) if st.path else 'no output'),
                  file=sys.stderr)
        else:
            print(self._head(), file=sys.stderr)
            for key in sorted(self.streams):
                st = self.streams[key]
                print(self._row(key, st.packets, st.reasm.n), file=sys.stderr)
            n = self._totals(self.streams.values())
            print('pwifi: done: %d cameras, %d frames, %d written, %d incomplete, %d IDR, '
                  '%d retransmissions, %d units lost' %
                  (len(self.streams), n['frames'], n['written'], n['broken'], n['idr'],
                   n['retrans'], n['skipped_units']), file=sys.stderr)
        if self.counters.get('truncated_blocks'):
            print('pwifi: %d block(s) were cut short by the capture' % self.counters['truncated_blocks'],
                  file=sys.stderr)
        if self.counters.get('short_records'):
            print('pwifi: the capture ends in a partial record (tcpdump stopped mid-write)',
                  file=sys.stderr)


def silence_stdout():
    """Point stdout at /dev/null after a broken pipe; never close a stream we do not own."""
    try:
        devnull = os.open(os.devnull, os.O_WRONLY)
        os.dup2(devnull, sys.stdout.fileno())
        os.close(devnull)
    except (OSError, ValueError):
        pass


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('pcap', help="pcap file, or '-' for stdin (tcpdump -U -w -)")
    ap.add_argument('-o', '--output', default='-',
                    help="output .h265 file, directory, or '-' for stdout (default: stdout); "
                         "with several cameras the extra ones get a '-<pair id>' suffix")
    ap.add_argument('-c', '--camera', metavar='PAIRID',
                    help="only this camera, by pair ID in hex (from --list); a prefix is enough")
    ap.add_argument('-l', '--list', action='store_true',
                    help='list the cameras in the capture, then exit without writing video')
    ap.add_argument('-q', '--quiet', action='store_true', help='no statistics on stderr')
    ap.add_argument('--hold', type=float, default=HOLD,
                    help='seconds to wait for a retransmission of a unit (default: %(default)s)')
    a = ap.parse_args(argv)

    if a.hold < 0:
        ap.error('--hold must not be negative')
    camera = None
    if a.camera:
        camera = a.camera.strip().lower().replace(':', '').replace('-', '')
        if not 2 <= len(camera) <= 8 or any(c not in '0123456789abcdef' for c in camera):
            ap.error('--camera takes a pair ID in hex, 2 to 8 digits (see --list)')
    if a.list and a.output != '-':
        ap.error('--list does not write video; drop -o')

    if a.pcap == '-':
        src = sys.stdin.buffer
    else:
        try:
            src = open(a.pcap, 'rb')
        except OSError as e:
            fail('cannot open %s: %s' % (a.pcap, e))

    ex = Extractor(a.output, camera, a.list, a.quiet, a.hold)
    last = time.monotonic()
    broken_pipe = False
    status = 0
    try:
        for t, frame in pcap_records(src, ex.counters):
            ex.feed(t, frame)
            if not a.quiet and not a.list and time.monotonic() - last > 5:
                last = time.monotonic()
                for line in ex.progress_lines():
                    print(line, file=sys.stderr)
    except BrokenPipeError:
        broken_pipe = True
    except KeyboardInterrupt:
        status = 130                                 # interrupted, but still say what was written
    finally:
        try:
            ex.close()
        except BrokenPipeError:
            broken_pipe = True
        if src is not sys.stdin.buffer:
            src.close()

    if broken_pipe:
        silence_stdout()

    if not ex.streams:
        what = 'camera %s' % camera if camera else 'a pWiFi camera'
        print('pwifi: error: no video from %s in the capture '
              '(is the camera on, and the capture on channel 14?)' % what, file=sys.stderr)
        return 1

    if a.list:
        print(ex._head())
        for key in sorted(ex.streams):
            st = ex.streams[key]
            print(ex._row(key, st.packets, st.reasm.n))
        if ex.counters.get('short_records'):
            print('pwifi: the capture ends in a partial record', file=sys.stderr)
        return status

    ex.report()
    return status


if __name__ == '__main__':
    sys.exit(main())
