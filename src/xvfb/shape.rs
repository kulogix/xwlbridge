//! XShape regions and the shape of a shown window (`-showwindows`).
//!
//! The SHAPE extension describes a window's bounding, clip and input regions
//! as lists of rectangles in window coordinates. This module keeps those
//! rectangles in a small region type (spans per row, cached), answers the
//! extension's requests on the reverse thread's X connection, and turns the
//! bounding region into the transparent pixels around a shaped window.
//!
//! Only the bounding shape is drawn: mutter masks an X window's actor with
//! it, and a shaped depth-24 window therefore goes out as premultiplied
//! ARGB8888, with every pixel outside the shape exactly `0,0,0,0` and the
//! inside opaque. The clip shape needs nothing here (the X server already
//! clips the window's contents, and mutter ignores it for the actor).

use x11rb::connection::Connection;
use x11rb::protocol::shape as xshape;
use x11rb::protocol::shape::ConnectionExt as _;
use x11rb::protocol::xproto::Window;

use super::AnyError;

/// A rectangle in X pixels. Unlike `xproto::Rectangle` its origin and size
/// are signed and 32-bit: a bounding region reaches into the border at
/// negative coordinates, and translations/clipping are cheap this way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }

    fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }
}

/// A set of rectangles. Every rectangle's rows are folded into span lists at
/// construction (cached), so masking a frame walks one row at a time and
/// never has to sort: X returns YX-banded rectangles, tests feed it unsorted
/// and overlapping lists too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Region {
    rects: Vec<Rect>,
    /// For each row `y` (from 0), the covered `(x0, x1)` spans, sorted and
    /// merged.
    rows: Vec<Vec<(i32, i32)>>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Region {
    pub fn from_rects(rects: impl IntoIterator<Item = Rect>) -> Self {
        let rects: Vec<Rect> = rects.into_iter().filter(|r| !r.is_empty()).collect();
        let rows = rows_of(&rects);
        Self { rects, rows }
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// The span list of each row, starting at y = 0 (rows past the last
    /// rectangle are absent).
    pub fn rows(&self) -> &[Vec<(i32, i32)>] {
        &self.rows
    }

    pub fn intersects(&self, other: &Region) -> Region {
        let mut out = Vec::new();
        for a in &self.rects {
            for b in &other.rects {
                let x = a.x.max(b.x);
                let y = a.y.max(b.y);
                let right = a.right().min(b.right());
                let bottom = a.bottom().min(b.bottom());
                if right > x && bottom > y {
                    out.push(Rect::new(x, y, right - x, bottom - y));
                }
            }
        }
        Region::from_rects(out)
    }

    pub fn union(&self, other: &Region) -> Region {
        Region::from_rects(self.rects.iter().chain(&other.rects).copied())
    }

    pub fn translate(&self, dx: i32, dy: i32) -> Region {
        Region::from_rects(self.rects.iter().map(|r| Rect {
            x: r.x.saturating_add(dx),
            y: r.y.saturating_add(dy),
            ..*r
        }))
    }

    /// The part of the region inside `0,0,width,height`.
    pub fn clip(&self, width: i32, height: i32) -> Region {
        self.intersects(&Region::from_rects([Rect::new(
            0,
            0,
            width.max(0),
            height.max(0),
        )]))
    }

    /// Whether `(x, y)` is inside the region.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        if y < 0 {
            return false;
        }
        self.rows
            .get(y as usize)
            .is_some_and(|row| row.iter().any(|&(a, b)| x >= a && x < b))
    }

    /// Whether the region covers every pixel of `width` x `height` from 0,0.
    /// A decorated window whose bounding shape covers its client area is
    /// unshaped to mutter, and is treated as unshaped here too.
    pub fn covers(&self, width: i32, height: i32) -> bool {
        width <= 0
            || height <= 0
            || (self.rows.len() >= height as usize
                && self.rows[..height as usize]
                    .iter()
                    .all(|row| row.iter().any(|&(a, b)| a <= 0 && b >= width)))
    }

    /// The region's integer cover outward, in logical units: floor the
    /// origin and ceil the far edge. Xwayland uses this for a window's input
    /// region (`xwayland-window.c`).
    pub fn to_logical_outward(&self, scale: i32) -> Region {
        self.scaled(scale, true)
    }

    /// The region's integer cover inward, in logical units: ceil the origin
    /// and floor the far edge (an opaque region never claims a pixel the
    /// shape does not fully cover).
    pub fn to_logical_inward(&self, scale: i32) -> Region {
        self.scaled(scale, false)
    }

    fn scaled(&self, scale: i32, outward: bool) -> Region {
        let scale = scale.max(1);
        Region::from_rects(self.rects.iter().map(|r| {
            let (x0, x1, y0, y1) = (r.x, r.right(), r.y, r.bottom());
            let (x0, x1, y0, y1) = if outward {
                (
                    div_floor(x0, scale),
                    div_ceil(x1, scale),
                    div_floor(y0, scale),
                    div_ceil(y1, scale),
                )
            } else {
                (
                    div_ceil(x0, scale),
                    div_floor(x1, scale),
                    div_ceil(y0, scale),
                    div_floor(y1, scale),
                )
            };
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        }))
    }
}

