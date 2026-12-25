#!/bin/bash
# Maximising on one axis, end to end: a headless gnome-shell (GNOME 50) with
# xwlbridge-windows@xwlbridge and a probe extension, GNOME's own Xwayland (R),
# the bridge on an Xvnc engine without decorations (B, display :20) and a second
# one with its decorations (D, :21), and the same X client (bridge_sync_x.py,
# undecorated on B and R) on each. For each case the _NET_WM_STATE atoms, the
# property's timeline (the distinct MAXIMIZED sets the client saw, each change
# one PropertyNotify) and the geometry must be the same on B and R:
#   a. each pre-map state (MAXIMIZED_VERT, MAXIMIZED_HORZ, both), with a user
#      position and without position hints, its first frame (a 4 ms sampler:
#      the first mapped frame must be the settled one) and an activation after
#      it (LOOPS=N repeats this part N times, for a window that opens at 0,0 only now and then);
#      Then requests in the flush of the map (Wine, Java): REMOVE both of a pre-map maximise, ADD both, ADD one
#      axis, REMOVE a pre-map axis, REMOVE one of two: B's first frame must be the settled one and R's;
#   b. runtime ADD/REMOVE/TOGGLE MAXIMIZED_VERT/HORZ, also on two axes, and ADD and REMOVE back to back;
#   c. GNOME's half tile, emulated (set_maximize_flags(VERTICAL) + half work
#      area) and real (Super+Left through a RemoteDesktop keyboard, mutter's
#      own tiling, from a normal and from a maximised window), and the untile;
#      ADD HORZ on a real left half tile (mutter drops the tile);
#   d. the first restore of a pre-map one-axis window (REMOVE of that axis):
#      R's is degenerate (mutter never saved a rectangle for it: the frame goes
#      0 px on that axis), so B is checked against the client's own rectangle
#      and R's result is printed;
#   e. a maximise request raises the window, as mutter's handler does with
#      raise-on-click;
#   f. decorated (D against R, which mutter decorates): pre-map VERT and HORZ
#      and a runtime ADD HORZ keep the client's own size on the free axis and
#      the work area's on the maximised one; the shell runs as a GNOME session
#      (XDG_CURRENT_DESKTOP=GNOME: mutter's frames load libadwaita, a 37 px
#      title bar, the one the bridge draws), so D's frame rectangles and X
#      sizes are compared with R's exactly;
#   g. the order in which the client hears its state and its size, in every way into and out of a state: maximised, on
#      one axis, tiled, fullscreen, minimised, one after the other; asked for by the desktop, by the client and before
#      the map; without decorations (B) and with them (D). It is R's (a GTK 4 window that
#      has the maximised size and does not know that it is maximised takes it for its own); how far apart the two come
#      is printed;
#   h. a GTK 4 window maximised and restored by the desktop ten times has its size and place from before each time; an
#      idle one too, also tiled left (Super+Left), with the focus and without it; and when it gives itself another size
#      and another shadow at once, it has that size, in its place;
#   i. a window that opens maximised and asked for no place (a plain one, a GTK 4 one) goes at its first restore where
#      mutter puts it on R.
#   j. a GTK 4 window maximised and restored by double clicks on its own title bar, let go 5, 30, 60 or 120 ms after the
#      second press (HOLD_MS; CLICKS=N of each, default 8), or, 16 times, after the window heard its new state and before
#      its next frame: the work area each time it is maximised, its size and place from before each time
#      it is restored, on the desktop and in X; and it stays in its place when it gives itself another size after a
#      restore while the button is still down, or asks for its size again at the place it had before the restore.
# The probe reports the desktop's frame, maximized_horizontally/vertically and
# the stacking order.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_max_axes.sh /xwlbridge
#
# OUT=dir keeps the logs there; LOOPS=N (default 1) repeats part a; ONLY=abcdefghij runs only those parts (c needs b).
# Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_max_axes.sh /path/to/xwlbridge}
LOOPS=${LOOPS:-1}
ONLY=${ONLY:-abcdefghij}
part() { case $ONLY in *$1*) return 0 ;; esac; return 1; }
for t in gnome-shell Xvnc python3; do
  command -v $t >/dev/null || { echo "run_max_axes.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_max_axes.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_max_axes.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_max_axes.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
export default class Probe extends Extension {
    enable() {
        // (part j's: there from the start, or no click of it reaches an X window, button_inject.py)
        this._ptr = global.stage.context.get_backend().get_default_seat()
            .create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        // until the startup animation is over, a cover pane takes the pointer; closing the overview earlier kept it there
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        // firstframe.json: each window's first mapped sample (every 4 ms), the first frame mutter puts on the
        // desktop. A sample before the map (frame 0x0) and an unmapped window are skipped, so a normal-sized
        // frame painted before a one-axis configure is caught. The first frame's size must be the settled size.
        // Each sample is stamped (t, GLib.get_monotonic_time(), CLOCK_MONOTONIC in us, the client's map line's
        // clock), and __mapped stamps the first sample a window was mapped at all (any size: a degenerate 0 px
        // frame on R too).
        this._firstFrames = {};
        this._mapped = {};
        this._firstId = GLib.timeout_add(GLib.PRIORITY_HIGH, 4, () => {
            try {
                let changed = false;
                const now = GLib.get_monotonic_time();
                for (const w of global.get_window_actors().map(a => a.meta_window)) {
                    const title = w.get_title();
                    if (!w.mapped || !title || this._firstFrames[title])
                        continue;
                    if (this._mapped[title] === undefined) {
                        this._mapped[title] = now;
                        changed = true;
                    }
                    const r = w.get_frame_rect();
                    if (r.width <= 0 || r.height <= 0)
                        continue;
                    this._firstFrames[title] = {frame: [r.x, r.y, r.width, r.height],
                        max: w.is_maximized(), mh: w.maximized_horizontally, mv: w.maximized_vertically, t: now};
                    changed = true;
                }
                if (changed)
                    GLib.file_set_contents('$OUT/firstframe.json',
                        JSON.stringify(Object.assign({__mapped: this._mapped}, this._firstFrames)));
            } catch (e) { /* not ready */ }
            return GLib.SOURCE_CONTINUE;
        });
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            try {
                if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
                    Main.overview.hide();
            } catch (e) {}
            try {
                const wins = global.get_window_actors().map(a => a.meta_window);
                const data = {};
                for (const w of wins) {
                    const r = w.get_frame_rect();
                    data[w.get_title()] = {frame: [r.x, r.y, r.width, r.height],
                        max: w.is_maximized(), mh: w.maximized_horizontally, mv: w.maximized_vertically};
                }
                data['__stack'] = global.display.sort_windows_by_stacking(wins).map(w => w.get_title());
                // what a keybinding acts on: the focus window, and the shell's action mode (1: NORMAL)
                const f = global.display.focus_window;
                data['__focus'] = {title: f ? f.get_title() : null, mode: Main.actionMode,
                    overview: Main.overview.visible, modal: Main.modalCount, started: this._started};
                GLib.file_set_contents('$OUT/desk.json', JSON.stringify(data));
            } catch (e) { /* not ready */ }
            try {
                const [, c] = GLib.file_get_contents('$OUT/cmd');
                GLib.unlink('$OUT/cmd');
                const [verb, title, hold] = new TextDecoder().decode(c).trim().split(' ');
                // a headless shell can stay in action mode NONE (its startup never completes; measured: mode 0,
                // no modal, after part a), which filters every keybinding: a modal pushed and popped leaves
                // NORMAL, as a real session is (main.js popModal)
                if (verb === 'normalmode' && Main.actionMode === Shell.ActionMode.NONE && Main.modalCount === 0)
                    Main.popModal(Main.pushModal(global.stage));
                const w = global.get_window_actors().map(a => a.meta_window).find(x => x.get_title() === title);
                if (w && verb === 'halfleft') {
                    const a = w.get_work_area_current_monitor();
                    w.set_maximize_flags(Meta.MaximizeFlags.VERTICAL);
                    w.move_resize_frame(true, a.x, a.y, Math.floor(a.width / 2), a.height);
                }
                if (w && verb === 'halfright') {
                    const a = w.get_work_area_current_monitor();
                    w.set_maximize_flags(Meta.MaximizeFlags.VERTICAL);
                    w.move_resize_frame(true, a.x + Math.floor(a.width / 2), a.y, Math.ceil(a.width / 2), a.height);
                }
                if (w && verb === 'normal') {
                    w.unmaximize();
                    w.move_resize_frame(true, 80, 80, 220, 140);
                }
                const H = Meta.MaximizeFlags.HORIZONTAL, V = Meta.MaximizeFlags.VERTICAL;
                const act = {maximize: () => w.maximize(), unmaximize: () => w.unmaximize(),
                    maxvert: () => w.set_maximize_flags(V), unmaxvert: () => w.set_unmaximize_flags(V),
                    maxhorz: () => w.set_maximize_flags(H), unmaxhorz: () => w.set_unmaximize_flags(H),
                    fullscreen: () => w.make_fullscreen(), unfullscreen: () => w.unmake_fullscreen(),
                    minimize: () => w.minimize(), unminimize: () => w.unminimize()}[verb];
                if (w && act)
                    act();
                if (w && verb === 'activate')
                    w.activate(global.get_current_time());
                if (w && verb === 'dblclick')
                    this._dblclick(w, hold);
            } catch (e) { /* no cmd */ }
            return GLib.SOURCE_CONTINUE;
        });
    }
    // the user's double click on the title bar that a window draws itself. The second press is let go hold ms later, or,
    // for "heard", when the window's client has written $OUT/heard (gtk4_max_probe.py, heard=FILE)
    // (the pointer comes from the top bar: one that rests where a window opens is another matter)
    _dblclick(w, hold) {
        const r = w.get_frame_rect(), {PRESSED, RELEASED} = Clutter.ButtonState;
        const at = (x, y) => this._ptr.notify_absolute_motion(GLib.get_monotonic_time(), x, y);
        const button = state => this._ptr.notify_button(GLib.get_monotonic_time(), Clutter.BUTTON_PRIMARY, state);
        const done = () => { button(RELEASED); GLib.file_set_contents('$OUT/dblclick.done', ''); };
        const steps = [[60, () => at(300, 5)], [60, () => at(r.x + 90, r.y + 18)], [60, () => at(r.x + 100, r.y + 18)],
            [150, () => button(PRESSED)], [30, () => button(RELEASED)], [80, () => button(PRESSED)]];
        if (hold !== 'heard')
            steps.push([+hold, done]);
        const next = () => {
            const step = steps.shift();
            if (step) {
                GLib.timeout_add(GLib.PRIORITY_HIGH, step[0], () => { step[1](); next(); return GLib.SOURCE_REMOVE; });
                return;
            }
            let ms = 0;
            if (hold === 'heard')
                GLib.timeout_add(GLib.PRIORITY_HIGH, 2, () => {
                    if ((ms += 2) < 1000 && !GLib.file_test('$OUT/heard', GLib.FileTest.EXISTS))
                        return GLib.SOURCE_CONTINUE;
                    done();
                    return GLib.SOURCE_REMOVE;
                });
        };
        next();
    }
    disable() {
        GLib.source_remove(this._id);
        GLib.source_remove(this._firstId);
        Main.layoutManager.disconnectObject(this);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# (the pointer's first move is out of the corner: it opened the overview)
gsettings set org.gnome.desktop.interface enable-hot-corners false
x_listening >"$OUT/x11.before"
# a GNOME session's shell: mutter's X11 frames load libadwaita (src/frames/main.c), as on the user's desktop
XDG_CURRENT_DESKTOP=GNOME gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# the shell's startup is over and its overview closed
for i in $(seq 300); do
  python3 -c "import json, sys; f = json.load(open('$OUT/desk.json'))['__focus']; sys.exit(not f['started'] or f['overview'])" \
    2>/dev/null && break
  sleep 0.1
done
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
"$BRIDGE" -verbose -engine xvnc -display 20 -backend gnome -showwindows -nowrap -nodecorations >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
"$BRIDGE" -verbose -engine xvnc -display 21 -backend gnome -showwindows -nowrap >"$OUT/bridge21.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20; bridge_up 21 "$OUT/bridge21.log"; sleep 2
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); reference X display: ${RX:-none}"
if [ -z "$RX" ] || [ -z "$RXAUTH" ]; then echo "run_max_axes.sh: GNOME's own Xwayland did not appear" >&2; exit 2; fi
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1: $2"; else FAIL=$((FAIL+1)); echo "FAIL $1: B [$2], R [$3]"; fi; }
X() { env -u WAYLAND_DISPLAY DISPLAY=$1 XAUTHORITY=${2:-} python3 "$HERE/bridge_sync_x.py" "${@:3}"; }
# the maximised atoms only, in the property's order
prop() { X "$1" "$2" netstate "$3" 2>/dev/null | tr ' ' '\n' | grep MAXIMIZED | tr '\n' ' ' | sed 's/ $//'; }
geo() { X "$1" "$2" geom "$3" 2>/dev/null; }
json() { python3 - "$1" "$2" <<'P'
import json, sys
try: d = json.load(open(sys.argv[1]))
except Exception: d = {}
r = d.get(sys.argv[2], {})
print('%d,%d %dx%d mh=%s mv=%s' % (*r.get('frame', [0, 0, 0, 0]), r.get('mh'), r.get('mv')))
P
}
desk() { json "$OUT/desk.json" "$1"; }
# ms from the client's map (its `map` line: CLOCK_MONOTONIC us) of window $1 (client output $OUT/$2) to the probe's
# first mapped sample with a size (firstframe.json's t, GLib.get_monotonic_time(), the same clock); with $3 = mapped,
# to the first sample it was mapped at all (any size: R's degenerate 220x0 window); none without a sample
ffms() { python3 - "$OUT/firstframe.json" "$1" "$OUT/$2" "${3:-}" <<'P'
import json, sys
try: d = json.load(open(sys.argv[1]))
except Exception: d = {}
try: m = [int(l.split()[1]) for l in open(sys.argv[3], errors='replace') if l.startswith('map ')]
except Exception: m = []
t = d.get('__mapped', {}).get(sys.argv[2]) if sys.argv[4] == 'mapped' else d.get(sys.argv[2], {}).get('t')
print('%d' % round((t - m[0]) / 1000) if m and t else 'none')
P
}
# how many bridge.log lines of window $1 (by title) contain $2: from its 'showing XID "TITLE"' line to that XID's next
# 'went away' (the bridge gives one window after another the same XID); 'not shown' when it was not shown
winlines() { python3 - "$OUT/bridge.log" "$1" "$2" <<'P'
import sys
x, n = None, 0
for l in open(sys.argv[1], errors='replace'):
    if x is None:
        if '-showwindows: showing ' in l and ' "%s" ' % sys.argv[2] in l:
            x = l.split('-showwindows: showing ', 1)[1].split()[0]
        continue
    if '-showwindows: %s went away' % x in l:
        break
    if sys.argv[3].replace('XID', x) in l:
        n += 1
print(n if x else 'not shown')
P
}
firstframe() { json "$OUT/firstframe.json" "$1"; }
ffsize() { firstframe "$1" | sed 's/^[^ ]* //; s/ mh=.*//'; }
desksize() { desk "$1" | sed 's/^[^ ]* //; s/ mh=.*//'; }
# 1 when the desktop stacks window $1 above window $2
above() { python3 - "$OUT/desk.json" "$1" "$2" <<'P'
import json, sys
try: s = json.load(open(sys.argv[1])).get('__stack', [])
except Exception: s = []
a, b = sys.argv[2], sys.argv[3]
print(1 if a in s and b in s and s.index(a) > s.index(b) else 0)
P
}
# The _NET_WM_STATE timeline a watching client saw (its `state` lines; with $2, the last one before that many
# lines, the state a step starts from, and every one after it): the distinct sets of MAXIMIZED atoms in order,
# consecutive repeats dropped ('-' for none). A transient [] or a lost axis shows.
timeline() { python3 - "$1" "${2:-0}" <<'P'
import sys
lines = [l for l in open(sys.argv[1], errors='replace') if l.startswith('state ')][max(int(sys.argv[2]) - 1, 0):]
out = []
for l in lines:
    s = '+'.join(sorted(a.replace('_NET_WM_STATE_MAXIMIZED_', '') for a in l.split() if 'MAXIMIZED' in a)) or '-'
    if not out or out[-1] != s:
        out.append(s)
print(' '.join(out))
P
}
nstate() { grep -c '^state ' "$1" 2>/dev/null || true; }
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; for i in $(seq 40); do [ -e "$OUT/cmd" ] || break; sleep 0.025; done; }
LAST=""
spawn() { # $1 display, $2 auth, $3 log, then the bridge_sync_x.py command (the client itself is $!, so a kill ends it)
  local d=$1 a=$2 out=$3; shift 3
  env -u WAYLAND_DISPLAY DISPLAY="$d" XAUTHORITY="$a" python3 "$HERE/bridge_sync_x.py" "$@" >"$out" 2>&1 &
  PIDS="$PIDS $!"; LAST="$LAST $!"
}
sid() { local i; for i in $(seq 100); do local id; id=$(head -1 "$1" 2>/dev/null); [ -n "${id:-}" ] && { echo "$id"; return; }; sleep 0.1; done; echo ""; }
pair() { # $1 label, $2 B title, $3 R title: compare state and geometry
  local label=$1 bt=$2 rt=$3
  local b r
  b=$(sid "$OUT/$bt.id"); r=$(sid "$OUT/$rt.id")
  if [ -z "$b" ] || [ -z "$r" ]; then FAIL=$((FAIL+1)); echo "FAIL $label: did not map (B [$b] R [$r])"; return; fi
  check "$label: _NET_WM_STATE" "$(prop :20 "" "$b")" "$(prop "$RX" "$RXAUTH" "$r")"
  check "$label: X geometry" "$(geo :20 "" "$b")" "$(geo "$RX" "$RXAUTH" "$r")"
  check "$label: desktop frame and axes" "$(desk "$bt")" "$(desk "$rt")"
}
atoms_of() { case $1 in VERT) echo _NET_WM_STATE_MAXIMIZED_VERT ;; HORZ) echo _NET_WM_STATE_MAXIMIZED_HORZ ;;
  BOTH) echo _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ ;; esac; }
