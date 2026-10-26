#!/usr/bin/env python3
# An X client that makes every request the bridge reads as a window-manager fact (RECORD), for run_record_facts.sh.
# SPDX-License-Identifier: MIT
#
#   record_facts_probe.py [TRIGGER_FILE]
#   record_facts_probe.py wake BRIDGE_LOG
#
# Maps a top-level titled "factprobe" (-showwindows shows it and adopts this client onto the reverse master), waits
# until its core keyboard is the reverse master's and for TRIGGER_FILE (if given) to exist, then makes these
# requests in this order, 50 ms apart, and exits:
#   GrabKeyboard (on its window; the reply status is printed), UngrabKeyboard, GrabKeyboard on an unmapped window
#   (NotViewable), GrabPointer confined to its window, ChangeActivePointerGrab, UngrabPointer, GrabButton,
#   UngrabButton, GrabKey F9 on the root, UngrabKey, WarpPointer, SendEvent of an XdndStatus ClientMessage,
#   SendEvents of XIM's client messages as an input method sends them (an _XIM_PROTOCOL XIM_COMMIT of "pw" in
#   format 8, an _XIM_PROTOCOL notification in format 32, an _XIM_MOREDATA part: no facts, they carry what is
#   typed), SendEvent of a synthetic KeyPress (no fact: never input events), ForceScreenSaver Reset,
#   XIWarpPointer of its pointer, XIGrabDevice on its keyboard (status printed), XIUngrabDevice, XIPassiveGrabDevice F9 on the root,
#   XIPassiveUngrabDevice, XFixesHideCursor, XFixesShowCursor, ScreenSaverSuspend on and off, and one Suspend of the
#   wrong length (a BadLength: no fact).
# Prints "base 0x..." (its resource base: the facts' client), "keyboard <id> <name>", "pointer <id>",
# "xdndstatus <atom>", "xim <_XIM_PROTOCOL atom> <_XIM_MOREDATA atom>", one "sent <request>" line per request and
# "done".
#
# "wake": the facts' eventfd, end to end. A client with no shown window (so the -showwindows thread gets no X events
# for it) makes GrabKeyboard on an unmapped window ten times, 200-700 ms apart; its NotViewable reply is output, so
# RECORD reports the grab at once, and only the eventfd can wake the -showwindows thread for it (else it waits for
# its poll timeout, 1 s). Prints "wake <ms> ..." (the time from each grab's reply until its "record fact:" line is in
# BRIDGE_LOG) and "done".
import os
import sys
import time

from Xlib import X, display, protocol
from Xlib.ext import xinput
from Xlib.protocol import rq

XKB_USE_CORE_KBD = 0x100


