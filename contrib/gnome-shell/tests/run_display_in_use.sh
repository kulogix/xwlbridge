#!/bin/bash
# The bridge given as $1 never takes over a display that another X server has. On each engine given after it (default:
# builtin xvfb xvnc xwayland, those installed here):
#   -display N    while another server has N: it must refuse, saying who has it, with a non-zero exit, and must leave
#                 that server's lock file, sockets and clients alone; and it must still start on N after a server that
#                 had it crashed, and after the bridge itself was killed
#   no -display   it must take the lowest number that nobody has, past every kind of holder, and the same one again when
#                 it is started again
#   two at once   two bridges started together must get two numbers (given the same one, one of them must refuse), also
#                 when neither can see the other's abstract socket
#   the gap       all this must hold too when the other server comes while the bridge waits for its desktop (on both
#                 backends), or at the moment its own X server starts
# No desktop is needed: -backend wlr without a compositor serves the default geometry.
#
# Why the holders below differ: a stock engine's X server is started with -displayfd, which turns its own lock off (the
# X server's os/utils.c), so on its own it stops only at another server's abstract socket, with a number or without. A
# server without one (-nolisten local; for a bridge in another network namespace that shares /tmp/.X11-unix, any server)
# lost its socket file, and with it every new client, to the bridge.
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
HOLDER="" HOLDERS="" B="" B2="" HELP=""
trap 'kill $HOLDER $HOLDERS $B $B2 $HELP 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
[ -d /tmp/.X11-unix ] || { mkdir -p /tmp/.X11-unix && chmod 1777 /tmp/.X11-unix; }
PASS=0 FAILN=0
check() { local name=$1; shift; if "$@"; then PASS=$((PASS + 1)); echo "ok   $name"; else FAILN=$((FAILN + 1)); echo "FAIL $name"; fi; }

