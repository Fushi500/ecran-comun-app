//! Client session (station or extender): connects to one host, keeps the
//! connection up (reconnects after a drop), receives media, sends input.
//! A station holds one `Client` per host; switching hosts is `Activate` on
//! the new one and `Deactivate` on the old one over already-open connections.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ec_proto::input::{Input, InputEvent};
use ec_proto::media::{FLAG_KEYFRAME, FrameMeta, MediaEvent, MediaKind, Packetizer, Reassembler};
use ec_proto::msg::{
    CameraStart, Capabilities, Codec, CursorMode, DeviceEntry, DeviceInfo, DisplaySide, ErrorCode, ErrorMsg,
    FileEntry, Hello, Message, Setup, Side, Subscribe, SubscribeResult, VideoLimits,
};
use ec_proto::{
    CAMERA_INPUT_MINOR, CLIPBOARD_BATCH_MINOR, Fingerprint, MAX_CLIPBOARD_FILE, MAX_DATAGRAM, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, SETUP_MINOR,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::clock::{now_us, since_us};
use crate::identity::Identity;
use crate::tls::Policy;
use crate::transfer::{self, Outgoing, ReceivedFile, SentInfo};
use crate::transport::{self, priority};
use crate::wire::{read_known, write_msg};
use crate::{Error, Result, Role};

/// Reed-Solomon parity for camera frames, as for video, with at least 2 parity shards.
const CAMERA_FEC_PERCENT: u8 = 20;
const CAMERA_MIN_PARITY: u16 = 2;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub role: Role,
    pub host_addr: SocketAddr,
    /// Pinned host fingerprint (from pairing).
    pub host_fingerprint: Fingerprint,
    /// Displays to request on every (re)connect.
    pub subscribe: Vec<Subscribe>,
    /// Make this host active on connect (audio and clipboard).
    pub activate: bool,
    pub incoming_dir: PathBuf,
    pub reconnect: bool,
    /// What this device says about itself, sent right after `Hello` to a host at minor 4 or
    /// higher, on every (re)connect (`docs/setups.md`).
    pub device: Option<DeviceInfo>,
}

#[derive(Debug, Clone)]
pub enum ClientEvent {
    Connected {
        attempt: u32,
        host_name: String,
        /// The host's `Hello.software` (its version and build, see [`crate::build`]).
        software: String,
    },
    Disconnected {
        reason: String,
    },
    Capabilities(Capabilities),
    Subscribed(SubscribeResult),
    Frame {
        display_id: u8,
        index: u32,
        keyframe: bool,
        bytes: usize,
        data: Bytes,
        latency_us: u64,
        /// Local monotonic time when the frame was reassembled.
        received_at: std::time::Instant,
        used_fec: bool,
        intact: bool,
    },
    FramesLost {
        display_id: u8,
        first: u32,
        last: u32,
    },
    Audio {
        index: u32,
        data: Bytes,
        latency_us: u64,
    },
    ClipboardText {
        text: String,
        latency_us: u64,
    },
    ClipboardFiles {
        seq: u32,
        files: Vec<FileEntry>,
        folders: u32,
    },
    ClipboardBatch {
        batch: u32,
        files: Vec<ReceivedFile>,
    },
    FileReceived(ReceivedFile),
    Pong {
        seq: u32,
        rtt_us: u64,
    },
    HostError(ErrorMsg),
    /// The host's cursor image, once per new shape. Keep it by `id`; `CursorState` names it.
    /// Only sent after [`Client::set_cursor_mode`] asked for the cursor on that display.
    CursorShape {
        id: u32,
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        /// Straight RGBA8, row-major, `width * height * 4` bytes (checked).
        rgba: Vec<u8>,
    },
    /// Where the host's cursor is on a display: a position in the display scaled to
    /// `ref_width` x `ref_height` (like `Input::MousePosition`), the shape to draw, and whether
    /// it is shown.
    CursorState {
        display_id: u8,
        x: u16,
        y: u16,
        ref_width: u16,
        ref_height: u16,
        shape_id: u32,
        visible: bool,
    },
    /// Another device picked a setup (`docs/setups.md`). Not sent for this client's own.
    Setup(Setup),
    /// Every device the host knows now, itself first. Sent again on every change.
    Devices(Vec<DeviceEntry>),
}

enum Cmd {
    Input(InputEvent),
    Text(String),
    File(Outgoing, oneshot::Sender<Result<SentInfo>>),
    ClipboardControl(Message),
    ClipboardBatch(u32, Vec<PathBuf>, oneshot::Sender<Result<()>>),
    Activate(bool),
    Keyframe(u8),
    Unsubscribe(u8),
    Ping(u32),
    Mic(Vec<u8>),
    CameraStart(CameraStart),
    CameraFrame { camera_id: u8, data: Bytes, keyframe: bool, pts_us: u64 },
    CameraStop(u8),
    Setup(Setup),
    Limits(VideoLimits),
    Cursor(CursorMode),
    Side(DisplaySide),
    Stop,
}

/// What the client asks of the host for each display before subscribing to it, kept across
/// reconnects.
#[derive(Default)]
struct Wants {
    limits: std::collections::BTreeMap<u8, VideoLimits>,
    cursor: std::collections::BTreeMap<u8, CursorMode>,
    sides: std::collections::BTreeMap<u8, DisplaySide>,
}

type SharedWants = Arc<std::sync::Mutex<Wants>>;

pub struct Client {
    cmd: mpsc::UnboundedSender<Cmd>,
    wants: SharedWants,
    task: tokio::task::JoinHandle<()>,
    /// Before the handshake completes there is no command reader to process Cmd::Stop.
    cancel_open: Arc<Notify>,
    /// Resolves once the connection is closed and the close sent (or the task ended).
    closed: oneshot::Receiver<()>,
}