/// The effective input region of a shown window in content (pixmap)
/// coordinates: the intersection of its bounding and input shapes, each of
/// which also limits input. A missing shape is no limit, so `None` means the
/// whole window takes input and an empty region means none of it does.
pub fn effective_input(bounding: Option<&Region>, input: Option<&Region>) -> Option<Region> {
    match (bounding, input) {
        (None, None) => None,
        (Some(b), None) => Some(b.clone()),
        (None, Some(i)) => Some(i.clone()),
        (Some(b), Some(i)) => Some(b.intersects(i)),
    }
}

/// Whether a press at the content-local logical point `point` reaches the
/// client: the effective input region's outward logical cover contains it
/// (the same rounding Xwayland uses for a window's input region).
pub fn input_allows(input: Option<&Region>, scale: i32, point: (f64, f64)) -> bool {
    let x = point.0.floor() as i32;
    let y = point.1.floor() as i32;
    input.is_none_or(|r| r.to_logical_outward(scale.max(1)).contains(x, y))
}

/// The frame's own band around `content` in a `surface` box, all in logical
/// surface coordinates: the header and the resize margins that take input
/// even when the client's shape does not cover them.
fn frame_band(content_origin: (i32, i32), content: (i32, i32), surface: (i32, i32)) -> Region {
    let (sw, sh) = (surface.0.max(0), surface.1.max(0));
    let x0 = content_origin.0.clamp(0, sw);
    let y0 = content_origin.1.clamp(0, sh);
    let x1 = content_origin.0.saturating_add(content.0).clamp(0, sw);
    let y1 = content_origin.1.saturating_add(content.1).clamp(0, sh);
    Region::from_rects([
        Rect::new(0, 0, sw, y0),
        Rect::new(0, y1, sw, sh - y1),
        Rect::new(0, y0, x0, y1 - y0),
        Rect::new(x1, y0, sw - x1, y1 - y0),
    ])
}

/// A framed content surface's input region in surface-local logical
/// coordinates: the frame's own band (`frame_band`) plus the bounding shape
/// at the content origin. As mutter's decorated rule, the client's input shape
/// does not narrow the surface; a press in its holes is filtered before the
/// XTest press instead.
pub fn framed_surface_input(
    bounding: Option<&Region>,
    scale: i32,
    content_origin: (i32, i32),
    content: (i32, i32),
    surface: (i32, i32),
) -> Region {
    if surface.0 <= 0 || surface.1 <= 0 {
        return Region::default();
    }
    if bounding.is_none() {
        return Region::from_rects([Rect::new(0, 0, surface.0, surface.1)]);
    }
    let band = frame_band(content_origin, content, surface);
    let content = bounding
        .expect("checked above")
        .to_logical_outward(scale.max(1))
        .translate(content_origin.0, content_origin.1);
    band.union(&content)
}

