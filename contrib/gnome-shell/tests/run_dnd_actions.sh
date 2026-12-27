#!/bin/bash
# Drag-and-drop actions end to end: an X app's drag under -showwindows and a Wayland app's drag, over X and
# Wayland targets, with Shift/Ctrl/Alt held before or pressed during the drag and Escape over the target.
# Every scenario runs on GNOME's own Xwayland (R) and on the bridge's display (B), and the peers' logs are
# compared row by row: PASS only when both sides started a drag and every compared fact is equal.  The
# peers are dnd_peer.py (GTK3 X peers, GTK4 Wayland peers); input is real, through ONE RemoteDesktop/EIS
# session for the whole suite (ct_input.py --serve), so the virtual keyboard and pointer exist before any
# window maps and never come and go, as a desktop's devices (a session's end removes its keyboard, and
# the seat's keyboard focus with it).  Each gesture's key releases are in that session.  Window
# rectangles come from the shell's window list (a probe extension's desk.jsonl), never assumed.  Run it in a container or VM with
# gnome-shell 49/50, GTK3/GTK4 PyGObject, python3-xlib and xinput, under dbus-run-session, never inside a
# live desktop:
#
#   dbus-run-session -- bash contrib/gnome-shell/tests/run_dnd_actions.sh /path/to/xwlbridge xvfb
#
# The rows x4-... drag out of a GTK 4 X app's window, whose icon is right under the pointer: a selected word and a row
# that is its own icon, into the same window, into another X app's and into a native one, three times each and each time
# faster.  Every drag must arrive, with the icon at the pointer over the target and in every frame painted on the way.
# x4-row-x-behind: the same with the bridge stopped from the start of the drag until the app's icon is up on the X server,
# as a bridge that is some milliseconds behind on a busy machine.
# wl-x-own-window: a native drag over an X window that asks for the data with that window itself, as Chrome does (GTK and
# Qt ask with a hidden one), and back, then one dropped on it: after each the desktop has the title and the smallest size
# that the window then sets.
# x4-word-wl-escape: Escape over the native window: the drag is cancelled and its icon goes, nothing is dropped or stays
# down.  (GTK 4 itself hears no Escape on GNOME's own Xwayland and drops: B is held against what is wanted.)
#
# OUT=dir keeps the logs (each side's peer logs, the bridge log's slice of each B run).  ONLY=a,b runs the
# named rows.  REPEAT=n then runs x-x-escape n more times on B and counts, from the bridge's -verbose log,
# the runs whose `wl_data_source cancelled` and drag-ending `wl_keyboard enter` carrying KEY_ESC (evdev 1)
# came in one dispatch.  SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_dnd_actions.sh /path/to/xwlbridge [xvfb|xvnc|xwayland]}; ENGINE=${2:-xvfb}
case $ENGINE in xvfb) ENGBIN=Xvfb ;; xvnc) ENGBIN=Xvnc ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_dnd_actions.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
[ -x "$BRIDGE" ] || { echo "run_dnd_actions.sh: $BRIDGE is not an executable (build it first)" >&2; exit 2; }
for t in $ENGBIN gnome-shell python3 xinput sha256sum; do
  command -v $t >/dev/null || { echo "run_dnd_actions.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_dnd_actions.sh: python3-xlib is not installed here" >&2; exit 2; }
