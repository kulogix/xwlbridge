#!/usr/bin/env python3
"""png_pixel.py: the RGB colour of one pixel of a PNG, without image libraries.

  png_pixel.py FILE X Y

Prints the pixel as six lowercase hex digits (rrggbb). Handles the 8-bit,
non-interlaced RGB and RGBA images gnome-shell's screenshots write. SPDX-License-Identifier: MIT
"""
import struct
import sys
import zlib


def paeth(a, b, c):
    p = a + b - c
    pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
    return a if pa <= pb and pa <= pc else (b if pb <= pc else c)


def main():
    path, x, y = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    data = open(path, 'rb').read()
    if data[:8] != b'\x89PNG\r\n\x1a\n':
        raise SystemExit('%s: not a PNG' % path)
    at, idat, hdr = 8, b'', None
    while at < len(data):
        n = struct.unpack('>I', data[at:at + 4])[0]
        what, body = data[at + 4:at + 8], data[at + 8:at + 8 + n]
        if what == b'IHDR':
            hdr = struct.unpack('>IIBBBBB', body)
        elif what == b'IDAT':
            idat += body
        elif what == b'IEND':
            break
        at += 12 + n
    w, h, depth, ctype, _, _, interlace = hdr
    if depth != 8 or interlace != 0 or ctype not in (2, 6):
        raise SystemExit('%s: unsupported PNG (depth %d, colour type %d, interlace %d)'
                         % (path, depth, ctype, interlace))
    bpp = 3 if ctype == 2 else 4
    stride = w * bpp
    raw, rows, prev = zlib.decompress(idat), [], bytearray(stride)
    at = 0
    for _ in range(h):
        kind, line = raw[at], bytearray(raw[at + 1:at + 1 + stride])
        at += 1 + stride
        for i in range(stride):
            a = line[i - bpp] if i >= bpp else 0
            b = prev[i]
            c = prev[i - bpp] if i >= bpp else 0
            if kind == 1:
                line[i] = (line[i] + a) & 0xff
            elif kind == 2:
                line[i] = (line[i] + b) & 0xff
            elif kind == 3:
                line[i] = (line[i] + (a + b) // 2) & 0xff
            elif kind == 4:
                line[i] = (line[i] + paeth(a, b, c)) & 0xff
        rows.append(line)
        prev = line
    if not (0 <= x < w and 0 <= y < h):
        raise SystemExit('%s: pixel %d,%d outside %dx%d' % (path, x, y, w, h))
    p = rows[y][x * bpp:x * bpp + 3]
    print('%02x%02x%02x' % (p[0], p[1], p[2]))


if __name__ == '__main__':
    main()
