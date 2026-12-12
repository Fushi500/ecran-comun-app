//! Where the program is installed on a device, and which installed build a role started by
//! `autostart-run` watches.
//!
//! The install layout (one per device, user-level), written by the updater
//! ([`crate::update::install`]):
//! - Linux: `~/.local/share/ecran-comun/versions/<N>/` and `.../current -> versions/<N>`.
//! - macOS: the bundle at `~/ecran-comun/Ecran comun.app`, whose `CFBundleVersion` is the
//!   build number (`build-bundle.sh` writes it when `EC_BUILD` is set).
//!
//! A binary that does not run from that layout (a manual install, a checkout build) has no
//! installed build to follow, and nothing restarts. On Linux the binary must run from
//! `versions/<N>/` itself: a flat install directly in the root would otherwise restart into
//! the same binary every minute.

use std::path::{Path, PathBuf};

use crate::update::install::Install;

/// The exit code of a role that stops so its supervisor starts the newly installed build.
pub const UPDATE_EXIT: u8 = 75;

/// This OS's install folder: `$XDG_DATA_HOME/ecran-comun` (or `~/.local/share/ecran-comun`)
/// on Linux, `~/ecran-comun` (the folder of the app bundle) on macOS.
/// `ECRAN_COMUN_INSTALL_DIR` replaces it.
pub fn root() -> Option<PathBuf> {
    use std::env;
    if let Some(dir) = env::var_os("ECRAN_COMUN_INSTALL_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir)).filter(|dir| dir.is_absolute());
    }
    let dir = if cfg!(target_os = "macos") {
        PathBuf::from(env::var_os("HOME")?).join("ecran-comun")
    } else {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))?
            .join("ecran-comun")
    };
    dir.is_absolute().then_some(dir)
}

/// The install this process runs from, with this binary's build: what `autostart-run`
/// watches. `None` for a developer build, or when this binary does not run from the install
/// (see [`Install::runs_here`]). Decided once, at the start: a rollback may delete the
/// folder this process runs from, and it must still notice the change of `current`.
pub fn this_install() -> Option<(Install, u32)> {
    let running = ec_core::build::number()?;
    let install = Install::at(std::path::absolute(root()?).ok()?);
    install.runs_here().then_some((install, running))
}

/// True when `exe` lies directly in `<root>/versions/<N>/`. Both paths are canonical.
pub(crate) fn in_versions_dir(exe: &Path, root: &Path) -> bool {
    let Some(build) = exe.parent() else { return false };
    let is_number = build.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.parse::<u32>().is_ok());
    is_number && build.parent() == Some(root.join("versions").as_path())
}

/// The number in `<key>CFBundleVersion</key><string>N</string>` of an XML `Info.plist`. `1`,
/// the value of the template in `scripts/macos/Info.plist` (a developer build), is no build
/// number.
pub(crate) fn bundle_version(plist: &str) -> Option<u32> {
    let (_, after) = plist.split_once("<key>CFBundleVersion</key>")?;
    let value = after.trim_start().strip_prefix("<string>")?;
    let (number, _) = value.split_once("</string>")?;
    number.trim().parse().ok().filter(|&build| build > 1)
}

/// The build to restart into: the installed one, when it differs from the running one.
/// A developer build (no number) or a device without the install layout never restarts.
pub fn restart_into(running: Option<u32>, installed: Option<u32>) -> Option<u32> {
    match (running, installed) {
        (Some(running), Some(installed)) if running != installed => Some(installed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_only_when_both_builds_are_known_and_differ() {
        assert_eq!(restart_into(Some(410), Some(412)), Some(412));
        // A rollback is a change too.
        assert_eq!(restart_into(Some(412), Some(410)), Some(410));
        assert_eq!(restart_into(Some(412), Some(412)), None);
        assert_eq!(restart_into(None, Some(412)), None);
        assert_eq!(restart_into(Some(412), None), None);
    }

    #[test]
    fn only_a_binary_in_a_numbered_version_folder_checks_for_updates() {
        let root = Path::new("/data/ecran-comun");
        assert!(in_versions_dir(&root.join("versions/412/ecran-comun"), root));
        // A flat install in the root: `current` points elsewhere, a restart would loop.
        assert!(!in_versions_dir(&root.join("ecran-comun"), root));
        assert!(!in_versions_dir(&root.join("versions/dev/ecran-comun"), root));
        assert!(!in_versions_dir(&root.join("other/412/ecran-comun"), root));
        assert!(!in_versions_dir(&root.join("versions/412/bin/ecran-comun"), root));
        assert!(!in_versions_dir(Path::new("/elsewhere/versions/412/ecran-comun"), root));
    }

    #[test]
    fn the_bundle_version_is_read_from_the_plist() {
        let plist = "<dict>\n\t<key>CFBundleShortVersionString</key>\n\t<string>0.1.0</string>\n\
                     \t<key>CFBundleVersion</key>\n\t<string>412</string>\n</dict>";
        assert_eq!(bundle_version(plist), Some(412));
        assert_eq!(bundle_version("<key>CFBundleVersion</key><string>1.2</string>"), None);
        assert_eq!(bundle_version("<key>CFBundleName</key><string>412</string>"), None);
        // The template's version: a developer build.
        assert_eq!(bundle_version("<key>CFBundleVersion</key><string>1</string>"), None);
    }
}
