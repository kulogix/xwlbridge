//! Which monitor is GNOME's primary one, from what mutter says.
//!
//! mutter 50.1's `GetCurrentState` keeps a stale `primary` flag after any
//! primary change: both logical monitors read `primary = true` from then on
//! (measured in the 0.3.0 live-display tests), so neither "the one with the flag" nor "the first one with the
//! flag" is the desktop's primary. Nor does every change show in a flag: an
//! `ApplyMonitorsConfig` that names a primary mutter's flags cannot tell from
//! the previous state (the case of the display matrix's live primary changes)
//! turns no flag on, and a read after it sees a pair of stale flags again.
//! This decides it from what is known:
//!
//! 1. GNOME Shell's own answer (`GetMonitors`, through the `xwlbridge-windows`
//!    extension, when it runs) says which monitor is primary: it is the
//!    authority, and it is where such a change becomes visible at all;
//! 2. otherwise one flag: that monitor (no ambiguity to resolve);
//! 3. several flags (mutter's stale pair): the one that was not flagged in the
//!    previous read is the one that became primary since (what the user did);
//! 4. still ambiguous (the first read, or several changed at once): the
//!    primary in use stays, which is said once.

/// A monitor's logical rectangle: x, y, width, height.
pub(super) type Rect = (i32, i32, i32, i32);

/// What GNOME Shell says: its monitors' rectangles, and the index of the
/// primary one.
pub(super) type ShellAnswer = (Vec<Rect>, usize);

/// What the decision can ask besides the flags.
pub(super) trait PrimarySource {
    /// Floor of the monitor rectangles GNOME Shell answered (the same
    /// coordinate space as the connectors given to [`PrimaryModel::update`]).
    fn origin(&self) -> (i32, i32);
    /// GNOME Shell's monitors (`GetMonitors`): their logical rectangles and
    /// the index of the primary one, if it can be asked.
    fn shell_monitors(&mut self) -> Option<ShellAnswer>;
    /// Says something to the operator (once per [`PrimaryModel::update`]).
    fn log(&mut self, msg: &str);
}

/// What the model knows between two reads.
pub(super) struct PrimaryModel {
    /// The primary monitor in use, by connector.
    primary: Option<String>,
    /// Every monitor's `primary` flag at the previous read, by connector.
    flags: Vec<(String, bool)>,
    /// The last "can't tell" was said.
    complained: bool,
}

impl PrimaryModel {
    pub(super) fn new() -> Self {
        PrimaryModel {
            primary: None,
            flags: Vec::new(),
            complained: false,
        }
    }

    fn flagged_before(&self, connector: &str) -> bool {
        self.flags.iter().any(|(c, f)| c == connector && *f)
    }

