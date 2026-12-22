#!/bin/bash
# Show desktop end to end (E9/W13): a headless gnome-shell (GNOME 50.1) with GNOME's own Xwayland (R)
# and the bridge on an Xvnc engine (B), and the same two X clients (xlogo) on both, on workspace 0 of two
# (at most one of B's has the keyboard: the other sees no focus change when the desktop is shown).
# GNOME's show-desktop state is one per workspace and covers every window on the desktop, so each
# trigger acts on both: Super+D (show-desktop bound to <Super>d, real key input through ct_input.py),
# a workspace switch between workspaces whose flags differ, an X client's _NET_SHOWING_DESKTOP on R,
# and the window extension turned off and on while the desktop is shown. After each step the root's
# _NET_SHOWING_DESKTOP and each xlogo's _NET_WM_STATE_HIDDEN and WM_STATE must be on B what mutter
# publishes on R. An X client's _NET_SHOWING_DESKTOP on B is ignored (mutter 50.1 exports no way to
# show the desktop): nothing on the desktop changes, no window is minimised, and the bridge says so
# once. A watcher on both displays records every PropertyNotify of those properties: B must write the
# root property as often as R (only when it changes), and the delay of each B change after R's is
# printed. The probe extension also prints what mutter/gnome-shell expose for showing the desktop.
# E9b: the same windows of every kind show desktop treats by kind (sd_clients.py: an app's main window and its
# transient dialog, palette, toolbar and menu, a splash screen, a skip-taskbar window and its dialog, a palette
# of a client with no main window, a dock and its dialog, an override-redirect window) are on both, and after
# each step each one's _NET_WM_STATE_HIDDEN, WM_STATE and visibility on the desktop must be on B what it is on R,
# and R's what mutter's source says. Then windows are activated while the desktop is shown (an X client's
# _NET_ACTIVE_WINDOW, and the shell's own activation, as a dash click), R's and then B's: each side's state
# after its own activation must be the other's after its own (mutter leaves show-desktop mode for them).
# E9b-M1: the extension also goes and comes back while the desktop is shown and every ordinary window on both
# displays is minimised, so none tells it the flag; then, and after the next Super+D, B's windows must be R's.
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_show_desktop.sh /xwlbridge
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_show_desktop.sh /path/to/xwlbridge}
for t in gnome-shell Xvnc python3 xprop xdotool gsettings xlogo; do
  command -v $t >/dev/null || { echo "run_show_desktop.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_show_desktop.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_show_desktop.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d); chmod 700 "$XDG_RUNTIME_DIR"
export LANG=${LANG_SESSION:-C.UTF-8}; unset LC_ALL WAYLAND_DISPLAY DISPLAY
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX/sdprobe@test"
cp -r "$HERE/../xwlbridge-windows@xwlbridge" "$EX/"
echo '{"uuid": "sdprobe@test", "name": "sdprobe", "description": "show desktop probe", "shell-version": ["49", "50"]}' >"$EX/sdprobe@test/metadata.json"
cat >"$EX/sdprobe@test/extension.js" <<'J'
import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Meta from 'gi://Meta';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
const XML = `<node><interface name="org.xwlbridge.TestShowDesktop">
 <method name="SetActive"><arg type="i" direction="in"/></method>
 <method name="HideOverview"/>
 <method name="UnminimizeAll"/>
 <method name="MinimizeOrdinary"/>
 <method name="ActivateWindow"><arg type="s" direction="in"/><arg type="b" direction="in"/></method>
 <method name="State"><arg type="s" direction="out"/></method>
 <method name="Introspect"><arg type="s" direction="out"/></method>
 <method name="Log"><arg type="s" direction="out"/></method>
 <method name="Vis"><arg type="s" direction="out"/></method>
 <method name="Fx"><arg type="s" direction="out"/></method>
</interface></node>`;
// every property name on a prototype chain (GJS enumerates a GI prototype's introspected methods)
const names = proto => {
    const out = new Set();
    for (let p = proto; p && p !== Object.prototype; p = Object.getPrototypeOf(p))
        for (const n of Object.getOwnPropertyNames(p))
            out.add(n);
    return [...out];
};
const pick = (list, re) => list.filter(n => re.test(n)).sort();
export default class ShowDesktopProbe extends Extension {
    enable() {
        this._obj = Gio.DBusExportedObject.wrapJSObject(XML, this);
        this._obj.export(Gio.DBus.session, '/org/xwlbridge/TestShowDesktop');
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, 'org.xwlbridge.TestShowDesktop',
            Gio.BusNameOwnerFlags.NONE, null, null);
        // what made mutter change the flag: the event being processed (a key: the show-desktop binding)
        this._log = [];
        this._vis = [];
        this._actors = new Map();
        this._fx = [];
        this._fxIds = ['minimize', 'unminimize'].map(sig => global.window_manager.connect(sig, (_wm, actor) => {
            const w = actor.meta_window;
            this._fx.push(`${(GLib.get_real_time() / 1000).toFixed(1)} ${w.get_client_type() === Meta.WindowClientType.X11 ? 'R' : 'B'} ${w.get_title()} ${sig}`);
        }));
        this._sd = global.workspace_manager.connect('showing-desktop-changed', () => {
            const e = Clutter.get_current_event();
            const type = e ? e.type() : -1;
            const key = e && (type === Clutter.EventType.KEY_PRESS || type === Clutter.EventType.KEY_RELEASE)
                ? `${type === Clutter.EventType.KEY_PRESS ? 'press' : 'release'}:${e.get_key_symbol()}` : `${type}`;
            this._log.push(`${(GLib.get_real_time() / 1000).toFixed(1)} ws${global.workspace_manager.get_active_workspace_index()} event=${key} t=${global.get_current_time()}`);
        });
    }
    Log() {
        return this._log.join(';');
    }
    // E9b: when each window's actor was shown or hidden (what the user sees), "real-ms side title 1|0"
    _watchActors() {
        for (const w of global.display.list_all_windows()) {
            const a = w.get_compositor_private();
            if (!a || this._actors.has(a))
                continue;
            const side = w.get_client_type() === Meta.WindowClientType.X11 ? 'R' : 'B';
            this._actors.set(a, a.connect('notify::visible', () => this._vis.push(
                `${(GLib.get_real_time() / 1000).toFixed(1)} ${side} ${w.get_title()} ${a.visible ? 1 : 0}`)));
            a.connect('destroy', () => this._actors.delete(a));
        }
    }
    Vis() {
        return this._vis.join(';');
    }
    // E9b: the minimise and restore effects the shell played, "real-ms side title minimize|unminimize"
    Fx() {
        return this._fx.join(';');
    }
    disable() {
        for (const id of this._fxIds)
            global.window_manager.disconnect(id);
        for (const [a, id] of this._actors)
            a.disconnect(id);
        global.workspace_manager.disconnect(this._sd);
        if (this._name)
            Gio.bus_unown_name(this._name);
        this._obj.unexport();
    }
    SetActive(index) {
        global.workspace_manager.get_workspace_by_index(index).activate(global.get_current_time());
    }
    HideOverview() {
        Main.overview.hide();
    }
    // what the shell does for a dash click or a notification (Main.activateWindow -> meta_window_activate)
    ActivateWindow(title, x11) {
        const win = global.display.list_all_windows().find(w => w.get_title() === title &&
            (w.get_client_type() === Meta.WindowClientType.X11) === x11);
        if (win)
            Main.activateWindow(win, global.display.get_current_time_roundtrip());
    }
    UnminimizeAll() {
        for (const w of global.display.list_all_windows()) {
            if (w.minimized)
                w.unminimize();
        }
    }
    // E9b-M1: every window the extension could read the show-desktop flag off without help (its witness rule)
    MinimizeOrdinary() {
        for (const w of global.display.list_all_windows()) {
            if (w.get_window_type() === Meta.WindowType.NORMAL && !w.get_transient_for() && !w.is_skip_taskbar() &&
                !w.minimized)
                w.minimize();
        }
    }
    State() {
        this._watchActors();
        const wm = global.workspace_manager;
        return JSON.stringify({
            starting: Main.layoutManager._startingUp, overview: Main.overview.visible,
            active: wm.get_active_workspace_index(),
            windows: global.display.list_all_windows().map(w => ({
                cls: w.get_wm_class(), x11: w.get_client_type() === Meta.WindowClientType.X11,
                ws: w.get_workspace()?.index() ?? -1, min: w.minimized,
                showing: w.showing_on_its_workspace(),
                // what the user sees: mutter hid the window (its actor is not shown), or not
                title: w.get_title(), shown: !w.is_hidden() && w.get_compositor_private()?.visible === true,
                skip: w.is_skip_taskbar(), type: w.get_window_type(),
                inhibited: typeof w.is_mapped_inhibited === 'function' && w.is_mapped_inhibited(),
                focus: w.has_focus(),
            })),
        });
    }
    Introspect() {
        const re = /desktop|show/i;
        const out = {};
        const t = (k, f) => {
            try {
                out[k] = f();
            } catch (e) {
                out[k] = `error: ${e}`;
            }
        };
        t('Meta.WorkspaceManager.prototype', () => pick(names(Meta.WorkspaceManager.prototype), re));
        t('Meta.Workspace.prototype', () => pick(names(Meta.Workspace.prototype), re));
        t('Meta.Display.prototype', () => pick(names(Meta.Display.prototype), re));
        t('Meta.Display.prototype keybinding', () => pick(names(Meta.Display.prototype), /keybinding|accelerator/i));
        t('Meta namespace', () => pick(Object.getOwnPropertyNames(Meta), /desktop|keybinding/i));
        t('Meta.Workspace properties', () => GObject.Object.list_properties.call(Meta.Workspace).map(p => p.name));
        t('Meta.KeyBindingAction.SHOW_DESKTOP', () => Meta.KeyBindingAction.SHOW_DESKTOP);
        t('Main.wm', () => pick(names(Object.getPrototypeOf(Main.wm)), re));
        t('signal showing-desktop-changed', () => ({
            WorkspaceManager: GObject.signal_lookup('showing-desktop-changed', Meta.WorkspaceManager) !== 0,
            Display: GObject.signal_lookup('showing-desktop-changed', Meta.Display) !== 0,
        }));
        return JSON.stringify(out);
    }
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.shell enabled-extensions "['sdprobe@test', 'xwlbridge-windows@xwlbridge']"
gsettings set org.gnome.mutter dynamic-workspaces false
gsettings set org.gnome.desktop.wm.preferences num-workspaces 2
# upstream leaves show-desktop unbound (distributions bind <Super>d)
gsettings set org.gnome.desktop.wm.keybindings show-desktop "['<Super>d']"
x_listening >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(x_listening) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
BD=20
while [ -e "/tmp/.X11-unix/X$BD" ]; do BD=$((BD+1)); done
BD=:$BD
"$BRIDGE" -verbose -engine xvnc -display "${BD#:}" -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & BPID=$!; PIDS="$PIDS $BPID"
for i in $(seq 150); do x_up "${BD#:}" && break; sleep 0.1; done; sleep 2
echo "GNOME Shell $(gnome-shell --version 2>/dev/null | grep -oE '[0-9.]+$'); reference X display: ${RX:-none}"
if [ -z "$RX" ]; then echo "run_show_desktop.sh: GNOME's own Xwayland did not appear" >&2; exit 2; fi
probe() { gdbus call --session -d org.xwlbridge.TestShowDesktop -o /org/xwlbridge/TestShowDesktop \
  -m org.xwlbridge.TestShowDesktop."$@" 2>&1; }
pstate() { probe State | sed -e "s/^('//" -e "s/',)$//"; }
for i in $(seq 300); do
  pstate | grep -q '"starting":false' && break; sleep 0.1
done
probe HideOverview >/dev/null
for i in $(seq 100); do pstate | grep -q '"overview":false' && break; sleep 0.1; done
echo "--- what mutter / gnome-shell expose for showing the desktop (introspection on the running shell)"
probe Introspect | sed -e "s/^('//" -e "s/',)$//" | tee "$OUT/introspect.json"

# two windows on each display: at most one of B's has the keyboard, so the other gets no focus change
# when the desktop is shown (its HIDDEN must still follow)
DISPLAY=$RX XAUTHORITY=$RXAUTH xlogo -geometry 200x100+100+100 >"$OUT/xlogo.r.log" 2>&1 & PIDS="$PIDS $!"
DISPLAY=$BD xlogo -geometry 200x100+400+100 >"$OUT/xlogo.b.log" 2>&1 & PIDS="$PIDS $!"
DISPLAY=$RX XAUTHORITY=$RXAUTH xlogo -name sdtwo -geometry 200x100+100+300 >"$OUT/two.r.log" 2>&1 & PIDS="$PIDS $!"
DISPLAY=$BD xlogo -name sdtwo -geometry 200x100+400+300 >"$OUT/two.b.log" 2>&1 & PIDS="$PIDS $!"
idr=""; idb=""; i2r=""; i2b=""
for i in $(seq 100); do
  idr=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --classname '^xlogo$' 2>/dev/null | head -1)
  idb=$(DISPLAY=$BD xdotool search --classname '^xlogo$' 2>/dev/null | head -1)
  i2r=$(DISPLAY=$RX XAUTHORITY=$RXAUTH xdotool search --classname '^sdtwo$' 2>/dev/null | head -1)
  i2b=$(DISPLAY=$BD xdotool search --classname '^sdtwo$' 2>/dev/null | head -1)
  [ -n "$idr" ] && [ -n "$idb" ] && [ -n "$i2r" ] && [ -n "$i2b" ] && break
  sleep 0.1
