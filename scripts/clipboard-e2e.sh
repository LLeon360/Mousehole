#!/usr/bin/env bash
#
# End-to-end test of clipboard sharing on one Linux machine.
#
# Starts two Mousehole daemons, each with its own X display (and so its own
# clipboard), home folder, certificate and port. They authorize each other, one
# connects to the other, and the script checks that
#
#   1. text is copied from A to B
#   2. text is copied from B to A
#   3. the copied value is not sent back and forth afterwards
#   4. an image is copied from A to B without changing a pixel
#   5. copying works again after B was stopped and restarted
#
# Requirements: Xvfb, xclip, openssl, and python3 with Pillow.
# Usage, from the repository root after `cargo build --workspace`:
#   scripts/clipboard-e2e.sh

set -euo pipefail

BIN="target/debug/mousehole"
[ -x "$BIN" ] || { echo "build first: cargo build --workspace"; exit 1; }
for tool in Xvfb xclip openssl python3; do
  command -v "$tool" >/dev/null || { echo "missing required tool: $tool"; exit 1; }
done

# would point both daemons at the configuration of the user running the test
unset XDG_CONFIG_HOME

DA=/tmp/mh-e2e-A RA=/tmp/mh-e2e-runA DISP_A=:31 PORT_A=4242
DB=/tmp/mh-e2e-B RB=/tmp/mh-e2e-runB DISP_B=:32 PORT_B=4243
LOG_A=/tmp/mh-e2e-A.log LOG_B=/tmp/mh-e2e-B.log
PIDS=()

cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  rm -rf "$DA" "$DB" "$RA" "$RB" /tmp/mh-e2e-src.png /tmp/mh-e2e-dst.png
}
trap cleanup EXIT

rm -rf "$DA" "$DB" "$RA" "$RB" "$LOG_A" "$LOG_B"
mkdir -p "$DA" "$DB" "$RA" "$RB"
chmod 700 "$RA" "$RB"

echo "== starting X displays =="
Xvfb "$DISP_A" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
Xvfb "$DISP_B" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
sleep 2

# Runs in this shell rather than in $(...), so that `cleanup` sees the new PID.
start_daemon() { # $1 home $2 runtime dir $3 display $4 port $5 log file
  DISPLAY="$3" HOME="$1" XDG_RUNTIME_DIR="$2" \
    "$BIN" --port "$4" --cert-path "$1/cert.pem" \
    --capture-backend dummy --emulation-backend dummy daemon >>"$5" 2>&1 &
  DAEMON_PID=$!
  PIDS+=("$DAEMON_PID")
}

echo "== starting daemon A and B =="
start_daemon "$DA" "$RA" "$DISP_A" "$PORT_A" "$LOG_A"
start_daemon "$DB" "$RB" "$DISP_B" "$PORT_B" "$LOG_B"
PID_B=$DAEMON_PID
sleep 3

fp() { openssl x509 -in "$1" -outform DER 2>/dev/null | sha256sum | awk '{print $1}' | sed 's/../&:/g; s/:$//'; }
FP_A=$(fp "$DA/cert.pem"); FP_B=$(fp "$DB/cert.pem")
echo "   A fp = $FP_A"
echo "   B fp = $FP_B"

cliA() { HOME="$DA" XDG_RUNTIME_DIR="$RA" DISPLAY="$DISP_A" "$BIN" cli "$@"; }
cliB() { HOME="$DB" XDG_RUNTIME_DIR="$RB" DISPLAY="$DISP_B" "$BIN" cli "$@"; }

echo "== authorizing fingerprints and connecting A -> B =="
cliA authorize-key boxB "$FP_B"
cliB authorize-key boxA "$FP_A"
cliA add-client --hostname 127.0.0.1 --port "$PORT_B" --ips 127.0.0.1
cliA activate 0
sleep 3

setclip() { printf '%s' "$2" | DISPLAY="$1" xclip -selection clipboard; }
getclip() { DISPLAY="$1" xclip -selection clipboard -o 2>/dev/null; }
fail() { echo "FAIL: $1 (logs: $LOG_A $LOG_B)"; exit 1; }

echo "== test 1: text A -> B =="
M="text-A2B-$(date +%s%N)"; setclip "$DISP_A" "$M"; sleep 2
[ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "A->B text"

echo "== test 2: text B -> A =="
M="text-B2A-$(date +%s%N)"; setclip "$DISP_B" "$M"; sleep 2
[ "$(getclip "$DISP_A")" = "$M" ] && echo "PASS" || fail "B->A text"

echo "== test 3: the value is not sent back and forth =="
sleep 2
[ "$(getclip "$DISP_A")" = "$M" ] && [ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "value changed"

echo "== test 4: image A -> B (pixel-identical) =="
python3 - <<'PY'
from PIL import Image
img = Image.new('RGB', (64, 48))
px = img.load()
for y in range(48):
    for x in range(64):
        px[x, y] = ((x * 4) % 256, (y * 5) % 256, (x * y) % 256)
img.save('/tmp/mh-e2e-src.png')
PY
DISPLAY="$DISP_A" xclip -selection clipboard -t image/png -i /tmp/mh-e2e-src.png
sleep 2.5
DISPLAY="$DISP_B" xclip -selection clipboard -t image/png -o > /tmp/mh-e2e-dst.png 2>/dev/null
python3 - <<'PY' || exit 1
from PIL import Image
a = Image.open('/tmp/mh-e2e-src.png').convert('RGBA')
b = Image.open('/tmp/mh-e2e-dst.png').convert('RGBA')
assert a.size == b.size, f"size mismatch {a.size} != {b.size}"
assert list(a.getdata()) == list(b.getdata()), "pixels differ"
print("PASS")
PY

echo "== test 5: auto-reconnect (kill B, restart, sync resumes) =="
kill "$PID_B" 2>/dev/null || true
sleep 2
start_daemon "$DB" "$RB" "$DISP_B" "$PORT_B" "$LOG_B"
sleep 6
M="text-reconnect-$(date +%s%N)"; setclip "$DISP_A" "$M"; sleep 2.5
[ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "no resync after reconnect"

echo
echo "ALL CLIPBOARD E2E TESTS PASSED"
