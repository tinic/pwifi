# HUD screenshot generator

Regenerates `docs/hud.jpg`, the HUD screenshot shown in the repo README.

It loads the **real** web UI (`pi/web/index.html`, `style.css`, `app.js`) in
headless Chromium, feeds it stubbed `/api/status` telemetry and an inert
WebSocket, and drops `frame.jpg` in behind the overlay in place of the live
video. Because it renders the actual markup and CSS, the screenshot stays
faithful when the HUD changes — just rerun it after a UI update.

`frame.jpg` is a **stand-in scene, not a real camera capture**, so no real feed
is committed to the public repo. Swap it for any landscape (16:9 fits best, e.g.
1280×720 or larger) rear/backup-camera-style image.

## Run

```sh
tools/hud-screenshot/make.sh                 # -> docs/hud.jpg
tools/hud-screenshot/make.sh my-frame.jpg    # different stand-in frame
tools/hud-screenshot/make.sh frame.jpg out.png
```

Needs a Chromium-family browser on `PATH` (`chromium` or `google-chrome`), plus
`ffmpeg` (or ImageMagick `convert`) when writing a `.jpg` output. On
Debian/Raspberry Pi OS: `sudo apt install chromium ffmpeg`.

## Dummy telemetry

The stubbed status (camera label `Rear`, 30 fps, battery 2/3 + solar, −58 dBm,
guides on, firmware `V0.33-250220`) is the `pre.html` block inside `make.sh`.
Edit it there to change what the overlay shows.
