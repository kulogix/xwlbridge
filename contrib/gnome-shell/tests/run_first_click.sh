#!/bin/bash
# A window that opens under the resting pointer gets the first click, on GNOME's own Xwayland (R) and on the bridge (B).
# A headless gnome-shell (GNOME 46 to 50) with a native window that fills the desktop, the bridge given as $1 running
# -showwindows on the engine given as $2 (xvnc by default), and X windows that open where the pointer rests, frozen by
# their sync counter for 0 to 1000 ms before their first frame, a GTK 3 and a GTK 4 one among them. Then a click: who gets
# it? first_click.py has the cases and the checks.
#
# The cases "late" and "held" hold back the extension's first report of where the window is, as a busy host can: in the
# copy of the extension that this script installs, until the pointer is on the window, or until the button is down on it.
# GNOME 46 to 48 does not load that extension, so they are left out there.
#
# The pointer is a virtual device of the shell's own (Clutter.Seat.create_virtual_device, as mutter makes one for a
# remote desktop session), which a small probe extension moves and clicks with. It rests: nothing is sent between the
# window's start and the click. A virtual keyboard beside it gives the windows the keyboard focus.
#
# Run it in a container or VM with gnome-shell, the engine, python3-xlib and python3-gi with GTK 3 and 4, never inside
# your own desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_first_click.sh /xwlbridge xvnc
#
# N=5 windows for each case and side; CASES="x:400:still ..." runs those cases; TARGETS="R", "B" or "R B" (default).
# x:1000:during and g3:1000:during are not default cases, as they come out red: the click half way through the freeze goes
# to the window behind on the bridge, whose new window is not there yet and takes no input, and to the new one on
# GNOME's own Xwayland, where it is a black box meanwhile.
# ANIM=1 turns the shell's animations on, which it leaves off without a GPU: a window that opens with one gets the pointer
# at the animation's end at the latest. OUT=dir keeps the logs (trials.jsonl has every window). WLDEBUG=1 has the shell
# log its Wayland protocol (shell.log). Exit status: 0 when no check failed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_first_click.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_first_click.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell python3 "$ENGBIN"; do command -v "$t" >/dev/null || { echo "run_first_click.sh: $t is not installed here" >&2; exit 2; }; done
python3 -c 'import Xlib, gi; gi.require_version("Gtk", "4.0")' || { echo "run_first_click.sh: python3-xlib or GTK 4 is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_first_click.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_first_click.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) NO_AT_BRIDGE=1 GTK_A11Y=none; chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; export OUT; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/first-click@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
python3 - "$EX/xwlbridge-windows@xwlbridge/extension.js" <<'P' || { echo "run_first_click.sh: the extension's first report is not where it was" >&2; exit 2; }
import sys
s = open(sys.argv[1]).read()
at = '            const s = this._state(win);\n            const l = tracked.last;\n'
assert s.count(at) == 1
hold = '            if (globalThis.firstReports && !tracked.last) {\n                globalThis.firstReports.push(() => this._markDirty(win));\n                continue;\n            }\n'
open(sys.argv[1], 'w').write(s.replace(at, hold + at))
P
echo '{"uuid": "first-click@test", "name": "probe", "description": "probe", "shell-version": ["46", "47", "48", "49", "50"]}' \
  >"$EX/first-click@test/metadata.json"
cat >"$EX/first-click@test/extension.js" <<J
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const IFACE = '<node><interface name="org.xwlbridge.FirstClick">' +
    '<method name="Windows"><arg type="s" direction="out"/></method>' +
    '<method name="Hold"><arg type="s" direction="out"/></method><method name="Tell"><arg type="s" direction="out"/></method>' +
    '<method name="Pointer"><arg type="s" direction="in"/><arg type="s" direction="out"/></method></interface></node>';
const now = () => GLib.get_monotonic_time() / 1000;
export default class Probe extends Extension {
    enable() {
        if (${ANIM:-0}) {
            global.force_animations = true;
            const st = St.Settings.get();
            for (let i = 0; i < 3 && !st.enable_animations; i++) st.uninhibit_animations();
        }
        const backend = global.stage.context?.get_backend?.() ?? Clutter.get_default_backend();
        const seat = backend.get_default_seat();
        this._pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._keyboard = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        // when each window's own first frame was on the stage: the paint that had a buffer of its size (an invisible
        // commit's is 1x1, and a frozen one's on GNOME's own Xwayland 29x69)
        this._painted = new Map();
        global.stage.connectObject('after-paint', () => {
            for (const a of global.get_window_actors()) {
                const width = a.get_texture()?.get_texture()?.get_width() ?? 0;
                if (width > 100 && !this._painted.has(a.meta_window)) this._painted.set(a.meta_window, now());
            }
        }, this);
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/xwlbridge/FirstClick');
    }

    Windows() {
        return JSON.stringify(global.get_window_actors().map(a => a.meta_window).filter(w => w).map(w => {
            const r = w.get_frame_rect();
            const max = w.is_maximized?.() ?? (w.maximized_horizontally && w.maximized_vertically);
            return {title: w.get_title(), frame: [r.x, r.y, r.width, r.height], max, focus: w.has_focus(),
                painted: this._painted.get(w) ?? null};
        }));
    }

    // The extension's first report of each window waits (Hold) until it is told (Tell: how many waited).
    Hold() {
        globalThis.firstReports = [];
        return '0';
    }

    Tell() {
        const held = globalThis.firstReports ?? [];
        globalThis.firstReports = null;
        held.forEach(tell => tell());
        return String(held.length);
    }

    async PointerAsync([steps], invocation) {
        const p = this._pointer, at = [];
        for (const [what, x, y] of JSON.parse(steps)) {
            const t = GLib.get_monotonic_time();
            at.push(t / 1000);
            if (what === 'move') p.notify_absolute_motion(t, x, y);
            else if (what === 'down') p.notify_button(t, Clutter.BUTTON_PRIMARY, Clutter.ButtonState.PRESSED);
            else if (what === 'up') p.notify_button(t, Clutter.BUTTON_PRIMARY, Clutter.ButtonState.RELEASED);
            else if (what === 'tell') at.push(this.Tell());
            else await new Promise(done => GLib.timeout_add(GLib.PRIORITY_DEFAULT, x, () => { done(); return GLib.SOURCE_REMOVE; }));
        }
        invocation.return_value(new GLib.Variant('(s)', [JSON.stringify(at)]));
    }

    disable() { this._dbus.unexport(); global.stage.disconnectObject(this); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['first-click@test', 'xwlbridge-windows@xwlbridge']"
mkdir -p -m 1777 /tmp/.X11-unix   # (mutter 46 does not make it)
x_listening >"$OUT/x11.before"
env ${WLDEBUG:+WAYLAND_DEBUG=server} gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
[ -S "$XDG_RUNTIME_DIR/wayland-0" ] || { echo "run_first_click.sh: gnome-shell did not start" >&2; exit 2; }
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
dbus-update-activation-environment WAYLAND_DISPLAY XDG_SESSION_TYPE
probe() { gdbus call --session -d org.gnome.Shell -o /org/xwlbridge/FirstClick -m org.xwlbridge.FirstClick.Windows >/dev/null 2>&1; }
for i in $(seq 300); do probe && break; sleep 0.1; done
probe || { echo "run_first_click.sh: the probe extension did not start" >&2; exit 2; }
RX=""; for i in $(seq 100); do RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X); [ -n "$RX" ] && break; sleep 0.1; done
[ -n "$RX" ] || { echo "run_first_click.sh: GNOME's own Xwayland did not appear" >&2; exit 2; }
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20 || exit 2
sleep 2
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R :$RX; B :20; animations ${ANIM:-0}"
[ "$(gnome-shell --version 2>/dev/null | grep -oE '[0-9]+' | head -1)" -ge 49 ] || export NO_EXTENSION=1
RDISPLAY=:$RX RXAUTH=$RXAUTH BDISPLAY=:20 python3 "$HERE/first_click.py" run; rc=$?
grep -q panicked "$OUT/bridge.log" && { echo "FAIL the bridge panicked"; rc=1; }
echo "placed with an invisible first commit: $(grep -c 'placed on the desktop with an invisible first commit' "$OUT/bridge.log") windows; logs: $OUT"
exit $rc
