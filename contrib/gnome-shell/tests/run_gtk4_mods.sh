#!/bin/bash
# What a GTK 4 app on X11 hears of the keyboard's state in a shown window, against the same app on GNOME's own
# Xwayland in the same session: a headless gnome-shell (GNOME 49/50) with the input sources us and de, the bridge given
# as $1 with -showwindows on the engine given as $2 (xvnc by default), and a person's keys, pointer and drags sent
# through one RemoteDesktop session (ct_input.py). GTK 4 asks for the keyboard's state events right after its leader
# window, which is override-redirect, and so always before the bridge has given it the shown windows' keyboard: the
# bridge gives it that keyboard then and sends it those events (src/xvfb/reverse/latekbd.rs). The same steps run on R
# (GNOME's Xwayland), then on B (the bridge's display), and what the clients say (gtk4_mods_probe.py: GdkDevice's
# modifier-state, Caps and Num Lock and layout, GtkEventControllerKey's `modifiers`, the keys with their states, a
# password entry's Caps Lock warning, the actions a drag source selects and a drop target is offered) must be the same,
# step by step:
#   shift, ctrl, alt   held and let go in the focused window; fast: Shift+a at typing speed
#   caps, num          Caps Lock and Num Lock on, a key, and off
#   over               Shift held over the window while a native (Wayland) window has the keyboard
#   caps-away          Caps Lock turned on in the native window, then back to the app
#   layout             the input source switched to de and back, a key in each
#   drag-MOD(-letgo)   a drag from one GTK 4 window to the other: over the target, then the modifier pressed (or let
#                      go) with the pointer still, then the drop
#   wl-shift, to-wl    the same with a native window as the source, and as the target
# The same person can be at a VNC viewer: its server types and drags with XTest on the display's core devices, which the
# bridge sends to the desktop, whose keys then come back to the app. The app is to hear each change once all the same, so
# these steps are typed on R by the person at the desktop and on B by such a viewer (gtk4_mods_probe.py viewer):
#   v-shift ... v-num  the steps above; v-burst: Shift+a and b in one write
#   v-locks            the person turned Caps Lock on, the viewer holds Shift, turns it off and on, the person off
#   v-away, v-overview the viewer's Shift and Caps Lock while a native window has the keyboard, and GNOME's overview
#   v-kept             Caps Lock by a program whose keys the bridge keeps on its display, then the person's Shift
#   v-drag-MOD         the drags above
# XTEST=1 types them with XTest on R too (a third line, X: the X server tells its clients at once).
# and on B alone, against R's `shift`, `fast` and `caps`: the app after the bridge's agent was killed and came back (restart),
# two started before the bridge, which are up before its window thread takes the first window (the desktop is stopped
# meanwhile), and one started with it (early: early1, early2, with). ONLY=a,b runs the named steps (a drag by its name; restart and early need shift, fast, caps).
#
# Run it in a container or VM with gnome-shell, the engine, PyGObject with GTK 4 and libei, never inside your own
# desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none --tmpfs /tmp:exec -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_gtk4_mods.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there. Exit status: 0 when every step is as on R. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_gtk4_mods.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_gtk4_mods.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3 xkill pipewire wireplumber; do
  command -v $t >/dev/null || { echo "run_gtk4_mods.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import gi; gi.require_version("Gtk","4.0")' 2>/dev/null || { echo "run_gtk4_mods.sh: GTK 4 PyGObject is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_gtk4_mods.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_gtk4_mods.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) PYTHONDONTWRITEBYTECODE=1; chmod 700 "$XDG_RUNTIME_DIR"
export LANG=C.UTF-8; unset LC_ALL WAYLAND_DISPLAY DISPLAY XMODIFIERS GTK_IM_MODULE
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""; trap 'kill -CONT ${GS:-} 2>/dev/null; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as Keyboard from 'resource:///org/gnome/shell/ui/status/keyboard.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
// over D-Bus (org.test.Probe): Switch(index) changes the input source as Super+Space does, Activate(title) is the
// person clicking that window (and ends the overview, which Overview() opens), Move(title, x, y) places it, Started() says whether the shell's start is over (it ends
// in the overview, which takes the keys and the pointer); the desktop's windows are written to desk.jsonl
const IFACE = '<node><interface name="org.test.Probe">' +
    '<method name="Switch"><arg type="u" direction="in"/><arg type="s" direction="out"/></method>' +
    '<method name="Activate"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>' +
    '<method name="Overview"><arg type="b" direction="out"/></method>' +
    '<method name="Move"><arg type="s" direction="in"/><arg type="i" direction="in"/><arg type="i" direction="in"/>' +
    '<arg type="b" direction="out"/></method>' +
    '<method name="Started"><arg type="b" direction="out"/></method></interface></node>';
