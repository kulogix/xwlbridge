#!/bin/bash
# Titles of shown windows under -showwindows, end to end: a headless gnome-shell (GNOME 49/50), the bridge given
# as $1 with -showwindows on the engine given as $2 (xvnc by default), and X clients (title_probe.py) whose
# _NET_WM_NAME / WM_NAME are set byte for byte: a 4096-byte Latin-1 WM_NAME, a _NET_WM_NAME longer than 4096 bytes,
# titles whose first 513 bytes hold more than 512 characters, COMPOUND_TEXT, NULs, invalid UTF-8, a wrong type, an
# empty one, and live changes. Each shown window's title on the desktop must be the one mutter gives the same X window
# on GNOME's own Xwayland (x11/window-props.c set_title_text): mutter counts the characters in the first 513 BYTES and
# cuts to 512 characters only when that is more than 512, so only a title that begins with 513 single-byte characters
# is cut and a multi-byte title is kept whole. What one Wayland request carries (wire::SET_TITLE) cuts it further,
# and every shown window must stay shown: one Wayland connection carries them all, and a request the compositor
# refuses (longer than 4096 bytes) or a NUL in a string would close every one of them. Where the shell has its own
# Xwayland (on demand), each probe also runs there and the two titles are compared, R against B. Run it in a
# container or VM with gnome-shell, the engine and python3-xlib, never inside your own desktop session (it refuses
# to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_titles.sh /xwlbridge xvnc
#
# ONLY=name,... runs only the cases named (to see one failure of an older bridge at a time).
# SHELL_EXTERNAL=1 uses a gnome-shell that already runs (WAYLAND_DISPLAY, XDG_RUNTIME_DIR and
# DBUS_SESSION_BUS_ADDRESS point at it, and its probe extension writes DESK=file every 100 ms, as the one below
# does; SHELL_DESC names it in the output), for shells of other GNOME versions in another container. OUT=dir keeps the logs there.
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_titles.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_titles.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_titles.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_titles.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_titles.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""
if [ "${SHELL_EXTERNAL:-0}" = 1 ]; then
  : "${DESK:?SHELL_EXTERNAL=1 needs DESK}" "${WAYLAND_DISPLAY:?}" "${XDG_RUNTIME_DIR:?}"
  trap 'kill $PIDS 2>/dev/null' EXIT
  RX="" RXAUTH=""
else
  command -v gnome-shell >/dev/null || { echo "run_titles.sh: gnome-shell is not installed here" >&2; exit 2; }
  if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
       --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
    echo "run_titles.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
  fi
  export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
  # a desktop session's locale: mutter decodes a STRING WM_NAME into the locale's encoding (C would lose Latin-1)
  export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL
  unset WAYLAND_DISPLAY DISPLAY
  DESK=$OUT/desk.jsonl
  trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
  EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
  cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
  echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["46", "47", "48", "49", "50"]}' >"$EX/probe@test/metadata.json"
  # every window: its title, its class (a Wayland window's app id) and whether an X client (GNOME's own Xwayland) made it
  cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
