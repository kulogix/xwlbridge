#!/usr/bin/env python3
# The window geometry of every shown window, read from the bridge's own protocol log (WAYLAND_DEBUG=client, the
# wayland-rs lines "[time][rs] -> interface@id.request(args)"; a log without them, of a bridge on the system
# libwayland, is read whole, "#" form too). Other lines in the log are not the bridge's: its own log lines, and an
# Xwayland engine's libwayland lines ("[time] {Queue} -> ...", WAYLAND_DEBUG is inherited, and its object ids are
# another connection's); such a line written into the middle of a wayland-rs line is taken out and the cut line
# joined again with its rest, which starts the next line. xdg_surface.set_window_geometry is
# double-buffered state that the next wl_surface.commit applies, and mutter intersects the geometry with what the
# surface covers at every commit (meta_wayland_xdg_surface_post_apply_state): a geometry on a commit without a
# buffer intersects to nothing and mutter logs "Client provided invalid window geometry ... Working around.", and a
# geometry larger than the buffer is cut silently. So, at each commit of a surface with an xdg_surface:
#   empty    a geometry is sent with a commit that leaves the surface without a buffer;
#   outside  a geometry is sent that does not lie within what the commit makes the surface (its viewport
#            destination, or its buffer / buffer scale);
#   stale    the geometry in force no longer lies within it (a new buffer came without its geometry).
# This is stricter than mutter, which also counts the surface's subsurfaces: the bridge's window geometry is the
# parent surface's visible frame (the header lies inside it; the drop shadow and the resize margins, 12 px on every
# side, lie outside it, mutter still picks the margins through the surface's input region).
# Usage: window_geometry_check.py [LOG] (stdin by default). Prints each violation and a summary line
#   "geometries N commits N with-geometry N empty N outside N stale N popup-geometries N" (the last: the geometries
#   sent for xdg_popup surfaces, which the counts before include); exit status 1 when any violation was seen.
# SPDX-License-Identifier: MIT
import re
import sys

MSG = re.compile(r'->\s*([A-Za-z_0-9]+)[@#](\d+)\.([A-Za-z_0-9]+)\((.*)\)\s*$')
OBJ = re.compile(r'(?:new id\s+)?([A-Za-z_0-9]+|\[unknown\])[@#](\d+)$')
UNSET = object()
RS = '[rs]'
# the start of a line that is not a wayland-rs protocol line: libwayland's "[time] " and the bridge's own log
OTHER = re.compile(r'\[\d+\.\d+\] |xwlbridge: ')


def own_lines(text):
    """(line number, line) of the bridge's own protocol lines, each whole (see the header)."""
    lines = text.split('\n')
    if RS not in text:
        return list(enumerate(lines, 1))
    out, pending = [], None
    for n, line in enumerate(lines, 1):
        if pending is not None:
            n, line = pending[0], pending[1] + line
            pending = None
        i = line.find(RS)
        if i < 0:
            continue
        m = OTHER.search(line, i + len(RS))
        if m:
            pending = (n, line[:m.start()])
            continue
        out.append((n, line))
    return out


def args_of(text):
    return [a.strip() for a in text.split(',')] if text.strip() else []


def obj(arg):
    m = OBJ.match(arg)
    return int(m.group(2)) if m and int(m.group(2)) else None