const find = title => global.get_window_actors().map(a => a.meta_window).find(w => w.get_title() === title);
export default class Probe extends Extension {
    Switch(index) {
        const m = Keyboard.getInputSourceManager();
        m.inputSources[index].activate(true);
        return m.currentSource ? m.currentSource.index + ':' + m.currentSource.id : 'none';
    }
    Activate(title) {
        const w = find(title);
        if (!w)
            return false;
        Main.overview.hide();
        Main.activateWindow(w);
        return true;
    }
    Overview() {
        Main.overview.show();
        return true;
    }
    Started() {
        return !Main.layoutManager._startingUp;
    }
    Move(title, x, y) {
        const w = find(title);
        w?.move_frame(true, x, y);
        return !!w;
    }
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/test/Probe');
        this._own = Gio.bus_own_name(Gio.BusType.SESSION, 'org.test.Probe', 0, null, null, null);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 80, () => {
            GLib.file_set_contents('$OUT/desk.jsonl', global.get_window_actors().map(a => a.meta_window).map(w => {
                const r = w.get_frame_rect();
                // (input goes to the overview while it is there, though a window has the focus)
                const focus = w.has_focus() && Main.actionMode === Shell.ActionMode.NORMAL && !Main.overview.visible;
                return JSON.stringify({title: w.get_title(), focus, x: r.x, y: r.y, w: r.width,
                    h: r.height});
            }).join('\n') + '\n');
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id);
        this._dbus.unexport();
        Gio.bus_unown_name(this._own);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.desktop.input-sources sources "[('xkb', 'us'), ('xkb', 'de')]"
# (the pointer starts at 0,0: its first motion can open the overview again, which takes the keys)
gsettings set org.gnome.desktop.interface enable-hot-corners false
# (the bridge's session with the desktop, which a viewer's keys go through, has a screen cast)
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
x_listening >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & GS=$!; PIDS="$PIDS $GS"
for i in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && break; sleep 0.1
done
[ -n "$RX" ] || { echo "run_gtk4_mods.sh: gnome-shell has no Xwayland" >&2; exit 2; }
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
for n in org.xwlbridge.Windows org.test.Probe; do
  for i in $(seq 300); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
    -m org.freedesktop.DBus.GetNameOwner $n >/dev/null 2>&1 && break; sleep 0.1; done
done
for i in $(seq 600); do gdbus call --session -d org.test.Probe -o /org/test/Probe -m org.test.Probe.Started 2>/dev/null |
  grep -q true && break; sleep 0.1; done
mkfifo "$OUT/input.fifo"
python3 "$HERE/ct_input.py" --serve <"$OUT/input.fifo" >"$OUT/input.out" 2>"$OUT/ct_input.log" & PIDS="$PIDS $!"
exec 7>"$OUT/input.fifo"
for i in $(seq 300); do grep -q '^ready' "$OUT/input.out" 2>/dev/null && break; sleep 0.1; done
grep -q '^ready' "$OUT/input.out" || { echo "run_gtk4_mods.sh: the input session did not start: $(tail -3 "$OUT/ct_input.log")" >&2; exit 2; }
bridge() {
  "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >>"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"; }
# (its display, and the desktop's keymap on it)
bridge_ready() {
  bridge_up 20
  for i in $(seq 300); do grep -q "loaded the desktop's keymap" "$OUT/bridge.log" && break; sleep 0.1; done; sleep 2; }

N=0
input() { N=$((N + 1)); echo "$* mark i$N" >&7
  for i in $(seq 600); do grep -q "^mark i$N " "$OUT/input.out" && return 0; sleep 0.05; done
  echo "run_gtk4_mods.sh: the input '$*' did not end" >&2; return 1; }
# viewer SIDE CHAIN...: the viewer of that side's display does it
declare -A VFD
viewer() { local side=$1 i; shift; N=$((N + 1)); echo "$* mark i$N" >&"${VFD[$side]}"
  for i in $(seq 600); do grep -q "^mark i$N " "$OUT/viewer.$side.out" && return 0; sleep 0.05; done
  echo "run_gtk4_mods.sh: the viewer's '$*' did not end: $(tail -1 "$OUT/viewer.$side.err")" >&2; return 1; }
# typed CHAIN...: by the person at the desktop, or by the viewer of side $BY
typed() { if [ -n "${BY:-}" ]; then viewer "$BY" "$@"; else input "$@"; fi; }
probe() { gdbus call --session -d org.test.Probe -o /org/test/Probe -m "org.test.Probe.$1" "${@:2}" >/dev/null 2>&1; }
size() { stat -c %s "$1" 2>/dev/null || echo 0; }
# client NAME SIDE [WAITFILE]: starts it; its log is $OUT/NAME.SIDE
client() { local name=$1 side=$2; shift 2
  local cmd=(python3 "$HERE/gtk4_mods_probe.py" client "g4-$name-$side" "$OUT/$name.$side" "$@")
  case $side in
    R) env -u WAYLAND_DISPLAY DISPLAY=":$RX" XAUTHORITY="$RXAUTH" GDK_BACKEND=x11 "${cmd[@]}" >>"$OUT/$name.$side.err" 2>&1 & ;;
    B) env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 GDK_BACKEND=x11 "${cmd[@]}" >>"$OUT/$name.$side.err" 2>&1 & ;;
    W) GDK_BACKEND=wayland "${cmd[@]}" >>"$OUT/$name.$side.err" 2>&1 & ;;
  esac
  PIDS="$PIDS $!"; }
