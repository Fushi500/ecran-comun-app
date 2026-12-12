//! Host session: accepts clients, streams displays, routes input.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_proto::input::InputEvent;
use ec_proto::media::{
    FLAG_KEYFRAME, FrameMeta, MediaEvent, MediaKind, PacketBatch, Packetizer, Reassembler,
};
use ec_proto::msg::{
    CameraStart, Capabilities, ClipboardCaps, Codec, CursorMode, CursorShape, CursorState, DeviceEntry,
    DeviceInfo, Devices, DisplayInfo, ErrorCode, ErrorMsg, FileEntry, Hello, Message, Role, Setup, Side,
    Subscribe, SubscribeResult, VideoLimits, input_kind,
};
use ec_proto::{
    CAMERA_INPUT_MINOR, CLIPBOARD_BATCH_MINOR, Fingerprint, MAX_CLIPBOARD_FILE, MAX_DATAGRAM, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, SETUP_MINOR,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::{AbortHandle, JoinSet};

use crate::clock::{now_us, since_us};
use crate::held_inputs::HeldInputs;
use crate::identity::Identity;
use crate::media::{
    AudioStream, CursorUpdate, EncodedFrame, InputSink, MediaBackend, NoopInputSink, StreamControl,
    StreamWake, SyntheticBackend, VideoParams, VideoStream,
};
use crate::pairing::{self, PairingWindow};
use crate::tls::{self, Policy};
use crate::transfer::{self, Outgoing, ReceivedFile, SentInfo};
use crate::transport::{self, priority};
use crate::trust::TrustStore;
use crate::wire::{read_known, write_msg};
use crate::{Error, Result};

mod bitrate;

use bitrate::{Bitrate, LinkSample, REMOTE_RTT};

/// Minimum parity shards per video frame (Sunshine's `minRequiredFecPackets` idea).
const MIN_PARITY: u16 = 2;
const AUDIO_STREAM: u8 = 0;
const UNWATCHED_GRACE: Duration = Duration::ZERO;
const LINK_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const LINK_LOG_INTERVAL: Duration = Duration::from_secs(10);
const MIN_KEYFRAME_COOLDOWN: Duration = Duration::from_millis(100);
/// The least time between two cursor messages of one display.
const CURSOR_MIN_INTERVAL: Duration = Duration::from_millis(8);

// Recognize the default backend at startup so callers can still adjust the
// synthetic sizing fields after calling HostConfig::synthetic.
static DEFAULT_BACKEND: LazyLock<Arc<dyn MediaBackend>> =
    LazyLock::new(|| Arc::new(SyntheticBackend::default()));

pub use crate::media::{synthetic_frame, synthetic_frame_intact};

#[derive(Clone)]
pub struct HostConfig {
    pub displays: Vec<DisplayInfo>,
    pub incoming_dir: PathBuf,
    /// Synthetic inter-frame size in bytes.
    pub frame_bytes: usize,
    /// Synthetic keyframe size in bytes.
    pub keyframe_bytes: usize,
    pub audio_frame_bytes: usize,
    pub audio_interval: Duration,
    pub max_file_bytes: u64,
    /// Share the clipboard with the active station and the extenders. When false the host
    /// advertises no clipboard and refuses clipboard traffic.
    pub clipboard: bool,
    /// Accept a camera from clients: advertised as `camera_input`, and `CameraStart` and camera
    /// datagrams become `HostEvent::Camera*`. Set it only where something consumes those events.
    pub camera_input: bool,
    pub backend: Arc<dyn MediaBackend>,
    pub input: Option<Arc<dyn InputSink>>,
    /// Called with `true` while at least one session is watched and has a video stream, and
    /// with `false` otherwise: once at start with `false`, then on every change. It runs under
    /// the host's state lock, so it must be quick and must not call back into the host.
    pub on_watched: Option<WatchedCallback>,
    /// What this host says about itself in `Devices` (`docs/setups.md`). `None`: the host is
    /// not listed.
    pub device: Option<DeviceInfo>,
}

/// See [`HostConfig::on_watched`].
pub type WatchedCallback = Arc<dyn Fn(bool) + Send + Sync>;

impl HostConfig {
    pub fn synthetic(displays: Vec<DisplayInfo>, incoming_dir: PathBuf) -> Self {
        let sizes = SyntheticBackend::default();
        Self {
            displays,
            incoming_dir,
            frame_bytes: sizes.frame_bytes,
            keyframe_bytes: sizes.keyframe_bytes,
            audio_frame_bytes: sizes.audio_frame_bytes,
            audio_interval: sizes.audio_interval,
            max_file_bytes: MAX_CLIPBOARD_FILE,
            clipboard: false,
            camera_input: false,
            backend: DEFAULT_BACKEND.clone(),
            input: Some(Arc::new(NoopInputSink)),
            on_watched: None,
            device: None,
        }
    }
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("displays", &self.displays)
            .field("incoming_dir", &self.incoming_dir)
            .field("frame_bytes", &self.frame_bytes)
            .field("keyframe_bytes", &self.keyframe_bytes)
            .field("audio_frame_bytes", &self.audio_frame_bytes)
            .field("audio_interval", &self.audio_interval)
            .field("max_file_bytes", &self.max_file_bytes)
            .field("clipboard", &self.clipboard)
            .field("on_watched", &self.on_watched.is_some())
            .field("camera_input", &self.camera_input)
            .field("device", &self.device.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub enum HostEvent {
    ClientConnected {
        client: Fingerprint,
        name: String,
        role: Role,
        /// The client's `Hello.software` (its version and build, see [`crate::build`]).
        software: String,
    },
    ClientDisconnected {
        client: Fingerprint,
    },
    Paired {
        client: Fingerprint,
        name: String,
    },
    PairingFailed {
        reason: String,
    },
    Subscribed {
        client: Fingerprint,
        display_id: u8,
    },
    /// The display's capture ended on its own; the assignment is gone and the client was told.
    StreamEnded {
        client: Fingerprint,
        display_id: u8,
    },
    Activated {
        client: Fingerprint,
    },
    Input {
        client: Fingerprint,
        event: InputEvent,
        latency_us: u64,
    },
    InputRejected {
        client: Fingerprint,
        display_id: u8,
    },
    KeyframeRequested {
        client: Fingerprint,
        display_id: u8,
    },
    ClipboardText {
        client: Fingerprint,
        text: String,
        latency_us: u64,
    },
    ClipboardFiles {
        client: Fingerprint,
        seq: u32,
        files: Vec<FileEntry>,
        folders: u32,
    },
    ClipboardFetch {
        client: Fingerprint,
        seq: u32,
    },
    ClipboardBatch {
        client: Fingerprint,
        batch: u32,
        files: Vec<ReceivedFile>,
    },
    FileReceived {
        client: Fingerprint,
        file: ReceivedFile,
    },
    /// One Opus packet from the client's microphone.
    Microphone {
        client: Fingerprint,
        index: u32,
        latency_us: u64,
        data: Bytes,
    },
    /// A client picked a setup (`docs/setups.md`). The host already forwarded it to the other
    /// sessions that know it; it keeps nothing.
    Setup {
        client: Fingerprint,
        setup: Setup,
    },
    /// The client began sending a camera (only when `HostConfig::camera_input` is set).
    CameraStarted {
        client: Fingerprint,
        info: CameraStart,
    },
    CameraFrame {
        client: Fingerprint,
        camera_id: u8,
        index: u32,
        keyframe: bool,
        data: Bytes,
        latency_us: u64,
        /// False when a synthetic frame arrived damaged; always true for real codecs.
        intact: bool,
    },
    /// Camera frames `first..=last` were lost; the host drops frames until the next keyframe.
    CameraFramesLost {
        client: Fingerprint,
        camera_id: u8,
        first: u32,
        last: u32,
    },
    /// The client stopped the camera, disconnected, or was replaced by a new connection.
    CameraStopped {
        client: Fingerprint,
        camera_id: u8,
    },
}

/// Maximum simultaneous camera streams a single session may declare via `CameraStart`.
const MAX_CAMERAS: usize = 4;

struct SessionHandle {
    proto_minor: u16,
    /// What the client said about itself (minor 4 and up only).
    device: Option<DeviceInfo>,
    conn: quinn::Connection,
    ctl: mpsc::UnboundedSender<Message>,
    /// Cursor states waiting for the control writer, one per display (latest wins).
    cursor_out: Arc<CursorOut>,
    video: HashMap<u8, VideoTask>,
    watched: bool,
    video_paused: Arc<AtomicBool>,
    video_wake: Arc<StreamWake>,
    resumed_at: Option<u64>,
    audio: Option<MediaTask>,
    /// The reservation that started `audio`, so an audio loop that ends by itself drops
    /// only its own stream.
    audio_generation: Option<u64>,
    audio_send_errors: Arc<AtomicU64>,
    /// Held while one stream checks the datagram send queue's room and queues into it, so
    /// two displays (or a display and audio) never both count on the same room.
    datagram_send: Arc<Mutex<()>>,
    held_inputs: HeldInputs,
    /// Reservation of an audio start that is running outside the lock.
    audio_pending: Option<u64>,
    /// Next audio frame index. Kept across Deactivate/Activate: the client's
    /// reassembler drops indexes it has already passed.
    audio_next: Arc<AtomicU32>,
    /// Next video frame index per display, kept across re-subscribes for the same reason.
    video_next: HashMap<u8, Arc<AtomicU32>>,
    /// Cameras the client started on this connection, paired with a monotonic generation so
    /// restarting an ID retires and resets its reassembler.
    cameras: HashMap<u8, (u64, CameraStart)>,
    next_camera_gen: u64,
    /// Notified whenever `cameras` changes so `client_media_loop` drops stopped buffers at once.
    camera_changed: Arc<tokio::sync::Notify>,
    /// Every display the session asked for and has not unsubscribed, owned or not. A display
    /// it wants but does not own is taken when the session activates and its owner is not watched.
    wants: HashMap<u8, Subscribe>,
    /// Displays the session asked to mirror and has not unsubscribed from or switched to
    /// owning. Kept across codec eviction (`StreamEnded`) so a mirror-only session still
    /// cannot become the active client on `Activate`.
    mirror_wants: HashSet<u8>,
}

impl SessionHandle {
    fn camera_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = self.cameras.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    fn pause_video(&self) {
        self.video_paused.store(true, Ordering::SeqCst);
        self.video_wake.notify();
        // A state still waiting for the control writer must not reach a station that left, and
        // the forwarders send nothing more until the next Activate.
        self.cursor_out.pause();
        for stream in self.video.values() {
            // Let a frame already being queued finish before acknowledging the pause.
            drop(stream.keyframes.lock().expect("keyframe lock"));
        }
    }
}

struct VideoTask {
    _media: MediaTask,
    keyframes: Arc<Mutex<Keyframes>>,
    /// Present when this stream's backend delivers the cursor for the client to draw.
    cursor: Option<CursorTask>,
}

/// The cursor forwarder of one display's stream; stops when dropped.
struct CursorTask {
    /// Wakes the forwarder to send the current shape and state again.
    resync: Arc<Notify>,
    abort: AbortHandle,
}

impl Drop for CursorTask {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// The latest cursor state of each display, waiting for the control writer. A state is
/// replaced, never queued behind another, so a slow stream sends only the newest position.
#[derive(Default)]
struct CursorOut {
    inner: Mutex<CursorQueue>,
    ready: Notify,
}

#[derive(Default)]
struct CursorQueue {
    states: BTreeMap<u8, CursorState>,
    /// Set by a pause, cleared by Activate. The forwarders enqueue under this lock, so nothing
    /// they send can follow the pause.
    paused: bool,
}

impl CursorOut {
    /// Queues `shapes` on the control stream and `state` for the control writer, unless the
    /// session is paused. Returns false when paused (nothing was queued).
    fn send(
        &self,
        ctl: &mpsc::UnboundedSender<Message>,
        shapes: Vec<CursorShape>,
        state: Option<CursorState>,
    ) -> bool {
        let mut queue = self.inner.lock().expect("cursor lock");
        if queue.paused {
            return false;
        }
        for shape in shapes {
            let _ = ctl.send(Message::CursorShape(shape));
        }
        if let Some(state) = state {
            queue.states.insert(state.display_id, state);
            self.ready.notify_one();
        }
        true
    }

    fn remove(&self, display_id: u8) {
        self.inner.lock().expect("cursor lock").states.remove(&display_id);
    }

    fn pause(&self) {
        let mut queue = self.inner.lock().expect("cursor lock");
        queue.paused = true;
        queue.states.clear();
    }

    fn resume(&self) {
        self.inner.lock().expect("cursor lock").paused = false;
    }

    fn take(&self) -> Vec<CursorState> {
        std::mem::take(&mut self.inner.lock().expect("cursor lock").states).into_values().collect()
    }
}

#[derive(Default)]
struct Keyframes {
    /// All mirrors share this encoder. Pace repeated repairs across them,
    /// independently of the owner's recovery and switch requests.
    last_mirror_repair: Option<Instant>,
    repeated_mirror_repair: bool,
    request: Arc<AtomicBool>,
    wake: Arc<StreamWake>,
    pending_since: Option<u64>,
    cooldown_until: Option<Instant>,
    resume_at: Option<u64>,
    ignored: u64,
    /// Losses the client could not repair since the last link sample, one per loss.
    unrepaired: u64,
    /// The last good frame the latest of them named.
    unrepaired_after: Option<u32>,
}

impl Keyframes {
    fn force(&mut self) {
        self.pending_since = Some(now_us());
        self.request.store(true, Ordering::SeqCst);
        self.wake.notify();
    }

    /// Requests a keyframe unless one is already pending or the cooldown is still active.
    fn request_coalesced(&mut self, now: Instant) -> bool {
        if self.pending_since.is_some() || self.cooldown_until.is_some_and(|until| now < until) {
            return false;
        }
        self.force();
        true
    }

    /// Two prompt repairs cover a lost frame and a lost recovery frame.
    /// After that, a struggling mirror must give a large keyframe time to
    /// drain. The link sample retries deferred requests even on an idle screen.
    fn request_for_mirror(&mut self, now: Instant) -> bool {
        let since = self.last_mirror_repair.map(|at| now.saturating_duration_since(at));
        if self.repeated_mirror_repair && since.is_some_and(|d| d < Duration::from_millis(750)) {
            return false;
        }
        if !self.request_coalesced(now) {
            return false;
        }
        self.repeated_mirror_repair = since.is_some_and(|d| d < Duration::from_secs(2));
        self.last_mirror_repair = Some(now);
        true
    }

    fn request_from_client(&mut self, now: Instant) -> bool {
        if self.request_coalesced(now) {
            true
        } else {
            self.ignored += 1;
            false
        }
    }

    fn admits(&self, frame: &EncodedFrame) -> bool {
        self.resume_at.is_none_or(|at| frame.keyframe && frame.pts_us >= at)
    }

    fn sent(&mut self, frame: &EncodedFrame, rtt: Duration, now: Instant) {
        self.resume_at = None;
        // A keyframe sent with no request left in flight serves the pending one, even when the
        // backend stamped it at capture time before the request (otherwise `pending_since`
        // would stay set and every later client request would be ignored).
        if frame.keyframe && self.pending_since.is_some() && !self.request.load(Ordering::SeqCst) {
            self.pending_since = None;
            self.cooldown_until = Some(now + MIN_KEYFRAME_COOLDOWN.max(rtt * 2));
        }
    }

    /// A client asking for a keyframe names the last frame it decoded when frames it could
    /// not repair came after it; its retries for the same loss name the same frame and count
    /// once. A request for any other reason names 0. Known gap: a loss right after frame 0
    /// names 0 too and is not counted.
    fn unrepaired_request(&mut self, last_good_frame: u32) {
        if last_good_frame != 0 && self.unrepaired_after != Some(last_good_frame) {
            self.unrepaired_after = Some(last_good_frame);
            self.unrepaired += 1;
        }
    }

    fn skipped(&mut self, frame: &EncodedFrame) {
        // If the attempted keyframe didn't fit, the backend must produce another.
        if frame.keyframe || self.pending_since.is_none() {
            self.force();
        }
    }
}

#[cfg(test)]
mod keyframe_tests {
    use super::*;

    #[test]
    fn slow_mirrors_share_a_repair_budget_without_delaying_the_owner() {
        let mut keys = Keyframes::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let sent = |keys: &mut Keyframes, ms| {
            assert!(keys.request.swap(false, Ordering::SeqCst));
            let frame = EncodedFrame { data: Bytes::new(), keyframe: true, pts_us: now_us() };
            keys.sent(&frame, Duration::ZERO, at(ms));
        };
        let mut accepted = Vec::new();
        for ms in (0..=2500).step_by(250) {
            if keys.request_for_mirror(at(ms)) {
                accepted.push(ms);
                assert!(!keys.request_for_mirror(at(ms)));
                sent(&mut keys, ms);
            }
            if ms == 500 {
                assert!(keys.request_from_client(at(ms)));
                sent(&mut keys, ms);
                keys.force();
                sent(&mut keys, ms);
            }
        }
        assert_eq!(accepted, [0, 250, 1000, 1750, 2500]);
        assert!(!keys.request_for_mirror(at(2750)));
        assert!(keys.request_for_mirror(at(4500)));
        sent(&mut keys, 4500);
        assert!(keys.request_for_mirror(at(4750)));
    }

    #[test]
    fn retries_for_the_same_loss_count_once() {
        let mut keyframes = Keyframes::default();
        // The client asks at 450 ms and again at 550 ms for the same loss after frame 120.
        keyframes.unrepaired_request(120);
        keyframes.unrepaired_request(120);
        assert_eq!(keyframes.unrepaired, 1);
        // A request for another reason names no frame.
        keyframes.unrepaired_request(0);
        assert_eq!(keyframes.unrepaired, 1);
        // A later loss is a new one.
        keyframes.unrepaired_request(300);
        assert_eq!(keyframes.unrepaired, 2);
    }

    #[test]
    fn pending_and_cooldown_requests_are_coalesced_but_switches_force_a_keyframe() {
        let now = Instant::now();
        let request = Arc::new(AtomicBool::new(false));
        let mut keyframes = Keyframes { request: request.clone(), ..Default::default() };
        let rtt = Duration::from_millis(75);
        assert!(keyframes.request_from_client(now));
        assert!(request.swap(false, Ordering::SeqCst));
        let now = now + Duration::from_secs(1);
        assert!(!keyframes.request_from_client(now));
        let frame = EncodedFrame { data: Bytes::new(), keyframe: true, pts_us: now_us() };
        keyframes.sent(&frame, rtt, now);
        assert!(!keyframes.request_from_client(now + Duration::from_millis(149)));
        assert!(!request.load(Ordering::SeqCst));
        keyframes.force();
        assert!(request.swap(false, Ordering::SeqCst));
        let frame = EncodedFrame { pts_us: now_us(), ..frame };
        let switched_at = now + Duration::from_millis(149);
        keyframes.sent(&frame, rtt, switched_at);
        assert!(keyframes.request_from_client(switched_at + Duration::from_millis(150)));
        assert_eq!(keyframes.ignored, 2);
    }
}

struct MediaTask {
    abort: AbortHandle,
    // Stop capture synchronously before another session can start it.
    _guard: Box<dyn Send>,
}

impl Drop for MediaTask {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

/// The media of an ended session. Dropping it stops capture, which can block, so it is
/// dropped with [`drop_off_lock`] after the state lock is released.
struct Retired {
    _video: HashMap<u8, VideoTask>,
    _audio: Option<MediaTask>,
}

impl SessionHandle {
    /// Injects the release of everything the session still holds and hands back its media.
    fn retire(self, input: Option<&dyn InputSink>) -> Retired {
        if let Some(input) = input {
            for ev in self.held_inputs.releases(now_us()) {
                input.inject(&ev);
            }
        }
        Retired { _video: self.video, _audio: self.audio }
    }
}

/// Drops `value` on a blocking thread and waits for it, so stopping a native capture
/// neither blocks the runtime nor runs under the state lock.
async fn drop_off_lock<T: Send + 'static>(value: T) {
    let _ = tokio::task::spawn_blocking(move || drop(value)).await;
}

#[derive(Clone, Copy)]
struct Assignment {
    owner: Fingerprint,
    /// Identifies one subscription: a start that finishes after the assignment was
    /// cancelled or replaced no longer matches and is dropped.
    generation: u64,
    codec: Codec,
}

struct MirrorSink {
    /// Identifies one mirror subscription: a send that packetized before unsubscribe
    /// or replacement no longer matches and is dropped.
    generation: u64,
    conn: quinn::Connection,
    codec: Codec,
    fec_percent: u8,
    next: Arc<AtomicU32>,
    /// The mirror session's `datagram_send`: its audio and its own displays share the queue.
    datagram_send: Arc<Mutex<()>>,
    /// What this mirror queued, for `SendQueue::admits`.
    queue: SendQueue,
    /// True on join, on a new owner, or after skipping a frame; cleared when a keyframe is
    /// queued. While true, inter-frames are skipped without forcing extra keyframes.
    needs_keyframe: bool,
    /// An explicit refresh may be deferred. Keep sending inter frames to a
    /// healthy viewer that asked for a refresh until the new keyframe is queued.
    refresh_requested: bool,
}

#[derive(Default)]
struct State {
    /// display id -> client that receives it (set when the start is reserved)
    assignments: HashMap<u8, Assignment>,
    /// display id -> clients mirroring that display beside its owner (minor 4 and up)
    mirrors: HashMap<u8, HashMap<Fingerprint, MirrorSink>>,
    sessions: HashMap<Fingerprint, SessionHandle>,
    /// Client whose station made this host active (audio and clipboard go there).
    active: Option<Fingerprint>,
    generations: u64,
    /// One native video start at a time per display: a cancelled start keeps its display's
    /// gate until the backend has returned and its resources are released.
    video_gates: HashMap<u8, Arc<tokio::sync::Mutex<()>>>,
    /// The last value given to `HostConfig::on_watched`.
    watched: bool,
    /// Streams taken from their owner, per display, whose capture is still to be stopped.
    retired: HashMap<u8, Vec<VideoTask>>,
}

impl State {
    /// The `Devices` list: the host itself first, then every session that sent `DeviceInfo`,
    /// ordered by fingerprint so the list is stable.
    fn devices_message(&self, cfg: &HostConfig, own: Fingerprint) -> Message {
        let mut devices: Vec<DeviceEntry> = Vec::new();
        if let Some(info) = &cfg.device {
            devices.push(DeviceEntry { fingerprint: own, info: info.clone() });
        }
        let mut others: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.proto_minor >= SETUP_MINOR)
            .filter_map(|(fp, s)| s.device.as_ref().map(|info| (*fp, info)))
            .collect();
        others.sort_by_key(|(fp, _)| *fp);
        devices.extend(
            others.into_iter().map(|(fingerprint, info)| DeviceEntry { fingerprint, info: info.clone() }),
        );
        devices.truncate(ec_proto::msg::MAX_DEVICES);
        Message::Devices(Devices { devices })
    }

    fn next_generation(&mut self) -> u64 {
        self.generations += 1;
        self.generations
    }

    fn owns(&self, fp: Fingerprint, display_id: u8) -> bool {
        self.assignments.get(&display_id).is_some_and(|a| a.owner == fp)
    }

    fn is_owner(&self, fp: Fingerprint, generation: u64, display_id: u8) -> bool {
        self.assignments.get(&display_id).is_some_and(|a| a.owner == fp && a.generation == generation)
    }

    /// True once the display's video task is committed (not only reserved): a start that is
    /// still running may yet fail, so input is accepted only after it.
    fn streaming(&self, fp: Fingerprint, display_id: u8) -> bool {
        self.owns(fp, display_id) && self.sessions.get(&fp).is_some_and(|s| s.video.contains_key(&display_id))
    }

    fn is_mirroring(&self, fp: Fingerprint) -> bool {
        self.mirrors.values().any(|m| m.contains_key(&fp))
            || self.sessions.get(&fp).is_some_and(|s| !s.mirror_wants.is_empty())
    }

    fn remove_mirror(&mut self, fp: Fingerprint, display_id: u8) {
        if let Some(m) = self.mirrors.get_mut(&display_id) {
            m.remove(&fp);
            if m.is_empty() {
                self.mirrors.remove(&display_id);
            }
        }
    }

    fn remove_mirrors_of(&mut self, fp: Fingerprint) {
        self.mirrors.retain(|_, m| {
            m.remove(&fp);
            !m.is_empty()
        });
    }
}

struct Inner {
    cfg: HostConfig,
    id: Identity,
    trust: TrustStore,
    allow_unknown: Arc<AtomicBool>,
    pairing: Mutex<Option<PairingWindow>>,
    state: Mutex<State>,
    /// The same for the host's audio, which is one resource for every client.
    audio_gate: tokio::sync::Mutex<()>,
    events: mpsc::UnboundedSender<HostEvent>,
}

impl Inner {
    fn emit(&self, e: HostEvent) {
        let _ = self.events.send(e);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("host state lock")
    }

    /// Sends the current `Devices` list to every session at minor 4 or higher. The sends
    /// are channel pushes, so it is safe with the state lock held.
    fn broadcast_devices(&self, st: &State) {
        let msg = st.devices_message(&self.cfg, self.id.fingerprint);
        for session in st.sessions.values().filter(|s| s.proto_minor >= SETUP_MINOR) {
            let _ = session.ctl.send(msg.clone());
        }
    }

    /// Tells `on_watched` when some session is watched and has a video stream, or no longer
    /// is. Called with the state lock held after every change to sessions, so the calls
    /// reach the callback in the order the changes happened.
    fn refresh_watched(&self, st: &mut State) {
        let watched = st.sessions.values().any(|s| s.watched && !s.video.is_empty());
        if watched != st.watched {
            st.watched = watched;
            if let Some(on_watched) = &self.cfg.on_watched {
                on_watched(watched);
            }
        }
    }
}

pub struct Host {
    inner: Arc<Inner>,
    endpoint: quinn::Endpoint,
    accept: tokio::task::JoinHandle<()>,
}

impl Host {
    /// Bind and start accepting. Tests bind to `127.0.0.1:0`.
    pub fn start(
        mut cfg: HostConfig,
        id: Identity,
        trust: TrustStore,
        bind: SocketAddr,
    ) -> Result<(Host, mpsc::UnboundedReceiver<HostEvent>)> {
        if Arc::ptr_eq(&cfg.backend, &DEFAULT_BACKEND) {
            cfg.backend = Arc::new(SyntheticBackend {
                frame_bytes: cfg.frame_bytes,
                keyframe_bytes: cfg.keyframe_bytes,
                audio_frame_bytes: cfg.audio_frame_bytes,
                audio_interval: cfg.audio_interval,
            });
        }
        let allow_unknown = Arc::new(AtomicBool::new(false));
        let policy = Policy::Trusted { trust: trust.clone(), allow_unknown: allow_unknown.clone() };
        let endpoint = transport::server_endpoint(bind, &id, policy)?;
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(on_watched) = &cfg.on_watched {
            on_watched(false);
        }
        let inner = Arc::new(Inner {
            cfg,
            id,
            trust,
            allow_unknown,
            pairing: Mutex::new(None),
            state: Mutex::new(State::default()),
            audio_gate: tokio::sync::Mutex::new(()),
            events: tx,
        });
        let ep = endpoint.clone();
        let inn = inner.clone();
        let accept = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                // Private networks only (LAN, Tailscale, loopback): refuse any other source,
                // during a pairing window too.
                if !transport::allowed_peer(incoming.remote_address().ip()) {
                    incoming.refuse();
                    continue;
                }
                let inn = inn.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await
                        && let Err(e) = handle_connection(inn, conn).await
                    {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        });
        Ok((Host { inner, endpoint, accept }, rx))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint.local_addr().expect("bound endpoint")
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.inner.id.fingerprint
    }

    /// Open a pairing window and return the PIN to show to the user.
    pub fn open_pairing(&self, ttl: Duration) -> String {
        let w = PairingWindow::new(ttl);
        let pin = w.pin().to_string();
        *self.inner.pairing.lock().expect("pairing lock") = Some(w);
        self.inner.allow_unknown.store(true, Ordering::SeqCst);
        // Close the window when its time is up, even if nobody tries to pair.
        let inner = self.inner.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            close_expired_pairing(&inner);
        });
        pin
    }

    pub fn pairing_open(&self) -> bool {
        close_expired_pairing(&self.inner);
        self.inner.allow_unknown.load(Ordering::SeqCst)
    }

    pub fn assignment(&self, display_id: u8) -> Option<Fingerprint> {
        self.inner.state().assignments.get(&display_id).map(|a| a.owner)
    }

    /// Clients mirroring `display_id` right now.
    pub fn mirrors(&self, display_id: u8) -> Vec<Fingerprint> {
        self.inner.state().mirrors.get(&display_id).map(|m| m.keys().copied().collect()).unwrap_or_default()
    }

    pub fn active_client(&self) -> Option<Fingerprint> {
        self.inner.state().active
    }

    pub fn connected_clients(&self) -> Vec<Fingerprint> {
        self.inner.state().sessions.keys().copied().collect()
    }

    /// Send clipboard text to one client. False if the client is not
    /// connected or the text is over `MAX_CLIPBOARD_TEXT` (send it as a transfer).
    pub fn send_clipboard_text(&self, client: &Fingerprint, text: &str) -> bool {
        if text.len() > ec_proto::MAX_CLIPBOARD_TEXT {
            return false;
        }
        let st = self.inner.state();
        st.sessions
            .get(client)
            .map(|s| s.ctl.send(Message::ClipboardText { ts_us: now_us(), text: text.to_string() }).is_ok())
            .unwrap_or(false)
    }

    pub fn send_clipboard_files(
        &self,
        client: &Fingerprint,
        seq: u32,
        files: Vec<FileEntry>,
        folders: u32,
    ) -> bool {
        let Ok(message) = transfer::clipboard_announcement(seq, files, folders) else { return false };
        self.inner.state().sessions.get(client).is_some_and(|session| {
            session.proto_minor >= CLIPBOARD_BATCH_MINOR && session.ctl.send(message).is_ok()
        })
    }

    pub async fn send_clipboard_batch(
        &self,
        client: &Fingerprint,
        batch: u32,
        paths: Vec<PathBuf>,
    ) -> Result<()> {
        let conn = self
            .inner
            .state()
            .sessions
            .get(client)
            .filter(|session| session.proto_minor >= CLIPBOARD_BATCH_MINOR)
            .map(|session| session.conn.clone())
            .ok_or_else(|| Error::Protocol("clipboard batches are unavailable for this client".into()))?;
        transfer::send_clipboard_batch(&conn, batch, paths).await
    }

    /// Send a clipboard file or image to one client.
    pub async fn send_file(&self, client: &Fingerprint, out: Outgoing) -> Result<SentInfo> {
        let conn = {
            let st = self.inner.state();
            st.sessions.get(client).map(|s| s.conn.clone())
        }
        .ok_or_else(|| Error::Protocol("client not connected".into()))?;
        transfer::send(&conn, out).await
    }

    /// Make the next frame of a display a keyframe (e.g. when a station switches to this host).
    pub fn request_keyframe(&self, display_id: u8) -> bool {
        let st = self.inner.state();
        let Some(owner) = st.assignments.get(&display_id).map(|a| a.owner) else { return false };
        let Some(v) = st.sessions.get(&owner).and_then(|s| s.video.get(&display_id)) else { return false };
        v.keyframes.lock().expect("keyframe lock").force();
        true
    }

    /// Forget a paired device: it leaves the trust store and its connection, if any, closes
    /// at once; it cannot connect again without a new pairing. True when it was paired.
    /// The caller saves the trust store.
    pub fn revoke(&self, client: &Fingerprint) -> bool {
        let known = self.inner.trust.remove(client);
        if let Some(session) = self.inner.state().sessions.get(client) {
            session.conn.close(3u32.into(), b"revoked");
        }
        known
    }

    /// Close a client's connection (it may reconnect).
    pub fn kick(&self, client: &Fingerprint) -> bool {
        let st = self.inner.state();
        st.sessions.get(client).map(|s| s.conn.close(2u32.into(), b"kicked")).is_some()
    }

    pub async fn shutdown(&self) {
        self.endpoint.close(0u32.into(), b"host stopping");
        self.accept.abort();
        self.endpoint.wait_idle().await;
    }
}

