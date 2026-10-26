#!/usr/bin/env python3
# Helpers for run_reverse_keymap.sh (non-US layouts in shown windows). SPDX-License-Identifier: MIT
#
#   keymap_probe.py inject FIFO READY   a person at the desktop: a RemoteDesktop session of its own (keyboard
#                                       only), so the compositor's seat has a keyboard and sends keys through its
#                                       keymap to the focused surface, as a real keyboard's. Creates READY once
#                                       started, then runs the lines written to FIFO:
#                                         key CODE[+CODE...]  press CODEs in order, release them in reverse
#                                                             (evdev codes: 100+16 is AltGr+Q)
#                                         sleep SECS | mark FILE (creates FILE once every key before it is sent)
#                                         restart (a new session: the seat's keyboard goes and comes back) | quit
#   keymap_probe.py gtk TITLE OUT       a GTK 3 window with one entry; OUT holds the entry's text (rewritten on
#                                       every change), so a test reads what a toolkit made of the keys.
#   keymap_probe.py xev FILE            xev's KeyPress events in FILE, one per line as
#                                       "state keycode keysym name lookup", lookup being what XmbLookupString
#                                       gave (or "-" for nothing, a dead key's press).
import os
import re
import sys
import time


def inject(fifo, ready):
    import dbus
    bus = dbus.SessionBus()
    rd_name = 'org.gnome.Mutter.RemoteDesktop'

    def start():
        path = bus.get_object(rd_name, '/org/gnome/Mutter/RemoteDesktop').CreateSession(dbus_interface=rd_name)
        session = dbus.Interface(bus.get_object(rd_name, path), rd_name + '.Session')
        session.Start()
        return session

    session = start()
    time.sleep(0.3)
    open(ready, 'w').close()
    with open(fifo) as f:
        for line in f:
            words = line.split()
            if not words:
                continue
            if words[0] == 'key':
                codes = [int(c) for c in words[1].split('+')]
                for c in codes:
                    session.NotifyKeyboardKeycode(dbus.UInt32(c), True)
                    time.sleep(0.03)
                for c in reversed(codes):
                    session.NotifyKeyboardKeycode(dbus.UInt32(c), False)
                    time.sleep(0.03)
                time.sleep(0.05)
            elif words[0] == 'sleep':
                time.sleep(float(words[1]))
            elif words[0] == 'mark':
                open(words[1], 'w').close()
            elif words[0] == 'restart':
                session.Stop()
                time.sleep(1.0)
                session = start()
                time.sleep(0.3)
            elif words[0] == 'quit':
                break
    session.Stop()


def gtk(title, out):
    import gi
    gi.require_version('Gtk', '3.0')
    from gi.repository import Gtk

    def save(entry):
        tmp = out + '.tmp'
        with open(tmp, 'w') as f:
            f.write(entry.get_text())
        os.replace(tmp, out)

    w = Gtk.Window(title=title)
    w.set_default_size(320, 80)
    e = Gtk.Entry()
    e.connect('changed', save)
    w.add(e)
    w.connect('destroy', Gtk.main_quit)
    w.show_all()
    save(e)
    Gtk.main()


PRESS = re.compile(r'KeyPress event.*?state (0x[0-9a-f]+), keycode (\d+) \(keysym (0x[0-9a-f]+), ([^)]*)\)'
                   r'.*?XmbLookupString gives (\d+) bytes: (?:\([0-9a-f ]*\) "(.*?)")?\n', re.S)


def xev(path):
    with open(path, encoding='utf-8', errors='replace') as f:
        text = f.read()
    for state, keycode, keysym, name, n, s in PRESS.findall(text):
        print(state, keycode, keysym, name, s if int(n) else '-')


if __name__ == '__main__':
    cmd = sys.argv[1]
    if cmd == 'inject':
        inject(sys.argv[2], sys.argv[3])
    elif cmd == 'gtk':
        gtk(sys.argv[2], sys.argv[3])
    elif cmd == 'xev':
        xev(sys.argv[2])
    else:
        sys.exit(f'keymap_probe: unknown command {cmd!r}')
