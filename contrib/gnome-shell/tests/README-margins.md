# V5m pointer zones: measured tables

Facts measured on a headless gnome-shell 50.1 (mutter 50.1, 1280x720, scale 1) with real pointer input
(`ct_input.py`: RemoteDesktop `ConnectToEIS` + libei; keys through `NotifyKeyboardKeysym`), by
`run_margins.sh BRIDGE xvnc --full` (driver: `margins.py`; these tables: `margins_tables.py OUT`).
`run_margins.sh` without `--full` re-runs a subset of the same points as the regression check: it fails at
every point where B does not do what R does.

- **R**: an X window (`ct_clients.py x11`, 320x220, no cursor of its own) on GNOME's own Xwayland, framed by
  mutter (mutter-x11-frames: a GTK 4 window with a header bar). Its frame rect (`get_frame_rect`, the
  visible frame) is 320x259: **its header is 39 px**; its `_NET_FRAME_EXTENTS` are 0,0,39,0; its buffer rect
  adds GTK's invisible borders, 14 left, 12 top, 14 right, 17 bottom.
- **B**: the same X client shown by the bridge (`-showwindows -engine xvnc`); frame 320x257 since v_ssdheader (its
  header is 37, the GNOME session's frame; the tables below were measured with its earlier 46 px header: the zones
  are relative to the frame's edges and did not move, the header's interior rows did).
- **GTK 4**: a native GTK 4 window beside them (header bar, and in `--full` the default `plain` title bar).

Every window is measured alone over the empty desktop. A point is relative to the window's frame rect: `L+d`
is d px outside its left edge (`L+0` its leftmost column, `L-3` 3 px inside), at the edge's middle; `c` rows
are at the pixel's centre (+0.5), `i` rows at its top-left corner (an exact integer). Each point is one
press-drag, 40 px outward and 30 px along the edge, after a move away and at least 1 s after the previous
press. A cell is what happened: the resize edge (`W`, `NE`, ...: the frame edges that moved), `move`, `max`
(maximised), `client` (the X client got the press; GTK 4: `app`, its own press), `dead` (the window took the
pointer there and nothing happened: R's frame swallows the press), `through` (the press went past the window,
to the desktop).

## R's zones, in short

R's frame is GTK 4's rule on whole pixels (GTK gets the pointer's pixel): outside the visible frame on all
four sides up to 12 px (its input region is the frame grown by 12), `x < 0` on the left and top but
`x > width` on the right and bottom, so the first column right of the frame and the first row below it take
the press and do nothing; diagonal within 24 px of the top and left edges (`< 24`) and 23 of the right and
bottom ones (`> width - 24`); and inside the frame only in the rounding of the header's top corners (radius 8:
a pixel whose top-left corner is outside the circle). The header's top and bottom 4 rows and its left 4
columns do nothing (no move, no double click); the rest of the header moves the window at the press, and a
double click there maximises. A window that cannot be resized has no zones (its margins do nothing); tiled,
only the edge that is not against the screen resizes, and not near the corners. The bridge follows all of it
(`src/xvfb/decor.rs` `FrameGeom::hit`).

## The tables (the final `--full` run, 2026-11-02, the fixed bridge: `tests/out/v5m/full-new3` in the project workspace; 697 checks, 0 failed)

HB points are rows above the header's bottom row of the measured window (R 39, B 37; for GTK 4 the same rows as R's). A point where only GTK 4 differs from R is a note of the run, not a failure.

### f. Mid-edge, pixel centres (d px outside; 0 = the frame's outermost pixel, < 0 inside)

left:

| d | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| -6 | client | client | app | app |
| -3 | client | client | app | app |
| -1 | client | client | app | app |
| +0 | client | client | app | app |
| +1 | W | W | W | W |
| +2 | W | W | W | W |
| +3 | W | W | W | W |
| +4 | W | W | W | W |
| +5 | W | W | W | W |
| +6 | W | W | W | W |
| +7 | W | W | W | W |
| +8 | W | W | W | W |
| +9 | W | W | W | W |
| +10 | W | W | W | W |
| +11 | W | W | W | W |
| +12 | W | W | W | W |
| +13 | through | through | through | through |
| +14 | through | through | through | through |
| +15 | through | through | through | through |
| +16 | through | through | through | through |
| +17 | through | through | through | through |
| +18 | through | through | through | through |
| +19 | through | through | through | through |
| +20 | through | through | through | through |

