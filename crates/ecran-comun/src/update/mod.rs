//! Signed automatic updates for the desktop builds: `ecran-comun update status | check |
//! apply | rollback | resume`.
//!
//! The release machine publishes `manifest.json` and its signature (see [`manifest`]); a
//! device fetches both from the `[update] url` of its `device.toml`, checks the signature
//! with the key compiled into this binary, downloads its platform's archive, checks size and
//! sha256, unpacks it, runs a self-test, and swaps it in with the previous build kept for a
//! rollback (see [`install`]). The details and the setup are in `docs/updates.md`.

pub mod fetch;
pub mod install;
pub mod manifest;

use std::path::PathBuf;
use std::time::Duration;

use ec_core::build::build_of;
use serde::Serialize;

use crate::Result;
use crate::device::DeviceConfig;
use fetch::{BaseUrl, Client};
use install::{Install, crash_loop, now};
use manifest::{Artifact, MAX_MANIFEST, MAX_SIGNATURE, Manifest, PublicKey, platform_key};

/// How long the manifest and its signature may take.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an archive download may take.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Everything an update command needs. The CLI builds it with [`Context::new`]; tests swap
/// in their own key and folders.
pub struct Context {
    /// The state folder that holds `device.toml` and `peers-builds.json`.
    pub state_dir: PathBuf,
    pub install: Install,
    /// The release key, or why updates are off.
    pub key: std::result::Result<PublicKey, String>,
    /// The manifest's platform key for this device.
    pub platform: String,
    /// The build of the running binary.
    pub running: Option<u32>,
}

impl Context {
    /// The compiled-in key, this OS's layout at `install_dir` (or its default folder).
    pub fn new(state_dir: PathBuf, install_dir: Option<PathBuf>) -> Result<Self> {
        let root = install_dir
            .or_else(crate::install::root)
            .ok_or("could not locate the install folder; pass --install-dir")?;
        Ok(Self {
            state_dir,
            install: Install::at(std::path::absolute(root)?),
            key: PublicKey::compiled().map_err(|e| e.to_string()),
            platform: platform_key(),
            running: ec_core::build::number(),
        })
    }

    /// The update URL from `device.toml`; `None` when the file or the key is missing.
    pub fn update_url(&self) -> Result<Option<String>> {
        Ok(DeviceConfig::load(&self.state_dir)?.update_url().map(str::to_owned))
    }

    /// The build this device runs as far as updates go: the installed one, else this
    /// binary's when it runs from the install (a hand-installed bundle). A copy outside the
    /// install (a flat `~/.local/bin/ecran-comun`) counts as nothing installed, so the first
    /// `apply` makes the layout even when the manifest has this binary's build.
    pub fn device_build(&self) -> Option<u32> {
        self.install.installed_build().or(self.running.filter(|_| self.install.runs_here()))
    }

    fn base_url(&self) -> Result<BaseUrl> {
        let url = self.update_url()?.ok_or("no update URL: set [update] url in device.toml")?;
        BaseUrl::parse(&url)
    }

    fn key(&self) -> Result<&PublicKey> {
        self.key.as_ref().map_err(|e| e.clone().into())
    }

    /// Fetches and verifies the manifest; returns it with this platform's artifact.
    pub fn fetch_manifest(&self) -> Result<(BaseUrl, Manifest)> {
        let key = self.key()?;
        let base = self.base_url()?;
        let client = Client::new(&base, MANIFEST_TIMEOUT);
        let bytes = client.get_bytes(&base.join("manifest.json"), MAX_MANIFEST)?;
        let signature = client.get_bytes(&base.join("manifest.json.sig"), MAX_SIGNATURE)?;
        let signature = String::from_utf8(signature).map_err(|_| "the signature file is not text")?;
        Ok((base, Manifest::verify_and_parse(key, &bytes, &signature)?))
    }
}

/// What `apply` does with a candidate build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    Install,
    UpToDate,
    /// The candidate is older than the installed build.
    Older,
    Pinned,
    Bad,
    /// This archive of the candidate failed its checks before; waiting for another one.
    Failed,
}

/// Whether to install `candidate` on a device running `device`: only a newer build that is
/// not marked bad, and nothing while pinned.
pub fn decide(device: Option<u32>, candidate: u32, pinned: bool, bad: &[u32]) -> Decision {
    match device {
        Some(device) if candidate == device => Decision::UpToDate,
        Some(device) if candidate < device => Decision::Older,
        _ if pinned => Decision::Pinned,
        _ if bad.contains(&candidate) => Decision::Bad,
        _ => Decision::Install,
    }
}

