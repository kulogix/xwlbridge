#!/usr/bin/env python3
# V16 (UX-08): the session counter, the viewer and the read for run_coldconnect.sh. SPDX-License-Identifier: MIT
#
#   coldconnect.py count --out DIR --apps N --viewer TEXT --reader TEXT   reads DIR's two dbus-monitor logs (the session
#       bus's and the system bus's) and prints the sessions started in each phase (cold: the N app starts and stops;
#       viewer: the viewer and the reader that connect after them), with the times to their first pictures; writes
#       DIR/result.json. TEXT is what the two commands below print, or why one was left out ("skipped ..."). Exit: 0
#       when the cold phase started no session and each that was not left out got a picture, 1 otherwise.
#   coldconnect.py viewer --seconds S           a VNC viewer on Xvnc's private socket (RFB 3.8, no authentication, raw
#       rectangles, 32-bit pixels). Prints JSON: the screen's size, the time to ServerInit, to the first update and to
#       the first with a pixel that is not black (first_paint_s; -1: none), and the number of updates.
#   coldconnect.py viewer-x11 --display :N --seconds S   what a screen reader on the engine display does (a
#       full-screen GetImage of the root every 50 ms, Xlib): prints JSON with the first non-black read and its time.
#   coldconnect.py loop --display :N --mode windows|plain   what a program that only connects does to the desktop
#       (xdpyinfo every second, as xclip in a script's loop), for a bridge started with -warm 2 -linger 2: with
#       -showwindows (windows: a connection starts nothing) or without (plain: it starts the session, until the bridge
#       knows the program as one that never reads). Prints a line for each check; exit 1 when one failed.
#
# A session is counted as the CreateSession method call each of mutter's session services gets on the bus it lives on:
# org.gnome.Mutter.ScreenCast's session is also linked to a RemoteDesktop one, which is what gnome-shell shows its
# sharing indicator for, so both are counted (and both are reported apart).
import json
import os
import re
import socket
import struct
import sys
import time
from inspect import signature


def parse_monitor(path):
    """(sender, path, interface, timestamp) of every CreateSession call in a dbus-monitor log.

    A call's line has its sender itself (`sender=:1.29 -> destination=...`); the lines after it (the options array)
    do not matter, and the log's signals (the session services' PropertiesChanged, our own calls) match nothing."""
    out = []
    try:
        with open(path, errors='replace') as f:
            lines = f.read().splitlines()
    except FileNotFoundError:
        return out
    pat = re.compile(r'method call time=([0-9.]+) sender=:([0-9.]+) -> .*path=(/[^ ;]*); '
                     r'interface=(org\.gnome\.Mutter\.[A-Za-z]+); member=CreateSession')
    for line in lines:
        m = pat.search(line)
        if m:
            out.append((':' + m.group(2), m.group(3), m.group(4), float(m.group(1))))
    return out


