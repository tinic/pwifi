#!/usr/bin/env python3
"""pwifi_rx: live receiver for VEKOOTO VK7Pro / Mars pWiFi cameras.

Listens on one or more WiFi interfaces in monitor mode (channel 14), merges
what they hear, rebuilds each camera's H.265 stream and publishes it to a
local RTSP server (MediaMTX) as cam1, cam2, ... through ffmpeg (no re-encode).

    sudo python3 pwifi_rx.py               (finds the dongles itself)
    sudo python3 pwifi_rx.py --iface wlan1 --iface wlan3

Needs root (raw sockets). Status is written as JSON to --status for the web UI.
"""
import argparse
import atexit
import json
import os
import select
import socket
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pwifi_extract import Reassembler, radiotap_info, video_blocks  # noqa: E402

ETH_P_ALL = 0x0003


class Camera:
    """One camera: a reassembler feeding an ffmpeg process that publishes RTSP."""

    def __init__(self, name, key, url, hold, log):
        self.name, self.key, self.url, self.log = name, key, url, log
        self.proc = None
        self.sent_ps = {}
        self.reasm = Reassembler(self, stats=False, hold=hold)
        self.frames_out = 0
        self.bytes_out = 0
        self.last_frame = 0.0
        self.last_seen = 0.0
        self.packets = 0
        self.restarts = 0

    # Reassembler calls write()/flush() on its output object
    def write(self, data):
        if self.proc is not None and self.proc.poll() is not None:
            self.log('%s: ffmpeg exited (%s)' % (self.name, self.proc.returncode))
            self.kill()
        nal = (data[4] >> 1) & 0x3f if len(data) > 4 else -1
        if self.proc is None:
            if nal != 32:
                return                               # a new publisher must start at a VPS (before an IDR)
            self.start_ffmpeg()
        if 32 <= nal <= 34:
            # send each parameter set to an ffmpeg instance only once (or when it
            # changes): repeats end up as duplicate sprop-* entries that MediaMTX rejects;
            # MediaMTX re-sends the parameter sets to its readers by itself
            if self.sent_ps.get(nal) == data:
                return
            self.sent_ps[nal] = data
        if data[:4] == b'\x00\x00\x00\x01':
            # use 3-byte start codes: with 4-byte ones ffmpeg's parser glues the extra
            # zero onto the previous NAL, so the PPS shows up in two versions and
            # MediaMTX rejects the stream ("invalid sprop-pps")
            data = data[1:]
        try:
            self.proc.stdin.write(data)
            self.frames_out += 1
            self.bytes_out += len(data)
            self.last_frame = time.time()
        except (BrokenPipeError, OSError):
            self.log('%s: ffmpeg pipe closed, restarting' % self.name)
            self.kill()

    def flush(self):
        if self.proc and self.proc.stdin:
            try:
                self.proc.stdin.flush()
            except (BrokenPipeError, OSError):
                self.kill()

    def start_ffmpeg(self):
        self.kill()
        cmd = ['ffmpeg', '-hide_banner', '-loglevel', 'error', '-nostdin',
               # note: '-fflags nobuffer' / '-flags low_delay' make ffmpeg drop most frames
               # of this stream; leave them out
               # probe only the parameter sets: a long probe delays the start and can
               # pick up the VPS/SPS/PPS twice, which MediaMTX rejects
               '-probesize', '32768', '-analyzeduration', '0',
               '-use_wallclock_as_timestamps', '1',
               '-f', 'hevc', '-i', 'pipe:0',
               '-c', 'copy', '-f', 'rtsp', '-rtsp_transport', 'tcp', self.url]
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL)
        self.sent_ps = {}
        self.restarts += 1
        self.log('%s: publishing to %s (start #%d)' % (self.name, self.url, self.restarts))

    def kill(self):
        if self.proc:
            try:
                self.proc.kill()
            except OSError:
                pass
            self.proc = None

    def status(self, now):
        n = self.reasm.n
        return dict(name=self.name, key=self.key, online=now - self.last_seen < 3,
                    streaming=now - self.last_frame < 3, frames=self.frames_out,
                    kbytes=self.bytes_out // 1024, packets=self.packets,
                    incomplete=n['broken'], idr=n['idr'], units_lost=n['skipped_units'],
                    retransmissions=n['retrans'], ffmpeg_starts=self.restarts)


def open_iface(name):
    s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.htons(ETH_P_ALL))
    s.bind((name, 0))
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    s.setblocking(False)
    return s


def run(cmd):
    try:
        return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=10).stdout
    except (OSError, subprocess.TimeoutExpired):
        return ''