/// `update status --json`: read by the menu app and the version notices. Field names are a
/// contract (see docs/updates.md).
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub platform: String,
    /// The build of the binary that answered.
    pub running: Option<u32>,
    /// The build `current` points at (`null` when the updater never installed one).
    pub installed: Option<u32>,
    /// The build a rollback goes back to.
    pub previous: Option<u32>,
    /// The newest build in the manifest for this platform.
    pub manifest: Option<u32>,
    pub manifest_commit: Option<String>,
    /// The manifest has a newer build than this device.
    pub behind: bool,
    pub pinned: bool,
    pub bad_builds: Vec<u32>,
    pub peers: Vec<PeerBuild>,
    /// This device, the manifest and the peers do not all run the same build.
    pub mismatch: bool,
    /// Why the manifest could not be read, or why updates are off.
    pub error: Option<String>,
}

/// A peer this device talked to, from `peers-builds.json` (see `ec_client::peers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeerBuild {
    pub name: String,
    /// The peer's certificate fingerprint (hex).
    pub fingerprint: String,
    /// The peer's `Hello.software`.
    pub software: String,
    /// The build in `software`; `null` for a developer build or an older version.
    pub build: Option<u32>,
    /// Unix seconds.
    pub last_seen: u64,
}

/// Never fails: what cannot be read lands in `error`. Fetches the manifest (15 s at most).
pub fn status(context: &Context) -> Status {
    let installed = context.install.installed_build();
    let device = installed.or(context.running);
    let (artifact, error) = match context.fetch_manifest() {
        Ok((_, manifest)) => match manifest.platforms.get(&context.platform) {
            Some(artifact) => (Some(artifact.clone()), None),
            None => (None, Some(format!("the manifest has no build for {}", context.platform))),
        },
        Err(error) => (None, Some(error.to_string())),
    };
    let peers = read_peers(&context.state_dir);
    let manifest = artifact.as_ref().map(|a| a.build);
    let mut known: Vec<u32> =
        device.into_iter().chain(manifest).chain(peers.iter().filter_map(|p| p.build)).collect();
    known.sort_unstable();
    known.dedup();
    Status {
        platform: context.platform.clone(),
        running: context.running,
        installed,
        previous: context.install.previous_build(),
        manifest,
        manifest_commit: artifact.map(|a| a.commit),
        behind: matches!((device, manifest), (Some(device), Some(newest)) if newest > device)
            || (device.is_none() && manifest.is_some()),
        pinned: context.install.is_pinned(),
        bad_builds: context.install.bad_builds(),
        peers,
        mismatch: known.len() > 1,
        error,
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let build = |build: Option<u32>| build.map_or_else(|| "none".to_owned(), |b| b.to_string());
        writeln!(f, "platform   {}", self.platform)?;
        writeln!(f, "running    {}", self.running.map_or_else(|| "dev build".to_owned(), |b| b.to_string()))?;
        writeln!(f, "installed  {}", build(self.installed))?;
        writeln!(f, "previous   {}", build(self.previous))?;
        let commit = self.manifest_commit.as_deref().map(|c| format!(" ({c})")).unwrap_or_default();
        writeln!(f, "manifest   {}{commit}", build(self.manifest))?;
        if self.behind {
            writeln!(f, "this device is behind the manifest")?;
        }
        if self.pinned {
            writeln!(f, "pinned: no updates until `ecran-comun update resume`")?;
        }
        if !self.bad_builds.is_empty() {
            let list: Vec<String> = self.bad_builds.iter().map(u32::to_string).collect();
            writeln!(f, "bad builds {}", list.join(", "))?;
        }
        for peer in &self.peers {
            writeln!(f, "peer       {} build {}", peer.name, build(peer.build))?;
        }
        writeln!(f, "mismatch   {}", self.mismatch)?;
        if let Some(error) = &self.error {
            writeln!(f, "error      {error}")?;
        }
        Ok(())
    }
}

/// The peers the roles recorded in `peers-builds.json`, read under their lock; an
/// unreadable file is no peers.
fn read_peers(state_dir: &std::path::Path) -> Vec<PeerBuild> {
    let peers = ec_client::peers::load(state_dir).unwrap_or_else(|error| {
        tracing::warn!(%error, "update: could not read the peers' builds");
        Default::default()
    });
    peers
        .into_iter()
        .map(|(fingerprint, peer)| PeerBuild {
            build: build_of(&peer.software),
            name: peer.name,
            fingerprint,
            software: peer.software,
            last_seen: peer.last_seen,
        })
        .collect()
}

