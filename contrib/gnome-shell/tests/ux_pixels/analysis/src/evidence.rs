//! One cell's evidence as uxsession.sh writes it (and the selftest crafts it): DIR/scenario.txt names the shots
//! (each with the logical rect it was taken of), the shell's window lists at each moment, the clients' click logs,
//! the points clicked, the logs. Anything missing is None: the check that needs it fails with the reason.
//! SPDX-License-Identifier: MIT
use crate::img::{load_png, Img};
use crate::json::{self, Val};
use std::collections::BTreeMap;
use std::fs;

/// A shot: its pixels and the logical rect (x, y, w, h) it shows.
#[derive(Clone, Debug)]
pub struct Shot {
    pub img: Img,
    pub rect: (i64, i64, i64, i64),
}

#[derive(Clone, Debug, Default)]
pub struct Win {
    pub title: String,
    pub frame: (i64, i64, i64, i64),
    pub max: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Desk {
    pub windows: Vec<Win>,
}

impl Desk {
    pub fn win(&self, title: &str) -> Option<&Win> {
        self.windows.iter().find(|w| w.title == title)
    }
}

/// A point clicked: who (bri, ref), the target ("enter" for the press at the pointer's entry, else the cell 0..8),
/// the logical point.
#[derive(Clone, Debug)]
pub struct Point {
    pub who: String,
    pub cell: String,
    pub x: i64,
    pub y: i64,
}

#[derive(Clone, Debug)]
pub struct Evidence {
    pub name: String,
    pub s: i64,
    pub scheme: String,
    pub content: (i64, i64),
    pub xs: i64,
    pub shots: BTreeMap<String, Result<Shot, String>>,
    pub states: BTreeMap<String, Desk>,
    pub clicks: BTreeMap<String, Vec<(i64, i64)>>,
    pub points: Vec<Point>,
    pub max_client: Option<(i64, i64)>,
    pub max_frame: Option<u32>,
    pub shell_log: Option<String>,
    pub bridge_log: Option<String>,
    pub bridge_alive: Option<bool>,
    pub aborted: Option<String>,
}

fn pair(v: &str, sep: char) -> Option<(i64, i64)> {
    let (a, b) = v.split_once(sep)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// "name=value;name=value"
fn items(v: &str) -> Vec<(String, String)> {
    v.split(';')
        .filter_map(|it| it.split_once('='))
        .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
        .collect()
}

pub fn parse_desk(text: &str) -> Option<Desk> {
    let v = json::parse(text)?;
    let mut d = Desk {
        windows: Vec::new(),
    };
    for w in v.get("windows")?.arr() {
        let f = w.get("frame")?.arr();
        if f.len() != 4 {
            continue;
        }
        d.windows.push(Win {
            title: w.get("title").and_then(Val::str).unwrap_or("").to_string(),
            frame: (f[0].int()?, f[1].int()?, f[2].int()?, f[3].int()?),
            max: w.get("max").map(Val::boolean).unwrap_or(false),
        });
    }
    Some(d)
}

impl Evidence {
    pub fn load(dir: &str) -> Result<Evidence, String> {
        let path = format!("{dir}/scenario.txt");
        let text = fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
        let kv: BTreeMap<String, String> = text
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        let get = |k: &str| kv.get(k).cloned().filter(|v| !v.is_empty());
        let need = |k: &str| get(k).ok_or_else(|| format!("{path}: no {k}="));
        let file = |name: &str| {
            if name.starts_with('/') {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            }
        };
        let s: i64 = need("scale")?
            .parse()
            .map_err(|_| format!("{path}: scale"))?;
        let content = pair(&need("content")?, 'x').ok_or_else(|| format!("{path}: content=WxH"))?;
        let mut shots = BTreeMap::new();
        for (name, v) in items(&get("shots").unwrap_or_default()) {
            let shot = (|| {
                let (f, r) = v
                    .split_once('@')
                    .ok_or_else(|| format!("shot {name}: {v} is not FILE@X,Y,W,H"))?;
                let r: Vec<i64> = r.split(',').filter_map(|t| t.trim().parse().ok()).collect();
                if r.len() != 4 {
                    return Err(format!("shot {name}: {v} is not FILE@X,Y,W,H"));
                }
                let img = load_png(&file(f))?;
                if img.w as i64 != r[2] * s || img.h as i64 != r[3] * s {
                    return Err(format!(
                        "shot {name}: {}x{} px, not its rect {}x{} at S={s}",
                        img.w, img.h, r[2], r[3]
                    ));
                }
                Ok(Shot {
                    img,
                    rect: (r[0], r[1], r[2], r[3]),
                })
            })();
            shots.insert(name, shot);
        }
        let mut states = BTreeMap::new();
        for (name, f) in items(&get("states").unwrap_or_default()) {
            if let Some(d) = fs::read_to_string(file(&f))
                .ok()
                .and_then(|t| parse_desk(&t))
            {
                states.insert(name, d);
            }
        }
        let mut clicks = BTreeMap::new();
        for (who, f) in items(&get("clicks").unwrap_or_default()) {
            let list = fs::read_to_string(file(&f))
                .unwrap_or_default()
                .lines()
                .filter_map(json::parse)
                .filter_map(|v| Some((v.get("x")?.int()?, v.get("y")?.int()?)))
                .collect();
            clicks.insert(who, list);
        }
        let points = get("click_points")
            .and_then(|f| fs::read_to_string(file(&f)).ok())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                (w.len() == 4).then(|| {
                    Some(Point {
                        who: w[0].into(),
                        cell: w[1].into(),
                        x: w[2].parse().ok()?,
                        y: w[3].parse().ok()?,
                    })
                })?
            })
            .collect();
        Ok(Evidence {
            name: get("name").unwrap_or_else(|| {
                dir.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(dir)
                    .to_string()
            }),
            s,
            scheme: get("scheme").unwrap_or_default(),
            content,
            xs: get("xs").and_then(|v| v.parse().ok()).unwrap_or(1),
            shots,
            states,
            clicks,
            points,
            max_client: get("max_client").and_then(|v| pair(&v, 'x')),
            max_frame: get("max_frame").and_then(|v| v.parse().ok()),
            shell_log: get("shell_log").and_then(|f| fs::read_to_string(file(&f)).ok()),
            bridge_log: get("bridge_log")
                .and_then(|f| fs::read(file(&f)).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned()),
            bridge_alive: get("bridge_alive").map(|v| v == "1"),
            aborted: get("aborted"),
        })
    }

    pub fn shot(&self, name: &str) -> Result<&Shot, String> {
        match self.shots.get(name) {
            Some(Ok(s)) => Ok(s),
            Some(Err(e)) => Err(e.clone()),
            None => Err(format!("no {name} shot")),
        }
    }

    /// `title`'s frame rect in the window list taken with `state`.
    pub fn frame(&self, state: &str, title: &str) -> Result<(i64, i64, i64, i64), String> {
        let d = self
            .states
            .get(state)
            .ok_or_else(|| format!("no {state} window list"))?;
        d.win(title)
            .map(|w| w.frame)
            .ok_or_else(|| format!("{title} is not in the {state} window list"))
    }
}
