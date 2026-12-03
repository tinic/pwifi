# Monitor emulation (running without the vendor screen)

VEKOOTO VK7Pro / pWiFi cameras are strictly TDMA slaves: they only transmit inside reply windows handed out by their monitor on channel 14 (2484 MHz). With the original vendor screen turned off, a passive listener hears nothing.

`pwifi` includes a built-in **single-adapter TDMA monitor emulator** (`src/emulator.rs`) that stands in for the vendor monitor for **1 to N cameras** simultaneously — achieving **30 fps H.265 with 0 lost units** on a single MT7601U USB WiFi dongle, while unlocking live camera sensor (ISP) controls.

> **Legal note:** Passive monitor mode does not transmit. Monitor emulation **does transmit** control frames on channel 14 (2484 MHz), which is outside the 2.4 GHz licence-exempt band in the US, Canada, and Europe. Check your local radio regulations before enabling it, and always turn the original vendor monitor **off** first so the two do not collide.

---

## Quick setup

### Option A — Auto-learn from the Web UI (recommended)

1. Power on the original vendor monitor and your camera(s) together for a few seconds while `pwifi` is running.
2. `pwifi` passively hears each linked `MR6612` poll and automatically saves `(cam_addr1, pair_id, slot)` into `/var/lib/pwifi/learned.json`.
3. Turn **off** the original vendor monitor.
4. Open **Settings** in the web HUD and enable **Run without vendor screen** for each camera you want `pwifi` to drive.

Enabling monitor emulation also unlocks live **Camera sensor (ISP)** controls in Settings (Brightness, Contrast, Saturation `0..9`, and `50 Hz` anti-flicker / 25 fps vs `60 Hz` / 30 fps) applied directly on the camera sensor over `poll +16`.

### Option B — Via CLI / `/etc/default/pwifi`

1. With the vendor monitor and camera(s) on briefly, discover their identities:

   ```sh
   sudo pwifi listen --seconds 10
   ```

2. Turn off the vendor monitor and add the printed `PWIFI_ARGS` to `/etc/default/pwifi`:

   ```sh
   # Single camera:
   PWIFI_ARGS="--emulate <addr1> --emulate-pair-id <pair_id> --emulate-slot <slot>"

   # Multiple cameras (repeatable):
   PWIFI_ARGS="--emulate <addr1_a>,<pair_a>,<slot_a> --emulate <addr1_b>,<pair_b>,<slot_b>"
   ```

3. Restart the service:

   ```sh
   sudo systemctl restart pwifi
   ```

No `.pcap` capture is required — `pwifi` synthesizes the discovery, search, heard, linked, and CTS templates directly from `(cam_addr1, pair_id, slot)`. (`--emulate-pcap <file.pcap>` remains supported as an optional template override.)

---

## Compatible adapters

Not every channel-14 adapter supports raw packet injection:

| Adapter | Chip (USB ID) | Driver | Ch 14 RX | Injection (`--emulate`) | Notes |
|---|---|---|---|---|---|
| Generic "150 Mbps" USB dongle | MediaTek **MT7601U** (`148f:7601`) | in-kernel `mt7601u` | **Yes** | **Yes** | Recommended; mainline Linux, 0 lost units E2E. |
| Tenda USB WiFi 6 dongle | AICSemi **AIC8800D80** (`2604:0020`) | out-of-tree `aic8800` | Yes (patched) | **No** | Passive receive only. |
| Edimax EW-7811Un | Realtek **RTL8192CU** | in-kernel `rtl8192cu` | **No** | **No** | Kernel refuses channel 14. |

---

## How the emulator works

