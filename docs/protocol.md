# The pWiFi air protocol (VEKOOTO VK7Pro)

This document describes the over-the-air protocol used by VEKOOTO VK7Pro (and compatible Mars Semiconductor "pWiFi") wireless backup cameras and monitors. Everything here has been verified across real captures, the decompiled camera application (`V0.33-250220`, loaded at `0xA005C000`), and live operation with `pwifi`'s receiver and monitor emulator (`src/proto.rs`, `src/reasm.rs`, `src/emulator.rs`). Where a field's meaning is still tentative, it is marked explicitly.

All multi-byte numbers are **little-endian**. Unless a table says otherwise, offsets count from the start of the 802.11 **body** (immediately after the 24-byte 802.11 header).

---

## Radio layer: ordinary WiFi

"pWiFi" is Mars Semiconductor's name for this link, but there is nothing proprietary at the PHY/MAC layer:

- **Standard IEEE 802.11b/g frames** with valid CRC-32 FCS. Any Linux WiFi adapter whose driver supports monitor mode on channel 14 can receive them.
- **Channel 14 (2484 MHz).** Channel 14 is only enabled in the `JP` regulatory domain (`iw reg set JP`), which is why ordinary WiFi gear never sees the stream.
- **Why channel 11 sees status frames.** A sniffer on channel 11 (2462 MHz) picks up occasional CCK status frames with matching timestamps — that is adjacent-channel leakage from channel 14's 5.5 Mb/s CCK transmissions, not a separate control channel.
- **No beacons, no association, no encryption.** The camera and monitor exchange raw frames addressed directly to each other.
- **Rates.** Video and filler use 802.11g OFDM (typically 36 Mb/s, adapting down to 24/18/12/6 Mb/s or 5.5 Mb/s CCK under poor link quality). Status/poll frames go out as pairs: one copy at 5.5 Mb/s CCK and one at 6 Mb/s OFDM.

The camera's radio is a **Beken BK7231N** (rebadged Mars `MR7917A`) and stamps **`BK7231`** in `addr3` of every frame. The monitor stamps **`MR6612`** in `addr3`. Those two 6-byte ASCII tags are the quickest way to confirm compatible hardware.

---

## Frames on channel 14

Typical frame mix with one camera linked and streaming at 30 fps:

| Frame | 802.11 Frame Control (`[0..2]`) | Length (excl. FCS) | PHY Rate | Rate |
|---|---|---|---|---|
| Camera status | Data (`08 00`) | 96 B (72 B body) | 5.5M CCK + 6M OFDM | ~130/s each |
| Monitor poll / ACK | Mgmt Auth (`b0 00`) | 148 B (124 B body) | 5.5M CCK + 6M OFDM | ~130/s each |
| Monitor CTS | Control CTS (`c4 00`) | 10 B | 1M DSSS | ~130–200/s |
| Camera filler | Data (`08 00`) | 552 B (528 B body) | OFDM (18–36M) | ~210/s |
| **Camera video** | Data (`08 00`) | 552 / 1064 / 1576 B | OFDM (18–36M) | ~30–60/s |

### 802.11 header addressing (24 bytes)

| Frame offset | Field | Meaning |
|---|---|---|
| `0..2` | Frame Control | `08 00` (camera data), `b0 00` (monitor poll), `c4 00` (monitor CTS) |
| `2..4` | Duration | `0x013a` (CCK poll), `0x003c` (OFDM poll), `354` µs (CTS) |
| `4..10` | `addr1` | Destination: monitor's 6-byte ID in camera frames; per-camera ID in monitor polls (or `01:00:00:00:00:00` in broadcast discovery); `cam_addr1` with bit 0 cleared in CTS |
| `10..16` | `addr2` | `[seq][role] PP PP PP PP` (see below) |
| `16..22` | `addr3` | ASCII `BK7231` (`42 4b 37 32 33 31`) from camera, or `MR6612` (`4d 52 36 36 31 32`) from monitor |
| `22..24` | Seq Ctrl | `00 00` |

Breakdown of `addr2`:
- **`addr2[0]` (`seq`):** sequence counter in the high nibble (`0x00, 0x10, …, 0xf0`). On monitor polls, stepping this high nibble is what triggers the camera to re-copy the poll's control block (see [Emulating the monitor](#emulating-the-monitor)).
- **`addr2[1]` (`role`):** `0x30` = filler, `0x50` = video, `0x90` = camera status, `0xa0` = monitor poll.
- **`addr2[2..6]` (`PP PP PP PP`):** 4-byte **pair ID** uniquely identifying each camera/monitor pairing (`00 00 00 00` in broadcast discovery).

