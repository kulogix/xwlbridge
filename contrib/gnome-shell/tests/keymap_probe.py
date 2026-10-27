#!/usr/bin/env python3
# Helpers for run_reverse_keymap.sh (non-US layouts in shown windows). SPDX-License-Identifier: MIT
#
#   keymap_probe.py inject FIFO READY   a person at the desktop: a RemoteDesktop session of its own (keyboard
#                                       only), so the compositor's seat has a keyboard and sends keys through its
#                                       keymap to the focused surface, as a real keyboard's. Creates READY once
#                                       started, then runs the lines written to FIFO:
#                                         key CODE[+CODE...]  press CODEs in order, release them in reverse
#                                                             (evdev codes: 100+16 is AltGr+Q)
#                                         sleep SECS | mark FILE (creates FILE once every key before it is sent)
#                                         restart (a new session: the seat's keyboard goes and comes back) | quit
#   keymap_probe.py gtk TITLE OUT       a GTK 3 window with one entry; OUT holds the entry's text (rewritten on
#                                       every change), so a test reads what a toolkit made of the keys, and
#                                       OUT.locks GTK's own Caps/Num Lock state (GdkKeymap, from the X server's
#                                       XkbStateNotify), as "caps=0|1 num=0|1", rewritten on every change;
#                                       OUT.keys a line per key press as GDK made it: "keycode group state
#                                       keyval groups" (groups: how many layouts GDK's keymap has for the key);
#                                       and OUT.sig a line per copy-clipboard, paste-clipboard or cut-clipboard
#                                       signal of the entry (GTK's own Ctrl+C, Ctrl+V and Ctrl+X bindings,
#                                       matched through GTK's key hash like any shortcut).
#   keymap_probe.py leds OUT            an X client with one top-level window that is never mapped (so the bridge
#                                       adopts it, as any client with a window, and shows nothing): OUT holds
#                                       what its core keyboard says, rewritten on every change, as
#                                       "cp=ID caps=0|1 num=0|1 leds=MASK locked=MODS group=N" (cp: its
#                                       ClientPointer; caps/num: the named indicators, the keyboard's LEDs;
#                                       locked/group: XkbGetState).
#   keymap_probe.py compare R B         compares two displays' lock-state points (lines "LABEL: " + a leds line,
#                                       run_reverse_keymap.sh's snap_x.R/B) and prints three verdicts: "state
#                                       same|different" (locked modifiers and group at every point), "leds-follow
#                                       yes|no" (B's Caps/Num Lock LEDs say what its locked Lock/Mod2 say), and
#                                       "leds same|different" over the points where R's LEDs say what R's locked
#                                       modifiers say, then "stale:" and the points where they don't.
#   keymap_probe.py xev FILE            xev's KeyPress events in FILE, one per line as
#                                       "state keycode keysym name lookup", lookup being what XmbLookupString
#                                       gave (or "-" for nothing, a dead key's press).
#   keymap_probe.py proxy FIFO READY    on $DISPLAY (the bridge's, with -reverseinput): types as the desktop-side
#                                       proxy (tools/x11-a11y-proxy) does. It makes the bridge's reverse master its
#                                       own ClientPointer and, at its CreateNotify, every new top-level's client's
#                                       too; creates READY, then runs the lines written to FIFO:
#                                         focus TITLE         XISetFocus on the reverse keyboard for that window
#                                         key CODE[+CODE...]  XTest through the reverse master: evdev CODE + 8,
#                                                             pressed in order, released in reverse
#                                         sleep SECS | mark FILE | quit
#   keymap_probe.py keysym FILE KEY     the first keysym of key <KEY> (e.g. AB01) in an xkbcomp dump FILE.
import os
import re
import sys
import time


