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
#   - an override-redirect menu of a window with no counter (v_popupframe), 12 times (map, 300 ms later destroy, 300 ms
#     later the next, each 1.4 ms later in the compositor's 60 Hz refresh than the one before): `menu` inside the
#     window (the bridge's xdg_popup) and `ortop` clear of it (its override-redirect toplevel): each first frame after
#     its map, their median, mean and maximum;
#   - v_frozenmap (KBD=1 only): what the desktop and the client see of a window that maps over another one and shows
#     nothing for a while: odd at map and even 2000 ms later (`fz`, undecorated `fzn`, maximised `fzmax`, fullscreen
#     `fzfull`), even after 20 ms (`fzq`) or 40 ms (`fz40`), without a counter and drawn after 1000 ms (`sl`,
#     undecorated `sln`) or at once (`nm`, `nmn`), a GTK 3 window whose first draw takes 1000 ms (`g3`, with GTK's
#     title bar `g3c`), 100 ms (`g3m`) or nothing (`g3q`); during the freeze a click on the frozen window's place
#     (`fzclick`, `fznclick`) or on the other window (`fzback`), the overview (`fzover`), or the window's own request
#     to be fullscreen (`fzlate`; `fzlclick` with a click on the other window; `fzlend`, which leaves it again before
#     the thaw): focus, FocusIn/FocusOut, _NET_ACTIVE_WINDOW, stacking, alt-tab, dash, the map effect, who gets the
#     keys and clicks, FRAME_DRAWN, the content on the stage, and a screenshot during the freeze and after it
#     (frame_sync_report.py's fmap). The run exits non-zero when mutter painted its black fullscreen background behind
#     one of B's windows;
#   - a drag whose requests are never answered: when the next resize comes after the first request, the requests
#     until a counter write 1300 ms after it, and the first request after that write;
#   - with python3-gi's Gtk 3.0: a GTK 3 window's counter values (an alarm on each of its counters) around its map
#     and one drag (gtk3_sync_probe.py), its draws and their GDK state, and which frame B commits first;
#   - timer-driven gtk-like frames 150-167 ms apart (typing, a clock; sync_probe.py --frame-every), on R and on B:
#     FRAME_DRAWN per frame, and when each frame's content first reaches the stage (`spaced`);
#   - a real GTK 3 animation (a tick callback that redraws every frame; gtk3_anim_probe.py), as a counter and on the
#     stage (`gtk3anim`), and the same with a redraw every 150-167 ms (`gtk3spaced`).
# A probe extension trace of the stage (Gio, OUT/trace.jsonl: one [us, 'paint'] line per stage paint, one
# [us, 'damaged', title, x11] line per content commit the desktop applies, [us, 'drawn', title, x11, width, black]
# after a paint that had another buffer width or black fullscreen background of a window than the one before, and
# [us, 'presented'] per presented frame) and of each window's state (desk.json's `state` rows: mapped, the window
# actor's visible and opacity, focus, frame rect, transient parent and the actor's children) is what the `frame on
# the stage` rows read; TRACE=0 runs without the trace handlers (trace.jsonl is not written and the trace rows are
# null).
# B's -verbose log is checked as well: no content commit of a sync window ("committed a sync frame") between one of
# its requests and its answer, except at the 1 s timeout; the run exits non-zero on such a commit. TARGETS="R" runs R
# alone (no bridge needed: give any path as $1), TARGETS="B" the bridge alone; ONLY=case,... runs those cases;
# KBD=1 puts a keyboard (and pointer) on the desktop's seat before any probe maps (ct_input.py --serve: otherwise the
# seat has none until the first ct_input.py gesture, so no window gets the keyboard at its map); ANIM=1 turns the
# shell's animations on, which it leaves off without a GPU (the map effect). Give the container a tmpfs for OUT (the
# default is under /tmp: --tmpfs /tmp:rw,exec,size=2g,mode=1777): the probe extension replaces OUT/desk.json every
# 20 ms on the shell's main loop, each with an fsync, and a busy disk then stops the whole desktop for up to seconds.
# Run it in a container or VM with gnome-shell, the engine, python3-xlib and libei, never inside your own desktop session (it
# refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_frame_sync.sh /xwlbridge xvnc
#
# Pacing: this headless shell presents each frame at its paint (a virtual monitor, no vblank), so R answers a
# gtk-like frame's even value with FRAME_DRAWN at once (about 0.7 ms) and an animation on R is unpaced, while B's
# FRAME_DRAWN waits for the compositor's next refresh-paced paint (one refresh interval): docs/no-split.md.
# VMODE is the headless desktop's monitor mode, any mutter mode WxH[@HZ] (gnome-shell's --virtual-monitor; default
# 1280x720, mutter's 60 Hz; 1280x720@30 is a 30 Hz monitor). SCALE is the desktop's scale (default 1): another SCALE
# sets the monitor's scale through org.gnome.Mutter.DisplayConfig before the bridge starts (ApplyMonitorsConfig, as the retile suite does)
# and aborts the run when the desktop does not report it back; with the default VMODE it is 2560x1440, so the desktop
# keeps its 1280x720 logical size. The probes' sizes are X px, and each shot is the whole stage (its PNG is at the
# monitor's scale); oddclick's click positions are laid out for scale 1.
# TRACE (default 1) is the probe extension's stage trace (see above); TRACE=0 measures without it.
# OUT=dir keeps the logs (each probe's JSON, desk.json, trace.jsonl, bridge.log). fsdrag.sh LOG reads the drag rows of
# the table a run printed, and fs_vs_base.sh BASE_LOG FIX_LOG applies the tasks' rule ("no more drag cases over 5 ms
# than the same-session base") to two runs.
# Exit status: 0 when every case ran, B's log has no commit inside a request, and mutter painted no black fullscreen
# background behind a window of B in the v_frozenmap cases. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_frame_sync.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
TARGETS=${TARGETS:-R B}; VMODE=${VMODE:-1280x720}; SCALE=${SCALE:-1}; TRACE=${TRACE:-1}; ANIM=${ANIM:-0}
case $SCALE in ''|*[!0-9.]*|0|0.|.) echo "run_frame_sync.sh: SCALE must be a positive number, not $SCALE" >&2; exit 2 ;; esac
case $VMODE in *[!0-9x@.]*|''|x*|*x) echo "run_frame_sync.sh: VMODE must be WxH[@HZ], not $VMODE" >&2; exit 2 ;; esac
case $ENGINE in xvnc) ENGBIN=Xvnc ;; xvfb) ENGBIN=Xvfb ;; xwayland) ENGBIN=Xwayland ;; *) echo "run_frame_sync.sh: unknown engine $ENGINE" >&2; exit 2 ;; esac
# SCALE != 1 with the default VMODE: a 2560x1440 monitor, so the desktop keeps 1280x720 logical
case $SCALE in 1|1.0|1.00|1.000) ;; *) [ "$VMODE" = 1280x720 ] && VMODE=2560x1440 ;; esac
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
# the bridge's desktop partner (the service its -showwindows moves and resizes its windows through): a silently
# missing copy would measure something else than the header claims, so refuse to run without it
[ -f "$HERE/../xwlbridge-windows@xwlbridge/extension.js" ] || { echo "run_frame_sync.sh: no xwlbridge-windows@xwlbridge/extension.js beside this script's repo dir: the run would have no bridge chrome" >&2; exit 2; }
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "frame-sync probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
const TRACE = $([[ "$TRACE" = 0 ]] && echo false || echo true);
const ANIM = $([[ "$ANIM" = 0 ]] && echo false || echo true);
const bufferWidth = actor => actor.get_texture()?.get_texture()?.get_width() ?? null;
export default class Probe extends Extension {
    enable() {
        this._log = [];
        if (ANIM) {
            // the shell turns its animations off without a GPU, and while a remote desktop session (ct_input.py) is
            // open: the map effect of a real desktop needs both overruled
            global.force_animations = true;
            const st = St.Settings.get();
            for (let i = 0; i < 3 && !st.enable_animations; i++) st.uninhibit_animations();
        }
        // v_frozenmap: what the desktop shows of its windows (focus, stacking from the bottom, alt-tab's list, the
        // running apps of the dash, the overview's windows while it is open), logged as it changes
        this._world = () => {
            const name = w => w ? (w.get_title() ?? '') + (x11(w) ? '/R' : '/B') : null;
            const ws = global.get_window_actors().map(a => a.meta_window).filter(w => w);
            const v = {focus: name(global.display.focus_window),
                stack: global.display.sort_windows_by_stacking(ws).map(name),
                tab: global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null).map(name),
                apps: Shell.AppSystem.get_default().get_running().map(a => a.get_windows().map(name)).flat()};
            if (this._keepOverview) {
                try {
                    v.overview = Main.overview._overview.controls._workspacesDisplay._workspacesViews
                        .flatMap(x => x._workspaces ?? []).flatMap(x => x._windows ?? []).map(p => name(p.metaWindow));
                } catch (e) { v.overview = String(e); }
            }
            const s = JSON.stringify(v);
            if (s !== this._worldSeen) {
                this._worldSeen = s;
                this._log.push({t: GLib.get_monotonic_time(), ev: 'world', title: null, x11: null, ...v});
            }
        };
        global.display.connectObject('notify::focus-window', () => { try { this._world(); } catch (e) {} }, this);
        // the stage trace: one line per stage paint, per content commit the desktop applies ('damaged') and per
        // presented frame, appended to trace.jsonl (not desk.json, which is rewritten every 20 ms: the trace grows)
        this._trace = [];
        if (TRACE) {
            this._traceOut = Gio.File.new_for_path('$OUT/trace.jsonl').append_to(Gio.FileCreateFlags.NONE, null);
            this._paintId = global.stage.connect('after-paint', () => { try {
                this._trace.push([GLib.get_monotonic_time(), 'paint']);
                // what this paint had of each window, when it changed: the width of its own buffer (1 is the
                // bridge's invisible first commit, null none) and mutter's black background behind a fullscreen
                // Wayland window with no opaque content (a second child of its actor)
                this._drawn = this._drawn || new Map();
                global.get_window_actors().forEach(a => { const w = a.meta_window; if (!w) return;
                    const v = [bufferWidth(a), a.visible && !x11(w) && a.get_n_children() > 1];
                    if (this._drawn.get(a) !== v.join()) { this._drawn.set(a, v.join());
                        this._trace.push([GLib.get_monotonic_time(), 'drawn', w.get_title(), x11(w), ...v]); } });
                if (ANIM) {
                    // the map effect: each painted scale and opacity of a window's actor
                    this._fx = this._fx || new Map();
                    global.get_window_actors().forEach(a => { const w = a.meta_window; if (!w || !a.visible) return;
                        const v = [+a.scale_x.toFixed(3), +a.scale_y.toFixed(3), a.opacity];
                        const k = v.join();
                        if (this._fx.get(a) !== k) { this._fx.set(a, k);
                            this._trace.push([GLib.get_monotonic_time(), 'fx', w.get_title(), x11(w), ...v]); } });
                } } catch (e) {} });
            this._presId = global.stage.connect('presented', () => { try {
                this._trace.push([GLib.get_monotonic_time(), 'presented']); } catch (e) {} });
        }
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
                title: mw.get_title(), x11: x11(mw), frame: [r.x, r.y, r.width, r.height], w: r.width, h: r.height,
                type: mw.get_window_type(), all: all()}); });
            mw.connect('shown', () => { const r = mw.get_frame_rect(); this._log.push({t: GLib.get_monotonic_time(), ev: 'shown',
                title: mw.get_title(), x11: x11(mw), frame: [r.x, r.y, r.width, r.height], all: all()}); });
            this._log.push({t: GLib.get_monotonic_time(), ev: 'actor', title: mw.get_title(), x11: x11(mw)});
            if (TRACE) {
                // every content commit applied to the window (any of its surfaces)
                actor.connect('damaged', () => { try {
                    this._trace.push([GLib.get_monotonic_time(), 'damaged', mw.get_title(), x11(mw)]); } catch (e) {} });
            }
            mw.connect('size-changed', () => { const r = mw.get_frame_rect();
                this._log.push({t: GLib.get_monotonic_time(), ev: 'size', title: mw.get_title(), x11: x11(mw),
                    w: r.width, h: r.height, type: mw.get_window_type()}); });
        };
        global.get_window_actors().forEach(hook);
        this._added = global.window_group.connect('child-added', (g, a) => hook(a));
        // an override-redirect X window's actor is in the top window group (mutter's compositor.c)
        this._added_top = global.top_window_group.connect('child-added', (g, a) => hook(a));
        this._started = !Main.layoutManager._startingUp;
        if (!this._started)
            Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 20, () => {
            if (this._started && Main.overview.visible && !Main.overview.animationInProgress && !this._keepOverview)
                Main.overview.hide();
            try { this._world(); } catch (e) { log('probe: world ' + e); }
            const wins = global.get_window_actors().map(a => a.meta_window).map(w => {
                const r = w.get_frame_rect();
                return {title: w.get_title(), x11: x11(w), frame: [r.x, r.y, r.width, r.height]};
            });
            // v_frozendialog: each window's (mapped, actor visible, opacity, focus, frame, transient parent, the
            // actor's children's [class, x, y, w, h, reactive]) as it changes
            this._seen = this._seen || new Map();
            global.get_window_actors().forEach(a => { const w = a.meta_window; if (!w) return;
                const r = w.get_frame_rect();
                const st = JSON.stringify([w.mapped, a.visible, a.opacity, global.display.focus_window === w,
                    [r.x, r.y, r.width, r.height], w.get_transient_for() ? w.get_transient_for().get_title() : null,
                    a.get_children().map(c => [c.constructor.name, Math.round(c.x), Math.round(c.y), Math.round(c.width), Math.round(c.height), c.reactive]), w.demands_attention]);
                if (this._seen.get(a) !== st) { this._seen.set(a, st);
                    this._log.push({t: GLib.get_monotonic_time(), ev: 'state', title: w.get_title(), x11: x11(w),
                        state: JSON.parse(st)}); } });
            GLib.file_set_contents('$OUT/desk.json', JSON.stringify({windows: wins, log: this._log}));
            if (this._trace.length) {
                const lines = this._trace.map(e => JSON.stringify(e)).join('\\n') + '\\n';
                this._trace = [];
                try {
                    this._traceOut.write_all(new TextEncoder().encode(lines), null);
                    this._traceOut.flush(null);
                } catch (e) { log('probe: trace ' + e); }
            }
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
                    if (verb === 'overview') {  // overview on|off x: open it (and keep it open), or let it close
                        this._keepOverview = title === 'on';
                        if (this._keepOverview) Main.overview.show();
                    }
                    if (verb === 'shot') {  // the whole stage, TITLE = FILE (v_frozendialog step 9's shot verb):
                        // Shell.Screenshot writes FILE and FILE.done says 'ok' or the error. The area is the stage's
                        // own size, the framebuffer: the whole desktop at any SCALE (the design's 100000x100000
                        // would be clipped on a GPU box but was seen to SIGSEGV this image's software Cogl). This
                        // activates the external org.gnome.Shell.Screencast service, which needs the shell's
                        // WAYLAND_DISPLAY and XDG_RUNTIME_DIR in the session bus's activation environment: the
                        // dbus-update-activation-environment below the shell's start gives it both (without them
                        // the service cannot open a display, exits and mutter aborts the shell).
                        this._log.push({t: GLib.get_monotonic_time(), ev: 'shot', title: title, x11: false});
                        const stream = Gio.File.new_for_path(title).replace(null, false, Gio.FileCreateFlags.NONE, null);
                        const [sw, sh] = [Math.round(global.stage.width), Math.round(global.stage.height)];
                        try {
                            new Shell.Screenshot().screenshot_area(0, 0, sw, sh, stream, (o, res) => {
                                let r = 'ok';
                                try { o.screenshot_area_finish(res); } catch (e) { r = String(e); }
                                stream.close(null);
                                GLib.file_set_contents(title + '.done', r);
                            });
                        } catch (e) { GLib.file_set_contents(title + '.done', 'sync ' + e); }
                    }
                }
            } catch (e) {}
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id);
        global.window_group.disconnect(this._added);
        global.top_window_group.disconnect(this._added_top);
        Main.layoutManager.disconnectObject(this);
        global.display.disconnectObject(this);
        if (this._paintId) global.stage.disconnect(this._paintId);
        if (this._presId) global.stage.disconnect(this._presId);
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
# the desktop: a mutter virtual monitor of mode VMODE (its refresh rate is the virtual monitor's: 60 Hz unless @HZ)
gnome-shell --headless --wayland --virtual-monitor "$VMODE" >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
# the session bus captured its activation environment before these exports (dbus-run-session started it in the
# caller's environment), and the external org.gnome.Shell.Screencast service that the shot verb activates needs the
# shell's Wayland display: without it the service "Failed to open display", exits and mutter aborts the shell
dbus-update-activation-environment WAYLAND_DISPLAY XDG_SESSION_TYPE
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 50); do RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && break; sleep 0.1; done
[ -n "$RX" ] && RX=:$RX
RA=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
# the monitor as mutter reports it (connector, current mode, scale), after setting SCALE through
# org.gnome.Mutter.DisplayConfig (ApplyMonitorsConfig) before the bridge starts, so B's S is SCALE too. The run
# aborts when the desktop's mode is not VMODE or does not report SCALE back; only at SCALE 1 may the desktop go unread
# (no python3-dbus).
python3 - "$SCALE" "$XDG_RUNTIME_DIR/display.json" "$VMODE" <<'P'
import json, re, sys, time
import dbus
want = float(sys.argv[1])
IFACE = 'org.gnome.Mutter.DisplayConfig'
o = dbus.SessionBus().get_object(IFACE, '/org/gnome/Mutter/DisplayConfig')
for _ in range(100):
    try:
        serial, mons, lms, props = o.GetCurrentState(dbus_interface=IFACE)
        break
    except dbus.DBusException:
        time.sleep(0.1)
