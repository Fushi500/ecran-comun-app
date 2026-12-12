//! Platform-neutral session logic: no JNI in here. [`Core`] holds the identity, trust and
//! host list; a [`Session`] connects to one host and hands video, audio and events to
//! threads that block on `next_*` with a timeout.

mod audio;
mod core;
mod jitter;
mod pump;
pub(crate) mod queue;

use std::sync::atomic::{AtomicU32, Ordering};

use bytes::Bytes;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use ec_core::Role;
use ec_core::client::{Client, ClientConfig};
use ec_core::proto::Fingerprint;
use ec_core::proto::input::{Input, KeyAction, MouseButton};
use ec_core::proto::msg::{
    CameraStart, Codec, DeviceEntry, DeviceInfo, DisplayInfo, DisplaySide, Setup, Side, Subscribe,
    VideoLimits,
};
use ec_platform::opus::{self, Encoder};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::JoinHandle;

pub use self::audio::{AudioDecoder, PACKET_SAMPLES};
pub(crate) use self::core::PairError;
pub use self::core::{Core, DEFAULT_PORT, Error, HostEntry, Result, parse_host_address};
pub use self::jitter::AudioStats;
use self::pump::{PumpConfig, Shared};
pub use self::pump::{Subscription, VideoItem};
use self::queue::Popped;

/// The longest a stop waits for a clean close before it cancels the connection.
const STOP_LIMIT: Duration = Duration::from_secs(2);

/// Result of a blocking `next_*` call.
#[derive(Debug, PartialEq, Eq)]
pub enum Next<T> {
    Item(T),
    Timeout,
    Stopped,
    /// `next_video_into`: the frame is bigger than the buffer; it stays queued.
    TooSmall(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Station,
    Extender,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecChoice {
    Hevc,
    Synthetic,
}

/// What the phone's camera encoder produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraCodec {
    H264,
    Hevc,
}

/// The only camera a phone sends for now.
const CAMERA_ID: u8 = 0;

/// What a connection to a host tells the setups (`crate::tablet`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    Devices(Vec<DeviceEntry>),
    Setup(Setup),
    /// A handover has released the previous host. Reconnect its idle link promptly.
    Reconcile,
}

pub type NewsSender = std::sync::mpsc::Sender<News>;

/// What a session adds for setups: this device's description, announced on every connect,
/// and where the host's news goes.
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    pub device: Option<DeviceInfo>,
    pub news: Option<NewsSender>,
}

#[derive(Debug, Clone, Copy)]
pub struct SessionOptions {
    pub role: SessionRole,
    pub display: Option<u8>,
    /// 0 means no limit for each of the four.
    pub max_width: u16,
    pub max_height: u16,
    pub max_kbps: u32,
    pub max_fps: u16,
    pub codec: CodecChoice,
    pub video: bool,
    pub audio: bool,
    /// Watch the display beside its owner (`docs/setups.md` section 3): no audio, no input.
    pub mirror: bool,
    /// Which side of the host's main display an extender's screen goes.
    pub side: Side,
}

#[derive(Default)]
struct Mic {
    encoder: Option<Encoder>,
    pending: Vec<f32>,
}

pub struct Session {
    shared: Arc<Shared>,
    client: RwLock<Option<Client>>,
    handle: Handle,
    pump: Mutex<Option<JoinHandle<()>>>,
    mic: Mutex<Mic>,
    ping_seq: AtomicU32,
    host: Fingerprint,
    mirror: bool,
}

impl Session {
    /// Connect to a paired host and start streaming as `opts` says.
    ///
    /// A station that shows a display is also activated: a host only streams to the
    /// station it considers watched, so video would not flow otherwise.
    pub fn start(core: &Core, fingerprint: &str, opts: SessionOptions) -> Result<Session> {
        Self::start_with(core, fingerprint, opts, Hooks::default())
    }

