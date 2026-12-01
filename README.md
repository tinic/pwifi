# pwifi: watch your VEKOOTO VK7Pro wireless backup camera on a PC

This project receives the video from a **VEKOOTO VK7Pro wireless backup camera** on an ordinary Linux computer, with a cheap USB WiFi adapter. It doesn't touch the camera or its monitor: it just listens. The same approach will likely work for other wireless cameras built on **Mars Semiconductor "pWiFi"** chips.

The goals:

1. Decode the camera's video on a Linux machine. **Working.**
2. Run a small streaming server that hands the video to other programs (VLC, Home Assistant, NVR software). **Working** (RTSP, WebRTC and HLS through MediaMTX).
3. Run a local web page that shows the live camera view in a browser. **Working:**
   - live view, picture-in-picture, a grid of cameras;
   - recordings;
   - an H.264 copy for browsers without H.265.

**Want a tablet in your truck instead of the original screen?** See [docs/truck-setup.md](docs/truck-setup.md). A Raspberry Pi listens to the cameras, records, and runs its own WiFi for a tablet, phone and laptop. It installs with one command.

## Is this my hardware?

We are working with the **VEKOOTO VK7Pro**, a wireless reversing camera kit for RVs, trailers, vans and trucks: a monitor plus up to four wireless cameras. Inside the camera:

| Part | Chip marking | Actually is |
|---|---|---|
| Main processor | Mars **MR6682A** | Fullhan FH88xx camera SoC (ARM + H.265 encoder) |
| WiFi radio | Mars **MR7917A**-32M | Beken **BK7231N** |
| Flash | BoyaMicro BY25Q32 | 4 MB SPI NOR |

You probably have the same kind of system if any of these are true:

- your camera or monitor says **pWiFi**, or has a **Mars Semiconductor** chip (MR66xx / MR79xx);
- the monitor shows a firmware version like `V0.33-250220`;
- a WiFi sniffer on **channel 14 (2484 MHz)** shows frames tagged `BK7231` or `MR6612`. tcpdump prints these as the addresses `42:4b:37:32:33:31` and `4d:52:36:36:31:32`. See [docs/capture-setup.md](docs/capture-setup.md) for how to look.

Other brands selling digital wireless backup cameras, baby monitors or security cameras with Mars chips are good candidates. If you try this on something else, please open an issue and tell us what happened.

## What we found, in plain words

- **The camera talks to its monitor over normal WiFi**, standard 802.11g, but on **channel 14**. Channel 14 is only legal in Japan, so normal WiFi gear never listens there.
- **No encryption.** The video is in plain data frames that any WiFi adapter in monitor mode can receive.
- **The video is H.265 (HEVC), 1280×720 at 30 frames per second**, cut into chunks inside a small home-grown packet format. [docs/protocol.md](docs/protocol.md) describes the format byte by byte.
- **`tools/pwifi_extract.py` turns a WiFi capture into a normal H.265 video stream** that ffmpeg, VLC or ffplay can play.

It took a while to get there. [docs/sdr.md](docs/sdr.md) has the story, including the SDR detour, and [docs/hardware.md](docs/hardware.md) has the teardown and firmware notes.

## Quick start

You need:
- a Linux machine (a Raspberry Pi works);
- a USB WiFi adapter that can do monitor mode on channel 14. Tested: any **MT7601U** dongle, the cheap "150 Mbps" kind;
- `iw`, `tcpdump`, `python3` and `ffmpeg`.

```sh
git clone https://github.com/tinic/pwifi.git
cd pwifi

# 1. put the adapter (here wlan1) into monitor mode on channel 14
sudo ./tools/monitor_ch14.sh wlan1

# 2. turn the camera system on, then record a minute
sudo timeout 60 tcpdump -i wlan1 -w capture.pcap

# 3. pull the video out and make an MP4
python3 tools/pwifi_extract.py capture.pcap -o video.h265
ffmpeg -flags2 +showall -f hevc -framerate 30 -i video.h265 -c copy -tag:v hvc1 video.mp4
```

Or watch it live:

```sh
sudo tcpdump -i wlan1 -U -w - | python3 tools/pwifi_extract.py - | ffplay -flags2 +showall -f hevc -framerate 30 -
```

The picture starts at the next key frame, so **wait up to 15 seconds** for the first image. [docs/capture-setup.md](docs/capture-setup.md) has more detail and troubleshooting.

### More than one camera

Each camera streams on its own 512-byte unit counter, so a capture with two cameras on the air cannot be poured into one file. The extractor keeps them apart by the pair ID in addr2:

```sh
# what is on the air?
python3 tools/pwifi_extract.py capture.pcap --list
# pair id    packets  frames  written    idr broken retrans     lost
# 1a2b3c4d        64      12       10      2      1       3        0
# 5e6f7a8b        61      11        9      1      0       2        0

# one camera only, to a name you choose
python3 tools/pwifi_extract.py capture.pcap --camera 1a2b3c4d -o cam1.h265

# or all of them: the first camera gets the name you gave, the rest get a -<pair id> suffix
python3 tools/pwifi_extract.py capture.pcap -o video.h265    # video.h265, video-5e6f7a8b.h265
```

