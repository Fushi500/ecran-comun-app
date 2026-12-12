//! The Tauri side: the main and quick windows, the tray, the quick menu shortcut, and the
//! `state` event (every second while a window is visible, and right after each command).

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ec_app::args::{self, Launch};
use ec_app::control;
use serde_json::Value;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};

const MAIN: &str = "main";
const QUICK: &str = "quick";
const STATE_EVENT: &str = "state";
const QUICK_WIDTH: f64 = 420.0;
const QUICK_HEIGHT: f64 = 520.0;

/// App-wide state shared by the commands and the window events.
struct Shared {
    /// A tray icon is up, so the app stays when its last window closes. Set only once the
    /// icon was added.
    tray: AtomicBool,
    #[cfg(target_os = "linux")]
    binds: Mutex<Option<ec_client::linux::control::HyprBinds>>,
    #[cfg(not(target_os = "linux"))]
    #[allow(dead_code)]
    binds: Mutex<Option<()>>,
}

/// The page's only command: `backend.call(name, args)`. Names starting with `app_` are the
/// app's own; every other name is a control request forwarded to the running station.
#[tauri::command]
async fn call(
    app: AppHandle,
    window: tauri::WebviewWindow,
    name: String,
    args: Option<Value>,
) -> Result<Value, String> {
    match name.as_str() {
        "app_close" => {
            window.close().map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "app_fit" if window.label() == QUICK => {
            // The quick window takes its content's height, within reason (L-156). GTK (Linux)
            // ignores a resize of a window that is not resizable, and Hyprland keeps a
            // floating window's size unless its minimum or maximum says otherwise: the window
            // is resizable, with both pinned to the size, so it grows and shrinks with its
            // content and the user still cannot drag it.
            let height = args.as_ref().and_then(|a| a.get("height")).and_then(Value::as_f64);
            let size =
                tauri::LogicalSize::new(QUICK_WIDTH, height.unwrap_or(QUICK_HEIGHT).clamp(160.0, 900.0));
            window.set_min_size(Some(size)).map_err(|e| e.to_string())?;
            window.set_max_size(Some(size)).map_err(|e| e.to_string())?;
            window.set_size(size).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "app_open_main" => {
            show_main(&app);
            Ok(Value::Null)
        }
        "app_open_quick" => {
            show_quick(&app);
            Ok(Value::Null)
        }
        "app_saved_computers" => {
            tauri::async_runtime::spawn_blocking(control::saved_computers).await.map_err(|e| e.to_string())?
        }
        "app_start_station" => {
            let result =
                tauri::async_runtime::spawn_blocking(start_station).await.map_err(|e| e.to_string())?;
            push_state(&app);
            result
        }
        name if name.starts_with("app_host_") || name == "app_open_privacy" || name == "app_platform" => {
            let args = args.unwrap_or(Value::Null);
            let name = name.to_owned();
            tauri::async_runtime::spawn_blocking(move || ec_app::host::call(&name, &args))
                .await
                .map_err(|e| e.to_string())?
        }
        _ => {
            let is_state = name == "state";
            let args = args.unwrap_or(Value::Null);
            let result = tauri::async_runtime::spawn_blocking(move || control::forward(&name, args))
                .await
                .map_err(|e| e.to_string())?;
            if !is_state {
                push_state(&app);
            }
            result
        }
    }
}

/// Emits a fresh `state` event (off the calling thread: the endpoint may take a moment).
fn push_state(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = app.emit(STATE_EVENT, control::state_event());
    });
}

