#!/usr/bin/env python3
"""xwatch.py: logs the X geometry of every client window whose name starts with PREFIX, for run_live_scale.sh.

  xwatch.py PREFIX LOG STOPFILE

Watches $DISPLAY. A client window is a named window that is not a window manager's frame: on GNOME's Xwayland
mutter reparents a decorated client into a frame window (which may carry the same name), so a window with
WM_STATE is preferred, else the named window itself (no window manager, as on the bridge's engine display). Every
line of LOG is a JSON object {"t": monotonic seconds, "title": ..., "xid": ..., "geom": [x, y, w, h]} (absolute
position, size inside the border), written when a window appears or its geometry changes. Stops when STOPFILE
exists.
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
    """(window, name, has WM_STATE) for every named window under w (frames and their clients)."""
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
            yield c, n, ws
        if depth < 3:
            yield from walk(c, depth + 1)


while not os.path.exists(stop):
    found = {}
    for w, n, ws in walk(root):
        if n not in found or (ws and not found[n][1]):
            found[n] = (w, ws)
    with open(log_path, 'a') as f:
        for n, (w, _ws) in found.items():
            try:
                g = w.get_geometry()
                t = root.translate_coords(w, 0, 0)
                rec = [t.x, t.y, g.width, g.height]
            except error.XError:
                continue
            if last.get(n) != rec:
                last[n] = rec
                f.write(json.dumps({'t': time.monotonic(), 'title': n, 'xid': w.id, 'geom': rec}) + '\n')
    time.sleep(0.02)
