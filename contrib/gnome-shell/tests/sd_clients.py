#!/usr/bin/env python3
# The windows of every kind that GNOME's show desktop treats differently, for run_show_desktop.sh (E9b).
# SPDX-License-Identifier: MIT
#
#   sd_clients.py app|lone|dock|or X Y
#
# One X client (one connection: the windows of an app are one client) that maps its windows at X, Y and stays
# until it is killed, printing "KIND 0xID" for each window once all are mapped, then "ready". A line
# "focus KIND" on its standard input moves the X focus to that window of its own (XSetInputFocus, as an app
# focuses its own window); "dialog KIND" maps a new DIALOG ("sd-new") transient for that window. Every window is named "sd-KIND" (WM_NAME) and its type and state are set before the
# map, as an app sets them:
#   app   main        NORMAL (the app's main window)
#         dialog      _NET_WM_WINDOW_TYPE_DIALOG, WM_TRANSIENT_FOR main (a Save As, a preferences dialog)
#         utility     _NET_WM_WINDOW_TYPE_UTILITY, WM_TRANSIENT_FOR main (a palette)
#         toolbar     _NET_WM_WINDOW_TYPE_TOOLBAR, WM_TRANSIENT_FOR main (a detached toolbar)
#         menu        _NET_WM_WINDOW_TYPE_MENU, WM_TRANSIENT_FOR main (a torn-off menu)
#         splash      _NET_WM_WINDOW_TYPE_SPLASH (a splash screen: no parent)
#         skip        NORMAL with _NET_WM_STATE_SKIP_TASKBAR (conky, a drop-down terminal: no parent)
#         skipdialog  _NET_WM_WINDOW_TYPE_DIALOG, WM_TRANSIENT_FOR skip (that window's settings dialog)
#   lone  lone        _NET_WM_WINDOW_TYPE_UTILITY in a client with no main window (a sticky note, a
#                     palette-only app: no parent)
#   dock  dock        _NET_WM_WINDOW_TYPE_DOCK on every workspace (_NET_WM_DESKTOP 0xFFFFFFFF, as a panel asks)
#         dockdialog  _NET_WM_WINDOW_TYPE_DIALOG, WM_TRANSIENT_FOR dock (a panel's settings dialog)
#         dockskip    NORMAL with _NET_WM_STATE_SKIP_TASKBAR (the panel's own pop-out window: no parent)
#   or    or          an override-redirect window (a desktop widget's popup)
import select
import sys

from Xlib import X, Xatom, display

LAYOUT = {
    'app': [('main', 0, 0, 160, 90), ('dialog', 20, 110, 120, 70), ('utility', 180, 0, 100, 60),
            ('toolbar', 180, 80, 140, 30), ('menu', 180, 130, 90, 80), ('splash', 0, 200, 120, 60),
            ('skip', 150, 230, 120, 60), ('skipdialog', 170, 310, 120, 60)],
    'lone': [('lone', 0, 0, 100, 60)],
    'dock': [('dock', 0, 0, 200, 40), ('dockdialog', 0, -90, 120, 60), ('dockskip', 210, -90, 100, 60)],
    'or': [('or', 0, 0, 60, 30)],
}
TYPES = {'dialog': 'DIALOG', 'utility': 'UTILITY', 'toolbar': 'TOOLBAR', 'menu': 'MENU', 'splash': 'SPLASH',
         'skipdialog': 'DIALOG', 'lone': 'UTILITY', 'dock': 'DOCK', 'dockdialog': 'DIALOG'}
PARENT = {'dialog': 'main', 'utility': 'main', 'toolbar': 'main', 'menu': 'main', 'skipdialog': 'skip',
          'dockdialog': 'dock'}


def main():
    mode, x0, y0 = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    d = display.Display()
    s = d.screen()
    atom = d.intern_atom
    made = {}
    for kind, dx, dy, w, h in LAYOUT[mode]:
        win = s.root.create_window(x0 + dx, y0 + dy, w, h, 0, s.root_depth, background_pixel=s.white_pixel,
                                   override_redirect=mode == 'or', event_mask=X.StructureNotifyMask)
        win.set_wm_name(f'sd-{kind}')
        win.set_wm_class(f'sd{mode}', f'sd{mode}')
        if kind in TYPES:
            win.change_property(atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32,
                                [atom(f'_NET_WM_WINDOW_TYPE_{TYPES[kind]}')])
        if kind in PARENT:
            win.change_property(Xatom.WM_TRANSIENT_FOR, Xatom.WINDOW, 32, [made[PARENT[kind]].id])
        if kind in ('skip', 'dockskip'):
            win.change_property(atom('_NET_WM_STATE'), Xatom.ATOM, 32, [atom('_NET_WM_STATE_SKIP_TASKBAR')])
        if kind == 'dock':
            win.change_property(atom('_NET_WM_DESKTOP'), Xatom.CARDINAL, 32, [0xFFFFFFFF])
        win.map()
        made[kind] = win
        d.sync()
    pending = {w.id for w in made.values()}
    while pending:
        e = d.next_event()
        if e.type == X.MapNotify:
            pending.discard(e.window.id)
    for kind, win in made.items():
        print(f'{kind} {win.id:#x}', flush=True)
    print('ready', flush=True)
    commands = [sys.stdin]
    while True:
        while d.pending_events():
            d.next_event()
        ready, _, _ = select.select([d.fileno()] + commands, [], [])
        if sys.stdin in ready:
            line = sys.stdin.readline()
            if not line:
                commands = []  # no more commands (standard input closed)
                continue
            words = line.split()
            if len(words) == 2 and words[0] == 'focus' and words[1] in made:
                made[words[1]].set_input_focus(X.RevertToParent, X.CurrentTime)
                d.flush()
            elif len(words) == 2 and words[0] == 'dialog' and words[1] in made:
                parent = made[words[1]]
                g = parent.get_geometry()
                win = s.root.create_window(g.x + 20, max(0, g.y - 120), 120, 80, 0, s.root_depth,
                                           background_pixel=s.white_pixel, event_mask=X.StructureNotifyMask)
                win.set_wm_name('sd-new')
                win.set_wm_class(f'sd{mode}', f'sd{mode}')
                win.change_property(atom('_NET_WM_WINDOW_TYPE'), Xatom.ATOM, 32, [atom('_NET_WM_WINDOW_TYPE_DIALOG')])
                win.change_property(Xatom.WM_TRANSIENT_FOR, Xatom.WINDOW, 32, [parent.id])
                win.map()
                d.flush()


if __name__ == '__main__':
    main()
