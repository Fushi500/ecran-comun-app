//! CPU priority of the host process on Linux: normal while a station watches it, the lowest
//! while nobody does, without root.
//!
//! `nice` cannot do this. A process cannot lower its own nice value again when
//! `RLIMIT_NICE` is 0, which is the default for a user. A cgroup can, once systemd hands the
//! user the process's own cgroup (`systemd-run --user --scope -p Delegate=yes`, see
//! `scripts/linux/run-host.sh`). The host then writes the `cpu.idle` knob of that cgroup:
//! 1 makes the whole cgroup compete like `SCHED_IDLE` against its sibling cgroups, 0 makes
//! it compete normally.
//!
//! The knob is on the cgroup that holds the host, not on a child of it. A child
//! cgroup only changes how the tasks inside the cgroup share what the cgroup gets;
//! against other cgroups the parent still competes at its normal weight.
//!
//! The knob changes every process in the cgroup, so it is used only when the host is alone
//! in it. Anything else leaves the priority the host was started with.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The knob of a cgroup that sets its CPU priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Knob {
    /// `cpu.idle`: 1 is `SCHED_IDLE` for the whole cgroup, 0 is normal.
    Idle,
    /// `cpu.weight` on kernels without `cpu.idle`: 1 is the lowest weight, 100 is the default.
    Weight,
}

impl Knob {
    fn file(self) -> &'static str {
        match self {
            Knob::Idle => "cpu.idle",
            Knob::Weight => "cpu.weight",
        }
    }

    fn value(self, active: bool) -> &'static str {
        match (self, active) {
            (Knob::Idle, true) => "0",
            (Knob::Idle, false) => "1",
            (Knob::Weight, true) => "100",
            (Knob::Weight, false) => "1",
        }
    }
}

/// The cgroup v2 path of a process from the text of `/proc/<pid>/cgroup` (`0::/some/path`).
/// A machine on cgroup v1 has no `0::` line.
fn cgroup_v2_path(proc_cgroup: &str) -> Option<&str> {
    let path = proc_cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    (path.starts_with('/') && !path.ends_with(" (deleted)")).then_some(path)
}

/// True when `cgroup.procs` lists `pid` and nothing else.
fn alone(procs: &str, pid: u32) -> bool {
    let mut listed = procs.split_whitespace();
    listed.next().is_some_and(|first| first.parse() == Ok(pid)) && listed.next().is_none()
}

/// The directory of a cgroup path below `root`, or `None` for the root cgroup itself and for
/// paths that climb out of `root`.
fn cgroup_dir(root: &Path, cgroup_path: &str) -> Option<PathBuf> {
    let relative = Path::new(cgroup_path).strip_prefix("/").ok()?;
    let plain = relative.components().all(|c| matches!(c, Component::Normal(_)));
    (plain && relative.components().next().is_some()).then(|| root.join(relative))
}

/// Switches the host process between normal and the lowest CPU priority.
#[derive(Debug)]
pub struct HostPriority {
    knob_path: PathBuf,
    knob: Knob,
    state: Mutex<Written>,
}

/// What was last written to the knob, so only changes are written and logged.
#[derive(Debug, Default)]
struct Written {
    active: Option<bool>,
    warned: bool,
}

