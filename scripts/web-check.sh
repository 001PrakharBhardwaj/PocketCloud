#!/usr/bin/env bash
# Drives the web interface in a real browser (Chromium, via Playwright):
# sign in, make a folder, upload to a chosen device, view, rename, move,
# store elsewhere, delete, add a device with an invitation, carry on while the
# coordinator is off, sign out.
# Screenshots go to .web-check/.
#
# Needs Node.js and Playwright with Chromium:
#   npm install --prefix scripts/web-check && npx --prefix scripts/web-check playwright install chromium
# (or a Playwright that `require('playwright')` already finds).
# Run from the repository root:  ./scripts/web-check.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHECK="$ROOT/.web-check"
BIN="$ROOT/target/debug"
export NO_PROXY="127.0.0.1,localhost${NO_PROXY:+,$NO_PROXY}"
export no_proxy="$NO_PROXY"
export RUST_LOG="${RUST_LOG:-warn,iroh=error,iroh_relay=error,noq=error,noq_proto=error,noq_udp=error}"
export PC_PASSWORD="correct-horse-battery"

PIDS=()
cleanup() { for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done; wait 2>/dev/null || true; }
trap cleanup EXIT
pc() { local dev=$1; shift; "$BIN/pocketcloud" --home "$CHECK/$dev" "$@"; }

(cd "$ROOT" && cargo build --quiet)
rm -rf "$CHECK" && mkdir -p "$CHECK"

"$BIN/pocketcloud-coordinator" --db "$CHECK/coordinator.db" --relay none --bind 127.0.0.1:0 \
  --listen 127.0.0.1:8091 >"$CHECK/coordinator.log" 2>&1 &
PIDS+=($!)
# The check stops the coordinator near the end, to see the page carry on without it.
export PC_COORDINATOR_PID=$!
for _ in $(seq 50); do curl -sf http://127.0.0.1:8091/health >/dev/null && break; sleep 0.1; done
SERVER=$(grep -o 'pocketcloud://[^ ]*' "$CHECK/coordinator.log" | head -1)

pc laptop signup --server "$SERVER" --email me@example.com >/dev/null
pc android login --server "$SERVER" --email me@example.com >/dev/null
for d in laptop android; do pc "$d" network --relay none --bind 127.0.0.1:0 >/dev/null; done
pc laptop register --name laptop --platform windows --quota 1GB >/dev/null
pc android register --name android --platform android --quota 2GB >/dev/null
# Started directly (not through `pc`) so that $! is the program itself.
for d in laptop android; do
  "$BIN/pocketcloud" --home "$CHECK/$d" serve >"$CHECK/$d.log" 2>&1 &
  PIDS+=($!)
done
"$BIN/pocketcloud" --home "$CHECK/laptop" web --listen 127.0.0.1:8801 >"$CHECK/web.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 50); do curl -sf http://127.0.0.1:8801/ >/dev/null && break; sleep 0.1; done
sleep 1.5 # first heartbeats

# A small, real PNG to upload and view.
python3 - "$CHECK/sunset.png" <<'PY'
import struct, sys, zlib
w, h = 800, 600
# A sunset: sky fading from orange to purple, a sun, dark sea below.
def pixel(x, y):
    if (x - 400) ** 2 + (y - 330) ** 2 < 70 ** 2 and y < 360:
        return (255, 214, 102)
    if y >= 360:
        return (20, 40 + y // 12, 90 + y // 10)
    t = y / 360
    return (int(255 - 90 * t), int(140 - 90 * t), int(60 + 90 * t))
rows = b"".join(b"\0" + b"".join(bytes(pixel(x, y)) for x in range(w)) for y in range(h))
chunk = lambda t, d: struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
open(sys.argv[1], "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
PY

# The check pairs a new device with the invitation the page shows.
pc tablet network --relay none --bind 127.0.0.1:0 >/dev/null
export PC_BIN="$BIN/pocketcloud"
NODE_PATH="$ROOT/scripts/web-check/node_modules${NODE_PATH:+:$NODE_PATH}" \
  node "$ROOT/scripts/web-check/check.js" http://127.0.0.1:8801 "$CHECK"
