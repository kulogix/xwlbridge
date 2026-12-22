#!/usr/bin/env python3
"""The title bar's buttons (Minimise, Maximise, Close), press by press, for run_buttons.sh.

R is an X window on GNOME's own Xwayland (its title bar is mutter-x11-frames', a GTK 4 header bar), B the same X
client shown by the bridge, whose title bar the bridge draws. One mouse (relative motion: ct_input.py's rmove) does
the same on both: a press, sliding off the button and back, another button on it, another mouse button, clicks in a
row. After each step the script reads what happened (WM_DELETE_WINDOW at the client, the window maximised, minimised
or moved, the window menu), and at each `look` the colours of the three controls in a screenshot. B must do and show
what R does.

  header_buttons.py client LOG TITLE    the X client: one JSON line per event, WM_DELETE_WINDOW only logged
  header_buttons.py run [SIDES]         the cases on R and B (default "R B"), then the checks; the environment is
                                        margins.py's: OUT, RDISPLAY/RXAUTH, BDISPLAY, and its probe files; the
                                        probe extension also takes `shot X Y W H PATH` (run_buttons.sh has it).
                                        CASES=a,b picks cases

SPDX-License-Identifier: MIT
"""
import json
import os
import select
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def client(log_path, title):
    from Xlib import X, display
    d = display.Display()
    s = d.screen()
    atom = d.intern_atom
    log = open(log_path, 'a', buffering=1)

    def record(kind, **fields):
        fields.update(kind=kind, t=time.monotonic())
        log.write(json.dumps(fields) + '\n')

    w = s.root.create_window(50, 100, 400, 220, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                             background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask | X.ButtonPressMask | X.ButtonReleaseMask |
                             X.PointerMotionMask | X.EnterWindowMask | X.LeaveWindowMask)
    w.set_wm_name(title)
    w.set_wm_class('header-buttons', 'HeaderButtons')
    w.set_wm_protocols([atom('WM_DELETE_WINDOW')])
    w.map()
    d.flush()
    g = w.get_geometry()
    record('geometry', width=g.width, height=g.height)
    names = {X.ButtonPress: 'press', X.ButtonRelease: 'release', X.MotionNotify: 'motion',
             X.EnterNotify: 'enter', X.LeaveNotify: 'leave'}
    while True:
        if not d.pending_events():
            select.select([d.fileno()], [], [], 0.2)
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ClientMessage and e.data[1][0] == atom('WM_DELETE_WINDOW'):
                record('delete', time=e.data[1][1])
            elif e.type == X.ConfigureNotify:
                record('geometry', width=e.width, height=e.height)
            elif e.type in names:
                record(names[e.type], detail=e.detail, x=e.event_x, y=e.event_y)


