#!/usr/bin/env python3
# X clients whose windows are mapped, unmapped and mapped again in every way a shown window's Wayland surfaces are
# made and destroyed, for run_role_cycles.sh. SPDX-License-Identifier: MIT
#
#   role_probe.py --cycles N [--seed S] [--kinds a,b,...] [--prefix NAME]
#
# A main window (framed) stays up the whole run: dialogs are transient for it and menus are its popups. Then N
# cycles, each one map of one window and its unmap (or destroy), of these kinds in turn, after a random delay of
# 0 to 400 ms (so the unmap lands before the bridge shows the window, between its show and its first frame, and
# after it):
#   client     a new X connection maps a top-level and exits: the next one gets the same XID, because the X
#              server gives a new client the resource base the last one left (as each probe of run_titles.sh does)
#   remap      a second long-lived top-level is unmapped and mapped again
#   transient  a dialog (WM_TRANSIENT_FOR the main window, _NET_WM_WINDOW_TYPE_DIALOG) is mapped, then unmapped or
#              destroyed
#   popup      an override-redirect menu over the main window, sometimes with a submenu beside it; the submenu,
#              the menu or the main window under them goes first. Mostly the menu is where the main window is now;
#              sometimes it is where the window was before the desktop placed it (a stale position: off the window)
#   shrink     a menu over the main window's right part and a submenu beside it; the main window shrinks so that the
#              menu is apart from it, and the menu is drawn again (mutter checks a popup at each of its commits);
#              then the window grows back and the menus go
#   unframed   as client, with _MOTIF_WM_HINTS decorations 0 (no header and no shadow subsurface)
#   flip       the second top-level's _MOTIF_WM_HINTS flipped while it is unmapped, then mapped again
#   burst      map, unmap and map again in one flush, then unmap
# Prints "cycle I KIND" per cycle and "done N cycles M maps" at the end; the seed makes a run repeatable.
import argparse
import random
import sys
import time

from Xlib import X, Xatom, display


def motif(d, w, decorated):
    hints = d.intern_atom('_MOTIF_WM_HINTS')
    # flags MWM_HINTS_DECORATIONS, decorations 0 (none) or 1 (all)
    w.change_property(hints, hints, 32, [2, 0, 1 if decorated else 0, 0, 0])


def toplevel(d, name, x, y, decorated=True, dialog_for=None):
    s = d.screen()
    w = s.root.create_window(x, y, 220, 120, 0, s.root_depth, background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask | X.ExposureMask)
    w.set_wm_name(name)
    w.set_wm_class(name, name)
    if not decorated:
        motif(d, w, False)
    if dialog_for is not None:
        w.change_property(Xatom.WM_TRANSIENT_FOR, Xatom.WINDOW, 32, [dialog_for.id])
        t = d.intern_atom('_NET_WM_WINDOW_TYPE')
        w.change_property(t, Xatom.ATOM, 32, [d.intern_atom('_NET_WM_WINDOW_TYPE_DIALOG')])
    return w


