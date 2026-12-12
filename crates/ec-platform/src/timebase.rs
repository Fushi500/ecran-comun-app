//! Clock arithmetic for media timestamps.

/// Converts `value` ticks of a `1/timescale` second clock to microseconds. `0` for a
/// non-positive timescale. Done in 128 bits: ScreenCaptureKit stamps frames with the host
/// clock in nanoseconds since boot, and `value * 1_000_000` passes `i64::MAX` after about
/// 2.6 hours of uptime.
pub fn ticks_to_us(value: i64, timescale: i32) -> i64 {
    if timescale <= 0 {
        return 0;
    }
    let us = i128::from(value) * 1_000_000 / i128::from(timescale);
    us.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod tests {
    use super::ticks_to_us;

    #[test]
    fn nanosecond_clock_does_not_overflow_after_days_of_uptime() {
        // 1e14 ns is 27.7 hours, and 1e14 * 1e6 does not fit in an i64.
        assert_eq!(ticks_to_us(100_000_000_000_000, 1_000_000_000), 100_000_000_000);
        // 30 days of uptime
        let thirty_days_ns = 30 * 24 * 3600 * 1_000_000_000i64;
        assert_eq!(ticks_to_us(thirty_days_ns, 1_000_000_000), thirty_days_ns / 1000);
    }

    #[test]
    fn other_timescales_and_edges() {
        assert_eq!(ticks_to_us(1, 60), 16_666);
        assert_eq!(ticks_to_us(90_000, 90_000), 1_000_000);
        assert_eq!(ticks_to_us(5, 0), 0);
        assert_eq!(ticks_to_us(5, -1), 0);
        assert_eq!(ticks_to_us(-1_000_000_000, 1_000_000_000), -1_000_000);
        assert_eq!(ticks_to_us(i64::MAX, 1), i64::MAX, "clamped, not wrapped");
    }
}
