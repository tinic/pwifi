#!/usr/bin/env python3
"""Full IEEE 802.11a/g (clause 17) receiver: L-SIG + DATA -> PSDU, FCS check.

usage: dec80211.py <file.cf32> <fs> <fc_capture> <f_carrier_or_alias> [maxframes] [out.bin]
Writes every decoded PSDU (FCS ok or not) as records: u32 len, u8 fcs_ok, u8 rate, u16 rsv,
f64 t_seconds, then the PSDU bytes.
"""
import sys
import struct
import zlib
import numpy as np
from scipy.signal import resample_poly

np.seterr(all="ignore")

# ---------------- constants ----------------
LTF_F = np.array([1, 1, -1, -1, 1, 1, -1, 1, -1, 1, 1, 1, 1, 1, 1, -1, -1, 1, 1, -1, 1, -1, 1, 1, 1, 1, 0,
                  1, -1, -1, 1, 1, -1, 1, -1, 1, -1, -1, -1, -1, -1, 1, 1, -1, -1, 1, -1, 1, -1, 1, 1, 1, 1], float)
LTF_BINS = np.zeros(64, complex)
LTF_BINS[np.arange(-26, 27) % 64] = LTF_F
LTF_TD = np.fft.ifft(LTF_BINS)
PILOT_SC = np.array([-21, -7, 7, 21])
PILOT_BASE = np.array([1, 1, 1, -1], float)
DATA_SC = np.array([k for k in range(-26, 27) if k not in (0, -21, -7, 7, 21)])

RATE_BITS = {(1, 1, 0, 1): 6, (1, 1, 1, 1): 9, (0, 1, 0, 1): 12, (0, 1, 1, 1): 18,
             (1, 0, 0, 1): 24, (1, 0, 1, 1): 36, (0, 0, 0, 1): 48, (0, 0, 1, 1): 54}
# rate -> (N_BPSC, puncture pattern over mother-code output pairs, N_CBPS, N_DBPS)
RATE = {6: (1, "1/2", 48, 24), 9: (1, "3/4", 48, 36), 12: (2, "1/2", 96, 48), 18: (2, "3/4", 96, 72),
        24: (4, "1/2", 192, 96), 36: (4, "3/4", 192, 144), 48: (6, "2/3", 288, 192), 54: (6, "3/4", 288, 216)}


def scrambler_seq(state, n):
    """x^7 + x^4 + 1; state = list of 7 bits (x1..x7). Returns n output bits."""
    s = list(state)
    out = np.zeros(n, np.uint8)
    for i in range(n):
        b = s[3] ^ s[6]            # x4 xor x7
        out[i] = b
        s = [b] + s[:6]
    return out


# pilot polarity p_0..p_126: scrambler with all-ones state, 1 -> -1, 0 -> +1
PILOT_POL = 1 - 2 * scrambler_seq([1] * 7, 127).astype(float)


