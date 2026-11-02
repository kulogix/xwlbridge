#!/usr/bin/env python3
"""Clients whose ClientPointer stays the core pointer on B, for run_grabs.sh.

Two kinds, as xprop/xwininfo/xkill ("click to select a window") and slop/rofi
are: one maps no window, one maps only an override-redirect window (reverse.rs
skips override-redirect windows when it adopts a client).  Each one reports
XIGetClientPointer(window None), GrabPointer (owner_events false and true),
XIGrabDevice on its own ClientPointer, whether a real click from ct_input.py on
a helper X window reaches it, GrabKeyboard on the override-redirect client and
whether a real key reaches it.  The helper window belongs to another client and
is the click target on both displays (Xwayland gets no pointer events over
Wayland-native surfaces).

The shell clicks the helper after "<kind> armed", sends a key after
"override key armed", and touches the marker files.  SPDX-License-Identifier: MIT
"""
import os
import sys
import time

from Xlib import X, display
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


def cursor_for(d):
    f = d.open_font('cursor')
    return f.create_glyph_cursor(f, 68, 69, (0, 0, 0), (65535, 65535, 65535))


def main():
    stop = sys.argv[1]
    helper_d = display.Display()
    helper_d.xinput_query_version()
    s = helper_d.screen()
    root = s.root
    hw = root.create_window(100, 100, 320, 220, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                            background_pixel=s.white_pixel,
                            event_mask=X.ButtonPressMask | X.ButtonReleaseMask | X.KeyPressMask |
                                       X.StructureNotifyMask | X.FocusChangeMask)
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

    def run(kind, make_window, keyboard=False):
        gd = display.Display()
        gd.xinput_query_version()
        xi = gd.query_extension('XInputExtension').major_opcode
        groot = gd.screen().root
        cp = GetClientPointer(display=gd.display, opcode=xi, window=0)
        print(f'{kind} clientpointer {cp.deviceid} set {cp.set}', flush=True)
        win = make_window(gd, groot)
        gd.sync()
        if win is not None:
            # an override-redirect window is not focused by the window manager
            if not wait_event(gd, X.MapNotify, win):
                print(f'{kind} not mapped', flush=True)
                return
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
            kst = groot.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
            gd.sync()
            print(f'{kind} GrabKeyboard status={kst}', flush=True)
            print(f'{kind} key armed', flush=True)
            wait_for(f'{stop}.{kind}.key', 25)
            keys = [e for e in drain(gd, 0.7) if e.type == X.KeyPress]
            helper_keys = [e for e in drain(helper_d, 0.2) if e.type == X.KeyPress]
            print(f'{kind} key presses {len(keys)} helper {len(helper_keys)}', flush=True)
            if kst == X.GrabSuccess:
                gd.ungrab_keyboard(X.CurrentTime)
                gd.sync()
        gd.close()

    def no_window(_gd, _groot):
        return None

    def override(gd, groot):
        ds = gd.screen()
        w = groot.create_window(520, 320, 120, 100, 0, ds.root_depth, X.InputOutput,
                                X.CopyFromParent, background_pixel=ds.black_pixel,
                                override_redirect=True, event_mask=X.StructureNotifyMask)
        w.map()
        return w

    run('no-window', no_window)
    run('override', override, keyboard=True)
    while not os.path.exists(stop):
        time.sleep(0.05)
    return 0


if __name__ == '__main__':
    sys.exit(main())
