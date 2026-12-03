# HUD screenshot generator

Regenerates `docs/hud.png`, the HUD screenshot shown in the repo README.

It loads the **real** web UI (`pi/web/index.html`, `style.css`, `app.js`) in
headless Chromium, feeds it stubbed `/api/status` telemetry and an inert
WebSocket, and drops `frame.png` in behind the overlay in place of the live
video. Because it renders the actual markup and CSS, the screenshot stays
faithful when the HUD changes — just rerun it after a UI update.

`frame.png` is a **stand-in scene, not a real camera capture**, so no real feed
is committed to the public repo. Swap it for any landscape (16:9 fits best, e.g.
1280×720 or larger) rear/backup-camera-style image.

## Run

```sh
tools/hud-screenshot/make.sh                 # -> docs/hud.png
tools/hud-screenshot/make.sh my-frame.png    # different stand-in frame
tools/hud-screenshot/make.sh frame.png out.png
```

Needs a Chromium-family browser on `PATH` (`chromium` or `google-chrome`). On
Debian/Raspberry Pi OS: `sudo apt install chromium`.

## Dummy telemetry

The stubbed status (camera label `Rear`, 20 fps, battery 2/3 + solar, −58 dBm,
guides on, firmware `V0.33-250220`) is the `pre.html` block inside `make.sh`.
Edit it there to change what the overlay shows.
