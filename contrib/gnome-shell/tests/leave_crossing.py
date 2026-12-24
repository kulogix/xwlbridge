#!/usr/bin/env python3
"""What an X client is told when the desktop's pointer leaves its windows for the desktop, a Wayland window or
another X window, and when it comes back, for run_grabs.sh.

One X client has a top-level T with a child C and a grandchild G, and a second top-level U; it selects the core
EnterNotify/LeaveNotify on them (and MotionNotify), on T the mouse buttons too, and a second connection selects XI2
XI_Enter/XI_Leave there. T and U have a cursor of their own (the root's is hidden in run_grabs.sh's session). A GTK 4
window W is a Wayland window between them. The script moves the pointer from point to point, with a mouse's
relative motion (ct_input.py's rmove) or an absolute pointer's (a VM tablet, a remote desktop), and notes after each
step every crossing the client got (window, detail, mode, focus flag, same-screen, state, child, coordinates) and
what QueryPointer says. On GNOME's own Xwayland (R) a leave puts the X pointer's sprite on the root window without
moving it (pointer_handle_leave and sprite_check_lost_focus, hw/xwayland/xwayland-input.c). With LEAVE_BRIDGE_LOG=file
(the bridge's -verbose log) each step also notes what became of the X cursor the bridge shows on the desktop: it must
not be the root's, a hidden one, for a moment when the pointer comes back.

  leave_crossing.py client DIR     the X client (DISPLAY): events go to DIR/events, one JSON line each; it runs the
                                   commands put in DIR/cmd (grab 0|1, ungrab, warp X Y, popup X Y W H, popdown)
  leave_crossing.py run DIR [rel|abs]...   the steps on DISPLAY; one line per step on stdout
  leave_crossing.py compare R B ENGINE     the two runs' outputs, step by step: B must be R. On the stock engines
                                   (xvnc, xvfb) the X pointer goes under a window of the bridge's instead of onto
                                   the root, so every detail Ancestor is Nonlinear and every Virtual is
                                   NonlinearVirtual there, and QueryPointer names that window; and a client's warp
                                   while the pointer is away gives the window at that place an EnterNotify and a
                                   LeaveNotify (on R and on xwayland none). While a button is held off the client's
                                   windows R's pointer is in mutter's guard window and B's on the root, on every
                                   engine: Nonlinear on R, Ancestor on B (compare has the reason)

SPDX-License-Identifier: MIT
"""
import json
import os
import re
import select
import struct
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
DETAIL = {0: 'Ancestor', 1: 'Virtual', 2: 'Inferior', 3: 'Nonlinear', 4: 'NonlinearVirtual', 5: 'Pointer'}
MODE = {0: 'Normal', 1: 'Grab', 2: 'Ungrab'}


