//! The selftest's crafted cells: the evidence a session writes (scenario.txt, shots, window lists, click logs, the
//! shell's and the bridge's logs), drawn instead of shot. The geometry is the sessions' (uxsession.sh) and the frame
//! is drawn as the bridge and GNOME's own X11 frame draw it (src/xvfb/decor.rs): the visible window is the content
//! plus a header (`checks::HEADER`, GNOME's own X11 title bar), its top corners rounded (15 px) and antialiased and
//! its bottom corners SQUARE (v_sqbottom, as mutter-x11-frames has them; the native libadwaita window keeps its four
//! rounded ones), a 1 px ring and a soft shadow outside it following the shape, everything in logical px times S; the
//! maximised window keeps its header above the client, as GNOME's own Xwayland does. In a clean cell the bridged and
//! R's window are the same drawing and the native's differs by its rounded bottom; a defect changes the bridged
//! window's (or its logs) the way the defect it stands for did.
//! SPDX-License-Identifier: MIT
use crate::checks::{click_points, HEADER, RADIUS};
use crate::img::{mix, save_png, Img};
use crate::pattern::{pattern, target_centres};
use std::fmt::Write as _;
use std::fs;

pub const W: i64 = 360;
pub const H: i64 = 240;
pub const BX: i64 = 50;
pub const NX: i64 = BX + W + 110;
pub const Y0: i64 = 80;
pub const RY: i64 = Y0 + H + HEADER + 90;
pub const MON: (i64, i64) = (2560, 1600);
pub const PANEL: i64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defect {
    None,
    // corner
    PinkCorner,
    HardCorner,
    RoundBottom,
    SquareTop,
    NoNative,
    // origin
    OriginOffset,
    NoClient,
    StaleFrame,
    // header
    WideHeader,
    TransparentHeader,
    BackdropHeader,
    HeaderOverMax,
    NoHeaderMax,
    NoMaxShot,
    // shadow
    ShadowGap,
    BoxShadow,
    SoftShadow,
    LowTopShadow,
    ClippedShadow,
    // click
    OffsetClicks,
    ScrambledClicks,
    LostClicks,
    LostEntryPress,
    // protocol
    ProtoError,
    GeoWarning,
    OddBuffer,
    BridgeDied,
    BadGeometry,
}

pub const DEFECTS: [(Defect, &str, &str); 29] = [
    (Defect::None, "-", "the clean cell"),
    (
        Defect::PinkCorner,
        "corner",
        "V1: top-corner px with alpha cut but RGB kept (the header's colour added to the desktop)",
    ),
    (
        Defect::HardCorner,
        "corner",
        "V1: a binary cut of the header's top arc (no antialiasing)",
    ),
    (
        Defect::RoundBottom,
        "corner",
        "v_sqbottom: the content's and the shadow's bottom corners rounded, where R's frame squares them",
    ),
    (
        Defect::SquareTop,
        "corner",
        "v_sqbottom: the header's top corners square, where R's frame rounds them",
    ),
    (
        Defect::NoNative,
        "origin",
        "no native window shot: nothing to compare with",
    ),
    (
        Defect::OriginOffset,
        "origin",
        "V2: the content drawn at 6, H X px instead of 6 S, H S (S=2)",
    ),
    (
        Defect::NoClient,
        "origin",
        "the client never painted (the X background)",
    ),
    (
        Defect::StaleFrame,
        "origin",
        "an old frame of the client shown",
    ),
    (
        Defect::WideHeader,
        "header",
        "V4 (U2): the header spans the surface with its 6 px margins (a T)",
    ),
    (
        Defect::TransparentHeader,
        "header",
        "a transparent header band",
    ),
    (
        Defect::BackdropHeader,
        "header",
        "the focused window's header drawn in its backdrop state",
    ),
    (
        Defect::HeaderOverMax,
        "header",
        "V3 (U3): the header over the maximised client's own top rows",
    ),
    (
        Defect::NoHeaderMax,
        "header",
        "the maximised window without its header (the client at the frame's top)",
    ),
    (Defect::NoMaxShot, "header", "no maximised shot"),
    (
        Defect::ShadowGap,
        "shadow",
        "V4: the shadow of the surface box, the 6 px margins see-through",
    ),
    (
        Defect::BoxShadow,
        "shadow",
        "V4: the shadow of a square box, not of the rounded window",
    ),
    (Defect::SoftShadow, "shadow", "a shadow at half its opacity"),
    (
        Defect::LowTopShadow,
        "shadow",
        "the shadow's top edge 6 px below the header's top (no ring above the header)",
    ),
    (
        Defect::ClippedShadow,
        "shadow",
        "the shadow cut off 7 logical px outside the window (the hard edge where a too-small shadow buffer ends)",
    ),
    (
        Defect::OffsetClicks,
        "click",
        "V2: input 6, H X px off what the content shows",
    ),
    (
        Defect::ScrambledClicks,
        "click",
        "the clicks received in another order",
    ),
    (Defect::LostClicks, "click", "4 of the 9 grid clicks lost"),
    (
        Defect::LostEntryPress,
        "click",
        "the press that comes with the pointer's entry lost",
    ),
    (Defect::ProtoError, "protocol", "a wl_display.error"),
    (
        Defect::GeoWarning,
        "protocol",
        "mutter's 'invalid window geometry' warning",
    ),
    (
        Defect::OddBuffer,
        "protocol",
        "V6: a buffer that is not its viewport destination x S",
    ),
    (
        Defect::BridgeDied,
        "protocol",
        "the bridge gone at the session's end",
    ),
    (
        Defect::BadGeometry,
        "protocol",
        "xdg_surface.set_window_geometry wider than the committed surface",
    ),
];

