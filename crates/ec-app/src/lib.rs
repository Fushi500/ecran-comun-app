//! The setups menu app (`docs/setups.md` sections 0 and 6): command line parsing and the
//! forwarding of the page's requests to the running station's local control endpoint. The
//! Tauri windows live in the binary (`main.rs`, `app.rs`).

pub mod args;
pub mod control;
pub mod host;

/// A binary next to this one when it is there, else the bare name (found on `PATH`).
pub fn sibling_binary(name: &str) -> std::path::PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&file)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from(file))
}
