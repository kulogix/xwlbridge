#!/bin/bash
# Non-US layouts in shown windows, end to end, against GNOME's own Xwayland in the same session: a headless
# gnome-shell (GNOME 49/50) with the input source LAYOUT (de, fr or ru), the bridge given as $1 with -showwindows on the
# engine given as $2 (xvnc by default), and a person's keys sent through a RemoteDesktop session of the test's own
# (keymap_probe.py inject), so they reach the focused window through mutter's keymap as a real keyboard's would.
# The same keys go to `xev` and to a GTK 3 entry, first on mutter's Xwayland (the reference, R), then on the
# bridge's display (B), each window focused on the desktop. A case passes when B's KeyPress events (state, keycode,
# keysym, XmbLookupString) and the entry's text equal R's and the expected characters: y/z (de) and a/q (fr) swaps,
# AltGr (level 3), umlauts and accented letters, dead keys composed, and Cyrillic (ru). GTK 3's own shortcuts
# (Ctrl+C, Ctrl+V) in an entry must work as on R: under ru, GTK finds c and v in the locale's Latin layout, which
# GNOME adds to the keymap (us for the C locale). The reverse keyboards' keymaps are dumped with xkbcomp -i: they hold
# the desktop's whole keymap, the locale's layout too, as GNOME's Xwayland does; the core keyboard keeps the active
# layout alone (the forward path). Then: the seat's keyboard goes and comes back (the same keymap: not loaded again),
# and the input source changes while xev runs (shown windows follow).
#
# With two input sources, LAYOUT is FIRST+SECOND (us+de, de+us, us+fr, us+ru, ru+us): GNOME puts both into one
# keymap, and a switch between them only changes the layout group, which mutter tells the focused client in
# wl_keyboard.modifiers. Then the case is the switches themselves (to the second source and back, while xev and a
# GTK 3 entry run, and a window mapped while the second source is active), the lock state (Caps Lock and Num Lock
# pressed in the shown window and in a native (Wayland) window the person then leaves for the shown one), and
# GTK 3's own shortcuts (Ctrl+C, Ctrl+V) with the second source active, which under a non-Latin source (ru) GTK
# finds in the keymap's other layouts. On both displays an X client of the shown window's display reports its core
# keyboard's LEDs, locked modifiers and group (keymap_probe.py leds), and the GTK 3 entry its own Caps/Num Lock
# state and every key event as GDK made it; B's KeyPress events, text, shortcuts, GDK's key events, LEDs and lock
# state must equal R's at every point. Each GTK 3 entry starts right after an xev has gone, so the X server gives
# it that client's slot (resource base), as clients get in a long session: the bridge must give it the reverse
# keyboard all the same before it reads its keymap. (The two-source cases need R and shown windows: not with
# REVERSEINPUT=1 or SHELL_EXTERNAL=1 below.)
#
# Run it in a container or VM with gnome-shell, the engine, xev, xkbcomp, xinput, setxkbmap, python3-dbus,
# python3-xlib and python3-gi with GTK 3, never inside your own desktop session (it refuses to run where a
# gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_reverse_keymap.sh /xwlbridge xvnc de
#
# REVERSEINPUT=1 runs the bridge with -reverseinput instead of -showwindows (the accessibility proxy's mode). B's
# windows are not shown then, and its keys come as the proxy types them (keymap_probe.py proxy: XTest through the
# reverse master, each new client put on that master at its CreateNotify, the window focused on the reverse
# keyboard), as the evdev keycodes GNOME read the person's keys with. They must give what R's give. At the end a
# client removes the reverse master (the bridge does not make it again): the core keyboard must still take the next
# keymap once, while the reverse keyboards' failed load is told once and retried on its own.
# SHELL_EXTERNAL=1 uses a gnome-shell that already runs, for another GNOME version in another container
# (WAYLAND_DISPLAY, XDG_RUNTIME_DIR and DBUS_SESSION_BUS_ADDRESS point at it, its input source is LAYOUT, and a probe
# extension like the one below writes DESK=file every 100 ms; SHELL_DESC names it in the output). Such a shell has
# no Xwayland here, so B is checked against the layout's own keysyms and text instead of R's.
# OUT=dir keeps the logs there. Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_reverse_keymap.sh /path/to/xwlbridge [xvnc|xvfb|xwayland] [de|fr|ru|us+de|de+us|us+fr|us+ru|ru+us]}
ENGINE=${2:-xvnc} LAYOUT=${3:-de}
EXT=${SHELL_EXTERNAL:-0} REV=${REVERSEINPUT:-0}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_reverse_keymap.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
case $LAYOUT in
  de) OTHER=fr SOURCES="[('xkb', 'de')]" ;;
  fr) OTHER=de SOURCES="[('xkb', 'fr')]" ;;
  ru) OTHER=de SOURCES="[('xkb', 'ru')]" ;;
  us+de|de+us|us+fr|us+ru|ru+us) FIRST=${LAYOUT%+*} SECOND=${LAYOUT#*+} SOURCES="[('xkb', '${LAYOUT%+*}'), ('xkb', '${LAYOUT#*+}')]" ;;
  *) echo "run_reverse_keymap.sh: unknown layout $LAYOUT (de, fr, ru, us+de, de+us, us+fr, us+ru or ru+us)" >&2; exit 2 ;;
esac
if [ -n "${FIRST:-}" ] && { [ "$EXT" = 1 ] || [ "$REV" = 1 ]; }; then
  echo "run_reverse_keymap.sh: two input sources ($LAYOUT) need R and shown windows: not with REVERSEINPUT=1 or SHELL_EXTERNAL=1" >&2; exit 2
