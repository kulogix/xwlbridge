#!/usr/bin/env python3
# The X application of run_tray_balloons.sh: a tray icon that sends balloon messages and takes them back, and the
# checks of what GNOME Shell makes of them. DISPLAY is the bridge's display; the shell runs with --unsafe-mode.
# SPDX-License-Identifier: MIT
#
# The messages are those of GTK's gtktrayicon-x11.c and Tk's tkUnixSysTray.c: each goes to the tray's window with the
# icon as its window. SYSTEM_TRAY_BEGIN_MESSAGE (1) has the timeout, the length and the message's id; the text
# follows in _NET_SYSTEM_TRAY_MESSAGE_DATA messages of 20 bytes; SYSTEM_TRAY_CANCEL_MESSAGE (2) has the id alone.
import json
import sys
import time

import gi
gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib
from Xlib import X, display
from Xlib.protocol import event

DOCK, BEGIN, CANCEL = 0, 1, 2
OPCODE, TEXT = '_NET_SYSTEM_TRAY_OPCODE', '_NET_SYSTEM_TRAY_MESSAGE_DATA'
PASS = FAIL = 0


def check(name, got, want):
    global PASS, FAIL
    if got == want:
        PASS += 1
        print(f'ok   {name}', flush=True)
    else:
        FAIL += 1
        print(f'FAIL {name}: got {got!r}, want {want!r}', flush=True)


def until(seconds, what):
    """Waits up to `seconds` for what() to be true; its last value."""
    end = time.monotonic() + seconds
    while not (value := what()) and time.monotonic() < end:
        time.sleep(0.05)
    return value


class Shell:
    """GNOME Shell's side: every notification that comes and goes, from its message tray."""

    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.eval('''(() => {
            globalThis.balloonLog = [];
            const {GLib} = imports.gi;
            const log = (what, n, why) => balloonLog.push({at: GLib.get_monotonic_time() / 1000, what, body: n.body,
                title: n.title, why, source: n.source?.title ?? null, app: n.source?.app?.get_id() ?? null});
            Main.messageTray.connect('source-added', (_t, source) => source.connect('notification-added', (_s, n) => {
                log('shown', n, 0);
                n.connect('destroy', (_n, why) => log('gone', n, why));
            }));
            return true; })()''')

    def eval(self, code):
        ok, value = self.bus.call_sync('org.gnome.Shell', '/org/gnome/Shell', 'org.gnome.Shell', 'Eval',
                                       GLib.Variant('(s)', (code,)), None, Gio.DBusCallFlags.NONE, 20000, None).unpack()
        if not ok:
            sys.exit(f'tray_balloons.py: gnome-shell: {value}')
        return json.loads(value) if value else None

    def log(self):
        return self.eval('globalThis.balloonLog')

    def up(self):
        """The texts of the notifications that are there now, oldest first."""
        texts = []
        for e in self.log():
            if e['what'] == 'shown':
                texts.append(e['body'])
            elif e['body'] in texts:
                texts.remove(e['body'])
        return texts

    def shown(self, text):
        """The notification with this text, once it was shown."""
        return until(20, lambda: next((e for e in self.log() if e['what'] == 'shown' and e['body'] == text), None))

    def lived(self, text):
        """How long it was there, in ms; None: it still is."""
        log = self.log()
        came = next(e['at'] for e in log if e['what'] == 'shown' and e['body'] == text)
        gone = [e['at'] for e in log if e['what'] == 'gone' and e['body'] == text]
        return round(gone[0] - came, 1) if gone else None

    def windows(self):
        return self.eval('global.get_window_actors().map(a => a.meta_window.get_title())')


class App:
    """The X application: one tray icon, and a window when asked."""

    def __init__(self, name):
        self.d = display.Display()
        self.root = self.d.screen().root
        self.name = name
        self.icon = self.window(22, 22, name)
        info = self.d.intern_atom('_XEMBED_INFO')
        self.icon.change_property(info, info, 32, [0, 1])
        selection = self.d.intern_atom('_NET_SYSTEM_TRAY_S0')
        self.tray = until(30, lambda: self.d.get_selection_owner(selection))
        if not self.tray:
            sys.exit('tray_balloons.py: no tray on the display')
        self.send(OPCODE, 32, [X.CurrentTime, DOCK, self.icon.id, 0, 0], self.tray)
        docked = until(20, lambda: self.icon.query_tree().parent != self.root)
        check('the icon is docked', docked, True)

    def window(self, width, height, name):
        s = self.d.screen()
        w = self.root.create_window(60, 60, width, height, 0, s.root_depth, background_pixel=s.white_pixel)
        w.set_wm_name(name)
        w.set_wm_class(name, name)
        return w

    def send(self, atom, fmt, data, window=None):
        e = event.ClientMessage(window=window or self.icon, client_type=self.d.intern_atom(atom), data=(fmt, data))
        self.d.send_event(self.tray, e, event_mask=0)
        self.d.sync()

    def begin(self, number, length, timeout=5000):
        self.send(OPCODE, 32, [X.CurrentTime, BEGIN, timeout, length, number])

    def text(self, text, atom=TEXT):
        data = text.encode()
        for i in range(0, len(data), 20):
            self.send(atom, 8, data[i:i + 20].ljust(20, b'\0'))

    def balloon(self, number, text):
        self.begin(number, len(text.encode()))
        self.text(text)

    def cancel(self, number):
        self.send(OPCODE, 32, [X.CurrentTime, CANCEL, number, 0, 0])


