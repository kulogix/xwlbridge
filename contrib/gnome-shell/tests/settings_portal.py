#!/usr/bin/env python3
"""settings_portal.py: a settings portal that answers, hangs or refuses, and the apps that see its values, for
run_settings_portal.sh.

  settings_portal.py serve MODE     owns org.freedesktop.portal.Desktop on the session bus until killed. MODE: answer
         (at once), hang (no answer until SIGUSR1, then all of them), refuse (an error). It is uxportal.py's portal:
         GSettings' own values, except the org.gnome.desktop.interface keys in SAY='{"key": value}'
  settings_portal.py once TITLE LOG  an X window that reads XSETTINGS and the X resources once, at its start, waiting
         for the X server and the settings, not for a change of them
  settings_portal.py gtk TITLE LOG   a GTK 3 window, which follows XSETTINGS live
  settings_portal.py now             the values now, and the serial of XSETTINGS, on stdout

An app's values are written to LOG as "theme|font|dpi|cursor size|scale factor", and for `once` and `now` then
"|Xft.dpi|Xcursor.size" of the X resources. dpi is XSETTINGS' Xft/DPI / 1024 (for GTK its own gtk-xft-dpi / 1024).
SPDX-License-Identifier: MIT
"""
import json
import os
import signal
import struct
import sys
import time


def serve(mode):
    sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), 'ux_pixels'))
    import dbus
    import dbus.mainloop.glib
    import dbus.service
    import uxportal
    from gi.repository import GLib
    say = json.loads(os.environ.get('SAY', '{}'))
    held = None if mode == 'answer' else []

    class Portal(uxportal.Settings):
        def value(self, ns, key):
            v = say.get(key) if ns == 'org.gnome.desktop.interface' else None
            if v is None:
                return super().value(ns, key)
            return GLib.Variant({str: 's', int: 'i', float: 'd'}[type(v)], v)

        def do(self, answer, ok, err):
            if mode == 'refuse':
                err(dbus.DBusException('refused', name='org.freedesktop.portal.Error.Failed'))
            elif held is not None:
                held.append((answer, ok))
            else:
                ok(answer())

        @dbus.service.method(uxportal.IFACE, in_signature='as', out_signature='a{sa{sv}}', async_callbacks=('ok', 'err'))
        def ReadAll(self, namespaces, ok, err):
            self.do(lambda: uxportal.Settings.ReadAll(self, namespaces), ok, err)

        @dbus.service.method(uxportal.IFACE, in_signature='ss', out_signature='v', async_callbacks=('ok', 'err'))
        def Read(self, ns, key, ok, err):
            self.do(lambda: uxportal.Settings.Read(self, ns, key), ok, err)

    def release():
        nonlocal held
        waiting, held = held or [], None
        for answer, ok in waiting:
            ok(answer())
        return GLib.SOURCE_CONTINUE

    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    portal = Portal(bus)
    name = dbus.service.BusName('org.freedesktop.portal.Desktop', bus, do_not_queue=True)
    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, release)
    print('serving', mode, name.get_name(), portal, flush=True)
    GLib.MainLoop().run()


def settings(d):
    """XSETTINGS as {name: value}, with its serial as ''; None: no manager yet, or one that has published nothing."""
    from Xlib import X
    owner = d.get_selection_owner(d.intern_atom('_XSETTINGS_S0'))
    if owner == X.NONE:
        return None
    p = owner.get_full_property(d.intern_atom('_XSETTINGS_SETTINGS'), X.AnyPropertyType)
    if p is None:
        return None
    b = bytes(p.value)
    out = {'': struct.unpack_from('<I', b, 4)[0]}
    n, at = struct.unpack_from('<I', b, 8)[0], 12
    for _ in range(n):
        kind, length = b[at], struct.unpack_from('<H', b, at + 2)[0]
        name = b[at + 4:at + 4 + length].decode()
        at += 4 + (length + 3) // 4 * 4 + 4
        value = struct.unpack_from('<i', b, at)[0]
        at += 4
        if kind == 1:
            value, at = b[at:at + value].decode(), at + (value + 3) // 4 * 4
        out[name] = value
    return out


def values(d, s):
    from Xlib import Xatom
    p = d.screen().root.get_full_property(Xatom.RESOURCE_MANAGER, Xatom.STRING)
    text = bytes(p.value).decode() if p else ''
    res = dict((k, v.strip()) for k, _, v in (line.partition(':') for line in text.splitlines()))
    return '|'.join(str(x) for x in (
        s['Net/ThemeName'], s['Gtk/FontName'], round(s['Xft/DPI'] / 1024), s['Gtk/CursorThemeSize'],
        s['Gdk/WindowScalingFactor'], res.get('Xft.dpi'), res.get('Xcursor.size')))


def connected():
    from Xlib import display
    from Xlib.error import DisplayError
    while True:
        try:
            return display.Display()
        except (DisplayError, OSError):
            time.sleep(0.02)


def once(title, log):
    from Xlib import X
    d = connected()
    s = d.screen()
    w = s.root.create_window(0, 0, 300, 200, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                             background_pixel=s.white_pixel, event_mask=X.StructureNotifyMask)
    w.set_wm_name(title)
    w.map()
    d.flush()
    while (now := settings(d)) is None:
        time.sleep(0.02)
    with open(log, 'w') as f:
        f.write(values(d, now) + '\n')
    while True:
        d.next_event()


def gtk(title, log):
    import gi
    gi.require_version('Gtk', '3.0')
    from gi.repository import Gtk
    win = Gtk.Window(title=title)
    win.set_default_size(300, 200)
    win.add(Gtk.Label(label=title))
    s = Gtk.Settings.get_default()

    def note(*_):
        p = s.props
        line = '|'.join(str(x) for x in (p.gtk_theme_name, p.gtk_font_name, round(p.gtk_xft_dpi / 1024),
                                         p.gtk_cursor_theme_size, win.get_scale_factor()))
        with open(log, 'a') as f:
            f.write(line + '\n')
    for prop in ('gtk-theme-name', 'gtk-font-name', 'gtk-xft-dpi', 'gtk-cursor-theme-size'):
        s.connect('notify::' + prop, note)
    win.connect('notify::scale-factor', note)
    win.show_all()
    note()
    Gtk.main()


if __name__ == '__main__':
    what = sys.argv[1]
    if what == 'now':
        disp = connected()
        have = settings(disp)
        print(f"{values(disp, have)} {have['']}" if have else 'none 0')
    else:
        {'serve': serve, 'once': once, 'gtk': gtk}[what](*sys.argv[2:])
