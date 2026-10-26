#!/bin/bash
# The X screen saver of a stock engine against GNOME's own Xwayland: a headless gnome-shell (GNOME 49/50), the
# bridge given as $1 with -engine $2 (xvfb, xvnc or xwayland), and no X input for $3 seconds (default 660: past
# the stock servers' 600 s timeout). GNOME's Xwayland (rootless) has the saver off (timeout 0, cycle 0, and those as
# the defaults) and no MIT-SCREEN-SAVER; the engine must show the same core settings and never turn its saver On by
# itself, while a client's own `xset s N` still works. Run it in a container or VM with gnome-shell, Xvfb/Xvnc/
# Xwayland, xset and python3-xlib, never inside your own desktop session (it refuses to run where a gnome-shell
# already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_xsaver.sh /xwlbridge xvfb 660
#
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_xsaver.sh /path/to/xwlbridge xvfb|xvnc|xwayland [IDLE_SECONDS]}
ENGINE=${2:?engine}; IDLE=${3:-660}
for t in gnome-shell xset python3; do
  command -v $t >/dev/null || { echo "run_xsaver.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_xsaver.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_xsaver.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${XSAVER_OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
# gnome-shell needs a system bus; an empty private one will do
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
P() { env -u WAYLAND_DISPLAY python3 "$HERE/xsaver_probe.py" "$@"; }
J() { python3 -c "import json,sys; d=json.loads(sys.stdin.read()); print(eval(sys.argv[1], {}, d))" "$1"; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }

# R: GNOME's own Xwayland (mutter starts it on the first X connection), with mutter's cookie
R=""
for i in $(seq 100); do
  for s in /tmp/.X11-unix/X*; do [ -S "$s" ] && R=:${s#/tmp/.X11-unix/X} && break; done
  [ -n "$R" ] && break; sleep 0.1
done
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [ -n "$R" ]; then
  RINFO=$(DISPLAY=$R XAUTHORITY=$RAUTH timeout 30 env -u WAYLAND_DISPLAY python3 "$HERE/xsaver_probe.py" info 2>&1)
  echo "R  $R (GNOME's Xwayland): $RINFO" | tee "$OUT/r_info.json"
  DISPLAY=$R XAUTHORITY=$RAUTH timeout 10 xset q 2>&1 | sed -n '/Screen Saver/,/^[A-Z]/p' | head -4 >"$OUT/r_xset_q.txt"
else
  RINFO=""; echo "R  no Xwayland display from gnome-shell: no native reference"
fi

"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -nowrap >"$OUT/bridge.log" 2>&1 & BR=$!; PIDS="$PIDS $BR"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
export DISPLAY=:20
XS=""; for p in $(pgrep -P $BR); do grep -qa -- -displayfd /proc/$p/cmdline 2>/dev/null && XS=$p; done
tr '\0' ' ' </proc/$XS/cmdline >"$OUT/engine_cmdline.txt"; echo "engine: $(cat "$OUT/engine_cmdline.txt")"
xset q | sed -n '/Screen Saver/,/^[A-Z]/p' | head -4 | tee "$OUT/b_xset_q.txt"
B0=$(P info); echo "B  :20 ($ENGINE) at start: $B0"

check "xset q: timeout 0, as GNOME's Xwayland" "$(J timeout <<<"$B0")" 0
check "xset q: cycle 0, as GNOME's Xwayland" "$(J interval <<<"$B0")" 0
RTI=none; [ "${RINFO:0:1}" = "{" ] && RTI=$(J '(timeout, interval)' <<<"$RINFO")
check "core saver settings equal GNOME's Xwayland" "$(J '(timeout, interval)' <<<"$B0")" "$RTI"
check "MIT-SCREEN-SAVER present on the engine (state readable)" "$(J extension <<<"$B0")" True
check "XScreenSaverQueryInfo: saver disabled" "$(J state <<<"$B0")" Disabled

echo "--- no X input for $IDLE s"
W=$(P watch "$IDLE"); echo "$W" >"$OUT/watch.json"; echo "B  watch: $W"
check "no X input for $IDLE s: the saver never turned On" "$(J "states.get('On', 0)" <<<"$W")" 0
check "no X input for $IDLE s: no ScreenSaverNotify" "$(J 'len(notify_events)' <<<"$W")" 0
check "no X input for $IDLE s: X idle grew (nobody reset it)" "$(J "max_idle_ms >= ($IDLE - 5) * 1000" <<<"$W")" True

echo "--- a client's own settings still work (from Off: xset s reset first)"
xset s reset; xset s 3 3; W2=$(P watch 6); echo "$W2" >"$OUT/watch_client.json"; echo "B  xset s 3 3, then 6 s: $W2"
check "xset s 3 3: the saver turns On by itself" "$(J "states.get('On', 0) > 0" <<<"$W2")" True
# the probe sees ScreenSaverNotify, so the "no ScreenSaverNotify" check above can fail
check "xset s 3 3: ScreenSaverNotify On arrives" "$(J "'On' in [e['state'] for e in notify_events]" <<<"$W2")" True
xset s reset; S2=$(P info)
check "xset s reset: Off again" "$(J state <<<"$S2")" Off
xset s default; S3=$(P info); echo "B  after xset s default: $S3"
check "xset s default: back to timeout 0, cycle 0" "$(J '(timeout, interval)' <<<"$S3")" "(0, 0)"
check "the engine is still running" "$(kill -0 $XS 2>/dev/null && echo yes)" yes

echo "run_xsaver.sh ($ENGINE, $IDLE s): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -20 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
