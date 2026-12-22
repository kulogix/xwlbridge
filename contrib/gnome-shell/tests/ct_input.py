#!/usr/bin/env python3
"""ct_input.py: inject real pointer and keyboard input into the container's headless gnome-shell.

A headless gnome-shell has no input devices.  A RemoteDesktop session's ConnectToEIS returns the
socket of mutter's EIS server; libei (runtime only: this does not need libei headers) is driven
through ctypes and binds the virtual pointer and keyboard mutter creates for the session.  Keys
are injected through the session's NotifyKeyboardKeysym, which takes a keysym and needs no keymap
translation.

  ct_input.py move X Y                 absolute pointer motion on the desktop
  ct_input.py rmove X Y                the same as one relative motion from the last point of this
                                       session (NotifyPointerMotionRelative): what a mouse sends,
                                       where move is a tablet's or a remote desktop's pointer
  ct_input.py click [BUTTON]           button 1 (left) by default
  ct_input.py drag X1 Y1 X2 Y2 [BUTTON]
  ct_input.py key KEYSYM               press and release a keysym name ('a', 'Return', ...) or a number
  ct_input.py keydown KEYSYM           press only (NotifyKeyboardKeysym, state true): held until keyup; for a
                                       chord: `keydown Super_L key d keyup Super_L`, or a modifier held
                                       during a drag
  ct_input.py keyup KEYSYM             release only (state false); both pause 30 ms after the event, as key does
  ct_input.py press X Y [BUTTON]       separate press/release, for resize-margin tests
  ct_input.py release [BUTTON]
  ct_input.py sleep MS
  ct_input.py waitfile PATH            until PATH exists (25 s at most), keys held meanwhile stay held
  ct_input.py mark NAME                print "mark NAME T" (T: CLOCK_MONOTONIC, time.monotonic()) on stdout
  ct_input.py serve                    one session for a whole test: each stdin line is a chain of
                                       the commands above, answered by "ok" (or "error ...") on
                                       stdout once it has been sent; "quit" or EOF ends it

Coordinates are desktop pixels and may be fractional (libei's absolute motion takes doubles): an
exact integer is a pixel's top-left corner, X.5 its centre.  Commands may be chained in one
invocation (one session, one pointer): `ct_input.py move 10 20 click 1 key a`.  Without
arguments, one command per line is read from stdin.  `ct_input.py --serve` keeps one session (and
its virtual devices) for its whole life and runs each stdin line as it comes, with no answer (a
desktop's input devices do not come and go with each gesture; run_dnd_actions.sh reads its marks).
Run it inside the scratch session whose gnome-shell should receive the input (as run_ct_input.sh
does).
SPDX-License-Identifier: MIT
"""
import ctypes
import ctypes.util
import os
import select
import sys
import time

from gi.repository import Gio, GLib

RD = 'org.gnome.Mutter.RemoteDesktop'
RDS = RD + '.Session'

EI_EVENT_CONNECT = 1
EI_EVENT_DISCONNECT = 2
EI_EVENT_SEAT_ADDED = 3
EI_EVENT_DEVICE_ADDED = 5
EI_EVENT_DEVICE_PAUSED = 7
EI_EVENT_DEVICE_RESUMED = 8
CAP_POINTER = 1
CAP_POINTER_ABSOLUTE = 2
CAP_KEYBOARD = 4
CAP_BUTTON = 16
CAP_SCROLL = 32
BUTTONS = {1: 0x110, 2: 0x112, 3: 0x111, 4: 0x113, 5: 0x114}

LI = ctypes.CDLL('libei.so.1')
LI.ei_new_sender.restype = ctypes.c_void_p
LI.ei_new_sender.argtypes = [ctypes.c_void_p]
LI.ei_unref.argtypes = [ctypes.c_void_p]
LI.ei_setup_backend_fd.argtypes = [ctypes.c_void_p, ctypes.c_int]
LI.ei_setup_backend_fd.restype = ctypes.c_int
LI.ei_get_fd.argtypes = [ctypes.c_void_p]
LI.ei_get_fd.restype = ctypes.c_int
LI.ei_dispatch.argtypes = [ctypes.c_void_p]
LI.ei_dispatch.restype = ctypes.c_int
LI.ei_get_event.argtypes = [ctypes.c_void_p]
LI.ei_get_event.restype = ctypes.c_void_p
LI.ei_event_unref.argtypes = [ctypes.c_void_p]
LI.ei_event_get_type.argtypes = [ctypes.c_void_p]
LI.ei_event_get_type.restype = ctypes.c_int
LI.ei_event_get_seat.argtypes = [ctypes.c_void_p]
LI.ei_event_get_seat.restype = ctypes.c_void_p
LI.ei_event_get_device.argtypes = [ctypes.c_void_p]
LI.ei_event_get_device.restype = ctypes.c_void_p
LI.ei_event_get_time.argtypes = [ctypes.c_void_p]
LI.ei_event_get_time.restype = ctypes.c_uint64
LI.ei_seat_bind_capabilities.argtypes = [ctypes.c_void_p]
LI.ei_device_has_capability.argtypes = [ctypes.c_void_p, ctypes.c_int]
LI.ei_device_has_capability.restype = ctypes.c_bool
LI.ei_device_get_name.argtypes = [ctypes.c_void_p]
LI.ei_device_get_name.restype = ctypes.c_char_p
LI.ei_device_get_region.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
LI.ei_device_get_region.restype = ctypes.c_void_p
for _field in ('x', 'y', 'width', 'height'):
    _fn = getattr(LI, 'ei_region_get_' + _field)
    _fn.argtypes = [ctypes.c_void_p]
    _fn.restype = ctypes.c_uint32