done
if [ -z "$idr" ] || [ -z "$idb" ] || [ -z "$i2r" ] || [ -z "$i2b" ]; then
  echo "run_show_desktop.sh: the xlogos did not map (B [$idb $i2b] R [$idr $i2r])" >&2; exit 2
fi
# E9b: the windows GNOME's show desktop treats by kind (sd_clients.py), the same on both displays: an app (one
# client) with its main window, a transient dialog, a UTILITY palette, a TOOLBAR and a MENU (transient for the
# main window), a SPLASHSCREEN, a NORMAL _NET_WM_STATE_SKIP_TASKBAR window and a dialog transient for that one; a
# UTILITY of a client with no main window; a DOCK on every workspace with a dialog transient for it and a
# skip-taskbar window of the same client; an override-redirect window. Every one but the main window skips the
# taskbar on both (mutter forces it by type, or the client asks), which the bridge carries out with
# hide_from_window_list. The dock clients take "focus KIND" commands (their own XSetInputFocus) on a FIFO.
KINDS="main dialog utility toolbar menu splash skip skipdialog lone dock dockdialog dockskip or"
LIVE=$KINDS
# what GNOME's own Xwayland hides with the desktop (mutter 50.1 source): all but a dock, its transient and the
# override-redirect window
HIDE="main dialog utility toolbar menu splash skip skipdialog lone dockskip"
declare -A KR KB
for c in "app 660 60" "lone 660 430" "dock 660 640" "or 800 480"; do
  set -- $c
  for sd in r b; do
    if [ $1 = dock ]; then mkfifo "$OUT/sd.$1.$sd.in"; else : >"$OUT/sd.$1.$sd.in"; fi
  done
  DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$HERE/sd_clients.py" $1 $2 $3 <>"$OUT/sd.$1.r.in" >"$OUT/sd.$1.r" 2>&1 & PIDS="$PIDS $!"
  env -u XAUTHORITY DISPLAY=$BD python3 "$HERE/sd_clients.py" $1 $(($2 + 300)) $3 <>"$OUT/sd.$1.b.in" >"$OUT/sd.$1.b" 2>&1 & PIDS="$PIDS $!"
