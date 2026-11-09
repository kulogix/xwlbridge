#!/bin/bash
# Mouse buttons above 7, end to end: a headless gnome-shell, the bridge with
# -showwindows on the engine given as $2 (xvnc by default), an X client on the
# bridge's display (button_probe.py, once selecting core ButtonPress and once
# XI2 ButtonPress) and BTN_SIDE/BTN_EXTRA/BTN_FORWARD/BTN_BACK/BTN_TASK
# injected through GNOME's RemoteDesktop pointer (button_inject.py), as a
# remote-desktop client injects them; another session holds a pointer on the
# seat for the whole run (button_inject.py --hold says why), and the shell's
# startup overview is closed and its hot corner turned off first, since the
# overview takes the clicks. mutter (not Xwayland) passes only buttons up to
# 12 (BTN_TASK) in either direction: it drops every non-tablet code above
# BTN_TASK before a Wayland client sees it, logging "Unhandled evdev_button
# event". On the shell's own Xwayland (R), core and XI2 clients both get 8-12,
# all as real events. On the bridge's stock engines (xvnc, xvfb) a core client
# gets 8-12: 8-10 through XTest, 11/12 through the bridge's core-event fallback
# (send_event=1), since their XTest pointer has 10 buttons. An XI2 client there
# gets only 8-10, a known difference from R: 11/12 are core SendEvents, which
# carry no XI2 event. On -engine xwayland the pointer goes through the
# bridge's Wayland seat (D1-pointer), so it is R's: core and XI2 clients get
# 8-12, every core press a real event (send_event=0), every XI2 press from the
# one slave xwayland-relative-pointer:N. Each probe run then injects 0x118,
# which must deliver
# nothing and must make gnome-shell log "Unhandled evdev_button event 0x118".
# The R checks run when the shell's own Xwayland can be found (its X socket
# and mutter's cookie); else the summary line says "R skipped". Exit status: 0
# when every check passed.
# Run it in a container or VM with gnome-shell, the engine and python3-xlib,
# never inside your own desktop session:
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_buttons.sh /xwlbridge xvnc
#
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_buttons.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
DISPLAY_NUM=${DISPLAY_NUM:-20}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_buttons.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in $ENGBIN python3 gnome-shell; do
  command -v $t >/dev/null || { echo "run_buttons.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, gi' 2>/dev/null || { echo "run_buttons.sh: python3-xlib or python3-gi is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_buttons.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_buttons.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
# button_inject.py moves the pointer into the top-left corner first: with the
# hot corner on, that toggles the overview, which takes the clicks
gsettings set org.gnome.desktop.interface enable-hot-corners false
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# The session starts in the overview (gnome-shell's startup animation shows
# it), and the overview's grab takes the pointer from every window: close it,
# through org.gnome.Shell's OverviewActive, once the startup has shown it.
overview() {
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Get org.gnome.Shell OverviewActive 2>/dev/null
}
for i in $(seq 100); do overview | grep -q true && break; sleep 0.1; done
for i in $(seq 50); do
  overview | grep -q false && break
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Set org.gnome.Shell OverviewActive "<false>" >/dev/null 2>&1
  sleep 0.2
done
overview | grep -q false || echo "run_buttons.sh: the overview did not close: $(overview)" >&2
# a pointer on the seat for the whole run, as on a desktop with a mouse (see
# button_inject.py --hold): each injection's session adds its own for a moment
python3 "$HERE/button_inject.py" --hold "$OUT/hold.ready" >"$OUT/hold.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -e "$OUT/hold.ready" ] && break; sleep 0.1; done
[ -e "$OUT/hold.ready" ] || echo "run_buttons.sh: the holding RemoteDesktop session did not start" >&2
# the shell's own Xwayland (R), if it starts: its display and cookie
RX=""
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [ -n "$RXAUTH" ]; then
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && RX=:$RX
fi
PASS=0 FAIL=0
check() {
  if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else
    FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"
  fi
}
# run_probe DISPLAY XAUTHORITY MODE WANT LABEL: start the probe, inject the
# five codes, check nothing more arrives for 0x118, stop it. MODE is core or
# xi2. WANT is the space-separated X button numbers the probe must log; what
# each press came as goes to $OUT/detail.LABEL (button_probe.py --detail).
run_probe() {
  local disp=$1 auth=$2 mode=$3 want=$4 label=$5
  local out="$OUT/buttons.$label" stop="$OUT/stop.$label"
  local flags=(--detail "$OUT/detail.$label")
  [ "$mode" = xi2 ] && flags+=(--xi2)
  if [ -n "$auth" ]; then
    DISPLAY="$disp" XAUTHORITY="$auth" python3 "$HERE/button_probe.py" --out "$out" --stop "$stop" "${flags[@]}" >"$OUT/probe.$label.log" 2>&1 & local probe=$!
  else
    DISPLAY="$disp" python3 "$HERE/button_probe.py" --out "$out" --stop "$stop" "${flags[@]}" >"$OUT/probe.$label.log" 2>&1 & local probe=$!
  fi
  PIDS="$PIDS $probe"
  for i in $(seq 100); do [ -e "$out.ready" ] && break; sleep 0.1; done
  if [ ! -e "$out.ready" ]; then
    echo "FAIL $label: the probe did not start"; FAIL=$((FAIL+1)); touch "$stop"; wait "$probe" 2>/dev/null; return 1
  fi
  sleep 1
  python3 "$HERE/button_inject.py" --codes 0x113 0x114 0x115 0x116 0x117 >"$OUT/inject.$label.log" 2>&1
  sleep 1
  local before=$(wc -l <"$out" 2>/dev/null || echo 0)
  local warned_before=$(unhandled_118)
  python3 "$HERE/button_inject.py" --codes 0x118 >>"$OUT/inject.$label.log" 2>&1
  sleep 1
  local after=$(wc -l <"$out" 2>/dev/null || echo 0)
  local warned=$(( $(unhandled_118) - warned_before ))
  touch "$stop"
  wait "$probe" 2>/dev/null
  local got=$(tr '\n' ' ' <"$out" 2>/dev/null | sed 's/ $//')
  echo "$label: probe logged [$got]; 0x118: $((after - before)) delivered, $warned 'Unhandled evdev_button event 0x118' line(s)"
  check "$label: buttons" "$got" "$want"
  check "$label: 0x118 delivers nothing" "$after" "$before"
  check "$label: gnome-shell refused 0x118" "$([ "$warned" -ge 1 ] && echo yes || echo "no ($warned lines)")" yes
}
# gnome-shell's warnings for the refused 0x118 (mutter's meta-seat-impl.c), so far
unhandled_118() { grep -c 'Unhandled evdev_button event 0x118' "$OUT/shell.log" 2>/dev/null || true; }
R_RAN="R skipped"
if [ -n "$RX" ]; then
  echo "reference X display: $RX; cookie: $RXAUTH"
  R_RAN="R checked on $RX"
  run_probe "$RX" "$RXAUTH" core "8 9 10 11 12" "R-core"
  run_probe "$RX" "$RXAUTH" xi2 "8 9 10 11 12" "R-xi2"
else
  echo "reference X display: none (the shell's own Xwayland did not start): R skipped"
fi
"$BRIDGE" -verbose -engine "$ENGINE" -display "$DISPLAY_NUM" -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S "/tmp/.X11-unix/X$DISPLAY_NUM" ] && break; sleep 0.1; done; sleep 2
run_probe ":$DISPLAY_NUM" "" core "8 9 10 11 12" "B-core"
if [ "$ENGINE" = xwayland ]; then
  # the seat's buttons are R's: real core events, XI2 from one slave
  run_probe ":$DISPLAY_NUM" "" xi2 "8 9 10 11 12" "B-xi2"
  check "B-core: every press a real event (send_event 0)" \
    "$(awk '{print $2}' "$OUT/detail.B-core" 2>/dev/null | sort -u | tr '\n' ' ' | sed 's/ $//')" "0"
  check "B-xi2: every press from the seat's xwayland-relative-pointer" \
    "$(awk '{print $2}' "$OUT/detail.B-xi2" 2>/dev/null | sed 's/:[0-9]*$//' | sort -u | tr '\n' ' ' | sed 's/ $//')" \
    "xwayland-relative-pointer"
  routed=no; grep -q "pointer goes to Xwayland through the Wayland seat" "$OUT/bridge.log" && routed=yes
  check "B: the bridge routes the pointer through its seat" "$routed" yes
else
  # a known difference from R: the bridge's 11/12 are core SendEvents
  run_probe ":$DISPLAY_NUM" "" xi2 "8 9 10" "B-xi2"
fi
echo "gnome-shell logged 'Unhandled evdev_button event 0x118' $(unhandled_118) time(s)"
echo "engine $ENGINE; $R_RAN; checks passed $PASS, failed $FAIL"
if [ "$FAIL" != 0 ]; then
  echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log" | cut -c1-300
  for f in "$OUT"/inject.*.log "$OUT"/probe.*.log "$OUT"/hold.log; do [ -e "$f" ] && { echo "--- $f"; cat "$f"; }; done
  exit 1
fi
