#!/usr/bin/env python3
# Turns the headless gnome-shell's monitors on or off, as GNOME Settings' Apply does
# (org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig, method 1: temporary), for run_bridge_sync.sh:
#   monitors.py N   the first N monitors on, side by side from 0,0 (the first primary, scale 1), the rest off
# It waits for mutter's MonitorsChanged and prints the layout; exit 1 if no change came within 3 s.
# SPDX-License-Identifier: MIT
import sys

from gi.repository import Gio, GLib

DC = 'org.gnome.Mutter.DisplayConfig'
PATH = '/org/gnome/Mutter/DisplayConfig'

n = int(sys.argv[1])
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
loop = GLib.MainLoop()
seen = []


def changed(*_):
    seen.append(True)
    loop.quit()


bus.signal_subscribe(None, DC, 'MonitorsChanged', PATH, None, Gio.DBusSignalFlags.NONE, changed)
serial, monitors, _logical, _props = bus.call_sync(DC, PATH, DC, 'GetCurrentState', None, None,
                                                   Gio.DBusCallFlags.NONE, -1, None).unpack()
if len(monitors) < n:
    print(f'monitors.py: {len(monitors)} monitor(s), {n} asked', file=sys.stderr)
    sys.exit(2)
layout, x = [], 0
for i, ((conn, _vendor, _product, _serial), modes, _mprops) in enumerate(monitors[:n]):
    mode = next((m for m in modes if m[6].get('is-current')), None) or next(
        m for m in modes if m[6].get('is-preferred'))
    layout.append((x, 0, 1.0, 0, i == 0, [(conn, mode[0], {})]))
    x += mode[1]
bus.call_sync(DC, PATH, DC, 'ApplyMonitorsConfig',
              GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', (serial, 1, layout, {})), None,
              Gio.DBusCallFlags.NONE, -1, None)
GLib.timeout_add(3000, loop.quit)
if not seen:
    loop.run()
print('monitors:', ' '.join(f'{c[0][0]}@{lx},{ly}' for lx, ly, _s, _t, _p, c in layout),
      'changed' if seen else 'NO MonitorsChanged')
sys.exit(0 if seen else 1)
