#!/usr/bin/env python3
"""uxpattern.py: the measuring X client of the V0a pixel harness (uxsession.sh, run_ux_pixels.sh).

A plain X client (python-xlib, no toolkit, depth 24): it paints known markers, logs every ButtonPress in its own
window coordinates and paints a frame number, so the harness never reads text (no OCR anywhere).

  uxpattern.py --title TITLE --w W --h H [--x X --y Y] [--log FILE] [--clicklog FILE] [--stop FILE]
  uxpattern.py --crc --w W --h H [--n N]     print the CRC-32 of frame N's RGB rows (uxan patcrc must agree)

What frame n of a w x h window shows (window pixels = X pixels), pattern() below, mirrored by uxan's model.rs:
  corner squares   C x C (C = 32: the arc's cut region of a 15 logical px radius at S <= 2 lies inside them) in the
                   four corners: TL #ff4000, TR #c000c0, BL #00a0ff, BR #f0f040
  between them     row 0 and column 0 white, row 1 and column 1 black; the last row and column grey #7f7f7f, the
                   ones before them black (each edge has its own two-pixel signature: a 1 px offset is a mismatch)
  targets          3 x 3, 30 x 30 #303030, each centred in its third (cell H + 3V): the click targets
  frame code       16 cells of 8 x 8 px on row 4..11 from x = 40: cell i is #7b837b if bit i of the word is 1, the
                   body colour if 0; word = n (8 bits) | (n ^ 0xa5) << 8
  the rest         #011301 (a colour Adwaita never paints)
The window repaints itself (frame n + 1) after each ButtonPress and at its new size after a resize.

Logs: --log FILE (JSON lines: ready, cfg, paint, press), --clicklog FILE (one JSON line per ButtonPress: n, button,
x, y in the window's coordinates, frame shown when pressed), --stop FILE (exit when it exists).
SPDX-License-Identifier: MIT
"""
import argparse
import json
import os
import select
import sys
import time
import zlib

C = 32
TARGET = 30
WHITE = (255, 255, 255)
BLACK = (0, 0, 0)
GREY = (0x7f, 0x7f, 0x7f)
MID = (0x7b, 0x83, 0x7b)
BODY = (0x01, 0x13, 0x01)
TARGET_C = (0x30, 0x30, 0x30)
CORNERS = ((0xff, 0x40, 0x00), (0xc0, 0x00, 0xc0), (0x00, 0xa0, 0xff), (0xf0, 0xf0, 0x40))
CODE_X, CODE_Y, CODE_CELL, CODE_BITS = 40, 4, 8, 16


def word(n):
    n %= 256
    return n | ((n ^ 0xa5) << 8)


def target_rect(w, h, cell):
    """(left, top) of the 30 x 30 target of grid cell 0..8, centred in its third."""
    col, row = cell % 3, cell // 3
    x0, x1 = col * w // 3, (col + 1) * w // 3
    y0, y1 = row * h // 3, (row + 1) * h // 3
    return x0 + (x1 - x0 - TARGET) // 2, y0 + (y1 - y0 - TARGET) // 2


def row_runs(w, h, n, y):
    """Frame n's row y as runs (x0, x1, colour), left to right, covering 0..w."""
    runs = []

    def put(x0, x1, c):
        x0, x1 = max(0, x0), min(w, x1)
        if x0 < x1:
            runs.append((x0, x1, c))

    if y < C or y >= h - C:
        left, right = (CORNERS[0], CORNERS[1]) if y < C else (CORNERS[2], CORNERS[3])
        put(0, C, left)
        whole = middle_colour(w, h, y)
        if whole is not None:
            put(C, w - C, whole)
        else:
            inner(put, w, h, n, y, C, w - C)
        put(w - C, w, right)
        return runs
    # between the squares: the left and right border columns, then the inside
    put(0, 1, WHITE)
    put(1, 2, BLACK)
    inner(put, w, h, n, y, 2, w - 2)
    put(w - 2, w - 1, BLACK)
    put(w - 1, w, GREY)
    return runs


def middle_colour(w, h, y):
    """The colour of a whole row between the corner squares, or None if the row has the inside's content."""
    if y == 0:
        return WHITE
    if y == 1:
        return BLACK
    if y == h - 1:
        return GREY
    if y == h - 2:
        return BLACK
    return None


def inner(put, w, h, n, y, x0, x1):
    """The inside of row y from x0 to x1: body, targets and the frame code."""
    marks = []
    for cell in range(9):
        tx, ty = target_rect(w, h, cell)
        if ty <= y < ty + TARGET:
            marks.append((tx, tx + TARGET, TARGET_C))
    if CODE_Y <= y < CODE_Y + CODE_CELL:
        wd = word(n)
        for i in range(CODE_BITS):
            if (wd >> i) & 1:
                cx = CODE_X + i * CODE_CELL
                marks.append((cx, cx + CODE_CELL, MID))
    marks.sort()
    x = x0
    for a, b, c in marks:
        a, b = max(a, x0, x), min(b, x1)
        if a >= b:
            continue
        if a > x:
            put(x, a, BODY)
        put(a, b, c)
        x = b
    if x < x1:
        put(x, x1, BODY)


