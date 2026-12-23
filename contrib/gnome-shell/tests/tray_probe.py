#!/usr/bin/env python3
"""tray_probe.py: the parts of run_tray.sh around the bridge.

  tray_probe.py watcher ITEMS        the session's StatusNotifierWatcher, as GNOME's AppIndicator extension is; each
                                     item that registers is a line "BUS PATH" in ITEMS
  tray_probe.py call ITEMS WHAT ...  what the extension calls on the newest item for a click in the top bar:
                                     activate X Y | secondary X Y | scroll DELTA vertical|horizontal | menu LABEL
  tray_probe.py icon LOG             an X client that docks an XEmbed icon (22x22) in the display's tray
  tray_probe.py window LOG X Y W H   an X client with one plain window there, titled tray-window

The X clients log their core pointer events, one JSON list a line: [kind, detail, x, y, root x, root y].
Needs python3 with dbus, gi and python-xlib. SPDX-License-Identifier: MIT
"""
import json
import sys
import time

WATCHER = 'org.kde.StatusNotifierWatcher'
ITEM = 'org.kde.StatusNotifierItem'
MENU = 'com.canonical.dbusmenu'


def watcher(items):
    import dbus
    import dbus.mainloop.glib
    import dbus.service
    from gi.repository import GLib
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()

    class Watcher(dbus.service.Object):
        @dbus.service.method(WATCHER, in_signature='s', out_signature='', sender_keyword='sender')
        def RegisterStatusNotifierItem(self, service, sender=None):
            who, path = (sender, service) if service.startswith('/') else (service, '/StatusNotifierItem')
            with open(items, 'a') as f:
                f.write(f'{who} {path}\n')

        @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature='ss', out_signature='v')
        def Get(self, _iface, name):
            return self.GetAll(WATCHER)[name]

        @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature='s', out_signature='a{sv}')
        def GetAll(self, _iface):
            return {'RegisteredStatusNotifierItems': dbus.Array([], signature='s'),
                    'IsStatusNotifierHostRegistered': True, 'ProtocolVersion': dbus.Int32(0)}

    open(items, 'w').close()
    name = dbus.service.BusName(WATCHER, bus)
    w = Watcher(bus, '/StatusNotifierWatcher')
    print('ready', name.get_name(), w, flush=True)
    GLib.MainLoop().run()


def call(items, what, *args):
    import dbus
    who, path = open(items).read().split('\n')[-2].split()
    bus = dbus.SessionBus()
    item = bus.get_object(who, path)
    if what == 'activate':
        item.Activate(int(args[0]), int(args[1]), dbus_interface=ITEM)
    elif what == 'secondary':
        item.SecondaryActivate(int(args[0]), int(args[1]), dbus_interface=ITEM)
    elif what == 'scroll':
        item.Scroll(int(args[0]), args[1], dbus_interface=ITEM)
    elif what == 'menu':
        menu = bus.get_object(who, item.Get(ITEM, 'Menu', dbus_interface=dbus.PROPERTIES_IFACE))
        _, (_, _, entries) = menu.GetLayout(0, -1, dbus.Array([], signature='s'), dbus_interface=MENU)
        ids = {str(props['label']): i for i, props, _ in entries}
        menu.Event(ids[args[0]], 'clicked', dbus.Int32(0), dbus.UInt32(0), dbus_interface=MENU)
    else:
        sys.exit(f'tray_probe.py: no call {what!r}')


def client(log, dock, rect):
    from Xlib import X, Xatom, display
    from Xlib.protocol.event import ClientMessage
    d = display.Display()
    s = d.screen()
    mask = (X.ButtonPressMask | X.ButtonReleaseMask | X.EnterWindowMask | X.LeaveWindowMask | X.PointerMotionMask)
    w = s.root.create_window(*rect, 0, s.root_depth, X.InputOutput, X.CopyFromParent, event_mask=mask,
                             background_pixel=s.white_pixel)
    w.set_wm_name('tray-icon' if dock else 'tray-window')
    w.set_wm_class('tray-probe', 'Tray-probe')
    if dock:
        # _XEMBED_INFO: version 0, mapped
        w.change_property(d.intern_atom('_XEMBED_INFO'), d.intern_atom('_XEMBED_INFO'), 32, [0, 1])
        tray = X.NONE
        for _ in range(200):
            tray = d.get_selection_owner(d.intern_atom(f'_NET_SYSTEM_TRAY_S{d.get_default_screen()}'))
            if tray != X.NONE:
                break
            time.sleep(0.1)
        # SYSTEM_TRAY_REQUEST_DOCK
        tray.send_event(ClientMessage(window=tray, client_type=d.intern_atom('_NET_SYSTEM_TRAY_OPCODE'),
                                      data=(32, [X.CurrentTime, 0, w.id, 0, 0])))
        d.sync()
        # (mapped by itself: whether the tray maps an icon is not looked at here)
        time.sleep(0.5)
        w.map()
    else:
        w.change_property(Xatom.WM_NORMAL_HINTS, Xatom.WM_SIZE_HINTS, 32, [1] + [0] * 17)  # USPosition
        w.map()
    d.flush()
    names = {X.ButtonPress: 'press', X.ButtonRelease: 'release', X.EnterNotify: 'enter', X.LeaveNotify: 'leave',
             X.MotionNotify: 'motion'}
    with open(log, 'w', buffering=1) as f:
        while True:
            e = d.next_event()
            if e.type in names:
                f.write(json.dumps([names[e.type], e.detail, e.event_x, e.event_y, e.root_x, e.root_y]) + '\n')


if __name__ == '__main__':
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == 'watcher':
        watcher(*args)
    elif cmd == 'call':
        call(*args)
    elif cmd == 'icon':
        client(args[0], True, (0, 0, 22, 22))
    elif cmd == 'window':
        client(args[0], False, [int(v) for v in args[1:]])
    else:
        sys.exit(__doc__)
