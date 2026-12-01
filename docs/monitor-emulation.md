# Running a camera without its monitor

The camera is a slave: it transmits only inside reply windows the monitor hands out, so with the
original screen switched off a listener hears nothing at all (see
[protocol.md](protocol.md#link-setup-and-keep-alive)). This page records an attempt to stand in for
the monitor — to send the link-layer frames ourselves so the camera links to the Pi and streams.

Status: **the camera links and streams for a while, then its video goes stale.** The tool is
[`tools/emulate_monitor.py`](../tools/emulate_monitor.py); it is research code and nothing in `pi/`
uses it.

## What was done

Everything was driven from a Raspberry Pi with an MT7601U dongle in monitor mode on 2484 MHz; a
second dongle listened.

1. **Decode.** A capture of the monitor powering up was decoded frame by frame: the broadcast
   discovery sweep, the four-slot polling, the reply-window countdowns, the CTS that precedes each
   reply window, and the state machine the monitor walks the camera through. The layout is in
   [protocol.md](protocol.md#emulating-the-monitor).
2. **Inject.** Recorded frames were re-sent through a mac80211 monitor interface, with their
   recorded timing and rates. A second dongle heard all of them, so injection works on this
   hardware.
3. **Link.** Replaying the monitor's power-on made the camera answer and start sending video with
   its link state fully linked.
4. **Generate.** Polls were then generated live at the monitor's cadence, and the tool was changed
   from an open-loop replay into a state machine that watches the camera: search until it answers,
   mark it heard, then link it.

## What was measured

| Test | Result |
|---|---|
| Inject 0.5 s of frames, listen on the other dongle | all frames heard |
| Replay a recorded power-on | camera answers, links, video follows |
| Replay then generated polls | linked state `03 03`, ~300 video frames/s |
| Reactive search (no replay) | camera answered, link established, video for ~10 s |
| Generated polls with frozen acknowledgements | camera keeps resending: 3066 of 4699 video packets were not parsable frames |
| After a vendor-monitor session, emulated sessions | camera ignores them until its own monitor has been away for a while; replugging the vendor monitor re-links it at once |

## What we learned about the link

- **The monitor walks the camera through three states**, and the middle one matters: `+28 = 0` while
  searching, `+28 = 1` with `+5 = 0` once the camera has been heard, and only then `+5 = 1` with
  `+28 = 3`. Sending the linked state straight after the camera answers leaves it stuck half linked
  (`body +14..15 = 00 03`) and it never sends video.
- **A monitor power-on starts with a broadcast sweep** to `01:00:00:00:00:00` with no pair ID, and
  the session's counters start over. Replaying a recorded session's counters and µs token seems to
  look stale to the camera, which is one candidate explanation for the "ignores a new session"
  behaviour above.
- **The monitor acknowledges a cumulative unit position**, not packets: body `+46` is a unit number
  in 0..2047 and `+44` carries the same value with `0x8000` set. Frozen, the camera resends forever.
- **Not every packet starts a block.** A packet can begin in the middle of a block, with no `rdhM`
  header at body +16; see the note in [protocol.md](protocol.md#rdh-m-blocks-body-offset-16-then-every-block-boundary).
  The project's extractor drops such packets, which is worth checking against IDR loss.

## Why it matters

If the session handling can be made reliable, the vendor screen stops being part of the system: the
Pi could bring the cameras up itself and the original monitor could stay in a drawer. That would
remove the "original monitor must stay on" limitation and make the receiver independent of a device
that is only there to acknowledge packets.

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

- Make a fresh session acceptable to a camera that has just been talking to its own monitor. The
  vendor monitor re-links instantly in that state, so the information it needs is on the air; the
  candidates are the µs token, the session counters and the discovery sweep.
- Make the reactive search as reliable as the recorded replay. Today a single poll every 14 ms is
  used while searching, where the real monitor sends a burst of 14 copies with descending reply
  countdowns.
- Feed the acknowledgement pointer from the transport header (done) and confirm that video keeps
  advancing instead of stalling at the first packet that starts mid-block.
- Decide where this lives — the tool, or an option in `pwifi_rx.py` — and how it interacts with the
  receiver's own retransmission handling.
