//! The builds of the devices this one talked to, remembered in `peers-builds.json` in the
//! state dir, and the notice when a peer runs a different build.
//!
//! Each `Hello` received adds or updates one entry: the peer's name, its fingerprint (the
//! key), its `Hello.software` and when it was seen. The notice is shown once per change:
//! when a peer first shows up with another build than this device's, or when either side's
//! build changed since the last notice. Builds are compared only when both sides have a
//! number; a developer build or an older version that sends no build is never reported.
//!
//! The same file lock and the same once-per-change rule cover the notice that this device is
//! behind the newest release ([`record_behind`], from the updater's status).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ec_core::build::{self, build_of};
use ec_core::proto::{Fingerprint, fingerprint_hex};
use serde::{Deserialize, Serialize};

const FILE: &str = "peers-builds.json";
const LOCK: &str = "peers-builds.lock";
/// The last "this device is behind" pair that was shown: `<device build> <newest build>`.
const BEHIND: &str = "behind-notice";

/// One peer, keyed by its fingerprint in the file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerBuild {
    pub name: String,
    /// The peer's `Hello.software`.
    pub software: String,
    /// This device's `Hello.software` when the entry was last written.
    pub mine: String,
    /// Unix time in seconds.
    pub last_seen: u64,
}

/// The notice for a peer that runs another build than this device, or `None` when there is
/// nothing new to say: the same pair of builds was already seen, or a build is unknown.
fn notice(previous: Option<&PeerBuild>, name: &str, peer: &str, mine: &str) -> Option<String> {
    let (theirs, ours) = (build_of(peer)?, build_of(mine)?);
    if theirs == ours {
        return None;
    }
    if previous.is_some_and(|p| p.software == peer && p.mine == mine) {
        return None;
    }
    Some(format!("{name} runs build {theirs}; this device runs build {ours}."))
}

/// Records a peer's build and returns the notice to show, if any.
pub fn record(
    dir: &Path,
    name: &str,
    fingerprint: &Fingerprint,
    software: &str,
) -> io::Result<Option<String>> {
    record_as(dir, name, fingerprint, software, build::SOFTWARE)
}

fn record_as(
    dir: &Path,
    name: &str,
    fingerprint: &Fingerprint,
    software: &str,
    mine: &str,
) -> io::Result<Option<String>> {
    // The host and the station of one machine share the state dir: the lock covers the whole
    // read, change and replace, so one's entry is never lost to the other's write.
    let lock = open_lock(dir)?;
    lock.lock()?;
    let path = dir.join(FILE);
    let mut peers = read(&path);
    let key = fingerprint_hex(fingerprint);
    let text = notice(peers.get(&key), name, software, mine);
    let last_seen = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    peers.insert(
        key,
        PeerBuild { name: name.to_owned(), software: software.to_owned(), mine: mine.to_owned(), last_seen },
    );
    // Written whole to a temp file that is closed before it replaces the file (Windows cannot
    // rename an open file).
    let mut staging = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut staging, &peers)?;
    writeln!(staging)?;
    staging.as_file().sync_all()?;
    staging.persist(&path).map_err(|e| e.error)?;
    drop(lock);
    Ok(text)
}

fn open_lock(dir: &Path) -> io::Result<fs::File> {
    fs::create_dir_all(dir)?;
    OpenOptions::new().write(true).create(true).truncate(false).open(dir.join(LOCK))
}

/// The peers in the file; an unreadable or damaged file counts as empty (it is rewritten).
pub fn read(path: &Path) -> BTreeMap<String, PeerBuild> {
    fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// The peers recorded in the state dir `dir`, keyed by fingerprint (hex), read under the
/// lock the writers take. A state dir that does not exist has none.
pub fn load(dir: &Path) -> io::Result<BTreeMap<String, PeerBuild>> {
    if !dir.is_dir() {
        return Ok(BTreeMap::new());
    }
    let lock = open_lock(dir)?;
    lock.lock_shared()?;
    Ok(read(&dir.join(FILE)))
}

/// Records that this device runs build `device` while the newest release is `newest`, and
/// returns the notice to show the first time that pair is seen. A device that is not behind
/// has nothing to say.
pub fn record_behind(dir: &Path, device: u32, newest: u32) -> io::Result<Option<String>> {
    if newest <= device {
        return Ok(None);
    }
    let lock = open_lock(dir)?;
    lock.lock()?;
    let path = dir.join(BEHIND);
    let pair = format!("{device} {newest}");
    if fs::read_to_string(&path).is_ok_and(|seen| seen.trim() == pair) {
        return Ok(None);
    }
    fs::write(&path, format!("{pair}\n"))?;
    drop(lock);
    Ok(Some(format!("Build {newest} is out; this device runs build {device}.")))
}

/// A notice shown by the process's own tray icon (the Windows station sets it while it runs).
pub type TrayNotice = Box<dyn Fn(&str) + Send + Sync>;

static TRAY: std::sync::Mutex<Option<TrayNotice>> = std::sync::Mutex::new(None);

/// Sets (or with `None` removes) where [`show_notice`] sends a notice in this process.
pub fn set_tray_notice(tray: Option<TrayNotice>) {
    *TRAY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = tray;
}

/// Whether [`show_notice`] can show anything in this process: always on Linux and macOS
/// ([`desktop_notice`]); on Windows only while the station's tray icon is up.
pub fn can_show_notice() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
        || TRAY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
}

