#!/usr/bin/env python3
"""Standard 802.11a/g (clause 17) L-SIG decoder, used as a PHY-identification test.

usage: lsig.py <file.cf32> <fs> <fc_capture_Hz> <f_target_Hz> [conj] [maxsamp]
  Shifts f_target to DC, resamples to 20 Msps, detects bursts (L-STF lag-16),
  times them on the known L-LTF, estimates the channel, decodes L-SIG
  (BPSK r1/2, deinterleave, Viterbi) and checks parity, rate code and
  LENGTH against the measured burst duration.
"""
import sys
import numpy as np
from scipy.signal import resample_poly

np.seterr(all="ignore")

# ---------------- 802.11a constants ----------------
LTF_F = np.array([1, 1, -1, -1, 1, 1, -1, 1, -1, 1, 1, 1, 1, 1, 1, -1, -1, 1, 1, -1, 1, -1, 1, 1, 1, 1,
                  0,
                  1, -1, -1, 1, 1, -1, 1, -1, 1, -1, -1, -1, -1, -1, 1, 1, -1, -1, 1, -1, 1, -1, 1, 1, 1, 1],
                 dtype=float)                       # subcarriers -26..26
SC = np.arange(-26, 27)
LTF_BINS = np.zeros(64, complex)
LTF_BINS[SC % 64] = LTF_F
LTF_TD = np.fft.ifft(LTF_BINS)                      # one 3.2 us LTF period, 64 samples
PILOT_SC = np.array([-21, -7, 7, 21])
PILOT_VAL = np.array([1, 1, 1, -1], float)          # times p0 = +1 for the SIGNAL symbol
DATA_SC = np.array([k for k in range(-26, 27) if k not in (0, -21, -7, 7, 21)])  # 48, in order
assert len(DATA_SC) == 48
USED = np.array([k for k in range(-26, 27) if k != 0])

RATES = {(1, 1, 0, 1): (6, 24), (1, 1, 1, 1): (9, 36), (0, 1, 0, 1): (12, 48), (0, 1, 1, 1): (18, 72),
         (1, 0, 0, 1): (24, 96), (1, 0, 1, 1): (36, 144), (0, 0, 0, 1): (48, 192), (0, 0, 1, 1): (54, 216)}

