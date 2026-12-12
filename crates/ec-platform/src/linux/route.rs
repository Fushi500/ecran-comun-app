//! Keeps the host's own speakers silent while a station listens (PulseAudio and PipeWire).
//!
//! While the audio stream runs, a null sink becomes the default sink, every playing stream
//! moves to it and the host records its monitor. Muting the real sink would also silence its
//! monitor, so the sound has to be diverted instead. The routing found at the start is written
//! to `audio-restore.json` before anything changes, a detached guard process puts it back if
//! the host dies, and a host that finds the file at startup restores first.
//!
//! The null-sink arguments (rate, format, channel map, device description) follow Sunshine
//! (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/linux/audio.cpp (`to_string`, `load_null`, `unload_null`)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Differences: one stereo sink instead of three layouts, driven with `pactl` instead of the
//! Pulse API; the sink also becomes the default and moves the playing streams, which Sunshine
//! leaves to its users; every change is recorded in a restore file that a guard process and
//! the next host start can replay.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, PidfdFlags, getppid, pidfd_open};
use serde_json::{Value, json};

pub const NULL_SINK: &str = "ecran_comun_capture";
pub const MONITOR: &str = "ecran_comun_capture.monitor";
const DESCRIPTION: &str = "Ecran comun (station)";
pub const RESTORE_FILE: &str = "audio-restore.json";
const LOCK_FILE: &str = "audio-restore.lock";
const ARMED_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the guard looks at the host and at the restore file.
const GUARD_POLL: Duration = Duration::from_millis(200);
/// The guard's restore tries this often, this far apart, before it gives up (the next host start
/// still retries from the file).
const GUARD_RETRIES: u32 = 30;
const GUARD_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Runs one `pactl` command and returns its standard output.
pub trait Pactl {
    fn run(&self, args: &[&str]) -> Result<String, String>;
    /// Runs `pw-metadata`, which holds the default-sink setting that `pactl` cannot unset.
    fn metadata(&self, args: &[&str]) -> Result<String, String>;
}

pub struct RealPactl;

impl Pactl for RealPactl {
    fn run(&self, args: &[&str]) -> Result<String, String> {
        run_program("pactl", args)
    }

    fn metadata(&self, args: &[&str]) -> Result<String, String> {
        run_program("pw-metadata", args)
    }
}

fn run_program(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{program} {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let message = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} {}: {}", args.join(" "), message.trim()))
    }
}

/// A stream that engaging moved, and the sink it played on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    pub id: u32,
    pub from: String,
}

/// The routing found before anything changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub host_pid: u32,
    /// Start time of the host (clock ticks since boot), so a reused pid is not mistaken for it.
    pub host_start: u64,
    /// Names the lease that wrote the file. Its guard and its restore touch only a file that
    /// carries this token, so a guard left over from an earlier lease never undoes a later one.
    pub token: String,
    pub default_sink: String,
    /// True when the user had chosen a default sink (PipeWire's `default.configured.audio.sink`
    /// existed); false when PipeWire picked one itself and restoring must not pin it.
    pub pinned: bool,
    /// Module index of the null sink, unknown while the file is written before the load.
    pub module: Option<u32>,
    pub moved: Vec<Moved>,
}

impl Saved {
    fn to_json(&self) -> String {
        let moved: Vec<Value> = self.moved.iter().map(|m| json!({ "id": m.id, "from": m.from })).collect();
        let value = json!({
            "version": 1,
            "host_pid": self.host_pid,
            "host_start": self.host_start,
            "token": self.token,
            "default_sink": self.default_sink,
            "pinned": self.pinned,
            "module": self.module,
            "moved": moved,
        });
        let mut text = serde_json::to_string_pretty(&value).expect("a JSON value serializes");
        text.push('\n');
        text
    }

    fn from_json(text: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
        let number = |key: &str| value[key].as_u64().ok_or_else(|| format!("restore file: bad {key}"));
        let moved = value["moved"]
            .as_array()
            .ok_or("restore file: bad moved")?
            .iter()
            .map(|m| {
                Ok(Moved {
                    id: u32::try_from(m["id"].as_u64().ok_or("restore file: bad stream id")?)
                        .map_err(|e| e.to_string())?,
                    from: m["from"].as_str().ok_or("restore file: bad stream sink")?.to_owned(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            host_pid: u32::try_from(number("host_pid")?).map_err(|e| e.to_string())?,
            host_start: number("host_start")?,
            token: value["token"].as_str().ok_or("restore file: bad token")?.to_owned(),
            default_sink: value["default_sink"].as_str().ok_or("restore file: bad default_sink")?.to_owned(),
            pinned: value["pinned"].as_bool().ok_or("restore file: bad pinned")?,
            module: value["module"].as_u64().map(u32::try_from).transpose().map_err(|e| e.to_string())?,
            moved,
        })
    }
}

fn restore_path(dir: &Path) -> PathBuf {
    dir.join(RESTORE_FILE)
}

/// Writes through a temporary file so a reader never sees half a file.
fn write_saved(path: &Path, saved: &Saved) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let temp = path.with_extension("json.tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| format!("write {}: {e}", temp.display()))?;
    file.write_all(saved.to_json().as_bytes()).and_then(|()| file.sync_all()).map_err(|e| e.to_string())?;
    fs::rename(&temp, path).map_err(|e| format!("write {}: {e}", path.display()))
}

fn read_saved(path: &Path) -> Result<Option<Saved>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Saved::from_json(&text).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read {}: {error}", path.display())),
    }
}

/// Serializes engage and restore between the host and its guard.
fn lock(dir: &Path) -> Result<fs::File, String> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .map_err(|e| format!("open the audio lock: {e}"))?;
    flock(&file, FlockOperation::LockExclusive).map_err(|e| format!("lock the audio routing: {e}"))?;
    Ok(file)
}