impl HostPriority {
    /// Takes over the priority of this process's cgroup, or logs once why it cannot and
    /// returns `None`, which leaves the priority the process was started with.
    pub fn start() -> Option<Self> {
        let own = fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| format!("cannot read /proc/self/cgroup: {e}"))
            .and_then(|text| Self::open_at(Path::new(CGROUP_ROOT), &text, std::process::id()));
        match own {
            Ok(priority) => Some(priority),
            Err(why) => {
                tracing::info!(
                    "host priority: unchanged ({why}); start the host with scripts/linux/run-host.sh to \
                     have it follow the watchers"
                );
                None
            }
        }
    }

    fn open_at(root: &Path, proc_cgroup: &str, pid: u32) -> Result<Self, String> {
        let path = cgroup_v2_path(proc_cgroup).ok_or("no cgroup v2")?;
        let dir = cgroup_dir(root, path).ok_or_else(|| format!("{path} is not a cgroup of its own"))?;
        let procs = fs::read_to_string(dir.join("cgroup.procs"))
            .map_err(|e| format!("cannot read the processes of {path}: {e}"))?;
        if !alone(&procs, pid) {
            return Err(format!("{path} holds other processes"));
        }
        for knob in [Knob::Idle, Knob::Weight] {
            let knob_path = dir.join(knob.file());
            if OpenOptions::new().write(true).open(&knob_path).is_ok() {
                return Ok(Self { knob_path, knob, state: Mutex::new(Written::default()) });
            }
        }
        Err(format!("{path} is not delegated: its cpu knobs are not writable"))
    }

    /// Normal priority while `active`, the lowest otherwise. Logs each change.
    pub fn set_active(&self, active: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.active == Some(active) {
            return;
        }
        let written = OpenOptions::new()
            .write(true)
            .open(&self.knob_path)
            .and_then(|mut file| file.write_all(self.knob.value(active).as_bytes()));
        match written {
            Ok(()) => {
                state.active = Some(active);
                if active {
                    tracing::info!("host priority: active (a station watches)");
                } else {
                    tracing::info!("host priority: idle (nobody watches)");
                }
            }
            // The state stays as it was, so the next change tries again; the first failure is
            // logged, whenever it happens, and later ones are not.
            Err(e) => {
                if !state.warned {
                    state.warned = true;
                    tracing::warn!("host priority: cannot write {}: {e}", self.knob_path.display());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNDER_SYSTEMD: &str =
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/ecran-comun-host-7.scope\n";

    #[test]
    fn the_cgroup_v2_line_is_found() {
        assert_eq!(
            cgroup_v2_path(UNDER_SYSTEMD),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice/ecran-comun-host-7.scope")
        );
        assert_eq!(cgroup_v2_path("12:cpu:/a\n0::/b/c\n"), Some("/b/c"));
        assert_eq!(cgroup_v2_path("12:cpu:/a\n1:name=systemd:/b\n"), None, "cgroup v1");
        assert_eq!(cgroup_v2_path("0::/gone (deleted)\n"), None);
        assert_eq!(cgroup_v2_path("0::relative\n"), None);
        assert_eq!(cgroup_v2_path(""), None);
    }

    #[test]
    fn only_a_cgroup_with_just_this_process_qualifies() {
        assert!(alone("42\n", 42));
        assert!(!alone("", 42));
        assert!(!alone("41\n", 42));
        assert!(!alone("42\n43\n", 42));
        assert!(!alone("41\n42\n", 42));
    }

    #[test]
    fn the_root_cgroup_and_paths_that_climb_out_are_refused() {
        let root = Path::new("/sys/fs/cgroup");
        assert_eq!(cgroup_dir(root, "/a/b.scope"), Some(root.join("a/b.scope")));
        assert_eq!(cgroup_dir(root, "/"), None);
        assert_eq!(cgroup_dir(root, "/a/../../etc"), None);
    }

    #[test]
    fn the_knob_values_are_idle_one_and_active_zero() {
        assert_eq!(
            (Knob::Idle.file(), Knob::Idle.value(false), Knob::Idle.value(true)),
            ("cpu.idle", "1", "0")
        );
        assert_eq!(
            (Knob::Weight.file(), Knob::Weight.value(false), Knob::Weight.value(true)),
            ("cpu.weight", "1", "100")
        );
    }

    /// A directory standing in for a delegated cgroup.
    fn fake_cgroup(procs: &str, knobs: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("user.slice/ecran-comun-host-7.scope");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cgroup.procs"), procs).unwrap();
        for knob in knobs {
            fs::write(dir.join(knob), "0").unwrap();
        }
        root
    }

    const FAKE: &str = "0::/user.slice/ecran-comun-host-7.scope\n";

    fn knob_text(root: &Path, knob: &str) -> String {
        fs::read_to_string(root.join("user.slice/ecran-comun-host-7.scope").join(knob)).unwrap()
    }

    #[test]
    fn a_delegated_cgroup_follows_the_watchers() {
        let root = fake_cgroup("7\n", &["cpu.idle", "cpu.weight"]);
        let priority = HostPriority::open_at(root.path(), FAKE, 7).unwrap();
        priority.set_active(false);
        assert_eq!(knob_text(root.path(), "cpu.idle"), "1");
        priority.set_active(true);
        assert_eq!(knob_text(root.path(), "cpu.idle"), "0");
        assert_eq!(knob_text(root.path(), "cpu.weight"), "0", "the weight is left alone");
    }

    #[test]
    fn without_cpu_idle_the_weight_is_used() {
        let root = fake_cgroup("7\n", &["cpu.weight"]);
        let priority = HostPriority::open_at(root.path(), FAKE, 7).unwrap();
        priority.set_active(false);
        assert_eq!(knob_text(root.path(), "cpu.weight"), "1");
        priority.set_active(true);
        assert_eq!(knob_text(root.path(), "cpu.weight"), "100");
    }

    #[test]
    fn a_shared_or_undelegated_cgroup_is_left_alone() {
        let shared = fake_cgroup("7\n8\n", &["cpu.idle"]);
        assert!(HostPriority::open_at(shared.path(), FAKE, 7).unwrap_err().contains("other processes"));
        let no_knobs = fake_cgroup("7\n", &[]);
        assert!(HostPriority::open_at(no_knobs.path(), FAKE, 7).unwrap_err().contains("not delegated"));
        let missing = tempfile::tempdir().unwrap();
        assert!(HostPriority::open_at(missing.path(), FAKE, 7).is_err());
        assert!(HostPriority::open_at(missing.path(), "12:cpu:/a\n", 7).is_err());
    }
}
