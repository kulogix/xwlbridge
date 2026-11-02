#!/bin/bash
# V5m: the pointer zones around a window, on a real headless gnome-shell 50.x with REAL pointer input (libei
# through RemoteDesktop ConnectToEIS, keys through NotifyKeyboardKeysym: ct_input.py), measured and checked by
# margins.py (its header has the method; README-margins.md the tables):
#
#   a/b/c (probes)  geometry_probe.py --kind main|subsurface|plane: does a raw client get the pointer 1 and 3 px
#                   outside its xdg window geometry when that margin is its own surface, a sub-surface below it,
#                   or outside its input region (the control)?
#   d (gtk)         a GTK 4 header-bar and a CSS-shadow window resize from 3 px outside the right edge (GTK sends
#                   xdg_toplevel.resize)
#   e (tile)        Super+Left on a probe: the tiled frame is the work area's left half, the margin outside it
#   f (zones)       R = an X window on GNOME's own Xwayland, framed by mutter (mutter-x11-frames: a GTK 4 frame);
#                   B = the same X client shown by the bridge (-showwindows); a native GTK 4 window beside them.
#                   At every point (depth, corners, header, inside; integer and pixel-centre rows), B must do
#                   what R does: the X client gets the press or not, and the drag resizes the same edge, moves,
#                   maximises or does nothing.  Also the header double click, the window menu's position, the
#                   cursors, a fixed-size window and Super+Left/Right.
#
# Mutter picks pointer input by the surface's box and input region, never by the xdg window geometry (V5m).  Run
# it in a container/VM with gnome-shell, Xvnc or Xvfb, python3-gi with GTK 4, libei.so.1, libX11, python3-xlib
# and PIL, never inside your own session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none --tmpfs /tmp -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro \
#     IMAGE dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_margins.sh /xwlbridge [xvnc|xvfb] [--full]
#
# Keep its run directory (OUT, by default under /tmp) off a busy disk: the probe writes its state every 40 ms and
# the bridge runs with -verbose, and a stalled write held gnome-shell and the bridge for most of a second, so a
# drag's press reached the window after its release (on GNOME's own Xwayland too).  Without --full, section f
# runs the regression subset (about 120 points per window; about 15 min in all); --full runs the whole sweep of
# README-margins.md (about 370 points per window, R, B, GTK 4 header bar and plain).  SECTIONS=probes,gtk,tile,
# zones picks sections; OUT=dir keeps the logs and the tables (margins_tables.py OUT prints README's).
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_margins.sh /path/to/xwlbridge [xvnc|xvfb] [--full]}; ENGINE=${2:-xvnc}
FULL=0; [ "${3:-}" = --full ] && FULL=1
SECTIONS=${SECTIONS:-probes gtk tile zones}; SECTIONS=${SECTIONS//,/ }
case $ENGINE in xvnc) XSERVER=Xvnc ;; xvfb) XSERVER=Xvfb ;;
  *) echo "run_margins.sh: ENGINE is xvnc or xvfb" >&2; exit 2 ;; esac
for t in gnome-shell "$XSERVER" python3; do
  command -v $t >/dev/null || { echo "run_margins.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import gi; gi.require_version("Gtk", "4.0"); from gi.repository import Gtk' >/dev/null 2>&1 \
  || { echo "run_margins.sh: python3-gi with GTK 4 is needed" >&2; exit 2; }
python3 -c 'import ctypes, ctypes.util, Xlib, PIL; ctypes.CDLL("libei.so.1"); ctypes.CDLL(ctypes.util.find_library("X11") or "libX11.so.6")' \
  >/dev/null 2>&1 || { echo "run_margins.sh: libei.so.1, libX11, python3-xlib and PIL are needed" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_margins.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_margins.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; export OUT FULL; unset WAYLAND_DISPLAY DISPLAY
PIDS=""
cleanup() { kill $PIDS 2>/dev/null; wait $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"; }
trap cleanup EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "margins probe", "shell-version": ["49", "50"]}' \
  >"$EX/probe@test/metadata.json"
# the probe: every 40 ms the windows' frame and buffer rects, the pointer (float), the stage's pick under it
# (the window whose actor takes the pointer there), the cursor sprite and the window menu's source rect; it
# runs one command from $OUT/cmd (tab-separated: verb, window title or path, numbers)
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Clutter from 'gi://Clutter';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
const row = w => { const r = w.get_frame_rect(); const b = w.get_buffer_rect(); const wa = w.get_work_area_current_monitor();
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
        bx: b.x, by: b.y, bw: b.width, bh: b.height, wx: wa.x, wy: wa.y, ww: wa.width, wh: wa.height,
        focus: w.has_focus(), max: w.is_maximized()}); };