/// State letter (field 3) and start time in clock ticks (field 22) of `/proc/<pid>/stat`.
fn proc_stat(pid: u32) -> Option<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses; everything after the last ')' is fixed.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    Some((state, fields.nth(18)?.parse().ok()?))
}

/// Start time of a process in clock ticks.
fn start_time(pid: u32) -> Option<u64> {
    proc_stat(pid).map(|(_, start)| start)
}

/// True while the process that wrote `saved` is still the same running process. A zombie (an
/// exited process nobody has reaped yet) is gone for this purpose.
fn host_alive(saved: &Saved) -> bool {
    proc_stat(saved.host_pid)
        .is_some_and(|(state, start)| start == saved.host_start && !matches!(state, 'Z' | 'X' | 'x'))
}

/// A token no other lease has: the host's pid and the clock tell hosts apart, a counter tells
/// leases of one host apart.
fn new_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{:x}-{nanos:x}-{:x}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed))
}

struct Sink {
    index: u32,
    name: String,
}

/// Columns of `pactl list short ...` are separated by tabs.
fn rows(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines().map(|line| line.split('\t').collect::<Vec<_>>()).filter(|row| row.len() >= 2)
}

fn sinks(pactl: &dyn Pactl) -> Result<Vec<Sink>, String> {
    Ok(rows(&pactl.run(&["list", "short", "sinks"])?)
        .filter_map(|row| Some(Sink { index: row[0].parse().ok()?, name: row[1].to_owned() }))
        .collect())
}

/// Stream id and sink index of every playing stream.
fn sink_inputs(pactl: &dyn Pactl) -> Result<Vec<(u32, u32)>, String> {
    Ok(rows(&pactl.run(&["list", "short", "sink-inputs"])?)
        .filter_map(|row| Some((row[0].parse().ok()?, row[1].parse().ok()?)))
        .collect())
}

fn default_sink(pactl: &dyn Pactl) -> Result<String, String> {
    Ok(pactl.run(&["get-default-sink"])?.trim().to_owned())
}

const CONFIGURED_KEY: &str = "default.configured.audio.sink";

/// Whether the user chose a default sink. Without `pw-metadata` (plain PulseAudio) the answer
/// is yes, which restores by setting the default and is the right thing there.
fn default_is_pinned(pactl: &dyn Pactl) -> bool {
    pactl.metadata(&["-n", "default", "0", CONFIGURED_KEY]).map_or(true, |out| out.contains(CONFIGURED_KEY))
}

/// Module indexes of every null sink of ours, found by name so a half-written file still works.
fn null_modules(pactl: &dyn Pactl) -> Result<Vec<u32>, String> {
    let wanted = format!("sink_name={NULL_SINK}");
    Ok(rows(&pactl.run(&["list", "short", "modules"])?)
        .filter(|row| row[1] == "module-null-sink" && row.get(2).is_some_and(|args| args.contains(&wanted)))
        .filter_map(|row| row[0].parse().ok())
        .collect())
}

/// Moves every stream that is not on the null sink yet and records where it came from.
fn divert_streams(pactl: &dyn Pactl, saved: &mut Saved) -> Result<(), String> {
    let all = sinks(pactl)?;
    let Some(null) = all.iter().find(|s| s.name == NULL_SINK) else {
        return Err("null sink is missing".into());
    };
    for (id, sink) in sink_inputs(pactl)? {
        if sink == null.index {
            continue;
        }
        let from = all
            .iter()
            .find(|s| s.index == sink)
            .map_or_else(|| saved.default_sink.clone(), |s| s.name.clone());
        match pactl.run(&["move-sink-input", &id.to_string(), NULL_SINK]) {
            Ok(_) => {
                if !saved.moved.iter().any(|m| m.id == id) {
                    saved.moved.push(Moved { id, from });
                }
            }
            // The stream ended in the meantime.
            Err(error) => tracing::debug!(%error, id, "could not move a stream to the capture sink"),
        }
    }
    Ok(())
}

/// Puts the routing back from the restore file in `dir`, then deletes the file. Safe to run
/// twice and from the host and its guard at once; a missing file means there is nothing to do.
/// Returns true when it restored something. When a step that matters fails (a query, the default
/// sink, the unload) the file stays, so the guard and the next start try again.
pub fn restore(pactl: &dyn Pactl, dir: &Path) -> Result<bool, String> {
    let _lock = lock(dir)?;
    restore_locked(pactl, dir, None)
}

/// Like `restore`, but only for the file that carries `token`: a file written by a later lease
/// is not this lease's to undo.
pub fn restore_owned(pactl: &dyn Pactl, dir: &Path, token: &str) -> Result<bool, String> {
    let _lock = lock(dir)?;
    restore_locked(pactl, dir, Some(token))
}

