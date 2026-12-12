//! Adaptive playout delay for the host's 10 ms audio packets.
//!
//! PipeWire pulls 1024 frames (21.33 ms at 48 kHz) asynchronously against 10 ms arrivals, so
//! the saw-tooth spans 31.33 ms (`10 + 21.33`). A 40 ms minimum stays above that floor with
//! ~8.7 ms of LAN jitter headroom across every pull phase without periodic underruns. Over
//! the internet packets arrive in bursts: when the queue runs dry the sound stutters, the
//! target grows by 10 ms (up to 200 ms) and playback waits until the queue holds the target
//! again; after 10 s without a stutter it shrinks by 5 ms, back towards 40 ms. A queue far
//! over the target is trimmed so the sound never drifts behind the picture.

use std::time::{Duration, Instant};

pub const MIN_MS: u32 = 40;
pub const MAX_MS: u32 = 200;
const GROW_MS: u32 = 10;
const SHRINK_MS: u32 = 5;
const SHRINK_AFTER: Duration = Duration::from_secs(10);
/// How far over the target the queue may get before packets are dropped: one packet, so a
/// queue left long by a burst drains back to the target instead of keeping the delay.
const TRIM_OVER_MS: u32 = 10;
/// ...but only after that many arrivals in a row saw it over (30 ms of packets, more than
/// PipeWire's 21.33 ms pull), so the normal saw-tooth between two pulls is not mistaken
/// for a long queue.
const TRIM_AFTER: u32 = 3;

/// What to do with one arriving packet.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Queue it; `resume` says playback (paused while refilling) starts again now.
    Play { resume: bool },
    /// Queue it while playback stays paused to refill.
    Refill,
    /// Drop it: the queue is too long.
    Drop,
}

pub struct Jitter {
    target_ms: u32,
    /// Paused, filling the queue up to the target.
    refilling: bool,
    last_change: Instant,
    underruns: u32,
    /// Arrivals in a row that found the queue over the target + TRIM_OVER_MS.
    over: u32,
}

