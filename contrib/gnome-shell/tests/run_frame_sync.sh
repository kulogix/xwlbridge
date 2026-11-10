#!/bin/bash
# _NET_WM_SYNC_REQUEST frame sync (S8), end to end, on the bridge (B) and on GNOME's own Xwayland (R): a headless
# gnome-shell (GNOME 49/50) with xwlbridge-windows@xwlbridge and a probe extension (it reports each window's frame,
# its size changes and its actor's first-frame signal, with GLib.get_monotonic_time, and maximises or restores a
# window on request), the bridge given as $1 running -showwindows -verbose on the engine given as $2 (xvnc by
# default), sync_probe.py X clients with SYNC counters, and real pointer input through ct_input.py. Every case runs
# on R and on B, and the table compares them:
#   - the sync atoms in _NET_SUPPORTED;
#   - drag resizes from 3 px outside the bottom-right corner (30 moves of +4,+3, 16 ms apart, then release) of an
#     extended-counter window drawing 0 and 40 ms after each ConfigureNotify, of a gtk-like one (odd at each frame's
#     start, even at its end, the next frame only after _NET_WM_FRAME_DRAWN), of a whole-cell one (WM_NORMAL_HINTS
#     PResizeInc 10x20, plus a 1 px reversing step) and of a basic-counter one whose
#     counter starts at 2400 (and the same basic window unmapped, mapped again and dragged again): every request's
#     data, request-to-ConfigureNotify time, ConfigureNotifies while a request is unanswered, resizes per drag, and
#     the longest gap between two resizes (a 1 s freeze shows there);
#   - maximise and restore by the desktop (MetaWindow.maximize/unmaximize): requests (none on R);
#   - ten gtk-like frames at rest: each even value's _NET_WM_FRAME_DRAWN delay and _NET_WM_FRAME_TIMINGS words,
#     and a gtk-like window animating while it is dragged (its frames' delays and the drag's steps);
#   - an extended window at map (even): its first FRAME_DRAWN/FRAME_TIMINGS;
#   - a window without any counter at map (`none`): the first-frame baseline of the show pipeline;
#   - an extended counter odd at map and even 400 ms later: the first-frame signal's time after the map;
#   - a dialog (another client's, WM_TRANSIENT_FOR, no counter) of an extended window, 150 ms after the parent's map
#     (`evendlg`): the dialog's first frame after its map;
#   - v_frozendialog: the same dialog of a window odd at map and even 2000 ms later (`odddlg`): when and where the
#     dialog is shown during the freeze (its offset from centred on the parent), the final focus, and a screenshot
#     during the freeze (the parent paints 3366cc, the dialog cc6633) and after it; the same with a modal dialog
#     (_NET_WM_STATE_MODAL, attached: `oddmodal`, and its control without the odd counter, `evenmodal`: the
#     dialog's place relative to its parent); and clicks on the frozen parent's client area and title band and a key
#     during the freeze, and the same client-area click after the even write (`oddclick`: which X window gets them);
#   - a drag whose requests are never answered: when the next resize comes after the first request, the requests
#     until a counter write 1300 ms after it, and the first request after that write;
#   - with python3-gi's Gtk 3.0: a GTK 3 window's counter values (an alarm on each of its counters) around its map
#     and one drag (gtk3_sync_probe.py), its draws and their GDK state, and which frame B commits first.
# B's -verbose log is checked as well: no content commit of a sync window ("committed a sync frame") between one of
# its requests and its answer, except at the 1 s timeout; the run exits non-zero on such a commit. TARGETS="R" runs R
# alone (no bridge needed: give any path as $1), TARGETS="B" the bridge alone; ONLY=case,... runs those cases;
# SCALE=2 runs the desktop at 2x on a 2560x1440 monitor (set before the bridge starts, so B's S is 2); KBD=1 puts a
# keyboard (and pointer) on the desktop's seat before any probe maps (ct_input.py --serve: otherwise the seat has
# none until the first ct_input.py gesture, so no window gets the keyboard at its map). Run it
# in a container or VM with gnome-shell, the engine, python3-xlib and libei, never inside your own desktop session (it
# refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_frame_sync.sh /xwlbridge xvnc
#
# Pacing: this headless shell presents each frame at its paint (a virtual monitor, no vblank), so R answers a
# gtk-like frame's even value with FRAME_DRAWN at once (about 0.7 ms) and an animation on R is unpaced, while B's
# FRAME_DRAWN waits for the compositor's next refresh-paced paint (one refresh interval): docs/no-split.md.
# OUT=dir keeps the logs (each probe's JSON, desk.json, bridge.log). Exit status: 0 when every case ran and B's log
# has no commit inside a request. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_frame_sync.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
TARGETS=${TARGETS:-R B}; SCALE=${SCALE:-1}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_frame_sync.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
for t in gnome-shell python3 xprop; do command -v $t >/dev/null || { echo "run_frame_sync.sh: $t is not installed here" >&2; exit 2; }; done
[[ " $TARGETS " == *" B "* ]] && { command -v $ENGBIN >/dev/null || { echo "run_frame_sync.sh: $ENGBIN is not installed here" >&2; exit 2; }; }
python3 -c 'import Xlib' 2>/dev/null || { echo "run_frame_sync.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_frame_sync.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_frame_sync.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'touch "$OUT"/done.* 2>/dev/null; sleep 0.3; kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "frame-sync probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
export default class Probe extends Extension {
    enable() {
        this._log = [];
        const x11 = mw => mw.get_client_type() === Meta.WindowClientType.X11;
        const hook = actor => {
            const mw = actor.meta_window;
            if (!mw || actor._probe) return;
            actor._probe = true;
            const all = () => global.get_window_actors().map(a => a.meta_window).map(w => {
                const r = w.get_frame_rect(); const p = w.get_transient_for();
                return {title: w.get_title(), x11: x11(w), mapped: w.mapped, frame: [r.x, r.y, r.width, r.height],
                    parent: p ? p.get_title() : null, focus: global.display.focus_window === w};
            });
            actor.connect('first-frame', () => { const r = mw.get_frame_rect(); this._log.push({t: GLib.get_monotonic_time(), ev: 'first-frame',
                title: mw.get_title(), x11: x11(mw), frame: [r.x, r.y, r.width, r.height], all: all()}); });
            mw.connect('shown', () => { const r = mw.get_frame_rect(); this._log.push({t: GLib.get_monotonic_time(), ev: 'shown',
                title: mw.get_title(), x11: x11(mw), frame: [r.x, r.y, r.width, r.height], all: all()}); });
            this._log.push({t: GLib.get_monotonic_time(), ev: 'actor', title: mw.get_title(), x11: x11(mw)});
            mw.connect('size-changed', () => { const r = mw.get_frame_rect();
                this._log.push({t: GLib.get_monotonic_time(), ev: 'size', title: mw.get_title(), x11: x11(mw),
                    w: r.width, h: r.height}); });
        };
        global.get_window_actors().forEach(hook);
        this._added = global.window_group.connect('child-added', (g, a) => hook(a));
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
                Main.overview.hide();
            const wins = global.get_window_actors().map(a => a.meta_window).map(w => {
                const r = w.get_frame_rect();
                return {title: w.get_title(), x11: x11(w), frame: [r.x, r.y, r.width, r.height]};
            });
            // v_frozendialog: each window's (mapped, actor visible, opacity, focus, frame) as it changes
            this._seen = this._seen || new Map();
            global.get_window_actors().forEach(a => { const w = a.meta_window; if (!w) return;
                const r = w.get_frame_rect();
                const st = JSON.stringify([w.mapped, a.visible, a.opacity, global.display.focus_window === w,
                    [r.x, r.y, r.width, r.height], w.get_transient_for() ? w.get_transient_for().get_title() : null,
                    a.get_children().map(c => [c.constructor.name, Math.round(c.x), Math.round(c.y), Math.round(c.width), Math.round(c.height), c.reactive])]);
                if (this._seen.get(a) !== st) { this._seen.set(a, st);
                    this._log.push({t: GLib.get_monotonic_time(), ev: 'state', title: w.get_title(), x11: x11(w),
                        state: JSON.parse(st)}); } });
            GLib.file_set_contents('$OUT/desk.json', JSON.stringify({windows: wins, log: this._log}));
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (ok) {
                    GLib.unlink('$OUT/cmd');
                    const [verb, title, x] = new TextDecoder().decode(c).trim().split(' ');
                    const w = global.get_window_actors().map(a => a.meta_window)
                        .find(w => w.get_title() === title && String(x11(w)) === x);
                    if (w && verb === 'max') w.maximize();
                    if (w && verb === 'unmax') w.unmaximize();
                    if (w && verb === 'raise') w.activate(global.get_current_time());
                    if (verb === 'shot') {  // v_frozendialog: the whole stage, FILE.done when written
                        const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
                        this._log.push({t: GLib.get_monotonic_time(), ev: 'shot', title: title, x11: false});
                        new Shell.Screenshot().screenshot_area(0, 0, 1280, 720, stream, (o, res) => {
                            try { o.screenshot_area_finish(res); } catch (err) { log('probe: shot ' + err); }
                            stream.close(null);
                            GLib.file_set_contents(title + '.done', '');
                        });
                    }
                }
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id);
        global.window_group.disconnect(this._added);
        Main.layoutManager.disconnectObject(this);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
# GNOME's own Xwayland (R) is the X display that appears with the shell; stale sockets would hide it
rm -f /tmp/.X11-unix/X* 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor "$([ "$SCALE" = 1 ] && echo 1280x720 || echo 2560x1440)" \
  >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 50); do RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && break; sleep 0.1; done
[ -n "$RX" ] && RX=:$RX
RA=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [ "$SCALE" != 1 ]; then
  python3 - "$SCALE" <<'P' || echo "run_frame_sync.sh: could not set the monitor's scale to $SCALE" >&2
import sys, dbus
want = float(sys.argv[1])
o = dbus.SessionBus().get_object('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig')
serial, mons, lms, props = o.GetCurrentState(dbus_interface='org.gnome.Mutter.DisplayConfig')
conn = mons[0][0][0]
mode = next(m for m in mons[0][1] if m[6].get('is-current'))
scale = min(mode[5], key=lambda s: abs(float(s) - want))
o.ApplyMonitorsConfig(serial, dbus.UInt32(1), [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0),
                      True, [(conn, mode[0], dbus.Dictionary({}, signature='sv'))])],
                      dbus.Dictionary({}, signature='sv'), dbus_interface='org.gnome.Mutter.DisplayConfig')
