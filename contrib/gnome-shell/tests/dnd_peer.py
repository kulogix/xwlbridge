#!/usr/bin/env python3
"""dnd_peer.py: one end of a drag-and-drop scenario for run_dnd_actions.sh.

  dnd_peer.py x-source  --out FILE [--actions all|copy]
  dnd_peer.py x-target  --out FILE
  dnd_peer.py wl-target --out FILE --prefer copy|move
  dnd_peer.py wl-source --out FILE
  dnd_peer.py g4-window --out FILE --title TITLE [--behind PID]
  dnd_peer.py x-own-window --out FILE

Each signal that decides a row is one JSON line in FILE (and on stdout), with
`t`, the CLOCK_MONOTONIC time (`time.monotonic()`, the clock ct_input.py's
marks use):

- x-source (GTK3, GDK_BACKEND=x11; copy, move and ask, or copy only):
  drag-begin; drag-end with the selected action and whether drag-data-delete
  came; drag-failed with its GtkDragResult; drag-data-delete; focus (in or
  out, from Gdk.EventFocus.in_) from the start.
- x-target (GTK3, Gtk.DestDefaults.ALL: GTK answers the motion with the
  suggested action, gets the data and finishes with del = move itself):
  drag-motion with the suggested action and the X modifier state; drag-leave;
  drag-drop with the modifier state; received with the text, the selected
  action and the modifier state.  The modifier state is read twice: `mods`,
  GTK's Gdk.Keymap.get_modifier_state(), and `qp`, the X server's state now
  (XIQueryPointer through get_device_position, as a Qt target reads it with
  xcb_query_pointer).  DND_DIAG=MASTER also lists the keys down on that
  keyboard master's slaves at each motion.
- wl-target (GTK4 DropTarget, string; motion prefers the action of
  --prefer): drag-enter/drag-motion with the drop's actions; drop with the
  value and the drop's actions (on Wayland the compositor's chosen action);
  drag-leave.
- wl-source (GTK4 DragSource, copy, move and ask): drag-begin; drag-end with
  the drag's selected action and delete_data; drag-cancel with the reason.
- g4-window (GTK4 on the display that GDK_BACKEND says): an entry, a row that
  is dragged with itself as the icon and the pointer inside it, a label that
  takes texts, and a text with the word `bravo`.  ready has `parts`: the middle
  of each (entry, row, label, word) from the window's corner, and the window's
  size.  selected: the word is; over: a drag moves over the entry or the label;
  got: a text was dropped there; pressed: the window heard a button.
  SIGUSR1 empties the entry and takes the selection away: reset.  --behind:
  process PID (the bridge) is stopped from the start of the row's drag until
  its icon is up on the X server, as a bridge that is some milliseconds
  behind: behind.
- x-own-window (python3-xlib): a drop target that asks for the data with its
  own top-level window, already while the drag is over it, as Chrome does
  (GTK and Qt ask with a hidden window): over, with the text; left; got, with
  the text of a drop.  After left and after got it takes another title
  (`dnd-x-own left`, `dnd-x-own dropped`) and another smallest size (MIN):
  said.

Action and modifier names come from the toolkit's own Gdk.DragAction and
Gdk.ModifierType flags (introspected: GTK3 has DEFAULT 1, COPY 2, MOVE 4,
LINK 8, PRIVATE 16, ASK 32; GTK4 COPY 1, MOVE 2, LINK 4, ASK 8).  Every API
name here was checked by introspection in the test container (the
run_dnd_actions.sh header says how).  SPDX-License-Identifier: MIT
"""
import json
import os
import subprocess
import sys
import time

ARGS = sys.argv[1:]
ROLE = ARGS[0] if ARGS else ''


def opt(name, default=None):
    if name in ARGS:
        return ARGS[ARGS.index(name) + 1]
    return default


OUT = opt('--out')
PREFER = opt('--prefer', 'copy')
ACTIONS = opt('--actions', 'all')
LOG = open(OUT, 'a', encoding='utf-8') if OUT else None


def log(**kw):
    kw['t'] = round(time.monotonic(), 3)
    line = json.dumps(kw, sort_keys=True)
    print(line, flush=True)
    if LOG:
        LOG.write(line + '\n')
        LOG.flush()