`--camera` takes the hex pair ID (`--list` prints it) and a prefix is enough. On stdout only one stream fits, so a second camera is reported and skipped: pass `--camera` or write to files.

Need H.264 instead (for example for a browser that can't play H.265)? Re-encode with:

```sh
ffmpeg -flags2 +showall -f hevc -framerate 30 -i video.h265 -c:v libx264 -preset veryfast video_h264.mp4
```

## Known limitations

- **The original monitor must stay on** (it can be hidden).
  - It runs the radio link: it acknowledges what it received, and the camera resends what was lost.
  - Tested: unplug the monitor and the camera goes silent at once. It resumes when the monitor comes back.
  - The camera only ever transmits in reply windows that the monitor hands out; see "Link setup and keep-alive" in [docs/protocol.md](docs/protocol.md).
  - This project only listens. See [docs/truck-setup.md](docs/truck-setup.md).
- **Missed packets turn the picture grey.**
  - The camera sends a full picture only about every 15 seconds; every other frame is a small update to the previous one.
  - If the sniffer misses a frame that the real monitor got, the updates that follow have nothing to build on, so the picture goes grey with moving outlines until the next full picture.
  - Key frames are hit hardest: in a 3-minute test with two dongles merged, 4 of 13 key frames came out incomplete, against 2 of about 5,400 other frames.
  - A better antenna, a shorter distance, or two adapters merged together helps; see "What a listener loses" in [docs/protocol.md](docs/protocol.md).
- **Several cameras.** The monitor has four camera slots and both the Pi receiver and the extractor separate cameras by pair ID (`--list`, `--camera`, one file per camera), but only one camera has been tried.
- **Receive only.** This never transmits, so it can't change channels, request a key frame, or control the camera.

## Roadmap

- [x] Identify the radio link (802.11g, channel 14)
- [x] Work out the video packet format
- [x] Extract a playable H.265 stream, from a file or live
- [x] Merge two or more adapters live to fill in missed packets (`pi/pwifi_rx.py`)
- [x] Split several cameras by pair ID (cam1, cam2, ...) in the receiver and in the extractor (`--list`, `--camera`, one file per camera). Not yet tested with more than one camera.
- [x] Streaming server: H.265 as-is, plus an on-demand H.264 copy (MediaMTX)
- [x] Web app for tablet/phone/laptop: live view, PiP, grid, recordings, guide lines
- [x] Raspberry Pi packaging: systemd services, access point, one-command install (`pi/install.sh`)
- [x] Work out how the monitor starts and keeps the link (four camera slots, reply-window polling; [protocol.md](docs/protocol.md))
- [x] Measure what a listener loses with one and two dongles ([protocol.md](docs/protocol.md))
- [ ] Recover more of broken key frames (partial decode, combining damaged copies)
- [ ] Check whether the monitor keeps the link with its LCD disconnected
- [ ] Show "monitor off: no camera link" in the web app
- [ ] Test the web app on more phones and tablets (H.265 support differs between browsers)
- [x] Find out what the camera does when its original monitor is off: it stops sending

## Repository layout

| Path | What |
|---|---|
| `tools/pwifi_extract.py` | pcap (file or live pipe) → H.265 stream, one stream per camera (stdlib only, no dependencies). |
| `pi/` | The Raspberry Pi receiver/recorder/web app: `install.sh`, `pwifi_rx.py`, `pwifi_web.py`, `web/`, MediaMTX config, systemd units, AIC8800 driver build |
| `docs/truck-setup.md` | Hardware, install and use of the Pi + tablet setup |
| `tools/monitor_ch14.sh` | Puts a WiFi adapter into monitor mode on channel 14 |
| `tools/sdr/` | SDR tools used during the investigation (Pluto capture, 802.11a/g decoder) |
| `docs/protocol.md` | The air protocol and video packet format |
| `docs/capture-setup.md` | Adapter setup, tested adapters, troubleshooting |
| `docs/hardware.md` | Chips, flash layout, firmware notes |
| `docs/sdr.md` | How this was figured out with an SDR |

We don't publish captures or firmware dumps. Captures contain your camera's picture and device IDs, and the firmware is the manufacturer's copyrighted code. If you share captures in an issue, remember they show whatever the camera was pointing at.

## Legal

This only receives radio signals from your own equipment. Monitor mode does not transmit. Channel 14 is used here only for listening, and the regulatory domain is switched to Japan only so the driver will tune to it. Check your local rules. Not affiliated with VEKOOTO, Mars Semiconductor, Fullhan or Beken.

## License

MIT, see [LICENSE](LICENSE).
