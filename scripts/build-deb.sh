#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VERSION="${KORA_VERSION:-0.4.0}"
ARCH="${DEB_ARCH:-$(dpkg --print-architecture 2>/dev/null || echo amd64)}"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
OUT_DIR="${OUT_DIR:-$ROOT_DIR/dist}"

mkdir -p "$OUT_DIR"

echo "==> Building Kora Desktop Ecosystem release binaries ($ARCH, v$VERSION)"
cd "$ROOT_DIR"
cargo build --release --workspace

RELEASE_BIN="$TARGET_DIR/release"

echo "==> Verifying minimal native dynamic link footprint (zero X11 / GTK / Qt / libxkbcommon / libpam)"
for bin in kora-bar kora-shell kora-launch kora-shot kora-notify kora-clip kora-osd kora-polkit kora-lock kora-wall kora-ai kora; do
    if ldd "$RELEASE_BIN/$bin" | grep -E 'libX11|libgtk|libQt|libxkbcommon|libpam' >/dev/null 2>&1; then
        echo "ERROR: Forbidden shared library linked into $bin!"
        ldd "$RELEASE_BIN/$bin"
        exit 1
    fi
done

build_pkg() {
    local pkg_name="$1"
    local description="$2"
    local depends="$3"
    shift 3
    local stage
    stage="$(mktemp -d)"
    mkdir -p "$stage/DEBIAN" "$stage/usr/bin"
    cat > "$stage/DEBIAN/control" <<EOF
Package: ${pkg_name}
Version: ${VERSION}
Section: x11
Priority: optional
Architecture: ${ARCH}
Maintainer: Kora Desktop Ecosystem Contributors <maintainers@kora.local>
Depends: ${depends}
Description: ${description}
EOF
    "$@" "$stage"
    dpkg-deb --build --root-owner-group "$stage" "$OUT_DIR/${pkg_name}_${VERSION}_${ARCH}.deb"
    rm -rf "$stage"
}

stage_bar() {
    local s="$1"
    install -Dm755 "$RELEASE_BIN/kora-bar" "$s/usr/bin/kora-bar"
    ln -sf kora-bar "$s/usr/bin/kbar"
    install -Dm644 "$ROOT_DIR/packaging/debian/kora-bar.desktop" "$s/usr/share/applications/kora-bar.desktop"
    install -Dm644 "$ROOT_DIR/packaging/debian/kora.svg" "$s/usr/share/icons/hicolor/scalable/apps/kora.svg"
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-bar.service" "$s/usr/lib/systemd/user/kora-bar.service"
}

stage_shell() {
    local s="$1"
    install -Dm755 "$RELEASE_BIN/kora-shell" "$s/usr/bin/kora-shell"
    ln -sf kora-shell "$s/usr/bin/kshell"
    install -Dm644 "$ROOT_DIR/packaging/debian/io.kora.KoraShell.desktop" "$s/usr/share/applications/io.kora.KoraShell.desktop"
}

stage_daemon() {
    local s="$1"
    install -Dm755 "$RELEASE_BIN/kora" "$s/usr/bin/kora"
    ln -sf kora "$s/usr/bin/kctl"
    for pair in "kora-notify:kntf" "kora-clip:kclip" "kora-osd:kosd"; do
        local b="${pair%%:*}"
        local alias="${pair##*:}"
        install -Dm755 "$RELEASE_BIN/$b" "$s/usr/bin/$b"
        ln -sf "$b" "$s/usr/bin/$alias"
    done
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-desktop.target" "$s/usr/lib/systemd/user/kora-desktop.target"
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-daemon.service" "$s/usr/lib/systemd/user/kora-daemon.service"
}

stage_extras() {
    local s="$1"
    for pair in "kora-launch:klaunch" "kora-shot:kshot" "kora-polkit:kpolkit" "kora-lock:klk" "kora-wall:kwall"; do
        local b="${pair%%:*}"
        local alias="${pair##*:}"
        install -Dm755 "$RELEASE_BIN/$b" "$s/usr/bin/$b"
        ln -sf "$b" "$s/usr/bin/$alias"
    done
    install -Dm644 "$ROOT_DIR/packaging/debian/kora-launch.desktop" "$s/usr/share/applications/kora-launch.desktop"
    install -Dm644 "$ROOT_DIR/packaging/debian/kora-shot.desktop" "$s/usr/share/applications/kora-shot.desktop"
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-polkit.service" "$s/usr/lib/systemd/user/kora-polkit.service"
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-lock.service" "$s/usr/lib/systemd/user/kora-lock.service"
    install -Dm644 "$ROOT_DIR/packaging/systemd/kora-wall.service" "$s/usr/lib/systemd/user/kora-wall.service"
}

stage_ai() {
    local s="$1"
    install -Dm755 "$RELEASE_BIN/kora-ai" "$s/usr/bin/kora-ai"
    ln -sf kora-ai "$s/usr/bin/kai"
    install -Dm644 "$ROOT_DIR/packaging/debian/kora-ai.desktop" "$s/usr/share/applications/kora-ai.desktop"
}

stage_suite() {
    local s="$1"
    mkdir -p "$s/usr/share/doc/kora-suite"
    install -Dm644 "$ROOT_DIR/README.md" "$s/usr/share/doc/kora-suite/README.md"
}

build_pkg "kora-bar" "KoraBar pure-Wayland desktop bar" "libc6" stage_bar
build_pkg "kora-shell" "KoraShell pure-Wayland terminal emulator & SSH/SFTP workbench" "libc6" stage_shell
build_pkg "kora-daemon" "KoraCtl CLI & 3-in-1 desktop services daemon (Notify/OSD/Clip/Bus)" "libc6" stage_daemon
build_pkg "kora-extras" "KoraLaunch, KoraShot, KoraPolkit, KoraLock, and KoraWall" "libc6" stage_extras
build_pkg "kora-ai" "KoraAI privacy-first Wayland AI drawer with secret redaction" "libc6" stage_ai
build_pkg "kora-suite" "Kora Desktop Ecosystem full pure-Wayland metapackage" \
    "kora-bar (= ${VERSION}), kora-shell (= ${VERSION}), kora-daemon (= ${VERSION}), kora-extras (= ${VERSION}), kora-ai (= ${VERSION})" \
    stage_suite

echo "==> Built Debian packages in $OUT_DIR:"
ls -lh "$OUT_DIR"/*.deb
