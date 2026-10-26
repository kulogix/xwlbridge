#!/usr/bin/env python3
"""max_toggle.py: the X client of run_max_toggle.sh.

  max_toggle.py TITLE KIND GAP_MS LOG GO DONE

Shows a plain 400x300 X window titled TITLE on $DISPLAY and waits until the file GO exists. Then, with KIND "max",
it asks for maximise and, GAP_MS later, for restore (_NET_WM_STATE client messages to the root, as a pager or the
app itself sends them); with KIND "bounce" the desktop resizes the window (run_max_toggle.sh asks its probe to).
Either way it records every size its X window takes for 2 s (each ConfigureNotify, and its geometry every 10 ms) and
writes LOG, a JSON object: {"before": [w, h], "sizes": [[t, w, h], ...], "final": [w, h]}, "final" being the X
server's answer after the 2 s. It destroys the window when the file DONE exists.
SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

from Xlib import X, display, protocol

title, kind, gap, log, go, done = sys.argv[1], sys.argv[2], float(sys.argv[3]) / 1000, *sys.argv[4:7]
d = display.Display()
screen = d.screen()
root = screen.root
w = root.create_window(100, 100, 400, 300, 0, screen.root_depth, X.InputOutput, X.CopyFromParent,
                       background_pixel=screen.white_pixel, event_mask=X.StructureNotifyMask | X.ExposureMask)
w.set_wm_name(title)
w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
w.set_wm_normal_hints(flags=0)
w.map()
d.flush()
while not os.path.exists(go):
    while d.pending_events():
        d.next_event()
    time.sleep(0.01)
before = w.get_geometry()
STATE, VERT, HORZ = (d.intern_atom(a) for a in
                     ('_NET_WM_STATE', '_NET_WM_STATE_MAXIMIZED_VERT', '_NET_WM_STATE_MAXIMIZED_HORZ'))


def ask(on):
    """_NET_WM_STATE add (on) or remove both maximised states, source 1 (an application)."""
    ev = protocol.event.ClientMessage(window=w, client_type=STATE, data=(32, [1 if on else 0, VERT, HORZ, 1, 0]))
    root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
    d.flush()


t0 = time.monotonic()
sizes = []


def note(width, height):
    if not sizes or sizes[-1][1:] != [width, height]:
        sizes.append([round(time.monotonic() - t0, 3), width, height])


if kind == 'max':
    ask(True)
    if gap > 0:
        time.sleep(gap)
    ask(False)
while time.monotonic() - t0 < 2:
    while d.pending_events():
        e = d.next_event()
        if e.type == X.ConfigureNotify and e.window.id == w.id:
            note(e.width, e.height)
    g = w.get_geometry()
    note(g.width, g.height)
    time.sleep(0.01)
while d.pending_events():
    d.next_event()
g = w.get_geometry()
with open(log + '.tmp', 'w') as f:
    json.dump({'title': title, 'kind': kind, 'gap_ms': gap * 1000, 'before': [before.width, before.height],
               'sizes': sizes, 'final': [g.width, g.height]}, f)
os.rename(log + '.tmp', log)
while not os.path.exists(done):
    time.sleep(0.05)
w.destroy()
d.flush()
