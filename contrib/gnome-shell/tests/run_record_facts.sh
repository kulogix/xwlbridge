#!/bin/bash
# The window manager's facts under -showwindows, end to end: a headless gnome-shell (GNOME 49/50), the bridge given as
# $1 with -showwindows -verbose on the engine given as $2 (xvnc by default), and record_facts_probe.py, an X client
# with a shown window that makes every request the bridge reads as a window-manager fact through its one RECORD
# context (grabs with their reply statuses, warps, an XdndStatus client message, cursor hiding, screen-saver
# requests). Each must arrive in the bridge's -showwindows thread exactly once and in order (its "record fact:"
# log line), the probe's synthetic key press, its XIM client messages (which carry what is typed) and its Suspend
# of the wrong length must not, and the probe's end must follow. Then a client with no shown window makes grabs
# whose facts only the facts' eventfd can wake the -showwindows thread for: each must be logged within 100 ms. The
# engine must keep running with the context (Xorg aborts on a context whose ranges overflow its interval
# lists). Run it in a container or VM with gnome-shell, the engine and python3-xlib, never inside your own desktop
# session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_record_facts.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_record_facts.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_record_facts.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_record_facts.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_record_facts.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_record_facts.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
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
                .map(w => JSON.stringify({title: w.get_title()})).join('\n') + '\n');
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
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!
PIDS="$PIDS $BPID"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
export DISPLAY=:20
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
shown() { grep -c '"title":"factprobe"' "$OUT/desk.jsonl" 2>/dev/null; }
check "the RECORD context has every fact's range (8 ranges, Xorg's request list full but not over)" \
  "$(grep -c 'xvfb: RECORD context: 8 ranges (request 16/16, .* reply 2/14, .*XInput yes, XFIXES yes, MIT-SCREEN-SAVER yes, XKEYBOARD yes$' "$OUT/bridge.log")" 1
check "the -showwindows thread follows the facts" \
  "$(grep -c -- '-showwindows: record facts: following' "$OUT/bridge.log")" 1
GO=$OUT/go
env -u WAYLAND_DISPLAY python3 "$HERE/record_facts_probe.py" "$GO" >"$OUT/probe.out" 2>"$OUT/probe.err" & P=$!
for i in $(seq 100); do [ "$(shown)" = 1 ] && break; sleep 0.1; done
check "the probe's window is shown on the desktop" "$(shown)" 1
for i in $(seq 50); do grep -q '^keyboard ' "$OUT/probe.out" && break; sleep 0.1; done
check "the probe is on the reverse master's keyboard" \
  "$(grep -c '^keyboard [0-9]* xwlbridge-reverse keyboard$' "$OUT/probe.out")" 1
BASE=$(sed -n 's/^base //p' "$OUT/probe.out")
touch "$GO"; wait $P; check "the probe ran to its end" "$(tail -1 "$OUT/probe.out")" done
# the client's end is the last fact; it waits for the server's next output to any client
T0=$(date +%s%N)
for i in $(seq 100); do grep -q "record fact: ClientGone client $BASE " "$OUT/bridge.log" && break; sleep 0.05; done
echo "the probe's end arrived after $(( ($(date +%s%N) - T0) / 1000000 )) ms"
facts() { grep -o "record fact: .* client $BASE time.*" "$OUT/bridge.log"; }
facts >"$OUT/facts.txt"
WANT="GrabKeyboard UngrabKeyboard GrabKeyboard GrabPointer ChangeActivePointerGrab UngrabPointer GrabButton UngrabButton
GrabKey UngrabKey WarpPointer SendEvent(ClientMessage) ForceScreenSaver XIWarpPointer XIGrabDevice XIUngrabDevice
XIPassiveGrabDevice XIPassiveUngrabDevice XFixesHideCursor XFixesShowCursor ScreenSaverSuspend ScreenSaverSuspend
ClientGone"
check "every fact arrived once, in order (and no synthetic key press, no Suspend of the wrong length)" \
  "$(awk '{print $3}' "$OUT/facts.txt" | tr '\n' ' ' | sed 's/ $//')" "$(echo $WANT)"
