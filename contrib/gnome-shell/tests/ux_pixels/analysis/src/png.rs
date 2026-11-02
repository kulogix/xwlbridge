//! The PNG codec (lodepng/png.c, compiled into this crate by build.rs): decode what GNOME's screenshots hold
//! (8-bit RGBA/RGB, all filters, palettes, 16-bit) and write the selftest's crops.
//! SPDX-License-Identifier: MIT
use std::os::raw::{c_int, c_uchar};

#[repr(C)]
pub struct RawPng {
    pub image: *mut c_uchar,
    pub w: usize,
    pub h: usize,
    pub bpp: c_int,
    pub len: usize,
}

extern "C" {
    fn PNG_encode(p: *mut RawPng) -> c_int;
    fn PNG_decode(data: *const c_uchar, len: usize, p: *mut RawPng) -> c_int;
    fn PNG_free(p: *mut RawPng);
}

pub struct Decoded {
    pub w: usize,
    pub h: usize,
    pub bpp: usize,
    pub image: Vec<u8>,
}

pub fn decode(data: &[u8]) -> Option<Decoded> {
    let mut p = RawPng {
        image: std::ptr::null_mut(),
        w: 0,
        h: 0,
        bpp: 0,
        len: 0,
    };
    let rc = unsafe { PNG_decode(data.as_ptr(), data.len(), &mut p) };
    if rc != 0 || p.image.is_null() {
        return None;
    }
    let n = p.w * p.h * (p.bpp as usize / 8);
    let image = unsafe { std::slice::from_raw_parts(p.image, n).to_vec() };
    unsafe { PNG_free(&mut p) };
    Some(Decoded {
        w: p.w,
        h: p.h,
        bpp: p.bpp as usize,
        image,
    })
}

pub fn encode(pixels: &[u8], w: usize, h: usize, bpp: usize) -> Option<Vec<u8>> {
    let mut p = RawPng {
        image: pixels.as_ptr() as *mut c_uchar,
        w,
        h,
        bpp: bpp as c_int,
        len: 0,
    };
    let rc = unsafe { PNG_encode(&mut p) };
    if rc != 0 || p.image.is_null() {
        return None;
    }
    let out = unsafe { std::slice::from_raw_parts(p.image, p.len).to_vec() };
    unsafe { PNG_free(&mut p) };
    Some(out)
}