def iw_info(name):
    out = run(['iw', 'dev', name, 'info'])
    info = {}
    for line in out.splitlines():
        p = line.split()
        if p and p[0] == 'type':
            info['type'] = p[1]
        if p and p[0] == 'channel':
            info['channel'] = p[1]
    return info


def is_monitor(name):
    # ARPHRD_IEEE80211_RADIOTAP = 803. Read from sysfs because some drivers (AIC8800)
    # fail 'iw dev X info' with ENOBUFS.
    try:
        return open('/sys/class/net/%s/type' % name).read().strip() == '803'
    except OSError:
        return False


def monitor_candidates():
    """USB WiFi interfaces we can sniff with: anything already in monitor mode, plus
    MT7601U dongles (switched to monitor). The built-in WiFi (brcmfmac) is left alone
    because it runs the access point."""
    out = []
    for n in sorted(os.listdir('/sys/class/net')):
        if not os.path.isdir('/sys/class/net/%s/wireless' % n) and not os.path.isdir('/sys/class/net/%s/phy80211' % n):
            continue
        drv = os.path.basename(os.path.realpath('/sys/class/net/%s/device/driver' % n))
        if drv in ('brcmfmac', 'brcmfmac_cyw') or 'sdio' in os.path.realpath('/sys/class/net/%s/device' % n):
            continue
        if is_monitor(n) or drv == 'mt7601u':
            out.append(n)
    return out


class Iface:
    """A monitor interface that keeps itself on channel 14 and reopens after failures."""

    def __init__(self, name, log):
        self.name, self.log = name, log
        self.sock = None
        self.next_try = 0
        self.last_pkt = 0
        self.opened = 0

    def setup(self):
        if not os.path.exists('/sys/class/net/' + self.name):
            return False                             # interface gone (dongle unplugged)
        # other interfaces on the same radio (the AIC8800 driver creates a managed wlanX
        # next to its monitor interface) keep the channel busy: take them down
        phy = os.path.realpath('/sys/class/net/%s/phy80211' % self.name)
        for other in os.listdir('/sys/class/net'):
            if other != self.name and os.path.realpath('/sys/class/net/%s/phy80211' % other) == phy \
                    and not is_monitor(other):
                run(['ip', 'link', 'set', other, 'down'])
        run(['ip', 'link', 'set', self.name, 'down'])
        if not is_monitor(self.name):
            run(['iw', 'dev', self.name, 'set', 'type', 'monitor'])
        run(['ip', 'link', 'set', self.name, 'up'])
        run(['iw', 'dev', self.name, 'set', 'freq', '2484'])
        return True

    def maintain(self, now):
        if self.sock and now - max(self.last_pkt, self.opened) > 10:
            self.fail('no frames for 10 s')          # e.g. something retuned it
        if self.sock or now < self.next_try:
            return
        self.next_try = now + 5
        if not self.setup():
            return
        try:
            self.sock = open_iface(self.name)
            self.opened = now
            self.log('listening on %s (%s)' % (self.name, iw_info(self.name).get('channel', '?')))
        except OSError as e:
            self.log('cannot open %s: %s' % (self.name, e))

    def fail(self, why):
        self.log('%s: %s, reinitialising' % (self.name, why))
        if self.sock:
            self.sock.close()
        self.sock = None
        self.next_try = 0


def start_emulator(a, log):
    """Run tools/emulate_monitor.py alongside the receiver when asked to.

    The emulator transmits, so it is off unless --emulate is given. It picks up
    the camera's replies itself, which is why it needs a receive interface.
    """
    if not a.emulate:
        return None
    if not a.emulate_pcap:
        log('--emulate needs --emulate-pcap (a capture of a working link)')
        return None
    tool = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'emulate_monitor.py')
    if not os.path.exists(tool):
        log('emulate_monitor.py not found next to pwifi_rx.py')
        return None
    cmd = [sys.executable, tool, '--iface', a.emulate_iface, '--pcap', a.emulate_pcap,
           'link', '--camera', a.emulate, '--seconds', '0']
    for rx_if in (a.emulate_rx or []):
        cmd += ['--rx', rx_if]
    log('emulating the monitor for %s on %s' % (a.emulate, a.emulate_iface))
    return subprocess.Popen(cmd)


