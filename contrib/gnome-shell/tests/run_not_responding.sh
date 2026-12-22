#!/bin/bash
# P2 "not responding": an X client that stops answering _NET_WM_PING gets GNOME's own "not responding" dialog, Force
# Quit kills only that client, and the close timestamps are mutter's. Every case runs on GNOME's own Xwayland (R) and
# on the bridge (B: $1 with -showwindows on the engine $2, xvnc by default) in one headless GNOME Shell 50 session,
# with real input from ct_input.py (mutter's EIS: Clutter events on R, wl_pointer/wl_keyboard events on B), and both
# results are printed side by side. Every row is a check with R's value as the expectation (times within 100 ms);
# with SIDES=R alone, R is checked against the facts read in mutter's source instead. The X client is ping_probe.py
# (python3-xlib) and a second X connection watches its window (ping_probe.py watch); a probe extension reports the
# window's 'close-dialog' child, its title, the effect on the window actor's first child (GLib.get_monotonic_time(),
# the clock of the X client's time.monotonic()), the cursor sprite and screenshots.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_not_responding.sh /xwlbridge [xvnc|xvfb]
#
# SIDES="R B" (default) or one of them; ONLY=motion,timeout,... runs some cases; NOFEATURE=1 removes 'not-responding'
# from the window extension's FEATURES in its scratch copy (B must then FAIL the dialog rows). OUT=dir keeps the logs.
# Exit status: 0 when every check passed.
#
# Nothing waits on a fixed delay for something a log can show (a0a67af's shape for run_grabs.sh): a client says
# ready once its window is mapped and synced, its watcher once it is watching, and every step waits for the event it
# stands for - gnome-shell's own state (the probe extension's state.json and shell.events) and the clients' logs -
# for 30 s at most, saying what it waited for when it gives up. The delays that stay are: the pacing inside one
# ct_input.py session (the ping counts are the input's pacing), the not-responding timeouts and the resume's
# show+1000 ms (the rows measure them), and the absences that can only be shown by waiting (the 2 s of the noping
# case and after the answering client's last move, the 1 s after a delete that must not be pinged, the 0.4 s of
# the dialog's fade-in before its dimmed pixel is read).
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_not_responding.sh /path/to/xwlbridge [xvnc|xvfb]}; ENGINE=${2:-xvnc}
SIDES=${SIDES:-R B}
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; *) echo "run_not_responding.sh: ENGINE is xvnc or xvfb" >&2; exit 2 ;; esac
need="gnome-shell python3"; [[ " $SIDES " == *" B "* ]] && need="$need $ENGBIN"
for t in $need; do command -v $t >/dev/null || { echo "run_not_responding.sh: $t is not installed here" >&2; exit 2; }; done
python3 -c 'import Xlib' 2>/dev/null || { echo "run_not_responding.sh: python3-xlib is not installed here" >&2; exit 2; }
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_not_responding.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_not_responding.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export PYTHONDONTWRITEBYTECODE=1
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; kill -CONT $(cat "$OUT"/*.pid 2>/dev/null) 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
if [ -n "${NOFEATURE:-}" ]; then
  sed -i "/^    'not-responding',\$/d" "$EX/xwlbridge-windows@xwlbridge/extension.js"
  grep -q "'not-responding'," "$EX/xwlbridge-windows@xwlbridge/extension.js" && { echo "NOFEATURE: the line is still there" >&2; exit 2; }
  echo "NOFEATURE: 'not-responding' removed from the extension's FEATURES (scratch copy)"
fi
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
sed "s|@OUT@|$OUT|g" >"$EX/probe@test/extension.js" <<'J'
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
const OUT = '@OUT@';
export default class Probe extends Extension {
    enable() {
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._tracker = global.backend.get_cursor_tracker();
        // a pointer and a keyboard that stay (never used): ct_input.py's EIS devices go with each of its sessions,
        // and without them the desktop has no cursor sprite and the seat loses its pointer and keyboard
        // capabilities (a Wayland client then loses its wl_pointer/wl_keyboard, and their focus with them)
        const seat = Clutter.get_default_backend().get_default_seat();
        this._vp = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._vk = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        this._last = new Map();
        this._log = Gio.File.new_for_path(OUT + '/shell.events').append_to(Gio.FileCreateFlags.NONE, null);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 10, () => {
            try { this._tick(); } catch (e) { if (!String(e).includes('No such file')) log('pingprobe: ' + e); }
            return GLib.SOURCE_CONTINUE;
        });
    }
    _emit(o) {
        o.t = GLib.get_monotonic_time() / 1e6;
        this._log.write_all(new TextEncoder().encode(JSON.stringify(o) + '\n'), null);
        this._log.flush(null);
    }
    _texts(a, out) {
        if (typeof a.text === 'string' && a.text)
            out.push(a.text);
        for (const c of a.get_children())
            this._texts(c, out);
        return out;
    }
    _tick() {
        // the pointer must reach the windows themselves, not the overview's clones
        if (this._started && Main.overview.visible && !Main.overview.animationInProgress)
            Main.overview.hide();
        const wins = [];
        const seen = new Set();
        for (const a of global.get_window_actors()) {
            const w = a.meta_window;
            const title = w.get_title() || '';
            if (!title.startsWith('pingprobe'))
                continue;
            seen.add(title);
            const first = a.get_first_child();
            const effects = first ? first.get_effects().map(e => `${e.get_name()}:${e.constructor.$gtype.name}`) : [];
            const frozen = effects.some(e => e.startsWith('gnome-shell-frozen-window:'));
            // closeDialog.js: a Dialog child of the window actor whose box has the style class 'close-dialog'
            const dialog = a.get_children().find(c => c.get_first_child()?.has_style_class_name?.('close-dialog')) ?? null;
            const text = dialog ? this._texts(dialog, []).find(t => t.includes('Not Responding')) ?? '' : '';
            const kf = global.stage.get_key_focus();
            const r = w.get_frame_rect();
            const b = w.get_buffer_rect();
            const now = {title, alive: w.is_alive, frozen, dialog: !!dialog, text, effects,
                x: r.x, y: r.y, w: r.width, h: r.height, bx: b.x, by: b.y, bw: b.width, bh: b.height,
                pid: w.get_pid(), focus: global.display.focus_window === w,
                keys: !!(dialog && kf && dialog.contains(kf)),
                client: w.get_client_type() === 0 ? 'wayland' : 'x11'};
            wins.push(now);
            const was = this._last.get(title);
            if (!was)
                this._emit({ev: 'managed', title, client: now.client, x: r.x, y: r.y, w: r.width, h: r.height});
            for (const k of ['alive', 'frozen', 'dialog', 'focus', 'keys']) {
                if (!was || was[k] !== now[k])
                    this._emit({ev: k, title, on: now[k], text: k === 'dialog' ? text : undefined, effects: k === 'frozen' ? effects : undefined});
            }
            this._last.set(title, now);
        }
        for (const title of [...this._last.keys()]) {
            if (!seen.has(title)) {
                this._last.delete(title);
                this._emit({ev: 'unmanaged', title});
            }
        }
        const t = this._tracker;
        const tex = t.get_sprite();
        const [hx, hy] = t.get_hot();
        const [pt] = t.get_pointer();
        const cursor = tex ? {w: tex.get_width(), h: tex.get_height(), hx, hy, scale: t.get_scale()} : null;
        GLib.file_set_contents(OUT + '/state.json', JSON.stringify({started: this._started,
            overview: Main.overview.visible, ptr: [pt.x, pt.y], cursor, wins, settle: this._settle(wins)}));
        let c;
        try {
            [, c] = GLib.file_get_contents(OUT + '/cmd');
        } catch (e) {
            return;
        }
        GLib.unlink(OUT + '/cmd');
        const words = new TextDecoder().decode(c).trim().split(' ');
        const verb = words[0];
        if (verb === 'delete') {
            const title = words.slice(1).join(' ');
            const w = global.get_window_actors().map(a => a.meta_window).find(m => m.get_title() === title);
            if (w) {
                const time = global.display.get_current_time_roundtrip();
                w.delete(time);
                this._emit({ev: 'deleted', title, time});
            }
        } else if (verb === 'shot') {
            const [, x, y, sw, sh, path] = words;
            const stream = Gio.File.new_for_path(path).replace(null, false, Gio.FileCreateFlags.NONE, null);
            new Shell.Screenshot().screenshot_area(+x, +y, +sw, +sh, stream, (o, res) => {
                try { o.screenshot_area_finish(res); } catch (e) { log('pingprobe: shot ' + e); }
                stream.close(null);
                GLib.file_set_contents(path + '.done', '');
            });
        } else if (verb === 'dump' && tex) {
            const path = words[1];
            const stream = Gio.File.new_for_path(path).replace(null, false, Gio.FileCreateFlags.NONE, null);
            Shell.Screenshot.composite_to_stream(tex, 0, 0, -1, -1, 1.0, null, 0, 0, 1.0, stream, (o, res) => {
                try { Shell.Screenshot.composite_to_stream_finish(res); } catch (e) { log('pingprobe: dump ' + e); }
                stream.close(null);
                GLib.file_set_contents(path + '.json', JSON.stringify(cursor));
            });
        }
    }
    _settle(wins) {
        // per probe window: the ticks in a row on which it has had the same, nonempty, frame and content rectangle
        // (its 0x0 report at the map, before the first frame, differs at once)
        this._rects = this._rects || new Map();
        const out = {};
        for (const w of wins) {
            const rect = w.w > 0 && w.bw > 0 && w.bh > 0 ? `${w.x} ${w.y} ${w.w} ${w.h}|${w.bx} ${w.by} ${w.bw} ${w.bh}` : null;
            const was = this._rects.get(w.title);
            const n = rect ? (was && was.rect === rect ? was.n + 1 : 1) : 0;
            this._rects.set(w.title, {rect, n});
            out[w.title] = n;
        }
        return out;
    }
    disable() {
        GLib.source_remove(this._id);
        Main.layoutManager.disconnectObject(this);
        this._vp = null;
        this._vk = null;
        this._log.close(null);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['probe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter check-alive-timeout 1500
x_listening >"$OUT/x11.before"
: >"$OUT/shell.events"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)

# a value from the logs: q PYTHON-EXPR (P: the probe's events, W: the watcher's, S: the shell's for this title)
q() {
  python3 - "$PLOG" "$WLOG" "$OUT/shell.events" "$TITLE" "$1" <<'P' 2>/dev/null || echo none
import json, sys
def load(p):
    out = []
    try:
        for line in open(p):
            try: out.append(json.loads(line))
            except ValueError: pass
    except OSError: pass
    return out
P, W, S = load(sys.argv[1]), load(sys.argv[2]), [e for e in load(sys.argv[3]) if e.get('title') == sys.argv[4]]
def first(evs, **kw):
    return next((e for e in evs if all(e.get(k) == v for k, v in kw.items())), None)
def after(evs, t, **kw):
    return next((e for e in evs if e['t'] >= t and all(e.get(k) == v for k, v in kw.items())), None)
def ms(a, b):
    return 'none' if a is None or b is None else round((b - a) * 1000)
# the dialog shown (the frozen effect on) and hidden again, in order (the first state report is not a hide)
SHOW = [e['t'] for e in S if e['ev'] == 'frozen' and e['on']]
HIDE = [e['t'] for e in S if e['ev'] == 'frozen' and not e['on'] and SHOW and e['t'] > SHOW[0]]
def at(xs, i):
    return xs[i] if len(xs) > i else None
def state(kind):
    # the last report of an on/off state of this window (focus, keys): on?
    evs = [e for e in S if e['ev'] == kind]
    return bool(evs) and bool(evs[-1]['on'])
def times(evs, kind, t0=0):
    return sorted({e['time'] for e in evs if e['ev'] == kind and e['t'] >= t0})
r = eval(sys.argv[5])
print('none' if r is None else r)
P
}

st() { python3 -c 'import json,sys; s=json.load(open(sys.argv[1])); print(eval(sys.stdin.read()))' "$OUT/state.json" <<<"$1" 2>/dev/null; }
for i in $(seq 300); do [ "$(st "s['started'] and not s['overview']")" = True ] && break; sleep 0.1; done
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
BPID=""
if [[ " $SIDES " == *" B "* ]]; then
  "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"
  for i in $(seq 150); do x_up 20 && break; sleep 0.1; done
  # the socket, then the bridge's own word that its X server serves :20 (it says so on a timeout, B only)
  for i in $(seq 300); do grep -q ' serving display :20 ' "$OUT/bridge.log" 2>/dev/null && break; sleep 0.1; done
  grep -q ' serving display :20 ' "$OUT/bridge.log" 2>/dev/null ||
    echo "run_not_responding.sh: waited 30s for the bridge's own line that its X server serves :20 ($OUT/bridge.log)" >&2
fi
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R ${RX:-none}; sides $SIDES"
echo "wmctrl: $(command -v wmctrl || echo 'not installed: its message (_NET_CLOSE_WINDOW, data 0 0 0 0 0) is sent instead')"

PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
near() { # $1 label, $2 got, $3 want, $4 tolerance: |got - want| <= tolerance
  local ok
  ok=$(python3 -c "import sys; g, w, t = sys.argv[1:]; print('yes' if g not in ('', 'none') and w not in ('', 'none') and abs(float(g) - float(w)) <= float(t) else 'no')" "$2" "$3" "$4")
  if [ "$ok" = yes ]; then PASS=$((PASS+1)); echo "ok   $1 ($2 vs $3, tolerance $4)"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3] +-$4"; fi
}
picked() { [ -z "${ONLY:-}" ] || [[ ",$ONLY," == *",$1,"* ]]; }
input() { env -u WAYLAND_DISPLAY python3 "$HERE/ct_input.py" "$@" >/dev/null 2>>"$OUT/ct.err"; }
xenv() { if [ "$1" = R ]; then echo "DISPLAY=$RX XAUTHORITY=$RXAUTH"; else echo "DISPLAY=:20"; fi; }
xrun() { local side=$1; shift; env -u WAYLAND_DISPLAY -u XAUTHORITY $(xenv "$side") "$@"; }
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; for i in $(seq 300); do [ -e "$OUT/cmd" ] || break; sleep 0.01; done; }
setto() { gsettings set org.gnome.mutter check-alive-timeout "$1"; }   # (no wait: the next client's start takes longer than mutter's reading of it)
# bounded waits, each saying what it waited for when it gives up (30 s unless the call says otherwise); the bound is a
# wall-clock deadline, as one read of the logs is a python process, which takes a second under load
mono() { python3 -c 'import time; print(time.monotonic())'; }   # (the clock of the clients' 't' and of the shell's)
waitline() { # [-F] $1 file, $2 regex (with -F, a fixed string), $3 what, $4 seconds (default 30)
  local mode=-E; [ "${1:-}" = -F ] && { mode=-F; shift; }
  local end=$((SECONDS + ${4:-30}))
  while [ $SECONDS -lt $end ]; do grep -q "$mode" -- "$2" "$1" 2>/dev/null && return 0; sleep 0.1; done
  grep -q "$mode" -- "$2" "$1" 2>/dev/null && return 0
  echo "run_not_responding.sh: waited ${4:-30}s for $3 ($2 in $1)" >&2
  tail -n 5 "$1" 2>/dev/null | sed 's/^/  /' >&2
  return 1
}
waitfile() { # $1 file, $2 what, $3 seconds (default 30)
  local end=$((SECONDS + ${3:-30}))
  while [ $SECONDS -lt $end ]; do [ -e "$1" ] && return 0; sleep 0.05; done
  [ -e "$1" ] && return 0
  echo "run_not_responding.sh: waited ${3:-30}s for $2 ($1)" >&2
  return 1
}
# evwait PYTHON-CONDITION WHAT [seconds] [quiet]: until the condition holds of P, W and S (the client's events, the
# watcher's, the shell's for the case's window), 30 s at most; with quiet it gives up without a message (the caller
# retries and says so)
evwait() {
  local cond=$1 end=$((SECONDS + ${3:-30}))
  while [ $SECONDS -lt $end ]; do
    [ "$(q "$cond")" = True ] && return 0
    sleep 0.05
  done
  [ "$(q "$cond")" = True ] && return 0
  [ -n "${4:-}" ] && return 1
  echo "run_not_responding.sh: waited ${3:-30}s for $TITLE to say: $2" >&2
  tail -n 3 "$OUT/shell.events" 2>/dev/null | sed 's/^/  /' >&2
  return 1
}
# change_mode MODE WHAT: write the client's mode file, then wait until the client logged taking it (its pong and the
# dialog's answer follow from it)
change_mode() {
  local t0; t0=$(mono); mode "$1"
  evwait "any(e['ev'] == 'mode' and e['mode'] == '$1' and e['t'] >= $t0 for e in P)" "the client to take mode $1 ($2)" 30
}

# start the probe on $1 (R|B) as case $2 with the probe's options $3...; sets TITLE PLOG WLOG MODE PPID_ WPID_ WID and
# the frame rectangle FX FY FW FH and the content centre CX CY on the desktop. A client that does not say ready in 30 s
# leaves TITLE=none (the case ends, and the end of the run counts it as a failure)
start() {
  local side=$1 name=$2 geo end; shift 2
  w "start $name $side"
  TITLE="pingprobe $name $side"; PLOG=$OUT/$name.$side.probe; WLOG=$OUT/$name.$side.watch; MODE=$OUT/$name.$side.mode
  STOP=$OUT/$name.$side.stop; rm -f "$STOP" "$PLOG" "$WLOG"; echo echo >"$MODE"
  # (each log is truncated by its client when it opens it: never truncate one after the client may have opened it)
  xrun "$side" python3 "$HERE/ping_probe.py" client "$PLOG" "$STOP" "$TITLE" --mode "$MODE" "$@" >>"$OUT/probe.err" 2>&1 &
  PPID_=$!; echo $PPID_ >"$OUT/$name.$side.pid"
  waitline "$PLOG" '^ready ' "the client $TITLE to map its window (ready)" 30 || :
  if ! grep -q '^ready ' "$PLOG" 2>/dev/null; then TITLE=none; WID=none; WPID_=; return 1; fi
  w "start: ready line"
  WID=$(q "first(P, ev='ready')['win']")
  xrun "$side" python3 "$HERE/ping_probe.py" watch "$WLOG" "$STOP" "$WID" >>"$OUT/probe.err" 2>&1 &
  WPID_=$!
  waitline "$WLOG" '^watch ready ' "the second connection of $TITLE to watch it (watch ready)" 30 || :
  # (a Wayland window is reported before its first frame, at 0x0; an override-redirect window may have no title on
  # the desktop, and it is where its X position says on both)
  if [[ " $* " == *" --override "* ]]; then FX=200 FY=150 FW=400 FH=300 CX=400 CY=300; return; fi
  # the frame and the content rectangle, once the shell has reported the same nonempty pair of them for this window
  # on 10 ticks in a row (the extension's settle: its 0x0 report at the map, before the first frame, differs at once)
  end=$((SECONDS + 30)); geo=''
  while [ $SECONDS -lt $end ]; do
    geo=$(st "(lambda w: ' '.join(str(v) for v in (w['x'], w['y'], w['w'], w['h'], int(w['bx'] + w['bw'] / 2), int(w['by'] + w['bh'] * 0.6))) if w and s['settle'].get('$TITLE', 0) >= 10 else '')(next((w for w in s['wins'] if w['title'] == '$TITLE'), None))")
    [ -n "$geo" ] && break
    sleep 0.05
  done
  w "start: settled [${geo:-nothing}]"
  [ -n "$geo" ] || echo "run_not_responding.sh: waited 30s for the shell to report a stable frame and content rectangle of $TITLE; the case's input aims at nothing" >&2
  read -r FX FY FW FH CX CY <<<"$geo"
  echo "  $side $name: window $WID, frame ${FX:-?},${FY:-?} ${FW:-?}x${FH:-?}, content point ${CX:-?},${CY:-?}" >>"$OUT/geometry"
}
# finish: the stop file, then each client's own 'end' event (a process that is gone has none; 3 s at most), then the kill
finish() {
  w "finish $TITLE"
  touch "$STOP"; kill -CONT "$PPID_" 2>/dev/null
  local i
  for i in $(seq 300); do
    { ! kill -0 "$PPID_" 2>/dev/null || grep -q '"ev": "end"' "$PLOG" 2>/dev/null; } &&
      { [ -z "$WPID_" ] || ! kill -0 "$WPID_" 2>/dev/null || grep -q '"ev": "end"' "$WLOG" 2>/dev/null; } && break
    sleep 0.01
  done
  kill "$PPID_" $WPID_ 2>/dev/null; wait "$PPID_" $WPID_ 2>/dev/null
}
mode() { echo "$1" >"$MODE.tmp"; mv "$MODE.tmp" "$MODE"; }
# results: put SIDE KEY VALUE; the table and the checks come at the end
w() { echo "  [$(awk -v a="$T0" -v b="$(date +%s.%N)" "BEGIN { printf \"%.1f\", b - a }")s] $*" >&2; }
put() { w "$STEP $1.$2 = $3"; echo "$3" >"$OUT/res.$1.$2"; }
get() { cat "$OUT/res.$1.$2" 2>/dev/null || echo none; }
# a client that never said ready: the case ends (the side is $s of the case), and the end of the run counts a FAIL
notready() { put "$s" "notready.$1" "the client of the $1 case never said ready (the timeout above)"; finish; }
ROWS=()
row() { ROWS+=("$1|$2|$3|${4:-}"); } # key, label, kind (eq|near), fact (the source's expectation for SIDES=R)
# (1) motion over the window pings it, the serial is the event's time, mutter's bytes
c_motion() {
  local s=$1; start "$s" motion
  [ "$TITLE" = none ] && { notready motion; return 1; }
  input move 40 40 sleep 300
  # (one session of five moves 200 ms apart, the pacing the serial row's pairing needs; each move also waits
  # (waitfile) for the file this script makes once the ping of the move before it reached the client - mutter sends
  # no ping while the one before is unanswered, so a compositor that stalls for 200 ms under load would turn two
  # moves into one ping; the row counts one ping per move)
  local feeder k; rm -f "$OUT/mv.$s".*
  ( for k in 1 2 3 4; do
      evwait "len([e for e in P if e['ev'] == 'ping']) >= $k" "the ping of move $k to reach the client" || :
      touch "$OUT/mv.$s.$k"
    done ) & feeder=$!
  input move "$CX" "$CY" waitfile "$OUT/mv.$s.1" sleep 200 move $((CX + 7)) "$CY" waitfile "$OUT/mv.$s.2" sleep 200 \
    move $((CX + 14)) "$CY" waitfile "$OUT/mv.$s.3" sleep 200 move $((CX + 21)) "$CY" waitfile "$OUT/mv.$s.4" sleep 200 \
    move $((CX + 28)) "$CY" sleep 300
  wait $feeder
  evwait "len([e for e in P if e['ev'] == 'motion']) >= 5 and len([e for e in P if e['ev'] == 'ping']) >= 5" "the five moves and their five pings to reach the client" || :
  put "$s" motion.pings "$(q "len([e for e in P if e['ev'] == 'ping'])")"
  put "$s" motion.bytes "$(q "all(e['format'] == 32 and e['data'][2:] == [0, 0, 0] and e['window'] == first(P, ev='ready')['win'] for e in P if e['ev'] == 'ping') and any(e['ev'] == 'ping' for e in P)")"
  # (the X event is the server's own stamp: later than the compositor's, by up to 31 ms for Xwayland's entering one,
  # or a tick earlier, the server reading CLOCK_MONOTONIC_COARSE)
  put "$s" motion.serial_is_time "$(q "all(-20 <= after(P, e['t'] - 0.05, ev='motion')['time'] - e['serial'] <= 100 for e in P if e['ev'] == 'ping')")"
  finish
}
row motion.pings "motion: pings for 5 moves (one per motion, each answered)" eq 5
row motion.bytes "motion: ClientMessage to the window, format 32, [_NET_WM_PING, serial, 0, 0, 0]" eq True
row motion.serial_is_time "motion: the serial is the motion's time (the client's MotionNotify -20..100 ms from it)" eq True

# (2) the timeout: the dialog after check-alive-timeout from the ping, its title, the effect, the dimmed content
c_timeout() {
  local s=$1 t
  for t in 1500 5000; do
    setto $t; start "$s" timeout$t --size 800x500
    [ "$TITLE" = none ] && { notready timeout$t; return 1; }
    change_mode ignore "before the pointer comes" || :
    # a content pixel well away from the dialog box (centred on the window), and one of the title bar
    local px=$((FX + 30)) py=$((FY + FH - 30))
    if [ $t = 1500 ]; then
      # (the pictures before the dialog are taken before the pointer comes, so before the ping that starts its clock;
      # a picture is done when the shell has written its .done file)
      cmd shot "$px" "$py" 4 4 "$OUT/timeout.$s.before.png"
      cmd shot "$((FX + FW / 2))" "$((FY + 4))" 4 4 "$OUT/timeout.$s.frame_before.png"
      waitfile "$OUT/timeout.$s.before.png.done" "the shell's screenshot of the content before the dialog" || :
      waitfile "$OUT/timeout.$s.frame_before.png.done" "the shell's screenshot of the title bar before the dialog" || :
    fi
    input move 40 40 sleep 300 move "$CX" "$CY" sleep 100
    # (the delay itself is what the row measures: the case waits for the dialog's event, not for the clock)
    evwait "len(SHOW) >= 1" "the dialog (the frozen effect) $t ms after the ping" || :
    put "$s" timeout$t.delay "$(q "ms(first(P, ev='ping')['t'], at(SHOW, 0))")"
    if [ $t = 1500 ]; then
      evwait "first(S, ev='dialog', on=True) is not None" "the shell's record of the dialog naming the window" 10 || :
      # (kept: the dialog fades in over a time of the shell's own; the dimmed pixel is read after it, as the base did)
      sleep 0.4
      cmd shot "$px" "$py" 4 4 "$OUT/timeout.$s.after.png"
      cmd shot "$((FX + FW / 2))" "$((FY + 4))" 4 4 "$OUT/timeout.$s.frame.png"
      waitfile "$OUT/timeout.$s.after.png.done" "the shell's screenshot of the content under the dialog" || :
      waitfile "$OUT/timeout.$s.frame.png.done" "the shell's screenshot of the title bar under the dialog" || :
      put "$s" timeout.title "$(q "first(S, ev='dialog', on=True)['text']")"
      put "$s" timeout.effect "$(q "','.join(first(S, ev='frozen', on=True)['effects'])")"
      put "$s" timeout.content_before "$(python3 "$HERE/png_pixel.py" "$OUT/timeout.$s.before.png" 1 1 2>/dev/null)"
      put "$s" timeout.content_dimmed "$(python3 "$HERE/png_pixel.py" "$OUT/timeout.$s.after.png" 1 1 2>/dev/null)"
      put "$s" timeout.frame_pixel "$(python3 "$HERE/png_pixel.py" "$OUT/timeout.$s.frame_before.png" 1 1 2>/dev/null) -> $(python3 "$HERE/png_pixel.py" "$OUT/timeout.$s.frame.png" 1 1 2>/dev/null)"
    fi
    finish
  done
  setto 1500
}
row timeout1500.delay "timeout 1500: ms from the ping to the dialog (the frozen effect)" near 1500
row timeout5000.delay "timeout 5000: ms from the ping to the dialog" near 5000
row timeout.title "dialog title" eq
row timeout.effect "effect on the window actor's first child" eq "gnome-shell-frozen-window:ClutterBrightnessContrastEffect"
row timeout.content_before "content pixel before the dialog" eq 808080
row timeout.content_dimmed "content pixel under the dialog (dimmed)" eq
row timeout.frame_pixel "a title-bar pixel before -> under the dialog (recorded)" info

# (2b) more than 400 motions while the ping is pending: not alive before the timeout, no dialog until it
c_motions400() {
  local s=$1; setto 12000; start "$s" motions400
  [ "$TITLE" = none ] && { notready motions400; return 1; }
  change_mode ignore "before the pointer comes" || :
  input move 40 40 sleep 300
  # (the burst: 460 moves 20 ms apart in one session, the pacing the row counts; it ends 3 s before the timeout)
  { echo "move $CX $CY sleep 30"; for i in $(seq 1 460); do echo "move $((CX - 100 + (i % 200))) $((CY + (i / 200) * 3)) sleep 20"; done; } |
    env -u WAYLAND_DISPLAY python3 "$HERE/ct_input.py" >/dev/null 2>>"$OUT/ct.err"
  evwait "len(SHOW) >= 1" "the dialog 12000 ms after the ping" || :
  # the moves after the first are numbered 1..460 (x = centre - 100 + i % 200, y 3 px lower per 200): the index of
  # the last one that reached the client, counted from the client's own coordinates
  put "$s" motions400.last "$(q "(lambda m, f: m['x'] - (f['x'] - 100) + 200 * ((m['y'] - f['y']) // 3))([e for e in P if e['ev'] == 'motion'][-1], after(P, first(P, ev='ping')['t'] - 0.1, ev='motion'))")"
  put "$s" motions400.stopped_before_timeout "$(q "max(e['t'] for e in P if e['ev'] == 'motion') - first(P, ev='ping')['t'] < 11.5")"
  put "$s" motions400.dialog_delay "$(q "ms(first(P, ev='ping')['t'], at(SHOW, 0))")"
  # (the last two: the second connection may have come to watch before or after the pointer left the last case's place)
  put "$s" motions400.leave "$(q "[e['ev'] for e in W if e['ev'] in ('enter', 'leave')][-2:]")"
  finish; setto 1500
}
row motions400.last "400 motions: the last motion that reached the client (the pinging one is 0: the 401st, 400, makes it not alive)" eq 399
row motions400.stopped_before_timeout "400 motions: input stopped before the timeout" eq True
row motions400.dialog_delay "400 motions: the dialog still waits for the timeout (12000 ms)" near 12000
row motions400.leave "400 motions: Enter/Leave the second connection saw (entered, and left when not alive)" eq "['enter', 'leave']"

# (3) the app answers again at show + 1000 ms: a late pong first (ignored), the dialog's next ping is answered
c_resume() {
  local s=$1 show; start "$s" resume
  [ "$TITLE" = none ] && { notready resume; return 1; }
  change_mode ignore "before the pointer comes" || :
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 100
  evwait "len(SHOW) >= 1" "the dialog" || :
  # (kept: the 1000 ms are what the row measures, from the shell's own record of the show - not from this script
  # noticing it, which under load comes late)
  show=$(q "at(SHOW, 0)")
  sleep "$(python3 -c 'import sys, time; print(max(0.0, float(sys.argv[1]) + 1.0 - time.monotonic()))' "$show" 2>/dev/null || echo 0)"
  mode late
  evwait "len(HIDE) >= 1" "the dialog to hide (the dialog's ping answered)" || :
  put "$s" resume.hide_after_show "$(q "ms(at(SHOW, 0), at(HIDE, 0))")"
  put "$s" resume.late_pong_ignored "$(q "first(P, ev='late-pong')['t'] < at(HIDE, 0) - 3")"
  finish
}
row resume.hide_after_show "resume at show+1000: ms from the show to the hide" near 5000
row resume.late_pong_ignored "resume: the late pong (at show+1000) did not hide it" eq True

# (4) Escape is Wait: hidden, shown again check-alive-timeout ms later
c_wait() {
  local s=$1; start "$s" wait
  [ "$TITLE" = none ] && { notready wait; return 1; }
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 150 click 1 sleep 400
  evwait "any(e['ev'] == 'release' for e in P)" "the click's release to reach the client" || :
  change_mode ignore "after the click" || :
  input move $((CX + 10)) "$CY" sleep 100
  evwait "len(SHOW) >= 1" "the dialog 1500 ms after the move's ping" || :
  evwait "state('keys')" "the dialog to take the keyboard before Escape" || :
  input key Escape sleep 200
  evwait "len(SHOW) >= 2" "the dialog shown again one timeout after Escape hid it" || :
  put "$s" wait.focused "$(q "[e for e in S if e['ev'] == 'focus'][-1]['on'] if [e for e in S if e['ev'] == 'focus'] else False")"
  put "$s" wait.reshow "$(q "ms(at(HIDE, 0), at(SHOW, 1))")"
  finish
}
row wait.focused "wait: the window had the focus (the dialog took the keys)" eq True
row wait.reshow "wait: ms from Escape's hide to the next show" near 1500

# (5) close: the shell's delete with a roundtrip time, _NET_CLOSE_WINDOW 0 and T, wmctrl -c, the frame's button.
# Each message is over when the event it asserts has come (its delete; for T and the shell's, the ping with its time).
# A "no ping" is an absence: it is shown by waiting after the delete, which the ping, had the message caused one,
# would follow in the same batch (mutter sends the delete, then pings with its time) - 1 s, kept for that.
c_close() {
  local s=$1 t0 T; start "$s" close
  [ "$TITLE" = none ] && { notready close; return 1; }
  cmd delete "$TITLE"
  evwait "(lambda d: d is not None and any(e['ev'] == 'ping' and e['serial'] == d['time'] for e in P))(first(P, ev='delete'))" "the shell's WM_DELETE_WINDOW (with a roundtrip time) and the ping with that time" || :
  put "$s" close.shell "$(q "(first(P, ev='delete')['time'] != 0, [e['serial'] for e in P if e['ev'] == 'ping'] == [first(P, ev='delete')['time']])")"
  t0=$(mono)
  xrun "$s" python3 "$HERE/ping_probe.py" send close "$WID" 0 >/dev/null
  evwait "after(P, $t0, ev='delete') is not None" "the delete of _NET_CLOSE_WINDOW with data[0] = 0" || :
  sleep 1
  put "$s" close.zero "$(q "(after(P, $t0, ev='delete')['time'], after(P, $t0, ev='ping') is None)")"
  t0=$(mono)
  T=$(xrun "$s" python3 "$HERE/ping_probe.py" send close "$WID" fresh)
  evwait "after(P, $t0, ev='delete') is not None and any(e['ev'] == 'ping' and e['t'] >= $t0 and e['serial'] == $T for e in P)" "the delete of _NET_CLOSE_WINDOW with T and the ping with T" || :
  put "$s" close.T "$(q "(after(P, $t0, ev='delete')['time'] == $T, after(P, $t0, ev='ping')['serial'] == $T)")"
  t0=$(mono)
  if command -v wmctrl >/dev/null; then xrun "$s" wmctrl -c "$TITLE"; else xrun "$s" python3 "$HERE/ping_probe.py" send close "$WID" 0 >/dev/null; fi
  evwait "after(P, $t0, ev='delete') is not None" "the delete of wmctrl -c" || :
  sleep 1
  put "$s" close.wmctrl "$(q "(after(P, $t0, ev='delete')['time'], after(P, $t0, ev='ping') is None)")"
  # the frame's close button (top right of the frame), with the pointer: a click whose delete has not come in 2 s is
  # clicked again once (the retry is reported), then the delete is waited for
  t0=$(mono)
  input move 40 40 sleep 300 move $((FX + FW - 22)) $((FY + 20)) sleep 200 click 1
  if ! evwait "after(P, $t0, ev='delete') is not None" "the frame's close button to send its delete" 2 quiet; then
    echo "run_not_responding.sh: $s: no delete from the close button within 2 s: clicking it again" >&2
    input move $((FX + FW - 22)) $((FY + 20)) sleep 300 move $((FX + FW - 23)) $((FY + 20)) sleep 200 click 1
    evwait "after(P, $t0, ev='delete') is not None" "the frame's close button to send its delete (second click)" || :
  fi
  put "$s" close.button "$(q "(after(P, $t0, ev='delete')['time'], any(e['ev'] == 'ping' and e['t'] >= $t0 and e['serial'] == after(P, $t0, ev='delete')['time'] for e in P))")"
  finish
}
row close.shell "close by the shell (win.delete(roundtrip)): (delete time nonzero, the one ping has that time)" eq "(True, True)"
row close.zero "_NET_CLOSE_WINDOW data[0]=0: (delete time, no ping)" eq "(0, True)"
row close.T "_NET_CLOSE_WINDOW data[0]=T: (delete has T, ping has T)" eq "(True, True)"
row close.wmctrl "wmctrl -c: (delete time, no ping)" eq "(0, True)"
row close.button "the frame's close button: (delete time, a ping with that time) (mutter's frames client: time 0, its own message)" eq "(0, False)"

# (6) SIGSTOP, then Return on the dialog is Force Quit: only the probe's process dies
c_force() {
  local s=$1; start "$s" force
  [ "$TITLE" = none ] && { notready force; return 1; }
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 150 click 1 sleep 400
  evwait "any(e['ev'] == 'release' for e in P)" "the click's release to reach the client" || :
  kill -STOP "$PPID_"
  input move $((CX + 10)) "$CY" sleep 100
  evwait "len(SHOW) >= 1" "the dialog 1500 ms after the move's ping" || :
  evwait "state('keys')" "the dialog to take the keyboard before Return" || :
  input key Return sleep 300
  # the hung client: until its process is gone
  local end=$((SECONDS + 30)); while kill -0 "$PPID_" 2>/dev/null && [ $SECONDS -lt $end ]; do sleep 0.1; done
  kill -0 "$PPID_" 2>/dev/null && echo "run_not_responding.sh: waited 30s for Force Quit to end the hung client (pid $PPID_)" >&2
  put "$s" force.probe_dead "$(kill -0 "$PPID_" 2>/dev/null && echo alive || echo dead)"
  put "$s" force.watcher_alive "$(kill -0 "$WPID_" 2>/dev/null && echo alive || echo dead)"
  put "$s" force.bridge_alive "$( [ "$s" = B ] && { kill -0 "$BPID" 2>/dev/null && echo alive || echo dead; } || echo alive)"
  # the window: until the shell let go of the window Force Quit killed
  evwait "first(S, ev='unmanaged') is not None" "the window to go after Force Quit" || :
  put "$s" force.unmanaged "$(q "first(S, ev='unmanaged') is not None")"
  finish
}
row force.probe_dead "Force Quit: the hung client's process" eq dead
row force.watcher_alive "Force Quit: a second X client of the display" eq alive
row force.bridge_alive "Force Quit: the bridge (B; R has none)" eq alive
row force.unmanaged "Force Quit: the window went" eq True

# (7) a client without _NET_WM_PING is never pinged; an answering client never gets a dialog under 30 s of motion
c_noping() {
  local s=$1; start "$s" noping --no-ping
  [ "$TITLE" = none ] && { notready noping; return 1; }
  # (the session ends with the case's own 2000 ms stretch: no ping may come in it. The case is real once the click
  # reached the client)
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 100 move $((CX + 5)) "$CY" sleep 100 click 1 sleep 300 \
    move $((CX + 10)) "$CY" sleep 2000
  evwait "any(e['ev'] == 'release' for e in P)" "the click's release to reach the client" || :
  put "$s" noping.pings "$(q "len([e for e in P if e['ev'] == 'ping'])")"
  finish
  start "$s" answering
  [ "$TITLE" = none ] && { notready answering; return 1; }
  { echo "move 40 40 sleep 300"; for i in $(seq 1 600); do echo "move $((CX - 50 + (i % 100))) $CY sleep 50"; done; } |
    env -u WAYLAND_DISPLAY python3 "$HERE/ct_input.py" >/dev/null 2>>"$OUT/ct.err"
  # (kept: the dialog, had the client's last ping gone unanswered for the check-alive-timeout (1500 ms), would come
  # inside 2 s of the last move; its absence over that stretch is what the row measures)
  sleep 2
  put "$s" answering.dialog "$(q "len(SHOW) > 0")"
  put "$s" answering.pinged "$(q "len([e for e in P if e['ev'] == 'ping']) > 50")"
  finish
}
row noping.pings "no _NET_WM_PING: pings after motion and a click" eq 0
row answering.dialog "an answering client under 30 s of motion: a dialog" eq False
row answering.pinged "an answering client under 30 s of motion: pinged (more than 50)" eq True

# (8) Wait, then the window is not alive with no dialog: pointer input does not reach it, the frame does not act,
# motion pings it, the cursor is the desktop's default; after the pong it is entered again with its own cursor
c_input() {
  local s=$1; setto 8000; start "$s" input
  [ "$TITLE" = none ] && { notready input; return 1; }
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 150 click 1 sleep 600
  evwait "any(e['ev'] == 'release' for e in P)" "the click's release to reach the client" || :
  rm -f "$OUT/input.$s.alive.png.json"
  cmd dump "$OUT/input.$s.alive.png"; waitfile "$OUT/input.$s.alive.png.json" "the shell's dump of the cursor over the alive window" || :
  change_mode ignore "after the click" || :
  input move $((CX + 10)) "$CY" sleep 100
  evwait "len(SHOW) >= 1" "the dialog 8000 ms after the move's ping" || :
  evwait "state('keys')" "the dialog to take the keyboard before Escape" || :
  input key Escape sleep 300
  evwait "len(HIDE) >= 1" "the dialog to hide after Escape" || :
  local t0 t1; t0=$(mono)
  # (the 300 ms are the cursor sprite following the pointer: the dump below reads it, and no event says it has)
  input move $((CX + 20)) $((CY + 5)) sleep 300
  rm -f "$OUT/input.$s.dead.png.json"
  cmd dump "$OUT/input.$s.dead.png"; waitfile "$OUT/input.$s.dead.png.json" "the shell's dump of the cursor over the not-alive window" || :
  input move $((CX + 30)) $((CY + 5)) sleep 100 click 1 sleep 100 key a sleep 100 \
    drag $((FX + 60)) $((FY + 15)) $((FX + 160)) $((FY + 65)) sleep 300 \
    move $((FX + FW - 22)) $((FY + 20)) sleep 100 click 1 sleep 200
  # (the motion over the window pings it: the steps end once that ping has reached the client)
  evwait "any(e['ev'] == 'ping' and e['t'] >= $t0 for e in P)" "the ping from the motion over the not-alive window" || :
  t1=$(mono)
  read -r NX NY _ <<<"$(st "' '.join(str(w[k]) for w in s['wins'] if w['title'] == '$TITLE' for k in ('x', 'y', 'w'))")"
  put "$s" input.still_hidden "$(q "len(SHOW) == 1 and len(HIDE) == 1")"
  put "$s" input.dead_pointer "$(q "len([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] in ('motion', 'press', 'release')])")"
  put "$s" input.dead_keys "$(q "len([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] == 'key'])")"
  put "$s" input.dead_pinged "$(q "len([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] == 'ping']) >= 1")"
  put "$s" input.dead_drag_moved "$( [ "$NX,$NY" = "$FX,$FY" ] && echo no || echo "yes ($FX,$FY -> $NX,$NY)")"
  put "$s" input.dead_close "$(q "len([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] == 'delete'])")"
  put "$s" input.dead_crossing "$(q "[e['ev'] for e in W if first(P, ev='mode', mode='ignore')['t'] <= e['t'] <= $t1 and e['ev'] in ('enter', 'leave', 'focusin', 'focusout')]")"
  # (the pong resumes the window: until the client logged it, then the motion that must reach it again)
  change_mode late "after Wait" || :
  input move $((CX + 25)) $((CY + 10)) sleep 300 move $((CX + 26)) $((CY + 10)) sleep 300
  evwait "any(e['ev'] == 'motion' and e['t'] > first(P, ev='late-pong')['t'] for e in P)" "the motion after the pong to reach the client" || :
  rm -f "$OUT/input.$s.back.png.json"
  cmd dump "$OUT/input.$s.back.png"; waitfile "$OUT/input.$s.back.png.json" "the shell's dump of the cursor after the pong" || :
  put "$s" input.alive_again "$(q "any(e['ev'] == 'motion' and e['t'] > first(P, ev='late-pong')['t'] for e in P)")"
  put "$s" input.back_crossing "$(q "[e['ev'] for e in W if e['t'] >= first(P, ev='late-pong')['t'] and e['ev'] in ('enter', 'leave', 'focusin', 'focusout')]")"
  finish; setto 1500
  for k in alive dead back; do
    put "$s" input.cursor_$k "$(python3 -c "import json; m=json.load(open('$OUT/input.$s.$k.png.json')); print('%dx%d hot %d,%d scale %g' % (m['w'], m['h'], m['hx'], m['hy'], m['scale']))" 2>/dev/null || echo none)"
  done
}
row input.still_hidden "not alive after Wait: the steps ran before the re-show" eq True
row input.dead_pointer "not alive after Wait: pointer events the client got" eq 0
row input.dead_keys "not alive after Wait: keys the client got (the keyboard is not taken)" eq
row input.dead_pinged "not alive after Wait: motion over it pings it" eq True
row input.dead_drag_moved "not alive after Wait: a title-bar drag moved it" eq no
row input.dead_close "not alive after Wait: the frame's close button sent a delete" eq 0
row input.dead_crossing "not alive: crossing/focus the second connection saw (the pointer leaves the window)" eq "['leave']"
row input.alive_again "after the pong: pointer motion reaches it again" eq True
row input.back_crossing "after the pong: crossing/focus the second connection saw (the pointer enters it again)" eq "['enter']"
row input.cursor_alive "cursor over the alive window (its X cursor)" eq
row input.cursor_dead "cursor over the not-alive window" eq
row input.cursor_back "cursor after the pong" eq

# (9) a press without motion pings with the press's time; (10) _NET_ACTIVE_WINDOW pings with its time
c_press() {
  local s=$1 t0 t1 T T2; start "$s" press
  [ "$TITLE" = none ] && { notready press; return 1; }
  # (one session: a session's first event is a motion, and the press comes 800 ms after the motion's ping)
  t0=$(mono)
  input move 40 40 sleep 300 move "$CX" "$CY" sleep 800 click 1
  evwait "any(e['ev'] == 'release' for e in P)" "the click's release to reach the client" || :
  evwait "len([e for e in P if e['t'] >= $t0 and e['ev'] == 'ping']) >= 2" "the press's ping (the move's came before it)" || :
  t1=$(mono)
  # (the press's X event may come later than mutter's ping on R: Xwayland delivered one 1 s late once; the ping's
  # serial is the press's own time, 800 ms after the move's)
  put "$s" press.pings "$(q "len([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] == 'ping']) - 1")"
  put "$s" press.serial_is_time "$(q "(lambda p: abs(p[1]['serial'] - p[0]['serial'] - 800) <= 100)([e for e in P if $t0 <= e['t'] <= $t1 and e['ev'] == 'ping'])")"
  # _NET_ACTIVE_WINDOW with a fresh server time T: a ping with T
  t0=$(mono)
  T=$(xrun "$s" python3 "$HERE/ping_probe.py" send activate "$WID" fresh)
  evwait "any(e['ev'] == 'ping' and e['t'] >= $t0 and e['serial'] == $T for e in P)" "the ping that carries the message's time" || :
  put "$s" activate.T "$(q "[e['serial'] == $T for e in P if e['t'] >= $t0 and e['ev'] == 'ping']")"
  # with 0: a ping (with a nonzero time)
  t0=$(mono)
  xrun "$s" python3 "$HERE/ping_probe.py" send activate "$WID" 0 >/dev/null
  evwait "any(e['ev'] == 'ping' and e['t'] >= $t0 for e in P)" "the ping of the message with time 0" || :
  put "$s" activate.zero "$(q "[e['serial'] != 0 for e in P if e['t'] >= $t0 and e['ev'] == 'ping']")"
  # with T=1 (older than the last user time): no ping. (The server's clock is the host's, in ms, and mutter and the
  # bridge compare times in the 32-bit wrap: 1 is older than a clock under 2^31 ms (24.8 days of uptime) and newer
  # than one above it, so 'stale' is a time an hour before a fresh one, and 1 where the clock is younger.) An
  # absence is shown by what comes after it: a message with a fresh time T2 sent behind the stale one is handled
  # behind it, and its ping ends the wait; the row counts the pings that are not T2's
  t0=$(mono)
  xrun "$s" python3 "$HERE/ping_probe.py" send activate "$WID" stale >/dev/null
  T2=$(xrun "$s" python3 "$HERE/ping_probe.py" send activate "$WID" fresh)
  evwait "any(e['ev'] == 'ping' and e['t'] >= $t0 and e['serial'] == $T2 for e in P)" "the ping of the message behind the stale one" || :
  put "$s" activate.stale "$(q "len([e for e in P if e['t'] >= $t0 and e['ev'] == 'ping' and e['serial'] != $T2])")"
  finish
}
row press.pings "a press without motion: pings (after the move's)" eq 1
row press.serial_is_time "a press without motion: the serial is the press's time (800 ms after the move's, +-100)" eq True
row activate.T "_NET_ACTIVE_WINDOW with a fresh T: one ping with T" eq "[True]"
row activate.zero "_NET_ACTIVE_WINDOW with 0: pings (with a nonzero time)" eq "[True]"
row activate.stale "_NET_ACTIVE_WINDOW with T=1 (older than the last user time): pings" eq 0

# (11) an override-redirect window that lists _NET_WM_PING is never pinged
c_override() {
  local s=$1; start "$s" override --override
  [ "$TITLE" = none ] && { notready override; return 1; }
  # (no frame: the window's own rectangle, from start. The session ends with a 500 ms stretch in which no ping may
  # come; the case is real once the click reached the window, and the input is sent once more, with a report, when
  # it has not within 8 s: the window may not have been where the shell takes pointer input at the first try)
  input move 40 40 sleep 300 move $((FX + FW / 2)) $((FY + FH / 2)) sleep 100 move $((FX + FW / 2 + 5)) $((FY + FH / 2)) sleep 100 click 1 sleep 500
  if ! evwait "any(e['ev'] == 'release' for e in P)" "the click to reach the override-redirect window" 8 quiet; then
    echo "run_not_responding.sh: $s: no click reached the override-redirect window within 8 s: sending the input again" >&2
    input move 40 40 sleep 300 move $((FX + FW / 2)) $((FY + FH / 2)) sleep 100 move $((FX + FW / 2 + 5)) $((FY + FH / 2)) sleep 100 click 1 sleep 500
    evwait "any(e['ev'] == 'release' for e in P)" "the click to reach the override-redirect window (second try)" || :
  fi
  put "$s" override.pings "$(q "len([e for e in P if e['ev'] == 'ping'])")"
  put "$s" override.got_input "$(q "any(e['ev'] in ('motion', 'press') for e in P)")"
  finish
}
row override.pings "override-redirect with _NET_WM_PING: pings after motion and a click" eq 0
row override.got_input "override-redirect: the pointer reached it (the case is real)" eq True

T0=$(date +%s.%N)
CASES="motion timeout motions400 resume wait close force noping input press override"
for c in $CASES; do
  picked "$c" || continue
  for s in $SIDES; do
    [ "$s" = R ] && [ -z "$RX" ] && { echo "no R display: skipping R"; continue; }
    echo "--- $c on $s"; STEP="$c/$s"; w "--- $c on $s"; "c_$c" "$s"
  done
done
cat "$OUT/geometry" 2>/dev/null

printf '\n%-34s | %-40s | %-40s\n' "row" "R" "B"
for r in "${ROWS[@]}"; do
  IFS='|' read -r key label kind fact <<<"$r"
  [ -e "$OUT/res.R.$key" ] || [ -e "$OUT/res.B.$key" ] || continue
  printf '%-34s | %-40s | %-40s\n' "$key" "$(get R "$key")" "$(get B "$key")"
done
echo
for r in "${ROWS[@]}"; do
  IFS='|' read -r key label kind fact <<<"$r"
  [ -e "$OUT/res.R.$key" ] || [ -e "$OUT/res.B.$key" ] || continue
  [ "$kind" = info ] && { echo "info $label: R $(get R "$key"); B $(get B "$key")"; continue; }
  if [[ " $SIDES " == *" B "* ]] && [[ " $SIDES " == *" R "* ]]; then
    if [ "$kind" = near ]; then near "$label (B vs R)" "$(get B "$key")" "$(get R "$key")" 100
    else check "$label (B vs R)" "$(get B "$key")" "$(get R "$key")"; fi
  fi
  for s in $SIDES; do
    [ -n "$fact" ] || continue
    if [ "$kind" = near ]; then near "$label ($s vs mutter's source)" "$(get "$s" "$key")" "$fact" 150
    else check "$label ($s vs mutter's source)" "$(get "$s" "$key")" "$fact"; fi
  done
done
if [ -e "$OUT/input.R.dead.png" ] && [ -e "$OUT/input.B.dead.png" ]; then
  for k in dead back; do
    python3 "$HERE/cursor_compare.py" "$OUT/input.R.$k.png" "$OUT/input.B.$k.png" >"$OUT/input.$k.cmp" 2>&1
    sed 's/^/  /' "$OUT/input.$k.cmp"
    check "cursor $k: drawn identically on B and R" "$(grep -c '^drawn identically: yes' "$OUT/input.$k.cmp")" 1
  done
fi
[ -n "$BPID" ] && { kill -0 "$BPID" 2>/dev/null && echo "bridge still running" || { FAIL=$((FAIL+1)); echo "FAIL the bridge is gone"; }; }
# a case whose client never came up (its start's timeout above): its rows are missing, and that is the FAIL
for k in "$OUT"/res.*.notready.*; do
  [ -e "$k" ] || continue
  set -- $(basename "$k" | tr . ' ' | cut -d' ' -f2,4 | tr ' ' ,); FAIL=$((FAIL+1))
  echo "FAIL the client did not come up (${1%%,*}, case ${1#*,}): $(cat "$k")"
done
echo "pass $PASS fail $FAIL"
[ "$FAIL" = 0 ] && [ "$PASS" -gt 0 ]
