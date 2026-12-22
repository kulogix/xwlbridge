#!/usr/bin/env python3
"""sync_probe.py: an X client with _NET_WM_SYNC_REQUEST counters, for run_frame_sync.sh.

  sync_probe.py TITLE MODE LOG DONE [options]

MODE is basic (one counter, as Qt), extended (two counters, the second one paces frames, as
GTK 3) or none (no counter). The SYNC requests are encoded by hand from the X server's SYNC
protocol (x11rb-protocol's sync.rs has the same layouts: an INT64 is its signed high word, then
its low word); the extension's opcode comes from query_extension('SYNC').

The 400x300 window (background None: an undrawn area stays as it was) paints its whole area a
size-derived colour after each ConfigureNotify, --draw-ms later. A _NET_WM_SYNC_REQUEST is
answered only as GTK 3 and Qt answer it: a ClientMessage of type WM_PROTOCOLS whose data[0] is
_NET_WM_SYNC_REQUEST; its wait value is written to the counter by the draw that follows the
next ConfigureNotify (EWMH: draw at the new size, then update the counter).

Options:
  --draw-ms MS        delay from a ConfigureNotify to its draw (default 0)
  --gtk-like          extended: every frame writes an odd value at its start and an even one at
                      its end (the answer's wait value when one is due), then waits for
                      _NET_WM_FRAME_DRAWN of that even value (at most 1 s) before the next frame,
                      as GTK 3's frame clock does once the WM supports _NET_WM_FRAME_DRAWN
  --counter-start V   the counter's value when it is made (default 0)
  --resize-inc WxH    set WM_NORMAL_HINTS' PResizeInc to W x H (whole cells, as Emacs's GTK 3
                      build; a drag step inside a cell asks for no X resize)
  --odd-at-map        write counter+1 (odd) before the first map
  --even-after MS     with --odd-at-map: write the next even value MS after the map
  --never-answer      never write the counter for a request
  --write-after MS    write the next even value MS after the first request (with --never-answer:
                      a counter update after the 1 s timeout re-enables requests)
  --frames N          N gtk-like frames, the first one --frames-at ms after the map (default 600)
  --frame-every MS    the next of those frames starts MS (+ a phase step of 7.3 ms modulo 16.7) after the previous
                      frame's even write, not at its FRAME_DRAWN: a timer-driven client (typing, a clock); it still
                      never starts while the frame clock waits for FRAME_DRAWN
  --reshow-at MS      unmap MS after the map, map again 400 ms later (the counter keeps its value)
  --maximize-after MS, --restore-after MS   _NET_WM_STATE requests (both maximised axes)
  --fullscreen-after MS, --unfullscreen-after MS   _NET_WM_STATE requests (_NET_WM_STATE_FULLSCREEN), MS after the map
  --run-ms MS         how long the window stays mapped at most (default 4000)
  --fill-rgb RRGGBB   paint the window this TrueColor pixel instead of black/white
  --dialog-at MS      MS after the map, another X client maps a 300x150 dialog TITLE-dlg
                      (WM_TRANSIENT_FOR the window, _NET_WM_WINDOW_TYPE_DIALOG, no counter) that
                      paints cc6633 at each Expose (v_frozendialog measurement)
  --dialog-modal      the dialog gets _NET_WM_STATE = [_NET_WM_STATE_MODAL] before its map (an
                      attached dialog on R and on B)
  --log-input         also log the window's ButtonPress/Release (press/release: button, root x y,
                      event x y), Enter/LeaveNotify (enter/leave: root x y, mode, detail),
                      FocusIn/Out (focus_in/focus_out: mode, detail) and KeyPress (key: keycode)
  --no-decor          _MOTIF_WM_HINTS without decorations (a client that draws its own frame, or none)
  --fullscreen, --maximized   _NET_WM_STATE_FULLSCREEN, or both maximised axes, before the map
  --size WxH          the window's size (default 400x300)
  --first-draw-ms MS  draw nothing before MS after the map (a client whose first frame is slow; v_frozenmap)
  --watch-root        also log what the window manager tells a client about the desktop: `active` (the root's
                      _NET_ACTIVE_WINDOW: "self", or the window id), `stacking` (this window's place from the top of
                      _NET_CLIENT_LIST_STACKING, and its length), `wm_state` (the window's _NET_WM_STATE atoms) and
                      `origin` (its position on the root window, at each ConfigureNotify)
  --menu-at MS        MS after the map, this client (the same connection: a popup's parent must be a window
                      of its own client) maps an override-redirect 173x97 menu (_NET_WM_WINDOW_TYPE_POPUP_MENU,
                      TITLE-menu) 30 px inside the window, which the bridge shows as an xdg_popup, paints
                      e8a317 at each Expose, destroys it --menu-hold ms (300) later and does it again
                      --menu-gap ms (601.4) after the previous map, --menu-count times (1) (v_popupframe).
                      The gap is no multiple of a 60 Hz refresh (16.67 ms; 600 ms would be 36 of them
                      exactly, and every map would land at one phase of the compositor's frame clock): the
                      maps walk through the whole refresh, 1.4 ms further each, 12 of them in all
  --ortop-at MS       the same with a 161x89 menu (TITLE-ortop) clear of the window, which the bridge shows as
                      an override-redirect toplevel (v_popupframe)

The script ends a run by creating DONE. LOG is JSON: title, mode, counters, mono_t0_us (this
process's CLOCK_MONOTONIC origin, in us, as GLib.get_monotonic_time() in gnome-shell) and
events: [ms, kind, ...] rows with kind map, unmap, configure (w, h), draw (w, h), counter
(value), request (data, the counter's value then), cm (type name, data) for any other
ClientMessage, frame_drawn (serial, t), frame_timings (serial, data[2] as int32, data[3],
data[4]), allow_commits (window, value) for _XWAYLAND_ALLOW_COMMITS on the window or its
parent (mutter's freeze of Xwayland commits) and, with --menu-at or --ortop-at, menu_map
(window id, x, y, w, h) and menu_draw. Needs python3-xlib. SPDX-License-Identifier: MIT
"""
import json
import os
import struct
import sys
import time