/// How long a stopping client gives the close to leave before [`Client::stop_within`]
/// returns; the drain that follows runs on in the background.
const CLOSE_SENT: Duration = Duration::from_millis(50);

impl Client {
    pub fn start(id: Arc<Identity>, cfg: ClientConfig) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::start_with_limits(id, cfg, [])
    }

    /// [`Client::start`] with video limits already in place, so the very first subscription
    /// of each display carries them.
    pub fn start_with_limits(
        id: Arc<Identity>,
        cfg: ClientConfig,
        limits: impl IntoIterator<Item = VideoLimits>,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::start_with_wants(id, cfg, limits, [])
    }

    /// [`Client::start_with_limits`] with cursor modes already in place as well, so the very
    /// first subscription of each display carries them.
    pub fn start_with_wants(
        id: Arc<Identity>,
        cfg: ClientConfig,
        limits: impl IntoIterator<Item = VideoLimits>,
        cursor_modes: impl IntoIterator<Item = CursorMode>,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::start_with_all(id, cfg, limits, cursor_modes, [])
    }

    /// [`Client::start_with_limits`] with the side of each extender screen already in place
    /// as well, so the host makes the display on that side at the very first subscription.
    pub fn start_with_sides(
        id: Arc<Identity>,
        cfg: ClientConfig,
        limits: impl IntoIterator<Item = VideoLimits>,
        sides: impl IntoIterator<Item = DisplaySide>,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::start_with_all(id, cfg, limits, [], sides)
    }

    fn start_with_all(
        id: Arc<Identity>,
        cfg: ClientConfig,
        limits: impl IntoIterator<Item = VideoLimits>,
        cursor_modes: impl IntoIterator<Item = CursorMode>,
        sides: impl IntoIterator<Item = DisplaySide>,
    ) -> (Client, mpsc::UnboundedReceiver<ClientEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let wants: SharedWants = Arc::new(std::sync::Mutex::new(Wants {
            limits: limits.into_iter().map(|l| (l.display_id, l)).collect(),
            cursor: cursor_modes.into_iter().map(|m| (m.display_id, m)).collect(),
            sides: sides.into_iter().map(|s| (s.display_id, s)).collect(),
        }));
        let (closed_tx, closed) = oneshot::channel();
        let cancel_open = Arc::new(Notify::new());
        let task =
            tokio::spawn(supervisor(id, cfg, wants.clone(), cmd_rx, ev_tx, closed_tx, cancel_open.clone()));
        (Client { cmd: cmd_tx, wants, task, cancel_open, closed }, ev_rx)
    }

    /// Send an input event to one display. Dropped while disconnected (stale input is worse than none).
    pub fn send_input(&self, display_id: u8, input: Input) {
        let _ = self.cmd.send(Cmd::Input(InputEvent { display_id, ts_us: now_us(), input }));
    }

    pub fn clipboard_sender(&self) -> ClipboardSender {
        ClipboardSender(self.cmd.clone())
    }

    /// Send clipboard text. Text over `MAX_CLIPBOARD_TEXT` bytes is refused.
    pub fn send_clipboard_text(&self, text: &str) -> Result<()> {
        self.clipboard_sender().send_clipboard_text(text)
    }

    pub fn send_clipboard_files(&self, seq: u32, files: Vec<FileEntry>, folders: u32) -> Result<()> {
        self.clipboard_sender().send_clipboard_files(seq, files, folders)
    }

    pub fn fetch_clipboard_files(&self, seq: u32) -> Result<()> {
        self.clipboard_sender().fetch_clipboard_files(seq)
    }

    pub async fn send_clipboard_batch(&self, batch: u32, paths: Vec<PathBuf>) -> Result<()> {
        self.clipboard_sender().send_clipboard_batch(batch, paths).await
    }

    pub async fn send_file(&self, out: Outgoing) -> Result<SentInfo> {
        self.clipboard_sender().send_file(out).await
    }

    /// Asks for at most this picture size and bitrate on a display. Sent before every
    /// subscription of that display (also after a reconnect); a stream already running keeps
    /// its size until it is subscribed again. For the first subscription use
    /// [`Client::start_with_limits`].
    pub fn set_video_limits(&self, limits: VideoLimits) {
        self.wants.lock().expect("wants lock").limits.insert(limits.display_id, limits);
        let _ = self.cmd.send(Cmd::Limits(limits));
    }

    /// Asks the host to leave the cursor out of this display's video and send it as
    /// [`ClientEvent::CursorShape`] and [`ClientEvent::CursorState`], so the station draws it
    /// itself (`client_side`), or to draw it into the video again. Sent before every
    /// subscription of that display (also after a reconnect); a stream already running keeps
    /// its mode until it is subscribed again. For the first subscription use
    /// [`Client::start_with_wants`]. A host that does not know the message keeps drawing the
    /// cursor and sends nothing.
    pub fn set_cursor_mode(&self, display_id: u8, client_side: bool) {
        let mode = CursorMode { display_id, client_side };
        self.wants.lock().expect("wants lock").cursor.insert(display_id, mode);
        let _ = self.cmd.send(Cmd::Cursor(mode));
    }

    /// Asks the host to make this extender screen on `side` of its main display. Sent before
    /// every subscription of that display (also after a reconnect); a screen that exists
    /// keeps its place until it is subscribed again. For the first subscription use
    /// [`Client::start_with_sides`].
    pub fn set_display_side(&self, display_id: u8, side: Side) {
        let m = DisplaySide { display_id, side };
        self.wants.lock().expect("wants lock").sides.insert(display_id, m);
        let _ = self.cmd.send(Cmd::Side(m));
    }

    pub fn activate(&self, on: bool) {
        let _ = self.cmd.send(Cmd::Activate(on));
    }

    /// Ask the host for a fresh random-access frame on an existing subscription.
    pub fn request_keyframe(&self, display_id: u8) {
        let _ = self.cmd.send(Cmd::Keyframe(display_id));
    }

    /// Stop receiving a display. It is also dropped from the subscriptions made on every
    /// (re)connect, so neither a reconnect nor a `StreamEnded` brings it back.
    pub fn unsubscribe(&self, display_id: u8) {
        let _ = self.cmd.send(Cmd::Unsubscribe(display_id));
    }

    pub fn ping(&self, seq: u32) {
        let _ = self.cmd.send(Cmd::Ping(seq));
    }

    /// Send one microphone frame (already encoded).
    pub fn send_mic(&self, frame: Vec<u8>) {
        let _ = self.cmd.send(Cmd::Mic(frame));
    }

    /// Start sending a camera. The client remembers it and announces it again after every
    /// reconnect, until [`Client::camera_stop`]. Frames follow with [`Client::send_camera_frame`].
    pub fn camera_start(&self, info: CameraStart) {
        let _ = self.cmd.send(Cmd::CameraStart(info));
    }

    /// Send one encoded camera frame (a whole access unit). It is dropped while disconnected,
    /// and when the camera is not started. Send a keyframe about every second: the host drops
    /// frames until one arrives, and has no way to ask for it. `pts_us` is the capture time on
    /// the sender's clock.
    pub fn send_camera_frame(&self, camera_id: u8, data: impl Into<Bytes>, keyframe: bool, pts_us: u64) {
        let _ = self.cmd.send(Cmd::CameraFrame { camera_id, data: data.into(), keyframe, pts_us });
    }

    pub fn camera_stop(&self, camera_id: u8) {
        let _ = self.cmd.send(Cmd::CameraStop(camera_id));
    }

    /// Send a setup to the host, which passes it to its other clients. Dropped while
    /// disconnected and when the host is below `SETUP_MINOR`. Nothing is queued for later.
    pub fn send_setup(&self, setup: Setup) {
        let _ = self.cmd.send(Cmd::Setup(setup));
    }

    fn request_stop(&self) {
        // Keep commands ordered on an established session. During connect (including a
        // reconnect), wake the handshake directly so a retired screen cannot take over.
        let _ = self.cmd.send(Cmd::Stop);
        self.cancel_open.notify_one();
    }

    pub async fn stop(self) {
        self.request_stop();
        let _ = self.task.await;
    }

    /// [`Client::stop`] that returns once the connection is closed and the close sent, at
    /// most `limit`. It does not wait for the close to drain: QUIC keeps a closed connection
    /// three probe timeouts (about a second on a slow network) only to answer late packets,
    /// and that runs on in the background. A pending handshake is interrupted immediately.
    /// Cancel the task if it still has not closed by `limit`.
    pub async fn stop_within(self, limit: Duration) {
        self.request_stop();
        let task = self.task;
        if tokio::time::timeout(limit, self.closed).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }
}

