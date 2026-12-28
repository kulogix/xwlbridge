# xwlbridge — X11 ⇄ Wayland desktop bridge

**xwlbridge is an X display that mirrors your Wayland desktop, so X11 screen-capture, remote-desktop and automation tools work on Wayland-only systems (GNOME first).**
Screen recorders, VNC servers, remote-support tools and automation scripts written for X11 capture and control the real GNOME desktop through it. It needs no portal prompt and no X11 (Xorg) login session.

```
X11 tool (x11vnc, RealVNC, OBS XSHM, ffmpeg x11grab, xdotool, PyAutoGUI, Java Robot, ...)
        │  X11: GetImage/XShm, XTest, XFixes cursor, RandR, clipboard
        ▼
  bridge X display  :20     ← engine: builtin | xvnc | xvfb | xwayland
        │
     xwlbridge  ── picture:   mutter ScreenCast  → PipeWire frames → root window
                ── input:     XTest              → libei / EIS (RemoteDesktop) → GNOME
                ── monitors:  DisplayConfig      → RandR outputs/monitors named like GNOME's
                ── clipboard: CLIPBOARD/PRIMARY ⇄ the desktop clipboard (Xwayland relay, or RemoteDesktop)
        ▼
  GNOME Shell / mutter (Wayland session)
```

