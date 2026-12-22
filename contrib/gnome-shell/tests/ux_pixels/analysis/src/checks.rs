//! The checks of one cell: every check is a number measured the same way on the bridged window (B) and on its
//! reference (R: uxpattern framed by GNOME's own Xwayland for the corners, the shadow's corner field, the header and
//! for input - v_sqbottom re-anchored the corners and the shadow's corners to R's own X11 frame, which rounds its
//! top only, the native libadwaita window for the shadow's side profiles, the client's own pixels for the content),
//! and a threshold. A check that cannot be computed (a shot, a window or a log missing)
//! is a FAIL with the reason, never a quiet pass.
//!
//! Geometry (logical px, the bridge's frame contract, src/xvfb/decor.rs): the window's frame rect in the shell's
//! window list is the visible window, the content plus the header on top (H logical px, the bridge log's "framed
//! (header H logical px": GNOME's own X11 title bar, 37 at the default font), kept while the window is maximised; the
//! content (W x H logical, W*S x H*S X px) starts H px below the frame's top; the header's top corners are rounded
//! (15 px) and the bottom corners are SQUARE, as GNOME's own X11 frame has them (v_sqbottom); the drop shadow lies
//! outside the frame and follows that shape.
//! A shot of the logical rect (x0, y0, w, h) has w*S x h*S px; a logical point (x, y) is shot px ((x-x0)*S, (y-y0)*S).
//! SPDX-License-Identifier: MIT
use crate::evidence::{Evidence, Shot};
use crate::img::{diff, near, Img};
use crate::locate::{self, Found};
use crate::pattern::{self, target_centres, C, CODE_BITS, CODE_CELL, CODE_X, CODE_Y, CORNERS};
use crate::proto;

/// The header's height when the bridge's log does not say it (GNOME's own X11 title bar at the default font).
pub const HEADER: i64 = 37;
pub const RADIUS: i64 = 15;
pub const BRI: &str = "uxpat-bri";
pub const NAT: &str = "uxnat";
pub const REF: &str = "uxpat-ref";

#[derive(Clone, Debug)]
pub struct Rec {
    pub cell: String,
    pub check: String,
    pub metric: String,
    pub r: f64,
    pub b: f64,
    pub thr: String,
    pub pass: bool,
    pub note: String,
}

pub fn fmt(v: f64) -> String {
    if v.is_nan() {
        "-".into()
    } else if v.fract() == 0.0 && v.abs() < 1e9 {
        format!("{}", v as i64)
    } else {
        format!("{v:.2}")
    }
}

impl Rec {
    pub fn line(&self) -> String {
        format!(
            "{:<14} {:<8} {:<46} R {:>7}  B {:>7}  {:<14} {}  {}",
            self.cell,
            self.check,
            self.metric,
            fmt(self.r),
            fmt(self.b),
            self.thr,
            if self.pass { "PASS" } else { "FAIL" },
            self.note
        )
    }
    pub fn json(&self) -> String {
        let num = |v: f64| {
            if v.is_finite() {
                format!("{v}")
            } else {
                "null".into()
            }
        };
        format!(
            "{{\"cell\":\"{}\",\"check\":\"{}\",\"metric\":\"{}\",\"R\":{},\"B\":{},\"threshold\":\"{}\",\"pass\":{},\"note\":\"{}\"}}",
            crate::json::escape(&self.cell),
            crate::json::escape(&self.check),
            crate::json::escape(&self.metric),
            num(self.r),
            num(self.b),
            crate::json::escape(&self.thr),
            self.pass,
            crate::json::escape(&self.note)
        )
    }
}

/// The metrics of each check class, with their thresholds (B against R or a constant): a cell's records are always
/// these, in this order, computed or not.
pub const METRICS: [(&str, &[(&str, &str)]); 6] = [
    (
        "corner",
        &[
            ("arc radius vs R's frame, worst corner (px)", "|B-R| <= 3"),
            ("R's rounded corners not rounded (of 2)", "B == 0"),
            ("client-coloured px outside the arc", "B == 0"),
            ("corner crop MAE vs R's frame, worst (0..255)", "B <= 8"),
            ("partly covered px on R's arcs", "B >= R/2"),
        ],
    ),
    (
        "origin",
        &[
            ("content (0,0) vs frame + header: dx px", "B == 0"),
            ("content (0,0) vs frame + header: dy px", "B == 0"),
            ("client px not at the frame's origin (%)", "B <= 0.5"),
            ("frame number shown vs painted", "B == R"),
            ("see-through rows between header and content", "B == 0"),
            ("wallpaper rows at the content's foot", "B == 0"),
        ],
    ),
    (
        "header",
        &[
            ("header height (px)", "B == R"),
            ("header width - content width (px)", "B == 0"),
            ("header crop MAE vs R's frame (0..255)", "B <= 8"),
            ("title ink contrast vs R's frame (0..255)", "|B-R| <= 24"),
            ("client px in the maximised header band", "B == 0"),
            ("maximised client rows below the header != the client's", "B == 0"),
        ],
    ),
    (
        "shadow",
        &[
            ("wallpaper px between window and shadow: left", "B == 0"),
            ("wallpaper px between window and shadow: right", "B == 0"),
            ("wallpaper px between window and shadow: bottom", "B == 0"),
            ("wallpaper px between window and shadow: top", "B == 0"),
            ("shadow profile MAE vs native, worst side", "B <= 8"),
            ("shadow MAE outside the corners vs R's frame", "B <= 8"),
            ("wallpaper px outside the bottom-left corner", "B <= R"),
        ],
    ),
    (
        "click",
        &[
            ("grid clicks received (of 9)", "B == 9"),
            ("worst |received - clicked| X px (grid)", "B <= 1.5"),
            ("press at the pointer's entry received", "B == R"),
        ],
    ),
    (
        "protocol",
        &[
            ("'invalid window geometry' warnings", "B == 0"),
            ("Wayland protocol errors (and bridge exits)", "B == 0"),
            ("committed buffers != destination x S", "B == 0"),
            ("window geometries outside their surface", "B == 0"),
        ],
    ),
];

