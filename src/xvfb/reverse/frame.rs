//! The frame path of a shown window: its header and drop shadow
//! subsurfaces, their buffers and their paints, and the commit of the
//! content's frames that shows them (`try_paint`).

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_region, wl_shm, wl_shm_pool, wl_subsurface, wl_surface,
};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols::wp::presentation_time::client::wp_presentation;
use wayland_protocols::wp::viewporter::client::wp_viewport;
use x11rb::connection::Connection;
use x11rb::protocol::render::ConnectionExt as _;
use x11rb::protocol::xproto::{ConfigureWindowAux, ConnectionExt as _, Window};
use x11rb::protocol::{composite, render, shm};
use x11rb::wrapper::ConnectionExt as _;

use super::decor;
use super::shape;
use super::{
    AnyError, BlankBuffer, BlankShown, BufferMark, Buffers, FeedbackMark, Fence, Geometry,
    POOL_SHRINK_AFTER, Parent, PresentKind, Role, RustConnection, State, Target, attach_parent,
    buffer_x, content_logical, frame_bytes, frame_geometry, frame_x, letterbox, logical_x, memfd,
    monotonic_ns, pad_to_scale, pool_capacity, surface_logical, surface_x,
};

/// Where a window of `len` pixels at `p` goes so it is wholly on a screen of
/// `max` pixels (at 0 if it can't be).
/// Reads `len` bytes at `offset` from `fd` (a memfd frame) into a Vec.
fn pread_all(fd: &OwnedFd, offset: usize, len: usize) -> std::io::Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    let mut got = 0;
    while got < len {
        let n = unsafe {
            libc::pread(
                fd.as_raw_fd(),
                out[got..].as_mut_ptr().cast(),
                len - got,
                (offset + got) as libc::off_t,
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short frame",
            ));
        }
        got += n as usize;
    }
    Ok(out)
}

/// Writes `data` at `offset` into `fd`.
fn pwrite_all(fd: &OwnedFd, offset: usize, data: &[u8]) -> std::io::Result<()> {
    let mut put = 0;
    while put < data.len() {
        let n = unsafe {
            libc::pwrite(
                fd.as_raw_fd(),
                data[put..].as_ptr().cast(),
                data.len() - put,
                (offset + put) as libc::off_t,
            )
        };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        put += n as usize;
    }
    Ok(())
}

/// Asks wp_presentation for the commit-to-presentation time of `w`'s next
/// commit of `surface`: for the statistics (only with
/// XWLBRIDGE_PRESENT_STATS, `stats`), and for the `_NET_WM_FRAME_TIMINGS` of
/// the frames commit number `frame` carries (`framesync`).
fn request_feedback(
    presentation: Option<&wp_presentation::WpPresentation>,
    stats: bool,
    qh: &QueueHandle<State>,
    w: Window,
    surface: &wl_surface::WlSurface,
    frame: Option<u64>,
) {
    if !stats && frame.is_none() {
        return;
    }
    let (Some(presentation), Some(at_ns)) = (presentation, monotonic_ns()) else {
        return;
    };
    presentation.feedback(
        surface,
        qh,
        FeedbackMark {
            window: w,
            at_ns,
            stats,
            frame,
        },
    );
}

/// Where a framed window's content goes in one of its X-pixel surface
/// buffers: the offset of its first pixel (`arrange_content`'s `base`,
/// before the offset of the second buffer of the pair), the damage
/// rectangle in buffer coordinates, and the frame in X pixels
/// (`arrange_content`'s left margin, the surface box).  `FrameGeom` is
/// logical (decor.rs) and the buffer is in X pixels, so the frame is
/// converted once here (`frame_x`); the pointer subtracts the *logical*
/// origin (pointer.rs) and stays logical, which the shown buffer matches:
/// its X pixel at `(left*S, header*S)` is the surface point
/// `(left, header)`.
fn content_placement(
    frame: decor::FrameGeom,
    content: (u16, u16),
    scale: u32,
) -> (usize, (i32, i32, i32, i32), decor::FrameGeom) {
    let fx = frame_x(frame, scale);
    let (ox, oy) = fx.content_origin();
    let sw = usize::from(fx.surface_size(content).0);
    let base = (oy as usize * sw + ox as usize) * 4;
    let damage = (ox, oy, i32::from(content.0), i32::from(content.1));
    (base, damage, fx)
}

/// The content's bottom corner radii: a framed window's are square on every
/// edge now that [`decor::FrameGeom::corner_radii`] squares the bottom as
/// GNOME's own X11 frame has it (v_sqbottom), and an unframed/maximised one
/// has none to square; `round_bottom`, the damage rounding and the A8 corner
/// masks stay the primitives for a non-zero radius.
fn bottom_radii(frame: decor::FrameGeom, radius: f64) -> (f64, f64) {
    if frame.is_framed() {
        let (_, _, bl, br) = frame.corner_radii(radius);
        (bl, br)
    } else {
        (0.0, 0.0)
    }
}

/// Whether a radius in X pixels is an integer: `corner_coverage` takes an
/// integer `r` and the corner square is `r` x `r`, so a fractional radius
/// would not line up with it (the CPU path handles those).
fn integer_radius(radius: f64) -> bool {
    (radius - radius.round()).abs() < f64::EPSILON
}

/// A RENDER setup of a shown window `$s` failed (its source picture, a slot
/// destination or a corner mask): the frame goes through the CPU path
/// (`$render`, its buffers' choice, becomes false), and so does every later
/// one (`Shown::render_failed`, read by `render_choice`); the first failure
/// is logged with the format arguments.
macro_rules! render_setup_failed {
    ($s:expr, $render:expr, $($why:tt)+) => {{
        $render = false;
        if !$s.render_failed {
            crate::log!($($why)+);
        }
        $s.render_failed = true;
        #[cfg(test)]
        {
            $s.render_fallbacks += 1;
        }
    }};
}

/// Whether window `w`'s frames go through RENDER, decided when its buffers
/// are (re)allocated and when its content size changes inside them.  Never
/// for the screen, an emulated presentation or a shaped window, nor after
/// one of its RENDER setups failed (`Shown::render_failed`); otherwise when
/// the server has the formats (`copy_formats`), the depth is 24 or 32, and
/// the bottom corners are integer X-pixel squares of radius r that the
/// content (at least 2r x 2r) holds whole: `corner_coverage` is then the
/// whole story (smaller content keeps the CPU path).
fn render_choice(
    copy_formats: Option<super::CopyFormats>,
    root: Window,
    w: Window,
    s: &super::Shown,
    scale: u32,
    decor_radius: f64,
) -> bool {
    if w == root || s.present.is_some() || s.shape.is_some() || s.render_failed {
        return false;
    }
    #[cfg(test)]
    if let Some(forced) = s.force_render {
        return forced;
    }
    let radius = decor_radius * f64::from(scale.max(1));
    let (bl, br) = bottom_radii(s.frame, radius);
    let r = bl.max(br);
    let (cw, ch) = (f64::from(s.width), f64::from(s.height));
    copy_formats.is_some()
        && matches!(s.depth, 24 | 32)
        && integer_radius(r)
        && (r == 0.0 || (cw >= 2.0 * r && ch >= 2.0 * r))
}

/// An X-pixel damage rectangle `(x, y, width, height)`.
pub(super) type DamageRect = (i32, i32, i32, i32);

/// How long a frozen parent's invisible first commit may wait for its frame
/// callback before the dialog of it goes anyway (`Blank::ready`). Mutter
/// shows the parent at its next stage update: one refresh at 60 Hz, two at
/// 30 Hz, and under heavy load the review measured the callback ~40 ms after
/// the commit, so the bound is 50 ms (not a prototype's 33).
pub(super) const BLANK_SHOW_BOUND: Duration = Duration::from_millis(50);

/// How long an odd sync counter freezes a toplevel before its first frame
/// until it is placed on the desktop with an invisible first commit
/// (v_frozenmap). Mutter places, shows and focuses an X window at its map,
/// frozen or not; the bridge waits two refreshes (60 Hz), counted from the odd
/// value, because the first frame of a client that draws at once (GTK 3 writes
/// odd, draws, writes even) comes within them and brings the window with it:
/// that window goes with its one commit, as before, and its map effect shows
/// its content.
pub(super) const FROZEN_PLACE_AFTER: Duration = Duration::from_millis(33);

/// An invisible first commit on the surface of a toplevel frozen by its sync
/// counter before its first frame ("the blank"): it makes mutter place,
/// stack, show and focus the window as at map, so the user's keys reach it and
/// its transient can be centred on it and shown during the freeze (as on R).
/// It is not a frame: `frames` stays 0, and the window's real first frame
/// replaces it, without waiting for anything of the blank's.
pub(super) struct Blank {
    /// When the first blank commit went.
    pub(super) at: Instant,
    /// Its frame callback came: mutter showed the parent.
    pub(super) shown: bool,
    /// The (logical surface size, window geometry) and S last committed: a
    /// re-commit goes only when they or a pending ack change.
    pub(super) sent: ((i32, i32), Geometry, u32),
    /// Without a viewport the blank is a full-size zeroed buffer of its own
    /// (replaced, and the old one destroyed, when the size changes).
    pub(super) own: Option<(wl_buffer::WlBuffer, wl_shm_pool::WlShmPool)>,
    /// None without a wl_subcompositor.
    pub(super) speck: Option<Speck>,
}

/// A subsurface of one transparent pixel, without input, that the first blank
/// commit maps and the window's first real frame unmaps in its own commit. It
/// has mutter look again for what is under the pointer as that frame is shown.
///
/// A blank takes no input and the first frame does, but mutter does not look
/// again because an input region changed (`meta_surface_actor_set_input_region`
/// only stores it), and a pointer that moves inside the area of its last look
/// is not looked up either (`clutter_stage_pick_and_update_sprite`). So a click
/// into a window that had opened under the resting pointer went to the one
/// behind it. It does look when a surface is unmapped: that lays the window
/// out again (`clutter_actor_real_unmap`, `clutter_stage_maybe_relayout`). On
/// R the frozen window's first frame gives its surface another size, with the
/// same effect; here that would leave the window's actor and its size limits
/// a pixel off, as mutter has the margins in both.
pub(super) struct Speck {
    surface: wl_surface::WlSurface,
    sub: wl_subsurface::WlSubsurface,
}

impl Speck {
    /// Unmaps it with its window's next commit.
    fn unmap(&self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
    }
}

impl Blank {
    /// Its window has its first frame, or is gone.
    pub(super) fn destroy(self) {
        if let Some(speck) = self.speck {
            speck.sub.destroy();
            speck.surface.destroy();
        }
        if let Some((buffer, pool)) = self.own {
            buffer.destroy();
            pool.destroy();
        }
    }

    /// Whether mutter has shown the parent (its callback came, or the bound
    /// passed): `at` and `shown` are the first commit's, kept by a re-commit.
    pub(super) fn ready(&self, now: Instant) -> bool {
        self.shown || now >= self.at + BLANK_SHOW_BOUND
    }

    /// When the bound passes, unless mutter has shown the parent: the poll's
    /// deadline until a pass over the dirty windows has tried the transient
    /// with `ready` true (`commit_timeout_ms`).
    pub(super) fn deadline(&self) -> Option<Instant> {
        (!self.shown).then(|| self.at + BLANK_SHOW_BOUND)
    }
}

/// The (logical surface size, window geometry) a content commit of `s`
/// attaches, from `try_paint` and from the blank that must match its first
/// frame: a framed window's surface box through its viewport and the window
/// geometry of its visible frame; an unframed one its buffer, declared as the
/// whole surface less the shadow a client-side-decorated client draws inside
/// it (none while the extents it set do not fit its window: it is between two
/// sizes, and mutter takes no geometry outside the surface).
pub(super) fn attach_size(s: &super::Shown, scale: u32) -> ((i32, i32), Geometry) {
    let content = (s.width, s.height);
    let viewport = s.viewport.is_some();
    if s.frame.is_framed() {
        let (sw, sh) = frame_x(s.frame, scale).surface_size(content);
        let size = surface_logical(viewport, i32::from(sw), i32::from(sh), scale);
        (size, frame_geometry(s.frame, content, viewport, scale))
    } else {
        let (bw, bh) = buffer_x(viewport, i32::from(content.0), i32::from(content.1), scale);
        let size = surface_logical(viewport, bw, bh, scale);
        let [l, r, t, b] = frame_x(s.frame, scale).csd;
        let fits = l + r < i32::from(content.0) && t + b < i32::from(content.1);
        if s.frame.has_shadow() && fits {
            (size, frame_geometry(s.frame, content, viewport, scale))
        } else {
            (size, (0, 0, size.0, size.1))
        }
    }
}

/// What a commit of `s` at S `scale` shows, for its size limits (`limits`):
/// its size, and the frame it has outside fullscreen. That is the one of its
/// title bar, which is off while the window is fullscreen (`s.frame` is none
/// then): mutter applies the limits it has when the window leaves fullscreen,
/// and ones without the title bar would take its height off a window as large
/// as its client lets it be. A window without a title bar of ours keeps its
/// frame in every state: its client's shadow.
pub(super) fn shows(s: &super::Shown, scale: u32) -> super::limits::Shows {
    super::limits::Shows {
        size: (s.width, s.height),
        border: s.border,
        frame: s.chrome.as_ref().map_or(s.frame, |c| c.frame),
        shadow_waits: s.shadow_due.is_some(),
        scale,
    }
}

/// Sends a toplevel its size limits for its commit of `shows`, which comes
/// next ([`super::limits::Limits::send`]).
fn send_limits(
    role: &Role,
    limits: &mut super::limits::Limits,
    shows: &super::limits::Shows,
    now: Instant,
) -> bool {
    let Role::Toplevel(t) = role else {
        return false;
    };
    limits.send(t, shows, now)
}

/// More disjoint damaged rectangles than this are replaced by their bounding
/// box: one GetImage and one `damage_buffer` per box stay cheaper than the
/// protocol round-trips and damage records of a fragmented region.
pub(super) const MAX_DAMAGE_RECTS: usize = 16;

/// `r` clipped to a `size` box, or None when it is empty or outside.
pub(super) fn clip_damage(r: DamageRect, size: (u16, u16)) -> Option<DamageRect> {
    let (x0, y0) = (r.0.max(0), r.1.max(0));
    let (x1, y1) = (
        r.0.saturating_add(r.2).min(i32::from(size.0)),
        r.1.saturating_add(r.3).min(i32::from(size.1)),
    );
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// The area of `r` in X pixels.
pub(super) fn damage_area(r: DamageRect) -> u64 {
    u64::try_from(r.2.max(0)).unwrap_or(0) * u64::try_from(r.3.max(0)).unwrap_or(0)
}

/// The bounding box of `rects`, or None when there are none.
fn bounding_box(rects: &[DamageRect]) -> Option<DamageRect> {
    let first = *rects.first()?;
    let (mut x0, mut y0) = (first.0, first.1);
    let (mut x1, mut y1) = (first.0 + first.2, first.1 + first.3);
    for r in &rects[1..] {
        x0 = x0.min(r.0);
        y0 = y0.min(r.1);
        x1 = x1.max(r.0 + r.2);
        y1 = y1.max(r.1 + r.3);
    }
    Some((x0, y0, x1 - x0, y1 - y0))
}

/// Keeps at most [`MAX_DAMAGE_RECTS`]: a more fragmented X damage region is
/// represented by one rectangle covering it all.
pub(super) fn coalesce_damage(rects: &mut Vec<DamageRect>) {
    if rects.len() > MAX_DAMAGE_RECTS
        && let Some(bbox) = bounding_box(rects)
    {
        rects.clear();
        rects.push(bbox);
    }
}

/// Splits overlapping damage rectangles into a disjoint set covering the same
/// area.  Only the CPU path's in-place corner multiply (`round_corner_rects`)
/// is not idempotent over an antialiased corner pixel: a pixel covered by two
/// rectangles would be multiplied twice (`b*m*m`) instead of once (`b*m`).  On
/// RENDER the split only removes duplicate composites (SRC writes src or
/// src*m and never reads the destination); on the CPU it also removes
/// duplicate GetImage reads.
pub(super) fn normalize_damage_rects(rects: &[DamageRect]) -> Vec<DamageRect> {
    let mut result: Vec<DamageRect> = Vec::new();
    for &r in rects {
        let mut pending = vec![r];
        while let Some(cur) = pending.pop() {
            let mut overlapping = None;
            for &existing in &result {
                if intersect(cur, existing).is_some() {
                    overlapping = Some(existing);
                    break;
                }
            }
            match overlapping {
                Some(existing) => {
                    let (cx, cy, cw, ch) = cur;
                    let (ex, ey, ew, eh) = existing;
                    let x1 = cx.max(ex);
                    let y1 = cy.max(ey);
                    let x2 = (cx + cw).min(ex + ew);
                    let y2 = (cy + ch).min(ey + eh);
                    // Top strip
                    if cy < y1 {
                        pending.push((cx, cy, cw, y1 - cy));
                    }
                    // Bottom strip
                    if cy + ch > y2 {
                        pending.push((cx, y2, cw, cy + ch - y2));
                    }
                    // Left strip
                    if cx < x1 {
                        pending.push((cx, y1, x1 - cx, y2 - y1));
                    }
                    // Right strip
                    if cx + cw > x2 {
                        pending.push((x2, y1, cx + cw - x2, y2 - y1));
                    }
                }
                None => {
                    result.push(cur);
                }
            }
        }
    }
    result
}

/// The rectangles of `pending` (the damage a reused slot missed: copied or
/// read into it again) that no one rectangle of `written` (this frame's
/// damage, read fresh over them) contains whole; the others would only be
/// overwritten (a window that redraws all of itself every frame: one copy of
/// it per frame, not two).
fn uncovered(pending: &[DamageRect], written: &[DamageRect]) -> Vec<DamageRect> {
    let contains = |o: &DamageRect, r: &DamageRect| {
        r.0 >= o.0 && r.1 >= o.1 && r.0 + r.2 <= o.0 + o.2 && r.1 + r.3 <= o.1 + o.3
    };
    pending
        .iter()
        .filter(|r| !written.iter().any(|o| contains(o, r)))
        .copied()
        .collect()
}

/// Copies `rects` (buffer coordinates) from one slot to another of the same
/// buffer width: the previous frame's damage, applied to a reused slot before
/// the current damage is read into it.
fn copy_rects(map: *mut u8, from: usize, to: usize, width: u16, rects: &[DamageRect]) {
    let stride = usize::from(width);
    for &(x, y, w, h) in rects {
        if w <= 0 || h <= 0 || x < 0 || y < 0 || x.saturating_add(w) > stride as i32 {
            continue;
        }
        let src = from + (y as usize * stride + x as usize) * 4;
        let dst = to + (y as usize * stride + x as usize) * 4;
        let row_bytes = w as usize * 4;
        for row in 0..h as usize {
            // SAFETY: both slots are `frame` bytes apart inside the `len` byte
            // mapping, and each row is clipped to the buffer width above.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    map.add(src + row * stride * 4),
                    map.add(dst + row * stride * 4),
                    row_bytes,
                );
            }
        }
    }
}