python3 -c 'import gi; gi.require_version("Gtk","3.0")' 2>/dev/null || { echo "run_dnd_actions.sh: GTK3 PyGObject is not installed here" >&2; exit 2; }
python3 -c 'import gi; gi.require_version("Gtk","4.0")' 2>/dev/null || { echo "run_dnd_actions.sh: GTK4 PyGObject is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_dnd_actions.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
export PYTHONDONTWRITEBYTECODE=1
PIDS=""
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_dnd_actions.sh: a gnome-shell already runs on this session bus: refusing" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
mkdir -p "$EX/probe@test"
cat >"$EX/probe@test/metadata.json" <<'J'
{"uuid": "probe@test", "name": "probe", "description": "dnd placement", "shell-version": ["49", "50"]}
J
cat >"$EX/probe@test/extension.js" <<J
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const row = w => { const r = w.get_frame_rect();
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height}); };
export default class Probe extends Extension {
    enable() {
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 80, () => {
            const wins = global.get_window_actors().map(a => a.meta_window);
            const icons = this._icons();
            const [px, py] = global.get_pointer();
            const at = icons.some(([x, y, w, h]) =>
                px >= x - 3 && px <= x + w + 3 && py >= y - 3 && py <= y + h + 3);
            GLib.file_set_contents('$OUT/desk.jsonl', wins.map(row).join('\n') +
                '\n' + JSON.stringify({pointer: [Math.round(px), Math.round(py)], icon: at, icons: icons.length, missing: this._missing}) + '\n');
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (ok) {
                    GLib.unlink('$OUT/cmd');
                    const [verb, title, a, b] = new TextDecoder().decode(c).trim().split('\t');
                    const w = wins.find(w => w.get_title() === title);
                    if (w && verb === 'move') w.move_frame(true, +a, +b);
                    if (w && verb === 'size') {
                        const r = w.get_frame_rect();
                        w.move_resize_frame(true, r.x, r.y, +a, +b);
                    }
                }
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
        // the painted frames without the icon between two with it, one button press
        this._missing = 0; let gap = -1;
        this._paint = global.stage.connect('after-paint', () => {
            if (!(global.get_pointer()[2] & Clutter.ModifierType.BUTTON1_MASK)) gap = -1;
            else if (this._icons().length) { this._missing += Math.max(gap, 0); gap = 0; }
            else if (gap >= 0) gap++;
        });
    }
    // a drag's icon: a small window without a title of the peers', or the compositor's own actor for it
    _icons() {
        const icons = global.get_window_actors().filter(a => a.mapped && !(a.meta_window.get_title() ?? '').startsWith('dnd-'))
            .map(a => { const r = a.meta_window.get_buffer_rect(); return [r.x, r.y, r.width, r.height]; });
        for (const a of global.compositor.get_feedback_group().get_children()) {
            const c = a.mapped && a.get_first_child();
            if (c) icons.push([...c.get_transformed_position(), c.width, c.height].map(Math.round));
        }
        return icons.filter(([, , w, h]) => w > 8 && w < 500 && h < 200);
    }
    disable() { GLib.source_remove(this._id); global.stage.disconnect(this._paint); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
x_listening >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
# GNOME's own Xwayland (R).  The shell is NOT started with --no-x11.
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$! PIDS="$PIDS $!"
bridge_up 20; sleep 2
# the suite's one input session; commands go to fd 7, marks come back in input.out
mkfifo "$OUT/input.fifo"
python3 "$HERE/ct_input.py" --serve <"$OUT/input.fifo" >"$OUT/input.out" 2>"$OUT/ct_input.log" & PIDS="$PIDS $!"
exec 7>"$OUT/input.fifo"
for i in $(seq 100); do grep -q '^ready' "$OUT/input.out" 2>/dev/null && break; sleep 0.1; done
grep -q '^ready' "$OUT/input.out" || { echo "run_dnd_actions.sh: the input session did not start: $(tail -3 "$OUT/ct_input.log")" >&2; exit 2; }
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; B :20; R ${RX:-none}"
echo "bridge $BRIDGE sha256 $(sha256sum "$BRIDGE" | cut -d' ' -f1)"
echo "GTK3 $(python3 -c 'import gi; gi.require_version("Gtk","3.0"); from gi.repository import Gtk; print(Gtk.get_major_version(), Gtk.get_minor_version(), Gtk.get_micro_version())'); GTK4 $(python3 -c 'import gi; gi.require_version("Gtk","4.0"); from gi.repository import Gtk; print(Gtk.get_major_version(), Gtk.get_minor_version(), Gtk.get_micro_version())')"

# input NAME CMDS...: one gesture through the suite's session; returns when its `mark NAME.end` came
input() { local name=$1; shift
  echo "$* mark $name.end" >&7
  for i in $(seq 300); do grep -q "^mark $name.end " "$OUT/input.out" && return 0; sleep 0.05; done
  echo "run_dnd_actions.sh: gesture $name did not end" >&2; return 1; }
peer() { local role=$1 out=$2; shift 2
  python3 "$HERE/dnd_peer.py" "$role" --out "$out" "$@" >>"$out.log" 2>&1 & echo $!; }
wait_ready() { for i in $(seq 150); do grep -q '"event": "ready"' "$1" 2>/dev/null && return 0; sleep 0.1; done; return 1; }
wait_event() { for i in $(seq 200); do grep -q "\"event\": \"$2\"" "$1" 2>/dev/null && return 0; sleep 0.05; done; return 1; }
cmd() { printf '%s\n' "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 0.3; }
rect() { # title -> X Y W H from the probe's desk.jsonl
  python3 - "$OUT/desk.jsonl" "$1" <<'P'
import json, sys
for line in open(sys.argv[1]):
    try: r = json.loads(line)
    except Exception: continue
    if r.get('title') == sys.argv[2]:
        print(r['x'], r['y'], r['w'], r['h']); break
P
}
# waits until no window of the scenario is in the shell's window list any more
gone() { for i in $(seq 50); do grep -q '"title":"dnd-' "$OUT/desk.jsonl" 2>/dev/null || return 0; sleep 0.1; done; return 1; }
# nothing left down in X: on B the bridge's reverse master pair (the bridge's XTest keys and buttons are
# there, not on the core devices), on R the core pair of Xwayland's seat.  The masters are found by name
# through XI2 (XIQueryDevice); `xinput query-state` cannot address a master (XI1 lists masters as core
# devices), so every slave attached to each master is queried by id: a master's keys and buttons are its
# slaves'.  A master or slave that cannot be found or read is a failure, never silence.
left_down() { # display auth side
  DISPLAY=$1 XAUTHORITY=${2:-} python3 - "$3" <<'P'
import sys, subprocess
from Xlib import display
from Xlib.ext import xinput
side = sys.argv[1]
names = ['xwlbridge-reverse keyboard', 'xwlbridge-reverse pointer'] if side == 'B' else \
        ['Virtual core keyboard', 'Virtual core pointer']
d = display.Display()
devices = d.xinput_query_device(xinput.AllDevices).devices
down = []
for n in names:
    master = [x for x in devices if x.name == n and x.use in (xinput.MasterPointer, xinput.MasterKeyboard)]
    if not master:
        down.append(f'{n}:NOT-FOUND'); continue
    slaves = [x for x in devices if x.attachment == master[0].deviceid
              and x.use in (xinput.SlavePointer, xinput.SlaveKeyboard)]
    if not slaves:
        down.append(f'{n}:NO-SLAVES'); continue
    for x in slaves:
        r = subprocess.run(['xinput', 'query-state', str(x.deviceid)], capture_output=True, text=True, timeout=5)
        if r.returncode != 0 or 'class' not in r.stdout:
            down.append(f'{x.name}:UNREADABLE({r.stderr.strip()[-80:]})'); continue
        for line in r.stdout.splitlines():
            line = line.strip()
            if line.endswith('=down'):
                down.append(f'{x.name}:{line}')
print(';'.join(down) if down else 'none')
P
}
# counts _NET_ACTIVE_WINDOW writes on this X display, one line per PropertyNotify: the time and the value
active_watch() { # display auth file
  DISPLAY=$1 XAUTHORITY=${2:-} python3 - "$3" >/dev/null 2>"$3.err" <<'P' &
import sys, time
from Xlib import display, X
d = display.Display(); root = d.screen().root
atom = d.intern_atom('_NET_ACTIVE_WINDOW')
root.change_attributes(event_mask=X.PropertyChangeMask)
d.sync()
out = open(sys.argv[1], 'w')
while True:
    e = d.next_event()
    if e.type == X.PropertyNotify and e.atom == atom:
        p = root.get_full_property(atom, X.AnyPropertyType)
        v = hex(p.value[0]) if p is not None and len(p.value) else 'none'
        out.write(f'{time.monotonic():.3f} {v}\n'); out.flush()
P
  echo $!
}
# one side's facts: the compared ones, then "##" and what is only printed.  Compared: the drag started,
# the source's end (selected action, delete) and failure or cancel reason, the x-source's focus events
# from its ready to 1 s after the release, the target's last motion (suggested action, the X modifier
# state as GTK's Gdk.Keymap and as XIQueryPointer report it) and its drop (text, action, both modifier
# states), and the _NET_ACTIVE_WINDOW writes from the press to 1 s after the release.  Printed: the
# target's leave count, the windows' rectangles.
summary() { # dir srole trole marks-file
  python3 - "$@" <<'P'
import json, os, sys
d, srole, trole, marks = sys.argv[1:5]
def events(path):
    out = []
    if os.path.exists(path):
        for line in open(path):
            try: out.append(json.loads(line))
            except Exception: pass
    return out
mark = {}
prefix = os.path.basename(d) + '.'
for line in open(marks) if os.path.exists(marks) else []:
    w = line.split()
    if len(w) == 3 and w[0] == 'mark' and w[1].startswith(prefix): mark[w[1][len(prefix):]] = float(w[2])
press, release = mark.get('press'), mark.get('release')
src, tgt = events(d + '/source'), events(d + '/target')
key, info = [], []
begun = any(e.get('event') == 'drag-begin' for e in src)
key.append('begin=' + ('yes' if begun else 'NO'))
ends = [e for e in src if e.get('event') == 'drag-end']
if ends:
    key.append(f"end={ends[-1].get('action')}/delete={ends[-1].get('delete')}")
fails = [e for e in src if e.get('event') == 'drag-failed']
if fails: key.append('failed=' + str(fails[-1].get('result')))
canc = [e for e in src if e.get('event') == 'drag-cancel']
if canc: key.append('cancel=' + str(canc[-1].get('reason')))
if srole == 'x-source':
    until = (release or 1e18) + 1.0
    focus = [('in' if e.get('in_') else 'out') for e in src if e.get('event') == 'focus' and e['t'] <= until]
    key.append('focus=' + (','.join(focus) or '-'))
    late = [('in' if e.get('in_') else 'out') for e in src if e.get('event') == 'focus' and e['t'] > until]
    if late: info.append('focus-later=' + ','.join(late))
if trole == 'x-target':
    mot = [e for e in tgt if e.get('event') == 'drag-motion']
    if mot:
        key.append(f"motion={mot[-1].get('suggested')}/keymap={mot[-1].get('mods')}/qp={mot[-1].get('qp')}")
    recv = [e for e in tgt if e.get('event') == 'received']
    key.append('drop=' + (f"{recv[-1].get('text')!r}/{recv[-1].get('action')}/keymap={recv[-1].get('mods')}/qp={recv[-1].get('qp')}" if recv else 'none'))
    info.append(f"leaves={sum(1 for e in tgt if e.get('event') == 'drag-leave')}")
else:
    mot = [e for e in tgt if e.get('event') == 'drag-motion']
    if mot: key.append(f"motion={mot[-1].get('actions')}")
    drops = [e for e in tgt if e.get('event') == 'drop']
    key.append('drop=' + (f"{drops[-1].get('text')!r}/{drops[-1].get('actions')}" if drops else 'none'))
active = []
if os.path.exists(d + '/active'):
    for line in open(d + '/active'):
        t, v = line.split()
        if press is not None and release is not None and press <= float(t) <= release + 1.0:
            active.append(v)
key.append(f'active={len(active)}')
if os.path.exists(d + '/rects'): info.append('rects=' + open(d + '/rects').read().strip().replace(' ', ','))
print(' '.join(key) + ' ## ' + ' '.join(info))
P
}

PASS=0 FAIL=0 DESIGNED=0
# rows that differ by design between R and B (both values are listed, neither side counts as failed):
# toward a Wayland target R makes the X source's requested action mutter's user action
# (meta-xwayland-dnd.c:1094, copy with no modifier), B has GNOME's own rule (no modifier: the target's
# preferred action)
# and Control pressed mid-drag is not mirrored into X (GNOME's copy is what no modifier gives too, so the
# bridge cannot tell it from none): the X target reading the modifier state itself sees no Control on B
BY_DESIGN=",x-wl-move,x-x-ctrl-mid,"
row() { # name R-facts B-facts (each "compared ## printed")
  local name=$1 r=$2 b=$3
  local rk=${2%% ## *} bk=${3%% ## *}
  if [[ $r != begin=yes* || $b != begin=yes* ]]; then
    FAIL=$((FAIL+1)); echo "FAIL $name (a side did not start a drag)"
  elif [ "$rk" = "$bk" ]; then
    PASS=$((PASS+1)); echo "PASS $name"
  elif echo "$BY_DESIGN" | grep -q ",$name,"; then
    DESIGNED=$((DESIGNED+1)); echo "DIFFERS-BY-DESIGN $name"
  else
    FAIL=$((FAIL+1)); echo "FAIL $name"
  fi
  echo "  R: $r"
  echo "  B: $b"
}

# the gesture's keys: before the press, mid-drag (over the target), and the ones still down after the release
keys_before() { case $1 in shift-before|shift-before-letgo) echo "keydown Shift_L sleep 150" ;;
  ctrl-before-shift-tap) echo "keydown Control_L sleep 150" ;; *) : ;; esac; }
keys_mid() { case $1 in
  shift-before-letgo) echo "keyup Shift_L sleep 200" ;;
  shift-mid) echo "keydown Shift_L sleep 200" ;;
  shift-letgo) echo "keydown Shift_L sleep 200 keyup Shift_L sleep 200" ;;
  ctrl-mid) echo "keydown Control_L sleep 200" ;;
  alt-mid) echo "keydown Alt_L sleep 200" ;;
  ctrl-before-shift-tap) echo "keydown Shift_L sleep 200 keyup Shift_L sleep 200" ;;
  escape) echo "key Escape sleep 250" ;;
  *) : ;; esac; }
