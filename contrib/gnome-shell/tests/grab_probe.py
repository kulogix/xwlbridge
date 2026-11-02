#!/usr/bin/env python3
"""An X window for run_grab_policy.sh: its WM_CLASS given byte for byte (or none), optionally announcing that its
keyboard grabs may take the desktop's shortcuts (the _XWAYLAND_MAY_GRAB_KEYBOARD ClientMessage SDL 3 sends to the
root before XGrabKeyboard), then an active keyboard grab held for a second.

  grab_probe.py --title T --stop FILE [--class-hex HEX] [--class-type STRING|UTF8_STRING]
                [--announce FORMAT:BYTE ...] [--announce-before-map] [--to-user-time-window]
                [--self-user-time-window] [--named-by-other] [--remap] [--grab] [--hold]
                [--grab-gap MS] [--id-offset N] [--override-redirect]

--announce 32:0 sends format 32 with byte 0 of the data set to 1 (l[0] = 1, as SDL does); 32:none sends all zero;
8:5 sends format 8 with byte 5 set; 16:7 format 16 with byte 7 set. Several are sent in order.
--to-user-time-window sends them to the window's _NET_WM_USER_TIME_WINDOW (an unmapped child, as GTK 3 has it);
--self-user-time-window names the window itself as its _NET_WM_USER_TIME_WINDOW; --named-by-other maps a second
toplevel, once the window is mapped, that names the window as its _NET_WM_USER_TIME_WINDOW. --id-offset N takes N
resource ids first, so that the window's XID is the client's base + N. --override-redirect makes the window
override-redirect (a menu's kind), after a managed toplevel of the same client (its owner, mapped first, at XID
base + N), and places it over that owner where the desktop put it (GNOME dismisses a popup outside its parent).
--hold keeps the grab until --stop exists (otherwise one second). --grab-gap MS waits that long after the
announcements before the grab (default 300; 0 announces right before it, as SDL 3). Prints "window 0x..." once
mapped, "grab N" (the GrabKeyboard status) after the grab, and "key <keysym>" for every KeyPress it receives.
SPDX-License-Identifier: MIT
"""
import argparse
import os
import struct
import sys
import time

from Xlib import X, XK, Xatom, display
from Xlib.protocol import event


