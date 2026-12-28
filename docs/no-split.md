# Keeping an X app entirely on the bridge (no split display)

## Background: the split display

xwlbridge's X display is for the parts of a program that need the whole desktop: reading the screen, injecting input, the global clipboard. Nobody sees the windows that are opened *on* it. On the stock engines the bridge's agent holds Composite redirection, so client windows never reach the screen it mirrors. The built-in engine draws none.

The clipboard is one of those parts. With `-clipboard xwayland` (and `-clipboard auto` on the GNOME backend with a stock engine, when the desktop's Xwayland is reachable) the bridge relays CLIPBOARD and PRIMARY through the desktop's own Xwayland, so xclip, VNC servers and automation on the bridge's display see and set the same selections as the desktop's Wayland apps. Measured on GNOME Shell 50.1, xvfb engine, `contrib/gnome-shell/tests/run_clipboard.sh` (2026-10, container, no network): 0 B to 80 MiB in both directions, text and `image/png`, byte-identical; a Wayland reader that stops after 64 KiB of a 16 MiB X value does not shorten the next reader, which gets all 16 MiB; an X owner that goes away after the first INCR chunk fails the Wayland reader (`wl-paste` exits 1, "Nothing is copied") instead of succeeding with 0 B; a 0-byte Wayland value reaches X as an empty property at once (xclip exits 0, 0 B, about 10 ms) instead of timing out; and a value over the 64 MiB cap is streamed through both ways instead of being refused or truncated: the relay passes INCR chunks straight from the owner to the reader, keeping only a few in memory, so 80 MiB arrives byte-identical in CLIPBOARD and PRIMARY (there is no size limit). Reading a 1 KiB value took p50/p95 8/9 ms Wayland to X and 30/33 ms X to Wayland over 20 copies (setting the value first: 2.6-2.7 s and 89/92 ms, the Wayland one dominated by the harness waiting for wl-copy). The suite took 121 s. Focus came from the harness's `wl-copy --foreground`, a keyboard device from `rd_devices.py`; the suite keeps the whole run under ten minutes.

When the relay is not selected (no reachable desktop X display, no `DISPLAY`, or `-clipboard session`), the fallback depends on the backend. `-clipboard session` is GNOME's remote-desktop clipboard and bridges nothing on the wlr backend, as `-clipboard none` does everywhere. GNOME's remote-desktop clipboard is text only and CLIPBOARD only: without `-showwindows` only while a remote-desktop session runs, with `-showwindows` at any time while the desktop is unlocked, through a remote-desktop session the bridge creates and never starts (no sharing indicator). With `-clipboard auto`, `wlr` or `ext`, the wlr backend uses the compositor's data-control clipboard: text only, CLIPBOARD and PRIMARY (CLIPBOARD only with `-noprimary`), at any time, with no session. Stock engines refuse a Wayland value larger than one X request (no INCR); the built-in engine carries values up to 64 MiB. `-clipboard none` bridges nothing. `xwlbridge-ctl doctor` prints which path a run with the current settings and environment uses and how to get the relay.

So there are two kinds of programs:

| kind | examples | how to start it |
|---|---|---|
| **tools that show no window** | xdotool, xte, scrot, xwd, maim, import, ffmpeg x11grab, GStreamer ximagesrc, x11vnc, x0vncserver, xclip, PyAutoGUI and Java Robot scripts | on the bridge: `xwlbridge run -- TOOL ...` (or as the bridge's own command) |
| **programs whose windows you use** | OBS, SimpleScreenRecorder, a VNC *viewer*, RealVNC Server's status window | on the desktop as usual; only their capture is pointed at the bridge's display (the recipes below) |

`xwlbridge run` and the bridge's own command put every window of the program on the bridge's display. They set `DISPLAY` to it, remove `WAYLAND_DISPLAY` and pin GTK, Qt, SDL, Electron, Firefox, Clutter and winit to X11 (`xwlbridge run -print` shows the exact environment). That is what a tool needs. It is wrong for a program whose windows you want to see. Never export the bridge's `DISPLAY` for your whole session: every X app you start would disappear onto it.

In the recipes, `:20` stands for the bridge's display.

## Recipes

**SimpleScreenRecorder** (measured: GNOME 50, xvnc engine; 248 frames of the composited desktop, with GNOME's top bar):

```sh
DISPLAY=:20 XDG_SESSION_TYPE=x11 simplescreenrecorder -display :0
```

Its recorder opens `$DISPLAY` (the bridge). Qt's `-display :0` puts its window on GNOME's Xwayland. With `XDG_SESSION_TYPE=wayland` it waits on a warning dialog instead of recording.

**OBS Studio** (measured: OBS 32.1, xvnc engine; prefer OBS's own *Screen Capture (PipeWire)* source when it is enough):

```sh
QT_QPA_PLATFORM=xcb obs &
```

Then Sources → **+** → *Screen Capture (XSHM)* → **Advanced Settings** → **X Server** = `:20`. Minimise or crop OBS's own window, which is part of the desktop it records.

**x11vnc** shows no window. Run it on the bridge with `xwlbridge run -- x11vnc ...`. Started by hand from a desktop terminal it needs `env -u WAYLAND_DISPLAY x11vnc -display :20 ...`, because x11vnc 0.9.17 exits ("Wayland display server detected") whenever `WAYLAND_DISPLAY` is set.

**ffmpeg / GStreamer** take the display as an argument and have no window:

```sh
ffmpeg -f x11grab -video_size WxH -i :20 out.mkv     # WxH: the bridge display's size (xdpyinfo)
gst-launch-1.0 ximagesrc display-name=:20 ! ...
```

**RealVNC Server** under the bridge: `-uidisplay auto` puts its status window, tray icon and dialogs on GNOME's Xwayland while it remotes the bridge's display.

**VNC viewers, remote-desktop clients, anything you look at**: start them normally. They do not need the bridge.

## Programs that cannot be split

A program with a single X connection for both its windows and its capture cannot be split. Examples: flameshot's capture overlay, gpick, xzoom, gromit-mpx, screenkey, and Wine programs that both capture the desktop and show a window (a Wine process has one display).

On the bridge they capture correctly but their windows are invisible; on the desktop they see only Xwayland. `-showwindows` (experimental, below) shows the windows of a program that runs entirely on the bridge on your desktop; it was tested with the apps listed under "Measured comparison", not with each program named here. Their GNOME/Wayland equivalents (the Screenshot portal, GNOME's colour picker and magnifier) are the other choice.

## The no-split options

These options keep an X app entirely on the engine and still show it on GNOME. They need a stock engine (xvnc, xvfb or xwayland).

- `-showwindows` (experimental): X windows mapped on the engine display are shown natively on the desktop. The desktop's input on them goes to them only. Ordinary windows, dialogs, utility windows and toolbars that do not draw their own title bar get one from the bridge, like the one GNOME draws around X11 windows, and invisible resize zones outside the window on all four sides, where GNOME's own Xwayland has them (see below). Splash screens, docks, menus, tooltips and notifications get none.
- `-showscreen` (experimental, used with `-showwindows`): the whole X screen as one window (no per-window header; it is one window).
- The accessibility proxy (`tools/x11-a11y-proxy`, supported): shows each X top-level window as a GNOME window with live pixels and accessible objects.

### Start each option

```sh
xwlbridge -backend gnome -engine xvnc -showwindows APP
xwlbridge -backend gnome -engine xvnc -showwindows -showscreen APP
```

`-engine xvnc` needs TigerVNC's Xvnc (`sudo apt install tigervnc-standalone-server`); `-engine xvfb` and
`-engine xwayland` work too.

The proxy (from a clone of this repository; its packages are listed in [accessibility.md](accessibility.md#quick-start)):

```sh
xwlbridge -backend gnome -engine xvnc -display 20 -a11ybus -reverseinput -nowrap &
tools/x11-a11y-proxy/x11-a11y-proxy --display :20 -- APP
```

## Measured comparison

Measured with 7 apps in headless GNOME 50 containers. These were functional checks. The reference is the app on GNOME's Xwayland.

| setup | checks passed | notes |
|---|---|---|
| Reference: app on GNOME's Xwayland | 34/38 | XSHM and SimpleScreenRecorder record black, x11vnc dies, RealVNC viewer black |
| `-showwindows` | 37/38 | the miss: onboard opened on top of its target. This was before the window extension, when GNOME placed every new window itself |
| `-showwindows -showscreen` | 38/38 | |
| Accessibility proxy as a way of showing windows | 29/38 | popups clipped, among others |

Latency and accessibility:

| measure | Xwayland | `-showwindows` | `-showwindows -showscreen` |
|---|---|---|---|
| key to frame, mean | 11.6 ms | 11.4 ms | 13.6 ms |
| click to frame, mean | 9.9 ms | 17.4 ms | 27.7 ms |
| zoom focus tracking | 39 px off | 0-1 px off | 49-51 px off |

With `-showwindows`, Orca words are identical to Xwayland for Java and Qt 6. Idle cost is about 0.

## Release acceptance

Ubuntu 26.04 VM: `-showwindows` with xcalc and a GTK 3 app passed 6/6. Both GNOME windows appeared within 0.9 s. Typing and clicks from the machine's own keyboard and mouse reached the app. The windows went away when the bridge stopped.

## Limits of `-showwindows`

- Grabs. The agent holds the engine's core pointer for the display clients, so a client that creates no top-level window other than override-redirect ones (`xprop`/`xwininfo`/`xkill`-style click to select, rofi, dmenu), or one on the list of desktop drivers (`-xtestdrivers`: VNC servers), cannot grab the pointer; its keyboard grab is of the core keyboard, which gets the desktop's keys while the grab lasts, as on GNOME's own Xwayland. The X server would also withhold the desktop pointer's core crossing events from the window under the core pointer's sprite (a rule of the X server's multi-pointer code, read in its source): the agent parks that pointer's crossing state on the root at every change of its window (the bridge sends the withheld events itself in the moment before); [accessibility.md](accessibility.md#-reverseinput-a-master-device-for-input-that-comes-from-the-desktop) has the measured costs and that rule.
- Decorations are drawn by the bridge by default: a header with the title and GNOME's button layout, drag by the header, double-click to maximise, resize from outside the visible frame on all four sides, as on GNOME's own Xwayland. Of the buttons that GNOME's `button-layout` names it draws those GNOME's own X11 frame draws: minimise always, maximise unless the window has a fixed size, close unless the window removes it. Minimise and maximise do nothing when the window's features (the same ones behind `_NET_WM_ALLOWED_ACTIONS`) do not have the action, such as both on a dialog and minimise on a skip-taskbar window; close and the restore of a maximised window always work. A window that declares its own title bar (`_GTK_FRAME_EXTENTS`, `_MOTIF_WM_HINTS` decorations 0) keeps it. `-nodecorations`/`decorations=off` restores the 0.2.0 look (no header; Super+drag still moves a window).
- Shaped windows keep their shape: an XShape bounding region (xeyes, oclock, round clocks, shaped splash screens and OSDs) masks the pixels outside it to transparent, the same as GNOME's own Xwayland, and a shape change while the window is shown follows within a frame. The input shape (and the bounding shape, which also limits input) becomes the surface's input region, at the desktop scale, so clicks in a shape hole and on a click-through overlay (Electron's `setIgnoreMouseEvents`, game crosshairs) reach the window below instead of the shaped one; a framed window keeps its own header and resize margin, and a press in a client input-shape hole inside its content is not injected. The clip shape needs no mapping (the X server already clips the window's contents, and mutter ignores it).
- Window opacity. `_NET_WM_WINDOW_OPACITY` on a shown X window (Qt's `setWindowOpacity`, GTK's `gtk_widget_set_opacity`, Java's `Window.setOpacity`, Electron's `setOpacity`, `transset 0.5`, a fade that animates it) makes the window translucent on the desktop at mutter's own 8-bit value, `(guint8)(v * 255 / 0xffffffff)`: the client's property is read at map and on every change, and the change reaches the desktop at most once per frame. The extension sets it on the window actor's content and the bridge's header alike (the frame is covered too), as mutter sets it on the window's surface; a map, minimise or restore animation does not lose it. Popups stay opaque (GNOME's own Xwayland applies the property to the window the popup belongs to as well; the window extension does not reach a popup's actor). Needs the window extension's `opacity` feature; without it shown windows stay opaque, as before 0.4.0. There is no alpha modifier on this mutter (the registry has no `wp_alpha_modifier_v1`), so the extension is the mechanism.
- Window positions. With the window extension running ([extension.md](extension.md), installed and enabled by default) an X window and its GNOME window keep one position: a window that moves or resizes itself (a drag handle, a Qt dock, an animation) moves on the desktop too, kept inside the monitor's work area, and the X window follows the desktop's moves, tiling and maximising; a window that asks for a position (USPosition, PPosition other than 0,0) opens there; the X stacking order is the desktop's (a `_NET_WM_STATE_BELOW` window is lowered under every normal window, even while focused); an app's raise (XRaiseWindow) is a raise without focus while the app holds the keyboard or its `_NET_WM_USER_TIME` is not older than the focused window's, else it demands attention, and its lower (XLowerWindow, or a ConfigureWindow Below without a sibling) lowers the window (both need the extension's `restack` feature); an activation request is decided by GNOME's own rule: an app holding the keyboard activates its own windows at any time, another app's request only when its timestamp (translated from X server time) is not older than the last user input desktop-wide, and a pager request (`wmctrl -a`, `xdotool windowactivate`) is trusted like the keyboard's owner; otherwise, and always while a native GNOME window has the keyboard (the terminal you type the command in, for example), the window demands attention (at most once per 3 s per window). Focus on map follows GNOME's rules too, with the window extension: a window whose `_NET_WM_USER_TIME` is 0 or older than the focused window's, or whose `WM_HINTS` input is false and has no `WM_TAKE_FOCUS` (some on-screen keyboards; onboard has `WM_TAKE_FOCUS` and takes it: [limitations.md](limitations.md)), does not take the keyboard when it opens; clicking such a window, or an override-redirect toplevel, raises it but leaves the keyboard where it was. The root's `_NET_CLIENT_LIST` lists the managed shown toplevels in management order and `_NET_CLIENT_LIST_STACKING` bottom to top (the desktop's true order with the extension, else X's), and the pagers' `_NET_CLOSE_WINDOW` (WM_DELETE_WINDOW, else the client's connection goes) and `_NET_RESTACK_WINDOW` work, so wmctrl -l/-c and xdotool search find and close them. Without the extension (as in 0.1.2) X window positions are not kept when a window opens: GNOME places toplevels, and a client that moves its own window with a button held moves it inside X only: the window does not follow on the desktop, and the pointer mapping is held steady until release. Activation and attention still reach GNOME through `xdg_activation_v1`: a granted `_NET_ACTIVE_WINDOW` request activates the window with a token naming the surface that has the input and its serial, as GNOME checks it, while urgency, `_NET_WM_STATE_DEMANDS_ATTENTION` and a refused cross-app activation ask GNOME to show the window is ready (a raise that would not take focus is the one request not carried out, and an urgency the app clears cannot be withdrawn on the desktop). An app started from a GNOME launcher (the dash, the app grid, a `StartupNotify=true` .desktop or a notification action) completes its launch through its `_NET_STARTUP_ID`: the spinner ends at once, focus follows GNOME's rule and the launch workspace is used, as on GNOME's own Xwayland. Either way a client's move-resize (`_NET_WM_MOVERESIZE`), maximise (one axis or both with the extension's `maximize-axes`), fullscreen and iconify (`WM_CHANGE_STATE`, as `xdotool windowminimize` sends it) requests are carried out; `_NET_WM_MOVERESIZE_CANCEL` is accepted as a no-op (the desktop's interactive move or resize is mutter's own grab, so there is nothing in the bridge to cancel). An interactive resize of a window whose `WM_NORMAL_HINTS` give resize increments (terminal cells), a base size or an aspect ratio (video players) ends on a whole step: while the desktop resizes it the bridge gives the X window the size GNOME's own Xwayland gives it. Increments snap it down to whole cells. Under an aspect ratio a dragged corner goes to the closest size the ratio allows and a dragged side takes the other dimension with it, so the window can become larger than the desktop's configure asks (xdg-shell calls that size a maximum; mutter takes the committed one). The bridge knows the side only of a resize that starts on the window's frame, on the border of a window that draws its own title bar, or by `_NET_WM_MOVERESIZE`: one made with Super and a mouse button or the keyboard is treated as a corner's. When one side is dragged, GNOME's own Xwayland also keeps a window with an aspect ratio centred on the other axis; a shown window's top or left edge stays where it was. Popups are shown where the X client placed them, anchored to the parent's current position; one that does not fit the monitor is clipped, not slid. A popup whose X window moves while it is up (a combo list re-placed, a menu the client moves) is moved in place with xdg-shell v3's `xdg_popup.reposition`, keeping its grab without a new popup or flicker; a move onto another parent, and a compositor older than v3, still hides and shows it again. While the desktop says a shown window is `suspended` (xdg-shell v6: minimised, on another workspace or fully occluded), its X damage is held and no buffer is copied or committed, so the first frame after it shows again is current. An override-redirect window that is not a menu of a shown window (a splash screen, an OSD or notification toast, rofi/dmenu, a Wine unmanaged popup, conky's `own_window_type override`, a screenshot selector, a tray app's own menu with no window of its own) is shown as a borderless toplevel at its X position instead (but GNOME's top bar and Ubuntu's dock stay in front of it, and a low one at the top edge of the screen is moved down, see [limitations.md](limitations.md)), above normal windows and on every workspace, never in the taskbar or Alt+Tab and never given the keyboard, as mutter shows every mapped override-redirect X window on GNOME's own Xwayland; the client's own moves and resizes follow it without being kept inside the work area, an override-redirect window that asks for a position inside the top bar is shown there, behind the bar, when it is high enough (0,0 stays 0,0 from 42 pixels of height, with the window extension's `or-unconstrained` feature: the position is applied as a user move, for which mutter keeps only a quarter of the height, 10 to 75 pixels, inside the work area; a lower window is moved down that far) while X keeps the client's position; without the feature it is shown just below the top bar (mutter's constraint for toplevels), and when the desktop gives such a window the keyboard the X focus stays where it was (a keyboard grab such as rofi's gets the desktop's keys while an X window has the keyboard, as on GNOME's own Xwayland, and display clients' XTest keys too). A SPLASHSCREEN, NOTIFICATION, DOCK, DESKTOP, TOOLBAR or UTILITY window, an explicitly NORMAL window and a DIALOG always become such a toplevel; an untyped window, MENU, POPUP_MENU, DROPDOWN_MENU, TOOLTIP or COMBO stays a popup while it touches a shown window of its client. This needs the window extension's `initial-position` and `move-resize` features; without them such a window is shown only where it can be a popup (it touches a shown window of its client), as before 0.4.0. With `initial-state`/`stick` missing but those two there, it is shown and the state or all-workspaces parts are left to the desktop. Keyboard enter sets X focus for input-taking windows (including clients advertising WM_TAKE_FOCUS, which also receive that notification); leaving all shown windows still clears X focus, and an X client's own `XSetInputFocus` to another of its shown windows moves the desktop's keyboard there too (without a raise), as on GNOME's own Xwayland, while the client has the keyboard.
- Window state (`_NET_WM_STATE`). The bridge is the engine display's window manager, so it owns each shown window's `_NET_WM_STATE` as mutter does on GNOME's own Xwayland. It reads the state a client wrote before mapping the window once, then writes the property from its own state in mutter's order, and deletes it when the client withdraws the window. `WM_STATE` and the managed `_NET_WM_STATE` are its first requests at the map, before anything else of the show, as mutter writes them at manage before the client sees its map, so a GTK 3 window draws its first frame with them (unfocused, `:backdrop`, until the desktop focuses it) instead of redrawing for them; a window the bridge then does not show after all gets its own pre-map `_NET_WM_STATE` back and no `WM_STATE`. After map a client changes its state by asking (the `_NET_WM_STATE` client message); a client's own write of the property changes nothing, as with mutter, and is replaced at the bridge's next write. The property says what the desktop does with the window: maximised and fullscreen; modal for a window that was modal when it was mapped (it is shown as a modal dialog); `_NET_WM_STATE_FOCUSED` while the desktop shows the window focused, with or without the window extension (GTK 3 then draws an unfocused window `:backdrop`, as on GNOME); keep-above and keep-below once the window extension was told them (keep-below with feature `below`). With the window extension (`window-type`), a window's declared `_NET_WM_WINDOW_TYPE` is the type mutter sees, as on GNOME's own Xwayland: a UTILITY or TOOLBAR palette or toolbar that maps does not take the keyboard (so the second Ctrl+P in a GIMP or LibreOffice-style palette reaches the main window), a SPLASHSCREEN is placed as a splash, and the type's skip-taskbar and stacking rules apply. Keep-above, keep-below and attention a window already asked for when it was mapped (its pre-map `_NET_WM_STATE`, or `WM_HINTS` urgency) are in force from its first frame, as mutter applies an X window's initial state at manage, through the window extension's `initial-state` feature. Two atoms say what was asked rather than what the desktop does: demands-attention is in it once the extension was told it, although GNOME flags only a window that is covered, minimised or on another workspace (so a window in full view that asked has the atom where GNOME's own Xwayland has none, and a TOGGLE of ABOVE, which tests it, then removes keep-above where GNOME's adds it); and a modal asked for after map is kept, as mutter keeps it, although the window does not become a modal dialog then. Skip-taskbar is carried out when the window extension has `skip-taskbar`: the effective value is mutter's (the client's hint plus what the window type forces: a UTILITY/TOOLBAR/MENU/SPLASHSCREEN window leaves Alt+Tab and the dash with no hint, as on GNOME's own Xwayland), announced in `_NET_SUPPORTED`. Skip-pager is written as mutter would (the shell reads only skip-taskbar, so it changes nothing on the desktop). `_NET_WM_STATE_STICKY` follows the window being on all workspaces by request, with the window extension (`sticky`). A state nothing carries out (sticky, below, skip-taskbar or hidden without the extension's feature for it) is neither set nor announced in `_NET_SUPPORTED`. `_NET_WM_STATE_HIDDEN` follows GNOME's own showing state with the window extension (`hidden`), so an app learns a minimise, a restore and the desktop being shown; a window on another workspace does not have it, as on GNOME (its `WM_STATE` is Iconic there, see below). As on GNOME, a `_NET_WM_STATE_HIDDEN` request does nothing, `_NET_WM_STATE_STAYS_ON_TOP` alone is not keep-above, and there is no shading. The bridge publishes `_NET_WM_ALLOWED_ACTIONS` for a managed toplevel exactly as mutter computes it from `_MOTIF_WM_HINTS`, `WM_NORMAL_HINTS`, the window type and skip-taskbar (measured on GNOME 50.1's own Xwayland: one fixed axis changes nothing, a fixed size in both axes also takes fullscreen, Motif's resize bit changes nothing, a TOOLBAR or a SPLASH window has no functions, and a fullscreen window loses move, resize and maximise until it leaves fullscreen; BELOW and CHANGE_DESKTOP only when the extension has `below` and `workspace`), and at the moments mutter writes it: while it manages the window, when a property it reads at manage made it work the window's features out again (a `_MOTIF_WM_HINTS` or `_NET_WM_STATE` that is there, whatever it says; a window type other than NORMAL; `WM_NORMAL_HINTS` that are not mutter's own defaults, which a GTK 3 window that asks for no size writes: it has no hint), and afterwards only when close, minimise, move or resize changes (a change of maximise alone leaves the hint as it was), so a plain window has none, and refuses the requests those actions guard: a maximise or fullscreen the window does not allow, an iconify without minimise, and an interactive move or resize without move or resize (logged with `-verbose`). The same features decide what the header's buttons do. A state that comes with a size is told together with that size, in mutter's order: the state first when a window is maximised, tiled or made fullscreen and when it leaves fullscreen, the size first when it is restored. The desktop's configure carries both, so the two reach the app in one go, whether the user, the desktop or the app itself asked. (An app that has the maximised size before it knows that it is maximised takes it for its own: GTK 4 asks for it again at the restore, and Qt apps save it.) Only an app's own request for fullscreen is in the property at once, as with mutter: a game changes its X mode right after it. A window maximised or made fullscreen before it was mapped (`gtk_window_maximize()` or Qt's `showMaximized()` before show, an SDL 2 fullscreen game) opens maximised or fullscreen, with or without the window extension, as mutter applies the pre-map state when it manages a window: the bridge asks the desktop before the window's first frame, so that frame is already the maximised one, and the property says so from the map on (an SDL 2 game that changes its X mode before it asks for fullscreen is emulated). Its first restore gives the window its client's own size: with the window extension's `initial-restore` feature a window that opened maximised restores to its own requested rectangle, translated to the desktop (mutter's saved unmaximised rectangle), as GNOME's own Xwayland does, and one that asked for no position is placed by GNOME then, as it is there; without the feature, and always for a window that opened fullscreen, it is placed at the top left of the work area ([limitations.md](limitations.md)). A window maximised on one axis only before it was mapped is carried out on that axis when the window extension has `maximize-axes` (its pre-map flag goes in `SetInitialState`; it opens at its own position on the other axis, position hints or not, as mutter places no window maximised on an axis; its first frame is already the tiled rectangle: the bridge holds the first commit until a configure that carries the axis, at most 500 ms, then shows the window at its own size; `_NET_WM_STATE_MAXIMIZED_HORZ`/`_VERT` follows each axis from then on, GNOME's left/right half tile as `_VERT` alone, and changes once per change, as on GNOME's own Xwayland; a one-axis request before the first frame holds that frame the same way, or until the extension has answered it and one Wayland roundtrip has come back after the answer (the extension carries it out before it answers, and mutter sends the configures for it then), so one that takes the axes back, which no configure says, shows the window restored as soon as that; such a request keeps the client's position on the other axis only with position hints (without them the window opens at the work area's edge there: [limitations.md](limitations.md)); a horizontal maximise of a side-tiled window drops the tile and its vertical axis in one change as mutter's does, and a maximise of both axes asked before the desktop has reported the window goes with the map's Wayland batch, as xdg-shell's, so its first frame is already the state asked for, unless axes asked of the extension for that window are in no report yet (then it follows them by `SetMaximized`, in order), and a fullscreen request asked while a `SetMaximized` is unanswered goes once the extension has answered, so the two are carried out in the client's order; while the extension is away a maximise goes by xdg-shell as without the feature); without the feature it opens normal-sized on that axis, as before 0.4.0 (xdg-shell only maximises both axes); one that asked for `_NET_WM_STATE_HIDDEN` before it was mapped (or `WM_HINTS` IconicState, as `xterm -iconic`) is minimised before it is ever shown with the window extension's `initial-minimized` feature, as mutter manages it; without the feature it is minimised after its first frame, as before 0.4.0.
- Drag-and-drop from a native Wayland app. A drag a Wayland app starts (a file from Nautilus, text from a GNOME app) over a shown X window speaks XDND to that window as it does on GNOME's own Xwayland: the X window highlights its drop target, sees the offered types and the action the drag asks for, and the drag ends with `XdndLeave` or `XdndDrop`. The dropped data arrives in the X app: its conversion of `XdndSelection` (TARGETS, TIMESTAMP, the offered types and the `UTF8_STRING`/`STRING` aliases) streams from the Wayland source, any size (INCR when large), and the drop finishes with the action the target reports. A target that asks for MULTIPLE is refused, as mutter refuses it, and a drop that is cancelled, whose target goes away or that is never converted ends cleanly.
- Drag-and-drop from a shown X window. An X app's drag that leaves its shown window (a file from an X file manager, a link or a picture from Firefox, text from a GTK or Qt app) becomes a Wayland drag of the bridge's, as on GNOME's own Xwayland: the desktop's targets highlight. The bridge is the XDND target through its proxy window meanwhile, and the drag ends cleanly when it is cancelled. A drop on a Wayland app delivers the data: the target's `send` streams the X source's `XdndSelection`, any size (INCR when large), and a move deletes the source's data once the target is done. The Wayland drag starts as soon as the pointer leaves the window (mutter keeps the pointer's focus on the window while the button is held, so the leave is the motion outside it). As on GNOME's own Xwayland, the X source keeps the keyboard focus and its held keys for the whole drag (no FocusOut/FocusIn, no release, no `_NET_ACTIVE_WINDOW` change). Over another shown X window GNOME's action is mirrored into X: Shift and Alt pressed or let go during the drag reach X; Control, which gives GNOME's default copy, does not (an X target reading the modifier state itself sees no Control, unless a viewer pressed it and the target is a GTK 4 app); a modifier held from before the press stays down and is let go in X only when GNOME's action cannot be explained with it held. A drop on another shown X window is a motion in place and then the release, as on GNOME's own Xwayland, so a modifier pressed or let go with the pointer still decides the action of a toolkit that chooses it at motions (GTK 4). Escape reaches the X source before its button is released, so it cancels its own drag, as there. GNOME draws its own drag cursor while an X app drags (on its own Xwayland the X source drives the cursor), and the picture the X app moves with the pointer is not shown when its window has the type `_NET_WM_WINDOW_TYPE_DND` (GTK 3 and Chrome). That of a GTK 4 app has none and is shown. The desktop's pointer goes through it, and outside the app's window the desktop's own drag has the picture and moves it. A drag toward a Wayland target follows GNOME's modifier rule rather than the X source's requested action (with no modifier, a target that prefers a move gets a move, where GNOME's own Xwayland gives it the X source's copy).
- Motif drag-and-drop (`_MOTIF_DRAG_AND_DROP_MESSAGE`) works between Motif windows like any app-side drag: it is X-internal and needs no bridge. It is not bridged to Wayland, and native mutter does not bridge it either (only XDND), so Motif to Wayland and Wayland to Motif drops work on neither GNOME's own Xwayland nor the bridge; this is not a parity gap.
- ICCCM `WM_STATE`. The bridge sets it on each shown window as a window manager does: Normal while the window is shown, Withdrawn once its client withdraws (unmaps) it, together with removing the window's `_NET_WM_STATE`, `_NET_WM_DESKTOP` and `_NET_WM_FULLSCREEN_MONITORS`, as mutter does. An app that waits for a window manager to manage its window (TeamViewer's capture check) sees one, and a client that withdraws a window sees the withdraw done (ICCCM 4.1.4). With the window extension (`hidden`) it is Iconic while GNOME has the window minimised, on another workspace or hidden with the desktop shown, and Normal again when the window shows, as on GNOME's own Xwayland (`_NET_WM_STATE_HIDDEN` goes with it, except for another workspace); a window that asked for `_NET_WM_STATE_HIDDEN` before it was mapped is Iconic from the map on, as mutter manages it minimised before its first show. Without the extension it stays Normal.
- Titles are the ones GNOME gives the same X windows on its own Xwayland: `_NET_WM_NAME` when it is valid UTF-8 (an empty one included), else `WM_NAME` decoded by its type (`STRING` as Latin-1, `UTF8_STRING` as UTF-8 with invalid bytes replaced, `COMPOUND_TEXT` as ISO 2022: ASCII and ISO-8859-1 segments, plus `ESC % G` ... `ESC % @` UTF-8 segments, unknown segments dropped), with NUL bytes dropped and the result cut as mutter's `set_title_text` cuts it: it counts the characters in the first 513 bytes and cuts to 512 characters only when that count is over 512, so only a title that begins with 513 single-byte characters is cut and a multi-byte title is kept whole. A `WM_CLIENT_MACHINE` naming another host (case-insensitively; the hostname's short form and `localhost` count as this host) adds " (on HOST)", and the bridge publishes or removes `_NET_WM_VISIBLE_NAME` as mutter does; a change to `_NET_WM_NAME`, `WM_NAME` or `WM_CLIENT_MACHINE` follows. The sender then cuts the title to what one `xdg_toplevel.set_title` carries (4083 bytes, at a character boundary), so a very long X title can never make a request larger than the Wayland connection takes (every shown window shares that connection). 
The window's app id is the `WM_CLASS` half (instance first) that GNOME Shell matches to an installed application, as on GNOME's own Xwayland, and it follows `WM_CLASS` changes. A GTK application's `_GTK_APPLICATION_ID` (and its D-Bus object paths, `_GTK_UNIQUE_BUS_NAME`, `_GTK_APPLICATION_OBJECT_PATH`, `_GTK_WINDOW_OBJECT_PATH`, `_GTK_APP_MENU_OBJECT_PATH` and `_GTK_MENUBAR_OBJECT_PATH`) reaches GNOME Shell through `gtk_shell1.set_dbus_properties` as on GNOME's own Xwayland, so a GApplication whose `WM_CLASS` matches no .desktop entry is still attributed by its application id. An X app that no installed `.desktop` entry matches gets a hidden (`NoDisplay`) entry the bridge writes at the top level of `~/.local/share/applications/` as `xwlbridge-<name>.desktop`, marked `X-Xwlbridge-Generated` (it never overwrites a file it did not write), so each app is its own app in the dash and Alt+Tab as on GNOME's own Xwayland. It is written once the window's first frame is committed (or 100 ms after the window maps, when no frame came by then), so the write, a synced file, never delays that frame, and a writer thread of its own does the I/O (the bridge's main loop reads the client's argv0 and icon and queues the write, then goes on; the app id's resends and the rebuilt app index follow once the file is on disk, and a `_NET_WM_ICON` that arrives while the write is in flight is read again when it has landed; a write that panics is answered as a failed write, so the app's next shown window tries its entry again and the writer thread goes on with the next job); only an app's first unmatched map writes it, so its later maps pay nothing (another window of the app shown before that write, or while it is in flight, adds no write of its own), and a window that goes away before its first frame writes none: the entry is written for the app's next shown window, or at its next map. It can also be written earlier: 0.25 s after the last change of an unmapped, prepared top-level's identity (`WM_CLASS` with a non-empty class, and `WM_NORMAL_HINTS` or `_NET_WM_WINDOW_TYPE`) when no entry matches it, so an app that prepares its window seconds before it shows it is in its own app from the first frame (GNOME Shell loads a new entry about 5 s after the file appears). Windows another window of the client names as `WM_CLIENT_LEADER` or `window_group` by then, self-leading windows without a window type (every Xt, Xaw and Motif top-level, so those apps keep the map path), InputOnly and override-redirect windows, embed clients (`_XEMBED_INFO`) and windows without hints get no early entry (Qt apps are not measured yet); a window first named as a leader after its deadline keeps its early entry, which stays provisional and goes with that window. Such an early entry is removed again if no window with that app id is shown before that window goes away or changes its `WM_CLASS`, and when the bridge exits (a killed bridge's at its next start, from the list each bridge keeps in `~/.local/share/xwlbridge/early-entries.<pid>`). A matched generated entry (an earlier run's, or one several apps share) is never rewritten at a map, so a repeat launch keeps its app; launching that entry starts the app on the bridge (`xwlbridge run`). Entries an earlier version left in the `xwlbridge/` subdirectory are moved to the top level at start (only files carrying the marker), because GNOME's app monitor watches only the top level of each applications directory. Measured in a headless GNOME Shell 50.1: a new top-level entry was in `Shell.AppSystem` after 5.2 s, a second file written into the existing subdirectory was not seen then (only 15.2 s after its own write, 5.2 s after the next top-level write), while the first file in a new subdirectory was seen 5.4 s after its write, since creating the subdirectory changes the top level. The window extension's `AppsChanged` signal (on `Shell.AppSystem`'s `installed-changed`, coalesced to one per 500 ms) makes the bridge send the app id of an unmatched or generated window again once the new entry is loaded, so GNOME's `WindowTracker` does not keep the fallback app it matched meanwhile (another generated entry with the same `Exec`); without that feature the bridge sends the app id once more 8 s after the write. When the window (or its client leader) has `_NET_WM_ICON`, the entry's `Icon=` names a PNG the bridge writes below `$XDG_DATA_HOME/icons/hicolor/<size>x<size>/apps/` (the image closest to 256 px, named `xwlbridge-<id>-<hash>.png`), so the dash, Alt+Tab and the overview show the app's own picture instead of the generic `application-x-executable`; an icon change is picked up at most once a minute, and removing the entry removes its PNG. Apps without `_NET_WM_ICON`, and apps on GNOME's own Xwayland that have no `.desktop` entry, keep the generic icon. `-nodesktopfiles` (or `desktopfiles=off` with the service) turns this off. An entry whose program is gone, or whose app showed no window for 30 days, is removed at the next start; the last use of an entry is the time of an empty file named like it in `~/.local/share/xwlbridge/used/`, written at most once a day (outside `applications/` too: a file touched there makes GNOME load every application again). `uninstall.sh` removes the entries, icons, use records and early-entry lists it left.
- AT-SPI screen coordinates are engine coordinates. Accerciser and Orca flat-review click are off by the window's offset.
- With `-showwindows`, the engine display's XSETTINGS mirrors GNOME's full table and `RESOURCE_MANAGER`, so theme, fonts, scale and HiDPI reach engine apps ([hidpi.md](hidpi.md)). On a display without `-showwindows`, settings still need the proxy's `--settings-only` mirror (3/3 with it, 0/3 without).
- Input devices: the mouse, the keyboard, a touch screen (the first point drives the pointer, Xwayland-style, until the lift; no multi-touch, so pinch and rotate gestures are not forwarded) and a pen or eraser (the tip is the left button, its side buttons are middle, right and 8; pressure and tilt are not delivered) reach shown windows. On the stock engines (xvnc, xvfb) smooth (touchpad) scrolling is delivered as wheel clicks, one per 10 surface pixels of scroll; there are no smooth scroll axes (on `-engine xwayland` there are: see the next item). Mouse buttons keep Xwayland's numbers: left, middle and right are 1-3, the wheel 4-7, BTN_SIDE 8, BTN_EXTRA 9, BTN_FORWARD 10, BTN_BACK 11, BTN_TASK 12, and further codes follow Xwayland's formula, 8 + code - BTN_SIDE, up to X button 255 (0x20a); a code with no X button is logged once per code. Under GNOME 50.1 only buttons up to 12 get through in either direction: mutter drops every non-tablet code above BTN_TASK, logging "Unhandled evdev_button event", so neither its own Xwayland nor the bridge receives 0x118 and up, and the forward path's X 13-20 (0x118-0x11f) are dropped by mutter too. On the stock engines the reverse pointer's XTest slave reports 10 buttons, as the pointer of GNOME 50.1's own Xwayland (R) does, and buttons 8-10 are real XTest events for every client. On R, 11 and 12 are real events as well (send_event=0): core, XI1 and XI2 clients get them, they follow client grabs, and the server counts the button as held. The stock engines' XTest refuses a button above 10, so the bridge sends 11 and up as core ButtonPress/ButtonRelease events (`SendEvent`). These differ from R: send_event=1; clients that take pointer input through XI2 (GTK 3, Qt) or XI1 get no 11+, and a core client selecting ButtonPress on an ancestor gets it instead (measured with `contrib/gnome-shell/tests/run_buttons.sh`: a core client gets 8 9 10 11 12 on R and on the bridge; an XI2 client gets 8 9 10 11 12 on R and 8 9 10 on the bridge's stock engines; on `-engine xwayland` see the next item); client grabs are not followed (`SendEvent` cannot take one); the server does not count the button as held, so there is no implicit grab for motion, and the release the bridge sends back to the press window reaches every client selecting ButtonRelease there, not only the press's client (no OwnerGrabButton); and clients that drop synthetic input (xterm's default allowSendEvents) ignore them. For a core client, apart from send_event, the press goes where R's goes: to the first window up from the one under the pointer whose event mask selects it, stopping at a do_not_propagate_mask, with child the window on the way down, event_x/event_y relative to that window, root coordinates, the pointer's state, and a time from the engine's own event clock (CLOCK_MONOTONIC on Xwayland, which forces it; on Xvfb and Xvnc CLOCK_MONOTONIC_COARSE when its resolution is at most 1 ms, else CLOCK_MONOTONIC, as the X server chooses). Its release goes back to the window that got the press even when the pointer moved to another X window since, with coordinates translated there, unless that window is gone or no longer viewable (X ends the implicit grab then); with no press window (nothing selected it or a do_not_propagate_mask stopped it) the release propagates too. The built-in engine's core `GetPointerMapping` deliberately reports 1-20 (R reports 1-10): its injecting client, RealVNC's vncagent, synthesizes XTest buttons only up to the count it reads there, so 11+ would otherwise never reach the server. The built-in server has no XInput extension, so XIQueryDevice is not applicable there and XI2 clients query no device; an XTest button is not filtered by that mapping. The forward path maps X buttons 1-3 and 8-20 to the BTN_* codes Xwayland uses (4-7 are wheel notches); it stays at 20, since GNOME's own Xwayland has no X-to-Wayland direction, but under GNOME 50.1 only X 1-3 and 8-12 get through.
- Pointer input per engine. On the stock engines (xvnc, xvfb) the desktop's pointer on shown windows is injected with XTest on the reverse master: motion, buttons up to 10 (11 and up as core SendEvents, above) and scroll as wheel clicks. On `-engine xwayland` with `-showwindows` it goes to Xwayland through the Wayland seat of the bridge's own compositor instead, as GNOME's own Xwayland (R) gets it from mutter: the seat's devices xwayland-pointer:N, xwayland-relative-pointer:N and xwayland-pointer-gestures:N are on the reverse master, and the pointer enters the X screen at start and leaves it only when the desktop's pointer leaves the shown windows (next item). Motion (with the desktop's relative motion in the same frame, times the scale, as R's Xwayland multiplies it), every button and every scroll frame (axis_source, axis_value120 from the desktop's `wl_seat` bound at v8, axis, axis_stop) go in the desktop's frame order to the X root positions the XTest path computes, so X clients get a mouse's or touchpad's input from one slave, xwayland-relative-pointer:N, as on R, with no SlaveSwitch between motion and scroll. An absolute device's motion (a VM tablet, a remote-desktop pointer: mutter sends no relative motion for those) goes on as the desktop sent it, without relative motion, so Xwayland posts it from xwayland-pointer:N with raw events of the absolute position and switches slaves between that motion and the buttons and scroll, as on R. Scroll is XI 2.1 smooth scrolling (the scroll valuators, axis/10 or value120/120 per frame) with the core buttons 4-7 emulated by the X server at each whole step crossed, so XI2 clients get the smooth-scroll valuators and core clients click as on R (measured with a raw XI2 client and a core client; GTK 3 and Qt 6 read those valuators, not measured separately); buttons 8-12 are real events for core and XI2 clients alike (`run_buttons.sh xwayland`: core 8 9 10 11 12 with send_event 0, XI2 8 9 10 11 12 from xwayland-relative-pointer). What stays XTest: keys (the seat has no keyboard, so the X server keeps the keymap the bridge loads) and X-side injectors (the tray's clicks, the `-reverseinput` proxy). Mouse-look (the desktop's pointer locked for a game that hid its cursor) goes through the seat: each step of the desktop's relative motion is the X pointer's new position and that relative motion in one seat frame, so X clients get a motion and a raw event with the desktop's accelerated and unaccelerated deltas, both from xwayland-relative-pointer:N, the clicks' device, with no slave switch between them, as R's warp emulator gives them (one relative event); the pointer moves by the accelerated motion in whole pixels, the fraction kept, and a step under a pixel gives the raw event without a motion (R also reports a motion of the fractional position). The step reads the X pointer's position under a server grab that lasts until Xwayland has read the step (20 ms at most), so a client's warp that comes meanwhile is done after the step instead of being undone by it. While mutter has made the lock inactive (the window stopped appearing focused), the desktop's motion goes with its relative motion as the desktop sent it, from xwayland-relative-pointer:N (R moves the X pointer by the relative motion then, through its warp emulator, which ignores mutter's `unlocked`; the bridge follows the desktop's position). A move the bridge makes itself (entering a shown window, touch and pen emulation, drag-and-drop) carries a zero relative motion so that it comes from the slave the buttons come from; Xwayland then also reports a RawMotion of 0, 0, where R's enter reports none (a self-drag step is the desktop's own motion, delayed to its frame's end, and goes as the desktop sent it). Xwayland reads the seat and the X connection separately, so the bridge keeps them in order: seat input after an XTest key (also the keys released when the keyboard leaves a window, when a window it was on goes away or when the desktop's seat loses its keyboard), the raise of the window the pointer enters, the core crossings' events or the window sync's configure on a release waits for an X round trip on the reverse connection, and a key, a key released by the keyboard's leave (or by its window's going away, or by the seat's losing its keyboard), the window sync's configure after a release on the pointer's leave, a pointer query after seat input, or the read of the X cursor when the pointer comes back to a window, waits for the seat's ping, so a Ctrl+click keeps its Ctrl and a Shift held over a click is released after it. The core route's keys (a client that grabbed the core keyboard) and the X-side injectors' input (the tray's clicks, the `-reverseinput` proxy) go on connections of their own that this does not order: they are not ordered with the seat's input, as they were not ordered with the XTest pointer before. The seat starts carrying the pointer once its devices are on the reverse master (until then, XTest), between presses. Latency, measured in the container on Xwayland 24.1 (`cargo test`, from the reverse thread's handler to the X client's XI2 event, 200 or 300 of each, the routes taking turns): a motion p50/p95 0.024/0.026-0.033 ms through the seat against 0.015/0.016-0.021 ms through XTest, one extra thread hop; where one channel follows the other (a click right after a key, a key right after a motion, an enter into another shown window, a click right after a mouse-look step, a mouse-look step right after a click, motion with the cursor hidden, steady mouse-look steps) the seat's X round trip, its ping to Xwayland or a mouse-look step's grabbed query and wait add 0.01 to 0.08 ms at p95 (two runs, alone and beside the rest of the test binary, at load average 14 and 24; a run on a host at load average 200 and more measured up to 0.2 ms); the desktop's part (GNOME to the bridge) is the same for both. An enter that raises the window the pointer enters costs more in the handler, with the core crossings' fixer on (it is in every session): the fixer is told of the raise and then of its motion with the request number the X server did it at, so the handler also waits for Xwayland to have read the raise's motion, one seat ping, which adds 0.05 to 0.14 ms at p95 (0.103 ms through the seat against 0.052 ms through XTest alone, 0.202 against 0.066 ms beside the rest of the test binary) and delays the reverse thread's next event by that, not the enter's own motion. A mouse-look step held the server grab p50 0.06-0.09 ms, p95 0.12-0.17 ms and at most 0.31 ms (200 steps per run), and another client's round trips during steady mouse-look kept their p99 (0.010-0.011 ms, as with XTest), with p99.9 0.07-0.12 ms against XTest's 0.02-0.03 ms. The ping waits 250 ms at most, which only an Xwayland that does not run its main loop reaches (stopped, or that long in one request); another client's server grab does not delay it.
- The pointer leaving the shown windows. When the desktop's pointer goes from an X window to a Wayland window or the desktop, the X pointer leaves the X window too, where it stands: its client gets the LeaveNotify (core and XI2) with the last place in the window, so hover highlights and tooltips go, and one EnterNotify when the pointer comes back, at the place it comes in, as on GNOME's own Xwayland (`run_grabs.sh`, `leave_crossing.py`: a window with child windows, to the desktop, a Wayland window and another X window, with a button held, a client's grab with and without owner events, a window mapped over the old place and a client's warp meanwhile). The same happens when a window stops answering and mutter takes the pointer from it. On `-engine xwayland` every event is Xwayland's own and, but for the held button's detail below, the same as on GNOME: the bridge's Wayland seat leaves the X screen's surface, and while it is away nothing under the pointer's old place hears of it. This holds for the Xwayland of Ubuntu 26.04 (24.1.10), Fedora 44 (24.1.15), AlmaLinux 10 (24.1.9) and Ubuntu 24.04 (23.2.6). The bridge does two things for it that GNOME does not. Every Xwayland but 24.1.10 takes the pointer off a window only when the last event was a mouse's or a button's, so after an absolute device's motion or the bridge's own click on a tray icon the seat sends a relative motion of 0, 0 first, which an XI2 client sees as a raw event. And an Xwayland before 24.1.10 gives the EnterNotify of a return to the window at the pointer's old place, so there the bridge moves the X pointer to the new place first, while it is still on the root window (an app that has grabbed the pointer gets one motion more). On 24.1.10, input injected with XTest on that pointer reaches no window then, as on GNOME: the bridge's tray borrows the seat for a click on an X status icon, and a program of yours that drives `xwlbridge-reverse` beside `-showwindows` needs `-engine xvnc` or `-engine xvfb`. The stock engines have no such state: the bridge maps an InputOnly window of one pixel under the X pointer (the X server's own crossing, mode Normal, the same coordinates), so the detail is Nonlinear and NonlinearVirtual where GNOME's is Ancestor and Virtual, `QueryPointer` names that window as the root's child where GNOME's names none, and a client's window that raises itself over the old place, or a client's warp into a window, gets an EnterNotify and a LeaveNotify before the bridge's window is on top again (GNOME: neither). So does an X window under the pointer when you click an entry of a tray icon's menu, turn the wheel over the icon, or click its balloon message while its app shows no window (with a window shown, that click only brings the window up). A difference on every engine: when a button is held and the pointer goes off the shown windows (a selection dragged out of its window), the LeaveNotify has detail Ancestor (Virtual for the window's ancestors) where GNOME's has Nonlinear (NonlinearVirtual), and `QueryPointer` finds the pointer on the root where GNOME's finds it in a child of the root: mutter keeps a window as large as the screen below all others, and the pointer is in that one until the button is let go. No toolkit tells these details apart, and the events at the release are GNOME's again. The X pointer stays while a button is held (an X source's drag carried on by the desktop) and leaves with the drag's end, and `-showscreen` keeps it where it is, as a rootful Xwayland does.
- Keyboard layouts and lock keys. Shown windows type with the desktop's keymap, as on GNOME's own Xwayland: the bridge loads the keymap GNOME sends it (all input sources of the current set, plus GNOME's locale layout for shortcuts) onto the keyboard of the reverse master, the input device of every X client with a window (the client gets it with each top-level window it creates, before toolkits read their keymap; an app that asks for its keyboard's state changes before that, as every GTK 4 app does and a GTK 3 app can, gets it then, and the bridge sends it those changes; it learns of such an app from RECORD, which it starts 3 to 42 ms after its X server serves, up to 180 ms on two busy CPUs, and an app that asks sooner hears of no change until it is started again; GTK 4 took 99 ms or more, and none of 96 that waited for the display was missed), and reloads it whenever GNOME changes it. AltGr and dead keys work as on Xwayland (measured with `xev` and GTK 3). A keymap the X server can't compile by its names (a layout its keyboard data lacks, such as one only GNOME finds in `~/.config/xkb`) is compiled from GNOME's own keymap text, as GNOME's Xwayland does; GNOME 46's keymaps name nothing and always go that way. Switching between the input sources of a set (Super+Space: one keymap, another layout group) and the Caps Lock and Num Lock state, also when they were toggled in a native app, reach shown windows as GNOME tells its own Xwayland: whenever a shown window gets the desktop's keyboard, and on every change while it has it, the bridge puts the desktop's layout group and its locked and latched modifiers on the reverse master's keyboard. So GTK 3 in shown windows has all of the set's layouts, as on Xwayland (its shortcuts work under a non-Latin source: Ctrl+C and Ctrl+V with `ru` active), and its own Caps/Num Lock state (`GdkKeymap`, behind its Caps Lock warning in password entries) is the desktop's. One difference from Xwayland remains: the shown windows' keyboard LEDs (`XkbGetIndicatorState`) always say what is locked, where GNOME's Xwayland leaves them as they were for a lock changed in another app. GNOME's key-repeat delay and rate go onto the reverse keyboards as Xwayland puts them onto its own (server-side, so `XAutoRepeatOff` and detectable auto-repeat still work), and keys or modifiers already held when the keyboard enters a shown window are latched for the next key or click (a long hold is honoured only for that first event). Engine-side tools (a VNC viewer, `xdotool` without a window) use the core keyboard: the active layout alone, which with the GNOME backend follows the desktop's switches from GNOME 49 on (about 30 ms after the switch in the test container; [troubleshooting](troubleshooting.md#keyboard-xkb-limitations)), and the X server's own lock state. An app that asked that early (GTK 4) hears of a viewer's modifier keys from the X server as they are typed, and once: the bridge tells it nothing more when the key comes back from the desktop. Where Caps Lock, Num Lock or the layout is not the same on the desktop and on the core keyboard (somebody turned a lock on at the machine itself, or the desktop is on its second layout), the X server's event for a viewer's key has the core keyboard's, and the bridge sends the desktop's right after it. An X client that reads its keyboard before it creates a window reads the core keyboard, and toolkits keep the keyboard they read first: it types the active layout but has no other, so its Latin shortcuts do not work under a non-Latin source.
- Input methods. X apps on the engine display reach the session's IBus (GTK, Qt, SDL; the candidate popup, preedit and on-screen keyboard come from GNOME Shell), through an address file the bridge keeps in `~/.config/ibus/bus` for its display while it runs (`<machine-id>-unix-<N>`, removed at exit; a file of a live ibus-daemon of the user's own on `:N` is left alone). XIM apps (xterm, Tk, Motif, Java, Wine) get IBus too, through `ibus-x11`, because the bridge runs the distribution's `Xwayland-session.d` scripts on the engine display as GNOME does for its Xwayland (also `00-xrdb`: `~/.Xresources` is merged); `-sessionscripts`/`sessionscripts=` chooses (default `default`: `00-pulseaudio-x11` is skipped; `all` runs it too; `off` runs none).
- Keyboard grabs take the desktop's shortcuts, as on GNOME's own Xwayland. A shown window that actively grabs the keyboard (remote-viewer, virt-viewer, a VM viewer, a remote-desktop client, a game) gets Super, Alt+Tab and the rest for the grab's life when mutter's policy grants it: `xwayland-grab-access-rules` (the system list and the user setting, live) or the window's `_XWAYLAND_MAY_GRAB_KEYBOARD` announcement (SDL 3 sends it before its grab). RECORD sees the successful core `GrabKeyboard` and XI2 `XIGrabDevice` on a master keyboard and their end (an ungrab or the client going); the bridge puts a `zwp_keyboard_shortcuts_inhibitor_v1` on the shown toplevel the grab resolves to (a popup's parent, the focused or first toplevel for a root grab, the screen with `-showscreen`) and destroys it at the ungrab, when the client or the window goes, when the X server ends the grab because its window can no longer be seen, when a live deny rule appears, or when the user presses Super+Escape (then no inhibitor until a new grab, as on Xwayland). Without RECORD no grab is seen and the desktop keeps its shortcuts. With the extension's `shortcuts-inhibit` feature the bridge tells the window's verdict ahead of the grab, so GNOME shows no dialog where its own Xwayland shows none (it grants the grab silently); without the extension, or with `-showscreen` (no window sync), GNOME asks before a grabbing app takes the shortcuts and keeps the answer for the app (its permission store, across windows and sessions), or for that window when it does not know the app.
- XEmbed tray icons are shown on GNOME's top bar (one item per icon; menu: *Open*, *Menu*, *Middle click*), which needs the AppIndicator extension; `-notray`/`tray=off` turns this off ([tray.md](tray.md)).
- It needs a stock engine (xvnc, xvfb or xwayland).
- It is experimental, as is `-showscreen`.