else:
    sys.exit('no ' + IFACE)
conn = mons[0][0][0]
mode = next(m for m in mons[0][1] if m[6].get('is-current'))
if abs(float(lms[0][2]) - want) > 0.01:
    scales = [float(x) for x in mode[5]]
    scale = min(scales, key=lambda x: abs(x - want))
    if abs(scale - want) > 0.01:
        sys.exit('mutter offers no scale %g for this monitor (mode scales %s)' % (want, scales))
    o.ApplyMonitorsConfig(serial, dbus.UInt32(1), [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0),
                          True, [(conn, mode[0], dbus.Dictionary({}, signature='sv'))])],
                          dbus.Dictionary({}, signature='sv'), dbus_interface=IFACE)
    time.sleep(3)
    serial, mons, lms, props = o.GetCurrentState(dbus_interface=IFACE)
    mode = next(m for m in mons[0][1] if m[6].get('is-current'))
if abs(float(lms[0][2]) - want) > 0.01:
    sys.exit('the desktop reports scale %g, not %g' % (float(lms[0][2]), want))
json.dump({'connector': conn, 'mode': mode[0], 'scale': float(lms[0][2])}, open(sys.argv[2], 'w'))
# VMODE WxH[@HZ] against the current mode id WxH@HZ (a mismatch is exit 3: the run would not measure its header)
asked, cur = re.match(r'(\d+)x(\d+)(?:@([\d.]+))?$', sys.argv[3]), re.match(r'(\d+)x(\d+)@([\d.]+)$', mode[0])
if asked and cur and (asked.group(1, 2) != cur.group(1, 2)
                      or (asked.group(3) and abs(float(asked.group(3)) - float(cur.group(3))) > 0.5)):
    print('the desktop reports mode %s, not VMODE %s' % (mode[0], sys.argv[3]), file=sys.stderr)
    sys.exit(3)
