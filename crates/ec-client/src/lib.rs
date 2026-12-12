//! Client roles for the native desktop viewer and additional displays.

pub mod audio_worker;
pub mod capture;
pub mod config;
pub mod control_api;
pub mod extender;
#[cfg(unix)]
pub mod host_control;
pub mod jitter;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod network;
pub mod own_host;
pub mod pacing;
pub mod peers;
pub mod pointer;
pub mod quick_menu;
pub mod settings;
pub mod setups;
pub mod station;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod station_control;
#[cfg(unix)]
pub mod unix_socket;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn run_station() -> Result<(), Box<dyn std::error::Error>> {
    Err("the station runs on Linux and macOS only".into())
}
