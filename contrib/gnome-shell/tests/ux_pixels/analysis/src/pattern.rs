//! uxpattern.py's frames, pixel for pixel (`row_runs` is the same function as the client's): the model every check
//! compares a shot with. `run_ux_pixels.sh` compares `uxan patcrc` with `uxpattern.py --crc` before any cell, so the
//! two can never drift apart unnoticed.
//! SPDX-License-Identifier: MIT
use crate::img::Img;

/// The corner squares' side (client px): the arc's cut region of a 15 logical px radius lies inside it at S <= 2.
pub const C: i64 = 32;
pub const TARGET: i64 = 30;
pub const WHITE: [u8; 3] = [255, 255, 255];
pub const BLACK: [u8; 3] = [0, 0, 0];
pub const GREY: [u8; 3] = [0x7f, 0x7f, 0x7f];
pub const MID: [u8; 3] = [0x7b, 0x83, 0x7b];
pub const BODY: [u8; 3] = [0x01, 0x13, 0x01];
pub const TARGET_C: [u8; 3] = [0x30, 0x30, 0x30];
pub const CORNERS: [[u8; 3]; 4] = [
    [0xff, 0x40, 0x00],
    [0xc0, 0x00, 0xc0],
    [0x00, 0xa0, 0xff],
    [0xf0, 0xf0, 0x40],
];
pub const CODE_X: i64 = 40;
pub const CODE_Y: i64 = 4;
pub const CODE_CELL: i64 = 8;
pub const CODE_BITS: i64 = 16;

/// The frame number's 16-bit word: the number and its check byte.
pub fn word(n: u32) -> u32 {
    let n = n % 256;
    n | ((n ^ 0xa5) << 8)
}

/// The frame number a word read back encodes, if its check byte agrees.
pub fn frame_of(w: u32) -> Option<u32> {
    let n = w & 0xff;
    (w >> 8 == (n ^ 0xa5)).then_some(n)
}

/// (left, top) of the 30 x 30 target of grid cell 0..8, centred in its third.
pub fn target_rect(w: i64, h: i64, cell: i64) -> (i64, i64) {
    let (col, row) = (cell % 3, cell / 3);
    let (x0, x1) = (col * w / 3, (col + 1) * w / 3);
    let (y0, y1) = (row * h / 3, (row + 1) * h / 3);
    (
        x0 + (x1 - x0 - TARGET).div_euclid(2),
        y0 + (y1 - y0 - TARGET).div_euclid(2),
    )
}

/// The centre pixel of each target: (cell 0..8, x, y), client px.
pub fn target_centres(w: i64, h: i64) -> Vec<(i64, i64, i64)> {
    (0..9)
        .map(|c| {
            let (x, y) = target_rect(w, h, c);
            (c, x + TARGET / 2, y + TARGET / 2)
        })
        .collect()
}

fn middle_colour(h: i64, y: i64) -> Option<[u8; 3]> {
    match y {
        0 => Some(WHITE),
        1 => Some(BLACK),
        _ if y == h - 1 => Some(GREY),
        _ if y == h - 2 => Some(BLACK),
        _ => None,
    }
}

fn inner(runs: &mut Vec<(i64, i64, [u8; 3])>, w: i64, h: i64, n: u32, y: i64, x0: i64, x1: i64) {
    let mut marks: Vec<(i64, i64, [u8; 3])> = Vec::new();
    for cell in 0..9 {
        let (tx, ty) = target_rect(w, h, cell);
        if ty <= y && y < ty + TARGET {
            marks.push((tx, tx + TARGET, TARGET_C));
        }
    }
    if (CODE_Y..CODE_Y + CODE_CELL).contains(&y) {
        let wd = word(n);
        for i in 0..CODE_BITS {
            if (wd >> i) & 1 == 1 {
                let cx = CODE_X + i * CODE_CELL;
                marks.push((cx, cx + CODE_CELL, MID));
            }
        }
    }
    marks.sort_by_key(|a| (a.0, a.1, a.2));
    let mut x = x0;
    for (a, b, c) in marks {
        let (a, b) = (a.max(x0).max(x), b.min(x1));
        if a >= b {
            continue;
        }
        if a > x {
            put(runs, w, x, a, BODY);
        }
        put(runs, w, a, b, c);
        x = b;
    }
    if x < x1 {
        put(runs, w, x, x1, BODY);
    }
}

fn put(runs: &mut Vec<(i64, i64, [u8; 3])>, w: i64, x0: i64, x1: i64, c: [u8; 3]) {
    let (x0, x1) = (x0.max(0), x1.min(w));
    if x0 < x1 {
        runs.push((x0, x1, c));
    }
}

/// Frame n's row y as runs (x0, x1, colour), left to right, covering 0..w (uxpattern.py's `row_runs`).
pub fn row_runs(w: i64, h: i64, n: u32, y: i64) -> Vec<(i64, i64, [u8; 3])> {
    let mut runs = Vec::new();
    if y < C || y >= h - C {
        let (l, r) = if y < C {
            (CORNERS[0], CORNERS[1])
        } else {
            (CORNERS[2], CORNERS[3])
        };
        put(&mut runs, w, 0, C, l);
        match middle_colour(h, y) {
            Some(c) => put(&mut runs, w, C, w - C, c),
            None => inner(&mut runs, w, h, n, y, C, w - C),
        }
        put(&mut runs, w, w - C, w, r);
        return runs;
    }
    put(&mut runs, w, 0, 1, WHITE);
    put(&mut runs, w, 1, 2, BLACK);
    inner(&mut runs, w, h, n, y, 2, w - 2);
    put(&mut runs, w, w - 2, w - 1, BLACK);
    put(&mut runs, w, w - 1, w, GREY);
    runs
}

/// Frame n of a w x h client.
pub fn pattern(w: i64, h: i64, n: u32) -> Img {
    let mut img = Img::new(w as usize, h as usize, BLACK);
    for y in 0..h {
        for (x0, x1, c) in row_runs(w, h, n, y) {
            for x in x0..x1 {
                img.set(x, y, c);
            }
        }
    }
    img
}

/// The CRC-32 (zlib's) of frame n's RGB rows: what `uxpattern.py --crc` prints.
pub fn crc(w: i64, h: i64, n: u32) -> u32 {
    let img = pattern(w, h, n);
    let mut c = Crc32::new();
    for p in &img.px {
        c.update(p);
    }
    c.finish()
}

pub struct Crc32 {
    table: [u32; 256],
    v: u32,
}

impl Crc32 {
    pub fn new() -> Crc32 {
        let mut table = [0u32; 256];
        for (i, t) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *t = c;
        }
        Crc32 {
            table,
            v: 0xFFFF_FFFF,
        }
    }
    pub fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.v = self.table[((self.v ^ b as u32) & 0xff) as usize] ^ (self.v >> 8);
        }
    }
    pub fn finish(&self) -> u32 {
        self.v ^ 0xFFFF_FFFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_is_zlibs() {
        let mut c = Crc32::new();
        c.update(b"123456789");
        assert_eq!(c.finish(), 0xCBF4_3926);
    }

    #[test]
    fn frame_word_round_trips() {
        for n in 0..256 {
            assert_eq!(frame_of(word(n)), Some(n));
        }
        assert_eq!(frame_of(word(7) ^ 0x100), None);
    }
}
