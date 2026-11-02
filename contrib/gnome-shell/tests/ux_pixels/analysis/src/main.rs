//! uxan: the analysis of the V0a container pixel harness (run_ux_pixels.sh). No crates: std and the PNG codec in
//! src/lodepng (C, Zlib licence), compiled by build.rs.
//!
//!   uxan run DIR            the checks of one cell's evidence (DIR/scenario.txt): DIR/checks.txt, checks.jsonl,
//!                           verdict.txt; exit 0 when every check passed
//!   uxan selftest DIR [--keep]   every check on crafted cells: the clean cells must pass all, each crafted defect
//!                           must fail its class's check, and each metric must fail on some crafted defect; DIR
//!                           gets the cells (deleted after each unless --keep)
//!   uxan points SHOT W H K S X0 Y0   the 3 x 3 targets of the W x H client in SHOT (K shot px per client px, the
//!                           shot taken of the logical rect at X0, Y0 at scale S): "cell X Y" logical points to click
//!   uxan locate SHOT W H K  where SHOT shows the client: "x y matched total"
//!   uxan patcrc W H N       the CRC-32 of uxpattern's frame N (uxpattern.py --crc must print the same)
//! SPDX-License-Identifier: MIT
// (pixel geometry: a function of a shot, a rect and a scale takes many plain numbers)
#![allow(clippy::too_many_arguments, clippy::type_complexity)]
mod checks;
mod evidence;
mod img;
mod json;
mod locate;
mod pattern;
mod png;
mod proto;
mod scene;
mod selftest;

use std::process::ExitCode;

fn num(a: &[String], i: usize) -> Option<i64> {
    a.get(i)?.parse().ok()
}

fn usage() -> ExitCode {
    eprintln!("usage: uxan run DIR | selftest DIR [--keep] | points SHOT W H K S X0 Y0 | locate SHOT W H K | patcrc W H N");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("run") => {
            let Some(dir) = a.get(2) else { return usage() };
            let (recs, notes) = checks::run(dir);
            for n in &notes {
                eprintln!("note: {n}");
            }
            for r in &recs {
                println!("{}", r.line());
            }
            let failed = recs.iter().filter(|r| !r.pass).count();
            println!("uxan run {dir}: {} checks, {failed} failed", recs.len());
            match checks::write(dir, &recs, &notes) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(e) => {
                    eprintln!("uxan run: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some("selftest") => {
            let Some(dir) = a.get(2) else { return usage() };
            let keep = a.iter().any(|s| s == "--keep");
            if selftest::run(dir, keep) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Some("points") => {
            let (Some(shot), Some(w), Some(h), Some(k), Some(s), Some(x0), Some(y0)) = (
                a.get(2),
                num(&a, 3),
                num(&a, 4),
                num(&a, 5),
                num(&a, 6),
                num(&a, 7),
                num(&a, 8),
            ) else {
                return usage();
            };
            let img = match img::load_png(shot) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("uxan points: {e}");
                    return ExitCode::from(1);
                }
            };
            let f = locate::locate(&img, w, h, k);
            if !f.found {
                eprintln!(
                    "uxan points: the client is not in {shot} (best {} of {} at {},{})",
                    f.matched, f.total, f.x, f.y
                );
                return ExitCode::from(1);
            }
            for (cell, lx, ly) in checks::click_points(f.x, f.y, w, h, k, s, x0, y0) {
                println!("{cell} {lx} {ly}");
            }
            ExitCode::SUCCESS
        }
        Some("locate") => {
            let (Some(shot), Some(w), Some(h), Some(k)) =
                (a.get(2), num(&a, 3), num(&a, 4), num(&a, 5))
            else {
                return usage();
            };
            match img::load_png(shot) {
                Ok(img) => {
                    let f = locate::locate(&img, w, h, k);
                    println!(
                        "{} {} {} {} {}",
                        f.x,
                        f.y,
                        f.matched,
                        f.total,
                        if f.found { "found" } else { "not-found" }
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("uxan locate: {e}");
                    ExitCode::from(1)
                }
            }
        }
        Some("patcrc") => {
            let (Some(w), Some(h), Some(n)) = (num(&a, 2), num(&a, 3), num(&a, 4)) else {
                return usage();
            };
            println!("{:08x}", pattern::crc(w, h, n as u32));
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
}
