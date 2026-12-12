//! macOS backend: ScreenCaptureKit capture, VideoToolbox HEVC encode, Core Audio process
//! tap, CGEvent input. Everything here is `unsafe` FFI into Apple frameworks through
//! the `objc2-*` crates, with a `SAFETY:` comment on every block.

#![allow(unsafe_code)]

use crate::Capabilities;

pub mod audio;
pub mod capture;
pub mod cursor;
pub mod display;
pub mod encode;
pub mod input;
pub mod permissions;
pub mod synthetic;
pub mod virtual_display;

pub const NAME: &str = "macos";

/// Runs this whole process as a background process (`PRIO_DARWIN_BG`: lowest CPU and I/O
/// priority) or back at normal priority. Returns the `setpriority` status (0 = done).
pub fn set_process_background(background: bool) -> i32 {
    const PRIO_DARWIN_PROCESS: i32 = 4;
    const PRIO_DARWIN_BG: i32 = 0x1000;
    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }
    // SAFETY: plain libc call on this process (who = 0); prio 0 restores the normal priority.
    unsafe { setpriority(PRIO_DARWIN_PROCESS, 0, if background { PRIO_DARWIN_BG } else { 0 }) }
}

/// What this backend implements. `virtual_display` depends on the private CoreGraphics
/// classes being there.
pub fn capabilities() -> Capabilities {
    Capabilities {
        capture: true,
        encode: true,
        decode: false,
        input_injection: true,
        virtual_display: virtual_display::available(),
    }
}