def count(args):
    out = args['out']
    try:
        mark_x_connections()
    except Exception:
        pass
    marks = {}
    for name in ('cold', 'viewer'):
        marks[name] = float(open(os.path.join(out, name + '.mark')).read().strip() or 0)
    # both clocks: the monitors' times are epoch seconds with microseconds (the D-Bus arrival), the harness's marks are
    # print-time `date +%s.%N`; APP_SKEW, if given, is the correction found once per host (`monitor - print` at a known
    # event)
    app_skew = float(args.get('app_skew') or 0)
    sessions = {bus: [] for bus in ('session-bus', 'system-bus')}
    for bus in sessions:
        for sender, path, iface, t in parse_monitor(os.path.join(out, bus + '.mon')):
            # dbus-monitor prints no bus name for a method call's direction, only the interface; the bus is the log's
            sessions[bus].append({'sender': sender, 'path': path, 'time': t})

    def in_phase(t):
        t -= app_skew
        if marks['cold'] <= t < marks['viewer']:
            return 'cold'
        if t >= marks['viewer']:
            return 'viewer'
        return 'before'

    # a linked session appears on both buses under the same sender: count the ScreenCast one, and the RemoteDesktop
    # ones that come without it (an RD-only session would still be the indicator's)
    sc_by_sender = {}
    for s in sessions['session-bus']:
        sc_by_sender.setdefault(s['sender'], []).append(s)
    rd = []
    for s in sessions['system-bus']:
        if any(abs(s['time'] - c['time']) < 1.0 for c in sc_by_sender.get(s['sender'], [])):
            continue
        rd.append(s)
    alls = [(s, 'screencast') for s in sessions['session-bus']] + [(s, 'remote-desktop') for s in rd]
    res = {'cold': 0, 'viewer': 0, 'before': 0, 'by_kind': {'screencast': 0, 'remote-desktop': 0},
           'by_sender': {}, 'starts': []}
    for s, kind in alls:
        ph = in_phase(s['time'])
        res[ph] += 1
        res['by_kind'][kind] += 1
        res['by_sender'][s['sender']] = res['by_sender'].get(s['sender'], 0) + 1
        res['starts'].append({'phase': ph, 'kind': kind, 'sender': s['sender'], 'time': s['time']})
    clients = {}
    for who in ('viewer', 'reader'):
        try:
            clients[who] = json.loads(args[who])
        except ValueError:  # why it was left out, or nothing: it died
            clients[who] = args[who] or 'printed nothing'
        res[who + '_result'] = clients[who]
    res['bridge_log'] = readers(os.path.join(out, 'bridge.log'))
    with open(os.path.join(out, 'result.json'), 'w') as f:
        json.dump(res, f, indent=1)
    apps = int(args['apps'])
    print(f'cold: {apps} X app starts -> {res["cold"]} capture session(s) '
          f'(all before them: {res["before"]}; ScreenCast {res["by_kind"]["screencast"]}, '
          f'RemoteDesktop {res["by_kind"]["remote-desktop"]})')
    ok = res['cold'] == 0
    if res['bridge_log']:
        bl = res['bridge_log']
        print(f'bridge log: {bl["sessions"]} session(s) started in the whole run, {bl["live"]} came live, '
              f'{bl["kept_connections"]} connection(s) served by a kept one')
    for who, got in clients.items():
        if isinstance(got, dict) and got.get('first_paint_s', -1) >= 0:
            detail = ', '.join(f'{k} {v}' for k, v in got.items() if k != 'first_paint_s')
            print(f'{who}: first picture after {got["first_paint_s"] * 1000:.0f} ms ({detail})')
        elif isinstance(got, str) and got.startswith('skipped'):
            print(f'{who}: {got}')
        else:
            ok = False
            print(f'{who}: FAILED, no picture ({got})')
    print(f'sessions while they watched: {res["viewer"]}')
    if not ok:
        for st in res['starts']:
            print(f'  session {st["phase"]}: {st["kind"]} from {st["sender"]}')
    return 0 if ok else 1


def rfb_byte(sock):
    b = sock.recv(1)
    if not b:
        raise EOFError('connection closed')
    return b[0]


def rfb_exact(sock, n):
    buf = b''
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError('connection closed')
        buf += chunk
    return buf


def rfb_sock():
    """Xvnc's private listener, under our XDG_RUNTIME_DIR (the bridge's private directory)."""
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        for root, _dirs, files in os.walk(os.environ['XDG_RUNTIME_DIR']):
            if 'rfb.sock' in files:
                try:
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.connect(os.path.join(root, 'rfb.sock'))
                    return s, time.monotonic()
                except OSError:
                    pass
        time.sleep(0.05)
    return None, time.monotonic()


