//! `device.toml` in the state dir: which roles start at login and where updates come from.
//! The autostart installers write it; `autostart-run` and `update` read it.
//!
//! ```toml
//! [autostart]
//! host = ["--output", "HDMI-A-2"]   # host arguments; absent or false = no host
//! station = true                     # absent or false = no station
//! [update]
//! url = "https://<release machine>/"  # absent = no updates
//! ```

use std::io;
use std::path::Path;

use serde::Deserialize;

use crate::Result;

#[derive(Debug, Default, Deserialize)]
pub struct DeviceConfig {
    #[serde(default)]
    pub autostart: Autostart,
    #[serde(default)]
    pub update: Update,
}

#[derive(Debug, Default, Deserialize)]
pub struct Autostart {
    #[serde(default)]
    host: Option<HostEntry>,
    #[serde(default)]
    pub station: bool,
}

/// `host = ["--output", "HDMI-A-2"]`, or `host = true` for no arguments.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HostEntry {
    On(bool),
    Args(Vec<String>),
}

#[derive(Debug, Default, Deserialize)]
pub struct Update {
    pub url: Option<String>,
}

impl DeviceConfig {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        // Windows editors may start the file with a byte order mark.
        toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
    }

    /// The file in `dir`; a missing file turns every role and updates off.
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("device.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()).into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display()).into()),
        }
    }

    /// The host's arguments when the host starts at login.
    pub fn host_args(&self) -> Option<Vec<String>> {
        match &self.autostart.host {
            None | Some(HostEntry::On(false)) => None,
            Some(HostEntry::On(true)) => Some(Vec::new()),
            Some(HostEntry::Args(args)) => Some(args.clone()),
        }
    }

    /// The release URL; `None` (no updates) when absent or blank.
    pub fn update_url(&self) -> Option<&str> {
        self.update.url.as_deref().map(str::trim).filter(|url| !url.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_arguments_station_and_update_url_are_read() {
        let config = DeviceConfig::parse(
            "[autostart]\nhost = [\"--output\", \"HDMI-A-2\"]\nstation = true\n\n[update]\nurl = \"https://x/\"\n",
        )
        .unwrap();
        assert_eq!(config.host_args(), Some(vec!["--output".to_owned(), "HDMI-A-2".to_owned()]));
        assert!(config.autostart.station);
        assert_eq!(config.update_url(), Some("https://x/"));
    }

    #[test]
    fn absent_or_false_turns_a_role_off() {
        let empty = DeviceConfig::parse("").unwrap();
        assert_eq!(empty.host_args(), None);
        assert!(!empty.autostart.station);
        assert_eq!(empty.update_url(), None);
        let off = DeviceConfig::parse("[autostart]\nhost = false\nstation = false\n").unwrap();
        assert_eq!(off.host_args(), None);
        assert!(!off.autostart.station);
        assert_eq!(DeviceConfig::parse("[update]\nurl = \" \"\n").unwrap().update_url(), None);
    }

    #[test]
    fn host_true_means_no_arguments() {
        let config = DeviceConfig::parse("[autostart]\nhost = true\n").unwrap();
        assert_eq!(config.host_args(), Some(vec![]));
    }

    #[test]
    fn a_byte_order_mark_and_unknown_keys_are_accepted() {
        let config = DeviceConfig::parse(
            "\u{feff}[autostart]\nstation = true\nlater = 1\n[other]\nx = 2\n[update]\nurl = \"https://x/\"\n",
        )
        .unwrap();
        assert!(config.autostart.station);
        assert_eq!(config.update_url(), Some("https://x/"));
    }

    #[test]
    fn a_wrong_type_is_an_error() {
        assert!(DeviceConfig::parse("[autostart]\nhost = \"--output HDMI-A-2\"\n").is_err());
        assert!(DeviceConfig::parse("[autostart]\nstation = \"yes\"\n").is_err());
    }

    #[test]
    fn a_missing_file_turns_everything_off() {
        let dir = tempfile::tempdir().unwrap();
        let config = DeviceConfig::load(dir.path()).unwrap();
        assert_eq!(config.host_args(), None);
        assert!(!config.autostart.station);
        assert_eq!(config.update_url(), None);
    }
}