fn close_expired_pairing(inner: &Inner) {
    let mut w = inner.pairing.lock().expect("pairing lock");
    if w.as_ref().is_some_and(PairingWindow::expired) {
        *w = None;
        inner.allow_unknown.store(false, Ordering::SeqCst);
    }
}

async fn handle_connection(inner: Arc<Inner>, conn: quinn::Connection) -> Result<()> {
    let fp = tls::peer_fingerprint(&conn)?;
    // This host's own identity is the station on the same machine, never a pairing.
    if fp != inner.id.fingerprint && !inner.trust.contains(&fp) {
        // Only reachable while a pairing window is open (the TLS verifier
        // refuses unknown devices otherwise).
        let r = pairing::host_side(&conn, &inner.id, &inner.trust, &inner.pairing, &inner.allow_unknown, fp)
            .await;
        match r {
            Ok(name) => inner.emit(HostEvent::Paired { client: fp, name }),
            Err(e) => inner.emit(HostEvent::PairingFailed { reason: e.to_string() }),
        }
        conn.close(0u32.into(), b"pairing finished");
        return Ok(());
    }
    run_session(inner, conn, fp).await
}

async fn run_session(inner: Arc<Inner>, conn: quinn::Connection, fp: Fingerprint) -> Result<()> {
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(5), conn.accept_bi())
        .await
        .map_err(|_| Error::Timeout("control stream"))??;
    let _ = send.set_priority(priority::CONTROL);
    // A device that stalls before its Hello is not left waiting with a trusted handshake.
    let first = tokio::time::timeout(Duration::from_secs(10), read_known(&mut recv))
        .await
        .map_err(|_| Error::Timeout("hello"))??;
    let hello = match first {
        Some(Ok(Message::Hello(h))) => h,
        Some(Ok(Message::PairStart { client_name, spake })) => {
            // A trusted device pairing again: its first pairing completed here but
            // the final PairResult was lost. Needs an open window and the PIN again.
            let r = pairing::host_pair(
                &conn,
                send,
                recv,
                client_name,
                spake,
                &inner.id,
                &inner.trust,
                &inner.pairing,
                &inner.allow_unknown,
                fp,
            )
            .await;
            match r {
                Ok(name) => inner.emit(HostEvent::Paired { client: fp, name }),
                Err(e) => inner.emit(HostEvent::PairingFailed { reason: e.to_string() }),
            }
            conn.close(0u32.into(), b"pairing finished");
            return Ok(());
        }
        _ => return Err(Error::Protocol("expected Hello".into())),
    };
    if hello.proto_major != PROTOCOL_MAJOR {
        let detail = format!("protocol {} not supported", hello.proto_major);
        write_msg(&mut send, &Message::Error(ErrorMsg { code: ErrorCode::Refused, detail })).await?;
        conn.close(3u32.into(), b"protocol version");
        return Ok(());
    }
    write_msg(
        &mut send,
        &Message::Hello(Hello {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            role: Role::Host,
            device_name: inner.id.name.clone(),
            software: crate::build::SOFTWARE.into(),
        }),
    )
    .await?;
    write_msg(&mut send, &Message::Capabilities(host_capabilities(&inner.cfg, hello.proto_minor))).await?;

    // Single writer for the control stream.
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<Message>();
    let cursor_out = Arc::new(CursorOut::default());
    let mut tasks = JoinSet::new();
    let cursor_ready = cursor_out.clone();
    tasks.spawn(async move {
        // A message that cannot be encoded is skipped; only a stream error ends the writer.
        async fn write(send: &mut quinn::SendStream, m: &Message) -> bool {
            let Ok(frame) = m.to_frame() else {
                tracing::warn!("dropping control message that cannot be encoded");
                return true;
            };
            send.write_all(&frame).await.is_ok()
        }
        loop {
            // Queued messages go first: a cursor shape is queued before the state that uses it.
            tokio::select! {
                biased;
                m = ctl_rx.recv() => {
                    let Some(m) = m else { break };
                    if !write(&mut send, &m).await {
                        break;
                    }
                }
                () = cursor_ready.ready.notified() => {
                    let states = cursor_ready.take();
                    // A shape is queued on `ctl` before the state that names it; the states were
                    // taken after that, so write everything queued first.
                    while let Ok(m) = ctl_rx.try_recv() {
                        if !write(&mut send, &m).await {
                            return;
                        }
                    }
                    for state in states {
                        if !write(&mut send, &Message::CursorState(state)).await {
                            return;
                        }
                    }
                }
            }
        }
    });

    // Register; a newer connection from the same device replaces an older one
    // (e.g. the client noticed a network drop before we did).
    let replaced = {
        let mut st = inner.state();
        // Revoked since its handshake: `revoke` drops the trust before it takes this lock, so
        // either it sees this session or this sees the trust gone.
        if fp != inner.id.fingerprint && !inner.trust.contains(&fp) {
            drop(st);
            conn.close(3u32.into(), b"revoked");
            return Ok(());
        }
        let replaced = st.sessions.remove(&fp).map(|old| {
            old.conn.close(4u32.into(), b"replaced by a new connection");
            let cameras = old.camera_ids();
            (old.retire(inner.cfg.input.as_deref()), cameras)
        });
        st.assignments.retain(|_, a| a.owner != fp);
        st.remove_mirrors_of(fp);
        if st.active == Some(fp) {
            st.active = None;
        }
        let camera_changed = Arc::new(tokio::sync::Notify::new());
        st.sessions.insert(
            fp,
            SessionHandle {
                proto_minor: hello.proto_minor,
                device: None,
                conn: conn.clone(),
                ctl: ctl_tx.clone(),
                cursor_out: cursor_out.clone(),
                video: HashMap::new(),
                watched: true,
                video_paused: Arc::default(),
                video_wake: Arc::default(),
                resumed_at: None,
                audio: None,
                audio_generation: None,
                audio_send_errors: Arc::default(),
                datagram_send: Arc::default(),
                held_inputs: HeldInputs::default(),
                audio_pending: None,
                audio_next: Arc::new(AtomicU32::new(0)),
                video_next: HashMap::new(),
                cameras: HashMap::new(),
                next_camera_gen: 0,
                camera_changed: camera_changed.clone(),
                wants: HashMap::new(),
                mirror_wants: HashSet::new(),
            },
        );
        inner.refresh_watched(&mut st);
        // A replaced session has no `DeviceInfo` yet, so its entry leaves the list until
        // the new connection announces itself.
        inner.broadcast_devices(&st);
        (replaced, camera_changed)
    };
    let (replaced, camera_changed) = replaced;
    if let Some((_, cameras)) = &replaced {
        // The new connection starts its cameras again; the sink starts clean.
        emit_camera_stops(&inner, fp, cameras);
    }
    drop_off_lock(replaced.map(|(retired, _)| retired)).await;
    inner.emit(HostEvent::ClientConnected {
        client: fp,
        name: hello.device_name.clone(),
        role: hello.role,
        software: hello.software.clone(),
    });

    tasks.spawn(input_loop(inner.clone(), conn.clone(), fp, ctl_tx.clone()));
    tasks.spawn(transfer_loop(inner.clone(), conn.clone(), fp, hello.proto_minor));
    tasks.spawn(client_media_loop(inner.clone(), conn.clone(), fp, camera_changed));

    let result = control_loop(&inner, &conn, fp, &ctl_tx, &mut recv).await;

    // Clean up only if this connection is still the registered one.
    let mut cameras = Vec::new();
    let (was_current, retired) = {
        let mut st = inner.state();
        let current = is_current(&st, fp, &conn);
        let mut retired = None;
        if current {
            retired = st.sessions.remove(&fp).map(|s| {
                cameras = s.camera_ids();
                s.retire(inner.cfg.input.as_deref())
            });
            st.assignments.retain(|_, a| a.owner != fp);
            st.remove_mirrors_of(fp);
            if st.active == Some(fp) {
                st.active = None;
            }
            inner.refresh_watched(&mut st);
            inner.broadcast_devices(&st);
        }
        (current, retired)
    };
    drop_off_lock(retired).await;
    tasks.abort_all();
    // A replaced connection ending is not a disconnect: the device is still here.
    if was_current {
        emit_camera_stops(&inner, fp, &cameras);
        inner.emit(HostEvent::ClientDisconnected { client: fp });
    }
    result
}

