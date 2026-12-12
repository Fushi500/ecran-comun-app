//! The macOS station: native Apple Silicon VideoToolbox HEVC decode, zero-copy Metal
//! BT.709 presentation, isolated CoreAudio playback, Carbon global switch hotkeys,
//! AppKit keyboard/mouse/cursor capture, clipboard sync, and local Unix control sockets.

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
use ec_core::proto::input::{Input, modifier};
use ec_core::proto::msg::{DeviceInfo, Setup, SubscribeResult, TransferKind, device_caps};
use ec_platform::cursor_map::HostPoint;
use tokio::runtime::Runtime;

use super::audio::{self, AudioHotplugWatcher};
use super::cursors::Cursors;
use super::hotkeys::GlobalHotkeys;
use super::keymap;
use super::vt_decode::{DecodedFrame, VtDecoder};
use super::window::{MacWindow, Mode, WindowEvent};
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
use crate::station_control::{self, ControlReply, ControlRequest, Request};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A switch between hosts that shows no picture this long goes back to the local desktop.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait between two keyframe requests while losses keep coming.
const MAX_RECOVER_GAP: Duration = Duration::from_secs(1);
/// Shortest time Quit stays up so the control socket delivers the reply.
const QUIT_FLOOR: Duration = Duration::from_millis(200);
/// How long Quit waits for network connections to close.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// Default `station.json` on macOS: local slot 2 (freeing slot 1 for a paired host).
const TEMPLATE: &[u8] = b"{\n  \"local_slot\": 2,\n  \"hosts\": [],\n  \"hotkeys\": {}\n}\n";

/// Runs the macOS station until Quit. Must be called on the main thread.
pub fn run(dir: &Path) -> Result<()> {
    let socket = station_control::socket_path()?;
    let lock_dir = socket.parent().expect("socket has a parent");
    crate::unix_socket::ensure_private_dir(lock_dir)?;
    let lock = fs::File::create(lock_dir.join("station.lock"))?;
    if let Err(fs::TryLockError::WouldBlock) = lock.try_lock() {
        eprintln!("Station: already running; use Ecran comun.app or `ecran-comun station switch N`");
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

    let initial_config = fs::read_to_string(&path)
        .ok()
        .and_then(|s| Config::parse(&s).ok())
        .unwrap_or_else(|| Config::parse("{}").expect("empty config"));

    let window = MacWindow::new(initial_config.video.present_without_vsync)?;
    let wake: Wake = window.waker();
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;

    let (requests_tx, requests) = std_mpsc::channel();
    let (control_tx, control_requests) = std_mpsc::channel();
    let (hotkey_tx, hotkey_rx) = std_mpsc::channel();
    {
        let _guard = runtime.enter();
        station_control::listen(requests_tx, wake.clone())?;
        station_control::listen_json(control_tx.clone(), wake.clone())?;
    }

    let hotkeys = GlobalHotkeys::new(hotkey_tx, wake.clone());
    let audio_watcher = AudioHotplugWatcher::start(wake.clone());
    let detected_device = ec_platform::device_info::detect(device_caps::STATION | device_caps::EXTEND);
    let own_fingerprint = Identity::load(&dir.join("identity")).ok().map(|id| id.fingerprint);

    eprintln!("Station: macOS native renderer {}", window.renderer_name());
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
        config: initial_config,
        path,
        runtime,
        wake,
        requests,
        control_tx,
        control_requests,
        hotkey_rx,
        hotkeys,
        audio_watcher,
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
        station: Station::with_local([], 2),
        devices: Default::default(),
        restart_pending: false,
        capture: Capture::default(),
        focused: false,
        media: Media {
            window,
            trace: Trace::default(),
            stats: Stats::default(),
            frame_log,
            decoder: None,
            pending_frame: None,
            decoded: false,
            last_frame: None,
            last_request: None,
            recover_gap: Duration::from_millis(300),
            audio: audio::start_audio_worker(),
            audio_fallback: false,
            cursor_ready: false,
            showing: false,
            switching: false,
            switch_deadline: None,
        },
        cursor: HostCursor::default(),
    };
    app.refresh_devices();
    let _ = app.load_config();
    if let Err(e) = app.start() {
        app.report(&e.to_string());
    }
    let result = app.run();
    app.stop();
    app.hotkeys.clear();
    station_control::remove_control_socket();
    station_control::remove_socket();
    result
}

