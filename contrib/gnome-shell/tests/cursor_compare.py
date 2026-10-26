#!/usr/bin/env python3
"""cursor_compare.py: compare two cursor sprites dumped by run_cursor_hidpi.sh's probe extension.

  cursor_compare.py R.png B.png

Each PNG is the desktop's cursor texture (mutter's cursor tracker sprite) and R.png.json / B.png.json hold its size,
hotspot (texture pixels) and texture scale. R is the X client on GNOME's own Xwayland, B the same client on the
bridge's display. Prints one line per fact and "drawn identically: yes|no": B's sprite, moved by the difference of
the hotspots, has R's pixels exactly and is transparent everywhere else, and both are drawn at the same scale. That
is what the user sees: the same pixels at the same place. "sprite identical" says whether the texture's size and
hotspot are R's too (no padding was needed), so that everything the desktop reports about it, ScreenCast's cursor
metadata included, is R's. Exit status 0 when drawn identically. SPDX-License-Identifier: MIT
"""
import json
import sys

from PIL import Image


def load(path):
    with open(path + '.json') as f:
        meta = json.load(f)
    return Image.open(path).convert('RGBA'), meta


def main():
    (ri, rm), (bi, bm) = load(sys.argv[1]), load(sys.argv[2])
    print('R: %dx%d hot %d,%d scale %.4g' % (rm['w'], rm['h'], rm['hx'], rm['hy'], rm['scale']))
    print('B: %dx%d hot %d,%d scale %.4g' % (bm['w'], bm['h'], bm['hx'], bm['hy'], bm['scale']))
    same_scale = abs(rm['scale'] - bm['scale']) < 1e-4
    dx, dy = bm['hx'] - rm['hx'], bm['hy'] - rm['hy']
    rp, bp = ri.load(), bi.load()
    bad = 0
    for y in range(bi.height):
        for x in range(bi.width):
            rx, ry = x - dx, y - dy
            want = rp[rx, ry] if 0 <= rx < ri.width and 0 <= ry < ri.height else None
            got = bp[x, y]
            if want is None:
                bad += got[3] != 0
            elif got != want and not (got[3] == 0 and want[3] == 0):
                bad += 1
    # every R pixel must be inside B
    inside = dx >= 0 and dy >= 0 and dx + ri.width <= bi.width and dy + ri.height <= bi.height
    drawn = same_scale and inside and bad == 0
    identical = drawn and (rm['w'], rm['h'], rm['hx'], rm['hy']) == (bm['w'], bm['h'], bm['hx'], bm['hy'])
    print('scale equal: %s' % ('yes' if same_scale else 'no'))
    print('B shift: %d,%d; R inside B: %s; differing pixels: %d' % (dx, dy, 'yes' if inside else 'no', bad))
    print('sprite identical: %s' % ('yes' if identical else 'no'))
    print('drawn identically: %s' % ('yes' if drawn else 'no'))
    sys.exit(0 if drawn else 1)


if __name__ == '__main__':
    main()
