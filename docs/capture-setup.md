# Capture setup

How to get a Linux machine to receive the camera's video frames.

## What you need

- **A Linux machine.** A Raspberry Pi is fine; tested on a Pi 3B+ running Raspberry Pi OS / Debian trixie, kernel 6.18.
- **A USB WiFi adapter that supports monitor mode and can tune to channel 14.**
- **Tools:** `iw`, `tcpdump`, `pwifi` (built with `cargo build --release`), and `ffmpeg` / `ffplay` for playback.

### Adapters

| Adapter | Chip (USB ID) | Driver | Channel 14 monitor | Packet injection | Notes |
|---|---|---|---|---|---|
| Generic "150Mbps" USB dongle | MediaTek/Ralink **MT7601U** (`148f:7601`) | in-kernel `mt7601u` | **Works** | **Works** | Recommended. Receives cleanly and supports `--emulate` out of the box in mainline Linux. |
| Tenda USB WiFi 6 dongle | AICSemi **AIC8800D80** (`a69c:5725` → `2604:0020`) | out-of-tree `aic8800` | Works (patched) | No | Passive receive only; requires a patched out-of-tree driver rebuilt after kernel updates. |
| Edimax EW-7811Un | Realtek **RTL8192CU / RTL8188CUS** | in-kernel `rtl8192cu` | **No** | — | Kernel refuses channel 14 ("channel is disabled"). |
| Raspberry Pi built-in | Broadcom **BCM43455** | `brcmfmac` | No (stock) | — | Reserved for the Pi's WiFi / AP; `pwifi` skips `brcmfmac` automatically. |

If you try another adapter, please report whether it works.

## Step by step

1. Plug in the adapter and find its interface name with `iw dev`. It is usually `wlan1` on a Pi, because `wlan0` is the built-in WiFi.

2. Switch it to monitor mode on channel 14:

   ```sh
   sudo ./tools/monitor_ch14.sh wlan1
   ```

   The script sets the regulatory domain to Japan (`iw reg set JP`), the only country where channel 14 exists. It then puts the interface into monitor mode and tunes it to 2484 MHz. Check that the output says `channel 14 (2484 MHz)`.

3. Make sure the camera system is on and showing a picture on its monitor. Then look at the traffic:

   ```sh
   sudo tcpdump -i wlan1 -e -c 40
   ```

   You should see a few hundred frames per second. tcpdump prints the `addr3` field as if it were a MAC address, so the text tags show up as these "MACs":

   | Shown as | Is ASCII | Sent by |
   |---|---|---|
   | `42:4b:37:32:33:31` | `BK7231` | the camera |
   | `4d:52:36:36:31:32` | `MR6612` | the monitor |

   If you see those, you have a pWiFi system.

4. Record some video and extract it with `pwifi extract`:

   ```sh
   sudo timeout 60 tcpdump -i wlan1 -w capture.pcap
   pwifi extract capture.pcap video.mp4 --mp4
   ```

   Or extract raw Annex-B H.265 (or list all cameras in a multi-camera capture with `--list` / select one with `--camera <pair_id>`):

   ```sh
   pwifi extract capture.pcap video.h265
   ffmpeg -flags2 +showall -f hevc -framerate 30 -i video.h265 -c copy -tag:v hvc1 video.mp4
   ```

   To watch live instead of using `tcpdump`, run `sudo pwifi run` and open `http://<host>/` (or `rtsp://<host>:8554/cam1`).

   Output starts at the next key frame. Key frames come every ~15–18 seconds, so in offline captures **expect up to ~18 seconds before the first IDR**.

## Troubleshooting

- **`iw ... set freq 2484` fails with "Invalid argument", or `iw dev` doesn't show channel 14.**
  - The regulatory domain didn't change. Run `iw reg get` and check for a `2474 - 2494` line.
  - Some drivers keep their own regulatory settings and ignore `iw reg set`. Try another adapter.
- **"Device or resource busy" when changing the channel.** Another interface on the same adapter is up, or NetworkManager/wpa_supplicant is using it. Take the other interface down or stop those services.
- **Only small frames, no 552/1576-byte ones.** The camera isn't streaming. It probably only sends video while its monitor is on and paired with it.
- **Picture goes grey with moving outlines.** The sniffer missed a frame, and the decoder keeps going on a grey reference until the next key frame (up to 15 s). Put the adapter closer to the camera, or use a better antenna. Combining two adapters is on the roadmap.
- **Nothing on channel 14, but small frames on channel 11.** Your system may run video on another channel. Scan the band and tell us what you find:

  ```sh
  for f in 2412 2437 2462 2472 2484; do iw dev wlan1 set freq $f; echo $f; timeout 3 tcpdump -i wlan1 -c 200 -e 2>/dev/null | grep -c 42:4b:37; done
  ```

## A note on channel 14

Transmitting on channel 14 is not allowed in most countries. This setup only **listens**: monitor mode sends nothing. Setting the regulatory domain to JP is needed only so the driver will tune there. Use this to receive your own camera.
