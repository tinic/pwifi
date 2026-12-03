# Truck setup: Raspberry Pi receiver + tablet in the cab

This guide turns a Raspberry Pi into a receiver, recorder, and browser HUD for VK7Pro / pWiFi cameras:

- **the Pi** sits near the cameras (for example behind the rear seat or in the bed),
  - listens to the cameras on channel 14 using a single USB WiFi adapter,
  - optionally replaces the original vendor monitor via built-in monitor emulation,
  - continuously records 10-minute fMP4 segments to SD card or USB SSD,
  - serves the full-bleed touch web HUD (`:80`) and RTSP streams (`:8554`),
  - optionally broadcasts its own 5 GHz WiFi access point (`10.42.0.1`);
- **a tablet in the cab** (Android or iPad) shows the cameras full screen in a browser like an app;
- **your phone and laptop** can join the same network to watch live or download recordings.

```
 cameras ))) ch 14 )))  [USB WiFi adapter (e.g. MT7601U)]
                               |
                        Raspberry Pi  -- records to SD card / SSD
                               |
                    WiFi access point "pwifi-cams" (5 GHz)
                     /           |            \
              tablet (cab)    iPhone        laptop
```

## Passive mode vs. running without the original monitor

In this system the camera never transmits on its own — it only answers the monitor's channel-14 polls. You have two choices:

1. **Passive mode (default):** keep the original vendor monitor powered (it can be tucked behind a seat or in the bed on the same switched 12 V feed). The Pi only listens and never transmits.
2. **Monitor emulation (optional):** leave the original monitor unplugged and let `pwifi` run the channel-14 link itself (requires an adapter that supports packet injection, such as an MT7601U).
   - Power on the original monitor and camera together for a few seconds while `pwifi` is running so `pwifi` auto-learns the camera's identity into `/var/lib/pwifi/learned.json`.
   - Turn off the vendor monitor, open **Settings** in the web HUD, and turn on **Run without vendor screen** (or pass `--emulate` in `/etc/default/pwifi`).
   - **Legal note:** channel 14 (2484 MHz) is outside the 2.4 GHz licence-exempt band in the US, Canada, and Europe. Passive listening does not transmit; monitor emulation does. Check your local radio regulations before enabling it.

See [monitor-emulation.md](monitor-emulation.md) for protocol and tuning details.

## Hardware

| Part | Recommendation | Notes |
|---|---|---|
| Raspberry Pi | **Pi 3B+, Pi 4, or Pi 5** (64-bit) | Native H.265 streaming uses ~1–2% CPU on a Pi 3B+ (~3.3 MB RAM). On-demand H.264 transcoding (only for browsers without HEVC) uses more CPU — one camera at a time on a Pi 3B+, more on a Pi 4/5. |
| Power | Hard-wired 12 V → 5 V converter: **5 V 3 A** for a Pi 3/4, **5 V 5 A** for a Pi 5 | Weak supplies cause undervoltage, which hurts WiFi stability. Switch it with ignition or use a battery protector. |
| USB WiFi adapter | **MT7601U** (`148f:7601`, generic "150 Mbps" USB dongle) | Supported in mainline Linux, tunes to channel 14 (`iw reg set JP`), and supports packet injection for monitor emulation with 0 lost units in testing. Any other single USB adapter that supports channel-14 monitor mode also works for passive listening (`--iface` to override). |
| Storage | SD card or USB SSD for recordings | Roughly 0.3–0.6 GB per camera per day for a mostly still scene; more with motion. |
| Cooling | Heatsink case or small fan | A closed cab gets hot in summer. |
| Tablet | Any recent Android tablet or iPad | Chrome on Android, Safari on iPad/iPhone. |

**Adapter placement:** within a few metres of the cameras is plenty. Extremely close (around 0 dBm RSSI) can overload the front end and cause packet errors; a short USB extension cable helps position the dongle cleanly.

## Install

### Option A — Prebuilt `.deb` package (Recommended)