# a. the initial state, set before map: with a user position (USPosition) and without position hints
initial() { # $1 loop, $2 case, $3 hints|nohints
  local c=$2 h=$3 t=i$1$2$3 extra=""
  [ "$h" = nohints ] && extra=nohints
  # firstmap: the client prints its _NET_WM_STATE property timeline as `state` lines
  spawn :20 "" "$OUT/${t}b.id" firstmap "${t}b" 80 80 220 140 $(atoms_of "$c") nodeco $extra
  spawn "$RX" "$RXAUTH" "$OUT/${t}r.id" firstmap "${t}r" 80 80 220 140 $(atoms_of "$c") nodeco $extra
}
initial_check() { # $1 loop, $2 case, $3 hints|nohints
  local c=$2 h=$3 t=i$1$2$3 label="pre-map $2 ($3)"
  [ "$LOOPS" -gt 1 ] && label="$label, loop $1"
  pair "$label" "${t}b" "${t}r"
  echo "$label: first mapped sample B $(firstframe "${t}b"), R $(firstframe "${t}r"); settled B $(desk "${t}b"), R $(desk "${t}r")"
  check "$label: B's first frame is its settled size" "$(ffsize "${t}b")" "$(desksize "${t}b")"
  check "$label: R's first frame is its settled size" "$(ffsize "${t}r")" "$(desksize "${t}r")"
  check "$label: the property's timeline" "$(timeline "$OUT/${t}b.id")" "$(timeline "$OUT/${t}r.id")"
}
part a && for loop in $(seq "$LOOPS"); do
  for c in VERT HORZ BOTH; do
    for h in hints nohints; do initial "$loop" $c $h; done
    sleep 1.5
    for h in hints nohints; do initial_check "$loop" $c $h; done
    # an activation after the first show must not move it either
    for h in hints nohints; do cmd "activate i$loop$c${h}b"; cmd "activate i$loop$c${h}r"; done
    sleep 0.8
    for h in hints nohints; do
      t=i$loop$c$h; label="pre-map $c ($h), activated"; [ "$LOOPS" -gt 1 ] && label="$label, loop $loop"
      pair "$label" "${t}b" "${t}r"
    done
    [ "$LOOPS" -gt 1 ] && { kill $LAST 2>/dev/null; LAST=""; sleep 0.3; }
  done
