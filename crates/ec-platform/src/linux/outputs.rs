//! Hyprland outputs for extender screens: one headless output per extender, made when the
//! extender subscribes and removed when its stream ends.
//!
//! Everything goes through [`Ipc`], the compositor's control socket, so the order of the
//! commands (pin, rule, create, check, remove, restore) is testable without a compositor.
//!
//! Creating or removing an output makes Hyprland lay its outputs out again, and removing one
//! can hand keyboard focus to another output. So a create pins the served output first,
//! gives the new output its rule before it exists, and checks afterwards that no output that
//! was there before has moved; a remove first moves the extender's workspaces to the served
//! output and afterwards puts focus back where it was. Extenders only ever chain to the
//! right of the served output ([`place_right_of`]) and are never placed against any other
//! output: a start that would have to is refused.
//!
//! Environment:
//! - `EC_PROTECTED_OUTPUTS`: comma-separated outputs the host must never serve (other
//!   software drives them). The host refuses to start when its served output is listed; the
//!   others are only ever checked and put back if they moved.
//! - `EC_LEASE_STATUS_COMMAND`: a Hyprland command of the form `name:name` (for example
//!   `status:lease`, letters, digits, `_` and `-`; the host refuses to start with anything
//!   else) whose JSON reply has a `lease_active` field; no output is created or removed
//!   while it is true. Set and unreadable means refuse; unset or empty means there is no
//!   lease check.
//!
//! Only outputs named exactly `ecran-ext-<id>` count as extender outputs: an output that
//! merely starts with the prefix is somebody else's and is neither removed nor chained to.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;

use crate::inject::{Rect, place_beside};
use ec_proto::msg::Side;

/// Every output this module makes starts with this, so a crashed host's leftovers are
/// recognised at the next start.
pub const OUTPUT_PREFIX: &str = "ecran-ext-";
pub const PROTECTED_ENV: &str = "EC_PROTECTED_OUTPUTS";
pub const LEASE_ENV: &str = "EC_LEASE_STATUS_COMMAND";
/// The refresh rate of an extender output.
pub const REFRESH_HZ: u32 = 60;

/// Creating and removing outputs is one sequence at a time in the whole process: two
/// extenders starting or ending together would otherwise interleave their pins and checks.
static OUTPUT_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    OUTPUT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The protocol display id's output name, for example `ecran-ext-16`.
pub fn output_name(display_id: u8) -> String {
    format!("{OUTPUT_PREFIX}{display_id}")
}

/// The display id of an output named exactly [`output_name`]`(id)`; nothing else (a longer
/// name, a leading zero or sign) is an extender output.
pub fn extender_id(name: &str) -> Option<u8> {
    let id: u8 = name.strip_prefix(OUTPUT_PREFIX)?.parse().ok()?;
    (output_name(id) == name).then_some(id)
}

/// Whether `name` is safe inside a Hyprland request: a connector-style name such as
/// `HDMI-A-1` or `eDP-1`, never one with a `/`, a quote, a space or a control character.
pub fn valid_output_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `command` is one Hyprland command of the form `name:name` that can be put after
/// `j/` without changing the request.
pub fn valid_lease_command(command: &str) -> bool {
    let word = |part: &str| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    command.split_once(':').is_some_and(|(left, right)| word(left) && word(right))
}

/// A request/reply channel to the compositor: `request` is what `hyprctl` would send
/// (for example `j/monitors` or `/output remove <name>`).
pub trait Ipc: Send + Sync {
    fn request(&self, request: &str) -> io::Result<String>;
}

/// Hyprland's control socket.
pub struct SocketIpc {
    socket: PathBuf,
    timeout: Duration,
}

impl SocketIpc {
    pub fn new(socket: PathBuf, timeout: Duration) -> Self {
        Self { socket, timeout }
    }

    /// The socket of the Hyprland instance this process draws on (see [`socket_path`]).
    pub fn discover(timeout: Duration) -> Option<Self> {
        socket_path().map(|socket| Self::new(socket, timeout))
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Ipc for SocketIpc {
    fn request(&self, request: &str) -> io::Result<String> {
        let mut stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        stream.write_all(request.as_bytes())?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply)
    }
}

/// The control socket of the Hyprland instance this process draws on: from
/// `HYPRLAND_INSTANCE_SIGNATURE`, or else the instance whose `hyprland.lock` names our
/// `WAYLAND_DISPLAY` (a host started without the signature still finds it).
pub fn socket_path() -> Option<PathBuf> {
    let hypr = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("hypr");
    if let Some(signature) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        return Some(hypr.join(signature).join(".socket.sock"));
    }
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    std::fs::read_dir(&hypr).ok()?.flatten().map(|entry| entry.path()).find_map(|dir| {
        let lock = std::fs::read_to_string(dir.join("hyprland.lock")).ok()?;
        (lock.lines().nth(1) == Some(display.as_str())).then(|| dir.join(".socket.sock"))
    })
}

/// A string as a Lua string literal body.
pub fn lua_quote(text: &str) -> String {
    text.bytes().flat_map(std::ascii::escape_default).map(char::from).collect()
}

/// One output as `j/monitors` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    /// The mode's size in pixels.
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub transform: u32,
    /// The current mode in the form a monitor rule takes (`2560x1440@59.95`).
    pub mode: String,
    pub focused: bool,
    /// The id of the workspace shown on it.
    pub workspace: Option<i64>,
}

impl Monitor {
    /// The output's rectangle in the compositor's layout (logical pixels).
    pub fn rect(&self) -> Rect {
        let (w, h) =
            if self.transform % 2 == 1 { (self.height, self.width) } else { (self.width, self.height) };
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        Rect { x: f64::from(self.x), y: f64::from(self.y), w: f64::from(w) / scale, h: f64::from(h) / scale }
    }

    fn same_place(&self, other: &Monitor) -> bool {
        (self.x, self.y, self.width, self.height, self.transform)
            == (other.x, other.y, other.width, other.height, other.transform)
            && (self.scale - other.scale).abs() < 1e-6
    }
}

/// The monitor rule mode closest to the current one: the available mode of the same size
/// with the nearest refresh rate, as Hyprland spells it (so a rule does not ask for a mode
/// change), or the current size and rate as given.
fn rule_mode(width: u32, height: u32, refresh: f64, available: &[&str]) -> String {
    available
        .iter()
        .filter_map(|mode| {
            let rest = mode.strip_suffix("Hz").unwrap_or(mode);
            let (size, rate) = rest.split_once('@')?;
            let (w, h) = size.split_once('x')?;
            let rate: f64 = rate.parse().ok()?;
            (w.parse() == Ok(width) && h.parse() == Ok(height)).then(|| (rate, rest.to_owned()))
        })
        .min_by(|a, b| (a.0 - refresh).abs().total_cmp(&(b.0 - refresh).abs()))
        .map_or_else(|| format!("{width}x{height}@{refresh:.2}"), |(_, mode)| mode)
}

