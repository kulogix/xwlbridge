#!/bin/bash
# `xwlbridge -display N` while another X server has display N: the bridge given as $1 must refuse, saying who has it,
# with a non-zero exit, and must leave that server's lock file, sockets and clients alone; and it must still start on
# N after a server that had it crashed. On each engine given after it (default: builtin xvfb xvnc xwayland, those
# installed here). No desktop is needed: -backend wlr without a compositor serves the default geometry.
#
# Why the holders below differ: a stock engine's X server is started with -displayfd, which turns its own lock off (the
# X server's os/utils.c), so on its own it stops only at another server's abstract socket. A server without one
# (-nolisten local) lost its socket file, and with it every new client, to the bridge.
#
# It makes and kills X servers on real display numbers, so it runs in a container only (it refuses elsewhere):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     bash /src/contrib/gnome-shell/tests/run_display_in_use.sh /xwlbridge
#
# OUT=dir keeps the bridge's logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
BRIDGE=${1:?usage: run_display_in_use.sh /path/to/xwlbridge [builtin|xvfb|xvnc|xwayland ...]}; shift
ENGINES=("$@"); [ ${#ENGINES[@]} -gt 0 ] || ENGINES=(builtin xvfb xvnc xwayland)
[ -e /.dockerenv ] || [ -e /run/.containerenv ] || {
  echo "run_display_in_use.sh: not in a container (Docker or Podman): refusing, it starts and kills X servers on real display numbers" >&2; exit 2; }
for t in Xvfb python3; do command -v $t >/dev/null || { echo "run_display_in_use.sh: $t is not installed here" >&2; exit 2; }; done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_display_in_use.sh: python3-xlib is not installed here" >&2; exit 2; }
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS
HOLDER="" B=""; trap 'kill $HOLDER $B 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
[ -d /tmp/.X11-unix ] || { mkdir -p /tmp/.X11-unix && chmod 1777 /tmp/.X11-unix; }
PASS=0 FAILN=0
check() { local name=$1; shift; if "$@"; then PASS=$((PASS + 1)); echo "ok   $name"; else FAILN=$((FAILN + 1)); echo "FAIL $name"; fi; }

N=60
next() {  # the next display number nothing uses here
  while :; do
    N=$((N + 1))
    [ -e "/tmp/.X$N-lock" ] || [ -e "/tmp/.X11-unix/X$N" ] || grep -qF "@/tmp/.X11-unix/X$N" /proc/net/unix || return 0
  done
}
# mark: a property on the root window of :N says which server answers there; marked: whether that one still does
mark() { python3 -B -c 'import sys, Xlib.display as d
x = d.Display(sys.argv[1]); a = x.intern_atom("HELD"); x.screen().root.change_property(a, a, 32, [1]); x.sync()' ":$N" 2>/dev/null; }
marked() { python3 -B -c 'import sys, Xlib.display as d
x = d.Display(sys.argv[1]); a = x.intern_atom("HELD"); sys.exit(0 if x.screen().root.get_full_property(a, a) else 1)' ":$N" 2>/dev/null; }
answers() { python3 -B -c 'import sys, Xlib.display as d; d.Display(sys.argv[1]).screen()' ":$N" 2>/dev/null; }
hold() {  # hold ARGS...: another X server (Xvfb) on :N, marked
  Xvfb ":$N" -screen 0 640x480x24 -nolisten tcp -noreset "$@" >"$OUT/holder-$N.log" 2>&1 & HOLDER=$!
  local _; for _ in $(seq 100); do mark && return 0; kill -0 $HOLDER 2>/dev/null || break; sleep 0.1; done
  echo "run_display_in_use.sh: the holder did not start on :$N:" >&2; tail -5 "$OUT/holder-$N.log" >&2; exit 2
}
release() { [ -n "$HOLDER" ] && { kill $HOLDER 2>/dev/null; wait $HOLDER 2>/dev/null; }; HOLDER=""; }
files() { stat -c '%n %i %s' "/tmp/.X$N-lock" "/tmp/.X11-unix/X$N" 2>/dev/null; cat "/tmp/.X$N-lock" 2>/dev/null; }
bridge() {  # bridge ENGINE: starts it on :N; RC is its exit status, or "serving"
  LOG=$OUT/$1-$N.log; RC=stalled; : >"$LOG"
  "$BRIDGE" -backend wlr -engine "$1" -display "$N" -nowrap >"$LOG" 2>&1 & B=$!
  local _; for _ in $(seq 200); do
    grep -qE "serving (X )?display :$N( |\$)" "$LOG" && { RC=serving; return; }
    kill -0 $B 2>/dev/null || { wait $B; RC=$?; B=""; return; }
    sleep 0.1
  done
}
stop() { [ -n "$B" ] && { kill $B 2>/dev/null; wait $B 2>/dev/null; }; B=""; }
said() { grep -qE -- "^xwlbridge: .*display :$N is unavailable: .*$1" "$LOG"; }
refused() {  # refused ENGINE WHAT MESSAGE: tries it, and checks that it refused and the holder kept its display
  local before after; before=$(files); bridge "$1"; stop; after=$(files)
  check "$1, $2: refuses with a non-zero exit (got: $RC)" bash -c '[[ $1 =~ ^[0-9]+$ ]] && [ "$1" -ne 0 ]' _ "$RC"
  check "  ...says why ($3)" said "$3"
  check "  ...the holder's lock and socket are as they were" test "$before" = "$after"
  sed 's/^/     | /' "$LOG" | cut -c1-260 | tail -3
}

for e in "${ENGINES[@]}"; do
  case $e in builtin|xvfb) ;; xvnc) command -v Xtigervnc >/dev/null || { echo "skip $e: no Xtigervnc here"; continue; } ;;
    xwayland) command -v Xwayland >/dev/null || { echo "skip $e: no Xwayland here"; continue; } ;;
    *) echo "run_display_in_use.sh: unknown engine $e" >&2; exit 2 ;; esac
  echo "== engine $e"
  # a running server, as most are: a lock, a socket file and an abstract socket
  next; hold; refused "$e" "a running X server on :$N" "lock file /tmp/\.X$N-lock names process $HOLDER \(Xvfb\)"
  check "  ...X clients still reach that server" marked; release
  # one without the abstract socket: nothing but the lock and the file stand between it and the bridge
  next; hold -nolisten local; refused "$e" "one without an abstract socket" "lock file /tmp/\.X$N-lock names process $HOLDER"
  check "  ...X clients still reach that server" marked; release
  # one started with -displayfd, as the bridge starts its own: no lock, only the socket file answers
  next; hold -nolisten local -displayfd 1; check "(the next holder has no lock file)" test ! -e "/tmp/.X$N-lock"
  refused "$e" "one without a lock and an abstract socket" "answers on the socket /tmp/\.X11-unix/X$N"
  check "  ...X clients still reach that server" marked; release
  # ...and one that has the abstract socket alone
  next; hold -nolisten unix -displayfd 1; check "(the next holder has no files)" test -z "$(files)"
  refused "$e" "one with an abstract socket alone" "answers on the abstract socket /tmp/\.X11-unix/X$N"
  check "  ...X clients still reach that server" marked; release
  # a server that has taken its lock and does not listen yet
  next; sleep 600 & HOLDER=$!; printf '%10d\n' $HOLDER >"/tmp/.X$N-lock"
  refused "$e" "a lock alone, of a running process" "lock file /tmp/\.X$N-lock names process $HOLDER \(sleep\)"
  release; rm -f "/tmp/.X$N-lock"   # (ours)
  # a crashed server's lock and socket file hold nothing
  next; hold; kill -KILL $HOLDER; wait $HOLDER 2>/dev/null; HOLDER=""
  check "(a killed server leaves its lock and its socket file)" test -e "/tmp/.X$N-lock" -a -S "/tmp/.X11-unix/X$N"
  bridge "$e"
  check "$e, what a crashed server left on :$N: the bridge serves :$N (got: $RC)" test "$RC" = serving
  check "  ...X clients reach the bridge there" bash -c '[ "$1" = 0 ] && [ "$2" != 0 ]' _ "$(answers; echo $?)" "$(marked; echo $?)"
  [ "$RC" = serving ] || sed 's/^/     | /' "$LOG" | cut -c1-260 | tail -5
  stop; rm -f "/tmp/.X$N-lock"   # (our dead holder's)
  # a killed bridge: its X server's socket file, no lock
  next; bridge "$e"; first=$RC; kill -KILL $B; wait $B 2>/dev/null; B=""
  for _ in $(seq 100); do answers || break; sleep 0.1; done
  bridge "$e"; check "$e: starts on :$N again after the bridge itself was killed (got: $first, $RC)" test "$first $RC" = "serving serving"
  stop
done
echo "run_display_in_use.sh: $PASS passed, $FAILN failed (logs: $OUT)"
[ $FAILN = 0 ]
