#!/usr/bin/env python3
"""after_grab.py: who has the keyboard after another client's keyboard grab was used and is over.

mutter compares times for its focus rules: a new window's _NET_WM_USER_TIME and an _NET_ACTIVE_WINDOW request's time
with the last key in the window that has the keyboard. On the bridge those are two clocks, paired at every key; keys
that go to a launcher's grab must not break the pairs. For each way to use a grab (none; a launcher as dmenu that ends
at Return, one that ends at Escape after a dozen keys, three of them one after another; a launcher that is killed; a
screen locker's grab of pointer and keyboard; a program with an XGrabKey hot key that is pressed) it then does:

  same     a key in window H, whose program opens a window with that key's time (Chrome's Ctrl+N)
  other    a key in H, and another program asks for its own window with that key's time (a file given to a running
           editor from a terminal)
  untimed  a key in H, then a window without a time
  held     a key in H, then another key in H, then a window with the first key's time: the user typed on, so it must
           not take the keyboard
  refused  the same with another program's request: refused too

and types one more key: "row GRAB WHAT WINDOW" names the window that got it (H, or New or Other). The launcher's own
line is "keys GRAB N": what its grab got.

It runs on $DISPLAY with real keys from ct_input.py. run_grabs.sh runs it on the bridge and on GNOME's own Xwayland.
SPDX-License-Identifier: MIT
"""
import os
import sys
import time

from Xlib import X, XK, Xatom, display
from Xlib.protocol import event

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ct_input  # noqa: E402


def until(f, secs=5.0):
    end = time.monotonic() + secs
    while True:
        r = f()
        if r or time.monotonic() > end:
            return r
        time.sleep(0.01)