#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    received: u32,
    decoded: u32,
    presented: u32,
    last_received: Option<Instant>,
    longest_gap: Duration,
    decode: Vec<Duration>,
    import: Vec<Duration>,
    present: Vec<Duration>,
    pacing: Pacing,
}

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

fn utc_stamp(unix_secs: u64) -> String {
    let (days, rest) = (unix_secs / 86_400, unix_secs % 86_400);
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
    fn receive(&mut self, now: Instant) {
        self.received += 1;
        self.pacing.packet();
        if let Some(last) = self.last_received.replace(now) {
            self.longest_gap = self.longest_gap.max(now.saturating_duration_since(last));
        }
    }

    fn line(&mut self, stamp: &str, host: &str, elapsed: Duration) -> String {
        let stage = |name: &str, v: &mut Vec<Duration>| {
            format!("{name} {:.2}/{:.2} ms", quantile_ms(v, 0.5), quantile_ms(v, 0.95))
        };
        let (decode, imported, present) = (
            stage("decode", &mut self.decode),
            stage("import", &mut self.import),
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
            "{stamp} {host}: path zero-copy-metal; frames received {} decoded {} presented {} ({:.1} fps), longest gap {:.0} ms; median/p95: {decode}, {imported}, {present}; wakes {}, max per wake {}, replaced {}; frame-to-frame median/p95/max {frame_to_frame} ms; arrival-to-present median/p95 {arrival} ms; busy {}%",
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
            pacing: self.pacing.next_window(),
            ..Self::default()
        };
    }
}

#[derive(Default)]
struct Trace {
    packet: Option<Instant>,
    decoded: Option<Instant>,
    show: Option<Duration>,
}

struct PendingFrame {
    slot: u8,
    index: u32,
    arrival: Instant,
    decode_done: Instant,
    frame: DecodedFrame,
}

struct Media {
    window: MacWindow,
    trace: Trace,
    stats: Stats,
    frame_log: Option<FileLog>,
    decoder: Option<VtDecoder>,
    pending_frame: Option<PendingFrame>,
    decoded: bool,
    last_frame: Option<u32>,
    last_request: Option<Instant>,
    recover_gap: Duration,
    audio: AudioWorker,
    audio_fallback: bool,
    cursor_ready: bool,
    showing: bool,
    switching: bool,
    switch_deadline: Option<Instant>,
}

impl Media {
    fn reset_video(&mut self) {
        self.stats = Stats::default();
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
    state: Option<CursorInfo>,
    shown_id: Option<(u32, u32, u32)>,
    logged: bool,
}

struct App {
    config: Config,
    path: PathBuf,
    runtime: Runtime,
    wake: Wake,
    requests: std_mpsc::Receiver<(Request, station_control::Reply)>,
    control_tx: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    control_requests: std_mpsc::Receiver<(ControlRequest, ControlReply)>,
    hotkey_rx: std_mpsc::Receiver<(u8, Instant)>,
    hotkeys: GlobalHotkeys,
    audio_watcher: AudioHotplugWatcher,
    detected_device: DeviceInfo,
    device_info: DeviceInfo,
    own_fingerprint: Option<Fingerprint>,
    setup_receiver: SetupReceiver,
    selection_epoch: Arc<std::sync::atomic::AtomicU64>,
    network: Option<Network>,
    notice: Option<control_api::Notice>,
    extender_refused: Option<Fingerprint>,
    clipboard: Option<ClipboardHub<u8>>,
    stopping: Option<tokio::task::JoinHandle<()>>,
    quit_by: Option<Instant>,
    station: Station,
    devices: settings::Devices,
    restart_pending: bool,
    capture: Capture,
    focused: bool,
    media: Media,
    cursor: HostCursor,
}

impl App {
    fn run(&mut self) -> Result<()> {
        let mut events = Vec::with_capacity(64);
        loop {
            // Drain ObjC/AppKit/Metal autoreleased objects every loop turn (we drive
            // `NSApplication` manually rather than via `[NSApp run]`).
            let quit = objc2::rc::autoreleasepool(|_| self.run_turn(&mut events));
            if quit {
                return Ok(());
            }
        }
    }

