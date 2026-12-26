# Installing xwlbridge

xwlbridge is an X display that mirrors your Wayland desktop, so X11 screen-capture, remote-desktop and automation tools work on Wayland-only systems (GNOME first). Examples are RealVNC Server, x11vnc, xdotool and screen recorders.

The GNOME backend uses mutter's own D-Bus APIs on your session bus:

- ScreenCast with PipeWire for the picture;
- RemoteDesktop with libei (`ConnectToEIS`) for input;
- the RemoteDesktop clipboard;
- DisplayConfig for the monitor layout.

No xdg-desktop-portal and no permission dialog is involved. That is why xwlbridge runs as your user, inside your GNOME session.

For RealVNC Server (its UI on your desktop, the systemd user unit, ports, authentication), read [realvnc-server-6.md](realvnc-server-6.md) after this page.

The build and the runtime packages below were checked in a clean container of each distribution listed: with 0.1.0
on Ubuntu 26.04, Debian 13, Fedora 44 and AlmaLinux 10 (351 of 351 tests each), the others with an earlier version of
the code. 0.1.0 was checked on fresh Ubuntu 26.04.1 (the bundle) and AlmaLinux 10.2 (a source build) virtual machines;
no release since, 0.4.0 included, adds a build dependency or a required runtime package. 0.2.0 added the bundled GNOME Shell extension (GNOME 49 and 50; see [extension.md](extension.md)), which install.sh installs and enables. From 0.3.0 on, the title bars of `-showwindows` are painted with cairo and pango, which the bridge loads when it runs and every GNOME desktop has; without them the title bars have no title and no buttons.

## Install the release bundle (recommended)

