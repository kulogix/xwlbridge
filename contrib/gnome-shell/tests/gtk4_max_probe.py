#!/usr/bin/env python3
"""gtk4_max_probe.py TITLE: a GTK 4 window with its own title bar and shadow (500x300), for run_max_axes.sh part h, which
has the desktop maximise and restore it. What it does not say itself: it asks for its size again, at a restore, from what
it takes for its normal size (gdk_toplevel_present's layout), which is right only when it knew that it was maximised while
it had the maximised size.
Prints a line for each thing its GdkToplevel says: `state NAMES @MS` and `size WxH @MS` (logical, without the shadow).
SPDX-License-Identifier: MIT
"""
import sys
import time

import gi

gi.require_version('Gdk', '4.0')
gi.require_version('Gtk', '4.0')
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

t0 = time.monotonic()
loop = GLib.MainLoop()
win = Gtk.Window(title=sys.argv[1], default_width=500, default_height=300)
win.set_titlebar(Gtk.HeaderBar())
text = Gtk.TextView(vexpand=True)
text.get_buffer().set_text('some text to lay out again at each size\n' * 40)
win.set_child(Gtk.ScrolledWindow(child=text))
win.connect('close-request', lambda *_: loop.quit())


def say(what):
    print('%s @%.1f' % (what, (time.monotonic() - t0) * 1000), flush=True)


def surface(*_):
    s = win.get_surface()
    s.connect('notify::state', lambda s, _: say('state ' + ('+'.join(
        n for n in ('MAXIMIZED', 'FULLSCREEN', 'TILED', 'FOCUSED') if s.get_state() & getattr(Gdk.ToplevelState, n)) or '-')))
    s.connect('layout', lambda s, w, h: say('size %dx%d' % (w, h)))


win.connect('realize', surface)
win.present()
loop.run()
