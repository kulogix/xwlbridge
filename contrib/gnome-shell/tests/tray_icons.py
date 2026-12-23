#!/usr/bin/env python3
# The X applications of run_tray_icons.sh, and the checks of what the tray makes of their icons: Xlib windows that say what
# they want in _XEMBED_INFO, and real GtkStatusIcons (GTK 3, and GTK 2 where its library is installed). DISPLAY is the
# bridge's display. SPDX-License-Identifier: MIT
#
# An XEmbed client does not map its window: it sets XEMBED_MAPPED in the flags, the second word of _XEMBED_INFO, and the
# tray maps it. What GNOME's own tray (src/tray/na-xembed.c) does with each case was measured on GNOME Shell 50.1.
import ctypes
import json
import os
import signal
import subprocess
import sys
import threading
import time

from gi.repository import Gio, GLib
from Xlib import X
from Xlib.error import BadWindow
import tray_balloons
from tray_balloons import App, Shell, check, until

SNI, PATH = 'org.kde.StatusNotifierItem', '/StatusNotifierItem'
RED = 0xff0000ff


class Desktop:
    """What the desktop is told of the icons, and what it does to them: the bridge's StatusNotifierItems."""

    def __init__(self, bridge):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.prefix = f'{SNI}-{bridge}-'

    def call(self, name, path, interface, method, args):
        return self.bus.call_sync(name, path, interface, method, args, None, Gio.DBusCallFlags.NONE, 20000, None).unpack()

    def item(self, title):
        """The bus name and the properties of the icon with this title."""
        names = self.call('org.freedesktop.DBus', '/', 'org.freedesktop.DBus', 'ListNames', None)[0]
        for name in (n for n in names if n.startswith(self.prefix)):
            try:
                args = GLib.Variant('(s)', (SNI,))
                values = self.call(name, PATH, 'org.freedesktop.DBus.Properties', 'GetAll', args)[0]
            except GLib.Error:
                continue        # it left between the two calls
            if values['Title'] == title:
                return name, values
        return None

    def look(self, title):
        """Whether the desktop shows the icon, and its colour (ARGB) where all of it has the same."""
        item = self.item(title)
        if not item:
            return 'no icon', None
        pixels = self.pixels(item[1])
        return item[1]['Status'], pixels.pop() if len(pixels) == 1 else f'{len(pixels)} colours'

    def pixels(self, values):
        """The colours of its picture (ARGB)."""
        return {bytes(data[i:i + 4]).hex() for _, _, data in values['IconPixmap'] for i in range(0, len(data), 4)}

    def drawn_in(self, title):
        """The colours of what is opaque of its picture."""
        item = self.item(title)
        return item and {p[2:] for p in self.pixels(item[1]) if p.startswith('ff')}

    def click(self, title, x, y):
        """A double click on it, at this place."""
        if item := self.item(title):
            self.call(item[0], PATH, SNI, 'Activate', GLib.Variant('(ii)', (x, y)))

    def menu(self, title, entry):
        """An entry of the menu the bridge gives it: 1 Open, 2 Menu."""
        args = GLib.Variant('(isvu)', (entry, 'clicked', GLib.Variant('i', 0), 0))
        if item := self.item(title):
            self.call(item[0], PATH + '/Menu', 'com.canonical.dbusmenu', 'Event', args)


