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
HTTP="http://127.0.0.1:8090"
export NO_PROXY="127.0.0.1,localhost${NO_PROXY:+,$NO_PROXY}"
export no_proxy="$NO_PROXY"
export RUST_LOG="${RUST_LOG:-warn,iroh=error,iroh_relay=error,noq=error,noq_proto=error,noq_udp=error}"
export PC_PASSWORD="correct-horse-battery"

step() { printf '\n\033[1;36m== %s\033[0m\n' "$*"; }
pass() { printf '\033[1;32m   PASS\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31m   FAIL\033[0m %s\n' "$*"; exit 1; }
# Retry a check for up to 5 seconds, or $2 tenths of a second (for work devices
# do in the background).
eventually() { for _ in $(seq "${2:-50}"); do if eval "$1"; then return 0; fi; sleep 0.1; done; return 1; }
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
# Everything runs on this machine, so no relays; any free UDP port.
# Backups are checked every second here (every 5 minutes normally).
"$BIN/pocketcloud-coordinator" --db "$DEMO/coordinator.db" --relay none --bind 127.0.0.1:0 \
  --listen 127.0.0.1:8090 --backup-check-secs 1 >"$DEMO/coordinator.log" 2>&1 &
COORD_PID=$!
for _ in $(seq 50); do curl -sf "$HTTP/health" >/dev/null && break; sleep 0.1; done
# Devices reach the coordinator by its cloud address: encrypted, and only the
# coordinator holding that identity can answer.
SERVER=$(grep -o 'pocketcloud://[^ ]*' "$DEMO/coordinator.log" | head -1)
[ -n "$SERVER" ] && pass "cloud address: ${SERVER:0:40}..." || fail "coordinator printed no cloud address"

step "Create an account on the laptop; sign in on the phones"
pc laptop  signup --server "$SERVER" --email me@example.com
pc android login  --server "$SERVER" --email me@example.com
pc iphone  login  --server "$SERVER" --email me@example.com

step "Every device joins the cloud and lends some storage"
# All three run on this machine, so they talk directly, without the public relays.
for d in laptop android iphone; do pc "$d" network --relay none --bind 127.0.0.1:0 >/dev/null; done
pc laptop  register --name laptop  --platform macos   --quota 1GB
pc android register --name android --platform android --quota 2GB
pc iphone  register --name iphone  --platform ios     --quota 5MB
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

step "An interrupted download continues where it stopped"
# Leave behind what an earlier, interrupted download had received: the first 8 MB.
PHOTO_ID=$(ls "$DEMO/android/blobs")
head -c $((8 * 1024 * 1024)) "$DEMO/files/holiday.jpg" >"$DEMO/files/.goa-beach.jpg.${PHOTO_ID:0:8}.pocketcloud-part"
out=$(pc laptop get Photos/2026/goa-beach.jpg -o "$DEMO/files/goa-beach.jpg")
echo "$out" | sed 's/^/   /'
echo "$out" | grep -q "continued from 8.0 MB" && pass "only the missing 12 MB was sent" || fail "download did not continue"
cmp "$DEMO/files/holiday.jpg" "$DEMO/files/goa-beach.jpg" && pass "and the result is byte-for-byte identical" || fail "resumed download differs"

