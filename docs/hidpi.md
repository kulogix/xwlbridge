# HiDPI and mixed DPI (`-showwindows`)

xwlbridge follows Xwayland's native-scaling model for the windows
`-showwindows` puts on the desktop. It is on by default when the desktop has a
scaled monitor; `-nohidpi` (or `hidpi=off` / `XWLBRIDGE_HIDPI=off`) restores
the 0.1.2/0.2.0 behaviour, in which one X pixel is one GNOME logical pixel.
`-showscreen` has no HiDPI scaling, and `extension=off` turns it off too: the
shown windows learn the scale from the [window extension](extension.md).

Where the extension is not turned off but GNOME does not run it (a GNOME version
other than 49 and 50, before the first login after the install, or turned off in
the Extensions app), a scaled desktop gets only half of this: the X screen has
the scaled size, but the apps are told scale 1 and their windows are shown at one
logical pixel per X pixel, as with HiDPI off. `-nohidpi` then gives the X screen
the desktop's logical size again.

## The model

- **S** is the largest monitor scale on the desktop, rounded up: 1 for an
  unscaled desktop, 2 for 2x, 2 for 1.25x or 1.5x, 3 for 3x.
- The X screen, the RandR monitors and the X windows are **logical x S**:
  a 640x400 logical desktop at 2x is a 1280x800 X screen; a window GNOME puts
  at 100,50 with a logical size of 300x200 is an X window at 200,100 with a
  size of 600x400.
- Each shown surface commits a **buffer that is its logical destination times
  S**, padded on the right and bottom with transparent pixels to a multiple of
  S when the window's X size is not one; `wp_viewport.set_destination` is the
  padded size / S (the integer cover of the content), so the compositor scales
  it to the monitor 1:1 (`wp_fractional_scale_v1` is created where the
  compositor offers it). An odd X size is therefore not stretched by one
  physical pixel and blurred under mutter's linear sampling; an unframed
  depth-24 window that needs padding becomes ARGB8888 with an opaque region
  over the real content. The header and shadow subsurfaces follow the same
  rule (their buffers are X pixels at S and their destinations the logical
  size; the shadow's ring is painted at S, not stretched from 1x). At a
  fractional scale the header is one logical pixel taller than its band,
  overlapping the content's top row so the wallpaper cannot show through the
  seam where the two edges meet between physical pixels. On a
  monitor whose scale is S the result is pixel-exact; on a lower-scale monitor
  of a mixed desktop it is downscaled and slightly soft, exactly as Xwayland
  shows an X client there.
- Input is converted the other way in one place: a compositor surface-local
  position is logical, so the reverse pointer moves to `origin + local x S` in
  X pixels; touch and tablet events take the same path.
- The **X cursor** over shown windows is committed at buffer scale S with its
  hotspot at `round(hotspot / S)` logical pixels, which is how mutter draws an
  X cursor of GNOME's own Xwayland: an app's 48 px cursor at 2x (it loads
  `Xcursor.size` 48) is 24 logical pixels, the size of GNOME's own cursor, and
  the desktop's sprite (texture, hotspot and scale, as ScreenCast's cursor
  metadata reports them) is Xwayland's. The one difference: an image whose
  width or height S does not divide (none of a theme's cursors, which are
  24 x S) is padded with transparent pixels on the right and bottom, so the
  same pixels are drawn at the same place but the sprite is up to S - 1 pixels
  larger. When S changes, the current cursor is committed again at the new
  scale.