/// `restore` with the directory lock already held by the caller.
fn restore_locked(pactl: &dyn Pactl, dir: &Path, token: Option<&str>) -> Result<bool, String> {
    let path = restore_path(dir);
    let Some(saved) = read_saved(&path)? else { return Ok(false) };
    if token.is_some_and(|token| token != saved.token) {
        return Ok(false);
    }
    // Moving a stream back can fail because the stream ended; everything else must succeed
    // before the file may go.
    let mut problems = Vec::new();
    let mut note = |step: &str, result: Result<String, String>| {
        if let Err(error) = result {
            problems.push(format!("{step}: {error}"));
        }
    };
    let all = sinks(pactl)?;
    let null_index = all.iter().find(|s| s.name == NULL_SINK).map(|s| s.index);
    let exists = |name: &str| all.iter().any(|s| s.name == name);
    // The default goes back only while it is still ours: the user may have chosen another
    // output while the station was watching.
    if default_sink(pactl)? == NULL_SINK && exists(&saved.default_sink) {
        note("set the default sink", pactl.run(&["set-default-sink", &saved.default_sink]));
    }
    if let Some(null) = null_index {
        for (id, _) in sink_inputs(pactl)?.into_iter().filter(|(_, sink)| *sink == null) {
            let target = saved
                .moved
                .iter()
                .find(|m| m.id == id && exists(&m.from))
                .map_or(saved.default_sink.as_str(), |m| m.from.as_str());
            if exists(target)
                && let Err(error) = pactl.run(&["move-sink-input", &id.to_string(), target])
            {
                tracing::debug!(%error, id, "could not move a stream back");
            }
        }
    }
    let mut modules = null_modules(pactl)?;
    if let Some(module) = saved.module
        && !modules.contains(&module)
        && null_index.is_some()
    {
        modules.push(module);
    }
    for module in modules {
        note("unload the capture sink", pactl.run(&["unload-module", &module.to_string()]));
    }
    // Back to PipeWire's own choice when the user never made one.
    if !saved.pinned && default_sink(pactl)? == saved.default_sink {
        note("clear the configured default", pactl.metadata(&["-n", "default", "-d", "0", CONFIGURED_KEY]));
    }
    if !problems.is_empty() {
        return Err(format!("host speakers not restored yet: {}", problems.join("; ")));
    }
    fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
    tracing::info!(default = saved.default_sink, streams = saved.moved.len(), "host speakers restored");
    Ok(true)
}

/// Restores a routing that a host and its guard both left behind. Leaves it alone while its
/// host still runs.
pub fn recover(pactl: &dyn Pactl, dir: &Path) {
    // The lock keeps the check and the restore together: a live host cannot write its file
    // between the two.
    let _lock = match lock(dir) {
        Ok(lock) => lock,
        Err(error) => {
            tracing::warn!(%error, "could not look for an audio routing left by an earlier host");
            return;
        }
    };
    match read_saved(&restore_path(dir)) {
        Ok(Some(saved)) if saved.host_pid != std::process::id() && host_alive(&saved) => {}
        Ok(Some(_)) => {
            if let Err(error) = restore_locked(pactl, dir, None) {
                tracing::warn!(%error, "could not restore the audio routing left by an earlier host");
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "unreadable audio restore file"),
    }
}

/// A host's routing: the guard that watches it and the token that names it.
#[derive(Debug)]
struct Engaged {
    guard: Child,
    token: String,
}

/// Why engaging failed. `guard` is the guard of a routing that could not be undone either: it
/// has to keep running, because it is what retries after the host exits. `token` names that
/// routing, so the host can retry the restore itself while it keeps running.
#[derive(Debug)]
struct EngageError {
    message: String,
    guard: Option<Child>,
    token: Option<String>,
}

impl From<String> for EngageError {
    fn from(message: String) -> Self {
        Self { message, guard: None, token: None }
    }
}

impl From<&str> for EngageError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

/// Sends the host's sound to the capture sink. The file and the guard exist before the first
/// change; any failure after the file was written restores before it returns.
fn engage(
    pactl: &dyn Pactl,
    dir: &Path,
    spawn_guard: impl FnOnce(u32, &Path, &str) -> Result<Child, String>,
) -> Result<Engaged, EngageError> {
    recover(pactl, dir);
    let _lock = lock(dir)?;
    let path = restore_path(dir);
    if let Some(saved) = read_saved(&path)? {
        return Err(format!("host {} still routes the audio", saved.host_pid).into());
    }
    let current = default_sink(pactl)?;
    if current.is_empty() || current == NULL_SINK {
        return Err(format!("no real default sink to restore (found {current:?})").into());
    }
    let pid = std::process::id();
    let mut saved = Saved {
        pinned: default_is_pinned(pactl),
        host_pid: pid,
        host_start: start_time(pid).ok_or("cannot read the host start time")?,
        token: new_token(),
        default_sink: current,
        module: None,
        moved: Vec::new(),
    };
    // Streams already playing; the ones that start meanwhile follow the new default.
    let all = sinks(pactl)?;
    for (id, sink) in sink_inputs(pactl)? {
        if let Some(from) = all.iter().find(|s| s.index == sink) {
            saved.moved.push(Moved { id, from: from.name.clone() });
        }
    }
    write_saved(&path, &saved)?;
    let mut guard = match spawn_guard(pid, &path, &saved.token) {
        Ok(child) => child,
        Err(error) => {
            let _ = fs::remove_file(&path);
            return Err(error.into());
        }
    };
    let result = (|| {
        let description = format!("sink_properties=device.description=\"{DESCRIPTION}\"");
        let module = pactl.run(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={NULL_SINK}"),
            "rate=48000",
            "format=float",
            "channels=2",
            "channel_map=front-left,front-right",
            &description,
        ])?;
        saved.module = module.trim().parse().ok();
        write_saved(&path, &saved)?;
        pactl.run(&["set-default-sink", NULL_SINK])?;
        divert_streams(pactl, &mut saved)?;
        write_saved(&path, &saved)
    })();
    match result {
        Ok(()) => {
            tracing::info!(
                from = saved.default_sink,
                to = NULL_SINK,
                streams = saved.moved.len(),
                "host speakers silent while the station listens"
            );
            Ok(Engaged { guard, token: saved.token })
        }
        Err(error) => match restore_locked(pactl, dir, Some(&saved.token)) {
            Ok(_) => {
                let _ = guard.kill();
                let _ = guard.wait();
                Err(error.into())
            }
            // The routing is still ours: the guard stays for a host that exits, and the caller
            // retries while the host runs.
            Err(restore_error) => Err(EngageError {
                message: format!("{error}; {restore_error}"),
                guard: Some(guard),
                token: Some(saved.token),
            }),
        },
    }
}