/// Cloneable clipboard commands for a station slot. The Client still owns the connection.
#[derive(Clone)]
pub struct ClipboardSender(mpsc::UnboundedSender<Cmd>);

impl ClipboardSender {
    fn send(&self, cmd: Cmd) -> Result<()> {
        self.0.send(cmd).map_err(|_| Error::Protocol("client stopped".into()))
    }

    pub fn send_clipboard_text(&self, text: &str) -> Result<()> {
        if text.len() > ec_proto::MAX_CLIPBOARD_TEXT {
            return Err(Error::Protocol(format!(
                "clipboard text is {} bytes; limit is {}",
                text.len(),
                ec_proto::MAX_CLIPBOARD_TEXT
            )));
        }
        self.send(Cmd::Text(text.to_string()))
    }

    pub fn send_clipboard_files(&self, seq: u32, files: Vec<FileEntry>, folders: u32) -> Result<()> {
        self.send(Cmd::ClipboardControl(transfer::clipboard_announcement(seq, files, folders)?))
    }

    pub fn fetch_clipboard_files(&self, seq: u32) -> Result<()> {
        self.send(Cmd::ClipboardControl(Message::ClipboardFetch { seq }))
    }

    pub async fn send_clipboard_batch(&self, batch: u32, paths: Vec<PathBuf>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::ClipboardBatch(batch, paths, tx))?;
        rx.await.map_err(|_| Error::Protocol("client stopped".into()))?
    }

    pub async fn send_file(&self, out: Outgoing) -> Result<SentInfo> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::File(out, tx))?;
        rx.await.map_err(|_| Error::Protocol("client stopped".into()))?
    }
}

// A Ping after Activate fences new clipboard streams behind the control stream.
#[derive(Default)]
struct ActivationFence {
    ping: u32,
    pending: Option<(u64, watch::Sender<bool>)>,
    /// A Ping sent right before an `Activate`: until its Pong, a refusal is one the host
    /// queued before it saw the activation (an old subscription of a station that was not
    /// showing the host), not an answer to the switch.
    stale: Option<(u32, u64)>,
}

impl ActivationFence {
    fn begin_stale(&mut self, ctl: &mpsc::UnboundedSender<Message>) {
        self.ping = self.ping.wrapping_sub(1);
        let ts_us = now_us();
        let _ = ctl.send(Message::Ping { seq: self.ping, ts_us });
        self.stale = Some((self.ping, ts_us));
    }

    fn begin(&mut self, ctl: &mpsc::UnboundedSender<Message>) {
        self.ping = self.ping.wrapping_sub(1);
        let ts_us = now_us();
        let _ = ctl.send(Message::Ping { seq: self.ping, ts_us });
        self.pending = Some((ts_us, watch::channel(false).0));
    }

    fn acknowledge(&mut self, seq: u32, ts_us: u64) -> bool {
        if self.stale == Some((seq, ts_us)) {
            self.stale = None;
            return true;
        }
        if seq == self.ping && self.pending.as_ref().is_some_and(|(sent, _)| *sent == ts_us) {
            if let Some((_, ready)) = self.pending.take() {
                ready.send_replace(true);
            }
            return true;
        }
        false
    }

