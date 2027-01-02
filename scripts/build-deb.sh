#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${KORA_VERSION:-0.4.0}"
ARCH="${DEB_ARCH:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/dist}"

mkdir -p "$OUT_DIR"
cd "$ROOT_DIR"

if [ "${KORA_PGO:-0}" = "1" ] && command -v llvm-profdata >/dev/null 2>&1; then
    echo "==> Running 2-stage native PGO build ($ARCH, v$VERSION)"
    PGO_DIR="$(mktemp -d)"
    RUSTFLAGS="-Cprofile-generate=$PGO_DIR" cargo build --release --workspace
    BIN_DIR="$TARGET_DIR/release" bash "$ROOT_DIR/scripts/verify-wayland.sh"
    llvm-profdata merge -o "$PGO_DIR/merged.profdata" "$PGO_DIR"
    RUSTFLAGS="-Cprofile-use=$PGO_DIR/merged.profdata -Cllvm-args=-pgo-warn-missing-function=false" \
        cargo build --release --workspace
    rm -rf "$PGO_DIR"
else
    echo "==> Building Kora Desktop Ecosystem release binaries ($ARCH, v$VERSION)"
    cargo build --release --workspace
fi

RELEASE_BIN="$TARGET_DIR/release"

echo "==> Verifying minimal native dynamic link footprint (zero X11 / GTK / Qt / libxkbcommon / libpam)"
for bin in kora-bar kora-shell kora-launch kora-shot kora-notify kora-clip kora-osd kora-polkit kora-lock kora-wall kora-ai kora; do
    if ldd "$RELEASE_BIN/$bin" | grep -E 'libX11|libgtk|libQt|libxkbcommon|libpam' >/dev/null 2>&1; then
        echo "ERROR: Forbidden shared library linked into $bin!"
        ldd "$RELEASE_BIN/$bin"
        exit 1
    fi
done

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

mkdir -p \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/lib/kora" \
    "$STAGE/usr/share/applications" \
    "$STAGE/usr/share/icons/hicolor/scalable/apps" \
    "$STAGE/usr/lib/systemd/user" \
    "$STAGE/usr/share/doc/kora-desktop"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: kora-desktop
Version: ${VERSION}
Section: x11
Priority: optional
Architecture: ${ARCH}
Maintainer: Kora Desktop Ecosystem Contributors <maintainers@kora.local>
Depends: libc6
Provides: kora-bar, kora-shell, kora-daemon, kora-extras, kora-ai, kora-suite
Replaces: kora-bar, kora-shell, kora-daemon, kora-extras, kora-ai, kora-suite
Description: Pure-Wayland native Rust desktop shell, terminal & AI ecosystem
 Kora Desktop Ecosystem includes KoraBar, KoraShell, KoraLaunch, KoraShot,
 KoraNotify, KoraClip, KoraOSD, KoraPolkit, KoraLock, KoraWall, KoraAI, and
 KoraCtl (including the 3-in-1 kora daemon) with zero X11, GTK, Qt,
 libxkbcommon, or libpam dependencies.
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
exit 0
EOF
chmod 755 "$STAGE/DEBIAN/postinst"

# Install private shared library libkora_kit.so
if [ -f "$RELEASE_BIN/libkora_kit.so" ]; then
    install -Dm644 "$RELEASE_BIN/libkora_kit.so" "$STAGE/usr/lib/kora/libkora_kit.so"
fi

# Install all 12 binaries and non-conflicting short CLI aliases
for pair in \
    "kora:kctl" \
    "kora-bar:kbar" \
    "kora-shell:kshell" \
    "kora-launch:klaunch" \
    "kora-shot:kshot" \
    "kora-notify:kntf" \
    "kora-clip:kclip" \
    "kora-osd:kosd" \
    "kora-polkit:kpolkit" \
    "kora-lock:klk" \
    "kora-wall:kwall" \
    "kora-ai:kai"; do
    bin="${pair%%:*}"
    alias_name="${pair##*:}"
    install -Dm755 "$RELEASE_BIN/$bin" "$STAGE/usr/bin/$bin"
    ln -sf "$bin" "$STAGE/usr/bin/$alias_name"
done

# Desktop entries & icon
for desktop in kora-bar.desktop kora-shot.desktop io.kora.KoraShell.desktop kora-launch.desktop kora-ai.desktop; do
    install -Dm644 "$ROOT_DIR/packaging/debian/$desktop" "$STAGE/usr/share/applications/$desktop"
done
install -Dm644 "$ROOT_DIR/packaging/debian/kora.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/kora.svg"

# Graded systemd --user units
for unit in kora-desktop.target kora-daemon.service kora-bar.service kora-wall.service kora-polkit.service kora-lock.service; do
    install -Dm644 "$ROOT_DIR/packaging/systemd/$unit" "$STAGE/usr/lib/systemd/user/$unit"
done

# Docs
install -Dm644 "$ROOT_DIR/README.md" "$STAGE/usr/share/doc/kora-desktop/README.md"
install -Dm644 "$ROOT_DIR/LICENSE" "$STAGE/usr/share/doc/kora-desktop/copyright"

DEB_OUT="$OUT_DIR/kora-desktop_${VERSION}_${ARCH}.deb"
rm -f "$OUT_DIR"/kora-*_"${ARCH}".deb
dpkg-deb --build --root-owner-group "$STAGE" "$DEB_OUT"

echo "==> Built unified Debian package:"
ls -lh "$DEB_OUT"
dpkg-deb --info "$DEB_OUT"
