//! The Linux (Hyprland) station: the Windows station's behaviour on SDL3 and VA-API.
//!
//! One UI thread owns SDL, the decoder and the audio stream; the QUIC clients run on a
//! tokio runtime and wake it with an SDL user event. `ecran-comun station start|stop|
//! switch N|quit` talks to it over a Unix socket, and Hyprland binds run those commands
//! while the stream window is hidden.

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use ec_clipboard::sync::ClipboardHub;
use ec_core::client::ClientEvent;
use ec_core::identity::Identity;
use ec_core::proto::Fingerprint;
use ec_core::proto::input::Input;
use ec_core::proto::msg::{DeviceInfo, Setup, SubscribeResult, TransferKind, device_caps};
use ec_platform::cursor_map::HostPoint;
use tokio::runtime::Runtime;

use super::control::{self, ControlReply, ControlRequest, HyprBinds, Request};
use super::cursors::{CursorHandle, Cursors};
use super::keymap::{self, sdl_mods};
use super::sdl::{self, Mode, Sdl, Window};
use super::tray::{self, TrayIcon};
use super::vaapi::{Decoder, Picture};
use super::zero_copy;
use crate::audio_worker::AudioWorker;
use crate::capture::{Capture, Outcome};
use crate::config::Config;
use crate::control_api::{self, HostSlot, PrimaryTarget, Response, StationState};
use crate::extender;
use crate::network::{self, Extra, ExtraChange, ExtraMode, Network, Queued, Wake};
use crate::own_host;
use crate::pacing::{Decoded, FileLog, FrameLog, Pacing};
use crate::pointer::Layout;
use crate::settings;
use crate::setups::{self, Receiver as SetupReceiver, Stamp};
use crate::station::{Action, Station};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A switch between hosts that shows no picture this long goes back to the local desktop.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(3);
/// The longest wait between two keyframe requests while losses keep coming. Every frame
/// until the keyframe is thrown away, so a longer wait is a frozen picture.
const MAX_RECOVER_GAP: Duration = Duration::from_secs(1);

/// The shortest time Quit stays up, so the request that asked for it gets its answer.
const QUIT_FLOOR: Duration = Duration::from_millis(200);

/// How long Quit waits for the connections to close.
const QUIT_WAIT: Duration = Duration::from_secs(2);

const TEMPLATE: &[u8] = b"{\n  \"local_slot\": 4,\n  \"hosts\": [],\n  \"hotkeys\": {}\n}\n";

/// Runs the station until Quit. `dir` holds `station.json`, the identity and the logs.
pub fn run(dir: &Path) -> Result<()> {
    // One station per user: an exclusive lock held for the life of the process (the kernel
    // drops it if the station crashes). A second launch, even while the first is still
    // starting, leaves the running station alone.
    let socket = control::socket_path()?;
    let lock_dir = socket.parent().expect("socket has a parent");
    fs::create_dir_all(lock_dir)?;
    let lock = fs::File::create(lock_dir.join("station.lock"))?;
    if let Err(fs::TryLockError::WouldBlock) = lock.try_lock() {
        eprintln!("Station: already running; use its tray icon or `ecran-comun station switch N`");
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=Ecran comun", "Ecran comun", "Already running: use the tray icon."])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        return Ok(());
    }
    let _lock = lock;
    fs::create_dir_all(dir)?;
    let path = dir.join("station.json");
    match OpenOptions::new().create_new(true).write(true).open(&path) {
        Ok(mut file) => file.write_all(TEMPLATE)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    // SDL first: it is dropped last, after the runtime and its tasks that push wake events.
    let sdl = Sdl::init()?;
    let window = Window::new()?;
    // Two worker threads suffice for the station's QUIC I/O, tray, and control sockets (the
    // default spawns one thread per hardware thread: 24 threads on a 12C/24T desktop).
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let wake: Wake = Arc::new(sdl.waker());
    let (requests_tx, requests) = std_mpsc::channel();
    let (control_tx, control_requests) = std_mpsc::channel();
    {
        let _guard = runtime.enter();
        control::listen(requests_tx.clone(), wake.clone())?;
        control::listen_json(control_tx.clone(), wake.clone())?;
    }
    let detected_device = ec_platform::device_info::detect(device_caps::STATION | device_caps::EXTEND);
    let own_fingerprint = Identity::load(&dir.join("identity")).ok().map(|id| id.fingerprint);
    let tray_state = tray::State {
        running: false,
        local: 4,
        shown: 4,
        hosts: vec![],
        resolution: Default::default(),
        max_mbps: 0,
        present_without_vsync: true,
        hotkeys: None,
        devices: Default::default(),
        output: None,
        input: None,
        extendable: vec![],
        extending: None,
    };
    let tray = match runtime.block_on(TrayIcon::spawn(tray_state, requests_tx, wake.clone())) {
        Ok(tray) => Some(tray),
        Err(e) => {
            eprintln!("No tray icon ({e}); use `ecran-comun station ...` instead");
            None
        }
    };
    eprintln!("Station: SDL video {}, renderer {}", sdl.video_driver(), window.renderer_name());
    let frame_log = if std::env::var_os("EC_FRAME_LOG").is_some_and(|value| value == "1") {
        let unix =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        match FrameLog::create(dir, &utc_stamp(unix), Instant::now()) {
            Ok(log) => Some(log),
            Err(e) => {
                eprintln!("Station: could not open the frame log in {}: {e}", dir.display());
                None
            }
        }
    } else {
        None
    };
    let mut app = App {
        config: Config::parse("{}")?,
        path,
        runtime,
        wake,
        requests,
        control_tx,
        control_requests,
        detected_device: detected_device.clone(),
        device_info: detected_device,
        own_fingerprint,
        setup_receiver: SetupReceiver::new(),
        selection_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        network: None,
        notice: None,
        extender_refused: None,
        clipboard: None,
        stopping: None,
        quit_by: None,
        station: Station::new([]),
        binds: HyprBinds::default(),
        tray,
        tray_dirty: true,
        devices: Default::default(),
        restart_pending: false,
        capture: Capture::default(),
        focused: false,
        logged_tearing: false,
        wayland: sdl.video_driver() == "wayland",
        media: Media {
            window,
            stats: Stats::default(),
            frame_log,
            trace: Trace::default(),
            decoder: None,
            zero_copy: None,
            pending_frame: None,
            decoded: false,
            last_frame: None,
            last_request: None,
            recover_gap: Duration::from_millis(300),
            audio: sdl::start_audio_worker(),
            audio_fallback: false,
            cursor_ready: false,
            showing: false,
            switching: false,
            switch_deadline: None,
        },
        cursor: HostCursor::default(),
        sdl,
    };
    app.refresh_devices();
    let _ = app.load_config();
    // Unlike the Windows tray, the Linux station starts right away.
    if let Err(e) = app.start() {
        app.report(&e.to_string());
    }
    let result = app.run();
    app.stop();
    app.binds.clear();
    if let Some(tray) = &app.tray {
        // The timeout is built inside the runtime: tokio's timer needs its context.
        let shutdown = tray.shutdown();
        let _ = app.runtime.block_on(async { tokio::time::timeout(Duration::from_secs(1), shutdown).await });
    }
    control::remove_control_socket();
    control::remove_socket();
    result
}

/// Which way a frame reached the screen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FramePath {
    ZeroCopy,
    Copy,
}

/// Rolling numbers printed every 10 s while a host is shown.
#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    /// Video packets received (complete access units from the network).
    received: u32,
    decoded: u32,
    presented: u32,
    /// The path of the last decoded frame.
    path: Option<FramePath>,
    last_received: Option<Instant>,
    /// The longest time between two received packets in this window.
    longest_gap: Duration,
    /// Access unit in to the picture leaving the decoder (before the GPU wait).
    decode: Vec<Duration>,
    /// From there to a texture ready to draw: the map and EGL import (zero-copy), or the
    /// GPU to system memory copy and the texture upload. Both include the wait for the
    /// GPU to finish decoding.
    import: Vec<Duration>,
    /// `SDL_RenderPresent`.
    present: Vec<Duration>,
    pacing: Pacing,
}

/// `p`-quantile of `v` in milliseconds (0 when empty).
/// Maps the audible slot to a configured host slot: the extender view ([`network::EXTEND_SLOT`])
/// shows `extending`'s extra display, so that host is the one shown.
fn shown_host_slot(audible: Option<u8>, extending: Option<u8>) -> Option<u8> {
    match audible {
        Some(network::EXTEND_SLOT) => extending,
        other => other,
    }
}

