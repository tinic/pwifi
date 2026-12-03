#!/bin/sh
# Regenerate docs/hud.jpg — the in-browser HUD rendered over a stand-in frame.
#
# It drives the REAL web UI (pi/web/index.html + style.css + app.js) in headless
# Chromium, feeding it stubbed /api/status telemetry and an inert WebSocket, then
# drops a demo photo in place of the live video. Because it loads the real markup,
# the screenshot stays current when the HUD UI changes — just rerun this.
#
# The frame (frame.jpg) is a stand-in scene, NOT a real camera capture, so nothing
# from an actual feed is committed to the public repo.
#
# Usage:
#   tools/hud-screenshot/make.sh [frame.jpg] [out.jpg]
# Needs a Chromium-family browser on PATH (chromium / google-chrome), plus ffmpeg
# (or ImageMagick convert) when writing .jpg/.jpeg output.
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../.." && pwd)
FRAME="${1:-$HERE/frame.jpg}"
OUT="${2:-$ROOT/docs/hud.jpg}"
WIDTH=1280
HEIGHT=720
WEB="$ROOT/pi/web"

[ -f "$WEB/index.html" ] || { echo "error: $WEB/index.html not found" >&2; exit 1; }
[ -f "$FRAME" ] || { echo "error: frame not found: $FRAME" >&2; exit 1; }

BROWSER=""
for b in chromium chromium-browser google-chrome google-chrome-stable; do
    if command -v "$b" >/dev/null 2>&1; then BROWSER=$b; break; fi
done
[ -n "$BROWSER" ] || { echo "error: no chromium/google-chrome on PATH" >&2; exit 1; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
cp -r "$WEB"/. "$TMP"/
FRAME_EXT="${FRAME##*.}"
cp "$FRAME" "$TMP/frame.$FRAME_EXT"

# Injected into <head>, before app.js: dummy telemetry, no backend, no real feed.
cat > "$TMP/pre.html" <<'PRE'
<script>
const DUMMY_STATUS = {
  radio: { name: "wlan1", packets: 184213, rssi_dbm: -58, emulator: null },
  disk: { used_pct: 41, avail_bytes: 98000000000, limit_pct: 80 },
  cameras: [{
    name: "cam1", label: "Rear", online: true, streaming: true,
    fps: 30, kbps: 980, codec: "hvc1.1.6.L93.B0",
    mirror: false, flip: false, guides: true,
    brightness: 100, contrast: 100,
    battery_level: 2, battery_max: 3, solar: true,
    tx_rate: "OFDM 36M", uptime_s: 2521, reboots: 0, firmware: "V0.33-250220",
    frames: 50342, units_lost: 3, incomplete: 1, idr: 412,
    learned: true, emulating: false,
    monitor_brightness: 5, monitor_contrast: 5, monitor_saturation: 5, monitor_image_max: 9
  }]
};
window.fetch = (url) => {
  const u = String(url);
  let data = {};
  if (u.includes('/api/status')) data = DUMMY_STATUS;
  else if (u.includes('/api/recordings')) data = [];
  return Promise.resolve({ ok: true, json: () => Promise.resolve(data), text: () => Promise.resolve('') });
};
window.WebSocket = class { constructor(){ this.readyState = 0; } close(){} send(){} addEventListener(){} };
</script>
PRE

# Injected before </body>, after app.js: drop the demo frame behind the HUD.
cat > "$TMP/post.html" <<POST
<script>
function dress() {
  document.body.classList.add('hud-awake');
  for (const tile of document.querySelectorAll('.tile')) {
    tile.style.backgroundImage = "url('frame.$FRAME_EXT')";
    tile.style.backgroundSize = "cover";
    tile.style.backgroundPosition = "center";
    const v = tile.querySelector('video'); if (v) v.style.display = 'none';
    const m = tile.querySelector('.msg'); if (m) m.hidden = true;
  }
}
setInterval(dress, 120); dress();
</script>
POST

# Build harness.html: insert pre before </head> and post before </body>.
awk -v pre="$TMP/pre.html" -v post="$TMP/post.html" '
  function dump(f,   line){ while((getline line < f) > 0) print line; close(f) }
  /<\/head>/ { dump(pre) }
  /<\/body>/ { dump(post) }
  { print }
' "$TMP/index.html" > "$TMP/harness.html"

mkdir -p "$(dirname "$OUT")"
rm -f "$OUT"
RAW_PNG="$TMP/render.png"
"$BROWSER" --headless=new --disable-gpu --no-sandbox --disable-dev-shm-usage \
    --hide-scrollbars --force-device-scale-factor=1 \
    --user-data-dir="$TMP/prof" --window-size="${WIDTH},${HEIGHT}" \
    --virtual-time-budget=3500 --screenshot="$RAW_PNG" \
    "file://$TMP/harness.html" >/dev/null 2>&1 || true

[ -f "$RAW_PNG" ] || { echo "error: render produced no screenshot" >&2; exit 1; }

case "$OUT" in
    *.jpg|*.jpeg|*.JPG|*.JPEG)
        if command -v ffmpeg >/dev/null 2>&1; then
            ffmpeg -y -loglevel error -i "$RAW_PNG" -pix_fmt yuvj444p -q:v 3 -frames:v 1 -update 1 "$OUT"
        elif command -v convert >/dev/null 2>&1; then
            convert "$RAW_PNG" -sampling-factor 4:4:4 -quality 88 "$OUT"
        else
            echo "error: ffmpeg or ImageMagick convert required for JPEG output ($OUT)" >&2
            exit 1
        fi
        ;;
    *)
        cp "$RAW_PNG" "$OUT"
        ;;
esac

echo "Wrote $OUT (${WIDTH}x${HEIGHT}, $(wc -c < "$OUT") bytes) via $BROWSER"