right:

| d | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| -6 | client | client | app | app |
| -3 | client | client | app | app |
| -1 | client | client | app | app |
| +0 | client | client | app | app |
| +1 | dead | dead | E | E |
| +2 | E | E | E | E |
| +3 | E | E | E | E |
| +4 | E | E | E | E |
| +5 | E | E | E | E |
| +6 | E | E | E | E |
| +7 | E | E | E | E |
| +8 | E | E | E | E |
| +9 | E | E | E | E |
| +10 | E | E | E | E |
| +11 | E | E | E | E |
| +12 | E | E | E | E |
| +13 | through | through | through | through |
| +14 | through | through | through | through |
| +15 | through | through | through | through |
| +16 | through | through | through | through |
| +17 | through | through | through | through |
| +18 | through | through | through | through |
| +19 | through | through | through | through |
| +20 | through | through | through | through |

top:

| d | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| -6 | move | move | move | move |
| -5 | move | move | move | move |
| -4 | move | move | move | move |
| -3 | dead | dead | move | app |
| -2 | dead | dead | move | app |
| -1 | dead | dead | move | app |
| +0 | dead | dead | move | app |
| +1 | N | N | N | N |
| +2 | N | N | N | N |
| +3 | N | N | N | N |
| +4 | N | N | N | N |
| +5 | N | N | N | N |
| +6 | N | N | N | N |
| +7 | N | N | N | N |
| +8 | N | N | N | N |
| +9 | N | N | N | N |
| +10 | N | N | N | N |
| +11 | N | N | N | N |
| +12 | N | N | N | N |
| +13 | through | through | through | through |
| +14 | through | through | through | through |
| +15 | through | through | through | through |
| +16 | through | through | through | through |
| +17 | through | through | through | through |
| +18 | through | through | through | through |
| +19 | through | through | through | through |
| +20 | through | through | through | through |

bottom:

| d | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| -6 | client | client | app | app |
| -3 | client | client | app | app |
| -1 | client | client | app | app |
| +0 | client | client | app | app |
| +1 | dead | dead | S | S |
| +2 | S | S | S | S |
| +3 | S | S | S | S |
| +4 | S | S | S | S |
| +5 | S | S | S | S |
| +6 | S | S | S | S |
| +7 | S | S | S | S |
| +8 | S | S | S | S |
| +9 | S | S | S | S |
| +10 | S | S | S | S |
| +11 | S | S | S | S |
| +12 | S | S | S | S |
| +13 | through | through | through | through |
| +14 | through | through | through | through |
| +15 | through | through | through | through |
| +16 | through | through | through | through |
| +17 | through | through | through | through |
| +18 | through | through | through | through |
| +19 | through | through | through | through |
| +20 | through | through | through | through |

### f. Mid-edge, exact integer positions (a pixel's top-left corner)

| point | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| L-1i | client | client | app | app |
| L+0i | client | client | app | app |
| L+1i | W | W | W | W |
| L+12i | W | W | W | W |
| L+13i | through | through | through | through |
| R-1i | client | client | app | app |
| R+0i | client | client | app | app |
| R+1i | dead | dead | app | app |
| R+12i | E | E | E | E |
| R+13i | through | through | through | through |
| T-1i | dead | dead | move | app |
| T+0i | dead | dead | move | app |
| T+1i | N | N | N | N |
| T+12i | N | N | N | N |
| T+13i | through | through | through | through |
| B-1i | client | client | app | app |
| B+0i | client | client | app | app |
| B+1i | dead | dead | app | app |
| B+12i | S | S | S | S |
| B+13i | through | through | through | through |

### f. Along each edge near its corners, 3 px outside, k px from the corner