def flag_names(flags, value, only=None):
    """The single-bit members of the GFlags class `flags` set in `value`,
    lower-case, joined with '|' ('none' for none); `only`: the member names
    to look at."""
    v = int(value)
    members = []
    for name in dir(flags):
        if not name.isupper() or (only and name not in only):
            continue
        bit = int(getattr(flags, name))
        if bit and bit & (bit - 1) == 0 and (bit, name) not in members:
            members.append((bit, name))
    names = [name.lower() for bit, name in sorted(members) if v & bit]
    return '|'.join(names) or 'none'


MODS = ('SHIFT_MASK', 'CONTROL_MASK', 'MOD1_MASK')


def ready_once(peer):
    """A map handler that logs `ready` once, from the main loop's next idle
    (the window is mapped and shown by then)."""
    from gi.repository import GLib
    done = {'v': False}

    def ready():
        log(peer=peer, event='ready')
        return False

    def handler(*_):
        if not done['v']:
            done['v'] = True
            GLib.idle_add(ready)
        return False
    return handler


def x_source():
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    from gi.repository import Gtk, Gdk, GLib

    name = lambda a: flag_names(Gdk.DragAction, a)
    win = Gtk.Window(title='dnd-x-source')
    win.set_default_size(240, 180)
    label = Gtk.Label(label='drag me')
    label.set_size_request(200, 140)
    box = Gtk.EventBox()
    box.add(label)
    actions = Gdk.DragAction.COPY
    if ACTIONS == 'all':
        actions |= Gdk.DragAction.MOVE | Gdk.DragAction.ASK
    box.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, [], actions)
    box.drag_source_add_text_targets()
    win.add(box)
    deleted = {'v': False}

    def data_get(widget, ctx, selection, info, time_):
        selection.set_text('x-source text', -1)

    def drag_begin(widget, ctx):
        deleted['v'] = False
        log(peer='x-source', event='drag-begin', actions=name(ctx.get_actions()))

    def drag_data_delete(widget, ctx):
        deleted['v'] = True
        log(peer='x-source', event='drag-data-delete')

    def drag_end(widget, ctx):
        log(peer='x-source', event='drag-end', action=name(ctx.get_selected_action()),
            delete=deleted['v'])

    def drag_failed(widget, ctx, result):
        log(peer='x-source', event='drag-failed', result=Gtk.DragResult(result).value_nick)
        return False

    def focus(widget, event):
        log(peer='x-source', event='focus', in_=bool(event.in_))
        return False

    def pressed(widget, event):
        log(peer='x-source', event='press', button=int(event.button))
        return False

    box.connect('button-press-event', pressed)
    box.connect('drag-data-get', data_get)
    box.connect('drag-begin', drag_begin)
    box.connect('drag-data-delete', drag_data_delete)
    box.connect('drag-end', drag_end)
    box.connect('drag-failed', drag_failed)
    win.connect('focus-in-event', focus)
    win.connect('focus-out-event', focus)
    win.connect('destroy', Gtk.main_quit)
    win.connect('map-event', ready_once('x-source'))
    win.show_all()
    Gtk.main()


