#!/usr/bin/env python3
# X side of run_bridge_sync.sh: an X client of the bridge's engine display (DISPLAY) that moves, resizes,
# raises and flags windows the way their own clients would. Needs python3-xlib.
# SPDX-License-Identifier: MIT
import os, sys, time
from Xlib import display, X, Xatom, protocol
d = display.Display()
root = d.screen().root

def win(xid):
    return d.create_resource_object('window', int(xid, 0))

def geom(w):
    g = w.get_geometry()
    t = w.translate_coords(root, 0, 0)
    return (-t.x - g.border_width, -t.y - g.border_width, g.width + 2 * g.border_width, g.height + 2 * g.border_width)

def state_msg(w, action, atom):
    a = d.intern_atom(atom)
    ev = protocol.event.ClientMessage(window=w, client_type=d.intern_atom('_NET_WM_STATE'),
                                      data=(32, [action, a, 0, 1, 0]))
    root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
    d.flush()

def heard_in_order(w, size, t0):
    """One line for each thing window w hears, in its order: `state NAMES` (_NET_WM_STATE's MAXIMIZED_*, FULLSCREEN and
    HIDDEN, `-` for none), `size WxH` (a ConfigureNotify with another size), `edges N` (_GTK_EDGE_CONSTRAINTS) and
    `wm N` (WM_STATE), then `@MS` since t0 and `#N`, the read it came with."""
    props = {d.intern_atom(a): n for a, n in (('_NET_WM_STATE', 'state'), ('_GTK_EDGE_CONSTRAINTS', 'edges'),
                                              ('WM_STATE', 'wm'))}
    reads = 0
    while True:
        events = [d.next_event()]
        events += [d.next_event() for _ in range(d.pending_events())]
        at = '@%.1f #%d' % ((time.monotonic() - t0) * 1000, reads)
        reads += 1
        for e in events:
            if e.type == X.ConfigureNotify and (e.width, e.height) != tuple(size):
                size = (e.width, e.height)
                print('size %dx%d %s' % (*size, at), flush=True)
            elif e.type == X.PropertyNotify and e.atom in props:
                p = w.get_full_property(e.atom, X.AnyPropertyType)
                v = list(p.value) if p else []
                if props[e.atom] == 'state':
                    names = [d.get_atom_name(a).replace('_NET_WM_STATE_', '') for a in v]
                    v = ['+'.join(sorted(n for n in names if n in ('MAXIMIZED_HORZ', 'MAXIMIZED_VERT', 'FULLSCREEN',
                                                                   'HIDDEN'))) or '-']
                print('%s %s %s' % (props[e.atom], v[0] if v else 'none', at), flush=True)

cmd = sys.argv[1]
if cmd == 'desk':  # desk FILE TITLE KEY...: the probe's report of the desktop window titled TITLE
    import json
    rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
    row = next((r for r in rows if r['title'] == sys.argv[3]), {})
    print(','.join(str(row.get(k)) for k in sys.argv[4:]))
    sys.exit(0)
if cmd == 'order':  # order FILE TITLE...: those titles bottom to top as the desktop stacks them
    import json
    rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
    print(' '.join(r['title'] for r in rows if r['title'] in sys.argv[3:]))
    sys.exit(0)
if cmd == 'covered':  # covered FILE TITLE: whether a desktop window above TITLE overlaps it (mutter's test in
    # meta_window_set_demands_attention: True or False)
    import json
    rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
    i = next((n for n, r in enumerate(rows) if r['title'] == sys.argv[3]), None)
    if i is None:
        print('none')
        sys.exit(0)
    a = rows[i]
    over = lambda b: a['x'] < b['x'] + b['w'] and b['x'] < a['x'] + a['w'] and a['y'] < b['y'] + b['h'] and \
        b['y'] < a['y'] + a['h']
    print(any(over(b) for b in rows[i + 1:]))
    sys.exit(0)
if cmd == 'rootatoms':  # rootatoms PROP: the names in the root's ATOM property PROP
    p = root.get_full_property(d.intern_atom(sys.argv[2]), Xatom.ATOM)
    print(' '.join(sorted(d.get_atom_name(a) for a in (p.value if p else []))))
    sys.exit(0)
