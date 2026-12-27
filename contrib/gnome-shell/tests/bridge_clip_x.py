#!/usr/bin/env python3
# X side of run_clipboard.sh: a selection owner on the bridge's display (DISPLAY) that serves a file as
# UTF8_STRING, text/plain;charset=utf-8 and image/png (TARGETS and TIMESTAMP too), direct when it fits one
# request and in INCR steps otherwise, as an X application does. --empty answers zero bytes; --vanish destroys
# the window right after the first INCR chunk, to test a reader whose owner goes away mid-transfer. --live reads
# the file anew for each request (and FILE.targets, more names for TARGETS, if there is one): a program that
# changes its value and keeps the selection, as x11vnc and Tk do. One INCR transfer at a time: a request during it
# takes its place.
# Needs python3-xlib. SPDX-License-Identifier: MIT
import argparse
import os
import select
import sys

from Xlib import X, Xatom, display, protocol

INC = 128 * 1024


def atom(d, name):
    return d.intern_atom(name)


class Owner:
    def __init__(self, value, mime, empty, vanish, selection, live=None):
        self.d = display.Display()
        self.root = self.d.screen().root
        self.value = b"" if empty else value
        self.empty = empty
        self.live = live
        self.vanish = vanish
        self.selection = atom(self.d, selection)
        self.targets = atom(self.d, "TARGETS")
        self.timestamp = atom(self.d, "TIMESTAMP")
        self.incr = atom(self.d, "INCR")
        self.atom_type = Xatom.ATOM
        self.offers = [b"UTF8_STRING", b"text/plain;charset=utf-8", b"text/plain", b"STRING", b"image/png"]
        if mime.encode() not in self.offers:
            self.offers.append(mime.encode())
        self.offers = [(n, atom(self.d, n.decode())) for n in self.offers]
        s = self.d.screen()
        self.win = self.root.create_window(0, 0, 1, 1, 0, s.root_depth, X.InputOutput, X.CopyFromParent,
                                           event_mask=X.PropertyChangeMask)
        self.win.set_selection_owner(self.selection, X.CurrentTime)
        self.d.flush()
        self.mode = None
        self.out = None

    def notify(self, e, prop):
        ev = protocol.event.SelectionNotify(time=e.time, requestor=e.requestor, selection=e.selection,
                                           target=e.target, property=prop)
        e.requestor.send_event(ev, event_mask=X.NoEventMask)
        self.d.flush()

    def begin(self, e, prop):
        self.out = (e.requestor, prop, e.target)

    def chunk(self):
        requestor, prop, target = self.out
        off = self.offset
        end = min(off + INC, len(self.value))
        data = self.value[off:end]
        requestor.change_property(prop, target, 8, data)
        self.offset = end
        self.d.flush()
        if not data:
            self.mode = None
            self.out = None
        elif self.vanish:
            # the owner goes away after its first INCR chunk
            self.win.destroy()
            self.d.flush()
            self.d.close()
            sys.exit(0)
        else:
            self.mode = "incr"

    def request(self, e):
        if e.owner != self.win:
            return
        prop = e.property if e.property != X.NONE else e.target
        more = []
        if self.live:
            with open(self.live, "rb") as f:
                self.value = f.read()
            if os.path.exists(self.live + ".targets"):
                with open(self.live + ".targets") as f:
                    more = [atom(self.d, n) for n in f.read().split()]
        if e.target == self.targets:
            vals = [self.targets, self.timestamp] + [a for _, a in self.offers] + more
            e.requestor.change_property(prop, self.atom_type, 32, vals)
            self.notify(e, prop)
        elif e.target == self.timestamp:
            e.requestor.change_property(prop, Xatom.INTEGER, 32, [X.CurrentTime])
            self.notify(e, prop)
        elif any(e.target == a for _, a in self.offers):
            e.requestor.change_attributes(event_mask=X.PropertyChangeMask)
            if self.empty or len(self.value) + 1024 <= self.d.display.info.max_request_length * 4:
                e.requestor.change_property(prop, e.target, 8, self.value)
                self.notify(e, prop)
            else:
                e.requestor.change_property(prop, self.incr, 32, [len(self.value)])
                self.notify(e, prop)
                self.begin(e, prop)
                self.offset = 0
                self.mode = "header"
        else:
            self.notify(e, X.NONE)
        self.d.flush()

    def deleted(self, e):
        if self.mode == "header" and e.window == self.out[0] and e.atom == self.out[1]:
            self.chunk()
        elif self.mode == "incr" and e.window == self.out[0] and e.atom == self.out[1]:
            self.chunk()

    def run(self):
        while True:
            while self.d.pending_events():
                e = self.d.next_event()
                if e.type == X.SelectionRequest:
                    self.request(e)
                elif e.type == X.PropertyNotify and e.state == X.PropertyDelete:
                    self.deleted(e)
            r, _, _ = select.select([self.d.fileno()], [], [], 1.0)
            if not r:
                continue


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--value", required=True)
    p.add_argument("--selection", default="clipboard")
    p.add_argument("--type", default="text/plain;charset=utf-8")
    p.add_argument("--empty", action="store_true")
    p.add_argument("--vanish", action="store_true")
    p.add_argument("--live", action="store_true")
    a = p.parse_args()
    with open(a.value, "rb") as f:
        value = f.read()
    o = Owner(value, a.type, a.empty, a.vanish, "PRIMARY" if a.selection.lower() == "primary" else "CLIPBOARD",
              a.value if a.live else None)
    print("READY", flush=True)
    o.run()


if __name__ == "__main__":
    main()
