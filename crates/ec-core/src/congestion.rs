//! QUIC congestion control that does not take random loss for congestion.
//!
//! Wi-Fi, a phone hotspot or a long internet path lose a packet now and then whatever the
//! load. quinn's Cubic cuts its window by 30% for each such loss, so at 0.5% loss a 40 Mbit/s
//! link carries about 10, the video queues up in front of quinn, frames are skipped and every
//! skip costs a keyframe. Real congestion is handled above quinn anyway: the host's video
//! rate follows queueing delay, skipped frames and frames the parity could not repair
//! (`host::bitrate`), and transfers pace themselves (`transfer`). So this wraps Cubic and
//! hands it only loss above `LOSS_TOLERANCE_PERCENT` of what was sent lately (a queue that
//! overflows drops far more than that), persistent congestion, and ECN marks.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig};
use quinn_proto::RttEstimator;

/// Loss up to this share of the bytes sent lately is taken as random. The video parity is
/// 20%: a link losing more than half of that also loses frames, and the host cuts its rate.
const LOSS_TOLERANCE_PERCENT: u64 = 10;
/// The byte counts halve this often, so "lately" is the last second or two.
const HALF_LIFE: Duration = Duration::from_millis(500);

/// Initial congestion window (64 KiB, ~54 datagrams — 4.4x Quinn's 14,720-byte Cubic default).
/// Cuts cold/idle-restarted switch keyframe slow-start by 2-3 RTTs while staying safely inside
/// default 212 KB Linux/router UDP socket buffers (`sk_buff` overhead ~2x) so bursty 30 Mbit/s
/// keyframes never overflow receiver queues on frame 1.
pub(crate) const INITIAL_WINDOW_BYTES: u64 = 64 * 1024;

/// Builds [`LossTolerant`] controllers around Cubic.
pub struct LossTolerantConfig {
    cubic: CubicConfig,
}

impl Default for LossTolerantConfig {
    fn default() -> Self {
        let mut cubic = CubicConfig::default();
        cubic.initial_window(INITIAL_WINDOW_BYTES);
        Self { cubic }
    }
}

impl ControllerFactory for LossTolerantConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        let inner = Arc::new(self.cubic.clone()).build(now, current_mtu);
        Box::new(LossTolerant { inner, losses: LossRate::new(now) })
    }
}

/// Bytes sent and lost lately, each halved every `HALF_LIFE`.
#[derive(Clone)]
struct LossRate {
    sent: u64,
    lost: u64,
    halve_at: Instant,
}

impl LossRate {
    fn new(now: Instant) -> Self {
        Self { sent: 0, lost: 0, halve_at: now + HALF_LIFE }
    }

    fn age(&mut self, now: Instant) {
        if now < self.halve_at {
            return;
        }
        let halvings = (now.saturating_duration_since(self.halve_at).as_nanos() / HALF_LIFE.as_nanos() + 1)
            .min(64) as u32;
        self.sent = self.sent.checked_shr(halvings).unwrap_or(0);
        self.lost = self.lost.checked_shr(halvings).unwrap_or(0);
        self.halve_at = now + HALF_LIFE;
    }

    fn sent(&mut self, now: Instant, bytes: u64) {
        self.age(now);
        self.sent = self.sent.saturating_add(bytes);
    }

    /// Records a loss; true when loss is now above the tolerance.
    fn lost(&mut self, now: Instant, bytes: u64) -> bool {
        self.age(now);
        self.lost = self.lost.saturating_add(bytes);
        u128::from(self.lost) * 100 > u128::from(self.sent) * u128::from(LOSS_TOLERANCE_PERCENT)
    }
}

/// Cubic that hears only about loss beyond the random kind.
struct LossTolerant {
    inner: Box<dyn Controller>,
    losses: LossRate,
}

impl Controller for LossTolerant {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.losses.sent(now, bytes);
        self.inner.on_sent(now, bytes, last_packet_number);
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.inner.on_ack(now, sent, bytes, app_limited, rtt);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.inner.on_end_acks(now, in_flight, app_limited, largest_packet_num_acked);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        // `lost_bytes` is 0 for an ECN mark: a router saying it is congested.
        let congested = self.losses.lost(now, lost_bytes);
        if congested || is_persistent_congestion || lost_bytes == 0 {
            self.inner.on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.inner.on_mtu_update(new_mtu);
    }

    fn window(&self) -> u64 {
        self.inner.window()
    }

    fn metrics(&self) -> ControllerMetrics {
        self.inner.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self { inner: self.inner.clone_box(), losses: self.losses.clone() })
    }

    fn initial_window(&self) -> u64 {
        self.inner.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(now: Instant) -> Box<dyn Controller> {
        Arc::new(LossTolerantConfig::default()).build(now, 1200)
    }

    #[test]
    fn initial_window_fits_a_switch_keyframe_burst() {
        let cc = controller(Instant::now());
        assert_eq!(cc.initial_window(), INITIAL_WINDOW_BYTES);
        assert!(cc.window() >= INITIAL_WINDOW_BYTES);
    }

    #[test]
    fn random_loss_keeps_the_window() {
        let now = Instant::now();
        let mut cc = controller(now);
        let window = cc.window();
        // 2% of 100 packets lost over a second, one at a time.
        for i in 0..100u64 {
            let at = now + Duration::from_millis(10 * i);
            cc.on_sent(at, 1200, i);
            if i % 50 == 49 {
                cc.on_congestion_event(at, at, false, 1200);
            }
        }
        assert_eq!(cc.window(), window);
    }

    #[test]
    fn heavy_loss_ecn_and_persistent_congestion_cut() {
        let now = Instant::now();
        // A queue overflowing: a fifth of the packets go.
        let mut cc = controller(now);
        let window = cc.window();
        for i in 0..20u64 {
            cc.on_sent(now, 1200, i);
        }
        cc.on_congestion_event(now, now, false, 4 * 1200);
        assert!(cc.window() < window);
        // ECN, and persistent congestion, whatever the loss rate.
        let mut cc = controller(now);
        cc.on_sent(now, 100 * 1200, 0);
        cc.on_congestion_event(now, now, false, 0);
        assert!(cc.window() < window);
        let mut cc = controller(now);
        cc.on_sent(now, 100 * 1200, 0);
        cc.on_congestion_event(now, now, true, 1200);
        assert!(cc.window() < window);
    }

    #[test]
    fn old_traffic_ages_out() {
        let now = Instant::now();
        let mut rate = LossRate::new(now);
        rate.sent(now, 1_000_000);
        // Ten seconds later the megabyte sent then no longer hides a loss.
        let later = now + Duration::from_secs(10);
        rate.sent(later, 1200 * 10);
        assert!(rate.lost(later, 1200 * 2));
        // One loss among plenty sent lately is random.
        let mut rate = LossRate::new(now);
        rate.sent(now, 1200 * 100);
        assert!(!rate.lost(now + Duration::from_millis(100), 1200));
    }
}
