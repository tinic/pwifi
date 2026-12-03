#!/bin/sh
# pwifi installer for a Raspberry Pi (Raspberry Pi OS / Debian, arm64) with a single USB WiFi dongle.
#
# Sets up:
#   - single statically linked Rust binary (/opt/pwifi/pwifi) providing:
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
install -d /opt/pwifi /var/lib/pwifi /var/lib/pwifi/recordings
install -m 755 "$BIN_PATH" /opt/pwifi/pwifi

echo "== keeping NetworkManager off the USB WiFi monitor dongle"
install -d /etc/NetworkManager/conf.d
cat > /etc/NetworkManager/conf.d/90-pwifi.conf <<'EOF'
[keyfile]
# Keep NetworkManager off USB WiFi dongles used in monitor mode (built-in wlan0 stays managed for the AP)
unmanaged-devices=driver:mt7601u;driver:ath9k_htc;driver:rt2800usb;driver:mt76x2u;driver:mt76x0u;driver:aic8800_fdrv
EOF
systemctl reload NetworkManager 2>/dev/null || true

if [ -n "$AP_SSID" ]; then
    echo "== access point '$AP_SSID' on wlan0 (5 GHz)"
    nmcli radio wifi on
    nmcli dev set wlan0 managed yes || true
    nmcli con delete pwifi-ap >/dev/null 2>&1 || true
    nmcli con add type wifi ifname wlan0 con-name pwifi-ap autoconnect yes ssid "$AP_SSID" \
        802-11-wireless.mode ap 802-11-wireless.band a 802-11-wireless.channel 36 \
        ipv4.method shared ipv4.addresses 10.42.0.1/24 ipv6.method disabled \
        wifi-sec.key-mgmt wpa-psk wifi-sec.proto rsn wifi-sec.pairwise ccmp wifi-sec.group ccmp \
        wifi-sec.psk "$AP_PASS"
    nmcli con up pwifi-ap || echo "AP did not start yet; it will retry on boot"
fi

echo "== systemd service"
# Disable legacy multi-service stack if present
systemctl disable --now pwifi-rx pwifi-mediamtx pwifi-web 2>/dev/null || true
install -m 644 "$HERE/systemd/pwifi.service" /etc/systemd/system/pwifi.service
systemctl daemon-reload
systemctl enable --now pwifi
sleep 2
systemctl --no-pager --lines=0 status pwifi | grep -E "●|Active" || true
echo
echo "Done. Open http://$(hostname).local/ (or http://10.42.0.1/ on the access point)."
echo "Optional monitor emulator args can be set in /etc/default/pwifi (PWIFI_ARGS=...)."
