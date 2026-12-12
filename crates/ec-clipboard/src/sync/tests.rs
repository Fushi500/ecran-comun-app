use std::sync::Mutex;

use super::*;
use crate::Snapshot;

#[derive(Clone, Default)]
struct FakeClipboard(Arc<Mutex<(u64, Option<Snapshot>)>>, Arc<AtomicU64>);

impl FakeClipboard {
    fn copy(&self, content: ClipContent, ours: bool) -> u64 {
        let mut state = self.0.lock().unwrap();
        state.0 += 1;
        state.1 = Some(Snapshot { content, ours });
        state.0
    }
}

impl OsClipboard for FakeClipboard {
    fn change_count(&mut self) -> crate::Result<u64> {
        Ok(self.0.lock().unwrap().0)
    }

    fn read(&mut self) -> crate::Result<Option<Snapshot>> {
        Ok(self.0.lock().unwrap().1.clone())
    }

    fn write(&mut self, content: &ClipContent) -> crate::Result<u64> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(self.copy(content.clone(), true))
    }
}

#[test]
fn watch_drops_markers_repeated_sends_and_unmarked_echoes() {
    let mut os = FakeClipboard::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let revision = AtomicU64::new(0);
    let mut poll = PollState::default();
    let text = ClipContent::Text("example".into());
    os.copy(text.clone(), false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().unwrap().content == Some(text.clone()));

    os.copy(text, false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().is_err());

    let incoming = ClipContent::Image(vec![1, 2, 3]);
    poll.last = Some(incoming.digest());
    os.copy(incoming.clone(), true);
    poll.check(&mut os, &revision, &tx);
    os.copy(incoming, false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().is_err());

    os.copy(ClipContent::Text("x".repeat(MAX_CLIPBOARD_TEXT + 1)), false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().unwrap().content.is_none());
}

#[test]
fn watch_reports_earlier_content_again_after_the_station_wrote_something_else() {
    let mut os = FakeClipboard::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let revision = AtomicU64::new(0);
    let mut poll = PollState::default();
    let foo = ClipContent::Text("foo".into());
    os.copy(foo.clone(), false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().unwrap().content == Some(foo.clone()));

    let bar = ClipContent::Text("bar".into());
    poll.last = Some(bar.digest());
    os.copy(bar, true);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().is_err());

    os.copy(foo.clone(), false);
    poll.check(&mut os, &revision, &tx);
    assert!(rx.try_recv().unwrap().content == Some(foo));
}

#[derive(Clone)]
struct FakePeer(mpsc::UnboundedSender<Command>);

enum Command {
    Send(ClipContent),
    Fetch(u32),
}

impl StationPeer for FakePeer {
    fn send_text(&self, text: &str) {
        let _ = self.0.send(Command::Send(ClipContent::Text(text.into())));
    }

    fn fetch_files(&self, seq: u32) -> bool {
        self.0.send(Command::Fetch(seq)).is_ok()
    }

    async fn send_image(&self, png: Vec<u8>) -> bool {
        self.0.send(Command::Send(ClipContent::Image(png))).is_ok()
    }

    async fn send_files(&self, _batch: u32, paths: Vec<PathBuf>) -> bool {
        self.0.send(Command::Send(ClipContent::Files(paths))).is_ok()
    }
}

async fn next<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.unwrap().unwrap()
}

fn all() -> ClipboardCaps {
    ClipboardCaps { text: true, image: true, files: true, max_file_bytes: MAX_CLIPBOARD_FILE }
}

fn station_with(
    os: &FakeClipboard,
    active: Option<i32>,
) -> (StationClip<i32, FakePeer>, mpsc::UnboundedReceiver<Notice>) {
    StationClip::new(Box::new(os.clone()), active, std::env::temp_dir()).unwrap()
}

async fn drive(station: &mut StationClip<i32, FakePeer>) {
    assert!(tokio::time::timeout(Duration::from_secs(3), station.poll_local()).await.unwrap());
}