/// What `check` and `apply` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Another update holds the lock.
    Busy,
    /// The build that crash-looped was rolled back: (bad build, build now current).
    RolledBack(u32, u32),
    /// Nothing installed: why, the device's build and the manifest's.
    Skipped(Decision, Option<u32>, u32),
    /// A build would be installed (`check`) or was installed (`apply`).
    Installed(u32),
    WouldInstall(u32),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let device = |build: &Option<u32>| build.map_or_else(|| "none".to_owned(), |b| b.to_string());
        match self {
            Self::Busy => write!(f, "another update is running"),
            Self::RolledBack(bad, now) => write!(f, "build {bad} crash-looped: rolled back to build {now}"),
            Self::Skipped(Decision::UpToDate, _, build) => write!(f, "up to date (build {build})"),
            Self::Skipped(Decision::Older, device_build, build) => {
                write!(f, "the manifest's build {build} is older than this device's {}", device(device_build))
            }
            Self::Skipped(Decision::Pinned, device_build, build) => write!(
                f,
                "pinned at build {}: not installing build {build} (`ecran-comun update resume`)",
                device(device_build)
            ),
            Self::Skipped(Decision::Bad, device_build, build) => {
                write!(f, "build {build} is marked bad; staying on build {}", device(device_build))
            }
            Self::Skipped(Decision::Failed, device_build, build) => write!(
                f,
                "build {build} failed its checks before; staying on build {} until a newer one",
                device(device_build)
            ),
            Self::Skipped(Decision::Install, _, build) => write!(f, "build {build} can be installed"),
            Self::Installed(build) => write!(f, "installed build {build}"),
            Self::WouldInstall(build) => write!(f, "would install build {build}"),
        }
    }
}

fn platform_artifact<'a>(context: &Context, manifest: &'a Manifest) -> Result<&'a Artifact> {
    manifest
        .platforms
        .get(&context.platform)
        .ok_or_else(|| format!("the manifest has no build for {}", context.platform).into())
}

/// What to do with this platform's `artifact`: [`decide`], then skip an archive that already
/// failed its checks.
fn decide_artifact(context: &Context, artifact: &Artifact) -> Decision {
    let install = &context.install;
    match decide(context.device_build(), artifact.build, install.is_pinned(), &install.bad_builds()) {
        Decision::Install if install.failed_before(artifact.build, &artifact.sha256) => Decision::Failed,
        decision => decision,
    }
}

/// `update check`: what `apply` would do, changing nothing.
pub fn check(context: &Context) -> Result<Outcome> {
    let (_, manifest) = context.fetch_manifest()?;
    let artifact = platform_artifact(context, &manifest)?;
    Ok(match decide_artifact(context, artifact) {
        Decision::Install => Outcome::WouldInstall(artifact.build),
        decision => Outcome::Skipped(decision, context.device_build(), artifact.build),
    })
}

/// `update apply`: roll back a crash-looping build, else install the manifest's build if it
/// is newer. Failures and "this device is behind" go to `update.log`.
pub fn apply(context: &Context) -> Result<Outcome> {
    let result = apply_inner(context);
    match &result {
        Ok(outcome @ Outcome::Skipped(Decision::Pinned | Decision::Bad | Decision::Failed, _, _)) => {
            context.install.log(&format!("this device is behind: {outcome}"));
        }
        Ok(Outcome::Busy | Outcome::Skipped(..)) => {}
        Ok(outcome) => context.install.log(&outcome.to_string()),
        Err(error) => context.install.log(&format!("apply failed: {error}")),
    }
    result
}

fn apply_inner(context: &Context) -> Result<Outcome> {
    let Some(_lock) = context.install.try_lock()? else { return Ok(Outcome::Busy) };
    context.install.recover();
    if let Some(rolled) = roll_back_crash_loop_locked(&context.install)? {
        return Ok(rolled);
    }
    let (base, manifest) = context.fetch_manifest()?;
    let artifact = platform_artifact(context, &manifest)?;
    match decide_artifact(context, artifact) {
        Decision::Install => {}
        decision => return Ok(Outcome::Skipped(decision, context.device_build(), artifact.build)),
    }
    let build = artifact.build;
    let install = &context.install;
    let download = install.download_path(build);
    std::fs::create_dir_all(install.update_dir())?;
    let fetched = Client::new(&base, DOWNLOAD_TIMEOUT).download(
        &base.join(artifact.checked_path()?),
        &download,
        artifact.size,
        &artifact.sha256_bytes()?,
    );
    let staged = fetched.and_then(|()| {
        let staging = install.unpack(build, &download)?;
        if let Err(error) = install::self_test(&install.staged_exe(&staging), build) {
            let _ = install::remove_any(&staging);
            return Err(fetch::Rejected::error(error.to_string()));
        }
        Ok(staging)
    });
    let _ = install::remove_any(&download);
    let staged = match staged {
        Err(error) if error.is::<fetch::Rejected>() => {
            install.remember_failed(build, &artifact.sha256)?;
            return Err(error);
        }
        staged => staged?,
    };
    let running = context.running.filter(|_| install.runs_here());
    install.install(build, &staged, running)?;
    Ok(Outcome::Installed(build))
}

