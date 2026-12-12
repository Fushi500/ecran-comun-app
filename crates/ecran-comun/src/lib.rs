//! Headless test client shared by the CLI and loopback tests, the install layout,
//! `device.toml`, and the updater.

pub mod device;
pub mod install;
pub mod test_client;
pub mod update;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
