#!/usr/bin/env python3
"""xwatch.py: logs the X geometry of every client window whose name starts with PREFIX, for run_live_scale.sh.

  xwatch.py PREFIX LOG STOPFILE

Watches $DISPLAY. A client window is a named window that is not a window manager's frame: on GNOME's Xwayland
mutter reparents a decorated client into a frame window (which may carry the same name), so a window with
WM_STATE is preferred, else the named window itself (no window manager, as on the bridge's engine display). Every
line of LOG is a JSON object {"t": monotonic seconds, "title": ..., "xid": ..., "geom": [x, y, w, h], "shadow":
[l, r, t, b] or null} (absolute position, size inside the border; its _GTK_FRAME_EXTENTS, the shadow a client draws
in its window itself, polled every 20 ms), written when a window appears or one of them changes. A top-level client (a
child of the root: every window on the bridge's display) is followed through its ConfigureNotify events
(SubstructureNotify on the root), so every geometry the X server gave it is logged, also one it held for less
than a poll; a reparented one (on GNOME's Xwayland) is polled every 20 ms. Stops when STOPFILE exists.
SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

from Xlib import X, display, error

prefix, log_path, stop = sys.argv[1], sys.argv[2], sys.argv[3]
d = display.Display()
root = d.screen().root
WM_STATE = d.intern_atom('WM_STATE')
NET_WM_NAME = d.intern_atom('_NET_WM_NAME')
UTF8 = d.intern_atom('UTF8_STRING')
EXTENTS = d.intern_atom('_GTK_FRAME_EXTENTS')
last = {}


def name_of(w):
    try:
        p = w.get_full_property(NET_WM_NAME, UTF8)
        if p and p.value:
            return p.value.decode('utf-8', 'replace') if isinstance(p.value, bytes) else str(p.value)
        n = w.get_wm_name()
        return n.decode('latin-1') if isinstance(n, bytes) else n
    except error.XError:
        return None


def walk(w, depth=0):
    """(window, name, has WM_STATE, a child of the root) for every named window under w (frames and their
    clients)."""
    try:
        children = w.query_tree().children
    except error.XError:
        return
    for c in children:
        n = name_of(c)
        if n and n.startswith(prefix):
            try:
                ws = c.get_full_property(WM_STATE, WM_STATE) is not None
            except error.XError:
                ws = False
            yield c, n, ws, depth == 0
        if depth < 3:
            yield from walk(c, depth + 1)


def shadow_of(w):
    try:
        p = w.get_full_property(EXTENTS, X.AnyPropertyType)
    except error.XError:
        return None
    return [int(v) for v in p.value] if p and len(p.value) == 4 else None


shadows = {}


def write(f, n, xid, geom):
    rec = (geom, shadows.get(n))
    if last.get(n) != rec:
        last[n] = rec
        f.write(json.dumps({'t': time.monotonic(), 'title': n, 'xid': xid, 'geom': geom, 'shadow': rec[1]}) + '\n')


# the root's children's ConfigureNotify: each geometry the X server gave a top-level, in its order
root.change_attributes(event_mask=X.SubstructureNotifyMask)
d.sync()
tops = {}
while not os.path.exists(stop):
    with open(log_path, 'a') as f:
        while d.pending_events():
            e = d.next_event()
            # (a synthetic one, sent to the window itself, is not the server's)
            if e.type == X.ConfigureNotify and e.window.id in tops and not getattr(e, 'send_event', False):
                write(f, tops[e.window.id], e.window.id, [e.x, e.y, e.width, e.height])
        found = {}
        for w, n, ws, top in walk(root):
            if n not in found or (ws and not found[n][1]):
                found[n] = (w, ws, top)
        for n, (w, _ws, top) in found.items():
            shadows[n] = shadow_of(w)
            if top and tops.get(w.id) == n:
                if n in last:
                    write(f, n, w.id, last[n][0])
                continue  # its events carry it
            try:
                g = w.get_geometry()
                t = root.translate_coords(w, 0, 0)
                rec = [t.x, t.y, g.width, g.height]
            except error.XError:
                continue
            if top:
                tops[w.id] = n
            write(f, n, w.id, rec)
    time.sleep(0.02)