done
for i in $(seq 100); do
  [ "$(cat "$OUT"/sd.*.r "$OUT"/sd.*.b 2>/dev/null | grep -c '^ready')" = 8 ] && break; sleep 0.1
done
for f in "$OUT"/sd.*.r; do while read -r k id; do [ "$k" = ready ] || KR[$k]=$id; done <"$f"; done
for f in "$OUT"/sd.*.b; do while read -r k id; do [ "$k" = ready ] || KB[$k]=$id; done <"$f"; done
# the desktop's view of a window of each kind, R's (an X11 window) and B's (the bridge's Wayland toplevel), by title:
# "SIDE KIND shown minimised skip-taskbar mapped-inhibited focus" per window (shown: mutter shows it, not hidden)
desk() { pstate >"$OUT/desk.json"; python3 - "$OUT/desk.json" <<'PY'
import json, sys
st = json.load(open(sys.argv[1]))
for w in st['windows']:
    t = w.get('title') or ''
    if t.startswith('sd-'):
        print('R' if w['x11'] else 'B', t[3:].split()[0], int(w['shown']), int(w['min']), int(w['skip']),
              int(w['inhibited']), int(w['focus']))
PY
}
NK=$(wc -w <<<"$KINDS")
for i in $(seq 100); do
  [ "$(desk | awk '{print $1}' | sort | uniq -c | awk -v n=$NK '$1 == n' | wc -l)" = 2 ] && break; sleep 0.1
done
echo "the kinds on the desktop (side kind shown min skip inhibited focus): $(desk | sort | tr '\n' ';')"
if [ "${#KR[@]}" != "$NK" ] || [ "${#KB[@]}" != "$NK" ]; then
  echo "run_show_desktop.sh: the kinds did not map (R ${#KR[@]} B ${#KB[@]} of $NK)" >&2; exit 2
fi
# the mirror's first GetWorkspaces answer (with the flag)
for i in $(seq 100); do
  DISPLAY=$BD xprop -root _NET_SHOWING_DESKTOP 2>/dev/null | grep -q CARDINAL && break
  sleep 0.1
done
sleep 1

# ---- the requests and the watcher -------------------------------------------
cat >"$OUT/xreq.py" <<'PY'
import os, sys
from Xlib import X, display
from Xlib.protocol import event
d = display.Display(os.environ['DISPLAY'])
root = d.screen().root
ev = event.ClientMessage(window=root, client_type=d.intern_atom('_NET_SHOWING_DESKTOP'),
                         data=(32, [int(sys.argv[1]), 0, 0, 0, 0]))
root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
d.flush(); d.sync()
PY
# _NET_ACTIVE_WINDOW for a window, as an app raises its own dialog (source indication 1, the server's time now:
# a property change on a window of our own gives it)
cat >"$OUT/xact.py" <<'PY'
import os, sys
from Xlib import X, display
from Xlib.protocol import event
d = display.Display(os.environ['DISPLAY'])
root = d.screen().root
w = root.create_window(0, 0, 1, 1, 0, X.CopyFromParent, event_mask=X.PropertyChangeMask)
w.change_property(d.intern_atom('_XWLB_TIME'), d.intern_atom('STRING'), 8, b't')
while True:
    e = d.next_event()
    if e.type == X.PropertyNotify:
        break
ev = event.ClientMessage(window=d.create_resource_object('window', int(sys.argv[1], 0)),
                         client_type=d.intern_atom('_NET_ACTIVE_WINDOW'), data=(32, [1, e.time, 0, 0, 0]))
