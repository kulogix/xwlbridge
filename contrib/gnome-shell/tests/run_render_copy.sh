#!/bin/bash
# V12 (ux/shm-render-copy), end to end: a headless gnome-shell (GNOME 49/50) with xwlbridge-windows@xwlbridge and a
# probe extension (desktop window rectangles, screenshots, the opaque-region debug tint), the bridge given as $1 with
# -showwindows on the engine given as $2 (xvnc by default: xvnc, xvfb or xwayland), and copy_probe.py windows of
# depth 24/32 with distinct corners and seeded damage at 60 fps that stop after FRAMES (300) damage frames. It checks:
#  - pixels, S=1 and 2: B's frozen window and a 40 px border, XWLBRIDGE_SHOW_COPY=cpu against the default RENDER
#    path (framed depth 24, framed depth 32, maximised): 0 differing pixels (count, max and first printed);
#    B's content against GNOME's own Xwayland (R) on both paths: RENDER no worse than CPU (both printed);
#  - CPU cost at S=2 on a 2560x1440 desktop, a 1920x1080 X-px depth-24 framed window, a full and a 64x64
#    animation, 3 runs per path, measured between XWLBRIDGE_PAINT_STATS lines (every 120 frames): frames/s, bridge
#    and engine CPU ms/frame, their sum, replies/frame, image and CPU bytes per frame, paint us/frame; R's Xwayland
#    and gnome-shell CPU for the same interval. Pass (medians, full animation): bridge CPU/frame RENDER <= 0.5 x
#    CPU; replies/frame RENDER <= 1; frames/s RENDER >= 0.95 x CPU;
#  - with MUTTER_DEBUG_PAINT=opaque-region on the shell: a #808080 framed depth-24 window, S=1 and 2, classified
#    against an untinted shot (the probe extension turns the tint off and on): B's centre opaque (green tint), a
#    bottom corner square pixel blended (purple tint), a margin pixel blended or not painted; R's three printed.
# Run it in a container or VM with gnome-shell, the engine, python3-xlib and python3-dbus (and PIL for the
# screenshot compares), never inside your own desktop session (it refuses to run where a gnome-shell already owns
# org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- env MUTTER_DEBUG_PAINT=opaque-region \
#     bash /src/contrib/gnome-shell/tests/run_render_copy.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs and shots; CASES="24 32" limits the pixel cases; SKIP_CPU=1 skips the cost section;
# FRAMES and SEED set the probes' damage frames (the same on every path). Any missing window, shot or comparison is
# a FAIL; a real skip (no PIL, no R, MUTTER_DEBUG_PAINT unset) prints "skipped: <reason>".
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_render_copy.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;;
  *) echo "run_render_copy.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3 gdbus pgrep; do
  command -v $t >/dev/null || { echo "run_render_copy.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_render_copy.sh: python3-xlib is not installed here" >&2; exit 2; }
python3 -c 'import dbus' 2>/dev/null || { echo "run_render_copy.sh: python3-dbus is not installed here" >&2; exit 2; }
HAVE_PIL=1; python3 -c 'import PIL' 2>/dev/null || HAVE_PIL=0
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_render_copy.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_render_copy.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
CASES=${CASES:-"24 32"}; SKIP_CPU=${SKIP_CPU:-0}; FRAMES=${FRAMES:-300}; SEED=${SEED:-2654435769}
CLK_TCK=$(getconf CLK_TCK 2>/dev/null || echo 100)
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
# The probe extension: every 100 ms the desktop's windows (frame rect, client rect, maximised) to desk.jsonl, and
# one command from cmd: "shot FILE X Y W H" (Shell.Screenshot of a stage area, FILE.done when written), "max TITLE",
# "unmax TITLE", "paint on|off" (the opaque-region debug tint, Meta.add/remove_debug_paint_flag: a screenshot
# repaints the stage, so the flag applies to the next shot). The tint starts off whatever MUTTER_DEBUG_PAINT says.
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const row = w => { const r = w.get_frame_rect(); const c = w.frame_rect_to_client_rect(r);
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
        cx: c.x, cy: c.y, cw: c.width, ch: c.height, max: w.is_maximized()}); };
