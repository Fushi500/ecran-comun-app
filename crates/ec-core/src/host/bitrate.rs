//! The video rate a host aims for on one link: loss, skipped frames and queueing delay cut
//! it; a clean link raises it again.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::congestion::INITIAL_WINDOW_BYTES;

const MIN_REMOTE_START_BPS: u32 = 2_000_000;
pub(super) const REMOTE_START_BPS: u32 = 10_000_000;
pub(super) const REMOTE_RTT: Duration = Duration::from_millis(8);
const MIN_BPS: u32 = 500_000;
/// The encoder never goes below this, whatever the parity takes.
const MIN_ENCODER_BPS: u32 = 300_000;
/// Fewer video datagrams than this in a sample is an idle screen: no rise. Fewer packets
/// in all is no loss rate.
const MIN_ACTIVE_PACKETS: u64 = 15;
/// Loss is a rate only over at least this many packets.
const MIN_LOSS_SAMPLE: u64 = 40;
const MIN_LOSSY_PERCENT: u64 = 2;
const DEFAULT_DECREASE_FROM_BPS: u32 = 20_000_000;
const DEFAULT_RECOVERY_BPS: u32 = 40_000_000;
/// The least time between two cuts: the link needs that long to show the last one.
const CUT_COOLDOWN: Duration = Duration::from_millis(500);
/// After a cut, the rate holds this long before it rises again.
const HOLD_AFTER_CUT: Duration = Duration::from_secs(2);
/// A clean, busy link raises the rate once per step.
const RISE_STEP: Duration = Duration::from_secs(1);
/// Smoothed RTT samples kept for the delay floor (what the path takes with no queue).
const FLOOR_WINDOW: Duration = Duration::from_secs(10);
/// The queue is the lowest smoothed RTT over this window above the floor: jitter makes
/// single samples high, a standing queue makes all of them high.
const QUEUE_WINDOW: Duration = Duration::from_secs(1);
/// Queueing delay that stops rises, cuts gently, and cuts hard (each at least the fraction
/// of the floor in the second field: a long path jitters more).
const QUEUE_HOLD: (Duration, u32) = (Duration::from_millis(25), 4);
const QUEUE_CUT: (Duration, u32) = (Duration::from_millis(50), 2);
const QUEUE_SEVERE: (Duration, u32) = (Duration::from_millis(200), 1);
const MAX_FEC_PERCENT: u8 = 50;

/// One look at the link, every `LINK_SAMPLE_INTERVAL`.
#[derive(Clone, Copy, Debug)]
pub(super) struct LinkSample {
    pub(super) now: Instant,
    pub(super) paused: bool,
    /// quinn's smoothed RTT.
    pub(super) rtt: Duration,
    /// Frames skipped because the send queue was full, since the last sample.
    pub(super) skipped: u64,
    /// Frames the client lost although they had parity, since the last sample.
    pub(super) unrepaired: u64,
    /// Packets the connection lost and sent since the last sample (video, audio and the rest).
    pub(super) lost: u64,
    pub(super) sent: u64,
    /// Video datagrams this stream queued since the last sample: audio alone (100 packets a
    /// second, silent or not) says nothing about what the video could send.
    pub(super) video_sent: u64,
}

pub(super) struct Bitrate {
    /// Wire budget for video in bits per second, parity included (0 = backend default).
    target: u32,
    cap: Option<u32>,
    /// Rises wait until then.
    rise_at: Instant,
    last_cut: Option<Instant>,
    /// The highest smoothed RTT since the last delay cut: while the RTT keeps falling well
    /// below it the queue is draining, and another cut would only overshoot.
    rtt_peak: Option<Duration>,
    /// The smoothed RTT of the last sample.
    last_rtt: Duration,
    /// Loss above this share of the packets sent cuts the rate, in percent.
    lossy_percent: u64,
    /// Remote paths start below the default and give keyframes more parity.
    remote: bool,
    rtts: VecDeque<(Instant, Duration)>,
    /// Packet loss, smoothed, in tenths of a percent.
    loss_tenths: u32,
}

