#!/usr/bin/env python3
"""Clients whose ClientPointer stays the core pointer on B, for run_grabs.sh.

As xprop/xwininfo/xkill ("click to select a window"), slop/rofi and dmenu are:
- no-window: maps no window; GrabPointer (owner_events false and true), XIGrabDevice on its own
  ClientPointer, and whether a real click from ct_input.py on a helper X window reaches it;
- override: maps only an override-redirect window (reverse.rs gives the reverse master only to a
  client that creates a top-level that is not override-redirect), the same pointer grabs, its
  XIGetClientPointer read after the window is mapped, then GrabKeyboard and a real key 'a':
  "override key presses P releases R helper H";
- dmenu: no window at all, GrabKeyboard on the root after the helper was clicked, a real 'a'
  ("dmenu key presses P releases R helper H"), then after its UngrabKeyboard a real 'b' reaches
  the helper ("dmenu after presses P helper H", P the old grabber's);
- steal: rofi -steal-focus: an override-redirect window, GrabKeyboard on the root, the focus set
  to its own window, UngrabKeyboard within 200 ms and the focus put back as rofi does; a real 'c'
  afterwards reaches the helper ("steal after presses P helper H");
- shift: Shift_L held across the grab's start (pressed while the helper has the keyboard, then
  the grab, then 'a' and 'b'): the keysyms of the grab's KeyPress events ("shift keysyms A B");
- held: a key held 1500 ms in the grab: its KeyPress count with the repeats ("held presses N").
The helper window belongs to another client and is the click target on both displays (Xwayland
gets no pointer events over Wayland-native surfaces); the override-redirect windows are placed
clear of it, at the screen's bottom left.

The shell clicks the helper after "<kind> ready" (no-window, override; printed once the grabs are
armed) or "<kind> armed", sends a key after "<kind> key armed", and touches the marker files
("<stop>.<kind>", "<stop>.<kind>.key", ...); the shift and held clients touch "<stop>.shift.armed"
and "<stop>.held.armed" themselves, which ct_input.py waits for.
SPDX-License-Identifier: MIT
"""
import os
import sys
import time

from Xlib import X, XK, display
from Xlib.ext import xinput
from Xlib.protocol import rq


