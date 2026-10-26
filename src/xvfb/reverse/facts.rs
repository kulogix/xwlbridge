//! The facts the RECORD thread reads from what clients ask of the window
//! manager (see `wmfacts`), taken in by the reverse loop when their eventfd
//! wakes it. Nothing acts on them yet. With -verbose each one is logged
//! (`record fact: ...`), which is how the container test sees that it
//! arrives.

use std::collections::HashMap;

use x11rb::protocol::xproto::ConnectionExt as _;

use super::State;
use crate::xvfb::wmfacts::{self, Fact, Notice, What};

/// The most atom names kept for the log.
const MAX_ATOM_NAMES: usize = 512;

impl State {
    /// Takes every notice waiting (see [`wmfacts::drain`]).
    pub(super) fn wm_facts(&mut self) {
        for n in wmfacts::drain() {
            match n {
                Notice::Started => crate::vlog!(
                    "-showwindows: record facts: following the clients' grabs, warps, client messages, \
                     cursor hiding and screen-saver requests"
                ),
                Notice::Stopped => crate::vlog!(
                    "-showwindows: record facts: stopped (the agent's RECORD thread ended); none until it runs again"
                ),
                Notice::Lost(n) => crate::warning!(
                    "-showwindows: {n} record fact(s) lost: the window thread fell behind the X clients' requests"
                ),
                Notice::Fact(f) => self.wm_fact(&f),
            }
        }
    }

    fn wm_fact(&mut self, f: &Fact) {
        // (the atom's name costs a round trip: only for the log)
        if crate::LOG_LEVEL.load(std::sync::atomic::Ordering::Relaxed) < 2 {
            return;
        }
        let name = match f.what {
            What::ClientMessage { message_type, .. } => {
                format!(
                    " ({})",
                    atom_name(&self.x, &mut self.fact_atoms, message_type)
                )
            }
            _ => String::new(),
        };
        crate::vlog!("-showwindows: record fact: {f}{name}");
    }
}

/// `atom`'s name, from `names` or the X server (for the log only).
fn atom_name(
    x: &x11rb::rust_connection::RustConnection,
    names: &mut HashMap<u32, String>,
    atom: u32,
) -> String {
    if let Some(n) = names.get(&atom) {
        return n.clone();
    }
    let name = x
        .get_atom_name(atom)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.name).into_owned())
        .unwrap_or_else(|| "?".into());
    if names.len() >= MAX_ATOM_NAMES {
        names.clear();
    }
    names.insert(atom, name.clone());
    name
}
