//! Station-side audio delay numbers: the decoded queue, the endpoint padding and the
//! engine period. Pure bookkeeping, so every OS builds and tests it.

use std::time::{Duration, Instant};

/// How often the summary line is due while audio plays.
pub const SUMMARY_INTERVAL: Duration = Duration::from_secs(10);
/// Depth samples kept per interval. Later ones are dropped.
const SAMPLE_LIMIT: usize = 16_384;

/// Frames (samples per channel) to milliseconds.
pub fn frames_to_ms(frames: u64, rate: u32) -> f64 {
    frames as f64 * 1000.0 / f64::from(rate)
}

/// Median (mean of the two middle values when even) and nearest-rank p95. `(0, 0)` when empty.
pub fn median_p95(samples: &mut [u32]) -> (u32, u32) {
    samples.sort_unstable();
    let n = samples.len();
    if n == 0 {
        return (0, 0);
    }
    let lower = samples[(n - 1) / 2];
    let median = lower + (samples[n / 2] - lower) / 2;
    (median, samples[(n * 95).div_ceil(100) - 1])
}

#[derive(Debug)]
pub struct AudioStats {
    rate: u32,
    /// Engine period in frames, constant for the stream.
    period: u32,
    queue: Vec<u32>,
    padding: Vec<u32>,
    underruns: u32,
    dropped: u64,
    concealed: u32,
    last: Instant,
}

impl AudioStats {
    pub fn new(rate: u32, period: u32) -> Self {
        Self {
            rate,
            period,
            queue: Vec::new(),
            padding: Vec::new(),
            underruns: 0,
            dropped: 0,
            concealed: 0,
            last: Instant::now(),
        }
    }

    pub fn period(&self) -> u32 {
        self.period
    }

    /// One look at both buffers, in frames.
    pub fn sample(&mut self, queued: u32, padding: u32) {
        if self.queue.len() < SAMPLE_LIMIT {
            self.queue.push(queued);
            self.padding.push(padding);
        }
    }

    pub fn underrun(&mut self) {
        self.underruns += 1;
    }

    pub fn dropped(&mut self, frames: usize) {
        self.dropped += frames as u64;
    }

    pub fn concealed(&mut self) {
        self.concealed += 1;
    }

    /// Restart the interval, for example when playback resumes after a mute.
    pub fn restart(&mut self) {
        *self = Self::new(self.rate, self.period);
    }

    /// The summary line once per interval, then the counters start again.
    pub fn take_summary(&mut self, now: Instant) -> Option<String> {
        if now.duration_since(self.last) < SUMMARY_INTERVAL {
            return None;
        }
        let ms = |frames: u32| frames_to_ms(u64::from(frames), self.rate);
        let (queue_median, queue_p95) = median_p95(&mut self.queue);
        let (padding_median, padding_p95) = median_p95(&mut self.padding);
        let period = ms(self.period);
        let estimate = ms(queue_median) + ms(padding_median) + period;
        let line = format!(
            "Audio delay (ms): station estimate {estimate:.1} = queue median + endpoint padding median + engine period; queue median/p95 {:.1}/{:.1}, padding median/p95 {:.1}/{:.1}, engine period {period:.1}, underruns {}, dropped samples {} ({:.1} ms), concealed packets {}",
            ms(queue_median),
            ms(queue_p95),
            ms(padding_median),
            ms(padding_p95),
            self.underruns,
            self.dropped,
            frames_to_ms(self.dropped, self.rate),
            self.concealed,
        );
        let (rate, period) = (self.rate, self.period);
        *self = Self::new(rate, period);
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_nearest_rank_p95() {
        let mut samples = [100, 18, 1, 12, 9, 3, 19, 7, 14, 4, 11, 10, 6, 2, 5, 17, 8, 13, 16, 15];
        assert_eq!(median_p95(&mut samples), (10, 19));
        assert_eq!(median_p95(&mut []), (0, 0));
    }

    #[test]
    fn frames_convert_to_milliseconds() {
        assert_eq!(frames_to_ms(480, 48_000), 10.0);
        assert_eq!(frames_to_ms(144, 48_000), 3.0);
    }

    #[test]
    fn summary_is_due_after_the_interval_and_resets() {
        let mut stats = AudioStats::new(48_000, 480);
        stats.sample(480, 480);
        stats.underrun();
        stats.dropped(48);
        let start = stats.last;
        assert!(stats.take_summary(start + Duration::from_secs(9)).is_none());
        let line = stats.take_summary(start + SUMMARY_INTERVAL).unwrap();
        assert!(line.contains("station estimate 30.0"), "{line}");
        assert!(line.contains("underruns 1"), "{line}");
        assert!(line.contains("dropped samples 48 (1.0 ms)"), "{line}");
        assert!(stats.queue.is_empty());
    }
}
