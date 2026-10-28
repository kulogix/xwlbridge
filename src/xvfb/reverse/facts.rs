//! The facts the RECORD thread reads from what clients ask of the window
//! manager (see `wmfacts`), taken in by the reverse loop when their eventfd
//! wakes it. Screensaver suspends become GNOME idle inhibitors (`idle`); an
//! active keyboard grab a shown window is granted makes a keyboard-shortcuts
//! inhibitor on its surface (`grabs`); the rest are logged with `-verbose`
//! (`record fact: ...`), which is how the container test sees that they
//! arrive.

use super::State;
use crate::xvfb::idle;
use crate::xvfb::wmfacts::{self, Notice, What};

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
                    self.confine_grabs_clear("RECORD started following the clients");
                }
                Notice::Stopped => {
                    crate::vlog!(
                        "-showwindows: record facts: stopped (the agent's RECORD thread ended); none until it runs again"
                    );
                    // no client's end can be reported now: don't leave an
                    // inhibitor holding the desktop awake for ever
                    idle::clear();
                    self.keyboard_grabs_clear("RECORD stopped following the clients");
                    self.confine_grabs_clear("RECORD stopped following the clients");
                }
                Notice::Lost(n) => crate::warning!(
                    "-showwindows: {n} record fact(s) lost: the window thread fell behind the X clients' requests"
                ),
                Notice::Fact(f) => {
                    crate::vlog!("-showwindows: record fact: {f}");
                    match f.what {
                        What::ScreenSaverSuspend { suspend: true } => {
                            idle::suspend(f.client, || app_name(&self.x, f.client))
                        }
                        What::ScreenSaverSuspend { suspend: false } => idle::unsuspend(f.client),
                        What::ClientGone => idle::gone(f.client),
                        What::WarpPointer { .. } | What::XiWarpPointer { .. } => self.warp_fact(&f),
                        _ => {}
                    }
                    self.keyboard_grab_fact(&f);
                    self.confine_grab_fact(&f);
                }
            }
        }
    }
}

/// The name a suspending X client is shown by in GNOME's inhibitor list: the
/// first of its program's names (`/proc/PID/comm`, through X-Resource, as the
/// XTest attribution's classifier finds them), or its resource base if it has
/// no pid (a remote client).
fn app_name(x: &x11rb::rust_connection::RustConnection, client: u32) -> String {
    crate::xvfb::attrib::client_pid(x, client)
        .and_then(|pid| {
            crate::bridge::injectors::process_names(pid)
                .into_iter()
                .next()
        })
        .unwrap_or_else(|| format!("X client {client:#x}"))
}