The 802.11 hardware retry bit is never set; all recovery is handled at the application ring-buffer layer.

---

## Video packets

A video packet is a camera Data frame (`frame[0] == 0x08`, `addr3 == "BK7231"`) of at least 552 bytes whose body has `c0 c0` at offset `+8`. Frames with `c0 00` at `+8` are filler and carry no video.

### Transport header (16 bytes, body offset 0)

| Offset | Size | Meaning |
|---|---|---|
| `+0` | u16 | **First unit number** (`& 0x07ff`) of the 512-byte units in this packet. Wraps at 2048. |
| `+2` | 2 B | Always `69 72` (`"ir"`) |
| `+4` | u16 | Last unit number in this packet (original transmissions) |
| `+6` | u16 | Unit number just past the end of the current burst |
| `+8` | 2 B | Packet kind: `c0 c0` = video, `c0 00` = filler |
| `+10` | u16 | Burst countdown (tentative; decreases through a burst) |
| `+12` | u16 | `0xffff` on original transmissions; small number on retransmissions |
| `+14` | u16 | Unknown |

Immediately following the 16-byte header are **1, 2, or 3 whole 512-byte units** (body length `528`, `1040`, or `1552` bytes). Units live in a **2048-unit circular ring buffer** (`1 MiB` total, 1024-unit forward acceptance window). Always order units by their ring index, not arrival time, because retransmissions arrive out of order.

### `rdhM` blocks (body offset 16, then every block boundary)

Inside the 512-byte unit stream, data is wrapped in blocks aligned to 512-byte unit boundaries. Each block occupies `ceil((16 + length) / 512)` units. Small frames (such as VPS, SPS, and PPS) each get their own unit; large frames (such as IDRs) span many consecutive units and multiple packets.

| Offset in block | Size | Meaning |
|---|---|---|
| `+0` | 4 B | `72 64 68 4d` (`"rdhM"`, little-endian `'Mhdr'`) |
| `+4` | u16 | Payload length in bytes (`n`) |
| `+6` | u16 | Block counter |
| `+8` | u32 | Timestamp |
| `+12` | 4 B | Unwritten stale memory (ignore — not a checksum) |
| `+16` | `n` B | Payload |

**A packet does not always start on a block boundary.** When a block spans multiple packets or a retransmission sends a subset of units, a packet can start mid-block (no `rdhM` at body `+16`) and begin a new `rdhM` block at body `+528` or `+1040`. `pwifi` (`src/reasm.rs`) therefore reassembles at the **512-byte unit level** first — matching the camera's 2048-unit ring and the monitor's bitmap — and parses block markers across the contiguous stream of units.

Two additional 4-byte markers can appear at unit boundaries:

- **`64 6e 65 4d` (`"dneM"` / `'Mend'`):** End-of-ring wrap marker. When fewer than 3 units remain before unit 2048, the camera writes `"dneM"` at unit offsets `+0` and `+8` and wraps the next `"rdhM"` block directly to unit `0`. Any trailing units in the same packet after `"dneM"` are stale memory. Both the reassembler and the monitor emulator's ACK bitmap must treat the skipped tail up to unit `0` as complete so frames crossing the ring wrap are not falsely flagged as lost.
- **`70 6d 6a 4d` (`"pmjM"` / `'Mjmp'`):** Alignment padding marker; skip to the next 512-byte unit.

### Frame header (first 16 bytes of the first block of each video frame)

| Offset | Size | Meaning |
|---|---|---|
| `+0` | 4 B | `cc 99 66 33` = P-frame / parameter set, `cc 99 66 44` = key frame (IDR) |
| `+4` | u8 | Flags (`0`) |
| `+5` | u24 | Total H.265 payload size in bytes across all blocks of this frame |
| `+8` | u32 | Frame timestamp in µs (~33,333 µs/frame at 30 fps, ~40,000 µs/frame at 25 fps) |
| `+12` | u32 | Frame counter |

The payload immediately after this 16-byte header is raw **Annex-B H.265** (starting with `00 00 00 01`). Subsequent `rdhM` blocks continue the payload until `size` bytes are collected.

### Video stream format