fi
tools="$ENGBIN xev xkbcomp xinput setxkbmap python3"; [ "$EXT" = 1 ] || tools="gnome-shell $tools"
for t in $tools; do
  command -v $t >/dev/null || { echo "run_reverse_keymap.sh: $t is not installed here" >&2; exit 2; }
done
[ "$REV" = 1 ] && ! python3 -c 'import Xlib' 2>/dev/null && { echo "run_reverse_keymap.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_reverse_keymap.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
shell_owned() { gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
  --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; }
if [ "$EXT" = 1 ]; then
  : "${DESK:?SHELL_EXTERNAL=1 needs DESK}" "${WAYLAND_DISPLAY:?}" "${XDG_RUNTIME_DIR:?}"
  shell_owned || { echo "run_reverse_keymap.sh: SHELL_EXTERNAL=1 but no gnome-shell on this session bus" >&2; exit 2; }
elif shell_owned; then
  echo "run_reverse_keymap.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) LANG=C.UTF-8 LC_ALL=C.UTF-8
if [ "$EXT" != 1 ]; then export XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"; unset WAYLAND_DISPLAY; fi
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset DISPLAY XMODIFIERS GTK_IM_MODULE
PIDS=""; FIFO=$HOME/keys PFIFO=$HOME/proxy
trap 'exec 7>&- 8>&- 2>/dev/null; kill $PIDS 2>/dev/null; rm -rf "$HOME"; [ "$EXT" = 1 ] || rm -rf "$XDG_RUNTIME_DIR"' EXIT
if [ "$EXT" != 1 ]; then
  DESK=$OUT/desk.jsonl
  EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
  cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
  echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
  cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as Keyboard from 'resource:///org/gnome/shell/ui/status/keyboard.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
// the person clicks each test window once it is up (a headless shell gives a new window no focus while its
// overview has the keyboard), and the desktop's windows are written to desk.jsonl. Over D-Bus
// (org.test.Probe): Switch(index) changes the input source the way Super+Space does (InputSource.activate), and
// Activate(title) is the person clicking that window.
const IFACE = '<node><interface name="org.test.Probe">' +
    '<method name="Switch"><arg type="u" direction="in"/><arg type="s" direction="out"/></method>' +
    '<method name="Activate"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>' +
    '</interface></node>';
export default class Probe extends Extension {
    Switch(index) {
        const m = Keyboard.getInputSourceManager();
        m.inputSources[index].activate(true);
        return m.currentSource ? m.currentSource.index + ':' + m.currentSource.id : 'none';
    }
    Activate(title) {
        const w = global.get_window_actors().map(a => a.meta_window).find(w => w.get_title() === title);
        if (!w)
            return false;
        Main.overview.hide();
        Main.activateWindow(w);
        return true;
    }
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, '/org/test/Probe');
        this._own = Gio.bus_own_name(Gio.BusType.SESSION, 'org.test.Probe', 0, null, null, null);
        this._clicked = new Set();
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            const windows = global.get_window_actors().map(a => a.meta_window);
            for (const w of windows) {
                const t = w.get_title() ?? '';
                if ((t.startsWith('k1-') || t.startsWith('k2-')) && !this._clicked.has(w)) {
                    this._clicked.add(w);
                    Main.overview.hide();
                    Main.activateWindow(w);
                }
            }
            GLib.file_set_contents('$DESK', windows
                .map(w => JSON.stringify({title: w.get_title(), focus: w.has_focus()})).join('\n') + '\n');
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id);
        this._dbus.unexport();
        Gio.bus_unown_name(this._own);
    }
}
J
  DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
  dbus-update-activation-environment HOME XDG_RUNTIME_DIR LANG LC_ALL
  gsettings set org.gnome.shell disable-user-extensions false
  gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
  gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
  gsettings set org.gnome.desktop.input-sources sources "$SOURCES"
  gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
  export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
  for n in org.xwlbridge.Windows org.test.Probe; do
    for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
      -m org.freedesktop.DBus.GetNameOwner $n >/dev/null 2>&1 && break; sleep 0.1; done
  done
  SHELL_IS="gnome-shell $(gnome-shell --version 2>/dev/null | awk '{print $NF}') (this container)"
else
  SHELL_IS=${SHELL_DESC:-an external gnome-shell}
fi
# the person's keyboard: the seat has one from here on
mkfifo "$FIFO"
python3 "$HERE/keymap_probe.py" inject "$FIFO" "$OUT/inject.ready" >"$OUT/inject.log" 2>&1 & PIDS="$PIDS $!"
exec 7>"$FIFO"
for i in $(seq 100); do [ -e "$OUT/inject.ready" ] && break; sleep 0.1; done
if [ "$EXT" = 1 ]; then
  # no R is typed here before B: one Shift tap gives the seat its keyboard (mutter makes a RemoteDesktop session's
  # keyboard at its first key), as a desktop with a keyboard has, so the desktop's keymap is there from the start
  m=$OUT/mark.seat; echo "key 42" >&7; echo "mark $m" >&7
  for i in $(seq 100); do [ -e "$m" ] && break; sleep 0.05; done; sleep 0.5