done
kill $LAST 2>/dev/null; LAST=""
# a (continued), verifier V2: a request in the flush of the map (bridge_sync_x.py `then:`, before the window manager
# can have answered the map): Wine restoring a window it mapped maximised, Java maximising a window it has just shown,
# one axis too, a pre-map axis taken back, one of two. One pair at a time, as an app maps a window (a burst of
# windows delays the extension's D-Bus calls past their windows' first frames). The desktop's first mapped frame must
# be the settled one, and B's the same as R's: `strict` the whole rectangle and the axes; `size` the size and the
# axes, the positions printed (R puts a window restored before its first show at the work area's corner,
# window.c:3486, where B keeps the client's own position, the V26 restore rectangle; and R places an unhinted X
# window at manage, before the request, which no Wayland window can be before its first buffer, constraints.c:581,
# nor after it without its own size painted first: B's free axis is at the work area's edge); `own` where R's
# result is degenerate (mutter's zero saved rectangle: the frame 0 px on the restored axis), B's is checked against
# the client's own rectangle and R's printed.
mapflush() { # $1 title stem, $2 hints|nohints, then the client's atoms (pre-map, and then:ACTION:ATOM[:ATOM2])
  local t=$1 h=$2 extra=""; shift 2
  [ "$h" = nohints ] && extra=nohints
  spawn :20 "" "$OUT/${t}b.id" firstmap "${t}b" 80 80 220 140 "$@" nodeco $extra
  spawn "$RX" "$RXAUTH" "$OUT/${t}r.id" firstmap "${t}r" 80 80 220 140 "$@" nodeco $extra
}
sizeaxes() { sed 's/^[^ ]* //'; }
declare -A FFB FFR
mapflush_one() { # $1 title stem, $2 label, $3 strict|size|own, $4 hints|nohints, then the atoms
  local t=$1 label=$2 mode=$3 h=$4; shift 4
  mapflush "$t" "$h" "$@"
  sleep 1.5
  FFB[$t]=$(ffms "${t}b" "${t}b.id"); FFR[$t]=$(ffms "${t}r" "${t}r.id")
  echo "$label: first mapped sample B $(firstframe "${t}b"), R $(firstframe "${t}r"); settled B $(desk "${t}b"), R $(desk "${t}r"); X B $(geo :20 "" "$(sid "$OUT/${t}b.id")"), R $(geo "$RX" "$RXAUTH" "$(sid "$OUT/${t}r.id")"); timeline B [$(timeline "$OUT/${t}b.id")], R [$(timeline "$OUT/${t}r.id")]; map to first mapped sample B ${FFB[$t]} ms, R ${FFR[$t]} ms (mapped at all: B $(ffms "${t}b" "${t}b.id" mapped) ms, R $(ffms "${t}r" "${t}r.id" mapped) ms)"
  check "$label: B's first frame is its settled one" "$(firstframe "${t}b")" "$(desk "${t}b")"
  check "$label: _NET_WM_STATE" "$(prop :20 "" "$(sid "$OUT/${t}b.id")")" "$(prop "$RX" "$RXAUTH" "$(sid "$OUT/${t}r.id")")"
  case $mode in
    strict|size) check "$label: R's first frame is its settled one" "$(firstframe "${t}r")" "$(desk "${t}r")" ;;
  esac
  case $mode in
    strict)
      check "$label: X geometry" "$(geo :20 "" "$(sid "$OUT/${t}b.id")")" "$(geo "$RX" "$RXAUTH" "$(sid "$OUT/${t}r.id")")"
      check "$label: B's first frame is R's" "$(firstframe "${t}b")" "$(firstframe "${t}r")"
      check "$label: settled, B and R" "$(desk "${t}b")" "$(desk "${t}r")" ;;
    size)
      check "$label: B's first frame's size and axes are R's" "$(firstframe "${t}b" | sizeaxes)" "$(firstframe "${t}r" | sizeaxes)"
      check "$label: settled size and axes, B and R" "$(desk "${t}b" | sizeaxes)" "$(desk "${t}r" | sizeaxes)" ;;
    own)
      check "$label: B is at the client's own rectangle" "$(desk "${t}b")" "80,80 220x140 mh=False mv=False" ;;
  esac
  kill $LAST 2>/dev/null; LAST=""; sleep 0.3
}
V_=_NET_WM_STATE_MAXIMIZED_VERT H_=_NET_WM_STATE_MAXIMIZED_HORZ
if part a; then
  mapflush_one unmaxnow "pre-map both, REMOVE both in the map's flush (Wine)" size hints $V_ $H_ then:0:$V_:$H_
  mapflush_one maxnow "ADD both in the map's flush (Java, Wine)" strict hints then:1:$V_:$H_
  mapflush_one maxnown "ADD both in the map's flush (no position hints)" strict nohints then:1:$V_:$H_
  mapflush_one vnowh "ADD VERT in the map's flush" strict hints then:1:$V_
  mapflush_one vnown "ADD VERT in the map's flush (no position hints)" size nohints then:1:$V_
  mapflush_one hnown "ADD HORZ in the map's flush (no position hints)" size nohints then:1:$H_
  mapflush_one hfromboth "pre-map both, REMOVE HORZ in the map's flush" strict hints $V_ $H_ then:0:$H_
  mapflush_one vbackh "pre-map VERT, REMOVE VERT in the map's flush" own hints $V_ then:0:$V_
  # review item 1: a request before the first frame that takes the axes back holds that frame until the extension
  # has answered it and one Wayland roundtrip more, not to the 500 ms bound: no bound line for the window, the
  # fence's release once, and its first frame as soon as the plain map's-flush cases' (unmaxnow, a separate delay
  # between the bridge's first commit and GNOME's show, is no baseline: printed for its V-task)
  vlabel="pre-map VERT, REMOVE VERT in the map's flush"
  check "$vlabel: no first-frame hold ran to its bound" \
    "$(winlines vbackhb "-showwindows: XID's maximise before its first frame was not configured within")" 0
  check "$vlabel: the hold ended at the extension's answer and a roundtrip" \
    "$(winlines vbackhb "-showwindows: XID's maximise before its first frame: the desktop answered it")" 1
  base=0
  for c in maxnow maxnown vnowh vnown hnown hfromboth; do
    v=${FFB[$c]:-none}; [ "$v" != none ] && [ "$v" -gt "$base" ] && base=$v
  done
  bound=$((base + 50)); [ "$bound" -lt 100 ] && bound=100
  vb=${FFB[vbackh]:-none}
  echo "first-frame times (map to first mapped sample): $vlabel B $vb ms, R ${FFR[vbackh]:-none} ms (R mapped at all: $(ffms vbackhr vbackhr.id mapped) ms); pre-map both, REMOVE both (Wine, V-task) B ${FFB[unmaxnow]:-none} ms, R ${FFR[unmaxnow]:-none} ms; the plain map's-flush cases on B at most $base ms (bound $bound ms)"
  check "$vlabel: B's first frame within the bound (100 ms, or the plain map's-flush cases' + 50 ms)" \
    "$(if [ "$vb" != none ] && [ "$vb" -le "$bound" ]; then echo yes; else echo "no: $vb ms, bound $bound ms"; fi)" yes