class Bar:
    """GNOME's top bar, where the AppIndicator extension is installed that shows the items there."""

    FIND = "Object.values(Main.panel.statusArea).find(i => i?._indicator?.title === %s)"

    def __init__(self, shell):
        self.shell, uuid = shell, os.environ.get('APPINDICATOR')
        self.there = bool(uuid)
        if uuid:
            runs = until(20, lambda: shell.eval(f'Main.extensionManager.lookup({json.dumps(uuid)})?.state === 1'))
            check(f'{uuid} runs', runs, True)
        else:
            print('     (the AppIndicator extension is not installed here: the top bar is not looked at)')

    def shows(self, title):
        """Whether it has a place for the icon, with its picture (not the extension's own one for an icon that loads)."""
        return self.shell.eval('(() => { const i = ' + self.FIND % json.dumps(title) +
                               "; return i?.visible ? (i.icon?.content ? 'its picture' : 'no picture') : 'nothing'; })()")

    def settled(self, actor):
        """Where it is, once it has stayed there for half a second (the icons beside it come and go)."""
        middle = '(a => { const [x, y] = a.get_transformed_position(), [w, h] = a.get_transformed_size(); ' \
            'return [x + w / 2, y + h / 2]; })'
        places = []
        until(20, lambda: places.append(self.shell.eval(f'{actor}?.mapped ? {middle}({actor}) : null'))
              or len(places) >= 10 and places[-1] and places[-10:] == places[-1:] * 10)
        return places[-1]

    def choose(self, title, entry):
        """The user clicks the icon and then this entry of the menu that opens; the menu's entries."""
        find = self.FIND % json.dumps(title)
        until(5, lambda: self.shell.eval(f'({find})?.menu.numMenuItems'))
        place = self.settled(find)
        if not place:
            return 'no icon'
        self.shell.press(*place)
        entries = until(5, lambda: self.shell.eval(
            f'(() => {{ const i = {find}; return i.menu.isOpen ? i.menu._getMenuItems().map(m => m.label?.text) : null; }})()'))
        if not entries:
            return self.shell.eval(f'(() => {{ const i = {find}, [x, y] = global.get_pointer(); return `no menu: '
                                   '${i.menu.numMenuItems} entries, the pointer at ${x},${y}, hovers ${i.hover}`; })()')
        if entry in entries:
            self.shell.press(*self.settled(f'{find}.menu._getMenuItems()[{entries.index(entry)}]'))
        return entries


    def turn(self, title, way):
        """The user turns the wheel a notch over the icon."""
        if place := self.settled(self.FIND % json.dumps(title)):
            self.shell.pointer(f'notify_absolute_motion(now, {place[0]}, {place[1]})')
            self.shell.pointer(f'notify_discrete_scroll(now, Clutter.ScrollDirection.{way}, Clutter.ScrollSource.WHEEL)')


class Icon(App):
    """An icon of our own: a window of one colour that docks as `info` says (its type, then its words)."""

    def __init__(self, name, info=None, colour=0xff0000, argb=False):
        self.colour, self.argb, self.first = colour, argb, info
        super().__init__(name)

    def window(self, width, height, name):
        s, more = self.d.screen(), {}
        depth, visual = s.root_depth, X.CopyFromParent
        if self.argb:
            depth, visual = 32, next(v.visual_id for d in s.allowed_depths if d.depth == 32 for v in d.visuals)
            more = {'colormap': self.root.create_colormap(visual, X.AllocNone), 'border_pixel': 0}
        w = self.root.create_window(0, 0, width, height, 0, depth, X.InputOutput, visual,
                                    background_pixel=self.colour, **more)
        w.set_wm_name(name)
        self.icon = w
        if self.first:
            self.info(*self.first)
        return w

    def info(self, *words, type_='_XEMBED_INFO'):
        if words and isinstance(words[0], str):
            type_, *words = words
        self.icon.change_property(self.d.intern_atom('_XEMBED_INFO'), self.d.intern_atom(type_), 32, words)
        self.d.sync()

    def mapped(self):
        try:
            return self.icon.get_attributes().map_state != X.IsUnmapped
        except BadWindow:
            return 'its window is gone'