P
  sleep 3
fi
if [[ " $TARGETS " == *" B "* ]]; then
  "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
fi
for i in $(seq 100); do [ -s "$OUT/desk.json" ] && break; sleep 0.1; done; sleep 1
if [ -n "${KBD:-}" ]; then
  mkfifo "$OUT/kbd.fifo"; python3 "$HERE/ct_input.py" --serve <"$OUT/kbd.fifo" >"$OUT/kbd.log" 2>&1 & PIDS="$PIDS $!"
  exec 7>"$OUT/kbd.fifo"; sleep 2
fi
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R ${RX:-none}; B :20; targets $TARGETS; scale $SCALE"
[[ " $TARGETS " == *" R "* ]] && [ -z "$RX" ] && { echo "run_frame_sync.sh: GNOME's own Xwayland did not appear" >&2; exit 2; }
REPORT="python3 $HERE/frame_sync_report.py"
# shot FILE: the stage as the probe extension sees it, saved as FILE (waits up to 5 s for it)
shot() { rm -f "$1" "$1.done"; echo "shot $1 x" >"$OUT/cmd"; for i in $(seq 100); do [ -e "$1.done" ] && break; sleep 0.05; done; }
picked() { [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$1,"* ]]; }
# xenv T: the environment of target T's X clients
xenv() { if [ "$1" = R ]; then echo "-u WAYLAND_DISPLAY DISPLAY=$RX XAUTHORITY=$RA"; else echo "-u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20"; fi; }
x11of() { [ "$1" = R ] && echo true || echo false; }
# frame T TITLE: the window's frame on the desktop as "x y w h" (empty while it is not there)
frame() { $REPORT frame "$OUT/desk.json" "$2" "$(x11of "$1")"; }
waitframe() { local f; for i in $(seq 100); do f=$(frame "$1" "$2"); [ -n "$f" ] && { echo "$f"; return 0; }; sleep 0.05; done; return 1; }
# drag T TITLE N SLEEP [BACK]: press 3 px outside the bottom-right corner, N moves of +4,+3 SLEEP ms
# apart, then (BACK, a 1 px reversing step inside the last cell) BACK px back, release
drag() { local fx fy fw fh x y args i back=${5:-0}
  read -r fx fy fw fh <<<"$(waitframe "$1" "$2")" || return 1
  x=$((fx + fw + 3)); y=$((fy + fh + 3)); args="move $x $y sleep 50 press $x $y sleep 50"
  for i in $(seq "$3"); do x=$((x + 4)); y=$((y + 3)); args="$args move $x $y sleep $4"; done
  if [ "$back" != 0 ]; then x=$((x - back)); y=$((y - back)); args="$args move $x $y sleep $4"; fi
  python3 "$HERE/ct_input.py" $args sleep 30 release >>"$OUT/input.log" 2>&1
}
# probe T CASE MODE ARGS...: start sync_probe.py on target T (title CASE-T), wait for its window
probe() { local t=$1 case=$2 mode=$3; shift 3; local title=$case-$t
  rm -f "$OUT/done.$title" "$OUT/$title.json"
  env $(xenv "$t") python3 "$HERE/sync_probe.py" "$title" "$mode" "$OUT/$title.json" "$OUT/done.$title" "$@" \
    >"$OUT/$title.log" 2>&1 & PROBE=$!
  waitframe "$t" "$title" >/dev/null || echo "  ($title did not appear on the desktop)"
}
finish() { local title=$1; touch "$OUT/done.$title"; wait "$PROBE" 2>/dev/null
  for i in $(seq 50); do [ -s "$OUT/$title.json" ] && break; sleep 0.1; done; }
summary() { # T CASE KIND [BRIDGE_LOG]
  $REPORT case "$OUT/$2-$1.json" "$OUT/desk.json" "$(x11of "$1")" "$3" ${4:+"$4"} >>"$OUT/metrics.$1.jsonl" \
    || echo "{\"case\": \"$2\", \"error\": \"no data\"}" >>"$OUT/metrics.$1.jsonl"
}
for T in $TARGETS; do
  : >"$OUT/metrics.$T.jsonl"
  echo "--- $T $([ "$T" = R ] && echo "$RX" || echo :20)"
  env $(xenv "$T") xprop -root _NET_SUPPORTED >"$OUT/supported.$T" 2>&1
  $REPORT supported "$OUT/supported.$T" >>"$OUT/metrics.$T.jsonl"
  for c in "d0 --draw-ms 0" "d40 --draw-ms 40" "gtk --gtk-like"; do
    read -r name args <<<"$c"; picked "$name" || continue
    probe "$T" "$name" extended $args --run-ms 6000; sleep 0.5
    drag "$T" "$name-$T" 30 16; sleep 1.5; finish "$name-$T"; summary "$T" "$name" drag
  done
  if picked inc; then
    # whole cells (Emacs's GTK 3 build) and a 1 px reversing step: a step inside a cell asks for
    # no X resize, so a request sent with it would never be answered (D1: no 1 s freeze)
    probe "$T" inc extended --resize-inc 10x20 --run-ms 6000; sleep 0.5
    drag "$T" "inc-$T" 30 16 1; sleep 1.5; finish "inc-$T"; summary "$T" inc drag
  fi
  if picked anim; then
    # a gtk-like window animating (every frame waits for FRAME_DRAWN) while it is dragged: frames
    # whose even value comes while a request is unanswered
    probe "$T" anim extended --gtk-like --frames 100000 --frames-at 300 --run-ms 7000; sleep 0.8
    drag "$T" "anim-$T" 30 16; sleep 1.5; finish "anim-$T"; summary "$T" anim anim
  fi
  if picked basic; then
    probe "$T" basic basic --counter-start 2400 --run-ms 6000; sleep 0.5
    drag "$T" "basic-$T" 30 16; sleep 1.5; finish "basic-$T"; summary "$T" basic drag
  fi
  if picked reshow; then
    probe "$T" reshow basic --reshow-at 1800 --run-ms 7000; sleep 0.5
    drag "$T" "reshow-$T" 15 16; sleep 2.2
    drag "$T" "reshow-$T" 15 16; sleep 1.5; finish "reshow-$T"; summary "$T" reshow drag
  fi
  if picked max; then
    probe "$T" max extended --run-ms 6000; sleep 0.8
    echo "max max-$T $(x11of "$T")" >"$OUT/cmd"; sleep 1.2
    echo "unmax max-$T $(x11of "$T")" >"$OUT/cmd"; sleep 1.2; finish "max-$T"; summary "$T" max drag
  fi
  if picked frames; then
    probe "$T" frames extended --gtk-like --frames 10 --frames-at 800 --run-ms 6000; sleep 2.5
    finish "frames-$T"; summary "$T" frames frames
  fi
  if picked map; then
    probe "$T" map extended --run-ms 6000; sleep 1.5; finish "map-$T"; summary "$T" map map
  fi
  if picked none; then
    # the bridge's show pipeline without any counter: the baseline for the first-frame gap
    probe "$T" none none --run-ms 4000; sleep 1.5; finish "none-$T"; summary "$T" none map
  fi
  if picked odd; then
    probe "$T" odd extended --odd-at-map --even-after 400 --run-ms 6000; sleep 1.5
    finish "odd-$T"; summary "$T" odd odd
  fi
  for c in "odddlg" "oddmodal --dialog-modal"; do
    read -r name args <<<"$c"; picked "$name" || continue
    # v_frozendialog: an extended counter odd at map, even 2000 ms later, and a dialog of it (another X client,
    # WM_TRANSIENT_FOR; oddmodal: _NET_WM_STATE_MODAL too) mapped 150 ms after the map: when and where the dialog is
    # shown, and a screenshot during the freeze and after it (the parent paints 3366cc, the dialog cc6633)
    title=$name-$T; rm -f "$OUT/done.$title" "$OUT/$title.json"
    env $(xenv "$T") python3 "$HERE/sync_probe.py" "$title" extended "$OUT/$title.json" "$OUT/done.$title" \
      --odd-at-map --even-after 2000 --dialog-at 150 --fill-rgb 3366cc $args --run-ms 6000 >"$OUT/$title.log" 2>&1 & PROBE=$!
    sleep 1.2; shot "$OUT/$title-freeze.png"; sleep 1.6; shot "$OUT/$title-thawed.png"; sleep 0.3
    finish "$title"; summary "$T" "$name" dlg
  done
  if picked oddclick; then
    # v_frozendialog review: the odddlg setup (even at 3000 ms); 1.2 s after the start a click inside the
    # invisible parent's client area outside the dialog (460,500), then one on its title band (600,226),
    # then a key: which X window gets them while the parent is frozen
    title=oddclick-$T; rm -f "$OUT/done.$title" "$OUT/$title.json"
    env $(xenv "$T") python3 "$HERE/sync_probe.py" "$title" extended "$OUT/$title.json" "$OUT/done.$title" \
      --odd-at-map --even-after 3000 --dialog-at 150 --fill-rgb 3366cc --log-input --run-ms 9000 >"$OUT/$title.log" 2>&1 & PROBE=$!
    sleep 1.2; shot "$OUT/$title-before.png"
    python3 "$HERE/ct_input.py" mark warm move 100 650 sleep 150 move 110 655 sleep 150 \
      mark move1 move 460 500 sleep 120 mark click1 click 1 sleep 250 \
      mark move2 move 600 226 sleep 120 mark click2 click 1 sleep 250 mark key key a sleep 100 >>"$OUT/input-$title.log" 2>&1
    sleep 0.2; shot "$OUT/$title-after.png"
    # the control: after the even write (3000 ms after the map) the same client-area click must reach the parent
    # (--run-ms 9000: the review ran 6000 and R's control came after the windows were gone)
    sleep 1.3; python3 "$HERE/ct_input.py" mark warm2 move 100 650 sleep 150 move 110 655 sleep 150 \
      mark move3 move 460 500 sleep 120 mark click3 click 1 sleep 250 >>"$OUT/input-$title.log" 2>&1
    sleep 1.0
    finish "$title"; summary "$T" oddclick dlgclick
  fi
  if picked evendlg; then
    # a dialog of a normal parent: an extended window shown at once and, 150 ms after its map, a dialog of it
    # (another X client, WM_TRANSIENT_FOR, no counter): the dialog's first frame (v_frozendialog's control)
    probe "$T" evendlg extended --dialog-at 150 --fill-rgb 3366cc --run-ms 4000; sleep 1.7
    finish "evendlg-$T"; summary "$T" evendlg map
  fi
  if picked evenmodal; then
    # oddmodal's control: the modal dialog of a parent shown at once (an attached dialog is centred on both axes
    # of its parent, constraints.c:1248-1293, not by place.c's third)
    title=evenmodal-$T; rm -f "$OUT/done.$title" "$OUT/$title.json"
    env $(xenv "$T") python3 "$HERE/sync_probe.py" "$title" extended "$OUT/$title.json" "$OUT/done.$title" \
      --dialog-at 150 --fill-rgb 3366cc --dialog-modal --run-ms 4000 >"$OUT/$title.log" 2>&1 & PROBE=$!
    sleep 1.2; shot "$OUT/$title-shown.png"; sleep 0.5
    finish "$title"; summary "$T" evenmodal dlg
  fi
  if picked never; then
    probe "$T" never extended --never-answer --write-after 1300 --run-ms 9000; sleep 0.5
    drag "$T" "never-$T" 150 16; sleep 2.5; finish "never-$T"; summary "$T" never never
  fi
  if picked gtk3 && python3 -c 'import gi; gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")' 2>/dev/null; then
    rm -f "$OUT/done.gtk3-$T" "$OUT/gtk3-$T.json"
    env $(xenv "$T") GDK_BACKEND=x11 python3 "$HERE/gtk3_sync_probe.py" "gtk3-$T" "$OUT/gtk3-$T.json" "$OUT/done.gtk3-$T" \
      >"$OUT/gtk3-$T.log" 2>&1 & PROBE=$!
    waitframe "$T" "gtk3-$T" >/dev/null || echo "  (gtk3-$T did not appear on the desktop)"
    sleep 1; drag "$T" "gtk3-$T" 30 16; sleep 1.5; finish "gtk3-$T"
    summary "$T" gtk3 gtk3 "$([ "$T" = B ] && echo "$OUT/bridge.log")"
  fi
done
$REPORT table "$OUT" $TARGETS
rc=0
if [[ " $TARGETS " == *" B "* ]]; then
  echo "--- B's -verbose log: content commits of sync windows inside a request"
  $REPORT blog "$OUT/bridge.log" || rc=1
  grep -c 'panicked' "$OUT/bridge.log" | grep -qx 0 || { echo "FAIL the bridge panicked"; rc=1; }
fi
grep -q '"error"' "$OUT"/metrics.*.jsonl && { echo "FAIL a case gave no data:"; grep -h '"error"' "$OUT"/metrics.*.jsonl; rc=1; }
echo "logs: $OUT"
exit $rc
