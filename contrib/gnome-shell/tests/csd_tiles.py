#!/usr/bin/env python3
"""csd_tiles.py: a GTK 3 window with its own title bar and shadow (client-side decorations), maximised, tiled and made
fullscreen on GNOME's own Xwayland (R) and on the bridge (B): run_window_geometry.sh's client-side part (v_tiledcsd).

  csd_tiles.py client TITLE [plain]    the window: 400x300 of content (magenta), a title bar (cyan); plain: the theme's
  csd_tiles.py measure R|B OUT SCALE   its steps on $DISPLAY, through the suite's probe extension (OUT/cmd,
                                       OUT/desk.jsonl), into OUT/csd.R|B.SCALE.json
  csd_tiles.py compare OUT SCALE       B against R, one "ok" or "FAIL" line per check, then "csd_tiles.py: P passed,
                                       F failed"
  csd_tiles.py live OUT SCALE N        the windows csd-follows and csd-fixed on the bridge, which the suite keeps open
                                       through its changes of scale, after the Nth change (0: before the first): the
                                       same lines

At each step: _GTK_EDGE_CONSTRAINTS, _GTK_FRAME_EXTENTS and the maximised and fullscreen atoms of _NET_WM_STATE, the X
window's rectangle, the desktop's frame rectangle, and the rectangle of the window's own pixels in a screenshot (its
content and title bar, not its shadow). mutter's frame rectangle leaves the shadow out, so a tiled window fills its
tile and its X window is larger by the shadow. R goes first: each of its steps waits for mutter's value of the edges
(EDGES), for the frame to be the X window less its shadow and for a second without a change, and its picture for the
window to be where its frame is; B's waits until it is what R's was, at most 15 s.
After them a plain X client of its own changes its shadow and resizes its window in one flush, in both orders (OWN):
mutter works the later request with the earlier one in place, and keeps the frame's place, so the X window and the frame
must be R's.
live: csd-fixed was started with GDK_SCALE=1 and does not follow the scale. After a change, and again after each of the
two had the focus, each X window less its shadow is the desktop's frame; the one that follows has the X size of a window
opened at this scale, and the other one keeps its own.
The steps leave out a restore of a tile that was tiled again: mutter 50.1 on X11 restores it to the client's minimum
size. Needs python3-gi with GTK 3, python3-xlib and PIL. SPDX-License-Identifier: MIT
"""
import json
import os
import subprocess
import sys
import time

# (step, the probe's command, the edges mutter has then: x11/window-x11.c edge_constraints_to_gtk_edge_constraints)
EDGES = [
    ('mapped', None, 170),
    ('maximised', 'max {t}', 85),
    ('restored', 'unmax {t}', 170),
    ('maximised vertically', 'maxaxis {t} 2', 153),
    ('restored from it', 'unmaxaxis {t} 2', 170),
    ('maximised horizontally', 'maxaxis {t} 1', 102),
    ('restored from that', 'unmaxaxis {t} 1', 170),
    ('tiled left', 'tile {t} Left', 89),
    ('tiled right', 'tile {t} Right', 149),
    ('maximised from the tile', 'max {t}', 85),
    ('tiled left from maximised', 'tile {t} Left', 89),
    ('fullscreen from the tile', 'full {t}', 89),
    ('tiled left again', 'unfull {t}', 89),
]
WHAT = ['edges', 'extents', 'state', 'frame', 'x', 'visible']
# (step, a plain client's requests in one flush: its shadow l,r,t,b or its size, at scale 1)
FLOATING = [26, 26, 23, 29]
OWN = [
    ('mapped', []),
    ('a new shadow, then its own resize', [[20] * 4, [500, 450]]),
    ('its own resize, then a new shadow', [[560, 480], FLOATING]),
]


