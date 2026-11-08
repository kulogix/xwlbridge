#!/usr/bin/env python3
"""x_focus_wait.py: wait (bounded) until an X window or one of its children has the keyboard focus, for
run_inhibit_grant.sh's probe(). Needs python3-xlib.

  x_focus_wait.py WINDOW TIMEOUT_MS LABEL

WINDOW is an X id (0x...). The focus is read on the keyboard the probe window's own client uses: its
XIGetClientPointer, the master pointer with that device id, and that pointer's attachment (the keyboard), then
XIGetFocus on it. That is the Virtual core keyboard on R and the bridge's reverse master keyboard on B
(GetInputFocus would read the core keyboard, which the bridge keeps on its own window in -showwindows). If the
client has no pointer or no paired keyboard, it falls back to GetInputFocus and says so. Prints
"LABEL: waiting up to TIMEOUT ms for the window 0x... to have the focus of keyboard N 'name' ..." first, then
"LABEL: the window 0x... has the keyboard focus after N ms" (exit 0) or "LABEL: the window 0x... did not have the
keyboard focus after TIMEOUT ms (focus 0x...)" (exit 1). A focused child counts when the focus window's ancestor
chain contains WINDOW.
SPDX-License-Identifier: MIT
"""
import sys
import time

from Xlib import display, error
from Xlib.ext import xinput
from Xlib.protocol import rq


class GetClientPointer(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(45), rq.RequestLength(), rq.Window('window'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card8('set'), rq.Pad(1), rq.Card16('deviceid'), rq.Pad(20))


class XIGetFocus(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(50), rq.RequestLength(),
                         xinput.DEVICEID('deviceid'), rq.Pad(2))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card32('focus'), rq.Pad(20))


wid = int(sys.argv[1], 0)
timeout_ms = int(sys.argv[2])
label = sys.argv[3] if len(sys.argv) > 3 else 'x_focus_wait'

d = display.Display()
root_id = d.screen().root.id
d.xinput_query_version()
opcode = d.query_extension('XInputExtension').major_opcode


def client_keyboard():
    """(deviceid, name) of the keyboard paired with this window's client pointer, or None."""
    try:
        cp = GetClientPointer(display=d.display, opcode=opcode, window=wid)
        if not cp.set:
            return None
        masters = d.xinput_query_device(xinput.AllMasterDevices).devices
        ptr = next((dev for dev in masters if dev.deviceid == cp.deviceid), None)
        if ptr is None or not ptr.attachment:
            return None
        kb = ptr.attachment
        name = next((dev.name for dev in d.xinput_query_device(xinput.AllDevices).devices
                     if dev.deviceid == kb), '')
        return kb, name
    except error.XError:
        return None


kb = client_keyboard()


def focus_id():
    if kb is not None:
        return XIGetFocus(display=d.display, opcode=opcode, deviceid=kb[0]).focus
    f = d.get_input_focus().focus
    return f if isinstance(f, int) else f.id


def has_focus(fid):
    if fid in (0, 1):
        return False
    if fid == wid:
        return True
    try:
        w = d.create_resource_object('window', fid)
        for _ in range(64):
            parent = w.query_tree().parent
            pid = parent if isinstance(parent, int) else parent.id
            if pid == wid:
                return True
            if pid == root_id or pid == 0:
                break
            w = d.create_resource_object('window', pid)
    except error.XError:
        pass
    return False


if kb is not None:
    print(f'{label}: waiting up to {timeout_ms} ms for the window {hex(wid)} to have the focus of keyboard '
          f'{kb[0]} {kb[1]!r} (paired with its client\'s ClientPointer)', flush=True)
else:
    print(f'{label}: waiting up to {timeout_ms} ms for the window {hex(wid)} to have the keyboard focus '
          f'(no paired keyboard found: reading GetInputFocus)', flush=True)
t0 = time.monotonic()
fid = 0
while True:
    fid = focus_id()
    if has_focus(fid):
        print(f'{label}: the window {hex(wid)} has the keyboard focus after '
              f'{int((time.monotonic() - t0) * 1000)} ms', flush=True)
        sys.exit(0)
    if (time.monotonic() - t0) * 1000 >= timeout_ms:
        print(f'{label}: the window {hex(wid)} did not have the keyboard focus after {timeout_ms} ms '
              f'(focus {hex(fid)})', flush=True)
        sys.exit(1)
    time.sleep(0.05)
