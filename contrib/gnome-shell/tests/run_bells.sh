#!/bin/bash
# X bells under -showwindows, end to end: a headless gnome-shell (GNOME 49/50) with WAYLAND_DEBUG=server, so every
# xdg_system_bell_v1.ring the compositor receives is in its log, the bridge given as $1 with -showwindows on the
# engine given as $2 (xvnc by default), and X clients that ring (bell_probe.py, xkbbell). Each case rings 3 bells
# 300 ms apart and wants exactly 3 rings: GNOME's own Xwayland rings every bell, the ones of clients with a window
# (which the bridge adopts onto its reverse master, so they ring on that master's keyboard) and of clients without
# one (on the virtual core keyboard), event-only bells (XkbBellEvent) included. A burst closer than 100 ms rings
# once, as mutter's. Run it in a container or VM with gnome-shell, the engine, xkbbell and python3-xlib, never
# inside your own desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_bells.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_bells.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_bells.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN xkbbell python3; do
  command -v $t >/dev/null || { echo "run_bells.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_bells.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_bells.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
export default class Probe extends Extension {
    enable() {
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            GLib.file_set_contents('$OUT/desk.jsonl', global.get_window_actors().map(a => a.meta_window)
                .map(w => JSON.stringify({title: w.get_title()})).join('\n') + '\n');
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() { GLib.source_remove(this._id); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.desktop.wm.preferences audible-bell true
# the compositor's side of the wire: each ring request it receives is one line
WAYLAND_DEBUG=server gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
export DISPLAY=:20
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
rings() { grep -v -- '-> ' "$OUT/shell.log" | grep -c 'xdg_system_bell_v1#[0-9]*\.ring('; }
shown() { grep -c '"title":"bellprobe"' "$OUT/desk.jsonl" 2>/dev/null; }
probe() { env -u WAYLAND_DISPLAY python3 "$HERE/bell_probe.py" "$@"; }
# $1 name, $2 rings wanted, the rest: the command that rings
case_() {
  local name=$1 want=$2; shift 2
  local n0; n0=$(rings); "$@"; sleep 0.6
  check "$name" "$(( $(rings) - n0 ))" "$want"
}
# a client with a shown window: maps it, is adopted, rings once the desktop shows it ($1 kind, $2 count, $3 ms)
shown_case() {
  local name=$1 want=$2 kind=$3 count=$4 ms=$5 go=$OUT/go.$RANDOM
  for i in $(seq 50); do [ "$(shown)" = 0 ] && break; sleep 0.1; done
  probe window "$kind" "$count" "$ms" "$go" >"$OUT/probe.out" 2>&1 & local p=$!
  for i in $(seq 100); do [ "$(shown)" = 1 ] && break; sleep 0.1; done
  check "$name: the window is shown on the desktop" "$(shown)" 1
  check "$name: its client rings on the reverse master's keyboard" \
    "$(grep -c '^keyboard [0-9]* xwlbridge-reverse keyboard$' "$OUT/probe.out")" 1
  local n0; n0=$(rings); touch "$go"; wait $p; sleep 0.6
  check "$name" "$(( $(rings) - n0 ))" "$want"
}
xkbbells() { for i in 1 2 3; do env -u WAYLAND_DISPLAY xkbbell "$@"; sleep 0.3; done; }
check "no ring before the first bell" "$(rings)" 0
case_ "no window: core Bell (XBell) rings 3/3" 3 probe none core 3 300
check "the bridge bound the compositor's system bell" \
  "$(grep -c "bell: X bells ring the compositor's system bell" "$OUT/bridge.log")" 1
case_ "no window: XkbBell (xkbbell) rings 3/3" 3 xkbbells
case_ "no window: event-only XkbBell (xkbbell -nobeep) rings 3/3, as on mutter" 3 xkbbells -nobeep
shown_case "shown window: core Bell (XBell) rings 3/3" 3 core 3 300
shown_case "shown window: XkbBell (xterm's, GTK's) rings 3/3" 3 xkb 3 300
shown_case "shown window: event-only XkbBell rings 3/3, as on mutter" 3 xkb-eventonly 3 300
shown_case "shown window: 5 bells 20 ms apart ring once (mutter: 100 ms)" 1 core 5 20
case_ "no window again: still rings 3/3" 3 probe none core 3 300
echo "rings in total: $(rings); bridge: $(grep -c "bell: rang the compositor's system bell" "$OUT/bridge.log") rang"
echo "run_bells.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (bell lines)"; grep -i 'bell' "$OUT/bridge.log" | tail -40; }
[ $FAIL -eq 0 ]