/// When the installed build crash-loops (see [`install::crash_loop`]), swaps back to the
/// previous build and marks it bad. The caller holds the update lock.
fn roll_back_crash_loop_locked(install: &Install) -> Result<Option<Outcome>> {
    let (Some(build), Some(installed_at)) = (install.installed_build(), install.record().installed_at) else {
        return Ok(None);
    };
    if !crash_loop(&install.starts(build), installed_at) || install.previous_build().is_none() {
        return Ok(None);
    }
    install.mark_bad(build)?;
    let (from, to) = install.roll_back()?;
    Ok(Some(Outcome::RolledBack(from, to)))
}

/// For `autostart-run`: records a start of `role` on the installed build, then rolls back
/// when that build crash-loops. Returns the build now current after a rollback (the caller
/// then restarts into it).
pub fn record_start(install: &Install, role: &str) -> Result<Option<u32>> {
    let Some(build) = install.installed_build() else { return Ok(None) };
    install.record_start(build, role, now())?;
    let Some(_lock) = install.try_lock()? else { return Ok(None) };
    install.recover();
    let rolled = roll_back_crash_loop_locked(install)?;
    Ok(rolled.map(|outcome| {
        install.log(&outcome.to_string());
        match outcome {
            Outcome::RolledBack(_, to) => to,
            _ => unreachable!("only a rollback is returned"),
        }
    }))
}

/// For `autostart-run`: records that `role`, running `build`, ended cleanly (quit, or a
/// restart into another build), so its starts before this are no crash loop.
pub fn record_exit(install: &Install, build: u32, role: &str) -> Result<()> {
    install.record_exit(build, role, now())
}

/// What the roles' "this device is behind" notice compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Behind {
    /// This device's build: the installed one when this binary runs from the install, else
    /// this binary's.
    pub device: u32,
    /// The newest build in the manifest for this platform.
    pub newest: u32,
    /// `apply` will not install `newest`: pinned, marked bad, or its archive failed before.
    pub blocked: bool,
}

/// Fetches the manifest (15 s at most) and compares. `None` for a developer build, or when
/// the manifest cannot be read or has no build for this platform (an offline device has
/// nothing to show).
pub fn behind(context: &Context) -> Option<Behind> {
    let running = context.running?;
    let install = &context.install;
    let device = if install.runs_here() { install.installed_build().unwrap_or(running) } else { running };
    let (_, manifest) = context
        .fetch_manifest()
        .inspect_err(|error| tracing::debug!(%error, "update: no manifest for the release check"))
        .ok()?;
    let artifact = manifest.platforms.get(&context.platform)?;
    let blocked = install.is_pinned()
        || install.bad_builds().contains(&artifact.build)
        || install.failed_before(artifact.build, &artifact.sha256);
    Some(Behind { device, newest: artifact.build, blocked })
}

/// `update rollback`: back to the previous build, and pinned there until `update resume`.
pub fn rollback(context: &Context) -> Result<(u32, u32)> {
    let _lock = context.install.try_lock()?.ok_or("another update is running; try again in a minute")?;
    context.install.recover();
    let (from, to) = context.install.roll_back()?;
    context.install.set_pinned(true)?;
    context.install.log(&format!("manual rollback from build {from} to build {to}; pinned"));
    Ok((from, to))
}

/// `update resume`: updates again after a manual rollback.
pub fn resume(context: &Context) -> Result<()> {
    context.install.set_pinned(false)?;
    context.install.log("resumed: updates are on");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_good_build_is_installed() {
        assert_eq!(decide(Some(412), 413, false, &[]), Decision::Install);
        assert_eq!(decide(Some(412), 412, false, &[]), Decision::UpToDate);
        assert_eq!(decide(Some(412), 411, false, &[]), Decision::Older);
        assert_eq!(decide(Some(412), 413, true, &[]), Decision::Pinned);
        assert_eq!(decide(Some(412), 413, false, &[413]), Decision::Bad);
        assert_eq!(decide(None, 1, false, &[]), Decision::Install);
    }
}
