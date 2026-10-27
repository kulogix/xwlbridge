#!/usr/bin/env python3
"""xipointer.py: where an XI2 master pointer of $DISPLAY is, for run_live_scale.sh.

  xipointer.py NAME

The bridge moves the desktop's pointer on shown windows through a master pointer of its own
("xwlbridge-reverse pointer"); the core pointer, which xdotool reads, stays where it was. Prints
"X Y NAME" for the master pointer called NAME: its root position (whole pixels) and the name of the top-level
window under it (empty when none). Exit 1 if there is no such device. Needs libX11 and libXi (ctypes).
SPDX-License-Identifier: MIT
"""
import ctypes
import sys

X = ctypes.CDLL('libX11.so.6')
XI = ctypes.CDLL('libXi.so.6')
XI_ALL_MASTER_DEVICES = 1
XI_MASTER_POINTER = 1


class XIDeviceInfo(ctypes.Structure):
    _fields_ = [('deviceid', ctypes.c_int), ('name', ctypes.c_char_p), ('use', ctypes.c_int),
                ('attachment', ctypes.c_int), ('enabled', ctypes.c_int), ('num_classes', ctypes.c_int),
                ('classes', ctypes.c_void_p)]


class XIButtonState(ctypes.Structure):
    _fields_ = [('mask_len', ctypes.c_int), ('mask', ctypes.POINTER(ctypes.c_ubyte))]


class XIModifierState(ctypes.Structure):
    _fields_ = [('base', ctypes.c_int), ('latched', ctypes.c_int), ('locked', ctypes.c_int),
                ('effective', ctypes.c_int)]


X.XOpenDisplay.restype = ctypes.c_void_p
X.XOpenDisplay.argtypes = [ctypes.c_char_p]
X.XDefaultRootWindow.restype = ctypes.c_ulong
X.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
X.XFetchName.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(ctypes.c_char_p)]
X.XFree.argtypes = [ctypes.c_void_p]
XI.XIQueryDevice.restype = ctypes.POINTER(XIDeviceInfo)
XI.XIQueryDevice.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
XI.XIFreeDeviceInfo.argtypes = [ctypes.POINTER(XIDeviceInfo)]
XI.XIQueryPointer.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_ulong, ctypes.POINTER(ctypes.c_ulong),
                              ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_double),
                              ctypes.POINTER(ctypes.c_double), ctypes.POINTER(ctypes.c_double),
                              ctypes.POINTER(ctypes.c_double), ctypes.POINTER(XIButtonState),
                              ctypes.POINTER(XIModifierState), ctypes.POINTER(XIModifierState)]

d = X.XOpenDisplay(None)
if not d:
    sys.exit('xipointer.py: cannot open the display')
n = ctypes.c_int()
info = XI.XIQueryDevice(d, XI_ALL_MASTER_DEVICES, ctypes.byref(n))
dev = next((info[i].deviceid for i in range(n.value)
            if info[i].use == XI_MASTER_POINTER and info[i].name.decode() == sys.argv[1]), None)
XI.XIFreeDeviceInfo(info)
if dev is None:
    print(f'xipointer.py: no master pointer {sys.argv[1]!r}', file=sys.stderr)
    sys.exit(1)
root = X.XDefaultRootWindow(d)
r, child = ctypes.c_ulong(), ctypes.c_ulong()
rx, ry, wx, wy = ctypes.c_double(), ctypes.c_double(), ctypes.c_double(), ctypes.c_double()
buttons, mods, group = XIButtonState(), XIModifierState(), XIModifierState()
XI.XIQueryPointer(d, dev, root, ctypes.byref(r), ctypes.byref(child), ctypes.byref(rx), ctypes.byref(ry),
                  ctypes.byref(wx), ctypes.byref(wy), ctypes.byref(buttons), ctypes.byref(mods), ctypes.byref(group))
if buttons.mask:
    X.XFree(buttons.mask)
name = ''
if child.value:
    p = ctypes.c_char_p()
    if X.XFetchName(d, child.value, ctypes.byref(p)) and p.value is not None:
        name = p.value.decode('utf-8', 'replace')
print(int(rx.value), int(ry.value), name)