impl Bitrate {
    /// `max_kbps`: the client's cap (0 = none). `fec_percent`: the parity the client asked for.
    pub(super) fn new(now: Instant, rtt: Duration, max_kbps: u32, fec_percent: u8) -> Self {
        let cap = (max_kbps != 0).then(|| max_kbps.saturating_mul(1000));
        let remote = rtt > REMOTE_RTT;
        let target = if remote {
            // Before the first acknowledgement, QUIC can put only one initial
            // window on the wire. Generating much more in that RTT fills our
            // queue with frames behind the opening keyframe. Ignore differences
            // within the Linux encoder's 20% hysteresis.
            let window_bps = u128::from(INITIAL_WINDOW_BYTES) * 8_000 / rtt.as_millis();
            let start = if window_bps >= u128::from(REMOTE_START_BPS) * 4 / 5 {
                REMOTE_START_BPS
            } else {
                (window_bps as u32).max(MIN_REMOTE_START_BPS)
            };
            start.min(cap.unwrap_or(u32::MAX))
        } else {
            cap.unwrap_or(0)
        };
        // Loss the parity repairs loses no frame: it is not a reason to lower the picture's
        // quality (and on Linux every rate change restarts the encoder with a keyframe). With
        // 20% parity a frame is lost only when a fifth of its packets is; loss counts as
        // congestion from half the parity on, and from 2% without parity.
        let lossy_percent = (u64::from(fec_percent) / 2).max(MIN_LOSSY_PERCENT);
        let mut rtts = VecDeque::new();
        if !rtt.is_zero() {
            rtts.push_back((now, rtt));
        }
        Self {
            target,
            cap,
            rise_at: now + RISE_STEP,
            last_cut: None,
            rtt_peak: None,
            last_rtt: rtt,
            lossy_percent,
            remote,
            rtts,
            loss_tenths: 0,
        }
    }

    /// The wire budget in bits per second, parity included (0 = backend default).
    pub(super) fn target(&self) -> u32 {
        self.target
    }

    /// The rate for the encoder: the wire budget less `fec_percent` parity on top of it.
    pub(super) fn encoder_target(&self, fec_percent: u8) -> u32 {
        if self.target == 0 {
            return 0;
        }
        let fec = u64::from(fec_percent.min(MAX_FEC_PERCENT));
        let net = u64::from(self.target) * 100 / (100 + fec);
        (net as u32).max(MIN_ENCODER_BPS)
    }

    /// Parity for the next video frame. The client's `base_fec` (0 = it wants none) rises
    /// with the loss seen, and a keyframe on a remote or lossy path gets more: a lost
    /// keyframe freezes the picture until the next one arrives.
    pub(super) fn video_fec(&self, base_fec: u8, keyframe: bool) -> u8 {
        if base_fec == 0 {
            return 0;
        }
        let loss = self.loss_tenths.div_ceil(10).min(100) as u8;
        let adaptive = if loss >= 2 { loss.saturating_mul(2).saturating_add(10) } else { 0 };
        let fec = base_fec.max(adaptive).min(MAX_FEC_PERCENT);
        if keyframe && (self.remote || loss >= 1) { fec.saturating_add(10).min(MAX_FEC_PERCENT) } else { fec }
    }

    /// The queueing delay now: the lowest smoothed RTT of the last `QUEUE_WINDOW` above the
    /// lowest of the last `FLOOR_WINDOW`.
    fn queue_delay(&self, now: Instant) -> Duration {
        let floor = self.rtts.iter().map(|&(_, rtt)| rtt).min().unwrap_or_default();
        let recent = self
            .rtts
            .iter()
            .filter(|&&(at, _)| now.saturating_duration_since(at) < QUEUE_WINDOW)
            .map(|&(_, rtt)| rtt)
            .min()
            .unwrap_or(floor);
        recent.saturating_sub(floor)
    }

    fn floor(&self) -> Duration {
        self.rtts.iter().map(|&(_, rtt)| rtt).min().unwrap_or_default()
    }