impl Jitter {
    pub fn new(now: Instant) -> Self {
        Self { target_ms: MIN_MS, refilling: true, last_change: now, underruns: 0, over: 0 }
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn underruns(&self) -> u32 {
        self.underruns
    }

    /// Starts over after a mute or a switch: refill to the current target first.
    pub fn restart(&mut self) {
        self.refilling = true;
    }

    /// A packet of `packet_ms` arrives while `queued_ms` is waiting to be played.
    pub fn arrive(&mut self, queued_ms: u32, packet_ms: u32, now: Instant) -> Verdict {
        if self.refilling {
            if queued_ms + packet_ms >= self.target_ms {
                self.refilling = false;
                return Verdict::Play { resume: true };
            }
            return Verdict::Refill;
        }
        if queued_ms == 0 {
            // The device ran dry since the last packet: the sound stuttered.
            self.underruns += 1;
            self.target_ms = (self.target_ms + GROW_MS).min(MAX_MS);
            self.last_change = now;
            self.refilling = queued_ms + packet_ms < self.target_ms;
            return if self.refilling { Verdict::Refill } else { Verdict::Play { resume: false } };
        }
        if now.duration_since(self.last_change) >= SHRINK_AFTER && self.target_ms > MIN_MS {
            self.target_ms = self.target_ms.saturating_sub(SHRINK_MS).max(MIN_MS);
            self.last_change = now;
        }
        if queued_ms > self.target_ms + TRIM_OVER_MS {
            self.over += 1;
            if self.over >= TRIM_AFTER {
                self.over = 0;
                return Verdict::Drop;
            }
        } else {
            self.over = 0;
        }
        Verdict::Play { resume: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_lan_stays_at_the_minimum() {
        let t = Instant::now();
        let mut j = Jitter::new(t);
        assert_eq!(j.arrive(0, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(10, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(20, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(30, 10, t), Verdict::Play { resume: true });
        for i in 0..2000 {
            assert_eq!(j.arrive(40, 10, t + Duration::from_millis(10 * i)), Verdict::Play { resume: false });
        }
        assert_eq!((j.target_ms(), j.underruns()), (MIN_MS, 0));
    }

    #[test]
    fn stutters_grow_the_target_and_refill_before_playing() {
        let t = Instant::now();
        let mut j = Jitter::new(t);
        j.arrive(30, 10, t);
        // The queue ran dry twice: 40 -> 50 -> 60 ms, each time refilling first.
        assert_eq!(j.arrive(0, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(10, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(20, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(30, 10, t), Verdict::Refill);
        assert_eq!(j.arrive(40, 10, t), Verdict::Play { resume: true });
        assert_eq!(j.arrive(0, 10, t), Verdict::Refill);
        assert_eq!((j.target_ms(), j.underruns()), (60, 2));
        for _ in 0..100 {
            j.restart();
            j.arrive(MAX_MS, 10, t);
            j.arrive(0, 10, t);
        }
        assert_eq!(j.target_ms(), MAX_MS);
    }

    #[test]
    fn a_calm_link_shrinks_back_and_long_queues_are_trimmed() {
        let t = Instant::now();
        let mut j = Jitter::new(t);
        j.arrive(30, 10, t);
        j.arrive(0, 10, t);
        j.arrive(40, 10, t);
        assert_eq!(j.target_ms(), 50);
        assert_eq!(j.arrive(45, 10, t + Duration::from_secs(11)), Verdict::Play { resume: false });
        assert_eq!(j.target_ms(), 45);
        // A queue that stays long for three arrivals is drained, one packet at a time.
        let at = t + Duration::from_secs(12);
        assert_eq!(j.arrive(70, 10, at), Verdict::Play { resume: false });
        assert_eq!(j.arrive(70, 10, at), Verdict::Play { resume: false });
        assert_eq!(j.arrive(70, 10, at), Verdict::Drop);
        assert_eq!(j.arrive(60, 10, at), Verdict::Play { resume: false });
        assert_eq!(j.arrive(60, 10, at), Verdict::Play { resume: false });
        assert_eq!(j.arrive(60, 10, at), Verdict::Drop);
    }

    #[test]
    fn the_saw_tooth_between_two_pulls_is_not_trimmed() {
        // PipeWire pulls 21.33 ms at a time: between two pulls the queue rises by up to three
        // 10 ms packets, so one arrival in three sees it over target + 10 ms.
        let t = Instant::now();
        let mut j = Jitter::new(t);
        j.arrive(30, 10, t);
        for _ in 0..1000 {
            for queued in [31, 41, 51] {
                assert_eq!(j.arrive(queued, 10, t), Verdict::Play { resume: false });
            }
        }
        assert_eq!((j.target_ms(), j.underruns()), (MIN_MS, 0));
    }

    #[test]
    fn pipewire_21_33ms_pull_phase_never_underruns_when_refill_queues_before_resume() {
        // Simulate PipeWire pulling 1024 frames (21.333 ms) periodically across arrival phases.
        const QUANTUM_US: u64 = 21_333;
        const PACKET_US: u64 = 10_000;
        for phase_us in [0u64, 3_333, 7_000, 11_111, 17_500, 21_000] {
            let t0 = Instant::now();
            let mut j = Jitter::new(t0);
            let mut queued_us: u64 = 0;
            let mut playing = false;
            let mut next_pull_us: u64 = 0;
            for pkt in 0..500u64 {
                let now_us = pkt * PACKET_US;
                while playing && next_pull_us <= now_us {
                    queued_us = queued_us.saturating_sub(QUANTUM_US);
                    next_pull_us += QUANTUM_US;
                }
                let queued_ms = queued_us.div_ceil(1_000) as u32;
                match j.arrive(queued_ms, 10, t0 + Duration::from_micros(now_us)) {
                    Verdict::Drop => {}
                    Verdict::Refill => {
                        playing = false;
                        queued_us += PACKET_US;
                    }
                    Verdict::Play { resume } => {
                        // Queue the packet BEFORE resuming the device.
                        queued_us += PACKET_US;
                        if resume {
                            playing = true;
                            next_pull_us = now_us + (phase_us % QUANTUM_US);
                        }
                    }
                }
            }
            assert_eq!(
                (j.target_ms(), j.underruns()),
                (MIN_MS, 0),
                "unexpected underrun at pull phase {phase_us} us"
            );
        }
    }
}