# (held through the drop, as a user holds them: let go 400 ms after the button)
keys_after() { case $1 in shift-before|shift-mid) echo "sleep 400 keyup Shift_L" ;; ctrl-mid) echo "sleep 400 keyup Control_L" ;;
  alt-mid) echo "sleep 400 keyup Alt_L" ;; ctrl-before-shift-tap) echo "sleep 400 keyup Control_L" ;; *) : ;; esac; }

# one side of a scenario: its facts on stdout
run_side() { # name side srole trole keys prefer sargs
  local name=$1 side=$2 srole=$3 trole=$4 keys=$5 prefer=$6 sargs=$7
  local disp auth
  if [ "$side" = B ]; then disp=:20; auth=""; else
    [ -n "$RX" ] || { echo "no-R"; return; }
    disp=$RX; auth=$RXAUTH
  fi
  local dir="$OUT/$name.$side"; rm -rf "$dir"; mkdir -p "$dir"
  gone || { echo "stale-windows"; return; }
  # the target maps first, then the source, which takes the keyboard (the same order on both sides)
  local p1="" p2
  local master="Virtual core keyboard"; [ "$side" = B ] && master="xwlbridge-reverse keyboard"
  if [ "$trole" = x-target ]; then p2=$(DISPLAY=$disp XAUTHORITY=$auth GDK_BACKEND=x11 DND_DIAG=${DIAG:+$master} peer x-target "$dir/target")
  else p2=$(GDK_BACKEND=wayland peer wl-target "$dir/target" --prefer "$prefer"); fi
  if wait_ready "$dir/target"; then
    sleep 0.3
    if [ "$srole" = x-source ]; then
      # shellcheck disable=SC2086
      p1=$(DISPLAY=$disp XAUTHORITY=$auth GDK_BACKEND=x11 peer x-source "$dir/source" $sargs)
    else p1=$(GDK_BACKEND=wayland peer wl-source "$dir/source"); fi
  fi
  if [ -z "$p1" ] || ! wait_ready "$dir/source"; then
    kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null
    echo "no-peer (source: $(tail -c 300 "$dir/source.log" 2>/dev/null | tr '\n' ' ') target: $(tail -c 300 "$dir/target.log" 2>/dev/null | tr '\n' ' '))"; return
  fi
  cmd "move	dnd-$srole	120	140"
  cmd "move	dnd-$trole	760	140"
  sleep 0.4
  local sr tr; sr=$(rect "dnd-$srole"); tr=$(rect "dnd-$trole")
  if [ -z "$sr" ] || [ -z "$tr" ]; then
    kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null; echo "no-rect (source [$sr] target [$tr])"; return
  fi
  local sX sY sW sH tX tY tW tH
  read -r sX sY sW sH <<<"$sr"; read -r tX tY tW tH <<<"$tr"
  echo "$sr | $tr" >"$dir/rects"
  local sx=$(( sX + sW / 2 )) sy=$(( sY + sH * 3 / 4 )) tx=$(( tX + tW / 2 )) ty=$(( tY + tH * 3 / 4 ))
  local watcher; watcher=$(active_watch "$disp" "$auth" "$dir/active"); PIDS="$PIDS $watcher"
  local start=0; [ "$side" = B ] && start=$(stat -c %s "$OUT/bridge.log")
  # the gesture and its key releases, in the suite's input session
  local c=(move "$sx" "$sy" sleep 400)
  # shellcheck disable=SC2207
  c+=($(keys_before "$keys"))
  c+=(mark "$name.$side.press" press "$sx" "$sy" sleep 200)
  local i
  for i in $(seq 1 12); do c+=(move $(( sx + (tx - sx) * i / 12 )) $(( sy + (ty - sy) * i / 12 )) sleep 25); done
  c+=(move "$tx" "$ty")
  input "$name.$side.over" "${c[@]}"
  # the drag is over the target once the target has heard of it: on a loaded host its process can be several
  # 100 ms late, and a key pressed before (Escape) meets a drag no target has answered yet, whose action is none
  # (with Shift held, a source that only copies offers nothing: the target hears of no drag, on R as on B)
  [ "$name" = x-x-shift-before-copyonly ] || wait_event "$dir/target" drag-motion ||
    echo "run_dnd_actions.sh: $name.$side: the target heard of no drag in 10 s" >&2
  c=(sleep 200)
  # shellcheck disable=SC2207
  c+=($(keys_mid "$keys"))
  c+=(move "$tx" "$ty" sleep 300 mark "$name.$side.release" release)
  # shellcheck disable=SC2207
  c+=($(keys_after "$keys"))
  c+=(sleep 1100)
  input "$name.$side" "${c[@]}"
  sleep 0.3
  kill $watcher 2>/dev/null
  kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null
  [ "$side" = B ] && tail -c +$((start + 1)) "$OUT/bridge.log" >"$dir/bridge.slice"
  local ld; ld=$(left_down "$disp" "$auth" "$side")
  local f; f=$(summary "$dir" "$srole" "$trole" "$OUT/input.out")
  echo "${f%% ## *} down=$ld ## ${f#* ## }"
}

