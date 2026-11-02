// Compiles the PNG codec (src/lodepng/png.c) into uxan with the system C compiler and ar: no crates needed.
// SPDX-License-Identifier: MIT
use std::process::Command;

fn run(cmd: &str, args: &[String]) {
    let status = Command::new(cmd)
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("{cmd}: {e} (uxan needs a C compiler)"));
    assert!(status.success(), "{cmd} {args:?} failed");
}

fn main() {
    println!("cargo:rerun-if-changed=src/lodepng/png.c");
    println!("cargo:rerun-if-changed=src/lodepng/png.h");
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let obj = format!("{out}/png.o");
    let lib = format!("{out}/libuxpng.a");
    run(
        &cc,
        &[
            "-O2".into(),
            "-Wall".into(),
            "-fPIC".into(),
            "-c".into(),
            "src/lodepng/png.c".into(),
            "-o".into(),
            obj.clone(),
        ],
    );
    run(
        &std::env::var("AR").unwrap_or_else(|_| "ar".into()),
        &["crs".into(), lib.clone(), obj],
    );
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=static=uxpng");
}