    fn cut(&mut self, now: Instant, percent: u64) {
        let from = if self.target == 0 { DEFAULT_DECREASE_FROM_BPS } else { self.target };
        let reduced = (u64::from(from) * percent / 100) as u32;
        self.target = reduced.max(MIN_BPS).min(self.cap.unwrap_or(u32::MAX));
        self.last_cut = Some(now);
        self.rise_at = now + HOLD_AFTER_CUT;
    }

    pub(super) fn sample(&mut self, s: LinkSample) {
        if s.paused {
            // Nothing is sent: no RTT worth keeping, and the rate must not rise blind.
            self.rise_at = s.now + RISE_STEP;
            return;
        }
        if !s.rtt.is_zero() {
            self.rtts.push_back((s.now, s.rtt));
        }
        while self.rtts.front().is_some_and(|&(at, _)| s.now.saturating_duration_since(at) > FLOOR_WINDOW) {
            self.rtts.pop_front();
        }
        let active = s.video_sent >= MIN_ACTIVE_PACKETS;
        if s.sent >= MIN_ACTIVE_PACKETS {
            let now_tenths = (u128::from(s.lost) * 1000 / u128::from(s.sent)).min(1000) as u32;
            self.loss_tenths = (self.loss_tenths * 3 + now_tenths) / 4;
        } else if s.lost == 0 {
            self.loss_tenths = self.loss_tenths * 7 / 8;
        }
        // Loss declared this interval can refer to packets sent in a prior interval. quinn counts
        // a congestion event for every lost ack-eliciting packet, so it is not a signal of its
        // own: one lost packet on a LAN must not cut the rate. Loss counts only above
        // `lossy_percent` of at least MIN_LOSS_SAMPLE packets (an idle screen sends a handful).
        let lossy = s.sent >= MIN_LOSS_SAMPLE
            && u128::from(s.lost) * 100 > u128::from(s.sent) * u128::from(self.lossy_percent);
        let heavy_loss = s.sent >= MIN_LOSS_SAMPLE && u128::from(s.lost) * 100 >= u128::from(s.sent) * 20;
        // A link that drains less than the encoder sends shows up first as a queue in front
        // of it (a phone hotspot or a busy Wi-Fi buffers seconds before it drops anything),
        // then as frames skipped at the host's own send queue, and as frames the parity
        // could not repair.
        let floor = self.floor();
        let threshold = |(min, div): (Duration, u32)| min.max(floor / div);
        let queue = self.queue_delay(s.now);
        // A cut shows on the link a round trip later at the soonest.
        let since_cut = self.last_cut.map(|at| s.now.saturating_duration_since(at));
        let can_cut = since_cut.is_none_or(|d| d >= CUT_COOLDOWN);
        let can_delay_cut = since_cut.is_none_or(|d| d >= CUT_COOLDOWN.max(s.rtt));
        // While the RTT keeps falling after a delay cut the queue is draining: wait for it. A
        // queue that stops shrinking short of empty is cut again.
        if let Some(peak) = &mut self.rtt_peak {
            *peak = (*peak).max(s.rtt);
        }
        let draining = self.rtt_peak.is_some_and(|peak| s.rtt < peak * 9 / 10) && s.rtt < self.last_rtt;
        if !s.rtt.is_zero() {
            self.last_rtt = s.rtt;
        }
        if can_cut && (s.skipped != 0 || lossy || s.unrepaired != 0) {
            self.cut(s.now, if heavy_loss || s.skipped >= 2 { 55 } else { 70 });
        } else if can_delay_cut && !draining && queue >= threshold(QUEUE_SEVERE) {
            self.cut(s.now, 60);
            self.rtt_peak = Some(s.rtt);
        } else if can_delay_cut && !draining && queue >= threshold(QUEUE_CUT) {
            self.cut(s.now, 85);
            self.rtt_peak = Some(s.rtt);
        } else if !active || queue >= threshold(QUEUE_HOLD) || self.last_cut == Some(s.now) {
            // An idle screen says nothing about the link, and a queue says it is full.
            self.rise_at = self.rise_at.max(s.now + RISE_STEP);
        } else if self.target != 0 && s.now >= self.rise_at && s.rtt <= floor + threshold(QUEUE_HOLD) {
            // A rise also waits for the current RTT to settle. On a long, stable path,
            // probe faster until we reach the regular remote rate or make a cut.
            let probing = self.remote
                && self.last_cut.is_none()
                && self.target < REMOTE_START_BPS
                && self.loss_tenths == 0
                && self.rtts.iter().all(|&(_, rtt)| rtt <= floor + floor / 8);
            let raised = u64::from(self.target) * (if probing { 125 } else { 112 }) / 100;
            self.target = match self.cap {
                Some(cap) => raised.min(u64::from(cap)) as u32,
                None if raised > u64::from(DEFAULT_RECOVERY_BPS) => 0,
                None => raised as u32,
            };
            self.rise_at = s.now + RISE_STEP;
        }
        if queue < threshold(QUEUE_HOLD) {
            self.rtt_peak = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn at(now: Instant, rtt_ms: u64) -> LinkSample {
        LinkSample {
            now,
            paused: false,
            rtt: MS * rtt_ms as u32,
            skipped: 0,
            unrepaired: 0,
            lost: 0,
            sent: 100,
            video_sent: 100,
        }
    }

    #[test]
    fn lan_keeps_default_until_there_is_pressure() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS, 0, 0);
        rate.sample(LinkSample { lost: 2, ..at(now + Duration::from_secs(10), 1) });
        assert_eq!(rate.target(), 0);
        rate.sample(LinkSample { lost: 3, ..at(now + Duration::from_secs(11), 1) });
        assert_eq!(rate.target(), 14_000_000);
        rate.sample(LinkSample { skipped: 1, ..at(now + Duration::from_secs(12), 1) });
        assert_eq!(rate.target(), 9_800_000);
        // One lost packet does not cut.
        rate.sample(LinkSample { lost: 1, ..at(now + Duration::from_secs(13), 1) });
        assert_eq!(rate.target(), 9_800_000);
        rate.sample(LinkSample { lost: 3, ..at(now + Duration::from_secs(13), 1) });
        assert_eq!(rate.target(), 6_860_000);
        for second in 14..30 {
            rate.sample(LinkSample { skipped: 1, ..at(now + Duration::from_secs(second), 1) });
        }
        assert_eq!(rate.target(), MIN_BPS);
    }

