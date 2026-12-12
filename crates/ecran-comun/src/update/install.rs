//! The install layout on a device, and the steps that change it: unpack, self-test, swap,
//! roll back, prune.
//!
//! Two layouts:
//!
//! - Versions (Linux, Windows): `<root>/versions/<N>/` holds every file of build N's
//!   archive; `<root>/current` points at one of them (Linux: a symlink swapped with a rename;
//!   Windows: a directory junction, removed and created again).
//! - Bundle (macOS): one signed app at the fixed path `<root>/Ecran comun.app`, the
//!   previous one beside it as `Ecran comun.app.prev`. The privacy grants follow the
//!   signed identity, so a staged bundle must carry the same designated requirement.
//!
//! The updater keeps its own files in `<root>/update/`: `installed.json` (which build, the
//! one before, and when it was installed), `update.lock`, `pinned`, `bad-builds`,
//! `failed-build`, `starts-<N>.log` (the roles' starts and clean exits) and `update.log`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::Result;

/// The app bundle's name on macOS.
pub const BUNDLE: &str = "Ecran comun.app";
/// The main executable's file name in a version folder.
pub const EXE: &str = "ecran-comun";
/// How long each self-test command may run.
const SELF_TEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Versions,
    Bundle,
}

#[derive(Debug, Clone)]
pub struct Install {
    pub root: PathBuf,
    pub layout: Layout,
}