# on_display SIDE COMMAND...: with that side's X display
on_display() { local side=$1; shift
  case $side in
    R) env -u WAYLAND_DISPLAY DISPLAY=":$RX" XAUTHORITY="$RXAUTH" "$@" ;;
    B) env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 "$@" ;;
  esac; }
# listener SIDE, start_viewer SIDE: gtk4_mods_probe.py listen and viewer there
listener() { on_display "$1" python3 "$HERE/gtk4_mods_probe.py" listen "$OUT/raw.$1" >>"$OUT/raw.$1.err" 2>&1 & PIDS="$PIDS $!"; ready "raw.$1"; }
start_viewer() { local side=$1 i; xtest_client "$side" "$side" x0vncserver asks
  # the bridge's session with the desktop starts for it
  [ "$side" = R ] || for i in $(seq 600); do grep -q 'gnome: input devices ready' "$OUT/bridge.log" && break; sleep 0.1; done
  viewer "$side" key Shift_L sleep 500; }
# xtest_client NAME SIDE PROGRAM [asks]: `viewer NAME` types there with XTest from then on, as PROGRAM
xtest_client() { local name=$1 side=$2 fd i; ln -sf "$HERE/gtk4_mods_probe.py" "$OUT/$3"; mkfifo "$OUT/viewer.$name.fifo"
  on_display "$side" python3 "$OUT/$3" viewer ${4:-} <"$OUT/viewer.$name.fifo" >"$OUT/viewer.$name.out" 2>"$OUT/viewer.$name.err" & PIDS="$PIDS $!"
  exec {fd}>"$OUT/viewer.$name.fifo"; VFD[$name]=$fd
  for i in $(seq 300); do grep -q '^ready' "$OUT/viewer.$name.out" 2>/dev/null && break; sleep 0.1; done; }
ready() { local i; for i in $(seq 600); do grep -q '"event": "ready"' "$OUT/$1" 2>/dev/null && return 0; sleep 0.1; done
  echo "run_gtk4_mods.sh: $1 did not start: $(tail -c 300 "$OUT/$1.err")" >&2; return 1; }
rect() { python3 - "$OUT/desk.jsonl" "$1" <<'P'
import json, sys
for line in open(sys.argv[1]):
    try: r = json.loads(line)
    except ValueError: continue
    if r.get('title') == sys.argv[2]:
        print(r['x'], r['y'], r['w'], r['h']); break
P
}
# place TITLE X Y: until the desktop has it there
place() { local i r; for i in $(seq 50); do probe Move "$1" "$2" "$3"; sleep 0.1; r=$(rect "$1"); [ "${r% * *}" = "$2 $3" ] && return 0; done
  echo "run_gtk4_mods.sh: $1 is at [$r], not at $2 $3" >&2; return 1; }
# focus NAME SIDE: until the desktop has the keyboard on it and GTK knows (its X window can get the focus later)
focus() { local i t="g4-$1-$2"; for i in $(seq 100); do
    [ $((i % 20)) = 0 ] && [ "$1" != w ] && probe Activate g4-w-W && sleep 0.3
    [ $((i % 20)) -le 1 ] && probe Activate "$t"; sleep 0.1
    grep -q "\"title\":\"$t\",\"focus\":true" "$OUT/desk.jsonl" 2>/dev/null &&
      grep '"event": "active"' "$OUT/$1.$2" | tail -1 | grep -q '"now": true' && return 0; done
  echo "run_gtk4_mods.sh: $t did not get the focus" >&2; return 1; }