def client(title, plain=False):
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    from gi.repository import Gdk, Gtk
    css = b'''window.background, window.background:backdrop { background: #ff00ff; }
headerbar, headerbar:backdrop { background: #00ffff; border: none; box-shadow: none; }'''
    p = Gtk.CssProvider()
    p.load_from_data(css)
    if not plain:
        Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), p, Gtk.STYLE_PROVIDER_PRIORITY_USER)
    win = Gtk.Window(title=title)
    win.set_titlebar(Gtk.HeaderBar(title=title, show_close_button=True))
    win.set_default_size(400, 300)
    win.connect('destroy', Gtk.main_quit)
    win.show_all()
    Gtk.main()


def visible(png):
    """The box (x, y, w, h) of the window's own pixels in a screenshot: magenta and cyan."""
    from PIL import Image, ImageChops
    r, g, b = Image.open(png).convert('RGB').split()

    def high(c):
        return c.point(lambda v: 255 * (v > 230))

    def low(c):
        return c.point(lambda v: 255 * (v < 40))

    def both(*c):
        return ImageChops.darker(ImageChops.darker(c[0], c[1]), c[2])
    box = ImageChops.lighter(both(high(r), low(g), high(b)), both(low(r), high(g), high(b))).getbbox()
    return [box[0], box[1], box[2] - box[0], box[3] - box[1]] if box else None