    fn run_turn(&mut self, events: &mut Vec<WindowEvent>) -> bool {
        let mut timeout = if self.busy() { 1 } else { 250 };
        let due = [self.capture.position_due(), self.capture.reconcile_due()].into_iter().flatten().min();
        if let Some(due) = due {
            let wait = due.saturating_duration_since(Instant::now());
            timeout = timeout.min(i32::try_from(wait.as_millis() + 1).unwrap_or(1));
        }
        let waiting = Instant::now();
        self.media.window.wait_and_drain(timeout, 256, events);
        self.media.stats.pacing.waited(waiting.elapsed());

        for ev in events.drain(..) {
            self.window_event(ev);
        }
        if let Some(input) = self.capture.due_position(Instant::now()) {
            self.forward(input);
        }
        if let Some((x, y)) = self.capture.due_reconcile(Instant::now()) {
            self.media.window.warp(x, y);
        }
        if self.audio_watcher.take_changed() {
            self.refresh_devices();
            self.follow_output_device();
        }
        while let Ok((slot, at)) = self.hotkey_rx.try_recv() {
            if let Err(e) = self.user_switch(slot, at) {
                self.report(&e.to_string());
            }
        }
        while let Ok((request, reply)) = self.requests.try_recv() {
            let result = match request {
                Request::Start if self.stopping.is_some() || self.quit_by.is_some() => {
                    Err("the station is still stopping; start it again in a moment".into())
                }
                Request::Start if !self.station.running() => self.start(),
                Request::Start => Ok(()),
                Request::Stop => {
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
                Request::OpenConfig => std::process::Command::new("open")
                    .arg(&self.path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map(drop)
                    .map_err(|e| format!("open: {e}").into()),
            };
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
            if self.media.switching && self.media.pending_frame.is_some() {
                (self.wake)();
                break;
            }
        }
        self.import_pending_frame();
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
        if self.quit_by.is_some_and(|by| {
            let now = Instant::now();
            (self.stopping.is_none() && now + QUIT_WAIT >= by + QUIT_FLOOR) || now >= by
        }) {
            return true;
        }
        false
    }

    fn window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                let local = self.config.local_slot;
                self.switch(local, Instant::now());
            }
            WindowEvent::Resized => {
                self.sync_pointer();
                if self.media.showing
                    && let Err(e) = self.media.window.present()
                {
                    eprintln!("Station: {e}");
                }
            }
            WindowEvent::FocusChanged(focused) => {
                self.focused = focused;
                if !focused {
                    self.release_inputs(self.station.audible_host());
                }
                self.update_capture();
            }
            WindowEvent::Key { key_code, down, repeat, held_mods } => {
                // Local safety escape: Ctrl+Alt+Shift+F toggles fullscreen/windowed without trapping.
                let toggle_mods = modifier::CTRL | modifier::ALT | modifier::SHIFT;
                if down && !repeat && held_mods == toggle_mods && keymap::vk(key_code) == Some(0x46) {
                    self.media.window.toggle_fullscreen();
                    self.sync_pointer();
                    return;
                }
                let outcome = keymap::vk(key_code)
                    .map_or(Outcome::Nothing, |vk| self.capture.key_vk(vk, down, repeat, held_mods));
                self.handle_key_outcome(outcome);
            }
            WindowEvent::FlagsChanged { key_code, raw_flags, held_mods } => {
                // macOS emits a single `FlagsChanged` per Caps Lock tap (ON or OFF), not
                // separate press/release events; synthesize a full tap so hosts toggle cleanly
                // and `VK_CAPITAL` never stays stuck held.
                if key_code == ec_platform::keymap::kvk::CAPS_LOCK {
                    if let Some(vk) = keymap::vk(key_code) {
                        let down_out = self.capture.key_vk(vk, true, false, held_mods);
                        self.handle_key_outcome(down_out);
                        let up_out = self.capture.key_vk(vk, false, false, held_mods);
                        self.handle_key_outcome(up_out);
                    }
                    return;
                }
                let Some(down) = keymap::modifier_key_down(key_code, raw_flags) else { return };
                let Some(vk) = keymap::vk(key_code) else { return };
                let outcome = self.capture.key_vk(vk, down, false, held_mods);
                self.handle_key_outcome(outcome);
            }
            WindowEvent::MouseMove { x, y, dx, dy } => {
                if self.station.audible_host() == Some(network::EXTEND_SLOT) {
                    if let Some((px, py, w, h)) = self.media.window.to_picture(x, y)
                        && let Some(input) = self.capture.picture_position(px, py, w, h)
                    {
                        self.forward(input);
                    }
                } else if self.capture.absolute() {
                    if let Some(input) = self.capture.position(x, y, Instant::now()) {
                        self.forward(input);
                    }
                } else {
                    for input in self.capture.motion(dx, dy) {
                        self.forward(input);
                    }
                }
            }
            WindowEvent::MouseButton { button, pressed, x, y } => {
                if let Some(input) = self.capture.position_before_click(x, y, Instant::now()) {
                    self.forward(input);
                }
                if let Some(input) = self.capture.button(button, pressed) {
                    self.forward(input);
                }
            }
            WindowEvent::Scroll { dx, dy, x, y } => {
                if let Some(input) = self.capture.position_before_click(x, y, Instant::now()) {
                    self.forward(input);
                }
                for input in self.capture.scroll(dx, dy) {
                    self.forward(input);
                }
            }
        }
    }

