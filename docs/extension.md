# The window extension (xwlbridge-windows@xwlbridge)

A Wayland app cannot place its own windows or learn where they are. With `-showwindows` each X window is a
Wayland window on the GNOME desktop, so without help:

- an X window that moves or resizes itself (a dock or palette dragged by its own handle, a slide-in panel, an
  animation) moves only inside X, not on the desktop;
- X windows open where GNOME puts them, not where the app asks (session restore, saved layouts);
- the X app does not learn where GNOME put its window, so popups and pointer positions can be off.

`xwlbridge-windows@xwlbridge` is a GNOME Shell extension (GNOME 49 and 50) that gives the bridge this help
through a small D-Bus service. It changes nothing for other windows and does nothing until a bridge asks.

## Install and opt out

`install.sh` installs it into `~/.local/share/gnome-shell/extensions/` and enables it. **GNOME on Wayland loads
a newly installed extension at login only: log out and in once.** Upgrades replace the files in place, and
GNOME runs the new version after the next login; until then `xwlbridge-ctl doctor` warns that GNOME Shell still
runs the old one. If you turned the extension off in the Extensions app, an upgrade keeps it off.

To go without it:

- at install: `./install.sh --no-extension` (removes a copy an earlier install put there), or
- later: `xwlbridge-ctl config set extension off`, then run `install.sh` again.

