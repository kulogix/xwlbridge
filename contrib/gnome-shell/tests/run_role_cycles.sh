#!/bin/bash
# Surface roles of shown windows under -showwindows, end to end: a headless gnome-shell (GNOME 49/50) with the window
# extension, the bridge given as $1 with -verbose -showwindows on the engine given as $2 (xwayland by default), and
# role_probe.py's CYCLES (default 500) map/unmap cycles of top-levels (a new client each time, which reuses the last
# one's XID), framed and unframed ones, a top-level unmapped and mapped again, dialogs transient for a main window,
# override-redirect menus and submenus over it (and where it was before the desktop placed it), a menu and submenu
# left apart from it when it shrinks, a frame flipped by _MOTIF_WM_HINTS, and map/unmap/map bursts.
# Every shown window is a wl_surface with a role on one Wayland connection (xdg_toplevel, xdg_popup, the header's and
# the shadow's wl_subsurface, the cursor): a request that gives a surface a second role is a protocol error, which
# closes the connection and every shown window with it. The pass condition: no protocol error and no stop of the
# bridge's window thread in the whole run, the probe's every cycle done, the main window and a window mapped after
# all of them on the desktop, every surface of the bridge's numbered above the floor, and the desktop (gnome-shell)
# still running; with REF (below), also every reference client's every cycle. Run it in a container or VM with
# gnome-shell, the engine and python3-xlib, never inside your own desktop session (it refuses to run where a
# gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_role_cycles.sh /xwlbridge xwayland
#
# SEED=n seeds the probe's delays (default 1). KINDS=a,b runs only those kinds (role_probe.py --kinds). REF=n runs
# the same kinds of cycles at the same time on the shell's own Xwayland (GNOME's X display), as a user's X apps do,
# in n clients at once (REF=1: one); its windows' wl_surfaces are made while ours are, which is what mutter's Xwayland
# surface association (src/xvfb/reverse/surfaces.rs) is about. Each reference client must exit 0 having done every
# cycle. XWLBRIDGE_SURFACE_ID_FLOOR is passed to the bridge.
# GDB=1 (the default where gdb is installed; GDB=0 turns it off) runs gnome-shell under gdb: a crash of the shell
# (GNOME Shell 50.1 crashed in this test while painting a shadow in the overview) then prints its backtrace into
# shell.log and leaves no core dump (on a host with apport, a container's crash otherwise becomes a crash report or
# a core file of the host's).
# WLDEBUG=1 runs the bridge with WAYLAND_DEBUG=client (its own requests and events in bridge.log; the engine's
# Xwayland gets no WAYLAND_DEBUG), to name the surface and the requests of a failure. OUT=dir keeps the logs there.
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_role_cycles.sh /path/to/xwlbridge [xwayland|xvnc|xvfb]}
ENGINE=${2:-xwayland}; N=${CYCLES:-500}; SEED=${SEED:-1}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_role_cycles.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_role_cycles.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_role_cycles.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_role_cycles.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_role_cycles.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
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
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
SHELL_ARGS=(--headless --wayland --virtual-monitor 1280x720)
GDB=${GDB:-$(command -v gdb >/dev/null && echo 1 || echo 0)}
if [ "$GDB" = 1 ]; then
  command -v gdb >/dev/null || { echo "run_role_cycles.sh: GDB=1 but gdb is not installed here" >&2; exit 2; }
  gdb -q -batch -ex 'handle SIGPIPE SIGHUP SIGUSR1 SIGUSR2 nostop noprint pass' -ex run -ex bt \
    --args gnome-shell "${SHELL_ARGS[@]}" >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
else
  gnome-shell "${SHELL_ARGS[@]}" >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
fi
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# the shell's own X display (Xwayland on demand) and its cookie, for REF=1
RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
[ -n "$RX" ] && RX=:$RX
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
XSERVER=()
if [ "${WLDEBUG:-0}" = 1 ]; then
  # the engine's own Wayland client (Xwayland on the bridge's private compositor) must not print into the log
  if [ "$ENGINE" = xwayland ]; then
    printf '#!/bin/sh\nunset WAYLAND_DEBUG\nexec %s "$@"\n' "$(command -v Xwayland)" >"$HOME/Xwayland"
    chmod 755 "$HOME/Xwayland"; XSERVER=(-xserver "$HOME/Xwayland")
  fi
  export WAYLAND_DEBUG=client