def x_target():
    import gi
    gi.require_version('Gtk', '3.0')
    gi.require_version('Gdk', '3.0')
    from gi.repository import Gtk, Gdk, GLib

    name = lambda a: flag_names(Gdk.DragAction, a)
    win = Gtk.Window(title='dnd-x-target')
    win.set_default_size(240, 180)
    label = Gtk.Label(label='drop here')
    label.set_size_request(200, 140)
    box = Gtk.EventBox()
    box.add(label)
    win.add(box)
    # DestDefaults.ALL: GTK answers each motion with the suggested action,
    # gets the data at the drop and finishes it (del = a move) itself
    box.drag_dest_set(Gtk.DestDefaults.ALL, [], Gdk.DragAction.COPY |
                      Gdk.DragAction.MOVE | Gdk.DragAction.ASK)
    box.drag_dest_add_text_targets()

    def mods():
        # GTK's view of the modifier state
        keymap = Gdk.Keymap.get_for_display(win.get_display())
        return flag_names(Gdk.ModifierType, keymap.get_modifier_state(), MODS)

    def qp():
        # the X server's modifier state now (XIQueryPointer on the client's pointer, whose paired
        # keyboard is the one that types into it), as a Qt target reads it (xcb_query_pointer)
        pointer = win.get_display().get_default_seat().get_pointer()
        mask = win.get_window().get_device_position(pointer)[3]
        return flag_names(Gdk.ModifierType, mask, MODS)

    def keys_down():
        # DND_DIAG=MASTER: the keys down on every slave of keyboard master MASTER (xinput by id;
        # xinput cannot address a master), the X server's own key state
        master = os.environ.get('DND_DIAG')
        if not master:
            return None
        from Xlib import display as xdisplay
        from Xlib.ext import xinput
        d = xdisplay.Display()
        devs = d.xinput_query_device(xinput.AllDevices).devices
        m = [x.deviceid for x in devs if x.name == master]
        down = []
        for x in devs:
            if m and x.attachment == m[0] and x.use == xinput.SlaveKeyboard:
                out = subprocess.run(['xinput', 'query-state', str(x.deviceid)], capture_output=True,
                                     text=True, timeout=5).stdout
                down += [f'{x.name}:{l.strip()}' for l in out.splitlines() if l.strip().endswith('=down')]
        d.close()
        return down if m else 'no-master'

    def motion(widget, ctx, x, y, time_):
        log(peer='x-target', event='drag-motion', suggested=name(ctx.get_suggested_action()),
            mods=mods(), qp=qp(), keys=keys_down())
        return False

    def leave(widget, ctx, time_):
        log(peer='x-target', event='drag-leave')

    def drop(widget, ctx, x, y, time_):
        log(peer='x-target', event='drag-drop', suggested=name(ctx.get_suggested_action()),
            mods=mods(), qp=qp())
        return False

    def data_received(widget, ctx, x, y, data, info, time_):
        text = data.get_text() if data else None
        log(peer='x-target', event='received', text=text,
            action=name(ctx.get_selected_action()), mods=mods(), qp=qp())

    box.connect('drag-motion', motion)
    box.connect('drag-leave', leave)
    box.connect('drag-drop', drop)
    box.connect('drag-data-received', data_received)
    win.connect('destroy', Gtk.main_quit)
    win.connect('map-event', ready_once('x-target'))
    win.show_all()
    Gtk.main()


def wl_target():
    import gi
    gi.require_version('Gtk', '4.0')
    gi.require_version('Gdk', '4.0')
    from gi.repository import Gtk, Gdk, GObject, GLib

    name = lambda a: flag_names(Gdk.DragAction, a)
    prefer = {'copy': Gdk.DragAction.COPY, 'move': Gdk.DragAction.MOVE}[PREFER]
    app = Gtk.Application(application_id='test.dnd.target')

    def activate(app):
        win = Gtk.ApplicationWindow(application=app, title='dnd-wl-target')
        win.set_default_size(240, 180)
        area = Gtk.DrawingArea()
        area.set_content_width(240)
        area.set_content_height(180)
        target = Gtk.DropTarget.new(GObject.TYPE_STRING, Gdk.DragAction.COPY |
                                    Gdk.DragAction.MOVE | Gdk.DragAction.ASK)

        def drop_actions():
            d = target.get_current_drop()
            return name(d.get_actions()) if d else 'none'

        def enter(t, x, y):
            log(peer='wl-target', event='drag-enter', prefer=PREFER, actions=drop_actions())
            return prefer

        def motion(t, x, y):
            log(peer='wl-target', event='drag-motion', prefer=PREFER, actions=drop_actions())
            return prefer

        def dropped(t, value, x, y):
            log(peer='wl-target', event='drop', text=value, prefer=PREFER, actions=drop_actions())
            return True

        def leave(t):
            log(peer='wl-target', event='drag-leave')

        target.connect('enter', enter)
        target.connect('motion', motion)
        target.connect('drop', dropped)
        target.connect('leave', leave)
        area.add_controller(target)
        win.set_child(area)
        win.connect('close-request', lambda w: app.quit())
        win.connect('map', ready_once('wl-target'))
        win.present()

    app.connect('activate', activate)
    app.run([])