def rfb_handshake(sock):
    """Version, security type None, ClientInit (shared), ServerInit; returns the screen's size."""
    version = rfb_exact(sock, 12)
    if not version.startswith(b'RFB '):
        raise EOFError(f'not an RFB server: {version!r}')
    sock.sendall(b'RFB 003.008\n')
    types = rfb_exact(sock, rfb_byte(sock))
    if 1 not in types:
        raise EOFError(f'no security type None among {list(types)}')
    sock.sendall(b'\x01')
    result = struct.unpack('>I', rfb_exact(sock, 4))[0]
    if result != 0:
        raise EOFError(f'security result {result}')
    sock.sendall(b'\x01')
    w, h = struct.unpack('>HH', rfb_exact(sock, 4))
    rfb_exact(sock, 16)  # (its pixel format: the viewer sets its own)
    rfb_exact(sock, struct.unpack('>I', rfb_exact(sock, 4))[0])  # the desktop's name
    return w, h


def viewer(args):
    sock, t0 = rfb_sock()
    out = {'first_paint_s': -1, 'updates': 0}
    if sock is None:
        out['error'] = 'no rfb.sock under ' + str(os.environ.get('XDG_RUNTIME_DIR'))
        print(json.dumps(out))
        return 1
    try:
        sock.settimeout(10)
        w, h = rfb_handshake(sock)
        out.update(screen=[w, h], init_s=round(time.monotonic() - t0, 3))
        # SetPixelFormat: 32 bits, depth 24, blue in the first byte; SetEncodings: Raw alone
        sock.sendall(struct.pack('>B3xBBBBHHHBBB3x', 0, 32, 24, 0, 1, 255, 255, 255, 16, 8, 0))
        sock.sendall(struct.pack('>BxHi', 2, 1, 0))
        t_ask = time.monotonic()
        end = t_ask + float(args.get('seconds', 6))
        sock.sendall(struct.pack('>BBHHHH', 3, 0, 0, 0, w, h))
        while time.monotonic() < end:
            sock.settimeout(max(0.01, end - time.monotonic()))
            try:
                kind = rfb_byte(sock)
            except socket.timeout:  # nothing more changed
                break
            sock.settimeout(10)
            if kind == 3:  # ServerCutText
                rfb_exact(sock, 3)
                rfb_exact(sock, struct.unpack('>I', rfb_exact(sock, 4))[0])
                continue
            if kind == 2:  # Bell
                continue
            if kind != 0:
                raise EOFError(f'server message {kind}')
            rfb_exact(sock, 1)
            picture = False
            for _ in range(struct.unpack('>H', rfb_exact(sock, 2))[0]):
                _x, _y, rw, rh, enc = struct.unpack('>HHHHi', rfb_exact(sock, 12))
                if enc != 0:
                    raise EOFError(f'encoding {enc} (Raw only)')
                picture = lit(rfb_exact(sock, rw * rh * 4)) or picture
            now = round(time.monotonic() - t_ask, 3)
            out['updates'] += 1
            out.setdefault('first_update_s', now)
            if picture and out['first_paint_s'] < 0:
                out['first_paint_s'] = now
            sock.sendall(struct.pack('>BBHHHH', 3, 1, 0, 0, w, h))
        sock.close()
    except (EOFError, OSError) as e:
        out['error'] = repr(e)
    print(json.dumps(out))
    return 0 if out['first_paint_s'] >= 0 else 1


def lit(pixels):
    """Whether raw 32-bit pixels, the unused byte last, have one that is not black."""
    return any(any(pixels[c::4]) for c in range(3))


class _WithEnv:
    """An old python-xlib's Display (no `env` argument): DISPLAY set for its creation and put back after it."""

    def __init__(self, env, cls):
        self.saved = os.environ.get('DISPLAY')
        self.saved_wayland = os.environ.pop('WAYLAND_DISPLAY', None)
        os.environ['DISPLAY'] = env['DISPLAY']
        try:
            self.d = cls()
        finally:
            if self.saved is not None:
                os.environ['DISPLAY'] = self.saved
            if self.saved_wayland is not None:
                os.environ['WAYLAND_DISPLAY'] = self.saved_wayland

    def screen(self):
        return self.d.screen()

    def close(self):
        self.d.close()
        if self.saved is None:
            os.environ.pop('DISPLAY', None)
        else:
            os.environ['DISPLAY'] = self.saved