P
rc=$?
if [ $rc -ne 0 ] && { [ $rc -eq 3 ] || [ "$SCALE" != 1 ]; }; then
  echo "run_frame_sync.sh: the desktop is not as asked (VMODE $VMODE, SCALE $SCALE: see above)" >&2; exit 2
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
DISP=$(cat "$XDG_RUNTIME_DIR/display.json" 2>/dev/null || echo '(the monitor was not read back)')
[ "$ANIM" = 0 ] || DISP="$DISP; animations on"
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R ${RX:-none}; B :20; targets $TARGETS; monitor $VMODE scale $SCALE $DISP; trace $TRACE"
[[ " $TARGETS " == *" R "* ]] && [ -z "$RX" ] && { echo "run_frame_sync.sh: GNOME's own Xwayland did not appear" >&2; exit 2; }
REPORT="python3 $HERE/frame_sync_report.py"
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
# gtk3case T TITLE PROBE ARGS...: a Gtk 3.0 client (GDK_BACKEND=x11, an X client of target T; Gtk's backend is checked
# once, here, and written to the probe's log) named TITLE: its log is OUT/TITLE.json, finish TITLE ends it
gtk3case() { local t=$1 title=$2 py=$3; shift 3
  rm -f "$OUT/done.$title" "$OUT/$title.json"
  env $(xenv "$t") GDK_BACKEND=x11 python3 "$HERE/$py" "$title" "$OUT/$title.json" "$OUT/done.$title" "$@" \
    >"$OUT/$title.log" 2>&1 & PROBE=$!
  waitframe "$t" "$title" >/dev/null || echo "  ($title did not appear on the desktop)"
}
GTK3=; python3 -c 'import gi; gi.require_version("Gtk", "3.0"); gi.require_version("GdkX11", "3.0")' 2>/dev/null && GTK3=1
# summary T CASE KIND [BRIDGE_LOG]: the case's metrics line; the report reads the run's trace.jsonl, the shots and
# ct_input's marks from the case log's directory (OUT), and BRIDGE_LOG (B's -verbose log, gtk3 only) for the first commit
summary() {
  $REPORT case "$OUT/$2-$1.json" "$OUT/desk.json" "$(x11of "$1")" "$3" ${4:+"$4"} >>"$OUT/metrics.$1.jsonl" \
    || echo "{\"case\": \"$2\", \"error\": \"no data\"}" >>"$OUT/metrics.$1.jsonl"
}
# tell "VERB TITLE X11": a command for the probe extension, renamed into place: it polls the file every 20 ms and
# removes it, so one read between a plain write's truncation and its data was lost (an fzover run had no overview)
tell() { echo "$1" >"$OUT/cmd.new" && mv "$OUT/cmd.new" "$OUT/cmd"; }
# shot FILE: the whole stage (Shell.Screenshot in the probe extension, over the stage's own size, so it is the
# whole desktop at any SCALE), saved as FILE; the extension writes FILE and FILE.done ('ok' or the error)
shot() {
  rm -f "$1" "$1.done"; tell "shot $1 x"
  for i in $(seq 250); do [ -e "$1.done" ] && break; sleep 0.02; done
  local r; r=$(cat "$1.done" 2>/dev/null)
  if [ "$r" = ok ] && [ -s "$1" ]; then
    echo "  shot $1 (ok)"
  else
    rm -f "$1" "$1.done"; echo "  (no shot $1: ${r:-no answer in 5 s})"
  fi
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
    tell "max max-$T $(x11of "$T")"; sleep 1.2
    tell "unmax max-$T $(x11of "$T")"; sleep 1.2; finish "max-$T"; summary "$T" max drag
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
    probe "$T" none none --run-ms 4000; sleep 1.5; finish "none-$T"; summary "$T" none none
  fi
  if picked odd; then
    probe "$T" odd extended --odd-at-map --even-after 400 --run-ms 6000; sleep 1.5
    finish "odd-$T"; summary "$T" odd odd
  fi
  if picked spaced; then
    # timer-driven gtk-like frames 150-167 ms apart (typing, a clock): FRAME_DRAWN and content per frame
    probe "$T" spaced extended --gtk-like --frames 20 --frames-at 600 --frame-every 150 --run-ms 6000; sleep 4.2
    finish "spaced-$T"; summary "$T" spaced spaced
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
    [ -s "$OUT/$title.json" ] || echo "FAIL $title wrote no log: $(tail -3 "$OUT/$title.log" 2>/dev/null)"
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
    [ -s "$OUT/$title.json" ] || echo "FAIL $title wrote no log: $(tail -3 "$OUT/$title.log" 2>/dev/null)"
  fi
  if picked evendlg; then
    # a dialog of a normal parent: an extended window shown at once and, 150 ms after its map, a dialog of it
    # (another X client, WM_TRANSIENT_FOR, no counter): the dialog's first frame (v_frozendialog's control)
    probe "$T" evendlg extended --dialog-at 150 --fill-rgb 3366cc --run-ms 4000; sleep 1.7
    finish "evendlg-$T"; summary "$T" evendlg map
    [ -s "$OUT/evendlg-$T.json" ] || echo "FAIL evendlg-$T wrote no log: $(tail -3 "$OUT/evendlg-$T.log" 2>/dev/null)"
  fi
  if picked evenmodal; then
    # oddmodal's control: the modal dialog of a parent shown at once (an attached dialog is centred on both axes
    # of its parent, constraints.c:1248-1293, not by place.c's third)
    title=evenmodal-$T; rm -f "$OUT/done.$title" "$OUT/$title.json"
    env $(xenv "$T") python3 "$HERE/sync_probe.py" "$title" extended "$OUT/$title.json" "$OUT/done.$title" \
      --dialog-at 150 --fill-rgb 3366cc --dialog-modal --run-ms 4000 >"$OUT/$title.log" 2>&1 & PROBE=$!
    sleep 1.2; shot "$OUT/$title-shown.png"; sleep 0.5
    finish "$title"; summary "$T" evenmodal dlg
    [ -s "$OUT/$title.json" ] || echo "FAIL $title wrote no log: $(tail -3 "$OUT/$title.log" 2>/dev/null)"
  fi
  if picked menu; then
    # an override-redirect menu inside the window, 12 times (a popup of it on B): the menu's first frame after
    # its map. The window is shown and painted long before the first one (400 ms)
    probe "$T" menu none --menu-at 400 --menu-count 12 --run-ms 9000; sleep 7.7
    finish "menu-$T"; summary "$T" menu menu
  fi
  if picked ortop; then
    # the same clear of the window (an override-redirect toplevel on B: show_or_toplevel)
    probe "$T" ortop none --ortop-at 400 --menu-count 12 --run-ms 9000; sleep 7.7
    finish "ortop-$T"; summary "$T" ortop menu
  fi
  # v_frozenmap: a window (3366cc) frozen at its map, or slow to draw, over a big one that has the keyboard and paints
  # 888888 (under-CASE, with its input logged). fz: its counter odd at map, even 2000 ms later; fzn: the same without
  # decorations; sl and sln: no counter, nothing drawn for 1000 ms; nm and nmn: the controls, drawn at once; fzq: odd
  # for 20 ms only; fz40: for 40 ms, just past the 33 ms after which B places a frozen window; g3 and g3c: a real GTK 3
  # window (g3c with GTK's own title bar) whose first draw takes 1000 ms; g3q: the same drawn at once; g3m: in 100 ms;
  # fzfull and fzmax: fz, fullscreen or maximised before its map (B leaves a fullscreen one alone until its first
  # frame: mutter would paint the monitor black behind it). A key 300 ms after the map (during the freeze) and one
  # after the window drew, and a screenshot at each time. fzclick and fznclick: a click at the window's centre 700 ms
  # after the map instead of the first key. fzback: a click on the other window's visible part 700 ms after the map, a
  # key 200 ms later, and a key after the thaw. fzover: the overview opened during the freeze. fzlate: the window asks
  # for fullscreen 300 ms after its map, long after B placed it, with the key 700 ms after the map; fzlclick: the same
  # with fzback's click and keys; fzlend: it leaves fullscreen again at 700 ms, with the key at 1000 ms. They need
  # KBD=1 (the keyboard on the seat; without it they are skipped); ANIM=1 shows the map effect too
  for c in "fz extended 2000 --odd-at-map --even-after 2000" "fzn extended 2000 --no-decor --odd-at-map --even-after 2000" \
           "sl none 1000 --first-draw-ms 1000" "sln none 1000 --no-decor --first-draw-ms 1000" \
           "nm none 0" "nmn none 0 --no-decor" "fzq extended 20 --odd-at-map --even-after 20" \
           "g3 gtk 1000" "g3c gtk 1000 csd" "g3q gtk 0" "g3m gtk 100" "fzfull extended 2000 --fullscreen --odd-at-map --even-after 2000" \
           "fzmax extended 2000 --maximized --odd-at-map --even-after 2000" \
           "fzclick extended 2000 --odd-at-map --even-after 2000" "fznclick extended 2000 --no-decor --odd-at-map --even-after 2000" \
           "fzback extended 2500 --odd-at-map --even-after 2500" "fzover extended 3000 --odd-at-map --even-after 3000" \
           "fz40 extended 40 --odd-at-map --even-after 40" \
           "fzlate extended 2000 --odd-at-map --even-after 2000 --fullscreen-after 300" \
           "fzlclick extended 2500 --odd-at-map --even-after 2500 --fullscreen-after 300" \
           "fzlend extended 2500 --odd-at-map --even-after 2500 --fullscreen-after 300 --unfullscreen-after 700"; do
    read -r name mode late args <<<"$c"; picked "$name" || continue
    if [ -z "${KBD:-}" ]; then
      [ -z "${ONLY:-}" ] && { echo "  ($name skipped: it needs KBD=1)"; continue; }
      echo "run_frame_sync.sh: $name needs KBD=1" >&2; exit 2
    fi
    [ "$mode" = gtk ] && [ -z "$GTK3" ] && continue
    under=under-$name-$T; title=$name-$T
    rm -f "$OUT/done.$under" "$OUT/$under.json" "$OUT/done.$title" "$OUT/$title.json"
    # (the pointer of a new session is not under its first absolute motion yet: moved twice, clear of both windows)
    echo "move 1210 700 sleep 60 move 1212 702" >&7
    env $(xenv "$T") python3 "$HERE/sync_probe.py" "$under" none "$OUT/$under.json" "$OUT/done.$under" \
      --size 1000x560 --fill-rgb 888888 --log-input --watch-root --run-ms 14000 >"$OUT/$under.log" 2>&1 & UNDER=$!
    waitframe "$T" "$under" >/dev/null || echo "  ($under did not appear on the desktop)"
    sleep 0.8
    if [ "$mode" = gtk ]; then
      env $(xenv "$T") GDK_BACKEND=x11 python3 "$HERE/gtk3_slow_probe.py" "$title" "$OUT/$title.json" "$OUT/done.$title" \
        "$late" $args >"$OUT/$title.log" 2>&1 & PROBE=$!
    else
      env $(xenv "$T") python3 "$HERE/sync_probe.py" "$title" "$mode" "$OUT/$title.json" "$OUT/done.$title" $args \
        --fill-rgb 3366cc --log-input --watch-root --run-ms 10000 >"$OUT/$title.log" 2>&1 & PROBE=$!
    fi
    for i in $(seq 400); do grep -q '^mapped' "$OUT/$title.log" && break; sleep 0.01; done
    case $name in
      fzclick|fznclick)
        sleep 0.7; at=$(frame "$T" "$title"); read -r fx fy fw fh <<<"$at"
        # a window with no place yet (B before its first commit) is clicked where R put it
        if [ "${fw:-0}" -gt 0 ]; then [ "$T" = R ] && echo "$at" >"$OUT/$name.at"
        else read -r fx fy fw fh <<<"$(cat "$OUT/$name.at" 2>/dev/null || echo 440 207 400 339)"; fi
        echo "mark click1-$title move $((fx + fw / 2)) $((fy + fh / 2)) sleep 60 click 1" >&7; sleep 0.3 ;;
      fzback|fzlclick) sleep 0.7; echo "mark click1-$title move 200 600 sleep 60 click 1 sleep 200 mark key1-$title key a" >&7; sleep 0.6 ;;
      fzover) sleep 0.5; tell "overview on x"; sleep 1.2 ;;
      fzlate) sleep 0.7; echo "mark key1-$title key a" >&7; sleep 0.4 ;;
      fzlend) sleep 1; echo "mark key1-$title key a" >&7; sleep 0.4 ;;
      *) sleep 0.3; echo "mark key1-$title key a" >&7; sleep 0.4 ;;
    esac
    shot "$OUT/$title-freeze.png"
    [ "$name" = fzover ] && { tell "overview off x"; sleep 0.6; }
    # the thaw (or the first draw), and what follows it
    for i in $(seq 100); do grep -q '^ready' "$OUT/$title.log" && break; sleep 0.05; done; sleep 0.4
    echo "mark key2-$title key b" >&7; sleep 0.4; shot "$OUT/$title-thawed.png"; sleep 0.1
    finish "$title"; touch "$OUT/done.$under"; wait "$UNDER" 2>/dev/null
    summary "$T" "$name" fmap "$([ "$T" = B ] && echo "$OUT/bridge.log")"
    [ -s "$OUT/$title.json" ] || echo "FAIL $title wrote no log: $(tail -3 "$OUT/$title.log" 2>/dev/null)"
    # the next case's window placement starts from an empty desktop
    for i in $(seq 40); do [ -z "$(frame "$T" "$under")$(frame "$T" "$title")" ] && break; sleep 0.05; done; sleep 0.3
  done
  if picked never; then
    probe "$T" never extended --never-answer --write-after 1300 --run-ms 9000; sleep 0.5
    drag "$T" "never-$T" 150 16; sleep 2.5; finish "never-$T"; summary "$T" never never
  fi
  if picked gtk3 && [ -n "$GTK3" ]; then
    gtk3case "$T" "gtk3-$T" gtk3_sync_probe.py
    sleep 1; drag "$T" "gtk3-$T" 30 16; sleep 1.5; finish "gtk3-$T"
    # its draws' GDK state, and on B the first sync frame it commits (B's -verbose log)
    summary "$T" gtk3 gtk3 "$([ "$T" = B ] && echo "$OUT/bridge.log")"
  fi
  if picked gtk3anim && [ -n "$GTK3" ]; then
    # a real GTK 3 animation (a tick callback that redraws every frame): its frame rate on R and on B, and when each
    # frame's content reaches the stage (the probe collects the frame timings until DONE, 3 s after the start)
    gtk3case "$T" "gtk3anim-$T" gtk3_anim_probe.py 500 2000
    sleep 3; finish "gtk3anim-$T"; summary "$T" gtk3anim gtk3anim
  fi
  if picked gtk3spaced && [ -n "$GTK3" ]; then
    # a redraw every 150-167 ms: when the frame it makes reaches the stage
    gtk3case "$T" "gtk3spaced-$T" gtk3_anim_probe.py 500 3000 150
    sleep 4; finish "gtk3spaced-$T"; summary "$T" gtk3spaced gtk3spaced
  fi
done
$REPORT table "$OUT" $TARGETS
rc=0
# (v_frozenmap's cases, when they ran)
$REPORT black "$OUT" || rc=1
if [[ " $TARGETS " == *" B "* ]]; then
  echo "--- B's -verbose log: content commits of sync windows inside a request"
  $REPORT blog "$OUT/bridge.log" || rc=1
  grep -c 'panicked' "$OUT/bridge.log" | grep -qx 0 || { echo "FAIL the bridge panicked"; rc=1; }
fi
grep -q '"error"' "$OUT"/metrics.*.jsonl && { echo "FAIL a case gave no data:"; grep -h '"error"' "$OUT"/metrics.*.jsonl; rc=1; }
echo "logs: $OUT"
exit $rc
