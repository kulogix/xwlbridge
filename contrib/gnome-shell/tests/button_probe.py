#!/usr/bin/env python3
# An X client on the bridge's display: an override-redirect window over the
# whole screen logs each ButtonPress detail (the X button number) to a file.
# With --xi2 it selects XI2 ButtonPress on all master devices instead (the
# version is queried first and must be 2 or later) and logs each event's
# detail from the generic event data. With --detail FILE it also logs each
# press there with what it came as: a core press's send_event flag (0 for a
# real event, 1 for a SendEvent), an XI2 press's source device by name. Used
# by run_buttons.sh; stop by creating the --stop file.
# SPDX-License-Identifier: MIT
import argparse
import os
import select
import sys
import time

from Xlib import X, display
from Xlib.ext import ge, xinput


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--out', required=True)
    p.add_argument('--stop', required=True)
    p.add_argument('--xi2', action='store_true', help='select XI2 ButtonPress on all master devices')
    p.add_argument('--detail', help='also log "button send_event" (core) or "button source-device" (XI2) here')
    a = p.parse_args()
    d = display.Display(os.environ['DISPLAY'])
    s = d.screen()
    xi2 = a.xi2
    if xi2:
        # (python-xlib's request object is the reply: its fields wait for it)
        reply = d.xinput_query_version()
        if reply.major_version < 2:
            sys.exit(f'button_probe: XInput {reply.major_version}.{reply.minor_version}, need 2.0')
        w = s.root.create_window(
            0, 0, s.width_in_pixels, s.height_in_pixels, 0, s.root_depth,
            X.InputOutput, X.CopyFromParent, background_pixel=0xffffff,
            override_redirect=True, event_mask=0)
        w.map()
        w.xinput_select_events([(xinput.AllMasterDevices, xinput.ButtonPressMask)])
        d.sync()
        xi_opcode = d.query_extension(xinput.extname).major_opcode
    else:
        w = s.root.create_window(
            0, 0, s.width_in_pixels, s.height_in_pixels, 0, s.root_depth,
            X.InputOutput, X.CopyFromParent, background_pixel=0xffffff,
            override_redirect=True, event_mask=X.ButtonPressMask)
        w.map()
        d.sync()

    def ignore(*_):
        return 0
    d.set_error_handler(ignore)
    with open(a.out + '.ready', 'w') as f:
        f.write('ready\n')
    names = {}

    def source(deviceid):
        if deviceid not in names:
            for dev in d.xinput_query_device(xinput.AllDevices).devices:
                n = dev.name
                names[dev.deviceid] = n.decode() if isinstance(n, bytes) else n
        return names.get(deviceid, str(deviceid))

    detail = open(a.detail, 'w') if a.detail else None
    with open(a.out, 'w') as out:
        while not os.path.exists(a.stop):
            select.select([d], [], [], 0.1)
            d.flush()
            while d.pending_events():
                e = d.next_event()
                if xi2:
                    if e.type == ge.GenericEventCode and e.extension == xi_opcode \
                            and e.evtype == xinput.ButtonPress:
                        out.write(f'{e.data.detail}\n')
                        out.flush()
                        if detail:
                            detail.write(f'{e.data.detail} {source(e.data.sourceid)}\n')
                            detail.flush()
                elif e.type == X.ButtonPress:
                    out.write(f'{e.detail}\n')
                    out.flush()
                    if detail:
                        detail.write(f'{e.detail} {int(bool(e.send_event))}\n')
                        detail.flush()
            time.sleep(0.01)


if __name__ == '__main__':
    main()
