# Accessibility of apps on the bridge's display

This page is for screen-reader users who run X apps that live on the bridge's display. There are two ways to use such apps with a screen reader on GNOME:

1. `-showwindows`: the app's windows are shown natively on the desktop. Their accessibility is then Xwayland's.
2. The proxy `tools/x11-a11y-proxy` (supported). Use it for apps whose accessibility tree must stay off the desktop, or that have no tree.

See [../tools/x11-a11y-proxy/README.md](../tools/x11-a11y-proxy/README.md) for the proxy itself.

The proxy is a GNOME-side program (Python + GTK 4, MIT). It needs a stock engine: `-a11ybus` and `-reverseinput` work on `xvnc`, `xvfb` and `xwayland` (the measurements below used `xvnc`). It shows each X top-level window of an app as a GNOME window with live pixels. The window holds accessible GTK objects generated from the app's AT-SPI tree. The proxy reads that tree on the engine's private bus (`-a11ybus`). Keyboard and pointer go to the app through the bridge's `-reverseinput` master.

The proxy mirrors GNOME's accessibility settings (high contrast, text scaling, cursor size, reduced motion) into the engine as XSETTINGS (the same 53 keys gsd-xsettings publishes on GNOME 50's Xwayland) and as X resources.

Apps without an accessibility tree (Tk, Xt/Athena such as xcalc, Motif) get one inferred from Tk's send, editres, the text they draw, their resource files and, optionally, OCR (a sidecar not in this repository).

## Quick start

The proxy is in a clone of this repository (`git clone https://github.com/kulogix/xwlbridge`), not in the release
bundle. Run these from the clone. `-engine xvnc` needs TigerVNC's Xvnc. Packages on Ubuntu/Debian (RHEL/AlmaLinux 10:
`python3-gobject gtk4 at-spi2-core`, plus `pip install --user python-xlib` because no repository packages python-xlib
there, and `-engine xwayland` instead of xvnc):

```sh
sudo apt install python3-gi gir1.2-gtk-4.0 gir1.2-atspi-2.0 python3-xlib dbus tigervnc-standalone-server
xwlbridge -backend gnome -engine xvnc -display 20 -a11ybus -reverseinput -nowrap &
tools/x11-a11y-proxy/x11-a11y-proxy --display :20 -- APP
```

## What was measured

Tests ran in real sessions: Ubuntu 24.04 "Ubuntu on Xorg" (native X11, Orca 46) and Ubuntu 26.04 with GNOME 50 (Orca 50). They used 11 probe apps. Orca speech was captured through a Speech Dispatcher logger.

- **Facts spoken** (name, role, state, value, typed echo, selection, where-am-I, flat review), bridge plus proxy compared with native Xorg:

| Toolkit | Bridge + proxy | Native Xorg |
|---|---|---|
| GTK 3 | 23/23 | the same or fewer |
| GTK 4 | 13/23 | 13/23 (the probe's Tab counts do not fit GTK 4's focus chain in any test setup) |
| Qt 5 | 23/23 | 22/23 |
| Qt 6 | 23/23 | 22/23 |
| Java | 22/23 | 21/23 |
| Electron | 23/23 | the same or fewer |
| GTK 3 menu | 4/4 | the same or fewer |
| Qt 6 menu | 3/4 | 2/4 |

- **App effects** (mnemonics, typing, slider keys, Space, accelerators, AT DoAction/SetValue, pointer, menus) were identical to native for every toolkit with an API: GTK 3, Qt 5, Qt 6 and Electron 8/8, Java 7/8, GTK 4 4/8, menus 2/2. The misses also happen natively.
- **Tab order** was identical to native for GTK 3, GTK 4, Qt 5, Qt 6, Java and Electron.
- **Apps without a tree** did better than natively. Tk: 3/4 facts. Motif and xcalc: 4/4 (native 1/4, only the key echo). On GNOME's Xwayland they are completely silent.
- **Settings carry-over** was equal to native for GTK 3, GTK 4, Qt 5, Qt 6, Java and Electron. Tk and Motif also get high contrast through the proxy.
- **Final proxy (0.1.0):** unit tests 24/24. The full parity suite with the release bridge reproduced these results. GTK 4's focus-order check counted 9 events against 10. This is an artefact of the test check after a fix. Speech and effects were identical.
- **Native comparison (no bridge):** on GNOME's own Xwayland, GTK 3, Qt 5, Qt 6, Java and Electron lose nothing against native Xorg. GTK 4 on GNOME 46 Wayland loses Orca's key echo. Tk, Motif and xcalc are completely silent.