run_case() { # name srole trole keys [prefer] [source args]
  local name=$1 srole=$2 trole=$3 keys=$4 prefer=${5:-copy} sargs=${6:-}
  [ -n "${ONLY:-}" ] && ! echo ",$ONLY," | grep -q ",$name," && return 0
  local r b
  r=$(run_side "$name" R "$srole" "$trole" "$keys" "$prefer" "$sargs")
  b=$(run_side "$name" B "$srole" "$trole" "$keys" "$prefer" "$sargs")
  row "$name" "$r" "$b"
}

# x4_side NAME SIDE PART TARGET [KEY]: three drags of PART (word, row) out of a GTK 4 X window into TARGET: self (the same
# window), x (another X app's), wl (a native one); the facts: how many arrived, how many had the icon at the pointer
# over the target, and how many painted frames on the way had no icon.  With KEY that key is pressed over the target,
# and the facts say how many icons went before the button was let go.  BEHIND=1: the bridge is held up at each start
x4_side() {
  local name=$1 side=$2 part=$3 target=$4 key=${5:-} went='' lost disp auth="" p1 p2="" dst=dnd-x4 to=entry n o arrived='' icons='' yes log behind=''
  if [ "$side" = B ]; then disp=:20; else
    [ -n "$RX" ] || { echo "no-R"; return; }
    disp=$RX; auth=$RXAUTH
  fi
  [ "$part" = row ] && to=label
  local dir="$OUT/$name.$side"; rm -rf "$dir"; mkdir -p "$dir"
  gone || { echo "stale-windows"; return; }
  [ "$side" = B ] && [ -n "${BEHIND:-}" ] && behind="--behind $BPID"
  # shellcheck disable=SC2086
  p1=$(DISPLAY=$disp XAUTHORITY=$auth GDK_BACKEND=x11 peer g4-window "$dir/source" --title dnd-x4 $behind); log="$dir/source"
  case $target in
    x) p2=$(DISPLAY=$disp XAUTHORITY=$auth GDK_BACKEND=x11 peer g4-window "$dir/target" --title dnd-to) ;;
    wl) p2=$(GDK_BACKEND=wayland peer g4-window "$dir/target" --title dnd-to) ;;
  esac
  [ -z "$p2" ] || { dst=dnd-to; log="$dir/target"; }
  if ! wait_ready "$dir/source" || ! wait_ready "$log"; then
    kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null; echo "no-peer ($(tail -c 300 "$dir/source.log" | tr '\n' ' '))"; return
  fi
  place dnd-x4 100 120; [ -z "$p2" ] || place dnd-to 700 160
  local start=0; [ "$side" = B ] && start=$(stat -c %s "$OUT/bridge.log")
  local sx sy tx ty i step dx dy
  read -r sx sy <<<"$(spot "$dir/source" dnd-x4 "$part")"
  read -r tx ty <<<"$(spot "$log" $dst $to)"
  echo "$sx $sy | $tx $ty" >"$dir/rects"
  # the first 12 pixels towards the target, past GTK's drag threshold
  dx=$(( tx - sx > 12 ? 12 : tx - sx < -12 ? -12 : tx - sx )) dy=$(( ty - sy > 12 ? 12 : ty - sy < -12 ? -12 : ty - sy ))
  lost=$(missing)
  for step in 25 12 6; do
    [ -z "$p2" ] || { n=$(count "$log" reset); kill -USR1 $p2; more "$log" reset "$n"; }
    n=$(count "$dir/source" reset); kill -USR1 $p1; more "$dir/source" reset "$n"
    if [ "$part" = word ]; then
      # (the first clicks on a window that has just come can go astray)
      o=$(count "$dir/source" selected)
      for i in 1 2 3; do input "$name.$side.$step.select$i" move "$sx" "$sy" sleep 50 click sleep 60 click; more "$dir/source" selected "$o" 20 && break; done
    elif [ -n "${BEHIND:-}" ]; then
      # (the same: until the window hears one; a click does nothing to the row)
      o=$(count "$dir/source" pressed)
      for i in 1 2 3; do input "$name.$side.$step.click$i" move "$sx" "$sy" sleep 50 click; more "$dir/source" pressed "$o" 20 && break; done
    fi
    n=$(count "$log" got) o=$(count "$log" over)
    # (no third click: later than GTK's double-click time)
    input "$name.$side.$step.begin" sleep 450 press "$sx" "$sy" sleep 100 move $((sx + dx)) $((sy + dy)) sleep 30 move $((sx + dx)) $((sy + dy + 1))
    icon_at $((sx + dx)) $((sy + dy + 1))
    local c=()
    for i in $(seq 1 14); do c+=(move $(( sx + dx + (tx - sx - dx) * i / 14 )) $(( sy + dy + (ty - sy - dy) * i / 14 )) sleep $step); done
    input "$name.$side.$step.over" "${c[@]}"
    # let go once the target has heard of the drag and then of one more motion (by which the source has its first answer),
    # and the app has moved its icon there
    if more "$log" over "$o"; then o=$(count "$log" over); input "$name.$side.$step.on" move $((tx + 1)) "$ty"; more "$log" over "$o"; fi
    yes=0; icon_at $((tx + 1)) "$ty" && yes=1; icons+=$yes
    [ -z "$key" ] || { input "$name.$side.$step.key" key "$key"; yes=0; no_icon && yes=1; went+=$yes; }
    input "$name.$side.$step" release
    yes=0; more "$log" got "$n" ${key:+20} && yes=1; arrived+=$yes
  done
  sleep 0.2; lost=$(( $(missing) - lost ))
  kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null
  [ "$side" = B ] && tail -c +$((start + 1)) "$OUT/bridge.log" >"$dir/bridge.slice"
  # (an app that ended in between leaves no bridge stopped; and it was held up, in each of the three)
  [ -z "$behind" ] || { kill -CONT "$BPID"; n=$(count "$dir/source" behind); [ "$n" = 3 ] || arrived+="(held up $n times)"; }
  echo "begin=yes arrived=$arrived icon-at-the-pointer=$icons ${key:+gone-at-$key=$went }frames-without-it=$lost down=$(left_down "$disp" "$auth" "$side") ## places=$(tr ' ' , <"$dir/rects")"
}
# place TITLE X Y: moves a window there and sees it there (a move right after the map can be lost, and take a while)
place() { local i; for i in $(seq 8); do cmd "move	$1	$2	$3"; [[ "$(rect "$1")" = "$2 $3 "* ]] && return 0; done; return 1; }
# icon_at X Y: until the desktop's pointer is at X Y with a drag's icon beside it, 2 s at most
icon_at() { local i; for i in $(seq 40); do grep -q "\"pointer\":\[$1,$2\],\"icon\":true" "$OUT/desk.jsonl" && return 0; sleep 0.05; done; return 1; }
no_icon() { local i; for i in $(seq 20); do grep -q '"icons":0,' "$OUT/desk.jsonl" && return 0; sleep 0.05; done; return 1; }
missing() { local n; n=$(grep -o '"missing":[0-9]*' "$OUT/desk.jsonl"); echo "${n#*:}"; }
# spot LOG TITLE PART: where a part of a g4-window peer is on the desktop
spot() {
  python3 - "$1" "$(rect "$2")" "$3" <<'P'
import json, sys
ready = [e for e in map(json.loads, open(sys.argv[1])) if e['event'] == 'ready'][-1]
x, y, w, h = map(int, sys.argv[2].split())
px, py = ready['parts'][sys.argv[3]]
# (a title bar drawn by GNOME or the bridge is above the content)
print(x + px, y + h - ready['size'][1] + py)
P
}
count() { local n; n=$(grep -c "\"event\": \"$2\"" "$1" 2>/dev/null); echo "${n:-0}"; }
# more LOG EVENT N [T]: until LOG has more than N of EVENT, T/20 s at most (5 s)
more() { local i; for i in $(seq "${4:-100}"); do [ "$(count "$1" "$2")" -gt "$3" ] && return 0; sleep 0.05; done; return 1; }
x4_case() { # name part target
  [ -n "${ONLY:-}" ] && ! echo ",$ONLY," | grep -q ",$1," && return 0
  local r b
  r=$(x4_side "$1" R "$2" "$3"); b=$(x4_side "$1" B "$2" "$3")
  row "$1" "$r" "$b"
}

