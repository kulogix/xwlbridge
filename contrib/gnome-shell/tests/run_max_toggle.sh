#!/bin/bash
# A size the desktop asks for right after another one, under -showwindows: a headless gnome-shell (GNOME 49/50) with
# xwlbridge-windows@xwlbridge and a probe extension (it reports the desktop's windows and resizes one on request),
# the bridge given as $1 running -showwindows on the engine given as $2 (xvnc by default), and a plain 400x300 X
# window (max_toggle.py), a new one for each case. For every GAP in GAPS (ms, default "0 1 2 3 5 10 20 50"), REPEAT
# times (2) each:
#   - max: the X client asks to be maximised (_NET_WM_STATE add MAXIMIZED_VERT and HORZ) and, GAP ms later, to be
#     restored (remove), as a pager or the app itself does (an SDL game leaving fullscreen during its start, an app
#     restoring its saved state at map, wmctrl or xdotool);
#   - bounce: the desktop resizes the window to a larger size and, GAP ms later, back to its size
#     (MetaWindow.move_resize_frame, as an interactive resize that comes back to where it began);
#   - maxfocus: the window is focused first; the desktop maximises it (MetaWindow.maximize) and, GAP ms later,
#     restores it and takes the focus off it in the same main-loop turn (unmaximize, then unset_input_focus). The
#     focus change makes mutter send a state-change configure right after the restore, in the same flush, and while
#     the restore is not acknowledged mutter copies its size (meta-window-wayland.c, surface_state_changed): a
#     restore together with a focus change (a newly mapped window that restores its state, a pager);
#   - bouncefocus: the same with the desktop's resize and back (move_resize_frame) instead of the maximise;
# and 2 s later the X window has its size from before (400x300), and the desktop's window is not maximised and has
# its size from before. With DRAW=alt (the default) every second run of a case has the X client repaint its window
# every 10 ms (as a game or a video does: the bridge then has a frame to commit in the turn that brings a configure),
# DRAW=1 every run, DRAW=0 none. The desktop's configure back to the first size comes while the bridge still shows that size
# and X is being resized to the other one: it is the desktop's request, not a repeat of the size it has, and the
# state-change configure after it asks for nothing new. No protocol error, and the window sync is on at the end.
# SCALE=2 runs the desktop at 2x (X = logical x 2, on a 2560x1440 monitor; MONITOR=WxH sets it); BRIDGE_ARGS are
# added to the bridge's arguments (for example -nodecorations); KINDS="max" runs one kind (default "max bounce
# maxfocus bouncefocus"). Run it in a container or VM with gnome-shell, the engine and python3
# with python-xlib and dbus, never inside your own desktop session (it refuses to run where a gnome-shell already
# owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_max_toggle.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_max_toggle.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_max_toggle.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_max_toggle.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_max_toggle.sh: python3 needs python-xlib and dbus" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_max_toggle.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_max_toggle.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
GAPS=${GAPS:-0 1 2 3 5 10 20 50}; REPEAT=${REPEAT:-2}; SCALE=${SCALE:-1}; KINDS=${KINDS:-max bounce maxfocus bouncefocus}
DRAW=${DRAW:-alt}
# (mutter offers 2x only where the logical monitor stays at least 800x480)
MONITOR=${MONITOR:-$([ "$SCALE" = 1 ] && echo 1280x720 || echo 2560x1440)}
BRIDGE_ARGS=${BRIDGE_ARGS:-}
PIDS=""; trap 'touch "$OUT"/go.mt-* "$OUT"/done.mt-* 2>/dev/null; sleep 0.3; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
// The desktop's windows (frame rectangle, maximised, focused) every 20 ms, and the commands "focus TITLE" (activate
// that window), "bounce TITLE GAP" (resize it to a larger size and, GAP ms later, back; at once for 0: two
// configures in one flush), "maxfocus TITLE GAP" (maximise it and, GAP ms later, restore it and take the focus off
// it in the same turn) and "bouncefocus TITLE GAP" (bounce, with the focus taken off it together with the way back).
export default class Probe extends Extension {
    enable() {
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('maxprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const wins = global.get_window_actors().map(a => a.meta_window);
        GLib.file_set_contents('$OUT/desk.json', JSON.stringify({started: this._started, overview: Main.overview.visible,
            scale: global.display.get_monitor_scale(0), wins: wins.map(w => {
                const r = w.get_frame_rect();
                return {title: w.get_title(), frame: [r.x, r.y, r.width, r.height], max: w.is_maximized(),
                    focus: w.has_focus()};
            })}));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [verb, title, gap] = new TextDecoder().decode(c).trim().split(' ');
        const w = wins.find(x => x.get_title() === title);
        if (verb === 'focus' && w)
            w.activate(global.get_current_time());
        // the way back and, with focus, the focus off the window in the same turn: mutter's state-change configure
        // for it goes out right after the configure of the way back, before the bridge can answer that one
        const unfocus = () => {
            if (verb.endsWith('focus'))
                global.display.unset_input_focus(global.get_current_time());
        };
        const later = back => {
            if (+gap > 0)
                GLib.timeout_add(GLib.PRIORITY_HIGH, +gap, () => { back(); return GLib.SOURCE_REMOVE; });
            else
                back();
        };
        if (verb === 'maxfocus' && w) {
            w.maximize();
            later(() => { w.unmaximize(); unfocus(); });
        }
        if ((verb === 'bounce' || verb === 'bouncefocus') && w) {
            const r = w.get_frame_rect();
            w.move_resize_frame(true, r.x, r.y, r.width + 240, r.height + 120);
            later(() => { w.move_resize_frame(true, r.x, r.y, r.width, r.height); unfocus(); });
        }
    }
    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
    }
}
J
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; }
st() { python3 -c "import json,sys; s=json.load(open('$OUT/desk.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
gnome-shell --headless --wayland --virtual-monitor "$MONITOR" >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
if [ "$SCALE" != 1 ]; then
  python3 - "$SCALE" <<'P'
import sys, dbus
want = float(sys.argv[1])
o = dbus.SessionBus().get_object('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig')
serial, mons, lms, props = o.GetCurrentState(dbus_interface='org.gnome.Mutter.DisplayConfig')
conn = mons[0][0][0]
mode = next(m for m in mons[0][1] if m[6].get('is-current'))
scale = min(mode[5], key=lambda s: abs(float(s) - want))
o.ApplyMonitorsConfig(serial, dbus.UInt32(1), [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0),
                      True, [(conn, mode[0], dbus.Dictionary({}, signature='sv'))])],
                      dbus.Dictionary({}, signature='sv'), dbus_interface='org.gnome.Mutter.DisplayConfig')