fi
if [ "$REV" = 1 ]; then FLAG=-reverseinput; LOADED="-reverseinput: loaded the desktop's keymap"
else FLAG=-showwindows; LOADED="loaded the desktop's keymap"; fi
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome $FLAG -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done
for i in $(seq 100); do grep -q 'uploaded the compositor keymap' "$OUT/bridge.log" && break; sleep 0.1; done; sleep 2
if [ "$REV" = 1 ]; then
  # the proxy's way of typing: its own connection to the bridge's display
  mkfifo "$PFIFO"
  env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/keymap_probe.py" proxy "$PFIFO" "$OUT/proxy.ready" \
    >"$OUT/proxy.log" 2>&1 & PIDS="$PIDS $!"
  exec 8>"$PFIFO"
  for i in $(seq 100); do [ -e "$OUT/proxy.ready" ] && break; sleep 0.1; done
fi
RAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
on() { local d=$1; shift; if [ "$d" = R ]; then env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" GDK_BACKEND=x11 "$@"; else env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 GDK_BACKEND=x11 "$@"; fi; }
PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
focused() { grep -c "\"title\":\"$1\",\"focus\":true" "$DESK" 2>/dev/null; }
gone() { grep -c "\"title\":\"$1\"" "$DESK" 2>/dev/null; }
# B's keys come from the proxy under -reverseinput, else (and R's always) from the person at the desktop
proxied() { [ "$REV" = 1 ] && [ "$1" = B ]; }
# $1 R|B; a Shift tap first (the first key right after a focus change can be lost, on R as on B), then the keys
send() { local d=$1 m=$OUT/mark.$RANDOM fd=7; shift; proxied $d && fd=8
  echo "key 42" >&$fd; echo "sleep 0.5" >&$fd
  for k in "$@"; do echo "key $k" >&$fd; done; echo "mark $m" >&$fd
  for i in $(seq 200); do [ -e "$m" ] && break; sleep 0.05; done; sleep 0.5; }
# the proxy focuses window $1 on the reverse keyboard once it is there; says whether it did
proxy_focus() { local m n0 i; n0=$(grep -c '^proxy: focused' "$OUT/proxy.log")
  for i in $(seq 50); do m=$OUT/mark.$RANDOM; echo "focus $1" >&8; echo "mark $m" >&8
    for _ in $(seq 100); do [ -e "$m" ] && break; sleep 0.05; done
    [ "$(grep -c '^proxy: focused' "$OUT/proxy.log")" -gt "$n0" ] && { echo 1; return; }; sleep 0.2; done; echo 0; }
# $1 R|B, $2 window title, $3 its output file, the rest: the command (its window must get the desktop's keyboard,
# or under -reverseinput, on B, the reverse keyboard)
window() { local d=$1 t=$2 o=$3; shift 3
  # (not through on(): $! must be the program itself, so close() can stop it)
  if [ "$d" = R ]; then env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" GDK_BACKEND=x11 "$@" >"$o" 2>&1 &
  else env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 GDK_BACKEND=x11 "$@" >"$o" 2>&1 & fi
  WPID=$!
  if proxied $d; then
    sleep 0.5; check "$t: the window (not shown) has the reverse keyboard, as the proxy focuses it" "$(proxy_focus "$t")" 1
  else
    for i in $(seq 150); do [ "$(focused "$t")" = 1 ] && break; sleep 0.1; done
    check "$t: the window is shown and has the desktop's keyboard" "$(focused "$t")" 1
  fi
  sleep 0.3; }
close() { kill $WPID 2>/dev/null; wait $WPID 2>/dev/null; proxied ${2:-R} && return
  for i in $(seq 50); do [ "$(gone "$1")" = 0 ] && break; sleep 0.1; done; }
# xev's KeyPress events, the warm-up Shift tap left out (keycode 0: a dead key's composed character, from the IM)
presses() { python3 "$HERE/keymap_probe.py" xev "$1" | awk 'NR == 1 && $4 == "Shift_L" { next } { print }'; }
syms() { presses "$1" | awk '{print $4}' | sort -u | tr '\n' ' ' | sed 's/ $//'; }
text() { cat "$1" 2>/dev/null; }
if [ -z "${FIRST:-}" ]; then
# the cases: evdev keys (a+b pressed together), the keysyms their presses give, and what the entry shows
if [ $LAYOUT = de ]; then
  KEYS=(21 44 100+16 26 39 12 42+3 13 18 41 30 100+18)
  SYMS="EuroSign ISO_Level3_Shift Shift_L a acircumflex at dead_acute dead_circumflex e eacute odiaeresis quotedbl ssharp udiaeresis y z"
  AGAIN=(21 26) AGAIN_SYMS="udiaeresis z" AGAIN_TEXT="zü"
  TEXT='zy@üöß"éâ€'
  NOTE="y/z swapped, AltGr+Q = @, ü ö ß, Shift+2 = \", dead acute + e = é, dead circumflex + a = â, AltGr+E = €"
  LATER=(16 30 3) LATER_SYMS="a eacute q"
  KEYCHK=AB01 KEYSYM=y   # the key left of X: y on de (z on us)
elif [ $LAYOUT = ru ]; then
  KEYS=(46 21 44 26 39 42+3 41)
  SYMS="Cyrillic_en Cyrillic_es Cyrillic_ha Cyrillic_io Cyrillic_ya Cyrillic_zhe Shift_L quotedbl"
  AGAIN=(46 21) AGAIN_SYMS="Cyrillic_en Cyrillic_es" AGAIN_TEXT="сн"
  TEXT='сняхж"ё'
  NOTE="Cyrillic letters, Shift+2 = \", ё; the locale's us is the keymap's second layout (Latin shortcuts)"
  LATER=(21 44 26) LATER_SYMS="udiaeresis y z"
  KEYCHK=AB03 KEYSYM=Cyrillic_es   # the C key
else
  KEYS=(16 30 17 44 39 3 8 10 11 100+11 26 18 42+26 18)
  SYMS="ISO_Level3_Shift Shift_L a agrave at ccedilla dead_circumflex dead_diaeresis e eacute ecircumflex ediaeresis egrave m q w z"
  AGAIN=(16 3) AGAIN_SYMS="a eacute" AGAIN_TEXT="aé"
  TEXT='aqzwméèçà@êë'
  NOTE="a/q and z/w swapped, m, é è ç à, AltGr+à = @, dead circumflex + e = ê, dead diaeresis + e = ë"
  LATER=(21 44 26) LATER_SYMS="udiaeresis y z"
  KEYCHK=AD01 KEYSYM=a   # the top row's first letter: a on fr (q on us)
fi
echo "layout $LAYOUT ($ENGINE, $FLAG, $SHELL_IS): $NOTE"
SIDES="R B"; [ "$EXT" = 1 ] && SIDES=B
for d in $SIDES; do
  window $d "k1-xev-$d" "$OUT/xev.$d" xev -name "k1-xev-$d" -event keyboard
  send $d "${KEYS[@]}"; close "k1-xev-$d" $d
  presses "$OUT/xev.$d" >"$OUT/presses.$d"
  window $d "k1-gtk-$d" "$OUT/gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "k1-gtk-$d" "$OUT/entry.$d"
  send $d "${KEYS[@]}"; close "k1-gtk-$d" $d
done
if [ "$EXT" = 1 ]; then
  # no R here: the layout's own keysyms and text (what R gives on GNOME 50 for the same keys)
  check "B: xev gets the layout's keysyms" "$(syms "$OUT/xev.B")" "$SYMS"
  check "B: the GTK 3 entry shows the layout's text" "$(text "$OUT/entry.B")" "$TEXT"
else
  check "R (GNOME's Xwayland) gives the layout's keysyms (the harness's own check)" "$(syms "$OUT/xev.R")" "$SYMS"
  check "R's GTK 3 entry shows the layout's text" "$(text "$OUT/entry.R")" "$TEXT"
  check "B: xev gets the layout's keysyms" "$(syms "$OUT/xev.B")" "$SYMS"
  check "B: every KeyPress equals R's (state, keycode, keysym, XmbLookupString)" \
    "$(diff "$OUT/presses.R" "$OUT/presses.B" >/dev/null && echo same || echo different)" same
  check "B: the GTK 3 entry shows R's text" "$(text "$OUT/entry.B")" "$(text "$OUT/entry.R")"
fi
if [ "$EXT" != 1 ]; then
  # GTK 3's own shortcuts: C, Ctrl+C and Ctrl+V in an entry (its copy-clipboard and paste-clipboard bindings,
  # matched through GTK's key hash in every layout of its keymap: under ru, the locale's us layout's c and v)
  for d in R B; do
    window $d "k1-keys-$d" "$OUT/keys_gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "k1-keys-$d" "$OUT/keys_entry.$d"
    send $d 46 29+46 29+47; close "k1-keys-$d" $d
  done
  ksig() { tr '\n' ' ' <"$OUT/keys_entry.$1.sig" 2>/dev/null | sed 's/ $//'; }
  check "R: GTK 3's Ctrl+C and Ctrl+V work (the harness's own check)" "$(ksig R)" "copy-clipboard paste-clipboard"
  check "B: GTK 3's Ctrl+C and Ctrl+V, as on R" "$(ksig B)" "$(ksig R)"
fi
# the keymaps the X server holds: the reverse master keyboard and its XTest keyboard (what shown windows, and the
# proxy's clients, use: the desktop's whole keymap, as GNOME's Xwayland holds it, with the locale's layout after the
# input source, us for the C locale here), and the core keyboard (the forward path: the active layout alone, or with
# a keymap that names no components, GNOME 46's, all of it)
RK=$(on B xinput list --id-only 'xwlbridge-reverse keyboard' 2>/dev/null)
RX=$(on B xinput list --id-only 'xwlbridge-reverse XTEST keyboard' 2>/dev/null)
names() { on B xkbcomp -w 0 "$@" :20 - 2>&1 | grep -oE '^xkb_symbols "[^"]*"' | cut -d'"' -f2; }
keyof() { local f=$OUT/dump.$RANDOM.xkb; on B xkbcomp -w 0 "$@" :20 "$f" 2>/dev/null; python3 "$HERE/keymap_probe.py" keysym "$f" $KEYCHK; rm -f "$f"; }
echo "reverse keyboard $RK: $(names -i "$RK"); its XTest keyboard $RX: $(names -i "$RX"); core keyboard: $(names)"
check "B: the reverse master keyboard holds the layout (<$KEYCHK> is $KEYSYM)" "$(keyof -i "$RK")" $KEYSYM
check "B: its XTest keyboard too" "$(keyof -i "$RX")" $KEYSYM
if [ "$(names)" = "(unnamed)" ]; then
  check "B: the core keyboard holds the layout too (a keymap without names, as it is)" "$(keyof)" $KEYSYM
else
  check "B: the core keyboard keeps the active layout alone (forward path)" "$(names)" "pc+$LAYOUT+inet(evdev)"
fi
if [ "$(names -i "$RK")" != "(unnamed)" ]; then
  check "B: the reverse keyboards hold the desktop's whole keymap, the locale's layout too (as GNOME's Xwayland)" \
    "$(names -i "$RK") $(names -i "$RX")" "pc+$LAYOUT+us:2+inet(evdev) pc+$LAYOUT+us:2+inet(evdev)"
fi
on B xkbcomp -w 0 :20 "$OUT/core.xkb" 2>/dev/null
loads() { grep -c "$LOADED" "$OUT/bridge.log"; }
if [ "$REV" != 1 ]; then
  # the seat's keyboard goes and comes back: the same keymap again, so nothing is loaded again
  n0=$(loads); echo restart >&7; sleep 3
  window B "k1-xev-B2" "$OUT/xev.B2" xev -name "k1-xev-B2" -event keyboard
  send B "${AGAIN[@]}"; close "k1-xev-B2" B
  check "B: after the seat's keyboard came back, keys still follow the layout" "$(syms "$OUT/xev.B2")" "$AGAIN_SYMS"
  check "B: the same keymap is not loaded again" "$(( $(loads) - n0 ))" 0
fi
# the input source changes while B's xev runs: it follows, as on GNOME's Xwayland
window B "k1-xev-B3" "$OUT/xev.B3" xev -name "k1-xev-B3" -event keyboard
n0=$(loads); gsettings set org.gnome.desktop.input-sources sources "[('xkb', '$OTHER')]"
for i in $(seq 100); do [ "$(loads)" -gt "$n0" ] && break; sleep 0.1; done; sleep 1
send B "${LATER[@]}"; close "k1-xev-B3" B
check "B: after a switch to $OTHER, the running xev types $OTHER" "$(syms "$OUT/xev.B3")" "$LATER_SYMS"
check "B: the new keymap was loaded once" "$(( $(loads) - n0 ))" 1
# and back, while a GTK 3 entry runs on B (GTK reads its keymap again when the X server says it changed)
window B "k1-gtk-B4" "$OUT/gtk.B4.log" python3 "$HERE/keymap_probe.py" gtk "k1-gtk-B4" "$OUT/entry.B4"
n0=$(loads); gsettings set org.gnome.desktop.input-sources sources "[('xkb', '$LAYOUT')]"
for i in $(seq 100); do [ "$(loads)" -gt "$n0" ] && break; sleep 0.1; done; sleep 1
send B "${AGAIN[@]}"; close "k1-gtk-B4" B
check "B: after the switch back to $LAYOUT, the running GTK 3 entry types $LAYOUT" "$(text "$OUT/entry.B4")" "$AGAIN_TEXT"
if [ "$REV" = 1 ]; then
  # a client removes the reverse master (the bridge does not make it again), and the input source changes: the
  # reverse keyboards' load fails from here on. The core keyboard still takes the new keymap once (the forward
  # path's table with it), and that failure is told once and retried on its own back-off (2 s, 4 s, ...), not
  # with another upload of the core keyboard's keymap each time
  uploaded() { grep -c 'uploaded the compositor keymap' "$OUT/bridge.log"; }
  told() { grep -c "can't load the desktop's keymap" "$OUT/bridge.log"; }
  on B xinput remove-master "$RK" 2>>"$OUT/xinput.log"; sleep 1
  n0=$(uploaded) w0=$(told)
  gsettings set org.gnome.desktop.input-sources sources "[('xkb', '$OTHER')]"; sleep 12
  core=$(names); want="pc+$OTHER+inet(evdev)"; [ "$core" = "(unnamed)" ] && want="(unnamed)"
  check "B: with the reverse master gone, the core keyboard takes the new keymap once" \
    "$(( $(uploaded) - n0 )) $core" "1 $want"
  check "B: ... and the reverse keyboards' failed load is told once and retried on its own" \
    "$(( $(told) - w0 )) $(grep -c 'keymap load failed again' "$OUT/bridge.log" | awk '{print ($1 > 0) ? "retried" : "not retried"}')" "1 retried"
fi
else
# two input sources in one keymap: a switch is a group change (wl_keyboard.modifiers), and so are the locks
# the keys that tell the two layouts apart (the pair's other layout than us), the keysyms they give, and the text
# they type
PAIR=$FIRST; [ "$FIRST" = us ] && PAIR=$SECOND
case $PAIR in
  de) KEYS=(21 44 26 39 12) ;;
  fr) KEYS=(16 30 17 39 3) ;;
  ru) KEYS=(46 21 44 26 39) ;;