class UseExtension(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(0), rq.RequestLength(),
                         rq.Card16('wanted_major'), rq.Card16('wanted_minor'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Bool('supported'), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card16('server_major'), rq.Card16('server_minor'), rq.Pad(20))


class GetState(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(4), rq.RequestLength(),
                         rq.Card16('device_spec'), rq.Pad(2))
    _reply = rq.Struct(rq.ReplyCode(), rq.Card8('device_id'), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Pad(24))


class XIWarpPointer(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(41), rq.RequestLength(),
                         rq.Window('src_win'), rq.Window('dst_win'), rq.Int32('src_x'), rq.Int32('src_y'),
                         rq.Card16('src_width'), rq.Card16('src_height'), rq.Int32('dst_x'), rq.Int32('dst_y'),
                         rq.Card16('deviceid'), rq.Pad(2))


class Suspend(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(5), rq.RequestLength(), rq.Card32('suspend'))


class SuspendTooLong(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(5), rq.RequestLength(), rq.Card32('suspend'), rq.Pad(4))


def wake(log):
    d = display.Display()
    base = d.display.info.resource_id_base
    s = d.screen()
    w = s.root.create_window(0, 0, 10, 10, 0, s.root_depth)
    d.sync()
    time.sleep(1)
    line = f'record fact: GrabKeyboard client {base:#x} '

    def logged():
        with open(log, errors='replace') as f:
            return sum(1 for l in f if line in l and l.rstrip().endswith(': NotViewable'))

    took = []
    for i in range(10):
        n = logged()
        # (no grab, no focus change: nobody gets an event for it)
        r = w.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
        t0 = time.monotonic()
        if r != X.GrabNotViewable:
            sys.exit(f'record_facts_probe: GrabKeyboard on an unmapped window: status {r}')
        while logged() == n and time.monotonic() - t0 < 3:
            time.sleep(0.001)
        took.append((time.monotonic() - t0) * 1000)
        time.sleep(0.2 + (i % 6) * 0.1)
    print('wake ' + ' '.join(f'{t:.1f}' for t in took), flush=True)
    d.close()
    print('done', flush=True)


def main():
    if len(sys.argv) > 2 and sys.argv[1] == 'wake':
        return wake(sys.argv[2])
    trigger = sys.argv[1] if len(sys.argv) > 1 else None
    d = display.Display()
    xkb = d.query_extension('XKEYBOARD').major_opcode
    if not UseExtension(display=d.display, opcode=xkb, wanted_major=1, wanted_minor=0).supported:
        sys.exit('record_facts_probe: no XKB')
    xi = d.query_extension('XInputExtension').major_opcode
    saver = d.query_extension('MIT-SCREEN-SAVER').major_opcode
    d.xinput_query_version()
    d.xfixes_query_version()
    print(f'base {d.display.info.resource_id_base:#x}', flush=True)

    def keyboard():
        dev = GetState(display=d.display, opcode=xkb, device_spec=XKB_USE_CORE_KBD).device_id
        name = next((i.name for i in d.xinput_query_device(dev).devices if i.deviceid == dev), '?')
        return dev, name

    s = d.screen()
    root = s.root
    w = root.create_window(40, 40, 240, 120, 0, s.root_depth, background_pixel=s.white_pixel,
                           event_mask=X.StructureNotifyMask)
    w.set_wm_name('factprobe')
    unmapped = root.create_window(0, 0, 10, 10, 0, s.root_depth)
    w.map()
    d.sync()
    for _ in range(100):
        if keyboard()[1].startswith('xwlbridge-reverse'):
            break
        time.sleep(0.05)
    kbd, name = keyboard()
    # the master pointer paired with it: this client's pointer
    ptr = next(i.attachment for i in d.xinput_query_device(kbd).devices if i.deviceid == kbd)
    print(f'keyboard {kbd} {name}', flush=True)
    print(f'pointer {ptr}', flush=True)
    if trigger:
        while not os.path.exists(trigger):
            time.sleep(0.05)
    f9 = d.keysym_to_keycode(0xffc6)
    xdnd_status = d.intern_atom('XdndStatus')
    print(f'xdndstatus {xdnd_status}', flush=True)
    xim, xim_more = d.intern_atom('_XIM_PROTOCOL'), d.intern_atom('_XIM_MOREDATA')
    print(f'xim {xim} {xim_more}', flush=True)

    def sent(what, extra=''):
        d.sync()
        print(f'sent {what}{extra}', flush=True)
        time.sleep(0.05)

    r = w.grab_keyboard(True, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
    sent('GrabKeyboard', f' status {r}')
    d.ungrab_keyboard(X.CurrentTime)
    sent('UngrabKeyboard')
    r = unmapped.grab_keyboard(False, X.GrabModeAsync, X.GrabModeAsync, X.CurrentTime)
    sent('GrabKeyboard', f' status {r}')
    r = w.grab_pointer(False, X.ButtonPressMask, X.GrabModeAsync, X.GrabModeAsync, w, X.NONE, X.CurrentTime)
    sent('GrabPointer', f' status {r}')
    d.change_active_pointer_grab(X.ButtonPressMask | X.ButtonReleaseMask, X.NONE, X.CurrentTime)
    sent('ChangeActivePointerGrab')
    d.ungrab_pointer(X.CurrentTime)
    sent('UngrabPointer')
    w.grab_button(3, X.AnyModifier, False, X.ButtonPressMask, X.GrabModeAsync, X.GrabModeAsync, X.NONE, X.NONE)
    sent('GrabButton')
    w.ungrab_button(3, X.AnyModifier)
    sent('UngrabButton')
    root.grab_key(f9, X.Mod4Mask, True, X.GrabModeAsync, X.GrabModeAsync)
    sent('GrabKey')
    root.ungrab_key(f9, X.Mod4Mask)
    sent('UngrabKey')
    root.warp_pointer(100, 80)
    sent('WarpPointer')
    cm = protocol.event.ClientMessage(window=w, client_type=xdnd_status, data=(32, [w.id, 1, 0, 0, 0]))
    w.send_event(cm, event_mask=0, propagate=False)
    sent('SendEvent(ClientMessage)')
    # XIM_COMMIT (major 63; imid 1, icid 1, XLookupChars, 2 bytes) of "pw", as IMdkit sends a short message
    commit = bytes([63, 0, 3, 0, 1, 0, 1, 0, 2, 0, 2, 0]) + b'pw' + bytes(6)
    for what, atom, data in [('_XIM_PROTOCOL', xim, (8, commit)), ('_XIM_PROTOCOL', xim, (32, [2, 32, xim, 0, 0])),
                             ('_XIM_MOREDATA', xim_more, (8, commit))]:
        w.send_event(protocol.event.ClientMessage(window=w, client_type=atom, data=data), event_mask=0, propagate=False)
        sent(f'SendEvent(ClientMessage {what} format {data[0]})')
    kp = protocol.event.KeyPress(time=X.CurrentTime, root=root, window=w, same_screen=1, child=X.NONE,
                                 root_x=1, root_y=1, event_x=1, event_y=1, state=0, detail=38)
    w.send_event(kp, event_mask=X.KeyPressMask, propagate=True)
    sent('SendEvent(KeyPress)')
    d.force_screen_saver(X.ScreenSaverReset)
    sent('ForceScreenSaver')
    XIWarpPointer(display=d.display, opcode=xi, src_win=0, dst_win=root, src_x=0, src_y=0, src_width=0,
                  src_height=0, dst_x=120 << 16, dst_y=90 << 16, deviceid=ptr)
    sent('XIWarpPointer')
    r = w.xinput_grab_device(kbd, X.CurrentTime, X.GrabModeAsync, X.GrabModeAsync, False, xinput.KeyPressMask)
    sent('XIGrabDevice', f' status {r.status}')
    d.xinput_ungrab_device(kbd, X.CurrentTime)
    sent('XIUngrabDevice')
    root.xinput_grab_keycode(kbd, X.CurrentTime, f9, xinput.GrabModeAsync, xinput.GrabModeAsync, False,
                             xinput.KeyPressMask, [0, X.Mod2Mask])
    sent('XIPassiveGrabDevice')
    root.xinput_ungrab_keycode(kbd, f9, [0, X.Mod2Mask])
    sent('XIPassiveUngrabDevice')
    w.xfixes_hide_cursor()
    sent('XFixesHideCursor')
    w.xfixes_show_cursor()
    sent('XFixesShowCursor')
    Suspend(display=d.display, opcode=saver, suspend=1)
    sent('ScreenSaverSuspend', ' on')
    Suspend(display=d.display, opcode=saver, suspend=0)
    sent('ScreenSaverSuspend', ' off')
    SuspendTooLong(display=d.display, opcode=saver, suspend=1)
    sent('ScreenSaverSuspend', ' of the wrong length')
    d.close()
    print('done', flush=True)


if __name__ == '__main__':
    main()
