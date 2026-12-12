//! Local Unix sockets only the current user can reach: the directory is the user's own with
//! mode `0700`, the socket `0600`, and a symlink or another user's entry is refused. Used
//! by the station's control socket and the host's `host-control.sock`.

use std::io::{BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::control_api;

#[allow(unsafe_code)]
pub fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { geteuid() }
}

fn check_own_dir(dir: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{}: not a directory", dir.display()));
    }
    if meta.uid() != current_euid() {
        return Err(format!("{}: owned by another user (uid {})", dir.display(), meta.uid()));
    }
    Ok(())
}

/// Ensures `dir` exists as a real directory owned by the current effective user with mode `0700`.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => check_own_dir(dir)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            check_own_dir(dir)?;
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// A socket path that is free or holds this user's own socket (not a symlink or directory).
pub fn check_owned_entry(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(format!("{}: refusing to use non-socket path", path.display()));
            }
            if meta.uid() != current_euid() {
                return Err(format!("{}: owned by another user (uid {})", path.display(), meta.uid()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Sends one JSON line to the socket at `path` (checked: this user's directory and socket)
/// and returns the trimmed answer line. `missing` names what is not running when the socket
/// is not there.
pub fn send_line(path: &Path, line: &str, missing: &str, read_timeout: Duration) -> Result<String, String> {
    let outgoing = control_api::validate_outgoing_line(line)?;
    if let Some(dir) = path.parent() {
        // No directory yet: nothing has run there since boot.
        if let Err(e) = std::fs::symlink_metadata(dir)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            return Err(format!("{missing} ({}: {e})", dir.display()));
        }
        check_own_dir(dir)?;
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{missing} ({}: {e})", path.display()))?;
    if meta.file_type().is_symlink() || meta.is_dir() {
        return Err(format!("{}: refusing to connect to non-socket path", path.display()));
    }
    if meta.uid() != current_euid() {
        return Err(format!("{}: owned by another user (uid {})", path.display(), meta.uid()));
    }
    let mut stream = UnixStream::connect(path).map_err(|e| format!("{missing} ({}: {e})", path.display()))?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(read_timeout)).map_err(|e| e.to_string())?;
    stream.write_all(outgoing.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let reply = control_api::read_line_bounded(&mut reader)?
        .ok_or_else(|| "the other side closed the connection without an answer".to_owned())?;
    Ok(reply.trim_end_matches(['\r', '\n']).to_owned())
}