# quiet FILE...: until none of the logs has grown for 0.6 s (10 s at most)
quiet() { local i a b same=0; a=$(for f in "$@"; do size "$f"; done)
  for i in $(seq 100); do sleep 0.1; b=$(for f in "$@"; do size "$f"; done)
    if [ "$a" = "$b" ]; then same=$((same + 1)); [ $same -ge 6 ] && return 0; else same=0 a=$b; fi; done; }
want() { [ -z "${ONLY:-}" ] || echo ",$ONLY," | grep -q ",$1,"; }
FROM=()
begin() { local f; FROM=(); quiet "$@"; for f in "$@"; do FROM+=("$(size "$f")"); done; }
# record SIDE STEP LOG...: the clients' lines since begin, and begins the next step
record() { local side=$1 step=$2 f i=0 line; shift 2; quiet "$@"; line="$side $step"
  for f in "$@"; do line="$line $f:${FROM[$i]}:$(size "$f")"; i=$((i + 1)); done
  echo "$line" >>"$OUT/steps"; FROM=(); for f in "$@"; do FROM+=("$(size "$f")"); done; }
hold() { typed keydown "$1" sleep 400 keyup "$1" sleep 200; }

# the steps in the focused window of client $1 of side $2; the step names get $3 before them
in_window() { local a="$OUT/$1.$2" side=${AS:-$2} p=${3:-} logs
  logs=("$a"); case $p in ''|v-) logs+=("$OUT/raw.$2") ;; esac
  focus "$1" "$2" || return
  input move 5 710 sleep 100 key Shift_L sleep 300
  begin "${logs[@]}"
  for s in ${STEPS_IN:-shift ctrl alt fast caps num}; do
    case $p in ''|v-) want "$p$s" || continue ;; esac
    case $s in
      shift) hold Shift_L ;; ctrl) hold Control_L ;; alt) hold Alt_L ;;
      fast) typed keydown Shift_L key a keyup Shift_L key b sleep 200 ;;
      burst) if [ -n "${BY:-}" ]; then typed burst +Shift_L +a -a -Shift_L +b -b sleep 300; else typed keydown Shift_L key a keyup Shift_L key b sleep 200; fi ;;
      caps) typed key Caps_Lock sleep 300 key a sleep 300 key Caps_Lock sleep 300 ;;
      num) typed key Num_Lock sleep 300 key a sleep 300 key Num_Lock sleep 300 ;;
    esac
    record "$side" "$p$s" "${logs[@]}"
  done; }
# the viewer's steps: typed on side $1 by $BY, recorded as side $2
viewer_steps() { local d=$1 as=$2 a="$OUT/a.$1" raw="$OUT/raw.$1"
  AS=$as STEPS_IN="shift ctrl alt fast burst caps num" in_window a "$d" v-
  # (XTest on GNOME's own Xwayland is no input of the desktop's: no locks there, and no pointer)
  [ "$as" = X ] && return
  if want v-locks; then
    focus a "$d"; input move 5 710 sleep 200; begin "$a" "$raw"
    input key Caps_Lock sleep 300; record "$as" v-locks:on "$a" "$raw"
    hold Shift_L; record "$as" v-locks:shift "$a" "$raw"
    typed key Caps_Lock sleep 300; record "$as" v-locks:off "$a" "$raw"
    typed key Caps_Lock sleep 300; record "$as" v-locks:again "$a" "$raw"
    hold Control_L; record "$as" v-locks:ctrl "$a" "$raw"
    input key Caps_Lock sleep 300; record "$as" v-locks:over "$a" "$raw"
  fi
  if want v-away; then
    focus w W; input move 5 710 sleep 200; begin "$a" "$raw"
    hold Shift_L; record "$as" v-away:shift "$a" "$raw"
    typed key Caps_Lock sleep 3000; focus a "$d"; input sleep 400 key a sleep 200; record "$as" v-away:caps "$a" "$raw"
    focus w W; typed key Caps_Lock sleep 300; focus a "$d"; input sleep 400 key a sleep 200; record "$as" v-away:caps-off "$a" "$raw"
  fi
  if want v-overview; then
    focus a "$d"; input move 5 710 sleep 200; begin "$a" "$raw"
    probe Overview; sleep 1.5; typed key Caps_Lock sleep 3000; focus a "$d"; input sleep 400 key a sleep 200; record "$as" v-overview:caps "$a" "$raw"
    typed key Caps_Lock sleep 300; record "$as" v-overview:off "$a" "$raw"
  fi
  if want v-kept; then
    focus a "$d"; input move 5 710 sleep 200; begin "$a" "$raw"
    if [ "$d" = B ]; then xtest_client tray B xembedsniproxy; viewer tray key Caps_Lock sleep 2500; fi
    input keydown Shift_L sleep 300 keyup Shift_L sleep 300; record "$as" v-kept "$a" "$raw"
    [ "$d" = R ] || viewer tray key Caps_Lock sleep 300
  fi
  AS=$as drag "$d" v-drag-shift a "$d" b "$d" Shift_L
  AS=$as drag "$d" v-drag-ctrl a "$d" b "$d" Control_L; }
