#!/usr/bin/env python3
# End-to-end test of the xwlbridge-windows@xwlbridge extension against a real (headless) gnome-shell.
#
# Run it through run_windows_ext.sh (a scratch session: never the desktop you are logged in to). This file is
# both the test and its helper processes: a minimal Wayland client written against the wire protocol
# (wl_shm buffers, xdg-shell, xdg_toplevel_tag_v1), with the D-Bus calls made from the same process, so the
# extension's process check (bus caller pid == window pid) sees what it sees with the bridge.
#
#   windows_ext_test.py                     the test (prints "ok"/"FAIL" lines, exits 1 on a failure)
#   windows_ext_test.py --window TAG        helper: shows one tagged window until killed
#   windows_ext_test.py --listen SECONDS    helper: subscribes to the extension's signals without calling it
#   windows_ext_test.py --call METHOD ARGS  helper: one call from another process (prints the reply/error)
# SPDX-License-Identifier: MIT
import json
import mmap
import os
import select
import socket
import struct
import subprocess
import sys
import time

import gi
gi.require_version('Gio', '2.0')
from gi.repository import Gio, GLib  # noqa: E402

BUS_NAME = 'org.xwlbridge.Windows'
PATH = '/org/xwlbridge/Windows'
IFACE = 'org.xwlbridge.Windows1'


# ---------------------------------------------------------------------------------------------- Wayland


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
        self.handlers = {1: self._display_event}
        self.inbuf = b''
        self.globals = {}
        self.errors = []
        self.registry = self.new(self._registry_event)
        self.send(1, 1, struct.pack('<I', self.registry))  # wl_display.get_registry
        self.roundtrip()

    def new(self, handler=None):
        oid = self.next_id
        self.next_id += 1
        self.handlers[oid] = handler or (lambda op, data: None)
        return oid

    def send(self, obj, opcode, payload=b'', fds=()):
        msg = struct.pack('<II', obj, ((8 + len(payload)) << 16) | opcode) + payload
        anc = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, struct.pack(f'{len(fds)}i', *fds))] if fds else []
        while True:
            try:
                self.sock.sendmsg([msg], anc)
                return
            except BlockingIOError:
                select.select([], [self.sock], [], 1)
            except (BrokenPipeError, ConnectionResetError):
                self.dispatch(0)  # says the error the compositor sent before it closed the connection
                raise

    def bind(self, iface, version, handler=None):
        name, ver = self.globals[iface]
        oid = self.new(handler)
        self.send(self.registry, 0, struct.pack('<I', name) + wl_string(iface) + struct.pack('<II', min(ver, version), oid))
        return oid

    def roundtrip(self, timeout=5):
        done = []
        cb = self.new(lambda op, data: done.append(1))
        self.send(1, 0, struct.pack('<I', cb))  # wl_display.sync
        end = time.time() + timeout
        while not done and time.time() < end:
            self.dispatch(0.05)
        if not done:
            raise RuntimeError('wayland roundtrip timed out')

    def dispatch(self, timeout):
        r, _, _ = select.select([self.sock], [], [], timeout)
        if r:
            try:
                data = self.sock.recv(65536)
            except BlockingIOError:
                data = b''
            if r and data == b'':
                raise RuntimeError('compositor closed the connection')
            self.inbuf += data
        while len(self.inbuf) >= 8:
            obj, word = struct.unpack_from('<II', self.inbuf)
            size = word >> 16
            if len(self.inbuf) < size:
                break
            body = self.inbuf[8:size]
            self.inbuf = self.inbuf[size:]
            h = self.handlers.get(obj)
            if h:
                h(word & 0xffff, body)

    def _display_event(self, op, data):
        if op == 0:  # error(object, code, message)
            obj, code, n = struct.unpack_from('<III', data)
            msg = data[12:12 + n - 1].decode(errors='replace')
            self.errors.append((obj, code, msg))
            print(f'wayland error: object {obj} code {code}: {msg}', file=sys.stderr)

    def _registry_event(self, op, data):
        if op == 0:  # global(name, interface, version)
            name, n = struct.unpack_from('<II', data)
            iface = data[8:8 + n - 1].decode()
            off = 8 + n + (-n % 4)
            (ver,) = struct.unpack_from('<I', data, off)
            self.globals[iface] = (name, ver)


class Toplevel:
    """One xdg_toplevel with an shm buffer, redrawn at every configured size."""

    def __init__(self, wl, tag, title='xwlbridge extension test', size=(400, 300), maximized=False, parent=None):
        self.wl = wl
        self.size = size
        self.pending = None
        self.configured = 0
        self.frames = 0
        self.closed = False
        if not hasattr(wl, 'compositor'):
            wl.compositor = wl.bind('wl_compositor', 4)
            wl.shm = wl.bind('wl_shm', 1)
            wl.wm_base = wl.bind('xdg_wm_base', 1, self._wm_base_event_for(wl))
            wl.tagmgr = wl.bind('xdg_toplevel_tag_manager_v1', 1) if 'xdg_toplevel_tag_manager_v1' in wl.globals else None
        self.surface = wl.new()
        wl.send(wl.compositor, 0, struct.pack('<I', self.surface))
        self.xdg_surface = wl.new(self._xdg_surface_event)
        wl.send(wl.wm_base, 2, struct.pack('<II', self.xdg_surface, self.surface))
        self.toplevel = wl.new(self._toplevel_event)
        wl.send(self.xdg_surface, 1, struct.pack('<I', self.toplevel))
        wl.send(self.toplevel, 2, wl_string(title))
        wl.send(self.toplevel, 3, wl_string('org.xwlbridge.ExtensionTest'))
        if parent is not None:
            wl.send(self.toplevel, 1, struct.pack('<I', parent.toplevel))  # set_parent
        if tag is not None:
            if wl.tagmgr is None:
                raise RuntimeError('the compositor offers no xdg_toplevel_tag_manager_v1')
            wl.send(wl.tagmgr, 1, struct.pack('<I', self.toplevel) + wl_string(tag))
        if maximized:
            wl.send(self.toplevel, 9)  # set_maximized, before the first commit
        wl.send(self.surface, 6)  # commit, no buffer: asks for the first configure

    @staticmethod
    def _wm_base_event_for(wl):
        def handler(op, data):
            if op == 0:  # ping(serial)
                wl.send(wl.wm_base, 3, data[:4])
        return handler

    def _toplevel_event(self, op, data):
        if op == 0:  # configure(width, height, states)
            w, h = struct.unpack_from('<ii', data)
            self.pending = (w, h)
        elif op == 1:
            self.closed = True

    def _xdg_surface_event(self, op, data):
        if op != 0:
            return
        (serial,) = struct.unpack_from('<I', data)
        if self.pending and self.pending[0] > 0 and self.pending[1] > 0:
            self.size = self.pending
        self.pending = None
        self.wl.send(self.xdg_surface, 4, struct.pack('<I', serial))  # ack_configure
        self.draw()
        self.configured += 1

    def draw(self):
        wl = self.wl
        w, h = self.size
        stride = w * 4
        nbytes = stride * h
        fd = os.memfd_create('xwlbridge-ext-test')
        os.ftruncate(fd, nbytes)
        with mmap.mmap(fd, nbytes) as m:
            m.write(b'\x60\x90\x30\xff' * (w * h))
        pool = wl.new()
        wl.send(wl.shm, 0, struct.pack('<Ii', pool, nbytes), fds=[fd])
        os.close(fd)
        buf = wl.new(lambda op, data: None)
        wl.send(pool, 0, struct.pack('<Iiiiii', buf, 0, w, h, stride, 1))  # XRGB8888
        wl.send(pool, 1)  # destroy the pool (the buffer keeps it)
        wl.send(self.xdg_surface, 3, struct.pack('<iiii', 0, 0, w, h))  # set_window_geometry
        wl.send(self.surface, 1, struct.pack('<Iii', buf, 0, 0))  # attach
        wl.send(self.surface, 2, struct.pack('<iiii', 0, 0, w, h))  # damage
        cb = wl.new(lambda op, data: setattr(self, 'frames', self.frames + 1))
        wl.send(self.surface, 3, struct.pack('<I', cb))  # frame: counts painted frames
        wl.send(self.surface, 6)  # commit

    def unmaximize(self):
        self.wl.send(self.toplevel, 10)

    def destroy(self):
        wl = self.wl
        wl.send(self.toplevel, 0)
        wl.send(self.xdg_surface, 0)
        wl.send(self.surface, 0)
        # an event already on its way is not answered: to ack a configure of a destroyed object is a protocol error
        for obj in (self.toplevel, self.xdg_surface, self.surface):
            wl.handlers.pop(obj, None)


class Inhibitor:
    """One zwp_keyboard_shortcuts_inhibitor_v1; active (0) / inactive (1)."""

    def __init__(self, wl, manager, seat, surface, events):
        self.wl = wl
        self.surface = surface
        self.active = False
        self.events = events
        self.id = wl.new(self._event)
        wl.send(manager, 1, struct.pack('<III', self.id, surface, seat))

    def _event(self, op, data):
        if op == 0:
            self.active = True
            self.events.append(('active', self.surface))
        elif op == 1:
            self.active = False
            self.events.append(('inactive', self.surface))

    def destroy(self):
        self.wl.send(self.id, 0)


# ---------------------------------------------------------------------------------------------- D-Bus


class Ext:
    def __init__(self):
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION)
        self.signals = []
        self.bus.signal_subscribe(BUS_NAME, IFACE, None, PATH, None, Gio.DBusSignalFlags.NONE, self._on_signal)

    def _on_signal(self, conn, sender, path, iface, name, params):
        self.signals.append((name, params.unpack()))

    def call(self, method, sig=None, *args):
        params = GLib.Variant(sig, args) if sig else None
        reply = self.bus.call_sync(BUS_NAME, PATH, IFACE, method, params, None, Gio.DBusCallFlags.NONE, 5000, None)
        return reply.unpack() if reply is not None else None

    def error(self, method, sig=None, *args):
        try:
            self.call(method, sig, *args)
        except GLib.Error as e:
            return Gio.DBusError.get_remote_error(e) or str(e)
        return None


# ---------------------------------------------------------------------------------------------- the test

PASS = 0
FAIL = 0


def now_ms():
    """An input timestamp as the compositor makes them (CLOCK_MONOTONIC in ms)."""
    return int(time.clock_gettime(time.CLOCK_MONOTONIC) * 1000) & 0xffffffff


def check(name, cond, detail=''):
    global PASS, FAIL
    if cond:
        PASS += 1
        print(f'ok   {name}', flush=True)
    else:
        FAIL += 1
        print(f'FAIL {name}' + (f'\n     {detail}' if detail else ''), flush=True)


def pump(wl, seconds, until=None):
    end = time.time() + seconds
    ctx = GLib.MainContext.default()
    while time.time() < end:
        wl.dispatch(0.01)
        while ctx.pending():
            ctx.iteration(False)
        if until and until():
            return True
    return bool(until and until())


def state_of(ext, tag):
    for t, d in ext.call('GetState')[0]:
        if t == tag:
            return d
    return None


def last_changed(ext, tag):
    for name, args in reversed(ext.signals):
        if name == 'Changed' and args[0] == tag:
            return args
    return None


def stack_index(ext, tag):
    """The tag's place in GetState's bottom-to-top order (None when it is gone)."""
    for t, d in ext.call('GetState')[0]:
        if t == tag:
            return d['stack']
    return None