    fn handle_key_outcome(&mut self, outcome: Outcome) {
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

    fn change_setting(
        &mut self,
        change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) -> Result<()> {
        crate::config::edit_file(&self.path, change)?;
        if self.station.running() {
            self.stop();
            self.restart_pending = true;
        }
        self.load_config()
    }

    fn current_selection_epoch(&self) -> Option<u64> {
        self.network.as_ref().map(|n| n.epoch.load(std::sync::atomic::Ordering::Acquire))
    }

    fn change_audio_output(&mut self, key: Option<String>) -> Result<()> {
        crate::config::edit_file(&self.path, |f| settings::set_output(f, key))?;
        self.load_config()?;
        if self.station.audible_host().is_some() {
            let (id, note) = audio::resolve_output_device(self.config.audio.output.as_deref());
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

    fn follow_output_device(&mut self) {
        let want_audio = !self.media.audio.is_muted();
        let open = self.media.audio.has_open_stream();
        if !want_audio && !open {
            return;
        }
        if self.station.audible_host().is_none() {
            self.media.audio_fallback = false;
            self.media.audio.close();
            return;
        }
        let Some(chosen) = &self.config.audio.output else {
            // Default output (`kAudioUnitSubType_DefaultOutput`) automatically follows macOS
            // system default changes; reopen only if the stream was not open yet.
            if want_audio && !open {
                let sel = self.current_selection_epoch();
                self.media.audio.reopen(0, sel, true);
            }
            return;
        };
        let present = self.devices.outputs.iter().any(|(key, _)| key == chosen);
        let on_fallback = self.media.audio_fallback || self.media.audio.fell_back();
        let (id, note) = audio::resolve_output_device(Some(chosen.as_str()));
        let device_changed = id != 0 && !self.media.audio.bound_to(id);
        if (want_audio && !open) || present == on_fallback || device_changed {
            if let Some(note) = &note {
                eprintln!("Audio: {note}");
            }
            self.media.audio_fallback = note.is_some();
            let sel = self.current_selection_epoch();
            self.media.audio.reopen(id, sel, want_audio);
        }
    }

    fn refresh_devices(&mut self) {
        let pairs = |recording| {
            audio::audio_devices(recording).into_iter().map(|name| (name.clone(), name)).collect()
        };
        self.devices = settings::Devices { outputs: pairs(false), inputs: pairs(true) };
    }

    fn set_present_without_vsync(&mut self, on: bool) -> Result<()> {
        crate::config::edit_file(&self.path, |f| settings::set_present_without_vsync(f, on))?;
        self.config.video.present_without_vsync = on;
        self.apply_vsync();
        Ok(())
    }

    fn apply_vsync(&mut self) {
        let vsync = !self.config.video.present_without_vsync;
        self.media.window.set_vsync(vsync);
        eprintln!(
            "Station: Metal displaySyncEnabled {}",
            if vsync { "on (vsync)" } else { "off (lowest latency)" }
        );
    }

    fn busy(&self) -> bool {
        self.stopping.is_some()
            || self.quit_by.is_some()
            || self.media.switch_deadline.is_some()
            || self.restart_pending
    }

    fn quit(&mut self) {
        self.stop();
        if self.quit_by.is_none() {
            self.quit_by = Some(Instant::now() + QUIT_WAIT);
        }
    }

    fn report(&mut self, message: &str) {
        self.release_inputs(self.station.audible_host());
        eprintln!("Station: {message}");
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

    fn notice_unreached(&mut self, setup: &Setup) {
        let reached: Vec<&str> =
            self.network.as_ref().map(|n| n.reached_devices().collect()).unwrap_or_default();
        self.notice = own_host::notice_after(self.notice.take(), setup, &self.device_info.name, reached);
    }

    fn own_side(&self) -> setups::Side {
        self.config.screens.get(&self.device_info.name).map_or(setups::Side::Right, |s| s.side)
    }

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
        self.notice = None;
        self.extender_refused = None;
        self.load_config()?;
        self.apply_vsync();
        // A phone or tablet can be paired to this machine's own host, with
        // no other computer configured. Keep the local control link active.
        let local_only = self.config.hosts.is_empty();
        let dir = self.path.parent().expect("station config has a parent").to_owned();
        let identity = Arc::new(load_identity(&dir.join("identity"))?);
        self.own_fingerprint = Some(identity.fingerprint);
        let hotkeys = self.config.switch_bindings();
        self.capture.set_bindings(hotkeys.iter().copied());
        for problem in self.hotkeys.bind(hotkeys) {
            eprintln!("Station: {problem}");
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
            !local_only && self.config.clipboard,
            &dir.join("incoming"),
            None,
        );
        if let Some(hub) = &self.clipboard {
            for (&slot, link) in &network.links {
                hub.set_peer(slot, link.client.clipboard_sender(), None);
            }
        }
        self.network = Some(network);
        self.station = Station::with_local(
            self.config.hosts.keys().copied().chain([network::EXTEND_SLOT]),
            self.config.local_slot,
        );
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
        self.switch(slot, at);
        Ok(())
    }

    fn switch(&mut self, slot: u8, at: Instant) {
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
        self.media.trace = Trace::default();
        for action in &actions {
            if let Action::Deactivate(slot) = action {
                self.release_inputs(Some(*slot));
            }
        }
        let target = self.station.audible_host();
        if let Some(network) = &self.network {
            network.select(target);
        }
        if let Some(hub) = &self.clipboard {
            hub.switch_to(target.filter(|&slot| slot != network::EXTEND_SLOT));
        }
        let switching = target.is_some() && self.media.showing;
        self.media.switch_deadline = target.map(|_| Instant::now() + SWITCH_TIMEOUT);
        self.media.reset_video();
        self.reset_cursor();
        self.audio_mute(true);
        if switching {
            self.media.switching = true;
            self.capture.set_swallow(true);
        } else {
            self.media.switching = false;
            self.capture.set_swallow(false);
            self.media.showing = false;
            self.media.window.drop_frame();
            self.media.window.show(false);
            self.update_capture();
        }
        for action in actions {
            match action {
                Action::Deactivate(network::EXTEND_SLOT) => {
                    if let Some(hub) = &self.clipboard {
                        hub.remove_peer(network::EXTEND_SLOT);
                    }
                    if let Some(client) = self.network.as_mut().and_then(Network::stop_extender) {
                        self.runtime.spawn(client.stop());
                    }
                }
                Action::Deactivate(slot) => {
                    self.release_inputs(Some(slot));
                    if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
                        link.client.activate(false);
                    }
                }
                Action::Activate(network::EXTEND_SLOT) => {}
                Action::Activate(slot) => {
                    if let Some(link) = self.network.as_ref().and_then(|n| n.links.get(&slot)) {
                        link.client.activate(true);
                    }
                    self.audio_mute(false);
                }
                Action::RequestKeyframe(slot) => self.request_keyframe(slot),
                Action::Disconnect => {
                    self.hotkeys.clear();
                    self.clipboard = None;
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

    fn sync_pointer(&mut self) {
        let layout = self.cursor_layout();
        let entered = self.capture.set_layout(layout);
        let extender = self.station.audible_host() == Some(network::EXTEND_SLOT);
        let mode = match (self.capture.on(), layout) {
            (false, _) => Mode::Off,
            (true, _) if extender => Mode::Extender,
            (true, None) => Mode::Relative,
            (true, Some(_)) => Mode::Absolute,
        };
        self.media.window.set_mode(mode);
        if layout.is_none() {
            self.release_cursor_shape();
        }
        let (Some(layout), Some(state)) = (layout, self.cursor.state) else { return };
        let width = u32::try_from(layout.video.width()).unwrap_or(0);
        let key = (state.shape_id, width, u32::from(layout.ref_width));
        if self.cursor.shown_id != Some(key)
            && let Some(cursor) = self.cursor.shapes.get(state.shape_id, width, u32::from(layout.ref_width))
        {
            self.media.window.set_cursor(Some(cursor));
            self.cursor.shown_id = Some(key);
        }
        if entered {
            self.reconcile(state);
        }
    }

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

    fn reconcile(&mut self, state: CursorInfo) {
        let host =
            HostPoint { x: state.x, y: state.y, ref_width: state.ref_width, ref_height: state.ref_height };
        if let Some((x, y)) = self.capture.reconcile(host, Instant::now()) {
            self.media.window.warp(x, y);
        }
    }

    fn release_cursor_shape(&mut self) {
        if self.cursor.shown_id.take().is_some() {
            self.media.window.set_cursor(None);
        }
    }

    fn reset_cursor(&mut self) {
        self.release_cursor_shape();
        self.cursor.shapes.clear();
        self.cursor.state = None;
        self.cursor.logged = false;
        self.sync_pointer();
    }

    fn cursor_state(&mut self, slot: u8, info: CursorInfo) {
        self.cursor.state = Some(info);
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
            let (id, note) = audio::resolve_output_device(self.config.audio.output.as_deref());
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
            if let ClientEvent::FileReceived(file) = &queued.event
                && file.kind == TransferKind::Image
            {
                let _ = fs::remove_file(&file.path);
            }
            return Ok(());
        }
        if let Some(hub) = &self.clipboard
            && queued.slot != own_host::OWN_SLOT
            && self.network.as_ref().is_some_and(|n| n.interactive(queued.slot))
        {
            hub.event(queued.slot, &queued.event);
        } else if let ClientEvent::FileReceived(file) = &queued.event
            && file.kind == TransferKind::Image
        {
            let _ = fs::remove_file(&file.path);
        }
        let Queued { slot, epoch, event, .. } = queued;
        let active = self.station.audible_host() == Some(slot);
        let current = self.network.as_ref().is_some_and(|n| n.current(epoch));
        match event {
            ClientEvent::Capabilities(caps) => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.displays = caps.displays;
                }
            }
            ClientEvent::Connected { host_name, software, .. } => {
                if let Some(link) = self.network.as_mut().and_then(|n| n.links.get_mut(&slot)) {
                    link.connected = true;
                    link.health.connected(control_api::now_ms());
                }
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
                if slot == network::EXTEND_SLOT && ec_core::client::is_not_trusted(&reason) {
                    self.extender_refused = self
                        .network
                        .as_ref()
                        .and_then(|n| n.extending)
                        .and_then(|s| self.config.hosts.get(&s))
                        .map(|h| h.fingerprint);
                }
                eprintln!("{} disconnected: {reason}", self.host_name(slot));
                if active {
                    let _ = self.capture.release();
                    self.media.reset_video();
                    self.reset_cursor();
                    self.audio_mute(true);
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
                    if shown != Some(display_id) {
                        return Ok(());
                    }
                    if extender::is_taken(&reason) && self.extend_next_display(display_id)? {
                        return Ok(());
                    }
                }
                eprintln!("{} refused HEVC subscription: {reason}", self.host_name(slot));
                if active {
                    return Err(
                        format!("{} refused the HEVC subscription: {reason}", self.host_name(slot)).into()
                    );
                }
            }
            ClientEvent::Frame { index, keyframe, data, received_at, .. } if active && current => {
                self.media.trace.packet.get_or_insert_with(Instant::now);
                self.video_packet(slot, index, keyframe, &data, received_at);
            }
            ClientEvent::FramesLost { .. } if active && current => {
                if let Some(decoder) = &mut self.media.decoder {
                    decoder.flush();
                }
                self.media.pending_frame = None;
                self.media.last_frame = None;
            }
            ClientEvent::CursorShape { id, width, height, hot_x, hot_y, rgba } if active => {
                if self.cursor.state.is_some_and(|state| state.shape_id == id) {
                    self.media.window.set_cursor(None);
                    self.cursor.shown_id = None;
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

    fn video_packet(&mut self, slot: u8, index: u32, keyframe: bool, data: &[u8], arrival: Instant) {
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
                return;
            }
        }
        let decoder = self.media.decoder.get_or_insert_with(VtDecoder::new);
        match decoder.decode(data) {
            Ok(Some(frame)) => {
                let decode_done = Instant::now();
                self.media.last_frame = Some(index);
                self.media.trace.decoded.get_or_insert(decode_done);
                self.media.stats.decoded += 1;
                self.media.stats.decode.push(frame.decode_time);
                if let Some(older) = self.media.pending_frame.replace(PendingFrame {
                    slot,
                    index,
                    arrival,
                    decode_done,
                    frame,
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
            Ok(None) => {
                self.media.last_frame = Some(index);
            }
            Err(e) => {
                eprintln!("HEVC frame {index} failed: {e}");
                self.media.decoder = None;
                self.media.pending_frame = None;
                self.media.decoded = false;
                self.media.last_frame = None;
                self.recover_video(slot);
            }
        }
    }

    fn import_pending_frame(&mut self) {
        let Some(pending) = self.media.pending_frame.take() else { return };
        let res = self.media.window.renderer.import_pixel_buffer(
            pending.frame.pixel_buffer,
            pending.frame.width,
            pending.frame.height,
            pending.frame.full_range,
        );
        let finished = Instant::now();
        match res {
            Ok(()) => {
                self.media.decoded = true;
                self.media.stats.import.push(finished.saturating_duration_since(pending.decode_done));
                let frame = Decoded {
                    index: pending.index,
                    arrival: pending.arrival,
                    decode_done: pending.decode_done,
                    import_done: finished,
                };
                if let Some(replaced) = self.media.stats.pacing.decoded(frame)
                    && let Some(log) = &mut self.media.frame_log
                {
                    log.row(&replaced, None);
                }
            }
            Err(e) => {
                eprintln!("Metal import frame {} failed: {e}", pending.index);
                self.media.decoded = false;
                self.media.last_frame = None;
                self.recover_video(pending.slot);
            }
        }
    }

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
                "Switch to {}: {:.1} ms (first packet {:.1}, decoded {:.1}, window shown in {:.1} ms; {} samples, median {:.1}, p95 {:.1}, max {:.1} ms)",
                self.host_name(slot),
                ms(elapsed),
                since(trace.packet),
                since(trace.decoded),
                trace.show.map_or(0.0, ms),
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

fn load_identity_named(dir: &Path, suffix: &str) -> Result<Identity> {
    Ok(own_host::load_or_create_identity(dir, || {
        let host = ec_platform::device_info::machine_name().unwrap_or_else(|| "Mac station".into());
        if suffix.is_empty() { host } else { format!("{host} {suffix}") }
    })?)
}