# drag SIDE NAME FROMCLIENT FROMSIDE TOCLIENT TOSIDE MOD [letgo]
drag() { local side=${AS:-$1} name=$2 s="$OUT/$3.$4" t="$OUT/$5.$6" mod=$7 how=${8:-press} r x y tx ty i c on
  want "$name" || return 0
  read -r x y _ <<<"$(rect "g4-$3-$4")"; read -r tx ty _ <<<"$(rect "g4-$5-$6")"
  x=$((x + 105)) y=$((y + 130)) tx=$((tx + 315)) ty=$((ty + 130))
  begin "$s" "$t"; on=${FROM[1]}
  c=(move $x $y sleep 300); [ $how = letgo ] && c+=(keydown "$mod" sleep 200)
  c+=(press $x $y sleep 200); for i in $(seq 12); do c+=(move $((x + (tx - x) * i / 12)) $((y + (ty - y) * i / 12)) sleep 25); done
  # (a step on, once the target has heard of the drag: GTK 4 refuses the first position it gets, until it has the types)
  typed "${c[@]}" move $((tx - 6)) $ty sleep 300 move $tx $ty
  for i in $(seq 200); do tail -c +$((on + 1)) "$t" | grep -q drop-enter && break; sleep 0.05; done
  record "$side" "$name:over" "$s" "$t"
  if [ $how = letgo ]; then typed keyup "$mod" sleep 300; else typed keydown "$mod" sleep 300; fi
  record "$side" "$name:$how" "$s" "$t"
  c=(release sleep 300); [ $how = letgo ] || c+=(keyup "$mod" sleep 200)
  typed "${c[@]}"; record "$side" "$name:drop" "$s" "$t"; }

side() { local d=$1 a b
  client a "$d"; ready "a.$d" || return; client b "$d"; ready "b.$d" || return
  listener "$d" || return
  a=$OUT/a.$d b=$OUT/b.$d
  place "g4-a-$d" 60 100; place "g4-b-$d" 660 100
  in_window a "$d"
  if want over; then
    focus w W; input move 200 200 sleep 300; begin "$a"
    input keydown Shift_L sleep 300 move 205 205 sleep 300 keyup Shift_L sleep 300 move 200 200 sleep 200; record "$d" over "$a"
  fi
  if want caps-away; then
    focus w W; input move 5 710 sleep 200; begin "$a"
    input key Caps_Lock sleep 300; focus a "$d"; input sleep 400 key a sleep 200; record "$d" caps-away:on "$a"
    focus w W; input key Caps_Lock sleep 300; focus a "$d"; input sleep 400 key a sleep 200; record "$d" caps-away:off "$a"
  fi
  if want layout; then
    focus a "$d"; input move 5 710 sleep 200; begin "$a"
    probe Switch 1; sleep 1; input key y sleep 200; record "$d" layout:de "$a"
    probe Switch 0; sleep 1; input key y sleep 200; record "$d" layout:us "$a"
  fi
  drag "$d" drag-shift a "$d" b "$d" Shift_L
  drag "$d" drag-ctrl a "$d" b "$d" Control_L
  drag "$d" drag-shift-letgo a "$d" b "$d" Shift_L letgo
  drag "$d" drag-ctrl-letgo a "$d" b "$d" Control_L letgo
  drag "$d" wl-shift w W b "$d" Shift_L
  drag "$d" to-wl a "$d" w W Shift_L
  if [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *,v-* ]]; then
    if [ $d = R ]; then
      viewer_steps R R
      if [ -n "${XTEST:-}" ]; then start_viewer R; BY=R viewer_steps R X; fi
    else start_viewer B; BY=B viewer_steps B B; fi
  fi
}

