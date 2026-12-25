#!/usr/bin/env python3
"""gtk4_max_probe.py TITLE [idle|maximized] [heard=FILE|again|asks=MS]: a GTK 4 window with its own title bar and shadow (500x300),
for run_max_axes.sh parts h, i and j, which have the desktop maximise and restore it (`idle`: it has no blinking text
cursor, so it draws nothing while it is left alone; `maximized`: the same, and it opens maximised; `heard=FILE`: when it
hears that it is maximised or restored, it writes FILE and does nothing for 80 ms, as an app that is slow with it;
`again`: 150 ms after it hears that it is restored it does what SIGUSR1 makes it do; `asks=MS`: MS after it hears that,
it asks for its size again, at the place its X window had when it heard, as GTK does itself now and then). What it does not say itself: it
asks for its size again, at a restore, from what it takes for its normal size (gdk_toplevel_present's layout), which is
right only when it knew that it was maximised while it had the maximised size.
At each SIGUSR1 it gives itself another size and another shadow, 540x330 with a wide one and 500x300 with its own in turn:
GTK sends the two in one flush, and then draws.
Prints `xid ID`, and a line for each thing its GdkToplevel says: `state NAMES @MS` and `size WxH @MS` (logical, without the
shadow).
SPDX-License-Identifier: MIT
"""
import signal
import sys
import time

import gi

gi.require_version('Gdk', '4.0')
gi.require_version('GdkX11', '4.0')
gi.require_version('Gtk', '4.0')
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: E402

t0 = time.monotonic()
loop = GLib.MainLoop()
heard = next((a[6:] for a in sys.argv[2:] if a.startswith('heard=')), None)
again = 'again' in sys.argv[2:]
asks = next((int(a[5:]) for a in sys.argv[2:] if a.startswith('asks=')), None)
was, normal = [0], [None]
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


def ask_again():
    from Xlib import display
    d = display.Display()
    w = d.create_resource_object('window', GdkX11.X11Surface.get_xid(win.get_surface()))
    at, (width, height) = w.translate_coords(d.screen().root, 0, 0), normal[0]

    def ask():
        w.configure(x=-at.x, y=-at.y, width=width, height=height)
        d.sync()
        say('asked %dx%d+%d+%d' % (width, height, -at.x, -at.y))
    GLib.timeout_add(asks, ask)


def size(_, w, h):
    say('size %dx%d' % (w, h))
    normal[0] = normal[0] if was[0] or win.is_maximized() else (w, h)


def state(s, _):
    say('state ' + ('+'.join(
        n for n in ('MAXIMIZED', 'FULLSCREEN', 'TILED', 'FOCUSED') if s.get_state() & getattr(Gdk.ToplevelState, n)) or '-'))
    now = s.get_state() & Gdk.ToplevelState.MAXIMIZED
    if now == was[0]:
        return
    was[0] = now
    if heard:
        open(heard, 'w').close()
        time.sleep(0.08)
    if again and not now:
        GLib.timeout_add(150, lambda: not another_size())
    if asks is not None and not now:
        ask_again()


def surface(*_):
    s = win.get_surface()
    print('xid %#x' % GdkX11.X11Surface.get_xid(s), flush=True)
    s.connect('notify::state', state)
    s.connect('layout', size)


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
