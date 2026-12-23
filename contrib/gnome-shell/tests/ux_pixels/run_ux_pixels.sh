#!/bin/bash
# run_ux_pixels.sh BRIDGE OUT: the V0a container pixel harness for -showwindows. Every cell (scale S = 1 and 2 x the
# light and dark Adwaita schemes) is one headless gnome-shell 50 session (uxsession.sh, in its own dbus-run-session)
# with the bridged uxpattern, the native libadwaita reference and uxpattern on GNOME's own Xwayland, shot, clicked
# and maximised; then `uxan run` checks the cell (corners, content origin, header, shadow, clicks, protocol) and
# writes checks.txt, checks.jsonl and verdict.txt into the cell's directory. Run it in a container with gnome-shell,
# Xvnc, python3-xlib, python3-dbus, GTK 4 + libadwaita (PyGObject) and libei, e.g. the wxp-dev image:
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro \
#     -v /tmp/ux:/out IMAGE bash /src/contrib/gnome-shell/tests/ux_pixels/run_ux_pixels.sh /xwlbridge /out
#
# UXAN=<uxan binary> (default: built here with cargo, std only, into OUT/uxan-target); SCALES="1 2";
# SCHEMES="light dark"; UX_W/UX_H the content size (360 x 240 logical px). Disk: stops before a cell when the
# filesystem of OUT has less than 20 GB free or OUT holds more than 2 GB. About 35 s per cell. Keep OUT off a busy
# disk: the probe in the shell writes there ten times a second, and with the disk's journal behind, gnome-shell stood
# still for up to 8 s and all clicks of a cell came too late, those on GNOME's Xwayland too. A tmpfs with a cap over
# 20 GB (--tmpfs /tmp:exec,size=24g, OUT=/tmp/ux) holds a few MB of it per cell.
# Exit status: 0 when every cell ran and passed every check. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_ux_pixels.sh BRIDGE OUT}; OUT=${2:?usage: run_ux_pixels.sh BRIDGE OUT}
SCALES=${SCALES:-1 2}; SCHEMES=${SCHEMES:-light dark}
export UX_W=${UX_W:-360} UX_H=${UX_H:-240} PYTHONDONTWRITEBYTECODE=1
mkdir -p "$OUT"
BUILT=""
if [ -z "${UXAN:-}" ]; then
  command -v cargo >/dev/null || { echo "run_ux_pixels.sh: no cargo to build uxan: set UXAN" >&2; exit 2; }
  cargo build -q --release --offline --manifest-path "$HERE/analysis/Cargo.toml" --target-dir "$OUT/uxan-target" ||
    { echo "run_ux_pixels.sh: uxan did not build" >&2; exit 2; }
  UXAN=$OUT/uxan-target/release/uxan; BUILT=1
fi
export UXAN
# the client and the analysis must agree on every pixel of the pattern (frames 0 and 9, the sizes the cells use)
for S in $SCALES; do
  for n in 0 9; do
    a=$(python3 -B "$HERE/uxpattern.py" --crc --w $((UX_W * S)) --h $((UX_H * S)) --n $n)
    b=$("$UXAN" patcrc $((UX_W * S)) $((UX_H * S)) $n)
    [ "$a" = "$b" ] || { echo "run_ux_pixels.sh: uxpattern.py and uxan draw different patterns ($a, $b)" >&2; exit 2; }
  done
done
echo "pattern: uxpattern.py and uxan agree (CRC-32 of frames 0 and 9 at S = $SCALES)"
: >"$OUT/summary.txt"
BAD=0; RAN=0
for S in $SCALES; do
  for SCH in $SCHEMES; do
    cell=cell-S$S-$SCH
    free=$(df -BG --output=avail "$OUT" | tail -1 | tr -dc 0-9); used=$(du -sm "$OUT" | cut -f1)
    if [ "$free" -lt 20 ] || [ "$used" -gt 2048 ]; then
      echo "run_ux_pixels.sh: stopping before $cell: ${free} GB free, OUT holds ${used} MB" | tee -a "$OUT/summary.txt"
      BAD=$((BAD + 1)); break 2
    fi
    rm -rf "${OUT:?}/$cell"; mkdir -p "$OUT/$cell"
    echo "== $cell $(date -u +%T)"
    timeout -k 10 600 dbus-run-session -- bash "$HERE/uxsession.sh" "$BRIDGE" "$S" "$SCH" "$OUT/$cell" >"$OUT/$cell/driver.out" 2>&1 ||
      echo "$cell: the session exited $?" | tee -a "$OUT/summary.txt"
    "$UXAN" run "$OUT/$cell" >"$OUT/$cell/uxan.out" 2>&1 || BAD=$((BAD + 1))
    RAN=$((RAN + 1))
    printf '%-16s %s\n' "$cell" "$(tail -1 "$OUT/$cell/uxan.out")" | tee -a "$OUT/summary.txt"
  done
done
[ -n "$BUILT" ] && rm -rf "$OUT/uxan-target"
echo "run_ux_pixels.sh: $RAN cells, $BAD failed" | tee -a "$OUT/summary.txt"
[ "$BAD" -eq 0 ] && [ "$RAN" -gt 0 ]
