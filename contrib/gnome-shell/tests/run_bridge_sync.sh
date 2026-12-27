#!/bin/bash
# The bridge's window sync end to end: a headless gnome-shell (GNOME 49/50) with xwlbridge-windows@xwlbridge and a
# probe extension (reports the desktop windows, moves/raises/maximises/tiles one on request), the bridge given as $1
# with -showwindows on an Xvnc engine, and X clients (xlogo, xeyes) driven from the X side (bridge_sync_x.py).
# MODE (second argument): sync (default) checks the sync of decorated windows (the bridge's visible frame around each
# X window: the desktop's frame rectangle is the X content plus the header on top; the resize margins, 12 px on
# every side, are outside it, as in the xdg window geometry, and remain in the surface's input region; checked
# against the _NET_FRAME_EXTENTS the bridge declares); sync-nodecorations
# runs the same checks with -nodecorations (the desktop window is the X window); off runs with
# XWLBRIDGE_WINDOWS_EXTENSION=off and checks the 0.1.2 behaviour, and what of the window state needs no extension;
# nofit plugs a second monitor in after the bridge started on Xvfb, whose X screen cannot grow: the layout no longer
# fits it, so the geometry sync goes off, and the work areas leave the root, while window state (keep-above, attention,
# activation) and the workspaces still follow the desktop, also on a window that opened while the extension was away;
# at the end the second monitor goes again and the work areas are back; state checks that the bridge owns each
# window's _NET_WM_STATE as mutter does on GNOME's own Xwayland (its pre-map state read once and what the compositor
# carries out of it asked before the first frame: maximised, fullscreen, minimised, also when the client changes it
# right after the map, each request answered by its own configure, a fullscreen asked right after a maximised map
# never out of the property again; written in mutter's order, a client's own write
# after map ignored, HIDDEN and STAYS_ON_TOP requests ignored, the property deleted on withdraw,
# _NET_WM_STATE_FOCUSED following the desktop's focus), ICCCM WM_STATE (Normal while shown, Withdrawn on withdraw),
# a hidden window whose X content keeps changing (xdg-shell v6 `suspended`: the damage is held, no frames go out, and
# the first frame after the restore is current) and a shown menu popup moved by its client (xdg-shell v3
# xdg_popup.reposition: moved in place, no new popup),
# generated entries (an unmatched app's own app and icon; a prepared window's entry written before its
# map, so it is in its app from its first frame once the shell loaded the entry, one write per app start, an
# early entry of a never-mapped window removed with its client and at the bridge's clean exit, which is this mode's
# last check), and what GTK 3 and Qt windows make of it (gtk3_state_probe.py: maximised before show, its restore button, and
# :backdrop while unfocused; qt_state_probe.py: showMaximized(), where PyQt6 is installed), a refused activation told
# again at each refusal and a client's DEMANDS_ATTENTION request at each request (GNOME flags them once the window is
# covered), keep-above when the extension comes back (a client's change meanwhile, the user's next change, also
# on a window that opened while the extension was away) and what else windows asked for or needed meanwhile, and a
# program's raise and lower of the window under the pointer; primary starts the shell with two virtual monitors and
# flips the desktop primary Meta-0 -> Meta-1 -> Meta-0 -> Meta-1 through org.gnome.Mutter.DisplayConfig
# (primary_flip.py), then checks within 3 s after each flip - and prints how long it took - that X's RandR primary
# (GetOutputPrimary on Xvnc; the primary RandR 1.5 monitor where the engine has a single output, as Xvfb does) is
# the output at the desktop's primary monitor's rectangle (primary_x.py), and on Xvnc that a primary a client chose itself
# (xrandr --primary) stays until the desktop's next change. ENGINE picks the engine (xvnc, or xvfb;
# nofit always uses xvfb, or ENGINE_NOFIT); BRIDGE_ARGS are appended to the bridge's arguments (for example
# -nodecorations for state, off or nofit).
# Run it in a container or VM with gnome-shell, Xvnc or Xvfb, xlogo, xeyes, xdotool, python3-xlib and (state,
# primary) python3-gi with GTK 3 (PyQt6 optional); state also needs python3-gi with GTK 4 (gi Gtk 4.0), libei.so.1
# and libX11 for its resize-margin checks, which are skipped (not failed) when GTK 4, libei.so.1 or libX11 is
# missing. Never run it inside your own desktop session (it refuses to run where a gnome-shell already owns
# org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_bridge_sync.sh /xwlbridge sync
#
# Exit status: 0 when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_bridge_sync.sh /path/to/xwlbridge [sync|sync-nodecorations|off|nofit|state|primary]}; MODE=${2:-sync}
case $MODE in sync|off|nofit|state|primary) DECOR=() ;; sync-nodecorations) DECOR=(-nodecorations) ;;
  *) echo "run_bridge_sync.sh: unknown mode $MODE" >&2; exit 2 ;; esac
MONITORS="--virtual-monitor 1280x720"; ENGINE=${ENGINE:-xvnc}; BRIDGE_ARGS=${BRIDGE_ARGS:-}
[ "$MODE" = nofit ] && { MONITORS="$MONITORS --virtual-monitor 1024x768"; ENGINE=${ENGINE_NOFIT:-xvfb}; }
# primary: two logical monitors of different sizes, so a primary-only flip is a change (as run_windows_ext.sh)
[ "$MODE" = primary ] && MONITORS="--virtual-monitor 1280x800 --virtual-monitor 1024x768" 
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
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "test probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const opacity = w => { const a = w.get_compositor_private(); if (!a) return 255;
    for (const c of a.get_children()) if (!(c instanceof Meta.BackgroundActor)) return c.get_opacity();
    return 255; };
const windowApp = w => { try { return Shell.WindowTracker.get_default().get_window_app(w); }
    catch (e) { return null; } };
const appIcon = w => { try {
    const app = windowApp(w);
    const info = app && app.get_app_info();
    const icon = info && info.get_icon();
    return icon ? icon.to_string() : '';
} catch (e) { return ''; } };
const appId = w => { try { const app = windowApp(w); return app ? app.get_id() : ''; }
    catch (e) { return ''; } };
const row = w => { const r = w.get_frame_rect();
    return JSON.stringify({title: w.get_title(), x: r.x, y: r.y, w: r.width, h: r.height,
        opacity: opacity(w), app: appId(w), icon: appIcon(w),
        above: w.is_above(), attention: w.demands_attention, focus: w.has_focus(),
        appears: w.appears_focused, minimized: w.minimized, max: w.is_maximized(), full: w.is_fullscreen(),
        mh: w.maximized_horizontally, mv: w.maximized_vertically,
        skip: w.skip_taskbar === true,
        sticky: typeof w.is_on_all_workspaces === 'function' ? w.is_on_all_workspaces() : false,
        type: typeof w.get_window_type === 'function' ? w.get_window_type() : -1}); };
