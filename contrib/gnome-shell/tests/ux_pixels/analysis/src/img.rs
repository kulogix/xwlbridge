//! An RGB image (a shot, a crop, a model) and its PNG files.
//! SPDX-License-Identifier: MIT
use crate::png;
use std::fs;

/// What `get` returns off the image: never the wallpaper, never a client colour, so a measurement that runs off a
/// shot cannot count a wallpaper or a client pixel there.
pub const OUTSIDE: [u8; 3] = [0x00, 0x00, 0x40];

#[derive(Clone, Debug)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub px: Vec<[u8; 3]>,
}

impl Img {
    pub fn new(w: usize, h: usize, c: [u8; 3]) -> Img {
        Img {
            w,
            h,
            px: vec![c; w * h],
        }
    }
    pub fn inside(&self, x: i64, y: i64) -> bool {
        x >= 0 && y >= 0 && x < self.w as i64 && y < self.h as i64
    }
    pub fn get(&self, x: i64, y: i64) -> [u8; 3] {
        if self.inside(x, y) {
            self.px[y as usize * self.w + x as usize]
        } else {
            OUTSIDE
        }
    }
    pub fn set(&mut self, x: i64, y: i64, c: [u8; 3]) {
        if self.inside(x, y) {
            let w = self.w;
            self.px[y as usize * w + x as usize] = c;
        }
    }
    /// This image upscaled by k as a GPU samples a texture with linear filtering at its pixel centres
    /// (clamped at the edges): what mutter shows of an X window of a lower scale.
    pub fn upscale_linear(&self, k: i64) -> Img {
        if k <= 1 {
            return self.clone();
        }
        let (w, h) = (self.w as i64 * k, self.h as i64 * k);
        let mut out = Img::new(w as usize, h as usize, OUTSIDE);
        let clamp = |v: i64, n: usize| v.clamp(0, n as i64 - 1);
        for y in 0..h {
            let v = (y as f64 + 0.5) / k as f64 - 0.5;
            let y0 = v.floor() as i64;
            let fy = v - y0 as f64;
            for x in 0..w {
                let u = (x as f64 + 0.5) / k as f64 - 0.5;
                let x0 = u.floor() as i64;
                let fx = u - x0 as f64;
                let p = |xx: i64, yy: i64| self.get(clamp(xx, self.w), clamp(yy, self.h));
                let (a, b, c, d) = (p(x0, y0), p(x0 + 1, y0), p(x0, y0 + 1), p(x0 + 1, y0 + 1));
                let mut o = [0u8; 3];
                for i in 0..3 {
                    let top = a[i] as f64 * (1.0 - fx) + b[i] as f64 * fx;
                    let bot = c[i] as f64 * (1.0 - fx) + d[i] as f64 * fx;
                    o[i] = (top * (1.0 - fy) + bot * fy).round() as u8;
                }
                out.set(x, y, o);
            }
        }
        out
    }
}

/// `c` at coverage `a` over `d`, rounded as a compositor's 8-bit blend does.
pub fn mix(d: [u8; 3], c: [u8; 3], a: f64) -> [u8; 3] {
    let a = a.clamp(0.0, 1.0);
    [0, 1, 2].map(|i| (c[i] as f64 * a + d[i] as f64 * (1.0 - a)).round() as u8)
}

/// The largest channel difference.
pub fn diff(a: [u8; 3], b: [u8; 3]) -> u8 {
    (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap_or(0)
}

pub fn near(a: [u8; 3], b: [u8; 3], tol: u8) -> bool {
    diff(a, b) <= tol
}

pub fn load_png(path: &str) -> Result<Img, String> {
    let data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let p =
        png::decode(&data).ok_or_else(|| format!("{path}: not a PNG this reader can decode"))?;
    let n = p.bpp / 8;
    if n < 3 {
        return Err(format!("{path}: {}-bit pixels, need RGB", p.bpp));
    }
    let px = (0..p.w * p.h)
        .map(|i| [p.image[i * n], p.image[i * n + 1], p.image[i * n + 2]])
        .collect();
    Ok(Img { w: p.w, h: p.h, px })
}

pub fn save_png(img: &Img, path: &str) -> Result<(), String> {
    let data: Vec<u8> = img.px.iter().flat_map(|p| p.iter().copied()).collect();
    let out = png::encode(&data, img.w, img.h, 24).ok_or("PNG encode failed")?;
    fs::write(path, out).map_err(|e| format!("{path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trip() {
        let mut img = Img::new(37, 21, [1, 2, 3]);
        for y in 0..21 {
            for x in 0..37 {
                if (x * 7 + y * 3) % 5 == 0 {
                    img.set(x, y, [x as u8 * 6, y as u8 * 11, 200]);
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("uxan-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.png");
        save_png(&img, p.to_str().unwrap()).unwrap();
        let back = load_png(p.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((back.w, back.h), (37, 21));
        assert_eq!(back.px, img.px);
    }

    #[test]
    fn linear_upscale_keeps_uniform_interiors() {
        let mut img = Img::new(4, 4, [10, 10, 10]);
        img.set(0, 0, [250, 250, 250]);
        let up = img.upscale_linear(2);
        assert_eq!(up.get(7, 7), [10, 10, 10]);
        assert_eq!(up.get(0, 0), [250, 250, 250]);
        assert_eq!(up.get(2, 2), [25, 25, 25]); // 0.25 * 0.25 of the corner's 240 over 10
    }
}
