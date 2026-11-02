#!/usr/bin/env python3
# V5m probe client: one xdg_toplevel of 400x300 whose xdg_surface window geometry is (6,6,388,288), i.e. a
# 6 px margin outside the geometry all round (the bridge's frame before V5m; it has 12 px now). --kind says where the
# margin lives:
#
#   main        the margin is on the toplevel's OWN surface: buffer 400x300, geometry (6,6,388,288), input
#               region = the whole surface (the default, nothing set)
#   subsurface  the toplevel's surface is the geometry box only (buffer 388x288, geometry (0,0,388,288)); a
#               400x300 sub-surface at (-6,-6) placed BELOW it carries the margin
#   plane       buffer 400x300, geometry (6,6,388,288), input region = the plane only, i.e. a margin with NO
#               input surface at all (the control: events there must not reach the client)
#
# A non-zero xdg_toplevel.configure size (Super+Left's tile, a resize) becomes the geometry size w x h for every
# kind: the surface (or the canvas) is (w+12)x(h+12) and the geometry (6,6,w,h) (for plane, its input region too).
# Every pointer event is printed as "EVT enter|leave|motion|button <sx> <sy> ..." with surface-local
# coordinates (the enter names the surface: main, or sub for the canvas); the process holds until killed.
# SPDX-License-Identifier: MIT
import os
import select
import socket
import struct
import sys

GEOM = (6, 6, 388, 288)


def _pad(b):
    return b + b'\0' * (-len(b) % 4)


def wl_string(s):
    b = s.encode() + b'\0'
    return struct.pack('<I', len(b)) + _pad(b)


class Wayland:
    def __init__(self):
        path = os.path.join(os.environ['XDG_RUNTIME_DIR'], os.environ.get('WAYLAND_DISPLAY', 'wayland-0'))
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(path)
        self.sock.setblocking(False)
        self.next_id = 2
        self.handlers = {}
        self.inbuf = b''
        self.globals = {}
        self.errors = []
        self.registry = None
        # object 1 is the display before its registry exists, the registry after; keep both alive
        self._cb = {
            'display': (self._display_event, self._registry_event),
            'sync': lambda op, data: self._synced.append(1) if op == 0 else None,
        }
        self.handlers[('display', 0)] = self._display_event
        self.registry = self.new(self._registry_event)
        self.handlers[1] = self._registry_event
        self.send(1, 1, struct.pack('<I', self.registry))
        self.sync()

    def new(self, handler=None):
        oid = self.next_id
        self.next_id += 1
        self.handlers[oid] = handler or (lambda op, data: None)
        return oid

    def req(self, obj, opcode, payload=b'', fds=()):
        # request header: (object id << 32) | (size << 16) | opcode  -- the opcode is the LOW half word over
        # the whole 64-bit header, so it lives in bits 16..31 of the upper word
        return self.send(obj, opcode, payload, fds)

    def send(self, obj, opcode, payload=b'', fds=()):
        msg = struct.pack('<II', obj, ((8 + len(payload)) << 16) | opcode) + payload
        anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack(f'{len(fds)}i', *fds))] if fds else []
        while True:
            try:
                self.sock.sendmsg([msg], anc)
                return
            except BlockingIOError:
                select.select([], [self.sock], [], 1)

    def sync(self):
        self._synced = []
        cb = self.new(self._cb['sync'])
        self.send(1, 0, struct.pack('<I', cb & 0xffffffff))
        while not self._synced:
            self.dispatch(2.0)

    def bind(self, iface, version, handler=None):
        if not self.globals:
            self.sync()
        if iface not in self.globals:
            raise KeyError(f'{iface} not offered; globals: {sorted(self.globals)}')
        name, ver = self.globals[iface]
        oid = self.new(handler)
        b = iface.encode() + b'\0'
        self.send(self.registry, 0, struct.pack('<I', name) + struct.pack('<I', len(b)) + b + b'\0' * (-len(b) % 4) +
                  struct.pack('<II', min(ver, version), oid))
        return oid

    def dispatch(self, timeout=0.05):
        if timeout:
            import select as _s
            if not _s.select([self.sock], [], [], timeout)[0]:
                return
        try:
            data = self.sock.recv(65536)
        except BlockingIOError:
            return
        if not data:
            raise EOFError('compositor closed the connection')
        self.inbuf += data
        while len(self.inbuf) >= 8:
            oid, word = struct.unpack_from('<II', self.inbuf)
            size = word >> 16
            if size < 8 or len(self.inbuf) < size:
                break
            opcode = word & 0xffff
            payload = self.inbuf[8:size]
            self.inbuf = self.inbuf[size:]
            cb = (self.handlers.get(('display', opcode)) if oid == 1 else None) or self.handlers.get(oid)
            if cb:
                cb(opcode, payload)

    def _display_event(self, op, data):
        if op == 0:  # error
            oid, code = struct.unpack_from('<II', data)
            n = struct.unpack_from('<I', data, 8)[0]
            msg = data[12:12 + n].rstrip(b'\0').decode(errors='replace')
            self.errors.append((oid, code, msg))
            print(f'WL-ERROR {oid} {code} {msg}', flush=True)

    def _registry_event(self, op, data):
        if op == 0:
            name, ver = struct.unpack_from('<II', data)
            off = 8
            p = data.find(b'\0', off)
            iface = data[off:p].decode()
            off = (p + 4) & ~3
            version = struct.unpack_from('<I', data, off)[0]
            self.globals[iface] = (name, version)


