#!/usr/bin/env python3
"""Who gets a click where a window has just opened under the pointer, for run_first_click.sh.

A native window fills the desktop. The pointer rests on it, a new X window opens there, and then comes one click: the
new window's, on GNOME's own Xwayland (R) and on the bridge (B). The new windows are frozen by their sync counter for a
time before their first frame (as a GTK window is while it draws it): that is when the bridge places a window with an
invisible commit that takes no input.

  first_click.py gtk4 TITLE LOG DONE SLOW_MS [max]
                             a GTK 4 window (500x300, its own title bar) whose first draw takes SLOW_MS more than it
                             takes anyway; LOG gets a JSON line [ms, event, ...] per press, enter, leave and draw (ms:
                             CLOCK_MONOTONIC); it ends when DONE is there. `max`: maximised, for the one behind
  first_click.py run         the trials, on the sides of $TARGETS in turn, then the table and the checks

A case is KIND:FREEZE:HOW. KIND: x (an undecorated X window), xf (one with the desktop's title bar), xd (x with a dialog
that opens over it while it is frozen; the click is beside the dialog), xs (one that opens with an empty input shape
and takes it off FREEZE ms later; not among the default cases), g3 (GTK 3 with its own title bar) or g4 (GTK 4).
FREEZE: ms.
HOW: still (the pointer does not move at all), small (3 pixels and back before the click), far (150 pixels inside the
window and back), title (it rests on the title bar: a double click), during (a click half way through the freeze, and
one after it; for x and g3 no default case, see run_first_click.sh), late (the extension's first report of where the
window is comes after the pointer is on it, and then the click) or held (it comes between the press and the release of
a first click, and then a second one).

Checked for each case: the new window misses no more clicks on B than on R, whether the window behind gets them or
nobody does, and gets them at the same point as on R (x, xf, xd and g4 windows say where). SPDX-License-Identifier: MIT
"""
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = ('x:0:still x:40:still x:100:still x:400:still x:1000:still xf:400:still xd:1000:still g3:100:still g4:0:still '
         'x:400:small g4:0:small x:400:far g4:0:far xf:400:title g3:100:title g4:0:title xf:1000:during '
         'x:0:late xf:0:late g3:0:late g4:0:late x:0:held xf:0:held g3:0:held g4:0:held')


def now():
    return round(time.monotonic() * 1000, 1)


def gtk4(title, log, done, slow, *more):
    import gi
    gi.require_version('Gtk', '4.0')
    from gi.repository import GLib, Gtk
    out = open(log, 'a', buffering=1)
    drawn = []

    def say(*row):
        out.write(json.dumps([now(), *row]) + '\n')

    class Area(Gtk.Widget):
        def do_snapshot(self, _snapshot):
            if not drawn:
                drawn.append(1)
                time.sleep(int(slow) / 1000)
                say('draw')
    GLib.set_prgname(title)
    win = Gtk.Window(title=title, default_width=500, default_height=300, child=Area(hexpand=True, vexpand=True))
    win.set_titlebar(Gtk.HeaderBar())
    click = Gtk.GestureClick(propagation_phase=Gtk.PropagationPhase.CAPTURE)
    click.connect('pressed', lambda _g, n, x, y: say('press', n, round(x), round(y)))
    win.add_controller(click)
    motion = Gtk.EventControllerMotion()
    motion.connect('enter', lambda *_: say('enter'))
    motion.connect('leave', lambda *_: say('leave'))
    win.add_controller(motion)
    if 'max' in more:
        win.maximize()
    win.present()
    loop = GLib.MainLoop()
    GLib.timeout_add(30, lambda: loop.quit() if os.path.exists(done) else True)
    loop.run()


