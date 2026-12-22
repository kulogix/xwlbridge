#!/usr/bin/env python3
"""gtk4_mods_probe.py: a GTK 4 client that logs what it hears of the keyboard's state, for run_gtk4_mods.sh.

  gtk4_mods_probe.py client TITLE OUT [WAITFILE]
                                 a 420x220 undecorated GTK 4 window (GDK_BACKEND says on what): a password entry (its
                                 Caps Lock warning) over a drag source (left half) and a drop target (right half).
                                 With WAITFILE it loads GTK and opens its display once that file is there (`-`: as
                                 soon as the display lets it in), as an app started before its display does.
  gtk4_mods_probe.py listen OUT  asks for the state events as GTK 4 does (an override-redirect window, then
                                 XkbStateNotify of XkbUseCoreKbd, the effective modifiers and group), and logs each
                                 one as it comes: what the toolkit makes of two equal ones does not show in its own.
  gtk4_mods_probe.py viewer [asks]
                                 a VNC server's agent (its script's name says so to the bridge, which takes a link to
                                 it called x0vncserver for one): types and drags with XTest on its core devices. With
                                 `asks` it has an override-redirect window and asks for the state events after that, as
                                 a toolkit does (RealVNC's asks before): it is to keep those devices all the same. A line
                                 of stdin is a chain of ct_input.py's words (move X Y, press X Y, release,
                                 keydown K, keyup K, key K, sleep MS, mark NAME), or `burst +K -K ...`: those keys down
                                 and up in one write.
  gtk4_mods_probe.py compare STEPS [DESIGNED]
                                 STEPS has a line per step and side: SIDE (R or B), the step, then FILE:FROM:TO (byte
                                 offsets) for each client's part of the log. Prints PASS or FAIL for each step and
                                 both sides' facts, and a third side's, X, unjudged. DESIGNED is a comma list of the
                                 steps that differ by design: STEP (not judged), STEP=KIND+KIND (judged by these kinds
                                 of facts alone) or STEP=last (by the state each client heard last). The exit status
                                 is 0 when no step failed.

Each line of OUT is one JSON event with `t` (CLOCK_MONOTONIC): `active` (GtkWindow:is-active), `dev` (a property of the
seat's keyboard GdkDevice changed: modifier-state, caps-lock-state, num-lock-state, layouts), `silent` (one of them
changed with no notify), `modifiers` (GtkEventControllerKey's signal), `key` and `up`, `icon` (the password entry's
Caps Lock warning), `motion` (the pointer's event state), `drag-*` (the source: the action GTK selected) and `drop-*`
(the target: the drag's actions, the one a GtkDropTarget takes of them, and the keyboard's state then); `xkb` (listen).
SPDX-License-Identifier: MIT
"""
import json
import os
import sys
import time

WATCHED = ('modifier-state', 'caps-lock-state', 'num-lock-state', 'direction', 'has-bidi-layouts', 'layout-names',
           'active-layout-index')
# the modifiers and buttons of a GdkModifierType, by name (the rest in hex)
MODS = {1: 'shift', 2: 'lock', 4: 'control', 8: 'alt', 0x100: 'button1', 1 << 26: 'super', 1 << 27: 'hyper',
        1 << 28: 'meta'}
ACTIONS = {1: 'copy', 2: 'move', 4: 'link', 8: 'ask'}


def names(value, table):
    value = int(value)
    out = [n for bit, n in table.items() if value & bit]
    rest = value & ~sum(table)
    return '|'.join(out + ([hex(rest)] if rest else [])) or '-'


