#!/usr/bin/env bash
# Build a standards-compliant Debian `.deb` package for smooth-panel.
# Produces: dist/smooth-panel_<version>_<arch>.deb
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

VERSION="$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)"
DEB_ARCH="$(dpkg --print-architecture 2>/dev/null || uname -m | sed 's/x86_64/amd64/; s/aarch64/arm64/')"

TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"

echo "==> Building release binary (v${VERSION}, arch=${DEB_ARCH})..."
cargo build --release --bin smooth-panel

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

PKG_ROOT="${STAGE}/smooth-panel_${VERSION}_${DEB_ARCH}"
mkdir -p \
    "${PKG_ROOT}/DEBIAN" \
    "${PKG_ROOT}/usr/bin" \
    "${PKG_ROOT}/usr/lib/systemd/user" \
    "${PKG_ROOT}/usr/share/applications" \
    "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps" \
    "${PKG_ROOT}/usr/share/doc/smooth-panel"

install -m 0755 "${TARGET_DIR}/release/smooth-panel" "${PKG_ROOT}/usr/bin/smooth-panel"
ln -sfn "smooth-panel" "${PKG_ROOT}/usr/bin/sp"

install -m 0644 "packaging/debian/smooth-panel.service" "${PKG_ROOT}/usr/lib/systemd/user/smooth-panel.service"
install -m 0644 "packaging/debian/smooth-panel.desktop" "${PKG_ROOT}/usr/share/applications/smooth-panel.desktop"
install -m 0644 "packaging/debian/smooth-panel.svg" "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps/smooth-panel.svg"
install -m 0644 "README.md" "${PKG_ROOT}/usr/share/doc/smooth-panel/README.md"
install -m 0644 "LICENSE" "${PKG_ROOT}/usr/share/doc/smooth-panel/copyright"

INSTALLED_KB="$(du -sk "${PKG_ROOT}/usr" | awk '{print $1}')"

cat > "${PKG_ROOT}/DEBIAN/control" <<EOF
Package: smooth-panel
Version: ${VERSION}
Section: x11
Priority: optional
Architecture: ${DEB_ARCH}
Installed-Size: ${INSTALLED_KB}
Depends: libc6
Recommends: fonts-dejavu-core | fonts-noto-cjk, wireplumber | pulseaudio-utils
Maintainer: Smooth Panel Contributors <smooth-panel@localhost>
Homepage: https://github.com/AyanamiRay/gnome-smooth-panel
Description: Fast, bug-free Rust taskbar manager for Debian replacing gnome-panel
 A pure-Rust X11 EWMH taskbar panel with crash/hang supervision, kernel flock
 single-instance locking, XEmbed system tray, interactive App Launcher, typed
 live-reloading TOML settings, and reversible gnome-panel replacement.
 Inspired by the CLI workflow and reliability engineering of SmooAI/smooth.
EOF

cat > "${PKG_ROOT}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
echo ""
echo "smooth-panel installed! As your normal desktop user, run:"
echo "  sp gnome replace     # safely disable gnome-panel, enable boot autostart & start"
echo "  sp service install   # or only enable boot autostart without touching gnome-panel"
echo "  sp doctor            # verify display & desktop health"
echo ""
exit 0
EOF
chmod 0755 "${PKG_ROOT}/DEBIAN/postinst"

mkdir -p "${ROOT_DIR}/dist"
OUT_DEB="${ROOT_DIR}/dist/smooth-panel_${VERSION}_${DEB_ARCH}.deb"
dpkg-deb --build --root-owner-group "${PKG_ROOT}" "${OUT_DEB}"

echo "==> Built Debian package: ${OUT_DEB}"
dpkg-deb --info "${OUT_DEB}"
dpkg-deb --contents "${OUT_DEB}"
