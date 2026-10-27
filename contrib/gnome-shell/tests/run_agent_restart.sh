#!/bin/bash
# Agent restarts under -showwindows, end to end: a headless gnome-shell (GNOME 49/50) with the input source us, the
# bridge given as $1 with -showwindows on the engine given as $2 (xvnc by default), and a person's keys sent through a
# RemoteDesktop session of the test's own (keymap_probe.py inject), so they reach the focused window as a real
# keyboard's would. The bridge's agent (its own X client of the engine) is killed RESTARTS times ($3, default 20), as
# an X client killing it would (xkill on its window: the window the core keyboard's focus is on), and the bridge
# restarts it, its error recovery; the thread that shows the windows outlives agents. Before the first restart and
# after each one:
#   - shown windows that stay open through every restart (xev, a GTK 3 entry, and xterm when it is installed) get
#     the person's key when they get the desktop's keyboard, and so does a new xev;
#   - an engine-side tool's key (xdotool: XTest, no window) reaches the shown GTK 3 entry through the desktop, the
#     forward path (when PipeWire is installed: the bridge's session with the desktop needs it);
#   - every other round, a client that connects while the agent is gone (in its X client slot) is adopted, as every X
#     client with a top-level window is: its core keyboard focus is its own window while that has the desktop's
#     keyboard (restart_probe.py client). The other rounds leave the slot to the new agent;
#   - the agent never takes the keyboard of shown windows for its own ("core keyboard focus was ...; taking it back"
#     stays out of the log).
# The restarts are 22 s apart, as the bridge gives up after 4 agent failures within 60 s. Run it in a container or VM
# with gnome-shell, the engine, xev, xkill, xdotool, python3-xlib, python3-dbus and python3-gi with GTK 3 (xterm,
# pipewire and wireplumber are optional), never inside your own desktop session (it refuses to run where a
# gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_agent_restart.sh /xwlbridge xvnc 20
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_agent_restart.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [RESTARTS]}
ENGINE=${2:-xvnc} RESTARTS=${3:-20}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_agent_restart.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
case $RESTARTS in '' | *[!0-9]*) echo "run_agent_restart.sh: RESTARTS must be a number" >&2; exit 2 ;; esac
[ "$RESTARTS" -le 20 ] || { echo "run_agent_restart.sh: at most 20 restarts (one letter each)" >&2; exit 2; }
for t in gnome-shell $ENGBIN xev xkill xdotool python3; do
  command -v $t >/dev/null || { echo "run_agent_restart.sh: $t is not installed here" >&2; exit 2; }
done
XTERM=$(command -v xterm) PW=$(command -v pipewire) WP=$(command -v wireplumber)
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_agent_restart.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_agent_restart.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) LANG=C.UTF-8 LC_ALL=C.UTF-8; chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY XMODIFIERS GTK_IM_MODULE
PIDS=""; FIFO=$XDG_RUNTIME_DIR/keys
trap 'exec 7>&- 2>/dev/null; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
// the person clicks each test window once it is up (a headless shell gives a new window no focus while its
// overview has the keyboard), and the desktop's windows are written to desk.jsonl. Over D-Bus (org.test.Probe),
// Activate(title) is the person clicking that window again.
const IFACE = '<node><interface name="org.test.Probe">' +
    '<method name="Activate"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>' +
    '</interface></node>';
