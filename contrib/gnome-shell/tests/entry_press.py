#!/usr/bin/env python3
"""A press that comes together with the pointer's entry into an X window, for run_buttons.sh.

A tap on a touchpad after a quick move, a remote viewer's click and a test tool's click all bring the pointer into a
window and press there within a millisecond. The same X client has a window T and a second one U, partly under T, on
GNOME's own Xwayland (R) and on the bridge (B). The script takes the pointer from the wallpaper, or from U, to a
random point of T and presses there at once (or 1, 5 or 20 ms later), and reads what the client got: exactly one
ButtonPress, in T, at that very pixel. Anything else is counted: lost, wrong place, wrong window, twice.

  entry_press.py client LOG WHO TX TY UX UY   the X client: one JSON line per event; map T and unmap T on stdin
  entry_press.py run [SIDES]    the trials on R and B in turns (default "R B"), then the checks; the environment is
                                margins.py's (OUT, RDISPLAY/RXAUTH, BDISPLAY and the probe's files) and the probe
                                extension also notes in $OUT/maps.jsonl every window that is on the screen
                                for the first time (the end of the first paint with it). N: presses at once
                                per case, side and pointer (default 20), N_LATER: at each later moment (default 4)
                                ENTRY_CASES, ENTRY_POINTERS and ENTRY_DELAYS (ms, for the cases of a window that is
                                there already) and ENTRY_APPEARS (ms, for the two of one that appears) pick some.
                                $OUT/entry.jsonl has every trial, $OUT/entry-bad.txt the bridge's log lines of those
                                that went wrong on B

The cases: `unfocused` (from the wallpaper, the other side's window has the keyboard), `focused` (T has it), `other`
(from U), `mapped` (T has just appeared where it was before), `under` (T appears under the resting pointer, which does not
move). The
pointers: `abs` (a tablet's or a remote desktop's), `frame` (the same, the motion and the press in one frame), `rel`
(a mouse's relative motion).

A window that has just appeared takes no press before the desktop's next frame, some 16 ms after the first paint with it,
on R as on B: until then the desktop finds what was there before under the pointer. ENTRY_APPEARS=0,8,16 counts those
presses; the check is 150 ms after the paint. (At 50 ms R lost 2 of 40 on a host with a load of 277: a frame took longer.)
What R itself loses is no fault of the bridge's: it is said, and the bridge may lose as many in that case.

SPDX-License-Identifier: MIT
"""
import json
import os
import random
import select
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
W, H = 300, 200


def client(log_path, who, *at):
    from Xlib import X, Xutil, display
    d = display.Display()
    s = d.screen()
    log = open(log_path, 'a', buffering=1)
    names = {}
    wins = {}
    for i, n in enumerate('UT'):
        x, y = (int(v) for v in (at[2:4] if n == 'U' else at[0:2]))
        w = s.root.create_window(x, y, W, H, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                                 background_pixel=(0xc0d0ff, 0xffffff)[i],
                                 event_mask=X.StructureNotifyMask | X.ButtonPressMask | X.ButtonReleaseMask |
                                 X.EnterWindowMask | X.LeaveWindowMask)
        w.set_wm_name(f'ep-{who}-{n}')
        w.set_wm_class(f'ep-{who}-{n}', 'EntryPress')
        w.set_wm_normal_hints(flags=Xutil.USPosition | Xutil.PPosition | Xutil.USSize | Xutil.PSize,
                              x=x, y=y, width=W, height=H)
        wins[n], names[w.id] = w, n
        w.map()
        d.sync()
        time.sleep(0.3)
    kinds = {X.ButtonPress: 'press', X.ButtonRelease: 'release', X.EnterNotify: 'enter', X.LeaveNotify: 'leave',
             X.MapNotify: 'map', X.UnmapNotify: 'unmap'}
    buf = b''
    while True:
        while d.pending_events():
            e = d.next_event()
            if e.type in kinds:
                f = {'kind': kinds[e.type], 'w': names.get(e.window.id), 't': time.monotonic()}
                if e.type in (X.ButtonPress, X.ButtonRelease, X.EnterNotify, X.LeaveNotify):
                    f.update(x=e.event_x, y=e.event_y, rx=e.root_x, ry=e.root_y, detail=e.detail)
                log.write(json.dumps(f) + '\n')
        r, _, _ = select.select([d.fileno(), 0], [], [], 1)
        if 0 in r:
            chunk = os.read(0, 4096)
            if not chunk:
                return
            buf += chunk
            while b'\n' in buf:
                line, buf = buf.split(b'\n', 1)
                verb, n = line.decode().split()
                wins[n].map() if verb == 'map' else wins[n].unmap()
            d.flush()


