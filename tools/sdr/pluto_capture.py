#!/usr/bin/env python3
"""Capture raw IQ from an ADALM-Pluto (or Pluto+) over libiio.

Only needed for the SDR route (see docs/sdr.md). For normal use a WiFi dongle
in monitor mode is simpler, see the README.

usage: pluto_capture.py <fc_hz> <fs_hz> <nsamp> <out.cf32> [gain_db|agc]
       PLUTO_URI=ip:192.168.2.1 by default (the Pluto's USB network address)

Example, channel 14 centred, 20 Msps, 0.5 s:
    python3 pluto_capture.py 2484e6 20e6 10e6 ch14.cf32
Output is interleaved complex64 (numpy .tofile).
"""
import os
import sys

import iio
import numpy as np

uri = os.environ.get("PLUTO_URI", "ip:192.168.2.1")
fc = float(sys.argv[1])
fs = float(sys.argv[2])
nsamp = int(float(sys.argv[3]))
out = sys.argv[4]
gain = sys.argv[5] if len(sys.argv) > 5 else "agc"

ctx = iio.Context(uri)
phy = ctx.find_device("ad9361-phy")


def setc(chan, is_out, attr, val):
    phy.find_channel(chan, is_out).attrs[attr].value = str(val)


setc("altvoltage0", True, "frequency", int(fc))            # RX LO
setc("voltage0", False, "sampling_frequency", int(fs))     # set the rate BEFORE the bandwidth
setc("voltage0", False, "rf_bandwidth", int(fs * 0.9))
if gain == "agc":
    setc("voltage0", False, "gain_control_mode", "slow_attack")
else:
    setc("voltage0", False, "gain_control_mode", "manual")
    setc("voltage0", False, "hardwaregain", int(gain))

dev = ctx.find_device("cf-ad9361-lpc")
dev.find_channel("voltage0").enabled = True
dev.find_channel("voltage1").enabled = True
buf = iio.Buffer(dev, nsamp, False)
buf.refill()
x = np.frombuffer(buf.read(), dtype=np.int16).astype(np.float32)
iq = (x[0::2] + 1j * x[1::2]).astype(np.complex64)
iq.tofile(out)
print("captured %d samples at %.1f MHz, %.2f Msps -> %s" % (len(iq), fc / 1e6, fs / 1e6, out))
sys.stdout.flush()
os._exit(0)   # some libiio builds crash while tearing down the context; the data is already written
