//! Clipboard files and images: one bidirectional QUIC stream per transfer.
//!
//! Sender -> `TransferOffer`, receiver -> `TransferReply::Accept|Reject`,
//! sender -> exactly `size` raw bytes + 32-byte SHA-256, receiver ->
//! `TransferReply::Done|Failed`. Transfers run at the lowest stream priority
//! so input and control are never queued behind file data.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use ec_proto::msg::{FileEntry, Message, TransferKind, TransferOffer, TransferReply};
use ec_proto::{MAX_CLIPBOARD_FILE, MAX_CLIPBOARD_FILES};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::transport::priority;
use crate::wire::{read_known, write_msg};
use crate::{Error, Result};

const CHUNK: usize = 256 * 1024;
static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub enum Source {
    Path(PathBuf),
    Bytes(Vec<u8>),
}

#[derive(Clone)]
pub struct Outgoing {
    pub kind: TransferKind,
    pub name: String,
    pub mime: String,
    pub source: Source,
}

#[derive(Debug, Clone)]
pub struct SentInfo {
    pub size: u64,
    pub elapsed: Duration,
}

#[derive(Clone)]
pub struct ReceivedFile {
    pub path: PathBuf,
    pub kind: TransferKind,
    pub mime: String,
    pub size: u64,
    pub elapsed: Duration,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(_) => f.write_str("Path(..)"),
            Self::Bytes(bytes) => f.debug_tuple("Bytes").field(&bytes.len()).finish(),
        }
    }
}

impl fmt::Debug for Outgoing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outgoing")
            .field("kind", &self.kind)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for ReceivedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReceivedFile")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .field("elapsed", &self.elapsed)
            .finish_non_exhaustive()
    }
}

pub(crate) fn clipboard_announcement(seq: u32, files: Vec<FileEntry>, folders: u32) -> Result<Message> {
    if files.len() > MAX_CLIPBOARD_FILES
        || files.iter().any(|entry| sanitize_name(&entry.name).as_deref() != Some(entry.name.as_str()))
    {
        return Err(Error::Protocol("invalid clipboard file announcement".into()));
    }
    Ok(Message::ClipboardFiles { seq, files, folders })
}

/// Keep only a plain file name: no directories, no `..`, no characters that
/// are invalid on Windows, no control characters, and at most `MAX_NAME_BYTES`
/// bytes (file systems limit names to 255 bytes; this leaves room for " (n)").
pub fn sanitize_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let cleaned = cleaned.trim_start().trim_end_matches([' ', '.']);
    let cleaned = truncate_name(cleaned);
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '.') { None } else { Some(cleaned) }
}

const MAX_NAME_BYTES: usize = 200;

/// Shorten to `MAX_NAME_BYTES` on a character boundary, keeping a short extension.
fn truncate_name(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && e.len() <= 16 => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut cut = MAX_NAME_BYTES - ext.len();
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", stem[..cut].trim_end_matches([' ', '.']))
}

/// Send one file or image over a new stream.
pub async fn send(conn: &quinn::Connection, out: Outgoing) -> Result<SentInfo> {
    if matches!(out.kind, TransferKind::ClipboardFile { .. }) {
        return Err(Error::Protocol("clipboard files require the batch send API".into()));
    }
    let size = match &out.source {
        Source::Path(p) => tokio::fs::metadata(p).await?.len(),
        Source::Bytes(b) => b.len() as u64,
    };
    if size > MAX_CLIPBOARD_FILE {
        return Err(Error::Protocol(format!("file is {size} bytes; the limit is {MAX_CLIPBOARD_FILE}")));
    }
    let source = match out.source {
        Source::Bytes(bytes) => OpenSource::Bytes(bytes),
        Source::Path(path) => OpenSource::File(tokio::fs::File::open(path).await?),
    };
    send_item(conn, out.kind, out.name, out.mime, size, source).await
}

