#!/bin/bash
# The suites here leave other X servers' sockets and lock files alone. With a running X server on one display, one
# without a lock file on another (as the bridge's stock engines run theirs) and what a dead one left on a third, every run_*.sh that starts a gnome-shell is run up to that point (a stand-in for
# gnome-shell stops the suite there; the suites prepare their X displays before it), and the X files must then be the
# same files. Also checks xsockets.sh: only the running servers' displays count as up, and the bridge's once it says so.
# TESTS=dir takes the suites from another checkout's contrib/gnome-shell/tests.
#
# In a container only (it makes X files at their real paths, and a suite that fails this test deletes them), with what
# the suites need (gnome-shell, the X servers, python3-xlib, ...):
#
#   docker run --rm --network none -v "$PWD":/src:ro IMAGE bash /src/contrib/gnome-shell/tests/xsockets_test.sh
#
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd); TESTS=${TESTS:-$HERE}
. "$HERE/xsockets.sh"
[ -e /.dockerenv ] || [ -e /run/.containerenv ] || {
  echo "xsockets_test.sh: not in a container (Docker or Podman): refusing" >&2; exit 2; }
for t in Xvfb python3 dbus-run-session gnome-shell; do command -v $t >/dev/null || { echo "xsockets_test.sh: $t is not installed here" >&2; exit 2; }; done
T=$(mktemp -d); X=""; trap 'kill $X 2>/dev/null; rm -rf "$T"' EXIT
PASS=0 FAILN=0 SKIP=""
check() { local name=$1; shift; if "$@"; then PASS=$((PASS + 1)); echo "ok   $name"; else FAILN=$((FAILN + 1)); echo "FAIL $name"; fi; }

LIVE=97 NOLOCK=96 DEAD=98
# (two X servers that start together must not both have to make it)
[ -d /tmp/.X11-unix ] || { mkdir -p /tmp/.X11-unix && chmod 1777 /tmp/.X11-unix; }
xfiles() { stat -c '%n %i' /tmp/.X11-unix/X* /tmp/.X*-lock 2>/dev/null; }
setup() {  # running X servers on :$LIVE and, without a lock, :$NOLOCK; a dead one's socket and lock on :$DEAD
  kill $X 2>/dev/null; wait $X 2>/dev/null
  Xvfb ":$LIVE" -screen 0 64x64x24 -nolisten tcp >"$T/xvfb.log" 2>&1 & X=$!
  Xvfb ":$NOLOCK" -displayfd 1 -screen 0 64x64x24 -nolisten tcp >"$T/xvfb2.log" 2>&1 & X="$X $!"
  for _ in $(seq 100); do x_up $LIVE && x_up $NOLOCK && break; sleep 0.1; done
  rm -f "/tmp/.X11-unix/X$DEAD" "/tmp/.X$DEAD-lock"
  python3 -B -c 'import socket, sys; s = socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen()' "/tmp/.X11-unix/X$DEAD"
  sleep 0 & local gone=$!; wait $gone; printf '%10d\n' $gone >"/tmp/.X$DEAD-lock"
}
setup
check "x_up: the running servers' displays" bash -c '. "$1"; x_up "$2" && x_up "$3" && [ ! -e "/tmp/.X$3-lock" ]' _ "$HERE/xsockets.sh" $LIVE $NOLOCK
check "  ...not the dead one's, though its socket file is there" bash -c '. "$1"; [ -S "/tmp/.X11-unix/X$2" ] && ! x_up "$2"' _ "$HERE/xsockets.sh" $DEAD
check "  ...nor a display whose number it begins with" bash -c '. "$1"; ! x_up 9' _ "$HERE/xsockets.sh"
check "x_listening lists the running ones alone" test "$(x_listening | tr '\n' ' ')" = "X$NOLOCK X$LIVE "
echo "xwlbridge: xvfb: /usr/bin/Xvnc serving display :$LIVE (1920x1080); X clients need the cookie" >"$T/bridge.log"
check "bridge_up: the display the bridge's log says it serves" bridge_up $LIVE "$T/bridge.log" 0
echo "xwlbridge: serving X display :$LIVE" >"$T/bridge.log"
check "  ...the built-in engine's line too" bridge_up $LIVE "$T/bridge.log" 0
check "  ...no other, listened on or not, nor one whose number it begins with" \
  bash -c '. "$1"; for n in "$2" 9; do bridge_up "$n" "$3" 0 2>/dev/null && exit 1; done; exit 0' _ "$HERE/xsockets.sh" $NOLOCK "$T/bridge.log"
(sleep 1; echo "xwlbridge: serving X display :$NOLOCK" >>"$T/bridge.log") &
check "  ...and it waits for the line" bridge_up $NOLOCK "$T/bridge.log" 20

mkdir "$T/bin"; printf '#!/bin/sh\nexit 0\n' >"$T/bin/xwlbridge"
cat >"$T/bin/gnome-shell" <<'EOS'
#!/bin/bash
[ "${1:-}" = --version ] && { echo "GNOME Shell 50.1"; exit 0; }
: >"$REACHED"; kill -TERM $PPID
EOS
chmod 755 "$T/bin"/*
export REACHED=$T/reached
for f in "$TESTS"/run_*.sh; do
  s=${f##*/}
  # (run_deb_flow.sh installs a package and adds users; it is for a container of its own)
  [ "$s" = run_deb_flow.sh ] || ! grep -q 'gnome-shell --headless' "$f" && continue
  args=(); grep -qE '^BRIDGE=\$\{1' "$f" && args=("$T/bin/xwlbridge"); grep -qE '^ENGINE=\$\{2:\?' "$f" && args+=(xvfb)
  grep -qE '^BUNDLE=\$\{1' "$f" && continue   # (run_install_flow.sh installs a bundle first)
  setup; before=$(xfiles); rm -f "$REACHED"
  OUT=$T/out.$s PATH="$T/bin:$PATH" timeout -k 5 60 dbus-run-session -- bash "$f" "${args[@]}" >"$T/log" 2>&1
  after=$(xfiles); why=$(diff <(echo "$before") <(echo "$after") | grep '^[<>]' | tr '\n' ' ')
  check "$s: every X file is as it was${why:+ ($why)}" test -z "$why"
  if [ -e "$REACHED" ]; then x_up $LIVE && x_up $NOLOCK || check "  ...the running servers still listen" false
  elif grep -q "is not installed here" "$T/log"; then SKIP="$SKIP $s"; echo "skip   ...it stopped before its gnome-shell: $(tail -n 1 "$T/log" | cut -c1-160)"
  else check "  ...it got as far as its gnome-shell" false; tail -3 "$T/log" | cut -c1-240 | sed 's/^/     | /'; fi
done
rm -f "/tmp/.X11-unix/X$DEAD" "/tmp/.X$DEAD-lock"
echo "xsockets_test.sh: $PASS passed, $FAILN failed${SKIP:+; stopped early for want of a tool:$SKIP}"
[ $FAILN = 0 ]