export default class Probe extends Extension {
    enable() {
        // apps.log: each GAppInfoMonitor 'changed' and Shell.AppSystem 'installed-changed' (V36: the shell loads a
        // new .desktop file only when its app cache's 5 s debounce, restarted by each change, runs out), with the
        // wall clock in microseconds
        this._apps = [];
        const appsLine = what => {
            this._apps.push(GLib.get_real_time() + ' ' + what);
            GLib.file_set_contents('$OUT/apps.log', this._apps.join('\n') + '\n');
        };
        this._monitor = Gio.AppInfoMonitor.get();
        this._monitorId = this._monitor.connect('changed', () => appsLine('changed'));
        this._installedId = Shell.AppSystem.get_default().connect('installed-changed',
            () => appsLine('installed-changed'));
        // first.jsonl: each window as the desktop first shows it (its 'shown': the first frame on the desktop)
        this._first = [];
        this._created = global.display.connect('window-created', (_d, w) => {
            const id = w.connect('shown', () => {
                w.disconnect(id);
                this._first.push(row(w));
                GLib.file_set_contents('$OUT/first.jsonl', this._first.join('\n') + '\n');
            });
        });
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 100, () => {
            const wins = global.display.sort_windows_by_stacking(global.get_window_actors().map(a => a.meta_window));
            GLib.file_set_contents('$OUT/desk.jsonl', wins.map(row).join('\n') + '\n');
            try {
                const [ok, c] = GLib.file_get_contents('$OUT/cmd');
                if (ok) {
                    GLib.unlink('$OUT/cmd');
                    const [verb, title, a, b, e, f] = new TextDecoder().decode(c).trim().split(' ');
                    if (verb === 'shot') {
                        // shot PATH X Y W H: the desktop's area, as the user sees it (the bridge's frame included)
                        const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
                        new Shell.Screenshot().screenshot_area(+a, +b, +e, +f, stream, (o, res) => {
                            try { o.screenshot_area_finish(res); } catch (err) { log('probe: shot ' + err); }
                            stream.close(null);
                            GLib.file_set_contents(title + '.done', '');
                        });
                        return GLib.SOURCE_CONTINUE;
                    }
                    if (verb === 'lookup') {
                        // lookup ID: whether Shell.AppSystem knows the desktop id ID now (its cache loaded it)
                        GLib.file_set_contents('$OUT/lookup.' + title,
                            Shell.AppSystem.get_default().lookup_app(title) ? 'yes' : 'no');
                        return GLib.SOURCE_CONTINUE;
                    }
                    const w = wins.find(w => w.get_title() === title);
                    if (w && verb === 'move') w.move_frame(true, +a, +b);
                    if (w && verb === 'raise') w.activate(global.get_current_time());
                    if (w && verb === 'max') w.maximize();
                    if (w && verb === 'unmax') w.unmaximize();
                    if (w && verb === 'tile') {
                        let done = false;
                        try { w.tile(Meta.WindowTile.LEFT); done = true; } catch (e) {}
                        if (!done) {
                            const wa = w.get_work_area_current_monitor();
                            w.move_resize_frame(true, wa.x, wa.y, Math.floor(wa.width / 2), wa.height);
                        }
                    }
                    if (w && verb === 'halftile') {
                        // E10: GNOME's left/right half tiling sets the vertical maximise flag and moves
                        // the frame to the half work area (the 50.1 JS has no tile call, only that state)
                        const wa = w.get_work_area_current_monitor();
                        w.set_maximize_flags(Meta.MaximizeFlags.VERTICAL);
                        w.move_resize_frame(true, wa.x, wa.y, Math.floor(wa.width / 2), wa.height);
                    }
                    if (w && verb === 'above') w.make_above();
                    if (w && verb === 'unabove') w.unmake_above();
                    if (w && verb === 'minimize') w.minimize();
                    if (w && verb === 'unminimize') w.unminimize();
                }
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id); global.display.disconnect(this._created);
        this._monitor.disconnect(this._monitorId);
        Shell.AppSystem.get_default().disconnect(this._installedId);
    }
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
x_listening >"$OUT/x11.before"
# shellcheck disable=SC2086 # MONITORS is a word list
gnome-shell --headless --wayland $MONITORS >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
# GNOME's own Xwayland (R) appears after the shell starts; state compares configure_bounds with it
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [ "$MODE" = state ] && { [ -z "$RX" ] || [ -z "$RXAUTH" ]; }; then
  echo "run_bridge_sync.sh: GNOME's own Xwayland did not appear" >&2; exit 2
fi
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
[ "$MODE" = off ] && export XWLBRIDGE_WINDOWS_EXTENSION=off
# state: count the frames copied (the suspended check), as the bridge's -verbose log reports them
[ "$MODE" = state ] && export XWLBRIDGE_SHOW_FRAMELOG=1
# nofit and state: a keyboard for the desktop (a headless shell has none, so no window would ever get the
# keyboard), after a monitor configuration is applied (nofit: the bridge's Xvfb gets the first monitor's size; and
# without an applied configuration the virtual keyboard never reaches Wayland clients, measured)
if [ "$MODE" = nofit ] || [ "$MODE" = state ]; then
  env -u WAYLAND_DISPLAY python3 "$HERE/monitors.py" 1 >>"$OUT/run_monitors.log" 2>&1
  env -u WAYLAND_DISPLAY python3 "$HERE/rd_devices.py" >>"$OUT/run_monitors.log" 2>&1 & PIDS="$PIDS $!"
  sleep 1
fi
# shellcheck disable=SC2086 # BRIDGE_ARGS is a word list
"$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows "${DECOR[@]}" -nowrap $BRIDGE_ARGS \
  >"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"
bridge_up 20; sleep 2
# nofit: the second monitor is plugged in; Xvfb's screen cannot grow to the new layout
[ "$MODE" = nofit ] && { env -u WAYLAND_DISPLAY python3 "$HERE/monitors.py" 2 >>"$OUT/run_monitors.log" 2>&1; sleep 2; }
export DISPLAY=:20
X() { env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" "$@"; }
desk() { X desk "$OUT/desk.jsonl" "$@"; }
first() { X desk "$OUT/first.jsonl" "$@"; }
order() { X order "$OUT/desk.jsonl" xlogo xeyes; }
# a command for the probe, whole (renamed into place: written in place, the probe could read the file between its
# creation and the write, take it as empty and remove it, and the command was lost)
cmd() { echo "$*" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 1; }
# lookup ID: yes when the shell's Shell.AppSystem knows the desktop id ID now, no when not, none when the probe never
# answered (5 s)
lookup() { rm -f "$OUT/lookup.$1"; echo "lookup $1" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"
  for i in $(seq 50); do [ -s "$OUT/lookup.$1" ] && break; sleep 0.1; done; cat "$OUT/lookup.$1" 2>/dev/null || echo none; }
# appsince T0: the probe's GAppInfoMonitor 'changed' / 'installed-changed' events after T0 (date +%s%N), as +MS
appsince() { awk -v t0="$1" '{ ms = ($1 * 1000 - t0) / 1000000; if (ms >= 0) printf "%s+%d ", ($2 == "changed" ? "changed" : "installed"), ms }' \
  "$OUT/apps.log" 2>/dev/null; }
# wrote ID: how many times the bridge wrote (created or rewrote) the generated entry xwlbridge-ID.desktop
wrote() { grep -cF "/xwlbridge-$1.desktop so " "$OUT/bridge.log"; }
# probe_ready FILE TITLE NAME: wait (30 s at most) until a state probe has written FILE, which it does only once its
# window is shown, and the desktop shows a window titled TITLE; says what it waited for and how long
probe_ready() { local t0 ms; t0=$(date +%s%N)
  while :; do
    ms=$(( ($(date +%s%N) - t0) / 1000000 ))
    if [ -s "$1" ] && [ -n "$(desk "$2" title)" ]; then echo "$3: its report and its desktop window after $ms ms"; return 0; fi
    if [ "$ms" -ge 30000 ]; then
      echo "$3: after 30 s, report: $([ -s "$1" ] && echo written || echo none), desktop window: [$(desk "$2" title)]"
      return 1
    fi
    sleep 0.2
  done; }
PASS=0 FAIL=0 SKIPPED=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1"; else FAIL=$((FAIL+1)); echo "FAIL $1: got [$2], want [$3]"; fi; }
skipcheck() { SKIPPED=$((SKIPPED+1)); echo "skipped: $1"; }
xpos() { X geom $1 | cut -d, -f1,2; }
dpos() { desk "$1" x y; }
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
# the three atoms of a window opened maximised and fullscreen, as the property holds them; their order is the window
# manager's (mutter writes HORZ, VERT, FULLSCREEN: window-x11.c:2264-2300), so a row that compares B with R compares
# both the set and the order
full3() { tr ' ' '\n' | grep -oE '_NET_WM_STATE_(MAXIMIZED_HORZ|MAXIMIZED_VERT|FULLSCREEN)$' | paste -sd' '; }
M3="_NET_WM_STATE_MAXIMIZED_HORZ _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_FULLSCREEN"
# the same client on GNOME's own Xwayland (R), which only the `state` mode has
Rpremap() { env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/bridge_sync_x.py" premap "$@"; }
Rnet() { env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/bridge_sync_x.py" netstate "$1"; }
focused() { echo "$(has_state $L _NET_WM_STATE_FOCUSED) $(has_state $E _NET_WM_STATE_FOCUSED)"; }
# 1 when the desktop reports TITLE's KEY True (what the X property must then say), else 0
desk01() { [ "$(desk "$1" "$2")" = True ] && echo 1 || echo 0; }
ext() { gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m "org.gnome.Shell.Extensions.$1" xwlbridge-windows@xwlbridge >/dev/null; }
# The frame around a shown window's content, from both sides: the bridge's visible frame (the xdg window geometry) is
# the X content plus FH (the header) on top, with no resize margin in it; FM is 0 for a framed window too, the resize
# margins (12 px on every side) live outside the geometry (in the surface's input region). Without decorations both
# are 0.
# fr X Y: the desktop frame's position for content at X,Y; ct X Y: the content's for a frame at X,Y; fsize W H
# is the visible frame's size for content W,H.
frame_of() { local dw dh xw xh; IFS=, read -r dw dh <<<"$(desk "$1" w h)"; IFS=x read -r xw xh <<<"$(X geom "$2" | cut -d, -f3)"
  [[ $dw$dh$xw$xh =~ ^[0-9]+$ ]] && echo "$(( (dw - xw) / 2 )),$(( dh - xh - (dw - xw) / 2 ))" || echo "none"; }
F=$(frame_of xlogo $L); IFS=, read -r FM FH <<<"$F"; [[ $FM$FH =~ ^[0-9]+$ ]] || { FM=0; FH=0; }
echo "the visible frame around the content: side margin $FM, header $FH"
fr() { echo "$(( $1 - FM )),$(( $2 - FH ))"; }
ct() { echo "$(( $1 + FM )),$(( $2 + FH ))"; }
fsize() { echo "$(( $1 + 2 * FM )),$(( $2 + FH + FM ))"; }
# A maximised framed window keeps its header, as on GNOME's own Xwayland (mutter-x11-frames; v_ssdheader): its X window is the
# desktop's rectangle less the header on top. xless4 X,Y,W,H -> X,Y+FH,W,H-FH; xless2 W,H -> WxH-FH (FH is 0 without a frame).
xless4() { local x y w h; IFS=, read -r x y w h <<<"$1"; echo "$x,$((y + FH)),$w,$((h - FH))"; }
xless2() { local w h; IFS=, read -r w h <<<"$1"; echo "${w}x$((h - FH))"; }
dct() { ct $(desk $1 x y | tr , ' '); }   # the content position the desktop's frame of title $1 means
# every _NET_WM_STATE the bridge wrote on window ID (its -verbose log, one line per write, in order), up to the
# first log line that has UNTIL (all of them without), and those after that line. The bridge writes the property
# from two places, each with its own log line: `manage_at_map` at the MapNotify (mutter's manage write,
# core/window.c:1447-1448, "... is managed at its map: WM_STATE .., _NET_WM_STATE [..]") and `publish_state` for
# every value after it ("ID's _NET_WM_STATE: [..]"). Both are writes, so both count: with the extension away the
# map write is often the only one (nothing changes the state after it), and counting only the publish lines made
# the "every write carries FULLSCREEN" checks vacuous (0 writes) in the `off` mode.
writes() { awk -v p="$1's _NET_WM_STATE: [" -v m="$1 is managed at its map" -v u="${2:-}" \
  'u != "" && index($0, u){exit} index($0, p) || index($0, m){print}' "$OUT/bridge.log"; }
writes_after() { awk -v p="$1's _NET_WM_STATE: [" -v m="$1 is managed at its map" -v s="$2" \
  'on && (index($0, p) || index($0, m)){print} index($0, s){on=1}' "$OUT/bridge.log"; }
MAX2="_NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ"
UNMAX2="0:_NET_WM_STATE_MAXIMIZED_VERT:_NET_WM_STATE_MAXIMIZED_HORZ"
# a window maximised before map whose client asks to be restored right after the map, in the same flush (Wine:
# SW_SHOWMAXIMIZED, then SetWindowPlacement): mutter maximises it at manage and the request restores it to the size
# it mapped with. The desktop answers both requests in one batch (maximised, then 0x0 "the client decides")
unmaxnow() {
  X premap unmaxnow $MAX2 then:$UNMAX2 >"$OUT/unmaxnow.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3; local U; U=$(head -1 "$OUT/unmaxnow.id")
  check "$1pre-map MAXIMIZED_*, restored right after the map: not maximised, the client's own size" \
    "$(desk unmaxnow max) $(X geom $U | cut -d, -f3)" "False 220x140"
  check "$1... and the property says so" \
    "$(has_state $U _NET_WM_STATE_MAXIMIZED_VERT)$(has_state $U _NET_WM_STATE_MAXIMIZED_HORZ)" 00
  # E10 verifier V2: the restore goes in the Wayland batch of the map, so the desktop's first frame is already the
  # restored one, as on GNOME's own Xwayland (mutter takes the MapRequest and the request in one X batch), never the
  # maximised one
  check "$1... and its first frame on the desktop is the restored one, not maximised" \
    "$(first unmaxnow max) $(first unmaxnow w)x$(first unmaxnow h)" "False $(desk unmaxnow w)x$(desk unmaxnow h)"
}
# pre-map FULLSCREEN and MAXIMIZED_* (gtk_window_maximize() and gtk_window_fullscreen() before show, Qt's
# Maximized|FullScreen): it opens fullscreen and maximised, as mutter keeps both; the desktop answers each request
# with its own configure, so FULLSCREEN is in every value the bridge writes until the client leaves fullscreen;
# then it is maximised at the work area's size less the header (that of premap's first frame, maximised before:
# mutter's answer to leaving fullscreen is a maximised 0x0), and the desktop's restore gives the client's own size
fullmax() {
  X premap fullmax _NET_WM_STATE_FULLSCREEN $MAX2 >"$OUT/fullmax.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3; local FX; FX=$(head -1 "$OUT/fullmax.id")
  check "$1pre-map FULLSCREEN + MAXIMIZED_*: opens fullscreen (its first frame), maximised under it" \
    "$(first fullmax full) $(desk fullmax full max)" "True True,True"
  # what the X server itself holds while the window is still fullscreen: the three atoms. The log timeline below
  # counts the bridge's writes; this reads the property, so the check does not stand on the log alone
  check "$1... and the property on the X server holds all three while it is fullscreen" \
    "$(has_state $FX _NET_WM_STATE_FULLSCREEN)$(has_state $FX _NET_WM_STATE_MAXIMIZED_VERT)$(has_state $FX _NET_WM_STATE_MAXIMIZED_HORZ)" 111
  # R, GNOME's own Xwayland, on the same client: mutter manages it with all three atoms, in its order
  # (window-x11.c:2264-2300, called from meta_window_manage at core/window.c:1447-1448). The bridge owns B's
  # property, so what B must hold here is what R holds: this is the row the `off` mode's expectation is measured
  # against, and it is what the unit test the_map_writes_the_managed_state_when_the_extension_is_away pins.
  # Only the `state` mode has R. The twin is killed at once: a fullscreen desktop window would move the keyboard.
  if [ "$MODE" = state ]; then
    Rpremap fullmaxR _NET_WM_STATE_FULLSCREEN $MAX2 >"$OUT/fullmaxR.id" 2>&1 & local RPID=$!
    PIDS="$PIDS $RPID"; sleep 3; local FR; FR=$(head -1 "$OUT/fullmaxR.id")
    local b3 r3; b3=$(X netstate $FX | full3); r3=$(Rnet $FR | full3)
    kill $RPID 2>/dev/null; sleep 1
    check "$1... the same three atoms, in the same order, as on R (B | R)" "$b3 | $r3" "$M3 | $M3"
  fi
  X state $FX 0 _NET_WM_STATE_FULLSCREEN; sleep 1.5
  local n bad
  n=$(writes $FX "$FX asks for fullscreen false" | grep -c .)
  bad=$(writes $FX "$FX asks for fullscreen false" | grep -vc 'MAXIMIZED_HORZ MAXIMIZED_VERT FULLSCREEN')
  check "$1... FULLSCREEN and both MAXIMIZED_* in every _NET_WM_STATE written until it leaves fullscreen ($n)" \
    "$bad $([ "$n" -ge 1 ] && echo written)" "0 written"
  check "$1... and nothing asked at map was taken as not carried out" "$(grep -c "$FX asked before its map" "$OUT/bridge.log")" 0
  check "$1the client leaves fullscreen: maximised, the X window at the work area's size less the header" \
    "$(desk fullmax full max) $(X geom $FX | cut -d, -f3)" "False,True $(xless2 "$(first premap w h)")"
  cmd unmax fullmax; sleep 1
  check "$1the desktop restores it: the client's own size" "$(desk fullmax max) $(X geom $FX | cut -d, -f3)" "False 220x140"
}
# a bordered window (Xaw apps such as xlogo have border 1) maximised before map, restored: the size it mapped
# with, border included
bordered() {
  X premap bordered $MAX2 border:5 >"$OUT/bordered.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; local BD; BD=$(head -1 "$OUT/bordered.id")
  cmd unmax bordered; sleep 1
  check "$1a bordered window maximised before map, restored: the size it mapped with (220x140 + 2x5)" \
    "$(desk bordered max) $(X geom $BD | cut -d, -f3)" "False 230x150"
}
# a window maximised before map whose client asks for fullscreen right after the map, in the same flush (GTK 3's
# gtk_window_maximize() before show and gtk_window_fullscreen() after it, a player restoring both): mutter maximises
# it at manage and makes it fullscreen at the request at once, so FULLSCREEN never leaves its property once it is in;
# the desktop's answer to the at-map maximise, sent before it read the request, must not take it out. Then the same
# two asked back to back at run time on a normal window
fullsoon() {
  X premap mtf $MAX2 then:1:_NET_WM_STATE_FULLSCREEN >"$OUT/mtf.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3; local MT RT
  MT=$(head -1 "$OUT/mtf.id")
  check "$1pre-map MAXIMIZED_*, fullscreen asked right after the map: fullscreen and maximised" "$(desk mtf full max)" "True,True"
  check "$1... FULLSCREEN in every _NET_WM_STATE written after the request" \
    "$(writes_after $MT "$MT asks for fullscreen true" | grep -vc FULLSCREEN) $(writes_after $MT "$MT asks for fullscreen true" | grep -c . | awk '{print ($1 > 0) ? "written" : "none"}')" "0 written"
  check "$1... and nothing asked at map was taken as not carried out" "$(grep -c "$MT asked before its map" "$OUT/bridge.log")" 0
  X state $MT 0 _NET_WM_STATE_FULLSCREEN; sleep 1.5
  check "$1... the client leaves fullscreen: maximised, the X window at the desktop's size less the header" \
    "$(desk mtf full max) $(X geom $MT | cut -d, -f3)" "False,True $(xless2 "$(desk mtf w h)")"
  X premap rtmf >"$OUT/rtmf.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; RT=$(head -1 "$OUT/rtmf.id")
  X requests $RT 1:${UNMAX2#0:} 1:_NET_WM_STATE_FULLSCREEN; sleep 2
  check "$1a normal window asks for a maximise and fullscreen back to back: both, FULLSCREEN in every write after the request" \
    "$(desk rtmf full max) $(writes_after $RT "$RT asks for fullscreen true" | grep -vc FULLSCREEN)" "True,True 0"
}
if [ "$MODE" = sync ] || [ "$MODE" = sync-nodecorations ]; then
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  if [ "$MODE" = sync ]; then
    check "decorated: the visible frame is the content plus the header, no side margin"       "$([ "$FH" -gt 0 ] && [ "$FM" -eq 0 ] && echo yes)" yes
    check "decorated: the extension's rect of xlogo is its visible frame"       "$(desk xlogo w h)" "$(fsize $(X geom $L | cut -d, -f3 | tr x ' '))"
    check "decorated: _NET_FRAME_EXTENTS is the frame's header" "$(X extents $L)" "0,0,$FH,0"
  else
    check "-nodecorations: the desktop window is the X window" "$F" "0,0"
    check "-nodecorations: no _NET_FRAME_EXTENTS" "$(X extents $L)" none
  fi
  check "the same frame around xeyes" "$(frame_of xeyes $E)" "$FM,$FH"
  # ICCCM win_gravity (NorthWest by default; USPosition still defaults to it): the point the client asks is the
  # visible frame's top-left, as mutter's adjust_for_gravity places it, so the X content is the header below it.
  check "USPosition: xlogo's visible frame opens at 50,100" "$(xpos $L) $(dpos xlogo)" \
    "50,$((100 + FH)) 50,100"
  check "xeyes: X follows GNOME's placement" "$(xpos $E)" "$(dct xeyes)"
  X animate $L 300 200 0 0 10; sleep 1
  check "xlogo moves itself: the desktop follows" "$(dpos xlogo)" "$(fr 300 200)"
  X animate $L -100 200 0 0 10; sleep 1
  check "past the edge: the desktop clamps" "$(dpos xlogo)" "0,$(( 200 - FH ))"
  check "past the edge: X is put back" "$(xpos $L)" "$(ct 0 $(( 200 - FH )))"
  cmd move xeyes 600 400
  check "the desktop moves xeyes to 600,400: its visible frame is there" "$(dpos xeyes)" "600,400"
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
  check "repeats within 3 s are ignored" "$(grep -c 'raises itself: refused again, ignored' "$OUT/bridge.log")" 2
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
  # winstate audit C2: a pre-map keep-above is in force from the window's first frame (the window extension's
  # initial state, asked before the first commit), not racing the window's tag: ten maps in a row, each checked at
  # the desktop's first report of it, then destroyed
  for i in $(seq 10); do
    X premap "repeat$i" _NET_WM_STATE_ABOVE >"$OUT/repeat$i.id" 2>&1 &
    RP=$!; PIDS="$PIDS $RP"
    for n in $(seq 100); do [ -n "$(first repeat$i above)" ] && break; sleep 0.1; done
    check "pre-map ABOVE, map $i of 10: above at its first Changed" "$(first repeat$i above)" True
    kill $RP 2>/dev/null; wait $RP 2>/dev/null
  done
  cmd max xlogo
  for i in $(seq 20); do [ "$(X geom $L | tr x ,)" = "$(xless4 "$(desk xlogo x y w h)")" ] && break; sleep 0.1; done
  check "the desktop maximises xlogo: X is the desktop's rectangle less the header on top" "$(X geom $L | tr x ,)" "$(xless4 "$(desk xlogo x y w h)")"
  cmd unmax xlogo; sleep 0.5
  # a bordered window keeps its exact size over repeated maximise/restore cycles
  XSIZE=$(X geom $L | cut -d, -f3)
  BAD=0
  for i in $(seq 10); do
    cmd max xlogo
    cmd unmax xlogo
    [ "$(X geom $L | cut -d, -f3)" = "$XSIZE" ] || BAD=1
  done
  check "10 maximise/restore cycles keep xlogo's bordered size exactly ($XSIZE)" "$BAD" 0
  # tiling: the visible frame is exactly the left half of the work area (the shape of Meta.Window.tile)
  cmd max xlogo; sleep 0.5
  MAXRECT=$(desk xlogo x y w h)
  cmd unmax xlogo; sleep 0.5
  cmd tile xlogo; sleep 0.5
  IFS=, read -r MX MY MW MH <<<"$MAXRECT"
  check "tiling xlogo left: the visible frame is exactly the work area's left half" \
    "$(desk xlogo x y w h)" "$MX,$MY,$((MW / 2)),$MH"
elif [ "$MODE" = state ]; then
  # the bridge is the X display's window manager, so each shown window's _NET_WM_STATE is the bridge's, as it is
  # mutter's on GNOME's own Xwayland: read once at map, then written from the bridge's state in mutter's order
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  check "_NET_SUPPORTED: _NET_WM_STATE_FOCUSED" "$(supported -e _NET_WM_STATE_FOCUSED)" 1
  check "_NET_SUPPORTED: _NET_WM_STATE_HIDDEN (the window extension reports minimises)" \
    "$(supported -e _NET_WM_STATE_HIDDEN)" 1
  check "_NET_SUPPORTED: no STAYS_ON_TOP or SHADED (not carried out, as on mutter)" \
    "$(supported -e _NET_WM_STATE_STAYS_ON_TOP -e _NET_WM_STATE_SHADED)" 0
  check "_NET_SUPPORTED: _NET_WM_STATE_SKIP_TASKBAR (the window extension carries it out)" \
    "$(supported -e _NET_WM_STATE_SKIP_TASKBAR)" 1
  check "_NET_SUPPORTED: _NET_WM_STATE_BELOW (the window extension carries it out)" \
    "$(supported -e _NET_WM_STATE_BELOW)" 1
  # E10: a pre-map one-axis maximise's first frame on the desktop is already the settled one-axis rectangle,
  # never the client's own size (the first commit waits for the compositor's tiled configure). The first
  # sample on the 'shown' signal is the frame mutter first shows. The client has no position hints (premap, at
  # 80,80): mutter places no window maximised on an axis, so on GNOME's own Xwayland (R, the same client) the
  # free axis keeps the X window's own coordinate; the desktop frame's position must be R's.
  axis_first() { # $1 label, then the pre-map _NET_WM_STATE atoms
    local label=$1 title
    shift
    title=ax$label
    X premap "$title" "$@" >"$OUT/$title.id" 2>&1 & PIDS="$PIDS $!"
    env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/bridge_sync_x.py" premap "${title}R" "$@" \
      >"$OUT/${title}R.id" 2>&1 & PIDS="$PIDS $!"
    sleep 2
    check "pre-map $label: first shown frame is its settled size" \
      "$(first "$title" w)x$(first "$title" h)" "$(desk "$title" w)x$(desk "$title" h)"
    check "pre-map $label (no position hints): the desktop frame is where R has it" \
      "$(desk "$title" x y)" "$(desk "${title}R" x y)"
    # the axis it does not maximise keeps the client's own X size, also under a frame (the header comes on top)
    local b r
    b=$(head -1 "$OUT/$title.id"); r=$(head -1 "$OUT/${title}R.id")
    local xb xr
    xb=$(X geom "$b" | cut -d, -f3); xr=$(env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" \
      python3 "$HERE/bridge_sync_x.py" geom "$r" | cut -d, -f3)
    case $label in
      VERT) check "pre-map VERT: the X width is the client's, as on R" "${xb%x*}" "${xr%x*}" ;;
      HORZ) check "pre-map HORZ: the X height is the client's, as on R" "${xb#*x}" "${xr#*x}" ;;
    esac
  }
  axis_first VERT _NET_WM_STATE_MAXIMIZED_VERT
  axis_first HORZ _NET_WM_STATE_MAXIMIZED_HORZ
  axis_first BOTH _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ
  # S9b: configure_bounds (xdg-shell v4) cuts an over-tall window's first size to the work area at manage, as
  # GNOME's own Xwayland does. The same undecorated client is mapped on both displays; the first size X is told
  # (not a later maximise configure) must be the same.
  bounds_pair() { # $1 label, $2 width, $3 height
    local label=$1 ww=$2 hh=$3 pb pr
    env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" firstsize "boundsB$label" "$ww" "$hh" nodeco \
      >"$OUT/bounds.b.$label" 2>&1 & pb=$!; PIDS="$PIDS $pb"
    DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$HERE/bridge_sync_x.py" firstsize "boundsR$label" "$ww" "$hh" nodeco \
      >"$OUT/bounds.r.$label" 2>&1 & pr=$!; PIDS="$PIDS $pr"
    local i
    for i in $(seq 50); do [ "$(wc -l <"$OUT/bounds.b.$label")" -ge 2 ] && \
      [ "$(wc -l <"$OUT/bounds.r.$label")" -ge 2 ] && break; sleep 0.1; done
    local bs rs
    bs=$(sed -n '2p' "$OUT/bounds.b.$label")
    rs=$(sed -n '2p' "$OUT/bounds.r.$label")
    echo "over-tall ${ww}x${hh}: B first size $bs, R first size $rs"
    check "over-tall ${ww}x${hh}: B's first size is R's" "$bs" "$rs"
    kill "$pb" "$pr" 2>/dev/null; wait "$pb" "$pr" 2>/dev/null
  }
  bounds_pair one 1000 2000
  bounds_pair two 1280 2000
  bounds_pair three 3000 400
  cmd raise xlogo
  check "the desktop focuses xlogo: _NET_WM_STATE_FOCUSED on xlogo only" "$(focused)" "1 0"
  check "... as the desktop shows them focused" "$(desk01 xlogo appears) $(desk01 xeyes appears)" "1 0"
  # E13: an override-redirect notification with no window of its own is a borderless toplevel at its X position,
  # above normal windows, on every workspace, out of the window list, and it does not take the keyboard
  OT='or-window _NET_WM_WINDOW_TYPE_NOTIFICATION'
  X or-window --type _NET_WM_WINDOW_TYPE_NOTIFICATION 600 40 200 100 >"$OUT/ornotify.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  echo "override-redirect notification measured at $(dpos "$OT")"
  check "an override-redirect notification at 600,40 is on the desktop at its X position" "$(dpos "$OT")" "600,40"
  check "... above normal windows" "$(desk "$OT" above)" True
  check "... on all workspaces" "$(desk "$OT" sticky)" True
  check "... out of the taskbar and Alt+Tab" "$(desk "$OT" skip)" True
  check "... and it did not take the keyboard from xlogo" "$(desk01 xlogo focus) $(desk01 "$OT" focus)" "1 0"
  X or-window 0 0 120 80 >"$OUT/orplain.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  OP=$(dpos or-window)
  echo "plain override-redirect window measured at $OP (asked for 0,0)"
  check "a plain override-redirect window at 0,0 is shown" "$(desk or-window title)" "or-window"
  # mutter keeps a toplevel's top edge out of the top bar (a constraint it never applies to a real
  # override-redirect window): with the extension's or-unconstrained feature the initial position is
  # a user move, so it stays at 0,0; without it, 0,0 or just below the top bar. X keeps the client's
  # 0,0 either way.
  if gdbus call --session -d org.xwlbridge.Windows -o /org/xwlbridge/Windows \
       -m org.xwlbridge.Windows1.Features | grep -q "'or-unconstrained'"; then
    check "a plain override-redirect window at 0,0 is shown at exactly 0,0" "$OP" "0,0"
  else
    case "$OP" in 0,0|0,32) OPPOS=ok ;; *) OPPOS=$OP ;; esac
    check "a plain override-redirect window at 0,0 is shown at 0,0 or just below the top bar" "$OPPOS" "ok"
  fi
  check "... and X keeps the client's position" "$(xpos "$(head -1 "$OUT/orplain.id")")" "0,0"
  if gdbus call --session -d org.xwlbridge.Windows -o /org/xwlbridge/Windows \
       -m org.xwlbridge.Windows1.Features | grep -q "'or-unconstrained'"; then
    # the client moves its own override-redirect window away and back into the top bar (a notification
    # sliding in): its moves are user moves too, so mutter does not push it below the top bar
    ORW=$(head -1 "$OUT/orplain.id")
    X animate "$ORW" 300 300 0 0 10; sleep 1
    check "the client moves its override-redirect window to 300,300: the desktop follows" "$(dpos or-window)" "300,300"
    X animate "$ORW" 0 0 0 0 10; sleep 1
    check "... and back to 0,0: exactly 0,0, not below the top bar" "$(dpos or-window)" "0,0"
  fi
  # E2/BL-3: a palette that maps does not take the keyboard (mutter never focuses a UTILITY on map), and its
  # type forces skip-taskbar (out of Alt+Tab and the dash) with no hint from the client
  X premap palette type:_NET_WM_WINDOW_TYPE_UTILITY >"$OUT/palette.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  check "a UTILITY palette that maps does not take the keyboard" "$(desk01 xlogo focus) $(desk01 palette focus)" "1 0"
  check "... the desktop has it as UTILITY and out of the window list" \
    "$(desk palette type) $(desk palette skip)" "7 True"
  check "... the bridge's property says SKIP_TASKBAR" "$(has_state $(head -1 "$OUT/palette.id") _NET_WM_STATE_SKIP_TASKBAR)" 1
  # W11/E3: a window that maps with _NET_WM_USER_TIME 0 (show-without-activating) or WM_HINTS input false
  # (an on-screen keyboard) takes no keyboard: the extension gives it back to the window that had it
  X premap usertime0 usertime:0 >"$OUT/usertime0.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  U=$(head -1 "$OUT/usertime0.id")
  check "a window with _NET_WM_USER_TIME 0 that maps leaves the keyboard on xlogo" \
    "$(desk01 xlogo focus) $(desk01 usertime0 focus)" "1 0"
  X premap noinput input:false >"$OUT/noinput.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  check "a window with WM_HINTS input false that maps leaves the keyboard on xlogo" \
    "$(desk01 xlogo focus) $(desk01 noinput focus)" "1 0"
  # E14: clicking an on-screen keyboard (WM_HINTS input false, no WM_TAKE_FOCUS) raises it but leaves
  # the keyboard where it was, as on GNOME's own Xwayland: the desktop's focus, X focus and
  # _NET_ACTIVE_WINDOW all stay on xlogo
  X noinput noinput-click >"$OUT/noinputclick.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  cmd raise noinput-click
  check "clicking an input-false window leaves the keyboard on xlogo" \
    "$(desk01 xlogo focus) $(desk01 noinput-click focus)" "1 0"
  check "... X focus and _NET_ACTIVE_WINDOW stay on xlogo" \
    "$(X inputfocus) $(X rootwin _NET_ACTIVE_WINDOW)" "$L $L"
  cmd raise usertime0
  check "the desktop focuses usertime0: FOCUSED moves with it" \
    "$(has_state $L _NET_WM_STATE_FOCUSED) $(has_state $U _NET_WM_STATE_FOCUSED)" "0 1"
  # E4: an X client's lower is carried out by the desktop, and X follows
  X lower $E; sleep 1
  check "xeyes lowers itself: the desktop lowers it" "$(order)" "xeyes xlogo"
  check "... X's stacking follows" "$(xorder)" "xeyes xlogo"
  # E5: an X client's XSetInputFocus between its own two shown windows moves the desktop's keyboard with it
  X twowin xftwoa xftwob "$OUT/xf.go" >"$OUT/xftwo.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3
  cmd raise xftwoa
  touch "$OUT/xf.go"
  sleep 1.5
  check "XSetInputFocus from a client's window A to its own B: the desktop focuses B" \
    "$(desk01 xftwoa focus) $(desk01 xftwob focus)" "0 1"
  # a client's own write after map is not read (mutter: "we should be the one who set the property")
  X write $L _NET_WM_STATE_ABOVE _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ; sleep 1
  check "xlogo writes ABOVE and MAXIMIZED_* into its property: not above, not maximised" "$(desk xlogo above max)" "False,False"
  cmd raise xlogo
  check "... and the next state change writes the bridge's state over it" "$(X netstate $L)" "_NET_WM_STATE_FOCUSED"
  X state $E 1 _NET_WM_STATE_HIDDEN; sleep 1
  check "a _NET_WM_STATE_HIDDEN request does not minimise (EWMH, mutter: that is WM_CHANGE_STATE)" "$(desk xeyes minimized)" False
  X state $E 1 _NET_WM_STATE_STAYS_ON_TOP; sleep 1
  check "_NET_WM_STATE_STAYS_ON_TOP alone: not above (mutter has no such atom)" "$(desk xeyes above)" False
  X state $E 2 _NET_WM_STATE_ABOVE; sleep 1; X state $E 2 _NET_WM_STATE_ABOVE; sleep 1
  check "ABOVE toggled twice: still above (mutter's toggle tests demands-attention)" "$(desk xeyes above)" True
  X state $E 0 _NET_WM_STATE_ABOVE; sleep 1
  check "ABOVE removed: no longer above, and out of the property" "$(desk xeyes above) $(has_state $E _NET_WM_STATE_ABOVE)" "False 0"
  # E12: keep-below (an X window with _NET_WM_STATE_BELOW: conky, gkrellm, a video wallpaper) stays under every
  # normal window, even while focused, as on GNOME's own Xwayland. xeyes has WM_HINTS input false, so it is
  # never focusable by design (E14): use the focusable xlogo as the below window.
  cmd move xeyes $(dpos xlogo | tr , ' '); cmd raise xlogo; sleep 1
  X below $L; sleep 1
  check "_NET_WM_STATE_BELOW: xlogo under the overlapping xeyes" "$(order)" "xlogo xeyes"
  check "... and in xlogo's _NET_WM_STATE" "$(has_state $L _NET_WM_STATE_BELOW)" 1
  cmd raise xlogo; sleep 1
  check "activating a below window focuses it and keeps it under xeyes" \
    "$(desk01 xlogo focus) $(order)" "1 xlogo xeyes"
  X unbelow $L; sleep 1
  cmd raise xlogo; sleep 1
  check "removing BELOW: a raise puts xlogo on top again" "$(order) $(has_state $L _NET_WM_STATE_BELOW)" "xeyes xlogo 0"
  # xlogo has the keyboard; xeyes asks for modal, above and attention: one property, in mutter's order
  X state $E 1 _NET_WM_STATE_DEMANDS_ATTENTION; X state $E 1 _NET_WM_STATE_ABOVE; X state $E 1 _NET_WM_STATE_MODAL; sleep 1
  check "MODAL, ABOVE, DEMANDS_ATTENTION: written in mutter's order" "$(X netstate $E)" \
    "_NET_WM_STATE_MODAL _NET_WM_STATE_ABOVE _NET_WM_STATE_DEMANDS_ATTENTION"
  cmd raise usertime0
  check "usertime0 gets the keyboard: its attention ends, FOCUSED is last" "$(X netstate $U)" \
    "_NET_WM_STATE_FOCUSED"
  # a client that writes its state before map (winstate audit C3): Qt's keep-above, GTK's maximise, and what
  # mutter does not know
  X premap premap _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ _NET_WM_STATE_SHADED \
    _NET_WM_STATE_STAYS_ON_TOP _NET_WM_STATE_ABOVE >"$OUT/premap.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; P=$(head -1 "$OUT/premap.id")
  check "pre-map ABOVE: above on the desktop" "$(desk premap above)" True
  # mutter applies a pre-map maximise at manage: the window opens maximised, and its first frame on the desktop is
  # already the maximised one (never the client's own size first)
  check "pre-map MAXIMIZED_*: the desktop opens it maximised (its first frame, at the maximised size)" \
    "$(first premap max w h)" "True,$(desk premap w h)"
  check "pre-map MAXIMIZED_*: the property says what the desktop shows" \
    "$(has_state $P _NET_WM_STATE_MAXIMIZED_VERT)$(has_state $P _NET_WM_STATE_MAXIMIZED_HORZ)" \
    "$(desk01 premap max)$(desk01 premap max)"
  check "... maximised: the X window is the desktop's rectangle less the header on top" "$(X geom $P | tr x ,)" "$(xless4 "$(desk premap x y w h)")"
  check "pre-map SHADED and STAYS_ON_TOP: dropped, as mutter drops them" \
    "$(has_state $P _NET_WM_STATE_SHADED)$(has_state $P _NET_WM_STATE_STAYS_ON_TOP)" "00"
  # ICCCM WM_STATE: the window manager's, Normal while the window is managed
  check "a shown window: WM_STATE Normal" "$(X wmstate $P) $(X wmstate $L)" "Normal Normal"
  cmd unmax premap; sleep 1
  check "the desktop restores the window that opened maximised: X gets the client's own size back" \
    "$(desk premap max) $(X geom $P | cut -d, -f3)" "False 220x140"
  X withdraw $P; sleep 1
  check "withdrawn: its _NET_WM_STATE is deleted" "$(X hasprop $P _NET_WM_STATE)" no
  check "withdrawn: WM_STATE Withdrawn (ICCCM: the withdraw is done)" "$(X wmstate $P)" Withdrawn
  X map $P; sleep 2
  check "mapped again: nothing kept from the first map" "$(desk premap above) $(has_state $P _NET_WM_STATE_ABOVE)" "False 0"
  check "mapped again: WM_STATE Normal" "$(X wmstate $P)" Normal
  # a client that waits for a window manager before it goes on (TeamViewer's GUI check: WM_STATE on its window)
  X waitwm wmcheck >"$OUT/waitwm.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  check "a client that waits for a window manager to manage its window: managed ($(cut -d' ' -f3- "$OUT/waitwm.id"))" \
    "$(cut -d' ' -f2 "$OUT/waitwm.id")" managed
  # a pre-map HIDDEN: mutter minimises the window at placement, before it is ever shown (no 'shown' report)
  X premap hidden _NET_WM_STATE_HIDDEN >"$OUT/hidden.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; H=$(head -1 "$OUT/hidden.id")
  check "pre-map _NET_WM_STATE_HIDDEN: minimised, never shown first (mutter: minimised after placement)" \
    "$(first hidden minimized) $(desk hidden minimized)" "None True"
  # ... and the app learns it from the map on (the bridge manages it Iconic for the pre-map HIDDEN,
  # then the window extension's report of the minimise keeps it), as on mutter
  check "... managed: WM_STATE Iconic and _NET_WM_STATE_HIDDEN" \
    "$(X wmstate $H) $(has_state $H _NET_WM_STATE_HIDDEN)" "Iconic 1"
  # V26: xterm -iconic (WM_HINTS IconicState) is minimised before its first frame, so no visible frame is ever
  # painted; the app sees Iconic from the start
  X premap iconic iconic >"$OUT/iconic.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; I=$(head -1 "$OUT/iconic.id")
  check "WM_HINTS IconicState: minimised before any visible report (never shown)" \
    "$(first iconic minimized) $(desk iconic minimized)" "None True"
  check "... managed: WM_STATE Iconic and _NET_WM_STATE_HIDDEN" \
    "$(X wmstate $I) $(has_state $I _NET_WM_STATE_HIDDEN)" "Iconic 1"
  # V26: a window mapped maximised at its own 400x300+200+150 restores there on the first unmaximise (mutter's
  # saved rectangle is the bridge's restore_rect, not its placement)
  X place restore 200 150 400 300 $MAX2 >"$OUT/restore.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; R=$(head -1 "$OUT/restore.id")
  check "a window mapped maximised at 200,150 400x300 opens maximised" "$(desk restore max)" True
  cmd unmax restore; sleep 1
  # (V5: with NorthWest gravity the visible frame is at the asked position, as mutter places an X window's frame,
  # so the restore is checked on the frame's desktop position; the X content is one header lower)
  check "the first unmaximise restores its frame to 200,150 and its size to 400x300" \
    "$(dpos restore) $(X geom $R | cut -d, -f3) $(desk restore max)" "200,150 400x300 False"
  # GTK 3 reads _NET_WM_STATE back
  gtk_start() { # $1: the probe's log file
    env -u WAYLAND_DISPLAY GDK_BACKEND=x11 NO_AT_BRIDGE=1 python3 "$HERE/gtk3_state_probe.py" "$OUT/gtk.jsonl" gtkprobe \
      --maximize >"$1" 2>&1 & GTK_PID=$!; PIDS="$PIDS $GTK_PID"
  }
  GTK_B0=$(wc -l <"$OUT/bridge.log")
  gtk_start "$OUT/gtk.log"
  # the probe writes its file only once its window is shown: wait for that and for the desktop's window (30 s at
  # most; a client start took over 12 s under host load), then 2 s in which GTK reads the state back
  if ! probe_ready "$OUT/gtk.jsonl" gtkprobe "the GTK 3 probe"; then
    # keep the first attempt's gtk.log and the bridge's log slice for its window, show its last 20 lines, retry once
    tail -n +$((GTK_B0 + 1)) "$OUT/bridge.log" >"$OUT/gtk.bridge.log.timeout"
    echo "GTK 3 probe: the readiness wait timed out; kept $OUT/gtk.log and $OUT/gtk.bridge.log.timeout"
    echo "GTK 3 probe: its last 20 log lines:"
    tail -n 20 "$OUT/gtk.log"
    echo "GTK 3 probe: retrying the probe once"
    kill "$GTK_PID" 2>/dev/null
    for i in $(seq 20); do kill -0 "$GTK_PID" 2>/dev/null || break; sleep 0.1; done
    # a first probe that survived TERM must not write gtk.jsonl under the retry
    kill -KILL "$GTK_PID" 2>/dev/null
    # a report the first attempt may have written before its window's title could be read must not make the
    # retry pass without a window of its own
    rm -f "$OUT/gtk.jsonl"
    GTK_B0=$(wc -l <"$OUT/bridge.log")
    gtk_start "$OUT/gtk.retry.log"
    if ! probe_ready "$OUT/gtk.jsonl" gtkprobe "the GTK 3 probe (retry)"; then
      tail -n +$((GTK_B0 + 1)) "$OUT/bridge.log" >"$OUT/gtk.retry.bridge.log.timeout"
      echo "GTK 3 probe: the retry's readiness wait timed out too; kept $OUT/gtk.retry.log and $OUT/gtk.retry.bridge.log.timeout"
      echo "GTK 3 probe: the retry's last 20 log lines:"
      tail -n 20 "$OUT/gtk.retry.log"
      check "the GTK 3 probe showed its window after one retry" no yes
    fi
  fi
  sleep 2
  G() { X desk "$OUT/gtk.jsonl" gtkprobe "$@"; }
  check "GTK 3 gtk_window_maximize() before show: the desktop opens it maximised (its first frame)" \
    "$(first gtkprobe max)" True
  check "GTK 3, maximised before show: GTK takes it as the desktop shows it" "$(G maximized)" "$(desk gtkprobe max)"
  check "... and GTK never read its maximise back as undone" "$(G history)" "[True]"
  check "... and its maximise button says so (no restore button on a normal window)" "$(G button)" \
    "$([ "$(desk gtkprobe max)" = True ] && echo window-restore-symbolic || echo window-maximize-symbolic)"
  # Qt's showMaximized(), where PyQt6 is installed
  if python3 -c 'import PyQt6.QtWidgets' 2>/dev/null; then
    env -u WAYLAND_DISPLAY QT_QPA_PLATFORM=xcb python3 "$HERE/qt_state_probe.py" "$OUT/qt.jsonl" qtprobe \
      --maximized >"$OUT/qt.log" 2>&1 & PIDS="$PIDS $!"
    probe_ready "$OUT/qt.jsonl" qtprobe "the Qt probe"; sleep 2
    Q() { X desk "$OUT/qt.jsonl" qtprobe "$@"; }
    QW=$(printf '%#x' "$(env -u WAYLAND_DISPLAY xdotool search --name '^qtprobe$' | head -1)")
    check "Qt showMaximized(): the desktop opens it maximised (its first frame)" "$(first qtprobe max)" True
    check "... Qt takes it as maximised, and never read it back as undone" "$(Q maximized history)" "True,[True]"
    check "... WM_STATE Normal, so Qt takes it as not minimised" "$(X wmstate $QW) $(Q minimized)" "Normal False"
  else
    echo "skip Qt showMaximized() checks: no PyQt6 here"
  fi
  cmd raise xlogo
  check "GTK 3 unfocused: :backdrop" "$(G backdrop) $(desk01 gtkprobe appears)" "True 0"
  cmd raise gtkprobe
  check "GTK 3 focused again: no :backdrop" "$(G backdrop) $(desk01 gtkprobe appears)" "False 1"
  # SDL 2 maps a fullscreen game with _NET_WM_STATE_FULLSCREEN, changes the X mode, and only then asks for
  # fullscreen: the pre-map atom is kept as an accepted request, so the bridge's mode emulation finds the game
  X premap sdlfs _NET_WM_STATE_FULLSCREEN >"$OUT/sdlfs.id" 2>&1 & FS=$!; PIDS="$PIDS $FS"
  sleep 2; SD=$(head -1 "$OUT/sdlfs.id")
  check "pre-map FULLSCREEN: the desktop opens it fullscreen (its first frame)" "$(first sdlfs full)" True
  check "pre-map FULLSCREEN: kept as an accepted request" "$(has_state $SD _NET_WM_STATE_FULLSCREEN)" 1
  if [ "$ENGINE" = xvnc ]; then
    xr() { env -u WAYLAND_DISPLAY xrandr "$@"; }
    OUTPUT=$(xr | awk '/ connected/{print $1; exit}')
    SMALL=$(xr | awk '/^ +[0-9]+x[0-9]+/{split($1, m, "x"); if (m[1] < 1280 && m[2] < 720) {print $1; exit}}')
    xr --output "$OUTPUT" --mode "$SMALL" >"$OUT/xrandr.log" 2>&1; sleep 1
    check "... so its mode change before the request is emulated for it ($SMALL)" \
      "$(grep -c "$SD switched CRTC .* emulating the mode" "$OUT/bridge.log")" 1
  fi
  kill $FS 2>/dev/null; sleep 1
  unmaxnow ""
  fullmax ""
  bordered ""
  fullsoon ""
  # a pre-map FULLSCREEN window whose client leaves fullscreen right after the map: the request takes effect at
  # once, as mutter's does, and the desktop's answer to the at-map request, which predates it, does not bring
  # FULLSCREEN back into the property
  X premap fullout _NET_WM_STATE_FULLSCREEN then:0:_NET_WM_STATE_FULLSCREEN >"$OUT/fullout.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3; FO=$(head -1 "$OUT/fullout.id")
  check "pre-map FULLSCREEN, left right after the map: not fullscreen, the client's own size" \
    "$(desk fullout full) $(X geom $FO | cut -d, -f3)" "False 220x140"
  check "... and no _NET_WM_STATE written after the request has FULLSCREEN" \
    "$(writes_after $FO "$FO asks for fullscreen false" | grep -c FULLSCREEN)" 0
  # maximise and restore asked back to back at run time: the desktop answers both in one batch, and the restore
  # gives back the size the window had (each configure is worked in its own state, against what X was told last)
  X premap backtoback >"$OUT/b2b.id" 2>&1 & PIDS="$PIDS $!"
  RXc() { env -u WAYLAND_DISPLAY DISPLAY="$RX" XAUTHORITY="$RXAUTH" python3 "$HERE/bridge_sync_x.py" "$@"; }
  RXc premap backtobackR >"$OUT/b2bR.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; BB=$(head -1 "$OUT/b2b.id"); BR=$(head -1 "$OUT/b2bR.id")
  X requests $BB 1:${UNMAX2#0:} $UNMAX2; RXc requests $BR 1:${UNMAX2#0:} $UNMAX2; sleep 2
  check "maximise and restore asked back to back: not maximised, its own size" \
    "$(desk backtoback max) $(X geom $BB | cut -d, -f3)" "False 220x140"
  # E10 verifier V1: and the property says so, as on GNOME's own Xwayland (mutter writes it at each request): a
  # configure older than the desktop's report (the maximised one, after the report that says restored) must not
  # write the axes back
  maxatoms() { tr ' ' '\n' | grep -c MAXIMIZED; }
  check "... and no MAXIMIZED atom in its _NET_WM_STATE, as on R (B R)" \
    "$(X netstate $BB | maxatoms) $(RXc netstate $BR | maxatoms)" "0 0"
  # a refused activation: mutter decides at every refusal whether the window demands attention, and sets it only
  # for a covered window (meta_window_set_demands_attention: "in full view, there's no point setting the flag")
  X place att1 40 560 200 100 >"$OUT/att1.id" 2>&1 & PIDS="$PIDS $!"
  X place att2 320 560 200 100 >"$OUT/att2.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; A2=$(head -1 "$OUT/att2.id")
  cmd raise att2; cmd raise att1
  check "att2 next to the focused att1: in full view" "$(X covered "$OUT/desk.jsonl" att2) $(desk att1 focus)" "False True"
  X activate $A2; sleep 1
  check "att2 asks to be activated without input, in full view: the desktop flags nothing (mutter)" \
    "$(desk att2 attention)" False
  cmd move att1 $(dpos att2 | tr , ' '); sleep 0.5
  check "the desktop moves att1 over att2: att2 is covered" "$(X covered "$OUT/desk.jsonl" att2)" True
  sleep 2.5  # past the raise gating's 3 s since the first request
  X activate $A2; sleep 1
  check "att2 asks again, covered: it demands attention on the desktop now" "$(desk att2 attention)" True
  # the same for a client's own request (Qt's QApplication::alert): mutter's _NET_WM_STATE handler decides at each
  # ADD of DEMANDS_ATTENTION, so a request repeated once the window is covered flags it, although the bridge's
  # state did not change
  A1=$(head -1 "$OUT/att1.id")
  cmd raise att2; cmd move att1 40 560; sleep 0.5
  check "att1 next to the focused att2: in full view" "$(X covered "$OUT/desk.jsonl" att1) $(desk att2 focus)" "False True"
  X state $A1 1 _NET_WM_STATE_DEMANDS_ATTENTION; sleep 1
  check "att1 asks DEMANDS_ATTENTION in full view: the desktop flags nothing (mutter)" "$(desk att1 attention)" False
  cmd move att2 $(dpos att1 | tr , ' '); sleep 0.5
  check "the desktop moves att2 over att1: att1 is covered" "$(X covered "$OUT/desk.jsonl" att1)" True
  X state $A1 1 _NET_WM_STATE_DEMANDS_ATTENTION; sleep 1
  check "att1 asks DEMANDS_ATTENTION again, covered: it demands attention on the desktop now" \
    "$(desk att1 attention)" True
  # the extension goes and comes back (as at every unlock): keep-above is told again as each window has it (two
  # windows whose client removed ABOVE meanwhile: whichever the bridge comes to second would flap if it were told
  # from the state before), and the desktop's next report is the user's change, not a first report of the window,
  # also for a window that opened while the extension was away (an app's window that opens during the lock screen)
  X state $L 1 _NET_WM_STATE_ABOVE; X state $A1 1 _NET_WM_STATE_ABOVE; sleep 1
  check "xlogo and att1 ask ABOVE: above on the desktop" "$(desk xlogo above) $(desk att1 above)" "True True"
  ext DisableExtension; sleep 1
  X state $L 0 _NET_WM_STATE_ABOVE; X state $A1 0 _NET_WM_STATE_ABOVE
  X place away 600 440 200 100 >"$OUT/away.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; AW=$(head -1 "$OUT/away.id")
  # what else a window asks or needs meanwhile: all workspaces; an override-redirect window, shown only with the
  # extension; one that never takes the keyboard, which mutter gives it, knowing nothing of that
  X state $A1 1 _NET_WM_STATE_STICKY
  X or-window --type SPLASH 900 120 160 90 >"$OUT/oraway.id" 2>&1 & ORAW=$!; PIDS="$PIDS $ORAW"
  cmd raise away
  X noinput osk-away >"$OUT/oskaway.id" 2>&1 & OSKAW=$!; PIDS="$PIDS $OSKAW"
  sleep 2
  ext EnableExtension; sleep 3
  check "extension back: att1, which asked for all workspaces while it was away, is on all" "$(desk att1 sticky)" True
  check "extension back: an override-redirect window that came up while it was away is shown at its place" \
    "$(dpos 'or-window SPLASH')" "900,120"
  check "extension back: a window that never takes the keyboard and came up while it was away gives it back" \
    "$(desk01 osk-away focus) $(desk01 away focus)" "0 1"
  cmd raise xlogo; cmd raise osk-away
  check "... and a click on it leaves the keyboard on xlogo" "$(desk01 xlogo focus) $(desk01 osk-away focus)" "1 0"
  cmd raise noinput-click
  check "... as a click on one that was there before does" "$(desk01 xlogo focus) $(desk01 noinput-click focus)" "1 0"
  X state $A1 0 _NET_WM_STATE_STICKY; kill $ORAW $OSKAW 2>/dev/null; cmd raise away
  check "extension back: the ABOVE xlogo and att1 removed while it was away is gone on the desktop too" \
    "$(desk xlogo above) $(has_state $L _NET_WM_STATE_ABOVE) $(desk att1 above) $(has_state $A1 _NET_WM_STATE_ABOVE)" \
    "False 0 False 0"
  flaps() { awk -v w="$1 stays above other windows" '/window state no longer follows the desktop/{n=0} index($0, w){n++} END{print n+0}' "$OUT/bridge.log"; }
  check "... and neither was told above on the way (no flap)" "$(flaps $L) $(flaps $A1)" "0 0"
  check "extension back: xeyes still above" "$(desk xeyes above) $(has_state $E _NET_WM_STATE_ABOVE)" "True 1"
  cmd unabove xeyes; sleep 1
  check "the user turns Always on Top off after the extension came back: off, and out of the property" \
    "$(desk xeyes above) $(has_state $E _NET_WM_STATE_ABOVE)" "False 0"
  check "a window that opened while the extension was away: not above" \
    "$(desk away above) $(has_state $AW _NET_WM_STATE_ABOVE)" "False 0"
  cmd above away; sleep 1
  check "the user's first Always on Top on it after the extension came back: above, and in its property" \
    "$(desk away above) $(has_state $AW _NET_WM_STATE_ABOVE)" "True 1"
  # W7: a minimise on the desktop (the title bar button, Super+H, the dash) reaches the X app: WM_STATE Iconic and
  # _NET_WM_STATE_HIDDEN, and a restore clears both, as on GNOME's own Xwayland
  cmd minimize xlogo
  check "the desktop minimises xlogo: WM_STATE Iconic and _NET_WM_STATE_HIDDEN" \
    "$(X wmstate $L) $(has_state $L _NET_WM_STATE_HIDDEN)" "Iconic 1"
  cmd unminimize xlogo
  check "the desktop restores xlogo: WM_STATE Normal and no HIDDEN" \
    "$(X wmstate $L) $(has_state $L _NET_WM_STATE_HIDDEN)" "Normal 0"
  # A8b/A10: a generated entry carries the app's _NET_WM_ICON and is written at the top level of
  # applications/ (GNOME's app monitor watches only that level, so a new file in a subdirectory was not
  # picked up until the next login). An X window mapped after the shell started gets its generated app in
  # WindowTracker within 10 s (GNOME loads the new entry about 5 s later; the extension's AppsChanged then
  # makes the bridge resend the app id), with the icon's PNG as the app icon, and is never left attributed
  # to another generated app (att1/att2 are generated entries of this test's other windows).
  T0=$(date +%s%N)
  X iconwin iconprobe 600 450 200 100 64 0x12 0x34 0x56 >"$OUT/iconprobe.id" 2>&1 & PIDS="$PIDS $!"
  IE=$HOME/.local/share/applications/xwlbridge-iconprobe.desktop
  OLD=$HOME/.local/share/applications/xwlbridge/iconprobe.desktop
  for i in $(seq 100); do [ -f "$IE" ] && break; sleep 0.1; done
  ICON=$(sed -n 's/^Icon=//p' "$IE" 2>/dev/null | head -1)
  APPID= APPICON= WRONG="" LOADED=0
  for i in $(seq 100); do
    APPID=$(desk iconprobe app); APPICON=$(desk iconprobe icon)
    if [ "$APPID" = xwlbridge-iconprobe.desktop ]; then LOADED=1; fi
    if [ "$LOADED" = 1 ]; then
      case "$APPID" in
        xwlbridge-*.desktop)
          if [ "$APPID" != xwlbridge-iconprobe.desktop ]; then
            case " $WRONG " in *" $APPID "*) ;; *) WRONG="$WRONG $APPID";; esac
          fi;;
      esac
    fi
    [ "$APPID" = xwlbridge-iconprobe.desktop ] && [ -n "$ICON" ] && [ "$APPICON" = "$ICON" ] && break
    sleep 0.1
  done
  # and it stays its own app for another second (the same rule: once its entry loaded, never another app)
  for i in $(seq 10); do
    APPID=$(desk iconprobe app)
    if [ "$LOADED" = 1 ]; then
      case "$APPID" in
        xwlbridge-*.desktop)
          if [ "$APPID" != xwlbridge-iconprobe.desktop ]; then
            case " $WRONG " in *" $APPID "*) ;; *) WRONG="$WRONG $APPID";; esac
          fi;;
      esac
    fi
    sleep 0.1
  done
  TOOK=$(( ($(date +%s%N) - T0) / 1000000 ))
  echo "A8b: WindowTracker gave the generated app ${APPID:-none} after ${TOOK} ms"
  check "an X window mapped after the shell started gets its generated app within 10 s (${TOOK} ms)" \
    "$([ "$APPID" = xwlbridge-iconprobe.desktop ] && [ "$TOOK" -le 10000 ] && echo yes)" yes
  check "the window is never attributed to another generated app after its own entry loaded" \
    "${WRONG:-none}" none
  check "the generated entry is at the top level of applications/, not in a subdirectory" \
    "$([ -f "$IE" ] && [ ! -e "$OLD" ] && echo yes)" yes
  check "a generated entry for a window with _NET_WM_ICON has an absolute Icon=" \
    "$([ -f "$IE" ] && sed -n 's/^Icon=\(.*\)$/\1/p' "$IE" | grep -c '^/')" 1
  check "... a 64x64 PNG that exists" "$(basename "$(dirname "$(dirname "$ICON")")"),$([ -f "$ICON" ] && echo exists)" "64x64,exists"
  ICONCOL=$(env -u WAYLAND_DISPLAY python3 -c '
import struct, sys, zlib
d = open(sys.argv[1], "rb").read()
at, idat = 8, b""
while at < len(d):
    n = struct.unpack(">I", d[at:at+4])[0]
    if d[at+4:at+8] == b"IDAT": idat += d[at+8:at+8+n]
    at += 12 + n
p = zlib.decompress(idat)[1:5]
print("%02x%02x%02x%02x" % (p[3], p[0], p[1], p[2]))
' "$ICON")
  check "... whose pixels decode to the window's colour" "$ICONCOL" ff123456
  ICONINFO=$(env -u WAYLAND_DISPLAY python3 -c '
import gi, sys
gi.require_version("Gio", "2.0")
from gi.repository import Gio
info = Gio.DesktopAppInfo.new_from_filename(sys.argv[1])
icon = info.get_icon() if info else None
print(icon.to_string() if icon else "")
' "$IE")
  check "... and GLib reports that icon for the generated entry" "$ICONINFO" "$ICON"
  check "... and the shell's app for the window reports the same icon" "$APPICON" "$ICON"
  echo "A8b (M3): load $(cut -d' ' -f1-3 /proc/loadavg); the shell's app monitor since the probe started: $(appsince $T0)"
  # V36: a fresh app that prepares its top-level (WM_CLASS, WM_NORMAL_HINTS and its icon) well before it shows it is
  # in its generated app from its first frame: the bridge writes the entry 250 ms after the window's properties
  # settle, before the map. The probe holds its map until the harness creates its release file, which it does once
  # the shell knows the entry (lookup_app after an AppsChanged; the 5 s debounce in gnome-shell's app cache, however
  # long the host's load makes it, is not the bridge's), so the check does not depend on the host's load.
  TE=$HOME/.local/share/applications/xwlbridge-timingprobe.desktop
  X iconwin timingprobe 620 460 200 100 64 0x22 0x44 0x66 hints release="$OUT/timingprobe.go" seen="$TE" \
    >"$OUT/timingprobe.id" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 200); do [ -f "$TE" ] && break; sleep 0.05; done
  TAPPEAR=$(date +%s%N); A0=$(grep -c "AppsChanged: the shell reloaded" "$OUT/bridge.log")
  KNOWN=no TAC=0
  if [ -f "$TE" ]; then
    for i in $(seq 600); do
      A=$(grep -c "AppsChanged: the shell reloaded" "$OUT/bridge.log")
      if [ "$A" -gt "$A0" ]; then
        A0=$A; TAC=$(date +%s%N); LK=$(lookup xwlbridge-timingprobe.desktop)
        [ "$LK" = yes ] && { KNOWN=yes; break; }
        # (no answer from the probe: the first AppsChanged 5 s or more after the entry appeared)
        [ "$LK" = none ] && [ $(( (TAC - TAPPEAR) / 1000000 )) -ge 5000 ] && { KNOWN=fallback; break; }
      fi
      sleep 0.1
    done
  fi
  echo "V36: the early entry was in the shell after $(( (TAC - TAPPEAR) / 1000000 )) ms (the AppsChanged with lookup_app non-null: $KNOWN; app monitor: $(appsince $TAPPEAR))"
  check "the shell loaded the early entry of a prepared, unshown window (lookup_app after an AppsChanged, 60 s cap)" \
    "$([ -f "$TE" ] && [ "$KNOWN" != no ] && echo yes)" yes
  touch "$OUT/timingprobe.go"
  for i in $(seq 300); do grep -q '"title":"timingprobe"' "$OUT/first.jsonl" 2>/dev/null && break; sleep 0.1; done
  TFIRST=$(first timingprobe app)
  echo "V36: first-frame app of a fresh app that prepared its window before showing it: ${TFIRST:-none}"
  check "a fresh app's prepared window has its generated app at its first frame (${TFIRST:-none})" \
    "$TFIRST" xwlbridge-timingprobe.desktop
  check "... its entry was there before the window mapped (the probe looked at its map)" \
    "$(grep -o 'seen .*' "$OUT/timingprobe.id")" "seen yes"
  # one write per app start (the bridge's log of each create or rewrite): the early one for timingprobe, the map's
  # for the others; the GTK 3 probe's leader (instance only, InputOnly, never mapped) writes nothing, so its window
  # keeps the app id of its class, as on the parent
  check "generated entries written once each: timingprobe, iconprobe, the GTK 3 probe" \
    "$(wrote timingprobe) $(wrote iconprobe) $(wrote Gtk3_state_probe.py)" "1 1 1"
  check "... and none for the GTK 3 leader's instance-only identity" \
    "$(wrote gtk3_state_probe.py) $([ -e "$HOME/.local/share/applications/xwlbridge-gtk3_state_probe.py.desktop" ] && echo exists || echo absent)" \
    "0 absent"
  check "the GTK 3 probe's window is in the app of its WM_CLASS class" "$(desk gtkprobe app)" \
    xwlbridge-Gtk3_state_probe.py.desktop
  # a prepared top-level that never maps gets an (invisible) early entry, removed with its PNG when its client exits;
  # a window without WM_NORMAL_HINTS and _NET_WM_WINDOW_TYPE (a helper window) gets none
  LE=$HOME/.local/share/applications/xwlbridge-Latentprobe.desktop
  X latent Latentprobe 6 hints >"$OUT/latent.id" 2>&1 & LP=$!
  for i in $(seq 100); do [ -s "$OUT/latent.id" ] && break; sleep 0.05; done
  for i in $(seq 40); do [ -f "$LE" ] && break; sleep 0.05; done
  LPNG=$(sed -n 's/^Icon=//p' "$LE" 2>/dev/null | head -1)
  check "a prepared top-level that never maps gets its early entry within 2 s, with an icon" \
    "$([ -f "$LE" ] && [ -f "$LPNG" ] && echo yes)" yes
  wait $LP
  for i in $(seq 40); do [ ! -e "$LE" ] && break; sleep 0.05; done
  check "... gone within 2 s after its client exits, with its PNG" \
    "$([ ! -e "$LE" ] && [ -n "$LPNG" ] && [ ! -e "$LPNG" ] && echo yes)" yes
  X latent Latentbare 3 >"$OUT/latentbare.id" 2>&1; sleep 0.5
  check "a never-mapped window without hints or a window type gets no entry" \
    "$(wrote Latentbare) $([ -e "$HOME/.local/share/applications/xwlbridge-Latentbare.desktop" ] && echo exists || echo absent)" \
    "0 absent"
  # E11: _NET_WM_WINDOW_OPACITY shows on the desktop as on GNOME's own Xwayland (mutter's 8-bit value)
  X setopacity $L $((0x7fffffff)); sleep 1
  check "xlogo's _NET_WM_WINDOW_OPACITY 0x7fffffff: the desktop shows it at 127" "$(desk xlogo opacity)" 127
  check "... and the bridge told the extension 127/255" "$(grep -c "opacity 127/255" "$OUT/bridge.log")" 1
  N0=$(grep -c "opacity .*/255" "$OUT/bridge.log")
  X fade $L 0 $((0xffffffff)) 60 15; sleep 1
  N1=$(grep -c "opacity .*/255" "$OUT/bridge.log")
  check "a 60-step fade in one second: at most one update per frame (<= 60)" \
    "$([ $((N1 - N0)) -le 60 ] && echo yes)" yes
  check "... and the last value is exact (opaque, 255)" "$(desk xlogo opacity)" 255
  # xdg-shell v3 xdg_popup.reposition: a shown menu popup moved by its client moves in place (no new popup, no new
  # grab, no flicker), not hidden and shown again
  env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" menu popmenu 900 200 300 240 \
    >"$OUT/popmenu.ids" 2>&1 & MPID=$!; PIDS="$PIDS $MPID"
  sleep 2
  read -r PH PM <"$OUT/popmenu.ids"
  IFS=, read -r phx phy _ <<<"$(X geom $PH)"
  env -u WAYLAND_DISPLAY xdotool windowmove --sync $PM $((phx + 20)) $((phy + 30))
  env -u WAYLAND_DISPLAY xdotool windowmap --sync $PM; sleep 1.5
  popshows() { grep -c "showing $PM (override-redirect, popup_menu) as a popup of $PH" "$OUT/bridge.log"; }
  repositions() { grep -c "popup $PM moved to .* on $PH: repositioned in place" "$OUT/bridge.log"; }
  check "a menu popup is shown once (no reposition yet)" "$(popshows) $(repositions)" "1 0"
  env -u WAYLAND_DISPLAY xdotool windowmove --sync $PM $((phx + 40)) $((phy + 50)); sleep 1.5
  check "the client moves the shown menu: one xdg_popup.reposition" "$(repositions)" 1
  check "... and no new popup (the same one, no destroy/create)" "$(popshows)" 1
  check "... and no protocol error" "$(grep -c 'invalid window geometry' "$OUT/shell.log")" 0
  kill $MPID 2>/dev/null; wait $MPID 2>/dev/null
  for i in $(seq 30); do [ "$(desk popmenu title)" != popmenu ] && break; sleep 0.1; done; sleep 1
  # xdg-shell v6 xdg_toplevel `suspended`: while mutter hides the minimised window it holds the damage (the X client
  # keeps drawing) and commits nothing; the first configure without `suspended` copies the accumulated damage once
  # and its frame is the current content. Mutter suspends a hidden window after a few seconds (about 3 s), so the
  # client keeps changing its content for 10 s; the timeline is printed as the bridge's configure states arrive.
  env -u WAYLAND_DISPLAY python3 "$HERE/bridge_sync_x.py" solid solidprobe 400 300 160 120 204080 \
    >"$OUT/solid.id" 2>&1 & SPID=$!; PIDS="$PIDS $SPID"
  sleep 2
  SD=$(head -1 "$OUT/solid.id")
  commits() { grep -c -- "-showwindows: $SD committed a frame" "$OUT/bridge.log"; }
  shotarea() { local f=$1; rm -f "$f" "$f.done"
    printf 'shot %s %s %s %s %s\n' "$f" "$2" "$3" "$4" "$5" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"
    for i in $(seq 50); do [ -e "$f.done" ] && return 0; sleep 0.1; done; return 1; }
  check "the suspended probe is shown" "$(desk solidprobe title)" solidprobe
  sleep 1
  N0=$(commits); MARK=$(wc -l <"$OUT/bridge.log"); SUSSEC=none; NSUS=$N0
  echo minimize solidprobe >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; T0=$(date +%s%N)
  COLOURS="30a060 40b070 50c080 60d090 70e0a0 80f0b0 90a0c0 a0b0d0 b0c0e0 c0d0f0"
  for i in $(seq 20); do
    C=$(echo "$COLOURS" | cut -d' ' -f$((i % 10 + 1)))
    X fill $SD "$C"
    EL=$(( ($(date +%s%N) - T0) / 1000000 ))
    while [ "$(wc -l <"$OUT/bridge.log")" -gt "$MARK" ]; do
      MARK=$((MARK + 1))
      case "$(sed -n "${MARK}p" "$OUT/bridge.log")" in
        *"-showwindows: $SD configure states:"*) echo "timeline: ${EL} ms $(sed -n "${MARK}p" "$OUT/bridge.log")";;
      esac
    done
    if [ "$SUSSEC" = none ] && grep -q -- "-showwindows: $SD suspended: its damage is held" "$OUT/bridge.log"; then
      SUSSEC=$EL; NSUS=$(commits)
      echo "suspended: state 9 seen ${SUSSEC} ms after the minimise (frames before: $N0, at the suspend: $NSUS)"
    fi
    LAST=$C
    sleep 0.5
  done
  check "the desktop reports the hidden window suspended within 10 s" "$([ "$SUSSEC" != none ] && echo yes)" yes
  NDUR=$(commits)
  echo "while suspended: ${NDUR} frames committed (at the suspend: ${NSUS})"
  check "no frame is committed while suspended" "$((NDUR - NSUS))" 0
  echo unminimize solidprobe >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"
  for i in $(seq 60); do grep -q -- "-showwindows: $SD suspended: .* damage events held" "$OUT/bridge.log" && break; sleep 0.1; done
  HELD=$(sed -n "s/.*-showwindows: $SD suspended: \([0-9][0-9]*\) damage events held.*/\1/p" "$OUT/bridge.log" | tail -1)
  echo "on restore: ${HELD:-0} damage events held while suspended"
  check "the damage that came while suspended was held (count > 0)" "$([ "${HELD:-0}" -gt 0 ] && echo yes)" yes
  for i in $(seq 50); do [ "$(commits)" -gt "$NDUR" ] && break; sleep 0.1; done
  NAFTER=$(commits)
  echo "on restore: $((NAFTER - NDUR)) frame(s) committed"
  check "the first configure without suspended copies the damage once, in one frame" "$((NAFTER - NDUR))" 1
  for i in $(seq 50); do [ "$(desk solidprobe minimized)" = False ] && break; sleep 0.1; done; sleep 1.5
  IFS=, read -r sx sy sw sh <<<"$(desk solidprobe x y w h)"
  shotarea "$OUT/solid.png" "$sx" "$sy" "$sw" "$sh"
  PX=$(python3 "$HERE/png_pixel.py" "$OUT/solid.png" $((sw / 2)) $((sh / 2)) 2>&1)
  check "the restored picture is the current content (${LAST})" "$PX" "$LAST"
  # V5m: input reaches clients through the headless session's EIS socket (ct_input.py), and a drag
  # from 3 px outside a framed window's left edge is inside the resize zone there (12 px deep on the
  # left, as in GNOME's own frame of an X window).  The bridge's framed X window must start a resize
  # there, like a native GTK 4 window next to it.
  CT_MISSING=
  python3 -c 'import gi; gi.require_version("Gtk", "4.0"); from gi.repository import Gtk' \
    >/dev/null 2>&1 || CT_MISSING="GTK 4 (gi Gtk 4.0)"
  python3 -c 'import ctypes; ctypes.CDLL("libei.so.1")' >/dev/null 2>&1 \
    || CT_MISSING="${CT_MISSING:+$CT_MISSING and }libei.so.1"
  python3 -c 'import ctypes.util; ctypes.CDLL(ctypes.util.find_library("X11") or "libX11.so.6")' \
    >/dev/null 2>&1 || CT_MISSING="${CT_MISSING:+$CT_MISSING and }libX11"
  if [ -n "$CT_MISSING" ]; then
    skipcheck "the bridge window starts a resize from 3 px outside its visible frame (V5m): $CT_MISSING is missing"
    skipcheck "the native GTK 4 window's resize at the same distance: $CT_MISSING is missing"
  else
    env -u DISPLAY GDK_BACKEND=wayland python3 "$HERE/ct_clients.py" gtk4 "$OUT/ctgtk.jsonl" ctgtk \
      >"$OUT/ctgtk.log" 2>&1 & CPID=$!; PIDS="$PIDS $CPID"
    for i in $(seq 100); do [ "$(desk ctgtk title)" = ctgtk ] && break; sleep 0.1; done
    for i in $(seq 100); do grep -q '"kind": "mapped"' "$OUT/ctgtk.jsonl" && break; sleep 0.1; done
    sleep 1
    cmd move xlogo 160 220; cmd raise xlogo
    for i in $(seq 20); do
      echo "move ctgtk 620 220" >"$OUT/cmd.tmp"; mv "$OUT/cmd.tmp" "$OUT/cmd"; sleep 0.5
      [ "$(desk ctgtk x y)" = 620,220 ] && break
    done
    sleep 1
    # the state suite leaves a maximised GTK 3 probe on top of the desktop: it would take the
    # clicks meant for the two windows below (its pointer log showed 0x2800008 at both points)
    cmd minimize gtkprobe
    margin() { local title=$1 fx fy fw fh dx dy nw nh
      cmd raise "$title"
      IFS=, read -r fx fy fw fh <<<"$(desk "$title" x y w h)"
      python3 "$HERE/ct_input.py" drag $((fx - 3)) $((fy + fh / 2)) $((fx - 43)) $((fy + fh / 2)) \
        >>"$OUT/ctinput.log" 2>&1
      sleep 1
      IFS=, read -r dx dy nw nh <<<"$(desk "$title" x y w h)"
      echo "$((dx - fx)),$((nw - fw))"
    }
    check "a drag from 3 px outside the bridge window's visible frame starts a resize (V5m)" "$(margin xlogo)" "-40,40"
    check "... as a drag from 3 px outside a native GTK 4 window does at the same distance" "$(margin ctgtk)" "-40,40"
    # a program's raise and lower of its window that the pointer came into while it was in front: the bridge's own
    # raise of it changed nothing in X, and the program's next one was taken for it (two windows of one client)
    read -r TA TB <<<"$(head -1 "$OUT/xftwo.id")"
    into() { local x y w h; cmd raise xftwoa; IFS=, read -r x y w h <<<"$(desk xftwoa x y w h)"
      python3 "$HERE/ct_input.py" move 1270 710 sleep 200 move $((x + w / 2)) $((y + h / 2)) sleep 200 >>"$OUT/ctinput.log" 2>&1; }
    twos() { X order "$OUT/desk.jsonl" xftwoa xftwob; }
    into; cmd raise xftwob; X raise $TA; sleep 1
    check "a program raises its window after the pointer came into it in front: the desktop raises it" "$(twos)" "xftwob xftwoa"
    into; X lower $TA; sleep 1
    check "... and lowers it: the desktop lowers it" "$(twos)" "xftwoa xftwob"
    # (the pointer and the focus off the place where the next windows open)
    python3 "$HERE/ct_input.py" move 1270 710 sleep 200 >>"$OUT/ctinput.log" 2>&1; cmd raise ctgtk
  fi
  # E10 (maximize-axes): a pre-map one-axis maximise, runtime ADD/REMOVE/TOGGLE per axis, and GNOME's half
  # tile, each compared with GNOME's own Xwayland (R) on the same headless desktop
  R_() { DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$HERE/bridge_sync_x.py" "$@"; }
  maxstate() { X netstate "$1" | tr ' ' '\n' | grep MAXIMIZED | tr '\n' ' ' | sed 's/ $//'; }
  waitid() { local i id; for i in $(seq 100); do id=$(head -1 "$1" 2>/dev/null); [ -n "${id:-}" ] && { echo "$id"; return; }; sleep 0.1; done; }
  e10pair() { # $1 label, $2 B title, $3 R title, $4 B id, $5 R id
    check "E10 $1: _NET_WM_STATE on B and R" "$(maxstate "$4")" "$(DISPLAY=$RX XAUTHORITY=$RXAUTH maxstate "$5")"
    check "E10 $1: X geometry on B and R" "$(X geom "$4" | tr x ,)" "$(R_ geom "$5" | tr x ,)"
    check "E10 $1: desktop frame and axes on B and R" "$(desk "$2" x y w h mh mv)" "$(desk "$3" x y w h mh mv)"
  }
  X place e10vB 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT nodeco >"$OUT/e10vB.id" 2>&1 & PIDS="$PIDS $!"
  R_ place e10vR 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT nodeco >"$OUT/e10vR.id" 2>&1 & PIDS="$PIDS $!"
  X place e10hB 80 80 220 140 _NET_WM_STATE_MAXIMIZED_HORZ nodeco >"$OUT/e10hB.id" 2>&1 & PIDS="$PIDS $!"
  R_ place e10hR 80 80 220 140 _NET_WM_STATE_MAXIMIZED_HORZ nodeco >"$OUT/e10hR.id" 2>&1 & PIDS="$PIDS $!"
  X place e10bB 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ nodeco >"$OUT/e10bB.id" 2>&1 & PIDS="$PIDS $!"
  R_ place e10bR 80 80 220 140 _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ nodeco >"$OUT/e10bR.id" 2>&1 & PIDS="$PIDS $!"
  sleep 3
  e10pair "pre-map VERT" e10vB e10vR "$(waitid "$OUT/e10vB.id")" "$(waitid "$OUT/e10vR.id")"
  e10pair "pre-map HORZ" e10hB e10hR "$(waitid "$OUT/e10hB.id")" "$(waitid "$OUT/e10hR.id")"
  e10pair "pre-map BOTH" e10bB e10bR "$(waitid "$OUT/e10bB.id")" "$(waitid "$OUT/e10bR.id")"
  X place e10nB 80 80 220 140 nodeco >"$OUT/e10nB.id" 2>&1 & PIDS="$PIDS $!"
  R_ place e10nR 80 80 220 140 nodeco >"$OUT/e10nR.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2
  NB=$(waitid "$OUT/e10nB.id"); NR=$(waitid "$OUT/e10nR.id")
  e10step() { # $1 label, $2 action, $3 atoms...
    local label=$1 action=$2; shift 2
    X state "$NB" "$action" "$@"; R_ state "$NR" "$action" "$@"; sleep 1
    e10pair "runtime $label" e10nB e10nR "$NB" "$NR"
  }
  e10step "ADD VERT" 1 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "REMOVE VERT" 0 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "ADD HORZ" 1 _NET_WM_STATE_MAXIMIZED_HORZ
  e10step "REMOVE HORZ" 0 _NET_WM_STATE_MAXIMIZED_HORZ
  e10step "TOGGLE VERT (normal)" 2 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "TOGGLE HORZ (VERT on)" 2 _NET_WM_STATE_MAXIMIZED_HORZ
  e10step "REMOVE VERT (both on)" 0 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "ADD VERT (HORZ on)" 1 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "TOGGLE VERT (both on)" 2 _NET_WM_STATE_MAXIMIZED_VERT
  e10step "REMOVE HORZ (VERT on)" 0 _NET_WM_STATE_MAXIMIZED_HORZ
  e10step "ADD both" 1 _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ
  e10step "REMOVE HORZ (both on)" 0 _NET_WM_STATE_MAXIMIZED_HORZ
  cmd halftile e10nB; sleep 0.4; cmd halftile e10nR; sleep 1
  e10pair "half tile left" e10nB e10nR "$NB" "$NR"
  check "E10 half tile left: MAXIMIZED_VERT on both" "$(maxstate "$NB") $(DISPLAY=$RX XAUTHORITY=$RXAUTH maxstate "$NR")" \
    "_NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_VERT"
  cmd unmax e10nB; sleep 0.4; cmd unmax e10nR; sleep 1
  e10pair "untile" e10nB e10nR "$NB" "$NR"
  # V36: the bridge's clean exit removes the early entries no window was shown for (a killed bridge's go at its
  # next start). The last check of this mode: it stops the bridge.
  SE=$HOME/.local/share/applications/xwlbridge-Latentstop.desktop
  X latent Latentstop 0 hints >"$OUT/latentstop.id" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 100); do [ -f "$SE" ] && break; sleep 0.05; done
  SPNG=$(sed -n 's/^Icon=//p' "$SE" 2>/dev/null | head -1)
  # the bridge writes the entry before its list file: wait for the list too (bounded, 10 s at most) before
  # stopping it, saying what it waited for
  SLIST=$(ls "$HOME/.local/share/xwlbridge/"early-entries.* 2>/dev/null | head -1)
  echo "V36: waiting up to 10 s for the early entry's list file (early-entries.*) to name xwlbridge-Latentstop.desktop"
  TLIST=$(date +%s%N)
  while [ $(( ($(date +%s%N) - TLIST) / 1000000 )) -lt 10000 ]; do
    # the list is rewritten atomically per owner: end only when it exists AND names this entry, so a list
    # kept for another entry cannot end the wait before Latentstop is recorded
    NAMED=$(grep -lF "xwlbridge-Latentstop.desktop" "$HOME/.local/share/xwlbridge/"early-entries.* 2>/dev/null | head -1)
    [ -n "$NAMED" ] && { SLIST=$NAMED; break; }
    [ -z "$SLIST" ] && SLIST=$(ls "$HOME/.local/share/xwlbridge/"early-entries.* 2>/dev/null | head -1)
    sleep 0.05
  done
  echo "V36: the early entry's list file after $(( ($(date +%s%N) - TLIST) / 1000000 )) ms: [${SLIST:-none}] (names the entry: $([ -n "$SLIST" ] && grep -qF "xwlbridge-Latentstop.desktop" "$SLIST" 2>/dev/null && echo yes || echo no))"
  kill -TERM $BPID; for i in $(seq 150); do kill -0 $BPID 2>/dev/null || break; sleep 0.1; done
  check "the bridge's clean exit removes an early entry no window was shown for, its PNG and its list" \
    "$([ -n "$SLIST" ] && [ -n "$SPNG" ] && [ ! -e "$SE" ] && [ ! -e "$SPNG" ] && [ ! -e "$SLIST" ] && echo yes)" yes
  check "... and keeps the entries that shown windows used" "$([ -f "$TE" ] && [ -f "$IE" ] && echo yes)" yes
