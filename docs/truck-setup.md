# Truck setup: Raspberry Pi receiver + tablet in the cab

This guide turns a Raspberry Pi into the "monitor" for VK7Pro / pWiFi cameras:

- **the Pi** sits near the cameras (for example behind the rear seat or in the bed),
  - listens to the cameras with USB WiFi adapters,
  - records everything,
  - runs its own WiFi network;
- **a tablet in the cab** (Android or iPad) shows the cameras in a browser, full screen like an app;
- **your phone and laptop** can join the same network to watch live or download recordings.

```
 cameras ))) ch 14 )))  [USB WiFi adapters]
                               |
                        Raspberry Pi  -- records to SD card / SSD
                               |
                    WiFi access point "pwifi-cams" (5 GHz)
                     /           |            \
              tablet (cab)    iPhone        laptop
```

## Important: the original monitor

**Keep the original monitor powered** (it can be hidden away, it does not need to be visible).

In this system the monitor is not just a screen. It runs the link: about 130 times a second it tells the camera what it received, and the camera re-sends anything it missed. The Pi only listens.

**Tested: when the monitor is unplugged, the camera stops transmitting within seconds.** The Pi then hears nothing at all on channel 14. When the monitor gets power again, the camera reconnects on its own and the Pi picks the video back up without any action.

**Why the Pi can't take over.**
- The camera never transmits on its own. It only answers the monitor's polls; see "Link setup and keep-alive" in [protocol.md](protocol.md).
- Replacing the monitor would therefore mean the Pi *transmitting* on channel 14 (2484 MHz).
- That frequency is outside the 2.4 GHz band licence-exempt radios may use in the US, Canada and Europe (2400–2483.5 MHz).
- The original monitor is the certified device for that link; a home-built transmitter is not. This project does not transmit.

**Practical setup:**
- Put the original monitor out of sight (in the bed next to the Pi, behind a seat, or in the glovebox).
- Wire it to the same switched 12 V feed as the Pi, so both come on with the ignition.
- Use the tablet for viewing.
- After power-on the monitor reconnects to the camera within 0.1–4 s.
- **Not tested yet:** whether the monitor keeps the link up with its LCD disconnected. That would save power and space.

**If the goal is to get rid of the original monitor altogether:** the only legal route is a camera system that works on licence-exempt channels. The recording, PiP, multi-camera and web parts of this project would carry over; only the receiver would change.

## Hardware

| Part | Recommendation | Notes |
|---|---|---|
| Raspberry Pi | **Pi 4 or Pi 5** (a Pi 3B+ works for one camera) | The Pi 3B+ can make an H.264 copy of only one camera at a time, and it hit its temperature limit in testing. |
| Power | Hard-wired 12 V → 5 V converter: **5 V 3 A** for a Pi 3/4, **5 V 5 A** for a Pi 5 | Weak supplies cause undervoltage, and then reception and stability suffer. We saw this. Switch it with ignition or use a battery protector. |
| WiFi adapters (listening) | Two USB adapters: an **MT7601U** dongle, and/or an **AIC8800** dongle (e.g. Tenda) | Two adapters fill in each other's missed packets: in testing, lost video data dropped from about 100 to about 20 units per minute. See [capture-setup.md](capture-setup.md). |
| Storage | A USB SSD for recordings if you keep more than a few days | Measured: about 0.3–0.6 GB per camera per day for a mostly still scene; more with motion. |
| Cooling | A case with a fan or a heatsink case | A closed truck cab gets hot. |
| Tablet | Any recent Android tablet, or an iPad | Chrome on Android, Safari on iPad/iPhone |

**Adapter placement:** within a few metres of the cameras is plenty. Very close is worse: when a dongle hears the camera at around 0 dBm, the faster video frames fail. A USB extension cable helps to position the adapters.

## Install

On a fresh Raspberry Pi OS (64-bit, Lite is fine) with internet access during setup:

```sh
git clone https://github.com/tinic/pwifi.git
cd pwifi/pi
sudo ./install.sh --ap pwifi-cams 'choose-a-password' --aic8800
```

- `--ap SSID PASSWORD` creates the WiFi network on the Pi's built-in WiFi: 5 GHz, WPA2, Pi at 10.42.0.1, and it hands out addresses to the tablet, phone and laptop.
- `--aic8800` builds the driver for AIC8800 dongles. Leave it out if you only use MT7601U dongles. It needs to be re-run after kernel updates.

Afterwards the Pi starts everything on its own at every boot:
- `pwifi-rx`: finds the adapters, keeps them on channel 14 and rebuilds each camera's video;
- `pwifi-mediamtx`: the video server (WebRTC, RTSP, HLS) and the recorder;
- `pwifi-web`: the web app on port 80.

Check with `systemctl status pwifi-rx pwifi-mediamtx pwifi-web` and `journalctl -u pwifi-rx -f`.

## Using it

1. Connect the tablet, phone or laptop to the `pwifi-cams` WiFi.
2. Open **http://10.42.0.1/**. On a laptop, `http://<hostname>.local/` also works.
3. On the tablet, use the browser menu's **Add to Home screen**. It then opens full screen like an app.

The app offers:

- **Camera buttons:** the dot is green when the camera is streaming, yellow when it is seen without video, and red when it is offline.
- **1 / PiP / Grid:**
  - one camera full screen;
  - one camera with a second one inset (tap the inset to swap them);
  - all cameras side by side.
- **Pop out:** the browser's own picture-in-picture, so a camera stays on top while you use other apps (Android, iPhone, desktop Chrome/Safari).
- **Settings:** name each camera ("Hitch", "Trailer rear", ...), mirror the image, and turn on parking guide lines.
- **Recordings:** a list per camera; play in the browser or download as MP4.

After opening the page it can take **up to 15 seconds** before the first picture. The camera sends a full picture only every 15 seconds, and a viewer has to wait for the next one. After that the video is live.

Other players: `rtsp://10.42.0.1:8554/cam1` works in VLC and similar apps, and so does Home Assistant.

## Video formats and browsers

The cameras send H.265 (HEVC). The web app tries these in order:

1. **WebRTC with H.265:** lowest delay. Recent Safari and recent Chrome support it when the device has an HEVC hardware decoder, but this hasn't been confirmed on real devices yet.
2. **WebRTC with H.264:** the Pi converts the stream on the fly (`camN_h264`), only while someone watches. This costs CPU: one camera on a Pi 3B+, more on a Pi 4/5.
3. **HLS:** works almost everywhere, but adds 1–2 s of delay.

## Recordings

- **Where:** recordings go to `/var/lib/pwifi/recordings/camN/` as MP4 (fMP4) files, in 10-minute segments.
- **How long:** they are kept for 24 hours by default; change `recordDeleteAfter` in `/opt/pwifi/mediamtx.yml`. MediaMTX deletes by age, not by free space, so size the retention to your storage.
- **SSD:** to record to one, mount it at `/var/lib/pwifi/recordings` (owner `pwifi`).

## Multiple cameras

Each camera's frames carry its own pair ID. The receiver gives each new camera the next name (`cam1`, `cam2`, ...) and remembers the assignment in `/var/lib/pwifi/cameras.json`. We have tested with one camera so far. Please open an issue with your results if you run several.

## Troubleshooting

- **Page says "No cameras yet":**
  - Check the camera power and the adapters.
  - The page also shows how many frames each adapter hears. If an adapter shows 0, run `journalctl -u pwifi-rx`.
- **Picture turns grey with moving outlines:** packets were missed. It fixes itself at the next full picture (≤15 s). Add a second adapter or improve placement.
- **"Under-voltage" in `dmesg`, or `vcgencmd get_throttled` not `0x0`:** use a stronger supply.
- **Only the AIC8800 adapter stops after a kernel update:** re-run `sudo ./install.sh --aic8800`.