fn rows_of(rects: &[Rect]) -> Vec<Vec<(i32, i32)>> {
    let bottom = rects.iter().map(|r| r.bottom()).max().unwrap_or(0);
    if bottom <= 0 {
        return Vec::new();
    }
    let mut rows = vec![Vec::new(); bottom as usize];
    for r in rects {
        let y0 = r.y.max(0);
        let y1 = r.bottom().min(bottom);
        for y in y0..y1 {
            if let Some(row) = rows.get_mut(y as usize) {
                row.push((r.x, r.right()));
            }
        }
    }
    for row in &mut rows {
        row.sort_unstable();
        let mut merged: Vec<(i32, i32)> = Vec::with_capacity(row.len());
        for &(a, b) in row.iter() {
            if a >= b {
                continue;
            }
            if let Some(last) = merged.last_mut()
                && last.1 >= a
            {
                last.1 = last.1.max(b);
            } else {
                merged.push((a, b));
            }
        }
        *row = merged;
    }
    rows
}

#[cfg_attr(not(test), allow(dead_code))]
fn div_floor(a: i32, b: i32) -> i32 {
    a.div_euclid(b)
}

#[cfg_attr(not(test), allow(dead_code))]
fn div_ceil(a: i32, b: i32) -> i32 {
    -((-a).div_euclid(b))
}

/// Masks one content row: pixel spans inside the shape keep their colour
/// (and, for a depth-24 client, become opaque); everything else in
/// `[start_x, start_x + width)` is exactly `0,0,0,0` (premultiplied
/// transparent). `spans` are in content coordinates.
pub fn mask_row(
    buf: &mut [u8],
    row_start: usize,
    start_x: i32,
    width: i32,
    spans: &[(i32, i32)],
    opaque: bool,
) {
    if width <= 0 {
        return;
    }
    let end_x = start_x.saturating_add(width);
    let mut cur = start_x;
    for &(a, b) in spans {
        let a = a.max(start_x).max(cur);
        let b = b.min(end_x);
        if b <= a {
            continue;
        }
        if a > cur {
            zero(buf, row_start, start_x, cur, a);
        }
        if opaque {
            for x in a..b {
                if let Some(p) = buf.get_mut(byte_at(row_start, start_x, x) + 3) {
                    *p = 0xff;
                }
            }
        }
        cur = b;
    }
    if cur < end_x {
        zero(buf, row_start, start_x, cur, end_x);
    }
}

/// Masks every content row of `content` in `buf` (base of the surface's
/// slot, its stride in bytes).
pub fn mask(
    buf: &mut [u8],
    base: usize,
    stride: usize,
    content: (i32, i32, i32, i32),
    region: &Region,
    opaque: bool,
) {
    let (ox, oy, w, h) = content;
    if w <= 0 || h <= 0 || ox < 0 || oy < 0 {
        return;
    }
    for y in 0..h {
        let row = base + (oy as usize + y as usize) * stride + ox as usize * 4;
        let spans = region
            .rows()
            .get(y as usize)
            .map_or(&[][..], |row| row.as_slice());
        mask_row(buf, row, 0, w, spans, opaque);
    }
}

/// Masks only `rects` (buffer coordinates) of `content`, leaving pixels that
/// were copied from the previous frame alone.
#[allow(clippy::too_many_arguments)]
pub fn mask_rects(
    buf: &mut [u8],
    base: usize,
    stride: usize,
    content: (i32, i32, i32, i32),
    region: &Region,
    opaque: bool,
    rects: &[(i32, i32, i32, i32)],
) {
    let (ox, oy, cw, ch) = content;
    if cw <= 0 || ch <= 0 {
        return;
    }
    let left = ox.max(0);
    let top = oy.max(0);
    let right = ox.saturating_add(cw);
    let bottom = oy.saturating_add(ch);
    for &(x, y, w, h) in rects {
        if w <= 0 || h <= 0 {
            continue;
        }
        let x0 = x.max(left);
        let y0 = y.max(top);
        let x1 = x.saturating_add(w).min(right);
        let y1 = y.saturating_add(h).min(bottom);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        for row_y in y0..y1 {
            let local_y = (row_y - oy) as usize;
            let spans = region
                .rows()
                .get(local_y)
                .map_or(&[][..], |row| row.as_slice());
            let row = base + row_y as usize * stride + x0 as usize * 4;
            mask_row(buf, row, x0 - ox, x1 - x0, spans, opaque);
        }
    }
}

fn byte_at(row_start: usize, start_x: i32, x: i32) -> usize {
    row_start + ((x - start_x) as usize) * 4
}