/// An explicit request from the page. Return the station snapshot only once it
/// accepts commands, so even the first launch can go straight into pairing.
fn start_station() -> Result<Value, String> {
    // Both windows can ask to start the same station. Serialize the initial probe,
    // spawn and readiness check so a second request never clobbers the first log.
    static START: Mutex<()> = Mutex::new(());
    let _guard = START.lock().map_err(|_| "the previous station launch failed")?;
    let probe = || ready_station(|name| control::forward(name, Value::Null));
    if let Some(state) = probe()? {
        return Ok(state);
    }
    let path = ec_app::sibling_binary("ecran-comun");
    launch_station(
        Command::new(&path).arg("station"),
        ec_app::host::start_log("station-start.log")?,
        Duration::from_secs(8),
        probe,
    )
}

/// A stopped station still serves its socket. Resume it there, surfacing its
/// actual startup error (for example an invalid station.json). Only an absent
/// socket warrants starting a new process.
fn ready_station(mut call: impl FnMut(&str) -> Result<Value, String>) -> Result<Option<Value>, String> {
    let mut state = match call("state") {
        Err(e) if e.starts_with("no station is running") => return Ok(None),
        other => other?,
    };
    if state["running"] == false {
        call("start")?;
        state = call("state")?;
    }
    if state["running"] != true {
        return Err("The station did not start.".into());
    }
    Ok(Some(state))
}

