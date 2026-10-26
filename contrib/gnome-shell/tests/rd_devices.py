#!/usr/bin/env python3
# Gives the headless gnome-shell a keyboard for run_bridge_sync.sh: a headless mutter has no input devices, so its
# seat offers Wayland clients no wl_keyboard and keyboard focus never reaches them. A RemoteDesktop session
# (org.gnome.Mutter.RemoteDesktop, input only) has mutter create a virtual keyboard on its first key event (one
# Shift press and release, sent before any window is up), and the seat then announces a keyboard. The session lives
# as long as this process (mutter ends it when its creator leaves the bus).
#   rd_devices.py   prints 'RD keyboard <session path>' and then waits until it is killed
# SPDX-License-Identifier: MIT
import sys

from gi.repository import Gio, GLib

RD = 'org.gnome.Mutter.RemoteDesktop'
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
(path,) = bus.call_sync(RD, '/org/gnome/Mutter/RemoteDesktop', RD, 'CreateSession', None, GLib.VariantType('(o)'),
                        Gio.DBusCallFlags.NONE, -1, None).unpack()
session = RD + '.Session'
bus.call_sync(RD, path, session, 'Start', None, None, Gio.DBusCallFlags.NONE, -1, None)
for pressed in (True, False):  # KEY_LEFTSHIFT
    bus.call_sync(RD, path, session, 'NotifyKeyboardKeycode', GLib.Variant('(ub)', (42, pressed)), None,
                  Gio.DBusCallFlags.NONE, -1, None)
print('RD keyboard', path, flush=True)
loop = GLib.MainLoop()
bus.signal_subscribe(RD, session, 'Closed', path, None, Gio.DBusSignalFlags.NONE,
                     lambda *_: (print('RD closed', flush=True), loop.quit()))
loop.run()
sys.exit(1)