def inject(fifo, ready):
    import dbus
    bus = dbus.SessionBus()
    rd_name = 'org.gnome.Mutter.RemoteDesktop'

    def start():
        path = bus.get_object(rd_name, '/org/gnome/Mutter/RemoteDesktop').CreateSession(dbus_interface=rd_name)
        session = dbus.Interface(bus.get_object(rd_name, path), rd_name + '.Session')
        session.Start()
        return session

    session = start()
    time.sleep(0.3)
    open(ready, 'w').close()
    with open(fifo) as f:
        for line in f:
            words = line.split()
            if not words:
                continue
            if words[0] == 'key':
                codes = [int(c) for c in words[1].split('+')]
                for c in codes:
                    session.NotifyKeyboardKeycode(dbus.UInt32(c), True)
                    time.sleep(0.03)
                for c in reversed(codes):
                    session.NotifyKeyboardKeycode(dbus.UInt32(c), False)
                    time.sleep(0.03)
                time.sleep(0.05)
            elif words[0] == 'sleep':
                time.sleep(float(words[1]))
            elif words[0] == 'mark':
                open(words[1], 'w').close()
            elif words[0] == 'restart':
                session.Stop()
                time.sleep(1.0)
                session = start()
                time.sleep(0.3)
            elif words[0] == 'quit':
                break
    session.Stop()


def write(path, text):
    tmp = path + '.tmp'
    with open(tmp, 'w') as f:
        f.write(text)
    os.replace(tmp, path)


def gtk(title, out):
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    from gi.repository import Gdk, GLib, Gtk

    w = Gtk.Window(title=title)
    w.set_default_size(320, 80)
    e = Gtk.Entry()
    e.connect('changed', lambda entry: write(out, entry.get_text()))

    def signal(name):
        def log(*_):
            with open(out + '.sig', 'a') as f:
                f.write(name + '\n')
        return log
    for name in ('copy-clipboard', 'paste-clipboard', 'cut-clipboard'):
        e.connect(name, signal(name))
    w.add(e)
    w.connect('destroy', Gtk.main_quit)
    w.show_all()
    write(out, e.get_text())
    keymap = Gdk.Keymap.get_for_display(w.get_display())

    def locks(*_):
        write(out + '.locks', f'caps={int(keymap.get_caps_lock_state())} num={int(keymap.get_num_lock_state())}')
        return False
    keymap.connect('state-changed', locks)
    def key(_, ev):
        _, keys, _ = keymap.get_entries_for_keycode(ev.hardware_keycode)
        groups = max((k.group for k in keys), default=-1) + 1
        with open(out + '.keys', 'a') as f:
            f.write(f'{ev.hardware_keycode} {ev.group} {int(ev.state):#x} {Gdk.keyval_name(ev.keyval)} {groups}\n')
        # and the lock state after each key (GTK reads the state it has then)
        GLib.idle_add(locks)
        return False
    w.connect('key-press-event', key)
    locks()
    Gtk.main()


def proxy(fifo, ready):
    import select
    from Xlib import X, display as xdisplay
    from Xlib.ext import xinput, xtest
    from Xlib.protocol import rq

    class SetClientPointer(rq.Request):
        _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(44), rq.RequestLength(),
                             rq.Card32('window'), rq.Card16('deviceid'), rq.Pad(2))

    class SetFocus(rq.Request):
        _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(49), rq.RequestLength(),
                             rq.Card32('focus'), rq.Card32('time'), rq.Card16('deviceid'), rq.Pad(2))

    d = xdisplay.Display()
    xi = d.display.get_extension_major('XInputExtension')
    xinput.XIQueryVersion(display=d.display, opcode=xi, major_version=2, minor_version=2)
    devs = {(i.name.decode() if isinstance(i.name, bytes) else i.name): i.deviceid
            for i in d.xinput_query_device(xinput.AllDevices).devices}
    ptr, kbd = devs['xwlbridge-reverse pointer'], devs['xwlbridge-reverse keyboard']
    root = d.screen().root
    root.change_attributes(event_mask=X.SubstructureNotifyMask)
    SetClientPointer(display=d.display, opcode=xi, window=0, deviceid=ptr)
    d.sync()
    print(f'proxy: reverse pointer {ptr}, keyboard {kbd}', flush=True)

    def title(w):
        for prop in (d.intern_atom('_NET_WM_NAME'), d.intern_atom('WM_NAME')):
            try:
                v = w.get_full_property(prop, X.AnyPropertyType)
            except Exception:
                v = None
            if v and v.value:
                return v.value.decode() if isinstance(v.value, bytes) else str(v.value)
        return ''

    def find(name, w=None):
        w = w or root
        for c in w.query_tree().children:
            if title(c) == name:
                return c
            hit = find(name, c)
            if hit:
                return hit
        return None

    def events():
        while d.pending_events():
            ev = d.next_event()
            # as the proxy: a new top-level's client gets the reverse master as its ClientPointer before it maps
            if ev.type == X.CreateNotify and ev.parent.id == root.id and not ev.override:
                SetClientPointer(display=d.display, opcode=xi, window=ev.window.id, deviceid=ptr)
                d.flush()
                print(f'proxy: adopted the client of {ev.window.id:#x}', flush=True)

    open(ready, 'w').close()
    with open(fifo) as f:
        buf = ''
        while True:
            r, _, _ = select.select([d.fileno(), f], [], [], 0.2)
            events()
            if f not in r:
                continue
            chunk = os.read(f.fileno(), 4096).decode()
            if not chunk:
                break
            buf += chunk
            while '\n' in buf:
                line, buf = buf.split('\n', 1)
                words = line.split()
                if not words:
                    continue
                if words[0] == 'focus':
                    w = find(' '.join(words[1:]))
                    if w is None:
                        print(f'proxy: no window {words[1:]}', flush=True)
                        continue
                    SetFocus(display=d.display, opcode=xi, focus=w.id, time=X.CurrentTime, deviceid=kbd)
                    d.sync()
                    print(f'proxy: focused {w.id:#x}', flush=True)
                elif words[0] == 'key':
                    codes = [int(c) + 8 for c in words[1].split('+')]
                    for c in codes:
                        xtest.fake_input(d, X.KeyPress, c)
                        d.sync()
                        time.sleep(0.03)
                    for c in reversed(codes):
                        xtest.fake_input(d, X.KeyRelease, c)
                        d.sync()
                        time.sleep(0.03)
                    time.sleep(0.05)
                elif words[0] == 'sleep':
                    time.sleep(float(words[1]))
                elif words[0] == 'mark':
                    open(words[1], 'w').close()
                elif words[0] == 'quit':
                    return
                events()