export default class Probe extends Extension {
    enable() {
        this._tracker = global.backend.get_cursor_tracker();
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 40, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('marginsprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const wins = global.display.sort_windows_by_stacking(global.get_window_actors().map(a => a.meta_window));
        GLib.file_set_contents('$OUT/desk.jsonl', wins.map(row).join('\n') + '\n');
        const t = this._tracker;
        const tex = t.get_sprite();
        const [hx, hy] = t.get_hot();
        const [pt] = t.get_pointer();
        const a = global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, pt.x, pt.y);
        const pick = {actor: a ? a.constructor.name : null, w: a ? a.width : 0, h: a ? a.height : 0, title: null};
        for (let b = a; b; b = b.get_parent()) {
            if (b instanceof Meta.WindowActor) { pick.title = b.meta_window.get_title(); break; }
        }
        const sa = Main.wm._windowMenuManager ? Main.wm._windowMenuManager._sourceActor : null;
        const menu = sa ? {visible: sa.visible, x: sa.x, y: sa.y} : null;
        GLib.file_set_contents('$OUT/state.json', JSON.stringify({started: this._started,
            overview: Main.overview.visible, t: Date.now(), ptr: [pt.x, pt.y], pick, menu,
            cursor: tex ? [tex.get_width(), tex.get_height(), hx, hy] : null}));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [verb, title, a1, b1, e1, f1] = new TextDecoder().decode(c).trim().split('\t');
        const w = wins.find(w => w.get_title() === title);
        if (w && verb === 'move') w.move_frame(true, +a1, +b1);
        if (w && verb === 'raise') w.activate(global.get_current_time());
        if (w && verb === 'frame') w.move_resize_frame(true, +a1, +b1, +e1, +f1);
        if (w && verb === 'normal') { if (w.get_maximize_flags()) w.unmaximize(); if (w.minimized) w.unminimize(); }
        if (verb === 'closemenu') { const m = Main.wm._windowMenuManager._manager; if (m.activeMenu) m.activeMenu.close(); }
        if (verb === 'dump' && tex) {
            const cursor = {w: tex.get_width(), h: tex.get_height(), hx, hy, scale: t.get_scale()};
            const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
            Shell.Screenshot.composite_to_stream(tex, 0, 0, -1, -1, 1.0, null, 0, 0, 1.0, stream, (o, res) => {
                try { Shell.Screenshot.composite_to_stream_finish(res); } catch (e) { log('marginsprobe: dump ' + e); }
                stream.close(null);
                GLib.file_set_contents(title + '.json', JSON.stringify(cursor));
            });
        }
    }
    disable() { GLib.source_remove(this._id); Main.layoutManager.disconnectObject(this); }
}
J
# a private system bus, without --fork, so the cleanup can reap it
BUSADDR=$OUT/sysbus.addr
dbus-daemon --session --nofork --print-address=1 >"$BUSADDR" 2>/dev/null & SB=$!; PIDS="$PIDS $SB"
for i in $(seq 100); do [ -s "$BUSADDR" ] && break; sleep 0.05; done
export DBUS_SYSTEM_BUS_ADDRESS=$(head -1 "$BUSADDR")
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# stale X sockets (a server that is gone) would make GNOME's Xwayland or the bridge pick another display
for s in /tmp/.X11-unix/X*; do
  [ -e "$s" ] || continue; n=${s##*/X}; pid=$(cat "/tmp/.X$n-lock" 2>/dev/null | tr -d ' ')
  if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then rm -f "$s" "/tmp/.X$n-lock"; fi
done
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & SP=$!; PIDS="$PIDS $SP"
for i in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 300); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.gnome.Shell >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do
  st=$(python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); print(bool(s["started"] and not s["overview"]))' \
    "$OUT/state.json" 2>/dev/null)
  [ "$st" = True ] && break; sleep 0.1
done
# GNOME's own Xwayland (R) is a child of gnome-shell; its display number is not fixed (as run_ct_input.sh)
RDISPLAY=; RXAUTH=
for i in $(seq 150); do
  XPID=$(pgrep -P "$SP" -x Xwayland | head -1)
  if [ -n "$XPID" ]; then
    read -r RDISPLAY RXAUTH <<<"$(tr '\0' '\n' </proc/"$XPID"/cmdline |
      awk '/^:[0-9]+$/{d=$0} /mutter-Xwaylandauth/{a=$0} END{print d, a}')"
    [ -n "$RDISPLAY" ] && break
  fi
  sleep 0.1
done
[ -n "$RDISPLAY" ] || { echo "run_margins.sh: GNOME's Xwayland did not start" >&2; exit 2; }
echo "GNOME's Xwayland (R) is $RDISPLAY (auth $RXAUTH)"
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap \
  >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 200); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
[ -S /tmp/.X11-unix/X20 ] || { echo "run_margins.sh: the bridge's display :20 did not start" >&2; tail -20 "$OUT/bridge.log" >&2; exit 2; }
export RDISPLAY RXAUTH BDISPLAY=:20
PASS=0 FAIL=0
for s in $SECTIONS; do
  python3 "$HERE/margins.py" "$s" 2>>"$OUT/input.log" | tee "$OUT/$s.txt"
  read -r p f <<<"$(sed -n 's/^margins.py [a-z]*: \([0-9]*\) passed, \([0-9]*\) failed$/\1 \2/p' "$OUT/$s.txt")"
  [ -n "${p:-}" ] || { p=0; f=1; echo "FAIL $s: margins.py did not finish (see $OUT/input.log)"; }
  PASS=$((PASS + p)); FAIL=$((FAIL + f))
done
echo
echo "run_margins.sh ($ENGINE$([ "$FULL" = 1 ] && echo ', full')): $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
