#!/bin/bash
# The balloon messages of X tray icons as GNOME notifications, end to end: a headless gnome-shell (GNOME 49/50) with
# the window extension, the bridge given as $1 with -showwindows on the engine given as $2 (xvnc by default), and an X
# client with a tray icon (tray_balloons.py) that sends balloons as GTK's and Tk's tray code does. What the shell shows
# is read from its message tray, with the time each notification comes and goes. Without a window shown and with one
# (GNOME then knows an app for the bridge's process, and takes an app's notifications away when their sender leaves
# the session bus), it checks that
#   - a balloon becomes a notification with the icon's name and the whole text, and stays;
#   - a cancel closes the notification of the balloon with its id and no other, also while the next is on its way;
#   - a balloon cancelled before it is whole shows nothing, and the one after it is shown;
#   - text sent with the opcode's message type is text;
#   - a balloon stays when its application closes its window, and goes when the application ends;
# and, with three such applications at once (one with an installed desktop entry and one without, each with a window,
# and one in the tray only), that
#   - each balloon is shown under its own app's name and icon, and has that app's place in the message list;
#   - a click on it brings up that app's window, or is a click on the icon of the app without one, and nothing else;
#   - with the overview or the calendar open, the click closes that too, as for an X application on GNOME's own
#     Xwayland (which runs beside them); and a click still finds the window of an app whose icon is gone;
#   - the messages of an app that ends go or stay as those of the application on GNOME's own Xwayland do, and a click
#     on one that stays only closes it, also when another application has got the ended one's number from the X server;
#   - the messages of known apps go with the bridge, and nothing of it is left on the session bus or in files.
# The top bar's icon itself is not looked at (GNOME needs the AppIndicator extension for it). Run it in a container or
# VM with gnome-shell, the engine, python3-xlib and python3-gi, never inside your own desktop session (it refuses to
# run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_tray_balloons.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
APP=${TRAY_APP:-tray_balloons}; NAME=run_$APP.sh            # (run_tray_icons.sh is this with its own application)
BRIDGE=${1:?usage: $NAME /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "$NAME: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell $ENGBIN python3; do
  command -v $t >/dev/null || { echo "$NAME: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, gi' 2>/dev/null || { echo "$NAME: python3-xlib or python3-gi is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "$NAME: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "$NAME: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) LANG=C.UTF-8 LC_ALL=C.UTF-8; chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG LC_ALL DBUS_SYSTEM_BUS_ADDRESS
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
# (tray_icons.py also looks at the top bar, where the extension is installed that shows the icons there)
AI=""; [ "$APP" != tray_icons ] || AI=$(ls /usr/share/gnome-shell/extensions 2>/dev/null | grep -i -m1 appindicator); export APPINDICATOR=$AI
gsettings set org.gnome.shell enabled-extensions "['xwlbridge-windows@xwlbridge'${AI:+, '$AI'}]"
# the entry of one of the applications (the shell reads the directory as it starts)
mkdir -p "$HOME/.local/share/applications"
printf '%s\n' '[Desktop Entry]' Type=Application 'Name=Balloon Mail' Icon=mail-unread Exec=false StartupWMClass=balloonmail \
  >"$HOME/.local/share/applications/org.example.BalloonMail.desktop"
# (--unsafe-mode: the application reads the message tray through org.gnome.Shell.Eval)
gnome-shell --headless --wayland --unsafe-mode --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!
PIDS="$PIDS $BPID"
bridge_up 20
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE"
env -u WAYLAND_DISPLAY DISPLAY=:20 python3 -B "$HERE/$APP.py" $BPID 2>&1 | tee "$OUT/checks.log"; rc=${PIPESTATUS[0]}
# (the application has ended the bridge) nothing that ran for it may be left
for i in $(seq 50); do [ -e /proc/$BPID/exe ] || break; sleep 0.1; done
left=$(for p in /proc/[0-9]*; do [ "$(readlink "$p/exe")" = "$(realpath "$BRIDGE")" ] && echo "${p#/proc/}"; done 2>/dev/null)
[ "$rc" -ne 0 ] || [ -z "$left" ] || { echo "FAIL the bridge has ended, but its processes $left run"; rc=1; }
echo "$NAME ($ENGINE): $(tail -1 "$OUT/checks.log")"
[ "$rc" -eq 0 ] || { echo "--- bridge log (tray)"; grep -i 'tray\|panick' "$OUT/bridge.log" | cut -c1-300 | tail -30; }
exit "$rc"