- When S changes, the screen is reconfigured: the engine is resized, RandR
  monitors and their millimetre sizes are re-expressed, every shown surface
  goes to the new S at once and the extension resyncs every window's
  position (see [A live change of scale](#a-live-change-of-scale)); the
  window sync stays on, or comes back on once the X screen holds the new
  layout.

## What apps learn

- RandR monitor geometries are in X pixels; their millimetre sizes are the
  logical size at 96 dpi, so `xrandr`/`Xft` compute a DPI of `96*S`.
- The bridge owns `_XSETTINGS_S0` on the engine display **only when no other
  XSETTINGS manager runs there**, announces itself with the spec's `MANAGER`
  ClientMessage (and again on every change), and mirrors the same 53-key table
  `gsd-xsettings` publishes on GNOME's own Xwayland. It is derived the same
  way from GNOME's settings: `Net/ThemeName`, `Net/IconThemeName`, the cursor
  theme and size, `Gtk/FontName`, `Xft/Antialias`, `Xft/Hinting`,
  `Xft/HintStyle`, `Xft/RGBA`, `Xft/DPI`, `Gdk/WindowScalingFactor`,
  `Gdk/UnscaledDPI`, the decoration layout and titlebar actions, the double
  click/drag thresholds, cursor blink, sound theme and event sounds, recent
  files, accessibility keys and the fixed GTK keys (palette, toolbar style,
  module list, session bus id, ...).
- The values are read from the settings portal
  (`org.freedesktop.portal.Settings`, live `SettingChanged`) and, when that is
  not available, from GSettings through `gsettings`/`dconf` (a 1.5 s dconf
  poll, since `gsettings monitor` block-buffers on a pipe). No window waits
  longer than half a second for the portal, which can take minutes to answer
  after a login: the apps and the title bars get GSettings' values meanwhile,
  and the portal's when it answers. S does not come from either. A change
  bumps the XSETTINGS serial (each key carries the serial at which it last
  changed) and is republished at once. The key set is the same at 1x and 2x;
  only the S-derived DPI/cursor-size values differ.
- `Xft.dpi`, `Xft.antialias`, `Xft.hinting`, `Xft.hintstyle`, `Xft.rgba`,
  `Xcursor.size`, `Xcursor.theme` and `*customization` (unless the
  distribution's `00-xrdb` session script ran, which sets it) in the root's
  `RESOURCE_MANAGER` are kept in step with that table (other resource lines are
  preserved), exactly like gsd-xsettings' Xwayland root. The bridge writes them
  again after each session script, so they win over the same names in your
  `~/.Xresources`. A value you set later with `xrdb -merge` stays until one of
  them changes. Both are as on GNOME's own Xwayland. Qt and Xft toolkits
  read them; Java reads `gnome.Xft/DPI`/`gnome.Gdk/WindowScalingFactor` from
  XSETTINGS.

GNOME 50's gsd-xsettings does not publish `Gtk/PrimaryButtonWarpsSlider`,
and `color-scheme = prefer-dark` changes no XSETTINGS key on GNOME's own
Xwayland either (`Gtk/ColorScheme` stays empty there); the mirror keeps the
same values, and GTK apps get dark mode from the settings portal.

The bridge is also the engine display's compositing manager: it redirects and
composites every toplevel already, so it owns `_NET_WM_CM_S0` and advertises
`_GTK_FRAME_EXTENTS` in `_NET_SUPPORTED`. GTK then uses an RGBA visual and
keeps its client-side shadow margins, so an X window has the same size on both
displays (without this a CSD window was 50 px smaller in each direction than
on Xwayland, and a GTK app that sizes itself from its content drew a smaller
window).

Toolkits that read these settings scale their UI. Measured at 2x on GNOME 50:

- GTK 3/4 and Qt 6 apply S: a 300x200 logical window becomes a 600x400 X
  window, and with the viewporter destination at 300x200 it is pixel-exact on
  the 2x monitor.
- Qt 5 does not scale window geometry by default (it reports
  `devicePixelRatio=1` and a 300x200 X window on a 2x monitor); that is exactly
  what it does on GNOME's own Xwayland at the same scale. Qt 5 needs
  `QT_AUTO_SCREEN_SCALE_FACTOR=1`/`QT_SCALE_FACTOR` if the app wants its
  geometry scaled.
- Java's AWT/Swing also stays at its own 96-dpi default (`screen_resolution=96`,
  `sun.java2d.uiScale=null`, a 300x200 X window), again the same as on GNOME's
  Xwayland; `-Dsun.java2d.uiScale` is the app-level switch.
- xterm reads `Xft.dpi`: its 11-point font is 14.67 px at 1x and 29.33 px at
  2x.
- Wine keeps its own DPI (its registry, or what it derives from the X server's
  reported DPI). A fresh Wine prefix has **no** `LogPixels` value on either
  display at 1x or 2x; at 1x both displays give a 1132x821 Notepad, while at
  2x Wine's own choice varied between runs on both displays (it does not read
  `Xft.dpi`). This is Wine's DPI model, not a setting the bridge controls;
  a user who wants a fixed DPI can set `LogPixels` in their own Wine prefix.

Electron/Chromium follow GTK's XSETTINGS. Toolkits that ignore both XSETTINGS
and Xft.dpi keep rendering at 96 dpi.

## Mixed DPI

One X screen has one S. On a 1x + 2x desktop S is 2, so the 1x monitor's X
windows are rendered at 2x and downscaled to 1x (slightly soft), while the 2x
monitor is native. This is the same trade-off Xwayland makes; a window moved
between the monitors keeps its X pixels and is resampled by the compositor.

## A live change of scale

When the desktop's scale changes while windows are shown (100 % to 200 % and
back, or to 125 %, which is S = 2 as well):

