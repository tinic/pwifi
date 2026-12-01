# The SDR route, and how this was figured out

You do **not** need an SDR to receive the video: a WiFi adapter on channel 14 is enough (see the [README](../README.md)). This page records how the link was identified with an SDR. That may help if your system turns out to be different, and it explains a trap we fell into.

## The short story

1. **Commodity WiFi chips on channel 11 saw only small frames.**
   - Three adapters on channel 11 (BCM43455 with nexmon, RTL8188CUS, MT7601U) saw only the small status frames, never the video.
   - With a driver patched to pass bad-FCS frames, the RTL8188CUS also reported a stream of strong OFDM frames that never decoded. Those were the video frames, but on another channel.
2. **The SDR captures showed 802.11 structure that didn't decode.**
   - An ADALM-Pluto captured raw IQ near channel 11.
   - The bursts had exactly 802.11a/g OFDM timing: 0.8 µs short training symbols, two 3.2 µs long training symbols, then 4 µs data symbols.
   - But the long training field didn't match the 802.11 standard, and the data never formed a clean constellation. That made it look like a proprietary OFDM variant.
3. **The flash dump pointed to channel 14.** It showed the radio is a Beken BK7231N, a standard 802.11b/g/n chip, and contained the log message `change ch to 14`.
4. **The captures were aliased.** Every SDR capture had been tuned 17–22 MHz *below* 2484 MHz. Sampling at 20 Msps folded the channel 14 signal down to around 2464 MHz; at 30.72 Msps it landed at 2453.28 MHz. It looked like a signal "slightly above channel 11", and the folding plus the Pluto's filter edge destroyed half the subcarriers. That alone explains the "proprietary preamble".
5. **Decoding at the alias frequency proved it.** A standard 802.11a/g receiver (`tools/sdr/dec80211.py`) decoded the camera's status frames from an old capture with valid FCS.
6. **A WiFi adapter on channel 14 then received everything,** including the video frames, which turned out to be H.265.

**Lesson:** before concluding that an OFDM signal is proprietary, rule out aliasing. Check that the capture is centred on the real carrier, and that the occupied band fits well inside the sample rate.

## Tools

| Script | Purpose |
|---|---|
| `tools/sdr/pluto_capture.py` | Capture IQ from a Pluto over libiio (`PLUTO_URI=ip:...`) |
| `tools/sdr/lsig.py` | Quick PHY identification: detects bursts and decodes the 802.11a/g SIGNAL field (rate and length), then checks parity and burst duration |
| `tools/sdr/dec80211.py` | Complete 802.11a/g (clause 17) receiver, see below |

The `dec80211.py` receiver runs the full chain: synchronization, channel estimation, pilot tracking, BPSK…64-QAM soft demapping, deinterleaving, depuncturing, Viterbi decoding, descrambling and the CRC-32 FCS check. It writes every decoded frame to a file.

Example, with a capture centred on channel 14:

```sh
python3 tools/sdr/pluto_capture.py 2484e6 20e6 10e6 ch14.cf32
python3 tools/sdr/dec80211.py ch14.cf32 20e6 2484e6 2484e6 200 frames.bin
```

The arguments are: file, sample rate, capture centre frequency, signal carrier frequency (or where its alias lands), the maximum number of frames, and the output file. Run the receiver on a capture of ordinary WiFi first to check your setup. On a Pi or similar the receiver is slow (pure Python/numpy), so keep captures short.