- **Codec:** H.265 / HEVC Main profile, `1280×720` (Fullhan "HHE" hardware encoder).
- **Frame rate:** **30 fps** in 60 Hz mode (default) or **25 fps** when 50 Hz anti-flicker is enabled in poll body `+16` bit 14.
- **GOP length:** One IDR key frame roughly every **15–18 seconds** (~450–540 frames); all intermediate frames are P-frames.
- **Parameter sets:** VPS, SPS, and PPS arrive as three small separate frames immediately before every IDR.
- **Bitrate:** Typically ~60–100 KB per IDR (~150–400 units) and ~200–600 B per P-frame on a static scene (~300–900 kbps average).

Because every P-frame depends on the preceding frame, a single lost unit breaks decoding until the next IDR. `pwifi`'s web server caches the entire current GOP in RAM so newly connected browsers start playback in `<1 s` instead of waiting up to 18 s for the next IDR.

### Retransmissions

The monitor drives reliability in every linked poll frame using:
- **Cumulative ACK cursor (`body +44`):** `0x8000 | cursor` (first missing unit in the 2048-unit ring).
- **Highest received unit (`body +46`):** highest unit received within the forward window (`cursor - 1` when contiguous).
- **288-bit selective-ACK bitmap (`body +48..+83`):** byte-aligned to `cursor & ~7`; a set bit tells the camera's transmit scheduler (`FUN_a00b8398`) to skip that unit and resend only actual holes.

Retransmitted packets reuse the same unit numbers. On rare occasions a resent unit with a valid 802.11 FCS has differed by a few bytes from an earlier copy (corruption upstream of the radio), so **when the same unit arrives twice, always keep the newest copy** (`src/reasm.rs` does this).

### What a listener loses (measured)

In **passive listening mode** (vendor monitor running the link, Pi only sniffing), the camera only retransmits units that the *vendor monitor* missed — anything the monitor got but our dongle missed is never sent again. Measured over 180 s a few metres from the camera:

| Passive sniffer setup | Units lost | Key frames complete / incomplete | P-frames complete / incomplete |
|---|---:|---:|---:|
| MT7601U alone | 324 | 4 / 9 | 5184 / 2 |
| AIC8800D80 alone | 975 | 0 / 10 | 4769 / 5 |
| Both merged | 60 | 9 / 4 | 5387 / 2 |

Key takeaways:
- **Losses hit IDRs hardest** because an IDR spans hundreds of back-to-back 512-byte units; losing any single unit breaks the whole GOP until the next IDR.
- **Retransmissions arrive fast (<16 ms):** increasing the reassembler hold timeout past ~0.25 s does not recover additional units.
- **Active monitor emulation eliminates this gap:** when `pwifi` runs the link directly on a single MT7601U dongle (`--emulate` or **Run without vendor screen** in Settings), the camera retransmits anything *our* dongle misses, giving **0 lost units and 100% complete IDRs** at 30 fps.

---

## Camera status frames (96 bytes)

Every camera status frame is an 802.11 Data frame (`08 00`), 96 bytes (72-byte body), `addr2[1] == 0x90`, `addr3 == "BK7231"`. The camera builds the entire body in one firmware function (`FUN_a00b7798`).

| Body offset | Size | Meaning |
|---|---|---|
| `+2` | u8 | **Solar flag (`SUN`):** `1` while the solar panel reports sun / charging, `0` otherwise |
| `+4` | u32 | Echo of the monitor's down-counter (`poll +32`) |
| `+13` | u8 | **Transmit PHY rate index** (`0..11`, table below); normally `9` (`OFDM 36M`) |
| `+14..+15` | 2 B | Link handshake state: `01 00` (heard) → `03 01` (syncing) → `03 03` (linked) |
| `+48..+51` | 4 B | Magic `78 56 34 12` (`0x12345678`) |
| `+53` | u8 | Status sequence/echo byte — the monitor echoes this back in `poll +41` |
| `+54..+57` | u32 | **Uptime in µs** since camera power-on (wraps every ~71.6 min); backwards jump outside the wrap indicates a camera reboot |
| `+58..+70` | 13 B | **Firmware version**, NUL-padded ASCII (e.g. `V0.33-250220`) |
| `+71` | u8 | **Battery level (`BAT_LV`):** `0` (critical/low) … `3` (full/external power); `0xff` until initialized |

**Battery thresholds (`FUN_a00b5530`, with hysteresis):** the camera maps its internal ADC reading to 4 discrete levels (the raw ADC value is never transmitted): `≥1280` → `3`, `1200..1279` → `2`, `1165..1199` → `1`, `1135..1164` → `0`, `<1135` → `0` plus a low-battery shutdown timer. Live long-duration runs confirm this field steps down on air as the battery discharges (e.g. `2 → 1`).