| point | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| NW.T+3@0c | NW | NW | NW | NW |
| NW.T+3@4c | NW | NW | NW | NW |
| NW.T+3@8c | NW | NW | NW | NW |
| NW.T+3@12c | NW | NW | NW | NW |
| NW.T+3@16c | NW | NW | NW | NW |
| NW.T+3@20c | NW | NW | NW | NW |
| NW.T+3@24c | N | N | N | N |
| NW.T+3@28c | N | N | N | N |
| NW.T+3@32c | N | N | N | N |
| NW.L+3@0c | NW | NW | NW | NW |
| NW.L+3@4c | NW | NW | NW | NW |
| NW.L+3@8c | NW | NW | NW | NW |
| NW.L+3@12c | NW | NW | NW | NW |
| NW.L+3@16c | NW | NW | NW | NW |
| NW.L+3@20c | NW | NW | NW | NW |
| NW.L+3@24c | W | W | W | W |
| NW.L+3@28c | W | W | W | W |
| NW.L+3@32c | W | W | W | W |
| SE.B+3@0c | SE | SE | SE | SE |
| SE.B+3@4c | SE | SE | SE | SE |
| SE.B+3@8c | SE | SE | SE | SE |
| SE.B+3@12c | SE | SE | SE | SE |
| SE.B+3@16c | SE | SE | SE | SE |
| SE.B+3@20c | SE | SE | SE | SE |
| SE.B+3@24c | S | S | S | S |
| SE.B+3@28c | S | S | S | S |
| SE.B+3@32c | S | S | S | S |
| SE.R+3@0c | SE | SE | SE | SE |
| SE.R+3@4c | SE | SE | SE | SE |
| SE.R+3@8c | SE | SE | SE | SE |
| SE.R+3@12c | SE | SE | SE | SE |
| SE.R+3@16c | SE | SE | SE | SE |
| SE.R+3@20c | SE | SE | SE | SE |
| SE.R+3@24c | E | E | E | E |
| SE.R+3@28c | E | E | E | E |
| SE.R+3@32c | E | E | E | E |
| NE.T+3@0c | NE | NE | NE | NE |
| NE.T+3@16c | NE | NE | NE | NE |
| NE.T+3@28c | N | N | N | N |
| NE.R+3@0c | NE | NE | NE | NE |
| NE.R+3@16c | NE | NE | NE | NE |
| NE.R+3@28c | E | E | E | E |
| SW.B+3@0c | SW | SW | SW | SW |
| SW.B+3@16c | SW | SW | SW | SW |
| SW.B+3@28c | S | S | S | S |
| SW.L+3@0c | SW | SW | SW | SW |
| SW.L+3@16c | SW | SW | SW | SW |
| SW.L+3@28c | W | W | W | W |

### f. On the diagonal, d px outside both edges

| point | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| NW.D+1c | NW | NW | NW | NW |
| NW.D+3c | NW | NW | NW | NW |
| NW.D+6c | NW | NW | NW | NW |
| NW.D+10c | NW | NW | NW | NW |
| NW.D+1i | NW | NW | NW | NW |
| SE.D+1c | dead | dead | SE | SE |
| SE.D+3c | SE | SE | SE | SE |
| SE.D+6c | SE | SE | SE | SE |
| SE.D+10c | SE | SE | SE | SE |
| SE.D+1i | dead | dead | app | app |
| NE.D+3c | NE | NE | NE | NE |
| SW.D+3c | SW | SW | SW | SW |

### f. In the header (HL/HR: k px in from its left/right edge at row 20; HB: k rows above its bottom row) and the centre

| point | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| HL+0c | dead | dead | app | app |
| HL+1c | dead | dead | app | app |
| HL+2c | dead | dead | app | app |
| HL+3c | dead | dead | app | app |
| HL+4c | move | move | app | move |
| HL+5c | move | move | app | move |
| HL+6c | move | move | move | move |
| HR+0c | move | move | move | move |
| HR+1c | move | move | move | move |
| HR+2c | move | move | move | move |
| HR+3c | move | move | move | move |
| HR+4c | move | move | move | move |
| HR+5c | move | move | move | move |
| HR+6c | move | move | move | move |
| HB+160,+0c | dead | dead | move | app |
| HB+160,+1c | dead | dead | move | app |
| HB+160,+2c | dead | dead | move | app |
| HB+160,+3c | dead | dead | move | app |
| HB+160,+4c | move | move | move | app |
| HB+160,+5c | move | move | move | move |
| HB+160,+6c | move | move | move | move |
| Cc | client | client | app | app |

### f. The header's top corners, pixel by pixel (rows down, columns across; the frame's own pixels)

