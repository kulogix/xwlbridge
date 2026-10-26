#!/bin/bash
# Shown windows that go away, end to end: a headless gnome-shell (GNOME 49/50) with the window extension, the bridge
# given as $1 with -verbose on the engine given as $2 (xvfb by default) in mode $3 (windows: -showwindows, the
# default; screen: -showwindows -showscreen), and CYCLES (default 20) cycles of each way a window goes away:
#   1. its client exits (xeyes, killed);
#   2. its client destroys it and stays connected (close_probe.py: DestroyWindow, as an app closing a window);
#   3. it is unmapped and mapped again while it lives (xdotool windowunmap/windowmap on one xlogo);
#   4. as 2, while the client draws into it without pause (a DamageNotify still on its way at the destroy).
# The X server frees a destroyed window's Damage objects with it, before the bridge hears of the unmap, so the
# bridge's own DamageDestroy (and a DamageSubtract for a notification already sent) for that window is expected to
# fail; the pass condition is that this never shows up as an X error in the log (no line matching
# "X error.*Damage"), that every window is shown (its first frame is on the desktop) and goes away, and (windows
# mode) that a window mapped again is drawn again: every "went away after N frame(s)" of the xlogo has N > 0.
# Run it in a container or VM with gnome-shell, the engine, xeyes, xlogo, xdotool, xwininfo and python3-xlib, never
# inside your own desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_close_cycles.sh /xwlbridge xvfb windows
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_close_cycles.sh /path/to/xwlbridge [xvfb|xvnc|xwayland] [windows|screen]}
ENGINE=${2:-xvfb}; MODE=${3:-windows}; N=${CYCLES:-20}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_close_cycles.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
case $MODE in windows) FLAG=-showwindows ;; screen) FLAG="-showwindows -showscreen" ;; *) echo "run_close_cycles.sh: unknown mode $MODE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN xeyes xlogo xdotool xwininfo python3; do
  command -v $t >/dev/null || { echo "run_close_cycles.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_close_cycles.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_close_cycles.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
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
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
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
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome $FLAG -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!
PIDS="$PIDS $BPID"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
# the X clients below are X-only; unset so that $! is the client itself, for kill
export DISPLAY=:20; unset WAYLAND_DISPLAY
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
went() { grep -c 'went away after' "$OUT/bridge.log"; }
drawn() { grep -c 'first frame of 0x[0-9a-f]* on the desktop' "$OUT/bridge.log"; }
shown() { grep -c "\"title\":\"$1\"" "$OUT/desk.jsonl" 2>/dev/null; }
viewable() { xwininfo -name "$1" 2>/dev/null | grep -c 'IsViewable'; }
# waits up to 5 s for "$@" to print $1
until_() { local want=$1; shift; for i in $(seq 100); do [ "$("$@")" = "$want" ] && return 0; sleep 0.05; done; return 1; }
more() { [ "$($1)" -gt "$2" ] && echo 1 || echo 0; }
# the window titled $1 is shown: windows: its first frame is on the desktop (the bridge drew once more than the
# count $2 taken before it was mapped) and the desktop has it; screen: a member of the shown X screen once viewable
appear() { if [ $MODE = windows ]; then until_ 1 more drawn "$2" && until_ 1 shown "$1"; else until_ 1 viewable "$1" && sleep 0.3; fi; }
# it went away: windows: the bridge said so (once more than the count $2) and the desktop dropped it
gone() { if [ $MODE = windows ]; then until_ 1 more went "$2" && until_ 0 shown "$1"; else until_ 0 viewable "$1" && sleep 0.3; fi; }
# 1. the client exits
ok=0
for c in $(seq "$N"); do
  d0=$(drawn); xeyes -geometry 120x80+40+40 & p=$!
  if appear xeyes "$d0"; then n0=$(went); kill $p; wait $p 2>/dev/null; gone xeyes "$n0" && ok=$((ok+1)); else kill $p; wait $p 2>/dev/null; fi
done
check "client exit (xeyes killed): shown and went away" "$ok" "$N"
# 2. the client destroys the window and stays connected; 4. the same while it draws without pause, so that a
# DamageNotify is still on its way to the bridge when the window (and its Damage) goes
probe_cycles() {
  local name=$1 kind=$2 ok=0 c go p d0 n0
  : >"$OUT/probe.$kind.out"
  for c in $(seq "$N"); do
    go=$OUT/go.$kind.$c; d0=$(drawn)
    python3 "$HERE/close_probe.py" closeprobe "$go" $kind >>"$OUT/probe.$kind.out" 2>&1 & p=$!
    if appear closeprobe "$d0"; then n0=$(went); touch "$go"; gone closeprobe "$n0" && ok=$((ok+1)); else touch "$go"; fi
    wait $p 2>/dev/null; rm -f "$go"
  done
  check "$name: shown and went away" "$ok" "$N"
  check "$name: every probe destroyed its window" "$(grep -c '^destroyed 0x' "$OUT/probe.$kind.out")" "$N"
}
probe_cycles "DestroyWindow (close_probe.py)" still
# 3. unmapped and mapped again while alive, then its client exits
ok=0; start=$(($(wc -l <"$OUT/bridge.log") + 1))
d0=$(drawn); xlogo -geometry 120x120+80+80 & p=$!
if appear xlogo "$d0"; then
  wid=$(xdotool search --name '^xlogo$' | head -1)
  for c in $(seq "$N"); do
    n0=$(went); xdotool windowunmap "$wid"
    gone xlogo "$n0" || continue
    d0=$(drawn); xdotool windowmap "$wid"
    appear xlogo "$d0" && ok=$((ok+1))
  done
fi
n0=$(went); kill $p; wait $p 2>/dev/null; gone xlogo "$n0"
check "unmap + map (xdotool, xlogo alive): went away and drawn again" "$ok" "$N"
if [ $MODE = windows ]; then
  lines=$(tail -n +"$start" "$OUT/bridge.log" | grep 'went away after')
  check "xlogo: one 'went away' per unmap, and its exit" "$(printf '%s\n' "$lines" | grep -c .)" $((N + 1))
  check "xlogo: drawn again after each map (no 'went away after 0 frame(s)')" \
    "$(printf '%s\n' "$lines" | grep -c 'after 0 frame')" 0
fi
probe_cycles "DestroyWindow while drawing (close_probe.py draw)" draw
sleep 0.5
check "no Damage X error in the bridge log" "$(grep -c 'X error.*Damage' "$OUT/bridge.log")" 0
check "the bridge is still running" "$(kill -0 $BPID 2>/dev/null && echo yes)" yes
echo "went away: $(went); X errors in total: $(grep -c 'X error' "$OUT/bridge.log")"
grep 'X error' "$OUT/bridge.log" | sed -E 's/.*error_kind: ([A-Za-z0-9]+).*request_name: ([^ ,}]+).*/\1 \2/' | sort | uniq -c
echo "run_close_cycles.sh ($ENGINE, $MODE, $N cycles each): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