/// Size of one paced write. Small enough that the pacing is smooth (64 KiB is
/// ~10 ms at the starting rate), large enough to keep per-chunk overhead low.
const SEND_CHUNK: usize = 64 * 1024;
/// Extra queueing delay (RTT above the lowest RTT seen) the upload may add.
/// 10 ms is invisible to input and video but still lets the upload fill an
/// otherwise idle link; a bulk stream that ignores delay (cubic) instead fills
/// the bottleneck queue and makes the video's ACKs wait behind file data.
const TARGET_QUEUE_DELAY: Duration = Duration::from_millis(10);
/// Starting send rate, 50 Mbit/s in bytes per second.
const START_RATE: f64 = 50_000_000.0 / 8.0;
/// Lowest rate the controller backs off to, 2 Mbit/s in bytes per second.
const MIN_RATE: f64 = 2_000_000.0 / 8.0;
/// Additive increase while below the delay target: +1 Gbit/s every second. It
/// reaches a typical LAN bottleneck in a fraction of a second, and a 1 GiB
/// transfer on an idle loopback in a few seconds.
const RATE_GAIN_PER_SEC: f64 = 1_000_000_000.0 / 8.0;
/// Multiplicative decrease when the delay is above the target.
const RATE_CUT: f64 = 0.5;
/// Sleeping shorter than this is not worth a timer tick (tokio rounds up to
/// 1 ms); the sender runs slightly ahead and sleeps once the debt is larger.
const MIN_SLEEP: Duration = Duration::from_millis(2);

/// LEDBAT-style send-rate controller (RFC 6817, applied to a rate instead of
/// a window). It is a pure state machine: callers pass in the RTT and the
/// clock, so it can be tested without timing.
struct RateController {
    /// Lowest RTT seen: our estimate of the path without any queue.
    base_rtt: Duration,
    /// Current send rate in bytes per second.
    rate: f64,
    last_update: Instant,
    last_cut: Option<Instant>,
}

impl RateController {
    fn new(rtt: Duration, now: Instant) -> Self {
        Self { base_rtt: rtt, rate: START_RATE, last_update: now, last_cut: None }
    }

    /// Feed one RTT sample taken at `now`.
    fn on_rtt(&mut self, rtt: Duration, now: Instant) {
        self.base_rtt = self.base_rtt.min(rtt);
        let dt = now.saturating_duration_since(self.last_update);
        self.last_update = now;
        if rtt.saturating_sub(self.base_rtt) < TARGET_QUEUE_DELAY {
            self.rate += RATE_GAIN_PER_SEC * dt.as_secs_f64();
        } else if self.last_cut.is_none_or(|cut| now.saturating_duration_since(cut) >= rtt) {
            // At most one cut per RTT: the RTT estimate lags behind the rate
            // change, so cutting on every sample would overshoot downwards.
            self.rate = (self.rate * RATE_CUT).max(MIN_RATE);
            self.last_cut = Some(now);
        }
    }

    fn rate(&self) -> f64 {
        self.rate
    }
}

/// Spaces writes so the stream follows `RateController`'s rate.
struct Pacer {
    control: RateController,
    /// When the next chunk may be written.
    next: Instant,
}

impl Pacer {
    fn new(rtt: Duration, now: Instant) -> Self {
        Self { control: RateController::new(rtt, now), next: now }
    }

    /// Call before writing `len` bytes with the connection's current RTT.
    async fn wait(&mut self, rtt: Duration, len: usize) {
        let now = Instant::now();
        self.control.on_rtt(rtt, now);
        // Time spent blocked (disk, flow control) is not credit to burst later.
        self.next = self.next.max(now);
        let wait = self.next.saturating_duration_since(now);
        self.next += Duration::from_secs_f64(len as f64 / self.control.rate());
        if wait >= MIN_SLEEP {
            tokio::time::sleep(wait).await;
        }
    }
}

enum OpenSource {
    Bytes(Vec<u8>),
    File(tokio::fs::File),
}

