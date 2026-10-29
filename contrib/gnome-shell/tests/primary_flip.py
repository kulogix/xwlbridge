#!/usr/bin/env python3
# Makes logical monitor INDEX the desktop's primary, as GNOME Settings' Apply does
# (org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig, method 1: temporary): the current logical
# monitors are applied again with only the primary flag moved. After the flip it waits up to 3 s for
# GNOME Shell's own monitors (the xwlbridge-windows extension's GetMonitors, which is how the desktop
# names its primary) to report the requested monitor as primary, and prints that monitor's rectangle
# (x,y,width,height); exit 1 if the flip did not take.
#   primary_flip.py INDEX
#   primary_flip.py current   just print the primary monitor's index and rectangle: "INDEX x,y,w,h"
# For run_bridge_sync.sh's primary mode. SPDX-License-Identifier: MIT
import sys

from gi.repository import Gio, GLib

DC = 'org.gnome.Mutter.DisplayConfig'
PATH = '/org/gnome/Mutter/DisplayConfig'
WINDOWS_BUS = 'org.xwlbridge.Windows'
WINDOWS_PATH = '/org/xwlbridge/Windows'
WINDOWS_IFACE = 'org.xwlbridge.Windows1'


def state(bus):
    return bus.call_sync(DC, PATH, DC, 'GetCurrentState', None, None,
                         Gio.DBusCallFlags.NONE, -1, None).unpack()


def physical(monitors, connector):
    for (conn, _vendor, _product, _serial), modes, _props in monitors:
        if conn == connector:
            return modes
    return []


def current_mode(modes):
    mode = next((m for m in modes if m[6].get('is-current')), None)
    return mode or next((m for m in modes if m[6].get('is-preferred')), None)


def logical_rect(monitors, logical, idx):
    lx, ly, scale, _transform, _primary, mons, _props = logical[idx]
    # the logical monitor's monitors are GNOME's physical ones, by identity
    mode = current_mode(physical(monitors, mons[0][0]))
    if mode is None:
        return None
    return lx, ly, round(mode[1] / scale), round(mode[2] / scale)


def shell_primary(bus):
    """GNOME Shell's own answer: (index, x, y, width, height) of its primary monitor, or None."""
    reply = bus.call_sync(WINDOWS_BUS, WINDOWS_PATH, WINDOWS_IFACE, 'GetMonitors', None, None,
                          Gio.DBusCallFlags.NONE, -1, None)
    for index, rect, _work, _scale, primary in reply.unpack()[0]:
        if primary:
            return (index, *rect)
    return None


def current(bus):
    _serial, monitors, logical, _props = state(bus)
    primary = next((i for i, lm in enumerate(logical) if lm[4]), None)
    if primary is None:
        print('primary_flip.py: no primary logical monitor', file=sys.stderr)
        return 1
    rect = logical_rect(monitors, logical, primary)
    if rect is None:
        print('primary_flip.py: no mode for the primary monitor', file=sys.stderr)
        return 1
    print(f"{primary} {','.join(str(v) for v in rect)}")
    return 0


def main():
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    if len(sys.argv) < 2 or sys.argv[1] == 'current':
        return current(bus)
    idx = int(sys.argv[1])
    serial, monitors, logical, _props = state(bus)
    if idx >= len(logical):
        print(f'primary_flip.py: no logical monitor {idx}', file=sys.stderr)
        return 2
    layout = []
    for i, (lx, ly, scale, transform, _primary, mons, _lprops) in enumerate(logical):
        # Apply names each monitor by connector and the mode GNOME drives it with
        applied = []
        for m in mons:
            connector = m[0]
            mode = current_mode(physical(monitors, connector))
            if mode is not None:
                applied.append((connector, mode[0], {}))
        layout.append((lx, ly, scale, transform, i == idx, applied))
    target = logical_rect(monitors, logical, idx)
    if target is None:
        print('primary_flip.py: no mode for the requested monitor', file=sys.stderr)
        return 1
    bus.call_sync(DC, PATH, DC, 'ApplyMonitorsConfig',
                  GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', (serial, 1, layout, {})), None,
                  Gio.DBusCallFlags.NONE, -1, None)
    # mutter 50.1's own flags go stale after a flip (both monitors read primary), so GNOME
    # Shell's GetMonitors says whether it took; the requested monitor's rectangle is printed
    deadline = GLib.get_monotonic_time() + 3_000_000
    while True:
        primary = shell_primary(bus)
        if primary is not None and tuple(primary[1:]) == target:
            print(','.join(str(v) for v in target))
            return 0
        if GLib.get_monotonic_time() >= deadline:
            print('primary_flip.py: the desktop did not make monitor '
                  f'{idx} primary (GNOME Shell says {primary})', file=sys.stderr)
            return 1
        GLib.usleep(20_000)


if __name__ == '__main__':
    sys.exit(main())
