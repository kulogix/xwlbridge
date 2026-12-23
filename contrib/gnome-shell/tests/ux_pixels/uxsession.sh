#!/bin/bash
# uxsession.sh BRIDGE S light|dark OUT: one V0a cell (run_ux_pixels.sh runs them all), in its own headless
# gnome-shell 50 under the caller's dbus-run-session, with UXAN=<the uxan binary> in the environment.
#
# The shell runs the uxprobe extension (window list, screenshots, window actions) and xwlbridge-windows, on a
# solid #00ff00 wallpaper (a colour Adwaita never paints), with the Adwaita colour scheme given, at monitor scale S,
# with a settings portal (uxportal.py) and a keyboard on the seat (ct_input.py) as on a GNOME desktop.
# Three windows show the same uxpattern pixels, W x H logical px of content each (UX_W x UX_H, default 360 x 240;
# 360 is libadwaita's minimum window width):
#   uxpat-bri  uxpattern.py (W*S x H*S X px) on the bridge's own Xvnc (-engine xvnc -showwindows, WAYLAND_DEBUG=client),
#              on the first X display from :20 on that no server holds
#   uxnat      uxnative.py: a libadwaita window whose content is the same pattern at S (R for the frame)
#   uxpat-ref  uxpattern.py on GNOME's own Xwayland, in mutter's frame (R for input; W*xs x H*xs X px, xs = the
#              Xwayland screen's px per logical px)
# Each window is placed by the probe, activated and shot with a 40 logical px border (bri.png, nat.png, ref.png).
# Then uxpat-bri's and uxpat-ref's targets are clicked where the shots show them (uxan points), by real input: libei
# through mutter's RemoteDesktop ConnectToEIS (ct_input.py): first the centre target pressed right as the pointer
# enters from the wallpaper, then the 3 x 3 grid with the pointer resting 150 ms on each target; the clients log what
# they got. Then uxpat-bri is maximised and, once it has painted at its new size, the top 80 logical px of the
# maximised window are shot (max.png). Everything is written to OUT, and OUT/scenario.txt
# says what is where (uxan run OUT reads it). Exit status: 0 when the session ran to the end (the checks are uxan's).
# At its end it stops what it started and nothing else: its processes by pid (each started directly, not in a
# subshell that would leave it running), the bridge's and the shell's X servers as their children, and an X lock file
# only when it names one of those processes and that process is gone (uxsession_cleanup_test.sh checks this).
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/../xsockets.sh"
TESTS=$(cd "$HERE/.." && pwd)
BRIDGE=${1:?usage: uxsession.sh BRIDGE S light|dark OUT}; S=${2:?}; SCHEME=${3:?}; OUT=${4:?}
UXAN=${UXAN:?UXAN=<the uxan binary>}
W=${UX_W:-360}; H=${UX_H:-240}; MON=${UX_MON:-2560x1600}
export PYTHONDONTWRITEBYTECODE=1
for t in gnome-shell Xvnc python3 gsettings dbus-daemon; do
  command -v $t >/dev/null || { echo "uxsession.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "uxsession.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "uxsession.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
mkdir -p "$OUT"
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
unset WAYLAND_DISPLAY DISPLAY
export UXPROBE_OUT=$OUT
PIDS=""; BP=""; SP=""; XP=""; XD=""; GD=""
# the X lock files (/tmp/.XN-lock, a server's pid) that a server of this session left when it was killed: mutter
# writes the shell's pid into the locks of its two X displays (the public one and the one for its own services), an
# Xvnc its own pid. Each goes, with its socket, only when it names one of the cell's processes and that process is
# gone: never another server's.
drop_locks() {  # drop_locks PIDS...
  local f n p
  for f in /tmp/.X*-lock; do
    [ -f "$f" ] || continue
    n=${f#/tmp/.X}; n=${n%-lock}; p=$(tr -dc 0-9 <"$f")
    [ -n "$p" ] || continue
    case " $* " in *" $p "*) ;; *) continue ;; esac
    kill -0 "$p" 2>/dev/null && continue
    rm -f "$f" "/tmp/.X11-unix/X$n"
  done
  # the bridge's display had no server when the cell chose it, and its Xvnc takes no lock (-displayfd): its socket
  # goes once nothing listens on it
  if [ -n "$XD" ] && [ -S "/tmp/.X11-unix/X$XD" ] && [ -r /proc/net/unix ] &&
    ! awk -v p="/tmp/.X11-unix/X$XD" '$NF == p {f = 1} END {exit !f}' /proc/net/unix; then
    rm -f "/tmp/.X11-unix/X$XD"
  fi
}
cleanup() {
  local xv=""
  touch "$OUT/stop"; sleep 0.3
  # the bridge's children (its Xvnc, which it also stops on exit) are found before the bridge goes
  [ -n "$BP" ] && xv=$(pgrep -P "$BP" | tr '\n' ' ')
  kill $PIDS 2>/dev/null; sleep 0.5
  kill $xv $XP 2>/dev/null; sleep 0.3
  kill -9 $PIDS $xv $XP 2>/dev/null
  wait $PIDS 2>/dev/null   # (reaped: a zombie still answers kill -0)
  sleep 0.2
  drop_locks $PIDS $xv $XP
  rm -rf "$HOME" "$XDG_RUNTIME_DIR"
}
trap cleanup EXIT
log() { echo "[$(date +%T)] $*" | tee -a "$OUT/session.log"; }
die() { log "ABORT: $*"; echo "aborted=$*" >>"$OUT/scenario.txt"; exit 3; }
py() { python3 -B "$@"; }
desk() { py "$HERE/uxdesk.py" "$OUT/desk.json" "$@"; }
echo 0 >"$OUT/cmd.seq"
cmd() {  # cmd VERB ARGS...: one probe command, waits for its answer (prints it)
  # (counted in a file: in a $(cmd ...) a variable counts for that subshell only, and the next command took the last one's
  # answer for its own)
  local SEQ; SEQ=$(($(<"$OUT/cmd.seq") + 1)); echo "$SEQ" >"$OUT/cmd.seq"
  echo "$SEQ $*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"
  for _ in $(seq 200); do
    if [ -e "$OUT/cmd.done" ] && read -r s r <"$OUT/cmd.done" && [ "$s" = "$SEQ" ]; then echo "$r"; return 0; fi
    sleep 0.05
  done
  echo timeout; return 1
}
waitfor() {  # waitfor TRIES CMD...: until CMD prints "yes" (0.1 s apart)
  local n=$1; shift
  for _ in $(seq "$n"); do [ "$("$@" 2>/dev/null)" = yes ] && return 0; sleep 0.1; done; return 1
}
win() { desk win "$1"; }   # id x y w h max focus
SHOTS=""
shot() {  # shot NAME X Y W H (logical): NAME.png
  local r; r=$(cmd shot "$OUT/$1.png" "$2" "$3" "$4" "$5")
  [ "$r" = ok ] && [ -s "$OUT/$1.png" ] || log "shot $1: $r, and no picture"
  SHOTS="$SHOTS${SHOTS:+;}$1=$1.png@$2,$3,$4,$5"
}
STATES=""
state() { cp "$OUT/desk.json" "$OUT/desk-$1.json"; STATES="$STATES${STATES:+;}$1=desk-$1.json"; }