fn emit_camera_stops(inner: &Inner, client: Fingerprint, camera_ids: &[u8]) {
    for &camera_id in camera_ids {
        inner.emit(HostEvent::CameraStopped { client, camera_id });
    }
}

/// `peer_minor` is the client's `Hello.proto_minor`: a client below `CAMERA_INPUT_MINOR` does not
/// know `camera_input` and is told false.
fn host_capabilities(cfg: &HostConfig, peer_minor: u16) -> Capabilities {
    Capabilities {
        displays: cfg.displays.clone(),
        video_codecs: cfg.backend.video_codecs(),
        audio_codecs: cfg.backend.audio_codecs(),
        input_kinds: input_kind::KEYBOARD
            | input_kind::MOUSE
            | input_kind::SCROLL
            | input_kind::TEXT
            | input_kind::TOUCH,
        audio_out: true,
        microphone: true,
        clipboard: ClipboardCaps {
            text: cfg.clipboard,
            image: cfg.clipboard,
            files: cfg.clipboard,
            max_file_bytes: cfg.max_file_bytes,
        },
        camera_input: cfg.camera_input && peer_minor >= CAMERA_INPUT_MINOR,
    }
}

/// Forwards a setup to every other session at minor 4 or higher and reports it.
fn relay_setup(inner: &Inner, conn: &quinn::Connection, fp: Fingerprint, setup: Setup) {
    {
        let st = inner.state();
        if !is_current(&st, fp, conn) {
            return;
        }
        for (other, session) in &st.sessions {
            if *other != fp && session.proto_minor >= SETUP_MINOR {
                let _ = session.ctl.send(Message::Setup(setup.clone()));
            }
        }
    }
    inner.emit(HostEvent::Setup { client: fp, setup });
}

/// The least time between two `Setup` messages the host relays for one session.
const SETUP_INTERVAL: Duration = Duration::from_millis(250);

/// A setup is usually a delta for just one display. Keep unrelated updates
/// in order across the rate limit. Relay each message with its original stamp
/// and contents so receivers can deduplicate it across multiple hosts.
fn enqueue_setup(pending: &mut VecDeque<Setup>, next: Setup) {
    pending.retain(|earlier| {
        (earlier.issued_ms, earlier.nonce) > (next.issued_ms, next.nonce)
            || earlier
                .assignments
                .iter()
                .any(|a| !next.assignments.iter().any(|change| change.device == a.device))
    });
    // Bound a sender's backlog to one full desk of independent commands.
    if pending.len() == ec_proto::msg::MAX_SETUP_ASSIGNMENTS {
        pending.pop_front();
    }
    pending.push_back(next);
}

async fn control_loop(
    inner: &Arc<Inner>,
    conn: &quinn::Connection,
    fp: Fingerprint,
    ctl: &mpsc::UnboundedSender<Message>,
    recv: &mut quinn::RecvStream,
) -> Result<()> {
    // What the client asked for each display before subscribing.
    let mut asks = Asks::default();
    let mut pause_at = None;
    // Per-session relay budget and bounded updates awaiting their turn.
    let mut last_setup: Option<Instant> = None;
    let mut pending_setups = VecDeque::new();
    loop {
        let read = read_known(recv);
        tokio::pin!(read);
        let received = loop {
            let pause_deadline = pause_at.unwrap_or_else(tokio::time::Instant::now);
            let setup_deadline = tokio::time::Instant::from_std(
                last_setup.map_or_else(Instant::now, |at| at + SETUP_INTERVAL),
            );
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(pause_deadline), if pause_at.is_some() => {
                    pause_at = None;
                    if let Some(session) = inner.state().sessions.get(&fp)
                        && session.conn.stable_id() == conn.stable_id() && !session.watched
                    {
                        session.pause_video();
                    }
                }
                () = tokio::time::sleep_until(setup_deadline), if !pending_setups.is_empty() => {
                    if let Some(setup) = pending_setups.pop_front() {
                        relay_setup(inner, conn, fp, setup);
                        last_setup = Some(Instant::now());
                    }
                }
                // Keep the same read future because it may have read part of a message.
                received = &mut read => break received,
            }
        };
        let msg = match received {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => {
                let _ =
                    ctl.send(Message::Error(ErrorMsg { code: ErrorCode::BadMessage, detail: e.to_string() }));
                continue;
            }
            Ok(None) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        match msg {
            Message::VideoLimits(l) => {
                asks.limits.insert(l.display_id, l);
            }
            Message::CursorMode(m) => {
                asks.cursor_modes.insert(m.display_id, m);
            }
            Message::DisplaySide(m) => {
                asks.sides.insert(m.display_id, m.side);
            }
            Message::Subscribe(s) => {
                // Reserve in order, start in a task: the loop keeps reading meanwhile.
                match reserve_video(inner, conn, fp, &s, asks.of(s.display_id), ctl) {
                    Reserve::Refused(r) => {
                        let _ = ctl.send(Message::SubscribeResult(r));
                    }
                    Reserve::Answered => {}
                    Reserve::Start(job) => {
                        tokio::spawn(start_video(inner.clone(), conn.clone(), fp, s, job, ctl.clone()));
                    }
                }
            }
            Message::Unsubscribe { display_id } => {
                let (stopped, cursor_out) = {
                    let mut st = inner.state();
                    if !is_current(&st, fp, conn) {
                        (None, None)
                    } else {
                        if let Some(session) = st.sessions.get_mut(&fp) {
                            session.wants.remove(&display_id);
                            session.mirror_wants.remove(&display_id);
                        }
                        st.remove_mirror(fp, display_id);
                        if st.owns(fp, display_id) {
                            // Lift what the client holds on this display before it loses it.
                            release_display(&mut st, inner.cfg.input.as_deref(), fp, display_id);
                            st.assignments.remove(&display_id);
                            let out = match st.sessions.get_mut(&fp) {
                                Some(s) => (s.video.remove(&display_id), Some(s.cursor_out.clone())),
                                None => (None, None),
                            };
                            inner.refresh_watched(&mut st);
                            out
                        } else {
                            (None, None)
                        }
                    }
                };
                drop_off_lock(stopped).await;
                // The forwarder is stopped now; what it left waiting must not be written.
                if let Some(out) = cursor_out {
                    out.remove(display_id);
                }
            }
            Message::Activate => {
                pause_at = None;
                if let Some((job, videos)) = activate_session(inner, conn, fp, &asks, ctl) {
                    for (s, video) in videos {
                        tokio::spawn(start_video(inner.clone(), conn.clone(), fp, s, video, ctl.clone()));
                    }
                    tokio::spawn(start_audio(inner.clone(), conn.clone(), fp, job));
                }
            }
            Message::Deactivate => {
                let stopped = {
                    let mut st = inner.state();
                    if !is_current(&st, fp, conn) {
                        continue;
                    }
                    if st.active == Some(fp) {
                        st.active = None;
                    }
                    let stopped = st.sessions.get_mut(&fp).and_then(|s| {
                        if s.watched {
                            s.watched = false;
                            if UNWATCHED_GRACE.is_zero() {
                                s.pause_video();
                            } else {
                                pause_at = Some(tokio::time::Instant::now() + UNWATCHED_GRACE);
                            }
                        }
                        s.audio_pending = None;
                        s.audio.take()
                    });
                    inner.refresh_watched(&mut st);
                    stopped
                };
                drop_off_lock(stopped).await;
            }
            Message::CameraStart(info) if inner.cfg.camera_input => {
                let mut st = inner.state();
                if is_current(&st, fp, conn)
                    && let Some(session) = st.sessions.get_mut(&fp)
                {
                    if session.cameras.len() >= MAX_CAMERAS && !session.cameras.contains_key(&info.camera_id)
                    {
                        tracing::warn!(
                            client = %ec_proto::fingerprint_hex(&fp),
                            camera_id = info.camera_id,
                            limit = MAX_CAMERAS,
                            "ignoring CameraStart above per-session camera limit"
                        );
                        continue;
                    }
                    session.next_camera_gen = session.next_camera_gen.wrapping_add(1);
                    let generation = session.next_camera_gen;
                    session.cameras.insert(info.camera_id, (generation, info));
                    session.camera_changed.notify_one();
                    // Under the lock, so no frame of this camera is reported before it.
                    inner.emit(HostEvent::CameraStarted { client: fp, info });
                }
            }
            Message::CameraStop { camera_id } => {
                let mut st = inner.state();
                if is_current(&st, fp, conn)
                    && let Some(session) = st.sessions.get_mut(&fp)
                    && session.cameras.remove(&camera_id).is_some()
                {
                    session.camera_changed.notify_one();
                    inner.emit(HostEvent::CameraStopped { client: fp, camera_id });
                }
            }
            Message::Setup(setup) => {
                if !pending_setups.is_empty() || last_setup.is_some_and(|at| at.elapsed() < SETUP_INTERVAL) {
                    enqueue_setup(&mut pending_setups, setup);
                } else {
                    relay_setup(inner, conn, fp, setup);
                    last_setup = Some(Instant::now());
                }
            }
            Message::DeviceInfo(info) => {
                let mut st = inner.state();
                if !is_current(&st, fp, conn) {
                    continue;
                }
                let Some(session) = st.sessions.get_mut(&fp) else { continue };
                if session.proto_minor >= SETUP_MINOR && session.device.as_ref() != Some(&info) {
                    session.device = Some(info);
                    inner.broadcast_devices(&st);
                }
            }
            Message::KeyframeRequest { display_id, last_good_frame } => {
                let mut st = inner.state();
                if !is_current(&st, fp, conn) {
                    continue;
                }
                let owner_fp = if st.sessions.get(&fp).is_some_and(|s| s.video.contains_key(&display_id)) {
                    Some(fp)
                } else if let Some(sink) = st.mirrors.get_mut(&display_id).and_then(|m| m.get_mut(&fp)) {
                    sink.refresh_requested = true;
                    st.assignments.get(&display_id).map(|a| a.owner)
                } else {
                    None
                };
                if let Some(v) =
                    owner_fp.and_then(|owner| st.sessions.get(&owner)).and_then(|s| s.video.get(&display_id))
                {
                    let mut keyframes = v.keyframes.lock().expect("keyframe lock");
                    // Only the owner's own losses drive its link's bitrate: a mirror's loss
                    // happened on another connection.
                    let now = Instant::now();
                    let accepted = if owner_fp == Some(fp) {
                        keyframes.unrepaired_request(last_good_frame);
                        keyframes.request_from_client(now)
                    } else if keyframes.request_for_mirror(now) {
                        true
                    } else {
                        keyframes.ignored += 1;
                        false
                    };
                    if accepted {
                        inner.emit(HostEvent::KeyframeRequested { client: fp, display_id });
                    }
                }
            }
            Message::Ping { seq, ts_us } => {
                let _ = ctl.send(Message::Pong { seq, ts_us });
            }
            Message::ClipboardText { ts_us, text }
                if inner.cfg.clipboard && text.len() <= ec_proto::MAX_CLIPBOARD_TEXT =>
            {
                if is_current(&inner.state(), fp, conn) {
                    inner.emit(HostEvent::ClipboardText { client: fp, text, latency_us: since_us(ts_us) });
                }
            }
            Message::ClipboardFiles { seq, files, folders } => {
                if clipboard_batch_peer(inner, fp, conn)
                    && let Ok(Message::ClipboardFiles { files, .. }) =
                        transfer::clipboard_announcement(seq, files, folders)
                {
                    inner.emit(HostEvent::ClipboardFiles { client: fp, seq, files, folders });
                }
            }
            Message::ClipboardFetch { seq } => {
                if clipboard_batch_peer(inner, fp, conn) {
                    inner.emit(HostEvent::ClipboardFetch { client: fp, seq });
                }
            }
            other => tracing::debug!(type_id = other.type_id(), "host ignoring control message"),
        }
    }
}