esac
S_us_de="y z bracketleft semicolon minus" T_us_de='yz[;-' S_de_de="z y udiaeresis odiaeresis ssharp" T_de_de='zyüöß'
S_us_fr="q a w semicolon 2" T_us_fr='qaw;2' S_fr_fr="a q z m eacute" T_fr_fr='aqzmé'
S_us_ru="c y z bracketleft semicolon" T_us_ru='cyz[;'
S_ru_ru="Cyrillic_es Cyrillic_en Cyrillic_ya Cyrillic_ha Cyrillic_zhe" T_ru_ru='сняхж'
v=S_${FIRST}_$PAIR; SA=${!v}; v=T_${FIRST}_$PAIR; TA=${!v}
v=S_${SECOND}_$PAIR; SB=${!v}; v=T_${SECOND}_$PAIR; TB=${!v}
# what A, B and Caps Lock type in the first source (the lock cases run there)
if [ "$FIRST" = ru ]; then LOCK_TEXT='ФИфФИ12' NATIVE_A='Ф'; else LOCK_TEXT='ABaAB12' NATIVE_A='A'; fi
echo "sources $FIRST, $SECOND ($ENGINE): keys ${KEYS[*]} type '$TA' in $FIRST and '$TB' in $SECOND"
names() { on B xkbcomp -w 0 "$@" :20 - 2>&1 | grep -oE '^xkb_symbols "[^"]*"' | cut -d'"' -f2; }
# the input source, as Super+Space switches it (the probe extension), then the time mutter takes to tell clients;
# with a shown window on the keyboard the bridge hears it, and the core keyboard gets the new layout (the time
# that took is logged, and kept in upload_ms). After an upload: the core keyboard's layout and the one
# _XKB_RULES_NAMES names (setxkbmap -query), in rules_names
uploads() { grep -c 'uploaded the compositor keymap' "$OUT/bridge.log"; }
switch() { local n0 t0 now ms=""; n0=$(uploads); t0=$(date +%s%N)
  now=$(gdbus call --session -d org.test.Probe -o /org/test/Probe -m org.test.Probe.Switch "$1")
  for i in $(seq 150); do [ "$(uploads)" -gt "$n0" ] && { ms=$(( ($(date +%s%N) - t0) / 1000000 )); break; }; sleep 0.01; done
  if [ -n "$ms" ]; then echo "$ms" >>"$OUT/upload_ms"; ms="uploaded $ms ms after the switch"; else ms="not uploaded"; fi
  echo "  input source now $now (core keyboard: $ms)"; sleep 0.8
  if [ "$ms" != "not uploaded" ]; then
    echo "$(names | sed -n 's/^pc+\([^+:(]*\).*/\1/p') $(on B setxkbmap -query 2>/dev/null | awk '$1 == "layout:" { print $2 }')" >>"$OUT/rules_names"
  fi; }
