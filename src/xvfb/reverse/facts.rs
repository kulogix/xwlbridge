//! The facts the RECORD thread reads from what clients ask of the window
//! manager (see `wmfacts`), taken in by the reverse loop when their eventfd
//! wakes it. An active keyboard grab a shown window is granted makes a
//! keyboard-shortcuts inhibitor on its surface (`grabs`); the other facts are
//! logged with -verbose, which is how the container test sees that they
//! arrive.

use super::State;
use crate::xvfb::wmfacts::{self, Notice};

impl State {
    /// Takes every notice waiting (see [`wmfacts::drain`]).
    pub(super) fn wm_facts(&mut self) {
        for n in wmfacts::drain() {
            match n {
                Notice::Started => {
                    crate::vlog!(
                        "-showwindows: record facts: following the clients' grabs, warps, drag-and-drop messages, \
                         cursor hiding and screen-saver requests"
                    );
                    // what came before is unknown: no grab of that time is
                    // still inhibited on the strength of it
                    self.keyboard_grabs_clear("RECORD started following the clients");
                }
                Notice::Stopped => {
                    crate::vlog!(
                        "-showwindows: record facts: stopped (the agent's RECORD thread ended); none until it runs again"
                    );
                    self.keyboard_grabs_clear("RECORD stopped following the clients");
                }
                Notice::Lost(n) => crate::warning!(
                    "-showwindows: {n} record fact(s) lost: the window thread fell behind the X clients' requests"
                ),
                Notice::Fact(f) => {
                    crate::vlog!("-showwindows: record fact: {f}");
                    self.keyboard_grab_fact(&f);
                }
            }
        }
    }
}