TOP=60 N=0
from() {  # from M: N is the lowest display number from M up that nothing uses here
  N=$1
  while [ -e "/tmp/.X$N-lock" ] || [ -e "/tmp/.X11-unix/X$N" ] || abstract "$N"; do N=$((N + 1)); done
}
abstract() { grep -qE "@/tmp/\.X11-unix/X$1\$" /proc/net/unix; }
next() { from $((TOP + 1)); TOP=$N; }  # one for -display N, new each time and far above those a bridge picks itself
at() { local N=$1; shift; "$@"; }      # at M CMD...: one of the functions here on display :M instead of :N
# mark: a property on the root window of :N says which server answers there; marked: whether that one still does
mark() { python3 -B -c 'import sys, Xlib.display as d
x = d.Display(sys.argv[1]); a = x.intern_atom("HELD"); x.screen().root.change_property(a, a, 32, [1]); x.sync()' ":$N" 2>/dev/null; }
marked() { python3 -B -c 'import sys, Xlib.display as d
x = d.Display(sys.argv[1]); a = x.intern_atom("HELD"); sys.exit(0 if x.screen().root.get_full_property(a, a) else 1)' ":$N" 2>/dev/null; }
answers() { python3 -B -c 'import sys, Xlib.display as d; d.Display(sys.argv[1]).screen()' ":$N" 2>/dev/null; }
gone() { local _; for _ in $(seq 100); do answers || return 0; sleep 0.1; done; return 1; }
hold() {  # hold ARGS...: another X server (Xvfb) on :N, marked
  Xvfb ":$N" -screen 0 640x480x24 -nolisten tcp -noreset "$@" >"$OUT/holder-$N.log" 2>&1 & HOLDER=$!
  local _; for _ in $(seq 100); do mark && return 0; kill -0 $HOLDER 2>/dev/null || break; sleep 0.1; done
  echo "run_display_in_use.sh: the holder did not start on :$N:" >&2; tail -5 "$OUT/holder-$N.log" >&2; exit 2
}
release() { [ -n "$HOLDER" ] && { kill $HOLDER 2>/dev/null; wait $HOLDER 2>/dev/null; }; HOLDER=""; }
crash() { kill -KILL $HOLDER; wait $HOLDER 2>/dev/null; HOLDER=""; }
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
murder() { [ -n "$B" ] && { kill -KILL $B; wait $B 2>/dev/null; }; B=""; gone; }
said() { grep -qE -- "^xwlbridge: .*display :$N is unavailable: .*$1" "$LOG"; }
log() { sed 's/^/     | /' "$LOG" | cut -c1-260 | tail -3; }
refused() {  # refused ENGINE WHAT MESSAGE: tries it, and checks that it refused and the holder kept its display
  local before after; before=$(files); bridge "$1"; stop; after=$(files)
  check "$1, $2: refuses with a non-zero exit (got: $RC)" bash -c '[[ $1 =~ ^[0-9]+$ ]] && [ "$1" -ne 0 ]' _ "$RC"
  check "  ...says why ($3)" said "$3"
  check "  ...before it waits for the desktop" test -z "$(grep 'wayland compositor' "$LOG")"
  check "  ...the holder's lock and socket are as they were" test "$before" = "$after"
  log
}

# --- without -display, and two at once
RUNS=0 AS=()  # (AS: what the bridge is run through)
start() {  # start ENGINE ARGS...: a bridge, with the pid P and the log LOG
  RUNS=$((RUNS + 1)); LOG=$OUT/$1-run$RUNS.log; : >"$LOG"
  ${AS[@]+"${AS[@]}"} "$BRIDGE" -backend wlr -engine "$1" -nowrap "${@:2}" >"$LOG" 2>&1 & P=$!
}
outcome() {  # outcome LOG PID: GOT is the number that bridge serves, "exit STATUS" when it ended, or "stalled"
  local _; for _ in $(seq 300); do
    GOT=$(sed -nE 's/.*serving (X )?display :([0-9]+)( .*)?$/\2/p' "$1" | head -1); [ -z "$GOT" ] || return
    kill -0 "$2" 2>/dev/null || { wait "$2"; GOT="exit $?"; return; }
    sleep 0.1
  done
  GOT=stalled
}
run() { start "$@"; B=$P; outcome "$LOG" $B; case $GOT in exit*) B="" ;; esac; }
both() {  # both ENGINE ARGS...: two of them at the same moment; G1 and G2 are their outcomes
  local l; start "$@"; B=$P l=$LOG; start "$@"; B2=$P
  outcome "$l" $B; G1=$GOT; outcome "$LOG" $B2; G2=$GOT
}
stop2() { kill $B $B2 2>/dev/null; wait $B $B2 2>/dev/null; B="" B2=""; }
two_numbers() { [[ "$G1 $G2" =~ ^[0-9]+\ [0-9]+$ ]] && [ "$G1" != "$G2" ] && at "$G1" answers && at "$G2" answers; }
one_refused() { [ "$G1 $G2" = "$N exit 1" ] || [ "$G1 $G2" = "exit 1 $N" ]; }

# --- X servers for -xserver: a script (stdin) in front of the engine's own, $X
xserver() {
  local x; case $1 in xvfb) x=Xvfb ;; xvnc) x=Xtigervnc ;; xwayland) x=Xwayland ;; esac
  XS=$HOME/x-$1; { echo "#!/bin/bash"; echo "# (for TigerVNC: the bridge looks for that name)"; echo "X=$(command -v $x)"; cat; } >"$XS"; chmod +x "$XS"
}
# without an abstract socket, as one in another network namespace is to the others. The first one waits up to 5 s for a
# second, which starts right after it: two bridges that both looked before either served always meet, on a busy machine too
elsewhere() {
  xserver "$1" <<'EOF'
echo >>"$HOME/came"; came() { wc -l <"$HOME/came"; }
if [ "$(came)" = 1 ]; then for _ in $(seq 50); do [ "$(came)" = 1 ] || break; sleep 0.1; done; else sleep 1; fi
exec $X "$@" -nolisten local
EOF
}
# once, somebody else's X server takes the number (or $RIVAL, when the bridge passes none) before the bridge's does
rival() {
  rm -f "$HOME/rival"; xserver "$1" <<'EOF'
if [ ! -e "$HOME/rival" ]; then
  n=$RIVAL; [[ $1 != :* ]] || n=${1#:}
  (for f in /proc/self/fd/*; do f=${f##*/}; [ "$f" -le 2 ] || eval "exec $f>&-"; done   # (the bridge waits for them to close)
   exec Xvfb ":$n" -screen 0 640x480x24 -nolisten tcp -noreset) >/dev/null 2>&1 &
  echo $! >"$HOME/rival"
  for _ in $(seq 100); do grep -qE "@/tmp/\.X11-unix/X$n\$" /proc/net/unix && [ -e "/tmp/.X$n-lock" ] && break; sleep 0.1; done
fi
exec $X "$@"
EOF
}