class Gtk:
    """A real GtkStatusIcon, in a process of its own (this file, with --gtk)."""

    def __init__(self, version):
        self.name, self.said = f'gtk{version}icon', []
        env = dict(os.environ, GDK_BACKEND='x11')
        self.process = subprocess.Popen([sys.executable, '-B', __file__, '--gtk', str(version)], env=env, text=True,
                                        bufsize=1, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        threading.Thread(target=lambda: self.said.extend(map(json.loads, self.process.stdout)), daemon=True).start()

    def __call__(self, what):
        self.process.stdin.write(what + '\n')

    def tells(self, what):
        """What it says of `what` next, as soon as it does."""
        said = until(10, lambda: next((s for s in self.said if what in s), None))
        self.said.clear()
        return said and said[what]


def gtk3(kind):
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('GdkPixbuf', '2.0')
    from gi.repository import GdkPixbuf, Gtk
    say = lambda **what: print(json.dumps(what), flush=True)
    pixbuf = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, True, 8, 22, 22)
    pixbuf.fill(RED)
    icon = Gtk.StatusIcon.new_from_pixbuf(pixbuf) if kind == '3' else Gtk.StatusIcon.new_from_icon_name(kind)
    icon.set_title(f'gtk{kind}icon')
    menu = Gtk.Menu()
    for label in 'first', 'second':
        menu.append(Gtk.MenuItem(label=label))
    menu.show_all()

    def opened(_menu):
        say(menu=menu.get_window().get_origin()[1:])
        menu.popdown()
    menu.connect('map', lambda m: GLib.timeout_add(300, opened, m) and None)
    icon.connect('activate', lambda _icon: say(clicked=1))

    def popup(icon, button, at):
        time.sleep(0.3)         # (a slow application: GTK asks where the icon is as it opens the menu)
        menu.popup(None, None, Gtk.StatusIcon.position_menu, icon, button, at)
    icon.connect('popup-menu', popup)

    def asked(*_):
        line = sys.stdin.readline().strip()
        if not line:
            Gtk.main_quit()
        icon.set_visible(line == 'show')
        return bool(line)
    GLib.io_add_watch(0, GLib.IO_IN | GLib.IO_HUP, asked)
    Gtk.main()


def gtk2():
    from ctypes import c_char_p, c_int, c_uint, c_void_p
    gtk, gdk, gobject = (ctypes.CDLL(f'lib{n}.so.0') for n in ('gtk-x11-2.0', 'gdk_pixbuf-2.0', 'gobject-2.0'))
    gtk.gtk_init(None, None)
    gdk.gdk_pixbuf_new.restype = gtk.gtk_status_icon_new_from_pixbuf.restype = c_void_p
    pixbuf = c_void_p(gdk.gdk_pixbuf_new(0, 1, 8, 22, 22))
    gdk.gdk_pixbuf_fill(pixbuf, c_uint(RED))
    icon = c_void_p(gtk.gtk_status_icon_new_from_pixbuf(pixbuf))
    gtk.gtk_status_icon_set_title(icon, b'gtk2icon')
    clicked = ctypes.CFUNCTYPE(None, c_void_p, c_void_p)(lambda *_: print('{"clicked": 1}', flush=True))
    gobject.g_signal_connect_data.argtypes = c_void_p, c_char_p, c_void_p, c_void_p, c_void_p, c_int
    gobject.g_signal_connect_data(icon, b'activate', clicked, None, None, 0)
    gtk.gtk_main()


def flags(desktop, bar):
    """What each _XEMBED_INFO makes of an icon."""
    in_bar = lambda icon, what: not bar.there or bar.shows(icon.name) == what
    shown = lambda icon, colour: until(5, lambda: (desktop.look(icon.name), icon.mapped()) == (('Active', colour), True)
                                       and in_bar(icon, 'its picture'))
    gone = lambda icon: until(5, lambda: (desktop.look(icon.name)[0], icon.mapped()) == ('Passive', False)
                              and in_bar(icon, 'nothing'))
    for name, info, what in (('iconset', (1, 1), 'the flag set'), ('iconset0', (0, 1), 'the flag set, version 0'),
                             ('iconnone', None, 'no _XEMBED_INFO'), ('iconshort', (1,), 'one word only'),
                             ('iconother', ('CARDINAL', 1, 0), 'the flag clear in a property of another type')):
        icon = Icon(name, info)
        check(f'{what}: the tray maps it, and the desktop shows its picture', shown(icon, 'ffff0000'), True)
        desktop.click(name, 640, 300)
        check('...and it gets the click', until(5, icon.clicks), [1])
        if name == 'iconset':
            icon.info(1, 0)
            check('it clears the flag: unmapped, and the desktop has no place for it', gone(icon), True)
            icon.info(1, 1)
            check('...and sets it again: back, with its picture', shown(icon, 'ffff0000'), True)
        if name == 'iconnone':
            icon.icon.unmap()
            icon.d.sync()
            check('it unmaps itself: the desktop has no place for it', gone(icon), True)
            icon.icon.map()
            icon.d.sync()
            check('...and maps itself again: back', shown(icon, 'ffff0000'), True)
        icon.d.close()
    icon = Icon('iconclear', (1, 0))
    check('the flag clear: it is not mapped, and the desktop has no place for it', gone(icon), True)
    icon.info(1, 1)
    check('...until it sets the flag', shown(icon, 'ffff0000'), True)
    icon.d.close()
    icon = Icon('iconhalf', (1, 1), colour=0x80800000, argb=True)
    check('a half transparent one keeps its colour and its transparency', shown(icon, '80ff0000'), True)
    icon.d.close()
    check('they end: no icon is left', until(5, lambda: not any(map(desktop.item, ('iconset', 'iconhalf')))), True)


