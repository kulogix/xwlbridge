#!/usr/bin/env python3
"""An X client's grabs on a display, for run_grabs.sh: a mapped top-level that asks for
  GrabPointer (owner_events false and true), GrabKeyboard,
  XIGrabDevice on the core master pointer, the client's own pointer, the core master keyboard and the client's own
  keyboard, and a passive GrabButton that then waits for a real click (ct_input.py),
printing every status and the window the click reaches; then a GrabKeyboard that waits for a real key ("key armed",
the shell touches "<stop>.key"): "adopted key presses P releases R" (on B the client has the reverse master, so
this grab is of the reverse keyboard).
SPDX-License-Identifier: MIT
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


def wait_event(d, kind, window, timeout=5.0):
    end = time.time() + timeout
    while time.time() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type == kind and getattr(e, 'window', None) == window:
                return True
        time.sleep(0.01)
    return False


def focus_id(d):
    f = d.get_input_focus().focus
    return f if isinstance(f, int) else f.id


def wait_focus(d, w, timeout=30.0):
    """Wait until w has the keyboard focus, asking for it if the map did not."""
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


def main():
    stop = sys.argv[1]
    d = display.Display()
    xi = d.query_extension('XInputExtension').major_opcode
    d.xinput_query_version()
    s = d.screen()
    root = s.root
    title = 'client-grabs'
    w = root.create_window(80, 80, 360, 240, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=s.white_pixel,
                           event_mask=X.StructureNotifyMask | X.FocusChangeMask)
    w.set_wm_name(title)
    w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
    w.change_property(d.intern_atom('WM_CLASS'), d.intern_atom('STRING'), 8, b'client-grabs\0ClientGrabs\0')
    w.map()
    d.sync()
    if not wait_event(d, X.MapNotify, w):
        print('not mapped', flush=True)
        return 1
    print(f'window {hex(w.id)}', flush=True)
    if not wait_focus(d, w):
        print('not focused', flush=True)
        return 1
    t = root.translate_coords(w, 0, 0)
    g = w.get_geometry()
    print(f'geometry {t.x} {t.y} {g.width} {g.height}', flush=True)

    devices = d.xinput_query_device(xinput.AllDevices).devices
    for dev in devices:
        print(f'device {dev.deviceid} use {dev.use} name {dev.name!r}', flush=True)
    names = {dev.name: dev.deviceid for dev in devices}
    core_ptr = names.get('Virtual core pointer', 2)
    core_kbd = names.get('Virtual core keyboard', 3)
    cp = GetClientPointer(display=d.display, opcode=xi, window=w)
    print(f'clientpointer {cp.deviceid} set {cp.set}', flush=True)
    # the client's own pointer and its paired master keyboard: the reverse
    # master on B, the core master on R, under one label on both sides
    cp_name = next((dev.name for dev in devices if dev.deviceid == cp.deviceid), '')
    cp_kbd = names.get(cp_name.replace(' pointer', ' keyboard'))

    def ungrab_pointer():
        d.ungrab_pointer(X.CurrentTime)
        d.sync()

    def ungrab_keyboard():
        d.ungrab_keyboard(X.CurrentTime)
        d.sync()

    for owner in (False, True):
        st = w.grab_pointer(owner, X.ButtonPressMask | X.ButtonReleaseMask | X.PointerMotionMask,
                            X.GrabModeAsync, X.GrabModeAsync, w, X.NONE, X.CurrentTime)
        d.sync()
        print(f'GrabPointer owner_events={int(owner)} status={st}', flush=True)
        ungrab_pointer()
    st = w.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
    d.sync()
    print(f'GrabKeyboard status={st}', flush=True)
    ungrab_keyboard()

    def xi_grab(label, dev, mask):
        r = w.xinput_grab_device(dev, X.CurrentTime, X.GrabModeAsync, X.GrabModeAsync, False, mask)
        d.sync()
        print(f'XIGrabDevice {label} device={dev} status={r.status}', flush=True)
        d.xinput_ungrab_device(dev, X.CurrentTime)
        d.sync()

    xi_grab('core-pointer', core_ptr, xinput.ButtonPressMask | xinput.ButtonReleaseMask)
    xi_grab('client-pointer', cp.deviceid, xinput.ButtonPressMask | xinput.ButtonReleaseMask)
    xi_grab('core-keyboard', core_kbd, xinput.KeyPressMask | xinput.KeyReleaseMask)
    if cp_kbd is not None:
        xi_grab('client-keyboard', cp_kbd, xinput.KeyPressMask | xinput.KeyReleaseMask)

    w.grab_button(1, X.AnyModifier, False, X.ButtonPressMask | X.ButtonReleaseMask,
                  X.GrabModeAsync, X.GrabModeAsync, X.NONE, X.NONE)
    d.sync()
    print('passive armed', flush=True)
    print('ready focus=1 passive=armed', flush=True)
    end = time.time() + 15
    got = []
    while time.time() < end and len(got) < 2:
        while d.pending_events():
            e = d.next_event()
            if e.type in (X.ButtonPress, X.ButtonRelease):
                got.append((e.type, e.window.id, e.detail))
                kind = 'press' if e.type == X.ButtonPress else 'release'
                print(f'passive {kind} window {hex(e.window.id)} button {e.detail}', flush=True)
        time.sleep(0.01)
    print(f'passive events {len(got)}', flush=True)
    w.ungrab_button(1, X.AnyModifier)
    d.sync()
    while d.pending_events():
        d.next_event()
    st = w.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
    d.sync()
    print(f'key armed status={st}', flush=True)
    end = time.time() + 25
    while time.time() < end and not os.path.exists(stop + '.key'):
        time.sleep(0.02)
    keys = []
    end = time.time() + 0.7
    while time.time() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type in (X.KeyPress, X.KeyRelease):
                keys.append(e.type)
        time.sleep(0.01)
    print(f'adopted key presses {keys.count(X.KeyPress)} releases {keys.count(X.KeyRelease)}', flush=True)
    ungrab_keyboard()
    while not os.path.exists(stop):
        while d.pending_events():
            d.next_event()
        time.sleep(0.05)
    return 0


if __name__ == '__main__':
    sys.exit(main())