## Games on `-showwindows`

- Mouse-look works for both SDL generations: a game that hides the cursor and warps the pointer (SDL1-style) locks the desktop's pointer at the warp itself, when the bridge sees the warp request in its RECORD facts; without RECORD the next desktop pointer motion still locks it. The X server moves the pointer itself when its screen gets smaller or a monitor goes away or moves (a live scale change, an unplugged monitor, a game's own mode): that locks nothing, as on GNOME's own Xwayland, and it is not passed on to the desktop as a VNC viewer's move either. A game whose pointer grab confines the pointer to a window (SDL2's relative mode: a core GrabPointer with confine-to; RECORD sees the grabs, so without it only the warp locks) locks the same way. While locked, the X pointer moves by the desktop's relative motion (on the stock engines by its unaccelerated motion, which the X server does not accelerate for XTest, where GNOME's own Xwayland moves it by the accelerated motion; on `-engine xwayland` by its accelerated motion, as GNOME's own Xwayland moves it, with raw events of both: see "Pointer input per engine") and the desktop pointer stays put; the lock ends when the cursor is visible again, or when the confining grab ends. A grab that does not confine (GTK 4's XI2 grabs during drag-and-drop and popups) does not lock. The emulation matches GNOME's own Xwayland's warp emulator: there is no first jump, absolute motion is suppressed while the lock is pending or active, relative motion works from the warp on, the lock ends when the X pointer leaves the window without a confining grab, and the desktop pointer is left where the X pointer is (also for framed and letterboxed windows). A client's pointer grab that confines the pointer to a window (SDL's window grab, Wine's ClipCursor, RTS edge scrolling) confines the desktop's pointer to that window while the cursor is visible, as on GNOME's own Xwayland (to the confine window's own rectangle, where Xwayland uses the whole window).
- The X focus follows the desktop keyboard: when it leaves the shown windows, the focus is cleared, so a game sees FocusOut and stops receiving keys and focus-dependent joystick input until the desktop keyboard comes back to one of its windows.

## When to use which

| you want | use |
|---|---|
| a tool that reads the screen or injects input, with no window | `xwlbridge run -- TOOL` |
| OBS, SimpleScreenRecorder, a viewer | run on the desktop, point only the capture at the bridge |
| an X app whose windows you see and use, entirely on the engine | `-showwindows` |
| the same, with the whole X screen as one window | `-showwindows -showscreen` |
| accessibility for apps without a usable accessibility tree | the accessibility proxy, not as the window mode |

Without the proxy, an app on the engine registers on the desktop's accessibility bus and Orca may follow an invisible window. With `-showwindows` the windows are visible and their accessibility is Xwayland's.

## Window decorations

A shown X window gets the frame a window manager would give it on X, drawn by
the bridge on GNOME:

- a header in its own synchronized `wl_subsurface` above the client (never a
  copy of the client's pixels), with the title and the GNOME button layout,
  painted with cairo and pango through `dlopen` (no new build dependency);
- a press on the header is `xdg_toplevel.move`/`resize` at that press: mutter
  owns the drag, so there is no bridge-side move loop and no extra latency;
  double click toggles maximise, right click opens GNOME's window menu at the
  pointer, and the close/minimise/maximise buttons follow `_MOTIF_WM_HINTS`
  functions. Those buttons act on the release, as the ones of GNOME's own X11
  frame do (measured on GNOME 50.1 with a mouse: `run_buttons.sh`): a press
  holds the button, drawn pressed until the mouse button is up; letting go
  over it carries it out, letting go off it does nothing, and another mouse
  button pressed meanwhile cancels it. More than 8 px from the press the
  window moves with the pointer, as from the title. Right and middle click on
  them do what they do on the title. Touch does not reach the header yet: a
  tap on Close does nothing, where GNOME's closes. A GTK 3 client-side-decorated window's own title-bar right click
  (`_GTK_SHOW_WINDOW_MENU`, advertised in `_NET_SUPPORTED`) opens that same
  menu at the pointer, with the press's input serial, as on GNOME's Xwayland;
- resize zones outside the visible frame on all four sides, exactly where
  GNOME's own Xwayland has them for the same X window (there mutter frames it
  with mutter-x11-frames, a GTK 4 window; measured on GNOME 50.1 with real
  pointer input, contrib/gnome-shell/tests/README-margins.md): 12 px deep on
  the left and above the title bar, 11 px on the right and below after a
  first column and row that take the press and do nothing (GTK's `x > width`
  on whole pixels), diagonal within 24 px of the top and left edges and 23 px
  of the right and bottom ones, and in the rounding (radius 8) of the title
  bar's top corners. Inside the visible frame there is no resize: the title
  bar moves the window at the press (its top and bottom 4 rows and left 4
  columns take a press and do nothing, as GNOME's frame header's do), and a
  window that cannot be resized (`WM_NORMAL_HINTS` minimum = maximum) has no
  zones at all; its margins take the press and do nothing. Each zone shows
  its resize cursor and the rest of the frame the default cursor, as GNOME's
  frame does; a zone that would move a tiled edge is none. The surface is
  the visible frame plus a 12 px invisible margin on every side; the xdg
  window geometry is the visible frame, header and content, so mutter's frame
  rect, tiling, edge snapping and the extension's rectangles line up with a
  native window. Mutter does not clip pointer input to the window geometry
  (the pick is the surface's buffer box intersected with its input
  region, `meta-surface-actor.c`), so the surface's input region keeps
  covering the margins and an edge press still reaches the bridge's resize
  path. winsync converts every rectangle at its boundary, so the client area
  still lands exactly where it would without a frame plus the header.
  Maximised the frame is tiled on every edge (no margin, square corners) and
  keeps its header; fullscreen the geometry becomes the content (the header is
  detached); tiled windows keep their frame and drop the margin on the tiled
  edges (tiled on top: no margin above the header). The geometry goes with the
  commit of the buffer it describes, never on a commit without one (mutter
  would cut it to nothing and warn "invalid window geometry"), as GTK and
  libdecor send it. `_NET_FRAME_EXTENTS` = `0,0,header,0`, maximised too, and
  `0,0,0,0` while fullscreen, as GNOME's own Xwayland writes them; a
  `_NET_REQUEST_FRAME_EXTENTS` before map is answered `0,0,0,0` for any window,
  as GNOME's own Xwayland answers it;
- the client-side drop shadow GTK draws around a CSD window, outside the
  window geometry and hugging the visible frame on all four sides: its own
  synchronized `wl_subsurface` *below* the parent, 26 px larger than the
  surface on every side with an empty input region (visual only), painted
  once per size/state/scheme change (the active and the backdrop variant are
  each cached per size, so a focus change only re-attaches one). The header
  and shadow commits are staged before the content's, so one parent commit
  applies all three (a resize cannot show a new header over old content).
  The colours/geometry are GTK's
  `window.csd` values (`0 3px 9px 1px rgba(0,0,0,.5)` + the 1 px ring, the
  backdrop variant with `0 2px 6px 2px rgba(0,0,0,.2)`); the *rendered* field
  was measured on GNOME 50.1 (symmetric, ~0.39 peak, Gaussian sigma 6) and is
  matched to within 1-2 levels. Above S = 1 the field is the one of
  libadwaita's own stylesheet, in logical px (`window.csd`'s `box-shadow`),
  within one level of the shadow of GNOME's own X11 frame along its edges. No shadow while maximised or
  fullscreen; a tiled window keeps it. The content, header and shadow `wl_shm` pools carry 1.25x headroom and
  grow in place, so a resize inside the headroom only makes new buffers, and a
  slot the compositor still holds is never overwritten;
- the content is copied once per frame by the X server, straight into the
  attached `wl_shm` buffer at its surface stride, with RENDER `Composite` over
  an SHM pixmap on the slot (alpha included); one reply waits for the frame,
  not one per rectangle. A depth-24 framed window also declares its opaque
  content to mutter (a surface opaque region: the whole content), for mutter's
  culling. The CPU path stays as the fallback (`XWLBRIDGE_SHOW_COPY=cpu`, the
  `-showscreen` root, emulated-mode presentations, shaped windows, depths
  other than 24/32, and a window whose RENDER setup the X server refused),
  moving each damaged rectangle's
  rows itself. Both paths produce the same bytes. Damage stays the window's X damage
  rectangles (at most 16; a more fragmented region becomes its bounding box),
  not whole-window per frame, and only the changed area is re-uploaded. Buffer
  age 2 re-composites the previous frame's damaged rectangles into the slot
  being reused first, so a partially updated buffer never shows a stale tile;
- GNOME's live settings are followed through `org.freedesktop.portal.Settings`
  (`ReadAll` and `SettingChanged`), with GSettings' values while the portal
  does not answer or where there is none: `button-layout`,
  `action-double/middle/right-click-titlebar`, `font-name`,
  `text-scaling-factor`, `gtk-theme`, `color-scheme` and `accent-color`
  (`titlebar-font` is not used: GNOME's own Xwayland ignores it). Of the click
  actions, `lower` does nothing, and a value other than `none`, `menu`, `lower`,
  `minimize`, `maximize` and `toggle-maximize` (such as
  `toggle-maximize-vertically`) leaves the action as it was;
  `-windowbuttons=LAYOUT` overrides the button layout;
- a transient that had the keyboard and goes away gives it back to its
  `xdg_toplevel` parent, as an X window manager does. GNOME alone leaves the
  keyboard on the desktop when a shown transient (a Wine tooltip or menu)
  unmaps, so the next Escape/typing went nowhere; the revert only happens
  within 250 ms of that transient taking the keyboard, so a user who moved to
  another window is not pulled back;
- no heuristics for client-drawn title bars: `_GTK_FRAME_EXTENTS` (GTK CSD)
  and `_MOTIF_WM_HINTS decorations 0` mean the client keeps its own bar, and
  the bridge draws none;
- `-nodecorations` (or `decorations=off` with the service) turns all of it
  off, as in 0.2.0 (no `_NET_FRAME_EXTENTS`, cairo/pango never loaded), but for
  the next point, which draws nothing.

A window whose client draws its own decorations (GTK's header bars) also draws
its shadow, inside its X window, and says how wide it is in
`_GTK_FRAME_EXTENTS`. Its xdg window geometry is the X window less that shadow,
as mutter's frame rectangle is on GNOME's own Xwayland, so it opens, snaps and
tiles by what the user sees: tiled left on a 1280 px desktop it covers columns
0-639, and its X window is larger than the tile by the shadow, which lies
outside it. When the client changes its shadow (GTK 3 has another one tiled,
and none maximised) the visible window stays and its X window is resized
around it, as mutter does it. For a client that paces its frames and may be
drawing one (GTK 4 changes its shadow right before a frame) this waits for the
end of that frame: GTK 4 draws with Vulkan into images of the X window's size,
and on Mesa's software Vulkan it crashes when that size changes under it. A
client that resizes its window in the same flush gets the size mutter would
give it (the one it asked for after the new shadow, or that one with the
shadow's difference when it asked before). At a
new desktop scale the shadow keeps its X pixels, as the window does
([hidpi.md](hidpi.md#a-live-change-of-scale)). `_GTK_EDGE_CONSTRAINTS`, listed in
`_NET_SUPPORTED`, tells GTK which edges are tiled and which can be resized,
from the configure's `tiled_*` and `constrained_*` states, with mutter's values
and in its order: free at the map, written with `_NET_WM_STATE` and before the
resize of a tile or a maximise, after the resize of a restore. On a window the
bridge frames it stays free, as mutter writes the later values on its own
frame.

While a window is maximised the header stays, as on GNOME's own Xwayland,
where mutter keeps an X11 window's title bar: the frame then has square
corners and no resize margin or shadow, and the content is the work area less
the header. A fullscreen window has no header (`_NET_FRAME_EXTENTS` 0,0,0,0, as
GNOME's own Xwayland writes it), and the header comes back when it leaves
fullscreen. The header is the height of GNOME's own X11 title bar on a GNOME
session, 37 logical px, and taller when the system font's title line needs it
(`font-name` and `text-scaling-factor`, followed live; a window's visible
frame keeps its size and its content shrinks or grows, unless its size hints
pin the content, as on GNOME's own Xwayland; a maximised or tiled window keeps
its tile, its content the tile less the header, with no height increments when
it is maximised vertically). `titlebar-font` is not used:
GNOME's own Xwayland ignores it. The header's colours follow the session's
theme (Yaru on Ubuntu, the upstream palette otherwise) and its controls are
the ones GNOME's frame draws, of those `button-layout` names: minimise always,
maximise unless the window is fixed-size, close unless the window removes it. The doctor prints the setting
and the values in force; `-verbose` logs the reason for every window's frame
decision.

After a configure that resizes the X window, the content commit waits until
the X window has the size the configure asked for and the client has drawn
since (at most 100 ms, after which what there is is committed). A state change
that leaves the X window at its size (a direct retile from one tiled side to
the other, a maximise of a window already at the maximised size) asks the
client for nothing: it commits at once, in the new frame, as GNOME's own
Xwayland moves such a window at once. A new window's first frame waits for its
first draw for at most 250 ms; a draw before its map counts, and its DAMAGE
object is made when the window is created, not when it is shown. A configure
before the first frame that leaves the X window at its size and is in the state
the client asked for (a window opening maximised at the work area's size or
fullscreen at the monitor's, or restored again in the flush of its map) asks
the client for nothing either: the draw the client made since the X window has
that size is its first frame, with that configure, where it waited the whole
250 ms for a draw that never comes (an X client that draws on Expose only,
Wine). A configure in a state the client did not ask for still waits for a draw
after it. An InputOnly
top-level gets no DAMAGE object (DAMAGE Create on one is a BadMatch): it never
draws and is never shown. A ConfigureNotify alone never paints.

Known differences at a map, measured in a headless GNOME Shell 50.1 against its
own Xwayland: on a headless (virtual) monitor GNOME paints a new Wayland
window's first frame one refresh after the window's creation when the window's
first buffer comes after the frame the creation dispatched (mutter's frame
clock schedules the next frame one refresh after the last dispatch, and that
one had nothing to paint); GNOME's own Xwayland skips that pacing through the
X11 sync counter, which a Wayland surface has no request for, so there a shown
window's first frame comes up to one refresh later than on GNOME's own Xwayland
(the bridge's first buffer reaches mutter about 9 ms after the map, and in 8 of
20 measured maps the first frame came within one refresh of the map; on a real
display, where a frame after an idle period is dispatched at once, this is not
measured). A GTK 3 window can still draw two extra frames of the same look at
its map with animations on (2 of 8 measured maps): measured only when GTK gets
the backdrop state after its MapNotify, which cannot be avoided without
redirecting the map (GNOME's own mutter redirects it); such a frame never
follows the change to focused, and there is none with animations off.

A window with `_NET_WM_SYNC_REQUEST_COUNTER` (GTK 3 and Qt name one) is paced
by its own frame clock instead, as mutter 50.1 paces it on GNOME's own
Xwayland, R below (src/xvfb/reverse/framesync.rs; the engine needs the SYNC extension,
which Xvnc, Xvfb and Xwayland have). One counter is basic, two or more are
extended (the second paces frames). During GNOME's interactive resize of the
window, each size it gives the X window goes with `_NET_WM_SYNC_REQUEST`
first (a WM_PROTOCOLS ClientMessage: wait = the counter's value + 240, X time
0, 1 for an extended counter); a basic counter is set to 0 at the first one.
Until the counter reaches the wait value the window is frozen, and its
commit then comes at once, at the new size, with no damage needed; after 1 s
without an answer it thaws and gets no request until the client writes its
counter again. While a request is unanswered the drag does not resize X
again: the newest size goes, with its own request, at the frame callback of
the commit that showed the answered frame (or at the 1 s timeout), and any
newer configure replaces it. A step that asks for the size X already has
sends no ConfigureWindow (the server sends no ConfigureNotify for it) and so
no request; a state-change configure that copies a held size is acked only
after that resize went, in order. A counter re-read while the old alarm was
replaced answers an outstanding request at once, rather than at the 1 s
timeout. A maximise, tile, fullscreen or restore sends no request. An
extended counter's odd value (a frame being drawn) freezes the
window with no time limit, as on R; the bridge logs that once per freeze (at
show, or after 1 s). A window it freezes for 33 ms before its first frame is
placed on the desktop with an invisible first commit (a transparent buffer
with the window geometry of its first frame and no input region), so it takes
the focus, the keyboard and its place in the stack while it draws, as on R,
where mutter manages an X window at its map whether or not it drew; its first
frame then replaces that in place, as soon as the counter is even. A click in
the meantime goes to the window behind (as on R for a window with GNOME's
title bar and for a GTK 4 one; a GTK 3 window with its own title bar, or one
with none, takes it there). The first click after that frame is the new
window's, though the pointer rests. For that the invisible commit brings a
subsurface of one transparent pixel, which the first frame's commit takes
away: mutter then looks again for what is under the pointer, as it does not
when only an input region changes. A window that draws within the 33 ms gets
no such commit, nor does one that is slow to draw without an odd counter (the
bounded damage wait shows it within 250 ms).
Neither does a fullscreen one, unless a dialog of it is to be shown, and a
window that goes fullscreen after that commit answers the desktop only with
its first frame: mutter paints the whole monitor black behind a window that
answered a fullscreen configure with no opaque content. Every
even value gets one `_NET_WM_FRAME_DRAWN` at the
frame callback of the commit carrying it (a value with nothing new to copy
still gets a commit) and one `_NET_WM_FRAME_TIMINGS` from that commit's
wp_presentation feedback (no presentation time or a discarded one: 0, 0).
Frames no frame callback can follow (the value at show, a suspended or
covered window, `XWLBRIDGE_SHOW_NOTHROTTLE`) get both, with zeroed timings,
from mutter's timer at the last `FRAME_DRAWN` + 6 refresh intervals (at once
for the value at show, as R measured); a frame of a shown window the bridge
itself holds goes at the compositor's next refresh, where mutter paints the
frozen window. The X windows the bridge does not show but mutter manages
(every mapped InputOutput child of the root but mutter's own override-redirect
1x1 at -100,-100: an override-redirect window off the screen or 1x1, such as
GTK 3's drag IPC window at -99,-99, which the drag's pointer grab is on; a
drag icon; a popup with no shown window of its client, or one the desktop
dismissed) get the same frame messages from the timer
(src/xvfb/reverse/unshown.rs), with zeroed timings: at the last
`FRAME_DRAWN` + 6 refresh intervals (at once when none went) off the screen,
and at the pace of the compositor's paints (at once, at most once a refresh
interval) on it, where mutter paints them. Without them GTK 3's frame clock
of its drag IPC window stays frozen after its first frame, and the drag of an
X app never handles its motion toward a Wayland window.
`_NET_SUPPORTED` lists `_NET_WM_FRAME_DRAWN` and
`_NET_WM_FRAME_TIMINGS` with SYNC (not `_NET_WM_SYNC_REQUEST`, which mutter
does not list either). Without SYNC, or without a counter, the bounded damage
wait above is unchanged. `contrib/gnome-shell/tests/run_frame_sync.sh`
measures all of it on the bridge and on GNOME's own Xwayland.

Pacing differs from GNOME's own Xwayland (R) on a virtual monitor that mutter
paces itself: that suite's `gnome-shell --headless --virtual-monitor`, and, by
mutter 50.1's code (not measured), the monitor of a remote-login session,
whose screen-cast stream mutter drives. mutter presents each frame there at
its paint, with no vblank, and for a GTK 3 frame's even counter value it
paints at once. So R's `_NET_WM_FRAME_DRAWN` comes about 0.7 ms after the
write (medians here and below), and a GTK 3 animation on R is unpaced:
750-1180 frames a second at 30, 60 and 120 Hz, each frame on the stage under 1
ms after its draw. The bridge's `_NET_WM_FRAME_DRAWN` goes at the frame
callback of the commit carrying the frame, which there is the compositor's
next refresh-paced paint: 16.3-17.3 ms at 60 Hz, 32.7-32.8 ms at 30 Hz, 8.4 ms
at 120 Hz. Its GTK 3 animation runs at the refresh rate, each frame on the
stage one refresh interval after its draw. An isolated GTK 3 frame (a key
press, a timer) is on the stage sooner on the bridge: 2.4-2.9 ms after its
draw, against 17.4-18.0 ms at 60 Hz and 34.7 ms at 30 Hz on R, whose at-once
paint usually runs before Xwayland has committed the frame. On a display paced
by vblank (an ordinary desktop) mutter holds that paint until the previous
page flip completes. So both pace a GTK 3 animation at the refresh rate, and
the bridge's frame reaches the screen at the same refresh as R's or earlier
(from mutter 50.1's frame clock; not measured on hardware).

Measured on GNOME 50.1 (headless bed, window sync on): xterm, GTK 3, GTK 4,
Qt 5, Qt 6, Java/Swing, Tk, Motif (nedit), SDL 2, Wine and Chromium (800x450,
so the move and the resize fit the work area) each end
with exactly one title bar (the bridge's, or GTK 4's declared
`_MOTIF_WM_HINTS decorations 0`, or the declared decorations of the toolkit),
drag by the header, resize from the bottom-right margin and double-click
maximise/restore to the same content size. GTK 4/3 apps that declare their own
frame are not framed by the bridge, so they do not get a second bar.


## An over-tall window's first size

mutter sends `xdg_toplevel.configure_bounds` (xdg-shell v4) before a
window's first configure: the largest window geometry its monitor's work area
takes. GNOME's own Xwayland cuts an over-tall window's first size to it at
manage (measured there: an undecorated 1000x2000 window first becomes
1000x688, 1280x2000 becomes 1280x688, and 3000x400 becomes 1280x400, each
dimension cut separately; a window inside the bounds keeps its size). The
bridge does the same for a shown toplevel's first configure that asks for no
size, and tells the X window that size with a ConfigureWindow (the same
ConfigureNotify path as any other compositor-chosen size), so the first frame
the desktop shows is already the clamped one. The frame cut is the window
geometry in X pixels, so a decorated window's header counts at its X size
under HiDPI. The bounds are used once; a later configure is the compositor's.
A compositor older than v4, or one that sends no bounds (width and height 0),
leaves the size as the client's. An override-redirect toplevel is unmanaged on
GNOME's own Xwayland and is not cut.

With the window extension on, its own `clamp-work-area` path keeps that
window in the work area when it moves or resizes it; the initial clamp and
that path agree (both cut to the same work area), and the bridge's clamp runs
once, so the size is not cut twice.

## What the compositor carries out: wm_capabilities

xdg-shell v5's `xdg_toplevel.wm_capabilities` says which of `window_menu`,
`maximize`, `fullscreen` and `minimize` the compositor carries out. mutter 50.1
announces all four. The bridge stores them per toplevel: when one is missing,
the matching header button does nothing and `_NET_WM_ALLOWED_ACTIONS` drops
the matching action (`MAXIMIZE_HORZ`, `MAXIMIZE_VERT`, `FULLSCREEN` or
`MINIMIZE`), as a client of a compositor that does not carry it out would not
offer it. A compositor older than v5 sends no such event (nothing is gated),
and an override-redirect toplevel has no header or allowed-actions property.
