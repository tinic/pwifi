# Truck setup: Raspberry Pi + in-cab tablet

This guide covers installing `pwifi` on a Raspberry Pi mounted near your cameras (behind the rear seat, in the bed, or in a trailer) and viewing the live HUD on a tablet or phone in the cab.

```
 cameras ))) ch 14 )))  [USB WiFi adapter (MT7601U)]
                               |
                        Raspberry Pi  ── records fMP4 to SD / SSD
                               |
                    5 GHz WiFi AP "pwifi-cams" (10.42.0.1)
                     /           |            \
              tablet (cab)     phone        laptop
```

---

## Hardware & placement

| Part | Recommendation | Notes |
|---|---|---|
| **Raspberry Pi** | **Pi 3B+, Pi 4, or Pi 5** (64-bit) | Native H.265 streaming uses ~1.3% total CPU and ~3.3 MB RAM on a Pi 3B+. On-demand H.264 fallback (only for browsers without HEVC) uses more CPU — 1 camera on a Pi 3B+, multiple on a Pi 4/5. |
| **Power** | Hard-wired 12 V → 5 V buck converter (**5 V 3 A** for Pi 3/4, **5 V 5 A** for Pi 5) | Weak supplies cause undervoltage and WiFi dropouts. Wire to switched ignition or a low-voltage cutoff. |
| **USB WiFi adapter** | **MT7601U** (`148f:7601`, generic "150 Mbps" USB dongle) | Mainline Linux driver, tunes to channel 14 (`iw reg set JP`), and supports packet injection for monitor emulation with 0 lost units. Any other single USB adapter supporting channel-14 monitor mode works for passive listening (`--iface` to override). |
| **Storage** | SD card or USB SSD | ~0.3–0.6 GB per camera per day on a mostly static scene; more with motion. Automatic cleanup prunes oldest files at **80% disk usage**. |
| **Cooling** | Heatsink case or small fan | Cab/trunk interiors get hot in summer. |
| **Display** | Android tablet or iPad/iPhone | Chrome on Android, Safari on iOS/iPadOS. |

**Dongle placement:** A few metres from the camera is ideal. Placing the dongle right on top of the camera (~0 dBm RSSI) can overload the receiver front end; a short USB extension cable helps position it cleanly.

---

## Install on Raspberry Pi OS (64-bit)

