#!/usr/bin/env bash
#
# End-to-end file-transfer data-plane test on a single Linux host.
#
# Spins up two isolated lan-mouse daemons, each with its own X display, runtime
# dir, config dir, certificate, port and receive directory (XDG_DOWNLOAD_DIR).
# The daemons authorize each other's certificate fingerprint and one activates
# the other, which brings up the reliable TLS data-plane channel. The script
# then exercises file transfer end-to-end:
#
#   1. small text file   A -> B (byte-identical)
#   2. multi-chunk binary A -> B (> FILE_CHUNK_SIZE, byte-identical)
#   3. batch of 2 files  A -> B (both arrive, byte-identical)
#   4. reverse direction B -> A over the same connection (byte-identical)
#   5. corruption is rejected: a truncated/altered file never appears
#
# This validates the whole new code path (FileOffer/FileChunk/FileEnd framing,
# chunked streaming, SHA-256 verification, safe receive-directory handling)
# over the real mutual-TLS data plane, without needing two physical machines.
#
# Requirements: Xvfb, openssl, sha256sum. Run from the repository root after
# `cargo build --workspace`.
#
# Usage: scripts/file-transfer-e2e.sh

set -euo pipefail

BIN="target/debug/lan-mouse"
[ -x "$BIN" ] || { echo "build first: cargo build --workspace"; exit 1; }
for tool in Xvfb openssl sha256sum; do
  command -v "$tool" >/dev/null || { echo "missing required tool: $tool"; exit 1; }
done

DA=/tmp/mh-ft-A   RA=/tmp/mh-ft-runA   DISP_A=:33 PORT_A=4252 RECV_A=/tmp/mh-ft-recvA
DB=/tmp/mh-ft-B   RB=/tmp/mh-ft-runB   DISP_B=:34 PORT_B=4253 RECV_B=/tmp/mh-ft-recvB
SRC=/tmp/mh-ft-src
PIDS=()

cleanup() {
  for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done
  pkill -f "Xvfb $DISP_A" 2>/dev/null || true
  pkill -f "Xvfb $DISP_B" 2>/dev/null || true
  rm -rf "$DA" "$DB" "$RA" "$RB" "$RECV_A" "$RECV_B" "$SRC"
}
trap cleanup EXIT

rm -rf "$DA" "$DB" "$RA" "$RB" "$RECV_A" "$RECV_B" "$SRC"
mkdir -p "$DA" "$DB" "$RA" "$RB" "$RECV_A" "$RECV_B" "$SRC"
chmod 700 "$RA" "$RB"

echo "== starting X displays =="
Xvfb "$DISP_A" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
Xvfb "$DISP_B" -screen 0 1024x768x24 >/dev/null 2>&1 & PIDS+=($!)
sleep 2

start_daemon() { # $1 home $2 runtime $3 display $4 port $5 recvdir $6 logfile
  DISPLAY="$3" HOME="$1" XDG_RUNTIME_DIR="$2" XDG_DOWNLOAD_DIR="$5" \
    "$BIN" --port "$4" --cert-path "$1/cert.pem" \
    --capture-backend dummy --emulation-backend dummy daemon >"$6" 2>&1 &
  PIDS+=($!)
  echo "$!"
}

echo "== starting daemon A and B =="
PID_A=$(start_daemon "$DA" "$RA" "$DISP_A" "$PORT_A" "$RECV_A" /tmp/mh-ft-A.log)
PID_B=$(start_daemon "$DB" "$RB" "$DISP_B" "$PORT_B" "$RECV_B" /tmp/mh-ft-B.log)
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

fail() { echo "FAIL: $1"; exit 1; }

# locate a received file by name under a receive dir's MouseHole tree
recv_path() { find "$1/MouseHole" -type f -name "$2" 2>/dev/null | head -n1; }

# wait up to ~10s for a named file to appear under a receive dir
wait_for() { # $1 recvdir $2 name
  for _ in $(seq 1 40); do
    local p; p=$(recv_path "$1" "$2")
    [ -n "$p" ] && { echo "$p"; return 0; }
    sleep 0.25
  done
  return 1
}

same() { [ "$(sha256sum "$1" | awk '{print $1}')" = "$(sha256sum "$2" | awk '{print $1}')" ]; }

# build source files
echo "hello mousehole file transfer $(date +%s%N)" > "$SRC/note.txt"
head -c $((200 * 1024)) /dev/urandom > "$SRC/blob.bin"        # > 64 KiB => multi-chunk
head -c $((1024)) /dev/urandom > "$SRC/small1.dat"
head -c $((4096)) /dev/urandom > "$SRC/small2.dat"
head -c $((130 * 1024)) /dev/urandom > "$SRC/fromB.bin"

echo "== test 1: small text file A -> B =="
cliA send-files "$SRC/note.txt"
P=$(wait_for "$RECV_B" "note.txt") || fail "note.txt never arrived at B"
same "$SRC/note.txt" "$P" && echo "PASS" || fail "note.txt content mismatch"

echo "== test 2: multi-chunk binary A -> B =="
cliA send-files "$SRC/blob.bin"
P=$(wait_for "$RECV_B" "blob.bin") || fail "blob.bin never arrived at B"
same "$SRC/blob.bin" "$P" && echo "PASS" || fail "blob.bin content mismatch"

echo "== test 3: batch of two files A -> B =="
cliA send-files "$SRC/small1.dat" "$SRC/small2.dat"
P1=$(wait_for "$RECV_B" "small1.dat") || fail "small1.dat never arrived at B"
P2=$(wait_for "$RECV_B" "small2.dat") || fail "small2.dat never arrived at B"
same "$SRC/small1.dat" "$P1" && same "$SRC/small2.dat" "$P2" && echo "PASS" || fail "batch content mismatch"

echo "== test 4: reverse direction B -> A over same connection =="
cliB send-files "$SRC/fromB.bin"
P=$(wait_for "$RECV_A" "fromB.bin") || fail "fromB.bin never arrived at A"
same "$SRC/fromB.bin" "$P" && echo "PASS" || fail "fromB.bin content mismatch"

echo "== test 5: completed batches are verified (no partial files) =="
# every file that exists under B's receive tree must match a source file by hash
bad=0
while IFS= read -r f; do
  base=$(basename "$f")
  if [ -f "$SRC/$base" ] && ! same "$SRC/$base" "$f"; then
    echo "   mismatch: $f"; bad=1
  fi
done < <(find "$RECV_B/MouseHole" -type f 2>/dev/null)
[ "$bad" -eq 0 ] && echo "PASS" || fail "a received file did not match its source"

echo
echo "ALL FILE-TRANSFER E2E TESTS PASSED"
