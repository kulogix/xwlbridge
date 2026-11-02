#!/bin/bash
# Workspace requests end to end: a headless gnome-shell (GNOME 50.1) with
# GNOME's own Xwayland (R) and the bridge on an Xvnc engine (B), and the same X
# client (xlogo) on both. EWMH requests are sent to each display (where wmctrl
# exists it is used, otherwise the same messages through Python/Xlib): move a
# window with _NET_WM_DESKTOP, switch with _NET_CURRENT_DESKTOP, write
# _NET_DESKTOP_NAMES, set _NET_NUMBER_OF_DESKTOPS, and add/remove/toggle
# _NET_WM_STATE_STICKY. After each step B's root properties and window
# properties must be what mutter publishes on R. Finally a client maps with
# _NET_WM_DESKTOP=1 while another workspace is active, and the probe extension
# samples its real workspace every ~16 ms on both displays: it must never be on
# the current workspace first.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_workspace_requests.sh /xwlbridge
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_workspace_requests.sh /path/to/xwlbridge}
for t in gnome-shell Xvnc python3 xprop xdotool gsettings; do
  command -v $t >/dev/null || { echo "run_workspace_requests.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_workspace_requests.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_workspace_requests.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/wsprobe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "wsprobe@test", "name": "wsprobe", "description": "workspace probe", "shell-version": ["49", "50"]}' >"$EX/wsprobe@test/metadata.json"
cat >"$EX/wsprobe@test/extension.js" <<'J'
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const XML = `<node><interface name="org.xwlbridge.TestWorkspaces">
 <method name="MoveWindow"><arg type="s" direction="in"/><arg type="b" direction="in"/><arg type="i" direction="in"/></method>
 <method name="SetActive"><arg type="i" direction="in"/></method>
 <method name="WorkspaceOf"><arg type="s" direction="in"/><arg type="b" direction="in"/>
  <arg type="i" direction="out"/></method>
</interface></node>`;
export default class WorkspaceProbe extends Extension {
    enable() {
        this._obj = Gio.DBusExportedObject.wrapJSObject(XML, this);
        this._obj.export(Gio.DBus.session, '/org/xwlbridge/TestWorkspaces');
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, 'org.xwlbridge.TestWorkspaces',
            Gio.BusNameOwnerFlags.NONE, null, null);
    }
    disable() {
        if (this._name)
            Gio.bus_unown_name(this._name);
        this._obj.unexport();
    }
    MoveWindowAsync([cls, x11, index], inv) {
        const wins = global.display.list_all_windows().filter(w =>
            (w.get_wm_class() || '').toLowerCase() === cls.toLowerCase() &&
            (w.get_client_type() === 1) === x11); // Meta.WindowClientType.X11
        if (!wins.length)
            throw new Error(`no ${x11 ? 'X11' : 'Wayland'} window ${cls}`);
        wins[0].change_workspace_by_index(index, false);
        inv.return_value(null);
    }
    SetActiveAsync([index], inv) {
        global.workspace_manager.get_workspace_by_index(index).activate(global.get_current_time());
        inv.return_value(null);
    }
    WorkspaceOfAsync([cls, x11], inv) {
        const wins = global.display.list_all_windows().filter(w =>
            (w.get_wm_class() || '').toLowerCase() === cls.toLowerCase() &&
            (w.get_client_type() === 1) === x11); // Meta.WindowClientType.X11
        const win = wins[0];
        inv.return_value(new GLib.Variant('(i)', [win ? (win.get_workspace()?.index() ?? -1) : -2]));
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['wsprobe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter dynamic-workspaces false
gsettings set org.gnome.desktop.wm.preferences workspace-names "[]"
gsettings set org.gnome.desktop.wm.preferences num-workspaces 3
rm -f /tmp/.X11-unix/X* 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
# pick a free display for B: GNOME's Xwayland may itself be :20
BD=20
while [ -e "/tmp/.X11-unix/X$BD" ]; do BD=$((BD+1)); done
BD=:$BD
"$BRIDGE" -verbose -engine xvnc -display "${BD#:}" -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S "/tmp/.X11-unix/X${BD#:}" ] && break; sleep 0.1; done; sleep 2
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); reference X display: ${RX:-none}"
if [ -z "$RX" ]; then echo "run_workspace_requests.sh: GNOME's own Xwayland did not appear" >&2; exit 2; fi
DISPLAY=$RX XAUTHORITY=$RXAUTH xlogo -geometry 200x100 >"$OUT/xlogo.r.log" 2>&1 & PIDS="$PIDS $!"
DISPLAY=$BD xlogo -geometry 200x100 >"$OUT/xlogo.b.log" 2>&1 & PIDS="$PIDS $!"
idr=""; idb=""
for i in $(seq 100); do
  idr=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --class xlogo 2>/dev/null | head -1)
  idb=$(DISPLAY=$BD xdotool search --class xlogo 2>/dev/null | head -1)
  [ -n "$idr" ] && [ -n "$idb" ] && break
  sleep 0.1