/// Preflight the whole batch before opening a stream, then open one file at a time
/// so a batch does not consume a descriptor per file for the duration of the move.
pub(crate) async fn send_clipboard_batch(
    conn: &quinn::Connection,
    batch: u32,
    paths: Vec<PathBuf>,
) -> Result<()> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES {
        return Err(Error::Protocol("invalid clipboard batch count".into()));
    }
    let count = paths.len() as u32;
    let mut total = 0u64;
    let mut items = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| sanitize_name(&name.to_string_lossy()))
            .ok_or_else(|| Error::Protocol("invalid clipboard file name".into()))?;
        if !tokio::fs::metadata(&path).await?.is_file() {
            return Err(Error::Protocol("clipboard entry is not a regular file".into()));
        }
        let file = tokio::fs::File::open(&path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(Error::Protocol("clipboard entry is not a regular file".into()));
        }
        let size = metadata.len();
        total = total.saturating_add(size);
        if total > MAX_CLIPBOARD_FILE {
            return Err(Error::Protocol(format!(
                "clipboard batch is {total} bytes; the limit is {MAX_CLIPBOARD_FILE}"
            )));
        }
        items.push((name, size, path));
    }
    for (index, (name, size, path)) in items.into_iter().enumerate() {
        let file = tokio::fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() || metadata.len() != size {
            return Err(Error::Protocol("clipboard file changed after preflight".into()));
        }
        let kind = TransferKind::ClipboardFile { batch, index: index as u32, count };
        send_item(conn, kind, name, "application/octet-stream".into(), size, OpenSource::File(file)).await?;
    }
    Ok(())
}

async fn send_item(
    conn: &quinn::Connection,
    kind: TransferKind,
    name: String,
    mime: String,
    size: u64,
    source: OpenSource,
) -> Result<SentInfo> {
    let start = Instant::now();
    let (mut tx, mut rx) = conn.open_bi().await?;
    let _ = tx.set_priority(priority::TRANSFER);
    let offer = TransferOffer { kind, name, mime, size };
    write_msg(&mut tx, &Message::TransferOffer(offer)).await?;
    match read_known(&mut rx).await? {
        Some(Ok(Message::TransferReply(TransferReply::Accept))) => {}
        Some(Ok(Message::TransferReply(TransferReply::Reject { .. }))) => {
            return Err(Error::Protocol("transfer rejected by peer".into()));
        }
        _ => return Err(Error::Protocol("unexpected reply to transfer offer".into())),
    }
    let mut hasher = Sha256::new();
    let mut pacer = Pacer::new(conn.rtt(), Instant::now());
    match source {
        OpenSource::Bytes(b) => {
            for chunk in b.chunks(SEND_CHUNK) {
                pacer.wait(conn.rtt(), chunk.len()).await;
                hasher.update(chunk);
                tx.write_all(chunk).await.map_err(crate::wire::WireError::from)?;
            }
        }
        OpenSource::File(mut f) => {
            let mut buf = vec![0u8; SEND_CHUNK];
            let mut left = size;
            while left > 0 {
                let n = f.read(&mut buf[..SEND_CHUNK.min(left as usize)]).await?;
                if n == 0 {
                    return Err(Error::Protocol("file shrank while sending".into()));
                }
                pacer.wait(conn.rtt(), n).await;
                hasher.update(&buf[..n]);
                tx.write_all(&buf[..n]).await.map_err(crate::wire::WireError::from)?;
                left -= n as u64;
            }
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    tx.write_all(&digest).await.map_err(crate::wire::WireError::from)?;
    let _ = tx.finish();
    match read_known(&mut rx).await? {
        Some(Ok(Message::TransferReply(TransferReply::Done))) => {
            Ok(SentInfo { size, elapsed: start.elapsed() })
        }
        Some(Ok(Message::TransferReply(TransferReply::Failed { .. }))) => {
            Err(Error::Protocol("transfer failed at peer".into()))
        }
        _ => Err(Error::Protocol("unexpected end of transfer".into())),
    }
}

const BATCH_PREFIX: &str = "ec-batch-";
const BATCH_RANDOM_LEN: usize = 12;
const BATCH_MARKER: &str = ".ec-clipboard-batch";
const BATCH_MARKER_CONTENT: &[u8] = b"ecran-comun clipboard batch v1\n";
const BATCH_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_PENDING_BATCHES: usize = 8;
const BATCH_IDLE: Duration = Duration::from_secs(60);

struct PendingBatch {
    dir: tempfile::TempDir,
    count: u32,
    total: u64,
    files: Vec<ReceivedFile>,
    busy: bool,
    touched: Instant,
}

pub(crate) enum Received {
    File(ReceivedFile),
    Batch { batch: u32, files: Vec<ReceivedFile> },
}

pub(crate) async fn receive_loop(
    conn: quinn::Connection,
    dir: PathBuf,
    limit: u64,
    batches_supported: bool,
    clipboard: bool,
    received: impl Fn(Received) + Send + Sync + 'static,
) {
    let receiver = Arc::new(Receiver::default());
    let received = Arc::new(received);
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            stream = conn.accept_bi() => {
                let Ok((tx, rx)) = stream else { break };
                let dir = dir.clone();
                let receiver = receiver.clone();
                let received = received.clone();
                tasks.spawn(async move {
                    match receiver.receive(tx, rx, &dir, limit, batches_supported, clipboard).await {
                        Ok(Some(item)) => received(item),
                        Ok(None) => {}
                        Err(_) => tracing::debug!("incoming transfer failed"),
                    }
                });
            }
        }
    }
}