1. Download the latest `arm64` `.deb` from [**GitHub Releases**](https://github.com/tinic/pwifi/releases/latest) and install it:

   ```sh
   sudo apt install ./pwifi_*_arm64.deb
   ```

   This installs `/usr/bin/pwifi`, keeps NetworkManager off USB monitor dongles, and enables `pwifi.service` on boot.

2. *(Optional)* Broadcast a 5 GHz WPA2 WiFi network (`10.42.0.1`) from the Pi's built-in `wlan0` for your tablet and phone:

   ```sh
   sudo pwifi-setup-ap pwifi-cams 'choose-a-password'
   ```

3. Verify the service is running:

   ```sh
   systemctl status pwifi
   journalctl -u pwifi -f
   ```

Optional CLI flags (e.g. `--iface`, `--retain-hours`, `--segment-secs`, `--emulate`) can be set in `/etc/default/pwifi` as `PWIFI_ARGS="..."` (preserved across `.deb` upgrades).

---

## Passive mode vs. without the vendor monitor

Because pWiFi cameras only transmit when polled by a monitor:

- **Passive mode (default):** Leave the original vendor monitor powered (tucked behind a seat or in the bed on switched 12 V). The Pi only listens and never transmits.
- **Monitor emulation (optional):** Leave the original monitor unplugged and let `pwifi` poll your camera(s) directly:
  1. Power on the vendor monitor and camera(s) once for a few seconds while `pwifi` is running so identities are auto-learned into `/var/lib/pwifi/learned.json`.
  2. Turn off the vendor monitor, open **Settings** in the HUD, and toggle **Run without vendor screen** on for each camera.
  3. See [monitor-emulation.md](monitor-emulation.md) for CLI options, tuning details, and local radio regulation notes.

---

## Using the in-cab HUD

1. Join the `pwifi-cams` WiFi network on your tablet or phone.
2. Open **`http://10.42.0.1/`** (or **`http://<hostname>.local/`** on a LAN).
3. Use the browser menu's **Add to Home screen** to launch full screen like a native kiosk app.

HUD controls:
- **Full-bleed stage:** Tap the video to show/hide the bottom dock (auto-hides after 5 s); swipe left/right to switch cameras when multiple are online.
- **Top telemetry pills:** Live status dot + camera name + FPS, 3-cell battery + solar indicator, and RSSI signal bars.
- **Bottom dock:** **Guides** (parking lines), **Mirror** (left/right), **Flip** (up/down), **Fill / Fit**, **Single / PiP / Grid** layout (when >1 camera is online; tap the PiP inset to swap), **Rec** (recordings), **Set** (settings), and **Full** (fullscreen).
- **Settings:** Camera label, mirror/flip/guides, **Run without vendor screen** toggle, live **Camera sensor (ISP)** controls (brightness, contrast, saturation, 50 Hz anti-flicker when emulating), and on-screen CSS brightness/contrast.
- **Recordings:** Play, download, delete individual clips, or **Clear all** for a camera, with a live disk-usage meter.

Live startup takes `<1 s` via cached GOP replay (no waiting 15–18 s for the next keyframe). External players (VLC, Home Assistant, Frigate, NVRs) can connect to **`rtsp://10.42.0.1:8554/cam1`** (`cam2`, …).

---

## Browser playback paths

The cameras stream `1280×720` H.265 (HEVC) at 30 fps. The HUD automatically selects:
1. **WebSocket H.265 MSE (`/ws/camN`):** Zero transcoding, lowest CPU and latency on devices with hardware HEVC decoding.
2. **WebSocket H.264 MSE (`/ws/camN_h264`):** On-demand `ffmpeg` transcode started only while a non-HEVC browser is connected (stops automatically 10 s after disconnect).
3. **Native fMP4 HLS (`/hls/camN/index.m3u8`):** Fallback for browsers without MSE.

---

## Recordings & storage

- **Location:** `/var/lib/pwifi/recordings/camN/` as crash-safe 10-minute fragmented MP4 files (`--segment-secs 600`).
- **Automatic cleanup:** Kept for 24 hours by default (`--retain-hours 24`, or `0` to disable recording), and oldest files across all cameras are automatically deleted whenever disk usage reaches **80%**.
- **USB SSD:** Mount it at `/var/lib/pwifi/recordings` for longer retention.

---

## Multiple cameras

- **Passive mode:** Every camera is discovered automatically by its 4-byte pair ID, assigned a persistent name (`cam1`, `cam2`, …) in `/var/lib/pwifi/cameras.json`, and given its own reassembler, recorder, live stream, RTSP path, and HUD tile.
- **Monitor emulation mode:** Auto-learn each camera once from the vendor monitor, then enable **Run without vendor screen** for every camera in Settings (or pass repeatable `--emulate <addr1>,<pair_id>,<slot>` flags in `/etc/default/pwifi`). `pwifi` polls all enabled cameras round-robin on the single USB adapter.

---

## Troubleshooting

- **HUD shows `"Waiting for camera"`:**
  - Verify the camera has power and the USB dongle is plugged in.
  - Run `journalctl -u pwifi -n 50` to check that the adapter tuned to channel 14 (`2484 MHz`).
  - If running passively, ensure the vendor monitor is powered on; if emulating, ensure the vendor monitor is powered **off**.
- **Brief picture glitches (passive mode):** RF packet loss recovers at the next keyframe (~15–18 s). Improve dongle placement or enable monitor emulation on an MT7601U so missed packets are retransmitted.
- **Undervoltage warnings (`dmesg` or `vcgencmd get_throttled` ≠ `0x0`):** Upgrade the 5 V power supply or cable.