    /// The index (into `monitors`) of the monitor to show as primary, each
    /// monitor's connector and GNOME `primary` flag, and the monitors'
    /// logical rectangles in the same order (to match GNOME Shell's own
    /// answer). `None` only without monitors.
    pub(super) fn update(
        &mut self,
        monitors: &[(&str, bool)],
        rects: &[Rect],
        src: &mut dyn PrimarySource,
    ) -> Option<usize> {
        if monitors.is_empty() {
            return None;
        }
        // GNOME Shell says which monitor is primary: what it says, by its
        // rectangle (matched with or without the layout's own offset; GNOME
        // Shell's monitors can start at a negative coordinate). Mirrored
        // monitors share one rectangle, and then more than one of ours
        // matches: that is no answer, and the flags decide instead.
        let shell = src.shell_monitors().and_then(|(mons, primary)| {
            let want = *mons.get(primary)?;
            let (ox, oy) = src.origin();
            let shift = |dx, dy| (want.0 - dx, want.1 - dy, want.2, want.3);
            let matches: Vec<usize> = rects
                .iter()
                .enumerate()
                .filter(|&(_, &r)| r == want || r == shift(ox, oy) || r == shift(-ox, -oy))
                .map(|(i, _)| i)
                .collect();
            match matches.as_slice() {
                [only] => Some(*only),
                _ => None,
            }
        });
        let flagged: Vec<usize> = (0..monitors.len()).filter(|&i| monitors[i].1).collect();
        let in_use = self
            .primary
            .as_deref()
            .and_then(|p| monitors.iter().position(|m| m.0 == p));
        // the flagged monitors that were not flagged at the previous read
        let turned_on: Vec<usize> = flagged
            .iter()
            .copied()
            .filter(|&i| !self.flagged_before(monitors[i].0))
            .collect();
        let choice = shell.or(match flagged.as_slice() {
            // one flag: that is the primary
            [only] => Some(*only),
            // nothing flagged: nothing new
            [] => None,
            // several (mutter 50.1): the one whose flag turned on since
            // the previous read is the user's choice
            _ => match turned_on.as_slice() {
                [one] => Some(*one),
                _ => None,
            },
        });
        if choice.is_none() && flagged.len() > 1 {
            // no answer from GNOME Shell and mutter: keep the primary in use
            if !self.complained {
                src.log(
                    "gnome: mutter can't say which monitor is primary (stale flags); keeping \
                     the one in use",
                );
            }
            self.complained = true;
        } else {
            self.complained = false;
        }
        // a first read with nothing to tell is no answer at all
        let choice = choice.or(in_use).or(match flagged.as_slice() {
            [only] => Some(*only),
            _ => None,
        });
        if let Some(i) = choice {
            self.primary = Some(monitors[i].0.to_string());
        }
        self.flags = monitors.iter().map(|&(c, f)| (c.to_string(), f)).collect();
        choice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GNOME Shell's answer (as `GetMonitors` would give it: monitor
    /// rectangles in logical coordinates and the primary's index), and what
    /// was logged.
    #[derive(Default)]
    struct Src {
        shell: Option<ShellAnswer>,
        log: Vec<String>,
    }

    impl Src {
        /// GNOME Shell's view of `monitors` at `rects`, with `primary` flagged.
        fn saying(rects: &[Rect], primary: usize) -> Self {
            Src {
                shell: Some((rects.to_vec(), primary)),
                log: Vec::new(),
            }
        }
    }

    impl PrimarySource for Src {
        fn origin(&self) -> (i32, i32) {
            (0, 0)
        }

        fn shell_monitors(&mut self) -> Option<ShellAnswer> {
            self.shell.clone()
        }

        fn log(&mut self, msg: &str) {
            self.log.push(msg.to_string());
        }
    }

    const A: &str = "DP-1";
    const B: &str = "HDMI-1";
    const C: &str = "DP-2";

    fn side_by_side() -> [Rect; 2] {
        [(0, 0, 1280, 800), (1280, 0, 1280, 800)]
    }

    #[test]
    fn one_flag_is_the_primary() {
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        let r = side_by_side();
        assert_eq!(m.update(&[(A, true), (B, false)], &r, &mut s), Some(0));
        assert_eq!(m.update(&[(A, false), (B, true)], &r, &mut s), Some(1));
        assert!(s.log.is_empty());
    }

    /// mutter 50.1 after a primary change: both flags set. The monitor
    /// whose flag went on since the last read is the user's choice.
    #[test]
    fn several_flags_take_the_one_that_turned_on() {
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        let r = side_by_side();
        let step = |m: &mut PrimaryModel, f: (bool, bool), s: &mut Src| {
            m.update(&[(A, f.0), (B, f.1)], &r, s)
        };
        assert_eq!(step(&mut m, (true, false), &mut s), Some(0));
        // the user makes the second monitor primary: both flags now
        assert_eq!(step(&mut m, (true, true), &mut s), Some(1));
        // the stale pair on its own says nothing new: the primary in use
        // stays
        assert_eq!(step(&mut m, (true, true), &mut s), Some(1));
        // both flags already on: nothing turned on, so nothing is newer
        // than the primary in use
        assert_eq!(step(&mut m, (true, true), &mut s), Some(1));
        // a flag going away is an answer again; then the user makes the
        // first primary, which turns its flag on
        assert_eq!(step(&mut m, (false, true), &mut s), Some(1));
        // (both flags already on: nothing says which is newer, so the
        // primary in use stays, and that was said once)
        assert_eq!(step(&mut m, (true, true), &mut s), Some(0));
        assert_eq!(s.log.len(), 1, "{:?}", s.log);
    }

    /// GNOME Shell's answer settles what the flags cannot, whatever they say.
    #[test]
    fn several_flags_ask_gnome_shell() {
        let mut m = PrimaryModel::new();
        let mut s = Src::saying(&side_by_side(), 1);
        let flags = [(A, true), (B, true)];
        assert_eq!(
            m.update(&flags, &side_by_side(), &mut s),
            Some(1),
            "the extension's answer"
        );
        // an answer that is not one of the monitors is no answer
        let mut m = PrimaryModel::new();
        let mut s = Src::saying(&[(5000, 0, 1280, 800)], 0);
        assert_eq!(
            m.update(&[(A, true), (B, true), (C, false)], &side_by_side(), &mut s),
            None
        );
        assert_eq!(s.log.len(), 1);
    }

    /// GNOME Shell's rectangles are matched with or without the layout's own
    /// offset (mutter can report a layout starting at a negative coordinate
    /// where GNOME Shell's monitor starts at 0).
    #[test]
    fn gnome_shells_rectangles_match_across_an_offset() {
        let mut m = PrimaryModel::new();
        // GNOME Shell: primary at 1920; mutter's layout: the same one at 1920
        let mut s = Src::saying(&[(-1920, -1080, 1920, 1080), (0, -1080, 1920, 1080)], 1);
        let rects = [(-1920, -1080, 1920, 1080), (0, -1080, 1920, 1080)];
        assert_eq!(m.update(&[(A, false), (B, true)], &rects, &mut s), Some(1));
        // GNOME Shell answers in a space offset by the layout's floor
        let mut m = PrimaryModel::new();
        let mut s = Src::saying(&[(1920, 1080, 1920, 1080), (3840, 1080, 1920, 1080)], 1);
        let rects = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
        assert_eq!(m.update(&[(A, false), (B, true)], &rects, &mut s), Some(1));
    }

    /// Mirrored monitors share one rectangle: when GNOME Shell's primary
    /// rectangle matches both of ours, the first match is not taken as the
    /// answer; the flags decide instead.
    #[test]
    fn an_ambiguous_rectangle_match_falls_back_to_the_flags() {
        let mirrored = [(0, 0, 1280, 800), (0, 0, 1280, 800)];
        // shell's primary rectangle is monitor 1's, which monitor 0 shares:
        // one flag says monitor 1, the first rectangle match would say 0
        let mut m = PrimaryModel::new();
        let mut s = Src::saying(&mirrored, 1);
        assert_eq!(
            m.update(&[(A, false), (B, true)], &mirrored, &mut s),
            Some(1),
            "the flag, not the first rectangle"
        );
        // a stale pair has history to tell: the flag that turned on
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        assert_eq!(
            m.update(&[(A, true), (B, false)], &mirrored, &mut s),
            Some(0)
        );
        let mut s = Src::saying(&mirrored, 0);
        assert_eq!(
            m.update(&[(A, true), (B, true)], &mirrored, &mut s),
            Some(1),
            "the flag that turned on, not the first rectangle"
        );
    }

    /// Nothing to tell: the primary in use stays, and that is said once.
    #[test]
    fn without_history_or_shell_the_primary_in_use_stays() {
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        let r = side_by_side();
        assert_eq!(m.update(&[(A, true), (B, true)], &r, &mut s), None);
        assert_eq!(s.log.len(), 1);
        assert_eq!(m.update(&[(A, true), (B, true)], &r, &mut s), None);
        assert_eq!(s.log.len(), 1, "said once, not on every read");
        // one flag is an answer again
        assert_eq!(m.update(&[(A, false), (B, true)], &r, &mut s), Some(1));
        // no monitor, no primary
        assert_eq!(m.update(&[], &[], &mut s), None);
    }

    /// A monitor plugged in before the primary does not move it, and one
    /// whose flag turns on while others are flagged is the new primary.
    #[test]
    fn the_primary_follows_its_connector() {
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        let r3 = [
            (-1280, 0, 1280, 800),
            (0, 0, 1280, 800),
            (1280, 0, 1280, 800),
        ];
        assert_eq!(
            m.update(&[(A, false), (B, true)], &side_by_side(), &mut s),
            Some(1)
        );
        // C plugged in before: B is still the primary
        assert_eq!(
            m.update(&[(C, false), (A, false), (B, true)], &r3, &mut s),
            Some(2)
        );
        // A's flag turns on next to B's: A
        assert_eq!(
            m.update(&[(C, false), (A, true), (B, true)], &r3, &mut s),
            Some(1)
        );
    }

    /// V22, live_primary_only_flip: mutter 50.1's flags for the case's two primary changes (a stale pair from the
    /// first change on, run/ux_v22i/probe/pm/ and probe/base_*), and what the model answers for them.
    #[test]
    fn a_stale_pair_does_not_keep_x_on_the_old_primary_with_gnome_shell() {
        let r = side_by_side();
        // loaded with A primary (one flag)
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        assert_eq!(m.update(&[(A, true), (B, false)], &r, &mut s), Some(0));
        // change 1: the first read after it already has the stale pair; the
        // flag that turned on says B
        let mut s = Src::default();
        assert_eq!(
            m.update(&[(A, true), (B, true)], &r, &mut s),
            Some(1),
            "the flag that turned on"
        );
        // change 2: the pair again, nothing turned on. GNOME Shell says A:
        // it is the answer wherever it can be heard
        let mut s = Src::saying(&r, 0);
        assert_eq!(
            m.update(&[(A, true), (B, true)], &r, &mut s),
            Some(0),
            "GNOME Shell's answer"
        );
        assert!(s.log.is_empty(), "{:?}", s.log);
        // without GNOME Shell (the container), a stale pair is no answer:
        // the primary in use stays, said once
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        assert_eq!(m.update(&[(A, true), (B, false)], &r, &mut s), Some(0));
        assert_eq!(m.update(&[(A, true), (B, true)], &r, &mut s), Some(1));
        assert_eq!(
            m.update(&[(A, true), (B, true)], &r, &mut s),
            Some(1),
            "kept, not guessed"
        );
        assert_eq!(s.log.len(), 1, "{:?}", s.log);
    }

    /// GNOME Shell is the authority even over a lone flag: mutter can flag one
    /// monitor while GNOME Shell says the other (the flag is the fallback for
    /// when nobody can answer).
    #[test]
    fn a_lone_stale_flag_yields_to_gnome_shell() {
        let r = side_by_side();
        let mut m = PrimaryModel::new();
        let mut s = Src::saying(&r, 1);
        assert_eq!(m.update(&[(A, true), (B, false)], &r, &mut s), Some(1));
        let mut m = PrimaryModel::new();
        let mut s = Src::default();
        assert_eq!(m.update(&[(A, true), (B, false)], &r, &mut s), Some(0));
    }

    /// The built-in engine (and every other engine) uses this same model: a
    /// first live change is followed by GNOME Shell's answer, not by a
    /// leftover primary from before the change.
    #[test]
    fn the_builtin_engine_follows_a_first_change_by_gnome_shell() {
        let r = side_by_side();
        let mut m = PrimaryModel::new();
        // no read before: mutter already has the stale pair, GNOME Shell
        // knows that B is primary now
        let mut s = Src::saying(&r, 1);
        assert_eq!(
            m.update(&[(A, true), (B, true)], &r, &mut s),
            Some(1),
            "known from GetMonitors, not kept from a previous read"
        );
        assert!(s.log.is_empty(), "{:?}", s.log);
    }
}