/// Receive a single legacy file or image into `dir`.
pub async fn receive(
    tx: quinn::SendStream,
    rx: quinn::RecvStream,
    dir: &Path,
    max_size: u64,
) -> Result<ReceivedFile> {
    match Receiver::default().receive(tx, rx, dir, max_size, false, true).await? {
        Some(Received::File(file)) => Ok(file),
        _ => Err(Error::Protocol("expected a single transfer".into())),
    }
}

/// Created per connection: identical wire batch IDs from two peers never share a directory.
#[derive(Default)]
struct Receiver {
    batches: Mutex<HashMap<u32, PendingBatch>>,
}

impl Receiver {
    async fn receive(
        &self,
        mut tx: quinn::SendStream,
        mut rx: quinn::RecvStream,
        dir: &Path,
        max_size: u64,
        batches_supported: bool,
        clipboard: bool,
    ) -> Result<Option<Received>> {
        let start = Instant::now();
        let _ = tx.set_priority(priority::TRANSFER);
        let offer = match tokio::time::timeout(Duration::from_secs(10), read_known(&mut rx)).await {
            Ok(Ok(Some(Ok(Message::TransferOffer(o))))) => o,
            _ => return Err(Error::Protocol("expected a transfer offer".into())),
        };
        if !clipboard && !matches!(offer.kind, TransferKind::File) {
            reject(&mut tx, "clipboard is off").await;
            return Err(Error::Protocol("clipboard transfer refused".into()));
        }
        let TransferKind::ClipboardFile { batch, index, count } = offer.kind else {
            return receive_item(tx, rx, dir, max_size, start, offer).await.map(|f| Some(Received::File(f)));
        };
        let batch_dir = if batches_supported {
            self.reserve(dir, batch, index, count, offer.size, max_size).await
        } else {
            Err(Error::Protocol("clipboard batches are unavailable".into()))
        };
        let batch_dir = match batch_dir {
            Ok(path) => path,
            Err(error) => {
                reject(&mut tx, "clipboard batch refused").await;
                return Err(error);
            }
        };
        let result = store_item(&mut tx, rx, &batch_dir, max_size, start, offer).await;
        let mut batches = self.batches.lock().await;
        let pending = batches.get_mut(&batch).expect("reserved batch");
        let file = match result {
            Ok(file) => file,
            Err(error) => {
                batches.remove(&batch);
                return Err(error);
            }
        };
        pending.files.push(file);
        pending.busy = false;
        pending.touched = Instant::now();
        let complete =
            (pending.files.len() == count as usize).then(|| batches.remove(&batch).expect("completed batch"));
        drop(batches);
        acknowledge(&mut tx).await?;
        Ok(complete.map(|pending| {
            let _ = pending.dir.keep();
            Received::Batch { batch, files: pending.files }
        }))
    }