xwlbridge is based on [xwlrvnc](https://github.com/pgaskin/xwlrvnc) by Patrick Gaskin (MIT). Upstream built the first X server of this kind, a fake X server backed by a Wayland display, so that RealVNC Server works on wlroots compositors. xwlbridge adds a GNOME (mutter) backend, stock X servers as engines with a desktop agent, packaging, an accessibility proxy, and the work to make it a general-purpose bridge.

Version 0.1.0 is the first release under this name. Licence: MIT.

**New in 0.4.0**, mainly for `-showwindows`, which shows X apps that run on the bridge as windows on the GNOME desktop:

- X apps type with your keyboard layouts, follow layout switches, Caps Lock and Num Lock, repeat held keys as GNOME does, and reach the session's input methods (IBus).
- Drag and drop between X apps and Wayland apps, in both directions.
- The title bar is the one GNOME gives X11 windows, and it stays while a window is maximised.
- An X app that hangs gets GNOME's "not responding" dialog, and *Force Quit* ends only that app (1).
- Each X app is its own app in the dash and in Alt+Tab, with its own icon if it has one.
- X apps see GNOME's workspaces, minimising and *Show Desktop*, and can stay below other windows or be translucent. Splash screens, on-screen displays and rofi are shown (1). dmenu is too, but half of it is behind GNOME's top bar, and what you type can be behind the dock ([docs/limitations.md](docs/limitations.md)).
- An X app that starts no longer makes GNOME's screen-sharing indicator flash.

(1) Needs the GNOME Shell extension that xwlbridge brings (GNOME 49 and 50). All changes: [CHANGELOG.md](CHANGELOG.md). Coming from 0.3.0: [the upgrade steps](docs/install.md#upgrading-from-030).

## Contents
- [The problem](#the-problem) · [How it works](#how-it-works) · [Supported desktops](#supported-desktops) · [Install](#install) · [Quick start](#quick-start) · [On-demand session](#on-demand-session)
- [Use cases](#use-cases) · [Coming from xwlrvnc](#coming-from-xwlrvnc) · [Security](#security) · [Limitations](#limitations) · [Troubleshooting](#troubleshooting)
- [Compared with](#compared-with-portals-xwaylandvideobridge-gnome-remote-desktop) · [Documentation](#documentation) · [Credits and licence](#credits-and-licence)

## The problem

GNOME has no X11 session any more on Ubuntu 25.10 and 26.04, Fedora 43, RHEL 10 and its rebuilds (no Xorg server at all, only Xwayland), openSUSE Tumbleweed and Arch (GNOME 50/51). X11 applications still work there through Xwayland. X11 desktop tools do not: Xwayland's root window holds only X windows, and its input reaches only X windows.

Measured on GNOME 50's own Xwayland and through the bridge:

| what an X11 tool does | on Xwayland under GNOME | through xwlbridge |
|---|---|---|
| capture the root (xwd, scrot, ffmpeg x11grab, OBS XSHM, Java Robot) | BadMatch or all black | the GNOME desktop, pixel-exact |
| inject input (XTest: xdotool, PyAutoGUI, VNC servers) | stays inside Xwayland (0 of 2 clicks reached a Wayland window) | reaches every window |
| cursor shape (XFixes) | Xwayland's default cursor | GNOME's cursor sprite |
| monitors (RandR) | one emulated output | GNOME's monitors, with GNOME's names |

## How it works

xwlbridge runs an X server (the engine) whose root window shows the desktop. A backend talks to the compositor: picture in, input and clipboard out.

| backend (`-backend auto\|wlr\|gnome`) | what it uses |
|---|---|
| `gnome` | mutter's D-Bus APIs on the session bus: ScreenCast (PipeWire), RemoteDesktop (input through libei / EIS, clipboard), DisplayConfig (monitor layout, dynamic resolution, DPMS wake). No xdg-desktop-portal and no permission dialog. It must run as the user inside the GNOME session. GNOME shows its screen-sharing indicator while the desktop is mirrored. Needs the `gnome` build feature. |
| `wlr` | upstream's Wayland-protocol backend (wlr-screencopy / ext-image-copy-capture, virtual pointer and keyboard, data-control) for sway, labwc and other wlroots compositors. The default build has only this backend. |

`auto` picks gnome for mutter and wlr otherwise.

| engine (`-engine builtin\|xvfb\|xvnc\|xwayland`) | what it is |
|---|---|
| `builtin` | xwlbridge's own minimal X server (from upstream). No extra packages. A subset of X11: read-only XKEYBOARD from the compositor's keymap (`-noxkb` hides it), RandR monitors/CRTCs/modes, MIT-SHM, the core screen-saver requests (`xset s`), the bell. No XInput2, no RECORD, no Composite, no MIT-SCREEN-SAVER. |
| `xvnc` | TigerVNC's Xvnc, its VNC listener confined to a private Unix socket. Complete X11. Resizes with the desktop. RealVNC's `/usr/bin/Xvnc` (set-uid launcher) and any set-uid server are refused; `-xserver PATH` picks the binary. |
| `xvfb` | Xorg's Xvfb. Complete X11. Fixed size. |
| `xwayland` | A rootful Xwayland on a private headless Wayland compositor inside xwlbridge. It never touches your session. Complete X11. Resizes. The complete engine on RHEL/AlmaLinux 10. A few percent of frames can be torn during fast motion. |

The stock engines (xvfb, xvnc, xwayland) need the `xvfb` build feature and `xkbcomp`. An agent, an ordinary X client of the engine, puts the captured desktop on the root window, mirrors cursor, keymap and screen layout, forwards the input its clients inject, and bridges the clipboard.

Only XTest meant for the desktop is forwarded. `-xtesthelpers` and `-xtestdrivers` tell xwlbridge which programs' XTest drives only bridge windows, or always reaches the desktop. This is an accident filter, not a security boundary.

## Supported desktops

| mutter / GNOME | where checked | status |
|---|---|---|
| 51 (Arch 51.0) | container smoke 9/9 on builtin, xvnc, xvfb | works |
| 50 (Ubuntu 26.04: 50.1; openSUSE Tumbleweed: 50.5) | real desktops, VMs, containers | primary platform |
| 49 (Fedora 43: 49.8; AlmaLinux 10.2: 49.4) | real sessions in VMs, container smoke | works |
| 48 (Debian 13: 48.7) | real session in a VM, multi-monitor and scaling, container smoke 9/9 | works; VNC viewers and tools type by the first input source in GNOME's list, also after a switch ([docs/limitations.md](docs/limitations.md)) |
| 47 (Fedora 41) | real session in a VM | works; typing as on 48 |
| 46 (Ubuntu 24.04: 46.2) | real session in a VM, container smoke 9/9 | works; the cursor is drawn into the picture (cursor metadata can crash mutter 46); typing as on 48 |
| 45 and older (RHEL 9: mutter 40) | package inspection | not supported: no ConnectToEIS, picture without input; use GNOME on Xorg there |
| labwc 0.9 (Raspberry Pi OS, Debian 13, aarch64, Pi 5) | native build, headless labwc tests | wlr backend + builtin works; `-engine xwayland` 17-18 of 18 checks per run in a labwc container |
| sway and other wlroots compositors | upstream backend | not re-tested in this fork beyond labwc |
| KDE Plasma | – | not supported (no backend) |

The GNOME Shell extension that `-showwindows` uses is for GNOME 49 and 50. On other versions `-showwindows` works without the extension, and so without the window sync and without HiDPI scaling ([docs/extension.md](docs/extension.md)).

Where GNOME on Xorg still exists (Ubuntu 24.04, Debian 13, RHEL 9), X11 tools work natively and do not need this.

## Install

Recommended: the release bundle `xwlbridge-<version>-x86_64-<distro>.tar.gz` and its `.sha256` from the [Releases page](https://github.com/kulogix/xwlbridge/releases). Run as the desktop user, no sudo.

```sh
sha256sum -c xwlbridge-*.tar.gz.sha256
tar xzf xwlbridge-*.tar.gz && cd xwlbridge-*/
./install.sh
~/.local/bin/xwlbridge-ctl doctor
```

`install.sh` installs `~/.local/bin/xwlbridge` and `xwlbridge-ctl`, both systemd user units, the settings file `~/.config/xwlbridge/xwlbridge.conf`, an app-grid entry and, on GNOME 49 and 50, the GNOME Shell extension `xwlbridge-windows@xwlbridge`, which starts at the next login. It then starts one of the services and runs the doctor. The doctor checks the service that `install.sh` enabled (`--display` or `--realvnc` names one). On Ubuntu, `~/.local/bin` is on PATH only after the next login. The bundle's x86_64 binary needs glibc >= 2.39. Uninstall: `~/.local/share/xwlbridge/uninstall.sh`.

Upgrading from 0.3.0: run the new `install.sh` over the old install, then log out and in once. See [Upgrading from 0.3.0](docs/install.md#upgrading-from-030).

Build from source (Ubuntu 24.04/26.04, Debian 13 shown; Rust is pinned by `rust-toolchain.toml`):

```sh
sudo apt install build-essential pkg-config libclang-dev libpipewire-0.3-dev libspa-0.2-dev curl ca-certificates git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
. "$HOME/.cargo/env"
git clone https://github.com/kulogix/xwlbridge && cd xwlbridge
rustup toolchain install
cargo build --profile dist --features gnome,xvfb   # stripped; --release keeps debug info (more than 200 MB)
sudo apt install xwayland x11-xkb-utils           # runtime: Xwayland, xkbcomp for the stock engines
packaging/install.sh                              # the same per-user install as the bundle's
```

Optional engines on Ubuntu/Debian: `tigervnc-standalone-server xvfb`. Other distributions, runtime packages, firewall notes: [docs/install.md](docs/install.md).

First run, from a terminal in your GNOME session (`~/.local/bin/xwlbridge` until `~/.local/bin` is on your PATH):

```sh
xwlbridge -backend gnome -engine builtin xdpyinfo | grep -E 'name of display|dimensions'
```

## Quick start

`install.sh` has already started a bridge display: `xwlbridge.service`, or `xwlbridge-realvnc.service` when RealVNC Server is installed. Run X11 tools on it:

```sh
xwlbridge run -- xdotool getmouselocation
xwlbridge run -- sh -c 'echo "$DISPLAY"'     # the bridge's display, for tools that take it as an argument
```

`xwlbridge run` finds the running bridge, sets the engine's cookie, hides Wayland and pins toolkits (GTK, Qt, SDL, Electron, Firefox, Clutter, winit) to X11. `xwlbridge run -print` prints that environment.

A bridge of your own, without the services: when more than one bridge runs, `xwlbridge run` needs `-display N`.

```sh
xwlbridge -backend gnome -engine xvnc -display 20 -nowrap &
xwlbridge run -display 20 -- xdotool getmouselocation
```

`-engine xvnc` needs TigerVNC's Xvnc (`sudo apt install tigervnc-standalone-server`; Fedora: `tigervnc-server-minimal`). `-engine builtin` needs no extra package and `-engine xwayland` only Xwayland.

Packaged services (two systemd user units):

- `xwlbridge.service`: the bridge display alone, for X11 tools.
- `xwlbridge-realvnc.service`: RealVNC Server on the bridge.

```sh
xwlbridge-ctl --display show     # prints the display of xwlbridge.service
```

`install.sh` picks `xwlbridge-realvnc.service` when `vncserver-x11` is installed, else `xwlbridge.service`.

## On-demand session

The GNOME remote-desktop session runs on demand. It runs while an X client watches (DAMAGE), reads the screen or injects input, and stops after a while.

| flag | meaning |
|---|---|
| `-warm secs\|always` | keep the session this long after the last activity (default 10 s) |
| `-linger secs` | keep it this long after an X client that read the screen (a screenshot tool) went away (default 30 s) |
| `-alwayson` | same as `-warm always` |
| `-coldconnect none\|start` | stock engines: what a client that connects while the session is stopped does: `none` starts nothing (only its screen reads and input start the session), `start` starts it at once (default `none` under `-showwindows`, so X apps that just start cost no session and GNOME's sharing indicator does not flash for them; `start` otherwise) |
| `-coldwait ms` | builtin: a screen read may wait this long while the session starts (default 2000) |

One-shot caveat on the stock engines: a fast one-shot screen read right after connecting, while the session is stopped, can be black. xwd, import, scrot, maim and PyAutoGUI read within about 30 ms of connecting. In the release test 14 to 17 of 32 one-shot captures were correct on xvnc and xvfb (the others black); Java Robot, Wine and ffmpeg got the current desktop. The builtin engine waits for the session (32 of 32 correct). Remedy: run with `-alwayson` on hosts that need instant one-shot captures (GNOME's sharing indicator then stays up), or take a throw-away first shot.

## Use cases

### RealVNC Server

Tested: RealVNC Server 6.11 (licensed) in user mode on the bridge with the real RealVNC Viewer 6.22: picture, input, clipboard both ways, audio, printing, file transfer both ways and 30 fps video (containers, mutter 50.1); multi-monitor and scaling on mutter 46/48/50; Ubuntu 26.04 VMs; daily use on an Ubuntu 26.04 desktop. RealVNC Server 7.17 unlicensed: UI and startup only. You need your own RealVNC licence; this project contains none.

`-uidisplay auto` puts RealVNC's tray icon, status window, Options and prompts on the GNOME desktop. Configure RealVNC in `~/.vnc/config.d/vncserver-x11` (mode 0600), not on the command line, which RealVNC forgets on reload.

```sh
systemctl --user enable --now xwlbridge-realvnc.service
```

Details: [docs/realvnc-server-6.md](docs/realvnc-server-6.md).

### x11vnc

```sh
x11vnc -storepasswd ~/.vnc/passwd                 # once
xwlbridge run -- x11vnc -nomodtweak -xrandr -localhost -rfbauth ~/.vnc/passwd -forever -shared
```

Tested on an Ubuntu 26.04 VM: x11vnc picture and keys on the service's display. Also tested next to RealVNC Server on one display (containers).

### TigerVNC x0vncserver

```sh
xwlbridge run -- x0vncserver -localhost -PasswordFile ~/.vnc/tigervnc.passwd
```

Tested with the xvnc engine (containers). Create the password file with TigerVNC's `vncpasswd` (`tigervncpasswd` on
Debian/Ubuntu; with RealVNC installed, plain `vncpasswd` is RealVNC's). TigerVNC's server is not packaged on
RHEL/AlmaLinux 10.

### OBS Studio

Prefer OBS's own Screen Capture (PipeWire) source when it is enough. For OBS's X11 capture, run OBS on the desktop and
point only its capture at the bridge display: `QT_QPA_PLATFORM=xcb obs`, a Screen Capture (XSHM) source, Advanced
Settings, X Server = the bridge's display (`xwlbridge run -- sh -c 'echo "$DISPLAY"'` prints it, for example `:2`). Tested with the xvnc engine (OBS 32.1, containers); on GNOME's Xwayland the same source
records black. Details: [docs/no-split.md](docs/no-split.md).

### ffmpeg and GStreamer

```sh
xwlbridge run -- sh -c 'ffmpeg -f x11grab -framerate 30 -i "$DISPLAY" desktop.mkv'   # ffmpeg takes the display as an argument
xwlbridge run -- gst-launch-1.0 ximagesrc ! videoconvert ! x264enc tune=zerolatency ! matroskamux ! filesink location=desktop.mkv
```

ffmpeg x11grab (30 frames) was tested on Ubuntu 26.04 and with EPEL's ffmpeg-free on AlmaLinux 10.2.

### Automation: xdotool, PyAutoGUI, Java Robot

```sh
xwlbridge run -- xdotool mousemove 640 360 click 1 type 'hello'
xwlbridge run -- python3 my_pyautogui_script.py
xwlbridge run -- java -jar my-robot-tests.jar
```

xdotool typing and a click were tested on Ubuntu 26.04. Java's `Robot` uses the RemoteDesktop/ScreenCast portal on
Wayland unless `-Dawt.robot.screenshotMethod=x11` keeps it on X11; `xwlbridge run` sets that option through
`JAVA_TOOL_OPTIONS`. Tools can type the characters that the desktop's current keyboard layout has (see
[Limitations](#limitations)).

### Screenshot tools

xwd, scrot, import and maim work on the bridge. On the stock engines see the one-shot caveat above.

### X11-only remote-access apps

TeamViewer 15.82 and newer works on GNOME 50 by itself. TeamViewer 15.20.6 (2021) worked through the bridge on Ubuntu 26.04 and AlmaLinux 10.2, with helpers from `contrib/legacy-remote-access/` (in a clone of this repository; the release bundle and the Debian package do not contain them) and, with 0.1.0, `-xtestdrivers default,TeamViewer_Desktop`. From 0.1.1 TeamViewer's capture process is a default desktop driver, so that flag is not needed. Old builds have known security holes. See [docs/legacy-remote-access-apps.md](docs/legacy-remote-access-apps.md).

### Keeping an X app entirely on the bridge

`-showwindows` (stock engines, experimental) shows X windows mapped on the engine display as native desktop windows. It is off by default. For one app, run `xwlbridge -backend gnome -engine xvnc -showwindows APP`. For the packaged services, set `bridge_args=-showwindows` and an `engine` other than `builtin` in `~/.config/xwlbridge/xwlbridge.conf`, then run `xwlbridge-ctl restart`.

- **Decorations.** X windows and dialogs get the title bar that GNOME gives X11 windows (title, close/minimise/maximise buttons in your `button-layout`, double-click to maximise) and invisible resize edges; a click on the header is handed to GNOME's move/resize at the press, so there is no bridge-side drag loop. The header follows GNOME's live settings (button layout, titlebar actions, system font and text scaling, colour scheme, accent, Ubuntu's Yaru colours) through the settings portal, with GSettings as the fallback. Windows that draw their own title bar (`_GTK_FRAME_EXTENTS`, `_MOTIF_WM_HINTS` decorations 0) keep it: one title bar, never two. `-nodecorations`, or `decorations=off` in the service settings, restores the 0.2.0 look.
- **App identity.** An X app that no installed `.desktop` entry matches gets a hidden (`NoDisplay`) entry the bridge writes
  to the top level of `~/.local/share/applications/` as `xwlbridge-<name>.desktop` (marked `X-Xwlbridge-Generated`; it never overwrites a file it did not write),
  so each app is its own app in the dash and Alt+Tab and *Quit* closes only its windows, as on GNOME's own Xwayland;
  launching that entry starts the app on the bridge (`xwlbridge run`). Its `_NET_WM_ICON` becomes the entry's icon (a PNG under `~/.local/share/icons/hicolor/`), so the dash and Alt+Tab show the app's own picture. `-nodesktopfiles`, or `desktopfiles=off`, turns both off.
- **Window types and transients.** A client's panels, toolbars, menus and dialogs belong to its main window, so they stay above it; a focused transient that goes away gives the keyboard back to its parent; a window a client moves off the X screen is put back on it; and a GTK 4 client-side-decorated window resizes from its shadow margin as it does on Xwayland.
- **System tray and notifications.** XEmbed icons (Java, Wine, GTK, Qt, ...) appear on GNOME's top bar as StatusNotifierItems with a menu of three entries (*Open*, *Menu*, which opens the application's own menu, and *Middle click*), and their balloon messages become GNOME notifications. This needs GNOME's AppIndicator extension ([docs/tray.md](docs/tray.md)); `-notray`, or `tray=off`, leaves the tray alone as 0.2.0 did.
- **Drag and drop.** Files, links and text can be dragged from a Wayland app onto an X window and from an X app onto a Wayland app, as on GNOME's own Xwayland.
- **Keyboard.** X windows type with GNOME's keyboard layouts and follow a switch of the input source, Caps Lock, Num Lock and GNOME's key repeat. An app that grabs the keyboard gets GNOME's shortcuts while the grab lasts if GNOME's rule for Xwayland apps grants it: the VM and VNC viewers on GNOME's own list, apps that announce the grab (SDL 3 games do), and those you add to `xwayland-grab-access-rules`. Without the GNOME Shell extension, GNOME asks first.
- **Window state.** With the GNOME Shell extension, X apps see GNOME's workspaces, minimising and *Show Desktop*, and can ask to be moved to a workspace, kept above or below other windows, maximised on one axis or shown translucent. Shaped windows keep their shape, with or without it.
- **Hung apps.** With the GNOME Shell extension, an X app that answers window managers' pings (`_NET_WM_PING`) and stops doing so gets GNOME's own "not responding" dialog, and *Force Quit* ends that app only.
- **HiDPI and mixed DPI.** Xwayland's native-scaling model: the X screen is the desktop's logical layout times S (the largest monitor scale, rounded up), surfaces are committed at S times their logical size, input is converted back, and the engine display mirrors GNOME's full 53-key XSETTINGS table and `RESOURCE_MANAGER` live. GTK 3/4, Qt 6 and Xft apps then get the same physical size as on GNOME's Xwayland at 1x and 2x. This needs the GNOME Shell extension, which tells the bridge the scale. `-nohidpi`, `hidpi=off` or `XWLBRIDGE_HIDPI=off` restores the 0.2.0 scaling; with a scaled monitor, window positions and sizes are then not synced.
- **Input methods.** The bridge runs the distribution's `Xwayland-session.d` scripts on the engine display as GNOME does for its Xwayland, so XIM apps (xterm, Tk, Motif, Java, Wine) reach the session's IBus through `ibus-x11`, and `00-xrdb` merges `~/.Xresources`. GTK, Qt and SDL apps reach IBus without a script. `-sessionscripts default|all|off` (or `sessionscripts=` in the service settings) chooses: `default` skips `00-pulseaudio-x11`, `all` runs it too, `off` runs none.
- **Games.** On Xvnc, one RandR output per monitor; a game's mode change on its own output is kept and the game is shown letterboxed on that monitor with clicks mapped through the letterbox. The mode is restored on unfullscreen, minimise, focus loss, exit or monitor change. A window that does not set its own size again can keep the size of that mode when it leaves fullscreen. The CPU composition is the default; `XWLBRIDGE_GAME_PRESENT=gpu` selects the opt-in GPU presentation path.
- **Window sync.** With the GNOME Shell extension (GNOME 49 and 50; `extension=off` opts out), an X window and its desktop window keep one position: a window that moves or resizes itself moves on the desktop too, X windows open where the app asks, and GNOME's moves, maximising, stacking and focus reach the X app. Without it, X windows open where GNOME puts them, and a window that moves itself moves only inside X.

`-windowbuttons LAYOUT` overrides the decoration button layout, `-sessionscripts default|all|off` chooses the session scripts, and `-nodecorations`, `-nodesktopfiles`, `-notray` and `-nohidpi` each turn one feature off. `extension=off` turns off the window sync, everything else that needs the GNOME Shell extension, and the HiDPI scaling. See [docs/no-split.md](docs/no-split.md), [docs/tray.md](docs/tray.md), [docs/hidpi.md](docs/hidpi.md) and [docs/extension.md](docs/extension.md).

### Accessibility

`tools/x11-a11y-proxy` shows windows of an app running on the bridge as GNOME windows with accessible objects, for Orca. It is in a clone of this repository, not in the release bundle, and needs `python3-gi gir1.2-gtk-4.0 gir1.2-atspi-2.0 python3-xlib dbus` (Ubuntu/Debian). See [docs/accessibility.md](docs/accessibility.md).

### Input Leap / Barrier, conferencing apps

Input Leap/Barrier server: does not work, because X clients do not see what the local user types and clicks on the desktop. Input Leap/Barrier client: not tested. Conferencing apps in X11 mode: not tested.

## Coming from xwlrvnc

From upstream xwlrvnc (`cargo install xwlrvnc`, run as `xwlrvnc vncserver-x11` on a wlroots compositor): replace `xwlrvnc` with `xwlbridge` in your command, for example `xwlbridge vncserver-x11`. Upstream's flags still work, and `-backend auto` picks the wlroots backend there. `cargo uninstall xwlrvnc` removes the old binary. On GNOME, use the packaged services instead (see [Install](#install)). The X vendor string is now `xwlbridge`. Upstream has no control script, unit or settings directory, so there is nothing to migrate.

From a pre-release package of this fork: before 0.1.0 those unpublished packages also used the name xwlrvnc. Their names changed: `xwlrvnc-ctl` → `xwlbridge-ctl`, `xwlrvnc.service` → `xwlbridge-realvnc.service`, `~/.config/xwlrvnc` → `~/.config/xwlbridge`, `XWLRVNC_*` → `XWLBRIDGE_*`. The lock-screen extension UUID is now `xwlbridge-lockscreen@xwlbridge`; re-enable it. Move such an install with:

```sh
xwlbridge-ctl migrate --dry-run
xwlbridge-ctl migrate
```

`install.sh` runs it once when it finds such an install.

## Security

- The bridge display is your desktop. Any client that can connect sees the whole screen, types and clicks anywhere and reads and writes the clipboard, with no portal prompt. Treat access like access to your logged-in session.
- The builtin engine admits only your user and root. Stock engines get a fresh MIT-MAGIC-COOKIE plus localuser entries for your uid and root. Never run `xhost +` on it.
- VNC servers on top are reachable from the network unless you restrict them: use `-localhost` and SSH tunnels, or a password and encryption.
- xwlbridge needs no root, and `install.sh` installs nothing system-wide (the optional Debian package does).

Report vulnerabilities privately through GitHub's private vulnerability reporting. See [SECURITY.md](SECURITY.md).

## Limitations

- X clients do not see what the local user types and clicks in GNOME and in Wayland apps (no RECORD, XInput2 raw events, passive key grabs, idle time): global hotkeys, key display tools and an Input Leap/Barrier server do not work. With `-showwindows` they see the input on the X windows it shows.
- Stock engines do not follow GNOME's pointer position.
- Characters that the desktop's current keyboard layout does not have (`é` under a US layout) are not typed, whether a VNC viewer or `xdotool type` sends them. Paste them, or add a layout that has them and switch to it. On GNOME 46 to 48 also put that layout first in GNOME's list of input sources: there the bridge cannot see which one is in use, and viewers and tools type by the first.
- GNOME's Wayland windows are not X windows: wmctrl and `xdotool search` see only the windows `-showwindows` shows (through `_NET_CLIENT_LIST`), never native Wayland ones.
- Xvnc gets one RandR output per monitor. Xvfb has a fixed screen and Xwayland follows the desktop's size, both with one output for the whole desktop.
- Runs inside a logged-in GNOME session only, not at the login screen. While the screen is locked, viewers see a padlock, unless the lock-screen extension in [contrib/gnome-shell](contrib/gnome-shell/README.md) is enabled.
- A restart of the bridge ends every X client on its display.
- `-showwindows` and `-showscreen` are experimental.
- GNOME 45 and older: no input. KDE: no backend.
- Not tested: aarch64 GNOME.

More: [docs/limitations.md](docs/limitations.md).

## Troubleshooting

Start with `xwlbridge-ctl doctor`, `xwlbridge-ctl logs -f`, or run with `-verbose`. Black one-shot screenshots on the stock engines: see [On-demand session](#on-demand-session). More: [docs/troubleshooting.md](docs/troubleshooting.md).

## Compared with portals, xwaylandvideobridge, gnome-remote-desktop

| | xwlbridge | xdg-desktop-portal ScreenCast / RemoteDesktop | Xwayland `-enable-ei-portal` | XWayland Video Bridge | gnome-remote-desktop |
|---|---|---|---|---|---|
| who uses it | unmodified X11 tools | apps written for the portal API | X11 apps injecting XTest | X11 apps that share a window or screen | RDP/VNC clients |
| screen capture | whole desktop as an X root | yes, per consent | no | one chosen window or screen | yes |
| input injection | yes, all windows | yes, per consent | yes, via the portal | no | yes |
| user prompt | none (GNOME's indicator shows) | every session | yes | every share | set in Settings |
| X11 protocol needed | yes | no | yes | yes | no |
| scope | GNOME (mutter >= 46) and wlroots | every desktop with a portal backend | compositors with a RemoteDesktop portal | KDE, other desktops with portals | GNOME |

## Documentation

- [docs/install.md](docs/install.md)
- [docs/realvnc-server-6.md](docs/realvnc-server-6.md)
- [docs/no-split.md](docs/no-split.md)
- [docs/extension.md](docs/extension.md)
- [docs/hidpi.md](docs/hidpi.md)
- [docs/tray.md](docs/tray.md)
- [docs/accessibility.md](docs/accessibility.md)
- [docs/legacy-remote-access-apps.md](docs/legacy-remote-access-apps.md)
- [docs/architecture.md](docs/architecture.md)
- [docs/limitations.md](docs/limitations.md)
- [docs/troubleshooting.md](docs/troubleshooting.md)
- [docs/testing.md](docs/testing.md)
- [packaging/README.md](packaging/README.md)
- [CHANGELOG.md](CHANGELOG.md)
- [CONTRIBUTING.md](CONTRIBUTING.md)

## Credits and licence

MIT. Based on [xwlrvnc](https://github.com/pgaskin/xwlrvnc), Copyright (c) 2026 Patrick Gaskin. His notice is kept in [LICENSE](LICENSE). The git history keeps all upstream commits with their authorship. The tag `upstream-base` marks upstream v0.0.8; our work is `git log upstream-base..`.

RealVNC® and VNC® are trademarks of RealVNC Ltd. GNOME is a trademark of the GNOME Foundation. X Window System is a trademark of The Open Group. xwlbridge is not affiliated with or endorsed by any of them.
