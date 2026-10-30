#!/usr/bin/env python3
# An X client with one top-level whose title properties are set byte for byte, for run_titles.sh.
# SPDX-License-Identifier: MIT
#
#   title_probe.py [--net SPEC] [--net-type utf8|string] [--wm SPEC]
#                  [--wm-type string|compound] [--class NAME]
#                  [--go FILE --then-net SPEC --then-wm SPEC] [--stop FILE]
#
# Maps a 240x120 top-level with WM_CLASS "titleprobe", NAME, the properties given (each left unset when not
# given), prints "mapped 0x<id>" and stays until FILE (--stop) exists or 120 s pass. With --go it waits for that
# file and then replaces the properties named with --then-net / --then-wm (a live title change: PropertyNotify),
# and prints "changed". SPEC is the property's bytes:
#   text:STRING      the string's UTF-8 bytes (\0 in STRING is a NUL byte)
#   rep:HEX:N        byte 0xHEX repeated N times (rep:e9:4096 is 4096 bytes of Latin-1 'e acute')
#   urep:STRING:N    STRING's UTF-8 bytes repeated N times
#   hex:HEXBYTES     raw bytes
# _NET_WM_NAME is set with type UTF8_STRING (--net-type string: type STRING, which is not a _NET_WM_NAME), WM_NAME
# with type STRING (--wm-type compound: type COMPOUND_TEXT); both format 8.
import argparse
import os
import sys
import time

from Xlib import X, Xatom, display


def spec(s):
    kind, _, rest = s.partition(':')
    if kind == 'text':
        return rest.replace('\\0', '\0').encode('utf-8')
    if kind == 'rep':
        b, n = rest.split(':')
        return bytes([int(b, 16)]) * int(n)
    if kind == 'urep':
        t, n = rest.rsplit(':', 1)
        return t.encode('utf-8') * int(n)
    if kind == 'hex':
        return bytes.fromhex(rest)
    sys.exit(f'title_probe: bad SPEC {s!r}')


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--net')
    p.add_argument('--net-type', default='utf8')
    p.add_argument('--wm')
    p.add_argument('--wm-type', default='string')
    p.add_argument('--class', dest='klass', default='titleprobe')
    p.add_argument('--go')
    p.add_argument('--then-net')
    p.add_argument('--then-wm')
    p.add_argument('--stop')
    a = p.parse_args()
    d = display.Display()
    utf8 = d.intern_atom('UTF8_STRING')
    net_wm_name = d.intern_atom('_NET_WM_NAME')
    s = d.screen()
    w = s.root.create_window(40, 40, 240, 120, 0, s.root_depth, background_pixel=s.white_pixel,
                             event_mask=X.StructureNotifyMask)
    w.change_property(Xatom.WM_CLASS, Xatom.STRING, 8, a.klass.encode() + b'\0' + a.klass.encode() + b'\0')

    def set_props(net, wm):
        if net is not None:
            w.change_property(net_wm_name, utf8 if a.net_type == 'utf8' else Xatom.STRING, 8, spec(net))
        if wm is not None:
            wm_type = d.intern_atom('COMPOUND_TEXT') if a.wm_type == 'compound' else Xatom.STRING
            w.change_property(Xatom.WM_NAME, wm_type, 8, spec(wm))

    set_props(a.net, a.wm)
    w.map()
    d.sync()
    print(f'mapped {w.id:#x}', flush=True)
    t0 = time.monotonic()
    if a.go:
        while not os.path.exists(a.go) and time.monotonic() - t0 < 120:
            time.sleep(0.05)
        set_props(a.then_net, a.then_wm)
        d.sync()
        print('changed', flush=True)
    while time.monotonic() - t0 < 120 and not (a.stop and os.path.exists(a.stop)):
        time.sleep(0.05)
        while d.pending_events():
            d.next_event()


if __name__ == '__main__':
    main()
