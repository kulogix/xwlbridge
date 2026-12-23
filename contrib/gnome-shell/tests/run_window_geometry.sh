#!/bin/bash
# The window geometry of decorated shown windows: a headless gnome-shell (GNOME 49/50) with xwlbridge-windows@xwlbridge
# and a probe extension (reports the desktop windows' frame rectangles, moves, resizes, maximises and unmaximises one
# on request, takes screenshots), the bridge given as $1 with -showwindows (decorations on, the default) on the engine
# given as $2 (xvnc by default) under WAYLAND_DEBUG=client, and X clients (xlogo, xeyes) mapped, resized, maximised,
# restored, unmapped and mapped again, at desktop scale 1 and then 2 (with a window shown across the scale change);
# at scale 1 an override-redirect popup menu (an xdg_popup) is mapped, unmapped, mapped again and resized. Then a
# second bridge shows its X screen with -showscreen at scale 1: one window, scaled by its viewport to fit the work
# area, which declares no window geometry (as rootful Xwayland), so mutter's default, its surface, is the geometry.
# mutter checks the window geometry at every commit and logs "Client provided invalid window geometry for
# xdg_surface#N (...). Working around." when the one a commit sets covers nothing of the surface (a geometry on a
# commit without a buffer); the shell's log must hold none, and window_geometry_check.py must find every geometry the
# bridge sent, and every one in force, within the surface of its commit. The visible frame (the xdg window geometry)
# is the X content plus its header (logical): GNOME's own X11 title bar, 37 px at the default font, kept while the
# window is maximised (the content is then the work area less the header) and gone while it is fullscreen
# (_NET_FRAME_EXTENTS 0,0,0,0, as GNOME's own Xwayland writes it); the resize margins, 12 px on every side, are
# outside it and stay in the surface's input region. A frame extents request before map is answered 0,0,0,0, as
# GNOME's own Xwayland answers it. Where a window opens, maximises and restores is checked too. At each scale a GTK 3
# window with its own title bar and shadow (csd_tiles.py) is maximised, on one axis too, tiled left and right with
# Super+Left and Super+Right, and made fullscreen, on GNOME's own Xwayland (R) and on the bridge: its
# _GTK_EDGE_CONSTRAINTS, _GTK_FRAME_EXTENTS, X window, desktop frame and visible rectangle must be R's at every step
# (its window geometry leaves its shadow out, as mutter's frame rectangle does), and a plain X client that changes its
# shadow and resizes its window in one flush must end at R's size, in both orders. Windows whose client limits their
# largest size in one direction only (one_limit.py) are resized with the pointer, maximised, made fullscreen and tiled
# on R and on the bridge, at scale 1 and 2, and must have R's sizes. Windows without a smallest size have an edge
# dragged past the opposite one and out again, and must have R's place and size. Two more GTK 3 windows stay open on
# the bridge while the desktop's scale goes to 2 and back to 1, one that follows it and one with GDK_SCALE=1 that does
# not: each X window less its shadow must be the desktop's frame, the first the size of a window opened at that scale
# and the second the size it had. Screenshots of the frame
# (shot.*.png) are kept for comparisons. Run it in a container or VM with gnome-shell, the engine, xlogo, xeyes,
# xdotool and python3-xlib, python3-dbus, python3-pil and python3-gi with GTK 3, never inside your own desktop session
# (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_window_geometry.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs and screenshots there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_window_geometry.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_window_geometry.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN xlogo xeyes xdotool python3; do
  command -v $t >/dev/null || { echo "run_window_geometry.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus, PIL, gi; gi.require_version("Gtk", "3.0")' 2>/dev/null \
  || { echo "run_window_geometry.sh: python3 needs Xlib, dbus, PIL and gi with GTK 3" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_window_geometry.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_window_geometry.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Clutter from 'gi://Clutter';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
export default class Probe extends Extension {
    enable() {
        this._kbd = global.stage.context.get_backend().get_default_seat()
            .create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this._ptr = global.stage.context.get_backend().get_default_seat()
            .create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        // until the startup animation is over, a cover pane hides the windows
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('geomprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const wins = global.get_window_actors().map(a => a.meta_window);
        const max = w => typeof w.is_maximized === 'function' ? w.is_maximized() : w.get_maximized() === 3;
        GLib.file_set_contents('$OUT/desk.jsonl', wins.map(w => { const r = w.get_frame_rect();
            return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height, max: max(w)}); })
            .join('\n') + '\n');
        GLib.file_set_contents('$OUT/state.json', JSON.stringify({started: this._started,
            overview: Main.overview.visible, scale: global.display.get_monitor_scale(0)}));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [verb, title, ...n] = new TextDecoder().decode(c).trim().split(' ');
        const w = wins.find(w => w.get_title() === title);
        if (verb === 'shot') {
            const [x, y, sw, sh] = n.map(Number);
            const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
            new Shell.Screenshot().screenshot_area(x, y, sw, sh, stream, (o, res) => {
                try { o.screenshot_area_finish(res); } catch (e) { log('geomprobe: shot ' + e); }
                stream.close(null);
                GLib.file_set_contents(title + '.done', '');
            });
        }
        if (!w)
            return;
        if (verb === 'resize')
            w.move_resize_frame(true, +n[0], +n[1], +n[2], +n[3]);
        if (verb === 'max')
            w.maximize();
        if (verb === 'unmax') {
            try { w.unmaximize(); } catch (e) { w.unmaximize(Meta.MaximizeFlags.BOTH); }
        }
        if (verb === 'maxaxis')
            w.set_maximize_flags(+n[0]);
        if (verb === 'unmaxaxis')
            w.set_unmaximize_flags(+n[0]);
        if (verb === 'full')
            w.make_fullscreen();
        if (verb === 'focus')
            w.activate(global.get_current_time());
        if (verb === 'unfull')
            w.unmake_fullscreen();
        // the user's pointer: button 1 pressed at n[0],n[1] and released at n[2],n[3], ten moves in between. (It moves to
        // the start twice: from the top left corner, where it is at first, the hot corner lets it only down)
        if (verb === 'drag') {
            const at = i => this._ptr.notify_absolute_motion(GLib.get_monotonic_time(),
                +n[0] + (n[2] - n[0]) * i / 10, +n[1] + (n[3] - n[1]) * i / 10);
            const button = state => this._ptr.notify_button(GLib.get_monotonic_time(), Clutter.BUTTON_PRIMARY, state);
            let i = -10;
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, 30, () => {
                if (i === -5)
                    button(Clutter.ButtonState.PRESSED);
                else if (i < -8 || (i > 0 && i <= 10))
                    at(Math.max(i, 0));
                else if (i === 15)
                    button(Clutter.ButtonState.RELEASED);
                if (i++ < 15)
                    return GLib.SOURCE_CONTINUE;
                GLib.file_set_contents('$OUT/drag.done', '');
                return GLib.SOURCE_REMOVE;
            });
        }
        // mutter's own tile: Super+Left or Super+Right to the focused window
        if (verb === 'tile') {
            w.activate(global.get_current_time());
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, 300, () => {
                const arrow = n[0] === 'Left' ? Clutter.KEY_Left : Clutter.KEY_Right;
                const [down, up] = [Clutter.KeyState.PRESSED, Clutter.KeyState.RELEASED];
                for (const [key, state] of [[Clutter.KEY_Super_L, down], [arrow, down], [arrow, up], [Clutter.KEY_Super_L, up]])
                    this._kbd.notify_keyval(GLib.get_monotonic_time(), key, state);
                return GLib.SOURCE_REMOVE;
            });
        }
    }
    disable() { GLib.source_remove(this._id); Main.layoutManager.disconnectObject(this); }
}
J
rm -f "$OUT/cmd" "$OUT/desk.jsonl" "$OUT/state.json"
# a command for the probe, whole (renamed into place)
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 1.5; }
st() { python3 -c "import json,sys; s=json.load(open('$OUT/state.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
gnome-shell --headless --wayland --virtual-monitor 1920x1200 >"$OUT/shell.log" 2>&1 & SP=$!; PIDS="$PIDS $SP"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
# GNOME's own Xwayland (R) is a child of gnome-shell; its display number is not fixed (as run_margins.sh)
RDISPLAY=; RXAUTH=
for i in $(seq 150); do
  XPID=$(pgrep -P "$SP" -x Xwayland | head -1)
  [ -n "$XPID" ] && read -r RDISPLAY RXAUTH <<<"$(tr '\0' '\n' </proc/"$XPID"/cmdline |
    awk '/^:[0-9]+$/{d=$0} /mutter-Xwaylandauth/{a=$0} END{print d, a}')"
  [ -n "$RDISPLAY" ] && break; sleep 0.1
