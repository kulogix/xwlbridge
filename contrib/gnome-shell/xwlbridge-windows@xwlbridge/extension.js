// X11 window integration (xwlbridge) — GNOME Shell 49–50.
//
// A Wayland client cannot place its own toplevel or learn where it is. xwlbridge's -showwindows shows each X
// window as a Wayland toplevel, so without help an X window that moves itself (a dock dragged by its own
// handle, a slide-in panel, a saved session position) cannot move on the desktop, and the X app never learns
// where GNOME put it. This extension is that help: a small D-Bus service on the session bus
//
//   name org.xwlbridge.Windows, object /org/xwlbridge/Windows, interface org.xwlbridge.Windows1
//
// through which the bridge moves, resizes, activates and restacks its own windows and hears about desktop-side
// changes to them. docs/extension.md describes every method and signal.
//
// Security model (the whole point of the checks below):
// - A process can act only on windows it created itself. A window is reachable only if it is a Wayland toplevel
//   (not an X11 window of GNOME's own Xwayland, not override-redirect) whose xdg_toplevel_tag_v1 tag starts with
//   "xwlbridge:". Windows are found by that tag (Meta.Window.get_tag), never by title, app id or stacking position.
//   Tagging is unprivileged, so the prefix is not a credential: what keeps a process from harming others is that
//   it reaches only its own windows, and that Activate cannot take the keyboard from another app (below).
// - Every method that names or lists windows asks the bus for the caller's process id
//   (org.freedesktop.DBus.GetConnectionUnixProcessID) and serves only windows whose Wayland client has that
//   process id (Meta.Window.get_pid). A window of another process, tagged or not, answers "no such window",
//   exactly like a tag that does not exist, so callers cannot probe other processes' windows.
// - Activate focuses the window only while the keyboard is on none of the other apps' windows (no focus, or a
//   window of the caller's process); otherwise the window demands attention. A timestamp of 0 is refused.
// - A process grants shortcut inhibition only for its own tagged windows (SetShortcutsInhibitGrant is pid-scoped
//   like every other method). That matches the unprivileged _XWAYLAND_MAY_GRAB_KEYBOARD announcement, which any
//   X client can already send on GNOME's own Xwayland; Super+Escape stays non-maskable either way.
// - Signals about windows are sent to the owning process's bus names only (unicast), not broadcast.
// - Version, VersionName, Features, GetMonitors and GetPointer carry nothing private and answer anyone.
//   Per-process caps keep one process from crowding out another's subscriptions or initial positions.
// Lock screen: gnome-shell disables extensions in its unlock-dialog mode, so the service goes away while the
// screen is locked and comes back at unlock; the bridge watches the name and resyncs with GetState.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Meta from 'gi://Meta';
import Mtk from 'gi://Mtk';
import Shell from 'gi://Shell';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import {CloseDialog} from 'resource:///org/gnome/shell/ui/closeDialog.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const BUS_NAME = 'org.xwlbridge.Windows';
const OBJECT_PATH = '/org/xwlbridge/Windows';
const IFACE = 'org.xwlbridge.Windows1';
const API_VERSION = 1;
// Which extension this is: the release that last changed it, the same as metadata.json's version-name and
// xwlbridge-ctl's WINDOWS_EXT_VERSION (packaging/tests checks that). Change all three in every release that changes
// this file: after an upgrade the doctor compares the one that runs with the one installed. It is written here
// because only the code can tell: GNOME Shell may read metadata.json again while it runs (reloadExtension), but it
// imports this file once per login. Up to 0.3.0 every version-name was 1.0, and there was no VersionName().
const VERSION_NAME = '0.4.0';
const TAG_PREFIX = 'xwlbridge:';
const MAX_TAG_LENGTH = 256;

const ERR_NO_WINDOW = 'org.xwlbridge.Windows1.Error.NoSuchWindow';
const ERR_INVALID_ARGS = 'org.freedesktop.DBus.Error.InvalidArgs';
const ERR_ACCESS_DENIED = 'org.freedesktop.DBus.Error.AccessDenied';
const ERR_FAILED = 'org.freedesktop.DBus.Error.Failed';

// MoveResize flags
const MOVE_CLAMP = 1;           // keep the rectangle inside the work area of the monitor it is (mostly) on
const MOVE_USER = 2;            // the move is the user's doing (mutter applies its user-action constraints)

// Changed flags
const STATE_USER = 1;           // a grab (an interactive move or resize by the user) is active on the window
const STATE_MINIMIZED = 2;
const STATE_MAXIMIZED = 4;
const STATE_FULLSCREEN = 8;
const STATE_ABOVE = 16;
const STATE_FOCUSED = 32;
const STATE_HIDDEN = 64;        // not showing on its workspace: minimised, on another workspace, or showing the desktop
const STATE_VISIBLE = 128;      // showing on its own workspace and located on the active one (mutter's `iconic` is its negation)
const STATE_MAX_HORZ = 256;     // maximised horizontally (E10; not GNOME's half tile), separate from MAXIMIZED=4
const STATE_MAX_VERT = 512;     // maximised vertically, also GNOME's left/right half tile (E10)
const STATE_STICKY = 1024;      // on all workspaces by request (`on_all_workspaces_requested`)

const COORD_LIMIT = 1 << 20;    // |x|, |y| for a desktop position
const SIZE_LIMIT = 1 << 16;     // width, height
const BUTTONS_HELD = Clutter.ModifierType.BUTTON1_MASK | Clutter.ModifierType.BUTTON2_MASK |
    Clutter.ModifierType.BUTTON3_MASK | Clutter.ModifierType.BUTTON4_MASK | Clutter.ModifierType.BUTTON5_MASK;
const MAX_SUBSCRIBERS = 64;     // bus names that get signals
const MAX_SUBSCRIBERS_PER_PID = 4;
const USER_TIME_SLACK_MS = 200;  // E3: translated user times compared with this much slack
const MAX_PENDING = 256;        // SetInitialPosition/SetInitialState/SetNoFocus entries waiting for their window
const MAX_PENDING_PER_PID = 64;
const PENDING_TTL_US = 60 * GLib.USEC_PER_SEC;
const BELOW_LOWERS_PER_SECOND = 4; // the loop guard: lowers of a below window per second
const INHIBIT_SIGNAL = 'create-inhibit-shortcuts-dialog';

// The answer mutter would get from GNOME's own Xwayland: no dialog. Its
// show() emits ALLOW synchronously, as gnome-shell's allow-list path does.
const AutoAllowDialog = GObject.registerClass({
    Implements: [Meta.InhibitShortcutsDialog],
    Properties: {
        window: GObject.ParamSpec.override('window', Meta.InhibitShortcutsDialog),
    },
}, class AutoAllowDialog extends GObject.Object {
    vfunc_show() {
        this.emit('response', Meta.InhibitShortcutsDialogResponse.ALLOW);
    }

    vfunc_hide() {
    }
});

// E9b: on a Meta.Window, what the bridge told about it for show desktop ({tag, skipListed, desktopHides}): kept
// on the window across a disable (the lock screen), so an enable keeps it hidden with the desktop at once, not
// only once the bridge has told it again
const KEPT_SHOW_DESKTOP = '_xwlbridgeShowDesktop1';
// E9b: on a Meta.Workspace, its show-desktop flag as it was at a disable: what an enable starts from where no
// window tells the flag
const KEPT_WORKSPACE_FLAG = '_xwlbridgeShowsDesktop1';
// V26: on a Meta.Window that opened maximised and still is at a disable, the place it goes back to ({tag, rect}):
// the bridge tells it once, at the map
const KEPT_RESTORE = '_xwlbridgeRestore1';

const FEATURES = [
    'move-resize', 'clamp-work-area', 'initial-position', 'or-unconstrained', 'initial-state',
    'initial-restore', 'initial-minimized', 'activate', 'focus', 'raise', 'restack',
    'above', 'below', 'demands-attention', 'map-focus', 'no-focus',
    'stick', 'workspace', 'minimize', 'state', 'monitors', 'restacked', 'stacking', 'work-area',
    // the root workspace properties and each window's _NET_WM_DESKTOP (E7)
    'workspaces',
    // workspace requests from X clients: _NET_CURRENT_DESKTOP,
    // _NET_NUMBER_OF_DESKTOPS and _NET_DESKTOP_NAMES (E8)
    'workspace-requests',
    // _NET_WM_STATE_STICKY mirrors on_all_workspaces_requested (E8/W4)
    'sticky',
    // a feature is advertised only once its method exists: callers ask Features first (GetPointer: the
    // pointer's position, which the session's status icon menu needs to place its icon's own menu)
    'pointer',
    // _NET_WM_WINDOW_OPACITY on the window actor (E11)
    'opacity',
    // AppsChanged: the shell rescanned its application directories, so the
    // bridge can send the app id of windows the shell may have grouped
    // wrongly (a generated entry loaded after its window was mapped)
    'apps-changed',
    // Disabling: the session mode that had the extension turned off, so the
    // bridge can tell a screen lock from the user's Stop at once
    'session-mode',
    // GetWorkspaces says whether the active workspace shows the desktop, and
    // WorkspacesChanged comes when that changes (E9/W13: the root's
    // _NET_SHOWING_DESKTOP). Showing or unshowing it is not offered: mutter
    // 50.1 exports no way to (meta_workspace_manager_show_desktop is private)
    'showing-desktop',
    // the shell's own "not responding" dialog and its Force Quit (P2)
    'not-responding',
    // per-axis maximise (E10): SetMaximized, and the MAX_HORZ/MAX_VERT bits
    'maximize-axes',
    // VersionName: which release's extension this is (VERSION_NAME)
    'version-name',
];

const IFACE_XML = `
<node>
  <interface name="${IFACE}">
    <method name="Version">
      <arg type="u" name="version" direction="out"/>
    </method>
    <method name="VersionName">
      <arg type="s" name="name" direction="out"/>
    </method>
    <method name="Features">
      <arg type="as" name="features" direction="out"/>
    </method>
    <method name="MoveResize">
      <arg type="s" name="tag" direction="in"/>
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
      <arg type="i" name="width" direction="in"/>
      <arg type="i" name="height" direction="in"/>
      <arg type="u" name="flags" direction="in"/>
      <arg type="(iiii)" name="applied" direction="out"/>
    </method>
    <method name="SetInitialPosition">
      <arg type="s" name="tag" direction="in"/>
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
    </method>
    <method name="SetInitialPositionUnconstrained">
      <arg type="s" name="tag" direction="in"/>
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
    </method>
    <method name="SetInitialState">
      <arg type="s" name="tag" direction="in"/>
      <arg type="a{sv}" name="state" direction="in"/>
    </method>
    <method name="SetMaximized">
      <arg type="s" name="tag" direction="in"/>
      <arg type="u" name="axes" direction="in"/>
      <arg type="b" name="on" direction="in"/>
    </method>
    <method name="SetNoFocus">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="on" direction="in"/>
    </method>
    <method name="SetShortcutsInhibitGrant">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="granted" direction="in"/>
    </method>
    <method name="SetOpacity">
      <arg type="s" name="tag" direction="in"/>
      <arg type="y" name="opacity" direction="in"/>
    </method>
    <method name="Activate">
      <arg type="s" name="tag" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="Focus">
      <arg type="s" name="tag" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="Raise">
      <arg type="s" name="tag" direction="in"/>
    </method>
    <method name="RaiseIf">
      <arg type="s" name="tag" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="Lower">
      <arg type="s" name="tag" direction="in"/>
    </method>
    <method name="SetAbove">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="above" direction="in"/>
    </method>
    <method name="SetBelow">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="below" direction="in"/>
    </method>
    <method name="SetSkipTaskbar">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="skip" direction="in"/>
    </method>
    <method name="SetShowDesktopHides">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="hides" direction="in"/>
    </method>
    <method name="SetDemandsAttention">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="demands" direction="in"/>
    </method>
    <method name="Stick">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="stick" direction="in"/>
    </method>
    <method name="SetWorkspace">
      <arg type="s" name="tag" direction="in"/>
      <arg type="i" name="index" direction="in"/>
    </method>
    <method name="Minimize">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="minimize" direction="in"/>
    </method>
    <method name="SetAlive">
      <arg type="s" name="tag" direction="in"/>
      <arg type="b" name="alive" direction="in"/>
    </method>
    <method name="GetState">
      <arg type="a(sa{sv})" name="windows" direction="out"/>
    </method>
    <method name="GetMonitors">
      <arg type="a(i(iiii)(iiii)db)" name="monitors" direction="out"/>
    </method>
    <method name="GetWorkArea">
      <arg type="(iiii)" name="workArea" direction="out"/>
    </method>
    <method name="GetWorkspaces">
      <arg type="(ia(s(iiii)a(iiii))b)" name="workspaces" direction="out"/>
    </method>
    <method name="ActivateWorkspace">
      <arg type="i" name="index" direction="in"/>
      <arg type="u" name="timestamp" direction="in"/>
    </method>
    <method name="SetNumWorkspaces">
      <arg type="i" name="count" direction="in"/>
    </method>
    <method name="SetWorkspaceNames">
      <arg type="as" name="names" direction="in"/>
    </method>
    <method name="GetPointer">
      <arg type="(iib)" name="pointer" direction="out"/>
    </method>
    <signal name="Changed">
      <arg type="s" name="tag"/>
      <arg type="(iiii)" name="rect"/>
      <arg type="i" name="monitor"/>
      <arg type="i" name="workspace"/>
      <arg type="u" name="flags"/>
      <arg type="u" name="serial"/>
    </signal>
    <signal name="Restacked">
      <arg type="as" name="tags"/>
    </signal>
    <signal name="Stacking">
      <arg type="as" name="tags"/>
    </signal>
    <signal name="MonitorsChanged"/>
    <signal name="WorkspaceSwitched"/>
    <signal name="WorkspacesChanged"/>
    <signal name="AppsChanged"/>
    <signal name="Disabling">
      <arg type="s" name="mode"/>
    </signal>
    <signal name="WindowGone">
      <arg type="s" name="tag"/>
    </signal>
    <signal name="CloseDialogResponse">
      <arg type="s" name="tag"/>
      <arg type="u" name="response"/>
    </signal>
  </interface>
</node>`;