    async fn reserve(
        &self,
        incoming: &Path,
        batch: u32,
        index: u32,
        count: u32,
        size: u64,
        max_size: u64,
    ) -> Result<PathBuf> {
        let mut batches = self.batches.lock().await;
        let limit = max_size.min(MAX_CLIPBOARD_FILE);
        if count == 0 || count as usize > MAX_CLIPBOARD_FILES || index >= count || size > limit {
            return Err(Error::Protocol("invalid clipboard batch offer".into()));
        }
        batches.retain(|_, pending| pending.busy || pending.touched.elapsed() < BATCH_IDLE);
        if index == 0 && !batches.contains_key(&batch) {
            if batches.len() >= MAX_PENDING_BATCHES {
                let stale = batches
                    .iter()
                    .filter(|(_, pending)| !pending.busy)
                    .min_by_key(|(_, pending)| pending.touched)
                    .map(|(&batch, _)| batch);
                if let Some(stale) = stale {
                    batches.remove(&stale);
                } else {
                    return Err(Error::Protocol("too many pending clipboard batches".into()));
                }
            }
            let root = incoming.join("clipboard");
            std::fs::create_dir_all(&root)?;
            if !std::fs::symlink_metadata(&root)?.is_dir() {
                return Err(Error::Protocol("clipboard batch storage is not a directory".into()));
            }
            let dir = tempfile::Builder::new()
                .prefix(BATCH_PREFIX)
                .rand_bytes(BATCH_RANDOM_LEN)
                .tempdir_in(root)?;
            std::fs::write(dir.path().join(BATCH_MARKER), BATCH_MARKER_CONTENT)?;
            batches.insert(
                batch,
                PendingBatch {
                    dir,
                    count,
                    total: 0,
                    files: Vec::new(),
                    busy: false,
                    touched: Instant::now(),
                },
            );
        }
        let pending =
            batches.get_mut(&batch).ok_or_else(|| Error::Protocol("unknown clipboard batch".into()))?;
        if pending.busy || pending.count != count || pending.files.len() != index as usize {
            return Err(Error::Protocol("out-of-order clipboard batch offer".into()));
        }
        if size > limit - pending.total {
            batches.remove(&batch);
            return Err(Error::Protocol("clipboard batch over the size limit".into()));
        }
        pending.total += size;
        pending.busy = true;
        Ok(pending.dir.path().to_owned())
    }
}

async fn reject(tx: &mut quinn::SendStream, reason: &str) {
    let _ = write_msg(tx, &Message::TransferReply(TransferReply::Reject { reason: reason.into() })).await;
    let _ = tx.finish();
}

/// Batch directories this program created in `incoming/clipboard`, with their modification time.
/// Unrelated entries and symlinks are left out.
fn owned_batches(incoming: &Path) -> std::io::Result<Vec<(PathBuf, SystemTime)>> {
    let root = incoming.join("clipboard");
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if !meta.is_dir() => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let mut batches = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name.to_str().and_then(|name| name.strip_prefix(BATCH_PREFIX)).is_some_and(|suffix| {
            suffix.len() == BATCH_RANDOM_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
        });
        if ours && entry.file_type()?.is_dir() {
            let marker = entry.path().join(BATCH_MARKER);
            if std::fs::symlink_metadata(&marker)
                .is_ok_and(|meta| meta.is_file() && meta.len() == BATCH_MARKER_CONTENT.len() as u64)
                && std::fs::read(marker).is_ok_and(|content| content == BATCH_MARKER_CONTENT)
            {
                batches.push((entry.path(), entry.metadata()?.modified()?));
            }
        }
    }
    Ok(batches)
}