/// The station may outlive the app. A private file keeps startup diagnostics
/// available without leaving the station writing to a closed pipe.
fn launch_station(
    command: &mut Command,
    log: Option<(std::path::PathBuf, std::fs::File)>,
    timeout: Duration,
    mut probe: impl FnMut() -> Result<Option<Value>, String>,
) -> Result<Value, String> {
    let path = command.get_program().to_string_lossy().into_owned();
    let (log, stderr) = match log {
        Some((path, file)) => (Some(path), Stdio::from(file)),
        None => (None, Stdio::null()),
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("could not start the station ({path}: {e})"))?;
    let started = Instant::now();
    let result = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            // An independently launched station may have won the single-instance lock.
            if status.success()
                && let Some(state) = probe()?
            {
                return Ok(state);
            }
            let line = log
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| text.lines().rev().find(|line| !line.trim().is_empty()).map(str::to_owned));
            return Err(line.unwrap_or_else(|| format!("The station exited during startup ({status}).")));
        }
        match probe() {
            Ok(Some(state)) => break Ok(state),
            Err(error) => break Err(error),
            Ok(None) if started.elapsed() >= timeout => {
                break Err(
                    "The station did not respond in time. Try again or check station-start.log.".into()
                );
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    result
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let built = WebviewWindowBuilder::new(app, MAIN, WebviewUrl::App("index.html".into()))
        .title("Ecran comun")
        .inner_size(1120.0, 900.0)
        .min_inner_size(360.0, 480.0)
        .build();
    if let Err(e) = built {
        eprintln!("ecran-comun-app: could not open the menu window: {e}");
    }
}

fn show_quick(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(QUICK) {
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let built = WebviewWindowBuilder::new(app, QUICK, WebviewUrl::App("quick.html".into()))
        .title("Ecran comun quick menu")
        .inner_size(QUICK_WIDTH, QUICK_HEIGHT)
        // Resizable with the minimum and maximum at the size: see `app_fit`.
        .min_inner_size(QUICK_WIDTH, QUICK_HEIGHT)
        .max_inner_size(QUICK_WIDTH, QUICK_HEIGHT)
        .resizable(true)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .center()
        .focused(true)
        .build();
    if let Err(e) = built {
        eprintln!("ecran-comun-app: could not open the quick menu: {e}");
    }
}

/// Opens what a launch asked for.
fn open(app: &AppHandle, launch: Launch) {
    if launch.quick {
        show_quick(app);
    }
    if launch.main_window() {
        show_main(app);
    }
}

/// Whether a desktop tray can show the icon. On Linux an AppIndicator icon is added without
/// error even when nothing shows it, so the session bus is asked for a StatusNotifierWatcher
/// (`dbus-send`, part of D-Bus, at most 1 s). The question starts before the app is built, so
/// the answer is usually there by setup; a tray counts only when the bus says yes.
#[cfg(target_os = "linux")]
struct TrayProbe(Option<std::process::Child>);

#[cfg(target_os = "linux")]
impl TrayProbe {
    fn start() -> Self {
        let child = Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--reply-timeout=1000",
                "--dest=org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus.NameHasOwner",
                "string:org.kde.StatusNotifierWatcher",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        TrayProbe(child.ok())
    }

    fn tray_host(self) -> bool {
        match self.0.map(std::process::Child::wait_with_output) {
            Some(Ok(out)) => {
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("boolean true")
            }
            _ => false,
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct TrayProbe;

#[cfg(not(target_os = "linux"))]
impl TrayProbe {
    fn start() -> Self {
        TrayProbe
    }

    fn tray_host(self) -> bool {
        true
    }
}

fn add_tray(app: &AppHandle, probe: TrayProbe) -> tauri::Result<()> {
    if !probe.tray_host() {
        return Err(tauri::Error::Io(std::io::Error::other("no tray is running on this desktop")));
    }
    // The shortcut shows only here, next to "Quick menu" (Ctrl+Alt+0, on macOS ⌃⌥0).
    let quick = MenuItem::with_id(app, "quick", "Quick menu", true, Some("Ctrl+Alt+0"))?;
    let open = MenuItem::with_id(app, "open", "Open Ecran comun", true, None::<&str>)?;
    let quit_keys = cfg!(target_os = "macos").then_some("Cmd+Q");
    let quit = MenuItem::with_id(app, "quit", "Quit", true, quit_keys)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&quick, &open, &separator, &quit])?;
    // A left click opens the quick menu, a right click this menu. Linux trays (AppIndicator)
    // report no clicks: there any click opens this menu.
    let mut tray = TrayIconBuilder::with_id("ecran-comun")
        .tooltip("Ecran comun")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_quick(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "quick" => show_quick(app),
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// Registers Ctrl+Alt+0 for the rest of the desktop (the station's video window catches it
/// itself). Hyprland: a runtime bind, removed when the app exits.
#[cfg(target_os = "linux")]
fn register_shortcut(app: &AppHandle) {
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        eprintln!(
            "ecran-comun-app: not a Hyprland session; open the quick menu with `ecran-comun-app --quick`"
        );
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("ecran-comun-app: no Ctrl+Alt+0 bind ({e})");
            return;
        }
    };
    let mut binds = ec_client::linux::control::HyprBinds::default();
    let command = format!("{} --quick", exe.display());
    for problem in binds.bind_commands(
        [(ec_client::quick_menu::hotkey(), command)],
        "open the quick menu with `ecran-comun-app --quick`",
    ) {
        eprintln!("ecran-comun-app: {problem}");
    }
    *app.state::<Shared>().binds.lock().expect("binds lock") = Some(binds);
}

#[cfg(target_os = "macos")]
fn register_shortcut(app: &AppHandle) {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    if let Err(e) = app.global_shortcut().register(quick_shortcut()) {
        eprintln!("ecran-comun-app: could not register Ctrl+Alt+0: {e}");
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn register_shortcut(_app: &AppHandle) {}

#[cfg(target_os = "macos")]
fn quick_shortcut() -> tauri_plugin_global_shortcut::Shortcut {
    use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};
    Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Digit0)
}

fn remove_shortcut(app: &AppHandle) {
    #[cfg(target_os = "linux")]
    if let Some(mut binds) = app.state::<Shared>().binds.lock().expect("binds lock").take() {
        binds.clear();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = app;
}

/// Runs the app until Quit (tray), or until its last window closes. Returns the exit code.
pub fn run(launch: Launch) -> i32 {
    let mut tray_probe = launch.tray.then(TrayProbe::start);
    let builder = tauri::Builder::default()
        // First, so a second launch hands its options over before anything else starts.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            open(app, args::parse_forwarded(&argv));
        }));
    #[cfg(target_os = "macos")]
    let builder = builder.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(|app, shortcut, event| {
                if shortcut == &quick_shortcut()
                    && event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed
                {
                    show_quick(app);
                }
            })
            .build(),
    );
    let app = builder
        .manage(Shared { tray: AtomicBool::new(false), binds: Mutex::new(None) })
        .invoke_handler(tauri::generate_handler![call])
        .setup(move |app| {
            let handle = app.handle().clone();
            let mut launch = launch;
            if let Some(probe) = tray_probe.take() {
                match add_tray(&handle, probe) {
                    Ok(()) => handle.state::<Shared>().tray.store(true, Ordering::Relaxed),
                    Err(e) => {
                        // Without the icon nothing could open a window or quit: open the menu.
                        eprintln!("ecran-comun-app: no tray icon ({e}); opening the menu window");
                        launch.tray = false;
                    }
                }
            }
            register_shortcut(&handle);
            open(&handle, launch);
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let visible =
                        handle.webview_windows().values().any(|window| window.is_visible().unwrap_or(false));
                    if visible {
                        let _ = handle.emit(STATE_EVENT, control::state_event());
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(e) => {
            eprintln!("ecran-comun-app: {e}");
            return 1;
        }
    };
    app.run_return(|app, event| match event {
        // With a tray icon the app stays when its last window closes; Quit ends it.
        RunEvent::ExitRequested { code: None, api, .. }
            if app.state::<Shared>().tray.load(Ordering::Relaxed) =>
        {
            api.prevent_exit()
        }
        RunEvent::Exit => remove_shortcut(app),
        _ => {}
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn start_resumes_only_a_stopped_station_and_returns_fresh_state() {
        let mut calls = Vec::new();
        let state = ready_station(|name| {
            calls.push(name.to_owned());
            Ok(if name == "start" { Value::Null } else { json!({"running": calls.len() > 1, "hosts":[]}) })
        })
        .unwrap();
        assert_eq!(calls, ["state", "start", "state"]);
        assert_eq!(state, Some(json!({"running": true, "hosts":[]})));
        assert!(
            ready_station(|name| {
                assert_eq!(name, "state");
                Ok(json!({"running": true}))
            })
            .unwrap()
            .is_some()
        );
        assert_eq!(ready_station(|_| Err("no station is running".into())), Ok(None));
        assert_eq!(ready_station(|_| Err("bad socket".into())), Err("bad socket".into()));
        assert_eq!(
            ready_station(|name| if name == "state" {
                Ok(json!({"running":false}))
            } else {
                Err("invalid station.json".into())
            }),
            Err("invalid station.json".into())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_station_that_exits_before_its_socket_is_ready_reports_the_cause() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("station-start.log");
        let file = std::fs::File::create(&path).unwrap();
        let error = launch_station(
            Command::new("/bin/sh")
                .args(["-c", "echo starting >&2; echo 'SDL video unavailable' >&2; exit 1"]),
            Some((path, file)),
            Duration::from_secs(5),
            || Ok(None),
        )
        .unwrap_err();
        assert_eq!(error, "SDL video unavailable");
    }

    #[cfg(unix)]
    #[test]
    fn cold_start_waits_for_the_control_endpoint_and_times_out_if_it_never_appears() {
        let mut calls = 0;
        let state = launch_station(
            Command::new("/bin/sh").args(["-c", "sleep 1"]),
            None,
            Duration::from_secs(5),
            || {
                calls += 1;
                Ok((calls > 1).then(|| json!({"running":true})))
            },
        )
        .unwrap();
        assert_eq!(state["running"], true);
        assert_eq!(calls, 2);
        let error =
            launch_station(Command::new("/bin/sh").args(["-c", "sleep 1"]), None, Duration::ZERO, || {
                Ok(None)
            })
            .unwrap_err();
        assert!(error.contains("did not respond"));
    }
}