class DBusError extends Error {
    constructor(name, message) {
        super(message);
        this.dbusName = name;
    }
}

function checkTag(tag) {
    if (typeof tag !== 'string' || !tag.startsWith(TAG_PREFIX) || tag.length > MAX_TAG_LENGTH)
        throw new DBusError(ERR_INVALID_ARGS, `not an xwlbridge window tag: ${String(tag).slice(0, 80)}`);
}

function checkPosition(x, y) {
    if (!Number.isInteger(x) || !Number.isInteger(y) || Math.abs(x) > COORD_LIMIT || Math.abs(y) > COORD_LIMIT)
        throw new DBusError(ERR_INVALID_ARGS, `position out of range: ${x},${y}`);
}

// An a{sv} boolean: GJS hands the values of a variant dictionary as
// GLib.Variant (a plain JS boolean if it unpacked them); anything else is
// the wrong type and is ignored for that key.
function variantBool(v) {
    if (v instanceof GLib.Variant)
        return v.get_type_string() === 'b' ? v.get_boolean() : null;
    return typeof v === 'boolean' ? v : null;
}

// An a{sv} '(iiii)' rectangle: desktop logical x, y, width, height (V26).
function variantRect(v) {
    if (!(v instanceof GLib.Variant) || v.get_type_string() !== '(iiii)')
        return null;
    const [x, y, w, h] = v.deep_unpack();
    if (![x, y, w, h].every(Number.isInteger) ||
        Math.abs(x) > COORD_LIMIT || Math.abs(y) > COORD_LIMIT ||
        w <= 0 || h <= 0 || w > SIZE_LIMIT || h > SIZE_LIMIT)
        return null;
    return {x, y, width: w, height: h};
}

// An a{sv} unsigned integer, as variantBool reads a boolean.
function variantUint(v) {
    if (v instanceof GLib.Variant)
        return v.get_type_string() === 'u' ? v.get_uint32() : null;
    return Number.isInteger(v) && v >= 0 ? v : null;
}

// An a{sv} signed integer (SetInitialState's `workspace`: -1 on all).
function variantInt(v) {
    if (v instanceof GLib.Variant)
        return v.get_type_string() === 'i' ? v.get_int32() : null;
    return Number.isInteger(v) ? v : null;
}

// SetInitialState's `type`: the MetaWindowType the desktop applies to the
// window (mutter knows an X window's type; a Wayland toplevel has none).
// 0 NORMAL is no change; dialogs are xdg_wm_dialog_v1's.
function initialWindowType(value) {
    switch (value) {
    case 1: return Meta.WindowType.UTILITY;
    case 2: return Meta.WindowType.TOOLBAR;
    case 3: return Meta.WindowType.SPLASHSCREEN;
    case 4: return Meta.WindowType.DIALOG;
    default: return null;
    }
}

function isMaximized(win) {
    if (typeof win.is_maximized === 'function')
        return win.is_maximized();
    // mutter < 49
    return win.get_maximized() === Meta.MaximizeFlags.BOTH;
}

function rectArray(r) {
    return [r.x, r.y, r.width, r.height];
}

export default class XwlbridgeWindows extends Extension {
    enable() {
        this._handlers = [];            // [GObject, handler id] of display-wide signals
        this._windows = new Map();      // Meta.Window -> {tagIds, tracked: null | {tag, pid, ids, shown, last}}
        this._subscribers = new Map();  // unique bus name -> {pid, watchId}
        this._pidLookups = new Map();   // unique bus name -> Promise<pid> while the bus answers
        this._pending = new Map();      // `${pid}\n${tag}` -> {x, y, state, expires}
        this._dirty = new Set();        // tracked windows whose state may have changed
        this._restackDirty = false;
        this._monitorsDirty = false;
        this._workspacesDirty = false;
        this._workspaceSwitched = false;
        this._lastStack = new Map();    // pid -> tags bottom-to-top, joined with '\n'
        this._lastTrueStack = new Map(); // pid -> tags in the desktop's true order (Stacking)
        this._grabWindow = null;
        this._grabActive = false;
        this._prevFocus = null;
        this._prevFocusId = 0;
        this._foundFocus = null;        // the window that had the focus as we came, or got it back from it (below)
        this._restoreId = 0;
        this._serial = 0;
        this._flushId = 0;
        this._appsChangedId = 0;
        this._inhibitSwap = null;        // {shellHandler, ours} while GNOME's dialog handler is blocked

        this._hasTags = typeof Meta.Window.prototype.get_tag === 'function';
        if (!this._hasTags)
            console.warn(`${this.uuid}: this mutter has no window tags (Meta.Window.get_tag); no window can be served`);
        const proto = Meta.Window.prototype;
        this._hasVisibility = typeof proto.showing_on_its_workspace === 'function' &&
            typeof proto.located_on_workspace === 'function';
        this._hasMakeBelow = typeof proto.make_below === 'function';
        // E9b: what keeps a window show desktop hides on GNOME's own Xwayland hidden here (mutter 50.1)
        this._hasInhibit = typeof proto.inhibit_mapped === 'function' &&
            typeof proto.uninhibit_mapped === 'function' && typeof proto.hide_from_window_list === 'function' &&
            typeof proto.show_in_window_list === 'function';
        // each workspace's show-desktop flag (Meta.Workspace -> whether it shows the desktop), and the workspaces
        // whose flag is what it was before a disable, not read off a window yet (_readShowingDesktop)
        this._showsDesktop = new Map();
        this._flagUnread = new Set();
        this._activeWs = null;
        this._leaveId = 0;
        this._leaving = false;           // the activation of _queueLeaveDesktop is under way
        this._below = new Set();         // windows that asked to stay below (Meta.Window)
        this._belowLow = new Map();      // window -> monotonic times of its lowers (the loop guard)
        this._belowWarned = new Set();   // windows whose loop guard was logged for this burst
        this._belowEnforcing = false;

        // The interface's description is parsed once and kept for as long as the shell has the extension: gjs has GLib
        // cache its methods by its address and never drops that entry, so the description of an earlier enable,
        // freed, leaves its entry to a new one at the same address, whose methods are then looked up in freed
        // memory: calls answered "No such method" until the next enable (gjs 1.88 alone: one enable in six, each
        // after a collection), and a damaged heap
        this._ifaceInfo ??= Gio.DBusInterfaceInfo.new_for_xml(IFACE_XML);
        this._dbus = Gio.DBusExportedObject.wrapJSObject(this._ifaceInfo, this._methods());
        this._dbus.export(Gio.DBus.session, OBJECT_PATH);
        this._nameId = Gio.bus_own_name_on_connection(Gio.DBus.session, BUS_NAME,
            Gio.BusNameOwnerFlags.NONE, null,
            () => console.warn(`${this.uuid}: could not own ${BUS_NAME} (another owner?)`));

        // without tags no window can be ours: only Version and Features are served (Features is empty)
        if (!this._hasTags)
            return;
        this._enableInhibitShortcuts();
        const display = global.display;
        this._connect(display, 'window-created', (_d, win) => this._watchWindow(win));
        this._connect(display, 'restacked', () => {
            this._belowEnforce();
            this._queueRestack();
        });
        this._connect(display, 'grab-op-begin', (_d, win) => this._grabChanged(win));
        this._connect(display, 'grab-op-end', () => this._grabChanged(null));
        this._connect(display, 'notify::focus-window', () => this._focusChanged());
        this._connect(display, 'workareas-changed', () => {
            this._queueMonitors();
            this._queueWorkspaces();
        });
        this._connect(global.backend.get_monitor_manager(), 'monitors-changed', () => this._queueMonitors());
        // The workspace mirror: a workspace added or removed, reordered, another one active, or work areas
        // changed. Removed and reordered change the index of windows without a workspace-changed of their
        // own, so every tracked window is reported again.
        const wm = global.workspace_manager;
        this._connect(wm, 'workspace-added', () => this._queueWorkspaces());
        for (const signal of ['workspace-removed', 'workspaces-reordered']) {
            this._connect(wm, signal, () => {
                this._pruneWorkspaceFlags();
                this._markAllDirty();
                this._queueWorkspaces();
            });
        }
        this._connect(wm, 'notify::n-workspaces', () => this._queueWorkspaces());
        this._wmPrefs = new Gio.Settings({schema_id: 'org.gnome.desktop.wm.preferences'});
        this._connect(this._wmPrefs, 'changed::workspace-names', () => this._queueWorkspaces());
        // the shell rescanned its application directories (a generated
        // .desktop entry was picked up): tell the bridge, so it sends the app
        // id of the windows the shell may have grouped under another app
        this._connect(Shell.AppSystem.get_default(), 'installed-changed', () => this._queueAppsChanged());
        // what is showing changes the order (windows that are not showing go to the bottom) and each window's
        // HIDDEN/VISIBLE bits (a workspace switch changes which windows are on the active workspace)
        this._connect(global.workspace_manager, 'active-workspace-changed', () => {
            this._workspaceFlagsSwitched();
            this._markAllDirty();
            this._queueRestack();
            this._workspaceSwitched = true;
            this._queueWorkspaces();
        });
        // E9b: each workspace has its own show-desktop flag (mutter keeps one per workspace). Until a window tells
        // it, it is what it was at the last disable: it can have changed since (the user's Super+D, a window that
        // opened behind the lock screen)
        this._activeWs = wm.get_active_workspace();
        for (let i = 0; i < wm.get_n_workspaces(); i++) {
            const ws = wm.get_workspace_by_index(i);
            this._showsDesktop.set(ws, ws[KEPT_WORKSPACE_FLAG] === true);
            this._flagUnread.add(ws);
        }
        // show desktop (W13): the workspace manager's signal (MetaDisplay declares one of the same name but
        // mutter 50.1 never emits it)
        this._connect(wm, 'showing-desktop-changed', () => this._showingDesktopChanged());
        for (const win of display.list_all_windows())
            this._watchWindow(win);
        // E9b: the flags are read now that the windows are known, and the windows kept hidden with the desktop
        // before a disable are hidden again before the next frame
        this._syncShowDesktop();
        this._setPrevFocus(display.focus_window);
        this._foundFocus = display.focus_window;
    }

    disable() {
        if (this._flushId)
            GLib.source_remove(this._flushId);
        this._flushId = 0;
        if (this._appsChangedId)
            GLib.source_remove(this._appsChangedId);
        this._appsChangedId = 0;
        if (this._restoreId)
            GLib.source_remove(this._restoreId);
        this._restoreId = 0;
        // Unblock GNOME's dialog handler first, then take ours away: the
        // signal must never be left without an unblocked handler.
        if (this._inhibitSwap) {
            const wm = global.window_manager;
            GObject.signal_handler_unblock(wm, this._inhibitSwap.shellHandler);
            wm.disconnect(this._inhibitSwap.ours);
            this._inhibitSwap = null;
        }
        if (this._leaveId)
            global.compositor.get_laters().remove(this._leaveId);
        this._leaveId = 0;
        for (const [obj, id] of this._handlers)
            obj.disconnect(id);
        this._handlers = [];
        for (const win of [...this._windows.keys()])
            this._unwatchWindow(win, false);
        for (const sub of this._subscribers.values())
            Gio.bus_unwatch_name(sub.watchId);
        this._subscribers.clear();
        this._pidLookups.clear();
        this._pending.clear();
        this._dirty.clear();
        this._lastStack.clear();
        this._lastTrueStack.clear();
        this._below.clear();
        this._belowLow.clear();
        this._belowWarned.clear();
        this._belowEnforcing = false;
        for (const [ws, shows] of this._showsDesktop)
            ws[KEPT_WORKSPACE_FLAG] = shows;
        this._showsDesktop.clear();
        this._flagUnread.clear();
        this._activeWs = null;
        this._grabWindow = null;
        this._grabActive = false;
        this._setPrevFocus(null);
        this._foundFocus = null;
        // The session mode that is turning us off (GNOME pushes
        // 'unlock-dialog' before it disables extensions): emitted before the
        // name goes, so the bridge can tell a lock from the user's Stop.
        this._emit(null, 'Disabling', new GLib.Variant('(s)', [Main.sessionMode?.currentMode ?? '']));
        if (this._nameId)
            Gio.bus_unown_name(this._nameId);
        this._nameId = 0;
        this._dbus.unexport();
        this._dbus = null;
    }

    _connect(obj, signal, handler) {
        this._handlers.push([obj, obj.connect(signal, handler)]);
    }

    // ------------------------------------------------------------------ windows

    _watchWindow(win) {
        if (this._windows.has(win) || !this._hasTags)
            return;
        // only Wayland toplevels: an X11 window of GNOME's Xwayland can carry a tag too (_NET_WM_WINDOW_TAG), and
        // an override-redirect window is not the window manager's to move or activate
        if (win.get_client_type() !== Meta.WindowClientType.WAYLAND || win.is_override_redirect())
            return;
        const entry = {tagIds: [], tracked: null};
        this._windows.set(win, entry);
        entry.tagIds.push(win.connect('notify::tag', () => this._retag(win)));
        entry.tagIds.push(win.connect('unmanaged', () => this._unwatchWindow(win, true)));
        this._retag(win);
    }

