# Architecture

xwlbridge runs an X server (the engine) whose root window shows the desktop. A backend talks to the compositor: the picture comes in, input and clipboard go out.

## Components

| Component | Role |
|---|---|
| Engine | The X server clients connect to. One of `builtin`, `xvfb`, `xvnc`, `xwayland` (`-engine`). |
| Backend | Talks to the compositor. `gnome`, `wlr` or `auto` (`-backend`). |
| Agent | An ordinary X client of a stock engine. Used with `xvfb`, `xvnc` and `xwayland`. |

### Backends

- `gnome`: mutter's D-Bus APIs on the session bus: ScreenCast (PipeWire frames), RemoteDesktop (input through libei / EIS), the RemoteDesktop clipboard, and DisplayConfig (monitor layout, dynamic resolution, DPMS wake). For these it uses no xdg-desktop-portal and shows no permission dialog. It must run as the user inside the GNOME session. GNOME shows its screen-sharing indicator while the desktop is mirrored. It needs the `gnome` build feature.
- `wlr`: upstream's Wayland-protocol backend (wlr-screencopy / ext-image-copy-capture, virtual pointer and keyboard, data-control) for sway, labwc and other wlroots compositors. The default build has only this backend.
- `auto` picks `gnome` for mutter and `wlr` otherwise.

### Engines

