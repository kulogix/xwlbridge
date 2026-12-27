#!/bin/bash
# How many capture sessions X apps that just start cost the desktop. A headless gnome-shell
# (GNOME 49/50) with the window extension, the bridge given as $1 under -showwindows on the engine given as $2 (xvnc by
# default), and one D-Bus monitor on every session's own bus (the sender counts org.gnome.Mutter.ScreenCast.CreateSession
# on the session bus, org.gnome.Mutter.RemoteDesktop.CreateSession on the system bus) from before the bridge starts.
# Then APPS times (default 10): an X app starts (`APP`, xclock, with `APP_FLAG`, -title; apps that map a window), runs
# HOLD seconds and stops; all of them together must cost no session (phase cold). Then a viewer connects for VIEWER_S
# seconds (phase viewer): on Xvnc a VNC viewer on its private socket (coldconnect.py viewer; the other engines have no
# VNC server, which is said), and on every engine a root GetImage every 50 ms (coldconnect.py viewer-x11) as a screen
# reader on the engine display does. Each must get a picture that is not black; how long that took is printed.
# SKIP_VIEWER=1 leaves both out.
# Then the bridge runs twice more, with -showwindows (where a connection starts nothing) and without (where it starts the
# session), and a program that only connects does so every second (coldconnect.py loop): after one key press the session
# must end all the same, and a monitor that GNOME has turned off must stay off. SKIP_LOOP=1 leaves this out.
# OUT=dir keeps the logs and the result (result.json: sessions by sender and phase, the viewer's and the reader's
# numbers; loop-*.txt). Exit status: 0 when the cold phase started no session, the viewer and the reader each got their
# picture, and nothing of the loops failed.
# KEEP_APPS=1 keeps what each X app printed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# no __pycache__: a harness directory may be read-only, and a stale module from an older run would be imported
export PYTHONDONTWRITEBYTECODE=1
BRIDGE=${1:?usage: run_coldconnect.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [bridge flags...]}
ENGINE=${2:-xvnc}; shift 2 2>/dev/null || shift 1
EXTRA=("$@")
APPS=${APPS:-10}; APP=${APP:-xclock} APP_FLAG=${APP_FLAG:--title}; HOLD=${HOLD:-1.5}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_coldconnect.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN pipewire wireplumber python3 gdbus dbus-monitor $APP; do
  command -v $t >/dev/null || { echo "run_coldconnect.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import gi, Xlib' 2>/dev/null || { echo "run_coldconnect.sh: needs python3-gi and python3-xlib" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_coldconnect.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_coldconnect.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS="" GS=""
trap 'kill $PIDS 2>/dev/null; kill $GS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
cat >"$XDG_RUNTIME_DIR/sysbus.conf" <<EOC
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <listen>unix:path=$XDG_RUNTIME_DIR/sysbus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default"><allow user="*"/><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy>
</busconfig>
EOC
SYSBUS=$(dbus-daemon --config-file="$XDG_RUNTIME_DIR/sysbus.conf" --fork --nopidfile --print-pid) || { echo "run_coldconnect.sh: cannot start a private system bus" >&2; exit 2; }
PIDS="$PIDS $SYSBUS"
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/sysbus
dbus-update-activation-environment HOME XDG_RUNTIME_DIR DBUS_SYSTEM_BUS_ADDRESS 2>/dev/null
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999' 2>/dev/null
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
gsettings set org.gnome.shell disable-user-extensions false 2>/dev/null
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']" 2>/dev/null
gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 &
GS=$!
for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
owner() { gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus -m org.freedesktop.DBus.GetNameOwner \
  org.xwlbridge.Windows >/dev/null 2>&1; }
for _ in $(seq 300); do owner && break; sleep 0.1; done
owner || { echo "run_coldconnect.sh: the window extension did not come up"; tail -20 "$OUT/shell.log"; exit 1; }
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland 

# the session counter: follows the bus's NameOwnerChanged for the mutter session services and every message they send
dbus-monitor --session "interface='org.freedesktop.DBus',member='NameOwnerChanged'" \
  "type='method_call',interface='org.gnome.Mutter.ScreenCast',member='CreateSession'" \
  >"$OUT/session-bus.mon" 2>&1 & PIDS="$PIDS $!"
dbus-monitor --address "$DBUS_SYSTEM_BUS_ADDRESS" "interface='org.freedesktop.DBus',member='NameOwnerChanged'" \
  "type='method_call',interface='org.gnome.Mutter.RemoteDesktop',member='CreateSession'" \
  >"$OUT/system-bus.mon" 2>&1 & PIDS="$PIDS $!"
sleep 0.5
date +%s.%N >"$OUT/bridge.mark"

D=${D:-20}
for _ in $(seq 100); do [ -e "/tmp/.X11-unix/X$D" ] || break; D=$((D + 1)); done
BLOG="$OUT/bridge.log"
"$BRIDGE" -verbose -engine "$ENGINE" -display "$D" -backend gnome -showwindows -nowrap "${EXTRA[@]}" >"$BLOG" 2>&1 &
P=$!; PIDS="$PIDS $P"
for _ in $(seq 600); do grep -q -- "-showwindows: window sync on" "$BLOG" && break; kill -0 $P 2>/dev/null || break; sleep 0.1; done
grep -q -- "-showwindows: window sync on" "$BLOG" || { echo "run_coldconnect.sh: the bridge did not come up"; tail -30 "$BLOG"; exit 1; }
export DISPLAY=:$D
for _ in $(seq 100); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.1; done
sleep 2
date +%s.%N >"$OUT/cold.mark"

for i in $(seq "$APPS"); do
  echo "app $i start $(date +%s.%N)" >>"$OUT/apps.log"
  # keep its log only while it runs (ten logs a ten-app run would not matter, but a hundred would)
  $APP $APP_FLAG "cold$i" >"$BLOG.app" 2>&1 & A=$!
  sleep "$HOLD"
  kill $A 2>/dev/null; wait $A 2>/dev/null
  [ "${KEEP_APPS:-0}" = 1 ] && cp "$BLOG.app" "$OUT/app$i.log"
  echo "app $i stop $(date +%s.%N)" >>"$OUT/apps.log"
  sleep 0.3
done
sleep 1
date +%s.%N >"$OUT/viewer.mark"

# a viewer that connects now (through the engine's own RFB listener for xvnc) and a screen reader
VIEWER='skipped (SKIP_VIEWER=1)' READER=$VIEWER
if [ "${SKIP_VIEWER:-0}" != 1 ]; then
  echo "viewer start $(date +%s.%N)" >>"$OUT/apps.log"
  # both at once, as a VNC server and a screen reader would be: they connect within the same 50 ms
  if [ "$ENGINE" = xvnc ]; then
    python3 "$HERE/coldconnect.py" viewer --seconds "${VIEWER_S:-6}" >"$OUT/viewer.json" 2>"$OUT/viewer.err" & V=$!
  fi
  python3 "$HERE/coldconnect.py" viewer-x11 --display ":$D" --seconds "${VIEWER_S:-6}" >"$OUT/reader.json" 2>"$OUT/reader.err"
  if [ "$ENGINE" = xvnc ]; then wait $V; VIEWER=$(cat "$OUT/viewer.json"); else VIEWER="skipped ($ENGBIN has no VNC server)"; fi
  READER=$(cat "$OUT/reader.json")
  echo "viewer end $(date +%s.%N)" >>"$OUT/apps.log"
fi
stop() { kill -TERM $P 2>/dev/null; for _ in $(seq 100); do kill -0 $P 2>/dev/null || break; sleep 0.1; done; kill -KILL $P 2>/dev/null; sleep 1; }
stop

python3 "$HERE/coldconnect.py" count --out="$OUT" --apps "$APPS" --viewer "$VIEWER" --reader "$READER" | tee "$OUT/summary.txt"
rc=${PIPESTATUS[0]}
if [ "${SKIP_LOOP:-0}" != 1 ]; then
  for mode in windows plain; do
    BLOG="$OUT/bridge-loop-$mode.log"; W=(); [ $mode = windows ] && W=(-showwindows)
    "$BRIDGE" -verbose -engine "$ENGINE" -display "$D" -backend gnome "${W[@]}" -nowrap -warm 2 -linger 2 "${EXTRA[@]}" >"$BLOG" 2>&1 &
    P=$!; PIDS="$PIDS $P"
    for _ in $(seq 600); do timeout 5 xdpyinfo >/dev/null 2>&1 && break; kill -0 $P 2>/dev/null || break; sleep 0.1; done
    sleep 3
    python3 "$HERE/coldconnect.py" loop --display ":$D" --mode $mode 2>"$OUT/loop-$mode.err" | tee "$OUT/loop-$mode.txt"
    [ "${PIPESTATUS[0]}" = 0 ] || { rc=1; tail -n 3 "$OUT/loop-$mode.err"; }
    stop
  done
fi
echo "run_coldconnect.sh: logs in $OUT"
exit $rc