# own_side NAME SIDE: a native text dragged over a dnd_peer.py x-own-window and back, and then dropped on it; after each the
# window has another title and another smallest size: whether the desktop has that title, and keeps that size when the
# window is made smaller
own_side() {
  local name=$1 side=$2 disp auth="" p1 p2 sr tr sX sY sW sH tX tY tW tH sx sy tx ty i c what title least n w h facts=''
  if [ "$side" = B ]; then disp=:20; else
    [ -n "$RX" ] || { echo "no-R"; return; }
    disp=$RX; auth=$RXAUTH
  fi
  local dir="$OUT/$name.$side"; rm -rf "$dir"; mkdir -p "$dir"
  gone || { echo "stale-windows"; return; }
  p2=$(DISPLAY=$disp XAUTHORITY=$auth peer x-own-window "$dir/target"); wait_ready "$dir/target"; sleep 0.3
  p1=$(GDK_BACKEND=wayland peer wl-source "$dir/source")
  if ! wait_ready "$dir/source" || ! wait_ready "$dir/target"; then
    kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null; echo "no-peer ($(tail -c 300 "$dir/target.log" | tr '\n' ' '))"; return
  fi
  place dnd-wl-source 100 140; place dnd-x-own 700 140
  local start=0; [ "$side" = B ] && start=$(stat -c %s "$OUT/bridge.log")
  title=dnd-x-own
  for what in left dropped; do
    sr=$(rect dnd-wl-source) tr=$(rect "$title")
    # (the desktop did not follow the last title: its window is there all the same)
    [ -n "$tr" ] || tr=$(rect dnd-x-own)
    read -r sX sY sW sH <<<"$sr"; read -r tX tY tW tH <<<"$tr"; echo "$sr | $tr" >>"$dir/rects"
    sx=$((sX + sW / 2)) sy=$((sY + sH * 3 / 4)) tx=$((tX + tW / 2)) ty=$((tY + tH * 3 / 4))
    c=(move "$sx" "$sy" sleep 400 press "$sx" "$sy" sleep 200)
    for i in $(seq 1 12); do c+=(move $((sx + (tx - sx) * i / 12)) $((sy + (ty - sy) * i / 12)) sleep 25); done
    n=$(count "$dir/target" over)
    input "$name.$side.$what.over" "${c[@]}"
    more "$dir/target" over "$n" || facts+="$what-over=NO "
    c=(sleep 200)
    [ $what = dropped ] || for i in $(seq 11 -1 0); do c+=(move $((sx + (tx - sx) * i / 12)) $((sy + (ty - sy) * i / 12)) sleep 25); done
    n=$(count "$dir/target" said)
    input "$name.$side.$what" "${c[@]}" release
    more "$dir/target" said "$n" || facts+="$what=NO "
    title="dnd-x-own $what"
    for i in $(seq 20); do [ -n "$(rect "$title")" ] && break; sleep 0.1; done
    if [ -n "$(rect "$title")" ]; then facts+="$what-title=yes "; else facts+="$what-title=NO "; title=dnd-x-own; [ -n "$(rect "$title")" ] || title='dnd-x-own left'; fi
    cmd "size	$title	200	150"; sleep 0.7
    least=380; [ $what = dropped ] && least=420
    read -r _ _ w h <<<"$(rect "$title")"
    if [ "${w:-0}" -ge $least ]; then facts+="$what-least-size=yes "; else facts+="$what-least-size=NO(${w:-}x${h:-}) "; fi
  done
  kill $p1 $p2 2>/dev/null; wait $p1 $p2 2>/dev/null
  [ "$side" = B ] && tail -c +$((start + 1)) "$OUT/bridge.log" >"$dir/bridge.slice"
  echo "begin=$(grep -q '"drag-begin"' "$dir/source" && echo yes || echo NO) ${facts}text=$(grep '"got"' "$dir/target" | grep -o '"text": "[^"]*"' | cut -d'"' -f4 | tr ' ' _) down=$(left_down "$disp" "$auth" "$side") ## places=$(tr '\n ' ';,' <"$dir/rects")"
}

x4_case x4-word-self word self
x4_case x4-row-self row self
x4_case x4-word-x word x
x4_case x4-word-wl word wl
x4_case x4-row-wl row wl
BEHIND=1 x4_case x4-row-x-behind row x
if [ -z "${ONLY:-}" ] || echo ",$ONLY," | grep -q ",x4-word-wl-escape,"; then
  r=$(x4_side x4-word-wl-escape R word wl Escape)
  row x4-word-wl-escape "begin=yes arrived=000 icon-at-the-pointer=111 gone-at-Escape=111 frames-without-it=0 down=none ## wanted; GNOME's own Xwayland: $r" \
    "$(x4_side x4-word-wl-escape B word wl Escape)"
fi
if [ -z "${ONLY:-}" ] || echo ",$ONLY," | grep -q ",wl-x-own-window,"; then
  r=$(own_side wl-x-own-window R)
  row wl-x-own-window "$r" "$(own_side wl-x-own-window B)"
fi
for k in plain shift-before shift-before-letgo shift-mid shift-letgo ctrl-mid alt-mid escape ctrl-before-shift-tap; do
  run_case "x-x-$k" x-source x-target "$k"
done
run_case x-x-shift-before-copyonly x-source x-target shift-before copy "--actions copy"
run_case x-wl-copy x-source wl-target plain copy
run_case x-wl-move x-source wl-target plain move
run_case x-wl-shift x-source wl-target shift-mid copy
run_case x-wl-escape x-source wl-target escape copy
run_case wl-x-plain wl-source x-target plain
run_case wl-x-shift wl-source x-target shift-mid
run_case wl-x-escape wl-source x-target escape
echo "passed $PASS, failed $FAIL, differ by design $DESIGNED"

# MEASURE: x-x-escape REPEAT more times on B; one dispatch = the `cancelled` line and the drag-ending
# keyboard enter carrying evdev 1 have the same dispatch number in the bridge's log
if [ "${REPEAT:-0}" -gt 0 ]; then
  one=0 ran=0
  for n in $(seq 1 "$REPEAT"); do
    f=$(run_side "x-x-escape-$n" B x-source x-target escape copy "")
    case $f in begin=yes*) ;; *) echo "escape run $n: no drag ($f)"; continue ;; esac
    ran=$((ran+1))
    v=$(python3 - "$OUT/x-x-escape-$n.B/bridge.slice" <<'P'
import re, sys
cancelled, enters = None, []
for line in open(sys.argv[1], errors='replace'):
    m = re.search(r'dispatch (\d+) wl_data_source cancelled', line)
    if m and cancelled is None: cancelled = int(m.group(1))
    m = re.search(r'dispatch (\d+) wl_keyboard enter \S+ \(serial \d+\) keys \[([^\]]*)\]', line)
    if m: enters.append((int(m.group(1)), [int(k) for k in m.group(2).replace(',', ' ').split()]))
esc = [n for n, keys in enters if 1 in keys]
print('one' if cancelled is not None and cancelled in esc else f'split cancelled={cancelled} esc-enters={esc}')
P
)
    echo "escape run $n: $v; $f"
    [ "$v" = one ] && one=$((one+1))
  done
  echo "MEASURE escape: cancelled and the KEY_ESC enter in one dispatch in $one of $ran runs"
fi
[ "$FAIL" = 0 ]