/// What `installed.json` says.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub build: Option<u32>,
    pub previous: Option<u32>,
    /// Unix seconds of the last swap.
    pub installed_at: Option<u64>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Install {
    /// The layout of this OS at `root`.
    pub fn at(root: PathBuf) -> Self {
        let layout = if cfg!(target_os = "macos") { Layout::Bundle } else { Layout::Versions };
        Self { root, layout }
    }

    pub fn update_dir(&self) -> PathBuf {
        self.root.join("update")
    }

    fn versions(&self) -> PathBuf {
        self.root.join("versions")
    }

    pub fn bundle(&self) -> PathBuf {
        self.root.join(BUNDLE)
    }

    fn previous_bundle(&self) -> PathBuf {
        self.root.join(format!("{BUNDLE}.prev"))
    }

    /// Where `roll_back` parks the current bundle between its two renames.
    fn swap_bundle(&self) -> PathBuf {
        self.root.join(format!("{BUNDLE}.swap"))
    }

    /// Takes the update lock, or returns `None` when another update holds it.
    pub fn try_lock(&self) -> Result<Option<UpdateLock>> {
        fs::create_dir_all(self.update_dir())?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.update_dir().join("update.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(UpdateLock(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }

    /// Puts `Ecran comun.app` back when an interrupted swap left it missing (Bundle layout):
    /// from `.swap` (a rollback stopped after its first rename), else from `.prev` (an install
    /// stopped after its first rename). A `.swap` left beside a bundle becomes `.prev` again.
    /// The caller holds the update lock.
    pub fn recover(&self) {
        if self.layout != Layout::Bundle {
            return;
        }
        let (bundle, previous, swap) = (self.bundle(), self.previous_bundle(), self.swap_bundle());
        if !exists(&bundle) {
            for spare in [&swap, &previous] {
                if spare.is_dir() && fs::rename(spare, &bundle).is_ok() {
                    self.log(&format!("put {BUNDLE} back from {}", spare.display()));
                    break;
                }
            }
        }
        if swap.is_dir() && !exists(&previous) && fs::rename(&swap, &previous).is_ok() {
            self.log(&format!("put {BUNDLE}.prev back from {}", swap.display()));
        }
    }

    pub fn record(&self) -> Record {
        fs::read(self.update_dir().join("installed.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn write_record(&self, record: &Record) -> Result<()> {
        fs::create_dir_all(self.update_dir())?;
        let mut staging = tempfile::NamedTempFile::new_in(self.update_dir())?;
        serde_json::to_writer_pretty(staging.as_file_mut(), record)?;
        writeln!(staging)?;
        staging.as_file().sync_all()?;
        staging.persist(self.update_dir().join("installed.json"))?;
        Ok(())
    }

    /// The installed build: the folder `current` points at (Versions), or the bundle's
    /// `CFBundleVersion`, else the record (Bundle). `None` when nothing was installed by the
    /// updater.
    pub fn installed_build(&self) -> Option<u32> {
        match self.layout {
            Layout::Versions => {
                let target = fs::read_link(self.root.join("current")).ok()?;
                target.file_name()?.to_str()?.parse().ok()
            }
            Layout::Bundle => {
                if !self.bundle().is_dir()
                    && let Ok(Some(_lock)) = self.try_lock()
                {
                    self.recover();
                }
                if !self.bundle().is_dir() {
                    return None;
                }
                bundle_build(&self.bundle()).or(self.record().build)
            }
        }
    }

    /// The build a rollback goes back to, if it is still on disk and runnable. On the bundle
    /// layout only an older build counts: after a rollback `.prev` holds the build rolled
    /// back from, which is no way back.
    pub fn previous_build(&self) -> Option<u32> {
        let current = self.installed_build()?;
        let recorded = self.record().previous;
        let previous = match self.layout {
            Layout::Versions => recorded
                .filter(|&build| build != current && self.has_version(build))
                .or_else(|| self.version_folders().into_iter().filter(|&build| build < current).max()),
            Layout::Bundle => {
                let bundle = self.previous_bundle();
                bundle
                    .is_dir()
                    .then(|| bundle_build(&bundle).or(recorded))
                    .flatten()
                    .filter(|&build| build < current)
            }
        };
        previous.filter(|&build| build != current)
    }

    /// Whether `versions/<build>` holds the main executable.
    fn has_version(&self, build: u32) -> bool {
        self.versions().join(build.to_string()).join(EXE).is_file()
    }

    /// The builds in `versions/` that can run.
    fn version_folders(&self) -> Vec<u32> {
        let Ok(entries) = fs::read_dir(self.versions()) else { return Vec::new() };
        entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|&build: &u32| self.has_version(build))
            .collect()
    }

    /// True when this process runs from the install: directly from a `versions/<N>/` folder
    /// (Versions), or from inside the bundle (Bundle). A flat install in the root does not
    /// count: `current` never points at it.
    pub fn runs_here(&self) -> bool {
        let Ok(exe) = std::env::current_exe().and_then(fs::canonicalize) else { return false };
        match self.layout {
            Layout::Versions => {
                fs::canonicalize(&self.root).is_ok_and(|root| crate::install::in_versions_dir(&exe, &root))
            }
            Layout::Bundle => fs::canonicalize(self.bundle()).is_ok_and(|bundle| exe.starts_with(bundle)),
        }
    }

    /// Where an archive of `build` is unpacked before the self-test.
    pub fn staging(&self, build: u32) -> PathBuf {
        match self.layout {
            Layout::Versions => self.versions().join(format!("{build}.staging")),
            Layout::Bundle => self.update_dir().join(format!("{build}.staging")),
        }
    }

    pub fn download_path(&self, build: u32) -> PathBuf {
        self.update_dir().join(format!("{build}.download.partial"))
    }

    /// The main executable inside an unpacked archive.
    pub fn staged_exe(&self, staging: &Path) -> PathBuf {
        match self.layout {
            Layout::Versions => staging.join(EXE),
            Layout::Bundle => staging.join(BUNDLE).join("Contents/MacOS/ecran-comun"),
        }
    }

    /// Unpacks the tar.gz at `archive` into a fresh staging folder for `build`. Nothing is
    /// left behind when it fails.
    pub fn unpack(&self, build: u32, archive: &Path) -> Result<PathBuf> {
        let staging = self.staging(build);
        remove_any(&staging)?;
        let unpacked =
            fs::create_dir_all(&staging).map_err(Into::into).and_then(|()| unpack_tar_gz(archive, &staging));
        if let Err(error) = unpacked {
            let _ = remove_any(&staging);
            return Err(error);
        }
        Ok(staging)
    }

    /// Moves a staged, self-tested build into place and points `current` at it. The build
    /// that was current becomes the previous one; any older one is deleted. `running` is
    /// the build of this process when it runs from the install: the previous build when the
    /// installed one is not known (the first update of a hand-installed bundle).
    pub fn install(&self, build: u32, staging: &Path, running: Option<u32>) -> Result<()> {
        self.recover();
        let before = self.installed_build();
        let previous = before.or(running).filter(|&previous| previous != build);
        let undo: Box<dyn Fn()> = match self.layout {
            Layout::Versions => {
                let target = self.versions().join(build.to_string());
                remove_any(&target)?;
                fs::rename(staging, &target)?;
                point_current(&self.root, build)?;
                let root = self.root.clone();
                Box::new(move || {
                    let _ = match before {
                        Some(before) => point_current(&root, before),
                        None => remove_any(&root.join("current")).map_err(Into::into),
                    };
                })
            }
            Layout::Bundle => {
                let staged = staging.join(BUNDLE);
                check_bundle_signature(&staged, &self.bundle())?;
                let had_bundle = exists(&self.bundle());
                if had_bundle {
                    remove_any(&self.previous_bundle())?;
                    fs::rename(self.bundle(), self.previous_bundle())?;
                }
                if let Err(error) = fs::rename(&staged, self.bundle()) {
                    // Never leave the app missing: the displaced bundle goes back.
                    if had_bundle {
                        let _ = fs::rename(self.previous_bundle(), self.bundle());
                    }
                    return Err(error.into());
                }
                let (bundle, previous_bundle) = (self.bundle(), self.previous_bundle());
                Box::new(move || {
                    if fs::rename(&bundle, &staged).is_ok() && had_bundle {
                        let _ = fs::rename(&previous_bundle, &bundle);
                    }
                })
            }
        };
        let record = Record { build: Some(build), previous, installed_at: Some(now()) };
        if let Err(error) = self.write_record(&record) {
            // The disk and installed.json must agree: back to the build that was current.
            undo();
            self.recover();
            return Err(format!("could not write installed.json, kept the old build: {error}").into());
        }
        if self.layout == Layout::Bundle
            && let Err(error) = remove_any(staging)
        {
            tracing::warn!(%error, "update: could not delete {}", staging.display());
        }
        self.prune();
        Ok(())
    }

    /// Points `current` back at the previous build. Returns (from, to).
    pub fn roll_back(&self) -> Result<(u32, u32)> {
        self.recover();
        let from = self.installed_build().ok_or("no build installed by the updater")?;
        let to = self.previous_build().ok_or("no previous build to roll back to")?;
        match self.layout {
            Layout::Versions => point_current(&self.root, to)?,
            Layout::Bundle => self.swap_bundles()?,
        }
        // The build rolled back from is not kept as a way back: `update resume` and the next
        // `apply` download it again if it is newer and not marked bad.
        if let Err(error) =
            self.write_record(&Record { build: Some(to), previous: None, installed_at: Some(now()) })
        {
            let _ = match self.layout {
                Layout::Versions => point_current(&self.root, from),
                Layout::Bundle => self.swap_bundles(),
            };
            self.recover();
            return Err(format!("could not write installed.json, kept build {from}: {error}").into());
        }
        self.prune();
        Ok((from, to))
    }

    /// Exchanges `Ecran comun.app` and `Ecran comun.app.prev` through `.swap`. When the second
    /// rename fails the bundle goes back; a failed third rename leaves `.swap`, which
    /// [`Install::recover`] turns into `.prev` later.
    fn swap_bundles(&self) -> Result<()> {
        let swap = self.swap_bundle();
        remove_any(&swap)?;
        fs::rename(self.bundle(), &swap)?;
        if let Err(error) = fs::rename(self.previous_bundle(), self.bundle()) {
            let _ = fs::rename(&swap, self.bundle());
            return Err(error.into());
        }
        if let Err(error) = fs::rename(&swap, self.previous_bundle()) {
            tracing::warn!(%error, "update: could not rename {}", swap.display());
        }
        Ok(())
    }

    /// Deletes every version folder but the current and the previous one, and leftovers of
    /// interrupted updates. Does nothing while no build is installed. A folder is first
    /// renamed to `<N>.trash`: on Windows that fails while one of its programs runs, before
    /// anything is deleted, and the folder stays whole. Failures are logged and ignored; the
    /// next update tries again.
    pub fn prune(&self) {
        let Some(current) = self.installed_build() else { return };
        let keep = [Some(current), self.previous_build()];
        if self.layout == Layout::Versions
            && let Ok(entries) = fs::read_dir(self.versions())
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let path = entry.path();
                let doomed = match name.parse::<u32>() {
                    Ok(build) if keep.contains(&Some(build)) => continue,
                    Ok(_) => {
                        let trash = self.versions().join(format!("{name}.trash"));
                        let _ = remove_any(&trash);
                        if let Err(error) = fs::rename(&path, &trash) {
                            tracing::warn!(%error, "update: {} is in use; keeping it for now", path.display());
                            continue;
                        }
                        trash
                    }
                    // Leftovers: `<N>.trash`, `<N>.staging`.
                    Err(_) => path,
                };
                if let Err(error) = remove_any(&doomed) {
                    tracing::warn!(%error, "update: could not delete {}", doomed.display());
                }
            }
        }
        if let Ok(entries) = fs::read_dir(self.update_dir()) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".partial") || name.ends_with(".staging") {
                    let _ = remove_any(&entry.path());
                }
            }
        }
    }

    pub fn is_pinned(&self) -> bool {
        self.update_dir().join("pinned").exists()
    }

    pub fn set_pinned(&self, pinned: bool) -> Result<()> {
        let path = self.update_dir().join("pinned");
        if pinned {
            fs::create_dir_all(self.update_dir())?;
            fs::write(path, format!("{}\n", now()))?;
        } else if let Err(error) = fs::remove_file(path)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
        Ok(())
    }

    pub fn bad_builds(&self) -> Vec<u32> {
        let text = fs::read_to_string(self.update_dir().join("bad-builds")).unwrap_or_default();
        let mut builds: Vec<u32> = text.lines().filter_map(|line| line.trim().parse().ok()).collect();
        builds.sort_unstable();
        builds.dedup();
        builds
    }

    /// Remembers that `build` with archive `sha256` failed its checks (a size or hash
    /// mismatch, or the self-test), so `apply` does not download it again until the manifest
    /// names another archive.
    pub fn remember_failed(&self, build: u32, sha256: &str) -> Result<()> {
        fs::create_dir_all(self.update_dir())?;
        fs::write(self.update_dir().join("failed-build"), format!("{build} {sha256}\n"))?;
        Ok(())
    }

    /// Whether `build` with archive `sha256` is the one that failed last time.
    pub fn failed_before(&self, build: u32, sha256: &str) -> bool {
        fs::read_to_string(self.update_dir().join("failed-build"))
            .is_ok_and(|text| text.trim() == format!("{build} {sha256}"))
    }

    pub fn mark_bad(&self, build: u32) -> Result<()> {
        fs::create_dir_all(self.update_dir())?;
        let mut file =
            OpenOptions::new().create(true).append(true).open(self.update_dir().join("bad-builds"))?;
        writeln!(file, "{build}")?;
        Ok(())
    }

    /// Appends a start of `role` on `build` to `starts-<build>.log`.
    pub fn record_start(&self, build: u32, role: &str, at: u64) -> Result<()> {
        self.append_run(build, &format!("{at} {}", role_word(role)))
    }

    /// Appends a clean exit of `role` on `build` (quit, or a restart into another build) to
    /// `starts-<build>.log`: the starts before it are no crash loop.
    pub fn record_exit(&self, build: u32, role: &str, at: u64) -> Result<()> {
        self.append_run(build, &format!("{at} {} {QUIT}", role_word(role)))
    }

    fn append_run(&self, build: u32, line: &str) -> Result<()> {
        fs::create_dir_all(self.update_dir())?;
        let path = self.update_dir().join(format!("starts-{build}.log"));
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    /// The starts and clean exits of `build`, in the order they were written.
    pub fn starts(&self, build: u32) -> Vec<Run> {
        let text =
            fs::read_to_string(self.update_dir().join(format!("starts-{build}.log"))).unwrap_or_default();
        text.lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let at = words.next()?.parse().ok()?;
                let role = words.next()?.to_owned();
                let clean_exit = match words.next() {
                    None => false,
                    Some(QUIT) => true,
                    Some(_) => return None,
                };
                Some(Run { at, role, clean_exit })
            })
            .collect()
    }

    /// Appends a line to `update.log` (and to the process log). The file is cut to its
    /// newest half when it passes 256 KiB.
    pub fn log(&self, message: &str) {
        tracing::info!("update: {message}");
        let path = self.update_dir().join("update.log");
        let _ = fs::create_dir_all(self.update_dir());
        if fs::metadata(&path).is_ok_and(|meta| meta.len() > 256 * 1024)
            && let Ok(bytes) = fs::read(&path)
        {
            // Cut after a newline, so no line (and no character) is split.
            let half = bytes.len() / 2;
            let cut = bytes[half..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |at| half + at + 1);
            let _ = fs::write(&path, &bytes[cut..]);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(file, "{} {message}", now());
        }
    }
}