LI.ei_region_get_mapping_id.argtypes = [ctypes.c_void_p]
LI.ei_region_get_mapping_id.restype = ctypes.c_char_p
LI.ei_device_start_emulating.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
LI.ei_device_stop_emulating.argtypes = [ctypes.c_void_p]
LI.ei_device_frame.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
LI.ei_device_pointer_motion_absolute.argtypes = [ctypes.c_void_p, ctypes.c_double, ctypes.c_double]
LI.ei_device_button_button.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_bool]
LI.ei_device_keyboard_key.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_bool]

X11 = ctypes.CDLL(ctypes.util.find_library('X11') or 'libX11.so.6')
X11.XStringToKeysym.argtypes = [ctypes.c_char_p]
X11.XStringToKeysym.restype = ctypes.c_ulong


def keysym(text):
    try:
        return int(text, 0)
    except ValueError:
        return X11.XStringToKeysym(text.encode())


def now_us():
    return int(time.monotonic() * 1_000_000)


class Input:
    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        if self.bus is None:
            sys.exit('ct_input.py: no session bus')
        (self.path,) = self.bus.call_sync(
            RD, '/org/gnome/Mutter/RemoteDesktop', RD, 'CreateSession', None,
            GLib.VariantType('(o)'), Gio.DBusCallFlags.NONE, -1, None).unpack()
        opts = GLib.Variant('(a{sv})', ({'device-types': GLib.Variant('u', 3)},))
        try:
            (result, fdlist) = self.bus.call_with_unix_fd_list_sync(
                RD, self.path, RDS, 'ConnectToEIS', opts, GLib.VariantType('(h)'),
                Gio.DBusCallFlags.NONE, -1, None, None)
        except GLib.Error as e:
            sys.exit(f'ct_input.py: ConnectToEIS failed: {e.message}')
        (idx,) = result.unpack()
        self.fd = fdlist.get(idx)
        self.bus.call_sync(RD, self.path, RDS, 'Start', None, None,
                           Gio.DBusCallFlags.NONE, -1, None)
        self.ei = LI.ei_new_sender(None)
        if LI.ei_setup_backend_fd(self.ei, self.fd) < 0:
            sys.exit('ct_input.py: libei could not use the EIS socket')
        self.ei_fd = LI.ei_get_fd(self.ei)
        self.sequence = 1
        self.devices = {}
        self.absdev = None
        self.regions = {}
        self.last = None        # the desktop point the last move or rmove went to
        self.last_abs = 0.0     # when the last absolute one was sent
        self.deadline = time.monotonic() + 10

    def dispatch(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            ready, _, _ = select.select([self.ei_fd], [], [], max(0, min(0.1, end - time.monotonic())))
            if not ready:
                if self.absdev is not None:
                    return
                continue
            LI.ei_dispatch(self.ei)
            while True:
                ev = LI.ei_get_event(self.ei)
                if not ev:
                    break
                self.event(LI.ei_event_get_type(ev), ev)
                LI.ei_event_unref(ev)

    def event(self, kind, ev):
        if kind == EI_EVENT_SEAT_ADDED:
            seat = LI.ei_event_get_seat(ev)
            LI.ei_seat_bind_capabilities(
                seat, CAP_POINTER_ABSOLUTE, CAP_BUTTON, CAP_KEYBOARD, CAP_SCROLL, 0)
        elif kind in (EI_EVENT_DEVICE_ADDED, EI_EVENT_DEVICE_RESUMED):
            dev = LI.ei_event_get_device(ev)
            caps = [c for c in (CAP_POINTER, CAP_POINTER_ABSOLUTE, CAP_KEYBOARD, CAP_BUTTON, CAP_SCROLL)
                    if LI.ei_device_has_capability(dev, c)]
            if kind == EI_EVENT_DEVICE_ADDED:
                self.devices[dev] = caps
                name = (LI.ei_device_get_name(dev) or b'?').decode('utf-8', 'replace')
                if CAP_POINTER_ABSOLUTE in caps:
                    self.regions[dev] = self.read_regions(dev)
                    print(f'ct_input: pointer {name!r} caps {caps} regions {self.regions[dev]}',
                          file=sys.stderr, flush=True)
            if kind == EI_EVENT_DEVICE_RESUMED:
                LI.ei_device_start_emulating(dev, self.sequence)
                self.sequence += 1
                if CAP_POINTER_ABSOLUTE in self.devices.get(dev, []):
                    self.absdev = dev
                if self.absdev is not None:
                    self.deadline = time.monotonic() + 0.2

    def pump(self):
        # handle what libei has without waiting (a serving session stays responsive)
        ready, _, _ = select.select([self.ei_fd], [], [], 0)
        if not ready:
            return
        LI.ei_dispatch(self.ei)
        while True:
            ev = LI.ei_get_event(self.ei)
            if not ev:
                break
            self.event(LI.ei_event_get_type(ev), ev)
            LI.ei_event_unref(ev)

    def read_regions(self, dev):
        out = []
        for i in range(16):
            reg = LI.ei_device_get_region(dev, i)
            if not reg:
                break
            out.append((LI.ei_region_get_x(reg), LI.ei_region_get_y(reg),
                        LI.ei_region_get_width(reg), LI.ei_region_get_height(reg)))
        return out

    def wait(self):
        while self.absdev is None and time.monotonic() < self.deadline:
            self.dispatch(0.1)
        if self.absdev is None:
            sys.exit('ct_input.py: mutter gave no absolute pointer over EIS')
        # let mutter process start_emulating (and the first seat/device setup): events sent in
        # the same instant as the handshake are not delivered
        time.sleep(0.4)
        self.dispatch(0.1)

    def point(self, x, y):
        regions = self.regions.get(self.absdev, [])
        if not regions:
            return x, y
        # libei absolute coordinates are relative to the region's origin, so pick the region that
        # holds the desktop point and subtract its origin (0,0 on a single monitor)
        for rx, ry, rw, rh in regions:
            if rx <= x < rx + rw and ry <= y < ry + rh:
                return x - rx, y - ry
        rx, ry, rw, rh = min(regions, key=lambda r: (max(r[0] - x, 0, x - (r[0] + r[2])) ** 2 +
                                                     max(r[1] - y, 0, y - (r[1] + r[3])) ** 2))
        return (min(max(x, rx), rx + rw - 1) - rx,
                min(max(y, ry), ry + rh - 1) - ry)

    def frame(self):
        LI.ei_device_frame(self.absdev, now_us())

    def move(self, x, y):
        self.last, self.last_abs = (x, y), time.monotonic()
        x, y = self.point(x, y)
        LI.ei_device_pointer_motion_absolute(self.absdev, x, y)
        self.frame()

    def rmove(self, x, y):
        if self.last is None:
            sys.exit('ct_input.py: rmove needs a move before it in the session')
        # the absolute motions go over EIS, this one over D-Bus: mutter reads the former first
        wait = self.last_abs + 0.05 - time.monotonic()
        if wait > 0:
            time.sleep(wait)
        args = GLib.Variant('(dd)', (x - self.last[0], y - self.last[1]))
        self.last = (x, y)
        self.bus.call_sync(RD, self.path, RDS, 'NotifyPointerMotionRelative', args, None,
                           Gio.DBusCallFlags.NONE, -1, None)

    def button(self, number, pressed):
        LI.ei_device_button_button(self.absdev, BUTTONS.get(number, number), pressed)
        self.frame()

    def key(self, sym, pressed):
        args = GLib.Variant('(ub)', (keysym(sym), pressed))
        self.bus.call_sync(RD, self.path, RDS, 'NotifyKeyboardKeysym', args, None,
                           Gio.DBusCallFlags.NONE, -1, None)

    def close(self):
        try:
            self.bus.call_sync(RD, self.path, RDS, 'Stop', None, None,
                               Gio.DBusCallFlags.NONE, -1, None)
        except GLib.Error:
            pass
        LI.ei_unref(self.ei)


def commands(argv):
    words = list(argv) if argv else sys.stdin.read().split()
    out = []
    i = 0

    def number():
        nonlocal i
        value = int(words[i])
        i += 1
        return value

    def coord():
        # libei's absolute motion takes doubles: integer and centre (+0.5)
        # boundary rows are separate measurements
        nonlocal i
        value = float(words[i])
        i += 1
        return value

    def button(default=1):
        nonlocal i
        if i < len(words) and _is_int(words[i]):
            return number()
        return default

    while i < len(words):
        verb = words[i]
        i += 1
        if verb in ('move', 'rmove'):
            out.append((verb, coord(), coord()))
        elif verb == 'click':
            out.append(('click', button()))
        elif verb == 'drag':
            out.append(('drag', coord(), coord(), coord(), coord(), button()))
        elif verb in ('key', 'keydown', 'keyup', 'mark'):
            out.append((verb, words[i]))
            i += 1
        elif verb == 'press':
            out.append(('press', coord(), coord(), button()))
        elif verb == 'release':
            out.append(('release', button()))
        elif verb == 'sleep':
            out.append(('sleep', number()))
        elif verb == 'waitfile':
            out.append(('waitfile', words[i]))
            i += 1
        else:
            sys.exit(f'ct_input.py: unknown command {verb!r}')
    return out


def _is_int(word):
    try:
        int(word)
        return True
    except (TypeError, ValueError):
        return False


def run(inp, cmds):
    for cmd in cmds:
        if cmd[0] == 'move':
            inp.move(cmd[1], cmd[2])
        elif cmd[0] == 'rmove':
            inp.rmove(cmd[1], cmd[2])
        elif cmd[0] == 'click':
            inp.button(cmd[1], True)
            time.sleep(0.03)
            inp.button(cmd[1], False)
        elif cmd[0] == 'drag':
            _, x1, y1, x2, y2, button = cmd
            # a new session's first absolute motion can arrive before mutter has the pointer
            # over the target (the press then misses the window under it): send it again after
            # the enter has been processed
            inp.move(x1, y1)
            time.sleep(0.15)
            inp.move(x1, y1)
            time.sleep(0.15)
            inp.button(button, True)
            for i in range(1, 13):
                inp.move(x1 + (x2 - x1) * i // 12, y1 + (y2 - y1) * i // 12)
                time.sleep(0.015)
            time.sleep(0.03)
            inp.button(button, False)
        elif cmd[0] == 'key':
            inp.key(cmd[1], True)
            time.sleep(0.03)
            inp.key(cmd[1], False)
        elif cmd[0] in ('keydown', 'keyup'):
            inp.key(cmd[1], cmd[0] == 'keydown')
            time.sleep(0.03)
        elif cmd[0] == 'mark':
            print(f'mark {cmd[1]} {time.monotonic():.3f}', flush=True)
        elif cmd[0] == 'press':
            inp.move(cmd[1], cmd[2])
            time.sleep(0.03)
            inp.button(cmd[3], True)
        elif cmd[0] == 'release':
            inp.button(cmd[1], False)
        elif cmd[0] == 'sleep':
            time.sleep(cmd[1] / 1000)
        elif cmd[0] == 'waitfile':
            end = time.time() + 25
            while not os.path.exists(cmd[1]) and time.time() < end:
                time.sleep(0.02)
        # the session's own events (device pauses, resumes) are read between commands, so a long
        # session keeps its devices emulating
        inp.pump()


def serve(inp):
    # stdin is read raw (select on a buffered sys.stdin can miss a line already buffered)
    buf = b''
    while True:
        ready, _, _ = select.select([0, inp.ei_fd], [], [], 1.0)
        if inp.ei_fd in ready:
            inp.pump()
        if 0 not in ready:
            continue
        chunk = os.read(0, 4096)
        if not chunk:
            return
        buf += chunk
        while b'\n' in buf:
            line, buf = buf.split(b'\n', 1)
            words = line.decode().split()
            if not words:
                continue
            if words == ['quit']:
                return
            try:
                run(inp, commands(words))
                print('ok', flush=True)
            except SystemExit as e:
                print(f'error {e}', flush=True)


def main():
    if sys.argv[1:] == ['--serve']:
        # one line at a time as it comes, with no answer (run_dnd_actions.sh's marks are its sync)
        inp = Input()
        inp.wait()
        print('ready', flush=True)
        for line in sys.stdin:
            if line.strip():
                run(inp, commands(line.split()))
        inp.close()
        return
    if sys.argv[1:] == ['serve']:
        inp = Input()
        inp.wait()
        print('ready', flush=True)
        serve(inp)
    else:
        cmds = commands(sys.argv[1:])
        inp = Input()
        inp.wait()
        run(inp, cmds)
        time.sleep(0.1)
    inp.close()


if __name__ == '__main__':
    main()
