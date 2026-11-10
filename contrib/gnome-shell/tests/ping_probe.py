#!/usr/bin/env python3
"""ping_probe.py: an X client for run_not_responding.sh (P2: mutter's _NET_WM_PING and the "not responding" dialog).

  ping_probe.py client LOG STOP TITLE [--no-ping] [--override] [--mode FILE] [--cursor GLYPH] [--size WxH]
                                        [--unmapped]
  ping_probe.py watch LOG STOP WID      a second X connection: crossing, focus, releases, keys and motion on WID
  ping_probe.py send close|activate WID TIME    _NET_CLOSE_WINDOW (data[0]) or _NET_ACTIVE_WINDOW (data[1] = TIME,
                                                source 1) to the root; TIME 'fresh' is a server time from a
                                                zero-length property append, 'stale' one an hour before it (1 at least)
  ping_probe.py time                    prints a fresh server time

client maps a 400x300 window (or SIZE) titled TITLE, WM_CLASS pingprobe, filled with grey 0x808080, whose
WM_PROTOCOLS is [WM_DELETE_WINDOW, _NET_WM_PING] (--no-ping: WM_DELETE_WINDOW alone; --override: an
override-redirect window with the same WM_PROTOCOLS) and whose cursor is the cursor font's GLYPH (152, XC_xterm, by
default). It selects KeyPress, ButtonPress, ButtonRelease, PointerMotion, EnterWindow, LeaveWindow, FocusChange,
StructureNotify and PropertyChange, and logs every event, one JSON object per line with "t" =
time.monotonic() (the clock of GLib.get_monotonic_time() and of the X server's timestamps, in seconds). A ping
(WM_PROTOCOLS, data[0] _NET_WM_PING) is answered as GTK does: the same message sent to the root with
SubstructureNotify|SubstructureRedirect. The mode FILE (re-read on each ping) holds 'echo' (or is absent), 'ignore'
(no answer), or 'late' (answer the last ignored ping at once, when the file changes to it, then echo: the pending
ping makes the window alive again, a ping mutter already dropped is a late pong). SIGSTOP stops it like a hung app.
Stops when STOP exists.

For the harness (run_not_responding.sh): the client logs its 'ready' JSON event once the window is mapped and synced
and prints 'ready WIN' in the same breath (with --unmapped it never prints it: a deliberately broken client for the
harness's own readiness wait); the watcher prints 'watch ready WIN' once its selection is made.
Every log is truncated when opened, and its last line is the JSON event 'end'. SPDX-License-Identifier: MIT
"""
import json
import os
import select
import sys
import time

from Xlib import X, display, error, protocol


def emit(log, obj):
    obj['t'] = round(time.monotonic(), 4)
    log.write(json.dumps(obj) + '\n')
    log.flush()


def say(log, text):
    """A harness line: 'ready ...', a note, never JSON (the log's readers skip what is not JSON)"""
    log.write(text + '\n')
    log.flush()


def on_missing_window(err, request):
    # the window went before its watcher selected on it: watch nothing and do not die (a probe's press or focus
    # hand-off that has no listener marks the display as reporting a pointer grab status, and blocks the probe)
    print(f'ping_probe.py: watch: {err}', file=sys.stderr)


def fresh_time():
    # (on a display of its own: this connection's queue stops at any event it is not waiting for, and the compositor
    # writes to the root all the time)
    d = display.Display()
    root = d.screen().root
    root.change_attributes(event_mask=X.PropertyChangeMask)
    atom = d.intern_atom('_PING_PROBE_TIME')
    root.change_property(atom, d.intern_atom('STRING'), 8, b'', mode=X.PropModeAppend)
    d.flush()
    end = time.monotonic() + 10
    while time.monotonic() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type == X.PropertyNotify and e.window.id == root.id and e.atom == atom:
                return e.time
        time.sleep(0.001)
    sys.exit('ping_probe.py: no PropertyNotify from the server within 10 s: it does not answer')


