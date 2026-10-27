#!/bin/bash
# The bridge's start, many times: a headless gnome-shell (GNOME 49/50) with the window extension, then STARTS (default
# 300) starts of the bridge given as $1 with -verbose on the engine given as $2 (xvnc by default) in mode $3 (windows:
# -showwindows, the default; screen: -showwindows -showscreen), one after the other. Each start must reach the line
# that says it shows the engine display within WAIT seconds (default 30): "-showwindows: window sync on" in windows
# mode (the window extension answered and the layout fits), "-showwindows: showing the engine display's screen" in
# screen mode. A start that does not is a stall; with gdb installed every thread's backtrace is kept beside its log,
# so the thread that waits and what it waits in are named. LOAD=N runs N busy loops beside it the whole time: a hang
# that needs another thread to run at the wrong moment shows up far more often on a busy machine (pin the container
# to a few CPUs, e.g. docker run --cpuset-cpus 0-3, with LOAD=8).
# Run it in a container or VM with gnome-shell and the engine, never inside your own desktop session (it refuses to
# run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none --cap-add SYS_PTRACE -v "$PWD":/src:ro \
#     -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_starts.sh /xwlbridge xvnc windows
#
# OUT=dir keeps the logs there: starts.tsv (one line per start: number, ok/stall/exited, seconds, the bridge's last
# line), and the log (and backtrace) of each start that failed. Exit status: 0 when every start passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_starts.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [windows|screen]}
ENGINE=${2:-xvnc}; MODE=${3:-windows}; N=${STARTS:-300}; WAIT=${WAIT:-30}; LOAD=${LOAD:-0}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_starts.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
case $MODE in
  windows) FLAGS=(-showwindows); LINE="-showwindows: window sync on" ;;
  screen) FLAGS=(-showwindows -showscreen); LINE="-showwindows: showing the engine display's screen" ;;
  *) echo "run_starts.sh: unknown mode $MODE" >&2; exit 2 ;;
esac
for t in gnome-shell $ENGBIN; do
  command -v $t >/dev/null || { echo "run_starts.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_starts.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_starts.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS="" P=""; trap 'kill $PIDS $P 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & GS=$!; PIDS="$PIDS $GS"
for _ in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
owner() { gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus -m org.freedesktop.DBus.GetNameOwner \
  org.xwlbridge.Windows >/dev/null 2>&1; }
for _ in $(seq 300); do owner && break; sleep 0.1; done
owner || { echo "run_starts.sh: the window extension did not come up"; tail -20 "$OUT/shell.log"; exit 1; }
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for _ in $(seq "$LOAD"); do (while :; do :; done) & PIDS="$PIDS $!"; done
echo "run_starts.sh: $N starts on $ENGINE ($MODE), $WAIT s each at most, $LOAD busy loop(s) beside, $(nproc) CPU(s)"
printf 'start\tresult\tseconds\tlast line\n' >"$OUT/starts.tsv"
L=$OUT/current.log FAILN=0
for i in $(seq "$N"); do
  d=$((20 + i % 40))
  for _ in $(seq 100); do [ -e "/tmp/.X11-unix/X$d" ] || break; sleep 0.1; done
  kill -0 $GS 2>/dev/null || { echo "run_starts.sh: gnome-shell went away before start $i"; exit 1; }
  t0=$(date +%s%N)
  "$BRIDGE" -verbose -engine "$ENGINE" -display $d -backend gnome "${FLAGS[@]}" -nowrap >"$L" 2>&1 & P=$!
  res=stall
  while :; do
    grep -qF -- "$LINE" "$L" && { res=ok; break; }
    kill -0 $P 2>/dev/null || { res=exited; break; }
    [ $(( ($(date +%s%N) - t0) / 1000000000 )) -ge "$WAIT" ] && break
    sleep 0.05
  done
  secs=$(awk -v a="$t0" -v b="$(date +%s%N)" 'BEGIN{printf "%.2f", (b - a) / 1e9}')
  printf '%s\t%s\t%s\t%s\n' "$i" "$res" "$secs" "$(grep '^xwlbridge:' "$L" | tail -1 | cut -c1-160 | tr '\t' ' ')" >>"$OUT/starts.tsv"
  if [ $res != ok ]; then
    FAILN=$((FAILN + 1))
    cp "$L" "$OUT/start$i.log"
    if [ $res = stall ] && command -v gdb >/dev/null; then
      gdb -p $P -batch -ex "set pagination off" -ex "thread apply all bt" >"$OUT/start$i.bt" 2>&1
    fi
    echo "FAIL start $i: $res after $secs s (log: $OUT/start$i.log)"
  fi
  kill -TERM $P 2>/dev/null
  for _ in $(seq 100); do kill -0 $P 2>/dev/null || break; sleep 0.1; done
  kill -KILL $P 2>/dev/null; wait $P 2>/dev/null; P=""
done
rm -f "$L"
echo "run_starts.sh: $((N - FAILN)) of $N starts passed ($(tail -n +2 "$OUT/starts.tsv" | cut -f2 | sort | uniq -c | tr -s ' ' | tr '\n' ',' | sed 's/,$//'))"
[ $FAILN = 0 ]