def keysym(path, key):
    text = open(path, encoding='utf-8', errors='replace').read()
    m = re.search(r'key <' + re.escape(key) + r'>\s*\{(.*?)\};', text, re.S)
    # its first group's list: symbols[Group1]= [...], or the bare [...] of a key with one group (not type[...])
    syms = m and (re.search(r'symbols\[Group1\]\s*=\s*\[\s*([^],\s]+)', m.group(1))
                  or re.search(r'(?<![A-Za-z_])\[\s*([^],\s]+)', m.group(1)))
    print(syms.group(1) if syms else '-')


def leds(out):
    import ctypes as C

    class XkbState(C.Structure):
        _fields_ = [('group', C.c_ubyte), ('locked_group', C.c_ubyte), ('base_group', C.c_ushort),
                    ('latched_group', C.c_ushort), ('mods', C.c_ubyte), ('base_mods', C.c_ubyte),
                    ('latched_mods', C.c_ubyte), ('locked_mods', C.c_ubyte), ('compat_state', C.c_ubyte),
                    ('grab_mods', C.c_ubyte), ('compat_grab_mods', C.c_ubyte), ('lookup_mods', C.c_ubyte),
                    ('compat_lookup_mods', C.c_ubyte), ('ptr_buttons', C.c_ushort)]
    x = C.CDLL('libX11.so.6')
    xi = C.CDLL('libXi.so.6')
    x.XOpenDisplay.restype = C.c_void_p
    x.XOpenDisplay.argtypes = [C.c_char_p]
    x.XDefaultRootWindow.restype = C.c_ulong
    x.XDefaultRootWindow.argtypes = [C.c_void_p]
    x.XCreateSimpleWindow.restype = C.c_ulong
    x.XCreateSimpleWindow.argtypes = [C.c_void_p, C.c_ulong, C.c_int, C.c_int, C.c_uint, C.c_uint, C.c_uint,
                                      C.c_ulong, C.c_ulong]
    x.XInternAtom.restype = C.c_ulong
    x.XInternAtom.argtypes = [C.c_void_p, C.c_char_p, C.c_int]
    x.XFlush.argtypes = [C.c_void_p]
    x.XkbGetState.argtypes = [C.c_void_p, C.c_uint, C.POINTER(XkbState)]
    x.XkbGetIndicatorState.argtypes = [C.c_void_p, C.c_uint, C.POINTER(C.c_uint)]
    x.XkbGetNamedIndicator.argtypes = [C.c_void_p, C.c_ulong, C.POINTER(C.c_int), C.POINTER(C.c_int), C.c_void_p,
                                       C.POINTER(C.c_int)]
    xi.XIQueryVersion.argtypes = [C.c_void_p, C.POINTER(C.c_int), C.POINTER(C.c_int)]
    xi.XIGetClientPointer.argtypes = [C.c_void_p, C.c_ulong, C.POINTER(C.c_int)]
    dpy = x.XOpenDisplay(None)
    if not dpy:
        sys.exit('keymap_probe leds: no X display')
    major, minor = C.c_int(2), C.c_int(2)
    xi.XIQueryVersion(dpy, C.byref(major), C.byref(minor))
    x.XCreateSimpleWindow(dpy, x.XDefaultRootWindow(dpy), 0, 0, 10, 10, 0, 0, 0)
    x.XFlush(dpy)
    names = [(n, x.XInternAtom(dpy, n.encode(), 0)) for n in ('Caps Lock', 'Num Lock')]
    XKB_USE_CORE_KBD = 0x100
    last = None
    while True:
        cp, st, mask = C.c_int(0), XkbState(), C.c_uint(0)
        xi.XIGetClientPointer(dpy, 0, C.byref(cp))
        x.XkbGetState(dpy, XKB_USE_CORE_KBD, C.byref(st))
        x.XkbGetIndicatorState(dpy, XKB_USE_CORE_KBD, C.byref(mask))
        on = []
        for _, atom in names:
            ndx, state = C.c_int(-1), C.c_int(0)
            x.XkbGetNamedIndicator(dpy, atom, C.byref(ndx), C.byref(state), None, None)
            on.append(int(bool(state.value)) if ndx.value >= 0 else '?')
        now = (f'cp={cp.value} caps={on[0]} num={on[1]} leds={mask.value:#x} locked={st.locked_mods:#x} '
               f'group={st.locked_group}')
        if now != last:
            write(out, now)
            last = now
        time.sleep(0.02)