def wl_source():
    import gi
    gi.require_version('Gtk', '4.0')
    gi.require_version('Gdk', '4.0')
    from gi.repository import Gtk, Gdk, GLib

    name = lambda a: flag_names(Gdk.DragAction, a)
    app = Gtk.Application(application_id='test.dnd.source')

    def activate(app):
        win = Gtk.ApplicationWindow(application=app, title='dnd-wl-source')
        win.set_default_size(240, 180)
        area = Gtk.DrawingArea()
        area.set_content_width(240)
        area.set_content_height(180)
        src = Gtk.DragSource.new()
        src.set_actions(Gdk.DragAction.COPY | Gdk.DragAction.MOVE | Gdk.DragAction.ASK)

        def prepare(source, x, y):
            return Gdk.ContentProvider.new_for_value('wl-source text')

        def drag_begin(source, drag):
            log(peer='wl-source', event='drag-begin', actions=name(drag.get_actions()))

        def drag_end(source, drag, delete_data):
            log(peer='wl-source', event='drag-end', action=name(drag.get_selected_action()),
                delete=bool(delete_data))

        def drag_cancel(source, drag, reason):
            log(peer='wl-source', event='drag-cancel', reason=Gdk.DragCancelReason(reason).value_nick)
            return False

        src.connect('prepare', prepare)
        src.connect('drag-begin', drag_begin)
        src.connect('drag-end', drag_end)
        src.connect('drag-cancel', drag_cancel)
        area.add_controller(src)
        win.set_child(area)
        win.connect('close-request', lambda w: app.quit())
        win.connect('map', ready_once('wl-source'))
        win.present()

    app.connect('activate', activate)
    app.run([])


def g4_window():
    import signal
    import gi
    gi.require_version('Gtk', '4.0')
    gi.require_version('Gdk', '4.0')
    from gi.repository import Gtk, Gdk, GLib, GObject, Graphene

    title = opt('--title')
    win = Gtk.Window(title=title, default_width=340, default_height=300)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    entry = Gtk.Entry()
    row = Gtk.Label(label='a row that can be dragged', height_request=40)
    label = Gtk.Label(label='texts can be dropped here', height_request=40)
    view = Gtk.TextView(editable=False, monospace=True, vexpand=True)
    text = view.get_buffer()
    text.set_text('\n'.join(['alpha bravo charlie'] * 4))
    for part in (entry, row, label, view):
        box.append(part)
    win.set_child(box)
    grabbed = {'at': (0, 0)}
    source = Gtk.DragSource(actions=Gdk.DragAction.COPY)

    behind = int(opt('--behind', 0))

    def prepare(source, x, y):
        grabbed['at'] = (int(x), int(y))
        if behind:
            os.kill(behind, signal.SIGSTOP)
        return Gdk.ContentProvider.new_for_value('bravo')

    def go_on(*_):
        # (the X server has the icon's map when it answers)
        Gdk.Display.get_default().sync()
        os.kill(behind, signal.SIGCONT)
        log(peer=title, event='behind')

    def begin(source, drag):
        source.set_icon(Gtk.WidgetPaintable.new(row), *grabbed['at'])
        if behind:
            icon = Gtk.DragIcon.get_for_drag(drag)
            if icon.get_mapped():
                go_on()
            else:
                icon.connect_after('map', go_on)

    source.connect('prepare', prepare)
    source.connect('drag-begin', begin)
    row.add_controller(source)
    target = Gtk.DropTarget.new(GObject.TYPE_STRING, Gdk.DragAction.COPY)
    target.connect('drop', lambda t, value, x, y:
                   log(peer=title, event='got', part='label', text=value) or True)
    label.add_controller(target)
    for part, widget in (('entry', entry), ('label', label)):
        over = Gtk.DropControllerMotion()
        over.connect('motion', lambda c, x, y, part=part: log(peer=title, event='over', part=part))
        widget.add_controller(over)
    press = Gtk.GestureClick(button=0, propagation_phase=Gtk.PropagationPhase.CAPTURE)
    press.connect('pressed', lambda *_: log(peer=title, event='pressed'))
    win.add_controller(press)

    def changed(entry):
        if entry.get_text():
            log(peer=title, event='got', part='entry', text=entry.get_text())

    entry.connect('changed', changed)

    def word():
        start = text.get_iter_at_line_offset(2, 6)[1]
        end = start.copy()
        end.forward_chars(5)
        return start, end

    marked = {'word': False}

    def selection(*_):
        bounds = text.get_selection_bounds()
        now = bool(bounds) and text.get_text(*bounds, False) == 'bravo'
        if now and not marked['word']:
            log(peer=title, event='selected')
        marked['word'] = now

    text.connect('mark-set', selection)

    def reset(*_):
        entry.set_text('')
        text.place_cursor(text.get_start_iter())
        marked['word'] = False
        log(peer=title, event='reset')
        return True

    def at(widget, x, y):
        point = widget.compute_point(win, Graphene.Point().init(x, y))[1]
        return [round(point.x), round(point.y)]

    def ready():
        if win.get_width() < 2 or view.get_height() < 40:
            return True
        parts = {name: at(w, w.get_width() / 2, w.get_height() / 2)
                 for name, w in (('entry', entry), ('row', row), ('label', label))}
        start, end = (view.get_iter_location(i) for i in word())
        x, y = view.buffer_to_window_coords(
            Gtk.TextWindowType.WIDGET, (start.x + end.x) // 2, start.y + start.height // 2)
        parts['word'] = at(view, x, y)
        log(peer=title, event='ready', parts=parts, size=[win.get_width(), win.get_height()])
        return False

    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, reset)
    loop = GLib.MainLoop()
    win.connect('close-request', lambda *_: loop.quit())
    win.connect('map', lambda *_: GLib.timeout_add(30, ready))
    win.present()
    loop.run()