struct Active {
    users: usize,
    /// The guard of the current routing, or of one that could not be undone yet.
    guard: Option<Child>,
    token: String,
}

static ACTIVE: Mutex<Active> = Mutex::new(Active { users: 0, guard: None, token: String::new() });

/// Stops a guard and collects it so it does not stay a zombie.
fn stop_guard(mut guard: Child) {
    let _ = guard.kill();
    let _ = guard.wait();
}

/// How a host-side restore retry ended.
#[derive(Debug, PartialEq, Eq)]
enum Retried {
    /// The routing is back (or already gone) and the lease's guard was stopped.
    Restored,
    /// A newer lease owns the routing now: nothing here is this retry's to touch.
    Superseded,
    /// Every try failed; the guard and the next host start still retry from the file.
    GaveUp,
}

/// Retries the restore of the routing named by `token` while the host keeps running, because the
/// guard acts only after the host exits. Waits `delay` before each try. Looks at `active` under its
/// lock, so a newer lease (another token, or users again) stops it before it touches anything, and
/// reaps the guard only for the lease that is still the current one.
fn retry_restore(
    active: &Mutex<Active>,
    pactl: &dyn Pactl,
    dir: &Path,
    token: &str,
    attempts: u32,
    delay: Duration,
) -> Retried {
    for attempt in 0..attempts {
        std::thread::sleep(delay);
        let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
        if active.token != token || active.users > 0 {
            return Retried::Superseded;
        }
        match restore_owned(pactl, dir, token) {
            Ok(_) => {
                if let Some(guard) = active.guard.take() {
                    stop_guard(guard);
                }
                return Retried::Restored;
            }
            Err(error) => tracing::warn!(%error, attempt, "could not restore the host speakers yet"),
        }
    }
    Retried::GaveUp
}

/// Starts the host-side retry of a restore that failed, on its own thread.
fn spawn_retry(dir: &Path, token: String) {
    let dir = dir.to_owned();
    let started = std::thread::Builder::new().name("audio-restore-retry".into()).spawn(move || {
        match retry_restore(&ACTIVE, &RealPactl, &dir, &token, GUARD_RETRIES, GUARD_RETRY_DELAY) {
            Retried::GaveUp => tracing::warn!("the host speakers are still not restored"),
            Retried::Restored | Retried::Superseded => {}
        }
    });
    if let Err(error) = started {
        tracing::warn!(%error, "could not start the restore retry");
    }
}

/// Keeps the host's speakers silent while it lives; the routing comes back when the last one
/// drops. Two overlapping audio streams share one routing.
pub struct Lease {
    dir: PathBuf,
}

impl Lease {
    /// None when the routing could not be set up: the stream then plays on the host as before.
    pub fn acquire(dir: &Path) -> Option<Self> {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if active.users == 0 {
            match engage(&RealPactl, dir, spawn_guard) {
                Ok(engaged) => {
                    // A guard kept for an earlier routing has nothing left to retry.
                    if let Some(old) = active.guard.replace(engaged.guard) {
                        stop_guard(old);
                    }
                    active.token = engaged.token;
                }
                Err(error) => {
                    tracing::warn!(error = %error.message, "host speakers stay on: could not divert the audio");
                    if let Some(kept) = error.guard
                        && let Some(old) = active.guard.replace(kept)
                    {
                        stop_guard(old);
                    }
                    // The routing that could not be undone is the current one: the host retries
                    // its restore while it runs, and no lease will ever drop to do it.
                    if let Some(token) = error.token {
                        active.token.clone_from(&token);
                        spawn_retry(dir, token);
                    }
                    return None;
                }
            }
        }
        active.users += 1;
        Some(Self { dir: dir.to_owned() })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        active.users -= 1;
        if active.users > 0 {
            return;
        }
        match restore_owned(&RealPactl, &self.dir, &active.token) {
            // Restored: this lease's guard has nothing left to do. Stopping it here keeps a
            // guard from piling up per handoff while the next lease recreates the file.
            Ok(_) => {
                if let Some(guard) = active.guard.take() {
                    stop_guard(guard);
                }
            }
            // The guard stays for a host that exits; the host retries while it runs.
            Err(error) => {
                tracing::warn!(%error, "could not restore the host speakers; retrying");
                spawn_retry(&self.dir, active.token.clone());
            }
        }
    }
}

/// Starts `ecran-comun dev audio-guard` detached in its own process group and waits until
/// it watches the host.
fn spawn_guard(pid: u32, file: &Path, token: &str) -> Result<Child, String> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| format!("find the host program: {e}"))?;
    let mut child = Command::new(exe)
        .args(["dev", "audio-guard", "--pid", &pid.to_string(), "--token", token, "--state"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("start the audio guard: {e}"))?;
    let stdout = child.stdout.take().ok_or("audio guard has no output")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = tx.send(BufReader::new(stdout).read_line(&mut line).map(|_| line));
    });
    match rx.recv_timeout(ARMED_TIMEOUT) {
        Ok(Ok(line)) if line.trim() == "armed" => Ok(child),
        other => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("audio guard did not arm: {other:?}"))
        }
    }
}

/// What the guard sees of the host.
pub enum Watch {
    Alive(OwnedFd),
    Dead,
}

/// Starts watching `host_pid`. The guard is the host's child, so a different parent means the
/// host is already gone; a pidfd then follows the exact process, immune to pid reuse.
pub fn watch_host(host_pid: u32) -> Watch {
    let Some(pid) = i32::try_from(host_pid).ok().and_then(Pid::from_raw) else { return Watch::Dead };
    if getppid() != Some(pid) {
        return Watch::Dead;
    }
    match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => Watch::Alive(fd),
        Err(_) => Watch::Dead,
    }
}

