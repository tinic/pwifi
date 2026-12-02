# Running a camera without its monitor

The camera is a slave: it transmits only inside reply windows the monitor hands out, so with the
original screen switched off a listener hears nothing at all (see
[protocol.md](protocol.md#link-setup-and-keep-alive)). This page records an attempt to stand in for
the monitor — to send the link-layer frames ourselves so the camera links to the Pi and streams.

Status: **it works, and from a single captured frame.** With the vendor monitor switched off, the
emulator brings the camera up, keeps it streaming indefinitely, re-links it when it drops, and the
receiver publishes it. The tool is [`tools/emulate_monitor.py`](../tools/emulate_monitor.py); it is
research code, wired into the receiver behind `--emulate`.

The three things that had to be right, in the order they were found: the receiver's per-unit bitmap
and in-order cursor (the acknowledgement), the 288-bit selective-ack bitmap beside it, and the poll's
source-MAC nibble stepping at the monitor's cadence so the camera re-reads that acknowledgement.

## What was done

Everything was driven from a Raspberry Pi with an MT7601U dongle in monitor mode on 2484 MHz; a
second dongle listened.

1. **Decode.** A capture of the monitor powering up was decoded frame by frame: the broadcast
   discovery sweep, the four-slot polling, the reply-window countdowns, the CTS that precedes each
   reply window, and the state machine the monitor walks the camera through. The layout is in
   [protocol.md](protocol.md#emulating-the-monitor).
2. **Inject.** Recorded frames were re-sent through a mac80211 monitor interface with their recorded
   rates. A second dongle heard all of them, so injection works on this hardware.
3. **Link.** Replaying the power-on made the camera answer and link, and the camera then sent video.
4. **React.** The replay was changed from a fixed schedule to something that follows the camera: it
   holds at the moment of the camera's first reply, keeps polling while it waits, and continues when
   the camera answers.
5. **Generate.** Polls were then generated live at the monitor's cadence, with the acknowledgement
   pointer driven by what was actually received.

## What was measured

| Test | Result |
|---|---|
| Inject 0.5 s of frames, listen on the other dongle | all frames heard |
| Replay a recorded power-on | camera answers, links (`03 03`), video follows |
| Replay on a fixed schedule, camera answering late | camera answers but stays half linked (`00 03`), no video |
| Replay held at the camera's first reply, polling while it waits | camera answers in step, links, streams |
| 40 s run with acknowledgements driven from the received units | ~330 video packets/s throughout, 1907 of 2048 distinct units, 611 units lost |
| That capture through `tools/pwifi_extract.py` | 1120 frames, 244 written, 1 key frame, then decoded to a 1280×720 image |
| 45 s run with `pi/pwifi_rx.py` listening on the other dongle | the unmodified receiver published `cam1`: online, streaming, 883 frames, 4.6 MB, one key frame |
| Three link/stream cycles with `--loop` | re-linked by itself after each 15 s stream; the second and third linked instantly; video in every cycle, gaps only while re-linking |

Two things made the difference, and both were bugs in the emulator rather than in the camera:

- **The handshake is a reaction.** The monitor moves the camera to "heard" when the camera answers,
  not on a schedule. A replay that fires that transition on the recording's clock misses it.
- **The acknowledgement counters are off by one from each other.** `+46` is the last unit received
  (inclusive), `+44` is the next unit expected with `0x8000` set. Acknowledging `unit + span` tells
  the camera that one unit too many arrived, and after a few seconds it stops sending video.

## Deriving the sequence from one frame

A recording of a whole session is not needed to *link*: the three monitor states differ in a
handful of bytes and the reply-window countdowns are fixed, so `link` derives the search, heard and
discovery frames from a single captured poll (the camera's addr1, its pair ID and one linked frame
are enough — 212 bytes of pcap).

Measured: the camera answered, walked `01 00` → `03 01` → `03 03` and started sending video. But
video did not sustain: the camera then cycled units 0–73 about 63 times each while the
acknowledgement pointer climbed to about 200 and stopped.

Two bisection results narrow down why, and they are worth knowing on their own:

- **The other camera slots do not matter.** A capture filtered to contain only this camera's polls,
  the broadcast discovery frames and CTS still links and streams (`ack` reached 920), so an emulator
  does not have to fake the other three slots.
- **The search phase does matter.** Replaying only the transition and linked frames (4.2–6.0 s of
  the recording) links but produces no video at all; replaying only the search phase (0–4.2 s) and
  then switching to generated polls also produces none. The camera needs the whole sequence — search,
  the transition, and the first linked polls — which is about 5–6 s of a working link.

So what the camera needs is the search phase's frames *and* the transition that follows them, not
one without the other. Starting the derived session from the template's own counters instead of
resetting them helped (`ack` 196 → 314) but did not fix it, and neither did matching the
byte-for-byte frames or the alternating CCK/OFDM rates of the search burst.

One measurement points at the receiver rather than the camera: polling less often makes the
one-frame path get further before it stalls (`ack` 287 → 475 at a 20 ms poll interval). The
transmitting dongle cannot receive while it sends, so it may be losing the front of the camera's
first key frame — which the same camera delivers fine when the run starts by replaying a session at
the monitor's normal cadence. Dropping the transmit power to 10 dBm, so the two dongles interfere
less, changed nothing (299), so if this is the cause it is not simple front-end overload.

## What we learned about the link

- **Three states, and the middle one matters:** `+28 = 0` while searching, `+28 = 1` with `+5 = 0`
  once the camera has been heard, and only then `+5 = 1` with `+28 = 3`. Sending the linked state
  straight after the camera answers leaves it stuck half linked and it never sends video.
- **A monitor power-on starts with a broadcast sweep** to `01:00:00:00:00:00` with no pair ID, and
  the session's counters start over.
- **The monitor echoes one byte of the camera's status frame.** Body `+41` of every poll matched
  body `+53` of the camera's most recent status frame in 703 of 703 pairs measured — it is the
  monitor showing it heard the camera, and an emulator that sends an invented value there is not
  doing what the monitor does.
- **The camera's answer is a 96-byte status frame.** A receiver that only looks at video packets
  concludes the camera never answered, which sent this investigation down a false trail for a while.
- **Not every packet starts a block.** A packet can begin in the middle of a block, with no `rdhM`
  header at body +16; see the note in [protocol.md](protocol.md#rdh-m-blocks-body-offset-16-then-every-block-boundary).
  The project's extractor drops such packets, which is worth checking against IDR loss.

## What the camera firmware says about the link

The camera application (not published here) contains the vocabulary of the link state machine, which
is worth having before going further:

| String | What it suggests |
|---|---|
| `--Link status change:%02x`, `--Link lost cam:%d`, `--Link up cam:%d` | a per-camera link state, with up and lost transitions |
| `what a fuck? local:%d remote:%d  %d vs %d` | the camera compares its own state with what it believes the monitor's is |
| `GET CAM NUM:%x`, `DIFF CAM NUM:%x vs %x`, `GET NEW CAM NUM:%x`, `dev->camNum=%x` | the camera knows which of the four camera slots it is, and notices when that number changes |
| `Timeout disconnect: %lld` | the link is dropped on a timer, not only when the monitor disappears |
| `NO FPS over 10 sec timeout! reboot` | the camera reboots itself if it stops sending video for 10 s |

## What the firmware's receiver does, and why video stalls
The Mars firmware is shared between the camera and the monitor, so the camera dump also contains the
**receiver** side — the exact acknowledgement and windowing logic an emulator has to imitate. It was
read from the decompiled application (loaded at its real base `0xA005C000`; the image Ghidra loads at
`0xA0000000` is the raw boot stub, which decompresses this app to `0xA005C000`). These are offsets
into the per-link state struct; names are ours.

The receiver keeps a **sliding window over the 2048-unit ring**, not a single counter:

| Field | Meaning |
|---|---|
| `+0x8d0` / `+0x8d4` | ring buffer base / end; unit *n* is stored at `base + n*0x200` |
| `+0xa10` (256 bytes) | a **per-unit received bitmap**, one bit per unit |
| `+0x98c` | the **in-order consume cursor**: the next unit still to be delivered in order |
| `+0x990` | the **highest unit received so far** |
| `+0x994` | the sender's head hint, taken from the packet |

- **Accept a unit** (`FUN_a00b4cc0`, video packets, type `0xa7xx`): unit number = the u16 at packet
  `+0x14` masked `& 0x7ff`; the payload is copied into `ring + unit*0x200`; the unit's bit is set in
  the bitmap; `+0x990` is advanced to the unit only if it is within **1024** ahead (`FUN_a00b2574`:
  `(unit - 0x990) & 0x7ff < 0x401`). Units outside the window are dropped.
- **Deliver in order** (`FUN_a00b3244`): starting at the consume cursor `+0x98c`, it advances across
  units **only while their bitmap bit is set**, and **stops at the first hole**. It never skips a
  missing unit.

The acknowledgement the monitor sends back is this state on the wire: **`+46` = the last unit
received in order (the top of the contiguous run), `+44` = the next unit expected (the first hole),
with `0x8000` set.** The camera retransmits from the hole the monitor reports and will not free ring
space past a unit that has not been consumed in order.

**That is the whole explanation for the sustained-video stall.** A single dropped unit — say unit 73,
which one dongle simply never heard — leaves a permanent hole in the emulator's bitmap. The in-order
cursor cannot pass it, so every acknowledgement keeps naming unit 73 as "next expected". The camera
dutifully retransmits the window around it (units 0–73, over and over) and refuses to advance, while
the highest-received mark climbs on to ~194 and sticks. The full recorded-session replay "worked"
only because that capture happened to contain every unit, so there was never a hole to get stuck on.
It was not a secret the camera latches during linking; it was the absence of a gap.

What this says an emulator must do to stream indefinitely, not just briefly:

- Keep a real **per-unit received bitmap**, merged across **both dongles**, and derive `+44`/`+46`
  from it exactly as `FUN_a00b3244` does: `+46` = top of the contiguous run from the consume cursor,
  `+44` = first hole `| 0x8000`. A monotonic "ack pointer" is not enough — the firmware is strictly
  in-order and stops at the first gap.
- When a retransmission fills a hole, the cursor advances on its own and the camera moves forward.
  So **receive reliability is the real lever**: with two dongles merged a hole is usually filled by
  the retransmission; with one dongle a hole that is missed twice stalls the stream until the next
  key frame. This is the same loss problem as passive reception (see
  [protocol.md](protocol.md#what-a-listener-loses-measured)), only now it also gates the camera's
  forward progress.
- Respect the window geometry: ring of **2048** units, forward window of **1024**, units stored by
  `unit & 0x7ff`.

## Implementing that receiver model

The emulator now keeps the firmware's structure: a 2048-bit per-unit bitmap, an in-order consume
cursor, and a 1024-unit window measured from the **cursor** (not from the highest unit seen — a
retransmission of the hole sits behind the high-water mark and must still be accepted, which an
earlier version of this got wrong). Both dongles feed the one bitmap, and the receive sockets now
get a 4 MB buffer, which `pwifi_rx` always had and the emulator did not.

Two measurements came out of it:

- **The socket buffer mattered.** Before it, the emulator's cursor stalled around unit 267 while a
  `tcpdump` on the same dongle had recorded every unit; with it, the cursor reached 394. A large
  share of the "hole" was the emulator dropping frames, not the camera failing to send them.
- **Not every stall is a hole.** In the two runs after both fixes, units 0–394 arrived with no gap
  at all — the first missing unit was 395, which the camera never sent. The camera delivered one
  key frame and then stopped sending video while continuing to answer polls.

So the receiver model explains the earlier case where the same window (0–73) was retransmitted for
ever, but it does not explain these runs: with nothing missing and the acknowledgements naming the
correct cursor, the camera still stops after a single key frame. Whatever gates the next frame sits
on the camera's transmit side, which is not in the receiver code this section describes.

## What the firmware's transmitter does — and where it isn't

The one-key-frame runs sent us into the camera's **send** side. The camera is a two-chip device:

- The **Fullhan SoC app** (the `0xA005C000` image) runs the H.265 encoder, the *link control* state
  machine, **and — this turned out to be the whole answer — the per-frame transmit scheduler**
  (`FUN_a00b8398`, see "The transmit scheduler" below). It decides which units go out and how the
  send window advances against the monitor's acknowledgement.
- The **BK7231 radio** runs the 802.11 slave MAC and the actual on-air timing. The app hands it a
  ring of ready descriptors (`func_0xa003e274` builds a request, `func_0xa00383a8` submits it; the
  "`bk7231_slave_buffer_deep %d> 32`" log; descriptors of `0x98` bytes drained through
  `FUN_a00b4cc0`). The radio transmits whatever the app's scheduler queued — it does **not** decide
  which units to send.

An earlier version of this note put the scheduler in the radio blob. That was wrong: it is
`FUN_a00b8398` in the readable app image, and it is what gates sustained video. See "The transmit
scheduler and the real acknowledgement" below.

What the app side *does* show, and it maps straight onto the symptom:

| Function | Role |
|---|---|
| `FUN_a00b7a28` | camera-side link service. Tracks a local link state at `+0x8f4` that follows the monitor's **remote state byte** at `+0x37c+0x24` (`0 → 1 → 3`). **On reaching the linked state (remote `== 3`) it calls `FUN_a00b50fc` once.** |
| `FUN_a00b50fc` | **"Request I-frame."** Calls `FUN_a015c23c(0)` and `FUN_a015c23c(1)` — `FH_VENC_RequestIDR` for channels 0 and 1 — and stamps a timestamp at `+0x7d8`. |
| `FUN_a00b5248` | applies the monitor's per-poll control struct, and **re-requests an IDR** (calls `FUN_a00b50fc`) on a ~1 s timer, but **only while the monitor's poll byte `+0x37c+0x22` has bit `0x20` set.** |

So "exactly one key frame on link-up, then nothing" is precisely what the app emits by itself: the
link reaches state 3, one IDR is requested, and no further I-frame is asked for unless the monitor
keeps asking. The real monitor sustains video because it keeps feeding the camera a live control
struct every poll; the camera does the rest.

That control struct is the lever the emulator has. Each monitor poll (`type & 0xff00 == 0xa000`)
carries a **`0x154`-byte block** that the camera copies to `+0x37c` and acts on:

| Offset in the block (`+0x37c + …`) | What the camera reads it for |
|---|---|
| `+0x18` | packed image controls: contrast / brightness / mirror / flip / saturation (`FUN_a00b5248` → `mars_Set*`) |
| `+0x20` low nibble | the active camera-slot / per-cam bitmap; a change drives `FUN_a00b3b80` (rate/mode) |
| `+0x22` bit `0x20` | **enable periodic I-frame requests** (gates the ~1 s `FUN_a00b50fc` re-request) |
| `+0x24` | remote link state; `== 3` is "linked" and triggers the one IDR |
| `+0x26` / `+0x28` | the reply-window countdown / timing |

The practical consequence for the emulator (still Antigravity's code to change, not ours): **replay
the real monitor's whole `0x154`-byte control block on every poll**, not a static template — in
particular keep `+0x24` at the linked value and set `+0x22` bit `0x20` so the camera keeps requesting
I-frames. A field-by-field diff of the emulator's block against a capture of a real monitor poll is
the fastest way to find what is being dropped. But the control block is **not** where sustained video
is gated — that is the transmit scheduler, below.

## Where the transmitter findings meet the wire

Two facts from the captures constrain how the camera's `0x154`-byte control block can be filled, and
they are worth recording before anyone chases it further:

- **The monitor only ever sends 148-byte frames.** Across a 127 s capture, 28413 frames carry
  `MR6612` in addr3 and every one of them is exactly 148 bytes; there is no larger or smaller
  monitor frame to carry a 340-byte block.
- **The emulator's derived polls are byte-equivalent to the monitor's**, apart from the live fields
  (`+0` counter, `+20..22` µs timer, `+32..34` token). In particular a real search frame and the
  derived one both carry `+44 = 0x8000`, `+46 = 0` at link time, and a captured comparison of the
  emulator's own transmissions found no other differences.

### The copy, from the firmware — and why 148 bytes is not a contradiction

The copy is a single line in `FUN_a00b4cc0`, in the status/poll branch (`type & 0xff00 == 0xa000`):

```c
// dst = the pointer stored at +0x37c; src = frame + 0x14; len = 0x154
memcpy(*(void **)(param_1 + 0x37c), param_2 + 0x14, 0x154);
```

Two things make the 148-vs-340 paradox disappear:

- **`0x154` is the size of the destination struct, not of the frame.** `+0x37c` holds a pointer to a
  pre-allocated 340-byte block; the copy always moves 340 bytes into it. The air frame supplies only
  its leading bytes and the camera over-reads the tail into stale memory. That is harmless because
  **every field the camera actually uses lives in the first ~60 bytes of the block** — `+0x18`,
  `+0x20`, `+0x22`, `+0x24`, `+0x26`, `+0x28` — which are all well inside a 148-byte frame.
- **The block is refreshed only when the poll's type high-nibble changes** (`*(+0x9a9) != (type &
  0xf0)`), not every poll. Once a frame with `+0x22` bit `0x20` set has been copied in, the bit
  persists in the block until the next type-nibble change copies over it. The per-poll timing fields
  (`+0x26`/`+0x28`) are read straight from each frame separately.

So the mapping is a straight copy with a fixed offset: **block byte `N` = frame byte `0x14 + N`**
(the frame being the pWiFi payload that starts `0x99 0x9b`). Therefore:

| Block field | Frame offset | |
|---|---|---|
| `+0x24` (link state, `== 3` when linked) | frame `+0x38` | |
| `+0x22` (bit `0x20` = periodic-IDR enable) | frame `+0x36` | |

**This confirms the emulator's own mapping guess.** The byte that reads `3` when linked was found
empirically at "body `+28`"; the firmware says that byte is block `+0x24` = frame `+0x38`. That puts
`body + 0` at frame `+0x1c`, i.e. `body = block - 8` — so block `+0x22` is **body `+26`**, exactly as
guessed. The experiment (set body `+26` bit `0x20` in the emitted polls) is the right one and is no
longer blind: that byte is a real on-air byte and the firmware reads it as the I-frame-enable bit.

One caveat on what to expect. `+0x22` bit `0x20` gates only the **periodic I-frame re-request**
(`FUN_a00b5248`'s ~1 s timer → `FUN_a00b50fc` → `FH_VENC_RequestIDR`). If the encoder is request-
driven, setting it should turn "one key frame ever" into "a key frame about once a second" — which
would still prove the camera can be driven past the first frame from the emulator. Smooth 30 fps of
P-frames between those IDRs is a separate question that belongs to the radio-side scheduler, since
the `StartRecvPic`/`StopRecvPic` continuous-stream control is in the media library and is referenced
by `MOVW`/`MOVT` immediates (no literal-pool pointer to chase), not yet traced.

## Trying the I-frame enable bit

The mapping is a straight copy — block byte `N` = frame byte `0x14 + N` — so block `+0x24` (link
state) is frame `+0x38`, which is body `+28`, the byte that really does read `3` when linked. That
puts block `+0x22` at **body `+26`**, and the emulator now sets bit `0x20` there when run with
`--request-idr`.

Measured, same camera, same setup, 50 s runs:

| | distinct units | IDR headers | P-frame headers |
|---|---|---|---|
| without `--request-idr` | 127 | 30 | 1709 |
| with `--request-idr` | 86 | 151 | 1058 |

So the firmware reading is right in the direction it predicts — the camera asks for far more
key frames once that bit is set — but it does not give sustained video, and the distinct-unit count
went down rather than up. The camera keeps retransmitting a small window either way.

Two things this rules out: the camera is not purely request-driven (it produces P-frame headers
without the bit), and the periodic-IDR path is not what gates the stream. The measurement also gave
the decisive clue — "the camera keeps retransmitting a small window" is a sender whose window will
not advance, which pointed straight at the scheduler below.

## The transmit scheduler and the real acknowledgement

The scheduler is `FUN_a00b8398`, in the readable app image — not the radio blob. It runs about once
per poll cycle, and it reads the monitor's acknowledgement out of the same control block the poll
delivers (`+0x37c`). The acknowledgement is **not a single number — it is a cumulative ack plus a
selective-ack (SACK) bitmap:**

| In the block (`+0x37c + …`) | In the emulator's "body" (`= block − 8`) | What it is |
|---|---|---|
| `+0x34` (16-bit) | **body `+44`** | cumulative ack: `& 0xc000` must equal `0x8000`; the acked unit is `& 0x7ff` |
| `+0x36` (16-bit) | body `+46` | second ack word |
| `+0x38 … +0x5b` (36 bytes) | **body `+48 … +83`** | **a 288-bit selective-ack bitmap**: bit set = "I already have this unit" |

What the scheduler does with it:

1. Copies those 40 bytes, then **zeroes `+0x34`** — the ack is consumed once, so the monitor has to
   send it every poll.
2. Computes the in-flight backlog `+0x928 = (tx_head +0x91c − ack + 1) & 0x7ff`.
3. **Flow-control on the backlog** — this is the stop:
   - backlog **≥ 0x321 (801)** → **lock** the buffer (`+0x964 = 1`, ISP pause `FUN_a01047bc`, logs
     `Buff deep %d lock`) and stop feeding the radio;
   - locked for **> 3 s** → logs `buffer need reset` and returns `0xff` (resets the buffer);
   - backlog **< 200** while locked → unlock, request an IDR, resume (`Buff deep %d Unlock`);
   - a separate **10 s with no FPS → reboot** watchdog (`NO FPS over 10 sec timeout, reboot`).
4. Otherwise it walks units from the cumulative ack up to `tx_head`, and for each unit **consults the
   SACK bitmap: if the bit is set it skips the unit, if clear it (re)transmits it** via `FUN_a00b8250`
   (which DMAs the encoded unit from `+0x8a8 + unit*0x200` into the radio descriptor ring), up to 65
   units or ~30 KB per cycle.

**This is the whole stall, and it is a one-field omission in the emulator.** The emulator sends the
cumulative ack word (body `+44`) but leaves the SACK bitmap (body `+48…83`) zero. With an all-zero
bitmap every unit beyond the cumulative point looks un-received, so the camera **retransmits the
whole window every cycle and never advances** — exactly the "same small window" that was measured —
while the backlog climbs to 801, the buffer locks, and after 3 s it resets. That is why the camera
delivers about one key frame and stops while still answering polls.

What the emulator must do (still Antigravity's code, not ours): **fill body `+48…83` with the
received-unit bitmap every poll.** The bitmap is byte-aligned to the cumulative ack: bit 0 is unit
`floor(ack/8)*8`, bit *k* is that unit plus *k*, a set bit meaning "received". The emulator already
keeps exactly this information — it is the per-unit received bitmap from the receiver model, just
not currently copied onto the wire. With it in place the camera skips what the emulator has, resends
only true holes, drains the backlog, and should sustain video without locking. The cumulative ack
(body `+44`, `0x8000 | first-hole`) stays as it is.

This is all in readable code; the `gf622a37` radio blob is **not** needed for sustained video.

## The selective-ack bitmap, implemented — and what it showed

The emulator now writes the 288-bit bitmap into body `+48..83`, byte-aligned to the cumulative ack
(`base = ack & ~7`, bit `k` = unit `base + k`), from the same per-unit bitmap it already keeps. It
was verified against the real monitor: that field is zero in 24,872 of 25,216 monitor frames and
carries scattered bits in the other 344, so zeros are normal on a healthy link and the format is
right.

It made no difference to the stall. What the last run did show is the shape of the problem:

- The camera sent video continuously for **18 s at ~355 packets/s**, but those packets covered only
  units **0–392** — the same window, about 50 times over — and then it stopped for good.
- Its head never advanced past 392, so there was nothing new to send and nothing for the bitmap to
  skip.

Constant retransmission of the entire window means the camera is effectively not seeing the
acknowledgement at all — not that it disagrees with it. The control block is copied into `+0x37c`
only when the poll's **type high-nibble changes**, so a stream of polls that all look alike to that
test leaves the camera reading a stale block (and, after `FUN_a00b8398` zeroes the ack word, a
consumed one) for ever, which is exactly what a fixed-window retransmission looks like. That
diagnosis is correct, and the capture identifies the field.

## The refresh trigger is `addr2[0]`, not a body byte

The type the firmware tests is `*(u16 *)(param_2 + 0xe)`, where `param_2` is the **radio's RX
descriptor**, not the air frame — the magic `0x99 0x9b`, pair id, slot, type and session in
`param_2`'s first 20 bytes are synthesised by the radio from the received frame (they are not on
air; the air frame carries none of them). The air payload begins at `param_2 + 0x14`, which is why
the control-block offsets line up with the body while the "type" does not appear in the body at all.

Reading the 28,413 monitor frames in the ch14 capture resolves what the radio builds that type from:

- `addr2[1]` is `0xa0` in **every** monitor frame — that is the type's high byte, and it is why the
  firmware's `(type & 0xff00) == 0xa000` test passes.
- `addr2[0]` uses only its **high nibble**, and it **steps `0x00 → 0x10 → 0x20 → … → 0xf0 → 0x00`**,
  holding each value for ~14 frames. The pair id (`addr2[2:6]`) is constant within a stream.
- Nothing in the body varies except the counter, timer, token, echo and the two ack words — exactly
  as the emulator already found.

So the radio's type word is `{addr2[0], addr2[1]}` = `0xa0nn`, and the firmware's refresh test
`(type & 0xf0)` is **`addr2[0]`'s high nibble** — the one field the real monitor deliberately steps.
Each step makes the camera re-copy the control block and read a fresh acknowledgement. The field is
in the 802.11 header (`addr2`, the monitor's source MAC), which is why it never showed up in a search
of the body.

**The fix is to step `addr2[0]`'s high nibble on the emitted polls** (`0x00, 0x10, … 0xf0`, wrapping),
keeping `addr2[1] = 0xa0` and the pair id unchanged. A fixed-template emulator holds the whole source
MAC constant, so the block refreshes once at link-up and the ack goes stale — the frozen window.

**The cadence is what makes it work.** The emulator already stepped that byte, but on every poll.
With the nibble changing every ~7 ms the camera never got a stable block and kept re-sending the same
window; holding each value for about 14 frames, as the real monitor does, was the difference between
a frozen stream and a full one. Measured on a 60 s run from the one-frame identity capture:

| | result |
|---|---|
| distinct units received | **2048 of 2048** — the whole ring, repeatedly |
| video active | every second of the run, 2–61 s |
| rate | ~215 video packets/s median |
| ack | climbed to 1934, wrapped, and kept going (197 → 637 → 1009) |

So a camera can be brought up and kept streaming indefinitely from a **single captured frame**, with
no vendor monitor and no recorded session.

It also needs only **one dongle**. The same radio transmits the polls and hears the camera's replies
(`--iface wlan1 --rx wlan1`), which is the configuration that matters in the cab. Measured over 55 s
that way, with a second dongle used only to record what was on the air:

| | result |
|---|---|
| distinct units received | **2048 of 2048** |
| video active | every second, 1–55 s |
| rate | ~210 video packets/s median |
| ack | 1555 → 1846 → wrapped → 374 → 680, cycling continuously |

What limits the picture is no longer the link, it is reception loss on that one radio: a single
capture typically loses enough units that only some frames reassemble, which is the same problem
described in [protocol.md](protocol.md#what-a-listener-loses-measured). Merging a second dongle is
the lever there, but the emulator no longer *requires* one.

The loss is the whole remaining problem, and it is measurable: on a 45 s run where the emulator
itself sustained the stream (ack wrapping 1691 → 197 → 652), the capture taken on the same radio
still lost **1939 units (~7%)**, and at 7% a 395-unit key frame survives with probability
0.93^395 ≈ 0. That is why the receiver reports `frames: 0, idr: 0` while the link is plainly
healthy. Nothing about the camera or the acknowledgement needs to change for that — it needs a
better reception path (a second dongle merged, a better antenna, a shorter distance), or the
partial-key-frame work already on the roadmap.

**It is not the Pi being too slow.** Measured during a sustained run on the 3B+: load average 0.15,
current throttle flags zero, and over one 30 s run the interface took 10,797 packets and dropped
**23 (0.2%)**. The emulator's own CPU time is negligible. So the loss that matters is on the radio,
not in the host.

The decisive test was to run `tcpdump` and `pwifi_rx` on the **same dongle at the same time** and
compare. If the plain capture had complete key frames that the receiver missed, the loss would be
host-side; it did not:

| same 40 s, same dongle | key frames | frames | units lost |
|---|---|---|---|
| `tcpdump` (offline extract) | 1 | 70 written | 1149 |
| `pwifi_rx` (live) | 1 | 67 | 1203 |

The two agree, so the receiver is not leaving anything on the table that a capture would have
caught.

**But that comparison also hid a bug in both of them.** The parser dropped every packet that begins
in the middle of a block (no `rdhM` at body +16) — see
[protocol.md](protocol.md#rdh-m-blocks-body-offset-16-then-every-block-boundary). It does not any
more, and the effect is large:

| | units lost |
|---|---|
| same capture, before the fix | 1149 |
| same capture, after the fix | **60** |
| live receiver, 60 s two radios, before | 1778 |
| live receiver, same setup, after | **175** |

The reporter also processed 2.4× as many packets once those packets were no longer discarded. The
loss that matters was mostly self-inflicted, and it was invisible because the acknowledgement and
the reassembly counted units differently: the emulator counted every unit from the transport
header, the receiver only the ones inside blocks, so the emulator acknowledged units the receiver
had thrown away and the camera stopped resending them.

The most likely mechanism is that a **single radio is deaf while it transmits**. The poll cycle
occupies roughly 5% of the time (two 148-byte copies plus a CTS every 7.5 ms), which lines up with
the 7% of units lost — and that is fatal specifically because key frames are ~395 units long. With
transmit on a *different* dongle from receive, the receiver never goes deaf, which is presumably why
the two-dongle captures in this project always showed far more complete key frames (9 of 13 versus
4 of 13). So one dongle is enough to *run* the link, but two — one transmitting, one listening — is
what turns it into a picture.

## One dongle: which one

Not every dongle can do this job. Of the three tested on the Pi:

| dongle | channel 14 | injects | note |
|---|---|---|---|
| MT7601U | yes | yes | the only one that can transmit, so it is the single-dongle choice |
| AIC8800 | yes | no | usable as a listener only |
| RTL8192CU | **no** | — | the kernel refuses channel 14 on it ("channel is disabled") |

As a receiver the MT7601U was also the better of the two that can hear the band: RSSI −39 to −41
against −42 to −44 for the AIC8800, and over four 60–75 s runs it completed a key frame twice while
the AIC8800 completed none.

That still leaves single-dongle video marginal, because one key frame is ~395 units and roughly 0.6%
of units are lost:

| receiver | units lost | key frame | frames |
|---|---|---|---|
| MT7601U, SACK filled | 281 / 407 | 1 / 0 | 99 / 0 |
| MT7601U, SACK zero (`--no-sack`) | 235 / 310 | 1 / 0 | 100 / 0 |
| AIC8800 | 334 / 473 | 0 / 0 | 0 / 0 |

`--no-sack` leaves the selective-ack bitmap zero, which is what the vendor monitor does 98.6% of the
time: instead of telling the camera to skip what has been received, it keeps re-sending the window,
so every unit gets repeated chances. It measures slightly better than filling the bitmap, though the
run-to-run spread is wider than that difference.

## Fixing the remaining loss: 0 units lost on a single dongle

Inspecting the on-air traces side by side against the vendor monitor revealed why the earlier single-dongle
runs still lost hundreds of units and ran at only ~2–4 fps:

1. **Unicast CTS frames were retrying 8× in hardware.** The CTS address has bit 0 cleared (unicast), and
   `emulate_monitor.py` was injecting it without `IEEE80211_RADIOTAP_TX_FLAGS = F_TX_NOACK (0x0008)`.
   Because no 802.11 ACK ever arrives for a CTS, `mac80211`/`mt7601u` retried every CTS 8 times over
   ~8 ms — jamming the camera's reply window and stalling the TX queue.
2. **Stale ACKs piled up in the kernel TX buffer.** While the camera transmitted a burst, the emulator's
   7.5 ms loop kept stuffing polls into the default `SO_SNDBUF`, building seconds of backlog filled with
   stale ACKs that trapped the camera in a continuous 5.5 Mb/s CCK retransmission loop. Gating each poll
   on the previous poll's mac80211 TX-completion echo plus a 1 ms channel-quiet check (and shrinking
   `SO_SNDBUF`) eliminates queue buildup.
3. **Exact monitor poll fields and cadence.** Real monitor captures showed three differences from the
   earlier emulator:
   - `addr2[0]`'s high nibble steps `+0x10` **once per linked poll pair** (~every 7 ms), not once every
     7 cycles (~52 ms);
   - the 712 µs poll copy goes out at 5.5 Mb/s CCK (rate 11) and the 800 µs copy at 6 Mb/s OFDM (rate 12);
   - body `+46` carries the **highest unit received so far** (`rx_state.highest`), not `cursor - 1`.
4. **Unit-level reassembly in `tools/pwifi_extract.py`.** When packets begin mid-block, a later 512-byte
   unit in the same packet often starts a new `rdhM` block (4,391 of 4,422 continuation packets in one
   capture), and split `rdhM` headers were dropped when `off + 16 + n > len(b)`. Reassembling at the
   512-byte unit level first — matching the camera's 2048-unit ring buffer and the monitor's bitmap —
   recovers every split block cleanly while using a 30 ms hold on present units and a 250 ms hold on gaps.

Measured end-to-end through `pi/pwifi_rx.py --emulate` + `ffmpeg` + MediaMTX (45 s runs, RSSI −41 to −43 dBm,
using only a 212-byte single-frame identity capture):

| setup (45 s E2E) | frames | key frames (IDR) | incomplete | units lost | rate |
|---|---|---|---|---|---|
| **Single MT7601U** (`wlan1` TX+RX) | **1122** (~29.5 fps) | **3 / 3** | **0** | **0** | ~92% 36 Mb/s OFDM |
| **MT7601U + AIC8800** (`wlan1` TX+RX, `wlan3` RX) | **1180** (~29.5 fps) | **3 / 3** | **0** | **0** | ~92% 36 Mb/s OFDM |

A single MT7601U dongle now runs the link and receives full-rate 30 fps H.265 video with zero lost units
and zero incomplete frames.

## Running it

The receiver can drive the camera itself. It starts the emulator a few seconds after its interfaces
settle, because it takes them down and up while it starts and that would kill an emulator that
opened its socket any earlier:

```sh
sudo python3 pi/pwifi_rx.py --iface wlan1 \
     --emulate <the camera's addr1> --emulate-pcap identity.pcap \
     --emulate-iface wlan1
```

To merge a second listening dongle alongside it, repeat `--iface` and `--emulate-rx`:

```sh
sudo python3 pi/pwifi_rx.py --iface wlan1 --iface wlan3 \
     --emulate <the camera's addr1> --emulate-pcap identity.pcap \
     --emulate-iface wlan1 --emulate-rx wlan1 --emulate-rx wlan3
```

That publishes the camera as usual: in a 50 s run `cam1` came up `online` and `streaming` with 752
frames, two key frames, and ffmpeg publishing to `rtsp://127.0.0.1:8554/cam1`. Without `--emulate`
nothing changes, so the shipped service is unaffected.

The emulator can also be run on its own, for experiments:

```sh
sudo python3 tools/emulate_monitor.py --iface wlan1 --pcap working-link.pcap \
     replay --from 0 --to 6 --sync --stream 3600 --loop --total 3600 \
     --camera <the camera's addr1> --rx wlan3
```

Either way it needs a few seconds of a working link to replay the handshake; see below.

## Why it matters

The vendor screen stops being part of the system: the Pi can bring the cameras up itself and the
original monitor can stay in a drawer. That removes the "original monitor must stay on" limitation
and makes the receiver independent of a device that is only there to acknowledge packets.

## Safety and legal

- **Channel 14 is not licence-exempt in the US**, and this work transmits there. A listener only
  receives; an emulator is a transmitter. Check your local rules and decide deliberately.
- Transmitting inside an active vendor link would collide with it. Only use an emulator with the
  original monitor switched off.
- The emulator needs the camera's per-camera ID and pair ID, and takes frame templates from a
  capture. They are in the camera's flash, in the monitor's pairing data, and in any capture of a
  working link. They are not published here, and captures that contain them (or the camera's
  picture) must not be committed.

## Open work

- **Stop needing a capture.** Linking works from a single captured frame, but sustained video from
  the derived path stalls — the camera resends units 0–73 about 63 times each and the pointer sticks
  near 194. The firmware receiver logic explains why (see "What the firmware's receiver does, and why
  video stalls"): the acknowledgement is strictly **in-order** and stops at the first missing unit,
  so a single permanently-lost unit pins it. The recorded session only worked because it had no hole.
  The fix is not a latched linking value: generate `+44`/`+46` from a real **per-unit received
  bitmap merged across both dongles** (first hole `| 0x8000`, and the top of the contiguous run),
  and keep receive loss low enough that retransmissions fill holes. This removes the dependence on a
  complete recording.
- **Sustain past the first key frame — step `addr2[0]` so the ack is read.** Two things gate this,
  both in readable code and both now identified. (1) The transmit scheduler (`FUN_a00b8398`) reads a
  cumulative ack **and a 36-byte SACK bitmap** from the control block (body `+48…83`) — done. (2) The
  control block (ack included) is only re-copied into `+0x37c` when the poll's type high-nibble
  changes, and that type is the radio's view of **`addr2[0]`** (the monitor's source MAC byte 0),
  whose high nibble the real monitor steps `0x00…0xf0`. A fixed-template emulator holds it constant,
  so the camera reads the ack once and then sees a stale/zeroed block — the frozen window. Fix: step
  `addr2[0]`'s high nibble on emitted polls (keep `addr2[1] = 0xa0`, pair id fixed). See "The refresh
  trigger is `addr2[0]`". The `gf622a37` radio blob is not needed.
- **Reduce the loss.** 611 units were lost in 40 s on one dongle, which costs frames and key frames.
  The usual levers apply: a second dongle merged in, a better antenna, a shorter distance.
- **Make re-linking automatic.** Today the sync point is tied to the recording; a run that starts
  while the camera is still linked elsewhere may need a retry.
- **Integrate with the receiver.** The natural home is an option in `pi/pwifi_rx.py`, where the
  acknowledgements the camera needs could come from the same reassembler that feeds ffmpeg.