elif [ "$MODE" = nofit ]; then
  # the X screen (Xvfb, 1280x720) does not hold the two monitors: no geometry sync (positions keep the 0.1.2
  # behaviour), but window state needs no coordinates and still follows the desktop both ways
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  check "the second monitor came: the layout does not fit" "$(grep -c 'lies outside the 1280x720 X screen' "$OUT/bridge.log")" 1
  check "_NET_SUPPORTED: activation, keep-above, attention" \
    "$(supported -e _NET_ACTIVE_WINDOW -e _NET_WM_STATE_ABOVE -e _NET_WM_STATE_DEMANDS_ATTENTION)" 3
  check "_NET_SUPPORTED: no work area (geometry is off)" "$(supported -e _NET_WORKAREA -e _GTK_WORKAREAS_D0)" 0
  check "... and none on the root" "$(X rootcard _NET_WORKAREA _GTK_WORKAREAS_D0 _GTK_WORKAREAS_D1)" "none none none"
  check "... but the desktop's workspaces are" \
    "$(supported -e _NET_NUMBER_OF_DESKTOPS -e _NET_DESKTOP_NAMES) $(X rootcard _NET_NUMBER_OF_DESKTOPS | grep -cx '[1-9]')" "2 1"
  D0=$(dpos xlogo); X animate $L 300 200 0 0 10; sleep 1
  check "geometry off: a self-move stays in X (0.1.2)" "$(dpos xlogo) $(xpos $L)" "$D0 300,200"
  # a window that takes the keyboard (xeyes takes none) over xlogo on the desktop: mutter flags attention only on a
  # covered window without the keyboard
  X place keys 500 300 200 100 >"$OUT/keys.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; K=$(head -1 "$OUT/keys.id")
  X0=$(xpos $K); cmd move keys $(dpos xlogo | tr , ' ')
  cmd raise keys
  check "geometry off: a desktop move does not reach X (0.1.2)" "$(dpos keys) $(xpos $K)" "$(dpos xlogo) $X0"
  check "the desktop's keyboard on keys: _NET_ACTIVE_WINDOW" "$(X rootwin _NET_ACTIVE_WINDOW)" "$K"
  X urgent $L; sleep 1
  check "an urgency hint: xlogo demands attention" "$(desk xlogo attention)" True
  cmd raise xlogo
  check "the desktop's keyboard on xlogo: _NET_ACTIVE_WINDOW follows" "$(X rootwin _NET_ACTIVE_WINDOW)" "$L"
  X attention $K; sleep 1
  check "_NET_WM_STATE_DEMANDS_ATTENTION: keys demands attention" "$(desk keys attention)" True
  check "... and it is in keys' _NET_WM_STATE" "$(has_state $K _NET_WM_STATE_DEMANDS_ATTENTION)" 1
  cmd raise keys
  check "the desktop's keyboard on keys: the attention atom goes" "$(has_state $K _NET_WM_STATE_DEMANDS_ATTENTION)" 0
  # xeyes says it takes no keyboard input: raised, it gives the keyboard back at once, as on GNOME's own Xwayland (E14)
  cmd raise xeyes
  check "xeyes takes no keyboard: raised by the desktop, the keyboard is on keys as before" \
    "$(X order "$OUT/desk.jsonl" keys xeyes) $(desk keys focus) $(X rootwin _NET_ACTIVE_WINDOW)" "keys xeyes True $K"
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
  # A2: _NET_ACTIVE_WINDOW stays: xdg_activation carries activation without the extension
  check "extension away: _NET_SUPPORTED: no ABOVE (0.1.2's), _NET_ACTIVE_WINDOW kept (xdg_activation)" \
    "$(supported -e _NET_WM_STATE_ABOVE) $(supported -e _NET_ACTIVE_WINDOW)" "0 1"
  check "extension away: _NET_ACTIVE_WINDOW still published (xdg_activation)" \
    "$([ "$(X rootwin _NET_ACTIVE_WINDOW)" != none ] && echo yes)" yes
  # a window that opens while the extension is away (the lock screen); with geometry off, no resync asks for the
  # desktop's state when it comes back: window state asks for it itself
  X place away 600 440 200 100 >"$OUT/away.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; AW=$(head -1 "$OUT/away.id")
  ext EnableExtension; sleep 2
  check "extension back: _NET_SUPPORTED again" "$(supported -e _NET_ACTIVE_WINDOW -e _NET_WM_STATE_ABOVE)" 2
  check "extension back: above kept" "$(desk xeyes above)" True
  check "extension back: still no work area" "$(X rootcard _NET_WORKAREA _GTK_WORKAREAS_D0)" "none none"
  cmd above away
  check "the user's first Always on Top on a window that opened while it was away: in its _NET_WM_STATE" \
    "$(desk away above) $(has_state $AW _NET_WM_STATE_ABOVE)" "True 1"
  check "geometry off throughout: no MoveResize" "$(sends)" 0
  env -u WAYLAND_DISPLAY python3 "$HERE/monitors.py" 1 >>"$OUT/run_monitors.log" 2>&1; sleep 2
  # one rectangle a workspace, the same as GNOME's: the monitor less the top bar
  N=$(X rootcard _NET_NUMBER_OF_DESKTOPS); D0=$(X rootcard _GTK_WORKAREAS_D0)
  check "the second monitor goes: the work areas are back, one for each workspace, on the X screen" \
    "$(supported -e _NET_WORKAREA -e _GTK_WORKAREAS_D0) $(X rootcard _NET_WORKAREA) $(echo "$D0" | grep -cE '^0,[1-9][0-9]*,1280,[1-6][0-9]{2}$')" \
    "2 $(for i in $(seq "$N"); do echo "$D0"; done | paste -sd,) 1"