    fn subscribe(&self) -> Option<watch::Receiver<bool>> {
        self.pending.as_ref().map(|(_, ready)| ready.subscribe())
    }

    async fn wait(receiver: Option<watch::Receiver<bool>>) -> Result<()> {
        if let Some(mut ready) = receiver {
            tokio::time::timeout(Duration::from_secs(5), ready.wait_for(|ready| *ready))
                .await
                .map_err(|_| Error::Timeout("clipboard activation"))?
                .map_err(|_| Error::Protocol("clipboard activation was superseded".into()))?;
        }
        Ok(())
    }
}

/// Adds `ids` to the displays being subscribed again and arms the retry, if there are any.
fn schedule_resubscribe(
    resubscribing: &mut std::collections::HashSet<u8>,
    resubscribe_at: &mut Option<tokio::time::Instant>,
    ids: impl Iterator<Item = u8>,
    backoff: Duration,
) {
    resubscribing.extend(ids);
    if !resubscribing.is_empty() {
        *resubscribe_at = Some(tokio::time::Instant::now() + backoff);
    }
}

enum End {
    Stopped,
    Lost(String),
}

async fn supervisor(
    id: Arc<Identity>,
    mut cfg: ClientConfig,
    wants: SharedWants,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    events: mpsc::UnboundedSender<ClientEvent>,
    closed: oneshot::Sender<()>,
    cancel_open: Arc<Notify>,
) {
    let endpoint = match transport::client_endpoint(cfg.host_addr) {
        Ok(e) => e,
        Err(e) => {
            let _ = events.send(ClientEvent::Disconnected { reason: e.to_string() });
            return;
        }
    };
    // The cameras the owner started, announced again after every reconnect.
    let mut cameras: BTreeMap<u8, CameraStart> = BTreeMap::new();
    let mut attempt = 0u32;
    let mut backoff = Duration::from_millis(100);
    loop {
        attempt += 1;
        let connected = tokio::select! {
            biased;
            _ = cancel_open.notified() => break,
            connection = transport::connect(&endpoint, &id, Policy::Exactly(cfg.host_fingerprint), cfg.host_addr) => connection,
        };
        let end = match connected {
            Ok(conn) => {
                // Reset the backoff only after a session that really ran: in TLS 1.3 a
                // host that no longer trusts us accepts the handshake, then closes at once.
                let started = std::time::Instant::now();
                let end = session(
                    &id,
                    &mut cfg,
                    &wants,
                    &mut cameras,
                    &conn,
                    &mut cmds,
                    &events,
                    attempt,
                    &cancel_open,
                )
                .await;
                if let End::Stopped = end {
                    conn.close(0u32.into(), b"stop");
                }
                if started.elapsed() >= Duration::from_secs(1) {
                    backoff = Duration::from_millis(100);
                }
                end
            }
            Err(e) => End::Lost(e.to_string()),
        };
        match end {
            End::Stopped => break,
            End::Lost(reason) => {
                let _ = events.send(ClientEvent::Disconnected { reason });
                if !cfg.reconnect {
                    break;
                }
            }
        }
        // Back off, but keep serving commands (stop, state changes) meanwhile.
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = cmds.recv() => match c {
                    None | Some(Cmd::Stop) => { endpoint.close(0u32.into(), b"stop"); return; }
                    Some(Cmd::Activate(on)) => cfg.activate = on,
                    Some(Cmd::ClipboardBatch(_, _, reply)) => { let _ = reply.send(Err(Error::Protocol("not connected".into()))); }
                    Some(Cmd::File(_, reply)) => { let _ = reply.send(Err(Error::Protocol("not connected".into()))); }
                    Some(Cmd::Unsubscribe(display_id)) => cfg.subscribe.retain(|s| s.display_id != display_id),
                    Some(Cmd::CameraStart(info)) => { cameras.insert(info.camera_id, info); }
                    Some(Cmd::CameraStop(camera_id)) => { cameras.remove(&camera_id); }
                    Some(_) => {} // input, text, mic, camera frames, ping: stale by the time we reconnect
                }
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(2));
    }
    endpoint.close(0u32.into(), b"stop");
    // The close leaves on the endpoint's next turn; a drain to the end is not waited for.
    let _ = tokio::time::timeout(CLOSE_SENT, endpoint.wait_idle()).await;
    let _ = closed.send(());
    endpoint.wait_idle().await;
}

#[allow(clippy::too_many_arguments)]
async fn session(
    id: &Identity,
    cfg: &mut ClientConfig,
    wants: &SharedWants,
    cameras: &mut BTreeMap<u8, CameraStart>,
    conn: &quinn::Connection,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    events: &mpsc::UnboundedSender<ClientEvent>,
    attempt: u32,
    cancel_open: &Notify,
) -> End {
    match session_inner(id, cfg, wants, cameras, conn, cmds, events, attempt, cancel_open).await {
        Ok(end) => end,
        // Whatever step failed, a host that does not trust this device is the reason.
        Err(_) if conn.close_reason().as_ref().is_some_and(refused_by_host) => End::Lost(NOT_TRUSTED.into()),
        Err(e) => End::Lost(e.to_string()),
    }
}

/// The `Disconnected` reason when the host refused this device's certificate: it is not
/// on the host's trusted list (never paired, or removed there).
pub const NOT_TRUSTED: &str = "the host does not trust this device";

/// Whether a `Disconnected` reason is [`NOT_TRUSTED`].
pub fn is_not_trusted(reason: &str) -> bool {
    reason == NOT_TRUSTED
}

/// QUIC's error code for the TLS alert `access_denied` (0x100 + 49): what the host's
/// certificate check (`tls::PeerVerifier`) sends for a device it does not trust.
const ACCESS_DENIED: u64 = 0x100 + 49;