# deinterleaver for N_CBPS = 48, N_BPSC = 1:  coded bit k was sent at position i = 3*(k%16) + k//16
INTLV = np.array([3 * (k % 16) + k // 16 for k in range(48)])

# K=7 convolutional code, g0=133o, g1=171o; state = last 6 inputs, newest in bit 5
NS = 64
NXT = np.zeros((NS, 2), int)
OUT = np.zeros((NS, 2, 2), int)
for s in range(NS):
    for b in range(2):
        r = (b << 6) | s
        NXT[s, b] = r >> 1
        OUT[s, b, 0] = bin(r & 0b1011011).count("1") & 1
        OUT[s, b, 1] = bin(r & 0b1111001).count("1") & 1


def viterbi(soft, nbits):
    """soft: 2*nbits values, >0 means bit 1. Returns nbits decoded bits (start/end state 0)."""
    INF = -1e18
    pm = np.full(NS, INF)
    pm[0] = 0.0
    prev_s = np.zeros((nbits, NS), int)
    prev_b = np.zeros((nbits, NS), int)
    for t in range(nbits):
        ya, yb = soft[2 * t], soft[2 * t + 1]
        new = np.full(NS, INF)
        for s in range(NS):
            if pm[s] == INF:
                continue
            for b in range(2):
                m = pm[s] + ya * (2 * OUT[s, b, 0] - 1) + yb * (2 * OUT[s, b, 1] - 1)
                n = NXT[s, b]
                if m > new[n]:
                    new[n] = m
                    prev_s[t, n] = s
                    prev_b[t, n] = b
        pm = new
    s = 0                                            # tail bits force the end state to 0
    bits = np.zeros(nbits, int)
    for t in range(nbits - 1, -1, -1):
        bits[t] = prev_b[t, s]
        s = prev_s[t, s]
    return bits


def selfcorr(x, lag, W):
    prod = (np.conj(x[:-lag]) * x[lag:]).astype(np.complex128)
    cE = np.concatenate([[0.0], np.cumsum((np.abs(x) ** 2).astype(np.float64))])
    cP = np.concatenate([[0j], np.cumsum(prod)])
    n = np.arange(len(x) - lag - W)
    num = cP[n + W] - cP[n]
    den = np.sqrt((cE[n + W] - cE[n]) * (cE[n + lag + W] - cE[n + lag])) + 1e-12
    return np.abs(num) / den


def load(path, fs, fc, ft, conj, maxsamp):
    x = np.fromfile(path, dtype=np.complex64, count=maxsamp).astype(np.complex128)
    if conj:
        x = np.conj(x)
        df = -(ft - fc)          # after conjugation the target sits at -(ft-fc)
    else:
        df = ft - fc
    n = np.arange(len(x))
    x = x * np.exp(-2j * np.pi * df / fs * n)
    if abs(fs - 20e6) > 1:
        if abs(fs - 30.72e6) < 1:
            x = resample_poly(x, 125, 192)
        else:
            raise SystemExit("unsupported fs")
    return x


def bursts(x, fs=20e6):
    M16 = selfcorr(x, 16, 48)
    p = np.abs(x) ** 2
    noise = np.median(p)
    cand = np.where(M16 > 0.8)[0]
    starts = []
    last = -10 ** 9
    for c in cand:
        if c - last > int(fs * 40e-6):
            if np.mean(p[c:c + 64]) > 8 * noise:
                starts.append(c)
        last = c
    return starts, noise


def burst_len_us(x, s, noise, fs=20e6):
    env = np.convolve(np.abs(x[s:s + int(fs * 6e-3)]) ** 2, np.ones(40) / 40, mode="same")
    ref = np.mean(env[20:140])
    thr = max(0.1 * ref, 4 * noise)
    below = env < thr
    # first run of >= 2 us below threshold
    run = 0
    for i, b in enumerate(below):
        run = run + 1 if b else 0
        if run >= 40 and i > 200:
            return (i - 40) / fs * 1e6
    return len(env) / fs * 1e6


def decode_lsig(x, s, back=3):
    # coarse CFO from the STF
    a = x[s + 16:s + 144]
    cfo = np.angle(np.sum(np.conj(a[:-16]) * a[16:])) / (2 * np.pi * 16)
    seg = x[s:s + 600] * np.exp(-2j * np.pi * cfo * np.arange(600))
    # fine timing: cross-correlate with one known LTF period, expect two peaks 64 apart
    c = np.abs(np.correlate(seg, LTF_TD, mode="valid"))
    c2 = c[:-64] + c[64:]
    w0, w1 = 100, min(len(c2), 380)
    if w1 <= w0:
        return None
    t1 = w0 + int(np.argmax(c2[w0:w1]))              # start of the first LTF period
    norm = np.sqrt(np.sum(np.abs(seg[t1:t1 + 128]) ** 2) * np.sum(np.abs(LTF_TD) ** 2) * 2)
    ltf_corr = (c[t1] + c[t1 + 64]) / (norm + 1e-12)
    # fine CFO from the two LTF periods
    f2 = np.angle(np.sum(np.conj(seg[t1:t1 + 64]) * seg[t1 + 64:t1 + 128])) / (2 * np.pi * 64)
    seg = seg * np.exp(-2j * np.pi * f2 * np.arange(len(seg)))
    L1 = np.fft.fft(seg[t1 - back:t1 - back + 64])
    L2 = np.fft.fft(seg[t1 + 64 - back:t1 + 128 - back])
    H = (L1 + L2) / 2 / np.where(LTF_BINS == 0, 1, LTF_BINS)
    sig0 = t1 + 128 + 16 - back
    Y = np.fft.fft(seg[sig0:sig0 + 64])
    E = Y / np.where(np.abs(H) < 1e-9, 1e-9, H)
    ph = np.angle(np.sum(E[PILOT_SC % 64] * PILOT_VAL))
    E = E * np.exp(-1j * ph)
    d = E[DATA_SC % 64]
    h2 = np.abs(H[DATA_SC % 64]) ** 2
    w = h2 / (np.mean(h2) + 1e-30)                   # per-subcarrier reliability
    evm = np.sqrt(np.sum(w * ((np.abs(d.real) - 1) ** 2 + d.imag ** 2)) / np.sum(w))
    soft_tx = d.real * w                              # BPSK: bit 1 -> +1, weighted (= Re(Y conj H))
    soft = soft_tx[INTLV]                             # deinterleave
    bits = viterbi(soft, 24)
    rate = RATES.get(tuple(bits[0:4]))
    length = int(sum(int(bits[5 + i]) << i for i in range(12)))
    parity_ok = (int(np.sum(bits[0:18])) % 2) == 0
    tail_ok = not np.any(bits[18:24])
    return dict(bits=bits, rate=rate, length=length, parity_ok=parity_ok, tail_ok=tail_ok,
                evm=evm, ltf_corr=ltf_corr, cfo_khz=(cfo + f2) * 20e3, H=H)


def main():
    path, fs, fc, ft = sys.argv[1], float(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4])
    conj = len(sys.argv) > 5 and sys.argv[5] == "conj"
    maxsamp = int(float(sys.argv[6])) if len(sys.argv) > 6 else -1
    x = load(path, fs, fc, ft, conj, maxsamp)
    starts, noise = bursts(x)
    res = []
    for s in starts[:400]:
        if s + 700 > len(x):
            continue
        r = decode_lsig(x, s)
        if r is None:
            continue
        r["dur"] = burst_len_us(x, s, noise)
        if r["rate"]:
            mbps, ndbps = r["rate"]
            nsym = int(np.ceil((16 + 8 * r["length"] + 6) / ndbps))
            r["exp_dur"] = 20 + 4 * nsym
        else:
            r["exp_dur"] = None
        res.append(r)
    good = [r for r in res if r["parity_ok"] and r["tail_ok"] and r["rate"]]
    dur_ok = [r for r in good if r["exp_dur"] and abs(r["exp_dur"] - r["dur"]) < 12]
    tag = "%s f=%.3f MHz%s" % (path.split("/")[-1], ft / 1e6, " CONJ" if conj else "")
    print("%-34s bursts=%4d  decoded=%4d  parity+tail+rate OK=%4d (%5.1f%%)  +duration match=%4d  "
          "median LTFcorr=%.2f  median EVM=%.2f"
          % (tag, len(starts), len(res), len(good), 100.0 * len(good) / max(1, len(res)), len(dur_ok),
             np.median([r["ltf_corr"] for r in res]) if res else 0,
             np.median([r["evm"] for r in res]) if res else 0))
    if "-H" in sys.argv and res:
        Hm = np.mean([np.abs(r["H"]) for r in res], axis=0)
        Hdb = 20 * np.log10(Hm / Hm.max() + 1e-12)
        print("   mean |H| per subcarrier (dB), k=-26..26:")
        print("   " + " ".join("%d:%.0f" % (k, Hdb[k % 64]) for k in range(-26, 27)))
    if "-v" in sys.argv:
        for r in res[:40]:
            print("   rate=%-8s len=%5d par=%d tail=%d dur=%6.1fus exp=%s evm=%.2f ltf=%.2f cfo=%+.1fkHz"
                  % (r["rate"], r["length"], r["parity_ok"], r["tail_ok"], r["dur"], r["exp_dur"],
                     r["evm"], r["ltf_corr"], r["cfo_khz"]))


if __name__ == "__main__":
    main()
