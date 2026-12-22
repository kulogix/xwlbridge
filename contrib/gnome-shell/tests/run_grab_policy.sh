#!/bin/bash
# Which X keyboard grabs may take the desktop's shortcuts, the bridge's verdict against mutter's own for its Xwayland
# in the same session: a headless gnome-shell (GNOME 49/50) run with MUTTER_DEBUG=wayland, so mutter logs "XWayland
# window ... has a grab granted" for every active keyboard grab of GNOME's own Xwayland it grants
# (meta_xwayland_grab_is_granted), and the bridge given as $1 with -showwindows -verbose on the engine given as $2
# (xvnc by default), which logs what a keyboard grab of each shown window would get (at its map, and at every
# _XWAYLAND_MAY_GRAB_KEYBOARD); $3 screen runs the bridge with -showscreen as well (windows, the default: without). The
# same X probe (grab_probe.py) runs on both displays per case: a WM_CLASS given
# byte for byte, an announcement in some format or to some window (or none), then XGrabKeyboard. A case passes when
# mutter's verdict (R) and the bridge's (B) are both the expected one, for mutter's system list, the user's
# org.gnome.mutter.wayland xwayland-grab-access-rules (changed live, between cases, with gsettings), deny rules,
# GPatternSpec wildcards and jokers on Latin-1, and the announcement's format and lifetime. This checks the
# verdicts alone; what a granted grab does on the desktop is run_inhibit_grant.sh's. Run it in a container or VM with gnome-shell, the engine, python3-xlib
# and python3-dbus, never inside your own desktop session (it refuses to run where a gnome-shell already owns
# org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_grab_policy.sh /xwlbridge xvnc [windows|screen]
#
# ONLY=name,... runs only the cases named. OUT=dir keeps the logs there.
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_grab_policy.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [windows|screen]}; ENGINE=${2:-xvnc}; MODE=${3:-windows}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_grab_policy.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
case $MODE in windows) FLAG=-showwindows ;; screen) FLAG="-showwindows -showscreen" ;; *) echo "run_grab_policy.sh: unknown mode $MODE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN gsettings python3; do
  command -v $t >/dev/null || { echo "run_grab_policy.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_grab_policy.sh: python3-xlib or python3-dbus is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_grab_policy.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_grab_policy.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) LANG=C.UTF-8 LC_ALL=C.UTF-8; chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; FIFO=$XDG_RUNTIME_DIR/keys
trap 'exec 7>&- 2>/dev/null; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG LC_ALL
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
RULES=org.gnome.mutter.wayland
MUTTER_DEBUG=wayland gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# a keyboard on the seat (GNOME's Xwayland asks mutter for keyboard grabs only through a seat keyboard)
mkfifo "$FIFO"
python3 "$HERE/keymap_probe.py" inject "$FIFO" "$OUT/inject.ready" >"$OUT/inject.log" 2>&1 & PIDS="$PIDS $!"
exec 7>"$FIFO"
for i in $(seq 100); do [ -e "$OUT/inject.ready" ] && break; sleep 0.1; done
# (mutter makes the session's virtual keyboard at its first key: a Shift tap)
echo "key 42" >&7; echo "mark $OUT/inject.key" >&7
for i in $(seq 100); do [ -e "$OUT/inject.key" ] && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome $FLAG -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
for i in $(seq 100); do grep -q "mutter's rules for X keyboard grabs" "$OUT/bridge.log" && break; sleep 0.1; done
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; $FLAG"
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
check "the bridge reads mutter's system list from the installed schema" \
  "$(grep -o "the system list \"[^\"]*\" (as [^)]*)" "$OUT/bridge.log" | head -1)" \
  "the system list \"gnome-boxes,remote-viewer,virt-viewer,virt-manager,vinagre,vncviewer,Xephyr\" (as /usr/share/glib-2.0/schemas/org.gnome.mutter.wayland.gschema.xml says)"
check "the bridge reads the user's rules with gsettings" \
  "$(grep -o 'xwayland-grab-access-rules \[\] (gsettings)' "$OUT/bridge.log" | head -1)" 'xwayland-grab-access-rules [] (gsettings)'