def other_process(*args, timeout=10):
    p = subprocess.run([sys.executable, os.path.abspath(__file__), *args], capture_output=True, text=True,
                       timeout=timeout)
    return p.stdout.strip()


def shell_eval(code):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    r = bus.call_sync('org.gnome.Shell', '/org/gnome/Shell', 'org.gnome.Shell', 'Eval',
                      GLib.Variant('(s)', (code,)), None, Gio.DBusCallFlags.NONE, 5000, None)
    return r.unpack()


def i3_checks(wl, ext, seat, shortcuts, shell_ext):
    # -- I3: shortcut-inhibit grants. A fresh toplevel per case: mutter
    # remembers its last answer per surface, so a reused surface would not
    # ask the shell again.
    def modal_dialogs():
        ok, value = shell_eval(
            "(() => { const St = imports.gi.St; const walk = a => { if (!a.visible) return 0; "
            "let n = (a instanceof St.Label && a.text === 'Allow inhibiting shortcuts') ? 1 : 0; "
            "for (const c of a.get_children()) n += walk(c); return n; }; "
            "const g = Main.layoutManager.modalDialogGroup; let n = walk(g); "
            "return [n, g.get_n_children()]; })()")
        if not ok:
            return (-1, -1)
        value = json.loads(value) if isinstance(value, str) else value
        return (int(value[0]), int(value[1]))

    def dialog_visible():
        return modal_dialogs()[0] > 0

    def fresh(tag, title, size=(300, 200)):
        t = Toplevel(wl, tag, title=title, size=size)
        pump(wl, 5, lambda: (s := state_of(ext, tag)) is not None and s['shown'] and t.configured >= 1)
        return t

    def grant(tag, granted):
        ext.call('SetShortcutsInhibitGrant', '(sb)', tag, granted)

    if shortcuts is not None and seat is not None:
        # a grant sent before the window exists is applied when it appears
        tag_g = 'xwlbridge:99:0x4a0001'
        grant(tag_g, True)
        wg = fresh(tag_g, 'grant-before-window')
        ev_g = []
        inh_g = Inhibitor(wl, shortcuts, seat, wg.surface, ev_g)
        wl.roundtrip()
        check('I3: own granted tag (sent before the window): inhibitor active', inh_g.active, ev_g)
        check('I3: ...and no dialog is visible', not dialog_visible(), modal_dialogs())

        # the bridge's normal order: the window is shown (and tracked) first,
        # then its own process grants it, then the inhibitor is requested;
        # mutter's auto-allow is synchronous inside that request.
        tag_t = 'xwlbridge:99:0x4a0009'
        wt = fresh(tag_t, 'grant-after-window')
        grant(tag_t, True)
        ev_t = []
        inh_t = Inhibitor(wl, shortcuts, seat, wt.surface, ev_t)
        wl.roundtrip()
        check('I3: tracked window granted after it is shown: inhibitor active in one roundtrip', inh_t.active, ev_t)
        check('I3: ...and no dialog is visible', not dialog_visible(), modal_dialogs())

        # tagged but not granted -> GNOME's dialog, no inhibitor
        tag_ng = 'xwlbridge:99:0x4a0002'
        wng = fresh(tag_ng, 'not-granted')
        ev_ng = []
        inh_ng = Inhibitor(wl, shortcuts, seat, wng.surface, ev_ng)
        pump(wl, 1)
        check('I3: tagged but not granted: no inhibitor', not inh_ng.active, ev_ng)
        check('I3: tagged but not granted: GNOME\'s dialog is visible', dialog_visible())
        wng.destroy()
        pump(wl, 1)

        # untagged -> the dialog too
        tag_un = 'notours:1'
        wun = fresh(tag_un, 'untagged')
        ev_un = []
        inh_un = Inhibitor(wl, shortcuts, seat, wun.surface, ev_un)
        pump(wl, 1)
        check('I3: untagged window: no inhibitor', not inh_un.active, ev_un)
        check('I3: untagged window: GNOME\'s dialog is visible', dialog_visible())
        wun.destroy()
        pump(wl, 1)

        # only the owning process may grant a tag
        out = other_process('--call', 'SetShortcutsInhibitGrant', tag_g, 'true')
        check('I3: another process granting our tag -> NoSuchWindow', 'NoSuchWindow' in out, out)

        # a grant does not survive DisableExtension: a new surface gets the
        # dialog; EnableExtension makes one silent again
        tag_dis = 'xwlbridge:99:0x4a0003'
        wdis = fresh(tag_dis, 'disable')
        grant(tag_dis, True)
        pump(wl, 0.5)
        shell_ext.call_sync('DisableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0,
                            5000, None)
        pump(wl, 1)
        check('I3: disabled: Version is gone', ext.error('Version') is not None)
        ev_dis = []
        inh_dis = Inhibitor(wl, shortcuts, seat, wdis.surface, ev_dis)
        pump(wl, 1)
        check('I3: disabled: a new granted surface gets the dialog', not inh_dis.active and dialog_visible(),
              (ev_dis, modal_dialogs()))
        wdis.destroy()
        pump(wl, 1)
        shell_ext.call_sync('EnableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0,
                            5000, None)
        for _ in range(50):
            pump(wl, 0.2)
            try:
                if ext.call('Version') == (1,):
                    break
            except GLib.Error:
                pass
        check('I3: enabled again: Version answers', ext.call('Version') == (1,))
        tag_en = 'xwlbridge:99:0x4a0004'
        grant(tag_en, True)
        wen = fresh(tag_en, 'enabled-again')
        ev_en = []
        inh_en = Inhibitor(wl, shortcuts, seat, wen.surface, ev_en)
        check('I3: enabled again: a granted surface is silent', pump(wl, 1, lambda: inh_en.active), ev_en)

        # auto-allowed requests do not build (and leak) shell dialogs
        before = modal_dialogs()[1]
        for i in range(5):
            tag_n = f'xwlbridge:99:0x4a01{i:02x}'
            grant(tag_n, True)
            wn = fresh(tag_n, f'auto-allow-{i}')
            ev_n = []
            inh_n = Inhibitor(wl, shortcuts, seat, wn.surface, ev_n)
            pump(wl, 0.5, lambda: inh_n.active)
        after = modal_dialogs()[1]
        check('I3: five auto-allowed requests do not grow modalDialogGroup', after <= before, (before, after))
        check('I3: ...and they were all silent', before == after and not dialog_visible(), (before, after))