/// Shows a notice through the tray icon of this process when it has one, else as a desktop
/// notification ([`desktop_notice`]).
pub fn show_notice(text: &str) {
    if let Some(tray) = TRAY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        tray(text);
        return;
    }
    desktop_notice(text);
}

/// Shows a desktop notification from a process without a tray (the host): `notify-send` on
/// Linux, `osascript` on macOS. Elsewhere it does nothing; the caller logs the text anyway.
pub fn desktop_notice(text: &str) {
    #[cfg(target_os = "linux")]
    let command = {
        let mut command = std::process::Command::new("notify-send");
        command.args(["--app-name=Ecran comun", "Ecran comun", text]);
        Some(command)
    };
    #[cfg(target_os = "macos")]
    let command = {
        // The text goes in as an argument, never into the script itself.
        let mut command = std::process::Command::new("osascript");
        command.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title \"Ecran comun\"",
            "-e",
            "end run",
            text,
        ]);
        Some(command)
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let command: Option<std::process::Command> = {
        let _ = text;
        None
    };
    if let Some(mut command) = command {
        let _ = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B410: &str = "ecran-comun 0.1.0+b410.aaaaaaa";
    const B412: &str = "ecran-comun 0.1.0+b412.bbbbbbb";
    const B413: &str = "ecran-comun 0.1.0+b413.ccccccc";

    #[test]
    fn a_new_peer_on_another_build_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let fp = [7u8; 32];
        let first = record_as(dir.path(), "desk", &fp, B412, B410).unwrap();
        assert_eq!(first.as_deref(), Some("desk runs build 412; this device runs build 410."));
        assert_eq!(record_as(dir.path(), "desk", &fp, B412, B410).unwrap(), None);
        let saved = read(&dir.path().join(FILE));
        assert_eq!(saved[&fingerprint_hex(&fp)].software, B412);
    }

    #[test]
    fn a_change_on_either_side_is_reported_again() {
        let dir = tempfile::tempdir().unwrap();
        let fp = [1u8; 32];
        assert!(record_as(dir.path(), "desk", &fp, B412, B410).unwrap().is_some());
        // The peer updated, still not the same build.
        assert!(record_as(dir.path(), "desk", &fp, B413, B410).unwrap().is_some());
        // This device updated, still not the same build.
        assert!(record_as(dir.path(), "desk", &fp, B413, B412).unwrap().is_some());
        // Both on one build: nothing to say.
        assert_eq!(record_as(dir.path(), "desk", &fp, B413, B413).unwrap(), None);
    }

    #[test]
    fn the_same_build_or_an_unknown_one_is_not_reported() {
        assert_eq!(notice(None, "desk", B412, B412), None);
        assert_eq!(notice(None, "desk", "ecran-comun 0.1.0", B412), None);
        assert_eq!(notice(None, "desk", B412, "ecran-comun 0.1.0+dev"), None);
    }

    #[test]
    fn writers_at_the_same_time_lose_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        let writers: Vec<_> = (0..8u8)
            .map(|i| {
                let dir = dir.path().to_owned();
                std::thread::spawn(move || {
                    for _ in 0..5 {
                        record_as(&dir, "desk", &[i; 32], B412, B410).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        assert_eq!(read(&dir.path().join(FILE)).len(), 8);
    }

    #[test]
    fn being_behind_is_reported_once_per_pair_of_builds() {
        let dir = tempfile::tempdir().unwrap();
        let first = record_behind(dir.path(), 410, 412).unwrap();
        assert_eq!(first.as_deref(), Some("Build 412 is out; this device runs build 410."));
        assert_eq!(record_behind(dir.path(), 410, 412).unwrap(), None);
        // A newer release, or this device moved: a new pair.
        assert!(record_behind(dir.path(), 410, 413).unwrap().is_some());
        assert!(record_behind(dir.path(), 412, 413).unwrap().is_some());
        // Up to date or ahead: nothing to say.
        assert_eq!(record_behind(dir.path(), 413, 413).unwrap(), None);
        assert_eq!(record_behind(dir.path(), 414, 413).unwrap(), None);
    }

    #[test]
    fn load_reads_what_record_wrote_and_a_missing_dir_has_no_peers() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("absent")).unwrap().is_empty());
        assert!(!dir.path().join("absent").exists());
        record_as(dir.path(), "desk", &[3u8; 32], B412, B410).unwrap();
        let peers = load(dir.path()).unwrap();
        assert_eq!(peers[&fingerprint_hex(&[3u8; 32])].name, "desk");
    }

    #[test]
    fn a_damaged_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), "not json").unwrap();
        assert!(record_as(dir.path(), "desk", &[2u8; 32], B412, B410).unwrap().is_some());
        assert_eq!(read(&dir.path().join(FILE)).len(), 1);
    }
}