/// Whether the host refused this device's certificate. In TLS 1.3 the client finishes the
/// handshake before the host checks its certificate, so a host that does not trust this
/// device accepts the connection and then closes it with the `access_denied` alert. Other
/// alerts (a protocol mismatch between builds) are not a refusal.
fn refused_by_host(error: &quinn::ConnectionError) -> bool {
    match error {
        quinn::ConnectionError::ConnectionClosed(close) => u64::from(close.error_code) == ACCESS_DENIED,
        _ => false,
    }
}

async fn exchange_hello(
    id: &Identity,
    role: Role,
    conn: &quinn::Connection,
) -> Result<(quinn::SendStream, quinn::RecvStream, Hello)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(priority::CONTROL);
    write_msg(
        &mut send,
        &Message::Hello(Hello {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            role: role.to_wire(),
            device_name: id.name.clone(),
            software: crate::build::SOFTWARE.into(),
        }),
    )
    .await?;
    let step = Duration::from_secs(5);
    let host_hello = match tokio::time::timeout(step, read_known(&mut recv)).await {
        Ok(Ok(Some(Ok(Message::Hello(h))))) => h,
        Ok(Ok(Some(Ok(Message::Error(e))))) => return Err(Error::Protocol(e.detail)),
        _ => return Err(Error::Protocol("expected host Hello".into())),
    };
    if host_hello.proto_major != PROTOCOL_MAJOR {
        return Err(Error::Protocol("host speaks another protocol major version".into()));
    }
    Ok((send, recv, host_hello))
}

