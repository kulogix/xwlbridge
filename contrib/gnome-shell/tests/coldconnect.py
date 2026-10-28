#!/usr/bin/env python3
# V16 (UX-08): the session counter, the viewer and the read for run_coldconnect.sh. SPDX-License-Identifier: MIT
#
#   coldconnect.py count --out DIR --apps N --viewer JSON   reads DIR's two dbus-monitor logs (the session bus's and the
#       system bus's) and prints the sessions started in each phase (cold: the N app starts and stops; viewer: the
#       viewer that connects after them), with the viewer's first-frame numbers; writes DIR/result.json. Exit: 0 when
#       the cold phase started no session and the viewer got its first frame, 1 otherwise.
#   coldconnect.py viewer --display N --seconds S           Xvnc's private RFB listener, served as a viewer's connection
#       starts: the version (it answers first), then SetPixelFormat with the server's own (the default one, BGR888), so
#       updates flow, and SetEncodings: the server's own list as Xvnc sent it (Hextile, CoRRE, ..., Raw; Open H.264
#       removed, which a viewer without its library does) stays accepted, and an update counting the whole screen is
#       asked for every 50 ms from the moment of connecting. Every Xvnc connection is internally a viewer: `sources` and
#       the like know they cannot serve those without one, and busy polling is how a viewer that waits for the session
#       sees it start. Prints JSON: screen size, ms to ServerInit, the first framebuffer update's rectangles and size,
#       and the updates after it.
#   coldconnect.py viewer-x11 --display N --seconds S        what a screen reader on the engine display does (DISPLAY N:
#       a full-screen GetImage of the root every 50 ms, Xlib): prints JSON with the first non-black read and its time.
#
# A session is counted as the CreateSession method call each of mutter's session services gets on the bus it lives on:
# org.gnome.Mutter.ScreenCast's session is also linked to a RemoteDesktop one, which is what gnome-shell shows its
# sharing indicator for, so both are counted (and both are reported apart).
import json
import os
import re
import socket
import struct
import subprocess
import sys
import tempfile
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
    viewer = json.loads(args['viewer'])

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
    res['viewer'] = viewer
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
    if viewer is None:
        print('viewer: skipped')
    elif viewer.get('first_paint_s', -1) >= 0:
        print(f'viewer: first frame {viewer["first_paint_s"] * 1000:.0f} ms after it asked (ServerInit '
              f'{viewer.get("init_s", -1) * 1000:.0f} ms after connecting; {viewer.get("updates", 0)} updates in all)'
              f'; sessions while it watched: {res["viewer"]}')
    else:
        print(f'viewer: no first frame ({viewer}); sessions while it watched: {res["viewer"]}')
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
    """Version, None security, ClientInit, ServerInit; returns (screen size, the server's pixel format, the name).

    From 3.8 SecurityResult is four bytes, and Xvnc writes its first one with the version exchange, the rest with
    ClientInit (`SConnection::processSecurityMsg`, `readClientInit`): the three after it are read and dropped."""
    sock.settimeout(10)
    sock.sendall(b'RFB 003.008\n')  # (the server sends its version first; with one message queued so are the rest)
    version = rfb_exact(sock, 12)
    if not version.startswith(b'RFB '):
        raise EOFError(f'not an RFB server: {version!r}')
    n = rfb_byte(sock)
    types = rfb_exact(sock, n)
    sock.sendall(bytes([types.index(1) if 1 in types else 0]))
    r = rfb_byte(sock)  # (part of SecurityResult: Xvnc writes its first byte with the version exchange)
    if r != 0:
        raise EOFError(f'security result {r}')
    # the three after it go with ClientInit (`readClientInit`), not now
    sock.sendall(b'\x01' + b'\x00\x00\x00')  # ClientInit: shared
    w, h = struct.unpack('>HH', rfb_exact(sock, 4))
    pf = rfb_exact(sock, 16)
    nl = struct.unpack('>I', rfb_exact(sock, 4))[0]
    name = rfb_exact(sock, nl)
    return (w, h), pf, name


