#!/usr/bin/env python3
"""A GTK 3 menu, for run_grabs.sh: a window with a GtkMenuButton and a popup menu, opened by a real click
(ct_input.py) on the button, taking the pointer as a menu does (gdk_seat_grab), and closing on an outside click.
Prints the X window's root origin and the button's root position once shown, "menu shown"/"menu hidden", the seat
devices and, while the menu is up, the status of a core GrabPointer from a connection with no window (on the
bridge that measures the agent's grab of device 2, not GTK's) and of a second connection's XIGrabDevice of the
GTK toplevel's ClientPointer (AlreadyGrabbed while the menu holds it).
SPDX-License-Identifier: MIT
"""
import os
import sys
import time

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
gi.require_version('GdkX11', '3.0')
from gi.repository import Gdk, GdkX11, GLib, Gtk
from Xlib import X, display as xdisplay
from Xlib.ext import xinput
from Xlib.protocol import rq


class GetClientPointer(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(45), rq.RequestLength(), rq.Window('window'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'), rq.ReplyLength(),
                       rq.Card8('set'), rq.Pad(1), rq.Card16('deviceid'), rq.Pad(20))


def main():
    stop = sys.argv[1]
    d = xdisplay.Display()
    d.xinput_query_version()
    out = {'shown': 0, 'hidden': 0}

    win = Gtk.Window(title='gtk-menu-probe')
    win.set_default_size(360, 240)
    win.set_wmclass('gtk-menu-probe', 'GtkMenuProbe')
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    button = Gtk.MenuButton(label='Menu')
    menu = Gtk.Menu()
    for text in ('One', 'Two'):
        menu.append(Gtk.MenuItem(label=text))
    menu.show_all()
    button.set_popup(menu)
    box.pack_start(button, False, False, 20)
    win.add(box)

    def shown(*_):
        out['shown'] += 1
        print('menu shown', flush=True)

    def hidden(*_):
        out['hidden'] += 1
        print('menu hidden', flush=True)

    menu.connect('show', shown)
    menu.connect('hide', hidden)

    def button_pressed(*_):
        print('button press', flush=True)
        return False

    button.connect('button-press-event', button_pressed)
    win.show_all()
    win.present()

    state = {'mapped': None, 'printed': False, 'xid': None, 'asked': False}

    def focus_id():
        f = d.get_input_focus().focus
        return f if isinstance(f, int) else f.id

    def report():
        if state['printed']:
            return False
        gdkwin = win.get_window()
        if gdkwin is None or not win.get_mapped():
            return True
        if not isinstance(gdkwin, GdkX11.X11Window):
            return True
        if state['xid'] is None:
            state['xid'] = GdkX11.X11Window.get_xid(gdkwin)
            state['mapped'] = time.monotonic()
        if focus_id() != state['xid']:
            if not state['asked'] and time.monotonic() - state['mapped'] > 1.0:
                dw = d.create_resource_object('window', state['xid'])
                dw.set_input_focus(X.RevertToParent, X.CurrentTime)
                d.sync()
                state['asked'] = True
            return True
        state['printed'] = True
        print(f'xid {state["xid"]:#x}', flush=True)
        ok, ox, oy = gdkwin.get_origin()
        bx, by = button.translate_coordinates(win, 0, 0)
        bx, by = gdkwin.get_root_coords(bx, by)
        alloc = button.get_allocation()
        print(f'origin {ox} {oy}', flush=True)
        print(f'button {bx + alloc.width // 2} {by + alloc.height // 2}', flush=True)
        print(f'outside {ox + 320} {oy + 200}', flush=True)
        seat = Gdk.Display.get_default().get_default_seat()
        for role, dev in (('pointer', seat.get_pointer()), ('keyboard', seat.get_keyboard())):
            print('seat ' + role + ' ' + (dev.get_name() if dev else 'none'), flush=True)
        print('ready focus=1', flush=True)
        return False

    GLib.timeout_add(200, report)

    state_grab = {'checked': False}

    def check_grab():
        if out['shown'] and not state_grab['checked']:
            state_grab['checked'] = True
            r = d.screen().root.grab_pointer(
                False, X.ButtonPressMask, X.GrabModeAsync, X.GrabModeAsync, X.NONE, X.NONE, X.CurrentTime)
            d.sync()
            print(f'core-grab-while-open {r}', flush=True)
            if r == X.GrabSuccess:
                d.ungrab_pointer(X.CurrentTime)
                d.sync()
            # the menu really holds the GTK toplevel's ClientPointer: a second
            # connection's XIGrabDevice of that device must be refused
            if state['xid'] is not None:
                od = xdisplay.Display()
                od.xinput_query_version()
                xi = od.query_extension('XInputExtension').major_opcode
                cp = GetClientPointer(display=od.display, opcode=xi, window=state['xid'])
                print(f'menu-clientpointer {cp.deviceid} set {cp.set}', flush=True)
                gtkw = od.create_resource_object('window', state['xid'])
                r = gtkw.xinput_grab_device(cp.deviceid, X.CurrentTime, X.GrabModeAsync,
                                            X.GrabModeAsync, False,
                                            xinput.ButtonPressMask | xinput.ButtonReleaseMask)
                od.sync()
                print(f'menu-xigrab device={cp.deviceid} status={r.status}', flush=True)
                if r.status == 0:
                    od.xinput_ungrab_device(cp.deviceid, X.CurrentTime)
                    od.sync()
                od.close()
        return True

    GLib.timeout_add(200, check_grab)

    def poll():
        if os.path.exists(stop):
            Gtk.main_quit()
            return False
        return True

    GLib.timeout_add(100, poll)
    Gtk.main()
    print(f'menu shown {out["shown"]} hidden {out["hidden"]}', flush=True)
    return 0


if __name__ == '__main__':
    sys.exit(main())