# the person clicks window $1
activate() { gdbus call --session -d org.test.Probe -o /org/test/Probe -m org.test.Probe.Activate "$1" >/dev/null
  for i in $(seq 100); do [ "$(focused "$1")" = 1 ] && break; sleep 0.1; done
  check "$1: the person's click gives it the desktop's keyboard" "$(focused "$1")" 1; sleep 0.3; }
# a native (Wayland) GTK 3 window, the person's other app
native() { local t=$1 o=$2; GDK_BACKEND=wayland python3 "$HERE/keymap_probe.py" gtk "$t" "$o" >"$o.log" 2>&1 & NPID=$!
  for i in $(seq 150); do [ "$(focused "$t")" = 1 ] && break; sleep 0.1; done
  check "$t (native): the window is shown and has the desktop's keyboard" "$(focused "$t")" 1; sleep 0.3; }
close_native() { kill $NPID 2>/dev/null; wait $NPID 2>/dev/null; for i in $(seq 50); do [ "$(gone "$1")" = 0 ] && break; sleep 0.1; done; }
# the keysyms of xev's presses in order (no Shift taps)
seq_of() { presses "$1" | awk '$4 != "Shift_L" { print $4 }' | tr '\n' ' ' | sed 's/ $//'; }
# what the display's X client (keymap_probe.py leds: adopted on B, as any client with a window) and a GTK 3
# entry's own keymap say about the lock state now: one line per point, compared between R and B
snap() { local d=$1 label=$2 gtk=${3:-}; sleep 0.3
  echo "$label $(cut -d' ' -f2- "$OUT/leds.$d" 2>/dev/null)" >>"$OUT/snap_x.$d"
  [ -n "$gtk" ] && echo "$label $(cat "$gtk.locks" 2>/dev/null)" >>"$OUT/snap_gtk.$d"; return 0; }