if cmd == 'rootwin':  # rootwin PROP: the root's WINDOW property PROP (none: absent)
    p = root.get_full_property(d.intern_atom(sys.argv[2]), Xatom.WINDOW)
    print('%#x' % p.value[0] if p and len(p.value) else 'none')
    sys.exit(0)
if cmd == 'rootcard':  # rootcard PROP...: the values of each CARDINAL property PROP of the root (none: absent)
    for prop in sys.argv[2:]:
        p = root.get_full_property(d.intern_atom(prop), Xatom.CARDINAL)
        print(','.join(str(v) for v in p.value) if p else 'none', end='\n' if prop == sys.argv[-1] else ' ')
    sys.exit(0)
if cmd == 'inputfocus':  # inputfocus: the window with the X input focus, on the bridge's reverse keyboard
    # (GetInputFocus reads the core keyboard, which the agent keeps on its own focus window)
    from Xlib.protocol import rq
    from Xlib.ext import xinput as xi

    class XIGetFocus(rq.ReplyRequest):
        _request = rq.Struct(
            rq.Card8('opcode'),
            rq.Opcode(50),  # XIGetFocus
            rq.RequestLength(),
            xi.DEVICEID('deviceid'),
            rq.Pad(2),
        )
        _reply = rq.Struct(
            rq.ReplyCode(),
            rq.Pad(1),
            rq.Card16('sequence_number'),
            rq.ReplyLength(),
            rq.Card32('focus'),
            rq.Pad(20),
        )

    devs = d.xinput_query_device(xi.AllDevices).devices
    rev = next((dev.deviceid for dev in devs if dev.name == 'xwlbridge-reverse keyboard'), None)
    if rev is None:
        print('%#x' % d.get_input_focus().focus.id)
        sys.exit(0)
    opcode = d.query_extension('XInputExtension').major_opcode
    focus = XIGetFocus(display=d.display, opcode=opcode, deviceid=rev).focus
    print('%#x' % focus)
    sys.exit(0)
if cmd == 'waitwm':  # waitwm TITLE: a client that maps a window and waits for a window manager to manage it, as
    # TeamViewer's GUI check does (ICCCM WM_STATE NormalState on its window); prints the window's id and either
    # "managed in N ms" or "not managed in 5 s", then waits
    import select
    title = sys.argv[2]
    s = d.screen()
    w = root.create_window(60, 60, 200, 120, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel, event_mask=X.PropertyChangeMask)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    wm_state = d.intern_atom('WM_STATE')

    def normal():
        p = w.get_full_property(wm_state, X.AnyPropertyType)
        return p is not None and p.property_type == wm_state and p.format == 32 and list(p.value) == [1, 0]
    t0 = time.monotonic()
    w.map()
    d.flush()
    ms = None
    while time.monotonic() - t0 < 5:
        if normal():
            ms = (time.monotonic() - t0) * 1000
            break
        select.select([d.fileno()], [], [], 0.05)
        while d.pending_events():
            d.next_event()
    print('%#x %s' % (w.id, 'managed in %d ms' % ms if ms is not None else 'not managed in 5 s'), flush=True)
    while True:
        d.next_event()
def requests(w, steps):
    # ACTION:ATOM[:ATOM2] ...: _NET_WM_STATE requests (0 remove, 1 add, 2 toggle), in order and in one flush
    for step in steps:
        action, *names = step.split(':')
        a = [d.intern_atom(n) for n in names[:2]] + [0]
        ev = protocol.event.ClientMessage(window=w, client_type=d.intern_atom('_NET_WM_STATE'),
                                          data=(32, [int(action), a[0], a[1], 1, 0]))
        root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
    d.sync()

def normal_hints(w, ww, hh):
    # WM_NORMAL_HINTS with PSize, as toolkits set it before the map (ICCCM 4.1.2.3)
    w.change_property(Xatom.WM_NORMAL_HINTS, Xatom.WM_SIZE_HINTS, 32, [1 << 3, 0, 0, ww, hh] + [0] * 13)

def icon_words(size, r, g, b):
    px = (0xff << 24) | ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff)
    return [size, size] + [px] * (size * size)

