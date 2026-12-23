#!/bin/bash
# Clicks on an X app's tray icon in a GNOME session: a headless gnome-shell (GNOME 49/50) with the window extension and
# a probe extension that moves a virtual mouse and counts the buttons the desktop sees; the bridge given as $1 with
# -showwindows on the engine given as $2 (xwayland by default); an X client that docks an XEmbed icon, and one with a
# plain window (tray_probe.py). GNOME shows such an icon through its AppIndicator extension, which not every image
# has: here tray_probe.py is the StatusNotifierWatcher and makes the calls that extension makes for a click in the
# top bar. For each of them (a double click, a middle click, the wheel, and the menu's Open, Menu and Middle click),
# with the desktop's pointer on the top bar, as it is then:
#   - the icon gets that button's press and release and no other;
#   - the window, which the pointer was in before, gets no event, and the desktop no button; its pointer stays;
# and after each, the pointer goes back onto the window: the window hears of it at the right place, and a click there
# is the window's. On -engine xwayland the pointer's input is Xwayland's own seat, which is off the X screen while the
# pointer is on the top bar: the tray borrows it for the click.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_tray.sh /xwlbridge [xwayland|xvnc|xvfb]
#
# OUT=dir keeps the logs there (an empty directory). Run it in a container or VM with gnome-shell, the engine, python3
# with dbus, gi and python-xlib, never inside your own desktop session (it refuses to run where a gnome-shell already
# owns org.gnome.Shell). Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_tray.sh /path/to/xwlbridge [xwayland|xvnc|xvfb]}; ENGINE=${2:-xwayland}
for t in gnome-shell python3 dbus-daemon gdbus; do
  command -v $t >/dev/null || { echo "run_tray.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus, gi' 2>/dev/null || { echo "run_tray.sh: python3 needs python-xlib, dbus and gi" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_tray.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_tray.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; sleep 0.3; rm -rf "${HOME:?}" "${XDG_RUNTIME_DIR:?}"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Clutter from 'gi://Clutter';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
// the desktop's pointer, its windows and how many buttons went down on it; the commands of ./cmd: "rel DX DY" (a
// mouse's motion), "btn N 0|1" (1 the left one)
export default class Probe extends Extension {
    enable() {
        const seat = Clutter.get_default_backend().get_default_seat();
        this._vp = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._presses = 0;
        this._filter = Clutter.event_add_filter(null, ev => {
            if (ev.type() === Clutter.EventType.BUTTON_PRESS)
                this._presses++;
            return Clutter.EVENT_PROPAGATE;
        });
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('trayprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const [pt] = global.backend.get_cursor_tracker().get_pointer();
        const st = {ptr: [Math.round(pt.x), Math.round(pt.y)], presses: this._presses, started: this._started,
            overview: Main.overview.visible,
            wins: global.get_window_actors().map(a => a.meta_window).map(w => {
                const r = w.get_frame_rect();
                return {title: w.get_title(), frame: [r.x, r.y, r.width, r.height]};
            })};
        GLib.file_set_contents('$OUT/state.json', JSON.stringify(st));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const now = GLib.get_monotonic_time();
        const [verb, a, b] = new TextDecoder().decode(c).trim().split(' ');
        if (verb === 'rel')
            this._vp.notify_relative_motion(now, +a, +b);
        if (verb === 'btn')
            this._vp.notify_button(now, +a, +b ? Clutter.ButtonState.PRESSED : Clutter.ButtonState.RELEASED);
    }
    disable() {
        GLib.source_remove(this._id);
        Clutter.event_remove_filter(this._filter);
        Main.layoutManager.disconnectObject(this);
        this._vp = null;
    }
}
J
# (done when the shell took it and the state it wrote next is there)
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; for _ in $(seq 200); do [ -e "$OUT/cmd" ] || break; sleep 0.02; done; sleep 0.06; }
st() { python3 -c "import json,sys; s=json.load(open('$OUT/state.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
# the mouse to desktop point $1,$2, by relative motions, as a mouse's
mouse() {
  local x y
  for _ in $(seq 20); do
    read -r x y < <(st "' '.join(map(str, s['ptr']))"); [ "$x $y" = "$1 $2" ] && return 0
    cmd rel $(($1 - x)) $(($2 - y))
  done
  echo "  (the mouse is at $x,$y and not at $1,$2)"; return 1
}
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for _ in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for _ in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
python3 "$HERE/tray_probe.py" watcher "$OUT/items" >"$OUT/watcher.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 100); do grep -q ready "$OUT/watcher.log" && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20; sleep 2
for _ in $(seq 100); do grep -q 'window sync on' "$OUT/bridge.log" && break; sleep 0.1; done
x() { env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/tray_probe.py" "$@"; }
x window "$OUT/window.log" 400 300 300 200 >"$OUT/window.out" 2>&1 & PIDS="$PIDS $!"
x icon "$OUT/icon.log" >"$OUT/icon.out" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 200); do [ -s "$OUT/items" ] && [ "$(st "any(w['title'] == 'tray-window' for w in s['wins'])")" = True ] && break; sleep 0.1; done
sleep 1
check "the icon is a status icon of the desktop's" "$(wc -l <"$OUT/items")" 1
check "the window is shown" "$(st "sum(w['title'] == 'tray-window' for w in s['wins'])")" 1
# the window's content on the desktop: the lower 200 pixels of its frame
read -r WX WY < <(st "next(' '.join(map(str, (w['frame'][0], w['frame'][1] + w['frame'][3] - 200))) for w in s['wins'] if w['title'] == 'tray-window')")
# the events that X client $1 (icon|window) logged since the last call, as KIND@X,Y or KINDBUTTON@X,Y
declare -A SEEN=([icon]=0 [window]=0)
events() {
  tail -n +$((SEEN[$1] + 1)) "$OUT/$1.log" | python3 -c "
import json, sys
print(*(f'{k}{d if k in (\"press\", \"release\") else \"\"}@{x},{y}' for k, d, x, y, *_ in map(json.loads, sys.stdin)))"
}
seen() { SEEN[$1]=$(wc -l <"$OUT/$1.log"); }
BAR="900 12"
round() { # NAME BUTTON CALL...
  local name=$1 b=$2 presses ptr back; shift 2
  mouse $((WX + 50)) $((WY + 60)); mouse $BAR; sleep 0.3
  seen window; seen icon; presses=$(st "s['presses']"); ptr=$(st "s['ptr']")
  python3 "$HERE/tray_probe.py" call "$OUT/items" "$@" || echo "  (the call failed)"
  sleep 0.7
  check "$name: the icon's click" "$(events icon | tr ' ' '\n' | grep -oE '^(press|release)[0-9]+' | tr '\n' ' ')" "press$b release$b "
  check "$name: nothing for the window" "$(events window)" ""
  check "$name: no button on the desktop, its pointer stays" "$(st "(s['presses'], s['ptr'])")" "($presses, $ptr)"
  mouse $((WX + 70)) $((WY + 80)); sleep 0.3
  back=$(events window); seen window
  check "$name: the pointer is back on the window, where it is" "${back%% *} ${back##* }" "enter@70,80 motion@70,80"
  cmd btn 1 1; cmd btn 1 0; sleep 0.3
  check "$name: and a click there is the window's" "$(events window)" "press1@70,80 release1@70,80"
}
round "a double click on the icon" 1 activate $BAR
round "a middle click on the icon" 2 secondary $BAR
round "the wheel over the icon" 4 scroll -1 vertical    # (as the extension has a notch up)
round "the menu's Open" 1 menu Open
round "the menu's Menu" 3 menu Menu
round "the menu's Middle click" 2 menu "Middle click"
round "a double click again" 1 activate $BAR
check "no protocol error or lost connection in the bridge's log" \
  "$(grep -c -i -E 'protocol error|Broken pipe|connection (lost|closed|reset)|wayland.*error|panicked' "$OUT/bridge.log")" 0
echo "run_tray.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
