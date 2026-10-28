//! Exact rectangle algebra for DAMAGE subtract (a few rectangles at a time).
//!
//! Inputs may overlap; outputs need not be minimal but cover exactly the same
//! pixels, with no zero-sized rectangles. A result that grows past
//! [`MAX_RECTS`] collapses to its bounding box: a superset only makes a client
//! re-fetch more, never miss damage.

use x11rb_protocol::protocol::xproto::Rectangle;

const MAX_RECTS: usize = 64;

#[derive(Clone, Copy)]
struct Rect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Rect {
    fn from(r: Rectangle) -> Rect {
        let x0 = i32::from(r.x);
        let y0 = i32::from(r.y);
        Rect {
            x0,
            y0,
            x1: x0 + i32::from(r.width),
            y1: y0 + i32::from(r.height),
        }
    }

    fn non_empty(self) -> bool {
        self.x1 > self.x0 && self.y1 > self.y0
    }

    fn to_rect(self) -> Option<Rectangle> {
        if !self.non_empty() {
            return None;
        }
        let x0 = self.x0.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let y0 = self.y0.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let x1 = self.x1.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        let y1 = self.y1.clamp(i32::from(i16::MIN), i32::from(i16::MAX));
        (x1 > x0 && y1 > y0).then(|| Rectangle {
            x: x0 as i16,
            y: y0 as i16,
            width: (x1 - x0) as u16,
            height: (y1 - y0) as u16,
        })
    }
}

fn bbox_rects(rects: &[Rect]) -> Option<Rect> {
    let mut it = rects.iter().copied().filter(|r| r.non_empty());
    let first = it.next()?;
    let mut b = first;
    for r in it {
        b.x0 = b.x0.min(r.x0);
        b.y0 = b.y0.min(r.y0);
        b.x1 = b.x1.max(r.x1);
        b.y1 = b.y1.max(r.y1);
    }
    Some(b)
}

fn finish(mut rects: Vec<Rect>) -> Vec<Rectangle> {
    if rects.len() > MAX_RECTS {
        rects = bbox_rects(&rects).into_iter().collect();
    }
    rects.into_iter().filter_map(Rect::to_rect).collect()
}

/// The intersection of two rectangle lists (overlaps included as duplicates).
pub fn intersect(a: &[Rectangle], b: &[Rectangle]) -> Vec<Rectangle> {
    let mut out = Vec::new();
    for ra in a.iter().copied().map(Rect::from) {
        if !ra.non_empty() {
            continue;
        }
        for rb in b.iter().copied().map(Rect::from) {
            if !rb.non_empty() {
                continue;
            }
            let r = Rect {
                x0: ra.x0.max(rb.x0),
                y0: ra.y0.max(rb.y0),
                x1: ra.x1.min(rb.x1),
                y1: ra.y1.min(rb.y1),
            };
            if r.non_empty() {
                out.push(r);
            }
        }
    }
    finish(out)
}

fn minus_one(r: Rect, b: Rect) -> Vec<Rect> {
    if b.x1 <= r.x0 || b.x0 >= r.x1 || b.y1 <= r.y0 || b.y0 >= r.y1 {
        return vec![r];
    }
    let (ix0, ix1) = (r.x0.max(b.x0), r.x1.min(b.x1));
    let (iy0, iy1) = (r.y0.max(b.y0), r.y1.min(b.y1));
    let mut out = Vec::with_capacity(4);
    // full-height strips left and right of the cut, then the strips above and
    // below it within the cut's columns
    if r.x0 < ix0 {
        out.push(Rect {
            x0: r.x0,
            x1: ix0,
            y0: r.y0,
            y1: r.y1,
        });
    }
    if ix1 < r.x1 {
        out.push(Rect {
            x0: ix1,
            x1: r.x1,
            y0: r.y0,
            y1: r.y1,
        });
    }
    if r.y0 < iy0 {
        out.push(Rect {
            x0: ix0,
            x1: ix1,
            y0: r.y0,
            y1: iy0,
        });
    }
    if iy1 < r.y1 {
        out.push(Rect {
            x0: ix0,
            x1: ix1,
            y0: iy1,
            y1: r.y1,
        });
    }
    out
}