fn zero(buf: &mut [u8], row_start: usize, start_x: i32, from: i32, to: i32) {
    let a = byte_at(row_start, start_x, from);
    let b = byte_at(row_start, start_x, to).min(buf.len());
    if let Some(slice) = buf.get_mut(a..b) {
        slice.fill(0);
    }
}

/// Whether the X server offers SHAPE (the extension is optional on old
/// servers; the bridge then shows shaped windows as rectangles).
pub fn available<C: Connection>(x: &C) -> Result<bool, AnyError> {
    Ok(x.extension_information(xshape::X11_EXTENSION_NAME)?
        .is_some())
}

/// The SHAPE version the X server implements.
pub fn query_version<C: Connection>(x: &C) -> Result<(u16, u16), AnyError> {
    let r = x.shape_query_version()?.reply()?;
    Ok((r.major_version, r.minor_version))
}

/// Asks for the ShapeNotify events of `w` (its bounding, clip and input
/// shapes).
pub fn select_input<C: Connection>(x: &C, w: Window) -> Result<(), AnyError> {
    x.shape_select_input(w, true)?.check()?;
    Ok(())
}

/// Whether `w` has a bounding shape (a window without one is a rectangle).
pub fn bounding_shaped<C: Connection>(x: &C, w: Window) -> Result<bool, AnyError> {
    Ok(x.shape_query_extents(w)?.reply()?.bounding_shaped)
}

