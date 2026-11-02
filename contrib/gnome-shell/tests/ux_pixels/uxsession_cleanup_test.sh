#!/bin/bash
# uxsession_cleanup_test.sh BRIDGE OUT: a V0a cell (uxsession.sh) stops only what it started and leaves nothing
# behind, so it is safe beside other X servers. Run it where run_ux_pixels.sh runs (a scratch container, the same
# image and mounts; UXAN=<uxan binary>, default: built here with cargo into OUT/uxan-target).
#
# Before the cell a decoy holds X display :20 as a server does: its command line reads "Xvnc :20" (what
# `pkill -f 'Xvnc :20'` matches), its pid is in /tmp/.X20-lock and /tmp/.X11-unix/X20 exists. Then one cell (S=1,
# light) runs under its own dbus-run-session, as run_ux_pixels.sh runs it. PASS when the decoy still runs with its lock
# file and socket unchanged, the bridge's X server ran on another display, the cell ran to its end, and no process the
# cell started (its scratch system bus, the shell, the X servers, the clients) and no X lock file or socket of the
# cell outlives it. Exit status: 0 on PASS, 1 on FAIL, 2 when it cannot run here. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: uxsession_cleanup_test.sh BRIDGE OUT}; OUT=${2:?usage: uxsession_cleanup_test.sh BRIDGE OUT}
export PYTHONDONTWRITEBYTECODE=1
mkdir -p "$OUT"
if [ -z "${UXAN:-}" ]; then
  cargo build -q --release --offline --manifest-path "$HERE/analysis/Cargo.toml" --target-dir "$OUT/uxan-target" ||
    { echo "uxsession_cleanup_test.sh: uxan did not build" >&2; exit 2; }
  UXAN=$OUT/uxan-target/release/uxan
fi
export UXAN
if [ -e /tmp/.X20-lock ] || [ -e /tmp/.X11-unix/X20 ]; then
  echo "uxsession_cleanup_test.sh: display :20 is in use here: run it in a scratch container" >&2; exit 2
fi
[ -d /tmp/.X11-unix ] || { mkdir -p /tmp/.X11-unix && chmod 1777 /tmp/.X11-unix; }
xfiles() { ls -d /tmp/.X*-lock /tmp/.X11-unix/* 2>/dev/null | sort; }

# ---- the decoy on :20 ---------------------------------------------------------------------------------------------
bash -c 'exec -a "Xvnc :20" sleep 3600' & DECOY=$!
printf '%10d\n' "$DECOY" >/tmp/.X20-lock
python3 -B -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' /tmp/.X11-unix/X20
cp /tmp/.X20-lock "$OUT/decoy.lock"
undecoy() {
  kill "$DECOY" 2>/dev/null
  [ "$(tr -dc 0-9 2>/dev/null </tmp/.X20-lock)" = "$DECOY" ] && rm -f /tmp/.X20-lock /tmp/.X11-unix/X20
}
trap undecoy EXIT
sleep 0.2
pgrep -f 'Xvnc :20' | grep -qx "$DECOY" ||
  { echo "uxsession_cleanup_test.sh: the decoy does not read 'Xvnc :20' to pgrep -f" >&2; exit 2; }

# ---- one cell -----------------------------------------------------------------------------------------------------
xfiles >"$OUT/x-before.txt"
ps -e -o pid= | tr -d ' ' | sort >"$OUT/ps-before.txt"
cell=$OUT/cell; rm -rf "$cell"; mkdir -p "$cell"
timeout -k 10 600 dbus-run-session -- bash "$HERE/uxsession.sh" "$BRIDGE" 1 light "$cell" >"$cell/driver.out" 2>&1
echo "the cell exited $?"
sleep 3
ps -e -o pid=,ppid=,comm=,args= >"$OUT/ps-after.txt"
xfiles >"$OUT/x-after.txt"

# ---- the verdict --------------------------------------------------------------------------------------------------
FAIL=()
kill -0 "$DECOY" 2>/dev/null || FAIL+=("the decoy X server on :20 was killed")
cmp -s "$OUT/decoy.lock" /tmp/.X20-lock || FAIL+=("/tmp/.X20-lock (the decoy's) was removed or changed")
[ -S /tmp/.X11-unix/X20 ] || FAIL+=("/tmp/.X11-unix/X20 (the decoy's) was removed")
disp=$(sed -n "s/.*the bridge's X display :\([0-9]*\).*/\1/p" "$cell/session.log" 2>/dev/null | head -1)
{ [ -n "$disp" ] && [ "$disp" != 20 ]; } || FAIL+=("the bridge's X display: ${disp:-not logged} (want a free one, not :20)")
if [ ! -s "$cell/scenario.txt" ]; then
  FAIL+=("the cell wrote no scenario.txt")
elif grep -q '^aborted=' "$cell/scenario.txt"; then
  FAIL+=("the cell aborted: $(sed -n 's/^aborted=//p' "$cell/scenario.txt" | head -1)")
fi
left=$(awk 'NR == FNR {old[$1] = 1; next} !($1 in old) && $3 != "ps" {print}' "$OUT/ps-before.txt" "$OUT/ps-after.txt")
[ -z "$left" ] || FAIL+=("processes left behind (pid ppid comm args): $(echo "$left" | cut -c1-160 | tr '\n' ';')")
newx=$(comm -13 "$OUT/x-before.txt" "$OUT/x-after.txt" | tr '\n' ' ')
[ -z "$newx" ] || FAIL+=("X lock files or sockets left behind: $newx")
[ -x "$UXAN" ] && echo "uxan on the cell: $("$UXAN" run "$cell" 2>/dev/null | tail -1)"
if [ ${#FAIL[@]} -eq 0 ]; then
  echo "uxsession_cleanup_test.sh: PASS (the bridge on :$disp, the decoy and its lock untouched, nothing left behind)"
  exit 0
fi
for f in "${FAIL[@]}"; do echo "uxsession_cleanup_test.sh: FAIL: $f"; done
exit 1
