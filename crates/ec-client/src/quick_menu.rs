//! Opening the setups quick menu (`docs/setups.md` section 0) from a station's video window:
//! the window catches the chord before forwarding keys to the host and starts
//! `ecran-comun-app --quick`, which opens or focuses the menu app's quick window.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::Hotkey;

/// The chord that opens the quick menu on every desktop.
pub const CHORD: &str = "Ctrl+Alt+0";

/// The menu app's binary name, without the platform's executable suffix.
pub const APP_BINARY: &str = "ecran-comun-app";

/// [`CHORD`] as a hotkey.
pub fn hotkey() -> Hotkey {
    CHORD.parse().expect("the quick menu chord parses")
}

/// The menu app's binary: next to this executable when it is there, else found on `PATH`.
pub fn app_path() -> PathBuf {
    let name = format!("{APP_BINARY}{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&name)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

static MISSING_LOGGED: AtomicBool = AtomicBool::new(false);

/// Starts `ecran-comun-app --quick` detached. When the app cannot be started the reason is
/// logged once per process; nothing else happens.
pub fn open() {
    let path = app_path();
    let mut command = Command::new(&path);
    command.arg("--quick").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    match command.spawn() {
        // The app forwards `--quick` to a running instance and exits, or stays as the menu;
        // a thread reaps it so it never lingers as a zombie of the station.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            if !MISSING_LOGGED.swap(true, Ordering::Relaxed) {
                eprintln!("Quick menu: could not start {}: {e}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::proto::input::modifier;

    #[test]
    fn the_chord_is_ctrl_alt_zero() {
        assert_eq!(hotkey(), Hotkey { modifiers: modifier::CTRL | modifier::ALT, vk: 0x30 });
    }

    #[test]
    fn the_app_path_names_the_menu_binary() {
        let path = app_path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(file.starts_with(APP_BINARY), "{file}");
    }
}
