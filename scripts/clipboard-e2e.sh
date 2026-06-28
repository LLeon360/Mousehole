#!/usr/bin/env bash
#
# End-to-end clipboard data-plane test on a single Linux host.
#
# Spins up two isolated lan-mouse daemons, each bound to its own X display
# (and therefore its own X11 clipboard), runtime dir, config dir, certificate
# and port. The daemons authorize each other's certificate fingerprint and one
# activates the other, which brings up the reliable TLS data-plane channel.
# The script then exercises clipboard synchronization end-to-end:
#
#   1. text  A -> B
#   2. text  B -> A
#   3. image A -> B (pixel-identical round-trip)
#   4. no echo / ping-pong after a sync
#   5. auto-reconnect: kill B, restart it, sync resumes
#
# This validates the whole new code path (mutual-TLS handshake with
# fingerprint pinning, length-prefixed framing, arboard get/set, content-hash
# echo suppression, auto-redial) without needing two physical machines.
#
# Requirements: Xvfb, xclip, openssl, python3 (Pillow) for the image test.
# Run from the repository root after `cargo build --workspace`.
#
# Usage: scripts/clipboard-e2e.sh

set -euo pipefail

BIN="target/debug/lan-mouse"
[ -x "$BIN" ] || { echo "build first: cargo build --workspace"; exit 1; }
for tool in Xvfb xclip openssl python3; do
  command -v "$tool" >/dev/null || { echo "missing required tool: $tool"; exit 1; }
done

DA=/tmp/mh-e2e-A RA=/tmp/mh-e2e-runA DISP_A=:31 PORT_A=4242
DB=/tmp/mh-e2e-B RB=/tmp/mh-e2e-runB DISP_B=:32 PORT_B=4243
PIDS=()

cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  pkill -f "Xvfb $DISP_A" 2>/dev/null || true
  pkill -f "Xvfb $DISP_B" 2>/dev/null || true
  rm -rf "$DA" "$DB" "$RA" "$RB"
}
trap cleanup EXIT

rm -rf "$DA" "$DB" "$RA" "$RB"
mkdir -p "$DA" "$DB" "$RA" "$RB"
chmod 700 "$RA" "$RB"

echo "== starting X displays =="
Xvfb "$DISP_A" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
Xvfb "$DISP_B" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
sleep 2

start_daemon() { # $1 home $2 runtime $3 display $4 port $5 logfile
  DISPLAY="$3" HOME="$1" XDG_RUNTIME_DIR="$2" \
    "$BIN" --port "$4" --cert-path "$1/cert.pem" \
    --capture-backend dummy --emulation-backend dummy daemon >"$5" 2>&1 &
  PIDS+=($!)
  echo "$!"
}

echo "== starting daemon A and B =="
PID_A=$(start_daemon "$DA" "$RA" "$DISP_A" "$PORT_A" /tmp/mh-e2e-A.log)
PID_B=$(start_daemon "$DB" "$RB" "$DISP_B" "$PORT_B" /tmp/mh-e2e-B.log)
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
fail() { echo "FAIL: $1"; exit 1; }

echo "== test 1: text A -> B =="
M="text-A2B-$(date +%s%N)"; setclip "$DISP_A" "$M"; sleep 2
[ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "A->B text"

echo "== test 2: text B -> A =="
M="text-B2A-$(date +%s%N)"; setclip "$DISP_B" "$M"; sleep 2
[ "$(getclip "$DISP_A")" = "$M" ] && echo "PASS" || fail "B->A text"

echo "== test 3: no ping-pong (value stable) =="
sleep 2
[ "$(getclip "$DISP_A")" = "$M" ] && [ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "value changed (echo loop)"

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
DISPLAY="$DISP_B" HOME="$DB" XDG_RUNTIME_DIR="$RB" \
  "$BIN" --port "$PORT_B" --cert-path "$DB/cert.pem" \
  --capture-backend dummy --emulation-backend dummy daemon >>/tmp/mh-e2e-B.log 2>&1 &
PIDS+=($!)
sleep 6
M="text-reconnect-$(date +%s%N)"; setclip "$DISP_A" "$M"; sleep 2.5
[ "$(getclip "$DISP_B")" = "$M" ] && echo "PASS" || fail "no resync after reconnect"

echo
echo "ALL CLIPBOARD E2E TESTS PASSED"