Download `xwlbridge-<version>-x86_64-<distro>.tar.gz` and its `.sha256` file from the [Releases page](https://github.com/kulogix/xwlbridge/releases). Then, as the desktop user (no sudo):

```sh
sha256sum -c xwlbridge-<version>-x86_64-<distro>.tar.gz.sha256
tar xzf xwlbridge-<version>-x86_64-<distro>.tar.gz
cd xwlbridge-<version>-x86_64-<distro>
./install.sh
```

The bundle's x86_64 binary needs glibc 2.39 or newer. It ran on Ubuntu 26.04 and AlmaLinux 10.2.

install.sh installs:

- `~/.local/bin/xwlbridge` and `~/.local/bin/xwlbridge-ctl`;
- two systemd user units in `~/.config/systemd/user`: `xwlbridge-realvnc.service` (RealVNC Server on the bridge) and `xwlbridge.service` (the bridge display alone, for X11 tools);
- a settings file, `~/.config/xwlbridge/xwlbridge.conf`;
- an app-grid entry;
- on GNOME 49 and 50, the GNOME Shell extension `xwlbridge-windows@xwlbridge` for `-showwindows`, in `~/.local/share/gnome-shell/extensions/`. GNOME runs it after you log out and in once ([extension.md](extension.md)).

It enables and starts one unit, then runs the doctor. The unit is `xwlbridge-realvnc.service` when `vncserver-x11` is installed, otherwise `xwlbridge.service`. Use `--service` to choose. An upgrade keeps the unit you had enabled.

On Ubuntu, `~/.local/bin` is on your PATH only after the next login. Until then, run:

```sh
~/.local/bin/xwlbridge-ctl doctor
```

The doctor checks the service that install.sh enabled. `xwlbridge-ctl --display doctor` checks `xwlbridge.service` and
`xwlbridge-ctl --realvnc doctor` checks `xwlbridge-realvnc.service`.

install.sh options:

| option | meaning |
|---|---|
| `--bin PATH` | binary to install |
| `--prefix DIR` | install prefix (default `~/.local`) |
| `--service realvnc\|display` | which unit to enable |
| `--port N\|realvnc` | VNC port, or RealVNC's own setting; for a new settings file only |
| `--engine auto\|builtin\|xvnc\|xvfb\|xwayland` | engine to use; for a new settings file only |
| `--no-enable` | do not enable the unit |
| `--no-start` | do not start or restart the unit |
| `--no-extension` | leave the GNOME Shell extension out, and remove a copy an earlier install.sh put there; sets `extension=off`, which also turns off the HiDPI scaling of `-showwindows` |

To remove the bundle install:

```sh
~/.local/share/xwlbridge/uninstall.sh
```

Options: `--keep-config` keeps your settings. `--purge` also removes RealVNC files created since the install. Your `~/.vnc` files from before the install are never touched. After an install with `--prefix DIR`, run `DIR/share/xwlbridge/uninstall.sh --prefix DIR`.

### Coming from xwlrvnc

Upstream xwlrvnc (`cargo install xwlrvnc`) needs no migration: run `xwlbridge` where you ran `xwlrvnc` (see the README). Pre-release packages of this fork also used the name xwlrvnc before 0.1.0. install.sh runs `xwlbridge-ctl migrate` once when it finds such an install. The old files stay until you run `~/.local/share/xwlrvnc/uninstall.sh --keep-config`.

## Upgrading from 0.3.0

Upgrade the same way you installed. Your settings are kept. In order:

1. Save your work in the X apps that run on the bridge's display. The bridge restarts: these apps end, and VNC viewers are disconnected for a moment.
2. Install 0.4.0 over the old version, as described below for each kind of install.
3. If you use the lock-screen extension from `contrib/gnome-shell`, copy its new version over the old one, as [its page](../contrib/gnome-shell/README.md) says. `install.sh` and the packages do not do that. With the old version a screen lock can count as a "Stop sharing". It needs a new login too, on every GNOME version.
4. On GNOME 49 and 50, [log out and in once](#log-out-and-in-once-for-the-window-extension).
5. Read the [changed defaults](#changed-defaults).

**Release bundle.** Unpack the new bundle and run its `install.sh`, as for a new install:

```sh
sha256sum -c xwlbridge-<version>-x86_64-<distro>.tar.gz.sha256
tar xzf xwlbridge-<version>-x86_64-<distro>.tar.gz
cd xwlbridge-<version>-x86_64-<distro>
./install.sh
```

**Source tree.** Check out the new version, build it and run `install.sh`. 0.4.0 needs no new build dependency and the same Rust version:

```sh
git fetch --tags && git checkout v0.4.0
cargo build --profile dist --features gnome,xvfb
packaging/install.sh
```

For both:

- `install.sh` keeps the service you had enabled and restarts it. An extension you turned off stays off.
- If you had enabled neither service, `install.sh` enables and starts one, as for a new install. Add `--no-enable --no-start` if you do not want that.
- If you run both services, `install.sh` restarts only `xwlbridge-realvnc.service`. Restart the other one yourself: `xwlbridge-ctl --display restart`.
- With `--no-start` the old bridge runs on, and the new one starts with your next login.
- If you installed with `--prefix DIR`, give the same `--prefix DIR` again.

**Debian package.** Check out the new version, build the package and install it over the old one. The package cannot restart the services of the users, so each user then restarts their own from the GNOME session:

```sh
git fetch --tags && git checkout v0.4.0
packaging/build-deb.sh
sudo apt install ./target/debian/xwlbridge_0.4.0-1_amd64.deb
systemctl --user daemon-reload      # each user
xwlbridge-ctl restart               # each user
```

A user who runs both services also runs `xwlbridge-ctl --display restart`.

**Only the binary.** Build it as above, copy it over the old one and start your bridge again:

```sh
install -Dm755 target/dist/xwlbridge ~/.local/bin/xwlbridge
```

From a release before 0.3.0 the steps are the same. [CHANGELOG.md](../CHANGELOG.md) lists what changed in between.

### Log out and in once for the window extension

GNOME Shell loads the files of an extension at login only. After the upgrade the new extension `xwlbridge-windows@xwlbridge` is installed, but GNOME Shell keeps running the old one until you log out and in. This matters for `-showwindows`. The doctor, which `install.sh` runs at its end, shows it under "GNOME integration":

```
[WARN] window extension xwlbridge-windows@xwlbridge 0.4.0 is installed (...), but GNOME Shell still runs version 1.0: log out and in once
```

Up to 0.3.0 the extension always called itself 1.0. After the next login the line reads:

```
[ OK ] window extension xwlbridge-windows@xwlbridge 0.4.0 is active (API v1) (...)
```

On GNOME 46 to 48 and on GNOME 51 the window extension is not used, so you need not log out for it.

The bridge and the extension may have different versions meanwhile. The bridge asks the extension which features it has, and leaves out what it lacks:

| bridge | extension | what works |
|---|---|---|
| 0.4.0 | 0.3.0, until the next login | The window sync of 0.3.0: positions and sizes, the position a window opens at, stacking, maximising, keep-above, attention and activation. Also everything new that does not need the extension: drag and drop, GNOME's keyboard layouts, input methods, the new title bar, the entries for X apps. Splash screens, on-screen displays, rofi and dmenu are shown, but like ordinary windows: they are in Alt+Tab and can take the keyboard. |
| 0.3.0 | 0.4.0, after [going back](#going-back-to-030) until the next login | Everything 0.3.0 does. The new extension still has every call that the 0.3.0 bridge uses. |

These new features, among others, need the new extension, so the next login:

- GNOME's "not responding" dialog for a hung X app;
- X apps hear of workspaces, of *Show Desktop* and of being minimised, and can ask for a workspace or for all of them;
- keep-below, opacity, maximising on one axis, opening minimised without showing first, and staying out of the dash and Alt+Tab;
- GNOME's shortcuts for an app that grabs the keyboard, without a question from GNOME first.

### Changed defaults

An old settings file is not changed. It lacks the new settings, and their defaults apply; `xwlbridge-ctl config show` prints them all. Without `-showwindows`, the first three rows do not apply.

| setting | in 0.3.0 | in 0.4.0 | to change it |
|---|---|---|---|
| `-coldconnect`, with `-showwindows` | `start`: each X app that started made GNOME's sharing indicator flash | `none`: only a screen read or input starts the session | add `-coldconnect start` to `bridge_args`, for example `bridge_args=-showwindows -coldconnect start` |
| `sessionscripts` (`-sessionscripts`), with `-showwindows` | did not exist, no scripts ran | `default`: the distribution's `Xwayland-session.d` scripts run on the bridge's display | `sessionscripts=off` |
| `desktopfiles` (`-nodesktopfiles`), with `-showwindows` | did not exist, no entries were written | `on`: an X app without a `.desktop` entry gets a hidden one in `~/.local/share/applications/` | `desktopfiles=off` |
| `capture=monitor` (`-recordmonitor`), before mutter 51 | recorded with RecordMonitor, where turning a monitor off crashes GNOME Shell | records with RecordArea | see [GNOME versions](#gnome-versions) |
| `display=N` (`-display N`), when another X server has that display | a stock engine could take the display over | the bridge names the other server and exits with status 1 | another number, or `display=auto` |
| the window extension, with the Debian package | off until you enabled it | the service enables it for you once, at its first start | `extension=off`, or turn it off in the Extensions app |

With `-showwindows` you will also notice:

- The title bar is 37 px high instead of 46, and it stays while a window is maximised. The font set for GNOME's title bars (`titlebar-font`) no longer changes it.
- A window that asks for a position opens one title bar lower: the position is now that of the title bar, not of the app's content.
- Palettes, toolbars and windows that ask to stay out of the taskbar are no longer in Alt+Tab and the dash (with the new extension).
- A script that writes a window's `_NET_WM_STATE` property itself, or asks for `_NET_WM_STATE_HIDDEN` to minimise a window, no longer has an effect. Use the requests that `wmctrl -b` and `xdotool windowminimize` send.

### Going back to 0.3.0

1. Remove the two settings that 0.3.0 does not know. A settings file that 0.4.0 created has them, and with them 0.3.0's service does not start (`unknown setting`, exit status 78). Also take `-sessionscripts` and `-nodesktopfiles` out of `bridge_args` if you put them there.

   ```sh
   xwlbridge-ctl config unset desktopfiles
   xwlbridge-ctl config unset sessionscripts
   ```

2. Install 0.3.0 over 0.4.0: run the `install.sh` of the 0.3.0 bundle or source tree. With the Debian package, run `sudo apt install --allow-downgrades ./xwlbridge_0.3.0-1_amd64.deb`, then `systemctl --user daemon-reload` and `xwlbridge-ctl restart` as each user.
3. Log out and in once, so that GNOME Shell loads the extension of 0.3.0.

The hidden entries that 0.4.0 wrote for X apps stay, with a record of when each was last used, and 0.3.0's `uninstall.sh` does not know them. To remove them, their icons and the records:

```sh
grep -lZxF X-Xwlbridge-Generated=true ~/.local/share/applications/xwlbridge-*.desktop | xargs -0r rm -f --
rm -f ~/.local/share/icons/hicolor/*/apps/xwlbridge-*.png
rm -rf ~/.local/share/xwlbridge/used ~/.local/share/xwlbridge/early-entries.*
```

## Requirements

- GNOME on Wayland with mutter 46 or newer. See the table below.
- PipeWire. Every GNOME desktop has it.
- Xwayland, so RealVNC's own windows can appear on GNOME (`-uidisplay`), for the clipboard of the stock engines, and for `-engine xwayland`. GNOME installs it.
- `xkbcomp` for the stock engines (xvfb, xvnc, xwayland).
- The builtin engine needs no extra packages.
- To build: Rust (the locked dependencies need 1.89 or newer), a C toolchain, pkg-config, libclang and the PipeWire development headers.

## GNOME versions

| mutter / GNOME | where checked | status |
|---|---|---|
| 51 (Arch 51.0) | container smoke 9/9 on builtin, xvnc, xvfb | works |
| 50 (Ubuntu 26.04: 50.1; openSUSE Tumbleweed: 50.5) | real desktops, VMs, containers | primary platform |
| 49 (Fedora 43: 49.8; AlmaLinux 10.2: 49.4) | real sessions in VMs, container smoke | works |
| 48 (Debian 13: 48.7) | real session in a VM, multi-monitor and scaling, container smoke 9/9 | works; VNC viewers and tools type by the first input source in GNOME's list, also after a switch ([limitations.md](limitations.md)) |
| 47 (Fedora 41) | real session in a VM | works; typing as on 48 |
| 46 (Ubuntu 24.04: 46.2) | real session in a VM, container smoke 9/9 | works; the cursor is drawn into the picture (cursor metadata can crash mutter 46); typing as on 48 |
| 45 and older (RHEL 9: mutter 40) | package inspection | not supported: no ConnectToEIS, picture without input; use GNOME on Xorg there |
| labwc 0.9 (Raspberry Pi OS, Debian 13, aarch64, Raspberry Pi 5) | native build and headless labwc tests | wlr backend + builtin works (input, clipboard, picture exact); `-engine xwayland` 17-18 of 18 checks per run in a labwc container |
| sway and other wlroots compositors | upstream backend | not re-tested in this fork beyond labwc |
| KDE Plasma | -- | not supported (no backend) |

The window extension of `-showwindows` is for GNOME 49 and 50. On other versions install.sh leaves it out, and `-showwindows` works without the window sync and without HiDPI scaling ([extension.md](extension.md), [hidpi.md](hidpi.md)).

Where GNOME on Xorg still exists (Ubuntu 24.04, Debian 13, RHEL 9), X11 tools work natively and do not need this.

`-recordmonitor` (setting `capture=monitor`) is honoured on mutter 51 or newer only. Before 51, disabling a monitor recorded with RecordMonitor crashes GNOME Shell, and with it the whole session ([mutter#2718](https://gitlab.gnome.org/GNOME/mutter/-/issues/2718), fixed in 51 by mutter!5316 and not backported to 50.x). So there, and when the bridge can't read mutter's version, it refuses RecordMonitor, says so once in its log, and records with RecordArea, the default: the same pixels, with damage found by comparing tiles instead of from mutter's damage hints. `XWLBRIDGE_RECORDMONITOR=force` in the bridge's environment overrides the version check; set it only for a distribution's mutter that has mutter!5316. For the service: `systemctl --user edit xwlbridge-realvnc.service` (or `xwlbridge.service`), add `[Service]` and `Environment=XWLBRIDGE_RECORDMONITOR=force`, then `xwlbridge-ctl restart`. `xwlbridge-ctl doctor` reads the variable where the service gets it (the running bridge's own environment, else the unit's `Environment=` and `EnvironmentFile=` and the user manager's environment), not from the shell it runs in, and says where it came from. The regression test is `contrib/gnome-shell/tests/run_recordmonitor_guard.sh` (a headless gnome-shell with two virtual monitors, 10 rounds of disabling and enabling the second one).

## Distributions at a glance

| distribution | GNOME (mutter) | engines | Rust in the distro |
|---|---|---|---|
| Ubuntu 24.04 | 46.2 | builtin, xvnc (TigerVNC 1.13.1), xvfb, xwayland | 1.75 (too old) |
| Ubuntu 26.04 | 50.1 | builtin, xvnc, xvfb, xwayland | 1.93 |
| Debian 13 | 48.7 | builtin, xvnc (1.15.0), xvfb, xwayland | 1.85 (too old) |
| Fedora 43 | 49.8 | builtin, xvnc (1.16.2), xvfb, xwayland | 1.98 |
| RHEL 10 and rebuilds (tested: AlmaLinux 10.2) | 49.4 | builtin, xwayland | 1.92 |
| openSUSE Tumbleweed | 50.5 | builtin, xvnc (1.16.1), xvfb, xwayland | 1.98 |
| Arch | 51.0 | builtin, xvnc (1.16.2), xvfb, xwayland | 1.99 |

RHEL 10 packages no Xvnc and no Xvfb. Its complete engine is `xwayland`.

## Build from source

### Build dependencies

Ubuntu 24.04, Ubuntu 26.04, Debian 13:

```sh
sudo apt install build-essential pkg-config libclang-dev libpipewire-0.3-dev libspa-0.2-dev curl ca-certificates git
```

Fedora 43, 44:

```sh
sudo dnf install gcc clang-devel pkgconf-pkg-config pipewire-devel curl git
```

RHEL, AlmaLinux, Rocky 10:

```sh
sudo dnf install dnf-plugins-core epel-release
sudo dnf config-manager --set-enabled crb
sudo dnf install gcc clang-devel pkgconf-pkg-config pipewire-devel curl git
```

On RHEL itself, run `subscription-manager repos --enable codeready-builder-for-rhel-10-$(arch)-rpms` and install EPEL from its release RPM. Only AlmaLinux 10.2 was tested.

openSUSE Tumbleweed:

```sh
sudo zypper install gcc clang-devel pkgconf-pkg-config pipewire-devel curl git
```

Arch:

```sh
sudo pacman -S --needed base-devel clang pipewire curl git
```

Raspberry Pi OS (Debian 13, aarch64, labwc): use Debian's list above and a user-local rustup.

### Rust

Install rustup as your user, with no toolchain yet. `rust-toolchain.toml` (1.96.0) decides which one you get.

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain none
. "$HOME/.cargo/env"
```

### Build, test, install

```sh
git clone https://github.com/kulogix/xwlbridge && cd xwlbridge
rustup toolchain install
cargo build --profile dist --features gnome,xvfb   # the stripped binary the bundle uses
cargo test --release --features gnome,xvfb         # optional; tests that need Xvfb, Xwayland or dbus-daemon are skipped without them
packaging/install.sh
```

`packaging/install.sh` uses `target/dist`, else `target/release`. A `--release` binary keeps its debug info (more
than 200 MB, for profilers). To copy only the binary:

```sh
install -Dm755 target/dist/xwlbridge ~/.local/bin/xwlbridge
```

- `gnome` is the GNOME backend. `xvfb` adds the stock engines (`xvnc`, `xvfb`, `xwayland`).
- The default build, without features, is pure Rust and has only the wlr backend and the `builtin` engine.

On Raspberry Pi OS with labwc, GNOME is not used. Build with the wlr backend:

```sh
cargo build --release --features xvfb
```

The engines there are `builtin` and `xwayland`. With 0.1.0 the build took about 140 s on a Pi 5, and 230 of 230 tests passed there.
`packaging/install.sh` and the services need a binary with the GNOME backend: on labwc, run `xwlbridge` directly
(for example `xwlbridge -backend wlr -engine xwayland -display 20 -nowrap`).

## Runtime packages

Ubuntu, Debian:

```sh
sudo apt install xwayland x11-xkb-utils
sudo apt install tigervnc-standalone-server xvfb   # optional engines
```

Fedora 43, 44:

```sh
sudo dnf install pipewire-libs xorg-x11-server-Xwayland xkbcomp
sudo dnf install tigervnc-server-minimal xorg-x11-server-Xvfb   # optional
```

RHEL, AlmaLinux, Rocky 10 (engines: builtin, xwayland):

```sh
sudo dnf install pipewire-libs xorg-x11-server-Xwayland xkbcomp
```

openSUSE Tumbleweed:

```sh
sudo zypper install libpipewire-0_3-0 xwayland xkbcomp
sudo zypper install xorg-x11-Xvnc xorg-x11-server-Xvfb   # optional
```

On minimal openSUSE images, install `gawk` first.

Arch:

```sh
sudo pacman -S --needed libpipewire xorg-xwayland xorg-xkbcomp
sudo pacman -S --needed tigervnc xorg-server-xvfb   # optional
```

RealVNC's tray icon needs GTK 2 at run time: `libgtk2.0-0t64` (Ubuntu/Debian), `gtk2` (Fedora; EPEL on EL10), `libgtk-2_0-0` (openSUSE). On Arch it is only in the AUR. Without GTK 2 there is no icon, but the status dialog still opens.

## X11 tools on the bridge

| distribution | tools |
|---|---|
| Ubuntu 26.04 | x11vnc, xdotool, ffmpeg, xclip, wl-clipboard, x11-apps (all worked) |
| AlmaLinux 10 (+ EPEL + CRB) | xclip, wl-clipboard, xdpyinfo (EPEL), xprop (AppStream), ffmpeg-free (EPEL, with x11grab, without x264) |

On AlmaLinux 10 there is no x11vnc, no TigerVNC server (Xvnc, x0vncserver), no xdotool, no Xvfb, and no xwininfo or xcalc. On EL10:

- record with ffmpeg-free (`-f x11grab`);
- serve VNC with RealVNC Server;
- build xdotool from its upstream release tarball, or x11vnc from Fedora's source RPM, yourself.

With the service running, run a tool against its display:

```sh
xwlbridge run -- x11vnc ...
xwlbridge run -- xdotool ...
```

`xwlbridge run` finds the running bridge's display and sets the environment for it.

## Firewall

RHEL and AlmaLinux 10: firewalld (zone public) drops the VNC port.

```sh
sudo firewall-cmd --permanent --add-service=vnc-server
sudo firewall-cmd --reload
```

The `vnc-server` service is 5900-5903/tcp. For another port, use `--add-port=5910/tcp`.

Ubuntu has no firewall on by default. With ufw: `sudo ufw allow 5900/tcp`.

Fedora Workstation's zone already allows 1025-65535 tcp/udp.

## Where the engine binaries live

TigerVNC is `/usr/bin/Xtigervnc` on Ubuntu and Debian (`/usr/bin/Xvnc` through alternatives). It is `/usr/bin/Xvnc` on Fedora, openSUSE and Arch.

With RealVNC Server installed, `/usr/bin/Xvnc` is RealVNC's set-uid launcher on Debian and Ubuntu, whichever package is installed first. On RPM distributions, RealVNC's package conflicts with TigerVNC's server. xwlbridge refuses set-uid servers. Use `-xserver PATH` to pick a binary explicitly.

## First run

From a terminal in your GNOME session (`~/.local/bin/xwlbridge` until `~/.local/bin` is on your PATH):

```sh
xwlbridge -backend gnome -engine builtin xdpyinfo | grep -E 'name of display|dimensions'
```

GNOME shows its screen-sharing indicator in the top bar while the desktop is mirrored. It goes away about ten seconds
after the last activity (`-warm`), or 30 s after a client that read the screen went away (`-linger`).

Next: [realvnc-server-6.md](realvnc-server-6.md) for RealVNC Server.

## Uninstall

Bundle or `install.sh` install:

```sh
~/.local/share/xwlbridge/uninstall.sh
```

Add `--keep-config` or `--purge` as described above.

Manual install:

```sh
systemctl --user disable --now xwlbridge-realvnc.service xwlbridge.service
rm -f ~/.local/bin/xwlbridge ~/.local/bin/xwlbridge-ctl ~/.config/systemd/user/xwlbridge-realvnc.service ~/.config/systemd/user/xwlbridge.service
systemctl --user daemon-reload
```