for d in R B; do
  switch 0
  : >"$OUT/snap_x.$d"; : >"$OUT/snap_gtk.$d"
  if [ "$d" = R ]; then env -u WAYLAND_DISPLAY DISPLAY=:0 XAUTHORITY="$RAUTH" python3 "$HERE/keymap_probe.py" leds "$OUT/leds.R" >"$OUT/leds.R.log" 2>&1 &
  else env -u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20 python3 "$HERE/keymap_probe.py" leds "$OUT/leds.B" >"$OUT/leds.B.log" 2>&1 & fi
  LPID=$!
  # on B the probe's client is adopted (its ClientPointer becomes the reverse master's) once the bridge sees its window
  for i in $(seq 100); do grep -q "cp=" "$OUT/leds.$d" 2>/dev/null && { [ $d = R ] || ! grep -q "cp=2 " "$OUT/leds.$d"; } && break; sleep 0.1; done
  echo "  $d's X client: $(cat "$OUT/leds.$d" 2>/dev/null)"
  # 1. switches while xev and a GTK 3 entry run: to the second source and back
  window $d "k2-xev-$d" "$OUT/sw_xev.$d" xev -name "k2-xev-$d" -event keyboard
  send $d "${KEYS[@]}"; snap $d "xev in $FIRST:"; switch 1; send $d "${KEYS[@]}"; snap $d "xev in $SECOND:"
  switch 0; send $d "${KEYS[@]}"; snap $d "xev back in $FIRST:"; close "k2-xev-$d" $d
  presses "$OUT/sw_xev.$d" >"$OUT/sw_presses.$d"
  window $d "k2-gtk-$d" "$OUT/sw_gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "k2-gtk-$d" "$OUT/sw_entry.$d"
  send $d "${KEYS[@]}"; switch 1; send $d "${KEYS[@]}"; switch 0; send $d "${KEYS[@]}"; close "k2-gtk-$d" $d
  # 2. windows mapped while the second source is active
  switch 1
  window $d "k2-xev1-$d" "$OUT/s1_xev.$d" xev -name "k2-xev1-$d" -event keyboard
  send $d "${KEYS[@]}"; snap $d "mapped in $SECOND:"; close "k2-xev1-$d" $d
  presses "$OUT/s1_xev.$d" >"$OUT/s1_presses.$d"
  window $d "k2-gtk1-$d" "$OUT/s1_gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "k2-gtk1-$d" "$OUT/s1_entry.$d"
  send $d "${KEYS[@]}"; close "k2-gtk1-$d" $d
  switch 0
  # 3. Caps Lock and Num Lock, in xev and in a GTK 3 entry: pressed in the shown window, and pressed in a native
  # window the person then leaves for the shown one (evdev 58 Caps Lock, 69 Num Lock, 30 A, 48 B, 79/80 KP1/KP2)
  for kind in xev gtk; do
    t="k2-lock$kind-$d" n="k2-native$kind-$d" g=""
    if [ $kind = xev ]; then window $d "$t" "$OUT/lk_xev.$d" xev -name "$t" -event keyboard
    else g="$OUT/lk_entry.$d"; window $d "$t" "$OUT/lk_gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "$t" "$g"; fi
    snap $d "$kind: start:" "$g"
    send $d 58 30 48; snap $d "$kind: Caps Lock pressed in it:" "$g"
    send $d 58 30; snap $d "$kind: and again:" "$g"
    native "$n" "$OUT/lk_native$kind.$d"; send $d 58 30; snap $d "$kind: Caps Lock pressed in a native window:" "$g"
    activate "$t"; snap $d "$kind: back in the shown window:" "$g"; send $d 30 48
    activate "$n"; send $d 58 69; activate "$t"; snap $d "$kind: Caps Lock off, Num Lock on, in the native window:" "$g"
    send $d 79 80; send $d 69; snap $d "$kind: Num Lock pressed in it:" "$g"; send $d 79 80
    close_native "$n"; close "$t" $d
    [ $kind = xev ] && presses "$OUT/lk_xev.$d" >"$OUT/lk_presses.$d"
  done
  # 4. shortcuts with the second source active: C and Ctrl+C in xev; then, in a GTK 3 entry that takes xev's slot,
  # C, Ctrl+C and Ctrl+V (GtkEntry's own bindings: its copy-clipboard and paste-clipboard signals, matched through
  # GTK's key hash like any shortcut), and C and Ctrl+C again after the switch back
  switch 1
  window $d "k2-keysxev-$d" "$OUT/sc_xev.$d" xev -name "k2-keysxev-$d" -event keyboard
  send $d 46 29+46; close "k2-keysxev-$d" $d
  presses "$OUT/sc_xev.$d" >"$OUT/sc_presses.$d"
  window $d "k2-keys-$d" "$OUT/sc_gtk.$d.log" python3 "$HERE/keymap_probe.py" gtk "k2-keys-$d" "$OUT/sc_entry.$d"
  send $d 46 29+46 29+47; echo "-- $SECOND active" >>"$OUT/sc_entry.$d.sig"
  switch 0; send $d 46 29+46; echo "-- $FIRST active" >>"$OUT/sc_entry.$d.sig"; close "k2-keys-$d" $d
  kill $LPID 2>/dev/null; wait $LPID 2>/dev/null
