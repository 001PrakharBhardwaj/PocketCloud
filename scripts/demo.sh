#!/usr/bin/env bash
# End-to-end demo: one coordinator and three simulated devices on this machine.
#
#   laptop, android, iphone: each is a full peer that can store and serve files.
#
# Run from the repository root:  ./scripts/demo.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEMO="$ROOT/.demo"
BIN="$ROOT/target/debug"
SERVER="http://127.0.0.1:8090"
export NO_PROXY="127.0.0.1,localhost${NO_PROXY:+,$NO_PROXY}"
export no_proxy="$NO_PROXY"
export RUST_LOG="${RUST_LOG:-warn}"
export PC_PASSWORD="correct-horse-battery"

step() { printf '\n\033[1;36m== %s\033[0m\n' "$*"; }
pass() { printf '\033[1;32m   PASS\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31m   FAIL\033[0m %s\n' "$*"; exit 1; }
# Retry a check for up to 5 seconds (for work devices do in the background).
eventually() { for _ in $(seq 50); do if eval "$1"; then return 0; fi; sleep 0.1; done; return 1; }
pc()   { local dev=$1; shift; "$BIN/pocketcloud" --home "$DEMO/$dev" "$@"; }

declare -A PIDS
start_node() { "$BIN/pocketcloud" --home "$DEMO/$1" serve >"$DEMO/$1.log" 2>&1 & PIDS[$1]=$!; }
stop_node()  { kill -TERM "${PIDS[$1]}"; wait "${PIDS[$1]}" 2>/dev/null || true; unset "PIDS[$1]"; }
cleanup() {
  for pid in "${PIDS[@]}" ${COORD_PID:-}; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT

step "Build"
(cd "$ROOT" && cargo build --quiet)
rm -rf "$DEMO" && mkdir -p "$DEMO/files"

step "Start the coordinator"
"$BIN/pocketcloud-coordinator" --listen 127.0.0.1:8090 --db "$DEMO/coordinator.db" >"$DEMO/coordinator.log" 2>&1 &
COORD_PID=$!
for _ in $(seq 50); do curl -sf "$SERVER/health" >/dev/null && break; sleep 0.1; done

step "Create an account on the laptop; sign in on the phones"
pc laptop  signup --server "$SERVER" --email me@example.com
pc android login  --server "$SERVER" --email me@example.com
pc iphone  login  --server "$SERVER" --email me@example.com

step "Every device joins the cloud and lends some storage"
pc laptop  register --name laptop  --platform macos   --quota 1GB --listen 127.0.0.1:7101
pc android register --name android --platform android --quota 2GB --listen 127.0.0.1:7102
pc iphone  register --name iphone  --platform ios     --quota 5MB --listen 127.0.0.1:7103
for d in laptop android iphone; do start_node "$d"; done
sleep 1.5
pc laptop devices

step "Laptop creates folders and uploads a 20 MB photo, choosing to store it on the Android phone"
pc laptop mkdir Photos/2026
pc laptop mkdir Documents
head -c $((20 * 1024 * 1024)) /dev/urandom >"$DEMO/files/holiday.jpg"
pc laptop put "$DEMO/files/holiday.jpg" --to android --into Photos/2026
[ -f "$(ls "$DEMO"/android/blobs/* | head -1)" ] && pass "bytes are on the Android phone's disk" || fail "bytes are on the Android phone's disk"
[ -z "$(ls -A "$DEMO/laptop/blobs")" ] && pass "laptop kept no copy (exactly one physical copy)" || fail "laptop kept no copy (exactly one physical copy)"

step "Android uploads a document and stores it on the laptop; iPhone stores a note on itself"
head -c 300000 /dev/urandom >"$DEMO/files/report.pdf"
echo "remember the milk" >"$DEMO/files/note.txt"
pc android put "$DEMO/files/report.pdf" --to laptop --into Documents
pc iphone  put "$DEMO/files/note.txt"   --to this

step "The iPhone sees one unified library, organised in folders"
pc iphone ls
pc iphone ls Photos -r

step "Folders are virtual: renaming or moving changes the library, not where bytes live"
pc iphone mv Photos/2026/holiday.jpg Photos/2026/goa-beach.jpg
pc iphone mv note.txt Documents
pc iphone ls Documents
[ "$(ls "$DEMO/android/blobs" | wc -l)" = 1 ] && pass "the photo is still on the Android phone" || fail "the photo is still on the Android phone"

step "The iPhone downloads the original photo straight from the Android phone"
pc iphone get Photos/2026/goa-beach.jpg -o "$DEMO/files/holiday-from-iphone.jpg"
cmp "$DEMO/files/holiday.jpg" "$DEMO/files/holiday-from-iphone.jpg" && pass "downloaded file is byte-for-byte identical" || fail "downloaded file is byte-for-byte identical"

step "Capacity is enforced: the iPhone only lends 5 MB"
if out=$(pc laptop put "$DEMO/files/holiday.jpg" --to iphone 2>&1); then fail "upload should be refused"; fi
echo "   $out"; pass "upload refused with a clear reason"

step "Switch the Android phone off"
stop_node android
pc laptop devices
pc laptop ls
if out=$(pc laptop get goa-beach.jpg -o "$DEMO/files/x.jpg" 2>&1); then fail "download should be refused"; fi
echo "   $out"; pass "file stays in the library, marked unavailable"

step "Delete the photo while the Android phone is still offline"
pc laptop rm Photos/2026/goa-beach.jpg
pc laptop ls -r
[ -n "$(ls -A "$DEMO/android/blobs")" ] && pass "bytes still on the (offline) phone, deletion is queued" || fail "bytes still on the (offline) phone, deletion is queued"

step "Switch the Android phone back on"
start_node android
sleep 2
[ -z "$(ls -A "$DEMO/android/blobs")" ] && pass "phone removed the deleted photo as soon as it reconnected" || fail "phone removed the deleted photo as soon as it reconnected"
pc iphone get Documents/report.pdf -o "$DEMO/files/report-copy.pdf"
cmp "$DEMO/files/report.pdf" "$DEMO/files/report-copy.pdf" && pass "other files still work" || fail "other files still work"
pc laptop devices

step "Manage devices: rename one and change how much storage it lends"
pc laptop device rename iphone my-iphone
pc laptop device quota android 5GB
pc laptop devices

step "Move the report from the laptop to the Android phone (copy, verify, then delete the old copy)"
REPORT_ID=$(ls "$DEMO/laptop/blobs")
pc laptop relocate Documents/report.pdf --to android
[ -f "$DEMO/android/blobs/$REPORT_ID" ] && pass "the report is now on the Android phone" || fail "report not on android"
eventually '[ ! -e "$DEMO/laptop/blobs/$REPORT_ID" ]' && pass "the laptop deleted its old copy" || fail "laptop kept a copy"
pc iphone get Documents/report.pdf -o "$DEMO/files/report-moved.pdf"
cmp "$DEMO/files/report.pdf" "$DEMO/files/report-moved.pdf" && pass "same bytes, same place in the library" || fail "moved report differs"

step "Retire the iPhone: move its files to the laptop, then remove it"
pc laptop device remove my-iphone --move-files-to laptop
eventually '! kill -0 "${PIDS[iphone]}" 2>/dev/null' && pass "the iPhone's node stopped by itself once it was removed" || fail "iphone node still running"
wait "${PIDS[iphone]}" 2>/dev/null || true; unset "PIDS[iphone]"
pc laptop devices
pc laptop ls -r
pc android get Documents/note.txt -o "$DEMO/files/note-copy.txt"
cmp "$DEMO/files/note.txt" "$DEMO/files/note-copy.txt" && pass "the iPhone's note lives on, now on the laptop" || fail "note lost"

step "Health check: every device checks its disk against the library"
pc laptop status
pc laptop status | grep -q "No problems found" && pass "every file is where the cloud expects it" || fail "status reports problems"

step "Account security: change the password; devices stay connected, old sign-ins end"
PC_NEW_PASSWORD="an-even-better-password" pc laptop passwd
if out=$(pc visitor login --server "$SERVER" --email me@example.com 2>&1); then fail "old password should be refused"; fi
echo "   $out"; pass "the old password no longer works"
PC_PASSWORD="an-even-better-password" pc visitor login --server "$SERVER" --email me@example.com
pc visitor sessions
pc visitor logout
pc laptop devices >/dev/null && pass "devices keep working with their own keys" || fail "device lost access"

step "Devices refuse requests without a valid ticket from the coordinator"
FILE_ID=$(ls "$DEMO/laptop/blobs" | head -1)
code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:7101/blobs/$FILE_ID")
[ "$code" = 401 ] && pass "no ticket: refused ($code)" || fail "no ticket: refused ($code)"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'x-pocketcloud-ticket: forged' "http://127.0.0.1:7101/blobs/$FILE_ID")
[ "$code" = 403 ] && pass "forged ticket: refused ($code)" || fail "forged ticket: refused ($code)"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'x-pocketcloud-ticket: forged' "http://127.0.0.1:7101/blobs/..%2F..%2Fconfig.json")
[ "$code" = 400 ] && pass "path tricks: refused ($code)" || fail "path tricks: refused ($code)"

printf '\n\033[1;32mAll checks passed.\033[0m Logs and data are in %s\n' "$DEMO"