done
if [ -z "$idr" ] || [ -z "$idb" ]; then echo "run_workspace_requests.sh: xlogo did not map (B [$idb] R [$idr])" >&2; exit 2; fi
sleep 0.7
# wait for the mirror's first GetWorkspaces answer
for i in $(seq 100); do
  DISPLAY=$BD xprop -root _NET_NUMBER_OF_DESKTOPS 2>/dev/null | grep -q CARDINAL && break
  sleep 0.1
done
# ---- helpers -------------------------------------------------------------
PASS=0 FAIL=0
root() { local d=$1 a=$2; shift 2; if [ -n "$a" ]; then DISPLAY=$d XAUTHORITY=$a xprop -root "$@" 2>/dev/null; else DISPLAY=$d xprop -root "$@" 2>/dev/null; fi; }
win() { if [ -n "${2:-}" ]; then DISPLAY=$1 XAUTHORITY=$2 xprop -id "$3" "$4" 2>/dev/null; else DISPLAY=$1 xprop -id "$3" "$4" 2>/dev/null; fi; }
value() { sed 's/^[^=]*= *//' <<<"$1"; }
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1: $2"; else FAIL=$((FAIL+1)); echo "FAIL $1: B [$2] R [$3]"; fi; }
check_roots() { local label=$1; shift; local b r; b=$(root "$BD" "" "$@" | sed 's/^[^=]*= *//' | tr '\n' '|'); r=$(root "$RX" "$RXAUTH" "$@" | sed 's/^[^=]*= *//' | tr '\n' '|'); check "$label root" "$b" "$r"; }
check_windows() { local label=$1; shift; local p b r; for p in "$@"; do b=$(value "$(win "$BD" "" "$idb" "$p")"); r=$(value "$(win "$RX" "$RXAUTH" "$idr" "$p")"); check "$label $p" "$b" "$r"; done; }
step() { local label=$1; shift; check_roots "$label" "$@"; check_windows "$label" _NET_WM_DESKTOP; }
sticky_step() { local label=$1; shift; step "$label" "$@"; check_windows "$label" _NET_WM_STATE; }
# wait_desktop DISPLAY AUTH ID: until window ID has a _NET_WM_DESKTOP (3 s at most); prints how long that took
wait_desktop() { local t0 ms; t0=$(date +%s%N)
  while :; do
    ms=$(( ($(date +%s%N) - t0) / 1000000 ))
    win "$1" "$2" "$3" _NET_WM_DESKTOP | grep -q ' = ' && { echo "set after $ms ms"; return 0; }
    [ "$ms" -ge 3000 ] && { echo "not set after $ms ms"; return 1; }
    sleep 0.05
  done; }

# The requests themselves: wmctrl where it is installed, else the same
# EWMH client messages through Python/Xlib (this sandbox has xdotool but no wmctrl).
cat >"$OUT/xreq.py" <<'PY'
import os, sys
from Xlib import X, display, Xatom
from Xlib.protocol import event
d = display.Display(os.environ['DISPLAY'])
root = d.screen().root
def atom(n): return d.intern_atom(n)
def send(window, typ, data):
    ev = event.ClientMessage(window=window, client_type=atom(typ), data=(32, data))
    root.send_event(ev, event_mask=X.SubstructureRedirectMask|X.SubstructureNotifyMask)
    d.flush(); d.sync()
def prop(w, n):
    p = w.get_full_property(atom(n), X.AnyPropertyType)
    return list(p.value) if p else []
mode = sys.argv[1]
if mode == 'desktop':
    send(int(sys.argv[2], 0), '_NET_WM_DESKTOP', [int(sys.argv[3]) & 0xffffffff, 2, 0, 0, 0])
elif mode == 'current':
    send(root, '_NET_CURRENT_DESKTOP', [int(sys.argv[2]), int(sys.argv[3]) if len(sys.argv) > 3 else 0, 0, 0, 0])
elif mode == 'number':
    send(root, '_NET_NUMBER_OF_DESKTOPS', [int(sys.argv[2]), 0, 0, 0, 0])
elif mode == 'sticky':
    a = atom('_NET_WM_STATE_STICKY')
    action = {'remove': 0, 'add': 1, 'toggle': 2}[sys.argv[3]]
    send(int(sys.argv[2], 0), '_NET_WM_STATE', [action, a, 0, 1, 0])
elif mode == 'names':
    b = b'\0'.join(n.encode() for n in sys.argv[2:]) + b'\0'
    root.change_property(atom('_NET_DESKTOP_NAMES'), atom('UTF8_STRING'), 8, b)
    d.flush(); d.sync()