def menu(d, x, y, kind='_NET_WM_WINDOW_TYPE_POPUP_MENU'):
    s = d.screen()
    w = s.root.create_window(x, y, 120, 90, 1, s.root_depth, background_pixel=s.black_pixel,
                             override_redirect=True, event_mask=X.StructureNotifyMask)
    t = d.intern_atom('_NET_WM_WINDOW_TYPE')
    w.change_property(t, Xatom.ATOM, 32, [d.intern_atom(kind)])
    return w


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--cycles', type=int, default=500)
    p.add_argument('--seed', type=int, default=1)
    p.add_argument('--kinds', default='client,remap,transient,popup,unframed,flip,burst,shrink')
    p.add_argument('--prefix', default='rp')
    a = p.parse_args()
    rnd = random.Random(a.seed)
    kinds = a.kinds.split(',')
    d = display.Display()
    main_w = toplevel(d, f'{a.prefix}-main', 300, 200)
    main_w.map()
    second = toplevel(d, f'{a.prefix}-second', 700, 200)
    second_framed = True
    second.map()
    d.sync()
    # the bridge shows a popup only on a window of its client with a frame on the desktop
    time.sleep(1.5)

    def pause(hi=0.4):
        time.sleep(rnd.uniform(0, hi))

    def main_at():
        # where the main window is now (the desktop placed it, and the bridge moved the X window there)
        t = d.screen().root.translate_coords(main_w, 0, 0)
        return t.x, t.y

    maps = 2
    for i in range(1, a.cycles + 1):
        kind = kinds[(i - 1) % len(kinds)]
        print(f'cycle {i} {kind}', flush=True)
        if kind in ('client', 'unframed'):
            c = display.Display()
            w = toplevel(c, f'{a.prefix}-{kind}', rnd.randrange(0, 900), rnd.randrange(0, 500),
                         decorated=(kind == 'client'))
            w.map()
            c.flush()
            maps += 1
            pause()
            if rnd.random() < 0.5:
                w.destroy()
                c.sync()
            c.close()
        elif kind == 'remap':
            second.unmap()
            d.flush()
            pause(0.15)
            second.map()
            d.flush()
            maps += 1
            pause()
        elif kind == 'transient':
            w = toplevel(d, f'{a.prefix}-dialog', 340, 240, dialog_for=main_w)
            w.map()
            d.flush()
            maps += 1
            pause()
            if rnd.random() < 0.5:
                w.unmap()
                d.flush()
                pause(0.05)
            w.destroy()
            d.flush()
        elif kind == 'popup':
            # the window's position now, or the one it was created at (stale)
            mx, my = main_at() if rnd.random() < 0.7 else (300, 200)
            m = menu(d, mx + 20, my + 60)
            m.map()
            d.flush()
            maps += 1
            pause()
            sub = None
            if rnd.random() < 0.5:
                sub = menu(d, mx + 142, my + 80)
                sub.map()
                d.flush()
                maps += 1
                pause(0.2)
            order = rnd.random()
            if order < 0.2:
                # the main window goes first: its popups go with it on the desktop
                main_w.unmap()
                d.flush()
                pause(0.1)
                if sub is not None:
                    sub.destroy()
                m.destroy()
                d.flush()
                pause(0.1)
                main_w.map()
                d.flush()
                maps += 1
                pause(0.3)
            else:
                if sub is not None:
                    sub.unmap() if order < 0.6 else sub.destroy()
                    d.flush()
                    pause(0.05)
                m.unmap() if order < 0.6 else m.destroy()
                d.flush()
                if sub is not None and order < 0.6:
                    sub.destroy()
                if order < 0.6:
                    m.destroy()
                d.flush()
        elif kind == 'shrink':
            mx, my = main_at()
            m = menu(d, mx + 150, my + 20)
            m.map()
            d.flush()
            # the submenu once the menu is on the desktop, so that it is the menu's popup
            time.sleep(0.3)
            sub = menu(d, mx + 272, my + 30)
            sub.map()
            d.flush()
            maps += 2
            pause(0.3)
            main_w.configure(width=100)
            d.flush()
            pause(0.1)
            # drawn again: a commit of the menu, apart from the window now
            m.change_attributes(background_pixel=d.screen().white_pixel)
            m.clear_area()
            d.flush()
            pause(0.2)
            main_w.configure(width=220)
            d.flush()
            pause(0.1)
            sub.destroy()
            m.destroy()
            d.flush()
        elif kind == 'flip':
            second.unmap()
            d.flush()
            pause(0.1)
            second_framed = not second_framed
            motif(d, second, second_framed)
            second.map()
            d.flush()
            maps += 1
            pause()
        elif kind == 'burst':
            w = toplevel(d, f'{a.prefix}-burst', rnd.randrange(0, 900), rnd.randrange(0, 500))
            w.map()
            w.unmap()
            w.map()
            d.flush()
            maps += 2
            pause()
            w.destroy()
            d.flush()
        else:
            sys.exit(f'role_probe: unknown kind {kind!r}')
        pause(0.05)
    d.sync()
    print(f'done {a.cycles} cycles {maps} maps', flush=True)
    d.close()


if __name__ == '__main__':
    main()