def shaped(title, log, done, ms):
    """The `xs` window: it takes no input for `ms` after its map, then all of it does."""
    from Xlib import X, Xutil, display
    from Xlib.ext import shape
    d = display.Display()
    s = d.screen()
    win = s.root.create_window(100, 100, 500, 300, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                               background_pixel=0x3366cc, event_mask=X.ButtonPressMask)
    win.set_wm_name(title)
    win.set_wm_normal_hints(flags=Xutil.PSize, min_width=0, min_height=0)
    win.change_property(d.intern_atom('_MOTIF_WM_HINTS'), d.intern_atom('_MOTIF_WM_HINTS'), 32, [2, 0, 0, 0, 0])
    win.shape_rectangles(shape.SO.Set, shape.SK.Input, 0, 0, 0, [])
    win.map()
    d.flush()
    out = open(log, 'a', buffering=1)
    open_at = now() + int(ms)
    while not os.path.exists(done):
        while d.pending_events():
            if d.next_event().type == X.ButtonPress:
                out.write(json.dumps([now(), 'press']) + '\n')
        if open_at and now() > open_at:
            open_at = None
            win.shape_mask(shape.SO.Set, shape.SK.Input, 0, 0, X.NONE)
            d.flush()
        time.sleep(0.01)


class Shell:
    """The probe extension (run_first_click.sh)."""

    def __init__(self):
        from gi.repository import Gio, GLib
        self.glib = GLib
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)

    def call(self, method, *args):
        r = self.bus.call_sync('org.gnome.Shell', '/org/xwlbridge/FirstClick', 'org.xwlbridge.FirstClick', method,
                               self.glib.Variant('(%s)' % ('s' * len(args)), args), None, 0, 30000, None)
        return json.loads(r.unpack()[0])

    def window(self, title):
        return next((w for w in self.call('Windows') if w['title'] == title), None)

    def pointer(self, *steps):
        return self.call('Pointer', json.dumps(steps))