/// The guard's start: checks that the restore file is the one it was started for and that the
/// host it names is its running parent. The guard prints "armed" only after this succeeds, and
/// the host refuses to engage when it never does. Reads without the lock, because the host holds
/// it while it waits for "armed".
pub fn guard_arm(host_pid: u32, token: &str, file: &Path) -> Result<Watch, String> {
    let saved = read_saved(file)?.ok_or("the restore file is gone")?;
    if saved.token != token || saved.host_pid != host_pid {
        return Err("the restore file belongs to another lease".into());
    }
    let watch = watch_host(host_pid);
    if matches!(watch, Watch::Dead) || !host_alive(&saved) {
        return Err(format!("host {host_pid} is not running"));
    }
    Ok(watch)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Gone {
    /// The host exited without restoring.
    Host,
    /// The restore file was removed or replaced by another lease: nothing left for this guard.
    File,
}

/// Blocks until the host exits or the restore file stops carrying `token`.
pub fn wait_for_host(watch: &Watch, file: &Path, token: &str) -> Gone {
    let Watch::Alive(fd) = watch else { return Gone::Host };
    loop {
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        let timeout = rustix::event::Timespec { tv_sec: 0, tv_nsec: GUARD_POLL.subsec_nanos().into() };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => {}
            Ok(_) | Err(_) => return Gone::Host,
        }
        // An unreadable file is not a vanished one: keep watching.
        match read_saved(file) {
            Ok(None) => return Gone::File,
            Ok(Some(saved)) if saved.token != token => return Gone::File,
            _ => {}
        }
    }
}

/// The guard's restore: tries again while the file is still this lease's, so a pipewire-pulse
/// that is briefly unreachable does not leave the speakers silent.
pub fn guard_restore(pactl: &dyn Pactl, dir: &Path, token: &str) -> Result<(), String> {
    guard_restore_with(pactl, dir, token, GUARD_RETRIES, GUARD_RETRY_DELAY)
}