root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
d.flush(); d.sync()
PY
# every PropertyNotify of the root's _NET_SHOWING_DESKTOP and the xlogo's _NET_WM_STATE / WM_STATE on
# one display: "time_ms side what value" (one process per display: python-xlib cannot hold two)
cat >"$OUT/watch.py" <<'PY'
import sys, time
from Xlib import X, display
name, disp, win, path = sys.argv[1:5]
d = display.Display(disp)
w = d.create_resource_object('window', int(win, 0))
root = d.screen().root
root.change_attributes(event_mask=X.PropertyChangeMask)
w.change_attributes(event_mask=X.PropertyChangeMask)
a = {n: d.intern_atom(n) for n in ('_NET_SHOWING_DESKTOP', '_NET_WM_STATE', 'WM_STATE', '_NET_WM_STATE_HIDDEN',
                                   '_NET_CURRENT_DESKTOP', '_NET_ACTIVE_WINDOW')}
d.sync()
out = open(path, 'a', buffering=1)  # the other watcher and the script's step marks append to it too
def value(win, atom):
    p = win.get_full_property(atom, X.AnyPropertyType)
    if p is None:
        return 'none'
    if atom == a['_NET_WM_STATE']:
        return 'hidden' if a['_NET_WM_STATE_HIDDEN'] in p.value else 'shown'
    if atom == a['WM_STATE']:
        return {1: 'Normal', 3: 'Iconic', 0: 'Withdrawn'}.get(p.value[0], str(p.value[0]))
    return hex(p.value[0]) if atom == a['_NET_ACTIVE_WINDOW'] else str(p.value[0])
kinds = {a['_NET_SHOWING_DESKTOP']: 'root', a['_NET_WM_STATE']: 'hidden', a['WM_STATE']: 'wm_state',
         a['_NET_CURRENT_DESKTOP']: 'current', a['_NET_ACTIVE_WINDOW']: 'active'}
roots = ('root', 'current', 'active')
while True:
    e = d.next_event()
    if e.type != X.PropertyNotify:
        continue
    t = time.time() * 1000
    what = kinds.get(e.atom)
    if what is None or (what in roots) != (e.window.id == root.id):
        continue
    out.write(f'{t:.1f} {name} {what} {value(e.window, e.atom)}\n')
PY
DISPLAY= XAUTHORITY=$RXAUTH python3 "$OUT/watch.py" R "$RX" "$idr" "$OUT/watch.log" 2>"$OUT/watch.r.err" & WR=$!; PIDS="$PIDS $WR"
env -u XAUTHORITY -u DISPLAY python3 "$OUT/watch.py" B "$BD" "$idb" "$OUT/watch.log" 2>"$OUT/watch.b.err" & WB=$!; PIDS="$PIDS $WB"
sleep 0.5

PASS=0 FAIL=0
check() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "ok   $1: $2"; else FAIL=$((FAIL+1)); echo "FAIL $1: B [$2] R [$3]"; fi; }
rootval() { if [ -n "$2" ]; then DISPLAY=$1 XAUTHORITY=$2 xprop -root _NET_SHOWING_DESKTOP 2>/dev/null; else DISPLAY=$1 xprop -root _NET_SHOWING_DESKTOP 2>/dev/null; fi | sed 's/^[^=]*= *//'; }
hidden() { local s; if [ -n "$2" ]; then s=$(DISPLAY=$1 XAUTHORITY=$2 xprop -id "$3" _NET_WM_STATE 2>/dev/null); else s=$(DISPLAY=$1 xprop -id "$3" _NET_WM_STATE 2>/dev/null); fi
  [[ "$s" == *_NET_WM_STATE_HIDDEN* ]] && echo hidden || echo shown; }
wmstate() { if [ -n "$2" ]; then DISPLAY=$1 XAUTHORITY=$2 xprop -id "$3" WM_STATE 2>/dev/null; else DISPLAY=$1 xprop -id "$3" WM_STATE 2>/dev/null; fi | sed -n 's/.*window state: *//p'; }
# kinds LABEL HIDE: each kind's _NET_WM_STATE_HIDDEN and WM_STATE (the override-redirect window has neither) and
# whether the desktop shows it, B against R; and R's against the step: the kinds in HIDE hidden, the others shown
kinds() {
  local label=$1 hide=" $2 " k d sb sr want
  d=$(desk)
  for k in $LIVE; do
    sb=$(awk -v k=$k '$1 == "B" && $2 == k {print ($3 ? "shown" : "hidden")}' <<<"$d")
    sr=$(awk -v k=$k '$1 == "R" && $2 == k {print ($3 ? "shown" : "hidden")}' <<<"$d")
    if [ "$k" != or ]; then
      sb="$(hidden "$BD" "" "${KB[$k]}") $(wmstate "$BD" "" "${KB[$k]}") $sb"
      sr="$(hidden "$RX" "$RXAUTH" "${KR[$k]}") $(wmstate "$RX" "$RXAUTH" "${KR[$k]}") $sr"
    fi
    check "$label: $k (HIDDEN, WM_STATE, on the desktop)" "$sb" "$sr"
    [[ "$hide" == *" $k "* ]] && want=hidden || want=shown
    if [ "${sr##* }" != "$want" ]; then FAIL=$((FAIL+1)); echo "FAIL $label: R's $k is ${sr##* } on the desktop, the step wants $want"; fi
  done
}
# step LABEL EXPECTED_ROOT [HIDE]: B against R, and R against what the step must have done (HIDE: the kinds R
# hides on the desktop then)
step() {
  local label=$1 want=$2 rb rr
  rb=$(rootval "$BD" ""); rr=$(rootval "$RX" "$RXAUTH")
  check "$label: root _NET_SHOWING_DESKTOP" "$rb" "$rr"
  if [ "$rr" != "$want" ]; then FAIL=$((FAIL+1)); echo "FAIL $label: R's _NET_SHOWING_DESKTOP is [$rr], the step wants [$want]"; fi
  check "$label: xlogo _NET_WM_STATE_HIDDEN" "$(hidden "$BD" "" "$idb")" "$(hidden "$RX" "$RXAUTH" "$idr")"
  check "$label: xlogo WM_STATE" "$(wmstate "$BD" "" "$idb")" "$(wmstate "$RX" "$RXAUTH" "$idr")"
  check "$label: second xlogo _NET_WM_STATE_HIDDEN" "$(hidden "$BD" "" "$i2b")" "$(hidden "$RX" "$RXAUTH" "$i2r")"
  check "$label: second xlogo WM_STATE" "$(wmstate "$BD" "" "$i2b")" "$(wmstate "$RX" "$RXAUTH" "$i2r")"
  kinds "$label" "${3:-}"
  echo "     B focus: $(DISPLAY=$BD xprop -root _NET_ACTIVE_WINDOW 2>/dev/null | sed 's/.*# *//') (xlogo $(printf '%#x' "$idb"), second $(printf '%#x' "$i2b"))"
}
superd() { python3 "$HERE/ct_input.py" keydown Super_L key d keyup Super_L >>"$OUT/input.log" 2>&1; mark keys-done; }
# wall-clock ms from bash itself (no fork; the time the watchers write too)
now_ms() { local t=${EPOCHREALTIME/[.,]/}; echo $((t / 1000)); }
mark() { echo "$(now_ms) - mark $1" >>"$OUT/watch.log"; }