step "A web browser (as on the iPhone) uses PocketCloud through the laptop's gateway"
"$BIN/pocketcloud" --home "$DEMO/laptop" web --listen 127.0.0.1:8800 >"$DEMO/web.log" 2>&1 & PIDS[web]=$!
WEB="http://127.0.0.1:8800"
for _ in $(seq 50); do curl -sf "$WEB/" >/dev/null && break; sleep 0.1; done
TOKEN=$(curl -sf "$WEB/api/login" -H 'content-type: application/json' \
  -d "{\"email\":\"me@example.com\",\"password\":\"$PC_PASSWORD\"}" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
[ -n "$TOKEN" ] && pass "signed in from the browser" || fail "browser sign-in"
curl -sf "$WEB/files/$PHOTO_ID/content" -H "authorization: Bearer $TOKEN" -o "$DEMO/files/goa-web.jpg"
cmp "$DEMO/files/holiday.jpg" "$DEMO/files/goa-web.jpg" && pass "the photo streams from the phone, whole and verified" || fail "web download differs"
curl -sf "$WEB/files/$PHOTO_ID/content" -H "authorization: Bearer $TOKEN" -H 'range: bytes=1000-1999' -o "$DEMO/files/goa-part"
cmp "$DEMO/files/goa-part" <(tail -c +1001 "$DEMO/files/holiday.jpg" | head -c 1000) && pass "byte ranges work (videos can seek)" || fail "range request"
python3 - "$DEMO/files/sunrise.png" <<'PY'
import struct, sys, zlib
w, h = 640, 480
rows = b"".join(b"\0" + bytes(c for x in range(w) for c in (255, min(255, 60 + y // 2), 40 + x // 4)) for y in range(h))
chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
open(sys.argv[1], "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
PY
pc laptop put "$DEMO/files/sunrise.png" --to android --into Photos/2026 >/dev/null
SUNRISE_ID=$(ls "$DEMO/android/blobs" | grep -v "$PHOTO_ID")
KEY=$(curl -sf -X POST "$WEB/gateway/media-key" -H "authorization: Bearer $TOKEN" | sed -n 's/.*"key":"\([^"]*\)".*/\1/p')
curl -sf "$WEB/files/$SUNRISE_ID/preview?k=$KEY" -o "$DEMO/files/sunrise-preview.jpg"
[ "$(head -c 2 "$DEMO/files/sunrise-preview.jpg" | od -An -tx1 | tr -d ' ')" = "ffd8" ] \
  && pass "a preview of the new photo, made by the phone: $(wc -c <"$DEMO/files/sunrise-preview.jpg") bytes instead of $(wc -c <"$DEMO/files/sunrise.png")" \
  || fail "no preview"
[ -f "$DEMO/android/previews/$SUNRISE_ID.jpg" ] && pass "the preview lives on the phone, next to the photo" || fail "preview not on the phone"
curl -sf -X DELETE "$WEB/api/files/$SUNRISE_ID" -H "authorization: Bearer $TOKEN" >/dev/null
eventually "[ ! -e '$DEMO/android/blobs/$SUNRISE_ID' ] && [ ! -e '$DEMO/android/previews/$SUNRISE_ID.jpg' ]" 150 \
  && pass "deleted from the browser: the photo and its preview are gone from the phone" || fail "delete from the browser"
kill "${PIDS[web]}"; wait "${PIDS[web]}" 2>/dev/null || true; unset "PIDS[web]"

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

step "The coordinator is backed up on the owner's devices"
touch "$DEMO/before-change"; sleep 1
pc laptop mkdir Backed-up
# Backups are only taken after a change, so one newer than the change includes it.
eventually '[ "$(ls -t "$DEMO"/android/coordinator-backups/*.pcbackup 2>/dev/null | head -1)" -nt "$DEMO/before-change" ]' 150 \
  && pass "the phone keeps a backup taken after the latest change" || fail "no recent backup on the phone"
pc android backups
NEWEST=$(ls -t "$DEMO"/android/coordinator-backups/*.pcbackup | head -1)
mkdir -p "$DEMO/restored"
out=$("$BIN/pocketcloud-coordinator" --db "$DEMO/restored/coordinator.db" restore "$NEWEST" 2>&1)
echo "$out" | head -1 | sed 's/^/   /'
echo "$out" | grep -q "1 account(s)" && pass "a lost coordinator can be rebuilt from it" || fail "restore"
cmp -s "$DEMO/coordinator.key" "$DEMO/restored/coordinator.key" && pass "with the same key, so the same cloud address" || fail "key differs"

step "Account security: change the password; devices stay connected, old sign-ins end"
PC_NEW_PASSWORD="an-even-better-password" pc laptop passwd
if out=$(pc visitor login --server "$SERVER" --email me@example.com 2>&1); then fail "old password should be refused"; fi
echo "   $out"; pass "the old password no longer works"
PC_PASSWORD="an-even-better-password" pc visitor login --server "$SERVER" --email me@example.com
pc visitor sessions
pc visitor logout
pc laptop devices >/dev/null && pass "devices keep working with their own keys" || fail "device lost access"

step "A tablet joins with an invitation: no address or password typed"
INVITE=$(pc laptop invite)
LINK=$(echo "$INVITE" | grep -o "pocketcloud://[^']*pair=[0-9a-f]*" | head -1)
[ -n "$LINK" ] && pass "the laptop shows a QR code and a link that works once, for 10 minutes" || fail "no invitation"
pc tablet network --relay none --bind 127.0.0.1:0 >/dev/null
pc tablet pair "$LINK" --name tablet --platform android --quota 1GB
pc laptop devices | grep -q tablet && pass "the tablet is one of your devices" || fail "tablet missing"
if out=$(pc visitor2 pair "$LINK" --name second-try 2>&1); then fail "an invitation should work once"; fi
echo "   $out"; pass "the same invitation can't be used twice"

step "Every device has its own network identity; connections must prove it"
ids=$(for d in laptop android iphone; do sed -n 's/^  device identity *//p' "$DEMO/$d.log"; done)
echo "$ids" | sed 's/^/   /'
[ "$(echo "$ids" | grep -cE '^[0-9a-f]{64}$')" = 3 ] && pass "three identities" || fail "three identities"
[ "$(echo "$ids" | sort -u | wc -l)" = 3 ] && pass "each one different" || fail "each one different"
echo "   (tickets, forged tickets and path tricks are checked in crates/tests/tests/basics.rs)"

step "The coordinator stops: devices still show the library and read files from each other"
kill -TERM "$COORD_PID"; wait "$COORD_PID" 2>/dev/null || true; COORD_PID=
# The phone's node notices when its heartbeat gets no answer (after the usual wait to connect).
eventually 'grep -q "\"reachable\":false" "$DEMO/android/library/contact.json" 2>/dev/null' 400 \
  && pass "the phone noticed the coordinator is gone" || fail "the phone didn't notice"
pc android ls -r
pc android get Documents/note.txt -o "$DEMO/files/note-offline.txt"
cmp "$DEMO/files/note.txt" "$DEMO/files/note-offline.txt" \
  && pass "the phone read the note straight from the laptop, vouching for itself with its own key" || fail "note"
pc android get Documents/report.pdf -o "$DEMO/files/report-offline.pdf"
cmp "$DEMO/files/report.pdf" "$DEMO/files/report-offline.pdf" \
  && pass "and the report from its own storage" || fail "report"

printf '\n\033[1;32mAll checks passed.\033[0m Logs and data are in %s\n' "$DEMO"
