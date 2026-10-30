#!/usr/bin/env python3
# An X client with one top-level whose window properties select a
# _NET_WM_ALLOWED_ACTIONS row, for run_actions.sh.
# SPDX-License-Identifier: MIT
#
#   actions_probe.py --mode MODE [--class NAME] [--stop FILE]
#
# Maps a 240x120 top-level with WM_CLASS "NAME", sets the properties MODE
# names, prints "mapped 0x<id>" and stays until FILE (--stop) exists or 120 s
# pass. MODE is one of:
#   normal, fixed, fixed-one-axis, min-large, motif-remove-max,
#   motif-only-close-move, utility, toolbar, dialog, dialog-transient, menu,
#   splashscreen, dock, desktop, skip-taskbar, fullscreen
import argparse
import os
import time

from Xlib import X, Xatom, Xutil, display


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--mode', required=True)
    p.add_argument('--class', dest='klass', default='actionsprobe')
    p.add_argument('--stop')
    a = p.parse_args()
    d = display.Display()
    s = d.screen()
    w = s.root.create_window(40, 40, 240, 120, 0, s.root_depth,
                             background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask)
    w.change_property(Xatom.WM_CLASS, Xatom.STRING, 8,
                      a.klass.encode() + b'\0' + a.klass.encode() + b'\0')

    def atom(name):
        return d.intern_atom(name)

    def state(*names):
        w.change_property(atom('_NET_WM_STATE'), Xatom.ATOM, 32,
                          [atom(n) for n in names])

    def kind(name):
        w.change_property(atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32,
                          [atom(name)])

    def motif(flags, functions):
        w.change_property(atom('_MOTIF_WM_HINTS'), atom('_MOTIF_WM_HINTS'),
                          32, [flags, functions, 0, 0, 0])

    mode = a.mode
    if mode == 'normal':
        pass
    elif mode == 'fixed':
        w.set_wm_normal_hints(flags=Xutil.PMinSize | Xutil.PMaxSize,
                              min_width=240, min_height=120,
                              max_width=240, max_height=120)
    elif mode == 'fixed-one-axis':
        w.set_wm_normal_hints(flags=Xutil.PMinSize | Xutil.PMaxSize,
                              min_width=240, min_height=120,
                              max_width=240, max_height=720)
    elif mode == 'min-large':
        w.set_wm_normal_hints(flags=Xutil.PMinSize,
                              min_width=1400, min_height=120)
    elif mode == 'motif-remove-max':
        motif(1 << 0, (1 << 0) | (1 << 4))
    elif mode == 'motif-only-close-move':
        motif(1 << 0, (1 << 2) | (1 << 5))
    elif mode in ('utility', 'toolbar', 'dialog', 'menu', 'splashscreen',
                  'dock', 'desktop'):
        kind('_NET_WM_WINDOW_TYPE_' + mode.upper())
    elif mode == 'dialog-transient':
        parent = s.root.create_window(0, 0, 10, 10, 0, s.root_depth)
        kind('_NET_WM_WINDOW_TYPE_DIALOG')
        w.set_wm_transient_for(parent)
    elif mode == 'skip-taskbar':
        state('_NET_WM_STATE_SKIP_TASKBAR')
    elif mode == 'fullscreen':
        state('_NET_WM_STATE_FULLSCREEN')
    else:
        raise SystemExit(f'actions_probe: unknown mode {mode!r}')

    w.map()
    d.sync()
    print(f'mapped {w.id:#x}', flush=True)
    t0 = time.monotonic()
    while time.monotonic() - t0 < 120 and not (a.stop and os.path.exists(a.stop)):
        time.sleep(0.05)
        while d.pending_events():
            d.next_event()


if __name__ == '__main__':
    main()