elif [ "$MODE" = primary ]; then
  check "the bridge found the extension" "$(grep -c 'window sync with the desktop: extension version' "$OUT/bridge.log")" 1
  # X's primary as X shows it: RandR's primary output on Xvnc, whose outputs move. An engine with a single
  # output (Xvfb) cannot move it, so there the primary RandR 1.5 monitor (the one the bridge names) is read.
  XPRIMARY=output; [ "$ENGINE" = xvfb ] && XPRIMARY=monitor
  xprimary() { env -u WAYLAND_DISPLAY python3 "$HERE/primary_x.py" "$XPRIMARY"; }
  deskprimary() { env -u WAYLAND_DISPLAY -u DISPLAY python3 "$HERE/primary_flip.py" "$@"; }
  # Make INDEX the desktop's primary, then wait up to 3 s for X's primary to be at its rectangle (and print how
  # long that took): the fix's whole point is that the first such change is followed too.
  flip() {
    local idx=$1 rect t0 now ms
    t0=$(date +%s%N)
    if ! rect=$(deskprimary "$idx"); then
      check "the desktop makes monitor $idx primary" "the flip failed" "a primary logical monitor"
      return
    fi
    while :; do
      now=$(date +%s%N); ms=$(( (now - t0) / 1000000 ))
      [ "$(xprimary)" = "$rect" ] && break
      [ "$ms" -ge 3000 ] && break
      sleep 0.02
    done
    check "the desktop makes monitor $idx primary: X's primary is its output (${ms} ms)"       "$(xprimary), $([ "$ms" -lt 3000 ] && echo followed || echo not followed)" \
      "$rect, followed"
  }
  read -r P0 R0 <<<"$(deskprimary current)"
  check "the desktop starts with monitor 0 primary at $R0" "$P0" 0
  flip 1
  flip 0
  flip 1
  if [ "$XPRIMARY" = output ]; then
    # a user's own choice stays (xrandr --primary), as it is no change of the desktop's; the next one moves it again
    sleep 2
    own=$(env -u WAYLAND_DISPLAY xrandr | awk '/ connected/ && !/ primary/ {print $1; exit}')
    env -u WAYLAND_DISPLAY xrandr --output "$own" --primary; sleep 0.2; chosen=$(xprimary); sleep 4
    check "a client makes $own X's primary: it stays for 4 s" "$chosen $(xprimary)" "$R0 $R0"
    flip 0
    flip 1
  fi