/// The update lock. Released explicitly when dropped: closing the file is not enough on Unix,
/// because a child that another thread is starting holds a copy of the descriptor until its
/// exec, and the lock lasts while any copy is open.
pub struct UpdateLock(File);

impl Drop for UpdateLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Something (a file, a folder or a link) is at `path`.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// The build number a bundle's `Contents/Info.plist` carries as `CFBundleVersion`. `1`, the
/// value of the template in `scripts/macos/Info.plist`, is no build number: `None`.
fn bundle_build(bundle: &Path) -> Option<u32> {
    crate::install::bundle_version(&fs::read_to_string(bundle.join("Contents/Info.plist")).ok()?)
}

/// The word that marks a clean exit in `starts-<N>.log`.
const QUIT: &str = "quit";

/// The role as one word, as `starts-<N>.log` keeps it.
fn role_word(role: &str) -> &str {
    role.split_whitespace().next().unwrap_or("role")
}

/// A line of `starts-<N>.log`: a start of `role`, or its clean exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Unix seconds.
    pub at: u64,
    pub role: String,
    pub clean_exit: bool,
}

/// Whether the runs of a build show a crash loop: one role started 3 times within 10
/// minutes, with no clean exit of that role between them, inside the first 15 minutes after
/// the build was installed. Only the starts after the role's last clean exit count (by their
/// place in the log, which is written in order).
pub fn crash_loop(runs: &[Run], installed_at: u64) -> bool {
    const WINDOW: u64 = 10 * 60;
    const FRESH: u64 = 15 * 60;
    let mut roles: Vec<&str> = runs.iter().map(|run| run.role.as_str()).collect();
    roles.sort_unstable();
    roles.dedup();
    roles.into_iter().any(|role| {
        let of_role: Vec<&Run> = runs.iter().filter(|run| run.role == role).collect();
        let after_exit = of_role.iter().rposition(|run| run.clean_exit).map_or(0, |at| at + 1);
        let mut times: Vec<u64> = of_role[after_exit..]
            .iter()
            .filter(|run| run.at >= installed_at && run.at < installed_at + FRESH)
            .map(|run| run.at)
            .collect();
        times.sort_unstable();
        times.windows(3).any(|three| three[2] - three[0] <= WINDOW)
    })
}

