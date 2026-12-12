//! Linux host for Wayland sessions with the wlroots capture and input protocols.

use crate::Capabilities;
pub use ec_linux_media::vaapi_device;

pub mod audio;
pub mod capture;
pub mod encode;
pub mod input;
mod keymap;
pub mod outputs;
pub mod priority;
pub mod route;
mod wayland;

pub const NAME: &str = "linux-hyprland";
pub const DEFAULT_OUTPUT: &str = "HDMI-A-2";

pub fn capabilities() -> Capabilities {
    // Virtual displays: a Hyprland headless output per extender (see `outputs`).
    Capabilities {
        capture: true,
        encode: true,
        input_injection: true,
        virtual_display: true,
        ..Capabilities::default()
    }
}