    /// [`Session::start`] that also announces this device and reports the host's news.
    pub fn start_with(core: &Core, fingerprint: &str, opts: SessionOptions, hooks: Hooks) -> Result<Session> {
        let (host, host_fp) = core.host_fingerprint(fingerprint)?;
        let streaming = opts.video && opts.display.is_some();
        let role = match opts.role {
            SessionRole::Station => Role::Station,
            SessionRole::Extender => Role::Extender,
        };
        let (subscribe, limits) = match opts.display {
            Some(display_id) if streaming => (
                vec![Subscribe {
                    display_id,
                    codec: match opts.codec {
                        CodecChoice::Hevc => Codec::Hevc,
                        CodecChoice::Synthetic => Codec::Synthetic,
                    },
                    max_fps: opts.max_fps,
                    fec_percent: 20,
                    mirror: opts.mirror,
                }],
                vec![VideoLimits {
                    display_id,
                    max_width: opts.max_width,
                    max_height: opts.max_height,
                    max_kbps: opts.max_kbps,
                }],
            ),
            _ => (Vec::new(), Vec::new()),
        };
        let config = ClientConfig {
            role,
            host_addr: host.addr,
            host_fingerprint: host_fp,
            subscribe,
            // A mirror never takes the host's audio or its display.
            activate: !opts.mirror && (opts.audio || (role == Role::Station && streaming)),
            incoming_dir: core.incoming_dir(),
            reconnect: true,
            device: hooks.device,
        };
        let handle = core.runtime().handle().clone();
        let _enter = handle.enter();
        // An extra screen says which side of the host's main display it goes, before subscribing.
        let sides: Vec<DisplaySide> = match opts.display {
            Some(display_id) if streaming && role == Role::Extender => {
                vec![DisplaySide { display_id, side: opts.side }]
            }
            _ => Vec::new(),
        };
        let (client, events) = Client::start_with_sides(core.identity.clone(), config, limits, sides);
        let client = RwLock::new(Some(client));
        let shared = Arc::new(Shared::new(opts.audio));
        let pump = handle.spawn(pump::run(
            events,
            shared.clone(),
            PumpConfig { display: opts.display, video: opts.video, news: hooks.news },
        ));
        Ok(Session {
            shared,
            client,
            handle,
            pump: Mutex::new(Some(pump)),
            mic: Mutex::new(Mic::default()),
            ping_seq: AtomicU32::new(0),
            host: host_fp,
            mirror: opts.mirror,
        })
    }

    /// The host this session connects to.
    pub fn host(&self) -> Fingerprint {
        self.host
    }

    pub fn is_connected(&self) -> bool {
        self.shared.is_connected()
    }

    /// Waits up to `timeout` for the host's first answer to the display request.
    pub fn wait_subscribed(&self, timeout: Duration) -> Subscription {
        self.shared.wait_subscribed(timeout)
    }

    /// The host's displays, once it sent its capabilities.
    pub fn displays(&self) -> Option<Vec<ec_core::proto::msg::DisplayInfo>> {
        self.shared.displays()
    }

    /// Sends a setup to the host (dropped while disconnected).
    pub fn send_setup(&self, setup: &Setup) {
        self.with_client(|client| client.send_setup(setup.clone()));
    }

