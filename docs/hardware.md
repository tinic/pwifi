# Hardware notes

What is inside the VEKOOTO VK7Pro camera, and what the firmware told us. You don't need any of this to receive video; it is here for people with similar devices and for anyone digging further.

## Camera board

| Part | Marking | What it is |
|---|---|---|
| Main SoC | **Mars MR6682A-88N** | A rebadged **Fullhan FH88xx** camera SoC: an ARM Cortex-A7 running RT-Thread 3.2.0, plus an ARC core ("HHE") that does the H.264/H.265 encoding. The firmware lists FH8852/8856/8858 variants. |
| WiFi radio | **MARS MR7917A-32M** (under the RF shield) | A rebadged **Beken BK7231N**: 2.4 GHz 802.11b/g/n, connected to the SoC over SPI. |
| SPI flash | **BoyaMicro BY25Q32EST** | 4 MB NOR flash with the bootloader and the camera application. |
| Image sensor | GC2053 (from the firmware) | 2 MP sensor; the stream is 1280×720. |

Evidence for "MR7917A = BK7231N", all from strings in the camera application:
- driver function names `bk7231n_init`, `bk7231n_slave_gpio_isr` and `Get bk7231n ver`;
- the radio firmware version `MR7917A_TX_V0.1-221205`;
- a rate table with the standard names `DSSS_1M` … `OFDM_54M`;
- the log message `change ch to 14`.

The monitor identifies itself as `MR6612` in its frames. That is probably the Mars part number of its chip, but we haven't opened a monitor to check.

## Camera flash layout (BY25Q32, 4 MB)

The flash was read with an XGecu T56 programmer, with the chip off the board. The dump itself is not in this repository because it is the vendor's copyrighted firmware.

| Offset | Content |
|---|---|
| `0x000000` | First-stage boot header, magic `2BL*OABD` |
| `0x040000` | U-Boot environment (plain text). `bootcmd=sf probe 0;sf read a0000000 a0010 150000;go a0000000` |
| `0x080000` | U-Boot 2010.06 |
| `0x0a0010` – `0x1f0010` | Application image, copied to RAM at `0xA0000000` and started by U-Boot |
| `0x0a0010` – `0x0fd010` | Uncompressed ARM code, including an LZO decompressor |
| `0x0fd010` – `0x199b80` | lzop container `.seg2.bin.tmp`, LZO1X. Decompresses to the 1.27 MB RT-Thread application (WiFi MAC layer, radio driver, ISP, video packetizer) |
| `0x199b80` – `0x1f0000` | Stale copies of the end of the container, then uninitialized junk |
| `0x1f0000` – `0x1f0070` | Small settings record, most likely the pairing (contains the monitor's ID) |
| `0x1f0070` – end | Empty (`0xFF`) |

To unpack the application, find the `\x89LZO` magic at `0x0fd010`, then decompress the lzop blocks with any LZO1X decompressor (e.g. python-lzo, or liblzo2 through ctypes).

There is **no radio firmware in this flash**. The BK7231N keeps its own firmware in its internal flash. (We first thought two blobs near `0x199b80` were radio firmware. They are just stale copies of the LZO container.)

Useful places in the decompressed application, as offsets from its start:

| Offset | What |
|---|---|
| `0x0560d8` | Video packetizer: writes the `rdhM` block header (see [protocol.md](protocol.md)) |
| `0x0567b0` | Builds the `cc 99 66 33` / `cc 99 66 44` frame header |
| `0x00f89c` | WiFi rate name table |

## Similar products

Mars Semiconductor (Hsinchu, Taiwan) sells "pWiFi" chipsets for wireless baby monitors, backup cameras and security cameras. Products built on them probably use the same scheme:
- a BK7231-class radio;
- channel 14;
- `rdhM` blocks carrying H.264 or H.265.

If yours does too, please open an issue with:
- the product name and chip markings;
- what you see on channel 14 (the `addr3` strings and frame lengths).

The [capture setup guide](capture-setup.md) shows how to check.