echo "--- initial (two workspaces, the xlogos on 0)"
step initial 0

echo "--- Super+D: show the desktop"
mark superd-show; superd; sleep 0.8
step "Super+D show" 1 "$HIDE"
if [ "$(rootval "$RX" "$RXAUTH")" != 1 ]; then
  echo "note: the headless shell did not show the desktop on Super+D (input log: $(tail -3 "$OUT/input.log" | tr '\n' ' '))"
  echo "      shell state: $(pstate)"
fi
echo "--- Super+D again: unshow"
mark superd-unshow; superd; sleep 0.8
step "Super+D unshow" 0

echo "--- workspace switches between workspaces whose flags differ"
mark ws-show; superd; sleep 0.8
step "shown on 0" 1 "$HIDE"
mark ws-to-1; probe SetActive 1 >/dev/null; sleep 0.8
step "switched to 1 (not shown there)" 0 "$HIDE"
mark ws-to-0; probe SetActive 0 >/dev/null; sleep 0.8
step "back on 0 (still shown)" 1 "$HIDE"
mark ws-unshow; superd; sleep 0.8
step "unshown on 0" 0

echo "--- an X client's _NET_SHOWING_DESKTOP on R"
mark r-show; DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$OUT/xreq.py" 1; sleep 0.8
step "R message show" 1 "$HIDE"
mark r-unshow; DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$OUT/xreq.py" 0; sleep 0.8
step "R message unshow" 0

echo "--- an X client's _NET_SHOWING_DESKTOP on B (GNOME 50.1 exports no way to show the desktop: ignored)"
mark b-show; DISPLAY=$BD python3 "$OUT/xreq.py" 1; sleep 0.8
step "B message show (ignored)" 0
mark b-unshow; DISPLAY=$BD python3 "$OUT/xreq.py" 0; sleep 0.8
step "B message unshow (ignored)" 0
n=$(grep -c "_NET_SHOWING_DESKTOP (show the desktop) is ignored" "$OUT/bridge.log")
m=$(grep -c "is ignored: the desktop offers no way to show the desktop" "$OUT/bridge.log")
if [ "$n" = 1 ] && [ "$m" = 1 ]; then PASS=$((PASS+1)); echo "ok   B message: the bridge says once that it is ignored"
else FAIL=$((FAIL+1)); echo "FAIL B message: the ignored line is there $m times (want 1)"; fi
if pstate | grep -q '"min":true'; then FAIL=$((FAIL+1)); echo "FAIL B message: a window was minimised: $(pstate)"
else PASS=$((PASS+1)); echo "ok   B message: no window minimised (not emulated)"; fi

echo "--- the window extension off and on while the desktop is shown (the flag read again at enable)"
mark ext-show; superd; sleep 0.8
step "shown before the restart" 1 "$HIDE"
mark ext-off; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test']"
t0=$(now_ms)
for i in $(seq 100); do [ "$(rootval "$BD" "")" != 1 ] && break; sleep 0.1; done
off=$(rootval "$BD" "")
echo "B's root while the extension is off ($(( $(now_ms) - t0 )) ms): [$off]"
if [[ "$off" == *"not found"* ]]; then PASS=$((PASS+1)); echo "ok   the extension went: the mirror retired _NET_SHOWING_DESKTOP"
else FAIL=$((FAIL+1)); echo "FAIL the extension went: B's _NET_SHOWING_DESKTOP is still [$off]"; fi
sleep 0.5
mark ext-on; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test', 'xwlbridge-windows@xwlbridge']"
t0=$(now_ms)
for i in $(seq 100); do [ "$(rootval "$BD" "")" = 1 ] && break; sleep 0.1; done
echo "B's _NET_SHOWING_DESKTOP back after $(( $(now_ms) - t0 )) ms"
sleep 0.5
step "after the extension came back" 1 "$HIDE"
# E9b: the extension keeps what the bridge told it on the windows across a disable (the lock screen), so the
# windows it keeps hidden with the desktop are hidden again as it comes back, before the bridge tells it again:
# with the bridge stopped meanwhile, they must be hidden as R's are
mark ext2-off; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test']"
for i in $(seq 100); do [ "$(rootval "$BD" "")" != 1 ] && break; sleep 0.1; done
sleep 0.3
kill -STOP $BPID
mark ext2-on; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test', 'xwlbridge-windows@xwlbridge']"
sleep 0.6
d=$(desk)
for k in $HIDE; do
  check "the extension back, the bridge stopped: $k on the desktop" \
    "$(awk -v k=$k '$1 == "B" && $2 == k {print ($3 ? "shown" : "hidden")}' <<<"$d")" \
    "$(awk -v k=$k '$1 == "R" && $2 == k {print ($3 ? "shown" : "hidden")}' <<<"$d")"
done
kill -CONT $BPID
for i in $(seq 100); do [ "$(rootval "$BD" "")" = 1 ] && break; sleep 0.1; done
sleep 0.5
step "after the extension came back to a stopped bridge" 1 "$HIDE"
mark ext-unshow; superd; sleep 0.8
step "unshown after the restart" 0