fi
kill $LAST 2>/dev/null; LAST=""
# b. runtime client messages, on a normal window that watches its property
if part b; then
spawn :20 "" "$OUT/runb.id" firstmap runb 80 80 220 140 nodeco
spawn "$RX" "$RXAUTH" "$OUT/runr.id" firstmap runr 80 80 220 140 nodeco
sleep 2
B=$(sid "$OUT/runb.id"); R=$(sid "$OUT/runr.id")
timed() { # $1 label, then a command for both: compare state, geometry and the timeline since
  local label=$1 nb nr; shift
  nb=$(nstate "$OUT/runb.id"); nr=$(nstate "$OUT/runr.id")
  "$@"
  sleep 0.8
  pair "$label" runb runr
  check "$label: the property's timeline" "$(timeline "$OUT/runb.id" "$nb")" "$(timeline "$OUT/runr.id" "$nr")"
}
asks() { X :20 "" state "$B" "$@"; X "$RX" "$RXAUTH" state "$R" "$@"; }
desktop() { cmd "$1 runb"; cmd "$1 runr"; }
keys() { cmd "normalmode x"; cmd "activate runb"; sleep 0.3; X_K=$(env -u WAYLAND_DISPLAY python3 "$HERE/rd_keys.py" "$1" 2>&1); sleep 0.6
  cmd "activate runr"; sleep 0.3; env -u WAYLAND_DISPLAY python3 "$HERE/rd_keys.py" "$1" >/dev/null 2>&1; }