/// Runs `exe --version` (it must name `build`) and `exe info` (it must exit 0), each with a
/// time limit.
pub fn self_test(exe: &Path, build: u32) -> Result<()> {
    let version = run_limited(exe, &["--version"])?;
    if !version.0 {
        return Err(format!("self-test: {} --version failed", exe.display()).into());
    }
    if !names_build(&version.1, build) {
        return Err(
            format!("self-test: --version says {:?}, expected build {build}", version.1.trim()).into()
        );
    }
    if !run_limited(exe, &["info"])?.0 {
        return Err(format!("self-test: {} info failed", exe.display()).into());
    }
    Ok(())
}

/// Whether a `--version` line names exactly `build`: `(build 412, abc1234)` or `(build 412)`.
pub fn names_build(version: &str, build: u32) -> bool {
    version.contains(&format!("(build {build},")) || version.contains(&format!("(build {build})"))
}

/// Runs `exe args` with no stdin, returns (success, stdout). Kills it after the time limit.
fn run_limited(exe: &Path, args: &[&str]) -> Result<(bool, String)> {
    let mut command = Command::new(exe);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = spawn_retrying_busy(&mut command)
        .map_err(|e| format!("self-test: cannot start {}: {e}", exe.display()))?;
    let mut stdout = child.stdout.take().ok_or("self-test: no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.by_ref().take(64 * 1024).read_to_string(&mut text);
        text
    });
    let deadline = Instant::now() + SELF_TEST_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(
                format!("self-test: {} {} did not finish in time", exe.display(), args.join(" ")).into()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = reader.join().unwrap_or_default();
    Ok((status.success(), text))
}