export default class Probe extends Extension {
    enable() {
        this._tint = (Meta.get_debug_paint_flags() & Meta.DebugPaintFlag.OPAQUE_REGION) !== 0;
        GLib.file_set_contents('$OUT/tint.env', this._tint ? 'on\n' : 'off\n');
        Meta.remove_debug_paint_flag(Meta.DebugPaintFlag.OPAQUE_REGION);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            const wins = global.display.sort_windows_by_stacking(global.get_window_actors().map(a => a.meta_window));
            GLib.file_set_contents('$OUT/desk.jsonl', wins.map(row).join('\n') + '\n');
            let verb = '';
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (!ok) return GLib.SOURCE_CONTINUE;
                GLib.unlink('$OUT/cmd');
                const [v, title, a, b, e, f] = new TextDecoder().decode(c).trim().split(' ');
                verb = v;
                if (verb === 'shot') {
                    const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
                    new Shell.Screenshot().screenshot_area(+a, +b, +e, +f, stream, (o, res) => {
                        try { o.screenshot_area_finish(res); } catch (err) { log('probe: shot ' + err); }
                        stream.close(null);
                        GLib.file_set_contents(title + '.done', '');
                    });
                    return GLib.SOURCE_CONTINUE;
                }
                if (verb === 'paint') {
                    if (title === 'on') Meta.add_debug_paint_flag(Meta.DebugPaintFlag.OPAQUE_REGION);
                    else Meta.remove_debug_paint_flag(Meta.DebugPaintFlag.OPAQUE_REGION);
                    GLib.file_set_contents('$OUT/paint.done', title + '\n');
                    return GLib.SOURCE_CONTINUE;
                }
                const w = wins.find(w => w.get_title() === title);
                if (w && verb === 'max') w.maximize();
                if (w && verb === 'unmax') w.unmaximize();
            } catch (err) { log('probe: ' + verb + ' ' + err); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() { GLib.source_remove(this._id); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# a solid #00ff00 wallpaper: a window that is not fully opaque lets it through (green between its pixels)
gsettings set org.gnome.desktop.background picture-options 'none'
gsettings set org.gnome.desktop.background primary-color '#00ff00'
gsettings set org.gnome.desktop.background color-shading-type 'solid'
# no notification banners over the windows being shot (the headless session's "Screen Lock disabled" sat on top
# of the maximised windows)
gsettings set org.gnome.desktop.notifications show-banners false
# R is found as the X socket the shell adds (as run_titles.sh): stale sockets first go
rm -f /tmp/.X11-unix/X* 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
MONITORS=${MONITORS:---virtual-monitor 2560x1440}
# shellcheck disable=SC2086 # MONITORS is a word list
gnome-shell --headless --wayland $MONITORS >"$OUT/shell.log" 2>&1 & SHELL_PID=$!; PIDS="$PIDS $SHELL_PID"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 100); do [ -s "$OUT/desk.jsonl" ] && break; sleep 0.1; done
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; reference X display: ${RX:-none}; frames $FRAMES, seed $SEED"
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
fail() { FAIL=$((FAIL+1)); echo "FAIL $1"; }
pass() { PASS=$((PASS+1)); echo "ok   $1"; }
skip() { echo "skipped: $1"; }
# check_py DESC EXPR: a Python comparison of two numbers (an empty or non-numeric value fails)
check_py() { if python3 -c "import sys; sys.exit(0 if ($2) else 1)" 2>/dev/null; then pass "$1"; else fail "$1"; fi; }
[ -s "$OUT/desk.jsonl" ] || fail "the probe extension never wrote the desktop's windows (see $OUT/shell.log)"
[ $HAVE_PIL = 1 ] || skip "no PIL (python3-pil): the screenshot compares are not run (the shots still are)"
[ -n "$RX" ] || skip "no reference Xwayland (R) display appeared: the B vs R comparisons are not run"
set_scale() {
  python3 - "$1" <<'P'
import sys, dbus
want = float(sys.argv[1])
o = dbus.SessionBus().get_object('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig')
serial, mons, lms, props = o.GetCurrentState(dbus_interface='org.gnome.Mutter.DisplayConfig')
conn, modes = mons[0][0][0], mons[0][1]
mode = next(m for m in modes if m[6].get('is-current'))
scale = min(mode[5], key=lambda s: abs(float(s) - want))
o.ApplyMonitorsConfig(serial, dbus.UInt32(1), [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0),
                      True, [(conn, mode[0], dbus.Dictionary({}, signature='sv'))])],
                      dbus.Dictionary({}, signature='sv'), dbus_interface='org.gnome.Mutter.DisplayConfig')
print(float(scale))
P
}
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; for i in $(seq 50); do [ -e "$OUT/cmd" ] || break; sleep 0.05; done; }
# rect TITLE [client]: the window's frame rect (or client rect) "x y w h max", or "none"
rect() { python3 - "$OUT/desk.jsonl" "$1" "${2:-frame}" <<'P'
import json, sys
for line in open(sys.argv[1]):
    line = line.strip()
    if not line: continue
    w = json.loads(line)
    if w.get('title') == sys.argv[2]:
        k = ('cx', 'cy', 'cw', 'ch') if sys.argv[3] == 'client' else ('x', 'y', 'w', 'h')
        print(*(w[x] for x in k), int(bool(w.get('max')))); break
else:
    print('none')
P
}
wait_title() { for i in $(seq 100); do [ "$(rect "$1")" != none ] && return 0; sleep 0.1; done; return 1; }
wait_gone() { for i in $(seq 100); do [ "$(rect "$1")" = none ] && return 0; sleep 0.1; done; return 1; }
wait_max() { for i in $(seq 50); do set -- "$1" $(rect "$1"); [ "${6:-0}" = 1 ] && return 0; sleep 0.1; done; return 1; }
shot() { local f=$1; rm -f "$f" "$f.done"; cmd shot "$f" "$2" "$3" "$4" "$5"
  for i in $(seq 100); do [ -e "$f.done" ] && break; sleep 0.1; done; [ -s "$f" ]; }