- **No X window is resized, except a fullscreen, maximised or tiled one**, which
  GNOME fits to its monitor's new size. An X window's size is its client's: the
  X server keeps it, as in Xwayland's model, and the bridge does not change it
  either. Its surface is committed again at once, in the frame the desktop
  paints next (that of a window that is completely covered: when the window can
  be seen again): the same X-pixel buffer with the viewport destination and the
  window geometry at X / S, and for a window the bridge frames, the header,
  margins and shadow at the new S, and its size limits (the X hints / S; an
  override-redirect window's are its own size / S). A fullscreen window's are
  those of the window with its title bar, which GNOME applies when it leaves
  fullscreen. The shadow
  a client draws in its own window (`_GTK_FRAME_EXTENTS`) is X pixels as the
  window is, so the geometry leaves it out at the new S too: 452x398 with a
  shadow of 26, 26, 23 and 29 is 400x346 at 1x and 200x172 at 2x. That is the
  surface the bridge gives the same X window when it starts at that scale.
  Pointer, touch and tablet input map through the new S from then on.
- **Toolkits that follow the settings rescale themselves.** XSETTINGS and
  `Xft.dpi` change in the same step, so GTK 3 resizes its window to its size
  at the new scale (a 300x200 window is 600x400 X pixels at 2x, shown at
  300x200 logical, exactly as a GTK window opened at 2x). One with its own
  title bar also writes its shadow at the new scale. The bridge takes the
  first of the two requests as the answer to the scale: the visible window is
  the one from before the change again, in its place, and the X window has the
  size GTK gave it (904x796 for the one above), not that size with the
  difference of the shadows. A client that writes the same shadow again, as
  GTK does with every layout, changes nothing at any S. New size limits go to
  the desktop with the commit of the size they belong to, in whatever order the
  client's requests come: committed with the old size, a new minimum above it
  made mutter resize the window, and that undid GTK's size. Until the new size
  is there the desktop keeps the limits it has, for at most 100 ms: a client
  that never resizes then has its new limits all the same. Toolkits that do
  not follow them live keep their X size and are shown at 1 / S: an xterm with
  its bitmap font, a plain Xlib window and a Qt 5 window are half as large at
  2x as at 1x, as when they are opened at 2x. Qt 6 takes the new device pixel
  ratio but keeps its window size, so it is the exception: after 1 -> 2 it
  lays its 2x content out in its 1x X size and is shown at half the logical
  size of a Qt 6 window opened at 2x (150x100 against 300x200, without the
  frame), cramped until it is resized; after a start at 2x, a change to 1x
  shows it at twice that size (600x400). GNOME's own Xwayland resizes it to
  keep its logical size: 600x400 X pixels shown at 300x200 after 1 -> 2, the
  size a Qt 6 window opened at 2x has there (and 0.3.0 ended 1 -> 2 at
  600x400 too). The bridge does not, because
  mutter keeps the logical size of every X window it frames, and for the
  other toolkits that is no size a new window has (the table below).
- **A fullscreen window has the wrong size until it leaves fullscreen.** GNOME
  gives it the monitor's new logical size before the bridge knows the new S, so
  the X window gets that size at the old S. On a 1920x1200 monitor it is
  960x600 X pixels after 1 -> 2, shown at 480x300 logical, a quarter of the
  monitor; after 2 -> 1 it is twice as wide and as high as the monitor. When
  it leaves fullscreen GNOME gives it back the logical size it had before, so
  its X window is then twice as large as before in each direction after 1 -> 2,
  and half as large after 2 -> 1, unless the client's size limits forbid it.
  Leaving fullscreen and entering it again gives it the monitor's size. A
  maximised or tiled window can get a wrong size in the same way: 960x568 X
  pixels in place of 1920x1136 for a maximised one on that monitor after
  1 -> 2, and 3840x2336 in place of 1920x1168 after 2 -> 1.
- **Positions follow at the new S.** The desktop keeps each window's place in
  its monitor, and the X window goes there in the new X space. The window
  extension sends `MonitorsChanged` before the reports of the windows the
  change moved; the bridge takes a report sent after it only once `GetMonitors`
  has told the new S (0.3.0 applied them at the old S, and at 2 -> 1 an X
  window landed outside the X screen until the next change).
- **An override-redirect window loses its place.** One that is shown as a
  window of its own (a splash screen, an OSD) is moved by the desktop like any
  other window, while its X window stays where its client put it. On GNOME's
  own Xwayland both stay together, at the X position / S. Here they are apart
  after the change, and the pointer over the window can reach another X window.
- **A GTK 3 menu can be partly black.** GTK 3 paints a menu that was open once
  at 100 % only in its upper left quarter after a change to 200 %, on GNOME's
  own Xwayland too. The rest is transparent there and black here. A menu first
  opened at 200 % is right, and so are all of them back at 100 % (seen with
  Geany).
- Until GNOME has the new surface, what it says about the old one is read in
  the old terms: positions on the surface map through the previous S, and a
  configure with a window geometry the bridge committed (the one at the new S
  or the one before it) is GNOME's echo of the window's size and resizes
  nothing (one `wl_display.sync` after each commit of a new S or geometry
  tells when GNOME has it; `src/xvfb/reverse/livescale.rs`). Taken as a
  request, the echo of the old geometry resized the X window by the scale
  change, and an echo from before GTK's own resize undid that resize.
- Configures are read as mutter makes them, at any S: one that copies the
  configure before it (a state change while that one is not acked: mutter
  copies its size) asks for nothing new; one with a geometry committed after
  GNOME's last request was answered echoes the window's own size; another
  size, or one from before GNOME's last request (a restore right after a
  maximise), is a size GNOME asks for, and only that resizes the X window. The
  bridge acks a configure with the commit that has the X window's answer to
  it (`src/xvfb/reverse/configack.rs`), so GNOME never takes the size from
  before a resize as the answer to it.
