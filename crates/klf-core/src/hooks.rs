//! 2.0.1: is a low-level hook really gone? Windows removes a hook silently when it answers too
//! slowly; the program guessed it from "the session had input that the hook never saw". Input on
//! the secure desktop (lock screen, UAC, Ctrl+Alt+Del), a locked or disconnected session, or
//! another hook that eats keys gives the same picture while our hooks are fine (about 500 false
//! alerts in 3 weeks on one PC, and the safety brake set off for nothing). The suspicion is now
//! confirmed by a probe: one injected event of each kind (an absolute mouse move to the pixel where
//! the pointer already is, and the key-up of an unassigned key, both marked; a relative move of 0,0
//! or a wheel turn of 0 never reaches the hooks), which every hook still in place sees within a few milliseconds.
//! A group of hooks is reinstalled only when one of its hooks did NOT see its probe (and only that
//! counts for the safety brake).

/// Bits set by the hooks that saw the probe.
pub const SEEN_CAPS_KEY: u32 = 1;
pub const SEEN_CLICK_MOUSE: u32 = 2;
pub const SEEN_TYPING_KEY: u32 = 4;
pub const SEEN_TYPING_MOUSE: u32 = 8;

/// How long the probe is given before its verdict (the hooks answer in a few ms when alive).
pub const PROBE_WAIT_MS: u32 = 300;
/// At most one probe in this time (a suspicion that comes back every 5 s is probed every 30 s).
pub const PROBE_EVERY_MS: u64 = 30_000;

/// The group of hooks was suspected, and at least one of the hooks expected (`expect`, bits of the
/// hooks installed) did not see its probe: really lost. Never lost when it was not suspected, nor
/// when nothing was expected (no hook installed: the "absent" path handles it).
pub fn lost(suspected: bool, expect: u32, seen: u32) -> bool {
    suspected && expect != 0 && seen & expect != expect
}

/// A journal line written at most once per period (ms): "false alarm" every hour, not every 30 s.
#[derive(Default, Debug, Clone, Copy)]
pub struct Every {
    last: Option<u64>,
}

impl Every {
    pub const fn new() -> Self {
        Self { last: None }
    }
    /// true (and remembered) when the last `true` was at least `period` ms ago, or never.
    pub fn due(&mut self, now: u64, period: u64) -> bool {
        if self.last.is_some_and(|t| now.saturating_sub(t) < period) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hook_that_saw_its_probe_is_alive() {
        let both = SEEN_CAPS_KEY | SEEN_CLICK_MOUSE;
        assert!(!lost(true, both, both));
        assert!(!lost(true, both, both | SEEN_TYPING_KEY));
        // the keyboard hook missed its probe, the mouse one saw it: lost (removal is per hook)
        assert!(lost(true, both, SEEN_CLICK_MOUSE));
        assert!(lost(true, both, 0));
        // only the keyboard hook installed (the mouse one refused): only it is expected
        assert!(!lost(true, SEEN_CAPS_KEY, SEEN_CAPS_KEY));
    }

    #[test]
    fn never_lost_without_suspicion_or_hook() {
        assert!(!lost(false, SEEN_TYPING_KEY | SEEN_TYPING_MOUSE, 0));
        assert!(!lost(true, 0, 0));
    }

    #[test]
    fn every_hour_at_most() {
        let mut e = Every::new();
        assert!(e.due(1_000, 3_600_000));
        assert!(!e.due(1_000 + 30_000, 3_600_000));
        assert!(!e.due(1_000 + 3_599_999, 3_600_000));
        assert!(e.due(1_000 + 3_600_000, 3_600_000));
        // a clock that goes back (never more than once in the period either)
        assert!(!e.due(0, 3_600_000));
    }
}
