#!/bin/sh
# Build and install the AIC8800 USB WiFi driver (e.g. Tenda AIC8800D80 dongles) with
# the two changes pwifi needs:
#   1. the Tenda USB ID 2604:0020 (what the dongle reports after its firmware loads)
#   2. CONFIG_RWNX_MON_DATA=y: without it, monitor mode crashes the kernel
#      (NULL dereference in rwnx_rxdataind_aicwf)
# Source: https://github.com/radxa-pkg/aic8800 (with its Debian patches for new kernels).
# Re-run after a kernel update.
set -e
SRC=${AIC_SRC:-/opt/pwifi/src/aic8800}
KVER=$(uname -r)
if [ ! -d "$SRC" ]; then
    git clone --depth 1 https://github.com/radxa-pkg/aic8800.git "$SRC"
    cd "$SRC"
    for p in $(cat debian/patches/series); do
        if patch -p1 -N --dry-run -s < debian/patches/$p >/dev/null 2>&1; then patch -p1 -N -s < debian/patches/$p; fi
    done
fi
D="$SRC/src/USB/driver_fw/drivers/aic8800"
python3 - "$D" <<'PY'
import sys
d = sys.argv[1]
p = d + '/aic8800_fdrv/aicwf_usb.c'
s = open(p).read()
if '0x2604' not in s:
    a = "}else if(pid == USB_PRODUCT_ID_AIC8800D81 || pid == USB_PRODUCT_ID_AIC8800D41){"
    s = s.replace(a, "}else if(pid == USB_PRODUCT_ID_AIC8800D81 || pid == USB_PRODUCT_ID_AIC8800D41 || (vid == 0x2604 && pid == 0x0020)){", 1)
    b = "    {USB_DEVICE_AND_INTERFACE_INFO(USB_VENDOR_ID_AIC, USB_PRODUCT_ID_AIC8800D81, 0xff, 0xff, 0xff)},"
    s = s.replace(b, b + "\n    {USB_DEVICE_AND_INTERFACE_INFO(0x2604, 0x0020, 0xff, 0xff, 0xff)},  /* Tenda AIC8800D80 */", 1)
    assert '0x2604' in s, 'patch point not found'
    open(p, 'w').write(s)
m = d + '/aic8800_fdrv/Makefile'
s = open(m).read().replace('CONFIG_RWNX_MON_DATA =n', 'CONFIG_RWNX_MON_DATA =y')
open(m, 'w').write(s)
PY
make -C "$D" -j"$(nproc)"
install -d /lib/modules/$KVER/extra
install -m 644 "$D/aic_load_fw/aic_load_fw.ko" "$D/aic8800_fdrv/aic8800_fdrv.ko" /lib/modules/$KVER/extra/
depmod -a
install -d /lib/firmware/aic8800D80
cp -r "$SRC/src/USB/driver_fw/fw/aic8800D80/." /lib/firmware/aic8800D80/
echo "AIC8800 driver installed for $KVER"