/// Delete old batch directories, leaving unrelated files and symlinks alone.
pub fn cleanup_clipboard_batches(incoming: &Path) -> std::io::Result<()> {
    let now = SystemTime::now();
    for (path, modified) in owned_batches(incoming)? {
        if now.duration_since(modified).is_ok_and(|age| age > BATCH_TTL) {
            std::fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

/// Delete all but the `keep` newest batch directories, leaving unrelated files and symlinks alone.
pub fn prune_clipboard_batches(incoming: &Path, keep: usize) -> std::io::Result<()> {
    let mut batches = owned_batches(incoming)?;
    batches.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));
    for (path, _) in batches.into_iter().skip(keep) {
        std::fs::remove_dir_all(path)?;
    }
    Ok(())
}

async fn receive_item(
    mut tx: quinn::SendStream,
    rx: quinn::RecvStream,
    dir: &Path,
    max_size: u64,
    start: Instant,
    offer: TransferOffer,
) -> Result<ReceivedFile> {
    let file = store_item(&mut tx, rx, dir, max_size, start, offer).await?;
    acknowledge(&mut tx).await?;
    Ok(file)
}

async fn acknowledge(tx: &mut quinn::SendStream) -> Result<()> {
    write_msg(tx, &Message::TransferReply(TransferReply::Done)).await?;
    let _ = tx.finish();
    Ok(())
}

async fn store_item(
    tx: &mut quinn::SendStream,
    mut rx: quinn::RecvStream,
    dir: &Path,
    max_size: u64,
    start: Instant,
    offer: TransferOffer,
) -> Result<ReceivedFile> {
    let reject = |reason: String| Message::TransferReply(TransferReply::Reject { reason });
    let limit = max_size.min(MAX_CLIPBOARD_FILE);
    if offer.size > limit {
        write_msg(tx, &reject(format!("{} bytes is over the {limit} byte limit", offer.size))).await?;
        let _ = tx.finish();
        return Err(Error::Protocol("offer over the size limit".into()));
    }
    let Some(name) = sanitize_name(&offer.name) else {
        write_msg(tx, &reject("invalid file name".into())).await?;
        let _ = tx.finish();
        return Err(Error::Protocol("invalid file name".into()));
    };
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(format!(
        ".incoming-{}-{}.part",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut f = tokio::fs::File::create(&tmp).await?;
    let result: Result<()> = async {
        write_msg(tx, &Message::TransferReply(TransferReply::Accept)).await?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; CHUNK];
        let mut left = offer.size;
        while left > 0 {
            let want = CHUNK.min(left as usize);
            let n = tokio::time::timeout(BATCH_IDLE, rx.read(&mut buf[..want]))
                .await
                .map_err(|_| Error::Timeout("transfer data"))?
                .map_err(crate::wire::WireError::from)?
                .ok_or(crate::wire::WireError::Truncated)?;
            hasher.update(&buf[..n]);
            f.write_all(&buf[..n]).await?;
            left -= n as u64;
        }
        let mut digest = [0u8; 32];
        tokio::time::timeout(BATCH_IDLE, rx.read_exact(&mut digest))
            .await
            .map_err(|_| Error::Timeout("transfer digest"))?
            .map_err(|_| crate::wire::WireError::Truncated)?;
        f.flush().await?;
        if <[u8; 32]>::from(hasher.finalize()) != digest {
            return Err(Error::Protocol("SHA-256 mismatch".into()));
        }
        Ok(())
    }
    .await;
    drop(f);
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        let _ = write_msg(
            tx,
            &Message::TransferReply(TransferReply::Failed { reason: "could not store transfer".into() }),
        )
        .await;
        let _ = tx.finish();
        return Err(e);
    }
    let path = match claim_path(dir, &name).await {
        Ok(path) => path,
        Err(error) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(error.into());
        }
    };
    // Replaces the empty placeholder we just created.
    if let Err(e) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        let _ = tokio::fs::remove_file(&path).await;
        return Err(e.into());
    }
    Ok(ReceivedFile { path, kind: offer.kind, mime: offer.mime, size: offer.size, elapsed: start.elapsed() })
}

