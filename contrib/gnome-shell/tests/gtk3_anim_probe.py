#!/usr/bin/env python3
"""gtk3_anim_probe.py: a real GTK 3 animation (a tick callback that redraws every frame), for run_frame_sync.sh.

  gtk3_anim_probe.py TITLE LOG DONE [START_MS [RUN_MS [EVERY_MS]]]

A 400x300 GTK 3 window whose DrawingArea is filled with a new colour at every frame of the frame clock from START_MS
(default 500) after the map, for RUN_MS (default 2000). GTK 3 freezes its frame clock at the end of each frame until
_NET_WM_FRAME_DRAWN (when the WM supports it), so the frame rate shows how the WM paces FRAME_DRAWN. With EVERY_MS it
is a timer-driven client instead: a redraw every EVERY_MS (+ a 7.3 ms phase step modulo 16.7) after START_MS, for
RUN_MS (the 'gtk3spaced' case). LOG is JSON: title, backend (the type of the GDK display: X11Display on X11),
mono_t0_us, events [ms, kind, ...] (map, queued, draw (frame counter, frame time us)), and timings [frame counter,
frame time us, presentation time us, refresh interval us] of the completed frames. Needs python3-gi with Gtk 3.0 and
GdkX11 3.0 (it must run on X11: GDK_BACKEND=x11). SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
gi.require_version('GdkX11', '3.0')
from gi.repository import Gdk, GLib, Gtk  # noqa: E402

title, log, done = sys.argv[1:4]
start_ms = float(sys.argv[4]) if len(sys.argv) > 4 else 500
run_ms = float(sys.argv[5]) if len(sys.argv) > 5 else 2000
# EVERY_MS: a redraw every EVERY_MS (+ a 7.3 ms phase step modulo 16.7) instead of a tick callback
every_ms = float(sys.argv[6]) if len(sys.argv) > 6 else None
t0 = time.monotonic()
events = []
mapped_at = None
counters = []


def ms():
    return round((time.monotonic() - t0) * 1000, 3)


win = Gtk.Window(title=title)
win.set_default_size(400, 300)
area = Gtk.DrawingArea()
win.add(area)
state = {'n': 0, 'ticking': False}
timings = []


def collect(clock):
    # GTK 3 keeps the last 16 frames' timings: record each one once it is complete
    keep = []
    for c in counters:
        t = clock.get_timings(c)
        if t is None:
            continue
        if t.get_complete():
            timings.append([c, t.get_frame_time(), t.get_presentation_time(), t.get_refresh_interval()])
        else:
            keep.append(c)
    counters[:] = keep


def on_draw(widget, cr):
    clock = widget.get_frame_clock()
    fc = clock.get_frame_counter() if clock else -1
    ft = clock.get_frame_time() if clock else 0
    events.append([ms(), 'draw', fc, ft])
    if clock:
        collect(clock)
        counters.append(fc)
    n = state['n']
    cr.set_source_rgb((n * 37 % 255) / 255, (n * 91 % 255) / 255, (n * 53 % 255) / 255)
    cr.paint()
    state['n'] += 1
    return False


def tick(widget, clock):
    if mapped_at is None:
        return True
    since = (time.monotonic() - mapped_at) * 1000
    if since >= start_ms + run_ms:
        state['ticking'] = False
        return False
    if since >= start_ms:
        widget.queue_draw()
    return True


def spaced():
    since = (time.monotonic() - mapped_at) * 1000
    if since >= start_ms + run_ms:
        return False
    area.queue_draw()
    events.append([ms(), 'queued'])
    GLib.timeout_add(int(every_ms + (state['n'] * 7.3) % 16.7), spaced)
    return False


def on_map(*_):
    global mapped_at
    mapped_at = time.monotonic()
    events.append([ms(), 'map'])
    if not state['ticking']:
        state['ticking'] = True
        if every_ms is None:
            area.add_tick_callback(tick)
        else:
            GLib.timeout_add(int(start_ms), spaced)


area.connect('draw', on_draw)
win.connect('map-event', on_map)
win.show_all()


def check_done():
    if os.path.exists(done) or (time.monotonic() - t0) * 1000 > start_ms + run_ms + 4000:
        clock = area.get_frame_clock()
        if clock:
            collect(clock)
        backend = type(Gdk.Display.get_default()).__name__
        with open(log + '.tmp', 'w') as f:
            json.dump({'title': title, 'backend': backend, 'mono_t0_us': int(t0 * 1e6), 'events': events,
                       'timings': timings}, f)
        os.replace(log + '.tmp', log)
        Gtk.main_quit()
        return False
    return True


GLib.timeout_add(50, check_done)
Gtk.main()
