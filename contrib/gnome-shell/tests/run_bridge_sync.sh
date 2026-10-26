#!/bin/bash
# The bridge's window sync end to end: a headless gnome-shell (GNOME 49/50) with xwlbridge-windows@xwlbridge and a
# probe extension (reports the desktop windows, moves/raises/maximises one on request), the bridge given as $1
# with -showwindows on an Xvnc engine, and X clients (xlogo, xeyes) driven from the X side (bridge_sync_x.py).
# MODE (second argument): sync (default) checks the sync of decorated windows (the bridge's frame around each X
# window: the desktop's frame rectangle is the content plus the header on top and the resize margin on the other
# sides, measured from both sides and checked against the _NET_FRAME_EXTENTS the bridge declares); sync-nodecorations
# runs the same checks with -nodecorations (the desktop window is the X window); off runs with
# XWLBRIDGE_WINDOWS_EXTENSION=off and checks the 0.1.2 behaviour; nofit plugs a second monitor in after the bridge
# started on Xvfb, whose X screen cannot grow: the layout no longer fits it, so the geometry sync goes off while
# window state (keep-above, attention, activation) still follows the desktop. ENGINE picks the engine (xvnc, or
# xvfb; nofit: xvfb, or ENGINE_NOFIT); BRIDGE_ARGS are appended to the bridge's arguments.
# Run it in a container or VM with gnome-shell, Xvnc or Xvfb, xlogo, xeyes, xdotool and python3-xlib,
# never inside your own desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_bridge_sync.sh /xwlbridge sync
#
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_bridge_sync.sh /path/to/xwlbridge [sync|sync-nodecorations|off|nofit]}; MODE=${2:-sync}
case $MODE in sync|off|nofit) DECOR=() ;; sync-nodecorations) DECOR=(-nodecorations) ;;
  *) echo "run_bridge_sync.sh: unknown mode $MODE" >&2; exit 2 ;; esac
MONITORS="--virtual-monitor 1280x720"; ENGINE=${ENGINE:-xvnc}; BRIDGE_ARGS=${BRIDGE_ARGS:-}
[ "$MODE" = nofit ] && { MONITORS="$MONITORS --virtual-monitor 1024x768"; ENGINE=${ENGINE_NOFIT:-xvfb}; }
case $ENGINE in xvnc) XSERVER=Xvnc ;; xvfb) XSERVER=Xvfb ;; *) echo "run_bridge_sync.sh: ENGINE is xvnc or xvfb" >&2; exit 2 ;; esac
for t in gnome-shell $XSERVER xlogo xeyes xdotool python3; do
  command -v $t >/dev/null || { echo "run_bridge_sync.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_bridge_sync.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_bridge_sync.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=$(mktemp -d); unset WAYLAND_DISPLAY DISPLAY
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
            const wins = global.display.sort_windows_by_stacking(global.get_window_actors().map(a => a.meta_window));
            GLib.file_set_contents('$OUT/desk.jsonl', wins.map(w => { const r = w.get_frame_rect();
                return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
                    above: w.is_above(), attention: w.demands_attention, focus: w.has_focus()}); }).join('\n') + '\n');
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (ok) {
                    GLib.unlink('$OUT/cmd');
                    const [verb, title, a, b] = new TextDecoder().decode(c).trim().split(' ');
                    const w = wins.find(w => w.get_title() === title);
                    if (w && verb === 'move') w.move_frame(true, +a, +b);
                    if (w && verb === 'raise') w.activate(global.get_current_time());
                    if (w && verb === 'max') w.maximize();
                    if (w && verb === 'above') w.make_above();
                    if (w && verb === 'unabove') w.unmake_above();
                }
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() { GLib.source_remove(this._id); }
}
J
# gnome-shell needs a system bus; an empty private one will do
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
# both at startup, the probe first: two quick EnableExtension calls race on this key, and disabling an
# extension disables the ones enabled after it too
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# shellcheck disable=SC2086 # MONITORS is a word list
gnome-shell --headless --wayland $MONITORS >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
[ "$MODE" = off ] && export XWLBRIDGE_WINDOWS_EXTENSION=off
# nofit: the bridge's Xvfb gets the first monitor's size; a keyboard for the desktop (a headless shell has none,
# so no window would ever get the keyboard)
if [ "$MODE" = nofit ]; then
  env -u WAYLAND_DISPLAY python3 "$HERE/monitors.py" 1 >>"$OUT/run_monitors.log" 2>&1
  env -u WAYLAND_DISPLAY python3 "$HERE/rd_devices.py" >>"$OUT/run_monitors.log" 2>&1 & PIDS="$PIDS $!"
  sleep 1
