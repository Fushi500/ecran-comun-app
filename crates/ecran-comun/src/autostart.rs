//! `ecran-comun autostart-run <host|station>`: a role started at login by the OS (a
//! systemd user unit, a LaunchAgent, a Windows Run entry; see `docs/updates.md`). Its roles
//! and the host arguments come from `device.toml` ([`ecran_comun::device`]).
//!
//! When the binary runs from the install ([`ecran_comun::install::this_install`]), each
//! start and each clean exit is counted for the crash-loop rollback, and the role restarts
//! when the installed build changes.
//!
//! Exit codes: 0 when the role was quit (or is off in `device.toml`), which the supervisor
//! leaves alone; [`UPDATE_EXIT`] when another build was installed (an update or a
//! rollback), and anything else on an error: the supervisor starts it again.

use std::path::PathBuf;
use std::time::Duration;

pub use ecran_comun::install::UPDATE_EXIT;
use ecran_comun::install::restart_into;
use ecran_comun::update::{self, install::Install};

/// How often a running role compares its build with the installed one.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// When a role first compares this device's build with the newest release (the network,
/// Tailscale above all, may not be up right after login), and how often after that.
const BEHIND_FIRST: Duration = Duration::from_secs(2 * 60);
const BEHIND_EVERY: Duration = Duration::from_secs(15 * 60);

/// The install this role runs from and the build it runs, when it runs from the install.
pub type Installed = Option<(Install, u32)>;

/// Counts this start of `role` on the installed build. Returns the build to restart into
/// at once: the build installed while this binary was starting, or the previous build after
/// the installed one crash-looped and was rolled back.
pub fn on_start(installed: &Installed, role: &str) -> Option<u32> {
    let (install, running) = installed.as_ref()?;
    if let Some(build) = restart_into(Some(*running), install.installed_build()) {
        tracing::info!("update: build {build} is installed; restarting into it");
        return Some(build);
    }
    match update::record_start(install, role) {
        Ok(Some(build)) => {
            tracing::warn!(
                "update: build {running} crash-looped; rolled back, restarting into build {build}"
            );
            Some(build)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "update: could not record this start");
            None
        }
    }
}

/// Records a clean exit of `role` (a quit, or a restart into another build): the starts
/// before it are no crash loop. Nothing is recorded when the binary does not run from the
/// install.
pub fn on_clean_exit(installed: &Installed, role: &str) {
    let Some((install, running)) = installed else { return };
    if let Err(error) = update::record_exit(install, *running, role) {
        tracing::warn!(%error, "update: could not record this exit");
    }
}

/// Starts the check: every minute, when the installed build is not this one, logs it,
/// records the clean exit of `role` (`restart` may end the process), calls `restart` once and
/// stops checking. Nothing is checked when the binary does not run from the install (a
/// developer build, a manual install).
pub fn watch_for_update(
    installed: Installed,
    role: &'static str,
    restart: impl FnOnce(u32) + Send + 'static,
) {
    let Some((install, running)) = installed else {
        tracing::info!("update: not running from the install, no check for a newer installed build");
        return;
    };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(CHECK_EVERY);
            if let Some(build) = restart_into(Some(running), install.installed_build()) {
                tracing::info!("update: restarting into build {build}");
                on_clean_exit(&Some((install, running)), role);
                restart(build);
                return;
            }
        }
    });
}

/// Starts the check that shows "this device is behind the newest release" once per change
/// (`ec_client::peers::record_behind`), as the peers' builds are shown. It runs on its own
/// thread: the manifest fetch blocks for up to 15 s. A device without an update URL has
/// nothing to compare. A process that cannot show a notice (a Windows host, which has no
/// tray) leaves the notice to the station.
pub fn watch_behind(state_dir: Option<PathBuf>) {
    let spawned = std::thread::Builder::new().name("update-behind".into()).spawn(move || {
        std::thread::sleep(BEHIND_FIRST);
        let mut last = None;
        loop {
            last = check_behind(state_dir.clone(), last).unwrap_or_else(|error| {
                tracing::warn!(%error, "update: could not compare this device's build with the release");
                None
            });
            std::thread::sleep(BEHIND_EVERY);
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "update: could not start the release check");
    }
}

/// Compares this device's build with the release and shows the notice when it is due.
/// Returns the (device build, newest build) this check saw, for the next check.
fn check_behind(
    state_dir: Option<PathBuf>,
    last: Option<(u32, u32)>,
) -> ecran_comun::Result<Option<(u32, u32)>> {
    if !ec_client::peers::can_show_notice() {
        return Ok(None);
    }
    let state_dir = match state_dir {
        Some(dir) => std::path::absolute(dir)?,
        None => crate::state::default_dir()?,
    };
    let context = update::Context::new(state_dir, None)?;
    if context.update_url()?.is_none() {
        return Ok(None);
    }
    let Some(behind) = update::behind(&context) else { return Ok(None) };
    if notice_due(&behind, last)
        && let Some(text) = ec_client::peers::record_behind(&context.state_dir, behind.device, behind.newest)?
    {
        tracing::info!("update: {text}");
        ec_client::peers::show_notice(&text);
    }
    Ok(Some((behind.device, behind.newest)))
}

/// Whether the "behind" notice may show now: at once when `apply` will not install the
/// newest build, else only when the check before saw the same builds (the updater may be
/// installing the newest build right now).
fn notice_due(behind: &update::Behind, last: Option<(u32, u32)>) -> bool {
    behind.blocked || last == Some((behind.device, behind.newest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_behind_notice_waits_for_a_second_check_unless_updates_are_blocked() {
        let waiting = update::Behind { device: 412, newest: 413, blocked: false };
        assert!(!notice_due(&waiting, None));
        assert!(!notice_due(&waiting, Some((411, 413))));
        assert!(notice_due(&waiting, Some((412, 413))));
        let blocked = update::Behind { blocked: true, ..waiting };
        assert!(notice_due(&blocked, None));
    }
}