paint() { rm -f "$OUT/paint.done"; cmd paint "$1"; for i in $(seq 50); do [ -e "$OUT/paint.done" ] && return 0; sleep 0.05; done; return 1; }
start_bridge() { # $1: extra env assignments, $2: log tag
  stop_bridge
  # shellcheck disable=SC2086
  env $1 "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap \
    >"$OUT/bridge.$2.log" 2>&1 & BRIDGE_PID=$!; PIDS="$PIDS $BRIDGE_PID"; BRIDGE_LOG=$OUT/bridge.$2.log
  for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
  grep -m1 -- '-showwindows: frame copy path' "$BRIDGE_LOG" | sed 's/^/  bridge: /'
}
stop_bridge() {
  pkill -f "xwlbridge.*-display 20" 2>/dev/null
  for i in $(seq 50); do [ ! -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
}
# probe SIDE TITLE X Y W H ARGS...: copy_probe.py on B's engine display (:20) or on R's; it waits for its go file
# before the damage frames. Sets PROBE_PID, PROBE_OUT, PROBE_STOP, PROBE_GO.
probe() {
  local side=$1 title=$2; shift 2
  PROBE_OUT=$OUT/probe.$title; PROBE_STOP=$OUT/stop.$title; PROBE_GO=$OUT/go.$title
  rm -f "$PROBE_STOP" "$PROBE_GO"
  if [ "$side" = B ]; then
    env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/copy_probe.py" "$title" "$@" \
      --go "$PROBE_GO" --stop "$PROBE_STOP" >"$PROBE_OUT" 2>&1 &
  else
    env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/copy_probe.py" "$title" "$@" \
      --go "$PROBE_GO" --stop "$PROBE_STOP" >"$PROBE_OUT" 2>&1 &
  fi
  PROBE_PID=$!; PIDS="$PIDS $PROBE_PID"
}
wait_frozen() { for i in $(seq 600); do grep -q '^frozen' "$PROBE_OUT" 2>/dev/null && return 0
  kill -0 "$PROBE_PID" 2>/dev/null || return 1; sleep 0.05; done; return 1; }
stop_probe() { touch "$PROBE_STOP"; for i in $(seq 50); do kill -0 "$PROBE_PID" 2>/dev/null || break; sleep 0.1; done
  kill "$PROBE_PID" 2>/dev/null; wait_gone "$1" || fail "$1: still on the desktop after its probe stopped"; }
# pixel_shot SIDE TAG FILE DEPTH MAX S: one probe window copy-SIDE-TAG (640x480 X px at 80,80; the same title on
# both of B's paths, since the bridge draws it in the header), maximised first when MAX is 1, FRAMES seeded damage
# frames, frozen, then a shot of its frame rect and 40 px around it (none when maximised): $OUT/FILE.png, and in
# $OUT/FILE.box its content box in the shot's logical pixels (B: below its header, or all of it maximised; R:
# mutter's client rect) and the shot's logical size.
pixel_shot() {
  local side=$1 title=copy-$1-$2 file=$OUT/$3 depth=$4 max=$5 s=$6
  rm -f "$file.png" "$file.box"
  probe "$side" "$title" 80 80 640 480 --depth "$depth" --animate small --fps 60 --frames "$FRAMES" --seed "$SEED"
  if ! wait_title "$title"; then fail "$title: no window on the desktop (see $PROBE_OUT)"; stop_probe "$title"; return 1; fi
  if [ "$max" = 1 ]; then cmd max "$title"; wait_max "$title" || fail "$title: not maximised"; sleep 1; fi
  touch "$PROBE_GO"
  if ! wait_frozen; then fail "$title: the probe did not freeze (see $PROBE_OUT)"; stop_probe "$title"; return 1; fi
  sleep 1  # the last frame reaches the compositor
  local wx wy ww wh wm cx cy cw ch cm box b=40
  read -r wx wy ww wh wm <<<"$(rect "$title")"
  read -r cx cy cw ch cm <<<"$(rect "$title" client)"
  # maximised, the 40 px around it would be the top bar (its clock) and the screen's edge: the window only
  [ "$max" = 1 ] && b=0
  if [ "$side" = B ] && [ "$max" != 1 ]; then box="$b $((b + wh - 480 / s)) $((640 / s)) $((480 / s))"
  else box="$((cx - wx + b)) $((cy - wy + b)) $cw $ch"; fi
  echo "$box $((ww + 2 * b)) $((wh + 2 * b))" >"$file.box"
  shot "$file.png" "$((wx - b))" "$((wy - b))" "$((ww + 2 * b))" "$((wh + 2 * b))" || fail "$title: no screenshot ($file.png)"
  echo "  $title: frame $wx,$wy ${ww}x$wh, content box $box, $(grep -m1 '^frozen' "$PROBE_OUT") -> $(basename "$file").png"
  stop_probe "$title"
}
# compare_exact A B: "count max first" of differing pixels, or "size AxB vs CxD"
compare_exact() { python3 - "$1" "$2" <<'P'
import sys
from PIL import Image
a = Image.open(sys.argv[1]).convert('RGBA'); b = Image.open(sys.argv[2]).convert('RGBA')
if a.size != b.size:
    print('size %dx%d vs %dx%d' % (a.size + b.size)); raise SystemExit(0)
pa, pb = a.load(), b.load()
count = maxd = 0; first = None
for y in range(a.size[1]):
    for x in range(a.size[0]):
        d = max(abs(pa[x, y][i] - pb[x, y][i]) for i in range(4))
        if d:
            count += 1; maxd = max(maxd, d)
            if first is None: first = '%d,%d:%s/%s' % (x, y, pa[x, y], pb[x, y])
print('%d %d %s' % (count, maxd, (first or 'none').replace(' ', '')))
P
}
# compare_content A ABOX R RBOX: the mean absolute RGB difference of the two content boxes (each box file: the box
# and the shot's size in logical px; a shot is at the stage scale), the bottom corner squares (15 logical px)
# excluded. Boxes of different sizes (a maximised window: R's has mutter's title bar, so its X window is shorter)
# are compared on their common top-left part, where the probe draws (printed "top-left WxH: D"); a different
# scale prints "scale ...".
compare_content() { python3 - "$@" <<'P'
import sys
from PIL import Image
def content(png, box):
    im = Image.open(png).convert('RGB')
    x, y, w, h, aw, ah = map(int, open(box).read().split())
    return im, (x, y, w, h), im.size[0] / aw
a, ab, sa = content(sys.argv[1], sys.argv[2])
r, rb, sr = content(sys.argv[3], sys.argv[4])
if abs(sa - sr) > 1e-6:
    print('scale %.3f vs %.3f' % (sa, sr)); raise SystemExit(0)
w, h = min(ab[2], rb[2]), min(ab[3], rb[3])
crop = lambda im, b: im.crop((round(b[0] * sa), round(b[1] * sa), round((b[0] + w) * sa), round((b[1] + h) * sa)))
ca, cr = crop(a, ab), crop(r, rb)
same = ab[2:] == rb[2:]
pa, pr = ca.load(), cr.load(); total = n = 0
k = round(15 * sa) if same else 0
W, H = ca.size
for y in range(H):
    for x in range(W):
        if y >= H - k and (x < k or x >= W - k):
            continue
        total += sum(abs(pa[x, y][i] - pr[x, y][i]) for i in range(3)); n += 3
d = total / max(1, n)
print('%.3f' % d if same else 'top-left %dx%d: %.3f' % (w, h, d))
P
}

# ---- pixels: B default vs B CPU, and B vs R on both paths
for s in 1 2; do
  applied=$(set_scale "$s"); sleep 3; echo "== pixels at S=$s (scale applied: $applied)"
  for path in default cpu; do
    if [ $path = cpu ]; then start_bridge "XWLBRIDGE_SHOW_COPY=cpu" "px-$s-cpu"; else start_bridge "XWLBRIDGE_SHOW_COPY=" "px-$s"; fi
    sfx=""; [ $path = cpu ] && sfx=-cpu
    for depth in $CASES; do pixel_shot B "d$depth-s$s" "B.d$depth-s$s$sfx" "$depth" 0 "$s"; done
    pixel_shot B "max-s$s" "B.max-s$s$sfx" 24 1 "$s"
  done
  stop_bridge
  if [ -n "$RX" ]; then
    for depth in $CASES; do pixel_shot R "d$depth-s$s" "R.d$depth-s$s" "$depth" 0 "$s"; done
    pixel_shot R "max-s$s" "R.max-s$s" 24 1 "$s"
  fi
  [ $HAVE_PIL = 1 ] || continue
  for c in $(for d in $CASES; do echo "d$d"; done) max; do
    a=$OUT/B.$c-s$s b=$OUT/B.$c-s$s-cpu r=$OUT/R.$c-s$s
    if [ ! -s "$a.png" ] || [ ! -s "$b.png" ]; then fail "S=$s $c: a B shot is missing ($a.png, $b.png)"; continue; fi
    read -r count maxd first <<<"$(compare_exact "$a.png" "$b.png")"
    check "S=$s $c: cpu and default pixels differ nowhere (count $count, max ${maxd:-?}, first ${first:-?})" "$count" 0
    [ -n "$RX" ] || continue
    if [ ! -s "$r.png" ]; then fail "S=$s $c: R's shot is missing ($r.png)"; continue; fi
    dr=$(compare_content "$a.png" "$a.box" "$r.png" "$r.box")
    dc=$(compare_content "$b.png" "$b.box" "$r.png" "$r.box")
    echo "  S=$s $c: B vs R content mean |diff| (corner squares excluded): RENDER [$dr]  CPU [$dc]"
    case "$dr$dc" in
      *scale*) skip "S=$s $c: R shows X windows at another scale than B: $dr / $dc" ;;
      '') fail "S=$s $c: the B vs R content compare printed nothing" ;;
      *) check_py "S=$s $c: B vs R, RENDER ($dr) no worse than CPU ($dc)" "float('${dr##* }') <= float('${dc##* }') + 0.001" ;;
    esac
  done