fn quantile_ms(v: &mut [Duration], p: f64) -> f64 {
    v.sort_unstable();
    v.get(((v.len() as f64 * p) as usize).min(v.len().saturating_sub(1)))
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// `2026-11-24T12:34:56Z` for a Unix time in seconds.
fn utc_stamp(unix_secs: u64) -> String {
    let (days, rest) = (unix_secs / 86_400, unix_secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3_600, rest % 3_600 / 60, rest % 60)
}

impl Stats {
    /// Counts one received video packet and tracks the longest gap between two.
    fn receive(&mut self, now: Instant) {
        self.received += 1;
        self.pacing.packet();
        if let Some(last) = self.last_received.replace(now) {
            self.longest_gap = self.longest_gap.max(now.saturating_duration_since(last));
        }
    }

    /// The summary line (without the audio part) for a window of `elapsed`.
    fn line(&mut self, stamp: &str, host: &str, elapsed: Duration) -> String {
        let (path, import) = match self.path {
            Some(FramePath::ZeroCopy) => ("zero-copy", "import"),
            Some(FramePath::Copy) => ("copy", "copy+upload"),
            None => ("none", "import"),
        };
        let stage = |name: &str, v: &mut Vec<Duration>| {
            format!("{name} {:.2}/{:.2} ms", quantile_ms(v, 0.5), quantile_ms(v, 0.95))
        };
        let (decode, imported, present) = (
            stage("decode", &mut self.decode),
            stage(import, &mut self.import),
            stage("present", &mut self.present),
        );
        let pacing = &mut self.pacing;
        let spread = |v: &mut Vec<Duration>| {
            format!("{:.1}/{:.1}/{:.1}", quantile_ms(v, 0.5), quantile_ms(v, 0.95), quantile_ms(v, 1.0))
        };
        let frame_to_frame = spread(&mut pacing.frame_to_frame);
        let arrival = format!(
            "{:.1}/{:.1}",
            quantile_ms(&mut pacing.arrival_to_present, 0.5),
            quantile_ms(&mut pacing.arrival_to_present, 0.95)
        );
        format!(
            "{stamp} {host}: path {path}; frames received {} decoded {} presented {} ({:.1} fps), longest gap {:.0} ms; median/p95: {decode}, {imported}, {present}; wakes {}, max per wake {}, replaced {}; frame-to-frame median/p95/max {frame_to_frame} ms; arrival-to-present median/p95 {arrival} ms; busy {}%",
            self.received,
            self.decoded,
            self.presented,
            f64::from(self.presented) / elapsed.as_secs_f64(),
            self.longest_gap.as_secs_f64() * 1e3,
            pacing.wakes,
            pacing.max_per_wake,
            pacing.replaced,
            pacing.busy_percent(elapsed),
        )
    }

    fn report(&mut self, host: &str, audio: Option<(u32, u32)>) {
        let since = *self.since.get_or_insert_with(|| {
            // The window starts here, so the time waited before it does not count.
            self.pacing.reset_wait();
            Instant::now()
        });
        let elapsed = since.elapsed();
        if elapsed < Duration::from_secs(10) {
            return;
        }
        let unix =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let line = self.line(&utc_stamp(unix), host, elapsed);
        eprintln!(
            "{line}; {}",
            audio.map_or("no audio".into(), |(target, stutters)| format!(
                "audio delay {target} ms, {stutters} stutters so far"
            )),
        );
        *self = Self {
            since: Some(Instant::now()),
            last_received: self.last_received,
            path: self.path,
            pacing: self.pacing.next_window(),
            ..Self::default()
        };
    }
}

/// Where the time of one switch goes: first packet, first decoded picture, exported,
/// window shown, presented.
#[derive(Default)]
struct Trace {
    packet: Option<Instant>,
    decoded: Option<Instant>,
    exported: Option<Instant>,
    show: Option<Duration>,
    present: Option<Duration>,
}

struct Media {
    window: Window,
    trace: Trace,
    stats: Stats,
    /// `EC_FRAME_LOG=1`: one row per decoded frame.
    frame_log: Option<FileLog>,
    decoder: Option<Decoder>,
    /// Whether the zero-copy path is in use this session: decided at the first frame (None
    /// until then) and turned off for good by the first failure.
    zero_copy: Option<bool>,
    /// Latest decoded VA-API surface waiting for coalesced export right before `present`.
    pending_frame: Option<PendingFrame>,
    /// A frame was uploaded since the last present.
    decoded: bool,
    last_frame: Option<u32>,
    last_request: Option<Instant>,
    /// The shortest time between two keyframe requests for lost video.
    recover_gap: Duration,
    /// Dedicated playback thread (dropped before `Sdl::drop` calls `SDL_Quit()`).
    audio: AudioWorker,
    /// The open stream plays on the default because the chosen output was missing.
    audio_fallback: bool,
    /// A picture of the shown host is on the window, so the cursor can be drawn over it.
    cursor_ready: bool,
    showing: bool,
    /// Switching between two hosts: the window stays up and drops input until the new
    /// host's first frame is presented.
    switching: bool,
    /// While switching: give up and show the local desktop at this time.
    switch_deadline: Option<Instant>,
}

struct PendingFrame {
    slot: u8,
    index: u32,
    arrival: Instant,
    decode_done: Instant,
}

impl Media {
    fn discard_failed_decoder(&mut self) {
        if self.decoder.take().is_some_and(|decoder| decoder.probing_display()) {
            // Recover at the next keyframe using FFmpeg's default device.
            // A user-selected device is never marked as a display probe.
            eprintln!(
                "Video: the display GPU could not decode this stream, trying the default VA-API device"
            );
            self.zero_copy = Some(false);
            self.window.disable_zero_copy();
        }
        self.pending_frame = None;
        self.decoded = false;
        self.last_frame = None;
    }

    fn reset_video(&mut self) {
        self.stats = Stats::default();
        // Keep the VA-API decoder (opening one costs 100-200 ms on the laptop); the next
        // stream starts at a keyframe after the flush.
        if let Some(decoder) = &mut self.decoder {
            decoder.flush();
        }
        self.pending_frame = None;
        self.decoded = false;
        self.last_frame = None;
        self.last_request = None;
        self.recover_gap = Duration::from_millis(300);
        self.cursor_ready = false;
    }
}

/// Where the shown host's cursor is and what it looks like.
#[derive(Clone, Copy)]
struct CursorInfo {
    x: u16,
    y: u16,
    ref_width: u16,
    ref_height: u16,
    shape_id: u32,
    visible: bool,
}

#[derive(Default)]
struct HostCursor {
    shapes: Cursors,
    /// The newest state of the shown host; `None` until it sends one (an old host never does,
    /// and the station then stays on relative motion).
    state: Option<CursorInfo>,
    /// The shape set on the window, so it is set again only when it changes.
    shown: Option<CursorHandle>,
    /// The mode of the shown host was logged (once per activation).
    logged: bool,
}

struct App {
    config: Config,
    path: PathBuf,
    runtime: Runtime,
    wake: Wake,
    requests: std_mpsc::Receiver<(Request, control::Reply)>,
    control_tx: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    control_requests: std_mpsc::Receiver<(ControlRequest, ControlReply)>,
    detected_device: DeviceInfo,
    device_info: DeviceInfo,
    own_fingerprint: Option<Fingerprint>,
    setup_receiver: SetupReceiver,
    /// Shared monotonic selection epoch passed to each `Network` and `AudioWorker` so
    /// restarts never collide and direct network-to-audio delivery drops stale hosts at once.
    selection_epoch: Arc<std::sync::atomic::AtomicU64>,
    network: Option<Network>,
    /// The latest failed switch, for the menus (cleared by the next switch or picture).
    notice: Option<control_api::Notice>,
    /// The host (by fingerprint) that refused this screen's extender identity, until the
    /// extender connects, or the station stops or starts again.
    extender_refused: Option<Fingerprint>,
    /// The clipboard, while the station runs and `clipboard` is not off in its config.
    clipboard: Option<ClipboardHub<u8>>,
    stopping: Option<tokio::task::JoinHandle<()>>,
    quit_by: Option<Instant>,
    station: Station,
    binds: HyprBinds,
    tray: Option<TrayIcon>,
    tray_dirty: bool,
    /// The audio devices the tray offers.
    devices: settings::Devices,
    /// A setting changed while running: start again once the stop has finished.
    restart_pending: bool,
    capture: Capture,
    focused: bool,
    /// The note that tearing is not available through SDL was printed.
    logged_tearing: bool,
    /// SDL drives a Wayland window (not the offscreen test driver).
    wayland: bool,
    media: Media,
    /// Its cursors are SDL objects: dropped before `sdl`.
    cursor: HostCursor,
    // Last: SDL shuts down after every SDL object above is gone.
    sdl: Sdl,
}

impl App {
    fn run(&mut self) -> Result<()> {
        loop {
            let mut budget = 256;
            // Compute the exact earliest timer deadline instead of polling at 1000 Hz during
            // switches or 4 Hz while idle: every external event wakes `sdl.wait` immediately
            // via `SDL_PushEvent`.
            let now = Instant::now();
            let mut timeout: i32 = if self.stopping.is_some() || self.restart_pending { 50 } else { 5_000 };
            let quit_due = self.quit_by.map(|by| {
                if self.stopping.is_none() {
                    by.checked_sub(QUIT_WAIT - QUIT_FLOOR).unwrap_or(by)
                } else {
                    by
                }
            });
            let earliest_due = [
                self.capture.position_due(),
                self.capture.reconcile_due(),
                self.media.switch_deadline,
                quit_due,
            ]
            .into_iter()
            .flatten()
            .min();
            if let Some(due) = earliest_due {
                let wait = due.saturating_duration_since(now);
                let ms = i32::try_from(wait.as_millis().saturating_add(1)).unwrap_or(timeout);
                timeout = timeout.min(ms.max(1));
            }
            let waiting = Instant::now();
            let mut first = Some(self.sdl.wait(timeout));
            self.media.stats.pacing.waited(waiting.elapsed());
            while budget > 0 {
                let event = match first.take() {
                    Some(event) => event,
                    None => self.sdl.poll(),
                };
                let Some(event) = event else { break };
                budget -= 1;
                if self.sdl_event(&event) {
                    self.quit();
                }
            }
            if let Some(input) = self.capture.due_position(Instant::now()) {
                self.forward(input);
            }
            if let Some((x, y)) = self.capture.due_reconcile(Instant::now()) {
                self.media.window.warp(x, y);
            }
            while let Ok((request, reply)) = self.requests.try_recv() {
                let result = match request {
                    Request::Start if self.stopping.is_some() || self.quit_by.is_some() => {
                        Err("the station is still stopping; start it again in a moment".into())
                    }
                    Request::Start if !self.station.running() => self.start(),
                    Request::Start => Ok(()),
                    Request::Stop => {
                        // An explicit Stop also cancels a restart a settings change asked for.
                        self.restart_pending = false;
                        self.stop();
                        Ok(())
                    }
                    Request::Switch(slot, at) => self.user_switch(slot, at),
                    Request::Extend(slot) => self.extend(slot),
                    Request::Quit => {
                        self.quit();
                        Ok(())
                    }
                    Request::SetResolution(r) => self.change_setting(|f| settings::set_resolution(f, r)),
                    Request::SetMaxMbps(mbps) => self.change_setting(|f| settings::set_max_mbps(f, mbps)),
                    Request::SetPresentWithoutVsync(on) => self.set_present_without_vsync(on),
                    Request::SetHotkeys(h) => self.change_setting(|f| settings::set_hotkeys(f, h)),
                    Request::SetAudioOutput(key) => self.change_audio_output(key),
                    Request::SetAudioInput(key) => {
                        crate::config::edit_file(&self.path, |f| settings::set_input(f, key))
                            .map_err(Into::into)
                            .and_then(|()| self.load_config())
                    }
                    Request::OpenConfig => std::process::Command::new("xdg-open")
                        .arg(&self.path)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .map(drop)
                        .map_err(|e| format!("xdg-open: {e}").into()),
                };
                // Also shown on the desktop: a Hyprland bind runs the request without a terminal.
                if let Err(e) = &result {
                    self.report(&e.to_string());
                }
                let _ = reply.send(result.map_err(|e| e.to_string()));
            }
            while let Ok((request, reply)) = self.control_requests.try_recv() {
                self.handle_control_request(request, reply);
            }
            if self.media.switch_deadline.is_some_and(|at| Instant::now() >= at) {
                let target = self.station.audible_host();
                let name = target.map(|slot| self.host_name(slot)).unwrap_or_default();
                let detail = target.map(|slot| self.no_picture_reason(slot)).unwrap_or_default();
                let local = self.config.local_slot;
                self.switch_failed(target, detail.clone());
                let notice = self.notice.take();
                self.switch(local, Instant::now());
                self.notice = notice;
                self.report(&format!("{name}: {detail} Showing this machine's desktop."));
            }
            if let Some(network) = self.network.as_mut() {
                let _guard = self.runtime.enter();
                network.poll_own_host();
            }
            for _ in 0..256 {
                let Some(event) = self.network.as_mut().and_then(Network::receive) else { break };
                if let Err(e) = self.host_event(event) {
                    let target = self.station.audible_host();
                    self.switch_failed(target, e.to_string());
                    let notice = self.notice.take();
                    let local = self.config.local_slot;
                    self.switch(local, Instant::now());
                    self.notice = notice;
                    self.report(&e.to_string());
                }
                // Show the first frame of any switch (desktop-to-host or host-to-host)
                // immediately instead of sitting behind trailing queued events, then re-wake
                // so remaining events drain next turn.
                if self.station.awaiting_presentation() && self.media.pending_frame.is_some() {
                    (self.wake)();
                    break;
                }
            }
            self.export_pending_frame();
            self.media.stats.pacing.end_wake();
            if let Err(e) = self.present() {
                let local = self.config.local_slot;
                self.switch(local, Instant::now());
                self.report(&e.to_string());
            }
            if self.stopping.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
                self.stopping = None;
            }
            if self.restart_pending && self.stopping.is_none() && self.quit_by.is_none() {
                self.restart_pending = false;
                if let Err(e) = self.start() {
                    self.report(&e.to_string());
                }
            }
            self.sync_tray();
            // QUIT_FLOOR lets the control socket deliver the answer to `station quit` first.
            if self.quit_by.is_some_and(|by| {
                let now = Instant::now();
                (self.stopping.is_none() && now + QUIT_WAIT >= by + QUIT_FLOOR) || now >= by
            }) {
                return Ok(());
            }
        }
    }

    /// Writes a setting to station.json; a running station stops and starts again with it.
    fn change_setting(
        &mut self,
        change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Result<()> {
        crate::config::edit_file(&self.path, change)?;
        if self.station.running() {
            self.stop();
            self.restart_pending = true;
        }
        // Loaded now, so the tray shows the new value even if a Stop cancels the restart.
        self.load_config()
    }

    fn current_selection_epoch(&self) -> Option<u64> {
        self.network.as_ref().map(|n| n.epoch.load(std::sync::atomic::Ordering::Acquire))
    }

    /// A new audio output, applied live: only the audio stream reopens.
    fn change_audio_output(&mut self, key: Option<String>) -> Result<()> {
        crate::config::edit_file(&self.path, |f| settings::set_output(f, key))?;
        self.load_config()?;
        if self.station.audible_host().is_some() {
            let (id, note) = sdl::resolve_output_device(self.config.audio.output.as_deref());
            if let Some(note) = &note {
                eprintln!("Audio: {note}");
            }
            self.media.audio_fallback = note.is_some();
            let sel = self.current_selection_epoch();
            let unmute = !self.media.audio.is_muted();
            self.media.audio.reopen(id, sel, unmute);
        } else {
            self.media.audio_fallback = false;
            self.media.audio.close();
        }
        Ok(())
    }

    /// After a hotplug: a stream on a chosen output that went away moves to the default, and
    /// one that fell back (either at resolve time or when the worker's open failed) moves to
    /// the chosen output when it comes back. Also recovers if initial open failed so later
    /// hotplug events are never ignored while playback is requested.
    /// `removed` is the SDL device a removal event names: when it is the one the stream is
    /// bound to, the stream reopens even if a device with the same name is there again
    /// (a Bluetooth headset changing profile replaces its device under the same name).
    fn follow_output_device(&mut self, removed: Option<u32>) {
        let want_audio = !self.media.audio.is_muted();
        let open = self.media.audio.has_open_stream();
        if !want_audio && !open {
            return;
        }
        let Some(chosen) = &self.config.audio.output else {
            let lost = removed.is_some_and(|id| self.media.audio.bound_to(id));
            if want_audio && (!open || lost) && self.station.audible_host().is_some() {
                let (id, _) = sdl::resolve_output_device(None);
                let sel = self.current_selection_epoch();
                self.media.audio.reopen(id, sel, true);
            }
            return;
        };
        let present = self.devices.outputs.iter().any(|(key, _)| key == chosen);
        let lost = removed.is_some_and(|id| self.media.audio.bound_to(id));
        let on_fallback = self.media.audio_fallback || self.media.audio.fell_back();
        let need_reopen = (want_audio && !open) || lost || present == on_fallback;
        if need_reopen {
            eprintln!(
                "Audio: output {chosen:?} {}",
                match (want_audio && !open, lost, present) {
                    (true, _, true) => "is available; opening it",
                    (true, _, false) => "is unavailable; using the default",
                    (false, true, true) => "was replaced; reopening it",
                    (false, _, true) => "is back; using it again",
                    (false, _, false) => "went away; using the default",
                }
            );
            if self.station.audible_host().is_some() {
                let (id, note) = sdl::resolve_output_device(Some(chosen.as_str()));
                if let Some(note) = &note {
                    eprintln!("Audio: {note}");
                }
                self.media.audio_fallback = note.is_some();
                let sel = self.current_selection_epoch();
                self.media.audio.reopen(id, sel, want_audio);
            } else {
                self.media.audio_fallback = false;
                self.media.audio.close();
            }
        }
    }

    /// Lists the audio devices again (at start and when one comes or goes).
    fn refresh_devices(&mut self) {
        let pairs =
            |recording| sdl::audio_devices(recording).into_iter().map(|name| (name.clone(), name)).collect();
        self.devices = settings::Devices { outputs: pairs(false), inputs: pairs(true) };
        self.tray_dirty = true;
    }

    /// Writes the setting and applies it to the running window; no reconnect is needed.
    fn set_present_without_vsync(&mut self, on: bool) -> Result<()> {
        crate::config::edit_file(&self.path, |f| settings::set_present_without_vsync(f, on))?;
        // Only this field: the rest of the running configuration (hosts, slots) stays what
        // the network was started with.
        self.config.video.present_without_vsync = on;
        self.apply_vsync();
        self.tray_dirty = true;
        Ok(())
    }

    fn apply_vsync(&mut self) {
        let vsync = !self.config.video.present_without_vsync;
        if !self.media.window.set_vsync(vsync) {
            eprintln!("Station: the renderer cannot switch vsync {}", if vsync { "on" } else { "off" });
        }
        if self.config.video.present_without_vsync {
            if !self.logged_tearing {
                self.logged_tearing = true;
                eprintln!(
                    "Presenting without vsync. SDL 3 has no tearing hint for Wayland (wp_tearing_control_v1), so \
                     frames reach the compositor at once but only a compositor that allows tearing shows them \
                     before its next refresh; on Hyprland see the README (general:allow_tearing and a window rule)"
                );
            }
        } else {
            eprintln!("Presenting on the screen's vertical blank");
        }
    }

    fn sync_tray(&mut self) {
        if !self.tray_dirty {
            return;
        }
        self.tray_dirty = false;
        let Some(tray) = &mut self.tray else { return };
        let local = self.config.local_slot;
        let state = tray::State {
            running: self.station.running(),
            local,
            shown: self.station.audible_host().unwrap_or(local),
            hosts: self.config.hosts.values().map(|h| (h.slot, h.name.clone())).collect(),
            resolution: self.config.video.resolution,
            max_mbps: self.config.video.max_mbps,
            present_without_vsync: self.config.video.present_without_vsync,
            hotkeys: crate::config::HotkeyScheme::of(&self.config.hotkeys),
            output: settings::output_selected(&self.config, &self.devices),
            input: settings::input_selected(&self.config, &self.devices),
            devices: self.devices.clone(),
            extendable: self
                .network
                .as_ref()
                .map(|n| {
                    n.links
                        .iter()
                        .filter(|(slot, link)| {
                            **slot != network::EXTEND_SLOT
                                && extender::choose_display(&link.displays, &[]).is_some()
                        })
                        .filter_map(|(slot, _)| self.config.hosts.get(slot).map(|h| (*slot, h.name.clone())))
                        .collect()
                })
                .unwrap_or_default(),
            extending: self
                .network
                .as_ref()
                .filter(|_| self.station.audible_host() == Some(network::EXTEND_SLOT))
                .and_then(|n| n.extending),
        };
        tray.update(state);
    }

    fn quit(&mut self) {
        self.stop();
        if self.quit_by.is_none() {
            self.quit_by = Some(Instant::now() + QUIT_WAIT);
        }
    }

    /// Prints an error and shows it as a desktop notification.
    fn report(&mut self, message: &str) {
        self.release_inputs(self.station.audible_host());
        eprintln!("Station: {message}");
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=Ecran comun", "Ecran comun", message])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    /// Returns true to quit.
    fn sdl_event(&mut self, event: &sdl::Event) -> bool {
        // SAFETY: the union member read matches the event type checked first.
        let kind = unsafe { event.r#type };
        let own = |id: u32| id == self.media.window.id();
        unsafe {
            match sdl3_sys::events::SDL_EventType(kind) {
                sdl::QUIT => return true,
                sdl::CLOSE if own(event.window.windowID.0) => {
                    // Closing the stream window shows the local desktop; it does not quit.
                    let local = self.config.local_slot;
                    self.switch(local, Instant::now());
                }
                sdl::LEAVE_FULLSCREEN if own(event.window.windowID.0) => {
                    eprintln!("Station: the compositor took fullscreen away; asking for it again");
                    self.media.window.refullscreen();
                }
                sdl::RESIZED | sdl::PIXEL_SIZE_CHANGED if own(event.window.windowID.0) => {
                    // The fullscreen size arrives after the window is shown: the pointer's
                    // confinement and the mapping follow the real picture, and the picture is
                    // drawn again at the new size.
                    self.sync_pointer();
                    if self.media.showing
                        && let Err(e) = self.media.window.present()
                    {
                        eprintln!("Station: {e}");
                    }
                }
                sdl::AUDIO_ADDED | sdl::AUDIO_REMOVED => {
                    let removed = (kind == sdl::AUDIO_REMOVED.0).then_some(event.adevice.which.0);
                    self.refresh_devices();
                    self.follow_output_device(removed);
                }
                sdl::FOCUS_GAINED if own(event.window.windowID.0) => {
                    self.focused = true;
                    self.update_capture();
                }
                sdl::FOCUS_LOST if own(event.window.windowID.0) => {
                    self.focused = false;
                    self.release_inputs(self.station.audible_host());
                    self.update_capture();
                }
                sdl::KEY_DOWN | sdl::KEY_UP => {
                    let key = event.key;
                    let held = sdl_mods(key.r#mod.0);
                    let outcome = keymap::vk(key.scancode.0)
                        .map_or(Outcome::Nothing, |vk| self.capture.key_vk(vk, key.down, key.repeat, held));
                    match outcome {
                        Outcome::Forward(input) => self.forward(input),
                        Outcome::Switch(slot) => {
                            if let Err(e) = self.user_switch(slot, Instant::now()) {
                                self.report(&e.to_string());
                            }
                        }
                        Outcome::QuickMenu => crate::quick_menu::open(),
                        Outcome::Nothing => {}
                    }
                }
                sdl::MOTION => {
                    let motion = event.motion;
                    if self.station.audible_host() == Some(network::EXTEND_SLOT) {
                        // The extender screen takes absolute positions: the pointer is where
                        // it is on this screen.
                        if let Some((x, y, w, h)) = self.media.window.to_picture(motion.x, motion.y)
                            && let Some(input) = self.capture.picture_position(x, y, w, h)
                        {
                            self.forward(input);
                        }
                    } else if self.capture.absolute() {
                        if let Some(input) = self.capture.position(motion.x, motion.y, Instant::now()) {
                            self.forward(input);
                        }
                    } else {
                        for input in self.capture.motion(motion.xrel, motion.yrel) {
                            self.forward(input);
                        }
                    }
                }
                sdl::BUTTON_DOWN | sdl::BUTTON_UP => {
                    let button = event.button;
                    // A click goes where the pointer is now, not where the last position sent was.
                    if let Some(input) =
                        self.capture.position_before_click(button.x, button.y, Instant::now())
                    {
                        self.forward(input);
                    }
                    if let Some(input) = self.capture.button(button.button, button.down) {
                        self.forward(input);
                    }
                }
                sdl::WHEEL => {
                    let wheel = event.wheel;
                    let flip = if wheel.direction == sdl::WHEEL_FLIPPED { -1.0 } else { 1.0 };
                    if let Some(input) =
                        self.capture.position_before_click(wheel.mouse_x, wheel.mouse_y, Instant::now())
                    {
                        self.forward(input);
                    }
                    for input in self.capture.scroll(wheel.x * flip, wheel.y * flip) {
                        self.forward(input);
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn forward(&self, input: Input) {
        if let (Some(slot), Some(network)) = (self.station.audible_host(), &self.network)
            && !self.media.switching
        {
            network.send(slot, input);
        }
    }

    fn load_config(&mut self) -> Result<()> {
        let json = fs::read_to_string(&self.path)?;
        self.config = Config::parse(&json).map_err(|e| format!("{}: {e}", self.path.display()))?;
        self.device_info =
            control_api::effective_device_info(self.detected_device.clone(), &self.config.device);
        self.tray_dirty = true;
        Ok(())
    }

    fn station_state(&self) -> StationState {
        let hosts = self
            .config
            .hosts
            .values()
            .map(|h| {
                let link = self.network.as_ref().and_then(|n| n.links.get(&h.slot));
                let connected = link.is_some_and(|l| l.connected);
                let health = link.map(|l| l.health).unwrap_or_default();
                // Stopped: no link, so offline.
                let mut status =
                    if link.is_some() { health.status(connected) } else { control_api::HostStatus::Offline };
                let mut reason = (status == control_api::HostStatus::Refused)
                    .then(|| control_api::refusal_text(false).to_owned());
                if self.extender_refused == Some(h.fingerprint) {
                    status = control_api::HostStatus::Refused;
                    reason = Some(control_api::refusal_text(true).to_owned());
                }
                HostSlot {
                    slot: h.slot,
                    name: h.name.clone(),
                    address: h.address,
                    fingerprint: h.fingerprint,
                    connected,
                    status,
                    last_seen_ms: health.last_seen_ms,
                    reason,
                }
            })
            .collect();
        StationState {
            device: self.device_info.clone(),
            roster: self.config.devices.clone(),
            arrangement: self.config.screens.clone(),
            primary: control_api::shown_primary(&self.config, self.shown_host()),
            running: self.station.running(),
            local_slot: self.config.local_slot,
            hosts,
            notice: self.notice.clone(),
        }
    }

    /// Remembers that the switch to `slot` (a configured slot or [`network::EXTEND_SLOT`])
    /// failed, so the menus show it: `detail` is the line under "Couldn't switch to".
    fn switch_failed(&mut self, slot: Option<u8>, detail: String) {
        let host_slot = shown_host_slot(slot, self.network.as_ref().and_then(|n| n.extending));
        let host = host_slot.and_then(|s| self.config.hosts.get(&s)).map(|h| h.fingerprint);
        self.notice =
            Some(control_api::Notice { kind: control_api::NoticeKind::SwitchFailed, message: detail, host });
    }

    fn no_picture_reason(&self, slot: u8) -> String {
        network::no_picture_reason(
            self.network.as_ref(),
            &self.config,
            slot,
            self.extender_refused,
            &self.host_name(slot),
        )
    }

    /// The configured host slot whose screen is shown: the extended host while extending.
    fn shown_host(&self) -> Option<u8> {
        shown_host_slot(self.station.audible_host(), self.network.as_ref().and_then(|n| n.extending))
    }

    fn primary_fingerprint(&self) -> Option<Fingerprint> {
        match control_api::shown_primary(&self.config, self.shown_host()) {
            PrimaryTarget::Host(fp) => Some(fp),
            PrimaryTarget::This => self.own_fingerprint,
        }
    }

    fn broadcast_setup(&mut self, setup: Setup) {
        self.setup_receiver.mark_applied(&setup);
        if let Some(network) = &self.network {
            network.send_setup(&setup);
        }
    }

    /// Saves a changed arrangement to `station.json` and broadcasts its setup.
    fn save_screens(&mut self, next: setups::Arrangement, setup: Option<Setup>) -> Response {
        match crate::config::edit_file(&self.path, |f| settings::set_screens(f, &next)) {
            Ok(()) => {
                let side = self.own_side();
                self.config.screens = next;
                if let Some(setup) = setup {
                    self.notice_unreached(&setup);
                    self.broadcast_setup(setup);
                }
                self.follow_own_side(side);
                Response::Ok
            }
            Err(e) => Response::error(e),
        }
    }

    /// A picked setup that no connected host can bring to a device it names shows the
    /// failed-switch notice instead of nothing; one that reaches them all clears it.
    fn notice_unreached(&mut self, setup: &Setup) {
        let reached: Vec<&str> =
            self.network.as_ref().map(|n| n.reached_devices().collect()).unwrap_or_default();
        self.notice = own_host::notice_after(self.notice.take(), setup, &self.device_info.name, reached);
    }

    /// The side of the host's main display this screen's extender goes, from its own entry
    /// in the arrangement (right when it has none).
    fn own_side(&self) -> setups::Side {
        self.config.screens.get(&self.device_info.name).map_or(setups::Side::Right, |s| s.side)
    }

    /// After the arrangement changed: when this screen extends a host and its own side is no
    /// longer `before`, connects the extender again so the host makes its display on the new
    /// side (the host places a display only when it makes it).
    fn follow_own_side(&mut self, before: setups::Side) {
        if self.own_side() == before {
            return;
        }
        let Some(network) = &self.network else { return };
        let (Some(slot), Some(mut extra)) = (network.extending, network.extra.clone()) else { return };
        let Some(display) = network.links.get(&network::EXTEND_SLOT).map(|l| l.display_id) else { return };
        let ExtraMode::Extend { side, .. } = &mut extra.mode else { return };
        *side = self.own_side();
        if let Err(e) = self.start_extender(slot, display, extra) {
            eprintln!("Extender: {e}");
        }
    }

    fn follow_extra(&mut self, setup: &Setup) -> Result<()> {
        let Some(network) = self.network.as_mut() else { return Ok(()) };
        let (target, reason) = match network.extra_change(self.station.audible_host(), &self.config, setup) {
            Ok(None) => return Ok(()),
            Ok(Some(ExtraChange::Desktop)) => {
                self.switch(self.config.local_slot, Instant::now());
                return Ok(());
            }
            Ok(Some(ExtraChange::Keep)) => {
                self.notice = None;
                return Ok(());
            }
            Ok(Some(ExtraChange::Replace { slot, extra })) => {
                let host = &self.config.hosts[&slot];
                match network.follow_display(host, extra.mode, self.extender_refused) {
                    Ok(display) => {
                        self.notice = None;
                        return self.start_extender(slot, display, extra);
                    }
                    Err(reason) => (Some(slot), reason),
                }
            }
            Err(reason) => (None, reason),
        };
        // Nothing was torn down. A later assignment can still reach this screen.
        let warning = format!("{reason} Still showing {}.", self.host_name(network::EXTEND_SLOT));
        self.switch_failed(target, warning.clone());
        self.report(&warning);
        Ok(())
    }

    fn broadcast_follow_setup(&mut self) {
        let Some(primary) = self.primary_fingerprint() else { return };
        if let Some(setup) = setups::follow_setup(&self.config.screens, primary, Stamp::now()) {
            self.broadcast_setup(setup);
        }
    }

    fn handle_control_request(&mut self, request: ControlRequest, reply: ControlReply) {
        let response = match request {
            ControlRequest::Api(control_api::Request::State) => Response::State(self.station_state()),
            ControlRequest::Api(control_api::Request::Start) => {
                if self.stopping.is_some() || self.quit_by.is_some() {
                    Response::error("the station is still stopping; start it again in a moment")
                } else if !self.station.running() {
                    match self.start() {
                        Ok(()) => Response::Ok,
                        Err(e) => Response::error(e.to_string()),
                    }
                } else {
                    Response::Ok
                }
            }
            ControlRequest::Api(control_api::Request::Stop) => {
                self.restart_pending = false;
                self.stop();
                Response::Ok
            }
            ControlRequest::Api(control_api::Request::Primary { host }) => {
                let slot = match host {
                    PrimaryTarget::This => Ok(self.config.local_slot),
                    // This machine's own host is its own desktop.
                    PrimaryTarget::Host(fp) if Some(fp) == self.own_fingerprint => Ok(self.config.local_slot),
                    PrimaryTarget::Host(fp) => control_api::host_slot_by_fingerprint(&self.config, fp)
                        .ok_or_else(|| "host is not configured in station.json".to_owned()),
                };
                match slot.and_then(|s| self.user_switch(s, Instant::now()).map_err(|e| e.to_string())) {
                    Ok(()) => Response::Ok,
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::Screen { name, mode, place, target, side }) => {
                let mut next = self.config.screens.clone();
                match control_api::apply_screen(
                    &mut next,
                    &name,
                    setups::Screen { mode, place, target, side },
                    self.primary_fingerprint(),
                    Stamp::now(),
                ) {
                    Ok(setup) => self.save_screens(next, setup),
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::Screens { screens }) => {
                let mut next = self.config.screens.clone();
                match control_api::apply_screens(
                    &mut next,
                    &screens,
                    self.primary_fingerprint(),
                    Stamp::now(),
                ) {
                    Ok(setup) => self.save_screens(next, setup),
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::Show { name, host }) => {
                let main_shown = match control_api::shown_primary(&self.config, self.station.audible_host()) {
                    PrimaryTarget::Host(fp) => Some(fp),
                    PrimaryTarget::This => None,
                };
                let mut next = self.config.screens.clone();
                match control_api::apply_show(&mut next, &name, host, main_shown, Stamp::now()) {
                    Ok(setup) => self.save_screens(next, Some(setup)),
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::Rename { name }) => {
                let mut next_device = self.device_info.clone();
                let mut next_overrides = self.config.device.clone();
                match control_api::apply_rename(&mut next_device, &mut next_overrides, &name) {
                    Ok(changed) => {
                        match crate::config::edit_file(&self.path, |f| settings::set_device_name(f, &name)) {
                            Ok(()) => {
                                self.config.device = next_overrides;
                                self.device_info = next_device;
                                if changed && self.station.running() {
                                    self.stop();
                                    self.restart_pending = true;
                                }
                                Response::Ok
                            }
                            Err(e) => Response::error(e),
                        }
                    }
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::ChangeProduct { name, product }) => {
                let mut next_device = self.device_info.clone();
                let mut next_overrides = self.config.device.clone();
                let mut next_roster = self.config.devices.clone();
                match control_api::apply_change_product(
                    &mut next_device,
                    &mut next_overrides,
                    &mut next_roster,
                    &name,
                    product,
                ) {
                    Ok(change) => {
                        let save = crate::config::edit_file(&self.path, |f| {
                            if change.own_device {
                                settings::set_device_product(f, product);
                            }
                            if change.roster_changed {
                                settings::set_devices(f, &next_roster);
                            }
                        });
                        match save {
                            Ok(()) => {
                                self.config.device = next_overrides;
                                self.device_info = next_device;
                                self.config.devices = next_roster;
                                if change.own_device && self.station.running() {
                                    self.stop();
                                    self.restart_pending = true;
                                }
                                Response::Ok
                            }
                            Err(e) => Response::error(e),
                        }
                    }
                    Err(e) => Response::error(e),
                }
            }
            ControlRequest::Api(control_api::Request::ExtendHere { host }) => {
                match control_api::host_slot_by_fingerprint(&self.config, host) {
                    Some(slot) => {
                        self.extend(slot).map_or_else(|e| Response::error(e.to_string()), |_| Response::Ok)
                    }
                    None => Response::error("That computer is not paired here."),
                }
            }
            ControlRequest::Api(control_api::Request::PairExtender { host, pin }) => {
                let dir = self.path.parent().expect("station config has a parent");
                let _guard = self.runtime.enter();
                crate::station_control::pair_extender(
                    &self.config,
                    host,
                    pin,
                    || load_identity_named(&dir.join("identity-extender"), "extender"),
                    self.control_tx.clone(),
                    self.wake.clone(),
                    reply,
                );
                return;
            }
            ControlRequest::FinishPairExtender { host } => {
                if self.extender_refused == Some(host) {
                    self.extender_refused = None;
                    if self.notice.as_ref().is_some_and(|notice| {
                        notice.host == Some(host) && notice.kind == control_api::NoticeKind::SwitchFailed
                    }) {
                        self.notice = None;
                    }
                }
                Response::Ok
            }
            ControlRequest::Api(control_api::Request::PairHost { address, pin }) => {
                let _guard = self.runtime.enter();
                crate::station_control::pair_host(
                    &self.path,
                    &address,
                    pin,
                    load_identity,
                    self.control_tx.clone(),
                    self.wake.clone(),
                    reply,
                );
                return;
            }
            ControlRequest::FinishPairHost {
                reservation: _reservation,
                address,
                fingerprint,
                name,
                own_fingerprint,
            } => {
                self.own_fingerprint = Some(own_fingerprint);
                let save = crate::config::try_edit_file(&self.path, |f| {
                    control_api::upsert_host_in_config(f, address, fingerprint, &name)
                });
                match save {
                    Ok(_) => {
                        if self.station.running() {
                            self.stop();
                            self.restart_pending = true;
                        }
                        match self.load_config() {
                            Ok(()) => Response::Ok,
                            Err(e) => Response::error(e.to_string()),
                        }
                    }
                    Err(e) => Response::error(e),
                }
            }
        };
        let _ = reply.send(response);
    }

    fn start(&mut self) -> Result<()> {
        // A new start tries every host again: old problems no longer stand.
        self.notice = None;
        self.extender_refused = None;
        self.load_config()?;
        self.apply_vsync();
        // Even with no remote hosts the control link to our own host lets us
        // arrange a phone or tablet paired to this machine.
        let local_only = self.config.hosts.is_empty();
        let dir = self.path.parent().expect("station config has a parent").to_owned();
        let identity = Arc::new(load_identity(&dir.join("identity"))?);
        self.own_fingerprint = Some(identity.fingerprint);
        let hotkeys = self.config.switch_bindings();
        self.capture.set_bindings(hotkeys.iter().copied());
        // Hyprland binds only for a real Wayland window: an offscreen test run must
        // not add binds to the desktop it runs beside.
        if local_only {
            self.binds.clear();
        } else if self.wayland && std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            let exe = std::env::current_exe()?;
            for problem in self.binds.bind(&exe, hotkeys) {
                self.report(&problem);
            }
        } else {
            eprintln!(
                "No Hyprland binds (not a Hyprland Wayland session): the switch chords work only while the stream is in front, or with `ecran-comun station switch N`"
            );
        }
        let _guard = self.runtime.enter();
        let screen = self.media.window.screen();
        let limits = self.config.video.limits(0, screen);
        eprintln!(
            "Video: asking hosts for at most {}x{}{} (screen {}x{})",
            limits.max_width,
            limits.max_height,
            if limits.max_kbps > 0 {
                format!(", {} Mbit/s", self.config.video.max_mbps)
            } else {
                String::new()
            },
            screen.0,
            screen.1
        );
        let network = Network::new(
            &self.config,
            identity,
            &dir,
            screen,
            self.device_info.clone(),
            self.wake.clone(),
            self.selection_epoch.clone(),
            self.media.audio.ingest(),
        );
        self.clipboard = crate::station::start_clipboard(
            // Not for an offscreen test run: it must not reach the desktop it runs beside.
            !local_only && self.config.clipboard && self.wayland,
            &dir.join("incoming"),
            None,
        );
        if let Some(hub) = &self.clipboard {
            // Known to the hub before the first event of the connection reaches it.
            for (&slot, link) in &network.links {
                hub.set_peer(slot, link.client.clipboard_sender(), None);
            }
        }
        self.network = Some(network);
        self.station = Station::with_local(
            self.config.hosts.keys().copied().chain([network::EXTEND_SLOT]),
            self.config.local_slot,
        );
        // Pre-warm the VA-API HEVC decoder at station start so the first switch does not pay
        // 30-200 ms of cold libva / DRM / FFmpeg initialization on the critical path.
        if !local_only && self.media.decoder.is_none() {
            let zero_copy = self.zero_copy_choice();
            if let Ok(decoder) = self.media.window.open_decoder(zero_copy) {
                self.media.decoder = Some(decoder);
            }
        }
        self.station.start();
        eprintln!(
            "Station started: {} host(s), local slot {}",
            self.config.hosts.len(),
            self.config.local_slot
        );
        Ok(())
    }

    fn stop(&mut self) {
        let actions = self.station.stop();
        self.apply(actions);
        // Stopped shows this device's own desktop: a failed switch no longer stands.
        self.notice = None;
        self.extender_refused = None;
    }

    /// Local initiation is the only path that can open a screen and load its own identity.
    fn extend(&mut self, slot: u8) -> Result<()> {
        if !self.station.running() {
            return Err("the station is stopped; run `ecran-comun station start`".into());
        }
        let host = self.config.hosts.get(&slot).ok_or_else(|| format!("slot {slot} has no host"))?;
        let network = self.network.as_ref().ok_or("not connected")?;
        let own = self.config.screens.get(&self.device_info.name).copied().unwrap_or_default();
        let mode = ExtraMode::Extend { place: own.place, side: own.side };
        let display = network.extra_display(host, mode)?;
        if network.extending == Some(slot) && network.interactive(network::EXTEND_SLOT) {
            return Ok(());
        }
        let dir = self.path.parent().expect("station config has a parent");
        let id = Arc::new(load_identity_named(&dir.join("identity-extender"), "extender")?);
        eprintln!(
            "Extender identity {} (the host must trust it: pair it once, see README)",
            ec_core::proto::fingerprint_hex(&id.fingerprint)
        );
        if self.station.audible_host() == Some(network::EXTEND_SLOT) {
            self.switch(self.config.local_slot, Instant::now());
        }
        self.start_extender(slot, display, Extra { id, mode, view_only: false })?;
        self.switch(network::EXTEND_SLOT, Instant::now());
        Ok(())
    }

    fn start_extender(&mut self, slot: u8, display: u8, extra: Extra) -> Result<()> {
        let replacing = self.station.audible_host() == Some(network::EXTEND_SLOT);
        if replacing {
            self.release_inputs(Some(network::EXTEND_SLOT));
        }
        let screen = self.media.window.screen();
        let network = self.network.as_mut().ok_or("not connected")?;
        {
            let _guard = self.runtime.enter();
            network.start_extender(
                extra,
                &self.config.hosts[&slot],
                display,
                screen,
                self.clipboard.as_ref(),
            );
        }
        if replacing {
            // The slot did not change, but its source did. Retire queued frames, reset
            // the decoder and deadline, and suppress input until a new frame arrives.
            self.apply(vec![Action::RequestKeyframe(network::EXTEND_SLOT)]);
        }
        Ok(())
    }

    fn extend_next_display(&mut self, taken: u8) -> Result<bool> {
        let Some(network) = self.network.as_mut() else { return Ok(false) };
        let (Some(slot), Some(extra), Some(next)) =
            (network.extending, network.extra.clone(), network.next_extender_display(taken))
        else {
            return Ok(false);
        };
        eprintln!("{} display {taken} is taken; trying display {next}", self.config.hosts[&slot].name);
        self.start_extender(slot, next, extra)?;
        Ok(true)
    }

    fn user_switch(&mut self, slot: u8, at: Instant) -> Result<()> {
        if !self.station.running() {
            return Err("the station is stopped; run `ecran-comun station start`".into());
        }
        if slot != self.config.local_slot && !self.config.hosts.contains_key(&slot) {
            return Err(format!("slot {slot} has no host in {}", self.path.display()).into());
        }
        // No check of an earlier refusal: the host takes the display for the station that shows
        // it when its owner is unwatched, and refuses again on Activate if not.
        self.switch(slot, at);
        Ok(())
    }

    fn switch(&mut self, slot: u8, at: Instant) {
        // A new switch replaces the notice of a failed one.
        self.notice = None;
        // Leaving an extra screen (including Off, failure and timeout) is not a
        // new primary selection. Never send a competing setup to the other screens.
        let leaving_extra =
            self.station.audible_host() == Some(network::EXTEND_SLOT) && slot == self.config.local_slot;
        let actions = self.station.switch(slot, at);
        let switched = !actions.is_empty();
        self.apply(actions);
        if switched && slot != network::EXTEND_SLOT && !leaving_extra {
            self.broadcast_follow_setup();
        }
    }

    fn apply(&mut self, actions: Vec<Action>) {
        if actions.is_empty() {
            return;
        }
        self.tray_dirty = true;
        self.media.trace = Trace::default();
        // Key-ups and button-ups go to the host being left before capture changes.
        for action in &actions {
            if let Action::Deactivate(slot) = action {
                self.release_inputs(Some(*slot));
            }
        }
        let target = self.station.audible_host();
        if let Some(network) = &self.network {
            network.select(target);
        }
        // Dispatch Activate / RequestKeyframe to the network immediately so the remote host
        // wakes and begins hardware IDR encoding in parallel with local station cleanup.
        let mut requested_keyframe = false;
        for action in &actions {
            match *action {
                Action::Activate(network::EXTEND_SLOT) => {}
                Action::Activate(slot) => {
                    if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
                        link.client.activate(true);
                    }
                }
                Action::RequestKeyframe(slot) => {
                    if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
                        link.client.request_keyframe(link.display_id);
                        requested_keyframe = true;
                    }
                }
                _ => {}
            }
        }
        if let Some(hub) = &self.clipboard {
            // The extender view is not a host's desktop switch: the extender is mirrored already.
            hub.switch_to(target.filter(|&slot| slot != network::EXTEND_SLOT));
        }
        // Between two hosts the window stays up and drops input until the new host's first
        // frame; only the local slot hides it.
        let switching = target.is_some() && self.media.showing;
        // Every host selection must show a picture in time, from the desktop too.
        self.media.switch_deadline = target.map(|_| Instant::now() + SWITCH_TIMEOUT);
        self.media.reset_video();
        if requested_keyframe {
            self.media.last_request = Some(Instant::now());
        }
        self.reset_cursor();
        self.audio_mute(true);
        if switching {
            self.media.switching = true;
            self.capture.set_swallow(true);
        } else {
            self.media.switching = false;
            self.capture.set_swallow(false);
            if self.media.showing {
                self.media.showing = false;
                self.media.window.release_frames();
                self.media.window.show(false);
                self.update_capture();
            }
        }
        for action in actions {
            match action {
                Action::Deactivate(network::EXTEND_SLOT) => {
                    // Leaving the extender view ends it: the host removes its virtual display.
                    if let Some(hub) = &self.clipboard {
                        hub.remove_peer(network::EXTEND_SLOT);
                    }
                    if let Some(client) = self.network.as_mut().and_then(network::Network::stop_extender) {
                        self.runtime.spawn(client.stop());
                    }
                }
                Action::Deactivate(slot) => {
                    self.release_inputs(Some(slot));
                    if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
                        link.client.activate(false);
                    }
                }
                // An extender never activates the host: sound and the active state stay with
                // the station that has them.
                Action::Activate(network::EXTEND_SLOT) => {}
                Action::Activate(_) => {
                    self.audio_mute(false);
                }
                Action::RequestKeyframe(_) => {}
                Action::Disconnect => {
                    self.binds.clear();
                    self.clipboard = None;
                    self.media.window.drop_texture();
                    if let Some(network) = self.network.take() {
                        let wake = self.wake.clone();
                        self.stopping = Some(self.runtime.spawn(async move {
                            network.stop().await;
                            wake();
                        }));
                    }
                    eprintln!("Station stopped");
                }
                Action::ShowDesktop => {}
            }
        }
    }

    /// Capture is on while the window is in front and shows (or is switching to) a host.
    fn update_capture(&mut self) {
        let want =
            self.focused && self.media.showing && (self.media.last_frame.is_some() || self.media.switching);
        if want != self.capture.on() {
            if !want {
                self.release_inputs(self.station.audible_host());
            }
            self.capture.set_on(want);
        }
        self.sync_pointer();
    }

    /// The window and the capture follow the host's cursor: absolute positions with the
    /// host's cursor drawn here while it is visible and a picture is on the window,
    /// otherwise relative motion (or none while not capturing).
    fn sync_pointer(&mut self) {
        let layout = self.cursor_layout();
        let entered = self.capture.set_layout(layout);
        let extender = self.station.audible_host() == Some(network::EXTEND_SLOT);
        let mode = match (self.capture.on(), layout) {
            (false, _) => Mode::Off,
            // The extender screen takes absolute positions in its own picture.
            (true, _) if extender => Mode::Extender,
            (true, None) => Mode::Relative,
            (true, Some(_)) => Mode::Absolute,
        };
        self.media.window.set_mode(mode);
        if layout.is_none() {
            // Focus lost or the host's cursor hidden: the host's cursor shape must not stay
            // on the window.
            self.release_cursor_shape();
        }
        let (Some(layout), Some(state)) = (layout, self.cursor.state) else { return };
        // The shape is drawn at the size of the picture: window points per host pixel.
        let width = u32::try_from(layout.video.width()).unwrap_or(0);
        if let Some(handle) = self.cursor.shapes.get(state.shape_id, width, u32::from(layout.ref_width))
            && self.cursor.shown != Some(handle)
        {
            self.media.window.set_cursor(Some(handle));
            self.cursor.shown = Some(handle);
        }
        self.cursor.shapes.purge(self.cursor.shown);
        if entered {
            // The host's cursor may be somewhere else than this pointer.
            self.reconcile(state);
        }
    }

    /// The layout of absolute mode: the host's cursor is visible, a picture of it is on the
    /// window and input is captured.
    fn cursor_layout(&self) -> Option<Layout> {
        self.station.audible_host()?;
        let state = self.cursor.state.filter(|state| state.visible)?;
        if !self.capture.on()
            || !self.media.cursor_ready
            || self.media.switching
            || state.ref_width == 0
            || state.ref_height == 0
        {
            return None;
        }
        Some(Layout {
            video: self.media.window.video_rect()?,
            ref_width: state.ref_width,
            ref_height: state.ref_height,
        })
    }

    /// Moves the pointer to where the host's cursor is, unless it is already there or the
    /// user is moving it.
    fn reconcile(&mut self, state: CursorInfo) {
        let host =
            HostPoint { x: state.x, y: state.y, ref_width: state.ref_width, ref_height: state.ref_height };
        if let Some((x, y)) = self.capture.reconcile(host, Instant::now()) {
            self.media.window.warp(x, y);
        }
    }

    /// Gives the window SDL's default cursor back if a host's shape is on it.
    fn release_cursor_shape(&mut self) {
        if self.cursor.shown.take().is_some() {
            self.media.window.set_cursor(None);
        }
    }

    /// Forgets the shown host's cursor: relative motion, SDL's default cursor back.
    fn reset_cursor(&mut self) {
        self.release_cursor_shape();
        self.cursor.shapes.clear();
        self.cursor.state = None;
        self.cursor.logged = false;
        self.sync_pointer();
    }

    fn cursor_state(&mut self, slot: u8, info: CursorInfo) {
        self.cursor.state = Some(info);
        // Once per host activation; a host that hides its cursor while typing flips often.
        if !self.cursor.logged {
            self.cursor.logged = true;
            let mode = if info.visible {
                "client-side cursor, absolute positions (host cursor visible)"
            } else {
                "client-side cursor, host cursor hidden, relative motion"
            };
            eprintln!("{}: {mode}", self.host_name(slot));
        }
        self.sync_pointer();
        self.reconcile(info);
    }

    fn audio_mute(&mut self, muted: bool) {
        let device_id = if !muted && !self.media.audio.has_open_stream() {
            let (id, note) = sdl::resolve_output_device(self.config.audio.output.as_deref());
            if let Some(note) = &note {
                eprintln!("Audio: {note}");
            }
            self.media.audio_fallback = note.is_some();
            Some(id)
        } else {
            None
        };
        let sel = if muted { None } else { self.current_selection_epoch() };
        self.media.audio.set_muted(muted, sel, device_id);
    }

    fn release_inputs(&mut self, slot: Option<u8>) {
        let released = self.capture.release();
        if let (Some(slot), Some(network)) = (slot, &self.network) {
            for input in released {
                network.send(slot, input);
            }
        }
    }

    fn request_keyframe(&mut self, slot: u8) {
        if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
            link.client.request_keyframe(link.display_id);
            self.media.last_request = Some(Instant::now());
        }
    }

    /// Remembers a configured host's build and shows a notice when it is not this one's.
    fn remember_build(&self, slot: u8, name: &str, software: &str) {
        let (Some(host), Some(dir)) = (self.config.hosts.get(&slot), self.path.parent()) else { return };
        match crate::peers::record(dir, name, &host.fingerprint, software) {
            Ok(Some(text)) => {
                eprintln!("Station: {text}");
                crate::peers::desktop_notice(&text);
            }
            Ok(None) => {}
            Err(e) => eprintln!("Station: could not record the build of {name}: {e}"),
        }
    }

    fn host_name(&self, slot: u8) -> String {
        if slot == own_host::OWN_SLOT {
            return "this machine's host".to_owned();
        }
        if slot == network::EXTEND_SLOT {
            let host = self.network.as_ref().and_then(|n| n.extending);
            return host
                .and_then(|h| self.config.hosts.get(&h))
                .map_or_else(|| "extender screen".to_owned(), |h| format!("{} (extender screen)", h.name));
        }
        self.config.hosts.get(&slot).map_or_else(|| format!("slot {slot}"), |h| h.name.clone())
    }

    fn host_event(&mut self, queued: Queued) -> Result<()> {
        if self.network.as_mut().is_some_and(|n| !n.accept(&queued)) {
            // An event of an extender client that a retry or the end of the view replaced.
            if let ClientEvent::FileReceived(file) = &queued.event
                && file.kind == TransferKind::Image
            {
                let _ = fs::remove_file(&file.path);
            }
            return Ok(());
        }
        // The link to this machine's own host shares no clipboard: it is the same desktop.
        if let Some(hub) = &self.clipboard
            && queued.slot != own_host::OWN_SLOT
            && self.network.as_ref().is_some_and(|n| n.interactive(queued.slot))
        {
            hub.event(queued.slot, &queued.event);
        } else if let ClientEvent::FileReceived(file) = &queued.event
            && file.kind == TransferKind::Image
        {
            // A host shares its clipboard with this station; with it off the image is not kept.
            let _ = fs::remove_file(&file.path);
        }
        let Queued { slot, epoch, event, .. } = queued;
        let active = self.station.audible_host() == Some(slot);
        let current = self.network.as_ref().is_some_and(|n| n.current(epoch));
        match event {
            ClientEvent::Capabilities(caps) => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.displays = caps.displays;
                    self.tray_dirty = true;
                }
            }
            ClientEvent::Connected { host_name, software, .. } => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.connected = true;
                    link.health.connected(control_api::now_ms());
                }
                self.tray_dirty = true;
                if slot == network::EXTEND_SLOT {
                    self.extender_refused = None;
                }
                eprintln!("Connected to {host_name} ({software})");
                self.remember_build(slot, &host_name, &software);
            }
            ClientEvent::Disconnected { reason } => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.health.disconnected(link.connected, &reason, control_api::now_ms());
                    link.connected = false;
                    link.devices.clear();
                }
                self.tray_dirty = true;
                if slot == network::EXTEND_SLOT && ec_core::client::is_not_trusted(&reason) {
                    // Kept after the extender view ends, so the host's row shows it.
                    self.extender_refused = self
                        .network
                        .as_ref()
                        .and_then(|n| n.extending)
                        .and_then(|s| self.config.hosts.get(&s))
                        .map(|h| h.fingerprint);
                }
                eprintln!("{} disconnected: {reason}", self.host_name(slot));
                if active {
                    // The host releases the old session's held input on disconnect.
                    let _ = self.capture.release();
                    self.media.reset_video();
                    self.reset_cursor();
                    self.audio_mute(true);
                    // A deadline already running (a switch in progress) is kept, not extended.
                    self.media.switch_deadline.get_or_insert(Instant::now() + SWITCH_TIMEOUT);
                    if self.media.showing {
                        self.media.switching = true;
                        self.capture.set_swallow(true);
                    }
                }
            }
            ClientEvent::Subscribed(SubscribeResult::Ok { .. }) => {
                if active {
                    self.request_keyframe(slot);
                    if slot != network::EXTEND_SLOT {
                        self.audio_mute(false);
                    } else if let Some(setup) = self.network.as_mut().and_then(Network::take_pending_extra) {
                        self.follow_extra(&setup)?;
                    }
                }
            }
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id, reason }) => {
                if slot == network::EXTEND_SLOT {
                    let shown = self.network.as_ref().and_then(|n| n.links.get(&slot)).map(|l| l.display_id);
                    // A refusal for a display this extender has already moved on from.
                    if shown != Some(display_id) {
                        return Ok(());
                    }
                    if extender::is_taken(&reason) && self.extend_next_display(display_id)? {
                        return Ok(());
                    }
                }
                eprintln!("{} refused HEVC subscription: {reason}", self.host_name(slot));
                // Only the host being shown reports it: a host that is not shown may refuse
                // until the station switches to it, and the host takes the display then.
                if active {
                    return Err(
                        format!("{} refused the HEVC subscription: {reason}", self.host_name(slot)).into()
                    );
                }
            }
            ClientEvent::Frame { index, keyframe, data, received_at, .. } if active && current => {
                self.media.trace.packet.get_or_insert_with(Instant::now);
                self.video_packet(slot, index, keyframe, &data, received_at)?;
            }
            ClientEvent::FramesLost { .. } if active && current => {
                if let Some(decoder) = &mut self.media.decoder {
                    decoder.flush();
                }
                self.media.pending_frame = None;
                self.media.last_frame = None;
            }
            ClientEvent::CursorShape { id, width, height, hot_x, hot_y, rgba } if active => {
                // A shape that replaces the one on the window must not be destroyed under it.
                if self.cursor.state.is_some_and(|state| state.shape_id == id) {
                    self.media.window.set_cursor(None);
                    self.cursor.shown = None;
                }
                self.cursor.shapes.insert(id, width, height, hot_x, hot_y, rgba);
                self.sync_pointer();
            }
            ClientEvent::CursorState { display_id, x, y, ref_width, ref_height, shape_id, visible }
                if active
                    && current
                    && self
                        .network
                        .as_ref()
                        .and_then(|n| n.links.get(&slot))
                        .is_some_and(|l| l.display_id == display_id) =>
            {
                self.cursor_state(slot, CursorInfo { x, y, ref_width, ref_height, shape_id, visible });
            }
            // `ClientEvent::Audio` is delivered directly from `network::forward` into
            // `AudioWorker` via `AudioIngest`, bypassing the video/UI event queue.
            ClientEvent::Devices(entries) => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.devices = entries.iter().map(|e| e.info.name.clone()).collect();
                }
                let mut next = self.config.devices.clone();
                next.merge(&entries);
                if next != self.config.devices {
                    self.config.devices = next.clone();
                    if let Err(e) = crate::config::edit_file(&self.path, |f| settings::set_devices(f, &next))
                    {
                        eprintln!("Station: could not save devices: {e}");
                    }
                }
            }
            ClientEvent::Setup(setup) if self.setup_receiver.accept(&setup) => {
                let mut next = self.config.screens.clone();
                setups::update_arrangement(&mut next, &setup);
                if next != self.config.screens {
                    self.config.screens = next.clone();
                    if let Err(e) = crate::config::edit_file(&self.path, |f| settings::set_screens(f, &next))
                    {
                        eprintln!("Station: could not save screens: {e}");
                    }
                }
                self.follow_extra(&setup)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn video_packet(
        &mut self,
        slot: u8,
        index: u32,
        keyframe: bool,
        data: &[u8],
        arrival: Instant,
    ) -> Result<()> {
        // Counted before any drop, so packets thrown away while waiting for a keyframe show.
        self.media.stats.receive(Instant::now());
        let continuous = self.media.last_frame.is_some_and(|i| i.wrapping_add(1) == index);
        if !continuous {
            if let Some(decoder) = &mut self.media.decoder {
                decoder.flush();
            }
            self.media.pending_frame = None;
            self.media.last_frame = None;
            if !keyframe {
                self.recover_video(slot);
                return Ok(());
            }
        }
        if self.media.decoder.is_none() {
            let zero_copy = self.zero_copy_choice();
            self.media.decoder = Some(self.media.window.open_decoder(zero_copy)?);
        }
        let decoder = self.media.decoder.as_mut().expect("decoder");
        let started = Instant::now();
        match decoder.decode_only(data) {
            Ok(produced) => {
                self.media.last_frame = Some(index);
                if produced {
                    let frame_out = decoder.frame_out().unwrap_or(started);
                    self.media.trace.decoded.get_or_insert_with(Instant::now);
                    self.media.stats.decoded += 1;
                    self.media.stats.decode.push(frame_out.saturating_duration_since(started));
                    // If an earlier frame in this same wake burst was superseded before
                    // export, account for it in pacing/frame-log without paying GPU sync.
                    if let Some(older) = self.media.pending_frame.replace(PendingFrame {
                        slot,
                        index,
                        arrival,
                        decode_done: frame_out,
                    }) {
                        let replaced_frame = Decoded {
                            index: older.index,
                            arrival: older.arrival,
                            decode_done: older.decode_done,
                            import_done: older.decode_done,
                        };
                        if let Some(prev) = self.media.stats.pacing.decoded(replaced_frame)
                            && let Some(log) = &mut self.media.frame_log
                        {
                            log.row(&prev, None);
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("HEVC frame {index} failed: {e}");
                // Keep last_request, so recover_video's 300 ms throttle holds.
                self.media.discard_failed_decoder();
                self.recover_video(slot);
            }
        }
        Ok(())
    }

    /// Exports the newest pending decoded VA-API surface once per wake cycle (one GPU sync,
    /// one EGL import or CPU download/texture upload right before present).
    fn export_pending_frame(&mut self) {
        let Some(pending) = self.media.pending_frame.take() else { return };
        let Some(decoder) = self.media.decoder.as_mut() else { return };
        let window = &mut self.media.window;
        let mut upload = Ok(());
        let mut path = None;
        let mut import_error = None;
        let exported = decoder.export_pending(|picture| match picture {
            Picture::Nv12(frame) => {
                upload = window.upload(&frame);
                path = Some(FramePath::Copy);
                true
            }
            Picture::Prime(frame) => match window.show_prime(frame) {
                Ok(()) => {
                    path = Some(FramePath::ZeroCopy);
                    true
                }
                Err(e) => {
                    // The decoder copies this same picture next, so the window must not
                    // hold the GPU texture any more (and `path` must not claim it).
                    window.disable_zero_copy();
                    import_error = Some(e);
                    false
                }
            },
        });
        let finished = Instant::now();
        if self.media.zero_copy == Some(true) && !decoder.zero_copy() && import_error.is_none() {
            // The decoder gave up mapping (it logged why): copy for the rest of the session,
            // also in the decoders built after a stream error.
            self.media.zero_copy = Some(false);
        }
        if let Some(e) = import_error {
            // Not a stream error: the decoder state is fine. It copied this picture and
            // takes the copy path from now on, so no keyframe is needed.
            eprintln!("Video: zero-copy is off for this session: {e}; copying frames to system memory");
            decoder.disable_zero_copy();
            self.media.zero_copy = Some(false);
        }
        match exported.map_err(|e| e.to_string()).and_then(|ok| upload.map(|()| ok)) {
            Ok(true) => {
                if let Some(path) = path {
                    self.media.trace.exported.get_or_insert(finished);
                    self.media.decoded = true;
                    let stats = &mut self.media.stats;
                    stats.path = Some(path);
                    stats.import.push(finished.saturating_duration_since(pending.decode_done));
                    let frame = Decoded {
                        index: pending.index,
                        arrival: pending.arrival,
                        decode_done: pending.decode_done,
                        import_done: finished,
                    };
                    if let Some(replaced) = stats.pacing.decoded(frame)
                        && let Some(log) = &mut self.media.frame_log
                    {
                        log.row(&replaced, None);
                    }
                }
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("HEVC frame {} export failed: {e}", pending.index);
                self.media.discard_failed_decoder();
                self.recover_video(pending.slot);
            }
        }
    }

    /// Whether the next decoder should hand out DRM PRIME frames. Decided once per session:
    /// `EC_ZERO_COPY=1` opts into probing EGL, and a missing
    /// piece is logged once and means copying for the rest of the session.
    fn zero_copy_choice(&mut self) -> bool {
        if let Some(decided) = self.media.zero_copy {
            return decided;
        }
        let decided = if !zero_copy::enabled_by(std::env::var("EC_ZERO_COPY").ok().as_deref()) {
            eprintln!("Video: VA-API decode with system-memory presentation");
            false
        } else {
            match self.media.window.enable_zero_copy() {
                Ok(()) => {
                    eprintln!(
                        "Video: zero-copy path (VA-API, DMA-BUF, EGL, SDL texture; format modifiers {})",
                        if self.media.window.zero_copy_modifiers() == Some(true) { "on" } else { "off" }
                    );
                    true
                }
                Err(e) => {
                    eprintln!(
                        "Video: zero-copy is off for this session: {e}; copying frames to system memory"
                    );
                    false
                }
            }
        };
        self.media.zero_copy = Some(decided);
        decided
    }

    /// Asks for a keyframe after a gap, at most once per `recover_gap`. While losses keep
    /// coming (a lossy internet link) the gap doubles up to `MAX_RECOVER_GAP`, so the host is not flooded
    /// with keyframes that cost more bandwidth than the losses; 5 s without one resets it.
    fn recover_video(&mut self, slot: u8) {
        let since = self.media.last_request.map(|at| at.elapsed());
        if since.is_some_and(|d| d < self.media.recover_gap) {
            return;
        }
        self.media.recover_gap = if since.is_some_and(|d| d < Duration::from_secs(5)) {
            (self.media.recover_gap * 2).min(MAX_RECOVER_GAP)
        } else {
            Duration::from_millis(300)
        };
        self.request_keyframe(slot);
    }

    fn present(&mut self) -> Result<()> {
        if !self.media.decoded {
            return Ok(());
        }
        self.media.decoded = false;
        if !self.media.showing {
            let started = Instant::now();
            self.media.window.show(true);
            self.media.trace.show = Some(started.elapsed());
            self.media.showing = true;
        }
        let render = Instant::now();
        self.media.window.present()?;
        self.media.cursor_ready = true;
        let presented = Instant::now();
        self.media.trace.present.get_or_insert(presented - render);
        self.media.stats.presented += 1;
        self.media.stats.present.push(presented - render);
        if let Some(shown) = self.media.stats.pacing.presented(render, presented)
            && let Some(log) = &mut self.media.frame_log
        {
            log.row(&shown, Some((render, presented)));
            log.tick();
        }
        if let Some(slot) = self.station.audible_host() {
            let name = self.host_name(slot);
            let audio = self.media.audio.jitter();
            self.media.stats.report(&name, audio);
        }
        self.media.switch_deadline = None;
        if self.media.switching {
            self.media.switching = false;
            self.capture.set_swallow(false);
        }
        self.update_capture();
        if let Some(slot) = self.station.audible_host()
            && let Some(elapsed) = self.station.presented(slot, presented)
            && let Some(stats) = self.station.stats()
        {
            let ms = |t: Duration| t.as_secs_f64() * 1_000.0;
            let trace = std::mem::take(&mut self.media.trace);
            let since =
                |at: Option<Instant>| at.map_or(f64::NAN, |at| ms(elapsed.saturating_sub(presented - at)));
            let line = format!(
                "Switch to {}: {:.1} ms (first packet {:.1}, decoded {:.1}, exported {:.1}, window shown in {:.1}, present in {:.1} ms; {} samples, median {:.1}, p95 {:.1}, max {:.1} ms)",
                self.host_name(slot),
                ms(elapsed),
                since(trace.packet),
                since(trace.decoded),
                since(trace.exported),
                trace.show.map_or(0.0, ms),
                trace.present.map_or(0.0, ms),
                stats.samples,
                ms(stats.median),
                ms(stats.p95),
                ms(stats.max)
            );
            eprintln!("{line}");
            let log = self.path.with_file_name("switch-times.log");
            let stamp =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            if let Err(e) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)
                .and_then(|mut f| writeln!(f, "{stamp} {line}"))
            {
                eprintln!("could not write {}: {e}", log.display());
            }
        }
        Ok(())
    }
}

fn load_identity(dir: &Path) -> Result<Identity> {
    load_identity_named(dir, "")
}

/// Loads the identity in `dir`, or makes one named after this machine (plus `suffix`).
fn load_identity_named(dir: &Path, suffix: &str) -> Result<Identity> {
    Ok(own_host::load_or_create_identity(dir, || {
        let host = fs::read_to_string("/etc/hostname")
            .map(|h| h.trim().to_owned())
            .unwrap_or_else(|_| "Linux station".into());
        if suffix.is_empty() { host } else { format!("{host} {suffix}") }
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_covers_the_epoch_leap_days_and_year_ends() {
        assert_eq!(utc_stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_stamp(1_709_164_799), "2024-02-28T23:59:59Z");
        assert_eq!(utc_stamp(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(utc_stamp(1_709_251_200), "2024-03-01T00:00:00Z");
        assert_eq!(utc_stamp(1_767_225_599), "2025-12-31T23:59:59Z");
        assert_eq!(utc_stamp(1_767_225_600), "2026-01-01T00:00:00Z");
        assert_eq!(utc_stamp(1_795_523_696), "2026-11-24T12:34:56Z");
    }

    #[test]
    fn the_extender_view_reports_the_extended_host() {
        assert_eq!(shown_host_slot(Some(network::EXTEND_SLOT), Some(2)), Some(2));
        assert_eq!(shown_host_slot(Some(network::EXTEND_SLOT), None), None);
        assert_eq!(shown_host_slot(Some(3), Some(2)), Some(3));
        assert_eq!(shown_host_slot(None, Some(2)), None);
    }

    #[test]
    fn quantiles_of_nothing_and_of_a_few_samples() {
        assert_eq!(quantile_ms(&mut [], 0.5), 0.0);
        let mut v: Vec<Duration> = [5, 1, 3, 2, 4].iter().map(|&m| Duration::from_millis(m)).collect();
        assert_eq!(quantile_ms(&mut v, 0.5), 3.0);
        assert_eq!(quantile_ms(&mut v, 0.95), 5.0);
    }

    #[test]
    fn the_summary_is_one_line_with_both_paths_named() {
        let t0 = Instant::now();
        let mut stats = Stats::default();
        for i in 0..5u64 {
            stats.receive(t0 + Duration::from_millis(i * 16 + if i == 3 { 40 } else { 0 }));
        }
        stats.decoded = 4;
        stats.presented = 3;
        stats.path = Some(FramePath::ZeroCopy);
        stats.decode.extend([Duration::from_millis(2), Duration::from_millis(3)]);
        stats.import.push(Duration::from_millis(1));
        stats.present.push(Duration::from_micros(500));
        // Two wakes (the first with 3 decoded frames, two of them replaced) and two presents
        // 20 ms apart; the thread waited for 7.5 of the 10 s.
        for (i, frames) in [3u64, 1].into_iter().enumerate() {
            if i == 1 {
                stats.pacing.packet();
            }
            for f in 0..frames {
                let at = t0 + Duration::from_millis(i as u64 * 20 + f);
                stats.pacing.decoded(Decoded {
                    index: (i as u32) * 10 + f as u32,
                    arrival: at,
                    decode_done: at,
                    import_done: at,
                });
            }
            stats.pacing.end_wake();
            let start = t0 + Duration::from_millis(i as u64 * 20 + 4);
            stats.pacing.presented(start, start + Duration::from_millis(1));
        }
        stats.pacing.waited(Duration::from_millis(7_500));
        let line = stats.line("2026-11-24T12:34:56Z", "Laptop", Duration::from_secs(10));
        assert!(!line.contains('\n'));
        assert_eq!(
            line,
            "2026-11-24T12:34:56Z Laptop: path zero-copy; frames received 5 decoded 4 presented 3 (0.3 fps), \
             longest gap 56 ms; median/p95: decode 3.00/3.00 ms, import 1.00/1.00 ms, present 0.50/0.50 ms; \
             wakes 2, max per wake 3, replaced 2; frame-to-frame median/p95/max 20.0/20.0/20.0 ms; \
             arrival-to-present median/p95 5.0/5.0 ms; busy 25%"
        );
        stats.path = Some(FramePath::Copy);
        assert!(stats.line("t", "h", Duration::from_secs(10)).contains("path copy;"));
        assert!(stats.line("t", "h", Duration::from_secs(10)).contains("copy+upload"));
    }
}