def send(argv):
    what, wid, when = argv[0], int(argv[1], 0), argv[2]
    if when == 'fresh':
        t = fresh_time()
    elif when == 'stale':
        t = max(1, fresh_time() - 3600000)   # an hour older than the server's now (not below 1)
    else:
        t = int(when)
    d = display.Display()
    root = d.screen().root
    if what == 'close':
        name, data = '_NET_CLOSE_WINDOW', [t, 2, 0, 0, 0]
    else:
        name, data = '_NET_ACTIVE_WINDOW', [1, t, 0, 0, 0]
    ev = protocol.event.ClientMessage(window=wid, client_type=d.intern_atom(name), data=(32, data))
    root.send_event(ev, event_mask=X.SubstructureNotifyMask | X.SubstructureRedirectMask)
    d.sync()
    print(t)
    return 0


def mode_of(path):
    try:
        with open(path) as f:
            return f.read().strip() or 'echo'
    except OSError:
        return 'echo'


def client(argv):
    log_path, stop, title = argv[0], argv[1], argv[2]
    opts = argv[3:]
    ping = '--no-ping' not in opts
    override = '--override' in opts
    # (a deliberately broken client, for the harness's readiness wait: it maps and serves its events but never says
    # ready; the harness must fail on its timeout, not hang)
    broken = '--unmapped' in opts
    mode_file = opts[opts.index('--mode') + 1] if '--mode' in opts else ''
    glyph = int(opts[opts.index('--cursor') + 1]) if '--cursor' in opts else 152
    size = opts[opts.index('--size') + 1] if '--size' in opts else '400x300'
    width, height = (int(v) for v in size.split('x'))
    log = open(log_path, 'w')
    d = display.Display()
    s = d.screen()
    root = s.root
    a = {n: d.intern_atom(n) for n in ('WM_PROTOCOLS', 'WM_DELETE_WINDOW', '_NET_WM_PING', '_NET_WM_NAME',
                                       'UTF8_STRING', '_NET_WM_PID')}
    font = d.open_font('cursor')
    cursor = font.create_glyph_cursor(font, glyph, glyph + 1, (0, 0, 0), (65535, 65535, 65535))
    mask = (X.KeyPressMask | X.ButtonPressMask | X.ButtonReleaseMask | X.PointerMotionMask | X.EnterWindowMask |
            X.LeaveWindowMask | X.FocusChangeMask | X.StructureNotifyMask | X.PropertyChangeMask)
    w = root.create_window(200, 150, width, height, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=0x808080, event_mask=mask, cursor=cursor,
                           override_redirect=1 if override else 0)
    w.set_wm_class('pingprobe', 'pingprobe')
    w.set_wm_name(title)
    w.change_property(a['_NET_WM_NAME'], a['UTF8_STRING'], 8, title.encode())
    w.change_property(a['_NET_WM_PID'], d.intern_atom('CARDINAL'), 32, [os.getpid()])
    protocols = [a['WM_DELETE_WINDOW']] + ([a['_NET_WM_PING']] if ping else [])
    w.change_property(a['WM_PROTOCOLS'], d.intern_atom('ATOM'), 32, protocols)
    w.map()
    d.sync()
    emit(log, {'ev': 'ready', 'win': w.id, 'pid': os.getpid(), 'ping': ping, 'override': override})
    last_ignored = None
    names = {}
    if broken:
        say(log, 'unmapped: this client never prints ready (a deliberately broken client)')
    else:
        # (the harness's line, in the same breath as the event: mapped, synced, and about to read its events)
        say(log, f'ready {hex(w.id)}')

    def name(atom):
        if atom not in names:
            try:
                names[atom] = d.get_atom_name(atom)
            except error.XError:
                names[atom] = str(atom)
        return names[atom]

    def pong(data):
        ev = protocol.event.ClientMessage(window=root, client_type=a['WM_PROTOCOLS'], data=(32, data))
        root.send_event(ev, event_mask=X.SubstructureNotifyMask | X.SubstructureRedirectMask)
        d.flush()

    fd = d.fileno()
    mode, stamp = 'echo', None
    while not os.path.exists(stop):
        if not d.pending_events():
            select.select([fd], [], [], 0.01)
        if mode_file:
            try:
                st = os.stat(mode_file).st_mtime_ns
            except OSError:
                st = None
            if st != stamp:
                stamp, mode = st, mode_of(mode_file)
                emit(log, {'ev': 'mode', 'mode': mode})
                if mode == 'late' and last_ignored is not None:
                    pong(last_ignored)
                    emit(log, {'ev': 'late-pong', 'serial': last_ignored[1]})
                    last_ignored = None
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ClientMessage:
                fmt, data = e.data
                data = list(data)
                kind = name(e.client_type)
                if e.client_type == a['WM_PROTOCOLS'] and data and data[0] == a['_NET_WM_PING']:
                    answered = mode != 'ignore'
                    if answered:
                        pong(data)
                    else:
                        last_ignored = data
                    emit(log, {'ev': 'ping', 'serial': data[1], 'data': data, 'format': fmt,
                               'window': e.window.id, 'answered': answered})
                elif e.client_type == a['WM_PROTOCOLS'] and data and data[0] == a['WM_DELETE_WINDOW']:
                    emit(log, {'ev': 'delete', 'time': data[1], 'data': data})
                else:
                    emit(log, {'ev': 'message', 'type': kind, 'data': data})
            elif e.type == X.MotionNotify:
                emit(log, {'ev': 'motion', 'time': e.time, 'x': e.event_x, 'y': e.event_y})
            elif e.type in (X.ButtonPress, X.ButtonRelease):
                emit(log, {'ev': 'press' if e.type == X.ButtonPress else 'release', 'button': e.detail,
                           'time': e.time, 'x': e.event_x, 'y': e.event_y})
            elif e.type in (X.KeyPress, X.KeyRelease):
                emit(log, {'ev': 'key', 'code': e.detail, 'time': e.time})
            elif e.type in (X.EnterNotify, X.LeaveNotify):
                emit(log, {'ev': 'enter' if e.type == X.EnterNotify else 'leave', 'time': e.time,
                           'mode': e.mode, 'detail': e.detail})
            elif e.type in (X.FocusIn, X.FocusOut):
                emit(log, {'ev': 'focusin' if e.type == X.FocusIn else 'focusout', 'mode': e.mode,
                           'detail': e.detail})
            elif e.type == X.ConfigureNotify:
                emit(log, {'ev': 'configure', 'x': e.x, 'y': e.y, 'w': e.width, 'h': e.height})
            elif e.type == X.DestroyNotify:
                emit(log, {'ev': 'destroyed'})
    emit(log, {'ev': 'end'})
    return 0


