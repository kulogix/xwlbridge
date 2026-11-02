//! The bridge's own Wayland protocol log (WAYLAND_DEBUG=client: wayland-rs lines "[time][rs] -> iface@id.req(args)"
//! and "[time][rs] <- iface@id.event, (args)"): every committed buffer against its viewport destination (V6: a
//! buffer is exactly destination x S), every window geometry against its commit's surface (as
//! window_geometry_check.py: none on a commit without a buffer, none outside the surface), and the protocol errors
//! the compositor sent (wl_display.error).
//! SPDX-License-Identifier: MIT
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct Proto {
    /// commits of a surface with a buffer and a viewport destination
    pub viewport_commits: usize,
    /// ... whose buffer is not destination x S: (line, buffer, destination)
    pub bad_buffers: Vec<(usize, (i64, i64), (i64, i64))>,
    /// commits of a surface with an xdg_surface that set or kept a geometry outside the surface (or on no buffer)
    pub bad_geometries: Vec<(usize, (i64, i64, i64, i64))>,
    pub geometries: usize,
    /// wl_display.error events
    pub errors: Vec<String>,
    /// protocol lines read
    pub lines: usize,
}

#[derive(Default)]
struct Surface {
    xdg: bool,
    buf: Option<(i64, i64)>,
    scale: i64,
    dest: Option<(i64, i64)>,
    geom: Option<(i64, i64, i64, i64)>,
    pend_buf: Option<Option<(i64, i64)>>,
    pend_scale: Option<i64>,
    pend_dest: Option<Option<(i64, i64)>>,
    pend_geom: Option<(i64, i64, i64, i64)>,
}

/// "iface@id" (or "iface#id") -> id; "<anonymous>@0" and "nil" -> None.
fn obj(arg: &str) -> Option<u64> {
    let a = arg.trim().trim_start_matches("new id ");
    let (_, id) = a.rsplit_once(['@', '#'])?;
    id.parse().ok().filter(|v| *v != 0)
}

fn ints(args: &[&str]) -> Vec<i64> {
    args.iter().filter_map(|a| a.trim().parse().ok()).collect()
}

/// (direction, interface, id, message, args) of a protocol line.
fn parse(line: &str) -> Option<(bool, &str, u64, &str, Vec<&str>)> {
    let i = line.find("[rs] ")?;
    let rest = &line[i + 5..];
    let (out, rest) = if let Some(r) = rest.strip_prefix("-> ") {
        (true, r)
    } else {
        (false, rest.strip_prefix("<- ")?)
    };
    let (target, rest) = rest.split_once('.')?;
    let (iface, id) = target.rsplit_once(['@', '#'])?;
    let id: u64 = id.parse().ok()?;
    let open = rest.find('(')?;
    let msg = rest[..open].trim_end_matches([',', ' ']);
    let close = rest.rfind(')')?;
    let inner = &rest[open + 1..close];
    let args = if inner.trim().is_empty() {
        Vec::new()
    } else {
        inner.split(',').map(str::trim).collect()
    };
    Some((out, iface, id, msg, args))
}

fn within(g: (i64, i64, i64, i64), size: (i64, i64)) -> bool {
    g.2 > 0 && g.3 > 0 && g.0 >= 0 && g.1 >= 0 && g.0 + g.2 <= size.0 && g.1 + g.3 <= size.1
}

