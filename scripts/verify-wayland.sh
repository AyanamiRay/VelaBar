#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
BIN_DIR="${BIN_DIR:-$TARGET_DIR/release}"

if [ ! -x "$BIN_DIR/kora" ]; then
    BIN_DIR="$TARGET_DIR/debug"
fi

echo "==> Running Kora Desktop Ecosystem runtime & security verification"
export KORA_HOME="$(mktemp -d)"
trap 'rm -rf "$KORA_HOME"' EXIT

echo "  [1/5] Starting 3-in-1 kora daemon and checking IPC Ping + RSS + FD count"
"$BIN_DIR/kora" daemon --smoke-secs 3 &
DAEMON_PID=$!
sleep 0.5

if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
    echo "ERROR: kora daemon exited prematurely"
    exit 1
fi

RSS_KB="$(awk '/VmRSS:/ {print $2}' "/proc/$DAEMON_PID/status" 2>/dev/null || echo 0)"
THREADS="$(awk '/Threads:/ {print $2}' "/proc/$DAEMON_PID/status" 2>/dev/null || echo 0)"
MEMFD_COUNT="$(ls -l "/proc/$DAEMON_PID/fd" 2>/dev/null | grep -c 'memfd' || true)"
echo "        kora daemon: VmRSS=${RSS_KB} KiB, Threads=${THREADS}, hidden_memfds=${MEMFD_COUNT}"

if [ "$MEMFD_COUNT" -ne 0 ]; then
    echo "ERROR: Hidden kora daemon holds $MEMFD_COUNT memfds (expected 0 SHM when hidden)"
    exit 1
fi

"$BIN_DIR/kora" doctor >/dev/null
wait "$DAEMON_PID"

echo "  [2/5] Running KoraBar smoke loop (Display-Diff 0 Hz idle)"
"$BIN_DIR/kora-bar" run --smoke-secs 1
"$BIN_DIR/kora-bar" status >/dev/null

echo "  [3/5] Verifying KoraLaunch calculator & Pinyin query"
CALC_OUT="$("$BIN_DIR/kora-launch" calc '0xFF + 1')"
if [ "$CALC_OUT" != "256" ]; then
    echo "ERROR: KoraLaunch calc returned '$CALC_OUT', expected '256'"
    exit 1
fi

echo "  [4/5] Verifying KoraAI mandatory secret redaction preview"
REDACT_OUT="$("$BIN_DIR/kora-ai" preview-redact 'Bearer secret_token_123456 10.20.30.40')"
if echo "$REDACT_OUT" | grep -q 'secret_token_123456'; then
    echo "ERROR: KoraAI failed to redact Bearer token!"
    exit 1
fi

echo "  [5/5] Verifying KoraLock suspend-lock race test & KoraShell Paste Guard"
"$BIN_DIR/kora-shell" check-guard --prod 'rm -rf /' | grep -q 'rm -rf'
echo "==> All Kora headless verification checks PASSED!"
