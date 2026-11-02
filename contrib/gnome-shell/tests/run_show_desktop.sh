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
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_show_desktop.sh /xwlbridge
#
# OUT=dir keeps the logs there. Exit status: 0 when every check passed.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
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
 <method name="State"><arg type="s" direction="out"/></method>
 <method name="Introspect"><arg type="s" direction="out"/></method>
 <method name="Log"><arg type="s" direction="out"/></method>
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
    disable() {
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
    State() {
        const wm = global.workspace_manager;
        return JSON.stringify({
            starting: Main.layoutManager._startingUp, overview: Main.overview.visible,
            active: wm.get_active_workspace_index(),
            windows: global.display.list_all_windows().map(w => ({
                cls: w.get_wm_class(), x11: w.get_client_type() === Meta.WindowClientType.X11,
                ws: w.get_workspace()?.index() ?? -1, min: w.minimized,
                showing: w.showing_on_its_workspace(),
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
rm -f /tmp/.X11-unix/X* 2>/dev/null
ls /tmp/.X11-unix 2>/dev/null | sort >"$OUT/x11.before"
gnome-shell --headless --wayland --virtual-monitor 1280x720 >"$OUT/shell.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland
for i in $(seq 100); do gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus \
  -m org.freedesktop.DBus.GetNameOwner org.xwlbridge.Windows >/dev/null 2>&1 && break; sleep 0.1; done
RX=""
for i in $(seq 100); do
  RX=$(comm -13 "$OUT/x11.before" <(ls /tmp/.X11-unix 2>/dev/null | sort) | grep -oE '^X[0-9]+$' | head -1 | tr -d X)
  [ -n "$RX" ] && { RX=:$RX; break; }
  sleep 0.1
done
RXAUTH=$(ls "$XDG_RUNTIME_DIR"/.mutter-Xwaylandauth.* 2>/dev/null | head -1)
BD=20
while [ -e "/tmp/.X11-unix/X$BD" ]; do BD=$((BD+1)); done
BD=:$BD
"$BRIDGE" -verbose -engine xvnc -display "${BD#:}" -backend gnome -showwindows -nowrap >"$OUT/bridge.log" 2>&1 & PIDS="$PIDS $!"
for i in $(seq 150); do [ -S "/tmp/.X11-unix/X${BD#:}" ] && break; sleep 0.1; done; sleep 2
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
# step LABEL EXPECTED_ROOT: B against R, and R against what the step must have done
step() {
  local label=$1 want=$2 rb rr
  rb=$(rootval "$BD" ""); rr=$(rootval "$RX" "$RXAUTH")
  check "$label: root _NET_SHOWING_DESKTOP" "$rb" "$rr"
  if [ "$rr" != "$want" ]; then FAIL=$((FAIL+1)); echo "FAIL $label: R's _NET_SHOWING_DESKTOP is [$rr], the step wants [$want]"; fi
  check "$label: xlogo _NET_WM_STATE_HIDDEN" "$(hidden "$BD" "" "$idb")" "$(hidden "$RX" "$RXAUTH" "$idr")"
  check "$label: xlogo WM_STATE" "$(wmstate "$BD" "" "$idb")" "$(wmstate "$RX" "$RXAUTH" "$idr")"
  check "$label: second xlogo _NET_WM_STATE_HIDDEN" "$(hidden "$BD" "" "$i2b")" "$(hidden "$RX" "$RXAUTH" "$i2r")"
  check "$label: second xlogo WM_STATE" "$(wmstate "$BD" "" "$i2b")" "$(wmstate "$RX" "$RXAUTH" "$i2r")"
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
step "Super+D show" 1
if [ "$(rootval "$RX" "$RXAUTH")" != 1 ]; then
  echo "note: the headless shell did not show the desktop on Super+D (input log: $(tail -3 "$OUT/input.log" | tr '\n' ' '))"
  echo "      shell state: $(pstate)"
fi
echo "--- Super+D again: unshow"
mark superd-unshow; superd; sleep 0.8
step "Super+D unshow" 0

echo "--- workspace switches between workspaces whose flags differ"
mark ws-show; superd; sleep 0.8
step "shown on 0" 1
mark ws-to-1; probe SetActive 1 >/dev/null; sleep 0.8
step "switched to 1 (not shown there)" 0
mark ws-to-0; probe SetActive 0 >/dev/null; sleep 0.8
step "back on 0 (still shown)" 1
mark ws-unshow; superd; sleep 0.8
step "unshown on 0" 0

echo "--- an X client's _NET_SHOWING_DESKTOP on R"
mark r-show; DISPLAY=$RX XAUTHORITY=$RXAUTH python3 "$OUT/xreq.py" 1; sleep 0.8
step "R message show" 1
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
step "shown before the restart" 1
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
step "after the extension came back" 1
mark ext-unshow; superd; sleep 0.8
step "unshown after the restart" 0
mark end; sleep 0.3
kill $WR $WB 2>/dev/null

echo "--- the watcher: root writes and B's delay after R"
echo "mutter's showing-desktop-changed (real ms, active workspace, the event in progress): $(probe Log)"
for f in "$OUT"/watch.r.err "$OUT"/watch.b.err; do [ -s "$f" ] && { echo "watcher errors ($f):"; tail -8 "$f"; }; done
echo "watcher lines: $(wc -l <"$OUT/watch.log"), events: $(grep -vc ' - ' "$OUT/watch.log")"
python3 - "$OUT/watch.log" <<'PY'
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
        'end': []}
for i, (t, n) in enumerate(steps):
    end = steps[i + 1][0] if i + 1 < len(steps) else float('inf')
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
sys.exit(fail)
PY
if [ $? = 0 ]; then PASS=$((PASS+1)); else FAIL=$((FAIL+1)); fi

echo "run_show_desktop.sh: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ] || { echo "--- bridge log (tail)"; grep -iv 'cursor\|pointer' "$OUT/bridge.log" | cut -c1-300 | tail -40; echo "--- shell state: $(pstate)"; }
[ $FAIL -eq 0 ]