/// `a` minus `b`: every pixel in `a` that is not in `b`.
pub fn subtract(a: &[Rectangle], b: &[Rectangle]) -> Vec<Rectangle> {
    let cut: Vec<Rect> = b
        .iter()
        .copied()
        .map(Rect::from)
        .filter(|r| r.non_empty())
        .collect();
    let mut out = Vec::new();
    for ra in a.iter().copied().map(Rect::from) {
        if !ra.non_empty() {
            continue;
        }
        let mut pieces = vec![ra];
        for rb in &cut {
            let mut next = Vec::new();
            for p in pieces {
                next.extend(minus_one(p, *rb));
            }
            pieces = next;
            if pieces.is_empty() {
                break;
            }
            if pieces.len() > MAX_RECTS {
                pieces = bbox_rects(&pieces).into_iter().collect();
            }
        }
        out.extend(pieces);
        if out.len() > MAX_RECTS {
            out = bbox_rects(&out).into_iter().collect();
        }
    }
    finish(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i16, y: i16, width: u16, height: u16) -> Rectangle {
        Rectangle {
            x,
            y,
            width,
            height,
        }
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as u32
        }

        fn range(&mut self, n: u32) -> u32 {
            self.next() % n
        }
    }

    fn bitmap(rects: &[Rectangle], w: i32, h: i32) -> Vec<bool> {
        let mut bm = vec![false; (w * h) as usize];
        for r in rects {
            let (x0, y0) = (i32::from(r.x), i32::from(r.y));
            let (x1, y1) = (x0 + i32::from(r.width), y0 + i32::from(r.height));
            for y in y0.max(0)..y1.min(h) {
                for x in x0.max(0)..x1.min(w) {
                    bm[(y * w + x) as usize] = true;
                }
            }
        }
        bm
    }

    fn random_set(rng: &mut Lcg, max: u32) -> Vec<Rectangle> {
        let n = rng.range(max + 1);
        (0..n)
            .map(|_| {
                let x = rng.range(32);
                let y = rng.range(32);
                let w = 1 + rng.range(32 - x);
                let h = 1 + rng.range(32 - y);
                r(x as i16, y as i16, w as u16, h as u16)
            })
            .collect()
    }

    fn no_zero(rects: &[Rectangle]) {
        assert!(rects.iter().all(|r| r.width > 0 && r.height > 0));
    }

    #[test]
    fn intersect_matches_a_pixel_bitmap() {
        let mut rng = Lcg(0x1234_5678_9abc_def0);
        for _ in 0..300 {
            let a = random_set(&mut rng, 4);
            let b = random_set(&mut rng, 4);
            let got = intersect(&a, &b);
            no_zero(&got);
            let expected: Vec<bool> = bitmap(&a, 32, 32)
                .iter()
                .zip(bitmap(&b, 32, 32))
                .map(|(x, y)| *x && y)
                .collect();
            assert_eq!(bitmap(&got, 32, 32), expected, "a={a:?} b={b:?}");
        }
    }

    #[test]
    fn subtract_matches_a_pixel_bitmap() {
        let mut rng = Lcg(0x0fed_cba9_8765_4321);
        for _ in 0..300 {
            let a = random_set(&mut rng, 2);
            let b = random_set(&mut rng, 2);
            let got = subtract(&a, &b);
            no_zero(&got);
            let expected: Vec<bool> = bitmap(&a, 32, 32)
                .iter()
                .zip(bitmap(&b, 32, 32))
                .map(|(x, y)| *x && !y)
                .collect();
            assert_eq!(bitmap(&got, 32, 32), expected, "a={a:?} b={b:?}");
        }
    }

    #[test]
    fn empty_disjoint_contained_and_touching() {
        let a = [r(0, 0, 10, 10)];
        assert!(intersect(&[], &a).is_empty());
        assert!(intersect(&a, &[]).is_empty());
        assert_eq!(subtract(&a, &[]), a.to_vec());
        assert!(subtract(&[], &a).is_empty());

        // disjoint and edge-touching inputs leave `a` whole
        assert_eq!(subtract(&a, &[r(20, 0, 5, 5)]), a.to_vec());
        assert_eq!(subtract(&a, &[r(10, 0, 5, 5)]), a.to_vec());

        // a hole in the middle is four strips, exactly covering the rest
        let hole = subtract(&a, &[r(2, 2, 4, 4)]);
        no_zero(&hole);
        assert_eq!(bitmap(&hole, 10, 10), {
            let mut want = bitmap(&a, 10, 10);
            for x in 2..6 {
                for y in 2..6 {
                    want[y * 10 + x] = false;
                }
            }
            want
        });

        // containment: subtracting the whole leaves nothing, a part leaves a rim
        assert!(subtract(&a, &a).is_empty());
        assert_eq!(intersect(&a, &[r(5, 5, 20, 20)]), vec![r(5, 5, 5, 5)]);
    }
}
