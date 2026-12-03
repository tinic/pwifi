# Manual packet capture & offline extraction

How to verify channel-14 traffic manually with `tcpdump` and extract video from `.pcap` files using `pwifi extract`. (For normal live viewing and recording, just install the `.deb` and run `pwifi.service` — see [README.md](../README.md).)

---

## Requirements

- **Linux host** (Raspberry Pi or PC) with a USB WiFi adapter that supports monitor mode on **channel 14 (2484 MHz)**.
- **Tools:** `iw`, `tcpdump`, `pwifi` (from [GitHub Releases](https://github.com/tinic/pwifi/releases/latest) or `cargo build --release`), and `ffmpeg` / `ffplay` if playing raw H.265.

### Tested adapters

| Adapter | Chip (USB ID) | Driver | Channel 14 monitor | Packet injection | Notes |
|---|---|---|---|---|---|
| Generic "150 Mbps" USB dongle | MediaTek **MT7601U** (`148f:7601`) | in-kernel `mt7601u` | **Works** | **Works** | Recommended; works out of the box in mainline Linux. |
| Tenda USB WiFi 6 dongle | AICSemi **AIC8800D80** (`a69c:5725` → `2604:0020`) | out-of-tree `aic8800` | Works (patched) | No | Passive receive only; requires rebuilding patched driver after kernel updates. |
| Edimax EW-7811Un | Realtek **RTL8192CU / RTL8188CUS** | in-kernel `rtl8192cu` | **No** | — | Kernel refuses channel 14 ("channel is disabled"). |
| Raspberry Pi built-in | Broadcom **BCM43455** | `brcmfmac` | No (stock) | — | Reserved for Pi WiFi / AP; `pwifi` skips `brcmfmac` automatically. |

---

## Step by step

1. **Find your USB adapter** with `iw dev` (typically `wlan1` on a Raspberry Pi, since `wlan0` is built-in WiFi).

2. **Put it in monitor mode on channel 14:**

   ```sh
   sudo ./tools/monitor_ch14.sh wlan1
   ```

   This sets the regulatory domain to `JP` (`iw reg set JP`), enables monitor mode, and tunes to `2484 MHz`. Verify `iw dev wlan1 info` shows `channel 14 (2484 MHz)`.

3. **Check for pWiFi traffic** (with the camera and its monitor powered on):

   ```sh
   sudo tcpdump -i wlan1 -e -c 40
   ```

   `tcpdump` prints `addr3` as a MAC address, so the ASCII tags appear as:

   | `addr3` in `tcpdump` | ASCII | Sender |
   |---|---|---|
   | `42:4b:37:32:33:31` | `BK7231` | Camera |
   | `4d:52:36:36:31:32` | `MR6612` | Monitor |

   Or use `sudo pwifi listen --seconds 10` to print decoded cameras, pair IDs, RSSI, battery/firmware telemetry, and ready-to-use `--emulate` flags.

4. **Capture and extract video:**

   ```sh
   # Capture 60 s of radiotap frames
   sudo timeout 60 tcpdump -i wlan1 -w capture.pcap

   # List cameras in a capture with packet/loss stats
   pwifi extract capture.pcap --list

   # Extract directly to fragmented MP4 (hvc1)
   pwifi extract capture.pcap video.mp4 --mp4

   # Or extract one specific camera from a multi-camera capture
   pwifi extract capture.pcap rear.mp4 --mp4 --camera <pair_id>

   # Or extract raw Annex-B H.265
   pwifi extract capture.pcap video.h265
   ```

   Offline output starts at the first complete IDR keyframe (~every 15–18 s), so capture at least 30–60 s to guarantee at least one complete GOP.

---

## Troubleshooting

- **`iw ... set freq 2484` fails ("Invalid argument"):** Run `iw reg get` and verify `2474 - 2494` is listed. Some drivers enforce firmware regulatory tables and ignore `iw reg set JP`; try an MT7601U.
- **"Device or resource busy":** Stop `pwifi.service` or NetworkManager/wpa_supplicant from managing that interface (`90-pwifi.conf` keeps NetworkManager off common monitor-mode drivers).
- **Only small frames, no 552/1064/1576-byte video frames:** The camera only streams video while linked to a powered monitor (or `pwifi`'s monitor emulator — see [monitor-emulation.md](monitor-emulation.md)).
- **Grey picture / missing keyframes in passive captures:** A passive sniffer cannot request retransmissions for packets it misses. Move the dongle closer, use an extension cable/better antenna, or use monitor emulation on an MT7601U so the camera retransmits missed units directly to your dongle.
- **Nothing on channel 14, only small frames on channel 11:** Your system may use a different channel. Scan 2.4 GHz:

  ```sh
  for f in 2412 2437 2462 2472 2484; do
    iw dev wlan1 set freq $f
    echo -n "$f MHz: "
    timeout 3 tcpdump -i wlan1 -c 200 -e 2>/dev/null | grep -c 42:4b:37 || true
  done
  ```

---

## Channel 14 note

Passive monitor mode and `tcpdump` never transmit; setting `iw reg set JP` only allows the Linux driver to listen on the frequency the camera already uses. See [monitor-emulation.md](monitor-emulation.md) regarding regulations if you enable transmitting monitor emulation.
