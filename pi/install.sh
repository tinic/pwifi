#!/bin/sh
# pwifi source installer (prefer the .deb from GitHub Releases when possible).
#
# Sets up:
#   - single statically linked Rust binary (/usr/bin/pwifi) providing:
#     channel 14 monitor receiver, optional monitor emulator,
#     fMP4 disk recording (/var/lib/pwifi/recordings), RTSP (:8554), and web UI (:80)
#   - a single systemd service (pwifi.service) that starts on boot
#   - optionally a WiFi access point on the Pi's built-in WiFi for tablet/phone/laptop
#
# usage: sudo ./install.sh [--binary /path/to/pwifi] [--ap SSID PASSWORD]
set -e
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
AP_SSID=""; AP_PASS=""; BIN_PATH=""
while [ $# -gt 0 ]; do
    case "$1" in
        --ap) AP_SSID="$2"; AP_PASS="$3"; shift 3 ;;
        --binary) BIN_PATH="$2"; shift 2 ;;
        *) echo "unknown option $1"; exit 1 ;;
    esac
done
if [ -n "$AP_SSID" ] && [ ${#AP_PASS} -lt 8 ]; then echo "AP password must be at least 8 characters"; exit 1; fi

echo "== packages"
apt-get update -q
DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
    iw iproute2 ffmpeg avahi-daemon dnsmasq-base

if [ -z "$BIN_PATH" ]; then
    for cand in \
        "$ROOT/target/aarch64-unknown-linux-musl/release/pwifi" \
        "$ROOT/target/release/pwifi" \
        "$HERE/pwifi"; do
        if [ -x "$cand" ]; then BIN_PATH="$cand"; break; fi
    done
fi

if [ -z "$BIN_PATH" ]; then
    if command -v cargo >/dev/null 2>&1; then
        echo "== building pwifi from source"
        (cd "$ROOT" && cargo build --release)
        BIN_PATH="$ROOT/target/release/pwifi"
    else
        echo "No prebuilt pwifi binary found and cargo is not installed."
        echo "Build on a fast host with: cargo build --release --target aarch64-unknown-linux-musl"
        echo "Then pass: sudo ./install.sh --binary /path/to/pwifi"
        exit 1
    fi
fi

echo "== installing binary and directories"
install -d /var/lib/pwifi /var/lib/pwifi/recordings
install -m 755 "$BIN_PATH" /usr/bin/pwifi
install -m 755 "$ROOT/packaging/pwifi-setup-ap" /usr/sbin/pwifi-setup-ap
[ -f /etc/default/pwifi ] || install -m 644 "$ROOT/packaging/pwifi.default" /etc/default/pwifi

echo "== keeping NetworkManager off the USB WiFi monitor dongle"
install -d /etc/NetworkManager/conf.d
install -m 644 "$ROOT/packaging/90-pwifi.conf" /etc/NetworkManager/conf.d/90-pwifi.conf
systemctl reload NetworkManager 2>/dev/null || true

if [ -n "$AP_SSID" ]; then
    /usr/sbin/pwifi-setup-ap "$AP_SSID" "$AP_PASS"
fi

echo "== systemd service"
# Disable legacy multi-service stack if present
systemctl disable --now pwifi-rx pwifi-mediamtx pwifi-web 2>/dev/null || true
if [ -f /etc/systemd/system/pwifi.service ] && grep -q '/opt/pwifi/pwifi' /etc/systemd/system/pwifi.service 2>/dev/null; then
    rm -f /etc/systemd/system/pwifi.service
fi
install -m 644 "$ROOT/packaging/pwifi.service" /lib/systemd/system/pwifi.service
systemctl daemon-reload
systemctl enable --now pwifi
systemctl restart pwifi
sleep 2
systemctl --no-pager --lines=0 status pwifi | grep -E "●|Active" || true
echo
echo "Done. Open http://$(hostname).local/ (or http://10.42.0.1/ on the access point)."
echo "Optional monitor emulator args can be set in /etc/default/pwifi (PWIFI_ARGS=...)."
