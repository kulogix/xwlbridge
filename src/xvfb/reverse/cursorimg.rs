//! X cursor images as the desktop's cursor at HiDPI (S > 1).
//!
//! The X cursor is in X pixels, and X pixels are logical pixels x S. What
//! GNOME's own Xwayland gives the same X app (mutter 50.1, logical layout,
//! native X11 scaling; measured equal by `run_cursor_hidpi.sh`):
//!
//! - rootless Xwayland attaches the X image at buffer scale 1 and passes the
//!   X hotspot unchanged (`xwayland-cursor.c`; its `global_surface_scale`
//!   stays 1 when rootless);
//! - mutter takes the hotspot of an Xwayland cursor as
//!   `round(hotspot / S)` logical pixels (`meta-wayland-pointer.c`,
//!   `pointer_set_cursor`) and gives every Xwayland surface the buffer scale
//!   S (`meta-wayland-surface.c`), so the sprite is the X image drawn at 1/S
//!   with its hotspot at `round(hotspot / S) x S` image pixels.
//!
//! The bridge is an ordinary Wayland client, so it says the same with
//! `set_buffer_scale(S)` and the same rounding (`round`, half away from
//! zero; not Xwayland's rootful-mode integer division). The desktop's sprite
//! is then R's exactly: same texture, same hotspot, same scale.
//!
//! One difference is on purpose: an image whose size S does not divide is
//! padded on the right and bottom to a multiple of S (`wl_surface`: such a
//! buffer is an `invalid_size` protocol error, which would end every shown
//! window; mutter lets Xwayland and cursors off, other compositors need not).
//! The padding is transparent and the hotspot stays, so the same pixels are
//! drawn at the same place; only the sprite's size grows by less than S.
//! Themed cursors are 24 x S pixels and never need it.

/// The largest buffer scale a cursor is committed at. S is the ceiling of
/// the desktop's largest monitor scale, and mutter's go up to 4; anything
/// beyond this is not a desktop's, and the cursor keeps scale 1 then.
pub(super) const MAX_SCALE: u32 = 8;

/// The buffer scale of a cursor surface at S, for a `wl_surface` of version
/// `surface_version` (`set_buffer_scale` needs version 3).
pub(super) fn buffer_scale(scale: u32, surface_version: u32) -> u32 {
    if surface_version < 3 || !(1..=MAX_SCALE).contains(&scale) {
        1
    } else {
        scale
    }
}

/// Where an X cursor image goes in a cursor surface's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// The buffer's size in X pixels: multiples of `scale`, the X image in
    /// its top-left corner.
    pub width: u32,
    pub height: u32,
    /// The surface's buffer scale.
    pub scale: u32,
    /// The hotspot in surface (logical) pixels, for `wl_pointer.set_cursor`:
    /// the X hotspot / `scale`, rounded as mutter rounds Xwayland's.
    pub hot: (i32, i32),
}

/// `round(v / s)` with C's `round` (half away from zero), in integers.
fn round_div(v: u32, s: u32) -> u32 {
    (2 * v + s) / (2 * s)
}

/// The layout of a `width` x `height` X cursor image with hotspot
/// (`xhot`, `yhot`) at buffer scale `scale` (from `buffer_scale`).
pub(super) fn layout(width: u16, height: u16, xhot: u16, yhot: u16, scale: u32) -> Layout {
    let s = scale.clamp(1, MAX_SCALE);
    Layout {
        width: u32::from(width).div_ceil(s) * s,
        height: u32::from(height).div_ceil(s) * s,
        scale: s,
        hot: (
            round_div(u32::from(xhot), s) as i32,
            round_div(u32::from(yhot), s) as i32,
        ),
    }
}

/// An X cursor image (XFixes GetCursorImage), in X pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct XCursor {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    /// ARGB, row by row.
    pub pixels: Vec<u32>,
}

/// What committing an X cursor image to the cursor surface sends.
pub(super) struct Upload {
    pub layout: Layout,
    /// `wl_surface.set_buffer_scale` before the attach, when the scale
    /// differs from the surface's (`committed`). Never sent at S = 1 on a
    /// fresh surface: the wire is 0.3.0's there.
    pub set_scale: Option<u32>,
    /// The buffer (`pixels`).
    pub bytes: Vec<u8>,
}

/// `img` committed at S = `scale` to a cursor surface of version
/// `surface_version` whose buffer scale is `committed`.
pub(super) fn upload(img: &XCursor, scale: u32, surface_version: u32, committed: u32) -> Upload {
    let s = buffer_scale(scale, surface_version);
    let layout = layout(img.width, img.height, img.xhot, img.yhot, s);
    Upload {
        layout,
        set_scale: (s != committed).then_some(s),
        bytes: pixels(&layout, &img.pixels, img.width, img.height),
    }
}