echo "--- the same with every ordinary window minimised (E9b-M1: a lock with the desktop shown, no window to read the flag off)"
mark ext3-min; probe MinimizeOrdinary >/dev/null; sleep 1
mark ext3-show; superd; sleep 0.8
step "shown, no ordinary window" 1 "$HIDE"
mark ext3-off; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test']"
for i in $(seq 100); do [ "$(rootval "$BD" "")" != 1 ] && break; sleep 0.1; done
sleep 0.5
mark ext3-on; gsettings set org.gnome.shell enabled-extensions "['sdprobe@test', 'xwlbridge-windows@xwlbridge']"
for i in $(seq 100); do [[ "$(rootval "$BD" "")" == [01] ]] && break; sleep 0.1; done
sleep 0.8
step "the extension back, no ordinary window" 1 "$HIDE"
mark ext3-unshow; superd; sleep 0.8
# the main window is minimised, and its transients are hidden with it
step "unshown, no ordinary window" 0 "main dialog utility toolbar menu"
mark ext3-restore; probe UnminimizeAll >/dev/null; sleep 1
step "the ordinary windows restored" 0

echo "--- windows activated while the desktop is shown (E9b): mutter leaves show-desktop mode for them"
# meta_window_activate_full -> maybe_leave_show_desktop_mode: unless the window (or, when it has a parent, an
# ancestor) is a desktop or a dock, every minimisable window on the workspace but it is minimised and the desktop
# is unshown; then the window's ancestors are unminimised. The desktop is one, so R's activation minimises B's
# windows too: R's window first, then (all restored) B's, and each side's state after its own activation must be
# the other's after its own. Before an X client's request the shell activates that side's dock dialog (a dock's
# transient: show-desktop mode stays), so the requesting app holds the keyboard on both sides: across apps, or
# with the keyboard on no window of its own, the bridge refuses a request (the documented D1). The input comes
# from one ct_input.py session here: a headless seat has a keyboard only while a session's device exists, and the
# bridge must see where the keyboard is between the keys.
mkfifo "$OUT/ct.in"
python3 "$HERE/ct_input.py" serve <"$OUT/ct.in" >"$OUT/ct.out" 2>>"$OUT/input.log" & CT=$!; PIDS="$PIDS $CT"
exec 7>"$OUT/ct.in"
for i in $(seq 100); do grep -q '^ready' "$OUT/ct.out" 2>/dev/null && break; sleep 0.1; done
ct() { local n; n=$(( $(grep -c '^ok\|^error' "$OUT/ct.out") + 1 )); echo "$*" >&7
  for i in $(seq 100); do [ "$(grep -c '^ok\|^error' "$OUT/ct.out")" -ge $n ] && break; sleep 0.05; done; }
superd() { ct keydown Super_L key d keyup Super_L; mark keys-done; }
snap() {
  local d k side id x
  d=$(desk)
  for k in $KINDS; do
    for side in R B; do
      if [ $side = R ]; then id=${KR[$k]}; else id=${KB[$k]}; fi
      x=""
      if [ "$k" != or ]; then
        if [ $side = R ]; then x="$(hidden "$RX" "$RXAUTH" "$id") $(wmstate "$RX" "$RXAUTH" "$id") "
        else x="$(hidden "$BD" "" "$id") $(wmstate "$BD" "" "$id") "; fi
      fi
      echo "$side $k $x$(awk -v s=$side -v k=$k '$1 == s && $2 == k {print ($3 ? "shown" : "hidden"), ($4 ? "minimised" : "-")}' <<<"$d")"
    done
  done
  echo "R xlogo $(hidden "$RX" "$RXAUTH" "$idr") $(wmstate "$RX" "$RXAUTH" "$idr")"
  echo "B xlogo $(hidden "$BD" "" "$idb") $(wmstate "$BD" "" "$idb")"
  echo "R sdtwo $(hidden "$RX" "$RXAUTH" "$i2r") $(wmstate "$RX" "$RXAUTH" "$i2r")"
  echo "B sdtwo $(hidden "$BD" "" "$i2b") $(wmstate "$BD" "" "$i2b")"
  echo "R root $(rootval "$RX" "$RXAUTH")"
  echo "B root $(rootval "$BD" "")"
  # the window of the kinds the desktop's keyboard is on, per side (none: no window of that side's)
  echo "R focus $(awk '$1 == "R" && $7 {k = $2} END {print k ? k : "none"}' <<<"$d")"
  echo "B focus $(awk '$1 == "B" && $7 {k = $2} END {print k ? k : "none"}' <<<"$d")"
}
side() { awk -v s=$2 -v k=$3 '$1 == s && $2 == k {$1 = ""; $2 = ""; sub(/^ +/, ""); print}' "$OUT/snap.$1"; }
x11() { [ $1 = R ] && echo true || echo false; }
# activate HOW KIND SIDE: R's or B's window of that kind activated while the desktop is shown, by HOW: x (the
# client's _NET_ACTIVE_WINDOW, source 1 and the server's time: on B, the bridge's Activate), shell
# (Main.activateWindow: a dash click, a notification) or focus (the client's own XSetInputFocus of it: no
# activation, so show-desktop mode stays)
activate() {
  local how=$1 k=$2 sd=$3 tag=$1-$2-$3 f
  # each run starts unshown (an earlier run that did not leave show-desktop mode is told apart by its own checks)
  if [ "$(rootval "$RX" "$RXAUTH")" != 0 ]; then mark $tag-reset; superd; sleep 0.8; fi
  mark $tag-show; superd; sleep 0.8
  step "shown before $sd's $k is activated ($how)" 1 "$HIDE"
  snap >"$OUT/snap.$tag-before"
  # the keyboard is on no window GNOME's own Xwayland hides with the desktop
  for f in "$(side $tag-before B focus)" "$(side $tag-before R focus)"; do
    if [[ " $HIDE " == *" $f "* ]]; then FAIL=$((FAIL+1)); echo "FAIL $tag: the keyboard is on $f, a window the desktop hides"
    else PASS=$((PASS+1)); fi
  done
  [ "$(side $tag-before B focus)" = or ] && echo "note: B's override-redirect toplevel has the keyboard while the desktop is shown (mutter's default focus; R's never does)"
  if [ $how != shell ]; then probe ActivateWindow sd-dockdialog $(x11 $sd) >/dev/null; sleep 0.5; fi
  mark $tag
  case $how in
    x) if [ $sd = R ]; then DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$OUT/xact.py" "${KR[$k]}"
       else DISPLAY=$BD python3 "$OUT/xact.py" "${KB[$k]}"; fi ;;
    shell) probe ActivateWindow "sd-$k" $(x11 $sd) >/dev/null ;;
    focus) echo "focus $k" >"$OUT/sd.dock.${sd,,}.in" ;;
  esac
  sleep 1
  snap >"$OUT/snap.$tag"
  # the shell's minimise and restore effects since the activation, per side ("SIDE fx kind:effect ...")
  probe Fx | sed -e "s/^('//" -e "s/',)$//" | tr ';' '\n' | awk -v t=$(now_ms) -v from="$(grep " - mark $tag\$" "$OUT/watch.log" | tail -1 | cut -d' ' -f1)" \
    '$1 >= from && $1 <= t && $3 ~ /^(sd-|xlogo|sdtwo)/ {sub(/^sd-/, "", $3); fx[$2] = fx[$2] " " $3 ":" $4} END {print "R fx" fx["R"]; print "B fx" fx["B"]}' >>"$OUT/snap.$tag"
  echo "$sd's $k activated ($how): $(tr '\n' ';' <"$OUT/snap.$tag")"
  mark $tag-restore; probe UnminimizeAll >/dev/null; sleep 1
}
# compare HOW KIND ROOT: each side's state after its own activation is the other's after its own; and R's is
# what mutter's source says: the root's _NET_SHOWING_DESKTOP is ROOT and the window it activated has the keyboard
compare() {
  local r=$1-$2-R b=$1-$2-B k
  for k in $KINDS xlogo sdtwo; do
    check "$1 $2: the activated side's $k after it" "$(side $b B $k)" "$(side $r R $k)"
    check "$1 $2: the other side's $k after it" "$(side $r B $k)" "$(side $b R $k)"
  done
  check "$1 $2: _NET_SHOWING_DESKTOP after it, the activated side's root" "$(side $b B root)" "$(side $r R root)"
  check "$1 $2: ... the other side's root" "$(side $r B root)" "$(side $b R root)"
  check "$1 $2: the keyboard after it (the activated side's window)" "$(side $b B focus)" "$(side $r R focus)"
  # the minimise and restore animations the shell played for it, by kind (sorted: one frame's order is mutter's)
  srt() { tr ' ' '\n' | sort | tr '\n' ' ' | sed 's/^ *//; s/ *$//'; }
  check "$1 $2: the effects played on the activated side's windows" "$(side $b B fx | srt)" "$(side $r R fx | srt)"
  check "$1 $2: ... and on the other side's" "$(side $r B fx | srt)" "$(side $b R fx | srt)"
  if [ "$(side $r R root) $(side $r R focus)" != "$3 $2" ]; then
    FAIL=$((FAIL+1)); echo "FAIL $1 $2: R's is not what mutter's source says: root $(side $r R root), keyboard $(side $r R focus), $2 $(side $r R $2)"
  else PASS=$((PASS+1)); echo "ok   $1 $2: R's root is $3 and its $2 has the keyboard ($(side $r R $2))"; fi
}
# the dock's skip-taskbar window through the client's _NET_ACTIVE_WINDOW (no parent: the window list's exemption
# is its own), the skip-taskbar window's dialog through the shell (the exemption is its parent's), a dialog of the
# main window through the shell (no exemption on either), and the client's own XSetInputFocus of the dock's
# skip-taskbar window (mutter keeps a hidden X window mapped, so on R the X focus moves there; no activation)
for t in "x dockskip 0" "shell skipdialog 0" "shell dialog 0" "focus dockskip 1"; do
  set -- $t
  activate $1 $2 R
  activate $1 $2 B
  compare $1 $2 $3
