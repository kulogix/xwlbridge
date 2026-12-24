#!/usr/bin/env python3
"""desktop_drivers.py: the parts of run_desktop_drivers.sh beside the shell and the bridge.

  desktop_drivers.py check OUT DISPLAY [CASE ...]
        the checks; OUT has the probe extension's desk.json and takes its cmd file, DISPLAY is the bridge's
  desktop_drivers.py entry LOG TITLE
        a GTK 4 window with one text entry; LOG gets a JSON line for each change of its text, each button press,
        each drag and each turn of the wheel
  desktop_drivers.py driver LOG hidden|dialog|forked
        an X client that makes a top-level window, hidden or shown (LOG gets its key and button events), and then sends
        the XTest input it reads from stdin: "move X Y", "click X Y", "drag X Y X2 Y2", "wheel BUTTON", "type LETTERS",
        "enter", "ctrl LETTER"; and without pauses, MS milliseconds from one event to the next: "capitals MS LETTERS",
        each with its own Shift, and "drags MS N X Y X2 Y2", each begun right after a click. `forked` goes to the
        background between its connection and its (hidden) window

Needs python3 with gi (GTK 4) and python-xlib. SPDX-License-Identifier: MIT
"""
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import time


# (ms between the events of a program that makes no pauses)
FAST_TYPING = (0.1, 0.5, 1)
FAST_DRAGS = (0.1, 0.5, 1, 2, 5)


def entry(log, title):
    import gi
    gi.require_version('Gtk', '4.0')
    from gi.repository import GLib, Gtk
    out = open(log, 'a', buffering=1)

    def tell(**what):
        out.write(json.dumps(what) + '\n')
    w = Gtk.Window(title=title, default_width=340, default_height=120)
    e = Gtk.Entry(valign=Gtk.Align.CENTER, margin_start=20, margin_end=20)
    e.connect('changed', lambda _: tell(text=e.get_text()))
    click = Gtk.GestureClick(button=0, propagation_phase=Gtk.PropagationPhase.CAPTURE)
    click.connect('pressed', lambda g, *_: tell(press=g.get_current_button()))
    w.add_controller(click)
    drag = Gtk.GestureDrag(propagation_phase=Gtk.PropagationPhase.CAPTURE)
    drag.connect('drag-end', lambda _g, x, y: (x or y) and tell(drag=[x, y]))
    w.add_controller(drag)
    wheel = Gtk.EventControllerScroll(flags=Gtk.EventControllerScrollFlags.VERTICAL,
                                      propagation_phase=Gtk.PropagationPhase.CAPTURE)
    wheel.connect('scroll', lambda _c, _x, y: tell(wheel=y))
    w.add_controller(wheel)
    w.set_child(e)
    w.present()
    GLib.MainLoop().run()