R (GNOME's Xwayland), top left:

| row | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | NW | NW | NW | NW | NW | NW | NW | NW | dead |
| 1 | NW | NW | NW | NW | NW | dead | dead | dead | dead |
| 2 | NW | NW | NW | dead | dead | dead | dead | dead | dead |
| 3 | NW | NW | dead | dead | dead | dead | dead | dead | dead |
| 4 | NW | NW | dead | dead | move | move | move | move | move |
| 5 | NW | dead | dead | dead | move | move | move | move | move |
| 6 | NW | dead | dead | dead | move | move | move |  |  |
| 7 | NW | dead | dead | dead | move | move | move |  |  |
| 8 | dead | dead | dead | dead | move | move | move |  |  |

R (GNOME's Xwayland), top right:

| row | 311 | 312 | 313 | 314 | 315 | 316 | 317 | 318 | 319 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | dead | dead | NE | NE | NE | NE | NE | NE | NE |
| 1 | dead | dead | dead | dead | dead | NE | NE | NE | NE |
| 2 | dead | dead | dead | dead | dead | dead | dead | NE | NE |
| 3 | dead | dead | dead | dead | dead | dead | dead | dead | NE |
| 4 | move | move | move | move | move | move | move | move | NE |
| 5 | move | move | move | move | move | move | move | move | move |
| 6 |  |  | move | move | move | move | move | move | move |
| 7 |  |  | move | move | move | move | move | move | move |
| 8 |  |  | move | move | move | move | move | move | move |

B (bridge), top left:

| row | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | NW | NW | NW | NW | NW | NW | NW | NW | dead |
| 1 | NW | NW | NW | NW | NW | dead | dead | dead | dead |
| 2 | NW | NW | NW | dead | dead | dead | dead | dead | dead |
| 3 | NW | NW | dead | dead | dead | dead | dead | dead | dead |
| 4 | NW | NW | dead | dead | move | move | move | move | move |
| 5 | NW | dead | dead | dead | move | move | move | move | move |
| 6 | NW | dead | dead | dead | move | move | move |  |  |
| 7 | NW | dead | dead | dead | move | move | move |  |  |
| 8 | dead | dead | dead | dead | move | move | move |  |  |

B (bridge), top right:

| row | 311 | 312 | 313 | 314 | 315 | 316 | 317 | 318 | 319 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | dead | dead | NE | NE | NE | NE | NE | NE | NE |
| 1 | dead | dead | dead | dead | dead | NE | NE | NE | NE |
| 2 | dead | dead | dead | dead | dead | dead | dead | NE | NE |
| 3 | dead | dead | dead | dead | dead | dead | dead | dead | NE |
| 4 | move | move | move | move | move | move | move | move | NE |
| 5 | move | move | move | move | move | move | move | move | move |
| 6 |  |  | move | move | move | move | move | move | move |
| 7 |  |  | move | move | move | move | move | move | move |
| 8 |  |  | move | move | move | move | move | move | move |

GTK 4 header bar, top left:

| row | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | NW | NW | NW | NW | NW | app | move | move | move |
| 1 | NW | NW | NW | app | app | app | move | move | move |
| 2 | NW | NW | app | app | app | app | move | move | move |
| 3 | NW | app | app | app | app | app | move | move | move |
| 4 | NW | app | app | app | app | app | move | move | move |
| 5 | app | app | app | app | app | app | move | move | move |
| 6 | app | app | app | app | app | app | move |  |  |
| 7 | app | app | app | app | app | app | move |  |  |
| 8 | app | app | app | app | app | app | move |  |  |

GTK 4 header bar, top right:

| row | 311 | 312 | 313 | 314 | 315 | 316 | 317 | 318 | 319 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | move | move | move | move | NE | NE | NE | NE | NE |
| 1 | move | move | move | move | move | move | NE | NE | NE |
| 2 | move | move | move | move | move | move | move | NE | NE |
| 3 | move | move | move | move | move | move | move | move | NE |
| 4 | move | move | move | move | move | move | move | move | NE |
| 5 | move | move | move | move | move | move | move | move | move |
| 6 |  |  | move | move | move | move | move | move | move |
| 7 |  |  | move | move | move | move | move | move | move |
| 8 |  |  | move | move | move | move | move | move | move |

GTK 4 plain, top left:

| row | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | NW | NW | NW | NW | NW | app | app | app | app |
| 1 | NW | NW | NW | app | app | app | app | app | app |
| 2 | NW | NW | app | app | app | app | app | app | app |
| 3 | NW | app | app | app | app | app | app | app | app |
| 4 | NW | app | app | app | move | move | move | move | move |
| 5 | app | app | app | app | move | move | move | move | move |
| 6 | app | app | app | app | move | move | move |  |  |
| 7 | app | app | app | app | move | move | move |  |  |
| 8 | app | app | app | app | move | move | move |  |  |

GTK 4 plain, top right:

| row | 311 | 312 | 313 | 314 | 315 | 316 | 317 | 318 | 319 |
|---|---|---|---|---|---|---|---|---|---|
| 0 | app | app | app | app | NE | NE | NE | NE | NE |
| 1 | app | app | app | app | app | app | NE | NE | NE |
| 2 | app | app | app | app | app | app | app | NE | NE |
| 3 | app | app | app | app | app | app | app | app | NE |
| 4 | move | move | move | move | move | move | move | move | NE |
| 5 | move | move | move | move | move | move | move | move | move |
| 6 |  |  | move | move | move | move | move | move | move |
| 7 |  |  | move | move | move | move | move | move | move |
| 8 |  |  | move | move | move | move | move | move | move |

### f. A double click in the header

| point | R (GNOME's Xwayland) | B (bridge) | GTK 4 header bar | GTK 4 plain |
|---|---|---|---|---|
| T+0c | through | through | max | app |
| T-1c | through | through | max | app |
| T-2c | through | through | max | app |
| T-3c | through | through | max | app |
| T-4c | max | max | max | max |
| T-5c | max | max | max | max |
| T-6c | max | max | max | max |
| T-8c | max | max | max | max |
| T+0i | through | through | max | app |
| T-3i | through | through | max | app |
| T-6i | max | max | max | max |

### A window that cannot be resized (WM_NORMAL_HINTS min = max)

| point | R (GNOME's Xwayland) | B (bridge) |
|---|---|---|
| L+1c | dead | dead |
| L+3c | dead | dead |
| L+6c | dead | dead |
| R+1c | dead | dead |
| R+3c | dead | dead |
| R+6c | dead | dead |
| T+1c | dead | dead |
| T+3c | dead | dead |
| T+6c | dead | dead |
| B+1c | dead | dead |
| B+3c | dead | dead |
| B+6c | dead | dead |
| NW.D+3c | dead | dead |
| SE.D+3c | dead | dead |
| T-2c | dead | dead |

### Tiled with Super+Left / Super+Right

| point | R (GNOME's Xwayland) | B (bridge) |
|---|---|---|
| tileLeft.R+1c | dead | dead |
| tileLeft.R+3c | E | E |
| tileLeft.R+6c | E | E |
| tileLeft.R+10c | E | E |
| tileLeft.R+13c | through | through |
| tileLeft.R+0c | client | client |
| tileLeft.R-3c | client | client |
| tileLeft.T-2c | dead | dead |
| tileLeft.NE.R+3@0c | dead | dead |
| tileLeft.NE.R+3@10c | dead | dead |
| tileLeft.NE.R+3@30c | E | E |
| tileLeft.SE.R+3@0c | dead | dead |
| tileLeft.SE.R+3@10c | dead | dead |
| tileLeft.SE.R+3@30c | E | E |
| tileRight.L+1c | W | W |
| tileRight.L+3c | W | W |
| tileRight.L+6c | W | W |
| tileRight.L+10c | W | W |
| tileRight.L+13c | through | through |
| tileRight.L+0c | client | client |
| tileRight.L-3c | client | client |
| tileRight.T-2c | dead | dead |
| tileRight.NW.L+3@0c | dead | dead |
| tileRight.NW.L+3@10c | dead | dead |
| tileRight.NW.L+3@30c | W | W |
| tileRight.SW.L+3@0c | dead | dead |
| tileRight.SW.L+3@10c | dead | dead |
| tileRight.SW.L+3@30c | W | W |

### a/b/c. Raw Wayland probes (geometry_probe.py): the first enter (surface-local point and surface), the press

| point | main | subsurface | plane |
|---|---|---|---|
| L+3i | main 3,150 press | sub 3,150 press | none |
| L+1i | main 5,150 press | sub 5,150 press | none |
| L+0i | main 6,150 press | main 0,144 press | main 6,150 press |
| L-3i | main 9,150 press | main 3,144 press | main 9,150 press |
| R+3i | main 396,150 press | sub 396,150 press | none |
| R+1i | main 394,150 press | sub 394,150 press | main 394,150 press |
| R+0i | main 393,150 press | main 387,144 press | main 393,150 press |
| R-3i | main 390,150 press | main 384,144 press | main 390,150 press |
| T+3i | main 200,3 press | sub 200,3 press | none |
| T+1i | main 200,5 press | sub 200,5 press | none |
| T+0i | main 200,6 press | main 194,0 press | main 200,6 press |
| T-3i | main 200,9 press | main 194,3 press | main 200,9 press |
| B+3i | main 200,296 press | sub 200,296 press | none |
| B+1i | main 200,294 press | sub 200,294 press | main 200,294 press |
| B+0i | main 200,293 press | main 194,287 press | main 200,293 press |
| B-3i | main 200,290 press | main 194,284 press | main 200,290 press |
| NW.D+3i | main 3,3 press | sub 3,3 press | none |
| Ci | main 200,150 press | main 194,144 press | main 200,150 press |
| L+3c | main 3.5,150.5 press | sub 3.5,150.5 press | none |
| L+1c | main 5.5,150.5 press | sub 5.5,150.5 press | none |
| L+0c | main 6.5,150.5 press | main 0.5,144.5 press | main 6.5,150.5 press |
| L-3c | main 9.5,150.5 press | main 3.5,144.5 press | main 9.5,150.5 press |
| R+3c | main 396.5,150.5 press | sub 396.5,150.5 press | none |
| R+1c | main 394.5,150.5 press | sub 394.5,150.5 press | none |
| R+0c | main 393.5,150.5 press | main 387.5,144.5 press | main 393.5,150.5 press |
| R-3c | main 390.5,150.5 press | main 384.5,144.5 press | main 390.5,150.5 press |
| T+3c | main 200.5,3.5 press | sub 200.5,3.5 press | none |
| T+1c | main 200.5,5.5 press | sub 200.5,5.5 press | none |
| T+0c | main 200.5,6.5 press | main 194.5,0.5 press | main 200.5,6.5 press |
| T-3c | main 200.5,9.5 press | main 194.5,3.5 press | main 200.5,9.5 press |
| B+3c | main 200.5,296.5 press | sub 200.5,296.5 press | none |
| B+1c | main 200.5,294.5 press | sub 200.5,294.5 press | none |
| B+0c | main 200.5,293.5 press | main 194.5,287.5 press | main 200.5,293.5 press |
| B-3c | main 200.5,290.5 press | main 194.5,284.5 press | main 200.5,290.5 press |
| NW.D+3c | main 3.5,3.5 press | sub 3.5,3.5 press | none |
| Cc | main 200.5,150.5 press | main 194.5,144.5 press | main 200.5,150.5 press |


### Window menu and cursors

- A right click in the title bar opens GNOME's window menu at the pointer's pixel on R (the menu's source rect
  at 560,210 for the pointer at 560.5,210.5) and on B (the same).
- The cursor sprite (mutter's cursor tracker, dumped and compared pixel by pixel) 3 px outside each side and
  each top corner, and in the header's top band, is drawn identically on B and R: N 24x24 hotspot 13,6, NE 15,10,
  NW 10,10, E 19,13, S 13,18, W 6,13 (and SE 15,15, SW 10,15 in the sweep's readings), and the default
  arrow (hotspot 3,1) on the header and on the frame's dead pixels and on a fixed-size window's margins.

### Where B's header is not R's

B draws the frame of a GNOME session's own Xwayland: mutter-x11-frames under libadwaita (a 37 px
`default-decoration` title bar, 30 px controls 3 px in from the header's right edge and 3 px down, minimise and
maximise unless the window is fixed-size, close unless its Motif hints remove it, no window-menu control). The
tables above were measured on R without libadwaita (this harness's shell runs without GNOME in
XDG_CURRENT_DESKTOP: GTK 4's own 39 px `default-decoration` header bar) until v_realr measures them on the
session frame. The zones are relative to the frame's edges and the header's own edges and agree; the header's
interior does not (its height, and its controls: a press on one of B's is that control), so the sweeps leave out
the points on B's controls (the right header band from 3 px in, the right corner map's pixels from 3 px in and
3 px down).

### Raw probes, GTK 4, Super+Left

- d: a GTK 4 header-bar window and a CSS-shadow (hidden header bar) window resize their east edge from 3 px
  outside it, and GTK sends `xdg_toplevel.resize`.
- e: Super+Left on a `geometry_probe.py --kind main` window gives the frame (0,32,640,688), the left half of the
  (0,32,1280,688) work area; the surface's 6 px margin lies outside the work area (left and above).