class GetClientPointer(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(45), rq.RequestLength(), rq.Window('window'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card8('set'), rq.Pad(1), rq.Card16('deviceid'), rq.Pad(20))


def wait_event(d, kind, window, timeout=10.0):
    end = time.time() + timeout
    while time.time() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type == kind and getattr(e, 'window', None) == window:
                return True
        time.sleep(0.01)
    return False


def wait_for(path, timeout):
    end = time.time() + timeout
    while time.time() < end:
        if os.path.exists(path):
            return True
        time.sleep(0.02)
    return False


def focus_id(d):
    f = d.get_input_focus().focus
    return f if isinstance(f, int) else f.id


def wait_focus(d, w, timeout=30.0):
    end = time.time() + timeout
    asked = False
    while time.time() < end:
        if focus_id(d) == w.id:
            return True
        while d.pending_events():
            e = d.next_event()
            if e.type == X.FocusIn and getattr(e, 'window', None) == w:
                return True
        if not asked and time.time() > end - timeout + 1.0:
            try:
                w.set_input_focus(X.RevertToParent, X.CurrentTime)
                d.sync()
            except Exception:
                pass
            asked = True
        time.sleep(0.02)
    return False


def drain(d, secs):
    got = []
    end = time.time() + secs
    while time.time() < end:
        while d.pending_events():
            got.append(d.next_event())
        time.sleep(0.01)
    return got


def wait_presses(d, marker, kind, timeout=25):
    """Collect ButtonPress events until the shell's marker, reporting the first promptly."""
    presses = []
    seen = False
    end = time.time() + timeout
    while time.time() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type == X.ButtonPress:
                presses.append(e)
                if not seen:
                    print(f'{kind} press seen', flush=True)
                    seen = True
        if os.path.exists(marker):
            break
        time.sleep(0.01)
    presses += [e for e in drain(d, 0.7) if e.type == X.ButtonPress]
    return presses


def touch(path):
    with open(path, 'w'):
        pass


def cursor_for(d):
    f = d.open_font('cursor')
    return f.create_glyph_cursor(f, 68, 69, (0, 0, 0), (65535, 65535, 65535))


def client_pointer(gd):
    xi = gd.query_extension('XInputExtension').major_opcode
    return GetClientPointer(display=gd.display, opcode=xi, window=0)


def override_window(gd, groot, mask=0):
    """An override-redirect window at the screen's bottom left, clear of the helper."""
    ds = gd.screen()
    w = groot.create_window(10, ds.height_in_pixels - 110, 120, 100, 0, ds.root_depth, X.InputOutput,
                            X.CopyFromParent, background_pixel=ds.black_pixel,
                            override_redirect=True, event_mask=mask | X.StructureNotifyMask)
    w.map()
    return w


def kinds(events, kind):
    return [e for e in events if e.type == kind]


def main():
    stop = sys.argv[1]
    helper_d = display.Display()
    helper_d.xinput_query_version()
    s = helper_d.screen()
    root = s.root
    hw = root.create_window(100, 100, 320, 220, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                            background_pixel=s.white_pixel,
                            event_mask=X.ButtonPressMask | X.ButtonReleaseMask | X.KeyPressMask
                            | X.KeyReleaseMask | X.StructureNotifyMask | X.FocusChangeMask)
    hw.set_wm_name('grab-helper')
    hw.map()
    helper_d.sync()
    if not wait_focus(helper_d, hw):
        print('helper not focused', flush=True)
        return 1
    t = root.translate_coords(hw, 0, 0)
    g = hw.get_geometry()
    print(f'helper {t.x} {t.y} {g.width} {g.height}', flush=True)
    print(f'helper-window {hex(hw.id)}', flush=True)

    def helper_presses(secs=0.2):
        return len(kinds(drain(helper_d, secs), X.KeyPress))

    def grab_keyboard(gd, groot):
        st = groot.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
        gd.sync()
        return st

    def ungrab_keyboard(gd):
        gd.ungrab_keyboard(X.CurrentTime)
        gd.sync()

    def run(kind, make_window, keyboard=False):
        gd = display.Display()
        gd.xinput_query_version()
        groot = gd.screen().root
        win = make_window(gd, groot)
        gd.sync()
        if win is not None:
            # an override-redirect window is not focused by the window manager
            if not wait_event(gd, X.MapNotify, win):
                print(f'{kind} not mapped', flush=True)
                return
        time.sleep(0.3)
        # after the window is mapped: what the client has once it exists on the display
        cp = client_pointer(gd)
        print(f'{kind} clientpointer {cp.deviceid} set {cp.set}', flush=True)
        for owner in (False, True):
            st = groot.grab_pointer(owner, X.ButtonPressMask | X.ButtonReleaseMask | X.PointerMotionMask,
                                    X.GrabModeAsync, X.GrabModeAsync, X.NONE, cursor_for(gd),
                                    X.CurrentTime)
            gd.sync()
            print(f'{kind} GrabPointer owner_events={int(owner)} status={st}', flush=True)
            if st == X.GrabSuccess:
                gd.ungrab_pointer(X.CurrentTime)
                gd.sync()
        r = groot.xinput_grab_device(cp.deviceid, X.CurrentTime, X.GrabModeAsync, X.GrabModeAsync,
                                     False, xinput.ButtonPressMask | xinput.ButtonReleaseMask)
        gd.sync()
        print(f'{kind} XIGrabDevice device={cp.deviceid} status={r.status}', flush=True)
        if r.status == 0:
            gd.xinput_ungrab_device(cp.deviceid, X.CurrentTime)
            gd.sync()
        st = groot.grab_pointer(False, X.ButtonPressMask | X.ButtonReleaseMask | X.PointerMotionMask,
                                X.GrabModeAsync, X.GrabModeAsync, X.NONE, cursor_for(gd), X.CurrentTime)
        gd.sync()
        print(f'{kind} armed status={st}', flush=True)
        print(f'{kind} ready', flush=True)
        presses = wait_presses(gd, f'{stop}.{kind}', kind)
        # a retried click can deliver a late first press as well: the check is that the real click arrived
        print(f'{kind} click presses {min(len(presses), 1)}', flush=True)
        if st == X.GrabSuccess:
            gd.ungrab_pointer(X.CurrentTime)
            gd.sync()
        if keyboard:
            drain(helper_d, 0.1)
            kst = grab_keyboard(gd, groot)
            print(f'{kind} GrabKeyboard status={kst}', flush=True)
            print(f'{kind} key armed', flush=True)
            wait_for(f'{stop}.{kind}.key', 25)
            got = drain(gd, 0.7)
            print(f'{kind} key presses {len(kinds(got, X.KeyPress))} releases '
                  f'{len(kinds(got, X.KeyRelease))} helper {helper_presses()}', flush=True)
            if kst == X.GrabSuccess:
                ungrab_keyboard(gd)
        gd.close()

    def dmenu():
        """No window at all: GrabKeyboard on the root once the helper has the keyboard."""
        gd = display.Display()
        groot = gd.screen().root
        print('dmenu armed', flush=True)
        wait_for(f'{stop}.dmenu', 25)
        drain(helper_d, 0.1)
        kst = grab_keyboard(gd, groot)
        print(f'dmenu GrabKeyboard status={kst}', flush=True)
        print('dmenu key armed', flush=True)
        wait_for(f'{stop}.dmenu.key', 25)
        got = drain(gd, 0.7)
        print(f'dmenu key presses {len(kinds(got, X.KeyPress))} releases {len(kinds(got, X.KeyRelease))} '
              f'helper {helper_presses()}', flush=True)
        ungrab_keyboard(gd)
        print('dmenu ungrabbed', flush=True)
        wait_for(f'{stop}.dmenu.after', 25)
        got = drain(gd, 0.7)
        print(f'dmenu after presses {len(kinds(got, X.KeyPress))} helper {helper_presses()}', flush=True)
        gd.close()

    def steal():
        """rofi -steal-focus: grab, take the focus, let go within 200 ms, put the focus back."""
        gd = display.Display()
        groot = gd.screen().root
        own = override_window(gd, groot, X.KeyPressMask | X.KeyReleaseMask)
        gd.sync()
        print('steal armed', flush=True)
        wait_for(f'{stop}.steal', 25)
        drain(helper_d, 0.1)
        kst = grab_keyboard(gd, groot)
        saved = gd.get_input_focus().focus
        own.set_input_focus(X.RevertToParent, X.CurrentTime)
        gd.sync()
        time.sleep(0.15)
        ungrab_keyboard(gd)
        gd.set_input_focus(saved, X.RevertToPointerRoot, X.CurrentTime)
        gd.sync()
        print(f'steal GrabKeyboard status={kst}', flush=True)
        print('steal key armed', flush=True)
        wait_for(f'{stop}.steal.key', 25)
        got = drain(gd, 0.7)
        print(f'steal after presses {len(kinds(got, X.KeyPress))} helper {helper_presses()}', flush=True)
        gd.close()

    def shift():
        """Shift_L goes down while the helper has the keyboard; then the grab; then a and b."""
        gd = display.Display()
        groot = gd.screen().root
        drain(helper_d, 0.1)
        print('shift ready', flush=True)
        end = time.time() + 25
        while time.time() < end and not kinds(drain(helper_d, 0.05), X.KeyPress):
            pass
        kst = grab_keyboard(gd, groot)
        print(f'shift GrabKeyboard status={kst}', flush=True)
        touch(f'{stop}.shift.armed')
        wait_for(f'{stop}.shift.done', 25)
        presses = kinds(drain(gd, 0.5), X.KeyPress)
        syms = []
        for e in presses:
            sym = gd.keycode_to_keysym(e.detail, 1 if e.state & X.ShiftMask else 0)
            syms.append(XK.keysym_to_string(sym) or hex(sym))
        print(f'shift keysyms {" ".join(syms)}', flush=True)
        ungrab_keyboard(gd)
        gd.close()

    def held():
        """A key held 1500 ms in the grab: the KeyPress events, the first one and its repeats."""
        gd = display.Display()
        groot = gd.screen().root
        kst = grab_keyboard(gd, groot)
        print(f'held GrabKeyboard status={kst}', flush=True)
        touch(f'{stop}.held.armed')
        wait_for(f'{stop}.held.done', 25)
        presses = kinds(drain(gd, 0.5), X.KeyPress)
        print(f'held presses {len(presses)}', flush=True)
        ungrab_keyboard(gd)
        gd.close()

    def no_window(_gd, _groot):
        return None

    run('no-window', no_window)
    run('override', override_window, keyboard=True)
    dmenu()
    steal()
    shift()
    held()
    while not os.path.exists(stop):
        time.sleep(0.05)
    return 0


if __name__ == '__main__':
    sys.exit(main())