On Raspberry Pi OS (64-bit, Lite is fine), download the latest `arm64` `.deb` from [GitHub Releases](https://github.com/tinic/pwifi/releases/latest) and install it:

```sh
sudo apt install ./pwifi_*_arm64.deb
```

Optional: create a 5 GHz WPA2 WiFi access point (`10.42.0.1`) on the Pi's built-in `wlan0` with DHCP for your tablet, phone, and laptop:

```sh
sudo pwifi-setup-ap pwifi-cams 'choose-a-password'
```

### Option B — Build from source

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
./packaging/build-deb.sh --arch arm64 --binary target/aarch64-unknown-linux-musl/release/pwifi
```

Installing the package places `/usr/bin/pwifi`, keeps NetworkManager off the USB WiFi monitor dongle, and enables the single `pwifi.service` systemd unit.

Check status and logs with:

```sh
systemctl status pwifi
journalctl -u pwifi -f
```

Optional CLI flags (such as `--iface`, `--retain-hours`, or `--emulate ...`) can be placed in `/etc/default/pwifi` as `PWIFI_ARGS="..."`.

## Using it

1. Connect the tablet, phone, or laptop to the `pwifi-cams` WiFi.
2. Open **http://10.42.0.1/** (or `http://<hostname>.local/` on a LAN).
3. On the tablet, use the browser menu's **Add to Home screen** so it launches full screen like an app.

The full-bleed touch HUD includes:

- **Auto-hiding bottom dock:** tap the video to show/hide controls; swipe left/right to switch cameras when multiple are online.
- **Top telemetry pills:** camera status + FPS, 3-cell battery + solar indicator, and RSSI signal bars.
- **Layouts (1 / PiP / Grid):** single camera full screen, picture-in-picture (tap inset to swap), or multi-camera grid; **Fill / Fit** scaling; **Pop out** browser PiP.
- **Mirror, Flip, Guides:** horizontal mirror, vertical flip, and parking guide lines per camera.
- **Settings:** camera label, monitor emulation toggle (**Run without vendor screen**), live camera hardware sensor controls (brightness / contrast / saturation / 50 Hz anti-flicker when emulating), and on-screen display adjustments.
- **Recordings:** browse, play, or download recorded MP4 clips per camera.

Startup is `<1 s` thanks to cached GOP replay (the server immediately delivers the latest keyframe + frames up to live so you don't wait 15 seconds for the next IDR).

Other players: `rtsp://10.42.0.1:8554/cam1` works in VLC, Home Assistant, Frigate, and standard NVRs.

## Video formats and browsers

The cameras send 1280×720 H.265 (HEVC) at 30 fps. The web app selects the best path automatically:

1. **WebSocket H.265 MSE (`/ws/camN`):** zero transcoding, lowest CPU and latency on Chrome, Edge, and Safari devices with hardware HEVC decoding.
2. **WebSocket H.264 MSE (`/ws/camN_h264`):** automatic on-demand `ffmpeg` transcode only while a browser without HEVC support is watching (stops automatically 10 s after the last viewer disconnects).
3. **Native fMP4 HLS (`/hls/camN/index.m3u8`):** fallback for Safari/iOS browsers without MSE.

## Recordings

- **Where:** `/var/lib/pwifi/recordings/camN/` as crash-safe fragmented MP4 files, rotated every 10 minutes (`--record-segment-secs`).
- **Retention & disk protection:** recordings are kept for 24 hours by default (`--retain-hours <hours>`, `0` disables recording), and the oldest recordings across all cameras are automatically pruned whenever disk usage reaches **80%**. You can also delete individual clips or clear recordings from the **Recordings** dialog in the web HUD.
- **USB SSD:** mount it at `/var/lib/pwifi/recordings`.

## Multiple cameras

- **Passive mode (with vendor monitor):** fully supported. Each camera has its own pair ID, gets a persistent name (`cam1`, `cam2`, ...) in `/var/lib/pwifi/cameras.json`, and gets its own reassembler, recorder, live stream, RTSP path, and HUD tile (Single / PiP / Grid).
- **Monitor emulation mode (without vendor monitor):** fully supported. Auto-learn each camera once from the vendor monitor into `/var/lib/pwifi/learned.json`, then toggle **Run without vendor screen** ON for every camera you want to run in Settings (or pass repeatable `--emulate <addr1>,<pair_id>,<slot>` flags in `/etc/default/pwifi`). `pwifi` polls all enabled camera slots round-robin on the single WiFi adapter with independent per-camera link state, ACK bitmaps, and ISP sensor controls.

## Troubleshooting

- **Page says "No cameras yet":**
  - Check camera power and that the USB adapter is plugged in.
  - Run `journalctl -u pwifi -n 50` to confirm the interface tuned to channel 14 (`2484 MHz`).
- **Picture glitches briefly:** RF packet loss; recovers cleanly at the next key frame (~15–18 s). Improve dongle placement or antenna.
- **"Under-voltage" in `dmesg`, or `vcgencmd get_throttled` not `0x0`:** use a stronger 5 V supply.
