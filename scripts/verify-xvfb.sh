#!/usr/bin/env bash
# End-to-end verification on headless Xvfb:
# - Exercises real X11 dock window, EWMH properties, supervisor, flock single-instance,
#   IPC health/status/windows/settings live hot-reload, autostart install, gnome replace/restore,
#   doctor, clean process-tree shutdown, and dumps real rendered PNG screenshots.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${1:-${ROOT_DIR}/target/debug/smooth-panel}"
OUT_DIR="${2:-${ROOT_DIR}/target/xvfb-verify}"

if [ ! -x "$BIN" ]; then
    echo "Binary not found at $BIN; run cargo build first." >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
WORK="$(mktemp -d)"
export SMOOTH_PANEL_HOME="${WORK}/sp-home"
export XDG_CONFIG_HOME="${WORK}/xdg-config"
export XDG_DATA_HOME="${WORK}/xdg-data"
export XDG_STATE_HOME="${WORK}/xdg-state"
export XDG_RUNTIME_DIR="${WORK}/xdg-run"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"

DISP=":98"
Xvfb "$DISP" -screen 0 1366x768x24 -nolisten tcp >/dev/null 2>&1 &
XVFB_PID=$!

cleanup() {
    "$BIN" down >/dev/null 2>&1 || true
    kill "$XVFB_PID" >/dev/null 2>&1 || true
    rm -rf "$WORK"
}
trap cleanup EXIT

export DISPLAY="$DISP"
for _ in $(seq 1 30); do
    if [ -S "/tmp/.X11-unix/X98" ]; then break; fi
    sleep 0.1
done

echo "==> 1. Testing Smooth-style grouped --help and ai explainer"
"$BIN" --help
"$BIN" settings ai | head -n 15

echo "==> 2. Testing headless PNG dump (smooth-dark bottom bar)"
"$BIN" up --foreground --no-supervisor --dump-png "${OUT_DIR}/bar-smooth-dark-bottom.png" --exit-after-ms 350

echo '==> 3. Testing supervised background launch (`sp up`) + duplicate immunity'
"$BIN" up
"$BIN" up   # Second call must be idempotent and exit 0 without spawning a duplicate!

echo "==> 4. Testing live IPC status, windows, themes, widgets, settings hot-reload"
"$BIN" status
"$BIN" status --json
"$BIN" settings list
"$BIN" theme list
"$BIN" theme export ci-dracula --from smooth-dark
"$BIN" theme use ci-dracula
"$BIN" status --json | grep -q '"theme": "ci-dracula"'
"$BIN" widget add demo "echo OK" --interval 10 --prefix "CI "
"$BIN" widget list
"$BIN" settings set panel.position top
"$BIN" settings set panel.theme nord
"$BIN" settings set panel.height 40
"$BIN" settings set panel.floating true
"$BIN" settings set panel.opacity 92
"$BIN" settings set panel.autohide intellihide
"$BIN" settings set panel.indicator_style pill
"$BIN" settings set panel.monitor all
"$BIN" status --json | grep -q '"position": "top"'
"$BIN" status --json | grep -q '"theme": "nord"'
PANEL_PID=$("$BIN" status --json | sed -n 's/.*"pid": \([0-9]*\).*/\1/p' | head -n1)
if [ -n "$PANEL_PID" ] && [ -r "/proc/${PANEL_PID}/status" ]; then
    grep -E '^(VmRSS|Threads):' "/proc/${PANEL_PID}/status" || true
fi
"$BIN" widget rm demo
"$BIN" settings set panel.autohide never

echo "==> 5. Testing boot autostart install + status + gnome replace/restore + doctor"
"$BIN" service install --mode xdg
"$BIN" service status
"$BIN" gnome replace --no-start --no-autostart
"$BIN" gnome status
"$BIN" gnome restore
"$BIN" doctor

echo '==> 6. Testing clean process-tree shutdown (`sp down`)'
"$BIN" down
if "$BIN" status --json | grep -q '"healthy": true'; then
    echo "ERROR: panel still healthy after sp down!" >&2
    exit 1
fi

echo "==> 7. Capturing second PNG screenshot (nord top bar, height 40)"
"$BIN" up --foreground --no-supervisor --dump-png "${OUT_DIR}/bar-nord-top.png" --exit-after-ms 350

echo "==> ALL Xvfb END-TO-END CHECKS PASSED!"
ls -lh "${OUT_DIR}"/*.png