def open_recording(env, args_display):
    """The reader's ONE X connection, opened before `env`'s DISPLAY is looked at (`-display` it).

    The run's bridge keeps its own X connections, from the start: any connection the reader opened besides it would be
    its own, and with -coldconnect none (the default now under -showwindows) a connection starts nothing because it has
    nobody to serve: the first connection, the reader, is what must start the capture."""
    from Xlib import X, display
    if 'env' in signature(display.Display).parameters:
        d = display.Display(args_display, env=env)
    else:
        d = _WithEnv(env, display.Display)
    d.screen().root.get_geometry()
    return d


def viewer_x11(args):
    """A screen reader on the engine display: a whole-screen GetImage of the root every 50 ms, until one has a pixel
    that is not black (the X screen is black while nothing is captured). JSON: the reads, the time of that one."""
    try:
        mark_x_connections()
    except Exception:
        pass
    env = {k: v for k, v in os.environ.items() if k != 'WAYLAND_DISPLAY'}
    env['DISPLAY'] = args['display']
    # a display that is not the one the run's bridge runs on (over stdout: the X protocol's noise would be in the JSON)
    real = sys.stdout
    sys.stdout = sys.stderr

    t0 = time.monotonic()
    first = None
    reads = 0
    error = None
    try:
        d = open_recording(env, args['display'])
        from Xlib import X
    except Exception as e:  # a display that is not there yet
        sys.stdout = real
        print(json.dumps({'reads': 0, 'first_paint_s': -1, 'error': repr(e)}))
        return 1
    end = t0 + float(args.get('seconds', 6))
    try:
        root = d.screen().root
        geo = root.get_geometry()
        while time.monotonic() < end:
            image = root.get_image(0, 0, geo.width, geo.height, X.ZPixmap, 0xffffffff)
            reads += 1
            if lit(image.data):
                first = time.monotonic() - t0
                break
            time.sleep(0.05)
    except Exception as e:
        error = repr(e)
    finally:
        d.close()
    out = {'reads': reads, 'first_paint_s': round(first, 3) if first is not None else -1}
    if error:
        out['error'] = error
    sys.stdout = real
    print(json.dumps(out))
    return 0 if first is not None else 1


def readers(bridge_log):
    """What the connections cost the capture, from the run's bridge log: sessions it started, how many came live, and
    how many it kept for a connection (the phase windows are in `result.json`; every session there is in the log)."""
    try:
        with open(bridge_log, errors='replace') as f:
            log = f.read()
    except FileNotFoundError:
        return None
    return {'sessions': log.count('gnome: remote desktop session started'),
            'live': log.count('capture live '),
            'kept_connections': log.count('while capture ran; keeping it')}


class Desktop:
    """What the desktop shows of the bridge: a running capture session (GNOME's sharing indicator) and its monitors'
    power save mode (0 on, 3 off)."""

    def __init__(self):
        from gi.repository import Gio, GLib
        self.bus, self.glib = Gio.bus_get_sync(Gio.BusType.SESSION, None), GLib

    def _call(self, name, path, iface, method, args):
        return self.bus.call_sync(name, path, iface, method, args, None, 0, 5000, None)

    def shared(self):
        try:
            xml = self._call('org.gnome.Mutter.ScreenCast', '/org/gnome/Mutter/ScreenCast/Session',
                             'org.freedesktop.DBus.Introspectable', 'Introspect', None).unpack()[0]
        except self.glib.Error:  # no such object while there is no session
            return False
        return '<node name=' in xml

    def power(self, mode=None):
        name, path = 'org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig'
        props, v = 'org.freedesktop.DBus.Properties', self.glib.Variant
        if mode is None:
            return self._call(name, path, props, 'Get', v('(ss)', (name, 'PowerSaveMode'))).unpack()[0]
        self._call(name, path, props, 'Set', v('(ssv)', (name, 'PowerSaveMode', v('i', mode))))


