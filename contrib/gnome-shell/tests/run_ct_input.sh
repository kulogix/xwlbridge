#!/bin/bash
# Proves that real pointer and keyboard input reaches both a native GTK 4 window and an X client
# on GNOME's own Xwayland in a headless gnome-shell 50 (the container's input path):
# ct_input.py creates a RemoteDesktop session, takes its ConnectToEIS socket, drives the virtual
# absolute pointer with libei (through ctypes) and types through NotifyKeyboardKeysym.  A click at a
# known desktop position must arrive at the window-local position (+-0), a title-bar drag must move
# the window by the dragged distance, and a key must reach the focused window.  Run it inside a
# scratch session bus, as run_bridge_sync.sh does:
#
#   dbus-run-session -- bash contrib/gnome-shell/tests/run_ct_input.sh
#
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
for t in gnome-shell python3; do
  command -v $t >/dev/null || { echo "run_ct_input.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_ct_input.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_ct_input.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
echo '{"uuid": "probe@test", "name": "probe", "description": "input test probe", "shell-version": ["49", "50"]}' \
  >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const row = w => { const r = w.get_frame_rect();
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
        focus: w.has_focus(), max: w.is_maximized()}); };
export default class Probe extends Extension {
    enable() {
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            const wins = global.display.sort_windows_by_stacking(global.get_window_actors().map(a => a.meta_window));
            GLib.file_set_contents('$OUT/desk.jsonl', wins.map(row).join('\n') + '\n');
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (ok) {
                    GLib.unlink('$OUT/cmd');
                    const [verb, title, a, b] = new TextDecoder().decode(c).trim().split(' ');
                    const w = wins.find(w => w.get_title() === title);
                    if (w && verb === 'move') w.move_frame(true, +a, +b);
                    if (w && verb === 'raise') w.activate(global.get_current_time());
                }
            } catch (e) {}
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
gsettings set org.gnome.shell enabled-extensions "['probe@test']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & SP=$!; PIDS="$PIDS $SP"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.gnome.Shell >/dev/null 2>&1 && break; sleep 0.1; done
# GNOME starts its own Xwayland as a child of gnome-shell; its display number is not fixed
GNOME_DISPLAY=; GNOME_XAUTHORITY=
for i in $(seq 100); do
  XPID=$(pgrep -P "$SP" -x Xwayland | head -1)
  if [ -n "$XPID" ]; then
    read -r GNOME_DISPLAY GNOME_XAUTHORITY <<<"$(tr '\0' '\n' </proc/"$XPID"/cmdline |
      awk '/^:[0-9]+$/{d=$0} /mutter-Xwaylandauth/{a=$0} END{print d, a}')"
    [ -n "$GNOME_DISPLAY" ] && break
  fi
  sleep 0.1
done
[ -n "$GNOME_DISPLAY" ] || { echo "run_ct_input.sh: GNOME's Xwayland did not start" >&2; exit 2; }
echo "GNOME's Xwayland is $GNOME_DISPLAY (auth $GNOME_XAUTHORITY)"
python3 "$HERE/ct_clients.py" gtk4 "$OUT/gtk.jsonl" ctgtk >"$OUT/gtk.log" 2>&1 & PIDS="$PIDS $!"
env -u WAYLAND_DISPLAY DISPLAY="$GNOME_DISPLAY" XAUTHORITY="$GNOME_XAUTHORITY" \
  python3 "$HERE/ct_clients.py" x11 "$OUT/x11.jsonl" ctx11 >"$OUT/x11.log" 2>&1 & PIDS="$PIDS $!"
desk() { python3 - "$OUT/desk.jsonl" "$@" <<'PY'
import json, sys
try:
    rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
except FileNotFoundError:
    rows = []
row = next((r for r in rows if r['title'] == sys.argv[2]), {})
print(','.join(str(row.get(k)) for k in sys.argv[3:]))
PY
}
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 0.5; }
place() { local title=$1 x=$2 y=$3 i got; for i in $(seq 20); do
    cmd move "$title" "$x" "$y"; got=$(desk "$title" x y); [ "$got" = "$x,$y" ] && return 0; done
  echo "run_ct_input.sh: cannot move $title to $x,$y (it is at $got)" >&2; return 1; }
lastgeo() { python3 - "$1" <<'PY'
import json, sys
try:
    rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
except FileNotFoundError:
    rows = []
g = next((r for r in reversed(rows) if r['kind'] == 'geometry'), {})
print(g.get('width', '?'), g.get('height', '?'))
PY
}
lastevent() { python3 - "$1" "$2" <<'PY'
import json, sys
try:
    rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
except FileNotFoundError:
    rows = []
e = next((r for r in reversed(rows) if r['kind'] == sys.argv[2]), None)
if e is None:
    print('none')
elif sys.argv[2] == 'press' or sys.argv[2] == 'release':
    print(f"{e.get('button')},{int(e.get('x'))},{int(e.get('y'))}")
elif sys.argv[2] == 'key':
    print(e.get('key'))
PY
}
for i in $(seq 100); do
  [ -n "$(desk ctgtk title)" ] && [ -n "$(desk ctx11 title)" ] && break
  sleep 0.1