if cmd == 'iconwin':  # iconwin TITLE X Y W H SIZE R G B [hints] [release=FILE] [seen=FILE]: a window with a
    # 64 px-style _NET_WM_ICON image of one colour before its map (an app that sets its icon as it starts); hints
    # adds WM_NORMAL_HINTS (PSize) as toolkits do; release=FILE holds the map until FILE exists (at most 60 s), like
    # an app that prepares its window long before it shows it; seen=FILE prints "seen yes" (or "seen no") after the
    # id: whether FILE existed when the window mapped. Prints its id and stays mapped
    title = sys.argv[2]
    x, y, ww, hh, size = (int(v, 0) for v in sys.argv[3:8])
    r, g, b = (int(v, 0) for v in sys.argv[8:11])
    opts = dict(a.split('=', 1) if '=' in a else (a, '') for a in sys.argv[11:])
    s = d.screen()
    w = root.create_window(x, y, ww, hh, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    if 'hints' in opts:
        normal_hints(w, ww, hh)
    w.change_property(d.intern_atom('_NET_WM_ICON'), Xatom.CARDINAL, 32, icon_words(size, r, g, b))
    if 'release' in opts:
        d.sync()
        end = time.time() + 60
        while not os.path.exists(opts['release']) and time.time() < end:
            time.sleep(0.02)
    seen = os.path.exists(opts['seen']) if 'seen' in opts else None
    w.map()
    d.sync()
    print('%#x' % w.id, flush=True)
    if seen is not None:
        print('seen %s' % ('yes' if seen else 'no'), flush=True)
    while True:
        d.next_event()
if cmd == 'latent':  # latent CLASS SECONDS [hints]: a root window with WM_CLASS (class CLASS) and a _NET_WM_ICON
    # that is never mapped (and WM_NORMAL_HINTS with hints: prepared, as a top-level an app has not shown yet);
    # prints its id, and exits after SECONDS (0: when killed), which destroys the window
    cls, secs = sys.argv[2], float(sys.argv[3])
    s = d.screen()
    w = root.create_window(40, 40, 200, 100, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel)
    w.set_wm_name(cls)
    w.set_wm_class(cls.lower(), cls)
    if 'hints' in sys.argv[4:]:
        normal_hints(w, 200, 100)
    w.change_property(d.intern_atom('_NET_WM_ICON'), Xatom.CARDINAL, 32, icon_words(64, 0x55, 0x66, 0x77))
    d.sync()
    print('%#x' % w.id, flush=True)
    if secs > 0:
        time.sleep(secs)
        sys.exit(0)
    while True:
        d.next_event()
if cmd in ('premap', 'place', 'firstmap'):
    # premap TITLE ATOM...: a window that writes _NET_WM_STATE before its map; prints its id, waits
    # place TITLE X Y W H [ATOM...]: the same at a user position and size (USPosition, USSize)
    # firstmap TITLE X Y W H [ATOM...]: place, and the client watches its window (as `watch` does)
    # Among the atoms, `watch` makes the client print `first WxH` (its X size at its MapNotify) and a
    # `state ATOM... @MS` line for each _NET_WM_STATE PropertyNotify (the property timeline, MS since the map),
    # `order` makes it print what it hears of its state and of its size in the order it hears it instead
    # (heard_in_order below: run_max_axes.sh part g),
    # `nohints` drops place's USPosition/USSize (an X window at its own position, unhinted: premap's case) and
    # `nodeco` asks for no decorations (_MOTIF_WM_HINTS).
    # Among the atoms, border:N gives the window an X border of N, type:NAME writes NAME as its
    # _NET_WM_WINDOW_TYPE before the map, and then:ACTION:ATOM[:ATOM2] is a _NET_WM_STATE request sent right after
    # the map, in the same flush (before the window manager can have answered the map: Wine restoring a placement
    # right after SW_SHOWMAXIMIZED)
    from Xlib import Xutil
    title = sys.argv[2]
    geo, atoms = ((80, 80, 220, 140), sys.argv[3:]) if cmd == 'premap' else \
        (tuple(int(v) for v in sys.argv[3:7]), sys.argv[7:])
    then = [a[len('then:'):] for a in atoms if a.startswith('then:')]
    types = [a[len('type:'):] for a in atoms if a.startswith('type:')]
    usertime = next((int(a[len('usertime:'):]) for a in atoms if a.startswith('usertime:')), None)
    noinput = 'input:false' in atoms
    iconic = 'iconic' in atoms
    nodeco = 'nodeco' in atoms
    order = 'order' in atoms
    watch = cmd == 'firstmap' or 'watch' in atoms
    nohints = 'nohints' in atoms
    bw = sum(int(a[len('border:'):]) for a in atoms if a.startswith('border:'))
    atoms = [a for a in atoms if a not in ('iconic', 'nodeco', 'watch', 'nohints', 'order') and
             not a.startswith(('then:', 'border:', 'type:', 'usertime:', 'input:'))]
    s = d.screen()
    w = root.create_window(*geo, bw, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel,
                           event_mask=(X.StructureNotifyMask | X.PropertyChangeMask) if watch else 0)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    if cmd in ('place', 'firstmap') and not nohints:
        w.set_wm_normal_hints(flags=Xutil.USPosition | Xutil.USSize, x=geo[0], y=geo[1], width=geo[2],
                              height=geo[3])
    w.change_property(d.intern_atom('_NET_WM_STATE'), Xatom.ATOM, 32, [d.intern_atom(a) for a in atoms])
    if nodeco:
        m = d.intern_atom('_MOTIF_WM_HINTS')
        w.change_property(m, m, 32, [2, 0, 0, 0, 0])
    if types:
        w.change_property(d.intern_atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32,
                          [d.intern_atom(t) for t in types])
    if usertime is not None:
        w.change_property(d.intern_atom('_NET_WM_USER_TIME'), Xatom.CARDINAL, 32, [usertime])
    if iconic:
        # StateHint, initial_state IconicState (xterm -iconic)
        w.change_property(Xatom.WM_HINTS, Xatom.WM_HINTS, 32, [2, 0, 3, 0, 0, 0, 0, 0, 0])
    elif noinput:
        # InputHint, input False (ICCCM's No Input model)
        w.change_property(Xatom.WM_HINTS, Xatom.WM_HINTS, 32, [1, 0, 0, 0, 0, 0, 0, 0, 0])
    t0 = time.monotonic()
    w.map()
    if then:
        requests(w, then)
    d.sync()
    print('%#x' % w.id, flush=True)
    if cmd == 'firstmap':
        # when it mapped (CLOCK_MONOTONIC us, as GLib.get_monotonic_time()): run_max_axes.sh times the first frame
        print('map %d' % (t0 * 1e6), flush=True)
    if order:
        heard_in_order(w, geo[2:], t0)
    if not watch:
        while True:
            d.next_event()
    net_wm_state = d.intern_atom('_NET_WM_STATE')
    first = False
    while True:
        e = d.next_event()
        if e.type == X.MapNotify and not first and e.window == w:
            g = w.get_geometry()
            print('first %dx%d' % (g.width, g.height), flush=True)
            first = True
        elif e.type == X.PropertyNotify and e.atom == net_wm_state:
            # the value now (a later change has its own event and line)
            p = w.get_full_property(net_wm_state, Xatom.ATOM)
            names = ' '.join(d.get_atom_name(a) for a in p.value) if p else ''
            print('state %s @%d' % (names, (time.monotonic() - t0) * 1000), flush=True)
if cmd == 'twowin':  # twowin TITLEA TITLEB TRIGGER: two shown windows of one client; prints their ids, and once
    # TRIGGER exists sets the X focus to the second from this same client (XSetInputFocus), then waits
    title_a, title_b, trigger = sys.argv[2:5]
    s = d.screen()
    a = root.create_window(80, 80, 220, 140, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel)
    b = root.create_window(380, 80, 220, 140, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel)
    for w, title in ((a, title_a), (b, title_b)):
        w.set_wm_name(title)
        w.set_wm_class(title, title)
        w.map()
    d.sync()
    print('%#x %#x' % (a.id, b.id), flush=True)
    while not os.path.exists(trigger):
        time.sleep(0.1)
    d.set_input_focus(b, X.RevertToParent, X.CurrentTime)
    d.sync()
    print('focused', flush=True)
    while True:
        d.next_event()
if cmd == 'menu':  # menu TITLE X Y W H: a window TITLE (WxH at X,Y) and, of the same client, an override-redirect
    # popup menu on it (_NET_WM_WINDOW_TYPE_POPUP_MENU, 150x180, transient for it, not mapped yet); prints
    # "WINDOW MENU" and keeps the connection, and so both windows, until it is killed (the caller maps, resizes and
    # unmaps the menu, with xdotool, as its client would)
    title = sys.argv[2]
    x, y, ww, hh = (int(v) for v in sys.argv[3:7])
    s = d.screen()
    top = root.create_window(x, y, ww, hh, 0, s.root_depth, background_pixel=s.white_pixel)
    top.set_wm_name(title)
    top.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
    top.set_wm_class(title, title)
    top.map()
    menu = root.create_window(x + 20, y + 30, 150, 180, 1, s.root_depth, background_pixel=s.black_pixel,
                              border_pixel=s.white_pixel, override_redirect=True)
    menu.change_property(d.intern_atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32,
                         [d.intern_atom('_NET_WM_WINDOW_TYPE_POPUP_MENU')])
    menu.change_property(Xatom.WM_TRANSIENT_FOR, Xatom.WINDOW, 32, [top.id])
    d.sync()
    print('%#x %#x' % (top.id, menu.id), flush=True)
    while True:
        d.next_event()
if cmd == 'solid':  # solid TITLE X Y W H RRGGBB: a managed window (WxH at X,Y) whose whole content is one colour,
    # mapped until killed; the caller redraws it with `fill` while it is hidden; prints its id
    title = sys.argv[2]
    x, y, ww, hh = (int(v) for v in sys.argv[3:7])
    colour = int(sys.argv[7], 16)
    nodeco = len(sys.argv) > 8 and sys.argv[8] == 'nodeco'
    s = d.screen()
    w = root.create_window(x, y, ww, hh, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=colour)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    if nodeco:
        m = d.intern_atom('_MOTIF_WM_HINTS')
        w.change_property(m, m, 32, [2, 0, 0, 0, 0])
    w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
    w.map()
    d.sync()
    print('%#x' % w.id, flush=True)
    while True:
        d.next_event()
if cmd == 'firstsize':  # firstsize TITLE W H [nodeco]: a managed window that prints its id and the first size X
    # tells it after the map (the first ConfigureNotify whose size differs from the one asked for, or its final size
    # when it is not resized); for comparing the configure_bounds clamp with GNOME's own Xwayland
    title = sys.argv[2]
    ww, hh = (int(v) for v in sys.argv[3:5])
    nodeco = len(sys.argv) > 5 and sys.argv[5] == 'nodeco'
    s = d.screen()
    w = root.create_window(0, 0, ww, hh, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel,
                           event_mask=X.StructureNotifyMask | X.ExposureMask)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    if nodeco:
        m = d.intern_atom('_MOTIF_WM_HINTS')
        w.change_property(m, m, 32, [2, 0, 0, 0, 0])
    w.map()
    d.sync()
    print('%#x' % w.id, flush=True)
    t0 = time.monotonic()
    first = None
    while time.monotonic() - t0 < 2.5:
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ConfigureNotify and (e.width, e.height) != (ww, hh):
                first = (e.width, e.height)
                break
        if first is not None:
            break
        time.sleep(0.01)
    if first is None:
        g = w.get_geometry()
        first = (g.width, g.height)
    print('%dx%d' % first, flush=True)
    while True:
        d.next_event()
if cmd == 'noinput':  # noinput TITLE: a 200x100 window with WM_HINTS input false and no WM_TAKE_FOCUS
    # (an on-screen keyboard), mapped until killed; prints its id
    title = sys.argv[2]
    s = d.screen()
    w = root.create_window(80, 80, 200, 100, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    w.change_property(Xatom.WM_HINTS, Xatom.WM_HINTS, 32, [1, 0, 0, 0, 0, 0, 0, 0, 0])
    w.map()
    d.sync()
    print('%#x' % w.id, flush=True)
    while True:
        d.next_event()
if cmd == 'or-window':  # or-window [--type T] X Y W H: a parentless override-redirect window (with
    # _NET_WM_WINDOW_TYPE T when given) that stays mapped, at its X position, until killed; prints its id
    args = sys.argv[2:]
    typ = None
    if args[:1] == ['--type']:
        typ, args = args[1], args[2:]
    x, y, ww, hh = (int(v) for v in args[:4])
    title = 'or-window' + ((' ' + typ) if typ else '')
    s = d.screen()
    w = root.create_window(x, y, ww, hh, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel, override_redirect=True)
    w.set_wm_name(title)
    w.set_wm_class(title, title)
    if typ:
        atom = typ if typ.startswith('_NET_WM_WINDOW_TYPE_') else '_NET_WM_WINDOW_TYPE_' + typ
        w.change_property(d.intern_atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32, [d.intern_atom(atom)])
    w.map()
    d.sync()
    print('%#x' % w.id, flush=True)
    while True:
        d.next_event()
xid = sys.argv[2]
w = win(xid)
if cmd == 'geom':
    print('%d,%d,%dx%d' % geom(w))
elif cmd == 'frame':  # the window less the shadow its client draws in it (_GTK_FRAME_EXTENTS), mutter's frame: X,Y WxH
    x, y, ww, hh = geom(w)
    p = w.get_full_property(d.intern_atom('_GTK_FRAME_EXTENTS'), Xatom.CARDINAL)
    left, right, top, bottom = p.value if p and len(p.value) == 4 else (0, 0, 0, 0)
    print('%d,%d %dx%d' % (x + left, y + top, ww - left - right, hh - top - bottom))
elif cmd == 'fill':  # fill RRGGBB: the client redraws its whole window in that colour (background + clear, so an
    # expose after it is shown again keeps the new colour)
    w.change_attributes(background_pixel=int(sys.argv[3], 16))
    w.clear_area()
    d.sync()
elif cmd == 'animate':  # x0 y0 dx steps ms: the client moves its own window, step by step
    x0, y0, dx, n, ms = (int(v) for v in sys.argv[3:8])
    for i in range(n + 1):
        w.configure(x=x0 + i * dx, y=y0)
        d.flush()
        time.sleep(ms / 1000)
    d.sync()
elif cmd == 'resize':  # w h
    w.configure(width=int(sys.argv[3]), height=int(sys.argv[4])); d.sync()
elif cmd == 'above':
    state_msg(w, 1, '_NET_WM_STATE_ABOVE'); d.sync()
elif cmd == 'unabove':
    state_msg(w, 0, '_NET_WM_STATE_ABOVE'); d.sync()
elif cmd == 'below':  # the client asks for _NET_WM_STATE_BELOW (wmctrl -b add,below)
    state_msg(w, 1, '_NET_WM_STATE_BELOW'); d.sync()
elif cmd == 'unbelow':
    state_msg(w, 0, '_NET_WM_STATE_BELOW'); d.sync()
elif cmd == 'fullscreen':  # the client asks for _NET_WM_STATE_FULLSCREEN (a game going fullscreen)
    state_msg(w, 1, '_NET_WM_STATE_FULLSCREEN'); d.sync()
elif cmd == 'unfullscreen':
    state_msg(w, 0, '_NET_WM_STATE_FULLSCREEN'); d.sync()
elif cmd == 'attention':  # the client asks for _NET_WM_STATE_DEMANDS_ATTENTION
    state_msg(w, 1, '_NET_WM_STATE_DEMANDS_ATTENTION'); d.sync()
elif cmd == 'urgent':
    h = w.get_wm_hints() or {}
    flags = (h.get('flags', 0) if isinstance(h, dict) else h.flags) | (1 << 8)
    w.set_wm_hints(flags=flags, input=1); d.sync()
elif cmd == 'raise':
    w.configure(stack_mode=X.Above); d.sync()
elif cmd == 'lower':  # XLowerWindow / ConfigureWindow stack_mode Below
    w.configure(stack_mode=X.Below); d.sync()
elif cmd == 'activate':
    ev = protocol.event.ClientMessage(window=w, client_type=d.intern_atom('_NET_ACTIVE_WINDOW'),
                                      data=(32, [1, 0, 0, 0, 0]))
    root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask); d.sync()
elif cmd == 'stack':  # the root's children (bottom to top) that are these xids
    ids = [int(v, 0) for v in sys.argv[2:]]
    print(' '.join('%#x' % c.id for c in root.query_tree().children if c.id in ids))
elif cmd == 'extents':  # the frame extents the window's frame declares (_NET_FRAME_EXTENTS): left,right,top,bottom
    p = w.get_full_property(d.intern_atom('_NET_FRAME_EXTENTS'), Xatom.CARDINAL)
    print(','.join(str(v) for v in p.value) if p else 'none')
elif cmd == 'setopacity':  # setopacity VALUE: _NET_WM_WINDOW_OPACITY (CARDINAL) as Qt setWindowOpacity or transset
    w.change_property(d.intern_atom('_NET_WM_WINDOW_OPACITY'), Xatom.CARDINAL, 32, [int(sys.argv[3], 0)]); d.sync()
elif cmd == 'icon':  # icon SIZE R G B [A]: a _NET_WM_ICON image of one colour (CARDINAL, ARGB32)
    size, r, g, b = (int(v, 0) for v in sys.argv[3:7])
    a = int(sys.argv[7], 0) if len(sys.argv) > 7 else 255
    px = ((a & 0xff) << 24) | ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff)
    w.change_property(d.intern_atom('_NET_WM_ICON'), Xatom.CARDINAL, 32,
                      [size, size] + [px] * (size * size))
    d.sync()