/// Copies a freshly SHM-read rectangle (packed rows of `r.2` pixels at
/// `packed`) into its place in a slot at the buffer's surface stride.  The
/// source is the pool's scratch area, so the packed rows cannot overwrite
/// pixels outside the rectangle in the slot being repainted.
fn place_rect(map: *mut u8, packed: usize, slot: usize, width: u16, r: DamageRect) {
    let stride = usize::from(width);
    let (x, y, w, h) = (r.0, r.1, r.2, r.3);
    if w <= 0 || h <= 0 || x < 0 || y < 0 || x.saturating_add(w) > stride as i32 {
        return;
    }
    let start = slot + (y as usize * stride + x as usize) * 4;
    let row_bytes = w as usize * 4;
    for row in 0..h as usize {
        // SAFETY: the packed block and the slot rows stay inside the mapping,
        // and the scratch area does not overlap either slot.
        unsafe {
            let src = map.add(packed + row * row_bytes);
            let dst = map.add(start + row * stride * 4);
            std::ptr::copy_nonoverlapping(src, dst, row_bytes);
        }
    }
}

/// The wl_shm format a shown window's buffers need: alpha for a framed
/// parent (transparent margins), a depth-32 client, an unframed depth-24
/// buffer that padding made larger, and any bounding-shaped window (outside
/// the shape is premultiplied transparent); XRGB8888 otherwise.
fn buffer_format(framed: bool, depth: u8, padded: bool, shaped: bool) -> wl_shm::Format {
    if framed || depth == 32 || (depth == 24 && padded) || shaped {
        wl_shm::Format::Argb8888
    } else {
        wl_shm::Format::Xrgb8888
    }
}

/// Makes the pixels of `rects` opaque (a depth-24 client's ARGB content).
fn opaque_rects(pixels: &mut [u8], slot: usize, width: u16, rects: &[DamageRect]) {
    let stride = usize::from(width);
    for &(x, y, w, h) in rects {
        if w <= 0 || h <= 0 || x < 0 || y < 0 || x.saturating_add(w) > stride as i32 {
            continue;
        }
        for row in y..y + h {
            for col in x..x + w {
                let at = slot + (row as usize * stride + col as usize) * 4 + 3;
                if let Some(a) = pixels.get_mut(at) {
                    *a = 0xff;
                }
            }
        }
    }
}

/// Rounds the bottom corners of the parts of the content in `rects` that fall
/// in the corner radius, using the whole content's geometry.  Only freshly
/// read pixels are passed: copied damage is already rounded.  `rects` must be
/// pairwise disjoint: a pixel in two rectangles would be multiplied twice.
/// `try_paint` makes them so with `normalize_damage_rects`.
fn round_corner_rects(
    pixels: &mut [u8],
    slot: usize,
    width: u16,
    content: (i32, i32, u16, u16),
    radius: (f64, f64),
    rects: &[DamageRect],
) {
    let (ox, oy, cw, ch) = content;
    let (w, h) = (cw as usize, ch as usize);
    let (bl, br) = (radius.0.max(0.0), radius.1.max(0.0));
    let r = bl.max(br) as usize;
    if r == 0 || w < bl as usize + br as usize || h < r {
        return;
    }
    let stride = usize::from(width);
    for &(rx, ry, rw, rh) in rects {
        if rw <= 0 || rh <= 0 || rx < 0 || ry < 0 || rx.saturating_add(rw) > stride as i32 {
            continue;
        }
        // the rectangles are already in buffer coordinates (`written`); only
        // their part inside the content and its bottom corner rows is rounded
        for y in ry.max(oy + h as i32 - r as i32)..(ry + rh).min(oy + h as i32) {
            let ly = (y - oy) as usize;
            for x in rx.max(ox)..(rx + rw).min(ox + w as i32) {
                let lx = x - ox;
                if lx < 0 || lx >= w as i32 {
                    continue;
                }
                // only the left and right radius-wide columns
                if (lx as usize) >= r && (lx as usize) < w.saturating_sub(r) {
                    continue;
                }
                let d = decor::rounded_sdf_corners(
                    lx as f64 + 0.5,
                    ly as f64 + 0.5,
                    w as f64,
                    h as f64,
                    (0.0, 0.0, bl, br),
                );
                let c = (0.5 - d).clamp(0.0, 1.0);
                if c >= 1.0 {
                    continue;
                }
                let m = decor::mask_coverage(c);
                let at = slot + (y as usize * stride + x as usize) * 4;
                if at + 4 > pixels.len() {
                    continue;
                }
                for b in &mut pixels[at..at + 4] {
                    *b = decor::multiply_mask(*b, m);
                }
            }
        }
    }
}

/// The header's buffer size in X pixels: the content wide (the header
/// subsurface is the content wide, at the left margin) and the header's
/// height at scale S.  It must not follow the surface box: the invisible
/// resize margins would make the title bar wider than the window.
fn header_buffer_size(
    content: (u16, u16),
    frame: decor::FrameGeom,
    scale: u32,
    overlap: i32,
) -> (u16, u16) {
    (
        u16::try_from(pad_to_scale(i32::from(content.0.max(1)), scale).max(1)).unwrap_or(u16::MAX),
        u16::try_from((frame_x(frame, scale).header + overlap * scale as i32).max(1))
            .unwrap_or(u16::MAX),
    )
}

/// The logical pixels the header extends into the content's top row at a
/// desktop scale `scale`: one when the scale is fractional (125 %, 150 %),
/// so the header/content boundary falls on a whole logical pixel even
/// though the compositor samples it at a fractional physical position; the
/// header's own bottom row covers the seam instead of the wallpaper showing
/// through it. At whole scales the boundary is exact and nothing overlaps.
fn header_overlap(scale: f64) -> i32 {
    let frac = scale - scale.trunc();
    i32::from(scale > 0.0 && frac.abs() > 1e-6)
}

/// Clears the transparent padding of an X-pixel buffer: everything right of
/// `real_w` on every row and everything below `real_h`.
fn clear_padding(
    pixels: &mut [u8],
    stride: usize,
    width: u16,
    height: u16,
    real_w: u16,
    real_h: u16,
) {
    let width = usize::from(width);
    let real_w = usize::from(real_w).min(width);
    let real_h = usize::from(real_h).min(usize::from(height));
    for y in 0..real_h {
        let row = y * stride;
        for x in real_w..width {
            let at = row + x * 4;
            if let Some(px) = pixels.get_mut(at..at + 4) {
                px.fill(0);
            }
        }
    }
    let below = real_h * stride;
    if below < pixels.len() {
        pixels[below..].fill(0);
    }
}

/// The header's or the shadow's pixels: their own memfd and two wl_shm
/// buffers, painted only when the title/focus/size changes (never per frame).
pub(super) struct HeaderBuffers {
    pool: wl_shm_pool::WlShmPool,
    pub(super) buffers: [wl_buffer::WlBuffer; 2],
    pub(super) busy: [bool; 2],
    pub(super) width: u16,
    pub(super) height: u16,
    pub(super) stride: usize,
    pub(super) map: *mut u8,
    pub(super) len: usize,
    /// The memfd behind the pool, so the pool can grow in place.
    fd: OwnedFd,
    /// Bytes of each of the pool's two slots.
    pub(super) capacity: usize,
    /// Offset of the current pair of slots in the pool.  A growth while the
    /// compositor still holds a slot does not overwrite that slot's bytes:
    /// the new pair is appended after the old one (`base = old len`).  A
    /// growth with no slot busy reuses the start compactly.
    pub(super) base: usize,
    /// When the paint first fit a smaller pool (delayed shrink).
    smaller_at: Option<Instant>,
    /// The shadow's focus state each buffer holds (None: nothing painted
    /// yet): a focus change re-attaches the cached buffer, not a repaint.
    pub(super) painted: [Option<bool>; 2],
}

impl HeaderBuffers {
    /// Grows the pool (memfd, mapping and wl_shm_pool) when `needed` no
    /// longer fits, then replaces the two buffers with `width`x`height` ones
    /// inside it.  Returns false when the window stayed smaller than the pool
    /// for [`POOL_SHRINK_AFTER`]: the caller drops this pool and makes a fresh,
    /// smaller one (wl_shm_pool.resize may only grow).
    fn reload(
        &mut self,
        qh: &QueueHandle<State>,
        w: Window,
        width: u16,
        height: u16,
        shadow: bool,
        now: Instant,
    ) -> Result<bool, AnyError> {
        let stride = width as usize * 4;
        let needed = stride
            .checked_mul(height as usize)
            .ok_or("header or shadow too big")?;
        if needed > self.capacity {
            self.grow(needed)?;
        } else {
            let target = pool_capacity(needed);
            if target < self.capacity {
                let since = *self.smaller_at.get_or_insert(now);
                if now.duration_since(since) >= POOL_SHRINK_AFTER {
                    return Ok(false);
                }
            } else {
                self.smaller_at = None;
            }
        }
        for buf in &self.buffers {
            buf.destroy();
        }
        let base = self.base;
        let capacity = self.capacity;
        let mk = |i: usize| {
            let mark = if shadow {
                BufferMark::Shadow(w, i)
            } else {
                BufferMark::Header(w, i)
            };
            self.pool.create_buffer(
                (base + capacity * i) as i32,
                i32::from(width),
                i32::from(height),
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                mark,
            )
        };
        self.buffers = [mk(0), mk(1)];
        self.busy = [false; 2];
        self.painted = [None; 2];
        self.width = width;
        self.height = height;
        self.stride = stride;
        Ok(true)
    }

    /// Makes the pool bigger in place: the file grows, the local mapping and
    /// the compositor's pool mapping follow.  A slot the compositor still
    /// holds keeps its bytes: the new pair goes after the old one.  With no
    /// slot busy the new pair starts at 0 (the old buffer objects are about
    /// to be destroyed, so their ranges may be reused).
    fn grow(&mut self, needed: usize) -> Result<(), AnyError> {
        let capacity = pool_capacity(needed);
        if capacity <= self.capacity {
            return Ok(());
        }
        let two = capacity.checked_mul(2).ok_or("pool too big")?;
        let busy = self.busy.iter().any(|&b| b);
        let old_len = self.len;
        let (base, len) = if busy {
            (old_len, old_len.checked_add(two).ok_or("pool too big")?)
        } else {
            (0, old_len.max(two))
        };
        if len > old_len {
            let wire_len = i32::try_from(len).map_err(|_| "pool too big")?;
            if unsafe { libc::ftruncate(self.fd.as_raw_fd(), len as libc::off_t) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            // SAFETY: `self.map` is the mmap of the old `self.len` bytes; the
            // file is now at least `len` bytes, so the mapping can grow.
            let map = unsafe { libc::mremap(self.map.cast(), old_len, len, libc::MREMAP_MAYMOVE) };
            if map == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().into());
            }
            self.pool.resize(wire_len);
            self.map = map.cast::<u8>();
            self.len = len;
        }
        self.base = base;
        self.capacity = capacity;
        self.smaller_at = None;
        Ok(())
    }

    /// First byte of slot `i` in the pool and its mapping.
    pub(super) fn slot(&self, i: usize) -> usize {
        self.base + self.capacity * i
    }
}

impl Drop for HeaderBuffers {
    fn drop(&mut self) {
        // SAFETY: `map` is the mmap of `len` bytes made in `paint_header`, and
        // grown in place by `HeaderBuffers::grow`.
        unsafe { libc::munmap(self.map.cast(), self.len) };
    }
}

/// A framed window's header and drop shadow: two `wl_subsurface`s of the
/// content surface.  The header is above the parent, the shadow below it; the
/// shadow extends [`decor::SHADOW_PAD`] px outside the window geometry, where
/// the compositor sends no input.
pub(super) struct Chrome {
    pub(super) surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    /// The header's buffer is in X pixels (painted at S); the destination is
    /// the logical header size (the content wide, the header high).
    viewport: Option<wp_viewport::WpViewport>,
    pub(super) shadow_surface: wl_surface::WlSurface,
    pub(super) shadow_subsurface: wl_subsurface::WlSubsurface,
    /// The shadow's buffer is in X pixels (painted at S); its destination is
    /// the logical shadow box (the surface box plus the pad).
    pub(super) shadow_viewport: Option<wp_viewport::WpViewport>,
    pub(super) state: decor::HeaderState,
    pub(super) frame: decor::FrameGeom,
    pub(super) buffers: Option<HeaderBuffers>,
    pub(super) shadow_buffers: Option<HeaderBuffers>,
    pub(super) dirty: bool,
    /// The shadow's size/focus/scheme changed: repaint it with the header.
    pub(super) shadow_dirty: bool,
    /// The header surface has a buffer committed (not while maximised or
    /// fullscreen, where the design removes it).
    pub(super) shown: bool,
    /// The logical size its input region was set for (the header's width,
    /// its height plus the fractional-scale overlap row): the region follows
    /// the header's width (a resize, a change of S) and its height (a font
    /// change, `reheader`).
    pub(super) input_size: (i32, i32),
}

impl Chrome {
    /// Drops the header's and the shadow's buffers (a fresh allocation on the
    /// next paint; a detached surface gets no buffer releases, so stale busy
    /// flags must not survive a hide/restore).
    pub(super) fn drop_buffers(&mut self) {
        if let Some(b) = self.buffers.take() {
            for buf in &b.buffers {
                buf.destroy();
            }
            b.pool.destroy();
        }
        self.drop_shadow_buffers();
    }

    fn drop_shadow_buffers(&mut self) {
        if let Some(b) = self.shadow_buffers.take() {
            for buf in &b.buffers {
                buf.destroy();
            }
            b.pool.destroy();
        }
    }

    pub(super) fn destroy(mut self) {
        if let Some(b) = self.buffers {
            for buf in &b.buffers {
                buf.destroy();
            }
            b.pool.destroy();
        }
        if let Some(b) = self.shadow_buffers {
            for buf in &b.buffers {
                buf.destroy();
            }
            b.pool.destroy();
        }
        self.subsurface.destroy();
        self.shadow_subsurface.destroy();
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
        if let Some(v) = self.shadow_viewport.take() {
            v.destroy();
        }
        self.surface.destroy();
        self.shadow_surface.destroy();
    }
}

/// The wl_surface opaque region for a content commit, in surface-local
/// logical pixels: a depth-24 framed window's content (rounded inward, less
/// each non-zero bottom corner square) and a depth-24 padded unframed
/// window's integer content cover.  Everything else has no opaque region.
fn opaque_region_rects(
    frame: decor::FrameGeom,
    content: (u16, u16),
    depth: u8,
    shaped: bool,
    radius: (f64, f64),
    scale: u32,
    padded: bool,
) -> Option<Vec<(i32, i32, i32, i32)>> {
    if depth != 24 || shaped {
        return None;
    }
    let s = i32::try_from(scale.max(1)).unwrap_or(1);
    let (cw, ch) = (i32::from(content.0), i32::from(content.1));
    if frame.is_framed() {
        let (x0, y0) = frame.content_origin();
        let (x1, y1) = (x0 + cw / s, y0 + ch / s);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let (bl, br) = radius;
        let mut cr = if bl <= 0.0 && br <= 0.0 {
            0
        } else {
            (bl.max(br) / f64::from(s)).ceil() as i32
        };
        cr = cr.clamp(0, y1 - y0);
        let mut out = Vec::with_capacity(2);
        let top = (y1 - y0) - cr;
        if top > 0 {
            out.push((x0, y0, x1 - x0, top));
        }
        if cr > 0 {
            let left = if bl > 0.0 { cr } else { 0 };
            let right = if br > 0.0 { cr } else { 0 };
            let w = (x1 - x0) - left - right;
            if w > 0 {
                out.push((x0 + left, y1 - cr, w, cr));
            }
        }
        Some(out)
    } else if padded {
        let (w, h) = ((cw / s).max(1), (ch / s).max(1));
        Some(vec![(0, 0, w, h)])
    } else {
        None
    }
}