from Xlib import X, display, protocol
from Xlib.protocol import rq

title, mode, log, done = sys.argv[1:5]
opts = sys.argv[5:]


def opt(name, default=None):
    return opts[opts.index(name) + 1] if name in opts else default


def flag(name):
    return name in opts


draw_ms = float(opt('--draw-ms', 0))
gtk_like = flag('--gtk-like')
counter_start = int(opt('--counter-start', 0))
odd_at_map = flag('--odd-at-map')
even_after = opt('--even-after')
never_answer = flag('--never-answer')
write_after = opt('--write-after')
frames = int(opt('--frames', 0))
frames_at = float(opt('--frames-at', 600))
frame_every = opt('--frame-every')
next_frame_at = 0.0
reshow_at = opt('--reshow-at')
maximize_after = opt('--maximize-after')
restore_after = opt('--restore-after')
fullscreen_after = opt('--fullscreen-after')
unfullscreen_after = opt('--unfullscreen-after')
run_ms = float(opt('--run-ms', 4000))
resize_inc = opt('--resize-inc')
dialog_at = opt('--dialog-at')
menu_at = opt('--menu-at')
ortop_at = opt('--ortop-at')
menu_count = int(opt('--menu-count', 1))
menu_gap = float(opt('--menu-gap', 601.4))
menu_hold = float(opt('--menu-hold', 300))
fill_rgb = opt('--fill-rgb')
no_decor = flag('--no-decor')
size = tuple(int(v) for v in opt('--size', '400x300').lower().split('x'))
fullscreen = flag('--fullscreen')
first_draw_ms = float(opt('--first-draw-ms', 0))
watch_root = flag('--watch-root')
dialog_modal = flag('--dialog-modal')
log_input = flag('--log-input')


def int64(v):
    """An INT64 as SYNC encodes it: the signed high word, then the low word."""
    v &= (1 << 64) - 1
    hi, lo = v >> 32, v & 0xffffffff
    if hi >= 1 << 31:
        hi -= 1 << 32
    return hi, lo


class SyncInitialize(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(0), rq.RequestLength(),
                         rq.Card8('major'), rq.Card8('minor'), rq.Pad(2))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'),
                       rq.ReplyLength(), rq.Card8('major_version'), rq.Card8('minor_version'),
                       rq.Pad(22))


class SyncCreateCounter(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(2), rq.RequestLength(),
                         rq.Card32('id'), rq.Int32('value_hi'), rq.Card32('value_lo'))


class SyncSetCounter(rq.Request):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(3), rq.RequestLength(),
                         rq.Card32('counter'), rq.Int32('value_hi'), rq.Card32('value_lo'))