/// One metric's measurement, in the order of METRICS.
struct M {
    r: f64,
    b: f64,
    pass: bool,
    note: String,
}

fn m(r: f64, b: f64, pass: bool, note: impl Into<String>) -> M {
    M {
        r,
        b,
        pass,
        note: note.into(),
    }
}

fn records(cell: &str, class: &str, got: Result<Vec<M>, String>) -> Vec<Rec> {
    let metrics = METRICS
        .iter()
        .find(|(c, _)| *c == class)
        .map(|(_, l)| *l)
        .unwrap_or(&[]);
    let round = |v: f64| (v * 100.0).round() / 100.0;
    // UXAN_MUTATE=CLASS: that class's checks pass whatever they measure (the selftest's mutation runs show that its
    // crafted defects then go unseen)
    if std::env::var("UXAN_MUTATE").is_ok_and(|v| v == class) {
        return metrics
            .iter()
            .map(|(metric, thr)| Rec {
                cell: cell.into(),
                check: class.into(),
                metric: (*metric).into(),
                r: f64::NAN,
                b: f64::NAN,
                thr: (*thr).into(),
                pass: true,
                note: "MUTATED: passes whatever it measures".into(),
            })
            .collect();
    }
    match got {
        Ok(ms) => metrics
            .iter()
            .zip(ms)
            .map(|((metric, thr), x)| Rec {
                cell: cell.into(),
                check: class.into(),
                metric: (*metric).into(),
                r: round(x.r),
                b: round(x.b),
                thr: (*thr).into(),
                pass: x.pass,
                note: x.note,
            })
            .collect(),
        Err(e) => metrics
            .iter()
            .map(|(metric, thr)| Rec {
                cell: cell.into(),
                check: class.into(),
                metric: (*metric).into(),
                r: f64::NAN,
                b: f64::NAN,
                thr: (*thr).into(),
                pass: false,
                note: format!("not computed: {e}"),
            })
            .collect(),
    }
}

// ---- pixels -------------------------------------------------------------------------------------------------------
/// The wallpaper itself (#00ff00, nothing over it).
pub fn is_wall(p: [u8; 3]) -> bool {
    near(p, [0, 255, 0], 2)
}

/// The wallpaper as the base harness counted it near a window (its check.rs `is_wall`): green >= 250, red and blue
/// < 64. It also counts a shadow too faint to see (green 250-252) as the wallpaper.
pub fn is_wall_base(p: [u8; 3]) -> bool {
    p[1] >= 250 && p[0] < 0x40 && p[2] < 0x40
}

/// How far out (logical px) a window's shadow is checked for the bare wallpaper (the base's 12 x S rows below the
/// content), and how far out the base's wallpaper test applies (its 8 px band beside the content).
pub const GAP_BAND: i64 = 12;
pub const GAP_BASE: i64 = 8;

/// Is `p`, `d` shot px outside a window's visible edge (d <= 0: inside it), the bare wallpaper? Within GAP_BASE x S px
/// of the edge the base's test, beyond it (where the native's shadow is as light as green 248) the wallpaper itself.
pub fn wall_at(p: [u8; 3], d: i64, s: i64) -> bool {
    if d <= GAP_BASE * s {
        is_wall_base(p)
    } else {
        is_wall(p)
    }
}

/// The desktop outside a window: the wallpaper, or the (black) shadow or ring over it.
pub fn is_outside(p: [u8; 3]) -> bool {
    p[0] <= 3 && p[2] <= 3 && p[1] >= 100
}

/// A colour that is neither the desktop nor black over it: the client's corner squares, the header.
pub fn client_coloured(p: [u8; 3]) -> bool {
    p[0] > 16 || p[2] > 16
}

fn darkness(p: [u8; 3]) -> f64 {
    255.0 - p[1] as f64
}