    /// Run a non-blocking call on the client, if the session still has one.
    fn with_client(&self, f: impl FnOnce(&Client)) {
        if let Some(client) = self.client.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
            f(client);
        }
    }

    pub fn next_video(&self, timeout: Duration) -> Next<VideoItem> {
        self.next_video_into(timeout, usize::MAX)
    }

    /// Like `next_video`, but a frame larger than `capacity` stays queued and
    /// `TooSmall(its size)` comes back, so the caller can enlarge its buffer.
    pub fn next_video_into(&self, timeout: Duration, capacity: usize) -> Next<VideoItem> {
        wrap(self.shared.next_video(timeout, capacity, |display| self.request_keyframe(display)))
    }

    /// Copy the next 10 ms of audio (960 interleaved samples) into `out`; returns the
    /// number of samples written (at most `out.len()`). While the jitter buffer prebuffers
    /// or runs dry this still returns a packet (concealment or silence), so the caller's
    /// audio output stays fed at its own pace. A session without audio only waits.
    pub fn next_audio(&self, timeout: Duration, out: &mut [i16]) -> Next<usize> {
        if self.shared.is_stopped() {
            return Next::Stopped;
        }
        let Some(jitter) = &self.shared.audio else {
            let deadline = std::time::Instant::now() + timeout;
            while std::time::Instant::now() < deadline {
                if self.shared.is_stopped() {
                    return Next::Stopped;
                }
                std::thread::sleep(Duration::from_millis(10).min(timeout));
            }
            return Next::Timeout;
        };
        let now = self.shared.now_us();
        let (_, n) = jitter.lock().unwrap_or_else(PoisonError::into_inner).pull_into(now, out);
        Next::Item(n)
    }

    pub fn next_event(&self, timeout: Duration) -> Next<String> {
        wrap(self.shared.events.pop(timeout, |_| Ok(())))
    }

    /// A mirror's input would be refused by the host, so it is not sent.
    fn send(&self, display: u8, input: Input) {
        if !self.mirror {
            self.with_client(|client| client.send_input(display, input));
        }
    }

    pub fn mouse_position(&self, display: u8, x: i32, y: i32, ref_w: i32, ref_h: i32) {
        let clamp = |v: i32| v.clamp(0, i32::from(u16::MAX)) as u16;
        self.send(
            display,
            Input::MousePosition {
                x: clamp(x),
                y: clamp(y),
                ref_width: clamp(ref_w),
                ref_height: clamp(ref_h),
            },
        );
    }

    /// `button` is 1 left, 2 middle, 3 right, 4 and 5 the side buttons; others are ignored.
    pub fn mouse_button(&self, display: u8, button: i32, pressed: bool) {
        let button = match button {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            4 => MouseButton::X1,
            5 => MouseButton::X2,
            _ => return,
        };
        self.send(display, Input::MouseButton { button, pressed });
    }

    /// 120 units per wheel notch; positive is up or right.
    pub fn scroll(&self, display: u8, amount: i32, horizontal: bool) {
        let amount = amount.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        self.send(display, Input::Scroll { amount, horizontal });
    }

    /// `vk` is a Windows virtual-key code; `modifiers` uses the protocol's modifier bits.
    pub fn key(&self, display: u8, vk: i32, down: bool, modifiers: i32) {
        let action = if down { KeyAction::Down } else { KeyAction::Up };
        self.send(
            display,
            Input::Key {
                key_code: vk.clamp(0, i32::from(u16::MAX)) as u16,
                action,
                modifiers: (modifiers & 0xff) as u8,
            },
        );
    }

    pub fn text(&self, display: u8, text: &str) {
        self.send(display, Input::Text(text.to_string()));
    }

    /// Put text on the host's clipboard (a host started with `--clipboard`). Text over the
    /// protocol limit is dropped with a warning.
    pub fn clipboard_text(&self, text: &str) {
        if self.mirror {
            return;
        }
        self.with_client(|client| {
            if let Err(error) = client.send_clipboard_text(text) {
                tracing::warn!("clipboard text: {error}");
            }
        });
    }

    pub fn request_keyframe(&self, display: u8) {
        self.with_client(|client| client.request_keyframe(display));
    }

    /// The answer arrives as a `pong` event.
    pub fn ping(&self) {
        self.with_client(|client| client.ping(self.ping_seq.fetch_add(1, Ordering::Relaxed)));
    }

    /// Interleaved stereo, 48 kHz. Sent to the host in 10 ms Opus packets; a partial
    /// packet waits for the next call.
    pub fn send_mic_pcm(&self, pcm: &[i16]) {
        let slot = self.client.read().unwrap_or_else(PoisonError::into_inner);
        let Some(client) = slot.as_ref() else { return };
        let mut mic = self.mic.lock().unwrap_or_else(PoisonError::into_inner);
        if mic.encoder.is_none() {
            match Encoder::new(opus::DEFAULT_BITRATE) {
                Ok(encoder) => mic.encoder = Some(encoder),
                Err(error) => return tracing::warn!("microphone encoder: {error}"),
            }
        }
        mic.pending.extend(pcm.iter().map(|&s| f32::from(s) / 32768.0));
        let Mic { encoder, pending } = &mut *mic;
        let encoder = encoder.as_mut().expect("created above");
        let used = pending.len() - pending.len() % opus::FRAME_VALUES;
        for chunk in pending[..used].chunks_exact(opus::FRAME_VALUES) {
            match encoder.encode(chunk) {
                Ok(packet) => client.send_mic(packet),
                Err(error) => tracing::warn!("microphone packet: {error}"),
            }
        }
        pending.drain(..used);
    }

    /// Announce the camera to the host (again after every reconnect, until [`Session::camera_stop`]).
    /// The host says in its `capabilities` event whether it takes a camera (`camera_input`).
    pub fn camera_start(&self, width: u16, height: u16, fps: u8, codec: CameraCodec) {
        let codec = match codec {
            CameraCodec::H264 => Codec::H264,
            CameraCodec::Hevc => Codec::Hevc,
        };
        let info = CameraStart { camera_id: CAMERA_ID, codec, width, height, fps };
        self.with_client(|client| client.camera_start(info));
    }

    /// One encoded camera frame (a whole access unit, copied). Send a keyframe about once a
    /// second: the host cannot ask for one. Dropped while disconnected or before `camera_start`.
    pub fn send_camera(&self, data: &[u8], keyframe: bool, pts_us: u64) {
        self.with_client(|client| {
            client.send_camera_frame(CAMERA_ID, Bytes::copy_from_slice(data), keyframe, pts_us);
        });
    }

    pub fn camera_stop(&self) {
        self.with_client(|client| client.camera_stop(CAMERA_ID));
    }

    /// Stop the connection and wake every thread blocked in a `next_*` call. When this
    /// returns the connection is closed and the close sent (at most 2 s), so a new session
    /// or probe to the same host does not overlap it.
    pub fn stop(&self) {
        self.shared.stop();
        let pump = self.pump.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(pump) = pump {
            pump.abort();
            // Wait until the pump is really gone; a cancellation error is expected.
            let _ = self.handle.block_on(pump);
        }
        let client = self.client.write().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(client) = client {
            self.handle.block_on(async {
                client.stop_within(STOP_LIMIT).await;
            });
        }
    }
}

