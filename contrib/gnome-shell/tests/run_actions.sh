#!/bin/bash
# _NET_WM_ALLOWED_ACTIONS end to end: a headless gnome-shell (GNOME 50) with
# GNOME's own Xwayland (R) and the bridge on an Xvnc engine (B), and the same
# X client (actions_probe.py) mapped on both. For each probe window the
# property mutter writes for the window on R must be the one the bridge writes
# on B, atom for atom and in mutter's order. Probe windows: a plain NORMAL
# window; a fixed size in both axes and in one; a minimum larger than the work
# area; Motif functions ALL minus MAXIMIZE; Motif functions only CLOSE|MOVE;
# UTILITY, TOOLBAR, DIALOG, DIALOG with WM_TRANSIENT_FOR, MENU, SPLASH,
# DOCK and DESKTOP type; skip-taskbar; fullscreen; and the real xlogo client.
# It also checks WHEN the hint is written, as the values the probe sees it
# written with on each display: mutter writes it while it constructs the window
# when one of the properties it reads at manage made it recalculate the
# window's features (WM_NORMAL_HINTS only when they differ from its defaults,
# _MOTIF_WM_HINTS and _NET_WM_STATE whenever present, a type other than NORMAL),
# and afterwards only when close, minimise, move or resize changes (the late-*
# probes change maximise or close after the map); and the windows GTK 3 maps.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_actions.sh /xwlbridge
#
# ONLY=mode,... runs only those probes. OUT=dir keeps the logs there.
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_actions.sh /path/to/xwlbridge}
for t in gnome-shell Xvnc python3 xprop; do
  command -v $t >/dev/null || { echo "run_actions.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_actions.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_actions.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_actions.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
export default class Probe extends Extension {
    enable() {
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            GLib.file_set_contents('$OUT/desk.jsonl', global.get_window_actors().map(a => a.meta_window)
                .map(w => JSON.stringify({title: w.get_title(), cls: w.get_wm_class()}))
                .join('\n') + '\n');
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
# a stale socket from an earlier run would hide the new Xwayland's display
rm -f /tmp/.X11-unix/X* 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# GNOME's own Xwayland (R) appears after the shell starts; wait for its socket
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
"$BRIDGE" -verbose -engine xvnc -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); reference X display: ${RX:-none}"
if [ -z "$RX" ]; then echo "run_actions.sh: GNOME's own Xwayland did not appear" >&2; exit 2; fi
PASS=0 FAIL=0
# the property as one atom per line, in the order xprop prints it
allowed() { # $1 display, $2 id, $3 auth (optional)
  if [ -n "${3:-}" ]; then DISPLAY=$1 XAUTHORITY=$3 xprop -id "$2" _NET_WM_ALLOWED_ACTIONS 2>/dev/null
  else DISPLAY=$1 xprop -id "$2" _NET_WM_ALLOWED_ACTIONS 2>/dev/null; fi |
    grep -v 'not found' | sed 's/^[^=]*= *//' | tr ',' '\n' | sed 's/^ *//; s/ *$//' | grep .
}
wait_id() { # $1 file
  local i
  for i in $(seq 100); do
    sed -n 's/^mapped \(0x[0-9a-f]*\)$/\1/p' "$1" 2>/dev/null | head -1 | grep . && return 0
    sleep 0.1
  done
  return 1
}
wait_allowed() { # $1 display, $2 id, $3 auth (optional)
  local i out
  for i in $(seq 100); do
    if [ -n "${3:-}" ]; then out=$(DISPLAY=$1 XAUTHORITY=$3 xprop -id "$2" _NET_WM_ALLOWED_ACTIONS 2>/dev/null)
    else out=$(DISPLAY=$1 xprop -id "$2" _NET_WM_ALLOWED_ACTIONS 2>/dev/null); fi
    ! grep -q 'not found' <<<"$out" && [ -n "$out" ] && return 0
    sleep 0.1
  done
  return 1
}
# whether the window manager manages the window: it has WM_STATE
managed() { # $1 display, $2 id, $3 auth (optional)
  local i out
  for i in $(seq 100); do
    if [ -n "${3:-}" ]; then out=$(DISPLAY=$1 XAUTHORITY=$3 xprop -id "$2" WM_STATE 2>/dev/null)
    else out=$(DISPLAY=$1 xprop -id "$2" WM_STATE 2>/dev/null); fi
    grep -q 'window state' <<<"$out" && return 0
    sleep 0.1
  done
  return 1
}
# WM_NORMAL_HINTS as the 18 values the client wrote (none: "none")
rawhints() { # $1 display, $2 id, $3 auth (optional)
  local py='import sys
from Xlib import display, Xatom
d = display.Display()
p = d.create_resource_object("window", int(sys.argv[1], 16)).get_full_property(Xatom.WM_NORMAL_HINTS, Xatom.WM_SIZE_HINTS)
print("none" if p is None else " ".join(str(x) for x in p.value))'
  if [ -n "${3:-}" ]; then DISPLAY=$1 XAUTHORITY=$3 python3 -c "$py" "$2" 2>/dev/null
  else DISPLAY=$1 python3 -c "$py" "$2" 2>/dev/null; fi
}
# the distinct consecutive values of the hint the probe saw written on its window
writes() { grep '^allowed ' "$1" 2>/dev/null | uniq | sed 's/^allowed //' | tr '\n' '|' | sed 's/|$//'; }
# case_ NAME PROBE MODE: the probe script MODE on B and on R; for a late-* mode
# the late change is made on both once both are managed. What the hint holds at
# the end, and the values the probe saw it written with, must be the same on both
# (mutter writes the hint when its features were recalculated while it
# constructed the window, and afterwards only when close, minimise, move or
# resize changed: x11/window-x11.c, core/window.c).
case_() {
  local name=$1 probe=$2 mode=$3 cls=ap-$1 stop=$OUT/stop.$1 go=$OUT/go.$1
  [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$name,"* ]] || return 0
  local envb="" ; [ "$probe" = gtk3_actions_probe.py ] && envb="GDK_BACKEND=x11"
  env DISPLAY=:20 $envb python3 "$HERE/$probe" --mode "$mode" --class "$cls" --stop "$stop" --go "$go" >"$OUT/probe.$name.b" 2>&1 &
  local pb=$!
  env DISPLAY=$RX XAUTHORITY=$RXAUTH $envb python3 "$HERE/$probe" --mode "$mode" --class "$cls" --stop "$stop" --go "$go" >"$OUT/probe.$name.r" 2>&1 &
  local pr=$!
  local idb idr rb rr i
  idb=$(wait_id "$OUT/probe.$name.b") || idb=""
  idr=$(wait_id "$OUT/probe.$name.r") || idr=""
  if [ -z "$idb" ] || [ -z "$idr" ]; then
    FAIL=$((FAIL+1)); echo "FAIL $name: the probe did not map (B [$idb] R [$idr]): $(tail -1 "$OUT/probe.$name.b") / $(tail -1 "$OUT/probe.$name.r")"
  elif ! managed :20 "$idb" || ! managed "$RX" "$idr" "$RXAUTH"; then
    FAIL=$((FAIL+1)); echo "FAIL $name: a window was not managed (WM_STATE: B [$(DISPLAY=:20 xprop -id "$idb" WM_STATE 2>/dev/null | tr '\n' ' ')] R [$(DISPLAY=$RX XAUTHORITY=$RXAUTH xprop -id "$idr" WM_STATE 2>/dev/null | tr '\n' ' ')])"
  else
    # the hint is written before WM_STATE on mutter and after it on the bridge
    sleep 1.5
    case "$mode" in late-*)
      touch "$go"
      for i in $(seq 100); do
        grep -q '^late-done' "$OUT/probe.$name.b" && grep -q '^late-done' "$OUT/probe.$name.r" && break
        sleep 0.1
      done
      sleep 1.5 ;;
    esac
    rb=$(allowed :20 "$idb")
    rr=$(allowed "$RX" "$idr" "$RXAUTH")
    local wb wr note=""
    wb=$(writes "$OUT/probe.$name.b"); wr=$(writes "$OUT/probe.$name.r")
    [ -z "$rr" ] && [ -z "$rb" ] && note=" (no hint on either display)"
    # (compared raw: B must leave it absent too, as mutter does)
    if [ "$rb" = "$rr" ] && [ "$wb" = "$wr" ]; then
      PASS=$((PASS+1)); echo "ok   $name$note: $(tr '\n' ' ' <<<"$rb")${wr:+ [written: $wr]}"
    else
      FAIL=$((FAIL+1)); printf '%s\n---\n%s\n' "$rb" "$rr" >"$OUT/fail.$FAIL"
      echo "FAIL $name: B [$(tr '\n' ' ' <<<"$rb")] R [$(tr '\n' ' ' <<<"$rr")] written B [$wb] R [$wr] (both in fail.$FAIL)"
    fi
    echo "     $name WM_NORMAL_HINTS (R): $(rawhints "$RX" "$idr" "$RXAUTH") (B): $(rawhints :20 "$idb")"
  fi
  touch "$stop"; wait $pb $pr 2>/dev/null
}
# what the hint says
for mode in normal fixed fixed-one-axis min-large motif-remove-max motif-only-close-move \
            utility toolbar dialog dialog-transient menu splashscreen dock desktop \
            skip-taskbar fullscreen; do
  case_ "$mode" actions_probe.py "$mode"
done
# when mutter writes it
for mode in hints-psize hints-uspos hints-min1 hints-min1-base0 hints-min-big hints-base0-nw hints-gravity-static \
            hints-inc1 hints-inc8 hints-max-maxint motif-all state-above \
            late-motif-nomax late-motif-nomax-hinted late-motif-noclose; do
  case_ "$mode" actions_probe.py "$mode"
done
# the windows GTK 3 itself maps
if python3 -c 'import gi; gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")' 2>/dev/null; then
  for mode in ssd empty area csd fixed maximize; do
    case_ "gtk3-$mode" gtk3_actions_probe.py "$mode"
  done
else
  echo "skip gtk3-* (python3-gi with GTK 3 is not installed here)"
fi
# A real client as well as the synthetic probes: xlogo on both displays.
if command -v xlogo >/dev/null && command -v xdotool >/dev/null; then
  DISPLAY=:20 xlogo -geometry 200x100 >"$OUT/xlogo.b.log" 2>&1 & pb=$!
  DISPLAY=$RX XAUTHORITY=$RXAUTH xlogo -geometry 200x100 >"$OUT/xlogo.r.log" 2>&1 & pr=$!
  idb=""; idr=""
  for i in $(seq 100); do
    idb=$(DISPLAY=:20 xdotool search --class xlogo 2>/dev/null | head -1)
    idr=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --class xlogo 2>/dev/null | head -1)
    [ -n "$idb" ] && [ -n "$idr" ] && break
    sleep 0.1
  done
  if [ -z "$idb" ] || [ -z "$idr" ]; then
    FAIL=$((FAIL+1)); echo "FAIL xlogo: did not map (B [$idb] R [$idr])"
  else
    wait_allowed :20 "$idb"
    for i in $(seq 100); do
      DISPLAY=$RX XAUTHORITY=$RXAUTH xprop -id "$idr" WM_STATE 2>/dev/null | grep -q 'window state' && break
      sleep 0.1
    done
    tb=$(allowed :20 "$idb")
    tr=$(allowed "$RX" "$idr" "$RXAUTH")
    rnote=""
    if [ -z "$tr" ] && [ -z "$tb" ]; then
      rnote=" (no hint on either display: mutter writes none while every action is allowed)"
    fi
    if [ "$tb" = "$tr" ]; then
      PASS=$((PASS+1)); echo "ok   xlogo$rnote: $(tr '\n' ' ' <<<"$tb")"
    else
      FAIL=$((FAIL+1)); printf '%s\n---\n%s\n' "$tb" "$tr" >"$OUT/fail.$FAIL"
      echo "FAIL xlogo: B [$(tr '\n' ' ' <<<"$tb")] R [$(tr '\n' ' ' <<<"$tr")] (both in fail.$FAIL)"
    fi
  fi
  kill $pb $pr 2>/dev/null; wait $pb $pr 2>/dev/null
else
  echo "skip xlogo (xlogo or xdotool is not installed here)"
fi
echo "run_actions.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -30; }
[ $FAIL -eq 0 ]
