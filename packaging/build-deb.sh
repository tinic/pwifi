#!/bin/sh
# Build a Debian .deb package for pwifi from a pre-compiled static binary.
#
# Usage:
#   ./packaging/build-deb.sh --arch arm64 --binary target/aarch64-unknown-linux-musl/release/pwifi [--version 0.2.0] [--out dist]
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)

ARCH=""
BINARY=""
VERSION=""
OUT_DIR="$ROOT/dist"

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="$2"; shift 2 ;;
        --binary) BINARY="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --out) OUT_DIR="$2"; shift 2 ;;
        *) echo "unknown option: $1" >&2; exit 1 ;;
    esac
done

if [ -z "$ARCH" ] || [ -z "$BINARY" ]; then
    echo "Usage: $0 --arch <arm64|amd64> --binary <path/to/pwifi> [--version X.Y.Z] [--out dist]" >&2
    exit 1
fi

if [ ! -f "$BINARY" ]; then
    echo "error: binary not found: $BINARY" >&2
    exit 1
fi

if [ -z "$VERSION" ]; then
    VERSION=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml" | head -n 1)
fi
if [ -z "$VERSION" ]; then
    echo "error: could not read version from Cargo.toml" >&2
    exit 1
fi

umask 022
STAGE=$(mktemp -d)
chmod 0755 "$STAGE"
trap 'rm -rf "$STAGE"' EXIT

mkdir -p \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/sbin" \
    "$STAGE/lib/systemd/system" \
    "$STAGE/etc/default" \
    "$STAGE/etc/NetworkManager/conf.d" \
    "$STAGE/var/lib/pwifi/recordings" \
    "$STAGE/usr/share/doc/pwifi"

install -m 0755 "$BINARY" "$STAGE/usr/bin/pwifi"
install -m 0755 "$HERE/pwifi-setup-ap" "$STAGE/usr/sbin/pwifi-setup-ap"
install -m 0644 "$HERE/pwifi.service" "$STAGE/lib/systemd/system/pwifi.service"
install -m 0644 "$HERE/pwifi.default" "$STAGE/etc/default/pwifi"
install -m 0644 "$HERE/90-pwifi.conf" "$STAGE/etc/NetworkManager/conf.d/90-pwifi.conf"
install -m 0644 "$ROOT/LICENSE" "$STAGE/usr/share/doc/pwifi/copyright"
install -m 0644 "$ROOT/README.md" "$STAGE/usr/share/doc/pwifi/README.md"

INSTALLED_KB=$(du -sk "$STAGE" | awk '{print $1}')

cat > "$STAGE/DEBIAN/control" <<EOF
Package: pwifi
Version: $VERSION
Section: video
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_KB
Maintainer: tinic <https://github.com/tinic/pwifi>
Homepage: https://github.com/tinic/pwifi
Depends: iw, iproute2
Recommends: ffmpeg, avahi-daemon
Suggests: network-manager, dnsmasq-base
Description: Live viewer, recorder, RTSP server, and monitor emulator for pWiFi cameras
 Single statically linked Rust binary for VEKOOTO VK7Pro and compatible
 Mars Semiconductor pWiFi wireless backup cameras on channel 14 (2484 MHz).
 Includes a full-bleed touch web HUD on port 80 (WebSocket H.265 MSE,
 on-demand H.264 fallback, and native HLS), RTSP server on port 8554,
 continuous fragmented MP4 recording with automatic 80% disk cleanup,
 and optional multi-camera monitor emulation.
EOF

cat > "$STAGE/DEBIAN/conffiles" <<'EOF'
/etc/default/pwifi
/etc/NetworkManager/conf.d/90-pwifi.conf
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

mkdir -p /var/lib/pwifi /var/lib/pwifi/recordings

# If migrating from an older manual install that wrote /etc/systemd/system/pwifi.service,
# remove it when it points at /opt/pwifi/pwifi or matches our packaged unit so
# /lib/systemd/system/pwifi.service is not shadowed on future upgrades.
if [ -f /etc/systemd/system/pwifi.service ]; then
    if grep -q '/opt/pwifi/pwifi' /etc/systemd/system/pwifi.service 2>/dev/null \
        || cmp -s /etc/systemd/system/pwifi.service /lib/systemd/system/pwifi.service 2>/dev/null; then
        rm -f /etc/systemd/system/pwifi.service
    fi
fi

if [ -d /run/systemd/system ]; then
    systemctl reload NetworkManager 2>/dev/null || true
    systemctl disable --now pwifi-rx pwifi-mediamtx pwifi-web 2>/dev/null || true
    systemctl daemon-reload || true
    systemctl enable pwifi.service || true
    systemctl restart pwifi.service || true
fi
EOF
chmod 0755 "$STAGE/DEBIAN/postinst"

cat > "$STAGE/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e

if [ "$1" = "remove" ] && [ -d /run/systemd/system ]; then
    systemctl stop pwifi.service 2>/dev/null || true
    systemctl disable pwifi.service 2>/dev/null || true
fi
EOF
chmod 0755 "$STAGE/DEBIAN/prerm"

cat > "$STAGE/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload 2>/dev/null || true
    systemctl reload NetworkManager 2>/dev/null || true
fi

if [ "$1" = "purge" ]; then
    rm -rf /var/lib/pwifi
fi
EOF
chmod 0755 "$STAGE/DEBIAN/postrm"

mkdir -p "$OUT_DIR"
DEB_PATH="$OUT_DIR/pwifi_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$STAGE" "$DEB_PATH"
echo "Built $DEB_PATH ($(wc -c < "$DEB_PATH") bytes)"