done

# ---- CPU cost (S=2, 2560x1440 desktop, 1920x1080 X-px depth-24 framed window)
ticks() { [ -n "$1" ] && awk '{print $14 + $15}' "/proc/$1/stat" 2>/dev/null || echo 0; }
stats_lines() { local n; n=$(grep -c -- '-showwindows: paint stats after' "$BRIDGE_LOG" 2>/dev/null); echo "${n:-0}"; }
wait_stats() { for i in $(seq 400); do [ "$(stats_lines)" -ge "$1" ] && return 0; sleep 0.05; done; return 1; }
cpu_run() { # $1 path (cpu|render) $2 animation (full|small) $3 run
  local path=$1 anim=$2 run=$3 tag=cpu-$1-$2-$3 copy=""
  [ "$path" = cpu ] && copy=cpu
  start_bridge "XWLBRIDGE_SHOW_COPY=$copy XWLBRIDGE_PAINT_STATS=1" "$tag"
  # the engine by its command line (Xvnc may run as Xtigervnc): display :20, -displayfd (R's has its own)
  local eng rxw sh; eng=$(pgrep -n -f -- "(^|[ /])X[A-Za-z]* :20 -displayfd")
  sh=$SHELL_PID; rxw=""; [ -n "$RX" ] && rxw=$(pgrep -n -f "Xwayland $RX( |\$)")
  probe B "copy-$tag" 100 100 1920 1080 --depth 24 --animate "$anim" --fps 60 --seed "$SEED"
  wait_title "copy-$tag" || { fail "copy-$tag: no window on the desktop"; stop_probe "copy-$tag"; return; }
  touch "$PROBE_GO"
  # the measured interval: from one paint stats line to the third after it (360 frames)
  local n0; n0=$(stats_lines)
  if ! wait_stats $((n0 + 1)); then fail "$tag: no XWLBRIDGE_PAINT_STATS line"; stop_probe "copy-$tag"; return; fi
  local l0 b0 e0 s0 x0 t0 l1 b1 e1 s1 x1 t1
  b0=$(ticks "$BRIDGE_PID"); e0=$(ticks "$eng"); s0=$(ticks "$sh"); x0=$(ticks "$rxw"); t0=$(date +%s%N)
  l0=$(grep -- '-showwindows: paint stats after' "$BRIDGE_LOG" | sed -n "$((n0 + 1))p")
  if ! wait_stats $((n0 + 4)); then fail "$tag: fewer than 4 paint stats lines"; stop_probe "copy-$tag"; return; fi
  b1=$(ticks "$BRIDGE_PID"); e1=$(ticks "$eng"); s1=$(ticks "$sh"); x1=$(ticks "$rxw"); t1=$(date +%s%N)
  l1=$(grep -- '-showwindows: paint stats after' "$BRIDGE_LOG" | sed -n "$((n0 + 4))p")
  stop_probe "copy-$tag"; stop_bridge
  echo "$path $anim $run engine_pid=${eng:-none} bridge_ticks=$((b1 - b0)) engine_ticks=$((e1 - e0)) shell_ticks=$((s1 - s0)) rxw_ticks=$((x1 - x0)) ns=$((t1 - t0)) | $l0 | $l1" | tee -a "$OUT/cpu.txt"
}
if [ "$SKIP_CPU" != 1 ]; then
  : >"$OUT/cpu.txt"
  applied=$(set_scale 2); sleep 3; echo "== CPU cost at S=2 (scale applied: $applied), clock ticks $CLK_TCK/s"
  for path in cpu render; do
    for anim in full small; do
      for run in 1 2 3; do cpu_run "$path" "$anim" "$run"; done
    done
  done
  python3 - "$OUT/cpu.txt" "$CLK_TCK" >"$OUT/cpu.verdict" <<'P'