def stop_emulator(proc):
    if proc is not None and proc.poll() is None:
        proc.terminate()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--iface', action='append', default=None,
                    help="monitor interface (repeatable); default 'auto' finds USB dongles")
    ap.add_argument('--rtsp', default='rtsp://127.0.0.1:8554', help='RTSP server base URL')
    ap.add_argument('--hold', type=float, default=0.25, help='seconds to wait for retransmissions on a gap')
    ap.add_argument('--cameras', default='/var/lib/pwifi/cameras.json',
                    help='file that remembers which camera is cam1, cam2, ...')
    ap.add_argument('--status', default='/run/pwifi/status.json', help='status JSON for the web UI')
    ap.add_argument('--emulate', default=None, metavar='ADDR1',
                    help="stand in for the vendor monitor for this camera, so it streams with no screen")
    ap.add_argument('--emulate-pcap', default=None,
                    help='capture of a working link (or 1-frame identity pcap) to derive templates from')
    ap.add_argument('--emulate-iface', default='wlan1', help='interface to transmit on (with --emulate)')
    ap.add_argument('--emulate-rx', action='append', default=None,
                    help='interface to hear the camera on (repeatable; default: --emulate-iface)')
    a = ap.parse_args()
    a.iface = a.iface or ['auto']

    def log(msg):
        print(time.strftime('%H:%M:%S ') + msg, flush=True)

    os.makedirs(os.path.dirname(a.cameras), exist_ok=True)
    os.makedirs(os.path.dirname(a.status), exist_ok=True)
    try:
        names = json.load(open(a.cameras))
    except (OSError, ValueError):
        names = {}

    run(['iw', 'reg', 'set', 'JP'])                  # channel 14 exists only in the JP domain
    emulator = None                                  # started a little later, once the interfaces are up
    started = time.time()
    ifaces = {}                                      # name -> Iface
    iface_pkts = {}
    iface_vid = {}
    iface_rssi_buf = {}
    iface_rssi = {}
    last_scan = 0

    def scan():
        names_now = monitor_candidates() if a.iface == ['auto'] else a.iface
        for n in names_now:
            if n not in ifaces:
                ifaces[n] = Iface(n, log)
                iface_pkts.setdefault(n, 0)
                iface_vid.setdefault(n, 0)
                iface_rssi_buf.setdefault(n, [])

    cams = {}

    def camera_for(key):
        if key not in cams:
            if key not in names:
                names[key] = 'cam%d' % (len(names) + 1)
                with open(a.cameras, 'w') as f:
                    json.dump(names, f, indent=1)
            cams[key] = Camera(names[key], key, '%s/%s' % (a.rtsp, names[key]), a.hold, log)
            log('new camera %s (pair id %s)' % (names[key], key))
        return cams[key]

    last_status = 0
    while True:
        if emulator is None and a.emulate and time.time() - started > 3:
            # the receiver takes its interfaces down and up while it settles,
            # which would kill an emulator that opened its socket any earlier
            emulator = start_emulator(a, log)
            if emulator is not None:
                atexit.register(stop_emulator, emulator)
        now = time.time()
        if now - last_scan > 10:
            last_scan = now
            scan()
        for i in ifaces.values():
            i.maintain(now)                          # (re)configure and (re)open as needed
        live = {i.sock.fileno(): i for i in ifaces.values() if i.sock}
        if not live:
            time.sleep(0.5)
            continue
        r, _, _ = select.select(list(live), [], [], 0.02)
        now = time.time()
        for fd in r:
            itf = live[fd]
            name = itf.name
            for _ in range(64):                      # drain a burst
                try:
                    pkt = itf.sock.recv(4096)
                except BlockingIOError:
                    break
                except OSError as e:                 # interface went down, etc.
                    itf.fail('receive error: %s' % e)
                    break
                itf.last_pkt = now
                iface_pkts[name] += 1
                f, dbm, _ = radiotap_info(pkt)
                if f is None or len(f) < 24 or f[16:22] != b'BK7231':
                    continue
                cam = camera_for(f[12:16].hex())      # addr2 bytes 2..5 = pair id
                cam.last_seen = now
                got_vid = False
                for unit, span, pl in video_blocks(f):
                    got_vid = True
                    cam.packets += 1
                    cam.reasm.add(now, unit, span, pl)
                if got_vid:
                    iface_vid[name] = iface_vid.get(name, 0) + 1
                    if dbm is not None:
                        buf = iface_rssi_buf.setdefault(name, [])
                        buf.append(dbm)
                        if len(buf) > 31:
                            del buf[:-31]
        for cam in cams.values():
            cam.reasm.flush(now)                     # release units whose wait is over
        if now - last_status > 1:
            last_status = now
            for k, buf in iface_rssi_buf.items():
                if buf:
                    s = sorted(buf)
                    iface_rssi[k] = s[len(s) // 2]
            st = dict(time=now, interfaces=iface_pkts, interface_video=iface_vid,
                      interface_rssi=iface_rssi,
                      cameras=[c.status(now) for c in sorted(cams.values(), key=lambda c: c.name)])
            tmp = a.status + '.tmp'
            with open(tmp, 'w') as f:
                json.dump(st, f)
            os.replace(tmp, a.status)


if __name__ == '__main__':
    main()