/// Starts `command`, retrying for up to about a second while the kernel says the file is busy
/// (ETXTBSY). The executable was just written by this process; another thread that forks at
/// that moment keeps a copy of the write handle until its child calls exec, and Linux refuses
/// to run a file that is open for writing.
fn spawn_retrying_busy(command: &mut Command) -> io::Result<std::process::Child> {
    const ETXTBSY: i32 = 26;
    let mut attempts = 0;
    loop {
        match command.spawn() {
            Err(error) if cfg!(unix) && error.raw_os_error() == Some(ETXTBSY) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
    }
}

/// Unpacks a tar.gz holding only regular files and folders. Links, devices and paths that
/// leave `dest` are refused.
pub fn unpack_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    let file = File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(io::BufReader::new(file)));
    tar.set_preserve_permissions(false);
    tar.set_unpack_xattrs(false);
    let mut files = 0usize;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let path = entry.path()?.into_owned();
        if !(kind.is_file() || kind.is_dir()) {
            return Err(format!("the archive holds {path:?}, which is not a file or a folder").into());
        }
        if !entry.unpack_in(dest)? {
            return Err(format!("the archive path {path:?} leaves the folder").into());
        }
        files += usize::from(kind.is_file());
    }
    if files == 0 {
        return Err("the archive is empty".into());
    }
    Ok(())
}

