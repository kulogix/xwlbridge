//! The facts the RECORD thread reads from what clients ask of the window
//! manager (see `wmfacts`), taken in by the reverse loop when their eventfd
//! wakes it. Nothing acts on them yet. With -verbose each one is logged
//! (`record fact: ...`), which is how the container test sees that it
//! arrives.

use super::State;
use crate::xvfb::wmfacts::{self, Notice};

impl State {
    /// Takes every notice waiting (see [`wmfacts::drain`]).
    pub(super) fn wm_facts(&mut self) {
        for n in wmfacts::drain() {
            match n {
                Notice::Started => crate::vlog!(
                    "-showwindows: record facts: following the clients' grabs, warps, drag-and-drop messages, \
                     cursor hiding and screen-saver requests"
                ),
                Notice::Stopped => crate::vlog!(
                    "-showwindows: record facts: stopped (the agent's RECORD thread ended); none until it runs again"
                ),
                Notice::Lost(n) => crate::warning!(
                    "-showwindows: {n} record fact(s) lost: the window thread fell behind the X clients' requests"
                ),
                Notice::Fact(f) => crate::vlog!("-showwindows: record fact: {f}"),
            }
        }
    }
}
