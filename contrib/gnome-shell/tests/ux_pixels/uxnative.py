#!/usr/bin/env python3
"""uxnative.py: the native libadwaita reference window of the V0a harness (R for the frame: corners, header, shadow).

  uxnative.py --title uxnat --w W --h H --scheme light|dark --log FILE --stop FILE

An Adw.ApplicationWindow whose content is an Adw.ToolbarView (as tests/p4_decor's reference): an Adw.HeaderBar on
top and, under it, a widget of exactly W x H application (logical) px that shows uxpattern's frame 0 at the surface's
scale, one pattern pixel per device pixel: the same pixels the bridged uxpattern shows at S, so a crop of a corner, the
header or the shadow of this window is comparable pixel for pixel with the bridge's. The colour scheme is forced (Adwaita's
light or dark) to the one the desktop is set to. It logs its size and scale to --log; --stop closes it.
SPDX-License-Identifier: MIT
"""
import argparse
import json
import os
import sys

import gi
gi.require_version('Gtk', '4.0')
gi.require_version('Gdk', '4.0')
gi.require_version('Gsk', '4.0')
gi.require_version('Graphene', '1.0')
gi.require_version('Adw', '1')
from gi.repository import Adw, Gdk, GLib, GObject, Graphene, Gsk, Gtk  # noqa: E402

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import uxpattern  # noqa: E402


def pattern_widget(w, h, note):
    """uxpattern's frame 0 at W x H logical px, one pattern pixel per device pixel: a cairo image surface at the
    surface's scale painted 1:1 (Gtk.DrawingArea), or, without pycairo, a texture drawn with nearest filtering."""
    try:
        import cairo
        gi.require_foreign('cairo')
    except Exception:  # no pycairo, or no cairo support in PyGObject
        cairo = None
    if cairo is not None:
        cache = {}
        area = Gtk.DrawingArea()
        area.set_content_width(w)
        area.set_content_height(h)

        def draw(a, cr, _aw, _ah):
            s = max(1, int(round(a.get_native().get_surface().get_scale()))) if a.get_native() else a.get_scale_factor()
            if cache.get('s') != s:
                pw, ph = w * s, h * s
                data = bytearray(uxpattern.zpixmap(pw, ph, 0))
                img = cairo.ImageSurface.create_for_data(data, cairo.FORMAT_RGB24, pw, ph, pw * 4)
                img.set_device_scale(s, s)
                cache.update(s=s, img=img, data=data)
                note(kind='texture', how='cairo', w=pw, h=ph, scale=s)
            cr.set_source_surface(cache['img'], 0, 0)
            cr.get_source().set_filter(cairo.FILTER_NEAREST)
            cr.paint()

        area.set_draw_func(draw)
        widget = area
    else:
        widget = Pattern(w, h, note)
    widget.set_halign(Gtk.Align.START)
    widget.set_valign(Gtk.Align.START)
    widget.set_hexpand(False)
    widget.set_vexpand(False)
    return widget


class Pattern(Gtk.Widget):
    """The texture variant of pattern_widget (no pycairo)."""

    def __init__(self, w, h, note):
        super().__init__()
        self.w, self.h, self.note = w, h, note
        self.tex, self.tex_scale = None, None

    def do_measure(self, orientation, for_size):
        n = self.w if orientation == Gtk.Orientation.HORIZONTAL else self.h
        return n, n, -1, -1

    def do_snapshot(self, snap):
        native = self.get_native()
        surf = native.get_surface() if native else None
        scale = surf.get_scale() if surf is not None and hasattr(surf, 'get_scale') else self.get_scale_factor()
        s = max(1, int(round(scale)))
        if self.tex is None or self.tex_scale != s:
            pw, ph = self.w * s, self.h * s
            data = GLib.Bytes.new(uxpattern.zpixmap(pw, ph, 0))
            self.tex = Gdk.MemoryTexture.new(pw, ph, Gdk.MemoryFormat.B8G8R8X8, data, pw * 4)
            self.tex_scale = s
            self.note(kind='texture', how='texture', w=pw, h=ph, scale=scale)
        rect = Graphene.Rect().init(0, 0, self.w, self.h)
        snap.append_scaled_texture(self.tex, Gsk.ScalingFilter.NEAREST, rect)


GObject.type_register(Pattern)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--title', default='uxnat')
    ap.add_argument("--w", type=int, default=360)
    ap.add_argument("--h", type=int, default=240)
    ap.add_argument('--scheme', choices=('light', 'dark'), default='light')
    ap.add_argument('--log', default='')
    ap.add_argument('--stop', required=True)
    a = ap.parse_args()
    log = open(a.log, 'a', buffering=1) if a.log else None

    def note(**rec):
        if log:
            rec['t'] = round(GLib.get_monotonic_time() / 1e6, 4)
            log.write(json.dumps(rec) + '\n')

    app = Adw.Application(application_id='dev.xwlbridge.UxNative')

    def on_activate(_app):
        Adw.StyleManager.get_default().set_color_scheme(
            Adw.ColorScheme.FORCE_DARK if a.scheme == 'dark' else Adw.ColorScheme.FORCE_LIGHT)
        view = Adw.ToolbarView()
        view.add_top_bar(Adw.HeaderBar())
        pat = pattern_widget(a.w, a.h, note)
        view.set_content(pat)
        win = Adw.ApplicationWindow(application=app, title=a.title, content=view)
        win.set_default_size(a.w, a.h)
        last = [None]

        def tick():
            if os.path.exists(a.stop):
                win.close()
                return GLib.SOURCE_REMOVE
            surf = win.get_surface()
            cur = (win.get_width(), win.get_height(), pat.get_width(), pat.get_height(),
                   surf.get_scale() if surf is not None else 0)
            if cur != last[0]:
                last[0] = cur
                note(kind='size', w=cur[0], h=cur[1], content=[cur[2], cur[3]], scale=cur[4])
            return GLib.SOURCE_CONTINUE

        GLib.timeout_add(100, tick)
        win.present()

    app.connect('activate', on_activate)
    return app.run([])


if __name__ == '__main__':
    sys.exit(main())
