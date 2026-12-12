//! Clipboard watching and station routing. Slot IDs are supplied by the station.

use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as thread_channel;
use std::time::{Duration, Instant};

use ec_proto::msg::{ClipboardCaps, FileEntry};
use ec_proto::{MAX_CLIPBOARD_FILE, MAX_CLIPBOARD_FILES, MAX_CLIPBOARD_TEXT};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::{ClipContent, MAX_IMAGE_BYTES, OsClipboard};

#[cfg(feature = "session")]
mod hub;
#[cfg(feature = "session")]
mod session;
#[cfg(feature = "session")]
pub use hub::{ClipboardHub, ShowNotice};
#[cfg(feature = "session")]
pub use session::HostClip;

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Received batch directories kept when a newer batch or image replaces the clipboard.
#[cfg(feature = "session")]
const KEEP_BATCHES: usize = 2;

/// Delete the older batch directories under `incoming/clipboard`.
fn prune_batches(incoming: &Path) {
    #[cfg(feature = "session")]
    if ec_core::transfer::prune_clipboard_batches(incoming, KEEP_BATCHES).is_err() {
        tracing::debug!("clipboard batch pruning failed");
    }
    #[cfg(not(feature = "session"))]
    let _ = incoming;
}

struct LocalChange {
    revision: u64,
    content: Option<ClipContent>,
}

struct Write {
    revision: u64,
    content: ClipContent,
    _image_file: Option<TempImage>,
}

enum Command {
    Write(Write),
    Refresh(oneshot::Sender<Option<u64>>),
}

struct TempImage(PathBuf);

impl Drop for TempImage {
    fn drop(&mut self) {
        if std::fs::remove_file(&self.0).is_err() {
            tracing::debug!("clipboard image cleanup failed");
        }
    }
}

/// Owns the blocking OS clipboard on one thread. Dropping this handle stops polling.
pub struct Watcher {
    commands: thread_channel::Sender<Command>,
    changes: mpsc::UnboundedReceiver<LocalChange>,
    revision: Arc<AtomicU64>,
    seen_revision: u64,
}

