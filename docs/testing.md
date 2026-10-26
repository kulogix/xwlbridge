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

## Container checks against a headless GNOME Shell

`contrib/gnome-shell/tests/` holds scripts that run in a scratch headless gnome-shell (a container or VM, never
inside your own desktop session). Besides the window extension's (see [extension.md](./extension.md#tested)):

- `run_cursor_hidpi.sh BRIDGE [xvnc|xvfb|xwayland]`: X cursors of shown windows at desktop scales 1, 2 and 1.25
  against GNOME's own Xwayland in the same session. The same X window with the same cursor (ARGB images with even
  and odd sizes and hotspots, Adwaita's `xterm` and `hand2` at `XCURSOR_SIZE` 24 x S) is hovered on each display, and
  mutter's cursor sprite (texture, hotspot and scale, from its cursor tracker) must be drawn identically: the same
  scale and the same pixels at the same place; texture and hotspot must be identical too wherever the image needs no
  padding. A scale change under a hovered window must rescale the bridge's cursor (33 checks).
- `run_xsaver.sh BRIDGE xvfb|xvnc|xwayland [SECONDS]`: a stock engine's X screen saver against GNOME's own
  Xwayland in the same session. The core settings (`xset q`: timeout 0, cycle 0) must equal Xwayland's; with no
  X input for SECONDS (default 660, past the stock servers' 600 s) the saver must never turn On and no
  ScreenSaverNotify arrive; a client's `xset s 3 3` must still turn it On (with its ScreenSaverNotify), and
  `xset s default` must restore 0/0 (13 checks).