def x_own_window():
    from Xlib import X, Xatom, Xutil, display
    from Xlib.protocol import event

    MIN = {'left': (380, 280), 'dropped': (420, 320)}
    d = display.Display()
    screen = d.screen()
    atom = d.intern_atom
    win = screen.root.create_window(0, 0, 340, 240, 0, screen.root_depth, X.InputOutput, X.CopyFromParent,
                                    background_pixel=screen.white_pixel,
                                    event_mask=X.StructureNotifyMask | X.PropertyChangeMask)
    win.change_property(atom('XdndAware'), Xatom.ATOM, 32, [5])
    win.set_wm_class('dnd-x-own', 'dnd-x-own')

    def say(title, size):
        win.change_property(atom('_NET_WM_NAME'), atom('UTF8_STRING'), 8, title.encode())
        win.set_wm_normal_hints(flags=Xutil.PMinSize, min_width=size[0], min_height=size[1])
        d.sync()

    def tell(source, name, *data):
        data = [win.id, *data] + [0] * (4 - len(data))
        d.create_resource_object('window', source).send_event(
            event.ClientMessage(window=source, client_type=atom(name), data=(32, data)))
        d.flush()

    say('dnd-x-own', (100, 100))
    win.map()
    text, asked, source = None, None, None
    wanted = [atom('text/plain;charset=utf-8'), atom('UTF8_STRING')]
    copy = atom('XdndActionCopy')

    def ask(why, when):
        win.convert_selection(atom('XdndSelection'), text, atom('DND_PEER'), when)
        d.flush()
        return why

    while True:
        e = d.next_event()
        if e.type == X.MapNotify:
            log(peer='x-own', event='ready')
        elif e.type == X.ClientMessage and e.client_type == atom('XdndEnter'):
            source, asked = e.data[1][0], None
            types = list(e.data[1][2:])
            if e.data[1][1] & 1:
                p = d.create_resource_object('window', source).get_full_property(atom('XdndTypeList'), Xatom.ATOM)
                types = list(p.value) if p else []
            text = next((t for t in wanted if t in types), None)
        elif e.type == X.ClientMessage and e.client_type == atom('XdndPosition'):
            tell(source, 'XdndStatus', int(text is not None), 0, 0, copy)
            if text and asked is None:
                asked = ask('over', e.data[1][3])
        elif e.type == X.ClientMessage and e.client_type == atom('XdndLeave'):
            log(peer='x-own', event='left')
            say('dnd-x-own left', MIN['left'])
            log(peer='x-own', event='said', min=MIN['left'])
        elif e.type == X.ClientMessage and e.client_type == atom('XdndDrop'):
            asked = ask('got', e.data[1][2])
        elif e.type == X.SelectionNotify:
            p = win.get_full_property(e.property, X.AnyPropertyType) if e.property else None
            log(peer='x-own', event=asked, text=p.value.decode() if p else None)
            if asked == 'got':
                tell(source, 'XdndFinished', 1, copy)
                say('dnd-x-own dropped', MIN['dropped'])
                log(peer='x-own', event='said', min=MIN['dropped'])


ROLES = {'x-source': x_source, 'x-target': x_target,
         'wl-target': wl_target, 'wl-source': wl_source, 'g4-window': g4_window,
         'x-own-window': x_own_window}
if ROLE not in ROLES:
    sys.exit(f'dnd_peer.py: unknown role {ROLE!r}')
ROLES[ROLE]()