done
[ -n "$(desk ctgtk title)" ] && [ -n "$(desk ctx11 title)" ] || {
  echo "run_ct_input.sh: the clients did not appear on the desktop" >&2
  tail -20 "$OUT/gtk.log" "$OUT/x11.log" >&2; exit 2
}
for i in $(seq 100); do grep -q '"kind": "mapped"' "$OUT/gtk.jsonl" && break; sleep 0.1; done
sleep 1
place ctgtk 120 160 || exit 2
place ctx11 560 160 || exit 2
sleep 1
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
# content origin = frame origin + the title bar above it (and /2 side border), as in run_bridge_sync.sh
origin() { local title=$1 log=$2; local fx fy fw fh cw ch fm fh_
  IFS=, read -r fx fy fw fh <<<"$(desk "$title" x y w h)"
  read -r cw ch <<<"$(lastgeo "$log")"
  [[ $fw$fh$cw$ch =~ ^[0-9]+$ ]] || { echo "? ? ? ?"; return; }
  fm=$(( (fw - cw) / 2 )); fh_=$(( fh - ch - fm ))
  echo "$((fx + fm)) $((fy + fh_)) $fh_ $fm"
}
read -r gx gy gh gfm <<<"$(origin ctgtk "$OUT/gtk.jsonl")"
read -r xx xy xh xfm <<<"$(origin ctx11 "$OUT/x11.jsonl")"
echo "ctgtk content has the desktop at $gx,$gy (title bar $gh); ctx11 at $xx,$xy (title bar $xh)"
[ "$gx" != '?' ] && [ "$xx" != '?' ] || { echo "run_ct_input.sh: cannot measure the clients' content" >&2; exit 2; }
# the first click after a move only focuses the window (GTK drops that press): focus first, then measure
python3 "$HERE/ct_input.py" move $((gx + 20)) $((gy + 20)) click 1 \
  move $((gx + 60)) $((gy + 50)) click 1 >>"$OUT/input.log" 2>&1
sleep 1
check "a click on the native GTK 4 window arrives at window-local 60,50" \
  "$(lastevent "$OUT/gtk.jsonl" press)" "1,60,50"
check "... and its release too" "$(lastevent "$OUT/gtk.jsonl" release)" "1,60,50"
python3 "$HERE/ct_input.py" move $((xx + 20)) $((xy + 20)) click 1 \
  move $((xx + 60)) $((xy + 50)) click 1 >>"$OUT/input.log" 2>&1
sleep 1
check "a click on the Xwayland window arrives at window-local 60,50" \
  "$(lastevent "$OUT/x11.jsonl" press)" "1,60,50"
check "... and its release too" "$(lastevent "$OUT/x11.jsonl" release)" "1,60,50"
dragframe() { local title=$1 titlebar=$2
  local fx fy fw fh dx dy
  IFS=, read -r fx fy fw fh <<<"$(desk "$title" x y w h)"
  python3 "$HERE/ct_input.py" drag $((fx + fw / 2)) $((fy + (titlebar > 4 ? titlebar / 2 : 10))) \
    $((fx + fw / 2 + 50)) $((fy + (titlebar > 4 ? titlebar / 2 : 10) + 30)) >>"$OUT/input.log" 2>&1
  sleep 1
  IFS=, read -r dx dy _ _ <<<"$(desk "$title" x y w h)"
  echo "$((dx - fx)),$((dy - fy))"
}
check "a title-bar drag moves the native GTK 4 window by 50,30" \
  "$(dragframe ctgtk "$gh")" "50,30"
check "a title-bar drag moves the Xwayland window by 50,30" \
  "$(dragframe ctx11 "$xh")" "50,30"
# the windows moved: click their new content origin to focus, then type
read -r gx2 gy2 gh gfm <<<"$(origin ctgtk "$OUT/gtk.jsonl")"
python3 "$HERE/ct_input.py" move $((gx2 + 60)) $((gy2 + 50)) click 1 key a >>"$OUT/input.log" 2>&1
sleep 1
check "a key reaches the focused native GTK 4 window" "$(lastevent "$OUT/gtk.jsonl" key)" a
read -r xx2 xy2 xh xfm <<<"$(origin ctx11 "$OUT/x11.jsonl")"
python3 "$HERE/ct_input.py" move $((xx2 + 60)) $((xy2 + 50)) click 1 key b >>"$OUT/input.log" 2>&1
sleep 1
check "a key reaches the focused Xwayland window" "$(lastevent "$OUT/x11.jsonl" key)" b
# a drag from 3 px outside the visible frame starts a resize: a native GTK 4 window resizes from its own
# CSD border, and on GNOME's own Xwayland the X window's frame is a GTK 4 window (mutter-x11-frames) whose
# input region reaches 12 px outside the visible frame (README-margins.md): the window's left edge must
# follow the drag to the left by its width
margin() { local title=$1 fx fy fw fh dx dy nw nh
  IFS=, read -r fx fy fw fh <<<"$(desk "$title" x y w h)"
  python3 "$HERE/ct_input.py" drag $((fx - 3)) $((fy + fh / 2)) $((fx - 43)) $((fy + fh / 2)) \
    >>"$OUT/input.log" 2>&1
  sleep 1
  IFS=, read -r dx dy nw nh <<<"$(desk "$title" x y w h)"
  echo "$((dx - fx)),$((nw - fw))"
}
place ctgtk 300 300 || exit 2
place ctx11 760 300 || exit 2
check "a drag from 3 px outside the native GTK 4 frame starts a left-edge resize" "$(margin ctgtk)" "-40,40"
check "a drag from 3 px outside the Xwayland frame starts a left-edge resize" "$(margin ctx11)" "-40,40"
echo "run_ct_input.sh: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