# ---- the shell --------------------------------------------------------------------------------------------------
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/uxprobe@xwlbridge"
cp "$HERE/uxprobe.js" "$EX/uxprobe@xwlbridge/extension.js"
echo '{"uuid": "uxprobe@xwlbridge", "name": "uxprobe", "description": "V0a pixel harness probe", "shell-version": ["49", "50"]}' \
  >"$EX/uxprobe@xwlbridge/metadata.json"
cp -r "$TESTS/../xwlbridge-windows@xwlbridge" "$EX/"
py "$HERE/uxwall.py" "$OUT/wall.png" 64x64
# a scratch bus in the system bus's place (a container has none; on a host the cell must not use the real one), in
# the foreground so that cleanup stops it by its pid
dbus-daemon --session --nofork --print-address=3 3>"$XDG_RUNTIME_DIR/system-bus" & PIDS="$PIDS $!"
for _ in $(seq 50); do [ -s "$XDG_RUNTIME_DIR/system-bus" ] && break; sleep 0.1; done
DBUS_SYSTEM_BUS_ADDRESS=$(head -1 "$XDG_RUNTIME_DIR/system-bus"); export DBUS_SYSTEM_BUS_ADDRESS
[ -n "$DBUS_SYSTEM_BUS_ADDRESS" ] || die "the scratch system bus did not start"
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['uxprobe@xwlbridge', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter experimental-features "['scale-monitor-framebuffer']" 2>/dev/null
for k in picture-uri picture-uri-dark; do gsettings set org.gnome.desktop.background $k "file://$OUT/wall.png"; done
gsettings set org.gnome.desktop.background picture-options 'stretched'
gsettings set org.gnome.desktop.background primary-color '#00ff00'
gsettings set org.gnome.desktop.background color-shading-type 'solid'
gsettings set org.gnome.desktop.interface color-scheme "$([ "$SCHEME" = dark ] && echo prefer-dark || echo default)"
# the user's session: Ubuntu's Yaru theme with the orange accent (the header palette of the bridge and of GNOME's
# own X11 frames follows gtk-theme)
gsettings set org.gnome.desktop.interface gtk-theme 'Yaru'
gsettings set org.gnome.desktop.interface accent-color 'orange' 2>/dev/null
gsettings set org.gnome.desktop.interface enable-animations false
# no hot corner: the pointer of a headless session starts in it, and its barriers held the first motions at the screen's
# edge, so the first press meant for a window went to the top bar
gsettings set org.gnome.desktop.interface enable-hot-corners false
# no banner over the windows (a headless shell without GDM announces that it cannot lock the screen)
gsettings set org.gnome.desktop.notifications show-banners false
gsettings set org.gnome.desktop.screensaver lock-enabled false
gsettings set org.gnome.desktop.lockdown disable-lock-screen true
# the settings portal every GNOME desktop runs (xdg-desktop-portal-gnome), which the bridge's decorations and
# libadwaita read the colour scheme from
python3 -B "$HERE/uxportal.py" >"$OUT/portal.out" 2>&1 & PIDS="$PIDS $!"
# a GNOME session's shell: mutter's X11 frames load libadwaita (mutter src/frames/main.c), as on the user's desktop
XDG_CURRENT_DESKTOP=GNOME gnome-shell --headless --wayland --virtual-monitor "$MON" >"$OUT/shell.log" 2>&1 & SP=$!; PIDS="$PIDS $SP"
for _ in $(seq 150); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
waitfor 300 desk ready || die "the shell did not start (no probe or still starting)"
py "$HERE/uxscale.py" "$S" >>"$OUT/session.log" 2>&1
waitfor 100 eval '[ "$(desk scale)" = "$S" ] && echo yes' || die "scale $S not applied ($(desk scale))"
sleep 1
log "shell up: scale $(desk scale), monitor $(desk mon), work area $(desk work)"
# a keyboard on the seat for the whole session, as on any desktop (a headless shell has none until a RemoteDesktop
# session adds one; without it no window gets the keyboard focus that a focused window's header shows)
python3 -B "$TESTS/ct_input.py" sleep 1200000 >>"$OUT/input.log" 2>&1 & PIDS="$PIDS $!"
sleep 1

# ---- R: uxpattern on GNOME's own Xwayland (a child of gnome-shell) ---------------------------------------------
GA=
for _ in $(seq 100); do
  XP=$(pgrep -P "$SP" -x Xwayland | head -1)
  if [ -n "$XP" ]; then
    read -r GD GA <<<"$(tr '\0' '\n' </proc/"$XP"/cmdline | awk '/^:[0-9]+$/{d=$0} /mutter-Xwaylandauth/{a=$0} END{print d, a}')"
    [ -n "$GD" ] && break
  fi
  sleep 0.1
done
[ -n "$GD" ] || die "GNOME's Xwayland did not start"
XSW=$(env -u WAYLAND_DISPLAY DISPLAY="$GD" XAUTHORITY="$GA" python3 -B -c 'from Xlib import display; print(display.Display().screen().width_in_pixels)')
# the session's XSETTINGS on GNOME's own Xwayland, as gnome-settings-daemon gives a session (the frames client's
# fonts and theme), when the image has it
if [ -x /usr/libexec/gsd-xsettings ]; then
  env -u WAYLAND_DISPLAY DISPLAY="$GD" XAUTHORITY="$GA" /usr/libexec/gsd-xsettings >"$OUT/gsd-xsettings.log" 2>&1 & PIDS="$PIDS $!"
  sleep 1
fi
read -r _ _ MW _ <<<"$(desk mon)"
XS=$(( (XSW + MW / 2) / MW )); [ "$XS" -ge 1 ] || XS=1
log "GNOME's Xwayland $GD: X screen $XSW px wide over $MW logical: xs = $XS"
env -u WAYLAND_DISPLAY DISPLAY="$GD" XAUTHORITY="$GA" python3 -B "$HERE/uxpattern.py" --title uxpat-ref --w $((W * XS)) --h $((H * XS)) \
  --log "$OUT/ref-uxpat.log" --clicklog "$OUT/ref-clicks.jsonl" --stop "$OUT/stop" >"$OUT/ref-uxpat.out" 2>&1 & PIDS="$PIDS $!"

# ---- B: uxpattern through the bridge ------------------------------------------------------------------------------
# the bridge's X display: the first from :20 on with no lock file, no socket and no abstract socket (another server's).
# The cell must choose it: an X server started with -displayfd, as the bridge starts its engine, takes no lock and
# heeds none (the X server's os/utils.c: -displayfd sets nolock), so on a display another server holds it would take
# over that server's socket path.
for n in $(seq 20 99); do
  [ -e "/tmp/.X$n-lock" ] || [ -e "/tmp/.X11-unix/X$n" ] && continue
  awk -v p="@/tmp/.X11-unix/X$n" '$NF == p {f = 1} END {exit !f}' /proc/net/unix 2>/dev/null && continue
  XD=$n; break
done
[ -n "$XD" ] || die "no free X display from :20 to :99"
log "the bridge's X display :$XD"
WAYLAND_DEBUG=client "$BRIDGE" -verbose -engine xvnc -display "$XD" -backend gnome -showwindows -nowrap \
  >"$OUT/bridge.log" 2>&1 & BP=$!; PIDS="$PIDS $BP"
bridge_up "$XD"
sleep 2
env -u WAYLAND_DISPLAY DISPLAY=":$XD" python3 -B "$HERE/uxpattern.py" --title uxpat-bri --w $((W * S)) --h $((H * S)) --x 100 --y 100 \
  --log "$OUT/bri-uxpat.log" --clicklog "$OUT/bri-clicks.jsonl" --stop "$OUT/stop" >"$OUT/bri-uxpat.out" 2>&1 & PIDS="$PIDS $!"

# ---- N: the native libadwaita window -----------------------------------------------------------------------------
python3 -B "$HERE/uxnative.py" --title uxnat --w "$W" --h "$H" --scheme "$SCHEME" --log "$OUT/nat.log" --stop "$OUT/stop" \
  >"$OUT/nat.out" 2>&1 & PIDS="$PIDS $!"

for t in uxpat-bri uxnat uxpat-ref; do
  waitfor 200 eval "[ -n \"\$(win $t)\" ] && echo yes" || die "$t did not appear on the desktop"
done
sleep 1
# the places (logical px): the bridged and the native window side by side, R under the bridged one, 90-110 px apart
# (room for the shadows and the shots' 40 px border; it all fits the 1280 x 800 logical px of 2560 x 1600 at S=2)
# (the bridge's header height, from its log: GNOME's own X11 title bar, 37 at the default font)
HDR=$(grep -o 'framed (header [0-9]* logical px' "$OUT/bridge.log" | head -1 | grep -o '[0-9][0-9]*'); HDR=${HDR:-37}
BX=50; NX=$((BX + W + 110)); RX=$BX; Y0=80; RY=$((Y0 + H + HDR + 90))
place() {  # place TITLE X Y
  local id; for _ in $(seq 20); do
    read -r id _ <<<"$(win "$1")"; cmd move "$id" "$2" "$3" >/dev/null; sleep 0.3
    read -r _ x y _ <<<"$(win "$1")"; [ "$x,$y" = "$2,$3" ] && return 0
  done; return 1; }
place uxpat-bri $BX $Y0 || die "cannot place uxpat-bri at $BX,$Y0: $(win uxpat-bri)"
place uxnat $NX $Y0 || die "cannot place uxnat at $NX,$Y0: $(win uxnat)"
place uxpat-ref $RX $RY || die "cannot place uxpat-ref at $RX,$RY: $(win uxpat-ref)"
sleep 1.5
state gate
log "placed: bri [$(win uxpat-bri)] nat [$(win uxnat)] ref [$(win uxpat-ref)]"
framed() {  # framed TITLE NAME: activate it, wait for the focus, shoot it with a 40 px border
  local id x y w h
  read -r id x y w h _ <<<"$(win "$1")"
  cmd activate "$id" >/dev/null
  waitfor 50 eval "[ \"\$(win $1 | cut -d' ' -f7)\" = 1 ] && echo yes" || log "$1 did not take the focus"
  sleep 1.2
  state "$2"
  shot "$2" $((x - 40)) $((y - 40)) $((w + 80)) $((h + 80))
}
framed uxpat-bri bri
framed uxnat nat
framed uxpat-ref ref
log "framed shots taken"

# ---- the clicks: each window's 3 x 3 targets where its shot shows them --------------------------------------------
: >"$OUT/click-points.txt"
clicks() {  # clicks TITLE NAME CLIENT_W CLIENT_H K (K: shot px per client px)
  local id x y w h pts
  read -r id x y w h _ <<<"$(win "$1")"
  cmd activate "$id" >/dev/null; sleep 0.8
  pts=$("$UXAN" points "$OUT/$2.png" "$3" "$4" "$5" "$S" $((x - 40)) $((y - 40))) || { log "uxan points $2: $pts"; return 1; }
  # first the centre target (cell 4) pressed right as the pointer enters from the wallpaper (no hover: a touch tap,
  # a remote viewer's click), then each target with the pointer resting on it 150 ms before the press
  echo "$pts" | awk -v who="$2" '$1 == 4 {print who, "enter", $2, $3}' >>"$OUT/click-points.txt"
  echo "$pts" | sed "s/^/$2 /" >>"$OUT/click-points.txt"
  py "$TESTS/ct_input.py" move $((x - 20)) $((y - 20)) sleep 400 \
    $(echo "$pts" | awk '$1 == 4 {printf "move %d %d click 1 sleep 400 ", $2, $3}') \
    $(echo "$pts" | awk '{printf "move %d %d sleep 150 click 1 sleep 250 ", $2, $3}') >>"$OUT/input.log" 2>&1 ||
    log "ct_input.py failed for $1 (see input.log)"
  sleep 1
}
clicks uxpat-bri bri $((W * S)) $((H * S)) 1
clicks uxpat-ref ref $((W * XS)) $((H * XS)) $((S / XS))
log "clicks: bri $(wc -l <"$OUT/bri-clicks.jsonl" 2>/dev/null || echo 0), ref $(wc -l <"$OUT/ref-clicks.jsonl" 2>/dev/null || echo 0)"

# ---- maximised ---------------------------------------------------------------------------------------------------
read -r BID _ <<<"$(win uxpat-bri)"
cmd activate "$BID" >/dev/null
log "maximise uxpat-bri: $(cmd max "$BID")"
waitfor 100 eval "[ \"\$(win uxpat-bri | cut -d' ' -f6)\" = 1 ] && echo yes" || log "uxpat-bri did not maximise"
read -r _ _ _ mw mh _ <<<"$(win uxpat-bri)"
# the client has painted at its maximised size, the frame less the header (GNOME's own Xwayland keeps a maximised
# X11 window's title bar): then the bridge has a frame of it to show
painted() { py -c 'import json,sys; p=[json.loads(l) for l in open(sys.argv[1]) if "\"paint\"" in l]; print("yes" if p and (p[-1]["w"], p[-1]["h"]) == (int(sys.argv[2]), int(sys.argv[3])) else "no")' "$OUT/bri-uxpat.log" "$@"; }
waitfor 100 painted $((mw * S)) $(((mh - HDR) * S)) || log "uxpat-bri did not paint at its maximised size $((mw * S))x$(((mh - HDR) * S))"
sleep 1.5
state max
read -r _ mx my mw mh _ <<<"$(win uxpat-bri)"
shot max "$mx" "$my" "$mw" 80
MAXC=$(py -c 'import json,sys; p=[json.loads(l) for l in open(sys.argv[1]) if "\"paint\"" in l]; print("%dx%d %d" % (p[-1]["w"], p[-1]["h"], p[-1]["n"]))' "$OUT/bri-uxpat.log")
log "maximised: frame $mx,$my ${mw}x$mh, the client's last paint $MAXC"
ALIVE=0; kill -0 "$BP" 2>/dev/null && ALIVE=1
touch "$OUT/stop"; sleep 0.5

# ---- the scenario -----------------------------------------------------------------------------------------------
cat >"$OUT/scenario.txt" <<E
name=$(basename "$OUT")
scale=$S
scheme=$SCHEME
content=${W}x$H
xs=$XS
shots=$SHOTS
states=$STATES
clicks=bri=bri-clicks.jsonl;ref=ref-clicks.jsonl
click_points=click-points.txt
max_client=${MAXC% *}
max_frame=${MAXC#* }
shell_log=shell.log
bridge_log=bridge.log
bridge_alive=$ALIVE
E
log "session done (bridge alive: $ALIVE)"