# --- the gap: the bridge waits for its desktop between its first look at N and the start of its X server
GNOME=1; { command -v dbus-daemon && python3 -c 'from gi.repository import Gio'; } >/dev/null 2>&1 || GNOME=0
until_() { local _; for _ in $(seq 200); do "$@" 2>/dev/null && return 0; kill -0 $B 2>/dev/null || return 1; sleep 0.05; done; return 1; }
gap() {  # gap ENGINE BACKEND [ARGS...]: a bridge on :N; then, with ARGS, a holder; then the bridge's desktop
  local e=$1 b=$2 bus; shift 2; LOG=$OUT/$e-gap-$b-$N.log; rm -f "$HOME/go" "$HOME/came"
  if [ $b = wlr ]; then  # a compositor that says nothing, and hangs up when $HOME/go is there
    python3 -B -c 'import os, socket, sys
s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen(); s.settimeout(0.05); c = []; h = os.environ["HOME"]
while not os.path.exists(h + "/go"):
    try: c.append(s.accept()[0]); open(h + "/came", "w").close()
    except TimeoutError: pass
os.unlink(sys.argv[1])' "$HOME/wl-$N" & HELP=$!
    for _ in $(seq 100); do [ -S "$HOME/wl-$N" ] && break; sleep 0.1; done
    WAYLAND_DISPLAY=$HOME/wl-$N "$BRIDGE" -backend wlr -engine "$e" -display "$N" -nowrap >"$LOG" 2>&1 & B=$!
    until_ test -e "$HOME/came"
  else  # a session bus of its own (which starts no services), without gnome-shell's name on it
    echo '<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><policy context="default"><allow send_destination="*"/>
      <allow receive_sender="*"/><allow own="*"/></policy></busconfig>' >"$HOME/bus.conf"
    bus=$(dbus-daemon --config-file="$HOME/bus.conf" --fork --print-address=1 --print-pid=1); HELP=${bus##*$'\n'} bus=${bus%%$'\n'*}
    DBUS_SESSION_BUS_ADDRESS=$bus "$BRIDGE" -backend gnome -engine "$e" -display "$N" -nowrap >"$LOG" 2>&1 & B=$!
    until_ grep -q "waiting up to .* for gnome-shell" "$LOG"
  fi
  check "($e, $b: the bridge waits for its desktop)" test $? = 0
  [ $# = 0 ] || hold "$@"
  BEFORE=$(files)
  if [ $b = wlr ]; then touch "$HOME/go"; else
    DBUS_SESSION_BUS_ADDRESS=$bus python3 -B -c 'from gi.repository import Gio, GLib
Gio.bus_own_name(Gio.BusType.SESSION, "org.gnome.Mutter.RemoteDesktop", 0, None, None, None); GLib.MainLoop().run()' >/dev/null 2>&1 & HELP="$HELP $!"
  fi
  outcome "$LOG" $B; case $GOT in exit*) B="" ;; esac
}
endgap() { stop; kill $HELP 2>/dev/null; HELP=""; release; }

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
  next; hold; crash
  check "(a killed server leaves its lock and its socket file)" test -e "/tmp/.X$N-lock" -a -S "/tmp/.X11-unix/X$N"
  bridge "$e"
  check "$e, what a crashed server left on :$N: the bridge serves :$N (got: $RC)" test "$RC" = serving
  check "  ...X clients reach the bridge there" bash -c '[ "$1" = 0 ] && [ "$2" != 0 ]' _ "$(answers; echo $?)" "$(marked; echo $?)"
  [ "$RC" = serving ] || log
  stop; rm -f "/tmp/.X$N-lock"   # (our dead holder's)
  # a killed bridge: its X server's socket file, no lock
  next; bridge "$e"; first=$RC; murder
  bridge "$e"; check "$e: starts on :$N again after the bridge itself was killed (got: $first, $RC)" test "$first $RC" = "serving serving"
  stop

  echo "== engine $e, without -display"
  low=0; [ $e != builtin ] || low=20   # (where it starts to look)
  # the lowest numbers are other servers': one with a lock and a socket file, one with a socket file alone, one with an
  # abstract socket alone, one that has its lock and does not listen yet, and a display as GNOME Shell holds its own: a
  # lock and both sockets, and an X server that starts when the first client comes (the bridge's look must not be one)
  held="" N=$((low - 1))
  for how in "-nolisten local" "-nolisten local -displayfd 1" "-nolisten unix -displayfd 1"; do
    from $((N + 1)); hold $how; HOLDERS+=" $HOLDER" HOLDER="" held+=" $N"
  done
  from $((N + 1)); sleep 600 & HOLDERS+=" $!"; printf '%10d\n' $! >"/tmp/.X$N-lock"; locked=$N
  from $((N + 1)); python3 -B -c 'import os, select, socket, sys
p = "/tmp/.X11-unix/X" + sys.argv[1]; s = [socket.socket(socket.AF_UNIX) for _ in range(2)]
for x, a in zip(s, (p, "\0" + p)): x.bind(a); x.listen()
with open("/tmp/.X%s-lock" % sys.argv[1], "w") as f: f.write("%10d\n" % os.getpid())
while True:
    for x in select.select(s, [], [])[0]: x.accept(); print("a client", flush=True)' $N >"$HOME/clients" & HOLDERS+=" $!"
  for _ in $(seq 100); do [ -s "/tmp/.X$N-lock" ] && break; sleep 0.1; done; locked+=" $N"
  before=$(for n in $held $locked; do at $n files; done)
  from $((N + 1)); run $e
  check "$e:$held $locked are other servers': takes the next number, $N (got: $GOT)" test "$GOT" = $N
  log
  check "  ...their locks and sockets are as they were" test "$before" = "$(for n in $held $locked; do at $n files; done)"
  check "  ...no X server was started by the look" test ! -s "$HOME/clients"
  for n in $held; do check "  ...X clients still reach the server on :$n" at $n marked; done
  stop; kill $HOLDERS; wait $HOLDERS 2>/dev/null; HOLDERS=""; for n in $locked; do rm -f "/tmp/.X$n-lock" "/tmp/.X11-unix/X$n"; done   # (ours)
  # what a crashed server left on the lowest number is no obstacle, and the bridge comes back to its number
  from $low; hold; crash
  run $e; check "$e, a crashed server's lock and socket file on :$N: takes :$N (got: $GOT)" test "$GOT" = $N
  first=$GOT; murder; run $e; second=$GOT; stop; run $e
  check "$e: is on :$N again after it was killed, and after it was stopped (got: $first, $second, $GOT)" test "$first $second $GOT" = "$N $N $N"
  stop; rm -f "/tmp/.X$N-lock"   # (our dead holder's)
  # dead socket files of another user, which the bridge can't remove: as many as it gives an X server tries (three)
  if [ "$(id -u)" = 0 ] && command -v setpriv >/dev/null; then
    left="" N=$((low - 1)); for i in 1 2 3; do
      from $((N + 1)); left+=" $N"
      (umask 0; python3 -B -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "/tmp/.X11-unix/X$N"); done   # (as an X server)
    u=$(mktemp -d); install -m 755 "$BRIDGE" "$u/bridge"; chown 65534:65534 "$u"; before=$(for n in $left; do at $n files; done)
    AS=(setpriv --reuid 65534 --regid 65534 --clear-groups env HOME="$u" XDG_RUNTIME_DIR="$u")
    BRIDGE=$u/bridge run $e -display $N
    check "$e, a dead server's socket file on :$N that is another user's: -display $N refuses with exit 1 (got: $GOT)" test "$GOT" = "exit 1"
    check "  ...says why" said "user 0's X server left its socket file /tmp/\.X11-unix/X$N, which only"; stop
    from $((N + 1)); BRIDGE=$u/bridge run $e; AS=()
    check "$e, such files on$left: takes :$N (got: $GOT)" test "$GOT" = $N; log
    check "  ...the files are as they were" test "$before" = "$(for n in $left; do at $n files; done)"
    stop; rm -rf "$u"; for n in $left; do rm -f "/tmp/.X11-unix/X$n"; done   # (ours)
  else echo "skip another user's socket file: not root, or no setpriv here"; fi

  echo "== engine $e, two at once"
  bad=0; for i in 1 2 3 4 5; do both $e; two_numbers || { bad=$((bad + 1)); echo "     | round $i: $G1, $G2"; }; stop2; done
  check "$e: two started together get two numbers, in each of five rounds (wrong: $bad)" test $bad = 0
  next; both $e -display $N; check "$e: two started together with -display $N: one serves it, the other refuses (got: $G1, $G2)" one_refused; stop2
  [ $e != builtin ] || continue   # (what follows is about the X server it starts, and it starts none)
  elsewhere $e; rm -f "$HOME/came"; both $e -xserver "$XS"
  check "$e: two that don't see each other's abstract socket get two numbers (got: $G1, $G2)" two_numbers; stop2
  next; rm -f "$HOME/came"; both $e -xserver "$XS" -display $N
  check "$e: two such with -display $N: one serves it, the other refuses (got: $G1, $G2)" one_refused
  check "  ...X clients reach the one that serves" answers; stop2
  next; rm -f "$HOME/came"; start $e -xserver "$XS" -display $N; B=$P l=$LOG; until_ test -e "$HOME/came"; start builtin -display $N; B2=$P
  outcome "$l" $B; G1=$GOT; outcome "$LOG" $B2; G2=$GOT
  check "$e: ...and a built-in one started on :$N while that X server starts refuses (got: $G1, $G2)" test "$G1 $G2" = "$N exit 1"
  check "  ...X clients reach the one that serves" answers; stop2

  echo "== engine $e, a server that comes while the bridge starts"
  for b in wlr gnome; do
    [ $b = wlr ] || [ $GNOME = 1 ] || { echo "skip the gnome backend: no dbus-daemon or no python3-gi here"; continue; }
    next; gap $e $b -nolisten local
    check "$e, $b, a server took :$N while the bridge waited: refuses with exit 1 (got: $GOT)" test "$GOT" = "exit 1"
    check "  ...says why" said "lock file /tmp/\.X$N-lock names process $HOLDER \(Xvfb\)"
    log
    check "  ...the holder's lock and socket are as they were" test "$BEFORE" = "$(files)"
    check "  ...X clients still reach that server" marked; endgap
    next; gap $e $b; check "$e, $b, nobody took :$N while the bridge waited: serves it (got: $GOT)" test "$GOT" = $N; endgap
  done
  # as late as can be: when the bridge has looked and its X server starts
  from 0; export RIVAL=$N; from $((N + 1)); rival $e; run $e -xserver "$XS"
  check "$e, somebody takes :$RIVAL as the X server starts: takes the next number, $N (got: $GOT)" test "$GOT" = $N
  check "  ...and the other server keeps :$RIVAL" bash -c 'kill -0 $1 && grep -q " $1\$" /tmp/.X$2-lock' _ "$(cat "$HOME/rival")" $RIVAL
  log; stop; kill $(cat "$HOME/rival"); at $RIVAL gone
  next; rival $e; run $e -xserver "$XS" -display $N
  check "$e, -display $N, somebody takes it as the X server starts: refuses with exit 1 (got: $GOT)" test "$GOT" = "exit 1"
  check "  ...says why" said "lock file /tmp/\.X$N-lock names process $(cat "$HOME/rival") \(Xvfb\)"
  log; stop; kill $(cat "$HOME/rival"); gone
  # an X server that can't start at all is not tried on every number there is
  xserver $e <<<'echo >>"$HOME/tries"; exit 1'; rm -f "$HOME/tries"; run $e -xserver "$XS"; tries=$(wc -l <"$HOME/tries")
  check "$e, an X server that can't start: exits with 1 (got: $GOT) after three tries at most ($tries)" test "$GOT" = "exit 1" -a "$tries" -le 3
  stop
done
echo "run_display_in_use.sh: $PASS passed, $FAILN failed (logs: $OUT)"
[ $FAILN = 0 ]