**Transmit PHY rate table (`+13`):**

| Index | Rate | | Index | Rate |
|---|---|---|---|---|
| `0` | DSSS 1M | | `6` | OFDM 12M |
| `1` | DSSS 2M | | `7` | OFDM 18M |
| `2` | CCK 5.5M | | `8` | OFDM 24M |
| `3` | CCK 11M | | `9` | OFDM 36M |
| `4` | OFDM 6M | | `10` | OFDM 48M |
| `5` | OFDM 9M | | `11` | OFDM 54M |

This reflects the camera's own rate adaptation. On a healthy link it sits at `9` (`OFDM 36M`) and falls back through `8/7/6` down to `2` (`CCK 5.5M`) under heavy loss or stale ACKs.

---

## Link setup and keep-alive

The monitor is the TDMA master; **the camera is strictly a slave and never transmits on its own.** It only transmits inside reply windows granted by the monitor's polls:
- When the monitor stops polling, the camera goes silent within ~2 s and stays silent.
- When polling resumes, the camera normally answers within `0.1–0.3 s`.

### Handshake sequence

1. **Broadcast discovery (power-on):** The monitor sends a short burst (~50 ms) of polls to `addr1 = 01:00:00:00:00:00` with pair ID `00000000` and slot `0xc0`.
2. **Slot search (`LINK_STATE = 0`):** The monitor polls each paired camera slot (`0xc0..0xc3`, up to 4 cameras) using a **14-copy search burst** (7 alternating CCK/OFDM pairs). Each copy carries the decreasing microsecond countdown until the reply window (`4984, 5072, 4625, 4360, …, 1065, 800 µs`) so a camera that catches any copy knows exactly when to answer.
3. **Heard (`LINK_STATE = 1`, `HEARD = 0`):** As soon as the camera answers with a 96-byte status frame, the monitor switches that slot to `LINK_STATE = 1` for ~50 ms. Skipping this intermediate state leaves the camera half-linked (`00 03`) with no video.
4. **Linked (`LINK_STATE = 3`, `HEARD = 1`):** The monitor switches to fast **2-copy poll pairs** (`712 µs` CCK + `800 µs` OFDM) followed by a unicast **CTS** (`duration = 354 µs`). On entering state `3`, the camera calls `FH_VENC_RequestIDR` and begins streaming H.265 video.

---

## Monitor poll frames (148 bytes)

Every monitor poll is an 802.11 Management subtype 11 frame (`b0 00`), 148 bytes (24-byte header + 124-byte body), `addr2[1] == 0xa0`, `addr3 == "MR6612"`.

| Body offset | Size | Meaning | Searching | Linked |
|---|---|---|---|---|
| `+0` | u8 | Per-slot poll counter (`0..255`, wraps) | `01` … | continues |
| `+1` | u8 | **RF command code** (`0x00` during normal polling — **must be `0`** or `FUN_a00b5248` skips ISP updates) | `00` | `00` |
| `+2` | u8 | RF command sequence (`0x00` during normal polling) | `00` | `00` |
| `+3` | u8 | Reserved (`0x00`) | `00` | `00` |
| `+4` | u8 | Slot byte: `0xc0 \| slot` (`0xc0`…`0xc3` for slots 0…3) | `c0`…`c3` | `c0`…`c3` |
| `+5` | u8 | Heard/linked flag (`0` searching/heard, `1` linked) | `00` | `01` |
| `+6` | u16 | Unknown constant (`0x0000` in discovery, `0x0ffe` in slot polls) | `fe 0f` | `fe 0f` |
| `+8` | u16 | Unknown (`0x0000` searching, `0x1000` linked) | `00 00` | `00 10` |
| `+10` | u16 | Reply-window countdown in µs | `4984 … 800` | `712` / `800` |
| `+12` | 4 B | Zero | `00 00 00 00` | `00 00 00 00` |
| `+16` | u32 | **Image control** (ISP settings + 50/60 Hz, see below) | `55 05 00 00` | `55 55 00 00` (60 Hz) / `55 15 00 00` (50 Hz) |
| `+20` | u32 | Monotonic microsecond timer | runs | runs |
| `+24` | 4 B | Fixed bytes (`0d 00 [flags] 50`); byte `+26` bit `0x20` enables ~1 s periodic IDR requests | `0d 00 00 50` | `0d 00 00 50` |
| `+28` | u8 | **Link state:** `0` = searching, `1` = heard, `3` = linked | `00` / `01` | `03` |
| `+30` | u8 | Link flags (`0x0d` searching/heard, `0x8d` linked) | `0d` | `8d` |
| `+32` | u32 | Down-counter (echoed by camera in status `+4`) | runs | runs |
| `+36` | 2×u16 | Video height (`720` = `d0 02`) and width (`1280` = `00 05`) | `d0 02 00 05` | `d0 02 00 05` |
| `+40` | u8 | `0xff` | `ff` | `ff` |
| `+41` | u8 | **Camera status echo:** echoes camera status `body +53` | echoes | echoes |
| `+42..+43` | 2 B | `0a ff` (`00 ff` in broadcast discovery) | `0a ff` | `0a ff` |
| `+44` | u16 | **Cumulative ACK cursor:** `0x8000 \| cursor` (first missing unit, `0..2047`) | `00 80` | `0x8000 \| cur` |
| `+46` | u16 | **Highest unit received** (`0..2047`; equals `(cursor - 1) & 0x7ff` with no holes) | `00 00` | `highest` |
| `+48..+83` | 36 B | **288-bit selective-ACK (SACK) bitmap**, aligned to `cursor & ~7`; bit `k` set = unit `(cursor & ~7) + k` received | zeros | bitmap |