#[allow(clippy::too_many_arguments)]
async fn session_inner(
    id: &Identity,
    cfg: &mut ClientConfig,
    wants: &SharedWants,
    cameras: &mut BTreeMap<u8, CameraStart>,
    conn: &quinn::Connection,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    events: &mpsc::UnboundedSender<ClientEvent>,
    attempt: u32,
    cancel_open: &Notify,
) -> Result<End> {
    // Cancellation discards the entire connection. No partially read stream is reused.
    let (mut send, mut recv, host_hello) = tokio::select! {
        biased;
        _ = cancel_open.notified() => return Ok(End::Stopped),
        hello = exchange_hello(id, cfg.role, conn) => hello?,
    };
    let host_minor = host_hello.proto_minor;
    let batches_supported = host_minor >= CLIPBOARD_BATCH_MINOR;
    // An older host would skip the messages and ignore the datagrams; send neither.
    let camera_supported = host_minor >= CAMERA_INPUT_MINOR;
    let setup_supported = host_minor >= SETUP_MINOR;
    let _ = events.send(ClientEvent::Connected {
        attempt,
        host_name: host_hello.device_name,
        software: host_hello.software,
    });

    // Control writer and reader run as tasks: stream reads are not cancel-safe in select!.
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<Message>();
    if setup_supported && let Some(info) = &cfg.device {
        let _ = ctl_tx.send(Message::DeviceInfo(info.clone()));
    }
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        while let Some(m) = ctl_rx.recv().await {
            // A message that cannot be encoded is skipped; only a stream error ends the writer.
            let Ok(frame) = m.to_frame_for(host_minor) else {
                tracing::warn!("dropping control message that cannot be encoded");
                continue;
            };
            if send.write_all(&frame).await.is_err() {
                break;
            }
        }
    });
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Message>();
    tasks.spawn(async move {
        while let Ok(Some(m)) = read_known(&mut recv).await {
            if let Ok(m) = m
                && in_tx.send(m).is_err()
            {
                break;
            }
        }
    });
    let mut codecs = [None; 256];
    for sub in &cfg.subscribe {
        codecs[sub.display_id as usize].get_or_insert(sub.codec);
    }
    tasks.spawn(media_loop(conn.clone(), events.clone(), ctl_tx.clone(), codecs));
    let ev = events.clone();
    tasks.spawn(transfer::receive_loop(
        conn.clone(),
        cfg.incoming_dir.clone(),
        MAX_CLIPBOARD_FILE,
        batches_supported,
        true,
        move |item| {
            let event = match item {
                transfer::Received::File(file) => ClientEvent::FileReceived(file),
                transfer::Received::Batch { batch, files } => ClientEvent::ClipboardBatch { batch, files },
            };
            let _ = ev.send(event);
        },
    ));

    // What this client wants of a display goes out before its `Subscribe`.
    let send_wants = |display_id: u8| {
        let wants = wants.lock().expect("wants lock");
        if let Some(l) = wants.limits.get(&display_id) {
            let _ = ctl_tx.send(Message::VideoLimits(*l));
        }
        if let Some(m) = wants.cursor.get(&display_id) {
            let _ = ctl_tx.send(Message::CursorMode(*m));
        }
        if let Some(m) = wants.sides.get(&display_id) {
            let _ = ctl_tx.send(Message::DisplaySide(*m));
        }
    };
    // A station that does not show this host yet says so before subscribing, so the host
    // starts its streams paused instead of capturing and encoding for nobody.
    if !cfg.activate && cfg.role == crate::Role::Station {
        let _ = ctl_tx.send(Message::Deactivate);
    }
    for s in &cfg.subscribe {
        if s.mirror && !setup_supported {
            let _ = events.send(ClientEvent::Subscribed(SubscribeResult::Refused {
                display_id: s.display_id,
                reason: "host does not support mirror".into(),
            }));
            continue;
        }
        if !s.mirror {
            send_wants(s.display_id);
        }
        let _ = ctl_tx.send(Message::Subscribe(s.clone()));
    }
    let mut activation = ActivationFence::default();
    if cfg.activate {
        let _ = ctl_tx.send(Message::Activate);
        activation.begin(&ctl_tx);
    }
    let mut input = conn.open_uni().await?;
    let _ = input.set_priority(priority::INPUT);
    let mut mic_index = 0u32;
    if camera_supported {
        for info in cameras.values() {
            let _ = ctl_tx.send(Message::CameraStart(*info));
        }
    }
    let mut camera_index = [0u32; 256];
    let mut camera_packetizer = Packetizer::new();
    let mut mic_packetizer = Packetizer::new();
    // After `StreamEnded` the displays are subscribed again, backing off while the host's
    // capture keeps ending right away or refuses the new subscription. A display leaves
    // `resubscribing` when the host accepts it, or when the client unsubscribes it.
    let mut resubscribing: std::collections::HashSet<u8> = std::collections::HashSet::new();
    // Displays the host accepted in this session: only these can be hit by a `StreamEnded`.
    let mut accepted: std::collections::HashSet<u8> = std::collections::HashSet::new();
    let mut resubscribe_at: Option<tokio::time::Instant> = None;
    let mut resubscribe_backoff = Duration::from_millis(100);
    let mut last_resubscribe: Option<std::time::Instant> = None;
    // A `StreamEnded` came after the host ran an activation but before its last Pong: the
    // resubscribe waits for that Pong, so the host's answers to the activation are not swallowed.
    let mut ended_while_fenced = false;
    // Displays the host refused while an activation was waiting for its last Pong. The
    // activation's own answer stands: they are not asked for again.
    let mut refused_in_fence: std::collections::HashSet<u8> = std::collections::HashSet::new();

    let end = loop {
        tokio::select! {
            m = in_rx.recv() => match m {
                None => break End::Lost("control stream closed".into()),
                Some(Message::Capabilities(mut c)) => {
                    // Only a host that announced the minor knows the field.
                    c.camera_input &= camera_supported;
                    let _ = events.send(ClientEvent::Capabilities(c));
                }
                Some(Message::SubscribeResult(r)) => {
                    let forward = match &r {
                        SubscribeResult::Ok { display_id } => {
                            resubscribing.remove(display_id);
                            refused_in_fence.remove(display_id);
                            accepted.insert(*display_id);
                            true
                        }
                        SubscribeResult::Refused { display_id, reason } if activation.stale.is_some() => {
                            // Queued before the host saw the activation: not an answer to it.
                            tracing::debug!("display {display_id} refusal before the activation dropped: {reason}");
                            false
                        }
                        SubscribeResult::Refused { display_id, reason } if resubscribing.contains(display_id) => {
                            // A transient refusal (the capture is not ready yet): ask again. Not
                            // reported, so a station does not treat a retry in progress as a failure.
                            tracing::debug!("display {display_id} refused while resubscribing: {reason}");
                            resubscribe_backoff = (resubscribe_backoff * 2).min(Duration::from_secs(2));
                            resubscribe_at.get_or_insert(tokio::time::Instant::now() + resubscribe_backoff);
                            false
                        }
                        SubscribeResult::Refused { display_id, .. } => {
                            if activation.pending.is_some() {
                                refused_in_fence.insert(*display_id);
                            }
                            true
                        }
                    };
                    if forward {
                        let _ = events.send(ClientEvent::Subscribed(r));
                    }
                }
                Some(Message::Pong { seq, ts_us }) => {
                    if !activation.acknowledge(seq, ts_us) {
                        let _ = events.send(ClientEvent::Pong { seq, rtt_us: since_us(ts_us) });
                    } else if activation.stale.is_none()
                        && activation.pending.is_none()
                        && std::mem::take(&mut ended_while_fenced)
                        && (cfg.activate || cfg.role != crate::Role::Station)
                    {
                        schedule_resubscribe(
                            &mut resubscribing,
                            &mut resubscribe_at,
                            cfg.subscribe
                                .iter()
                                .map(|s| s.display_id)
                                .filter(|id| accepted.contains(id) && !refused_in_fence.contains(id)),
                            resubscribe_backoff,
                        );
                    }
                }
                Some(Message::ClipboardText { ts_us, text }) if text.len() <= ec_proto::MAX_CLIPBOARD_TEXT => {
                    let _ = events.send(ClientEvent::ClipboardText { text, latency_us: since_us(ts_us) });
                }
                Some(Message::ClipboardFiles { seq, files, folders }) if batches_supported => {
                    if let Ok(Message::ClipboardFiles { files, .. }) = transfer::clipboard_announcement(seq, files, folders) {
                        let _ = events.send(ClientEvent::ClipboardFiles { seq, files, folders });
                    }
                }
                Some(Message::CursorShape(shape)) => {
                    let _ = events.send(ClientEvent::CursorShape {
                        id: shape.id,
                        width: shape.width,
                        height: shape.height,
                        hot_x: shape.hot_x,
                        hot_y: shape.hot_y,
                        rgba: shape.rgba,
                    });
                }
                Some(Message::CursorState(c)) => {
                    let _ = events.send(ClientEvent::CursorState {
                        display_id: c.display_id,
                        x: c.x,
                        y: c.y,
                        ref_width: c.ref_width,
                        ref_height: c.ref_height,
                        shape_id: c.shape_id,
                        visible: c.visible,
                    });
                }
                Some(Message::Setup(setup)) => {
                    let _ = events.send(ClientEvent::Setup(setup));
                }
                Some(Message::Devices(list)) => {
                    let _ = events.send(ClientEvent::Devices(list.devices));
                }
                Some(Message::Error(e)) => {
                    if e.code == ErrorCode::StreamEnded && !cfg.subscribe.is_empty() {
                        let quick = last_resubscribe.is_some_and(|at| at.elapsed() < Duration::from_secs(1));
                        resubscribe_backoff =
                            if quick { (resubscribe_backoff * 2).min(Duration::from_secs(2)) } else { Duration::from_millis(100) };
                        // A station that does not show this host does not ask again: the host
                        // remembers what it wants and gives it back on `Activate`.
                        if cfg.activate || cfg.role != crate::Role::Station {
                            if activation.pending.is_some() && activation.stale.is_some() {
                                // Ended before the host ran the activation, which checks every
                                // wanted display again: nothing to ask for.
                            } else if activation.pending.is_some() {
                                // Ended after the activation: asking now would hide the host's
                                // answer to it. Done when its last Pong is in.
                                ended_while_fenced = true;
                            } else {
                                schedule_resubscribe(
                                    &mut resubscribing,
                                    &mut resubscribe_at,
                                    cfg.subscribe.iter().map(|s| s.display_id).filter(|id| accepted.contains(id)),
                                    resubscribe_backoff,
                                );
                            }
                        }
                    }
                    let _ = events.send(ClientEvent::HostError(e));
                }
                Some(other) => tracing::debug!(type_id = other.type_id(), "client ignoring control message"),
            },
            () = tokio::time::sleep_until(resubscribe_at.unwrap_or_else(tokio::time::Instant::now)), if resubscribe_at.is_some() => {
                resubscribe_at = None;
                last_resubscribe = Some(std::time::Instant::now());
                for s in cfg.subscribe.iter().filter(|s| resubscribing.contains(&s.display_id)) {
                    if s.mirror && !setup_supported {
                        continue;
                    }
                    if !s.mirror {
                        send_wants(s.display_id);
                    }
                    let _ = ctl_tx.send(Message::Subscribe(s.clone()));
                }
            }
            c = cmds.recv() => match c {
                None | Some(Cmd::Stop) => break End::Stopped,
                Some(Cmd::Input(ev)) => {
                    if write_msg(&mut input, &Message::Input(ev)).await.is_err() {
                        break End::Lost("input stream closed".into());
                    }
                }
                Some(Cmd::Text(text)) => { let _ = ctl_tx.send(Message::ClipboardText { ts_us: now_us(), text }); }
                Some(Cmd::ClipboardControl(message)) => {
                    if batches_supported {
                        let _ = ctl_tx.send(message);
                    }
                }
                Some(Cmd::ClipboardBatch(batch, paths, mut reply)) => {
                    if !batches_supported {
                        let _ = reply.send(Err(Error::Protocol("host does not support clipboard batches".into())));
                        continue;
                    }
                    let conn = conn.clone();
                    let ready = activation.subscribe();
                    tasks.spawn(async move {
                        let send = async {
                            ActivationFence::wait(ready).await?;
                            transfer::send_clipboard_batch(&conn, batch, paths).await
                        };
                        tokio::select! {
                            biased;
                            _ = reply.closed() => {}
                            result = send => { let _ = reply.send(result); }
                        }
                    });
                }
                Some(Cmd::Activate(on)) => {
                    cfg.activate = on;
                    if on {
                        refused_in_fence.clear();
                    }
                    if on || cfg.role == crate::Role::Station {
                        // Activating: the host answers it itself (it takes what it can and
                        // refuses the rest). Deactivating: a station that does not show this
                        // host does not ask for its displays. Either way a retry ends here.
                        ended_while_fenced = false;
                        resubscribing.clear();
                        resubscribe_at = None;
                    }
                    if on {
                        activation.begin_stale(&ctl_tx);
                    }
                    let _ = ctl_tx.send(if on { Message::Activate } else { Message::Deactivate });
                    if on {
                        activation.begin(&ctl_tx);
                    } else {
                        activation.pending = None;
                        // Not a station: it keeps asking for its displays, so a resubscribe that
                        // waited for the activation's Pong goes out now.
                        if cfg.role != crate::Role::Station
                            && activation.stale.is_none()
                            && std::mem::take(&mut ended_while_fenced)
                        {
                            schedule_resubscribe(
                                &mut resubscribing,
                                &mut resubscribe_at,
                                cfg.subscribe.iter().map(|s| s.display_id).filter(|id| accepted.contains(id)),
                                resubscribe_backoff,
                            );
                        }
                    }
                }
                Some(Cmd::Keyframe(display_id)) => {
                    let _ = ctl_tx.send(Message::KeyframeRequest { display_id, last_good_frame: 0 });
                }
                Some(Cmd::Unsubscribe(display_id)) => {
                    cfg.subscribe.retain(|s| s.display_id != display_id);
                    resubscribing.remove(&display_id);
                    accepted.remove(&display_id);
                    let _ = ctl_tx.send(Message::Unsubscribe { display_id });
                }
                Some(Cmd::Ping(seq)) => { let _ = ctl_tx.send(Message::Ping { seq, ts_us: now_us() }); }
                Some(Cmd::Limits(l)) => { let _ = ctl_tx.send(Message::VideoLimits(l)); }
                Some(Cmd::Cursor(m)) => { let _ = ctl_tx.send(Message::CursorMode(m)); }
                Some(Cmd::Side(m)) => { let _ = ctl_tx.send(Message::DisplaySide(m)); }
                Some(Cmd::File(out, mut reply)) => {
                    let conn = conn.clone();
                    let ready = activation.subscribe();
                    tasks.spawn(async move {
                        let send = async {
                            ActivationFence::wait(ready).await?;
                            transfer::send(&conn, out).await
                        };
                        tokio::select! {
                            biased;
                            _ = reply.closed() => {}
                            result = send => { let _ = reply.send(result); }
                        }
                    });
                }
                Some(Cmd::CameraStart(info)) => {
                    cameras.insert(info.camera_id, info);
                    if camera_supported {
                        let _ = ctl_tx.send(Message::CameraStart(info));
                    }
                }
                Some(Cmd::CameraStop(camera_id)) => {
                    if cameras.remove(&camera_id).is_some() && camera_supported {
                        let _ = ctl_tx.send(Message::CameraStop { camera_id });
                    }
                }
                Some(Cmd::Setup(setup)) => {
                    if setup_supported {
                        let _ = ctl_tx.send(Message::Setup(setup));
                    }
                }
                Some(Cmd::CameraFrame { camera_id, data, keyframe, pts_us }) => {
                    if !camera_supported || !cameras.contains_key(&camera_id) {
                        continue;
                    }
                    let index = &mut camera_index[camera_id as usize];
                    let meta = FrameMeta {
                        kind: MediaKind::Camera,
                        stream: camera_id,
                        frame_index: *index,
                        flags: if keyframe { FLAG_KEYFRAME } else { 0 },
                        pts_us,
                    };
                    *index = index.wrapping_add(1);
                    let Ok(batch) = camera_packetizer.packetize_batch(
                        meta,
                        &data,
                        CAMERA_FEC_PERCENT,
                        CAMERA_MIN_PARITY,
                        MAX_DATAGRAM,
                    ) else {
                        tracing::warn!(bytes = data.len(), "camera frame cannot be packetized");
                        continue;
                    };
                    // Queue a frame only if all of it fits: quinn would otherwise drop the oldest
                    // queued datagrams, usually the head of a big keyframe.
                    if conn.datagram_send_buffer_space() < batch.total_bytes() {
                        tracing::debug!(camera_id, bytes = data.len(), "camera frame skipped: send queue full");
                        continue;
                    }
                    let count = batch.len();
                    let dgram_len = batch.dgram_len;
                    let slab = Bytes::from(batch.buf);
                    for i in 0..count {
                        let start = i * dgram_len;
                        let _ = conn.send_datagram(slab.slice(start..start + dgram_len));
                    }
                }
                Some(Cmd::Mic(frame)) => {
                    let meta = FrameMeta { kind: MediaKind::Microphone, stream: 0, frame_index: mic_index, flags: FLAG_KEYFRAME, pts_us: now_us() };
                    mic_index = mic_index.wrapping_add(1);
                    if let Ok(batch) = mic_packetizer.packetize_batch(meta, &frame, 0, 0, MAX_DATAGRAM) {
                        let count = batch.len();
                        let dgram_len = batch.dgram_len;
                        let slab = Bytes::from(batch.buf);
                        for i in 0..count {
                            let start = i * dgram_len;
                            let _ = conn.send_datagram(slab.slice(start..start + dgram_len));
                        }
                    }
                }
            },
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            e = conn.closed() => break End::Lost(e.to_string()),
        }
    };
    tasks.abort_all();
    Ok(end)
}