export default class Probe extends Extension {
    Activate(title) {
        const w = global.get_window_actors().map(a => a.meta_window).find(w => w.get_title() === title);
        if (!w)
            return false;
        Main.overview.hide();
        Main.activateWindow(w);
        return true;
    }
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/test/Probe');
        this._own = Gio.bus_own_name(Gio.BusType.SESSION, 'org.test.Probe', 0, null, null, null);
        this._clicked = new Set();
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            const windows = global.get_window_actors().map(a => a.meta_window);
            for (const w of windows) {
                const t = w.get_title() ?? '';
                if (t.startsWith('b13-') && !this._clicked.has(w)) {
                    this._clicked.add(w);
                    Main.overview.hide();
                    Main.activateWindow(w);
                }
            }
            GLib.file_set_contents('$OUT/desk.jsonl', windows
                .map(w => JSON.stringify({title: w.get_title(), focus: w.has_focus()})).join('\n') + '\n');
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
dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG LC_ALL
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.desktop.input-sources sources "[('xkb', 'us')]"
# PipeWire, for the bridge's screen-sharing session, which its forwarded input needs
if [ -n "$PW" ] && [ -n "$WP" ]; then
  pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"; sleep 0.3
  wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"; sleep 0.3
else
  echo "(no PipeWire here: the forwarded-input checks are left out)"
fi
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for n in org.xwlbridge.Windows org.test.Probe; do
  for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
    -m org.freedesktop.DBus.GetNameOwner $n >/dev/null 2>&1 && break; sleep 0.1; done
done
# the person's keyboard: the seat has one from here on
mkfifo "$FIFO"
python3 "$HERE/keymap_probe.py" inject "$FIFO" "$OUT/inject.ready" >"$OUT/inject.log" 2>&1 & PIDS="$PIDS $!"
exec 7>"$FIFO"
for i in $(seq 100); do [ -e "$OUT/inject.ready" ] && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
BPID=$!
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
for i in $(seq 100); do grep -q 'uploaded the compositor keymap' "$OUT/bridge.log" && break; sleep 0.1; done; sleep 2
B() { env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 GDK_BACKEND=x11 "$@"; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
focused() { grep -c "\"title\":\"$1\",\"focus\":true" "$OUT/desk.jsonl" 2>/dev/null; }
gone() { grep -c "\"title\":\"$1\"" "$OUT/desk.jsonl" 2>/dev/null; }
wait_focused() { for i in $(seq 150); do [ "$(focused "$1")" = 1 ] && return 0; sleep 0.1; done; return 1; }
activate() { gdbus call --session -d org.test.Probe -o /org/test/Probe -m org.test.Probe.Activate "$1" >/dev/null 2>&1
  wait_focused "$1"; sleep 0.3; }
# a Shift tap first (the first key right after a focus change can be lost, on GNOME's own Xwayland too), then the keys
send() { local m=$OUT/mark.$RANDOM; echo "key 42" >&7; echo "sleep 0.5" >&7
  for k in "$@"; do echo "key $k" >&7; done; echo "mark $m" >&7
  for i in $(seq 200); do [ -e "$m" ] && break; sleep 0.05; done; sleep 0.5; }
# xev's KeyPress keysyms, the Shift taps left out
syms() { python3 "$HERE/keymap_probe.py" xev "$1" | awk '$4 != "Shift_L" { printf "%s", $4 }'; }
text() { cat "$1" 2>/dev/null; }
grew() { case $2 in "$1"*) echo "${2#"$1"}" ;; *) echo "(not a continuation of [$1]: [$2])" ;; esac; }
# what READER (a command) gives beyond BEFORE, once it has changed (up to 3 s) and settled
since() { local reader=$1 before=$2
  for i in $(seq 30); do [ "$($reader)" != "$before" ] && break; sleep 0.1; done; sleep 0.3
  grew "$before" "$($reader)"; }
xev_syms() { syms "$OUT/xev.log"; }
entry() { text "$OUT/entry"; }
xterm_text() { text "$OUT/xterm.txt"; }
restarts() { grep -c 'xvfb: restarting the agent' "$OUT/bridge.log"; }
agents() { grep -c 'reverse input on master' "$OUT/bridge.log"; }
taken() { grep -c 'core keyboard focus was .*taking it back' "$OUT/bridge.log"; }
# the windows that stay open through every restart
B xev -name b13-xev -event keyboard >"$OUT/xev.log" 2>&1 & PIDS="$PIDS $!"
wait_focused b13-xev; check "the long-lived xev is shown and has the desktop's keyboard" "$(focused b13-xev)" 1
B python3 "$HERE/keymap_probe.py" gtk b13-gtk "$OUT/entry" >"$OUT/gtk.log" 2>&1 & PIDS="$PIDS $!"
wait_focused b13-gtk; check "the long-lived GTK 3 entry is shown and has the desktop's keyboard" "$(focused b13-gtk)" 1
if [ -n "$XTERM" ]; then
  : >"$OUT/xterm.txt"
  B xterm -T b13-xterm -e sh -c 'stty -icanon -echo min 1 time 0; exec cat >"$0"' "$OUT/xterm.txt" >"$OUT/xterm.log" 2>&1 &
  PIDS="$PIDS $!"
  wait_focused b13-xterm; check "the long-lived xterm is shown and has the desktop's keyboard" "$(focused b13-xterm)" 1
else
  echo "(no xterm here: its checks are left out)"