pub fn analyse(log: &str, s: i64) -> Proto {
    let mut p = Proto::default();
    let mut surfaces: HashMap<u64, Surface> = HashMap::new();
    let mut buffers: HashMap<u64, (i64, i64)> = HashMap::new();
    let mut viewports: HashMap<u64, u64> = HashMap::new();
    let mut xdgs: HashMap<u64, u64> = HashMap::new();
    for (n, line) in log.lines().enumerate() {
        let Some((out, iface, id, msg, a)) = parse(line) else {
            continue;
        };
        p.lines += 1;
        if !out {
            if iface == "wl_display" && msg == "error" {
                p.errors.push(line.trim().to_string());
            }
            continue;
        }
        match (iface, msg) {
            ("wl_compositor", "create_surface") => {
                if let Some(sid) = a.first().and_then(|v| obj(v)) {
                    surfaces.insert(
                        sid,
                        Surface {
                            scale: 1,
                            ..Surface::default()
                        },
                    );
                }
            }
            ("xdg_wm_base", "get_xdg_surface") if a.len() >= 2 => {
                if let (Some(x), Some(sid)) = (obj(a[0]), obj(a[1])) {
                    if let Some(sf) = surfaces.get_mut(&sid) {
                        sf.xdg = true;
                        xdgs.insert(x, sid);
                    }
                }
            }
            ("wp_viewporter", "get_viewport") if a.len() >= 2 => {
                if let (Some(v), Some(sid)) = (obj(a[0]), obj(a[1])) {
                    viewports.insert(v, sid);
                }
            }
            ("wl_shm_pool", "create_buffer") if a.len() >= 4 => {
                let v = ints(&a[1..]);
                if let (Some(b), true) = (obj(a[0]), v.len() >= 3) {
                    buffers.insert(b, (v[1], v[2]));
                }
            }
            ("wp_viewport", "set_destination") if a.len() >= 2 => {
                let v = ints(&a);
                if let (Some(sf), true) = (
                    viewports.get(&id).and_then(|sid| surfaces.get_mut(sid)),
                    v.len() >= 2,
                ) {
                    sf.pend_dest = Some(if (v[0], v[1]) == (-1, -1) {
                        None
                    } else {
                        Some((v[0], v[1]))
                    });
                }
            }
            ("wp_viewport", "destroy") => {
                if let Some(sf) = viewports.remove(&id).and_then(|sid| surfaces.get_mut(&sid)) {
                    sf.pend_dest = Some(None);
                }
            }
            ("xdg_surface", "set_window_geometry") if a.len() >= 4 => {
                let v = ints(&a);
                if let (Some(sf), true) = (
                    xdgs.get(&id).and_then(|sid| surfaces.get_mut(sid)),
                    v.len() >= 4,
                ) {
                    sf.pend_geom = Some((v[0], v[1], v[2], v[3]));
                    p.geometries += 1;
                }
            }
            ("xdg_surface", "destroy") => {
                if let Some(sf) = xdgs.remove(&id).and_then(|sid| surfaces.get_mut(&sid)) {
                    sf.xdg = false;
                    sf.geom = None;
                    sf.pend_geom = None;
                }
            }
            ("wl_surface", m) => {
                let Some(sf) = surfaces.get_mut(&id) else {
                    continue;
                };
                match m {
                    "attach" => {
                        sf.pend_buf = Some(
                            a.first()
                                .and_then(|v| obj(v))
                                .and_then(|b| buffers.get(&b).copied()),
                        )
                    }
                    "set_buffer_scale" => sf.pend_scale = ints(&a).first().copied(),
                    "destroy" => {
                        surfaces.remove(&id);
                    }
                    "commit" => {
                        if let Some(b) = sf.pend_buf.take() {
                            sf.buf = b;
                        }
                        if let Some(sc) = sf.pend_scale.take() {
                            sf.scale = sc.max(1);
                        }
                        if let Some(d) = sf.pend_dest.take() {
                            sf.dest = d;
                        }
                        if let (Some(b), Some(d)) = (sf.buf, sf.dest) {
                            p.viewport_commits += 1;
                            if b != (d.0 * s, d.1 * s) {
                                p.bad_buffers.push((n + 1, b, d));
                            }
                        }
                        if sf.xdg {
                            let size = sf
                                .buf
                                .map(|b| sf.dest.unwrap_or((b.0 / sf.scale, b.1 / sf.scale)));
                            if let Some(g) = sf.pend_geom.take() {
                                if !size.is_some_and(|sz| within(g, sz)) {
                                    p.bad_geometries.push((n + 1, g));
                                }
                                sf.geom = Some(g);
                            } else if let (Some(g), Some(sz)) = (sf.geom, size) {
                                if !within(g, sz) {
                                    p.bad_geometries.push((n + 1, g));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
[  1.0][rs] -> wl_compositor@4.create_surface(wl_surface@10)
[  1.1][rs] -> xdg_wm_base@8.get_xdg_surface(xdg_surface@11, wl_surface@10)
[  1.2][rs] -> wp_viewporter@9.get_viewport(wp_viewport@12, wl_surface@10)
xwlbridge: -showwindows: a line of the bridge's own
[  1.3][rs] -> wl_shm_pool@13.create_buffer(wl_buffer@14, 0, 624, 544, 2496, 1)
[  1.4][rs] -> wp_viewport@12.set_destination(312, 272)
[  1.5][rs] -> xdg_surface@11.set_window_geometry(6, 0, 300, 266)
[  1.6][rs] -> wl_surface@10.attach(wl_buffer@14, 0, 0)
[  1.7][rs] -> wl_surface@10.commit()
[  1.8][rs] <- wl_buffer@14.release, ()
";

    #[test]
    fn a_buffer_of_destination_times_s_passes() {
        let p = analyse(LOG, 2);
        assert_eq!(
            (
                p.viewport_commits,
                p.bad_buffers.len(),
                p.bad_geometries.len(),
                p.errors.len()
            ),
            (1, 0, 0, 0)
        );
    }

    #[test]
    fn an_odd_buffer_a_bad_geometry_and_an_error_are_seen() {
        let log = LOG
            .replace("624, 544", "625, 544")
            .replace("(6, 0, 300, 266)", "(6, 0, 400, 266)")
            + "[  1.9][rs] <- wl_display@1.error, (xdg_surface@11, 3, \"invalid size\")\n";
        let p = analyse(&log, 2);
        assert_eq!(p.bad_buffers.len(), 1);
        assert_eq!(p.bad_geometries.len(), 1);
        assert_eq!(p.errors.len(), 1);
    }
}