def watch(argv):
    log_path, stop, wid = argv[0], argv[1], int(argv[2], 0)
    log = open(log_path, 'w')
    d = display.Display()
    w = d.create_resource_object('window', wid)
    # (ButtonPress is the probe's: only one client may select it on a window)
    w.change_attributes(event_mask=X.EnterWindowMask | X.LeaveWindowMask | X.FocusChangeMask | X.ButtonReleaseMask |
                        X.KeyPressMask | X.PointerMotionMask | X.StructureNotifyMask, onerror=on_missing_window)
    d.sync()
    emit(log, {'ev': 'watching', 'win': wid, 'pid': os.getpid()})
    say(log, f'watch ready {hex(wid)}')
    fd = d.fileno()
    while not os.path.exists(stop):
        if not d.pending_events():
            select.select([fd], [], [], 0.01)
        while d.pending_events():
            e = d.next_event()
            if e.type in (X.EnterNotify, X.LeaveNotify):
                emit(log, {'ev': 'enter' if e.type == X.EnterNotify else 'leave', 'time': e.time,
                           'mode': e.mode, 'detail': e.detail})
            elif e.type in (X.FocusIn, X.FocusOut):
                emit(log, {'ev': 'focusin' if e.type == X.FocusIn else 'focusout', 'mode': e.mode,
                           'detail': e.detail})
            elif e.type == X.ButtonRelease:
                emit(log, {'ev': 'release', 'button': e.detail, 'time': e.time})
            elif e.type == X.KeyPress:
                emit(log, {'ev': 'key', 'code': e.detail, 'time': e.time})
            elif e.type == X.MotionNotify:
                emit(log, {'ev': 'motion', 'time': e.time})
            elif e.type == X.DestroyNotify:
                emit(log, {'ev': 'destroyed'})
    emit(log, {'ev': 'end'})
    return 0


def main():
    verb, rest = sys.argv[1], sys.argv[2:]
    if verb == 'client':
        return client(rest)
    if verb == 'watch':
        return watch(rest)
    if verb == 'send':
        return send(rest)
    if verb == 'time':
        print(fresh_time())
        return 0
    sys.exit('ping_probe.py: unknown verb ' + verb)


if __name__ == '__main__':
    sys.exit(main())
