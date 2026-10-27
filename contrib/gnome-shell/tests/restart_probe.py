#!/usr/bin/env python3
# Helpers for run_agent_restart.sh (agent restarts under -showwindows). SPDX-License-Identifier: MIT
#
#   restart_probe.py focus              where the core keyboard's focus is, as a client without a window sees it
#                                       (the bridge's agent keeps it on a window of its own): "WINDOW BASE", the
#                                       window and the resource base of the client that made it.
#   restart_probe.py client TITLE OUT   a top-level window titled TITLE, mapped. OUT gets "own BASE WINDOW" once,
#                                       then, every 50 ms, "focus WINDOW": where this client's core keyboard focus
#                                       is. While its window has the desktop's keyboard that is its own window if
#                                       the bridge gave the client the reverse master (adopted it, as it does
#                                       every X client with a top-level window), and the core keyboard's focus
#                                       otherwise.
import sys
import time

from Xlib import X, display


def xid(w):
    return w if isinstance(w, int) else w.id


def focus():
    d = display.Display()
    f = xid(d.get_input_focus().focus)
    print(f'{f:#x} {f & ~d.display.info.resource_id_mask:#x}')


def client(title, out):
    d = display.Display()
    s = d.screen()
    w = s.root.create_window(0, 0, 240, 120, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                             background_pixel=s.white_pixel, event_mask=X.ExposureMask | X.FocusChangeMask)
    w.set_wm_name(title)
    w.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, title.encode())
    w.map()
    d.flush()
    with open(out, 'w', buffering=1) as f:
        f.write(f'own {w.id & ~d.display.info.resource_id_mask:#x} {w.id:#x}\n')
        while True:
            f.write(f'focus {xid(d.get_input_focus().focus):#x}\n')
            while d.pending_events():
                d.next_event()
            time.sleep(0.05)


if __name__ == '__main__':
    cmd = sys.argv[1]
    if cmd == 'focus':
        focus()
    elif cmd == 'client':
        client(sys.argv[2], sys.argv[3])
    else:
        sys.exit(f'restart_probe: unknown command {cmd!r}')