def client(path):
    from Xlib import X, Xutil, display
    from Xlib.ext import ge, xinput
    d = display.Display()
    d2 = display.Display()      # the XI2 selections (one client gets a crossing as core or as XI2, not both)
    d2.xinput_query_version()
    s = d.screen()
    root = s.root
    log = open(f'{path}/events', 'a', buffering=1)

    def put(**f):
        log.write(json.dumps({'t': round(time.monotonic(), 4), **f}) + '\n')

    cross = X.EnterWindowMask | X.LeaveWindowMask
    names = {root.id: 'root'}
    font = d.open_font('cursor')
    ibeam = font.create_glyph_cursor(font, 152, 153, (0, 0, 0), (65535, 65535, 65535))      # XC_xterm

    def window(name, parent, x, y, w, h, colour, mask=0, **kw):
        win = parent.create_window(x, y, w, h, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                                   background_pixel=colour, event_mask=cross | X.PointerMotionMask | mask, **kw)
        names[win.id] = name
        return win

    def toplevel(name, x, y, w, h, mask=0):
        win = window(name, root, x, y, w, h, s.white_pixel, mask, cursor=ibeam)
        win.set_wm_name(f'leave-{name}')
        win.set_wm_class(f'leave-{name}', 'LeaveCrossing')
        win.set_wm_normal_hints(flags=Xutil.USPosition | Xutil.PPosition | Xutil.USSize | Xutil.PSize,
                                x=x, y=y, width=w, height=h)
        return win

    # (T takes its presses, as a real client does: a press in its children is T's too)
    t = toplevel('T', 60, 60, 360, 260, X.ButtonPressMask | X.ButtonReleaseMask)
    c = window('C', t, 40, 40, 200, 160, 0xa0c0ff)
    g = window('G', c, 30, 30, 100, 80, 0xffc0a0)
    c.map()
    g.map()
    t.map()
    u = toplevel('U', 860, 60, 320, 260)
    u.map()
    d.sync()
    v = window('V', root, 0, 0, 10, 10, 0xc0ffc0, override_redirect=True)
    d.sync()
    x2 = {n: d2.create_resource_object('window', i) for i, n in names.items() if n != 'root'}
    for w in x2.values():
        w.xinput_select_events([(xinput.AllMasterDevices, (1 << 7) | (1 << 8))])
    d2.sync()
    opcode = d2.query_extension(xinput.extname).major_opcode
    time.sleep(1.5)
    for n, w in (('T', t), ('C', c), ('G', g), ('U', u)):
        p = root.translate_coords(w, 0, 0)
        q = w.get_geometry()
        put(ev='geometry', w=n, x=p.x, y=p.y, width=q.width, height=q.height)
    put(ev='ready')

    def core(e):
        put(ev='core', w=names.get(e.window.id, hex(e.window.id)), kind='enter' if e.type == X.EnterNotify else 'leave',
            detail=DETAIL.get(e.detail, e.detail), mode=MODE.get(e.mode, e.mode), focus=e.flags & 1,
            same=(e.flags >> 1) & 1, state=e.state, sent=int(bool(e.send_event)),
            child=names.get(e.child.id, hex(e.child.id)) if e.child else 'None',
            at=[e.event_x, e.event_y], root=[e.root_x, e.root_y], time=e.time)

    def xi2(e):
        b = e.data if isinstance(e.data, bytes) else bytes(e.data)
        # (after the generic event's 10 bytes: xXIEnterEvent from deviceid on)
        dev, tm, src, mode, detail, _r, win, child, rx, ry, ex, ey, same, focus, nb = struct.unpack_from(
            '=HIHBBIIIiiiiBBH', b, 0)
        base, latched, locked, eff = struct.unpack_from('=IIII', b, 42)
        buttons = b[62:62 + 4 * nb]
        put(ev='xi2', w=names.get(win, hex(win)), kind='enter' if e.evtype == 7 else 'leave',
            detail=DETAIL.get(detail, detail), mode=MODE.get(mode, mode), focus=focus, same=same,
            state=base | latched | locked, buttons=int.from_bytes(buttons, 'little'), sent=0,
            child=names.get(child, hex(child)) if child else 'None',
            at=[ex / 65536, ey / 65536], root=[rx / 65536, ry / 65536], time=tm, master=dev, source=src)

    def command(words):
        verb = words[0]
        if verb == 'grab':
            r = t.grab_pointer(int(words[1]), cross | X.ButtonPressMask | X.ButtonReleaseMask | X.PointerMotionMask,
                               X.GrabModeAsync, X.GrabModeAsync, X.NONE, X.NONE, X.CurrentTime)
            put(ev='grab', status=r)
        elif verb == 'ungrab':
            d.ungrab_pointer(X.CurrentTime)
        elif verb == 'warp':
            root.warp_pointer(int(words[1]), int(words[2]))
        elif verb == 'popup':
            v.configure(x=int(words[1]), y=int(words[2]), width=int(words[3]), height=int(words[4]))
            v.map()
        elif verb == 'popdown':
            v.unmap()
        elif verb == 'query':
            q = root.query_pointer()
            deep, w = 'None', q.child
            while w:
                deep = names.get(w.id, deep if deep != 'None' else 'other')
                w = w.query_pointer().child
            put(ev='query', deepest=deep, at=[q.root_x, q.root_y], mask=q.mask)
        d.sync()
        put(ev='done', cmd=' '.join(words))

    while not os.path.exists(f'{path}/stop'):
        select.select([d, d2], [], [], 0.01)
        while d.pending_events():
            e = d.next_event()
            if e.type in (X.EnterNotify, X.LeaveNotify):
                core(e)
            elif e.type == X.MotionNotify:
                put(ev='motion', w=names.get(e.window.id, '?'), at=[e.event_x, e.event_y])
            elif e.type in (X.ButtonPress, X.ButtonRelease):
                put(ev='button', w=names.get(e.window.id, '?'), kind='press' if e.type == X.ButtonPress else 'release',
                    button=e.detail, state=e.state, at=[e.event_x, e.event_y], root=[e.root_x, e.root_y])
        while d2.pending_events():
            e = d2.next_event()
            if e.type == ge.GenericEventCode and e.extension == opcode and e.evtype in (7, 8):
                xi2(e)
        try:
            with open(f'{path}/cmd') as f:
                words = f.read().split()
        except OSError:
            continue
        os.unlink(f'{path}/cmd')
        if words:
            command(words)


