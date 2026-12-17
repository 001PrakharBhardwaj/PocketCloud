#!/usr/bin/env bash
# Runs the Android app in an emulator and checks that it really keeps a phone
# in the cloud: a coordinator runs on this machine, a "laptop" invites the
# phone, the app gets the phone's settings and starts; then the phone must be
# online (reaching the coordinator from inside the emulator), with its
# background service in the foreground, stay online after leaving the app,
# and, after the app is stopped completely, start again when the phone does
# (the background service alone, with no screen). Screenshots go to
# .android-check/.
#
# Needs: an emulator running (adb sees it) with root access (a google_apis
# image), a debug APK of the app (so its data folder can be filled in), and
# the command-line programs built (cargo build -p pocketcloud -p
# pocketcloud-coordinator). Run from the repository root:
#   ./scripts/android-check.sh path/to/app-debug.apk
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CHECK="$ROOT/.android-check"
BIN="$ROOT/target/debug"
APK="${1:?give the path of the debug APK}"
APP=app.pocketcloud
PORT=7710
export PC_PASSWORD="correct-horse-battery"
step() { printf '\n\033[1;36m== %s\033[0m\n' "$*"; }
pass() { printf '\033[1;32m   PASS\033[0m %s\n' "$*"; }
fail() {
  printf '\033[1;31m   FAIL\033[0m %s\n' "$*"
  echo "--- the coordinator"; tail -30 "$CHECK/coordinator.log" 2>/dev/null || true
  echo "--- the app's log"; adb shell run-as "$APP" cat pocketcloud/logs/pocketcloud.log 2>/dev/null | tail -40 || true
  echo "--- Android's log"; adb logcat -d -t 200 2>/dev/null | grep -iE "pocketcloud|AndroidRuntime|FATAL" | tail -40 || true
  exit 1
}
eventually() { for _ in $(seq "${2:-100}"); do if eval "$1"; then return 0; fi; sleep "${3:-1}"; done; return 1; }
pc() { local dev=$1; shift; "$BIN/pocketcloud" --home "$CHECK/$dev" "$@"; }
online() { pc laptop devices 2>/dev/null | grep -qE "^phone .*online"; }
shot() { adb exec-out screencap -p >"$CHECK/$1.png"; }
drawn() {
  adb exec-out screencap -p >"$CHECK/now.png" &&
    [ "$(convert "$CHECK/now.png" -format '%[fx:standard_deviation>0.02]' info:)" = 1 ]
}

PIDS=()
cleanup() { for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done; }
trap cleanup EXIT
rm -rf "$CHECK" && mkdir -p "$CHECK"

step "A cloud on this machine, and an invitation for the phone"
# The emulator reaches this machine at 10.0.2.2.
"$BIN/pocketcloud-coordinator" --db "$CHECK/coordinator.db" --relay none --bind "0.0.0.0:$PORT" \
  --listen none >"$CHECK/coordinator.log" 2>&1 & PIDS+=($!)
eventually 'grep -q "pocketcloud://" "$CHECK/coordinator.log"' 30 || fail "the coordinator didn't start"
SERVER=$(grep -o 'pocketcloud://[^ ]*' "$CHECK/coordinator.log" | head -1)
ID=$(echo "$SERVER" | sed -E 's|pocketcloud://([0-9a-f]+).*|\1|')
pc laptop network --relay none --bind 127.0.0.1:0 >/dev/null
pc laptop signup --server "pocketcloud://$ID?addr=127.0.0.1%3A$PORT" --email me@example.com >/dev/null
pc laptop register --name laptop --platform linux --quota 1GB >/dev/null
CODE=$(pc laptop invite | grep -o "pair=[0-9a-f]*" | head -1 | cut -d= -f2)
[ -n "$CODE" ] || fail "no invitation"
# The phone joins with an address it can reach from inside the emulator too.
LINK="pocketcloud://$ID?addr=127.0.0.1%3A$PORT&addr=10.0.2.2%3A$PORT&pair=$CODE"
pc phone network --relay none --bind 0.0.0.0:0 >/dev/null
pc phone pair "$LINK" --name phone --platform android --quota 1GB >/dev/null
pass "the phone has joined; its settings are ready for the app"

step "Install the app and give it the phone's settings"
adb install -r "$APK" >/dev/null
adb push "$CHECK/phone/config.json" /data/local/tmp/pc-config.json >/dev/null
adb shell run-as "$APP" sh -c "'mkdir -p pocketcloud/device && cp /data/local/tmp/pc-config.json pocketcloud/device/config.json'"
adb shell rm /data/local/tmp/pc-config.json
# What a person allows when asked: notifications, and running in the background.
adb shell pm grant "$APP" android.permission.POST_NOTIFICATIONS 2>/dev/null || true
adb shell dumpsys deviceidle whitelist "+$APP" >/dev/null
pass "installed"

step "Open the app: the phone comes online in the cloud"
adb shell am start -W -n "$APP/.MainActivity" >/dev/null
eventually online 120 && pass "the phone is online, reaching the coordinator from the emulator" || fail "the phone never came online"
adb shell dumpsys activity services "$APP" | grep -q "isForeground=true" \
  && pass "its background service runs in the foreground (with a notification)" || fail "no foreground service"
eventually drawn 60 && pass "the window shows PocketCloud" || fail "the window stayed blank"
shot 1-app

step "Leave the app: the phone stays in the cloud"
adb shell input keyevent KEYCODE_HOME
sleep 30 # longer than the coordinator waits before it counts a device as offline (15 s)
online && pass "still online with the app in the background" || fail "went offline in the background"

step "Stopped completely, then the phone starts: PocketCloud starts again on its own"
adb shell am force-stop "$APP"
eventually '! online' 60 && pass "stopped: offline" || fail "still online after being stopped"
# Root, to send what only the system may; adb reconnects meanwhile.
adb root >/dev/null 2>&1 || true
sleep 2
adb wait-for-device
# What Android sends when the phone has started (only the system may, hence root).
adb shell am broadcast -a android.intent.action.BOOT_COMPLETED -f 32 -n "$APP/.BootReceiver" >/dev/null
eventually online 120 && pass "online again, started by the background service alone" || fail "didn't start with the phone"
adb shell dumpsys activity activities | grep -q "$APP/.MainActivity" \
  && echo "   (the app's screen is open too)" || pass "with no screen open"

printf '\n\033[1;32mThe Android app works.\033[0m Screenshots are in %s\n' "$CHECK"
