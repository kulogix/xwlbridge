#!/usr/bin/env python3
"""copy_probe.py: an X client for run_render_copy.sh (V12): one fixed-size window of a chosen depth, a pattern with
distinct corners, and seeded damage at 60 fps.

  copy_probe.py TITLE X Y W H --depth 24|32 [--animate full|small] [--fps N] [--seed N] [--frames N] [--go FILE]
                [--colour RRGGBB] --stop FILE

The window sets USPosition/USSize (so the window manager keeps the requested geometry), keeps its contents across a
resize (NorthWest bit gravity: a maximise adds background, it does not discard the drawing) and draws a distinct
colour in each corner plus a checkerboard body (or, with --colour, one solid colour and nothing else).
It draws once the window is exposed (a window manager maps it later than the request) and prints
"window <id> <depth> <x> <y> <w> <h>". With --go it then waits for FILE to exist before the
damage frames start. Every frame repaints a seeded rectangle (full: the whole window; small: a random 64x64 patch,
with the four corner patches every 8th frame) so damage keeps hitting the rounded corners. With --frames N it stops
after N damage frames, prints "frozen <N>" and stays mapped, unchanged, until STOP exists; the same seed and N give
the same pixels on every run. Needs python3-xlib.
SPDX-License-Identifier: MIT
"""
import argparse
import os
import random
import sys
import time

from Xlib import X, display


def depth32_visual(screen):
    """(visual id, colormap) for a 32-bit TrueColor visual, or (None, None)."""
    for dep in getattr(screen, 'allowed_depths', []):
        if dep.depth != 32:
            continue
        for v in dep.visuals:
            try:
                cmap = screen.root.create_colormap(v.visual_id, X.AllocNone)
            except Exception:
                continue
            return v.visual_id, cmap
    return None, None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('title')
    ap.add_argument('x', type=int)
    ap.add_argument('y', type=int)
    ap.add_argument('w', type=int)
    ap.add_argument('h', type=int)
    ap.add_argument('--depth', type=int, choices=(24, 32), default=24)
    ap.add_argument('--animate', choices=('full', 'small'), default='small')
    ap.add_argument('--fps', type=int, default=60)
    ap.add_argument('--seed', type=int, default=0x9E3779B9)
    ap.add_argument('--frames', type=int, default=0, help='freeze after N damage frames (0: never)')
    ap.add_argument('--go', help='wait for this file before the damage frames')
    ap.add_argument('--colour', help='one solid RRGGBB colour, no pattern and no damage frames')
    ap.add_argument('--stop', required=True)
    args = ap.parse_args()

    d = display.Display()
    screen = d.screen()
    root = screen.root
    visual, cmap = depth32_visual(screen) if args.depth == 32 else (None, None)
    if args.depth == 32 and visual is None:
        sys.exit('copy_probe: no 32-bit visual on %s' % os.environ.get('DISPLAY'))
    attrs = dict(background_pixel=0x00202020, bit_gravity=X.NorthWestGravity, event_mask=X.ExposureMask)
    if visual is not None:
        # a depth-32 window under a depth-24 root needs its own colormap and
        # a border pixel (CopyFromParent is BadMatch for the border pixmap)
        attrs.update(colormap=cmap, border_pixel=0, background_pixel=0xff202020)
        win = root.create_window(args.x, args.y, args.w, args.h, 0, 32, X.InputOutput, visual, **attrs)
    else:
        win = root.create_window(args.x, args.y, args.w, args.h, 0, X.CopyFromParent, X.InputOutput,
                                 X.CopyFromParent, **attrs)
    win.set_wm_name(args.title)
    win.set_wm_icon_name(args.title)
    # USPosition | USSize, as a client that wants its exact geometry
    try:
        win.set_wm_normal_hints(flags=X.USPosition | X.USSize,
                                x=args.x, y=args.y, width=args.w, height=args.h)
    except Exception:
        pass
    win.map()
    d.sync()
    # draw once it is viewable: a window manager (R's mutter) maps it later
    # than the request, and what is drawn before is lost (no backing store)
    deadline = time.monotonic() + 10
    exposed = False
    while not exposed and time.monotonic() < deadline:
        while d.pending_events():
            e = d.next_event()
            if e.type == X.Expose and e.window.id == win.id:
                exposed = True
        if not exposed:
            time.sleep(0.01)
    if not exposed:
        sys.exit('copy_probe: %s was never exposed' % args.title)
    gc = win.create_gc(foreground=0)
    print('window %#x %d %d %d %d %d' % (win.id, args.depth, args.x, args.y, args.w, args.h), flush=True)

    seed = args.seed & 0xffffffff
    rnd = random.Random(seed)

    def colour(k):
        # alpha 0xff for depth 32 (opaque, so trivially premultiplied)
        if args.depth == 32:
            return 0xff000000 | (k & 0x00ffffff)
        return k & 0x00ffffff

    def draw_corners():
        c = min(15, args.w // 2, args.h // 2)
        for i, (cx, cy, k) in enumerate((
                (0, 0, 0xff0000), (args.w - c, 0, 0x00ff00),
                (0, args.h - c, 0x0000ff), (args.w - c, args.h - c, 0xffff00))):
            gc.change(foreground=colour(k + i * 0x000101))
            win.fill_rectangle(gc, cx, cy, c, c)

    def draw_body(k):
        gc.change(foreground=colour(k))
        win.fill_rectangle(gc, 0, 0, args.w, args.h)
        step = max(24, min(args.w, args.h) // 8)
        for y in range(0, args.h, step):
            for x in range(0, args.w, step):
                if ((x // step) + (y // step)) & 1:
                    gc.change(foreground=colour(k ^ 0x404040))
                    win.fill_rectangle(gc, x, y, min(step, args.w - x), min(step, args.h - y))
        draw_corners()

    def hold(reason):
        print(reason, flush=True)
        while not os.path.exists(args.stop):
            while d.pending_events():
                d.next_event()
            time.sleep(0.05)

    if args.colour:
        gc.change(foreground=colour(int(args.colour, 16)))
        win.fill_rectangle(gc, 0, 0, args.w, args.h)
        d.sync()
        hold('frozen 0')
        return
    draw_body(0x303040)
    d.sync()
    if args.go:
        while not os.path.exists(args.go) and not os.path.exists(args.stop):
            time.sleep(0.02)
    frame = 0
    delay = 1.0 / max(1, args.fps)
    while not os.path.exists(args.stop):
        if args.frames and frame >= args.frames:
            d.sync()
            hold('frozen %d' % frame)
            return
        seed = (seed * 1664525 + 1013904223) & 0xffffffff
        k = (seed ^ (frame * 2654435761)) & 0x00ffffff
        if args.animate == 'full':
            draw_body(k)
        else:
            gc.change(foreground=colour(k))
            c = min(64, args.w, args.h)
            if frame % 8 in (0, 1, 2, 3):
                corners = [(0, 0), (args.w - c, 0), (0, args.h - c), (args.w - c, args.h - c)]
                x, y = corners[frame % 8]
            else:
                x = rnd.randrange(0, max(1, args.w - c + 1))
                y = rnd.randrange(0, max(1, args.h - c + 1))
            win.fill_rectangle(gc, x, y, c, c)
        d.flush()
        frame += 1
        time.sleep(delay)


if __name__ == '__main__':
    main()
