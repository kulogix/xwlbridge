#!/usr/bin/env python3
"""scale_probe.py: one X window of a given toolkit that logs what it sees, for run_live_scale.sh.

  scale_probe.py KIND TITLE W H LOG STOPFILE

KIND is one of
  xlib   a plain X window of W x H X pixels (python-xlib), undecorated (_MOTIF_WM_HINTS decorations 0): no toolkit
         reacts to a scale change, so its X size never changes
  or     the same, override-redirect, which the bridge shows as a toplevel when its client has no other window: at a
         place of its own near the right edge, R's beside the bridge's and a fresh window's below them
  gtk3   a GTK 3 window of default size W x H application pixels (GDK_BACKEND=x11: GTK follows XSETTINGS'
         Gdk/WindowScalingFactor, live), decorated by the window manager
  gtk3csd the same with a header bar: GTK draws its own title bar and shadow (client-side decorations)
  qt6    a Qt 6 widget resized to W x H device-independent pixels (QT_QPA_PLATFORM=xcb)
  qt5    the same with Qt 5
Every line of LOG is one JSON object: {"t": monotonic seconds, "x11": [w, h] (the X window's size), "scale": the
toolkit's own scale (GTK's scale factor, Qt's devicePixelRatio, 1 for xlib and or)}, written whenever one of them
changes. The probe exits when STOPFILE exists.
SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

kind, title, width, height, log_path, stop = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), \
    sys.argv[5], sys.argv[6]
last = [None]


def log(size, scale):
    rec = (tuple(size), scale)
    if rec == last[0]:
        return
    last[0] = rec
    with open(log_path, 'a') as f:
        f.write(json.dumps({'t': time.monotonic(), 'x11': list(size), 'scale': scale}) + '\n')


_xd = []


def x_size(xid):
    """The X window's own size, as the X server has it (a connection of our own, not the toolkit's)."""
    if not _xd:
        from Xlib import display as xdisplay
        _xd.append(xdisplay.Display())
    g = _xd[0].create_resource_object('window', xid).get_geometry()
    return [g.width, g.height]


if kind in ('xlib', 'or'):
    from Xlib import X, Xatom, display
    d = display.Display()
    s = d.screen()
    who = title.rsplit('-', 1)[-1]
    at = (900 if who.startswith('R') else 1200, 850 if 'F' in who else 700) if kind == 'or' else (0, 0)
    w = s.root.create_window(*at, width, height, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                             background_pixel=s.white_pixel, event_mask=X.StructureNotifyMask | X.ExposureMask,
                             override_redirect=int(kind == 'or'))
    w.set_wm_name(title)
    w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
    w.set_wm_normal_hints(flags=0)
    w.change_property(d.intern_atom('_MOTIF_WM_HINTS'), d.intern_atom('_MOTIF_WM_HINTS'), 32, [2, 0, 0, 0, 0])
    w.map()
    d.flush()
    while not os.path.exists(stop):
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ConfigureNotify and e.window == w:
                log([e.width, e.height], 1)
        time.sleep(0.01)
    sys.exit(0)

if kind in ('gtk3', 'gtk3csd'):
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('GdkX11', '3.0')
    from gi.repository import GdkX11, GLib, Gtk  # noqa: F401 (GdkX11: get_xid)
    win = Gtk.Window(title=title)
    if kind == 'gtk3csd':
        bar = Gtk.HeaderBar(title=title, show_close_button=True)
        win.set_titlebar(bar)
    win.set_default_size(width, height)
    win.add(Gtk.Label(label=title))

    def tick():
        if os.path.exists(stop):
            Gtk.main_quit()
            return False
        gw = win.get_window()
        if gw is not None:
            log(x_size(gw.get_xid()), win.get_scale_factor())
        return True

    win.connect('destroy', Gtk.main_quit)
    win.show_all()
    GLib.timeout_add(20, tick)
    Gtk.main()
    sys.exit(0)

if kind in ('qt6', 'qt5'):
    if kind == 'qt6':
        from PyQt6.QtCore import QTimer
        from PyQt6.QtWidgets import QApplication, QLabel
    else:
        from PyQt5.QtCore import QTimer
        from PyQt5.QtWidgets import QApplication, QLabel
    app = QApplication([sys.argv[0]])
    w = QLabel(title)
    w.setWindowTitle(title)
    w.resize(width, height)
    w.show()

    def tick():
        if os.path.exists(stop):
            app.quit()
            return
        log(x_size(int(w.winId())), w.devicePixelRatioF())

    t = QTimer()
    t.timeout.connect(tick)
    t.start(20)
    app.exec() if kind == 'qt6' else app.exec_()
    sys.exit(0)

print(f'scale_probe.py: unknown kind {kind}', file=sys.stderr)
sys.exit(2)
