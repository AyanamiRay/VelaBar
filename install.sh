#!/usr/bin/env sh
# smooth-panel installer — modeled on SmooAI/smooth's install.sh.
# Supports local source install (inside repo) or release tarball install,
# installs `smooth-panel` + short `sp` symlink, icon, and optional autostart/gnome-panel replacement.
#
# Usage:
#   ./install.sh                              # build & install from local checkout
#   ./install.sh --autostart                  # also enable bug-free Debian boot autostart
#   ./install.sh --replace-gnome              # also disable gnome-panel (reversible) & enable autostart
#   INSTALL_DIR=/usr/local/bin ./install.sh   # custom install directory
set -eu

REPO="${SMOOTH_PANEL_REPO:-AyanamiRay/gnome-smooth-panel}"
BIN_NAME="smooth-panel"
ALIAS_NAME="sp"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps"

DO_AUTOSTART=0
DO_REPLACE_GNOME=0
FORCE_RELEASE=0

for arg in "$@"; do
    case "$arg" in
        --autostart) DO_AUTOSTART=1 ;;
        --replace-gnome) DO_REPLACE_GNOME=1; DO_AUTOSTART=1 ;;
        --release) FORCE_RELEASE=1 ;;
        -h|--help)
            cat <<'EOF'
smooth-panel installer

Options:
  --autostart       Enable bug-free Debian boot autostart (`sp service install`)
  --replace-gnome   Reversibly replace gnome-panel + enable autostart (`sp gnome replace`)
  --release         Download prebuilt release binary instead of building from local source
  -h, --help        Show this help
EOF
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

case "$(uname -s)" in
    Linux) OS="linux" ;;
    *)
        echo "smooth-panel is designed for Debian/Linux desktops (detected: $(uname -s))." >&2
        exit 1
        ;;
esac

case "$(uname -m)" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="aarch64" ;;
    *)
        echo "Unsupported architecture: $(uname -m)" >&2
        exit 1
        ;;
esac

SCRIPT_DIR=""
if [ -n "${0:-}" ] && [ -f "$0" ]; then
    SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
fi

mkdir -p "$INSTALL_DIR" "$ICON_DIR"

if [ "$FORCE_RELEASE" -eq 0 ] && [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/Cargo.toml" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "Rust toolchain (cargo) not found. Install it first: https://rustup.rs" >&2
        echo "Or install a prebuilt Debian package: sudo apt install ./smooth-panel_*.deb" >&2
        exit 1
    fi
    echo "Building smooth-panel (release) from ${SCRIPT_DIR}..."
    TARGET_DIR="${CARGO_TARGET_DIR:-${SCRIPT_DIR}/target}"
    (cd "$SCRIPT_DIR" && cargo build --release --bin "$BIN_NAME")
    install -m 0755 "${TARGET_DIR}/release/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
    if [ -f "${SCRIPT_DIR}/packaging/debian/smooth-panel.svg" ]; then
        install -m 0644 "${SCRIPT_DIR}/packaging/debian/smooth-panel.svg" "${ICON_DIR}/smooth-panel.svg"
    fi
else
    ASSET="${BIN_NAME}-${OS}-${ARCH}.tar.gz"
    URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
    echo "Downloading ${ASSET} from ${URL}..."
    TMPDIR=$(mktemp -d)
    trap 'rm -rf "$TMPDIR"' EXIT
    if ! curl -fsSL "$URL" -o "${TMPDIR}/${ASSET}"; then
        echo "Download failed: ${URL}" >&2
        echo "Tip: clone the repository and run ./install.sh to build from source." >&2
        exit 1
    fi
    tar xzf "${TMPDIR}/${ASSET}" -C "$TMPDIR"
    install -m 0755 "${TMPDIR}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
fi

# `sp` is the short Smooth-style alias pointing to `smooth-panel`
ln -sfn "${INSTALL_DIR}/${BIN_NAME}" "${INSTALL_DIR}/${ALIAS_NAME}"

echo ""
echo "✓ smooth-panel installed to ${INSTALL_DIR}/${BIN_NAME}"
echo "✓ short alias linked at     ${INSTALL_DIR}/${ALIAS_NAME}"
echo ""

case ":$PATH:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        echo "Add ${INSTALL_DIR} to your PATH (append to ~/.bashrc or ~/.profile):"
        echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
        echo ""
        ;;
esac

if [ "$DO_REPLACE_GNOME" -eq 1 ]; then
    "${INSTALL_DIR}/${BIN_NAME}" gnome replace
elif [ "$DO_AUTOSTART" -eq 1 ]; then
    "${INSTALL_DIR}/${BIN_NAME}" service install
fi

echo "Get started:"
echo "  sp gnome replace   # reversibly disable gnome-panel, enable autostart & start smooth-panel"
echo "  sp service install # enable bug-free boot autostart (XDG Panel-phase + systemd user)"
echo "  sp doctor          # verify Debian display, autostart, fonts, and health"
echo "  sp --help          # see all commands"
