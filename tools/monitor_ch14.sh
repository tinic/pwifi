#!/bin/sh
# Put a USB WiFi adapter into monitor mode on channel 14 (2484 MHz), where the
# VEKOOTO VK7Pro camera sends its video.
#
# usage: sudo ./monitor_ch14.sh wlan1
#
# Channel 14 is only allowed in Japan, so we switch the regulatory domain to JP.
# This only matters for receiving: monitor mode does not transmit anything.
set -e
IF="${1:-wlan1}"

if ! command -v iw >/dev/null 2>&1; then
    echo "iw not found (install the 'iw' package, or add /usr/sbin to PATH)" >&2
    exit 1
fi

rfkill unblock all 2>/dev/null || true
if command -v nmcli >/dev/null 2>&1; then
    nmcli dev set "$IF" managed no 2>/dev/null || true     # keep NetworkManager away from it
fi
iw reg set JP
sleep 1

ip link set "$IF" down
iw dev "$IF" set type monitor
ip link set "$IF" up
iw dev "$IF" set freq 2484

iw dev "$IF" info
echo
echo "If the line above does not say 'channel 14 (2484 MHz)', this adapter or its"
echo "driver refuses channel 14. See docs/capture-setup.md."