import re, statistics, sys
tck = float(sys.argv[2])
rows = []
stat = re.compile(r'paint stats after (\d+) frames \((\w+)\): image (\d+) req / (\d+) B, .*?, (\d+) sync replies, '
                  r'(\d+) mask requests, (\d+) CPU bytes, (\d+) paint ns')
for line in open(sys.argv[1]):
    parts = line.split(' | ')
    if len(parts) != 3:
        continue
    head = parts[0].split()
    a, b = stat.search(parts[1]), stat.search(parts[2])
    if not (a and b):
        print('ROW bad %s' % parts[0]); continue
    v = lambda k: int(re.search(k + r'=(-?\d+)', parts[0]).group(1))
    d = [int(b.group(i)) - int(a.group(i)) for i in (1, 3, 4, 5, 6, 7, 8)]
    frames, req, img, rep, mask, cpub, pns = d
    secs = v('ns') / 1e9
    ms = lambda t: t * 1000.0 / tck / max(1, frames)
    rows.append(dict(path=head[0], anim=head[1], fps=frames / secs if secs else 0, frames=frames,
                     copy=b.group(2), bridge=ms(v('bridge_ticks')), engine=ms(v('engine_ticks')),
                     sum=ms(v('bridge_ticks') + v('engine_ticks')), shell=ms(v('shell_ticks')), rxw=ms(v('rxw_ticks')),
                     replies=rep / max(1, frames), image=img / max(1, frames), cpu=cpub / max(1, frames),
                     paint=pns / 1000.0 / max(1, frames)))