def wheel(bar):
    """The wheel over an icon in the top bar: the X buttons of the same direction."""
    icon = Icon('iconwheel', (1, 1))
    for way, button in ('UP', 4), ('DOWN', 5), ('LEFT', 6), ('RIGHT', 7):
        bar.turn(icon.name, way)
        check(f'the wheel over it in the top bar, {way.lower()}: button {button}', until(5, icon.clicks), [button])
    icon.d.close()


def gtk(desktop, bar, shell, version):
    """A real GtkStatusIcon."""
    icon = Gtk(version)
    look = lambda: desktop.look(icon.name)
    until(20, lambda: look() == ('Active', 'ffff0000'))
    check(f'GtkStatusIcon, GTK {version}: the desktop shows its picture', look(), ('Active', 'ffff0000'))
    if look()[0] == 'no icon':
        return icon.process.kill()
    desktop.click(icon.name, 640, 300)
    check('...a click activates it', icon.tells('clicked'), 1)
    if bar.there:
        check('...the top bar has its picture', until(5, lambda: bar.shows(icon.name) == 'its picture'), True)
        entries = bar.choose(icon.name, 'Open')
        check('...a click on it there opens its menu', entries, ['Open', 'Menu', 'Middle click'])
        check('...whose first entry activates it', icon.tells('clicked'), 1)
    if version == 3:
        # its own menu, which it opens below the icon: where the pointer is
        shell.pointer('notify_absolute_motion(now, 400, 200)')
        desktop.menu(icon.name, 2)
        x, y = icon.tells('menu') or (None, None)
        check(f'...its own menu opens at the pointer ({x}, {y})', x is not None and abs(x - 400) < 30 and abs(y - 211) < 30, True)
        icon('hide')
        until(10, lambda: look()[0] != 'Active')
        check('it hides itself: the desktop has no place for it', look()[0] in ('Passive', 'no icon'), True)
        icon('show')
        until(10, lambda: look() == ('Active', 'ffff0000'))
        check('...and shows itself again', look(), ('Active', 'ffff0000'))
    icon.process.kill()
    check('it ends: its icon goes', until(10, lambda: look()[0] == 'no icon'), True)


def symbol(desktop):
    """A GtkStatusIcon that is a symbol: GTK draws it in the colour that the tray names."""
    icon = Gtk('mail-unread-symbolic')
    until(20, lambda: desktop.drawn_in(icon.name) == {'ffffff'})
    check('a symbolic icon is white, for the dark top bar', desktop.drawn_in(icon.name), {'ffffff'})
    icon.process.kill()


def main():
    if sys.argv[1] == '--gtk':
        return gtk2() if sys.argv[2] == '2' else gtk3(sys.argv[2])
    shell, desktop = Shell(), Desktop(sys.argv[1])
    bar = Bar(shell)
    flags(desktop, bar)
    if bar.there:
        wheel(bar)
    for version, library in (3, 'libgtk-3.so.0'), (2, 'libgtk-x11-2.0.so.0'):
        try:
            ctypes.CDLL(library)
        except OSError:
            print(f'     (GTK {version} is not installed here: its icon is not tried)')
            continue
        gtk(desktop, bar, shell, version)
        if version == 3:
            symbol(desktop)
    os.kill(int(sys.argv[1]), signal.SIGTERM)
    print(f'{tray_balloons.PASS} passed, {tray_balloons.FAIL} failed')
    return 1 if tray_balloons.FAIL else 0


if __name__ == '__main__':
    sys.exit(main())
