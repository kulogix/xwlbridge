"""uxwall.py OUT WxH: the V0a wallpaper - solid #00ff00, a colour Adwaita never paints, so every wrongly transparent
or coloured pixel of a window is an exact mismatch with it. SPDX-License-Identifier: MIT"""
import struct
import sys
import zlib


def chunk(t, b):
    c = t + b
    return struct.pack('>I', len(b)) + c + struct.pack('>I', zlib.crc32(c) & 0xffffffff)


def main():
    out, size = sys.argv[1], sys.argv[2]
    w, h = (int(v) for v in size.split('x'))
    row = b'\x00' + b'\x00\xff\x00' * w
    data = zlib.compress(row * h, 9)
    png = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0)) \
        + chunk(b'IDAT', data) + chunk(b'IEND', b'')
    open(out, 'wb').write(png)


if __name__ == '__main__':
    main()
