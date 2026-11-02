#!/bin/bash
# X clients' grabs on the bridge (B) against GNOME's own Xwayland (R) in the same headless GNOME Shell 50 session.
# B is the bridge given as $1 with -showwindows on the engine given as $2 (xvnc by default); R is the shell's own
# Xwayland. For each display client_grabs.py asks for GrabPointer (owner_events false and true), GrabKeyboard,
# XIGrabDevice on the core master pointer and keyboard and on the client's own ClientPointer and its paired master
# keyboard, then a passive GrabButton that waits for a real click from ct_input.py. unadopted_grabs.py does the same
# for a client that maps no window (xprop/xwininfo/xkill-style "click to select") and one that maps only an
# override-redirect window (slop/rofi), whose ClientPointer stays the core pointer; its GrabKeyboard gets a real key.
# gtk_menu_probe.py opens a GTK 3 menu with a real click, checks that it takes the GTK toplevel's ClientPointer and
# closes on an outside click. Both displays' outputs are printed; the statuses they have in common must be the same.
# The known differences are asserted as such: B holds the virtual core pointer (device 2), so an X client's
# XIGrabDevice of device 2 and an unadopted client's GrabPointer get AlreadyGrabbed (1) on B where R grants them
# (0), and the override-redirect client's keyboard grab gets no real key on B (it holds the core keyboard, and the
# desktop's keys arrive on the reverse keyboard); toolkit grabs from a client with a shown window go to its
# ClientPointer (the reverse master on B) and match R.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_grabs.sh /xwlbridge [xvnc|xvfb]
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_grabs.sh /path/to/xwlbridge [xvnc|xvfb]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; *) echo "run_grabs.sh: ENGINE is xvnc or xvfb" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_grabs.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib; import gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk' 2>/dev/null \
  || { echo "run_grabs.sh: python3-xlib or python3-gi with GTK 3 is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_grabs.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_grabs.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