/// Injects the release of what `fp` holds on `display_id`.
fn release_display(st: &mut State, input: Option<&dyn InputSink>, fp: Fingerprint, display_id: u8) {
    let (Some(input), Some(session)) = (input, st.sessions.get_mut(&fp)) else { return };
    for ev in session.held_inputs.release_display(display_id, now_us()) {
        input.inject(&ev);
    }
}

enum Reserve {
    /// Refused; the caller answers.
    Refused(SubscribeResult),
    /// Already streaming: `Ok` was queued under the lock.
    Answered,
    Start(VideoJob),
}

struct VideoJob {
    generation: u64,
    params: VideoParams,
    next: Arc<AtomicU32>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

/// The reason a host gives when another device already streams the display asked for.
/// Extenders match on it to try the next display, see `ec_client::extender`.
pub const REFUSED_TAKEN: &str = "display is streamed to another device";

/// Queues `SubscribeResult::Ok` and reports the subscription. Called with the state lock
/// held, before anything that could end the stream can run: a `StreamEnded` is then never
/// queued ahead of the `Ok` it follows.
fn queue_subscribed(inner: &Inner, ctl: &mpsc::UnboundedSender<Message>, fp: Fingerprint, display_id: u8) {
    let _ = ctl.send(Message::SubscribeResult(SubscribeResult::Ok { display_id }));
    inner.emit(HostEvent::Subscribed { client: fp, display_id });
}

/// Fps cap on links slower than [`REMOTE_RTT`].
const REMOTE_MAX_FPS: u16 = 60;

/// The stream's fps: what the client asked, at most the display's refresh, and at most
/// [`REMOTE_MAX_FPS`] when the first RTT is above [`REMOTE_RTT`].
fn choose_fps(requested: u16, refresh_hz: u16, rtt: Duration) -> u16 {
    let fps = requested.clamp(1, refresh_hz.max(1));
    if rtt > REMOTE_RTT { fps.min(REMOTE_MAX_FPS) } else { fps }
}

#[cfg(test)]
mod fps_tests {
    use super::*;