/// A window as a shot shows it: the visible rect in shot px.
#[derive(Clone, Copy, Debug)]
struct Vis {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

fn vis(shot: &Shot, s: i64, frame: (i64, i64, i64, i64)) -> Vis {
    Vis {
        x: (frame.0 - shot.rect.0) * s,
        y: (frame.1 - shot.rect.1) * s,
        w: frame.2 * s,
        h: frame.3 * s,
    }
}

/// The corner `c` (0 TL, 1 TR, 2 BL, 3 BR): its outermost pixel and the inward direction.
fn corner(v: Vis, c: usize) -> ((i64, i64), (i64, i64)) {
    let left = c.is_multiple_of(2);
    let x = if left { v.x } else { v.x + v.w - 1 };
    let y = if c < 2 { v.y } else { v.y + v.h - 1 };
    (
        (x, y),
        (if left { 1 } else { -1 }, if c < 2 { 1 } else { -1 }),
    )
}

fn at(img: &Img, c: ((i64, i64), (i64, i64)), i: i64, j: i64) -> [u8; 3] {
    img.get(c.0 .0 + c.1 .0 * i, c.0 .1 + c.1 .1 * j)
}

/// The corner's radius (px) from the area it cuts off: the desktop px in its n x n box are r^2 (1 - pi/4).
fn radius(img: &Img, c: ((i64, i64), (i64, i64)), n: i64) -> f64 {
    let mut a = 0;
    for j in 0..n {
        for i in 0..n {
            if is_outside(at(img, c, i, j)) {
                a += 1;
            }
        }
    }
    (a as f64 / (1.0 - std::f64::consts::FRAC_PI_4)).sqrt()
}

/// Client-coloured px of a corner's box beyond its arc (radius r, 1 px of antialiasing allowed).
fn coloured_outside(img: &Img, c: ((i64, i64), (i64, i64)), n: i64, r: f64) -> usize {
    let mut k = 0;
    for j in 0..n {
        for i in 0..n {
            let (u, v) = (i as f64 + 0.5, j as f64 + 0.5);
            let outside = u < r && v < r && ((r - u).powi(2) + (r - v).powi(2)).sqrt() > r + 1.0;
            if outside && client_coloured(at(img, c, i, j)) {
                k += 1;
            }
        }
    }
    k
}

/// MAE (0..255, all channels) of two corners' boxes: n px inward, `out` px outward.
fn corner_mae(
    a: &Img,
    ca: ((i64, i64), (i64, i64)),
    b: &Img,
    cb: ((i64, i64), (i64, i64)),
    n: i64,
    out: i64,
) -> f64 {
    let (mut sum, mut cnt) = (0.0, 0.0);
    for j in -out..n {
        for i in -out..n {
            let (p, q) = (at(a, ca, i, j), at(b, cb, i, j));
            for ch in 0..3 {
                sum += (p[ch] as f64 - q[ch] as f64).abs();
            }
            cnt += 3.0;
        }
    }
    sum / cnt
}

/// Partly covered px of a corner's box: neither the desktop nor `colour` (the arc's antialiasing).
fn partial(img: &Img, c: ((i64, i64), (i64, i64)), n: i64, colour: [u8; 3]) -> usize {
    let mut k = 0;
    for j in 0..n {
        for i in 0..n {
            let p = at(img, c, i, j);
            if !is_outside(p) && diff(p, colour) > 12 {
                k += 1;
            }
        }
    }
    k
}

/// The run of window (not desktop) px through (x, y) along a row: (first, last).
fn run_x(img: &Img, x: i64, y: i64) -> (i64, i64) {
    let (mut a, mut b) = (x, x);
    while !is_outside(img.get(a - 1, y)) && img.inside(a - 1, y) {
        a -= 1;
    }
    while !is_outside(img.get(b + 1, y)) && img.inside(b + 1, y) {
        b += 1;
    }
    (a, b)
}

/// Window px rows directly above row y at column x.
fn rows_above(img: &Img, x: i64, y: i64) -> i64 {
    let mut n = 0;
    while img.inside(x, y - n - 1) && !is_outside(img.get(x, y - n - 1)) {
        n += 1;
    }
    n
}

fn mae_rect(a: &Img, ax: i64, ay: i64, b: &Img, bx: i64, by: i64, w: i64, h: i64) -> f64 {
    let (mut sum, mut cnt) = (0.0, 0.0);
    for j in 0..h {
        for i in 0..w {
            let (p, q) = (a.get(ax + i, ay + j), b.get(bx + i, by + j));
            for ch in 0..3 {
                sum += (p[ch] as f64 - q[ch] as f64).abs();
            }
            cnt += 3.0;
        }
    }
    if cnt == 0.0 {
        f64::NAN
    } else {
        sum / cnt
    }
}

/// The most frequent colour of a rect (the header's background).
fn mode(img: &Img, x: i64, y: i64, w: i64, h: i64) -> [u8; 3] {
    let mut counts: std::collections::HashMap<[u8; 3], usize> = std::collections::HashMap::new();
    for j in 0..h {
        for i in 0..w {
            *counts.entry(img.get(x + i, y + j)).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(c, n)| (*n, *c))
        .map(|(c, _)| c)
        .unwrap_or([0, 0, 0])
}

// ---- the views: each window's shot and visible rect ---------------------------------------------------------------
struct View<'a> {
    img: &'a Img,
    v: Vis,
}

fn view<'a>(e: &'a Evidence, shot: &str, state: &str, title: &str) -> Result<View<'a>, String> {
    let sh = e.shot(shot)?;
    let f = e.frame(state, title)?;
    Ok(View {
        img: &sh.img,
        v: vis(sh, e.s, f),
    })
}