- The window sync stays on through the change (a full resync); at 125 % the
  X screen grows first (3072x1920 for a 1920x1200 monitor), and the sync comes
  back on as soon as it holds the new layout. Meanwhile a window that grew
  past the old X screen's edge (GTK rescales itself at once) is fitted into
  it, as at any layout change, and goes where the desktop has it when the sync
  is back on (about half a second).

Measured on GNOME 50.1 (headless, `contrib/gnome-shell/tests/run_live_scale.sh`,
xvnc, xvfb and xwayland engines), 1 -> 2 -> 1 -> 1.25 -> 1, against windows
opened at each scale and GNOME's own Xwayland in the same session:

X size, and the logical size it is shown at, both without the frame that the
bridge or GNOME draws around the window:

| window | X size at 1x | after 1 -> 2 (bridge) | opened at 2x (bridge) | GNOME's Xwayland after 1 -> 2 | opened at 2x on GNOME's Xwayland |
|---|---|---|---|---|---|
| plain Xlib, undecorated | 400x300 | 400x300, 200x150 | 400x300, 200x150 | 400x300, 200x150 | 400x300, 200x150 |
| xterm (bitmap font) | 244x134 | 244x134, 122x67 | 244x134, 122x67 | 484x256, old picture at 122x67 | 244x130, 122x65 |
| GTK 3 | 300x200 | 600x400, 300x200 | 600x400, 300x200 | 1200x762, 600x381 | 600x400, 300x200 |
| GTK 3, client-side decorations, with the shadow it draws | 352x299 | 704x598, 352x299 | 704x598, 352x299 | 1460x1240, 730x620 | 704x598, 352x299 |
| Qt 6 | 300x200 | 300x200 (device pixel ratio 2), 150x100 | 600x400, 300x200 | 600x400, 300x200 | 600x400, 300x200 |
| Qt 5 | 300x200 | 300x200, 150x100 | 300x200, 150x100 | 600x400, 300x200 | 300x200, 150x100 |

(GNOME's Xwayland's Qt 6 and Qt 5 windows are 600x438 in some runs.)