elif cmd == 'fade':  # fade FROM TO STEPS MS: a fade that animates _NET_WM_WINDOW_OPACITY, MS per step
    a = d.intern_atom('_NET_WM_WINDOW_OPACITY')
    frm, to, steps, ms = (int(v, 0) for v in sys.argv[3:7])
    for i in range(steps + 1):
        w.change_property(a, Xatom.CARDINAL, 32, [frm + (to - frm) * i // steps]); d.sync()
        time.sleep(ms / 1000)
elif cmd == 'netstate':  # the names in _NET_WM_STATE, in the property's order
    p = w.get_full_property(d.intern_atom('_NET_WM_STATE'), Xatom.ATOM)
    print(' '.join(d.get_atom_name(a) for a in (p.value if p else [])))
elif cmd == 'state':  # state ACTION ATOM [ATOM2]: a _NET_WM_STATE request (0 remove, 1 add, 2 toggle)
    atoms = [d.intern_atom(a) for a in sys.argv[4:6]] + [0]
    ev = protocol.event.ClientMessage(window=w, client_type=d.intern_atom('_NET_WM_STATE'),
                                      data=(32, [int(sys.argv[3]), atoms[0], atoms[1], 1, 0]))
    root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask); d.sync()
elif cmd == 'requests':  # requests ACTION:ATOM[:ATOM2]...: _NET_WM_STATE requests back to back, in one flush
    requests(w, sys.argv[3:])
elif cmd == 'write':  # write ATOM...: the client writes its own _NET_WM_STATE (after map: the window manager's)
    w.change_property(d.intern_atom('_NET_WM_STATE'), Xatom.ATOM, 32, [d.intern_atom(a) for a in sys.argv[3:]])
    d.sync()
elif cmd == 'wmstate':  # ICCCM WM_STATE (type WM_STATE, format 32): Withdrawn, Normal or Iconic, with " icon ID" when it
    # names an icon window; "none" when absent, "bad ..." when it is not as ICCCM 4.1.3.1 has it
    a = d.intern_atom('WM_STATE')
    p = w.get_full_property(a, X.AnyPropertyType)
    if p is None:
        print('none')
    elif p.property_type != a or p.format != 32 or len(p.value) != 2:
        print('bad type %s format %d %r' % (d.get_atom_name(p.property_type), p.format, list(p.value)))
    else:
        print({0: 'Withdrawn', 1: 'Normal', 3: 'Iconic'}.get(p.value[0], str(p.value[0])) +
              ('' if p.value[1] == 0 else ' icon %#x' % p.value[1]))
elif cmd == 'hasprop':  # hasprop PROP: yes when the window has property PROP (of any type, even empty)
    print('yes' if d.intern_atom(sys.argv[3]) in w.list_properties() else 'no')
elif cmd == 'withdraw':  # ICCCM 4.1.4 withdraw (XWithdrawWindow): unmap and the synthetic UnmapNotify
    w.unmap()
    ev = protocol.event.UnmapNotify(event=root, window=w, from_configure=False)
    root.send_event(ev, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask); d.sync()
elif cmd == 'map':
    w.map(); d.sync()