# The steps: a point (D the desktop, W the Wayland window, T, C, G, U inside those windows, S the point the pointer
# last had in T, C or G), or a command for the client or the mouse.
STEPS = {
    'child': ['D', 'G', 'D', 'G', 'W', 'G', 'D'],
    'plain': ['D', 'T', 'D', 'T', 'D'],
    'same-point': ['D', 'G', 'D', 'S', 'D'],
    'windows': ['D', 'T', 'U', 'T', 'D'],
    'button': ['D', 'T', '+1', 'D', '-1', 'T', 'D'],
    'button-in-a-grandchild': ['D', 'G', '+1', 'D', '-1', 'G', 'D'],
    'grab-owner-events-0': ['D', 'G', '!grab 0', 'D', 'G', 'D', '!ungrab', 'G', 'D'],
    'grab-owner-events-1': ['D', 'G', '!grab 1', 'D', 'G', 'D', '!ungrab', 'G', 'D'],
    'popup-under-the-old-place': ['D', 'G', 'D', '!popup', '!popdown', 'G', 'D'],
    'warp-while-away': ['D', 'T', 'D', '!warp', 'T', 'D'],
    'key-while-away': ['D', 'T', 'D', 'shift', 'T', 'D'],
}


def run(path, kinds):
    sys.path.insert(0, HERE)
    sys.dont_write_bytecode = True
    import ct_input
    os.makedirs(path, exist_ok=True)
    for f in ('events', 'cmd', 'stop'):
        if os.path.exists(f'{path}/{f}'):
            os.unlink(f'{path}/{f}')
    env = {k: v for k, v in os.environ.items() if k != 'WAYLAND_DISPLAY'}
    p = subprocess.Popen([sys.executable, __file__, 'client', path], env=env)
    genv = {k: v for k, v in os.environ.items() if k not in ('DISPLAY', 'XAUTHORITY')}
    w = subprocess.Popen([sys.executable, f'{HERE}/ct_clients.py', 'gtk4', f'{path}/gtk.jsonl', 'leave-W'], env=genv,
                         stderr=subprocess.DEVNULL)

    def events():
        try:
            with open(f'{path}/events') as f:
                return [json.loads(line) for line in f if line.endswith('\n')]
        except OSError:
            return []

    def wait(pred, secs):
        end = time.monotonic() + secs
        while time.monotonic() < end:
            r = pred()
            if r:
                return r
            time.sleep(0.02)
        return None

    if not wait(lambda: any(e['ev'] == 'ready' for e in events()), 30):
        print('leave_crossing.py: the client did not start', flush=True)
        return 1
    wait(lambda: os.path.exists(f'{path}/gtk.jsonl') and '"mapped"' in open(f'{path}/gtk.jsonl').read(), 20)
    time.sleep(1)
    geo = {e['w']: e for e in events() if e['ev'] == 'geometry'}
    for e in geo.values():
        print('geometry', e['w'], e['x'], e['y'], e['width'], e['height'], flush=True)
    inp = ct_input.Input()
    inp.wait()

    def middle(n, dx=0, dy=0):
        e = geo[n]
        return e['x'] + e['width'] // 2 + dx, e['y'] + e['height'] // 2 + dy

    points = {'D': (640, 640), 'W': (640, 390), 'U': middle('U'), 'C': (geo['C']['x'] + 170, geo['C']['y'] + 140),
              'G': middle('G'), 'T': (geo['T']['x'] + 300, geo['T']['y'] + 230)}

    def command(words):
        n = len(events())
        with open(f'{path}/cmd.tmp', 'w') as f:
            f.write(words)
        os.rename(f'{path}/cmd.tmp', f'{path}/cmd')
        wait(lambda: any(e['ev'] == 'done' for e in events()[n:]), 5)

    def quiet():
        # what the step caused has come: 0.4 s, then until 0.2 s without an event (3 s at most)
        time.sleep(0.4)
        end, n = time.monotonic() + 3, len(events())
        while time.monotonic() < end:
            time.sleep(0.2)
            if len(events()) == n:
                return
            n = len(events())

    log = os.environ.get('LEAVE_BRIDGE_LOG')
    log = open(log, errors='replace') if log else None

    def cursor():
        # what the bridge's log says of the X cursor since the last call
        return re.findall(r'the X cursor is (blank|visible)', log.read()) if log else None

    cursors = cursor()

    def on_wayland():
        try:
            with open(f'{path}/gtk.jsonl') as f:
                return sum('"motion"' in line for line in f)
        except OSError:
            return 0

    # a click on T gives it the keyboard on both sides: the crossings' focus flags are then the same question
    inp.move(*points['T'])
    time.sleep(0.4)
    inp.rmove(points['T'][0] + 1, points['T'][1])
    inp.button(1, True)
    time.sleep(0.05)
    inp.button(1, False)
    quiet()
    if log:
        print('cursor', *(cursors + cursor())[-1:], flush=True)
    only = [c for c in os.environ.get('LEAVE_CASES', '').split(',') if c]
    for kind in kinds:
        for case, steps in STEPS.items():
            if only and case not in only:
                continue
            inp.move(*points['D'])
            quiet()
            last = points['T']
            for i, step in enumerate(steps):
                n, before = len(events()), on_wayland()
                if step[0] == '!':
                    words = step[1:]
                    if words == 'popup':
                        words = f'popup {last[0] - 60} {last[1] - 30} 120 60'
                    elif words == 'warp':
                        words = 'warp %d %d' % middle('U')
                    command(words)
                elif step[0] in '+-' and step[1:].isdigit():
                    inp.button(int(step[1:]), step[0] == '+')
                elif step == 'shift':
                    inp.key('Shift_L', True)
                else:
                    to = last if step == 'S' else points[step]
                    if step in 'TCG':
                        last = to
                    (inp.rmove if kind == 'rel' else inp.move)(*to)
                quiet()
                got = events()[n:]
                command('query')
                q = [e for e in events()[n:] if e['ev'] == 'query'][-1:]
                q = f"{q[0]['deepest']} at {q[0]['at'][0]},{q[0]['at'][1]} mask {q[0]['mask']:#x}" if q else 'none'
                print(json.dumps({'kind': kind, 'case': case, 'n': i, 'step': step, 'query': q,
                                  'wayland': on_wayland() > before,
                                  'events': [e for e in got if e['ev'] in ('core', 'xi2', 'grab')],
                                  'buttons': [[e['w'], e['kind'], e['button'], e['state'], e['at'], e['root']]
                                              for e in got if e['ev'] == 'button'],
                                  'cursor': cursor(),
                                  'motions': [[e['w']] + e['at'] for e in got if e['ev'] == 'motion']}), flush=True)
                if step == 'shift':
                    inp.key('Shift_L', False)
    open(f'{path}/stop', 'w').close()
    inp.close()
    p.wait(5)
    w.terminate()
    return 0


