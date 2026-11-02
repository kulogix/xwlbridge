//! Where a shot shows the client: the shot px of the client's (0, 0), found from the client's own markers (the four
//! corner squares place it roughly, then every sampled marker pixel decides it exactly), never from where the frame
//! says it should be. `k` is the shot px per client px: 1 for the bridged client and the native window (one X pixel
//! per device pixel), S / xs for the client on GNOME's own Xwayland (mutter scales it up, linearly filtered).
//! SPDX-License-Identifier: MIT
use crate::img::{near, Img};
use crate::pattern::*;

#[derive(Clone, Copy, Debug, Default)]
pub struct Found {
    pub found: bool,
    pub x: i64,
    pub y: i64,
    pub matched: usize,
    pub total: usize,
}

/// The client px a search compares: its border rows and columns, the targets' outlines, a grid over the squares and
/// the body. Left out: the bottom corner squares (the frame rounds the bottom corners), the frame code (it changes
/// with every click), and with k > 1 the outermost ring (its filtered pixels mix with what lies outside).
fn samples(w: i64, h: i64, k: i64) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let ring = if k > 1 { 1 } else { 0 };
    let keep = |x: i64, y: i64| {
        let bottom_sq = y >= h - C && (x < C || x >= w - C);
        let code = (CODE_Y..CODE_Y + CODE_CELL).contains(&y)
            && (CODE_X..CODE_X + CODE_BITS * CODE_CELL).contains(&x);
        let outer = x < ring || y < ring || x >= w - ring || y >= h - ring;
        !(bottom_sq || code || outer)
    };
    for y in 0..h {
        for x in 0..w {
            let border = x < 2 || y < 2 || x >= w - 2 || y >= h - 2;
            let grid = (x % 8 == 3 && y % 8 == 3)
                || ((x < C || x >= w - C) && y < C && x % 4 == 1 && y % 4 == 1);
            if (border || grid) && keep(x, y) {
                out.push((x, y));
            }
        }
    }
    for cell in 0..9 {
        let (tx, ty) = target_rect(w, h, cell);
        for i in -1..=TARGET {
            for (x, y) in [
                (tx + i, ty - 1),
                (tx + i, ty),
                (tx + i, ty + TARGET - 1),
                (tx + i, ty + TARGET),
                (tx - 1, ty + i),
                (tx, ty + i),
                (tx + TARGET - 1, ty + i),
                (tx + TARGET, ty + i),
            ] {
                if x >= 0 && y >= 0 && x < w && y < h && keep(x, y) {
                    out.push((x, y));
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn tol(k: i64) -> u8 {
    if k > 1 {
        6
    } else {
        2
    }
}

/// How many of the samples match the expected shot pixels with the client's (0, 0) at (ox, oy).
fn score(shot: &Img, exp: &Img, pts: &[(i64, i64)], k: i64, ox: i64, oy: i64) -> usize {
    let t = tol(k);
    let mut n = 0;
    for &(x, y) in pts {
        let mut ok = true;
        for j in 0..k {
            for i in 0..k {
                let (sx, sy) = (k * x + i, k * y + j);
                if !near(shot.get(ox + sx, oy + sy), exp.get(sx, sy), t) {
                    ok = false;
                }
            }
        }
        if ok {
            n += 1;
        }
    }
    n
}

/// The client (w x h client px, any frame number) in `shot` at k shot px per client px.
pub fn locate(shot: &Img, w: i64, h: i64, k: i64) -> Found {
    let exp = pattern(w, h, 0).upscale_linear(k);
    let pts = samples(w, h, k);
    let t = tol(k);
    // the corner squares' bounding boxes (with k > 1 their filtered edges are left out: 1 px inset)
    let mut bb = [(i64::MAX, i64::MAX, i64::MIN, i64::MIN); 4];
    for y in 0..shot.h as i64 {
        for x in 0..shot.w as i64 {
            let p = shot.get(x, y);
            for (q, c) in CORNERS.iter().enumerate() {
                if near(p, *c, t) {
                    let b = &mut bb[q];
                    *b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
                }
            }
        }
    }
    let inset = if k > 1 { 1 } else { 0 };
    let (cw, ch) = (w * k, h * k);
    let mut cands = Vec::new();
    for (q, b) in bb.iter().enumerate() {
        if b.0 > b.2 {
            continue;
        }
        let (x0, y0, x1, y1) = (b.0 - inset, b.1 - inset, b.2 + inset, b.3 + inset);
        cands.push(match q {
            0 => (x0, y0),
            1 => (x1 - (cw - 1), y0),
            2 => (x0, y1 - (ch - 1)),
            _ => (x1 - (cw - 1), y1 - (ch - 1)),
        });
    }
    let r = 2 + inset;
    let mut best = Found {
        total: pts.len(),
        ..Found::default()
    };
    for &(cx, cy) in &cands {
        for dy in -r..=r {
            for dx in -r..=r {
                let (ox, oy) = (cx + dx, cy + dy);
                let m = score(shot, &exp, &pts, k, ox, oy);
                if m > best.matched {
                    best = Found {
                        found: false,
                        x: ox,
                        y: oy,
                        matched: m,
                        total: pts.len(),
                    };
                }
            }
        }
    }
    best.found = best.total > 0 && best.matched * 10 >= best.total * 9;
    best
}

/// The frame number the client shows at (ox, oy): its code cells' centres (None if a cell is neither colour or the
/// check byte disagrees).
pub fn read_frame(shot: &Img, ox: i64, oy: i64, k: i64) -> Option<u32> {
    let mut wd = 0u32;
    for i in 0..CODE_BITS {
        let (x, y) = (
            CODE_X + i * CODE_CELL + CODE_CELL / 2,
            CODE_Y + CODE_CELL / 2,
        );
        let p = shot.get(ox + k * x, oy + k * y);
        if near(p, MID, tol(k)) {
            wd |= 1 << i;
        } else if !near(p, BODY, tol(k)) {
            return None;
        }
    }
    frame_of(wd)
}

/// The client px (all of them but those `skip` leaves out) that differ from frame n at (ox, oy): (differing, compared).
pub fn mismatch(
    shot: &Img,
    w: i64,
    h: i64,
    n: u32,
    k: i64,
    ox: i64,
    oy: i64,
    skip: &dyn Fn(i64, i64) -> bool,
) -> (usize, usize) {
    let exp = pattern(w, h, n).upscale_linear(k);
    let ring = if k > 1 { 1 } else { 0 };
    let t = tol(k);
    let (mut bad, mut total) = (0, 0);
    for y in ring..h - ring {
        for x in ring..w - ring {
            if skip(x, y) {
                continue;
            }
            total += 1;
            let mut ok = true;
            for j in 0..k {
                for i in 0..k {
                    let (sx, sy) = (k * x + i, k * y + j);
                    if !near(shot.get(ox + sx, oy + sy), exp.get(sx, sy), t) {
                        ok = false;
                    }
                }
            }
            if !ok {
                bad += 1;
            }
        }
    }
    (bad, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(w: i64, h: i64, n: u32, k: i64, ox: i64, oy: i64) -> Img {
        let pat = pattern(w, h, n).upscale_linear(k);
        let mut shot = Img::new(
            (w * k + 2 * ox) as usize,
            (h * k + 2 * oy) as usize,
            [0, 255, 0],
        );
        for y in 0..pat.h as i64 {
            for x in 0..pat.w as i64 {
                shot.set(ox + x, oy + y, pat.get(x, y));
            }
        }
        shot
    }

    #[test]
    fn finds_the_client_exactly_at_1_and_2() {
        for k in [1, 2] {
            let shot = placed(300, 240, 5, k, 37, 51);
            let f = locate(&shot, 300, 240, k);
            assert!(f.found, "k {k}: {f:?}");
            assert_eq!((f.x, f.y), (37, 51), "k {k}");
            assert_eq!(read_frame(&shot, f.x, f.y, k), Some(5));
        }
    }

    #[test]
    fn a_one_pixel_offset_is_a_mismatch() {
        let shot = placed(150, 110, 0, 1, 20, 20);
        let none = |_: i64, _: i64| false;
        assert_eq!(mismatch(&shot, 150, 110, 0, 1, 20, 20, &none).0, 0);
        assert!(mismatch(&shot, 150, 110, 0, 1, 21, 20, &none).0 > 300);
        assert!(mismatch(&shot, 150, 110, 0, 1, 20, 19, &none).0 > 300);
    }
}
