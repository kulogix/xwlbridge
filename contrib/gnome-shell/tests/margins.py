#!/usr/bin/env python3
"""margins.py: the measurement driver of run_margins.sh (V5m: the pointer zones around a window).

run_margins.sh starts a headless gnome-shell with a probe extension (it writes every window's frame
rect, the pointer, what the stage picks under it, the cursor sprite and the window menu to $OUT, and
takes commands from $OUT/cmd) and the bridge, then runs this with one section name:

  margins.py probes        a/b/c: geometry_probe.py --kind main|subsurface|plane
  margins.py gtk           d: GTK 4 header bar and CSS-shadow windows, 3 px outside the right edge
  margins.py tile          e: Super+Left on a geometry_probe.py --kind main window
  margins.py zones         f: R (an X window on GNOME's own Xwayland, framed by mutter), B (the same X
                           client shown by the bridge) and GTK 4 beside them: the points of
                           README-margins.md, then the header double click, the window menu, the
                           cursors, a fixed-size window and tiled windows; then B is checked against R

Every window is measured alone over the empty desktop (the others are not running), so a press that
falls through is "none", never another window's.  One RemoteDesktop/EIS session (ct_input.Input)
gives the whole run one pointer.  Each point is relative to the window's frame rect
(get_frame_rect: the visible frame) and measured once at its pixel's top-left corner (an exact
integer, "i") and/or at its centre (+0.5, "c"): integer boundaries are ill-conditioned in mutter's
float pick, so the two are separate rows.  Each point is one press-drag (40 px outward, 30 px along
the edge) after a move away to an empty spot and back, at least GAP s after the previous press (no
double click); it records whether the client got the press, what the stage picked there, the
cursor sprite, and the frame change, classified as none / move / maximize / resize EDGE.

Environment: OUT (the run directory), RDISPLAY/RXAUTH (GNOME's Xwayland), BDISPLAY (the bridge's
display), FULL=1 for the full sweep (default: the regression subset).  Results: $OUT/<section>.tsv
and the printed tables; exit status 0 when every check passed.  SPDX-License-Identifier: MIT
"""
import json
import os
import signal
import subprocess
import sys
import time

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ct_input  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
OUT = os.environ['OUT']
FULL = os.environ.get('FULL') == '1'
PARK = (1250.5, 705.5)     # an empty spot of the 1280x720 desktop, far from every window
GAP = 1.0                  # seconds between two presses (GTK's and the bridge's double click is 400 ms)
BASE = (400, 200)          # the frame origin every window is measured at
PASS = [0]
FAIL = [0]


def check(what, got, want):
    if got == want:
        PASS[0] += 1
        print(f'ok   {what}', flush=True)
    else:
        FAIL[0] += 1
        print(f'FAIL {what}: got [{got}], want [{want}]', flush=True)


def note(text):
    print(f'note {text}', flush=True)


# ------------------------------------------------------------------ the probe extension

def _read_json_lines(path):
    try:
        with open(path) as f:
            return [json.loads(line) for line in f if line.strip()]
    except (OSError, ValueError):
        return []


def rows():
    return _read_json_lines(f'{OUT}/desk.jsonl')


def win(title):
    return next((r for r in rows() if r['title'] == title), None)


def state():
    try:
        with open(f'{OUT}/state.json') as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def cmd(*words):
    tmp = f'{OUT}/cmd.tmp'
    with open(tmp, 'w') as f:
        f.write('\t'.join(str(w) for w in words) + '\n')
    os.rename(tmp, f'{OUT}/cmd')
    end = time.monotonic() + 3
    while os.path.exists(f'{OUT}/cmd') and time.monotonic() < end:
        time.sleep(0.01)
    time.sleep(0.06)


def rect(r):
    return (r['x'], r['y'], r['w'], r['h']) if r else None


def wait(pred, timeout, step=0.03):
    end = time.monotonic() + timeout
    while True:
        v = pred()
        if v or time.monotonic() >= end:
            return v
        INPUT.pump()
        time.sleep(step)


def settle(title, timeout=2.0):
    """The frame once it stopped changing (3 equal reads 60 ms apart)."""
    time.sleep(0.25)
    last, same = None, 0
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        r = win(title)
        cur = (rect(r), r and r['max']) if r else None
        same = same + 1 if cur == last else 0
        last = cur
        if same >= 2:
            break
        time.sleep(0.06)
    return win(title)


# ------------------------------------------------------------------ input

INPUT = None
_last_press = [0.0]


def move(x, y):
    INPUT.move(x, y)


def at(x, y):
    # twice: the second motion is handled after the first one's enter
    move(PARK[0], PARK[1])
    time.sleep(0.05)
    move(x, y)
    time.sleep(0.05)
    move(x, y)


def pointer_at(x, y, timeout=1.0):
    def ok():
        s = state()
        p = s.get('ptr')
        return s if p and abs(p[0] - x) < 1e-3 and abs(p[1] - y) < 1e-3 and s.get('t', 0) > t0 else None
    t0 = time.time() * 1000
    time.sleep(0.06)
    return wait(ok, timeout) or state()


def gap():
    dt = time.monotonic() - _last_press[0]
    if dt < GAP:
        time.sleep(GAP - dt)


def button(b, pressed):
    if pressed:
        _last_press[0] = time.monotonic()
    INPUT.button(b, pressed)


def press_drag(x, y, dx, dy, b=1):
    gap()
    button(b, True)
    for i in range(1, 13):
        move(x + dx * i / 12, y + dy * i / 12)
        time.sleep(0.015)
    time.sleep(0.03)
    button(b, False)


def click(b=1, times=1):
    gap()
    for i in range(times):
        if i:
            time.sleep(0.06)
        button(b, True)
        time.sleep(0.03)
        button(b, False)