# stale sockets and their lock files (a stale :20 lock makes the shell's Xwayland take :20)
rm -f /tmp/.X11-unix/X* /tmp/.X*-lock 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R=${RX:-none}"
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
input() { env -u WAYLAND_DISPLAY python3 "$HERE/ct_input.py" "$@" >/dev/null 2>>"$OUT/ct.err"; }
run() { # $1 R|B, $2 script, $3 output, $4 stop marker, $5...: extra env
  local d=$1 script=$2 out=$3 stop=$4; shift 4
  if [ "$d" = R ]; then
    env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" "$@" python3 "$HERE/$script" "$stop" >"$out" 2>&1 &
  else
    env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 "$@" python3 "$HERE/$script" "$stop" >"$out" 2>&1 &
  fi
}
waitline() { # $1 output, $2 regex, $3 seconds (default 15)
  local secs=${3:-15} i
  for i in $(seq $((secs * 10))); do grep -q "$2" "$1" && return 0; sleep 0.1; done
  echo "run_grabs.sh: waited ${secs}s for '$2' in $1" >&2
  tail -n 5 "$1" 2>/dev/null | sed 's/^/  /' >&2
  return 1
}
retry() { echo "run_grabs.sh: $1: no '$2' within 2 s; retrying the click" >&2; }
# $1 R|B, $2 output: run client_grabs.py and click its window once its passive grab is armed
grabs() {
  local d=$1 out=$2 stop=$OUT/stop.grabs.$1
  rm -f "$stop"
  run "$d" client_grabs.py "$out" "$stop" &
  local p=$!
  waitline "$out" '^ready ' 30
  waitline "$out" '^geometry ' 30
  local x y
  read -r _ x y _ <<<"$(grep '^geometry' "$out" | tail -1)"
  input move "$((x + 180))" "$((y + 120))" sleep 300 move "$((x + 180))" "$((y + 120))" sleep 150 click 1 sleep 800
  if ! waitline "$out" '^passive press ' 2; then
    retry "$d" 'passive press'
    input move "$((x + 180))" "$((y + 120))" sleep 300 move "$((x + 180))" "$((y + 120))" sleep 150 click 1
    waitline "$out" '^passive press ' 3
  fi
  waitline "$out" '^passive events' 30
  touch "$stop"; wait $p 2>/dev/null
}
# $1 R|B, $2 output: unadopted clients, clicking a helper X window and sending a key
unadopted() {
  local d=$1 out=$2 stop=$OUT/stop.unadopted.$1
  rm -f "$stop" "$stop".*
  run "$d" unadopted_grabs.py "$out" "$stop" &
  local p=$!
  waitline "$out" '^helper ' 30
  local hx hy hw hh
  read -r _ hx hy hw hh <<<"$(grep '^helper ' "$out" | tail -1)"
  local cx=$((hx + hw / 2)) cy=$((hy + hh / 2)) kind
  for kind in no-window override; do
    waitline "$out" "^$kind ready" 30
    input move "$cx" "$cy" sleep 300 move "$cx" "$cy" sleep 150 click 1 sleep 500
    if [ "$d" = R ] && ! waitline "$out" "^$kind press seen" 2; then
      retry "$d $kind" 'press seen'
      input move "$cx" "$cy" sleep 300 move "$cx" "$cy" sleep 150 click 1
      waitline "$out" "^$kind press seen" 3
    fi
    touch "$stop.$kind"
    waitline "$out" "^$kind click presses" 30
  done
  waitline "$out" '^override key armed' 30
  input move "$cx" "$cy" sleep 200 move "$cx" "$cy" sleep 100 click 1 sleep 300 key a sleep 500
  touch "$stop.override.key"
  waitline "$out" '^override key presses' 30
  touch "$stop"; wait $p 2>/dev/null
}
# $1 R|B, $2 output: run gtk_menu_probe.py, click the menu button, then outside the menu
menu() {
  local d=$1 out=$2 stop=$OUT/stop.menu.$1
  rm -f "$stop"
  run "$d" gtk_menu_probe.py "$out" "$stop" GDK_BACKEND=x11 &
  local p=$!
  waitline "$out" '^ready ' 30
  waitline "$out" '^outside ' 30
  waitline "$out" '^button ' 30
  local bx by ox oy
  read -r _ bx by <<<"$(grep '^button' "$out" | tail -1)"
  read -r _ ox oy <<<"$(grep '^outside' "$out" | tail -1)"
  input move "$bx" "$by" sleep 300 move "$bx" "$by" sleep 150 click 1 sleep 800
  if ! waitline "$out" '^button press' 2; then
    retry "$d" 'button press'
    input move "$bx" "$by" sleep 300 move "$bx" "$by" sleep 150 click 1
    waitline "$out" '^button press' 3
  fi
  waitline "$out" '^menu shown' 30
  waitline "$out" '^menu-xigrab' 30
  input move "$ox" "$oy" sleep 300 move "$ox" "$oy" sleep 150 click 1 sleep 800
  if ! waitline "$out" '^menu hidden' 2; then
    retry "$d" 'menu hidden'
    input move "$ox" "$oy" sleep 300 move "$ox" "$oy" sleep 150 click 1
    waitline "$out" '^menu hidden' 5
  fi
  touch "$stop"; wait $p 2>/dev/null
}
grabs B "$OUT/grabs.B"; grabs R "$OUT/grabs.R"
unadopted B "$OUT/unadopted.B"; unadopted R "$OUT/unadopted.R"
menu B "$OUT/menu.B"; menu R "$OUT/menu.R"
for f in grabs unadopted menu; do
  echo "==== $f on B ($ENGINE)"; cat "$OUT/$f.B"
  echo "==== $f on R (GNOME's Xwayland)"; cat "$OUT/$f.R"
done
# the statuses both displays have: everything except the core pointer, which B holds and R does not
statuses() {
  awk '/^GrabPointer/ {print $1, $2, $NF}
       /^GrabKeyboard/ {print $1, $NF}
       /^XIGrabDevice/ {print $1, $2, $NF}' "$1" \
    | grep -Ev '^XIGrabDevice core-pointer ' | sort
}
check "B's grab statuses are R's (GrabPointer both owner modes, GrabKeyboard, the client's own pointer and keyboard, the core keyboard)" \
  "$(statuses "$OUT/grabs.B")" "$(statuses "$OUT/grabs.R")"