def whole(v, scale):
    """Whether the X window less its shadow is the desktop's frame: the client and mutter are done with a step. (A
    client that does not follow the scale can have an odd shadow or size: both are rounded up to logical pixels.)"""
    if not (v and v.get('frame') and v.get('extents')):
        return False
    (x, y, w, h), (l, r, t, b) = v['x'], [-(-e // scale) * scale for e in v['extents']]
    return all(0 <= f * scale - c < scale for f, c in zip(v['frame'], [x + l, y + t, w - l - r, h - t - b]))


class Measure:
    def __init__(self, target, out, scale, title=None):
        from Xlib import X, display
        self.X, self.out, self.scale, self.title = X, out, scale, title or 'csd-%s-%d' % (target, scale)
        self.d = display.Display()
        self.root = self.d.screen().root
        self.win = None
        self.want = None
        if target == 'B' and not title:
            self.want = json.load(open('%s/csd.R.%d.json' % (out, scale)))

    def cmd(self, line):
        with open(self.out + '/cmd.tmp', 'w') as f:
            f.write(line)
        os.rename(self.out + '/cmd.tmp', self.out + '/cmd')
        end = time.time() + 10
        while os.path.exists(self.out + '/cmd') and time.time() < end:
            time.sleep(0.02)

    def frame(self):
        try:
            for line in open(self.out + '/desk.jsonl'):
                w = json.loads(line)
                if w['title'] == self.title:
                    return [w['x'], w['y'], w['w'], w['h']]
        except (OSError, ValueError):
            pass
        return None

    def find(self, w, depth=0):
        """The client's window: WM_STATE and the title, under a frame or the root."""
        state = self.d.intern_atom('WM_STATE')
        for c in w.query_tree().children:
            try:
                if c.get_wm_name() == self.title and c.get_full_property(state, self.X.AnyPropertyType):
                    return c
                found = self.find(c, depth + 1) if depth < 2 else None
            except Exception:  # noqa: BLE001 (a window gone meanwhile)
                found = None
            if found:
                return found
        return None

    def now(self):
        if self.win is None:
            self.win = self.find(self.root)
        if self.win is None:
            return None

        def prop(name):
            p = self.win.get_full_property(self.d.intern_atom(name), self.X.AnyPropertyType)
            return None if p is None else [int(v) for v in p.value]
        g, at = self.win.get_geometry(), self.root.translate_coords(self.win, 0, 0)
        names = [self.d.get_atom_name(a) for a in prop('_NET_WM_STATE') or []]
        return {'edges': prop('_GTK_EDGE_CONSTRAINTS'), 'extents': prop('_GTK_FRAME_EXTENTS'),
                'state': sorted(n[14:] for n in names if 'MAXIMIZED' in n or 'FULLSCREEN' in n),
                'frame': self.frame(), 'x': [at.x, at.y, g.width, g.height]}

    def shot(self, n):
        png = '%s/csd.%s.%d.png' % (self.out, self.title, n)
        for f in (png, png + '.done'):
            if os.path.exists(f):
                os.unlink(f)
        w, h = int(os.environ['MONITOR_W']) // self.scale, int(os.environ['MONITOR_H']) // self.scale
        self.cmd('shot %s 0 0 %d %d' % (png, w, h))
        end = time.time() + 10
        while not os.path.exists(png + '.done') and time.time() < end:
            time.sleep(0.05)
        box = visible(png)
        # (the screenshot has the monitor's own pixels)
        return box

    def settled(self, step, edges):
        """The step's values: R's once the edges are mutter's and nothing changed for a second; B's once they are R's."""
        end, last, since = time.time() + 15, None, time.time()
        while time.time() < end:
            v = self.now()
            if v != last:
                last, since = v, time.time()
            if self.want is not None:
                w = self.want.get(step, {})
                if v and all(v[k] == w.get(k) for k in v):
                    break
            elif v and v['edges'] == [edges] and whole(v, self.scale) and time.time() - since > 1:
                break
            time.sleep(0.05)
        return last or {}

    def run(self):
        env = dict(os.environ, GDK_BACKEND='x11')
        p = subprocess.Popen([sys.executable, os.path.abspath(__file__), 'client', self.title], env=env)
        result = {}
        try:
            for n, (step, command, edges) in enumerate(EDGES):
                if command:
                    self.cmd(command.format(t=self.title))
                v = self.settled(step, edges)
                v.setdefault('frame', None)
                # (a picture can be some frames behind the rectangles)
                want = [c * self.scale for c in v['frame'] or []]
                if self.want is not None:
                    want = self.want.get(step, {}).get('visible')
                for _ in range(10):
                    v['visible'] = self.shot(n)
                    if v['visible'] == want:
                        break
                    time.sleep(0.3)
                result[step] = v
        finally:
            p.kill()
            p.wait()
        result['own'] = self.own()
        return result

    def steady(self, seconds=15):
        """The window's values once its X window less its shadow is its frame and nothing changed for a second."""
        end, last, since = time.time() + seconds, None, time.time()
        while time.time() < end:
            v = self.now()
            if v != last:
                last, since = v, time.time()
            if whole(v, self.scale) and time.time() - since > 1:
                break
            time.sleep(0.05)
        return last or {}

    def own(self):
        """OWN's steps on a plain client's window."""
        from Xlib import Xatom
        X, s, result = self.X, self.scale, {}
        m = Measure('', self.out, s, self.title + '-own')
        d = m.d
        w = m.root.create_window(0, 0, 452 * s, 398 * s, 0, X.CopyFromParent, X.InputOutput, X.CopyFromParent,
                                 background_pixel=d.screen().white_pixel, event_mask=X.StructureNotifyMask)
        w.set_wm_name(m.title)
        w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, m.title.encode())
        w.change_property(d.intern_atom('_MOTIF_WM_HINTS'), d.intern_atom('_MOTIF_WM_HINTS'), 32, [2, 0, 0, 0, 0])

        def ask(v):
            if len(v) == 4:
                w.change_property(d.intern_atom('_GTK_FRAME_EXTENTS'), Xatom.CARDINAL, 32, [e * s for e in v])
            else:
                w.configure(width=v[0] * s, height=v[1] * s)
        ask(FLOATING)
        w.map()
        for step, requests in OWN:
            for v in requests:
                ask(v)
            d.flush()
            result[step] = m.steady(8)
        w.destroy()
        d.flush()
        return result


def compare(out, scale):
    r, b = (json.load(open('%s/csd.%s.%d.json' % (out, t, scale))) for t in 'RB')
    passed = failed = 0

    def check(what, got, want):
        nonlocal passed, failed
        if got == want and got is not None:
            passed += 1
            print('ok   ' + what)
        else:
            failed += 1
            print('FAIL %s: got %s, want %s' % (what, got, want))
    for step, _, edges in EDGES:
        vr, vb = r.get(step, {}), b.get(step, {})
        check('%dx client-side, %s: R has mutter\'s edges' % (scale, step), vr.get('edges'), [edges])
        check('%dx client-side, %s: R is settled: its X window less its shadow is its frame, and is what shows' %
              (scale, step), whole(vr, scale) and vr.get('visible') == [c * scale for c in vr['frame']], True)
        for k in WHAT:
            names = {'edges': '_GTK_EDGE_CONSTRAINTS', 'extents': '_GTK_FRAME_EXTENTS', 'state': '_NET_WM_STATE',
                     'frame': 'the desktop\'s frame', 'x': 'the X window', 'visible': 'the visible rectangle'}
            check('%dx client-side, %s: %s as on R' % (scale, step, names[k]), vb.get(k), vr.get(k))
    for step, _ in OWN:
        vr, vb = r.get('own', {}).get(step, {}), b.get('own', {}).get(step, {})
        print('     %dx a plain client, %s: R %s, B %s' % (scale, step, vr, vb))
        for k, name in (('x', 'the X window'), ('frame', 'the desktop\'s frame')):
            check('%dx a plain client, %s: %s as on R' % (scale, step, name), vb.get(k), vr.get(k))
    print('csd_tiles.py: %d passed, %d failed' % (passed, failed))
    return failed == 0


def live(out, scale, n):
    names = ('csd-follows', 'csd-fixed')
    windows = {t: Measure('', out, scale, t) for t in names}
    kept, passed, failed = out + '/csd.live.json', 0, 0

    def check(what, got, want):
        nonlocal passed, failed
        ok = got == want and got is not None
        passed, failed = passed + ok, failed + (not ok)
        print('%s %dx client-side, change %d: %s%s' % ('ok  ' if ok else 'FAIL', scale, n, what,
                                                       '' if ok else ': got %s, want %s' % (got, want)))

    def both(when, sizes):
        for t in names:
            v = windows[t].steady()
            print('     %s, %s: %s' % (when, t, v))
            check('%s, %s: its X window less its shadow is its frame' % (when, t), whole(v, scale), True)
            check('%s, %s: %s' % (when, t, sizes[t][0]), (v.get('x') or [])[2:], sizes[t][1])

    if n == 0:
        got = {t: windows[t].steady() for t in names}
        json.dump({t: v.get('x', [])[2:] for t, v in got.items()}, open(kept, 'w'))
        for t in names:
            check('%s: its X window less its shadow is its frame' % t, whole(got[t], scale), True)
    else:
        fresh = Measure('', out, scale, 'csd-fresh-%d' % n)
        env = dict(os.environ, GDK_BACKEND='x11')
        p = subprocess.Popen([sys.executable, os.path.abspath(__file__), 'client', fresh.title, 'plain'], env=env)
        try:
            opened = (fresh.steady().get('x') or [])[2:]
        finally:
            p.kill()
            p.wait()
        sizes = {'csd-follows': ('the X size of a window opened at this scale', opened),
                 'csd-fixed': ('the X size it had', json.load(open(kept))['csd-fixed'])}
        both('after it', sizes)
        for t in names:
            windows[t].cmd('focus ' + t)
            time.sleep(1)
            both('%s has the focus' % t, sizes)
    print('csd_tiles.py: %d passed, %d failed' % (passed, failed))
    return failed == 0


def main():
    what = sys.argv[1]
    if what == 'client':
        client(sys.argv[2], 'plain' in sys.argv[3:])
    elif what == 'live':
        sys.exit(0 if live(sys.argv[2], int(sys.argv[3]), int(sys.argv[4])) else 1)
    elif what == 'measure':
        target, out, scale = sys.argv[2], sys.argv[3], int(sys.argv[4])
        result = Measure(target, out, scale).run()
        json.dump(result, open('%s/csd.%s.%d.json' % (out, target, scale), 'w'), indent=1)
    elif what == 'compare':
        sys.exit(0 if compare(sys.argv[2], int(sys.argv[3])) else 1)


if __name__ == '__main__':
    main()