def wait_event(d, kind, window, timeout=5.0):
    end = time.time() + timeout
    while time.time() < end:
        while d.pending_events():
            e = d.next_event()
            if e.type == kind and e.window.id == window.id:
                return True
        time.sleep(0.01)
    return False


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--title', required=True)
    ap.add_argument('--stop', required=True)
    ap.add_argument('--class-hex')
    ap.add_argument('--class-type', default='STRING')
    ap.add_argument('--announce', action='append', default=[])
    ap.add_argument('--announce-before-map', action='store_true')
    ap.add_argument('--to-user-time-window', action='store_true')
    ap.add_argument('--self-user-time-window', action='store_true')
    ap.add_argument('--named-by-other', action='store_true')
    ap.add_argument('--remap', action='store_true')
    ap.add_argument('--grab', action='store_true')
    ap.add_argument('--hold', action='store_true')
    ap.add_argument('--grab-gap', type=int, default=300)
    ap.add_argument('--id-offset', type=int, default=0)
    ap.add_argument('--override-redirect', action='store_true')
    a = ap.parse_args()

    d = display.Display()
    root = d.screen().root
    for _ in range(a.id_offset):
        root.create_pixmap(1, 1, d.screen().root_depth)
    geometry = (40, 40, 320, 200)
    if a.override_redirect:
        # the owner: the bridge shows an override-redirect window as a popup of a shown window of its client
        owner = root.create_window(40, 300, 300, 200, 0, d.screen().root_depth, X.InputOutput, X.CopyFromParent,
                                   background_pixel=d.screen().white_pixel, event_mask=X.StructureNotifyMask)
        owner.set_wm_name(a.title + '-owner')
        owner.change_property(Xatom.WM_CLASS, Xatom.STRING, 8, b'owner\0Owner\0')
        owner.map()
        d.sync()
        if not wait_event(d, X.MapNotify, owner):
            print('owner not mapped', flush=True)
            return 1
        # where the desktop put it, once settled (the bridge moves the X window where GNOME shows it)
        time.sleep(1.0)
        at = None
        for _ in range(25):
            time.sleep(0.2)
            t = root.translate_coords(owner, 0, 0)
            if (t.x, t.y) == at:
                break
            at = (t.x, t.y)
        print(f'owner {hex(owner.id)} at {at[0]},{at[1]}', flush=True)
        geometry = (at[0] + 20, at[1] + 20, 200, 120)
    w = root.create_window(*geometry, 0, d.screen().root_depth, X.InputOutput, X.CopyFromParent,
                           background_pixel=d.screen().white_pixel, event_mask=X.StructureNotifyMask,
                           **({'override_redirect': True} if a.override_redirect else {}))
    w.set_wm_name(a.title)
    w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, a.title.encode())
    if a.class_hex is not None:
        w.change_property(Xatom.WM_CLASS, d.intern_atom(a.class_type), 8, bytes.fromhex(a.class_hex))
    target = w
    if a.to_user_time_window:
        # GTK 3's kind: an unmapped child of the toplevel holds _NET_WM_USER_TIME
        utw = w.create_window(-1, -1, 1, 1, 0, X.CopyFromParent, X.InputOutput, X.CopyFromParent)
        w.change_property(d.intern_atom('_NET_WM_USER_TIME_WINDOW'), Xatom.WINDOW, 32, [utw.id])
        target = utw
    if a.self_user_time_window:
        w.change_property(d.intern_atom('_NET_WM_USER_TIME_WINDOW'), Xatom.WINDOW, 32, [w.id])
    may = d.intern_atom('_XWAYLAND_MAY_GRAB_KEYBOARD')

    def announce(spec):
        fmt, byte = spec.split(':')
        fmt = int(fmt)
        raw = bytearray(20)
        if byte != 'none':
            raw[int(byte)] = 1
        if fmt == 8:
            data = (8, bytes(raw))
        elif fmt == 16:
            data = (16, list(struct.unpack('<10H', bytes(raw))))
        else:
            data = (32, list(struct.unpack('<5I', bytes(raw))))
        ev = event.ClientMessage(window=target, client_type=may, data=data)
        root.send_event(ev, event_mask=X.SubstructureNotifyMask | X.SubstructureRedirectMask)
        d.sync()
        print(f'announced {spec} to {hex(target.id)}', flush=True)
        time.sleep(0.2)

    if a.announce_before_map:
        for spec in a.announce:
            announce(spec)
    w.map()
    d.sync()
    if not wait_event(d, X.MapNotify, w):
        print('not mapped', flush=True)
        return 1
    print(f'window {hex(w.id)}', flush=True)
    time.sleep(0.5)
    if a.named_by_other:
        other = root.create_window(400, 40, 200, 100, 0, d.screen().root_depth, X.InputOutput, X.CopyFromParent,
                                   background_pixel=d.screen().white_pixel, event_mask=X.StructureNotifyMask)
        other.set_wm_name(a.title + '-other')
        other.change_property(Xatom.WM_CLASS, Xatom.STRING, 8, b'other\0Other\0')
        other.change_property(d.intern_atom('_NET_WM_USER_TIME_WINDOW'), Xatom.WINDOW, 32, [w.id])
        other.map()
        d.sync()
        if not wait_event(d, X.MapNotify, other):
            print('other not mapped', flush=True)
            return 1
        print(f'other {hex(other.id)} names it as its user-time window', flush=True)
        time.sleep(0.5)
    if not a.announce_before_map:
        for spec in a.announce:
            announce(spec)
    if a.remap:
        w.unmap()
        d.sync()
        wait_event(d, X.UnmapNotify, w)
        time.sleep(0.3)
        w.map()
        d.sync()
        wait_event(d, X.MapNotify, w)
        print('remapped', flush=True)
        time.sleep(0.5)
    def keys():
        while d.pending_events():
            e = d.next_event()
            if e.type == X.KeyPress:
                ks = d.keycode_to_keysym(e.detail, 0)
                names = {
                    0xffe1: 'Shift_L', 0xffe2: 'Shift_R', 0xffe3: 'Control_L',
                    0xffe4: 'Control_R', 0xffe9: 'Alt_L', 0xffea: 'Alt_R',
                    0xffeb: 'Super_L', 0xffec: 'Super_R', 0xffe7: 'Meta_L',
                    0xffe8: 'Meta_R', 0xff1b: 'Escape', 0xff09: 'Tab',
                }
                print(f'key {names.get(ks) or XK.keysym_to_string(ks) or hex(ks)}', flush=True)

    if a.grab:
        if a.grab_gap:
            time.sleep(a.grab_gap / 1000.0)
        status = w.grab_keyboard(True, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
        d.sync()
        print(f'grab {status}', flush=True)
        if not a.hold:
            end = time.time() + 1.0
            while time.time() < end:
                keys()
                time.sleep(0.02)
            d.ungrab_keyboard(X.CurrentTime)
            d.sync()
    while not os.path.exists(a.stop):
        keys()
        time.sleep(0.05)
    if a.grab and a.hold:
        d.ungrab_keyboard(X.CurrentTime)
        d.sync()
    return 0


if __name__ == '__main__':
    sys.exit(main())