STOCK = {'Ancestor': 'Nonlinear', 'Virtual': 'NonlinearVirtual'}


def compare(r_path, b_path, engine):
    def load(p):
        with open(p) as f:
            rows = [json.loads(line) for line in f if line.startswith('{')]
        return {(r['kind'], r['case'], r['n'], r['step']): r for r in rows}

    def told(row, api, stock, at='at'):
        out = []
        for e in row['events']:
            if e['ev'] == api:
                # (a grab's own crossings go to the grab window, the same on both)
                detail = STOCK.get(e['detail'], e['detail']) if stock and e['mode'] != 'Grab' else e['detail']
                out.append((e['w'], e['kind'], detail, e['mode'], f"focus {e['focus']}", f"same-screen {e['same']}",
                            f"state {e['state']:#x}", f"child {e['child']}", tuple(e[at]), f"sent {e['sent']}"))
        return out

    passed = failed = 0

    def check(what, got, want):
        nonlocal passed, failed
        if got == want:
            passed += 1
            print(f'ok   {what}')
        else:
            failed += 1
            print(f'FAIL {what}: got {got}, want {want}')

    stock = engine != 'xwayland'
    R, B = load(r_path), load(b_path)
    back_in = []
    with open(b_path) as f:
        shown = [line.split()[1:] for line in f if line.startswith('cursor')]
    if shown:
        check("leave: B shows T's cursor while the pointer is in T", shown[0], ['visible'])
    check('leave: R and B ran the same steps', sorted(B) == sorted(R) and len(R) > 0, True)
    leaves = [e for r in R.values() for e in r['events'] if e['ev'] == 'core' and e['kind'] == 'leave']
    check("leave: R puts the pointer on the root (detail Ancestor in the window it was in)",
          bool(leaves) and {e['detail'] for e in leaves if e['w'] == 'G' and e['mode'] == 'Normal'} == {'Ancestor'}, True)
    for key, r in R.items():
        b = B.get(key)
        kind, case, n, step = key
        what = f'leave {kind} {case} {n} ({step})'
        if b is None:
            continue
        steps = STEPS[case][:n]
        held = steps.count('+1') > steps.count('-1')
        if held and step == 'D':
            # A button is held and the pointer goes off the client's windows. Mutter keeps the pointer's focus on the
            # surface until the release, so R's X pointer goes on over the X screen and gets into mutter's guard window
            # (create_guard_window, src/x11/meta-x11-display.c: InputOnly, as large as the screen, at the bottom of the
            # X stack), a sibling of T's frame. A bridge session has no such window: B's is on the root, T's parent. So
            # the same crossings have detail Ancestor (Virtual) here where R's have Nonlinear (NonlinearVirtual), on
            # every engine. No toolkit tells them apart
            root = {v: k for k, v in STOCK.items()}
            for api in ('core', 'xi2'):
                want = [(*e[:2], root.get(e[2], f'none for {e[2]}'), *e[3:]) for e in told(r, api, False, 'root')]
                check(f"{what}: {api} crossings are R's, with the root for mutter's guard window",
                      told(b, api, False, 'root'), want)
                check(f'{what}: {api}, T hears of it', 'T' in [e[0] for e in want], True)
        elif step == '-1':
            # let go there: the pointer is on the root on both (R's Xwayland works mutter's leave, which comes with the
            # release, first; the stock engines' window comes under the pointer after the release)
            for api in ('core', 'xi2'):
                check(f"{what}: {api} crossings are R's", told(b, api, False, 'root'), told(r, api, False, 'root'))
        elif step == '!warp' and stock:
            for api in ('core', 'xi2'):
                got = [(e['w'], e['kind']) for e in b['events'] if e['ev'] == api]
                check(f'{what}: {api}, the window at the place warped to gets the pointer for a moment', got,
                      [('U', 'enter'), ('U', 'leave')])
            check(f'{what}: R tells nobody', told(r, 'core', False), [])
        else:
            for api in ('core', 'xi2'):
                check(f'{what}: {api} crossings are R\'s', told(b, api, False), told(r, api, stock))
        if step == 'W':
            check(f'{what}: the Wayland window has the pointer on both', (r['wayland'], b['wayland']), (True, True))
        if step in ('+1', '-1'):
            # (off the windows the place on the X screen is the same on both, in them the place in the window)
            place = 5 if held else 4
            want = [e[:4] + e[place:place + 1] for e in r['buttons']]
            verb = 'press' if step == '+1' else 'release'
            check(f'{what}: T has the button on R', [e[:3] for e in want], [['T', verb, 1]])
            check(f"{what}: the client's button event is R's", [e[:4] + e[place:place + 1] for e in b['buttons']], want)
        names = [q['query'].split()[0] for q in (r, b)]
        if held and step == 'D':
            check(f"{what}: QueryPointer finds the pointer in mutter's guard window on R, on the root on B", names,
                  ['other', 'None'])
        else:
            if stock and names[0] == 'None':
                names[0] = 'other'
            check(f'{what}: QueryPointer finds the pointer in', names[1], names[0])
        if b['cursor'] is not None and step in 'STCGU':
            back_in += ['blank' in b['cursor']]
            check(f"{what}: the root's hidden cursor does not show on B", back_in[-1], False)
    print(f"info leave: the pointer came into an X window {len(back_in)} times on B, {sum(back_in)} of them with the "
          "root's cursor first")
    print(f'leave_crossing.py: {passed} passed, {failed} failed')
    return 0 if failed == 0 else 1


if __name__ == '__main__':
    if len(sys.argv) > 2 and sys.argv[1] == 'client':
        client(sys.argv[2])
    elif len(sys.argv) > 2 and sys.argv[1] == 'run':
        sys.exit(run(sys.argv[2], sys.argv[3:] or ['rel']))
    elif len(sys.argv) == 5 and sys.argv[1] == 'compare':
        sys.exit(compare(*sys.argv[2:]))
    else:
        sys.exit(__doc__)