/// Reads the reply of `j/monitors`.
pub fn parse_monitors(reply: &str) -> Result<Vec<Monitor>, String> {
    let list: Vec<Value> = serde_json::from_str(reply).map_err(|err| format!("monitor list: {err}"))?;
    list.iter()
        .map(|m| {
            let name = m["name"].as_str().ok_or("monitor without a name")?.to_owned();
            let width = m["width"].as_u64().unwrap_or(0) as u32;
            let height = m["height"].as_u64().unwrap_or(0) as u32;
            let refresh = m["refreshRate"].as_f64().unwrap_or(60.0);
            let available: Vec<&str> = m["availableModes"]
                .as_array()
                .map_or_else(Vec::new, |a| a.iter().filter_map(Value::as_str).collect());
            Ok(Monitor {
                name,
                x: m["x"].as_i64().unwrap_or(0) as i32,
                y: m["y"].as_i64().unwrap_or(0) as i32,
                width,
                height,
                scale: m["scale"].as_f64().unwrap_or(1.0),
                transform: m["transform"].as_u64().unwrap_or(0) as u32,
                mode: rule_mode(width, height, refresh, &available),
                focused: m["focused"].as_bool().unwrap_or(false),
                workspace: m["activeWorkspace"]["id"].as_i64(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Workspace {
    pub id: i64,
    pub monitor: String,
    pub windows: u64,
}

/// Reads the reply of `j/workspaces`.
pub fn parse_workspaces(reply: &str) -> Result<Vec<Workspace>, String> {
    let list: Vec<Value> = serde_json::from_str(reply).map_err(|err| format!("workspace list: {err}"))?;
    Ok(list
        .iter()
        .filter_map(|w| {
            Some(Workspace {
                id: w["id"].as_i64()?,
                monitor: w["monitor"].as_str()?.to_owned(),
                windows: w["windows"].as_u64().unwrap_or(0),
            })
        })
        .collect())
}

/// Whether a lease status reply says a lease is held: `Some(true)` when any `lease_active`
/// field in it is true, `Some(false)` when there are some and none is, `None` when the
/// reply is not JSON or has no such field.
pub fn lease_active(reply: &str) -> Option<bool> {
    fn walk(value: &Value, found: &mut Option<bool>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    match (key.as_str(), value) {
                        ("lease_active", Value::Bool(active)) => {
                            *found = Some(found.unwrap_or(false) || *active)
                        }
                        _ => walk(value, found),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
            _ => {}
        }
    }
    let mut found = None;
    walk(&serde_json::from_str(reply).ok()?, &mut found);
    found
}

/// How the lease check treats the status command.
#[derive(Debug, Clone, PartialEq)]
pub enum Lease {
    /// No check (`EC_LEASE_STATUS_COMMAND` unset or empty).
    Off,
    /// A command the operator named: an unreadable reply refuses too.
    Strict(String),
}

impl Lease {
    pub fn from_env_value(value: Option<&str>) -> Result<Self, String> {
        match value.map(str::trim) {
            None | Some("") => Ok(Lease::Off),
            Some(command) if valid_lease_command(command) => Ok(Lease::Strict(command.into())),
            Some(_) => Err(format!("{LEASE_ENV} must be one command of the form name:name")),
        }
    }
}

/// The outputs named in `EC_PROTECTED_OUTPUTS`-style lists.
pub fn parse_outputs(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The output the host serves; extenders chain to its right.
    pub served: String,
    pub protected: Vec<String>,
    pub lease: Lease,
}

impl Config {
    /// The configuration of the environment, or why this host must not start with it.
    pub fn from_env(served: &str) -> Result<Self, String> {
        Ok(Self {
            served: served.to_owned(),
            protected: std::env::var(PROTECTED_ENV).map(|list| parse_outputs(&list)).unwrap_or_default(),
            lease: Lease::from_env_value(std::env::var(LEASE_ENV).ok().as_deref())?,
        })
    }

    /// Whether the host may serve its output at all: it is a name that is safe in requests
    /// and not one the operator keeps off limits.
    pub fn check_served(&self) -> Result<(), String> {
        if !valid_output_name(&self.served) {
            return Err(format!("{} is not a usable output name", self.served));
        }
        if self.protected.contains(&self.served) {
            return Err(format!("{} is listed in {PROTECTED_ENV}; the host will not serve it", self.served));
        }
        Ok(())
    }

    /// The display picker must never suggest a reserved, protected or virtual
    /// screen. The capture code itself also handles our own virtual extenders.
    pub fn can_offer(&self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        valid_output_name(name)
            && !name.starts_with('-')
            && !self.protected.iter().any(|protected| protected == name)
            && !["cua-headless", OUTPUT_PREFIX, "headless-", "virtual-"]
                .iter()
                .any(|prefix| lower.starts_with(prefix))
    }
}

/// Checks the environment against the output a host is about to serve; the host starts only
/// when this is `Ok`, before it captures or injects anything.
pub fn preflight(served: &str) -> Result<(), String> {
    Config::from_env(served)?.check_served()
}

/// How long to wait for the compositor to show a change.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll_interval: Duration,
    pub poll_attempts: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Self { poll_interval: Duration::from_millis(20), poll_attempts: 50 }
    }
}

/// Whether two rectangles overlap or share an edge or a corner.
fn touches(a: Rect, b: Rect) -> bool {
    a.x <= b.x + b.w && b.x <= a.x + a.w && a.y <= b.y + b.h && b.y <= a.y + a.h
}

/// Where an extender screen of `size` goes given the outputs there are now: on `side` of the
/// served output, beyond the extenders already on that side, level with the served output.
/// Refused when that touches any other output: a gap would break the pointer's crossing, so
/// the extender is not made at all.
pub fn place(outputs: &[Monitor], served: &str, size: (u32, u32), side: Side) -> Result<Rect, String> {
    let main = outputs
        .iter()
        .find(|m| m.name == served)
        .ok_or_else(|| format!("served output {served} is not in the compositor's list"))?
        .rect();
    let extenders: Vec<Rect> =
        outputs.iter().filter(|m| extender_id(&m.name).is_some()).map(Monitor::rect).collect();
    let rect = place_beside(main, &extenders, (f64::from(size.0), f64::from(size.1)), side);
    match outputs
        .iter()
        .filter(|m| m.name != served && extender_id(&m.name).is_none())
        .find(|m| touches(rect, m.rect()))
    {
        Some(other) => Err(format!(
            "no room {} of {served} for an extender screen: {} is in the way",
            match side {
                Side::Right => "right",
                Side::Left => "left",
            },
            other.name
        )),
        None => Ok(rect),
    }
}

/// The monitor rule that sets an output's mode, place and scale (`/eval` form).
fn monitor_rule(name: &str, mode: &str, x: i32, y: i32, scale: f64, transform: u32) -> String {
    let transform = if transform == 0 { String::new() } else { format!(", transform = {transform}") };
    format!(
        "/eval hl.monitor({{ output = \"{}\", mode = \"{}\", position = \"{x}x{y}\", scale = {scale}{transform} }})",
        lua_quote(name),
        lua_quote(mode)
    )
}

fn focus_monitor(name: &str) -> String {
    format!("/eval hl.dispatch(hl.dsp.focus({{ monitor = \"{}\" }}))", lua_quote(name))
}

fn focus_workspace(id: i64) -> String {
    format!("/eval hl.dispatch(hl.dsp.focus({{ workspace = \"{id}\" }}))")
}

fn move_workspace(id: i64, monitor: &str) -> String {
    format!(
        "/eval hl.dispatch(hl.dsp.workspace.move({{ workspace = \"{id}\", monitor = \"{}\" }}))",
        lua_quote(monitor)
    )
}

/// Makes and removes the extender outputs of one host.
pub struct Outputs {
    ipc: Arc<dyn Ipc>,
    config: Config,
    timing: Timing,
}

impl Outputs {
    pub fn new(ipc: Arc<dyn Ipc>, config: Config, timing: Timing) -> Arc<Self> {
        Arc::new(Self { ipc, config, timing })
    }

    /// For this process's Hyprland session, or `None` when there is no control socket.
    pub fn from_env(served: &str) -> Result<Option<Arc<Self>>, String> {
        let config = Config::from_env(served)?;
        let Some(ipc) = SocketIpc::discover(Duration::from_secs(2)).filter(|ipc| ipc.socket().exists())
        else {
            return Ok(None);
        };
        Ok(Some(Self::new(Arc::new(ipc), config, Timing::default())))
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Whether the host may serve extender screens at all (see [`Config::check_served`]).
    pub fn can_serve(&self) -> Result<(), String> {
        self.config.check_served()
    }

    fn ask(&self, request: &str) -> Result<String, String> {
        self.ipc.request(request).map_err(|err| format!("Hyprland control socket ({request}): {err}"))
    }

    fn expect_ok(&self, request: &str) -> Result<(), String> {
        let reply = self.ask(request)?;
        if reply.trim() == "ok" {
            Ok(())
        } else {
            Err(format!("Hyprland refused `{request}`: {}", reply.trim()))
        }
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>, String> {
        parse_monitors(&self.ask("j/monitors")?)
    }

    fn workspaces(&self) -> Result<Vec<Workspace>, String> {
        parse_workspaces(&self.ask("j/workspaces")?)
    }

    /// The served output's rectangle in the compositor's layout.
    pub fn served_rect(&self) -> Result<Rect, String> {
        self.monitors()?
            .iter()
            .find(|m| m.name == self.config.served)
            .map(Monitor::rect)
            .ok_or_else(|| format!("served output {} is not in the compositor's list", self.config.served))
    }

    /// Refuses while a computer-use session holds a lease (see the module docs).
    fn check_lease(&self) -> Result<(), String> {
        const LEASED: &str = "a computer-use session holds a lease; outputs are left alone";
        match &self.config.lease {
            Lease::Off => Ok(()),
            Lease::Strict(command) => {
                let reply = self.ask(&format!("j/{command}"))?;
                match lease_active(&reply) {
                    Some(false) => Ok(()),
                    Some(true) => Err(LEASED.into()),
                    None => Err(format!(
                        "cannot read the lease status from `{command}`; refusing to touch outputs"
                    )),
                }
            }
        }
    }

    fn wait_monitors(&self, done: impl Fn(&[Monitor]) -> bool) -> Result<Vec<Monitor>, String> {
        for attempt in 0..self.timing.poll_attempts.max(1) {
            let monitors = self.monitors()?;
            if done(&monitors) {
                return Ok(monitors);
            }
            if attempt + 1 < self.timing.poll_attempts && !self.timing.poll_interval.is_zero() {
                std::thread::sleep(self.timing.poll_interval);
            }
        }
        Err("the compositor did not show the change in time".into())
    }

    /// Writes a rule that keeps `monitor` where it is.
    fn pin(&self, monitor: &Monitor) -> Result<(), String> {
        self.expect_ok(&monitor_rule(
            &monitor.name,
            &monitor.mode,
            monitor.x,
            monitor.y,
            monitor.scale,
            monitor.transform,
        ))
    }

    /// Puts back every output of `before` that is in `after` somewhere else; returns their names.
    fn put_back(&self, before: &[Monitor], after: &[Monitor]) -> Result<Vec<String>, String> {
        let mut moved = Vec::new();
        for old in before {
            if after.iter().any(|new| new.name == old.name && !new.same_place(old)) {
                self.pin(old)?;
                moved.push(old.name.clone());
            }
        }
        Ok(moved)
    }

    /// Makes the output for display `display_id` at `width` x `height`, on `side` of the
    /// served output, and returns it; dropping the result removes it again.
    pub fn create(
        self: &Arc<Self>,
        display_id: u8,
        width: u32,
        height: u32,
        side: Side,
    ) -> Result<ExtenderOutput, String> {
        let _guard = lock();
        self.can_serve()?;
        self.check_lease()?;
        let name = output_name(display_id);
        let mut before = self.monitors()?;
        if before.iter().any(|m| m.name == name) {
            // The host gives a display to one stream at a time, so an output of this name
            // is one whose stream ended while the lease check kept it from being removed.
            tracing::warn!(output = %name, "removing a stale extender output before making a new one");
            self.remove_locked(&name)?;
            before = self.monitors()?;
        }
        let served = before
            .iter()
            .find(|m| m.name == self.config.served)
            .ok_or_else(|| format!("served output {} is not in the compositor's list", self.config.served))?;
        let rect = place(&before, &served.name, (width, height), side)?;
        let focused = before.iter().find(|m| m.focused).map(|m| m.name.clone());

        // The served output stays where it is, and the new output has its place before it exists.
        self.pin(served)?;
        let rule = monitor_rule(
            &name,
            &format!("{width}x{height}@{REFRESH_HZ}"),
            rect.x as i32,
            rect.y as i32,
            1.0,
            0,
        );
        self.expect_ok(&rule)?;
        // The output may exist even if the reply was not "ok" (or never came): look.
        if let Err(err) = self.expect_ok(&format!("/output create headless {name}")) {
            if let Err(remove_err) = self.remove_locked(&name) {
                tracing::warn!(error = %remove_err, output = %name, "could not remove the extender output after a failed create");
            }
            return Err(err);
        }

        // From here the output exists: whatever fails removes it again.
        match self.settle_new(&before, &name, rect, (width, height), focused.as_deref()) {
            Ok(()) => Ok(ExtenderOutput { outputs: self.clone(), name, rect }),
            Err(err) => {
                if let Err(remove_err) = self.remove_locked(&name) {
                    tracing::warn!(error = %remove_err, output = %name, "could not remove the extender output after a failed start");
                }
                Err(err)
            }
        }
    }

    fn settle_new(
        &self,
        before: &[Monitor],
        name: &str,
        rect: Rect,
        size: (u32, u32),
        focused: Option<&str>,
    ) -> Result<(), String> {
        let after = self.wait_monitors(|monitors| monitors.iter().any(|m| m.name == name))?;
        let moved = self.put_back(before, &after)?;
        let made = after.iter().find(|m| m.name == name).ok_or("the new output disappeared")?;
        if !moved.is_empty() {
            return Err(format!("creating {name} moved {}; put back, start refused", moved.join(", ")));
        }
        if (made.x, made.y, made.width, made.height) != (rect.x as i32, rect.y as i32, size.0, size.1) {
            return Err(format!(
                "{name} came up at {}x{}+{}+{}, not {}x{}+{}+{}",
                made.width, made.height, made.x, made.y, size.0, size.1, rect.x as i32, rect.y as i32
            ));
        }
        if let Some(focused) = focused
            && !after.iter().any(|m| m.focused && m.name == focused)
            && after.iter().any(|m| m.name == focused)
        {
            self.expect_ok(&focus_monitor(focused))?;
        }
        Ok(())
    }

    /// Removes the output if it is there: its workspaces with windows go to the served
    /// output first, and focus ends where it was (or on the served output when it was on the
    /// removed one). The caller holds the output lock.
    fn remove_locked(&self, name: &str) -> Result<(), String> {
        self.check_lease()?;
        let before = self.monitors()?;
        if !before.iter().any(|m| m.name == name) {
            return Ok(());
        }
        let served = before.iter().find(|m| m.name == self.config.served);
        let restore = before
            .iter()
            .find(|m| m.focused && m.name != name)
            .map(|m| m.name.clone())
            .or_else(|| served.map(|m| m.name.clone()));
        // The removal below runs whatever happens here: a workspace that could not be moved
        // is a smaller harm than an output that is never removed.
        let mut moved_any = false;
        if let Some(served) = served {
            let workspaces = self.workspaces().unwrap_or_else(|error| {
                tracing::warn!(%error, output = %name, "could not list workspaces; removing the output anyway");
                Vec::new()
            });
            for workspace in workspaces.iter().filter(|w| w.monitor == name && w.id > 0 && w.windows > 0) {
                match self.expect_ok(&move_workspace(workspace.id, &served.name)) {
                    Ok(()) => moved_any = true,
                    Err(error) => {
                        tracing::warn!(%error, workspace = workspace.id, "could not move a workspace off {name}")
                    }
                }
            }
            if moved_any && let Some(shown) = served.workspace {
                // The moved workspace must not replace what the served output shows.
                if let Err(error) = self.expect_ok(&focus_workspace(shown)) {
                    tracing::warn!(%error, "could not put the served output's workspace back in front");
                }
            }
        }
        self.expect_ok(&format!("/output remove {name}"))?;
        let after = self.wait_monitors(|monitors| !monitors.iter().any(|m| m.name == name))?;
        let stayed: Vec<Monitor> = before.iter().filter(|m| m.name != name).cloned().collect();
        let moved = self.put_back(&stayed, &after)?;
        if !moved.is_empty() {
            tracing::warn!(outputs = %moved.join(", "), "removing {name} moved outputs; put back");
        }
        if let Some(restore) = restore
            && after.iter().any(|m| m.name == restore)
            && !after.iter().any(|m| m.focused && m.name == restore)
        {
            self.expect_ok(&focus_monitor(&restore))?;
        }
        Ok(())
    }

    /// Removes the outputs a crashed host left behind, those named exactly
    /// `ecran-ext-<id>` for one of `ids`; returns their names. One that cannot be removed is
    /// logged and does not keep the others from being removed.
    pub fn cleanup_leftovers(&self, ids: &[u8]) -> Result<Vec<String>, String> {
        let _guard = lock();
        self.check_lease()?;
        let leftovers: Vec<String> = self
            .monitors()?
            .into_iter()
            .filter(|m| extender_id(&m.name).is_some_and(|id| ids.contains(&id)))
            .map(|m| m.name)
            .collect();
        let mut removed = Vec::new();
        for name in leftovers {
            match self.remove_locked(&name) {
                Ok(()) => removed.push(name),
                Err(error) => {
                    tracing::warn!(%error, output = %name, "could not remove a leftover extender output")
                }
            }
        }
        Ok(removed)
    }
}

/// An extender output that exists; dropping it removes it. Stop capturing it and release
/// everything bound to it first.
pub struct ExtenderOutput {
    outputs: Arc<Outputs>,
    name: String,
    rect: Rect,
}

impl ExtenderOutput {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where it is in the compositor's layout.
    pub fn rect(&self) -> Rect {
        self.rect
    }
}

impl Drop for ExtenderOutput {
    fn drop(&mut self) {
        let _guard = lock();
        if let Err(error) = self.outputs.remove_locked(&self.name) {
            tracing::warn!(%error, output = %self.name, "could not remove the extender output");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::{Layout, Point};
    use std::collections::HashMap;

    struct FakeMonitor {
        name: String,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        workspace: i64,
    }

    #[derive(Default)]
    struct FakeState {
        monitors: Vec<FakeMonitor>,
        /// (workspace id, monitor, windows)
        workspaces: Vec<(i64, String, u64)>,
        focused: String,
        /// Output name to the rule's (x, y, width, height).
        rules: HashMap<String, (i32, i32, u32, u32)>,
        /// Creating an output moves this output to this x (Hyprland laying out again).
        create_moves: Option<(String, i32)>,
        /// Removing an output hands focus to this one.
        remove_focus: Option<String>,
        /// What `/output create` answers (the output is made either way).
        create_reply: Option<String>,
        lease_reply: String,
        /// Requests that start with this fail with an I/O error.
        fail_prefix: Option<String>,
        log: Vec<String>,
    }

    struct Fake(Mutex<FakeState>);

    impl Fake {
        fn new(monitors: &[(&str, i32, u32, u32)]) -> Arc<Self> {
            let state = FakeState {
                monitors: monitors
                    .iter()
                    .enumerate()
                    .map(|(i, &(name, x, width, height))| FakeMonitor {
                        name: name.into(),
                        x,
                        y: 0,
                        width,
                        height,
                        workspace: i as i64 + 1,
                    })
                    .collect(),
                focused: monitors[0].0.into(),
                lease_reply: r#"{"input":{"lease_active":false}}"#.into(),
                ..FakeState::default()
            };
            Arc::new(Self(Mutex::new(state)))
        }

        fn state(&self) -> MutexGuard<'_, FakeState> {
            self.0.lock().unwrap()
        }

        /// The commands that change something, in order.
        fn changes(&self) -> Vec<String> {
            self.state().log.iter().filter(|r| !r.starts_with("j/")).cloned().collect()
        }

        fn names(&self) -> Vec<String> {
            self.state().monitors.iter().map(|m| m.name.clone()).collect()
        }

        fn at(&self, name: &str) -> (i32, i32) {
            let state = self.state();
            let m = state.monitors.iter().find(|m| m.name == name).unwrap();
            (m.x, m.y)
        }
    }

    fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text.find(start).unwrap() + start.len();
        &text[from..from + text[from..].find(end).unwrap()]
    }

    impl Ipc for Arc<Fake> {
        fn request(&self, request: &str) -> io::Result<String> {
            let mut state = self.0.lock().unwrap();
            state.log.push(request.to_owned());
            if state.fail_prefix.as_deref().is_some_and(|prefix| request.starts_with(prefix)) {
                return Err(io::Error::other("refused"));
            }
            let ok = Ok("ok".to_owned());
            if request == "j/monitors" {
                let list: Vec<Value> = state
                    .monitors
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "name": m.name, "x": m.x, "y": m.y, "width": m.width, "height": m.height,
                            "refreshRate": 59.951, "scale": 1.0, "transform": 0,
                            "availableModes": [format!("{}x{}@59.95Hz", m.width, m.height), format!("{}x{}@30.00Hz", m.width, m.height)],
                            "focused": m.name == state.focused,
                            "activeWorkspace": { "id": m.workspace, "name": m.workspace.to_string() },
                        })
                    })
                    .collect();
                return Ok(Value::Array(list).to_string());
            }
            if request == "j/workspaces" {
                let list: Vec<Value> = state
                    .workspaces
                    .iter()
                    .map(|(id, monitor, windows)| serde_json::json!({ "id": id, "monitor": monitor, "windows": windows }))
                    .collect();
                return Ok(Value::Array(list).to_string());
            }
            if request == "j/test:status" {
                return Ok(state.lease_reply.clone());
            }
            if request.starts_with("/eval hl.monitor(") {
                let name = between(request, "output = \"", "\"").to_owned();
                let (x, y) = between(request, "position = \"", "\"").split_once('x').unwrap();
                let place = (x.parse().unwrap(), y.parse().unwrap());
                let (size, _) = between(request, "mode = \"", "\"").split_once('@').unwrap();
                let (w, h) = size.split_once('x').unwrap();
                state.rules.insert(name.clone(), (place.0, place.1, w.parse().unwrap(), h.parse().unwrap()));
                if let Some(m) = state.monitors.iter_mut().find(|m| m.name == name) {
                    (m.x, m.y) = place;
                }
                return ok;
            }
            if let Some(rest) = request.strip_prefix("/output create headless ") {
                let rule = state.rules.get(rest).copied();
                let right = state.monitors.iter().map(|m| m.x + m.width as i32).max().unwrap_or(0);
                let (x, y, width, height) = rule.unwrap_or((right, 0, 1920, 1080));
                state.monitors.push(FakeMonitor {
                    name: rest.to_owned(),
                    x,
                    y,
                    width,
                    height,
                    workspace: 40,
                });
                if let Some((moved, to)) = state.create_moves.clone() {
                    state.monitors.iter_mut().find(|m| m.name == moved).unwrap().x = to;
                }
                return state.create_reply.clone().map_or(ok, Ok);
            }
            if let Some(name) = request.strip_prefix("/output remove ") {
                state.monitors.retain(|m| m.name != name);
                state.workspaces.retain(|(_, monitor, _)| monitor != name);
                if let Some(next) = state.remove_focus.clone() {
                    state.focused = next;
                }
                return ok;
            }
            if request.starts_with("/eval hl.dispatch(hl.dsp.workspace.move(") {
                let id: i64 = between(request, "workspace = \"", "\"").parse().unwrap();
                let monitor = between(request, "monitor = \"", "\"").to_owned();
                state.workspaces.iter_mut().find(|w| w.0 == id).unwrap().1 = monitor;
                return ok;
            }
            if request.starts_with("/eval hl.dispatch(hl.dsp.focus({ monitor =") {
                state.focused = between(request, "monitor = \"", "\"").to_owned();
                return ok;
            }
            if request.starts_with("/eval hl.dispatch(hl.dsp.focus({ workspace =") {
                return ok;
            }
            Err(io::Error::other(format!("unexpected request {request}")))
        }
    }

    fn config(lease: Lease) -> Config {
        Config { served: "HDMI-A-1".into(), protected: vec!["protected-1".into()], lease }
    }

    fn outputs(fake: &Arc<Fake>, lease: Lease) -> Arc<Outputs> {
        Outputs::new(
            Arc::new(fake.clone()),
            config(lease),
            Timing { poll_interval: Duration::ZERO, poll_attempts: 3 },
        )
    }

    /// A protected output at 2560, the served one at 4480 (1440p), as on a real desk.
    fn desk() -> Arc<Fake> {
        Fake::new(&[("HDMI-A-1", 4480, 2560, 1440), ("protected-1", 2560, 1920, 1080)])
    }

    #[test]
    fn create_pins_the_served_output_and_ruled_the_new_one_before_it_exists() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let made = outputs.create(16, 1920, 1200, Side::Right).unwrap();
        assert_eq!(
            fake.changes(),
            [
                r#"/eval hl.monitor({ output = "HDMI-A-1", mode = "2560x1440@59.95", position = "4480x0", scale = 1 })"#,
                r#"/eval hl.monitor({ output = "ecran-ext-16", mode = "1920x1200@60", position = "7040x0", scale = 1 })"#,
                "/output create headless ecran-ext-16",
            ]
        );
        assert_eq!(made.name(), "ecran-ext-16");
        assert_eq!(made.rect(), Rect { x: 7040.0, y: 0.0, w: 1920.0, h: 1200.0 });
    }

    #[test]
    fn a_second_extender_chains_to_the_right_of_the_first() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let first = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        let second = outputs.create(17, 1280, 800, Side::Right).unwrap();
        assert_eq!(fake.at("ecran-ext-16"), (7040, 0));
        assert_eq!(fake.at("ecran-ext-17"), (8960, 0));
        assert_eq!(second.rect().x, first.rect().x + first.rect().w);
        // The protected output never moved and nothing sits next to it.
        assert_eq!(fake.at("protected-1"), (2560, 0));
    }

    #[test]
    fn left_extenders_chain_left_of_the_served_output_and_right_ones_stay_right() {
        let fake = Fake::new(&[("HDMI-A-1", 0, 2560, 1440)]);
        let outputs = outputs(&fake, Lease::Off);
        let left = outputs.create(16, 1920, 1080, Side::Left).unwrap();
        assert_eq!(
            fake.changes(),
            [
                r#"/eval hl.monitor({ output = "HDMI-A-1", mode = "2560x1440@59.95", position = "0x0", scale = 1 })"#,
                r#"/eval hl.monitor({ output = "ecran-ext-16", mode = "1920x1080@60", position = "-1920x0", scale = 1 })"#,
                "/output create headless ecran-ext-16",
            ]
        );
        assert_eq!(left.rect(), Rect { x: -1920.0, y: 0.0, w: 1920.0, h: 1080.0 });
        let right = outputs.create(17, 1280, 800, Side::Right).unwrap();
        assert_eq!(fake.at("ecran-ext-17"), (2560, 0));
        assert_eq!(fake.at("HDMI-A-1"), (0, 0));
        drop(right);
        // A second left one goes left of the first.
        let second = outputs.create(17, 1280, 800, Side::Left).unwrap();
        assert_eq!(fake.at("ecran-ext-17"), (-3200, 0));
        assert_eq!(second.rect().x + second.rect().w, left.rect().x);
    }

    #[test]
    fn a_left_extender_is_refused_when_another_output_is_there() {
        // The desk has a protected output left of the served one.
        let fake = desk();
        let err = outputs(&fake, Lease::Off).create(16, 1920, 1080, Side::Left).err().unwrap();
        assert!(err.contains("no room left of HDMI-A-1") && err.contains("protected-1"), "{err}");
        assert_eq!(fake.at("protected-1"), (2560, 0));
    }

    #[test]
    fn placement_refuses_to_touch_any_other_output() {
        let monitor = |name: &str, x: i32, w: u32| Monitor {
            name: name.into(),
            x,
            y: 0,
            width: w,
            height: 1080,
            scale: 1.0,
            transform: 0,
            mode: String::new(),
            focused: false,
            workspace: None,
        };
        let served = monitor("HDMI-A-1", 0, 1920);
        assert_eq!(
            place(std::slice::from_ref(&served), "HDMI-A-1", (1280, 720), Side::Right).unwrap().x,
            1920.0
        );
        // Another output right of the served one, touching where the extender would go.
        let in_the_way = monitor("DP-1", 1920, 1920);
        assert!(
            place(&[served.clone(), in_the_way], "HDMI-A-1", (1280, 720), Side::Right)
                .unwrap_err()
                .contains("DP-1")
        );
        // Further right but touching the extender's far edge: refused as well.
        let beyond = monitor("DP-2", 3200, 1920);
        assert!(place(&[served.clone(), beyond], "HDMI-A-1", (1280, 720), Side::Right).is_err());
        // An output left of the served one is not touched.
        let left = monitor("DP-3", -1920, 1920);
        assert_eq!(place(&[served, left], "HDMI-A-1", (1280, 720), Side::Right).unwrap().x, 1920.0);
        assert!(place(&[], "HDMI-A-1", (1280, 720), Side::Right).is_err());
    }

    #[test]
    fn an_output_that_moved_is_put_back_and_the_start_fails() {
        let fake = desk();
        fake.state().create_moves = Some(("HDMI-A-1".into(), 8960));
        let outputs = outputs(&fake, Lease::Off);
        let err = outputs.create(16, 1920, 1080, Side::Right).err().unwrap();
        assert!(err.contains("HDMI-A-1"), "{err}");
        // Put back, and the new output is gone again.
        assert_eq!(fake.at("HDMI-A-1"), (4480, 0));
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
        let changes = fake.changes();
        let pin_back = r#"/eval hl.monitor({ output = "HDMI-A-1", mode = "2560x1440@59.95", position = "4480x0", scale = 1 })"#;
        assert!(changes.iter().skip(3).any(|c| c == pin_back), "{changes:?}");
        assert_eq!(changes.last().unwrap(), "/output remove ecran-ext-16");
    }

    #[test]
    fn a_protected_output_that_moved_is_put_back_too() {
        let fake = desk();
        fake.state().create_moves = Some(("protected-1".into(), 100));
        let outputs = outputs(&fake, Lease::Off);
        assert!(outputs.create(16, 1920, 1080, Side::Right).is_err());
        assert_eq!(fake.at("protected-1"), (2560, 0));
    }

    #[test]
    fn removal_moves_workspaces_first_then_removes_then_restores_focus() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let made = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        {
            let mut state = fake.state();
            state.workspaces = vec![
                (1, "HDMI-A-1".into(), 3),
                (41, "ecran-ext-16".into(), 2),
                (42, "ecran-ext-16".into(), 0),
                (2, "protected-1".into(), 0),
            ];
            state.focused = "HDMI-A-1".into();
            state.remove_focus = Some("protected-1".into());
            state.log.clear();
        }
        drop(made);
        assert_eq!(
            fake.changes(),
            [
                // Only the workspace with windows moves; an empty one just goes away.
                r#"/eval hl.dispatch(hl.dsp.workspace.move({ workspace = "41", monitor = "HDMI-A-1" }))"#,
                r#"/eval hl.dispatch(hl.dsp.focus({ workspace = "1" }))"#,
                "/output remove ecran-ext-16",
                r#"/eval hl.dispatch(hl.dsp.focus({ monitor = "HDMI-A-1" }))"#,
            ]
        );
        assert_eq!(fake.state().focused, "HDMI-A-1");
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
    }

    #[test]
    fn focus_on_the_removed_output_goes_to_the_served_one() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let made = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        fake.state().focused = "ecran-ext-16".into();
        fake.state().remove_focus = Some("protected-1".into());
        drop(made);
        assert_eq!(fake.state().focused, "HDMI-A-1");
    }

    #[test]
    fn leftovers_from_a_crashed_host_are_removed_and_nothing_else() {
        let fake = desk();
        for id in [16, 17] {
            let mut state = fake.state();
            state.monitors.push(FakeMonitor {
                name: output_name(id),
                x: 7040 + 1920 * (id as i32 - 16),
                y: 0,
                width: 1920,
                height: 1080,
                workspace: 50,
            });
        }
        let outputs = outputs(&fake, Lease::Off);
        assert_eq!(outputs.cleanup_leftovers(&[16, 17]).unwrap(), ["ecran-ext-16", "ecran-ext-17"]);
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
        assert!(outputs.cleanup_leftovers(&[16, 17]).unwrap().is_empty());
    }

    #[test]
    fn an_active_lease_refuses_create_remove_and_cleanup() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Strict("test:status".into()));
        let made = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        fake.state().lease_reply = r#"{"input":{"lanes":[{"lease_active":true}]}}"#.into();
        fake.state().log.clear();
        assert!(outputs.create(17, 1920, 1080, Side::Right).err().unwrap().contains("lease"));
        assert!(outputs.cleanup_leftovers(&[16, 17]).unwrap_err().contains("lease"));
        assert_eq!(fake.changes(), Vec::<String>::new());
        // Dropping while leased leaves the output (the next host start cleans it up).
        drop(made);
        assert!(fake.names().contains(&"ecran-ext-16".to_owned()));
        fake.state().lease_reply = r#"{"input":{"lease_active":false}}"#.into();
        assert_eq!(outputs.cleanup_leftovers(&[16, 17]).unwrap(), ["ecran-ext-16"]);
    }

    #[test]
    fn an_unreadable_lease_status_refuses_when_named_and_there_is_no_check_without_one() {
        let fake = desk();
        fake.state().lease_reply = "not json".into();
        assert!(
            outputs(&fake, Lease::Strict("test:status".into())).create(16, 1920, 1080, Side::Right).is_err()
        );
        assert!(
            outputs(&fake, Lease::Strict("other:status".into())).create(16, 1920, 1080, Side::Right).is_err()
        );
        assert!(fake.changes().is_empty());
        assert!(outputs(&fake, Lease::Off).create(16, 1920, 1080, Side::Right).is_ok());
    }

    #[test]
    fn the_lease_command_comes_from_the_environment_value() {
        assert_eq!(Lease::from_env_value(None), Ok(Lease::Off));
        assert_eq!(Lease::from_env_value(Some("")), Ok(Lease::Off));
        assert_eq!(Lease::from_env_value(Some("  ")), Ok(Lease::Off));
        assert_eq!(Lease::from_env_value(Some(" x:y ")), Ok(Lease::Strict("x:y".into())));
        assert_eq!(parse_outputs(" a, b ,,c"), ["a", "b", "c"]);
        assert_eq!(lease_active(r#"{"a":[{"lease_active":false},{"lease_active":true}]}"#), Some(true));
        assert_eq!(lease_active(r#"{"lease_active":false}"#), Some(false));
        assert_eq!(lease_active(r#"{"x":1}"#), None);
        assert_eq!(lease_active("invalid command"), None);
    }

    #[test]
    fn a_protected_served_output_serves_no_extenders() {
        let fake = desk();
        let config = Config { served: "protected-1".into(), ..config(Lease::Off) };
        let outputs = Outputs::new(Arc::new(fake.clone()), config, Timing::default());
        assert!(outputs.can_serve().is_err());
        assert!(outputs.create(16, 1920, 1080, Side::Right).is_err());
        assert!(fake.changes().is_empty());
    }

    #[test]
    fn a_stale_output_of_the_same_id_is_removed_before_the_new_one_is_made() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let stale = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        // The host gives a display to one stream at a time: a second start of the same id
        // means the first one's output is a leftover.
        fake.state().log.clear();
        let fresh = outputs.create(16, 1280, 800, Side::Right).unwrap();
        let changes = fake.changes();
        assert_eq!(changes[0], "/output remove ecran-ext-16");
        assert_eq!(changes.last().unwrap(), "/output create headless ecran-ext-16");
        assert_eq!(fresh.rect(), Rect { x: 7040.0, y: 0.0, w: 1280.0, h: 800.0 });
        std::mem::forget(stale);
        drop(fresh);
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
    }

    #[test]
    fn a_create_that_fails_is_checked_for_a_leftover_output() {
        let fake = desk();
        fake.state().create_reply = Some("error".into());
        let outputs = outputs(&fake, Lease::Off);
        assert!(outputs.create(16, 1920, 1080, Side::Right).is_err());
        // The fake made the output anyway; it is gone again.
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
    }

    #[test]
    fn layouts_with_one_and_two_extenders_never_reach_a_protected_output() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let _first = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        let live = outputs.monitors().unwrap();
        let rect_of = |name: &str| live.iter().find(|m| m.name == name).unwrap().rect();
        let one = Layout::new(vec![rect_of("HDMI-A-1"), rect_of("ecran-ext-16")]);
        let inside_protected = Point { x: 3000.0, y: 500.0 };
        assert!(!one.contains(inside_protected));
        assert!(one.clamp(inside_protected).x >= 4480.0);
        let _second = outputs.create(17, 1920, 1080, Side::Right).unwrap();
        let live = outputs.monitors().unwrap();
        let rect_of = |name: &str| live.iter().find(|m| m.name == name).unwrap().rect();
        let two = Layout::new(vec![rect_of("HDMI-A-1"), rect_of("ecran-ext-16"), rect_of("ecran-ext-17")]);
        assert!(two.contains(Point { x: 8000.0, y: 100.0 }));
        assert!(two.contains(Point { x: 9500.0, y: 100.0 }));
        assert!(!two.contains(Point { x: 3000.0, y: 500.0 }));
    }

    #[test]
    fn monitor_replies_are_read_with_the_rule_mode_the_compositor_spells() {
        let reply = r#"[{"id":0,"name":"HDMI-A-1","width":2560,"height":1440,"refreshRate":59.951,"x":4480,"y":0,
            "scale":1.5,"transform":1,"focused":true,"activeWorkspace":{"id":3,"name":"3"},
            "availableModes":["3840x2160@60.00Hz","2560x1440@59.95Hz","2560x1440@143.91Hz"]}]"#;
        let monitors = parse_monitors(reply).unwrap();
        assert_eq!(monitors[0].mode, "2560x1440@59.95");
        assert_eq!(monitors[0].workspace, Some(3));
        assert!(monitors[0].focused);
        // Rotated and scaled: logical size.
        let rect = monitors[0].rect();
        assert_eq!((rect.w, rect.h), (1440.0 / 1.5, 2560.0 / 1.5));
        assert_eq!(rule_mode(1280, 720, 60.0, &[]), "1280x720@60.00");
        assert!(parse_monitors("not json").is_err());
        assert_eq!(
            parse_workspaces(r#"[{"id":4,"monitor":"A","windows":2},{"name":"x"}]"#).unwrap(),
            [Workspace { id: 4, monitor: "A".into(), windows: 2 }]
        );
    }

    #[test]
    fn output_names_are_quoted_for_lua_and_prefixed() {
        assert_eq!(output_name(17), "ecran-ext-17");
        assert_eq!(lua_quote(r#"a"b\c"#), r#"a\"b\\c"#);
        let rule = monitor_rule(r#"x"y"#, "1x1@60", -5, 0, 1.5, 3);
        assert_eq!(
            rule,
            r#"/eval hl.monitor({ output = "x\"y", mode = "1x1@60", position = "-5x0", scale = 1.5, transform = 3 })"#
        );
    }

    #[test]
    fn the_lease_command_is_one_name_colon_name_token() {
        for good in ["status:lease", "x:y", "a-b:c_d", "Test9:Status1"] {
            assert!(valid_lease_command(good), "{good}");
            assert_eq!(Lease::from_env_value(Some(good)), Ok(Lease::Strict(good.into())));
        }
        for bad in
            ["x:y/z", "j/x:y", "a b:c", "x: y", "x:", ":y", "xy", "x:y:z", "x:y\n/eval", "x:y;z", "x:\"y"]
        {
            assert!(!valid_lease_command(bad), "{bad:?}");
            assert!(Lease::from_env_value(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn output_names_must_be_safe_in_a_request() {
        for good in ["HDMI-A-1", "eDP-1", "DP-3", "Virtual-1", "ecran-ext-16", "HEADLESS_2"] {
            assert!(valid_output_name(good), "{good}");
        }
        for bad in ["", "a/b", "/eval", "a b", "a\"b", "a\nb", "a\\b", "x;y"] {
            assert!(!valid_output_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_picker_excludes_headless_and_protected_connectors() {
        let config = Config {
            served: String::new(),
            protected: parse_outputs("DP-1, DP-2"),
            lease: Lease::from_env_value(None).unwrap(),
        };
        assert!(config.can_offer("eDP-1"));
        assert!(config.can_offer("HDMI-A-2"));
        for name in ["DP-1", "DP-2", "HEADLESS-1", "Virtual-2", "ecran-ext-16", "cua-headless", "--pair", ""]
        {
            assert!(!config.can_offer(name), "{name:?}");
        }
    }

    #[test]
    fn a_protected_or_unusable_served_output_is_refused_at_the_start() {
        let refuse = |served: &str| Config { served: served.into(), ..config(Lease::Off) }.check_served();
        assert!(refuse("HDMI-A-1").is_ok());
        assert!(refuse("protected-1").unwrap_err().contains(PROTECTED_ENV));
        assert!(refuse("a/b").is_err());
        assert!(refuse("").is_err());
    }

    #[test]
    fn only_outputs_named_exactly_ecran_ext_id_are_extender_outputs() {
        assert_eq!(extender_id("ecran-ext-16"), Some(16));
        assert_eq!(extender_id("ecran-ext-17"), Some(17));
        for other in [
            "ecran-ext-",
            "ecran-ext-x",
            "ecran-ext-016",
            "ecran-ext-+16",
            "ecran-ext-16b",
            "ecran-ext-300",
            "other-16",
        ] {
            assert_eq!(extender_id(other), None, "{other}");
        }
    }

    #[test]
    fn cleanup_removes_only_the_exact_extender_ids_it_is_given() {
        let fake = desk();
        for (name, x) in
            [("ecran-ext-16", 7040), ("ecran-ext-x", 9000), ("ecran-ext-18", 11000), ("ecran-ext-016", 13000)]
        {
            fake.state().monitors.push(FakeMonitor {
                name: name.into(),
                x,
                y: 0,
                width: 100,
                height: 100,
                workspace: 50,
            });
        }
        let outputs = outputs(&fake, Lease::Off);
        assert_eq!(outputs.cleanup_leftovers(&[16, 17]).unwrap(), ["ecran-ext-16"]);
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1", "ecran-ext-x", "ecran-ext-18", "ecran-ext-016"]);
    }

    #[test]
    fn a_foreign_output_with_the_prefix_is_in_the_way_not_an_extender() {
        let monitor = |name: &str, x: i32, w: u32| Monitor {
            name: name.into(),
            x,
            y: 0,
            width: w,
            height: 1080,
            scale: 1.0,
            transform: 0,
            mode: String::new(),
            focused: false,
            workspace: None,
        };
        let served = monitor("HDMI-A-1", 0, 1920);
        let foreign = monitor("ecran-ext-x", 1920, 1920);
        assert!(
            place(&[served.clone(), foreign], "HDMI-A-1", (1280, 720), Side::Right)
                .unwrap_err()
                .contains("ecran-ext-x")
        );
        let own = monitor("ecran-ext-16", 1920, 1920);
        assert_eq!(place(&[served, own], "HDMI-A-1", (1280, 720), Side::Right).unwrap().x, 3840.0);
    }

    #[test]
    fn a_workspace_that_cannot_be_moved_does_not_keep_the_output_from_being_removed() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let made = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        {
            let mut state = fake.state();
            state.workspaces = vec![(1, "HDMI-A-1".into(), 3), (41, "ecran-ext-16".into(), 2)];
            state.fail_prefix = Some("/eval hl.dispatch(hl.dsp.workspace.move(".into());
            state.log.clear();
        }
        drop(made);
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
        assert!(fake.changes().iter().any(|c| c == "/output remove ecran-ext-16"));
    }

    #[test]
    fn a_failing_workspace_listing_does_not_keep_the_output_from_being_removed() {
        let fake = desk();
        let outputs = outputs(&fake, Lease::Off);
        let made = outputs.create(16, 1920, 1080, Side::Right).unwrap();
        fake.state().fail_prefix = Some("j/workspaces".into());
        drop(made);
        assert_eq!(fake.names(), ["HDMI-A-1", "protected-1"]);
    }
}
