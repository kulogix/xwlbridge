#!/bin/bash
# The pointers while the X screen gets smaller: a headless gnome-shell (GNOME 49/50) with two monitors, the window
# extension and a probe extension that moves a virtual pointer, and the bridge given as $1 on the engine given as $2
# (xvnc by default). An X server puts its pointers back on the screen itself when the screen or a monitor goes away
# under them. Nobody asked for that move:
#   - a VNC viewer (an XTest client here) leaves the X server's own pointer on the second monitor, the desktop's goes
#     elsewhere by its mouse, and that monitor is unplugged: the desktop's pointer stays where it is. The same at a
#     change of the desktop's scale from 1.25 to 1 (the X screen is 3072x1920, then 1920x1200);
#   - the desktop's pointer is on an X window over the whole screen that hides its cursor (a game), beyond the edge of
#     the smaller screen, as the scale changes: that is no warp of the game's, so the next motion moves the X pointer to
#     where the desktop's is, and the desktop's is not locked.
# With -showwindows, and then without it (the unplugged monitor alone: what a VNC viewer has).
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_screen_change.sh /xwlbridge [xvnc|xwayland]
#
# OUT=dir keeps the logs there (an empty directory). Run it in a container or VM with gnome-shell, the engine, pipewire
# (the desktop takes input from X through its remote-desktop session, which needs it), xdotool, python3 with dbus and
# python-xlib, never inside your own desktop session (it refuses to run where a gnome-shell already owns
# org.gnome.Shell). Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_screen_change.sh /path/to/xwlbridge [xvnc|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc|xwayland) ;; *) echo "run_screen_change.sh: the screen of $ENGINE keeps its size" >&2; exit 2 ;; esac
for t in gnome-shell pipewire wireplumber xdotool python3 dbus-daemon gdbus; do
  command -v $t >/dev/null || { echo "run_screen_change.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_screen_change.sh: python3 needs python-xlib and dbus" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_screen_change.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_screen_change.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; BPID=""; trap 'kill $BPID $PIDS 2>/dev/null; sleep 0.3; rm -rf "${HOME:?}" "${XDG_RUNTIME_DIR:?}"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Clutter from 'gi://Clutter';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
// the desktop's pointer, its monitors and the windows' titles; the command of ./cmd: "X Y", the pointer goes there
export default class Probe extends Extension {
    enable() {
        const seat = Clutter.get_default_backend().get_default_seat();
        this._vp = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('screenprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const [pt] = global.backend.get_cursor_tracker().get_pointer();
        const st = {ptr: [Math.round(pt.x), Math.round(pt.y)], started: this._started, overview: Main.overview.visible,
            monitors: global.display.get_n_monitors(), scale: global.display.get_monitor_scale(0),
            wins: global.get_window_actors().map(a => a.meta_window.get_title())};
        GLib.file_set_contents('$OUT/state.json', JSON.stringify(st));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [x, y] = new TextDecoder().decode(c).trim().split(' ');
        this._vp.notify_absolute_motion(GLib.get_monotonic_time(), +x, +y);
    }
    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
        this._vp = null;
    }
}
J
# the desktop's pointer by the mouse to $1,$2: one motion, and another only if that did not get it there (from the
# corner where it starts, the shell's hot corner holds it on one axis)
mouse() {
  for _ in 1 2 3; do
    echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"
    for _ in $(seq 200); do [ -e "$OUT/cmd" ] || break; sleep 0.02; done; sleep 0.3
    [ "$(ptr)" = "$*" ] && return
  done
}
st() { python3 -c "import json,sys; s=json.load(open('$OUT/state.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
ptr() { st "' '.join(map(str, s['ptr']))"; }
until_() { for _ in $(seq "$1"); do [ "$("${@:3}" 2>/dev/null)" = "$2" ] && return 0; sleep 0.1; done; return 1; } # TENTHS WANT COMMAND...
x() { env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 "$@"; }
screen() { x xdotool getdisplaygeometry; }
xptr() { x python3 "$HERE/xipointer.py" 'xwlbridge-reverse pointer'; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
gnome-shell --headless --wayland --virtual-monitor 1920x1200 --virtual-monitor 1280x1024 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for _ in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
until_ 300 True st "s['started'] and not s['overview']"
monitors() { python3 "$HERE/monitors.py" "$1" >>"$OUT/monitors.log" 2>&1; until_ 50 "$1" st "s['monitors']"; }
# the first monitor's scale, the only one that is on
set_scale() {
  python3 - "$1" <<'P'
import sys, dbus
o = dbus.SessionBus().get_object('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig')
serial, mons, _, _ = o.GetCurrentState(dbus_interface='org.gnome.Mutter.DisplayConfig')
mode = next(m for m in mons[0][1] if m[6].get('is-current'))
scale = min(mode[5], key=lambda s: abs(float(s) - float(sys.argv[1])))
o.ApplyMonitorsConfig(serial, dbus.UInt32(1), [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0), True,
                      [(mons[0][0][0], mode[0], dbus.Dictionary({}, signature='sv'))])],
                      dbus.Dictionary({}, signature='sv'), dbus_interface='org.gnome.Mutter.DisplayConfig')
P
}
bridge() { # ARGS...: the bridge on display :20, its log bridge$N.log
  N=$((${N:-0} + 1))
  "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome "$@" -nowrap >"$OUT/bridge$N.log" 2>&1 & BPID=$!
  bridge_up 20 "$OUT/bridge$N.log"; sleep 2
}
# a VNC viewer's pointer goes to $1,$2 on X (an XTest motion, as x11vnc's)
vnc() {
  x python3 -c "
import sys
from Xlib import X, display
from Xlib.ext import xtest
d = display.Display()
xtest.fake_input(d, X.MotionNotify, x=int(sys.argv[1]), y=int(sys.argv[2]))
d.sync()" "$1" "$2"
}
# the viewer goes to $1,$2 on X, and the desktop's pointer with it, to $3,$4; then the mouse takes the desktop's to $5,$6
viewer() {
  # (the desktop's remote session starts with a viewer's first input)
  vnc 200 100; until_ 200 "$((200 * $3 / $1)) $((100 * $4 / $2))" ptr
  vnc "$1" "$2"; until_ 100 "$3 $4" ptr
  check "$WHAT: a viewer's pointer moves the desktop's" "$(ptr)" "$3 $4"
  mouse "$5" "$6"
  check "$WHAT: the mouse moves it on" "$(ptr)" "$5 $6"
}
unplug() {
  monitors 2; until_ 300 "3200 1200" screen; sleep 2
  viewer 2700 500 2700 500 300 400
  monitors 1; until_ 300 "1920 1200" screen; sleep 1
  check "$WHAT: the X screen is the monitor that is left" "$(screen)" "1920 1200"
  check "$WHAT: the desktop's pointer stays where it is" "$(ptr)" "300 400"
  # (and the viewer's next motion counts)
  vnc 350 450; until_ 200 "350 450" ptr
  check "$WHAT: the viewer's next motion moves the desktop's" "$(ptr)" "350 450"
}
no_errors() {
  check "$1: no protocol error or lost connection in the bridge's log" \
    "$(grep -c -i -E 'protocol error|Broken pipe|connection (lost|closed|reset)|wayland.*error|panicked' "$OUT/bridge$N.log")" 0
}
# the game: over the whole X screen without a window manager, its cursor an empty one
cat >"$OUT/game.py" <<'GAME'
from Xlib import X, display
d = display.Display(); s = d.screen()
pix = s.root.create_pixmap(1, 1, 1); gc = pix.create_gc(foreground=0); pix.fill_rectangle(gc, 0, 0, 1, 1)
none = pix.create_cursor(pix, (0, 0, 0), (0, 0, 0), 0, 0)
w = s.root.create_window(0, 0, 3072, 1920, 0, s.root_depth, X.InputOutput, X.CopyFromParent, background_pixel=s.black_pixel,
                         cursor=none, event_mask=X.PointerMotionMask, override_redirect=True)
w.set_wm_name('game'); w.set_wm_class('game', 'Game')
w.map(); d.flush()
while True:
    d.next_event()
GAME
monitors 1
mouse 600 400
bridge -showwindows
until_ 100 1 grep -c 'window sync on' "$OUT/bridge1.log"
for v in no yes; do
  WHAT="the scale changed under a game (a viewer's pointer out there: $v)"
  set_scale 1.25; until_ 300 "3072 1920" screen; sleep 2
  # (not through x(): the process killed below is the game's own)
  env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$OUT/game.py" >"$OUT/game.log" 2>&1 & GAME=$!; PIDS="$PIDS $GAME"
  until_ 200 True st "'game' in s['wins']"; sleep 1
  [ $v = no ] || viewer 2950 1850 1475 925 700 500
  mouse 1250 800
  check "$WHAT: the X pointer is beyond the smaller screen" "$(xptr)" "2500 1600 game"
  set_scale 1; until_ 300 "1920 1200" screen; sleep 2
  check "$WHAT: the X screen is smaller" "$(screen)" "1920 1200"
  check "$WHAT: the desktop's pointer stays where it is" "$(ptr)" "1250 800"
  mouse 1260 810
  check "$WHAT: the next motion moves the X pointer" "$(xptr)" "1260 810 game"
  kill "$GAME"; until_ 200 False st "'game' in s['wins']"
done
check "the X server's own moves pass for no client's warp" \
  "$(grep -c -E 'moved the hidden pointer|warped the hidden pointer|pointer lock on' "$OUT/bridge1.log")" 0
WHAT="a monitor unplugged"; unplug
no_errors "with -showwindows"
kill "$BPID"; wait "$BPID" 2>/dev/null
for _ in $(seq 100); do x_up 20 || break; sleep 0.1; done
bridge
WHAT="a monitor unplugged, without -showwindows"; unplug
no_errors "without it"
echo "run_screen_change.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -n 20 "$OUT/bridge1.log"; }
[ $FAIL -eq 0 ]
