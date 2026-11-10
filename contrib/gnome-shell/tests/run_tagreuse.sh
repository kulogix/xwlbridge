#!/bin/bash
# A window shown again, or another client's window that got a just-freed window id, opens with its own initial
# state and position (v_tagreuse), and a framed window withdrawn and mapped again in place stays where it was
# (v_withdrawpos): a headless gnome-shell (GNOME 49/50) with the window extension and a probe extension that logs
# every window's life to $OUT/desk.jsonl (created, title, tag, shown, the actor's first frame with the frame rect,
# above, minimized, skip-taskbar, focus, position changes, unmanaged; GLib.get_monotonic_time()) and exports
# org.test.TagReuseProbe.Stall(ms), a busy-wait on the shell's main thread (a long frame, a GC pause) that
# tagreuse_probe.py calls 3 ms before each swap when STALL_MS > 0; the bridge given as $1 with -verbose on the engine
# given as $2 (xvnc by default; xvfb or xwayland), and GNOME's own Xwayland (R) for comparison. For each variant in
# VARIANTS (default xn xc xi rs rp or rc; tagreuse_probe.py says what each does) and each target in TARGETS
# (default "R B"), N iterations (default 12; CHAIN cycles for rc, default 5) of an "old" window ended and a "new"
# one mapped within a millisecond, the new one with the old one's window id in every variant but the control xn.
# tagreuse_report.py then checks, for the bridge: no report or request reached the other show's window (the old
# window not moved, made above or minimised after the swap), the new window's first frame where R opens it (xn, xc
# 100,100; rp 60,400; or 700,420; rs where the old window was; rc every cycle where the first show was), its state
# (above for xn/xc, above and skip-taskbar for the override-redirect window, iconic with no first frame for xi), and
# the bridge log (no panic; the reports of an earlier show dropped; no "is gone" of a window shown now). With the
# measurement trace in the extension copy (XWLB_TR_LOG in the environment; not in the shipped extension) it also
# counts every call about a new show that ran on the old window.
# Run it in a container or VM with gnome-shell, the engine, Xwayland and python3-xlib, never inside your own desktop
# session (it refuses to run where a gnome-shell already owns org.gnome.Shell):
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro -v OUTDIR:/out \
#     IMAGE dbus-run-session -- env OUT=/out bash /src/contrib/gnome-shell/tests/run_tagreuse.sh /xwlbridge xvnc
#
# OUT=dir keeps the logs there (desk.jsonl, bridge.log, shell.log, probe-<variant>-<target>.json). Exit status: 0
# when every check passed. SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
BRIDGE=${1:?usage: run_tagreuse.sh /path/to/xwlbridge [xvnc|xvfb|xwayland]}; ENGINE=${2:-xvnc}
TARGETS=${TARGETS:-R B}; VARIANTS=${VARIANTS:-xn xc xi rs rp or rc}; N=${N:-12}; export STALL_MS=${STALL_MS:-0} CHAIN=${CHAIN:-5}
for t in gnome-shell python3 dbus-daemon gdbus; do
  command -v $t >/dev/null || { echo "run_tagreuse.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_tagreuse.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_tagreuse.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; sleep 0.3; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/probe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "probe@test", "name": "probe", "description": "tag reuse probe", "shell-version": ["49", "50"]}' >"$EX/probe@test/metadata.json"
cat >"$EX/probe@test/extension.js" <<J
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
export default class Probe extends Extension {
    enable() {
        this._q = [];
        this._out = Gio.File.new_for_path('$OUT/desk.jsonl').append_to(Gio.FileCreateFlags.NONE, null);
        const x11 = w => w.get_client_type() === Meta.WindowClientType.X11;
        const st = w => { const r = w.get_frame_rect(); let tag = null;
            try { tag = typeof w.get_tag === 'function' ? w.get_tag() : null; } catch (e) {}
            return {seq: w.get_stable_sequence(), title: w.get_title(), x11: x11(w), tag,
                rect: [r.x, r.y, r.width, r.height], above: w.is_above(), minimized: w.minimized === true,
                skip: w.skip_taskbar === true, focus: global.display.focus_window === w, mapped: w.mapped === true}; };
        const push = (ev, w, extra = {}) => this._q.push(JSON.stringify({t: GLib.get_monotonic_time(), ev, ...st(w), ...extra}));
        const watch = w => {
            if (w._trProbe) return; w._trProbe = true;
            push('created', w);
            for (const s of ['notify::title', 'notify::above', 'notify::minimized', 'position-changed', 'shown', 'unmanaging', 'unmanaged'])
                w.connect(s, () => push(s.replace('notify::', ''), w));
            try { w.connect('notify::tag', () => push('tag', w)); } catch (e) {}
            const hookActor = () => { const a = w.get_compositor_private(); if (!a || a._trProbe) return !!a; a._trProbe = true;
                a.connect('first-frame', () => push('first-frame', w)); return true; };
            if (!hookActor()) GLib.idle_add(GLib.PRIORITY_HIGH, () => { hookActor(); return GLib.SOURCE_REMOVE; });
        };
        global.display.list_all_windows().forEach(watch);
        this._created = global.display.connect('window-created', (d, w) => watch(w));
        this._added = global.window_group.connect('child-added', (g, a) => { if (a.meta_window && !a._trProbe) {
            a._trProbe = true; const w = a.meta_window; a.connect('first-frame', () => push('first-frame', w)); } });
        // v_tagreuse: Stall(ms) busy-waits on the main thread (a long frame, a GC pause), logged as stall/stalled
        this._bus = Gio.DBusExportedObject.wrapJSObject('<node><interface name="org.test.TagReuseProbe"><method name="Stall"><arg type="u" direction="in"/></method></interface></node>',
            {Stall: ms => { const t0 = GLib.get_monotonic_time(); this._q.push(JSON.stringify({t: t0, ev: 'stall', ms}));
                while (GLib.get_monotonic_time() < t0 + ms * 1000) {}
                this._q.push(JSON.stringify({t: GLib.get_monotonic_time(), ev: 'stalled'})); }});
        this._bus.export(Gio.DBus.session, '/org/test/TagReuseProbe');
        this._busName = Gio.bus_own_name_on_connection(Gio.DBus.session, 'org.test.TagReuseProbe', Gio.BusNameOwnerFlags.NONE, null, null);
        this._started = !Main.layoutManager._startingUp;
        if (!this._started) Main.layoutManager.connectObject('startup-complete', () => (this._started = true), this);
        this._id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 50, () => {
            if (this._started && Main.overview.visible && !Main.overview.animationInProgress) Main.overview.hide();
            if (this._q.length) { this._out.write_all(new TextEncoder().encode(this._q.join('\n') + '\n'), null); this._q = []; }
            return GLib.SOURCE_CONTINUE;
        });
    }
    disable() {
        GLib.source_remove(this._id);
        Gio.bus_unown_name(this._busName);
        this._bus.unexport();
        global.display.disconnect(this._created);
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
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
for i in $(seq 50); do RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && break; sleep 0.1; done
[ -n "$RX" ] && RX=:$RX
RA=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
if [[ " $TARGETS " == *" B "* ]]; then
  "$BRIDGE" -verbose -engine "$ENGINE" -display 20 -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 150); do [ -S /tmp/.X11-unix/X20 ] && break; sleep 0.1; done; sleep 2
fi
for i in $(seq 100); do [ -s "$OUT/desk.jsonl" ] && break; sleep 0.1; done; sleep 1
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); engine $ENGINE; R ${RX:-none}; B :20; targets $TARGETS; variants $VARIANTS; N $N; stall $STALL_MS ms; chain $CHAIN"
xenv() { if [ "$1" = R ]; then echo "-u WAYLAND_DISPLAY DISPLAY=$RX XAUTHORITY=$RA"; else echo "-u WAYLAND_DISPLAY -u XAUTHORITY DISPLAY=:20"; fi; }
for T in $TARGETS; do
  for v in $VARIANTS; do
    echo "--- $T $v $(date -u +%T) load $(cut -d' ' -f1 /proc/loadavg)"
    env $(xenv "$T") python3 "$HERE/tagreuse_probe.py" "$v" "$v-$T" "$OUT/probe-$v-$T.json" "$N" >"$OUT/probe-$v-$T.log" 2>&1
    echo "    rc=$? $(tail -1 "$OUT/probe-$v-$T.log" 2>/dev/null)"
    sleep 1
  done
done
sleep 1
rc=0
grep -c panicked "$OUT/bridge.log" 2>/dev/null | grep -qx 0 || { [ -e "$OUT/bridge.log" ] && { echo "FAIL the bridge panicked"; rc=1; }; }
python3 "$HERE/tagreuse_report.py" "$OUT" || rc=1
echo "logs: $OUT"
exit $rc
