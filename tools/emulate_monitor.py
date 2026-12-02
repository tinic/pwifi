#!/usr/bin/env python3
"""emulate_monitor: pretend to be the VEKOOTO VK7Pro monitor.

The camera is a slave: it never transmits on its own, it only answers polls that
the monitor (addr3 MR6612) sends into per-camera reply windows. This tool sends
those polls, and the CTS that grants each window, so a camera links and starts
streaming with its original monitor switched off.

    # replay what a real monitor did at power-on (safest first test)
    sudo python3 emulate_monitor.py --iface wlan1 --pcap ~/startcap/ch14.pcap replay --from 19.0 --to 25.0

    # just watch what the camera answers (no transmitting)
    sudo python3 emulate_monitor.py --iface wlan1 listen --seconds 10

Frames are injected as radiotap + 802.11 through a mac80211 monitor interface
that is already up on 2484 MHz. Needs root.
"""
import argparse
import os
import socket
import struct
import sys
import time

ETH_P_ALL = 0x0003
RADIOTAP_FLAGS = 1 << 1
RADIOTAP_RATE = 1 << 2
RADIOTAP_TX_FLAGS = 1 << 15
TX_FLAG_NOACK = 0x0008

# Microseconds until the camera's reply window, as the monitor counts them down
# across a search burst: two interleaved series, most of a millisecond apart.
SEARCH_COUNTDOWNS = (4984, 5072, 4625, 4360, 3913, 3648, 3201, 2936,
                     2489, 2224, 1777, 1512, 1065, 800)
# Ask the camera for periodic I-frames (body +26 bit 0x20, which the firmware
# reads as block +0x22 bit 0x20). Without it the camera emits one key frame on
# link-up and then stops.
REQUEST_IDR = False

# Filling the selective-ack bitmap lets the camera resend only missing holes
# instead of the whole window. Leave on unless testing --no-sack.
SACK_ON = True

# The two rates a poll alternates between, in radiotap 500 kb/s units.
RATE_CCK = 11      # 5.5 Mb/s
RATE_OFDM = 12     # 6 Mb/s


def radiotap(rate=None, flags=0):
    """Minimal transmit radiotap header with F_TX_NOACK.

    F_TX_NOACK is essential for unicast injected frames (such as CTS): without
    it, mac80211/mt7601u waits for an 802.11 ACK that never arrives and retries
    each CTS 8 times over ~8 ms, jamming the camera's reply window and filling
    the TX queue with stale polls.
    """
    present = RADIOTAP_TX_FLAGS
    body = bytearray()
    if flags:
        present |= RADIOTAP_FLAGS
        body += struct.pack('<B', flags)
    if rate:
        present |= RADIOTAP_RATE
        body += struct.pack('<B', rate)
    if len(body) & 1:                       # TX_FLAGS (u16) is 2-byte aligned
        body.append(0)
    body += struct.pack('<H', TX_FLAG_NOACK)
    return struct.pack('<BBHI', 0, 0, 8 + len(body), present) + bytes(body)


def radiotap_parse(pkt):
    """(frame, rate_500k, flags) from a received radiotap packet. Strips FCS if present."""
    if len(pkt) < 8:
        return None, None, 0
    rtlen = struct.unpack('<H', pkt[2:4])[0]
    if rtlen > len(pkt):
        return None, None, 0
    present = struct.unpack('<I', pkt[4:8])[0]
    p, q = 8, present
    while q & 0x80000000:
        if p + 4 > rtlen:
            return None, None, 0
        q = struct.unpack('<I', pkt[p:p + 4])[0]
        p += 4
    if present & 1:
        p = ((p + 7) & ~7) + 8
    flags = rate = None
    if present & 2:
        flags = pkt[p] if p < rtlen else 0
        p += 1
    if present & 4:
        rate = pkt[p] if p < rtlen else None
        p += 1
    fr = pkt[rtlen:]
    if (flags or 0) & 0x10 and len(fr) >= 28:
        fr = fr[:-4]
    return fr, rate, flags or 0


def addr(b):
    return ':'.join('%02x' % x for x in b)


def open_tx(iface):
    s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(ETH_P_ALL))
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 8192)
    s.bind((iface, 0))
    s.setblocking(False)
    return s


def open_rx(iface):
    s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(ETH_P_ALL))
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    s.bind((iface, 0))
    s.setblocking(False)
    return s


def open_rx_all(primary, extra):
    """
    Sockets to hear the camera on: the transmitting interface and any others.

    Both dongles on a Pi hear the same frames but miss different ones, and the
    firmware's in-order cursor stops at the first unit it lacks, so merging them
    into one bitmap is what keeps a hole from pinning the stream.
    """
    # If the caller names interfaces to listen on, use exactly those, so the
    # emulator's view matches a receiver listening on the same set. Otherwise
    # fall back to the transmitting interface (one radio doing both jobs).
    names = list(extra or []) or [primary]
    socks = []
    for name in names:
        if name and name not in [s[0] for s in socks]:
            try:
                socks.append((name, open_rx(name)))
            except OSError:
                pass
    return [s[1] for s in socks]