/// The metrics a defect's cells must fail (each as class, metric of checks::METRICS), on top of some check of its
/// class: the ones the defect was made for.
pub const MUST_FAIL: [(Defect, &[(&str, &str)]); 2] = [
    (
        Defect::ClippedShadow,
        &[
            ("shadow", "wallpaper px between window and shadow: left"),
            ("shadow", "wallpaper px between window and shadow: right"),
            ("shadow", "wallpaper px between window and shadow: bottom"),
            ("shadow", "wallpaper px between window and shadow: top"),
            ("origin", "wallpaper rows at the content's foot"),
        ],
    ),
    (
        Defect::BadGeometry,
        &[("protocol", "window geometries outside their surface")],
    ),
];

#[derive(Clone, Debug)]
pub struct Cfg {
    pub s: i64,
    pub dark: bool,
    pub defect: Defect,
}

fn header_colour(dark: bool) -> [u8; 3] {
    if dark {
        [0x2c, 0x2c, 0x2c]
    } else {
        [0xfa, 0xfa, 0xfa]
    }
}

fn ink_colour(dark: bool) -> [u8; 3] {
    if dark {
        [0xf7, 0xf7, 0xf7]
    } else {
        [0x3d, 0x3d, 0x3d]
    }
}

/// Signed distance (px) from the pixel centre (x + .5, y + .5) to the rect [x0, x1) x [y0, y1) with corner radii
/// (top, bottom): negative inside.
fn sdf(x: i64, y: i64, r: (f64, f64, f64, f64), rt: f64, rb: f64) -> f64 {
    let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
    let (x0, y0, x1, y1) = r;
    let rad = if py < (y0 + y1) / 2.0 { rt } else { rb };
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let qx = (px - cx).abs() - ((x1 - x0) / 2.0 - rad);
    let qy = (py - cy).abs() - ((y1 - y0) / 2.0 - rad);
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad
}

/// The shadow's opacity at d logical px outside the window: the 1 px ring and a soft falloff (fitted to the native
/// libadwaita window's measured on GNOME 50.1: 0.22 at the ring, 0.15 one px further, 0.012 at 15 px).
fn shadow_alpha(d: f64) -> f64 {
    if d <= 0.0 {
        0.0
    } else if d <= 1.0 {
        0.22
    } else {
        0.20 * (-(d - 1.0) / 5.0).exp()
    }
}

/// Which window a drawing is: the bridge's (the crafted defects apply to it), R's frame (the same client framed by
/// GNOME's own Xwayland, which the checks compare the shape with - rounded top, square bottom, v_sqbottom), or a
/// native libadwaita window (rounded on all four).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bridge,
    RFrame,
    Native,
}