#[tokio::test]
async fn station_routes_current_content_and_drops_a_fetch_after_a_new_copy() {
    let os = FakeClipboard::default();
    let (mut station, mut notices) = station_with(&os, Some(1));
    station.set_caps(1, all());
    station.set_caps(2, all());
    let (a, mut first) = mpsc::unbounded_channel();
    let (b, mut second) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    station.set_peer(2, FakePeer(b));
    drive(&mut station).await;

    let text = ClipContent::Text("initial".into());
    os.copy(text.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut first).await, Command::Send(content) if content == text));
    assert!(second.try_recv().is_err());
    let next_text = ClipContent::Text("next".into());
    os.copy(next_text.clone(), false);
    station.switch_to(Some(2));
    drive(&mut station).await;
    drive(&mut station).await;
    assert!(matches!(next(&mut second).await, Command::Send(content) if content == next_text));

    let entry = FileEntry { name: "sample".into(), size: 3 };
    station.announce_files(2, 12, std::slice::from_ref(&entry), 1);
    station.switch_to(Some(1));
    drive(&mut station).await;
    assert!(next(&mut notices).await.body.contains("Dosare"));
    assert!(matches!(next(&mut second).await, Command::Fetch(12)));
    let path = PathBuf::from("received");
    station.receive_batch(2, 12, vec![(path.clone(), 3)]);
    assert!(
        matches!(next(&mut first).await, Command::Send(ClipContent::Files(paths)) if paths.as_slice() == std::slice::from_ref(&path))
    );

    station.announce_files(1, 13, &[entry], 0);
    station.switch_to(None);
    drive(&mut station).await;
    assert!(matches!(next(&mut first).await, Command::Fetch(13)));
    let image = ClipContent::Image(vec![4, 5, 6]);
    os.copy(image.clone(), false);
    drive(&mut station).await;
    station.receive_batch(1, 13, vec![(path, 3)]);
    station.switch_to(Some(2));
    drive(&mut station).await;
    assert!(matches!(next(&mut second).await, Command::Send(content) if content == image));
}

#[tokio::test]
async fn station_reports_the_batch_cap_without_fetching() {
    let (mut station, mut notices) = station_with(&FakeClipboard::default(), Some(1));
    let (tx, mut rx) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(tx));
    station.set_caps(1, all());
    drive(&mut station).await;
    let entries = [
        FileEntry { name: "one".into(), size: MAX_CLIPBOARD_FILE },
        FileEntry { name: "two".into(), size: 1 },
    ];
    station.announce_files(1, 20, &entries, 0);
    station.switch_to(None);
    drive(&mut station).await;
    assert!(next(&mut notices).await.body.contains("peste limita de 1 GB"));
    assert!(rx.try_recv().is_err());
}

/// Let spawned upload jobs (which stat files on the blocking pool) run to completion.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn sample_file() -> ClipContent {
    ClipContent::Files(vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")])
}

#[tokio::test]
async fn station_uploads_the_same_files_once_per_slot_until_the_clipboard_changes() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, None);
    let (a, mut first) = mpsc::unbounded_channel();
    let (b, mut second) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    station.set_peer(2, FakePeer(b));
    station.set_caps(1, all());
    station.set_caps(2, all());
    drive(&mut station).await;
    os.copy(sample_file(), false);
    drive(&mut station).await;

    station.switch_to(Some(1));
    drive(&mut station).await;
    assert!(matches!(next(&mut first).await, Command::Send(ClipContent::Files(_))));
    settle().await;
    for _ in 0..3 {
        station.switch_to(None);
        drive(&mut station).await;
        station.switch_to(Some(1));
        drive(&mut station).await;
        settle().await;
    }
    assert!(first.try_recv().is_err(), "the same files were uploaded again");

    station.switch_to(Some(2));
    drive(&mut station).await;
    assert!(matches!(next(&mut second).await, Command::Send(ClipContent::Files(_))));

    os.copy(ClipContent::Text("other".into()), false);
    drive(&mut station).await;
    os.copy(sample_file(), false);
    drive(&mut station).await;
    station.switch_to(Some(1));
    drive(&mut station).await;
    assert!(matches!(next(&mut first).await, Command::Send(ClipContent::Files(_))));
}

#[tokio::test]
async fn station_pushes_only_what_the_host_advertises() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, Some(1));
    let (a, mut first) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    drive(&mut station).await;

    os.copy(ClipContent::Text("early".into()), false);
    drive(&mut station).await;
    settle().await;
    assert!(first.try_recv().is_err(), "sent before the host said what it accepts");

    station.set_caps(1, ClipboardCaps { text: false, image: true, files: false, max_file_bytes: 0 });
    os.copy(ClipContent::Text("text".into()), false);
    drive(&mut station).await;
    os.copy(sample_file(), false);
    drive(&mut station).await;
    station.switch_to(None);
    drive(&mut station).await;
    station.switch_to(Some(1));
    drive(&mut station).await;
    settle().await;
    assert!(first.try_recv().is_err(), "text or files sent to a host that refuses them");

    let image = ClipContent::Image(vec![7, 8, 9]);
    os.copy(image.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut first).await, Command::Send(content) if content == image));
}

