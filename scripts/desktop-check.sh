#!/usr/bin/env bash
# Runs the desktop app (the real program, in a virtual display) and goes
# through first use: set up a cloud on the setup page with the keyboard, check
# the cloud works, close the window (PocketCloud keeps running), start it a
# second time (no second copy runs), and start it again later (straight to the
# cloud, and Tailscale, here a stand-in, is told to share it again).
# Screenshots go to .desktop-check/.
#
# Needs: xvfb openbox xdotool wmctrl imagemagick, and the libraries Tauri
# builds against (libwebkit2gtk-4.1-dev libayatana-appindicator3-dev
# librsvg2-dev libxdo-dev). Run from the repository root.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHECK="$ROOT/.desktop-check"
BIN="$ROOT/target/debug"
step() { printf '\n\033[1;36m== %s\033[0m\n' "$*"; }
pass() { printf '\033[1;32m   PASS\033[0m %s\n' "$*"; }
fail() {
  printf '\033[1;31m   FAIL\033[0m %s\n' "$*"
  # What the app said, to see why.
  echo "--- the app's output"; tail -40 "$CHECK/app.log" 2>/dev/null || true
  echo "--- its log"; tail -40 "${DATA:-/nonexistent}/logs/pocketcloud.log" 2>/dev/null || true
  echo "--- its files"; find "$CHECK" -maxdepth 4 -not -path '*/WebKit*' 2>/dev/null | head -60 || true
  exit 1
}
eventually() { for _ in $(seq "${2:-100}"); do if eval "$1"; then return 0; fi; sleep 0.2; done; return 1; }

PIDS=()
cleanup() { for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done; pkill -f "$BIN/pocketcloud-app" 2>/dev/null || true; }
trap cleanup EXIT

(cd "$ROOT" && cargo build --quiet -p pocketcloud-tauri -p pocketcloud -p pocketcloud-tests --bins)
rm -rf "$CHECK" && mkdir -p "$CHECK/home"
export HOME="$CHECK/home" XDG_DATA_HOME="$CHECK/home/.local/share" XDG_CONFIG_HOME="$CHECK/home/.config"
export POCKETCLOUD_DATA="$CHECK/data"
DATA="$POCKETCLOUD_DATA"
# Everything stays on this machine: no relays; any free ports.
mkdir -p "$DATA"
cat >"$DATA/app.json" <<'JSON'
{ "coordinator_relay": "none", "coordinator_bind": "127.0.0.1:0", "web_port": 8803 }
JSON

export DISPLAY=:97
# A virtual display has no GPU: WebKitGTK draws without DMA-BUF there.
export WEBKIT_DISABLE_DMABUF_RENDERER=1
Xvfb "$DISPLAY" -screen 0 1280x900x24 >/dev/null 2>&1 & PIDS+=($!)
sleep 1
openbox >/dev/null 2>&1 & PIDS+=($!)
# Windows are focused and closed through the window manager: wait until it answers.
eventually 'wmctrl -m >/dev/null 2>&1' || fail "the window manager didn't start"
app() { "$BIN/pocketcloud-app" >>"$CHECK/app.log" 2>&1 & PIDS+=($!); }
window() { xdotool search --onlyvisible --name '^PocketCloud$' 2>/dev/null | head -1; }
shot() { import -window root "$CHECK/$1.png"; }
# How much the window's inside varies (0 for a blank one): a drawn page has
# text and boxes. Only the inside: the window manager's title bar alone varies.
drawn() {
  local id; id=$(window); [ -n "$id" ] || return 1
  import -window "$id" "$CHECK/now.png" 2>/dev/null \
    && [ "$(convert "$CHECK/now.png" -format '%[fx:standard_deviation>0.02]' info:)" = 1 ]
}
running() { pgrep -fc "^$BIN/pocketcloud-app" || true; }