# (mutter makes the session's keyboard at its first key, and a window that had the focus before may get no keys from it)
input move 640 700 sleep 200 key Shift_L sleep 500
client w W; ready w.W || exit 2
place g4-w-W 360 430
bridge; bridge_ready
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R :$RX; B :20; GTK $(grep -m1 -o '"gtk": "[0-9.]*"' "$OUT/w.W" | cut -d'"' -f4); load $(cut -d' ' -f1 /proc/loadavg)"
echo "bridge sha256 $(sha256sum "$BRIDGE" | cut -d' ' -f1)"
# the steps shift, fast and caps for client $1 of B as they are, against R's: $1-shift, $1-fast and $1-caps
as_on_r() { local n=$1 c=${2:-$1} s line
  for s in shift fast caps; do line=$(grep "^R $s " "$OUT/steps" | sed 's/ [^ ]*\/raw\.[^ ]*//'); echo "R $n-$s ${line#R * }" >>"$OUT/steps"; done
  STEPS_IN="shift fast caps" in_window "$c" B "$n-"; }
for d in R B; do
  side $d
  if [ $d = B ] && want restart; then
    # the bridge's agent killed as an X client can (run_agent_restart.sh), and with it the RECORD context that saw what
    # the running app asked for
    n=$(grep -c 'record facts: following' "$OUT/bridge.log")
    read -r w _ < <(env -u XAUTHORITY DISPLAY=:20 python3 "$HERE/restart_probe.py" focus)
    env -u XAUTHORITY DISPLAY=:20 xkill -id "$w" >"$OUT/xkill.log" 2>&1
    for i in $(seq 300); do [ "$(grep -c 'record facts: following' "$OUT/bridge.log")" -gt "$n" ] && break; sleep 0.1; done
    [ $i -lt 300 ] || echo "run_gtk4_mods.sh: the agent did not restart: $(tail -1 "$OUT/xkill.log")" >&2
    sleep 2; as_on_r restart a
  fi
  # (what ran on R is not to be in B's way)
  pkill -f "g4-[ab]-$d" 2>/dev/null; sleep 1
done
# apps that are there before the bridge: they wait for its display, and open it at once
if want early; then
  kill $BPID; wait $BPID 2>/dev/null
  for i in $(seq 100); do x_up 20 || break; sleep 0.1; done
  mv "$OUT/bridge.log" "$OUT/bridge.1.log"
  for n in early1 early2; do client $n B "$OUT/open"; done
  sleep 3; bridge
  # they come in when the bridge's RECORD context runs (it names each client it sees), and its window thread waits for a
  # desktop that is busy until they are up
  for i in $(seq 1500); do grep -q 'xvfb: X client 0x' "$OUT/bridge.log" && break; sleep 0.02; done
  kill -STOP $GS; touch "$OUT/open"; client with B
  for n in early1 early2; do ready $n.B; done
  kill -CONT $GS; grep -q 'record facts: following' "$OUT/bridge.log" && echo "(early: the window thread was there first)"
  bridge_ready
  for n in early1 early2 with; do ready $n.B; as_on_r $n; done
fi
kill $BPID 2>/dev/null
# what differs by design, as in run_dnd_actions.sh: Control pressed or let go during a drag of an X app is not mirrored
# into X (GNOME's drag action is a copy with it and without; a viewer's is on the core keyboard, and its state is heard),
# and over a native target the bridge has GNOME's own rule, where the modifier changes the action at once (on R, with
# the X source's next motion). And of a viewer's keys: the X server tells of them before they are typed at the desktop, so
# the state is ahead of letters typed in one write, and of the desktop's keyboard coming back; and where the locks are not
# the same at the desktop and on the core keyboard, its event has the core keyboard's, and the right ones follow at once
D=drag-ctrl:press,drag-ctrl:drop,drag-ctrl-letgo:letgo,drag-ctrl-letgo:drop,to-wl:press,to-wl:drop
D=$D,v-drag-ctrl:press=modifier-state,v-drag-ctrl:drop=modifier-state,v-burst=modifier-state+events,v-away:shift
D=$D,v-away:caps-off=modifier-state+caps-lock-state+events,v-kept=last
for s in shift off again ctrl; do D=$D,v-locks:$s=last; done
python3 "$HERE/gtk4_mods_probe.py" compare "$OUT/steps" "$D"
