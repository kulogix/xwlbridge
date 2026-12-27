# Testing

When making significant changes, try all combinations of:

- compositor
  - niri
  - sway
- compositor mode
  - native (i.e., using the real screen and system input devices)
  - nested (i.e., in a window)
- all supported screen/input protocols
- also with and without wl-uinput-proxy if testing a native compositor using wlr/zwp virtual input

And try all of the following:

- multiple outputs
- scaled outputs
- rotated and flipped outputs in various layouts
- scaled outputs, including mixed scales
- compositor keybinds
- screen color correctness
- clipboard paste
- clipboard copy
- relative pointer
- client-side cursor if supported
- audio
- different pixel formats
- adding/removing/changing outputs while connected
- pausing and resuming capture for idle clients
- transient seats
- output power
- dynamic resolution (`-dynres`, see [troubleshooting](./troubleshooting.md#dynamic-resolution))
  - from RealVNC (with the hook), including the viewer's doubled request and a request for the current size
  - from `xrandr` (`--newmode`/`--addmode`/`--mode`, `--off`/`--auto`, `--fb`)
  - shrinking and growing, on rotated and scaled outputs, with two outputs
  - a compositor-side mode change while a client is connected
  - a compositor which refuses (or silently ignores) the mode, e.g. nested niri
  - without `-dynres`, and with `-outmgr none`

X bells: `contrib/gnome-shell/tests/run_bells.sh BRIDGE [xvnc|xvfb|xwayland]` counts the ring requests a headless
gnome-shell receives, for clients with and without a shown window, event-only bells and a burst.

Also test the commands listed in [troubleshooting](./troubleshooting.md#ensuring-the-x-server-works-with-xlib).

The unit tests, the installer's test (`packaging/tests/test_ctl.sh`) and the accessibility proxy's tests are in
[CONTRIBUTING.md](../CONTRIBUTING.md#tests).

## Container checks against a headless GNOME Shell

`contrib/gnome-shell/tests/` holds scripts that run in a scratch headless gnome-shell (a container or VM, never
inside your own desktop session). Give a suite a session bus of its own, for example:

```sh
docker run --rm --network none -v "$PWD":/src:ro -v "$PWD/target/release/xwlbridge":/xwlbridge:ro IMAGE \
  dbus-run-session -- bash /src/contrib/gnome-shell/tests/run_titles.sh /xwlbridge xvnc
```

`IMAGE` is an image of yours with gnome-shell, the engine and the tools the suite uses; this repository has none.
Without an engine a suite takes the first one listed for it below, but `run_xsaver.sh` must be given one and
`run_display_in_use.sh` runs every engine that is installed. A suite that misses a program it cannot do without names
it and exits with status 2; a few leave out the cases that need a missing one and say so. The status is 0 when every
check passed. With most suites `OUT=DIR` keeps the logs in DIR.

The window-extension suite (`run_bridge_sync.sh`) needs gnome-shell, Xvnc or Xvfb,
xlogo, xeyes, xdotool, python3-xlib and, for `state` and `primary`, python3-gi with GTK 3; `state` also uses GTK 4
(`gi Gtk 4.0`), libei.so.1 and libX11 (its two resize-margin checks are skipped when one of them is missing).
[extension.md](./extension.md#tested) describes it and the window extension's other suites: `run_windows_ext.sh`,
`run_install_flow.sh`, `run_deb_flow.sh`, `run_workspaces.sh`, `run_workspace_requests.sh` and `run_show_desktop.sh`.
The others:

- `run_display_in_use.sh BRIDGE [builtin|xvfb|xvnc|xwayland ...]`: `-display N` while another X server has display N
  (with a lock file and both sockets; without the abstract socket; without a lock; with the abstract socket alone; a lock
  alone): the bridge must exit non-zero, say who has it, and leave that server's files and clients alone. It must start
  on N after a server there, or the bridge itself, was killed. Without `-display` it must take the lowest number nobody
  has, past the same kinds of server. Both must hold when the other server comes while the bridge waits for its desktop
  (either backend) or just as its X server starts, and two bridges started together must not end on one number, also
  when neither sees the other's abstract socket. It needs no desktop, but runs in a container only.
- `run_ct_input.sh`: real pointer and keyboard input in the headless shell: libei through RemoteDesktop's
  `ConnectToEIS` drives the absolute pointer and buttons, and keys go through `NotifyKeyboardKeysym` because mutter's
  EIS device has no keyboard capability; clicks must land at the right window-local position, a title-bar drag must
  move the window, a key must reach the focused native GTK 4 and Xwayland windows, and a drag from 3 px outside either
  window's frame must resize it (10 checks). It takes no bridge: it tests the input path the other suites use.
- `run_margins.sh BRIDGE [xvnc|xvfb|xwayland] [--full]`: a framed window's pointer zones with real input (libei through
  RemoteDesktop's `ConnectToEIS`, keys through `NotifyKeyboardKeysym`; the driver is `margins.py`). It proves,
  on GNOME 50.1, that mutter picks pointer input by a surface's box and input region, never by the xdg window
  geometry: a raw Wayland toplevel whose geometry is inset 6 px in its own surface gets every margin point, a
  margin carried by a sub-surface placed below it gets them too (the sub-surface's own coordinates), and a margin
  outside the input region is dead; that a GTK 4 header-bar and a CSS-shadow window resize from 3 px outside
  their right edge; and that Super+Left tiles a frame to the work area's left half with the surface margin
  outside it. Then it measures the same X window on GNOME's own Xwayland (R, framed by mutter-x11-frames) and on
  the bridge (B), each alone over the empty desktop, with a native GTK 4 window beside them: at every point of
  README-margins.md (zone depth, the corners' extent, the header's bands and rounded corners, the inside; at pixel
  corners and centres) one press-drag gives whether the X client got the press, whether the window took the
  pointer there, and the frame's change (none, move, maximise, the resized edges); plus the header's double click,
  where GNOME's window menu opens, the cursor sprite in each zone (compared pixel by pixel), a fixed-size window
  and Super+Left/Right. It fails at every point where B does not do what R does (a point where only GTK 4 differs
  is a note). The default run is the regression subset; `--full` is the whole sweep, run once for the tables in
  [tests/README-margins.md](../contrib/gnome-shell/tests/README-margins.md).
- `run_cursor_hidpi.sh BRIDGE [xvnc|xvfb|xwayland]`: X cursors of shown windows at desktop scales 1, 2 and 1.25
  against GNOME's own Xwayland in the same session. The same X window with the same cursor (ARGB images with even
  and odd sizes and hotspots, Adwaita's `xterm` and `hand2` at `XCURSOR_SIZE` 24 x S) is hovered on each display, and
  mutter's cursor sprite (texture, hotspot and scale, from its cursor tracker) must be drawn identically: the same
  scale and the same pixels at the same place; texture and hotspot must be identical too wherever the image needs no
  padding. A scale change under a hovered window must rescale the bridge's cursor (33 checks).
- `run_live_scale.sh BRIDGE [xvnc|xvfb|xwayland]`: a live change of the desktop scale (`STEPS`, default 1 -> 2 -> 1 ->
  1.25 -> 1) under shown Xlib (also override-redirect), xterm, GTK 3 (with and without client-side decorations), Qt 6
  and Qt 5 windows, against the same toolkits on GNOME's own Xwayland (with `gsd-xsettings`) and against windows of
  each kind opened at each scale. A probe extension records every window's buffer and logical size on each frame the
  shell paints. After each change every bridge window must keep its client's X size (GTK 3, which follows XSETTINGS,
  the size a GTK window opened at that scale has), its toolkit scale must be Xwayland's, its buffer must be its X size
  plus the frame a window opened at that scale gets, with the logical size the buffer / S, the desktop's frame of it
  must be as large as such a window's when their X sizes are the same (GTK 3 with its own title bar: without the
  shadow it draws), its surface must be at the new S within one frame of Xwayland's, at a change of S every position
  its X window took must be one the desktop gave it in the new layout at the new S (no placement at the old scale; the
  X windows' geometry comes from their ConfigureNotify events, so a move held for less than a frame counts too), the
  desktop's pointer on it must land in its X window at the X point it maps to (for the override-redirect window that
  is printed as a `note` line and not checked), and the desktop must pick the bridge's header at its right end (the
  close button); at the end a framed window widened by another X client must take input across its whole header; no
  protocol error, and the window sync on at the end (`START=2 STEPS="1 2 1.25 2"` starts at 2x). Qt 6, which keeps its
  X size with the new device pixel ratio, is printed as a `note` line with its logical size against a window opened at
  that scale. It needs xterm, xdotool, python3-xlib, python3-dbus, GTK 3 (gi), PyQt6 and PyQt5, and gsd-xsettings for
  the settings of GNOME's own Xwayland.
- `run_session_resources.sh BRIDGE [xvnc|xvfb|xwayland]`: the X resources after the distribution's `00-xrdb` session
  script, against GNOME's own Xwayland with `gsd-xsettings`, at `SCALE` (default 2) with a text scale and a cursor size
  other than the default. A `cpp` of the test's holds the script's first `xrdb -merge` until the bridge has written its
  values for another scale, so that `xrdb` always writes older ones back: once when the bridge starts (with a
  `~/.Xresources` that also sets `Xft.dpi` and the cursor), once when the scale changes meanwhile. As soon as the script
  has ended, `RESOURCE_MANAGER` must be line for line what GNOME's own Xwayland has and must agree with XSETTINGS. Values
  a user sets later with `xrdb -merge` must stay as long as there: over a change of the event sounds, but not of the font
  hinting or the scale (26 checks). It needs `00-xrdb`, xrdb, cpp, gsd-xsettings, python3-xlib and python3-dbus.
- `run_screen_change.sh BRIDGE [xvnc|xwayland]`: the pointers while the X screen gets smaller, which makes the X server
  move its pointers itself. A monitor is unplugged on which a VNC viewer (an XTest client) left the X server's
  pointer, with `-showwindows` and without it, and the scale goes from 1.25 to 1 under an X window over the whole
  screen that hides its cursor: the desktop's pointer must stay where it is, its next motion must move the X pointer,
  and the desktop's must not be locked as by a game's warp (23 checks). It needs pipewire and wireplumber for the
  viewer's input.
- `run_render_copy.sh BRIDGE [xvnc|xvfb|xwayland]`: the SHM/RENDER frame copy path against the CPU one and against
  GNOME's own Xwayland (R). `copy_probe.py` opens depth-24 and depth-32 windows with distinct corners and seeded
  60 fps damage that stop after 300 frames (`frozen`), the same on every path. At S=1 and 2 a shot of each window
  plus 40 px (framed depth 24 and 32, maximised) must show zero differing pixels between `XWLBRIDGE_SHOW_COPY=cpu`
  and the default path, and the bridge's content must be no further from R's than the CPU path's (printed). At
  S=2 on a 2560x1440 desktop it measures a 1920x1080 window's full and 64x64 animations, 3 runs per path, between
  `XWLBRIDGE_PAINT_STATS` lines: frames/s, bridge and engine CPU ms/frame and their sum, replies/frame, image and
  CPU bytes, paint time, and R's Xwayland and gnome-shell CPU; it fails unless the medians give a full-animation
  bridge CPU/frame on RENDER at most half the CPU path's, at most one reply per frame and at least 95 % of the CPU
  path's frame rate. With `MUTTER_DEBUG_PAINT=opaque-region` on the shell it classifies a #808080 framed depth-24
  window's centre, bottom corner square and margin against an untinted shot (the probe extension turns the tint
  off and on): the centre and the corner opaque, as R's, the margin blended; R's are printed. A missing window, shot or
  comparison fails; a real skip (no PIL, no R, the variable unset) says `skipped:`. Needs gnome-shell, the engine,
  python3-xlib, python3-dbus and PIL.
- `run_max_toggle.sh BRIDGE [xvnc|xvfb|xwayland]`: a size the desktop asks for right after another one. For gaps of
  0 to 50 ms, a plain 400x300 X window asks to be maximised and then restored (`_NET_WM_STATE`), the desktop
  resizes it and then back (`move_resize_frame`), and the desktop maximises a focused window and restores it with
  a focus change in the same turn (`unmaximize` and `unset_input_focus`: mutter's state-change configure then
  copies the unacked restore), or resizes it and back with that focus change; every second run the X client
  repaints its window every 10 ms (`DRAW=alt`; `DRAW=1` always, `DRAW=0` never). 2 s later the X window must have
  its size from before, and the desktop's window must not be maximised and have its size from before (229 checks;
  `KINDS` picks of `max bounce maxfocus bouncefocus`, `SCALE=2` at 2x, `BRIDGE_ARGS=-nodecorations`).
- `run_xsaver.sh BRIDGE xvfb|xvnc|xwayland [SECONDS]`: a stock engine's X screen saver against GNOME's own
  Xwayland in the same session. The core settings (`xset q`: timeout 0, cycle 0) must equal Xwayland's; with no
  X input for SECONDS (default 660, past the stock servers' 600 s) the saver must never turn On and no
  ScreenSaverNotify arrive; a client's `xset s 3 3` must still turn it On (with its ScreenSaverNotify), and
  `xset s default` must restore 0/0 (13 checks). `XSAVER_OUT=DIR` keeps its logs.
- `run_settings_portal.sh BRIDGE [xvnc|xvfb|xwayland]`: a settings portal that hangs, that the bus cannot start, that
  refuses, or that ends and comes back (`settings_portal.py`, which says other values than GSettings), and one that
  hangs with a `gsettings` command that hangs too. The first X window must come as soon as with a portal that answers
  (at most `SLACK` ms later, default 3000), and its title bar must have the user's settings from its first frame on. An
  app that reads XSETTINGS and the X resources only at its start, and a GTK 3 app, must have GSettings' theme, font,
  text scale and cursor size meanwhile, at the desktop's scale (`SCALE`, default 2), and the portal's when it answers.
  The same values a second time must publish nothing. It needs python3-xlib, python3-dbus and GTK 3 (gi).
- `run_titles.sh BRIDGE [xvnc|xvfb|xwayland]`: titles of shown windows. X clients set `_NET_WM_NAME`/`WM_NAME` byte
  for byte (a 4096-byte Latin-1 WM_NAME, a `_NET_WM_NAME` over 4096 bytes, titles mutter cuts to 512 characters
  and titles it keeps whole, COMPOUND_TEXT, NULs, invalid UTF-8, a wrong type, an empty one, live changes), on the bridge and on
  the shell's own Xwayland. Each shown window's title must be GNOME's own, as far as one Wayland request carries it
  (4083 bytes), and every shown window must stay shown (83 checks). `SHELL_EXTERNAL=1` runs it against a
  gnome-shell of another GNOME version in another container (no own Xwayland there, so no R comparison).
- `run_reverse_keymap.sh BRIDGE [xvnc|xvfb|xwayland] [de|fr|ru|us+de|de+us|us+fr|us+ru|ru+us]`: non-US layouts in shown
  windows against GNOME's own Xwayland in the same session. A person's keys (a RemoteDesktop session of the test's
  own, so mutter's keymap applies) go to `xev` and to a GTK 3 entry on Xwayland and then on the bridge's display:
  every KeyPress (state, keycode, keysym, composed text) and the entry's text must equal Xwayland's, for the y/z or
  a/q swap, AltGr, umlauts and accented letters, dead keys, and Cyrillic, and GTK 3's own Ctrl+C and Ctrl+V must
  work as on Xwayland (under `ru` through the locale's Latin layout, which GNOME adds to the keymap). The reverse
  keyboards must hold the desktop's whole keymap, the locale's layout too, and the core keyboard the active layout
  alone; the same keymap sent again is not loaded again, and a change of input source reaches a running `xev` and
  GTK entry (25 checks). With two input sources (`us+de`, `de+us`,
  `us+fr`, `us+ru`, `ru+us`: one keymap, a switch is a layout group change): switches to the second source and back
  while `xev` and a GTK 3 entry run, windows mapped while the second source is active, Caps Lock and Num Lock
  pressed in the shown window and in a native (Wayland) window the person then leaves for it, and GTK 3's own
  Ctrl+C and Ctrl+V (the entry's copy-clipboard and paste-clipboard signals) with the second source active. Every
  KeyPress, the entry's text, its shortcuts and every key event GDK made (with how many layouts GDK's keymap has
  for the key) must equal Xwayland's, as must GTK 3's own Caps/Num Lock state; an X client of each display
  (`keymap_probe.py leds`, adopted on the bridge like any client with a window) must report Xwayland's locked
  modifiers and group at every point, with LEDs that follow them (Xwayland's own LEDs are compared only where they
  follow its locked modifiers); and the core keyboard must take the new layout at each switch a shown window heard,
  within 250 ms, with `_XKB_RULES_NAMES` naming it. Each GTK 3 entry starts after an `xev` has gone, so it gets that
  client's X client slot, as clients do in a long session (a check makes sure it did) (60 checks). The two-source cases need Xwayland and shown windows, so
  they run without the two variables below. `REVERSEINPUT=1` runs the bridge with `-reverseinput` instead, and B's
  keys come as the accessibility proxy types them (XTest through the reverse master, the client on that master):
  they must equal R's too; at the end a client removes the reverse master, and the core keyboard must still take the
  next keymap once while the reverse keyboards' failed load is told once and retried on its own (24 checks). `SHELL_EXTERNAL=1` uses a gnome-shell in another container, for GNOME 46,
  whose keymaps name no components (its libxkbcommon 1.6 writes "(unnamed)") and so reach the X server only as their
  text; without an Xwayland there, B is checked against the layout's own keysyms and text (15 checks; 14 with
  `REVERSEINPUT=1`).
- `run_starts.sh BRIDGE [xvnc|xvfb|xwayland] [windows|screen]`: `STARTS` (default 300) starts of the bridge, one
  after the other, each of which must reach `-showwindows: window sync on` (screen: `showing the engine display's
  screen`) within `WAIT` seconds (default 30). A start that does not is a stall: with gdb in the container (and
  `--cap-add SYS_PTRACE`) every thread's backtrace is kept beside its log, which names the waiting thread and its
  wait. A start-up race needs a busy machine to show: pin the container to a few CPUs (`--cpuset-cpus 0-3`) and set
  `LOAD=8` busy loops beside it. Before 0.4.0 about 1 start in 100 to 200 stalled that way on each engine (the
  window thread asleep in a Wayland roundtrip whose answer the ping thread had read).
- `run_tray.sh BRIDGE [xwayland|xvnc|xvfb]`: clicks on an X app's tray icon in a GNOME session. `tray_probe.py` is the
  StatusNotifierWatcher and makes the calls that GNOME's AppIndicator extension makes for a click in the top bar (a
  double and a middle click, the wheel, the three entries of the icon's menu), with the desktop's pointer on the top
  bar. The icon, an XEmbed one of a python-xlib client, must get that button and no other, the window that the pointer
  was in before must get nothing and the desktop no button, and the pointer must come back onto the window at the right
  place and click there (38 checks). On `-engine xwayland`, the default, the click goes through the Wayland seat, which
  is off the X screen then.
- `run_agent_restart.sh BRIDGE [xvnc|xvfb|xwayland] [RESTARTS]`: agent restarts under `-showwindows`. The bridge's
  agent is killed RESTARTS times (20 by default and at most, 22 s apart), as a client killing it would (`xkill` on the window the
  core keyboard's focus is on), and the bridge restarts it. Before the first restart and after each one, xev, a
  GTK 3 entry and xterm (when installed) that stay open through every restart, and a new xev, must get the person's
  key; `xdotool`'s key must reach the entry through the desktop (with PipeWire installed); every other round, a
  client that connects while the agent is gone, in its slot, must be adopted (its core focus is its own window); and
  the agent must never take the keyboard of shown windows for its own (160 checks for 20 restarts, with xterm and
  PipeWire).
- `run_window_geometry.sh BRIDGE [xvnc|xvfb|xwayland]`: the window geometry of shown windows, with the bridge under
  `WAYLAND_DEBUG=client`. Decorated windows are mapped, resized by their client and by the desktop, maximised and
  restored, unmapped and mapped again at desktop scale 1, then at scale 2 (one window shown across the change), and
  on Xvnc a fullscreen window's mode change is presented on its emulated mode; at scale 1 an override-redirect popup
  menu (an `xdg_popup`) is mapped, unmapped, mapped again and resized. A second bridge then shows its X screen with
  `-showscreen`, scaled to fit the work area: that window declares no geometry (as rootful Xwayland), and the
  desktop's frame must be the surface its viewport makes. GNOME Shell's log must hold no `invalid window geometry`
  warning, and `window_geometry_check.py` reads both bridges' protocol logs: every `xdg_surface.set_window_geometry`
  must go with a commit that has a buffer and lie within the surface that commit makes, and the geometry in force
  must lie within every later commit's surface. The visible frame (header + content; the resize margins, 12 px on
  every side, are outside it, in the surface's input region) and where windows open, maximise and restore are
  checked too, and screenshots of the frame are kept (`shot.*.png` in `OUT`) for comparisons between builds. At both
  scales `csd_tiles.py` maximises (on one axis too), tiles (Super+Left, Super+Right) and makes fullscreen a GTK 3
  window with its own title bar and shadow, on GNOME's own Xwayland and on the bridge: `_GTK_EDGE_CONSTRAINTS`,
  `_GTK_FRAME_EXTENTS`, the state, the X window, the desktop's frame and the window's visible rectangle in a
  screenshot must be the same at each of its 13 steps. A plain X client then changes its shadow and resizes its window
  in one flush, in both orders, and must end where it ends on GNOME's own Xwayland. `one_limit.py` does the same for
  windows that limit their largest size in one direction only, with a title bar and with a shadow of their own: the
  right edge, the bottom edge and a corner are dragged with the pointer, then the window is maximised, made fullscreen,
  tiled and restored. Of windows without a smallest size, the right and the bottom edge are dragged past the opposite
  one and out again, and the left edge too where the window has a title bar. Two more GTK 3 windows stay open
  on the bridge while the scale goes to 2 and back to 1, one that follows it and one with `GDK_SCALE=1`: after each
  change, and after each had the focus, the X window less its shadow must be the desktop's frame, the first must have
  the X size of a window opened at that scale, and the second the one it had. Needs GTK 3 and PIL for Python (568 checks
  on Xvnc, 562 on Xwayland).
- `ux_pixels/run_ux_pixels.sh BRIDGE OUT`: the pixel harness of `-showwindows`. Each cell (desktop scale 1 and 2,
  Yaru light and dark with the orange accent, as an Ubuntu GNOME session; about 35 s each, 3 minutes for the four) is
  a headless gnome-shell on a #00ff00 wallpaper, with a settings portal and a keyboard as on a GNOME desktop, showing
  the same measuring X client (`uxpattern.py`: corner squares, two-pixel edge signatures, a 3 x 3 target grid, a
  frame number) through the bridge (`-engine xvnc`), as the content of a native libadwaita window (`uxnative.py`,
  the reference for the shadow's sides) and on GNOME's own Xwayland, framed by its own X11 frames client (R: the
  reference for the corners, the shadow around them, the header and for input). `uxan` (`ux_pixels/analysis`: a Rust crate with no dependencies but a
  vendored C PNG codec) then checks each cell against those references, 31 numbers with a threshold each: corners
  (radius, no client colour beyond the arc, crop MAE, antialiasing), the content origin (the client's pixels exactly
  at the frame's origin + H x S, H the header's height from the bridge's log, the frame number shown, no see-through
  rows), the header (height and band MAE against R's frame, width = content width, the focused state's title ink
  against R's; the maximised window keeps its header: no client pixel in the header band, and the client's first row
  right below it), the shadow (no bare wallpaper within 12 logical px of each edge or at the bottom corners, profile
  MAE per side), clicks (libei through `ConnectToEIS`: each target arrives at the X pixel clicked, and a press that
  comes with the pointer's entry arrives as on GNOME's Xwayland) and the protocol (no `invalid window geometry`
  warning, no protocol error, every committed buffer its viewport destination x S, every window geometry within its
  surface). Results: `OUT/cell-*/checks.txt`, `checks.jsonl` and `verdict.txt`, a line per cell in
  `OUT/summary.txt`; a check that cannot be measured fails. `uxan selftest DIR` runs the same checks on crafted
  cells (28 defects, each of which must fail its class, and the clean cells, which must pass all; each of the 31
  metrics must fail on some defect), and `UXAN_MUTATE=CLASS` turns a class off to show what it alone catches. Run it
  in a container with gnome-shell, Xvnc, python3-xlib, python3-dbus, PyGObject with GTK 4 and libadwaita, libei,
  cargo and a C compiler (or `UXAN=` a built uxan), e.g. `docker run --rm --network none -v "$PWD":/src:ro -v
  "$PWD/target/release/xwlbridge":/xwlbridge:ro -v /tmp/ux:/out IMAGE bash
  /src/contrib/gnome-shell/tests/ux_pixels/run_ux_pixels.sh /xwlbridge /out`; it stops when the disk has less than
  20 GB free or `OUT` holds more than 2 GB (a run writes about 2 MB). A cell stops only what it started: its bridge
  takes the first free X display from :20 on, and `ux_pixels/uxsession_cleanup_test.sh BRIDGE OUT` (same container,
  one cell) checks that a decoy X server on :20 and its lock file survive a cell and that no process, lock file or
  socket of the cell outlives it.
- `run_grab_policy.sh BRIDGE [xvnc|xvfb|xwayland] [windows|screen]`: which X keyboard grabs may take the desktop's
  shortcuts, the bridge's verdict against mutter's for GNOME's own Xwayland in the same session (the shell runs with
  `MUTTER_DEBUG=wayland`, so mutter logs each grant). The same X probe runs on each display, one after the other: a
  `WM_CLASS` given byte for byte (case, Latin-1, a wrong type, none, no NUL), an `_XWAYLAND_MAY_GRAB_KEYBOARD`
  announcement in formats 32, 8 and 16 (only Xlib's `l[0]` counts, 8 bytes on a 64-bit host), before the window is
  mapped, to its user-time window, to a window that is its own user-time window or that another window names as its one,
  from an override-redirect window (one that names itself keeps it: mutter reads no user-time window for those), or
  across an unmap, then `XGrabKeyboard`. mutter's system list, deny rules, `*` and `?` and the user's
  `xwayland-grab-access-rules`, changed live with `gsettings` between cases, must give the bridge mutter's verdict (147
  checks). `screen` runs it under `-showscreen`. It checks the verdict alone; `run_inhibit_grant.sh` checks what a granted grab does.
- `run_inhibit_grant.sh BRIDGE`: whether a granted X keyboard grab is silent like on GNOME's own Xwayland, on
  the bridge (B, xvnc) and on the shell's Xwayland (R) in the same headless session, one display at a time.
  `grab_probe.py --hold` keeps the grab while a persistent seat keyboard sends Super_L (evdev 125) and then
  Alt+Tab; gnome-shell's `Eval` (`--unsafe-mode`) reports the "Allow inhibiting shortcuts" dialog, the focus
  window and the overview, and the shell log (`MUTTER_DEBUG=wayland`) shows R's "has a grab granted" line. Cases:
  a system-list `WM_CLASS` (remote-viewer), an unlisted class with `_XWAYLAND_MAY_GRAB_KEYBOARD` and no gap, and
  an unlisted class without an announcement (control). The discriminating check is Alt+Tab: its Tab KeyPress
  reaches the grabbing client only when the grab's shortcuts are inhibited (Super_L always reaches it, a delivery
  check only). B must equal R in every case, log no waiting for the extension's grant in the viewer case, and
  each of its inhibitors must be active within 16.7 ms of that case's grab fact (the log is sliced per case).
- `run_gtk4_mods.sh BRIDGE [xvnc|xvfb|xwayland]`: what a GTK 4 X11 app hears of the keyboard, compared step by step with
  the same app on GNOME's own Xwayland: modifiers, Caps and Num Lock, the password entry's Caps Lock warning, a layout
  switch, and the action of drags when Shift or Ctrl changes with the pointer still; for apps started before, with and
  after the bridge, and after its agent restarted. The same keys and drags are then made by a VNC viewer's stand-in
  (XTest on the core devices), also while another app or the overview has the keyboard, and each change must be heard
  once. It needs python3-gi with GTK 4, python3-xlib, libei, xkill, PipeWire and WirePlumber.
- `run_grabs.sh BRIDGE [xvnc|xvfb|xwayland]`: X clients' grabs on the bridge against GNOME's own Xwayland in the same
  session. A mapped, focused client asks for `GrabPointer` (both `owner_events`), `GrabKeyboard`, `XIGrabDevice` on
  the core master pointer and keyboard and on its own `XIGetClientPointer` device and its paired master keyboard,
  then arms a passive `GrabButton` and gets a real click from `ct_input.py`, then grabs the keyboard and must get a
  real key; a client that maps no window and one that maps only an override-redirect window ask for `GrabPointer` and
  `XIGrabDevice` of their ClientPointer and wait for a real click on a helper X window. Then keyboard grabs of clients
  whose ClientPointer is the core pointer get real keys (`ct_input.py`'s `key`, `keydown`/`keyup` and `waitfile`) with
  exact press and release counts on both displays: the override-redirect client's; a dmenu-style client's with no
  window at all, and a key after its grab ends must reach the helper again; a rofi `-steal-focus`-style client that
  moves the core keyboard's focus and lets go within 200 ms, after which a key must reach the helper; Shift_L held
  across a grab's start (keysyms A and B); and a key held 1500 ms in a grab, whose KeyPress count with the repeats
  must be within 25% of Xwayland's. A GTK 3 menu is opened with a real click, must hold the GTK toplevel's
  ClientPointer and close on an outside click. `core_crossing.py` maps P over the screen centre (where the bridge's
  core pointer sits) and Q and O clear of it, the real pointer goes O -> P -> O -> Q -> O, and each window's core
  EnterNotify/LeaveNotify must be Xwayland's (detail, mode, child, window coordinates), the X server's own
  (`send_event` clear), and the client's whole ordered sequence of them Xwayland's. `leave_crossing.py` moves a mouse
  (relative motion, `ct_input.py`'s `rmove`) off a window with child windows onto the desktop, a Wayland window and
  another X window and back, also with a button held, during a client's grab, with a window mapped over the old place
  and after a client's warp: every core and XI2 crossing of each step must be Xwayland's, with Nonlinear for Ancestor on
  the stock engines. The button is pressed in a window and in a child of one, by a client that takes its presses; while
  it is held off the windows the details differ on every engine (Ancestor for GNOME's Nonlinear, `docs/no-split.md`),
  which is asserted as such. The windows have a cursor of their own and the X root's is hidden: the bridge's log must
  not show the root's when the pointer comes back. `after_grab.py` uses a keyboard grab (a launcher's that ends at
  Return, at Escape, three times in a row, one whose client is killed, a screen locker's, an `XGrabKey` hot key's),
  then types on in an X window: a window with the last key's `_NET_WM_USER_TIME`, another program's
  `_NET_ACTIVE_WINDOW` with its time and a window without a time must get the keyboard, a window and a request with an
  older key's time must not, as before any grab and as on Xwayland. A second session holds a pointer on the seat for
  the whole run: without one Xwayland's pointer
  comes and goes with each input session and keeps the X pointer in the window left. Both displays' outputs are
  printed. The known differences are asserted as such: on the bridge an X client's `XIGrabDevice` of device 2 and the
  unadopted clients' `GrabPointer` get `AlreadyGrabbed` (1) where Xwayland grants them (0); toolkit grabs from a
  client with a shown window match Xwayland. The probes report `ready` once their window is mapped and focused and
  their grab replies are read, the script waits for those lines (bounded) instead of fixed delays, and a click whose
  press does not arrive within 2 s is retried once (318 checks on Xvnc, 317 on Xwayland).
- `run_tray_balloons.sh BRIDGE [xvnc|xvfb|xwayland]`: the balloon messages of X tray icons as GNOME notifications, with
  and without a shown window: each one stays, is shown under its own app's name and icon, a click on it brings that app
  up, with the overview or the calendar open too, and the application's cancel closes the one it names. The clicks and
  what stays when an application ends are compared with an X application on GNOME's own Xwayland (77 checks). It needs
  python3-xlib and python3-gi.
- `run_tray_icons.sh BRIDGE [xvnc|xvfb|xwayland]`: the tray icons of X applications: Xlib icons with each kind of
  `_XEMBED_INFO`, and GtkStatusIcons of GTK 3 and GTK 2: picture, transparency, clicks, the application's own menu,
  hiding and showing (35 checks; 47 where the AppIndicator extension is installed, with the icon, its menu and the wheel
  in the top bar). It needs python3-xlib, python3-gi and GTK 3's typelib.
- `run_close_cycles.sh BRIDGE [xvfb|xvnc|xwayland] [windows|screen]`: shown windows that go away, `CYCLES`
  (default 20) times each way: the client exits (xeyes), the client destroys the window and stays connected, the
  window is unmapped and mapped again while it lives (it must be drawn again), and the client destroys it while
  drawing into it. Every window must be shown and go away, and the `-verbose` bridge log must hold no
  `X error ... Damage` line (the X server frees a closed window's Damage with it; the bridge's own DamageDestroy and
  DamageSubtract for it are expected to fail and are discarded). `screen` runs it under `-showscreen`.
- `run_tagreuse.sh BRIDGE [xvnc|xvfb|xwayland]`: a window shown again, or another client's window that got a
  just-freed window id, opens with its own initial state and position, and a framed window withdrawn and mapped
  again in place stays where it was, on GNOME's own Xwayland and the bridge (`TARGETS`, default `R B`).
  `tagreuse_probe.py` ends an "old" window and maps a "new" one within a millisecond, `N` times (default 12) per
  variant in `VARIANTS` (default all): `xn` another client and window id (the control), `xc` another client with
  the same id, `xi` the same asking to start iconic, `rs` the same window withdrawn and mapped again in place
  (USPosition), `rp` the same moved to 60,400 first, `or` an override-redirect window unmapped, moved and mapped
  again, `rc` one positioned window withdrawn and mapped again in place `CHAIN` times (default 5). A probe
  extension logs every window's life with the shell's clock, and `STALL_MS` makes it busy-wait on the shell's main
  thread across each swap (a long frame or a GC pause: the shell then runs the bridge's D-Bus calls before the
  Wayland requests that end the old window). `tagreuse_report.py` checks the bridge: no request or report of one
  show reaches the other's window (the old window is not moved, made above or minimised after the swap), the new
  window's first frame at R's race-free place (100,100; 60,400; 700,420; where it was), above, skip-taskbar or
  iconic as asked, every rc cycle where the first show was, and a bridge log with no panic. With an extension copy
  that carries a call trace (`XWLB_TR_LOG`) it also counts every call that ran on the old window.
- `run_lock_stop.sh BRIDGE`: lock versus the local user's Stop, with `CYCLES` (default 10) each. It first asks
  whether the scratch headless session can lock (`org.gnome.ScreenSaver.Lock` or `loginctl lock-session`) and
  whether `org.gnome.Mutter.RemoteDesktop.Session.Stop` is permitted for a bus connection other than the session's
  creator (as GNOME's sharing indicator is inside gnome-shell; a headless shell without GDM/logind has no screen
  shield, and mutter answers `AccessDenied` to an outside Stop). Only what the session supports is run: Lock must
  log the bridge's Locked verdict within 600 ms of `Closed`, Stop its Stopped verdict within 600 ms; unsupported
  checks are reported and skipped, never faked by closing the bridge's own session. The exit status is then 2.
- `run_lock_extension.sh BRIDGE [ext|mode|new|none ...]`: the lock-screen extension `xwlbridge-lockscreen@xwlbridge`
  in a headless shell. The session modes are pushed and popped as at a lock, so gnome-shell's own code inhibits remote
  access and disables extensions; only the screen shield's signal is played. `ext`: with other extensions before and
  after it, one of them slow to enable, a session stays open at every lock; disabled on the lock screen it closes and
  refuses sessions at once; gnome-shell's count is balanced afterwards. `mode`: the same locks where the others are
  on through the session mode, as Ubuntu's own extensions are. `new` and `none`: the bridge with it and without it:
  locks with a viewer, a viewer that connects on the lock screen, and a Stop on the desktop and (`new`) on the lock
  screen.
- `run_role_cycles.sh BRIDGE [xwayland|xvnc|xvfb]`: the surface roles of shown windows. `CYCLES` (default 500)
  maps and unmaps, after random delays (`SEED`), of new clients' top-levels (which reuse the last one's XID), framed
  and unframed ones, a top-level unmapped and mapped again, its decorations flipped while unmapped, dialogs,
  override-redirect menus and submenus (also placed where the window was before the desktop placed it), a menu and
  submenu that the window shrinks away from, and map/unmap/map bursts.
  `REF=n` runs the same cycles at the same time in n clients on the shell's own Xwayland, whose windows' surfaces are
  then made while the bridge's are (mutter's Xwayland surface association); each of those clients must exit 0 having
  done every cycle, or the run would not have tested the race it is for. No Wayland protocol error, no stop of the
  window thread, every surface of the bridge's above the floor, the main window and a window mapped after all cycles
  on the desktop, and the shell still running (9 checks, 10 with `REF`). `XWLBRIDGE_SURFACE_ID_FLOOR=0` turns the
  bridge's surface numbering off, to see the error it prevents. The same rules are wired into `cargo test`:
  `src/xvfb/reverse/testbed.rs` runs the window thread's own state on a real Xvfb against a fake mutter that keeps
  mutter's surface association, its popup rules and its answers to window state requests. Its decoration tests skip
  where the cairo/pango painter cannot be loaded (`XWLBRIDGE_TEST_NO_DECOR=1` forces that path where it can).
  The shell runs under gdb where gdb is installed (`GDB=0` turns it off): a crash of the shell leaves a backtrace in
  its log instead of a core dump on the host.
- `run_desktop_drivers.sh BRIDGE [xvnc|xvfb|xwayland] [CASE...]`: programs on the list of desktop drivers
  (`-xtestdrivers`) under `-showwindows`. A viewer of x11vnc and of TigerVNC's x0vncserver, a person at another X display
  through x2x, and a test program named on the command line each click and type into a native GTK 4 window, the same as
  an X app and xterm, and drag, turn the wheel and press Ctrl+A in the first two: at once, 15 s later (x11vnc has made
  its hidden window by then) and after they came back. In between the desktop's own pointer and keyboard are used there
  too. Then the test program goes to the background before it makes its window, types 200 capitals and drags right
  after a click with 0.1 to 1 ms from one event to the next (drags to 5 ms), and shows a window of its own. What is not
  installed is said and left out (235 checks with everything installed). It needs PipeWire, WirePlumber, python3-gi with GTK 4, python3-xlib and xwininfo.
- `run_record_facts.sh BRIDGE [xvnc|xvfb|xwayland]`: the window manager's facts (see
  [architecture](./architecture.md#-showwindows--reverseinput--a11ybus)). An X client with a shown window makes
  every request the bridge reads through RECORD for the window manager: keyboard, pointer, button and key grabs and
  their ungrabs (the active grabs with their reply statuses: Success on its window, NotViewable on an unmapped one),
  core and XI 2 warps, XI 2 active and passive grabs, an `XdndStatus` client message, XFIXES cursor hiding,
  ForceScreenSaver and XScreenSaverSuspend. Each must reach the bridge's `-showwindows` thread once and in order
  (its `-verbose` `record fact:` line); the client's synthetic key press, the XIM client messages it sends as an
  input method would (`_XIM_PROTOCOL` with a commit of typed text, `_XIM_MOREDATA`) and a Suspend request of the
  wrong length must not, not even as a log line; the client's end must follow. Then a client with no shown window
  makes ten grabs whose facts only the facts' eventfd can wake that thread for, each of which must be logged
  within 100 ms, and the engine must keep running with the context (20 checks).
- `run_actions.sh BRIDGE`: `_NET_WM_ALLOWED_ACTIONS` of shown windows, on Xvnc. The same X client is mapped on GNOME's
  own Xwayland and on the bridge, with windows of each type, fixed sizes, a minimum size larger than the work area,
  Motif functions, skip-taskbar and fullscreen. The property must hold the same atoms in mutter's order, and must be
  written at the moments mutter writes it (38 checks). It needs xprop and python3-xlib; the GTK 3 windows need
  python3-gi with GTK 3, and the last case xlogo and xdotool (skipped without them). `ONLY=name,...` picks cases.
- `run_max_axes.sh BRIDGE`: windows maximised on one axis or on both, on Xvnc, against GNOME's own Xwayland: asked for
  before the window is mapped, together with the map and at run time, half tiled and untiled (also with a real
  Super+Left), and with the bridge's decorations. The `_NET_WM_STATE` atoms, each change of them, the geometry and the
  first frame must be the same. The first restore of a window mapped with one axis maximised is checked
  against the client's own rectangle, because mutter gives that window no size on that axis. A client also notes in
  which order it hears its state and its size, for every way into and out of a state, also fullscreen and minimised.
  A GTK 4 window that is maximised or tiled and restored, with the focus or without it, must have its size and place
  back each time, and the size it gives itself together with another shadow. So must one that is maximised and restored
  by double clicks on its own title bar, whenever the button is let go and when it asks for its size again (329 checks).
  `ONLY=ab` runs parts a and b (of a to j), and `LOOPS=N` repeats part a.
- `run_not_responding.sh BRIDGE [xvnc|xvfb]`: an X client that stops answering `_NET_WM_PING`, on GNOME's own Xwayland
  and on the bridge, with real input. It compares when a ping is sent and what it carries, GNOME's "not responding"
  dialog and its timing, Wait, Force Quit (which must end only that client), closing the window, and the input and the
  cursor of a window that does not answer, and that it hears of the pointer leaving it (134 checks on Xvnc). Times must
  agree within 100 ms. `ONLY=name,...` picks cases.
- `run_coldconnect.sh BRIDGE [xvnc|xvfb|xwayland] [BRIDGE OPTIONS]`: remote-desktop sessions of X apps that only start.
  Under `-showwindows`, `APPS` (default 10) starts of an X app (`APP`, default xclock) must create no session. Then a
  client reads the screen, on Xvnc also a viewer on its private VNC socket: each must get a picture that is not black,
  and the time it took is printed. Then, with `-showwindows` and without, a program that only connects does so every
  second: the session that a key press started must end all the same, a monitor that is off must stay off, and a client
  that reads turns it on (11 checks; `SKIP_LOOP=1` leaves them out). It needs PipeWire, WirePlumber, dbus-monitor,
  xdpyinfo, python3-gi and python3-xlib.
- `run_buttons.sh BRIDGE [xvnc|xvfb|xwayland]`: mouse buttons above 7, for core and XInput2 clients, against GNOME's
  own Xwayland, with the known differences of each engine (see [no-split.md](./no-split.md#limits-of--showwindows)).
  Then the title bar's Minimise, Maximise and Close (`header_buttons.py`): what each press, slide and release does, and
  the colours the buttons are drawn with, must be as on the title bar GNOME draws. Then presses that come together with
  the pointer's entry into a window, or up to 20 ms after it (`entry_press.py`): from the desktop, from another X
  window, into a window that has just appeared. Each must arrive once, at its pixel, as on GNOME's own Xwayland; `N=200`
  presses more often than the default 20. `SECTIONS=mouse`, `header` or `entry` runs one part.
- `run_clipboard.sh BRIDGE [xvfb|xvnc|xwayland]`: CLIPBOARD and PRIMARY relayed with the desktop's Xwayland: values of 0 bytes to
  80 MiB both ways, a reader that stops early, two readers at once, an owner that goes away during a transfer, a program
  that keeps the selection and changes its text (as x11vnc and Tk do), and the time of a copy. Then
  programs that copy at awkward moments (`copy_race.py`): one on each display at once (`RACES=200` tries more often than
  the default 40), one that ends after it copied, and one that copies while the one before it still hands over its text.
  It needs wl-clipboard, xclip, python3-xlib and python3-gi.
- `run_dnd_actions.sh BRIDGE [xvfb|xvnc|xwayland]`: drags between X and Wayland apps with Shift, Ctrl, Alt and Escape,
  each compared with the same drag on GNOME's own Xwayland. The rows `x4-...` drag a selected word and a list row out of
  a GTK 4 X window, whose icon is right under the pointer: into the same window, another X app's and a native one, three
  times each and each time faster. Every one must arrive, with the icon at the pointer over the target and in every
  frame painted on the way. `x4-row-x-behind` stops the bridge at the start of the drag until the app's icon is up, as a
  busy machine holds it up. `x4-word-wl-escape` presses Escape over the native window: nothing is dropped, the icon goes
  and no button stays down. `wl-x-own-window` drags over an X window that asks for the data with that window itself, as
  Chrome does, and drops on it: the desktop must have the title and the smallest size that the window sets afterwards (25
  rows, of which one or two differ by design). `ONLY=x4-word-self,...` runs single rows. It needs python3-gi with GTK 3
  and GTK 4, python3-xlib and xinput.
- `run_frame_sync.sh BRIDGE [xvnc|xvfb|xwayland]`: `_NET_WM_SYNC_REQUEST`, `_NET_WM_FRAME_DRAWN` and
  `_NET_WM_FRAME_TIMINGS`, on GNOME's own Xwayland and on the bridge: resize drags, maximising, first frames, dialogs
  and menus, and animations (see [no-split.md](./no-split.md#window-decorations)). It prints a table of the times. It
  fails when a case gives no data, when the bridge commits a frame between a resize request and the client's answer
  (other than after the 1 s timeout), and when mutter paints a black fullscreen background behind a window of the
  bridge. The cases that type into or click on a window that is frozen, or slow to draw, when it is mapped need `KBD=1`. `fsdrag.sh LOG...` prints the drag
  cases of a run, and `fs_vs_base.sh BASE_LOG LOG` compares them with those of another build.
- `run_first_click.sh BRIDGE [xvnc|xvfb|xwayland]`: a click where a window has just opened under the resting pointer, over
  a native window that fills the desktop. X windows whose sync counter freezes them for 0 to 1000 ms before their first
  frame, GTK 3 and GTK 4 windows and one with a dialog open there; then comes a click with the pointer at rest, after a
  move of 3 or of 150 pixels inside the window, a double click on the title bar, and a click during the freeze. In the
  cases `late` and `held` the extension's first report of where the window is waits until the pointer is on it, or until
  the button is down on it. The suite fails when the new window misses more clicks than on GNOME's own Xwayland, or gets
  them elsewhere (`N` windows for each case, 5 by default). `CASES="x:1000:during g3:1000:during"` are not default cases,
  because they come out red: on the bridge a click half way through the freeze goes to the window behind, since the new
  one is not there yet; on GNOME's own Xwayland it goes to the new one, which is a black box meanwhile. The suite runs on
  GNOME 46 too, without the cases `late` and `held` (the window extension needs GNOME 49), and needs python3-xlib and
  python3-gi with GTK 3 and GTK 4.
- `run_recordmonitor_guard.sh BRIDGE [guard|force]`: `-recordmonitor` while a second monitor is disabled and enabled
  again, `CYCLES` (default 10) times. On mutter older than 51 the bridge must refuse RecordMonitor and the shell must
  survive; `force` overrides the refusal and only reports whether the shell survives (see
  [install.md](./install.md#gnome-versions)). It needs PipeWire, WirePlumber, python3-gi, python3-xlib and PIL.
- `xsockets_test.sh`: the suites themselves. Most of those that start a gnome-shell are run up to that point beside
  other X servers, whose sockets and lock files must stay as they were (not `run_deb_flow.sh`, `run_install_flow.sh`,
  `run_role_cycles.sh`, `run_recordmonitor_guard.sh` and the pixel harness). It runs in a container only and takes no
  bridge.