timed "runtime ADD VERT" asks 1 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime REMOVE VERT" asks 0 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime ADD HORZ" asks 1 _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime REMOVE HORZ" asks 0 _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime TOGGLE VERT (normal)" asks 2 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime TOGGLE HORZ (VERT on)" asks 2 _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime REMOVE VERT (both on)" asks 0 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime ADD VERT (HORZ on)" asks 1 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime TOGGLE VERT (both on)" asks 2 _NET_WM_STATE_MAXIMIZED_VERT
timed "runtime REMOVE HORZ (HORZ on)" asks 0 _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime ADD both" asks 1 _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime REMOVE HORZ (both on)" asks 0 _NET_WM_STATE_MAXIMIZED_HORZ
timed "runtime REMOVE VERT (VERT on)" asks 0 _NET_WM_STATE_MAXIMIZED_VERT
# verifier V1: ADD both and REMOVE both in one flush. mutter writes the property at each request, so the client sees
# both changes or (reading late) only the last; either way it ends restored and nothing maximised comes after the
# restore (the ADD's transient dropped: `- HORZ+VERT -` and `-` are the same)
flush2() { X :20 "" requests "$B" "$@"; X "$RX" "$RXAUTH" requests "$R" "$@"; }
nb=$(nstate "$OUT/runb.id"); nr=$(nstate "$OUT/runr.id")
flush2 1:$V_:$H_ 0:$V_:$H_
sleep 1.5
pair "runtime ADD both, REMOVE both back to back" runb runr
b2b() { timeline "$@" | sed 's/^- HORZ+VERT -$/-/'; }
check "runtime ADD both, REMOVE both back to back: the property's timeline" "$(b2b "$OUT/runb.id" "$nb")" "$(b2b "$OUT/runr.id" "$nr")"
check "runtime ADD both, REMOVE both back to back: restored, no MAXIMIZED after it" "$(b2b "$OUT/runb.id" "$nb")" "-"
fi
# c. GNOME's half tile, emulated (left, then right) and the untile; then mutter's own tiling (Super+Left)
if part b && part c; then
timed "half tile left" desktop halfleft
check "half tile left: the property is MAXIMIZED_VERT" "$(prop :20 "" "$B")" "_NET_WM_STATE_MAXIMIZED_VERT"
timed "half tile right" desktop halfright
timed "untile" desktop normal
timed "Super+Left" keys 125+105
echo "Super+Left: $X_K; B $(desk runb), R $(desk runr); focus and action mode $(python3 -c "import json; print(json.load(open('$OUT/desk.json')).get('__focus'))" 2>&1)"
check "Super+Left tiles the window on R (mutter's keybinding reached)" "$(desk runr | grep -c 'mv=True')" 1
timed "Super+Left again (untile)" keys 125+105
timed "desktop maximise" desktop maximize
timed "Super+Left from maximised" keys 125+105
check "Super+Left from maximised: MAXIMIZED_VERT only" "$(prop "$RX" "$RXAUTH" "$R")" "_NET_WM_STATE_MAXIMIZED_VERT"
timed "untile again" desktop normal
# mutter's maximise of a window tiled to a side drops the tile and its vertical axis first (window.c:2912-2920):
# ADD HORZ on a left half tile gives HORZ alone, in one change
timed "Super+Left (tile again)" keys 125+105
timed "ADD HORZ on the left half tile" asks 1 _NET_WM_STATE_MAXIMIZED_HORZ
timed "REMOVE HORZ after it" asks 0 _NET_WM_STATE_MAXIMIZED_HORZ
timed "untile at the end" desktop normal
fi
kill $LAST 2>/dev/null; LAST=""
# d. the first restore of a pre-map one-axis window. R: mutter set the axis in the window's config at manage and
# never saved a rectangle (window-props.c:851-853; x11_save_rect runs only from maximize_internal), so its first
# REMOVE goes to the zero saved rectangle on that axis (window.c:3497-3504): the desktop frame becomes 0 px there
# while the X window keeps its size. B restores to the client's own rectangle. The property and its timeline are
# compared; B's geometry is checked against the client's own rectangle, R's printed.
if part d; then
for c in VERT HORZ; do for h in hints nohints; do
  t=r$c$h extra=""; [ $h = nohints ] && extra=nohints
  spawn :20 "" "$OUT/${t}b.id" firstmap "${t}b" 80 80 220 140 $(atoms_of $c) nodeco $extra
  spawn "$RX" "$RXAUTH" "$OUT/${t}r.id" firstmap "${t}r" 80 80 220 140 $(atoms_of $c) nodeco $extra
done; done
sleep 2
for c in VERT HORZ; do for h in hints nohints; do
  t=r$c$h; b=$(sid "$OUT/${t}b.id"); r=$(sid "$OUT/${t}r.id")
  nb=$(nstate "$OUT/${t}b.id"); nr=$(nstate "$OUT/${t}r.id")
  X :20 "" state "$b" 0 $(atoms_of $c); X "$RX" "$RXAUTH" state "$r" 0 $(atoms_of $c)
  sleep 1
  label="pre-map $c ($h), first REMOVE $c"
  check "$label: _NET_WM_STATE" "$(prop :20 "" "$b")" "$(prop "$RX" "$RXAUTH" "$r")"
  check "$label: the property's timeline" "$(timeline "$OUT/${t}b.id" "$nb")" "$(timeline "$OUT/${t}r.id" "$nr")"
  check "$label: B is back at the client's own rectangle" "$(geo :20 "" "$b") $(desk "${t}b")" "80,80,220x140 80,80 220x140 mh=False mv=False"
  echo "$label: R (degenerate, mutter's zero saved rectangle): X $(geo "$RX" "$RXAUTH" "$r"), desktop $(desk "${t}r")"
done; done
fi
kill $LAST 2>/dev/null; LAST=""
# e. a maximise request raises the window (mutter's handler with raise-on-click, GNOME's default)
if part e; then
for s in b r; do
  d=:20 a=""; [ $s = r ] && { d=$RX; a=$RXAUTH; }
  spawn "$d" "$a" "$OUT/lo$s.id" place "lo$s" 80 80 220 140 nodeco; sleep 0.6
  spawn "$d" "$a" "$OUT/hi$s.id" place "hi$s" 120 120 220 140 nodeco; sleep 0.6
