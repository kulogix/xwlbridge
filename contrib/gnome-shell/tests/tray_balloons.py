#!/usr/bin/env python3
# The X application of run_tray_balloons.sh: a tray icon that sends balloon messages and takes them back, and the
# checks of what GNOME Shell makes of them. DISPLAY is the bridge's display; the shell runs with --unsafe-mode.
# SPDX-License-Identifier: MIT
#
# The messages are those of GTK's gtktrayicon-x11.c and Tk's tkUnixSysTray.c: each goes to the tray's window with the
# icon as its window. SYSTEM_TRAY_BEGIN_MESSAGE (1) has the timeout, the length and the message's id; the text
# follows in _NET_SYSTEM_TRAY_MESSAGE_DATA messages of 20 bytes; SYSTEM_TRAY_CANCEL_MESSAGE (2) has the id alone.
import json
import os
import signal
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
                title: n.title, why, source: n.source?.title ?? null, app: n.source?.app?.get_id() ?? null,
                icon: n.source?.icon?.to_string() ?? null});
            Main.messageTray.connect('source-added', (_t, source) => source.connect('notification-added', (_s, n) => {
                log('shown', n, 0);
                n.connect('destroy', (_n, why) => log('gone', n, why));
            }));
            return true; })()''')
        # (the shell starts in its overview, where no window has the focus)
        until(20, lambda: self.eval('(() => { Main.overview.hide(); return !Main.overview.visible; })()'))
        # the user's pointer. It moves down first: in the top left corner, where it starts, the hot corner's barrier
        # holds its x at 0. (The shell also leaves a banner up until the user does something)
        self.eval('''(() => { const {Clutter} = imports.gi; globalThis.balloonPointer = Clutter.get_default_backend()
            .get_default_seat().create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE); return true; })()''')
        for x in 0, 600:
            self.pointer(f'notify_absolute_motion(now, {x}, 500)')

    def eval(self, code):
        ok, value = self.bus.call_sync('org.gnome.Shell', '/org/gnome/Shell', 'org.gnome.Shell', 'Eval',
                                       GLib.Variant('(s)', (code,)), None, Gio.DBusCallFlags.NONE, 20000, None).unpack()
        if not ok:
            sys.exit(f'tray_balloons.py: gnome-shell: {value}')
        return json.loads(value) if value else None

    def pointer(self, what):
        """One event of the user's pointer."""
        self.eval('(() => { const {Clutter, GLib} = imports.gi, now = GLib.get_monotonic_time(); '
                  f'balloonPointer.{what}; return true; }})()')
        time.sleep(0.2)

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

    def app_of(self, window):
        """The desktop entry of the app the shell takes the window with this title for."""
        return self.eval('(() => { const w = global.get_window_actors().map(a => a.meta_window)'
                         f'.find(w => w.get_title() === {json.dumps(window)}); return w ? imports.gi.Shell'
                         '.WindowTracker.get_default().get_window_app(w)?.get_id() ?? null : null; })()')

    def headings(self):
        """The app's name above each message in the shell's message list, by the message's text."""
        return self.eval('''(() => { const found = {}, walk = a => {
            if (a.notification && a._header) found[a.notification.body] = a._header.get_children()
                .flatMap(c => c.get_children()).find(c => c.style_class?.includes('message-source-title')).text;
            else a.get_children().forEach(walk); };
            walk(Main.panel.statusArea.dateMenu.menu.actor); return found; })()''')

    def click(self, text):
        """The user's click on the banner with this text; the name above it."""
        banner = until(60, lambda: self.eval('''(() => { const tray = Main.messageTray, b = tray._banner;
            if (tray._notificationState !== 2 || b?.notification?.body !== %s) return null;
            const [x, y] = b.get_transformed_position(), [w, h] = b.get_transformed_size();
            return [x + w / 2, y + h / 2, b._header.get_children().flatMap(c => c.get_children())
                .find(c => c.style_class?.includes('message-source-title')).text]; })()''' % json.dumps(text)))
        if not banner:
            return self.eval('`no banner (state ${Main.messageTray._notificationState}, now "'
                             '${Main.messageTray._banner?.notification?.body}")`')
        x, y, name = banner
        self.press(x, y)
        return name

    def press(self, x, y):
        """The user's left click there."""
        self.pointer(f'notify_absolute_motion(now, {x}, {y})')
        self.pointer('notify_button(now, 1, Clutter.ButtonState.PRESSED)')
        self.pointer('notify_button(now, 1, Clutter.ButtonState.RELEASED)')

    def focus(self):
        return self.eval('global.display.focus_window?.get_title() ?? null')

    def nobodys(self):
        """The connections on the session bus whose process has ended."""
        def ask(method, *args):
            args = GLib.Variant('(s)', args) if args else None
            return self.bus.call_sync('org.freedesktop.DBus', '/', 'org.freedesktop.DBus', method, args, None,
                                      Gio.DBusCallFlags.NONE, 20000, None).unpack()[0]
        found = []
        for name in ask('ListNames'):
            try:
                if name.startswith(':') and not os.path.exists(f'/proc/{ask("GetConnectionUnixProcessID", name)}/exe'):
                    found.append(name)
            except GLib.Error:
                pass            # it left between the two calls
        return found


class App:
    """The X application: one tray icon, and a window when asked."""

    def __init__(self, name):
        self.d = display.Display()
        self.root = self.d.screen().root
        self.name = name
        self.icon = self.window(22, 22, name)
        self.icon.change_attributes(event_mask=X.ButtonPressMask)
        # (without _XEMBED_INFO, whose flags say whether to show an icon: the tray then shows it as it docks)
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
        w.set_wm_class(self.name, self.name)
        return w

    def show(self, shell, entry):
        """Shows a window; whether the shell takes it for one of the app with this desktop entry."""
        window = self.window(300, 200, self.name + ' window')
        window.map()
        self.d.sync()
        found = until(30, lambda: shell.app_of(self.name + ' window') == entry)
        check(f'{self.name}: its window is shown, as one of {entry}', found, True)
        return window

    def clicks(self):
        """The buttons pressed on the icon since the last call."""
        return [e.detail for e in (self.d.next_event() for _ in range(self.d.pending_events()))
                if e.type == X.ButtonPress]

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


def three_apps(shell, bridge):
    """Three X apps with a tray icon each: whose name and icon the shell gives a balloon, what a click on it does, and
    what is left when the bridge ends."""
    # one whose desktop entry is installed, one the bridge writes an entry for, and one that is in the tray only
    mail, tool, hidden = (App(name) for name in ('balloonmail', 'balloontool', 'balloonhidden'))
    trio = ((mail, 'Balloon Mail', 'org.example.BalloonMail.desktop'),
            (tool, 'balloontool', 'xwlbridge-balloontool.desktop'), (hidden, 'balloonhidden', None))
    for app, _, entry in trio[:2]:
        app.show(shell, entry)
    until(10, lambda: shell.focus() == 'balloontool window')
    time.sleep(1.5)             # (the tray looks at the icons' pixels once a second)
    # (the first click is on the balloon of the app whose window is behind the other)
    for app, name, entry in trio:
        text, before = f'a click on {app.name}', shell.focus()
        app.balloon(1, text)
        e = shell.shown(text) or {}
        check(f'{app.name}: its balloon is one of {name}, {entry or "which has no entry"}',
              (e.get('source'), e.get('app')), (name, entry))
        icon = e.get('icon') or ''
        if app is mail:
            check('...with its icon', icon, 'mail-unread')
        elif app is hidden:
            check(f'...with the picture of the tray icon ({icon})', os.path.exists(icon), True)
        check('...under that name in the banner', shell.click(text), name)
        if app is hidden:
            check('a click, no window shown: a left click on the icon', until(10, app.clicks), [1])
            check('...and the focus stays', shell.focus(), before)
        else:
            until(10, lambda: shell.focus() == app.name + ' window')
            check(f'a click brings {app.name} up (before: {before})', shell.focus(), app.name + ' window')
        until(5, lambda: not shell.up())
        check('...and closes the message', shell.up(), [])
    check('...and its picture is gone', until(5, lambda: not os.path.exists(icon)), True)
    check('no icon was clicked besides', [app.clicks() for app, _, _ in trio], [[], [], []])

    names = {}
    for number in 2, 3:
        for app, name, _ in trio:
            text = f'message {number} of {app.name}'
            names[text] = name
            app.balloon(number, text)
            shell.shown(text)
    until(5, lambda: len(shell.headings()) >= 6)
    check('the names above the messages in the message list', {t: n for t, n in shell.headings().items() if t in names},
          names)
    sources = shell.eval('Main.messageTray.getSources().map(s => s.notifications.map(n => n.body))')
    check('each app has a place of its own there', sorted(s for s in sources if set(s) & set(names)),
          sorted([f'message {n} of {app.name}' for n in (2, 3)] for app, _, _ in trio))
    tool.cancel(2)
    rest = [text for text in names if text != 'message 2 of balloontool']
    until(5, lambda: len(shell.up()) <= 5)
    check('a cancel closes the one of its own app (all three have that id)', shell.up(), rest)

    # the end of the bridge, as of an app that ends: what it sent for an app the shell knows goes with it
    check('one connection, of a process that has ended, sent them', len(shell.nobodys()), 1)
    running = os.path.exists(f'/proc/{bridge}/exe')
    check('the bridge still runs', running, True)
    if running:
        os.kill(bridge, signal.SIGTERM)
    until(15, lambda: not shell.nobodys())
    check('the bridge ends: its connection is gone', shell.nobodys(), [])
    rest = [text for text in names if names[text] == 'balloonhidden']
    until(5, lambda: shell.up() == rest)
    check('...and so are the messages, but for those of the app without an entry', shell.up(), rest)


def main():
    shell = Shell()
    app = App('balloonapp')
    stay = 4

    text = 'without a window: Grüße, längerer Text'
    sent = time.monotonic()
    app.balloon(1, text)
    e = shell.shown(text)
    print(f'     the first balloon is there after {e and round(e["at"] - 1000 * sent)} ms')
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

    window = app.show(shell, 'xwlbridge-balloonapp.desktop')
    text = 'with a window: a second long text of a balloon'
    sent = time.monotonic()
    app.balloon(20, text)
    e = shell.shown(text)
    print(f'     a later one is there after {e and round(e["at"] - 1000 * sent)} ms')
    check('with a window shown: the balloon is one of the app', e and e['app'], 'xwlbridge-balloonapp.desktop')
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
    shell.eval('Main.messageTray.getSources().forEach(s => s.destroy())')
    until(5, lambda: not shell.up())
    three_apps(shell, int(sys.argv[1]))
    for e in shell.log():
        print('    ', json.dumps(e, ensure_ascii=False))
    print(f'{PASS} passed, {FAIL} failed')
    return 1 if FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