def driver(log, kind):
    import select

    from Xlib import X, XK, display
    from Xlib.ext import xtest
    out = open(log, 'a', buffering=1)
    d = display.Display()
    if kind == 'forked':
        # as a server that goes to the background once it has its display: the process that connected ends
        d.sync()
        time.sleep(0.5)
        parent = os.getpid()
        if os.fork():
            os._exit(0)
        while os.getppid() == parent:
            time.sleep(0.01)
    events = X.KeyPressMask | X.ButtonPressMask | X.ButtonReleaseMask
    w = d.screen().root.create_window(0, 0, 300, 120, 0, X.CopyFromParent, event_mask=events)
    w.set_wm_name(f'driver-{kind}')
    if kind == 'dialog':
        w.map()
    d.sync()
    print('ready', flush=True)
    said = b''
    while True:
        select.select([d.fileno(), 0], [], [], 0.2)
        while d.pending_events():
            e = d.next_event()
            name = {X.KeyPress: 'key', X.ButtonPress: 'press', X.ButtonRelease: 'release'}.get(e.type)
            if name:
                what = d.keycode_to_keysym(e.detail, 0) if name == 'key' else e.detail
                out.write(json.dumps({name: what}) + '\n')
        if b'\n' not in said:
            if select.select([0], [], [], 0)[0]:
                more = os.read(0, 4096)
                if not more:
                    return
                said += more
            continue
        line, said = said.split(b'\n', 1)
        verb, *args = line.decode().split()
        gap = 0.02

        def fake(kind, *detail, **at):
            xtest.fake_input(d, kind, *detail, **at)
            d.sync()
            time.sleep(gap)
        if verb in ('move', 'click', 'drag'):
            fake(X.MotionNotify, x=int(args[0]), y=int(args[1]))
        if verb in ('click', 'drag'):
            time.sleep(0.05)
            fake(X.ButtonPress, 1)
            if verb == 'drag':
                (x, y), (to_x, to_y) = map(int, args[:2]), map(int, args[2:])
                for i in range(1, 6):
                    fake(X.MotionNotify, x=x + (to_x - x) * i // 5, y=y + (to_y - y) * i // 5)
            fake(X.ButtonRelease, 1)
        if verb == 'wheel':
            for t in (X.ButtonPress, X.ButtonRelease):
                fake(t, int(args[0]))
        code = {k: d.keysym_to_keycode(XK.string_to_keysym(k)) for k in ('Control_L', 'Return', 'Shift_L')}
        if verb in ('capitals', 'drags'):
            if verb == 'capitals':
                shift, keys = code['Shift_L'], [d.keysym_to_keycode(ord(c.lower())) for c in args[1]]
                events = [(t, k, {}) for key in keys for t, k in ((X.KeyPress, shift), (X.KeyPress, key),
                                                                  (X.KeyRelease, key), (X.KeyRelease, shift))]
            else:
                n, x, y, to_x, to_y = map(int, args[1:])
                press, release = (X.ButtonPress, 1, {}), (X.ButtonRelease, 1, {})
                events = [(X.MotionNotify, 0, {'x': x, 'y': y}), press, release, press,
                          (X.MotionNotify, 0, {'x': to_x, 'y': to_y}), release] * n
            for t, detail, at in events:
                xtest.fake_input(d, t, detail, **at)
                d.flush()
                # (a sleep takes longer than such a pause)
                end = time.perf_counter() + float(args[0]) / 1000
                while time.perf_counter() < end:
                    pass
            d.sync()
        if verb == 'ctrl':
            fake(X.KeyPress, code['Control_L'])
        for c in {'type': args and args[0], 'ctrl': args and args[0], 'enter': ['Return']}.get(verb, ''):
            for t in (X.KeyPress, X.KeyRelease):
                fake(t, d.keysym_to_keycode(XK.string_to_keysym(c)))
        if verb == 'ctrl':
            fake(X.KeyRelease, code['Control_L'])


class Viewer:
    """A VNC viewer without authentication: asks for the picture as viewers do, and points and types."""

    def __init__(self, port):
        end = time.monotonic() + 30
        while True:
            try:
                self.s = socket.create_connection(('127.0.0.1', port), 10)
                break
            except OSError:
                if time.monotonic() > end:
                    raise
                time.sleep(0.1)
        self.rx(12)
        self.s.sendall(b'RFB 003.008\n')
        assert 1 in self.rx(self.rx(1)[0]), 'the server wants a password'
        self.s.sendall(b'\x01')
        assert self.rx(4) == bytes(4)
        self.s.sendall(b'\x01')
        self.w, self.h = struct.unpack('>HH', self.rx(4))
        self.rx(16)
        self.rx(struct.unpack('>I', self.rx(4))[0])
        self.s.sendall(struct.pack('>BxxxBBBBHHHBBBxxx', 0, 32, 24, 0, 1, 255, 255, 255, 16, 8, 0))
        self.s.sendall(struct.pack('>BxHi', 2, 1, 0))
        self.lit = False    # (a picture that is not black came)
        self.ask(0)
        end = time.monotonic() + 30
        while not self.lit and time.monotonic() < end:
            self.serve(0.1)

    def rx(self, n):
        b = b''
        while len(b) < n:
            c = self.s.recv(n - len(b))
            if not c:
                raise EOFError('the VNC server went away')
            b += c
        return b

    def ask(self, incremental):
        self.s.sendall(struct.pack('>BBHHHH', 3, incremental, 0, 0, self.w, self.h))

    def serve(self, seconds):
        """Takes what the server sends for that long."""
        import select
        end = time.monotonic() + seconds
        while (left := end - time.monotonic()) > 0:
            if not select.select([self.s], [], [], left)[0]:
                return
            kind = self.rx(1)[0]
            if kind == 0:
                for _ in range(struct.unpack('>xH', self.rx(3))[0]):
                    _x, _y, w, h, encoding = struct.unpack('>HHHHi', self.rx(12))
                    assert encoding == 0, encoding
                    self.lit |= any(self.rx(w * h * 4))
                self.ask(1)
            elif kind == 1:
                self.rx(6 * struct.unpack('>xHH', self.rx(5))[1])
            elif kind == 3:
                self.rx(struct.unpack('>xxxI', self.rx(7))[0])

    def pointer(self, buttons, x, y):
        self.s.sendall(struct.pack('>BBHH', 5, buttons, x, y))
        self.serve(0.06)

    def move(self, x, y):
        self.pointer(0, x, y)

    def click(self, x, y):
        for b in (0, 1, 0):
            self.pointer(b, x, y)

    def drag(self, x, y, to_x, to_y):
        for i in range(-1, 7):
            step = min(max(i, 0), 5)
            self.pointer(int(0 <= i < 6), x + (to_x - x) * step // 5, y + (to_y - y) * step // 5)

    def wheel(self, button, x, y):
        for b in (1 << (button - 1), 0):
            self.pointer(b, x, y)

    def key(self, keysym, down):
        self.s.sendall(struct.pack('>BBxxI', 4, down, keysym))
        self.serve(0.03)

    def type(self, text):
        for c in text:
            for down in (1, 0):
                self.key(0xff0d if c == '\n' else ord(c), down)

    def ctrl(self, letter):
        self.key(0xffe3, 1)
        self.type(letter)
        self.key(0xffe3, 0)

    def close(self):
        self.s.close()


class Hand:
    """The input of `driver`, with a viewer's methods."""

    def __init__(self, p):
        self.p = p

    def say(self, *line):
        self.p.stdin.write(' '.join(map(str, line)) + '\n')
        self.p.stdin.flush()

    def move(self, x, y):
        self.say('move', x, y)
        time.sleep(0.1)

    def click(self, x, y):
        self.say('click', x, y)
        time.sleep(0.2)

    def drag(self, *places):
        self.say('drag', *places)
        time.sleep(0.4)

    def wheel(self, button, _x, _y):
        self.say('wheel', button)
        time.sleep(0.1)

    def ctrl(self, letter):
        self.say('ctrl', letter)
        time.sleep(0.2)

    def type(self, text):
        self.say('type', text.rstrip('\n'))
        if text.endswith('\n'):
            self.say('enter')
        time.sleep(0.06 * len(text))

    def serve(self, seconds):
        time.sleep(seconds)


class Far:
    """A person at the X display that x2x shares its pointer and keyboard from, with a viewer's methods."""

    def __init__(self, env):
        self.env = env
        # over the edge to the bridge's display, and to a place there
        for x, y in ((640, 360), (1279, 360), (700, 300)):
            self.do('mousemove', x, y)

    def do(self, *args):
        subprocess.run(['xdotool', *map(str, args)], env=self.env, check=True)
        time.sleep(0.08)

    def move(self, x, y):
        self.do('mousemove', x, y)

    def click(self, x, y):
        self.move(x, y)
        self.do('click', 1)

    def drag(self, x, y, to_x, to_y):
        self.move(x, y)
        self.do('mousedown', 1)
        for i in range(1, 6):
            self.move(x + (to_x - x) * i // 5, y + (to_y - y) * i // 5)
        self.do('mouseup', 1)

    def wheel(self, button, _x, _y):
        self.do('click', button)

    def ctrl(self, letter):
        self.do('key', f'ctrl+{letter}')

    def type(self, text):
        self.do('type', '--delay', 30, text.rstrip('\n'))
        if text.endswith('\n'):
            self.do('key', 'Return')

    def serve(self, seconds):
        time.sleep(seconds)


class Checks:
    def __init__(self, out, display):
        self.out, self.display = out, display
        self.passed = self.failed = self.words = 0
        self.children = []
        self.env = {k: v for k, v in os.environ.items() if k not in ('WAYLAND_DISPLAY', 'XAUTHORITY')}
        self.env['DISPLAY'] = display
        self.windows = {}       # name -> (title, log)
        self.held = 0           # (the desktop's modifiers and buttons that are down)
        # (on Debian and Ubuntu x0vncserver is a script that runs this)
        self.x0 = shutil.which('X0tigervnc') or 'x0vncserver'

    def check(self, ok, what, got=''):
        self.passed, self.failed = self.passed + bool(ok), self.failed + (not ok)
        print(('ok   ' if ok else 'FAIL ') + what + ('' if ok else f': {got}'), flush=True)

    def start(self, name, *cmd, env=None, **kw):
        log = open(f'{self.out}/{name}.log', 'w')
        kw.setdefault('stdout', log)
        p = subprocess.Popen(cmd, env=env or self.env, stderr=log, text=True, **kw)
        self.children.append(p)
        return p

    def stop(self, p):
        if p.stdin:
            # (`forked` is not the process that was started)
            p.stdin.close()
            time.sleep(0.5)
        p.terminate()
        try:
            p.wait(5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
        self.children.remove(p)

    def desk(self):
        for _ in range(50):
            try:
                desk = json.load(open(f'{self.out}/desk.json'))
                self.held = desk['held']
                return {w['title']: w for w in desk['windows']}
            except (OSError, ValueError):
                time.sleep(0.02)
        return {}

    def down(self):
        """The keys and buttons that are down on the bridge's display, on each of its master pointers and keyboards,
        and the modifiers and buttons that are at the desktop."""
        from Xlib import X, display
        from Xlib.ext import xinput
        from Xlib.protocol import rq

        class SetClientPointer(rq.Request):
            _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(44), rq.RequestLength(), rq.Window('window'),
                                 rq.Card16('deviceid'), rq.Pad(2))
        d = display.Display(self.display)
        d.xinput_query_version()
        down = []
        for m in d.xinput_query_device(xinput.AllMasterDevices).devices:
            if m.use != xinput.MasterPointer:
                continue
            SetClientPointer(display=d.display, opcode=d.display.get_extension_major('XInputExtension'), window=0,
                             deviceid=m.deviceid)
            keys = [8 * i + b for i, byte in enumerate(d.query_keymap()) for b in range(8) if byte >> b & 1]
            buttons = d.screen().root.query_pointer().mask & (X.Button1Mask | X.Button2Mask | X.Button3Mask)
            if keys or buttons:
                down.append((m.name, keys, buttons))
        d.close()
        self.desk()
        return down + ([('the desktop', self.held)] if self.held else [])

    def until(self, seconds, f):
        end = time.monotonic() + seconds
        while not (r := f()) and time.monotonic() < end:
            time.sleep(0.05)
        return r

    def tell(self, *cmd):
        with open(f'{self.out}/cmd.tmp', 'w') as f:
            f.write(' '.join(map(str, cmd)))
        os.rename(f'{self.out}/cmd.tmp', f'{self.out}/cmd')

    def place(self, title, x, y):
        """Waits for the window and puts it there (it has no size, and no place yet, before its first frame)."""
        if not self.until(20, lambda: self.desk().get(title, {}).get('w')):
            return False
        time.sleep(0.3)
        self.tell(title, x, y)
        return self.until(5, lambda: (lambda w: (w['x'], w['y']) == (x, y))(self.desk()[title]))

    def open_windows(self):
        me = [sys.executable, os.path.abspath(__file__), 'entry']
        native = dict(os.environ, GDK_BACKEND='wayland')
        native.pop('DISPLAY', None)
        for name, env, x, y in (('a native window', native, 40, 60),
                                ('an X app', dict(self.env, GDK_BACKEND='x11'), 460, 60)):
            title = name.split()[-1] + '-entry'
            log = f'{self.out}/{title}.jsonl'
            open(log, 'w').close()
            self.start(title, *me, log, title, env=env)
            self.windows[name] = (title, log)
            self.check(self.place(title, x, y), f'{name} is there', self.desk())
        if shutil.which('xterm'):
            log = f'{self.out}/xterm.txt'
            open(log, 'w').close()
            self.start('xterm', 'xterm', '-T', 'x-terminal', '-geometry', '50x10', '-e', f'cat >{log}')
            self.windows['an X terminal'] = ('x-terminal', log)
            self.check(self.place('x-terminal', 40, 330), 'an X terminal is there', self.desk())
        else:
            print('left out: an X terminal (no xterm here)', flush=True)

    def lines(self, name):
        """The lines of the window's log that are whole."""
        return open(self.windows[name][1]).read().split('\n')[:-1]

    def read(self, name):
        """What was typed into the window so far, and the button presses it got."""
        lines = self.lines(name)
        if name == 'an X terminal':
            return ''.join(lines), None
        lines = [json.loads(line) for line in lines]
        texts = [line['text'] for line in lines if 'text' in line]
        return texts[-1] if texts else '', [line['press'] for line in lines if 'press' in line]

    def got(self, name, what):
        """What the window got of 'press', 'drag' or 'wheel' so far."""
        return [line[what] for line in map(json.loads, self.lines(name)) if what in line]

    def word(self):
        self.words += 1
        return 'w' + ''.join('abcdefghij'[int(c)] for c in str(self.words)) + 'z'

    def drive(self, hand, when):
        """Points at each window, clicks into it and types; Ctrl+A, a drag and the wheel in those that tell of them.
        Then the desktop's own pointer and keyboard click and type there too."""
        for name, (title, _) in self.windows.items():
            w = self.desk()[title]
            hand.move(w['x'] + 30, w['y'] + 60)
            self.click_and_type(name, when, hand)
            if name == 'an X terminal':
                continue
            word = self.word()
            hand.ctrl('a')
            hand.type(word)
            self.check(self.until(4, lambda: self.read(name)[0] == word), f'{when}: Ctrl+A in {name}, and typing',
                       f'got {self.read(name)[0]!r}, want {word!r}')
            # (below the entry)
            x, y = w['x'] + 60, w['y'] + w['h'] - 14
            n = len(self.got(name, 'drag'))
            hand.drag(x, y, x + 100, y)
            self.until(4, lambda: len(self.got(name, 'drag')) > n)
            drags = self.got(name, 'drag')[n:]
            self.check(len(drags) == 1 and abs(drags[0][0] - 100) <= 2 and abs(drags[0][1]) <= 2,
                       f'{when}: a drag in {name}', drags)
            n = len(self.got(name, 'wheel'))
            for button in (5, 5, 4):
                hand.wheel(button, x + 100, y)
            self.until(4, lambda: self.got(name, 'wheel')[n:][-1:] == [-1])
            turns = self.got(name, 'wheel')[n:]
            # (GTK on X11 only notes where a smoothly scrolling wheel is at its first turn: -engine xwayland)
            self.check(turns == [1, 1, -1] or (name == 'an X app' and turns == [1, -1]), f'{when}: the wheel in {name}',
                       turns)
        for name in self.windows:
            self.click_and_type(name, f"{when}, the desktop's own pointer and keyboard")

    def click_and_type(self, name, when, hand=None):
        """`hand`: whose; None: the desktop's own."""
        title, word = self.windows[name][0], self.word()
        before, presses = self.read(name)
        w = self.desk()[title]
        # (the entry is in the middle of its content, which is below the title bar)
        x, y = w['x'] + w['w'] // 2, w['y'] + w['h'] // 2 + 18
        if hand:
            hand.click(x, y)
            focus = self.until(3, lambda: self.desk()[title]['focus'])
            hand.serve(0.2)
            hand.type(word + ('\n' if presses is None else ''))
        else:
            self.tell('seat', x, y, '')
            focus = self.until(3, lambda: self.desk()[title]['focus'])
            time.sleep(0.4)
            self.tell('seat', x, y, word + ('\r' if presses is None else ''))
        want = None if presses is None else presses + [1] * (1 if hand else 2)

        def typed():
            # (the click put the caret somewhere in the text)
            text, now = self.read(name)
            return word in text and len(text) == len(before) + len(word) and now == want
        self.check(focus and self.until(6, typed), f'{when}: a click into {name}, and typing',
                   f'focus {focus}, got {self.read(name)}, want {word} in {before!r} and {want}')

    def vnc(self, name, port, server, window):
        """A VNC server: a viewer at once, 15 s later and once more after it came back. `window`: whether the server
        has made its hidden window."""
        p = self.start(name, *server)
        try:
            v = Viewer(port)
            t = time.monotonic()
            self.check(v.lit, f'{name}: a picture', 'black')
            self.drive(v, f'{name}, at once')
            v.serve(max(0, t + 15 - time.monotonic()))
            self.until(15, lambda: v.serve(0.2) or window())
            self.check(window(), f'{name} has made its hidden window', 'none')
            self.drive(v, f'{name}, 15 s later')
            v.close()
            time.sleep(1)
            v = Viewer(port)
            self.drive(v, f'{name}, connected again')
            v.close()
        except (OSError, EOFError, AssertionError) as e:
            self.check(False, f'{name}: the viewer', repr(e))
        finally:
            self.stop(p)

    def logged(self, name, text):
        return lambda: text in open(f'{self.out}/{name}.log', errors='replace').read()

    def titled(self, title):
        def there():
            r = subprocess.run(['xwininfo', '-root', '-tree'], env=self.env, capture_output=True, text=True)
            return title in r.stdout
        return there

    def x11vnc(self):
        self.vnc('x11vnc', 5920, ['x11vnc', '-display', self.display, '-rfbport', '5920', '-nopw', '-localhost',
                                  '-forever', '-shared'], self.logged('x11vnc', 'created selwin'))

    def x0vncserver(self):
        self.vnc('x0vncserver', 5921, [self.x0, '-display', self.display, '-rfbport', '5921', '-SecurityTypes', 'None',
                                       '-localhost'], self.titled('TigerVNC Clipboard'))

    def x2x(self):
        env = dict(self.env, DISPLAY=':30')
        self.start('xvfb30', 'Xvfb', ':30', '-screen', '0', '1280x720x24', '-ac')
        self.until(20, lambda: not subprocess.run(['xdotool', 'getmouselocation'], env=env, capture_output=True).returncode)

        def begin():
            p = self.start('x2x', 'x2x', '-from', ':30', '-to', self.display, '-east')
            time.sleep(1.5)
            return p, Far(env)
        self.three_times('x2x', begin)

    def three_times(self, name, begin):
        """What `begin` starts drives the desktop at once, 15 s later, and once more after it began anew."""
        p, hand = begin()
        t = time.monotonic()
        self.drive(hand, f'{name}, at once')
        time.sleep(max(0, t + 15 - time.monotonic()))
        self.drive(hand, f'{name}, 15 s later')
        self.stop(p)
        time.sleep(1)
        p, hand = begin()
        self.drive(hand, f'{name}, once more')
        self.stop(p)

    def own(self, name, script, kind):
        """`driver`, run as `script`."""
        path = f'{self.out}/{script}'
        shutil.copy(__file__, path)
        log = f'{self.out}/{script}.jsonl'
        open(log, 'w').close()
        p = self.start(script, sys.executable, path, 'driver', log, kind, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        p.stdout.readline()
        return p, Hand(p), log

    def named(self):
        self.three_times('a program named with -xtestdrivers', lambda: self.own('named', 'my-remote', 'hidden')[:2])

    def forked(self):
        p, hand, _ = self.own('forked', 'my-remote', 'forked')
        self.check(p.wait(5) == 0, 'the process that connected has ended')
        self.drive(hand, 'a program in the background')
        self.stop(p)

    def fast(self):
        """A listed program that makes no pauses between its events, as a script or a viewer that pastes does: 200
        capitals, each with its own Shift, and 20 drags, each begun right after a click. When the desktop's first
        release comes back to the X windows the program has pressed the same key or button again."""
        p, hand, _ = self.own('fast', 'my-remote', 'hidden')
        # (the desktop's input devices are made at the first event, and a click in that moment can be lost)
        hand.move(20, 700)
        self.until(20, self.logged('bridge', 'input devices ready'))
        time.sleep(1)
        for name, (title, _) in self.windows.items():
            w = self.desk()[title]
            terminal = name == 'an X terminal'
            self.click_and_type(name, 'a fast program', hand)
            for i, ms in enumerate(FAST_TYPING):
                # (another text each time, and no letter twice in a row)
                want = ''.join(chr(65 + (i + 7 * k) % 26) for k in range(200))
                before = self.read(name)[0] if terminal else ''
                if not terminal:
                    hand.ctrl('a')
                hand.say('capitals', ms, want)
                if terminal:
                    hand.say('enter')

                def typed():
                    return self.read(name)[0][len(before):]
                self.until(10, lambda: typed() == want)
                got = typed()
                wrong = sum(a != b for a, b in zip(got, want)) + abs(len(got) - len(want))
                self.check(got == want, f'200 capitals with {ms} ms between the events into {name}',
                           f'{wrong} wrong: {got}')
                self.check(self.until(2, lambda: not self.down()), '  and no key is left down', self.down())
            for ms in () if terminal else FAST_DRAGS:
                x, y = w['x'] + 60, w['y'] + w['h'] - 14
                n, m = len(self.got(name, 'drag')), len(self.got(name, 'press'))
                hand.say('drags', ms, 20, x, y, x + 100, y)
                self.until(5, lambda: len(self.got(name, 'drag')) >= n + 20)
                drags, presses = self.got(name, 'drag')[n:], len(self.got(name, 'press')) - m
                whole = sum(abs(dx - 100) <= 2 and abs(dy) <= 2 for dx, dy in drags)
                self.check((whole, len(drags), presses) == (20, 20, 40),
                           f'20 clicks, a drag right after each, with {ms} ms between the events in {name}',
                           f'{whole} whole drags, {len(drags)} drags, {presses} presses')
                self.check(self.until(2, lambda: not self.down()), '  and no button is left down', self.down())
            self.click_and_type(name, 'a fast program, afterwards', hand)
        self.stop(p)

    def dialog(self):
        """A listed program that shows a window: the desktop is its to drive, and its window works too."""
        p, hand, log = self.own('dialog', 'my-remote', 'dialog')
        self.check(self.place('driver-dialog', 460, 330), "a listed program's own window is there", self.desk())
        self.drive(hand, 'a listed program that shows a window')

        def lines():
            return [json.loads(line) for line in open(log)]
        w = self.desk()['driver-dialog']
        for i in (1, 2):
            hand.click(w['x'] + 100, w['y'] + 100)
            self.until(3, lambda: self.desk()['driver-dialog']['focus'])
            hand.type('q')
            want = [{'press': 1}, {'release': 1}, {'key': ord('q')}] * i
            self.until(4, lambda: lines() == want)
            self.check(lines() == want, f'a click and a key into its own window ({i})', lines())
        self.drive(hand, 'a listed program that was clicked itself')
        self.stop(p)

    def run(self, cases):
        needs = {'x11vnc': ['x11vnc'], 'x2x': ['x2x', 'xdotool', 'Xvfb'], 'x0vncserver': [self.x0]}
        self.open_windows()
        for case in cases or ['x11vnc', 'x0vncserver', 'x2x', 'named', 'forked', 'fast', 'dialog']:
            if not all(map(shutil.which, needs.get(case, []))):
                print(f'left out: {case} (not installed here)', flush=True)
                continue
            getattr(self, case)()
        for p in list(self.children):
            self.stop(p)
        print(f'{self.passed} passed, {self.failed} failed', flush=True)
        return self.failed != 0


if __name__ == '__main__':
    mode = sys.argv[1] if len(sys.argv) > 1 else ''
    if mode == 'entry':
        entry(*sys.argv[2:4])
    elif mode == 'driver':
        driver(*sys.argv[2:4])
    elif mode == 'check':
        sys.exit(Checks(sys.argv[2], sys.argv[3]).run(sys.argv[4:]))
    else:
        sys.exit(__doc__)
