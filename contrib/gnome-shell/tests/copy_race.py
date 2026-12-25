#!/usr/bin/env python3
# X programs that copy at awkward moments, for run_clipboard.sh (its header says which cell is which):
#   race DISPLAY DISPLAY SELECTION ROUNDS  a program on each display copies, one right after the other (0 to 4 ms), in
#            turn the first and the second one last; then both displays are asked for the text. One line per round that
#            is not right, and "race SELECTION: N of ROUNDS right"
#   slow DISPLAY  a program copies "old text" and takes 0.3 s to hand it over; another copies "new text" while the first
#            still works on that. Says READY when the first has answered, then stays and answers until it is killed
#   ends DISPLAY TEXT  a program copies TEXT, hands it over once (GNOME's clipboard manager asks at once), and ends
# XAUTHORITY has to let it onto the displays. Needs python3-xlib. SPDX-License-Identifier: MIT
import select
import sys
import time

from Xlib import X, Xatom, display
from Xlib.protocol import display as protocol
from Xlib.protocol import event


def connect(name):
    # python-xlib has one table of event codes for all its displays, and the codes differ from server to server
    protocol.Display.event_classes = event.event_class.copy()
    d = display.Display(name)
    d.display.event_classes = protocol.Display.event_classes
    return d


class Program:
    """One X client that can copy and paste. delay: how long it takes to hand over the text."""

    def __init__(self, name, selection='CLIPBOARD', delay=0):
        self.d = connect(name)
        self.name = self.d.get_display_name()
        self.w = self.d.screen().root.create_window(0, 0, 1, 1, 0, X.CopyFromParent, event_mask=X.PropertyChangeMask)
        self.a = {n: self.d.intern_atom(n) for n in (selection, 'TARGETS', 'UTF8_STRING', 'COPY_RACE')}
        self.sel, self.delay, self.text, self.todo, self.got, self.asked = self.a[selection], delay, None, [], None, 0
        self.d.sync()

    def copy(self, text):
        self.text = text
        self.w.set_selection_owner(self.sel, X.CurrentTime)
        self.d.flush()

    def paste(self):
        self.got = None
        self.w.convert_selection(self.sel, self.a['UTF8_STRING'], self.a['COPY_RACE'], X.CurrentTime)
        self.d.flush()

    def take(self, e):
        if e.type == X.SelectionRequest:
            text = e.target == self.a['UTF8_STRING']
            late = self.delay if text else 0
            self.asked += text
            self.todo.append((time.monotonic() + late, e))
        elif e.type == X.SelectionNotify:
            v = e.property and self.w.get_full_property(e.property, X.AnyPropertyType)
            self.got = v.value.decode('utf-8', 'replace') if v else ''

    def step(self):
        while self.d.pending_events():
            self.take(self.d.next_event())
        for item in [i for i in self.todo if i[0] <= time.monotonic()]:
            self.todo.remove(item)
            e, p = item[1], item[1].property or item[1].target
            if e.target == self.a['TARGETS']:
                e.requestor.change_property(p, Xatom.ATOM, 32, [self.a['TARGETS'], self.a['UTF8_STRING']])
            elif e.target == self.a['UTF8_STRING']:
                e.requestor.change_property(p, self.a['UTF8_STRING'], 8, self.text.encode())
            else:
                p = X.NONE
            e.requestor.send_event(event.SelectionNotify(time=e.time, requestor=e.requestor, selection=e.selection,
                                                         target=e.target, property=p))
        self.d.flush()


def run(programs, seconds, done=lambda: False):
    end = time.monotonic() + seconds
    while time.monotonic() < end and not done():
        for p in programs:
            p.step()
        select.select([p.d for p in programs], [], [], 0.01)
    return done()


def race(one, two, selection, rounds):
    p, readers = [Program(n, selection) for n in (one, two)], [Program(n, selection) for n in (one, two)]
    right = 0
    for i in range(rounds):
        last, gap = i % 2, (0, 0, 0.0005, 0.002, 0.004)[i // 2 % 5]
        texts = ['%s %d on %s' % (selection, i, q.name) for q in p]
        p[1 - last].copy(texts[1 - last])
        if gap >= 0.002:
            p[1 - last].d.sync()  # (a busy server may take longer than that to get to the first one)
        time.sleep(gap)
        p[last].copy(texts[last])
        run(p + readers, 0.3)
        for r in readers:
            r.paste()
        run(p + readers, 5, lambda: all(r.got is not None for r in readers))
        got = [r.got for r in readers]
        # (within 1 ms of the server's clock neither is the later one)
        want = [texts[last]] if gap >= 0.002 else texts
        if got[0] == got[1] and got[0] in want:
            right += 1
        else:
            print('     round %d, %g ms, %s last: pasted %r' % (i + 1, gap * 1000, p[last].name, got), flush=True)
    print('race %s: %d of %d right' % (selection, right, rounds), flush=True)


def slow(name):
    old, new = Program(name, delay=0.3), Program(name)
    old.copy('old text')
    if not run([old], 10, lambda: old.asked):
        sys.exit('nobody asked for the old text')
    new.copy('new text')
    run([old, new], 0.6)
    print('READY', flush=True)
    run([old, new], 60)


def ends(name, text):
    p = Program(name)
    p.copy(text)
    run([p], 5, lambda: p.asked)
    run([p], 0.3)


if __name__ == '__main__':
    mode, args = sys.argv[1], sys.argv[2:]
    if mode == 'race':
        race(args[0], args[1], args[2], int(args[3]))
    elif mode == 'slow':
        slow(args[0])
    else:
        ends(args[0], args[1])
