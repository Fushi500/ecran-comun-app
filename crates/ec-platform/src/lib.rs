//! Per-OS backends. Each OS module compiles only on its target. macOS, Linux and Windows
//! provide host backends; Windows also provides station media and input.
//!
//! The platform-independent pieces the backends share live at the top level so that
//! every OS builds and tests them: [`annexb`], [`audio_pipeline`], [`audio_stats`], [`cursor_map`], [`cursor_math`], [`inject`], [`keymap`], [`opus`], [`slot`] and [`timebase`].

pub mod annexb;
pub mod audio_pipeline;
pub mod audio_stats;
pub mod cursor_map;
pub mod cursor_math;
pub mod desktop;
pub mod device_info;
pub mod held;
pub mod inject;
pub mod keymap;
pub mod opus;
pub mod slot;
pub mod timebase;

pub mod opus_dec;

#[cfg(target_os = "android")]
pub mod android;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "android")]
pub use android as current;
#[cfg(target_os = "linux")]
pub use linux as current;
#[cfg(target_os = "macos")]
pub use macos as current;

/// What the current OS backend can do today.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub capture: bool,
    pub encode: bool,
    pub decode: bool,
    pub input_injection: bool,
    pub virtual_display: bool,
}

/// Short name of the OS backend compiled into this binary.
pub fn backend_name() -> &'static str {
    current::NAME
}

/// Capabilities of the OS backend compiled into this binary.
pub fn capabilities() -> Capabilities {
    current::capabilities()
}

/// Lowers this process's CPU priority so a host never competes with builds, servers or
/// other agents on the same machine: nice 10 on Linux (call it before starting threads,
/// they inherit it), `BELOW_NORMAL_PRIORITY_CLASS` on Windows. macOS keeps its priority.
pub fn lower_host_priority() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let current = rustix::process::getpriority_process(None).map_err(|e| e.to_string())?;
        rustix::process::setpriority_process(None, current.max(HOST_NICE)).map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// The nice value of a Linux host (0 is normal, 19 the lowest).
#[cfg(target_os = "linux")]
pub const HOST_NICE: i32 = 10;

#[cfg(test)]
mod tests {
    #[test]
    fn backend_has_a_name_and_capabilities_match_the_os() {
        assert!(!super::backend_name().is_empty());
        let caps = super::capabilities();
        if cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(caps.capture && caps.encode && caps.input_injection);
            assert!(!caps.decode);
            // The Mac's extender screen needs the private CGVirtualDisplay classes; Linux makes a
            // Hyprland headless output.
            assert!(cfg!(target_os = "macos") || caps.virtual_display);
        } else {
            assert_eq!(caps, super::Capabilities::default());
        }
    }
}
