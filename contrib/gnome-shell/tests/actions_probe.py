#!/usr/bin/env python3
# An X client with one top-level whose window properties select a
# _NET_WM_ALLOWED_ACTIONS row, for run_actions.sh.
# SPDX-License-Identifier: MIT
#
#   actions_probe.py --mode MODE [--class NAME] [--stop FILE] [--go FILE]
#
# Maps a 240x120 top-level with WM_CLASS "NAME", sets the properties MODE
# names, prints "mapped 0x<id>" and stays until FILE (--stop) exists or 120 s
# pass. MODE is one of the rows of what the hint says:
#   normal, fixed, fixed-one-axis, min-large, motif-remove-max,
#   motif-only-close-move, utility, toolbar, dialog, dialog-transient, menu,
#   splashscreen (the real _NET_WM_WINDOW_TYPE_SPLASH), dock, desktop,
#   skip-taskbar, fullscreen
# or one of the rows of WHEN mutter writes it: while it constructs the window,
# whenever one of the properties it reads at manage was loaded and made it
# recalculate the window's features (core/window.c recalc_features; the
# initial WM_NORMAL_HINTS only when they differ from mutter's defaults,
# x11/window-props.c hints_have_changed), and after that only when close,
# minimise, move or resize changes:
#   hints-psize, hints-uspos, hints-min1, hints-min1-base0, hints-min-big,
#   hints-base0-nw, hints-gravity-static, hints-inc1, hints-inc8,
#   hints-max-maxint
#              WM_NORMAL_HINTS with the one field set (mutter writes the hint
#              unless that is its default; a minimum alone moves the base too)
#   motif-all  _MOTIF_WM_HINTS present, every function allowed
#   state-above  _NET_WM_STATE present (ABOVE) before the map
#   late-motif-nomax, late-motif-nomax-hinted, late-motif-noclose
#              a change after the map, once --go FILE exists: _MOTIF_WM_HINTS
#              takes away maximise only (on a window with no hint, and on one
#              whose fixed axis wrote the hint at manage) or close
#
# The probe also reports every write of the hint it sees on its own window as
# "allowed <atoms>" (the value read when the notification arrived, the atom
# names without the _NET_WM_ACTION_ prefix, "-" for none) and "late-done" once
# a late change was made.
import argparse
import os
import time

from Xlib import X, Xatom, Xutil, display

# ICCCM WM_SIZE_HINTS flags
US_POSITION, US_SIZE, P_POSITION, P_SIZE = 1, 2, 4, 8
P_MIN, P_MAX, P_INC, P_ASPECT, P_BASE, P_GRAVITY = 16, 32, 64, 128, 256, 512

LATE = ('late-motif-nomax', 'late-motif-nomax-hinted', 'late-motif-noclose')


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--mode', required=True)
    p.add_argument('--class', dest='klass', default='actionsprobe')
    p.add_argument('--stop')
    p.add_argument('--go')
    a = p.parse_args()
    d = display.Display()
    s = d.screen()
    w = s.root.create_window(40, 40, 240, 120, 0, s.root_depth,
                             background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask | X.PropertyChangeMask)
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

    def size_hints(flags, min_size=(0, 0), max_size=(0, 0), inc=(0, 0),
                   base=(0, 0), gravity=0, pos=(0, 0), size=(0, 0)):
        # the 18 values of WM_SIZE_HINTS: flags, x, y, width, height, min,
        # max, increments, aspect (min x/y, max x/y), base, gravity
        w.change_property(Xatom.WM_NORMAL_HINTS, Xatom.WM_SIZE_HINTS, 32,
                          [flags, pos[0], pos[1], size[0], size[1],
                           min_size[0], min_size[1], max_size[0], max_size[1],
                           inc[0], inc[1], 0, 0, 0, 0, base[0], base[1], gravity])

    def hints(name):
        if name == 'psize':
            size_hints(P_SIZE, size=(240, 120))
        elif name == 'uspos':
            size_hints(US_POSITION, pos=(40, 40))
        elif name == 'min1':
            size_hints(P_MIN, min_size=(1, 1))
        elif name == 'min1-base0':
            size_hints(P_MIN | P_BASE, min_size=(1, 1), base=(0, 0))
        elif name == 'min-big':
            size_hints(P_MIN, min_size=(200, 100))
        elif name == 'base0-nw':
            size_hints(P_BASE | P_GRAVITY, base=(0, 0), gravity=1)
        elif name == 'gravity-static':
            size_hints(P_GRAVITY, gravity=10)
        elif name == 'inc1':
            size_hints(P_INC, inc=(1, 1))
        elif name == 'inc8':
            size_hints(P_INC, inc=(8, 8))
        elif name == 'max-maxint':
            size_hints(P_MAX, max_size=(0x7fffffff, 0x7fffffff))
        elif name == 'fixed-one-axis':
            size_hints(P_MIN | P_MAX, min_size=(240, 120), max_size=(240, 720))
        else:
            raise SystemExit(f'actions_probe: unknown hints {name!r}')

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
        # (the atom is _NET_WM_WINDOW_TYPE_SPLASH: mutter does not know a
        # _NET_WM_WINDOW_TYPE_SPLASHSCREEN and manages that window as NORMAL)
        kind('_NET_WM_WINDOW_TYPE_' + {'splashscreen': 'SPLASH'}.get(mode, mode.upper()))
    elif mode == 'dialog-transient':
        parent = s.root.create_window(0, 0, 10, 10, 0, s.root_depth)
        kind('_NET_WM_WINDOW_TYPE_DIALOG')
        w.set_wm_transient_for(parent)
    elif mode == 'skip-taskbar':
        state('_NET_WM_STATE_SKIP_TASKBAR')
    elif mode == 'fullscreen':
        state('_NET_WM_STATE_FULLSCREEN')
    elif mode.startswith('hints-'):
        hints(mode[len('hints-'):])
    elif mode == 'motif-all':
        motif(1 << 0, 1 << 0)
    elif mode == 'state-above':
        state('_NET_WM_STATE_ABOVE')
    elif mode in LATE:
        if mode == 'late-motif-nomax-hinted':
            hints('fixed-one-axis')
    else:
        raise SystemExit(f'actions_probe: unknown mode {mode!r}')

    allowed = atom('_NET_WM_ALLOWED_ACTIONS')
    prefix = '_NET_WM_ACTION_'

    def written():
        prop = w.get_full_property(allowed, Xatom.ATOM)
        if prop is None:
            return '(deleted)'
        names = [d.get_atom_name(x) for x in prop.value]
        return ' '.join(n[len(prefix):] if n.startswith(prefix) else n
                        for n in names) or '-'

    def late():
        # ALL (bit 0) minus the function named: maximise (bit 4) or close (bit 5)
        motif(1 << 0, (1 << 0) | (1 << (5 if mode == 'late-motif-noclose' else 4)))
        d.sync()
        print('late-done', flush=True)

    w.map()
    d.sync()
    print(f'mapped {w.id:#x}', flush=True)
    t0 = time.monotonic()
    late_done = mode not in LATE
    while time.monotonic() - t0 < 120 and not (a.stop and os.path.exists(a.stop)):
        time.sleep(0.05)
        if not late_done and a.go and os.path.exists(a.go):
            late_done = True
            late()
        while d.pending_events():
            e = d.next_event()
            if (e.type == X.PropertyNotify and e.atom == allowed
                    and e.state == X.PropertyNewValue):
                print(f'allowed {written()}', flush=True)


if __name__ == '__main__':
    main()
