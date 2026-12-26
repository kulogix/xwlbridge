#!/bin/bash
# No X window waits for the settings portal, and its values come when it does: a headless gnome-shell (GNOME 49/50), the
# bridge given as $1 with -showwindows on the engine given as $2 (xvnc by default), and a settings portal
# (settings_portal.py) that says other values than GSettings, so that an app shows which of the two it has. A bridge is
# started for each case:
#   answers   the portal answers at once: its values, from the first window on
#   hangs     it has its name on the bus but does not answer (a portal that waits for its backend); it answers after
#             LATE seconds (3)
#   starts    the bus starts it, and it does not come up (the bus holds the call for up to 120 s); it comes later
#   refuses   it answers an error and ends; another one comes that answers, and later one with other values again
#   same      as hangs, but with GSettings' own values: nothing is published again when they come
#   nothing   as hangs, and the `gsettings` command does not answer either: the bridge's defaults until the portal does
# In each the first X window must be on the desktop at most SLACK ms (3000; 2000 more for `nothing`) later than with a
# portal that answers, and an app that reads XSETTINGS and the X resources only at its start, and a GTK 3 app, must get
# GSettings' theme, font, text scale and cursor size meanwhile, at the desktop's scale (SCALE, 2). The title bars must
# have the same source, from before the bridge looks at the first window, so that its first frame is right. When the
# portal answers, GTK 3 follows live and an app started then gets its values.
# Run it in a container or VM with gnome-shell, the engine, python3-xlib, python3-dbus and GTK 3 (gi), never inside your
# own desktop session (it refuses to run where a gnome-shell already owns org.gnome.Shell, and it writes a D-Bus service
# file for the portal into the home directory of the session bus):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_settings_portal.sh /xwlbridge xvnc
#
# CASES="hangs same" runs some only (answers always runs first). OUT=dir (an empty one) keeps the logs there. Exit
# status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_settings_portal.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_settings_portal.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell gsettings $ENGBIN python3; do
  command -v $t >/dev/null || { echo "run_settings_portal.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, dbus, gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk' 2>/dev/null ||
  { echo "run_settings_portal.sh: python3-xlib, python3-dbus or GTK 3 for python3 is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_settings_portal.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_settings_portal.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
# the bus's own directory for services (its HOME is the one this script starts with): no portal of the system's
SERVICE=${XDG_DATA_HOME:-${HOME:?}/.local/share}/dbus-1/services/org.freedesktop.portal.Desktop.service
[ ! -e "$SERVICE" ] || { echo "run_settings_portal.sh: $SERVICE is there: refusing (use a scratch session)" >&2; exit 2; }
SCRATCH=$(mktemp -d) || exit 2
export HOME=$SCRATCH/home XDG_RUNTIME_DIR=$SCRATCH/run; mkdir -m 700 "$HOME" "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
CASES=${CASES:-hangs starts refuses same nothing}; LATE=${LATE:-3} SLACK=${SLACK:-3000} SCALE=${SCALE:-2}
P="python3 -B $HERE/settings_portal.py"
PIDS="" BP="" PP="" APPS=""
trap 'kill $APPS $BP $PP $PIDS 2>/dev/null; rm -f "${SERVICE:?}"; rm -rf "${SCRATCH:?}"' EXIT
service() { # $*: the program the bus starts for the portal
  mkdir -p "${SERVICE%/*}"; printf '[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nExec=%s\n' "$*" >"$SERVICE"
  gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus -m org.freedesktop.DBus.ReloadConfig >/dev/null
}
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
# when each window came to the desktop, in monotonic microseconds
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
export default class Probe extends Extension {
    enable() {
        global.window_manager.connectObject('map', (wm, actor) => {
            GLib.file_set_contents('$OUT/shown.' + (actor.meta_window.get_title() ?? 'none').replaceAll('/', '_'),
                '' + GLib.get_monotonic_time());
        }, this);
    }
    disable() { global.window_manager.disconnectObject(this); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
service /bin/false
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
I=org.gnome.desktop.interface
gsettings set $I gtk-theme 'Adwaita-dark'; gsettings set $I font-name 'Sans 12'
gsettings set $I text-scaling-factor 1.5; gsettings set $I cursor-size 48
export SAY='{"gtk-theme": "HighContrast", "font-name": "Sans 14", "text-scaling-factor": 1.25, "cursor-size": 32}'
SAY2='{"gtk-theme": "Adwaita", "font-name": "Sans 10", "text-scaling-factor": 1.0, "cursor-size": 24}'
gnome-shell --headless --wayland --virtual-monitor 1920x1200 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 300); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 300); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
[ "$SCALE" = 1 ] || python3 -B "$HERE/ux_pixels/uxscale.py" "$SCALE" >"$OUT/scale.log" 2>&1
sleep 3
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
# theme, font, dpi and cursor size (both at scale 1) as an app that reads XSETTINGS and the X resources has them, and
# as GTK 3 has them (it divides the dpi by the scale, not the cursor size)
all() { echo "$1|$2|$(($3 * SCALE))|$(($4 * SCALE))|$SCALE|$(($3 * SCALE))|$(($4 * SCALE))"; }
gtk() { echo "$1|$2|$3|$(($4 * SCALE))|$SCALE"; }
GS=$(all Adwaita-dark 'Sans 12' 144 48) GSG=$(gtk Adwaita-dark 'Sans 12' 144 48)
PO=$(all HighContrast 'Sans 14' 120 32) POG=$(gtk HighContrast 'Sans 14' 120 32)
PO2=$(all Adwaita 'Sans 10' 96 24)
DEF=$(all Adwaita 'Sans 11' 96 24)
until_() { # $1 tenths of a second, $2 the value wanted, the rest: a command; prints its last value
  local n=$1 want=$2 got i; shift 2
  for ((i = 0; i <= n; i++)); do got=$("$@" 2>/dev/null); [ "$got" = "$want" ] && break; sleep 0.1; done; echo "$got"
}
owned() { gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.NameHasOwner org.freedesktop.portal.Desktop | tr -d '(),'; }
portal() { $P serve "$1" >>"$OUT/portal.log" 2>&1 & PP=$!; until_ 100 true owned >/dev/null; }
no_portal() { [ -z "$PP" ] || { kill "$PP"; wait "$PP"; } 2>/dev/null; PP=""; until_ 100 false owned >/dev/null; }
app() { env -u WAYLAND_DISPLAY DISPLAY=":$N" GDK_BACKEND=x11 $P "$1" "$2-$N" "$OUT/$2-$N.values" >"$OUT/$2-$N.out" 2>&1 & APPS="$APPS $!"; }
values() { tail -n 1 "$OUT/$1-$N.values"; }
now() { DISPLAY=":$N" $P now | sed 's/ [0-9]*$//'; }
serial() { DISPLAY=":$N" $P now | sed 's/.* //'; }
BARS="decorations follow GNOME's settings"
# the title bars' settings (source, theme, font, text scale) from before the bridge shows its first window: none is wrong
first_bars() { sed -n '/-showwindows: showing 0x/q; s/.*'"$BARS"' (\([^)]*\)).*, font \(.*\), text-scaling-factor \([^,]*\), gtk-theme \([^ ]*\) .*/\1|\4|\2|\3/p' "$OUT/bridge.$N.log"; }
log_has() { grep -c "$1" "$OUT/bridge.$N.log"; }
begin() { # $1: the case. The bridge on a display of its own, with one X window that waits for it (and no session scripts:
  # 00-xrdb writes the X resources too, at any time after the start)
  N=$((N + 1)); echo "-- $1 (:$N)"; app once first
  python3 -c 'import os, sys, time
open(sys.argv[1], "w").write(str(time.monotonic_ns() // 1000))
os.execv(sys.argv[2], sys.argv[2:])' "$OUT/start.$N" "$BRIDGE" -verbose -engine "$ENGINE" -display "$N" -backend gnome \
    -showwindows -sessionscripts off -nowrap >"$OUT/bridge.$N.log" 2>&1 & BP=$!
  bridge_up "$N" "$OUT/bridge.$N.log"
  for i in $(seq 150); do [ -s "$OUT/shown.first-$N" ] && break; sleep 0.1; done
  MS=none; [ ! -s "$OUT/shown.first-$N" ] || MS=$((($(cat "$OUT/shown.first-$N") - $(cat "$OUT/start.$N")) / 1000))
  for i in $(seq 100); do grep -q 'window sync on' "$OUT/bridge.$N.log" && break; sleep 0.1; done
}
end() { kill $APPS $BP 2>/dev/null; wait $APPS $BP 2>/dev/null; APPS="" BP=""; no_portal; }
in_time() {
  echo "     the first window after $MS ms (with a portal that answers: $FIRST ms)"
  check "$1: the first window does not wait for the portal" \
    "$([ "$MS" != none ] && [ "$MS" -le $((FIRST + SLACK)) ] && echo yes || echo "$MS ms")" yes
}
gsettings_meanwhile() {
  check "$1: meanwhile GSettings' values, at the desktop's scale" "$(until_ 50 "$GS" now)" "$GS"
  app once early; app gtk live
  check "$1: ...for an app that reads them at its start" "$(until_ 100 "$GS" values early)" "$GS"
  check "$1: ...and for GTK 3" "$(until_ 100 "$GSG" values live)" "$GSG"
  check "$1: ...and for the title bars, from the first frame on" "$(first_bars)" 'GSettings|Adwaita-dark|Sans 12|1.5'
}
portals_now() {
  check "$1: the portal's values when it answers" "$(until_ 100 "$PO" now)" "$PO"
  check "$1: ...GTK 3 follows" "$(until_ 100 "$POG" values live)" "$POG"
  check "$1: ...so do the title bars" "$(until_ 50 1 log_has "$BARS (settings portal).*font Sans 14, .* 1.25, gtk-theme HighContrast")" 1
  app once later
  check "$1: ...an app that starts then has them" "$(until_ 100 "$PO" values later)" "$PO"
}
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; scale $SCALE"

N=19; portal answer
begin answers; FIRST=$MS
echo "     the first window after $MS ms"
check "answers: the first window comes" "$([ "$MS" != none ] && echo yes)" yes
check "answers: the portal's values" "$(until_ 50 "$PO" now)" "$PO"
check "answers: ...from the first window on" "$(values first | cut -d'|' -f1,2)" "$(echo "$PO" | cut -d'|' -f1,2)"
check "answers: ...also in the title bars" "$(first_bars)" 'settings portal|HighContrast|Sans 14|1.25'
check "answers: ...and GSettings is not read" "$(log_has 'source portal')" 1
end; [ "$FIRST" != none ] || FIRST=0
for c in $CASES; do case $c in
  hangs)
    portal hang; begin hangs; in_time hangs; gsettings_meanwhile hangs
    sleep "$LATE"; kill -USR1 "$PP"; portals_now hangs; end ;;
  starts)
    service /bin/sleep 600
    begin starts; in_time starts; gsettings_meanwhile starts
    portal answer; portals_now starts; end
    service /bin/false; pkill -xf '/bin/sleep 600' ;;
  refuses)
    portal refuse; begin refuses; in_time refuses; gsettings_meanwhile refuses
    no_portal; gsettings set $I font-name 'Sans 13'
    check "refuses: without a portal the title bars follow GSettings live" \
      "$(until_ 80 1 log_has 'decor settings applied: .* font "Sans 13" x 1.5')" 1
    gsettings set $I font-name 'Sans 12'; until_ 80 "$GS" now >/dev/null
    portal answer; portals_now refuses
    no_portal; SAY=$SAY2 portal answer
    check "refuses: a portal that comes back is read again" "$(until_ 100 "$PO2" now)" "$PO2"
    end ;;
  same)
    SAY='{}' portal hang; begin same; in_time same; gsettings_meanwhile same
    was=$(serial) lines=$(wc -l <"$OUT/live-$N.values")
    kill -USR1 "$PP"
    check "same: the portal's answer is taken" "$(until_ 100 1 log_has 'the settings portal has answered')" 1
    sleep 1.5
    check "same: ...and publishes nothing" "$(now) $(serial)" "$GS $was"
    check "same: ...GTK 3 sees no change" "$(wc -l <"$OUT/live-$N.values")" "$lines"
    end ;;
  nothing)
    mkdir "$SCRATCH/stub"; printf '#!/bin/sh\nexec sleep 600\n' >"$SCRATCH/stub/gsettings"; chmod +x "$SCRATCH/stub/gsettings"
    portal hang; XDG_CURRENT_DESKTOP=GNOME PATH=$SCRATCH/stub:$PATH begin nothing; SLACK=$((SLACK + 2000)) in_time nothing
    check "nothing: meanwhile the defaults, at the desktop's scale" "$(until_ 50 "$DEF" now)" "$DEF"
    check "nothing: ...also in the title bars" "$(first_bars)" 'defaults|Adwaita|Adwaita Sans 11|1'
    app gtk live; until_ 100 "$(gtk Adwaita 'Sans 11' 96 24)" values live >/dev/null
    kill -USR1 "$PP"; portals_now nothing; end ;;
  *) check "a case called $c" none "" ;;
esac; done
check "no protocol error, no panic" "$(cat "$OUT"/bridge.*.log | grep -ciE 'protocol error|panicked')" 0
echo "run_settings_portal.sh: $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