/// Reserve a free name in `dir` by creating it (`create_new` is atomic), so two
/// transfers with the same name finishing together cannot overwrite each other.
async fn claim_path(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 0u32.. {
        let p = if i == 0 { dir.join(name) } else { dir.join(format!("{stem} ({i}){ext}")) };
        match tokio::fs::OpenOptions::new().write(true).create_new(true).open(&p).await {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::{MIN_RATE, RateController, START_RATE, TARGET_QUEUE_DELAY, sanitize_name};
    use std::time::{Duration, Instant};

    const BASE: Duration = Duration::from_millis(5);

    #[test]
    fn rate_grows_while_queueing_delay_is_low() {
        let t0 = Instant::now();
        let mut c = RateController::new(BASE, t0);
        c.on_rtt(BASE + TARGET_QUEUE_DELAY / 2, t0 + Duration::from_millis(100));
        let first = c.rate();
        assert!(first > START_RATE);
        c.on_rtt(BASE, t0 + Duration::from_millis(200));
        assert!(c.rate() > first);
    }

    #[test]
    fn rate_halves_at_most_once_per_rtt_when_delay_is_high() {
        let t0 = Instant::now();
        let mut c = RateController::new(BASE, t0);
        let high = BASE + TARGET_QUEUE_DELAY * 3;
        c.on_rtt(high, t0);
        assert_eq!(c.rate(), START_RATE / 2.0);
        // Same RTT window: no second cut.
        c.on_rtt(high, t0 + high / 2);
        assert_eq!(c.rate(), START_RATE / 2.0);
        // A full RTT later: cut again.
        c.on_rtt(high, t0 + high);
        assert_eq!(c.rate(), START_RATE / 4.0);
    }

    #[test]
    fn rate_respects_the_floor_and_base_rtt_tracks_the_minimum() {
        let t0 = Instant::now();
        let mut c = RateController::new(BASE, t0);
        let high = BASE + TARGET_QUEUE_DELAY * 3;
        for i in 0..40 {
            c.on_rtt(high, t0 + high * i);
        }
        assert_eq!(c.rate(), MIN_RATE);
        // A lower RTT lowers the base, so the old RTT now counts as queueing.
        c.on_rtt(BASE / 2, t0 + Duration::from_secs(10));
        assert_eq!(c.base_rtt, BASE / 2);
    }

    #[cfg(unix)]
    #[test]
    fn startup_cleanup_removes_only_old_owned_batches() {
        use super::{BATCH_MARKER, BATCH_MARKER_CONTENT, BATCH_TTL, cleanup_clipboard_batches};
        use std::fs::{self, File, FileTimes};
        use std::time::{Duration, SystemTime};

        let incoming = tempfile::tempdir().unwrap();
        let root = incoming.path().join("clipboard");
        let old = root.join("ec-batch-000000000000");
        let foreign = root.join("ec-batch-111111111111");
        let fresh = root.join("ec-batch-222222222222");
        for path in [&old, &foreign, &fresh] {
            assert!(fs::create_dir_all(path).is_ok());
        }
        for path in [&old, &fresh] {
            assert!(fs::write(path.join(BATCH_MARKER), BATCH_MARKER_CONTENT).is_ok());
        }
        let past = SystemTime::now() - (BATCH_TTL + Duration::from_secs(60));
        for path in [&old, &foreign] {
            let times = FileTimes::new().set_modified(past);
            assert!(File::open(path).and_then(|file| file.set_times(times)).is_ok());
        }
        assert!(cleanup_clipboard_batches(incoming.path()).is_ok());
        assert!(!old.exists());
        assert!(foreign.is_dir() && fresh.is_dir());
    }

    #[test]
    fn pruning_keeps_the_newest_owned_batches_only() {
        use super::{BATCH_MARKER, BATCH_MARKER_CONTENT, prune_clipboard_batches};
        use std::fs::{self, File, FileTimes};
        use std::time::{Duration, SystemTime};

        let incoming = tempfile::tempdir().unwrap();
        let root = incoming.path().join("clipboard");
        let batches: Vec<_> = (0..4).map(|i| root.join(format!("ec-batch-00000000000{i}"))).collect();
        let foreign = root.join("ec-batch-111111111111");
        for path in batches.iter().chain([&foreign]) {
            assert!(fs::create_dir_all(path).is_ok());
        }
        let now = SystemTime::now();
        for (i, path) in batches.iter().enumerate() {
            assert!(fs::write(path.join(BATCH_MARKER), BATCH_MARKER_CONTENT).is_ok());
            let times = FileTimes::new().set_modified(now - Duration::from_secs(100 - i as u64 * 10));
            assert!(File::open(path).and_then(|file| file.set_times(times)).is_ok());
        }
        assert!(prune_clipboard_batches(incoming.path(), 2).is_ok());
        assert!(!batches[0].exists() && !batches[1].exists());
        assert!(batches[2].is_dir() && batches[3].is_dir() && foreign.is_dir());
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_name("C:\\Users\\x\\raport.pdf").as_deref(), Some("raport.pdf"));
        assert_eq!(sanitize_name("a<b>:c?.txt").as_deref(), Some("abc.txt"));
        assert_eq!(sanitize_name(".."), None);
        assert_eq!(sanitize_name("dir/"), None);
        assert_eq!(sanitize_name("  "), None);
        assert_eq!(sanitize_name("ok.").as_deref(), Some("ok"));
        assert_eq!(sanitize_name("foo. .").as_deref(), Some("foo"));
        // Room for " (NNN)" within the common 255-byte file name limit, counted in bytes.
        let long = sanitize_name(&"界".repeat(200)).unwrap();
        assert!(long.len() <= 240, "{} bytes", long.len());
        let pdf = sanitize_name(&format!("{}.pdf", "ș".repeat(300))).unwrap();
        assert!(pdf.len() <= 200 && pdf.ends_with(".pdf"), "{pdf}");
    }
}