export default class Probe extends Extension {
    enable() {
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            GLib.file_set_contents('$DESK', global.get_window_actors().map(a => a.meta_window)
                .map(w => JSON.stringify({title: w.get_title(), cls: w.get_wm_class(),
                                          x11: w.get_client_type() === Meta.WindowClientType.X11}))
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
  ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
  ${SHELL_WRAP:-} gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
  export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
  for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
    -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
  # the shell's own X display (Xwayland on demand): R, the reference
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && RX=:$RX
  # its clients authenticate with mutter's cookie file
  RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
fi
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
if [ "${SHELL_EXTERNAL:-0}" = 1 ]; then SHELL_IS="${SHELL_DESC:-an external gnome-shell}"; else
  SHELL_IS="GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$')"; fi
echo "$SHELL_IS; engine $ENGINE; reference X display: ${RX:-none}"
PASS=0 FAIL=0
# a failure's whole values are kept in OUT/fail.N (got, then want)
check() {
  if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else
    FAIL=$((FAIL+1)); printf '%s\n%s\n' "$2" "$3" >"$OUT/fail.$FAIL"
    echo "FAIL $1: got [${2:0:100}] (${#2} bytes quoted), want [${3:0:100}] (${#3}; both in fail.$FAIL)"
  fi
}
# the title of the window of class $1 made by X ($2 = true) or by the bridge ($2 = false), JSON-quoted, or none
title_of() {
  python3 - "$DESK" "$1" "$2" <<'P' 2>/dev/null || echo none
import json, sys
path, cls, x11 = sys.argv[1], sys.argv[2], sys.argv[3] == 'true'
hits = []
for line in open(path, encoding='utf-8'):
    line = line.strip()
    if line:
        w = json.loads(line)
        if w.get('cls') == cls and bool(w.get('x11')) == x11:
            hits.append(w.get('title'))
print(json.dumps(hits[0]) if len(hits) == 1 else ('none' if not hits else f'{len(hits)} windows'))
P
}
# $1 (a python expression) as JSON: the title mutter gives an X window, R
want() { python3 -c 'import json,sys; print(json.dumps(eval(sys.argv[1])))' "$1"; }
# JSON title $1 as far as one xdg_toplevel.set_title carries it (wire::SET_TITLE, 4083 bytes): B for R's $1
carried() {
  python3 -c '
import json, sys
t = json.loads(sys.argv[1])
b = t.encode("utf-8")[:4083]
print(json.dumps(b.decode("utf-8", "ignore")))' "$1"
}
wait_shown() { # $1 class $2 x11
  for i in $(seq 100); do [ "$(title_of "$1" "$2")" != none ] && return 0; sleep 0.1; done; return 1
}
probe() { env -u WAYLAND_DISPLAY python3 "$HERE/title_probe.py" "$@"; }
alive() { # every window still shown: the keeper and the bridge's thread
  check "$1: the keeper window is still shown" "$(title_of tp-keeper false)" '"titleprobe keeper"'
  check "$1: the bridge's window thread is still running" "$(grep -c -- '-showwindows: stopped\|panicked' "$OUT/bridge.log")" 0
}
# B's title against R's: mutter's title as far as one request carries it, and (with R) GNOME's own Xwayland's
titles() { # $1 name, $2 class, $3 R's title wanted (JSON)
  local b r; b=$(title_of "$2" false)
  check "$1: shown with mutter's title (as far as one request carries it)" "$b" "$(carried "$3")"
  if [ -n "$RX" ]; then
    r=$(title_of "$2" true)
    check "$1: GNOME's own Xwayland shows that title" "$r" "$3"
    check "$1: the same title as on GNOME's own Xwayland (as far as one request carries it)" "$b" "$(carried "$r")"
  fi
}
# ONLY=name,name runs only those cases (the keeper and after-all always run)
picked() { [ -z "${ONLY:-}" ] || [ "$1" = after-all ] || [[ ",$ONLY," == *",$1,"* ]]; }
# $1 name, $2 R's title (a python expression), the rest: title_probe.py arguments for both displays
case_() {
  picked "$1" || return 0
  local name=$1 wanted cls=tp-$1 stop=$OUT/stop.$1; wanted=$(want "$2"); shift 2
  DISPLAY=:20 probe --class "$cls" --stop "$stop" "$@" >"$OUT/probe.$name.b" 2>&1 & local pb=$!
  local pr=""
  if [ -n "$RX" ]; then DISPLAY=$RX XAUTHORITY=$RXAUTH probe --class "$cls" --stop "$stop" "$@" >"$OUT/probe.$name.r" 2>&1 & pr=$!; fi
  wait_shown "$cls" false; [ -n "$RX" ] && wait_shown "$cls" true
  titles "$name" "$cls" "$wanted"
  touch "$stop"; wait $pb $pr 2>/dev/null
  alive "$name"
}
# live changes of a shown window's title (PropertyNotify)
live() { # $1 name, $2 R's title (a python expression), the rest: --then-... arguments
  picked "$1" || return 0
  local name=$1 wanted cls=tp-$1; wanted=$(want "$2"); shift 2
  DISPLAY=:20 probe --class "$cls" --wm text:before --go "$OUT/go.$name" --stop "$OUT/stop.$name" "$@" >"$OUT/probe.$name.b" 2>&1 & local pb=$!
  local pr=""
  if [ -n "$RX" ]; then DISPLAY=$RX XAUTHORITY=$RXAUTH probe --class "$cls" --wm text:before --go "$OUT/go.$name" --stop "$OUT/stop.$name" "$@" >"$OUT/probe.$name.r" 2>&1 & pr=$!; fi
  wait_shown "$cls" false; [ -n "$RX" ] && wait_shown "$cls" true
  check "$name: shown before the change" "$(title_of "$cls" false)" '"before"'
  touch "$OUT/go.$name"
  local w; w=$(carried "$wanted")
  for i in $(seq 50); do [ "$(title_of "$cls" false)" = "$w" ] && break; sleep 0.1; done; sleep 0.3
  titles "$name" "$cls" "$wanted"
  touch "$OUT/stop.$name"; wait $pb $pr 2>/dev/null
  alive "$name"
}
DISPLAY=:20 probe --class tp-keeper --wm 'text:titleprobe keeper' --stop "$OUT/stop.keeper" >"$OUT/probe.keeper" 2>&1 & PIDS="$PIDS $!"
wait_shown tp-keeper false
check "the keeper window is shown" "$(title_of tp-keeper false)" '"titleprobe keeper"'
# mutter's cut counts the characters in the first 513 bytes; the sender cuts to one request's bytes
case_ plain '"Grüße 日本"' --net 'text:Grüße 日本'
case_ latin1-4096 '"é" * 4096' --wm rep:e9:4096
case_ net-4098 '"日" * 1366' --net urep:日:1366
case_ request-4096 '"é" * 2041' --net 'urep:é:2041' --wm text:unused
case_ ascii-600 '"x" * 512' --wm urep:x:600
case_ ascii-512 '"x" * 512' --wm urep:x:512
case_ cyrillic-600 '"ж" * 600' --net urep:ж:600
case_ wm-nul '"first"' --wm 'text:first\0second'
case_ net-nul '"fallback"' --net 'text:a\0b' --wm text:fallback
case_ net-bad-utf8 '"fallback"' --net hex:4772fcdf65 --wm text:fallback
case_ net-wrong-type '"fallback"' --net text:not-a-net-wm-name --net-type string --wm text:fallback
case_ net-empty '""' --net hex: --wm text:fallback
case_ compound '"Grüße"' --wm-type compound --wm 'hex:47721b2d41fcdf65'
live live-latin1-4096 '"é" * 4096' --then-wm rep:e9:4096
live live-wm-nul '"first"' --then-wm 'text:first\0second'
case_ after-all '"a window after all of them"' --net 'text:a window after all of them'
touch "$OUT/stop.keeper"
echo "run_titles.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -30; }
[ $FAIL -eq 0 ]