fi
# shellcheck disable=SC2086 # BRIDGE_ARGS is a word list
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows "${DECOR[@]}" -nowrap $BRIDGE_ARGS \
  >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
# nofit: the second monitor is plugged in; Xvfb's screen cannot grow to the new layout
[ "$MODE" = nofit ] && { env -u WAYLAND_DISPLAY python3 "$HERE/monitors.py" 2 >>"$OUT/run_monitors.log" 2>&1; sleep 2; }
export DISPLAY=:20
X() { env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" "$@"; }
desk() { X desk "$OUT/desk.jsonl" "$@"; }
order() { X order "$OUT/desk.jsonl" xlogo xeyes; }
# a command for the probe, whole (renamed into place: written in place, the probe could read the file between its
# creation and the write, take it as empty and remove it, and the command was lost)
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 1; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
xpos() { X geom $1 | cut -d, -f1,2; }
dpos() { desk $1 x y; }
# (low enough that a decorated frame clears the top bar)
env -u WAYLAND_DISPLAY xlogo -geometry 210x190+50+100 >/dev/null 2>&1 & PIDS="$PIDS $!"
env -u WAYLAND_DISPLAY xeyes -geometry 150x100 >/dev/null 2>&1 & PIDS="$PIDS $!"
sleep 3
L=$(printf '%#x' "$(env -u WAYLAND_DISPLAY xdotool search --name '^xlogo$' | head -1)")
E=$(printf '%#x' "$(env -u WAYLAND_DISPLAY xdotool search --name '^xeyes$' | head -1)")
xorder() { X stack $L $E | sed "s/$L/xlogo/; s/$E/xeyes/"; }
sends() { grep -c "moved itself: the desktop follows" "$OUT/bridge.log"; }
supported() { X rootatoms _NET_SUPPORTED | tr ' ' '\n' | grep -cx "$@"; }
has_state() { X netstate "$1" | tr ' ' '\n' | grep -cx "$2"; }
ext() { gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m "org.gnome.Shell.Extensions.$1" xwlbridge-windows@xwlbridge >/dev/null; }
# The frame around a shown window's content, from both sides: the desktop's frame rectangle is the X window less FM
# on the left and FH (the header) on top, and 2*FM wider and FH+FM taller (all 0 without decorations).
# fr X Y: the desktop frame's position for content at X,Y; ct X Y: the content's for a frame at X,Y; fsize W H.
frame_of() { local dw dh xw xh; IFS=, read -r dw dh <<<"$(desk "$1" w h)"; IFS=x read -r xw xh <<<"$(X geom "$2" | cut -d, -f3)"
  [[ $dw$dh$xw$xh =~ ^[0-9]+$ ]] && echo "$(( (dw - xw) / 2 )),$(( dh - xh - (dw - xw) / 2 ))" || echo "none"; }
F=$(frame_of xlogo $L); IFS=, read -r FM FH <<<"$F"; [[ $FM$FH =~ ^[0-9]+$ ]] || { FM=0; FH=0; }
echo "the frame around the content: margin $FM, header $FH"
fr() { echo "$(( $1 - FM )),$(( $2 - FH ))"; }
ct() { echo "$(( $1 + FM )),$(( $2 + FH ))"; }
fsize() { echo "$(( $1 + 2 * FM )),$(( $2 + FH + FM ))"; }
dct() { ct $(desk $1 x y | tr , ' '); }   # the content position the desktop's frame of title $1 means
if [ "$MODE" = sync ] || [ "$MODE" = sync-nodecorations ]; then
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  if [ "$MODE" = sync ]; then
    check "decorated: a frame around the content (header, margin)" "$([ "$FH" -gt "$FM" ] && [ "$FM" -gt 0 ] && echo yes)" yes
    check "decorated: _NET_FRAME_EXTENTS is the frame's header" "$(X extents $L)" "0,0,$FH,0"
  else
    check "-nodecorations: the desktop window is the X window" "$F" "0,0"
    check "-nodecorations: no _NET_FRAME_EXTENTS" "$(X extents $L)" none
  fi
  check "the same frame around xeyes" "$(frame_of xeyes $E)" "$FM,$FH"
  # The bridge's rule today: where the client asks (USPosition here, its own moves below) is where its content
  # goes, and the frame goes around it. GNOME's own Xwayland puts the frame there instead (ICCCM win_gravity,
  # NorthWest; mutter's adjust_for_gravity in window-x11.c): a fix for that changes these expectations (fr, ct).
  check "USPosition: xlogo opens at 50,100" "$(xpos $L) $(dpos xlogo)" "50,100 $(fr 50 100)"
  check "xeyes: X follows GNOME's placement" "$(xpos $E)" "$(dct xeyes)"
  X animate $L 300 200 0 0 10; sleep 1
  check "xlogo moves itself: the desktop follows" "$(dpos xlogo)" "$(fr 300 200)"
  X animate $L -100 200 0 0 10; sleep 1
  check "past the edge: the desktop clamps" "$(dpos xlogo)" "0,$(( 200 - FH ))"
  check "past the edge: X is put back" "$(xpos $L)" "$(ct 0 $(( 200 - FH )))"
  cmd move xeyes 600 400
  check "the desktop moves xeyes: X follows" "$(xpos $E)" "$(ct 600 400)"
  N0=$(sends); X animate $L 100 300 10 40 5; sleep 1; N=$(( $(sends) - N0 ))
  check "an animation: the desktop ends where X does" "$(dpos xlogo)" "$(fr 500 300)"
  check "an animation: coalesced (fewer MoveResize than moves)" "$([ $N -ge 2 ] && [ $N -lt 41 ] && echo yes)" yes
  X resize $L 300 250; sleep 1
  check "xlogo resizes itself: the desktop follows" "$(desk xlogo w h)" "$(fsize $(X geom $L | cut -d, -f3 | tr x ' '))"
  cmd raise xeyes
  check "the desktop raises xeyes: X's stacking follows" "$(xorder)" "$(order)"
  cmd raise xlogo
  check "the desktop raises xlogo: X's stacking follows" "$(xorder)" "xeyes xlogo"
  X raise $E; sleep 1
  check "xeyes raises itself without input: X goes back" "$(xorder)" "xeyes xlogo"
  check "... and it demands attention instead" "$(desk xeyes attention)" True
  X raise $E; sleep 0.3; X raise $E; sleep 1
  check "repeats within 3 s are ignored" "$(grep -c 'raises itself again: ignored' "$OUT/bridge.log")" 2
  X above $E; sleep 1
  check "_NET_WM_STATE_ABOVE: above on the desktop" "$(desk xeyes above)" True
  check "_NET_WM_STATE_ABOVE: X's stacking follows" "$(xorder)" "xlogo xeyes"
  gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.gnome.Shell.Extensions.DisableExtension xwlbridge-windows@xwlbridge >/dev/null; sleep 1
  X animate $L 200 150 0 0 10; cmd move xeyes 900 450
  check "extension away: a self-move stays in X" "$(dpos xlogo)" "$(fr 500 300)"
  check "extension away: a desktop move does not reach X" "$(xpos $E)" "$(ct 600 400)"
  gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.gnome.Shell.Extensions.EnableExtension xwlbridge-windows@xwlbridge >/dev/null; sleep 2
  check "extension back: X resyncs to the desktop" "$(xpos $L) $(xpos $E)" "500,300 $(ct 900 450)"
  check "extension back: above kept" "$(desk xeyes above)" True
  cmd max xlogo; sleep 0.5
  check "the desktop maximises xlogo: X is the desktop's rectangle" "$(X geom $L | tr x ,)" "$(desk xlogo x y w h)"
elif [ "$MODE" = nofit ]; then
  # the X screen (Xvfb, 1280x720) does not hold the two monitors: no geometry sync (positions keep the 0.1.2
  # behaviour), but window state needs no coordinates and still follows the desktop both ways
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  check "the second monitor came: the layout does not fit" "$(grep -c 'lies outside the 1280x720 X screen' "$OUT/bridge.log")" 1
  check "_NET_SUPPORTED: activation, keep-above, attention" \
    "$(supported -e _NET_ACTIVE_WINDOW -e _NET_WM_STATE_ABOVE -e _NET_WM_STATE_DEMANDS_ATTENTION)" 3
  check "_NET_SUPPORTED: no work area (geometry is off)" "$(supported -e _NET_WORKAREA -e _GTK_WORKAREAS_D0)" 0
  D0=$(dpos xlogo); X animate $L 300 200 0 0 10; sleep 1
  check "geometry off: a self-move stays in X (0.1.2)" "$(dpos xlogo) $(xpos $L)" "$D0 300,200"
  # xeyes over xlogo on the desktop, with the keyboard (mutter flags attention only on a covered window)
  cmd move xeyes $(dpos xlogo | tr , ' ')
  X0=$(xpos $E); cmd raise xeyes
  check "geometry off: a desktop move does not reach X (0.1.2)" "$(xpos $E)" "$X0"
  check "the desktop's keyboard on xeyes: _NET_ACTIVE_WINDOW" "$(X rootwin _NET_ACTIVE_WINDOW)" "$E"
  X urgent $L; sleep 1
  check "an urgency hint: xlogo demands attention" "$(desk xlogo attention)" True
  cmd raise xlogo
  check "the desktop's keyboard on xlogo: _NET_ACTIVE_WINDOW follows" "$(X rootwin _NET_ACTIVE_WINDOW)" "$L"
  X attention $E; sleep 1
  check "_NET_WM_STATE_DEMANDS_ATTENTION: xeyes demands attention" "$(desk xeyes attention)" True
  check "... and it is in xeyes' _NET_WM_STATE" "$(has_state $E _NET_WM_STATE_DEMANDS_ATTENTION)" 1
  cmd raise xeyes
  check "the desktop's keyboard on xeyes: the attention atom goes" "$(has_state $E _NET_WM_STATE_DEMANDS_ATTENTION)" 0
  X activate $L; sleep 1
  check "_NET_ACTIVE_WINDOW without input: xlogo demands attention instead" "$(desk xlogo attention)" True
  X above $E; sleep 1
  check "_NET_WM_STATE_ABOVE: above on the desktop" "$(desk xeyes above)" True
  check "... and in xeyes' _NET_WM_STATE" "$(has_state $E _NET_WM_STATE_ABOVE)" 1
  cmd above xlogo
  check "Always on Top on the desktop: in xlogo's _NET_WM_STATE" "$(has_state $L _NET_WM_STATE_ABOVE)" 1
  cmd unabove xlogo
  check "... and out of it again" "$(has_state $L _NET_WM_STATE_ABOVE)" 0
  X unabove $E; sleep 1
  check "_NET_WM_STATE_ABOVE removed: no longer above on the desktop" "$(desk xeyes above)" False
  X above $E; sleep 1
  ext DisableExtension; sleep 1
  check "extension away: _NET_SUPPORTED is 0.1.2's" "$(supported -e _NET_ACTIVE_WINDOW -e _NET_WM_STATE_ABOVE)" 0
  check "extension away: no _NET_ACTIVE_WINDOW" "$(X rootwin _NET_ACTIVE_WINDOW)" none
  ext EnableExtension; sleep 2
  check "extension back: _NET_SUPPORTED again" "$(supported -e _NET_ACTIVE_WINDOW -e _NET_WM_STATE_ABOVE)" 2
  check "extension back: above kept" "$(desk xeyes above)" True
  check "geometry off throughout: no MoveResize" "$(sends)" 0
else
  check "extension=off: no sync" "$(grep -c 'window sync with the desktop is off' "$OUT/bridge.log")" 1
  check "extension=off: USPosition is not applied (0.1.2)" "$([ "$(dpos xlogo)" != "$(fr 50 100)" ] && echo yes)" yes
  D0=$(dpos xlogo); X animate $L 300 200 0 0 10; sleep 1
  check "extension=off: a self-move stays in X (0.1.2)" "$(dpos xlogo) $(xpos $L)" "$D0 300,200"
  X0=$(xpos $E); cmd move xeyes 600 400
  check "extension=off: a desktop move does not reach X (0.1.2)" "$(xpos $E)" "$X0"
  check "extension=off: no MoveResize" "$(sends)" 0
fi
echo "run_bridge_sync.sh ($MODE): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
