#!/bin/bash
# A live desktop scale change under shown windows, against GNOME's own Xwayland in the same session: a headless
# gnome-shell (GNOME 49/50, logical layout, so its Xwayland scales natively: X px = logical x S) with
# xwlbridge-windows@xwlbridge and a probe extension that reads every window's surface on each frame the shell
# paints (its buffer: the texture's size; its logical size on the desktop: the shaped texture's size, i.e. the
# viewport destination or buffer / scale) and moves a virtual pointer. The bridge given as $1 runs -showwindows on
# the engine given as $2 (xvnc by default). The same toolkits are opened on GNOME's Xwayland (R, with GNOME's
# gsd-xsettings) and on the bridge's display (B): a plain undecorated X window (xlib), an override-redirect one that
# is its client's only window (or), xterm, GTK 3, Qt 6 and Qt 5
# (scale_probe.py logs each one's X size and its toolkit's own scale). Then the desktop scale changes live, through
# STEPS (default "2 1 1.25 1"), and after each change (live_scale_check.py; F is a window of the same kind opened
# on the bridge at the new scale):
#   - no B window is resized by the change: xlib, or, xterm, Qt 5 and Qt 6 keep their X size (as when the bridge starts
#     at that scale with the window up; Qt 6 takes the new device pixel ratio in its old X size, so it is shown at
#     half F's logical size after 1 -> 2), and GTK 3, which follows XSETTINGS' scale, resizes itself to F's X size;
#     every B window has R's toolkit scale;
#   - its buffer is its X size plus the frame of F, and its logical size on the desktop is the buffer / S
#     (pixel-exact at the new S): F's when the X sizes are the same, as is its frame's (of GTK 3 with its own title bar
#     the window without the shadow it draws), and R's for xlib and or; R's other X and logical sizes
#     are printed, not checked (mutter 50.1 resizes the X windows it frames, docs/hidpi.md);
#   - it reached the new S within one frame of R's surfaces (the frames the shell painted after its monitors
#     changed);
#   - where S changes, its X window went only where the desktop had it in the new layout, at the new S;
#   - the desktop's pointer on each B window's content is in that X window on the engine display, at the X point it
#     maps to, and the desktop picks the bridge's header at its right end (the close button);
# and at the end a framed window widened by another X client takes input across its whole header, there is no
# protocol error, and the window sync is on.
# Run it in a container or VM with gnome-shell, gsd-xsettings, the engine, xterm, xdotool, python3 with python-xlib,
# dbus, GTK 3 (gi), PyQt6 and PyQt5, never inside your own desktop session (it refuses to run where a gnome-shell
# already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_live_scale.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there; START=s is the scale the session starts at (1); STEPS="..." the live changes;
# KINDS="xlib gtk3" some toolkits only; HOLD=s waits that long more after each change; FRESH=0 opens no fresh
# windows (their checks are then skipped). Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_live_scale.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_live_scale.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3 xterm xdotool; do
  command -v $t >/dev/null || { echo "run_live_scale.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_live_scale.sh: python3 needs python-xlib and dbus" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_live_scale.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_live_scale.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
START=${START:-1}; STEPS=${STEPS:-2 1 1.25 1}; KINDS=${KINDS:-xlib or xterm gtk3 gtk3csd qt6 qt5}; export KINDS
PIDS=""; trap 'touch "$OUT"/stop.* "$OUT/stop.xwatch" 2>/dev/null; sleep 0.5; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Clutter from 'gi://Clutter';
import Meta from 'gi://Meta';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
// A window's surface as the desktop shows it: the buffer (texture pixels) and its logical size (the shaped
// texture's size: the viewport destination, or buffer / buffer scale).
function surface(a) {
    const w = a.meta_window, f = w.get_frame_rect(), st = a.get_texture();
    let buf = null, dst = null;
    if (st) {
        const t = st.get_texture();
        if (t)
            buf = [t.get_width(), t.get_height()];
        const [, dw, dh] = st.get_preferred_size();
        dst = [Math.round(dw), Math.round(dh)];
    }
    return {title: w.get_title(), x11: w.get_client_type() === Meta.WindowClientType.X11,
        frame: [f.x, f.y, f.width, f.height], buf, dst};
}
export default class Probe extends Extension {
    enable() {
        const seat = Clutter.get_default_backend().get_default_seat();
        this._vp = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        // the frames painted since the monitors last changed, and what each tracked surface was at each
        this._timeline = [];
        this._paint = 0;
        this._t0 = 0;
        this._last = new Map();
        // every position the desktop gives a probe window, also one it holds for less than a frame (mutter can move
        // a window twice before it paints: its place in the new layout, then its constraints)
        this._watched = new Set();
        // (monitors-changing comes before mutter moves the windows for the new layout, monitors-changed after)
        global.backend.get_monitor_manager().connectObject('monitors-changing', () => {
            this._paint = 0;
            this._t0 = GLib.get_monotonic_time();
            this._timeline.push({event: 'monitors'});
        }, 'monitors-changed', () => {
            this._timeline.push({event: 'monitors-changed', scale: global.display.get_monitor_scale(0)});
        }, this);
        global.stage.connectObject('after-paint', () => {
            this._paint++;
            for (const a of global.get_window_actors()) {
                const s = surface(a);
                if (!s.title || !s.title.startsWith('ls-'))
                    continue;
                const key = JSON.stringify([s.buf, s.dst, s.frame]);
                if (this._last.get(s.title) === key)
                    continue;
                this._last.set(s.title, key);
                this._timeline.push({paint: this._paint, ms: (GLib.get_monotonic_time() - this._t0) / 1000, ...s});
            }
        }, this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('scaleprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        for (const w of global.get_window_actors().map(a => a.meta_window)) {
            if (this._watched.has(w) || !(w.get_title() ?? '').startsWith('ls-'))
                continue;
            this._watched.add(w);
            w.connectObject('position-changed', () => {
                const f = w.get_frame_rect();
                this._timeline.push({paint: this._paint, ms: (GLib.get_monotonic_time() - this._t0) / 1000,
                    title: w.get_title(), x11: false, frame: [f.x, f.y, f.width, f.height], buf: null, dst: null,
                    src: 'position-changed'});
            }, this);
        }
        const [pt] = global.backend.get_cursor_tracker().get_pointer();
        // the window the desktop shows under its pointer, and the surface of it that takes the pointer there (a
        // surface's input region decides: the bridge's header is a sub-surface of its own)
        let pick = global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, pt.x, pt.y);
        let box = null;
        if (pick) {
            const [x, y] = pick.get_transformed_position(), [w, h] = pick.get_transformed_size();
            box = [x, y, w, h].map(Math.round);
        }
        while (pick && !(pick instanceof Meta.WindowActor))
            pick = pick.get_parent();
        const st = {wins: global.get_window_actors().map(surface), ptr: [pt.x, pt.y],
            pick: pick ? pick.meta_window.get_title() : null, pick_box: box,
            monitor_scale: global.display.get_monitor_scale(0), started: this._started,
            overview: Main.overview.visible};
        GLib.file_set_contents('$OUT/state.json', JSON.stringify(st));
        GLib.file_set_contents('$OUT/timeline.json', JSON.stringify(this._timeline));
        const [, c] = GLib.file_get_contents('$OUT/cmd');
        GLib.unlink('$OUT/cmd');
        const [verb, a, b] = new TextDecoder().decode(c).trim().split(' ');
        if (verb === 'ptr')
            this._vp.notify_absolute_motion(GLib.get_monotonic_time(), +a, +b);
        if (verb === 'raise')
            global.get_window_actors().map(x => x.meta_window).find(w => w.get_title() === a)?.raise();
    }
    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
        global.backend.get_monitor_manager().disconnectObject(this);
        global.stage.disconnectObject(this);
        for (const w of this._watched)
            w.disconnectObject(this);
        this._vp = null;
    }
}
J
rm -f "$OUT/state.json" "$OUT/cmd" "$OUT"/snap.*.json "$OUT"/*.log.jsonl "$OUT/steps.log" "$OUT"/xwatch.*.jsonl
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 0.2; }
st() { python3 -c "import json,sys; s=json.load(open('$OUT/state.json')); print(eval(sys.argv[1]))" "$1" 2>/dev/null; }
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
gnome-shell --headless --wayland --virtual-monitor 1920x1200 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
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
[ "$START" = 1 ] || { set_scale "$START" >/dev/null; sleep 3; }
# GNOME's own Xwayland (mutter starts it with the session here: no systemd user unit) and GNOME's XSETTINGS
# manager on it, as a session has (it follows mutter's X11 scale)
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
for i in $(seq 100); do [ -S /tmp/.X11-unix/X0 ] && break; sleep 0.1; done
GSD=$(ls /usr/libexec/gsd-xsettings /usr/lib/gnome-settings-daemon/gsd-xsettings 2>/dev/null | head -1)
if [ -n "$GSD" ]; then
  env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" "$GSD" >"$OUT/gsd-xsettings.log" 2>&1 & PIDS="$PIDS $!"
fi
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
for i in $(seq 100); do grep -q 'window sync on' "$OUT/bridge.log" && break; sleep 0.1; done
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
check "the shell's startup is over (no cover pane, no overview)" "$(st "s['started'] and not s['overview']")" True
check "GNOME's own Xwayland is up (R)" "$([ -n "$RAUTH" ] && [ -S /tmp/.X11-unix/X0 ] && echo yes)" yes
check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
# $1 R|B (and F: a fresh window on B), $2 kind, $3 suffix of the title
disp() { if [ "$1" = R ]; then echo "DISPLAY=:0 XAUTHORITY=$RAUTH"; else echo "DISPLAY=:20"; fi; }
open_() {
  local who=$1 kind=$2 title=ls-$2-$3 d; d=$(disp "$who")
  local stop=$OUT/stop.$title log=$OUT/$title.log.jsonl
  rm -f "$stop" "$log"
  case $kind in
    xterm) env -u WAYLAND_DISPLAY -u XAUTHORITY $d xterm -T "$title" -geometry 40x10 -e sh -c "while [ ! -e '$stop' ]; do sleep 0.1; done" \
             >"$OUT/$title.out" 2>&1 & ;;
    xlib) env -u WAYLAND_DISPLAY -u XAUTHORITY $d python3 "$HERE/scale_probe.py" xlib "$title" 400 300 "$log" "$stop" >"$OUT/$title.out" 2>&1 & ;;
    or) env -u WAYLAND_DISPLAY -u XAUTHORITY $d python3 "$HERE/scale_probe.py" or "$title" 200 100 "$log" "$stop" >"$OUT/$title.out" 2>&1 & ;;
    gtk3|gtk3csd) env -u WAYLAND_DISPLAY -u XAUTHORITY $d GDK_BACKEND=x11 python3 "$HERE/scale_probe.py" $kind "$title" 300 200 "$log" "$stop" \
            >"$OUT/$title.out" 2>&1 & ;;
    qt6|qt5) env -u WAYLAND_DISPLAY -u XAUTHORITY $d QT_QPA_PLATFORM=xcb python3 "$HERE/scale_probe.py" $kind "$title" 300 200 "$log" "$stop" \
            >"$OUT/$title.out" 2>&1 & ;;
  esac
  PIDS="$PIDS $!"
}
# every window titled ls-* shown (a laid-out surface) and unchanged for 1.5 s: up to $1 tenths of a second
settle() {
  local last="" same=0 now
  for i in $(seq "${1:-100}"); do
    now=$(st "sorted((w['title'], w['buf'], w['dst'], w['frame']) for w in s['wins'] if (w['title'] or '').startswith('ls-'))")
    if [ -n "$now" ] && [ "$now" = "$last" ]; then same=$((same + 1)); [ $same -ge 15 ] && return 0; else same=0; fi
    last=$now; sleep 0.1
  done
  return 1
}
# the X geometry of client window $2 on display $1 (R|B) as "x y w h" (absolute position, size inside the border),
# as xwatch.py last logged it (on R the client, not mutter's frame around it)
xgeom() {
  python3 -c "
import json, sys
g = [json.loads(l)['geom'] for l in open(sys.argv[1]) if json.loads(l)['title'] == sys.argv[2]]
print(*g[-1]) if g else None" "$OUT/xwatch.$1.jsonl" "$2" 2>/dev/null
}
# Where the desktop's pointer on B window $1 lands on the engine display, at S $2, its X geometry being $3..$6:
# points of its content (the logical X size / S at the bottom of the frame the desktop reports, the bridge's header
# above it, or a client's own shadow outside the frame) are tried until the desktop shows that window under the pointer (others may cover parts of it). A JSON
# object: the desktop point, the content's logical origin, the X pointer and the window under it; null if none.
probe_pointer() {
  local t=$1 S=$2 px py cx cy pick
  local pts; pts=$(python3 - "$OUT/state.json" "$t" "$S" "$3" "$4" "$5" "$6" "$OUT/xwatch.B.jsonl" <<'P'
import json, math, sys
s = json.load(open(sys.argv[1]))
t, S = sys.argv[2], int(sys.argv[3])
gx, gy, gw, gh = map(int, sys.argv[4:8])
w = next(w for w in s['wins'] if w['title'] == t)
fx, fy, fw, fh = w['frame']
cw, ch = gw / S, gh / S
m = max((fw - cw) / 2, 0)
cx, cy = fx + m, fy + fh - m - ch
# a client that draws its own shadow: the desktop's frame leaves it out, so its X window begins further out
shadow = [json.loads(line) for line in open(sys.argv[8]) if json.loads(line)['title'] == t][-1]['shadow']
if shadow and fw < cw:
    cx, cy = fx - math.ceil(shadow[0] / S), fy - math.ceil(shadow[2] / S)
for ax, ay in ((.5, .5), (.25, .3), (.75, .3), (.25, .75), (.75, .75), (.5, .15), (.5, .85)):
    print(round(cx + ax * cw), round(cy + ay * ch), round(cx), round(cy))
P
)
  # on top of the others first (raised without the keyboard)
  cmd raise "$t"; sleep 0.3
  while read -r px py cx cy; do
    [ -n "$px" ] || continue
    cmd ptr "$px" "$py"; sleep 0.3
    pick=$(st "s['pick']")
    [ "$pick" = "$t" ] || continue
    # the bridge's own master pointer (the core pointer is not the one it moves)
    local X Y under
    read -r X Y under < <(env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/xipointer.py" \
      'xwlbridge-reverse pointer' 2>/dev/null)
    echo "{\"desk\": [$px, $py], \"content\": [$cx, $cy], \"at\": [${X:-null}, ${Y:-null}], \"under\": \"$under\"}"
    return
  done <<<"$pts"
  echo null
}
# The surface the desktop picks at the right end of B window $1's header (where the close button is), with the
# window raised: a JSON object with the window's frame rectangle, the point, the window under it and the picked
# surface's box (the header's: its whole width takes input; the window's whole surface below it: the header's input
# region ends short of its right end); null when the window is not shown.
header_pick() {
  local t=$1 pt
  pt=$(st "next(' '.join(str(round(v)) for v in (w['frame'][0] + w['frame'][2] - 8, w['frame'][1] + 20)) for w in s['wins'] if w['title'] == '$t')")
  [ -n "$pt" ] || { echo null; return; }
  cmd raise "$t"; sleep 0.3
  # shellcheck disable=SC2086 # pt is "x y"
  cmd ptr $pt; sleep 0.4
  st "__import__('json').dumps({'frame': next(w['frame'] for w in s['wins'] if w['title'] == '$t'), 'at': s['ptr'], 'pick': s['pick'], 'box': s['pick_box']})"
}
# a snapshot: the desktop's surfaces, the X geometry and toolkit scale of every probe, the bridge's S, and where
# the desktop's pointer on each B window lands on the engine display
snap() {
  local name=$1 f=$OUT/snap.$1.json
  local S; S=$(grep -o 'HiDPI: X space = logical x [0-9]*' "$OUT/bridge.log" | tail -1 | grep -o '[0-9]*$'); S=${S:-1}
  cp "$OUT/state.json" "$OUT/state.$name.json"
  {
    echo "{\"name\": \"$name\", \"scale\": $(st "s['monitor_scale']"), \"S\": $S, \"x\": {"
    local sep=""
    for t in $(st "' '.join(w['title'] for w in s['wins'] if (w['title'] or '').startswith('ls-'))"); do
      local who=B; [[ $t == *-R || $t == *-RF* ]] && who=R
      local g; g=$(xgeom $who "$t")
      local tk; tk=$(tail -1 "$OUT/$t.log.jsonl" 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["scale"])' 2>/dev/null || echo null)
      local p="null" hp="null"
      if [ "$who" = B ] && [ -n "$g" ]; then
        # shellcheck disable=SC2086 # g is "x y w h"
        p=$(probe_pointer "$t" "$S" $g)
        # the bridge's header (xterm, GTK 3, Qt 5 and Qt 6 are framed)
        case $t in ls-xterm-B|ls-gtk3-B|ls-qt5-B|ls-qt6-B) hp=$(header_pick "$t") ;; esac
      fi
      echo "$sep\"$t\": {\"geom\": \"$g\", \"toolkit_scale\": $tk, \"pointer\": $p, \"header\": $hp}"; sep=","
    done
    echo "}, \"surfaces\": $(python3 -c "import json; print(json.dumps([w for w in json.load(open('$OUT/state.json'))['wins'] if (w['title'] or '').startswith('ls-')]))")}"
  } >"$f"
  cmd ptr 5 5
}
# the X geometry of every probe on both displays, as it changes (xwatch.py)
env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" python3 "$HERE/xwatch.py" ls- "$OUT/xwatch.R.jsonl" "$OUT/stop.xwatch" & PIDS="$PIDS $!"
env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/xwatch.py" ls- "$OUT/xwatch.B.jsonl" "$OUT/stop.xwatch" & PIDS="$PIDS $!"
for k in $KINDS; do open_ R $k R; open_ B $k B; done
settle 200 || echo "  (the windows did not settle)"
snap start-$START
cp "$OUT/timeline.json" "$OUT/timeline.start.json" 2>/dev/null
n=0
for s in $STEPS; do
  n=$((n + 1))
  # (the monotonic clock xwatch.py logs with)
  echo "--- $(python3 -c 'import time; print(time.monotonic())') scale $s" >>"$OUT/steps.log"
  got=$(set_scale "$s"); sleep 0.5
  settle 100 || echo "  (the windows did not settle after scale $s)"
  sleep "${HOLD:-0}"
  cp "$OUT/timeline.json" "$OUT/timeline.$n-$s.json"
  if [ "${FRESH:-1}" = 0 ]; then snap $n-$s; continue; fi
  # fresh windows at this scale on both displays: what the bridge shows when a window opens at it
  for k in $KINDS; do open_ R $k RF$n; open_ B $k F$n; done
  settle 200 || echo "  (the fresh windows did not settle at scale $s)"
  snap $n-$s
  echo "=== scale $got: $(grep -o 'HiDPI: X space = logical x [0-9]*' "$OUT/bridge.log" | tail -1)"
  for k in $KINDS; do touch "$OUT/stop.ls-$k-RF$n" "$OUT/stop.ls-$k-F$n"; done
  for i in $(seq 50); do [ -z "$(st "[w for w in s['wins'] if (w['title'] or '').endswith('F$n')]" | tr -d '[]')" ] && break; sleep 0.1; done
done
# a framed window that grows (another X client resizes it here, as xdotool or the app itself may): its header takes
# input across its new width, the close button at its right end included
if [[ " $KINDS " == *" xterm "* ]] && read -r _ _ gw gh < <(xgeom B ls-xterm-B) && [ -n "${gh:-}" ]; then
  env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 xdotool search --name '^ls-xterm-B$' windowsize %@ $((gw + 300)) "$gh"
  settle 100 || echo "  (the widened xterm did not settle)"
  hp=$(header_pick ls-xterm-B); echo "     xterm widened by 300 X px: $hp"
  check "a framed window that grew takes input across its header (picked at its right end)" "$(python3 -c "
import json, sys
h = json.loads(sys.argv[1])
print(h is not None and h['pick'] == 'ls-xterm-B' and h['box'] is not None and h['box'][3] < h['frame'][3]
      and h['box'][2] >= h['frame'][2] - 1)" "$hp")" True
  cmd ptr 5 5
fi
python3 "$HERE/live_scale_check.py" "$OUT" $START $STEPS >"$OUT/check.txt" 2>&1; sed 's/^/  /' "$OUT/check.txt"
PASS=$((PASS + $(grep -c '^ok' "$OUT/check.txt"))); FAIL=$((FAIL + $(grep -c '^FAIL' "$OUT/check.txt")))
check "no protocol error or lost connection in the bridge's log" \
  "$(grep -c -i -E 'protocol error|Broken pipe|connection (lost|closed|reset)|wayland.*error' "$OUT/bridge.log")" 0
check "no invalid buffer size in the shell's log" "$(grep -c -i 'invalid_size\|not an integer multiple' "$OUT/shell.log")" 0
check "the window sync is on after the last change" \
  "$(grep -o -E 'window sync (on|off)' "$OUT/bridge.log" | tail -1)" "window sync on"
echo "run_live_scale.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