/// A framed window in a shot of `rect` (logical), its visible frame at `frame` (logical), drawn per `kind`: the
/// bottom corners are square for the X11-frame kinds and rounded for the native window (v_sqbottom), the top corners
/// rounded for all, and the defects of `cfg` that are the frame's apply to the bridge's window only.
fn framed(cfg: &Cfg, rect: (i64, i64, i64, i64), frame: (i64, i64, i64, i64), kind: Kind) -> Img {
    let s = cfg.s;
    let sf = s as f64;
    let native = kind == Kind::Native;
    let d = if kind == Kind::Bridge {
        cfg.defect
    } else {
        Defect::None
    };
    let mut img = Img::new((rect.2 * s) as usize, (rect.3 * s) as usize, [0, 255, 0]);
    let (vx, vy, vw, vh) = (
        (frame.0 - rect.0) * s,
        (frame.1 - rect.1) * s,
        frame.2 * s,
        frame.3 * s,
    );
    let hd = HEADER * s;
    let r = RADIUS as f64 * sf;
    let vis = (vx as f64, vy as f64, (vx + vw) as f64, (vy + vh) as f64);
    // the shadow on the desktop: its shape follows the window's (v_sqbottom): rounded top, square bottom for the
    // X11-frame kinds, round on all four for the native; BoxShadow squares the whole box (the bridge once drew it
    // from the surface box), RoundBottom rounds the bottom, SquareTop squares the top
    let (gap, gain, top_drop) = match d {
        Defect::ShadowGap => (6.0 * sf, 1.0, 0.0),
        Defect::BoxShadow => (0.0, 1.0, 0.0),
        Defect::SoftShadow => (0.0, 0.5, 0.0),
        Defect::LowTopShadow => (0.0, 1.0, 6.0 * sf),
        _ => (0.0, 1.0, 0.0),
    };
    let (mut sr_t, mut sr_b) = if native { (r, r) } else { (r, 0.0) };
    match d {
        Defect::BoxShadow => {
            sr_t = 0.0;
            sr_b = 0.0;
        }
        Defect::SquareTop => sr_t = 0.0,
        Defect::RoundBottom => sr_b = r,
        _ => {}
    }
    let shape = (
        vis.0 - gap,
        vis.1 - gap + top_drop,
        vis.2 + gap,
        vis.3 + gap,
    );
    // ClippedShadow: nothing of the shadow beyond 7 logical px (what a shadow buffer too small for its blur shows)
    let clip = if d == Defect::ClippedShadow {
        7.0
    } else {
        f64::INFINITY
    };
    for y in 0..img.h as i64 {
        for x in 0..img.w as i64 {
            let dl = sdf(x, y, shape, sr_t, sr_b) / sf;
            let a = if dl > clip {
                0.0
            } else {
                shadow_alpha(dl) * gain
            };
            if a > 0.0 {
                img.set(x, y, [0, (255.0 * (1.0 - a)).round() as u8, 0]);
            }
        }
    }
    // the window: the bottom corners are square for the X11-frame kinds (RoundBottom, the 0.3.0 bridge, rounds them
    // with the shadow; the native has always had them round), the top ones rounded (SquareTop squares them)
    let rb = if native || d == Defect::RoundBottom {
        r
    } else {
        0.0
    };
    let rt = if d == Defect::SquareTop { 0.0 } else { r };
    let hc = header_colour(cfg.dark);
    let ink = if d == Defect::BackdropHeader {
        mix(hc, ink_colour(cfg.dark), 0.5)
    } else {
        ink_colour(cfg.dark)
    };
    let n = if d == Defect::StaleFrame { 7 } else { 0 };
    let client = pattern(W * s, H * s, n);
    // V2: the content at 6, 46 X px of the surface (whose left edge is 6 logical px left of the visible window)
    // instead of 6 S, 46 S
    let (ox, oy) = if d == Defect::OriginOffset {
        (6 - 6 * s, HEADER - hd)
    } else {
        (0, 0)
    };
    let wide = if d == Defect::WideHeader {
        6.0 * sf
    } else {
        0.0
    };
    let head_rect = (
        vis.0 - wide,
        vis.1,
        vis.2 + wide,
        vis.1 + 2.0 * hd as f64 + 2.0 * r,
    );
    for y in vy - 8 * s..vy + vh + 8 * s {
        for x in vx - 8 * s..vx + vw + 8 * s {
            let bg = img.get(x, y);
            let in_header = y < vy + hd;
            if in_header {
                if d == Defect::TransparentHeader {
                    continue;
                }
                let dd = sdf(x, y, head_rect, rt, 0.0);
                let mut cov = (0.5 - dd).clamp(0.0, 1.0);
                if d == Defect::HardCorner {
                    // a binary cut of the top arc: no antialiasing row
                    cov = if dd < 0.0 { 1.0 } else { 0.0 };
                }
                if d == Defect::PinkCorner && dd < 2.0 {
                    // premultiplied alpha scaled, RGB kept: the compositor adds the header's colour to the desktop,
                    // so the ramp and the px up to 2 beyond the arc keep a colour of their own
                    let a = cov;
                    img.set(
                        x,
                        y,
                        [0, 1, 2].map(|i| {
                            (hc[i] as f64 + bg[i] as f64 * (1.0 - a)).min(255.0).round() as u8
                        }),
                    );
                    continue;
                }
                if cov <= 0.0 {
                    continue;
                }
                let (tx, ty) = (x - vx, y - vy);
                let text = ty >= 16 * s
                    && ty < 30 * s
                    && (tx - vw / 2).abs() < 30 * s
                    && (tx / s) % 3 != 2;
                img.set(x, y, mix(bg, if text { ink } else { hc }, cov));
                continue;
            }
            // the content: the client's px where it is drawn, the desktop where it is not
            let dd = sdf(x, y, vis, rt, rb);
            let cov = (0.5 - dd).clamp(0.0, 1.0);
            let (cx, cy) = (x - vx - ox, y - vy - hd - oy);
            let inside_surface = x >= vx - 6 * s && x < vx + vw + 6 * s && y < vy + vh + 6 * s;
            if d == Defect::OriginOffset {
                // the content where the bridge drew it, cut to the surface (the margins included), no rounding
                if inside_surface && cx >= 0 && cy >= 0 && cx < W * s && cy < H * s {
                    let c = client.get(cx, cy);
                    img.set(x, y, mix(bg, c, if dd < 0.0 { cov } else { 1.0 }));
                }
                continue;
            }
            if !(0..W * s).contains(&cx) || !(0..H * s).contains(&cy) {
                continue;
            }
            let c = if d == Defect::NoClient {
                [0, 0, 0]
            } else {
                client.get(cx, cy)
            };
            if cov > 0.0 {
                img.set(x, y, mix(bg, c, cov));
            }
        }
    }
    img
}