#[tokio::test]
async fn station_sends_what_was_copied_before_the_host_said_what_it_accepts() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, Some(1));
    let (a, mut first) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    drive(&mut station).await;
    os.copy(ClipContent::Text("copied before connecting".into()), false);
    drive(&mut station).await;
    settle().await;
    assert!(first.try_recv().is_err());

    station.set_caps(1, ClipboardCaps { text: true, image: true, files: true, max_file_bytes: 0 });
    let sent = next(&mut first).await;
    assert!(matches!(sent, Command::Send(ClipContent::Text(t)) if t == "copied before connecting"));
}

#[cfg(feature = "session")]
#[tokio::test]
async fn station_keeps_only_the_two_newest_received_batches() {
    use std::fs::{self, File, FileTimes};

    let incoming = tempfile::tempdir().unwrap();
    let root = incoming.path().join("clipboard");
    let batches: Vec<_> = (0..4).map(|i| root.join(format!("ec-batch-00000000000{i}"))).collect();
    let now = std::time::SystemTime::now();
    for (i, batch) in batches.iter().enumerate() {
        fs::create_dir_all(batch).unwrap();
        fs::write(batch.join(".ec-clipboard-batch"), b"ecran-comun clipboard batch v1\n").unwrap();
        fs::write(batch.join("file"), b"abc").unwrap();
        let times = FileTimes::new().set_modified(now - Duration::from_secs(1000 - i as u64 * 100));
        let mut open = fs::OpenOptions::new();
        open.read(true);
        // Windows opens a directory only with FILE_FLAG_BACKUP_SEMANTICS, and needs write access
        // to change its times.
        let dir: File = open.open(batch).unwrap();
        dir.set_times(times).unwrap();
    }

    let os = FakeClipboard::default();
    let (mut station, _notices) =
        StationClip::new(Box::new(os), Some(1), incoming.path().to_owned()).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(tx));
    station.set_caps(1, all());
    drive(&mut station).await;
    station.announce_files(1, 5, &[FileEntry { name: "file".into(), size: 3 }], 0);
    station.switch_to(None);
    drive(&mut station).await;
    assert!(matches!(next(&mut rx).await, Command::Fetch(5)));
    station.receive_batch(1, 5, vec![(batches[3].join("file"), 3)]);
    assert!(!batches[0].exists() && !batches[1].exists());
    assert!(batches[2].is_dir() && batches[3].is_dir());
}

impl FakeClipboard {
    /// Wait until the station wrote `count` times, then a little longer for a write that should
    /// not come.
    async fn writes_settle_at(&self, count: u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.1.load(Ordering::SeqCst) < count && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        settle().await;
        assert_eq!(self.1.load(Ordering::SeqCst), count, "unexpected number of clipboard writes");
    }
}

#[tokio::test]
async fn mirrored_slot_exchanges_text_and_images_while_the_desktop_is_shown() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, None);
    let (tx, mut extender) = mpsc::unbounded_channel();
    station.set_peer(7, FakePeer(tx));
    station.set_mirrored(7, None);
    station.set_caps(7, all());
    drive(&mut station).await;

    let text = ClipContent::Text("copied here".into());
    os.copy(text.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut extender).await, Command::Send(content) if content == text));
    let image = ClipContent::Image(vec![1, 2, 3]);
    os.copy(image.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut extender).await, Command::Send(content) if content == image));

    station.receive_content(7, ClipContent::Text("from the extender".into()));
    os.writes_settle_at(1).await;
    assert_eq!(
        os.0.lock().unwrap().1.as_ref().map(|snapshot| snapshot.content.clone()),
        Some(ClipContent::Text("from the extender".into()))
    );
    // Files are never exchanged with a mirrored slot.
    os.copy(sample_file(), false);
    drive(&mut station).await;
    settle().await;
    assert!(extender.try_recv().is_err());
}

#[tokio::test]
async fn a_mirrored_slot_of_the_active_host_gets_nothing_extra() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, Some(1));
    let (a, mut station_peer) = mpsc::unbounded_channel();
    let (b, mut extender) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    station.set_peer(7, FakePeer(b));
    station.set_mirrored(7, Some(1));
    station.set_caps(1, all());
    station.set_caps(7, all());
    drive(&mut station).await;

    let text = ClipContent::Text("one copy".into());
    os.copy(text.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut station_peer).await, Command::Send(content) if content == text));
    settle().await;
    assert!(extender.try_recv().is_err(), "the same host got the copy twice");

    // Another host is active: the extender's host is not reached through it.
    station.switch_to(Some(2));
    drive(&mut station).await;
    let other = ClipContent::Text("other host".into());
    os.copy(other.clone(), false);
    drive(&mut station).await;
    assert!(matches!(next(&mut extender).await, Command::Send(content) if content == other));
}

