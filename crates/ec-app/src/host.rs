//! The Host panel's requests (`app_host_*`): the running host's status over
//! `host-control.sock`, the pairing code as an SVG QR code, starting and stopping the host,
//! and on macOS the System Settings page of a missing permission.

use serde_json::{Value, json};

#[cfg(unix)]
use ec_client::host_control::{self, HostRequest, HostStatus};

/// The page's view of the host: `{running: false}`, or the status with `running: true`
/// and, while a pairing window is open, its QR code as SVG (`pairing.qr_svg`).
#[cfg(unix)]
pub fn view(status: Option<HostStatus>) -> Value {
    let Some(status) = status else { return json!({ "running": false, "permissions": app_permissions() }) };
    let qr = status.pairing.as_ref().filter(|p| !p.uri.is_empty()).and_then(|p| qr_svg(&p.uri));
    let mut value = serde_json::to_value(&status).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("running".into(), Value::Bool(true));
        if let (Some(svg), Some(pairing)) = (qr, object.get_mut("pairing").and_then(Value::as_object_mut)) {
            pairing.insert("qr_svg".into(), Value::String(svg));
        }
    }
    value
}

/// `text` as a QR code in SVG, dark on white with a quiet zone.
pub fn qr_svg(text: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color<'_>>()
            .min_dimensions(240, 240)
            .dark_color(qrcode::render::svg::Color("#000000"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .quiet_zone(true)
            .build(),
    )
}

/// Answers one `app_host_*` call (and `app_open_privacy`, `app_platform`).
pub fn call(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "app_platform" => Ok(json!(std::env::consts::OS)),
        #[cfg(target_os = "linux")]
        "app_host_outputs" => {
            // Use the host's own config parser and Wayland discovery, without
            // opening any input, audio or screen capture sessions in the app.
            let result = std::process::Command::new(crate::sibling_binary("ecran-comun"))
                .arg("outputs")
                .output()
                .map_err(|e| format!("Could not list displays ({e})."))?;
            if !result.status.success() {
                return Err(String::from_utf8_lossy(&result.stderr).trim().to_owned());
            }
            serde_json::from_slice(&result.stdout).map_err(|e| format!("Invalid display list ({e})."))
        }
        #[cfg(unix)]
        // The Computers page only needs a status indicator. Do not generate or
        // transmit QR codes, addresses or PINs to a hidden sharing panel.
        "app_host_running" => Ok(json!(ask(&HostRequest::Status)?.is_some())),
        #[cfg(unix)]
        "app_host_status" => Ok(view(ask(&HostRequest::Status)?)),
        #[cfg(unix)]
        "app_host_pair" => Ok(view(host_control::send(&HostRequest::Pair { seconds: None })?)),
        #[cfg(unix)]
        "app_host_revoke" => {
            let fingerprint = args.get("fingerprint").and_then(Value::as_str).ok_or("no device given")?;
            Ok(view(host_control::send(&HostRequest::Revoke { fingerprint: fingerprint.to_owned() })?))
        }
        #[cfg(unix)]
        "app_host_stop" => {
            host_control::send(&HostRequest::Stop)?;
            Ok(json!({ "running": false }))
        }
        "app_host_start" => start(args).map(|()| Value::Null),
        "app_open_privacy" => open_privacy(args.get("which").and_then(Value::as_str).unwrap_or_default()),
        _ => Err(format!("unknown request {name:?}")),
    }
}

/// The status, or `None` when no host answers (not running).
#[cfg(unix)]
fn ask(request: &HostRequest) -> Result<Option<HostStatus>, String> {
    match host_control::send(request) {
        Ok(status) => Ok(status),
        Err(error) if error.starts_with("the host is not running") => Ok(None),
        Err(error) => Err(error),
    }
}

/// The three permissions as this app holds them (macOS): the host it starts inherits them,
/// so they show before the host runs, and when it cannot start for want of one.
#[cfg(target_os = "macos")]
fn app_permissions() -> Option<Value> {
    use ec_platform::macos::permissions;
    let state = |granted: bool| if granted { "granted" } else { "missing" };
    Some(json!({
        "screen_recording": state(permissions::screen_capture_granted()),
        "accessibility": state(permissions::accessibility_granted()),
        "system_audio": permissions::system_audio_granted().map_or("unknown", state),
    }))
}

#[cfg(not(target_os = "macos"))]
fn app_permissions() -> Option<Value> {
    None
}

