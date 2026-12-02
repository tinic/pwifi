#!/bin/sh
# pwifi installer for a Raspberry Pi (Raspberry Pi OS / Debian, arm64).
#
# Sets up:
#   - the camera receiver (pwifi_rx), the video server (MediaMTX) and the web app
#     as systemd services that start on boot
#   - recordings in /var/lib/pwifi/recordings
#   - optionally a WiFi access point on the Pi's built-in WiFi for tablet/phone/laptop
#   - optionally the driver for AIC8800 USB dongles (e.g. Tenda)
#
# usage: sudo ./install.sh [--ap SSID PASSWORD] [--aic8800]
set -e
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
HERE=$(cd "$(dirname "$0")" && pwd)
AP_SSID=""; AP_PASS=""; AIC=0
while [ $# -gt 0 ]; do
    case "$1" in
        --ap) AP_SSID="$2"; AP_PASS="$3"; shift 3 ;;
        --aic8800) AIC=1; shift ;;
        *) echo "unknown option $1"; exit 1 ;;
    esac
done
if [ -n "$AP_SSID" ] && [ ${#AP_PASS} -lt 8 ]; then echo "AP password must be at least 8 characters"; exit 1; fi

echo "== packages"
apt-get update -q
DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends \
    python3 ffmpeg iw tcpdump curl ca-certificates avahi-daemon dnsmasq-base usb-modeswitch

echo "== files"
id pwifi >/dev/null 2>&1 || useradd --system --home /var/lib/pwifi --shell /usr/sbin/nologin pwifi
install -d /opt/pwifi /opt/pwifi/web
install -d -o pwifi -g pwifi /var/lib/pwifi /var/lib/pwifi/recordings
chown -R pwifi:pwifi /var/lib/pwifi
install -m 755 "$HERE/pwifi_rx.py" "$HERE/pwifi_web.py" /opt/pwifi/
install -m 644 "$HERE/../tools/pwifi_extract.py" /opt/pwifi/
# the monitor emulator is optional research code, but ship it when it is there
[ -f "$HERE/../tools/emulate_monitor.py" ] && install -m 755 "$HERE/../tools/emulate_monitor.py" /opt/pwifi/
cp -r "$HERE/web/." /opt/pwifi/web/
[ -f /opt/pwifi/mediamtx.yml ] && cp /opt/pwifi/mediamtx.yml /opt/pwifi/mediamtx.yml.bak
install -m 644 "$HERE/mediamtx.yml" /opt/pwifi/

echo "== MediaMTX"
if [ ! -x /opt/pwifi/mediamtx ]; then
    ARCH=$(dpkg --print-architecture)
    case "$ARCH" in arm64) A=linux_arm64 ;; armhf) A=linux_armv7 ;; amd64) A=linux_amd64 ;; *) echo "unsupported $ARCH"; exit 1 ;; esac
    URL=$(curl -s https://api.github.com/repos/bluenviron/mediamtx/releases/latest |
          python3 -c "import json,sys; print([a['browser_download_url'] for a in json.load(sys.stdin)['assets'] if a['name'].endswith('$A.tar.gz')][0])")
    curl -sL "$URL" | tar xz -C /opt/pwifi mediamtx
fi

if [ "$AIC" = 1 ]; then
    echo "== AIC8800 driver"
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q git build-essential linux-headers-$(uname -r) || \
        DEBIAN_FRONTEND=noninteractive apt-get install -y -q git build-essential raspberrypi-kernel-headers
    sh "$HERE/aic8800/build.sh"
    install -m 644 "$HERE/aic8800/aic8800-modeswitch.rules" /etc/udev/rules.d/40-aic8800-modeswitch.rules
    udevadm control --reload
fi

echo "== keep NetworkManager off the camera dongles"
install -d /etc/NetworkManager/conf.d
cat > /etc/NetworkManager/conf.d/90-pwifi.conf <<'EOF'
[keyfile]
# USB WiFi dongles listen to the cameras in monitor mode; NetworkManager must not touch them
unmanaged-devices=driver:mt7601u;driver:aic8800_fdrv;driver:rtl8192cu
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

echo "== services"
install -m 644 "$HERE"/systemd/pwifi-*.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now pwifi-mediamtx pwifi-rx pwifi-web
sleep 3
systemctl --no-pager --lines=0 status pwifi-mediamtx pwifi-rx pwifi-web | grep -E "â—|Active"
echo
echo "Done. Open http://$(hostname).local/ (or http://10.42.0.1/ on the access point)."
