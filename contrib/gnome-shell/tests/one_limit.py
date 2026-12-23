#!/usr/bin/env python3
"""one_limit.py: windows whose client limits their largest size in one direction only (Qt's setFixedHeight or
setMaximumHeight), and windows without a smallest size, resized by the user on GNOME's own Xwayland (R) and on the
bridge (B): run_window_geometry.sh's part for them.

  one_limit.py measure R|B OUT SCALE X Y [CASE...]   the steps on $DISPLAY with the window's frame at X,Y (logical),
                                                     through the suite's probe extension (OUT/cmd, OUT/desk.jsonl), into
                                                     OUT/limit.R|B.SCALE.json
  one_limit.py compare OUT SCALE                     B against R, one "ok" or "FAIL" line per check, then
                                                     "one_limit.py: P passed, F failed"

The client is a plain X window of 240x140 (times SCALE), with GNOME's title bar or with a shadow of its own
(_GTK_FRAME_EXTENTS), which starts the resize itself then (_NET_WM_MOVERESIZE), as GTK does. The direction without a
limit has 16777215 in WM_NORMAL_HINTS, which Qt writes. The right edge, the bottom edge and a corner are dragged with
the pointer, 3 px outside the frame (STEPS). Where the client sets no smallest size, the right and the bottom edge, and
with a title bar the left one, are dragged past the opposite edge and out again (PAST). The top edge never is.
At each step the window has to be where R's is, with the X size of R's (maximised and tiled: with the frame of R's), and
its frame has to be its X window's with the title bar. (R's title bar has another height, as nothing here gives R's the
desktop's font and scale.) R's own sizes are checked against what the limits allow (WANT), so that a drag that did
nothing on both is no match. Fullscreen is not compared: mutter keeps an X window of its own within its limits there
(constrain_fullscreen) and gives a Wayland window the monitor, which is what the bridge's has to have. The tile comes
after the maximise, as mutter 50.1 restores an X window that has only been tiled to its smallest size.
Needs python3-xlib. SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

NONE = 16777215
CONTENT = (240, 140)
SHADOW = [26, 26, 23, 29]
# name: (minimum, maximum) of the content, its own shadow
CASES = {
    'maximum height': ((0, 0), (NONE, 200), False),
    'maximum width': ((0, 0), (300, NONE), False),
    'fixed height': ((0, 140), (NONE, 140), False),
    'maximum height, own shadow': ((0, 0), (NONE, 200), True),
    'no minimum': ((0, 0), (NONE, NONE), False),
    'no minimum, own shadow': ((0, 0), (NONE, NONE), True),
    'no limit': ((0, 0), (NONE, NONE), False),  # (only when asked for)
}
TITLE_BAR = 37
# (step, the edge and how far it is dragged or the probe's command, what it is compared with)
STEPS = [
    ('mapped', None, 'R'),
    ('the right edge dragged', ('right', 100, 0), 'R'),
    ('the bottom edge dragged', ('bottom', 0, 90), 'R'),
    ('the corner dragged', ('corner', 40, 30), 'R'),
    ('the corner dragged back', ('corner', -70, -50), 'R'),
    ('maximised', 'max {t}', "R's frame"),
    ('restored', 'unmax {t}', 'R'),
    ('fullscreen', 'full {t}', 'the monitor'),
    ('back from fullscreen', 'unfull {t}', 'R'),
    ('the right edge dragged again', ('right', 30, 0), 'R'),
    ('tiled left', 'tile {t} Left', "R's frame"),
    ('back from the tile', 'tile {t} Left', 'R'),
]
# those of a window without a smallest size, which mutter lets the user make one pixel small. (Not the top edge: R's
# title bar has another height, so its bottom is elsewhere. Nor the left edge of a window with a shadow of its own: mutter
# 50.1 puts R's off the monitor then, and drags after that one can do nothing)
PAST = [
    ('mapped', None, 'R'),
    ('the right edge dragged past the left one', ('right', -300, 0), 'R'),
    ('the right edge dragged out again', ('right', 100, 0), 'R'),
    ('the bottom edge dragged past the top one', ('bottom', 0, -260), 'R'),
    ('the bottom edge dragged out again', ('bottom', 0, 100), 'R'),
    ('the left edge dragged past the right one', ('left', 300, 0), 'R'),
    ('the left edge dragged out again', ('left', -100, 0), 'R'),
    ('maximised', 'max {t}', "R's frame"),
    ('restored', 'unmax {t}', 'R'),
]
SHADOW_PAST = [s for s in PAST if 'left edge' not in s[0]]
SMALL = [(1, 140), (101, 140), (101, 1), (101, 101), (1, 101), (101, 101)]
# the content's size after each drag, as the limits allow it
WANT = {
    'maximum height': [(340, 140), (340, 200), (380, 200), (310, 150), (340, 150)],
    'maximum width': [(300, 140), (300, 230), (300, 260), (230, 210), (260, 210)],
    'fixed height': [(340, 140), (340, 140), (380, 140), (310, 140), (340, 140)],
    'maximum height, own shadow': [(340, 140), (340, 200), (380, 200), (310, 150), (340, 150)],
    'no minimum': SMALL,
    'no minimum, own shadow': SMALL[:4],
    'no limit': [(340, 140), (340, 230), (380, 260), (310, 210), (340, 210)],
}
DIRECTION = {'right': 3, 'corner': 4, 'bottom': 5, 'left': 7}  # _NET_WM_MOVERESIZE's


def steps_of(case):
    return {'no minimum': PAST, 'no minimum, own shadow': SHADOW_PAST}.get(case, STEPS)


class Window:
    def __init__(self, target, out, scale, at, case):
        from Xlib import X, Xatom, Xutil, display
        self.X, self.out, self.scale = X, out, scale
        self.title = 'limit-%s-%d-%s' % (target, scale, case.replace(',', '').replace(' ', '-'))
        low, high, self.shadow = CASES[case]
        edges = [e * scale for e in (SHADOW if self.shadow else [0] * 4)]
        around = (edges[0] + edges[1], edges[2] + edges[3])
        size = [v * scale + a for v, a in zip(CONTENT, around)]
        self.d = d = display.Display()
        self.root = d.screen().root
        self.win = w = self.root.create_window(
            at[0] * scale - edges[0], at[1] * scale - edges[2], size[0], size[1], 0, X.CopyFromParent, X.InputOutput,
            X.CopyFromParent, background_pixel=d.screen().white_pixel,
            event_mask=X.StructureNotifyMask | X.ButtonPressMask)
        w.set_wm_name(self.title)
        w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, self.title.encode())
        if self.shadow:
            w.change_property(d.intern_atom('_MOTIF_WM_HINTS'), d.intern_atom('_MOTIF_WM_HINTS'), 32, [2, 0, 0, 0, 0])
            w.change_property(d.intern_atom('_GTK_FRAME_EXTENTS'), Xatom.CARDINAL, 32, edges)

        def limit(v, a):
            return v if v in (0, NONE) else v * scale + a
        (nw, nh), (xw, xh) = ([limit(v, a) for v, a in zip(pair, around)] for pair in (low, high))
        w.set_wm_normal_hints(flags=Xutil.USPosition | Xutil.PMinSize | Xutil.PMaxSize, min_width=nw, min_height=nh,
                              max_width=xw, max_height=xh)
        w.map()
        d.flush()
        self.edge = None

    def pump(self):
        """The client's own work: a press in its shadow starts the resize."""
        from Xlib.protocol import event
        X, d = self.X, self.d
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ButtonPress and self.shadow and self.edge:
                d.ungrab_pointer(e.time)
                data = (32, [e.root_x, e.root_y, DIRECTION[self.edge], e.detail, 1])
                ask = event.ClientMessage(window=self.win, client_type=d.intern_atom('_NET_WM_MOVERESIZE'), data=data)
                self.root.send_event(ask, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
                d.flush()

    def now(self):
        self.pump()
        g, frame = self.win.get_geometry(), None
        try:
            for line in open(self.out + '/desk.jsonl'):
                w = json.loads(line)
                if w['title'] == self.title:
                    frame = [w['x'], w['y'], w['w'], w['h']]
        except (OSError, ValueError):
            pass
        return {'frame': frame, 'x': [g.width, g.height]}

    def settled(self, before=None):
        """The frame and the X window's size once they are other ones than `before` (for 2 s at most) and nothing changed
        for half a second."""
        start = since = time.time()
        last = None
        while time.time() < start + 15:
            v, now = self.now(), time.time()
            if v != last:
                last, since = v, now
            if last['frame'] and now - since > 0.5 and (last != before or now - start > 2):
                break
            time.sleep(0.02)
        return last

    def cmd(self, line, done='/cmd', there=False):
        """Gives the probe a command and waits until it has taken it, or until the file `done` is there."""
        if there and os.path.exists(self.out + done):
            os.unlink(self.out + done)
        with open(self.out + '/cmd.tmp', 'w') as f:
            f.write(line)
        os.rename(self.out + '/cmd.tmp', self.out + '/cmd')
        end = time.time() + 10
        while os.path.exists(self.out + done) != there and time.time() < end:
            self.pump()
            time.sleep(0.02)

    def drag(self, edge, dx, dy):
        x, y, w, h = self.now()['frame']
        px = {'bottom': x + w // 2 + 0.5, 'left': x - 2.5}.get(edge, x + w + 2.5)
        py = y + h // 2 + 0.5 if edge in ('left', 'right') else y + h + 2.5
        self.edge = edge
        self.cmd('drag %s %s %s %s %s' % (self.title, px, py, px + dx, py + dy), '/drag.done', True)
        self.edge = None

    def close(self):
        self.win.destroy()
        self.d.sync()


def measure(target, out, scale, at, cases):
    result = {}
    for case in cases:
        w = Window(target, out, scale, at, case)
        steps, v = result.setdefault(case, {}), None
        for step, what, _ in steps_of(case):
            if isinstance(what, tuple):
                w.drag(*what)
            elif what:
                w.cmd(what.format(t=w.title))
            v = steps[step] = w.settled(v)
            print('     %dx %s, %s, %s: %s' % (scale, target, case, step, v), flush=True)
        w.close()
    json.dump(result, open('%s/limit.%s.%d.json' % (out, target, scale), 'w'), indent=1)


def compare(out, scale):
    r, b = (json.load(open('%s/limit.%s.%d.json' % (out, t, scale))) for t in 'RB')
    monitor = [0, 0] + [int(os.environ[v]) // scale for v in ('MONITOR_W', 'MONITOR_H')]
    passed = failed = 0

    def check(what, got, want):
        nonlocal passed, failed
        ok = got == want
        passed, failed = passed + ok, failed + (not ok)
        print('%s %dx one limit, %s%s' % ('ok  ' if ok else 'FAIL', scale, what,
                                          '' if ok else ': got %s, want %s' % (got, want)))
    for case, steps in r.items():
        shadow = CASES[case][2]
        around = [SHADOW[0] + SHADOW[1], SHADOW[2] + SHADOW[3]] if shadow else [0, 0]
        want = iter(WANT[case])

        def place(v):
            return v['frame'][:2] + v['x']
        for step, what, like in steps_of(case):
            vr, vb = steps[step], b[case][step]
            name = '%s, %s: ' % (case, step)
            if isinstance(what, tuple):
                check(name + 'R has the size its limits allow', vr['x'],
                      [(v + a) * scale for v, a in zip(next(want), around)])
            if like == 'R':
                check(name + 'the X window has the place and size of R\'s', place(vb), place(vr))
            elif like == "R's frame":
                check(name + 'the frame is R\'s', vb['frame'], vr['frame'])
            else:
                check(name + 'the frame is the monitor', vb['frame'], monitor)
            bar = 0 if shadow or like == 'the monitor' else TITLE_BAR
            check(name + 'its frame is its X window\'s', vb['frame'][2:],
                  [vb['x'][0] / scale - around[0], vb['x'][1] / scale - around[1] + bar])
    print('one_limit.py: %d passed, %d failed' % (passed, failed))
    return failed == 0


def main():
    if sys.argv[1] == 'measure':
        target, out, scale, x, y = sys.argv[2], sys.argv[3], *map(int, sys.argv[4:7])
        measure(target, out, scale, (x, y), sys.argv[7:] or [c for c in CASES if c != 'no limit'])
    else:
        sys.exit(0 if compare(sys.argv[2], int(sys.argv[3])) else 1)


if __name__ == '__main__':
    main()