/// An idle connection to a host: no display, no audio, never active. It announces this
/// device and hears the host's `Devices` and `Setup`. The host keeps one connection per
/// device, so a link must be stopped before a session or a probe to the same host starts.
pub struct Link {
    client: Option<Client>,
    task: JoinHandle<()>,
    connected: Arc<std::sync::atomic::AtomicBool>,
    /// Its failed attempts and refusals, for the menu's host rows.
    health: Arc<Mutex<ec_client::control_api::LinkHealth>>,
    /// The host's displays from the capabilities of the current connection.
    displays: watch::Receiver<Option<Result<Vec<DisplayInfo>>>>,
    handle: Handle,
}

impl Link {
    pub fn start(core: &Core, host: Fingerprint, hooks: Hooks) -> Result<Link> {
        let entry = core.host(&ec_core::proto::fingerprint_hex(&host))?;
        let (_, host_fp) = core.host_fingerprint(&entry.fingerprint)?;
        let config = ClientConfig {
            role: Role::Station,
            host_addr: entry.addr,
            host_fingerprint: host_fp,
            subscribe: Vec::new(),
            activate: false,
            incoming_dir: core.incoming_dir(),
            reconnect: true,
            device: hooks.device,
        };
        let handle = core.runtime().handle().clone();
        let _enter = handle.enter();
        let (client, mut events) = Client::start(core.identity.clone(), config);
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = connected.clone();
        let health = Arc::new(Mutex::new(ec_client::control_api::LinkHealth::default()));
        let shared_health = health.clone();
        let (shared_displays, displays) = watch::channel(None);
        let news = hooks.news;
        let task = handle.spawn(async move {
            while let Some(event) = events.recv().await {
                match &event {
                    ec_core::client::ClientEvent::Connected { .. } => {
                        shared_health
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .connected(ec_client::control_api::now_ms());
                        shared_displays.send_replace(None);
                        flag.store(true, Ordering::SeqCst);
                    }
                    ec_core::client::ClientEvent::Capabilities(c) => {
                        shared_displays.send_replace(Some(Ok(c.displays.clone())));
                    }
                    ec_core::client::ClientEvent::Disconnected { reason } => {
                        let was = flag.swap(false, Ordering::SeqCst);
                        shared_displays
                            .send_replace(Some(Err(Error(format!("could not connect: {reason}")))));
                        shared_health.lock().unwrap_or_else(PoisonError::into_inner).disconnected(
                            was,
                            reason,
                            ec_client::control_api::now_ms(),
                        );
                    }
                    // Files a host shares are not kept by a link.
                    ec_core::client::ClientEvent::FileReceived(file) => {
                        let _ = std::fs::remove_file(&file.path);
                    }
                    _ => {}
                }
                if let Some(news) = &news {
                    pump::forward(news, &event);
                }
            }
            flag.store(false, Ordering::SeqCst);
        });
        Ok(Link { client: Some(client), task, connected, health, displays, handle })
    }