def pcap_frames(path):
    """Yield (t, frame, rate) from a radiotap pcap. FCS is stripped."""
    f = open(path, 'rb')
    gh = f.read(24)
    if len(gh) < 24 or struct.unpack('<I', gh[:4])[0] not in (0xa1b2c3d4, 0xa1b23c4d):
        sys.exit('not a little-endian radiotap pcap')
    nano = struct.unpack('<I', gh[:4])[0] == 0xa1b23c4d
    while True:
        rh = f.read(16)
        if len(rh) < 16:
            return
        ts, tu, incl, _ = struct.unpack('<IIII', rh)
        pkt = f.read(incl)
        if len(pkt) < incl:
            return
        fr, rate, flags = radiotap_parse(pkt)
        if fr is None or flags & 0x40:
            continue
        yield ts + tu / (1e9 if nano else 1e6), fr, rate


def send(sock, iface, frame, rate=None):
    try:
        sock.send(radiotap(rate, 0) + frame)
        return True
    except (BlockingIOError, OSError):
        return False


def wait_until(t):
    while True:
        d = t - time.monotonic()
        if d <= 0:
            return
        if d > 0.002:
            time.sleep(d - 0.001)
        else:
            time.sleep(0)


# --------------------------------------------------------------------- listen
def cmd_listen(a):
    rx = open_rx(a.iface)
    t_end = time.monotonic() + a.seconds
    t0 = time.monotonic()
    seen = {}
    total = 0
    print('listening on %s for %.0f s' % (a.iface, a.seconds), flush=True)
    while time.monotonic() < t_end:
        try:
            pkt = rx.recv(4096)
        except BlockingIOError:
            time.sleep(0.01)
            continue
        f, rate, _ = radiotap_parse(pkt)
        total += 1
        if f is None or len(f) < 24:
            continue
        who = 'camera' if f[16:22] == b'BK7231' else 'monitor' if f[16:22] == b'MR6612' else None
        if who is None:
            continue
        k = (who, len(f), addr(f[4:10]))
        if k not in seen:
            seen[k] = 0
            print('  %7.3f %-8s len=%-4d addr1=%s addr2=%s' % (
                time.monotonic() - t0, who, len(f), addr(f[4:10]), addr(f[10:16])), flush=True)
        seen[k] += 1
    for k, n in sorted(seen.items()):
        print('  %-8s len=%-4d addr1=%s  x%d' % (k[0], k[1], k[2], n))
    print('frames heard: %d' % total)


# --------------------------------------------------------------------- replay
def sack_bytes(rx_state, cursor):
    """The 288-bit selective-ack bitmap, aligned to the cumulative ack.

    The camera's transmit scheduler walks units from the cumulative ack up to its
    head and skips the ones whose bit is set here, so a hole the receiver cannot
    fill gets skipped instead of stalling the whole window. `cursor` is the unit
    word the monitor puts in +44 (the first hole), and bit 0 is unit
    floor(cursor/8)*8 ÃƒÂ¢Ã¢â€šÂ¬Ã¢â‚¬Â getting that base wrong makes the camera skip units the
    receiver never had, which shows up as permanent loss.
    """
    base = cursor & ~7
    out = bytearray(36)
    for k in range(288):
        u = (base + k) & rx_state.MASK
        if rx_state.bits[u >> 3] & (1 << (u & 7)):
            out[k >> 3] |= 1 << (k & 7)
    return bytes(out)


def patch_poll(base, counter, countdown, n, us, token, slot, ack=None, echo=None, rx_state=None):
    """Copy a real poll and update only the fields that change every cycle.

    ack is the cumulative 'next expected unit' pointer the monitor reports in
    body +44 and +46; echo is the byte at +41, which mirrors body +53 of the
    camera's latest status frame and is how the monitor shows it heard the camera.
    """
    f = bytearray(base)
    if countdown is not None:
        f[2:4] = struct.pack('<H', 0x013a if countdown == 712 else 0x003c)
        struct.pack_into('<H', f, 24 + 10, countdown)
    f[10] = n & 0xff
    f[24 + 4] = 0xc0 | (slot & 0x0f)
    struct.pack_into('<I', f, 24 + 0, counter)
    struct.pack_into('<I', f, 24 + 20, us)
    struct.pack_into('<I', f, 24 + 32, token)
    if echo is not None:
        f[24 + 41] = echo & 0xff
    if REQUEST_IDR:
        f[24 + 26] |= 0x20
    if ack is not None:
        ack &= 0x7ff
        cur = (ack + 1) & 0x7ff
        hi = rx_state.highest if (rx_state is not None and rx_state.highest is not None) else ack
        struct.pack_into('<H', f, 24 + 44, 0x8000 | cur)
        struct.pack_into('<H', f, 24 + 46, hi & 0x7ff)
        if rx_state is not None and SACK_ON:
            if hi != ack:
                f[24 + 48:24 + 84] = sack_bytes(rx_state, cur)
            else:
                f[24 + 48:24 + 84] = b'\x00' * 36
    return bytes(f)