    #[test]
    fn fps_choice() {
        let lan = Duration::from_millis(1);
        assert_eq!(choose_fps(144, 144, lan), 144);
        assert_eq!(choose_fps(144, 60, lan), 60);
        assert_eq!(choose_fps(60, 144, lan), 60);
        assert_eq!(choose_fps(0, 144, lan), 1);
        assert_eq!(choose_fps(30, 0, lan), 1);
        assert_eq!(choose_fps(144, 144, REMOTE_RTT), 144);
        assert_eq!(choose_fps(144, 144, Duration::from_millis(9)), 60);
        assert_eq!(choose_fps(30, 144, Duration::from_millis(50)), 30);
    }
}

/// What a client asked for each display before subscribing to it (`VideoLimits`,
/// `CursorMode`, `DisplaySide`), applied when that display's stream starts.
#[derive(Default)]
struct Asks {
    limits: HashMap<u8, VideoLimits>,
    cursor_modes: HashMap<u8, CursorMode>,
    sides: HashMap<u8, Side>,
}

/// What a client asked for one display.
#[derive(Clone, Copy, Default)]
struct Ask {
    limits: Option<VideoLimits>,
    client_cursor: bool,
    side: Side,
}

impl Asks {
    fn of(&self, display_id: u8) -> Ask {
        Ask {
            limits: self.limits.get(&display_id).copied(),
            client_cursor: self.cursor_modes.get(&display_id).is_some_and(|m| m.client_side),
            side: self.sides.get(&display_id).copied().unwrap_or_default(),
        }
    }
}

/// Checks a subscription and reserves its display under the lock. Starting the capture
/// is left to [`start_video`], so the caller's loop is never held up by a slow start.
fn reserve_video(
    inner: &Arc<Inner>,
    conn: &quinn::Connection,
    fp: Fingerprint,
    s: &Subscribe,
    ask: Ask,
    ctl: &mpsc::UnboundedSender<Message>,
) -> Reserve {
    let mut st = inner.state();
    if !is_current(&st, fp, conn) {
        return Reserve::Refused(SubscribeResult::Refused {
            display_id: s.display_id,
            reason: "connection was replaced by a newer one".into(),
        });
    }
    // A client below `SETUP_MINOR` does not know `mirror`.
    let mut s = s.clone();
    if st.sessions[&fp].proto_minor < SETUP_MINOR {
        s.mirror = false;
    }
    if s.mirror {
        return reserve_mirror(inner, &mut st, fp, &s, conn, ctl);
    }
    // Remembered even when refused, whatever the reason: when the session activates the host
    // checks it again and takes the display or repeats the refusal.
    let session = st.sessions.get_mut(&fp).expect("current session");
    session.mirror_wants.remove(&s.display_id);
    session.wants.insert(s.display_id, s.clone());
    reserve_locked(inner, &mut st, fp, &s, ask, conn, ctl)
}

/// Subscribes `fp` as a mirror of `s.display_id` under the lock. Mirrors never own the
/// display, never take over from an owner, and wait without frames when no owner exists.
fn reserve_mirror(
    inner: &Inner,
    st: &mut State,
    fp: Fingerprint,
    s: &Subscribe,
    conn: &quinn::Connection,
    ctl: &mpsc::UnboundedSender<Message>,
) -> Reserve {
    let refuse = |reason: &str| {
        Reserve::Refused(SubscribeResult::Refused { display_id: s.display_id, reason: reason.into() })
    };
    if st.owns(fp, s.display_id) {
        return refuse("already owns this display");
    }
    // Remember mirror intent even if refused (e.g. codec mismatch), and clear any earlier
    // refused owning request so a later Activate never takes over the display or steals
    // active state.
    {
        let session = st.sessions.get_mut(&fp).expect("current session");
        session.wants.remove(&s.display_id);
        session.mirror_wants.insert(s.display_id);
    }
    if !inner.cfg.displays.iter().any(|d| d.id == s.display_id) {
        return refuse("no such display");
    }
    if !inner.cfg.backend.video_codecs().contains(&s.codec) {
        return refuse("codec not available on this host");
    }
    if let Some(a) = st.assignments.get(&s.display_id)
        && a.codec != s.codec
    {
        return refuse(&format!("display is streamed with {:?}, not {:?}", a.codec, s.codec));
    }
    let fec_percent = s.fec_percent.min(100);
    // Duplicate mirror subscription on the same display is idempotent and does not request
    // another keyframe.
    if let Some(sink) = st.mirrors.get_mut(&s.display_id).and_then(|m| m.get_mut(&fp)) {
        sink.fec_percent = fec_percent;
        sink.codec = s.codec;
        queue_subscribed(inner, ctl, fp, s.display_id);
        return Reserve::Answered;
    }
    let session = st.sessions.get_mut(&fp).expect("current session");
    let datagram_send = session.datagram_send.clone();
    let next = session.video_next.entry(s.display_id).or_default().clone();
    let generation = st.next_generation();
    st.mirrors.entry(s.display_id).or_default().insert(
        fp,
        MirrorSink {
            generation,
            conn: conn.clone(),
            codec: s.codec,
            fec_percent,
            next,
            datagram_send,
            queue: SendQueue::default(),
            needs_keyframe: true,
            refresh_requested: false,
        },
    );
    // Ask the active owner's backend for a keyframe so the joining mirror starts cleanly,
    // coalesced with any pending request or cooldown.
    if let Some(owner) = st.assignments.get(&s.display_id).map(|a| a.owner)
        && let Some(v) = st.sessions.get(&owner).and_then(|sess| sess.video.get(&s.display_id))
    {
        v.keyframes.lock().expect("keyframe lock").request_coalesced(Instant::now());
    }
    queue_subscribed(inner, ctl, fp, s.display_id);
    Reserve::Answered
}

/// Checks `s` and reserves its display for `fp` under the lock. A display owned by another session goes to a
/// watched `fp` when that owner is not watched: the owner's stream stops and it is told
/// `StreamEnded`. An unwatched `fp` never takes a display, so two unwatched stations cannot
/// take it back and forth.
fn reserve_locked(
    inner: &Inner,
    st: &mut State,
    fp: Fingerprint,
    s: &Subscribe,
    ask: Ask,
    conn: &quinn::Connection,
    ctl: &mpsc::UnboundedSender<Message>,
) -> Reserve {
    let refuse = |reason: &str| {
        Reserve::Refused(SubscribeResult::Refused { display_id: s.display_id, reason: reason.into() })
    };
    let Some(display) = inner.cfg.displays.iter().find(|d| d.id == s.display_id) else {
        return refuse("no such display");
    };
    if !inner.cfg.backend.video_codecs().contains(&s.codec) {
        return refuse("codec not available on this host");
    }
    match st.assignments.get(&s.display_id).copied() {
        Some(a) if a.owner != fp => {
            let takeable = st.sessions.get(&fp).is_some_and(|session| session.watched)
                && st.sessions.get(&a.owner).is_none_or(|owner| !owner.watched);
            if !takeable {
                return refuse(REFUSED_TAKEN);
            }
            take_from_owner(inner, st, a.owner, s.display_id);
        }
        Some(_) if st.streaming(fp, s.display_id) => {
            queue_subscribed(inner, ctl, fp, s.display_id);
            return Reserve::Answered;
        }
        // An earlier subscription is still starting; it may yet fail, so do not promise.
        Some(_) => return refuse("display is still starting"),
        None => {}
    }
    st.remove_mirror(fp, s.display_id);
    let generation = st.next_generation();
    st.assignments.insert(s.display_id, Assignment { owner: fp, generation, codec: s.codec });
    let session = st.sessions.get_mut(&fp).expect("current session");
    let next = session.video_next.entry(s.display_id).or_default().clone();
    let control = StreamControl {
        paused: session.video_paused.clone(),
        wake: session.video_wake.clone(),
        ..StreamControl::default()
    };
    let gate = st.video_gates.entry(s.display_id).or_default().clone();
    let rtt = conn.stats().path.rtt;
    let refresh_hz = display.refresh_hz;
    let fps = choose_fps(s.max_fps, refresh_hz, rtt);
    let reason = if rtt > REMOTE_RTT && fps < s.max_fps.clamp(1, display.refresh_hz.max(1)) {
        "remote cap"
    } else if fps < s.max_fps {
        "display refresh"
    } else {
        "requested"
    };
    tracing::info!(
        display_id = s.display_id,
        fps,
        requested = s.max_fps,
        refresh = refresh_hz,
        ?rtt,
        reason,
        "stream fps"
    );
    Reserve::Start(VideoJob {
        generation,
        params: VideoParams {
            display: display.clone(),
            codec: s.codec,
            fps,
            limits: ask.limits,
            client_cursor: ask.client_cursor,
            side: ask.side,
            control,
        },
        next,
        gate,
    })
}

/// Ends `owner`'s hold on `display_id` like [`stream_ended`] does: lifts what it holds there,
/// drops the assignment and tells it. Its send loop is aborted at once; the stream itself is
/// queued in `State::retired` and stopped, off the lock, by the next start of this display
/// before that start touches the backend. An owner whose start is still running gets no
/// message: that start is answered `Refused` once it returns.
fn take_from_owner(inner: &Inner, st: &mut State, owner: Fingerprint, display_id: u8) {
    release_display(st, inner.cfg.input.as_deref(), owner, display_id);
    st.assignments.remove(&display_id);
    let Some(session) = st.sessions.get_mut(&owner) else { return };
    let Some(mut task) = session.video.remove(&display_id) else { return };
    task._media.abort.abort();
    // Stop the cursor forwarder and drop what it left waiting: nothing for this display follows
    // the StreamEnded error, as after a Deactivate. The new owner's Activate resumes its own queue.
    drop(task.cursor.take());
    session.cursor_out.remove(display_id);
    let _ = session.ctl.send(Message::Error(ErrorMsg {
        code: ErrorCode::StreamEnded,
        detail: format!("display {display_id} went to the station that shows this host; subscribe again"),
    }));
    st.retired.entry(display_id).or_default().push(task);
    // The owner keeps its `watched` flag and loses a stream; the host-wide signal follows.
    inner.refresh_watched(st);
    inner.emit(HostEvent::StreamEnded { client: owner, display_id });
}

/// Starts the capture for a reserved display, commits it if the reservation still holds,
/// and answers the client.
async fn start_video(
    inner: Arc<Inner>,
    conn: quinn::Connection,
    fp: Fingerprint,
    s: Subscribe,
    job: VideoJob,
    ctl: mpsc::UnboundedSender<Message>,
) {
    // `Ok` is queued inside the commit; only a refusal is answered here. It is queued under the
    // lock, like `Ok`, and dropped when the session owns the display again under a newer
    // reservation (an `Activate` took it meanwhile): the newer start answers for it, and this
    // one would be taken for the answer to the activation.
    if let Err(refused) = start_video_inner(&inner, &conn, fp, &s, job, &ctl).await {
        let st = inner.state();
        if !(is_current(&st, fp, &conn) && st.owns(fp, s.display_id)) {
            let _ = ctl.send(Message::SubscribeResult(refused));
        }
    }
}

async fn start_video_inner(
    inner: &Arc<Inner>,
    conn: &quinn::Connection,
    fp: Fingerprint,
    s: &Subscribe,
    job: VideoJob,
    ctl: &mpsc::UnboundedSender<Message>,
) -> Result<(), SubscribeResult> {
    let VideoJob { generation, params, next, gate } = job;
    let refuse = |reason: &str| SubscribeResult::Refused { display_id: s.display_id, reason: reason.into() };
    let reserved = |st: &State| {
        is_current(st, fp, conn)
            && st.assignments.get(&s.display_id).is_some_and(|a| a.owner == fp && a.generation == generation)
    };
    // A start that was cancelled keeps running in the backend: wait until it has returned and
    // released the display before starting the next one.
    let _gate = gate.lock().await;
    // The capture of an owner this display was taken from stops before the next one starts.
    let retired = inner.state().retired.remove(&s.display_id);
    drop_off_lock(retired).await;
    if !reserved(&inner.state()) {
        return Err(refuse("subscription was cancelled before the video started"));
    }
    let backend = inner.cfg.backend.clone();
    let control = params.control.clone();
    let client_cursor = params.client_cursor;
    let initial_path = conn.stats().path;
    let bitrate = Bitrate::new(
        Instant::now(),
        initial_path.rtt,
        params.limits.map_or(0, |l| l.max_kbps),
        s.fec_percent.min(100),
    );
    control
        .bitrate_bps
        .store(bitrate.encoder_target(bitrate.video_fec(s.fec_percent.min(100), false)), Ordering::Relaxed);
    let started_at = now_us();
    let started = tokio::task::spawn_blocking(move || backend.start_video(&params))
        .await
        .unwrap_or_else(|e| Err(Error::Protocol(format!("video start failed: {e}"))));
    let stream = match started {
        Ok(stream) => stream,
        Err(error) => {
            let mut st = inner.state();
            if st.assignments.get(&s.display_id).is_some_and(|a| a.generation == generation) {
                st.assignments.remove(&s.display_id);
            }
            return Err(refuse(&error.to_string()));
        }
    };
    // Commit only if this connection and this reservation are still current.
    let unused = {
        let mut st = inner.state();
        if reserved(&st) {
            // End mirrors whose codec does not match the new owner's stream (their
            // `mirror_wants` entry stays so a later `Activate` still treats them as mirrors),
            // and mark surviving mirrors as waiting for a keyframe from the new encoder.
            let mut ended_mirrors = Vec::new();
            if let Some(mirrors) = st.mirrors.get_mut(&s.display_id) {
                mirrors.retain(|&mirror_fp, sink| {
                    if sink.codec == s.codec {
                        sink.needs_keyframe = true;
                        sink.refresh_requested = false;
                        true
                    } else {
                        ended_mirrors.push((mirror_fp, sink.codec));
                        false
                    }
                });
                if mirrors.is_empty() {
                    st.mirrors.remove(&s.display_id);
                }
            }
            for (mirror_fp, mirror_codec) in ended_mirrors {
                if let Some(mirror_sess) = st.sessions.get(&mirror_fp) {
                    let _ = mirror_sess.ctl.send(Message::Error(ErrorMsg {
                        code: ErrorCode::StreamEnded,
                        detail: format!(
                            "display {} started with {:?}, not {:?}",
                            s.display_id, s.codec, mirror_codec
                        ),
                    }));
                }
                inner.emit(HostEvent::StreamEnded { client: mirror_fp, display_id: s.display_id });
            }
            let has_mirrors = st.mirrors.get(&s.display_id).is_some_and(|m| !m.is_empty());
            let VideoStream { frames, keyframe_request, guard, cursor } = stream;
            let sess = st.sessions.get_mut(&fp).expect("current session");
            // The cursor goes to the client only when it asked for it.
            let cursor = cursor.filter(|_| client_cursor).map(|updates| {
                let resync = Arc::new(Notify::new());
                let task = tokio::spawn(cursor_loop(
                    s.display_id,
                    updates,
                    control.paused.clone(),
                    resync.clone(),
                    ctl.clone(),
                    sess.cursor_out.clone(),
                ));
                CursorTask { resync, abort: task.abort_handle() }
            });
            let mut keyframes = Keyframes {
                request: keyframe_request,
                wake: control.wake.clone(),
                resume_at: sess.resumed_at.filter(|at| *at >= started_at),
                ..Default::default()
            };
            // A stream starting during a switch may already hold frames from before it, or
            // mirrors may already be waiting on this display for a keyframe.
            if let Some(at) = keyframes.resume_at {
                keyframes.pending_since = Some(at);
                keyframes.request.store(true, Ordering::SeqCst);
                keyframes.wake.notify();
            } else if has_mirrors {
                keyframes.force();
            }
            let keyframes = Arc::new(Mutex::new(keyframes));
            let audio_send_errors = sess.audio_send_errors.clone();
            let datagram_send = sess.datagram_send.clone();
            queue_subscribed(inner, ctl, fp, s.display_id);
            let handle = tokio::spawn(video_loop(
                inner.clone(),
                conn.clone(),
                fp,
                generation,
                s.display_id,
                s.fec_percent.min(100),
                frames,
                control,
                keyframes.clone(),
                next,
                datagram_send,
                LinkStats::new(bitrate, initial_path, audio_send_errors),
            ));
            if let Some(sess) = st.sessions.get_mut(&fp) {
                sess.video.insert(
                    s.display_id,
                    VideoTask {
                        _media: MediaTask { abort: handle.abort_handle(), _guard: guard },
                        keyframes,
                        cursor,
                    },
                );
            }
            inner.refresh_watched(&mut st);
            None
        } else {
            Some(stream)
        }
    };
    if unused.is_some() {
        drop_off_lock(unused).await;
        return Err(refuse("subscription was cancelled while the video started"));
    }
    Ok(())
}

/// True if `conn` is the connection registered for `fp` (not one a newer connection replaced).
fn clipboard_batch_peer(inner: &Inner, fp: Fingerprint, conn: &quinn::Connection) -> bool {
    let state = inner.state();
    inner.cfg.clipboard
        && is_current(&state, fp, conn)
        && state.sessions[&fp].proto_minor >= CLIPBOARD_BATCH_MINOR
}

fn is_current(st: &State, fp: Fingerprint, conn: &quinn::Connection) -> bool {
    st.sessions.get(&fp).is_some_and(|s| s.conn.stable_id() == conn.stable_id())
}

struct AudioJob {
    /// The audio of the station that was active before; dropped off the lock by the job.
    previous: Option<MediaTask>,
    /// Set when this activation has to start the audio.
    reservation: Option<(u64, Arc<AtomicU32>)>,
}

/// Resumes video and makes `fp` the active client under the lock. `None` if the connection is stale;
/// the audio start and the stop of the previous audio are left to [`start_audio`].
///
/// Also reserves every display the session wants but does not own: one with no owner or an
/// unwatched owner is taken at once (the caller starts the returned jobs), so a switch does
/// not wait for the client to subscribe again. A display that cannot be had is refused again.
/// A session that asked for displays and ends up with none is not activated (`None`).
fn activate_session(
    inner: &Arc<Inner>,
    conn: &quinn::Connection,
    fp: Fingerprint,
    asks: &Asks,
    ctl: &mpsc::UnboundedSender<Message>,
) -> Option<(AudioJob, Vec<(Subscribe, VideoJob)>)> {
    let mut st = inner.state();
    if !is_current(&st, fp, conn) {
        return None;
    }
    // Take the wanted displays first. The session counts as watched while it asks, so it can
    // take a display from an unwatched owner.
    let session = st.sessions.get_mut(&fp).expect("current session");
    let was_watched = std::mem::replace(&mut session.watched, true);
    let mut wanted: Vec<Subscribe> = session.wants.values().cloned().collect();
    wanted.sort_by_key(|want| want.display_id);
    let holds = wanted.iter().any(|want| st.owns(fp, want.display_id));
    let mut videos = Vec::new();
    let mut refusals = Vec::new();
    let missing: Vec<&Subscribe> = wanted.iter().filter(|want| !st.owns(fp, want.display_id)).collect();
    for want in missing {
        match reserve_locked(inner, &mut st, fp, want, asks.of(want.display_id), conn, ctl) {
            Reserve::Refused(refused) => refusals.push(refused),
            Reserve::Answered => {}
            Reserve::Start(job) => videos.push((want.clone(), job)),
        }
    }
    for refused in refusals {
        let _ = ctl.send(Message::SubscribeResult(refused));
    }
    let mirroring = st.is_mirroring(fp);
    if (!wanted.is_empty() || mirroring) && !holds && videos.is_empty() {
        // Nothing it asked for is its to show (or it only mirrors, including after codec
        // eviction): the session does not become the active one, so the audio and clipboard
        // stay with the owner.
        st.sessions.get_mut(&fp).expect("current session").watched = was_watched;
        return None;
    }
    let session = st.sessions.get_mut(&fp).expect("current session");
    let resuming = session.video_paused.load(Ordering::SeqCst);
    if resuming {
        session.resumed_at = Some(now_us());
    }
    {
        let mut streams: Vec<_> =
            session.video.values().map(|video| video.keyframes.lock().expect("keyframe lock")).collect();
        for keyframes in &mut streams {
            if resuming {
                keyframes.resume_at = session.resumed_at;
                // What was lost before the pause says nothing about the link now.
                keyframes.unrepaired = 0;
            }
            keyframes.force();
        }
        // A backend can consume the request before it observes the pause flag.
        // Keep the send loops locked until they can queue that fresh keyframe.
        session.video_paused.store(false, Ordering::SeqCst);
        session.video_wake.notify();
        session.cursor_out.resume();
    }
    // The station may have dropped what it knew of the cursor while the session was unwatched
    // or paused. A fresh Subscribe already sent it everything: no second copy then.
    if !was_watched || resuming {
        for cursor in session.video.values().filter_map(|video| video.cursor.as_ref()) {
            cursor.resync.notify_one();
        }
    }

    inner.refresh_watched(&mut st);

    let mut previous = None;
    if let Some(prev) = st.active.replace(fp)
        && prev != fp
        && let Some(s) = st.sessions.get_mut(&prev)
    {
        s.audio_pending = None;
        previous = s.audio.take();
    }
    let generation = st.next_generation();
    let sess = st.sessions.get_mut(&fp)?;
    let reservation = (sess.audio.is_none() && sess.audio_pending.is_none()).then(|| {
        sess.audio_pending = Some(generation);
        (generation, sess.audio_next.clone())
    });
    Some((AudioJob { previous, reservation }, videos))
}

/// Stops the previous audio, starts this client's if needed, and reports `Activated` when
/// the client is still the active one afterwards.
async fn start_audio(inner: Arc<Inner>, conn: quinn::Connection, fp: Fingerprint, job: AudioJob) {
    let AudioJob { previous, reservation } = job;
    // One native audio start or stop at a time, in the order the tasks get here.
    let _gate = inner.audio_gate.lock().await;
    drop_off_lock(previous).await;
    let Some((generation, next)) = reservation else {
        let st = inner.state();
        if is_current(&st, fp, &conn) && st.active == Some(fp) {
            inner.emit(HostEvent::Activated { client: fp });
        }
        return;
    };
    if !audio_reserved(&inner.state(), fp, &conn, generation) {
        // Deactivated or replaced while waiting: nothing to start.
        return;
    }
    let backend = inner.cfg.backend.clone();
    let started = tokio::task::spawn_blocking(move || backend.start_audio())
        .await
        .unwrap_or_else(|e| Err(Error::Protocol(format!("audio start failed: {e}"))));
    let unused = {
        let mut st = inner.state();
        let current = audio_reserved(&st, fp, &conn, generation);
        let unused = match started {
            Ok(AudioStream { frames, guard }) if current => {
                if let Some(sess) = st.sessions.get_mut(&fp) {
                    let h = tokio::spawn(audio_loop(
                        inner.clone(),
                        fp,
                        generation,
                        conn.clone(),
                        frames,
                        next,
                        sess.audio_send_errors.clone(),
                        sess.datagram_send.clone(),
                    ));
                    sess.audio_pending = None;
                    sess.audio = Some(MediaTask { abort: h.abort_handle(), _guard: guard });
                    sess.audio_generation = Some(generation);
                }
                None
            }
            other => {
                if current && let Some(sess) = st.sessions.get_mut(&fp) {
                    sess.audio_pending = None;
                }
                match other {
                    Ok(stream) => Some(stream),
                    Err(e) => {
                        tracing::warn!("could not start host audio: {e}");
                        None
                    }
                }
            }
        };
        if current {
            inner.emit(HostEvent::Activated { client: fp });
        }
        unused
    };
    drop_off_lock(unused).await;
}

/// True while `fp` is still the active client on this connection and its audio start
/// `generation` has not been cancelled or replaced.
fn audio_reserved(st: &State, fp: Fingerprint, conn: &quinn::Connection, generation: u64) -> bool {
    is_current(st, fp, conn)
        && st.active == Some(fp)
        && st.sessions.get(&fp).is_some_and(|s| s.audio_pending == Some(generation))
}

/// Forwards one display's cursor from its backend to the client. Shapes go on the control
/// queue in order, states through `out` where only the newest is kept. Nothing is sent
/// more often than every [`CURSOR_MIN_INTERVAL`] and nothing while the session is paused;
/// the last shape and state are sent again when `resync` fires (the station activated this host).
async fn cursor_loop(
    display_id: u8,
    mut updates: mpsc::Receiver<CursorUpdate>,
    paused: Arc<AtomicBool>,
    resync: Arc<Notify>,
    ctl: mpsc::UnboundedSender<Message>,
    out: Arc<CursorOut>,
) {
    // The image the station should be drawing and the newest state.
    let mut shape: Option<CursorShape> = None;
    let mut state: Option<CursorState> = None;
    // Shapes not sent yet, oldest first: a state may name one that was replaced before the
    // next send. Only the newest state is ever kept.
    let mut unsent: Vec<CursorShape> = Vec::new();
    let mut state_unsent = false;
    let mut last_sent: Option<tokio::time::Instant> = None;
    loop {
        let due = (state_unsent || !unsent.is_empty())
            .then(|| last_sent.map_or_else(tokio::time::Instant::now, |at| at + CURSOR_MIN_INTERVAL));
        tokio::select! {
            update = updates.recv() => match update {
                None => break,
                Some(CursorUpdate::Shape { id, width, height, hot_x, hot_y, rgba }) => {
                    let new = CursorShape { id, width, height, hot_x, hot_y, rgba };
                    if let Err(e) = new.validate() {
                        tracing::warn!("dropping a cursor shape from the backend: {e}");
                    } else if shape.as_ref() != Some(&new) {
                        shape = Some(new.clone());
                        unsent.push(new);
                    }
                }
                Some(CursorUpdate::State { x, y, ref_width, ref_height, shape_id, visible }) => {
                    let new = CursorState { display_id, x, y, ref_width, ref_height, shape_id, visible };
                    if state != Some(new) {
                        state = Some(new);
                        state_unsent = true;
                    }
                }
            },
            () = resync.notified() => {
                unsent = shape.iter().cloned().collect();
                state_unsent = state.is_some();
            }
            () = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {
                if paused.load(Ordering::SeqCst) {
                    // Nobody is watching; `resync` brings the station up to date when they are.
                    unsent.clear();
                    state_unsent = false;
                    continue;
                }
                // Shapes and state go out under the pause lock: a pause that lands now wins.
                let shapes = std::mem::take(&mut unsent);
                if !out.send(&ctl, shapes, state.filter(|_| state_unsent)) {
                    state_unsent = false;
                    continue;
                }
                state_unsent = false;
                last_sent = Some(tokio::time::Instant::now());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn video_loop(
    inner: Arc<Inner>,
    conn: quinn::Connection,
    fp: Fingerprint,
    generation: u64,
    display_id: u8,
    fec_percent: u8,
    mut frames: mpsc::Receiver<EncodedFrame>,
    control: StreamControl,
    keyframes: Arc<Mutex<Keyframes>>,
    next: Arc<AtomicU32>,
    datagram_send: Arc<Mutex<()>>,
    mut stats: LinkStats,
) {
    let mut ticks =
        tokio::time::interval_at(tokio::time::Instant::now() + LINK_SAMPLE_INTERVAL, LINK_SAMPLE_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut idle_ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(2),
        Duration::from_secs(2),
    );
    idle_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut queue = SendQueue::default();
    let mut packetizer = Packetizer::new();
    let mut mirror_packetizer = Packetizer::new();
    loop {
        let idle_paused = stats.logged_paused && control.paused.load(Ordering::Relaxed);
        let frame = tokio::select! {
            biased;
            _ = ticks.tick(), if !idle_paused => {
                stats.sample(conn.stats().path, &control, &keyframes, fp, display_id, fec_percent);
                request_keyframe_if_mirror_needs(&inner, fp, generation, display_id, &control, &keyframes);
                continue;
            }
            _ = idle_ticks.tick(), if idle_paused => {
                stats.sample(conn.stats().path, &control, &keyframes, fp, display_id, fec_percent);
                request_keyframe_if_mirror_needs(&inner, fp, generation, display_id, &control, &keyframes);
                continue;
            }
            frame = frames.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        {
            let mut keyframes = keyframes.lock().expect("keyframe lock");
            if control.paused.load(Ordering::SeqCst) {
                continue;
            }
            if !keyframes.admits(&frame) {
                // A keyframe stamped before the resume (a backend that stamps at capture time
                // may have captured it before the switch) used up the request: ask again, or
                // the station that switched here would wait for a picture that never comes.
                if frame.keyframe {
                    keyframes.force();
                }
                continue;
            }
        }
        let meta = FrameMeta {
            kind: MediaKind::Video,
            stream: display_id,
            frame_index: next.fetch_add(1, Ordering::SeqCst),
            flags: if frame.keyframe { FLAG_KEYFRAME } else { 0 },
            pts_us: frame.pts_us,
        };
        let parity = stats.bitrate.video_fec(fec_percent, frame.keyframe);
        let mut batch = packetizer.packetize_batch(meta, &frame.data, parity, MIN_PARITY, MAX_DATAGRAM);
        // A keyframe the extra parity would make too big for even an empty queue goes with
        // the client's parity, as before.
        if parity > fec_percent
            && batch.as_ref().is_ok_and(|b| SendQueue::batch_cost(b) > SendQueue::MAX_FRAME)
        {
            batch = packetizer.packetize_batch(meta, &frame.data, fec_percent, MIN_PARITY, MAX_DATAGRAM);
        }
        let sent = {
            let mut keyframes = keyframes.lock().expect("keyframe lock");
            if control.paused.load(Ordering::SeqCst) {
                continue;
            }
            if !keyframes.admits(&frame) {
                if frame.keyframe {
                    keyframes.force();
                }
                continue;
            }
            let Ok(batch) = batch else {
                keyframes.skipped(&frame);
                continue;
            };
            // Frame-level admission: queue a frame only if all of it fits in the
            // datagram send queue. Otherwise skip it and make the next frame a
            // keyframe (the reference chain is broken anyway). This keeps quinn
            // from dropping the oldest queued datagrams, which would usually be
            // the tail of a large keyframe and stall recovery.
            let cost = SendQueue::batch_cost(&batch);
            let _room = datagram_send.lock().expect("datagram send lock");
            let budget = SendQueue::inter_budget(stats.bitrate.target());
            let admit = queue.admits(frame.keyframe, cost, conn.datagram_send_buffer_space(), budget);
            if admit != Admit::Yes {
                // A keyframe waiting for the queue to drain is asked for again, but it is not a
                // sign of congestion of its own (another display may hold the queue).
                stats.frames_skipped += u64::from(admit == Admit::Full);
                keyframes.skipped(&frame);
                false
            } else {
                queue.queued(frame.keyframe, cost);
                let count = batch.len();
                let dgram_len = batch.dgram_len;
                let slab = Bytes::from(batch.buf);
                stats.datagrams_sent += count as u64;
                for i in 0..count {
                    let start = i * dgram_len;
                    if conn.send_datagram(slab.slice(start..start + dgram_len)).is_err() {
                        return;
                    }
                }
                stats.frames_sent += 1;
                stats.keyframes_sent += u64::from(frame.keyframe);
                keyframes.sent(&frame, conn.rtt(), Instant::now());
                true
            }
        };
        // Outside the keyframe and send locks: the mirrors take the state lock, and a
        // mirror that needs a keyframe asks this stream's `Keyframes` for one.
        if sent {
            send_to_mirrors(&inner, fp, generation, display_id, &frame, &keyframes, &mut mirror_packetizer);
        }
    }
    // The backend ended the stream on its own (the system stopped the capture).
    stream_ended(&inner, fp, generation, display_id);
}

enum SendFrame {
    Sent,
    Skipped,
    Closed,
}

fn packetize_video(
    packetizer: &mut Packetizer,
    display_id: u8,
    fec_percent: u8,
    next: &AtomicU32,
    frame: &EncodedFrame,
) -> std::result::Result<PacketBatch, ec_proto::media::MediaError> {
    let meta = FrameMeta {
        kind: MediaKind::Video,
        stream: display_id,
        frame_index: next.fetch_add(1, Ordering::SeqCst),
        flags: if frame.keyframe { FLAG_KEYFRAME } else { 0 },
        pts_us: frame.pts_us,
    };
    // A mirror shares the owner's video loop. Don't stall it computing Reed-Solomon
    // parity for a batch that cannot fit even in an empty queue. The packetizer
    // rounds parity up and caps it at one shard per data shard. This lower bound
    // ignores headers and padding, so normal admission still checks the exact cost.
    let percent = 100 + usize::from(fec_percent.min(100));
    if frame.data.len() > SendQueue::MAX_FRAME * 100 / percent {
        return Err(ec_proto::media::MediaError::FrameTooLarge(frame.data.len()));
    }
    packetizer.packetize_batch(meta, &frame.data, fec_percent, MIN_PARITY, MAX_DATAGRAM)
}

/// Queues a mirror's frame on the mirror's own connection under the same rules as
/// `video_loop` (`SendQueue`, its own per mirror): all of it must fit and leave the audio
/// reserve, inter frames stay within their budget plus the draining keyframe's tail, and a
/// keyframe waits for the queue to drain (`datagram_send` is the mirror session's, shared
/// with its audio and displays).
fn send_packetized(
    conn: &quinn::Connection,
    datagram_send: &Mutex<()>,
    queue: &mut SendQueue,
    keyframe: bool,
    batch: PacketBatch,
) -> SendFrame {
    let cost = SendQueue::batch_cost(&batch);
    let _room = datagram_send.lock().expect("datagram send lock");
    // The mirror follows the owner's bitrate, not its own link's: the full inter frame budget
    // (the queue before #86) bounds how much stale picture a slower mirror can hold.
    if queue.admits_mirror(keyframe, cost, conn.datagram_send_buffer_space(), Instant::now()) != Admit::Yes {
        return SendFrame::Skipped;
    }
    queue.queued(keyframe, cost);
    let count = batch.len();
    let dgram_len = batch.dgram_len;
    let slab = Bytes::from(batch.buf);
    for i in 0..count {
        let start = i * dgram_len;
        if conn.send_datagram(slab.slice(start..start + dgram_len)).is_err() {
            return SendFrame::Closed;
        }
    }
    SendFrame::Sent
}

struct MirrorTarget {
    fp: Fingerprint,
    generation: u64,
    fec_percent: u8,
    next: Arc<AtomicU32>,
}

enum QueueMirror {
    Done { needs_keyframe: bool },
    OwnerChanged,
}

/// Re-checks owner generation and mirror subscription identity under the state lock right
/// before queueing packetized datagrams. Never holds the lock across an `.await`.
fn queue_mirror_frame(
    inner: &Inner,
    owner_fp: Fingerprint,
    owner_generation: u64,
    display_id: u8,
    target: &MirrorTarget,
    keyframe: bool,
    packetized: std::result::Result<PacketBatch, ec_proto::media::MediaError>,
) -> QueueMirror {
    let mut st = inner.state();
    if !st.is_owner(owner_fp, owner_generation, display_id) {
        return QueueMirror::OwnerChanged;
    }
    let Some(conn_id) = st.sessions.get(&target.fp).map(|s| s.conn.stable_id()) else {
        return QueueMirror::Done { needs_keyframe: false };
    };
    let Some(sink) = st
        .mirrors
        .get_mut(&display_id)
        .and_then(|m| m.get_mut(&target.fp))
        .filter(|m| m.generation == target.generation && m.conn.stable_id() == conn_id)
    else {
        return QueueMirror::Done { needs_keyframe: false };
    };
    if !keyframe && sink.needs_keyframe {
        return QueueMirror::Done { needs_keyframe: true };
    }
    match packetized {
        Ok(batch) => {
            match send_packetized(&sink.conn, &sink.datagram_send, &mut sink.queue, keyframe, batch) {
                SendFrame::Sent => {
                    if keyframe {
                        sink.needs_keyframe = false;
                        sink.refresh_requested = false;
                    }
                    QueueMirror::Done { needs_keyframe: false }
                }
                SendFrame::Skipped => {
                    sink.needs_keyframe = true;
                    QueueMirror::Done { needs_keyframe: true }
                }
                SendFrame::Closed => QueueMirror::Done { needs_keyframe: false },
            }
        }
        Err(_) => {
            sink.needs_keyframe = true;
            QueueMirror::Done { needs_keyframe: true }
        }
    }
}

fn send_to_mirrors(
    inner: &Inner,
    owner_fp: Fingerprint,
    owner_generation: u64,
    display_id: u8,
    frame: &EncodedFrame,
    keyframes: &Mutex<Keyframes>,
    packetizer: &mut Packetizer,
) {
    let mut any_needs_keyframe = false;
    let targets: Vec<MirrorTarget> = {
        let st = inner.state();
        if !st.is_owner(owner_fp, owner_generation, display_id) {
            return;
        }
        let Some(mirrors) = st.mirrors.get(&display_id) else {
            return;
        };
        let mut out = Vec::with_capacity(mirrors.len());
        for (&mirror_fp, sink) in mirrors {
            if !frame.keyframe && sink.needs_keyframe {
                any_needs_keyframe = true;
                continue;
            }
            out.push(MirrorTarget {
                fp: mirror_fp,
                generation: sink.generation,
                fec_percent: sink.fec_percent,
                next: sink.next.clone(),
            });
        }
        out
    };
    for target in targets {
        let packetized = packetize_video(packetizer, display_id, target.fec_percent, &target.next, frame);
        match queue_mirror_frame(
            inner,
            owner_fp,
            owner_generation,
            display_id,
            &target,
            frame.keyframe,
            packetized,
        ) {
            QueueMirror::OwnerChanged => return,
            QueueMirror::Done { needs_keyframe } => any_needs_keyframe |= needs_keyframe,
        }
    }
    if any_needs_keyframe {
        keyframes.lock().expect("keyframe lock").request_for_mirror(Instant::now());
    }
}

fn request_keyframe_if_mirror_needs(
    inner: &Inner,
    owner_fp: Fingerprint,
    owner_generation: u64,
    display_id: u8,
    control: &StreamControl,
    keyframes: &Mutex<Keyframes>,
) {
    if control.paused.load(Ordering::SeqCst) {
        return;
    }
    let needs = {
        let st = inner.state();
        st.is_owner(owner_fp, owner_generation, display_id)
            && st
                .mirrors
                .get(&display_id)
                .is_some_and(|m| m.values().any(|s| s.needs_keyframe || s.refresh_requested))
    };
    if needs {
        keyframes.lock().expect("keyframe lock").request_for_mirror(Instant::now());
    }
}

/// Bytes of inter frames that may wait in the datagram send queue: 1 MiB, what the whole
/// queue held before it was sized for big keyframes. More would only show a stale picture
/// later. Below the backend default rate, the budget is `INTER_FRAME_QUEUE_TIME` of the
/// target instead (1 MiB is seconds at a few Mbit/s), but at least `MIN_INTER_FRAME_QUEUE`.
const INTER_FRAME_QUEUE: usize = 1 << 20;
const INTER_FRAME_QUEUE_TIME: Duration = Duration::from_millis(100);
const MIN_INTER_FRAME_QUEUE: usize = 24 << 10;
/// A small link can reuse at most one initial QUIC window of a draining
/// keyframe. This does not raise the queue's keyframe + inter-frame bound.
const RECOVERY_WINDOW: usize = crate::congestion::INITIAL_WINDOW_BYTES as usize;
/// Room a frame leaves free in the datagram send queue, so audio still fits behind a
/// keyframe.
const AUDIO_QUEUE_RESERVE: usize = 16 << 10;

/// What quinn charges for each queued datagram on top of its payload: one `Datagram`, which
/// holds one `Bytes` (quinn-proto 0.11, `connection/datagrams.rs`). quinn takes a datagram
/// when payload plus this fits what is left of `datagram_send_buffer_size`, and otherwise
/// makes room by dropping the oldest queued datagrams without an error.
const DATAGRAM_COST: usize = std::mem::size_of::<Bytes>();

/// Which video frames the datagram send queue takes. All of it is in quinn's units: the
/// room is `datagram_send_buffer_space()` plus the one `DATAGRAM_COST` quinn keeps aside,
/// what is queued is the buffer size minus the room, and a frame costs its payload plus
/// `DATAGRAM_COST` per datagram. A frame goes in only when all of it fits the room, so
/// quinn never drops queued datagrams for it.
/// - A keyframe goes in when it fits, leaving `AUDIO_QUEUE_RESERVE`, and what is queued is
///   within the inter frame budget, whatever the keyframe's own size. The queue
///   (`transport::HOST_DATAGRAM_SEND_BUFFER`) holds a keyframe of a few MB whole, so a big
///   one is not skipped over and over; a skipped keyframe is asked for again.
/// - An inter frame goes in while everything queued, with it, stays within the inter frame
///   budget (`inter_budget`) plus the space reserved for the last keyframe. On a low-rate
///   link, inter frames can reuse part of its space while the burst drains. Skipping
///   them would force yet another keyframe. If the link keeps falling behind, inter
///   frames are skipped and the rate drops.
#[derive(Default)]
struct SendQueue {
    /// At most this much of the last keyframe is still queued.
    keyframe_left: usize,
    /// Part of the last keyframe's space that inter frames may temporarily reuse.
    recovery: usize,
    /// What this stream queued after the last keyframe. The queue is first in, first out:
    /// while any of the keyframe is still queued, all of this is too.
    behind_keyframe: usize,
    /// Keyframes refused in a row because the queue was not down to the budget.
    keyframes_waited: u32,
    /// When a mirror first had room but another display was using its budget.
    mirror_wait_since: Option<Instant>,
    /// What this stream's last keyframe cost.
    last_keyframe: usize,
}

/// What `SendQueue::admits` decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admit {
    Yes,
    /// No room, or inter frames over their budget: the link falls behind.
    Full,
    /// A keyframe waiting for the queue to drain.
    Wait,
}

/// After this many keyframes refused in a row (about a second at 60 fps), one goes in
/// whenever it fits: another display keeping the queue above this one's budget must not
/// keep it out for good. A big last keyframe of this stream makes the wait longer: twice
/// the time it takes to leave at the target rate, so one never goes in behind its own.
const KEYFRAME_MAX_WAITS: u32 = 60;

impl SendQueue {
    /// The largest frame cost that ever fits: the whole queue less the audio reserve.
    const MAX_FRAME: usize = transport::HOST_DATAGRAM_SEND_BUFFER - AUDIO_QUEUE_RESERVE;

    /// What queuing this contiguous packet batch takes from quinn's send buffer.
    fn batch_cost(batch: &PacketBatch) -> usize {
        batch.total_bytes() + batch.len() * DATAGRAM_COST
    }

    /// What queuing these datagrams takes from quinn's send buffer.
    #[cfg(test)]
    fn cost(datagrams: &[Vec<u8>]) -> usize {
        datagrams.iter().map(|d| d.len() + DATAGRAM_COST).sum()
    }

    /// Room left in quinn's send buffer, from `datagram_send_buffer_space()`.
    fn room(space: usize) -> usize {
        space.saturating_add(DATAGRAM_COST).min(transport::HOST_DATAGRAM_SEND_BUFFER)
    }

    /// Whether one datagram of `len` bytes fits without quinn dropping a queued one.
    fn fits(len: usize, space: usize) -> bool {
        len <= space
    }

    /// The inter frame budget for a wire target of `target_bps` (0 = backend default).
    fn inter_budget(target_bps: u32) -> usize {
        if target_bps == 0 {
            return INTER_FRAME_QUEUE;
        }
        let bytes = u128::from(target_bps) / 8 * INTER_FRAME_QUEUE_TIME.as_millis() / 1000;
        (bytes as usize).clamp(MIN_INTER_FRAME_QUEUE, INTER_FRAME_QUEUE)
    }

    /// `space`: `datagram_send_buffer_space()` now. `inter_budget`: see `inter_budget`.
    fn admits(&mut self, keyframe: bool, cost: usize, space: usize, inter_budget: usize) -> Admit {
        let room = Self::room(space);
        let queued = transport::HOST_DATAGRAM_SEND_BUFFER - room;
        self.keyframe_left = self.keyframe_left.min(queued.saturating_sub(self.behind_keyframe));
        // Let at least a budget of inter frames through before retiring this
        // allowance. A keyframe can leave QUIC before the first ACK comes back.
        if queued <= inter_budget / 2 && self.behind_keyframe >= inter_budget {
            self.recovery = 0;
        }
        let reserve = if inter_budget <= RECOVERY_WINDOW {
            self.keyframe_left.max(self.recovery)
        } else {
            self.keyframe_left
        };
        if cost > room.saturating_sub(AUDIO_QUEUE_RESERVE) {
            return Admit::Full;
        }
        if keyframe {
            // A keyframe waits until the queue is down to the inter frame budget: one behind
            // another still queued would only show the same picture later, and on a slow link
            // keyframes forced by skipped frames would fill the whole queue.
            // `inter_budget` is 100 ms of the target: twice the last keyframe's time to leave,
            // at 60 offers a second, is 12 offers per budget's worth of it.
            let last = (self.last_keyframe.saturating_mul(12) / inter_budget.max(1)) as u32;
            if queued <= inter_budget || self.keyframes_waited >= KEYFRAME_MAX_WAITS.max(last) {
                self.keyframes_waited = 0;
                Admit::Yes
            } else {
                self.keyframes_waited += 1;
                Admit::Wait
            }
        } else if queued + cost <= reserve + inter_budget || queued <= self.keyframe_left {
            // The budget bounds what piles up; an inter frame bigger than it (a scroll, a
            // scene change) still goes in behind nothing but the keyframe's tail.
            Admit::Yes
        } else {
            Admit::Full
        }
    }

    /// Mirror retries can be hundreds of milliseconds apart. Counting 60
    /// offers alone could starve a mirror for tens of seconds. Never bypass
    /// the hard space check or stack another keyframe behind our own.
    fn admits_mirror(&mut self, keyframe: bool, cost: usize, space: usize, now: Instant) -> Admit {
        let admission = self.admits(keyframe, cost, space, INTER_FRAME_QUEUE);
        if admission != Admit::Wait {
            return admission;
        }
        let since = *self.mirror_wait_since.get_or_insert(now);
        if self.keyframe_left == 0 && now.saturating_duration_since(since) >= Duration::from_secs(1) {
            return Admit::Yes;
        }
        Admit::Wait
    }

    fn queued(&mut self, keyframe: bool, cost: usize) {
        if keyframe {
            self.mirror_wait_since = None;
            self.keyframes_waited = 0;
            self.keyframe_left = cost;
            self.behind_keyframe = 0;
            self.last_keyframe = cost;
            self.recovery = cost.min(RECOVERY_WINDOW);
        } else {
            self.behind_keyframe = self.behind_keyframe.saturating_add(cost);
        }
    }
}

#[cfg(test)]
mod send_queue_tests {
    use std::collections::VecDeque;

    use super::*;

    const FULL: usize = transport::HOST_DATAGRAM_SEND_BUFFER;

    #[test]
    fn impossible_mirror_parity_skips_encoding_but_consumes_the_frame_index() {
        let next = AtomicU32::new(0);
        let mut packetizer = Packetizer::new();
        let size = SendQueue::MAX_FRAME / 2 + 1;
        let frame = EncodedFrame { data: Bytes::from(vec![0; size]), keyframe: true, pts_us: 1 };
        assert!(matches!(
            packetize_video(&mut packetizer, 0, 100, &next, &frame),
            Err(ec_proto::media::MediaError::FrameTooLarge(n)) if n == size
        ));
        assert_eq!(next.load(Ordering::SeqCst), 1);
        let batch = packetize_video(&mut packetizer, 0, 0, &next, &frame).unwrap();
        assert!(SendQueue::batch_cost(&batch) <= SendQueue::MAX_FRAME);
        assert_eq!(next.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_mirror_waits_for_its_own_keyframe_but_other_displays_cannot_starve_it() {
        let mut queue = SendQueue::default();
        let start = Instant::now();
        let space = FULL - 3 * INTER_FRAME_QUEUE / 2;
        let offer = |q: &mut SendQueue, ms, room| {
            q.admits_mirror(true, 64 << 10, room, start + Duration::from_millis(ms))
        };
        assert_eq!(offer(&mut queue, 0, space), Admit::Wait);
        assert_eq!(offer(&mut queue, 750, space), Admit::Wait);
        assert_eq!(offer(&mut queue, 1250, 0), Admit::Full);
        assert_eq!(offer(&mut queue, 1500, space), Admit::Yes);
        queue.queued(true, 64 << 10);
        assert_eq!(queue.mirror_wait_since, None);
        assert_eq!(queue.keyframes_waited, 0);
        assert_eq!(offer(&mut queue, 2250, space), Admit::Wait);
        assert_eq!(offer(&mut queue, 3750, space), Admit::Wait);
    }

    /// quinn's datagram send queue (quinn-proto 0.11): every queued datagram costs its
    /// payload plus a `Datagram`, a new datagram drops the oldest ones until it fits, and the
    /// room reported leaves one more `Datagram` aside.
    struct QuinnQueue {
        /// (payload, keyframe) of every queued datagram, oldest first.
        queue: VecDeque<(usize, bool)>,
        used: usize,
        evicted: usize,
    }

    impl QuinnQueue {
        fn new() -> Self {
            Self { queue: VecDeque::new(), used: 0, evicted: 0 }
        }

        fn space(&self) -> usize {
            FULL.saturating_sub(self.used).saturating_sub(DATAGRAM_COST)
        }

        fn push(&mut self, len: usize, keyframe: bool) {
            while self.used + len + DATAGRAM_COST > FULL {
                let Some((old, _)) = self.queue.pop_front() else { break };
                self.used -= old + DATAGRAM_COST;
                self.evicted += 1;
            }
            self.queue.push_back((len, keyframe));
            self.used += len + DATAGRAM_COST;
        }

        /// The link sends `bytes` of payload (whole datagrams, oldest first).
        fn drain(&mut self, mut bytes: usize) {
            while let Some(&(len, _)) = self.queue.front()
                && len <= bytes
            {
                self.queue.pop_front();
                self.used -= len + DATAGRAM_COST;
                bytes -= len;
            }
        }

        fn payload(&self) -> usize {
            self.queue.iter().map(|(len, _)| len).sum()
        }

        fn inter_payload(&self) -> usize {
            self.queue.iter().filter(|(_, keyframe)| !keyframe).map(|(len, _)| len).sum()
        }
    }

    fn frame(datagrams: usize) -> Vec<Vec<u8>> {
        vec![vec![0; 1100]; datagrams]
    }

    /// Offers a frame the way `video_loop` does; true when it was queued.
    fn offer(queue: &mut SendQueue, quinn: &mut QuinnQueue, keyframe: bool, datagrams: &[Vec<u8>]) -> bool {
        let cost = SendQueue::cost(datagrams);
        if queue.admits(keyframe, cost, quinn.space(), INTER_FRAME_QUEUE) != Admit::Yes {
            return false;
        }
        queue.queued(keyframe, cost);
        for d in datagrams {
            quinn.push(d.len(), keyframe);
        }
        true
    }

    #[test]
    fn a_frame_that_would_push_out_queued_datagrams_is_refused() {
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        assert!(offer(&mut queue, &mut quinn, true, &frame(1500)));
        // A frame whose payload alone fits the room left, but not with quinn's per-datagram cost.
        let n = quinn.space() / 1100;
        assert!(n * (1100 + DATAGRAM_COST) > quinn.space() + DATAGRAM_COST);
        offer(&mut queue, &mut quinn, true, &frame(n));
        assert_eq!(quinn.evicted, 0, "queued datagrams were dropped by quinn");
        // The largest keyframe that fits the room less the audio reserve goes in, and
        // nothing is dropped; one datagram more does not.
        let mut quinn = QuinnQueue::new();
        let mut queue = SendQueue::default();
        let n = (quinn.space() + DATAGRAM_COST - AUDIO_QUEUE_RESERVE) / (1100 + DATAGRAM_COST);
        assert!(!offer(&mut SendQueue::default(), &mut QuinnQueue::new(), true, &frame(n + 1)));
        assert!(offer(&mut queue, &mut quinn, true, &frame(n)));
        assert_eq!(quinn.evicted, 0);
    }

    #[test]
    fn inter_frames_stay_within_their_budget_behind_a_new_big_keyframe() {
        // A 640-shard keyframe and ten 90-shard inter frames; the keyframe leaves; a
        // 2500-shard keyframe; one more inter frame of 94 shards.
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        assert!(offer(&mut queue, &mut quinn, true, &frame(640)));
        for _ in 0..10 {
            assert!(offer(&mut queue, &mut quinn, false, &frame(90)));
        }
        quinn.drain(640 * 1100);
        assert!(offer(&mut queue, &mut quinn, true, &frame(2500)));
        offer(&mut queue, &mut quinn, false, &frame(94));
        assert!(
            quinn.inter_payload() <= INTER_FRAME_QUEUE,
            "{} bytes of inter frames queued",
            quinn.inter_payload()
        );
        assert_eq!(quinn.evicted, 0);
    }

    #[test]
    fn a_big_keyframe_fits_and_the_inter_frames_behind_it_keep_a_small_budget() {
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        // 1.3 MB of payload is about 1450 datagrams with 20% parity.
        assert!(offer(&mut queue, &mut quinn, true, &frame(1450)));
        let mut admitted = 0;
        while offer(&mut queue, &mut quinn, false, &frame(90)) {
            admitted += 1;
        }
        assert!(admitted >= 9, "only {admitted} inter frames behind the keyframe");
        assert!(quinn.inter_payload() <= INTER_FRAME_QUEUE);
        // Once the keyframe has left, inter frames alone stay within the budget.
        quinn.drain(1450 * 1100);
        while offer(&mut queue, &mut quinn, false, &frame(90)) {}
        assert!(quinn.inter_payload() <= INTER_FRAME_QUEUE);
    }

    #[test]
    fn a_keyframe_waits_until_the_queue_is_down_to_the_budget() {
        let mut quinn = QuinnQueue::new();
        let (mut first, mut second) = (SendQueue::default(), SendQueue::default());
        // One display queues a big keyframe and its inter frames.
        assert!(offer(&mut first, &mut quinn, true, &frame(1500)));
        while offer(&mut first, &mut quinn, false, &frame(90)) {}
        // Neither display stacks another keyframe behind it.
        assert!(!offer(&mut first, &mut quinn, true, &frame(640)));
        assert!(!offer(&mut second, &mut quinn, true, &frame(640)));
        // But a display kept out that long gets its keyframe in when it fits.
        let mut starved = SendQueue::default();
        let cost = SendQueue::cost(&frame(64));
        let waits = (0..=KEYFRAME_MAX_WAITS)
            .take_while(|_| starved.admits(true, cost, quinn.space(), MIN_INTER_FRAME_QUEUE) == Admit::Wait)
            .count();
        assert_eq!(waits as u32, KEYFRAME_MAX_WAITS);
        // Once the first keyframe has left, the other display's keyframe goes in, whatever
        // inter frames are still queued within their budget.
        quinn.drain(1500 * 1100);
        assert!(offer(&mut second, &mut quinn, true, &frame(640)));
        assert_eq!(quinn.evicted, 0);
    }

    #[test]
    fn a_slow_link_reuses_only_vacated_keyframe_space_until_the_burst_drains() {
        let budget = MIN_INTER_FRAME_QUEUE;
        let room = |used| FULL - DATAGRAM_COST - used;
        let mut queue = SendQueue::default();
        let key = RECOVERY_WINDOW * 2;
        queue.queued(true, key);
        assert_eq!(queue.admits(false, budget, room(key), budget), Admit::Yes);
        queue.queued(false, budget);
        // No extra space while the entire keyframe is still waiting.
        assert_eq!(queue.admits(false, 1, room(key + budget), budget), Admit::Full);
        // It has just left QUIC. The next frame can fit without an immediate second keyframe.
        assert_eq!(queue.admits(false, budget, room(budget), budget), Admit::Yes);
        queue.queued(false, budget);
        assert_eq!(queue.admits(true, key, room(2 * budget), budget), Admit::Wait);
        assert_eq!(queue.admits(false, RECOVERY_WINDOW, room(2 * budget), budget), Admit::Full);
        // Back to the normal bounded queue after the burst.
        assert_eq!(queue.admits(false, budget / 2, room(budget / 2), budget), Admit::Yes);
        queue.queued(false, budget / 2);
        assert_eq!(queue.admits(false, 1, room(budget), budget), Admit::Full);
    }

    #[test]
    fn skipped_frames_on_a_slow_link_do_not_fill_the_queue_with_keyframes() {
        // 4 Mbit/s: frames of 30 KB, a keyframe of 150 KB, and a link that drains 8 KB per
        // frame. Every frame is offered as a keyframe once one was skipped (the backend is
        // asked for one).
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        let budget = SendQueue::inter_budget(4_000_000);
        let mut want_key = true;
        let mut most = 0;
        for _ in 0..600 {
            let datagrams = frame(if want_key { 137 } else { 27 });
            let cost = SendQueue::cost(&datagrams);
            if queue.admits(want_key, cost, quinn.space(), budget) == Admit::Yes {
                queue.queued(want_key, cost);
                for d in datagrams {
                    quinn.push(d.len(), want_key);
                }
                want_key = false;
            } else {
                want_key = true;
            }
            most = most.max(quinn.payload());
            quinn.drain(8_000);
        }
        assert!(most <= budget + 137 * 1100 + 27 * 1100, "{most} bytes queued");
        assert_eq!(quinn.evicted, 0);
    }

    #[test]
    fn audio_never_pushes_out_queued_video_and_still_fits_behind_a_keyframe() {
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        let n = (quinn.space() + DATAGRAM_COST - AUDIO_QUEUE_RESERVE) / (1100 + DATAGRAM_COST);
        assert!(offer(&mut queue, &mut quinn, true, &frame(n)));
        // Audio datagrams as `audio_loop_inner` sends them (with their parity): only when
        // they fit, and the reserve leaves room for them.
        for _ in 0..20 {
            assert!(SendQueue::fits(300, quinn.space()));
            quinn.push(300, false);
        }
        assert_eq!(quinn.evicted, 0, "audio pushed out video");
    }

    #[test]
    fn a_big_keyframe_is_not_stacked_behind_its_own_after_the_wait() {
        // A 1.7 MB keyframe at 4 Mbit/s leaves in about 3.4 s; the link drains 8 KB per offer.
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        let budget = SendQueue::inter_budget(4_000_000);
        assert!(offer(&mut queue, &mut quinn, true, &frame(1500)));
        for _ in 0..KEYFRAME_MAX_WAITS * 2 {
            assert_eq!(queue.admits(true, SendQueue::cost(&frame(1500)), quinn.space(), budget), Admit::Wait);
            quinn.drain(8_000);
        }
    }

    #[test]
    fn an_inter_frame_over_the_budget_goes_in_behind_an_empty_queue() {
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        let budget = SendQueue::inter_budget(4_000_000);
        // A 4 Mbit/s P frame of a scroll: 50 datagrams, more than the 50 KB budget.
        let big = SendQueue::cost(&frame(50));
        assert!(big > budget);
        assert_eq!(queue.admits(false, big, quinn.space(), budget), Admit::Yes);
        queue.queued(false, big);
        for d in frame(50) {
            quinn.push(d.len(), false);
        }
        // Another one does not stack behind it.
        assert_eq!(queue.admits(false, big, quinn.space(), budget), Admit::Full);
    }

    #[test]
    fn a_mirror_takes_inter_frames_behind_a_big_keyframe_but_not_a_pile_of_them() {
        // The mirror's budget is the whole inter frame queue (it follows the owner's rate).
        let mut queue = SendQueue::default();
        let mut quinn = QuinnQueue::new();
        let offer = |queue: &mut SendQueue, quinn: &mut QuinnQueue, keyframe: bool, datagrams: &[Vec<u8>]| {
            let cost = SendQueue::cost(datagrams);
            if queue.admits(keyframe, cost, quinn.space(), INTER_FRAME_QUEUE) != Admit::Yes {
                return false;
            }
            queue.queued(keyframe, cost);
            for d in datagrams {
                quinn.push(d.len(), keyframe);
            }
            true
        };
        // A 1.5 MB keyframe, nothing drained yet: the next 20 KB inter frame still goes in.
        assert!(offer(&mut queue, &mut quinn, true, &frame(1400)));
        assert!(offer(&mut queue, &mut quinn, false, &frame(18)));
        // Inter frames behind it stop at the budget; nothing queued is pushed out.
        while offer(&mut queue, &mut quinn, false, &frame(18)) {}
        assert!(
            quinn.inter_payload() <= INTER_FRAME_QUEUE,
            "{} bytes of inter frames",
            quinn.inter_payload()
        );
        assert_eq!(quinn.evicted, 0);
    }

    #[test]
    fn the_inter_frame_budget_is_a_tenth_of_a_second_of_the_target() {
        assert_eq!(SendQueue::inter_budget(0), INTER_FRAME_QUEUE);
        assert_eq!(SendQueue::inter_budget(100_000_000), INTER_FRAME_QUEUE);
        assert_eq!(SendQueue::inter_budget(8_000_000), 100_000);
        assert_eq!(SendQueue::inter_budget(500_000), MIN_INTER_FRAME_QUEUE);
        // At 4 Mbit/s an inter frame of 30 KB waits behind at most 50 KB more.
        let (mut queue, mut quinn) = (SendQueue::default(), QuinnQueue::new());
        let budget = SendQueue::inter_budget(4_000_000);
        let mut admitted = 0;
        while queue.admits(false, SendQueue::cost(&frame(27)), quinn.space(), budget) == Admit::Yes {
            queue.queued(false, SendQueue::cost(&frame(27)));
            for d in frame(27) {
                quinn.push(d.len(), false);
            }
            admitted += 1;
        }
        assert_eq!(admitted, 1);
        assert!(quinn.inter_payload() <= budget);
    }
}

struct LinkStats {
    bitrate: Bitrate,
    previous_path: quinn::PathStats,
    audio_send_errors: Arc<AtomicU64>,
    last_log: Instant,
    previous_skipped: u64,
    /// Video datagrams queued, and that count at the last sample.
    datagrams_sent: u64,
    previous_datagrams: u64,
    frames_sent: u64,
    frames_skipped: u64,
    keyframes_sent: u64,
    /// True once we have logged the transition into `paused = true`; suppresses idle log spam.
    logged_paused: bool,
}

impl LinkStats {
    fn new(bitrate: Bitrate, previous_path: quinn::PathStats, audio_send_errors: Arc<AtomicU64>) -> Self {
        Self {
            bitrate,
            previous_path,
            audio_send_errors,
            last_log: Instant::now(),
            previous_skipped: 0,
            datagrams_sent: 0,
            previous_datagrams: 0,
            frames_sent: 0,
            frames_skipped: 0,
            keyframes_sent: 0,
            logged_paused: false,
        }
    }

    fn sample(
        &mut self,
        path: quinn::PathStats,
        control: &StreamControl,
        keyframes: &Mutex<Keyframes>,
        client: Fingerprint,
        display_id: u8,
        fec_percent: u8,
    ) {
        let now = Instant::now();
        let paused = control.paused.load(Ordering::SeqCst);
        // Requests while paused are dropped: nothing was being sent.
        let unrepaired = std::mem::take(&mut keyframes.lock().expect("keyframe lock").unrepaired);
        self.bitrate.sample(LinkSample {
            now,
            paused,
            rtt: path.rtt,
            skipped: self.frames_skipped - self.previous_skipped,
            unrepaired,
            lost: path.lost_packets.saturating_sub(self.previous_path.lost_packets),
            sent: path.sent_packets.saturating_sub(self.previous_path.sent_packets),
            video_sent: self.datagrams_sent - self.previous_datagrams,
        });
        let parity = self.bitrate.video_fec(fec_percent, false);
        let encoder_bps = self.bitrate.encoder_target(parity);
        control.bitrate_bps.store(encoder_bps, Ordering::Relaxed);
        self.previous_path = path;
        self.previous_skipped = self.frames_skipped;
        self.previous_datagrams = self.datagrams_sent;
        if !paused {
            self.logged_paused = false;
        }
        let log_now =
            if paused { !self.logged_paused } else { now.duration_since(self.last_log) >= LINK_LOG_INTERVAL };
        if log_now {
            let ignored = keyframes.lock().expect("keyframe lock").ignored;
            let applied_bps = control.applied_bitrate_bps.load(Ordering::Relaxed);
            let logged_target_bps = match self.bitrate.target() {
                0 => applied_bps,
                target => target,
            };
            let logged_encoder_bps = match encoder_bps {
                0 => applied_bps,
                bps => bps,
            };
            tracing::info!(
                client = %ec_proto::fingerprint_hex(&client), display_id,
                rtt_ms = path.rtt.as_secs_f64() * 1000.0,
                lost_packets = path.lost_packets, congestion_events = path.congestion_events,
                frames_sent = self.frames_sent, frames_skipped = self.frames_skipped,
                keyframes_sent = self.keyframes_sent, keyframe_requests_ignored = ignored,
                target_bitrate_bps = logged_target_bps, encoder_bitrate_bps = logged_encoder_bps,
                fec_percent = parity,
                audio_datagram_send_errors = self.audio_send_errors.load(Ordering::Relaxed),
                paused, "video link stats",
            );
            self.last_log = now;
            self.logged_paused = paused;
        }
    }
}

/// A display's stream ended by itself: drop the assignment, lift what the client holds
/// there and tell it. The client subscribes again with its own backoff.
fn stream_ended(inner: &Inner, fp: Fingerprint, generation: u64, display_id: u8) {
    let task = {
        let mut st = inner.state();
        if !st.assignments.get(&display_id).is_some_and(|a| a.owner == fp && a.generation == generation) {
            return;
        }
        release_display(&mut st, inner.cfg.input.as_deref(), fp, display_id);
        st.assignments.remove(&display_id);
        let Some(sess) = st.sessions.get_mut(&fp) else { return };
        let _ = sess.ctl.send(Message::Error(ErrorMsg {
            code: ErrorCode::StreamEnded,
            detail: format!("display {display_id} stopped streaming (capture ended); subscribe again"),
        }));
        let mut task = sess.video.remove(&display_id);
        // Stop the forwarder, then drop what it left waiting: nothing for this display follows
        // the StreamEnded error.
        if let Some(task) = task.as_mut() {
            drop(task.cursor.take());
        }
        sess.cursor_out.remove(display_id);
        inner.refresh_watched(&mut st);
        task
    };
    inner.emit(HostEvent::StreamEnded { client: fp, display_id });
    // Dropping the task aborts this very loop, so nothing awaits after this: stop the
    // rest on a blocking thread and let it finish by itself.
    drop(tokio::task::spawn_blocking(move || drop(task)));
}

#[allow(clippy::too_many_arguments)]
async fn audio_loop(
    inner: Arc<Inner>,
    fp: Fingerprint,
    generation: u64,
    conn: quinn::Connection,
    mut frames: mpsc::Receiver<EncodedFrame>,
    next: Arc<AtomicU32>,
    send_errors: Arc<AtomicU64>,
    datagram_send: Arc<Mutex<()>>,
) {
    audio_loop_inner(&conn, &mut frames, &next, &send_errors, &datagram_send).await;
    // The loop ended by itself (a send error, or the backend stopped producing): stop the
    // backend's audio too. On the Mac the tap mutes the speakers while it is read, so a
    // stream nobody receives must not keep running.
    audio_ended(&inner, fp, &conn, generation);
}

/// Drops this session's audio if it is still the stream that `generation` started.
fn audio_ended(inner: &Inner, fp: Fingerprint, conn: &quinn::Connection, generation: u64) {
    let task = {
        let mut st = inner.state();
        if !is_current(&st, fp, conn) {
            return;
        }
        let Some(sess) = st.sessions.get_mut(&fp) else { return };
        if sess.audio_generation != Some(generation) {
            return;
        }
        sess.audio_generation = None;
        sess.audio.take()
    };
    if task.is_some() {
        tracing::warn!("host audio stream ended; stopped the capture");
    }
    // Dropping the task aborts this very loop: stop the rest on a blocking thread.
    drop(tokio::task::spawn_blocking(move || drop(task)));
}

async fn audio_loop_inner(
    conn: &quinn::Connection,
    frames: &mut mpsc::Receiver<EncodedFrame>,
    next: &Arc<AtomicU32>,
    send_errors: &Arc<AtomicU64>,
    datagram_send: &Mutex<()>,
) {
    let mut packetizer = Packetizer::new();
    while let Some(frame) = frames.recv().await {
        let index = next.fetch_add(1, Ordering::SeqCst);
        let meta = FrameMeta {
            kind: MediaKind::Audio,
            stream: AUDIO_STREAM,
            frame_index: index,
            flags: FLAG_KEYFRAME,
            pts_us: frame.pts_us,
        };
        let Ok(batch) = packetizer.packetize_batch(meta, &frame.data, 0, 0, MAX_DATAGRAM) else {
            continue;
        };
        let count = batch.len();
        let dgram_len = batch.dgram_len;
        let slab = Bytes::from(batch.buf);
        let _room = datagram_send.lock().expect("datagram send lock");
        for i in 0..count {
            // No room: this packet is dropped (the decoder conceals it), never queued video.
            if !SendQueue::fits(dgram_len, conn.datagram_send_buffer_space()) {
                continue;
            }
            let start = i * dgram_len;
            if conn.send_datagram(slab.slice(start..start + dgram_len)).is_err() {
                send_errors.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }
}

async fn input_loop(
    inner: Arc<Inner>,
    conn: quinn::Connection,
    fp: Fingerprint,
    ctl: mpsc::UnboundedSender<Message>,
) {
    while let Ok(mut rx) = conn.accept_uni().await {
        let inner = inner.clone();
        let ctl = ctl.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            while let Ok(Some(m)) = read_known(&mut rx).await {
                let Ok(Message::Input(ev)) = m else { continue };
                let mut st = inner.state();
                if !is_current(&st, fp, &conn) {
                    break;
                }
                if st.streaming(fp, ev.display_id) {
                    let latency_us = since_us(ev.ts_us);
                    if let Some(input) = inner.cfg.input.as_deref() {
                        st.sessions.get_mut(&fp).expect("current session").held_inputs.record(&ev);
                        input.inject(&ev);
                    }
                    inner.emit(HostEvent::Input { client: fp, event: ev, latency_us });
                } else {
                    inner.emit(HostEvent::InputRejected { client: fp, display_id: ev.display_id });
                    let _ = ctl.send(Message::Error(ErrorMsg {
                        code: ErrorCode::NotSubscribed,
                        detail: format!("input for display {} refused: not assigned to you", ev.display_id),
                    }));
                }
            }
        });
    }
}

async fn transfer_loop(inner: Arc<Inner>, conn: quinn::Connection, fp: Fingerprint, minor: u16) {
    let clipboard = inner.cfg.clipboard;
    transfer::receive_loop(
        conn.clone(),
        inner.cfg.incoming_dir.clone(),
        inner.cfg.max_file_bytes,
        minor >= CLIPBOARD_BATCH_MINOR,
        clipboard,
        move |item| {
            let state = inner.state();
            if !is_current(&state, fp, &conn) {
                return;
            }
            match item {
                transfer::Received::File(file) => inner.emit(HostEvent::FileReceived { client: fp, file }),
                transfer::Received::Batch { batch, files } => {
                    inner.emit(HostEvent::ClipboardBatch { client: fp, batch, files });
                }
            }
        },
    )
    .await;
}

/// Datagrams a client sends: its microphone (kind 3) and cameras (kind 4).
async fn client_media_loop(
    inner: Arc<Inner>,
    conn: quinn::Connection,
    fp: Fingerprint,
    camera_changed: Arc<tokio::sync::Notify>,
) {
    let mut mic = Reassembler::new();
    // One reassembler per started camera generation, pruned immediately when stopped or replaced.
    let mut cameras: HashMap<u8, (u64, Reassembler)> = HashMap::new();
    loop {
        let d = tokio::select! {
            biased;
            () = camera_changed.notified() => {
                let st = inner.state();
                if is_current(&st, fp, &conn)
                    && let Some(session) = st.sessions.get(&fp)
                {
                    cameras.retain(|id, (generation, _)| {
                        session.cameras.get(id).is_some_and(|(cur, _)| cur == generation)
                    });
                } else {
                    cameras.clear();
                }
                continue;
            }
            res = conn.read_datagram() => match res {
                Ok(d) => d,
                Err(_) => break,
            },
        };
        match d.first() {
            Some(&k) if k == MediaKind::Microphone as u8 => {
                for ev in mic.push(&d) {
                    if let MediaEvent::Frame(f) = ev {
                        inner.emit(HostEvent::Microphone {
                            client: fp,
                            index: f.index,
                            latency_us: since_us(f.pts_us),
                            data: Bytes::from(f.data),
                        });
                    }
                }
            }
            Some(&k) if k == MediaKind::Camera as u8 && inner.cfg.camera_input => {
                let Some(&camera_id) = d.get(1) else { continue };
                let started = {
                    let st = inner.state();
                    if is_current(&st, fp, &conn) {
                        st.sessions.get(&fp).and_then(|s| s.cameras.get(&camera_id).copied())
                    } else {
                        None
                    }
                };
                let Some((generation, info)) = started else {
                    // Never started (or stopped): nothing is kept for it.
                    cameras.remove(&camera_id);
                    continue;
                };
                if cameras.get(&camera_id).is_some_and(|(g, _)| *g != generation) {
                    cameras.remove(&camera_id);
                }
                let (_, reassembler) =
                    cameras.entry(camera_id).or_insert_with(|| (generation, Reassembler::new()));
                let events = reassembler.push(&d);
                if events.is_empty() {
                    continue;
                }
                let st = inner.state();
                // Stopped or replaced while the frame was being rebuilt.
                if !is_current(&st, fp, &conn)
                    || st
                        .sessions
                        .get(&fp)
                        .is_none_or(|s| s.cameras.get(&camera_id).is_none_or(|(g, _)| *g != generation))
                {
                    cameras.remove(&camera_id);
                    continue;
                }
                for ev in events {
                    match ev {
                        MediaEvent::Frame(f) => {
                            let intact = info.codec != Codec::Synthetic
                                || crate::media::synthetic_frame_intact(&f.data);
                            inner.emit(HostEvent::CameraFrame {
                                client: fp,
                                camera_id,
                                index: f.index,
                                keyframe: f.keyframe,
                                latency_us: since_us(f.pts_us),
                                data: Bytes::from(f.data),
                                intact,
                            });
                        }
                        MediaEvent::Lost { first, last } => {
                            inner.emit(HostEvent::CameraFramesLost { client: fp, camera_id, first, last });
                        }
                        // The phone sends a keyframe every second; nothing is asked for.
                        MediaEvent::NeedKeyframe => {}
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod mirror_queue_tests {
    use super::*;

    fn test_session(conn: quinn::Connection) -> SessionHandle {
        let (ctl, _rx) = mpsc::unbounded_channel();
        SessionHandle {
            proto_minor: PROTOCOL_MINOR,
            device: None,
            conn,
            ctl,
            cursor_out: Arc::new(CursorOut::default()),
            video: HashMap::new(),
            watched: true,
            video_paused: Arc::default(),
            video_wake: Arc::default(),
            resumed_at: None,
            audio: None,
            audio_generation: None,
            audio_send_errors: Arc::default(),
            datagram_send: Arc::default(),
            held_inputs: HeldInputs::default(),
            audio_pending: None,
            audio_next: Arc::new(AtomicU32::new(0)),
            video_next: HashMap::new(),
            cameras: HashMap::new(),
            next_camera_gen: 0,
            camera_changed: Arc::new(tokio::sync::Notify::new()),
            wants: HashMap::new(),
            mirror_wants: HashSet::new(),
        }
    }

    #[tokio::test]
    async fn queue_mirror_frame_drops_stale_owner_and_stale_mirror_subscriptions() {
        let host_id = Identity::generate("host").unwrap();
        let mirror_id = Identity::generate("mirror").unwrap();
        let owner_fp = [1u8; 32];
        let mirror_fp = mirror_id.fingerprint;
        let trust = TrustStore::new();
        trust.add(mirror_fp, "mirror");

        let server_ep = transport::server_endpoint(
            "127.0.0.1:0".parse().unwrap(),
            &host_id,
            Policy::Trusted { trust: trust.clone(), allow_unknown: Arc::new(AtomicBool::new(false)) },
        )
        .unwrap();
        let addr = server_ep.local_addr().unwrap();
        let client_ep = transport::client_endpoint(addr).unwrap();
        let accept = tokio::spawn(async move { server_ep.accept().await.unwrap().await.unwrap() });
        let client_conn =
            transport::connect(&client_ep, &mirror_id, Policy::Exactly(host_id.fingerprint), addr)
                .await
                .unwrap();
        let server_conn = accept.await.unwrap();

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let inner = Inner {
            cfg: HostConfig::synthetic(Vec::new(), PathBuf::from(".")),
            id: host_id,
            trust,
            allow_unknown: Arc::new(AtomicBool::new(false)),
            pairing: Mutex::new(None),
            state: Mutex::new(State::default()),
            audio_gate: tokio::sync::Mutex::new(()),
            events: ev_tx,
        };
        let next = Arc::new(AtomicU32::new(0));
        {
            let mut st = inner.state();
            st.assignments.insert(0, Assignment { owner: owner_fp, generation: 10, codec: Codec::Synthetic });
            st.sessions.insert(mirror_fp, test_session(server_conn.clone()));
            st.mirrors.entry(0).or_default().insert(
                mirror_fp,
                MirrorSink {
                    generation: 20,
                    conn: server_conn.clone(),
                    codec: Codec::Synthetic,
                    fec_percent: 0,
                    next: next.clone(),
                    datagram_send: Arc::default(),
                    queue: SendQueue::default(),
                    needs_keyframe: true,
                    refresh_requested: false,
                },
            );
        }

        let target = MirrorTarget { fp: mirror_fp, generation: 20, fec_percent: 0, next: next.clone() };
        let frame = EncodedFrame { data: Bytes::from_static(b"hello"), keyframe: true, pts_us: 1 };
        let mut packetizer = Packetizer::new();

        // 1. Stale owner generation: must not queue anything.
        let pkt = packetize_video(&mut packetizer, 0, 0, &next, &frame);
        assert!(matches!(
            queue_mirror_frame(&inner, owner_fp, 9, 0, &target, true, pkt),
            QueueMirror::OwnerChanged
        ));

        // 2. Replaced mirror generation (mirror unsubscribed and resubscribed): must not queue.
        inner.state().mirrors.get_mut(&0).unwrap().get_mut(&mirror_fp).unwrap().generation = 21;
        let pkt = packetize_video(&mut packetizer, 0, 0, &next, &frame);
        assert!(matches!(
            queue_mirror_frame(&inner, owner_fp, 10, 0, &target, true, pkt),
            QueueMirror::Done { needs_keyframe: false }
        ));

        // 3. Unsubscribed mirror: must not queue.
        let removed = inner.state().mirrors.get_mut(&0).unwrap().remove(&mirror_fp).unwrap();
        let pkt = packetize_video(&mut packetizer, 0, 0, &next, &frame);
        assert!(matches!(
            queue_mirror_frame(&inner, owner_fp, 10, 0, &target, true, pkt),
            QueueMirror::Done { needs_keyframe: false }
        ));

        // Confirm zero datagrams arrived from any of the three stale attempts.
        assert!(
            tokio::time::timeout(Duration::from_millis(80), client_conn.read_datagram()).await.is_err(),
            "stale mirror or stale owner queued datagrams"
        );

        // 4. Current owner generation and current mirror generation: queues and clears needs_keyframe.
        inner.state().mirrors.get_mut(&0).unwrap().insert(mirror_fp, removed);
        let current_target = MirrorTarget { generation: 21, ..target };
        let pkt = packetize_video(&mut packetizer, 0, 0, &next, &frame);
        assert!(matches!(
            queue_mirror_frame(&inner, owner_fp, 10, 0, &current_target, true, pkt),
            QueueMirror::Done { needs_keyframe: false }
        ));
        let dgram = tokio::time::timeout(Duration::from_secs(5), client_conn.read_datagram())
            .await
            .expect("current mirror receives datagram")
            .unwrap();
        assert_eq!(dgram.get(1), Some(&0));
        assert!(!inner.state().mirrors[&0][&mirror_fp].needs_keyframe);

        client_conn.close(0u32.into(), b"");
        server_conn.close(0u32.into(), b"");
    }
}