PY
cat >"$OUT/initial_client.py" <<'PY'
import os, sys, time
from Xlib import X, display, Xatom
d = display.Display(os.environ['DISPLAY'])
root = d.screen().root
cls, desktop, delay = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
w = root.create_window(30, 30, 160, 100, 0, d.screen().root_depth,
                       X.InputOutput, X.CopyFromParent,
                       background_pixel=d.screen().white_pixel,
                       event_mask=X.ExposureMask)
w.set_wm_class('xwlbridge-initial', cls)
w.set_wm_name('xwlbridge initial')
if desktop >= 0:
    w.change_property(d.intern_atom('_NET_WM_DESKTOP'), Xatom.CARDINAL, 32, [desktop])
d.flush(); d.sync()
time.sleep(delay)
w.map(); d.flush(); d.sync()
print(w.id, flush=True)
time.sleep(30)
PY

move_to() { # $1 display, $2 auth, $3 id, $4 index
  if command -v wmctrl >/dev/null; then DISPLAY=$1 XAUTHORITY=$2 wmctrl -i -r "$3" -t "$4"; else DISPLAY=$1 XAUTHORITY=$2 python3 "$OUT/xreq.py" desktop "$3" "$4"; fi
}
switch_to() { # $1 display, $2 auth, $3 index
  if command -v wmctrl >/dev/null; then DISPLAY=$1 XAUTHORITY=$2 wmctrl -s "$3"; else DISPLAY=$1 XAUTHORITY=$2 python3 "$OUT/xreq.py" current "$3"; fi
}
set_number() { # $1 display, $2 auth, $3 count
  if command -v wmctrl >/dev/null; then DISPLAY=$1 XAUTHORITY=$2 wmctrl -n "$3"; else DISPLAY=$1 XAUTHORITY=$2 python3 "$OUT/xreq.py" number "$3"; fi
}
set_sticky() { # $1 display, $2 auth, $3 id, $4 action
  if command -v wmctrl >/dev/null; then DISPLAY=$1 XAUTHORITY=$2 wmctrl -i -r "$3" -b "$4,sticky"; else DISPLAY=$1 XAUTHORITY=$2 python3 "$OUT/xreq.py" sticky "$3" "$4"; fi
}

wait_mirror() { for i in $(seq 100); do DISPLAY=$BD xprop -root _NET_NUMBER_OF_DESKTOPS 2>/dev/null | grep -q CARDINAL && break; sleep 0.1; done; }
wait_mirror
echo "--- initial (static 3 workspaces, one xlogo on 0)"
check_roots initial _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA
# B's _NET_WM_DESKTOP is written from the window extension's first report of the shown window (about 0.4 s after
# xdotool finds the window, past 0.7 s under host load), R's by mutter at manage: wait for each, 3 s at most
echo "initial _NET_WM_DESKTOP: B's $(wait_desktop "$BD" "" "$idb"), R's $(wait_desktop "$RX" "$RXAUTH" "$idr")"
check_windows initial _NET_WM_DESKTOP

echo "--- move each window to workspace 1"
move_to "$BD" "" "$idb" 1
move_to "$RX" "$RXAUTH" "$idr" 1
sleep 0.8
step "moved to 1" _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA

echo "--- switch to workspace 1, then 2"
switch_to "$BD" "" 1; switch_to "$RX" "$RXAUTH" 1
sleep 0.7
step "active 1" _NET_CURRENT_DESKTOP _NET_NUMBER_OF_DESKTOPS
switch_to "$BD" "" 2; switch_to "$RX" "$RXAUTH" 2
sleep 0.7
step "active 2" _NET_CURRENT_DESKTOP _NET_NUMBER_OF_DESKTOPS

echo "--- rename the workspaces from B's root"
DISPLAY=$BD python3 "$OUT/xreq.py" names One Two Three
sleep 1
check_roots "names after B write" _NET_DESKTOP_NAMES _NET_NUMBER_OF_DESKTOPS
echo "gsettings names: $(gsettings get org.gnome.desktop.wm.preferences workspace-names)"

echo "--- wmctrl -n 4 from B (static)"
set_number "$BD" "" 4
sleep 1
step "n=4 from B" _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA
echo "gsettings num-workspaces: $(gsettings get org.gnome.desktop.wm.preferences num-workspaces)"

echo "--- sticky add, remove and toggle on both windows"
set_sticky "$BD" "" "$idb" add; set_sticky "$RX" "$RXAUTH" "$idr" add
sleep 0.8; sticky_step "sticky add" _NET_NUMBER_OF_DESKTOPS
set_sticky "$BD" "" "$idb" remove; set_sticky "$RX" "$RXAUTH" "$idr" remove
sleep 0.8; sticky_step "sticky remove" _NET_NUMBER_OF_DESKTOPS
set_sticky "$BD" "" "$idb" toggle; set_sticky "$RX" "$RXAUTH" "$idr" toggle
sleep 0.8; sticky_step "sticky toggle" _NET_NUMBER_OF_DESKTOPS