class Program:
    """An X program with windows; `got` is (window name, keysym, X time) of every key it gets."""

    def __init__(self):
        self.d = display.Display()
        self.screen = self.d.screen()
        self.names = {}
        self.got = []

    def window(self, name, at, user_time=None):
        w = self.screen.root.create_window(*at, 0, self.screen.root_depth, background_pixel=self.screen.white_pixel,
                                           event_mask=X.KeyPressMask | X.StructureNotifyMask | X.FocusChangeMask)
        w.set_wm_name(name)
        w.set_wm_class('after-grab', 'AfterGrab')
        w.set_wm_hints(flags=1, input=1)
        w.set_wm_normal_hints(flags=1, x=at[0], y=at[1])
        if user_time is not None:
            w.change_property(self.d.intern_atom('_NET_WM_USER_TIME'), Xatom.CARDINAL, 32, [user_time])
        self.names[w.id] = name
        self.mapped = False
        w.map()
        self.d.flush()
        until(lambda: self.read() or self.mapped)
        return w

    def read(self):
        while self.d.pending_events():
            e = self.d.next_event()
            if e.type == X.KeyPress:
                self.got.append((self.names.get(e.window.id), self.d.keycode_to_keysym(e.detail, 0), e.time))
            elif e.type == X.MapNotify:
                self.mapped = True

    def activate(self, w, when):
        e = event.ClientMessage(window=w, client_type=self.d.intern_atom('_NET_ACTIVE_WINDOW'),
                                data=(32, [1, when, 0, 0, 0]))
        self.screen.root.send_event(e, event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        self.d.flush()


def main():
    inp = ct_input.Input()
    inp.wait()
    main_, other, quick = Program(), Program(), Program()
    programs = (main_, other, quick)
    windows = {'Other': other.window('Other', (420, 120, 300, 200))}
    time.sleep(0.5)
    windows['H'] = main_.window('H', (60, 120, 300, 200))
    time.sleep(1)
    g = windows['H'].get_geometry()
    at = windows['H'].translate_coords(main_.screen.root, 0, 0)
    middle = (-at.x + g.width // 2, -at.y + g.height // 2) if at.x < 0 else (at.x + g.width // 2, at.y + g.height // 2)
    print('H at', *middle, flush=True)

    def tap(sym):
        inp.key(sym, True)
        time.sleep(0.03)
        inp.key(sym, False)
        time.sleep(0.03)

    def typed(sym, secs=3.0):
        """`sym` typed: (the window that got it, the X time)."""
        for p in programs:
            p.read()
            p.got.clear()
        tap(sym)
        code = XK.string_to_keysym(sym)

        def look():
            for p in programs:
                p.read()
                for name, s, when in p.got:
                    if s == code:
                        return name, when
            return None
        return until(look, secs) or ('nobody', 0)

    def click():
        """H has the keyboard, by a click as the user gives it."""
        for _ in range(3):
            inp.move(*middle)
            time.sleep(0.1)
            inp.button(1, True)
            time.sleep(0.05)
            inp.button(1, False)
            time.sleep(0.3)
            if typed('h', 1.0)[0] == 'H':
                return
        print('H does not get the keyboard', flush=True)

    def grab(end, keys, pointer=False):
        """A client that has no ordinary window grabs the keyboard, gets `keys`, and lets it go by `end`."""
        d = display.Display()
        s = d.screen()
        size = (s.width_in_pixels, s.height_in_pixels) if pointer else (400, 24)
        w = s.root.create_window(0, 0, *size, 0, s.root_depth, override_redirect=True, background_pixel=0x204060,
                                 event_mask=X.KeyPressMask)
        w.map()
        d.sync()
        until(lambda: w.grab_keyboard(True, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime) == X.GrabSuccess)
        if pointer:
            # (the bridge holds the core pointer: a locker without an ordinary window gets AlreadyGrabbed there)
            w.grab_pointer(False, X.ButtonPressMask, X.GrabModeAsync, X.GrabModeAsync, X.NONE, X.NONE, X.CurrentTime)
        d.sync()
        time.sleep(0.2)
        n = 0
        for k in keys + ([end] if end != 'killed' else []):
            tap(k)

        def count():
            nonlocal n
            while d.pending_events():
                n += d.next_event().type == X.KeyPress
            return n >= len(keys) + (end != 'killed')
        until(count, 3)
        if end != 'killed':
            d.ungrab_keyboard(X.CurrentTime)
            d.ungrab_pointer(X.CurrentTime)
            w.destroy()
            d.sync()
        d.close()
        time.sleep(0.2)
        return n

    hot = []

    def hot_key():
        """A program's XGrabKey of F9 on the root, pressed four times."""
        if not hot:
            d = display.Display()
            code = d.keysym_to_keycode(XK.XK_F9)
            for m in (0, X.LockMask, X.Mod2Mask, X.LockMask | X.Mod2Mask):
                d.screen().root.grab_key(code, m, True, X.GrabModeAsync, X.GrabModeAsync)
            d.sync()
            hot.append(d)
            time.sleep(0.5)
        for _ in range(4):
            tap('F9')
        n = 0

        def count():
            nonlocal n
            while hot[0].pending_events():
                n += hot[0].next_event().type == X.KeyPress
            return n >= 4
        until(count, 1)
        return n

    grabs = {
        'none': lambda: 0,
        'launcher': lambda: grab('Return', list('run')),
        'escape': lambda: grab('Escape', list('abcdefghijkl')),
        'three': lambda: sum(grab(e, list('ab')) for e in ('Return', 'Escape', 'Return')),
        'killed': lambda: grab('killed', list('run')),
        'locker': lambda: grab('Return', list('pass'), pointer=True),
        'hotkey': hot_key,
    }

    def same():
        when = typed('n')[1]
        return main_, main_.window('New', (120, 160, 300, 200), when)

    def other_():
        other.activate(windows['Other'], typed('Return')[1])
        return None, None

    def untimed():
        typed('n')
        return quick, quick.window('New', (120, 160, 300, 200))

    def held():
        when = typed('n')[1]
        time.sleep(0.2)
        typed('m')
        return quick, quick.window('New', (120, 160, 300, 200), when)

    def refused():
        when = typed('n')[1]
        time.sleep(0.2)
        typed('m')
        other.activate(windows['Other'], when)
        return None, None

    whats = {'same': same, 'other': other_, 'untimed': untimed, 'held': held, 'refused': refused}
    only = [g for g in os.environ.get('AFTER_GRABS', '').split(',') if g]
    for name, use in grabs.items():
        if only and name not in only:
            continue
        got = []
        for what, do in whats.items():
            click()
            got.append(use())
            p, w = do()
            time.sleep(0.6)
            print('row', name, what, typed('x')[0], flush=True)
            if w is not None:
                w.destroy()
                p.d.sync()
                time.sleep(0.3)
        print('keys', name, *got, flush=True)
    inp.close()


if __name__ == '__main__':
    main()