def keys(*chord):
    for k in chord:
        INPUT.key(k, True)
        time.sleep(0.03)
    for k in reversed(chord):
        INPUT.key(k, False)
        time.sleep(0.03)


# ------------------------------------------------------------------ clients

class Client:
    def __init__(self, title, argv, log, env=None, kind='x11', stderr=None):
        self.title, self.log, self.kind = title, log, kind
        self.argv, self.stderr = argv, stderr
        e = dict(os.environ)
        e.update(env or {})
        for k, v in list(e.items()):
            if v is None:
                del e[k]
        self.env = e
        self.base = None
        self.content = None
        self.start()

    def start(self, mode='w'):
        self.err = open(self.stderr or f'{OUT}/{self.title}.err', mode)
        self.out = open(f'{OUT}/{self.title}.out', mode) if self.kind != 'probe' else open(self.log, mode)
        self.p = subprocess.Popen(self.argv, env=self.env, stdout=self.out, stderr=self.err)

    def restart(self):
        """The window went away (a press closed it): a new one, at the base frame."""
        print(f'warn {self.title}: the window is gone; starting it again', flush=True)
        self.stop()
        self.start('a')
        if self.mapped():
            self.reset()

    def mapped(self, timeout=20):
        ok = wait(lambda: (r := win(self.title)) and r['w'] > 0 and r['h'] > 0, timeout)
        if not ok:
            return False
        time.sleep(0.5)
        return True

    def stop(self):
        try:
            self.p.send_signal(signal.SIGTERM)
            self.p.wait(5)
        except (subprocess.TimeoutExpired, ProcessLookupError):
            self.p.kill()
        wait(lambda: win(self.title) is None, 5)
        self.out.close()
        self.err.close()

    def place(self, origin=BASE, size=None):
        """Normal state, the frame at origin with its own (or the given) size: the base frame."""
        r = settle(self.title)
        w, h = size or (r['w'], r['h'])
        self.base = (origin[0], origin[1], w, h)
        self.content = self.x_size()
        # the buffer rect's offset from the frame rect (R: GTK's invisible borders): a reset is only done
        # when the desktop shows that again (a stale buffer rect is a window still on its way back)
        self.borders = (r['x'] - r['bx'], r['y'] - r['by'], r['bw'] - r['w'], r['bh'] - r['h'])
        return self.reset()

    def consistent(self, r):
        return getattr(self, 'borders', None) is None or \
            (r['x'] - r['bx'], r['y'] - r['by'], r['bw'] - r['w'], r['bh'] - r['h']) == self.borders

    def x_size(self):
        """An X client's own size, as its last ConfigureNotify told it (None for other clients)."""
        if self.kind != 'x11':
            return None
        geo = [e for e in self.events(0) if e.get('kind') == 'geometry']
        return (geo[-1]['width'], geo[-1]['height']) if geo else None

    def reset(self):
        for i in range(40):
            r = win(self.title)
            if r is None and i > 3:
                break
            if r and rect(r) == self.base and not r['max'] and self.consistent(r):
                # the frame is back; an X client also has its own size back (the bridge's X window follows
                # the desktop's configure a little later): a press before that hits the old X geometry
                if self.content is not None:
                    wait(lambda: self.x_size() == self.content, 1.5)
                    time.sleep(0.15)
                return True
            if r and r['max']:
                cmd('normal', self.title)
            cmd('frame', self.title, *self.base)
            cmd('move', self.title, self.base[0], self.base[1])
            time.sleep(0.15)
        print(f'warn {self.title}: cannot reset its frame to {self.base} (it is {rect(win(self.title))})', flush=True)
        return False

    def mark(self):
        try:
            return os.path.getsize(self.log)
        except OSError:
            return 0

    def events(self, mark):
        try:
            with open(self.log, 'rb') as f:
                f.seek(mark)
                data = f.read().decode(errors='replace')
        except OSError:
            return []
        if self.kind == 'probe':
            return [line for line in data.splitlines() if line.startswith('EVT ')]
        out = []
        for line in data.splitlines():
            try:
                out.append(json.loads(line))
            except ValueError:
                pass
        return out

    def presses(self, mark):
        ev = self.events(mark)
        if self.kind == 'probe':
            return [e for e in ev if e.startswith('EVT button 272 press')]
        return [e for e in ev if e.get('kind') == 'press']


def x11_client(title, display, xauth, variant=None):
    argv = ['python3', f'{HERE}/ct_clients.py', 'x11', f'{OUT}/{title}.jsonl', title]
    if variant:
        argv.append(variant)
    env = {'DISPLAY': display, 'WAYLAND_DISPLAY': None, 'XAUTHORITY': xauth}
    return Client(title, argv, f'{OUT}/{title}.jsonl', env)


def gtk_client(title, variant, wldebug=False):
    argv = ['python3', f'{HERE}/ct_clients.py', 'gtk4', f'{OUT}/{title}.jsonl', title, variant]
    env = {'DISPLAY': None}
    if wldebug:
        env['WAYLAND_DEBUG'] = 'client'
    return Client(title, argv, f'{OUT}/{title}.jsonl', env, kind='gtk', stderr=f'{OUT}/{title}.wl')


def probe_client(kind):
    title = f'v5m geometry probe ({kind})'
    return Client(title, ['python3', f'{HERE}/geometry_probe.py', kind], f'{OUT}/probe-{kind}.log', kind='probe')


# ------------------------------------------------------------------ points

# outward and along-the-edge unit vectors of a drag from each side (along: away from the corner)
DRAG = {'L': (-40, 30), 'R': (40, 30), 'T': (30, -40), 'B': (30, 40)}
CORNER_DRAG = {('NW', 'T'): (30, -40), ('NW', 'L'): (-40, 30), ('NE', 'T'): (-30, -40),
               ('NE', 'R'): (40, 30), ('SW', 'B'): (30, 40), ('SW', 'L'): (-40, -30),
               ('SE', 'B'): (-30, 40), ('SE', 'R'): (40, -30)}
