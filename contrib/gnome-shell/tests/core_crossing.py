#!/usr/bin/env python3
"""The desktop pointer's core EnterNotify/LeaveNotify on the window under the engine's core pointer, for run_grabs.sh.

Three top-levels, each with WM_NORMAL_HINTS USPosition|PPosition (mutter keeps such a position, and on the bridge
the window extension opens them there): P over the screen centre, Q and O away from it and from each other. They
select core EnterWindow/LeaveWindow only. Once they are mapped the script reads their real root geometry back
(translate_coords), and prints the core pointer's position (device 2, QueryPointer from a second connection that
maps nothing, so its ClientPointer stays device 2) and the deepest window containing it: under -showwindows the
agent grabs device 2 and only display clients move it, so it sits at the screen centre, inside P. Then run_grabs.sh
puts the real desktop pointer (ct_input.py) on O, and from there moves it O -> P -> O -> Q -> O; the script prints
every core crossing each window got after the first move (detail, mode, child, send_event, focus, coordinates) and
the counts. O is a third shown window, so that every step is from one X window to another (leave_crossing.py has the
steps to the desktop and to a Wayland window).

  core_crossing.py STOP     prints `geometry NAME X Y W H`, `core-pointer X Y deepest NAME|root|0x..`, `ready`;
                            counts from STOP.start on (`armed`), and once STOP exists prints the `crossing ...`
                            lines and `counts NAME enters N leaves N`

SPDX-License-Identifier: MIT
"""
import os
import sys
import time

from Xlib import X, Xutil, display

DETAIL = {0: 'Ancestor', 1: 'Virtual', 2: 'Inferior', 3: 'Nonlinear', 4: 'NonlinearVirtual'}
MODE = {0: 'Normal', 1: 'Grab', 2: 'Ungrab'}


def main():
    stop = sys.argv[1]
    d = display.Display()
    s = d.screen()
    root = s.root
    rg = root.get_geometry()
    cx, cy = rg.width // 2, rg.height // 2
    # P is well around the centre (a window manager may shift it a little); Q and O are clear of it and of each other
    want = {
        'P': (cx - 150, cy - 120, 300, 240),
        'Q': (60, 80, 300, 200),
        'O': (60, rg.height - 260, 300, 200),
    }
    wins = {}
    for name, (x, y, w, h) in want.items():
        win = root.create_window(x, y, w, h, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                                 background_pixel=s.white_pixel,
                                 event_mask=X.EnterWindowMask | X.LeaveWindowMask | X.StructureNotifyMask)
        title = f'core-crossing-{name}'
        win.set_wm_name(title)
        win.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
        win.change_property(d.intern_atom('WM_CLASS'), d.intern_atom('STRING'), 8,
                            f'core-crossing-{name}\0CoreCrossing\0'.encode())
        win.set_wm_normal_hints(flags=Xutil.USPosition | Xutil.PPosition | Xutil.USSize | Xutil.PSize,
                                x=x, y=y, width=w, height=h)
        win.map()
        wins[name] = win
    d.sync()
    mapped = set()
    end = time.time() + 10
    while time.time() < end and len(mapped) < len(wins):
        while d.pending_events():
            e = d.next_event()
            if e.type == X.MapNotify:
                mapped.add(e.window.id)
        time.sleep(0.01)
    if len(mapped) < len(wins):
        print('not mapped', flush=True)
        return 1
    # the window manager's placement (and on the bridge the window sync) settles
    time.sleep(1.5)
    names = {}
    for name, win in wins.items():
        t = root.translate_coords(win, 0, 0)
        g = win.get_geometry()
        print(f'geometry {name} {t.x} {t.y} {g.width} {g.height}', flush=True)
        names[win.id] = name
    print(f'screen {rg.width} {rg.height}', flush=True)
    # device 2, from a connection that maps nothing (its ClientPointer stays the core pointer)
    q = display.Display()
    qroot = q.screen().root
    p = qroot.query_pointer()
    deepest, w = qroot, qroot
    while True:
        r = w.query_pointer()
        if not r.child:
            break
        w = r.child
        deepest = w
    label = names.get(deepest.id, hex(deepest.id) if deepest.id != qroot.id else 'root')
    # (a window manager's frame contains the window; the deepest window is the client's own)
    print(f'core-pointer {p.root_x} {p.root_y} deepest {label}', flush=True)
    # what is queued from the map (on B the crossing rule may already have hidden one)
    log = []

    def drain(secs):
        end = time.time() + secs
        while time.time() < end:
            while d.pending_events():
                e = d.next_event()
                if e.type in (X.EnterNotify, X.LeaveNotify) and e.window.id in names:
                    log.append(e)
            time.sleep(0.01)

    # run_grabs.sh puts the real pointer on O first (wherever it was before: on R it may be in P), then says go
    print('ready', flush=True)
    while not os.path.exists(stop + '.start'):
        drain(0.05)
    drain(0.3)
    log.clear()
    print('armed', flush=True)
    while not os.path.exists(stop):
        drain(0.05)
    drain(0.5)
    counts = {name: [0, 0] for name in wins}
    for e in log:
        name = names[e.window.id]
        kind = 'enter' if e.type == X.EnterNotify else 'leave'
        counts[name][0 if kind == 'enter' else 1] += 1
        child = 'None' if not e.child else names.get(e.child.id, hex(e.child.id))
        print(f'crossing {name} {kind} detail={DETAIL.get(e.detail, e.detail)} mode={MODE.get(e.mode, e.mode)} '
              f'child={child} send_event={int(e.send_event)} focus={int(bool(e.flags & 1))} '
              f'same_screen={int(bool(e.flags & 2))} root={e.root_x},{e.root_y} event={e.event_x},{e.event_y}',
              flush=True)
    for name, (n_in, n_out) in counts.items():
        print(f'counts {name} enters {n_in} leaves {n_out}', flush=True)
    return 0


if __name__ == '__main__':
    sys.exit(main())