else
  check "extension=off: no sync" "$(grep -c 'window sync with the desktop is off' "$OUT/bridge.log")" 1
  check "extension=off: USPosition is not applied (0.1.2)" "$([ "$(dpos xlogo)" != "$(fr 50 100)" ] && echo yes)" yes
  D0=$(dpos xlogo); X animate $L 300 200 0 0 10; sleep 1
  check "extension=off: a self-move stays in X (0.1.2)" "$(dpos xlogo) $(xpos $L)" "$D0 300,200"
  X0=$(xpos $E); cmd move xeyes 600 400
  check "extension=off: a desktop move does not reach X (0.1.2)" "$(xpos $E)" "$X0"
  check "extension=off: no MoveResize" "$(sends)" 0
  # the desktop's focus needs no extension: xdg_toplevel's activated state
  check "extension=off: _NET_SUPPORTED has _NET_WM_STATE_FOCUSED" "$(supported -e _NET_WM_STATE_FOCUSED)" 1
  cmd raise xlogo
  check "extension=off: the desktop focuses xlogo: FOCUSED on xlogo only" "$(focused)" "1 0"
  cmd raise xeyes
  check "extension=off: FOCUSED moves to xeyes" "$(focused)" "0 1"
  # A2: without the extension an activation goes through xdg_activation: one token, used once (mutter decides)
  X activate $L; sleep 1
  check "extension=off: _NET_ACTIVE_WINDOW asks xdg_activation for a token, used once" \
    "$(grep -c 'asked xdg_activation for a token' "$OUT/bridge.log") $(grep -c 'xdg_activation token used' "$OUT/bridge.log")" "1 1"
  check "extension=off: _NET_SUPPORTED has _NET_ACTIVE_WINDOW (xdg_activation)" "$(supported -e _NET_ACTIVE_WINDOW)" 1
  check "extension=off: no Wayland protocol error" "$(grep -ciE 'protocol error' "$OUT/bridge.log")" 0
  X above $E; sleep 1
  check "extension=off: ABOVE is not carried out, so not in the property" "$(has_state $E _NET_WM_STATE_ABOVE)" 0
  # the property is the bridge's from the map on, also without the extension, and a pre-map maximise is carried
  # out by the compositor alone (xdg-shell)
  X premap premap _NET_WM_STATE_MAXIMIZED_VERT _NET_WM_STATE_MAXIMIZED_HORZ _NET_WM_STATE_SHADED \
    >"$OUT/premap.id" 2>&1 & PIDS="$PIDS $!"
  sleep 2; P=$(head -1 "$OUT/premap.id")
  M=$(has_state $P _NET_WM_STATE_MAXIMIZED_VERT)$(has_state $P _NET_WM_STATE_MAXIMIZED_HORZ)
  check "extension=off: pre-map MAXIMIZED_*: opens maximised, and says so; SHADED dropped" \
    "$(first premap max) $(desk01 premap max) $M$(has_state $P _NET_WM_STATE_SHADED)" "True 1 110"
  # ICCCM WM_STATE needs no extension either: the bridge is the display's window manager
  check "extension=off: WM_STATE Normal on shown windows" "$(X wmstate $L) $(X wmstate $P)" "Normal Normal"
  unmaxnow "extension=off: "
  fullmax "extension=off: "
  bordered "extension=off: "
  fullsoon "extension=off: "
  X withdraw $P; sleep 1
  check "extension=off: withdrawn: WM_STATE Withdrawn" "$(X wmstate $P)" Withdrawn
fi
echo "run_bridge_sync.sh ($MODE): $PASS passed, $FAIL failed${SKIPPED:+, $SKIPPED skipped}"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; tail -40 "$OUT/bridge.log"; }
[ $FAIL -eq 0 ]