def show_desktop_checks(wl, ext, shell_ext):
    """The show-desktop flag across an extension enable, on a workspace with no ordinary window (E9b-M1).

    mutter keeps the flag private. The extension reads it off an ordinary window (NORMAL, no parent, not skipping
    the taskbar, not minimised), so these checks run on a workspace that has none but a minimised one. What mutter
    does is told by a window of our own that the extension does not know and may not judge by: untagged, made a
    UTILITY through the shell's Eval, so it skips the taskbar by its type but is not hidden from the window list.
    mutter hides it exactly while its workspace shows the desktop, as it hides every X window of that kind on GNOME's
    own Xwayland: that is what each of the bridge's windows must do too. The keys are real input (ct_input.py)."""
    uuid = 'xwlbridge-windows@xwlbridge'
    oracle = 'sd-oracle'
    here = os.path.dirname(os.path.abspath(__file__))
    keys = Gio.Settings.new('org.gnome.desktop.wm.keybindings')
    prefs = Gio.Settings.new('org.gnome.desktop.wm.preferences')
    mutter = Gio.Settings.new('org.gnome.mutter')
    keys.set_strv('show-desktop', ['<Super>d'])  # upstream leaves it unbound
    mutter.set_boolean('dynamic-workspaces', False)
    prefs.set_int('num-workspaces', 4)
    Gio.Settings.sync()

    def js(code):
        ok, value = shell_eval(code)
        if not ok:
            raise RuntimeError(f'Eval: {value}')
        return json.loads(value) if value else None

    def find(name):
        return f'global.display.list_all_windows().find(w => (w.get_tag() ?? w.get_title()) === {json.dumps(name)})'

    # name (the tag, or the title of an untagged window) -> what the desktop does with it
    def desk():
        return js('Object.fromEntries(global.display.list_all_windows().map(w => [w.get_tag() ?? w.get_title(), '
                  '{shown: !w.is_hidden() && w.get_compositor_private()?.visible === true, min: w.minimized, '
                  'desktop: !w.showing_on_its_workspace(), focus: w.has_focus()}]))')

    def flag():
        return ext.call('GetWorkspaces')[0][2]

    def active(index):
        js(f'global.workspace_manager.get_workspace_by_index({index}).activate(global.get_current_time())')
        pump(wl, 0.8)

    js('Main.overview.hide()')
    ct = subprocess.Popen([sys.executable, os.path.join(here, 'ct_input.py'), 'serve'], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True, bufsize=1)
    ready = ct.stdout.readline().strip()
    ok = pump(wl, 10, lambda: not js('Main.overview.visible') and len(ext.call('GetWorkspaces')[0][1]) == 4)
    check('E9b-M1: input, four workspaces, no overview', ready == 'ready' and ok, (ready, ok))

    def super_d():
        ct.stdin.write('keydown Super_L key d keyup Super_L\n')
        answer = ct.stdout.readline().strip()
        pump(wl, 0.8)
        return answer

    def extension(on):
        method = 'EnableExtension' if on else 'DisableExtension'
        shell_ext.call_sync(method, GLib.Variant('(s)', (uuid,)), 0, 5000, None)
        # GetState: signals go to callers the extension knows
        if not pump(wl, 10, lambda: (ext.error('GetState') is None) == on):
            check(f'E9b-M1: {method} took effect', False, ext.error('GetState'))
        pump(wl, 0.8)

    def window(name, tagged=True, parent=None, size=(260, 180), skip=False):
        """A window up and shown; skip: as the bridge maps an X window that skips the taskbar."""
        if skip:
            ext.call('SetInitialState', '(sa{sv})', name, {'skip_taskbar': GLib.Variant('b', True)})
            ext.call('SetShowDesktopHides', '(sb)', name, True)
        t = Toplevel(wl, name if tagged else None, title=name, size=size, parent=parent)
        pump(wl, 5, lambda: t.configured >= 1 and name in desk())
        pump(wl, 0.6)
        return t

    def agree(what, shows, *names):
        """mutter's own flag is as the step made it, the extension says it, and the windows are hidden with it."""
        d = desk()
        told = d[oracle]['desktop']
        if told != shows:
            check(f'{what}: (the step itself) mutter {"shows" if shows else "does not show"} the desktop', False, d)
        check(f'{what}: GetWorkspaces says {"it shows" if shows else "it does not show"} the desktop', flag() == told,
              f'extension {flag()} mutter {told}')
        for name, label in names:
            check(f'{what}: the {label} is {"hidden" if shows else "shown"}, as the desktop does with any window',
                  d[name]['shown'] == (not told), (d[name], 'mutter', d[oracle]))

    def activations(name, seconds=1.0):
        """How often mutter activated the window (it sets its user time each time) after the shell activated it once."""
        js(f'(() => {{ const w = {find(name)}; global._xwlbCount = 0; '
           'global._xwlbId = w.connect("notify::user-time", () => global._xwlbCount++); '
           'Main.activateWindow(w, global.display.get_current_time_roundtrip()); })()')
        pump(wl, seconds)
        return js(f'(() => {{ {find(name)}.disconnect(global._xwlbId); return global._xwlbCount; }})()')

    active(1)
    window(oracle, tagged=False)
    # on all workspaces, so it tells the active one's flag
    js(f'(() => {{ const w = {find(oracle)}; w.set_type(imports.gi.Meta.WindowType.UTILITY); w.stick(); }})()')
    plain = 'xwlbridge:99:0x4b0001'
    conky, palette, late = 'xwlbridge:99:0x4b0002', 'xwlbridge:99:0x4b0003', 'xwlbridge:99:0x4b0004'
    window(plain)

    def settle():
        """The desktop unshown and the extension sure of it: a show and an unshow seen with an ordinary window there."""
        ext.call('Minimize', '(sb)', plain, False)
        pump(wl, 0.6)
        if desk()[oracle]['desktop']:
            super_d()
        super_d()
        super_d()
        ext.call('Minimize', '(sb)', plain, True)
        pump(wl, 0.6)
        d = desk()
        if d[oracle]['desktop'] or not d[plain]['min'] or flag():
            check('E9b-M1: a scenario starts with the desktop unshown', False, (d, flag()))

    # -- 1: only a minimised window: nothing tells the flag, so what it was before the disable stands
    settle()
    super_d()
    agree('1 nothing but a minimised window, shown', True)
    extension(False)
    extension(True)
    agree('1 ...the extension back', True)
    super_d()
    agree('1 ...the next Super+D', False)

    # -- 2: the same, but the desktop is unshown while the extension is away: what it kept is wrong and nothing
    # tells it, until a palette opens (which must show: it did not, while the wrong flag stood)
    settle()
    super_d()
    extension(False)
    super_d()
    extension(True)
    print(f'info 2 unshown while the extension was away, nothing to tell it: it says {flag()}')
    w = window(late, skip=True)
    agree('2 a palette opens after an unshow the extension did not see', False, (late, 'new palette'))
    w.destroy()
    pump(wl, 0.5)

    # -- 3: ...or until the minimised window is restored: the bridge is told, without asking
    settle()
    super_d()
    extension(False)
    super_d()
    extension(True)
    said = flag()
    ext.signals.clear()
    ext.call('Minimize', '(sb)', plain, False)
    pump(wl, 0.6)
    check(f'3 a restored window tells the flag (it said {said}): WorkspacesChanged is sent',
          not said or any(n == 'WorkspacesChanged' for n, _ in ext.signals), ext.signals)
    agree('3 ...then', False, (plain, 'restored window'))

    # -- 4: a skip-taskbar window (conky) and no ordinary one: the case of a lock with the desktop shown
    window(conky, skip=True)
    settle()
    super_d()
    agree('4 a skip-taskbar window, shown', True, (conky, 'skip-taskbar window'))
    extension(False)
    extension(True)
    agree('4 ...the extension back', True, (conky, 'skip-taskbar window'))
    super_d()
    agree('4 ...the next Super+D', False, (conky, 'skip-taskbar window'))
    w = window(palette, skip=True)
    agree('4 ...a palette opened then', False, (palette, 'new palette'))
    n = activations(conky)
    check('4 ...and an activation of the skip-taskbar window then is one', 1 <= n <= 2, f'{n} in 1 s')
    agree('4 ...after it', False, (conky, 'skip-taskbar window'), (palette, 'new palette'))
    w.destroy()
    pump(wl, 0.5)

    # -- 5: the flag changed while the extension was away (Super+D here; an X app that opens and closes a window
    # behind the lock screen unshows the desktop too): what it kept is wrong, the skip-taskbar window tells it
    settle()
    super_d()
    extension(False)
    super_d()
    extension(True)
    agree('5 unshown while the extension was away', False, (conky, 'skip-taskbar window'))
    super_d()
    agree('5 ...shown again', True, (conky, 'skip-taskbar window'))
    super_d()
    extension(False)
    super_d()
    js(f'(() => {{ const w = {find(conky)}; global._xwlbCount = 0; '
       'global._xwlbId = w.connect("notify::skip-taskbar", () => global._xwlbCount++); })()')
    extension(True)
    n = js(f'(() => {{ {find(conky)}.disconnect(global._xwlbId); return global._xwlbCount; }})()')
    check('5 the flag is read off the skip-taskbar window: the shell sees no window-list change (the dash)', n == 0, n)
    agree('5 shown while the extension was away', True, (conky, 'skip-taskbar window'))
    super_d()
    agree('5 ...unshown again', False, (conky, 'skip-taskbar window'))

    # -- 6: each workspace keeps its own flag: one the extension could not read (an empty workspace) says nothing
    # about the next one
    def held_after_switch():
        """To workspace 1: whether the extension keeps its skip-taskbar window hidden in the very turn of the switch."""
        held = js('(() => { global.workspace_manager.get_workspace_by_index(1).activate(global.get_current_time()); '
                  f'return {find(conky)}.is_mapped_inhibited(); }})()')
        pump(wl, 0.8)
        return held

    settle()
    active(2)
    super_d()
    extension(False)
    super_d()
    extension(True)
    said = flag()
    held = held_after_switch()
    check('6 a switch does not hide a window by a flag nothing has told, not for a frame', held is False, held)
    agree(f'6 from an empty workspace (said {said}, not shown there)', False, (conky, 'skip-taskbar window'))
    active(2)
    extension(False)
    super_d()
    extension(True)
    said = flag()
    active(1)
    agree(f'6 from an empty workspace (said {said}, shown there)', False, (conky, 'skip-taskbar window'))
    active(2)
    agree('6 ...and back there', True)
    super_d()
    agree('6 ...and after Super+D there', False)
    # to one that shows the desktop, its skip-taskbar window kept hidden meanwhile: that one is asked even so
    active(1)
    super_d()
    active(2)
    super_d()
    extension(False)
    super_d()
    extension(True)
    said = flag()
    held = held_after_switch()
    check('6 a switch to a workspace that shows the desktop keeps its window hidden, every frame', held is True, held)
    agree(f'6 from an empty workspace (said {said}, not shown there) to one that shows the desktop', True,
          (conky, 'skip-taskbar window'))
    super_d()
    agree('6 ...unshown', False, (conky, 'skip-taskbar window'))
    active(3)
    super_d()
    active(2)
    extension(False)
    extension(True)
    active(3)
    agree('6 from an empty workspace to another that shows the desktop', True)
    super_d()
    agree('6 ...unshown', False)
    active(1)

    # -- 7: activated from another workspace: mutter switches, then leaves show-desktop mode there (the switch
    # activates the window again: meta_workspace_activate_with_focus)
    settle()
    super_d()
    active(2)
    ext.call('Activate', '(su)', conky, now_ms())
    pump(wl, 1)
    d = desk()
    check('7 a skip-taskbar window activated from another workspace: it is shown and has the keyboard',
          d[conky]['shown'] and d[conky]['focus'], d[conky])
    agree('7 ...and its workspace', False, (conky, 'skip-taskbar window'))

    # -- 8: a window mutter keeps in show-desktop mode for another reason than the bridge's (its parent's parent is
    # hidden from the window list by someone else): its activation cannot leave the mode, and is not repeated
    settle()
    top, mid, low = ('xwlbridge:99:0x4b0010', 'xwlbridge:99:0x4b0011', 'xwlbridge:99:0x4b0012')
    w_top = window(top)
    w_mid = window(mid, parent=w_top, skip=True)
    w_low = window(low, parent=w_mid, skip=True)
    js(f'{find(top)}.hide_from_window_list()')
    super_d()
    d = desk()
    check('8 the dialog of a skip-taskbar dialog is hidden with the desktop', not d[low]['shown'] and
          d[oracle]['desktop'], (d[low], d[oracle]))
    n = activations(low)
    check('8 ...its activation, which cannot leave the mode, is redone once, not every frame', 1 <= n <= 2,
          f'{n} in 1 s')
    js(f'{find(top)}.show_in_window_list()')
    for w in (w_low, w_mid, w_top):
        w.destroy()
    pump(wl, 0.5)

    # -- 9: windows that show or not for another reason than the desktop tell nothing: a minimised skip-taskbar
    # window, one that another extension keeps from being shown, and one whose parents mutter keeps shown
    settle()
    active(2)
    w = window(top)
    ext.call('Minimize', '(sb)', top, True)
    ext.call('SetSkipTaskbar', '(sb)', top, True)
    pump(wl, 0.6)
    extension(False)
    extension(True)
    agree('9 the extension back with a minimised skip-taskbar window alone', False)
    w.destroy()
    w = window(mid, skip=True)
    js(f'{find(mid)}.inhibit_mapped()')
    extension(False)
    extension(True)
    agree('9 ...with one that another extension keeps hidden', False)
    w.destroy()
    pump(wl, 0.5)
    w_top = window(top)
    w_mid = window(mid, parent=w_top, skip=True)
    w_low = window(low, parent=w_mid, skip=True)
    js(f'{find(top)}.hide_from_window_list()')
    super_d()
    extension(False)
    extension(True)
    agree('9 ...with the dialogs of one that somebody else hides from the window list, shown', True, (low, 'dialog'))
    super_d()
    for w in (w_low, w_mid, w_top):
        w.destroy()
    pump(wl, 0.5)
    active(1)

    # -- 10: should the flag have gone wrong all the same, GetWorkspaces reads it off an ordinary window, and the
    # windows follow it
    settle()
    js(f'(() => {{ const e = Main.extensionManager.lookup({json.dumps(uuid)}).stateObj; '
       'e._showsDesktop.set(global.workspace_manager.get_active_workspace(), true); e._applyShowDesktop(); })()')
    pump(wl, 0.6)
    wrong = desk()[conky]['shown']
    ext.call('Minimize', '(sb)', plain, False)
    pump(wl, 0.6)
    said = flag()
    pump(wl, 0.6)
    agree(f'10 a wrong flag (the skip-taskbar window {"shown" if wrong else "hidden"} by it), asked for: it said {said}',
          said, (conky, 'skip-taskbar window'))

    settle()
    ct.stdin.write('quit\n')
    ct.wait(10)
    active(0)
    for settings, key in ((keys, 'show-desktop'), (prefs, 'num-workspaces'), (mutter, 'dynamic-workspaces')):
        settings.reset(key)
    Gio.Settings.sync()
    pump(wl, 1)


def enable_checks(wl, ext, cycles=120):
    """Every enable (each unlock is one) serves the whole interface. gjs caches an interface's methods by the address
    of its description and never drops the entry, so a description parsed again at each enable could take over the
    entry of a freed one: calls were then answered "No such method" until the next enable. A collection after each
    enable, as the shell makes one now and then, frees the last one's."""
    methods = ('Features', 'GetState', 'GetMonitors', 'GetWorkArea', 'GetWorkspaces', 'GetPointer')
    lost = []
    for i in range(cycles):
        ok, value = shell_eval('(() => { const e = Main.extensionManager.lookup("xwlbridge-windows@xwlbridge").stateObj; '
                               'e.disable(); e.enable(); imports.system.gc(); })()')
        if not ok:
            lost.append((i, value))
            break
        # the name is asked for again without waiting: a call can come before the shell has it
        pump(wl, 5, lambda: 'ServiceUnknown' not in (ext.error('Version') or ''))
        bad = [m for m in methods if (ext.error(m) or '').endswith('UnknownMethod')]
        if bad:
            lost.append((i, bad))
    check(f'every one of {cycles} enables serves every method', not lost, f'{len(lost)} did not: {lost[:5]}')