step "First start: the setup page"
app
eventually '[ -n "$(window)" ]' 300 || fail "no window"
eventually drawn 150 || fail "the window stayed blank (variation: $(convert "$CHECK/now.png" -format '%[fx:standard_deviation]' info:))"
sleep 1
shot 1-setup
pass "the setup page is shown"

step "Start a cloud on this computer, with the keyboard"
xdotool windowactivate --sync "$(window)"
xdotool windowfocus --sync "$(window)"
sleep 0.5
# The email field has the focus (autofocus); empty it in case it held anything.
xdotool key ctrl+a; xdotool type --delay 15 "me@example.com"
xdotool key Tab; xdotool type --delay 15 "correct-horse-battery"
xdotool key Tab; xdotool type --delay 15 "correct-horse-battery"
xdotool key Tab; xdotool key ctrl+a; xdotool type --delay 15 "laptop"
xdotool key Tab; xdotool key ctrl+a; xdotool type --delay 15 "2GB"
xdotool key Tab Return
eventually 'curl -sf http://127.0.0.1:8803/ >/dev/null' 150 && pass "the web interface runs" || fail "no web interface"
LOG="$DATA/logs/pocketcloud.log"
eventually 'grep -q "connected to coordinator" "$LOG"' && pass "this computer's storage node reached its coordinator" || fail "node not connected"
sleep 2
shot 2-signed-out-web-interface
DEVICE="$DATA/device"
out=$("$BIN/pocketcloud" --home "$DEVICE" devices)
echo "$out" | sed 's/^/   /'
echo "$out" | grep -q "laptop.*online" && pass "'laptop' is in the cloud, online, lending 2 GB" || fail "device list"

step "Closing the window keeps PocketCloud running"
wmctrl -c PocketCloud
eventually '[ -z "$(window)" ]' && pass "the window closed" || fail "the window stayed"
sleep 1
curl -sf http://127.0.0.1:8803/ >/dev/null && pass "still running in the background" || fail "stopped"

step "Starting it again shows the one that runs"
before=$(running)
nodes=$(grep -c "storing files in" "$CHECK/app.log" || true)
app
# The second copy needs a moment to start (slow on CI) before it finds the first and leaves.
sleep 2
eventually '[ "$(running)" = "$before" ]' 300 && pass "the second copy left" || fail "a second copy is still running"
[ "$(grep -c "storing files in" "$CHECK/app.log" || true)" = "$nodes" ] \
  && pass "it started nothing: one storage node runs" || fail "a second storage node started"

step "Stopped (as when the computer shuts down), then started again: straight to the cloud"
pkill -f "^$BIN/pocketcloud-app"
eventually '[ "$(running)" = 0 ]' || fail "didn't stop"
# "Open from anywhere with Tailscale" was on: a stand-in Tailscale (the tray
# menu itself isn't driven here) answers as a signed-in one would.
grep -q '"tailscale": false' "$DATA/app.json" || fail "app.json has no Tailscale setting"
sed -i.bak 's/"tailscale": false/"tailscale": true/' "$DATA/app.json"
mkdir -p "$CHECK/tailscale"
export POCKETCLOUD_TAILSCALE="$BIN/fake-tailscale" FAKE_TAILSCALE_DIR="$CHECK/tailscale"
app
eventually 'curl -sf http://127.0.0.1:8803/ >/dev/null' 150 && pass "running again, no setup" || fail "not running again"
eventually '[ -n "$(window)" ]' && sleep 2 && shot 3-started-again
"$BIN/pocketcloud" --home "$DEVICE" devices | grep -q "laptop.*online" && pass "back online" || fail "not back online"
eventually 'grep -qx "serve --bg http://127.0.0.1:8803" "$CHECK/tailscale/calls" 2>/dev/null' 150 \
  && pass "Tailscale was asked to share it at https://laptop.tail1234.ts.net/" || fail "Tailscale wasn't asked"
grep -q reset "$CHECK/tailscale/calls" && fail "Tailscale was told to reset" || true

printf '\n\033[1;32mThe desktop app works.\033[0m Screenshots are in %s\n' "$CHECK"