done
[ "$(rootval "$RX" "$RXAUTH")" != 0 ] && { mark act-unshow; superd; sleep 0.8; }

echo "--- measured, not checked (a known gap): a dock's new dialog maps while the desktop is shown"
# mutter leaves show-desktop mode for a window that maps unless it is a desktop component
# (maybe_leave_show_desktop_mode in meta_window_constructed): on R a dock's dialog is one (its parent), so the mode
# stays; the bridge's toplevel is constructed (at get_toplevel) before its parent and tag are known, so on B the
# mode is left and the rest of the workspace minimised. R first, then B; the last steps of the run.
for sd in R B; do
  mark gap-$sd-show; superd; sleep 0.8
  mark gap-$sd; echo "dialog dock" >"$OUT/sd.dock.${sd,,}.in"; sleep 1.2
  echo "measured on $sd: root _NET_SHOWING_DESKTOP $(rootval "$RX" "$RXAUTH"), main minimised: $(desk | awk -v s=$sd '$1 == s && $2 == "main" {print $4 ? "yes" : "no"}'), its new dialog on the desktop: $(desk | awk -v s=$sd '$1 == s && $2 == "new" {print $3 ? "shown" : "hidden"}')"
  mark gap-$sd-restore; probe UnminimizeAll >/dev/null; sleep 0.5
  [ "$(rootval "$RX" "$RXAUTH")" != 0 ] && { superd; sleep 0.8; }
done
exec 7>&-
mark end; sleep 0.3
kill $WR $WB 2>/dev/null

echo "--- the watcher: root writes and B's delay after R"
echo "mutter's showing-desktop-changed (real ms, active workspace, the event in progress): $(probe Log)"
for f in "$OUT"/watch.r.err "$OUT"/watch.b.err; do [ -s "$f" ] && { echo "watcher errors ($f):"; tail -8 "$f"; }; done
echo "watcher lines: $(wc -l <"$OUT/watch.log"), events: $(grep -vc ' - ' "$OUT/watch.log")"
probe Vis | sed -e "s/^('//" -e "s/',)$//" | tr ';' '\n' >"$OUT/vis.log"
python3 - "$OUT/watch.log" "$OUT/vis.log" <<'PY'
import sys
rows = [l.split() for l in open(sys.argv[1]) if l.strip()]
marks = [(float(r[0]), r[3]) for r in rows if r[1] == '-']
steps = [(t, n) for t, n in marks if n != 'keys-done']
# each side's changes only (a _NET_WM_STATE rewrite that keeps HIDDEN as it was is no change here)
ev, last = [], {}
for r in rows:
    if r[1] == '-':
        continue
    t, s, w, v = float(r[0]), r[1], r[2], r[3]
    if w not in ('root', 'current') and last.get((s, w)) == v:
        continue
    last[(s, w)] = v
    ev.append((t, s, w, v))
def seg(t):
    name = 'start'
    for tm, n in steps:
        if tm <= t:
            name = n
    return name
