#!/usr/bin/env python3
# Injects pointer motion and BTN_* button presses through GNOME's
# RemoteDesktop interface, as a remote-desktop client would: the compositor
# turns them into wl_pointer events for the bridge. With --hold READY it only
# keeps a session (and so a pointer on the seat) open until it is killed,
# writing READY once the session runs. A headless shell has a pointer only
# while some session's virtual pointer exists. Measured in the test container
# (overview closed, hot corner off): with no pointer on the seat when the
# probe's window appeared, the clicks of a later session reached no X client,
# GNOME's own Xwayland and the bridge alike; with a holder running from the
# start, every click did.
# SPDX-License-Identifier: MIT
import argparse
import time

import gi

gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib

RD = 'org.gnome.Mutter.RemoteDesktop'
RDS = 'org.gnome.Mutter.RemoteDesktop.Session'


def proxy(bus, path, iface):
    return Gio.DBusProxy.new_sync(bus, Gio.DBusProxyFlags.NONE, None, RD, path, iface, None)


def call(p, method, args=None, sig=None):
    v = None if args is None else GLib.Variant(sig, args)
    return p.call_sync(method, v, Gio.DBusCallFlags.NONE, -1, None)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--codes', nargs='+', type=lambda s: int(s, 0), default=[])
    p.add_argument('--hold', metavar='READY', help='keep a session open until killed')
    a = p.parse_args()
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    rd = proxy(bus, '/org/gnome/Mutter/RemoteDesktop', RD)
    path = call(rd, 'CreateSession').unpack()[0]
    rds = proxy(bus, path, RDS)
    call(rds, 'Start')
    # land in the top-left of the virtual monitor, then step into the window
    call(rds, 'NotifyPointerMotionRelative', (-10000.0, -10000.0), '(dd)')
    call(rds, 'NotifyPointerMotionRelative', (50.0, 50.0), '(dd)')
    time.sleep(0.3)
    if a.hold:
        with open(a.hold, 'w') as f:
            f.write('ready\n')
        while True:
            time.sleep(3600)
    for code in a.codes:
        call(rds, 'NotifyPointerButton', (code, True), '(ib)')
        call(rds, 'NotifyPointerButton', (code, False), '(ib)')
        time.sleep(0.1)
    time.sleep(0.5)


if __name__ == '__main__':
    main()