## Known gaps

- Key repeat through the proxy runs at about 2/3 of the native rate. Holding a key for 1.5 s gave 23 characters against 35-36.
- GTK 4 apps must be started through the proxy (or with `AT_SPI_BUS_ADDRESS` set to the engine's bus). Otherwise they register on the desktop's bus.
- An assistive technology cannot move the focus to a mirror (GTK 4 refuses GrabFocus).
- Java's AT-SPI Value on buttons and check boxes is not mirrored.
- Electron and web content is mirrored as a group. Orca's browse mode and structural navigation are not available through it.
- Motif's own Tab traversal is not followed. The order is geometric.
- Motif gadgets (the OK, Cancel and Help buttons of standard dialogs) are not mirrored.
- Orca on GNOME 46 Wayland loses GTK 4 key echo. This happens natively, not only through the proxy.
- Without `-reverseinput` the proxy refuses clicks.
- The proxy restarts its AT-SPI reader if it freezes (at most 3 restarts a minute).

## Without the proxy

An app on the engine registers on the desktop's accessibility bus, and Orca may then follow a window nobody can see. With `-a11ybus` apps register on the display's own bus instead, but for a GTK 4 app that is started neither through the proxy nor as the bridge's wrapped command, and an app that looks for its bus in the display's first moments, before the bridge has named its own there.

With `-showwindows` the app's windows are visible and their accessibility is Xwayland's. In the tests where the app stays entirely on the engine, Orca's words were identical to Xwayland's for Java and Qt 6. `-showwindows` is experimental. With it the bridge itself publishes GNOME's settings (theme, high contrast, fonts, text scaling, cursor size) on the display, as XSETTINGS and X resources ([hidpi.md](hidpi.md#what-apps-learn)). The proxy's mirror then stays off, so Tk and Motif apps get no high contrast there, as on GNOME's own Xwayland.

On a display without `-showwindows`, settings such as high contrast reach engine apps only through the proxy; `--settings-only` runs its mirror alone (3/3 with it, 0/3 without).

## `-a11ybus`: a private accessibility bus for the display

Without anything on their X display that names one, toolkits find their AT-SPI bus through the session D-Bus. Apps on the engine then register on the desktop's bus. A screen reader follows windows nobody can see and reads them while the keyboard goes elsewhere.

With `-a11ybus` the bridge starts a `dbus-daemon` with at-spi2-core's `accessibility.conf` (the registry is activated on it) in its private 0700 directory. It announces the bus in two ways:

- As the `AT_SPI_BUS` property on the engine's root window. GTK 3 and Qt read it before asking the session bus (measured). Electron and Java/ATK use the same libatspi lookup and do the same.
- As `AT_SPI_BUS_ADDRESS` in the wrapped command's environment. GTK 4 needs this variable. It asks the session bus first and reads the root property only when that fails. A GTK 4 app started on the engine any other way (a terminal with `DISPLAY=:20`, a service) still registers on the desktop's bus (measured). `x11-a11y-proxy -- COMMAND` sets the variable too. The proxy reports a GTK 4 app it finds on the desktop's bus.

The bus stops with the bridge. It needs at-spi2-core (`/usr/share/defaults/at-spi2/accessibility.conf`) and `dbus-daemon`. Without them the bridge warns and goes on without the bus.

## `-reverseinput`: a master device for input that comes from the desktop

The engine's core pointer and keyboard carry the display clients' input (VNC viewers, automation) to the desktop. They must reach no X window there. Without this flag the agent keeps an input-only window over the whole screen for that, which also swallows other devices' clicks. With the flag:

- The agent creates an XInput2 master device `xwlbridge-reverse` (pointer and keyboard, each with an XTest slave).
- The input shield stays down. Instead the agent holds an active XInput2 grab of the virtual core pointer (device 2). The core pointer is the display clients' pointer: it must follow their XTest and VNC input, because clients read it back with QueryPointer and warp it, and the agent forwards its motion, warps included; held by the agent's grab, it reaches no X window. The agent focuses the core keyboard on an input-only window of its own, re-asserted every 500 ms, so the display clients' keys reach no X window either, except while another client has the core keyboard: its keyboard grab, or its focus until the agent takes it back.
  The grab has costs, measured against GNOME's own Xwayland in the same session (`run_grabs.sh`). A client's `XIGrabDevice` naming device 2 gets AlreadyGrabbed on the bridge where Xwayland grants it, and so does a core `GrabPointer` from a client whose ClientPointer is still the core pointer because it creates no top-level window other than override-redirect ones: `xprop`/`xwininfo`/`xkill`-style "click to select" and override-redirect-only clients such as rofi and slop. A desktop driver (`-xtestdrivers`) has the core pointer whatever windows it has. Such a client's `GrabKeyboard` holds the core keyboard rather than the reverse one; while it does (and no client holds the reverse keyboard), the -showwindows thread types the desktop's keys on the core keyboard instead, so dmenu and rofi get them, with the desktop's modifiers, locks and key repeat, while an X window has the desktop's keyboard focus, as on Xwayland (`src/xvfb/reverse/coreroute.rs`). Grabs from a client with a shown window match Xwayland: GTK 3's `gdk_seat_grab`, core `GrabPointer`/`GrabKeyboard` and a passive `GrabButton` take the reverse master, its ClientPointer. Having two master pointers has a cost of its own: the X server's multi-pointer crossing rule (`HasPointer` and `FirstPointerChild` in `dix/enterleave.c`, read in the source) withholds the desktop pointer's core `EnterNotify` and `LeaveNotify` from the window in device 2's `PointerWindows` entry, and its ancestors' virtual ones, which a core-event toolkit (GTK 2, Tk, Xt) needs to highlight a button and to click it. That entry is the window under device 2's sprite (the screen centre unless a display client moved it) until a grab of device 2 changes window, which puts it on the grab window (`ActivatePointerGrab` in `dix/events.c`). So whenever device 2's sprite changes window, the agent moves its grab to its own window off the screen and back to the root (`src/xvfb/crossing.rs`, `Park`): parked on the root, the entry touches no client window, and the X server sends every client window's crossings itself, in order and without `send_event`, also to a client that grabs the desktop pointer and with `-reverseinput` alone (`run_grabs.sh`: the client's whole ordered sequence of core crossings is Xwayland's). The grab off the screen carries a copy of device 2's cursor, so display clients (XFixes readers, Xvnc's viewers) see the same cursor image throughout; a grab kept off the screen would have shown them the root's cursor wherever device 2 is (measured on Xvfb and Xvnc). The image is the same, but each park is two cursor changes to them: an XFixes reader gets two `DisplayCursorNotify` (the copy, a cursor of its own with a serial of its own, then the sprite window's cursor again), and every Xvnc viewer two cursor messages. What remains: the moment between a change of device 2's sprite window and the park, two round trips of the agent, in which the rule withholds the crossings of the new window and its ancestors. A display client moving device 2, or a window that maps, goes or moves under it, starts that moment; most often the bridge does: the shown window the desktop pointer enters goes on top in X (so that the reverse pointer hits it and not a window stacked above it there), and when it covers device 2's position, that raise moves device 2's sprite into it before the reverse pointer's own crossing. So moving between two shown windows that both cover device 2's position (a dialog centred over its main window, a maximised window under a smaller one) starts the moment for the very crossing into the raised window. With `-showwindows` the bridge reads the desktop pointer's XI2 crossings there and sends the withheld core events itself: they have `send_event` set and come after the X server's own events of that crossing, an ancestor that the pointer enters or leaves itself also gets the X server's event with detail Inferior beside the right one, none is sent while a client grabs the desktop pointer, and a connection of the bridge's own that selects those windows' core crossings tells it which ones the X server sent after all (the park landed first). For the bridge's raise, it checks device 2's sprite against where it was before the raise when it reads the crossing (the raise and the motion into the window normally leave together, so no park lands between them; rarely a round trip the bridge makes in between for an X client's request that RECORD has just reported, such as a pointer warp or a screen-saver suspend, splits them, the park can then land first, and the window gets the X server's EnterNotify and a duplicate one from the bridge): the raised window's `EnterNotify` is the bridge's (`send_event` set) and reaches the client before a click or wheel step of the same frame, also when the park landed before the bridge read the crossing; in a top-level with X child windows, the child's `EnterNotify` (from the X server) comes before the bridge's virtual ones on its ancestors, where a server with one pointer sends the ancestors' first (`src/xvfb/reverse/testbed.rs`, the raise tests). A window that one request maps (or moves) under both pointers moves device 2's sprite first, so its EnterNotify is withheld before anything can select it: the bridge infers it from where the pointer came from (another top-level or the root, whose LeaveNotify it hears), but not for a move within one top-level from a window it does not watch, nor a LeaveNotify withheld that way; with `-reverseinput` alone nothing sends the moment's events. While parked, the root's own crossings (detail Inferior: the desktop pointer between the root's background and a top-level, which on the bridge happens at the start and when the window under it goes) are withheld, and the bridge sends them after the crossing's other events. A click or wheel step right after a motion waits one round trip to the X server when such an event may be due (in that moment, with the pointer on the root's background, or right after the bridge raised a window that covers device 2's position), so that it goes first. The state of the events the bridge sends is the X server's for a client that uses XKB (every Xlib client does): the reverse keyboard's modifiers and layout group as `XkbComputeDerivedState` and `XkbGrabStateFromRec` make them from the XI2 crossing's base, latched and locked ones; to a client that never initialised XKB the X server gives its own keyboard's compatibility state instead (`XkbFilterEvents`), which a sent event cannot follow. Grabbing the core pointer's slaves instead would float them (an XI2 grab detaches a slave for its duration), which freezes the core pointer for the display clients.
- Raw events from the reverse master are never forwarded to the desktop, because they are the desktop's own input coming back. `XWLBRIDGE_REVERSE_ECHO=1` turns that off for testing.
- The reverse master's keyboards get the desktop's whole keymap, as GNOME's own Xwayland holds it: every input source of the set plus the layout GNOME adds for the locale (`us` for the C and en_US locales), loaded again whenever the desktop's keymap changes, with the active input source as their layout group. An app the proxy types into reads its keys with the reverse master's keymap, so the person's keys give the characters of the desktop's layout (AltGr, umlauts, dead keys, Cyrillic), and under a non-Latin source the app still finds the Latin layout's c and v for Ctrl+C and Ctrl+V (GTK 3 and Qt look in the keymap's other layouts), as on GNOME's own Xwayland. A switch between the sources of a set is a group change: the bridge hears of it from the GNOME backend (from GNOME 49 on) while a remote-desktop session's keyboard reports it (without a session it keeps the layout it had, as the core keyboard does). The core keyboard keeps the active input source alone (the forward path). With `-showwindows` the reverse thread does all of this instead, from the keymap and the layout GNOME tells its own keyboard ([no-split.md](no-split.md)).

A client drives it by making the reverse master its ClientPointer (XISetClientPointer with window None) and using core XTest. It focuses an app's window with XISetFocus on the reverse keyboard. The engine needs Composite (Xvfb, TigerVNC's Xvnc and Xwayland have it). Otherwise the shield stays and a warning is logged.

Both flags are off by default.

## Testing

Unit tests for the proxy (need PyGObject with the GTK 4 and Atspi typelibs):

```sh
python3 -m unittest discover -s tools/x11-a11y-proxy/tests -p test_unit.py
```

There are 24 tests. Container tests are in `tools/x11-a11y-proxy/tests/*.sh`. They need a GNOME test-bed image; see [tools/x11-a11y-proxy/tests/bed/README.md](../tools/x11-a11y-proxy/tests/bed/README.md).
