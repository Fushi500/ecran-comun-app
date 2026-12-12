//! Pause and bitrate decisions shared by the platform hosts.
//!
//! The core sets [`StreamControl`](ec_core::media::StreamControl): `paused` while nobody
//! watches, and a target `bitrate_bps` (0 for the backend default). A host stops capturing
//! and encoding while paused, and follows the target within the client's `max_kbps`.
//! Encoders cannot change rate for free, so [`RateFollower`] only reports a change when the
//! target moved far enough and the last change is old enough.

// The platform hosts share this module.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::time::{Duration, Instant};

/// Fallback wait cap for a paused worker waiting on [`ec_core::media::StreamControl::wake`].
pub(crate) const PAUSE_POLL: Duration = Duration::from_secs(2);

/// What a worker loop should do this round, from the `paused` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Capture and encode as usual.
    Run,
    /// First round after the flag went up: drop what is in flight, then wait.
    Pausing,
    /// Still paused: sleep [`PAUSE_POLL`] and look again.
    Paused,
    /// First round after the flag went down: forget every picture taken before the pause and
    /// start from a fresh capture, so the next keyframe shows the screen as it is now.
    Resumed,
}

/// Turns the `paused` flag into [`Phase`]s.
#[derive(Default)]
pub(crate) struct PauseGate {
    paused: bool,
}

impl PauseGate {
    pub(crate) fn observe(&mut self, paused: bool) -> Phase {
        let phase = match (self.paused, paused) {
            (false, false) => Phase::Run,
            (false, true) => Phase::Pausing,
            (true, true) => Phase::Paused,
            (true, false) => Phase::Resumed,
        };
        self.paused = paused;
        phase
    }
}

/// The bitrate a host wants: the core's target (0 means `default_bps`) capped at the client's
/// `max_kbps` (0 means no cap). The cap always wins.
pub(crate) fn wanted_bps(target_bps: u32, default_bps: u32, max_kbps: u32) -> u32 {
    let wanted = if target_bps == 0 { default_bps } else { target_bps };
    match max_kbps {
        0 => wanted,
        kbps => wanted.min(kbps.saturating_mul(1000)),
    }
}

/// Decides when the running encoder should move to a new bitrate.
pub(crate) struct RateFollower {
    current: u32,
    cap: Option<u32>,
    /// A change needs a move of more than this many percent of the current rate.
    threshold_percent: u64,
    /// Changes are at least this far apart.
    min_interval: Duration,
    last_change: Option<Instant>,
}

impl RateFollower {
    pub(crate) fn new(current: u32, max_kbps: u32, threshold_percent: u64, min_interval: Duration) -> Self {
        let cap = (max_kbps != 0).then(|| max_kbps.saturating_mul(1000));
        Self { current, cap, threshold_percent, min_interval, last_change: None }
    }

    /// The encoder could not take the rate `update` returned: go back to `previous`. The change
    /// interval still applies, so a retry waits one interval.
    pub(crate) fn rollback(&mut self, previous: u32) {
        self.current = previous;
    }

    pub(crate) fn current(&self) -> u32 {
        self.current
    }