/// Whether the committed buffer scale is stale at S = `scale`.
pub(super) fn stale(scale: u32, surface_version: u32, committed: u32) -> bool {
    buffer_scale(scale, surface_version) != committed
}

/// The buffer's bytes (ARGB8888, little endian, stride `width` x 4): the X
/// image (`width` x `height` pixels, row by row, as XFixes gives it) in the
/// top-left corner, the padding transparent. Missing pixels of a short image
/// are transparent.
pub(super) fn pixels(l: &Layout, image: &[u32], width: u16, height: u16) -> Vec<u8> {
    let (bw, bh) = (l.width as usize, l.height as usize);
    let mut out = vec![0u8; bw * bh * 4];
    let (w, h) = (usize::from(width), usize::from(height));
    for y in 0..h.min(bh) {
        let Some(row) = image.get(y * w..(y * w + w).min(image.len())) else {
            break;
        };
        let at = y * bw * 4;
        for (x, p) in row.iter().enumerate().take(bw) {
            out[at + x * 4..at + x * 4 + 4].copy_from_slice(&p.to_le_bytes());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xcursor(width: u16, height: u16, xhot: u16, yhot: u16) -> XCursor {
        XCursor {
            width,
            height,
            xhot,
            yhot,
            pixels: (0..u32::from(width) * u32::from(height))
                .map(|i| 0xff00_0000 | i)
                .collect(),
        }
    }

    fn words(bytes: &[u8]) -> Vec<u32> {
        bytes
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    #[test]
    fn at_1x_the_cursor_is_unchanged() {
        // 0.3.0's buffer, byte for byte: no scale, no padding, the X hotspot
        for (w, h, x, y) in [
            (48, 48, 10, 11),
            (33, 17, 7, 9),
            (1, 1, 0, 0),
            (256, 256, 255, 0),
        ] {
            let l = layout(w, h, x, y, 1);
            assert_eq!(
                l,
                Layout {
                    width: u32::from(w),
                    height: u32::from(h),
                    scale: 1,
                    hot: (i32::from(x), i32::from(y)),
                }
            );
        }
        let img: Vec<u32> = (0..6).map(|i| 0xff00_0000 | i).collect();
        let px = pixels(&layout(3, 2, 1, 1, 1), &img, 3, 2);
        assert_eq!(words(&px), img);
    }

    #[test]
    fn at_1x_the_wire_is_0_3_0s() {
        let img = xcursor(33, 17, 7, 9);
        let u = upload(&img, 1, 4, 1);
        assert_eq!(u.set_scale, None);
        assert_eq!(u.layout.hot, (7, 9));
        assert_eq!((u.layout.width, u.layout.height), (33, 17));
        assert_eq!(words(&u.bytes), img.pixels);
        assert!(!stale(1, 4, 1));
    }

    #[test]
    fn a_cursor_at_2x_is_committed_at_buffer_scale_2_with_the_hotspot_halved() {
        // CU1: 0.3.0 sent no scale and the X hotspot, so the desktop showed a
        // 48 px X cursor at 48 logical px, twice GNOME's
        let img = xcursor(48, 48, 6, 2);
        let u = upload(&img, 2, 4, 1);
        assert_eq!(u.set_scale, Some(2));
        assert_eq!(u.layout.scale, 2);
        assert_eq!((u.layout.width, u.layout.height), (48, 48));
        assert_eq!(u.layout.hot, (3, 1));
        // no padding: the buffer is the X image itself, as Xwayland's
        assert_eq!(words(&u.bytes), img.pixels);
        // the next image at the same S: the scale is not sent again
        let next = upload(&xcursor(48, 48, 22, 24), 2, 4, 2);
        assert_eq!(next.set_scale, None);
        assert_eq!(next.layout.hot, (11, 12));
    }

    #[test]
    fn an_odd_hotspot_is_rounded_as_mutter_rounds_xwaylands() {
        // mutter: round(hotspot / S), half away from zero (measured on GNOME's
        // Xwayland at 2x: a 32x32 cursor with hotspot 15,15 has its sprite
        // hotspot at 16,16); integer division would give 14,14
        assert_eq!(layout(32, 32, 15, 15, 2).hot, (8, 8));
        assert_eq!(layout(33, 17, 7, 9, 2).hot, (4, 5));
        assert_eq!(layout(32, 32, 14, 1, 2).hot, (7, 1));
        assert_eq!(layout(32, 32, 0, 0, 2).hot, (0, 0));
        // at 3x: 4/3 = 1.33 -> 1, 5/3 = 1.67 -> 2, 16/3 = 5.33 -> 5
        assert_eq!(layout(32, 32, 4, 5, 3).hot, (1, 2));
        assert_eq!(layout(32, 32, 16, 0, 3).hot, (5, 0));
        for s in 1..=MAX_SCALE {
            for v in 0..=600u32 {
                let want = (f64::from(v) / f64::from(s)).round() as u32;
                assert_eq!(round_div(v, s), want, "{v} / {s}");
            }
        }
    }

    #[test]
    fn the_buffer_size_is_always_a_multiple_of_the_scale() {
        // wl_surface: invalid_size otherwise, which ends every shown window
        for s in 1..=MAX_SCALE {
            for w in [1u16, 2, 15, 16, 17, 33, 47, 48, 255, 256] {
                for h in [1u16, 3, 16, 17, 48, 256] {
                    let l = layout(w, h, 0, 0, s);
                    assert_eq!(l.width % s, 0, "{w}x{h} at {s}");
                    assert_eq!(l.height % s, 0, "{w}x{h} at {s}");
                    // the least padding that does it
                    assert!(l.width >= u32::from(w) && l.width - u32::from(w) < s);
                    assert!(l.height >= u32::from(h) && l.height - u32::from(h) < s);
                }
            }
        }
    }

    #[test]
    fn the_padding_is_transparent_and_the_image_stays_in_the_corner() {
        // 3x3, hotspot 1,1 at 2x: padded to 4x4, image at 0,0, hotspot kept
        let img: Vec<u32> = (1..=9).map(|i| 0xff00_0000 | i).collect();
        let l = layout(3, 3, 1, 1, 2);
        assert_eq!((l.width, l.height, l.hot), (4, 4, (1, 1)));
        let px = words(&pixels(&l, &img, 3, 3));
        assert_eq!(
            px,
            [
                0xff00_0001,
                0xff00_0002,
                0xff00_0003,
                0, //
                0xff00_0004,
                0xff00_0005,
                0xff00_0006,
                0, //
                0xff00_0007,
                0xff00_0008,
                0xff00_0009,
                0, //
                0,
                0,
                0,
                0,
            ]
        );
    }

    #[test]
    fn a_short_image_never_panics() {
        let l = layout(4, 4, 1, 1, 3);
        let px = pixels(&l, &[0xffff_ffff; 5], 4, 4);
        assert_eq!(px.len(), (l.width * l.height * 4) as usize);
        assert_eq!(px.chunks(4).filter(|c| c[3] != 0).count(), 5);
        assert!(pixels(&l, &[], 4, 4).iter().all(|b| *b == 0));
    }

    #[test]
    fn an_s_change_recommits_at_the_new_scale() {
        // 1 -> 2: stale, sent; 2 -> 1: stale, scale 1 sent back
        assert!(stale(2, 4, 1));
        assert_eq!(upload(&xcursor(24, 24, 3, 3), 2, 4, 1).set_scale, Some(2));
        assert!(stale(1, 4, 2));
        let back = upload(&xcursor(24, 24, 3, 3), 1, 4, 2);
        assert_eq!(back.set_scale, Some(1));
        assert_eq!(back.layout.hot, (3, 3));
        // 1.25 and 1.5 are S = 2 (the ceiling): no change between them
        assert!(!stale(2, 4, 2));
        // a wl_surface below version 3 never gets a scale
        assert!(!stale(2, 2, 1));
        assert_eq!(upload(&xcursor(24, 24, 3, 3), 2, 2, 1).set_scale, None);
    }

    #[test]
    fn the_buffer_scale_needs_wl_surface_3_and_a_desktops_scale() {
        assert_eq!(buffer_scale(2, 4), 2);
        assert_eq!(buffer_scale(2, 3), 2);
        assert_eq!(buffer_scale(2, 2), 1);
        assert_eq!(buffer_scale(1, 4), 1);
        assert_eq!(buffer_scale(0, 4), 1);
        assert_eq!(buffer_scale(MAX_SCALE, 4), MAX_SCALE);
        assert_eq!(buffer_scale(MAX_SCALE + 1, 4), 1);
        assert_eq!(buffer_scale(u32::MAX, 4), 1);
        // a stray scale into layout is clamped, never a zero division
        assert_eq!(layout(4, 4, 1, 1, 0).scale, 1);
        assert_eq!(layout(4, 4, 1, 1, u32::MAX).scale, MAX_SCALE);
    }
}
