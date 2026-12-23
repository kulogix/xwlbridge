#!/usr/bin/env python3
# The X application of run_tray_balloons.sh: a tray icon that sends balloon messages and takes them back, and the
# checks of what GNOME Shell makes of them. DISPLAY is the bridge's display; the shell runs with --unsafe-mode.
# SPDX-License-Identifier: MIT
#
# The messages are those of GTK's gtktrayicon-x11.c and Tk's tkUnixSysTray.c: each goes to the tray's window with the
# icon as its window. SYSTEM_TRAY_BEGIN_MESSAGE (1) has the timeout, the length and the message's id; the text
# follows in _NET_SYSTEM_TRAY_MESSAGE_DATA messages of 20 bytes; SYSTEM_TRAY_CANCEL_MESSAGE (2) has the id alone.
import glob
import json
import os
import signal
import subprocess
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
            if (!Number.isFinite(x + y + w + h)) return null;       // (it has no place before its first layout)
            return [x + w / 2, y + h / 2, b._header.get_children().flatMap(c => c.get_children())
                .find(c => c.style_class?.includes('message-source-title')).text]; })()''' % json.dumps(text)))
        if not banner:
            return self.eval('`no banner (state ${Main.messageTray._notificationState}, now "'
                             '${Main.messageTray._banner?.notification?.body}")`')
        x, y, name = banner
        self.press(x, y)
        return name

    def focus(self):
        return self.eval('global.display.focus_window?.get_title() ?? null')

    def view(self):
        """What is open besides the windows, and the focus."""
        return self.eval('({overview: Main.overview.visible, calendar: Main.panel.statusArea.dateMenu.menu.isOpen,'
                         ' focus: global.display.focus_window?.get_title() ?? null})')

    def open(self, place):
        """The overview, or the calendar with its message list."""
        if place == 'overview':
            self.eval('(() => { Main.overview.show(); return true; })()')
            until(20, lambda: self.eval('Main.overview.visible && !Main.overview.animationInProgress'))
        else:
            self.eval('(() => { Main.panel.toggleCalendar(); return true; })()')
            until(20, lambda: self.view()['calendar'])

    def click_listed(self, text):
        """The user's click on the message with this text in the open calendar's list; whether it is there."""
        where = """(() => { const walk = a => a._header && a.notification?.body === %s ? a
                : a.get_children().reduce((found, c) => found ?? walk(c), null);
            const m = walk(Main.panel.statusArea.dateMenu.menu.actor);
            if (!m?.mapped) return null;
            const [x, y] = m.get_transformed_position(), [w, h] = m.get_transformed_size();
            return [x + w / 2, y + h / 2, m.get_parent().get_parent().expanded]; })()""" % json.dumps(text)

        def settled():
            """Where it is once it has stopped moving, and whether the messages of its app are spread out."""
            last = None
            for _ in range(100):
                place = self.eval(where)
                if place and None not in place and place == last:
                    return place
                last = place
                time.sleep(0.1)
        place = settled()
        if place and not place[2]:      # (several lie on each other: the first click spreads them out)
            self.press(*place[:2])
            until(5, lambda: (self.eval(where) or [0])[-1])
            place = settled()
        if place:
            self.press(*place[:2])
        return bool(place)

    def press(self, x, y):
        """The user's left click there."""
        self.pointer(f'notify_absolute_motion(now, {x}, {y})')
        self.pointer('notify_button(now, 1, Clutter.ButtonState.PRESSED)')
        self.pointer('notify_button(now, 1, Clutter.ButtonState.RELEASED)')

    def close_all(self):
        self.eval('(() => { Main.overview.hide(); Main.panel.closeCalendar(); return true; })()')
        until(20, lambda: not self.eval('Main.overview.visible') and not self.view()['calendar'])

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

    def __init__(self, name, connection=None):
        self.d = connection or display.Display()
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

    def number(self):
        """The X server's number of this client: what all its windows' numbers begin with."""
        return self.d.display.info.resource_id_base

    def show(self, shell, entry):
        """Shows a window; whether the shell takes it for one of the app with this desktop entry."""
        window = self.window(300, 200, self.name + ' window')
        window.map()
        self.d.sync()
        found = until(30, lambda: shell.app_of(self.name + ' window') == entry)
        check(f'{self.name}: its window is shown, as one of {entry}', found, True)
        return window

    def container(self):
        """Where the tray keeps the icon."""
        at = self.icon.query_tree().parent.get_geometry()
        return at.x, at.y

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


class Native:
    """An X application on GNOME's own Xwayland that notifies as libnotify does: what GNOME does for it is what the
    bridge's applications should get."""

    def __init__(self, shell, name, window):
        display = next(n for n in sorted(os.listdir('/tmp/.X11-unix')) if n != 'X20' and n[1:].isdigit())[1:]
        auth = glob.glob(os.environ['XDG_RUNTIME_DIR'] + '/.mutter-Xwaylandauth.*')[0]
        self.name = name
        self.process = subprocess.Popen([sys.executable, '-B', __file__, '--native', name, str(int(window))],
                                        env=dict(os.environ, DISPLAY=':' + display, XAUTHORITY=auth),
                                        stdin=subprocess.PIPE, text=True, bufsize=1)
        if window:
            found = until(30, lambda: (shell.app_of(name + ' window') or '').startswith('window:'))
            check(f"{name}, on GNOME's own Xwayland: its window is shown, and it has no desktop entry", found, True)

    def balloon(self, _number, text):
        self.process.stdin.write(text + '\n')

    def end(self):
        self.process.stdin.close()
        self.process.wait()


def native(name, window):
    """The process of a Native: a window if it is to have one, and a notification for each line it reads."""
    d = display.Display()
    s = d.screen()
    w = s.root.create_window(60, 60, 300, 200, 0, s.root_depth, background_pixel=s.white_pixel)
    w.set_wm_name(name + ' window')
    w.set_wm_class(name, name)
    if window:
        w.map()
    d.sync()
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    for line in sys.stdin:
        bus.call_sync('org.freedesktop.Notifications', '/org/freedesktop/Notifications',
                      'org.freedesktop.Notifications', 'Notify',
                      GLib.Variant('(susssasa{sv}i)', (name, 0, '', name, line.strip(), [], {}, -1)),
                      None, Gio.DBusCallFlags.NONE, 20000, None)


def clicks_elsewhere(shell, mail, tool, hidden):
    """A click on a message with the overview or the calendar open, on GNOME's own Xwayland and on the bridge's."""
    own = Native(shell, 'balloonnative', True)
    # (GNOME reads a new desktop entry 5 s after it was written; until then the bridge brings the window up)
    entries = os.path.expanduser('~/.local/share/applications')
    until(30, lambda: time.time() - os.path.getmtime(entries) > 11)

    def click(app, place):
        text = f'{app.name}, with the {place} open'
        shell.open(place)
        app.balloon(40, text)
        shell.shown(text)
        return shell.click(text) if place == 'overview' else shell.click_listed(text)
    for place in 'overview', 'calendar':
        for app in mail, own, tool:
            before = shell.focus()
            click(app, place)
            want = {'overview': False, 'calendar': False, 'focus': app.name + ' window'}
            until(10, lambda: shell.view() == want)
            check(f'a click with the {place} open closes it and brings {app.name} up (before: {before})', shell.view(), want)
            shell.close_all()
        # an app that is in the tray only: what it shows for a click is its own affair
        click(hidden, place)
        check(f'...and is a left click on the icon of {hidden.name}', until(10, hidden.clicks), [1])
        shell.close_all()
    place = until(10, lambda: hidden.container()[0] == -200 and hidden.container())
    check('the clicked icon is back in its place, off the screen', place, (-200, -200))
    check('no icon was clicked besides', [app.clicks() for app in (mail, tool, hidden)], [[], [], []])
    until(5, lambda: not shell.up())
    check('...and the messages are closed', shell.up(), [])
    return own


def without_icon(shell, mail):
    """A click on the message of an application whose icon is gone since, while its window is shown."""
    late, text = App('balloonlate'), 'sent before the window was there'
    late.balloon(1, text)
    shell.shown(text)
    late.show(shell, 'xwlbridge-balloonlate.desktop')
    late.icon.destroy()
    late.d.sync()
    mail.balloon(60, 'mail first')
    shell.shown('mail first')
    for app, message in (mail, 'mail first'), (late, text):
        before = shell.focus()
        shell.open('calendar')
        there = shell.click_listed(message)
        time.sleep(1)
        shell.close_all()       # (a click that comes to the bridge leaves it open, as with any app's own action)
        until(10, lambda: shell.focus() == app.name + ' window')
        if app is late:
            check('the icon is gone, the app is not: its message stays', there, True)
            check(f'...and a click on it brings {app.name} up (before: {before})', shell.focus(), app.name + ' window')
    late.d.close()


def ends(shell, own, mail, hidden):
    """What is left of the messages of an application that ends."""
    quiet = Native(shell, 'balloonquiet', False)
    for app in own, quiet:
        app.balloon(0, f'{app.name} ends')
        shell.shown(f'{app.name} ends')
    of = {app: [t for t in shell.up() if app.name in t] for app in (own, mail, hidden, quiet)}
    check('each of them has messages', [app.name for app, texts in of.items() if not texts], [])
    own.end()
    mail.d.close()
    until(10, lambda: not any(t in shell.up() for t in of[own] + of[mail]))
    check('an app ends that GNOME knows: its messages go', [t for t in shell.up() if t in of[own] + of[mail]], [])
    quiet.end()
    hidden.d.close()
    time.sleep(2.5)
    check('one ends that GNOME does not know: they stay', [t for t in of[quiet] + of[hidden] if t not in shell.up()], [])
    return of[quiet]


def number_again(shell, tool, number, left):
    """A click on what an application on GNOME's own Xwayland has left that has ended, and on what one of the bridge's has
    left whose number the X server has given to another one."""
    held = []

    def next_is_it():           # (each gets the lowest number that is free)
        held.append(display.Display())
        return held[-1].display.info.resource_id_base == number
    check('another application has the number of the one that has ended', until(10, next_is_it), True)
    new = App('balloonnew', held.pop())
    for connection in held:
        connection.close()
    new.show(shell, 'xwlbridge-balloonnew.desktop')
    for app in new, tool:       # (it has messages of its own; and then the other one has the focus)
        text = f'{app.name} is there'
        app.balloon(70, text)
        shell.shown(text)
        shell.open('calendar')
        shell.click_listed(text)
        shell.close_all()
        until(10, lambda: shell.focus() == app.name + ' window')
    check('...and the focus is elsewhere', shell.focus(), 'balloontool window')
    views = []
    for text in left:
        shell.open('calendar')
        there = shell.click_listed(text)
        time.sleep(1.5)
        views.append(shell.view())
        shell.close_all()
        time.sleep(0.5)
        check(f'a click on "{text}" closes it', (there, text in shell.up()), (True, False))
        check('...and does nothing else', shell.focus(), 'balloontool window')
    check("...as on GNOME's own Xwayland", views[0], views[1])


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
    check('...and its picture is still there, for the other messages of the app', os.path.exists(icon), True)
    check('no icon was clicked besides', [app.clicks() for app, _, _ in trio], [[], [], []])
    own = clicks_elsewhere(shell, mail, tool, hidden)
    without_icon(shell, mail)
    until(5, lambda: not shell.up())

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

    number = hidden.number()
    stay = ends(shell, own, mail, hidden)
    left = [*stay, 'message 3 of balloonhidden']
    number_again(shell, tool, number, left)
    pictures = os.environ['XDG_RUNTIME_DIR'] + '/xwlbridge-balloon-*'
    check('the icons are all white: one picture in one file', len(glob.glob(pictures)), 1)
    # the end of the bridge, as of an app that ends: what it sent for an app the shell knows goes with it
    check('one connection, of a process that has ended, sent them', len(shell.nobodys()), 1)
    running = os.path.exists(f'/proc/{bridge}/exe')
    check('the bridge still runs', running, True)
    if running:
        os.kill(bridge, signal.SIGTERM)
    until(15, lambda: not shell.nobodys())
    check('the bridge ends: its connection is gone', shell.nobodys(), [])
    rest = [text for text in names if names[text] == 'balloonhidden' and text not in left]
    until(5, lambda: shell.up() == rest)
    check('...and so are the messages, but for those of the app without an entry', shell.up(), rest)
    check('...and the pictures', until(10, lambda: not glob.glob(pictures)), True)


def main():
    if sys.argv[1] == '--native':
        return native(sys.argv[2], sys.argv[3] == '1')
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
    app.d.sync()
    time.sleep(2)
    check('the app has closed its window: the balloon stays', shell.lived(text), None)
    app.d.close()
    check('...until the app ends', bool(until(10, lambda: shell.lived(text))), True)
    # (the shell has messages of its own, whose banners would come first)
    shell.eval('Main.messageTray.getSources().forEach(s => s.destroy())')
    until(5, lambda: not shell.up())
    three_apps(shell, int(sys.argv[1]))
    for e in shell.log():
        print('    ', json.dumps(e, ensure_ascii=False))
    print(f'{PASS} passed, {FAIL} failed')
    return 1 if FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
