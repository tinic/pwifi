# Capture setup

How to get a Linux machine to receive the camera's video frames.

## What you need

- **A Linux machine.** A Raspberry Pi is fine; we used a Pi 3B+ running Raspberry Pi OS / Debian trixie, kernel 6.18.
- **A USB WiFi adapter that supports monitor mode and can tune to channel 14.**
- **Packages:** `iw`, `tcpdump`, `python3` and `ffmpeg` (for playback): `sudo apt install iw tcpdump python3 ffmpeg`.

### Adapters

| Adapter | Chip (USB ID) | Driver | Channel 14 monitor | Notes |
|---|---|---|---|---|
| Generic "150Mbps" USB dongle | MediaTek/Ralink **MT7601U** (`148f:7601`) | in-kernel `mt7601u` | **Works** | Receives about 98.6% of the camera's frames with the dongle a few metres away. This is what we use. |
| Tenda USB WiFi 6 dongle | AICSemi **AIC8800D80** (`a69c:5725` storage mode → `a69c:8d80` → `2604:0020`) | out-of-tree aic8800 (build with `pi/aic8800/build.sh`) | **Works** | Needs the two driver fixes in `build.sh`. With a good power supply it receives about as well as the MT7601U (3% vs 2.6% packets missed); with the two merged, lost video data drops about 5×. |
| Edimax EW-7811Un | Realtek RTL8188CUS | in-kernel `rtl8192cu` | Not tested yet | Monitor mode works on channel 11 |
| Raspberry Pi built-in | Broadcom BCM43455 | brcmfmac + nexmon | Not tested yet | Needs nexmon firmware for monitor mode |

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

4. Record some video:

   ```sh
   sudo timeout 60 tcpdump -i wlan1 -w capture.pcap
   python3 tools/pwifi_extract.py capture.pcap -o video.h265
   ffmpeg -flags2 +showall -f hevc -framerate 30 -i video.h265 -c copy -tag:v hvc1 video.mp4
   ```

   Or watch it live:

   ```sh
   sudo tcpdump -i wlan1 -U -w - | python3 tools/pwifi_extract.py - | ffplay -flags2 +showall -f hevc -framerate 30 -
   ```

   Output starts at the next key frame. Key frames come about every 15 seconds, so **expect up to 15 seconds of nothing at first**.

## Troubleshooting

- **`iw ... set freq 2484` fails with "Invalid argument", or `iw dev` doesn't show channel 14.**
  - The regulatory domain didn't change. Run `iw reg get` and check for a `2474 - 2494` line.
  - Some drivers keep their own regulatory settings and ignore `iw reg set`. Try another adapter.
- **"Device or resource busy" when changing the channel.** Another interface on the same adapter is up, or NetworkManager/wpa_supplicant is using it. Take the other interface down or stop those services.
- **Only small frames, no 552/1576-byte ones.** The camera isn't streaming. It probably only sends video while its monitor is on and paired with it.
- **Picture goes grey with moving outlines.** The sniffer missed a frame, and the decoder keeps going on a grey reference until the next key frame (up to 15 s). Put the adapter closer to the camera, or use a better antenna. Combining two adapters is on the roadmap.
- **Two cameras and the picture is a mess of two scenes.** A capture with both cameras on the air carries two independent unit counters. `pwifi_extract.py --list` shows the pair IDs and `--camera <id>` pulls out one of them; without it, file outputs are split per camera automatically.
- **Nothing on channel 14, but small frames on channel 11.** Your system may run video on another channel. Scan the band and tell us what you find:

  ```sh
  for f in 2412 2437 2462 2472 2484; do iw dev wlan1 set freq $f; echo $f; timeout 3 tcpdump -i wlan1 -c 200 -e 2>/dev/null | grep -c 42:4b:37; done
  ```

## A note on channel 14

Transmitting on channel 14 is not allowed in most countries. This setup only **listens**: monitor mode sends nothing. Setting the regulatory domain to JP is needed only so the driver will tune there. Use this to receive your own camera.
