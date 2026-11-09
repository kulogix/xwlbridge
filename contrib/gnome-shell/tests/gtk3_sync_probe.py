#!/usr/bin/env python3
"""gtk3_sync_probe.py: a real GTK 3 window's _NET_WM_SYNC_REQUEST counters, for run_frame_sync.sh.

  gtk3_sync_probe.py TITLE LOG DONE

A 400x300 GTK 3 window (a DrawingArea painted a size-derived colour at every size) and, on a second X
connection (python-xlib), one SYNC alarm (relative 1, positive comparison, delta 1, as mutter makes them) on each
counter GTK names in _NET_WM_SYNC_REQUEST_COUNTER, made after the window is realized and before it is mapped: every
value GTK writes, around its map and during a drag, is logged with its time. The run ends when DONE exists. LOG is
JSON: title, counters, mono_t0_us, watcher_events (the alarm connection's events by type) and events [ms, kind, ...]:
map, configure (w, h), draw (w, h), alarm (counter index, value), sample (counter index, value: each counter queried
every 2 ms, a change logged) and final (each counter's value at the end); and around the map: show (right before
show_all), layout (the frame clock's layout phase), gstate (GDK's window-state-event: new state, changed mask) and
dstate (at the start of each draw: GDK's window state and the window's GTK state flags; GDK 128 is FOCUSED). Needs
python3-gi with Gtk 3.0 and GdkX11 3.0, and python3-xlib. SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import threading
import time

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('GdkX11', '3.0')
from gi.repository import GLib, Gtk  # noqa: E402
from Xlib import display  # noqa: E402
from Xlib.protocol import rq  # noqa: E402

title, log, done = sys.argv[1:4]
t0 = time.monotonic()
events = []


def note(*row):
    events.append([round((time.monotonic() - t0) * 1000, 2), *row])


class SyncInitialize(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(0), rq.RequestLength(),
                         rq.Card8('major'), rq.Card8('minor'), rq.Pad(2))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'),
                       rq.ReplyLength(), rq.Card8('major_version'), rq.Card8('minor_version'),
                       rq.Pad(22))


class SyncCreateAlarm(rq.Request):
    # value mask: counter | value type | value | test type | delta | events
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(8), rq.RequestLength(),
                         rq.Card32('id'), rq.Card32('mask'), rq.Card32('counter'), rq.Card32('value_type'),
                         rq.Int32('value_hi'), rq.Card32('value_lo'), rq.Card32('test_type'),
                         rq.Int32('delta_hi'), rq.Card32('delta_lo'), rq.Card32('events'))


class AlarmNotify(rq.Event):
    _code = None
    _fields = rq.Struct(rq.Card8('type'), rq.Card8('kind'), rq.Card16('sequence_number'),
                        rq.Card32('alarm'), rq.Int32('counter_hi'), rq.Card32('counter_lo'),
                        rq.Int32('alarm_hi'), rq.Card32('alarm_lo'), rq.Card32('timestamp'),
                        rq.Card8('state'), rq.Pad(3))


x = display.Display()
ext = x.query_extension('SYNC')
SyncInitialize(display=x.display, opcode=ext.major_opcode, major=3, minor=1)
x.extension_add_event(ext.first_event + 1, AlarmNotify)
alarms = {}


def alarm_on(counter, index):
    a = x.display.allocate_resource_id()
    SyncCreateAlarm(display=x.display, opcode=ext.major_opcode, id=a, mask=0x3f, counter=counter,
                    value_type=1, value_hi=0, value_lo=1, test_type=2, delta_hi=0, delta_lo=1, events=1)
    alarms[a] = index


win = Gtk.Window(title=title)
win.set_default_size(400, 300)
area = Gtk.DrawingArea()
win.add(area)


def draw(widget, cr):
    gw = win.get_window()
    note('dstate', int(gw.get_state()) if gw is not None else -1, int(win.get_state_flags()))
    w, h = widget.get_allocated_width(), widget.get_allocated_height()
    c = ((w * 7 + h * 13) % 5) / 5
    cr.set_source_rgb(c, 0.4, 1 - c)
    cr.paint()
    note('draw', w, h)
    return False


area.connect('draw', draw)
win.connect('configure-event', lambda w, e: note('configure', e.width, e.height) or False)
win.connect('map-event', lambda w, e: note('map') or False)
win.connect('window-state-event',
            lambda w, e: note('gstate', int(e.new_window_state), int(e.changed_mask)) or False)
win.realize()
win.get_window().get_frame_clock().connect('layout', lambda clock: note('layout'))
xid = win.get_window().get_xid()
prop = x.create_resource_object('window', xid).get_full_property(
    x.intern_atom('_NET_WM_SYNC_REQUEST_COUNTER'), 0)
counters = list(prop.value) if prop else []
for i, c in enumerate(counters):
    alarm_on(c, i)
x.sync()


class SyncQueryCounter(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(5), rq.RequestLength(), rq.Card32('counter'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Int32('value_hi'), rq.Card32('value_lo'), rq.Pad(16))


seen = {}


def watch():
    # the watcher's own connection, read by this thread alone (blocking)
    while True:
        e = x.next_event()
        seen[type(e).__name__] = seen.get(type(e).__name__, 0) + 1
        if isinstance(e, AlarmNotify) and e.alarm in alarms:
            note('alarm', alarms[e.alarm], ((e.counter_hi & 0xffffffff) << 32) | e.counter_lo)


# a second watch: each counter's value sampled every 2 ms (a change is logged as 'sample')
y = display.Display()
last = {}


def query(i, c):
    r = SyncQueryCounter(display=y.display, opcode=ext.major_opcode, counter=c)
    return ((r.value_hi & 0xffffffff) << 32) | r.value_lo


def sample():
    for i, c in enumerate(counters):
        v = query(i, c)
        if last.get(i) != v:
            last[i] = v
            note('sample', i, v)
    return True


def poll():
    if os.path.exists(done):
        for i, c in enumerate(counters):
            note('final', i, query(i, c))
        with open(log + '.tmp', 'w') as f:
            json.dump({'title': title, 'counters': counters, 'mono_t0_us': int(t0 * 1e6),
                       'watcher_events': seen, 'events': events}, f)
        os.replace(log + '.tmp', log)
        Gtk.main_quit()
        return False
    return True


threading.Thread(target=watch, daemon=True).start()
GLib.timeout_add(2, sample)
GLib.timeout_add(20, poll)
note('show')
win.show_all()
Gtk.main()