def pointer_checks(wl, ext):
    """GetPointer says where the pointer is and whether a button is held. The pointer is a virtual one of the shell's
    own; the desktop does nothing with its middle button."""
    def device(js):
        ok, value = shell_eval('(() => { const {Clutter, GLib} = imports.gi; const now = GLib.get_monotonic_time(); '
                               f'{js} return true; }})()')
        if not ok:
            print(f'     the shell: {value}', flush=True)

    def pointer(want):
        pump(wl, 5, lambda: ext.call('GetPointer')[0] == want)
        return ext.call('GetPointer')[0]

    device('const seat = Clutter.get_default_backend().get_default_seat(); globalThis.testPointer = '
           'seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE); '
           # down first: a pointer nobody has moved is in the top left corner, where the hot corner's barrier holds it
           'for (const x of [0, 400]) globalThis.testPointer.notify_absolute_motion(now, x, 300);')
    at = pointer((400, 300, False))
    check('GetPointer: the position, no button held', at == (400, 300, False), at)
    device('globalThis.testPointer.notify_button(now, Clutter.BUTTON_MIDDLE, Clutter.ButtonState.PRESSED);')
    at = pointer((400, 300, True))
    check('GetPointer: a button is held', at == (400, 300, True), at)
    device('globalThis.testPointer.notify_button(now, Clutter.BUTTON_MIDDLE, Clutter.ButtonState.RELEASED);')
    at = pointer((400, 300, False))
    check('GetPointer: ...and let go', at == (400, 300, False), at)
    device('globalThis.testPointer.run_dispose(); delete globalThis.testPointer;')