def client(title, out, wait):
    import gi
    gi.require_version('Gdk', '4.0')
    gi.require_version('Gtk', '4.0')
    from gi.repository import Gdk, GLib, GObject, Gtk

    if wait is not None:
        # GTK is loaded and there is no display yet: it is opened the moment it can be
        end = time.monotonic() + 60
        display = None
        while display is None and time.monotonic() < end:
            time.sleep(0.002)
            if wait == '-' or os.path.exists(wait):
                display = Gdk.Display.open(os.environ['DISPLAY'])
        if display is None:
            sys.exit(f'gtk4_mods_probe.py: no display {os.environ["DISPLAY"]} in 60 s')
        Gdk.DisplayManager.get().set_default_display(display)
        # (PyGObject refuses to make a widget when there was no display as it loaded GTK)
        sys.modules['gi.overrides.Gtk'].initialized = True
    opened = time.monotonic()
    log = open(out, 'a', encoding='utf-8', buffering=1)

    def say(event, **kw):
        log.write(json.dumps({'event': event, 't': round(time.monotonic(), 4), **kw}) + '\n')

    win = Gtk.Window(title=title, decorated=False, resizable=False)
    win.set_default_size(420, 220)
    entry = Gtk.PasswordEntry()
    entry.set_size_request(420, 40)
    source, target = Gtk.DrawingArea(), Gtk.DrawingArea()
    for area in (source, target):
        area.set_size_request(210, 180)
    box, row = Gtk.Box(orientation=Gtk.Orientation.VERTICAL), Gtk.Box()
    row.append(source)
    row.append(target)
    box.append(entry)
    box.append(row)
    win.set_child(box)
    win.connect('notify::is-active', lambda w, _: say('active', now=w.is_active()))

    keyboard = {}
    known = {}

    def seat_keyboard():
        return win.get_display().get_default_seat().get_keyboard()

    def value(prop):
        v = keyboard['taken'].get_property(prop)
        if prop == 'modifier-state':
            return names(v, MODS)
        return v if isinstance(v, (bool, int, str, list)) else str(getattr(v, 'value_nick', v))

    # (none is read before the window is up: the first read of one loads GTK's keymap)
    props = [p.name for p in Gdk.Device.list_properties() if p.name in WATCHED]

    def notify(_, spec):
        if spec.name in props:
            v = value(spec.name)
            # (a keymap that GTK read again and that is the same: the bridge's core keyboard has a keymap of its own)
            if spec.name.startswith('layout') and known.get(spec.name) == v:
                return
            known[spec.name] = v
            say('dev', prop=spec.name, value=v)

    def realized(_):
        # as a GtkPasswordEntry does for its Caps Lock warning: the seat's keyboard there is then
        keyboard['taken'] = seat_keyboard()
        keyboard['taken'].connect('notify', notify)

    win.connect('realize', realized)

    def poll():
        # (GDK's own copies of the state: no request to the X server)
        for p in ('modifier-state', 'caps-lock-state', 'num-lock-state'):
            v = value(p)
            if v != known[p]:
                known[p] = v
                say('silent', prop=p, value=v)
        return True

    def state_now():
        return known.get('modifier-state', 'no-such-property')

    keys = Gtk.EventControllerKey()
    keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)

    def modifiers(_, state):
        say('modifiers', state=names(state, MODS))
        return False

    def pressed(_, keyval, code, state):
        say('key', key=Gdk.keyval_name(keyval), state=names(state, MODS), dev=state_now())
        return False

    keys.connect('modifiers', modifiers)
    keys.connect('key-pressed', pressed)
    keys.connect('key-released', lambda _, keyval, code, state: say('up', key=Gdk.keyval_name(keyval),
                                                                   state=names(state, MODS), dev=state_now()))
    win.add_controller(keys)

    # the Caps Lock warning is a GtkImage among the entry's own children
    child = entry.get_first_child()
    while child is not None:
        if isinstance(child, Gtk.Image) and child.get_icon_name() == 'caps-lock-symbolic':
            child.connect('notify::visible', lambda i, _: say('icon', shown=i.get_visible()))
        child = child.get_next_sibling()

    pointer = Gtk.EventControllerMotion()

    def motion(c, x, y):
        say('motion', state=names(c.get_current_event_state(), MODS))

    pointer.connect('motion', motion)
    win.add_controller(pointer)

    action = lambda a: names(a, ACTIONS)
    every = Gdk.DragAction.COPY | Gdk.DragAction.MOVE | Gdk.DragAction.LINK
    drags = Gtk.DragSource(actions=every)
    drags.connect('prepare', lambda *_: Gdk.ContentProvider.new_for_value('gtk4 text'))

    def begin(_, drag):
        say('drag-begin', action=action(drag.get_selected_action()))
        drag.connect('notify::selected-action',
                     lambda d, _: say('drag-action', action=action(d.get_selected_action())))

    drags.connect('drag-begin', begin)
    drags.connect('drag-end', lambda _, d, gone: say('drag-end', action=action(d.get_selected_action()), delete=gone))

    def cancel(_, drag, reason):
        say('drag-cancel', reason=reason.value_nick)
        return False

    drags.connect('drag-cancel', cancel)
    source.add_controller(drags)

    drops = Gtk.DropTarget.new(GObject.TYPE_STRING, every)
    seen = {}

    def chosen(event, always=False):
        drop = drops.get_current_drop()
        offered = int(drop.get_actions()) if drop else 0
        # gtk_drop_target's own choice (make_action_unique): copy, move, link in this order
        one = next((a for a in (Gdk.DragAction.COPY, Gdk.DragAction.MOVE, Gdk.DragAction.LINK) if offered & int(a)),
                   Gdk.DragAction(0))
        now = (action(offered), action(one), state_now())
        if always or seen.get('now') != now:
            seen['now'] = now
            say(event, offered=now[0], takes=now[1], dev=now[2])
        return one

    def enter(t, x, y):
        t.get_current_drop().connect('notify::actions', lambda *_: chosen('drop-actions'))
        return chosen('drop-enter', True)

    drops.connect('enter', enter)
    drops.connect('motion', lambda *_: chosen('drop-motion'))
    drops.connect('leave', lambda *_: say('drop-leave'))

    def dropped(t, text, x, y):
        chosen('drop', True)
        say('dropped', text=text)
        return True

    drops.connect('drop', dropped)
    target.add_controller(drops)

    loop = GLib.MainLoop()
    win.connect('close-request', lambda *_: loop.quit())

    def ready():
        for p in props:
            known[p] = value(p)
        GLib.timeout_add(100, poll)
        say('ready', gtk='%d.%d.%d' % (Gtk.get_major_version(), Gtk.get_minor_version(), Gtk.get_micro_version()),
            display=type(win.get_display()).__name__, opened=round(opened, 4), props=known,
            keyboard=keyboard['taken'].get_name(), later=seat_keyboard().get_name())

    win.connect('map', lambda *_: GLib.timeout_add(300, lambda: ready()))
    entry.grab_focus()
    win.present()
    loop.run()


