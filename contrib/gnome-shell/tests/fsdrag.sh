#!/bin/bash
# fsdrag.sh LOG...: the drag cases of the R/B table at the end of each run_frame_sync.sh LOG: "answer to next
# ConfigureNotify ms (median)" for R and B, B - R, and whether B is within 5 ms of R (the 5 ms rule of the drag cases).
# A case without a drag (max: null) is listed, not counted. Exit 0 when no case is over 5 ms, 3 when one is, 2 for a log it cannot read.
# SPDX-License-Identifier: MIT
set -u
[ $# -gt 0 ] || { echo "usage: fsdrag.sh LOG..." >&2; exit 2; }
rc=0
for f in "$@"; do
  [ -r "$f" ] || { echo "fsdrag.sh: no such log $f" >&2; rc=2; continue; }
  echo "== $f"
  awk -F'|' '$3 ~ /answer to next ConfigureNotify ms \(median\)/ {
    c = $2; gsub(/ /, "", c); r = $4 + 0; b = $5 + 0; d = b - r
    if ($4 ~ /null/ || $5 ~ /null/) { printf "  %-7s R %s B %s (no drag)\n", c, $4, $5; next }
    printf "  %-7s R %6.1f B %6.1f B-R %+5.1f %s\n", c, r, b, d, (d <= 5 ? "ok" : "OVER 5 ms"); n++; if (d > 5) bad++ }
    END { printf "  drag cases %d, over 5 ms %d\n", n, bad + 0; exit (bad > 0 ? 3 : 0) }' "$f"
  r=$?
  [ "$r" -eq 0 ] || [ "$rc" -eq 2 ] || rc=$r
done
exit $rc
