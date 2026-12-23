#!/bin/bash
# Mouse buttons above 7, end to end: a headless gnome-shell, the bridge with
# -showwindows on the engine given as $2 (xvnc by default), an X client on the
# bridge's display (button_probe.py, once selecting core ButtonPress and once
# XI2 ButtonPress) and BTN_SIDE/BTN_EXTRA/BTN_FORWARD/BTN_BACK/BTN_TASK
# injected through GNOME's RemoteDesktop pointer (button_inject.py), as a
# remote-desktop client injects them; another session holds a pointer on the
# seat for the whole run (button_inject.py --hold says why), and the shell's
# startup overview is closed and its hot corner turned off first, since the
# overview takes the clicks. mutter (not Xwayland) passes only buttons up to
# 12 (BTN_TASK) in either direction: it drops every non-tablet code above
# BTN_TASK before a Wayland client sees it, logging "Unhandled evdev_button
# event". On the shell's own Xwayland (R), core and XI2 clients both get 8-12,
# all as real events. On the bridge's stock engines (xvnc, xvfb) a core client
# gets 8-12: 8-10 through XTest, 11/12 through the bridge's core-event fallback
# (send_event=1), since their XTest pointer has 10 buttons. An XI2 client there
# gets only 8-10, a known difference from R: 11/12 are core SendEvents, which
# carry no XI2 event. On -engine xwayland the pointer goes through the
# bridge's Wayland seat, so it is R's: core and XI2 clients get
# 8-12, every core press a real event (send_event=0), every XI2 press from the
# one slave xwayland-relative-pointer:N. Each probe run then injects 0x118,
# which must deliver
# nothing and must make gnome-shell log "Unhandled evdev_button event 0x118".
# The R checks run when the shell's own Xwayland can be found (its X socket
# and mutter's cookie); else the summary line says "R skipped".
# Then the buttons of the title bar, Minimise, Maximise and Close, press by
# press (header_buttons.py): the same X client framed by GNOME (mutter's
# frames client, as a GNOME session draws it) and by the bridge; what each
# press, slide and release does, and the colours the buttons are drawn with,
# must be the same. Last, presses that come with the pointer's entry into a
# window or right after it (entry_press.py): each must arrive, on both.
# SECTIONS="mouse", "header" or "entry" runs one part. Exit status: 0 when
# every check passed.
# Run it in a container or VM with gnome-shell, the engine and python3-xlib,
# never inside your own desktop session:
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_buttons.sh /xwlbridge xvnc
#
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_buttons.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
DISPLAY_NUM=${DISPLAY_NUM:-20}
SECTIONS=${SECTIONS:-mouse header entry}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_buttons.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in $ENGBIN python3 gnome-shell; do
  command -v $t >/dev/null || { echo "run_buttons.sh: $t is not installed here" >&2; exit 2; }
done
python3 -c 'import Xlib, gi' 2>/dev/null || { echo "run_buttons.sh: python3-xlib or python3-gi is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_buttons.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_buttons.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
# the probe of header_buttons.py: margins.py's files (the windows, the pointer's state, the window menu; one command
# at a time from $OUT/cmd, tab-separated) and screenshots
echo '{"uuid": "probe@test", "name": "probe", "description": "header buttons probe", "shell-version": ["49", "50"]}' \
  >"$EX/probe@test/metadata.json"
sed "s|@OUT@|$OUT|g" >"$EX/probe@test/extension.js" <<'J'
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
const row = w => { const r = w.get_frame_rect(); const b = w.get_buffer_rect();
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
        bx: b.x, by: b.y, bw: b.width, bh: b.height, max: w.is_maximized(), min: w.minimized}); };