def listen(out):
    import ctypes

    X = ctypes.CDLL('libX11.so.6')
    CORE, STATE, ASKED = 0x100, 2, 0x11  # XkbUseCoreKbd, XkbStateNotify, its effective modifiers and group

    class State(ctypes.Structure):  # XkbStateNotifyEvent
        _fields_ = [('type', ctypes.c_int), ('serial', ctypes.c_ulong), ('send_event', ctypes.c_int),
                    ('display', ctypes.c_void_p), ('time', ctypes.c_ulong), ('xkb_type', ctypes.c_int),
                    ('device', ctypes.c_int), ('changed', ctypes.c_uint), ('group', ctypes.c_int),
                    ('base_group', ctypes.c_int), ('latched_group', ctypes.c_int), ('locked_group', ctypes.c_int),
                    ('mods', ctypes.c_uint), ('base_mods', ctypes.c_uint), ('latched_mods', ctypes.c_uint),
                    ('locked_mods', ctypes.c_uint), ('compat_state', ctypes.c_int), ('grab_mods', ctypes.c_ubyte),
                    ('compat_grab_mods', ctypes.c_ubyte), ('lookup_mods', ctypes.c_ubyte),
                    ('compat_lookup_mods', ctypes.c_ubyte), ('ptr_buttons', ctypes.c_int), ('keycode', ctypes.c_ubyte),
                    ('event_type', ctypes.c_byte), ('req_major', ctypes.c_byte), ('req_minor', ctypes.c_byte)]

    class Attributes(ctypes.Structure):  # XSetWindowAttributes
        _fields_ = [('background_pixmap', ctypes.c_ulong), ('background_pixel', ctypes.c_ulong),
                    ('border_pixmap', ctypes.c_ulong), ('border_pixel', ctypes.c_ulong), ('bit_gravity', ctypes.c_int),
                    ('win_gravity', ctypes.c_int), ('backing_store', ctypes.c_int), ('backing_planes', ctypes.c_ulong),
                    ('backing_pixel', ctypes.c_ulong), ('save_under', ctypes.c_int), ('event_mask', ctypes.c_long),
                    ('do_not_propagate_mask', ctypes.c_long), ('override_redirect', ctypes.c_int),
                    ('colormap', ctypes.c_ulong), ('cursor', ctypes.c_ulong)]

    X.XOpenDisplay.restype = ctypes.c_void_p
    X.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    X.XDefaultRootWindow.restype = ctypes.c_ulong
    X.XCreateWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int] * 2 + [ctypes.c_uint] * 3 + \
        [ctypes.c_int, ctypes.c_uint, ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(Attributes)]
    X.XCreateWindow.restype = ctypes.c_ulong
    X.XkbQueryExtension.argtypes = [ctypes.c_void_p] + [ctypes.POINTER(ctypes.c_int)] * 5
    X.XkbSelectEventDetails.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong]
    X.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    X.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    d = X.XOpenDisplay(None)
    if not d:
        sys.exit(f'gtk4_mods_probe.py: no display {os.environ.get("DISPLAY")}')
    n = [ctypes.c_int() for _ in range(5)]
    if not X.XkbQueryExtension(d, *n):
        sys.exit('gtk4_mods_probe.py: no XKB')
    X.XCreateWindow(d, X.XDefaultRootWindow(d), -100, -100, 1, 1, 0, 0, 0, None, 1 << 9,
                    ctypes.byref(Attributes(override_redirect=1)))
    X.XkbSelectEventDetails(d, CORE, STATE, ASKED, ASKED)
    X.XSync(d, 0)
    event, last = (ctypes.c_long * 24)(), None
    with open(out, 'a', encoding='utf-8', buffering=1) as log:
        log.write(json.dumps({'event': 'ready', 't': round(time.monotonic(), 4)}) + '\n')
        while True:
            X.XNextEvent(d, event)
            e = ctypes.cast(event, ctypes.POINTER(State)).contents
            if e.type == n[1].value and e.xkb_type == STATE:
                log.write(json.dumps({'event': 'xkb', 't': round(time.monotonic(), 4), 'state': names(e.mods, MODS),
                                      'group': e.group, 'again': (e.mods, e.group) == last, 'device': e.device,
                                      'sent': bool(e.send_event), 'changed': hex(e.changed), 'key': e.keycode,
                                      'type': e.event_type}) + '\n')
                last = e.mods, e.group


