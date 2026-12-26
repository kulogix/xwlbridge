#!/usr/bin/env python3
"""session_resources.py: the X resources of DISPLAY, for run_session_resources.sh.

  now         RESOURCE_MANAGER's lines, sorted, and the dpi and cursor size XSETTINGS has
  watch LOG   Xft.dpi and Xcursor.size after every change: a line "T DPI SIZE" each, T in monotonic milliseconds

SPDX-License-Identifier: MIT
"""
import struct
import sys
import time

from Xlib import X, Xatom, display

d = display.Display()
root = d.screen().root


def lines():
    # (in one request: python-xlib reads a long property in parts, which can be of two texts)
    p = root.get_property(Xatom.RESOURCE_MANAGER, Xatom.STRING, 0, 1 << 16)
    text = p.value if p else b''
    return sorted((text if isinstance(text, bytes) else text.encode('latin-1')).decode('latin-1').splitlines())


def value(name):
    return next((v.strip() for k, _, v in (line.partition(':') for line in lines()) if k == name), 'none')


def xsettings(names):
    atom = d.intern_atom('_XSETTINGS_SETTINGS')
    data = bytes(d.get_selection_owner(d.intern_atom('_XSETTINGS_S0')).get_full_property(atom, atom).value)
    at, got = 12, {}
    for _ in range(struct.unpack_from('<I', data, 8)[0]):
        kind, n = data[at], struct.unpack_from('<H', data, at + 2)[0]
        name = data[at + 4:at + 4 + n].decode()
        at += 4 + (n + 3 & ~3) + 4
        number = struct.unpack_from('<I', data, at)[0]
        got[name] = number
        at += 4 + (number + 3 & ~3 if kind == 1 else 4 if kind == 2 else 0)
    return [got.get(n, 0) for n in names]


if sys.argv[1] == 'now':
    print('\n'.join(lines()))
    dpi, size = xsettings(['Xft/DPI', 'Gtk/CursorThemeSize'])
    print('XSETTINGS', dpi // 1024, size)
else:
    root.change_attributes(event_mask=X.PropertyChangeMask)
    with open(sys.argv[2], 'w', buffering=1) as log:
        while True:
            print(round(time.monotonic() * 1000), value('Xft.dpi'), value('Xcursor.size'), file=log)
            while (e := d.next_event()).type != X.PropertyNotify or e.atom != Xatom.RESOURCE_MANAGER:
                pass