med = lambda xs: statistics.median(xs) if xs else float('nan')
for anim in ('full', 'small'):
    for path in ('cpu', 'render'):
        rs = [r for r in rows if r['anim'] == anim and r['path'] == path]
        print('median %-6s %-5s (%d runs, paths %s): %.1f frames/s, bridge %.3f ms + engine %.3f ms = %.3f ms/frame, '
              'replies %.2f, image %.0f B, cpu %.0f B, paint %.0f us /frame; shell %.3f ms, R Xwayland %.3f ms /frame'
              % (path, anim, len(rs), ','.join(sorted({r['copy'] for r in rs})), med([r['fps'] for r in rs]),
                 med([r['bridge'] for r in rs]), med([r['engine'] for r in rs]), med([r['sum'] for r in rs]),
                 med([r['replies'] for r in rs]), med([r['image'] for r in rs]), med([r['cpu'] for r in rs]),
                 med([r['paint'] for r in rs]), med([r['shell'] for r in rs]), med([r['rxw'] for r in rs])))
c = [r for r in rows if r['anim'] == 'full' and r['path'] == 'cpu']
g = [r for r in rows if r['anim'] == 'full' and r['path'] == 'render']
crit = lambda ok, what: print('CRIT %d %s' % (1 if ok else 0, what))
crit(len(c) == 3 and len(g) == 3, 'three full-animation runs per path (cpu %d, render %d)' % (len(c), len(g)))
crit(all(r['copy'] == 'RENDER' for r in g) and all(r['copy'] == 'CPU' for r in c), 'each run took its path')
if c and g:
    bc, bg = med([r['bridge'] for r in c]), med([r['bridge'] for r in g])
    crit(bg <= 0.5 * bc, 'full: bridge CPU/frame RENDER %.3f ms <= 0.5 x CPU %.3f ms' % (bg, bc))
    rg = med([r['replies'] for r in g])
    crit(rg <= 1.0, 'full: replies/frame RENDER %.2f <= 1' % rg)
    fc, fg = med([r['fps'] for r in c]), med([r['fps'] for r in g])
    crit(fg >= 0.95 * fc, 'full: frames/s RENDER %.1f >= 0.95 x CPU %.1f' % (fg, fc))
    print('sum bridge + engine ms/frame (full): CPU %.3f, RENDER %.3f' % (med([r['sum'] for r in c]), med([r['sum'] for r in g])))