class Tail:
    """The JSON lines a file got since the last look."""
    def __init__(self, path):
        self.path, self.at, self.rest = path, 0, b''

    def new(self):
        try:
            with open(self.path, 'rb') as f:
                f.seek(self.at)
                data = f.read()
        except OSError:
            return []
        self.at += len(data)
        lines = (self.rest + data).split(b'\n')
        self.rest = lines.pop()
        return [json.loads(line) for line in lines if line.strip()]


def run(sides):
    sys.dont_write_bytecode = True
    sys.path.insert(0, HERE)
    import margins as m
    from gi.repository import Gio, GLib
    ct = m.ct_input
    inp = m.INPUT = ct.Input()
    inp.wait()
    out = m.OUT
    n0, later = int(os.environ.get('N', '20')), int(os.environ.get('N_LATER', '4'))

    def names(var, default):
        return [v for v in os.environ.get(var, default).replace(',', ' ').split() if v]
    cases = names('ENTRY_CASES', 'unfocused focused other mapped under')
    pointers = names('ENTRY_POINTERS', 'abs frame rel')
    delays = [float(v) for v in names('ENTRY_DELAYS', '0 1 5 20')]
    appears_delays = [float(v) for v in names('ENTRY_APPEARS', '150')]
    seed = int(os.environ.get('ENTRY_SEED', time.time()))
    print(f'  seed {seed}, {n0} presses at once and {later} at each later moment', flush=True)
    rnd = random.Random(seed)
    trials = open(f'{out}/entry.jsonl', 'a', buffering=1)
    bad_log = open(f'{out}/entry-bad.txt', 'a', buffering=1)
    maps = Tail(f'{out}/maps.jsonl')
    blog = f'{out}/bridge.log'

    def notify(name, sig, *args):
        # (no answer waited for: the motion and the press leave together)
        inp.bus.call(ct.RD, inp.path, ct.RDS, name, GLib.Variant(sig, args), None, Gio.DBusCallFlags.NONE, -1, None,
                     None, None)
        inp.bus.flush_sync(None)

    def go_press(pointer, x, y, delay):
        """To x, y and button 1 down there, `delay` ms after the motion."""
        t = time.perf_counter()

        def pause():
            while delay and time.perf_counter() - t < delay / 1000:
                pass
        if pointer == 'rel':
            dx, dy = x - inp.last[0], y - inp.last[1]
            inp.last = (x, y)
            notify('NotifyPointerMotionRelative', '(dd)', dx, dy)
            pause()
            notify('NotifyPointerButton', '(ib)', 0x110, True)
        elif pointer == 'frame':
            inp.last = (x, y)
            ct.LI.ei_device_pointer_motion_absolute(inp.absdev, *inp.point(x, y))
            ct.LI.ei_device_button_button(inp.absdev, 0x110, True)
            inp.frame()
        else:
            inp.move(x, y)
            pause()
            inp.button(1, True)

    def up(pointer):
        if pointer == 'rel':
            notify('NotifyPointerButton', '(ib)', 0x110, False)
        else:
            inp.button(1, False)

    class Side:
        def __init__(self, who, tx, ty):
            env = dict(os.environ)
            env.pop('WAYLAND_DISPLAY', None)
            env.pop('XAUTHORITY', None)
            env['DISPLAY'] = os.environ['RDISPLAY' if who == 'R' else 'BDISPLAY']
            if who == 'R' and os.environ.get('RXAUTH'):
                env['XAUTHORITY'] = os.environ['RXAUTH']
            self.who, self.t, self.u = who, f'ep-{who}-T', f'ep-{who}-U'
            self.log = Tail(f'{out}/ep-{who}.jsonl')
            self.p = subprocess.Popen(
                ['python3', f'{HERE}/entry_press.py', 'client', self.log.path, who, str(tx), str(ty),
                 str(tx + 150), str(ty + 130)], env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                stderr=open(f'{out}/ep-{who}.err', 'w'))
            self.up = m.wait(lambda: m.win(self.t) and m.win(self.u), 20)
            time.sleep(0.8)
            m.cmd('move', self.u, tx + 150, ty + 130)
            m.cmd('move', self.t, tx, ty)
            time.sleep(0.3)

        def calibrate(self):
            """The content's place in the frame: a press after the pointer has come to rest."""
            r = m.settle(self.t)
            x, y = r['x'] + 100, r['y'] + 120
            inp.move(x + 0.5, y + 0.5)
            time.sleep(0.4)
            self.log.new()
            inp.button(1, True)
            time.sleep(0.03)
            inp.button(1, False)
            m.wait(lambda: self.presses(), 2)
            p = self.last
            self.off = (x - p[0]['x'] - r['x'], y - p[0]['y'] - r['y']) if p else (0, 37)
            print(f'  {self.who}: frame {m.rect(r)}, the content at {self.off} in it', flush=True)
            return bool(p)

        def presses(self):
            self.last = [e for e in self.log.new() if e['kind'] == 'press']
            return self.last

        def tell(self, line):
            self.p.stdin.write((line + '\n').encode())
            self.p.stdin.flush()

    half = {'R': (60, 80), 'B': (700, 80)}
    got = [Side(w, *half[w]) for w in sides]
    for s in got:
        m.check(f'entry: the X client shows its windows on {s.who}', bool(s.up), True)
    inp.move(640.5, 650.5)
    time.sleep(0.3)
    for s in got:
        m.check(f'entry: a press at rest arrives on {s.who}', s.calibrate(), True)
    count = {}

    def trial(s, case, pointer, delay):
        r = m.win(s.t)
        appears = case in ('mapped', 'under')
        if appears:
            s.tell('unmap T')
            m.wait(lambda: m.win(s.t) is None, 3, 0.01)
            time.sleep(0.05)
            maps.new()
        ox, oy = r['x'] + s.off[0], r['y'] + s.off[1]
        # a point of T, for `under` one that U does not cover
        x, y = ox + rnd.randrange(4, W - 4), oy + rnd.randrange(4, 100 if case == 'under' else H - 4)
        if case == 'other':     # U's part below T
            frm = ox + 150 + rnd.randrange(10, W - 20), oy + H + 60 + rnd.randrange(0, 30)
        elif case == 'under':
            frm = x, y
        else:
            frm = rnd.randrange(545, 665), rnd.randrange(150, 640)
        inp.move(frm[0] + 0.5, frm[1] + 0.5)
        time.sleep(0.06 + rnd.random() * 0.04)
        if appears:
            s.tell('map T')
            seen = []

            def shown():
                seen.extend(e for e in maps.new() if e['title'] == s.t)
                return seen
            if not m.wait(shown, 5, 0.0005):
                print(f'  {s.who} {case}: T did not appear', flush=True)
                return
        for o in got:
            o.log.new()
        at = os.path.getsize(blog) if os.path.exists(blog) else 0
        t0 = time.monotonic()
        if case == 'under':
            time.sleep(delay / 1000)
            t0 = time.monotonic()
            notify('NotifyPointerButton', '(ib)', 0x110, True) if pointer == 'rel' else inp.button(1, True)
        else:
            go_press(pointer, x + 0.5, y + 0.5, delay)
        time.sleep(0.02)
        up(pointer)
        hits = []

        def arrived():
            for o in got:
                hits.extend((o, e) for e in o.presses())
            return hits
        m.wait(arrived, 0.8, 0.002)
        time.sleep(0.03)
        arrived()
        want = (x - ox, y - oy)
        if not hits:
            what = 'lost'
        elif len(hits) > 1:
            what = 'twice'
        elif hits[0][0] is not s or hits[0][1]['w'] != 'T':
            what = 'wrong window'
        elif (hits[0][1]['x'], hits[0][1]['y']) != want:
            what = 'wrong place'
        else:
            what = 'ok'
        ms = round((hits[0][1]['t'] - t0) * 1000, 2) if hits else None
        f = dict(side=s.who, case=case, pointer=pointer, delay=delay, what=what, ms=ms, frm=frm, to=(x, y), want=want,
                 got=[(o.who, e['w'], e['x'], e['y']) for o, e in hits])
        trials.write(json.dumps(f) + '\n')
        c = count.setdefault((case, pointer, delay, s.who), {'n': 0, 'bad': {}, 'ms': []})
        c['n'] += 1
        if ms is not None:
            c['ms'].append(ms)
        if what != 'ok':
            c['bad'][what] = c['bad'].get(what, 0) + 1
            if s.who == 'B' and at:
                with open(blog, errors='replace') as b:
                    b.seek(at)
                    bad_log.write(json.dumps(f) + '\n' + ''.join('   ' + line[:200].rstrip('\n') + '\n'
                                                                for line in list(b)[:60]))

    def show(case, pointer, delay):
        for s in got:
            c = count.get((case, pointer, delay, s.who))
            if c:
                ms = sorted(c['ms'])
                q = f'{ms[len(ms) // 2]:.1f} / {ms[min(len(ms) - 1, len(ms) * 95 // 100)]:.1f} ms' if ms else '-'
                print(f"  {s.who} {case:9} {pointer:5} {delay:4g} ms: {c['n']:4} presses, "
                      f"{', '.join(f'{v} {k}' for k, v in c['bad'].items()) or 'none lost'}; arrives after {q}", flush=True)

    for case in cases:
        for pointer in pointers:
            appears = case in ('mapped', 'under')
            for delay in (appears_delays if appears else delays):
                if pointer == 'frame' and (delay or case == 'under'):
                    continue
                n = n0 if appears or delay == 0 else later
                if case == 'focused':
                    # ten on one side, then ten on the other, the side that begins changing each time
                    for i in range(0, n, 10):
                        for s in (got if i // 10 % 2 == 0 else got[::-1]):
                            # (its keyboard focus)
                            r = m.win(s.t)
                            inp.move(r['x'] + 60.5, r['y'] + 80.5)
                            time.sleep(0.15)
                            inp.button(1, True)
                            time.sleep(0.02)
                            inp.button(1, False)
                            time.sleep(0.15)
                            for _ in range(min(10, n - i)):
                                trial(s, case, pointer, delay)
                else:
                    order = got if rnd.random() < 0.5 else got[::-1]
                    for i in range(n):
                        for s in order:
                            trial(s, case, pointer, delay)
                show(case, pointer, delay)
    for case in cases:
        may = 0
        for s in sorted(got, key=lambda s: s.who != 'R'):
            bad = sum(sum(c['bad'].values()) for k, c in count.items() if k[0] == case and k[3] == s.who)
            n = sum(c['n'] for k, c in count.items() if k[0] == case and k[3] == s.who)
            if s.who == 'R' and len(got) > 1:
                may = bad
                if bad:
                    print(f'note entry {case}: {bad} of {n} presses did not arrive so on R')
                m.check(f'entry {case}: R is one to compare with ({n} presses)', n > 0 and bad <= n // 10, True)
                continue
            m.check(f'entry {case} on {s.who}: every press arrives once, in its window and at its pixel ({n} presses, '
                    f'{bad} not)', bad <= may and n > 0, True)
    for s in got:
        s.p.stdin.close()
        s.p.wait(5)
    inp.close()
    print(f'\nentry_press.py: {m.PASS[0]} passed, {m.FAIL[0]} failed', flush=True)
    return 0 if m.FAIL[0] == 0 else 1


if __name__ == '__main__':
    if sys.argv[1] == 'client':
        client(*sys.argv[2:])
    elif sys.argv[1] == 'run':
        sys.exit(run((sys.argv[2] if len(sys.argv) > 2 else 'R B').split()))
    else:
        sys.exit(__doc__)