PRESS = re.compile(r'KeyPress event.*?state (0x[0-9a-f]+), keycode (\d+) \(keysym (0x[0-9a-f]+), ([^)]*)\)'
                   r'.*?XmbLookupString gives (\d+) bytes: (?:\([0-9a-f ]*\) "(.*?)")?\n', re.S)


def xev(path):
    with open(path, encoding='utf-8', errors='replace') as f:
        text = f.read()
    for state, keycode, keysym, name, n, s in PRESS.findall(text):
        print(state, keycode, keysym, name, s if int(n) else '-')


def points(path):
    out = []
    with open(path, encoding='utf-8') as f:
        for line in f:
            label, _, rest = line.rstrip('\n').rpartition(': ')
            fields = dict(w.split('=', 1) for w in rest.split() if '=' in w)
            out.append((label, fields))
    return out


def compare(r_path, b_path):
    r, b = points(r_path), points(b_path)
    key = lambda p: [(label, f.get('locked'), f.get('group')) for label, f in p]
    print('state', 'same' if key(r) == key(b) else 'different')

    def follow(f):
        locked = int(f.get('locked', '0'), 16)
        return f.get('caps') == str(int(bool(locked & 0x02))) and f.get('num') == str(int(bool(locked & 0x10)))
    print('leds-follow', 'yes' if b and all(follow(f) for _, f in b) else 'no')
    current = [i for i, (_, f) in enumerate(r) if follow(f)]
    same = len(r) == len(b) and all((r[i][1].get('caps'), r[i][1].get('num')) ==
                                    (b[i][1].get('caps'), b[i][1].get('num')) for i in current)
    print('leds', 'same' if same else 'different')
    print('stale:', '; '.join(label for i, (label, _) in enumerate(r) if i not in current) or '-')


if __name__ == '__main__':
    cmd = sys.argv[1]
    if cmd == 'inject':
        inject(sys.argv[2], sys.argv[3])
    elif cmd == 'gtk':
        gtk(sys.argv[2], sys.argv[3])
    elif cmd == 'xev':
        xev(sys.argv[2])
    elif cmd == 'proxy':
        proxy(sys.argv[2], sys.argv[3])
    elif cmd == 'keysym':
        keysym(sys.argv[2], sys.argv[3])
    elif cmd == 'leds':
        leds(sys.argv[2])
    elif cmd == 'compare':
        compare(sys.argv[2], sys.argv[3])
    else:
        sys.exit(f'keymap_probe: unknown command {cmd!r}')