DIAG_DRAG = {'NW': (-40, -30), 'NE': (40, -30), 'SW': (-40, 30), 'SE': (40, 30)}


def side_point(f, side, d):
    """The pixel d px outside side (d = 0 the frame's own outermost pixel, < 0 inside), mid-edge."""
    fx, fy, fw, fh = f
    return {'L': (fx - d, fy + fh // 2), 'R': (fx + fw - 1 + d, fy + fh // 2),
            'T': (fx + fw // 2, fy - d), 'B': (fx + fw // 2, fy + fh - 1 + d)}[side]


def corner_point(f, corner, edge, d, k):
    """3 px (d) outside edge, k px along it from corner (k = 0: the frame's corner pixel's row/column)."""
    fx, fy, fw, fh = f
    left, right, top, bottom = fx, fx + fw - 1, fy, fy + fh - 1
    xk = left + k if corner[1] == 'W' else right - k
    yk = top + k if corner[0] == 'N' else bottom - k
    if edge == 'T':
        return (xk, top - d)
    if edge == 'B':
        return (xk, bottom + d)
    if edge == 'L':
        return (left - d, yk)
    return (right + d, yk)


def diag_point(f, corner, d):
    fx, fy, fw, fh = f
    x = fx - d if corner[1] == 'W' else fx + fw - 1 + d
    y = fy - d if corner[0] == 'N' else fy + fh - 1 + d
    return (x, y)


def point_list(f, spec):
    """spec: a list of ('side', S, d, frac) | ('corner', C, E, d, k, frac) | ('diag', C, d, frac) |
    ('centre', frac); returns (name, x, y, dx, dy)."""
    out = []
    for s in spec:
        frac = s[-1]
        tag = 'c' if frac else 'i'
        if s[0] == 'side':
            _, side, d, _ = s
            x, y = side_point(f, side, d)
            name, (dx, dy) = f'{side}{d:+d}{tag}', DRAG[side]
        elif s[0] == 'corner':
            _, c, e, d, k, _ = s
            x, y = corner_point(f, c, e, d, k)
            name, (dx, dy) = f'{c}.{e}{d:+d}@{k}{tag}', CORNER_DRAG[(c, e)]
        elif s[0] == 'diag':
            _, c, d, _ = s
            x, y = diag_point(f, c, d)
            name, (dx, dy) = f'{c}.D{d:+d}{tag}', DIAG_DRAG[c]
        elif s[0] == 'at':
            # a frame-relative pixel (dx, dy from the frame's top-left pixel)
            _, ddx, ddy, _ = s
            x, y = f[0] + ddx, f[1] + ddy
            name, (dx, dy) = f'@{ddx:+d},{ddy:+d}{tag}', DRAG['T']
        elif s[0] == 'hb':
            # a pixel k rows above the header's bottom row (dx from the frame's left)
            _, ddx, k, _ = s
            x, y = f[0] + ddx, f[1] + HEADER[0] - 1 - k
            name, (dx, dy) = f'HB{ddx:+d},{k:+d}{tag}', DRAG['T']
        elif s[0] == 'hdr':
            _, side, k, _ = s
            fx, fy, fw, fh = f
            x, y = (fx + k if side == 'L' else fx + fw - 1 - k), fy + HEADER_ROW
            name, (dx, dy) = f'H{side}{k:+d}{tag}', DRAG['T']
        else:
            fx, fy, fw, fh = f
            x, y = fx + fw // 2, fy + fh // 2
            name, (dx, dy) = f'C{tag}', DRAG['R']
        out.append((name, x + frac, y + frac, dx, dy))
    return out


def classify(before, after):
    if after is None:
        return 'gone'
    if after.get('max'):
        return 'maximize'
    b, a = rect(before), rect(after)
    if a == (after['wx'], after['wy'], after['ww'], after['wh']) and a != b:
        return 'maximize'
    if a == b:
        return 'none'
    if a[2:] == b[2:]:
        return 'move'
    left = a[0] != b[0]
    right = a[0] + a[2] != b[0] + b[2]
    top = a[1] != b[1]
    bottom = a[1] + a[3] != b[1] + b[3]
    ns = 'N' if top and not bottom else 'S' if bottom and not top else '' if not (top or bottom) else '?'
    we = 'W' if left and not right else 'E' if right and not left else '' if not (left or right) else '?'
    return 'resize ' + (ns + we or '?')


def pick_of(st, title):
    p = st.get('pick') or {}
    if not p.get('title'):
        # nothing of a window: the stage (the empty desktop) or another actor (named, to see which)
        a = p.get('actor')
        return '-' if a in (None, 'MetaStage', 'ClutterStage', 'MetaBackgroundActor', 'MetaBackgroundGroup',
                            'Background', 'BackgroundActor') else f"-{a}:{p.get('w', 0):g}x{p.get('h', 0):g}"
    return 'win' if p['title'] == title else 'other:' + p['title']


def cursor_of(st):
    c = st.get('cursor')
    return 'x'.join(str(v) for v in c) if c else '-'


TSV_FIELDS = ['who', 'point', 'x', 'y', 'press', 'pressxy', 'drag', 'pick', 'cursor', 'before', 'after', 'blog']


def measure(c, who, pts, tsv, enter=False):
    """One press-drag per point on client c; rows appended to tsv (and returned)."""
    out = []
    for name, x, y, dx, dy in pts:
        c.reset()
        before = win(c.title)
        m = c.mark()
        bm = blog_size()
        at(x, y)
        pointer_at(x, y)
        time.sleep(0.1)
        st = state()
        press_drag(x, y, dx, dy)
        after = settle(c.title)
        pr = c.presses(m)
        late = []
        if c.kind == 'x11':
            # an X press carries its root pixel: one at another pixel is a press of an earlier point
            # delivered late (0.g), not this point's
            here = (int(x // 1), int(y // 1))
            late = [p for p in pr if 'root_x' in p and (p['root_x'], p['root_y']) != here]
            pr = [p for p in pr if p not in late]
        if after is None:
            c.restart()
        if c.kind == 'probe':
            ev = c.events(m)
            en = [e for e in ev if e.startswith('EVT enter')]
            mo = [e for e in ev if e.startswith('EVT motion')]
            first_enter = en[0].split(None, 2)[2] if en else 'none'
            first_motion = mo[0].split(None, 2)[2] if mo else '-'
            pxy = f'enter {first_enter} motion {first_motion}'
        else:
            pxy = ';'.join(f"{p.get('x'):g},{p.get('y'):g}" for p in pr if 'x' in p) or '-'
            if late:
                pxy += ' late:' + ';'.join(f"{p['root_x']},{p['root_y']}" for p in late)
        row = {'who': who, 'point': name, 'x': f'{x:g}', 'y': f'{y:g}', 'press': str(len(pr)), 'pressxy': pxy,
               'drag': classify(before, after), 'pick': pick_of(st, c.title), 'cursor': cursor_of(st),
               'before': ','.join(map(str, rect(before) or ())), 'after': ','.join(map(str, rect(after) or ())),
               'blog': f'{bm}-{blog_size()}'}
        out.append(row)
        tsv.write('\t'.join(row[k] for k in TSV_FIELDS) + '\n')
        tsv.flush()
        print(f"  {who:3} {name:14} {x:8g},{y:<8g} press={row['press']} pick={row['pick']:10} "
              f"cursor={row['cursor']:12} drag={row['drag']:12} {pxy if who in ('R', 'B') or c.kind == 'probe' else ''}",
              flush=True)
    return out


def blog_size():
    try:
        return os.path.getsize(f'{OUT}/bridge.log')
    except OSError:
        return 0


# ------------------------------------------------------------------ a/b/c: raw probes

def probe_points(f):
    spec = []
    for frac in (0.0, 0.5):
        for side in 'LRTB':
            for d in (3, 1, 0, -3):
                spec.append(('side', side, d, frac))
        spec.append(('diag', 'NW', 3, frac))
        spec.append(('centre', frac))
    return point_list(f, spec)


def section_probes():
    for kind in ('main', 'subsurface', 'plane'):
        print(f'\n=== {kind}', flush=True)
        c = probe_client(kind)
        if not c.mapped():
            check(f'{kind}: the probe window maps', 'no', 'yes')
            c.stop()
            continue
        c.place((300, 200), (388, 288))
        f = c.base
        with open(f'{OUT}/probe-{kind}.tsv', 'w') as tsv:
            res = measure(c, kind[:3], probe_points(f), tsv)
        c.stop()
        fx, fy = f[0], f[1]
        for r in res:
            name, x, y = r['point'], float(r['x']), float(r['y'])
            side, d = name[0], name[1:-1]
            d = int(d) if name[0] in 'LRTB' and name[1] in '+-' else None
            margin = d is not None and d > 0 or name.startswith('NW.')
            # exactly on a surface's or input region's edge: which side the float pick puts it is
            # not defined by the source (printed, not asserted)
            boundary = name in ('L+0i', 'T+0i', 'R+1i', 'B+1i') and kind != 'main'
            ev = r['pressxy']
            ex = f'{x - fx + 6:g} {y - fy + 6:g}'
            check(f'{kind} {name}: the press-drag did not resize or move the raw client', r['drag'], 'none')
            if boundary:
                note(f'{kind} {name}: on a boundary (ill-conditioned): {ev}, press {r["press"]}')
            elif kind == 'main':
                check(f'{kind} {name}: enter on the main surface at its surface-local point',
                      ev.split(' motion')[0], f'enter {ex} surface=main')
                check(f'{kind} {name}: the client got the press', r['press'], '1')
            elif kind == 'subsurface':
                if margin:
                    check(f'{kind} {name}: the margin enters the below sub-surface (canvas-local point)',
                          ev.split(' motion')[0], f'enter {ex} surface=sub')
                else:
                    check(f'{kind} {name}: the geometry enters the main surface (main-local point)',
                          ev.split(' motion')[0], f'enter {x - fx:g} {y - fy:g} surface=main')
                check(f'{kind} {name}: the client got the press', r['press'], '1')
            else:
                if margin:
                    check(f'{kind} {name}: outside the input region is dead', (ev.split(' motion')[0], r['press']),
                          ('enter none', '0'))
                else:
                    check(f'{kind} {name}: inside the input region gets the press', r['press'], '1')


# ------------------------------------------------------------------ d: GTK 4 CSD margin

def section_gtk():
    print('\n=== d: GTK 4, 3 px outside the right edge', flush=True)
    for title, variant in (('dheader', 'header'), ('dshadow', 'shadow')):
        c = gtk_client(title, variant, wldebug=True)
        if not c.mapped():
            check(f'd {title}: maps', 'no', 'yes')
            c.stop()
            continue
        c.place()
        f = c.base
        before = open(f'{OUT}/{title}.wl', errors='replace').read().count('.resize(')
        with open(f'{OUT}/gtk.tsv', 'a') as tsv:
            r = measure(c, title[:3], point_list(f, [('side', 'R', 3, 0.5)]), tsv)[0]
        after = open(f'{OUT}/{title}.wl', errors='replace').read().count('.resize(')
        c.stop()
        check(f'd {title}: a press-drag 3 px outside the right edge resizes the east edge', r['drag'], 'resize E')
        check(f'd {title}: GTK sent xdg_toplevel.resize', after > before, True)


# ------------------------------------------------------------------ e: Super+Left on the probe

def section_tile():
    print('\n=== e: Super+Left on --kind main', flush=True)
    c = probe_client('main')
    if not c.mapped():
        check('e: the probe maps', 'no', 'yes')
        c.stop()
        return
    c.place((200, 150), (388, 288))
    x, y = c.base[0] + 194.5, c.base[1] + 144.5
    at(x, y)
    click()
    time.sleep(0.3)
    keys('Super_L', 'Left')
    r = wait(lambda: (w := win(c.title)) and rect(w) != c.base and w, 3)
    r = settle(c.title)
    wa = (r['wx'], r['wy'], r['ww'], r['wh'])
    f = rect(r)
    print(f'e: before {c.base}; after {f}; work area {wa}', flush=True)
    check('e: Super+Left tiles the frame to the work area\'s left half', f, (wa[0], wa[1], wa[2] // 2, wa[3]))
    check('e: the 6 px surface margin lies outside the work area (left)', f[0] - 6 < wa[0], True)
    check('e: the 6 px surface margin lies outside the work area (top)', f[1] - 6 < wa[1], True)
    c.stop()


# ------------------------------------------------------------------ f: R / B / GTK 4

def full_spec():
    """README-margins.md section f's points (FULL=1): the depth sweep at centres, the header and the
    inside, all four corners' extent (NW/SE full, NE/SW spot), the diagonals."""
    spec = []
    for side in 'LRTB':
        for d in list(range(-6, 0)) + list(range(0, 21)):
            if d in (-5, -4, -2) and side != 'T':
                continue
            spec.append(('side', side, d, 0.5))
    # the header's own sides, at a row inside the header: is its edge band title bar too?
    # (on the right k <= 2: the bridge's controls are GNOME's session frame's, the rightmost one 3 px in from
    # the right edge and 3 px down, and a press-drag on one is its click: close would end the window)
    for k in (0, 1, 2, 3, 4, 5, 6):
        spec.append(('hdr', 'L', k, 0.5))
    for k in (0, 1, 2):
        spec.append(('hdr', 'R', k, 0.5))
    # the header's bottom rows and the rounding of its top corners (9x9 at each; on the right only the
    # pixels outside the bridge's controls, which begin 3 px in and 3 px down: a press there is its control)
    for k in range(0, 7):
        spec.append(('hb', 160, k, 0.5))
    for dy in range(0, 9):
        for dx in range(0, 9):
            spec.append(('at', dx, dy, 0.5))
            if dy >= 3 and dx >= 3:
                continue
            spec.append(('at', 319 - dx, dy, 0.5))
    for c in ('NW', 'SE'):
        for e in (c[0].replace('N', 'T').replace('S', 'B'), c[1].replace('W', 'L').replace('E', 'R')):
            for k in range(0, 33, 4):
                spec.append(('corner', c, e, 3, k, 0.5))
        for d in (1, 3, 6, 10):
            spec.append(('diag', c, d, 0.5))
        spec.append(('diag', c, 1, 0.0))
    for c in ('NE', 'SW'):
        for e in (c[0].replace('N', 'T').replace('S', 'B'), c[1].replace('W', 'L').replace('E', 'R')):
            for k in (0, 16, 28):
                spec.append(('corner', c, e, 3, k, 0.5))
        spec.append(('diag', c, 3, 0.5))
    spec.append(('centre', 0.5))
    return spec


def integer_spec(depth):
    """The integer rows: the boundary pixels (1 inside, the edge, 1 outside, the zone's last pixel and
    the first beyond it), per side."""
    spec = []
    for side in 'LRTB':
        d = depth.get(side, 0)
        for k in sorted({-1, 0, 1, d, d + 1}):
            spec.append(('side', side, k, 0.0))
    return spec


# the regression subset (run_margins.sh without --full); D and E are R's measured zone depth and
# corner extent (README-margins.md), the subset straddles both, and B is compared with R measured in
# the same run, so it holds whatever R does
D_R = 12
E_R = 24


def default_spec():
    spec = []
    for side in 'LRTB':
        for d in (-6, -3, -1, 0, 1, 3, 6, D_R - 1, D_R, D_R + 1, D_R + 4) + ((-2, -4, -5) if side == 'T' else ()):
            spec.append(('side', side, d, 0.5))
        for d in (-1, 0, 1, D_R, D_R + 1):
            spec.append(('side', side, d, 0.0))
    for c in ('NW', 'NE', 'SW', 'SE'):
        for e in (c[0].replace('N', 'T').replace('S', 'B'), c[1].replace('W', 'L').replace('E', 'R')):
            # R's extent: 24 from the top/left edge, 23 from the right/bottom one
            for k in (0, E_R - 4, E_R - 2, E_R - 1, E_R, E_R + 4):
                spec.append(('corner', c, e, 3, k, 0.5))
        spec.append(('diag', c, 3, 0.5))
    spec.append(('diag', 'NW', 1, 0.0))
    spec.append(('diag', 'SE', 1, 0.0))
    spec.append(('centre', 0.5))
    # the header: its dead bands (left, bottom) and the rounding of its top corners
    for k in (0, 3, 4, 6):
        spec.append(('hdr', 'L', k, 0.5))
    # (on the right the bridge's close control begins 3 px in: a press-drag there would close the window)
    for k in (0, 2):
        spec.append(('hdr', 'R', k, 0.5))
    for dx, dy in ((0, 0), (0, 7), (1, 4), (2, 2), (3, 2), (4, 1), (5, 1), (7, 0), (8, 0), (0, 8),
                   (319, 0), (319, 4), (319, 5), (318, 2), (317, 2), (316, 1), (315, 1), (313, 0), (312, 0)):
        spec.append(('at', dx, dy, 0.5))
    for k in (0, 3, 4, 6):
        spec.append(('hb', 160, k, 0.5))
    return spec


def depth_of(res):
    """The zone depth per side: the last d (centre rows, d > 0) whose drag resized that side."""
    want = {'L': 'resize W', 'R': 'resize E', 'T': 'resize N', 'B': 'resize S'}
    depth = {}
    for side in 'LRTB':
        ds = [int(r['point'][1:-1]) for r in res if r['point'][0] == side and r['point'][1] in '+-'
              and r['point'].endswith('c') and r['drag'] == want[side] and int(r['point'][1:-1]) > 0]
        depth[side] = max(ds) if ds else 0
    return depth


HEADER_ROW = 20   # a row inside both R's (39 px: GTK's own theme here, v_realr) and B's (37 px) header
HEADER = [39]     # the measured window's header height (its frame minus its X content), for 'hb' points


def header_points(f):
    rows = [(0.5, d) for d in (0, -1, -2, -3, -4, -5, -6, -8)] if FULL else [(0.5, d) for d in (0, -2, -4, -6)]
    rows += [(0.0, d) for d in (0, -3, -6)]
    return [point_list(f, [('side', 'T', d, frac)])[0] for frac, d in rows]


def double_clicks(c, who, f, tsv):
    print(f'  --- {who}: header double click', flush=True)
    res = []
    for name, x, y, _dx, _dy in header_points(f):
        c.reset()
        before = win(c.title)
        at(x, y)
        pointer_at(x, y)
        m = c.mark()
        click(1, 2)
        after = settle(c.title)
        cls = classify(before, after)
        row = {'who': who, 'point': 'dbl:' + name, 'x': f'{x:g}', 'y': f'{y:g}', 'press': str(len(c.presses(m))),
               'pressxy': '-', 'drag': cls, 'pick': '-', 'cursor': '-',
               'before': ','.join(map(str, rect(before) or ())), 'after': ','.join(map(str, rect(after) or ())),
               'blog': '-'}
        tsv.write('\t'.join(row[k] for k in TSV_FIELDS) + '\n')
        print(f"  {who:3} dbl:{name:10} {x:8g},{y:<8g} press={row['press']} double click: {cls}", flush=True)
        res.append(row)
        if after and after['max']:
            cmd('normal', c.title)
            wait(lambda: (w := win(c.title)) and not w['max'], 3)
    return res


def window_menu(c, who, f):
    """A right click in the header's title area: where GNOME opens the window menu, against the
    pointer."""
    fx, fy, fw, fh = f
    x, y = fx + fw // 2 + 0.5, fy + 10.5
    c.reset()
    at(x, y)
    pointer_at(x, y)
    click(3)
    s = wait(lambda: (st := state()).get('menu', {}).get('visible') and st, 2) or {}
    menu = s.get('menu') or {}
    cmd('closemenu')
    wait(lambda: not state().get('menu', {}).get('visible'), 2)
    if not menu.get('visible'):
        print(f'  {who}: no window menu opened', flush=True)
        return None
    off = (round(menu['x'] - x, 1), round(menu['y'] - y, 1))
    print(f"  {who}: window menu at {menu['x']},{menu['y']} for the pointer at {x},{y}: offset {off}", flush=True)
    return off


CURSOR_POINTS = [('N', ('side', 'T', 3, 0.5)), ('NE', ('diag', 'NE', 3, 0.5)), ('NW', ('diag', 'NW', 3, 0.5)),
                 ('E', ('side', 'R', 3, 0.5)), ('S', ('side', 'B', 3, 0.5)), ('W', ('side', 'L', 3, 0.5)),
                 ('header', ('side', 'T', -2, 0.5))]


def cursors(c, who, f):
    """The desktop's cursor sprite (the probe extension dumps it as PNG + JSON) at one point of each
    zone and in the header's top band."""
    c.reset()
    for zone, spec in CURSOR_POINTS:
        name, x, y, _dx, _dy = point_list(f, [spec])[0]
        at(x, y)
        pointer_at(x, y)
        time.sleep(0.3)
        path = f'{OUT}/cursor.{zone}.{who}.png'
        for p in (path, path + '.json'):
            if os.path.exists(p):
                os.unlink(p)
        cmd('dump', path)
        wait(lambda: os.path.exists(path + '.json'), 3)


def compare_cursors(a, b):
    out = {}
    for zone, _spec in CURSOR_POINTS:
        pa, pb = f'{OUT}/cursor.{zone}.{a}.png', f'{OUT}/cursor.{zone}.{b}.png'
        if not (os.path.exists(pa + '.json') and os.path.exists(pb + '.json')):
            out[zone] = 'not dumped'
            continue
        r = subprocess.run(['python3', f'{HERE}/cursor_compare.py', pa, pb], capture_output=True, text=True)
        with open(f'{OUT}/cursor.{zone}.{a}-{b}.cmp', 'w') as f:
            f.write(r.stdout + r.stderr)
        same = 'drawn identically: yes' in r.stdout
        out[zone] = 'same' if same else 'differs (' + '; '.join(line for line in r.stdout.splitlines()
                                                                 if line.startswith(('R:', 'B:'))) + ')'
    return out


def frame_facts(c, who):
    """The frame against the X content (the X client's own size), and the X client's
    _NET_FRAME_EXTENTS."""
    r = win(c.title)
    ev = c.events(0)
    geo = [e for e in ev if e.get('kind') == 'geometry']
    ext = [e for e in ev if e.get('kind') == 'extents']
    cw, ch = (geo[-1]['width'], geo[-1]['height']) if geo else (None, None)
    facts = {'frame': rect(r), 'buffer': (r['bx'], r['by'], r['bw'], r['bh']), 'content': (cw, ch),
             'header': r['h'] - ch if ch else None, 'width-diff': r['w'] - cw if cw else None,
             'extents': ext[-1]['value'] if ext else None}
    print(f'  {who} frame facts: {facts}', flush=True)
    return facts


def run_window(c, who, tsv, spec_fn, extra=True):
    if not c.mapped():
        check(f'f {who}: {c.title} maps', 'no', 'yes')
        c.stop()
        return None
    c.place()
    f = c.base
    print(f'\n--- f {who} ({c.title}): frame {f}', flush=True)
    facts = frame_facts(c, who) if c.kind == 'x11' else {}
    HEADER[0] = facts.get('header') or 39
    res = measure(c, who, point_list(f, spec_fn()), tsv)
    if FULL:
        depth = depth_of(res)
        print(f'  {who}: zone depth per side (centre rows) {depth}', flush=True)
        res += measure(c, who, point_list(f, integer_spec(DEPTH.get('R') or depth)), tsv)
        if who == 'R':
            DEPTH['R'] = depth
    if not os.environ.get('SPEC'):
        res += double_clicks(c, who, f, tsv)
    menu = None
    if extra:
        menu = window_menu(c, who, f)
        cursors(c, who, f)
    c.stop()
    return {'res': {r['point']: r for r in res}, 'facts': facts, 'menu': menu, 'frame': f}


DEPTH = {}


def tile(c, key, base):
    """Super+KEY on c from its normal base frame (a click on its content gives it the keyboard
    first); returns the tiled frame."""
    cmd('normal', c.title)
    c.base = base
    c.reset()
    fx, fy, fw, fh = base
    at(fx + fw // 2 + 0.5, fy + fh - 20.5)
    click()
    time.sleep(0.4)
    keys('Super_L', key)
    wait(lambda: (w := win(c.title)) and rect(w) != base, 3)
    return rect(settle(c.title))


def fixed_and_tiled(rd, rx, bd):
    """M3: a window whose WM_NORMAL_HINTS min = max (no zones on R?); e on R/B: Super+Left and
    Super+Right, then the points beside the edge that is not against the screen."""
    out = {}
    spec = [('side', s, d, 0.5) for s in 'LRTB' for d in (1, 3, 6)] + \
           [('diag', c, 3, 0.5) for c in ('NW', 'SE')] + [('side', 'T', -2, 0.5)]
    with open(f'{OUT}/fixed.tsv', 'w') as tsv:
        for who, (d, a) in (('R', (rd, rx)), ('B', (bd, None))):
            c = x11_client(f'{who.lower()}fix', d, a, 'fixed')
            if not c.mapped():
                check(f'fixed {who}: maps', 'no', 'yes')
                c.stop()
                continue
            c.place()
            print(f'\n--- fixed-size {who}: frame {c.base}', flush=True)
            res = measure(c, who, point_list(c.base, spec), tsv)
            c.reset()
            _n, x, y, _dx, _dy = point_list(c.base, [('side', 'L', 3, 0.5)])[0]
            at(x, y)
            pointer_at(x, y)
            time.sleep(0.3)
            path = f'{OUT}/cursor.fixedW.{who}.png'
            cmd('dump', path)
            wait(lambda: os.path.exists(path + '.json'), 3)
            out[('fixed', who)] = {r['point']: r for r in res}
            c.stop()
    with open(f'{OUT}/tiled.tsv', 'w') as tsv:
        for who, (d, a) in (('R', (rd, rx)), ('B', (bd, None))):
            c = x11_client(f'{who.lower()}tile', d, a)
            if not c.mapped():
                check(f'tiled {who}: maps', 'no', 'yes')
                c.stop()
                continue
            c.place()
            base = c.base
            for key, side in (('Left', 'R'), ('Right', 'L')):
                tf = tile(c, key, base)
                r = win(c.title)
                print(f'\n--- tiled {who} Super+{key}: frame {tf}, work area '
                      f'{(r["wx"], r["wy"], r["ww"], r["wh"])}', flush=True)
                res = []
                c1, c2 = ('NE', 'SE') if side == 'R' else ('NW', 'SW')
                spec_t = [('side', side, d, 0.5) for d in (1, 3, 6, 10, 13, 0, -3)] + [('side', 'T', -2, 0.5)] + \
                         [('corner', c, side, 3, k, 0.5) for c in (c1, c2) for k in (0, 10, 30)]
                borders = c.borders
                for p in point_list(tf, spec_t):
                    if rect(win(c.title)) != tf:
                        c.borders = borders
                        tile(c, key, base)
                    # a tiled frame has other invisible borders (R: GTK drops its shadow on the tiled
                    # sides): measured as it is
                    c.base, c.borders = tf, None
                    res += measure(c, who, [(f'tile{key}.' + p[0],) + p[1:]], tsv)
                c.borders = borders
                out[('tiled', key, who)] = {r['point']: r for r in res}
                cmd('normal', c.title)
                c.base = base
                settle(c.title)
            c.stop()
    return out


def section_zones():
    rd, rx, bd = os.environ['RDISPLAY'], os.environ.get('RXAUTH', ''), os.environ['BDISPLAY']
    spec_fn = full_spec if FULL else default_spec
    if os.environ.get('SPEC'):
        # an explicit point list (a Python literal of the spec tuples above), for a targeted look
        import ast
        explicit = ast.literal_eval(os.environ['SPEC'])

        def spec_fn():
            return explicit
    if os.environ.get('SMOKE'):
        # a quick look at the harness itself: a few points, no extra passes
        def spec_fn():
            return [('side', 'L', 3, 0.5), ('side', 'T', 3, 0.5), ('side', 'T', -3, 0.5), ('side', 'R', 0, 0.0),
                    ('diag', 'NW', 3, 0.5), ('centre', 0.5)]
    print(f'\n=== f: R (GNOME\'s Xwayland, {rd}), B (the bridge, {bd}), GTK 4; '
          f'{"full sweep" if FULL else "regression subset"}', flush=True)
    data = {}
    only = os.environ.get('WINDOWS', 'R,B,G,P' if FULL else 'R,B,G').split(',')
    targeted = bool(os.environ.get('SMOKE') or os.environ.get('SPEC'))
    with open(f'{OUT}/zones.tsv', 'w') as tsv:
        tsv.write('\t'.join(TSV_FIELDS) + '\n')
        if 'R' in only:
            data['R'] = run_window(x11_client('rx11', rd, rx), 'R', tsv, spec_fn, extra=not targeted)
        if 'B' in only:
            data['B'] = run_window(x11_client('bx11', bd, None), 'B', tsv, spec_fn, extra=not targeted)
        if 'G' in only:
            data['G'] = run_window(gtk_client('gx', 'header'), 'G', tsv, spec_fn, extra=False)
        if 'P' in only:
            data['P'] = run_window(gtk_client('gp', 'plain'), 'P', tsv, spec_fn, extra=False)
    extra = fixed_and_tiled(rd, rx, bd) if (not targeted or os.environ.get('EXTRA')) else {}
    R, B = data.get('R'), data.get('B')
    if extra and (not R or not B):
        compare_extra(extra)
    if not R or not B:
        if targeted and (R or B):
            return
        check('f: R and B were measured', 'no', 'yes')
        return
    print('\n--- f: B against R at every point (press = the X client got the press; drag = the frame change)',
          flush=True)
    G = data.get('G') or {'res': {}}
    for name, r in R['res'].items():
        b = B['res'].get(name)
        g = G['res'].get(name, {})
        rv = verdict(r)
        bv = verdict(b) if b else None
        side = f"  [GTK 4: drag {g.get('drag', '-')}]"
        what = f"f {name}: B [{show(bv)}] R [{show(rv)}]{side}"
        check(what, bv, rv)
        if g and g.get('drag') != r['drag']:
            note(f'f {name}: GTK 4 differs from R ({g.get("drag")} vs {r["drag"]})')
    for name, r in R['res'].items():
        b = B['res'].get(name)
        if b and r['pick'] != b['pick'] and not name.startswith('dbl:'):
            note(f'f {name}: the stage picks {r["pick"]} on R, {b["pick"]} on B')
    # 0.g: every press of B's sweep is logged with the bridge's -verbose lines around it; a point
    # whose press reached R's X client but not B's gets its excerpt printed
    for name, r in R['res'].items():
        b = B['res'].get(name)
        if b and r['press'] != '0' and b['press'] == '0' and '-' in b['blog'] and not name.startswith('dbl:'):
            a0, a1 = (int(v) for v in b['blog'].split('-'))
            with open(f'{OUT}/bridge.log', 'rb') as f:
                f.seek(a0)
                text = f.read(max(0, a1 - a0)).decode(errors='replace')
            print(f'  lost press? B {name} at {b["x"]},{b["y"]}: the bridge logged:', flush=True)
            for line in text.splitlines()[-25:]:
                print(f'    {line}', flush=True)
    print('\n--- f: R\'s frame', flush=True)
    for k, v in R['facts'].items():
        print(f'  R {k}: {v}   (B: {B["facts"].get(k)})', flush=True)
    if not targeted:
        check('f: the window menu opens at the pointer on B as on R', B['menu'], R['menu'])
        for zone, v in compare_cursors('R', 'B').items():
            check(f'f cursor {zone}: B draws R\'s cursor', v, 'same')
    compare_extra(extra)


def verdict(r):
    """What a point did, as compared between B and R: the X client got the press, the frame's change,
    and whether the window took the pointer there (the stage picked it: a press R's frame swallows
    is not one that falls through to the desktop)."""
    if r is None:
        return None
    return (r['press'] != '0', r['drag'], r['pick'] == 'win') if not r['point'].startswith('dbl:') else \
        (r['press'] != '0', r['drag'])


def show(v):
    if v is None:
        return '-'
    return ', '.join(['press ' + ('yes' if v[0] else 'no'), v[1]] +
                     ([('takes the pointer' if v[2] else 'falls through')] if len(v) > 2 else []))


def compare_extra(extra):
    rr, bb = extra.get(('fixed', 'R'), {}), extra.get(('fixed', 'B'), {})
    if rr or bb:
        for name, r in rr.items():
            b = bb.get(name)
            check(f'fixed {name}: B [{show(verdict(b))}] R [{show(verdict(r))}]', verdict(b), verdict(r))
    if os.path.exists(f'{OUT}/cursor.fixedW.R.png.json') and os.path.exists(f'{OUT}/cursor.fixedW.B.png.json'):
        r = subprocess.run(['python3', f'{HERE}/cursor_compare.py', f'{OUT}/cursor.fixedW.R.png',
                            f'{OUT}/cursor.fixedW.B.png'], capture_output=True, text=True)
        check('fixed W+3c cursor: B draws R\'s cursor', 'drawn identically: yes' in r.stdout, True)
    for key in ('Left', 'Right'):
        rr, bb = extra.get(('tiled', key, 'R'), {}), extra.get(('tiled', key, 'B'), {})
        for name, r in rr.items():
            b = bb.get(name)
            check(f'tiled {name}: B [{show(verdict(b))}] R [{show(verdict(r))}]', verdict(b), verdict(r))


def main():
    global INPUT
    section = sys.argv[1]
    INPUT = ct_input.Input()
    INPUT.wait()
    move(*PARK)
    try:
        {'probes': section_probes, 'gtk': section_gtk, 'tile': section_tile, 'zones': section_zones}[section]()
    finally:
        INPUT.close()
    print(f'\nmargins.py {section}: {PASS[0]} passed, {FAIL[0]} failed', flush=True)
    return 0 if FAIL[0] == 0 else 1


if __name__ == '__main__':
    sys.exit(main())