/// The intersection of two damage rectangles, or None.
fn intersect(a: DamageRect, b: DamageRect) -> Option<DamageRect> {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = a.0.saturating_add(a.2).min(b.0.saturating_add(b.2));
    let y1 = a.1.saturating_add(a.3).min(b.1.saturating_add(b.3));
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// The coverage of pixel `(dx, dy)` inside an `r`x`r` bottom corner square,
/// as `round_bottom` computes it for content at least `2r` x `2r`: the
/// position inside the square is all that matters.
fn corner_coverage(r: usize, dx: usize, dy: usize, right: bool) -> f64 {
    let rw = 2.0 * r as f64;
    // the square's left edge is at x = 0 (BL) or x = r (BR); both bottom
    // corner centres are at (r, r) in this 2r x 2r test box.
    let x = if right {
        r as f64 + dx as f64 + 0.5
    } else {
        dx as f64 + 0.5
    };
    let y = r as f64 + dy as f64 + 0.5;
    let d = decor::rounded_sdf_corners(x, y, rw, rw, (0.0, 0.0, r as f64, r as f64));
    (0.5 - d).clamp(0.0, 1.0)
}

/// Makes the corner masks of radius `r`, once per radius (`corner_masks`).
/// Both are `r`x`r` A8 pixmaps holding `round(255 * coverage)`; a failure is
/// reported and the window falls back to the CPU path.
pub(super) fn ensure_corner_mask(
    cache: &mut std::collections::HashMap<u32, super::CornerMask>,
    x: &RustConnection,
    root: Window,
    r: u32,
    a8: render::Pictformat,
) -> Result<(), AnyError> {
    if cache.contains_key(&r) {
        return Ok(());
    }
    let ru = r as usize;
    if ru == 0 || ru > 4096 {
        return Err("corner mask radius out of range".into());
    }
    let stride = ru.div_ceil(4) * 4;
    let mut left = vec![0u8; stride * ru];
    let mut right = vec![0u8; stride * ru];
    for dy in 0..ru {
        for dx in 0..ru {
            left[dy * stride + dx] = decor::mask_coverage(corner_coverage(ru, dx, dy, false));
            right[dy * stride + dx] = decor::mask_coverage(corner_coverage(ru, dx, dy, true));
        }
    }
    let m = |data: &[u8]| -> Result<
        (
            super::CopyDst,
            [x11rb::cookie::VoidCookie<'_, RustConnection>; 4],
        ),
        AnyError,
    > {
        let pixmap = x.generate_id()?;
        let cp = x.create_pixmap(8, pixmap, root, r as u16, r as u16)?;
        // PutImage needs a valid GC (None is BadGC).
        let gc = x.generate_id()?;
        let cg = x.create_gc(gc, pixmap, &x11rb::protocol::xproto::CreateGCAux::new())?;
        let pi = x.put_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            pixmap,
            gc,
            r as u16,
            r as u16,
            0,
            0,
            0,
            8,
            data,
        )?;
        x.free_gc(gc)?.ignore_error();
        let picture = x.generate_id()?;
        let cpic =
            render::create_picture(x, picture, pixmap, a8, &render::CreatePictureAux::new())?;
        Ok((super::CopyDst { pixmap, picture }, [cp, cg, pi, cpic]))
    };
    let (l, lcookies) = m(&left)?;
    let (rr, rcookies) = m(&right)?;
    // one sync: a server that cannot make A8 pictures reports it here,
    // before any content composite runs.  A sync only returns its own
    // request's error, never an earlier request's: every kept cookie is
    // checked afterwards (answered from the queue without another round
    // trip; one left unchecked would put its error in the event queue), and
    // the first error is the one returned.
    let mut failed: Option<AnyError> = x.sync().err().map(Into::into);
    for c in lcookies.into_iter().chain(rcookies) {
        if let Err(e) = c.check() {
            failed.get_or_insert(e.into());
        }
    }
    if let Some(e) = failed {
        // some of these were never made: their frees' errors are discarded
        for d in [l, rr] {
            if let Ok(c) = x.render_free_picture(d.picture) {
                c.ignore_error();
            }
            if let Ok(c) = x.free_pixmap(d.pixmap) {
                c.ignore_error();
            }
        }
        return Err(e);
    }
    cache.insert(
        r,
        super::CornerMask {
            left: Some(l),
            right: Some(rr),
        },
    );
    Ok(())
}

/// Makes the RENDER destination picture of slot `i` over its SHM bytes, once
/// after a (re)allocation.  One reply, the picture's check, answers the
/// pixmap's kept cookie too: a failed pixmap is the cause returned (its
/// picture then fails because the pixmap is missing), and nothing goes to
/// the event queue.
pub(super) fn ensure_copy_dst(
    x: &RustConnection,
    root: Window,
    b: &mut Buffers,
    i: usize,
    formats: super::CopyFormats,
) -> Result<(), AnyError> {
    if b.copy_dst[i].is_some() {
        return Ok(());
    }
    let (depth, format) = match b.format {
        wl_shm::Format::Argb8888 => (32, formats.argb),
        wl_shm::Format::Xrgb8888 => (24, formats.xrgb),
        _ => return Err("no RENDER format for this wl_shm buffer".into()),
    };
    let pixmap = x.generate_id()?;
    let made_pixmap = shm::create_pixmap(
        x,
        pixmap,
        root,
        b.width,
        b.height,
        depth,
        b.seg,
        b.slot(i) as u32,
    )?;
    let picture = x.generate_id()?;
    let made_picture =
        render::create_picture(x, picture, pixmap, format, &render::CreatePictureAux::new())?;
    let picture_made = made_picture.check();
    match (made_pixmap.check(), picture_made) {
        (Ok(()), Ok(())) => {
            b.copy_dst[i] = Some(super::CopyDst { pixmap, picture });
            Ok(())
        }
        (Err(e), _) => Err(e.into()),
        (Ok(()), Err(e)) => {
            if let Ok(c) = x.free_pixmap(pixmap) {
                c.ignore_error();
            }
            Err(e.into())
        }
    }
}

/// When `s`, a managed toplevel its odd sync counter froze before its first
/// frame, is to be placed on the desktop with an invisible first commit
/// (`FROZEN_PLACE_AFTER` from the odd value); None for a window that is not
/// frozen, has a frame or a blank already, or that mutter would not manage (an
/// override-redirect toplevel: its client places it, and it takes no focus).
/// None too for a fullscreen one, or one that asked for it: mutter paints a
/// black background behind a fullscreen Wayland window whose surface is not
/// opaque (meta-window-actor-wayland.c:538-600), so the invisible commit would
/// black out the whole monitor for the freeze, where R leaves the desktop on
/// it; it waits for its first frame. (Its transient still gets it placed: the
/// dialog must show.) One that goes fullscreen after it was placed is not
/// committed again until then (`commit_blank`, which also has the other
/// conditions: configured, not iconic, ...).
pub(super) fn place_due(s: &super::Shown) -> Option<Instant> {
    if s.frames > 0
        || s.blank.is_some()
        || s.or_toplevel
        || s.fullscreen
        || s.asked.1
        || !matches!(s.role, Role::Toplevel(_))
    {
        return None;
    }
    s.frame_sync.odd_since().map(|t| t + FROZEN_PLACE_AFTER)
}

/// Until when the invisible first commit of `s`, which its counter freezes
/// without a frame, waits for the X size its commit hold is for
/// ([`super::commithold::CommitHold::sized_by`]).
pub(super) fn sized_by(s: &super::Shown) -> Option<Instant> {
    if s.frames > 0 || !s.frame_sync.frozen() {
        return None;
    }
    s.commit_hold.sized_by((s.width, s.height))
}

/// Whether a transient's first frame waits for its parent `p` (try_paint's
/// review-F4 gate): `p` has no frame yet, and no invisible first commit
/// (`Blank`) that mutter showed or whose bound passed. The gate and the
/// poll timeout's parent step (`State::behind_a_wait`) both ask this, so the
/// two cannot drift.
pub(super) fn f4_waits(p: &super::Shown, now: Instant) -> bool {
    p.frames == 0 && !p.blank.as_ref().is_some_and(|b| b.ready(now))
}

impl State {
    /// The shared 1x1 zeroed ARGB8888 buffer of the invisible first commits
    /// (`State::blank_buffer`), made on first use: a memfd of 4 zero bytes
    /// (one transparent pixel), a pool of it, its one buffer; the pool goes
    /// at once (the buffer keeps the memory).
    fn shared_blank_buffer(&mut self) -> Result<wl_buffer::WlBuffer, AnyError> {
        if let Some(b) = &self.blank_buffer {
            return Ok(b.clone());
        }
        let shm = self.shm.clone().expect("checked at start");
        let fd = memfd(4)?;
        let pool = shm.create_pool(fd.as_fd(), 4, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            1,
            1,
            4,
            wl_shm::Format::Argb8888,
            &self.qh,
            BlankBuffer((1, 1)),
        );
        pool.destroy();
        self.blank_buffer = Some(buffer.clone());
        Ok(buffer)
    }

    /// The [`Speck`] of `p`'s first blank, mapped by the commit that follows.
    fn make_speck(&mut self, p: Window) -> Option<Speck> {
        let buffer = self.shared_blank_buffer().ok()?;
        let (compositor, subs) = (self.compositor.as_ref()?, self.subcompositor.as_ref()?);
        let parent = &self.windows.get(&p)?.surface;
        let surface = self
            .surfaces
            .create(compositor, &self.qh, Target::Shadow(p));
        // (a new subsurface is synchronized: its commits wait for the parent's)
        let sub = subs.get_subsurface(&surface, parent, &self.qh, ());
        let region = compositor.create_region(&self.qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 1, 1);
        surface.commit();
        Some(Speck { surface, sub })
    }

    /// A zero-filled (transparent) ARGB8888 buffer of `size` buffer pixels
    /// and its pool, for the invisible first commit of a surface without a
    /// viewport (no wp_viewporter: the surface is its buffer, as the first
    /// frame's will be). A fresh memfd is zeroed.
    fn own_blank_buffer(
        &self,
        size: (i32, i32),
    ) -> Result<(wl_buffer::WlBuffer, wl_shm_pool::WlShmPool), AnyError> {
        let shm = self.shm.clone().expect("checked at start");
        let (w, h) = (size.0.max(1), size.1.max(1));
        let len = usize::try_from(w)?
            .checked_mul(usize::try_from(h)?)
            .and_then(|n| n.checked_mul(4))
            .ok_or("too big")?;
        let fd = memfd(len)?;
        let pool = shm.create_pool(fd.as_fd(), i32::try_from(len)?, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            w,
            h,
            w * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            BlankBuffer((w, h)),
        );
        Ok((buffer, pool))
    }

    /// The invisible first commit ("blank") of `p`, a toplevel its sync
    /// counter froze before its first frame: mutter places, stacks, shows and
    /// focuses it as at map (what it does with an X window on R, whether or
    /// not it drew). It goes once the freeze lasts (`place_due`, v_frozenmap),
    /// or at once for its transient `child` (v_frozendialog): the child's
    /// first frame, which waits for it (`f4_waits`), is centred on it and
    /// shown in a later pass than it, and then takes the focus, as on R.
    /// Returns whether `p` has a blank after the call.
    ///
    /// Only for a toplevel that is configured, has no frame, is frozen, does
    /// not wait for its first size, for an X size its frame is made for
    /// ([`sized_by`]) or a pre-map maximise's axes, has no ack
    /// held for an X resize, and is neither iconic (R hides a minimised
    /// ancestor's transients, window.c:1815-1823: the wait is R's screen),
    /// suspended, nor an emulated game's presentation (it composes itself:
    /// it keeps the wait). A parent of `p` that has no frame and no blank
    /// on screen goes first (its own blank if it is frozen too): `p` is not
    /// committed meanwhile, as mutter could not centre it on that parent;
    /// the caller tries again on a later pass (that parent's callback or
    /// first frame wakes the loop). `depth` bounds that chain
    /// (WM_TRANSIENT_FOR loops).
    ///
    /// An existing blank is committed again only for a configure waiting
    /// for its ack (mutter resized the frozen window), a new attach size or
    /// S (the X resize that answered it, a new S, the client's own resize:
    /// on R the frozen window takes them at once, window-x11.c:2957-2981) or
    /// other size limits (`limits`: mutter reads those of a frozen window too),
    /// and not while the window is fullscreen; `at` and `shown` stay the
    /// first commit's.
    pub(super) fn commit_blank(&mut self, p: Window, child: Option<Window>, depth: usize) -> bool {
        if depth > self.windows.len() {
            return false;
        }
        let now = (self.commit_clock)();
        let scale = self.scale();
        let Some(s) = self.windows.get(&p) else {
            return false;
        };
        let had = s.blank.is_some();
        // Fullscreen since it was placed: the configure stays unacked until
        // the first frame, which acks it. Mutter paints a black background
        // over the whole monitor behind a window whose ACKED configuration is
        // fullscreen while its surface is not opaque (`place_due`), and R
        // leaves the desktop visible. A configure that ends the fullscreen
        // state is acked below, as any other.
        if had && s.fullscreen {
            return true;
        }
        if !(matches!(s.role, Role::Toplevel(_))
            && s.configured
            && s.frames == 0
            && s.frame_sync.frozen()
            && !s.first_size
            && s.first_axes.is_none()
            && !s.ack.held()
            && !s.iconic
            && !s.suspended
            && s.present.is_none())
        {
            return had;
        }
        // X is about to have another size, for which the window's frame is made
        // already (its client's new shadow, a title bar of another height):
        // with the size X has now it is a rectangle the window never has.
        // X's answer makes the window dirty, and the bound wakes the loop if
        // none comes (`commit_timeout_ms`)
        if sized_by(s).is_some_and(|until| now < until) {
            return had;
        }
        // its own parent first: one with no frame and no blank on screen has
        // no frame rect for mutter to centre `p` on
        if let Some(q) = s.parent.filter(|q| *q != p)
            && let Some(qs) = self.windows.get(&q)
            && f4_waits(qs, now)
        {
            if qs.frame_sync.frozen() {
                self.commit_blank(q, Some(p), depth + 1);
            }
            return had;
        }
        let (size, geometry) = attach_size(s, scale);
        if let Some(b) = s.blank.as_ref()
            && !s.ack.pending()
            && b.sent == (size, geometry, scale)
            && !s.limits.due(&shows(s, scale), now)
        {
            return true;
        }
        // the shared 1x1 buffer, which the viewport scales to `size`; without
        // one, a zero-filled buffer of the first frame's size, kept until
        // the size changes
        let old_own = s.blank.as_ref().and_then(|b| b.own.clone());
        let (buffer, own, replaced) = if s.viewport.is_some() {
            match self.shared_blank_buffer() {
                Ok(b) => (b, None, old_own),
                Err(e) => {
                    crate::warning!(
                        "-showwindows: can't make the invisible first commit's buffer: {e}"
                    );
                    return had;
                }
            }
        } else {
            match old_own {
                Some((b, pool)) if b.data::<BlankBuffer>().is_some_and(|d| d.0 == size) => {
                    (b.clone(), Some((b, pool)), None)
                }
                old => match self.own_blank_buffer(size) {
                    Ok((b, pool)) => (b.clone(), Some((b, pool)), old),
                    Err(e) => {
                        crate::warning!(
                            "-showwindows: can't make {p:#x}'s invisible first commit: {e}"
                        );
                        return had;
                    }
                },
            }
        };
        let bsize = buffer.data::<BlankBuffer>().map_or((1, 1), |d| d.0);
        let compositor = self.compositor.clone().expect("checked at start");
        let new_speck = if had { None } else { self.make_speck(p) };
        let Some(s) = self.windows.get_mut(&p) else {
            return had;
        };
        // The header and shadow staged for its first commit (`paint_chrome`
        // after show(), v_firstframe A4) come off: this parent commit would
        // apply them, a header and shadow around an invisible window, which
        // R never shows. (Mutter releases the staged buffers this replaces,
        // meta_wayland_surface_state_merge_into; the first frame stages
        // them again, the chrome being dirty.)
        if let Some(c) = s.chrome.as_mut()
            && c.shown
        {
            c.surface.attach(None, 0, 0);
            c.surface.commit();
            c.shadow_surface.attach(None, 0, 0);
            c.shadow_surface.commit();
            c.shown = false;
        }
        if let Some(c) = s.chrome.as_mut() {
            c.dirty = true;
            c.shadow_dirty = true;
        }
        // No input: on R the frozen frame's buffer is the 29x69 one Xwayland
        // committed before mutter froze it (measured: a click on the
        // invisible parent, title band or client area, reaches nothing and
        // leaves the dialog focused). The first frame's region comes back by
        // itself (`input_for` is None: `follow_input_region`), and the pointer
        // with it (`Speck`).
        let region = compositor.create_region(&self.qh, ());
        s.surface.set_input_region(Some(&region));
        region.destroy();
        s.input_for = None;
        let parent = Parent {
            surface: &s.surface,
            xdg: &s.xdg_surface,
            viewport: s.viewport.as_ref(),
            role: &s.role,
        };
        attach_parent(&parent, &mut s.window_geometry, &buffer, size, geometry);
        s.surface.damage_buffer(0, 0, bsize.0, bsize.1);
        let answers = s.ack.take();
        if let Some(serial) = answers {
            s.xdg_surface.ack_configure(serial);
        }
        let shows = shows(s, scale);
        send_limits(&s.role, &mut s.limits, &shows, now);
        s.surface.frame(&self.qh, BlankShown(p));
        // fenced as a content commit (try_paint's tail): a new S or window
        // geometry, or an answered configure (livescale.rs)
        if let Some(fence) = s
            .scales
            .commit(scale, (geometry.2, geometry.3), answers.is_some())
        {
            let showing = s.scales.generation();
            self.wl_display.sync(
                &self.qh,
                Fence {
                    window: p,
                    showing,
                    fence,
                },
            );
        }
        s.surface.commit();
        let (at, shown, speck) = s
            .blank
            .take()
            .map_or((now, false, new_speck), |b| (b.at, b.shown, b.speck));
        s.blank = Some(Blank {
            at,
            shown,
            sent: (size, geometry, scale),
            own,
            speck,
        });
        if let Some((b, pool)) = replaced {
            b.destroy();
            pool.destroy();
        }
        if had {
            crate::vlog!(
                "-showwindows: {p:#x}'s invisible first commit again ({}x{} logical, geometry {geometry:?}, S = {scale}, ack {answers:?})",
                size.0,
                size.1
            );
        } else {
            let child = child.map_or_else(String::new, |c| format!(" for its transient {c:#x}"));
            crate::log!(
                "-showwindows: {p:#x} is frozen by its sync counter before its first frame: placed on the desktop with an invisible first commit{child}, as mutter places, stacks and focuses it at map"
            );
        }
        true
    }

    /// The header subsurface of a framed window: above the content, at the
    /// visible frame's origin `(left margin, top margin)` — exactly as wide
    /// as the content, like a native Adwaita header (the margins around it
    /// stay the parent's, for resizing).
    pub(super) fn make_chrome(
        &self,
        w: Window,
        parent: &wl_surface::WlSurface,
        qh: &QueueHandle<State>,
        frame: decor::FrameGeom,
        decision: decor::Decision,
        content: (u16, u16),
    ) -> Option<Chrome> {
        let sub = self.subcompositor.as_ref()?;
        let compositor = self.compositor.as_ref()?;
        let surface = self.surfaces.create(compositor, qh, Target::Header(w));
        let subsurface = sub.get_subsurface(&surface, parent, qh, ());
        let (hx, hy) = frame.frame_origin();
        subsurface.set_position(hx, hy);
        // The header is synchronized: its state applies with the parent's
        // commit, so the header, the shadow and the content go out together
        // (one frame, one size). Its own commit only stages that state.
        subsurface.set_sync();
        // a new sub-surface is already at the top of the stack (above the
        // parent); `place_above(parent)` is not portable across mutter
        // versions and put it under the parent on GNOME 50.1
        // The header is outside the xdg window geometry (content only); say
        // explicitly that the whole header band takes input, or the
        // compositor clips it to the window geometry.  wl_region is in the
        // header surface's logical coordinates: the header is the content
        // wide, so its region is the content width (the side margins are
        // outside it — the parent takes their input, for resizing).
        let lw = i32::from(content_logical(i32::from(content.0), 1, self.scale()).0);
        let overlap = header_overlap(self.desktop_scale());
        let region = compositor.create_region(qh, ());
        region.add(0, 0, lw, frame.header.max(0) + overlap);
        surface.set_input_region(Some(&region));
        region.destroy();
        // the header is painted into an X-pixel buffer at buffer scale S
        // (sharp at 2x); its viewport destination is the logical header size
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, qh, ()));
        if let Some(v) = viewport.as_ref() {
            v.set_destination(lw, frame.header.max(1) + overlap);
        }
        // The drop shadow is its own surface *below* the parent: it extends
        // SHADOW_PAD px outside the surface box, which is visual only (an
        // empty input region: mutter picks a surface by its box and input
        // region, never by the window geometry, so the parent's margins take
        // the pointer and the shadow beyond them is click-through, as R's
        // frame shadow beyond its input region is).  It is painted once per
        // size/focus/scheme change, never per frame.
        let shadow_surface = self.surfaces.create(compositor, qh, Target::Shadow(w));
        let shadow_subsurface = sub.get_subsurface(&shadow_surface, parent, qh, ());
        shadow_subsurface.set_position(-decor::SHADOW_PAD, -decor::SHADOW_PAD);
        shadow_subsurface.set_sync();
        shadow_subsurface.place_below(parent);
        let empty = compositor.create_region(qh, ());
        shadow_surface.set_input_region(Some(&empty));
        empty.destroy();
        let shadow_viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&shadow_surface, qh, ()));
        Some(Chrome {
            surface,
            subsurface,
            viewport,
            shadow_surface,
            shadow_subsurface,
            shadow_viewport,
            state: decor::HeaderState {
                title: self.title(w),
                // backdrop until the compositor's first configure says the
                // window is activated (`configure_states`)
                active: false,
                dark: self.dark,
                yaru: self.yaru,
                layout: self.button_layout.shown(&decision),
                hover: None,
                pressed: None,
                font: Some(self.title_desc.clone()),
                text_scale: self.text_scale,
                tiles: frame.tiles,
                maximized: false,
                height: frame.header,
            },
            frame,
            buffers: None,
            shadow_buffers: None,
            dirty: true,
            shadow_dirty: true,
            shown: false,
            input_size: (lw, frame.header.max(0) + overlap),
        })
    }

    /// Paints the dirty chrome (header and shadow) into its own buffers and
    /// commits their synchronized subsurfaces, which only stages the state:
    /// the caller's parent commit applies it. Returns whether anything was
    /// staged.
    pub(super) fn paint_chrome(&mut self, w: Window) -> bool {
        let Some(painter) = self.decor.as_ref() else {
            return false;
        };
        let shm = self.shm.clone().expect("checked at start");
        let qh = self.qh.clone();
        let (dirty, shadow_dirty) = match self.windows.get(&w).and_then(|s| s.chrome.as_ref()) {
            Some(c) => (c.dirty, c.shadow_dirty),
            None => return false,
        };
        if !dirty && !shadow_dirty {
            return false;
        }
        // A fullscreen or unframed window has no header (GNOME's own
        // Xwayland has no title bar on a fullscreen X11 window): it stays
        // detached, and `update_header` attaches it once the state ends.
        // Its resize's ConfigureNotify marks the chrome dirty, so this check
        // is what keeps it off.  A maximised window keeps it (square).
        if self
            .windows
            .get(&w)
            .is_some_and(|s| s.fullscreen || !s.frame.is_framed())
        {
            return false;
        }
        if !dirty {
            // only the shadow changed (focus, scheme, size): no title repaint
            return self.paint_shadow(w);
        }
        #[cfg(test)]
        if let Some(surface) = self
            .windows
            .get(&w)
            .map(|s| wayland_client::Proxy::id(&s.surface).protocol_id())
            && let Some(hook) = self.on_chrome_paint.as_mut()
        {
            hook(w, surface);
        }
        let scale = self.scale();
        let overlap = header_overlap(self.desktop_scale());
        let Some(s) = self.windows.get_mut(&w) else {
            return false;
        };
        let Some(c) = s.chrome.as_mut() else {
            return false;
        };
        // HeaderBuffers are X pixels, painted at buffer scale S: the header
        // is the content wide (make_chrome), so its buffer is the content's
        // X size, and its height the header's (plus the fractional-scale
        // overlap row).
        let (width, height) = header_buffer_size((s.width, s.height), c.frame, scale, overlap);
        let realloc = c
            .buffers
            .as_ref()
            .is_none_or(|b| (b.width, b.height) != (width, height));
        if realloc {
            let now = Instant::now();
            let mut replace = c.buffers.is_none();
            if let Some(b) = c.buffers.as_mut() {
                match b.reload(&qh, w, width, height, false, now) {
                    Ok(keep) => replace = !keep,
                    Err(e) => {
                        crate::vlog!("-showwindows: can't resize {w:#x}'s header pool: {e}");
                        return false;
                    }
                }
            }
            if replace {
                if let Some(b) = c.buffers.take() {
                    for buf in &b.buffers {
                        buf.destroy();
                    }
                    b.pool.destroy();
                }
                match header_buffers(&shm, &qh, w, width, height) {
                    Ok(b) => c.buffers = Some(b),
                    Err(e) => {
                        crate::vlog!("-showwindows: can't allocate {w:#x}'s header: {e}");
                        return false;
                    }
                }
            }
        }
        let Some(b) = c.buffers.as_mut() else {
            return false;
        };
        let Some(i) = (0..2).find(|&i| !b.busy[i]) else {
            return false;
        };
        // The buffer `i` is the one attached below, at its own offset in the
        // pool (`header_buffers`): paint that slice, not the pool's start.
        let slot = b.slot(i);
        let size = b.capacity;
        // SAFETY: `map` is the mmap of `len` bytes made by `header_buffers`,
        // and `i < 2`, so the slice is inside it.
        let pixels = unsafe { std::slice::from_raw_parts_mut(b.map.add(slot), size) };
        painter.paint(pixels, width, height, b.stride, &c.state);
        clear_padding(
            &mut pixels[..b.stride * usize::from(height)],
            b.stride,
            width,
            height,
            s.width,
            height,
        );
        // the header the bridge painted must stay premultiplied
        // (wl_shm ARGB8888: r, g, b at most the alpha)
        decor::debug_assert_premultiplied(&pixels[..b.stride * usize::from(b.height)]);
        // the logical header size (width / S, header px)
        let lw = logical_x(i32::from(width), 1, scale).0;
        if let Some(v) = c.viewport.as_ref() {
            v.set_destination(lw, c.frame.header.max(1) + overlap);
        }
        let input = (lw, c.frame.header.max(0) + overlap);
        if input != c.input_size
            && let Some(compositor) = self.compositor.as_ref()
        {
            // the whole header band takes input (make_chrome), at its size
            // now: a region narrower than the header left its right end
            // (the close button) without input after a change of S or a
            // resize, and one shorter than it its lower rows after a font
            // change made the header taller (`reheader`)
            let region = compositor.create_region(&qh, ());
            region.add(0, 0, input.0, input.1);
            c.surface.set_input_region(Some(&region));
            region.destroy();
            c.input_size = input;
        }
        c.surface.attach(Some(&b.buffers[i]), 0, 0);
        c.surface
            .damage_buffer(0, 0, i32::from(width), i32::from(height));
        c.surface.commit();
        b.busy[i] = true;
        c.dirty = false;
        c.shown = true;
        crate::vlog!(
            "-showwindows: {w:#x} header painted into buffer {i} ({}x{})",
            width,
            height
        );
        if let Some(t) = self.title_changed_at.take() {
            crate::vlog!(
                "-showwindows: {w:#x} header repainted {} ms after its title changed",
                t.elapsed().as_millis()
            );
        }
        self.paint_shadow(w);
        true
    }

    /// A header-only change (hover, title, focus, settings): paints the
    /// chrome and commits the parent so the synchronized subsurfaces go out
    /// with it. It never acks a configure: the commit is not the answer to
    /// one (the next content commit in `try_paint` carries the ack).
    pub(super) fn paint_header(&mut self, w: Window) {
        // A content repaint is pending: `try_paint` stages the chrome and
        // commits it with the content, so a resize's new header size cannot
        // go out ahead of the old content (the content's frame throttle may
        // hold that commit for a frame). A suspended window commits nothing:
        // its chrome waits for the release (`try_paint` stages it then).
        // Nor before its first frame, which stages the chrome: a frameless
        // window is dirty anyway, but one whose first copy failed after
        // `dirty` was cleared must not get a header around its invisible
        // first commit (v_frozendialog), R showing nothing of it there
        if self
            .windows
            .get(&w)
            .is_none_or(|s| s.dirty || s.suspended || s.frames == 0)
        {
            return;
        }
        if self.paint_chrome(w)
            && let Some(s) = self.windows.get(&w)
        {
            s.surface.commit();
        }
    }

    /// Paints the window's drop shadow once per size/focus/scheme change into
    /// its own subsurface below the parent (never per client frame).  A
    /// tiled window keeps it: its shape follows the visible edge, whose
    /// tiled sides have no margin (a native tiled window's shadow is clipped
    /// by the screen edge the same way).
    fn paint_shadow(&mut self, w: Window) -> bool {
        let shm = self.shm.clone().expect("checked at start");
        let qh = self.qh.clone();
        let radius = self.decor_metrics().radius;
        let scale = self.scale();
        let Some(s) = self.windows.get_mut(&w) else {
            return false;
        };
        if s.maximized || s.fullscreen || !s.frame.is_framed() {
            return false;
        }
        let frame = s.frame;
        // The shadow is painted in X pixels and, with a viewport, shown at
        // its logical size: the surface box's integer cover plus the logical
        // pad, times S (exactly the destination times S).  Without a
        // viewporter it stays the old 1x logical buffer.
        let (sw, sh) = surface_x(s.frame, (s.width, s.height), scale);
        let (lw, lh) = logical_x(i32::from(sw), i32::from(sh), scale);
        let physical = s
            .chrome
            .as_ref()
            .is_some_and(|c| c.shadow_viewport.is_some());
        let (width, height, dest, geom, radius) = if physical {
            let pad = decor::SHADOW_PAD.max(0);
            let (dw, dh) = (lw.saturating_add(2 * pad), lh.saturating_add(2 * pad));
            (
                u16::try_from(dw.saturating_mul(scale as i32)).unwrap_or(u16::MAX),
                u16::try_from(dh.saturating_mul(scale as i32)).unwrap_or(u16::MAX),
                (dw, dh),
                frame_x(frame, scale),
                radius * f64::from(scale),
            )
        } else {
            let (w, h) = decor::shadow_size((
                u16::try_from(lw).unwrap_or(u16::MAX),
                u16::try_from(lh).unwrap_or(u16::MAX),
            ));
            (w, h, (i32::from(w), i32::from(h)), frame, radius)
        };
        let Some(c) = s.chrome.as_mut() else {
            return false;
        };
        if !c.shadow_dirty {
            return false;
        }
        let realloc = c
            .shadow_buffers
            .as_ref()
            .is_none_or(|b| (b.width, b.height) != (width, height));
        if realloc {
            let now = Instant::now();
            let mut replace = c.shadow_buffers.is_none();
            if let Some(b) = c.shadow_buffers.as_mut() {
                match b.reload(&qh, w, width, height, true, now) {
                    Ok(keep) => replace = !keep,
                    Err(e) => {
                        crate::vlog!("-showwindows: can't resize {w:#x}'s shadow pool: {e}");
                        return false;
                    }
                }
            }
            if replace {
                c.drop_shadow_buffers();
                match shadow_buffers(&shm, &qh, w, width, height) {
                    Ok(b) => c.shadow_buffers = Some(b),
                    Err(e) => {
                        crate::vlog!("-showwindows: can't allocate {w:#x}'s shadow: {e}");
                        return false;
                    }
                }
            }
        }
        let active = c.state.active;
        let Some(b) = c.shadow_buffers.as_mut() else {
            return false;
        };
        // A buffer already holding this focus state (of this size: the
        // buffers are reallocated on a size change) is attached as it is: a
        // focus change costs no paint.  The compositor may still hold it;
        // reading it is fine, only a paint writes.
        let cached = (0..2).find(|&j| b.painted[j] == Some(active));
        let i = match cached {
            Some(j) => j,
            None => {
                let Some(i) = (0..2).find(|&i| !b.busy[i]) else {
                    return false;
                };
                // the buffer `i` attached below, at its own offset (as the header)
                let slot = b.slot(i);
                let size = b.capacity;
                // SAFETY: `map` is the mmap of `len` bytes made by `shadow_buffers`,
                // and `i < 2`, so the slice is inside it.
                let pixels = unsafe { std::slice::from_raw_parts_mut(b.map.add(slot), size) };
                if c.shadow_viewport.is_some() {
                    decor::paint_shadow_scaled(
                        pixels, width, height, b.stride, active, geom, radius, scale,
                    );
                } else {
                    decor::paint_shadow(pixels, width, height, b.stride, active, geom, radius);
                }
                // the shadow the bridge painted must stay premultiplied
                // (wl_shm ARGB8888: r, g, b at most the alpha)
                decor::debug_assert_premultiplied(&pixels[..b.stride * usize::from(b.height)]);
                b.painted[i] = Some(active);
                i
            }
        };
        if let Some(v) = c.shadow_viewport.as_ref() {
            v.set_destination(dest.0, dest.1);
        }
        c.shadow_surface.attach(Some(&b.buffers[i]), 0, 0);
        c.shadow_surface
            .damage_buffer(0, 0, i32::from(width), i32::from(height));
        c.shadow_surface.commit();
        // (a re-attach takes a release too: the flag follows the compositor)
        b.busy[i] = true;
        c.shadow_dirty = false;
        let what = if active { "active" } else { "backdrop" };
        if cached.is_some() {
            crate::vlog!(
                "-showwindows: {w:#x} shadow re-attached from buffer {i} ({}x{}, {what})",
                width,
                height
            );
        } else {
            crate::vlog!(
                "-showwindows: {w:#x} shadow painted into buffer {i} ({}x{}, {what})",
                width,
                height
            );
        }
        true
    }

    /// Shows or hides the header with the compositor's fullscreen state
    /// (GNOME's own Xwayland has no title bar on a fullscreen X11 window; the
    /// geometry is the content then), and follows a tiling or maximised
    /// change: the header moves in over the dropped margin and its top
    /// corners square, the shadow follows the new visible edge.  A maximised
    /// window keeps its header (square, every edge tiled) and has no shadow,
    /// as on GNOME's own Xwayland.
    pub(super) fn update_header(&mut self, w: Window) {
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let Some(c) = s.chrome.as_mut() else {
            return;
        };
        let want = !s.fullscreen && s.frame.is_framed();
        let shadow = want && !s.maximized;
        // the header sits at the visible frame's origin (the current left and
        // top margins, 0 on a tiled edge) and squares the corners that touch
        // a tiled edge; a maximised one draws the restore glyph
        let (hx, hy) = s.frame.frame_origin();
        c.subsurface.set_position(hx, hy);
        if c.state.tiles != s.frame.tiles {
            c.state.tiles = s.frame.tiles;
            c.dirty = true;
        }
        if c.state.maximized != s.maximized {
            c.state.maximized = s.maximized;
            c.dirty = true;
        }
        crate::vlog!(
            "-showwindows: {w:#x} header want {want}, shown {}, maximized {} fullscreen {} tiles {}",
            c.shown,
            s.maximized,
            s.fullscreen,
            s.frame.tiles
        );
        if want && !c.shown {
            c.drop_buffers();
            c.dirty = true;
            c.shadow_dirty = true;
        } else if !want && c.shown {
            c.surface.attach(None, 0, 0);
            c.surface.commit();
            c.shadow_surface.attach(None, 0, 0);
            c.shadow_surface.commit();
            c.shown = false;
            c.drop_buffers();
        }
        // The shadow stays with the header (a tiled window's shadow hugs
        // its visible edge, whose tiled sides have no margin).
        if !shadow {
            if c.shadow_buffers.is_some() {
                c.shadow_surface.attach(None, 0, 0);
                c.shadow_surface.commit();
                c.drop_shadow_buffers();
            }
            c.shadow_dirty = false;
        } else if c.shadow_buffers.is_none() || c.shadow_dirty {
            c.shadow_dirty = true;
        }
        // The window geometry follows the surface (the visible frame while
        // the header is drawn, content while maximised/fullscreen, because
        // `s.frame` is NONE there and the buffer is content-sized).  It is
        // not sent here but by `try_paint`, with the commit of the buffer
        // it describes (`geometry_update`): the state change that brought
        // us here marked the window dirty.  Do not commit here either: an
        // empty commit consumes the pending xdg_surface.ack_configure, and
        // mutter then never matches the ack to its configure.  The
        // configure stays pending, and when a maximise comes `save_rect`
        // takes the saved rectangle from that stale configure (which has
        // no position, so x/y stay 0): a decorated window unmaximised to
        // the work-area origin instead of where it was.  The buffer commit
        // in `try_paint` carries the ack instead.
        self.paint_header(w);
    }

    /// A title bar height change (v_ssdheader): GNOME's own X11 frame is
    /// `max(37, max(30, L) + 7)` px high for its title line L, which follows
    /// the system font, the text scaling and the title itself
    /// (`header_height_for`). `w`'s header takes the height its title needs
    /// now (H'), and the window follows as mutter's frame does (measured on
    /// GNOME 50.1): the content is the frame it should have (`frame_target`:
    /// the last size the desktop or the client gave X, a configure in flight
    /// included, never one a reheader made) less the new title bar,
    /// constrained by the client's size hints (`constrain_height`: no height
    /// increments and no maximum for a window maximised vertically, tiled
    /// side by side or VERT; `constrain_aspect`: both dimensions of a free
    /// window with an aspect ratio; a maximised window by none: its frame is
    /// the work area). A free window keeps its visible frame and its content
    /// gains or loses the difference; a window the hints pin (fixed size, at its
    /// minimum, resize increments) keeps or snaps its content and the visible
    /// frame follows it, its top kept. Either way the content moves down by
    /// the difference. Called at the end of `show` (a title that needs
    /// another height than the empty one), after a title change, and for
    /// every framed window when the font settings change; never from
    /// `configure_states`.
    pub(super) fn reheader(&mut self, w: Window) {
        let Some(title) = self
            .windows
            .get(&w)
            .and_then(|s| s.chrome.as_ref())
            .map(|c| c.state.title.clone())
        else {
            return;
        };
        let new = self.header_height_for(&title);
        let scale = self.scale();
        let hints = self.normal_hints(w);
        let synced = self.synced_toplevel(w);
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let Some(c) = s.chrome.as_mut() else {
            return;
        };
        let old = c.frame.header;
        if new == old {
            return;
        }
        let d = new - old;
        // everything that holds the header follows: the chrome's frame (the
        // restore and maximised frames are made from it), the painted
        // header (its controls are centred in it; its buffers, viewport and
        // input region follow its size at the next paint), the shown frame
        c.frame.header = new;
        c.state.height = new;
        c.dirty = true;
        c.shadow_dirty = true;
        let old_frame = s.frame;
        if s.frame.is_framed() {
            s.frame.header = new;
        }
        let new_frame = s.frame;
        crate::log!(
            "-showwindows: {w:#x}'s title bar is {new} logical px now ({old} before: the title line follows the font and the title)"
        );
        // the desktop's rectangle is kept in content coordinates: re-express
        // it in the new frame (the desktop surface is the same until the
        // next commit), as `configure_states` does when the frame changes
        if old_frame != new_frame
            && let Some(sync) = self.sync.as_mut()
            && let Some(desk) = sync.geo.desk(w)
        {
            let (vx, vy, vw, vh) = old_frame.window_rect(desk.x, desk.y, desk.w, desk.h);
            let (cx, cy, cw, ch) = new_frame.window_content_rect(vx, vy, vw, vh);
            sync.geo
                .reframe_desk(w, super::winsync::Rect::new(cx, cy, cw, ch));
        }
        // (the toplevel's size limits carry the header, with the commit that
        // has it: `limits`)
        // a fullscreen (or unframed) window has no title bar: its extents
        // stay 0,0,0,0, and the new height applies when it leaves
        // fullscreen. Its limits have it before that (`shows`), so it
        // commits though nothing else of it changed
        if !new_frame.is_framed() {
            let now = (self.commit_clock)();
            if let Some(s) = self.windows.get_mut(&w)
                && s.limits.due(&shows(s, scale), now)
            {
                s.dirty = true;
            }
            self.publish_frame_extents(w);
            return;
        }
        let Some(s) = self.windows.get_mut(&w) else {
            return;
        };
        let sc = i32::try_from(scale).unwrap_or(1).max(1);
        let viewport = s.viewport.is_some();
        let (xw, xh) = s.x_size();
        // the frame the window has now (logical): the size the bridge last
        // told X (`x_size`) under the old title bar, not the geometry last
        // committed. A configure of the compositor's that was worked (X
        // resized) but not committed yet, its commit held for the client's
        // draw, is in it: the font change that changes the title bar resizes
        // GNOME's top bar too, and mutter re-sizes every maximised and tiled
        // window in the same instant (B1). The target it re-derives from: a
        // size of the reheader's own making (`reheaded`, computed the same
        // way) keeps the target it was made from
        let now_size = {
            let g = frame_geometry(old_frame, (xw, xh), viewport, scale);
            (g.2, g.3)
        };
        let target = match (s.reheaded, s.frame_target) {
            (Some(r), Some(t)) if r == now_size => t,
            _ => now_size,
        };
        s.frame_target = Some(target);
        // the X content (outer, border included) the target frame holds
        // under the new title bar, constrained by the client's hints as
        // mutter constrains its client under its frame. A window maximised
        // vertically (both TILED_TOP and TILED_BOTTOM: maximised, tiled side
        // by side, or VERT only; `update_edge_constraints` sets exactly these
        // for a vertical maximise) gets no height increments and no maximum
        // height (constraints.c:1507-1526 and 1600-1604), only its minimum;
        // a HORZ-only window (TILED_LEFT + TILED_RIGHT) is not tiled side by
        // side and keeps its height increments (only its width's are
        // ignored). A fully maximised window takes the configured size as
        // it is: xdg-shell's maximized state must be obeyed exactly
        let border = i32::from(s.border);
        let want = (target.1 * sc - new * sc - 2 * border).max(1);
        let vertical = decor::TILE_TOP | decor::TILE_BOTTOM;
        let vertically_maximised = s.maximized || s.tiles & vertical == vertical;
        // an aspect-ratio window moves its width too (v_ssdheader M3):
        // mutter's `constrain_aspect_ratio` applies whenever the window is
        // not fully maximised, not fullscreen and not tiled side by side,
        // and the request is no move (constraints.c:1645-1654); a window
        // maximised in one direction only is not handled here (mutter holds
        // it to its ratio too: a follow-up). A reheader is no drag, so the
        // gravity is never a side one. It takes both dimensions to the
        // closest point of the aspect line and the grid snaps them again;
        // the entry is the size the desktop or the client gave (the target,
        // what mutter replays from its unconstrained rect), so the width
        // follows the frame it should have, not the one it has
        let sides = decor::TILE_LEFT | decor::TILE_RIGHT;
        let aspect = if vertically_maximised || s.tiles & sides != 0 {
            None
        } else {
            let want = ((target.0 * sc - 2 * border).max(1), want);
            super::constrain_aspect(&hints, want, want, sc, super::Dragged::Corner)
        };
        let (inner_w, inner) = match aspect {
            Some((aw, ah)) => (Some(aw), ah),
            None if s.maximized => (None, want),
            None => (
                None,
                super::constrain_height(&hints, want, vertically_maximised),
            ),
        };
        let outer_h = u16::try_from(inner + 2 * border).unwrap_or(u16::MAX);
        let outer_w = inner_w.map_or(xw, |iw| u16::try_from(iw + 2 * border).unwrap_or(u16::MAX));
        let new_y = i32::from(s.at.1) + d * sc;
        let g = frame_geometry(new_frame, (outer_w, outer_h), viewport, scale);
        s.reheaded = Some((g.2, g.3));
        crate::vlog!(
            "-showwindows: {w:#x} reheader: frame {}x{} logical, content {xw}x{xh} -> {outer_w}x{outer_h} X at y {new_y}",
            target.0,
            target.1
        );
        let at = s.at;
        let mut aux = ConfigureWindowAux::new()
            .y(new_y)
            .height(u32::try_from(inner).unwrap_or(1));
        // (inside the border, as the height)
        if let Some(iw) = inner_w.filter(|_| outer_w != xw) {
            aux = aux.width(u32::try_from(iw).unwrap_or(1));
        }
        let seq = self
            .x
            .configure_window(w, &aux)
            .ok()
            .map(|cookie| cookie.sequence_number());
        let now = (self.commit_clock)();
        if let Some(s) = self.windows.get_mut(&w) {
            if let Some(seq) = seq {
                s.resized = Some(((outer_w, outer_h), seq));
                // X has the new position from this request on: a configure
                // of the compositor's worked before its ConfigureNotify (the
                // top bar's own change of a font change, for a maximised
                // window) registers its resize at it, or that resize's
                // ConfigureNotify would read as the client moving itself
                if let Ok(y) = i16::try_from(new_y) {
                    s.at.1 = y;
                }
            }
            // a new X size waits for the client's draw at it; a window whose
            // content keeps its size only moves, which asks it for nothing
            // (v_retile's rule), so its commit goes at once
            if outer_h != xh || outer_w != xw {
                let first = s.frames == 0;
                s.commit_hold.hold((outer_w, outer_h), now, first);
            }
            s.dirty = true;
        }
        // the bridge's own resize: its ConfigureNotify is not the client's
        // move or resize (as `configure_size` registers its ConfigureWindow)
        if synced
            && let Some(seq) = seq
            && let Some(sync) = self.sync.as_mut()
            && !sync.geo.pending(w)
        {
            let r = super::winsync::Rect::new(
                i32::from(at.0),
                new_y,
                i32::from(outer_w),
                i32::from(outer_h),
            );
            sync.geo.x_sent(w, r, seq);
        }
        self.publish_frame_extents(w);
    }

    pub(super) fn try_paint(&mut self, w: Window) -> Result<(), AnyError> {
        let paint_started = Instant::now();
        // the compositor does not show it (`suspended`, xdg-shell v6): no X
        // pixels are copied and no frame (nor its callback) goes out; the
        // damage stays in `damage_rects` for the frame after the release
        if self.windows.get(&w).is_some_and(|s| s.suspended) {
            return Ok(());
        }
        // its sync counter freezes it (`framesync`): an odd extended value
        // (a frame being drawn, with no time limit) or a request not answered
        // yet (bounded at 1 s). One an odd value froze before its first frame
        // is placed on the desktop with an invisible first commit once that
        // lasts (`place_due`: a window that thaws before is not touched), as
        // mutter places it at map; one placed so (or for its transient,
        // v_frozendialog) commits that again when what it shows changed: a
        // configure to ack, a resize of X, a new S (`commit_blank` decides)
        if let Some(s) = self.windows.get(&w)
            && s.frame_sync.frozen()
        {
            let placed = s.frames == 0 && s.blank.is_some();
            if placed || place_due(s).is_some_and(|due| (self.commit_clock)() >= due) {
                self.commit_blank(w, None, 0);
            }
            return Ok(());
        }
        // a resize or a frame change: the input region follows the surface
        // box this frame commits
        self.follow_input_region(w);
        let shm_global = self.shm.clone().expect("checked at start");
        let compositor = self.compositor.clone();
        let feedback = self.presentation.clone();
        let feedback_stats = self.present_stats;
        // a transient child's first frame waits for its parent's, so the
        // compositor can place it on the parent (review F4). A parent frozen
        // by its sync counter before its first frame gets an invisible first
        // commit (v_frozendialog), as mutter places an X window at map
        // whether or not it drew; the child goes once that is on screen
        // (its frame callback, or the 50 ms bound: `f4_waits`)
        let f4_now = (self.commit_clock)();
        if let Some(s) = self.windows.get(&w)
            && s.frames == 0
            && let Some(p) = s.parent
            && let Some(ps) = self.windows.get(&p)
            && ps.frames == 0
        {
            if ps.frame_sync.frozen() && ps.blank.is_none() {
                self.commit_blank(p, Some(w), 0);
            }
            if self.windows.get(&p).is_some_and(|ps| f4_waits(ps, f4_now)) {
                return Ok(());
            }
        }
        // a first frame that waits for the size the first configure gave the
        // X window (`Shown::first_size`): within the turn that resized X
        // (`first_frames_sized` ends it before the poll timeout is taken), so
        // the hold's bound needs no skip for it (`behind_a_wait`)
        if self
            .windows
            .get(&w)
            .is_some_and(|s| s.frames == 0 && s.first_size)
        {
            return Ok(());
        }
        // E10: a pre-map one-axis maximise's first frame waits for the
        // compositor's configure that carries its axis (`configure_states`),
        // so the client's own size is never painted first; a request's also
        // ends at the extension's answer plus one roundtrip (`AxesMark`). The
        // wait is bounded: `axes_due` ends it at FIRST_AXES_HOLD (the window
        // is then shown as it is, and says so once). It can outlast the first
        // frame's hold, whose expired bound the poll timeout skips meanwhile
        // (`behind_a_wait`)
        if self
            .windows
            .get(&w)
            .is_some_and(|s| s.frames == 0 && s.first_axes.is_some())
        {
            return Ok(());
        }
        // X is being resized for a configure: the commit that answers it
        // waits for X's answer (configack.rs), which comes within this
        // main-loop turn, or, for a held drag step that a thawing write sent
        // after that turn's roundtrip (`framesync_alarm`), with the step's
        // ConfigureNotify, which wakes the loop; one now would answer it
        // with the old size
        if self.windows.get(&w).is_some_and(|s| s.ack.held()) {
            return Ok(());
        }
        // A configure that resizes X (or a state before the first frame)
        // holds the content until X has the size it asked for and the client
        // has drawn since (or the hold's bound passes): the old X size in the
        // new frame is neither rectangle.
        let now = (self.commit_clock)();
        if let Some(s) = self.windows.get_mut(&w)
            && s.commit_hold.blocked(now, (s.width, s.height))
        {
            return Ok(());
        }
        let scale_now = self.scale();
        let realloc = self.windows.get(&w).is_some_and(|s| {
            let (surf_w, surf_h) = self.surface_x(s.frame, (s.width, s.height));
            // a presented game's buffers are the emulated monitor (its own
            // CPU/GPU path, below), not padded here: that path composes and
            // attaches monitor-sized frames itself
            let (sw, sh) = buffer_x(
                s.viewport.is_some() && s.present.is_none(),
                i32::from(surf_w),
                i32::from(surf_h),
                scale_now,
            );
            let (sw, sh) = (
                u16::try_from(sw).unwrap_or(u16::MAX),
                u16::try_from(sh).unwrap_or(u16::MAX),
            );
            let padded = (sw, sh) != (surf_w, surf_h);
            let format = buffer_format(s.frame.is_framed(), s.depth, padded, s.shape.is_some());
            s.configured
                && s.dirty
                && s.buffers
                    .as_ref()
                    .is_none_or(|b| (b.width, b.height) != (sw, sh) || b.format != format)
        });
        if realloc {
            // (re)allocate for the current surface size (content + frame)
            let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
            let qh = self.qh.clone();
            let x = &self.x;
            let decor_radius = self.decor.as_ref().map_or(12.0, |p| p.metrics().radius);
            let s = self.windows.get_mut(&w).expect("checked");
            let (cw, ch) = (s.width, s.height);
            let (surf_w, surf_h) = surface_x(s.frame, (cw, ch), scale as u32);
            let (width, height) = buffer_x(
                s.viewport.is_some() && s.present.is_none(),
                i32::from(surf_w),
                i32::from(surf_h),
                scale as u32,
            );
            let (width, height) = (
                u16::try_from(width).unwrap_or(u16::MAX),
                u16::try_from(height).unwrap_or(u16::MAX),
            );
            let padded = width != surf_w || height != surf_h;
            let frame = frame_bytes(width, height).ok_or("too big")?;
            // a framed parent has transparent margins, so it needs alpha;
            // the content is made opaque below for depth-24 clients.  An
            // unframed depth-24 buffer that padding made larger has
            // transparent padding, which XRGB8888 cannot express: it becomes
            // ARGB8888 with an opaque region over the content's integer cover.
            // A shaped window needs alpha for the pixels outside its
            // bounding shape too, whatever its depth.
            let format = buffer_format(s.frame.is_framed(), s.depth, padded, s.shape.is_some());
            // RENDER or CPU is chosen per window, here and at a content
            // change inside these buffers (below)
            let render = render_choice(
                self.copy_formats,
                self.root,
                w,
                s,
                scale as u32,
                decor_radius,
            );
            let now = Instant::now();
            let replace = s.buffers.as_mut().is_some_and(|b| b.shrink_due(frame, now));
            if replace {
                // the window stayed smaller than the pool: let it go (a
                // wl_shm pool may only grow in place)
                if let Some(mut b) = s.buffers.take() {
                    super::free_copy_dst(x, &mut b);
                    let _ = shm::detach(x, b.seg);
                    for buf in &b.buffers {
                        buf.destroy();
                    }
                    b.pool.destroy();
                }
            }
            if let Some(b) = s.buffers.as_mut() {
                // A size step inside the pool's headroom only makes new
                // buffers at its two fixed slots: no memfd, mmap, X SHM
                // attach or wl_shm pool.  The X segment is re-attached when
                // the file grows (the server keeps the size it saw).
                if frame > b.capacity {
                    grow_content_pool(b, x, frame)?;
                }
                // the new buffers may be bigger or use another format: drop
                // the slot pictures before the buffers they describe
                super::free_copy_dst(x, b);
                for buf in &b.buffers {
                    buf.destroy();
                }
                let base = b.base;
                let capacity = b.capacity;
                let pool = &b.pool;
                let mk = |i: usize| {
                    pool.create_buffer(
                        (base + capacity * i) as i32,
                        width as i32,
                        height as i32,
                        width as i32 * 4,
                        format,
                        &qh,
                        (w, i),
                    )
                };
                b.buffers = [mk(0), mk(1)];
                b.busy = [false; 2];
                b.width = width;
                b.height = height;
                b.format = format;
                b.frame = frame;
                // a reused slot may still hold a bigger old frame: clear it
                // before the GetImage writes the new one
                b.cleared = [false; 2];
                b.ready = [false; 2];
                b.last_slot = None;
                b.pending = [Vec::new(), Vec::new()];
                b.render = render;
                b.copy_dst = [None; 2];
                b.content = ((cw, ch), s.frame);
                b.whole_damage = false;
            } else {
                let capacity = pool_capacity(frame);
                // two buffers and one scratch area for the packed damage reads
                let len = capacity.checked_mul(3).ok_or("too big")?;
                let fd = memfd(len)?;
                // SAFETY: the fd is `len` bytes; mapped shared for the
                // packed-row rearrangement, unmapped by `Buffers::drop`.
                let map = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        fd.as_raw_fd(),
                        0,
                    )
                };
                if map == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error().into());
                }
                let seg = x.generate_id()?;
                shm::attach_fd(x, seg, fd.try_clone()?, false)?;
                let pool = shm_global.create_pool(fd.as_fd(), len as i32, &qh, ());
                let mk = |i: usize| {
                    pool.create_buffer(
                        (capacity * i) as i32,
                        width as i32,
                        height as i32,
                        width as i32 * 4,
                        format,
                        &qh,
                        (w, i),
                    )
                };
                let buffers = [mk(0), mk(1)];
                s.buffers = Some(Buffers {
                    seg,
                    fd,
                    pool,
                    buffers,
                    busy: [false; 2],
                    width,
                    height,
                    format,
                    frame,
                    capacity,
                    base: 0,
                    map: map.cast::<u8>(),
                    len,
                    // a fresh memfd is zeroed
                    cleared: [true; 2],
                    ready: [false; 2],
                    last_slot: None,
                    pending: [Vec::new(), Vec::new()],
                    smaller_at: None,
                    render,
                    copy_dst: [None; 2],
                    content: ((cw, ch), s.frame),
                    whole_damage: false,
                });
            }
            // (the window geometry for these buffers goes with the commit
            // that attaches one, below: a commit before that, or none, must
            // not carry it)
        }
        // A content-size or frame-geometry change inside the same buffer (same
        // surface size and format) does not realloc, but leaves stale pixels
        // in the padding and margins.  A direct retile from tiled-left to
        // tiled-right moves the 12 px margin from one side to the other
        // without changing the size.  Reset the slots exactly as the realloc
        // branch does: the next frame is full and cleared on both paths, and
        // the render choice is re-made (the 2r test depends on the content
        // size).
        // The reset frame also damages the whole buffer (`whole_damage`):
        // mutter keeps a same-size shm texture and uploads only the damaged
        // region, so the moved margin's old bytes would otherwise stay on
        // screen until a realloc.
        {
            let scale = self.scale();
            let decor_radius = self.decor.as_ref().map_or(12.0, |p| p.metrics().radius);
            let (copy_formats, root) = (self.copy_formats, self.root);
            if let Some(s) = self.windows.get_mut(&w)
                && s.buffers
                    .as_ref()
                    .is_some_and(|b| b.content != ((s.width, s.height), s.frame))
            {
                let render = render_choice(copy_formats, root, w, s, scale, decor_radius);
                let content = ((s.width, s.height), s.frame);
                let b = s.buffers.as_mut().expect("checked");
                b.cleared = [false; 2];
                b.ready = [false; 2];
                b.last_slot = None;
                b.pending = [Vec::new(), Vec::new()];
                b.render = render;
                b.content = content;
                b.whole_damage = true;
            }
        }
        let Some(s) = self.windows.get(&w) else {
            return Ok(());
        };
        // kept for the mask pass below (the region caches its row spans)
        let shape = s.shape.clone();
        // the first commit at a new S does not wait for the frame callback
        // of the last one: the surface goes to the new S within a frame
        // (livescale.rs; an occluded window's callback may come much later)
        let committed = s.scales.committed();
        let rescale = committed != 0 && committed != self.scale();
        if !s.configured || !s.dirty || (s.frame_pending && !rescale) {
            return Ok(());
        }
        let Some(b) = s.buffers.as_ref() else {
            return Ok(());
        };
        // buffer age 2: alternate so the previous frame stays intact in the
        // other slot (unless the compositor still holds it)
        let i = (0..2)
            .find(|&i| !b.busy[i] && b.last_slot != Some(i))
            .or_else(|| (0..2).find(|&i| !b.busy[i]));
        let Some(i) = i else {
            return Ok(()); // the compositor holds both; repaint on release
        };
        let named = s.pixmap;
        let copy_formats = self.copy_formats;
        let source_format = copy_formats.and_then(|f| match s.depth {
            32 => Some(f.argb),
            24 => Some(f.xrgb),
            _ => None,
        });
        let render_wanted = b.render && s.shape.is_none() && source_format.is_some();
        let (cw, ch) = (s.width, s.height);
        // Stage the chrome's dirty subsurfaces first: they are synchronized,
        // so the parent commit below applies the header, the shadow and the
        // content in one commit (the header cannot go out at the new size
        // while the content still shows the old one).
        self.paint_chrome(w);
        let source = if w == self.root {
            self.compose()?
        } else {
            match named {
                Some(p) => p,
                None if !render_wanted => {
                    // the CPU path reads the pixmap with GetImage, whose
                    // error renames a pixmap of an old size: one check
                    let p = self.x.generate_id()?;
                    composite::name_window_pixmap(&self.x, w, p)?.check()?;
                    self.paint_stats.sync_replies += 1;
                    self.windows.get_mut(&w).expect("checked").pixmap = Some(p);
                    p
                }
                None => {
                    // RENDER: the source picture (made with the pixmap,
                    // freed with it: `Shown::free_named`) and the size check
                    // go out with the name.  GetGeometry's reply is the one
                    // wait; it answers the two kept cookies too.
                    let format = source_format.expect("render_wanted");
                    let p = self.x.generate_id()?;
                    let name = composite::name_window_pixmap(&self.x, w, p)?;
                    let pic = self.x.generate_id()?;
                    let made = render::create_picture(
                        &self.x,
                        pic,
                        p,
                        format,
                        &render::CreatePictureAux::new(),
                    )?;
                    let geometry = self.x.get_geometry(p)?.reply();
                    self.paint_stats.sync_replies += 1;
                    let (name, made) = (name.check(), made.check());
                    let s = self.windows.get_mut(&w).expect("checked");
                    // no pixmap: nothing was made (as the CPU path's `?`)
                    name?;
                    s.pixmap = Some(p);
                    match made {
                        Ok(()) => s.source_picture = Some(pic),
                        Err(e) => {
                            let b = s.buffers.as_mut().expect("checked");
                            render_setup_failed!(
                                s,
                                b.render,
                                "-showwindows: {w:#x}: no RENDER source picture ({e}); copying on the CPU"
                            );
                        }
                    }
                    // A composite reads outside its source as transparent
                    // (no error, unlike GetImage): a pixmap smaller than the
                    // content is of an old size, which a resize that won the
                    // race names again.
                    let g = geometry?;
                    if g.width < cw || g.height < ch {
                        s.free_named(&self.x);
                        s.dirty = true;
                        return Ok(());
                    }
                    p
                }
            }
        };
        let scale = i32::try_from(self.scale()).unwrap_or(1).max(1);
        let s = self.windows.get_mut(&w).expect("checked");
        // the surface size and window geometry this frame attaches (an
        // invisible first commit attached the same, `commit_blank`)
        let (size, geometry) = attach_size(s, scale as u32);
        // (and what its size limits are made for)
        let shows = shows(s, scale as u32);
        let b = s.buffers.as_mut().expect("checked");
        s.dirty = false;
        let (cw, ch) = (s.width, s.height);
        // `FrameGeom` is logical (decor.rs) and the buffer is in X pixels:
        // the frame becomes X pixels once here (`content_placement`), for
        // the content origin of the GetImage below, `arrange_content`'s
        // margin and the damage rectangle.  The pointer path keeps the
        // logical frame (pointer.rs), which the shown buffer matches.
        let (_, damage, fx) = content_placement(s.frame, (cw, ch), scale as u32);
        // the offset at the stride of the buffer actually attached
        let slot = b.slot(i);
        let base = slot + ((damage.1 as usize) * (b.width as usize) + (damage.0 as usize)) * 4;
        if !b.cleared[i] {
            // a slot reused after a size change still holds the old frame
            // around the new content: start transparent
            // SAFETY: the slot starts at `slot(i)` and is `frame` bytes
            // inside the `len` byte mapping.
            let slot = unsafe { std::slice::from_raw_parts_mut(b.map.add(slot), b.frame) };
            slot.fill(0);
            b.cleared[i] = true;
        }
        // A whole-window read is needed for the first frame of a buffer, a
        // resize, the screen (`compose`) and an emulated game's composition:
        // partial copies need both slots to hold a full frame of this size.
        let mut full = s.present.is_some()
            || w == self.root
            || s.damage_rects.is_empty()
            || !b.ready[i]
            || !b.ready[0]
            || !b.ready[1]
            || b.last_slot.is_none();
        let content = (damage.0, damage.1, damage.2, damage.3);
        let (mut fetches, mut written): (Vec<(DamageRect, DamageRect)>, Vec<DamageRect>) = if full {
            (vec![((0, 0, cw.into(), ch.into()), content)], vec![content])
        } else {
            // Split overlapping damage rectangles into disjoint ones: a corner
            // pixel covered twice would be rounded twice on the CPU (the
            // in-place multiply is not idempotent); on RENDER SRC it would only
            // be composited twice.  Disjoint rectangles also avoid duplicate
            // GetImage reads on the CPU.
            let mut normalized = normalize_damage_rects(&s.damage_rects);
            coalesce_damage(&mut normalized);
            let mut fetches = Vec::with_capacity(normalized.len());
            let mut written = Vec::with_capacity(normalized.len());
            for r in &normalized {
                let r = (r.0 + damage.0, r.1 + damage.1, r.2, r.3);
                fetches.push(((r.0 - damage.0, r.1 - damage.1, r.2, r.3), r));
                written.push(r);
            }
            (fetches, written)
        };
        // The packed damage reads go to the scratch area, one block after
        // another; a (pathological) set larger than one frame cannot fit and
        // is read as a full frame instead.
        if !full
            && written
                .iter()
                .map(|r| damage_area(*r).saturating_mul(4))
                .sum::<u64>()
                > b.capacity as u64
        {
            full = true;
            fetches = vec![((0, 0, cw.into(), ch.into()), content)];
            written = vec![content];
        }
        // The previous frame's damage is in the other slot; it is copied into
        // the one being reused, under the current damage (buffer age 2).
        let patched = !full
            && b.ready[i]
            && !b.pending[i].is_empty()
            && b.last_slot.is_some_and(|prev| prev != i && b.ready[prev]);
        // The RENDER path (`render_choice`, made per window when its buffers
        // were (re)allocated), re-checked per frame: a shape set since, or a
        // setup that failed, takes this frame to the CPU.
        let render_possible = b.render
            && s.shape.is_none()
            && s.pixmap.is_some()
            && source_format.is_some()
            && s.present.is_none()
            && w != self.root;
        let mut rendered = false;
        if render_possible && let Some(formats) = copy_formats {
            let mut ok = true;
            // A window that became RENDER at a reallocation without a rename
            // (a scale change) has its pixmap but no source picture yet: it
            // is made now, before any composite, and its cookie is answered
            // by the next reply (the destination's check, or one sync).
            let mut lazy = None;
            if s.source_picture.is_none()
                && let (Some(p), Some(format)) = (s.pixmap, source_format)
            {
                let pic = self.x.generate_id()?;
                let made = render::create_picture(
                    &self.x,
                    pic,
                    p,
                    format,
                    &render::CreatePictureAux::new(),
                )?;
                lazy = Some((pic, made));
            }
            if b.copy_dst[i].is_none() {
                // the destination's check is a blocking reply (before any
                // content composite, so a CPU fallback is still ordered)
                self.paint_stats.sync_replies += 1;
                if let Err(e) = ensure_copy_dst(&self.x, self.root, b, i, formats) {
                    render_setup_failed!(
                        s,
                        b.render,
                        "-showwindows: {w:#x}: no RENDER destination pixmap ({e}); copying on the CPU"
                    );
                    ok = false;
                }
            } else if lazy.is_some() {
                self.x.sync()?;
                self.paint_stats.sync_replies += 1;
            }
            if let Some((pic, made)) = lazy {
                match made.check() {
                    Ok(()) => s.source_picture = Some(pic),
                    Err(e) => {
                        if ok {
                            render_setup_failed!(
                                s,
                                b.render,
                                "-showwindows: {w:#x}: no RENDER source picture ({e}); copying on the CPU"
                            );
                        }
                        ok = false;
                    }
                }
            }
            let mut rects: Vec<DamageRect> = written.clone();
            if patched {
                rects.extend(uncovered(&b.pending[i], &written));
            }
            let decor_radius = self.decor.as_ref().map_or(12.0, |p| p.metrics().radius);
            let radius = decor_radius * f64::from(scale);
            let (bl, br) = bottom_radii(s.frame, radius);
            let cr = bl.max(br) as i32;
            let (left_on, right_on) = (bl > 0.0 && cr > 0, br > 0.0 && cr > 0);
            let mut need = [false; 2];
            let (left_sq, right_sq) = if ok && cr > 0 {
                let y = damage.1 + i32::from(ch) - cr;
                (
                    (damage.0, y, cr, cr),
                    (damage.0 + i32::from(cw) - cr, y, cr, cr),
                )
            } else {
                ((0, 0, 0, 0), (0, 0, 0, 0))
            };
            if ok && cr > 0 {
                for r in &rects {
                    need[0] |= left_on && intersect(*r, left_sq).is_some();
                    need[1] |= right_on && intersect(*r, right_sq).is_some();
                }
            }
            // both masks of a radius are made together, with one reply
            if ok && need.contains(&true) && !self.corner_masks.contains_key(&(cr as u32)) {
                self.paint_stats.sync_replies += 1;
                if let Err(e) = ensure_corner_mask(
                    &mut self.corner_masks,
                    &self.x,
                    self.root,
                    cr as u32,
                    formats.a8,
                ) {
                    render_setup_failed!(
                        s,
                        b.render,
                        "-showwindows: {w:#x}: no RENDER corner mask of radius {cr} ({e}); copying on the CPU"
                    );
                    ok = false;
                }
            }
            if ok && let (Some(source), Some(dst)) = (s.source_picture, b.copy_dst[i]) {
                self.paint_stats.image_requests += rects.len() as u64;
                self.paint_stats.image_bytes += rects
                    .iter()
                    .map(|r| damage_area(*r).saturating_mul(4))
                    .sum::<u64>();
                if !full {
                    self.paint_stats.x_damage_area +=
                        written.iter().map(|r| damage_area(*r)).sum::<u64>();
                }
                let (ox, oy) = (damage.0, damage.1);
                for r in &rects {
                    render::composite(
                        &self.x,
                        render::PictOp::SRC,
                        source,
                        x11rb::NONE,
                        dst.picture,
                        (r.0 - ox).try_into().unwrap_or(0),
                        (r.1 - oy).try_into().unwrap_or(0),
                        0,
                        0,
                        r.0.try_into().unwrap_or(0),
                        r.1.try_into().unwrap_or(0),
                        r.2.try_into().unwrap_or(u16::MAX),
                        r.3.try_into().unwrap_or(u16::MAX),
                    )?;
                }
                let masks = self.corner_masks.get(&(cr as u32));
                #[cfg(test)]
                let masks_before = self.paint_stats.mask_requests;
                for r in &rects {
                    for (side, square) in [(0usize, left_sq), (1usize, right_sq)] {
                        if !need[side] {
                            continue;
                        }
                        let Some(part) = intersect(*r, square) else {
                            continue;
                        };
                        let Some(mask) =
                            masks.and_then(|m| if side == 0 { m.left } else { m.right })
                        else {
                            continue;
                        };
                        render::composite(
                            &self.x,
                            render::PictOp::SRC,
                            source,
                            mask.picture,
                            dst.picture,
                            (part.0 - ox).try_into().unwrap_or(0),
                            (part.1 - oy).try_into().unwrap_or(0),
                            (part.0 - square.0).try_into().unwrap_or(0),
                            (part.1 - square.1).try_into().unwrap_or(0),
                            part.0.try_into().unwrap_or(0),
                            part.1.try_into().unwrap_or(0),
                            part.2.try_into().unwrap_or(u16::MAX),
                            part.3.try_into().unwrap_or(u16::MAX),
                        )?;
                        self.paint_stats.mask_requests += 1;
                    }
                }
                // one reply: the server has composited every rectangle into
                // the segment (it renders as it processes the requests)
                self.x.sync()?;
                self.paint_stats.sync_replies += 1;
                rendered = true;
                #[cfg(test)]
                {
                    s.render_frames += 1;
                    s.mask_frames += u64::from(self.paint_stats.mask_requests > masks_before);
                }
            }
        }
        if !rendered {
            self.paint_stats.image_requests += fetches.len() as u64;
            self.paint_stats.image_bytes += fetches
                .iter()
                .map(|(_, r)| damage_area(*r).saturating_mul(4))
                .sum::<u64>();
            if !full {
                self.paint_stats.x_damage_area +=
                    written.iter().map(|r| damage_area(*r)).sum::<u64>();
            }
            if patched && let Some(prev) = b.last_slot {
                let missed = uncovered(&b.pending[i], &written);
                copy_rects(b.map, b.slot(prev), slot, b.width, &missed);
                self.paint_stats.cpu_bytes += missed
                    .iter()
                    .map(|r| damage_area(*r).saturating_mul(4))
                    .sum::<u64>();
            }
        }
        if !rendered {
            let scratch = b.scratch();
            let mut packed = Vec::with_capacity(fetches.len());
            let mut used = 0usize;
            for (_, r) in &fetches {
                packed.push(if full { 0 } else { scratch + used });
                used = used.saturating_add(damage_area(*r) as usize * 4);
            }
            let mut cookies = Vec::with_capacity(fetches.len());
            for ((x, r), packed) in fetches.iter().zip(&packed) {
                let dest = if full {
                    slot + ((r.1 as usize) * (b.width as usize) + (r.0 as usize)) * 4
                } else {
                    *packed
                };
                cookies.push(shm::get_image(
                    &self.x,
                    source,
                    x.0.try_into().unwrap_or(0),
                    x.1.try_into().unwrap_or(0),
                    x.2.try_into().unwrap_or(u16::MAX),
                    x.3.try_into().unwrap_or(u16::MAX),
                    !0,
                    x11rb::protocol::xproto::ImageFormat::Z_PIXMAP.into(),
                    b.seg,
                    dest as u32,
                )?);
            }
            // all of this window's image requests are in before the first wait
            let mut err = None;
            for cookie in cookies {
                self.paint_stats.sync_replies += 1;
                if let Err(e) = cookie.reply() {
                    err = Some(e);
                    break;
                }
            }
            if let Some(e) = err {
                // a pixmap of the old size (resized since); name it again next time
                if w != self.root {
                    s.free_named(&self.x);
                }
                s.dirty = true;
                return Err(e.into());
            }
            // The server wrote each rectangle packed in the scratch area; copy its
            // rows to the surface stride in the slot.  A full frame keeps the old
            // arrangement path below, which also rounds corners and clears
            // padding.
            if !full {
                for ((_, r), packed) in fetches.iter().zip(&packed) {
                    place_rect(b.map, *packed, slot, b.width, *r);
                    self.paint_stats.cpu_bytes += damage_area(*r).saturating_mul(4);
                }
            }
        }
        let (bw, bh) = (b.width, b.height);
        // the composed letterbox is checked against the premultiplied
        // invariant only for a depth-32 game's ARGB buffer: a depth-24
        // frame's fourth byte is the X server's padding, not alpha
        let depth = s.depth;
        // The game's frame goes either through the CPU composition (the
        // measured fallback) or to the compositor on a scaled subsurface.
        // HiDPI: the emulated mode and its letterbox are X pixels; the
        // Wayland destinations are logical (X / S), converted once here.
        let logical = |v: i32| ((v + scale / 2) / scale).max(1);
        let mut commit_child = false;
        let mut commit_parent = false;
        let mut opaque_region: Option<wl_region::WlRegion> = None;
        let mut damaged_area = 0u64;
        if let Some(p) = s.present.as_mut() {
            let (sw, sh) = (i32::from(b.width), i32::from(b.height));
            // the letterbox keeps the game mode's aspect, not the fullscreen
            // toplevel's (which may be the monitor at 2x)
            let (dw0, dh0) = letterbox(p.game, p.monitor);
            p.dest = (dw0, dh0);
            p.offset = ((p.monitor.0 - dw0) / 2, (p.monitor.1 - dh0) / 2);
            if let Some(v) = s.viewport.as_ref() {
                // the parent is the whole monitor, in X pixels
                v.set_destination(logical(p.monitor.0), logical(p.monitor.1));
            }
            if !p.painted {
                p.painted = true;
                if shape.is_some() {
                    crate::vlog!(
                        "-showwindows: {w:#x} is shaped, but an emulated-mode presentation is not masked"
                    );
                }
                crate::log!(
                    "-showwindows: {w:#x}'s first emulated-mode frame {bw}x{bh} -> {}x{} at {},{} ({:.1} ms after the mode)",
                    p.dest.0,
                    p.dest.1,
                    p.offset.0,
                    p.offset.1,
                    monotonic_ns().map_or(0.0, |n| n.saturating_sub(p.enter_ns) as f64 / 1e6)
                );
            }
            match &mut p.kind {
                PresentKind::Cpu {
                    fd,
                    pool: _,
                    buffers,
                    busy,
                    out,
                    frame,
                } => {
                    let started = Instant::now();
                    let game = match pread_all(&b.fd, b.slot(i), b.frame) {
                        Ok(v) => v,
                        Err(e) => {
                            s.dirty = true;
                            return Err(e.into());
                        }
                    };
                    let (mw, mh) = (p.monitor.0 as usize, p.monitor.1 as usize);
                    let (dw, dh) = (p.dest.0 as usize, p.dest.1 as usize);
                    let (ox, oy) = (p.offset.0.max(0) as usize, p.offset.1.max(0) as usize);
                    // the bars are black every frame: an earlier, larger game
                    // frame must not leave its pixels there after a resize
                    out.fill(0);
                    if sw > 0 && sh > 0 && dw > 0 && dh > 0 && mw > 0 && mh > 0 {
                        let (usw, ush) = (sw as usize, sh as usize);
                        for dy in 0..dh.min(mh.saturating_sub(oy)) {
                            let sy = dy * ush / dh;
                            let src = sy * usw * 4;
                            let dst = ((oy + dy) * mw + ox) * 4;
                            for dx in 0..dw.min(mw.saturating_sub(ox)) {
                                let sx = dx * usw / dw;
                                let si = src + sx * 4;
                                let di = dst + dx * 4;
                                out[di..di + 4].copy_from_slice(&game[si..si + 4]);
                            }
                        }
                    }
                    // a depth-32 game's letterbox must stay premultiplied
                    // (wl_shm ARGB8888: r, g, b at most the alpha)
                    if depth == 32 {
                        decor::debug_assert_premultiplied(out);
                    }
                    let Some(j) = (0..2).find(|&j| !busy[j]) else {
                        return Ok(()); // the compositor holds both; repaint on release
                    };
                    if let Err(e) = pwrite_all(fd, *frame * j, out) {
                        s.dirty = true;
                        return Err(e.into());
                    }
                    busy[j] = true;
                    // the parent is the monitor: so is its window geometry
                    let size = surface_logical(
                        s.viewport.is_some(),
                        p.monitor.0,
                        p.monitor.1,
                        scale as u32,
                    );
                    // (its viewport destination is set above, for every
                    // presentation frame)
                    let parent = Parent {
                        surface: &s.surface,
                        xdg: &s.xdg_surface,
                        viewport: None,
                        role: &s.role,
                    };
                    attach_parent(
                        &parent,
                        &mut s.window_geometry,
                        &buffers[j],
                        size,
                        (0, 0, size.0, size.1),
                    );
                    s.surface.damage_buffer(0, 0, p.monitor.0, p.monitor.1);
                    p.cpu_ns = p.cpu_ns.saturating_add(started.elapsed().as_nanos() as u64);
                    p.comp_frames += 1;
                    if p.comp_frames % 120 == 0 {
                        crate::log!(
                            "-showwindows: {w:#x} CPU composition over {} frames: {:.0} us/frame ({}x{} -> {}x{})",
                            p.comp_frames,
                            p.cpu_ns as f64 / p.comp_frames as f64 / 1000.0,
                            bw,
                            bh,
                            p.dest.0,
                            p.dest.1
                        );
                    }
                }
                PresentKind::Gpu {
                    child,
                    subsurface,
                    viewport,
                    sync,
                    ..
                } => {
                    if let Some(v) = viewport {
                        // the child's buffer is the game in X pixels; its
                        // destination and position are surface-local logical
                        v.set_source(0.0, 0.0, f64::from(b.width), f64::from(b.height));
                        v.set_destination(logical(p.dest.0), logical(p.dest.1));
                    }
                    subsurface.set_position(p.offset.0 / scale, p.offset.1 / scale);
                    child.attach(Some(&b.buffers[i]), 0, 0);
                    child.damage_buffer(0, 0, i32::from(b.width), i32::from(b.height));
                    commit_child = true;
                    commit_parent = *sync;
                }
            }
        } else if s.frame.is_framed() {
            // the frame is X pixels here (`content_placement` above), like
            // the buffer and the radius: `arrange_content` clears the
            // margins around the content in buffer pixels.  The bottom
            // corners are square, as R's (`corner_radii`).
            let radius =
                self.decor.as_ref().map_or(12.0, |p| p.metrics().radius) * f64::from(scale);
            let (_, _, bl, br) = s.frame.corner_radii(radius);
            // SAFETY: `map` is the mmap of `len` bytes made above.
            let pixels = unsafe { std::slice::from_raw_parts_mut(b.map, b.len) };
            if !rendered {
                if full {
                    decor::arrange_content(
                        pixels,
                        base,
                        b.width,
                        (cw, ch),
                        fx.left.max(0) as u16,
                        s.depth != 32,
                        shape.as_ref(),
                        (bl, br),
                    );
                    self.paint_stats.cpu_bytes +=
                        u64::from(b.width).saturating_mul(u64::from(b.height)) * 4;
                } else {
                    // the damage path already placed the rows at the surface
                    // stride: only the new pixels need the alpha and the corner
                    // coverage (copied damage was finished when it was read)
                    if s.depth != 32 {
                        opaque_rects(pixels, b.slot(i), b.width, &written);
                    }
                    if let Some(region) = shape.as_ref() {
                        shape::mask_rects(
                            pixels,
                            b.slot(i),
                            usize::from(b.width) * 4,
                            (damage.0, damage.1, i32::from(cw), i32::from(ch)),
                            region,
                            s.depth != 32,
                            &written,
                        );
                    }
                    round_corner_rects(
                        pixels,
                        b.slot(i),
                        b.width,
                        (damage.0, damage.1, cw, ch),
                        (bl, br),
                        &written,
                    );
                }
                let (real_w, real_h) = fx.surface_size((cw, ch));
                clear_padding(
                    &mut pixels[b.slot(i)..][..b.frame],
                    usize::from(b.width) * 4,
                    b.width,
                    b.height,
                    real_w,
                    real_h,
                );
            }
            let (real_w, real_h) = fx.surface_size((cw, ch));
            let padded = b.width != real_w || b.height != real_h;
            // the buffer the bridge composed must stay premultiplied
            // (wl_shm ARGB8888: r, g, b at most the alpha)
            decor::debug_assert_premultiplied(&pixels[b.slot(i)..][..b.frame]);
            // The window geometry is the visible frame, with this buffer
            // (the header and content; the resize margins are outside it,
            // but the chrome and the surface's input region take input
            // there; while maximised/fullscreen `s.frame` is NONE and the
            // other branch shows the content).
            // The protocol geometry is logical (X / S), the viewport's
            // destination.
            let parent = Parent {
                surface: &s.surface,
                xdg: &s.xdg_surface,
                viewport: s.viewport.as_ref(),
                role: &s.role,
            };
            attach_parent(
                &parent,
                &mut s.window_geometry,
                &b.buffers[i],
                size,
                geometry,
            );
            if (padded && full) || b.whole_damage {
                // the transparent padding is part of the surface: clear it
                // every full frame with the whole buffer's (padded) damage;
                // a frame-geometry reset inside the same buffer also damages
                // the whole buffer, so mutter uploads the moved margin
                s.surface
                    .damage_buffer(0, 0, i32::from(b.width), i32::from(b.height));
                damaged_area = damaged_area
                    .saturating_add(u64::from(b.width).saturating_mul(u64::from(b.height)));
            } else {
                for r in written
                    .iter()
                    .chain(patched.then_some(&b.pending[i]).into_iter().flatten())
                {
                    s.surface.damage_buffer(r.0, r.1, r.2, r.3);
                    damaged_area = damaged_area.saturating_add(damage_area(*r));
                }
            }
        } else {
            // unframed, maximised, fullscreen, a popup, or the -showscreen
            // window: that one keeps its viewport in its role (`rescale` sets
            // the destination), so `size` here is its buffer and serves no
            // geometry: it declares none (`declares_geometry`)
            debug_assert_eq!(
                size,
                surface_logical(
                    s.viewport.is_some(),
                    i32::from(b.width),
                    i32::from(b.height),
                    scale as u32
                ),
                "the buffer try_paint attaches is the one attach_size describes"
            );
            let padded = b.width != cw || b.height != ch;
            if padded {
                // GetImage wrote the content packed at the buffer's start;
                // move its rows to the padded stride and clear the padding
                let radius = 0.0;
                let opaque = s.depth == 24;
                // SAFETY: `map` is the mmap of `len` bytes made above.
                let pixels = unsafe { std::slice::from_raw_parts_mut(b.map, b.len) };
                if !rendered {
                    if full {
                        decor::arrange_content(
                            pixels,
                            base,
                            b.width,
                            (cw, ch),
                            0,
                            opaque,
                            shape.as_ref(),
                            (radius, radius),
                        );
                        self.paint_stats.cpu_bytes +=
                            u64::from(b.width).saturating_mul(u64::from(b.height)) * 4;
                    } else {
                        if opaque {
                            opaque_rects(pixels, b.slot(i), b.width, &written);
                        }
                        if let Some(region) = shape.as_ref() {
                            shape::mask_rects(
                                pixels,
                                b.slot(i),
                                usize::from(b.width) * 4,
                                (0, 0, i32::from(cw), i32::from(ch)),
                                region,
                                opaque,
                                &written,
                            );
                        }
                    }
                    clear_padding(
                        &mut pixels[b.slot(i)..][..b.frame],
                        usize::from(b.width) * 4,
                        b.width,
                        b.height,
                        cw,
                        ch,
                    );
                }
            } else if let Some(region) = shape.as_ref()
                && !rendered
            {
                // unframed and unpadded: the GetImage wrote the content
                // directly into the slot; mask its rows in place
                // SAFETY: `map` is the mmap of `len` bytes made above.
                let pixels = unsafe { std::slice::from_raw_parts_mut(b.map, b.len) };
                let opaque = s.depth == 24;
                let content = (0, 0, i32::from(cw), i32::from(ch));
                if full {
                    shape::mask(
                        pixels,
                        b.slot(i),
                        usize::from(b.width) * 4,
                        content,
                        region,
                        opaque,
                    );
                } else {
                    shape::mask_rects(
                        pixels,
                        b.slot(i),
                        usize::from(b.width) * 4,
                        content,
                        region,
                        opaque,
                        &written,
                    );
                }
            }
            let parent = Parent {
                surface: &s.surface,
                xdg: &s.xdg_surface,
                viewport: s.viewport.as_ref(),
                role: &s.role,
            };
            attach_parent(
                &parent,
                &mut s.window_geometry,
                &b.buffers[i],
                size,
                geometry,
            );
            if (padded && full) || b.whole_damage {
                s.surface
                    .damage_buffer(0, 0, i32::from(b.width), i32::from(b.height));
                damaged_area = damaged_area
                    .saturating_add(u64::from(b.width).saturating_mul(u64::from(b.height)));
            } else {
                for r in written
                    .iter()
                    .chain(patched.then_some(&b.pending[i]).into_iter().flatten())
                {
                    s.surface.damage_buffer(r.0, r.1, r.2, r.3);
                    damaged_area = damaged_area.saturating_add(damage_area(*r));
                }
            }
        }
        // The X4 hook: only a depth-24 content buffer with real opaque
        // pixels tells mutter what it can cull.  Sent only when it changes,
        // with the commit that attaches the buffer.
        let radius = self.decor.as_ref().map_or(12.0, |p| p.metrics().radius) * f64::from(scale);
        let (bl, br) = bottom_radii(s.frame, radius);
        let padded = !s.frame.is_framed() && (b.width != cw || b.height != ch);
        let opaque_want = if s.present.is_some() {
            None
        } else {
            opaque_region_rects(
                s.frame,
                (cw, ch),
                s.depth,
                s.shape.is_some(),
                (bl, br),
                scale as u32,
                padded,
            )
        };
        if opaque_want != s.opaque_told {
            match &opaque_want {
                Some(rects) => {
                    if let Some(compositor) = compositor.as_ref() {
                        let region = compositor.create_region(&self.qh, ());
                        for r in rects {
                            region.add(r.0, r.1, r.2, r.3);
                        }
                        s.surface.set_opaque_region(Some(&region));
                        opaque_region = Some(region);
                        s.opaque_told = Some(rects.clone());
                    }
                }
                None => {
                    s.surface.set_opaque_region(None);
                    s.opaque_told = None;
                }
            }
        }
        self.paint_stats.damage_area += damaged_area;
        self.paint_stats.frames += 1;
        s.damage_rects.clear();
        if s.present.is_none() {
            // age the slots: the other one now misses this frame's damage
            if full {
                b.pending[0].clear();
                b.pending[1].clear();
                b.pending[1 - i].push(content);
            } else {
                b.pending[1 - i].extend(written.iter().copied());
            }
            b.pending[i].clear();
            b.ready[i] = true;
            b.last_slot = Some(i);
            // both slots alternate, so the compositor releases the previous
            // one; no frame is painted into a slot it may still read (the
            // testbed's fake mutter sends no releases: there both slots are
            // free and `last_slot` alone keeps the alternation)
            if !cfg!(test) {
                b.busy[i] = true;
            }
        }
        // The frame's damage and slot bookkeeping are done; the whole-buffer
        // reset damage has served its purpose and must not repeat next frame.
        // Only reached on the commit path: every early return above leaves it
        // set.
        b.whole_damage = false;
        // the configure this commit answers (configack.rs): acked with it
        let answers = s.ack.take();
        if let Some(serial) = answers {
            s.xdg_surface.ack_configure(serial);
        }
        // the commit's place in the window's frame sync (`framesync`): it
        // carries the queued frames (their FRAME_DRAWN goes at its frame
        // callback, their FRAME_TIMINGS with its presentation), and it is the
        // commit of the answered frame when a drag resize waits for that
        let now = (self.commit_clock)();
        let answered_resize = s.deferred_resize.is_some() && !s.frame_sync.has_wait();
        let (commit_id, _) = s.frame_sync.commit(now, self.throttle, answered_resize);
        let sync_frame =
            (s.frame_sync.mode() == Some(super::framesync::Mode::Extended)).then_some(commit_id);
        if s.frame_sync.mode().is_some() {
            crate::vlog!(
                "-showwindows: {w:#x} committed a sync frame {}x{} (serial {})",
                s.width,
                s.height,
                s.frame_sync.serial()
            );
        }
        if !commit_child && self.throttle {
            s.surface.frame(&self.qh, w);
            s.frame_pending = true;
        }
        // the pointer is looked up again as this frame is shown
        if let Some(speck) = s.blank.as_ref().and_then(|b| b.speck.as_ref()) {
            speck.unmap();
        }
        // its size limits as they go with this size (`limits`)
        let limits_sent = send_limits(&s.role, &mut s.limits, &shows, now);
        if commit_child {
            // the parent is the monitor's black surface: already mapped, and
            // in sync mode it carries the child's state for this frame
            if commit_parent || limits_sent {
                s.surface.commit();
            }
            if let Some(PresentKind::Gpu { child, .. }) = s.present.as_ref().map(|p| &p.kind) {
                request_feedback(
                    feedback.as_ref(),
                    feedback_stats,
                    &self.qh,
                    w,
                    child,
                    sync_frame,
                );
                child.commit();
                if self.throttle {
                    child.frame(&self.qh, w);
                    s.frame_pending = true;
                }
            }
        } else {
            request_feedback(
                feedback.as_ref(),
                feedback_stats,
                &self.qh,
                w,
                &s.surface,
                sync_frame,
            );
            s.surface.commit();
        }
        if let Some(region) = opaque_region {
            region.destroy();
        }
        if std::env::var_os("XWLBRIDGE_SHOW_FRAMELOG").is_some_and(|v| !v.is_empty()) {
            crate::vlog!(
                "-showwindows: {w:#x} committed a frame ({}x{})",
                b.width,
                b.height
            );
        }
        s.committed_at = Some(std::time::Instant::now());
        s.frames += 1;
        // the real first frame replaces the invisible one (v_frozendialog):
        // its objects go, the input region comes back by itself
        // (follow_input_region) and the chrome the blank took off is staged
        // again (it is dirty) with this commit
        if let Some(b) = s.blank.take() {
            b.destroy();
            crate::vlog!("-showwindows: first frame of {w:#x} replaces its invisible first commit");
        }
        self.paint_stats.paint_ns += paint_started.elapsed().as_nanos() as u64;
        if self.paint_stats_on && self.paint_stats.frames.is_multiple_of(120) {
            let p = self.paint_stats;
            crate::log!(
                "-showwindows: paint stats after {} frames ({}): image {} req / {} B, x damage {}, wl damage {}, {} sync replies, {} mask requests, {} CPU bytes, {} paint ns, {:.0} us/frame",
                p.frames,
                if rendered { "RENDER" } else { "CPU" },
                p.image_requests,
                p.image_bytes,
                p.x_damage_area,
                p.damage_area,
                p.sync_replies,
                p.mask_requests,
                p.cpu_bytes,
                p.paint_ns,
                p.paint_ns as f64 / p.frames as f64 / 1000.0
            );
        }
        // a commit of a new S or window geometry, or one that answers a
        // configure: fenced, so what the compositor says about the state
        // before it is read in that state's terms (livescale.rs)
        let was = s.scales.committed();
        // (the -showscreen window declares none: its buffer, the X screen)
        let geometry = s
            .window_geometry
            .map_or((i32::from(b.width), i32::from(b.height)), |g| (g.2, g.3));
        if let Some(fence) = s.scales.commit(scale as u32, geometry, answers.is_some()) {
            let showing = s.scales.generation();
            self.wl_display.sync(
                &self.qh,
                Fence {
                    window: w,
                    showing,
                    fence,
                },
            );
            if was != 0 && was != scale as u32 {
                let (lw, lh) = (
                    (i32::from(b.width) + scale / 2) / scale,
                    (i32::from(b.height) + scale / 2) / scale,
                );
                crate::log!(
                    "-showwindows: {w:#x} at S = {scale} (was {was}): buffer {}x{} X pixels, viewport destination {lw}x{lh} logical, window geometry {}x{}",
                    b.width,
                    b.height,
                    geometry.0,
                    geometry.1
                );
            }
        }
        if s.frames == 1 {
            // E10: axes asked before map are given up from here on if no
            // report of the desktop carries them (`wmstate::AskedAxes`)
            s.axes.shown((self.commit_clock)());
            let (lw, lh) = (
                (i32::from(b.width) + scale / 2) / scale,
                (i32::from(b.height) + scale / 2) / scale,
            );
            crate::log!(
                "-showwindows: first frame of {w:#x} on the desktop (buffer {}x{} X pixels, viewport destination {lw}x{lh} logical, S = {scale})",
                b.width,
                b.height
            );
            if s.iconic
                && !s.initial_minimized
                && let Role::Toplevel(t) = &s.role
            {
                // it asked to start iconic: minimised (review F2)
                t.set_minimized();
                crate::log!("-showwindows: {w:#x} asked to start iconic: minimised");
            }
        }
        // P1: a main window painted first is one its client's panels that
        // waited since they were shown can belong to now (v_p1adopt)
        self.p1_first_frame(w);
        // without frame callbacks (XWLBRIDGE_SHOW_NOTHROTTLE) the drag resize
        // waiting for the answered frame goes right after its commit
        if !self.throttle
            && self
                .windows
                .get_mut(&w)
                .is_some_and(|s| s.frame_sync.take_release(commit_id))
        {
            self.framesync_send_deferred(w);
        }
        Ok(())
    }
}