def make_buffer(wl, w, h, rgb):
    """A wl_shm ARGB8888 buffer of w*h filled with rgb (wl_shm.create_pool takes the fd as an fd argument)."""
    stride = w * 4
    size = stride * h
    import mmap
    fd = os.memfd_create('v5m-buf')
    os.ftruncate(fd, size)
    b, g, r = rgb
    pixel = (255 << 24) | (r << 16) | (g << 8) | b
    with mmap.mmap(fd, size) as m:
        m[:] = struct.pack('<I', pixel) * (w * h)
    pool = wl.new()
    wl.send(wl.shm, 0, struct.pack('<Ii', pool, size), fds=(fd,))  # wl_shm.create_pool(new_id, size, fd)
    buf = wl.new()
    wl.send(pool, 0, struct.pack('<IiiiiI', buf, 0, w, h, stride, 1))  # wl_shm_pool.create_buffer
    return buf, fd


def main():
    kind = sys.argv[1] if len(sys.argv) > 1 else 'main'
    wl = Wayland()
    wl.compositor = wl.bind('wl_compositor', 4)
    wl.shm = wl.bind('wl_shm', 1)
    wl.wm_base = wl.bind('xdg_wm_base', 1, lambda op, data: wl.send(wl.wm_base, 3, data[:4]) if op == 0 else None)
    # The window geometry size: the toplevel configure's w,h once nonzero
    # (mutter tiles a Super+Left window to the work area's left half), else
    # the probe's own 388x288.  Every kind grows it by the 6 px margin.
    st = {'size': [388, 288], 'main': None, 'sub': None, 'canvas': None,
          'xdg': None, 'ptr': None, 'bufs': [], 'cb': []}

    def pointer(op, data):
        # wl_pointer event arguments follow a 8-byte header (serial, time)
        sx = sy = None
        if op == 0:      # enter(serial, surface, sx, sy)
            serial, surf = struct.unpack_from('<II', data)
            sx, sy = struct.unpack_from('<ii', data, 8)
            print(f'EVT enter {sx / 256:g} {sy / 256:g} surface={"sub" if surf == st.get("canvas") else "main"}', flush=True)
        elif op == 1:    # leave(serial, surface)
            print('EVT leave', flush=True)
        elif op == 2:    # motion(time, sx, sy)
            _t, sx, sy = struct.unpack_from('<Iii', data, 0)
            print(f'EVT motion {sx / 256:g} {sy / 256:g}', flush=True)
        elif op == 3:    # button(serial, time, button, state)
            _s, _t, button, state = struct.unpack_from('<IIII', data, 0)
            print(f'EVT button {button} {"press" if state else "release"}', flush=True)
        elif op == 4:
            print('EVT frame', flush=True)
        elif op == 5:
            print(f'EVT axis', flush=True)

    def seat_event(op, data):
        # a remote-desktop session's virtual pointer comes and goes with the session: bind a new
        # wl_pointer each time the seat offers one, or it stays inert after the first session
        if op == 0 and struct.unpack_from('<I', data)[0] & 1:
            if st.get('ptr') is not None:
                wl.send(st['ptr'], 1)  # wl_pointer.release
            st['ptr'] = wl.new(pointer)
            wl.send(wl.seat, 0, struct.pack('<I', st['ptr']))
    wl.seat = wl.bind('wl_seat', 7, seat_event)

    def paint():
        # w,h is the configured window-geometry size.  main/plane: buffer grows
        # by the 6 px margin all round, geometry (6,6,w,h); subsurface: the
        # toplevel is the geometry box (w x h) and the margin is a
        # (w+12)x(h+12) canvas sub-surface at (-6,-6).
        w, h = st['size']
        geo = (0, 0, w, h) if kind == 'subsurface' else (GEOM[0], GEOM[1], w, h)
        bw, bh = (w, h) if kind == 'subsurface' else (w + 2 * GEOM[0], h + 2 * GEOM[1])
        buf, bd = make_buffer(wl, bw, bh, (0xc0, 0x60, 0x20))
        st['bufs'].append((buf, bd))
        wl.send(st['xdg'], 3, struct.pack('<iiii', *geo))
        if kind == 'plane':
            r = wl.new(lambda op, data: None)
            wl.send(wl.compositor, 1, struct.pack('<I', r))     # wl_compositor.create_region
            wl.send(r, 1, struct.pack('<iiii', *geo))           # wl_region.add (geometry only)
            wl.send(st['main'], 5, struct.pack('<I', r))        # wl_surface.set_input_region
            wl.send(r, 0)                                       # wl_region.destroy
        wl.send(st['main'], 1, struct.pack('<Iii', buf, 0, 0))
        wl.send(st['main'], 2, struct.pack('<iiii', 0, 0, bw, bh))
        if kind == 'subsurface':
            m, md = make_buffer(wl, w + 2 * GEOM[0], h + 2 * GEOM[1], (0x20, 0x60, 0xc0))
            st['bufs'].append((m, md))
            wl.send(st['canvas'], 1, struct.pack('<Iii', m, 0, 0))
            wl.send(st['canvas'], 2, struct.pack('<iiii', 0, 0, w + 2 * GEOM[0], h + 2 * GEOM[1]))
            wl.send(st['canvas'], 6)
        wl.send(st['main'], 6)

    def xdg_event(op, data):
        print(f'XDG ev {op} {len(data)} {data.hex()}', flush=True)
        if op != 0:
            return
        (serial,) = struct.unpack_from('<I', data)
        wl.send(st['xdg'], 4, struct.pack('<I', serial))  # ack_configure
        paint()
    st['cb'].append(xdg_event)

    def toplevel_event(op, data):
        # xdg_toplevel.configure(width, height, states): honour a nonzero
        # size (0 means the client decides), so tiling changes the geometry
        if op == 0:
            cw, ch, _n = struct.unpack_from('<iii', data, 0)
            if cw > 0 and ch > 0:
                st['size'] = [cw, ch]
    surface = wl.new()
    st['main'] = surface
    wl.send(wl.compositor, 0, struct.pack('<I', surface))
    st['xdg'] = wl.new(xdg_event)
    wl.send(wl.wm_base, 2, struct.pack('<II', st['xdg'], surface))
    toplevel = wl.new(toplevel_event)
    wl.send(st['xdg'], 1, struct.pack('<I', toplevel))
    wl.send(toplevel, 2, wl_string(f'v5m geometry probe ({kind})'))
    wl.send(toplevel, 3, wl_string('v5m.probe'))
    if kind == 'subsurface':
        wl.subcompositor = wl.bind('wl_subcompositor', 1)
        canvas = wl.new()
        wl.send(wl.compositor, 0, struct.pack('<I', canvas))
        sub = wl.new()
        wl.send(wl.subcompositor, 1, struct.pack('<III', sub, canvas, surface))
        wl.send(sub, 1, struct.pack('<ii', -GEOM[0], -GEOM[1]))  # set_position(-6,-6)
        wl.send(sub, 3, struct.pack('<I', surface))              # place_below(the main surface)
        wl.send(sub, 5)                                          # set_desync
        st['canvas'], st['sub'] = canvas, sub
    wl.send(surface, 6)  # commit: ask for the first configure
    print(f'READY {kind}', flush=True)
    while True:
        try:
            wl.dispatch(0.1)
        except EOFError as e:
            print(f'CLOSED {e}', flush=True)
            return 0


if __name__ == '__main__':
    sys.exit(main())