fi
"$BRIDGE" -verbose -engine "$ENGINE" "${XSERVER[@]}" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!
PIDS="$PIDS $BPID"; unset WAYLAND_DEBUG
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
export DISPLAY=:20; unset WAYLAND_DISPLAY
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
shown() { grep -c "\"title\":\"$1\"" "$OUT/desk.jsonl" 2>/dev/null; }
until_() { local want=$1; shift; for i in $(seq 100); do [ "$("$@")" = "$want" ] && return 0; sleep 0.05; done; return 1; }
t0=$(date +%s)
python3 "$HERE/role_probe.py" --cycles "$N" --seed "$SEED" ${KINDS:+--kinds "$KINDS"} >"$OUT/probe.out" 2>&1 & PP=$!
PR=""
REF=${REF:-0}
case $REF in ''|*[!0-9]*) echo "run_role_cycles.sh: REF must be a number" >&2; exit 2 ;; esac
if [ "$REF" -ge 1 ]; then
  # the same cycles at the same time on GNOME's own Xwayland: its windows' wl_surfaces are made while ours are
  [ -n "$RX" ] || { echo "run_role_cycles.sh: REF=$REF but the shell has no X display" >&2; exit 2; }
  for r in $(seq "$REF"); do
    DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$HERE/role_probe.py" --cycles "$N" --seed "$((SEED + 1000 * r))" \
      --prefix "rr$r" ${KINDS:+--kinds "$KINDS"} >"$OUT/probe.ref$r.out" 2>&1 & PR="$PR $!"
  done
fi
# the main window must be on the desktop while the cycles run (read once they are under way)
sleep 3; main_during=$(shown rp-main)
wait $PP; probe_rc=$?
# each reference client's exit status, and its last line
ref_bad=0
for p in $PR; do wait "$p" || ref_bad=$((ref_bad + 1)); done
echo "cycles took $(( $(date +%s) - t0 )) s; $(tail -1 "$OUT/probe.out")"
check "the probe ran every cycle" "$(grep -c '^cycle ' "$OUT/probe.out")/$probe_rc" "$N/0"
if [ "$REF" -ge 1 ]; then
  # GNOME's Xwayland's side did its work too, or the run tested nothing of the race it is for
  for r in $(seq "$REF"); do echo "  reference client $r: $(tail -1 "$OUT/probe.ref$r.out" 2>/dev/null)"; done
  check "the $REF reference client(s) on GNOME's own Xwayland ran every cycle" \
    "$(cat "$OUT"/probe.ref*.out 2>/dev/null | grep -c "^done $N cycles ")/$ref_bad" "$REF/0"
fi
check "the main window was on the desktop during the cycles" "$main_during" 1
python3 "$HERE/title_probe.py" --class rp-after --net 'text:rp-after' --stop "$OUT/stop.after" >"$OUT/probe.after" 2>&1 & PA=$!
until_ 1 shown rp-after
check "a window mapped after all cycles is shown" "$(shown rp-after)" 1
touch "$OUT/stop.after"; wait $PA 2>/dev/null
check "no Wayland protocol error" "$(grep -c 'Protocol error' "$OUT/bridge.log")" 0
check "no surface given a second role" "$(grep -c 'already has a different role' "$OUT/bridge.log")" 0
check "every surface of the bridge's above the floor" "$(grep -c 'a surface of ours is numbered' "$OUT/bridge.log")" 0
check "the bridge's window thread is still running" "$(grep -c -- '-showwindows: stopped\|panicked' "$OUT/bridge.log")" 0
check "the bridge is still running" "$(kill -0 $BPID 2>/dev/null && echo yes)" yes
check "the desktop (gnome-shell) is still running" "$(pgrep -x gnome-shell >/dev/null && echo yes)" yes
grep -m1 -E "received signal SIG[A-Z0-9]+" "$OUT/shell.log" 2>/dev/null | sed 's/^/  shell: /'
grep -E "^#[0-9]+ " "$OUT/shell.log" 2>/dev/null | head -12 | cut -c1-200 | sed 's/^/  shell: /'
echo "shown: $(grep -c -- '-showwindows: showing ' "$OUT/bridge.log"); went away: $(grep -c 'went away after' "$OUT/bridge.log"); $(grep -o 'our surfaces are numbered from [0-9]*' "$OUT/bridge.log" | head -1 || true)"
echo "run_role_cycles.sh ($ENGINE, $N cycles, seed $SEED): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (protocol errors and stops)"; grep -- 'Protocol error\|-showwindows: stopped\|panicked' "$OUT/bridge.log" | cut -c1-300 | head; }
[ $FAIL -eq 0 ]