    _unwatchWindow(win, notify) {
        const entry = this._windows.get(win);
        if (!entry)
            return;
        this._untrack(win, entry, notify);
        for (const id of entry.tagIds)
            win.disconnect(id);
        this._windows.delete(win);
    }

    _retag(win) {
        const entry = this._windows.get(win);
        if (!entry)
            return;
        const tag = win.get_tag();
        const ours = typeof tag === 'string' && tag.startsWith(TAG_PREFIX) && tag.length <= MAX_TAG_LENGTH;
        if (entry.tracked && entry.tracked.tag === tag)
            return;
        this._untrack(win, entry, true);
        if (!ours)
            return;
        const pid = win.get_pid();
        if (!(pid > 0))
            return;
        const tracked = {tag, pid, ids: [], shown: false, last: null, noFocus: false, opacity: 255, opacityActorId: 0,
            grant: false, aboveAtMap: false,
            initialMinimized: false, initialMaximizeAxes: 0, initialPlace: null, restoreWarned: false, restoreRect: null,
            restorePending: false, wasMaximized: false, restoreAfterPlacement: false, restoreTries: 0,
            // E9b: hidden from the window list by the bridge (hide_from_window_list), whether show desktop hides
            // the window on GNOME's own Xwayland (SetShowDesktopHides; undefined: never told), and whether this
            // extension keeps it hidden with the desktop now (inhibit_mapped)
            skipListed: false, desktopHides: undefined, desktopInhibited: false,
            dialog: null, dialogResponseId: 0};
        const kept = win[KEPT_SHOW_DESKTOP];
        if (kept?.tag === tag) {
            tracked.skipListed = kept.skipListed === true;
            tracked.desktopHides = kept.desktopHides;
        }
        const place = win[KEPT_RESTORE];
        delete win[KEPT_RESTORE];
        if (place?.tag === tag && isMaximized(win)) {
            tracked.restoreRect = place.rect;
            tracked.restorePending = tracked.wasMaximized = true;
        }
        entry.tracked = tracked;
        const dirty = () => this._markDirty(win);
        for (const signal of ['position-changed', 'size-changed', 'workspace-changed',
            'notify::maximized-horizontally', 'notify::maximized-vertically', 'notify::fullscreen',
            'notify::above', 'notify::appears-focused', 'notify::on-all-workspaces', 'notify::main-monitor'])
            tracked.ids.push(win.connect(signal, dirty));
        // a window minimised (or restored) hides (or shows) its transient children too: report every tracked
        // window's HIDDEN/VISIBLE bits, as mutter's showing_on_its_workspace follows an ancestor
        tracked.ids.push(win.connect('notify::minimized', () => this._markAllDirty()));
        tracked.ids.push(win.connect('notify::on-all-workspaces', () => this._syncSticky(win, tracked)));
        // V26: if mutter's saved rectangle could not be set before it maximised (no public call does),
        // place the window at restore_rect as it unmaximises, before the restored frame is shown
        tracked.ids.push(win.connect('notify::maximized-horizontally', () => this._firstRestore(win, tracked)));
        tracked.ids.push(win.connect('notify::maximized-vertically', () => this._firstRestore(win, tracked)));
        tracked.ids.push(win.connect('position-changed', () => this._restoreStep(win, tracked)));
        tracked.ids.push(win.connect('size-changed', () => this._restoreStep(win, tracked)));
        // a map/minimise/unminimise animation ends with the actor's effects-completed: the actor was
        // redirected for it, so the opacity it had when the effect started can be stale; reapply it
        const actor = win.get_compositor_private();
        if (actor) {
            tracked.opacityActorId = actor.connect('effects-completed', () => {
                if (tracked.opacity !== 255)
                    this._applyOpacity(win, tracked, tracked.opacity);
            });
        }
        // its state at map is applied now, before its first show (and so before its first paint): mutter
        // applies an X window's initial state at manage; waiting for 'shown' is too late (another 'shown'
        // handler, such as the probe's, runs before this one). The position still waits for 'shown' below
        // (mutter's placement undoes a move before it)
        this._applyPendingState(win, tracked);
        // E8/W4: the requested-sticky flag as it was when the window was
        // first tracked (an already-sticky window keeps its request).
        this._syncSticky(win, tracked);
        // its "not responding" dialog takes its effect off the window's actor as it hides, and at 'unmanaged' that
        // is gone (closeDialog.js then threw, though its timer and its unredirect hold were given back before)
        tracked.ids.push(win.connect('unmanaging', () => this._dropDialog(win, tracked)));
        // showing or not moves it in the order Restacked reports
        for (const signal of ['workspace-changed', 'notify::minimized', 'notify::on-all-workspaces'])
            tracked.ids.push(win.connect(signal, () => this._queueRestack()));
        // E9b: another workspace may show the desktop
        for (const signal of ['workspace-changed', 'notify::on-all-workspaces'])
            tracked.ids.push(win.connect(signal, () => this._syncShowDesktop()));
        // E9b: an activation by the shell (a dash click, a notification: meta_window_activate) of a window kept
        // hidden with the desktop. mutter's activation sets the window's user time before it decides on
        // show-desktop mode, and kept the mode (the window list's exemption) and the keyboard (a hidden window
        // is not focused); a hidden window that does not have the keyboard gets a user time from nothing else
        // (input events set the focus window's). GNOME's own Xwayland leaves the mode for that activation.
        // The activation that _queueLeaveDesktop itself makes sets it too, and is not one to redo: where it does
        // not leave the mode, it would be redone at every frame.
        tracked.ids.push(win.connect('notify::user-time', () => {
            if (tracked.desktopInhibited && !this._leaving && global.display.focus_window !== win)
                this._queueLeaveDesktop(win);
        }));
        tracked.ids.push(win.connect('notify::mapped', () => this._makeAboveAtMap(win, tracked)));
        tracked.ids.push(win.connect('shown', () => {
            // The first show: mutter has just placed the window and not painted it yet, so a waiting initial
            // position applied here is where the first frame appears (a move before this point is undone by
            // mutter's placement; measured on GNOME 50.1).
            if (!tracked.shown) {
                tracked.shown = true;
                // V26: a window asked to start minimised must not paint a frame. If minimising it at
                // track time (before its map) was refused, this is the last point before its first frame.
                if (tracked.initialMinimized && !win.minimized)
                    win.minimize();
                this._applyPending(win, tracked);
                // E10: a one-axis maximise keeps the client's own coordinate
                // on the axis it does not size. It was put there at track
                // time (`_applyInitialState`); should that not have held,
                // put it back before the first frame (as GNOME's own
                // Xwayland keeps it).
                if (tracked.initialMaximizeAxes && !win.is_fullscreen()) {
                    const axes = tracked.initialMaximizeAxes;
                    const a = win.get_work_area_current_monitor();
                    const r = win.get_frame_rect();
                    const p = tracked.initialPlace;
                    const x = (axes & Meta.MaximizeFlags.HORIZONTAL) ? a.x : (p ? p.x : r.x);
                    const y = (axes & Meta.MaximizeFlags.VERTICAL) ? a.y : (p ? p.y : r.y);
                    if (x !== r.x || y !== r.y)
                        win.move_resize_frame(true, x, y, r.width, r.height);
                    tracked.initialMaximizeAxes = 0;
                    tracked.initialPlace = null;
                }
                this._applyMapFocus(win, tracked);
            }
            this._markDirty(win);
        }));
        // shown before we saw its tag (tagged late, or the extension enabled again after the lock screen)
        tracked.shown = win.mapped === true || win.minimized === true;
        if (tracked.shown)  // tagged after it was shown: move it now
            this._applyPending(win, tracked);
        this._markDirty(win);
        this._queueRestack();
    }

    _untrack(win, entry, notify) {
        const tracked = entry.tracked;
        if (!tracked)
            return;
        entry.tracked = null;
        if (!notify && tracked.restorePending && tracked.wasMaximized)
            win[KEPT_RESTORE] = {tag: tracked.tag, rect: tracked.restoreRect};
        // back to opaque before the window leaves our hands
        this._applyOpacity(win, tracked, 255);
        // and shown again if this extension kept it hidden with the desktop (E9b)
        if (tracked.desktopInhibited) {
            tracked.desktopInhibited = false;
            win.uninhibit_mapped();
        }
        const actor = win.get_compositor_private();
        if (actor && tracked.opacityActorId)
            actor.disconnect(tracked.opacityActorId);
        tracked.opacityActorId = 0;
        for (const id of tracked.ids)
            win.disconnect(id);
        if (tracked.belowRaisedId) {
            win.disconnect(tracked.belowRaisedId);
            tracked.belowRaisedId = 0;
        }
        this._below.delete(win);
        this._belowLow.delete(win);
        this._belowWarned.delete(win);
        this._dirty.delete(win);
        if (this._grabWindow === win)
            this._grabWindow = null;
        this._dropDialog(win, tracked);
        if (notify) {
            this._emitTo(tracked.pid, 'WindowGone', new GLib.Variant('(s)', [tracked.tag]));
            this._queueRestack();
            // a transient of it may now be asked about itself
            this._syncShowDesktop();
        }
    }

    _trackedWindows(pid) {
        const out = [];
        for (const [win, entry] of this._windows) {
            if (entry.tracked && entry.tracked.pid === pid)
                out.push(win);
        }
        return out;
    }

    // The caller's window with this tag; another process's window with the same tag is "no such window" too.
    _find(tag, pid) {
        checkTag(tag);
        for (const [win, entry] of this._windows) {
            if (entry.tracked && entry.tracked.tag === tag && entry.tracked.pid === pid)
                return win;
        }
        throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
    }

    _grabChanged(win) {
        const old = this._grabWindow;
        this._grabActive = win !== null;
        this._grabWindow = win && this._windows.get(win)?.tracked ? win : null;
        if (old)
            this._markDirty(old);
        if (this._grabWindow)
            this._markDirty(this._grabWindow);
        // a no-focus window may have taken the focus while it was dragged or resized: restore it now
        if (!this._grabWindow)
            this._queueRestoreNoFocus();
    }

    // A no-focus window is one mutter would not focus on its own Xwayland (an on-screen keyboard, or an
    // override-redirect toplevel): a click may raise it, but the keyboard stays where it was.
    _isNoFocus(win) {
        return this._windows.get(win)?.tracked?.noFocus === true;
    }

    _focusChanged() {
        const win = global.display.focus_window;
        this._foundFocus = null;
        if (!win)
            return;
        const tracked = this._windows.get(win)?.tracked;
        if (tracked?.dialog)
            tracked.dialog.focus();
        if (this._isNoFocus(win)) {
            this._queueRestoreNoFocus();
            return;
        }
        this._setPrevFocus(win);
    }