check "an X client's XIGrabDevice of the virtual core pointer gets AlreadyGrabbed on B (the agent holds it)" \
  "$(grep -c '^XIGrabDevice core-pointer .* status=1$' "$OUT/grabs.B")" 1
check "an X client's XIGrabDevice of the virtual core pointer succeeds on R" \
  "$(grep -c '^XIGrabDevice core-pointer .* status=0$' "$OUT/grabs.R")" 1
# the passive GrabButton's real click: two events (press and release), both on the probe's own window
clicked() {
  awk '/^window/ {w = $2}
       /^passive (press|release) window/ {n++; if ($4 != w) bad++}
       END {print n + 0, bad + 0}' "$1"
}
check "the passive GrabButton gets the real click's press and release on B" "$(clicked "$OUT/grabs.B")" "2 0"
check "the passive GrabButton gets the real click's press and release on R" "$(clicked "$OUT/grabs.R")" "2 0"
# the unadopted clients: B refuses their core grabs, R grants them and the click/key arrives
for kind in no-window override; do
  check "$kind client GrabPointer is AlreadyGrabbed on B" \
    "$(grep -c "^$kind GrabPointer owner_events=.* status=1$" "$OUT/unadopted.B")" 2
  check "$kind client GrabPointer succeeds on R" \
    "$(grep -c "^$kind GrabPointer owner_events=.* status=0$" "$OUT/unadopted.R")" 2
  check "$kind client XIGrabDevice of its own (core) pointer is AlreadyGrabbed on B" \
    "$(grep -c "^$kind XIGrabDevice .* status=1$" "$OUT/unadopted.B")" 1
  check "$kind client XIGrabDevice of its own (core) pointer succeeds on R" \
    "$(grep -c "^$kind XIGrabDevice .* status=0$" "$OUT/unadopted.R")" 1
done
check "the no-window client gets the real click on R" \
  "$(grep -c '^no-window click presses 1$' "$OUT/unadopted.R")" 1
check "the no-window client gets no click on B" \
  "$(grep -c '^no-window click presses 0$' "$OUT/unadopted.B")" 1
check "the override-redirect client gets the real click on R" \
  "$(grep -c '^override click presses 1$' "$OUT/unadopted.R")" 1
check "the override-redirect client gets no click on B" \
  "$(grep -c '^override click presses 0$' "$OUT/unadopted.B")" 1
check "the override-redirect client's GrabKeyboard succeeds on B (it lands on the core keyboard)" \
  "$(grep -c '^override GrabKeyboard status=0$' "$OUT/unadopted.B")" 1
check "the override-redirect client's GrabKeyboard succeeds on R" \
  "$(grep -c '^override GrabKeyboard status=0$' "$OUT/unadopted.R")" 1
check "the override-redirect client's keyboard grab gets the real key on R" \
  "$(grep -c '^override key presses 1 helper 0$' "$OUT/unadopted.R")" 1
# on B the real keys arrive on the reverse keyboard, so the core-keyboard grab gets none and the helper gets it
check "the override-redirect client's core-keyboard grab gets no real key on B (the reverse keyboard has it)" \
  "$(grep -c '^override key presses 0 helper 1$' "$OUT/unadopted.B")" 1
check "B's GTK 3 menu opened" "$(grep -c '^menu shown$' "$OUT/menu.B")" 1
check "B's GTK 3 menu closed on the outside click" "$(grep -c '^menu hidden$' "$OUT/menu.B")" 1
check "R's GTK 3 menu opened" "$(grep -c '^menu shown$' "$OUT/menu.R")" 1
check "R's GTK 3 menu closed on the outside click" "$(grep -c '^menu hidden$' "$OUT/menu.R")" 1
check "the GTK 3 menu holds the GTK toplevel's ClientPointer on B" \
  "$(grep -c '^menu-xigrab device=.* status=1$' "$OUT/menu.B")" 1
check "the GTK 3 menu holds the GTK toplevel's ClientPointer on R" \
  "$(grep -c '^menu-xigrab device=.* status=1$' "$OUT/menu.R")" 1
check "the bridge grabs the core pointer itself (not its slaves)" \
  "$(grep -c "the core pointer is grabbed and" "$OUT/bridge.log")" 1
echo "run_grabs.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log" | cut -c1-300; }
[ $FAIL -eq 0 ]