done
sleep 1
check "a later window is above (before the request)" "$(above hib lob) $(above hir lor)" "1 1"
X :20 "" state "$(sid "$OUT/lob.id")" 1 _NET_WM_STATE_MAXIMIZED_VERT
X "$RX" "$RXAUTH" state "$(sid "$OUT/lor.id")" 1 _NET_WM_STATE_MAXIMIZED_VERT
sleep 1
check "ADD VERT raises the window" "$(above lob hib)" "$(above lor hir)"
fi
kill $LAST 2>/dev/null; LAST=""
# f. decorated: the bridge's own frame (D, :21) against mutter's on R. The free axis keeps the client's size
# (X content), the maximised one is the work area's (desktop frame)
if part f; then
xsize() { X "$1" "$2" geom "$3" 2>/dev/null | sed 's/^[^,]*,[^,]*,//'; }
deskwh() { desk "$1" | sed 's/^[^ ]* //; s/ mh=.*//'; }
spawn :21 "" "$OUT/dvd.id" firstmap dvd 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT
spawn "$RX" "$RXAUTH" "$OUT/dvr.id" firstmap dvr 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT
spawn :21 "" "$OUT/dhd.id" firstmap dhd 80 80 220 140 _NET_WM_STATE_MAXIMIZED_HORZ
spawn "$RX" "$RXAUTH" "$OUT/dhr.id" firstmap dhr 80 80 220 140 _NET_WM_STATE_MAXIMIZED_HORZ
spawn :21 "" "$OUT/dnd.id" firstmap dnd 80 80 220 140
spawn "$RX" "$RXAUTH" "$OUT/dnr.id" firstmap dnr 80 80 220 140
sleep 2
DV=$(sid "$OUT/dvd.id") RV=$(sid "$OUT/dvr.id") DH=$(sid "$OUT/dhd.id") RH=$(sid "$OUT/dhr.id")
echo "decorated pre-map VERT: D X $(geo :21 "" "$DV") frame $(desk dvd); R X $(geo "$RX" "$RXAUTH" "$RV") frame $(desk dvr)"
echo "decorated pre-map HORZ: D X $(geo :21 "" "$DH") frame $(desk dhd); R X $(geo "$RX" "$RXAUTH" "$RH") frame $(desk dhr)"
check "decorated pre-map VERT: _NET_WM_STATE" "$(prop :21 "" "$DV")" "$(prop "$RX" "$RXAUTH" "$RV")"
check "decorated pre-map VERT: the X width is the client's" "$(xsize :21 "" "$DV" | cut -dx -f1)" "$(xsize "$RX" "$RXAUTH" "$RV" | cut -dx -f1)"
check "decorated pre-map VERT: the frame is the work area's height" "$(deskwh dvd | cut -dx -f2) $(desk dvd | cut -d' ' -f1)" "$(deskwh dvr | cut -dx -f2) $(desk dvr | cut -d' ' -f1)"
check "decorated pre-map HORZ: _NET_WM_STATE" "$(prop :21 "" "$DH")" "$(prop "$RX" "$RXAUTH" "$RH")"
check "decorated pre-map HORZ: the X content is the client's height" "$(xsize :21 "" "$DH" | cut -dx -f2)" "$(xsize "$RX" "$RXAUTH" "$RH" | cut -dx -f2)"
check "decorated pre-map HORZ: the frame is the work area's width" "$(deskwh dhd | cut -dx -f1) $(desk dhd | cut -d' ' -f1)" "$(deskwh dhr | cut -dx -f1) $(desk dhr | cut -d' ' -f1)"
check "decorated pre-map HORZ: the property's timeline" "$(timeline "$OUT/dhd.id")" "$(timeline "$OUT/dhr.id")"
# the same title bar on both (a GNOME session's 37 px): whole rectangles and sizes
check "decorated pre-map VERT: the frame rectangle is R's" "$(desk dvd)" "$(desk dvr)"
check "decorated pre-map VERT: the X size is R's" "$(xsize :21 "" "$DV")" "$(xsize "$RX" "$RXAUTH" "$RV")"
check "decorated pre-map HORZ: the frame rectangle is R's" "$(desk dhd)" "$(desk dhr)"
check "decorated pre-map HORZ: the X size is R's" "$(xsize :21 "" "$DH")" "$(xsize "$RX" "$RXAUTH" "$RH")"
DN=$(sid "$OUT/dnd.id") RN=$(sid "$OUT/dnr.id")
nb=$(nstate "$OUT/dnd.id"); nr=$(nstate "$OUT/dnr.id")
X :21 "" state "$DN" 1 _NET_WM_STATE_MAXIMIZED_HORZ; X "$RX" "$RXAUTH" state "$RN" 1 _NET_WM_STATE_MAXIMIZED_HORZ
sleep 1
echo "decorated runtime ADD HORZ: D X $(geo :21 "" "$DN") frame $(desk dnd); R X $(geo "$RX" "$RXAUTH" "$RN") frame $(desk dnr)"
check "decorated runtime ADD HORZ: _NET_WM_STATE" "$(prop :21 "" "$DN")" "$(prop "$RX" "$RXAUTH" "$RN")"
check "decorated runtime ADD HORZ: the X content" "$(xsize :21 "" "$DN")" "$(xsize "$RX" "$RXAUTH" "$RN")"
check "decorated runtime ADD HORZ: the property's timeline" "$(timeline "$OUT/dnd.id" "$nb")" "$(timeline "$OUT/dnr.id" "$nr")"
check "decorated runtime ADD HORZ: the frame rectangle is R's" "$(desk dnd)" "$(desk dnr)"
fi
kill $LAST 2>/dev/null; LAST=""
# $1: the key chord (rd_keys.py), typed on window $2
press() { cmd "normalmode x"; cmd "activate $2"; sleep 0.3; env -u WAYLAND_DISPLAY python3 "$HERE/rd_keys.py" "$1" >/dev/null 2>&1; }
# g. the order of state and size. A step's line in $OUT/order.txt has both sides' whole account (heard).
if part g; then
# what a client heard ($1, its output) after its first $2 lines: the states and sizes in their order, a value it had
# already dropped, of sizes with no state between them the last (mutter's frame gives a window two when it goes
# fullscreen and when it comes back); with $3 = gap, how far the state and the size next to it are apart: `together`
# (one read), or in ms; with $3 = all, every line of it
heard() { python3 - "$1" "$2" "${3:-}" <<'P'
import sys
lines = [l.split() for l in open(sys.argv[1], errors='replace') if l.startswith(('state ', 'size ', 'edges ', 'wm '))]
lines, start = [l for l in lines if len(l) == 4], int(sys.argv[2])
if sys.argv[3] == 'all':
    print(' | '.join('%s %s %s%s' % tuple(l) for l in lines[start:]))
    sys.exit()
last, out = {l[0]: l[1] for l in lines[:start]}, []
for kind, value, at, read in lines[start:]:
    if kind in ('state', 'size') and last.get(kind) != value:
        last[kind] = value
        if out and out[-1][0] == kind == 'size':
            out[-1] = (kind, value) + out[-1][2:]
        else:
            out.append((kind, value.replace('MAXIMIZED_', ''), float(at[1:]), read))
if sys.argv[3] == 'gap':
    if len(out) < 2:
        print('-')
    else:
        a, b = out[:2]
        print('together' if a[3] == b[3] else '%.1f ms' % abs(a[2] - b[2]))
else:
    print(' '.join(o[1] for o in out) or 'nothing')
P
}
nheard() { grep -c -E '^(state|size|edges|wm) ' "$1" 2>/dev/null || true; }
in_order() { # $1 label, $2 the bridge's window, $3 R's, then a command for one window (its title added)
  local label=$1 b=$2 r=$3 nb nr gap; shift 3
  nb=$(nheard "$OUT/$b.id"); nr=$(nheard "$OUT/$r.id")
  "$@" "$b"; "$@" "$r"
  sleep 0.9
  printf '%s\n  bridge %s\n  R      %s\n' "$label" "$(heard "$OUT/$b.id" "$nb" all)" "$(heard "$OUT/$r.id" "$nr" all)" >>"$OUT/order.txt"
  # (OWN: what the bridge's window is to hear where R's own result is degenerate, part d)
  if [ -n "${OWN:-}" ]; then
    echo "     $label: R (degenerate): $(heard "$OUT/$r.id" "$nr")"
    check "$label: the client's own size, in mutter's order" "$(heard "$OUT/$b.id" "$nb")" "$OWN"
  else
    check "$label: state and size in R's order" "$(heard "$OUT/$b.id" "$nb")" "$(heard "$OUT/$r.id" "$nr")"
  fi
  # (printed only: how long an event takes to a client hangs on the machine)
  gap=$(heard "$OUT/$b.id" "$nb" gap)
  echo "     $label: apart on B $gap, on R $(heard "$OUT/$r.id" "$nr" gap)"
}
client_asks() { # $1 ACTION:ATOM[:ATOM2], $2 the window's title
  local d=$RX a=$RXAUTH; case $2 in gb*) d=:20 a="" ;; gd*) d=:21 a="" ;; esac
  X "$d" "$a" requests "$(sid "$OUT/$2.id")" "$1"
}
F_=_NET_WM_STATE_FULLSCREEN
for deco in nodeco deco; do
  if [ $deco = nodeco ]; then b=gb r=gr d=:20 pre="plain"; else b=gd r=gf d=:21 pre="decorated"; fi
  spawn $d "" "$OUT/$b.id" firstmap $b 80 80 400 240 order $([ $deco = nodeco ] && echo nodeco)
  spawn "$RX" "$RXAUTH" "$OUT/$r.id" firstmap $r 80 80 400 240 order $([ $deco = nodeco ] && echo nodeco)
  sid "$OUT/$b.id" >/dev/null; sid "$OUT/$r.id" >/dev/null; sleep 1.5
  while read -r how step label; do
    case $how in
      desktop) in_order "$pre, the desktop: $label" $b $r cmd "$step" ;;
      keys) in_order "$pre, the user: $label" $b $r press "$step" ;;
      client) in_order "$pre, the client: $label" $b $r client_asks "$(echo "$step" | sed "s/V/$V_/; s/H/$H_/; s/F/$F_/")" ;;
    esac
  done <<S