    /// The advertised displays of a connected host, if it has sent them.
    pub fn displays(&self) -> Option<Vec<DisplayInfo>> {
        if !self.is_connected() {
            return None;
        }
        self.displays.borrow().as_ref()?.as_ref().ok().cloned()
    }

    /// Reuse a ready link or join its in-flight handshake. Take the watcher under the
    /// controller lock but wait without that lock. Never reuse an earlier refusal: if the
    /// link failed before this request, the next attempt may already be succeeding.
    pub(crate) fn probe(&self) -> impl Future<Output = Result<Vec<DisplayInfo>>> + use<> {
        let mut displays = self.displays.clone();
        let ready = displays.borrow_and_update().as_ref().and_then(|r| r.as_ref().ok()).cloned();
        async move {
            if let Some(displays) = ready {
                return Ok(displays);
            }
            let wait = async {
                while displays.changed().await.is_ok() {
                    if let Some(result) = displays.borrow_and_update().as_ref() {
                        return result.clone();
                    }
                }
                Err(Error("the connection ended before the host answered".into()))
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .unwrap_or_else(|_| Err(Error("the host did not answer within 5 seconds".into())))
        }
    }

    /// What the link went through since it started.
    pub fn health(&self) -> ec_client::control_api::LinkHealth {
        *self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn send_setup(&self, setup: &Setup) {
        if let Some(client) = &self.client {
            client.send_setup(setup.clone());
        }
    }

    /// Closes the connection, waiting at most 2 s for the close to be sent; a connection
    /// still being made is cancelled, so it never comes back. Call from a plain thread,
    /// never a task.
    pub fn stop(mut self) {
        if let Some(client) = self.client.take() {
            self.handle.block_on(client.stop_within(STOP_LIMIT));
        }
        self.task.abort();
    }
}

impl Drop for Link {
    /// A link dropped without [`Link::stop`] is cancelled in the background (dropping must
    /// not block, and may happen on any thread).
    fn drop(&mut self) {
        self.task.abort();
        if let Some(client) = self.client.take() {
            self.handle.spawn(client.stop_within(STOP_LIMIT));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wrap<T>(popped: Popped<T>) -> Next<T> {
    match popped {
        Popped::Item(item) => Next::Item(item),
        Popped::Timeout => Next::Timeout,
        Popped::Stopped => Next::Stopped,
        Popped::Rejected(size) => Next::TooSmall(size),
    }
}
