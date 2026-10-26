#!/usr/bin/env python3
# A GTK 3 window for run_bridge_sync.sh's state mode, run on the bridge's engine display (GDK_BACKEND=x11). It
# reports what GTK itself believes about its window, which GDK reads from _NET_WM_STATE, as one JSON line in OUT,
# rewritten every 100 ms:
#   maximized  gtk_window_is_maximized()
#   backdrop   the :backdrop state flag: GTK 3 sets it while the window is not focused, once the window manager
#              announces _NET_WM_STATE_FOCUSED (without it GTK takes every window as focused)
#   button     the icon of the header bar's maximise button (window-restore-symbolic while GTK takes the window as
#              maximised)
#   history    each maximised state GDK went through, from its own at the first show on ('window-state-event',
#              and each report), so a window that read its own maximise back as undone for a moment shows
#              [true, false, true]
#   gtk3_state_probe.py OUT TITLE [--maximize]     --maximize: gtk_window_maximize() before the first show
# Needs python3-gi with GTK 3. SPDX-License-Identifier: MIT
import json
import os
import sys

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

out, title = sys.argv[1], sys.argv[2]
# a layout with a maximise button (GNOME's default has only close); the application's setting wins over XSETTINGS
Gtk.Settings.get_default().set_property('gtk-decoration-layout', 'menu:minimize,maximize,close')
win = Gtk.Window(title=title)
bar = Gtk.HeaderBar(title=title, show_close_button=True)
win.set_titlebar(bar)
win.set_default_size(320, 200)
win.connect('destroy', Gtk.main_quit)
if '--maximize' in sys.argv[3:]:
    win.maximize()
history = []


def seen(m):
    if not history or history[-1] != m:
        history.append(m)


def state_event(_w, event):
    seen(bool(event.new_window_state & Gdk.WindowState.MAXIMIZED))
    return False


win.connect('window-state-event', state_event)


def maximize_icons(widget, found):
    """The icon names of the maximise buttons under widget (internal children too)."""
    if isinstance(widget, Gtk.Button) and widget.get_style_context().has_class('maximize'):
        child = widget.get_child()
        if isinstance(child, Gtk.Image):
            found.append(child.get_icon_name()[0])
    if isinstance(widget, Gtk.Container):
        widget.forall(lambda c: maximize_icons(c, found))
    return found


def dump():
    seen(win.is_maximized())
    icons = maximize_icons(bar, [])
    row = {'title': title, 'maximized': win.is_maximized(),
           'backdrop': bool(win.get_state_flags() & Gtk.StateFlags.BACKDROP),
           'button': icons[0] if icons else None, 'history': history}
    with open(out + '.tmp', 'w') as f:
        f.write(json.dumps(row) + '\n')
    os.replace(out + '.tmp', out)
    return GLib.SOURCE_CONTINUE


win.show_all()
GLib.timeout_add(100, dump)
Gtk.main()