> **Firmware copy note:** In `FUN_a00b4cc0`, the camera copies `0x154` bytes from the BK7231 RX descriptor into its control struct at `+0x37c` (`block_offset = body_offset + 8`). The air frame only supplies the leading 124 body bytes, which covers every active field. Crucially, the camera **only re-copies this block when `addr2[0]`'s high nibble changes**.

### Image control (poll body `+16`)

The camera reads `body +16` roughly once per second in `FUN_a00b5248` (provided `body[1] == 0x00`) and applies it live to the GC2053 sensor / ISP (`mars_SetBrightness`, `mars_SetContrast`, `mars_SetSaturation`, `mars_SetMirrorAndflip`, `FUN_a00bd6ec` / `smars_Hz_50_EN`):

| Bits | Meaning | Status |
|---|---|---|
| `0..3` | **Brightness**, `0..9` (`5` = neutral) | Confirmed live |
| `4..7` | **Contrast**, `0..9` (`5` = neutral) | Confirmed live |
| `8..11` | **Saturation**, `0..9` (`5` = neutral) | Confirmed live |
| `12` | **Horizontal mirror / linked bit** (`1` default when linked) | Confirmed in firmware & captures |
| `13` | **Vertical flip** (`mars_SetMirrorAndflip`) | Confirmed in firmware |
| `14` | **Sensor anti-flicker / frame rate** (`FUN_a00bd6ec`): **`1` = 60 Hz (30 fps)**, **`0` = 50 Hz (25 fps)** | Confirmed live |
| `15` | Unknown flag | Tentative |
| `24..31` | Secondary control nibbles (hue/EV-style) | Tentative |

Values `0..9` are mapped around midpoint `5`; values `> 9` are rejected by the firmware.

In `pwifi`:
- **Passive mode:** `pwifi` decodes the vendor monitor's live `+16` settings read-only into `/api/status` and `pwifi listen`, and provides display-only CSS brightness/contrast/mirror/flip controls in the HUD.
- **Emulation mode:** `pwifi` writes Brightness, Contrast, Saturation (`0..9`), and 50/60 Hz directly into `poll +16`, changing the actual camera sensor/ISP output (~1 s latency) across live view, recordings, and RTSP.

### RF command set (poll body `+1`)

When `body[1]` is non-zero and changes, `FUN_a00b5248` returns early (skipping all ISP updates) and dispatches a command to the radio/system:

| Code | Firmware name | Purpose |
|---|---|---|
| `1` | `RF_CMD_RATE_CONTROL` | Set PHY rate |
| `2` | `RF_CMD_MCS_CONTROL` | Set MCS |
| `4` | `RF_CMD_SYS_UPGRADE` | System upgrade |
| `5` | `RF_CMD_SYS_REBOOT` | Reboot camera |
| `6` | `RF_CMD_SYS_GETINFO` | Request system info |
| `8` | `RF_CMD_CHK_FW_MD5` | Verify OTA firmware MD5 |
| `9` | `RF_CMD_UPDATE_FW` | Push signed OTA firmware (`TX FW ver/size/sign/md5`) |

