#!/bin/bash
# Workspaces end to end: a headless gnome-shell (GNOME 50.1) with GNOME's own
# Xwayland (R) and the bridge on an Xvnc engine (B), and the same X client
# (xlogo) on both. After each step the root's workspace properties and each
# window's _NET_WM_DESKTOP on B must be what mutter publishes on R: dynamic
# workspaces (n 2 -> 3 as a window moves to the last one), the workspace index,
# the active index after a switch, and the names after a gsettings rename. The
# probe extension drives mutter's workspaces and windows on both displays (the
# window on B is Wayland, the one on R is X11). Finally B's _NET_WM_DESKTOP
# update time after 10 moves is printed as p50/p95.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_workspaces.sh /xwlbridge
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_workspaces.sh /path/to/xwlbridge}
for t in gnome-shell Xvnc python3 xprop xdotool gsettings; do
  command -v $t >/dev/null || { echo "run_workspaces.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_workspaces.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_workspaces.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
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
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const XML = `<node><interface name="org.xwlbridge.TestWorkspaces">
 <method name="MoveWindow"><arg type="s" direction="in"/><arg type="b" direction="in"/><arg type="i" direction="in"/></method>
 <method name="SetActive"><arg type="i" direction="in"/></method>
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
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['wsprobe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter dynamic-workspaces true
gsettings set org.gnome.desktop.wm.preferences workspace-names "[]"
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
if [ -z "$RX" ]; then echo "run_workspaces.sh: GNOME's own Xwayland did not appear" >&2; exit 2; fi
DISPLAY=$RX XAUTHORITY=$RXAUTH xlogo -geometry 200x100 >"$OUT/xlogo.r.log" 2>&1 & PIDS="$PIDS $!"
DISPLAY=$BD xlogo -geometry 200x100 >"$OUT/xlogo.b.log" 2>&1 & PIDS="$PIDS $!"
idr=""; idb=""
for i in $(seq 100); do
  idr=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --class xlogo 2>/dev/null | head -1)
  idb=$(DISPLAY=$BD xdotool search --class xlogo 2>/dev/null | head -1)
  [ -n "$idr" ] && [ -n "$idb" ] && break
  sleep 0.1
done
if [ -z "$idr" ] || [ -z "$idb" ]; then echo "run_workspaces.sh: xlogo did not map (B [$idb] R [$idr])" >&2; exit 2; fi
sleep 0.7
# wait for the mirror's first GetWorkspaces answer
for i in $(seq 100); do
  DISPLAY=$BD xprop -root _NET_NUMBER_OF_DESKTOPS 2>/dev/null | grep -q CARDINAL && break
  sleep 0.1
done
PASS=0 FAIL=0
root() { # $1 display, $2 auth (optional), $3... properties
  local d=$1 a=$2; shift 2
  if [ -n "$a" ]; then DISPLAY=$d XAUTHORITY=$a xprop -root "$@" 2>/dev/null; else DISPLAY=$d xprop -root "$@" 2>/dev/null; fi
}
win() { # $1 display, $2 auth (optional), $3 id, $4 property
  if [ -n "${2:-}" ]; then DISPLAY=$1 XAUTHORITY=$2 xprop -id "$3" "$4" 2>/dev/null; else DISPLAY=$1 xprop -id "$3" "$4" 2>/dev/null; fi
}
value() { sed 's/^[^=]*= *//' <<<"$1"; }
check() { # $1 label, $2 B, $3 R
  if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1: $2"; else
    FAIL=$((FAIL+1)); echo "FAIL $1: B [$2] R [$3]"; fi
}
check_roots() { # $1 label, $2... properties
  local label=$1; shift
  local b r
  b=$(root "$BD" "" "$@" | sed 's/^[^=]*= *//' | tr '\n' '|')
  r=$(root "$RX" "$RXAUTH" "$@" | sed 's/^[^=]*= *//' | tr '\n' '|')
  check "$label root" "$b" "$r"
}
supported_workspace_atoms() { # $1 display, $2 auth (optional)
  local out
  if [ -n "${2:-}" ]; then out=$(DISPLAY=$1 XAUTHORITY=$2 xprop -root _NET_SUPPORTED 2>/dev/null)
  else out=$(DISPLAY=$1 xprop -root _NET_SUPPORTED 2>/dev/null); fi
  grep -oE '_NET_WM_DESKTOP|_NET_NUMBER_OF_DESKTOPS|_NET_CURRENT_DESKTOP|_NET_DESKTOP_NAMES|_NET_DESKTOP_GEOMETRY|_NET_DESKTOP_VIEWPORT|_NET_WORKAREA|_GTK_WORKAREAS' \
    <<<"$out" | sort -u | tr '\n' ' '
}
step() { # $1 label, $2... properties
  local label=$1; shift
  check_roots "$label" "$@"
  check "$label _NET_WM_DESKTOP" "$(value "$(win "$BD" "" "$idb" _NET_WM_DESKTOP)")" \
        "$(value "$(win "$RX" "$RXAUTH" "$idr" _NET_WM_DESKTOP)")"
}
echo "--- initial (one window on workspace 0, dynamic workspaces)"
step initial _NET_NUMBER_OF_DESKTOPS _NET_CURRENT_DESKTOP _NET_WORKAREA _GTK_WORKAREAS_D0 _GTK_WORKAREAS_D1
check "workspace atoms in _NET_SUPPORTED" \
  "$(supported_workspace_atoms "$BD" "")" "$(supported_workspace_atoms "$RX" "$RXAUTH")"
# mutter leaves _NET_CURRENT_DESKTOP unset until the first workspace switch,
# and its _NET_DESKTOP_NAMES lag a dynamic add: names are compared only after
# a forced rename below.
echo "--- move it to the last workspace"
gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
  -m org.xwlbridge.TestWorkspaces.MoveWindow xlogo false 1 >/dev/null
gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
  -m org.xwlbridge.TestWorkspaces.MoveWindow xlogo true 1 >/dev/null
sleep 0.7
# mutter updates the number, work areas and D<i> at once but leaves the names
# of the new trailing workspace stale until a name change; the bridge takes
# every name from GetWorkspaces, so names are compared at the rename step.
step "moved to last (n 2->3)" _NET_NUMBER_OF_DESKTOPS _NET_CURRENT_DESKTOP _NET_WORKAREA _GTK_WORKAREAS_D0 _GTK_WORKAREAS_D1 _GTK_WORKAREAS_D2
echo "--- switch to it"
gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
  -m org.xwlbridge.TestWorkspaces.SetActive 1 >/dev/null
sleep 0.5
step "active after switch" _NET_CURRENT_DESKTOP _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA _GTK_WORKAREAS_D0 _GTK_WORKAREAS_D1
# The task requires deleting stale D<i> for i >= n. R keeps D2 after n drops
# back to 2 (measured 2026-10-31), so assert the required B deletion separately.
if root "$BD" "" _GTK_WORKAREAS_D2 | grep -q 'not found'; then
  PASS=$((PASS+1)); echo "ok   after switch stale _GTK_WORKAREAS_D2 removed"
else
  FAIL=$((FAIL+1)); echo "FAIL after switch stale _GTK_WORKAREAS_D2 present"
fi
# Static workspaces: a non-zero active index must reach X, and switching to
# each one must update _NET_CURRENT_DESKTOP as mutter does.
echo "--- static workspaces: three, switch to 2 and 1"
gsettings set org.gnome.mutter dynamic-workspaces false
gsettings set org.gnome.desktop.wm.preferences num-workspaces 3
sleep 0.7
step "static workspaces n=3" _NET_NUMBER_OF_DESKTOPS _NET_CURRENT_DESKTOP _NET_WORKAREA _GTK_WORKAREAS_D0 _GTK_WORKAREAS_D1 _GTK_WORKAREAS_D2
gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
  -m org.xwlbridge.TestWorkspaces.SetActive 2 >/dev/null
sleep 0.5
step "active 2 (static)" _NET_CURRENT_DESKTOP _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA
gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
  -m org.xwlbridge.TestWorkspaces.SetActive 1 >/dev/null
sleep 0.5
step "active 1 (static)" _NET_CURRENT_DESKTOP _NET_NUMBER_OF_DESKTOPS _NET_WORKAREA
echo "--- rename the workspaces"
gsettings set org.gnome.desktop.wm.preferences workspace-names "['Ünïcode', 'Two', 'Three']"
sleep 0.7
step "names after gsettings rename" _NET_DESKTOP_NAMES _NET_NUMBER_OF_DESKTOPS _NET_CURRENT_DESKTOP _NET_WORKAREA
echo "--- delete the configured names again"
gsettings set org.gnome.desktop.wm.preferences workspace-names "[]"
sleep 0.7
step "names after removing them" _NET_DESKTOP_NAMES _NET_NUMBER_OF_DESKTOPS _NET_CURRENT_DESKTOP
echo "--- B's _NET_WM_DESKTOP update time after a move (10 moves)"
TIMES=$OUT/times; : >"$TIMES"
for i in $(seq 10); do
  want=$((i % 2))
  gdbus call --session -d org.xwlbridge.TestWorkspaces -o /org/xwlbridge/TestWorkspaces \
    -m org.xwlbridge.TestWorkspaces.MoveWindow xlogo false "$want" >/dev/null
  t0=$(date +%s%N)
  for j in $(seq 200); do
    got=$(value "$(win "$BD" "" "$idb" _NET_WM_DESKTOP)")
    [ "$got" = "$want" ] && break
    sleep 0.002
  done
  t1=$(date +%s%N)
  echo $(( (t1 - t0) / 1000 )) >>"$TIMES"
done
sort -n "$TIMES" >"$TIMES.sorted"
p50=$(sed -n '5p' "$TIMES.sorted"); p95=$(sed -n '10p' "$TIMES.sorted")
echo "B _NET_WM_DESKTOP update after a move: p50 ${p50} us, p95 ${p95} us (10 moves)"
echo "run_workspaces.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -30; }
[ $FAIL -eq 0 ]