# the X keycodes of every evdev keymap
CODES = {'Shift_L': 50, 'Shift_R': 62, 'Control_L': 37, 'Alt_L': 64, 'Caps_Lock': 66, 'Num_Lock': 77, 'a': 38, 'b': 56,
         'y': 29}


def viewer(asks):
    from Xlib import X, display
    from Xlib.ext import damage, xtest
    from Xlib.protocol import rq

    class UseExtension(rq.ReplyRequest):  # XkbUseExtension
        _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(0), rq.RequestLength(), rq.Card16('major'), rq.Card16('minor'))
        _reply = rq.Struct(rq.ReplyCode(), rq.Card8('supported'), rq.Card16('sequence_number'), rq.ReplyLength(),
                           rq.Pad(24))

    class SelectEvents(rq.Request):  # XkbSelectEvents, with all their details
        _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(1), rq.RequestLength(), rq.Card16('device'),
                             rq.Card16('affect'), rq.Card16('clear'), rq.Card16('all'), rq.Card16('affect_map'),
                             rq.Card16('map'))

    d = display.Display()
    if asks:
        xkb = d.query_extension('XKEYBOARD').major_opcode
        if not UseExtension(display=d.display, opcode=xkb, major=1, minor=0).supported:
            sys.exit('gtk4_mods_probe.py: no XKB')
        s = d.screen()
        s.root.create_window(-100, -100, 1, 1, 0, s.root_depth, override_redirect=1)
        # (of XkbUseCoreKbd: XkbNewKeyboardNotify, XkbMapNotify and XkbStateNotify)
        SelectEvents(display=d.display, opcode=xkb, device=0x100, affect=7, clear=0, all=7, affect_map=0xff, map=0xff)
        d.sync()
    if d.has_extension('DAMAGE'):
        # it watches the screen, so the bridge keeps its session with the desktop
        d.screen().root.damage_create(damage.DamageReportNonEmpty)

    def key(name, down):
        xtest.fake_input(d, X.KeyPress if down else X.KeyRelease, CODES[name])

    print('ready', flush=True)
    for line in sys.stdin:
        words = line.split()
        while words:
            verb = words.pop(0)
            pause = 0.03
            if verb == 'move' or verb == 'press':
                x, y = int(words.pop(0)), int(words.pop(0))
                xtest.fake_input(d, X.MotionNotify, 0, X.CurrentTime, d.screen().root, x, y)
                if verb == 'press':
                    d.sync()
                    time.sleep(0.03)
                    xtest.fake_input(d, X.ButtonPress, 1)
            elif verb == 'release':
                xtest.fake_input(d, X.ButtonRelease, 1)
            elif verb in ('keydown', 'keyup'):
                key(words.pop(0), verb == 'keydown')
            elif verb == 'key':
                name = words.pop(0)
                key(name, True)
                d.sync()
                time.sleep(0.03)
                key(name, False)
            elif verb == 'burst':
                while words and words[0][0] in '+-':
                    w = words.pop(0)
                    key(w[1:], w[0] == '+')
            elif verb == 'sleep':
                pause = int(words.pop(0)) / 1000
            elif verb == 'mark':
                d.sync()
                print('mark', words.pop(0), round(time.monotonic(), 4), flush=True)
                pause = 0
            else:
                sys.exit(f'gtk4_mods_probe.py: viewer: {verb!r}?')
            d.sync()
            time.sleep(pause)


