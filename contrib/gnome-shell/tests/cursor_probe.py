#!/usr/bin/env python3
"""cursor_probe.py: an X client with one window and a cursor of known size and hotspot, for run_cursor_hidpi.sh.

  cursor_probe.py TITLE X Y W H CURSOR STOPFILE

The window (X pixels, USPosition/USSize, _MOTIF_WM_HINTS decorations 0, white) shows CURSOR, which is one of
  image:WxH+XHOT+YHOT   an ARGB image built here (libXcursor XcursorImageLoadCursor): opaque except a transparent
                        frame, an asymmetric pattern, a single red pixel on the hotspot
  theme:NAME            a themed cursor (XcursorLibraryLoadCursor; XCURSOR_THEME/XCURSOR_SIZE choose it)
The probe prints the cursor's XFixes image size and hotspot as the X server has them ("x cursor WxH hot X,Y"),
then waits until STOPFILE exists. Needs libX11, libXcursor and libXfixes (ctypes), nothing else.
SPDX-License-Identifier: MIT
"""
import ctypes
import os
import sys
import time

X = ctypes.CDLL('libX11.so.6')
XC = ctypes.CDLL('libXcursor.so.1')
XF = ctypes.CDLL('libXfixes.so.3')


class XcursorImage(ctypes.Structure):
    _fields_ = [('version', ctypes.c_uint), ('size', ctypes.c_uint), ('width', ctypes.c_uint),
                ('height', ctypes.c_uint), ('xhot', ctypes.c_uint), ('yhot', ctypes.c_uint),
                ('delay', ctypes.c_uint), ('pixels', ctypes.POINTER(ctypes.c_uint))]


class XFixesCursorImage(ctypes.Structure):
    _fields_ = [('x', ctypes.c_short), ('y', ctypes.c_short), ('width', ctypes.c_ushort),
                ('height', ctypes.c_ushort), ('xhot', ctypes.c_ushort), ('yhot', ctypes.c_ushort),
                ('cursor_serial', ctypes.c_ulong), ('pixels', ctypes.POINTER(ctypes.c_ulong)),
                ('atom', ctypes.c_ulong), ('name', ctypes.c_char_p)]


class XSizeHints(ctypes.Structure):
    _fields_ = [('flags', ctypes.c_long), ('x', ctypes.c_int), ('y', ctypes.c_int), ('width', ctypes.c_int),
                ('height', ctypes.c_int), ('min_width', ctypes.c_int), ('min_height', ctypes.c_int),
                ('max_width', ctypes.c_int), ('max_height', ctypes.c_int), ('width_inc', ctypes.c_int),
                ('height_inc', ctypes.c_int), ('min_aspect_x', ctypes.c_int), ('min_aspect_y', ctypes.c_int),
                ('max_aspect_x', ctypes.c_int), ('max_aspect_y', ctypes.c_int), ('base_width', ctypes.c_int),
                ('base_height', ctypes.c_int), ('win_gravity', ctypes.c_int)]


X.XOpenDisplay.restype = ctypes.c_void_p
X.XOpenDisplay.argtypes = [ctypes.c_char_p]
X.XDefaultRootWindow.restype = ctypes.c_ulong
X.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
X.XCreateSimpleWindow.restype = ctypes.c_ulong
X.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int, ctypes.c_uint,
                                  ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong]
X.XStoreName.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_char_p]
X.XInternAtom.restype = ctypes.c_ulong
X.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
X.XChangeProperty.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_int,
                              ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
X.XSetWMNormalHints.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XSizeHints)]
X.XDefineCursor.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong]
X.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
X.XFlush.argtypes = [ctypes.c_void_p]
X.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
X.XPending.argtypes = [ctypes.c_void_p]
X.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
XC.XcursorImageCreate.restype = ctypes.POINTER(XcursorImage)
XC.XcursorImageCreate.argtypes = [ctypes.c_int, ctypes.c_int]
XC.XcursorImageLoadCursor.restype = ctypes.c_ulong
XC.XcursorImageLoadCursor.argtypes = [ctypes.c_void_p, ctypes.POINTER(XcursorImage)]
XC.XcursorLibraryLoadCursor.restype = ctypes.c_ulong
XC.XcursorLibraryLoadCursor.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
XF.XFixesGetCursorImage.restype = ctypes.POINTER(XFixesCursorImage)
XF.XFixesGetCursorImage.argtypes = [ctypes.c_void_p]
XF.XFixesQueryExtension.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_int), ctypes.POINTER(ctypes.c_int)]


def image_pixel(x, y, w, h, xhot, yhot):
    """Premultiplied ARGB: a transparent 1-pixel frame, an asymmetric opaque pattern inside, red on the hotspot."""
    if (x, y) == (xhot, yhot):
        return 0xffff0000
    if x == 0 or y == 0 or x == w - 1 or y == h - 1:
        return 0
    if (x * 7 + y * 3) % 5 == 0:
        return 0
    return 0xff000000 | ((x * 37) & 0xff) << 8 | ((y * 53) & 0xff)


def main():
    title, x, y, w, h, spec, stop = sys.argv[1:8]
    x, y, w, h = int(x), int(y), int(w), int(h)
    dpy = X.XOpenDisplay(None)
    if not dpy:
        sys.exit('cursor_probe: cannot open display %s' % os.environ.get('DISPLAY'))
    root = X.XDefaultRootWindow(dpy)
    win = X.XCreateSimpleWindow(dpy, root, x, y, w, h, 0, 0, 0xffffff)
    X.XStoreName(dpy, win, title.encode())
    hints = XSizeHints(flags=1 | 2, x=x, y=y, width=w, height=h)  # USPosition | USSize
    X.XSetWMNormalHints(dpy, win, ctypes.byref(hints))
    motif = X.XInternAtom(dpy, b'_MOTIF_WM_HINTS', 0)
    mh = (ctypes.c_long * 5)(2, 0, 0, 0, 0)  # MWM_HINTS_DECORATIONS, decorations 0
    X.XChangeProperty(dpy, win, motif, motif, 32, 0, mh, 5)
    if spec.startswith('image:'):
        size, hx, hy = spec[6:].split('+')
        cw, ch = (int(v) for v in size.split('x'))
        hx, hy = int(hx), int(hy)
        img = XC.XcursorImageCreate(cw, ch)
        img.contents.xhot, img.contents.yhot = hx, hy
        for j in range(ch):
            for i in range(cw):
                img.contents.pixels[j * cw + i] = image_pixel(i, j, cw, ch, hx, hy)
        cursor = XC.XcursorImageLoadCursor(dpy, img)
    elif spec.startswith('theme:'):
        cursor = XC.XcursorLibraryLoadCursor(dpy, spec[6:].encode())
    else:
        sys.exit('cursor_probe: unknown cursor ' + spec)
    if not cursor:
        sys.exit('cursor_probe: no cursor for ' + spec)
    X.XDefineCursor(dpy, win, cursor)
    X.XMapWindow(dpy, win)
    X.XSync(dpy, 0)
    print('window %#x mapped at %d,%d %dx%d with cursor %s' % (win, x, y, w, h, spec), flush=True)
    ev = ctypes.create_string_buffer(256)
    said = None
    while not os.path.exists(stop):
        while X.XPending(dpy):
            X.XNextEvent(dpy, ev)
        ci = XF.XFixesGetCursorImage(dpy)
        if ci:
            c = ci.contents
            now = (c.width, c.height, c.xhot, c.yhot)
            if now != said:
                print('x cursor %dx%d hot %d,%d' % now, flush=True)
                said = now
        time.sleep(0.05)


if __name__ == '__main__':
    main()