nth() { sed -n "$1p" "$OUT/facts.txt"; }
check "GrabKeyboard on the shown window: Success, as the probe saw" \
  "$(nth 1 | grep -c ': Success$') $(grep -c '^sent GrabKeyboard status 0$' "$OUT/probe.out")" "1 1"
check "GrabKeyboard on an unmapped window: NotViewable" "$(nth 3 | grep -c ': NotViewable$')" 1
check "GrabPointer confined to the shown window: Success" "$(nth 4 | grep -c 'confine_to 0x[0-9a-f]* .*: Success$')" 1
XDND=$(sed -n 's/^xdndstatus //p' "$OUT/probe.out")
check "the XdndStatus client message, with its atom's name" \
  "$(nth 12 | grep -c "type XdndStatus (atom $XDND) format 32$")" 1
read -r XIM XIMMORE <<<"$(sed -n 's/^xim //p' "$OUT/probe.out")"
check "XIM's client messages (what is typed) are no facts: no fact, no log line" \
  "$(grep -c "record fact: SendEvent(ClientMessage) client $BASE " "$OUT/bridge.log") \
$(grep -c "(atom ${XIM:-x})\|(atom ${XIMMORE:-x})\|_XIM" "$OUT/bridge.log") $(grep -c '^sent SendEvent(ClientMessage _XIM' "$OUT/probe.out")" "1 0 3"
check "XIWarpPointer of the probe's pointer to 120,90" \
  "$(nth 14 | grep -c "device $(sed -n 's/^pointer //p' "$OUT/probe.out") src .* dst 0x[0-9a-f]* 120,90$")" 1
check "XIGrabDevice on the probe's keyboard: Success" \
  "$(nth 15 | grep -c "device $(sed -n 's/^keyboard \([0-9]*\) .*/\1/p' "$OUT/probe.out") .*: Success$")" 1
check "XIPassiveGrabDevice: F9 with two modifier sets" "$(nth 17 | grep -c 'type 1 detail [0-9]* modifiers \[0x0,0x10\]')" 1
check "Suspend on, then off" "$(nth 21 | grep -c 'suspend true$') $(nth 22 | grep -c 'suspend false$')" "1 1"
# the facts' eventfd wakes the -showwindows thread: a client with no shown window (no X events for that thread)
env -u WAYLAND_DISPLAY python3 "$HERE/record_facts_probe.py" wake "$OUT/bridge.log" >"$OUT/wake.out" 2>"$OUT/wake.err"
WAKE=$(sed -n 's/^wake //p' "$OUT/wake.out"); echo "grab facts logged after (ms): $WAKE"
check "the facts' eventfd wakes the -showwindows thread: 10 grabs of a windowless client, each logged within 100 ms" \
  "$(echo "$WAKE" | awk '{n = 0; for (i = 1; i <= NF; i++) if ($i < 100) n++; print NF, n}')" "10 10"
check "RECORD kept running (no fallback warning)" "$(grep -c "can't follow which client holds which key" "$OUT/bridge.log")" 0
check "no fact was lost" "$(grep -c 'record fact(s) lost' "$OUT/bridge.log")" 0
check "the bridge is still running" "$(kill -0 $BPID 2>/dev/null && echo yes)" yes
check "the engine is still running" "$(env -u WAYLAND_DISPLAY python3 -c 'from Xlib import display; display.Display().sync(); print("yes")' 2>&1)" yes
echo "run_record_facts.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- facts"; cat "$OUT/facts.txt"; echo "--- probe"; cat "$OUT/probe.out" "$OUT/probe.err";
  echo "--- bridge log (record lines)"; grep -i 'record' "$OUT/bridge.log" | tail -40; }
[ $FAIL -eq 0 ]