def facts(step, events, drag, dragged):
    """What a step's events say, one entry per kind, each in its own order: an event heard twice shows. Of a drag, the
    last action the source selected and the last the target was offered and takes, with the keyboard's state it has then
    (how often GTK asks on the way depends on the pointer's timing), and how it ended."""
    out = {}

    def add(kind, value):
        out.setdefault(kind, []).append(value)

    for e in events:
        kind = e['event']
        if kind in ('dev', 'silent'):
            v = e['value']
            add(('' if kind == 'dev' else 'silent ') + e['prop'], ','.join(v) if isinstance(v, list) else str(v))
        elif kind == 'modifiers':
            add('modifiers', e['state'])
        elif kind in ('key', 'up'):
            # (with the device's state when a letter came: the state change is heard before the next key)
            own = e['key'].endswith(('_L', '_R', '_Lock'))
            add('keys', f"{'+' if kind == 'key' else '-'}{e['key']}/{e['state']}" + ('' if own else '~' + e['dev']))
        elif kind == 'icon':
            add('caps-icon', 'shown' if e['shown'] else 'hidden')
        elif kind == 'xkb':
            # (the X server's own can say what the client knows from the bridge; the bridge's are to say something new)
            if e['sent'] or not e['again']:
                add('events', e['state'] + (f"/{e['group']}" if e['group'] else ''))
        elif kind == 'motion' and step.endswith('over') and not drag:
            if out.get('motion', [None])[-1] != e['state']:
                add('motion', e['state'])
        elif kind in ('drag-begin', 'drag-action'):
            out['source'] = [e['action']]
        elif kind == 'drag-end':
            add('source', 'end:' + e['action'])
        elif kind == 'drag-cancel':
            add('source', 'cancel:' + e['reason'])
        elif kind in ('drop-enter', 'drop-motion', 'drop-actions', 'drop'):
            out['target'] = [f"{e['offered']}>{e['takes']}/{e['dev']}"]
        elif kind == 'dropped':
            add('target', 'dropped')
    if drag and dragged:
        out.pop('target', None)  # (the drag leaves the source's window over its own target half)
    return {k: ' '.join(v) for k, v in out.items()}


def lag(events):
    """How long after a modifier key's own event its device state was heard, in ms (the worst of the step)."""
    worst = None
    if events and events[0]['event'] == 'xkb':
        return None
    for e in events:
        if e['event'] != 'key' or not e['key'].startswith(('Shift', 'Control', 'Alt')):
            continue
        heard = [d for d in events if d['event'] == 'dev' and abs(d['t'] - e['t']) < 0.15]
        if heard:
            d = min((x['t'] - e['t'] for x in heard), key=abs) * 1000
            worst = d if worst is None or abs(d) > abs(worst) else worst
    return worst


