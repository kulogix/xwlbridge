#!/bin/bash
# The X resources after the distribution's session scripts, against GNOME's own Xwayland: a headless gnome-shell
# (GNOME 49/50) with a text scale and a cursor size of its own, and the distribution's own 00-xrdb
# (/etc/xdg/Xwayland-session.d), which merges the distribution's resources and a ~/.Xresources that also sets Xft.dpi,
# Xcursor.size, Xcursor.theme and *customization. On GNOME's Xwayland (R) gsd-xsettings runs it; on the display of the
# bridge given as $1 (-showwindows, engine $2, xvnc by default) the bridge does. `xrdb -merge` reads the resources
# when it starts and writes all of them back when its cpp has ended; here a cpp of the test's holds the first one on the
# bridge's display until the bridge has written its values for another scale, so what xrdb then writes is always too old:
#   start    the bridge starts on the desktop at SCALE (2): it first publishes at scale 1
#   change   the desktop goes from scale 1 to SCALE while 00-xrdb runs (the ~/.Xresources has no such values here)
# In both, once 00-xrdb has ended, the resources must have the desktop's scale at once (within SOON ms, 500), as
# XSETTINGS has, with the distribution's and the user's other lines: line for line what R has. After that a user's
# `xrdb -merge` of other values must stay as long as on R: a change of another GNOME setting leaves it, one of the font
# hinting and one of the scale do not.
# Run it in a container or VM with gnome-shell, gsd-xsettings, 00-xrdb, xrdb, cpp, the engine, python3-xlib and
# python3-dbus, never inside your own desktop session (it refuses to run where a gnome-shell already owns
# org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_session_resources.sh /xwlbridge xvnc
#
# OUT=dir (an empty one) keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_session_resources.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_session_resources.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
GSD=$(ls /usr/libexec/gsd-xsettings /usr/lib/gnome-settings-daemon/gsd-xsettings 2>/dev/null | head -1)
for t in gnome-shell gsettings xrdb cpp $ENGBIN python3 /etc/xdg/Xwayland-session.d/00-xrdb "${GSD:-gsd-xsettings}"; do
  command -v "$t" >/dev/null || { echo "run_session_resources.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus' 2>/dev/null || { echo "run_session_resources.sh: python3 needs python-xlib and dbus" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_session_resources.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_session_resources.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
SCRATCH=$(mktemp -d) || exit 2
export HOME=$SCRATCH/home XDG_RUNTIME_DIR=$SCRATCH/run; mkdir -m 700 "$HOME" "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY XAUTHORITY
SCALE=${SCALE:-2} SOON=${SOON:-500}
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "${SCRATCH:?}"' EXIT
# (a Latin-1 value, two that go on in the next line, the second up to the file's end, and one that cpp fills in)
printf 'Test.latin1: \351t\351\nTest.cpp: VENDOR_TEST\nXft.dpi: 77\nXcursor.size: 99\nXcursor.theme: Mine\n*customization: -mine\n#define VENDOR_TEST yes\nTest.cpp2: VENDOR_TEST\nTest.long: one \\\n  two \\\n\nTest.short: 1\nTest.end: one \\n\\\n  two \\n\\\n' >"$HOME/.Xresources"
# the distribution's scripts, then one that says when they have ended; an xrdb whose cpp waits for the test's word
mkdir -p "$SCRATCH/bin" "$SCRATCH/xdg/Xwayland-session.d"
cat >"$SCRATCH/xdg/Xwayland-session.d/zz-end" <<'E'
#!/bin/sh
python3 -c 'import sys, time; open(sys.argv[1], "w").write(str(round(time.monotonic() * 1000)))' "$HOLD.new" && mv "$HOLD.new" "$HOLD.end"
E
cat >"$SCRATCH/bin/xrdb" <<E
#!/bin/sh
exec $(command -v xrdb) -cpp "$SCRATCH/bin/slowcpp" "\$@"
E
cat >"$SCRATCH/bin/slowcpp" <<E
#!/bin/sh
: >"\$HOLD.held"; n=0
while [ ! -e "\$HOLD.go" ] && [ \$n -lt 500 ]; do sleep 0.02; n=\$((n + 1)); done
exec $(command -v cpp) "\$@"
E
chmod 755 "$SCRATCH/bin"/* "$SCRATCH/xdg/Xwayland-session.d/zz-end"
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"; cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
I=org.gnome.desktop.interface
gsettings set $I text-scaling-factor 1.25; gsettings set $I cursor-size 32
gnome-shell --headless --wayland --virtual-monitor 1920x1200 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 300); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 300); do x_up 0 && break; sleep 0.1; done
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
scale() { python3 -B "$HERE/ux_pixels/uxscale.py" "$1" >>"$OUT/scale.log" 2>&1; }
sleep 2; scale "$SCALE"; sleep 2
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
on() { # on R|N COMMAND...: with GNOME's Xwayland, or display :N, as the X display
  local d=$1; shift
  if [ "$d" = R ]; then env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" "$@"; else env -u WAYLAND_DISPLAY DISPLAY=":$d" "$@"; fi
}
now() { on "$1" python3 -B "$HERE/session_resources.py" now | tr '\t\n' ' |'; }
of() { now "$1" | tr '|' '\n' | sed -n 's/^\(Xft.dpi\|Xcursor.size\): *//p' | sort -n | tr '\n' ' '; }
until_() { # $1 tenths of a second, $2 the value wanted, the rest: a command; prints its last value
  local n=$1 want=$2 got i; shift 2
  for ((i = 0; i <= n; i++)); do got=$("$@" 2>/dev/null); [ "$got" = "$want" ] && break; sleep 0.1; done; echo "$got"
}
S=$(python3 -c 'import math, sys; print(math.ceil(float(sys.argv[1])))' "$SCALE")
ONE="32 120 " WANT="$((32 * S)) $((120 * S)) "
check "GNOME's own Xwayland is up (R)" "$([ -n "$RAUTH" ] && x_up 0 && echo yes)" yes
on R "$GSD" >"$OUT/gsd.log" 2>&1 & PIDS="$PIDS $!"
sleep 4; R=$(now R); echo "     R: $R"
check "R: gsd-xsettings' own values stand after 00-xrdb" "$(of R)" "$WANT"
begin() { # $1: the display. The bridge there, with 00-xrdb held in its first xrdb
  N=$1; export HOLD=$OUT/hold.$N
  PATH=$SCRATCH/bin:$PATH XDG_CONFIG_DIRS=/etc/xdg:$SCRATCH/xdg "$BRIDGE" -verbose -engine "$ENGINE" -display "$N" \
    -backend gnome -showwindows -nowrap >"$OUT/bridge.$N.log" 2>&1 & BP=$!; PIDS="$PIDS $BP"
  bridge_up "$N" "$OUT/bridge.$N.log"
  on "$N" python3 -B "$HERE/session_resources.py" watch "$OUT/watch.$N" 2>/dev/null & PIDS="$PIDS $!"
  for i in $(seq 100); do [ -e "$HOLD.held" ] && grep -q 'window sync on' "$OUT/bridge.$N.log" && break; sleep 0.1; done
  check "$2: 00-xrdb runs" "$([ -e "$HOLD.held" ] && echo yes)" yes
}
finish() { # 00-xrdb goes on and ends
  local end at
  : >"$HOLD.go"
  for i in $(seq 150); do [ -e "$HOLD.end" ] && break; sleep 0.1; done
  check "$1: ...it ends" "$([ -e "$HOLD.end" ] && echo yes)" yes
  sleep 1.5; end=$(cat "$HOLD.end")
  # the last change of the values, and when it was
  at=$(awk '($2 " " $3) != last { at = $1; last = $2 " " $3 } END { print at }' "$OUT/watch.$N")
  echo "     $(awk -v e="$end" '{ printf "%s%s/%s at %d ms", (NR > 1 ? ", " : ""), $2, $3, $1 - e }' "$OUT/watch.$N") (0: 00-xrdb has ended)"
  check "$1: ...and the resources have the desktop's scale" "$(of "$N")" "$WANT"
  check "$1: ...at once" "$([ $((at - end)) -le "$SOON" ] && echo yes || echo "$((at - end)) ms")" yes
  check "$1: ...line for line what R has, with XSETTINGS' dpi and cursor size" "$(now "$N")" "$R"
}
both() { # $1: what for, $2 the values both must have
  check "$1 (R)" "$(until_ 40 "$2" of R)" "$2"
  check "$1 (the bridge)" "$(until_ 40 "$2" of "$N")" "$2"
}
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; scale $SCALE"

begin 20 start
check "start: the bridge's values have the desktop's scale while it runs" "$(until_ 50 "$WANT" of 20)" "$WANT"
finish start
for d in R 20; do printf 'Xft.dpi: 55\nXcursor.size: 11\n' | on $d xrdb -merge -; done
both "a user's xrdb -merge" "11 55 "
gsettings set org.gnome.desktop.sound event-sounds false; sleep 2.5
both "...stays when another setting changes" "11 55 "
check "...which XSETTINGS has" "$(grep -c 'changed Net/EnableEventSounds$' "$OUT/bridge.20.log")" 1
gsettings set $I font-hinting full
both "...until the font hinting changes" "$WANT"
check "...as on R, line for line" "$(until_ 40 "$(now R)" now 20)" "$(now R)"
for d in R 20; do printf 'Xft.dpi: 55\nXcursor.size: 11\n' | on $d xrdb -merge -; done
scale 1
both "...or the scale" "$ONE"
gsettings reset org.gnome.desktop.sound event-sounds; gsettings reset $I font-hinting
kill $BP; wait $BP 2>/dev/null

# (now without the user's own values for the dpi and the cursor: what stands then is the bridge's, or what xrdb brought back)
LC_ALL=C sed -i '/^Xft/d; /^Xcursor/d' "$HOME/.Xresources"
begin 21 change
check "change: the bridge's values at scale 1" "$(until_ 50 "$ONE" of 21)" "$ONE"
scale "$SCALE"
check "change: ...have the new scale while it runs" "$(until_ 50 "$WANT" of 21)" "$WANT"
until_ 50 "$R" now R >/dev/null
finish change
check "no protocol error, no panic" "$(cat "$OUT"/bridge.*.log | grep -ciE 'protocol error|panicked')" 0
echo "run_session_resources.sh ($ENGINE): $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