class Received:
    """What the monitor's receiver keeps, as the firmware does it.

    A per-unit bitmap plus an in-order consume cursor: delivery advances only
    while the next unit's bit is set and stops dead at the first hole, so the two
    words on the wire are the top of the contiguous run (+46) and that hole with
    0x8000 set (+44). A gap nobody fills pins both for ever, which is why video
    can stall while the highest unit seen keeps climbing.
    """
    RING = 2048
    WINDOW = 1024
    MASK = RING - 1

    def __init__(self):
        self.bits = bytearray(self.RING // 8)
        self.cursor = None          # next unit to deliver, in order
        self.highest = None         # highest unit accepted

    def accept(self, unit, span):
        """Set the bits for a packet's units, within 1024 of the consume cursor.

        The window is measured from the cursor, not from the highest unit seen:
        a retransmission of the hole sits *behind* the high-water mark, and it is
        exactly the packet that lets the cursor move again.
        """
        for i in range(span):
            u = (unit + i) & self.MASK
            if self.cursor is None:
                self.highest = self.cursor = u
            if ((u - self.cursor) & self.MASK) >= self.WINDOW:
                continue                       # outside the forward window: dropped
            self.bits[u >> 3] |= 1 << (u & 7)
            if self.highest is None or ((u - self.highest) & self.MASK) and \
                    ((u - self.highest) & self.MASK) < self.WINDOW:
                self.highest = u
        self._advance()

    def _advance(self):
        """Walk the cursor forward while the next unit's bit is set."""
        while self.cursor is not None:
            b = self.bits[self.cursor >> 3]
            bit = 1 << (self.cursor & 7)
            if not b & bit:
                return
            self.bits[self.cursor >> 3] = b & ~bit   # consumed: clear it
            self.cursor = (self.cursor + 1) & self.MASK

    def ack(self):
        """Top of the contiguous run, or None before anything has arrived."""
        if self.cursor is None:
            return None
        return (self.cursor - 1) & self.MASK


def stream(tx, rx, iface, base, cts, seconds, interval, rate):
    """Keep polling one camera, the way a linked monitor does."""
    b = base[24:]
    slot = b[4] & 0x0f
    cnt = int.from_bytes(b[0:4], 'little')
    us = int.from_bytes(b[20:24], 'little')
    token = int.from_bytes(b[32:36], 'little')
    n = base[10]
    cam = base[4:10]
    ack = None
    rx_state = Received()
    echo = [b[41]]
    last_vid = [0.0]
    tx_done = [0]
    last_sent_cnt = 0
    t_end = time.monotonic() + seconds
    last = time.monotonic()
    last_seen = time.monotonic()
    sent = 0
    while time.monotonic() < t_end:
        # Wait until previous poll left the radio and channel is quiet so ACKs stay fresh
        wait_cap = time.monotonic() + 0.15
        while time.monotonic() < wait_cap:
            s2, ack = pump(rx, rx_state, echo, last_vid, tx_done, tx)
            if s2:
                last_seen = time.monotonic()
            tx_clear = (last_sent_cnt == 0) or (tx_done[0] >= last_sent_cnt)
            if tx_clear and time.monotonic() - last_vid[0] >= 0.0010:
                break
            time.sleep(0.00025)
        now = time.monotonic()
        dt = now - last
        last = now
        us = (us + int(dt * 1e6)) & 0xffffffff
        token = (token - int(dt * 1e6)) & 0xffffffff
        if now - last_seen > 4:
            print('%s %s went quiet, stopping the stream so it can be re-linked' % (
                time.strftime('%H:%M:%S'), addr(cam)), flush=True)
            break
        send(tx, iface, patch_poll(base, cnt, 712, n, us, token, slot,
                                   ack if ack is not None else 0, echo[0], rx_state), RATE_CCK)
        sent += 1
        time.sleep(0.00055)
        send(tx, iface, patch_poll(base, cnt, 800, n, us, token, slot,
                                   ack if ack is not None else 0, echo[0], rx_state), RATE_OFDM)
        sent += 1
        if cts is not None:
            time.sleep(0.0004)
            send(tx, iface, cts, None)
        last_sent_cnt = cnt
        cnt += 1
        n = (n + 0x10) & 0xff
        target = last + interval
        while time.monotonic() < target:
            s2, ack = pump(rx, rx_state, echo, last_vid, tx_done, tx)
            if s2:
                last_seen = time.monotonic()
            rem = target - time.monotonic()
            if rem > 0.0005:
                time.sleep(min(0.0004, rem - 0.0002))
            else:
                time.sleep(0)
    print('streamed %d frames in %.0f s to %s, ack ended at %s' % (
        sent, seconds, addr(cam), 'none' if ack is None else ack), flush=True)


def first_camera_frame_time(path):
    """When did the camera first answer in this recording?"""
    t0 = None
    for t, f, _ in pcap_frames(path):
        if t0 is None:
            t0 = t
        if len(f) >= 24 and f[16:22] == b'BK7231':
            return t - t0
    return None


def cmd_replay(a):
    tx = open_tx(a.iface)
    rx = open_rx_all(a.iface, a.rx) if (a.sync or a.stream) else None
    if a.pause:
        print('staying silent for %.0f s so the camera drops any stale link' % a.pause, flush=True)
        time.sleep(a.pause)
    frames = []
    t0 = None
    for t, f, rate in pcap_frames(a.pcap):
        if len(f) < 24:
            continue
        if t0 is None:
            t0 = t
        rel = t - t0
        if rel > a.to:
            break
        if rel < a.from_:
            continue
        is_mon = f[16:22] == b'MR6612'
        is_cts = f[0] == 0xc4 and len(f) >= 10
        if is_mon or is_cts:
            frames.append((rel, f, rate))
    if not frames:
        sys.exit('no monitor/CTS frames in %.1f-%.1f s' % (a.from_, a.to))
    reply_at = first_camera_frame_time(a.pcap)
    print('replaying %d frames over %.2f s (camera first answered at %s s)' % (
        len(frames), frames[-1][0] - frames[0][0],
        'n/a' if reply_at is None else '%.3f' % reply_at), flush=True)
    deadline = time.monotonic() + a.total if a.total else None
    while True:
        replay_cycle(tx, rx, a, frames, reply_at)
        if not a.loop or (deadline is not None and time.monotonic() >= deadline):
            break
        print('%s re-linking' % time.strftime('%H:%M:%S'), flush=True)
        time.sleep(0.5)


def replay_cycle(tx, rx, a, frames, reply_at):
    base = frames[0][0]
    t_wall = time.monotonic() + 0.1
    shift = 0.0
    synced = not (a.sync and reply_at is not None)
    last_mon = {}
    last_cts = None
    search_tmpl = None
    last_sent = None
    for rel, f, rate in frames:
        if not synced and rel >= reply_at:
            # The monitor only steps to "heard" once the camera answers. Keep
            # polling while we wait, like the monitor does, or the camera has
            # nothing to answer. Windows that start after the search phase have
            # no search frame to reuse, so fall back to the last frame sent.
            deadline = time.monotonic() + 20
            got = 0
            cnt = us = None
            wait_tmpl = search_tmpl or last_sent or (f, rate)
            while time.monotonic() < deadline:
                if wait_tmpl is not None:
                    tf, trate = wait_tmpl
                    send(tx, a.iface, patch_poll(tf, 0 if cnt is None else cnt, None,
                                                 tf[10], 0 if us is None else us, 0, tf[24 + 4] & 0x0f), trate)
                    cnt = 0 if cnt is None else cnt + 1
                    us = 0 if us is None else us + 14000
                n, _ = pump(rx, Received())
                got += n
                if got:
                    break
                time.sleep(0.014)
            shift = time.monotonic() - (t_wall + rel - base)
            synced = True
            print('camera %s, resuming (waited %.2f s)' % (
                'answered in step' if got else 'did not answer', shift), flush=True)
        wait_until(t_wall + shift + rel - base)
        if a.fresh and len(f) >= 148 and f[16:22] == b'MR6612':
            # a monitor that has just powered on: its us token starts at the top
            # of the range and falls. Replaying recorded tokens looks like a
            # session the camera has already seen.
            g = bytearray(f)
            struct.pack_into('<I', g, 24 + 32, (0xffffffff - int((rel - base) * 1e6)) & 0xffffffff)
            f = bytes(g)
        send(tx, a.iface, f, rate)
        last_sent = (f, rate)
        if len(f) >= 148 and f[16:22] == b'MR6612':
            last_mon[f[4:10]] = (f, rate)
            if f[24 + 28] == 0:
                search_tmpl = (f, rate)
        elif f[0] == 0xc4:
            last_cts = f
        if a.verbose:
            print('  tx %s len=%d rate=%s' % (addr(f[4:10]), len(f), rate), flush=True)
    print('replay done', flush=True)
    if a.stream > 0:
        if a.camera:
            cam = bytes.fromhex(a.camera.replace(':', ''))
            base, rate = last_mon[cam]
        else:
            base, rate = frames[-1][1], frames[-1][2]
        stream(tx, rx, a.iface, base, last_cts, a.stream, a.interval, rate)


# ----------------------------------------------------------------------- link
def load_templates(path, cam):
    """The monitor's discovery sweep, search, heard and linked frames, plus a CTS.

    A real monitor power-on begins with a burst of frames addressed to
    01:00:00:00:00:00 with no pair ID; cameras treat that as a new session.
    The three slot states are +28 = 0 (searching), +28 = 1 (camera heard, +5
    still 0) and +5 = 1 with +28 = 3 (linked).
    """
    t = {'discovery': []}
    cts = None
    for _, f, rate in pcap_frames(path):
        if len(f) >= 148 and f[16:22] == b'MR6612':
            b = f[24:]
            if f[4:10] == b'\x01\x00\x00\x00\x00\x00':
                if len(t['discovery']) < 32:
                    t['discovery'].append((f, rate))
                continue
            if f[4:10] != cam:
                continue
            if b[28] == 0 and b[5] == 0 and 'search' not in t:
                t['search'] = (f, rate)
            elif b[28] == 1 and 'heard' not in t:
                t['heard'] = (f, rate)
            elif b[5] == 1 and b[28] == 3 and 'linked' not in t:
                t['linked'] = (f, rate)
        elif f[0] == 0xc4 and len(f) >= 10 and cts is None:
            cts = f
    return t, cts


def derive_templates(linked, rate=None):
    """Build the search, heard and discovery frames from one linked frame.

    Only a handful of bytes differ between the monitor's three states, and the
    reply-window countdowns are fixed, so a single captured poll is enough to
    impersonate a monitor us a recording of a whole session is not needed.
    """
    out = {'linked': (bytes(linked), rate)}
    for state, link_state in (('search', 0), ('heard', 1)):
        g = bytearray(linked)
        # Measured: a real search frame differs from a linked one only here.
        # +6..+7, +16 and the whole +40..+47 block are identical in both, so
        # patching them (as an earlier version did) makes the frame wrong.
        g[2:4] = struct.pack('<H', 0x013a)
        g[24 + 5] = 0
        g[24 + 9] = 0                       # the u16 at +8 goes 0x0010 -> 0x0000
        struct.pack_into('<H', g, 24 + 10, 4984)
        g[24 + 28] = link_state
        g[24 + 30] = 0x0d
        out[state] = (bytes(g), rate)

    # The power-on sweep: 14 copies with the descending reply-window countdowns.
    # Unlike a slot poll, a discovery frame zeroes +6..+9, uses 0x0555 at +16 and
    # a zeroed +40..+47 block (measured on the broadcast frames).
    countdowns = SEARCH_COUNTDOWNS
    disc = []
    for i, cd in enumerate(countdowns):
        g = bytearray(linked)
        g[2:4] = struct.pack('<H', 0x013a if i % 2 == 0 else 0x003c)
        g[4:10] = b'\x01\x00\x00\x00\x00\x00'
        g[10:16] = bytes([0x00, 0xa0, 0, 0, 0, 0])
        g[24 + 5] = 0
        g[24 + 6:24 + 10] = b'\x00\x00\x00\x00'
        struct.pack_into('<H', g, 24 + 10, cd)
        struct.pack_into('<H', g, 24 + 16, 0x0555)
        g[24 + 28] = 0
        g[24 + 30] = 0x0d
        g[24 + 40:24 + 48] = bytes.fromhex('ff0000ff00800000')
        disc.append((bytes(g), rate))
    out['discovery'] = disc
    return out


def packet_units(f):
    """(first unit, units carried) for a camera video packet.

    Uses the transport header, not the blocks: a packet whose first bytes are
    the continuation of a block that began in an earlier packet has no block
    header at body+16, but its unit numbers are still there. If a 'Mend' (dneM)
    ring-buffer wrap marker appears, cover through unit 2047 so the in-order
    cursor wraps cleanly to 0 even if a trailing dummy packet is missed.
    """
    b = f[24:]
    if len(b) < 16 + 512 or b[8:10] != b'\xc0\xc0':
        return None
    unit = struct.unpack('<H', b[0:2])[0]
    span = (len(b) - 16) // 512
    for k in range(span):
        if b[16 + k * 512:20 + k * 512] == b'dneM':
            span = max(span, 2048 - unit)
            break
    return unit, span


def pump(socks, rx_state, echo=None, last_vid=None, tx_done=None, tx_sock=None):
    """Drain every receive socket into one bitmap. Returns (frames seen, ack).

    Any frame from the camera counts as "heard", including its 96-byte status
    replies; only video packets set bits in the bitmap. Merging several dongles
    here is the point: a unit one dongle missed is usually heard by the other,
    and a hole that is filled lets the in-order cursor move on.
    Also tracks mac80211 TX-completion echoes (rate is None on MR6612) so the
    poll loop never queues stale polls behind a busy channel.
    """
    n = 0
    if tx_sock is not None and tx_done is not None:
        while True:
            try:
                pkt = tx_sock.recv(4096)
            except (BlockingIOError, OSError):
                break
            f, rate, _ = radiotap_parse(pkt)
            if f is not None and rate is None and len(f) >= 148 and f[16:22] == b'MR6612':
                c = struct.unpack('<I', f[24:28])[0]
                if c > tx_done[0]:
                    tx_done[0] = c
    for sock in (socks if isinstance(socks, (list, tuple)) else [socks]):
        while True:
            try:
                pkt = sock.recv(4096)
            except (BlockingIOError, OSError):
                break
            f, rate, _ = radiotap_parse(pkt)
            if f is None or len(f) < 24:
                continue
            if rate is None and tx_done is not None and len(f) >= 148 and f[16:22] == b'MR6612':
                c = struct.unpack('<I', f[24:28])[0]
                if c > tx_done[0]:
                    tx_done[0] = c
                continue
            if f[16:22] != b'BK7231':
                continue
            n += 1
            if len(f) == 96 and echo is not None:
                # body +53 of the camera's status is what the monitor echoes at +41
                echo[0] = f[24 + 53]
            if len(f) >= 24 + 512:
                u = packet_units(f)
                if u is not None:
                    rx_state.accept(u[0], u[1])
                    if last_vid is not None:
                        last_vid[0] = time.monotonic()
    return n, rx_state.ack()


def send_discovery(tx, iface, tmap, slot, cnt, us, token):
    """The burst a monitor sends when it powers on: no pair ID, broadcast addr1."""
    for i, (f, rate) in enumerate(tmap.get('discovery', [])):
        send(tx, iface, patch_poll(f, cnt, None, f[10], us, token, slot),
             RATE_CCK if i % 2 == 0 else RATE_OFDM)
        time.sleep(0.0005)


def send_burst(tx, iface, tmpl, slot, cnt, n, us, token):
    """One search/heard burst: copies with descending countdowns, alternating rates.

    The monitor sends these back to back, one every ~7 ms, so a camera that
    wakes up mid-burst still knows when its reply window opens.
    """
    for i, cd in enumerate(SEARCH_COUNTDOWNS):
        f2 = bytearray(patch_poll(tmpl, cnt, cd, n, us, token, slot))
        f2[2:4] = struct.pack('<H', 0x013a if i % 2 == 0 else 0x003c)
        send(tx, iface, bytes(f2), RATE_CCK if i % 2 == 0 else RATE_OFDM)
        n = (n + 0x10) & 0xff              # the frame counter advances per copy
        time.sleep(0.0005)
    return n


def link_loop(tx, rx, iface, tmap, cts, seconds, interval, fresh=True):
    """Follow the camera through searching -> heard -> linked, like a real monitor.

    A monitor that powers on starts a *new* session: counters from 1 and its uss
    token near the top of its range, falling. Replaying an old token from a
    recording makes the camera treat the frames as a stale session, so `fresh`
    starts these values over instead of inheriting them from the templates.
    """
    base = tmap['linked'][0]
    slot = base[24 + 4] & 0x0f
    # The session counter restarts at 1 on every monitor power-on. The us timer
    # and token never do: they encode the monitor's uptime, and the camera can
    # check them against each other (+20 + +32 == 0xffffffff).
    cnt = 1
    us = 0 if fresh else int.from_bytes(base[24 + 20:24 + 24], 'little')
    token = 0xfffe0000 if fresh else int.from_bytes(base[24 + 32:24 + 36], 'little')
    n = 0xa0 if fresh else base[10]
    echo = [0 if fresh else base[24 + 41]]
    last_vid = [0.0]
    tx_done = [0]
    last_linked_cnt = 0
    rx_state = Received()
    ack = None
    phase = 'search'
    phase_at = time.monotonic()
    quiet_since = time.monotonic()
    prev = time.monotonic()
    last_log = 0.0
    t_end = time.monotonic() + seconds if seconds else None
    sent = 0
    print('%s searching' % time.strftime('%H:%M:%S'), flush=True)
    send_discovery(tx, iface, tmap, slot, cnt, us, token)
    while t_end is None or time.monotonic() < t_end:
        now = time.monotonic()
        dt = now - prev
        prev = now
        us = (us + int(dt * 1e6)) & 0xffffffff
        token = (token - int(dt * 1e6)) & 0xffffffff

        seen, ack = pump(rx, rx_state, echo, last_vid, tx_done, tx)
        if seen:
            quiet_since = now
        if phase == 'linked' and now - quiet_since > 2.0:
            phase, phase_at = 'search', now
            rx_state = Received()
            ack = None
            last_linked_cnt = 0
            print('%s camera went quiet, searching again' % time.strftime('%H:%M:%S'), flush=True)
            send_discovery(tx, iface, tmap, slot, cnt, us, token)

        if phase == 'search':
            tmpl, rate = tmap.get('search', tmap['linked'])
            n = send_burst(tx, iface, tmpl, slot, cnt, n, us, token)
            sent += len(SEARCH_COUNTDOWNS)
            if seen:
                # The monitor answers a reply within about 4 ms and keeps the
                # burst rhythm going, so the heard burst goes out at once rather
                # than on the next turn of the loop.
                tmpl, rate = tmap.get('heard', tmap['linked'])
                n = send_burst(tx, iface, tmpl, slot, cnt, n, us, token)
                sent += len(SEARCH_COUNTDOWNS)
                phase, phase_at = 'heard', now
                print('%s camera answered, marking it heard' % time.strftime('%H:%M:%S'), flush=True)
            period = 0.0073
        elif phase == 'heard':
            tmpl, rate = tmap.get('heard', tmap['linked'])
            n = send_burst(tx, iface, tmpl, slot, cnt, n, us, token)
            sent += len(SEARCH_COUNTDOWNS)
            if now - phase_at > 0.05:
                phase, phase_at = 'linked', now
                time.sleep(0.025)            # let search/heard frames finish leaving the radio
                print('%s linked, polling and acking' % time.strftime('%H:%M:%S'), flush=True)
            period = 0.0073
        else:
            tmpl, _ = tmap['linked']
            # Wait until the previous poll left the radio (TX echo) and the channel is
            # quiet after any camera burst so stale ACKs never build up in the TX queue.
            wait_cap = time.monotonic() + 0.15
            while time.monotonic() < wait_cap:
                s2, ack = pump(rx, rx_state, echo, last_vid, tx_done, tx)
                if s2:
                    quiet_since = time.monotonic()
                tx_clear = (last_linked_cnt == 0) or (tx_done[0] >= last_linked_cnt)
                if tx_clear and time.monotonic() - last_vid[0] >= 0.0010:
                    break
                time.sleep(0.00025)
            now_tx = time.monotonic()
            dt2 = now_tx - prev
            prev = now_tx
            us = (us + int(dt2 * 1e6)) & 0xffffffff
            token = (token - int(dt2 * 1e6)) & 0xffffffff
            # Until a video packet has been seen there is no honest acknowledgement to
            # send: leave the field as captured rather than claim unit 0.
            send(tx, iface, patch_poll(tmpl, cnt, 712, n, us, token, slot, ack, echo[0], rx_state), RATE_CCK)
            sent += 1
            time.sleep(0.00055)
            send(tx, iface, patch_poll(tmpl, cnt, 800, n, us, token, slot, ack, echo[0], rx_state), RATE_OFDM)
            sent += 1
            if cts is not None:
                time.sleep(0.0004)
                send(tx, iface, cts, None)
            last_linked_cnt = cnt
            period = interval

        if now - last_log > 5:
            last_log = now
            print('%s %-7s sent=%d ack=%s' % (
                time.strftime('%H:%M:%S'), phase, sent, 'none' if ack is None else ack), flush=True)
        cnt += 1
        n = (n + 0x10) & 0xff            # real monitor steps addr2[0] high nibble once per poll pair
        target = prev + period
        while time.monotonic() < target:
            s2, ack = pump(rx, rx_state, echo, last_vid, tx_done, tx)
            if s2:
                quiet_since = time.monotonic()
            rem = target - time.monotonic()
            if rem > 0.0005:
                time.sleep(min(0.0004, rem - 0.0002))
            else:
                time.sleep(0)


def cmd_link(a):
    cam = bytes.fromhex(a.camera.replace(':', ''))
    tmap, cts = load_templates(a.pcap, cam)
    if 'linked' not in tmap:
        sys.exit('no monitor frame for that camera in %s - point --pcap at any capture '
                 'that contains a working link' % a.pcap)
    if not all(k in tmap for k in ('search', 'heard')):
        tmap.update(derive_templates(tmap['linked'][0], tmap['linked'][1]))
        print('derived the search/heard frames from one linked frame', flush=True)
    if cts is None:
        cts = struct.pack('<BBH', 0xc4, 0x00, 354) + b'\x24' + cam[1:]
    tx = open_tx(a.iface)
    rx = open_rx_all(a.iface, a.rx)
    print('emulating the monitor for %s (templates from %s)' % (addr(cam), a.pcap), flush=True)
    link_loop(tx, rx, a.iface, tmap, cts, a.seconds, a.interval, fresh=False)


# ----------------------------------------------------------------------- poll
def build_poll(cam, pair, slot, counter, countdown, linked, token, n=0xa0):
    """One 148-byte monitor status frame, laid out as measured from the capture.

    addr1 is the ID this camera answers to; addr2 is n, role 0xa0, then the
    4-byte pair ID shared with the camera. The 712 and 800 copies differ only
    in the duration field, the countdown and a few counters.
    """
    body = bytearray(124)
    struct.pack_into('<I', body, 0, counter)          # +0  counter
    body[4] = 0xc0 | (slot & 0x0f)                    # +4  slot
    body[5] = linked                                  # +5  01 once linked
    struct.pack_into('<H', body, 6, 0x0ffe)           # +6  unknown, constant 0x0ffe
    struct.pack_into('<H', body, 8, 0x1000)           # +8  unknown, constant 0x1000
    struct.pack_into('<H', body, 10, countdown)       # +10 us until the reply window
    struct.pack_into('<H', body, 16, 0x1555)          # +16 constant
    struct.pack_into('<I', body, 20, 0xed2aa642)      # +20 varies slowly
    body[24] = 0x0d
    body[26] = 0x50
    body[28] = 3 if linked else 0                     # +28 link state
    body[30] = 0x8d
    struct.pack_into('<I', body, 32, token)           # +32 token the camera echoes
    struct.pack_into('<H', body, 36, 720)
    struct.pack_into('<H', body, 38, 1280)
    body[40:47] = bytes.fromhex('ff7d0affba80b9')
    duration = 0x013a if countdown == 712 else 0x003c
    return (b'\xb0\x00' + struct.pack('<H', duration) + cam
            + bytes([n & 0xff, 0xa0]) + pair
            + b'MR6612' + b'\x00\x00' + bytes(body))


def build_cts(cam, duration=354):
    return struct.pack('<BBH', 0xc4, 0x00, duration) + cam


def cmd_poll(a):
    tx = open_tx(a.iface)
    cam = bytes.fromhex(a.camera.replace(':', ''))
    pair = bytes.fromhex(a.pair)
    token = 0xda390000
    print('polling %s every %.1f ms (Ctrl-C to stop)' % (addr(cam), a.interval * 1000), flush=True)
    t0 = time.monotonic()
    n = 0
    nid = 0xa0
    try:
        while a.seconds == 0 or time.monotonic() - t0 < a.seconds:
            for countdown in (712, 800):
                send(tx, a.iface, build_poll(cam, pair, a.slot, n, countdown, a.linked, token, nid), a.rate)
                n += 1
                nid = (nid + 0x10) & 0xff
                token = (token - 700) & 0xffffffff
                time.sleep(0.0006)
            # the CTS grants the camera its reply window
            send(tx, a.iface, build_cts(b'\x24' + cam[1:]), None)
            if a.verbose and n % 20 == 0:
                print('  sent %d polls' % n, flush=True)
            wait_until(time.monotonic() + a.interval)
    except KeyboardInterrupt:
        pass
    print('sent %d polls' % n)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--iface', default='wlan1', help='monitor interface to transmit on')
    ap.add_argument('--pcap', default=os.path.expanduser('~/startcap/ch14.pcap'))
    ap.add_argument('--request-idr', action='store_true',
                    help='ask the camera for periodic key frames (body +26 bit 0x20)')
    ap.add_argument('--no-sack', action='store_true',
                    help='leave the selective-ack bitmap zero, so the camera re-sends more (like the monitor)')
    sub = ap.add_subparsers(dest='cmd', required=True)

    p = sub.add_parser('listen', help='print camera/monitor frames heard')
    p.add_argument('--seconds', type=float, default=10)
    p.set_defaults(func=cmd_listen)

    p = sub.add_parser('replay', help='resend the monitor frames recorded in a pcap')
    p.add_argument('--from', dest='from_', type=float, default=0.0)
    p.add_argument('--to', type=float, default=10.0)
    p.add_argument('--stream', type=float, default=0.0,
                   help='after the replay, keep polling this many seconds')
    p.add_argument('--camera', default=None, help='addr1 of the camera to keep polling')
    p.add_argument('--interval', type=float, default=0.0075)
    p.add_argument('--rx', action='append', default=None, help='interface to hear the camera on, repeatable (default: the TX one)')
    p.add_argument('--pause', type=float, default=0.0, help='seconds of silence before replaying')
    p.add_argument('--fresh', action='store_true',
                   help='start a new session: rewrite the us token as a just-powered-on monitor would')
    p.add_argument('--sync', action='store_true',
                   help='hold the replay at the recorded first camera reply until the camera really answers')
    p.add_argument('--loop', action='store_true',
                   help='after the stream ends, link again and keep going')
    p.add_argument('--total', type=float, default=0.0,
                   help='with --loop, stop after this many seconds (0 = forever)')
    p.add_argument('-v', '--verbose', action='store_true')
    p.set_defaults(func=cmd_replay)

    p = sub.add_parser('link', help='search for the camera, link it, then keep it alive')
    p.add_argument('--camera', required=True, help='addr1 the camera answers to, aa:bb:...')
    p.add_argument('--rx', action='append', default=None, help='interface to hear the camera on, repeatable (default: the TX one)')
    p.add_argument('--seconds', type=float, default=60)
    p.add_argument('--interval', type=float, default=0.0075)
    p.set_defaults(func=cmd_link)

    p = sub.add_parser('poll', help='synthesise polls for one camera slot')
    p.add_argument('--camera', required=True, help='addr1 the camera answers to, aa:bb:...')
    p.add_argument('--pair', required=True, help='4-byte pair id, hex without colons')
    p.add_argument('--slot', type=int, default=0)
    p.add_argument('--linked', type=int, default=3)
    p.add_argument('--interval', type=float, default=0.056)
    p.add_argument('--rate', type=int, default=0x0c, help='radiotap rate, 500 kb/s units (0x0c = 6 Mb/s)')
    p.add_argument('--seconds', type=float, default=0)
    p.add_argument('-v', '--verbose', action='store_true')
    p.set_defaults(func=cmd_poll)

    a = ap.parse_args()
    global REQUEST_IDR
    REQUEST_IDR = bool(getattr(a, 'request_idr', False))
    global SACK_ON
    SACK_ON = not bool(getattr(a, 'no_sack', False))
    a.func(a)


if __name__ == '__main__':
    main()
