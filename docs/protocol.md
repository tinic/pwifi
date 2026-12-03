# The pWiFi air protocol (VEKOOTO VK7Pro)

This is what the camera and monitor send over the air, as far as we have worked it out. Everything here was read from real captures. Where a field's meaning is a guess, it says so.

All multi-byte numbers are little-endian. Offsets in the tables count from the start of the 802.11 frame *body* (after the 24-byte 802.11 header) unless a table says otherwise.

## Radio layer: ordinary WiFi

"pWiFi" is the name Mars Semiconductor uses for this link. Despite the name, there is nothing proprietary at the radio level:

- **Standard IEEE 802.11b/g frames.** Any WiFi chip in monitor mode can receive them, if it can tune to the right channel.
- **Video is on channel 14 (2484 MHz).** Channel 14 is legal only in Japan, so most WiFi gear never listens there. That is probably the main reason nobody had looked at this before.
- **Everything is on channel 14.** A dongle on channel 11 (2462 MHz) also picks up the status frames, but these are the channel-14 CCK transmissions leaking into the neighbouring channel. They have the same timestamps, and only the CCK copy shows up.
- **No beacons, no association, no encryption.** The two devices just send data frames to each other's address.
- **Rates.** Video uses OFDM at 18, 24 and 36 Mb/s. Status frames go out twice, once as CCK at 5.5 Mb/s and once as OFDM at 6 Mb/s.

The camera's radio is a Beken BK7231N (marked "MR7917A"). It identifies itself in every frame: **addr3 is the ASCII text `BK7231`**. The monitor's frames carry `MR6612` in the same place. Look for those two strings first if you think you have the same hardware.

## Frames you will see on channel 14

Rates measured over 15 seconds with one camera paired and streaming:

| What | 802.11 type | Length (incl. header, no FCS) | Rate | Per second |
|---|---|---|---|---|
| Camera status | Data (`08 00`) | 96 | 5.5 CCK + 6 OFDM | ~130 each |
| Monitor status / ACK | Mgmt subtype 11 (`b0 00`) | 148 | 5.5 CCK + 6 OFDM | ~130 each |
| Clear-to-send from the monitor | Control (CTS) | 10 | 1 | ~200 |
| Filler | Data | 552 | 18/24/36 | ~210 |
| **Video** | Data | 552, 1064 or 1576 | 18/24/36 | ~30–60 |