# A case is a list of steps: a point to move to (C, M, N: the centre of Close, Maximise, Minimise; T: the title;
# X: the content; D: the desktop beside the window; Ci: 1 px inside Close's left edge; Mr: 1 px inside Maximise's
# right edge; Ni, No: 1 px inside and 2 px outside Minimise's left edge), @DX,DY (by that much, a pixel at a time, as
# a hand moves), +B or -B (mouse button B down or up), `look` (the controls' colours), `closemenu`, `max` (the window
# is maximised first). A step with a trailing ! goes on at once (clicks in a row); the others are followed by what
# happened. A case whose first step is `middle=ACTION` runs with that action for a middle click on the title bar
# (GNOME's action-middle-click-titlebar; R's frames client hears of it through gnome-settings-daemon, so only where
# run_buttons.sh could start that: XSETTINGS_ON_R).
CASES = {
    'hover': ['C', 'look', 'M', 'look', 'N', 'look', 'T', 'look'],
    'leave-over-close': ['C', 'look', 'D', 'look'],
    'click-close': ['C', '+1', 'look', '-1', 'look'],
    'click-maximise': ['M', '+1', 'look', '-1'],
    'click-restore': ['max', 'M', '+1', '-1'],
    'click-minimise': ['N', '+1', 'look', '-1'],
    'close-move-on-it': ['C', '+1', '@6,0', 'look', '-1'],
    'close-move-8': ['C', '+1', '@8,0', '-1'],
    'close-move-9': ['C', '+1', '@9,0', '-1'],
    'close-off': ['Ci', '+1', '@-4,0', 'look', '-1', 'look'],
    'close-off-and-back': ['Ci', '+1', '@-4,0', 'look', '@4,0', 'look', '-1', 'look'],
    'maximise-onto-close': ['Mr', '+1', '@5,0', 'look', '-1', 'look'],
    'close-drag': ['C', '+1', '@-60,30', 'look', '-1', 'look'],
    'close-drag-and-back': ['C', '+1', '@-30,0', '@30,0', '-1'],
    'close-drag-to-content': ['C', '+1', '@-40,90', '-1'],
    'close-right': ['C', '+3', 'look', '-3', 'look', 'closemenu', 'look'],
    'close-middle': ['C', '+2', 'look', '-2', 'look'],
    'close-middle-off': ['Ci', '+2', '@-4,0', 'look', '-2'],
    'close-middle-drag': ['C', '+2', '@-60,30', 'look', '-2'],
    'maximise-right': ['M', '+3', 'look', '-3'],
    'title-middle': ['T', '+2', '-2'],
    'title-right': ['T', '+3', '-3'],
    'title-middle-action': ['middle=toggle-maximize', 'T', '+2', '-2'],
    'close-middle-action': ['middle=toggle-maximize', 'C', '+2', '-2'],
    'close-middle-action-then-right': ['middle=toggle-maximize', 'C', '+2', '+3', '-3', '-2'],
    'close-left-then-right': ['C', '+1', '+3', 'look', '-3', 'look', '-1', 'look'],
    'close-left-then-middle': ['C', '+1', '+2', 'look', '-2', 'look', '-1', 'look'],
    'close-left-right-left-up': ['C', '+1', '+3', '-1', 'look', '-3', 'look'],
    'close-middle-then-left': ['C', '+2', '+1', 'look', '-1', 'look', '-2', 'look'],
    'close-back-button': ['C', '+8', 'look', '-8'],
    'close-twice': ['C', '+1!', '-1!', '+1!', '-1'],
    'button-then-title': ['Ni', '+1!', '@-3,0!', '-1!', '+1!', '-1'],
    'title-then-button': ['No', '+1!', '-1!', '@3,0!', '+1!', '-1'],
    'title-twice': ['T', '+1!', '-1!', '+1!', '-1'],
    'title-drag': ['T', '+1', '@60,40', '-1'],
    'content-press-over-close': ['X', '+1', 'C', 'look', '-1', 'look'],
    'content-press-over-the-title-and-back': ['X', '+1', 'T', 'X', '-1'],
    'content-press-then-right-over-close': ['X', '+1', 'C', '+3', '-3', '-1'],
}
CONTROLS = ('N', 'M', 'C')