/// Grows a content pool in place for a frame of `needed` bytes: the memfd and
/// its mapping grow, the compositor's pool follows (`wl_shm_pool.resize`), and
/// the X server gets a new MIT-SHM segment for the larger file (the size it
/// saw at the old attach is what it maps).  The old wl_buffers stay valid
/// until the caller replaces them.
fn grow_content_pool(b: &mut Buffers, x: &RustConnection, needed: usize) -> Result<(), AnyError> {
    let capacity = pool_capacity(needed);
    if capacity <= b.capacity {
        return Ok(());
    }
    let three = capacity.checked_mul(3).ok_or("too big")?;
    // pixmaps made on the old segment go before it is detached
    super::free_copy_dst(x, b);
    let busy = b.busy.iter().any(|&b| b);
    let old_len = b.len;
    let (base, len) = if busy {
        // The compositor still holds a slot: append the new pair after the
        // old one so no byte it may read is written (and its old X segment
        // stays mapped).  The file grows to hold both generations.
        (old_len, old_len.checked_add(three).ok_or("too big")?)
    } else {
        // The old buffer objects are destroyed before the new pair is
        // painted, so the start of the pool may be reused.
        (0, old_len.max(three))
    };
    if len > old_len {
        let wire_len = i32::try_from(len).map_err(|_| "too big")?;
        if unsafe { libc::ftruncate(b.fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // The X server maps the size it sees at attach, so the new segment
        // comes after the ftruncate but before the local mapping is moved: a
        // failed attach leaves this pool's mapping and wl_shm pool as they
        // were (the file is only longer).
        let seg = x.generate_id()?;
        shm::attach_fd(x, seg, b.fd.try_clone()?, false)?;
        // SAFETY: `b.map` is the mmap of the old `b.len` bytes; the file is
        // now at least `len` bytes, so the mapping can grow.
        let map = unsafe { libc::mremap(b.map.cast(), old_len, len, libc::MREMAP_MAYMOVE) };
        if map == libc::MAP_FAILED {
            let _ = shm::detach(x, seg);
            return Err(std::io::Error::last_os_error().into());
        }
        b.pool.resize(wire_len);
        let old = std::mem::replace(&mut b.seg, seg);
        let _ = shm::detach(x, old);
        b.map = map.cast::<u8>();
        b.len = len;
    }
    b.base = base;
    b.capacity = capacity;
    b.smaller_at = None;
    Ok(())
}

/// The header's or the shadow's pixel pool: an anonymous memfd, mapped here
/// and attached to the compositor as two `wl_shm` ARGB8888 buffers.  It is
/// made with headroom (`pool_capacity`) and grows in place; a size change
/// inside it only makes new buffers ([`HeaderBuffers::reload`]).
fn pixel_buffers(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    w: Window,
    width: u16,
    height: u16,
    shadow: bool,
) -> Result<HeaderBuffers, AnyError> {
    let stride = width as usize * 4;
    let len = stride
        .checked_mul(height as usize)
        .ok_or("header or shadow too big")?;
    let capacity = pool_capacity(len);
    let fd = memfd(capacity * 2)?;
    // SAFETY: `fd` is `capacity * 2` bytes (ftruncate in `memfd`), mapped
    // shared, and unmapped by `HeaderBuffers::drop`.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            capacity * 2,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error().into());
    }
    let pool = shm.create_pool(fd.as_fd(), (capacity * 2) as i32, qh, ());
    let mk = |i: usize| {
        let mark = if shadow {
            BufferMark::Shadow(w, i)
        } else {
            BufferMark::Header(w, i)
        };
        pool.create_buffer(
            (capacity * i) as i32,
            i32::from(width),
            i32::from(height),
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            mark,
        )
    };
    let buffers = [mk(0), mk(1)];
    Ok(HeaderBuffers {
        pool,
        buffers,
        busy: [false; 2],
        width,
        height,
        stride,
        map: map.cast::<u8>(),
        len: capacity * 2,
        fd,
        capacity,
        base: 0,
        smaller_at: None,
        painted: [None; 2],
    })
}

fn header_buffers(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    w: Window,
    width: u16,
    height: u16,
) -> Result<HeaderBuffers, AnyError> {
    pixel_buffers(shm, qh, w, width, height, false)
}

fn shadow_buffers(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    w: Window,
    width: u16,
    height: u16,
) -> Result<HeaderBuffers, AnyError> {
    pixel_buffers(shm, qh, w, width, height, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shaped_depth_24_window_needs_argb_whatever_its_padding() {
        for framed in [false, true] {
            for padded in [false, true] {
                assert_eq!(
                    buffer_format(framed, 24, padded, true),
                    wl_shm::Format::Argb8888,
                    "framed {framed}, padded {padded}: the shape needs alpha"
                );
            }
        }
        assert_eq!(
            buffer_format(false, 24, false, false),
            wl_shm::Format::Xrgb8888,
            "an unshaped, unpadded depth-24 window keeps the cheaper format"
        );
        assert_eq!(
            buffer_format(false, 24, true, false),
            wl_shm::Format::Argb8888,
            "transparent padding needs alpha"
        );
        assert_eq!(
            buffer_format(false, 32, false, false),
            wl_shm::Format::Argb8888,
            "a depth-32 client's own alpha needs it"
        );
    }

    /// The frame path's placement (try_paint's GetImage, `arrange_content`
    /// and the damage rectangle): the buffer is the surface box in X pixels,
    /// so the content's first pixel sits at `(margin*S, (margin +
    /// header)*S)` (V5m: the top margin above the header) — the
    /// X-pixel frame (`frame_x`), not the logical one.  `FrameGeom` is
    /// logical (decor.rs); with the logical origin in the X-pixel buffer the
    /// content hid its top band under the header and left a see-through
    /// band at the bottom at S >= 2.  At S = 1 both origins are the same.
    #[test]
    fn content_is_painted_at_the_x_pixel_frame_origin() {
        let content = (32u16, 24u16); // the X window, X pixels
        for s in [1u32, 2, 3] {
            let (sw, sh) = surface_x(decor::FrameGeom::ADWAITA, content, s);
            let (base, damage, fx) = content_placement(decor::FrameGeom::ADWAITA, content, s);
            let (ox, oy) = (
                fx.left.max(0) as usize,
                (fx.top.max(0) + fx.header.max(0)) as usize,
            );
            // the X-pixel frame, stated outright (not taken from the code under test)
            let want = (
                (decor::RESIZE_MARGIN as u32 * s) as usize,
                ((decor::RESIZE_MARGIN + decor::HEADER_HEIGHT) as u32 * s) as usize,
            );
            assert_eq!(
                (ox, oy),
                want,
                "S = {s}: the content origin is (margin*S, (margin + header)*S)"
            );
            assert_eq!(
                base,
                (oy * usize::from(sw) + ox) * 4,
                "S = {s}: the content's first pixel's offset"
            );
            // the damage rectangle is in buffer (X) pixels
            assert_eq!(
                damage,
                (
                    ox as i32,
                    oy as i32,
                    i32::from(content.0),
                    i32::from(content.1)
                ),
                "S = {s}: damage"
            );
            // the buffer as try_paint makes it: the GetImage writes the
            // packed content at `base` (rows of the content's width), then
            // `arrange_content` lays it out at the surface stride
            let mut buf = vec![0u8; usize::from(sw) * usize::from(sh) * 4];
            for y in 0..usize::from(content.1) {
                for x in 0..usize::from(content.0) {
                    let px = &mut buf[base + (y * usize::from(content.0) + x) * 4..][..4];
                    px.copy_from_slice(&[x as u8, y as u8, 7, 0xff]);
                }
            }
            decor::arrange_content(
                &mut buf,
                base,
                sw,
                content,
                fx.left.max(0) as u16,
                false,
                None,
                (0.0, 0.0),
            );
            let at = |x: usize, y: usize| -> [u8; 4] {
                buf[(y * usize::from(sw) + x) * 4..][..4]
                    .try_into()
                    .unwrap()
            };
            assert_eq!(
                at(ox, oy),
                [0, 0, 7, 0xff],
                "S = {s}: the content's first pixel at (margin*S, (margin + header)*S)"
            );
            assert_eq!(
                at(ox + 31, oy + 23),
                [31, 23, 7, 0xff],
                "S = {s}: the content's last pixel"
            );
            // the top margin and the header band above the content (the
            // header's own subsurface covers the band): transparent here
            // (never written)
            for y in 0..oy {
                assert!(
                    buf[y * usize::from(sw) * 4..][..usize::from(sw) * 4]
                        .iter()
                        .all(|&b| b == 0),
                    "S = {s}: margin/header row {y}"
                );
            }
            // the side margins of every content row are transparent
            for y in oy..oy + usize::from(content.1) {
                let row = y * usize::from(sw) * 4;
                assert!(
                    buf[row..row + ox * 4].iter().all(|&b| b == 0)
                        && buf[row + (ox + usize::from(content.0)) * 4..row + usize::from(sw) * 4]
                            .iter()
                            .all(|&b| b == 0),
                    "S = {s}: side margins of row {y}"
                );
            }
            // the rows under the content (the bottom margin) are never
            // written: with the logical origin they stayed see-through
            for y in oy + usize::from(content.1)..usize::from(sh) {
                assert!(
                    buf[y * usize::from(sw) * 4..][..usize::from(sw) * 4]
                        .iter()
                        .all(|&b| b == 0),
                    "S = {s}: bottom margin row {y}"
                );
            }
        }
    }

    /// The header buffer is the content wide at every S (the header is the
    /// content wide, make_chrome), rounded up to a whole number of X pixels
    /// at S so its logical destination is exactly buffer / S: its size must
    /// not follow the surface box, whose invisible resize margins made the
    /// title bar wider than the window.  A tiled frame keeps the content
    /// width too (its tiled edges have no margin at all).
    #[test]
    fn the_header_buffer_is_the_content_wide_at_every_scale() {
        let content = (220u16, 140u16);
        for s in [1u32, 2, 3] {
            for frame in [
                decor::FrameGeom::ADWAITA,
                decor::FrameGeom::framed(decor::HEADER_HEIGHT, decor::TILE_LEFT),
                decor::FrameGeom::framed(decor::HEADER_HEIGHT, decor::TILE_RIGHT),
            ] {
                let (w, h) = header_buffer_size(content, frame, s, 0);
                assert_eq!(
                    w,
                    u16::try_from(pad_to_scale(i32::from(content.0), s)).unwrap(),
                    "S = {s}, {frame:?}: the header is the content wide (padded to S)"
                );
                assert_eq!(
                    h,
                    decor::HEADER_HEIGHT as u16 * s as u16,
                    "S = {s}, {frame:?}: the header is the header high"
                );
            }
        }
    }

    /// At a fractional desktop scale (125 %) the header's bottom edge and
    /// the content's top edge fall on a fractional physical position: the
    /// header gets one extra logical row, painted as header, so it overlaps
    /// the content's first row and the wallpaper cannot show through the
    /// seam. At whole scales the row would only cover content.
    #[test]
    fn the_header_overlaps_the_content_by_one_logical_row_at_fractional_scales() {
        assert_eq!(header_overlap(1.25), 1, "125 %");
        assert_eq!(header_overlap(1.5), 1, "150 %");
        assert_eq!(header_overlap(1.0), 0, "100 %");
        assert_eq!(header_overlap(2.0), 0, "200 %");
        assert_eq!(header_overlap(3.0), 0, "300 %");
        // S rounds 1.25 up to 2: one logical row is two X-pixel rows
        let content = (220u16, 140u16);
        let (_, h) = header_buffer_size(content, decor::FrameGeom::ADWAITA, 2, 1);
        assert_eq!(
            h,
            (decor::HEADER_HEIGHT as u16 + 1) * 2,
            "the buffer holds the header and the overlap row at S = 2"
        );
    }

    /// A click at the visible centre of the content maps to the X point the
    /// paint put there.  The pointer subtracts the *logical* content origin
    /// (pointer.rs) and ends in X pixels times S (`motion`: `to_desk` keeps
    /// the desktop point logical, `root_position` scales it); the paint
    /// draws the content at the X-pixel origin (`frame_x`,
    /// `content_placement`), shown at the surface point X / S.  Both agree
    /// within 1 X px at every S; with the logical origin in the X-pixel
    /// buffer the click landed S-1 header heights above its target.
    #[test]
    fn pointer_and_paint_use_the_same_content_origin() {
        let content = (101u16, 61u16); // the X window, X pixels (odd: the centre rounds)
        for s in [1u32, 2, 3] {
            let (_, damage, _) = content_placement(decor::FrameGeom::ADWAITA, content, s);
            let (ox, oy) = (damage.0, damage.1); // the paint's X-pixel origin
            assert_eq!(
                (ox, oy),
                (
                    decor::RESIZE_MARGIN * s as i32,
                    (decor::RESIZE_MARGIN + decor::HEADER_HEIGHT) * s as i32
                ),
                "S = {s}: the paint's origin is the X-pixel frame's"
            );
            let (oxl, oyl) = decor::FrameGeom::ADWAITA.content_origin();
            // the click: the content's visible centre on the surface (the
            // content is content / S logical, from the logical origin)
            let click = (
                f64::from(oxl) + f64::from(content.0) / (2.0 * f64::from(s)),
                f64::from(oyl) + f64::from(content.1) / (2.0 * f64::from(s)),
            );
            // the pointer's X point for it (the window's own origin cancels)
            let at = (
                ((click.0 - f64::from(oxl)) * f64::from(s)).round(),
                ((click.1 - f64::from(oyl)) * f64::from(s)).round(),
            );
            // the X point the paint shows under that surface point
            let under = (
                (click.0 * f64::from(s) - f64::from(ox)).round(),
                (click.1 * f64::from(s) - f64::from(oy)).round(),
            );
            assert!(
                (at.0 - under.0).abs() <= 1.0 && (at.1 - under.1).abs() <= 1.0,
                "S = {s}: the click at {click:?} maps to {at:?}, but the paint shows {under:?} there"
            );
        }
    }

    /// R's X11 frame squares the window's bottom (v_sqbottom, C6): with the
    /// shipped metrics radius the content's bottom corner radii are 0, so
    /// `arrange_content` rounds nothing, the RENDER path never asks for an
    /// A8 corner mask, and the depth-24 opaque region is the whole content
    /// rectangle - the corner square included, where a rounded corner carved
    /// `cr` x `cr` out of it.  Mutation: give `corner_radii` back its bottom
    /// radius; the `(0.0, 0.0)` and the one-rectangle assertions fail.
    #[test]
    fn a_framed_window_squares_its_bottom_so_the_regions_are_whole() {
        let g = decor::FrameGeom::framed(decor::HEADER_HEIGHT, 0);
        for scale in [1u32, 2] {
            let radius = decor::Metrics::theme(true, false).radius * f64::from(scale);
            assert_eq!(bottom_radii(g, radius), (0.0, 0.0), "S {scale}");
            let content = (220u16, 140u16);
            let rects =
                opaque_region_rects(g, content, 24, false, bottom_radii(g, radius), scale, false)
                    .expect("a depth-24 framed window declares its opaque region");
            let (ox, oy) = g.content_origin();
            let s = i32::try_from(scale).unwrap();
            assert_eq!(
                rects,
                vec![(ox, oy, i32::from(content.0) / s, i32::from(content.1) / s)],
                "S {scale}: one rectangle over the whole content, bottom corners included"
            );
        }
        // an unframed window has none either (the rounding primitives stay
        // covered for a non-zero radius by `every_corner_coverage_...` here
        // and `arranged_content_is_premultiplied_...` in decor.rs)
        assert_eq!(bottom_radii(decor::FrameGeom::NONE, 30.0), (0.0, 0.0));
    }

    /// Every coverage value `corner_coverage` gives the corner masks for the
    /// radii in use (r = 12, 15, 24, 30 X px; both corners), quantized as the
    /// A8 mask holds it and multiplied as pixman does, stays within one of
    /// V1's float multiply `round(b * c)` for every byte.
    #[test]
    fn every_corner_coverage_multiplies_within_one_of_v1() {
        for r in [12usize, 15, 24, 30] {
            for dy in 0..r {
                for dx in 0..r {
                    for right in [false, true] {
                        let c = corner_coverage(r, dx, dy, right);
                        let m = decor::mask_coverage(c);
                        for b in 0..=255u8 {
                            let new = decor::multiply_mask(b, m);
                            let v1 = (f64::from(b) * c).round() as u8;
                            assert!(
                                new.abs_diff(v1) <= 1,
                                "r {r} dx {dx} dy {dy} right {right} b {b}: {new} vs V1 {v1}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// V12's A8 mask must hold the coverage the CPU path applies: since
    /// v_sqbottom squared the framed window's bottom corners, no production
    /// frame asks for a mask any more, so this pins `corner_coverage` to
    /// `decor::round_bottom`'s own arithmetic directly (their agreement used
    /// to be tested by `both_copy_paths_produce_identical_bytes`, which
    /// compares the two paths pixel by pixel - it cannot see it now that
    /// both leave the corners alone).  Each pixel of a 2r x 2r all-opaque
    /// content through `round_bottom` must equal the byte the A8 mask of the
    /// same position, multiplied by pixman's rule, gives.  Mutation: shift
    /// the ramp in `corner_coverage` (`0.5 - d` to `1.0 - d`) and this fails
    /// while `every_corner_coverage_multiplies_within_one_of_v1` passes (it
    /// only checks the quantization against the same float).
    #[test]
    fn the_corner_masks_hold_exactly_the_cpu_rounding() {
        for r in [1usize, 3, 8, 12, 15, 24, 30] {
            let side = 2 * r;
            let stride = side * 4;
            let mut px = vec![0xffu8; side * stride];
            decor::round_bottom(
                &mut px,
                side as u16,
                side as u16,
                stride,
                (0, 0),
                (r as f64, r as f64),
            );
            for dy in 0..r {
                let y = r + dy; // round_bottom's rows, top of the square = r
                for dx in 0..r {
                    for right in [false, true] {
                        let x = if right { side - r + dx } else { dx };
                        let i = y * stride + x * 4;
                        let want = decor::multiply_mask(
                            0xff,
                            decor::mask_coverage(corner_coverage(r, dx, dy, right)),
                        );
                        for b in 0..4 {
                            assert_eq!(
                                px[i + b],
                                want,
                                "r {r} ({dx},{dy}) right {right} byte {b}: CPU {}, mask {want}",
                                px[i + b]
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn pending_damage_inside_one_written_rectangle_is_not_copied_again() {
        let written = [(0, 0, 100, 50), (10, 60, 20, 20)];
        let pending = [
            (0, 0, 100, 50),  // the same rectangle
            (5, 5, 10, 10),   // inside the first
            (10, 60, 20, 20), // the second
            (90, 40, 20, 20), // across the first's edge
            (0, 55, 30, 30),  // around the second
            (200, 0, 1, 1),   // elsewhere
        ];
        assert_eq!(
            uncovered(&pending, &written),
            vec![(90, 40, 20, 20), (0, 55, 30, 30), (200, 0, 1, 1)]
        );
        assert_eq!(uncovered(&pending, &[]), pending.to_vec());
    }

    /// A fractional radius (radius * S not an integer) keeps the CPU path:
    /// `corner_coverage` takes an integer `r` and the corner square is `r`
    /// x `r`, so a fractional radius would not line up with it.
    #[test]
    fn integer_radius_recognizes_integer_and_fractional_radii() {
        assert!(integer_radius(12.0));
        assert!(integer_radius(15.0));
        assert!(integer_radius(24.0));
        assert!(integer_radius(30.0));
        assert!(!integer_radius(12.5));
        assert!(!integer_radius(15.1));
        assert!(!integer_radius(24.01));
        assert!(!integer_radius(30.3));
    }
}