def loop(args):
    """See the head of this file. The bounds: -warm 2 counts from a second after the key; a connection adds 1.5 s once
    (windows), or starts the session anew three times, each for 2 s (plain); the rest is for a busy host."""
    import subprocess
    from Xlib import X, display
    from Xlib.ext import xtest
    windows, desk, failed = args['mode'] == 'windows', Desktop(), []

    def check(what, ok, got):
        print(f'loop ({args["mode"]}): {"ok  " if ok else "FAIL"} {what}: {got}', flush=True)
        if not ok:
            failed.append(what)

    def connect():
        subprocess.run(['xdpyinfo', '-display', args['display']], stdout=subprocess.DEVNULL, timeout=20)

    def poll(seconds):
        """Connects every second for so long; when the session was last seen."""
        t0, turn, last = time.monotonic(), 0, 0.0
        while (now := time.monotonic() - t0) < seconds:
            if now >= turn:
                turn += 1
                connect()
            if desk.shared():
                last = time.monotonic() - t0
            time.sleep(0.05)
        return last

    def wait(what, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end and not what():
            time.sleep(0.05)
        return what()

    # the monitor is off and nothing is shared: one client connects, and later one that reads after a second
    wait(lambda: not desk.shared(), 15)
    desk.power(3)
    time.sleep(0.5)
    connect()
    time.sleep(2)
    check('one connection leaves the monitor off', desk.power() == 3, f'power save mode {desk.power()}')
    # (once that one's session is over: a connection does nothing to a session that runs)
    wait(lambda: not desk.shared(), 15)
    desk.power(3)
    time.sleep(0.5)
    d = display.Display(args['display'])
    root = d.screen().root
    time.sleep(1)
    geo = root.get_geometry()

    def read():
        return lit(root.get_image(0, 0, geo.width, geo.height, X.ZPixmap, 0xffffffff).data)
    first = read()
    if not windows:  # (there the first read is what starts the session: black)
        check('a client that reads 1 s after it connected gets the desktop', first, 'lit' if first else 'black')
    check('a read turns the monitor on', wait(lambda: desk.power() == 0, 5), f'power save mode {desk.power()}')
    d.close()
    desk.power(0)
    wait(lambda: not desk.shared(), 15)

    d = display.Display(args['display'])
    for kind in (X.KeyPress, X.KeyRelease):
        xtest.fake_input(d, kind, 50)  # Shift
    d.sync()
    check('a key starts a session', wait(desk.shared, 15), 'shared' if desk.shared() else 'not shared')
    d.close()
    bound = 6.5 if windows else 14
    last = poll(22)
    check(f'connections every second do not keep it past {bound} s', last <= bound, f'last there after {last:.1f} s of 22')
    desk.power(3)
    poll(5)
    check('nor turn the monitor on', desk.power() == 3, f'power save mode {desk.power()}')
    desk.power(0)
    return 1 if failed else 0


def _recording_class():
    from Xlib import display
    base = display.Display

    class Recording(base):
        """A connection that asks the server to count it (XForceCloseDownForTestSuite, as a test suite's is): the run's
        bridge log lists it, so a connection of the harness's own cannot pass for the phase's client."""

        def __init__(self, *a, **k):
            base.__init__(self, *a, **k)
            for rec in ('record_for_test_suite', 'force_close_for_test_suite'):
                if hasattr(self, rec):
                    getattr(self, rec)()
                    break

    return Recording


def mark_x_connections():
    """Have python-xlib record every X connection this process makes with the server (see `_recording_class`; an old
    python-xlib has no such method, and then nothing changes)."""
    from Xlib import display
    display.Display = _recording_class()


def main(argv):
    try:
        mark_x_connections()
    except Exception:
        pass
    mode = argv[1]
    args = {}
    rest = argv[2:]
    while rest:  # --NAME=VALUE or --NAME VALUE
        name, eq, value = rest.pop(0).lstrip('-').partition('=')
        args[name] = value if eq else rest.pop(0) if rest else ''
    if mode == 'count':
        return count(args)
    if mode == 'viewer':
        return viewer(args)
    if mode == 'viewer-x11':
        return viewer_x11(args)
    if mode == 'loop':
        return loop(args)
    print(__doc__)
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv))
