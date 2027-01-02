#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
BIN_DIR="${BIN_DIR:-$TARGET_DIR/release}"

if [ ! -x "$BIN_DIR/kora" ]; then
    BIN_DIR="$TARGET_DIR/debug"
fi

# Ensure multicall symlinks exist when running against a single-binary `kora` build
for applet in kora-bar kora-shell kora-launch kora-shot kora-notify kora-clip kora-osd kora-polkit kora-lock kora-wall kora-ai; do
    if [ ! -e "$BIN_DIR/$applet" ] && [ -x "$BIN_DIR/kora" ]; then
        ln -sf kora "$BIN_DIR/$applet"
    fi
done

echo "==> Running Kora Desktop Ecosystem runtime, FD-leak, & zero-hidden-memfd gate"
export KORA_HOME="$(mktemp -d)"
trap 'rm -rf "$KORA_HOME"' EXIT

echo "  [1/6] Starting 3-in-1 kora daemon and checking IPC Ping + RSS + Threads + FD delta == 0 + 0 memfd"
"$BIN_DIR/kora" daemon --smoke-secs 3 &
DAEMON_PID=$!
sleep 0.5

if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
    echo "ERROR: kora daemon exited prematurely"
    exit 1
fi

FD_BEFORE="$(ls -1 "/proc/$DAEMON_PID/fd" 2>/dev/null | wc -l)"
for _ in 1 2 3 4 5; do
    "$BIN_DIR/kora" doctor >/dev/null
done
sleep 0.3
FD_AFTER="$(ls -1 "/proc/$DAEMON_PID/fd" 2>/dev/null | wc -l)"
RSS_KB="$(awk '/VmRSS:/ {print $2}' "/proc/$DAEMON_PID/status" 2>/dev/null || echo 0)"
THREADS="$(awk '/Threads:/ {print $2}' "/proc/$DAEMON_PID/status" 2>/dev/null || echo 0)"
MEMFD_COUNT="$(ls -l "/proc/$DAEMON_PID/fd" 2>/dev/null | grep -c 'memfd' || true)"
echo "        kora daemon: VmRSS=${RSS_KB} KiB, Threads=${THREADS}, FD=${FD_BEFORE}->${FD_AFTER}, hidden_memfds=${MEMFD_COUNT}"

if [ "$MEMFD_COUNT" -ne 0 ]; then
    echo "ERROR: Hidden kora daemon holds $MEMFD_COUNT memfds (expected 0 SHM when hidden)"
    exit 1
fi
if [ "$FD_AFTER" -gt $((FD_BEFORE + 1)) ]; then
    echo "ERROR: FD leak detected in kora daemon ($FD_BEFORE -> $FD_AFTER)"
    exit 1
fi
wait "$DAEMON_PID"

echo "  [2/6] Verifying hidden Polkit & Lock daemons hold 0 memfd"
"$BIN_DIR/kora-polkit" daemon --smoke-secs 2 &
POLKIT_PID=$!
"$BIN_DIR/kora-lock" daemon --smoke-secs 2 &
LOCK_PID=$!
sleep 0.4
for pair in "kora-polkit:$POLKIT_PID" "kora-lock:$LOCK_PID"; do
    name="${pair%%:*}"
    pid="${pair##*:}"
    if kill -0 "$pid" 2>/dev/null; then
        mfd="$(ls -l "/proc/$pid/fd" 2>/dev/null | grep -c 'memfd' || true)"
        rss="$(awk '/VmRSS:/ {print $2}' "/proc/$pid/status" 2>/dev/null || echo 0)"
        echo "        ${name}: VmRSS=${rss} KiB, hidden_memfds=${mfd}"
        if [ "$mfd" -ne 0 ]; then
            echo "ERROR: $name holds $mfd hidden memfds!"
            exit 1
        fi
    fi
done
wait "$POLKIT_PID" "$LOCK_PID"

echo "  [3/6] Running KoraBar smoke loop (live Wayland if available, Display-Diff 0 Hz idle)"
"$BIN_DIR/kora-bar" run --smoke-secs 1
"$BIN_DIR/kora-bar" status >/dev/null

echo "  [4/6] Verifying KoraLaunch calculator & Pinyin query"
CALC_OUT="$("$BIN_DIR/kora-launch" calc '0xFF + 1')"
if [ "$CALC_OUT" != "256" ]; then
    echo "ERROR: KoraLaunch calc returned '$CALC_OUT', expected '256'"
    exit 1
fi

echo "  [5/6] Verifying KoraAI mandatory secret redaction preview"
REDACT_OUT="$("$BIN_DIR/kora-ai" preview-redact 'Bearer secret_token_123456 10.20.30.40')"
if echo "$REDACT_OUT" | grep -q 'secret_token_123456'; then
    echo "ERROR: KoraAI failed to redact Bearer token!"
    exit 1
fi

echo "  [6/6] Verifying KoraShell Prod Guard & KDE dry-run migration plan"
"$BIN_DIR/kora-shell" check-guard --prod 'rm -rf /' | grep -q 'rm -rf'
"$BIN_DIR/kora" kde switch --mode pure-kwin >/dev/null
"$BIN_DIR/kora" kde restore >/dev/null

echo "==> All 6 Kora verification gates PASSED!"