# $1 the rules (a GVariant string array): set them, and wait for the bridge to log them
rules() {
  local before after t0 t1; before=$(grep -c 'xwayland-grab-access-rules is now' "$OUT/bridge.log")
  t0=$(date +%s%N); gsettings set $RULES xwayland-grab-access-rules "$1"
  for i in $(seq 300); do after=$(grep -c 'xwayland-grab-access-rules is now' "$OUT/bridge.log"); [ "$after" -gt "$before" ] && break; sleep 0.01; done
  t1=$(date +%s%N)
  check "rules $1: the bridge follows the change" "$((after - before))" 1
  echo "     (logged $(( (t1 - t0) / 1000000 )) ms after gsettings set, which is when the bridge's thread next ran)"
  sleep 0.3
}
# B's verdict for its window $1: the last one the bridge logged (G granted, N not granted or denied), and why
# (from line $2 on: X ids repeat between cases)
b_verdict() { tail -n "+$2" "$OUT/bridge.log" | grep -- "-showwindows: $1 .*a keyboard grab of it would" | tail -1 | sed 's/.*shortcuts (\(.*\))$/\1/'; }
gn() { case "$1" in granted*) echo G ;; "not granted"*|denied*) echo N ;; *) echo "none" ;; esac; }
# R's: whether mutter logged the grant for its window $1
r_verdict() { grep -q "XWayland window $1 ($2) has a grab granted" "$OUT/shell.log" && echo G || echo N; }
picked() { [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$1,"* ]]; }
hex() { printf '%b' "$1" | od -An -tx1 | tr -d ' \n'; }
# $1 R|B, $2 name, the rest: grab_probe.py arguments; returns once the probe's grab is over. One display at a time:
# mutter pairs a surface of its Xwayland with an X window by number for any client, so a surface the bridge makes
# while GNOME's Xwayland maps a window can be taken (the B11 bug, fixed on its own branch), which ends the bridge's
# connection; the probes do not overlap so that this test checks the policy alone.
probe() {
  local d=$1 name=$2; shift 2
  if [ "$d" = R ]; then env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" python3 "$HERE/grab_probe.py" --title "gp-$name-$d" --stop "$OUT/stop.$name.$d" --grab "$@" >"$OUT/probe.$name.$d" 2>&1 &
  else env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/grab_probe.py" --title "gp-$name-$d" --stop "$OUT/stop.$name.$d" --grab "$@" >"$OUT/probe.$name.$d" 2>&1 & fi
  local p=$!
  for i in $(seq 100); do grep -q '^grab' "$OUT/probe.$name.$d" && break; sleep 0.1; done
  sleep 1.2
  touch "$OUT/stop.$name.$d"; wait $p 2>/dev/null
  sleep 0.3
}
# $1 name, $2 want (G|N), $3 why B decides so (a prefix of its verdict), the rest: grab_probe.py arguments
case_() {
  picked "$1" || return 0
  local name=$1 want=$2 why=$3; shift 3
  probe R "$name" "$@"
  local from; from=$(( $(wc -l <"$OUT/bridge.log") + 1 ))
  probe B "$name" "$@"
  local rw bw; rw=$(awk '/^window/{print $2}' "$OUT/probe.$name.R"); bw=$(awk '/^window/{print $2}' "$OUT/probe.$name.B")
  check "$name: the X grab succeeded on both displays" "$(grep '^grab' "$OUT/probe.$name.R") / $(grep '^grab' "$OUT/probe.$name.B")" "grab 0 / grab 0"
  local r b why_b; r=$(r_verdict "$rw" "gp-$name-R"); why_b=$(b_verdict "$bw" "$from"); b=$(gn "$why_b")
  check "$name: mutter's verdict for GNOME's own Xwayland (R)" "$r" "$want"
  check "$name: the bridge's verdict (B) is mutter's" "$b" "$r"
  check "$name: the bridge's reason" "${why_b:0:${#why}}" "$why"
}
H_VIEWER=$(hex 'remote-viewer\0Remote-viewer\0')
# mutter's system list, by instance or class, case-sensitively and as the whole string
case_ viewer-instance G "granted by the rule 'remote-viewer'" --class-hex "$H_VIEWER"
case_ viewer-case N "not granted" --class-hex "$(hex 'Remote-viewer\0REMOTE-VIEWER\0')"
case_ xephyr-class G "granted by the rule 'Xephyr'" --class-hex "$(hex 'xephyr-test\0Xephyr\0')"
case_ prefix-only N "not granted" --class-hex "$(hex 'remote-viewer-2\0Remote-viewer-2\0')"
case_ xterm N "not granted" --class-hex "$(hex 'xterm\0XTerm\0')"
# the announcement: format 32 l[0]; retracted; only l[0] counts
case_ announce G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 32:0
case_ announce-zero N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:none
case_ announce-retracted N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --announce 32:none
case_ announce-l1 N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:4
# formats 8 and 16: Xlib's 8-byte l[0] over the first 8 data bytes (a 64-bit host)
case_ format8-byte5 G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 8:5
case_ format8-byte9 N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 8:9
case_ format16-byte7 G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 16:7
# where it is sent, and how long it lasts
case_ before-map N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --announce-before-map
# (mutter sets a managed window's _NET_WM_USER_TIME_WINDOW aside for everything but its property changes: a child
# here, the window itself at the end; a window mapped before another names it keeps its own messages)
case_ user-time-window N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --to-user-time-window
case_ named-by-other G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --named-by-other
case_ remapped N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --remap
# WM_CLASS as mutter reads it
case_ no-wm-class N "not granted"
case_ utf8-string-type N "not granted" --class-hex "$H_VIEWER" --class-type UTF8_STRING
case_ no-nul G "granted by the rule 'remote-viewer'" --class-hex "$(hex 'remote-viewer')"
# the user's rules, live: deny over the system list and the announcement, wildcards, jokers on Latin-1, '' and '!'
rules "['!remote-viewer', 'VirtualBox*', 'vm?are', 'caf?', '!Wine*', '', '!']"
case_ deny-system-rule N "denied by the rule '!remote-viewer'" --class-hex "$H_VIEWER"
case_ deny-over-announce N "denied by the rule '!remote-viewer'" --class-hex "$H_VIEWER" --announce 32:0
case_ wildcard G "granted by the rule 'VirtualBox*'" --class-hex "$(hex 'VirtualBoxVM\0VirtualBox Machine\0')"
case_ joker G "granted by the rule 'vm?are'" --class-hex "$(hex 'vmware\0Vmware\0')"
case_ joker-latin1 G "granted by the rule 'caf?'" --class-hex "$(hex 'caf\xe9\0Caf\xe9\0')"
case_ joker-utf8-bytes N "not granted" --class-hex "$(hex 'caf\xc3\xa9\0X\0')"
case_ deny-class N "denied by the rule '!Wine*'" --class-hex "$(hex 'game.exe\0Wine-game\0')" --announce 32:0
case_ empty-rule-no-class G "granted by the rule ''"
case_ bang-alone-ignored N "not granted" --class-hex "$(hex 'xterm\0XTerm\0')"
rules "['*']"
case_ star G "granted by the rule '*'" --class-hex "$(hex 'xterm\0XTerm\0')"
rules "['!*']"
case_ deny-all N "denied by the rule '!*'" --class-hex "$(hex 'game\0Game\0')" --announce 32:0
case_ deny-all-system N "denied by the rule '!*'" --class-hex "$H_VIEWER"
rules "@as []"
case_ back-to-system G "granted by the rule 'remote-viewer'" --class-hex "$H_VIEWER"
# override-redirect windows (a popup of their owner, or a -showscreen member): mutter manages them too, but never loads
# their _NET_WM_USER_TIME_WINDOW (its hook has no INCLUDE_OR), so one that names itself keeps its announcement (at an
# XID of its own, as the self case below)
case_ or-announce G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --override-redirect
case_ or-self-user-time-window G "granted: the window announced it" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --self-user-time-window --override-redirect --id-offset 64
# last, and at an XID of its own: after a window that is its own _NET_WM_USER_TIME_WINDOW, mutter grants nothing to a
# later window with the same XID (measured)
case_ self-user-time-window N "not granted" --class-hex "$(hex 'game\0Game\0')" --announce 32:0 --self-user-time-window --id-offset 32
check "the bridge's window thread is still running" "$(grep -c -- '-showwindows: stopped\|panicked' "$OUT/bridge.log")" 0
echo "run_grab_policy.sh ($ENGINE, $MODE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (grabs)"; grep -i 'grab' "$OUT/bridge.log" | cut -c1-300 | tail -30; }
[ $FAIL -eq 0 ]
