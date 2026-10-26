#!/usr/bin/env python3
# An X client that rings bells, for run_bells.sh. SPDX-License-Identifier: MIT
#
#   bell_probe.py window|none core|xkb|xkb-eventonly COUNT INTERVAL_MS [TRIGGER_FILE]
#
# window: maps a top-level titled "bellprobe" first (the bridge's -showwindows adopts this client onto its reverse
# master at CreateNotify and shows the window), waits until its core keyboard is the reverse master keyboard, then
# for TRIGGER_FILE (if given) to exist. none: a client with no window (it stays on the virtual core keyboard).
# Then COUNT bells, INTERVAL_MS apart: core = the core Bell request (XBell); xkb = XkbBell on XkbUseCoreKbd with the
# window (xterm's and GTK's bell); xkb-eventonly = the same with eventOnly (XkbBellEvent: no server beep, the
# BellNotify only). Prints "keyboard <id> <name>" (the client's core keyboard, from XkbGetState) and "rang <n>".
import os
import sys
import time

from Xlib import X, display
from Xlib.ext import xinput
from Xlib.protocol import rq

XKB_USE_CORE_KBD = 0x100
XKB_DFLT_XI_CLASS = 0x300
XKB_DFLT_XI_ID = 0x400


class UseExtension(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(0), rq.RequestLength(),
                         rq.Card16('wanted_major'), rq.Card16('wanted_minor'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Bool('supported'), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card16('server_major'), rq.Card16('server_minor'), rq.Pad(20))


class Bell(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(3), rq.RequestLength(),
                         rq.Card16('device_spec'), rq.Card16('bell_class'), rq.Card16('bell_id'),
                         rq.Int8('percent'), rq.Bool('force_sound'), rq.Bool('event_only'), rq.Pad(1),
                         rq.Int16('pitch'), rq.Int16('duration'), rq.Pad(2),
                         rq.Card32('name'), rq.Card32('window'))


class GetState(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(4), rq.RequestLength(),
                         rq.Card16('device_spec'), rq.Pad(2))
    _reply = rq.Struct(rq.ReplyCode(), rq.Card8('device_id'), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Pad(24))


def main():
    where, kind, count, interval = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]) / 1000.0
    trigger = sys.argv[5] if len(sys.argv) > 5 else None
    d = display.Display()
    xkb = d.query_extension('XKEYBOARD').major_opcode
    if not UseExtension(display=d.display, opcode=xkb, wanted_major=1, wanted_minor=0).supported:
        sys.exit('bell_probe: no XKB')
    d.xinput_query_version()

    def keyboard():
        dev = GetState(display=d.display, opcode=xkb, device_spec=XKB_USE_CORE_KBD).device_id
        name = next((i.name for i in d.xinput_query_device(dev).devices if i.deviceid == dev), '?')
        return dev, name

    win = 0
    if where == 'window':
        s = d.screen()
        w = s.root.create_window(40, 40, 240, 120, 0, s.root_depth, background_pixel=s.white_pixel,
                                 event_mask=X.StructureNotifyMask)
        w.set_wm_name('bellprobe')
        w.map()
        d.sync()
        win = w.id
        for _ in range(100):
            if keyboard()[1].startswith('xwlbridge-reverse'):
                break
            time.sleep(0.05)
    dev, name = keyboard()
    print(f'keyboard {dev} {name}', flush=True)
    if trigger:
        while not os.path.exists(trigger):
            time.sleep(0.05)
    for i in range(count):
        if kind == 'core':
            d.bell(0)
        else:
            Bell(display=d.display, opcode=xkb, device_spec=XKB_USE_CORE_KBD, bell_class=XKB_DFLT_XI_CLASS,
                 bell_id=XKB_DFLT_XI_ID, percent=0, force_sound=False, event_only=(kind == 'xkb-eventonly'),
                 pitch=0, duration=0, name=0, window=win)
        d.sync()
        if i + 1 < count:
            time.sleep(interval)
    print(f'rang {count}', flush=True)
    d.close()


main()
