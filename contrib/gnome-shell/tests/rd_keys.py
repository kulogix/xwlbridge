#!/usr/bin/env python3
# Types one key chord on the headless gnome-shell through a RemoteDesktop session (org.gnome.Mutter.RemoteDesktop,
# input only), as a user's keyboard would: mutter's own keybindings (Super+Left tiles the focused window) see it.
#   rd_keys.py CODE[+CODE...]   evdev key codes, pressed left to right and released right to left
#                               (125+105 is Super+Left); prints 'RD keys CHORD' once sent
# A headless mutter makes the session's virtual keyboard on its first key event; the session ends when this
# process leaves the bus.
# SPDX-License-Identifier: MIT
import sys
import time

from gi.repository import Gio, GLib

codes = [int(c) for c in sys.argv[1].split('+')]
RD = 'org.gnome.Mutter.RemoteDesktop'
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
(path,) = bus.call_sync(RD, '/org/gnome/Mutter/RemoteDesktop', RD, 'CreateSession', None, GLib.VariantType('(o)'),
                        Gio.DBusCallFlags.NONE, -1, None).unpack()
session = RD + '.Session'
bus.call_sync(RD, path, session, 'Start', None, None, Gio.DBusCallFlags.NONE, -1, None)


def key(code, pressed):
    bus.call_sync(RD, path, session, 'NotifyKeyboardKeycode', GLib.Variant('(ub)', (code, pressed)), None,
                  Gio.DBusCallFlags.NONE, -1, None)
    time.sleep(0.05)


# the virtual keyboard comes with the first event: a Shift tap first, so the chord's modifier is not that event
key(42, True)
key(42, False)
time.sleep(0.2)
for c in codes:
    key(c, True)
for c in reversed(codes):
    key(c, False)
time.sleep(0.2)
bus.call_sync(RD, path, session, 'Stop', None, None, Gio.DBusCallFlags.NONE, -1, None)
print('RD keys', sys.argv[1], flush=True)
