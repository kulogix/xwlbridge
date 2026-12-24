#!/bin/bash
# Remote-control programs on the list of desktop drivers (-xtestdrivers), under -showwindows: a headless gnome-shell
# (GNOME 49/50) with the window extension, the bridge given as $1 on the engine given as $2 (xvnc by default), a native
# GTK 4 window with a text entry, the same as an X app, and an X terminal. Each program clicks and types into all of them,
# and drags, turns the wheel and presses Ctrl+A in the first two: at once, 15 s later and once more after it came back;
# and while it is there the desktop's own pointer and keyboard work in them too. In turn (CASE... picks some):
#   x11vnc       a viewer of x11vnc, which makes a hidden clipboard window some 10 s after it started
#   x0vncserver  a viewer of TigerVNC's x0vncserver (X0tigervnc on Debian), which makes one as it starts
#   x2x          a person at another X display (Xvfb :30, xdotool) through x2x, which makes one as it starts
#   named        a program with a hidden window that only the bridge's command line names (-xtestdrivers)
#   forked       the same one gone to the background before it makes its window: its parent, which connected, has ended
#   fast         the same one types capitals and drags without pauses (0.1 to 1 ms from event to event, drags to 5 ms)
#   dialog       the same one with a window that it shows: that gets its click and key too
# A program that is not installed, or no xterm, is said and left out.
#
#   docker run --rm --network none --tmpfs /tmp:exec -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro \
#     IMAGE dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_desktop_drivers.sh /xwlbridge [xvnc|xvfb|xwayland] [CASE...]
#
# OUT=dir keeps the logs there. Run it in a container or VM, never inside your own desktop session (it refuses to run
# where a gnome-shell already owns org.gnome.Shell). Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
export PYTHONDONTWRITEBYTECODE=1
BRIDGE=${1:?usage: run_desktop_drivers.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [CASE...]}; ENGINE=${2:-xvnc}; shift; shift
for t in gnome-shell pipewire wireplumber python3 gdbus dbus-daemon xwininfo; do
  command -v $t >/dev/null || { echo "run_desktop_drivers.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import gi, Xlib' 2>/dev/null || { echo "run_desktop_drivers.sh: python3 needs gi and python-xlib" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_desktop_drivers.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_desktop_drivers.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; sleep 0.3; rm -rf "${HOME:?}" "${XDG_RUNTIME_DIR:?}"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
// the desktop's windows in desk.json, once the shell has started; "TITLE X Y" in ./cmd moves one, and "seat X Y LETTERS"
// clicks there and types with a pointer and a keyboard of the desktop's own
export default class Probe extends Extension {
    enable() {
        const seat = Clutter.get_default_backend().get_default_seat();
        this._pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._keyboard = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this._todo = [];
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            if (!this._started)
                return GLib.SOURCE_CONTINUE;
            if (Main.overview.visible) {
                if (!Main.overview.animationInProgress)
                    Main.overview.hide();
                return GLib.SOURCE_CONTINUE;
            }
            this._todo.shift()?.();
            const wins = global.get_window_actors().map(a => a.meta_window);
            // (without Caps Lock and Num Lock)
            const held = global.get_pointer()[2] & ~(Clutter.ModifierType.LOCK_MASK | Clutter.ModifierType.MOD2_MASK);
            GLib.file_set_contents('$OUT/desk.json', JSON.stringify({held, windows: wins.map(w => {
                const r = w.get_frame_rect();
                return {title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height, focus: w.has_focus()};
            })}));
            try {
                const [, c] = GLib.file_get_contents('$OUT/cmd');
                GLib.unlink('$OUT/cmd');
                const [title, x, y, letters] = new TextDecoder().decode(c).split(' ');
                if (title === 'seat')
                    this._seat(+x, +y, letters);
                else
                    wins.find(w => w.get_title() === title)?.move_frame(true, +x, +y);
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    // (one step each time around)
    _seat(x, y, letters) {
        const now = () => GLib.get_monotonic_time();
        this._todo.push(() => this._pointer.notify_absolute_motion(now(), x, y));
        for (const state of [Clutter.ButtonState.PRESSED, Clutter.ButtonState.RELEASED])
            this._todo.push(() => this._pointer.notify_button(now(), Clutter.BUTTON_PRIMARY, state));
        for (const c of letters) {
            const key = c === '\r' ? Clutter.KEY_Return : c.charCodeAt(0);
            for (const state of [Clutter.KeyState.PRESSED, Clutter.KeyState.RELEASED])
                this._todo.push(() => this._keyboard.notify_keyval(now(), key, state));
        }
    }
    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR DBUS_SYSTEM_BUS_ADDRESS
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
# nothing over the windows: no banner (a shell without GDM announces that it cannot lock the screen) and no hot corner
gsettings set org.gnome.desktop.notifications show-banners false
gsettings set org.gnome.desktop.interface enable-hot-corners false
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for _ in $(seq 300); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for _ in $(seq 300); do [ -s "$OUT/desk.json" ] && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap \
  -xtestdrivers default,my-remote >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20 || { tail -30 "$OUT/bridge.log"; exit 1; }
for _ in $(seq 100); do grep -q 'window sync on' "$OUT/bridge.log" && break; sleep 0.1; done
python3 "$HERE/desktop_drivers.py" check "$OUT" :20 "$@" | tee "$OUT/checks.txt"; rc=${PIPESTATUS[0]}
if grep -iE 'protocol error|Broken pipe|connection (lost|closed|reset)|panicked' "$OUT/bridge.log"; then
  echo "FAIL the bridge's log has an error"; rc=1
fi
echo "run_desktop_drivers.sh ($ENGINE): exit $rc"
[ $rc -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
exit $rc
