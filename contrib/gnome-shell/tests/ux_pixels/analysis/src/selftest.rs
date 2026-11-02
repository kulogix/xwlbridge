//! `uxan selftest DIR`: every check against crafted cells (scene.rs), through the same loader and checks a real cell
//! goes through. Each of the four cells (S = 1, 2 x light, dark) is drawn clean and with each defect; the clean cells
//! must pass every check, each defect's cell must fail at least one check of its class (and every metric MUST_FAIL
//! names for it), and every metric of checks::METRICS must fail on some crafted defect other than NoNative (whose
//! missing native shot fails every metric that compares with it, so it proves nothing about any one of them). A
//! defect that its class does not see, a required metric that passes, or a metric that no crafted defect makes fail
//! fails the selftest. The table printed at the end lists, per defect and cell, the classes that failed (the wanted
//! one in capitals); the coverage list after it, per metric, the defects that failed it and in how many cells.
//! UXAN_MUTATE=CLASS (every check of CLASS passes) leaves CLASS out of the class, the required-metric and the
//! per-metric assertions: the defects of CLASS that go unseen are the mutation's result.
//! SPDX-License-Identifier: MIT
use crate::checks::{all, Rec, METRICS};
use crate::evidence::Evidence;
use crate::scene::{write_cell, Cfg, Defect, DEFECTS, MUST_FAIL};
use std::collections::{BTreeMap, BTreeSet};

pub fn run(dir: &str, keep: bool) -> bool {
    let cells = [(1i64, false), (1, true), (2, false), (2, true)];
    let mutated = std::env::var("UXAN_MUTATE").unwrap_or_default();
    let mut fails: Vec<String> = Vec::new();
    let mut table: Vec<(String, &str, Vec<String>)> = Vec::new();
    let mut seen_classes: BTreeSet<String> = BTreeSet::new();
    // (class, metric) -> defect -> the cells it failed in
    let mut coverage: BTreeMap<(String, String), BTreeMap<String, usize>> = BTreeMap::new();
    let mut ran = 0;
    for (defect, class, what) in DEFECTS {
        let mut row = Vec::new();
        for (s, dark) in cells {
            let tag = format!("S{s}-{}", if dark { "dark" } else { "light" });
            if defect == Defect::OriginOffset && s == 1 {
                // at S = 1 the X and the logical origin are the same: V2 has nothing to offset
                row.push("n/a".to_string());
                continue;
            }
            let cdir = format!("{dir}/{defect:?}-{tag}");
            let cfg = Cfg { s, dark, defect };
            let recs: Vec<Rec> = match write_cell(&cfg, &cdir).and_then(|_| Evidence::load(&cdir)) {
                Ok(e) => all(&e),
                Err(e) => {
                    fails.push(format!("{defect:?} {tag}: the crafted cell: {e}"));
                    row.push("ERROR".into());
                    continue;
                }
            };
            ran += 1;
            if !keep {
                let _ = std::fs::remove_dir_all(&cdir);
            }
            let failed: Vec<&Rec> = recs.iter().filter(|r| !r.pass).collect();
            let classes: BTreeSet<&str> = failed.iter().map(|r| r.check.as_str()).collect();
            for r in &failed {
                println!(
                    "selftest {:<16} {:<9} {:<8} {:<46} R {:>8} B {:>8}  {}",
                    format!("{defect:?}"),
                    tag,
                    r.check,
                    r.metric,
                    crate::checks::fmt(r.r),
                    crate::checks::fmt(r.b),
                    r.note
                );
                if defect != Defect::None && defect != Defect::NoNative {
                    *coverage
                        .entry((r.check.clone(), r.metric.clone()))
                        .or_default()
                        .entry(format!("{defect:?}"))
                        .or_default() += 1;
                }
            }
            if defect == Defect::None {
                if !failed.is_empty() {
                    fails.push(format!(
                        "the clean {tag} cell fails {} check(s): {}",
                        failed.len(),
                        failed
                            .iter()
                            .map(|r| format!("{}/{}", r.check, r.metric))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            } else if !classes.contains(class) {
                fails.push(format!(
                    "{defect:?} {tag} ({what}): no {class} check failed (failed: {classes:?})"
                ));
            } else {
                seen_classes.insert(class.to_string());
            }
            // the metrics this defect was made for
            for (_, must) in MUST_FAIL.iter().filter(|(d, _)| *d == defect) {
                for (mclass, metric) in must.iter() {
                    if *mclass != mutated
                        && !failed
                            .iter()
                            .any(|r| r.check == *mclass && r.metric == *metric)
                    {
                        fails.push(format!(
                            "{defect:?} {tag} ({what}): {mclass}/\"{metric}\" did not fail"
                        ));
                    }
                }
            }
            row.push(if classes.is_empty() {
                "-".into()
            } else {
                classes
                    .iter()
                    .map(|c| {
                        if *c == class {
                            c.to_uppercase()
                        } else {
                            c.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("+")
            });
        }
        table.push((format!("{defect:?}"), class, row));
    }
    for (class, metrics) in METRICS {
        if class == mutated {
            continue;
        }
        if !seen_classes.contains(class) {
            fails.push(format!("no crafted defect makes the {class} checks fail"));
        }
        // every metric, not only its class: a metric that no crafted defect makes fail is a check nothing tests
        for (metric, _) in metrics.iter() {
            if !coverage.contains_key(&(class.to_string(), metric.to_string())) {
                fails.push(format!(
                    "no crafted defect other than NoNative makes {class}/\"{metric}\" fail"
                ));
            }
        }
    }
    println!();
    println!(
        "{:<18} {:<9} {:<22} {:<22} {:<22} {:<22}",
        "defect", "class", "S1-light", "S1-dark", "S2-light", "S2-dark"
    );
    for (d, class, row) in &table {
        println!(
            "{:<18} {:<9} {:<22} {:<22} {:<22} {:<22}",
            d, class, row[0], row[1], row[2], row[3]
        );
    }
    println!();
    println!("coverage: per metric, the crafted defects (other than NoNative) that fail it, in how many cells");
    for (class, metrics) in METRICS {
        for (metric, _) in metrics.iter() {
            let by = coverage
                .get(&(class.to_string(), metric.to_string()))
                .map(|m| {
                    m.iter()
                        .map(|(d, n)| format!("{d} {n}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_else(|| "NONE".into());
            println!("coverage {class:<8} {metric:<46} {by}");
        }
    }
    println!();
    for f in &fails {
        println!("SELFTEST FAIL {f}");
    }
    let n_metrics: usize = METRICS.iter().map(|(_, l)| l.len()).sum();
    if fails.is_empty() {
        println!(
            "SELFTEST OK: {ran} crafted cells, every defect failed its class and the metrics it was made for, each \
             of the {n_metrics} metrics failed on a crafted defect other than NoNative, the clean cells passed all checks"
        );
    }
    fails.is_empty()
}