/// A successful launch must leave the panel able to stop sharing.
const START_CHECK: std::time::Duration = std::time::Duration::from_secs(3);

fn start_args(args: &Value) -> Result<Vec<&str>, String> {
    let mut launch = vec!["host", "--device-args"];
    let Some(value) = args.get("output") else { return Ok(launch) };
    let name = value
        .as_str()
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .ok_or("Choose a display to share.")?;
    if !cfg!(target_os = "linux") {
        return Err("Display selection is only available on Linux.".into());
    }
    launch.extend(["--output", name]);
    Ok(launch)
}

/// Starts `ecran-comun host --device-args` next to this binary, detached. On macOS the app
/// launches it, so the host's permissions are the app's. Its output goes to
/// `host-start.log` beside `host-control.sock` (never a pipe: the host outlives the app);
/// report the last line on an early failure, or finish as soon as the host answers.
fn start(args: &Value) -> Result<(), String> {
    static START: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = START.try_lock().map_err(|_| "Screen sharing is already starting.")?;
    let args = start_args(args)?;
    #[cfg(unix)]
    if ask(&HostRequest::Status)?.is_some() {
        return Err("This computer is already sharing its screen.".into());
    }
    launch(&crate::sibling_binary("ecran-comun"), &args, start_log("host-start.log")?, START_CHECK, |_pid| {
        #[cfg(unix)]
        return matches!(ask(&HostRequest::Status), Ok(Some(status)) if status.pid == Some(_pid));
        #[cfg(not(unix))]
        false
    })
}

/// Starts `program` detached with its output in `log`, and fails with the last line it
/// wrote when it ends before becoming ready.
fn launch(
    program: &std::path::Path,
    args: &[&str],
    log: Option<(std::path::PathBuf, std::fs::File)>,
    timeout: std::time::Duration,
    ready: impl Fn(u32) -> bool + Send + 'static,
) -> Result<(), String> {
    let output = |file: &Option<(std::path::PathBuf, std::fs::File)>| -> Result<std::process::Stdio, String> {
        Ok(match file {
            Some((_, file)) => file.try_clone().map_err(|e| e.to_string())?.into(),
            None => std::process::Stdio::null(),
        })
    };
    let mut command = std::process::Command::new(program);
    #[cfg(unix)]
    command.env(host_control::REQUIRE_CONTROL_ENV, "1");
    let mut child = command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(output(&log)?)
        .stderr(output(&log)?)
        .spawn()
        .map_err(|e| format!("could not start the host ({}: {e})", program.display()))?;
    let started = std::time::Instant::now();
    // A socket read can block longer than the launch deadline. Keep the child
    // handle here so even a stalled status request cannot leave it sharing.
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        while started.elapsed() < timeout {
            let answered = ready(pid);
            if tx.send(answered).is_err() || answered {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    let mut answered = false;
    let error = loop {
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => break format!("Could not check the host process ({error})."),
        };
        if let Some(status) = status {
            let line = log
                .as_ref()
                .and_then(|(path, _)| std::fs::read_to_string(path).ok())
                .and_then(|text| text.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_owned));
            return Err(line.unwrap_or_else(|| format!("the host stopped at once ({status})")));
        }
        if answered && started.elapsed() < timeout {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        answered = match rx.recv_timeout(timeout.saturating_sub(started.elapsed())) {
            Ok(ready) => ready,
            Err(_) => break "The host did not respond in time.".to_owned(),
        };
    };
    // Never use the shared control socket to stop a failed launch. A different
    // host may have taken it since our preflight check.
    if let Err(e) = child.kill() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Err(format!("{error} Could not stop the new host ({e}). Sharing may still be active."));
    }
    child.wait().map_err(|e| format!("{error} Could not confirm the host stopped ({e})."))?;
    Err(format!("{error} The new host was stopped. Check host-start.log."))
}

/// A startup log in the private directory of the host and station sockets.
/// A symlink found there is refused. `None` where there is no socket directory.
#[cfg(unix)]
pub fn start_log(name: &str) -> Result<Option<(std::path::PathBuf, std::fs::File)>, String> {
    use std::os::unix::fs::OpenOptionsExt;

    if !matches!(name, "host-start.log" | "station-start.log") {
        return Err("unrecognized startup log name".into());
    }
    let Ok(socket) = host_control::socket_path() else { return Ok(None) };
    let dir = socket.parent().ok_or("the control socket has no directory")?;
    ec_client::unix_socket::ensure_private_dir(dir)?;
    let path = dir.join(name);
    ec_client::unix_socket::check_owned_entry(&path)?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some((path, file)))
}

