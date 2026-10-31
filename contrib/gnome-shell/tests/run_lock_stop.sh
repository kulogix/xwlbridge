#!/bin/bash
# Lock versus Stop, end to end: a headless gnome-shell (GNOME 49/50) with the window extension, PipeWire, and the
# bridge given as $1 on an Xvfb engine. It first asks whether this session can lock at all (headless shells without
# GDM/logind usually cannot: no org.gnome.Shell.ScreenShield, no Main.screenShield) and whether a running
# RemoteDesktop session's Stop can be called by someone other than its creator, as GNOME's sharing indicator does.
# Only what the session supports is cycled (CYCLES, default 10): Lock -> the bridge's Locked verdict within 600 ms
# of Closed; Stop -> its Stopped verdict within 600 ms. Unsupported checks are reported as SKIP with the reason and
# are never faked (the bridge is never asked to close its own session).
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_lock_stop.sh /xwlbridge
#
# OUT=dir keeps the logs there. Exit status: 0 when every supported check passed; 2 when the container cannot run
# lock or Stop (nothing verified, the reason is printed); 1 when a supported cycle failed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_lock_stop.sh /path/to/xwlbridge}; N=${CYCLES:-10}
for t in gnome-shell Xvfb xwd gdbus python3 pipewire; do
  command -v $t >/dev/null || { echo "run_lock_stop.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_lock_stop.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_lock_stop.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
# a scratch session: Xwayland and Xvfb must not collide with sockets left by another run
rm -f /tmp/.X11-unix/X* /tmp/.X*-lock 2>/dev/null
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge']"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
[ -S "$XDG_RUNTIME_DIR/wayland-0" ] || { echo "run_lock_stop.sh: gnome-shell did not start" >&2; exit 2; }
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
has_name() {
  gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
    -m org.freedesktop.DBus.NameHasOwner "$1" 2>/dev/null | grep -q true
}
for i in $(seq 100); do has_name org.xwlbridge.Windows && break; sleep 0.1; done
has_name org.xwlbridge.Windows || { echo "run_lock_stop.sh: the window extension did not own its name" >&2; exit 2; }

# ---- can this session lock? -------------------------------------------------------------------------------------
LOCK_CMD=""
if has_name org.gnome.ScreenSaver && timeout 3 gdbus introspect --session -d org.gnome.ScreenSaver \
     -o /org/gnome/ScreenSaver 2>/dev/null | grep -q 'Lock('; then
  LOCK_CMD=screensaver
else
  echo "lock: org.gnome.ScreenSaver.Lock is not offered"
fi
if [ -z "$LOCK_CMD" ] && command -v loginctl >/dev/null && timeout 3 loginctl list-sessions >/dev/null 2>&1; then
  LOCK_CMD=loginctl
fi
if has_name org.gnome.Shell.ScreenShield; then
  echo "lock: org.gnome.Shell.ScreenShield is present"
else
  echo "lock: no org.gnome.Shell.ScreenShield owner (headless shell without GDM/logind has no screen shield)"
fi
[ -n "$LOCK_CMD" ] || echo "lock: SKIP, this session cannot lock"

# ---- start PipeWire and the bridge, then read the screen so a RemoteDesktop session starts ----------------------
pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
"$BRIDGE" -verbose -engine xvfb -display 20 -backend gnome -showwindows -nowrap \
  >"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
[ -S /tmp/.X11-unix/X20 ] || { echo "run_lock_stop.sh: the bridge's Xvfb did not start" >&2; exit 2; }
export DISPLAY=:20; unset WAYLAND_DISPLAY
sleep 2
# One screen read is what starts a session (an app's launch does it too); keep it from stealing the display.
arm() {
  local n0 try; n0=$(grep -c 'remote desktop session started' "$OUT/bridge.log" 2>/dev/null)
  for try in $(seq 5); do
    xwd -root -silent -out /dev/null >/dev/null 2>&1
    for i in $(seq 60); do
      [ "$(grep -c 'remote desktop session started' "$OUT/bridge.log" 2>/dev/null)" -gt "$n0" ] && return 0
      sleep 0.05
    done
    sleep 0.5
  done
  return 1
}
arm || echo "stop: no RemoteDesktop session started (PipeWire or capture unavailable)"
# The newest session path is the bridge's live one (an idle clipboard session may be older).
session_path() {
  gdbus introspect --session -r -d org.gnome.Mutter.RemoteDesktop \
    -o /org/gnome/Mutter/RemoteDesktop 2>/dev/null \
    | grep -oE '/org/gnome/Mutter/RemoteDesktop/Session/u[0-9]+' | sort -V | tail -1
}
PASS=0 FAIL=0 SKIP=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
now_ms() { date +%s%3N; }
# wait_count PATTERN BASE MS: true once PATTERN's log count is above BASE, within MS milliseconds
wait_count() {
  local n0=$2 end=$(( $(now_ms) + $3 ))
  while [ "$(now_ms)" -lt "$end" ]; do
    [ "$(grep -c "$1" "$OUT/bridge.log" 2>/dev/null)" -gt "$n0" ] && return 0
    sleep 0.02
  done
  return 1
}
# trigger_latency PATTERN STEP...: run STEP, then wait for one more PATTERN, printing the latency in ms
trigger_latency() {
  local pat=$1 n0 t0; shift; n0=$(grep -c "$pat" "$OUT/bridge.log" 2>/dev/null); t0=$(now_ms)
  "$@" >/dev/null 2>&1 || return 1
  wait_count "$pat" "$n0" 2000 || { echo "timeout"; return 1; }
  echo $(( $(now_ms) - t0 ))
}
# The first Stop is the support probe (and one real sample): mutter refuses Stop from any bus connection other
# than the session's creator, and the indicator is inside gnome-shell. Never fake it by closing the bridge.
STOP_OK=false PROBE_MS=""
if PATH0=$(session_path) && [ -n "$PATH0" ]; then
  n0=$(grep -c 'screen sharing was stopped from GNOME' "$OUT/bridge.log" 2>/dev/null); t0=$(now_ms)
  if timeout 3 gdbus call --session -d org.gnome.Mutter.RemoteDesktop -o "$PATH0" \
       -m org.gnome.Mutter.RemoteDesktop.Session.Stop >/dev/null 2>"$OUT/stop.err"; then
    if wait_count 'screen sharing was stopped from GNOME' "$n0" 2000; then
      PROBE_MS=$(( $(now_ms) - t0 ))
      STOP_OK=true
      echo "stop: Session.Stop is permitted here (probe ${PROBE_MS} ms)"
    else
      echo "stop: Session.Stop returned but no Stopped verdict came within 2 s"
    fi
  else
    echo "stop: Session.Stop from this bus connection failed: $(cat "$OUT/stop.err")"
  fi
else
  echo "stop: no RemoteDesktop session to stop"
fi
[ $STOP_OK = true ] || echo "stop: SKIP, this session cannot trigger the indicator's Stop from outside gnome-shell"
unlock() {
  timeout 3 gdbus call --session -d org.gnome.ScreenSaver -o /org/gnome/ScreenSaver \
    -m org.gnome.ScreenSaver.SetActive false >/dev/null 2>&1
  command -v loginctl >/dev/null && timeout 3 loginctl unlock-session >/dev/null 2>&1
  for i in $(seq 100); do
    timeout 2 gdbus call --session -d org.gnome.ScreenSaver -o /org/gnome/ScreenSaver \
      -m org.gnome.ScreenSaver.GetActive 2>/dev/null | grep -q false && return 0
    sleep 0.1
  done
  return 1
}
if [ -n "$LOCK_CMD" ]; then
  ok=0
  for c in $(seq "$N"); do
    arm || { echo "lock $c: no session"; continue; }
    if [ "$LOCK_CMD" = screensaver ]; then
      ms=$(trigger_latency 'screen locked and GNOME closed remote access' \
        gdbus call --session -d org.gnome.ScreenSaver -o /org/gnome/ScreenSaver -m org.gnome.ScreenSaver.Lock)
    else
      ms=$(trigger_latency 'screen locked and GNOME closed remote access' loginctl lock-session)
    fi
    if [ "$ms" != timeout ] && [ "$ms" != "" ] && [ "$ms" -le 600 ]; then ok=$((ok+1)); else echo "lock $c: $ms"; fi
    unlock || { echo "lock $c: cannot unlock; stopping the lock cycles"; break; }
    sleep 0.5
  done
  check "lock: Locked verdict within 600 ms, $N times" "$ok" "$N"
fi
if [ $STOP_OK = true ]; then
  ok=0
  [ "$PROBE_MS" -le 600 ] && ok=1
  # the probe's viewer (xwd) has gone; the bridge resumes for the next one
  for i in $(seq 100); do grep -q 'viewers gone; sharing will resume' "$OUT/bridge.log" && break; sleep 0.1; done
  sleep 0.3
  for c in $(seq 2 "$N"); do
    arm || { echo "stop $c: no session"; continue; }
    p=$(session_path)
    if [ -z "$p" ]; then echo "stop $c: no session path"; continue; fi
    ms=$(trigger_latency 'screen sharing was stopped from GNOME' \
      gdbus call --session -d org.gnome.Mutter.RemoteDesktop -o "$p" \
      -m org.gnome.Mutter.RemoteDesktop.Session.Stop)
    if [ "$ms" != timeout ] && [ "$ms" != "" ] && [ "$ms" -le 600 ]; then ok=$((ok+1)); else echo "stop $c: $ms"; fi
    # the bridge resumes once the viewer (xwd) has gone; arm again after that
    for i in $(seq 100); do grep -q 'viewers gone; sharing will resume' "$OUT/bridge.log" && break; sleep 0.1; done
    sleep 0.3
  done
  check "stop: Stopped verdict within 600 ms, $N times" "$ok" "$N"
fi
[ -z "$LOCK_CMD" ] && SKIP=$((SKIP+1))
[ $STOP_OK = false ] && SKIP=$((SKIP+1))
echo "run_lock_stop.sh: $PASS passed, $FAIL failed, $SKIP unsupported"
if [ $FAIL -ne 0 ]; then exit 1; fi
[ $SKIP -ne 0 ] && exit 2
exit 0