desktop maximize maximise
desktop unmaximize restore
desktop maxvert maximise vertically
desktop unmaxvert restore vertically
desktop maxhorz maximise horizontally
desktop unmaxhorz restore horizontally
keys 125+105 Super+Left
keys 125+105 Super+Left again
keys 125+106 Super+Right
keys 125+103 Super+Up from the tile
desktop unmaximize restore after it
desktop fullscreen fullscreen
desktop unfullscreen leave fullscreen
desktop maximize maximise again
desktop fullscreen maximised to fullscreen
desktop unfullscreen back to maximised
desktop minimize minimise while maximised
desktop unminimize and back
desktop unmaximize restore at last
client 1:V:H maximise
client 0:V:H restore
client 1:V maximise vertically
client 0:V restore vertically
client 1:H maximise horizontally
client 0:H restore horizontally
client 1:F fullscreen
client 0:F back from the whole screen
client 1:V:H maximise again
client 1:F maximised to fullscreen
client 0:F back to maximised
client 0:V:H restore at last
S
  kill $LAST 2>/dev/null; LAST=""
  # asked for before the map: the state is there from the map on, on both, and the size follows
  for c in V H V:H F V:H:F; do
    t=${b}p$(echo $c | tr -d :); u=${r}p$(echo $c | tr -d :)
    atoms=$(echo "$c" | tr ':' '\n' | sed "s/V/$V_/; s/H/$H_/; s/F/$F_/")
    # shellcheck disable=SC2086
    spawn $d "" "$OUT/$t.id" firstmap $t 80 80 400 240 order $atoms $([ $deco = nodeco ] && echo nodeco)
    # shellcheck disable=SC2086
    spawn "$RX" "$RXAUTH" "$OUT/$u.id" firstmap $u 80 80 400 240 order $atoms $([ $deco = nodeco ] && echo nodeco)
    sid "$OUT/$t.id" >/dev/null; sid "$OUT/$u.id" >/dev/null; sleep 1.5
    printf '%s\n  bridge %s\n  R      %s\n' "$pre, before the map: $c" "$(heard "$OUT/$t.id" 0 all)" "$(heard "$OUT/$u.id" 0 all)" >>"$OUT/order.txt"
    check "$pre, before the map $c: state and size in R's order" "$(heard "$OUT/$t.id" 0)" "$(heard "$OUT/$u.id" 0)"
    OWN=$(case $deco$c in *V|*[!:]H) echo "400x240 -" ;; decoF) echo "- 400x240" ;; esac) in_order "$pre, before the map $c: the first restore" $t $u \
      client_asks "0:$(case $c in *F) echo "$F_" ;; *) echo "$c" | sed "s/V/$V_/; s/H/$H_/" ;; esac)"
    kill $LAST 2>/dev/null; LAST=""; sleep 0.3
  done
done
fi
gtk4() { # $1 b|r, $2 title [maximized]
  local d=:20 a=""; [ "$1" = r ] && { d=$RX; a=$RXAUTH; }; shift
  env -u WAYLAND_DISPLAY DISPLAY="$d" XAUTHORITY="$a" GDK_BACKEND=x11 GSK_RENDERER="${GTK4_RENDERER:-gl}" \
    python3 "$HERE/gtk4_max_probe.py" "$@" >"$OUT/$1.out" 2>&1 & PIDS="$PIDS $!"; LAST="$LAST $!"; GTK4=$!
}
# h. GTK 4: ten times maximised and restored; the same of a window that draws nothing while it is left alone (no text
# cursor blinks), and tiled, focused and not
if part h; then
comes_back() { # $1 title, $2 how often, $3 max|tile, $4 the window that has the focus at the restore (none: this one)
  local before state back="" i
  before=$(desk "$1")
  for i in $(seq "$2"); do
    if [ "$3" = tile ]; then press 125+105 "$1"; else cmd "maximize $1"; fi
    sleep 0.6; state=$(desk "$1")
    [ -n "${4:-}" ] && { cmd "activate $4"; sleep 0.6; }
    cmd "unmaximize $1"; sleep 0.6; [ -n "${4:-}" ] && sleep 0.6
    back="$back$(case $3$state in max*"mh=True mv=True"|tile*"mh=False mv=True") echo + ;; *) echo "[not $3: $state]" ;; esac)"
    back="$back$([ "$(desk "$1")" = "$before" ] && echo ok || echo "[$(desk "$1")]") "
  done
  echo "$back"
}
declare -A OWN4
for s in b r; do gtk4 $s gtk4$s; gtk4 $s gtk4idle$s idle; OWN4[$s]=$GTK4; done
for t in gtk4b gtk4r gtk4idleb gtk4idler; do for i in $(seq 100); do [ "$(desksize $t)" != 0x0 ] && break; sleep 0.1; done; done
sleep 1.5
for s in b r; do
  while read -r t n how focus what; do
    if [ "$focus" = other ]; then focus=gtk4$s; else focus=""; cmd "activate $t$s"; sleep 0.6; fi
    was=$(desk $t$s); back=$(comes_back $t$s "$n" "$how" $focus)
    if [ $s = b ]; then check "$what $n times: back at $was each time" "$back" "$(for i in $(seq "$n"); do printf '+ok '; done)"
    else echo "     R, $what $n times: $back(from $was)"; fi
  done <<S
gtk4 10 max - GTK 4, maximised and restored
gtk4idle 4 max - GTK 4, idle, maximised and restored
gtk4idle 4 tile - GTK 4, idle, tiled left and restored
gtk4idle 4 max other GTK 4, idle, not focused, maximised and restored
gtk4idle 4 tile other GTK 4, idle, tiled left, then without the focus, restored
S
done
# and another size of its own with another shadow, sent in one flush (GTK 4 does that at a restore too, now and then). R
# moves the window by the shadows' difference: GTK asks for its X window's old place with the size, which X says to nobody
# where no window manager redirects the request
for s in b r; do
  cmd "activate gtk4idle$s"; sleep 0.6; was=$(desk gtk4idle$s) got=""
  for i in 1 2 3 4; do
    kill -USR1 "${OWN4[$s]}"; sleep 0.6; got="$got$(desk gtk4idle$s | sed "s/ mh=.*//; s/^${was%% *} //"); "
  done
  if [ $s = b ]; then check "GTK 4, gives itself another size and another shadow at once: that size, in its place" "$got" "540x330; 500x300; 540x330; 500x300; "
  else echo "     R, the same: $got"; fi