P
  grep -v '^CRIT ' "$OUT/cpu.verdict"
  [ -s "$OUT/cpu.verdict" ] || fail "the CPU cost analysis printed nothing"
  while read -r tag ok what; do
    [ "$tag" = CRIT ] || continue
    if [ "$ok" = 1 ]; then pass "cpu: $what"; else fail "cpu: $what"; fi
  done <"$OUT/cpu.verdict"
  grep -q '^CRIT' "$OUT/cpu.verdict" || fail "cpu: no criterion was evaluated"
else
  skip "SKIP_CPU=1: the CPU cost section"
fi

# ---- opaque region tint (MUTTER_DEBUG_PAINT=opaque-region) ----
# classify UNTINTED TINTED X Y SX SY: opaque (green tint), blended (purple tint) or none, from the colour change
# at logical (X, Y) of shots taken over the same area (SX, SY: the logical area size)
classify() { python3 - "$@" <<'P'
import sys
from PIL import Image
u, t = Image.open(sys.argv[1]).convert('RGB'), Image.open(sys.argv[2]).convert('RGB')
x, y, w, h = (float(v) for v in sys.argv[3:7])
px = (min(u.size[0] - 1, int(x * u.size[0] / w)), min(u.size[1] - 1, int(y * u.size[1] / h)))
a, b = u.getpixel(px), t.getpixel(px)
dr, dg, db = (b[i] - a[i] for i in range(3))
# mutter's overlays: opaque rgba(0,.2,0,.2), blended rgba(.2,0,.2,.2), premultiplied over the pixel
if max(abs(dr), abs(dg), abs(db)) <= 3: kind = 'none'
elif dg - dr > 20 and dg - db > 20: kind = 'opaque'
elif dr - dg > 20 and db - dg > 20: kind = 'blended'
else: kind = 'unknown'
print('%s #%02x%02x%02x->#%02x%02x%02x' % ((kind,) + tuple(a) + tuple(b)))
P
}
# opaque_side SIDE S: a #808080 depth-24 probe window, shot untinted then tinted; prints centre, corner, margin
opaque_side() {
  local side=$1 s=$2 title=copy-$1-opaque-$2
  probe "$side" "$title" 100 100 320 240 --depth 24 --colour 808080
  if ! wait_title "$title"; then fail "$title: no window on the desktop"; stop_probe "$title"; return 1; fi
  touch "$PROBE_GO"
  if ! wait_frozen; then fail "$title: the probe did not freeze"; stop_probe "$title"; return 1; fi
  sleep 1
  local wx wy ww wh wm cx cy cw ch cm
  read -r wx wy ww wh wm <<<"$(rect "$title")"
  read -r cx cy cw ch cm <<<"$(rect "$title" client)"
  # the area: the frame rect and 20 logical px around it (B's resize margins are outside its frame rect)
  local ax=$((wx - 20)) ay=$((wy - 20)) aw=$((ww + 40)) ah=$((wh + 40))
  paint off || fail "$title: the tint did not turn off"
  shot "$OUT/$title.plain.png" $ax $ay $aw $ah || fail "$title: no untinted shot"
  paint on || fail "$title: the tint did not turn on"
  shot "$OUT/$title.tint.png" $ax $ay $aw $ah || fail "$title: no tinted shot"
  paint off
  stop_probe "$title"
  [ -s "$OUT/$title.plain.png" ] && [ -s "$OUT/$title.tint.png" ] || return 1
  # the content box (B: below its header, 320x240 X px at S; R: mutter's client rect), then its centre, a pixel
  # 3 px inside its bottom-left corner square, and one 5 px left of the frame rect (B: in its resize margin)
  local bx=$((cx - ax)) by=$((cy - ay)) bw=$cw bh=$ch
  [ "$side" = B ] && { bx=$((wx - ax)); by=$((wy - ay + wh - 240 / s)); bw=$((320 / s)); bh=$((240 / s)); }
  OP_CENTRE=$(classify "$OUT/$title.plain.png" "$OUT/$title.tint.png" $((bx + bw / 2)) $((by + bh / 2)) $aw $ah)
  OP_CORNER=$(classify "$OUT/$title.plain.png" "$OUT/$title.tint.png" $((bx + 3)) $((by + bh - 3)) $aw $ah)
  OP_MARGIN=$(classify "$OUT/$title.plain.png" "$OUT/$title.tint.png" $((wx - ax - 5)) $((wy - ay + wh / 2)) $aw $ah)
  echo "  $side S=$s: centre $OP_CENTRE, corner square $OP_CORNER, margin $OP_MARGIN (opaque = green tint, blended = purple)"
}
if [ "${MUTTER_DEBUG_PAINT:-}" != opaque-region ]; then
  skip "opaque tint needs MUTTER_DEBUG_PAINT=opaque-region on the shell"