During normal polling `body[1..4]` must remain `00 00 00`. Writing a 32-bit poll counter across `body[0..4]` causes `body[1]` to become non-zero after 255 polls (~2 s) and silently breaks all live ISP updates.

---

## Emulating the monitor

`pwifi` includes a production single-adapter TDMA monitor emulator (`src/emulator.rs`) supporting **1 to N cameras** simultaneously without the original screen. See [monitor-emulation.md](monitor-emulation.md) for the full reverse-engineering log and measurements.

The requirements that make single-dongle emulation achieve **0 lost units at 30 fps**:

1. **`F_TX_NOACK` on injected frames:** The unicast CTS frame (`cam_addr1[0] & ~1`) never receives an 802.11 ACK. Without `IEEE80211_RADIOTAP_TX_FLAGS = F_TX_NOACK (0x0008)` in the transmit radiotap header, `mac80211`/`mt7601u` retries every CTS 8× over ~8 ms, jamming the camera's reply window.
2. **TX-completion echo + channel-quiet gating:** Keep `SO_SNDBUF` small (8 KB) and do not inject the next poll until (a) the previous poll's mac80211 TX-completion echo (`TIMER_US`) has returned and (b) channel 14 has been quiet for `1 ms` since the last camera frame. Otherwise polls pile up in the kernel TX queue with stale ACKs and trap the camera in a 5.5 Mb/s CCK retransmission loop.
3. **Exact per-poll cadence & fields:**
   - Send the `712 µs` copy at 5.5 Mb/s CCK (`duration = 0x013a`), wait `550 µs`, send the `800 µs` copy at 6 Mb/s OFDM (`duration = 0x003c`), wait `400 µs`, then send the CTS (`duration = 354 µs`).
   - Step `addr2[0]`'s high nibble by `+0x10` once per linked poll pair so the camera re-copies the fresh ACK/SACK and ISP settings every cycle.
   - Maintain a strict 2048-unit in-order bitmap (`+44 = 0x8000 | cursor`, `+46 = highest`, `+48..+83 = SACK`).
   - Keep `body[0]` as a wrapping `u8` counter and `body[1..4] = 0`.
4. **Multi-camera TDMA scheduling:**
   - Demux incoming status and video frames by 4-byte `pair_id` into independent per-camera slots (each with its own link state, ACK/SACK bitmap, counter, sequence nibble, echo byte, and ISP settings).
   - Share TX-echo gating, `1 ms` channel-quiet detection, and a `3.5 ms` inter-slot reply guard across the radio so polling Camera B never collides with Camera A's reply burst.
   - Back off offline/searching slots to `100 ms` probe intervals while another camera is actively linked so an unplugged camera uses <7% airtime and never starves live video.

---

## Other firmware internals (not on the air)

The decompiled camera firmware (`0xA005C000`) also documents behavior that stays internal to the device (UART console only) or occurs only during pairing/factory modes:

- **Over-the-air pairing (`PAIR_FINISH`, `RF_TX_PAIR_FINISH`):** The camera's Pair button enters a pairing handshake where camera and monitor exchange MACs and a 4-byte pair ID, which is saved in SPI flash (`0x1f0000`, see [hardware.md](hardware.md)). `pwifi` currently learns existing pairs passively from the vendor monitor; direct pairing without the vendor monitor is open work.
- **Transmit flow control & watchdogs (`FUN_a00b8398`):**
  - Each poll cycle transmits up to 65 units (~30 KB) of unacknowledged data.
  - If the in-flight backlog `(tx_head - ack + 1) & 0x7ff` reaches **≥ 801 units**, the camera locks the buffer (`Buff deep %d lock`) and pauses the ISP; staying locked **> 3 s** triggers a buffer reset (`buffer need reset`), while draining below 200 unlocks and forces an IDR.
  - **10 s no-FPS watchdog:** if the encoder stops producing frames for 10 s, the camera reboots itself (`NO FPS over 10 sec timeout! reboot`) — observable passively via the `uptime_us` counter resetting in camera status `+54..+57`.
- **Factory / debug-only logs:** FCC test mode (`FCC test mode , Change CH to %d`), radio PER/MCS console summaries, encoder per-frame QP/PSNR, ISP gain/gamma/WDR/MIPI lane errors, and VPU/JPEG/BGM/NNA accelerator counters are printed only on the camera's internal UART and are never transmitted on air.
