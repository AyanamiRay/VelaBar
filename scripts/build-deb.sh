#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${KORA_VERSION:-0.5.1}"
ARCH="${DEB_ARCH:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/dist}"

mkdir -p "$OUT_DIR"
cd "$ROOT_DIR"

LLVM_PROFDATA=""
RUST_HOST_TRIPLE="$(rustc -vV 2>/dev/null | awk '/host:/ {print $2}' || true)"
RUST_SYSROOT="$(rustc --print sysroot 2>/dev/null || true)"
if [ -n "$RUST_SYSROOT" ] && [ -n "$RUST_HOST_TRIPLE" ] && [ -x "$RUST_SYSROOT/lib/rustlib/$RUST_HOST_TRIPLE/bin/llvm-profdata" ]; then
    LLVM_PROFDATA="$RUST_SYSROOT/lib/rustlib/$RUST_HOST_TRIPLE/bin/llvm-profdata"
elif command -v llvm-profdata >/dev/null 2>&1; then
    LLVM_PROFDATA="$(command -v llvm-profdata)"
fi

RELEASE_BIN="$TARGET_DIR/release"

link_multicall_aliases() {
    local dir="$1"
    for name in \
        kctl kora-bar kbar kora-shell kshell kora-launch klaunch \
        kora-shot kshot kora-notify kntf kora-clip kclip \
        kora-osd kosd kora-polkit kpolkit kora-lock klk \
        kora-wall kwall kora-ai kai; do
        ln -sf kora "$dir/$name"
    done
}

if [ "${KORA_PGO:-0}" = "1" ] && [ -n "$LLVM_PROFDATA" ]; then
    echo "==> Running 2-stage native PGO multicall build ($ARCH, v$VERSION) via $LLVM_PROFDATA"
    PGO_DIR="$(mktemp -d)"
    if RUSTFLAGS="-Cprofile-generate=$PGO_DIR" cargo build --release -p kora-ctl --bin kora \
        && link_multicall_aliases "$RELEASE_BIN" \
        && BIN_DIR="$RELEASE_BIN" bash "$ROOT_DIR/scripts/verify-wayland.sh" \
        && "$LLVM_PROFDATA" merge -o "$PGO_DIR/merged.profdata" "$PGO_DIR" \
        && RUSTFLAGS="-Cprofile-use=$PGO_DIR/merged.profdata -Cllvm-args=-pgo-warn-missing-function=false" cargo build --release -p kora-ctl --bin kora; then
        rm -rf "$PGO_DIR"
    else
        echo "WARNING: Native PGO stage failed (likely LLVM version mismatch); falling back to standard release build"
        rm -rf "$PGO_DIR"
        cargo build --release -p kora-ctl --bin kora
    fi
else
    echo "==> Building Kora Desktop Ecosystem multicall release binary ($ARCH, v$VERSION)"
    cargo build --release -p kora-ctl --bin kora
fi

link_multicall_aliases "$RELEASE_BIN"

echo "==> Verifying minimal native dynamic link footprint (zero X11 / GTK / Qt / libxkbcommon / libpam)"
if ldd "$RELEASE_BIN/kora" | grep -E 'libX11|libgtk|libQt|libxkbcommon|libpam' >/dev/null 2>&1; then
    echo "ERROR: Forbidden shared library linked into multicall kora binary!"
    ldd "$RELEASE_BIN/kora"
    exit 1
fi
ls -lh "$RELEASE_BIN/kora"

STAGE="$(mktemp -d)"
chmod 755 "$STAGE"
trap 'rm -rf "$STAGE"' EXIT

mkdir -p \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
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
 Kora Desktop Ecosystem ships as a single shared-page multicall binary (kora)
 with symlinks for KoraBar, KoraShell, KoraLaunch, KoraShot, KoraNotify,
 KoraClip, KoraOSD, KoraPolkit, KoraLock, KoraWall, KoraAI, and KoraCtl
 (including the 0 Hz event-driven 3-in-1 kora daemon) with zero X11, GTK, Qt,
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

# Install single multicall binary and all 23 component + short-alias symlinks
install -Dm755 "$RELEASE_BIN/kora" "$STAGE/usr/bin/kora"
link_multicall_aliases "$STAGE/usr/bin"

# Desktop entries & icon
for desktop in kora-bar.desktop kora-shot.desktop io.kora.KoraShell.desktop kora-launch.desktop kora-ai.desktop; do
    install -Dm644 "$ROOT_DIR/packaging/debian/$desktop" "$STAGE/usr/share/applications/$desktop"
done
install -Dm644 "$ROOT_DIR/packaging/debian/kora.svg" "$STAGE/usr/share/icons/hicolor/scalable/apps/kora.svg"
for icon_alias in io.kora.KoraShell.svg kora-bar.svg kora-shell.svg kora-launch.svg kora-shot.svg kora-ai.svg; do
    ln -sf kora.svg "$STAGE/usr/share/icons/hicolor/scalable/apps/$icon_alias"
done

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

echo "==> Built unified multicall Debian package:"
ls -lh "$DEB_OUT"
dpkg-deb --info "$DEB_OUT"