/// The bridged window's header height (logical px): its log's `framed (header H logical px`, else [`HEADER`].
pub fn header_h(e: &Evidence) -> i64 {
    e.bridge_log
        .as_deref()
        .and_then(|l| l.split("framed (header ").nth(1))
        .and_then(|r| r.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(HEADER)
}

/// The bridged window's view, its content's expected origin (shot px) and the client found in it.
fn bridged(e: &Evidence) -> Result<(View<'_>, (i64, i64), Found), String> {
    let b = view(e, "bri", "bri", BRI)?;
    let want = (b.v.x, b.v.y + header_h(e) * e.s);
    let f = locate::locate(b.img, e.content.0 * e.s, e.content.1 * e.s, 1);
    Ok((b, want, f))
}

/// The native window's view and its content's origin (the header's height above it: its frame's h - H).
fn native(e: &Evidence) -> Result<(View<'_>, (i64, i64)), String> {
    let n = view(e, "nat", "nat", NAT)?;
    let hdr = n.v.h - e.content.1 * e.s;
    Ok((View { img: n.img, v: n.v }, (n.v.x, n.v.y + hdr)))
}

/// R's frame: the same client framed by GNOME's own Xwayland (the header's reference), its view and its content's
/// origin (its title bar above it: its frame's h - H).
fn reference(e: &Evidence) -> Result<(View<'_>, (i64, i64)), String> {
    let r = view(e, "ref", "ref", REF)?;
    let hdr = r.v.h - e.content.1 * e.s;
    Ok((View { img: r.img, v: r.v }, (r.v.x, r.v.y + hdr)))
}

// ---- corner -------------------------------------------------------------------------------------------------------
fn corner_class(e: &Evidence) -> Result<Vec<M>, String> {
    let s = e.s;
    let (b, _, _) = bridged(e)?;
    // v_sqbottom (review C6): the shape's reference is the same client framed by GNOME's own Xwayland (the frames
    // client), which rounds its top corners and squares its bottom; comparing B's corners with the native libadwaita
    // window (round on all four) let a bridge that rounded its bottom corners pass them all.
    let (n, _) = reference(e)?;
    let box_n = (RADIUS * s + 2).min(C - 1);
    let (mut worst_dr, mut flat, mut col_b, mut col_r, mut worst_mae) = (0.0f64, 0, 0, 0, 0.0f64);
    let (mut rr, mut rb) = (Vec::new(), Vec::new());
    let (mut part_b, mut part_r) = (0, 0);
    // the header's own colour, for counting the top arcs' antialiasing px (their mix with the desktop)
    let hc = mode(n.img, n.v.x + 40 * s, n.v.y + 8 * s, 80 * s, 8 * s);
    for (c, colour) in CORNERS.iter().enumerate() {
        let (cb, cn) = (corner(b.v, c), corner(n.v, c));
        let (r_b, r_n) = (radius(b.img, cb, box_n), radius(n.img, cn, box_n));
        rr.push(r_n);
        rb.push(r_b);
        worst_dr = worst_dr.max((r_b - r_n).abs());
        // a corner R rounds (its top two; the bottom two read 0) that B has cut flat
        if r_n >= 4.0 && r_b < 0.5 * r_n {
            flat += 1;
        }
        col_b += coloured_outside(b.img, cb, box_n, r_n);
        col_r += coloured_outside(n.img, cn, box_n, r_n);
        worst_mae = worst_mae.max(corner_mae(b.img, cb, n.img, cn, box_n, 3 * s));
        // antialiasing px of R's arcs: the header's colour at the top, the client's corner square at the bottom
        // (v_sqbottom: the square bottom has none, so a bridge that rounds it shows px R does not, and one that
        // cuts the top with no antialiasing shows none where R has its ramp)
        let own = if c < 2 { hc } else { *colour };
        part_b += partial(b.img, cb, box_n, own);
        part_r += partial(n.img, cn, box_n, own);
    }
    let rs = |v: &[f64]| {
        v.iter()
            .map(|r| format!("{r:.1}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mean_r = rr.iter().sum::<f64>() / 4.0;
    Ok(vec![
        m(
            mean_r,
            worst_dr,
            worst_dr <= 3.0,
            format!("radius px TL TR BL BR: B {} / R {}", rs(&rb), rs(&rr)),
        ),
        m(
            0.0,
            flat as f64,
            flat == 0,
            "R's rounded (top) corners whose B radius is under half R's",
        ),
        m(
            col_r as f64,
            col_b as f64,
            col_b == 0,
            "V1: px beyond R's arc in a client or header colour (R: R's frame's own)",
        ),
        m(
            0.0,
            worst_mae,
            worst_mae <= 8.0,
            format!("{box_n} px boxes plus {} px outside, 4 corners", 3 * s),
        ),
        m(
            part_r as f64,
            part_b as f64,
            2.0 * part_b as f64 >= part_r as f64,
            "V1: the arcs of R's frame are antialiased, not cut with a binary edge (R: R's own partly covered px; \
             v_sqbottom: its square bottom contributes none)",
        ),
    ])
}

// ---- origin -------------------------------------------------------------------------------------------------------
fn origin_class(e: &Evidence) -> Result<Vec<M>, String> {
    let s = e.s;
    let (cw, ch) = (e.content.0 * s, e.content.1 * s);
    let (b, want, f) = bridged(e)?;
    let (n, nwant) = native(e)?;
    let (dx, dy) = (f.x - want.0, f.y - want.1);
    let found_note = format!(
        "client found at {},{} ({} of {} markers), expected {},{}",
        f.x, f.y, f.matched, f.total, want.0, want.1
    );
    let frame = locate::read_frame(b.img, want.0, want.1, 1);
    let skip_code = frame.is_none();
    let skip = |x: i64, y: i64| {
        let bottom_sq = y >= ch - C && (x < C || x >= cw - C);
        let code = (CODE_Y..CODE_Y + CODE_CELL).contains(&y)
            && (CODE_X..CODE_X + CODE_BITS * CODE_CELL).contains(&x);
        bottom_sq || (skip_code && code)
    };
    let (bad, total) =
        locate::mismatch(b.img, cw, ch, frame.unwrap_or(0), 1, want.0, want.1, &skip);
    let pct = bad as f64 * 100.0 / total.max(1) as f64;
    // the rows between the header and the content: desktop px directly above the content's first row
    let gap = |img: &Img, x0: i64, top: i64| -> i64 {
        [cw / 4, cw / 2, 3 * cw / 4]
            .iter()
            .map(|dx| {
                let mut k = 0;
                while k < header_h(e) * s && is_outside(img.get(x0 + dx, top - 1 - k)) {
                    k += 1;
                }
                k
            })
            .max()
            .unwrap_or(0)
    };
    let (gap_b, gap_r) = (
        gap(b.img, want.0, if f.found { f.y } else { want.1 }),
        gap(n.img, nwant.0, nwant.1),
    );
    // the content's foot: its last 52 x S rows and the 12 x S rows under it (the base's band below the content), at
    // its middle column, are never the bare wallpaper
    let foot = |img: &Img, x0: i64, y0: i64| {
        (y0 + ch - (header_h(e) + 6) * s..y0 + ch + GAP_BAND * s)
            .filter(|&y| wall_at(img.get(x0 + cw / 2, y), y - (y0 + ch) + 1, s))
            .count()
    };
    let (foot_b, foot_r) = (foot(b.img, want.0, want.1), foot(n.img, nwant.0, nwant.1));
    Ok(vec![
        m(
            0.0,
            if f.found { dx as f64 } else { f64::NAN },
            f.found && dx == 0,
            found_note.clone(),
        ),
        m(
            0.0,
            if f.found { dy as f64 } else { f64::NAN },
            f.found && dy == 0,
            "V2: at S=2 the content was 6, 46 X px off",
        ),
        m(
            0.0,
            pct,
            bad * 200 <= total,
            format!(
                "{bad} of {total} client px differ at the expected origin{}",
                if skip_code {
                    " (frame code unreadable, left out)"
                } else {
                    ""
                }
            ),
        ),
        m(
            0.0,
            frame.map(|v| v as f64).unwrap_or(f64::NAN),
            frame == Some(0),
            "the framed shot is taken before any click: frame 0",
        ),
        m(
            gap_r as f64,
            gap_b as f64,
            gap_b == 0,
            "V2: the header's last row touches the content's first row",
        ),
        m(
            foot_r as f64,
            foot_b as f64,
            foot_b == 0,
            format!(
                "V2: no unwritten (transparent) rows in the content's last {} px and the {} px below it",
                (header_h(e) + 6) * s,
                GAP_BAND * s
            ),
        ),
    ])
}

// ---- header -------------------------------------------------------------------------------------------------------
fn header_class(e: &Evidence) -> Result<Vec<M>, String> {
    let s = e.s;
    let hh = header_h(e);
    let cw = e.content.0 * s;
    let (b, want, _) = bridged(e)?;
    // R's frame (the same client on GNOME's own Xwayland, a GNOME session's libadwaita frame) is the header's
    // reference
    let (n, nwant) = reference(e)?;
    // height: window px rows above the content's first row, at a quarter of the width (clear of title and buttons)
    let (h_b, h_r) = (
        rows_above(b.img, want.0 + cw / 4, want.1),
        rows_above(n.img, nwant.0 + cw / 4, nwant.1),
    );
    // width: the window px run through the header's middle row
    let mid = |y: i64| y - hh * s / 2;
    let (a_b, z_b) = run_x(b.img, want.0 + cw / 4, mid(want.1));
    let (a_r, z_r) = run_x(n.img, nwant.0 + cw / 4, mid(nwant.1));
    let (w_b, w_r) = (z_b - a_b + 1 - cw, z_r - a_r + 1 - cw);
    // the header band left of the title (x 40..120 logical px of the content), its full height
    let (bx, bw, bh) = (40 * s, 80 * s, hh * s);
    let crop = mae_rect(
        b.img,
        want.0 + bx,
        want.1 - bh,
        n.img,
        nwant.0 + bx,
        nwant.1 - bh,
        bw,
        bh,
    );
    // the title's ink: the largest difference from the header's colour in the middle third of the header
    let ink = |img: &Img, x0: i64, y0: i64| -> f64 {
        let bg = mode(img, x0 + bx, y0 - bh, bw, bh);
        let mut best = 0u8;
        for y in y0 - bh + 8 * s..y0 - 8 * s {
            for x in x0 + cw / 3..x0 + 2 * cw / 3 {
                best = best.max(diff(img.get(x, y), bg));
            }
        }
        best as f64
    };
    let (ink_b, ink_r) = (ink(b.img, want.0, want.1), ink(n.img, nwant.0, nwant.1));
    let mut out = vec![
        m(
            h_r as f64,
            h_b as f64,
            h_b == h_r,
            format!(
                "window px rows above the content's first row (expected {} = H x S, as R's)",
                hh * s
            ),
        ),
        m(
            w_r as f64,
            w_b as f64,
            w_b == 0,
            "V4 (U2): the header spans the content, not the surface with its margins",
        ),
        m(
            0.0,
            crop,
            crop <= 8.0,
            "the header band left of the title, full height",
        ),
        m(
            ink_r,
            ink_b,
            (ink_b - ink_r).abs() <= 24.0,
            format!(
                "the header shows the focused window's state, {} scheme (backdrop: half the ink)",
                e.scheme
            ),
        ),
    ];
    // the maximised window keeps its header (GNOME's own Xwayland keeps the title bar): its top H x S rows are the
    // header, the client's first row is right below them (V3, U3: no header over the client's own rows)
    match maximised(e) {
        Ok((client, bad, total)) => {
            out.push(m(
                0.0,
                client as f64,
                client == 0,
                format!("client-coloured px in the top {} rows (the header)", hh * s),
            ));
            out.push(m(
                0.0,
                bad as f64,
                bad == 0,
                format!(
                    "V3 (U3): {bad} of {total} px of the {} rows below the header differ from the client's frame",
                    6 * s
                ),
            ));
        }
        Err(err) => {
            for _ in 0..2 {
                out.push(m(f64::NAN, f64::NAN, false, format!("not computed: {err}")));
            }
        }
    }
    Ok(out)
}

/// The maximised shot against the client's own frame: (px of the top H x S rows that are not the header's colour,
/// px of the 6 x S rows below them that differ from the client's frame, px compared there). The maximised window keeps
/// its header, as GNOME's own Xwayland keeps an X11 window's title bar: the client is the frame less the header.
fn maximised(e: &Evidence) -> Result<(usize, usize, usize), String> {
    let s = e.s;
    let hh = header_h(e);
    let sh = e.shot("max")?;
    let f = e.frame("max", BRI)?;
    let st = e
        .states
        .get("max")
        .and_then(|d| d.win(BRI))
        .ok_or("no maximised window list")?;
    if !st.max {
        return Err("the bridged window is not maximised in the max window list".into());
    }
    let (mw, mh) = e
        .max_client
        .ok_or("no max_client= (the maximised client's size)")?;
    if (mw, mh) != (f.2 * s, (f.3 - hh) * s) {
        return Err(format!(
            "the client is {mw}x{mh} X px, its maximised frame {}x{} logical less the {hh} px header",
            f.2, f.3
        ));
    }
    let n = e.max_frame.ok_or("no max_frame=")?;
    let v = vis(sh, s, f);
    let model = pattern::pattern(mw, mh, n);
    let (b, _, _) = bridged(e)?;
    let hc = mode(b.img, b.v.x + 40 * s, b.v.y, 80 * s, hh * s);
    let head = (hh * s).min(sh.img.h as i64 - v.y);
    let mut client = 0;
    for y in 0..head {
        for x in 0..v.w {
            let p = sh.img.get(v.x + x, v.y + y);
            // a header px: its colour, or its title's and controls' ink, never a colour of the client's frame
            if !near(p, hc, 6) && diff(p, model.get(x, y)) <= 2 {
                client += 1;
            }
        }
    }
    let rows = (6 * s).min(sh.img.h as i64 - v.y - head);
    let (mut bad, mut total) = (0, 0);
    for y in 0..rows.max(0) {
        for x in 0..v.w {
            total += 1;
            if diff(sh.img.get(v.x + x, v.y + head + y), model.get(x, y)) > 2 {
                bad += 1;
            }
        }
    }
    if total == 0 {
        return Err("the maximised shot ends at the header".into());
    }
    Ok((client, bad, total))
}

// ---- shadow -------------------------------------------------------------------------------------------------------
/// Bare wallpaper px (`wall_at`) in the band of `w` px just outside one side (0 left, 1 right, 2 bottom, 3 top) of the
/// visible rect, along the side between its corners' arcs.
fn side_gap(img: &Img, v: Vis, side: usize, w: i64, skip: i64, s: i64) -> usize {
    let mut k = 0;
    let (len, horizontal) = if side < 2 { (v.h, false) } else { (v.w, true) };
    for t in skip..len - skip {
        for d in 1..=w {
            let (x, y) = match (side, horizontal) {
                (0, _) => (v.x - d, v.y + t),
                (1, _) => (v.x + v.w - 1 + d, v.y + t),
                (2, _) => (v.x + t, v.y + v.h - 1 + d),
                _ => (v.x + t, v.y - d),
            };
            if wall_at(img.get(x, y), d, s) {
                k += 1;
            }
        }
    }
    k
}

/// The darkness profile (255 - green, 0..255) outward from the middle of one side, averaged over a span along it.
fn profile(img: &Img, v: Vis, side: usize, len: i64, span: i64) -> Vec<f64> {
    (1..=len)
        .map(|d| {
            let mut sum = 0.0;
            for t in -span / 2..span / 2 {
                let (x, y) = match side {
                    0 => (v.x - d, v.y + v.h / 2 + t),
                    1 => (v.x + v.w - 1 + d, v.y + v.h / 2 + t),
                    2 => (v.x + v.w / 2 + t, v.y + v.h - 1 + d),
                    _ => (v.x + v.w / 2 + t, v.y - d),
                };
                sum += darkness(img.get(x, y));
            }
            sum / span as f64
        })
        .collect()
}

fn shadow_class(e: &Evidence) -> Result<Vec<M>, String> {
    let s = e.s;
    let (b, _, _) = bridged(e)?;
    let (n, _) = native(e)?;
    let skip = (RADIUS + 2) * s;
    let mut out = Vec::new();
    // the band is the base's: its 8 px beside the content and its 12 x S rows below it, here on all four sides
    let band = GAP_BAND * s;
    for side in [0usize, 1, 2, 3] {
        let (gb, gr) = (
            side_gap(b.img, b.v, side, band, skip, s),
            side_gap(n.img, n.v, side, band, skip, s),
        );
        out.push(m(
            gr as f64,
            gb as f64,
            gb == 0,
            format!(
                "V4: bare wallpaper within {band} px of the visible edge (green >= 250, red and blue < 64 to {} px; \
                 within 2 of #00ff00 beyond)",
                GAP_BASE * s
            ),
        ));
    }
    let len = 12 * s;
    let (mut worst, mut worst_side) = (0.0f64, 0);
    let mut sides = Vec::new();
    for side in 0..4 {
        let (pb, pr) = (
            profile(b.img, b.v, side, len, 16 * s),
            profile(n.img, n.v, side, len, 16 * s),
        );
        let mae = pb.iter().zip(&pr).map(|(x, y)| (x - y).abs()).sum::<f64>() / len as f64;
        sides.push(format!("{mae:.1}"));
        if mae > worst {
            worst = mae;
            worst_side = side;
        }
    }
    let names = ["left", "right", "bottom", "top"];
    out.push(m(
        0.0,
        worst,
        worst <= 8.0,
        format!(
            "{len} px outward, MAE left/right/bottom/top {} (worst {})",
            sides.join("/"),
            names[worst_side]
        ),
    ));
    // around the corners: the desktop/shadow px of the box, B against R's own frame (v_sqbottom: R's shadow shape is
    // the window's - rounded top, square bottom; the native window is round on all four and is not the shape's bar)
    let (r, _) = reference(e)?;
    // 6 logical px, not 12: with 12 the rounded bottom's shadow passed at S = 1 (6.87; 9.15 with 6)
    let ext = 6 * s;
    let box_n = (RADIUS * s + 2).min(C - 1);
    let (mut sum, mut cnt) = (0.0, 0.0);
    let mut worst_corner = 0.0f64;
    for c in 0..4 {
        let (cb, cn) = (corner(b.v, c), corner(r.v, c));
        let (mut cs, mut cc) = (0.0, 0.0);
        for j in -ext..box_n {
            for i in -ext..box_n {
                let q = at(r.img, cn, i, j);
                if !is_outside(q) {
                    continue;
                }
                cs += (darkness(at(b.img, cb, i, j)) - darkness(q)).abs();
                cc += 1.0;
            }
        }
        if cc > 0.0 {
            worst_corner = worst_corner.max(cs / cc);
        }
        sum += cs;
        cnt += cc;
    }
    let corner_mae = if cnt > 0.0 { sum / cnt } else { f64::NAN };
    out.push(m(
        0.0,
        worst_corner,
        corner_mae <= 8.0 && worst_corner <= 8.0,
        format!(
            "V4/v_sqbottom: the shadow follows R's frame's shape, worst corner ({cnt} px within {ext} px)"
        ),
    ));
    // the bottom-left corner's box: to the corner pixel it shows the client, never the bare wallpaper (V4: a shadow
    // of the surface box with its margins leaves the wallpaper there; v_sqbottom: a rounded bottom cuts the corner
    // and shows it too)
    let bl = |img: &Img, v: Vis| -> usize {
        let c = corner(v, 2);
        (0..box_n)
            .flat_map(|j| (0..box_n).map(move |i| (i, j)))
            .filter(|&(i, j)| is_wall(at(img, c, i, j)))
            .count()
    };
    let (wb, wr) = (bl(b.img, b.v), bl(r.img, r.v));
    out.push(m(
        wr as f64,
        wb as f64,
        wb <= wr,
        format!("bare wallpaper in the {box_n} px box of the bottom-left corner"),
    ));
    Ok(out)
}

// ---- click --------------------------------------------------------------------------------------------------------
/// The logical points to click for the 3 x 3 targets of a w x h client whose (0, 0) is at shot px (ox, oy) of a shot
/// of the logical rect at (x0, y0) at scale s, k shot px per client px: the integer logical point in the target's
/// centre pixel.
pub fn click_points(
    ox: i64,
    oy: i64,
    w: i64,
    h: i64,
    k: i64,
    s: i64,
    x0: i64,
    y0: i64,
) -> Vec<(i64, i64, i64)> {
    target_centres(w, h)
        .into_iter()
        .map(|(cell, cx, cy)| {
            let px = (2 * (ox + k * cx) + k) as f64 / 2.0;
            let py = (2 * (oy + k * cy) + k) as f64 / 2.0;
            (
                cell,
                x0 + (px / s as f64).floor() as i64,
                y0 + (py / s as f64).floor() as i64,
            )
        })
        .collect()
}

/// One client's clicks: (grid clicks received, worst distance, the press at the entry received).
fn clicks_of(e: &Evidence, who: &str) -> Result<(usize, f64, bool, String), String> {
    let s = e.s;
    let (shot, title, w, h, k) = match who {
        "bri" => ("bri", BRI, e.content.0 * s, e.content.1 * s, 1),
        _ => (
            "ref",
            REF,
            e.content.0 * e.xs,
            e.content.1 * e.xs,
            (s / e.xs.max(1)).max(1),
        ),
    };
    let sh = e.shot(shot)?;
    let _ = e.frame(shot, title)?;
    let f = locate::locate(&sh.img, w, h, k);
    if !f.found {
        return Err(format!(
            "{who}: the client is not in its shot ({} of {} markers)",
            f.matched, f.total
        ));
    }
    let plan: Vec<(&str, (i64, i64))> = e
        .points
        .iter()
        .filter(|p| p.who == who)
        .map(|p| {
            (
                p.cell.as_str(),
                (
                    ((p.x - sh.rect.0) * s - f.x).div_euclid(k),
                    ((p.y - sh.rect.1) * s - f.y).div_euclid(k),
                ),
            )
        })
        .collect();
    if plan.iter().filter(|p| p.0 != "enter").count() != 9 {
        return Err(format!("{who}: the click plan has no 9 grid points"));
    }
    let got = e
        .clicks
        .get(who)
        .ok_or_else(|| format!("{who}: no click log"))?;
    let dist =
        |a: (i64, i64), b: (i64, i64)| (((a.0 - b.0).pow(2) + (a.1 - b.1).pow(2)) as f64).sqrt();
    let (mut i, mut grid, mut worst, mut entry) = (0usize, 0usize, 0.0f64, false);
    let mut notes = Vec::new();
    for (cell, want) in &plan {
        if *cell == "enter" {
            if i < got.len() && dist(got[i], *want) <= 1.5 {
                entry = true;
                i += 1;
            }
            continue;
        }
        match got.get(i) {
            Some(&g) => {
                let d = dist(g, *want);
                worst = worst.max(d);
                grid += 1;
                if d > 1.5 {
                    notes.push(format!(
                        "c{cell}: got {},{} want {},{}",
                        g.0, g.1, want.0, want.1
                    ));
                }
                i += 1;
            }
            None => notes.push(format!("c{cell}: none")),
        }
    }
    Ok((grid, worst, entry, notes.join("; ")))
}

fn click_class(e: &Evidence) -> Result<Vec<M>, String> {
    let (gb, wb, eb, nb) = clicks_of(e, "bri")?;
    let (gr, wr, er, _) = clicks_of(e, "ref")?;
    Ok(vec![
        m(
            gr as f64,
            gb as f64,
            gb == 9,
            if nb.is_empty() {
                "the 3 x 3 targets, each with the pointer resting on it".into()
            } else {
                nb.clone()
            },
        ),
        m(
            wr,
            wb,
            wb <= 1.5,
            "V2: X px between the point clicked (as the shot shows the client) and what it got",
        ),
        m(
            er as i64 as f64,
            eb as i64 as f64,
            eb == er,
            "a press that comes with the pointer's entry (a tap, a remote viewer's click)",
        ),
    ])
}

// ---- protocol -----------------------------------------------------------------------------------------------------
fn protocol_class(e: &Evidence) -> Result<Vec<M>, String> {
    let shell = e.shell_log.as_deref().ok_or("no shell log")?;
    let log = e.bridge_log.as_deref().ok_or("no bridge log")?;
    let alive = e.bridge_alive.ok_or("no bridge_alive=")?;
    let p = proto::analyse(log, e.s);
    if p.lines == 0 {
        return Err("the bridge log has no protocol lines (WAYLAND_DEBUG=client)".into());
    }
    let warn = shell.matches("invalid window geometry").count();
    let errors = p.errors.len() + usize::from(!alive);
    let bad = p
        .bad_buffers
        .first()
        .map(|(l, b, d)| {
            format!(
                ", first line {l}: buffer {}x{}, destination {}x{}",
                b.0, b.1, d.0, d.1
            )
        })
        .unwrap_or_default();
    let geo = p
        .bad_geometries
        .first()
        .map(|(l, g)| format!(", first line {l}: {g:?}"))
        .unwrap_or_default();
    Ok(vec![
        m(
            0.0,
            warn as f64,
            warn == 0,
            "GNOME Shell's log over the session",
        ),
        m(
            0.0,
            errors as f64,
            errors == 0,
            format!(
                "wl_display.error events {}, bridge {}",
                p.errors.len(),
                if alive { "alive" } else { "gone" }
            ),
        ),
        m(
            p.viewport_commits as f64,
            p.bad_buffers.len() as f64,
            p.bad_buffers.is_empty() && (e.s == 1 || p.viewport_commits > 0),
            format!("V6: R = the commits with a viewport{bad}"),
        ),
        m(
            p.geometries as f64,
            p.bad_geometries.len() as f64,
            p.bad_geometries.is_empty() && p.geometries > 0,
            format!("R = the geometries sent{geo}"),
        ),
    ])
}

// ---- a cell -------------------------------------------------------------------------------------------------------
pub fn all(e: &Evidence) -> Vec<Rec> {
    let cell = &e.name;
    let mut out = Vec::new();
    out.extend(records(cell, "corner", corner_class(e)));
    out.extend(records(cell, "origin", origin_class(e)));
    out.extend(records(cell, "header", header_class(e)));
    out.extend(records(cell, "shadow", shadow_class(e)));
    out.extend(records(cell, "click", click_class(e)));
    out.extend(records(cell, "protocol", protocol_class(e)));
    if let Some(a) = &e.aborted {
        for r in out.iter_mut() {
            r.note = format!("{} [session aborted: {a}]", r.note);
        }
    }
    out
}

pub fn run(dir: &str) -> (Vec<Rec>, Vec<String>) {
    match Evidence::load(dir) {
        Ok(e) => {
            let mut notes = Vec::new();
            for (k, v) in &e.shots {
                if let Err(err) = v {
                    notes.push(format!("shot {k}: {err}"));
                }
            }
            (all(&e), notes)
        }
        Err(err) => {
            let cell = dir
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(dir)
                .to_string();
            let out = METRICS
                .iter()
                .flat_map(|(class, _)| records(&cell, class, Err(err.clone())))
                .collect();
            (out, vec![format!("evidence: {err}")])
        }
    }
}

pub fn write(dir: &str, recs: &[Rec], notes: &[String]) -> std::io::Result<bool> {
    let mut json = String::new();
    let mut txt = String::new();
    for r in recs {
        json.push_str(&r.json());
        json.push('\n');
        txt.push_str(&r.line());
        txt.push('\n');
    }
    for n in notes {
        txt.push_str(&format!("note: {n}\n"));
    }
    let pass = !recs.is_empty() && recs.iter().all(|r| r.pass);
    std::fs::write(format!("{dir}/checks.jsonl"), json)?;
    std::fs::write(format!("{dir}/checks.txt"), txt)?;
    std::fs::write(
        format!("{dir}/verdict.txt"),
        if pass { "PASS\n" } else { "FAIL\n" },
    )?;
    Ok(pass)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grey window 100 x 100 logical px whose shadow (green 200) reaches 20 logical px out, on the wallpaper, at
    /// scale s; each (d, colour) of `at` repaints the column d px left of the window's left edge.
    fn scene(s: i64, at: &[(i64, [u8; 3])]) -> (Img, Vis) {
        let v = Vis {
            x: 40 * s,
            y: 40 * s,
            w: 100 * s,
            h: 100 * s,
        };
        let mut img = Img::new((180 * s) as usize, (180 * s) as usize, [0, 255, 0]);
        let r = 20 * s;
        for y in 0..img.h as i64 {
            for x in 0..img.w as i64 {
                let inside = x >= v.x && x < v.x + v.w && y >= v.y && y < v.y + v.h;
                let near = x >= v.x - r && x < v.x + v.w + r && y >= v.y - r && y < v.y + v.h + r;
                if inside {
                    img.set(x, y, [128, 128, 128]);
                } else if near {
                    img.set(x, y, [0, 200, 0]);
                }
            }
        }
        for &(d, c) in at {
            for y in v.y..v.y + v.h {
                img.set(v.x - d, y, c);
            }
        }
        (img, v)
    }

    #[test]
    fn the_gap_band_is_the_bases_12_s_deep_with_its_test_to_8_s() {
        for s in [1, 2] {
            let skip = (RADIUS + 2) * s;
            let len = (100 * s - 2 * skip) as usize;
            let gap = |at: &[(i64, [u8; 3])]| {
                let (img, v) = scene(s, at);
                side_gap(&img, v, 0, GAP_BAND * s, skip, s)
            };
            assert_eq!(gap(&[]), 0, "S={s}: a shadow all the way out");
            // the bare wallpaper at the band's last px (the base's 12 x S rows below the content), not beyond it
            assert_eq!(
                gap(&[(12 * s, [0, 255, 0])]),
                len,
                "S={s}: wallpaper at 12 x S px"
            );
            assert_eq!(
                gap(&[(12 * s + 1, [0, 255, 0])]),
                0,
                "S={s}: beyond the band"
            );
            // a shadow too faint to see (green 251) within the base's 8 x S px, but not beyond them
            assert_eq!(
                gap(&[(8 * s, [0, 251, 0])]),
                len,
                "S={s}: green 251 at 8 x S px"
            );
            assert_eq!(
                gap(&[(8 * s + 1, [0, 251, 0])]),
                0,
                "S={s}: green 251 beyond 8 x S px"
            );
        }
    }
}