#[tokio::test]
async fn content_equal_to_the_latest_is_written_once_and_never_echoed() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, Some(1));
    let (a, mut station_peer) = mpsc::unbounded_channel();
    let (b, mut extender) = mpsc::unbounded_channel();
    station.set_peer(1, FakePeer(a));
    station.set_peer(7, FakePeer(b));
    station.set_mirrored(7, Some(1));
    station.set_caps(1, all());
    station.set_caps(7, all());
    drive(&mut station).await;

    // The host sends the same text on both connections of this device.
    let text = ClipContent::Text("from the host".into());
    station.receive_content(1, text.clone());
    station.receive_content(7, text.clone());
    os.writes_settle_at(1).await;
    // A slot that is neither active nor mirrored is ignored.
    station.receive_content(9, ClipContent::Text("stranger".into()));
    os.writes_settle_at(1).await;
    // Nothing goes back out: the write carries the marker and the watcher skips it.
    drive_once(&mut station).await;
    assert!(station_peer.try_recv().is_err() && extender.try_recv().is_err());
}

/// Poll the station for a short time (nothing is expected to change).
async fn drive_once(station: &mut StationClip<i32, FakePeer>) {
    let _ = tokio::time::timeout(Duration::from_millis(600), station.poll_local()).await;
}

/// A peer whose image uploads take a while, so a test can interrupt one.
#[derive(Clone)]
struct SlowPeer(mpsc::UnboundedSender<Command>);

impl StationPeer for SlowPeer {
    fn send_text(&self, _text: &str) {}

    fn fetch_files(&self, _seq: u32) -> bool {
        false
    }

    async fn send_image(&self, png: Vec<u8>) -> bool {
        tokio::time::sleep(Duration::from_millis(400)).await;
        self.0.send(Command::Send(ClipContent::Image(png))).is_ok()
    }

    async fn send_files(&self, _batch: u32, _paths: Vec<PathBuf>) -> bool {
        false
    }
}

/// An active slot (1) and a mirrored slot (7) with an image upload to each in flight.
async fn two_uploads_in_flight() -> (
    StationClip<i32, SlowPeer>,
    mpsc::UnboundedReceiver<Command>,
    mpsc::UnboundedReceiver<Command>,
    ClipContent,
) {
    let os = FakeClipboard::default();
    let (mut station, _notices) =
        StationClip::<i32, SlowPeer>::new(Box::new(os.clone()), Some(1), std::env::temp_dir()).unwrap();
    let (a, active_side) = mpsc::unbounded_channel();
    let (b, mirrored_side) = mpsc::unbounded_channel();
    station.set_peer(1, SlowPeer(a));
    station.set_peer(7, SlowPeer(b));
    station.set_mirrored(7, None);
    station.set_caps(1, all());
    station.set_caps(7, all());
    assert!(tokio::time::timeout(Duration::from_secs(3), station.poll_local()).await.unwrap());
    let image = ClipContent::Image(vec![1, 2, 3]);
    os.copy(image.clone(), false);
    assert!(tokio::time::timeout(Duration::from_secs(3), station.poll_local()).await.unwrap());
    (station, active_side, mirrored_side, image)
}

#[tokio::test]
async fn switching_hosts_keeps_the_upload_to_a_mirrored_slot() {
    let (mut station, mut active_side, mut mirrored_side, image) = two_uploads_in_flight().await;
    station.switch_to(Some(2));
    assert!(matches!(next(&mut mirrored_side).await, Command::Send(content) if content == image));
    assert!(active_side.try_recv().is_err(), "the upload to the host that was left finished");
}

#[tokio::test]
async fn the_active_host_disconnecting_keeps_the_upload_to_a_mirrored_slot() {
    let (mut station, mut active_side, mut mirrored_side, image) = two_uploads_in_flight().await;
    station.peer_disconnected(1);
    assert!(matches!(next(&mut mirrored_side).await, Command::Send(content) if content == image));
    assert!(active_side.try_recv().is_err(), "the upload to the lost host finished");
}

#[tokio::test]
async fn a_mirrored_slot_of_the_active_host_is_not_listened_to() {
    let os = FakeClipboard::default();
    let (mut station, _notices) = station_with(&os, Some(1));
    station.set_mirrored(7, Some(1));
    drive(&mut station).await;
    // The host forwards this device's own earlier copy over the extender connection.
    station.receive_content(7, ClipContent::Text("older copy".into()));
    os.writes_settle_at(0).await;

    // Once another host is active, the extender connection is the only way to this host.
    station.switch_to(Some(2));
    drive(&mut station).await;
    station.receive_content(7, ClipContent::Text("from the extender".into()));
    os.writes_settle_at(1).await;
}