t0 = marks[0][0] if marks else 0
print('timeline (ms from the first mark): ' + ' '.join(
    f'[{n}]@{t - t0:.0f}' if s == '-' else f'{s}:{n}{v}@{t - t0:.0f}'
    for t, s, n, v in sorted([(t, '-', n, '') for t, n in marks] +
                             [(t, s, w if w != 'root' else '', v) for t, s, w, v in ev
                              if w in ('root', 'current', 'active') and (s == 'R' or w == 'root')])))
fail = 0
# the root property: as many writes on B as on R before the extension restart (only when it changes)
upto = next((t for t, n in steps if n == 'ext-off'), float('inf'))
rw = [e for e in ev if e[2] == 'root' and e[1] == 'R' and e[0] < upto]
bw = [e for e in ev if e[2] == 'root' and e[1] == 'B' and e[0] < upto]
print(f'root _NET_SHOWING_DESKTOP writes before the restart: R {len(rw)} B {len(bw)}')
print('  R: ' + ' '.join(f'{seg(t)}={v}' for t, _, _, v in rw))
print('  B: ' + ' '.join(f'{seg(t)}={v}' for t, _, _, v in bw))
if not rw or len(rw) != len(bw) or [v for *_, v in rw] != [v for *_, v in bw]:
    fail = 1
    print('FAIL B does not write the root property as R does')
else:
    print('ok   B writes the root property exactly when R does')
# each step changed the root on both displays as it should, and nothing else changed it (a step whose
# check would pass on a state left by an earlier step would prove nothing)
want = {'superd-show': ['1'], 'superd-unshow': ['0'], 'ws-show': ['1'], 'ws-to-1': ['0'], 'ws-to-0': ['1'],
        'ws-unshow': ['0'], 'r-show': ['1'], 'r-unshow': ['0'], 'b-show': [], 'b-unshow': [],
        'ext-show': ['1'], 'ext-off': {'R': [], 'B': ['none']}, 'ext-on': {'R': [], 'B': ['1']}, 'ext-unshow': ['0'],
        'ext2-off': {'R': [], 'B': ['none']}, 'ext2-on': {'R': [], 'B': ['1']},
        'ext3-min': [], 'ext3-show': ['1'], 'ext3-off': {'R': [], 'B': ['none']}, 'ext3-on': {'R': [], 'B': ['1']},
        'ext3-unshow': ['0'], 'ext3-restore': [],
        'end': []}
# E9b's activations: each shows the desktop, and the activation leaves show-desktop mode (a focus does not:
# the next run's reset unshows it)
for how, kind in (('x', 'dockskip'), ('shell', 'skipdialog'), ('shell', 'dialog'), ('focus', 'dockskip')):
    for sd in 'RB':
        tag = f'{how}-{kind}-{sd}'
        want.update({f'{tag}-show': ['1'], tag: [] if how == 'focus' else ['0'], f'{tag}-restore': []})
        if how == 'focus' and sd == 'B':
            want[f'{tag}-reset'] = ['0']
want['act-unshow'] = ['0']
skip = {f'gap-{sd}{x}' for sd in 'RB' for x in ('-show', '', '-restore')}
for i, (t, n) in enumerate(steps):
    end = steps[i + 1][0] if i + 1 < len(steps) else float('inf')
    if n in skip:
        continue
    for side in ('R', 'B'):
        got = [v for u, s, w, v in ev if s == side and w == 'root' and t <= u < end]
        exp = want.get(n, [])
        exp = exp[side] if isinstance(exp, dict) else exp
        if got != exp:
            fail = 1
            print(f'FAIL step {n}: {side} root changes {got}, want {exp}')
# each change on R, and the same change on B in that step (negative: B was first)
for what in ('root', 'hidden', 'wm_state'):
    lat = []
    rs = [(t, v) for t, s, w, v in ev if s == 'R' and w == what]
    for i, (t, v) in enumerate(rs):
        end = rs[i + 1][0] if i + 1 < len(rs) else float('inf')
        nxt = [u for u, s2, w2, v2 in ev if s2 == 'B' and w2 == what and v2 == v and t - 300 <= u < end]
        lat.append((seg(t), v, round(nxt[0] - t, 1) if nxt else 'none'))
    print(f'{what}: B after R (ms; step=value:delay): ' + ' '.join(f'{n}={v}:{d}' for n, v, d in lat))
# E9b: what the user sees: each kind's window actor hidden or shown on B after R's of the same kind, in the
# steps where both changed (the kinds the bridge hides with the extension's inhibit among them)
vis = []
for l in open(sys.argv[2]):
    w = l.split()
    if len(w) == 4 and w[2].startswith('sd-'):
        vis.append((float(w[0]), w[1], w[2][3:], w[3]))
for kinds in (('splash', 'skip', 'skipdialog', 'lone', 'dockskip'), ('main', 'dialog', 'utility')):
    rows = []
    for i, (t, n) in enumerate(steps):
        end = steps[i + 1][0] if i + 1 < len(steps) else float('inf')
        for k in kinds:
            r = [(u, v) for u, s, kk, v in vis if s == 'R' and kk == k and t <= u < end]
            b = [(u, v) for u, s, kk, v in vis if s == 'B' and kk == k and t <= u < end]
            if r and b and r[0][1] == b[0][1]:
                rows.append(f'{n}:{k}={"shown" if r[0][1] == "1" else "hidden"}:{b[0][0] - r[0][0]:.1f}')
    print(f'desktop: B window after R window (ms; step:kind=state:delay), {"/".join(kinds)}: ' + ' '.join(rows))
# the extension off and on while the desktop is shown: how long B's kinds the extension hides were on screen
# after it came back (it gives the inhibit back when it is turned off; the lock screen covers that time)
on = next(((t, steps[i + 1][0] if i + 1 < len(steps) else float('inf')) for i, (t, n) in enumerate(steps)
           if n == 'ext-on'), None)
if on is not None:
    back = [(u - on[0], kk) for u, s, kk, v in vis if s == 'B' and v == '0' and on[0] <= u < on[1]
            and kk in ('splash', 'skip', 'skipdialog', 'lone', 'dockskip')]
    print('the extension back: B\'s kept-hidden windows hidden again after (ms): ' +
          ' '.join(f'{k}={d:.1f}' for d, k in back))
sys.exit(fail)
PY
if [ $? = 0 ]; then PASS=$((PASS+1)); else FAIL=$((FAIL+1)); fi

echo "run_show_desktop.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -40; echo "--- shell state: $(pstate)"; }
[ $FAIL -eq 0 ]
