#!/usr/bin/env python3
"""uxportal.py: the settings part of the desktop portal for a V0a session, which a GNOME desktop always runs
(xdg-desktop-portal with its GNOME backend) and a headless container does not.

  uxportal.py      owns org.freedesktop.portal.Desktop on the session bus until killed

/org/freedesktop/portal/desktop, interface org.freedesktop.portal.Settings (version 2), as xdg-desktop-portal answers
it: Read(ns, key) -> v (the value in a second variant, the deprecated form), ReadOne(ns, key) -> v, ReadAll(as) ->
a{sa{sv}}, and SettingChanged(ns, key, v) when a key changes. The org.gnome.desktop.interface and
org.gnome.desktop.wm.preferences keys are GSettings' own values; org.freedesktop.appearance color-scheme is 1 for
prefer-dark, 2 for prefer-light, 0 otherwise (and contrast 0). Unknown keys answer
org.freedesktop.portal.Error.NotFound. SPDX-License-Identifier: MIT
"""
import sys

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import Gio, GLib

IFACE = 'org.freedesktop.portal.Settings'
NAMESPACES = ('org.gnome.desktop.interface', 'org.gnome.desktop.wm.preferences')


class NotFound(dbus.DBusException):
    _dbus_error_name = 'org.freedesktop.portal.Error.NotFound'


def to_dbus(v, level):
    """A GVariant's value as dbus-python sends it, inside `level` variants."""
    t = v.get_type_string()
    x = v.unpack()
    if t == 's':
        return dbus.String(x, variant_level=level)
    if t == 'b':
        return dbus.Boolean(x, variant_level=level)
    if t in ('i', 'n'):
        return dbus.Int32(x, variant_level=level)
    if t in ('u', 'q'):
        return dbus.UInt32(x, variant_level=level)
    if t == 'd':
        return dbus.Double(x, variant_level=level)
    if t == 'as':
        return dbus.Array(x, signature='s', variant_level=level)
    return dbus.String(str(x), variant_level=level)


class Settings(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, '/org/freedesktop/portal/desktop')
        self.gs = {}
        for ns in NAMESPACES:
            s = Gio.Settings.new(ns)
            s.connect('changed', self.changed, ns)
            self.gs[ns] = s

    def value(self, ns, key):
        if ns == 'org.freedesktop.appearance':
            scheme = self.gs['org.gnome.desktop.interface'].get_string('color-scheme')
            if key == 'color-scheme':
                return GLib.Variant('u', {'prefer-dark': 1, 'prefer-light': 2}.get(scheme, 0))
            if key == 'contrast':
                return GLib.Variant('u', 0)
            raise NotFound('no %s %s' % (ns, key))
        s = self.gs.get(ns)
        if s is None or key not in s.props.settings_schema.list_keys():
            raise NotFound('no %s %s' % (ns, key))
        return s.get_value(key)

    def changed(self, settings, key, ns):
        self.SettingChanged(ns, key, to_dbus(settings.get_value(key), 1))
        if ns == 'org.gnome.desktop.interface' and key == 'color-scheme':
            self.SettingChanged('org.freedesktop.appearance', 'color-scheme',
                                to_dbus(self.value('org.freedesktop.appearance', 'color-scheme'), 1))

    @dbus.service.method(IFACE, in_signature='ss', out_signature='v')
    def Read(self, ns, key):
        return to_dbus(self.value(ns, key), 2)

    @dbus.service.method(IFACE, in_signature='ss', out_signature='v')
    def ReadOne(self, ns, key):
        return to_dbus(self.value(ns, key), 1)

    @dbus.service.method(IFACE, in_signature='as', out_signature='a{sa{sv}}')
    def ReadAll(self, namespaces):
        out = {}
        for ns in NAMESPACES + ('org.freedesktop.appearance',):
            if namespaces and not any(ns == p or (p.endswith('*') and ns.startswith(p[:-1])) for p in namespaces):
                continue
            keys = ('color-scheme', 'contrast') if ns == 'org.freedesktop.appearance' \
                else self.gs[ns].props.settings_schema.list_keys()
            out[ns] = dbus.Dictionary({k: to_dbus(self.value(ns, k), 1) for k in keys}, signature='sv')
        return dbus.Dictionary(out, signature='sa{sv}')

    @dbus.service.signal(IFACE, signature='ssv')
    def SettingChanged(self, ns, key, value):
        pass

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature='ss', out_signature='v')
    def Get(self, iface, prop):
        if iface == IFACE and prop == 'version':
            return dbus.UInt32(2, variant_level=1)
        raise dbus.DBusException('no property %s.%s' % (iface, prop))


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    name = dbus.service.BusName('org.freedesktop.portal.Desktop', bus, do_not_queue=True)
    Settings(bus)
    print('uxportal: serving the settings portal as', name.get_name(), flush=True)
    GLib.MainLoop().run()
    return 0


if __name__ == '__main__':
    sys.exit(main())