elif [ $HAVE_PIL != 1 ]; then
  skip "opaque tint: no PIL to read the shots"
else
  [ "$(cat "$OUT/tint.env" 2>/dev/null)" = on ] || fail "MUTTER_DEBUG_PAINT=opaque-region did not reach the shell's paint flags"
  for s in 1 2; do
    applied=$(set_scale "$s"); sleep 3; echo "== opaque region at S=$s (scale applied: $applied)"
    start_bridge "XWLBRIDGE_SHOW_COPY=" "opaque-$s"
    if opaque_side B "$s"; then
      check "opaque S=$s: B's centre is opaque" "${OP_CENTRE%% *}" opaque
      check "opaque S=$s: B's bottom corner square is blended" "${OP_CORNER%% *}" blended
      case "${OP_MARGIN%% *}" in blended|none) pass "opaque S=$s: B's margin is blended or not painted (${OP_MARGIN%% *})" ;;
        *) fail "opaque S=$s: B's margin is ${OP_MARGIN%% *}, want blended or none" ;; esac
    fi
    stop_bridge
    if [ -n "$RX" ]; then
      opaque_side R "$s" && echo "  R S=$s (printed, not checked): centre $OP_CENTRE, corner $OP_CORNER, margin $OP_MARGIN"
    fi
  done
fi
echo "run_render_copy.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge logs (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge."*.log 2>/dev/null | cut -c1-300 | tail -30; }
[ $FAIL -eq 0 ]