Addresses (we've replaced the actual IDs with placeholders here):

- **addr1:** the destination ID.
  - In camera frames, it is the monitor's 6-byte ID, which also appears in the camera's flash, in the pairing record.
  - In monitor frames, it is a per-camera ID (see "Link setup and keep-alive").
- **addr2:** `[n][role] PP PP PP PP`, where:
  - `n` is a small counter in the top nibble;
  - `role` is `30` for filler, `50` for video and `90` for camera status frames, and `a0` for the monitor's own frames;
  - `PP PP PP PP` is a 4-byte pair ID shared by the camera and monitor. In the monitor's broadcast discovery frames it is zero.
- **addr3:** `BK7231` (camera) or `MR6612` (monitor).

The 802.11 retry bit is never set. Lost data is resent at the application level; see "Retransmissions" below.

## Video packets

A video packet is a Data frame from the camera (`addr3 = BK7231`) whose body is at least 512 bytes and has `c0 c0` at body offset 8. If those bytes are `c0 00` instead, the frame is filler: it holds copies of status records and no video.

### Transport header (16 bytes, body offset 0)

| Offset | Size | Meaning |
|---|---|---|
| 0 | u16 | **Unit number** of the first 512-byte unit in this packet. Wraps at 2048. |
| 2 | 2 | Always `69 72` ("ir") |
| 4 | u16 | Last unit number in this packet (in original transmissions) |
| 6 | u16 | Unit number just after the end of the current burst |
| 8 | 2 | `c0 c0` = video, `c0 00` = filler |
| 10 | u16 | Unknown (decreases through a burst) |
| 12 | u16 | `ff ff` in original transmissions, a small number in retransmissions |
| 14 | u16 | Unknown |

The rest of the body is a whole number of **512-byte units**, which is why the body is 528, 1040 or 1552 bytes (16 + 1, 2 or 3 × 512). The unit number is the stream position. Order packets by it, not by arrival time, because retransmissions arrive late.

### `rdhM` blocks (body offset 16, then every block boundary)

Each block starts with a 16-byte header and occupies `ceil((16 + length) / 512)` units. A packet holds one or more blocks. A large block can span all 3 units of a packet, while small frames such as VPS/SPS/PPS each get their own unit in the same packet.

| Offset in block | Size | Meaning |
|---|---|---|
| 0 | 4 | `72 64 68 4d`, i.e. the 32-bit value `'Mhdr'` |
| 4 | u16 | Payload length in bytes |
| 6 | u16 | Block counter |
| 8 | u32 | Timestamp |
| 12 | 4 | Not written by the packetizer; ignore (it is stale memory, not a checksum) |
| 16 | n | Payload |

The camera firmware builds these blocks in a ring buffer. The function is at offset `0x560d8` of the decompressed app (see [hardware.md](hardware.md)): it writes the magic, length, counter and timestamp, then copies the optional 16-byte frame header followed by the data.

**A packet does not always begin a block.** When a block is larger than the packet or a retransmission sends a subset of units, a packet can start in the middle of a block (no `rdhM` at body +16) and then begin a new `rdhM` block at body +528 or +1040. `pwifi` (`src/reasm.rs`) therefore reassembles at the **512-byte unit level** first (matching the camera's 2048-unit ring buffer and the monitor's own per-unit bitmap), and parses `rdhM` / `dneM` / `pmjM` across the contiguous stream of units.

Two other 4-byte markers can appear at a unit boundary in the ring buffer:

- **`64 6e 65 4d` (`'Mend'`):** end-of-ring-buffer wrap marker. When fewer than 3 units (1536 bytes) remain before unit 2048, the camera writes `'Mend'` at offsets 0 and 8 and wraps the next `'Mhdr'` block directly to unit 0. Any remaining units in the same packet after `'Mend'` are stale memory. A receiver must advance directly to unit 0 rather than treating those tail units as lost, or multi-block frames crossing the wrap will be falsely marked broken.
- **`70 6d 6a 4d` (`'Mjmp'`):** 512-byte alignment padding marker (skips to the next unit boundary).

### Frame header (first 16 bytes of the first block of each video frame)

| Offset | Size | Meaning |
|---|---|---|
| 0 | 4 | `cc 99 66 33` = ordinary frame, `cc 99 66 44` = key frame (IDR) |
| 4 | u8 | Flags (always 0 so far) |
| 5 | u24 | Frame size in bytes (the H.265 data that follows, across all blocks) |
| 8 | u32 | Timestamp in µs (steps by ~33,333 per frame, so 30 fps) |
| 12 | u32 | Frame counter |

After the header comes the frame's **H.265 data in Annex-B format** (it starts with `00 00 00 01`). Following blocks carry the rest of the frame until `size` bytes have been collected.

### The video itself

- **H.265 / HEVC Main profile, 1280×720, 30 fps.** The encoder is the Fullhan "HHE" core in the camera SoC.
- **One key frame (IDR) roughly every 15 seconds.** All other frames are P-frames, each referring to the previous one.
- **Parameter sets** (VPS, SPS, PPS) are sent as three tiny separate "frames" right before every IDR. A decoder can start at any VPS.
- **Bitrate** is roughly 70 kB per IDR plus 200–500 bytes per P-frame for a static scene, so well under 1 Mbit/s.

Because each P-frame depends on the one before it, **one lost frame damages everything until the next IDR**. A decoder that conceals errors shows a grey picture with moving outlines. ffmpeg does this with `-flags2 +showall`; without that flag it drops the frames altogether.

### Retransmissions

The monitor acknowledges what it receives in its 148-byte status frames (its acknowledgement counters appear to be the two u16 values at body offset 0x2c). The camera resends missing units in new packets that use the same unit number.

We saw a resent unit whose payload differed from the first copy in 3 bytes, even though both copies had a valid 802.11 FCS. So the first copy can be corrupt before it ever reaches the radio. **When the same unit arrives twice, keep the newest copy.** `pwifi` (`src/reasm.rs`) does this.

### What a listener loses (measured)

We captured 180 s on two dongles at the same time, a few metres from the camera:
- an MT7601U and an AIC8800D80;
- one camera, one monitor, mostly still scene;
- each capture fed separately, and both merged by timestamp, through the same reassembler the Pi uses.

| Input | Units lost | Key frames (IDR) complete / incomplete | P-frames complete / incomplete |
|---|---|---|---|
| MT7601U alone | 324 | 4 / 9 | 5184 / 2 |
| AIC8800D80 alone | 975 | 0 / 10 | 4769 / 5 |
| Both merged | 60 | 9 / 4 | 5387 / 2 |

What this shows:
- **Losses hit key frames much more than other frames.**
  - A key frame spans tens of 512-byte units sent back to back, and losing any one of them breaks it.
  - Even with two dongles merged, about a third of key frames came out incomplete.
  - Every frame up to the next key frame depends on that one, so this is the main cause of long grey periods, up to 30 s.
- **Waiting longer for resent units recovers nothing.** Results were identical with hold windows of 0.1, 0.4 and 1.0 s. When the camera does resend a unit, the copy arrives within 16 ms.
- **A single listener rarely sees a resend:** 28 units in 180 s on the MT7601U.
  - Resends go out only for what the *monitor* missed. A unit the monitor got but we didn't is never sent again.
  - So a second or better-placed dongle is the main lever for a listener.
- **The same packet heard twice is not a resend.** With two dongles, each packet arrives twice; counters must not take those duplicates for resends.

Ideas not yet tested:
- decode the part of a broken key frame before the gap instead of dropping it whole;
- combine damaged (bad-FCS) copies of the same packet from two dongles;
- check whether key frames are sent at a faster, more fragile rate.

## Link setup and keep-alive

The monitor runs the link; the camera only answers. Read from captures in which the monitor was power-cycled several times while the camera stayed on.

**The camera never transmits on its own.** It sends only in reply windows that the monitor hands out.
- When the monitor goes quiet, the camera falls silent at once and stays silent: it does not search or beacon.
- When the monitor comes back, the camera answers within 0.1–0.3 s in most power-ons (4 s in one).
- Without the original monitor, a pure listener receives nothing.

**Power-on:**
1. In two of the three power-ons, for about 50 ms the monitor first sends status frames to the broadcast-style address `01:00:00:00:00:00`, with no pair ID in addr2.
2. It then polls its **four camera slots** round-robin, one slot every 14 ms (a 56 ms cycle). The VK7Pro supports up to four cameras. Each slot has its own addr1 and pair ID from the pairing data. Slots without a camera are polled anyway.
3. A camera answers in its slot. Both sides then step a link-state byte from "nothing" to "heard you" to "linked", and video starts.

**Monitor status fields** used for this (body offsets):

| Offset | Meaning |
|---|---|
| +0 | u32 counter, per slot |
| +4 | Slot: `c0`…`c3` (low nibble = slot number) |
| +5 | `00` while searching, `01` once linked |
| +10 | u16: microseconds until the camera's reply window (see below) |
| +28 | Link state for this slot: `00` nothing, `01` camera heard, `03` linked |
| +32 | u32 down-counter. The camera copies it into its own status frames: the keep-alive echo. |

**Reply-window countdown.**
- While searching, each poll is sent as 7 copies at each of the two rates. Each copy carries the time left until the reply window: 4984, 4625, … 1065 µs for one rate and 5072, 4360, … 800 µs for the other, in steps of 712 µs.
- A camera that catches any copy knows when to answer.
- Once linked, only the last pair (712 / 800 µs) is sent.

**The camera's status frames mirror the handshake.**
- Body +4 echoes the monitor's down-counter.
- Bytes +14 and +15 step from `01 00` to `03 01`, then `03 03`.
- Byte +13 is the camera's transmit-rate index (see "Camera status fields" below).

## Emulating the monitor

The monitor's 148-byte frame *is* the link layer. A camera needs nothing else to link and stream, so sending those frames is enough to run a camera without the original monitor. What follows was measured by replaying recorded frames on a Raspberry Pi with an MT7601U in monitor mode, and then generating them live; see [monitor-emulation.md](monitor-emulation.md) for what that experiment achieved and where it stops.

### The frame

Management subtype 11 (`b0 00`), 148 bytes including the 24-byte header:

| Offset | Meaning |
|---|---|
| 2 | duration: `01 3a` on the 712 µs copy, `00 3c` on the 800 µs copy |
| 4 | addr1: the per-camera ID this camera answers to (see "Link setup and keep-alive") |
| 10 | addr2: `[n] a0 PP PP PP PP`; `n` steps by `10` every poll cycle |
| 16 | addr3 `MR6612` |
| 22 | sequence control, always `00 00` |

Body, 124 bytes, offsets counted from byte 24. The `searching` column applies before a camera answers, the `linked` column once it is linked. Measured against real frames, a *slot* poll differs between the two states in only five places: `+5`, `+9` (the high byte of the u16 at +8), the reply-window countdown, `+28` and `+30`. Everything else, including `+6..+7`, `+16` and the whole `+40..+47` block, is identical. The *broadcast* discovery frames are different: they zero `+6..+9` and the acknowledgement block, and use `0x0555` at `+16`.

| Offset | Meaning | searching | linked |
|---|---|---|---|
| +0 | u8 poll counter (`0..255`), followed by `body[1]` = RF command code (`0x00` during normal polling; if non-zero, `FUN_a00b5248` dispatches `RF_CMD_*` and skips ISP updates), `body[2]` = command sequence, `body[3]` = `0x00` | `01 00 00 00` … | continues (`u8` wraps) |
| +4 | slot: `c0`…`c3`, low nibble = slot number | | |
| +5 | `01` once the camera has been heard | `00` | `01` |
| +6 | u16 | `00 00` | `fe 0f` |
| +8 | u16 | `00 00` | `00 10` |
| +10 | u16: µs until the camera's reply window | 4984 … 800 | 712 / 800 |
| +12 | four bytes, zero | | |
| +16 | image control, a u32 (see "Image control" below); byte 0 is brightness/contrast, byte 1 is saturation plus the link/picture bits | `55 05 00 00` | `55 15 00 00` |
| +20 | u32 µs timer | runs | runs |
| +24 | `0d 00 00 50` | | |
| +28 | link state (see above) | `00` | `03` |
| +30 | `0d` searching, `8d` linked | `0d` | `8d` |
| +32 | u32 down-counter, echoed by the camera | | |
| +36 | `d0 02 00 05`: 720 and 1280, the video size | | |
| +40 | `ff`, then `0a ff` around the echo byte | | |
| +41 | the byte at body +53 of the camera's latest status frame, echoed back | | |
| +44 | u16: first missing unit (`cursor`, next unit expected), with `0x8000` set | | |
| +46 | u16: highest unit received so far (`0..2047`; equals `cursor - 1` when there is no hole) | | |
| +48..+83 | 36-byte (288-bit) selective-ACK bitmap, aligned to `cursor & ~7`; bit `k` set = unit `(cursor & ~7) + k` received | | |

The broadcast discovery frames that start a session use addr1 `01:00:00:00:00:00`, a pair ID of zero in addr2, and slot `c0`.

### Image control (poll body +16)

The camera firmware reads this 32-bit field once a second and applies it live to the sensor/ISP (the debug log prints `mars_SetBrightness`, `mars_SetContrast`, `mars_SetSaturation`, `mars_SetMirrorAndflip`, `smars_Hz_50_EN`). Bits, from the handler:

| Bits | Meaning | Confidence |
|---|---|---|
| 0–3 | brightness, 0–9 (5 = default) | confirmed: `5` in both captures |
| 4–7 | contrast, 0–9 (5 = default) | confirmed: `5` in both captures |
| 8–11 | saturation, 0–9 (5 = default) | confirmed: `5` in both captures |
| 12 | mirror / horizontal flip (`mars_SetMirrorAndflip`) | confirmed (`1` default on vendor monitor) |
| 13 | flip / vertical flip (`mars_SetMirrorAndflip`) | confirmed |
| 14 | sensor frame rate / anti-flicker (`FUN_a00bd6ec`): `1` = 60 Hz (30 fps), `0` = 50 Hz (25 fps) | confirmed live |
| 15 | unknown flag | tentative |
| 24–31 | a further control group (hue/EV-style), split into two nibbles | tentative |

Only the low 12 bits (brightness, contrast, saturation) are confirmed, and all three read `5` throughout both captures. The observed field is `0x0555` while searching and `0x1555` once linked, so **bit 12 tracks the link state** in our data; whether bit 12 is really "mirror" or a separate linked indicator can't be told apart from captures where nothing moves. The mirror/flip/50 Hz/hue assignments above are read from the firmware handler, not seen changing on air. The receiver decodes only brightness and contrast from this field; see [the readout note below](#picture-settings-are-control-not-status).

The levels 0–9 are mapped to the sensor with a step of 5 around a midpoint, so 5 is the neutral setting and 0/9 are the extremes. Values above 9 are rejected by the firmware with a `wrong` log line.

### Timing

- **Two copies per poll.** Once linked, the 712 µs copy goes out first at 5.5 Mb/s CCK (rate 11), and the 800 µs copy about 0.6 ms later at 6 Mb/s OFDM (rate 12). They share the +0 counter and the `n` nibble, and `n` steps by `+0x10` once per poll pair (~every 7 ms). In a search burst the 14 copies alternate between 5.5 Mb/s CCK and 6 Mb/s OFDM.
- **Cadence.** A linked slot is polled every ~7 ms, two frames each: ~240 frames/s, which is what the original monitor does. While searching, it sends a whole 14-copy burst every ~7 ms — a burst takes about 7 ms, then there is a short gap before the next — and it answers a camera's reply with a heard burst within about 4 ms.
- **CTS before the reply window.** About 1 ms after the 800 µs copy the monitor sends a CTS to the camera, with a duration of roughly 354 µs, which reserves the medium for the reply. Because its address has bit 0 cleared (`24:…` = unicast), an injector on mac80211 **must** set `IEEE80211_RADIOTAP_TX_FLAGS = F_TX_NOACK (0x0008)` in the transmit radiotap header; otherwise the WiFi hardware retries every CTS 8 times over ~8 ms, jamming the camera's reply window and filling the TX queue with stale polls.

### What the camera answers with

- **Status, 96 bytes**, addr2 role `90`: body +4 echoes the monitor's +32 down-counter; bytes +12…15 walk `01 00` → `03 01` → `03 03` as it links. Its addr1 is the monitor's own ID, not the per-camera addr1 the monitor uses.
- **Video, 552/1064/1576 bytes**, addr2 role `50`, and **filler, 552 bytes**, role `30`; both described under "Video packets".

### What an emulator has to get right

- **Set `F_TX_NOACK` in the transmit radiotap header and never let polls pile up in the kernel TX queue.** Without `F_TX_NOACK`, unicast CTS frames trigger 8× hardware retries; combined with a deep kernel socket buffer, polls queue up seconds behind real time and feed the camera stale ACKs, trapping it in a 5.5 Mb/s CCK retransmission loop (~2–4 fps). Waiting for each poll's mac80211 TX-completion echo and a brief channel-quiet pause keeps every ACK fresh.
- **The acknowledgement counters at +44 and +46.** `+44` is `0x8000 | cursor` (first missing unit) and `+46` is the highest unit received so far (`cursor - 1` when contiguous). Stepping `addr2[0]`'s high nibble once per poll pair (~7 ms) makes the camera re-read the updated ACK/SACK every cycle.
- **The handshake is reactive, so a replay has to sync to the camera.** In a recording the camera first answers at 4.015 s and the monitor moves to "heard" four milliseconds later; the transition follows the camera's reply, not the monitor's clock. Replaying it on the recording's schedule fails whenever the camera answers at a different moment, which is why a camera can look "stuck half linked" even though nothing is wrong with it. Hold the replay at the point of the first reply, keep polling while waiting, and continue when the camera answers.

## Status frames (summary)

These are not needed to get video, but they are useful for anyone going further. The interpretations are tentative.

**Camera status (Data, 72-byte body)**:
- a u32 that echoes the monitor's down-counter;
- a type byte with a u16;
- the magic `78 56 34 12`;
- the current video frame number (u8);
- a 24-bit µs timestamp;
- the firmware version string `V0.33-250220`;
- the battery level and a solar flag (below).

### Camera status fields

Read from the camera firmware, which builds the whole body in one function, and checked against two captures. Body offsets:

| Offset | Meaning |
|---|---|
| +2 | `01` while the solar panel reports sun (`SUN` in the firmware's debug output) |
| +4 | u32: echo of the monitor's down-counter (poll body +32) |
| +13 | index into the camera's transmit-rate table (below); mostly `09` = OFDM 36M |
| +14, +15 | link states, `01 00` → `03 01` → `03 03` |
| +48 | magic `78 56 34 12` |
| +53 | echoed by the monitor at poll body +41 |
| +54..+57 | u32 µs since the camera powered on (uptime); wraps at 2^32 µs ≈ 71.6 min |
| +58..+70 | firmware version, NUL-padded |
| +71 | **battery level**: `0` low … `3` full; `ff` until the camera has measured it |

**Battery.** The camera reads its battery through an ADC but sends only the level, never the raw value. The firmware maps the reading to a level with some hysteresis: about 1280 and up is 3, 1200–1279 is 2, 1165–1199 is 1, 1135–1164 is 0, and below 1135 is 0 plus a "low bat" warning and a shutdown timer. The ADC-to-volt scale is not in the firmware. In both captures the level is `2` and the solar flag `0` throughout, so the level has not yet been seen to change on air.

**Transmit rate (+13).** The index selects one of the camera's PHY rates, from the firmware's own name table:

| Index | Rate | | Index | Rate |
|---|---|---|---|---|
| 0 | DSSS 1M | | 6 | OFDM 12M |
| 1 | DSSS 2M | | 7 | OFDM 18M |
| 2 | CCK 5.5M | | 8 | OFDM 24M |
| 3 | CCK 11M | | 9 | OFDM 36M |
| 4 | OFDM 6M | | 10 | OFDM 48M |
| 5 | OFDM 9M | | 11 | OFDM 54M |

This is the camera's own rate adaptation, so it reads as link quality from the camera's side. In both captures it sits at 9 (OFDM 36M) and drops to 8, 7, 6 and occasionally 2 (CCK 5.5M) under stress — the same 5.5M the camera falls back to in the stale-ACK retransmission loop.

**Uptime (+54..57).** A free-running microsecond counter from power-on, confirmed to advance at exactly one second per second and never to run backwards within a capture. If it jumps backwards (outside the 71.6-minute wrap) the camera has rebooted — the firmware reboots itself after 10 s with no encoded frames, and has a "buffer need reset" path — so this distinguishes a camera reset from a radio dropout.

**Monitor status (Mgmt subtype 11, 124-byte body)**:
- a frame counter, a µs up-counter and a down-counter;
- the bytes `d0 02 00 05`, which read as 720 and 1280 (the video size);
- the video frame number;
- two u16 packet counters that rise with the video data rate;
- something that looks like a selective-ACK bitmap.

## What else the firmware reveals

The camera's application image (Mars SoC, app loaded at `0xA005C000`, firmware `V0.33-250220`) was disassembled to pin down the fields above. These are the other things it shows. Most are **not actionable from a passive receiver** — they describe what the monitor can *send* to the camera, or internal state that never leaves the chip — but they map out the protocol, so they are recorded here. Nothing in this section is used by the receiver, and using any of the monitor→camera parts would mean transmitting on channel 14.

### Picture settings are control, not status

Brightness, contrast, saturation, mirror/flip and the 50 Hz anti-flicker flag all arrive **from the monitor** in the poll's image-control field (above); the camera has no menu of its own. So the only way to change the real picture is to transmit polls, which this project does not do. The receiver instead reports the brightness and contrast a vendor monitor is sending (read-only, in `/api/status` and `pwifi listen`) and offers an on-screen brightness/contrast adjustment in the web player that is a CSS filter on the decoded video only — it changes nothing on the camera, in recordings or over RTSP.

### The monitor → camera command set

Beyond the per-frame link/ACK fields, the poll's control block carries a command byte (block +9, i.e. poll body +1). When it changes, the camera app dispatches one of these (names from the firmware's own log strings):

| Code | Name | What it does |
|---|---|---|
| 1 | `RF_CMD_RATE_CONTROL` | set the PHY rate |
| 2 | `RF_CMD_MCS_CONTROL` | set the MCS |
| 4 | `RF_CMD_SYS_UPGRADE` | system upgrade |
| 5 | `RF_CMD_SYS_REBOOT` | reboot the camera |
| 6 | `RF_CMD_SYS_GETINFO` | request system info |
| 8 | `RF_CMD_CHK_FW_MD5` | check firmware MD5 |
| 9 | `RF_CMD_UPDATE_FW` | push a firmware image |

On the application CPU most of these are just logged; the rate/MCS/reboot/upgrade actions are carried out by the separate BK7231 radio. Codes 8 and 9 set up a firmware transfer: the radio link has an **over-the-air firmware-update path** (the strings `TX FW ver`, `TX FW size`, `TX FW sign`, `TX FW md5`, `DISABLE/ENABLE_RESEND_EXTEND`), where the monitor sends a signed, MD5-checked image to the camera. None of this appears in our captures — the monitor never issues a command byte in them — and all of it is transmit-side, so it is documentation only.

### Pairing and test modes

- **Pairing** (`PAIR_FINISH`, `RF_TX_PAIR_FINISH`, `PAIR_FINISH`): the camera and monitor exchange MACs and a pair ID during a pairing step; afterwards the pair ID is what every frame carries in addr2. We only ever see already-paired traffic.
- **FCC test mode** (`FCC test mode , Change CH to %d`, `Change MCS to %s`): a factory/compliance mode that lets an operator force a channel and MCS. Transmit-side, factory-only.
- **Rate/link report** (`MCS(%d_%s) Seq:%d_%d TxT:%d PkT:%d TP:%d RP:%d PER:%d%% RATE:%d`): the radio logs throughput, packet error rate and the current rate on its own console — not on the air.

### Internal telemetry (never transmitted)

The firmware's debug console prints a lot that would be useful but is **not in any frame we receive**, so it can only be read over a wired/UART console on the camera itself:

- **Encoder** (H.265/H.264): per-frame QP, frame type, PSNR, output size and PTS; a bitrate/GOP rate controller; "force I-frame"; stream-buffer-overflow and super-frame-drop warnings. The on-air `ADC:%d BAT_LV:%d SUN:%d` status line that first revealed the battery field also carries encoder QP, measured FPS, send-buffer fill and retransmit percentage — none of which are put into a frame.
- **ISP / sensor**: gain, gamma, de-haze, exposure; a WDR (wide-dynamic-range) mode with a "Sony flag"; MIPI lane count and per-lane CRC/ECC/line-sync error counters; sensor mirror/flip state.
- **Imaging accelerators**: separate VPU, JPEG, BGM (background-model) and NNA (neural) blocks with their own kick-off/finish/timeout counters and memory-trace dumps.
- **Reliability**: watchdog and "buffer need reset" handling; the 10-second no-FPS reboot; `reboot!` and partition read/write/probe logs; an in-flight-backlog flow-control lock (backlog ≥ 801 units locks the buffer, a locked state over 3 s triggers a reset).

The reboot path is the one internal behaviour that *is* observable passively, indirectly, through the camera-status uptime counter resetting (above).