echo "--- move the sticky windows to workspace 0 (unsticks, as on R)"
move_to "$BD" "" "$idb" 0; move_to "$RX" "$RXAUTH" "$idr" 0
sleep 0.8; step "sticky move to 0" _NET_NUMBER_OF_DESKTOPS
bs=$(value "$(win "$BD" "" "$idb" _NET_WM_STATE)"); rs=$(value "$(win "$RX" "$RXAUTH" "$idr" _NET_WM_STATE)")
if [[ "$bs" != *STICKY* && "$rs" != *STICKY* ]]; then PASS=$((PASS+1)); echo "ok   sticky move to 0 _NET_WM_STATE: B [$bs] R [$rs] (no STICKY)"; else FAIL=$((FAIL+1)); echo "FAIL sticky move to 0 _NET_WM_STATE: B [$bs] R [$rs]"; fi

# make the current workspace one the initial windows must not appear on first
switch_to "$BD" "" 2; switch_to "$RX" "$RXAUTH" 2
sleep 0.6

echo "--- initial _NET_WM_DESKTOP=1: sample the Windows' real workspace every ~16 ms"
sample_ws() { # $1 display, $2 auth, $3 x11 bool, $4 out
  local d=$1 a=$2 x11=$3 out=$4 t0 t1 ws cur seen=0
  t0=$(date +%s%N)
  : >"$out"
  while :; do
    ws=$(DISPLAY=$d XAUTHORITY=$a gdbus call --session -d org.xwlbridge.TestWorkspaces \
      -o /org/xwlbridge/TestWorkspaces -m org.xwlbridge.TestWorkspaces.WorkspaceOf XwlbridgeInitial "$x11" 2>/dev/null | grep -oE '\(-?[0-9]+,' | tr -dc '0-9-')
    if [ -n "$ws" ] && [ "$ws" != "-2" ]; then
      cur=$(DISPLAY=$d XAUTHORITY=$a xprop -root _NET_CURRENT_DESKTOP 2>/dev/null | sed 's/.*= *//')
      echo "$ws $cur" >>"$out"
      seen=1
    fi
    t1=$(date +%s%N)
    if [ "$seen" = 1 ] && [ $(( (t1 - t0) / 1000000 )) -gt 900 ]; then break; fi
    if [ $(( (t1 - t0) / 1000000 )) -gt 2500 ]; then break; fi
    sleep 0.016
  done
}
sample_ws "$BD" "" false "$OUT/initial.b.samples" & SB=$!
sample_ws "$RX" "$RXAUTH" true "$OUT/initial.r.samples" & SR=$!
DISPLAY=$BD python3 "$OUT/initial_client.py" XwlbridgeInitial 1 0.5 >"$OUT/initial.b.id" 2>"$OUT/initial.b.log" & PIDS="$PIDS $!"
DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$OUT/initial_client.py" XwlbridgeInitial 1 0.5 >"$OUT/initial.r.id" 2>"$OUT/initial.r.log" & PIDS="$PIDS $!"
wait $SB $SR
echo "B initial workspace samples (workspace current): $(tr '\n' ';' <"$OUT/initial.b.samples")"
echo "R initial workspace samples (workspace current): $(tr '\n' ';' <"$OUT/initial.r.samples")"
for side in b r; do
  file="$OUT/initial.$side.samples"
  if [ ! -s "$file" ]; then FAIL=$((FAIL+1)); echo "FAIL initial $side: no workspace samples"; continue; fi
  if awk '{ if ($1 == $2) bad=1; if (first == "" ) first=$1 } END { exit !(bad || first != 1) }' "$file"; then
    FAIL=$((FAIL+1)); echo "FAIL initial $side: first on the current workspace or not 1: $(tr '\n' ';' <"$file")"
  else
    PASS=$((PASS+1)); echo "ok   initial $side: never on the current workspace first, opened on 1"
  fi
done
sleep 0.7
iib=$(DISPLAY=$BD xdotool search --class XwlbridgeInitial 2>/dev/null | head -1)
iir=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --class XwlbridgeInitial 2>/dev/null | head -1)
if [ -n "$iib" ] && [ -n "$iir" ]; then
  check "initial final _NET_WM_DESKTOP" "$(value "$(win "$BD" "" "$iib" _NET_WM_DESKTOP)")" "$(value "$(win "$RX" "$RXAUTH" "$iir" _NET_WM_DESKTOP)")"
else
  FAIL=$((FAIL+1)); echo "FAIL initial windows not found (B [$iib] R [$iir])"
fi

echo "run_workspace_requests.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -40; }
[ $FAIL -eq 0 ]
