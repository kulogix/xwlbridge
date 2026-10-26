#!/bin/bash
# X cursors of shown windows at HiDPI, against GNOME's own Xwayland in the same session: a headless gnome-shell
# (GNOME 49/50, logical layout, so its Xwayland uses the native X11 scaling) with xwlbridge-windows@xwlbridge and a
# probe extension that reads mutter's cursor tracker (the sprite texture, its hotspot and scale: the cursor the screen
# and ScreenCast's cursor metadata are made from), moves a virtual pointer and dumps the sprite as PNG. The bridge
# given as $1 runs -showwindows on the engine given as $2 (xvnc by default). For each desktop scale (1, 2, 1.25) and
# each cursor (ARGB images with even and odd sizes and hotspots, themed Adwaita cursors at XCURSOR_SIZE 24 x S),
# cursor_probe.py opens the same window with the same cursor on GNOME's Xwayland (R) and on the bridge's display (B);
# the pointer goes to the window and the two sprites are compared (cursor_compare.py): drawn identically (same pixels
# at the same place, same scale), and the sprite identical (texture, hotspot, scale) where no padding is needed.
# Finally the scale changes under a hovered window whose X cursor does not change. Run it in a container or VM with
# gnome-shell, the engine, python3 with PIL and dbus, and libXcursor, never inside your own desktop session (it
# refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_cursor_hidpi.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs and sprites there; SCALES="2" runs one scale, CASES="even-48 hover" some cases only;
# WLDEBUG=1 runs the shell with WAYLAND_DEBUG=server. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_cursor_hidpi.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_cursor_hidpi.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_cursor_hidpi.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import PIL, dbus' 2>/dev/null || { echo "run_cursor_hidpi.sh: python3 needs PIL and dbus" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_cursor_hidpi.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_cursor_hidpi.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
SCALES=${SCALES:-1 2 1.25}
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Clutter from 'gi://Clutter';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
export default class Probe extends Extension {
    enable() {
        const seat = Clutter.get_default_backend().get_default_seat();
        this._vp = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._tracker = global.backend.get_cursor_tracker();
        // until the startup animation is over, a cover pane takes every event
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('cursorprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        // the pointer must reach the windows themselves, not the overview's clones
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const t = this._tracker;
        const tex = t.get_sprite();
        const [hx, hy] = t.get_hot();
        const [pt] = t.get_pointer();
        const wins = global.get_window_actors().map(a => a.meta_window).map(w => {
            const r = w.get_frame_rect();
            return {title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height};
        });
        const cursor = tex ? {w: tex.get_width(), h: tex.get_height(), hx, hy, scale: t.get_scale()} : null;
        const st = {wins, ptr: [pt.x, pt.y], monitor_scale: global.display.get_monitor_scale(0), cursor,
            started: this._started, overview: Main.overview.visible, modal: Main.modalCount,
            pick: this._chain(global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, pt.x, pt.y))};
        GLib.file_set_contents('$OUT/state.json', JSON.stringify(st));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [verb, a, b] = new TextDecoder().decode(c).trim().split(' ');
        if (verb === 'ptr')
            this._vp.notify_absolute_motion(GLib.get_monotonic_time(), +a, +b);
        if (verb === 'dump' && tex) {
            const stream = Gio.File.new_for_path(a).replace(null, false, Gio.FileCreateFlags.NONE, null);
            Shell.Screenshot.composite_to_stream(tex, 0, 0, -1, -1, 1.0, null, 0, 0, 1.0, stream, (o, res) => {
                try { Shell.Screenshot.composite_to_stream_finish(res); } catch (e) { log('cursorprobe: dump ' + e); }
                stream.close(null);
                GLib.file_set_contents(a + '.json', JSON.stringify(cursor));
            });
        }
    }
    _chain(a) {
        const out = [];
        for (; a; a = a.get_parent())
            out.push(\`\${a.constructor.name}:\${a.name ?? ''}:\${a.width}x\${a.height}\`);
        return out.join(' < ');
    }
    disable() { GLib.source_remove(this._id); Main.layoutManager.disconnectObject(this); this._vp = null; }
}
J
# the probe's commands and state
rm -f "$OUT/state.json" "$OUT/cmd"
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 0.2; }
st() { python3 -c "import json,sys; s=json.load(open('$OUT/state.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# (mutter 50 has the logical layout by default: GNOME's Xwayland then scales natively, X px = logical x S; 49
# needs the scale-monitor-framebuffer experimental feature, which 50 no longer knows)
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
env ${WLDEBUG:+WAYLAND_DEBUG=server} gnome-shell --headless --wayland --virtual-monitor 1920x1200 >"$OUT/shell.log" 2>&1 &
PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
# GNOME's own Xwayland (mutter starts it with the session here: no systemd user unit)
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
# the frame rect of the window titled $1 as "x y w h" (logical)
win() { st "' '.join(str(w[k]) for w in s['wins'] if w['title']=='$1' for k in ('x','y','w','h'))"; }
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
# one side: $1 R|B, $2 cursor spec, $3 S, $4 the sprite's file
side() {
  local who=$1 spec=$2 s=$3 png=$4 stop=$OUT/stop.$RANDOM title=cur-$1 disp
  # R: GNOME's Xwayland wants mutter's cookie; B: the engine display
  if [ "$who" = R ]; then disp=(DISPLAY=:0 XAUTHORITY=$RAUTH); else disp=(-u XAUTHORITY DISPLAY=:20); fi
  cmd ptr 5 5; sleep 0.3
  env -u WAYLAND_DISPLAY "${disp[@]}" XCURSOR_THEME=Adwaita XCURSOR_SIZE=$((24 * s)) \
    python3 "$HERE/cursor_probe.py" $title $((200 * s)) $((200 * s)) $((400 * s)) $((400 * s)) "$spec" "$stop" \
    >"$OUT/probe.$who.out" 2>&1 & local p=$!
  # shown and laid out (a window the desktop has just mapped can still be 0x0)
  local g=""; for i in $(seq 100); do g=$(win $title); [ -n "$g" ] && [ "${g##* }" != 0 ] && break; sleep 0.1; done
  if [ -z "$g" ]; then echo "  $who: the window never showed"; touch "$stop"; wait $p; return 1; fi
  set -- $g; local cx=$(( $1 + $3 / 2 )) cy=$(( $2 + $4 / 2 ))
  sleep 0.5; cmd ptr $cx $cy; sleep 0.3; cmd ptr $((cx + 1)) $cy; sleep 0.8
  rm -f "$png" "$png.json"; cmd dump "$png"
  for i in $(seq 50); do [ -s "$png.json" ] && break; sleep 0.1; done
  echo "  $who: window at $g, pointer $(st "s['ptr']"), sprite $(cat "$png.json" 2>/dev/null)"
  touch "$stop"; wait $p
  for i in $(seq 50); do [ -z "$(win $title)" ] && break; sleep 0.1; done
}
# $1 desktop scale, $2 name, $3 spec, $4 whether the texture must be identical too (yes/no)
case_() {
  local scale=$1 name=$2 spec=$3 exact=$4 s; s=$(python3 -c "import math; print(math.ceil($1))")
  [ -n "${CASES:-}" ] && [[ " $CASES " != *" $name "* ]] && return 0
  local base=$OUT/sprite.$scale.$name
  echo "--- scale $scale (S = $s): $name ($spec)"
  side R "$spec" $s $base.R.png; side B "$spec" $s $base.B.png
  python3 "$HERE/cursor_compare.py" $base.R.png $base.B.png >$base.cmp 2>&1; sed 's/^/  /' $base.cmp
  check "scale $scale, $name: drawn identically to GNOME's Xwayland" "$(grep -c '^drawn identically: yes' $base.cmp)" 1
  [ "$exact" = yes ] && check "scale $scale, $name: sprite identical (texture, hotspot, scale)" \
    "$(grep -c '^sprite identical: yes' $base.cmp)" 1
}
check "the shell's startup is over (no cover pane, no overview)" "$(st "s['started'] and not s['overview']")" True
check "GNOME's own Xwayland is up (R)" "$([ -n "$RAUTH" ] && [ -S /tmp/.X11-unix/X0 ] && echo yes)" yes
check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
for scale in $SCALES; do
  got=$(set_scale $scale); sleep 4
  echo "=== desktop scale $got: $(st "s['monitor_scale']"); bridge: $(grep -o 'HiDPI: X space = logical x [0-9]*' "$OUT/bridge.log" | tail -1)"
  case_ $scale even-48 image:48x48+10+12 yes
  case_ $scale odd-hotspot-32 image:32x32+15+15 yes
  case_ $scale odd-size-33x17 image:33x17+7+9 $([ "$scale" = 1 ] && echo yes || echo no)
  case_ $scale adwaita-text theme:xterm yes
  case_ $scale adwaita-hand theme:hand2 yes
done
# S changes under a hovered window whose X cursor stays the same (48x48, hotspot 10,12): GNOME's Xwayland cursor is
# rescaled by the desktop (R, for comparison); the bridge must commit its image again at the new buffer scale. One
# fresh window per change. 1 -> 2 is checked on the desktop's sprite (at 1/S, hotspot 10,12, before and after; the
# pointer stays near the window's corner, inside it in X too, as the window's X geometry follows the new S only
# later). 2 -> 1 cannot be: the desktop moves the window before it reports the new scale, the bridge places it in X
# at the old S, and the X pointer leaves it (an open issue of the window sync, see the X6 report); there the bridge's
# own log must show the cursor recommitted at buffer scale 1 at the S change, before any new X cursor.
cur() { st "'%g %d,%d %dx%d' % (s['cursor']['scale'], s['cursor']['hx'], s['cursor']['hy'], s['cursor']['w'], s['cursor']['h'])"; }
# $1 R|B, $2 desktop scale before, $3 after: HOVER gets "before -> after"
hover() {
  local who=$1 from=$2 to=$3 stop=$OUT/stop.hover.$1.$2 disp g p s0 i last=""
  if [ "$who" = R ]; then disp=(DISPLAY=:0 XAUTHORITY=$RAUTH); else disp=(-u XAUTHORITY DISPLAY=:20); fi
  set_scale $from >/dev/null; sleep 4; s0=$from
  env -u WAYLAND_DISPLAY "${disp[@]}" python3 "$HERE/cursor_probe.py" cur-H$who $((200 * s0)) $((200 * s0)) \
    $((400 * s0)) $((400 * s0)) image:48x48+10+12 "$stop" >"$OUT/probe.H$who.$from.out" 2>&1 & p=$!
  # mapped, laid out and still for half a second
  for i in $(seq 100); do g=$(win cur-H$who); [ -n "$g" ] && [ "${g##* }" != 0 ] && [ "$g" = "$last" ] && break
    last=$g; sleep 0.5; done
  set -- $g; cmd ptr $(( $1 + 19 )) $(( $2 + 20 )); sleep 0.3; cmd ptr $(( $1 + 20 )) $(( $2 + 20 )); sleep 1
  HOVER="$(cur) -> "
  set_scale $to >/dev/null; sleep 4
  # a small move inside the window (the desktop picks a cursor's new scale up on motion): no new X cursor
  g=$(win cur-H$who); set -- $g; cmd ptr $(( $1 + 21 )) $(( $2 + 20 )); sleep 1
  HOVER="$HOVER$(cur)"
  echo "  $who ${from}x -> ${to}x: $HOVER (window at $g, pointer $(st "s['ptr']"))"
  touch "$stop"; wait $p
  for i in $(seq 50); do [ -z "$(win cur-H$who)" ] && break; sleep 0.1; done
}
if [ -z "${CASES:-}" ] || [[ " $CASES " == *" hover "* ]]; then
  echo "--- the desktop scale changes under a hovered window, the X cursor stays the same"
  hover R 1 2; hover B 1 2
  check "hover, desktop scale 1 -> 2, same X cursor: B's cursor follows the new scale" "$HOVER" \
    "1 10,12 48x48 -> 0.5 10,12 48x48"
  hover R 2 1; n0=$(wc -l <"$OUT/bridge.log"); hover B 2 1
  check "hover, desktop scale 2 -> 1, same X cursor: B recommits its cursor at buffer scale 1 at the S change" \
    "$(tail -n +$n0 "$OUT/bridge.log" | grep -E 'HiDPI: X space = logical x 1 \(was 2\)|X cursors at buffer scale|the X cursor is' \
      | grep -A1 'HiDPI: X space' | sed -n 2p | grep -o 'X cursors at buffer scale 1 (was 2)')" "X cursors at buffer scale 1 (was 2)"
fi
echo "bridge: $(grep -c 'X cursors at buffer scale' "$OUT/bridge.log") buffer-scale changes; $(grep -o 'X cursors at buffer scale.*' "$OUT/bridge.log" | sort | uniq -c | tr '\n' ';')"
echo "run_cursor_hidpi.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