def main():
    wl = Wayland()
    ext = Ext()
    check('compositor offers xdg_toplevel_tag_manager_v1', 'xdg_toplevel_tag_manager_v1' in wl.globals)
    seat = wl.bind('wl_seat', 5) if 'wl_seat' in wl.globals else None
    shortcuts = (wl.bind('zwp_keyboard_shortcuts_inhibit_manager_v1', 1)
                 if 'zwp_keyboard_shortcuts_inhibit_manager_v1' in wl.globals else None)
    check('compositor offers wl_seat and zwp_keyboard_shortcuts_inhibit_manager_v1',
          seat is not None and shortcuts is not None, wl.globals.keys())

    # -- public calls
    check('Version() == 1', ext.call('Version') == (1,))
    feats = ext.call('Features')[0]
    # which release's extension runs (the doctor's check after an upgrade): the one of this tree
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'xwlbridge-windows@xwlbridge',
                           'metadata.json'), encoding='utf-8') as f:
        name = json.load(f)['version-name']
    check('VersionName() is metadata.json\'s version-name, and Features() lists version-name',
          'version-name' in feats and ext.call('VersionName') == (name,), feats)
    check('Features() lists move-resize, initial-position, initial-state, state',
          all(f in feats for f in ('move-resize', 'initial-position', 'initial-state', 'state')), feats)
    check('Features() lists window-type and skip-taskbar (E2)',
          all(f in feats for f in ('window-type', 'skip-taskbar')), feats)
    check('Features() lists restack (E4)', 'restack' in feats, feats)
    check('Features() lists opacity (E11)', 'opacity' in feats, feats)
    check('Features() lists apps-changed', 'apps-changed' in feats, feats)
    check('Features() lists initial-restore and initial-minimized (V26)',
          all(f in feats for f in ('initial-restore', 'initial-minimized')), feats)
    # E9: GetWorkspaces carries the active workspace's show-desktop flag (unset: nothing shows the desktop
    # here); no ShowDesktop is offered (mutter 50.1 exports no way to show the desktop)
    check('Features() lists showing-desktop, not show-desktop (E9)',
          'showing-desktop' in feats and 'show-desktop' not in feats, feats)
    ws = ext.call('GetWorkspaces')[0]
    check('GetWorkspaces() carries the show-desktop flag, unset (E9)', len(ws) == 3 and ws[2] is False, ws)
    check('Features() lists shortcuts-inhibit (I3)', 'shortcuts-inhibit' in feats, feats)
    # E9b: SetShowDesktopHides, carried out with Meta.Window.inhibit_mapped (mutter 50.1)
    check('Features() lists show-desktop-hides (E9b)', 'show-desktop-hides' in feats, feats)

    only = None
    if '--only' in sys.argv:
        i = sys.argv.index('--only')
        if i + 1 < len(sys.argv):
            only = sys.argv[i + 1]
    if only in ('i3', 'showdesktop', 'enables', 'pointer'):
        shell_ext = Gio.DBusProxy.new_sync(ext.bus, Gio.DBusProxyFlags.NONE, None, 'org.gnome.Shell.Extensions',
                                           '/org/gnome/Shell/Extensions', 'org.gnome.Shell.Extensions', None)
        if only == 'i3':
            i3_checks(wl, ext, seat, shortcuts, shell_ext)
        elif only == 'enables':
            enable_checks(wl, ext)
        elif only == 'pointer':
            pointer_checks(wl, ext)
        else:
            show_desktop_checks(wl, ext, shell_ext)
        check('no Wayland protocol error', not wl.errors, wl.errors)
        print(f'\n{PASS} passed, {FAIL} failed')
        return 1 if FAIL else 0

    # -- AppsChanged: the shell rescanned its application directories (the bridge uses this to resend the app
    # id of a window whose generated entry loaded after the window was mapped). Signals are unicast to the
    # callers the extension remembers, so subscribe first (as the bridge does with its first GetState).
    check('GetState() before any window is empty', ext.call('GetState')[0] == [])
    apps_dir = os.path.join(GLib.get_user_data_dir(), 'applications')
    os.makedirs(apps_dir, exist_ok=True)

    def write_desktop(name):
        path = os.path.join(apps_dir, f'xwlbridge-{name}.desktop')
        with open(path, 'w', encoding='utf-8') as f:
            f.write(f'[Desktop Entry]\nType=Application\nName={name}\nExec=true\n')
        return path

    ext.signals.clear()
    t0 = time.time()
    write_desktop('extprobe1')
    ok = pump(wl, 10, lambda: any(name == 'AppsChanged' for name, _ in ext.signals))
    took = int((time.time() - t0) * 1000)
    n = sum(1 for name, _ in ext.signals if name == 'AppsChanged')
    check(f'a .desktop entry written at the top level sends AppsChanged within 10 s ({took} ms)',
          ok and n == 1, (took, n, ext.signals[-3:]))
    # let the first scan settle, then two writes in one burst: one signal
    pump(wl, 1)
    ext.signals.clear()
    t0 = time.time()
    write_desktop('extprobe2')
    write_desktop('extprobe3')
    wrote = time.time() - t0
    ok = pump(wl, 10, lambda: any(name == 'AppsChanged' for name, _ in ext.signals))
    pump(wl, 1.2)
    n = sum(1 for name, _ in ext.signals if name == 'AppsChanged')
    check('two .desktop writes within 200 ms send one AppsChanged',
          wrote < 0.2 and ok and n == 1, (wrote, n, ext.signals[-3:]))

    mons = ext.call('GetMonitors')[0]
    check('GetMonitors(): two virtual monitors, one primary', len(mons) == 2 and sum(1 for m in mons if m[4]) == 1, mons)
    print('     monitors:', mons)
    m0 = mons[0]
    wa0 = m0[2]

    # -- initial position before the window exists
    tag_a = 'xwlbridge:99:0x400001'
    ext.call('SetInitialPosition', '(sii)', tag_a, 300, 200)
    a = Toplevel(wl, tag_a)
    pump(wl, 5, lambda: (s := state_of(ext, tag_a)) is not None and s['shown'] and a.configured >= 1)
    s = state_of(ext, tag_a)
    check('window A tracked and shown', s is not None and s['shown'], s)
    check('SetInitialPosition before the window: opens at 300,200', s is not None and tuple(s['rect'][:2]) == (300, 200), s and s['rect'])
    pump(wl, 0.5)
    first = [args for name, args in ext.signals if name == 'Changed' and args[0] == tag_a]
    check('first Changed for A already at 300,200 (no jump reported)', bool(first) and tuple(first[0][1][:2]) == (300, 200), first[:3])

    # -- MoveResize: move + resize
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, 100, 120, 500, 350, 0)
    check('MoveResize reply = asked rect (no clamp)', tuple(reply[0]) == (100, 120, 500, 350), reply)
    ok = pump(wl, 5, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1]) == (100, 120, 500, 350))
    check('Changed(A) reports 100,120 500x350 after the client drew it', ok, last_changed(ext, tag_a))
    check('client got a 500x350 configure', a.size == (500, 350), a.size)

    # -- move only, size kept (w,h = 0)
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, 160, 140, 0, 0, 0)
    check('MoveResize move-only reply (applied at once)', tuple(reply[0]) == (160, 140, 500, 350), reply)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1]) == (160, 140, 500, 350))
    check('Changed(A) after a move-only', ok, last_changed(ext, tag_a))

    # -- clamp to the work area of the window's monitor
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, wa0[0] - 400, wa0[1] + 50, 0, 0, 1)
    check('clamp: x pulled back to the work area', tuple(reply[0][:2]) == (wa0[0], wa0[1] + 50), (reply, wa0))
    # (A is 500 wide: mostly on monitor 0, then mostly past its right edge, on monitor 1)
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, wa0[0] + wa0[2] - 300, wa0[1], 0, 0, 1)
    check('clamp: right edge kept inside', reply[0][0] + reply[0][2] == wa0[0] + wa0[2], (reply, wa0))
    wa1_ = mons[1][2]
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, wa0[0] + wa0[2] - 100, wa0[1], 0, 0, 1)
    check('clamp: mostly on the next monitor -> inside that one', reply[0][0] == wa1_[0], (reply, wa1_))
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, 0, 0, 9000, 9000, 1)
    check('clamp: size limited to the work area', tuple(reply[0]) == tuple(wa0), (reply, wa0))
    ok = pump(wl, 5, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1]) == tuple(wa0))
    check('Changed(A) = the work area', ok, (last_changed(ext, tag_a), wa0))
    # -- the clamp is the target monitor's, and a monitor-sized rectangle stays
    m1, wa1 = mons[1][1], mons[1][2]
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, wa1[0] + 40, wa1[1] + 40, 300, 200, 1)
    check('clamp: a move to the other monitor goes there', tuple(reply[0]) == (wa1[0] + 40, wa1[1] + 40, 300, 200),
          (reply, wa1))
    pump(wl, 2)
    reply = ext.call('MoveResize', '(siiiiu)', tag_a, *m0[1], 1)
    check('clamp: a monitor-sized rectangle is not shrunk', tuple(reply[0]) == tuple(m0[1]), (reply, m0))
    pump(wl, 2)
    ext.call('MoveResize', '(siiiiu)', tag_a, 200, 150, 420, 320, 0)
    pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1]) == (200, 150, 420, 320))

    # -- bad arguments
    check('a tag without the xwlbridge: prefix -> InvalidArgs',
          ext.error('MoveResize', '(siiiiu)', 'other:1', 0, 0, 10, 10, 0) == 'org.freedesktop.DBus.Error.InvalidArgs')
    check('an unknown tag -> NoSuchWindow',
          ext.error('Raise', '(s)', 'xwlbridge:99:0xdead') == 'org.xwlbridge.Windows1.Error.NoSuchWindow')
    check('position out of range -> InvalidArgs',
          ext.error('MoveResize', '(siiiiu)', tag_a, 1 << 24, 0, 10, 10, 0) == 'org.freedesktop.DBus.Error.InvalidArgs')

    # -- an untagged-prefix window of ours is never touched or listed
    b = Toplevel(wl, 'notours:1', title='not ours')
    pump(wl, 2, lambda: b.configured >= 1)
    check('GetState lists only xwlbridge: windows', [t for t, _ in ext.call('GetState')[0]] == [tag_a], ext.call('GetState'))

    # -- another process: cannot see or touch A
    out = other_process('--call', 'MoveResize', tag_a)
    check('another process: MoveResize(A) -> NoSuchWindow', 'NoSuchWindow' in out, out)
    out = other_process('--call', 'GetState')
    check('another process: GetState() is empty', out == '([],)', out)
    out = other_process('--call', 'Version')
    check('another process: Version() answers', out == '(1,)', out)

    # -- a window of another process with an xwlbridge: tag: we cannot touch it
    tag_c = 'xwlbridge:98:0x500001'
    helper = subprocess.Popen([sys.executable, os.path.abspath(__file__), '--window', tag_c])
    time.sleep(2)
    check('another process\'s tagged window -> NoSuchWindow for us',
          ext.error('MoveResize', '(siiiiu)', tag_c, 0, 0, 100, 100, 0) == 'org.xwlbridge.Windows1.Error.NoSuchWindow')
    check('  ...and not in our GetState', tag_c not in [t for t, _ in ext.call('GetState')[0]])
    # SetInitialState names only the caller's own windows: our call for another process's tag waits for a
    # window of ours (none) and does not touch that window
    check('SetInitialState for another process\'s tag is accepted without a window',
          ext.error('SetInitialState', '(sa{sv})', tag_c, {'above': GLib.Variant('b', True)}) is None)
    out = other_process('--windowcall', tag_c, 'GetState')
    check('  ...and a window of another process with that tag is not above', "'above': False" in out, out)
    # a listener that never calls the extension hears nothing (signals are unicast to the owner)
    listener = subprocess.Popen([sys.executable, os.path.abspath(__file__), '--listen', '4'], stdout=subprocess.PIPE, text=True)
    time.sleep(1)

    # -- state changes
    ext.signals.clear()
    ext.call('SetAbove', '(sb)', tag_a, True)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 16)
    check('SetAbove(true) -> Changed flags has above (16)', ok, last_changed(ext, tag_a))
    check('  ...GetState above', state_of(ext, tag_a)['above'] is True)
    ext.call('SetAbove', '(sb)', tag_a, False)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and not c[4] & 16)
    check('SetAbove(false) -> cleared', ok, last_changed(ext, tag_a))

    check('Activate(timestamp 0) -> InvalidArgs', ext.error('Activate', '(su)', tag_a, 0) ==
          'org.freedesktop.DBus.Error.InvalidArgs')
    ext.call('Activate', '(su)', tag_a, now_ms())
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 32)
    check('Activate -> focused (32)', ok, last_changed(ext, tag_a))

    # -- E12: keep-below (an X window with _NET_WM_STATE_BELOW, or SetBelow): under every normal window,
    # even while focused, as on GNOME's own Xwayland
    tag_below = 'xwlbridge:99:0x40000c'
    tag_norm = 'xwlbridge:99:0x40000d'
    ext.call('SetInitialPosition', '(sii)', tag_below, 120, 140)
    ext.call('SetInitialPosition', '(sii)', tag_norm, 160, 170)
    fb = Toplevel(wl, tag_below, size=(300, 240))
    fnorm = Toplevel(wl, tag_norm, size=(300, 240))
    pump(wl, 5, lambda: (s := state_of(ext, tag_below)) is not None and s['shown'] and
         (n := state_of(ext, tag_norm)) is not None and n['shown'])
    ext.call('Activate', '(su)', tag_norm, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_norm)['focused'])
    ext.signals.clear()
    ext.call('SetBelow', '(sb)', tag_below, True)
    ok = pump(wl, 3, lambda: (stack_index(ext, tag_below) is not None and
                              stack_index(ext, tag_below) < stack_index(ext, tag_norm)))
    check('SetBelow(true): B is under N in the stacking', ok,
          (stack_index(ext, tag_below), stack_index(ext, tag_norm), ext.signals[-3:]))
    # activating B raises it first; the extension lowers it at once in the 'raised' handler, so the Restacked
    # that follows already has it under N
    ext.signals.clear()
    ext.call('Activate', '(su)', tag_below, now_ms())
    pump(wl, 3, lambda: any(n == 'Restacked' for n, _ in ext.signals))
    check('Activate(B): the Restacked after it has B still under N',
          stack_index(ext, tag_below) is not None and stack_index(ext, tag_below) < stack_index(ext, tag_norm),
          (stack_index(ext, tag_below), stack_index(ext, tag_norm), ext.signals[-3:]))
    ok = pump(wl, 3, lambda: state_of(ext, tag_below)['focused'])
    check('  ...and B has the focus', ok, state_of(ext, tag_below))
    check('  ...while still under N', stack_index(ext, tag_below) < stack_index(ext, tag_norm),
          (stack_index(ext, tag_below), stack_index(ext, tag_norm)))
    # N lowered (an X client's XLowerWindow, E4's Lower): B would sit above it; the restack puts B under it again
    ext.call('Lower', '(s)', tag_norm)
    ok = pump(wl, 3, lambda: (stack_index(ext, tag_below) is not None and
                              stack_index(ext, tag_below) < stack_index(ext, tag_norm)))
    check('Lower(N): B goes under N again (restack enforcement)', ok,
          (stack_index(ext, tag_below), stack_index(ext, tag_norm)))
    # a client that keeps raising B: the loop guard lowers at most BELOW_LOWERS_PER_SECOND times a second, and
    # once the guard's second has passed it is under N again
    ext.signals.clear()
    lowers = []
    t0 = time.time()
    while time.time() - t0 < 1.0:
        ext.signals.clear()
        ext.call('Raise', '(s)', tag_below)
        pump(wl, 0.05)
        for name, args in ext.signals:
            if name == 'Restacked' and tag_below in args[0] and tag_norm in args[0] and \
                    args[0].index(tag_below) < args[0].index(tag_norm):
                lowers.append(time.time())
    window = [t for t in lowers if t - t0 < 1.0]
    check('a raise loop on B: at most 4 lowers in the first second', len(window) <= 4, lowers)
    pump(wl, 1.3)
    ext.call('Raise', '(s)', tag_below)
    ok = pump(wl, 3, lambda: (stack_index(ext, tag_below) is not None and
                              stack_index(ext, tag_below) < stack_index(ext, tag_norm)))
    check('  ...and B ends under N', ok, (stack_index(ext, tag_below), stack_index(ext, tag_norm)))
    # SetBelow(false) gives the window back: an activation raises it above N
    ext.call('SetBelow', '(sb)', tag_below, False)
    ext.call('Activate', '(su)', tag_below, now_ms())
    ok = pump(wl, 3, lambda: state_of(ext, tag_below)['focused'])
    check('SetBelow(false) then Activate(B): B is on top', ok and
          stack_index(ext, tag_below) > stack_index(ext, tag_norm),
          (stack_index(ext, tag_below), stack_index(ext, tag_norm)))
    # the rest of the test expects A to have the keyboard
    ext.call('Activate', '(su)', tag_a, now_ms())
    ok = pump(wl, 3, lambda: state_of(ext, tag_a)['focused'])
    check('E12: A has the keyboard again', ok, state_of(ext, tag_a))
    fb.destroy()
    pump(wl, 1, lambda: any(n == 'WindowGone' and a_[0] == tag_below for n, a_ in ext.signals))
    fnorm.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_norm for n, a_ in ext.signals))
    check('the below windows are gone, A is still there',
          state_of(ext, tag_a) is not None and state_of(ext, tag_below) is None and
          state_of(ext, tag_norm) is None)
    ext.signals.clear()

    # -- E5: Focus moves the keyboard only between windows of the process that has it
    tag_f = 'xwlbridge:99:0x400009'
    ff = Toplevel(wl, tag_f, size=(220, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_f)) is not None and s['shown'])
    check('Focus(timestamp 0) -> InvalidArgs', ext.error('Focus', '(su)', tag_f, 0) ==
          'org.freedesktop.DBus.Error.InvalidArgs')
    ext.call('Focus', '(su)', tag_f, now_ms())
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_f)) is not None and c[4] & 32)
    check('Focus(B) while the caller\'s A has the keyboard -> B focused', ok,
          (last_changed(ext, tag_f), state_of(ext, tag_a), state_of(ext, tag_f)))
    check('  ...A no longer has it', not state_of(ext, tag_a)['focused'], state_of(ext, tag_a))
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_a) is not None and state_of(ext, tag_a)['focused'])
    # another process (whose window did not take the keyboard at map) asks Focus for its own window: while
    # our A has the keyboard it is refused, and A keeps it
    tag_h = 'xwlbridge:97:0x500002'
    out = other_process('--windowcall', tag_h, 'Focus', tag_h, str(now_ms()))
    check('Focus from another pid while our A has the keyboard -> accepted without error', out == '()', out)
    pump(wl, 1)
    check('  ...and A still has the keyboard', state_of(ext, tag_a)['focused'], state_of(ext, tag_a))
    ff.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_f for n, a_ in ext.signals))
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_a) is not None and state_of(ext, tag_a)['focused'])
    ext.signals.clear()

    # -- E14/no-focus: a click on a window that never takes the keyboard (an on-screen keyboard) leaves
    # the keyboard where it was, as on GNOME's own Xwayland; the click still raises it
    tag_nf = 'xwlbridge:99:0x40000a'
    fn = Toplevel(wl, tag_nf, size=(220, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_nf)) is not None and s['shown'])
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_a) is not None and state_of(ext, tag_a)['focused'])
    ext.signals.clear()
    ext.call('SetNoFocus', '(sb)', tag_nf, True)
    ext.call('Activate', '(su)', tag_nf, now_ms())
    ok = pump(wl, 4, lambda: state_of(ext, tag_a) is not None and state_of(ext, tag_a)['focused'])
    check('a no-focus window activated while A is focused: A keeps the keyboard', ok,
          (state_of(ext, tag_a), state_of(ext, tag_nf)))
    check('  ...and the no-focus window did not stay focused', not state_of(ext, tag_nf)['focused'],
          state_of(ext, tag_nf))
    check('  ...and the hand-back did not raise A over it',
          state_of(ext, tag_a)['stack'] < state_of(ext, tag_nf)['stack'],
          (state_of(ext, tag_a), state_of(ext, tag_nf)))
    ext.call('SetNoFocus', '(sb)', tag_nf, False)
    ext.call('Activate', '(su)', tag_nf, now_ms())
    ok = pump(wl, 4, lambda: state_of(ext, tag_nf) is not None and state_of(ext, tag_nf)['focused'])
    check('SetNoFocus(false) then activated: the window keeps the keyboard', ok,
          (state_of(ext, tag_a), state_of(ext, tag_nf)))
    # the window that had the keyboard closes and mutter gives it to the no-focus window: there is nothing to
    # give it back to (the remembered window is forgotten when it is unmanaged), so the no-focus window keeps it
    tag_t = 'xwlbridge:99:0x40000b'
    ft = Toplevel(wl, tag_t, size=(200, 120))
    pump(wl, 5, lambda: (s := state_of(ext, tag_t)) is not None and s['shown'])
    ext.call('Activate', '(su)', tag_t, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_t) is not None and state_of(ext, tag_t)['focused'])
    ext.call('SetNoFocus', '(sb)', tag_nf, True)
    pump(wl, 1)
    ft.destroy()
    ok = pump(wl, 4, lambda: state_of(ext, tag_nf) is not None and state_of(ext, tag_nf)['focused'])
    check('the focused window closes: the no-focus window mutter focuses next keeps the keyboard', ok,
          (state_of(ext, tag_a), state_of(ext, tag_nf)))
    ext.call('SetNoFocus', '(sb)', tag_nf, False)
    ext.signals.clear()
    out = other_process('--call', 'SetNoFocus', tag_a, 'True')
    check('SetNoFocus for another process\'s window -> NoSuchWindow', 'NoSuchWindow' in out, out)
    out = other_process('--call', 'SetShowDesktopHides', tag_a, 'True')
    check('SetShowDesktopHides for another process\'s window -> NoSuchWindow (E9b)', 'NoSuchWindow' in out, out)
    # the activation may still have a configure on the way: drain it before destroying the surface
    pump(wl, 1)
    fn.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_nf for n, a_ in ext.signals))
    ext.signals.clear()

    ext.call('Minimize', '(sb)', tag_a, True)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 2)
    check('Minimize(true) -> minimized (2)', ok, last_changed(ext, tag_a))
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 64 and not c[4] & 128)
    check('Minimize(true) -> HIDDEN (64), not VISIBLE (128)', ok, last_changed(ext, tag_a))
    ext.call('Minimize', '(sb)', tag_a, False)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and not c[4] & 2)
    check('Minimize(false) -> cleared', ok, last_changed(ext, tag_a))
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 128 and not c[4] & 64)
    check('Minimize(false) -> VISIBLE (128), not HIDDEN (64)', ok, last_changed(ext, tag_a))

    ext.call('Stick', '(sb)', tag_a, True)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[3] == -1)
    check('Stick(true) -> workspace -1', ok, last_changed(ext, tag_a))
    ext.call('Stick', '(sb)', tag_a, False)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and c[3] >= 0)
    check('Stick(false) -> a workspace again', ok, last_changed(ext, tag_a))
    check('SetWorkspace(99) -> InvalidArgs', ext.error('SetWorkspace', '(si)', tag_a, 99) == 'org.freedesktop.DBus.Error.InvalidArgs')
    check('SetWorkspace(0) accepted', ext.error('SetWorkspace', '(si)', tag_a, 0) is None)
    check('SetDemandsAttention(true/false) accepted', ext.error('SetDemandsAttention', '(sb)', tag_a, True) is None and
          ext.error('SetDemandsAttention', '(sb)', tag_a, False) is None)
    check('Raise accepted', ext.error('Raise', '(s)', tag_a) is None)

    # -- SetInitialPosition on a shown window moves it now
    ext.call('SetInitialPosition', '(sii)', tag_a, 250, 260)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1][:2]) == (250, 260))
    check('SetInitialPosition on a shown window moves it', ok, last_changed(ext, tag_a))

    # -- SetInitialState before the window exists: in force from the first frame (mutter applies initial
    # state at manage), not racing the window's tag
    tag_s = 'xwlbridge:99:0x400004'
    ext.signals.clear()

    def click(tag):
        """The keyboard on this window as the user's click on it gives it (mutter's own activation). The bridge's
        Activate would be refused while another app has the keyboard, and the helper process's window can: mutter
        gives it the keyboard when A is minimised."""
        was = shell_eval('global.display.focus_window?.get_tag() ?? null')[1]
        shell_eval(f'Main.activateWindow(global.display.list_all_windows().find(w => w.get_tag() === "{tag}"))')
        pump(wl, 3, lambda: (s := state_of(ext, tag)) is not None and s['focused'])
        print(f'info the user gives the keyboard to {tag}; it was on {was}', flush=True)

    # the main window keeps the keyboard while the panel maps (E2/BL-3)
    click(tag_a)
    ext.call('SetInitialState', '(sa{sv})', tag_s, {
        'above': GLib.Variant('b', True),
        'type': GLib.Variant('u', 1),            # UTILITY
        'skip_taskbar': GLib.Variant('b', True),
    })
    fs = Toplevel(wl, tag_s, size=(220, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_s)) is not None and s['shown'])
    s = state_of(ext, tag_s)
    check('SetInitialState before the window: above at its first show', s is not None and s['above'], s)
    # the type mutter would see for the X window: UTILITY (Meta.WindowType.UTILITY == 7)
    check('SetInitialState{type: UTILITY}: the window is a UTILITY from its first show',
          s is not None and s['type'] == 7, s)
    check('SetInitialState{skip_taskbar: true}: hidden from the window list',
          s is not None and s['skip_taskbar'] is True, s)
    check('  ...and the palette did not take the keyboard', state_of(ext, tag_a)['focused'] and
          not s['focused'], (state_of(ext, tag_a), s))
    # the state is applied at the first show; wait for that Changed itself (GetState can answer before the
    # idle that flushes it runs)
    pump(wl, 2, lambda: any(n == 'Changed' and a[0] == tag_s for n, a in ext.signals))
    first_s = [args for name, args in ext.signals if name == 'Changed' and args[0] == tag_s]
    check('  ...the first Changed already says above', bool(first_s) and first_s[0][4] & 16, first_s[:3])
    check('SetInitialState: an unknown key is ignored without an error',
          ext.error('SetInitialState', '(sa{sv})', tag_s, {'below': GLib.Variant('b', True)}) is None)
    check('SetInitialState: a wrong-typed known key is ignored without an error',
          ext.error('SetInitialState', '(sa{sv})', tag_s, {'above': GLib.Variant('s', 'yes')}) is None)
    check('  ...and nothing changed', state_of(ext, tag_s)['above'] is True)
    ext.call('SetInitialState', '(sa{sv})', tag_s, {'above': GLib.Variant('b', False)})
    ok = pump(wl, 3, lambda: not state_of(ext, tag_s)['above'])
    check('SetInitialState on a shown window is applied at once', ok, state_of(ext, tag_s))
    check('SetInitialState: an unknown type value is ignored',
          ext.error('SetInitialState', '(sa{sv})', tag_s, {'type': GLib.Variant('u', 99)}) is None and
          state_of(ext, tag_s)['type'] == 7, state_of(ext, tag_s))
    fs.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_s for n, a_ in ext.signals))
    ext.signals.clear()

    # -- a window that opens above has the place mutter gives it beside another one that is above: over it, and a
    # palette under the focus window. (That no raise comes before mutter has the window in its stack is seen in the
    # shell's log: run_windows_ext.sh.)
    tag_t, tags_w = 'xwlbridge:99:0x400026', ('xwlbridge:99:0x400027', 'xwlbridge:99:0x400028')
    over = [Toplevel(wl, tag_t, size=(240, 160))]
    pump(wl, 5, lambda: (s := state_of(ext, tag_t)) is not None and s['shown'])
    ext.call('SetAbove', '(sb)', tag_t, True)
    for tag_w, kind, what in zip(tags_w, (1, 0), ('a palette is under the focus window', 'another window over it')):
        click(tag_t)
        ext.call('SetInitialState', '(sa{sv})', tag_w, {'above': GLib.Variant('b', True), 'type': GLib.Variant('u', kind)})
        over.append(Toplevel(wl, tag_w, size=(600, 450)))
        pump(wl, 5, lambda: (s := state_of(ext, tag_w)) is not None and s['shown'])
        s = state_of(ext, tag_w)
        check(f'SetInitialState{{above}} beside a window that is above: {what}',
              s['above'] and (stack_index(ext, tag_w) < stack_index(ext, tag_t)) == (kind == 1),
              (s, state_of(ext, tag_t)))
    for t in over:
        t.destroy()
    pump(wl, 3, lambda: not any(state_of(ext, t) for t in (tag_t, *tags_w)))
    ext.signals.clear()

    # -- an unknown type value before the window leaves it NORMAL (0)
    tag_u = 'xwlbridge:99:0x400005'
    ext.call('SetInitialState', '(sa{sv})', tag_u, {'type': GLib.Variant('u', 99)})
    u = Toplevel(wl, tag_u, size=(200, 150))
    pump(wl, 4, lambda: (s := state_of(ext, tag_u)) is not None and s['shown'])
    s = state_of(ext, tag_u)
    check('SetInitialState{type: unknown} before the window: it stays NORMAL',
          s is not None and s['type'] == 0 and s['skip_taskbar'] is False, s)

    # -- V26 UX-06: a window that maps maximised restores to its own rectangle. Placing it there before
    # mutter maximises it makes that rectangle mutter's saved one.
    tag_r = 'xwlbridge:99:0x400023'
    restore = (250, 180, 360, 240)
    ext.call('SetInitialState', '(sa{sv})', tag_r, {'restore_rect': GLib.Variant('(iiii)', restore)})
    r = Toplevel(wl, tag_r, size=restore[2:], maximized=True)
    ok = pump(wl, 5, lambda: (s := state_of(ext, tag_r)) is not None and s['shown'] and s['maximized'])
    check('restore_rect: the window maps maximised', ok, state_of(ext, tag_r))
    full = tuple(state_of(ext, tag_r)['rect'])
    ext.signals.clear()
    r.unmaximize()
    # mutter takes the state back at the request, and the size when the client (this process) has drawn it: until
    # then the window is still where it was maximised
    ok = pump(wl, 5, lambda: (s := state_of(ext, tag_r)) is not None and not s['maximized'] and
              tuple(s['rect']) != full)
    pump(wl, 0.5)
    s = state_of(ext, tag_r)
    check('restore_rect: the first unmaximise restores to it',
          ok and tuple(s['rect']) == restore, s and s['rect'])
    rects = [tuple(a_[1]) for n, a_ in ext.signals if n == 'Changed' and a_[0] == tag_r]
    check('  ...with no other place reported on the way', restore in rects and set(rects) <= {full, restore}, rects)
    r.destroy()
    pump(wl, 3, lambda: any(n == 'WindowGone' and a_[0] == tag_r for n, a_ in ext.signals))
    ext.signals.clear()

    # -- V26 UX-07: a window asked to start minimised paints no frame, and its first report is already
    # minimised and never VISIBLE
    tag_m = 'xwlbridge:99:0x400024'
    ext.call('SetInitialState', '(sa{sv})', tag_m, {'minimized': GLib.Variant('b', True), 'above': GLib.Variant('b', True)})
    m = Toplevel(wl, tag_m, size=(400, 300))
    # and its Changed read (GetState can answer before it)
    ok = pump(wl, 5, lambda: (s := state_of(ext, tag_m)) is not None and s['minimized'] and
              last_changed(ext, tag_m) is not None)
    s = state_of(ext, tag_m)
    changes = [a_ for n, a_ in ext.signals if n == 'Changed' and a_[0] == tag_m]
    check('initial minimized: minimised from its first report',
          ok and s is not None and bool(changes) and changes[0][4] & 2, (s, changes[:3]))
    check('initial minimized: never VISIBLE (not showing), and no frame painted',
          all(not a_[4] & 128 for a_ in changes) and m.frames == 0, (changes[:3], m.frames))
    check('initial minimized and above: above from its first report', bool(changes) and changes[0][4] & 16, changes[:3])
    ext.call('Minimize', '(sb)', tag_m, False)
    above = f'global.display.list_all_windows().find(w => w.get_tag() === "{tag_m}").is_above()'
    ok = pump(wl, 5, lambda: shell_eval(above) == (True, 'true'))
    check('  ...and in mutter once it is shown', ok, state_of(ext, tag_m))
    m.destroy()
    pump(wl, 3, lambda: any(n == 'WindowGone' and a_[0] == tag_m for n, a_ in ext.signals))
    ext.signals.clear()
    u.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_u for n, a_ in ext.signals))
    ext.signals.clear()

    # -- E3/W11: focus on map follows GNOME's own Xwayland: an input-less window (an on-screen
    # keyboard) and a user time of 0 (show-without-activating) do not take the keyboard
    click(tag_a)
    tag_b = 'xwlbridge:99:0x400006'
    ext.call('SetInitialState', '(sa{sv})', tag_b, {'no_input': GLib.Variant('b', True)})
    fb = Toplevel(wl, tag_b, size=(220, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_b)) is not None and s['shown'])
    pump(wl, 1)
    sb = state_of(ext, tag_b)
    check('an input-less window that maps does not take the keyboard',
          state_of(ext, tag_a)['focused'] and not sb['focused'], (state_of(ext, tag_a), sb))
    fb.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_b for n, a_ in ext.signals))
    ext.signals.clear()

    tag_c = 'xwlbridge:99:0x400007'
    ext.call('SetInitialPosition', '(sii)', tag_c, 250, 260)
    ext.call('SetInitialState', '(sa{sv})', tag_c, {'user_time': GLib.Variant('u', 0)})
    fc = Toplevel(wl, tag_c, size=(420, 320))
    pump(wl, 5, lambda: (s := state_of(ext, tag_c)) is not None and s['shown'])
    pump(wl, 1)
    sc = state_of(ext, tag_c)
    check('a window with _NET_WM_USER_TIME 0 that maps does not take the keyboard',
          state_of(ext, tag_a)['focused'] and not sc['focused'], (state_of(ext, tag_a), sc))
    check('  ...and it demands attention', sc['demands_attention'] is True, sc)
    fc.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_c for n, a_ in ext.signals))
    ext.signals.clear()

    tag_e = 'xwlbridge:99:0x400008'
    fe = Toplevel(wl, tag_e, size=(220, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_e)) is not None and s['shown'])
    pump(wl, 2, lambda: state_of(ext, tag_e)['focused'])
    # informational: whether a plain new window is focused on map is mutter's own policy in this headless shell;
    # what matters is that the map-focus code left it alone (no attention)
    print('info a window without map-focus keys: focused =', state_of(ext, tag_e)['focused'])
    check('a window without map-focus keys is left alone (no attention)', not state_of(ext, tag_e)['demands_attention'], state_of(ext, tag_e))
    fe.destroy()
    pump(wl, 2, lambda: any(n == 'WindowGone' and a_[0] == tag_e for n, a_ in ext.signals))
    ext.signals.clear()

    # -- second window of ours: stacking
    click(tag_a)
    tag_d = 'xwlbridge:99:0x400002'
    d = Toplevel(wl, tag_d, size=(200, 150))
    pump(wl, 4, lambda: (s := state_of(ext, tag_d)) is not None and s['shown'])
    ext.call('Activate', '(su)', tag_d, now_ms())
    # wait for the signal itself (a fixed 2 s wait flaked under load)
    pump(wl, 6, lambda: (lambda r: bool(r) and r[-1] == [tag_a, tag_d])([a[0] for n, a in ext.signals if n == 'Restacked']))
    restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
    check('Restacked lists our windows bottom-to-top', bool(restacks) and restacks[-1] == [tag_a, tag_d], restacks[-3:])
    st = ext.call('GetState')[0]
    check('GetState stack order matches', [t for t, dd in sorted(st, key=lambda e: e[1]['stack'])] == [tag_a, tag_d], st)
    ext.call('Activate', '(su)', tag_a, now_ms())
    # wait for the signal itself (a fixed 2 s wait flaked under load)
    pump(wl, 6, lambda: (lambda r: bool(r) and r[-1] == [tag_d, tag_a])([a[0] for n, a in ext.signals if n == 'Restacked']))
    restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
    check('Activate(A) -> Restacked [D, A]', bool(restacks) and restacks[-1] == [tag_d, tag_a], restacks[-3:])
    # -- E4: a raise without focus by GNOME's rule and a client's lower
    ext.call('Lower', '(s)', tag_a)
    pump(wl, 6, lambda: (lambda r: bool(r) and r[-1] == [tag_a, tag_d])([a[0] for n, a in ext.signals if n == 'Restacked']))
    restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
    check('Lower(A) -> Restacked [A, D]', bool(restacks) and restacks[-1] == [tag_a, tag_d], restacks[-3:])
    ext.call('RaiseIf', '(su)', tag_a, now_ms())
    pump(wl, 6, lambda: (lambda r: bool(r) and r[-1] == [tag_d, tag_a])([a[0] for n, a in ext.signals if n == 'Restacked']))
    restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
    check('RaiseIf(A, now) while A has the keyboard -> Restacked [D, A]',
          bool(restacks) and restacks[-1] == [tag_d, tag_a], restacks[-3:])
    out = other_process('--call', 'RaiseIf', tag_a, str(now_ms() - 60000))
    check('RaiseIf from another pid with an old time -> refused', 'NoSuchWindow' in out, out)
    # -- a window that is not showing goes below every showing one (it stays mapped in X)
    ext.call('Minimize', '(sb)', tag_a, True)
    # wait for the signal itself (a fixed 2 s wait flaked under load)
    pump(wl, 6, lambda: (lambda r: bool(r) and r[-1] == [tag_a, tag_d])([a[0] for n, a in ext.signals if n == 'Restacked']))
    restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
    check('Minimize(A) -> Restacked [A, D]', bool(restacks) and restacks[-1] == [tag_a, tag_d], restacks[-3:])
    ext.call('Minimize', '(sb)', tag_a, False)
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 2)
    if ext.error('SetWorkspace', '(si)', tag_a, 1) is None:  # a second workspace exists (dynamic workspaces)
        pump(wl, 2)
        restacks = [args[0] for name, args in ext.signals if name == 'Restacked']
        check('A on another workspace -> Restacked [A, D]', bool(restacks) and restacks[-1] == [tag_a, tag_d],
              restacks[-3:])
        ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and not c[4] & 128 and not c[4] & 64)
        check('A on another workspace -> not VISIBLE (128), not HIDDEN (64)', ok, last_changed(ext, tag_a))
        ext.call('SetWorkspace', '(si)', tag_a, 0)
        pump(wl, 2)
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 2)

    lout, _ = listener.communicate(timeout=10)
    check('a process that never called the extension received no signal', lout.strip() == '0', lout)

    # -- window gone
    ext.signals.clear()
    d.destroy()
    ok = pump(wl, 3, lambda: any(n == 'WindowGone' and a_[0] == tag_d for n, a_ in ext.signals))
    check('WindowGone(D) after the toplevel is destroyed', ok, ext.signals[-3:])

    # -- P2: a window that goes while its "not responding" dialog is up (its app was killed): the dialog hides while
    # the window's actor is still there. At 'unmanaged' GNOME's closeDialog.js threw, a JS ERROR in the shell's log,
    # which run_windows_ext.sh counts as a failure
    tag_n = 'xwlbridge:99:0x40000c'
    fn = Toplevel(wl, tag_n, size=(260, 180))
    pump(wl, 5, lambda: (s := state_of(ext, tag_n)) is not None and s['shown'])
    dialogs = ("global.get_window_actors().flatMap(a => a.get_children())"
               ".filter(c => c.get_first_child()?.has_style_class_name?.('close-dialog')).length")
    ext.call('SetAlive', '(sb)', tag_n, False)
    ok = pump(wl, 3, lambda: shell_eval(dialogs)[1] == '1')
    check('SetAlive(false): the "not responding" dialog is up', ok, shell_eval(dialogs))
    ext.signals.clear()
    fn.destroy()
    ok = pump(wl, 3, lambda: any(n == 'WindowGone' and a_[0] == tag_n for n, a_ in ext.signals)
              and shell_eval(dialogs)[1] == '0')
    check('  ...its window goes: so does the dialog (and the shell logs no error: see the end)', ok,
          (shell_eval(dialogs), ext.signals[-3:]))

    # -- disable / enable the extension (as the lock screen does)
    shell_ext = Gio.DBusProxy.new_sync(ext.bus, Gio.DBusProxyFlags.NONE, None, 'org.gnome.Shell.Extensions',
                                       '/org/gnome/Shell/Extensions', 'org.gnome.Shell.Extensions', None)
    # a second window, minimized across the disable/enable
    tag_e = 'xwlbridge:99:0x400003'
    Toplevel(wl, tag_e, size=(180, 120))
    pump(wl, 4, lambda: (s := state_of(ext, tag_e)) is not None and s['shown'])
    ext.call('Minimize', '(sb)', tag_e, True)
    pump(wl, 2, lambda: (c := last_changed(ext, tag_e)) is not None and c[4] & 2)
    shell_ext.call_sync('DisableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
    pump(wl, 1)
    check('disabled: the name is gone', ext.error('Version') is not None)
    shell_ext.call_sync('EnableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
    pump(wl, 1)
    check('enabled again: Version answers', ext.call('Version') == (1,))
    s = state_of(ext, tag_a)
    check('  ...and GetState has A again (found by its tag)', s is not None and tuple(s['rect'][:2]) == (250, 260), s)
    s = state_of(ext, tag_e)
    check('  ...a window minimized across it: shown and minimized', s is not None and s['shown'] and s['minimized'], s)
    ext.signals.clear()
    ext.call('Minimize', '(sb)', tag_e, False)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_e)) is not None and not c[4] & 2)
    check('  ...restoring it sends Changed', ok, ext.signals[-3:])
    ext.signals.clear()
    ext.call('MoveResize', '(siiiiu)', tag_a, 300, 300, 0, 0, 0)
    ok = pump(wl, 3, lambda: (c := last_changed(ext, tag_a)) is not None and tuple(c[1][:2]) == (300, 300))
    check('  ...signals flow again after the resync', ok, ext.signals[-3:])

    # -- E14: a no-focus window that opens while the extension is off (behind the lock screen) gets the keyboard, as
    # mutter knows nothing of that. Told so after the enable, it gives it back to the window used last before it; a
    # window that merely has the keyboard at the enable keeps it
    ext.call('Activate', '(su)', tag_a, now_ms())
    pump(wl, 3, lambda: state_of(ext, tag_a)['focused'])
    shell_ext.call_sync('DisableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
    tag_l, tag_l0 = 'xwlbridge:99:0x400061', 'xwlbridge:99:0x400064'
    fl0 = Toplevel(wl, tag_l0, size=(220, 160))
    pump(wl, 2)
    fl = Toplevel(wl, tag_l, size=(220, 160))
    pump(wl, 2)
    shell_ext.call_sync('EnableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
    pump(wl, 5, lambda: ext.error('Version') is None and state_of(ext, tag_l) is not None)
    pump(wl, 1)
    check('a window that opened while the extension was off has the keyboard', state_of(ext, tag_l)['focused'],
          (state_of(ext, tag_a), state_of(ext, tag_l)))
    ext.call('SetNoFocus', '(sb)', tag_l, True)
    ext.call('SetNoFocus', '(sb)', tag_l0, True)
    ok = pump(wl, 4, lambda: state_of(ext, tag_a)['focused'])
    check('  ...told that it never takes it, and then that the one before it does not: back to the one before both', ok,
          (state_of(ext, tag_a), state_of(ext, tag_e), state_of(ext, tag_l0), state_of(ext, tag_l)))
    fl.destroy()
    fl0.destroy()
    pump(wl, 2, lambda: state_of(ext, tag_l) is None and state_of(ext, tag_l0) is None)
    pump(wl, 1)

    # -- V26: a window that opened maximised goes back to its own rectangle also when the extension was off in between
    # (told once, at the map), but not if it was unmaximised meanwhile
    def off_and_on(meanwhile=lambda: None):
        shell_ext.call_sync('DisableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
        pump(wl, 0.5)
        meanwhile()
        pump(wl, 0.5)
        shell_ext.call_sync('EnableExtension', GLib.Variant('(s)', ('xwlbridge-windows@xwlbridge',)), 0, 5000, None)
        pump(wl, 5, lambda: ext.error('Version') is None and ext.call('GetState')[0])
        pump(wl, 0.5)

    for tag_k, back in ('xwlbridge:99:0x400062', True), ('xwlbridge:99:0x400063', False):
        ext.call('SetInitialState', '(sa{sv})', tag_k, {'restore_rect': GLib.Variant('(iiii)', restore)})
        k = Toplevel(wl, tag_k, size=restore[2:], maximized=True)
        pump(wl, 5, lambda: (s := state_of(ext, tag_k)) is not None and s['shown'] and s['maximized'])
        full = tuple(state_of(ext, tag_k)['rect'])
        if back:
            off_and_on()
            off_and_on()
            k.unmaximize()
        else:
            off_and_on(k.unmaximize)
        pump(wl, 5, lambda: not state_of(ext, tag_k)['maximized'] and tuple(state_of(ext, tag_k)['rect']) != full)
        pump(wl, 0.5)
        rect = tuple(state_of(ext, tag_k)['rect'])
        check('restore_rect: the extension off and on twice, then unmaximised: restored to it' if back else
              'restore_rect: unmaximised while the extension is off: left where mutter put it', (rect == restore) == back, rect)
        k.destroy()
        pump(wl, 3, lambda: state_of(ext, tag_k) is None)
    pump(wl, 1)  # (the signals about it, before the next check counts its own)

    # -- a scale change: MonitorsChanged comes before the Changed of the windows it moved, so a caller that converts
    # with the layout's scale (the bridge: X = logical x S) knows which reports are in the new layout. Only the
    # scale-up row tells the orders apart: there mutter moves A in the turn of the change, while at the scale-down
    # its Changed comes in a later turn, after MonitorsChanged whichever order a flush has (the 0.3.0 extension
    # passes that row too)
    for scale_up in (True, False):
        ext.signals.clear()
        what = set_scale(ext.bus, 0, scale_up)
        ok = pump(wl, 4, lambda: any(n == 'Changed' and a_[0] == tag_a for n, a_ in ext.signals)
                  and any(n == 'MonitorsChanged' for n, _ in ext.signals))
        names = [n if n != 'Changed' else f'Changed({a_[0][-1]})' for n, a_ in ext.signals]
        first_mc = next((i for i, (n, _) in enumerate(ext.signals) if n == 'MonitorsChanged'), None)
        first_a = next((i for i, (n, a_) in enumerate(ext.signals) if n == 'Changed' and a_[0] == tag_a), None)
        check(f'monitor 0 {what}: MonitorsChanged, then the Changed of the windows it moved',
              ok and first_mc is not None and first_a is not None and first_mc < first_a, names)

    # E11: _NET_WM_WINDOW_OPACITY (mutter's 8-bit value) on the window actor, and it survives a minimise.
    # (at the end: minimizing the focused window would move the keyboard for the focus checks above)
    ext.call('SetOpacity', '(sy)', tag_a, 128)
    ok = pump(wl, 3, lambda: (s := state_of(ext, tag_a)) is not None and s.get('opacity') == 128)
    check('SetOpacity(128): the actor container is at 128', ok, state_of(ext, tag_a))
    ext.call('Minimize', '(sb)', tag_a, True)
    pump(wl, 2, lambda: (c := last_changed(ext, tag_a)) is not None and c[4] & 2)
    ext.call('Minimize', '(sb)', tag_a, False)
    ok = pump(wl, 3, lambda: (s := state_of(ext, tag_a)) is not None and s.get('opacity') == 128 and
              not s['minimized'])
    check('SetOpacity survives Minimize(true)/Minimize(false)', ok, state_of(ext, tag_a))
    check('SetOpacity with a uint instead of a byte -> InvalidArgs',
          ext.error('SetOpacity', '(su)', tag_a, 128) == 'org.freedesktop.DBus.Error.InvalidArgs')
    ext.call('SetOpacity', '(sy)', tag_a, 255)

    # -- v_tagreuse E1: a tag is a whole string. The bridge numbers each show of an X window in the tag's last
    # field (xwlbridge:<display>:0x<xid>:<show>), so the calls it makes for show 2 of an X window id while the
    # desktop window of show 1 is still up (closing, or another app's window that had the id) never reach that
    # window: they wait for the window tagged with show 2 (or answer NoSuchWindow until it is there). This guards
    # the contract the bridge's fix rests on against a later "smart" match on the tag's prefix.
    tag_e1 = 'xwlbridge:99:0x4a0200:1'
    tag_e2 = 'xwlbridge:99:0x4a0200:2'
    e1 = Toplevel(wl, tag_e1, size=(240, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_e1)) is not None and s['shown'] and e1.configured >= 1)
    pump(wl, 0.3)
    e1_before = state_of(ext, tag_e1)
    check('E1: show 1 tracked and shown', e1_before is not None and e1_before['shown'], e1_before)
    check('E1: SetInitialState for show 2 is accepted while show 1 is up',
          ext.error('SetInitialState', '(sa{sv})', tag_e2, {'above': GLib.Variant('b', True)}) is None)
    check('E1: SetInitialPosition for show 2 is accepted while show 1 is up',
          ext.error('SetInitialPosition', '(sii)', tag_e2, 40, 300) is None)
    err = ext.error('Raise', '(s)', tag_e2)
    check('E1: Raise of show 2 answers NoSuchWindow (show 1 is another window)',
          err is not None and 'NoSuchWindow' in err, err)
    pump(wl, 0.5)
    e1_after = state_of(ext, tag_e1)
    check('E1: show 1 is not made above and not moved',
          e1_before is not None and e1_after is not None and not e1_after['above'] and
          tuple(e1_after['rect'][:2]) == tuple(e1_before['rect'][:2]), (e1_before, e1_after))
    e2 = Toplevel(wl, tag_e2, size=(240, 160))
    pump(wl, 5, lambda: (s := state_of(ext, tag_e2)) is not None and s['shown'] and e2.configured >= 1)
    s = state_of(ext, tag_e2)
    check('E1: show 2 is above and at 40,300 at its first show',
          s is not None and s['above'] and tuple(s['rect'][:2]) == (40, 300), s)
    e1.destroy()
    e2.destroy()
    pump(wl, 3, lambda: state_of(ext, tag_e1) is None and state_of(ext, tag_e2) is None)

    i3_checks(wl, ext, seat, shortcuts, shell_ext)
    show_desktop_checks(wl, ext, shell_ext)
    enable_checks(wl, ext)
    pointer_checks(wl, ext)

    helper.terminate()
    helper.wait(5)
    check('no Wayland protocol error', not wl.errors, wl.errors)
    print(f'\n{PASS} passed, {FAIL} failed')
    return 1 if FAIL else 0


def set_scale(bus, index, up):
    """Monitor `index` to its largest supported scale (up) or back to 1, the others at scale 1 side by side
    (org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig, method 1: temporary). Returns what it did."""
    dc, path = 'org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig'
    serial, monitors, _logical, _props = bus.call_sync(dc, path, dc, 'GetCurrentState', None, None,
                                                       Gio.DBusCallFlags.NONE, -1, None).unpack()
    layout, x, chosen = [], 0, 1.0
    for i, ((conn, _v, _p, _s), modes, _mprops) in enumerate(monitors):
        mode = next(m for m in modes if m[6].get('is-current'))
        scale = 1.0
        if i == index and up:
            scale = max(float(s) for s in mode[5])
            chosen = scale
        layout.append((x, 0, scale, 0, i == 0, [(conn, mode[0], {})]))
        x += round(mode[1] / scale)
    bus.call_sync(dc, path, dc, 'ApplyMonitorsConfig',
                  GLib.Variant('(uua(iiduba(ssa{sv}))a{sv})', (serial, 1, layout, {})), None,
                  Gio.DBusCallFlags.NONE, -1, None)
    return f'at scale {chosen:g}'


def helper_window(tag):
    wl = Wayland()
    Toplevel(wl, tag, title='other process')
    while True:
        wl.dispatch(0.1)


def helper_window_call(tag, method, *args):
    # an input-less window: it must not take the keyboard from the caller's A when it maps
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    bus.call_sync(BUS_NAME, PATH, IFACE, 'SetInitialState',
                  GLib.Variant('(sa{sv})', (tag, {'no_input': GLib.Variant('b', True)})),
                  None, Gio.DBusCallFlags.NONE, 5000, None)
    wl = Wayland()
    Toplevel(wl, tag, title='other process')
    end = time.time() + 1.5
    while time.time() < end:
        wl.dispatch(0.05)
    helper_call(method, *args)
    # keep the window (and its focus) up while the caller checks a refused Focus
    if method == 'Activate':
        end = time.time() + 5
        while time.time() < end:
            wl.dispatch(0.05)


def helper_listen(seconds):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    got = []
    bus.signal_subscribe(BUS_NAME, IFACE, None, PATH, None, Gio.DBusSignalFlags.NONE, lambda *a: got.append(a[4]))
    ctx = GLib.MainContext.default()
    end = time.time() + seconds
    while time.time() < end:
        ctx.iteration(False)
        time.sleep(0.01)
    print(len(got))


def helper_call(method, *args):
    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    params = None
    if method == 'MoveResize':
        params = GLib.Variant('(siiiiu)', (args[0], 0, 0, 100, 100, 0))
    elif method in ('Activate', 'Focus', 'RaiseIf'):
        params = GLib.Variant('(su)', (args[0], int(args[1])))
    elif method in ('SetNoFocus', 'SetShowDesktopHides'):
        params = GLib.Variant('(sb)', (args[0], args[1].lower() == 'true'))
    elif method == 'SetShortcutsInhibitGrant':
        params = GLib.Variant('(sb)', (args[0], args[1].lower() == 'true'))
    try:
        r = bus.call_sync(BUS_NAME, PATH, IFACE, method, params, None, Gio.DBusCallFlags.NONE, 5000, None)
        print(r.unpack() if r is not None else '()')
    except GLib.Error as e:
        print(Gio.DBusError.get_remote_error(e) or e.message)


if __name__ == '__main__':
    if len(sys.argv) > 1 and sys.argv[1] == '--window':
        helper_window(sys.argv[2])
    elif len(sys.argv) > 1 and sys.argv[1] == '--windowcall':
        helper_window_call(sys.argv[2], *sys.argv[3:])
    elif len(sys.argv) > 1 and sys.argv[1] == '--listen':
        helper_listen(float(sys.argv[2]))
    elif len(sys.argv) > 1 and sys.argv[1] == '--call':
        helper_call(*sys.argv[2:])
    else:
        sys.exit(main())