def cancels(shell, app, first):
    """Balloons `first` and the two after it, taken back by their ids."""
    a, b, c = (f'balloon number {first + i}, longer than one message' for i in range(3))
    app.balloon(first, a)
    app.balloon(first + 1, b)
    shell.shown(b)
    app.cancel(first + 90)      # an id it never used
    app.cancel(first)
    until(5, lambda: a not in shell.up())
    time.sleep(1)
    check('a cancel closes the balloon with its id, and no other', shell.up(), [b])
    # the id of the shown one, while the next is on its way
    app.begin(first + 2, len(c))
    app.text(c[:20])
    app.cancel(first + 1)
    app.text(c[20:])
    shell.shown(c)
    until(5, lambda: b not in shell.up())
    check('...also while the next one is on its way, which then comes whole', shell.up(), [c])
    app.cancel(first + 2)
    until(5, lambda: not shell.up())
    check('...and that one is taken back too', shell.up(), [])


def main():
    shell = Shell()
    app = App('balloonapp')
    stay = 4

    text = 'without a window: Grüße, längerer Text'
    app.balloon(1, text)
    e = shell.shown(text)
    check('no window shown: a balloon is a notification with the icon\'s name', e and e['title'], app.name)
    time.sleep(stay)
    check(f'...and still there {stay} s later (None; else the ms it was there)', e and shell.lived(text), None)
    app.cancel(1)
    until(5, lambda: not shell.up())
    check('...until the app takes it back', shell.up(), [])
    cancels(shell, app, 2)

    # taken back before it is whole: nothing is shown, and the next one is not touched
    app.begin(10, 60)
    app.text('the first half of it')
    app.cancel(10)
    app.text('the rest, too late: 40 bytes of text....')
    app.balloon(11, 'the one after it')
    shell.shown('the one after it')
    check('a balloon cancelled halfway shows nothing', shell.up(), ['the one after it'])
    app.cancel(11)
    # a client that sends the text with the opcode's message type
    app.begin(12, 45)
    app.text('text that is sent with the opcode type: 45 b.', OPCODE)
    e = shell.shown('text that is sent with the opcode type: 45 b.')
    check('text sent with the opcode type is text', bool(e), True)
    app.cancel(12)
    until(5, lambda: not shell.up())

    window = app.window(300, 200, 'balloonapp window')
    window.map()
    app.d.sync()
    check('the app\'s window is shown', until(20, lambda: 'balloonapp window' in shell.windows()), True)
    until(10, lambda: shell.eval('imports.gi.Shell.WindowTracker.get_default().get_app_from_pid('
                                 'global.get_window_actors().map(a => a.meta_window)'
                                 '.find(w => w.get_title() === "balloonapp window").get_pid()) !== null'))
    text = 'with a window: a second long text of a balloon'
    app.balloon(20, text)
    e = shell.shown(text)
    print(f'     GNOME Shell shows it as one of {e and e["app"]} ({e and e["source"]})')
    check('with a window shown: GNOME knows an app for the balloon', bool(e and e['app']), True)
    time.sleep(stay)
    check(f'...and it is still there {stay} s later (None; else the ms it was there)', e and shell.lived(text), None)
    app.cancel(20)
    until(5, lambda: not shell.up())
    check('...until the app takes it back', shell.up(), [])
    cancels(shell, app, 21)

    text = 'a balloon of an app that ends'
    app.balloon(30, text)
    shell.shown(text)
    window.destroy()
    app.d.close()
    time.sleep(2)
    check('the balloon stays when the app ends', shell.lived(text), None)
    for e in shell.log():
        print('    ', json.dumps(e, ensure_ascii=False))
    print(f'{PASS} passed, {FAIL} failed')
    return 1 if FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