class SyncQueryCounter(rq.ReplyRequest):
    _request = rq.Struct(rq.Card8('opcode'), rq.Opcode(5), rq.RequestLength(),
                         rq.Card32('counter'))
    _reply = rq.Struct(rq.ReplyCode(), rq.Pad(1), rq.Card16('sequence_number'),
                       rq.ReplyLength(), rq.Int32('value_hi'), rq.Card32('value_lo'),
                       rq.Pad(16))


d = display.Display()
screen = d.screen()
root = screen.root
events = []
t0 = time.monotonic()


def ms():
    return round((time.monotonic() - t0) * 1000, 2)


def note(*row):
    events.append([ms(), *row])


atom = d.intern_atom
WM_PROTOCOLS = atom('WM_PROTOCOLS')
SYNC_REQ = atom('_NET_WM_SYNC_REQUEST')
SYNC_COUNTER = atom('_NET_WM_SYNC_REQUEST_COUNTER')
FRAME_DRAWN = atom('_NET_WM_FRAME_DRAWN')
FRAME_TIMINGS = atom('_NET_WM_FRAME_TIMINGS')
ALLOW = atom('_XWAYLAND_ALLOW_COMMITS')
STATE = atom('_NET_WM_STATE')
VERT = atom('_NET_WM_STATE_MAXIMIZED_VERT')
HORZ = atom('_NET_WM_STATE_MAXIMIZED_HORZ')
FULL = atom('_NET_WM_STATE_FULLSCREEN')

w = root.create_window(100, 100, size[0], size[1], 0, screen.root_depth, X.InputOutput, X.CopyFromParent,
                       background_pixmap=0,
                       event_mask=X.StructureNotifyMask | X.ExposureMask | X.PropertyChangeMask)
if log_input:  # v_frozendialog review: pointer and focus events of the parent
    w.change_attributes(event_mask=X.StructureNotifyMask | X.ExposureMask | X.PropertyChangeMask |
                        X.ButtonPressMask | X.ButtonReleaseMask | X.EnterWindowMask | X.LeaveWindowMask |
                        X.FocusChangeMask | X.KeyPressMask)
w.set_wm_name(title)
w.change_property(atom('_NET_WM_NAME'), atom('UTF8_STRING'), 8, title.encode())
w.set_wm_class(title, title)
if resize_inc:
    inc_w, inc_h = (int(v) for v in resize_inc.lower().split('x'))
    hints = [0] * 18
    hints[0] = 1 << 6  # PResizeInc
    hints[9], hints[10] = inc_w, inc_h
    w.change_property(atom('WM_NORMAL_HINTS'), atom('WM_SIZE_HINTS'), 32, hints)
if no_decor:
    w.change_property(atom('_MOTIF_WM_HINTS'), atom('_MOTIF_WM_HINTS'), 32, [2, 0, 0, 0, 0])  # MWM_HINTS_DECORATIONS
if fullscreen or flag('--maximized'):
    w.change_property(STATE, atom('ATOM'), 32, [FULL] if fullscreen else [VERT, HORZ])
w.change_property(WM_PROTOCOLS, atom('ATOM'), 32,
                  [atom('WM_DELETE_WINDOW')] + ([SYNC_REQ] if mode != 'none' else []))

counters = []
opcode = None
value = counter_start
if mode != 'none':
    ext = d.query_extension('SYNC')
    if ext is None or not ext.present:
        sys.exit('sync_probe: the X server has no SYNC extension')
    opcode = ext.major_opcode
    SyncInitialize(display=d.display, opcode=opcode, major=3, minor=1)  # (waits for its reply)
    counters = [d.display.allocate_resource_id() for _ in range(2 if mode == 'extended' else 1)]
    for c in counters:
        hi, lo = int64(counter_start)
        SyncCreateCounter(display=d.display, opcode=opcode, id=c, value_hi=hi, value_lo=lo)
    w.change_property(SYNC_COUNTER, atom('CARDINAL'), 32, counters)


def query():
    if mode == 'none':
        return None
    r = SyncQueryCounter(display=d.display, opcode=opcode, counter=counters[-1])
    return ((r.value_hi & 0xffffffff) << 32) | r.value_lo


def write(v):
    global value
    if mode == 'none':
        return
    value = v
    hi, lo = int64(v)
    SyncSetCounter(display=d.display, opcode=opcode, counter=counters[-1], value_hi=hi, value_lo=lo)
    d.flush()
    note('counter', v)
    if v % 2 == 0 and odd_at_map:
        print('ready', flush=True)


gcs = [w.create_gc(foreground=screen.black_pixel), w.create_gc(foreground=screen.white_pixel)]