def run(sides):
    sys.path.insert(0, HERE)
    sys.dont_write_bytecode = True
    import margins as m
    from PIL import Image
    ct = m.ct_input
    m.INPUT = ct.Input()
    m.INPUT.wait()
    out = m.OUT

    class Side:
        def __init__(self, who):
            env = {'WAYLAND_DISPLAY': None}
            if who == 'R':
                env.update(DISPLAY=os.environ['RDISPLAY'], XAUTHORITY=os.environ.get('RXAUTH', ''))
            else:
                env.update(DISPLAY=os.environ['BDISPLAY'], XAUTHORITY=None)
            title = f'hb-{who}'
            self.who = who
            self.c = m.Client(title, ['python3', f'{HERE}/header_buttons.py', 'client', f'{out}/{title}.jsonl', title],
                              f'{out}/{title}.jsonl', env)
            self.ok = self.c.mapped()
            if self.ok:
                self.c.place()
            self.shots = 0

        def point(self, name):
            fx, fy, fw, fh = self.c.base
            if self.max:
                r = m.win(self.c.title)
                fx, fy, fw, fh = r['x'], r['y'], r['w'], r['h']
            right = fx + fw
            y = fy + 18
            return {'C': (right - 18, y), 'M': (right - 51, y), 'N': (right - 84, y), 'T': (fx + 120, y),
                    'X': (fx + 200, fy + 140), 'D': (right + 90, y), 'Ci': (right - 32, y), 'Mr': (right - 38, y),
                    'Ni': (right - 98, y), 'No': (right - 101, y)}[name]

        def state(self):
            """What happened since the case began."""
            r = m.win(self.c.title)
            ev = self.c.events(self.mark)
            did = []
            n = sum(e['kind'] == 'delete' for e in ev)
            if n:
                did.append('delete' if n == 1 else f'delete x{n}')
            if r is None or r.get('min'):
                did.append('minimised')
            elif r['max'] != self.max:
                did.append('maximised' if r['max'] else 'restored')
            elif not self.max and (r['x'], r['y']) != self.c.base[:2]:
                did.append('moved')
            if ((m.state().get('menu') or {}).get('visible')):
                did.append('menu')
            # (the X client's own button: a drag from its content over the title bar)
            if any(e['kind'] == 'release' for e in ev):
                did.append('released')
            return '+'.join(did) or '-'

        def look(self, case):
            """The controls' circle (four points 9 px from the centre, clear of the glyph) and glyph colours."""
            self.shots += 1
            path = f'{out}/hb.{self.who}.{SCHEME}.{case}.{self.shots}.png'
            cx, cy = self.point('N')
            m.cmd('shot', '', cx - 20, cy - 18, 105, 37, path)
            m.wait(lambda: os.path.exists(path + '.done'), 5)
            img = Image.open(path).convert('RGB')
            res = {}
            for i, b in enumerate(CONTROLS):
                x, y = 20 + 33 * i, 18
                px = [img.getpixel(p) for p in ((x - 9, y), (x + 8, y), (x, y - 9), (x, y + 8))]
                circle = tuple(sorted(p[c] for p in px)[1] for c in range(3))
                inner = [img.getpixel((x + dx, y + dy)) for dx in range(-6, 6) for dy in range(-6, 6)]
                # the glyph is the colour farthest from the circle's
                res[b] = circle, max(inner, key=lambda p: sum(abs(u - v) for u, v in zip(p, circle)))
            return res

        def reset(self, want_max=False):
            m.move(*m.PARK)
            if (m.state().get('menu') or {}).get('visible'):
                m.cmd('closemenu')
            m.cmd('normal', self.c.title)
            self.max = False
            self.c.reset()
            if want_max:
                m.cmd('max', self.c.title)
                m.wait(lambda: (r := m.win(self.c.title)) and r['max'], 3)
                m.settle(self.c.title)
                self.max = True

        def run(self, case, steps):
            self.reset('max' in steps)
            action = next((s[7:] for s in steps if s.startswith('middle=')), None)
            if action:
                middle_action(action)
            time.sleep(0.5)     # no double click with the last case
            self.mark = self.c.mark()
            res = []
            first = True
            for step in steps:
                quick = step.endswith('!')
                s = step.rstrip('!')
                if s == 'max' or s.startswith('middle='):
                    continue
                if s == 'look':
                    time.sleep(0.45)    # GTK fades a control's colour in 200 ms
                    res.append(('look', self.look(case)))
                    continue
                if s == 'closemenu':
                    m.cmd('closemenu')
                elif s[0] in '+-':
                    m.INPUT.button({8: 0x113}.get(int(s[1]), int(s[1])), s[0] == '+')
                elif s[0] == '@':
                    dx, dy = (int(v) for v in s[1:].split(','))
                    (x, y), n = m.INPUT.last, max(abs(dx), abs(dy))
                    for i in range(1, n + 1):
                        m.INPUT.rmove(round(x + dx * i / n), round(y + dy * i / n))
                        time.sleep(0.006)
                else:
                    x, y = self.point(s)
                    if first:
                        # onto the point from beside the window, then a pixel more (the enter, then a motion)
                        m.move(*self.point('D'))
                        time.sleep(0.1)
                        m.INPUT.rmove(x - 1, y)
                        time.sleep(0.1)
                        first = False
                    m.INPUT.rmove(x, y)
                if quick:
                    time.sleep(0.04)
                    continue
                time.sleep(0.35 if s[0] in '+-@c' else 0.15)
                res.append((s, self.state()))
            if action:
                middle_action('none')
            seen = [e for e in self.c.events(self.mark) if e['kind'] in ('press', 'release', 'motion')]
            res.append(('client', '+'.join(sorted({e['kind'] for e in seen})) or '-'))
            return res

    def middle_action(action):
        os.system(f'gsettings set org.gnome.desktop.wm.preferences action-middle-click-titlebar {action}')
        time.sleep(1.5)     # both sides follow the setting live

    def show(res):
        parts = []
        for k, v in res:
            if k == 'look':
                parts.append('look ' + ' '.join(f"{b}={'%02x%02x%02x' % tuple(c)}/{'%02x%02x%02x' % tuple(g)}"
                                                for b, (c, g) in v.items()))
            else:
                parts.append(f'{k}: {v}')
        return '; '.join(parts)

    def near(a, b, tol):
        return all(abs(x - y) <= tol for x, y in zip(a, b))

    global SCHEME
    only = [c for c in os.environ.get('CASES', '').split(',') if c]
    schemes = os.environ.get('SCHEMES', 'light').split(',')
    got = {}
    for SCHEME in schemes:
        os.system('gsettings set org.gnome.desktop.interface color-scheme ' +
                  ('prefer-dark' if SCHEME == 'dark' else 'default'))
        time.sleep(1)
        for who in sides:
            side = Side(who)
            if not side.ok:
                m.check(f'header buttons: the X client maps on {who}', 'no', 'yes')
                side.c.stop()
                continue
            for case, steps in CASES.items():
                if only and case not in only:
                    continue
                if SCHEME != 'light' and 'look' not in steps:
                    continue
                if steps[0].startswith('middle=') and not os.environ.get('XSETTINGS_ON_R'):
                    print(f'  {who} {case}: skipped (no gsd-xsettings on R)', flush=True)
                    continue
                res = side.run(case, steps)
                got[SCHEME, case, who] = res
                print(f'  {who} {SCHEME} {case}: {show(res)}', flush=True)
            side.reset()
            side.c.stop()
    if set(sides) >= {'R', 'B'}:
        for (scheme, case, who), r in got.items():
            b = got.get((scheme, case, 'B'))
            if who != 'R' or b is None:
                continue
            def did(res): return [(k, v) for k, v in res if k not in ('look', 'client')]
            m.check(f'header {scheme} {case}: B does what R does at each step', did(b), did(r))
            for i, ((k, lb), (_, lr)) in enumerate(zip([x for x in b if x[0] == 'look'], [x for x in r if x[0] == 'look'])):
                bad = [f'{c}: B {lb[c]} R {lr[c]}' for c in CONTROLS
                       if not (near(lb[c][0], lr[c][0], 3) and near(lb[c][1], lr[c][1], 12))]
                m.check(f'header {scheme} {case}: look {i + 1} is R\'s (the controls\' circles and glyphs)',
                        '; '.join(bad) or 'same', 'same')
    m.INPUT.close()
    print(f'\nheader_buttons.py: {m.PASS[0]} passed, {m.FAIL[0]} failed', flush=True)
    return 0 if m.FAIL[0] == 0 else 1


SCHEME = 'light'

if __name__ == '__main__':
    if sys.argv[1] == 'client':
        client(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == 'run':
        sys.exit(run((sys.argv[2] if len(sys.argv) > 2 else 'R B').split()))
    else:
        sys.exit(__doc__)