def row_rgb(w, h, n, y):
    out = bytearray()
    for x0, x1, c in row_runs(w, h, n, y):
        out += bytes(c) * (x1 - x0)
    assert len(out) == 3 * w, (w, h, y, len(out))
    return bytes(out)


def crc(w, h, n):
    v = 0
    for y in range(h):
        v = zlib.crc32(row_rgb(w, h, n, y), v)
    return v & 0xffffffff


def zpixmap(w, h, n):
    """The PutImage payload: ZPixmap 32 bpp, LSB first (b, g, r, 0)."""
    rows = []
    cache = {}
    for y in range(h):
        key = tuple(row_runs(w, h, n, y))
        b = cache.get(key)
        if b is None:
            b = bytearray()
            for x0, x1, c in key:
                b += bytes((c[2], c[1], c[0], 0)) * (x1 - x0)
            b = bytes(b)
            cache[key] = b
        rows.append(b)
    return b''.join(rows)


def paint(d, X, win, gc, w, h, n):
    data = zpixmap(w, h, n)
    stride = w * 4
    chunk = max(1, (d.display.info.max_request_length * 4 - 64) // stride)
    y0 = 0
    while y0 < h:
        k = min(chunk, h - y0)
        win.put_image(gc, 0, y0, w, k, X.ZPixmap, 24, 0, data[y0 * stride:(y0 + k) * stride])
        y0 += k
    d.sync()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--crc', action='store_true')
    ap.add_argument('--n', type=int, default=0)
    ap.add_argument('--title', default='uxpattern')
    ap.add_argument('--w', type=int, default=360)
    ap.add_argument('--h', type=int, default=240)
    ap.add_argument('--x', type=int, default=0)
    ap.add_argument('--y', type=int, default=0)
    ap.add_argument('--log', default='')
    ap.add_argument('--clicklog', default='')
    ap.add_argument('--stop', default='')
    a = ap.parse_args()
    if a.crc:
        print('%08x' % crc(a.w, a.h, a.n))
        return 0

    from Xlib import X, Xutil, display
    d = display.Display()
    screen = d.screen()
    win = screen.root.create_window(a.x, a.y, a.w, a.h, 0, 24, X.InputOutput, X.CopyFromParent,
                                    background_pixel=screen.black_pixel,
                                    event_mask=X.StructureNotifyMask | X.ExposureMask | X.ButtonPressMask)
    win.set_wm_name(a.title)
    win.set_wm_class('uxpattern', 'Uxpattern')
    win.change_property(d.intern_atom('_NET_WM_NAME'), d.intern_atom('UTF8_STRING'), 8, a.title.encode())
    win.set_wm_normal_hints(flags=Xutil.PPosition | Xutil.PSize | Xutil.PWinGravity, width=a.w, height=a.h,
                            win_gravity=X.NorthWestGravity)
    win.map()
    d.flush()
    log = open(a.log, 'a') if a.log else None

    def note(**rec):
        if log:
            rec['t'] = round(time.monotonic(), 4)
            log.write(json.dumps(rec) + '\n')
            log.flush()

    gc = win.create_gc()
    w, h = a.w, a.h
    n, clicks, drawn, ready = 0, 0, None, False
    while not (a.stop and os.path.exists(a.stop)):
        while d.pending_events():
            e = d.next_event()
            if e.type == X.Expose and e.window == win:
                drawn = None
            elif e.type == X.ConfigureNotify and e.window == win:
                note(kind='cfg', x=int(e.x), y=int(e.y), w=int(e.width), h=int(e.height))
                if (int(e.width), int(e.height)) != (w, h):
                    w, h = int(e.width), int(e.height)
                    drawn = None
            elif e.type == X.ButtonPress and e.window == win:
                clicks += 1
                rec = {'n': clicks, 'button': int(e.detail), 'x': int(e.event_x), 'y': int(e.event_y), 'frame': n}
                if a.clicklog:
                    with open(a.clicklog, 'a') as f:
                        f.write(json.dumps(rec) + '\n')
                note(kind='press', **rec)
                n = (n + 1) % 256
                drawn = None
        if drawn != (n, w, h):
            paint(d, X, win, gc, w, h, n)
            drawn = (n, w, h)
            note(kind='paint', n=n, w=w, h=h)
            if not ready:
                ready = True
                note(kind='ready', w=w, h=h, screen=[screen.width_in_pixels, screen.height_in_pixels])
        select.select([d], [], [], 0.05)
    return 0


if __name__ == '__main__':
    sys.exit(main())