#[cfg(not(unix))]
pub fn start_log(_name: &str) -> Result<Option<(std::path::PathBuf, std::fs::File)>, String> {
    Ok(None)
}

/// The System Settings page for one permission: `screen_recording`, `accessibility` or
/// `system_audio` (macOS only).
fn open_privacy(which: &str) -> Result<Value, String> {
    let anchor = match which {
        "screen_recording" => "Privacy_ScreenCapture",
        "accessibility" => "Privacy_Accessibility",
        "system_audio" => "Privacy_AudioCapture",
        _ => return Err(format!("unknown permission {which:?}")),
    };
    if !cfg!(target_os = "macos") {
        return Err("System Settings exist on macOS only".into());
    }
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{anchor}");
    std::process::Command::new("open").arg(url).status().map_err(|e| e.to_string())?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_code_becomes_an_svg_qr_code() {
        let svg =
            qr_svg("ecrancomun://pair?addrs=192.168.1.20:47900,100.101.102.103:47900&pin=123456").unwrap();
        assert!(svg.starts_with("<?xml") && svg.contains("<svg") && svg.contains("#000000"));
    }

    #[cfg(unix)]
    #[test]
    fn the_view_says_whether_the_host_runs_and_carries_the_code() {
        assert_eq!(view(None)["running"], false);
        let status = HostStatus {
            name: "mac".into(),
            pairing: Some(host_control::Pairing {
                pin: "123456".into(),
                uri: "ecrancomun://pair?addrs=10.0.0.2:47900&pin=123456".into(),
                seconds_left: 80,
            }),
            ..HostStatus::default()
        };
        let value = view(Some(status));
        assert_eq!(value["running"], true);
        assert_eq!(value["pairing"]["pin"], "123456");
        assert!(value["pairing"]["qr_svg"].as_str().unwrap().contains("<svg"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_that_stops_at_once_fails_start_with_its_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = |name: &str| {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).unwrap();
            Some((path, file))
        };
        let error = launch(
            std::path::Path::new("/bin/sh"),
            &[
                "-c",
                "echo starting; echo 'ecran-comun: missing macOS permission: Screen Recording' >&2; exit 1",
            ],
            log("fails.log"),
            START_CHECK,
            |_| false,
        )
        .unwrap_err();
        assert_eq!(error, "ecran-comun: missing macOS permission: Screen Recording");
        // A ready host returns immediately, without waiting out START_CHECK.
        launch(std::path::Path::new("/bin/sleep"), &["1"], log("runs.log"), START_CHECK, |_| true).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stalled_status_request_cannot_leave_the_launched_child_running() {
        let (pid_tx, pid_rx) = std::sync::mpsc::channel();
        let (resume, blocked) = std::sync::mpsc::channel::<()>();
        let result = launch(
            std::path::Path::new("/bin/sleep"),
            &["10"],
            None,
            std::time::Duration::from_millis(250),
            move |pid| {
                pid_tx.send(pid).unwrap();
                // Simulate a host that bound the socket and never answered.
                let _ = blocked.recv_timeout(START_CHECK);
                true
            },
        );
        drop(resume);
        assert!(result.unwrap_err().contains("new host was stopped"));
        let pid = pid_rx.try_recv().unwrap();
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists(), "child must be reaped");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_valid_explicit_display_is_forwarded_to_the_host() {
        assert_eq!(start_args(&Value::Null).unwrap(), ["host", "--device-args"]);
        assert_eq!(
            start_args(&json!({"output": "DP-2"})).unwrap(),
            ["host", "--device-args", "--output", "DP-2"]
        );
        for output in [json!(""), json!(null), json!("--synthetic"), json!(true)] {
            assert!(start_args(&json!({"output": output})).is_err());
        }
        assert!(start_log("../unrelated").is_err());
    }

    #[test]
    fn unknown_calls_and_permissions_are_refused() {
        assert!(call("app_host_nope", &Value::Null).is_err());
        assert!(call("app_open_privacy", &json!({ "which": "camera" })).is_err());
        assert_eq!(call("app_platform", &Value::Null).unwrap(), json!(std::env::consts::OS));
    }
}