done
WAYLAND_DEBUG=client "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap \
  >"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"
bridge_up 20; sleep 2
export DISPLAY=:20
X() { env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" "$@"; }
# the bridge's log $1 without the lines an Xwayland engine writes into it: the engine inherits WAYLAND_DEBUG, and one
# of libwayland's "[time] {queue} ..." lines can land in the middle of a line of the bridge's, which it then cuts
blog() { python3 -c 'import re, sys; sys.stdout.write(re.sub(r"\[\d+\.\d+\] [^\n]*\n", "", open(sys.argv[1], errors="replace").read()))' "$1"; }
desk() { X desk "$OUT/desk.jsonl" "$@"; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
warnings() { grep -c 'invalid window geometry' "$OUT/shell.log"; }
set_scale() {
  python3 - "$1" <<'P'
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
print(float(scale))
P
}
# shown on the desktop and laid out: the window titled $1 has a frame rectangle
shown() { local g; for i in $(seq 100); do g=$(desk "$1" w); [ -n "$g" ] && [ "$g" != None ] && [ "$g" != 0 ] && return 0
  sleep 0.1; done; return 1; }
xid() { printf '%#x' "$(env -u WAYLAND_DISPLAY xdotool search --name "^$1\$" | head -1)"; }
# The visible frame around a shown window's content, logical (X / S): "side-margin,header" from the desktop's frame
# rectangle of title $1 and the X window $2. The frame is the content plus the header on top; the side margin is 0
# because the resize margins are outside the xdg window geometry (they are the surface's, not the frame's).
frame_of() { local dw dh xw xh; IFS=, read -r dw dh <<<"$(desk "$1" w h)"; IFS=x read -r xw xh <<<"$(X geom "$2" | cut -d, -f3)"
  [[ $dw$dh$xw$xh =~ ^[0-9]+$ ]] || { echo none; return; }; xw=$((xw / S)); xh=$((xh / S))
  echo "$(( (dw - xw) / 2 )),$(( dh - xh - (dw - xw) / 2 ))"; }
# the X window $1 (with its border) as "x,y,w,h" in logical pixels (X / S)
xlog() { local x y w h; IFS=, read -r x y w h <<<"$(X geom "$1" | tr x ,)"; echo "$((x / S)),$((y / S)),$((w / S)),$((h / S))"; }
# the visible frame's size for the X window $1's content: "w,h" (logical)
fsize() { local x y w h; IFS=, read -r x y w h <<<"$(xlog "$1")"; echo "$((w + 2 * FM)),$((h + FH + FM))"; }
# a screenshot of the frame of title $1 with its shadow (26 px around it), as $OUT/shot.$2.png; with $3, only the
# top $3 rows of the frame (a maximised window's top, without the top bar's clock or other windows)
shot() { local x y w h f=$OUT/shot.$2.png; IFS=, read -r x y w h <<<"$(desk "$1" x y w h)"
  rm -f "$f" "$f.done"
  if [ -n "${3:-}" ]; then cmd shot "$f" $x $y $w $3; else cmd shot "$f" $((x - 26)) $((y - 26)) $((w + 52)) $((h + 52)); fi
  for i in $(seq 50); do [ -e "$f.done" ] && break; sleep 0.1; done; }
# _NET_FRAME_EXTENTS of the X window $1 as its client reads it ("l,r,t,b", or none)
extents() { env -u WAYLAND_DISPLAY python3 -c '
import sys
from Xlib import display, X
d = display.Display()
w = d.create_resource_object("window", int(sys.argv[1], 0))
p = w.get_full_property(d.intern_atom("_NET_FRAME_EXTENTS"), X.AnyPropertyType)
print(",".join(str(v) for v in p.value) if p else "none")' "$1"; }
# the answer to a _NET_REQUEST_FRAME_EXTENTS of a new unmapped window ("l,r,t,b", or none within 5 s)
premap_extents() { env -u WAYLAND_DISPLAY python3 -c '
import time
from Xlib import display, X
from Xlib.protocol import event
d = display.Display()
r = d.screen().root
w = r.create_window(10, 10, 100, 80, 0, X.CopyFromParent)
ev = event.ClientMessage(window=w, client_type=d.intern_atom("_NET_REQUEST_FRAME_EXTENTS"), data=(32, [0] * 5))
r.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
d.flush()
got = "none"
for i in range(50):
    p = w.get_full_property(d.intern_atom("_NET_FRAME_EXTENTS"), X.AnyPropertyType)
    if p:
        got = ",".join(str(v) for v in p.value)
        break
    time.sleep(0.1)
print(got)
w.destroy()
d.flush()'; }
# the client-side-decorated window's steps at scale S, on R and then on the bridge (csd_tiles.py). GTK has the
# desktop's scale from the bridge's XSETTINGS; nothing on this headless session gives it to R's clients
csd_tiles() {
  env -u WAYLAND_DISPLAY DISPLAY="$RDISPLAY" XAUTHORITY="$RXAUTH" GDK_SCALE=$S python3 "$HERE/csd_tiles.py" measure R "$OUT" $S
  env -u WAYLAND_DISPLAY python3 "$HERE/csd_tiles.py" measure B "$OUT" $S
  python3 "$HERE/csd_tiles.py" compare "$OUT" $S | tee "$OUT/csd_tiles.$S.txt"; part_count "$OUT/csd_tiles.$S.txt"; }
# the checks of one run of csd_tiles.py or one_limit.py ($1: its output)
part_count() { local p f
  read -r p f <<<"$(sed -n 's/^[a-z_]*\.py: \([0-9]*\) passed, \([0-9]*\) failed$/\1 \2/p' "$1")"
  [ -n "${p:-}" ] || { p=0; f=1; echo "FAIL ${S}x: a part did not finish ($1)"; }
  PASS=$((PASS + p)); FAIL=$((FAIL + f)); }
# the two client-side-decorated windows kept open through the changes of scale, after change $1 (0: as they opened)
csd_live() { env -u WAYLAND_DISPLAY python3 "$HERE/csd_tiles.py" live "$OUT" $S "$1" 2>&1 | tee "$OUT/csd_live.$1.txt"
  part_count "$OUT/csd_live.$1.txt"; }
# windows that limit their size in one direction only, resized with the pointer, tiled, maximised and made fullscreen at
# $1,$2 on R and then on the bridge, and windows without a smallest size, resized down to it (one_limit.py); the
# arguments after that are its cases (none: all)
one_limit() {
  env -u WAYLAND_DISPLAY DISPLAY="$RDISPLAY" XAUTHORITY="$RXAUTH" python3 "$HERE/one_limit.py" measure R "$OUT" $S "$@"
  env -u WAYLAND_DISPLAY python3 "$HERE/one_limit.py" measure B "$OUT" $S "$@"
  python3 "$HERE/one_limit.py" compare "$OUT" $S | tee "$OUT/one_limit.$S.txt"; part_count "$OUT/one_limit.$S.txt"; }
# the header the bridge draws (logical px), from its log's "framed (header N logical px"
header_of_log() { blog "$OUT/bridge.log" | grep -o 'framed (header [0-9]* logical px' | head -1 | grep -o '[0-9][0-9]*'; }
FM=0 FH=37 S=1
export MONITOR_W=1920 MONITOR_H=1200
check "the shell's startup is over (no cover pane, no overview)" "$(st "s['started'] and not s['overview']")" True
check "the bridge found the extension" "$(blog "$OUT/bridge.log" | grep -c 'window sync with the desktop: extension version')" 1
# --- desktop scale 1
env -u WAYLAND_DISPLAY xlogo -geometry 210x190+50+100 >/dev/null 2>&1 & PIDS="$PIDS $!"
env -u WAYLAND_DISPLAY xeyes -geometry 150x100+700+400 >/dev/null 2>&1 & PIDS="$PIDS $!"
shown xlogo; shown xeyes; sleep 2
L=$(xid xlogo); E=$(xid xeyes)
FH=$(header_of_log)
check "1x map: the header is GNOME's own X11 title bar (37 logical px)" "$FH" 37
check "1x map: xlogo is decorated (no side margin, header $FH)" "$(frame_of xlogo $L)" "$FM,$FH"
check "1x map: xlogo's _NET_FRAME_EXTENTS is the title bar" "$(extents $L)" "0,0,$FH,0"
check "1x: a frame extents request before map is answered 0,0,0,0 (as GNOME's own Xwayland)" "$(premap_extents)" "0,0,0,0"
check "1x map: xeyes is decorated" "$(frame_of xeyes $E)" "$FM,$FH"
check "1x map: xlogo's win_gravity frame opens at 50,100" "$(xlog $L | cut -d, -f1,2) $(desk xlogo x y)" \
  "50,$((100 + FH)) 50,100"
check "1x map: no invalid window geometry" "$(warnings)" 0
shot xlogo map1x
X resize $L 300 250; sleep 1.5
check "1x, xlogo resizes itself: the frame follows" "$(desk xlogo w h)" "$(fsize $L)"
cmd resize xlogo 100 120 400 352
check "1x, the desktop resizes xlogo's visible frame: X follows" "$(xlog $L)" "$((100 + FM)),$((120 + FH)),$((400 - 2 * FM)),$((352 - FH - FM))"
check "1x resize: no invalid window geometry" "$(warnings)" 0
cmd max xlogo
check "1x, the desktop maximises xlogo" "$(desk xlogo max)" True
IFS=, read -r dx dy dw dh <<<"$(desk xlogo x y w h)"
check "1x maximised: X is the desktop's rectangle less the header on top" "$(xlog $L)" "$dx,$((dy + FH)),$dw,$((dh - FH))"
check "1x maximised: the extents keep the title bar" "$(extents $L)" "0,0,$FH,0"
shot xlogo max1x 100
cmd unmax xlogo
check "1x, restored: the frame is back where it was" "$(desk xlogo x y w h)" "100,120,400,352"
check "1x, restored: X is back where it was" "$(xlog $L)" "$((100 + FM)),$((120 + FH)),$((400 - 2 * FM)),$((352 - FH - FM))"
check "1x maximise/restore: no invalid window geometry" "$(warnings)" 0
shot xlogo restore1x
env -u WAYLAND_DISPLAY xdotool windowunmap --sync $L; sleep 1; env -u WAYLAND_DISPLAY xdotool windowmap --sync $L
sleep 1; shown xlogo; sleep 1.5
check "1x, unmapped and mapped again: decorated again" "$(frame_of xlogo $L)" "$FM,$FH"
check "1x map again: no invalid window geometry" "$(warnings)" 0
X fullscreen $L; sleep 2
check "1x fullscreen: X is the monitor" "$(xlog $L)" "0,0,$(desk xlogo w h)"
check "1x fullscreen: _NET_FRAME_EXTENTS is written 0,0,0,0 (no title bar)" "$(extents $L)" "0,0,0,0"
X unfullscreen $L; sleep 2
check "1x unfullscreen: decorated again" "$(frame_of xlogo $L)" "$FM,$FH"
check "1x unfullscreen: the title bar's extents again" "$(extents $L)" "0,0,$FH,0"
# an override-redirect popup menu of a client's window: an xdg_popup on it, with its own window geometry; mapped over
# its window (where the desktop placed it: mutter dismisses a popup outside its parent), unmapped and mapped again,
# then resized by its client while shown
env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" menu menuhost 900 200 300 240 >"$OUT/menu.ids" & MPID=$!
PIDS="$PIDS $MPID"
shown menuhost; sleep 1.5
read -r MH MENU <"$OUT/menu.ids"
IFS=, read -r hx hy _ <<<"$(X geom $MH)"
env -u WAYLAND_DISPLAY xdotool windowmove --sync $MENU $((hx + 20)) $((hy + 30))
popups() { blog "$OUT/bridge.log" | grep -c "showing $MENU (override-redirect, popup_menu) as a popup of $MH"; }
env -u WAYLAND_DISPLAY xdotool windowmap --sync $MENU; sleep 1.5
check "1x popup: the menu is shown as a popup of its window" "$(popups)" 1
env -u WAYLAND_DISPLAY xdotool windowunmap --sync $MENU; sleep 1; env -u WAYLAND_DISPLAY xdotool windowmap --sync $MENU
sleep 1.5
check "1x popup unmapped and mapped again: shown again" "$(popups)" 2
env -u WAYLAND_DISPLAY xdotool windowsize --sync $MENU 200 260; sleep 1.5
check "1x popup resized while shown: no invalid window geometry" "$(warnings)" 0
check "1x popup: the desktop kept it up throughout (none dismissed)" \
  "$(blog "$OUT/bridge.log" | grep -c "the desktop dismissed popup $MENU")" 0
kill $MPID 2>/dev/null; wait $MPID 2>/dev/null; sleep 1
csd_tiles
check "1x client-side: no invalid window geometry" "$(warnings)" 0
# two GTK 3 windows with their own title bars and shadows stay open through both changes of scale: one follows the
# desktop's, the other one (GDK_SCALE=1) does not
env -u WAYLAND_DISPLAY GDK_BACKEND=x11 python3 "$HERE/csd_tiles.py" client csd-follows plain >/dev/null 2>&1 & PIDS="$PIDS $!"
env -u WAYLAND_DISPLAY GDK_BACKEND=x11 GDK_SCALE=1 python3 "$HERE/csd_tiles.py" client csd-fixed plain >/dev/null 2>&1 & PIDS="$PIDS $!"
shown csd-follows; shown csd-fixed
csd_live 0
# --- desktop scale 2, xeyes and those two shown across the change
got=$(set_scale 2)
for i in $(seq 100); do [ "$(blog "$OUT/bridge.log" | grep -c 'HiDPI: X space = logical x 2')" -gt 0 ] && break; sleep 0.1
done; sleep 4
S=2
echo "=== desktop scale $got: $(st "s['scale']"); bridge: $(blog "$OUT/bridge.log" | grep -o 'HiDPI: X space = logical x [0-9]*' | tail -1)"
check "2x: the bridge's S is 2" "$(blog "$OUT/bridge.log" | grep -o 'HiDPI: X space = logical x [0-9]*' | tail -1 | grep -o '[0-9]*$')" 2
check "2x, across the scale change: xeyes still shown" "$(shown xeyes && echo yes)" yes
csd_live 1
check "2x, the client-side windows across the change: no invalid window geometry" "$(warnings)" 0
env -u WAYLAND_DISPLAY xlogo -title xlogo2 -geometry 420x380+200+240 >/dev/null 2>&1 & PIDS="$PIDS $!"
shown xlogo2; sleep 2
L2=$(xid xlogo2)
check "2x map: xlogo2 is decorated (no side margin, header $FH logical)" "$(frame_of xlogo2 $L2)" "$FM,$FH"
check "2x map: xlogo2's win_gravity frame opens at 100,120" "$(xlog $L2 | cut -d, -f1,2) $(desk xlogo2 x y)" \
  "100,$((120 + FH)) 100,120"
check "2x map: no invalid window geometry" "$(warnings)" 0
shot xlogo2 map2x
X resize $L2 600 500; sleep 1.5
check "2x, xlogo2 resizes itself: the frame follows" "$(desk xlogo2 w h)" "$(fsize $L2)"
cmd max xlogo2
check "2x, the desktop maximises xlogo2" "$(desk xlogo2 max)" True
IFS=, read -r dx dy dw dh <<<"$(desk xlogo2 x y w h)"
check "2x maximised: X is the desktop's rectangle less the header on top" "$(xlog $L2)" "$dx,$((dy + FH)),$dw,$((dh - FH))"
check "2x maximised: the extents keep the title bar (X px)" "$(extents $L2)" "0,0,$((FH * 2)),0"
cmd unmax xlogo2
check "2x, restored: the visible frame is back" "$(desk xlogo2 w h)" "$(fsize $L2)"
check "2x, restored: decorated again" "$(frame_of xlogo2 $L2)" "$FM,$FH"
shot xlogo2 restore2x
check "2x resize, maximise/restore: no invalid window geometry" "$(warnings)" 0
csd_tiles
check "2x client-side: no invalid window geometry" "$(warnings)" 0
# a game's mode change on its fullscreen window's output (Xvnc: one RandR output per monitor): the bridge shows it
# on its emulated mode, letterboxed in a monitor-sized surface, and back
if [ "$ENGINE" = xvnc ]; then
  X fullscreen $L2; sleep 2
  check "2x, xlogo2 fullscreen: X is the monitor" "$(xlog $L2)" "0,0,$(desk xlogo2 w h)"
  check "2x, xlogo2 fullscreen: _NET_FRAME_EXTENTS 0,0,0,0" "$(extents $L2)" "0,0,0,0"
  OUTPUT=$(env -u WAYLAND_DISPLAY xrandr | awk '/ connected/{print $1; exit}')
  MODE0=$(env -u WAYLAND_DISPLAY xrandr | awk '/^ .*\*/{print $1; exit}')
  env -u WAYLAND_DISPLAY xrandr --output "$OUTPUT" --mode 1024x768; sleep 2
  check "2x, a mode change under the fullscreen xlogo2: shown on its emulated mode" \
    "$(blog "$OUT/bridge.log" | grep -c "$(printf '%#x' $L2) shown on its emulated mode")" 1
  shot xlogo2 mode2x 100
  X unfullscreen $L2; sleep 2
  check "2x, unfullscreen: it left its emulated mode" "$(blog "$OUT/bridge.log" | grep -c "$(printf '%#x' $L2) left its emulated mode")" 1
  check "2x, unfullscreen: the mode is back" "$(env -u WAYLAND_DISPLAY xrandr | awk '/^ .*\*/{print $1; exit}')" "$MODE0"
  check "2x emulated mode: no invalid window geometry" "$(warnings)" 0
fi
# --- desktop scale 1 again, under the same bridge
got=$(set_scale 1)
for i in $(seq 100); do [ "$(blog "$OUT/bridge.log" | grep -o 'HiDPI: X space = logical x [0-9]*' | tail -1 | grep -o '[0-9]*$')" = 1 ] && break; sleep 0.1
done; sleep 4
S=1
echo "=== desktop scale $got again: $(st "s['scale']"); bridge: $(blog "$OUT/bridge.log" | grep -o 'HiDPI: X space = logical x [0-9]*' | tail -1)"
csd_live 2
check "1x again: no invalid window geometry" "$(warnings)" 0
# --- windows that limit one direction only, with no other window in the way of a dragged edge, at scale 1 and then 2
pkill -x xlogo; pkill -x xeyes; pkill -f "$HERE/csd_tiles.py client"; sleep 1
one_limit 500 200
got=$(set_scale 2)
for i in $(seq 100); do [ "$(blog "$OUT/bridge.log" | grep -o 'HiDPI: X space = logical x [0-9]*' | tail -1 | grep -o '[0-9]*$')" = 2 ] && break; sleep 0.1
done; sleep 4
S=2
echo "=== desktop scale $got once more: $(st "s['scale']")"
one_limit 500 200 "fixed height" "maximum height, own shadow" "no minimum" "no minimum, own shadow"
check "one limit: no invalid window geometry" "$(warnings)" 0
set_scale 1 >/dev/null; sleep 4; S=1
# --- the bridge's own protocol log
python3 "$HERE/window_geometry_check.py" "$OUT/bridge.log" >"$OUT/geometry_check.txt" 2>&1
sed 's/^/  /' "$OUT/geometry_check.txt" | tail -20
sum=$(tail -1 "$OUT/geometry_check.txt")
check "protocol log: window geometries were sent (one per new surface size at least)" \
  "$(awk '{print ($2 >= 8) ? "yes" : "no"}' <<<"$sum")" yes
check "protocol log: no geometry on a commit without a buffer" "$(awk '{print $8}' <<<"$sum")" 0
check "protocol log: every geometry sent lies within its commit's surface" "$(awk '{print $10}' <<<"$sum")" 0
check "protocol log: every geometry in force lies within each commit's surface" "$(awk '{print $12}' <<<"$sum")" 0
check "protocol log: the popup's window geometries were sent (its map, its map again and its resize)" \
  "$(awk '{print ($14 >= 3) ? "yes" : "no"}' <<<"$sum")" yes
# --- -showscreen at scale 1: a second bridge, the first one gone (its X clients with it)
kill $BPID 2>/dev/null; wait $BPID 2>/dev/null; sleep 2
echo "=== desktop scale $(st "s['scale']"); -showscreen"
WAYLAND_DEBUG=client "$BRIDGE" -verbose -engine "$ENGINE" -display 21 -backend gnome -showwindows -showscreen -nowrap \
  >"$OUT/bridge_screen.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 21 "$OUT/bridge_screen.log"; sleep 2
SCREEN="X display :21 (xwlbridge)"; export DISPLAY=:21
env -u WAYLAND_DISPLAY xlogo -geometry 300x200+100+100 >/dev/null 2>&1 & PIDS="$PIDS $!"
shown "$SCREEN"
composited() { blog "$OUT/bridge_screen.log" | grep -c 'showscreen: compositing .*"xlogo"'; }
for i in $(seq 100); do [ "$(composited)" -gt 0 ] && break; sleep 0.1; done
sleep 2
check "screen: the X screen is shown as one window" "$(blog "$OUT/bridge_screen.log" | grep -c 'showscreen: showing the')" 1
check "screen: xlogo is composited into it" "$([ "$(composited)" -gt 0 ] && echo yes)" yes
FIT=$(blog "$OUT/bridge_screen.log" | grep -o 'showscreen: shown at [0-9]*x[0-9]*' | tail -1 | grep -o '[0-9]*x[0-9]*$')
check "screen: scaled to fit the work area" "$([ -n "$FIT" ] && echo yes)" yes
check "screen: the desktop's frame is the surface the viewport makes" "$(desk "$SCREEN" w h | tr , x)" "$FIT"
check "screen: no invalid window geometry" "$(warnings)" 0
shot "$SCREEN" screen1x 400
python3 "$HERE/window_geometry_check.py" "$OUT/bridge_screen.log" >"$OUT/geometry_check_screen.txt" 2>&1
sed 's/^/  /' "$OUT/geometry_check_screen.txt" | tail -8
sum=$(tail -1 "$OUT/geometry_check_screen.txt")
check "screen protocol log: the window declares no geometry (mutter's default: its surface)" "$(awk '{print $2}' <<<"$sum")" 0
check "screen protocol log: no geometry outside or cut by a commit's surface" \
  "$(awk '{print $8 + $10 + $12}' <<<"$sum")" 0
check "the whole run: no invalid window geometry" "$(warnings)" 0
echo "run_window_geometry.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- shell log (warnings)"; grep 'invalid window geometry' "$OUT/shell.log" | head; echo "--- bridge log (tail)"; grep -v '^\[' "$OUT/bridge.log" | tail -30
  [ -e "$OUT/bridge_screen.log" ] && { echo "--- -showscreen bridge log (tail)"; grep -v '^\[' "$OUT/bridge_screen.log" | tail -15; }; }
[ $FAIL -eq 0 ]