def viewer(args):
    try:
        mark_x_connections()
    except Exception:
        pass
    sock, t_connect = rfb_sock()
    if sock is None:
        print(json.dumps({'error': 'no rfb.sock under ' + str(os.environ.get('XDG_RUNTIME_DIR'))}))
        return 1
    first = None
    updates = 0
    first_rects = 0
    try:
        (w, h), pf, _name = rfb_handshake(sock)
        t_init = time.monotonic() - t_connect
        # a 24-bit true colour format with 8-bit colour maxima, as a viewer without a colour depth of its own offers:
        # Xvnc accepts it (it does not refuse the format it sent itself)
        sock.sendall(b'\x00' + struct.pack('>BBBBHHHBBB3x', 24, 24, 0, 1, 255, 255, 255, 16, 8, 0))
        del pf
        # the server's own encodings, minus Open H.264 (a viewer without the library refuses it), plus
        # ContinuousUpdates (-313) as a viewer that keeps a live picture asks for
        sock.sendall(struct.pack('>HB', 2, 2) + b'\x00' + struct.pack('>ii', -313, 5))
        t0 = time.monotonic()
        end = t0 + float(args.get('seconds', 6))
        sock.settimeout(0.5)
        sock.sendall(struct.pack('>BBHHHH', 3, 0, 1, 0, 0, w) + struct.pack('>HH', h, 1))
        next_poll = t0
        while time.monotonic() < end:
            if time.monotonic() >= next_poll:
                sock.sendall(struct.pack('>BBH', 3, 1, 1) + struct.pack('>HHHH', 0, 0, w, h))
                next_poll += 0.05
            try:
                hdr = rfb_exact(sock, 1)[0]
            except socket.timeout:
                continue
            if hdr == 1:  # ServerCutText (nothing changes the clipboard here)
                rfb_exact(sock, 3)
                rfb_exact(sock, struct.unpack('>I', rfb_exact(sock, 4))[0])
                continue
            if hdr != 0:
                raise EOFError(f'server message {hdr}')
            rfb_exact(sock, 1)
            nrects = struct.unpack('>H', rfb_exact(sock, 2))[0]
            if nrects:
                updates += 1
                if first is None:
                    first = time.monotonic() - t0
                    first_rects = nrects
            for _ in range(nrects):
                x, y, rw, rh, enc = struct.unpack('>HHHHi', rfb_exact(sock, 12))
                if enc != 0:
                    raise EOFError(f'encoding {enc} (Raw only)')
                rfb_exact(sock, rw * rh * 4)
        sock.close()
        print(json.dumps({'screen': [w, h], 'init_s': round(t_init, 3),
                          'first_paint_s': round(first, 3) if first is not None else -1,
                          'first_rects': first_rects, 'updates': updates}))
    except (EOFError, OSError) as e:
        print(json.dumps({'error': repr(e), 'first_paint_s': -1, 'updates': updates}))
        return 1
    return 0 if first is not None else 1


def nonblack(path):
    """Whether the dump of the screen has a pixel that is not black."""
    with open(path, 'rb') as f:
        data = f.read()
    return len(data) > 200 and set(data[200:]) != {0}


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
    """A screen reader on the engine display: a whole-screen GetImage of the root every 50 ms, and a second client's
    xwd -root (a child process, nothing to do with the bridge's engine) after each: the first read that comes back after
    xwd shows a picture with a pixel that is not black is the first current one. JSON: the reads, its time."""
    try:
        mark_x_connections()
    except Exception:
        pass
    env = {k: v for k, v in os.environ.items() if k != 'WAYLAND_DISPLAY'}
    env['DISPLAY'] = args['display']
    # a display that is not the one the run's bridge runs on (over stdout: the X protocol's noise would be in the JSON)
    real = sys.stdout
    sys.stdout = sys.stderr

    def picture():
        fd, path = tempfile.mkstemp(prefix='coldread', dir='/tmp')
        os.close(fd)
        try:
            subprocess.run(['xwd', '-root', '-silent', '-out', path], env=env, timeout=5,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            return nonblack(path)
        except Exception:
            return False
        finally:
            os.unlink(path)

    t0 = time.monotonic()
    first = None
    reads = 0
    error = None
    try:
        d = open_recording(env, args['display'])
        from Xlib import X
    except Exception as e:  # a display that is not there yet
        print(json.dumps({'reads': 0, 'first_paint_s': -1, 'error': repr(e)}))
        return 1
    end = t0 + float(args.get('seconds', 6))
    try:
        root = d.screen().root
        geo = root.get_geometry()
        while time.monotonic() < end:
            root.get_image(0, 0, geo.width, geo.height, X.ZPixmap, 0xffffffff)
            reads += 1
            # the first read that came back after the session's first frame is the first current picture
            if first is None and picture():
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
    i = 0
    while i < len(rest):
        a = rest[i]
        if a == '--viewer':  # the viewer's JSON, spaces and all, as the next word
            args['viewer'] = rest[i + 1] if i + 1 < len(rest) else ''
            i += 2
            continue
        if a.startswith('--viewer='):
            args['viewer'] = a.split('=', 1)[1]
        elif '=' in a:
            k, v = a.lstrip('-').split('=', 1)
            args[k] = v
        else:
            args[a.lstrip('-')] = '1'
        i += 1
    if not (args.get('viewer') or '').lstrip().startswith('{'):
        args['viewer'] = 'null'
    if mode == 'count':
        return count(args)
    if mode == 'viewer':
        return viewer(args)
    if mode == 'viewer-x11':
        return viewer_x11(args)
    print(__doc__)
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv))
