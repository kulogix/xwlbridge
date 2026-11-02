"""uxscale.py S: set the headless monitor's scale through org.gnome.Mutter.DisplayConfig (the nearest of the mode's
supported scales; the virtual monitor supports 1 and 2). SPDX-License-Identifier: MIT"""
import sys

import dbus

want = float(sys.argv[1])
bus = dbus.SessionBus()
DC = 'org.gnome.Mutter.DisplayConfig'
o = bus.get_object(DC, '/org/gnome/Mutter/DisplayConfig')
serial, mons, lms, props = o.GetCurrentState(dbus_interface=DC)
conn = mons[0][0][0]
mode = next(m for m in mons[0][1] if m[6].get('is-current'))
scale = min(mode[5], key=lambda s: abs(float(s) - want))
o.ApplyMonitorsConfig(serial, dbus.UInt32(1),
                      [(dbus.Int32(0), dbus.Int32(0), dbus.Double(scale), dbus.UInt32(0), True,
                        [(conn, mode[0], dbus.Dictionary({}, signature='sv'))])],
                      dbus.Dictionary({}, signature='sv'), dbus_interface=DC)
print('scale %.4f requested %.2f' % (float(scale), want))