class Surface:
    def __init__(self):
        self.xdg = False
        self.popup = False       # its xdg_surface has the xdg_popup role
        self.buf = None          # (w, h) of the attached buffer, in buffer pixels
        self.scale = 1
        self.dest = None         # the viewport destination, logical
        self.geom = None         # the window geometry in force
        self.pend_buf = UNSET
        self.pend_scale = None
        self.pend_dest = UNSET
        self.pend_geom = None

    def size(self):
        if self.buf is None:
            return None
        if self.dest is not None:
            return self.dest
        return (self.buf[0] // self.scale, self.buf[1] // self.scale)


def within(g, size):
    x, y, w, h = g
    return w > 0 and h > 0 and x >= 0 and y >= 0 and x + w <= size[0] and y + h <= size[1]


def main():
    src = open(sys.argv[1], errors='replace') if len(sys.argv) > 1 else sys.stdin
    surfaces, buffers, viewports, xdgs = {}, {}, {}, {}
    count = dict(geometries=0, commits=0, with_geometry=0, empty=0, outside=0, stale=0, popup_geometries=0)

    def bad(kind, n, sid, g, size):
        count[kind] += 1
        print('%s: line %d: wl_surface@%d window geometry %s, the surface %s' %
              (kind, n, sid, g, 'has no buffer' if size is None else 'is %dx%d' % size))

    for n, line in own_lines(src.read()):
        m = MSG.search(line)
        if not m:
            continue
        iface, oid, req, a = m.group(1), int(m.group(2)), m.group(3), args_of(m.group(4))
        if iface == 'wl_compositor' and req == 'create_surface' and a:
            sid = obj(a[0])
            if sid:
                surfaces[sid] = Surface()
        elif iface == 'xdg_wm_base' and req == 'get_xdg_surface' and len(a) >= 2:
            xid, sid = obj(a[0]), obj(a[1])
            if xid and sid in surfaces:
                xdgs[xid] = sid
                surfaces[sid].xdg = True
        elif iface == 'wp_viewporter' and req == 'get_viewport' and len(a) >= 2:
            vid, sid = obj(a[0]), obj(a[1])
            if vid and sid in surfaces:
                viewports[vid] = sid
        elif iface == 'wl_shm_pool' and req == 'create_buffer' and len(a) >= 4:
            bid = obj(a[0])
            if bid:
                buffers[bid] = (int(a[2]), int(a[3]))
        elif iface == 'wl_surface' and oid in surfaces:
            s = surfaces[oid]
            if req == 'attach' and a:
                bid = obj(a[0])
                s.pend_buf = buffers.get(bid) if bid else None
            elif req == 'set_buffer_scale' and a:
                s.pend_scale = int(a[0])
            elif req == 'destroy':
                del surfaces[oid]
            elif req == 'commit':
                count['commits'] += 1
                if s.pend_buf is not UNSET:
                    s.buf = s.pend_buf
                if s.pend_scale is not None:
                    s.scale = max(1, s.pend_scale)
                if s.pend_dest is not UNSET:
                    s.dest = s.pend_dest
                if s.xdg:
                    size = s.size()
                    if s.pend_geom is not None:
                        count['with_geometry'] += 1
                        if size is None:
                            bad('empty', n, oid, s.pend_geom, size)
                        elif not within(s.pend_geom, size):
                            bad('outside', n, oid, s.pend_geom, size)
                        s.geom = s.pend_geom
                    elif s.geom is not None and size is not None and not within(s.geom, size):
                        bad('stale', n, oid, s.geom, size)
                s.pend_buf, s.pend_scale, s.pend_dest, s.pend_geom = UNSET, None, UNSET, None
        elif iface == 'wp_viewport' and oid in viewports:
            s = surfaces.get(viewports[oid])
            if s is None:
                continue
            if req == 'set_destination' and len(a) >= 2:
                w, h = int(a[0]), int(a[1])
                s.pend_dest = None if (w, h) == (-1, -1) else (w, h)
            elif req == 'destroy':
                s.pend_dest = None
                del viewports[oid]
        elif iface == 'xdg_surface' and oid in xdgs:
            s = surfaces.get(xdgs[oid])
            if s is None:
                continue
            if req == 'set_window_geometry' and len(a) >= 4:
                count['geometries'] += 1
                if s.popup:
                    count['popup_geometries'] += 1
                s.pend_geom = tuple(int(v) for v in a[:4])
            elif req == 'get_popup':
                s.popup = True
            elif req == 'destroy':
                s.xdg, s.popup, s.geom, s.pend_geom = False, False, None, None
                del xdgs[oid]
    print('geometries %(geometries)d commits %(commits)d with-geometry %(with_geometry)d '
          'empty %(empty)d outside %(outside)d stale %(stale)d popup-geometries %(popup_geometries)d' % count)
    return 1 if count['empty'] or count['outside'] or count['stale'] else 0


if __name__ == '__main__':
    sys.exit(main())