class Bench:
    def __init__(self):
        self.out = os.environ['OUT']
        self.shell = Shell()
        self.n = 0
        self.rest = {}

    def env(self, side):
        e = dict(os.environ, GDK_BACKEND='x11', GSK_RENDERER=os.environ.get('GTK4_RENDERER', 'gl'))
        e.pop('WAYLAND_DISPLAY', None)
        e.pop('XAUTHORITY', None)
        if side == 'R':
            return dict(e, DISPLAY=os.environ['RDISPLAY'], XAUTHORITY=os.environ['RXAUTH'])
        return dict(e, DISPLAY=os.environ['BDISPLAY'])

    def open(self, side, kind, freeze):
        """Starts a new window; returns (title, process, log, done)."""
        self.n += 1
        title = f'fc{self.n}-{kind}-{side}'
        log, done = (os.path.join(self.out, 'win', f'{title}.{x}') for x in ('json', 'done'))
        if kind == 'g4':
            cmd = [__file__, 'gtk4', title, log, done, str(freeze)]
        elif kind == 'xs':
            cmd = [__file__, 'shaped', title, log, done, str(freeze)]
        elif kind == 'g3':
            cmd = [os.path.join(HERE, 'gtk3_slow_probe.py'), title, log, done, str(freeze), 'csd']
        else:
            cmd = [os.path.join(HERE, 'sync_probe.py'), title, 'extended', log, done, '--size', '500x300', '--log-input',
                   '--fill-rgb', '3366cc', '--run-ms', '20000']
            cmd += ['--odd-at-map', '--even-after', str(freeze)] if freeze else []
            cmd += [] if kind == 'xf' else ['--no-decor']
            cmd += ['--dialog-at', '150'] if kind == 'xd' else []
        err = open(os.path.join(self.out, 'win', f'{title}.err'), 'w')
        proc = subprocess.Popen(['python3', *cmd], env=self.env(side), stdout=err, stderr=err)
        return title, proc, log, done

    def wait(self, what, seconds=20):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            r = what()
            if r:
                return r
            time.sleep(0.02)
        return None

    def close(self, title, proc, log, done):
        """Ends a window and returns its events: [ms, event, ...]."""
        open(done, 'w').close()
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            proc.kill()
        self.wait(lambda: not self.shell.window(title), 10)
        try:
            with open(log) as f:
                text = f.read()
        except OSError:
            return []
        if text.startswith('{'):
            j = json.loads(text)
            return [[round(j['mono_t0_us'] / 1000 + e[0], 1), *e[1:]] for e in j['events']]
        return [json.loads(x) for x in text.splitlines()]

    def behind(self):
        with open(self.back[2]) as f:
            return [json.loads(x) for x in f]

    def start(self):
        os.makedirs(os.path.join(self.out, 'win'), exist_ok=True)
        log, done = (os.path.join(self.out, 'win', 'behind.' + x) for x in ('json', 'done'))
        env = dict(os.environ, GDK_BACKEND='wayland', GSK_RENDERER='cairo')
        proc = subprocess.Popen(['python3', __file__, 'gtk4', 'behind', log, done, '0', 'max'], env=env)
        self.back = ('behind', proc, log, done)
        if not self.wait(lambda: (self.shell.window('behind') or {}).get('painted'), 60):
            sys.exit('first_click.py: the window behind did not appear')
        time.sleep(1)

    def rest_at(self, side, kind, how):
        """Where the pointer rests for the next window: windows of one size open at one place."""
        key = (side, kind)
        if key not in self.rest:
            self.shell.pointer(['move', 5, 700], ['sleep', 50])
            w = self.open(side, kind, 0)
            got = self.wait(lambda: (lambda s: s if s and s['painted'] else None)(self.shell.window(w[0])))
            time.sleep(0.5)
            got = self.shell.window(w[0]) or got
            self.close(*w)
            if not got:
                return None
            self.rest[key] = got['frame']
        x, y, w, h = self.rest[key]
        if how == 'title':
            return x + w // 2 - 60, y + 18
        return (x + 25, y + h - 25) if kind == 'xd' else (x + w // 2 - 80, y + h // 2 - 20)

    def trial(self, side, case):
        kind, freeze, how = case.split(':')
        self.shell.call('Tell')
        rest = self.rest_at(side, kind, how)
        if not rest:
            return {'error': 'no window to learn the place from'}
        x, y = rest
        # (a click on the window behind first: it has the keyboard, as the user's last one does, and is on top)
        self.shell.pointer(['move', x + 40, y + 30], ['sleep', 40], ['move', x, y], ['sleep', 40], ['down'],
                           ['sleep', 40], ['up'], ['sleep', 700])
        n0 = len(self.behind())
        if how in ('late', 'held'):
            self.shell.call('Hold')
        w = self.open(side, kind, int(freeze))
        t = {}
        if how == 'during':
            if not self.wait(lambda: self.shell.window(w[0])):
                self.close(*w)
                return {'error': 'no window'}
            time.sleep(int(freeze) / 3000)
            t['frozen'] = not self.shell.window(w[0])['painted']
            self.shell.pointer(['down'], ['sleep', 60], ['up'])
            time.sleep(0.2)
            t['during'] = sum(e[1] == 'press' for e in self.behind()[n0:])
            n0 = len(self.behind())
        got = self.wait(lambda: (lambda s: s if s and s['painted'] else None)(self.shell.window(w[0])))
        time.sleep(0.6 + (int(freeze) / 1000 if kind == 'xs' else 0))
        if how == 'late' and self.shell.call('Tell') == 0 and side == 'B':
            self.close(*w)
            return {'error': 'the first report did not wait'}
        time.sleep(0.3 if how == 'late' else 0)
        got = self.shell.window(w[0])
        if not got or not got['painted']:
            self.close(*w)
            return {'error': 'no window'}
        fx, fy, fw, fh = got['frame']
        if not (fx + 5 < x < fx + fw - 5 and fy + 5 < y < fy + fh - 5):
            self.rest.pop((side, kind))
            self.close(*w)
            return {'error': f'opened at {got["frame"]}, not under {x},{y}'}
        click = [['down'], ['sleep', 60], ['up']]
        if how == 'small':
            click = [['move', x - 3, y - 2], ['sleep', 20], ['move', x, y], ['sleep', 120], *click]
        elif how == 'far':
            path = [['move', x + 15 * min(k, 20 - k), y + 5 * min(k, 20 - k)] for k in range(1, 21)]
            click = [s for m in path for s in (m, ['sleep', 12])] + [['sleep', 120], *click]
        elif how == 'title':
            click = [*click, ['sleep', 80], *click]
        elif how == 'held':
            click = [['down'], ['sleep', 150], ['tell'], ['sleep', 250], ['up'], ['sleep', 700], *click]
        started = now()
        told = self.shell.pointer(*click)
        time.sleep(0.4)
        t['max'] = bool((self.shell.window(w[0]) or {}).get('max'))
        t['behind'] = sum(e[1] == 'press' for e in self.behind()[n0:])
        events = self.close(*w)
        if side == 'B' and '0' in told:
            return {'error': 'the first report did not wait'}
        t['front'] = sum(e[1] == 'press' for e in events)
        # where in the window (a GTK 3 one does not say), the releases too for the plain X windows
        t['at'] = [[round(v) for v in e[-2:]] for e in events if e[1] in ('press', 'release') and len(e) > 3]
        t['painted'] = got['painted']
        t['entered'] = next((e[0] for e in events if e[1] == 'enter' and e[0] < started), None)
        t['even'] = next((e[0] for e in reversed(events) if e[1] in ('counter', 'draw', 'draw_end')), None)
        return t


def run():
    b = Bench()
    b.start()
    sides = os.environ.get('TARGETS', 'R B').split()
    cases = (os.environ.get('CASES') or CASES).split()
    if os.environ.get('NO_EXTENSION'):
        cases = [c for c in cases if not c.endswith((':late', ':held'))]
        print('this GNOME Shell does not load the window extension: no case late or held')
    n = int(os.environ.get('N', 5))
    rows = {(c, s): [] for c in cases for s in sides}
    with open(os.path.join(b.out, 'trials.jsonl'), 'a', buffering=1) as f:
        for c in cases:
            for i in range(n):
                for s in sides:
                    t = b.trial(s, c)
                    if 'error' in t:
                        t = b.trial(s, c)
                    rows[c, s].append(t)
                    f.write(json.dumps({'case': c, 'side': s, 'i': i, **t}) + '\n')
    b.close(*b.back)
    failed = 0
    print(f'the clicks the new window missed, of {n} each (a double click counts once):')
    for c in cases:
        lost = {}
        text = []
        for s in sides:
            r = [t for t in rows[c, s] if 'error' not in t]
            # (the GTK 3 window notes each press twice)
            presses = 1 if not c.endswith('held') else 4 if c.startswith('g3') else 2
            nobody = sum(not t['behind'] and t['front'] < presses and not t['max'] for t in r)
            lost[s] = sum(t['behind'] > 0 for t in r) + nobody
            extra = f', {nobody} of them to nobody' if nobody else ''
            if c.endswith('title'):
                extra += f', maximised {sum(t["max"] for t in r)}'
            if c.endswith('during'):
                extra += f' (in the freeze {sum(t["during"] > 0 for t in r)}, frozen then {sum(t["frozen"] for t in r)})'
            text.append(f'{s} {lost[s]} of {len(r)}{extra}')
            if len(r) < n:
                print(f'FAIL {c} on {s}: {n - len(r)} without a result: {[t["error"] for t in rows[c, s] if "error" in t]}')
                failed += 1
        # (a pixel apart is the same point: the title bars of the two can differ by 2 px, and the pointer rests in the
        # middle of the window)
        points = {s: {tuple(p) for t in rows[c, s] for p in t.get('at', [])} for s in sides}
        moved = len(points) == 2 and [p for p in points['B'] if not any(abs(p[0] - q[0]) < 2 and abs(p[1] - q[1]) < 2
                                                                        for q in points['R'])]
        if moved:
            text.append(f'on B at {sorted(points["B"])}, on R at {sorted(points["R"])}')
        bad = bool(moved) or 'B' in lost and lost['B'] > lost.get('R', 0)
        failed += bad
        print(f'{"FAIL" if bad else "ok  "} {c:16} {"; ".join(text)}')
    print(f'run_first_click.sh: {failed} failed')
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    {'gtk4': gtk4, 'shaped': shaped, 'run': run}[sys.argv[1]](*sys.argv[2:])