done
check "R (GNOME's Xwayland): xev types $FIRST, $SECOND after the switch, $FIRST after the switch back (the harness's own check)" \
  "$(seq_of "$OUT/sw_xev.R")" "$SA $SB $SA"
check "R's GTK 3 entry likewise" "$(text "$OUT/sw_entry.R")" "$TA$TB$TA"
check "R: a window mapped while $SECOND is active types $SECOND" "$(seq_of "$OUT/s1_xev.R") / $(text "$OUT/s1_entry.R")" "$SB / $TB"
check "R: Caps Lock and Num Lock in the GTK 3 entry, pressed in it and in a native window" "$(text "$OUT/lk_entry.R")" "$LOCK_TEXT"
check "R: the native window typed with Caps Lock on" "$(text "$OUT/lk_nativegtk.R")/$(text "$OUT/lk_nativexev.R")" "$NATIVE_A/$NATIVE_A"
sig() { tr '\n' ' ' <"$OUT/sc_entry.$1.sig" 2>/dev/null | sed 's/ $//'; }
check "R: GTK 3's Ctrl+C and Ctrl+V work with $SECOND active, and Ctrl+C with $FIRST" "$(sig R)" \
  "copy-clipboard paste-clipboard -- $SECOND active copy-clipboard -- $FIRST active"
check "B: shown xev types $FIRST, $SECOND after the switch, $FIRST after the switch back" "$(seq_of "$OUT/sw_xev.B")" "$SA $SB $SA"
check "B: ... every KeyPress equals R's (state, keycode, keysym, XmbLookupString)" \
  "$(diff "$OUT/sw_presses.R" "$OUT/sw_presses.B" >/dev/null && echo same || echo different)" same
check "B: the shown GTK 3 entry shows R's text across the switches" "$(text "$OUT/sw_entry.B")" "$(text "$OUT/sw_entry.R")"
# the core keyboard (engine-side tools, and a client that read its keyboard before the bridge adopted it) takes
# each layout the shown windows hear of
check "B: the core keyboard took the new layout at each of the 5 switches made while a shown window had the keyboard" \
  "$(wc -l <"$OUT/upload_ms" 2>/dev/null || echo 0)" 5