fn desk(wins: &[(&str, (i64, i64, i64, i64), bool, bool)], s: i64) -> String {
    let list: Vec<String> = wins
        .iter()
        .enumerate()
        .map(|(i, (t, f, max, focus))| {
            format!(
                "{{\"id\":{},\"title\":\"{t}\",\"wm_class\":\"x\",\"type\":0,\"frame\":[{},{},{},{}],\"buffer\":[0,0,0,0],\"max\":{max},\"fs\":false,\"focus\":{focus}}}",
                i + 1,
                f.0,
                f.1,
                f.2,
                f.3
            )
        })
        .collect();
    let (mw, mh) = (MON.0 / s, MON.1 / s);
    format!(
        "{{\"started\":true,\"overview\":false,\"scale\":{s},\"mon\":[0,0,{mw},{mh}],\"work\":[0,{PANEL},{mw},{}],\"windows\":[{}]}}\n",
        mh - PANEL,
        list.join(",")
    )
}

fn shot_rect(f: (i64, i64, i64, i64)) -> (i64, i64, i64, i64) {
    (f.0 - 40, f.1 - 40, f.2 + 80, f.3 + 80)
}

fn write(path: String, text: impl AsRef<[u8]>) -> Result<(), String> {
    fs::write(&path, text).map_err(|e| format!("{path}: {e}"))
}

