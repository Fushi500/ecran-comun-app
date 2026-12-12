//! Monotonic microsecond clock used for timestamps in messages.
//!
//! Timestamps are only comparable inside one process (the loopback tests use
//! this to measure one-way latency). Across machines, latency comes from
//! Ping/Pong round trips until clock-offset estimation lands with piece 3.

use std::sync::OnceLock;
use std::time::Instant;

static EPOCH: OnceLock<Instant> = OnceLock::new();

/// Microseconds since this process first asked for the time.
pub fn now_us() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Microseconds elapsed since `ts_us` (0 if `ts_us` is in the future).
pub fn since_us(ts_us: u64) -> u64 {
    now_us().saturating_sub(ts_us)
}
