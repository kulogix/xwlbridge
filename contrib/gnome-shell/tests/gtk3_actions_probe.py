#!/usr/bin/env python3
# A GTK 3 top-level for run_actions.sh, mapped on GNOME's own Xwayland (R) and
# on the bridge's display (B): the property mutter writes at manage for the
# window GTK 3 itself maps (its WM_NORMAL_HINTS, with or without a header bar,
# a fixed size, a maximise before the first show) is what the bridge must
# write, or not write, as well.
# SPDX-License-Identifier: MIT
#
#   gtk3_actions_probe.py --mode MODE [--class NAME] [--stop FILE] [--go FILE]
#
# MODE: ssd (a window with a label), empty (a window with no child: its minimum
# size is mutter's default, so GTK 3's hints are too), area (a drawing area
# that asks for no size), csd (a header bar as the title bar), fixed
# (gtk_window_set_resizable (FALSE)), maximize (gtk_window_maximize() before
# the first show). Prints "mapped 0x<id>" once the window is mapped and
# runs until FILE (--stop) exists or 120 s pass. Run with GDK_BACKEND=x11.
# Needs python3-gi with GTK 3.
import argparse
import os
import time

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
gi.require_version('GdkX11', '3.0')
from gi.repository import GdkX11, GLib, Gtk  # noqa: E402,F401


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--mode', required=True)
    p.add_argument('--class', dest='klass', default='gtk3actionsprobe')
    p.add_argument('--stop')
    p.add_argument('--go')  # (run_actions.sh passes it to every probe)
    a = p.parse_args()
    win = Gtk.Window(title='actions ' + a.mode)
    win.set_wmclass(a.klass, a.klass)
    win.set_default_size(320, 200)
    if a.mode == 'empty':
        pass
    elif a.mode == 'area':
        win.add(Gtk.DrawingArea())
    else:
        win.add(Gtk.Label(label=a.mode))
    if a.mode == 'csd':
        win.set_titlebar(Gtk.HeaderBar(title='actions', show_close_button=True))
    elif a.mode == 'fixed':
        win.set_resizable(False)
    elif a.mode == 'maximize':
        win.maximize()
    elif a.mode not in ('ssd', 'empty', 'area'):
        raise SystemExit(f'gtk3_actions_probe: unknown mode {a.mode!r}')
    win.connect('destroy', Gtk.main_quit)

    def mapped(widget, _event):
        print(f'mapped {widget.get_window().get_xid():#x}', flush=True)
        return False

    win.connect('map-event', mapped)
    t0 = time.monotonic()

    def stop():
        if time.monotonic() - t0 > 120 or (a.stop and os.path.exists(a.stop)):
            Gtk.main_quit()
            return False
        return True

    GLib.timeout_add(50, stop)
    win.show_all()
    Gtk.main()


if __name__ == '__main__':
    main()