/// Removes a file, a link or a folder tree; nothing there is fine.
pub fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    }
}

/// `current -> versions/<build>`: a new symlink renamed over the old one, so there is
/// always a `current`.
#[cfg(unix)]
fn point_current(root: &Path, build: u32) -> Result<()> {
    let current = root.join("current");
    if fs::symlink_metadata(&current).is_ok_and(|meta| !meta.file_type().is_symlink()) {
        return Err(format!("{} is not a link; move it away first", current.display()).into());
    }
    let next = root.join("current.next");
    remove_any(&next)?;
    std::os::unix::fs::symlink(Path::new("versions").join(build.to_string()), &next)?;
    fs::rename(&next, &current)?;
    Ok(())
}

/// The staged bundle must be validly signed and carry the same designated requirement as the
/// installed one, or macOS would drop the privacy grants.
fn check_bundle_signature(staged: &Path, installed: &Path) -> Result<()> {
    let verify = Command::new("codesign").arg("--verify").arg("--strict").arg(staged).output()?;
    if !verify.status.success() {
        return Err(format!(
            "the new bundle's signature is not valid: {}",
            String::from_utf8_lossy(&verify.stderr).trim()
        )
        .into());
    }
    if !installed.exists() {
        return Ok(());
    }
    let requirement = |bundle: &Path| -> Result<String> {
        let output = Command::new("codesign").args(["-d", "-r-"]).arg(bundle).output()?;
        // codesign prints the requirement on stdout or stderr depending on the version.
        let text =
            format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        text.lines()
            .find_map(|line| line.trim().strip_prefix("designated => ").map(str::to_owned))
            .ok_or_else(|| format!("no designated requirement for {}", bundle.display()).into())
    };
    if requirement(staged)? != requirement(installed)? {
        return Err("the new bundle is signed by another identity; it would lose the privacy grants".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(at: u64, role: &str) -> Run {
        Run { at, role: role.to_owned(), clean_exit: false }
    }

    fn quit(at: u64, role: &str) -> Run {
        Run { at, role: role.to_owned(), clean_exit: true }
    }

    #[test]
    fn three_starts_in_ten_minutes_after_install_is_a_crash_loop() {
        let installed = 1_000;
        let starts = [start(1_010, "host"), start(1_100, "host"), start(1_500, "host")];
        assert!(crash_loop(&starts, installed));
    }

    #[test]
    fn starts_spread_out_or_split_by_role_are_no_crash_loop() {
        let installed = 1_000;
        // Three starts, but over more than ten minutes.
        assert!(!crash_loop(&[start(1_010, "host"), start(1_400, "host"), start(1_700, "host")], installed));
        // Three starts in a minute, but of two roles.
        assert!(!crash_loop(
            &[start(1_010, "host"), start(1_020, "station"), start(1_030, "host")],
            installed
        ));
        // Two starts only.
        assert!(!crash_loop(&[start(1_010, "host"), start(1_020, "host")], installed));
    }

    #[test]
    fn starts_long_after_the_install_are_no_crash_loop() {
        let installed = 1_000;
        let late = installed + 20 * 60;
        assert!(!crash_loop(
            &[start(late, "host"), start(late + 10, "host"), start(late + 20, "host")],
            installed
        ));
        // Starts before this install (an earlier install of the same build) do not count.
        assert!(!crash_loop(&[start(10, "host"), start(20, "host"), start(30, "host")], installed));
    }

    #[test]
    fn starts_split_by_clean_exits_are_no_crash_loop() {
        let installed = 1_000;
        // Quit by hand three times within a minute (a start and its quit may share a second).
        let quits = [
            start(1_010, "host"),
            quit(1_010, "host"),
            start(1_020, "host"),
            quit(1_030, "host"),
            start(1_040, "host"),
        ];
        assert!(!crash_loop(&quits, installed));
        // The station's quit does not cover the host's crashes.
        let crashes =
            [start(1_010, "host"), quit(1_015, "station"), start(1_020, "host"), start(1_030, "host")];
        assert!(crash_loop(&crashes, installed));
        // Crashes after the last quit still count.
        let after = [quit(1_005, "host"), start(1_010, "host"), start(1_020, "host"), start(1_030, "host")];
        assert!(crash_loop(&after, installed));
    }

    fn bundle_at(path: &Path, build: u32) {
        fs::create_dir_all(path.join("Contents/MacOS")).unwrap();
        let plist = format!("<dict>\n\t<key>CFBundleVersion</key>\n\t<string>{build}</string>\n</dict>\n");
        fs::write(path.join("Contents/Info.plist"), plist).unwrap();
    }

    fn bundle_install(root: &Path) -> Install {
        Install { root: root.to_owned(), layout: Layout::Bundle }
    }

    #[test]
    fn an_interrupted_bundle_swap_leaves_a_runnable_app() {
        // An install stopped after its first rename: only `.prev` is there.
        let dir = tempfile::tempdir().unwrap();
        let install = bundle_install(dir.path());
        bundle_at(&install.previous_bundle(), 412);
        assert_eq!(install.installed_build(), Some(412));
        assert_eq!(bundle_build(&install.bundle()), Some(412));

        // A rollback stopped after its first rename: the current bundle sits in `.swap`.
        let dir = tempfile::tempdir().unwrap();
        let install = bundle_install(dir.path());
        bundle_at(&install.swap_bundle(), 413);
        bundle_at(&install.previous_bundle(), 412);
        assert_eq!(install.installed_build(), Some(413));
        assert_eq!(install.previous_build(), Some(412));

        // A rollback stopped after its second rename: `.swap` becomes `.prev` again.
        let dir = tempfile::tempdir().unwrap();
        let install = bundle_install(dir.path());
        bundle_at(&install.bundle(), 412);
        bundle_at(&install.swap_bundle(), 413);
        install.recover();
        // 413 was rolled back from: no way back to it.
        assert_eq!((install.installed_build(), install.previous_build()), (Some(412), None));
        assert!(install.previous_bundle().is_dir());
        assert!(!install.swap_bundle().exists());
    }

    #[test]
    fn a_bundle_rollback_follows_the_bundles_not_a_stale_record() {
        let dir = tempfile::tempdir().unwrap();
        let install = bundle_install(dir.path());
        bundle_at(&install.bundle(), 413);
        bundle_at(&install.previous_bundle(), 412);
        // installed.json from an older install says something else.
        install.write_record(&Record { build: Some(400), previous: Some(399), installed_at: None }).unwrap();
        assert_eq!(install.roll_back().unwrap(), (413, 412));
        assert_eq!(install.previous_build(), None, "the build rolled back from is no way back");
        assert_eq!(bundle_build(&install.bundle()), Some(412));
        assert_eq!(bundle_build(&install.previous_bundle()), Some(413));
        // The template's version 1 is no build number: the record answers.
        bundle_at(&install.bundle(), 1);
        assert_eq!(install.installed_build(), Some(412));
    }

    #[cfg(unix)]
    fn version_at(install: &Install, build: u32) {
        let folder = install.versions().join(build.to_string());
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join(EXE), "").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prune_keeps_the_current_and_the_previous_build_and_waits_for_an_install() {
        let dir = tempfile::tempdir().unwrap();
        let install = Install { root: dir.path().to_owned(), layout: Layout::Versions };
        for build in [410, 411, 412] {
            version_at(&install, build);
        }
        // No `current` yet (a hand-installed device): nothing is deleted.
        install.prune();
        assert!(install.versions().join("410").is_dir());

        point_current(&install.root, 412).unwrap();
        install.write_record(&Record { build: Some(412), previous: Some(410), installed_at: None }).unwrap();
        fs::create_dir_all(install.versions().join("409.trash")).unwrap();
        install.prune();
        let mut left: Vec<String> = fs::read_dir(install.versions())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["410", "412"]);

        // A folder without the executable is no way back.
        fs::remove_file(install.versions().join("410").join(EXE)).unwrap();
        assert_eq!(install.previous_build(), None);
    }

    #[test]
    fn the_update_log_is_cut_without_splitting_a_character() {
        let dir = tempfile::tempdir().unwrap();
        let install = Install { root: dir.path().to_owned(), layout: Layout::Versions };
        fs::create_dir_all(install.update_dir()).unwrap();
        let mut text = String::from("x");
        while text.len() <= 256 * 1024 {
            text.push_str(&"ă".repeat(1000));
            text.push('\n');
        }
        // Shift the text by one byte until its middle falls inside a character.
        while text.is_char_boundary(text.len() / 2) {
            text.insert(0, 'x');
        }
        fs::write(install.update_dir().join("update.log"), &text).unwrap();
        install.log("după actualizare");
        let after = fs::read_to_string(install.update_dir().join("update.log")).unwrap();
        assert!(after.len() < text.len() / 2 + 4096);
        assert!(after.trim_end().ends_with("după actualizare"), "{}", &after[after.len() - 40..]);
    }

    #[test]
    fn the_version_line_must_name_the_exact_build() {
        assert!(names_build("ecran-comun 0.1.0 (build 412, abc1234)", 412));
        assert!(names_build("ecran-comun 0.1.0 (build 412)", 412));
        assert!(!names_build("ecran-comun 0.1.0 (build 4120, abc1234)", 412));
        assert!(!names_build("ecran-comun 0.1.0 (build 41, abc1234)", 412));
        assert!(!names_build("ecran-comun 0.1.0 (dev build)", 412));
    }
}