Every detail below comes from packet captures, the decompiled camera firmware (`0xA005C000`), and live single-dongle measurements (see [protocol.md](protocol.md#emulating-the-monitor) for exact byte offsets):

1. **Reactive handshake (`Search → Heard → Linked`):**
   - On startup (or if all cameras drop), `pwifi` emits a broadcast discovery burst to `01:00:00:00:00:00`.
   - Each camera slot sends 14-copy alternating CCK/OFDM search bursts with reply-window countdowns (`4984 … 800 µs`).
   - When the camera answers with a 96-byte status frame, the slot dwells in `Heard` (`LINK_STATE = 1`, `HEARD = 0`) for 50 ms before entering `Linked` (`LINK_STATE = 3`, `HEARD = 1`). Skipping `Heard` leaves the camera half-linked with no video.
   - If a linked camera goes silent for 2 s, that slot resets to `Search` and automatically re-links when the camera returns.

2. **In-order 2048-unit bitmap + 288-bit SACK:**
   - The camera's transmit scheduler (`FUN_a00b8398`) maintains a 2048-unit ring buffer and locks the encoder if the unacknowledged backlog reaches 801 units.
   - `pwifi` maintains an exact per-camera 2048-unit received bitmap (`Received`), reporting `body +44 = 0x8000 | first_hole`, `body +46 = highest_received`, and the 36-byte SACK bitmap at `body +48..+83` aligned to `first_hole & ~7`.
   - Whenever a packet contains an `'Mend'` ring-wrap marker, trailing units up to unit `0` are marked complete so the cursor advances cleanly across the wrap.

3. **Control-block refresh trigger (`addr2[0]` high nibble):**
   - The camera only re-copies a poll's control block (ACK, SACK, and ISP settings) when the high nibble of `addr2[0]` changes. `pwifi` steps `addr2[0]` by `+0x10` once per linked poll pair (~7.5 ms).
   - `body[0]` is kept as a wrapping `u8` counter and `body[1..4]` as `0x00` so `FUN_a00b5248` never mistakes the counter for an `RF_CMD_*` command and always applies live ISP updates.

4. **Eliminating single-dongle packet loss:**
   - **Unicast CTS `F_TX_NOACK`:** Every injected frame sets `IEEE80211_RADIOTAP_TX_FLAGS = F_TX_NOACK (0x0008)` in the TX radiotap header. Without it, `mac80211` retries every unicast CTS 8× over ~8 ms and jams the camera's reply window.
   - **No stale TX queue buildup:** `SO_SNDBUF` is kept at 8 KB, and each poll waits for the previous poll's mac80211 TX-completion echo (`TIMER_US`) plus a `1 ms` channel-quiet pause before transmitting.

5. **Multi-camera TDMA scheduling:**
   - Incoming camera status and video frames are demuxed by 4-byte `pair_id` into independent slots (separate link state, ACK/SACK bitmaps, counters, echo byte, and ISP controls).
   - TX-echo gating, `1 ms` channel-quiet detection, and a `3.5 ms` inter-slot reply guard are shared across the radio so polling one camera never collides with another camera's video burst.
   - While any camera is `Linked`, offline/searching slots back off to `100 ms` search probes (<7% airtime) so an unplugged camera never degrades active streams.
   - Toggling a camera's emulation on/off or moving ISP sliders updates slots in place (`sync_targets`) without interrupting other linked cameras.

---

## Measured performance (Raspberry Pi 3B+, single MT7601U)

| Metric | Measured result |
|---|---|
| Video stream | `1280×720` H.265 Main @ **30.1 fps** (`~300–900 kbps`) |
| Key frames (IDR) | **100% complete** (`0` incomplete frames) |
| Lost units | **0** |
| Camera PHY rate | **OFDM 36M** (~92%+ of video frames) |
| `pwifi` CPU usage | **~5.2% of 1 core (~1.3% total Pi CPU)** |
| `pwifi` memory (`VmRSS`) | **~3.3 MB** (4 threads, zero busy-spin via `ppoll`) |

---

## Open work

- **Direct over-the-air pairing:** Today a camera must be heard linked to its vendor monitor once (for a few seconds) so `pwifi` can learn its `(cam_addr1, pair_id, slot)`. Reverse-engineering the camera's Pair button handshake (`PAIR_FINISH` / `RF_TX_PAIR_FINISH`) would allow pairing a brand-new camera directly to `pwifi`.
