#!/bin/bash
# fs_vs_base.sh BASE_LOG FIX_LOG: the drag rule of the frame-timing V-tasks, "no more drag cases over 5 ms than the
# same-session base": a fix's drag cases are compared with a base measured by
# the same scripts in the same session, not with an absolute bound, because the host's load puts B more than 5 ms behind
# R in a case now and then (the 5 ms rule of the drag cases). Both logs are run_frame_sync.sh runs that printed their R/B table. Prints
# each run's drag cases over 5 ms (B - R of "answer to next ConfigureNotify ms (median)", as fsdrag.sh) and its worst
# B - R; exit 0 when the fix has no more than the base, 1 when it has more, 2 for a log it cannot read.
# SPDX-License-Identifier: MIT
set -u
[ $# -eq 2 ] || { echo "usage: fs_vs_base.sh BASE_LOG FIX_LOG   (run_frame_sync.sh logs with an R/B table)" >&2; exit 2; }
for f in "$@"; do [ -r "$f" ] || { echo "fs_vs_base.sh: no such log $f" >&2; exit 2; }; done
# count LOG: "N K WORST_B-R WORST_CASE [CASE(B-R)...]": N drag cases (a case without a drag is not one), K over 5 ms
count() {
  awk -F'|' '$3 ~ /answer to next ConfigureNotify ms \(median\)/ {
    c = $2; gsub(/ /, "", c); if ($4 ~ /null/ || $5 ~ /null/) next
    d = $5 - $4; n++
    if (d > 5) { k++; over = over " " c sprintf("(%+.1f)", d) }
    if (n == 1 || d > w) { w = d; wc = c } }
    END { printf "%d %d %+.1f %s%s\n", n, k + 0, w, (n ? wc : "-"), over }' "$1"
}
read -r nb kb wb cb ob <<<"$(count "$1")"
read -r nf kf wf cf of <<<"$(count "$2")"
echo "base $1: $kb of $nb drag cases over 5 ms${ob:+ ($ob)}, worst B - R $wb ($cb)"
echo "fix  $2: $kf of $nf drag cases over 5 ms${of:+ ($of)}, worst B - R $wf ($cf)"
if [ "$kf" -le "$kb" ]; then
  echo "ok   the fix has no more drag cases over 5 ms than the same-session base ($kf <= $kb)"
  exit 0
fi
echo "FAIL the fix has more drag cases over 5 ms than the same-session base ($kf > $kb)"
exit 1
