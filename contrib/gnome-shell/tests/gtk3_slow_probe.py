#!/usr/bin/env python3
"""gtk3_slow_probe.py: a real GTK 3 window whose first draw is slow, for run_frame_sync.sh (v_frozenmap).

  gtk3_slow_probe.py TITLE LOG DONE SLOW_MS [csd]

A 400x300 GTK 3 window (with `csd` a Gtk.HeaderBar title bar: GTK draws the frame itself, the window manager none)
whose DrawingArea's first draw takes SLOW_MS: GTK 3 writes its extended sync counter odd at the start of that frame
and even at its end, so the window is frozen for that time right after its map. It paints 3366cc. LOG is JSON: title,
backend (X11Display on X11), mono_t0_us and events [ms, kind, ...] with kind show, map (the map-event), focus_in,
focus_out, key (keyval), press (button), draw_start and draw_end. Needs python3-gi with Gtk 3.0; run it on X11
(GDK_BACKEND=x11). SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

title, log, done, slow_ms = sys.argv[1:5]
csd = 'csd' in sys.argv[5:]
t0 = time.monotonic()
events = []


def note(*row):
    events.append([round((time.monotonic() - t0) * 1000, 2), *row])


win = Gtk.Window(title=title)
if csd:
    bar = Gtk.HeaderBar(title=title, show_close_button=True)
    win.set_titlebar(bar)
win.set_default_size(400, 300)
win.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.KEY_PRESS_MASK)
area = Gtk.DrawingArea()
win.add(area)
state = {'n': 0}


def on_draw(widget, cr):
    note('draw_start')
    if state['n'] == 0:
        time.sleep(float(slow_ms) / 1000)
    state['n'] += 1
    cr.set_source_rgb(0x33 / 255, 0x66 / 255, 0xcc / 255)
    cr.paint()
    note('draw_end')
    print('ready', flush=True)
    return False


def check_done():
    if os.path.exists(done) or time.monotonic() - t0 > 12:
        Gtk.main_quit()
        return False
    return True


area.connect('draw', on_draw)
win.connect('map-event', lambda *_: note('map') and False)
win.connect('focus-in-event', lambda *_: note('focus_in') and False)
win.connect('focus-out-event', lambda *_: note('focus_out') and False)
win.connect('key-press-event', lambda _w, e: note('key', e.keyval) and False)
win.connect('button-press-event', lambda _w, e: note('press', e.button) and False)
note('show')
win.show_all()
print('mapped', flush=True)
GLib.timeout_add(20, check_done)
Gtk.main()
with open(log + '.tmp', 'w') as f:
    json.dump({'title': title, 'backend': type(Gdk.Display.get_default()).__name__, 'mono_t0_us': int(t0 * 1e6),
               'events': events}, f)
os.replace(log + '.tmp', log)
