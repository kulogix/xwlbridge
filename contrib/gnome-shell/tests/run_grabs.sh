#!/bin/bash
# X clients' grabs on the bridge (B) against GNOME's own Xwayland (R) in the same headless GNOME Shell 50 session.
# B is the bridge given as $1 with -showwindows on the engine given as $2 (xvnc by default; xwayland is the bridge's
# own rootful Xwayland, whose pointer input on shown windows goes through its Wayland seat); R is the shell's own
# Xwayland. For each display client_grabs.py asks for GrabPointer (owner_events false and true), GrabKeyboard,
# XIGrabDevice on the core master pointer and keyboard and on the client's own ClientPointer and its paired master
# keyboard, then a passive GrabButton that waits for a real click from ct_input.py, then a GrabKeyboard of its own
# (on B: of the reverse keyboard) that must get a real key. unadopted_grabs.py does the same for a client that maps
# no window (xprop/xwininfo/xkill-style "click to select") and one that maps only an override-redirect window
# (slop/rofi), whose ClientPointer stays the core pointer, so that their keyboard grabs are of the core keyboard:
# the override-redirect client's GrabKeyboard, a dmenu-style client with no window at all (and a real key after its
# grab ends, which must reach the helper again), a rofi -steal-focus-style client that moves the core keyboard's
# focus and lets go within 200 ms, Shift_L held across a grab's start (the grab must get keysyms A and B), and a key
# held 1500 ms in a grab (B's KeyPress count, repeats included, within 25% of R's) all get the desktop's real keys
# as on R, with exact press and release counts (an echo loop would add some). gtk_menu_probe.py opens a GTK 3 menu
# with a real click, checks that it takes the GTK toplevel's ClientPointer and closes on an outside click.
# core_crossing.py maps P over the screen centre, where B's core pointer sits, and Q and O clear of it; the real
# pointer goes O -> P -> O -> Q -> O and the client's core EnterNotify/LeaveNotify must be R's, window by window and
# in order (on B the agent keeps the core pointer's PointerWindows entry on the root, so the X server's
# multi-pointer rule withholds nothing from P and sends them all itself). leave_crossing.py moves a mouse from an X
# window to the desktop, to a Wayland window and to another X window and back, with child windows, a button held, a
# client's grab and a client's warp meanwhile: what the client is told of each step must be R's, on the stock engines
# with detail Nonlinear for Ancestor (its header says why), and the bridge must not show the X root's cursor when the
# pointer comes back to a window that has its own. after_grab.py uses a keyboard grab (a launcher's, a locker's, one
# whose client is killed, a hot key's) and then opens windows and asks for the keyboard with the times of keys typed
# after it: who has the keyboard then must be R's. Both displays' outputs are printed; the
# statuses they have in common must be the same. The known differences are asserted as such: B holds the virtual
# core pointer (device 2), so an X client's XIGrabDevice of device 2 and an unadopted client's GrabPointer get
# AlreadyGrabbed (1) on B where R grants them (0); toolkit grabs from a client with a shown window go to its
# ClientPointer (the reverse master on B) and match R.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_grabs.sh /xwlbridge [xvnc|xvfb|xwayland]
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_grabs.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;;
  *) echo "run_grabs.sh: ENGINE is xvnc, xvfb or xwayland" >&2; exit 2 ;; esac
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
# (the holding session below puts the pointer into the top-left corner first)
gsettings set org.gnome.desktop.interface enable-hot-corners false
x_listening >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R=${RX:-none}"
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up 20; sleep 2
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
# $1 R|B, $2 output: run client_grabs.py, click its window once its passive grab is armed, then send a key to its
# keyboard grab
grabs() {
  local d=$1 out=$2 stop=$OUT/stop.grabs.$1
  rm -f "$stop" "$stop".*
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
  waitline "$out" '^key armed' 30
  input move "$((x + 180))" "$((y + 120))" sleep 200 move "$((x + 180))" "$((y + 120))" sleep 100 click 1 sleep 300 \
    key a sleep 500
  touch "$stop.key"
  waitline "$out" '^adopted key presses' 30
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
  # dmenu: the helper has the keyboard, then the grab and a key; after the ungrab another key
  waitline "$out" '^dmenu armed' 30
  input move "$cx" "$cy" sleep 200 move "$cx" "$cy" sleep 100 click 1 sleep 300
  touch "$stop.dmenu"
  waitline "$out" '^dmenu key armed' 30
  input key a sleep 500
  touch "$stop.dmenu.key"
  waitline "$out" '^dmenu ungrabbed' 30
  input key b sleep 500
  touch "$stop.dmenu.after"
  waitline "$out" '^dmenu after presses' 30
  # rofi -steal-focus: a grab that moves the core keyboard's focus and ends within 200 ms; then a key
  waitline "$out" '^steal armed' 30
  input move "$cx" "$cy" sleep 200 move "$cx" "$cy" sleep 100 click 1 sleep 300
  touch "$stop.steal"
  waitline "$out" '^steal key armed' 30
  input key c sleep 500
  touch "$stop.steal.key"
  waitline "$out" '^steal after presses' 30
  # Shift_L down while the helper has the keyboard, the grab (the client arms it once the helper saw Shift), a, b
  waitline "$out" '^shift ready' 30
  input keydown Shift_L sleep 200 waitfile "$stop.shift.armed" sleep 200 key a sleep 150 key b sleep 300 \
    keyup Shift_L sleep 300
  touch "$stop.shift.done"
  waitline "$out" '^shift keysyms' 30
  # a key held 1500 ms in a grab
  input waitfile "$stop.held.armed" sleep 200 keydown a sleep 1500 keyup a sleep 300
  touch "$stop.held.done"
  waitline "$out" '^held presses' 30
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
# $1 R|B, $2 output: core_crossing.py's windows P (over the core pointer's sprite), Q and O; the real pointer goes
# O -> P -> O -> Q -> O, with a pause at each, and the script reports the core crossings each window got
crossing() {
  local d=$1 out=$2 stop=$OUT/stop.crossing.$1
  rm -f "$stop" "$stop.start"
  run "$d" core_crossing.py "$out" "$stop" &
  local p=$!
  waitline "$out" '^ready' 30
  local px py ox oy qx qy x y w h
  read -r _ _ x y w h <<<"$(grep '^geometry P ' "$out" | tail -1)"; px=$((x + w / 2)); py=$((y + h / 2))
  read -r _ _ x y w h <<<"$(grep '^geometry Q ' "$out" | tail -1)"; qx=$((x + w / 2)); qy=$((y + h / 2))
  read -r _ _ x y w h <<<"$(grep '^geometry O ' "$out" | tail -1)"; ox=$((x + w / 2)); oy=$((y + h / 2))
  input move "$ox" "$oy" sleep 300 move "$ox" "$oy" sleep 500
  touch "$stop.start"
  waitline "$out" '^armed' 30
  input move "$px" "$py" sleep 500 move "$ox" "$oy" sleep 500 move "$qx" "$qy" sleep 500 move "$ox" "$oy" sleep 600
  touch "$stop"
  waitline "$out" '^counts O ' 30
  wait $p 2>/dev/null
}
# a pointer on the seat for the whole run, as on a desktop with a mouse (button_inject.py --hold says why): without
# one Xwayland's pointer is removed and added again with each input session, and R then keeps the X pointer in the
# window that the desktop's pointer left
# (the overview the session starts in is closed first: with a pointer there it takes the first click)
overview() {
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Get org.gnome.Shell OverviewActive 2>/dev/null
}
for i in $(seq 50); do
  overview | grep -q false && break
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Set org.gnome.Shell OverviewActive "<false>" >/dev/null 2>&1
  sleep 0.2
done
python3 "$HERE/button_inject.py" --hold "$OUT/hold.ready" >"$OUT/hold.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -e "$OUT/hold.ready" ] && break; sleep 0.1; done
[ -e "$OUT/hold.ready" ] || echo "run_grabs.sh: the holding RemoteDesktop session did not start" >&2
grabs B "$OUT/grabs.B"; grabs R "$OUT/grabs.R"
unadopted B "$OUT/unadopted.B"; unadopted R "$OUT/unadopted.R"
menu B "$OUT/menu.B"; menu R "$OUT/menu.R"
crossing B "$OUT/crossing.B"; crossing R "$OUT/crossing.R"
env -u XAUTHORITY DISPLAY=:20 LEAVE_BRIDGE_LOG="$OUT/bridge.log" \
  python3 "$HERE/leave_crossing.py" run "$OUT/leave.dir.B" rel >"$OUT/leave.B" 2>>"$OUT/ct.err"
DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/leave_crossing.py" run "$OUT/leave.dir.R" rel >"$OUT/leave.R" 2>>"$OUT/ct.err"
env -u XAUTHORITY DISPLAY=:20 python3 "$HERE/after_grab.py" >"$OUT/after.B" 2>>"$OUT/ct.err"
DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/after_grab.py" >"$OUT/after.R" 2>>"$OUT/ct.err"
for f in grabs unadopted menu crossing after; do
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
# the core keyboard's grabs get the desktop's real keys on B as on R: exact counts (an echo loop would add events)
for side in B R; do
  f=$OUT/unadopted.$side
  check "the override-redirect client's ClientPointer, read after its window is mapped, is the core pointer on $side" \
    "$(grep -c '^override clientpointer 2 ' "$f")" 1
  check "the override-redirect client's keyboard grab gets the real key's press and release on $side, the helper none" \
    "$(grep -c '^override key presses 1 releases 1 helper 0$' "$f")" 1
  check "a dmenu-style client (no window) grabbing the keyboard gets the real key on $side, the helper none" \
    "$(grep -c '^dmenu key presses 1 releases 1 helper 0$' "$f")" 1
  check "after that grab ends the next real key reaches the helper on $side, the old grabber none" \
    "$(grep -c '^dmenu after presses 0 helper 1$' "$f")" 1
  check "after a rofi -steal-focus-style grab ends the next real key reaches the helper on $side" \
    "$(grep -c '^steal after presses 0 helper 1$' "$f")" 1
  check "Shift held across a grab's start shifts both keys typed into it on $side (keysyms A B)" \
    "$(grep -c '^shift keysyms A B$' "$f")" 1
  check "a client with a shown window gets the real key in its own keyboard grab on $side" \
    "$(grep -c '^adopted key presses 1 releases 1$' "$OUT/grabs.$side")" 1
done
# a key held in the grab repeats as on R (GNOME's delay and rate)
hb=$(sed -n 's/^held presses \([0-9]*\)$/\1/p' "$OUT/unadopted.B" | tail -1)
hr=$(sed -n 's/^held presses \([0-9]*\)$/\1/p' "$OUT/unadopted.R" | tail -1)
echo "a key held 1500 ms in a grab: ${hb:-none} KeyPress events on B, ${hr:-none} on R"
check "a key held 1500 ms in R's grab repeats (at least 2 KeyPress events)" \
  "$([ "${hr:-0}" -ge 2 ] && echo yes || echo "no (${hr:-none})")" yes
check "a key held 1500 ms in B's grab repeats as in R's (within 25%, at least 2 KeyPress events)" \
  "$(awk -v b="${hb:-0}" -v r="${hr:-0}" 'BEGIN { print (b >= 2 && r > 0 && b >= 0.75 * r && b <= 1.25 * r) ? "yes" : "no (B " b ", R " r ")" }')" yes
check "B's GTK 3 menu opened" "$(grep -c '^menu shown$' "$OUT/menu.B")" 1
check "B's GTK 3 menu closed on the outside click" "$(grep -c '^menu hidden$' "$OUT/menu.B")" 1
check "R's GTK 3 menu opened" "$(grep -c '^menu shown$' "$OUT/menu.R")" 1
check "R's GTK 3 menu closed on the outside click" "$(grep -c '^menu hidden$' "$OUT/menu.R")" 1
check "the GTK 3 menu holds the GTK toplevel's ClientPointer on B" \
  "$(grep -c '^menu-xigrab device=.* status=1$' "$OUT/menu.B")" 1
check "the GTK 3 menu holds the GTK toplevel's ClientPointer on R" \
  "$(grep -c '^menu-xigrab device=.* status=1$' "$OUT/menu.R")" 1
# the core crossings: P is the window under device 2's sprite on B (the soundness of the comparison), Q is not
counts() { grep "^counts $2 " "$1" | awk '{print $4, $6}'; }
check "B's core pointer (device 2) is in P, the window over the screen centre" \
  "$(grep -c '^core-pointer .* deepest P$' "$OUT/crossing.B")" 1
check "B's core pointer is not in Q" "$(grep -c '^core-pointer .* deepest Q$' "$OUT/crossing.B")" 0
check "P gets the desktop pointer's core EnterNotify and LeaveNotify on R" "$(counts "$OUT/crossing.R" P)" "1 1"
check "Q gets the desktop pointer's core EnterNotify and LeaveNotify on R" "$(counts "$OUT/crossing.R" Q)" "1 1"
check "Q (clear of the core pointer) gets them on B" "$(counts "$OUT/crossing.B" Q)" "1 1"
# each crossing of window $2 without its root position (the window manager may shift a window by a few pixels),
# without send_event ($7, compared on its own below) and without the focus flag ($8: whether the keyboard focus is
# the window, an ancestor or PointerRoot, which is the focus's state, not the crossing's)
crossings() { grep "^crossing $2 " "$1" | awk '{print $3, $4, $5, $6, $9, $11}'; }
# R's details as B has them: between two X windows the pointer passes the root on R and on -engine xwayland (mutter's
# leave, then its enter), and the bridge's cover, a sibling of theirs, on the stock engines (src/xvfb/reverse/away.rs)
as_b() { if [ "$ENGINE" = xwayland ]; then cat; else sed 's/detail=Ancestor/detail=Nonlinear/g'; fi; }
check "Q's core crossings on B are R's (detail, mode, child, same-screen, window coordinates)" \
  "$(crossings "$OUT/crossing.B" Q)" "$(crossings "$OUT/crossing.R" Q | as_b)"
# P: the X server's multi-pointer rule (HasPointer, dix/enterleave.c) withholds the reverse master's core crossings
# from the window in device 2's PointerWindows entry; the agent parks that entry on the root (src/xvfb/crossing.rs,
# `Park`), so the X server sends P's itself
check "P (under the core pointer's sprite) gets the desktop pointer's core EnterNotify and LeaveNotify on B" \
  "$(counts "$OUT/crossing.B" P)" "1 1"
check "P's core crossings on B are R's (detail, mode, child, same-screen, window coordinates)" \
  "$(crossings "$OUT/crossing.B" P)" "$(crossings "$OUT/crossing.R" P | as_b)"
check "P's core crossings on B are the X server's own (send_event clear)" \
  "$(grep -c '^crossing P .* send_event=0 ' "$OUT/crossing.B")" 2
check "Q's core crossings on B are the X server's own (send_event clear)" \
  "$(grep -c '^crossing Q .* send_event=0 ' "$OUT/crossing.B")" 2
check "O gets on B the core crossings it gets on R (no extra event)" \
  "$(counts "$OUT/crossing.B" O)" "$(counts "$OUT/crossing.R" O)"
# the whole ordered sequence the client got (one client owns P, Q and O: an EnterNotify on O before P's LeaveNotify
# makes a GTK 2 app lose O's hover, and a click without motion after it), window by window as above plus send_event
ordered() { grep '^crossing ' "$1" | awk '{print $2, $3, $4, $5, $6, $7, $9, $11}' | paste -sd ';'; }
check "the client's core crossings on B are R's, in R's order (window, kind, detail, mode, child, send_event, same-screen, window coordinates)" \
  "$(ordered "$OUT/crossing.B")" "$(ordered "$OUT/crossing.R" | as_b)"
check "R's pointer passes the root between two windows (every core crossing has detail Ancestor)" \
  "$(grep '^crossing ' "$OUT/crossing.R" | grep -vc 'detail=Ancestor')" 0
# after a keyboard grab was used and is over: a window or a request with the time of the last key gets the keyboard, one
# with an older key's time does not (the user typed on), as before any grab
after() { grep "^row $2 " "$1" | awk '{print $3, $4}' | paste -sd ';'; }
for g in none launcher escape three killed locker hotkey; do
  check "after a grab ($g): a window for the last key, another program's request, a window without a time get the keyboard on R, older ones do not" \
    "$(after "$OUT/after.R" $g)" "same New;other Other;untimed New;held H;refused H"
  check "after a grab ($g): the same windows have the keyboard on B as on R" "$(after "$OUT/after.B" $g)" "$(after "$OUT/after.R" $g)"
done
check "the launchers' and the killed client's grabs got their keys on B as on R" \
  "$(grep -E '^keys (launcher|escape|three|killed|locker) ' "$OUT/after.B" | paste -sd ';')" \
  "$(grep -E '^keys (launcher|escape|three|killed|locker) ' "$OUT/after.R" | paste -sd ';')"
python3 "$HERE/leave_crossing.py" compare "$OUT/leave.R" "$OUT/leave.B" "$ENGINE" | tee "$OUT/leave.txt"
read -r p f <<<"$(sed -n 's/^leave_crossing.py: \([0-9]*\) passed, \([0-9]*\) failed$/\1 \2/p' "$OUT/leave.txt")"
[ -n "${p:-}" ] || { p=0; f=1; echo "FAIL leave: the comparison did not finish (see $OUT/ct.err)"; }
PASS=$((PASS + p)); FAIL=$((FAIL + f))
check "the X root's own cursor is hidden on B (what the leave: checks of the cursor rest on)" \
  "$(grep -o 'xvfb: cursor [a-z0-9]*' "$OUT/bridge.log" | tail -1)" "xvfb: cursor hidden"
check "the bridge's log reports its grab of the core pointer" \
  "$(grep -c "the core pointer is grabbed and" "$OUT/bridge.log")" 1
echo "run_grabs.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log" | cut -c1-300; }
[ $FAIL -eq 0 ]