export default class Probe extends Extension {
    enable() {
        // (a window is on the screen for the first time: entry_press.py)
        this._new = [];
        this._map = global.window_manager.connect('map', (_wm, actor) => this._new.push(actor.meta_window));
        this._paint = global.stage.connect('after-paint', () => {
            if (!this._new.length) return;
            const f = Gio.File.new_for_path('@OUT@/maps.jsonl').append_to(Gio.FileCreateFlags.NONE, null);
            for (const w of this._new.splice(0)) f.write_all(row(w) + '\n', null);
            f.close(null);
        });
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 40, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('headerprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _tick() {
        const wins = global.get_window_actors().map(a => a.meta_window);
        GLib.file_set_contents('@OUT@/desk.jsonl', wins.map(row).join('\n') + '\n');
        const [x, y] = global.get_pointer();
        const sa = Main.wm._windowMenuManager ? Main.wm._windowMenuManager._sourceActor : null;
        GLib.file_set_contents('@OUT@/state.json', JSON.stringify({t: Date.now(), ptr: [x, y],
            menu: sa ? {visible: sa.visible, x: sa.x, y: sa.y} : null}));
        const [, c] = GLib.file_get_contents('@OUT@/cmd');
        GLib.unlink('@OUT@/cmd');
        const [verb, title, a, b, e, f, path] = new TextDecoder().decode(c).trimEnd().split('\t');
        const w = wins.find(w => w.get_title() === title);
        if (w && verb === 'move') w.move_frame(true, +a, +b);
        if (w && verb === 'frame') w.move_resize_frame(true, +a, +b, +e, +f);
        if (w && verb === 'max') w.maximize();
        if (w && verb === 'normal') {
            if (w.minimized) { w.unminimize(); w.activate(global.get_current_time()); }
            if (w.get_maximize_flags()) w.unmaximize();
        }
        if (verb === 'closemenu') { const m = Main.wm._windowMenuManager._manager; if (m.activeMenu) m.activeMenu.close(); }
        if (verb === 'shot') {
            const stream = Gio.File.new_for_path(path).replace(null, false, Gio.FileCreateFlags.NONE, null);
            new Shell.Screenshot().screenshot_area(+a, +b, +e, +f, stream, (o, res) => {
                try { o.screenshot_area_finish(res); } catch (x) { log('headerprobe: shot ' + x); }
                stream.close(null);
                GLib.file_set_contents(path + '.done', '');
            });
        }
    }
    disable() { GLib.source_remove(this._id); global.window_manager.disconnect(this._map);
        global.stage.disconnect(this._paint); }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.desktop.wm.preferences button-layout 'appmenu:minimize,maximize,close'
# button_inject.py moves the pointer into the top-left corner first: with the
# hot corner on, that toggles the overview, which takes the clicks
gsettings set org.gnome.desktop.interface enable-hot-corners false
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
# the settings portal every GNOME desktop runs: the bridge reads the title bar's settings there
[[ " $SECTIONS " == *" header "* ]] && { python3 -B "$HERE/ux_pixels/uxportal.py" >"$OUT/portal.out" 2>&1 & PIDS="$PIDS $!"; }
# (XDG_CURRENT_DESKTOP: mutter's frames client loads libadwaita then, as in a GNOME session)
XDG_CURRENT_DESKTOP=GNOME gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
# The session starts in the overview (gnome-shell's startup animation shows
# it), and the overview's grab takes the pointer from every window: close it,
# through org.gnome.Shell's OverviewActive, once the startup has shown it.
overview() {
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Get org.gnome.Shell OverviewActive 2>/dev/null
}
for i in $(seq 100); do overview | grep -q true && break; sleep 0.1; done
for i in $(seq 50); do
  overview | grep -q false && break
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Set org.gnome.Shell OverviewActive "<false>" >/dev/null 2>&1
  sleep 0.2
done
overview | grep -q false || echo "run_buttons.sh: the overview did not close: $(overview)" >&2
# a pointer on the seat for the whole run, as on a desktop with a mouse (see
# button_inject.py --hold): each injection's session adds its own for a moment
python3 "$HERE/button_inject.py" --hold "$OUT/hold.ready" >"$OUT/hold.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -e "$OUT/hold.ready" ] && break; sleep 0.1; done
[ -e "$OUT/hold.ready" ] || echo "run_buttons.sh: the holding RemoteDesktop session did not start" >&2
# the shell's own Xwayland (R), if it starts: its display and cookie
RX=""
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [ -n "$RXAUTH" ]; then
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && RX=:$RX
fi
PASS=0 FAIL=0
check() {
  if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else
    FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"
  fi
}
# run_probe DISPLAY XAUTHORITY MODE WANT LABEL: start the probe, inject the
# five codes, check nothing more arrives for 0x118, stop it. MODE is core or
# xi2. WANT is the space-separated X button numbers the probe must log; what
# each press came as goes to $OUT/detail.LABEL (button_probe.py --detail).
run_probe() {
  local disp=$1 auth=$2 mode=$3 want=$4 label=$5
  local out="$OUT/buttons.$label" stop="$OUT/stop.$label"
  local flags=(--detail "$OUT/detail.$label")
  [ "$mode" = xi2 ] && flags+=(--xi2)
  if [ -n "$auth" ]; then
    DISPLAY="$disp" XAUTHORITY="$auth" python3 "$HERE/button_probe.py" --out "$out" --stop "$stop" "${flags[@]}" >"$OUT/probe.$label.log" 2>&1 & local probe=$!
  else
    DISPLAY="$disp" python3 "$HERE/button_probe.py" --out "$out" --stop "$stop" "${flags[@]}" >"$OUT/probe.$label.log" 2>&1 & local probe=$!
  fi
  PIDS="$PIDS $probe"
  for i in $(seq 100); do [ -e "$out.ready" ] && break; sleep 0.1; done
  if [ ! -e "$out.ready" ]; then
    echo "FAIL $label: the probe did not start"; FAIL=$((FAIL+1)); touch "$stop"; wait "$probe" 2>/dev/null; return 1
  fi
  sleep 1
  python3 "$HERE/button_inject.py" --codes 0x113 0x114 0x115 0x116 0x117 >"$OUT/inject.$label.log" 2>&1
  sleep 1
  local before=$(wc -l <"$out" 2>/dev/null || echo 0)
  local warned_before=$(unhandled_118)
  python3 "$HERE/button_inject.py" --codes 0x118 >>"$OUT/inject.$label.log" 2>&1
  sleep 1
  local after=$(wc -l <"$out" 2>/dev/null || echo 0)
  local warned=$(( $(unhandled_118) - warned_before ))
  touch "$stop"
  wait "$probe" 2>/dev/null
  local got=$(tr '\n' ' ' <"$out" 2>/dev/null | sed 's/ $//')
  echo "$label: probe logged [$got]; 0x118: $((after - before)) delivered, $warned 'Unhandled evdev_button event 0x118' line(s)"
  check "$label: buttons" "$got" "$want"
  check "$label: 0x118 delivers nothing" "$after" "$before"
  check "$label: gnome-shell refused 0x118" "$([ "$warned" -ge 1 ] && echo yes || echo "no ($warned lines)")" yes
}
# gnome-shell's warnings for the refused 0x118 (mutter's meta-seat-impl.c), so far
unhandled_118() { grep -c 'Unhandled evdev_button event 0x118' "$OUT/shell.log" 2>/dev/null || true; }
R_RAN="R skipped"
if [[ " $SECTIONS " != *" mouse "* ]]; then
  R_RAN="R's mouse buttons not run"
elif [ -n "$RX" ]; then
  echo "reference X display: $RX; cookie: $RXAUTH"
  R_RAN="R checked on $RX"
  run_probe "$RX" "$RXAUTH" core "8 9 10 11 12" "R-core"
  run_probe "$RX" "$RXAUTH" xi2 "8 9 10 11 12" "R-xi2"
else
  echo "reference X display: none (the shell's own Xwayland did not start): R skipped"
fi
"$BRIDGE" -verbose -engine "$ENGINE" -display "$DISPLAY_NUM" -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
bridge_up "$DISPLAY_NUM"; sleep 2
if [[ " $SECTIONS " == *" mouse "* ]]; then
run_probe ":$DISPLAY_NUM" "" core "8 9 10 11 12" "B-core"
if [ "$ENGINE" = xwayland ]; then
  # the seat's buttons are R's: real core events, XI2 from one slave
  run_probe ":$DISPLAY_NUM" "" xi2 "8 9 10 11 12" "B-xi2"
  check "B-core: every press a real event (send_event 0)" \
    "$(awk '{print $2}' "$OUT/detail.B-core" 2>/dev/null | sort -u | tr '\n' ' ' | sed 's/ $//')" "0"
  check "B-xi2: every press from the seat's xwayland-relative-pointer" \
    "$(awk '{print $2}' "$OUT/detail.B-xi2" 2>/dev/null | sed 's/:[0-9]*$//' | sort -u | tr '\n' ' ' | sed 's/ $//')" \
    "xwayland-relative-pointer"
  routed=no; grep -q "pointer goes to Xwayland through the Wayland seat" "$OUT/bridge.log" && routed=yes
  check "B: the bridge routes the pointer through its seat" "$routed" yes
else
  # a known difference from R: the bridge's 11/12 are core SendEvents
  run_probe ":$DISPLAY_NUM" "" xi2 "8 9 10" "B-xi2"
fi
echo "gnome-shell logged 'Unhandled evdev_button event 0x118' $(unhandled_118) time(s)"
fi
if [[ " $SECTIONS " == *" header "* ]]; then
  if [ -z "$RX" ]; then
    check "the title bar's buttons: R is there to compare with" no yes
  else
    # the session's settings on R's display, as gnome-settings-daemon gives them (the frames client reads the title
    # bar's click actions there)
    if [ -x /usr/libexec/gsd-xsettings ]; then
      env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" /usr/libexec/gsd-xsettings >"$OUT/gsd.log" 2>&1 & PIDS="$PIDS $!"
      sleep 1; export XSETTINGS_ON_R=1
    fi
    OUT="$OUT" RDISPLAY="$RX" RXAUTH="$RXAUTH" BDISPLAY=":$DISPLAY_NUM" PYTHONDONTWRITEBYTECODE=1 \
      python3 "$HERE/header_buttons.py" run "R B" 2>"$OUT/header.err" | tee "$OUT/header.txt"
    read -r p f <<<"$(sed -n 's/^header_buttons.py: \([0-9]*\) passed, \([0-9]*\) failed$/\1 \2/p' "$OUT/header.txt")"
    [ -n "${p:-}" ] || { p=0; f=1; echo "FAIL the title bar's buttons: header_buttons.py did not finish"; tail -20 "$OUT/header.err"; }
    PASS=$((PASS + p)); FAIL=$((FAIL + f))
  fi
fi
if [[ " $SECTIONS " == *" entry "* ]]; then
  if [ -z "$RX" ]; then
    check "a press with the pointer's entry: R is there to compare with" no yes
  else
    OUT="$OUT" RDISPLAY="$RX" RXAUTH="$RXAUTH" BDISPLAY=":$DISPLAY_NUM" PYTHONDONTWRITEBYTECODE=1 \
      python3 "$HERE/entry_press.py" run "R B" 2>"$OUT/entry.err" | tee "$OUT/entry.txt"
    read -r p f <<<"$(sed -n 's/^entry_press.py: \([0-9]*\) passed, \([0-9]*\) failed$/\1 \2/p' "$OUT/entry.txt")"
    [ -n "${p:-}" ] || { p=0; f=1; echo "FAIL a press with the pointer's entry: entry_press.py did not finish"; tail -20 "$OUT/entry.err"; }
    PASS=$((PASS + p)); FAIL=$((FAIL + f))
  fi
fi
echo "engine $ENGINE; $R_RAN; checks passed $PASS, failed $FAIL"
if [ "$FAIL" != 0 ]; then
  echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log" | cut -c1-300
  for f in "$OUT"/inject.*.log "$OUT"/probe.*.log "$OUT"/hold.log; do [ -e "$f" ] && { echo "--- $f"; cat "$f"; }; done
  exit 1
fi