    // The hand-back runs from the main loop, not inside mutter's focus change: mutter moves the focus while
    // it unmanages the window that had it, before that window's 'unmanaged' (so the remembered window could
    // be the one going away), and focusing from inside 'notify::focus-window' re-enters mutter's focus code.
    _queueRestoreNoFocus() {
        if (this._restoreId)
            return;
        this._restoreId = GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
            this._restoreId = 0;
            this._restoreNoFocus();
            return GLib.SOURCE_REMOVE;
        });
    }

    // The last focus window that was not no-focus (any window: native, ours or GNOME's own Xwayland's),
    // forgotten when it is unmanaged.
    _setPrevFocus(win) {
        if (this._prevFocus === win)
            return;
        if (this._prevFocusId)
            this._prevFocus.disconnect(this._prevFocusId);
        this._prevFocus = win;
        this._prevFocusId = win ? win.connect('unmanaged', () => this._setPrevFocus(null)) : 0;
    }

    // Give the keyboard back to the last window that was not no-focus (no raise, no activate). During a
    // grab op the no-focus window keeps it until 'grab-op-end'.
    _restoreNoFocus(win = global.display.focus_window) {
        if (!win || !this._isNoFocus(win) || this._grabWindow)
            return;
        let prev = this._prevFocus;
        // it opened while the extension was off (behind the lock screen) and mutter gave it the focus: back to the
        // window used last before it, which may turn out to be such a one too
        const found = win === this._foundFocus;
        if (found) {
            const ws = global.workspace_manager.get_active_workspace();
            prev = global.display.get_tab_list(Meta.TabList.NORMAL_ALL, ws)
                .find(w => !this._isNoFocus(w) && w.located_on_workspace(ws));
        }
        if (!prev || prev === win || this._isNoFocus(prev) || prev.minimized)
            return;
        prev.focus(global.display.get_current_time_roundtrip());
        if (found)
            this._foundFocus = prev;
    }

    _state(win) {
        const r = win.get_frame_rect();
        let flags = 0;
        if (this._grabWindow === win)
            flags |= STATE_USER;
        if (win.minimized)
            flags |= STATE_MINIMIZED;
        if (isMaximized(win))
            flags |= STATE_MAXIMIZED;
        if (win.maximized_horizontally)
            flags |= STATE_MAX_HORZ;
        if (win.maximized_vertically)
            flags |= STATE_MAX_VERT;
        if (win.is_fullscreen())
            flags |= STATE_FULLSCREEN;
        const tracked = this._windows.get(win)?.tracked;
        if (win.is_above() || tracked?.aboveAtMap)
            flags |= STATE_ABOVE;
        if (win.has_focus())
            flags |= STATE_FOCUSED;
        if (this._hasVisibility) {
            const showing = win.showing_on_its_workspace();
            if (!showing)
                flags |= STATE_HIDDEN;
            if (showing && win.located_on_workspace(global.workspace_manager.get_active_workspace()))
                flags |= STATE_VISIBLE;
        }
        if (tracked?.sticky)
            flags |= STATE_STICKY;
        const workspace = win.is_on_all_workspaces() ? -1 : win.get_workspace()?.index() ?? -1;
        return {rect: rectArray(r), monitor: win.get_monitor(), workspace, flags};
    }

    // ------------------------------------------------------------------ initial position and state

    // The state at map, applied as soon as the window is tracked (before its first show): keep-above and
    // attention must be in force from the first frame, as mutter applies an X window's initial state at
    // manage. The position (if one waits too) stays for 'shown'.
    _applyPendingState(win, tracked) {
        const key = `${tracked.pid}\n${tracked.tag}`;
        const p = this._pending.get(key);
        if (!p)
            return;
        if (p.expires < GLib.get_monotonic_time()) {
            this._pending.delete(key);
            return;
        }
        if (p.noFocus !== undefined) {
            this._setTrackedNoFocus(win, tracked, p.noFocus);
            delete p.noFocus;
        }
        if (p.below !== undefined) {
            this._setTrackedBelow(win, tracked, p.below);
            delete p.below;
        }
        if (p.opacity !== undefined) {
            this._applyOpacity(win, tracked, p.opacity);
            delete p.opacity;
        }
        if (p.grant !== undefined) {
            tracked.grant = p.grant;
            delete p.grant;
        }
        if (p.desktopHides !== undefined) {
            this._setDesktopHides(win, tracked, p.desktopHides);
            delete p.desktopHides;
        }
        if (p.state) {
            this._applyInitialState(win, p.state, tracked);
            delete p.state;
        }
        if (p.x !== undefined && tracked && !tracked.shown)
            tracked.initialPlace = {x: p.x, y: p.y};
        if (p.x === undefined)
            this._pending.delete(key);
    }

    _applyPending(win, tracked) {
        const key = `${tracked.pid}\n${tracked.tag}`;
        const p = this._pending.get(key);
        if (!p)
            return;
        this._pending.delete(key);
        if (p.expires < GLib.get_monotonic_time())
            return;
        // the state at map first, if it is still waiting (normally applied at track time); unlike the
        // position, a fullscreen/maximised window keeps it
        if (p.noFocus !== undefined) {
            this._setTrackedNoFocus(win, tracked, p.noFocus);
            delete p.noFocus;
        }
        if (p.below !== undefined) {
            this._setTrackedBelow(win, tracked, p.below);
            delete p.below;
        }
        if (p.opacity !== undefined) {
            this._applyOpacity(win, tracked, p.opacity);
            delete p.opacity;
        }
        if (p.grant !== undefined) {
            tracked.grant = p.grant;
            delete p.grant;
        }
        if (p.desktopHides !== undefined) {
            this._setDesktopHides(win, tracked, p.desktopHides);
            delete p.desktopHides;
        }
        if (p.state)
            this._applyInitialState(win, p.state, tracked);
        if (p.x === undefined)
            return;
        // E10: a window maximised on one axis at track time was put at its position then
        if (win.is_fullscreen() || isMaximized(win) || tracked.initialMaximizeAxes)
            return;
        const r = win.get_frame_rect();
        if (r.x !== p.x || r.y !== p.y)
            win.move_frame(p.unconstrained === true, p.x, p.y);
    }

    _setInitialPosition(pid, [tag, x, y]) {
        return this._placeInitial(pid, tag, x, y, false);
    }

    // V35: an override-redirect toplevel inside the top bar stays there. A
    // user move (`move_frame(true, ...)`) is not constrained to the work
    // area, while mutter's placement of a plain toplevel is.
    _setInitialPositionUnconstrained(pid, [tag, x, y]) {
        return this._placeInitial(pid, tag, x, y, true);
    }

    _placeInitial(pid, tag, x, y, unconstrained) {
        checkTag(tag);
        checkPosition(x, y);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (t && t.tag === tag && t.pid === pid && t.shown) {
                if (!win.is_fullscreen() && !isMaximized(win))
                    win.move_frame(unconstrained, x, y);
                return null;
            }
        }
        this._storePending(pid, tag, {x, y, unconstrained});
        return null;
    }

    _setInitialState(pid, [tag, state]) {
        checkTag(tag);
        const parsed = {};
        if (state && typeof state === 'object') {
            const above = variantBool(state.above);
            if (above !== null)
                parsed.above = above;
            const attention = variantBool(state.attention);
            if (attention !== null)
                parsed.attention = attention;
            const type = variantUint(state.type);
            // unknown type values are ignored (0 NORMAL is no change)
            if (type !== null && initialWindowType(type) !== null)
                parsed.type = type;
            const skip = variantBool(state.skip_taskbar);
            if (skip !== null)
                parsed.skip_taskbar = skip;
            const userTime = variantUint(state.user_time);
            if (userTime !== null)
                parsed.user_time = userTime;
            const noInput = variantBool(state.no_input);
            if (noInput !== null)
                parsed.no_input = noInput;
            const restoreRect = variantRect(state.restore_rect);
            if (restoreRect !== null)
                parsed.restore_rect = restoreRect;
            const minimized = variantBool(state.minimized);
            if (minimized !== null)
                parsed.minimized = minimized;
            const workspace = variantInt(state.workspace);
            if (workspace !== null)
                parsed.workspace = workspace;
            const maximizeAxes = variantUint(state.maximize_axes);
            if (maximizeAxes !== null && maximizeAxes > 0 && maximizeAxes <= Meta.MaximizeFlags.BOTH)
                parsed.maximize_axes = maximizeAxes;
        }
        // unknown keys (later tasks add more) and wrong-typed values are
        // ignored: no error, and nothing to apply for them
        if (parsed.above === undefined && parsed.attention === undefined &&
            parsed.type === undefined && parsed.skip_taskbar === undefined &&
            parsed.user_time === undefined && parsed.no_input === undefined &&
            parsed.restore_rect === undefined && parsed.minimized === undefined &&
            parsed.workspace === undefined && parsed.maximize_axes === undefined)
            return null;
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (t && t.tag === tag && t.pid === pid) {
                // tracked already, shown or not: apply now (before its first show if it has not shown yet)
                const key = `${pid}\n${tag}`;
                const p = this._pending.get(key);
                if (p && p.x !== undefined && !t.shown)
                    t.initialPlace = {x: p.x, y: p.y};
                this._applyInitialState(win, parsed, t);
                if (p) {
                    delete p.state;
                    if (p.x === undefined && p.grant === undefined)
                        this._pending.delete(key);
                }
                return null;
            }
        }
        this._storePending(pid, tag, {state: parsed});
        return null;
    }

    // E10: a client's _NET_WM_STATE maximise, each axis on its own.
    _setMaximized(pid, [tag, axes, on]) {
        checkTag(tag);
        if (!Number.isInteger(axes) || axes <= 0 || (axes & ~Meta.MaximizeFlags.BOTH) !== 0)
            throw new DBusError(ERR_INVALID_ARGS, `maximise axes out of range: ${axes}`);
        if (typeof on !== 'boolean')
            throw new DBusError(ERR_INVALID_ARGS, `maximise needs a boolean: ${String(on)}`);
        let win = null, tracked = null;
        for (const [w, entry] of this._windows) {
            const t = entry.tracked;
            if (t && t.tag === tag && t.pid === pid) {
                win = w;
                tracked = t;
                break;
            }
        }
        const key = `${pid}\n${tag}`;
        if (!win) {
            // The request came before the window's tag (a client that asks right after its map, Wine's
            // SetWindowPlacement): when the window's initial axes still wait for it, the request changes
            // them, in the order the bridge sent both, so the window is never maximised on an axis the
            // client took back before its first frame. Otherwise the window is unknown (the bridge tells
            // it again one Wayland roundtrip later, when mutter has the tag, or at the window's first report).
            const p = this._pending.get(key);
            if (p && p.state && p.state.maximize_axes !== undefined) {
                const now = on ? p.state.maximize_axes | axes : p.state.maximize_axes & ~axes;
                if (now) {
                    p.state.maximize_axes = now;
                } else {
                    // nothing to restore from either (the rectangle went with the initial maximise)
                    delete p.state.maximize_axes;
                    delete p.state.restore_rect;
                }
                return null;
            }
            throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
        }
        // as mutter's _NET_WM_STATE handler (window-x11.c:3341-3352): the window is raised first when
        // raise-on-click is set (GNOME's default), and a maximise of a window without the maximise function
        // unmaximises those axes instead
        if (Meta.prefs_get_raise_on_click())
            win.raise();
        if (on && win.can_maximize()) {
            // before its first show, at its waiting position first, as for the initial axes
            // (`_applyInitialState`): mutter places no window maximised on an axis, so the free axis keeps
            // the X window's coordinate, and a move after the first show would race mutter's configures
            if (!tracked.shown) {
                const p = this._pending.get(key);
                if (p && p.x !== undefined)
                    win.move_frame(p.unconstrained === true, p.x, p.y);
            }
            win.set_maximize_flags(axes);
        } else {
            win.set_unmaximize_flags(axes);
        }
        // (its first show then leaves it where it is: `_applyPending`)
        if (!tracked.shown) {
            tracked.initialMaximizeAxes = (win.maximized_horizontally ? Meta.MaximizeFlags.HORIZONTAL : 0) |
                (win.maximized_vertically ? Meta.MaximizeFlags.VERTICAL : 0);
        }
        return null;
    }

    _setNoFocus(pid, [tag, on]) {
        checkTag(tag);
        if (typeof on !== 'boolean')
            throw new DBusError(ERR_INVALID_ARGS, `no-focus needs a boolean: ${String(on)}`);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || t.tag !== tag)
                continue;
            // another process's window with this tag is "no such window" too; only the
            // caller's own untracked tag waits for its window
            if (t.pid !== pid)
                throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
            this._setTrackedNoFocus(win, t, on);
            const key = `${pid}\n${tag}`;
            const p = this._pending.get(key);
            if (p) {
                delete p.noFocus;
                if (p.x === undefined && !p.state && p.grant === undefined)
                    this._pending.delete(key);
            }
            return null;
        }
        this._storePending(pid, tag, {noFocus: on});
        return null;
    }

    _setShortcutsInhibitGrant(pid, [tag, granted]) {
        checkTag(tag);
        if (typeof granted !== 'boolean')
            throw new DBusError(ERR_INVALID_ARGS, `grant needs a boolean: ${String(granted)}`);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || t.tag !== tag)
                continue;
            // another process's window with this tag is "no such window" too; only the
            // caller's own untracked tag waits for its window
            if (t.pid !== pid)
                throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
            t.grant = granted;
            const key = `${pid}\n${tag}`;
            const p = this._pending.get(key);
            if (p) {
                delete p.grant;
                if (p.x === undefined && !p.state && p.noFocus === undefined && p.below === undefined &&
                    p.opacity === undefined)
                    this._pending.delete(key);
            }
            return null;
        }
        this._storePending(pid, tag, {grant: granted});
        return null;
    }

    _setOpacity(pid, [tag, opacity]) {
        checkTag(tag);
        // a D-Bus byte is 0-255 already; anything else is the wrong type
        if (!Number.isInteger(opacity) || opacity < 0 || opacity > 255)
            throw new DBusError(ERR_INVALID_ARGS, `opacity needs a byte (0-255): ${String(opacity)}`);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || t.tag !== tag)
                continue;
            // another process's window with this tag is "no such window" too; only the
            // caller's own untracked tag waits for its window
            if (t.pid !== pid)
                throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
            this._applyOpacity(win, t, opacity);
            const key = `${pid}\n${tag}`;
            const p = this._pending.get(key);
            if (p) {
                delete p.opacity;
                if (p.x === undefined && !p.state && p.noFocus === undefined && p.below === undefined &&
                    p.grant === undefined)
                    this._pending.delete(key);
            }
            return null;
        }
        this._storePending(pid, tag, {opacity});
        return null;
    }

    // E8/W4: on_all_workspaces_requested, as mutter reports it for a window
    // the user stuck: on all workspaces and not always so only because it is
    // on a secondary monitor while workspaces are on the primary one. While
    // the window is on a secondary monitor with workspaces only on the
    // primary monitor, "on all" says nothing about the request, so the flag
    // stays as it was.
    _syncSticky(win, tracked) {
        const display = global.display;
        const primary = display.get_primary_monitor();
        if (win.get_monitor() !== primary && Meta.prefs_get_workspaces_only_on_primary())
            return;
        const requested = win.is_on_all_workspaces() && !win.is_always_on_all_workspaces();
        if (tracked.sticky !== requested) {
            tracked.sticky = requested;
            this._markDirty(win);
        }
    }

    _setStick(pid, [tag, on]) {
        const win = this._find(tag, pid);
        const tracked = this._windows.get(win)?.tracked;
        if (tracked)
            tracked.sticky = on === true;
        if (on)
            win.stick();
        else
            win.unstick();
        if (tracked)
            this._markDirty(win);
        return null;
    }

    _setWorkspace(pid, [tag, index]) {
        const win = this._find(tag, pid);
        const n = global.workspace_manager.get_n_workspaces();
        if (!Number.isInteger(index) || index < 0 || index >= n)
            throw new DBusError(ERR_INVALID_ARGS, `workspace ${index} does not exist (0-${n - 1})`);
        const tracked = this._windows.get(win)?.tracked;
        if (tracked)
            tracked.sticky = false;
        win.change_workspace_by_index(index, false);
        if (tracked)
            this._markDirty(win);
        return null;
    }

    _requireTracked(pid) {
        if (this._trackedWindows(pid).length === 0)
            throw new DBusError(ERR_ACCESS_DENIED,
                'workspace requests are only for callers that track a window');
    }

    _activateWorkspace(pid, [index, timestamp]) {
        this._requireTracked(pid);
        const wm = global.workspace_manager;
        if (!Number.isInteger(index) || index < 0 || index >= wm.get_n_workspaces())
            return null;
        // as mutter's _NET_CURRENT_DESKTOP handler: the X message's time,
        // with 0 replaced by the current time
        if (!timestamp)
            timestamp = global.display.get_current_time_roundtrip();
        wm.get_workspace_by_index(index).activate(timestamp);
        return null;
    }

    // A workspace's show-desktop flag, read off a window on it; null: no window there tells it. mutter keeps the
    // flag private (MetaWorkspace.showing_desktop), but a window that is no desktop component (a DESKTOP, a DOCK,
    // or hidden from the window list), not minimised and not mapped-inhibited is not showing on its workspace
    // exactly while that workspace shows the desktop (meta_window_showing_on_its_workspace; a window on all
    // workspaces is on the active one). An ordinary window tells it as it is: NORMAL, with no transient parent, not
    // skipping the taskbar (so nobody hid it from the window list). With none, and only for a flag no window has
    // told yet, one the bridge hides from the list is asked (_readOffListed); after that mutter's signals tell
    // every change.
    _readShowingDesktop(ws) {
        if (!this._hasVisibility)
            return null;
        const witness = global.display.list_all_windows().find(win =>
            win.get_window_type() === Meta.WindowType.NORMAL && !win.get_transient_for() &&
            !win.is_skip_taskbar() && !win.minimized && !this._isMappedInhibited(win) && win.get_workspace() === ws);
        if (witness)
            return !witness.showing_on_its_workspace();
        return this._flagUnread.has(ws) ? this._readOffListed(ws) : null;
    }

    // The flag read off a window that is a desktop component only because the bridge hides it from the window list
    // (a skip-taskbar window: conky, a palette on its own): for the question it is back in the list, and given back
    // this extension's own inhibit after it. One with a transient parent need not be asked: the parent at the top
    // is an ordinary window or one of these, or hides it by being minimised.
    _readOffListed(ws) {
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || win.get_transient_for() || win.minimized || win.get_workspace() !== ws || !this._listExempt(win))
                continue;
            if (t.desktopInhibited)
                win.uninhibit_mapped();
            let shows = null;
            if (!this._isMappedInhibited(win)) {  // by another extension
                const lifted = this._liftListExemption(win);
                shows = !win.showing_on_its_workspace();
                this._restoreListExemption(lifted);
            }
            if (t.desktopInhibited)
                win.inhibit_mapped();
            if (shows !== null)
                return shows;
        }
        return null;
    }

    _isMappedInhibited(win) {
        return typeof win.is_mapped_inhibited === 'function' && win.is_mapped_inhibited();
    }

    // Takes a workspace's flag off a window there, if one tells it. Returns whether it was another than known.
    _learnShowingDesktop(ws) {
        const read = this._readShowingDesktop(ws);
        if (read === null)
            return false;
        this._flagUnread.delete(ws);
        if (read === this._wsShowsDesktop(ws))
            return false;
        this._showsDesktop.set(ws, read);
        return true;
    }

    // The flag the root's _NET_SHOWING_DESKTOP says on GNOME's own Xwayland (meta-x11-display.c), for the bridge.
    _showingDesktopNow() {
        const ws = global.workspace_manager.get_active_workspace();
        if (this._learnShowingDesktop(ws))
            this._syncShowDesktop();
        return this._wsShowsDesktop(ws);
    }

    // mutter emits showing-desktop-changed exactly when the active workspace's flag changes (a show or an unshow
    // that changes it, a switch between workspaces whose flags differ: meta-workspace-manager.c, workspace.c), so
    // where no window tells the flag each signal flips it.
    _showingDesktopChanged() {
        const ws = global.workspace_manager.get_active_workspace();
        const read = this._readShowingDesktop(ws);
        if (read !== null)
            this._flagUnread.delete(ws);
        this._showsDesktop.set(ws, read ?? !this._wsShowsDesktop(ws));
        // E9b: hidden with it, or shown again, in the same calc-showing pass as every other window
        this._syncShowDesktop();
        // each window's HIDDEN/VISIBLE bits, and the order (windows that are not showing go to the bottom)
        this._markAllDirty();
        this._queueRestack();
        this._queueWorkspaces();
    }

    // E9b: a switch keeps each workspace's own flag. The new active workspace's is the old one's until mutter's
    // showing-desktop-changed, which it emits right after the switch exactly when the two flags differ
    // (meta_workspace_activate_with_focus): that signal then flips it, as it flips it on a show or an unshow.
    // From a workspace whose flag no window has told, that says no more than was known there: a window on the new
    // one is asked, once mutter's signal has come or not, and the windows stay as they are until then.
    _workspaceFlagsSwitched() {
        const now = global.workspace_manager.get_active_workspace();
        const old = this._activeWs;
        if (now === old)
            return;
        this._activeWs = now;
        this._showsDesktop.set(now, this._wsShowsDesktop(old));
        if (this._flagUnread.has(old)) {
            this._flagUnread.add(now);
            return;
        }
        this._flagUnread.delete(now);
        this._applyShowDesktop();
    }

    _pruneWorkspaceFlags() {
        const wm = global.workspace_manager;
        const live = new Set();
        for (let i = 0; i < wm.get_n_workspaces(); i++)
            live.add(wm.get_workspace_by_index(i));
        for (const ws of [...this._showsDesktop.keys()]) {
            if (!live.has(ws)) {
                this._showsDesktop.delete(ws);
                this._flagUnread.delete(ws);
            }
        }
        this._syncShowDesktop();
    }

    // a workspace mutter has just made starts with its flag unset
    _wsShowsDesktop(ws) {
        return this._showsDesktop.get(ws) === true;
    }

    // The windows hidden as their workspaces' flags say, the flags no window has told yet read first if one does now.
    _syncShowDesktop() {
        for (const ws of [...this._flagUnread]) {
            if (this._learnShowingDesktop(ws) && ws === this._activeWs)
                this._queueWorkspaces();
        }
        this._applyShowDesktop();
    }

    // E9b. mutter leaves a window shown with the desktop (and stays in show-desktop mode when it is activated) if
    // it counts as a desktop component (is_desktop_or_dock_foreach: a DESKTOP, a DOCK, or a window hidden from the
    // window list, skip_from_window_list), and the bridge hides its skip-taskbar windows from the window list.
    // GNOME's own Xwayland never sets that flag for an X window, so there only DESKTOPs and DOCKs count: the
    // bridge says which of its windows that one hides (SetShowDesktopHides), and while their workspace shows the
    // desktop this extension keeps those hidden with Meta.Window.inhibit_mapped. An inhibited window is not
    // showing on its workspace, as a window the desktop hides is not: mutter hides it in the same calc-showing
    // pass, not minimised, and shows it again in the pass that shows the others.
    _applyShowDesktop() {
        if (!this._hasInhibit)
            return;
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t)
                continue;
            const want = t.desktopHides === true && this._wsShowsDesktop(win.get_workspace()) &&
                this._listExempt(win);
            if (want === t.desktopInhibited)
                continue;
            t.desktopInhibited = want;
            if (want)
                win.inhibit_mapped();
            else
                win.uninhibit_mapped();
            this._markDirty(win);
            this._queueRestack();
        }
    }

    // The windows mutter asks whether `win` is a desktop component: the window itself when it has no transient
    // parent, else its ancestors (meta_window_showing_on_its_workspace and maybe_leave_show_desktop_mode ask the
    // window, then meta_window_foreach_ancestor overwrites that answer with its ancestors' walk).
    _desktopAsked(win) {
        const out = [];
        for (let w = win.get_transient_for(); w && out.length < 64; w = w.get_transient_for())
            out.push(w);
        return out.length ? out : [win];
    }

    // Whether mutter counts `win` as a desktop component only because a window it asks about is hidden from
    // the window list by the bridge (a DESKTOP or DOCK type counts on GNOME's own Xwayland too).
    _listExempt(win) {
        const asked = this._desktopAsked(win);
        if (asked.some(w => w.get_window_type() === Meta.WindowType.DESKTOP ||
            w.get_window_type() === Meta.WindowType.DOCK))
            return false;
        return asked.some(w => this._windows.get(w)?.tracked?.skipListed === true);
    }

    _setSkipListed(win, tracked, on) {
        if (on)
            win.hide_from_window_list();
        else
            win.show_in_window_list();
        if (tracked) {
            tracked.skipListed = on;
            this._keepShowDesktop(win, tracked);
        }
        this._syncShowDesktop();
    }

    _setDesktopHides(win, tracked, hides) {
        tracked.desktopHides = hides;
        this._keepShowDesktop(win, tracked);
        this._syncShowDesktop();
    }

    _keepShowDesktop(win, tracked) {
        win[KEPT_SHOW_DESKTOP] = {tag: tracked.tag, skipListed: tracked.skipListed, desktopHides: tracked.desktopHides};
    }

    _setShowDesktopHides(pid, [tag, hides]) {
        checkTag(tag);
        if (typeof hides !== 'boolean')
            throw new DBusError(ERR_INVALID_ARGS, `show-desktop-hides needs a boolean: ${String(hides)}`);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || t.tag !== tag)
                continue;
            // another process's window with this tag is "no such window" too; only the
            // caller's own untracked tag waits for its window
            if (t.pid !== pid)
                throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
            this._setDesktopHides(win, t, hides);
            return null;
        }
        this._storePending(pid, tag, {desktopHides: hides});
        return null;
    }

    // The windows mutter asks about `win` that the bridge hides from the window list, back in it: mutter then takes
    // `win` for what it is on GNOME's own Xwayland. For one call to mutter only: _restoreListExemption hides them
    // again before anything else runs (no frame, no Alt+Tab). Such a window skips the taskbar, so on GNOME's own
    // Xwayland it has no minimise function; one that is NORMAL here would have one while it is back in the list, so
    // it is a UTILITY meanwhile: no minimise function, and its skip-taskbar stays (the shell sees no window-list
    // change).
    _liftListExemption(win) {
        const lifted = [];
        for (const w of this._desktopAsked(win)) {
            if (!this._windows.get(w)?.tracked?.skipListed)
                continue;
            const type = w.get_window_type();
            const retype = type === Meta.WindowType.NORMAL && typeof w.set_type === 'function';
            if (retype)
                w.set_type(Meta.WindowType.UTILITY);
            w.show_in_window_list();
            lifted.push([w, retype ? type : null]);
        }
        return lifted;
    }

    // in this order: hidden from the list first, so the NORMAL type finds it skipping the taskbar
    _restoreListExemption(lifted) {
        for (const [w, type] of lifted) {
            w.hide_from_window_list();
            if (type !== null)
                w.set_type(type);
        }
    }

    // An activation, as on GNOME's own Xwayland: mutter's leaves show-desktop mode (minimising the rest of the
    // workspace, then restoring the window's ancestors: meta_window_activate_full) unless the window counts as a
    // desktop component, and for a window this extension keeps hidden with the desktop it counts only through
    // the window list. So for the activation itself the windows mutter asks about are back in the window list
    // (_liftListExemption). They have no minimise function there either: with one, the minimise-all would take such
    // a window too, and restore it with the restore animation as an ancestor.
    _activateLeavingDesktop(win, timestamp) {
        const lifted = this._hasInhibit && this._wsShowsDesktop(global.workspace_manager.get_active_workspace()) &&
            this._windows.get(win)?.tracked?.desktopHides === true && this._listExempt(win)
            ? this._liftListExemption(win) : [];
        try {
            win.activate(timestamp);
        } finally {
            this._restoreListExemption(lifted);
        }
    }

    // A window kept hidden with the desktop was activated by the shell: before the next frame (once mutter's own
    // activation has returned), activate it again as GNOME's own Xwayland would have (_activateLeavingDesktop).
    _queueLeaveDesktop(win) {
        if (this._leaveId)
            return;
        this._leaveId = global.compositor.get_laters().add(Meta.LaterType.BEFORE_REDRAW, () => {
            this._leaveId = 0;
            if (!this._wsShowsDesktop(global.workspace_manager.get_active_workspace()) ||
                !this._windows.get(win)?.tracked?.desktopInhibited)
                return GLib.SOURCE_REMOVE;
            this._leaving = true;
            try {
                this._activateLeavingDesktop(win, global.display.get_current_time_roundtrip());
            } finally {
                this._leaving = false;
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _setNumWorkspaces(pid, [count]) {
        this._requireTracked(pid);
        if (!Number.isInteger(count) || count < 1 || count > 36)
            throw new DBusError(ERR_INVALID_ARGS, `workspace count out of range: ${count}`);
        this._wmPrefs.set_int('num-workspaces', count);
        return null;
    }

    _setWorkspaceNames(pid, [names]) {
        this._requireTracked(pid);
        if (!Array.isArray(names) || !names.every(n => typeof n === 'string'))
            throw new DBusError(ERR_INVALID_ARGS, 'workspace names must be strings');
        this._wmPrefs.set_strv('workspace-names', names);
        return null;
    }

    _setBelow(pid, [tag, on]) {
        checkTag(tag);
        if (typeof on !== 'boolean')
            throw new DBusError(ERR_INVALID_ARGS, `below needs a boolean: ${String(on)}`);
        for (const [win, entry] of this._windows) {
            const t = entry.tracked;
            if (!t || t.tag !== tag)
                continue;
            // another process's window with this tag is "no such window" too; only the
            // caller's own untracked tag waits for its window
            if (t.pid !== pid)
                throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
            this._setTrackedBelow(win, t, on);
            const key = `${pid}\n${tag}`;
            const p = this._pending.get(key);
            if (p) {
                delete p.below;
                if (p.x === undefined && !p.state && p.noFocus === undefined && p.grant === undefined)
                    this._pending.delete(key);
            }
            return null;
        }
        this._storePending(pid, tag, {below: on});
        return null;
    }

    // Keep-below: mutter's own `make_below` where it exists; otherwise the
    // window is lowered under every normal-layer window that is not below
    // (the extension's emulation), also on a 'raised' signal connected while
    // it is below. ABOVE wins (the window belongs to the TOP layer then).
    _setTrackedBelow(win, tracked, on) {
        if (on) {
            if (this._below.has(win))
                return;
            this._below.add(win);
            if (this._hasMakeBelow) {
                win.make_below();
                return;
            }
            this._belowLow.set(win, []);
            this._belowWarned.delete(win);
            tracked.belowRaisedId = win.connect('raised', () => {
                if (!this._below.has(win))
                    return;
                if (this._belowNeedsLower(win))
                    this._belowLower(win);
            });
            this._belowEnforce();
        } else {
            if (!this._below.delete(win))
                return;
            this._belowLow.delete(win);
            this._belowWarned.delete(win);
            if (tracked && tracked.belowRaisedId) {
                win.disconnect(tracked.belowRaisedId);
                tracked.belowRaisedId = 0;
            }
            if (this._hasMakeBelow && typeof win.unmake_below === 'function')
                win.unmake_below();
        }
    }

    // Every below window that ended up above a normal one goes under again
    // (display 'restacked': another window was lowered under it, or a restack
    // the 'raised' handler did not see).
    _belowEnforce() {
        if (this._belowEnforcing || this._below.size === 0)
            return;
        this._belowEnforcing = true;
        try {
            for (const w of this._below) {
                if (this._belowNeedsLower(w))
                    this._belowLower(w);
            }
        } finally {
            this._belowEnforcing = false;
        }
    }

    // Whether `win` sits above a normal-layer window that is not below on
    // its workspace (mutter's BOTTOM layer is under every normal one).
    _belowNeedsLower(win) {
        if (!this._below.has(win) || win.minimized || win.is_above())
            return false;
        const ws = win.is_on_all_workspaces()
            ? global.workspace_manager.get_active_workspace()
            : win.get_workspace();
        if (!ws)
            return false;
        const wins = ws.list_windows();
        if (wins.length <= 1)
            return false;
        // bottom to top: a normal-layer window under `win` would be painted under it
        const sorted = global.display.sort_windows_by_stacking(wins);
        const i = sorted.indexOf(win);
        if (i < 0)
            return false;
        for (let j = 0; j < i; j++) {
            const other = sorted[j];
            if (other === win || other.minimized || this._below.has(other))
                continue;
            if (typeof other.get_layer === 'function' && typeof Meta.StackLayer !== 'undefined' &&
                other.get_layer() !== Meta.StackLayer.NORMAL)
                continue;
            return true;
        }
        return false;
    }

    // Lower `win` at most BELOW_LOWERS_PER_SECOND times a second: a client
    // that keeps raising it (or a restack storm) must not spin the shell;
    // past the limit the window is left and the guard logs once.
    _belowLower(win) {
        const now = GLib.get_monotonic_time();
        const times = (this._belowLow.get(win) ?? []).filter(t => now - t < GLib.USEC_PER_SEC);
        if (times.length >= BELOW_LOWERS_PER_SECOND) {
            this._belowLow.set(win, times);
            if (!this._belowWarned.has(win)) {
                this._belowWarned.add(win);
                console.warn(`${this.uuid}: keep-below window ${win.get_tag() ?? '?'} is being raised too often: leaving it for now`);
            }
            return;
        }
        if (times.length === 0)
            this._belowWarned.delete(win);
        times.push(now);
        this._belowLow.set(win, times);
        win.lower();
    }

    // `_NET_WM_WINDOW_OPACITY` as mutter applies it: every child of the window actor (the surface and the
    // header subsurface in it) except the fullscreen black background, so the frame the bridge draws blends
    // with the content as one, at the opacity the client asked for. The offscreen redirect makes the children
    // blend together first (mutter redirects an X window's actor the same way); a map or minimise effect
    // redirects the actor too, so effects-completed reapplies it.
    _applyOpacity(win, tracked, opacity) {
        tracked.opacity = opacity;
        const actor = win.get_compositor_private();
        if (!actor)
            return;
        for (const child of actor.get_children()) {
            if (child instanceof Meta.BackgroundActor)
                continue;
            child.set_opacity(opacity);
            child.set_offscreen_redirect(Clutter.OffscreenRedirect.AUTOMATIC_FOR_OPACITY);
        }
    }

    _setTrackedNoFocus(win, tracked, on) {
        if (tracked.noFocus === on)
            return;
        tracked.noFocus = on;
        if (on) {
            if (win.has_focus())
                this._restoreNoFocus();
        } else if (win.has_focus()) {
            this._setPrevFocus(win);
        }
    }

    // Keep-above. mutter's own calls for it raise the window as well. It has a Wayland window in its stack from the
    // first buffer on, and a raise before that does nothing but log a critical (meta_window_set_stack_position_no_sync):
    // a window that is not there yet is made above when it is.
    _setAbove(win, tracked, above) {
        const waits = tracked && win.get_layer() === Meta.StackLayer.LAST; // (in no layer: not in the stack)
        if (tracked)
            tracked.aboveAtMap = waits && above;
        if (waits)
            return;
        if (above)
            win.make_above();
        else
            win.unmake_above();
    }

    // mutter maps a window right after it put it in its stack, and then places and shows it.
    _makeAboveAtMap(win, tracked) {
        if (!tracked.aboveAtMap || !win.mapped)
            return;
        tracked.aboveAtMap = false;
        win.make_above();
        // mutter showed the window before the raise in that call (meta_window_flush_calc_showing), and the raise put it
        // over the other windows that are above. It had put it under the focus window if it does not get the focus: a
        // palette, and any window that one of those covers (it asks for attention then). A splash screen or a menu
        // gets none either, but stays on top. So it goes back there.
        const {DESKTOP, DOCK, MENU, SPLASHSCREEN} = Meta.WindowType;
        const focus = global.display.focus_window;
        if (tracked.shown && !win.minimized && focus && focus !== win && focus.is_above() &&
            !focus.is_ancestor_of_transient(win) &&
            (win.demands_attention || ![DESKTOP, DOCK, MENU, SPLASHSCREEN].includes(win.get_window_type())))
            focus.raise();
    }

    _applyInitialState(win, state, tracked = null) {
        // E3: remember the map-focus hint and who had the keyboard before
        // mutter focuses this window (mutter focuses a new toplevel on map)
        if (tracked && !tracked.shown) {
            if (!tracked.mapFocus) {
                const focus = global.display.focus_window;
                tracked.mapFocus = {
                    user_time: undefined,
                    no_input: undefined,
                    typed: false,
                    prev: focus && focus !== win ? focus : null,
                };
            }
            if (state.user_time !== undefined)
                tracked.mapFocus.user_time = state.user_time;
            if (state.no_input !== undefined)
                tracked.mapFocus.no_input = state.no_input;
            if (state.type !== undefined)
                tracked.mapFocus.typed = state.type === 1 || state.type === 2 || state.type === 3;
        }
        if (state.above !== undefined)
            this._setAbove(win, tracked, state.above);
        if (state.attention !== undefined) {
            if (state.attention)
                win.set_demands_attention();
            else
                win.unset_demands_attention();
        }
        if (state.type !== undefined) {
            const type = initialWindowType(state.type);
            // mutter's type for an X window: its focus-on-map, stacking and
            // layer rules then apply as on GNOME's own Xwayland
            if (type !== null && typeof win.set_type === 'function')
                win.set_type(type);
        }
        if (state.skip_taskbar !== undefined &&
            typeof win.hide_from_window_list === 'function' &&
            typeof win.show_in_window_list === 'function')
            this._setSkipListed(win, tracked, state.skip_taskbar);
        if (state.restore_rect !== undefined) {
            // The rectangle the first unmaximise restores to. Placing an unmapped window here is
            // deferred by mutter until after the bridge's own set_maximized, where it can cancel the
            // maximise (it did, for a fullscreen map); the first-unmaximise handlers below place it
            // instead, when mutter has finished unmaximising. A window already shown and maximised
            // when the key arrives keeps that fallback too, and is told once.
            if (tracked) {
                tracked.restoreRect = state.restore_rect;
                tracked.restorePending = true;
                // already maximised when the key arrives: its first unmaximise still places it
                if (isMaximized(win))
                    tracked.wasMaximized = true;
                if (tracked.shown && (isMaximized(win) || win.is_fullscreen()) && !tracked.restoreWarned) {
                    tracked.restoreWarned = true;
                    console.warn(`${this.uuid}: ${tracked.tag} was already maximised: its saved rectangle is set on its first unmaximise`);
                }
            }
        }
        if (state.maximize_axes !== undefined) {
            // E10: the axes are applied at track time, before the window's
            // first commit, as mutter applies an X window's pre-map maximise
            // at manage. The bridge then waits for the compositor's tiled
            // configure and its first frame is the settled one-axis
            // rectangle (never the client's own size). The window is first
            // put where the client has it (the restore rectangle, else the
            // waiting initial position): mutter places no window maximised
            // on any axis (constraints.c window_needs_placement), so on its
            // own Xwayland the free axis keeps the X window's coordinate. A
            // move after the first show would race the configures mutter
            // made before it, whose acks put the window back at 0,0.
            if (tracked && !tracked.shown) {
                const rr = state.restore_rect;
                const p = this._pending.get(`${tracked.pid}\n${tracked.tag}`);
                if (rr)
                    win.move_resize_frame(false, rr.x, rr.y, rr.width, rr.height);
                else if (p && p.x !== undefined)
                    win.move_frame(p.unconstrained === true, p.x, p.y);
            }
            win.set_maximize_flags(state.maximize_axes);
            if (tracked && !tracked.shown) {
                tracked.wasMaximized = true;
                tracked.initialMaximizeAxes = state.maximize_axes;
            }
        }
        if (state.minimized === true) {
            // V26: at track time the window is not mapped yet, so this is before its first frame; if
            // mutter refuses it for an unmapped window, the 'shown' handler asks again before the paint.
            if (tracked)
                tracked.initialMinimized = true;
            win.minimize();
        }
        if (state.workspace !== undefined) {
            // E8: the workspace the client asked to open on (-1: on all
            // workspaces, mutter's sticky request). It is applied before the
            // first show, so the window never appears on the current
            // workspace first.
            const n = global.workspace_manager.get_n_workspaces();
            if (state.workspace < 0) {
                if (tracked)
                    tracked.sticky = true;
                win.stick();
            } else if (state.workspace < n) {
                if (tracked)
                    tracked.sticky = false;
                win.change_workspace_by_index(state.workspace, false);
            }
        }
    }

    _firstRestore(win, tracked) {
        if (isMaximized(win)) {
            tracked.wasMaximized = true;
            return;
        }
        if (!tracked.shown || !tracked.restorePending || !tracked.wasMaximized || win.is_fullscreen() ||
            win.maximized_horizontally || win.maximized_vertically)
            return;
        tracked.restorePending = false;
        tracked.restoreAfterPlacement = true;
        tracked.restoreTries = 0;
        this._restoreStep(win, tracked);
    }

    // mutter places the unmaximised window after the state change; until that placement has happened the
    // frame rectangle is still the maximised one, and a move now would be undone. Each position/size change
    // retries until the frame is at restore_rect, then stops.
    _restoreStep(win, tracked) {
        if (!tracked.restoreAfterPlacement || isMaximized(win) || win.is_fullscreen())
            return;
        const rect = tracked.restoreRect;
        if (!rect) {
            tracked.restoreAfterPlacement = false;
            return;
        }
        const r = win.get_frame_rect();
        if (r.x === rect.x && r.y === rect.y && r.width === rect.width && r.height === rect.height) {
            tracked.restoreAfterPlacement = false;
            return;
        }
        if (tracked.restoreTries++ >= 8) {
            tracked.restoreAfterPlacement = false;
            return;
        }
        win.move_resize_frame(false, rect.x, rect.y, rect.width, rect.height);
    }

    // E3/W11: mutter has just focused the new toplevel on map. When GNOME's
    // own Xwayland would not (no input, or a user time of 0 or older than the
    // previously focused window's), give the keyboard back. The attention
    // (and the raise over a covered window) is mutter's denied-focus branch,
    // rebuilt from public calls.
    _applyMapFocus(win, tracked) {
        const hint = tracked.mapFocus;
        tracked.mapFocus = null;
        if (!hint || hint.typed || !hint.prev)
            return;
        let deny = hint.no_input === true;
        let attention = false;
        if (!deny && hint.user_time !== undefined) {
            if (hint.user_time === 0) {
                deny = true;
                attention = true;
            } else if (typeof hint.prev.get_user_time === 'function') {
                const prevTime = hint.prev.get_user_time();
                // mutter's XSERVER_TIME_IS_BEFORE: (int32) (a - b) < 0, with
                // a slack: the bridge translates the X user time to compositor
                // time through paired input times, and a few milliseconds of
                // that must not take the keyboard from a dialog the user just
                // opened (a stale user time is far older than this)
                if (((hint.user_time - prevTime) | 0) < -USER_TIME_SLACK_MS) {
                    deny = true;
                    attention = true;
                }
            }
        }
        if (!deny)
            return;
        hint.prev.activate(global.get_current_time());
        if (this._overlap(win, hint.prev))
            hint.prev.raise();
        if (attention)
            win.set_demands_attention();
    }

    _overlap(a, b) {
        const ra = a.get_frame_rect();
        const rb = b.get_frame_rect();
        return ra.x < rb.x + rb.width && rb.x < ra.x + ra.width &&
            ra.y < rb.y + rb.height && rb.y < ra.y + ra.height;
    }

    // GNOME shows its modal dialog from ShellWM's
    // 'create-inhibit-shortcuts-dialog'. Take its handler out for a window of
    // a process that granted it (mutter then makes the inhibitor silently,
    // as for its own Xwayland); every other window, and any failure, gets
    // GNOME's dialog. Blocking the shell's handler is required: it builds a
    // ModalDialog in _init, which would leak an actor on every auto-allow.
    _enableInhibitShortcuts() {
        const wm = global.window_manager;
        const signalId = GObject.signal_lookup(INHIBIT_SIGNAL, wm.constructor.$gtype);
        if (!signalId || typeof Main.wm._createInhibitShortcutsDialog !== 'function') {
            console.warn(`${this.uuid}: this gnome-shell has no ${INHIBIT_SIGNAL}; keyboard-grab grants are not available`);
            return;
        }
        const shellHandler = GObject.signal_handler_find(wm, {signalId: INHIBIT_SIGNAL});
        if (!shellHandler) {
            console.warn(`${this.uuid}: the shell's ${INHIBIT_SIGNAL} handler was not found; keyboard-grab grants are not available`);
            return;
        }
        let ours = 0, blocked = false;
        try {
            ours = wm.connect(INHIBIT_SIGNAL, (shellwm, win) => this._createInhibitShortcutsDialog(shellwm, win));
            GObject.signal_handler_block(wm, shellHandler);
            blocked = true;
            this._inhibitSwap = {shellHandler, ours};
        } catch (e) {
            // Leave the signal as it was: never without an unblocked handler.
            if (blocked) {
                try {
                    GObject.signal_handler_unblock(wm, shellHandler);
                } catch (e2) {
                }
            }
            if (ours) {
                try {
                    wm.disconnect(ours);
                } catch (e2) {
                }
            }
            this._inhibitSwap = null;
            console.warn(`${this.uuid}: taking over ${INHIBIT_SIGNAL} failed: ${e}`);
        }
    }

    _createInhibitShortcutsDialog(shellwm, win) {
        try {
            const tracked = this._windows.get(win)?.tracked;
            if (tracked?.grant === true)
                return new AutoAllowDialog({window: win});
        } catch (e) {
            console.warn(`${this.uuid}: auto-allowing a shortcut inhibitor failed: ${e}`);
        }
        return Main.wm._createInhibitShortcutsDialog(shellwm, win);
    }

    // The D-Bus `Features`: what this mutter can carry out (a feature is
    // advertised only once its method exists).
    _features() {
        if (!this._hasTags)
            return [];
        const proto = Meta.Window.prototype;
        const out = FEATURES.slice();
        if (this._hasVisibility)
            out.push('hidden');
        if (typeof proto.set_type === 'function')
            out.push('window-type');
        if (typeof proto.hide_from_window_list === 'function' &&
            typeof proto.show_in_window_list === 'function')
            out.push('skip-taskbar');
        if (this._inhibitSwap)
            out.push('shortcuts-inhibit');
        if (this._hasInhibit && this._hasVisibility)
            out.push('show-desktop-hides');
        if (typeof proto.set_maximize_flags !== 'function' ||
            typeof proto.set_unmaximize_flags !== 'function')
            return out.filter(f => f !== 'maximize-axes');
        return out;
    }

    _storePending(pid, tag, values) {
        const now = GLib.get_monotonic_time();
        for (const [k, p] of this._pending) {
            if (p.expires < now)
                this._pending.delete(k);
        }
        const key = `${pid}\n${tag}`;
        const old = this._pending.get(key);
        // a process pushes out only its own entries (oldest first); at the global ceiling, the oldest entry of
        // the process with the most
        if (!old) {
            const own = [...this._pending].filter(([, p]) => p.pid === pid);
            if (own.length >= MAX_PENDING_PER_PID)
                this._pending.delete(own[0][0]);
            while (this._pending.size >= MAX_PENDING)
                this._pending.delete(this._oldestOfBusiest(this._pending));
        }
        // a position and a state for one window share its entry
        const p = old ?? {pid, expires: now + PENDING_TTL_US};
        Object.assign(p, values);
        p.expires = now + PENDING_TTL_US;
        this._pending.set(key, p);
    }

    // The first key (oldest) of the pid with the most entries in map (values carry .pid).
    _oldestOfBusiest(map) {
        const counts = new Map();
        for (const v of map.values())
            counts.set(v.pid, (counts.get(v.pid) ?? 0) + 1);
        let busiest = null, most = -1;
        for (const [pid, n] of counts) {
            if (n > most) {
                busiest = pid;
                most = n;
            }
        }
        for (const [k, v] of map) {
            if (v.pid === busiest)
                return k;
        }
        return map.keys().next().value;
    }

    // ------------------------------------------------------------------ signals out

    _markDirty(win) {
        this._dirty.add(win);
        this._scheduleFlush();
    }

    _markAllDirty() {
        for (const win of this._windows.keys()) {
            if (this._windows.get(win)?.tracked)
                this._dirty.add(win);
        }
        this._scheduleFlush();
    }

    _queueRestack() {
        this._restackDirty = true;
        this._scheduleFlush();
    }

    _queueMonitors() {
        this._monitorsDirty = true;
        this._scheduleFlush();
    }

    _queueWorkspaces() {
        this._workspacesDirty = true;
        this._scheduleFlush();
    }

    // AppsChanged is coalesced: a scan of the application directories may
    // report several changes in a burst, and one signal 500 ms after the
    // first is enough for the bridge to resend the app ids.
    _queueAppsChanged() {
        if (this._appsChangedId)
            return;
        this._appsChangedId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
            this._appsChangedId = 0;
            for (const name of this._subscribers.keys())
                this._emit(name, 'AppsChanged', null);
            return GLib.SOURCE_REMOVE;
        });
    }

    // Changes are coalesced: a drag moves the window on every pointer motion and one change sets several
    // properties; the bridge gets one Changed per window per main-loop turn, and only when something differs.
    _scheduleFlush() {
        if (this._flushId)
            return;
        this._flushId = GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
            this._flushId = 0;
            try {
                this._flush();
            } catch (e) {
                console.error(`${this.uuid}: ${e}`);
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _flush() {
        // a flag no window has told yet: something changed, perhaps a window that tells it
        if (this._flagUnread.has(this._activeWs))
            this._syncShowDesktop();
        // A switch goes first: it is when mutter publishes _NET_CURRENT_DESKTOP (it leaves it unset until
        // then), and the bridge needs to know that this WorkspacesChanged was a switch.
        if (this._workspaceSwitched) {
            this._workspaceSwitched = false;
            for (const name of this._subscribers.keys())
                this._emit(name, 'WorkspaceSwitched', null);
        }
        // WorkspacesChanged goes first: the root's workspace properties are published before the Changed
        // reports that may name their indices.
        if (this._workspacesDirty) {
            this._workspacesDirty = false;
            for (const name of this._subscribers.keys())
                this._emit(name, 'WorkspacesChanged', null);
        }
        // MonitorsChanged goes first: the windows a layout change moved are reported after it, so a caller that
        // converts with the layout's scale (the bridge's X = logical x S) knows which reports are in the new
        // layout and waits for GetMonitors before taking them
        if (this._monitorsDirty) {
            this._monitorsDirty = false;
            for (const name of this._subscribers.keys())
                this._emit(name, 'MonitorsChanged', null);
        }
        const dirty = [...this._dirty];
        this._dirty.clear();
        for (const win of dirty) {
            const tracked = this._windows.get(win)?.tracked;
            // a window minimised before its first show (an X window that asked for
            // _NET_WM_STATE_HIDDEN before map) never gets 'shown': report its
            // HIDDEN/VISIBLE bits anyway, as mutter minimises it at placement
            if (!tracked || (!tracked.shown && !win.minimized))
                continue;
            const s = this._state(win);
            const l = tracked.last;
            if (l && l.monitor === s.monitor && l.workspace === s.workspace && l.flags === s.flags &&
                l.rect.every((v, i) => v === s.rect[i]))
                continue;
            tracked.last = s;
            this._serial = (this._serial + 1) >>> 0;
            tracked.serial = this._serial;
            this._emitTo(tracked.pid, 'Changed', new GLib.Variant('(s(iiii)iiuu)',
                [tracked.tag, s.rect, s.monitor, s.workspace, s.flags, this._serial]));
        }
        if (this._restackDirty) {
            this._restackDirty = false;
            const pids = new Set([...this._subscribers.values()].map(s => s.pid));
            for (const pid of pids) {
                const tags = this._stacked(pid).map(w => this._windows.get(w).tracked.tag);
                const key = tags.join('\n');
                if (this._lastStack.get(pid) !== key) {
                    this._lastStack.set(pid, key);
                    this._emitTo(pid, 'Restacked', new GLib.Variant('(as)', [tags]));
                }
                // the true order, without Restacked's hidden-first move
                const trueTags = this._stackedTrue(pid).map(w => this._windows.get(w).tracked.tag);
                const trueKey = trueTags.join('\n');
                if (this._lastTrueStack.get(pid) !== trueKey) {
                    this._lastTrueStack.set(pid, trueKey);
                    this._emitTo(pid, 'Stacking', new GLib.Variant('(as)', [trueTags]));
                }
            }
        }
    }

    // The caller's windows bottom to top: those not showing (minimised, on another workspace) first, below
    // every showing one. They stay mapped in the caller's X server, so this keeps X's topmost window under any
    // point a showing one.
    _stacked(pid) {
        const wins = this._trackedWindows(pid);
        const sorted = wins.length > 1 ? global.display.sort_windows_by_stacking(wins) : wins;
        const active = global.workspace_manager.get_active_workspace();
        const showing = win => this._hasVisibility
            ? win.showing_on_its_workspace() && win.located_on_workspace(active)
            : !win.minimized;
        return [...sorted.filter(w => !showing(w)), ...sorted.filter(showing)];
    }

    // The caller's windows in mutter's true stacking order, hidden windows at their real position (Stacking).
    _stackedTrue(pid) {
        const wins = this._trackedWindows(pid);
        return wins.length > 1 ? global.display.sort_windows_by_stacking(wins) : wins;
    }

    _emitTo(pid, signal, params) {
        for (const [name, sub] of this._subscribers) {
            if (sub.pid === pid)
                this._emit(name, signal, params);
        }
    }

    _emit(destination, signal, params) {
        try {
            Gio.DBus.session.emit_signal(destination, OBJECT_PATH, IFACE, signal, params);
        } catch (e) {
            console.warn(`${this.uuid}: ${signal} to ${destination}: ${e.message}`);
        }
    }

    // ------------------------------------------------------------------ callers

    // The caller's process id. A caller of anything but Version, VersionName and Features is remembered (unique
    // bus names are never reused) and gets the signals about its own windows until its connection closes.
    _callerPid(sender, subscribe = true) {
        const known = this._subscribers.get(sender);
        if (known)
            return Promise.resolve(known.pid);
        let lookup = this._pidLookups.get(sender);
        if (lookup)
            return lookup;
        lookup = new Promise((resolve, reject) => {
            Gio.DBus.session.call('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
                'GetConnectionUnixProcessID', new GLib.Variant('(s)', [sender]), new GLib.VariantType('(u)'),
                Gio.DBusCallFlags.NONE, -1, null, (conn, res) => {
                    try {
                        const [pid] = conn.call_finish(res).deepUnpack();
                        resolve(pid);
                    } catch (e) {
                        reject(new DBusError(ERR_ACCESS_DENIED, `cannot identify the caller: ${e.message}`));
                    }
                });
        }).then(pid => {
            this._pidLookups.delete(sender);
            return pid;
        }, e => {
            this._pidLookups.delete(sender);
            throw e;
        });
        this._pidLookups.set(sender, lookup);
        return lookup.then(pid => {
            if (subscribe && this._dbus && pid > 0)
                this._addSubscriber(sender, pid);
            return pid;
        });
    }

    _addSubscriber(name, pid) {
        if (this._subscribers.has(name))
            return;
        // a process crowds out only its own names (oldest first); at the global ceiling, the oldest name of the
        // process with the most
        const own = [...this._subscribers].filter(([, s]) => s.pid === pid);
        if (own.length >= MAX_SUBSCRIBERS_PER_PID)
            this._dropSubscriber(own[0][0]);
        if (this._subscribers.size >= MAX_SUBSCRIBERS)
            this._dropSubscriber(this._oldestOfBusiest(this._subscribers));
        const watchId = Gio.bus_watch_name_on_connection(Gio.DBus.session, name,
            Gio.BusNameWatcherFlags.NONE, null, () => this._dropSubscriber(name));
        this._subscribers.set(name, {pid, watchId});
    }

    _dropSubscriber(name) {
        const sub = this._subscribers.get(name);
        if (!sub)
            return;
        this._subscribers.delete(name);
        Gio.bus_unwatch_name(sub.watchId);
        if (![...this._subscribers.values()].some(s => s.pid === sub.pid)) {
            this._lastStack.delete(sub.pid);
            this._lastTrueStack.delete(sub.pid);
        }
    }

    // Runs a method for the caller: fn(pid, args) returns the reply (a GLib.Variant tuple) or null.
    _serve(fn, args, invocation, subscribe = true) {
        const dbus = this._dbus;
        this._callerPid(invocation.get_sender(), subscribe).then(pid => {
            if (this._dbus !== dbus || !dbus)
                throw new DBusError(ERR_FAILED, 'the extension was disabled');
            invocation.return_value(fn.call(this, pid, args));
        }).catch(e => {
            if (e instanceof DBusError) {
                invocation.return_dbus_error(e.dbusName, e.message);
            } else {
                console.error(`${this.uuid}: ${e}`);
                invocation.return_dbus_error(ERR_FAILED, String(e?.message ?? e));
            }
        });
    }

    _methods() {
        const m = {};
        const add = (name, fn, subscribe = true) => {
            m[`${name}Async`] = (args, invocation) => this._serve(fn, args, invocation, subscribe);
        };
        add('Version', () => new GLib.Variant('(u)', [API_VERSION]), false);
        add('VersionName', () => new GLib.Variant('(s)', [VERSION_NAME]), false);
        add('Features', () => new GLib.Variant('(as)', [this._features()]), false);
        add('MoveResize', this._moveResize);
        add('SetInitialPosition', this._setInitialPosition);
        add('SetInitialPositionUnconstrained', this._setInitialPositionUnconstrained);
        add('SetInitialState', this._setInitialState);
        add('SetMaximized', this._setMaximized);
        add('SetNoFocus', this._setNoFocus);
        add('SetShortcutsInhibitGrant', this._setShortcutsInhibitGrant);
        add('SetOpacity', this._setOpacity);
        add('Activate', (pid, [tag, timestamp]) => {
            const win = this._find(tag, pid);
            // 0 would be "now", which mutter does not check for focus stealing
            if (!timestamp)
                throw new DBusError(ERR_INVALID_ARGS, 'Activate needs the timestamp of the user input it follows');
            // a timestamp is easy to make up (compositor time is the monotonic clock in ms), so it does not
            // decide alone: the keyboard is taken only from no window or from the caller's own
            const focus = global.display.focus_window;
            if (focus && focus !== win && focus.get_pid() !== pid) {
                win.set_demands_attention();
                return null;
            }
            this._activateLeavingDesktop(win, timestamp);
            return null;
        });
        add('Focus', (pid, [tag, timestamp]) => {
            const win = this._find(tag, pid);
            if (!timestamp)
                throw new DBusError(ERR_INVALID_ARGS, 'Focus needs the timestamp of the user input it follows');
            // like Activate, only from the keyboard's own process; unlike Activate, a refusal is not an
            // activation and does not demand attention
            const focus = global.display.focus_window;
            if (focus && focus !== win && focus.get_pid() !== pid)
                return null;
            if (focus === win)
                return null;
            // E9b: a focus is no activation. GNOME's own Xwayland keeps a window show desktop hides mapped, so an X
            // client's XSetInputFocus of it moves the keyboard there and show-desktop mode stays; mutter's
            // Meta.Window.focus refuses a hidden window, so one kept hidden with the desktop gets the keyboard as
            // the X focus gives it (Meta.Display.set_input_focus, what the window's own focus call does next)
            if (this._windows.get(win)?.tracked?.desktopInhibited)
                global.display.set_input_focus(win, timestamp);
            else
                win.focus(timestamp);
            return null;
        });
        add('Raise', (pid, [tag]) => {
            this._find(tag, pid).raise();
            return null;
        });
        add('RaiseIf', (pid, [tag, timestamp]) => {
            const win = this._find(tag, pid);
            const focus = global.display.focus_window;
            // mutter's X11 ConfigureRequest rule: the keyboard's own process
            // raises freely; another process only with a user time not older
            // than the focus window's (wrap-safe, as XSERVER_TIME_IS_BEFORE)
            if (focus && focus !== win && focus.get_pid() !== pid) {
                const focusTime = typeof focus.get_user_time === 'function' ? focus.get_user_time() : 0;
                if (((timestamp - focusTime) | 0) < 0)
                    return null;
            }
            win.raise();
            return null;
        });
        add('Lower', (pid, [tag]) => {
            this._find(tag, pid).lower();
            return null;
        });
        add('SetAbove', (pid, [tag, above]) => {
            const win = this._find(tag, pid);
            this._setAbove(win, this._windows.get(win)?.tracked, above);
            if (!above && this._below.has(win))
                this._belowEnforce();
            return null;
        });
        add('SetBelow', this._setBelow);
        add('SetSkipTaskbar', (pid, [tag, skip]) => {
            const win = this._find(tag, pid);
            this._setSkipListed(win, this._windows.get(win)?.tracked, skip);
            return null;
        });
        add('SetShowDesktopHides', this._setShowDesktopHides);
        add('SetDemandsAttention', (pid, [tag, demands]) => {
            const win = this._find(tag, pid);
            if (demands)
                win.set_demands_attention();
            else
                win.unset_demands_attention();
            return null;
        });
        add('Stick', this._setStick);
        add('SetWorkspace', this._setWorkspace);
        add('ActivateWorkspace', this._activateWorkspace);
        add('SetNumWorkspaces', this._setNumWorkspaces);
        add('SetWorkspaceNames', this._setWorkspaceNames);
        add('Minimize', (pid, [tag, minimize]) => {
            const win = this._find(tag, pid);
            if (minimize)
                win.minimize();
            else
                win.unminimize();
            return null;
        });
        add('SetAlive', this._setAlive);
        add('GetState', this._getState);
        add('GetMonitors', this._getMonitors);
        add('GetWorkArea', this._getWorkArea);
        add('GetWorkspaces', this._getWorkspaces);
        add('GetPointer', this._getPointer);
        return m;
    }

    // ------------------------------------------------------------------ methods

    _moveResize(pid, [tag, x, y, width, height, flags]) {
        const win = this._find(tag, pid);
        checkPosition(x, y);
        const cur = win.get_frame_rect();
        // a maximized or fullscreen window stays as the desktop has it: the caller follows the reply
        if (win.is_fullscreen() || isMaximized(win))
            return new GLib.Variant('((iiii))', [rectArray(cur)]);
        if (width <= 0)
            width = cur.width;
        if (height <= 0)
            height = cur.height;
        if (width > SIZE_LIMIT || height > SIZE_LIMIT)
            throw new DBusError(ERR_INVALID_ARGS, `size out of range: ${width}x${height}`);
        let r = {x, y, width, height};
        if (flags & MOVE_CLAMP)
            r = this._clamp(win, r);
        const user = (flags & MOVE_USER) !== 0;
        if (r.width === cur.width && r.height === cur.height) {
            if (r.x !== cur.x || r.y !== cur.y)
                win.move_frame(user, r.x, r.y);
        } else {
            win.move_resize_frame(user, r.x, r.y, r.width, r.height);
        }
        // A move is applied at once (and constrained by mutter: the frame rect is the truth). A new size
        // waits for the client to draw it, so until then the reply is the rectangle asked for (after the
        // clamp); Changed carries the final one.
        const now = win.get_frame_rect();
        const applied = now.width === r.width && now.height === r.height ? rectArray(now) : rectArray(r);
        return new GLib.Variant('((iiii))', [applied]);
    }

    // The bridge's "not responding" state (P2): `false` shows the shell's own
    // CloseDialog for the window, `true` hides it. The dialog's response goes
    // back to the owning process only.
    _setAlive(pid, [tag, alive]) {
        const win = this._find(tag, pid);
        const tracked = this._windows.get(win)?.tracked;
        if (!tracked)
            throw new DBusError(ERR_NO_WINDOW, `no window ${tag} of the calling process`);
        if (alive) {
            if (tracked.dialog)
                tracked.dialog.hide();
            return null;
        }
        if (!tracked.dialog) {
            const dialog = new CloseDialog(win);
            tracked.dialogResponseId = dialog.connect('response', (_d, response) => {
                const t = this._windows.get(win)?.tracked;
                if (t)
                    this._emitTo(t.pid, 'CloseDialogResponse',
                        new GLib.Variant('(su)', [t.tag, response]));
            });
            tracked.dialog = dialog;
        }
        tracked.dialog.show();
        if (global.display.focus_window === win && !this._grabActive)
            tracked.dialog.focus();
        return null;
    }

    // The dialog goes with its window (unmanaging, untrack, disable).
    _dropDialog(win, tracked) {
        if (!tracked.dialog)
            return;
        try {
            tracked.dialog.hide();
        } catch (e) {
            // (the actor may already be gone)
        }
        if (tracked.dialogResponseId)
            tracked.dialog.disconnect(tracked.dialogResponseId);
        tracked.dialogResponseId = 0;
        if (typeof tracked.dialog.destroy === 'function') {
            try {
                tracked.dialog.destroy();
            } catch (e) {
                // (as above)
            }
        }
        tracked.dialog = null;
    }

    // Inside the work area of the monitor the rectangle asked for is (mostly) on, which may be another monitor
    // than the window's now. A rectangle that is exactly a monitor (a borderless "fullscreen" window) stays.
    _clamp(win, r) {
        const display = global.display;
        const rect = new Mtk.Rectangle({x: r.x, y: r.y, width: r.width, height: r.height});
        let monitor = display.get_monitor_index_for_rect(rect);
        if (monitor < 0)
            monitor = win.get_monitor();
        if (monitor < 0)
            return r;
        const geometry = display.get_monitor_geometry(monitor);
        if (geometry.x === r.x && geometry.y === r.y && geometry.width === r.width && geometry.height === r.height)
            return r;
        const wa = win.get_work_area_for_monitor(monitor);
        const width = Math.min(r.width, wa.width);
        const height = Math.min(r.height, wa.height);
        return {
            x: Math.max(wa.x, Math.min(r.x, wa.x + wa.width - width)),
            y: Math.max(wa.y, Math.min(r.y, wa.y + wa.height - height)),
            width,
            height,
        };
    }

    _getState(pid) {
        const out = this._stacked(pid).map((win, stack) => {
            const tracked = this._windows.get(win).tracked;
            const s = this._state(win);
            return [tracked.tag, {
                rect: new GLib.Variant('(iiii)', s.rect),
                monitor: new GLib.Variant('i', s.monitor),
                workspace: new GLib.Variant('i', s.workspace),
                minimized: new GLib.Variant('b', (s.flags & STATE_MINIMIZED) !== 0),
                maximized: new GLib.Variant('b', (s.flags & STATE_MAXIMIZED) !== 0),
                fullscreen: new GLib.Variant('b', (s.flags & STATE_FULLSCREEN) !== 0),
                above: new GLib.Variant('b', (s.flags & STATE_ABOVE) !== 0),
                focused: new GLib.Variant('b', (s.flags & STATE_FOCUSED) !== 0),
                demands_attention: new GLib.Variant('b', win.demands_attention === true),
                user: new GLib.Variant('b', (s.flags & STATE_USER) !== 0),
                shown: new GLib.Variant('b', tracked.shown),
                stack: new GLib.Variant('u', stack),
                flags: new GLib.Variant('u', s.flags),
                serial: new GLib.Variant('u', tracked.serial ?? 0),
                type: new GLib.Variant('u', typeof win.get_window_type === 'function'
                    ? win.get_window_type() : Meta.WindowType.NORMAL),
                skip_taskbar: new GLib.Variant('b', win.skip_taskbar === true),
                opacity: new GLib.Variant('u', tracked.opacity ?? 255),
            }];
        });
        return new GLib.Variant('(a(sa{sv}))', [out]);
    }

    _getMonitors() {
        const display = global.display;
        const workspace = global.workspace_manager.get_active_workspace();
        const primary = display.get_primary_monitor();
        const out = [];
        for (let i = 0; i < display.get_n_monitors(); i++) {
            out.push([i, rectArray(display.get_monitor_geometry(i)),
                rectArray(workspace.get_work_area_for_monitor(i)), display.get_monitor_scale(i), i === primary]);
        }
        return new GLib.Variant('(a(i(iiii)(iiii)db))', [out]);
    }

    // The work area of the active workspace across every monitor (what _NET_WORKAREA is), asked for only when
    // this version of the extension is there ('work-area' in FEATURES).
    _getWorkArea() {
        const ws = global.workspace_manager.get_active_workspace();
        return new GLib.Variant('((iiii))', [rectArray(ws.get_work_area_all_monitors())]);
    }

    // Every workspace the desktop has: its name, its work area across every monitor and on each monitor.
    // The bridge publishes these as the root's _NET_* workspace properties and each window's _NET_WM_DESKTOP.
    _getWorkspaces() {
        const wm = global.workspace_manager;
        const display = global.display;
        const n = wm.get_n_workspaces();
        const out = [];
        for (let i = 0; i < n; i++) {
            const ws = wm.get_workspace_by_index(i);
            const perMonitor = [];
            for (let m = 0; m < display.get_n_monitors(); m++)
                perMonitor.push(rectArray(ws.get_work_area_for_monitor(m)));
            out.push([Meta.prefs_get_workspace_name(i),
                rectArray(ws.get_work_area_all_monitors()), perMonitor]);
        }
        // and whether the active workspace shows the desktop (the root's _NET_SHOWING_DESKTOP)
        return new GLib.Variant('((ia(s(iiii)a(iiii))b))',
            [[wm.get_active_workspace_index(), out, this._showingDesktopNow()]]);
    }

    // The pointer's position, what a status icon's menu needs to open where the user clicked, and
    // whether a button is held, which the bridge does not use (nothing private: whoever can read the
    // pointer of the session they run in can read it from X or from the compositor directly).
    _getPointer() {
        const [x, y, mods] = global.get_pointer();
        return new GLib.Variant('((iib))', [[x, y, (mods & BUTTONS_HELD) !== 0]]);
    }
}
