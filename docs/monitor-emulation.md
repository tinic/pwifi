# Running a camera without its monitor

The camera is a slave: it transmits only inside reply windows the monitor hands out, so with the
original screen switched off a listener hears nothing at all (see
[protocol.md](protocol.md#link-setup-and-keep-alive)). This page records an attempt to stand in for
the monitor — to send the link-layer frames ourselves so the camera links to the Pi and streams.

Status: **the camera links and streams, but the picture goes stale.** This is a research note, not
a finished feature. Nothing in `pi/` sends frames today.

## What was done

Everything was driven from a Raspberry Pi with an MT7601U dongle in monitor mode on 2484 MHz; a
second dongle listened.

1. **Decode.** A capture of the monitor powering up was decoded frame by frame: the broadcast
   discovery sweep, the four-slot polling, the reply-window countdowns, and the CTS that precedes
   each reply window. The layout is in
   [protocol.md](protocol.md#emulating-the-monitor).
2. **Replay.** Those recorded frames were re-sent, with their recorded timing and rates, through a
   mac80211 monitor interface. A second dongle heard them all back, which confirms injection works
   on this hardware.
3. **Link.** Replaying the monitor's power-on sequence made the camera answer within a few seconds
   and start sending video shortly after, with its link state at the fully linked value.
4. **Generate.** After the replay, polls were generated live — counters, reply-window countdown,
   µs timer and echo token advanced per cycle, at the monitor's own ~7 ms cadence. The camera kept
   streaming for the whole 15 s test.

## What was measured

| Test | Result |
|---|---|
| Inject 0.5 s of frames, listen on the other dongle | 448 of 448 frames heard |
| Replay a recorded power-on | camera answers, links (`03 03`), video follows a few seconds later |
| Replay, then generated polls for 15 s | linked state `03 03`, ~300 video frames/s throughout |
| Same replay on a camera that had just been polled | camera answers polls but stays half linked (`00 03`), no video |
| Same replay after several minutes of silence | links and streams again |

Two findings matter more than the rest:

- **The camera latches its state.** Once a session ends it will not start a new one until it has
  heard nothing for several minutes, or is power-cycled. This affects restarting an emulator, not
  first use: a camera that powers on with no monitor present links straight away.
- **The acknowledgement counters must be driven from what was received.** The monitor's frame
  carries two u16 counters at body +44 and +46 that step as video arrives. Frozen, the camera's
  output degrades badly: in a 21-second test only 1533 of 4669 large camera frames carried a
  parsable block, 3066 carried payloads that were not blocks at all, and the parsable ones covered
  just 117 distinct units, so a decoder never got a complete key frame. In a real session about 99%
  of video frames parse. This is the blocker between "the camera streams" and "you can watch it".

## Why it matters

If the counters can be driven correctly, the vendor screen stops being part of the system: the Pi
could bring the cameras up itself and the original monitor could stay in a drawer. That would also
remove the "original monitor must stay on" limitation in the README, and make the receiver
independent of a device that is only there to acknowledge packets.

## Safety and legal

- **Channel 14 is not licence-exempt in the US**, and this work transmits there. A listener only
  receives; an emulator is a transmitter. Check your local rules and decide deliberately before
  using it.
- Transmitting inside an active vendor link would collide with it. Only use an emulator with the
  original monitor switched off.
- The emulator needs the camera's per-camera ID and pair ID. They are in the camera's flash, in the
  monitor's pairing data, and in any capture of a working link. They are not published here, and
  captures that contain them (or the camera's picture) must not be committed.

## Open work

- Drive +44 and +46 from the received block count and measure whether the camera's retransmission
  window advances. The exact unit of those counters is unknown.
- Make the emulator independent of a capture: today it takes frame templates and the power-on
  sequence from a recorded pcap. A short "identity" capture plus generated search frames would be
  enough.
- Decide where this lives — a separate tool, or an option in `pwifi_rx.py` — and how it interacts
  with the receiver's own retransmission handling.