fn guard_restore_with(
    pactl: &dyn Pactl,
    dir: &Path,
    token: &str,
    attempts: u32,
    delay: Duration,
) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..attempts {
        match restore_owned(pactl, dir, token) {
            Ok(_) => return Ok(()),
            Err(error) => {
                tracing::warn!(%error, attempt, "audio guard: could not restore the host speakers yet");
                last = error;
            }
        }
        std::thread::sleep(delay);
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// A tiny model of a Pulse server: sinks, streams, the default and loaded modules.
    struct Fake(RefCell<Server>);

    struct Server {
        sinks: Vec<(u32, String)>,
        inputs: Vec<(u32, u32)>,
        default: String,
        /// `default.configured.audio.sink`
        configured: Option<String>,
        modules: Vec<(u32, &'static str, String)>,
        next: u32,
        commands: Vec<String>,
        /// Commands starting with one of these fail, like a server that is briefly unreachable.
        fail: Vec<&'static str>,
        /// When set, only this many failing calls fail; after that the server answers again.
        fail_budget: Option<u32>,
    }

    impl Fake {
        fn new(inputs: &[(u32, u32)]) -> Self {
            Self::with_configured(inputs, None)
        }

        fn with_configured(inputs: &[(u32, u32)], configured: Option<&str>) -> Self {
            Self(RefCell::new(Server {
                configured: configured.map(str::to_owned),
                sinks: vec![(10, "speakers".into()), (11, "hdmi".into())],
                inputs: inputs.to_vec(),
                default: "speakers".into(),
                modules: vec![(3, "module-other", String::new())],
                next: 40,
                commands: Vec::new(),
                fail: Vec::new(),
                fail_budget: None,
            }))
        }

        fn state(&self) -> (String, Vec<(u32, u32)>, usize) {
            let s = self.0.borrow();
            let mut inputs = s.inputs.clone();
            inputs.sort_unstable();
            (s.default.clone(), inputs, s.modules.len())
        }

        fn fail_on(&self, prefixes: &[&'static str]) {
            let mut s = self.0.borrow_mut();
            s.fail = prefixes.to_vec();
            s.fail_budget = None;
        }

        /// The next `times` commands that start with `prefix` fail, then the server answers.
        fn fail_times(&self, prefix: &'static str, times: u32) {
            let mut s = self.0.borrow_mut();
            s.fail = vec![prefix];
            s.fail_budget = Some(times);
        }

        fn configured(&self) -> Option<String> {
            self.0.borrow().configured.clone()
        }
    }

    impl Pactl for Fake {
        fn metadata(&self, args: &[&str]) -> Result<String, String> {
            let mut s = self.0.borrow_mut();
            match args {
                ["-n", "default", "0", CONFIGURED_KEY] => Ok(s
                    .configured
                    .as_ref()
                    .map(|name| format!("update: id:0 key:'{CONFIGURED_KEY}' value:'{name}'\n"))
                    .unwrap_or_default()),
                ["-n", "default", "-d", "0", CONFIGURED_KEY] => {
                    s.configured = None;
                    Ok(String::new())
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }

        fn run(&self, args: &[&str]) -> Result<String, String> {
            let mut s = self.0.borrow_mut();
            let line = args.join(" ");
            if s.fail.iter().any(|prefix| line.starts_with(prefix)) {
                match s.fail_budget {
                    Some(0) => {}
                    Some(left) => {
                        s.fail_budget = Some(left - 1);
                        return Err(format!("injected failure: {line}"));
                    }
                    None => return Err(format!("injected failure: {line}")),
                }
            }
            s.commands.push(line);
            let index = |s: &Server, name: &str| s.sinks.iter().find(|(_, n)| n == name).map(|(i, _)| *i);
            match args {
                ["get-default-sink"] => Ok(format!("{}\n", s.default)),
                ["set-default-sink", name] if index(&s, name).is_some() => {
                    s.default = (*name).to_owned();
                    s.configured = Some((*name).to_owned());
                    Ok(String::new())
                }
                ["list", "short", "sinks"] => Ok(s
                    .sinks
                    .iter()
                    .map(|(i, n)| format!("{i}\t{n}\tPipeWire\ts32le 2ch\tIDLE\n"))
                    .collect()),
                ["list", "short", "sink-inputs"] => {
                    Ok(s.inputs.iter().map(|(i, k)| format!("{i}\t{k}\t77\tPipeWire\tfloat\n")).collect())
                }
                ["list", "short", "modules"] => {
                    Ok(s.modules.iter().map(|(i, n, a)| format!("{i}\t{n}\t{a}\n")).collect())
                }
                ["load-module", "module-null-sink", rest @ ..] => {
                    let id = s.next;
                    s.next += 1;
                    s.modules.push((id, "module-null-sink", rest.join(" ")));
                    s.sinks.push((id + 100, NULL_SINK.into()));
                    Ok(format!("{id}\n"))
                }
                ["unload-module", id] => {
                    let id: u32 = id.parse().map_err(|_| "bad id".to_string())?;
                    let before = s.modules.len();
                    s.modules.retain(|(i, _, _)| *i != id);
                    if s.modules.len() == before {
                        return Err("no such module".into());
                    }
                    // Streams on the removed sink fall to the default, like PipeWire does.
                    s.sinks.retain(|(_, n)| n != NULL_SINK);
                    if s.default == NULL_SINK {
                        s.default = "speakers".into();
                    }
                    Ok(String::new())
                }
                ["move-sink-input", id, sink] => {
                    let id: u32 = id.parse().unwrap();
                    let target = index(&s, sink).ok_or("no such sink")?;
                    let stream = s.inputs.iter_mut().find(|(i, _)| *i == id).ok_or("no such stream")?;
                    stream.1 = target;
                    Ok(String::new())
                }
                other => Err(format!("unexpected {other:?}")),
            }
        }
    }

    fn dummy_guard(_: u32, _: &Path, _: &str) -> Result<Child, String> {
        Command::new("sleep").arg("30").spawn().map_err(|e| e.to_string())
    }

    #[test]
    fn restore_file_round_trips() {
        let saved = Saved {
            host_pid: 7,
            host_start: 99,
            token: "t-1".into(),
            default_sink: "alsa_output.pci-0000_0c_00.6.iec958-stereo".into(),
            pinned: false,
            module: Some(536870913),
            moved: vec![Moved { id: 4, from: "hdmi".into() }],
        };
        assert_eq!(Saved::from_json(&saved.to_json()), Ok(saved.clone()));
        let early = Saved { module: None, moved: vec![], ..saved };
        assert_eq!(Saved::from_json(&early.to_json()), Ok(early));
        assert!(Saved::from_json("{}").is_err());
    }

    #[test]
    fn engage_then_restore_leaves_the_routing_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10), (51, 11)]);
        let before = server.state();
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        let (default, inputs, modules) = server.state();
        assert_eq!(default, NULL_SINK);
        assert!(inputs.iter().all(|(_, sink)| *sink == 140), "{inputs:?}");
        assert_eq!(modules, before.2 + 1);
        let saved = read_saved(&restore_path(dir.path())).unwrap().unwrap();
        assert_eq!(saved.default_sink, "speakers");
        assert_eq!(saved.module, Some(40));
        assert_eq!(
            saved.moved,
            vec![Moved { id: 50, from: "speakers".into() }, Moved { id: 51, from: "hdmi".into() }]
        );

        assert!(restore(&server, dir.path()).unwrap());
        assert_eq!(server.state(), before, "streams return to the sinks they came from");
        assert!(!restore_path(dir.path()).exists());
        // Idempotent: nothing left to do, and nothing changes.
        let commands = server.0.borrow().commands.len();
        assert!(!restore(&server, dir.path()).unwrap());
        assert_eq!(server.0.borrow().commands.len(), commands);
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn a_file_written_before_the_module_loaded_still_restores() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        // The host crashed after load-module and before it learned the module index.
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        let mut saved = read_saved(&restore_path(dir.path())).unwrap().unwrap();
        saved.module = None;
        write_saved(&restore_path(dir.path()), &saved).unwrap();
        assert!(restore(&server, dir.path()).unwrap());
        assert_eq!(server.state(), before);
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn an_automatic_default_stays_automatic_and_a_chosen_one_stays_chosen() {
        for chosen in [None, Some("speakers")] {
            let dir = tempfile::tempdir().unwrap();
            let server = Fake::with_configured(&[(50, 10)], chosen);
            let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
            assert_eq!(server.configured().as_deref(), Some(NULL_SINK));
            restore(&server, dir.path()).unwrap();
            assert_eq!(server.configured().as_deref(), chosen);
            let _ = guard.kill();
            let _ = guard.wait();
        }
    }

    #[test]
    fn restore_keeps_a_default_the_user_chose_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        server.run(&["set-default-sink", "hdmi"]).unwrap();
        restore(&server, dir.path()).unwrap();
        assert_eq!(server.state().0, "hdmi");
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn a_failing_guard_leaves_everything_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        let error = engage(&server, dir.path(), |_, _, _| Err("no guard".into())).unwrap_err();
        assert_eq!(error.message, "no guard");
        assert_eq!(server.state(), before);
        assert!(!restore_path(dir.path()).exists());
        assert!(server.0.borrow().commands.iter().all(|c| !c.starts_with("load-module")));
    }

    #[test]
    fn recover_restores_a_dead_hosts_file_and_spares_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        let path = restore_path(dir.path());
        let saved = read_saved(&path).unwrap().unwrap();

        // A running process with the recorded start time is a live host.
        let mut live = Command::new("sleep").arg("30").spawn().unwrap();
        let alive =
            Saved { host_pid: live.id(), host_start: start_time(live.id()).unwrap(), ..saved.clone() };
        write_saved(&path, &alive).unwrap();
        recover(&server, dir.path());
        assert!(path.exists(), "a live host keeps its routing");
        let _ = live.kill();
        let _ = live.wait();

        // The same pid with another start time is a reused pid, so the host is dead.
        let dead = Saved { host_pid: 1, host_start: 1, ..saved };
        write_saved(&path, &dead).unwrap();
        recover(&server, dir.path());
        assert!(!path.exists());
        assert_eq!(server.state(), before);
        let _ = guard.kill();
        let _ = guard.wait();
    }

    /// Writes a restore file for the parent process, which is the one a guard of this test
    /// process may watch.
    fn parent_file(dir: &Path, token: &str) -> (PathBuf, u32) {
        let parent = std::os::unix::process::parent_id();
        let file = dir.join(RESTORE_FILE);
        let saved = Saved {
            host_pid: parent,
            host_start: start_time(parent).unwrap(),
            token: token.into(),
            default_sink: "speakers".into(),
            pinned: true,
            module: None,
            moved: vec![],
        };
        write_saved(&file, &saved).unwrap();
        (file, parent)
    }

    #[test]
    fn the_guard_notices_a_dead_host_and_a_removed_file() {
        let dir = tempfile::tempdir().unwrap();
        let (file, parent) = parent_file(dir.path(), "t-1");
        // Not our parent: the host is already gone.
        assert!(matches!(watch_host(1), Watch::Dead));
        assert_eq!(wait_for_host(&Watch::Dead, &file, "t-1"), Gone::Host);
        let watch = watch_host(parent);
        assert!(matches!(watch, Watch::Alive(_)));
        fs::remove_file(&file).unwrap();
        assert_eq!(wait_for_host(&watch, &file, "t-1"), Gone::File);
    }

    #[test]
    fn a_guard_leaves_when_another_lease_replaced_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (file, parent) = parent_file(dir.path(), "old");
        let watch = watch_host(parent);
        let writer = {
            let dir = dir.path().to_owned();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                parent_file(&dir, "new");
            })
        };
        assert_eq!(wait_for_host(&watch, &file, "old"), Gone::File);
        writer.join().unwrap();
        assert_eq!(read_saved(&file).unwrap().unwrap().token, "new", "the file is the new lease's");
    }

    #[test]
    fn a_guard_arms_only_for_its_own_file_and_a_running_host() {
        let dir = tempfile::tempdir().unwrap();
        let (file, parent) = parent_file(dir.path(), "mine");
        assert!(matches!(guard_arm(parent, "mine", &file), Ok(Watch::Alive(_))));
        assert!(guard_arm(parent, "other", &file).is_err(), "another lease's token");
        assert!(guard_arm(parent + 1, "mine", &file).is_err(), "another host's pid");
        // A host that is not the guard's parent cannot be watched.
        let stranger =
            Saved { host_pid: 1, host_start: start_time(1).unwrap(), ..read_saved(&file).unwrap().unwrap() };
        write_saved(&file, &stranger).unwrap();
        assert!(guard_arm(1, "mine", &file).is_err());
        fs::remove_file(&file).unwrap();
        assert!(guard_arm(parent, "mine", &file).is_err(), "a missing file is not armed");
    }

    #[test]
    fn restore_only_touches_the_file_of_its_own_lease() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        let token = read_saved(&restore_path(dir.path())).unwrap().unwrap().token;
        assert!(!restore_owned(&server, dir.path(), "an-earlier-lease").unwrap());
        assert!(restore_path(dir.path()).exists(), "another lease's file stays");
        assert_eq!(server.state().0, NULL_SINK);
        assert!(restore_owned(&server, dir.path(), &token).unwrap());
        assert_eq!(server.state(), before);
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn tokens_differ_between_leases() {
        let tokens: Vec<String> = (0..50).map(|_| new_token()).collect();
        let mut unique = tokens.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), tokens.len());
    }

    #[test]
    fn a_failed_query_or_step_keeps_the_file_and_the_next_try_finishes() {
        for failing in [
            "list short sinks",
            "list short sink-inputs",
            "list short modules",
            "get-default-sink",
            "unload-module",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let server = Fake::new(&[(50, 10)]);
            let before = server.state();
            let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
            server.fail_on(&[failing]);
            let error = restore(&server, dir.path()).unwrap_err();
            assert!(error.contains("injected") || error.contains("not restored"), "{failing}: {error}");
            assert!(restore_path(dir.path()).exists(), "{failing}: the file stays for a retry");
            server.fail_on(&[]);
            assert!(restore(&server, dir.path()).unwrap(), "{failing}");
            assert_eq!(server.state(), before, "{failing}");
            assert!(!restore_path(dir.path()).exists());
            let _ = guard.kill();
            let _ = guard.wait();
        }
    }

    #[test]
    fn a_failed_default_sink_restore_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        server.fail_on(&["set-default-sink"]);
        assert!(restore(&server, dir.path()).is_err());
        assert!(restore_path(dir.path()).exists());
        server.fail_on(&[]);
        assert!(restore(&server, dir.path()).unwrap());
        assert_eq!(server.state(), before);
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn the_guard_retries_until_the_server_answers() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let mut guard = engage(&server, dir.path(), dummy_guard).unwrap().guard;
        let token = read_saved(&restore_path(dir.path())).unwrap().unwrap().token;
        server.fail_on(&["list short sinks"]);
        assert!(guard_restore_with(&server, dir.path(), &token, 2, Duration::from_millis(1)).is_err());
        assert!(restore_path(dir.path()).exists());
        server.fail_on(&[]);
        assert!(guard_restore_with(&server, dir.path(), &token, 2, Duration::from_millis(1)).is_ok());
        assert!(!restore_path(dir.path()).exists());
        let _ = guard.kill();
        let _ = guard.wait();
    }

    #[test]
    fn a_failed_engage_whose_rollback_failed_hands_back_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        // The default switch fails, and so does the unload that the rollback needs.
        server.fail_on(&["set-default-sink", "unload-module"]);
        let error = engage(&server, dir.path(), dummy_guard).unwrap_err();
        let mut guard = error.guard.expect("the guard keeps running: it is what retries");
        assert!(restore_path(dir.path()).exists());
        let token = error.token.expect("the host needs the token to retry the restore itself");
        assert_eq!(token, read_saved(&restore_path(dir.path())).unwrap().unwrap().token);
        server.fail_on(&[]);
        assert!(restore(&server, dir.path()).unwrap());
        let _ = guard.kill();
        let _ = guard.wait();
    }

    fn active_for(guard: Child, token: &str) -> Mutex<Active> {
        Mutex::new(Active { users: 0, guard: Some(guard), token: token.into() })
    }

    #[test]
    fn a_running_host_retries_a_failed_restore_and_stops_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let before = server.state();
        let engaged = engage(&server, dir.path(), dummy_guard).unwrap();
        let active = active_for(engaged.guard, &engaged.token);
        // The lease's own restore fails, and so does the first retry; the second retry works.
        server.fail_times("list short sinks", 2);
        assert!(restore_owned(&server, dir.path(), &engaged.token).is_err());
        assert!(restore_path(dir.path()).exists());
        let outcome =
            retry_restore(&active, &server, dir.path(), &engaged.token, 3, Duration::from_millis(1));
        assert_eq!(outcome, Retried::Restored);
        assert!(!restore_path(dir.path()).exists(), "the file is gone");
        assert_eq!(server.state(), before);
        assert!(active.lock().unwrap().guard.is_none(), "the guard was stopped and collected");
    }

    #[test]
    fn a_retry_gives_up_after_its_tries_and_keeps_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let engaged = engage(&server, dir.path(), dummy_guard).unwrap();
        let active = active_for(engaged.guard, &engaged.token);
        server.fail_on(&["list short sinks"]);
        let outcome =
            retry_restore(&active, &server, dir.path(), &engaged.token, 2, Duration::from_millis(1));
        assert_eq!(outcome, Retried::GaveUp);
        assert!(restore_path(dir.path()).exists(), "the file stays for the guard and the next start");
        let guard = active.lock().unwrap().guard.take().expect("the guard is the crash backstop");
        server.fail_on(&[]);
        stop_guard(guard);
        restore(&server, dir.path()).unwrap();
    }

    #[test]
    fn a_newer_lease_cancels_the_retry_without_touching_its_routing() {
        let dir = tempfile::tempdir().unwrap();
        let server = Fake::new(&[(50, 10)]);
        let first = engage(&server, dir.path(), dummy_guard).unwrap();
        let old_token = first.token.clone();
        let mut old_guard = first.guard;
        // The first lease could not restore; then a newer lease took the routing over.
        server.fail_on(&["list short sinks"]);
        assert!(restore_owned(&server, dir.path(), &old_token).is_err());
        server.fail_on(&[]);
        assert!(restore(&server, dir.path()).unwrap());
        let _ = old_guard.kill();
        let _ = old_guard.wait();
        let second = engage(&server, dir.path(), dummy_guard).unwrap();
        let new_token = second.token.clone();
        let active = active_for(second.guard, &new_token);
        let commands = server.0.borrow().commands.len();

        for users in [1, 0] {
            active.lock().unwrap().users = users;
            let outcome =
                retry_restore(&active, &server, dir.path(), &old_token, 3, Duration::from_millis(1));
            assert_eq!(outcome, Retried::Superseded);
        }
        // The new routing is untouched: file, default, guard and every pactl command.
        assert_eq!(read_saved(&restore_path(dir.path())).unwrap().unwrap().token, new_token);
        assert_eq!(server.state().0, NULL_SINK);
        assert_eq!(server.0.borrow().commands.len(), commands);
        let mut guard = active.lock().unwrap().guard.take().expect("the new lease's guard is kept");
        assert!(guard.try_wait().unwrap().is_none(), "the new lease's guard still runs");
        let _ = guard.kill();
        let _ = guard.wait();

        // The same token with users again is a newer lease of the same routing: also hands off.
        let same = active_for(dummy_guard(0, dir.path(), "").unwrap(), &new_token);
        same.lock().unwrap().users = 1;
        assert_eq!(
            retry_restore(&same, &server, dir.path(), &new_token, 2, Duration::from_millis(1)),
            Retried::Superseded
        );
        assert!(restore_path(dir.path()).exists());
        stop_guard(same.lock().unwrap().guard.take().unwrap());
        restore(&server, dir.path()).unwrap();
    }

    #[test]
    fn a_zombie_host_is_not_alive() {
        let mut child = Command::new("true").spawn().unwrap();
        let saved = |pid: u32| Saved {
            host_pid: pid,
            host_start: start_time(pid).unwrap(),
            token: "t".into(),
            default_sink: "speakers".into(),
            pinned: true,
            module: None,
            moved: vec![],
        };
        let saved = saved(child.id());
        // Until it is reaped, the exited child stays in the process table as a zombie.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while proc_stat(child.id()).is_some_and(|(state, _)| state != 'Z')
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(proc_stat(child.id()).map(|(state, _)| state), Some('Z'));
        assert!(!host_alive(&saved));
        child.wait().unwrap();
        assert!(!host_alive(&saved));
    }

    #[test]
    fn start_time_reads_this_process() {
        assert!(start_time(std::process::id()).is_some());
        assert_eq!(start_time(u32::MAX), None);
    }
}
