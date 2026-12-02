# Running a camera without its monitor

The camera is a slave: it transmits only inside reply windows the monitor hands out, so with the
original screen switched off a listener hears nothing at all (see
[protocol.md](protocol.md#link-setup-and-keep-alive)). This page records an attempt to stand in for
the monitor — to send the link-layer frames ourselves so the camera links to the Pi and streams.

Status: **it works.** With the vendor monitor switched off, the emulator brings the camera up, keeps
it linked, re-links it when it drops, and the video it sends decodes to 1280×720 H.265. It also
drives a camera that the real receiver (`pi/pwifi_rx.py`, unmodified) is listening to, so cam1 shows
up streaming in the web app. The tool is [`tools/emulate_monitor.py`](../tools/emulate_monitor.py);
it is research code and nothing in `pi/` calls it yet.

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

The one-key-frame runs sent us into the camera's **send** side. The important structural fact that
came out of it: the camera is a two-chip device, and the air scheduling is **not** in the image we
can read.

- The **Fullhan SoC app** (the `0xA005C000` image) runs the H.265 encoder and the *link control*
  state machine. It decides **when to ask for a key frame** and keeps the link state, but it does not
  put frames on the air itself.
- The **BK7231 radio** runs the 802.11 slave MAC. The app hands it encoded video and reads received
  packets over an SPI/host-command interface (`func_0xa003e274` builds a request, `func_0xa00383a8`
  submits it; the depth of the radio's buffer is the "`bk7231_slave_buffer_deep %d> 32`" log, capped
  at 8 descriptors of `0x98` bytes drained through `FUN_a00b4cc0`). **The per-frame air scheduler —
  which queued unit may go out in a granted reply window, and how ring space is freed against the
  consumed cursor — lives in the radio firmware, not here.** That is consistent with the camera being
  a pure slave: its MAC is in the radio chip.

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
the fastest way to find what is being dropped. The continuous P-frame scheduling beneath that is in
the radio firmware; decompiling it means cracking the `gf622a37` radio blob, which is separate work.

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
without the bit), and the periodic-IDR path is not what gates the stream. That leaves the air
scheduler and the continuous-stream control (`StartRecvPic`/`StopRecvPic`), which the firmware note
already places in the media library rather than in the code that has been read.

## Running it

The receiver can drive the camera itself. It starts the emulator a few seconds after its interfaces
settle, because it takes them down and up while it starts and that would kill an emulator that
opened its socket any earlier:

```sh
sudo python3 pi/pwifi_rx.py --iface wlan3 \
     --emulate <the camera's addr1> --emulate-pcap working-link.pcap \
     --emulate-iface wlan1 --emulate-rx wlan3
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
- **Sustain past the first key frame.** With the bitmap ack in place and no holes, the camera still
  sends one key frame and stops. That gate is on the camera's transmit side (see "What the firmware's
  transmitter does"): the app emits exactly one IDR on link-up and only re-requests more while the
  monitor's control block asks it to. Next step is to replay the real monitor's full `0x154`-byte
  control block on every poll (keep `+0x24` linked, set `+0x22` bit `0x20`) and diff it against a
  capture; the per-frame air scheduler itself sits in the BK7231 radio firmware.
- **Reduce the loss.** 611 units were lost in 40 s on one dongle, which costs frames and key frames.
  The usual levers apply: a second dongle merged in, a better antenna, a shorter distance.
- **Make re-linking automatic.** Today the sync point is tied to the recording; a run that starts
  while the camera is still linked elsewhere may need a retry.
- **Integrate with the receiver.** The natural home is an option in `pi/pwifi_rx.py`, where the
  acknowledgements the camera needs could come from the same reassembler that feeds ffmpeg.