echo "  core keyboard uploads after a switch: $(tr '\n' ' ' <"$OUT/upload_ms" 2>/dev/null)ms"
# (the agent uploads a changed keymap when it is told, not at its next half-second round)
check "B: ... each within 250 ms of the switch" "$(sort -n "$OUT/upload_ms" 2>/dev/null | tail -1 | awk '{print ($1 < 250) ? "yes" : "no: " $1 " ms"}')" yes
check "B: ... and each time _XKB_RULES_NAMES names the core keyboard's layout (setxkbmap -query)" \
  "$(awk '$1 != $2 { bad = bad " " $1 "/" $2 } END { print (NR == 5 && bad == "") ? "yes" : "no:" bad " (" NR " uploads)" }' "$OUT/rules_names" 2>/dev/null)" yes
check "B: a shown window mapped while $SECOND is active types $SECOND, KeyPresses equal to R's" \
  "$(seq_of "$OUT/s1_xev.B") / $(diff "$OUT/s1_presses.R" "$OUT/s1_presses.B" >/dev/null && echo same || echo different)" "$SB / same"
check "B: ... and its GTK 3 entry shows R's text" "$(text "$OUT/s1_entry.B")" "$(text "$OUT/s1_entry.R")"
check "B: Caps Lock and Num Lock in shown xev: every KeyPress equals R's" \
  "$(diff "$OUT/lk_presses.R" "$OUT/lk_presses.B" >/dev/null && echo same || echo different)" same
check "B: ... and in the shown GTK 3 entry: R's text" "$(text "$OUT/lk_entry.B")" "$(text "$OUT/lk_entry.R")"
CMP=$(python3 "$HERE/keymap_probe.py" compare "$OUT/snap_x.R" "$OUT/snap_x.B")
check "B: the shown windows' core keyboard has R's locked modifiers and group at every point" \
  "$(echo "$CMP" | sed -n 's/^state //p')" same
check "B: its Caps Lock and Num Lock LEDs follow its locked modifiers at every point" \
  "$(echo "$CMP" | sed -n 's/^leds-follow //p')" yes
check "B: its LEDs equal R's wherever R's follow R's locked modifiers" "$(echo "$CMP" | sed -n 's/^leds //p')" same
echo "  points where R's LEDs do not say what R's locked modifiers say: $(echo "$CMP" | sed -n 's/^stale: //p')"
# (GTK 3 selects its XKB state events on XkbUseCoreKbd as its display opens: on B, on the reverse keyboard)
check "B: the GTK 3 entry's own Caps/Num Lock state (GdkKeymap) equals R's at every point" \
  "$(diff "$OUT/snap_gtk.R" "$OUT/snap_gtk.B" >/dev/null && echo same || echo different)" same
# the case: a GTK 3 entry's X client took the slot of an xev that had gone (the agent logs each client's arrival
# with -verbose), and still has the reverse keyboard, with all of the keymap's layouts and the desktop's locks
check "(the case) a shown GTK 3 entry's X client has the X client slot of an xev that had gone" \
  "$(awk '/xvfb: X client 0x[0-9a-f]+ is / { b = $5; n = $7; sub(",", "", n); if (n == "xev") x[b] = 1; else if (n == "python3" && (b in x)) r++ }
          END { print (r > 0) ? "yes" : "no" }' "$OUT/bridge.log")" yes
keys() { for f in sw s1 lk sc; do cat "$OUT/${f}_entry.$1.keys" 2>/dev/null; done; }
check "B: every key event GDK made in the shown GTK 3 entries equals R's (keycode, group, state, keyval, the key's layouts in GDK's keymap)" \
  "$(diff <(keys R) <(keys B) >/dev/null && echo same || echo different)" same
check "B: GTK 3's Ctrl+C and Ctrl+V with $SECOND active, and Ctrl+C with $FIRST, as on R" "$(sig B)" "$(sig R)"
check "B: ... the entry's text is R's" "$(text "$OUT/sc_entry.B")" "$(text "$OUT/sc_entry.R")"
check "B: ... and shown xev's C and Ctrl+C with $SECOND active: every KeyPress equals R's" \
  "$(diff "$OUT/sc_presses.R" "$OUT/sc_presses.B" >/dev/null && echo same || echo different)" same
for d in R B; do echo "--- $d: the shown windows' core keyboard"; cat "$OUT/snap_x.$d"; echo "--- $d: GTK 3's own lock state"; cat "$OUT/snap_gtk.$d"; done
RK=$(on B xinput list --id-only 'xwlbridge-reverse keyboard' 2>/dev/null)
RX=$(on B xinput list --id-only 'xwlbridge-reverse XTEST keyboard' 2>/dev/null)
echo "reverse keyboard $RK: $(names -i "$RK"); its XTest keyboard $RX: $(names -i "$RX"); core keyboard: $(names)"
check "B: the reverse master keyboard holds both sources" "$(names -i "$RK" | grep -c "^pc+$FIRST+$SECOND:2+")" 1
check "B: its XTest keyboard too" "$(names -i "$RX" | grep -c "^pc+$FIRST+$SECOND:2+")" 1
check "B: the core keyboard holds the active source alone, the first again by now (forward path)" "$(names)" "pc+$FIRST+inet(evdev)"
fi
echo quit >&7; [ "$REV" = 1 ] && echo quit >&8
grep -E 'keymap|reverse keyboard' "$OUT/bridge.log" | tail -12
echo "run_reverse_keymap.sh ($ENGINE, $LAYOUT, $FLAG, $SHELL_IS): $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