/// One of `w`'s regions. The rectangles are in window coordinates, as the
/// X server has them (a shape reaching into the border has negative
/// coordinates).
pub fn get_rectangles<C: Connection>(
    x: &C,
    w: Window,
    kind: xshape::SK,
) -> Result<Region, AnyError> {
    let reply = x.shape_get_rectangles(w, kind)?.reply()?;
    Ok(Region::from_rects(reply.rectangles.into_iter().map(|r| {
        Rect::new(
            i32::from(r.x),
            i32::from(r.y),
            i32::from(r.width),
            i32::from(r.height),
        )
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_from_yx_banded_and_unsorted_rectangles_are_the_same() {
        let banded = [
            Rect::new(1, 1, 3, 1),
            Rect::new(1, 2, 2, 1),
            Rect::new(5, 1, 2, 2),
        ];
        let unsorted = [
            Rect::new(5, 1, 2, 2),
            Rect::new(1, 2, 2, 1),
            Rect::new(1, 1, 3, 1),
        ];
        let a = Region::from_rects(banded);
        let b = Region::from_rects(unsorted);
        assert_eq!(a.rows(), b.rows());
        assert_eq!(a.rows()[1], vec![(1, 4), (5, 7)]);
        assert_eq!(a.rows()[2], vec![(1, 3), (5, 7)]);
    }

    #[test]
    fn overlapping_rectangles_merge_into_single_spans() {
        let r = Region::from_rects([
            Rect::new(0, 0, 3, 2),
            Rect::new(2, 0, 4, 1),
            Rect::new(1, 1, 1, 1),
        ]);
        assert_eq!(r.rows()[0], vec![(0, 6)]);
        assert_eq!(r.rows()[1], vec![(0, 3)]);
        assert!(r.contains(2, 0));
        assert!(!r.contains(3, 1));
    }

    #[test]
    fn union_intersect_and_clip_keep_the_visible_pixels() {
        let a = Region::from_rects([Rect::new(0, 0, 4, 4)]);
        let b = Region::from_rects([Rect::new(2, 2, 4, 4)]);
        let u = a.union(&b);
        assert!(u.contains(0, 0) && u.contains(5, 5));
        let i = a.intersects(&b);
        assert_eq!(i.rects(), &[Rect::new(2, 2, 2, 2)]);
        let c = u.clip(3, 3);
        assert!(c.contains(2, 2));
        assert!(!c.contains(3, 2));
        assert_eq!(c.rows().len(), 3);
    }

    #[test]
    fn a_border_translation_moves_a_negative_shape_into_the_pixmap() {
        // a 10x8 window with a 3 px border: an ellipse-like shape touching
        // the border's top left reaches (-3,-3)
        let shape = Region::from_rects([Rect::new(-3, -3, 10, 8)]);
        // no border: the negative part is outside the pixmap and clips away
        let no_border = shape.translate(0, 0).clip(10, 8);
        assert_eq!(no_border.rects(), &[Rect::new(0, 0, 7, 5)]);
        assert!(no_border.contains(0, 0));
        assert!(!no_border.contains(7, 0));
        // with a 3 px border the same shape starts at the pixmap origin
        let border = shape.translate(3, 3).clip(16, 14);
        assert_eq!(border.rects(), &[Rect::new(0, 0, 10, 8)]);
        assert!(border.contains(0, 0));
        assert!(border.contains(9, 7));
        assert!(!border.contains(10, 7));
    }

    #[test]
    fn a_shape_covering_the_client_area_is_unshaped() {
        let full = Region::from_rects([Rect::new(0, 0, 300, 200)]);
        assert!(full.covers(300, 200));
        let split = Region::from_rects([Rect::new(0, 0, 150, 200), Rect::new(150, 0, 150, 200)]);
        assert!(split.covers(300, 200), "two bands cover it just as well");
        let hole = Region::from_rects([Rect::new(0, 0, 300, 90), Rect::new(0, 110, 300, 90)]);
        assert!(!hole.covers(300, 200));
        let short = Region::from_rects([Rect::new(0, 0, 300, 199)]);
        assert!(!short.covers(300, 200));
    }

    #[test]
    fn logical_covers_floor_outward_and_ceil_inward() {
        let r = Region::from_rects([Rect::new(1, 3, 4, 5)]);
        let out = r.to_logical_outward(2);
        assert_eq!(out.rects(), &[Rect::new(0, 1, 3, 3)]);
        let inward = r.to_logical_inward(2);
        assert_eq!(inward.rects(), &[Rect::new(1, 2, 1, 2)]);
    }

    #[test]
    fn the_mask_zeros_outside_and_makes_depth_24_content_opaque() {
        // 4x2 content, a shape that keeps the middle two pixels of row 0
        // and the left pixel of row 1.
        let region = Region::from_rects([Rect::new(1, 0, 2, 1), Rect::new(0, 1, 1, 1)]);
        for depth in [24u8, 32u8] {
            let mut buf = vec![0xab; 4 * 2 * 4];
            // distinct colours, so "RGB kept" is visible
            for (i, px) in buf.chunks_exact_mut(4).enumerate() {
                px.copy_from_slice(&[i as u8, 1, 2, 3]);
            }
            mask(&mut buf, 0, 4 * 4, (0, 0, 4, 2), &region, depth == 24);
            let px =
                |x: usize, y: usize| -> [u8; 4] { buf[(y * 4 + x) * 4..][..4].try_into().unwrap() };
            assert_eq!(px(0, 0), [0, 0, 0, 0]);
            assert_eq!(px(1, 0)[..3], [1, 1, 2]);
            assert_eq!(px(2, 0)[..3], [2, 1, 2]);
            assert_eq!(px(3, 0), [0, 0, 0, 0]);
            assert_eq!(px(0, 1)[..3], [4, 1, 2]);
            for x in 1..4 {
                assert_eq!(px(x, 1), [0, 0, 0, 0]);
            }
            if depth == 24 {
                assert_eq!(px(1, 0)[3], 0xff);
                assert_eq!(px(2, 0)[3], 0xff);
                assert_eq!(px(0, 1)[3], 0xff);
            } else {
                assert_eq!(px(1, 0)[3], 3, "depth 32's alpha is left alone");
                assert_eq!(px(0, 1)[3], 3);
            }
        }
    }

    #[test]
    fn the_effective_input_is_bounding_intersected_with_input() {
        let full = Region::from_rects([Rect::new(0, 0, 10, 10)]);
        let bounding = Region::from_rects([Rect::new(2, 2, 6, 6)]);
        let input = Region::from_rects([Rect::new(1, 1, 4, 4)]);
        assert_eq!(
            effective_input(None, None),
            None,
            "neither shape limits input"
        );
        assert_eq!(
            effective_input(Some(&bounding), None),
            Some(bounding.clone()),
            "the bounding shape alone limits input"
        );
        assert_eq!(
            effective_input(None, Some(&input)),
            Some(input.clone()),
            "the input shape alone limits input"
        );
        assert_eq!(
            effective_input(Some(&bounding), Some(&input))
                .expect("both shapes")
                .rects(),
            &[Rect::new(2, 2, 3, 3)],
            "both shapes intersect"
        );
        let empty = Region::default();
        assert_eq!(
            effective_input(Some(&bounding), Some(&empty)),
            Some(empty),
            "an empty input shape makes the window click-through"
        );
        assert_eq!(
            effective_input(Some(&bounding), Some(&full)),
            Some(bounding),
            "an input shape equal to the window does not narrow the bounding shape"
        );
    }

    #[test]
    fn a_framed_surface_keeps_its_band_and_the_translated_bounding_shape() {
        let bounding = Region::from_rects([Rect::new(1, 1, 4, 4)]);
        let region = framed_surface_input(Some(&bounding), 2, (5, 7), (20, 10), (30, 24));
        for p in [(0, 0), (29, 23), (0, 10), (29, 10), (5, 7), (7, 9)] {
            assert!(region.contains(p.0, p.1), "{p:?} is in the band or shape");
        }
        assert!(
            !region.contains(8, 7),
            "a hole in the client's bounding shape takes no input"
        );
        assert!(
            !region.contains(5, 10),
            "the shape stops where the bounding rectangle does"
        );
        let full = framed_surface_input(None, 2, (5, 7), (20, 10), (30, 24));
        assert!(full.covers(30, 24), "no shape means the whole surface");
    }

    #[test]
    fn odd_input_coordinates_round_outward_at_scale_1_and_2() {
        let r = Region::from_rects([Rect::new(1, 3, 4, 5)]);
        assert_eq!(
            r.to_logical_outward(1).rects(),
            &[Rect::new(1, 3, 4, 5)],
            "S = 1 keeps the X coordinates"
        );
        assert_eq!(
            r.to_logical_outward(2).rects(),
            &[Rect::new(0, 1, 3, 3)],
            "S = 2 floors the origin and ceils the far edge"
        );
        let framed = framed_surface_input(Some(&r), 2, (5, 7), (20, 10), (30, 24));
        assert!(
            framed.contains(5, 8) && framed.contains(7, 10),
            "the scaled shape is placed at the content origin"
        );
        assert!(!framed.contains(8, 8), "and keeps its scaled size");
    }

    #[test]
    fn the_press_filter_uses_the_effective_region_at_the_pointer_scale() {
        let hole = Region::from_rects([Rect::new(0, 0, 2, 2), Rect::new(4, 0, 2, 2)]);
        assert!(
            input_allows(None, 1, (100.0, 100.0)),
            "no shape takes every press"
        );
        assert!(input_allows(Some(&hole), 1, (1.9, 1.9)));
        assert!(!input_allows(Some(&hole), 1, (2.0, 1.0)), "a hole");
        assert!(
            input_allows(Some(&hole), 2, (2.5, 0.5)),
            "S = 2's outward cover keeps the right half"
        );
        assert!(!input_allows(Some(&hole), 2, (1.5, 0.5)), "S = 2's hole");
    }

    #[test]
    fn the_mask_leaves_pixels_outside_the_damage_alone() {
        let region = Region::from_rects([Rect::new(0, 0, 2, 2)]);
        let mut buf = vec![0u8; 4 * 4 * 4];
        // earlier frames' pixels: the shape's first row, two opaque pixels
        buf[0..4].copy_from_slice(&[10, 0, 0, 0xff]);
        buf[4..8].copy_from_slice(&[11, 0, 0, 0xff]);
        // damage row 0, columns 2..4 holds fresh pixels from the old
        // (rectangle-era) frame: outside the shape they must be zeroed
        buf[8..16].fill(0x55);
        // one opaque old pixel outside the damage
        buf[(3 * 4 + 3) * 4..][..4].copy_from_slice(&[9, 9, 9, 0xff]);
        mask_rects(
            &mut buf,
            0,
            4 * 4,
            (0, 0, 4, 4),
            &region,
            true,
            &[(2, 0, 2, 1)],
        );
        assert_eq!(&buf[0..4], &[10, 0, 0, 0xff]);
        assert_eq!(&buf[4..8], &[11, 0, 0, 0xff]);
        assert_eq!(&buf[8..16], &[0u8; 8], "outside the shape is zeroed");
        assert_eq!(
            &buf[(3 * 4 + 3) * 4..][..4],
            &[9, 9, 9, 0xff],
            "outside the damage is untouched"
        );
    }
}