/// A crafted cell's evidence in `dir`.
pub fn write_cell(cfg: &Cfg, dir: &str) -> Result<(), String> {
    let s = cfg.s;
    let d = cfg.defect;
    fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    // R's frame is a GNOME session's X11 frame (the same client on GNOME's own Xwayland): rounded top, square
    // bottom - the bridge's own drawing in a clean cell; the native libadwaita window keeps its four round corners
    let title_px = HEADER * s;
    let fb = (BX, Y0, W, H + HEADER);
    let fnat = (NX, Y0, W, H + HEADER);
    let fr = (BX, RY, W, H + HEADER);
    let (mw, mh) = (MON.0 / s, MON.1 / s - PANEL);
    let fmax = (0, PANEL, mw, mh);
    let (rb, rn, rr) = (shot_rect(fb), shot_rect(fnat), shot_rect(fr));
    let rmax = (0, PANEL, mw, 80);
    save_png(
        &framed(cfg, rb, fb, Kind::Bridge),
        &format!("{dir}/bri.png"),
    )?;
    let mut shots = format!("bri=bri.png@{},{},{},{}", rb.0, rb.1, rb.2, rb.3);
    if d != Defect::NoNative {
        save_png(
            &framed(cfg, rn, fnat, Kind::Native),
            &format!("{dir}/nat.png"),
        )?;
        let _ = write!(shots, ";nat=nat.png@{},{},{},{}", rn.0, rn.1, rn.2, rn.3);
    }
    save_png(
        &framed(cfg, rr, fr, Kind::RFrame),
        &format!("{dir}/ref.png"),
    )?;
    let _ = write!(shots, ";ref=ref.png@{},{},{},{}", rr.0, rr.1, rr.2, rr.3);
    // the maximised window at frame 10 (after the clicks), its top 80 logical px: the header, the client below it
    // (the frame less the header); HeaderOverMax draws the header over the client's own top rows, NoHeaderMax the
    // client from the frame's top
    let max_frame = 10;
    let mch = mh - HEADER;
    if d != Defect::NoMaxShot {
        let full = pattern(mw * s, mch * s, max_frame);
        let mut top = Img::new((mw * s) as usize, (80 * s) as usize, [0, 0, 0]);
        for y in 0..80 * s {
            for x in 0..mw * s {
                let c = match d {
                    Defect::NoHeaderMax => full.get(x, y),
                    _ if y < HEADER * s => header_colour(cfg.dark),
                    Defect::HeaderOverMax => full.get(x, y),
                    _ => full.get(x, y - HEADER * s),
                };
                top.set(x, y, c);
            }
        }
        save_png(&top, &format!("{dir}/max.png"))?;
        let _ = write!(
            shots,
            ";max=max.png@{},{},{},{}",
            rmax.0, rmax.1, rmax.2, rmax.3
        );
    }
    let (b, n, r) = (crate::checks::BRI, crate::checks::NAT, crate::checks::REF);
    write(
        format!("{dir}/desk-bri.json"),
        desk(
            &[
                (r, fr, false, false),
                (n, fnat, false, false),
                (b, fb, false, true),
            ],
            s,
        ),
    )?;
    write(
        format!("{dir}/desk-nat.json"),
        desk(
            &[
                (r, fr, false, false),
                (b, fb, false, false),
                (n, fnat, false, true),
            ],
            s,
        ),
    )?;
    write(
        format!("{dir}/desk-ref.json"),
        desk(
            &[
                (b, fb, false, false),
                (n, fnat, false, false),
                (r, fr, false, true),
            ],
            s,
        ),
    )?;
    write(
        format!("{dir}/desk-max.json"),
        desk(
            &[
                (n, fnat, false, false),
                (r, fr, false, false),
                (b, fmax, true, true),
            ],
            s,
        ),
    )?;
    // the clicks: the points a session clicks (from where the shots show the clients) and what the clients get
    let mut points = String::new();
    let mut bclicks = Vec::new();
    let mut rclicks = Vec::new();
    for (who, rect, frame, title) in [("bri", rb, fb, HEADER * s), ("ref", rr, fr, title_px)] {
        let (ox, oy) = ((frame.0 - rect.0) * s, (frame.1 - rect.1) * s + title);
        let pts = click_points(ox, oy, W * s, H * s, 1, s, rect.0, rect.1);
        let got = |p: (i64, i64, i64)| ((p.1 - rect.0) * s - ox, (p.2 - rect.1) * s - oy);
        let entry = pts[4];
        let _ = writeln!(points, "{who} enter {} {}", entry.1, entry.2);
        let mut list = vec![got(entry)];
        for p in &pts {
            let _ = writeln!(points, "{who} {} {} {}", p.0, p.1, p.2);
            list.push(got(*p));
        }
        if who == "bri" {
            match d {
                Defect::OffsetClicks => list
                    .iter_mut()
                    .for_each(|p| *p = (p.0 - 6 * s, p.1 - HEADER * s)),
                Defect::ScrambledClicks => list[1..].reverse(),
                Defect::LostClicks => list.truncate(6),
                Defect::LostEntryPress => {
                    list.remove(0);
                }
                _ => {}
            }
            bclicks = list;
        } else {
            rclicks = list;
        }
    }
    let log = |l: &[(i64, i64)]| {
        l.iter()
            .enumerate()
            .map(|(i, p)| {
                format!(
                    "{{\"n\": {}, \"button\": 1, \"x\": {}, \"y\": {}, \"frame\": {i}}}\n",
                    i + 1,
                    p.0,
                    p.1
                )
            })
            .collect::<String>()
    };
    write(format!("{dir}/bri-clicks.jsonl"), log(&bclicks))?;
    write(format!("{dir}/ref-clicks.jsonl"), log(&rclicks))?;
    write(format!("{dir}/click-points.txt"), points)?;
    // the logs
    let mut shell = String::from("GNOME Shell started at Mon Nov 02 2026\n");
    if d == Defect::GeoWarning {
        shell.push_str("libmutter-WARNING **: Client provided invalid window geometry for xdg_surface#42 (6 0 0 0). Working around.\n");
    }
    write(format!("{dir}/shell.log"), shell)?;
    let (sw, sh) = (W + 12, H + HEADER + 6);
    // the window geometry: the visible window, 6 px into the surface (BadGeometry: as wide as the surface, so it
    // ends 6 px beyond it)
    let gw = if d == Defect::BadGeometry { sw } else { W };
    let hw = if d == Defect::OddBuffer {
        W * s + 1
    } else {
        W * s
    };
    let mut bl = format!(
        "xwlbridge: -showwindows: showing 0x400001 \"uxpat-bri\" (class \"uxpattern\") {}x{}+100+100 depth 24, framed (header {HEADER} logical px, margin 12+12 logical px; {}x{} X)\n",
        W * s,
        H * s,
        HEADER * s,
        24 * s
    );
    for l in [
        "-> wl_compositor@4.create_surface(wl_surface@10)".to_string(),
        "-> xdg_wm_base@8.get_xdg_surface(xdg_surface@11, wl_surface@10)".into(),
        "-> wp_viewporter@9.get_viewport(wp_viewport@12, wl_surface@10)".into(),
        "-> wl_compositor@4.create_surface(wl_surface@20)".into(),
        "-> wp_viewporter@9.get_viewport(wp_viewport@22, wl_surface@20)".into(),
        format!(
            "-> wl_shm_pool@13.create_buffer(wl_buffer@14, 0, {}, {}, {}, 1)",
            sw * s,
            sh * s,
            sw * s * 4
        ),
        format!(
            "-> wl_shm_pool@13.create_buffer(wl_buffer@24, 0, {hw}, {}, {}, 0)",
            HEADER * s,
            hw * 4
        ),
        format!("-> wp_viewport@22.set_destination({W}, {HEADER})"),
        "-> wl_surface@20.attach(wl_buffer@24, 0, 0)".into(),
        "-> wl_surface@20.commit()".into(),
        format!("-> wp_viewport@12.set_destination({sw}, {sh})"),
        format!(
            "-> xdg_surface@11.set_window_geometry(6, 0, {gw}, {})",
            H + HEADER
        ),
        "-> wl_surface@10.attach(wl_buffer@14, 0, 0)".into(),
        "-> wl_surface@10.commit()".into(),
        "<- wl_buffer@14.release, ()".into(),
    ] {
        let _ = writeln!(bl, "[  1234.567][rs] {l}");
        bl.push_str("xwlbridge: -showwindows: a line of the bridge's own\n");
    }
    if d == Defect::ProtoError {
        bl.push_str(
            "[  1300.000][rs] <- wl_display@1.error, (xdg_surface@11, 3, \"invalid size\")\n",
        );
    }
    write(format!("{dir}/bridge.log"), bl)?;
    let scenario = format!(
        "name={}\nscale={s}\nscheme={}\ncontent={W}x{H}\nxs={s}\nshots={shots}\nstates=bri=desk-bri.json;nat=desk-nat.json;ref=desk-ref.json;max=desk-max.json\n\
         clicks=bri=bri-clicks.jsonl;ref=ref-clicks.jsonl\nclick_points=click-points.txt\nmax_client={}x{}\nmax_frame={max_frame}\n\
         shell_log=shell.log\nbridge_log=bridge.log\nbridge_alive={}\n",
        dir.trim_end_matches('/').rsplit('/').next().unwrap_or(dir),
        if cfg.dark { "dark" } else { "light" },
        mw * s,
        mch * s,
        if d == Defect::BridgeDied { 0 } else { 1 }
    );
    write(format!("{dir}/scenario.txt"), scenario)?;
    let _ = target_centres;
    Ok(())
}