def settled(events):
    """`events` of GNOME's own Xwayland without its doubles. When two keys come to mutter in one dispatch it sends the
    state after both with the first, and the one before the second again with that
    (meta_wayland_keyboard_handle_event: from the seat's keymap, then from the event), and Xwayland makes changes of
    both. They come together, with no key of their own. (R alone: the bridge is to tell each change once.)"""
    out = []

    def change(e):
        if e['event'] == 'xkb':
            return None if e['key'] else ('xkb', e['state'])
        return ('dev', e['value']) if e['event'] == 'dev' and e['prop'] == 'modifier-state' else None

    for e in events:
        now, last = change(e), change(out[-1]) if out else None
        if now and last and now[0] == last[0] and e['t'] - out[-1]['t'] < 0.005:
            before = [x.get('state', x.get('value')) for x in out[:-1]
                      if x['event'] == now[0] and x.get('prop') in (None, 'modifier-state')]
            if before and before[-1] == now[1]:
                out.pop()
                continue
        out.append(e)
    return out


def judged(got, by):
    """The facts of `got` (one dict per client) that a step is judged by."""
    if by is None:
        return got
    if by == 'last':
        return [{k: f[k].split()[-1] for k in ('modifier-state', 'events') if k in f} for f in got]
    return [{k: v for k, v in f.items() if k in by.split('+')} for f in got]


def compare(steps, designed):
    rows, order = {}, []
    designed = dict((d.split('=') + [''])[:2] for d in designed)
    for line in open(steps):
        side, step, *parts = line.split()
        got, late = [], []
        # (the source's log, then the target's)
        drag = len([p for p in parts if not os.path.basename(p).startswith('raw.')]) > 1
        for part in parts:
            path, a, b = part.rsplit(':', 2)
            with open(path, 'rb') as f:
                f.seek(int(a))
                text = f.read(int(b) - int(a)).decode()
            events = [json.loads(x) for x in text.splitlines() if x.endswith('}')]
            if side == 'R':
                events = settled(events)
            who = os.path.basename(path).split('.')[0]
            said = facts(step, events, drag, not got)
            if path.endswith('.W'):
                # (the native window is the same on both sides, and says this only when it is news since the step before)
                said.pop('modifiers', None)
            got.append((who, said))
            if lag(events) is not None:
                late.append(f'{lag(events):.1f}')
        if step not in order:
            order.append(step)
        rows.setdefault(step, {})[side] = (got, late)
    failed = by_design = 0
    for step in order:
        r, b = rows[step].get('R'), rows[step].get('B')
        if r is None or b is None:
            failed += 1
            print(f'FAIL {step} (no {"R" if r is None else "B"})')
            continue
        r_facts, b_facts, by = [f for _, f in r[0]], [f for _, f in b[0]], designed.get(step)
        same = r_facts == b_facts and any(r_facts)
        if not same and by is not None:
            # what differs is by design, and what it is judged by must be the same all the same
            r_facts, b_facts = judged(r_facts, by), judged(b_facts, by)
            verdict = 'DIFFERS-BY-DESIGN' if not by or (r_facts == b_facts and any(r_facts)) else 'FAIL'
        else:
            verdict = 'PASS' if same else 'FAIL'
        failed += verdict == 'FAIL'
        by_design += verdict == 'DIFFERS-BY-DESIGN'
        print(f'{verdict} {step}' + (f' (judged by {by})' if by and not same else ''))
        for side, (got, late) in ((k, rows[step][k]) for k in 'RXB' if k in rows[step]):
            text = '; '.join(f'{who}: ' + (', '.join(f'{k}=[{v}]' for k, v in sorted(f.items())) or 'nothing')
                             for who, f in got)
            print(f'  {side}: {text}' + (f' ## state heard {"/".join(late)} ms from the key' if late else ''))
    print(f'steps: {len(order) - failed - by_design} passed, {failed} failed, {by_design} differ by design')
    return 1 if failed or not order else 0


if __name__ == '__main__':
    if sys.argv[1:2] == ['client'] and len(sys.argv) > 3:
        client(sys.argv[2], sys.argv[3], sys.argv[4] if len(sys.argv) > 4 else None)
    elif sys.argv[1:2] == ['listen'] and len(sys.argv) == 3:
        listen(sys.argv[2])
    elif sys.argv[1:] in (['viewer'], ['viewer', 'asks']):
        viewer(len(sys.argv) == 3)
    elif sys.argv[1:2] == ['compare'] and len(sys.argv) in (3, 4):
        sys.exit(compare(sys.argv[2], sys.argv[3].split(',') if len(sys.argv) == 4 else []))
    else:
        sys.exit(__doc__)