- `builtin`: xwlbridge's own minimal X server, from upstream. It needs no extra packages. It implements a subset of X11: read-only XKEYBOARD from the compositor's keymap (`-noxkb` hides it), RandR monitors, CRTCs and modes, MIT-SHM including ShmCreateSegment, the core screen-saver requests (a client reads back what it set; the desktop does the blanking), and the bell (rung on the compositor's xdg_system_bell_v1 where present). It has no XInput2, no RECORD, no Composite and no MIT-SCREEN-SAVER.
- `xvnc`: TigerVNC's Xvnc, with its VNC listener confined to a private Unix socket. Complete X11. It resizes with the desktop. RealVNC's set-uid `/usr/bin/Xvnc` and any set-uid or set-gid server are refused. `-xserver PATH` picks the binary.
- `xvfb`: Xorg's Xvfb. Complete X11. Fixed size.
- `xwayland`: a rootful Xwayland on a private headless Wayland compositor inside xwlbridge. It never touches the user's session. Complete X11. It resizes. A few percent of frames can be torn during fast motion. Its compositor can offer Xwayland a Wayland seat (pointer, touch, gestures, relative pointer) on request; `-showwindows` makes one, puts its devices on the reverse master and sends the desktop's pointer on shown windows through it (motion, buttons, scroll frames); keys stay on XTest ([no-split.md](no-split.md), "Pointer input per engine").

The stock engines need the `xvfb` build feature and `xkbcomp`. They start with the X screen saver off (`-s 0 -p 0`: timeout 0 and cycle 0, also as the `xset s default` values), as GNOME's own Xwayland has it; a client's `xset s N` still sets a timeout.

## Data flow: builtin engine

```
 X client ----X11----> [ builtin X server ] <---> [ backend ] <---> compositor
 (xdotool, ffmpeg,       root window =            gnome: D-Bus,       (mutter or
  VNC server ...)        desktop picture          PipeWire, EIS       wlroots)
                         input, clipboard ------> input/clipboard out
                         <------ picture in
```

## Data flow: stock engines with the agent

```
 X client --X11--> [ Xvnc | Xvfb | Xwayland ] <--X11-- [ agent ]
                          root window                     |
                                                          v
                                                    [ backend ] <--> compositor
 agent: puts the captured desktop on the root window (MIT-SHM),
        mirrors cursor, keymap and screen layout,
        forwards the input its clients inject,
        bridges the clipboard.
```

## Session on demand

With the gnome backend the remote-desktop session runs on demand. It starts while an X client watches (DAMAGE), reads the screen or injects input. It stops after a while.

| Flag | Meaning |
|---|---|
| `-warm secs\|always` | Keep the session after the last activity. Default 10 s. |
| `-linger secs` | Keep it after an X client that read the screen (a screenshot tool) went away. Default 30 s. |
| `-alwayson` | Same as `-warm always`. |
| `-coldconnect none\|start` | Stock engines. Default `none` under `-showwindows` (a client that connects starts nothing; only its reads and input start the session, as with GNOME's own Xwayland), `start` otherwise (it starts it at once). |
| `-coldwait ms` | Builtin. A screen read may wait this long while the session starts. Default 2000. |

`-reclaim` recreates the session after the user stopped it from GNOME's indicator.

## Input path and attribution

Only XTest meant for the desktop is forwarded.

- `-xtesthelpers names`: programs whose XTest only drives windows on the bridge display. Default `xembedsniproxy,xpra`.
- `-xtestdrivers names`: programs whose XTest always reaches the desktop. Default: the VNC servers, the KVM clients, and TeamViewer's capture process ([names](troubleshooting.md)). Under `-showwindows` such a program keeps the core pointer and keyboard, whatever windows it has: XTest input goes to the master devices of the client that sends it, and the bridge gives every other client that creates a top-level window the reverse master. The `-showwindows` thread asks the X server for the client's pid (X-Resource) at its first top-level. The program's names are read from `/proc` as the client connects and kept until it is gone, because a server that goes to the background leaves the pid of a process that has ended. While the desktop's button is down in a window of the program's own, the X server sends the program's XTest to the reverse devices, where that window has the grab, so what it lets go then comes up on the core devices through the agent (`driver_let_go`). At no other time: a release on the reverse devices is then the desktop's own. Stock engines.
- `-xtestgrace ms`: keys a one-shot client leaves held stay down this long for another client to release. Default 1000.
- `-xtestpersist`: keep held keys like Xorg.

This is an accident filter, not a security boundary.

## Clipboard

`-clipboard auto|none|wlr|ext|session|xwayland` selects the path. `xwayland` relays the engine clients' selections X to X with the desktop's own Xwayland. It works while no remote-desktop session runs. `auto` takes this path on GNOME with a stock engine when the desktop's Xwayland answers. `-noprimary` stops bridging PRIMARY.

## -uidisplay

`-uidisplay display|auto|none` puts RealVNC Server's own UI process (vncserverui) on another X display, normally the desktop's Xwayland. `auto`, the display xwlbridge was started with, is the default for RealVNC Server started in a desktop session. A small preload library (`uihook/`), embedded in the binary, does this. The hook is written only into a directory owned by the user and writable by no one else.

## xwlbridge run and the display registry

`xwlbridge run [-display N] [--] command` runs an X tool on a running bridge's display. It finds the display through a registry in `$XDG_RUNTIME_DIR/xwlbridge-displays`. The command gets the engine's cookie when it needs one, Wayland hidden, toolkits pinned to X11 (GTK, Qt, SDL, Electron, Firefox, Clutter, winit) and Java's Robot set to read the screen through X11. `xwlbridge run -print` prints that environment. A command wrapped by xwlbridge gets the same environment, without the Java setting.

## -showwindows, -reverseinput, -a11ybus

- `-showwindows` (stock engines, experimental): X windows mapped on the engine display are shown natively on the desktop. The desktop's input on them goes to them only. `-showscreen`, given with it, shows the whole X screen as one window instead. Per-window decorations (`src/xvfb/decor.rs`, `-nodecorations` to opt out): a header `wl_subsurface` painted with cairo/pango `dlopen`, a drop shadow in a second `wl_subsurface` that takes no input, a content-vs-visible-frame `FrameGeom` conversion so winsync keeps working in client coordinates (the window geometry is header + content, with 12 px resize margins outside it, on every side the window is not tiled against, but still in the surface's input region, because mutter picks input by buffer box and input region), `FrameGeom::hit` with the resize zones, corners and dead pixels of the same X window on GNOME's own Xwayland (measured: `contrib/gnome-shell/tests/README-margins.md`), `_NET_FRAME_EXTENTS`, and presses on the frame handed to mutter's `xdg_toplevel.move`/`resize`. `decor_settings.rs` takes GNOME's live settings from `settings.rs` (settings portal, GSettings fallback), which has read them before the first window. Every shown window is on one Wayland connection, so one protocol error closes all of them: every `wl_surface` is made in `src/xvfb/reverse/surfaces.rs`, which keeps it out of mutter's Xwayland surface association (on mutter, surface numbers start at 4096, which GNOME's Xwayland reaches only with 4096 live Wayland objects; a surface that a number freed meanwhile by the bridge's other reader of the connection would put below that is made again), and an override-redirect window is a popup only of a shown window of its client that it overlaps or touches, as mutter requires of a popup. Any other override-redirect window (a splash screen, a notification, a menu clear of its client's windows) is a borderless toplevel of its own, which the window extension puts in its place; without the extension an override-redirect window is shown only as such a popup. A drag-and-drop picture is not shown, nor is a window off the screen or of at most 2x2 pixels. The desktop's input on shown windows comes through the master `xwlbridge-reverse`, which every X client with a top-level window (not override-redirect) gets as its ClientPointer when that window is created and when it is shown. The bridge's own X connections never get it: the window thread's has it already, and the agent's keeps the core devices (its focus window holds the core keyboard). The window thread knows them by their resource base: its own, and the agent's, which the agent publishes before it creates its first window and takes back when it stops, as the X server then gives the slot to the next client. The window thread outlives agents, so this holds across agent restarts.
 A drag a native Wayland app starts over a shown window is carried as XDND from the bridge's own source window D (InputOnly, override-redirect, never mapped) to the X window under it, as mutter's `meta-xwayland-dnd.c` does for its Xwayland: `src/xvfb/dnd/` holds the protocol machines (inbound and outbound) and `src/xvfb/reverse.rs` drives them, sending `XdndEnter`/`Position`/`Leave`/`Drop` from D and mirroring the target's status into the `wl_data_offer`. The other direction, an X app's drag that leaves its shown window, starts a `wl_data_source` from that window's surface and takes XDND through the bridge's proxy window P (InputOnly, override-redirect, mapped over the screen while the drag may reach it). D and P are excluded from every shown-window path by the bridge-window rule.
- The window manager's facts (stock engines). On GNOME's own Xwayland, mutter is the X window manager and sees the
  requests it acts on. On the bridge's display the bridge stands in for it, so the agent's one RECORD context
  (`src/xvfb/record.rs`; the same context that attributes XTest input) also records the requests a window manager
  must know about, and the replies to the grabs among them (`src/xvfb/wmfacts.rs`): SendEvent, SetInputFocus, the core pointer,
  button, keyboard and key grabs and ungrabs, WarpPointer, ForceScreenSaver, XInput's XIWarpPointer and its active
  and passive device grabs, XFIXES' HideCursor and ShowCursor, and MIT-SCREEN-SAVER's Suspend. Three more are
  recorded for their order only: CreateWindow, XKB's SelectEvents and the bridge's own XISetClientPointer say which
  clients asked for their keyboard's state changes before they had the reverse keyboard. The RECORD thread gives
  such a client the reverse master at once, unless it is a desktop driver (`-xtestdrivers`), and the `-showwindows`
  thread sends it the changes it has not heard from the X server (`src/xvfb/reverse/latekbd.rs`). The context is the
  same in every mode; the window manager's requests are read only under `-showwindows` (and `-showscreen`), from the
  context's start, and that mode's thread takes them through an eventfd it polls, in the order the X server handled
  them. An active grab (GrabPointer, GrabKeyboard, XIGrabDevice) is a
  fact only once its reply says whether it succeeded; a passive grab (GrabButton, GrabKey, XIPassiveGrabDevice) is
  one as it is made, without its outcome; and a request is one only at a length the server accepts. RECORD is never
  asked for key or pointer events. The X server reports every SendEvent, but the bridge reads a SendEvent only when
  it carries a ClientMessage of a type a consumer names: XDND's `XdndEnter`, `XdndPosition`, `XdndStatus`,
  `XdndLeave`, `XdndDrop` and `XdndFinished`, and Motif's `_MOTIF_DRAG_AND_DROP_MESSAGE` (the bridge interns them
  before it enables the context). Any other client message is not read (no fact, no data, no log line), and
  neither is a synthetic key or button event: XIM's `_XIM_PROTOCOL` and `_XIM_MOREDATA`, for one, carry the keys
  typed into an input method and the text it commits. Requests from the bridge's own connections are left out (but for that XISetClientPointer), known by the process the X server reports for a connection
  from the moment it connects, as the XTest input's attribution knows them.
  Xorg sends RECORD's data when it next sends output to any client: an active grab arrives at once (its reply is
  output), while a request that makes no output (an ungrab without crossing events, a Suspend, HideCursor or
  ShowCursor, a client's end) waits for the server's next output to some client, up to about half a second
  measured on an idle display. A consumer that must see one sooner (the end of a keyboard grab, of a suspend, of a
  hidden cursor) makes a round trip of its own while it waits for it. The thread logs every fact with `-verbose`
  (a `record fact:` line) and acts on some. A keyboard grab of a shown window that mutter's rules grant takes the
  desktop's shortcuts (`src/xvfb/reverse/grabs.rs`), and a grab of the core keyboard gets the desktop's keys
  (`coreroute.rs`). A pointer grab that confines the pointer confines the desktop's (`confine.rs`). No fact says that the
  X server ended a grab by itself, so the windows it hangs on are watched and the X server is asked when one of
  them changes (`grabend.rs`). A warp under a
  hidden cursor locks it for relative motion (`warps.rs`; the X server's own moves of its pointers, as its screen
  changes, are told apart by its RandR events, `src/xvfb/screenmove.rs`). A SetInputFocus from one
  shown window of a client to another moves the desktop's keyboard there (with the window extension). MIT-SCREEN-SAVER's Suspend
  becomes a global `org.freedesktop.ScreenSaver.Inhibit` on the session bus, one cookie per suspending X client,
  released when its last Suspend(False) arrives or the client goes (`src/xvfb/idle.rs`), so an X video player keeps
  GNOME from blanking and locking as it would on Xorg (the `gnome` build feature; without it the log says
  unsupported). Xorg sizes RECORD's interval lists from the context's ranges
  and aborts on an overflow, so every range of the context carries core requests, and the bridge checks the ranges
  against a model of Xorg's lists before it creates the context.
- `-a11ybus` (stock engines): a private AT-SPI bus for the display.
- `-reverseinput`: a second XInput2 master, `xwlbridge-reverse`. A desktop-side proxy types and clicks through it into windows on the display without echoing to the desktop.

`-a11ybus` and `-reverseinput` are used by `tools/x11-a11y-proxy`.

## Packaging units

Two systemd user units, both PartOf, After and Requisite of `graphical-session.target`, and WantedBy it. Both are hardened (NoNewPrivileges, MemoryMax=4G, ...).

| Unit | Runs |
|---|---|
| `xwlbridge-realvnc.service` | RealVNC Server (user mode, vncserver-x11-core) on the bridge, via `xwlbridge-ctl run`. |
| `xwlbridge.service` | The bridge display alone (`-nowrap`), via `xwlbridge-ctl --display run`, for X11 tools. |

## Code layout

| Path | Content |
|---|---|
| `src/main.rs`, `src/config.rs`, `src/xdisplay.rs`, `src/util` | Start-up and exit, the options, the check for another X server on a display number, helpers |
| `src/bridge` | X protocol server, input, keymap/XKB, capture, clipboard, backends (`wayland/`, `gnome/`) |
| `src/xvfb` | Stock engines and agent: `record.rs` the one RECORD context, `attrib.rs` whose XTest input it is and whether it is meant for the desktop, `wmfacts.rs` the window manager's facts from it, `idle.rs` their screen-saver suspends as GNOME idle inhibitors, `reverse.rs` -showwindows/-reverseinput (its `wl_registry`, `wl_pointer` and `wl_keyboard` handlers, X ClientMessage requests and PropertyNotify in `reverse/`), `crossing.rs` the desktop pointer's core crossings under the core pointer's sprite (the agent's park of its `PointerWindows` entry on the root, and what the X server withholds before it lands), `decor.rs`/`decor_settings.rs` window decorations, `grabpolicy.rs` mutter's policy for X keyboard grabs (its `xwayland-grab-access-rules`, read live with `gsettings.rs`, and `_XWAYLAND_MAY_GRAB_KEYBOARD`; `reverse/grabs.rs` keeps it for shown windows), `winsync.rs` the bridge's side of the window extension, `wmstate.rs` `_NET_WM_STATE`, `dnd/` drag and drop, `tray/` the X system tray, `settings.rs` GNOME's settings as XSETTINGS and X resources and for the decorations (`portal.rs` reads the settings portal for it, on a thread of its own: no window waits longer than half a second for it), `identity.rs` application identity and generated `.desktop` entries, `sessiond.rs` and `ime.rs` the Xwayland session scripts and IBus, `xserver.rs` which X server program runs, `rfb.rs` one RandR output per monitor on Xvnc, `wlhost.rs` private compositor for `-engine xwayland` and `seatwiring.rs` its seat's devices, `xrelay.rs` Xwayland clipboard relay, `a11ybus.rs` |
| `src/uidisplay.rs`, `uihook/` | `-uidisplay` |
| `src/childenv.rs` | `run` and the environment |
| `dynres/` | Upstream's RealVNC dynamic-resolution hook |
| `protocols/` | GNOME's gtk-shell protocol description, from mutter |
| `packaging/` | Installer, `xwlbridge-ctl`, the units, the Debian package |
| `contrib/gnome-shell` | The window extension and the lock-screen extension for GNOME Shell, and the container suites ([testing.md](testing.md)) |
| `contrib/legacy-remote-access` | Helpers for old remote-access apps ([legacy-remote-access-apps.md](legacy-remote-access-apps.md)) |
| `tools/x11-a11y-proxy` | Accessibility proxy (Python + GTK 4) |

## Exit statuses

| Status | Meaning |
|---|---|
| 0 | Stopped (SIGTERM, SIGINT or SIGHUP). |
| 1 | It could not start. |
| 2 | Wrong command line. |
| 69 | The X server engine or the desktop was lost. |
| 70 | Backend failure. |

When the wrapped command ends by itself, its own status is used. [troubleshooting.md](troubleshooting.md#exit-status-for-service-managers) has each case.

## Relation to upstream

xwlbridge is based on xwlrvnc by Patrick Gaskin (MIT, Copyright (c) 2026 Patrick Gaskin). The git history keeps all upstream commits. The tag `upstream-base` marks upstream v0.0.8.

From upstream:

- The fake X server backed by a Wayland display (the builtin engine).
- The wlroots backend.
- The dynamic-resolution hook (`dynres/`).
- The test approach.

Added here:

- A GNOME (mutter) backend.
- Stock X servers as engines, with a desktop agent.
- Packaging.
- An accessibility proxy.
- Work to make it a general-purpose bridge.