fi
LETTERS=(a b c d e f g h i j k l m n o p q r s t u)
CODES=(30 48 46 32 18 33 34 35 23 36 37 38 50 49 24 25 16 19 31 20 22)
# round R: letter R from the person's keyboard into every shown window, digit R % 10 from xdotool into the entry
typing() { local r=$1 when=$2 l=${LETTERS[$1]} c=${CODES[$1]} d=$(( $1 % 10 )) before
  activate b13-xev; before=$(xev_syms); send $c
  check "$when: the long-lived xev gets $l" "$(since xev_syms "$before")" "$l"
  activate b13-gtk; before=$(entry); send $c
  check "$when: the long-lived GTK 3 entry gets $l" "$(since entry "$before")" "$l"
  # (once the person's key is there: the two come from different sources, whose order mutter keeps no promise of)
  if [ -n "$PW" ] && [ -n "$WP" ]; then
    before=$(entry); B xdotool key $d
    check "$when: the long-lived GTK 3 entry gets xdotool's $d through the desktop" "$(since entry "$before")" "$d"
  fi
  if [ -n "$XTERM" ]; then
    activate b13-xterm; before=$(xterm_text); send $c
    check "$when: the long-lived xterm gets $l" "$(since xterm_text "$before")" "$l"
  fi
  B xev -name "b13-new$r" -event keyboard >"$OUT/xev_new$r.log" 2>&1 & local wpid=$!
  wait_focused "b13-new$r"; send $c; kill $wpid 2>/dev/null; wait $wpid 2>/dev/null
  check "$when: a new xev gets $l" "$(syms "$OUT/xev_new$r.log")" "$l"
  for i in $(seq 50); do [ "$(gone "b13-new$r")" = 0 ] && break; sleep 0.1; done; }
typing 0 "before any restart"
check "before any restart: the agent has the core keyboard on a window of its own" "$(taken)" 0
echo "agent 0: X client $(B python3 "$HERE/restart_probe.py" focus | awk '{print $2}')"
for r in $(seq 1 "$RESTARTS"); do
  t0=$(date +%s)
  read -r kfocus abase < <(B python3 "$HERE/restart_probe.py" focus)
  n0=$(restarts) a0=$(agents) k0=$(taken)
  B xkill -id "$kfocus" >"$OUT/xkill_$r.log" 2>&1
  # odd rounds: a client connects at once, while the agent is gone (its slot is the lowest free one)
  if [ $((r % 2)) = 1 ]; then
    B python3 "$HERE/restart_probe.py" client "b13-gap$r" "$OUT/gap_$r" >"$OUT/gap_$r.log" 2>&1 & gpid=$!
  fi
  for i in $(seq 100); do [ "$(restarts)" -gt "$n0" ] && break; sleep 0.1; done
  for i in $(seq 100); do [ "$(agents)" -gt "$a0" ] && break; sleep 0.1; done
  check "restart $r: the agent (X client $abase) was restarted" "$(restarts)/$(agents)" "$((n0 + 1))/$((a0 + 1))"
  sleep 1.5
  read -r _ nbase < <(B python3 "$HERE/restart_probe.py" focus)
  if [ $((r % 2)) = 1 ]; then
    gbase=$(awk '$1 == "own" { print $2 }' "$OUT/gap_$r")
    echo "restart $r: agent X client $abase -> $nbase; the client that came meanwhile is $gbase"
    wait_focused "b13-gap$r"; sleep 0.5
    gwin=$(awk '$1 == "own" { print $3 }' "$OUT/gap_$r")
    check "restart $r: the client that connected while the agent was gone is adopted (its core focus is its own window)" \
      "$(awk '$1 == "focus" { f = $2 } END { print f }' "$OUT/gap_$r")" "$gwin"
    kill $gpid 2>/dev/null; wait $gpid 2>/dev/null
    for i in $(seq 50); do [ "$(gone "b13-gap$r")" = 0 ] && break; sleep 0.1; done
  else
    echo "restart $r: agent X client $abase -> $nbase$([ "$abase" = "$nbase" ] && echo " (the departed agent's slot)")"
  fi
  typing "$r" "after restart $r"
  check "after restart $r: the agent never took the keyboard of shown windows" "$(( $(taken) - k0 ))" 0
  left=$(( 22 - ($(date +%s) - t0) )); [ $left -gt 0 ] && [ "$r" -lt "$RESTARTS" ] && sleep $left
done
check "the bridge still runs" "$(kill -0 $BPID 2>/dev/null && echo yes || echo no)" yes
echo quit >&7
grep -E 'agent|taking it back|X error|bridge.s own window' "$OUT/bridge.log" | tail -12
echo "run_agent_restart.sh ($ENGINE, $RESTARTS restarts): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