impl Watcher {
    pub fn start(mut os: Box<dyn OsClipboard>) -> std::io::Result<Self> {
        let (commands, input) = thread_channel::channel::<Command>();
        let (local, changes) = mpsc::unbounded_channel();
        let revision = Arc::new(AtomicU64::new(0));
        let clock = revision.clone();
        std::thread::Builder::new().name("ec-clipboard".into()).spawn(move || {
            let mut poll = PollState::default();
            loop {
                poll.check(&mut *os, &clock, &local);
                match input.recv_timeout(POLL_INTERVAL) {
                    Ok(Command::Refresh(reply)) => {
                        let revision =
                            poll.check(&mut *os, &clock, &local).then(|| clock.load(Ordering::Acquire));
                        let _ = reply.send(revision);
                    }
                    Ok(Command::Write(write)) => {
                        // A local copy made between two ticks takes precedence over a queued write.
                        if poll.check(&mut *os, &clock, &local)
                            && write.revision == clock.load(Ordering::Acquire)
                        {
                            match os.write(&write.content) {
                                Ok(count) => {
                                    poll.count = Some(count);
                                    poll.last = Some(write.content.digest());
                                }
                                Err(_) => {
                                    tracing::warn!(kind = write.content.kind(), "clipboard write failed")
                                }
                            }
                        }
                    }
                    Err(thread_channel::RecvTimeoutError::Timeout) => {}
                    Err(thread_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
        Ok(Self { commands, changes, revision, seen_revision: 0 })
    }

    /// Receive a local copy or a clear. An outer `None` means the watcher stopped.
    pub async fn changed(&mut self) -> Option<Option<ClipContent>> {
        let change = self.changes.recv().await?;
        self.seen_revision = change.revision;
        Some(change.content)
    }

    /// Queue a write unless another local copy has occurred since the last observed change.
    pub fn write(&self, content: ClipContent) {
        self.queue_write(content, None);
    }

    fn queue_write(&self, content: ClipContent, image: Option<TempImage>) {
        let _ = self.commands.send(Command::Write(Write {
            revision: self.seen_revision,
            content,
            _image_file: image,
        }));
    }

    fn refresh(&self) -> oneshot::Receiver<Option<u64>> {
        let (reply, receive) = oneshot::channel();
        let _ = self.commands.send(Command::Refresh(reply));
        receive
    }

    fn current(&self) -> bool {
        self.seen_revision == self.revision.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct PollState {
    count: Option<u64>,
    /// The content we last wrote or reported; the same content is not reported twice in a row.
    last: Option<[u8; 32]>,
}

impl PollState {
    fn check(
        &mut self,
        os: &mut dyn OsClipboard,
        clock: &AtomicU64,
        changes: &mpsc::UnboundedSender<LocalChange>,
    ) -> bool {
        let Ok(count) = os.change_count() else { return false };
        if self.count == Some(count) {
            return true;
        }
        let Ok(snapshot) = os.read() else { return false };
        self.count = Some(count);
        let content = match snapshot {
            Some(snapshot) if snapshot.ours => return true,
            Some(snapshot) => {
                let digest = snapshot.content.digest();
                if self.last == Some(digest) {
                    return true;
                }
                self.last = Some(digest);
                supported(snapshot.content)
            }
            None => {
                self.last = None;
                None
            }
        };
        let revision = clock.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = changes.send(LocalChange { revision, content });
        true
    }
}

fn supported(content: ClipContent) -> Option<ClipContent> {
    match &content {
        ClipContent::Text(text) if text.len() > MAX_CLIPBOARD_TEXT => {
            tracing::debug!(bytes = text.len(), "clipboard text exceeds size limit");
            None
        }
        ClipContent::Image(png) if png.len() > MAX_IMAGE_BYTES => {
            tracing::debug!(bytes = png.len(), "clipboard image exceeds size limit");
            None
        }
        _ => Some(content),
    }
}

/// Outbound clipboard operations on an established station-to-host connection.
/// The station owns connection activation and calls `switch_to` after queuing it.
pub trait StationPeer: Clone + Send + 'static {
    fn send_text(&self, text: &str);
    fn fetch_files(&self, seq: u32) -> bool;
    fn send_image(&self, png: Vec<u8>) -> impl Future<Output = bool> + Send;
    fn send_files(&self, batch: u32, paths: Vec<PathBuf>) -> impl Future<Output = bool> + Send;
}

/// A notice for the station's UI or its OS notification helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: &'static str,
    pub body: String,
}

impl Notice {
    fn size(bytes: u64) -> Self {
        let gib = bytes as f64 / MAX_CLIPBOARD_FILE as f64;
        Self {
            title: "Clipboard",
            body: format!("Fișierele copiate au {gib:.2} GB, peste limita de 1 GB; nu au fost mutate."),
        }
    }

    fn folders(count: u32) -> Self {
        Self { title: "Clipboard", body: format!("Dosare copiate: {count}. Dosarele nu au fost mutate.") }
    }

    fn count() -> Self {
        Self {
            title: "Clipboard",
            body: format!("Au fost copiate peste {MAX_CLIPBOARD_FILES} de fișiere. Nu au fost mutate."),
        }
    }
}

fn batch_limit(count: usize, bytes: u64) -> Option<Notice> {
    if bytes > MAX_CLIPBOARD_FILE {
        Some(Notice::size(bytes))
    } else if count > MAX_CLIPBOARD_FILES {
        Some(Notice::count())
    } else {
        None
    }
}

struct Job(JoinHandle<()>);

impl Job {
    fn spawn(run: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(run))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum Latest<K> {
    Content(ClipContent),
    RemoteFiles {
        source: K,
        seq: u32,
        sizes: Vec<u64>,
        folders: u32,
        paths: Option<Vec<PathBuf>>,
        requested: Option<Instant>,
    },
}

/// The station's clipboard hub. `None` is the station's own desktop slot.
/// Call `poll_local` alongside network events on the station's Tokio runtime.
pub struct StationClip<K, P> {
    watcher: Watcher,
    peers: HashMap<K, P>,
    active: Option<K>,
    latest: Option<Latest<K>>,
    next_batch: u32,
    /// Slots that already received the current `latest` files (reset when `latest` changes).
    delivered: HashMap<Option<K>, Arc<AtomicBool>>,
    /// Slots that exchange text and images in both directions all the time, whichever slot is
    /// active (a host's extender connection). The value is the station slot of the same host:
    /// while that slot is active, the active slot's connection already carries the content.
    mirrored: HashMap<K, Option<K>>,
    /// What each connected host accepts; a host that has not said yet gets nothing.
    caps: HashMap<K, ClipboardCaps>,
    incoming: PathBuf,
    /// Uploads in flight, one per receiving slot.
    upload: HashMap<K, Job>,
    refresh: Option<oneshot::Receiver<Option<u64>>>,
    deferred_switch: bool,
    notices: mpsc::UnboundedSender<Notice>,
}

impl<K: Copy + Eq + Hash, P: StationPeer> StationClip<K, P> {
    pub fn new(
        clipboard: Box<dyn OsClipboard>,
        active: Option<K>,
        incoming: PathBuf,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<Notice>)> {
        let (notices, events) = mpsc::unbounded_channel();
        Ok((
            Self {
                watcher: Watcher::start(clipboard)?,
                peers: HashMap::new(),
                active,
                latest: None,
                next_batch: 0,
                delivered: HashMap::new(),
                mirrored: HashMap::new(),
                caps: HashMap::new(),
                incoming,
                upload: HashMap::new(),
                refresh: None,
                deferred_switch: false,
                notices,
            },
            events,
        ))
    }

    pub fn set_peer(&mut self, slot: K, peer: P) {
        self.peers.insert(slot, peer);
    }

    /// Make `slot` a mirrored slot: it exchanges text and images with this station in both
    /// directions all the time. `host_slot` is the station slot of the same host, if this device
    /// has one; while it is active, copies go out once, on its connection. Files never use a
    /// mirrored slot.
    pub fn set_mirrored(&mut self, slot: K, host_slot: Option<K>) {
        self.mirrored.insert(slot, host_slot);
    }

    /// Record what the host in `slot` advertised; text, images and files go only where accepted.
    pub fn set_caps(&mut self, slot: K, caps: ClipboardCaps) {
        let first = self.caps.insert(slot, caps).is_none();
        // What was copied before the host said what it accepts goes out now.
        if first && self.push_targets().contains(&slot) && self.refresh.is_none() && self.watcher.current() {
            self.push_to(slot);
        }
    }

    pub fn remove_peer(&mut self, slot: K) {
        self.peers.remove(&slot);
        self.mirrored.remove(&slot);
        self.peer_disconnected(slot);
    }

    pub fn peer_disconnected(&mut self, slot: K) {
        self.caps.remove(&slot);
        self.delivered.remove(&Some(slot));
        self.upload.remove(&slot);
        if matches!(&self.latest, Some(Latest::RemoteFiles { source, paths: None, .. }) if *source == slot) {
            self.set_latest(None);
        }
    }

    fn set_latest(&mut self, latest: Option<Latest<K>>) {
        self.latest = latest;
        self.delivered.clear();
    }

    /// Drive clipboard watching and switch routing. This future is cancel-safe in `select!`.
    pub async fn poll_local(&mut self) -> bool {
        let changed = if let Some(refresh) = &mut self.refresh {
            tokio::select! {
                biased;
                changed = self.watcher.changed() => changed,
                fresh = refresh => {
                    self.refresh = None;
                    if fresh.is_ok_and(|revision| revision.is_some()) {
                        self.deferred_switch = !self.watcher.current();
                        if !self.deferred_switch {
                            // A switch gives the new active slot the clipboard; mirrored slots
                            // already have it.
                            if let Some(slot) = self.active {
                                self.push_to(slot);
                            }
                            self.move_files();
                        }
                    }
                    return true;
                }
            }
        } else {
            self.watcher.changed().await
        };
        let Some(content) = changed else { return false };
        self.upload.clear();
        self.set_latest(content.map(Latest::Content));
        if self.refresh.is_none() && self.watcher.current() {
            self.push_text_or_image();
            if std::mem::take(&mut self.deferred_switch) {
                self.move_files();
            }
        }
        true
    }

    pub fn switch_to(&mut self, slot: Option<K>) {
        if self.active == slot {
            return;
        }
        // Only the uploads to the slot that was left stop; a mirrored slot keeps its own.
        if let Some(left) = self.active {
            self.upload.remove(&left);
        }
        self.active = slot;
        self.deferred_switch = false;
        // Sample the OS after a switch request without blocking the station's switch.
        self.refresh = Some(self.watcher.refresh());
    }

    pub fn receive_content(&mut self, slot: K, content: ClipContent) {
        self.receive(slot, content, None);
    }

    /// Whether text and images from `slot` go onto the local clipboard.
    fn accepts(&self, slot: K) -> bool {
        self.active == Some(slot)
            || self.mirrored.get(&slot).is_some_and(|&host| host.is_none() || self.active != host)
    }

    fn receive(&mut self, slot: K, content: ClipContent, image: Option<TempImage>) {
        if self.accepts(slot)
            && self.watcher.current()
            && let Some(content) = supported(content)
            // What this clipboard already holds (an echo of its own copy) is not written again.
            && !matches!(&self.latest, Some(Latest::Content(latest)) if *latest == content)
        {
            self.supersede_switch();
            self.upload.clear();
            self.watcher.queue_write(content.clone(), image);
            if matches!(content, ClipContent::Image(_)) {
                prune_batches(&self.incoming);
            }
            self.set_latest(Some(Latest::Content(content)));
        }
    }

    pub fn announce_files(&mut self, slot: K, seq: u32, files: &[FileEntry], folders: u32) {
        if self.active != Some(slot) || !self.watcher.current() {
            return;
        }
        self.supersede_switch();
        self.upload.clear();
        self.set_latest(Some(Latest::RemoteFiles {
            source: slot,
            seq,
            sizes: files.iter().map(|file| file.size).collect(),
            folders,
            paths: None,
            requested: None,
        }));
    }

    /// A fetched batch can arrive from an inactive slot. Only the current request can satisfy it.
    pub fn receive_batch(&mut self, slot: K, batch: u32, files: Vec<(PathBuf, u64)>) {
        if !self.watcher.current() {
            return;
        }
        if let Some(Latest::RemoteFiles { source, seq, sizes, paths, requested, .. }) = &mut self.latest
            && *source == slot
            && *seq == batch
            && requested.is_some()
        {
            *requested = None;
            // The host sent the files as they are now (a document may have been saved since the
            // copy); the transfer already enforced the limits, so only the count must match.
            if sizes.len() == files.len() {
                *paths = Some(files.into_iter().map(|(path, _)| path).collect());
                if self.refresh.is_none() {
                    self.move_files();
                }
            }
        }
    }

    fn supersede_switch(&mut self) {
        self.refresh = None;
        self.deferred_switch = false;
    }

    /// The slots a local text or image copy goes to: the active one and every mirrored one that
    /// is not the active host's own extender connection.
    fn push_targets(&self) -> Vec<K> {
        let active = self.active;
        let mirrored = self
            .mirrored
            .iter()
            .filter(|&(&slot, &host)| active != Some(slot) && (host.is_none() || active != host))
            .map(|(&slot, _)| slot);
        active.into_iter().chain(mirrored).collect()
    }

    fn push_text_or_image(&mut self) {
        for slot in self.push_targets() {
            self.push_to(slot);
        }
    }

    fn push_to(&mut self, slot: K) {
        let Some(peer) = self.peers.get(&slot) else { return };
        let Some(caps) = self.caps.get(&slot) else { return };
        match &self.latest {
            Some(Latest::Content(ClipContent::Text(text))) if caps.text => peer.send_text(text),
            Some(Latest::Content(ClipContent::Image(png))) if caps.image => {
                let (peer, png) = (peer.clone(), png.clone());
                self.upload.insert(
                    slot,
                    Job::spawn(async move {
                        if !peer.send_image(png).await {
                            tracing::debug!("clipboard image send failed");
                        }
                    }),
                );
            }
            _ => {}
        }
    }

    fn move_files(&mut self) {
        if self.delivered.get(&self.active).is_some_and(|sent| sent.load(Ordering::Acquire)) {
            return;
        }
        if let Some(slot) = self.active
            && !self.caps.get(&slot).is_some_and(|caps| caps.files)
        {
            return;
        }
        if let Some(Latest::RemoteFiles { source, sizes, folders, .. }) = &mut self.latest
            && self.active != Some(*source)
        {
            if *folders != 0 {
                let _ = self.notices.send(Notice::folders(std::mem::take(folders)));
            }
            let total = sizes.iter().fold(0u64, |sum, &size| sum.saturating_add(size));
            if let Some(notice) = batch_limit(sizes.len(), total) {
                let _ = self.notices.send(notice);
                self.set_latest(None);
                return;
            }
            if sizes.is_empty() {
                return;
            }
        }
        let (paths, local_copy) = match &mut self.latest {
            Some(Latest::Content(ClipContent::Files(paths))) => (paths.clone(), true),
            Some(Latest::RemoteFiles { source, .. }) if self.active == Some(*source) => return,
            Some(Latest::RemoteFiles { paths: Some(paths), .. }) => (paths.clone(), false),
            Some(Latest::RemoteFiles { source, seq, requested, .. }) => {
                if !requested.is_some_and(|when| when.elapsed() < FETCH_TIMEOUT)
                    && self.peers.get(source).is_some_and(|peer| peer.fetch_files(*seq))
                {
                    *requested = Some(Instant::now());
                }
                return;
            }
            _ => return,
        };
        let Some(slot) = self.active else {
            if !local_copy {
                self.watcher.write(ClipContent::Files(paths));
                prune_batches(&self.incoming);
                self.delivered.insert(None, Arc::new(AtomicBool::new(true)));
            }
            return;
        };
        let Some(peer) = self.peers.get(&slot).cloned() else { return };
        self.next_batch = self.next_batch.wrapping_add(1);
        let batch = self.next_batch;
        let notices = self.notices.clone();
        let sent = Arc::new(AtomicBool::new(false));
        self.delivered.insert(Some(slot), sent.clone());
        self.upload.insert(
            slot,
            Job::spawn(async move {
                let paths = if local_copy {
                    let Some(inspected) = inspect_paths(paths).await else { return };
                    if inspected.folders != 0 {
                        let _ = notices.send(Notice::folders(inspected.folders));
                    }
                    if let Some(notice) = batch_limit(inspected.files.len(), inspected.total) {
                        let _ = notices.send(notice);
                        // Handled for this host: no new notice on every later switch.
                        sent.store(true, Ordering::Release);
                        return;
                    }
                    inspected.files.into_iter().map(|(path, _)| path).collect()
                } else {
                    paths
                };
                if paths.is_empty() || peer.send_files(batch, paths).await {
                    sent.store(true, Ordering::Release);
                } else {
                    tracing::debug!("clipboard batch send failed");
                }
            }),
        );
    }
}

struct Inspected {
    files: Vec<(PathBuf, u64)>,
    folders: u32,
    total: u64,
}

async fn inspect_paths(paths: Vec<PathBuf>) -> Option<Inspected> {
    let mut inspected = Inspected { files: Vec::new(), folders: 0, total: 0 };
    for path in paths {
        let Ok(metadata) = tokio::fs::metadata(&path).await else {
            tracing::debug!("clipboard path is unavailable");
            return None;
        };
        if metadata.is_dir() {
            inspected.folders = inspected.folders.saturating_add(1);
        } else if metadata.is_file() {
            let size = metadata.len();
            inspected.total = inspected.total.saturating_add(size);
            inspected.files.push((path, size));
        }
    }
    Some(inspected)
}

#[cfg(feature = "session")]
async fn read_image(image: &TempImage) -> Option<ClipContent> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(&image.0).await.ok()?;
    let mut png = Vec::new();
    file.take(MAX_IMAGE_BYTES as u64 + 1).read_to_end(&mut png).await.ok()?;
    supported(ClipContent::Image(png))
}

#[cfg(test)]
mod tests;
