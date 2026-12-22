//! The facts the RECORD thread reads from what clients ask of the window
//! manager (see `wmfacts`), taken in by the reverse loop when their eventfd
//! wakes it. Screensaver suspends become GNOME idle inhibitors (`idle`); an
//! active keyboard grab a shown window is granted makes a keyboard-shortcuts
//! inhibitor on its surface (`grabs`); the rest are logged with `-verbose`
//! (`record fact: ...`), which is how the container test sees that they
//! arrive.

use super::{Role, State};
use crate::xvfb::activation;
use crate::xvfb::idle;
use crate::xvfb::winsync::Request;
use crate::xvfb::wmfacts::{self, Notice, What};

impl State {
    /// Takes every notice waiting (see [`wmfacts::drain`]).
    pub(super) fn wm_facts(&mut self) {
        if !self.facts_subscribed {
            return;
        }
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
                    self.late_keyboards_clear();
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
                    self.late_keyboards_clear();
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
                        What::SetInputFocus { .. } => self.set_input_focus_fact(&f),
                        _ => {}
                    }
                    self.keyboard_grab_fact(&f);
                    self.confine_grab_fact(&f);
                    self.late_keyboard_fact(&f);
                }
            }
        }
    }

    /// A client moved the X focus with XSetInputFocus (E5): when the target is
    /// a shown toplevel of the client that has the keyboard on another of its
    /// windows, ask the desktop to move its keyboard there too, without a
    /// raise. A focus move to a child, the root, None or another client's
    /// window stays inside X; a native window's keyboard is never taken.
    pub(super) fn set_input_focus_fact(&mut self, f: &wmfacts::Fact) {
        let What::SetInputFocus { focus, .. } = f.what else {
            return;
        };
        let Some(target) = self.windows.get(&focus) else {
            return;
        };
        if target.client != f.client || !matches!(target.role, Role::Toplevel(_)) {
            return;
        }
        let Some(k) = self.keyboard_on else {
            return;
        };
        if k == focus || self.keyboard_away {
            return;
        }
        let Some(on) = self.windows.get(&k) else {
            return;
        };
        if on.client != f.client {
            return;
        }
        // the desktop must have the extension's Focus method
        if !self.state_synced() || !self.sync.as_ref().is_some_and(|s| s.has("focus")) {
            return;
        }
        let facts = self.activation_facts(f.client);
        let activation::Do::FocusOnly(now) =
            activation::decide(&activation::Request::Focus, &facts)
        else {
            return;
        };
        // the RECORD time is the X server's (the request's own may be
        // CurrentTime); translate it as A1 does
        let timestamp = if f.time == 0 {
            now
        } else {
            self.last_input
                .map_or(now, |input| activation::translate(f.time, input))
        };
        if let Some(sync) = self.sync.as_mut() {
            sync.tell(Request::Focus {
                xid: focus,
                timestamp,
            });
        }
        crate::log!(
            "-showwindows: {focus:#x} X focus moved within its client: the desktop follows (timestamp {timestamp})"
        );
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