async fn media_loop(
    conn: quinn::Connection,
    events: mpsc::UnboundedSender<ClientEvent>,
    ctl: mpsc::UnboundedSender<Message>,
    codecs: [Option<Codec>; 256],
) {
    let mut video: [Option<Reassembler>; 256] = std::array::from_fn(|_| None);
    let mut audio = Reassembler::new();
    let mut last_good: [u32; 256] = [0; 256];
    // Keyframe requests: immediately on the first loss after healthy frames, then 100 ms
    // later, doubling up to 2 s while frames are still lost or dropped. On a lossy remote
    // link a fixed 100 ms asked for ~10 big keyframes a second, each one making the
    // congestion worse.
    let mut last_request: [Option<std::time::Instant>; 256] = [None; 256];
    let mut request_gap: [Duration; 256] = [REQUEST_FIRST_GAP; 256];
    const REQUEST_FIRST_GAP: Duration = Duration::from_millis(100);
    const REQUEST_MAX_GAP: Duration = Duration::from_secs(1);
    let mut evs = Vec::with_capacity(4);
    while let Ok(d) = conn.read_datagram().await {
        let (kind, stream) = match (d.first(), d.get(1)) {
            (Some(&k), Some(&s)) => (k, s),
            _ => continue,
        };
        evs.clear();
        if kind == MediaKind::Audio as u8 {
            audio.push_into(&d, &mut evs);
            for ev in evs.drain(..) {
                if let MediaEvent::Frame(f) = ev {
                    let _ = events.send(ClientEvent::Audio {
                        index: f.index,
                        data: Bytes::from(f.data),
                        latency_us: since_us(f.pts_us),
                    });
                }
            }
        } else if kind == MediaKind::Video as u8 {
            let r = video[stream as usize].get_or_insert_with(Reassembler::new);
            r.push_into(&d, &mut evs);
            if evs.is_empty() {
                continue;
            }
            let received_at = std::time::Instant::now();
            // A keyframe delivered by this same datagram already ends the wait.
            let got_key = evs.iter().any(|e| matches!(e, MediaEvent::Frame(f) if f.keyframe));
            let s = stream as usize;
            for ev in evs.drain(..) {
                let wants_key = match ev {
                    MediaEvent::Frame(f) => {
                        last_good[s] = f.index;
                        // Healthy again: the next loss asks for a keyframe right away.
                        last_request[s] = None;
                        request_gap[s] = REQUEST_FIRST_GAP;
                        let intact = codecs[s] != Some(Codec::Synthetic)
                            || crate::media::synthetic_frame_intact(&f.data);
                        let _ = events.send(ClientEvent::Frame {
                            display_id: stream,
                            index: f.index,
                            keyframe: f.keyframe,
                            bytes: f.data.len(),
                            data: Bytes::from(f.data),
                            latency_us: since_us(f.pts_us),
                            received_at,
                            used_fec: f.used_fec,
                            intact,
                        });
                        false
                    }
                    MediaEvent::Lost { first, last } => {
                        let _ = events.send(ClientEvent::FramesLost { display_id: stream, first, last });
                        true
                    }
                    MediaEvent::NeedKeyframe => true,
                };
                // At most one request per gap while the loss lasts; the gap doubles each time.
                if wants_key && !got_key && last_request[s].is_none_or(|t| t.elapsed() >= request_gap[s]) {
                    if last_request[s].is_some() {
                        request_gap[s] = (request_gap[s] * 2).min(REQUEST_MAX_GAP);
                    }
                    last_request[s] = Some(std::time::Instant::now());
                    let _ = ctl
                        .send(Message::KeyframeRequest { display_id: stream, last_good_frame: last_good[s] });
                }
            }
        }
    }
}
