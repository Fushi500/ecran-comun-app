//! Backend stub. The Android app only decodes and renders; the platform work (MediaCodec,
//! AudioTrack, touch) lives in Kotlin, so Rust has nothing to offer here yet.

use crate::Capabilities;

pub const NAME: &str = "android";

pub fn capabilities() -> Capabilities {
    Capabilities::default()
}
