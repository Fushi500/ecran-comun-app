//! The release manifest and its Ed25519 signature: the shared code lives in
//! [`ec_core::release`] (the Android app uses it too); this module adds the desktop
//! platform key.

pub use ec_core::release::*;

/// This device's key in `platforms`: `linux-x86_64`, `macos-aarch64`.
pub fn platform_key() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}