    /// The new rate to apply for `wanted`, or `None` to keep the current one. The caller
    /// applies it; the follower assumes it took effect. A rate above the client's cap is
    /// always brought down (the hysteresis never holds a host over the cap).
    pub(crate) fn update(&mut self, now: Instant, wanted: u32) -> Option<u32> {
        if wanted == self.current || wanted == 0 {
            return None;
        }
        if self.last_change.is_some_and(|at| now.saturating_duration_since(at) < self.min_interval) {
            return None;
        }
        let over_cap = self.cap.is_some_and(|cap| self.current > cap);
        let moved = u64::from(wanted.abs_diff(self.current)) * 100;
        if !over_cap && moved <= u64::from(self.current) * self.threshold_percent {
            return None;
        }
        self.current = wanted;
        self.last_change = Some(now);
        Some(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: u32 = 30_000_000;

    #[test]
    fn the_gate_reports_each_edge_once() {
        let mut gate = PauseGate::default();
        let seen: Vec<_> = [false, true, true, true, false, false, true, false]
            .into_iter()
            .map(|paused| gate.observe(paused))
            .collect();
        assert_eq!(
            seen,
            [
                Phase::Run,
                Phase::Pausing,
                Phase::Paused,
                Phase::Paused,
                Phase::Resumed,
                Phase::Run,
                Phase::Pausing,
                Phase::Resumed
            ]
        );
    }

    #[test]
    fn zero_target_means_the_default_and_the_cap_wins() {
        assert_eq!(wanted_bps(0, DEFAULT, 0), DEFAULT);
        assert_eq!(wanted_bps(12_000_000, DEFAULT, 0), 12_000_000);
        assert_eq!(wanted_bps(0, DEFAULT, 10_000), 10_000_000);
        assert_eq!(wanted_bps(40_000_000, DEFAULT, 25_000), 25_000_000);
        assert_eq!(wanted_bps(8_000_000, DEFAULT, 25_000), 8_000_000);
        assert_eq!(wanted_bps(u32::MAX, DEFAULT, u32::MAX), u32::MAX);
    }

    #[test]
    fn small_moves_are_ignored_and_big_ones_follow() {
        let now = Instant::now();
        let mut rate = RateFollower::new(DEFAULT, 0, 20, Duration::from_secs(1));
        assert_eq!(rate.update(now, DEFAULT), None);
        assert_eq!(rate.update(now, 25_000_000), None, "16.7% is inside the band");
        assert_eq!(rate.update(now, 36_000_000), None, "exactly 20% is inside the band");
        assert_eq!(rate.update(now, 20_000_000), Some(20_000_000));
        assert_eq!(rate.current(), 20_000_000);
    }

    #[test]
    fn changes_are_at_least_one_interval_apart() {
        let now = Instant::now();
        let mut rate = RateFollower::new(DEFAULT, 0, 20, Duration::from_secs(1));
        assert_eq!(rate.update(now, 10_000_000), Some(10_000_000));
        assert_eq!(rate.update(now + Duration::from_millis(900), 30_000_000), None);
        assert_eq!(rate.update(now + Duration::from_secs(1), 30_000_000), Some(30_000_000));
    }

    #[test]
    fn a_rate_over_a_lowered_cap_comes_down_even_inside_the_band() {
        let now = Instant::now();
        let mut rate = RateFollower::new(DEFAULT, 28_000, 20, Duration::from_secs(1));
        assert_eq!(rate.update(now, 28_000_000), Some(28_000_000));
        let mut rate = RateFollower::new(DEFAULT, 28_000, 20, Duration::ZERO);
        assert_eq!(rate.update(now, wanted_bps(0, DEFAULT, 28_000)), Some(28_000_000));
        assert_eq!(rate.update(now, 27_000_000), None, "under the cap and inside the band");
    }

    #[test]
    fn a_failed_change_is_retried_after_the_interval() {
        let now = Instant::now();
        let mut rate = RateFollower::new(DEFAULT, 0, 20, Duration::from_secs(1));
        assert_eq!(rate.update(now, 10_000_000), Some(10_000_000));
        rate.rollback(DEFAULT);
        assert_eq!(rate.current(), DEFAULT);
        assert_eq!(rate.update(now + Duration::from_millis(500), 10_000_000), None);
        assert_eq!(rate.update(now + Duration::from_secs(1), 10_000_000), Some(10_000_000));
    }

    #[test]
    fn a_zero_target_never_reaches_the_encoder() {
        let mut rate = RateFollower::new(DEFAULT, 0, 10, Duration::ZERO);
        assert_eq!(rate.update(Instant::now(), 0), None);
    }
}
