#!/usr/bin/env python3
"""tagreuse_probe.py: v_tagreuse repro, an X client that ends one window and maps another with the same XID.

  tagreuse_probe.py VARIANT PREFIX LOG N [--hold-ms MS] [--new-ms MS]

Each of the N iterations maps an "old" window PREFIX-o<i>, keeps it --hold-ms (default 700), then ends it and maps
a "new" window PREFIX-n<i> within about a millisecond, keeps that --new-ms (default 900) and ends it.

VARIANT:
  xc  another client, same XID: the old client's connection is closed (the X server destroys its window), and once
      an observer connection has the window's DestroyNotify (the slot is free then) a new connection (the X server
      gives it the lowest free client slot, dix/dispatch.c NextAvailableClient) creates its first window, which gets
      the same XID. The new window asks for USPosition 60,400 (WM_NORMAL_HINTS) and _NET_WM_STATE_ABOVE
      before its map.
  xn  the control: the same, but the new connection is opened before the old one closes (another client slot, so
      another XID).
  xi  as xc, the new window asks to start iconic (WM_HINTS initial_state IconicState), no position.
  rs  the same window withdrawn and mapped again: unmap, new title, USPosition, map (one flush). (No
      _NET_WM_STATE: the window manager deletes it at the withdraw, EWMH, so it is racy on R too.)
  rp  as rs, and the withdrawn window is moved to 60,400 (ConfigureWindow) before the map: a re-show at a new
      position (USPosition), which R opens there.
  or  an override-redirect window (no other window of its client: a toplevel of its own on B) at 100,100 300x150,
      unmapped, moved to 700,420, retitled and mapped again (one flush).
  rc  a chain: one window created at 100,100 with USPosition (the flag stays on the window as a property, as with a
      toolkit that hides and shows a positioned window), withdrawn and mapped again in place CHAIN times
      (environment, default 5; one flush each, a new title each time: PREFIX-n<i>k<j>). GNOME's own Xwayland opens
      it where it was every time (mutter's unframe puts the withdrawn X window at its frame's top-left).

With STALL_MS (environment) > 0, each swap is preceded by an asynchronous org.test.TagReuseProbe.Stall(STALL_MS)
call (the probe extension of run_tagreuse.sh busy-waits that long on gnome-shell's main thread, as a long frame or a
GC pause does) and a 3 ms wait, so the swap's X, Wayland and D-Bus traffic all arrive while the shell is busy.

LOG is JSON: {variant, mono_t0_us, iterations: [{i, old, new, old_xid, new_xid, t_end_old, t_map_new (CLOCK_MONOTONIC
us, as GLib.get_monotonic_time() in gnome-shell), events: [[us, kind, ...]]}]} with the new window's ConfigureNotify
(x, y, w, h, send_event), MapNotify, Expose and draw rows; rc iterations also have chain: [{title, t_end, t_map,
events}] per cycle. run_tagreuse.sh runs it; tagreuse_report.py reads it. Needs python3-xlib.
SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

from Xlib import X, Xutil, display

variant, prefix, log, n = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
opts = sys.argv[5:]


def opt(name, default):
    return float(opts[opts.index(name) + 1]) if name in opts else default


hold_ms = opt('--hold-ms', 700)
stall_ms = int(os.environ.get('STALL_MS', '0') or 0)
gio = None
if stall_ms > 0:
    try:
        from gi.repository import Gio, GLib
        gio = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    except Exception as e:  # no python3-gi: gdbus, started a little earlier
        print(f'tagreuse_probe: no Gio ({e}): gdbus for the stall', file=sys.stderr)


def stall():
    """Start a stall of gnome-shell's main loop (no wait for its reply), then let it begin."""
    if stall_ms <= 0:
        return None
    if gio is not None:
        gio.call('org.test.TagReuseProbe', '/org/test/TagReuseProbe', 'org.test.TagReuseProbe', 'Stall',
                 GLib.Variant('(u)', (stall_ms,)), None, Gio.DBusCallFlags.NO_AUTO_START, -1, None, None, None)
        gio.flush_sync(None)
        t = us()
        time.sleep(0.003)
        return t
    import subprocess
    subprocess.Popen(['gdbus', 'call', '--session', '--dest', 'org.test.TagReuseProbe', '--object-path',
                      '/org/test/TagReuseProbe', '--method', 'org.test.TagReuseProbe.Stall', str(stall_ms)],
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    t = us()
    time.sleep(0.015)
    return t
new_ms = opt('--new-ms', 900)


def us():
    return int(time.monotonic() * 1e6)


class Conn:
    def __init__(self):
        self.d = display.Display()
        self.s = self.d.screen()
        self.a = self.d.intern_atom

    def window(self, title, x, y, w, h, override=False, us_pos=None, above=False, iconic=False):
        win = self.s.root.create_window(x, y, w, h, 0, self.s.root_depth, X.InputOutput, X.CopyFromParent,
                                        background_pixmap=0, override_redirect=1 if override else 0,
                                        event_mask=X.StructureNotifyMask | X.ExposureMask)
        self.name(win, title)
        win.set_wm_class(title, title)
        if us_pos is not None:
            self.position(win, us_pos, w, h)
        if above:
            win.change_property(self.a('_NET_WM_STATE'), self.a('ATOM'), 32, [self.a('_NET_WM_STATE_ABOVE')])
        if iconic:
            win.set_wm_hints(flags=Xutil.StateHint, initial_state=Xutil.IconicState)
        return win

    def name(self, win, title):
        win.set_wm_name(title)
        win.change_property(self.a('_NET_WM_NAME'), self.a('UTF8_STRING'), 8, title.encode())

    def position(self, win, pos, w, h):
        # WM_NORMAL_HINTS: USPosition (1) | USSize (2), x, y, width, height (ICCCM 4.1.2.3)
        hints = [0] * 18
        hints[0] = 1 | 2
        hints[1], hints[2], hints[3], hints[4] = pos[0], pos[1], w, h
        win.change_property(self.a('WM_NORMAL_HINTS'), self.a('WM_SIZE_HINTS'), 32, hints)


def pump(c, win, until, rows, gc):
    """Draw on Expose and log the window's structure events until `until` (monotonic us)."""
    while us() < until:
        while c.d.pending_events():
            e = c.d.next_event()
            if getattr(e, 'window', None) is None or e.window.id != win.id:
                continue
            if e.type == X.ConfigureNotify:
                rows.append([us(), 'configure', e.x, e.y, e.width, e.height, int(e.send_event)])
            elif e.type == X.MapNotify:
                rows.append([us(), 'mapnotify'])
            elif e.type == X.UnmapNotify:
                rows.append([us(), 'unmapnotify'])
            elif e.type == X.Expose and e.count == 0:
                g = win.get_geometry()
                win.fill_rectangle(gc, 0, 0, g.width, g.height)
                c.d.flush()
                rows.append([us(), 'draw', g.width, g.height])
        time.sleep(0.0005)


out = {'variant': variant, 'mono_t0_us': us(), 'iterations': []}
obs = Conn()  # persistent, opened first: it never takes the probe's slot


def wait_destroyed(xid, limit_us=300000):
    end = us() + limit_us
    while us() < end:
        while obs.d.pending_events():
            e = obs.d.next_event()
            if e.type == X.DestroyNotify and e.window.id == xid:
                return us()
        time.sleep(0.0001)
    return None


OLD_POS, NEW_POS = (100, 100), (60, 400)
for i in range(n):
    old, new = f'{prefix}-o{i}', f'{prefix}-n{i}'
    it = {'i': i, 'old': old, 'new': new}
    if variant == 'rc':
        # reviewer's chain: one window created with USPosition (the flag persists as a property) and withdrawn and
        # mapped again in place K times (the X window stays where it is), as a toolkit that hides and shows a
        # positioned window does
        K = int(os.environ.get('CHAIN', '5'))
        c1 = Conn()
        w1 = c1.window(old, 100, 100, 300, 200, us_pos=(100, 100))
        gc1 = w1.create_gc(foreground=0x3366cc)
        w1.map()
        c1.d.flush()
        it['old_xid'] = w1.id
        it['t_map_old'] = us()
        orows = []
        pump(c1, w1, us() + int(hold_ms * 1000), orows, gc1)
        it['old_events'] = orows
        chain = []
        for j in range(K):
            title = f'{prefix}-n{i}k{j}'
            t_end = us()
            w1.unmap()
            c1.name(w1, title)
            w1.set_wm_class(title, title)
            w1.map()
            c1.d.flush()
            t_map = us()
            rows = []
            pump(c1, w1, us() + 600000, rows, gc1)
            chain.append({'title': title, 't_end': t_end, 't_map': t_map, 'events': rows})
        it['chain'] = chain
        it['t_end_old'] = chain[0]['t_end']
        it['t_map_new'] = chain[0]['t_map']
        it['new_xid'] = w1.id
        it['events'] = chain[0]['events']
        w1.destroy()
        c1.d.flush()
        c1.d.close()
        out['iterations'].append(it)
        time.sleep(0.3)
        continue
    c1 = Conn()
    override = variant == 'or'
    size = (300, 150) if override else (300, 200)
    w1 = c1.window(old, *OLD_POS, *size, override=override)
    gc1 = w1.create_gc(foreground=0x3366cc)
    obs.d.create_resource_object('window', w1.id).change_attributes(event_mask=X.StructureNotifyMask)
    obs.d.flush()
    w1.map()
    c1.d.flush()
    it['old_xid'] = w1.id
    it['t_map_old'] = us()
    old_rows = []
    pump(c1, w1, us() + int(hold_ms * 1000), old_rows, gc1)
    it['old_events'] = old_rows
    c2 = None
    if variant == 'xn':
        c2 = Conn()  # another client slot: another XID
    it['t_stall'] = stall()
    if variant in ('xc', 'xn', 'xi'):
        it['t_end_old'] = us()
        c1.d.close()  # the X server destroys the window (close-down mode DestroyAll)
        it['t_destroyed'] = wait_destroyed(it['old_xid'])
        if c2 is None:
            c2 = Conn()  # the freed client slot (the lowest free): the same XID base
        w2 = c2.window(new, 100, 100, *size, us_pos=None if variant == 'xi' else NEW_POS,
                       above=variant != 'xi', iconic=variant == 'xi')
        gc2 = w2.create_gc(foreground=0xcc6633)
        w2.map()
        c2.d.flush()
        it['t_map_new'] = us()
        c, w = c2, w2
    else:
        # rs / or: the same window, unmapped and mapped again in one flush
        it['t_end_old'] = us()
        w1.unmap()
        c1.name(w1, new)
        w1.set_wm_class(new, new)
        if override:
            w1.configure(x=700, y=420)
        else:
            if variant == 'rp':
                w1.configure(x=NEW_POS[0], y=NEW_POS[1])
            c1.position(w1, NEW_POS, *size)
        w1.map()
        c1.d.flush()
        it['t_map_new'] = us()
        c, w, gc2 = c1, w1, gc1
    it['new_xid'] = w.id
    rows = []
    pump(c, w, us() + int(new_ms * 1000), rows, gc2)
    it['events'] = rows
    w.destroy()
    c.d.flush()
    c.d.close()
    out['iterations'].append(it)
    time.sleep(0.3)

with open(log + '.tmp', 'w') as f:
    json.dump(out, f)
os.replace(log + '.tmp', log)
