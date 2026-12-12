//! Host role and platform media backend selection.

use std::path::Path;
use std::sync::Arc;

use ec_core::media::{InputSink, MediaBackend, NoopInputSink, SyntheticBackend};
use ec_core::proto::msg::DisplayInfo;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod pacing;
mod submit;

/// Everything a host needs from its OS: the displays it offers, the media backend that
/// captures and encodes them, and the sink that injects the input it receives.
pub struct HostBackend {
    pub displays: Vec<DisplayInfo>,
    pub media: Arc<dyn MediaBackend>,
    pub input: Arc<dyn InputSink>,
}

/// The backend for the OS this binary runs on, or the reason it cannot start (for example
/// a missing macOS privacy permission). Checking never shows a permission prompt.
///
/// `view_only` streams without injecting input (no Accessibility permission needed on macOS).
/// `state_dir` is where the host keeps its restore data: while a station listens, the host's
/// own speakers go silent and this directory records how to put them back.
pub fn backend_for_os(view_only: bool, state_dir: &Path) -> Result<HostBackend, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = state_dir;
        macos::backend(view_only)
    }
    #[cfg(target_os = "linux")]
    {
        linux::backend(ec_platform::linux::DEFAULT_OUTPUT, view_only, Some(state_dir))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (view_only, state_dir);
        Ok(synthetic_backend())
    }
}

/// Select an explicitly named Wayland output (Linux only).
#[cfg(target_os = "linux")]
pub fn backend_for_output(output: &str, view_only: bool, state_dir: &Path) -> Result<HostBackend, String> {
    linux::backend(output, view_only, Some(state_dir))
}

/// Synthetic frames and audio on one 1920x1080 display, no permission needed.
pub fn synthetic_backend() -> HostBackend {
    HostBackend {
        displays: vec![DisplayInfo {
            id: 0,
            name: "Synthetic display".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_virtual: false,
        }],
        media: Arc::new(SyntheticBackend::default()),
        input: Arc::new(NoopInputSink),
    }
}

/// A moving 2560x1440 test pattern encoded by the platform HEVC encoder, with
/// synthetic audio and no screen capture or input.
pub fn synthetic_hevc_backend() -> Result<HostBackend, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(macos::synthetic_hevc())
    }
    #[cfg(target_os = "linux")]
    {
        Ok(linux::synthetic_hevc())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("--synthetic-hevc is supported on macOS, Linux and Windows".into())
    }
}

/// The picture-quality pattern (`ec_quality`, `scripts/quality/run.sh`) through the platform
/// HEVC encoder, fed in the pixel format the platform's screen capture delivers, with
/// synthetic audio and no input.
pub fn quality_pattern_backend() -> Result<HostBackend, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(linux::quality_pattern())
    }
    #[cfg(target_os = "macos")]
    {
        Ok(macos::quality_pattern())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("--quality-pattern is supported on macOS and Linux".into())
    }
}

/// One-line host platform status.
pub fn status() -> String {
    format!("host role: platform backend {}", ec_platform::backend_name())
}