P
  sleep 3
fi
# shellcheck disable=SC2086 # BRIDGE_ARGS is a word list
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap $BRIDGE_ARGS >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
for i in $(seq 100); do grep -q 'window sync on' "$OUT/bridge.log" && break; sleep 0.1; done
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
check "the shell's startup is over (no cover pane, no overview)" "$(st "s['started'] and not s['overview']")" True
check "the desktop is at scale $SCALE" "$(st "float(s['scale'])")" "$(python3 -c "print(float($SCALE))")"
check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
# the desktop's window titled $1: "w h max" (logical frame size, maximised)
desk() { st "' '.join(str(v) for w in s['wins'] if w['title'] == '$1' for v in (w['frame'][2], w['frame'][3], w['max']))"; }
# one case: kind $1, gap $2 ms, repeat $3 (with DRAW=alt the even repeats draw)
case_() {
  local kind=$1 gap=$2 t=mt-$1-$2-$3 before now same=0 draw=idle n=$3
  { [ "$DRAW" = 1 ] || { [ "$DRAW" = alt ] && [ $(($3 % 2)) = 0 ]; }; } && { draw=draw; n="$3, drawing"; }
  local log=$OUT/$t.json
  rm -f "$log" "$OUT/go.$t" "$OUT/done.$t"
  env -u WAYLAND_DISPLAY DISPLAY=:20 python3 "$HERE/max_toggle.py" "$t" "$kind" "$gap" "$log" "$OUT/go.$t" "$OUT/done.$t" \
    "$draw" >"$OUT/$t.out" 2>&1 & local pid=$!
  # shown on the desktop, at a size that holds for 0.5 s
  for i in $(seq 100); do
    now=$(desk "$t")
    if [ -n "$now" ] && [ "$now" = "$before" ]; then same=$((same + 1)); [ $same -ge 25 ] && break; else same=0; fi
    before=$now; sleep 0.02
  done
  # the focus kinds start from a focused window (the focus change is what makes the state-change configure)
  if [ "$kind" = maxfocus ] || [ "$kind" = bouncefocus ]; then
    cmd focus "$t"
    for i in $(seq 50); do [ "$(st "[w['focus'] for w in s['wins'] if w['title'] == '$t']")" = "[True]" ] && break; sleep 0.02; done
    sleep 0.3; before=$(desk "$t")
    check "$kind, gap $gap ms ($n): the window has the focus before" "$(st "[w['focus'] for w in s['wins'] if w['title'] == '$t']")" "[True]"
  fi
  # (the X client records from here on; the desktop's resize comes within its next 20 ms tick)
  touch "$OUT/go.$t"
  [ "$kind" != max ] && { sleep 0.05; cmd "$kind" "$t" "$gap"; }
  for i in $(seq 100); do [ -e "$log" ] && break; sleep 0.05; done
  now=$(desk "$t")
  local final; final=$(python3 -c "import json,sys; print(*json.load(open(sys.argv[1]))['final'])" "$log" 2>/dev/null)
  local sizes; sizes=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['sizes'])" "$log" 2>/dev/null)
  echo "     $kind, gap $gap ms ($n): X sizes $sizes; desktop before [$before], after [$now]"
  check "$kind, gap $gap ms ($n): the X window has its size from before" "$final" "400 300"
  check "$kind, gap $gap ms ($n): the desktop's window is not maximised" "${now##* }" False
  check "$kind, gap $gap ms ($n): the desktop's window has its size from before" "${now% *}" "${before% *}"
  touch "$OUT/done.$t"; wait $pid 2>/dev/null
  # gone from the desktop
  for i in $(seq 50); do [ -z "$(desk "$t")" ] && break; sleep 0.05; done
}
for kind in $KINDS; do
  for gap in $GAPS; do
    for n in $(seq "$REPEAT"); do case_ "$kind" "$gap" "$n"; done
  done
done
check "no protocol error or lost connection in the bridge's log" \
  "$(grep -c -i -E 'protocol error|Broken pipe|connection (lost|closed|reset)|wayland.*error' "$OUT/bridge.log")" 0
check "the window sync is on at the end" "$(grep -o -E 'window sync (on|off)' "$OUT/bridge.log" | tail -1)" "window sync on"
echo "run_max_toggle.sh ($ENGINE, scale $SCALE${BRIDGE_ARGS:+, $BRIDGE_ARGS}): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
