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
- `run_titles.sh BRIDGE [xvnc|xvfb|xwayland]`: titles of shown windows. X clients set `_NET_WM_NAME`/`WM_NAME` byte
  for byte (a 4096-byte Latin-1 WM_NAME, a `_NET_WM_NAME` over 4096 bytes, titles mutter cuts to 512 characters
  and titles it keeps whole, NULs, invalid UTF-8, a wrong type, an empty one, live changes), on the bridge and on
  the shell's own Xwayland. Each shown window's title must be GNOME's own, as far as one Wayland request carries it
  (4083 bytes), and every shown window must stay shown (78 checks). `SHELL_EXTERNAL=1` runs it against a
  gnome-shell of another GNOME version in another container (no own Xwayland there, so no R comparison).
- `run_reverse_keymap.sh BRIDGE [xvnc|xvfb|xwayland] [de|fr]`: non-US layouts in shown windows against GNOME's own
  Xwayland in the same session. A person's keys (a RemoteDesktop session of the test's own, so mutter's keymap
  applies) go to `xev` and to a GTK 3 entry on Xwayland and then on the bridge's display: every KeyPress (state,
  keycode, keysym, composed text) and the entry's text must equal Xwayland's, for the y/z or a/q swap, AltGr,
  umlauts and accented letters, and dead keys. The reverse keyboards must hold the desktop's keymap and the core
  keyboard the active layout alone; the same keymap sent again is not loaded again, and a change of input source
  reaches a running `xev` and GTK entry (20 checks).
- `run_close_cycles.sh BRIDGE [xvfb|xvnc|xwayland] [windows|screen]`: shown windows that go away, `CYCLES`
  (default 20) times each way: the client exits (xeyes), the client destroys the window and stays connected, the
  window is unmapped and mapped again while it lives (it must be drawn again), and the client destroys it while
  drawing into it. Every window must be shown and go away, and the `-verbose` bridge log must hold no
  `X error ... Damage` line (the X server frees a closed window's Damage with it; the bridge's own DamageDestroy and
  DamageSubtract for it are expected to fail and are discarded). `screen` runs it under `-showscreen`.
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