done
fi
kill $LAST 2>/dev/null; LAST=""
# i. the first restore of a window that opened maximised and asked for no place: one window at a time (mutter places a
# window beside the others)
if part i; then
declare -A PLACE
for kind in plain gtk4; do
  for s in b r; do
    t=pl$kind$s
    if [ $kind = gtk4 ]; then gtk4 $s "$t" maximized
    elif [ $s = b ]; then spawn :20 "" "$OUT/$t.id" firstmap "$t" 200 150 500 300 $V_ $H_ nodeco nohints
    else spawn "$RX" "$RXAUTH" "$OUT/$t.id" firstmap "$t" 200 150 500 300 $V_ $H_ nodeco nohints; fi
    for i in $(seq 100); do desk "$t" | grep -q 'mv=True' && break; sleep 0.1; done
    sleep 1; echo "     $kind, $s: opens $(desk "$t")"
    cmd "unmaximize $t"; sleep 1.2
    PLACE[$kind$s]=$(desk "$t"); echo "     $kind, $s: restored $(desk "$t")"
    kill $LAST 2>/dev/null; LAST=""; sleep 0.6
  done
  check "$kind, opened maximised with no place of its own: restored where R's is" "${PLACE[${kind}b]}" "${PLACE[${kind}r]}"
done
fi
kill $LAST 2>/dev/null; LAST=""
# j. double clicks on the window's own title bar. GTK asks for the state at the second press, so the button is down when
# the desktop configures the new size, and it is let go before the desktop has seen a frame of that size, or after it. The
# last 16 are let go in between for sure: the client says that it heard its state and then draws nothing for 80 ms (the
# bridge holds the window's commits for 100 ms at most). After a wrong one the window is started again: its size from
# before would be the wrong one.
if part j; then
AREA="0,32 1280x688"
in_x() { # $1 b|r, $2 the X window: its rectangle there less its own shadow, as the desktop's frame
  if [ "$1" = b ]; then X :20 "" frame "$2"; else X "$RX" "$RXAUTH" frame "$2"; fi 2>/dev/null
}
DBLS=0
dbl_window() { # $1 b|r, [heard=FILE|again|asks=MS]: a new window ($DBL, $DBLX in X), where it opens ($DBLAT) and all of it ($GOT)
  kill $LAST 2>/dev/null; LAST=""; sleep 0.4; DBLS=$((DBLS + 1)); DBL=dbl$1$DBLS
  gtk4 "$1" $DBL idle ${2:+"$2"}
  for i in $(seq 100); do [ "$(desksize $DBL)" != 0x0 ] && grep -q '^xid ' "$OUT/$DBL.out" && break; sleep 0.1; done
  sleep 1.2; cmd "activate $DBL"; sleep 0.6
  DBLX=$(sed -n 's/^xid //p' "$OUT/$DBL.out"); DBLAT=$(desk $DBL); GOT="$DBLAT; X $(in_x "$1" "$DBLX")"; DBLAT=${DBLAT%% mh=*}
}
dbl_click() { # $1 b|r, $2 when it is let go (ms, or heard), $3 what is right: what the window is then, at most 2 s later ($GOT)
  # (one that changes nothing at all was none to the app, now and then on R too: again, twice at most)
  local i was=$GOT try
  for try in 1 2 3; do
    rm -f "$OUT/heard" "$OUT/dblclick.done"; cmd "dblclick $DBL $2"
    for i in $(seq 100); do [ -e "$OUT/dblclick.done" ] && break; sleep 0.02; done
    sleep 0.7
    for i in $(seq 13); do GOT="$(desk $DBL); X $(in_x "$1" "$DBLX")"; [ "$GOT" = "$3" ] && break; sleep 0.1; done
    [ "$GOT" = "$was" ] || return
    MISSED=$((MISSED + 1))
  done
}
double_clicks() { # $1 b|r, $2 how often for each of $3 (ms, or heard): maximise and restore in turn
  local hold n want slow="" up
  [ "$3" = heard ] && slow="heard=$OUT/heard"
  dbl_window "$1" $slow
  for hold in $3; do
    up=1
    for n in $(seq "$2"); do
      if [ $up = 1 ]; then want="$AREA mh=True mv=True; X $AREA"; else want="$DBLAT mh=False mv=False; X $DBLAT"; fi
      dbl_click "$1" "$hold" "$want"
      if [ "$GOT" = "$want" ]; then BACK="${BACK}ok "; up=$((1 - up))
      else BACK="$BACK[$hold, $([ $up = 1 ] && echo maximised || echo restored): $GOT] "; dbl_window "$1" $slow; up=1; fi
    done
    [ $up = 1 ] || dbl_window "$1" $slow
  done
}
for s in b r; do
  BACK="" MISSED=0; n=${CLICKS:-8}; [ $s = r ] && n=2
  double_clicks $s "$n" "${HOLD_MS-5 30 60 120}"; double_clicks $s $((2 * n)) heard
  if [ $s = b ]; then
    check "GTK 4, double clicks on its own title bar: the work area, and back at its size and place, each time" \
      "$BACK" "$(for i in $BACK; do case $i in ok|'['*) printf 'ok ' ;; esac; done)"
  else echo "     R, the same: $BACK"; fi
  # and one that gives itself another size (540x330) after its restore, with the button still down: that size, in the
  # place it was restored to (R moves the window by the shadows' difference, part h)
  dbl_window $s again; want=${DBLAT% *}
  dbl_click $s 30 "$AREA mh=True mv=True; X $AREA"; dbl_click $s 400 "$want 540x330 mh=False mv=False; X $want 540x330"
  if [ $s = b ]; then
    check "GTK 4, another size of its own after a restore by a double click, the button still down: it stays in its place" \
      "$GOT" "$want 540x330 mh=False mv=False; X $want 540x330"
  else echo "     R, the same: $GOT (restored to $want)"; fi
  # and one that asks for its size again, 10 or 40 ms after it heard of its restore, at the place it had then. GTK does it
  # itself now and then, and on the bridge that is the place from before the restore: the window went back there, its
  # shadow further in (on R it is the restored place, and the window moves by the shadow alone). Restored by a double
  # click, and by the desktop
  BACK=""
  for ms in 10 40; do
    dbl_window $s asks=$ms
    for how in 80 200 desktop; do
      if [ $how = desktop ]; then
        cmd "maximize $DBL"; sleep 1; cmd "unmaximize $DBL"; sleep 1.2; GOT="$(desk $DBL); X $(in_x $s "$DBLX")"
      else
        dbl_click $s 30 "$AREA mh=True mv=True; X $AREA"; dbl_click $s $how "$DBLAT mh=False mv=False; X $DBLAT"
      fi
      if [ "$GOT" = "$DBLAT mh=False mv=False; X $DBLAT" ]; then BACK="${BACK}ok "
      else BACK="$BACK[$ms ms, $how: $GOT] "; dbl_window $s asks=$ms; fi
    done
  done
  if [ $s = b ]; then
    check "GTK 4, its size asked for again at its old place after a restore: back at its size and place each time" \
      "$BACK" "ok ok ok ok ok ok "
  else echo "     R, the same: $BACK"; fi
  echo "     $s: double clicks that the app did not take as one, made again: $MISSED"
done
fi
kill $LAST 2>/dev/null; LAST=""
echo "run_max_axes.sh: $PASS passed, $FAIL failed (logs in $OUT)"
[ "$FAIL" = 0 ]
