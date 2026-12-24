#!/usr/bin/env python3
"""gtk4_max_probe.py TITLE [idle|maximized]: a GTK 4 window with its own title bar and shadow (500x300), for
run_max_axes.sh parts h and i, which have the desktop maximise and restore it (`idle`: it has no blinking text cursor, so
it draws nothing while it is left alone; `maximized`: the same, and it opens maximised). What it does not say itself: it
asks for its size again, at a restore, from what it takes for its normal size (gdk_toplevel_present's layout), which is
right only when it knew that it was maximised while it had the maximised size.
At each SIGUSR1 it gives itself another size and another shadow, 540x330 with a wide one and 500x300 with its own in turn:
GTK sends the two in one flush, and then draws.
Prints a line for each thing its GdkToplevel says: `state NAMES @MS` and `size WxH @MS` (logical, without the shadow).
SPDX-License-Identifier: MIT
"""
import signal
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
if 'idle' in sys.argv[2:]:
    win.set_child(text)
else:
    text.get_buffer().set_text('some text to lay out again at each size\n' * 40)
    win.set_child(Gtk.ScrolledWindow(child=text))
win.connect('close-request', lambda *_: loop.quit())


def say(what):
    print('%s @%.1f' % (what, (time.monotonic() - t0) * 1000), flush=True)


def another_size(*_):
    wide = not win.has_css_class('wide')
    (win.add_css_class if wide else win.remove_css_class)('wide')
    win.set_default_size(*((540, 330) if wide else (500, 300)))
    return True


def surface(*_):
    s = win.get_surface()
    s.connect('notify::state', lambda s, _: say('state ' + ('+'.join(
        n for n in ('MAXIMIZED', 'FULLSCREEN', 'TILED', 'FOCUSED') if s.get_state() & getattr(Gdk.ToplevelState, n)) or '-')))
    s.connect('layout', lambda s, w, h: say('size %dx%d' % (w, h)))


win.connect('realize', surface)
css = Gtk.CssProvider()
css.load_from_string('window.csd.wide { box-shadow: 0 0 0 40px rgba(0, 0, 0, 0.2); transition: none; }')
Gtk.StyleContext.add_provider_for_display(win.get_display(), css, Gtk.STYLE_PROVIDER_PRIORITY_USER)
GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, another_size)
if sys.argv[2:]:
    text.set_cursor_visible(False)
if 'maximized' in sys.argv[2:]:
    win.maximize()
win.present()
loop.run()
