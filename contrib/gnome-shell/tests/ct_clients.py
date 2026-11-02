#!/usr/bin/env python3
"""ct_clients.py: two event-logging clients for run_ct_input.sh.

  ct_clients.py gtk4 LOG TITLE [plain|header|shadow]
                                 a native GTK 4 window on the headless shell's Wayland socket;
                                 header adds a GtkHeaderBar, shadow is undecorated with a CSS
                                 box-shadow (the CSD shadow margin a GtkWindow resizes from)
  ct_clients.py x11 LOG TITLE [fixed]
                                 an Xlib window on GNOME's own Xwayland (DISPLAY/XAUTHORITY) or
                                 the bridge's display; fixed sets WM_NORMAL_HINTS min = max =
                                 320x220 (a window that cannot be resized).  It also logs its
                                 _NET_FRAME_EXTENTS ({"kind": "extents"}) whenever they change

Every received event is one JSON line in LOG: {"kind": "motion"|"press"|"release"|"key"|
"geometry", ...}.  Pointer positions are window-local (the content's origin, below the desktop's
title bar); the test compares them with the click's desktop position.  Runs until killed.
SPDX-License-Identifier: MIT
"""
import json
import select
import sys
import time


def main():
    mode, log_path, title = sys.argv[1], sys.argv[2], sys.argv[3]
    log = open(log_path, 'a', buffering=1)

    def record(kind, **fields):
        fields.update(kind=kind, t=time.monotonic())
        log.write(json.dumps(fields) + '\n')

    if mode == 'gtk4':
        import gi
        gi.require_version('Gdk', '4.0')
        gi.require_version('Gtk', '4.0')
        from gi.repository import Gdk, GLib, Gtk

        variant = sys.argv[4] if len(sys.argv) > 4 else 'plain'
        w = Gtk.Window()
        w.set_title(title)
        w.set_default_size(320, 220)
        if variant == 'header':
            w.set_titlebar(Gtk.HeaderBar())
            w.set_child(Gtk.Label(label='header'))
        elif variant == 'shadow':
            # no visible decoration (an empty, hidden header bar), but GTK keeps the CSD
            # shadow margin that a client-side-decorated window resizes from
            bar = Gtk.HeaderBar()
            bar.set_visible(False)
            w.set_titlebar(bar)
            w.add_css_class('csd')
            css = Gtk.CssProvider()
            css.load_from_data(b'window.csd { box-shadow: 0 0 24px 24px rgba(0,0,0,0.6); '
                               b'border-radius: 8px; }')
            Gtk.StyleContext.add_provider_for_display(
                Gdk.Display.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
            w.set_child(Gtk.Label(label='shadow'))
        elif variant != 'plain':
            sys.exit(f'ct_clients.py: unknown gtk4 variant {variant!r}')
        motion = Gtk.EventControllerMotion()
        motion.connect('motion', lambda _c, x, y: record('motion', x=x, y=y))
        w.add_controller(motion)
        click = Gtk.GestureClick()
        click.connect('pressed', lambda g, n, x, y:
                      record('press', button=g.get_button(), n=n, x=x, y=y))
        click.connect('released', lambda g, n, x, y:
                      record('release', button=g.get_button(), n=n, x=x, y=y))
        w.add_controller(click)
        key = Gtk.EventControllerKey()
        key.connect('key-pressed', lambda _c, val, code, state:
                    record('key', key=Gdk.keyval_name(val), keyval=val, code=code, pressed=True))
        key.connect('key-released', lambda _c, val, code, state:
                    record('key', key=Gdk.keyval_name(val), keyval=val, code=code, pressed=False))
        w.add_controller(key)
        w.present()
        loop = GLib.MainLoop()
        geometry = [0, 0]
        mapped = [False]

        def size():
            if w.get_mapped() and not mapped[0]:
                mapped[0] = True
                record('mapped')
            if (w.get_width(), w.get_height()) != tuple(geometry):
                geometry[:] = [w.get_width(), w.get_height()]
                record('geometry', width=geometry[0], height=geometry[1])
            return GLib.SOURCE_CONTINUE
        GLib.timeout_add(100, size)
        w.connect('destroy', lambda *_: loop.quit())
        loop.run()
        return

    if mode == 'x11':
        import Xlib.display
        import Xlib.X
        import Xlib.Xutil
        from Xlib import error

        d = Xlib.display.Display()
        screen = d.screen()
        w = screen.root.create_window(50, 100, 320, 220, 0, screen.root_depth,
                                      Xlib.X.InputOutput, Xlib.X.CopyFromParent,
                                      background_pixel=screen.white_pixel,
                                      event_mask=(Xlib.X.ExposureMask | Xlib.X.ButtonPressMask |
                                                  Xlib.X.ButtonReleaseMask | Xlib.X.PointerMotionMask |
                                                  Xlib.X.KeyPressMask | Xlib.X.KeyReleaseMask |
                                                  Xlib.X.StructureNotifyMask))
        w.set_wm_name(title)
        w.set_wm_class('ct', 'ct')
        if len(sys.argv) > 4 and sys.argv[4] == 'fixed':
            w.set_wm_normal_hints(flags=Xlib.Xutil.PMinSize | Xlib.Xutil.PMaxSize,
                                  min_width=320, min_height=220, max_width=320, max_height=220)
        elif len(sys.argv) > 4:
            sys.exit(f'ct_clients.py: unknown x11 variant {sys.argv[4]!r}')
        w.change_attributes(event_mask=(Xlib.X.ExposureMask | Xlib.X.ButtonPressMask |
                                        Xlib.X.ButtonReleaseMask | Xlib.X.PointerMotionMask |
                                        Xlib.X.KeyPressMask | Xlib.X.KeyReleaseMask |
                                        Xlib.X.StructureNotifyMask | Xlib.X.PropertyChangeMask))
        extents_atom = d.intern_atom('_NET_FRAME_EXTENTS')
        w.map()
        d.flush()
        g = w.get_geometry()
        record('geometry', width=g.width, height=g.height)

        def extents():
            prop = w.get_full_property(extents_atom, Xlib.X.AnyPropertyType)
            record('extents', value=list(prop.value) if prop else None)
        while True:
            try:
                if not d.pending_events():
                    select.select([d.fileno()], [], [], 0.2)
                while d.pending_events():
                    e = d.next_event()
                    if e.type == Xlib.X.MotionNotify:
                        record('motion', x=e.event_x, y=e.event_y,
                               root_x=e.root_x, root_y=e.root_y)
                    elif e.type == Xlib.X.ButtonPress:
                        record('press', button=e.detail, x=e.event_x, y=e.event_y,
                               root_x=e.root_x, root_y=e.root_y)
                    elif e.type == Xlib.X.PropertyNotify and e.atom == extents_atom:
                        extents()
                    elif e.type == Xlib.X.ButtonRelease:
                        record('release', button=e.detail, x=e.event_x, y=e.event_y)
                    elif e.type == Xlib.X.KeyPress:
                        record('key', key=keyname(d, e.detail), code=e.detail, pressed=True)
                    elif e.type == Xlib.X.KeyRelease:
                        record('key', key=keyname(d, e.detail), code=e.detail, pressed=False)
                    elif e.type == Xlib.X.ConfigureNotify:
                        record('geometry', width=e.width, height=e.height)
            except error.XError as e:
                print(f'ct_clients.py x11: {e}', file=sys.stderr, flush=True)
        return

    sys.exit(f'ct_clients.py: unknown mode {mode!r}')


def keyname(d, code):
    from Xlib import XK
    keysym = d.keycode_to_keysym(code, 0)
    return XK.keysym_to_string(keysym) or hex(keysym)


if __name__ == '__main__':
    main()
