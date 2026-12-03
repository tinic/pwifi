# Hardware & firmware notes

What is inside the VEKOOTO VK7Pro camera and where key functions live in the firmware. You do not need any of this to run `pwifi`; it is documented here for people with similar Mars pWiFi hardware or doing further reverse engineering.

---

## Camera board

| Part | Marking | What it is |
|---|---|---|
| **Main SoC** | **Mars MR6682A-88N** | Rebadged **Fullhan FH88xx** camera SoC: ARM Cortex-A7 running RT-Thread 3.2.0 + ARC ("HHE") H.264/H.265 encoder core (firmware lists FH8852/8856/8858 variants). |
| **WiFi radio** | **MARS MR7917A-32M** (under RF shield) | Rebadged **Beken BK7231N**: 2.4 GHz 802.11b/g/n connected to the SoC over SPI. |
| **SPI flash** | **BoyaMicro BY25Q32EST** | 4 MB NOR flash storing bootloader, RT-Thread application, and pairing record. |
| **Image sensor** | **GC2053** (from firmware) | 2 MP sensor; encoded stream is `1280×720` H.265. |

Evidence confirming `MR7917A = BK7231N` in the camera application: driver symbols `bk7231n_init`, `bk7231n_slave_gpio_isr`, `Get bk7231n ver`, radio version `MR7917A_TX_V0.1-221205`, standard 802.11b/g rate table (`DSSS_1M` … `OFDM_54M`), and `change ch to 14`.

The monitor identifies itself as `MR6612` in `addr3` of every poll frame.

---

## Camera SPI flash layout (`BY25Q32`, 4 MB)

Read off-board with an XGecu T56 programmer. The dump is copyrighted vendor firmware and is not included in this repository.

| Flash offset | Content |
|---|---|
| `0x000000` | First-stage boot header (magic `2BL*OABD`) |
| `0x040000` | Plain-text U-Boot environment (`bootcmd=sf probe 0;sf read a0000000 a0010 150000;go a0000000`) |
| `0x080000` | U-Boot 2010.06 |
| `0x0a0010 – 0x0fd010` | Uncompressed ARM boot stub + LZO decompressor (loaded at `0xA0000000`) |
| `0x0fd010 – 0x199b80` | `lzop` container (`.seg2.bin.tmp`, LZO1X, magic `\x89LZO`) — decompresses to the 1.27 MB RT-Thread application loaded at **`0xA005C000`** |
| `0x199b80 – 0x1f0000` | Stale tail copies of the LZO container, then unused flash |
| `0x1f0000 – 0x1f0070` | Pairing record (contains monitor ID and pair ID) |
| `0x1f0070 – end` | Empty (`0xFF`) |

There is **no WiFi radio firmware** in this SPI flash — the BK7231N stores its own firmware internally.

### Key functions in the decompressed application (base `0xA005C000`, `V0.33-250220`)

| Runtime address | File offset | Role |
|---|---|---|
| `0xA006B89C` | `0x00F89C` | PHY rate name table (`DSSS_1M` … `OFDM_54M`) |
| `0xA00B20D8` | `0x0560D8` | Video packetizer — writes `rdhM` (`'Mhdr'`) block headers |
| `0xA00B27B0` | `0x0567B0` | Frame header builder — writes `cc 99 66 33` / `cc 99 66 44` |
| `0xA00B4CC0` | `0x058CC0` | RX packet dispatcher — copies monitor poll control block (`0x154` B) into `+0x37c` when `addr2[0]` high nibble changes |
| `0xA00B50FC` | `0x0590FC` | Requests IDR keyframe (`FH_VENC_RequestIDR`) |
| `0xA00B5248` | `0x059248` | Poll control handler — dispatches `body[1]` `RF_CMD_*` or applies `body +16` ISP settings (`mars_SetBrightness`/`Contrast`/`Saturation`/`MirrorAndflip`) and ~1 s IDR timer |
| `0xA00B5530` | `0x059530` | Battery ADC → `BAT_LV` (`0..3`) classifier with hysteresis and low-battery shutdown |
| `0xA00B7798` | `0x05B798` | Camera 96-byte status frame builder (`SUN`, `tx_rate`, uptime, firmware string, `BAT_LV`) |
| `0xA00B7A28` | `0x05BA28` | Camera link state machine (`0 → 1 → 3`) |
| `0xA00B8398` | `0x05C398` | Transmit scheduler — reads cumulative ACK (`+44`) + 288-bit SACK (`+48..+83`), enforces 801-unit backlog flow-control lock |
| `0xA00BD6EC` | `0x0616EC` | Sensor anti-flicker / frame-rate toggle (`body +16` bit 14: `1` = 60 Hz / 30 fps, `0` = 50 Hz / 25 fps) |

---

## Similar products

Mars Semiconductor (Hsinchu, Taiwan) sells "pWiFi" chipsets for wireless backup cameras, RV cameras, and baby monitors. Products built on them typically share:
- a BK7231-class radio on channel 14 (2484 MHz);
- `BK7231` / `MR6612` tags in `addr3`;
- `rdhM` blocks carrying H.264 or H.265.

If you test another camera, feel free to open an issue with the product name, chip markings, and `pwifi listen` output (see [capture-setup.md](capture-setup.md)).
