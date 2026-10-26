#!/bin/bash
# -recordmonitor on mutter < 51 (mutter#2718: disabling a monitor recorded with RecordMonitor crashes GNOME Shell up to
# mutter 50.x). A headless gnome-shell with two virtual monitors, the bridge given as $1 recording them for the whole
# run (-alwayson -recordmonitor, built-in engine), then CYCLES (default 10) rounds of disabling the second monitor
# (Meta-1) and enabling it again through DisplayConfig.ApplyMonitorsConfig (method 1, a temporary apply, as GNOME
# Settings' trial does). Measured: gnome-shell's PID after every step, the bridge's choice of recording call, its X
# screen size and the picture of the second monitor after every re-enable. Run it in a container or VM with
# gnome-shell, pipewire, wireplumber and python3 (gi, Xlib, PIL), never inside your own desktop session (it refuses to
# run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none --memory=8g --memory-swap=8g -v "$PWD":/src:ro \
#     -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_recordmonitor_guard.sh /xwlbridge [guard|force]
#
# MODE guard (default): on mutter < 51 the bridge must refuse RecordMonitor once, record with RecordArea, and the
# shell must survive every cycle with the bridge's capture following each change.
# MODE force: XWLBRIDGE_RECORDMONITOR=force: the bridge must record with RecordMonitor and say once that it was
# forced; whether the shell survives is mutter's business and is only reported (50.1 crashes, as the bug says).
# GDB=1 runs gnome-shell under gdb: a crash prints its backtrace into the shell log and leaves no core dump (on
# Ubuntu hosts apport otherwise files a container's gnome-shell crash as the host's own, in /var/crash).
# Exit status: 0 when every check of the mode passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_recordmonitor_guard.sh /path/to/xwlbridge [guard|force]}; MODE=${2:-guard}
CYCLES=${CYCLES:-10}
case $MODE in guard|force) ;; *) echo "run_recordmonitor_guard.sh: MODE is guard or force, not '$MODE'" >&2; exit 2;; esac
for t in gnome-shell pipewire wireplumber python3 gdbus; do
  command -v $t >/dev/null || { echo "run_recordmonitor_guard.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import gi, Xlib, PIL' 2>/dev/null || { echo "run_recordmonitor_guard.sh: needs python3-gi, python3-xlib and python3-pil" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_recordmonitor_guard.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_recordmonitor_guard.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY XWLBRIDGE_RECORDMONITOR
PIDS="" GS="" BR=""
trap 'kill $BR $PIDS 2>/dev/null; kill $GS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
cat >"$XDG_RUNTIME_DIR/sysbus.conf" <<EOC
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <listen>unix:path=$XDG_RUNTIME_DIR/sysbus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default"><allow user="*"/><allow own="*"/><allow send_destination="*"/><allow receive_sender="*"/></policy>
</busconfig>
EOC
SYSBUS=$(dbus-daemon --config-file="$XDG_RUNTIME_DIR/sysbus.conf" --fork --nopidfile --print-pid) || { echo "run_recordmonitor_guard.sh: cannot start a private system bus" >&2; exit 2; }
PIDS="$PIDS $SYSBUS"
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/sysbus
dbus-update-activation-environment HOME XDG_RUNTIME_DIR DBUS_SYSTEM_BUS_ADDRESS 2>/dev/null
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999' 2>/dev/null
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
SHELL_ARGS=(--headless --wayland --no-x11 --virtual-monitor 1280x720 --virtual-monitor 1024x768)
if [ "${GDB:-0}" = 1 ]; then
  command -v gdb >/dev/null || { echo "run_recordmonitor_guard.sh: GDB=1 but gdb is not installed here" >&2; exit 2; }
  gdb -q -batch -ex 'handle SIGPIPE SIGHUP SIGUSR1 SIGUSR2 nostop noprint pass' -ex run -ex bt \
    --args gnome-shell "${SHELL_ARGS[@]}" >"$OUT/shell.log" 2>&1 &
  PIDS="$PIDS $!"; GS=""
  for _ in $(seq 100); do GS=$(pgrep -x gnome-shell | head -1); [ -n "$GS" ] && break; sleep 0.1; done
else
  gnome-shell "${SHELL_ARGS[@]}" >"$OUT/shell.log" 2>&1 &
  GS=$!
fi
for _ in $(seq 150); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
for _ in $(seq 150); do
  gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus -m org.freedesktop.DBus.NameHasOwner \
    org.gnome.Mutter.ScreenCast 2>/dev/null | grep -q true && break; sleep 0.1
done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland

# DisplayConfig as GNOME Settings uses it: "state" prints the enabled connectors and the layout's size, "set CONN..."
# enables just those, side by side in that order, with a temporary apply (method 1)
cat >"$OUT/layout.py" <<'P'
import sys
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
def dc(method, args=None, ret=None):
    return bus.call_sync('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig',
                         'org.gnome.Mutter.DisplayConfig', method, args,
                         GLib.VariantType(ret) if ret else None, 0, 10000, None)
serial, monitors, logical, _ = dc('GetCurrentState', None,
    '(ua((ssss)a(siiddada{sv})a{sv})a(iiduba(ssss)a{sv})a{sv})').unpack()
if sys.argv[1] == 'state':
    on = sorted(m[0] for lm in logical for m in lm[5])
    w = max(lm[0] + next(md[1] for (c, *_), modes, _p in monitors if c == lm[5][0][0] for md in modes
                         if md[6].get('is-current')) for lm in logical)
    print(','.join(on), w)
    sys.exit(0)
mode = {}
for (conn, *_), modes, _p in monitors:
    pick = next((m for m in modes if m[6].get('is-current')), None) or \
        next((m for m in modes if m[6].get('is-preferred')), modes[0])
    mode[conn] = (pick[0], pick[1])
lms, x = [], 0
for i, conn in enumerate(sys.argv[2:]):
    lms.append((x, 0, 1.0, 0, i == 0, [(conn, mode[conn][0], {})]))
    x += mode[conn][1]
dc('ApplyMonitorsConfig', GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', (serial, 1, lms, {})))
P
# the bridge's X screen: "WxH" and the share of non-black pixels in the rectangle X Y W H (0..1)
cat >"$OUT/xshot.py" <<'P'
import sys
from Xlib import display, X
from PIL import Image
d = display.Display(sys.argv[1]); root = d.screen().root; g = root.get_geometry()
out = [f'{g.width}x{g.height}']
if len(sys.argv) > 2:
    x, y, w, h = map(int, sys.argv[2:6])
    if x + w <= g.width and y + h <= g.height:
        im = Image.frombytes('RGB', (w, h), root.get_image(x, y, w, h, X.ZPixmap, 0xffffffff).data, 'raw', 'BGRX')
        px = im.convert('L').point(lambda v: 255 if v > 8 else 0).histogram()
        out.append(f'{px[255] / (w * h):.3f}')
    else:
        out.append('off-screen')
print(' '.join(out))
P
layout() { python3 "$OUT/layout.py" "$@"; }
xshot() { env -u WAYLAND_DISPLAY python3 "$OUT/xshot.py" :20 "$@" 2>/dev/null || echo "no-x"; }
# alive and not a zombie (a crashed child stays in the process table until it is waited for)
shell_alive() { [ -r "/proc/$GS/stat" ] && [ "$(cut -d' ' -f3 "/proc/$GS/stat")" != Z ]; }

layout set Meta-0 Meta-1; sleep 1
echo "gnome-shell $(gnome-shell --version | grep -oE '[0-9.]+$') pid $GS, layout $(layout state)"
[ "$MODE" = force ] && export XWLBRIDGE_RECORDMONITOR=force
"$BRIDGE" -verbose -engine builtin -display 20 -backend gnome -alwayson -recordmonitor -nowrap >"$OUT/bridge.log" 2>&1 &
BR=$!
unset XWLBRIDGE_RECORDMONITOR
for _ in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
streaming() { grep -c -- '-> Streaming' "$OUT/bridge.log"; }
for _ in $(seq 100); do [ "$(streaming)" -ge 2 ] && break; sleep 0.1; done; sleep 1
echo "start: X $(xshot 1280 0 1024 768), $(streaming) streams streaming"
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
# waits up to 10 s for the X screen to be WxH and, with a rectangle, for that part of the picture to be drawn
wait_x() {
  local want=$1 r=""; shift
  for _ in $(seq 50); do
    r=$(xshot "$@")
    case "$r" in "$want"|"$want "0.[1-9]*|"$want "1.000) echo "$r"; return 0;; esac
    sleep 0.2
  done
  echo "$r"; return 1
}
survived=0 followed=0 crashed_at=""
for c in $(seq "$CYCLES"); do
  layout set Meta-0 2>/dev/null; off=$(wait_x 1280x720); sleep 1
  if ! shell_alive; then crashed_at="cycle $c, while Meta-1 was disabled"; break; fi
  # followed: the X screen is the layout again, the second monitor's part of it is drawn, and both monitors' new
  # streams are streaming
  s0=$(streaming)
  layout set Meta-0 Meta-1 2>/dev/null
  if on=$(wait_x 2304x768 1280 0 1024 768); then
    for _ in $(seq 50); do [ "$(streaming)" -ge $((s0 + 2)) ] && { followed=$((followed+1)); break; }; sleep 0.2; done
  fi
  sleep 1
  if ! shell_alive; then crashed_at="cycle $c, after Meta-1 was enabled again"; break; fi
  survived=$((survived+1))
  echo "cycle $c: shell pid $(pgrep -x gnome-shell | head -1), layout $(layout state), X off [$off] on [$on], $(streaming) stream starts"
done
gs_status=alive
if ! shell_alive; then
  if [ "${GDB:-0}" = 1 ]; then
    gs_status="died$(grep -m1 -oE 'received signal SIG[A-Z0-9]+' "$OUT/shell.log" | sed 's/^/ (/; s/$/)/')"
  else
    wait "$GS"; st=$?; gs_status="exited $st$( [ $st -gt 128 ] && echo " (signal $((st-128)))")"
  fi
fi
echo "gnome-shell: $gs_status${crashed_at:+, at $crashed_at}; survived $survived/$CYCLES cycles"
grep -E "received signal|^#[0-9]+ " "$OUT/shell.log" | head -8 | sed 's/^/  shell: /'
refused=$(grep -c -- '-recordmonitor refused' "$OUT/bridge.log")
forced=$(grep -c 'XWLBRIDGE_RECORDMONITOR=force: recording with RecordMonitor' "$OUT/bridge.log")   # (the refusal's hint names the variable too)
area=$(grep -c 'with RecordArea$' "$OUT/bridge.log"); mon=$(grep -c 'with RecordMonitor$' "$OUT/bridge.log")
echo "bridge: refusal lines $refused, force lines $forced, streams recorded with RecordArea $area, with RecordMonitor $mon"
grep -m2 -E -- '-recordmonitor refused|XWLBRIDGE_RECORDMONITOR' "$OUT/bridge.log" | sed 's/^/  bridge: /'
if [ "$MODE" = guard ]; then
  check "the bridge refused RecordMonitor, once" "$refused" 1
  check "every stream recorded with RecordArea" "$([ "$area" -ge 2 ] && [ "$mon" = 0 ] && echo yes)" yes
  check "gnome-shell survived every cycle, same pid" "$survived/$CYCLES $gs_status" "$CYCLES/$CYCLES alive"
  check "the capture followed every re-enable (X screen 2304x768, Meta-1 drawn)" "$followed" "$CYCLES"
else
  check "the bridge says once that RecordMonitor was forced" "$forced" 1
  check "no refusal" "$refused" 0
  check "streams recorded with RecordMonitor" "$([ "$mon" -ge 2 ] && [ "$area" = 0 ] && echo yes)" yes
  echo "info: gnome-shell under RecordMonitor: survived $survived/$CYCLES cycles ($gs_status)"
fi
echo "run_recordmonitor_guard.sh ($MODE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -30 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