if fill_rgb:
    gcs = [w.create_gc(foreground=int(fill_rgb, 16))] * 2


def paint():
    w.fill_rectangle(gcs[(size[0] * 7 + size[1] * 13) & 1], 0, 0, size[0], size[1])
    d.flush()
    note('draw', *size)
    if not odd_at_map:
        print('ready', flush=True)


if odd_at_map:
    write(value + 1)

pending_wait = None    # a request's wait value, until the next ConfigureNotify
configure_wait = None  # the wait value the draw after that ConfigureNotify answers
draw_at = None
waiting_drawn = None   # gtk-like: the even value whose FRAME_DRAWN the frame clock waits for
waiting_since = None
frames_left = frames
watched = {w.id}
first_request_at = None
write_after_done = False
even_done = False
mapped_at = None
reshow_state = 0


def frame():
    """One frame: gtk-like (odd, draw, even, wait for FRAME_DRAWN), else draw then answer."""
    global configure_wait, waiting_drawn, waiting_since
    if gtk_like and mode == 'extended':
        write(value + 1 if value % 2 == 0 else value + 2)
        paint()
        v = value + 1
        if configure_wait is not None and not never_answer:
            v = max(v, configure_wait + (configure_wait & 1))
        configure_wait = None
        write(v)
        waiting_drawn = v
        waiting_since = time.monotonic()
    else:
        paint()
        if configure_wait is not None and not never_answer:
            write(configure_wait)
        configure_wait = None


def map_window():
    global mapped_at
    w.map()
    d.flush()
    mapped_at = time.monotonic()
    note('map')
    print('mapped', flush=True)


