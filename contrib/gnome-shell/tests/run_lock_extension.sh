#!/bin/bash
# The lock-screen extension (../xwlbridge-lockscreen@xwlbridge) in a headless gnome-shell, and the bridge given as $1
# with it. A headless shell has no screen shield, so the driver (lock_extension.py) plays its part: it pushes and pops the
# session mode "unlock-dialog", which is what locks remote access and disables extensions, and sends ActiveChanged.
# All of the rest is gnome-shell's and mutter's own (the shell is told that it isn't headless, or it would not inhibit).
#
#   ext     the extension alone, with others before and after it in gnome-shell's order, one of them slow to enable
#   mode    the same with others that a session mode turns on, as Ubuntu's own are, and not the user's settings
#   new     the bridge with it; it was turned on last, so gnome-shell takes it down and up again at every lock
#   none    the same without it
#
#   docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
#     dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_lock_extension.sh /xwlbridge [PART...]
#
# ext and mode need no bridge and no PipeWire, and run on GNOME 46 too. LOCKEXT=dir tests another copy of the extension;
# OUT=dir keeps the logs there. Exit status: 0 when every check passed, 1 when one failed, 2 when it can't run here.
# SPDX-License-Identifier: MIT
set -u
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$HERE/xsockets.sh"
BRIDGE=${1:?usage: run_lock_extension.sh /path/to/xwlbridge [ext|mode|new|none ...]}; shift
PARTS=${*:-ext mode new none}; LOCKEXT=${LOCKEXT:-$HERE/../xwlbridge-lockscreen@xwlbridge}
case " $PARTS " in *" new "*|*" none "*) B=1;; *) B=;; esac
need="gnome-shell gdbus python3"; [ -z "$B" ] || need="$need Xvfb xwd pipewire wireplumber"
for t in $need; do
  command -v $t >/dev/null || { echo "run_lock_extension.sh: $t is not installed here" >&2; exit 2; }
done
[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || { echo "run_lock_extension.sh: no session bus: run it under dbus-run-session" >&2; exit 2; }
if gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
     --method org.freedesktop.DBus.NameHasOwner org.gnome.Shell 2>/dev/null | grep -q true; then
  echo "run_lock_extension.sh: a gnome-shell already runs on this session bus: refusing (use a scratch session)" >&2; exit 2
fi
export HOME=$(mktemp -d) XDG_RUNTIME_DIR=$(mktemp -d) PYTHONDONTWRITEBYTECODE=1; chmod 700 "$XDG_RUNTIME_DIR"
export OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT"; unset WAYLAND_DISPLAY DISPLAY
PIDS=""; trap 'kill $PIDS 2>/dev/null; rm -rf "$HOME" "$XDG_RUNTIME_DIR"' EXIT
EX=$HOME/.local/share/gnome-shell/extensions; mkdir -p "$EX"
ext() { # ext UUID MODES: a test extension; its code comes on stdin
  mkdir -p "$EX/$1"; cat >"$EX/$1/extension.js"
  echo "{\"uuid\": \"$1\", \"name\": \"$1\", \"description\": \"test\", \"shell-version\": [\"46\", \"47\", \"48\", \"49\", \"50\"], \"session-modes\": [$2]}" >"$EX/$1/metadata.json"
}
ext probe@test '"user", "unlock-dialog"' <<'J'
// org.xwlbridge.LockProbe.Eval(code) -> JSON, run in the shell; T.handles: the running remote-access sessions
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
const XML = '<node><interface name="org.xwlbridge.LockProbe"><method name="Eval"><arg type="s" direction="in"/><arg type="s" direction="out"/></method></interface></node>';
export default class {
    enable() {
        const T = globalThis.lockTest = {handles: [], slow: 0, release: () => {}};
        global.backend.is_headless = () => false;
        global.backend.get_remote_access_controller().connect('new-handle', (_c, h) => {
            T.handles.push(h);
            h.connect('stopped', () => (T.handles = T.handles.filter(x => x !== h)));
        });
        const run = code => JSON.stringify(new Function('Main', 'Gio', 'GLib', 'T', code)(Main, Gio, GLib, T) ?? null);
        this._o = Gio.DBusExportedObject.wrapJSObject(XML, {Eval: run});
        this._o.export(Gio.DBus.session, '/org/xwlbridge/LockProbe');
        this._id = Gio.bus_own_name(Gio.BusType.SESSION, 'org.xwlbridge.LockProbe', 0, null, null, null);
    }

    disable() {} // (always first in the order, and for the lock screen: nothing disables it)
}
J
for n in a b; do ext user-$n@test '"user"' <<<'export default class { enable() {} disable() {} }'; done
mkdir -p "$HOME/data/gnome-shell/modes"; export XDG_DATA_DIRS=$HOME/data:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}
echo '{"parentMode": "user", "enabledExtensions": ["user-a@test", "user-b@test"]}' >"$HOME/data/gnome-shell/modes/locktest.json"
ext slow@test '"user", "unlock-dialog"' <<'J'
// its enable() takes T.slow ms, or with -1 until T.release()
import GLib from 'gi://GLib';
export default class {
    async enable() {
        const T = globalThis.lockTest;
        if (T?.slow)
            await new Promise(done => (T.slow < 0 ? (T.release = done) : GLib.timeout_add(0, T.slow, () => done())));
    }

    disable() {}
}
J
DBUS_SYSTEM_BUS_ADDRESS=$(dbus-daemon --session --fork --print-address | head -1); export DBUS_SYSTEM_BUS_ADDRESS
dbus-update-activation-environment HOME XDG_RUNTIME_DIR
gsettings set org.gnome.shell disable-user-extensions false
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
if [ -n "$B" ]; then
  pipewire >"$OUT/pipewire.log" 2>&1 & PIDS="$PIDS $!"
  for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
  wireplumber >"$OUT/wireplumber.log" 2>&1 & PIDS="$PIDS $!"
fi
rc=0
for part in $PARTS; do
  rm -rf "$EX/xwlbridge-lockscreen@xwlbridge"; cp -r "$LOCKEXT" "$EX/xwlbridge-lockscreen@xwlbridge"
  gsettings set org.gnome.shell enabled-extensions "['probe@test']"
  mode=user; [ "$part" = mode ] && mode=locktest
  gnome-shell --headless --mode=$mode --wayland --no-x11 --virtual-monitor 1280x720 >"$OUT/shell.$part.log" 2>&1 & SPID=$!; PIDS="$PIDS $SPID"
  for i in $(seq 300); do
    gdbus call --session -d org.xwlbridge.LockProbe -o /org/xwlbridge/LockProbe -m org.xwlbridge.LockProbe.Eval 'return 1' >/dev/null 2>&1 && break
    sleep 0.1
  done
  echo "== $part"; BRIDGE=$BRIDGE WAYLAND_DISPLAY=wayland-0 XDG_SESSION_TYPE=wayland python3 "$HERE/lock_extension.py" "$part" || rc=1
  kill "$SPID" 2>/dev/null; wait "$SPID" 2>/dev/null
done
exit $rc