    #[test]
    fn cuts_are_at_least_a_cooldown_apart() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS, 0, 20);
        rate.sample(LinkSample { skipped: 1, ..at(now + Duration::from_millis(250), 1) });
        assert_eq!(rate.target(), 14_000_000);
        // The next sample still shows the same backlog: no second cut yet.
        rate.sample(LinkSample { skipped: 1, ..at(now + Duration::from_millis(500), 1) });
        assert_eq!(rate.target(), 14_000_000);
        rate.sample(LinkSample { skipped: 1, ..at(now + Duration::from_millis(750), 1) });
        assert_eq!(rate.target(), 9_800_000);
    }

    #[test]
    fn loss_that_the_parity_repairs_does_not_cut_the_rate() {
        let now = Instant::now();
        // 20% parity, as every client asks for: 5% loss loses no frame.
        let mut rate = Bitrate::new(now, MS, 0, 20);
        for step in 1..=4 {
            rate.sample(LinkSample { lost: 85, sent: 1700, ..at(now + MS * 500 * step, 1) });
        }
        assert_eq!(rate.target(), 0);
    }

    #[test]
    fn sustained_loss_over_half_the_parity_still_cuts_the_rate() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS, 0, 20);
        // 15%: over half the parity, where frames start to be lost.
        rate.sample(LinkSample { lost: 255, sent: 1700, ..at(now + MS * 500, 1) });
        assert_eq!(rate.target(), 14_000_000);
        rate.sample(LinkSample { lost: 255, sent: 1700, ..at(now + MS * 1000, 1) });
        assert_eq!(rate.target(), 9_800_000);
        // 25%: beyond the parity, frames are lost: a harder cut.
        rate.sample(LinkSample { lost: 425, sent: 1700, ..at(now + MS * 1500, 1) });
        assert_eq!(rate.target(), 5_390_000);
        // A skipped frame (the send queue is full) cuts whatever the loss.
        rate.sample(LinkSample { skipped: 1, sent: 1700, ..at(now + MS * 2000, 1) });
        assert_eq!(rate.target(), 3_773_000);
    }

    #[test]
    fn a_lan_client_cap_applies_from_the_start() {
        let rate = Bitrate::new(Instant::now(), MS * 2, 9_000, 20);
        assert_eq!(rate.target(), 9_000_000);
    }

    #[test]
    fn distant_link_starts_at_one_window_per_rtt_and_probes_only_until_a_cut() {
        let now = Instant::now();
        let initial = INITIAL_WINDOW_BYTES as u32 * 8 * 10;
        let mut rate = Bitrate::new(now, MS * 100, 0, 20);
        assert_eq!(rate.target(), initial);
        rate.sample(at(now + MS * 1000, 100));
        assert_eq!(rate.target(), initial * 125 / 100);
        rate.sample(LinkSample { skipped: 1, ..at(now + MS * 1250, 100) });
        let after_cut = rate.target();
        rate.sample(at(now + MS * 3500, 100));
        assert_eq!(rate.target(), after_cut * 112 / 100);
        assert_eq!(Bitrate::new(now, MS * 60, 0, 20).target(), REMOTE_START_BPS);
        assert_eq!(Bitrate::new(now, MS * 500, 0, 20).target(), MIN_REMOTE_START_BPS);
        assert_eq!(Bitrate::new(now, MS * 500, 800, 20).target(), 800_000);
    }

    #[test]
    fn a_delay_spike_defers_a_rise_and_a_jittery_path_probes_slowly() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 100, 0, 20);
        let initial = rate.target();
        rate.sample(at(now + MS * 750, 100));
        rate.sample(at(now + MS * 1000, 155));
        assert_eq!(rate.target(), initial);
        rate.sample(at(now + MS * 1250, 100));
        assert_eq!(rate.target(), initial * 112 / 100);
    }

    #[test]
    fn remote_recovers_within_the_client_cap_on_a_clean_busy_link() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 20, 9_000, 20);
        assert_eq!(rate.target(), 9_000_000);
        rate.sample(LinkSample { skipped: 1, ..at(now, 20) });
        assert_eq!(rate.target(), 6_300_000);
        // A pause does not count as a clean link.
        rate.sample(LinkSample { paused: true, ..at(now + Duration::from_secs(20), 20) });
        rate.sample(at(now + Duration::from_millis(20_500), 20));
        assert_eq!(rate.target(), 6_300_000);
        rate.sample(at(now + Duration::from_secs(21), 20));
        assert_eq!(rate.target(), 7_056_000);
        for second in 22..=26 {
            rate.sample(at(now + Duration::from_secs(second), 20));
        }
        assert_eq!(rate.target(), 9_000_000);
    }

    #[test]
    fn remote_without_a_cap_returns_to_backend_default() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 20, 0, 20);
        assert_eq!(rate.target(), REMOTE_START_BPS);
        let mut second = 0;
        while rate.target() != 0 {
            second += 1;
            assert!(second < 60, "stuck at {}", rate.target());
            rate.sample(at(now + Duration::from_secs(second), 20));
        }
        // 10 Mbit/s to past 40 at 12% a second.
        assert_eq!(second, 13);
    }

    #[test]
    fn an_idle_screen_does_not_raise_the_rate() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 50, 0, 20);
        for second in 1..=60 {
            // Audio keeps 25 packets a sample going; the video sends a frame now and then.
            rate.sample(LinkSample { sent: 27, video_sent: 2, ..at(now + Duration::from_secs(second), 50) });
        }
        assert_eq!(rate.target(), REMOTE_START_BPS);
    }

    #[test]
    fn a_keyframe_draining_on_a_lossless_link_does_not_cut() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 20, 0, 20);
        // A startup or switch keyframe of a few hundred KB takes a few samples to leave and
        // raises the smoothed RTT for them; no loss, no skip.
        for (step, rtt) in [(1, 20), (2, 60), (3, 90), (4, 40), (5, 20)] {
            rate.sample(LinkSample { sent: 1700, ..at(now + MS * 250 * step, rtt) });
        }
        assert_eq!(rate.last_cut, None);
        assert!(rate.target() >= REMOTE_START_BPS);
    }

    #[test]
    fn jitter_without_a_standing_queue_does_not_cut() {
        let now = Instant::now();
        // A phone hotspot: 20 to 180 ms, single samples all over the place.
        let mut rate = Bitrate::new(now, MS * 60, 0, 20);
        let rtts = [60, 180, 45, 120, 70, 160, 40, 90, 150, 50, 110, 65];
        for (i, rtt) in rtts.iter().cycle().take(80).enumerate() {
            rate.sample(at(now + MS * 250 * (i as u32 + 1), *rtt));
        }
        assert_eq!(rate.last_cut, None);
        assert_eq!(rate.target(), 0, "rose to the backend default");
    }

    #[test]
    fn a_standing_queue_cuts_until_it_drains() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 40, 0, 20);
        let mut t = now;
        let mut step = |rate: &mut Bitrate, rtt: u64| {
            t += MS * 250;
            rate.sample(at(t, rtt));
            rate.target()
        };
        for _ in 0..8 {
            step(&mut rate, 40);
        }
        let before = rate.target();
        // The link fills: the RTT climbs and stays up.
        let mut rtt = 40;
        let mut cuts = 0;
        let mut last = before;
        for _ in 0..12 {
            rtt += 60;
            let now = step(&mut rate, rtt);
            cuts += u32::from(now < last);
            last = now;
        }
        assert!(cuts >= 3, "{cuts} cuts, at {last}");
        assert!(last < before / 2, "{before} to {last}");
        // It drains: no more cuts while the queue shrinks.
        for _ in 0..10 {
            rtt = rtt.saturating_sub(80).max(40);
            assert_eq!(step(&mut rate, rtt), last);
        }
    }

    #[test]
    fn a_queue_that_stops_draining_is_cut_again() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 40, 0, 20);
        let mut t = now;
        let mut step = |rate: &mut Bitrate, rtt: u64| {
            t += MS * 250;
            rate.sample(LinkSample { sent: 100, ..at(t, rtt) });
            rate.target()
        };
        for _ in 0..4 {
            step(&mut rate, 40);
        }
        // Up to 500 ms, then flat at 300: below 90% of the peak but no longer falling.
        for rtt in [200, 350, 500, 400, 300] {
            step(&mut rate, rtt);
        }
        let before = step(&mut rate, 300);
        let mut after = before;
        for _ in 0..4 {
            after = step(&mut rate, 300);
        }
        assert!(after < before, "stayed at {before}");
    }

    #[test]
    fn a_frame_the_parity_could_not_repair_cuts_the_rate() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS, 0, 20);
        rate.sample(LinkSample { unrepaired: 1, lost: 85, sent: 1700, ..at(now + MS * 500, 1) });
        assert_eq!(rate.target(), 14_000_000);
    }

    #[test]
    fn parity_follows_the_loss_and_the_encoder_leaves_room_for_it() {
        let now = Instant::now();
        let mut rate = Bitrate::new(now, MS * 80, 0, 20);
        assert_eq!(rate.video_fec(20, false), 20);
        assert_eq!(rate.video_fec(20, true), 30);
        assert_eq!(rate.video_fec(0, true), 0);
        for step in 1..=10 {
            rate.sample(LinkSample { lost: 15, sent: 100, ..at(now + MS * 500 * step, 80) });
        }
        assert!(rate.video_fec(20, false) >= 35, "{}", rate.video_fec(20, false));
        assert_eq!(rate.video_fec(20, true), MAX_FEC_PERCENT);
        assert_eq!(rate.encoder_target(40), (u64::from(rate.target()) * 100 / 140) as u32);
        assert_eq!(Bitrate::new(now, MS, 0, 20).encoder_target(20), 0);
    }
}