def ask_fullscreen(on):
    """The client's own request to be, or to be no more, fullscreen (gtk_window_fullscreen after the map)."""
    root.send_event(protocol.event.ClientMessage(window=w, client_type=STATE, data=(32, [int(on), FULL, 0, 1, 0])),
                    event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
    d.flush()
    note('ask', 'fullscreen' if on else 'unfullscreen')


def watch_allow(win):
    """Log _XWAYLAND_ALLOW_COMMITS of win now (mutter sets it on the frame or the client window)."""
    try:
        p = win.get_full_property(ALLOW, X.AnyPropertyType)
        note('allow_commits', win.id, None if p is None else list(p.value))
    except Exception:  # the parent went away
        pass


ACTIVE = atom('_NET_ACTIVE_WINDOW')
STACKING = atom('_NET_CLIENT_LIST_STACKING')
root_seen = {}


def note_new(kind, *v):
    """note(kind, *v) when v is not what was noted for kind last."""
    if root_seen.get(kind) != v:
        root_seen[kind] = v
        note(kind, *v)


def read_root(a):
    if a == ACTIVE:
        p = root.get_full_property(ACTIVE, X.AnyPropertyType)
        v = p.value[0] if p is not None and len(p.value) else 0
        note_new('active', 'self' if v == w.id else int(v))
    elif a == STACKING:
        p = root.get_full_property(STACKING, X.AnyPropertyType)
        ids = list(p.value) if p is not None else []
        note_new('stacking', len(ids) - 1 - ids.index(w.id) if w.id in ids else None, len(ids))


if watch_root:
    root.change_attributes(event_mask=X.PropertyChangeMask)
    read_root(ACTIVE)
dlg_d = dlg = dlg_gc = None


def map_dialog():
    global dlg_d, dlg, dlg_gc
    dlg_d = display.Display()
    ds = dlg_d.screen()
    dlg = ds.root.create_window(0, 0, 300, 150, 0, ds.root_depth, X.InputOutput, X.CopyFromParent,
                                background_pixmap=0, event_mask=X.StructureNotifyMask | X.ExposureMask)
    name = title + '-dlg'
    dlg.set_wm_name(name)
    dlg.change_property(dlg_d.intern_atom('_NET_WM_NAME'), dlg_d.intern_atom('UTF8_STRING'), 8, name.encode())
    dlg.set_wm_class(name, name)
    dlg.change_property(dlg_d.intern_atom('WM_TRANSIENT_FOR'), dlg_d.intern_atom('WINDOW'), 32, [w.id])
    dlg.change_property(dlg_d.intern_atom('_NET_WM_WINDOW_TYPE'), dlg_d.intern_atom('ATOM'), 32,
                        [dlg_d.intern_atom('_NET_WM_WINDOW_TYPE_DIALOG')])
    if dialog_modal:
        dlg.change_property(dlg_d.intern_atom('_NET_WM_STATE'), dlg_d.intern_atom('ATOM'), 32,
                            [dlg_d.intern_atom('_NET_WM_STATE_MODAL')])
    dlg_gc = dlg.create_gc(foreground=0xcc6633)
    dlg.map()
    dlg_d.flush()
    note('dlg_map', dlg.id)


def dialog_events():
    while dlg_d.pending_events():
        e = dlg_d.next_event()
        if e.type == X.Expose and e.count == 0:
            dlg.fill_rectangle(dlg_gc, 0, 0, 300, 150)
            dlg_d.flush()
            note('dlg_draw')
        elif e.type == X.ConfigureNotify:
            note('dlg_configure', e.x, e.y, e.width, e.height)
        elif e.type == X.MapNotify:
            note('dlg_mapnotify')


menu_kind = 'menu' if menu_at is not None else 'ortop' if ortop_at is not None else None
menu_win = menu_gc = menu_hide_at = None
menu_n = 0
menu_size = (173, 97) if menu_kind == 'menu' else (161, 89)


def map_menu():
    """An override-redirect menu of this client: inside the window (a popup of it on the bridge) or clear of it
    (an override-redirect toplevel there)."""
    global menu_win, menu_gc, menu_hide_at
    o = root.translate_coords(w, 0, 0)
    x, y = (o.x + 30, o.y + 30) if menu_kind == 'menu' else (o.x + 400 + 80, o.y)
    menu_win = root.create_window(x, y, menu_size[0], menu_size[1], 0, screen.root_depth, X.InputOutput,
                                  X.CopyFromParent, background_pixmap=0, override_redirect=1,
                                  event_mask=X.StructureNotifyMask | X.ExposureMask)
    name = title + '-' + menu_kind
    menu_win.set_wm_name(name)
    menu_win.change_property(atom('_NET_WM_NAME'), atom('UTF8_STRING'), 8, name.encode())
    menu_win.set_wm_class(name, name)
    menu_win.change_property(atom('_NET_WM_WINDOW_TYPE'), atom('ATOM'), 32, [atom('_NET_WM_WINDOW_TYPE_POPUP_MENU')])
    menu_gc = menu_win.create_gc(foreground=0xe8a317)
    d.flush()
    note('menu_map', menu_win.id, x, y, *menu_size)
    menu_win.map()
    d.flush()
    menu_hide_at = time.monotonic() + menu_hold / 1000


map_window()
watch_allow(w)
while time.monotonic() - t0 < run_ms / 1000 and not os.path.exists(done):
    now = time.monotonic()
    since_map = (now - mapped_at) * 1000
    if even_after is not None and not even_done and since_map >= float(even_after):
        even_done = True
        write(value + 1 if value % 2 else value + 2)
    if dialog_at is not None and dlg is None and since_map >= float(dialog_at):
        map_dialog()
    if dlg_d is not None:
        dialog_events()
    if menu_kind and menu_win is None and menu_n < menu_count \
            and since_map >= float(menu_at if menu_at is not None else ortop_at) + menu_n * menu_gap:
        map_menu()
    elif menu_win is not None and time.monotonic() >= menu_hide_at:
        menu_win.destroy()
        d.flush()
        menu_win = None
        menu_n += 1
    if write_after is not None and not write_after_done and first_request_at is not None \
            and (now - first_request_at) * 1000 >= float(write_after):
        write_after_done = True
        write(value + 1 if value % 2 else value + 2)
    if maximize_after is not None and since_map >= float(maximize_after):
        maximize_after = None
        root.send_event(protocol.event.ClientMessage(window=w, client_type=STATE,
                                                     data=(32, [1, VERT, HORZ, 1, 0])),
                        event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        d.flush()
        note('ask', 'maximize')
    if restore_after is not None and since_map >= float(restore_after):
        restore_after = None
        root.send_event(protocol.event.ClientMessage(window=w, client_type=STATE,
                                                     data=(32, [0, VERT, HORZ, 1, 0])),
                        event_mask=X.SubstructureRedirectMask | X.SubstructureNotifyMask)
        d.flush()
        note('ask', 'restore')
    if fullscreen_after is not None and since_map >= float(fullscreen_after):
        fullscreen_after = None
        ask_fullscreen(True)
    if unfullscreen_after is not None and since_map >= float(unfullscreen_after):
        unfullscreen_after = None
        ask_fullscreen(False)
    if reshow_at is not None and reshow_state == 0 and since_map >= float(reshow_at):
        reshow_state = 1
        w.unmap()
        d.flush()
        note('unmap')
        reshow_until = now + 0.4
    if reshow_state == 1 and now >= reshow_until:
        reshow_state = 2
        map_window()
    if waiting_drawn is not None and now - waiting_since >= 1.0:
        note('frame_drawn_late', waiting_drawn)
        waiting_drawn = None
    if draw_at is not None and now >= draw_at and waiting_drawn is None and since_map >= first_draw_ms:
        draw_at = None
        frame()
    elif frames_left > 0 and since_map >= frames_at and waiting_drawn is None and draw_at is None \
            and now >= next_frame_at:
        frames_left -= 1
        frame()
        if frame_every is not None:
            next_frame_at = time.monotonic() + (float(frame_every) + (frames_left * 7.3) % 16.7) / 1000
    while d.pending_events():
        e = d.next_event()
        if e.type == X.ClientMessage:
            fmt, data = e.data
            data = list(data)
            if e.client_type == WM_PROTOCOLS and data[0] == SYNC_REQ:
                note('request', data, query())
                if first_request_at is None:
                    first_request_at = time.monotonic()
                pending_wait = data[2] | (data[3] << 32)
            elif e.client_type == FRAME_DRAWN:
                serial = data[0] | (data[1] << 32)
                note('frame_drawn', serial, data[2] | (data[3] << 32))
                if waiting_drawn is not None and serial >= waiting_drawn:
                    waiting_drawn = None
            elif e.client_type == FRAME_TIMINGS:
                d2 = struct.unpack('<i', struct.pack('<I', data[2] & 0xffffffff))[0]
                note('frame_timings', data[0] | (data[1] << 32), d2, data[3], data[4])
            else:
                note('cm', d.get_atom_name(e.client_type), data)
        elif e.type in (X.ButtonPress, X.ButtonRelease):
            note('press' if e.type == X.ButtonPress else 'release', e.detail, e.root_x, e.root_y, e.event_x, e.event_y)
        elif e.type in (X.EnterNotify, X.LeaveNotify):
            note('enter' if e.type == X.EnterNotify else 'leave', e.root_x, e.root_y, e.mode, e.detail)
        elif e.type in (X.FocusIn, X.FocusOut):
            note('focus_in' if e.type == X.FocusIn else 'focus_out', e.mode, e.detail)
        elif e.type == X.KeyPress:
            note('key', e.detail)
        elif e.type == X.ConfigureNotify and e.window.id == w.id:
            if (e.width, e.height) != size:
                size = (e.width, e.height)
            note('configure', e.width, e.height)
            if watch_root:
                o = root.translate_coords(w, 0, 0)
                note_new('origin', o.x, o.y)
            if pending_wait is not None:
                configure_wait, pending_wait = pending_wait, None
            draw_at = time.monotonic() + draw_ms / 1000
        elif e.type == X.ReparentNotify and e.window.id == w.id:
            parent = e.parent
            if parent.id != root.id and parent.id not in watched:
                watched.add(parent.id)
                parent.change_attributes(event_mask=X.PropertyChangeMask)
                watch_allow(parent)
        elif e.type == X.PropertyNotify and e.atom == ALLOW:
            watch_allow(e.window)
        elif watch_root and e.type == X.PropertyNotify and e.window.id == root.id and e.atom in (ACTIVE, STACKING):
            read_root(e.atom)
        elif watch_root and e.type == X.PropertyNotify and e.window.id == w.id and e.atom == STATE:
            p = w.get_full_property(STATE, X.AnyPropertyType)
            note_new('wm_state', [d.get_atom_name(a) for a in p.value] if p is not None else None)
        elif menu_win is not None and e.type == X.Expose and e.window.id == menu_win.id:
            if e.count == 0:
                menu_win.fill_rectangle(menu_gc, 0, 0, *menu_size)
                d.flush()
                note('menu_draw')
        elif e.type == X.Expose and e.count == 0 and draw_at is None:
            draw_at = time.monotonic() + draw_ms / 1000
    time.sleep(0.0005)

with open(log + '.tmp', 'w') as f:
    json.dump({'title': title, 'mode': mode, 'counters': counters, 'opts': opts,
               'mono_t0_us': int(t0 * 1e6), 'events': events}, f)
os.replace(log + '.tmp', log)
if dlg is not None:
    dlg.destroy()
    dlg_d.flush()
w.destroy()
d.flush()