Every bridge surface was at the new S within one frame of GNOME's Xwayland
surfaces (in the first or second frame the shell painted after its monitors
changed), each X window moved once, straight to its place at the new S (one
whose client draws its own shadow and follows the scale once more, by the
difference of its shadows, around the same visible window), the
desktop's pointer on each window landed in its X window where it maps to,
and back at 1x every window was its 1x self again. GNOME's own Xwayland is not consistent
here: mutter 50.1 resizes an X window it frames, and a GTK one, to keep its
logical size (xterm's surface keeps its old buffer at 1 / S until xterm draws
again, in every run), and GTK 3 then scales itself on top (four times its X
size at 2x, and its size drifts with each round trip), while a plain X window
keeps its X size. Only for Qt 6 is the kept logical size also the size of a
window opened at 2x there. After a start at 2x and a change to 1x, mutter
shrinks the X windows it frames: Qt 5 is 150x61 and xterm 118x56 there (opened
at 1x: 300x200 and 244x134), and Qt 6 is 300x161 (opened at 1x: 300x200, both
shown at 328x268 with GNOME's frame). The bridge follows the model instead: what the window shows
when the bridge starts at that scale, which for Qt 6 is not GNOME's Xwayland's
result.

## Measured in a virtual machine at 2x (2026-10-24)

Two monitors, 1920x1200 at 2x and 1280x800 at 1x, GNOME 50.1;
a 300x200 window requested by the toolkit (its own `get_scale_factor`/`dpr`
and `xwininfo`; a parallel run on GNOME's Xwayland `:0` at the same scale is
the control):

| toolkit | bridge `:20`, 2x | Xwayland `:0`, 2x |
|---|---|---|
| GTK 3 | scale 2, allocation 300x200, X 600x400 | scale 2, allocation 300x200, X 600x400 |
| GTK 4 | scale 2, allocation 300x200, X 600x400 | scale 2, allocation 300x200, X 600x400 |
| Qt 6 | dpr 2, X 600x400 | dpr 2, X 600x400 |
| Qt 5 | dpr 1, logical DPI 192, X 300x200 | dpr 1, logical DPI 192, X 300x200 |
| Java | `screen_resolution=96`, `uiScale=null`, X 300x200 | `screen_resolution=96`, `uiScale=null`, X 300x200 |
| xterm | Xft font 29.33 px at 2x (14.67 at 1x) | — |
| Wine | 1132x821 at 1x; at 2x its own DPI (no `LogPixels` on either display) | 1132x821 at 1x; at 2x its own DPI, not XSETTINGS |

A real GTK app (`gnome-calculator`) has exactly the Xwayland size:
410x666 at 1x and 820x1332 at 2x on both displays, including its 25/50 px CSD
shadow extents. The first frame log of a 30x8 xterm at 2x was
`buffer 546x286 X pixels, viewport destination 273x143 logical, S = 2` (with
the frame that 0.3.0 drew): the buffer is exactly S times the logical size, so
the 2x monitor shows it 1:1.

### Settings and pixels against GNOME's own Xwayland (2026-10-24)

On the same machine, at 1x and 2x, the engine display's XSETTINGS is
key-for-key equal to GNOME Xwayland's: 53 keys, no missing, no extra, no
different values; `RESOURCE_MANAGER` is line-for-line equal. A live change of
theme, font, cursor size, decoration layout, double-click time and
antialiasing updated both displays to the same table (serial 2) and restoring
updated both again (serial 3). With the portal stopped, the GSettings fallback
produced the same table and followed a live theme change. Screenshots of
`gnome-calculator`, a GTK 3 app, a GTK 4 app and a Qt 6 app, cropped inside the
client area, were 100% pixel-identical between `:0` and `:20` at 1x and 2x.

An `xdg_toplevel.configure` size is in **logical** pixels. The bridge converts
it to X pixels once, so the X window stays S times the logical size.

## Opting out

```sh
xwlbridge -showwindows -nohidpi ...          # this run
xwlbridge-ctl config set hidpi off            # settings file (then restart)
xwlbridge-ctl config set hidpi on             # back on
XWLBRIDGE_HIDPI=off xwlbridge ...             # environment
```

With HiDPI off, X pixels are GNOME logical pixels again, and a scaled desktop
keeps the geometry sync off: window positions and sizes, the stacking order and
the work area keep the 0.2.0 behaviour. Window state (keep-above, attention,
activation) still follows the desktop. The log says which monitor is scaled.

## Troubleshooting

- `xwlbridge-ctl doctor` reports the extension's state; the sync needs the
  `xwlbridge-windows` extension.
- The log line `HiDPI: X space = logical x N; X screen WxH` shows S and the X
  screen; `first frame ... (buffer WxH X pixels, viewport destination LxH
  logical, S = N)` shows a shown window's two sizes.
- If no `_XSETTINGS_S0` appears in `xprop -root`, another XSETTINGS manager
  owns it; the bridge leaves it alone. `Xft.dpi` still comes from
  `RESOURCE_MANAGER`.