def interleave_perm(ncbps, nbpsc):
    s = max(nbpsc // 2, 1)
    k = np.arange(ncbps)
    i = (ncbps // 16) * (k % 16) + k // 16
    j = s * (i // s) + (i + ncbps - (16 * i) // ncbps) % s
    return j                       # coded bit k is transmitted at position j[k]


PERMS = {(r[2], r[0]): interleave_perm(r[2], r[0]) for r in RATE.values()}

# ---------------- Viterbi (vectorised over 64 states) ----------------
G0, G1 = 0b1011011, 0b1111001
PRED = np.zeros((64, 2), int)
PRED_OUT = np.zeros((64, 2, 2), float)       # +-1 expected symbols for (A,B)
for n in range(64):
    b = n >> 5
    for x in range(2):
        s = ((n & 31) << 1) | x
        r = (b << 6) | s
        PRED[n, x] = s
        PRED_OUT[n, x, 0] = 2 * (bin(r & G0).count("1") & 1) - 1
        PRED_OUT[n, x, 1] = 2 * (bin(r & G1).count("1") & 1) - 1


def viterbi(soft, nbits):
    """soft: 2*nbits values (A,B interleaved), >0 favours bit 1, 0 = erasure."""
    pm = np.full(64, -1e18)
    pm[0] = 0.0
    dec = np.zeros((nbits, 64), np.uint8)
    for t in range(nbits):
        ya, yb = soft[2 * t], soft[2 * t + 1]
        m0 = pm[PRED[:, 0]] + ya * PRED_OUT[:, 0, 0] + yb * PRED_OUT[:, 0, 1]
        m1 = pm[PRED[:, 1]] + ya * PRED_OUT[:, 1, 0] + yb * PRED_OUT[:, 1, 1]
        c = m1 > m0
        dec[t] = c
        pm = np.where(c, m1, m0)
        pm -= pm.max()
    s = int(np.argmax(pm))
    bits = np.zeros(nbits, np.uint8)
    for t in range(nbits - 1, -1, -1):
        bits[t] = s >> 5
        s = PRED[s, dec[t, s]]
    return bits


def depuncture(soft, code):
    if code == "1/2":
        return soft
    if code == "3/4":                       # sent A0 B0 A1 B2 per 3 input bits
        n = len(soft) // 4
        out = np.zeros(n * 6)
        q = soft[:n * 4].reshape(n, 4)
        o = out.reshape(n, 6)
        o[:, 0], o[:, 1], o[:, 2], o[:, 5] = q[:, 0], q[:, 1], q[:, 2], q[:, 3]
        return out
    if code == "2/3":                       # sent A0 B0 A1 per 2 input bits
        n = len(soft) // 3
        out = np.zeros(n * 4)
        q = soft[:n * 3].reshape(n, 3)
        o = out.reshape(n, 4)
        o[:, 0], o[:, 1], o[:, 2] = q[:, 0], q[:, 1], q[:, 2]
        return out
    raise ValueError(code)


def demap(y, nbpsc):
    """y: equalised symbols (unit average power constellation). Returns soft bits (n, nbpsc), >0 -> 1."""
    if nbpsc == 1:
        return y.real[:, None]
    if nbpsc == 2:
        z = y * np.sqrt(2)
        return np.stack([z.real, z.imag], 1)
    if nbpsc == 4:
        z = y * np.sqrt(10)
        return np.stack([z.real, 2 - np.abs(z.real), z.imag, 2 - np.abs(z.imag)], 1)
    if nbpsc == 6:
        z = y * np.sqrt(42)
        I, Q = z.real, z.imag
        return np.stack([I, 4 - np.abs(I), 2 - np.abs(np.abs(I) - 4),
                         Q, 4 - np.abs(Q), 2 - np.abs(np.abs(Q) - 4)], 1)
    raise ValueError(nbpsc)


# ---------------- front end ----------------
def selfcorr(x, lag, W):
    prod = (np.conj(x[:-lag]) * x[lag:]).astype(np.complex128)
    cE = np.concatenate([[0.0], np.cumsum(np.abs(x) ** 2)])
    cP = np.concatenate([[0j], np.cumsum(prod)])
    n = np.arange(len(x) - lag - W)
    return np.abs(cP[n + W] - cP[n]) / (np.sqrt((cE[n + W] - cE[n]) * (cE[n + lag + W] - cE[n + lag])) + 1e-12)


def load(path, fs, fc, ft):
    x = np.fromfile(path, dtype=np.complex64).astype(np.complex128)
    x = x * np.exp(-2j * np.pi * (ft - fc) / fs * np.arange(len(x)))
    if abs(fs - 30.72e6) < 1:
        x = resample_poly(x, 125, 192)
    elif abs(fs - 20e6) > 1:
        raise SystemExit("unsupported fs")
    return x


def find_bursts(x):
    M16 = selfcorr(x, 16, 48)
    p = np.abs(x) ** 2
    noise = np.median(p)
    cand = np.where(M16 > 0.8)[0]
    starts, last = [], -10 ** 9
    for c in cand:
        if c - last > 800 and np.mean(p[c:c + 64]) > 8 * noise:
            starts.append(c)
        last = c if c - last <= 800 else c
    return starts


import os as _os
DIAG = _os.environ.get("DIAG", "0") == "1"
DIAG_LEFT = [4]
NOISE = None          # per-subcarrier noise power (64 bins), set in main()
SMOOTH = 0            # half-width of channel-estimate smoothing across subcarriers


def noise_psd(x):
    p = np.abs(x) ** 2
    env = np.convolve(p, np.ones(256) / 256, mode="same")
    quiet = env < 2.0 * np.median(env)
    acc = np.zeros(64)
    n = 0
    for i in range(0, len(x) - 64, 64):
        if quiet[i] and quiet[i + 63]:
            acc += np.abs(np.fft.fft(x[i:i + 64])) ** 2
            n += 1
            if n > 20000:
                break
    return acc / max(n, 1)


def smooth_H(H, hw):
    if hw <= 0:
        return H
    ks = np.arange(-26, 27)
    out = H.copy()
    for k in ks:
        if k == 0:
            continue
        nb = [kk for kk in range(k - hw, k + hw + 1) if -26 <= kk <= 26 and kk != 0]
        out[k % 64] = np.mean(H[np.array(nb) % 64])
    return out


def decode_frame(x, s, back=3):
    a = x[s + 16:s + 144]
    cfo = np.angle(np.sum(np.conj(a[:-16]) * a[16:])) / (2 * np.pi * 16)
    L = min(len(x) - s, 20000)
    seg = x[s:s + L] * np.exp(-2j * np.pi * cfo * np.arange(L))
    c = np.abs(np.correlate(seg[:600], LTF_TD, mode="valid"))
    c2 = c[:-64] + c[64:]
    t1 = 100 + int(np.argmax(c2[100:380]))
    f2 = np.angle(np.sum(np.conj(seg[t1:t1 + 64]) * seg[t1 + 64:t1 + 128])) / (2 * np.pi * 64)
    seg = seg * np.exp(-2j * np.pi * f2 * np.arange(L))
    H = (np.fft.fft(seg[t1 - back:t1 - back + 64]) + np.fft.fft(seg[t1 + 64 - back:t1 + 128 - back])) / 2
    H = H / np.where(LTF_BINS == 0, 1, LTF_BINS)
    H = smooth_H(H, SMOOTH)
    Hs = np.where(np.abs(H) < 1e-9, 1e-9, H)
    h2 = np.abs(H[DATA_SC % 64]) ** 2
    if NOISE is not None:
        h2 = h2 / NOISE[DATA_SC % 64]
    w = h2 / np.mean(h2)
    sig0 = t1 + 128 + 16 - back

    def symbol(n_sym_index, pol):
        st = sig0 + 80 * n_sym_index
        if st + 64 > L:
            return None
        Y = np.fft.fft(seg[st:st + 64])
        E = Y / Hs
        pil = E[PILOT_SC % 64] * PILOT_BASE * pol
        # common phase + linear phase slope (timing drift) from pilots
        ph = np.unwrap(np.angle(pil))
        slope, off = np.polyfit(PILOT_SC, ph, 1, w=np.abs(H[PILOT_SC % 64]))
        k = np.arange(64)
        k = np.where(k >= 32, k - 64, k)
        return E * np.exp(-1j * (off + slope * k))

    E = symbol(0, PILOT_POL[0])
    d = E[DATA_SC % 64]
    soft = (d.real * w)[np.argsort(PERMS[(48, 1)])]       # deinterleave: coded k <- pos j[k]
    soft = (d.real * w)[PERMS[(48, 1)]]
    sb = viterbi(soft, 24)
    rate = RATE_BITS.get(tuple(int(v) for v in sb[0:4]))
    length = int(sum(int(sb[5 + i]) << i for i in range(12)))
    if rate is None or (int(sb[:18].sum()) % 2) or length < 1:
        return None
    nbpsc, code, ncbps, ndbps = RATE[rate]
    nsym = int(np.ceil((16 + 8 * length + 6) / ndbps))
    if sig0 + 80 * (nsym + 1) + 64 > L:
        return None
    perm = PERMS[(ncbps, nbpsc)]
    softs = []
    evms = []
    if DIAG and nbpsc >= 2:
        lv = {2: np.array([-1, 1]) / np.sqrt(2), 4: np.array([-3, -1, 1, 3]) / np.sqrt(10),
              6: np.array([-7, -5, -3, -1, 1, 3, 5, 7]) / np.sqrt(42)}[nbpsc]
        errk = np.zeros(48)
        errn = []
    for n in range(nsym):
        E = symbol(n + 1, PILOT_POL[(n + 1) % 127])
        d = E[DATA_SC % 64]
        if DIAG and nbpsc >= 2:
            qi = lv[np.argmin(np.abs(d.real[:, None] - lv[None, :]), 1)]
            qq = lv[np.argmin(np.abs(d.imag[:, None] - lv[None, :]), 1)]
            e2 = np.abs(d - (qi + 1j * qq)) ** 2
            errk += e2
            errn.append(np.mean(e2[DATA_SC < 0]))
        sbits = demap(d, nbpsc) * w[:, None]          # (48, nbpsc), weighted
        flat = sbits.reshape(-1)                       # transmitted order: subcarrier-major, bit-minor
        softs.append(flat[perm])                       # deinterleave
        if nbpsc == 1:
            evms.append(np.mean(np.abs(np.abs(d.real) - 1) ** 2))
    if DIAG and nbpsc >= 2 and DIAG_LEFT[0] > 0:
        DIAG_LEFT[0] -= 1
        ek = 10 * np.log10(errk / nsym)
        print("  DIAG %dM len %d: decision-directed EVM per data subcarrier (dB):" % (rate, length))
        print("    " + " ".join("%d:%.0f" % (k, v) for k, v in zip(DATA_SC, ek)))
        en = 10 * np.log10(np.array(errn))
        print("    near-half EVM per symbol (dB):", " ".join("%.0f" % v for v in en))
    soft = np.concatenate(softs)
    soft = depuncture(soft, code)
    nbits = nsym * ndbps
    bits = viterbi(soft[:2 * nbits], nbits)
    seed = list(int(b) for b in bits[:7][::-1])        # first 7 SERVICE bits are zero before scrambling
    # state such that output bits reproduce bits[0:7]: run scrambler forwards from unknown state;
    # equivalently s_n = s_{n-7} ^ s_{n-4} with s_0..s_6 = bits[0:7]
    s = np.zeros(nbits, np.uint8)
    s[:7] = bits[:7]
    for i in range(7, nbits):
        s[i] = s[i - 7] ^ s[i - 4]
    data = bits ^ s
    psdu_bits = data[16:16 + 8 * length]
    psdu = np.packbits(psdu_bits.reshape(-1, 8)[:, ::-1]).tobytes()
    fcs_ok = len(psdu) >= 4 and (zlib.crc32(psdu[:-4]) & 0xffffffff) == struct.unpack("<I", psdu[-4:])[0]
    return dict(rate=rate, length=length, psdu=psdu, fcs_ok=fcs_ok, service=data[:16], cfo=(cfo + f2) * 20e3)


def main():
    path, fs, fc, ft = sys.argv[1], float(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4])
    maxf = int(sys.argv[5]) if len(sys.argv) > 5 else 10 ** 9
    outp = sys.argv[6] if len(sys.argv) > 6 else None
    global NOISE, SMOOTH
    x = load(path, fs, fc, ft)
    import os
    SMOOTH = int(os.environ.get("SMOOTH", "0"))
    if os.environ.get("NOISEW", "0") == "1":
        NOISE = noise_psd(x)
        nd = 10 * np.log10(NOISE / NOISE.max())
        print("noise PSD per subcarrier (dB), k=-26..26:",
              " ".join("%d:%.0f" % (k, nd[k % 64]) for k in range(-26, 27)))
    starts = find_bursts(x)
    n_ok = n_dec = 0
    by_rate = {}
    out = open(outp, "wb") if outp else None
    for s in starts[:maxf]:
        try:
            r = decode_frame(x, s)
        except Exception as e:
            r = None
        if r is None:
            continue
        n_dec += 1
        n_ok += r["fcs_ok"]
        k = (r["rate"], r["length"])
        by_rate.setdefault(k, [0, 0])
        by_rate[k][0] += 1
        by_rate[k][1] += r["fcs_ok"]
        if out:
            out.write(struct.pack("<IBBHd", len(r["psdu"]), int(r["fcs_ok"]), r["rate"], 0, s / 20e6))
            out.write(r["psdu"])
        if n_dec <= 12 or (r["fcs_ok"] and n_ok <= 12):
            p = r["psdu"]
            print("  %2dM len %4d FCS %s  fc=%s dur=%s a1=%s a2=%s a3=%s  %s"
                  % (r["rate"], r["length"], "OK " if r["fcs_ok"] else "bad", p[0:2].hex(), p[2:4].hex(),
                     p[4:10].hex(":"), p[10:16].hex(":"), p[16:22].hex(":"), p[24:40].hex()))
    print("%s @%.3f: bursts %d, L-SIG ok %d, FCS ok %d" % (path.split("/")[-1], ft / 1e6, len(starts), n_dec, n_ok))
    for k, v in sorted(by_rate.items(), key=lambda t: -t[1][0])[:12]:
        print("   rate %2d len %4d : %4d frames, %4d FCS ok" % (k[0], k[1], v[0], v[1]))


if __name__ == "__main__":
    main()