`extension=off` also tells the bridge not to use the extension where it is running anyway
(`xwlbridge-ctl run` gives the bridge `XWLBRIDGE_WINDOWS_EXTENSION=off`); it turns HiDPI scaling off too
([hidpi.md](hidpi.md#opting-out)). Without the extension, `-showwindows` works, but X windows open where GNOME
puts them, their positions and stacking are not kept in step with the desktop (as in 0.1.2), and most of what the
extension carries out (below) is not there. A window's size still follows both ways, and activation and requests for
attention go through the compositor's `xdg_activation_v1`.
`uninstall.sh` disables and removes it.

`xwlbridge-ctl doctor` reports whether it is installed, enabled and running, and its version. The version (its
`version-name`) is the xwlbridge release that last changed the extension; up to 0.3.0 it was always 1.0. The doctor
compares the one GNOME Shell runs with the installed files, and with the one its own release comes with (an older
copy in your home directory hides the Debian package's). On a GNOME version other than 49 and 50, `install.sh` leaves
it out.

The Debian package installs it system-wide (`/usr/share/gnome-shell/extensions/`), and GNOME runs an extension
only for a user who enabled it. So the service enables it for each user once, at its first start in a GNOME
session (`xwlbridge-ctl run`, which both `xwlbridge-realvnc.service` and `xwlbridge.service` run), and says so in
its log:

- It uses the running shell's own `gnome-extensions enable`, and then reads `org.gnome.shell enabled-extensions`
  back (GNOME answers yes even when its settings did not keep the change). GNOME runs the extension at once when
  it found it at login (the package was installed before this login); otherwise the extension is added to
  `enabled-extensions`, and it runs from the next login.
- It does this only when `extension=auto`, when the GNOME Shell that runs is one the extension is for (by GNOME's
  own `shell-version` rule; on another one, such as Ubuntu 24.04's GNOME 46, the doctor says that GNOME does not
  load it), and when there is no copy of `install.sh`'s in `~/.local/share/gnome-shell/extensions/` (`install.sh`
  enables that one itself). Both copies are looked for where GNOME Shell looks, as `xwlbridge-ctl doctor` does: the
  session's `XDG_DATA_HOME`, then each directory of its `XDG_DATA_DIRS` (the user manager's environment, which
  GNOME Shell gets too).
- It writes a marker, `~/.local/state/xwlbridge/extension-enabled`. From then on the extension is yours to turn on
  and off: turn it off in the Extensions app or with `gnome-extensions disable xwlbridge-windows@xwlbridge`, and it
  stays off. An extension you had turned off before the first start (in `disabled-extensions`) stays off too,
  and the doctor says so already before that start.
- With `extension=off` the service leaves GNOME's settings alone; set it back to `auto`, and the next start enables
  the extension, unless you had turned it off (then it stays off, and the doctor says how to turn it on).
- When GNOME's settings can't be read or written, or did not keep the change (no `gsettings` or dconf), the
  service says so, writes no marker and starts anyway, and the next start tries again. When an administrator has
  locked `enabled-extensions` (a dconf lock: `gsettings writable org.gnome.shell enabled-extensions` says
  `false`), neither the service nor the Extensions app can enable it: each start says so, and so does the doctor.
- A start that is stopped while it enables the extension (a logout, `systemctl --user stop` or `restart`) gives
  the marker back, and one killed outright leaves a marker that says `enabling`; two minutes later that settles
  nothing, so the next start finishes the job, and the doctor reports it as an interrupted first start, not as
  your choice.
- Each call to GNOME is bounded to 5 s, and none of this keeps the bridge from starting. After the first start the
  service only checks the marker.

If remote unlock or this extension stopped working after a gnome-shell crash, GNOME may have turned off all
user extensions: `gsettings get org.gnome.shell disable-user-extensions` shows `true`; set it back to `false`.

## What the bridge does with it

With `-showwindows` (per-window mode; not `-showscreen`) the bridge tags each shown toplevel
`xwlbridge:<display>:<window id>:<show>`, finds the extension on the session bus and checks its version and
features. The show number is new for every toplevel the bridge makes, so a window shown again, or another app's
window that got a just-freed window id, is never taken for the window that had the id before (the desktop may
still be closing that one when the bridge's first calls for the new one arrive). While the extension is there:

- **The X window moves the desktop window.** When an app moves or resizes its own top-level window (its own
  drag loop, an animation, a slide-in panel), the bridge sends `MoveResize` with the clamp to the work area of
  the monitor it moves to (a held-button drag instead gets mutter's user-move constraints, so it can cross
  monitors), coalesced to one per frame (the window's frame callback; at most one per 16 ms for a window that does
  not repaint) and one at a time. If the desktop keeps the window elsewhere (an edge, a size limit, a maximised
  window), the X window is put back there and gets the synthetic ConfigureNotify an X window manager sends
  (ICCCM 4.1.5). During a drag with a button held the X app is in charge; the window moves under the pointer and
  the X pointer is kept where the desktop's pointer is (the bridge works out which of the window's positions each
  pointer event is relative to: from the relative motion for a mouse or touchpad, from the pointer's track for a
  tablet, a VNC or RDP viewer's pointer and touch; a move not answered yet counts where the desktop's last
  replies held the window, so a drag past a screen edge follows too), so the app's drag loop sees the pointer
  where it is.
- **The desktop window moves the X window.** A user's move, tiling, maximising, a monitor change: the X window
  is configured to the same position (the size follows the desktop's configure, as before), with the synthetic
  ConfigureNotify. For a move that keeps the size, the bridge reads the X window's size under a server grab
  between the move and the event, so the event carries the size the window has (no window manager redirects a
  client's own resize here, and GTK resizes itself at a scale change while the desktop moves it): one X round
  trip per desktop move, about 60 a second during a drag, and the grab is released at once.
- **Placement at map.** A window with USPosition, or PPosition other than 0,0, in WM_NORMAL_HINTS opens at that
  position (`SetInitialPosition`); other windows are placed by GNOME and the X window follows. If the pointer is on
  the window before the bridge has heard of its place, which a busy machine can do, the X pointer goes along to the
  same point of it. With a button down on the window, both wait until the button is up. Any other move under a
  resting pointer, a change of the scale or the monitors included, leaves the X pointer where it is on the X screen,
  as on GNOME's own Xwayland.
- **Stacking.** GNOME is the only stacking authority: X's stacking order of the shown windows follows
  `Restacked`, which lists the windows that are not showing (minimised, on another workspace) at the bottom:
  they stay mapped in X, and must not take the pointer of a window above them on the desktop. `Stacking` carries
  the same windows in GNOME's true stack, hidden ones included at their real position, for the root's
  `_NET_CLIENT_LIST_STACKING` (with an extension that has no `stacking` feature that list uses `Restacked`'s
  order, hidden windows first). The window the
  desktop's pointer enters is also raised in X right away (as in 0.1.2), since the desktop's order arrives a
  little later over D-Bus. An app's raise (XRaiseWindow, seen as its window going over windows the desktop has above it)
  is a raise without focus while the app holds the keyboard or its `_NET_WM_USER_TIME` is not older than the
  focused window's (`RaiseIf`, feature `restack`); otherwise it demands attention, as on GNOME's own Xwayland.
  An app's lower (XLowerWindow, or ConfigureWindow Below without a sibling) is carried out by the desktop
  (`Lower`, feature `restack`). A sibling-relative restack that stays in the middle of the shown windows is
  X-internal and sends nothing. An `_NET_ACTIVE_WINDOW` request follows GNOME's own rule
  (`src/core/window.c`, `meta_window_activate_full`): the
  app holding the keyboard activates its own windows at any time; another app's request is honoured when its
  timestamp, translated from X server time with the last input's paired X/compositor times, is not older than
  the last user input desktop-wide. A pager (source indication 2: `xdotool windowactivate`, `wmctrl -a`) is
  trusted like the keyboard's owner. Only a refused request is repeated as attention at most once per 3 s per
  window (the loop guard), and X goes back to the desktop's order. With a native GNOME window holding the
  keyboard, or across applications with a timestamp of 0, the window demands attention instead: the one
  deliberate deviation from mutter's X11 focus-stealing hole. `_NET_WM_STATE_ABOVE` keeps a window above (`SetAbove`), and its transient
  children with it, so a dialog never opens behind its own above parent; as on GNOME's own Xwayland,
  `_NET_WM_STATE_STAYS_ON_TOP` alone does not (mutter has no such atom; Qt writes both), and a TOGGLE of ABOVE
  makes a window above unless it demands attention (mutter's rule). A keep-above or attention the desktop missed
  because it was told before the window reached the desktop (a client that asks for it before its window is
  mapped) is told again when the desktop first reports the window. `_NET_WM_STATE_BELOW` keeps a window under
  every normal window on its workspace, even while focused (`SetBelow`, feature `below`): mutter 50.1 has no
  `make_below`, so the extension emulates mutter's BOTTOM layer by lowering the window when it is raised and on
  a restack, with a loop guard (at most four lowers per window per second); a window that is also above is left
  to the TOP layer, as mutter's ABOVE wins.
- **Attention.** WM_HINTS UrgencyHint or `_NET_WM_STATE_DEMANDS_ATTENTION` -> `SetDemandsAttention`. When
  the window gets the keyboard, the bridge removes `_NET_WM_STATE_DEMANDS_ATTENTION` (EWMH makes that the
  window manager's job). An activation GNOME's rule refuses sets it too, as mutter's refusal
  does; an urgency hint alone does not (mutter keeps urgency apart from the property). GNOME flags only a
  window that is covered, minimised or on another workspace, and decides again at each request, so the bridge
  tells it every refused activation and every `_NET_WM_STATE_DEMANDS_ATTENTION` request, not only the first.
  The extension does not report GNOME's decision, so the property's `_NET_WM_STATE_DEMANDS_ATTENTION` is what
  the bridge told: a window in full view that asked has it, where GNOME's own Xwayland leaves it out, and a
  TOGGLE of ABOVE (which tests it) then removes keep-above from such a window where GNOME's would add it.
- **Always on Top.** The desktop's "Always on Top" on a shown window becomes its `_NET_WM_STATE_ABOVE`, so the
  user's choice also survives the lock screen. `_NET_WM_STATE` is the bridge's, as it is mutter's on GNOME's own
  Xwayland ([no-split.md](no-split.md#limits-of--showwindows)): keep-above and attention are in it once the
  desktop was told them, and stay there while the extension is away (the desktop keeps them). The same holds for
  a window that opened while the extension was away (during the lock screen): the extension that comes back
  reports each window once, before the bridge hears its signals, so when window state syncs again the bridge
  reads `GetState` and takes it as the desktop's first report of each window the extension reported before
  (its `serial` is not 0) and the bridge has no report of; the user's next change on such a window is then the
  user's. A window the extension has not reported yet (`serial` 0: its tag has just arrived) keeps its first
  `Changed` as its first report.
- **Resync.** At start, on `MonitorsChanged` and whenever the extension comes back (the lock screen turns it
  off and on again, as does a shell restart), the bridge reads `GetMonitors` and `GetState` and puts every X
  window where the desktop has it. Replies and signals are put in the desktop's order by their D-Bus message
  serials (they all leave gnome-shell on one connection), so a late reply never undoes a newer report. A
  position report sent after a `MonitorsChanged` waits for `GetMonitors`' answer and is taken at the scale that
  answer brings (X = logical x S, [hidpi.md](hidpi.md#a-live-change-of-scale)). With an extension of 0.3.0, which
  sent `MonitorsChanged` after those reports, a window moved by a scale change is first placed at the old scale
  and then put right by the resync.
- **Layout.** Geometry (positions and sizes both ways, the position a window opens at, X's stacking order, an
  app's XRaiseWindow, and the work area) syncs only while the X screen holds the desktop's monitors one to one (X
  positions are the desktop's, and the pointer reaches only the X screen). With HiDPI off on a scaled desktop, or
  while a fixed-size X screen (Xvfb, after a monitor is plugged in or grows) is smaller than the monitors, window
  positions and sizes keep the 0.1.2 behaviour, and the log says why. Window state does not wait for the layout:
  keep-above, attention, the desktop's Always on Top, `_NET_ACTIVE_WINDOW` (requests, by GNOME's activation rule,
  and the root property) and the keyboard going back to a closed transient's parent need no coordinates, so they
  follow the desktop whenever the extension is there, and `_NET_SUPPORTED` announces them then.

While the extension is not there, window positions, sizes and stacking behave as in 0.1.2, and `_NET_SUPPORTED`
leaves out what only the extension carries out. The log says which:
`window sync with the desktop: extension version 1, ...`, or
`no window sync with the desktop (...): windows keep the 0.1.2 behaviour`; a layout that does not fit is
`no geometry sync with the desktop (...): window positions and sizes keep the 0.1.2 behaviour; window state still
follows the desktop`.

HiDPI scaling is handled by the bridge itself (`Space`, [hidpi.md](hidpi.md)); the extension receives and returns
logical coordinates. An override-redirect X window that is not a popup of a shown window (a splash screen,
notification, dock, OSD, rofi/dmenu) is a borderless xdg_toplevel of its own, and the bridge uses
`SetInitialPositionUnconstrained` where the extension has `or-unconstrained` (else `SetInitialPosition`) for its
X position (GNOME moves a low one at the top edge of the screen down, see that call below),
`SetInitialState` (`above`, `skip_taskbar`, `no_input`, `type`
where `window-type` is there, `restore_rect`/`minimized` where `initial-restore`/`initial-minimized` are
there, and `workspace` -1, on every workspace, where `sticky` or `workspace-requests` is: it waits for the window,
where a `Stick` sent at map reaches an extension that does not know the window yet; `Stick` with an older
extension) and `MoveResize` (when the client moves or resizes it, without the work-area clamp other windows get)
calls for it; `SetNoFocus` (where the extension has `no-focus`) keeps a click from
giving it the keyboard. That needs `initial-position` and `move-resize`; without
them such a window is shown only as a popup, where it touches a shown window of its client.
Workspaces are mirrored (the root's workspace properties and each
window's `_NET_WM_DESKTOP`), and X clients can request them: `_NET_WM_DESKTOP` moves or sticks a window, the root's
`_NET_CURRENT_DESKTOP` switches workspace, `_NET_NUMBER_OF_DESKTOPS` and a client's write of `_NET_DESKTOP_NAMES`
set GNOME's preferences, and a window's pre-map `_NET_WM_DESKTOP`/`_NET_WM_STATE_STICKY` opens it there. Sticky for
ordinary toplevels follows `on_all_workspaces_requested` and is published as `_NET_WM_STATE_STICKY`; minimise is
still the desktop's own. Keep-below is emulated (mutter 50.1 has no
`make_below`); the extension uses the native calls where a later mutter exports them.

The bridge accepts the name `org.xwlbridge.Windows` only from gnome-shell's own connection (the owner of
`org.gnome.Shell`): the name is free while the screen is locked, and another process could take it.

## Security model

- **Only windows the caller created.** A window is reachable only when it is a Wayland toplevel (not an X11
  window of GNOME's own Xwayland, not override-redirect), its Wayland client tagged it with
  `xdg_toplevel_tag_v1`, and the tag starts with `xwlbridge:` (the bridge uses
  `xwlbridge:<display>:<window id>:<show>`, a new show number for every toplevel it makes).
  Windows are found by that tag, never by title, app id or position. Tagging is unprivileged, so any process
  can tag its own windows and then move them, keep them above or raise them, as it could with any X window
  manager hint; what it cannot do is reach another process's windows (below) or take the keyboard from
  another app (`Activate`).
- **Only by the process that owns the window.** Every method that names or lists windows asks the bus for
  the caller's process id (`org.freedesktop.DBus.GetConnectionUnixProcessID`) and serves only windows whose
  Wayland client has the same process id (`Meta.Window.get_pid`). Another process's window, tagged or not,
  answers "no such window", exactly like a tag that does not exist, so a caller cannot even probe for
  other windows. Two bridges on one desktop each see only their own windows.
- **Signals are private.** `Changed`, `Restacked`, `Stacking`, `WindowGone` and `CloseDialogResponse` go only to the
  bus names of the window's own process (unicast), never to the whole bus, and the bridge takes signals only from
  the extension's own bus name. `MonitorsChanged`, `WorkspaceSwitched`, `WorkspacesChanged` and `AppsChanged` name
  no window and go to every caller the extension remembers. Only `Disabling` goes to the whole bus: it says the
  session mode and nothing about a window.
- **No focus stealing.** `Activate` needs the timestamp of the input it follows (0 is refused) and focuses the
  window only while the keyboard is on no window or on one of the caller's own; otherwise the window demands
  attention. A timestamp alone would not do: compositor time is the monotonic clock in ms, easy to make up.
- **Shortcut inhibition is per process.** `SetShortcutsInhibitGrant` serves only the caller's own tagged window
  (pid-scoped like every method). A process can therefore silence GNOME's inhibitor dialog only for windows it
  created, which is no more than any X client can already do on GNOME's own Xwayland with the unprivileged
  `_XWAYLAND_MAY_GRAB_KEYBOARD` announcement; Super+Escape still restores the desktop's shortcuts.
- **Workspace requests.** `ActivateWorkspace`, `SetNumWorkspaces` and `SetWorkspaceNames` change the whole
  session's workspaces, so they are served only to a caller that already tracks a window through the extension
  (an X client's bridge). A random session process that owns no such window is refused (`AccessDenied`).
- **No show-desktop request.** mutter 50.1 exports no way to show or unshow the desktop
  (`meta_workspace_manager_show_desktop` and `_unshow_desktop` are private; the `show-desktop` keybinding's
  handler is built in and cannot be called; `Meta.Workspace` has no such property), so the extension has no
  `ShowDesktop` and does not advertise `show-desktop`. An X client's `_NET_SHOWING_DESKTOP` request on the
  bridge is ignored (logged once), not emulated by minimising every window, which is another state (each
  window minimised, the flag unset, and nothing restores them on unshow). An extension that can would
  advertise `show-desktop` and serve `ShowDesktop(b on, u timestamp)`, gated like `ActivateWorkspace`; the
  bridge sends it `(on, 0)` (0: the current time, as mutter takes it for that message).
- **Nothing else.** `Version`, `VersionName`, `Features`, `GetMonitors`, `GetWorkArea`, `GetWorkspaces` and
  `GetPointer` answer any process of the session: they name no window (the monitor layout is public through GNOME's
  own D-Bus APIs; `GetWorkspaces` has the workspaces' names). Arguments are range-checked; at most 64 callers
  are remembered (4 per process; a process crowds out only its own) and 256 waiting initial positions and
  states (64 per process; each expires after 60 s).
- **Lock screen.** GNOME disables extensions while the screen is locked; the service then goes away and comes
  back at unlock, and the bridge resyncs and tells it again what it keeps itself and has forgotten (opacity,
  skip-taskbar, a window that never takes the keyboard, the shortcuts' grants and the rest;
  `winsync::AfterReturn` lists it). What mutter keeps with the window it is told once: a workspace, or all of
  them, that a window asked for while the extension was away waits for it. An override-redirect window that came
  up meanwhile is shown then. An ordinary window that came up meanwhile is where GNOME put it, not
  where it asked to be. Just before it goes, `Disabling` names the session mode, so a close of
  the bridge's remote-desktop session next to it is known to be a lock, not the local user's Stop. The bridge asks
  mutter first and uses this only when it gets no answer.

**The bridge itself wedged.** The shell's own check-alive pings for the bridge's Wayland windows (also the ones
the extension's `CloseDialog` sends every 5000 ms) are answered by the bridge's ping thread (`reverse.rs`
`Pinger`/`serve_pings`). So a deadlocked reverse thread gets no dialog from GNOME, and the extension's dialog
(`SetAlive`, below) is the bridge telling the shell that one of its X clients does not answer. A hung or stopped
whole bridge process answers no ping and gets mutter's own dialog for its Wayland window: that dialog's Force Quit
kills the bridge and every X app it shows, as there is no smaller unit to kill. The extension's Force Quit never
does: its dialog is not mutter's `window->close_dialog`, so mutter's `meta_window_kill` never runs for it.

**Pings the bridge cannot send.** Alt+Tab, the overview and the dash activate the bridge's Wayland window through
`meta_window_activate`, which the bridge does not see, so those activations do not ping the X window, where on
GNOME's Xwayland `meta_window_activate_full` does. Pointer motion and button presses over the window,
`_NET_ACTIVE_WINDOW` and closes ping it as there. A close by the bridge's header button sends `WM_DELETE_WINDOW`
with time 0 and no ping, as mutter's frames client does for an X window's title-bar button; a close the shell asks
for (`xdg_toplevel.close`: the overview, Alt+F4, a dock) carries the X time of the input that closed it and pings
with it, as `meta_window_delete` does.

## D-Bus API

Session bus, name `org.xwlbridge.Windows`, object `/org/xwlbridge/Windows`, interface `org.xwlbridge.Windows1`.
Rectangles are `(x, y, width, height)` in logical desktop pixels (GNOME's layout coordinates) of the window
geometry: the client area the app draws, without shadows. For Wayland windows that is mutter's frame
rectangle.

| method | |
|---|---|
| `Version() -> u` | API version: 1 |
| `VersionName() -> s` | Which extension runs: the xwlbridge release that last changed it (`0.4.0`), from the running code, not from `metadata.json` (`Features` lists `version-name`; the extension of 0.3.0 and before has neither). `xwlbridge-ctl doctor` compares it with the installed files after an upgrade. |
| `Features() -> as` | `move-resize`, `clamp-work-area`, `initial-position`, `or-unconstrained`, `initial-state`, `initial-restore`, `initial-minimized`, `activate`, `focus`, `raise`, `restack`, `above`, `below`, `demands-attention`, `stick`, `workspace`, `workspace-requests`, `sticky`, `minimize`, `state`, `monitors`, `restacked`, `stacking`, `work-area`, `workspaces`, `pointer`, `map-focus`, `no-focus`, `opacity`, `apps-changed`, `session-mode`, `showing-desktop`, `not-responding`, `version-name`, `maximize-axes` where mutter has `Meta.Window.set_maximize_flags`/`set_unmaximize_flags`, `shortcuts-inhibit` where the extension could take over GNOME Shell's handler for its shortcuts dialog, `hidden` where mutter has `Meta.Window.showing_on_its_workspace`/`located_on_workspace`, `window-type`/`skip-taskbar` where mutter exports `Meta.Window.set_type` and the window-list methods, and `show-desktop-hides` where it also has `Meta.Window.inhibit_mapped` (GNOME 50.1); empty on a mutter without window tags |
| `MoveResize(s tag, i x, i y, i w, i h, u flags) -> (iiii)` | Moves and resizes. `w` or `h` 0 keeps the size. Flags: 1 = clamp into the work area of the monitor the rectangle is (mostly) on (shrinking it to fit; a rectangle that is exactly a monitor is left alone), 2 = user-initiated (mutter's user-action constraints). Returns the rectangle applied: a move is applied at once and the reply is mutter's result; a new size waits for the app to draw it, so the reply is the rectangle asked for after the clamp, and `Changed` carries the final one. A maximized or fullscreen window is not changed; the reply is its rectangle. |
| `SetInitialPosition(s tag, i x, i y)` | Where the window opens. Before the window exists it waits (up to 60 s) and is applied when GNOME first shows it, after GNOME's own placement and before the first frame is drawn, so the window appears there without a jump. For a window already shown, it moves it now. |
| `SetInitialPositionUnconstrained(s tag, i x, i y)` | The same, as a user move (`Meta.Window.move_frame(true, x, y)`): mutter then lets the window's top edge leave the work area, but still keeps a quarter of its height, at least 10 and at most 75 pixels, inside it (`constrain_partially_onscreen`, which makes no exception for a user move). Under GNOME's top bar of 32 pixels an override-redirect window asked for at 0,0 is shown there when it is at least 42 pixels high, and lower down when it is not: one of 19 pixels (dmenu) at y 23. The part under the top bar is hidden behind it. On GNOME's own Xwayland each of them is at 0,0, in front of the top bar. The bridge uses it for override-redirect toplevels when `Features` lists `or-unconstrained`; without the feature the plain call keeps them just below the top bar. |
| `SetInitialState(s tag, a{sv} state)` | The window's state at map, so it is in force from its first frame (as mutter applies an X window's initial state at manage). Before the window exists it waits (up to 60 s) and is applied when its tag is seen, before GNOME first shows it; for a window already shown it is applied now. Keys: `above` (b) makes it / stops it being always on top; `attention` (b) sets / clears GNOME's "is ready" attention; `type` (u) gives it the type mutter would see for the X window (1 UTILITY, 2 TOOLBAR, 3 SPLASHSCREEN, 4 DIALOG; 0 or an unknown value is no change), applied with `Meta.Window.set_type` as `meta_window_type_changed`, so mutter's focus-on-map, layer and stacking rules follow; `skip_taskbar` (b) hides it from / shows it in the window list (`hide_from_window_list`/`show_in_window_list`); `user_time` (u) is the window's `_NET_WM_USER_TIME` in compositor time (0: explicitly no focus on map) and `no_input` (b) says its `WM_HINTS` input is false and it has no `WM_TAKE_FOCUS`; `restore_rect` (iiii, desktop logical x, y, width, height) is the frame rectangle the window's first unmaximise restores to, saved for the window that maps maximised (a move before map is deferred by mutter until after the bridge's own `set_maximized`, so the extension places it on the first unmaximise instead; a window already shown and maximised is told once and gets the same fallback; the extension keeps the rectangle on the window while it is off, as behind the lock screen); `maximize_axes` (u) maximises the `Meta.MaximizeFlags` axes (1 horizontal, 2 vertical; the bridge sends it for one axis only, both axes go through `xdg_toplevel.set_maximized` before the initial commit; 3 is accepted) before the first frame, so a pre-map one-axis maximise is carried out as mutter does: the window is first put at `restore_rect` (else at its waiting initial position), as mutter places no window maximised on an axis and the free axis keeps the X window's coordinate, so every configure mutter sends carries that position; the bridge holds the window's first buffer commit until a configure that carries the axis (TILED_TOP and TILED_BOTTOM for vertical, TILED_LEFT and TILED_RIGHT for horizontal) arrives, at most 500 ms (then it shows the window at its own size), so the first frame is already the tiled rectangle and the client's own size is never painted first; `minimized` (b) minimises it before its first frame is shown (it calls `Meta.Window.minimize()` at track time, which mutter accepts for an unmapped toplevel, and again on the first `shown` if needed), so it paints no frame and its first `Changed` already has the minimized flag; `workspace` (i) is the index it opens on (`_NET_WM_DESKTOP`, read once at manage), or -1 for all workspaces (a pre-map `_NET_WM_DESKTOP` 0xFFFFFFFF or `_NET_WM_STATE_STICKY`, applied with `Meta.Window.change_workspace_by_index`/`stick` before its first show). `Features` lists these as `initial-restore`, `maximize-axes`, `initial-minimized`, `workspace-requests` and `sticky`. On the first show after the state was applied, a `no_input` window, or one whose `user_time` is 0 or older than the previously focused window's user time, gives the keyboard back to that window (as GNOME's own Xwayland's focus-on-map rule does), raises it above the new window when they overlap, and makes the new window demand attention for the user-time cases; a window whose `type` the extension set to UTILITY, TOOLBAR or SPLASHSCREEN is left to mutter's own rule (`Features` lists the map-focus rule as `map-focus`). Keys this version does not know are ignored, and so is a known key with the wrong type or an unknown type value, so later keys need no version bump. |
| `SetMaximized(s tag, u axes, b on)` | Maximises (`on` true) or unmaximises the `Meta.MaximizeFlags` axes (1 horizontal, 2 vertical, 3 both) after map, each axis on its own as mutter's `_NET_WM_STATE` handler does (window-x11.c:3341-3352): the window is raised first when raise-on-click is set (`Meta.prefs_get_raise_on_click()`, GNOME's default), and a maximise of a window that cannot be maximised (`can_maximize()` false) unmaximises those axes instead. Before the window's first show a maximise first puts it at its waiting initial position (`SetInitialPosition`), as the initial `maximize_axes` does. For the caller's own tag whose window is not there yet, it changes the waiting `SetInitialState`'s `maximize_axes` when there is one (the request then applies with it, in order; no axis left drops the key and its `restore_rect`), and is `NoSuchWindow` otherwise. It returns once the change is made: mutter sends the window's configures for it before the reply (the bridge ends its first-frame hold on that reply and one Wayland roundtrip after it). Its effect shows in the next `Changed`'s 256/512 bits. `Features` lists `maximize-axes`. |
| `SetSkipTaskbar(s tag, b)` | Hides the window from / shows it in the window list (Alt+Tab, the dash, the app menu), as `skip_taskbar`; `Features` lists `skip-taskbar` where mutter has the method. The bridge tells it again for every window when the extension comes back (mutter keeps the exemption on the window, a new extension does not know it). |
| `SetShowDesktopHides(s tag, b hides)` | Whether showing the desktop (Super+D) hides the window on GNOME's own Xwayland. mutter leaves a window shown with the desktop when it counts as a desktop component (`is_desktop_or_dock_foreach`, `core/window.c`: a DESKTOP, a DOCK, or a window hidden from the window list), asking the window's transient ancestors when it has any and the window itself only when it has none (`meta_window_foreach_ancestor` overwrites the window's own answer). GNOME's own Xwayland hides no X window from the window list, so there only DESKTOP and DOCK windows and their transients stay; here a skip-taskbar window with no parent (a `_NET_WM_STATE_SKIP_TASKBAR` window, a splash screen, a palette of an app with no main window shown) and its transients would stay too. The bridge sends `hides` for every shown toplevel at map, when a type or `WM_TRANSIENT_FOR` change changes it, and again when the extension comes back: true unless the X window or its X ancestors are a DESKTOP or a DOCK as mutter asks them, false for an override-redirect window (show desktop recalculates managed windows only). While the window's workspace shows the desktop (mutter keeps one flag per workspace; the extension follows each: a switch keeps them, as for `GetWorkspaces`) and the window-list exemption is all that keeps it shown, the extension hides it with `Meta.Window.inhibit_mapped`: mutter hides it in the same calc-showing pass as the others (measured within 1.5 ms of the same window on GNOME's own Xwayland), not minimised, and it is not showing on its workspace (`_NET_WM_STATE_HIDDEN` and Iconic on the engine display); Alt+Tab and the dash are unchanged. The unshow, a switch to a workspace that does not show the desktop (for a window on all workspaces), a move to one, leaving the caller and a disable give the inhibit back. Activating such a window leaves show-desktop mode as mutter does for it on GNOME's own Xwayland, minimising the rest of the workspace and restoring the window's ancestors (`meta_window_activate_full`): for `Activate`, the windows mutter asks are back in the window list for the activation itself and hidden from it again as soon as mutter has acted (no main-loop turn between); the shell's own activation (a notification or another `Main.activateWindow`: `meta_window_activate`, which keeps the mode and does not focus a hidden window; a dash click activates a window that is in the window list, never one of these) is told by the user time mutter gives the window and redone that way, once, before the next frame, so the desktop unshows about 3 ms later than on GNOME's own Xwayland (measured by the suite). What the bridge told is kept on the window across a disable (the lock screen), so the windows are hidden again as the extension comes back, before the next frame and before the bridge tells it again, whichever windows are on the workspace: with no ordinary one there, the extension reads the workspace's flag off one of these windows (see `GetWorkspaces`). Still open: a window that maps while the desktop is shown leaves show-desktop mode here even when it is a desktop component on GNOME's own Xwayland (a dock's or the desktop's dialog, a dock): mutter decides when the toplevel is created, before its parent and tag are known, so the rest of the workspace is minimised and the desktop unshown, where GNOME's own Xwayland keeps the mode (measured by the suite, not checked). Before the window exists it waits (up to 60 s) like the other calls; `Features` lists `show-desktop-hides`. |
| `SetNoFocus(s tag, b on)` | Marks the window as never focusable (an on-screen keyboard whose `WM_HINTS` input is false and which has no `WM_TAKE_FOCUS`, or an override-redirect toplevel), so a click may raise it but leaves the keyboard where it was, as on GNOME's own Xwayland. While on, when GNOME makes it the focus window and a previously focused window exists that is not itself no-focus, is still managed and is not minimised, the extension focuses that window again at once (no raise, no activate; mutter's focus of a non-focusable window leaves the old focus). A window that opened while the extension was off and has the focus gives it to the window used last before it. During a grab (moving or resizing the no-focus window) the focus is left until `grab-op-end`, then restored. Before the window exists it waits (up to 60 s) and is applied when its tag is seen, before GNOME first shows it; `Features` lists `no-focus`. |
| `SetShortcutsInhibitGrant(s tag, b granted)` | Says that the window's own process grants its X keyboard grabs silent shortcut inhibition (`granted` true), or revokes that (`false`), so GNOME shows no "Allow inhibiting shortcuts" dialog where its own Xwayland shows none. Only the caller's own tagged window is served; before the window exists it waits (up to 60 s) like the other calls, and the grant is dropped with the window. The bridge tells the window's mutter verdict ahead of the grab (`Features` lists `shortcuts-inhibit`); the extension auto-allows the inhibitor only for such a window and shows GNOME's dialog for every other one. `SetShortcutsInhibitGrant` for another process's tag answers `NoSuchWindow`. |
| `SetOpacity(s tag, y opacity)` | Sets the window's opacity as mutter's 8-bit value (`_NET_WM_WINDOW_OPACITY`, 255 opaque). Every child of the window actor except the fullscreen black background gets the opacity and `Clutter.OffscreenRedirect.AUTOMATIC_FOR_OPACITY`, so the bridge's header and the client's content blend as one, as mutter blends an X window's surface; a map, minimise or restore animation's `effects-completed` reapplies it, and it is reset to 255 when the window leaves the caller. 0-255 (`y`); before the window exists it waits (up to 60 s) like the other calls. `Features` lists `opacity`. |
| `Activate(s tag, u timestamp)` | Raises, focuses and switches to the window's workspace, if the keyboard is on no window or on one of the caller's; otherwise the window demands attention. `timestamp` is compositor time in ms (the time of the input event that led to it, e.g. a `wl_pointer`/`wl_keyboard` event); 0 is refused (`InvalidArgs`). GNOME's focus-stealing prevention applies to old timestamps. While the desktop is shown it leaves show-desktop mode as on GNOME's own Xwayland (`SetShowDesktopHides`). |
| `Focus(s tag, u timestamp)` | Moves the keyboard to the window without raising it, only if the keyboard is on no window or on one of the caller's; otherwise nothing (a focus move is not an activation, so it does not demand attention). `timestamp` is as for `Activate`; 0 is refused (`InvalidArgs`). The bridge uses it when an X client's `XSetInputFocus` moves between its own shown windows (feature `focus`). A focus is no activation: a window hidden with the desktop (`SetShowDesktopHides`) takes the keyboard and show-desktop mode stays, as an X client's `XSetInputFocus` of its hidden window does on GNOME's own Xwayland (mutter keeps a hidden X window mapped). |
| `Raise(s tag)` | Raises within its layer. |
| `RaiseIf(s tag, u timestamp)` | Raises within its layer only while the caller's process has the keyboard, or `timestamp` (the window's `_NET_WM_USER_TIME` in compositor time) is not older than the focused window's user time; otherwise nothing. Mutter's X11 ConfigureRequest rule; the bridge uses it for an X app's raise without focus (feature `restack`). |
| `Lower(s tag)` | Lowers within its layer. The bridge uses it when an X app lowers its shown toplevel (feature `restack`). |
| `SetAbove(s tag, b)` | Always on top on / off. |
| `SetBelow(s tag, b)` | Keep below on / off: the window stays under every normal window on its workspace, even while focused, as mutter's BOTTOM layer. Before the window exists it waits (up to 60 s) like the other calls. mutter 50.1 has no `make_below`, so the extension lowers the window when it is raised (at once, in the `raised` handler) and on a restack; a loop guard lowers at most four times per window per second. ABOVE wins when both are set: such a window is left to the TOP layer. `Features` lists `below`. |
| `SetDemandsAttention(s tag, b)` | GNOME's "is ready" attention on / off. |
| `Stick(s tag, b)` | On all workspaces on / off. The extension records it as the window's requested sticky (`on_all_workspaces_requested`): `_NET_WM_STATE_STICKY` follows it, while a window that is on all workspaces only because it is on a secondary monitor with workspaces only on the primary gets `_NET_WM_DESKTOP` 0xFFFFFFFF but no STICKY. |
| `SetWorkspace(s tag, i index)` | Moves it to that workspace (0-based; an index that does not exist is an error) and clears its sticky request, as mutter's `change_workspace` does. |
| `ActivateWorkspace(i index, u timestamp)` | Switches to that workspace, as mutter's root `_NET_CURRENT_DESKTOP` client message does (`timestamp` is the message's X time, 0 becoming the current time; an index that does not exist is ignored). Refused (`AccessDenied`) to a caller that tracks no window through the extension. `Features` lists `workspace-requests`. |
| `SetNumWorkspaces(i count)` | Sets `org.gnome.desktop.wm.preferences num-workspaces`, the preference mutter's root `_NET_NUMBER_OF_DESKTOPS` message sets (1-36; meaningful with static workspaces). Refused to a caller that tracks no window. `Features` lists `workspace-requests`. |
| `SetWorkspaceNames(as names)` | Sets `org.gnome.desktop.wm.preferences workspace-names`, as a client's write of the root's `_NET_DESKTOP_NAMES` does; the mirror then republishes GNOME's names. Refused to a caller that tracks no window. `Features` lists `workspace-requests`. |
| `Minimize(s tag, b)` | Minimize / restore. |
| `SetAlive(s tag, b alive)` | The bridge's check-alive state for an X window: `false` shows the shell's own `CloseDialog` (`resource:///org/gnome/shell/ui/closeDialog.js`, the dialog GNOME shows for an X window on its own Xwayland) on the caller's window and gives it the keyboard if the window has the focus and no window drag runs; called while the dialog is shown, it only does the latter, as mutter does when a ping times out under a shown dialog. `true` hides it. The dialog is made once per window, its `response` is sent back as `CloseDialogResponse`, it takes the keyboard whenever the window is focused while it is shown, and untracking the window or disabling the extension hides and drops it. The bridge pings an X window whose `WM_PROTOCOLS` lists `_NET_WM_PING` as mutter does (a ClientMessage `[_NET_WM_PING, serial, 0, 0, 0]`, one in flight, the pong on the root matched on its serial): on pointer motion over its content or frame (more than 400 motions while a ping is in flight make it not alive before the timeout, with no dialog yet), a button press on it, `_NET_ACTIVE_WINDOW` and a close, and every 5000 ms from the dialog's show while it is up; never an override-redirect window. `org.gnome.mutter check-alive-timeout` is the deadline (read live: a new value is for the next ping, 0 sends none). A window that is not alive gets no pointer input (the bridge acts as on `wl_pointer.leave`) and the desktop's default cursor, and no keys while its dialog is shown; when it answers it is entered again at the pointer. Force Quit kills only the X client's own process (X-Resource's local client pid), falling back to `XKillClient` when there is no pid or the kill fails; never pid 1, the bridge, its engine server or one of the bridge's own X connections. `Features` lists `not-responding`; without it nothing is pinged. |
| `GetState() -> a(sa{sv})` | The caller's tagged windows, bottom to top: tag and `rect (iiii)`, `monitor i`, `workspace i` (-1 = all), `minimized b`, `maximized b`, `fullscreen b`, `above b`, `focused b`, `demands_attention b`, `user b` (a user grab is active), `shown b`, `stack u` (0 = bottom), `flags u`, `serial u` (as in `Changed`), `type u` (mutter's `MetaWindowType`), `skip_taskbar b` and `opacity u` (mutter's 8-bit value, 255 opaque). |
| `GetMonitors() -> a(i(iiii)(iiii)db)` | Per monitor: index, geometry, work area (without panels), scale, primary. |
| `GetWorkArea() -> (iiii)` | The active workspace's work area across every monitor (`Features` lists `work-area`). The bridge publishes it as the root's `_NET_WORKAREA` when the extension has no `workspaces`. |
| `GetWorkspaces() -> (ia(s(iiii)a(iiii))b)` | The active workspace index, per workspace its name (`Meta.prefs_get_workspace_name`), work area across every monitor and work area on each monitor (`Features` lists `workspaces`), and whether the active workspace shows the desktop (`showing-desktop`; an extension without that feature answers `(ia(s(iiii)a(iiii)))`, without the flag, which the bridge reads too). The bridge publishes these as `_NET_NUMBER_OF_DESKTOPS`, `_NET_CURRENT_DESKTOP` (from the first active-workspace change, as mutter leaves it unset at start), `_NET_DESKTOP_NAMES`, `_NET_DESKTOP_GEOMETRY`, `_NET_DESKTOP_VIEWPORT`, one `_NET_WORKAREA` rectangle per workspace and `_GTK_WORKAREAS_D<i>` per workspace; all of them are in `_NET_SUPPORTED` while the feature is there, the work areas (and their properties) only while the geometry syncs (Layout, above). mutter keeps the show-desktop flag private (`MetaWorkspace.showing_desktop`): the extension reads it off a witness, a NORMAL window on the active workspace with no transient parent, not skipping the taskbar, not minimised and not mapped-inhibited, which is not showing on its workspace exactly while the workspace shows the desktop; with no such window it follows `Meta.WorkspaceManager::showing-desktop-changed`, which mutter emits exactly when the active workspace's flag changes (a show, an unshow, a switch between workspaces whose flags differ). To follow it the extension must know the flag once. When it is enabled (after the lock screen, say) with no witness on a workspace, it reads the flag off one of the bridge's own windows that it hides from the window list (conky, a dock, a palette on its own): mutter keeps such a window shown only for that, so the extension puts it back in the list for the question and hides it again at once (as a UTILITY meanwhile, so its skip-taskbar and with it the dash and Alt+Tab do not change). Where neither is there (an empty workspace, minimised windows only), the flag is what it was when the extension was disabled, kept on the `Meta.Workspace`, until the first window that tells it: a flag that changed meanwhile (Super+D, a window that opened behind the lock screen) can be told wrong until then, as a rule with no window of the bridge there to show or hide by it. The bridge publishes the flag as the root's `_NET_SHOWING_DESKTOP` (written only when it changes, as mutter writes it only on that signal; in `_NET_SUPPORTED` while `showing-desktop` is there). Which windows the desktop hides then is `SetShowDesktopHides`'s. |
| `GetPointer() -> (iib)` | The pointer's position (`Features` lists `pointer`), and whether a button is held (the bridge does not use it). The session's status icons use it to open an X app's own menu where the menu was clicked. |

| signal | |
|---|---|
| `Changed(s tag, (iiii) rect, i monitor, i workspace, u flags, u serial)` | The window moved, was resized or changed state. Flags: 1 = a user grab (interactive move or resize) is active on it, 2 minimized, 4 maximized, 8 fullscreen, 16 above, 32 focused, 64 hidden (not showing on its workspace: minimised, its parent minimised, or the desktop shown; a window that is only on another workspace does not have it; `hidden` feature), 128 visible (showing on its own, active workspace; `hidden` feature), 256 maximised horizontally and 512 maximised vertically (GNOME's left/right half tile sets 512 only: mutter tiles a side half on the vertical axis; `maximize-axes` feature), 1024 sticky (on all workspaces by request; `sticky` feature). Changes are coalesced (one per window per main-loop turn, only when something differs); `serial` grows with every `Changed`. Sent from the first show on, and for a window minimised before it is ever shown (an X window that asked for HIDDEN before map). |
| `Restacked(as tags)` | The stacking order of the caller's windows changed (bottom to top; windows that are not showing - minimised, on another workspace - first). |
| `Stacking(as tags)` | The caller's windows in GNOME's true stacking order, bottom to top, hidden windows at their real position (the root's `_NET_CLIENT_LIST_STACKING`). |
| `MonitorsChanged()` | Monitors or work areas changed: call `GetMonitors`. It comes before the `Changed` of the windows the change moved (the same main-loop turn's signals), so a `Changed` after it is in the new layout. |
| `WorkspaceSwitched()` | Another workspace became active (`workspaces` feature). It comes before that switch's `WorkspacesChanged`; the bridge publishes `_NET_CURRENT_DESKTOP` from then on, as mutter leaves it unset until the first switch. |
| `WorkspacesChanged()` | A workspace was added, removed or reordered, another one became active, the workspace names changed, work areas changed, or the active workspace started or stopped showing the desktop (`showing-desktop`): call `GetWorkspaces` (`workspaces` feature). A show-desktop change also reports every tracked window again (its HIDDEN/VISIBLE bits) and the stacking order. Coalesced like `MonitorsChanged`; after a removal or reorder every tracked window is also reported again. |
| `AppsChanged()` | GNOME Shell rescanned its application directories (`Shell.AppSystem`'s `installed-changed`), for example because a generated `.desktop` entry was picked up. The bridge sends the app id of each shown window whose entry is generated, or that matched no installed app, so `Shell.WindowTracker` does not keep a fallback app. Coalesced to at most one signal per 500 ms (`Features` lists `apps-changed`). |
| `Disabling(s mode)` | The extension is being disabled, with `Main.sessionMode.currentMode` (`unlock-dialog` or `lock-screen` on a lock). Emitted before it unowns its name, so a screen lock can be told from the local user's Stop at once (`Features` lists `session-mode`). The bridge uses it only when mutter doesn't say which of the two it was. |
| `WindowGone(s tag)` | The window was closed or lost its tag. |
| `CloseDialogResponse(s tag, u response)` | The shell's "not responding" dialog answered for the window, and hid itself: `0` WAIT, `1` FORCE_CLOSE (`Meta.CloseDialogResponse`). Sent only to the window's owner (`not-responding` feature). The bridge takes it only while it shows a dialog for that window, so a stale answer (after a pong, an extension restart, or for an XID a new client took) kills nothing. WAIT shows the dialog again `check-alive-timeout` ms later if the window still does not answer (an armed re-show is kept, and a ping still in flight shows it at its own timeout), as mutter's `meta_window_ensure_close_dialog_timeout`. FORCE_CLOSE kills that X client alone. |

Errors: `org.freedesktop.DBus.Error.InvalidArgs` (a tag without the `xwlbridge:` prefix, an out-of-range
position, size or workspace), `org.xwlbridge.Windows1.Error.NoSuchWindow` (no such window of the caller),
`org.freedesktop.DBus.Error.AccessDenied` (the bus could not name the caller's process, or a workspace request of
a caller that tracks no window), `org.freedesktop.DBus.Error.Failed` (the extension was turned off meanwhile).

**Receiving signals.** The extension sends signals to the bus names that have called it (any method but
`Version`, `VersionName` and `Features`). A client subscribes to the signals (a match rule on the sender
`org.xwlbridge.Windows`) and then calls `GetState()` for a full picture. When the name's owner changes (GNOME restarted,
the screen was locked and unlocked, the extension was turned off and on), the client does the same again:
the new instance knows nothing of earlier callers.

Unknown flag bits are ignored, so later versions can add flags without breaking callers.

## Tested

`contrib/gnome-shell/tests/run_windows_ext.sh` runs the extension in a real, headless gnome-shell 50.1 with two
virtual monitors, in a scratch session (container or VM; it refuses to run inside a desktop session), with a
Wayland client that tags its toplevels and calls the API from the same process: every method, the clamp, the
initial position (the first painted frame is at the asked position: checked with a paint probe), the process
and tag checks from other processes, unicast signals, stacking, window removal, disable/enable as on the
lock screen, including a window minimized across it, one that opened meanwhile and never takes the keyboard, and the
place a maximised one is restored to, a window that goes under its "not responding" dialog, and a monitor's scale going
up and back, after which `MonitorsChanged` must come before the `Changed` of the window it moved (215 checks; only the scale-up row tells
the orders apart, since at the scale-down the window's `Changed` comes in a later main-loop turn anyway). A
part of it (alone: `run_windows_ext.sh showdesktop`) turns the extension off and on around Super+D (real key input) on a
workspace with no ordinary window: the bridge's windows must be hidden exactly while mutter hides a window of the
same kind that the extension does not know, with only minimised windows, a skip-taskbar window or an empty
workspace there and the desktop shown or unshown while the extension was away, and an activation that cannot leave
show-desktop mode is not repeated. `run_windows_ext.sh pointer` runs the pointer's position and held button alone.
Another part (`run_windows_ext.sh enables`) turns the extension off and on 120 times, each time with a garbage collection,
and every method must answer after each. `contrib/gnome-shell/tests/run_install_flow.sh`
runs a release bundle's `install.sh`, then GNOME Shell ("the next login": the extension loads by itself),
`xwlbridge-ctl doctor` and `uninstall.sh` (the running shell stops the extension; files and settings entries
are gone); with `OLD_EXT=dir`, an earlier release's extension, also an upgrade while that one runs, and the doctor
before and after the next login. `contrib/gnome-shell/tests/run_deb_flow.sh PACKAGE.deb [BUNDLE_DIR]` (as root, in a disposable
container only: it installs the package and adds users) installs the Debian package and runs the service's start
(`xwlbridge-ctl run`, with `-showwindows`) for fresh users, each in a scratch session with a real headless GNOME
Shell: enabled at the first start and running without a new login, the bridge started right after finds it, a
later disable kept across starts and logins, `extension=off` and back, the RealVNC service's start, a user of
`install.sh` left to `install.sh`, an administrator's dconf lock on `enabled-extensions` (said at the start and by
the doctor, nothing settled; lifted during the session, the next start enables it at once), and the package
installed during a session (enabled for the next login). `packaging/tests/test_ctl.sh` covers the installer's
and the service's choices with fakes (opt-out, upgrades, a user who turned the extension off, GNOME versions and
the doctor on a GNOME Shell the extension is not for, no running shell, settings that cannot be read or written
or do not keep the change, an extension older than the installed one, a lock, a shell that does not answer or writes late, a start stopped or killed while
it enables it, two starts at once, GNOME's `$XDG_DATA_DIRS` search path, the session's and not the starting
process's).
Not covered here: a real user drag (the `user` flag).

The bridge's side: `src/xvfb/winsync.rs` unit-tests the sync's decisions,
`contrib/gnome-shell/tests/run_workspaces.sh BRIDGE` compares the workspace root properties,
`_NET_SUPPORTED`'s workspace atoms and `_NET_WM_DESKTOP` on the bridge and GNOME's own Xwayland across a
workspace add, move, switch (including non-zero static workspaces) and rename. `contrib/gnome-shell/tests/run_workspace_requests.sh BRIDGE`
does the same for the requests: `_NET_WM_DESKTOP` moves, root switches, count and name writes, sticky
add/remove/toggle, and a client mapping with an initial `_NET_WM_DESKTOP` sampled every ~16 ms on both displays.
`contrib/gnome-shell/tests/run_show_desktop.sh BRIDGE` compares the root's `_NET_SHOWING_DESKTOP` and each
window's `_NET_WM_STATE_HIDDEN` and `WM_STATE` on both displays across Super+D (real key input through
`ct_input.py`), a switch between workspaces whose flags differ, an X client's `_NET_SHOWING_DESKTOP` on GNOME's own
Xwayland, the same message on the bridge (ignored, logged once, no window minimised) and the extension turned off
and on while the desktop is shown; a watcher on both displays checks that the bridge writes the root property
exactly when mutter does and prints its delay; the probe also prints what mutter and gnome-shell expose for
showing the desktop. At each step the same windows of every kind (`sd_clients.py`: an app's main window, its
transient dialog, UTILITY palette, TOOLBAR and MENU, a SPLASHSCREEN, a `_NET_WM_STATE_SKIP_TASKBAR` window and its
dialog, a UTILITY of a client with no main window, a DOCK on every workspace and its dialog, an override-redirect
window) must have the same `_NET_WM_STATE_HIDDEN`, `WM_STATE` and visibility on the desktop on both, and GNOME's
own Xwayland's must be what mutter's source says; the probe times each window's actor shown and hidden on both
(the bridge's kept-hidden windows change in the same frame as GNOME's own Xwayland's). The extension also comes
back once with the bridge stopped: the windows it keeps hidden must be hidden as GNOME's own Xwayland's; and once
with every ordinary window on both displays minimised, after which, and after the next Super+D, the windows must be
as GNOME's own Xwayland's too. Then,
GNOME's own Xwayland's first and then the bridge's, windows are activated while the desktop is shown: the dock
client's skip-taskbar window through the client's `_NET_ACTIVE_WINDOW`, the skip-taskbar window's dialog and the
main window's dialog through the shell's own activation, and the dock client's own `XSetInputFocus` of its hidden
window: each side's windows, root property, keyboard and the shell's minimise/restore effects after its own
activation must be the other side's after its own, and the keyboard may be on no window GNOME's own Xwayland hides
while the desktop is shown. Last, a dock's new dialog is mapped while the desktop is shown and the result printed
on both (a known difference, not checked).
`contrib/gnome-shell/tests/run_bridge_sync.sh BRIDGE [sync|sync-nodecorations|off|nofit|state|primary]` runs a bridge
binary with `-showwindows` against this extension in a scratch headless gnome-shell (xlogo and xeyes moved, resized,
raised and flagged from the X side, and from the desktop by a probe extension): the frame around each window
(measured on both sides and checked against the `_NET_FRAME_EXTENTS` the bridge declares), placement at map,
self-moves and the clamp, desktop moves, an animation's coalescing, a self-resize, stacking both ways, raise gating,
keep-above, the extension going and coming back (as at the lock screen) and maximise; `sync` runs with
the bridge's decorations (39 checks), `sync-nodecorations` with `-nodecorations` (38 checks); `off` checks the 0.1.2 behaviour with
`XWLBRIDGE_WINDOWS_EXTENSION=off`, and that without the extension `_NET_WM_STATE_FOCUSED` follows the desktop's
focus, a window maximised before map opens maximised with its pre-map state replaced at map, and shown windows
carry ICCCM `WM_STATE`, with the pre-map cases below that need no extension (30 checks); `nofit` runs the bridge on Xvfb and then plugs a second monitor in,
so the layout no longer fits the X screen: positions keep the 0.1.2 behaviour and the work areas leave the root while
`_NET_SUPPORTED`, `_NET_ACTIVE_WINDOW`, urgency, demands-attention and keep-above still go both ways and the
workspaces follow the desktop, also after the extension went away and came back, and on a window that opened
meanwhile; when the monitor goes, the work areas are back (29 checks); `state` checks that each window's `_NET_WM_STATE` is the bridge's, as mutter's is
on GNOME's own Xwayland: FOCUSED follows the desktop's focus, a client's own write after map, HIDDEN and
STAYS_ON_TOP requests change nothing, a desktop minimise/restore reaches X as WM_STATE Iconic/Normal with
_NET_WM_STATE_HIDDEN set/cleared, mutter's toggle rule and order, a pre-map state read once (keep-above kept,
SHADED and STAYS_ON_TOP dropped), a window maximised before map that opens maximised (the desktop's first frame
of it is already the maximised one) and is restored to its own size, `WM_STATE` Normal while a window is shown
and Withdrawn with its `_NET_WM_STATE` deleted on withdraw, a client that waits for a window manager's
`WM_STATE`, a pre-map HIDDEN window minimised before it is shown, a GTK 3 window (`gtk3_state_probe.py`) and,
where PyQt6 is installed, a Qt window (`qt_state_probe.py`) maximised before show that open maximised and never
read their maximise back as undone (and GTK's goes `:backdrop` while unfocused), an SDL 2-style pre-map
fullscreen that opens fullscreen and is kept for the mode emulation, a window maximised before map whose client
restores it right after the map (it ends at its own size), one that opens fullscreen and maximised (FULLSCREEN in
every property value written until the client leaves fullscreen, then maximised at the work area's size, then
restored to its own size), a bordered one restored to its outer size, a pre-map fullscreen left right after the
map (FULLSCREEN never written back), a window maximised before map whose client asks for fullscreen right after
the map and a maximise and a fullscreen asked back to back at run time (FULLSCREEN in every value written after
the request, as on mutter, which carries a fullscreen request out at once), a maximise and restore asked back to
back, a refused activation and a client's
`_NET_WM_STATE_DEMANDS_ATTENTION` request that GNOME flags once the window is covered (first in full view, then
again), a keep-below window staying under a normal one while focused and its lower loop guard, and after the
extension went away and came back a keep-above two clients removed meanwhile (told once, with no flap) and the
user's next Always on Top change, also on a window that opened while it was away, what else windows asked for or needed
meanwhile (all workspaces, an override-redirect window that came up, one that never takes the keyboard), a program's raise
and lower of its window under the pointer, and a drag from 3 px outside a
framed bridge window's visible frame starting a resize, as it does next to a native GTK 4 window (210 checks on
Xvnc); `primary` starts the shell with two virtual monitors
(`--virtual-monitor 1280x800 --virtual-monitor 1024x768`), flips the desktop primary Meta-0 -> Meta-1 -> Meta-0 ->
Meta-1 through `org.gnome.Mutter.DisplayConfig` (`primary_flip.py`: `GetCurrentState`, then `ApplyMonitorsConfig`
method 1 with only the primary flag moved, checked against the extension's `GetMonitors`), and after each flip
checks within 3 s - printing how long it took - that X's RandR primary (`GetOutputPrimary` on Xvnc; the primary
RandR 1.5 monitor on Xvfb) is the output at the desktop primary monitor's rectangle (`primary_x.py`), then on Xvnc that
a client's own `xrandr --primary` stays until the desktop's next change; `ENGINE=xvnc`
(default) or `ENGINE=xvfb` picks the engine. `contrib/gnome-shell/tests/run_ct_input.sh` proves real input in the
headless shell through RemoteDesktop's `ConnectToEIS` (libei driven through ctypes): a click at a known desktop
position arrives at the native GTK 4 and Xwayland windows' local position, a title-bar drag moves each window,
a key reaches the focused one, and a drag from 3 px outside either frame starts a left-edge resize (10 checks);
`src/xvfb/selfdrag.rs` checks the bridge's own held-drag rule against a simulation of the compositor.


### Generated application entries

An X app that no installed `.desktop` entry matches gets a hidden entry the bridge writes
([no-split.md](no-split.md)). Until GNOME Shell has loaded it, the app's window is a window-backed app (the
generic icon, its own Alt+Tab group), as on GNOME's own Xwayland, where an X app with no entry stays one for good;
once the entry is loaded the window moves to its generated app (its own icon): a regroup GNOME's own Xwayland does
not have.

Measured in the headless GNOME Shell 50.1 with a probe extension, the entry written at the window's map (5 runs
each, idle and with a `cargo build` in parallel; before the early write described below):

| stage | idle, p50 / p95 | `cargo build` in parallel, p50 / p95 |
|---|---|---|
| (a) the bridge writes the file -> (b) `Gio.AppInfoMonitor` `changed` | same main-loop turn (6 ms) | same |
| (b) -> (c) `Shell.AppSystem` `installed-changed`, `lookup_app(id)` non-null | 5.12 s / 5.54 s | 5.10 s / 5.32 s |
| (c) -> (d) `Shell.WindowTracker` gives the window its app | 4.4 ms / 5.5 ms | 4.4 ms / 18.0 ms |
| the window's map -> (d) | 5.13 s / 5.54 s | 5.11 s / 5.35 s |
| the app at the window's first frame | window-backed, 5 of 5 | window-backed, 5 of 5 |

The 5 s is gnome-shell's own: `ShellAppCache` (`src/shell-app-cache.c`, gnome-shell 50.1) debounces
`GAppInfoMonitor` `changed` with `DEFAULT_TIMEOUT_SECONDS` 5: `shell_app_cache_queue_update` removes the queued
source and adds a new `g_timeout_add_seconds_once (5, ...)` on every change (whole-second ticks, hence p50 5.1 s
and p95 5.5 s), then `g_app_info_get_all ()` runs in a GTask thread and `installed_changed`
(`src/shell-app-system.c`) rebuilds the `StartupWMClass` table and emits `installed-changed`. Every lookup
(`shell_app_system_lookup_app` -> `shell_app_cache_get_info`) reads that cache, so no public API makes the shell
know a file earlier: `Shell.AppSystem` has no reload method, and calling `get_installed()` or making a
`Gio.DesktopAppInfo` from the file in an extension changed nothing (measured).

What a later write costs (5 runs each, two top-level entries written into `~/.local/share/applications` 2 s
apart, host load 75-95): `GAppInfoMonitor` reported one `changed`, for the first file only, and the shell's
`installed-changed` came 5.52-5.68 s after the first write (p50 5.59 s) with both entries loaded, as for a single
write (5.51-5.66 s, p50 5.59 s). A second file written 4.5 s after the first was loaded by the same reload as well
(3 of 3). Only a file written after the reload (7 s after the first) fired a `changed` of its own, and was loaded
4.87-5.41 s after its own write (3 of 3). So a write while a reload is pending neither restarts the shell's wait nor
costs a reload of its own: it is picked up by the reload already queued. (GLib's source is not on disk here; this
is the measured behaviour, consistent with GLib's desktop-file directory dropping its monitor at its first change
until the rescan.)

Under host load the state suite's check that a window mapped after the shell started is in its generated app within
10 s took 22-24 s several times at load averages 55-90, with and without the early write (that check's window maps
at once, so the early write cannot change it). In four later state runs, at load averages 76-89, with the suite's
probe logging every `GAppInfoMonitor` `changed` and `installed-changed`, it took 7.5-8.1 s: the window's entry fired
one `changed` and `installed-changed` followed 4.85-5.42 s later, and each of the 76 `installed-changed` of those
runs (19 per run) came 4.77-5.74 s after the last `changed` before it. The 22-24 s tail did not come back in those
four attempts, so whether it was a restarted wait or a starved timer or worker is still open; the state suite now
prints the shell's `changed`/`installed-changed` times next to that check's result, so a slow run shows which.

The bridge also writes the entry before the window maps, when it can tell the window is a top-level being prepared
for its show: 0.25 s after the last change of an unmapped, InputOutput, not override-redirect root child's
`WM_CLASS` (with a non-empty class), `WM_NORMAL_HINTS`, `_NET_WM_WINDOW_TYPE`, `WM_CLIENT_LEADER`, `WM_HINTS` or
`_NET_WM_ICON`, when it has `WM_NORMAL_HINTS` or `_NET_WM_WINDOW_TYPE` (ICCCM 4.1.2.3: prepared for management), is
no leader (no other window of its client names it as `WM_CLIENT_LEADER` or `window_group` by the deadline, and it is
not its own leader without a window type, as every Xt, Xaw and Motif top-level is; GDK's own leader is InputOnly or
override-redirect), is no embed client (`_XEMBED_INFO`), and no entry matches it yet. A map before the deadline
cancels it and the map writes as before. Such an entry is provisional until a window with its app id is shown: it is
removed when its window is destroyed or reparented away (unless another prepared window of the client has the same
app id), when its window's `WM_CLASS` names another app, and when the bridge exits; each bridge lists its
provisional entries in `~/.local/share/xwlbridge/early-entries.<pid>` (outside `applications/`, where a change would
reach the shell's app monitor), and a bridge's start removes those of a bridge that no longer runs. A matched
generated entry (an earlier run's, or one several apps share) is no longer rewritten at a map. The early write
changes the first frame only when it lands at least about 6 s (the debounce on whole-second ticks plus the worker)
before the map: every toolkit window measured maps 0.2-14 ms after its `WM_CLASS` (GTK 3, GTK 4, Xt, Xaw,
python-xlib), so a normal app start keeps the map path and its regroup ~5 s after the map; an app that prepares its
window seconds before it shows it (Electron's `show: false`, a frame packed long before `setVisible`, a slow start)
is in its own app from its first frame. That does not reach Xt, Xaw or Motif apps (their top-level is its own leader
with no window type, so they keep the map path), and whether it reaches Qt apps is not measured yet.

With the early write, measured with a release build in the same headless shell (5 runs each; the host was at load
averages 64-86 throughout, so no idle run was possible and no `cargo build` was added):

| window | first frame -> `Shell.WindowTracker` gives it its generated app | app at the first frame |
|---|---|---|
| a prepared top-level mapped at once (a normal app start: the map path) | 4.95-5.85 s, p50 5.77 s, p95 5.85 s | its own app in 0 of 5 |
| the same window mapped 7 s after its properties (the early write) | 0 | its own app in 5 of 5 (its entry was on disk at its map, 5 of 5) |

One write per window in all 10 runs. Before its entry is loaded a window is not always window-backed: every shown
window is a Wayland window of the bridge's process, so gnome-shell's tracker (`get_app_for_window`,
`src/shell-window-tracker.c`) finds no app by `WM_CLASS` and falls back to `get_app_from_window_pid`, which gives it
the app of another window the bridge shows, if there is one (4 of the 5 normal runs started in the previous run's
app); on GNOME's own Xwayland the X client's own pid finds no app and the window is window-backed.

### Initial bounds and `clamp-work-area`

mutter's `xdg_toplevel.configure_bounds` (xdg-shell v4) is the largest window
geometry the monitor's work area takes. The bridge cuts a shown toplevel's
first size to it, as GNOME's own Xwayland does at manage. The extension's
`clamp-work-area` flag keeps a window inside the work area when it moves or
resizes it; both use the same work area, and the bridge applies its initial
clamp once, so a window is not cut twice. `xdg_toplevel.wm_capabilities`
(xdg-shell v5) gates what the header's maximise and minimise buttons do and
`_NET_WM_ALLOWED_ACTIONS`; the extension's own features are unchanged by it.
