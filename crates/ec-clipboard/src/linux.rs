use std::env;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use wl_clipboard_rs::copy::{self, MimeSource, MimeType, Options, Source};
use wl_clipboard_rs::paste::{Error as PasteError, Seat};
use wl_clipboard_rs::watch::{CancelHandle, ClipboardEvent, ClipboardType, Offer, Watcher};

use crate::{ClipContent, ClipError, MARKER, MAX_IMAGE_BYTES, OsClipboard, Result, Snapshot};

const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";
const PNG: &str = "image/png";
const TEXT_TYPES: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
const TIMEOUT: Duration = Duration::from_secs(2);

static WRITE_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct Confirmation {
    pending: Option<String>,
    observed: Option<u64>,
    stopped: bool,
}

#[derive(Default)]
struct Selection {
    count: AtomicU64,
    confirmation: Mutex<Confirmation>,
    changed: Condvar,
}

struct WaylandClipboard {
    seat: Seat<'static>,
    selection: Arc<Selection>,
    cancel: CancelHandle,
    watcher: Option<thread::JoinHandle<()>>,
}

pub(crate) fn open() -> Result<Box<dyn OsClipboard>> {
    if env::var_os("WAYLAND_DISPLAY").is_none_or(|display| display.is_empty()) {
        return Err(ClipError::Unavailable("WAYLAND_DISPLAY is unset".into()));
    }

    let (seat, mut watcher) = open_watcher().map_err(|_| {
        ClipError::Unavailable("Wayland data-control or a clipboard seat is unavailable".into())
    })?;
    let selection = Arc::new(Selection::default());
    let cancel = watcher.cancel_handle();
    let observed = Arc::clone(&selection);
    let watcher = thread::Builder::new().name("ec-clipboard-watch".into()).spawn(move || {
        while let Ok(Some(event)) = watcher.next_event() {
            let count = observed.count.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if let ClipboardEvent::Changed { mime_types, .. } = event {
                let mut confirmation = observed.confirmation.lock().unwrap();
                if confirmation.pending.as_ref().is_some_and(|mime| mime_types.contains(mime)) {
                    confirmation.observed = Some(count);
                    observed.changed.notify_one();
                }
            }
        }
        observed.confirmation.lock().unwrap().stopped = true;
        observed.changed.notify_one();
    })?;

    Ok(Box::new(WaylandClipboard { seat, selection, cancel, watcher: Some(watcher) }))
}

fn open_watcher() -> std::result::Result<(Seat<'static>, Watcher), PasteError> {
    // Hyprland can advertise automation seats alongside its desktop seat.
    for seat in [Seat::Specific("Hyprland"), Seat::Specific("seat0")] {
        match Watcher::new(ClipboardType::Regular, seat) {
            Ok(watcher) => return Ok((seat, watcher)),
            Err(PasteError::SeatNotFound) => {}
            Err(error) => return Err(error),
        }
    }
    let seat = Seat::Unspecified;
    Watcher::new(ClipboardType::Regular, seat).map(|watcher| (seat, watcher))
}

impl Drop for WaylandClipboard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

impl OsClipboard for WaylandClipboard {
    fn change_count(&mut self) -> Result<u64> {
        if self.selection.confirmation.lock().unwrap().stopped {
            return Err(ClipError::Unavailable("Wayland clipboard watcher stopped".into()));
        }
        Ok(self.selection.count.load(Ordering::Relaxed))
    }

    fn read(&mut self) -> Result<Option<Snapshot>> {
        // Use the same offer for the privacy flags and the payload. The permanent
        // watcher never requests data, even when it sees an offer we own.
        let mut reader = Watcher::new(ClipboardType::Regular, self.seat)
            .map_err(|_| ClipError::Os("could not open a Wayland clipboard offer".into()))?;
        let deadline = Instant::now() + TIMEOUT;
        let Some(ClipboardEvent::Changed { mime_types, mut offer, .. }) = initial_event(&mut reader)? else {
            return Ok(None);
        };
        let has = |mime: &str| mime_types.iter().any(|offered| offered == mime);
        if has(PASSWORD_HINT) {
            return Ok(None);
        }

        let ours = has(MARKER);
        if has(URI_LIST) {
            let data = receive(&mut offer, URI_LIST, usize::MAX, deadline)?;
            let paths = parse_uri_list(&data);
            if !paths.is_empty() {
                return Ok(Some(Snapshot { content: ClipContent::Files(paths), ours }));
            }
        }
        if has(PNG) {
            let bytes = receive(&mut offer, PNG, MAX_IMAGE_BYTES + 1, deadline)?;
            return Ok((bytes.len() <= MAX_IMAGE_BYTES)
                .then_some(Snapshot { content: ClipContent::Image(bytes), ours }));
        }
        if let Some(mime) = TEXT_TYPES.into_iter().find(|mime| has(mime)) {
            let data = receive(&mut offer, mime, usize::MAX, deadline)?;
            let text = String::from_utf8(data)
                .map_err(|_| ClipError::Os("Wayland clipboard text is not UTF-8".into()))?;
            return Ok(Some(Snapshot { content: ClipContent::Text(text), ours }));
        }
        Ok(None)
    }

    fn write(&mut self, content: &ClipContent) -> Result<u64> {
        let mut sources = sources_for(content)?;
        // copy_multi returns before the compositor processes set_selection. A unique
        // MIME type lets the watcher confirm this request even if another copy races it.
        let id = WRITE_ID.fetch_add(1, Ordering::Relaxed);
        let confirmation_mime = format!("{MARKER}-{}-{id}", std::process::id());
        sources.push(mime_source(&confirmation_mime, Vec::new()));
        self.change_count()?;
        self.selection.confirmation.lock().unwrap().pending = Some(confirmation_mime);

        let mut options = Options::new();
        options.omit_additional_text_mime_types(true);
        if let Seat::Specific(name) = self.seat {
            options.seat(copy::Seat::Specific(name.into()));
        }
        let copied = options
            .copy_multi(sources)
            .map_err(|_| ClipError::Os("could not publish the Wayland clipboard selection".into()));

        let mut confirmation = self.selection.confirmation.lock().unwrap();
        if copied.is_ok() {
            (confirmation, _) = self
                .selection
                .changed
                .wait_timeout_while(confirmation, TIMEOUT, |state| state.observed.is_none() && !state.stopped)
                .unwrap();
        }
        confirmation.pending = None;
        let observed = confirmation.observed.take();
        copied?;

        observed.ok_or_else(|| {
            if confirmation.stopped {
                ClipError::Unavailable("Wayland clipboard watcher stopped".into())
            } else {
                ClipError::Os("Wayland clipboard selection was not confirmed".into())
            }
        })
    }
}

fn initial_event(reader: &mut Watcher) -> Result<Option<ClipboardEvent<'_>>> {
    let cancel = reader.cancel_handle();
    let (finished, wait) = mpsc::channel::<()>();
    // Some compositors send no initial selection event when the clipboard is empty.
    thread::scope(|scope| {
        thread::Builder::new().name("ec-clipboard-read-timeout".into()).spawn_scoped(scope, move || {
            if matches!(wait.recv_timeout(TIMEOUT), Err(mpsc::RecvTimeoutError::Timeout)) {
                cancel.cancel();
            }
        })?;
        let event = reader
            .next_event()
            .map_err(|_| ClipError::Os("could not read the Wayland clipboard offer".into()));
        drop(finished);
        event
    })
}

fn receive(offer: &mut Offer<'_>, mime: &str, limit: usize, deadline: Instant) -> Result<Vec<u8>> {
    let mut pipe =
        offer.receive(mime).map_err(|_| ClipError::Os("could not request Wayland clipboard data".into()))?;
    fcntl_setfl(&pipe, OFlags::NONBLOCK).map_err(io::Error::from)?;
    Ok(read_pipe(&mut pipe, limit, deadline)?)
}

fn read_pipe(pipe: &mut (impl Read + AsFd), limit: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut buffer = [0; 16 * 1024];
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let timeout = Timespec::try_from(remaining).map_err(io::Error::other)?;
        let mut fds = [PollFd::new(pipe, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }

        let chunk = buffer.len().min(limit - bytes.len());
        match pipe.read(&mut buffer[..chunk]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buffer[..n]),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(bytes)
}

fn mime_source(mime: &str, bytes: Vec<u8>) -> MimeSource {
    MimeSource { source: Source::Bytes(bytes.into()), mime_type: MimeType::Specific(mime.into()) }
}

fn sources_for(content: &ClipContent) -> Result<Vec<MimeSource>> {
    let mut sources = vec![mime_source(MARKER, Vec::new())];
    match content {
        ClipContent::Text(text) => {
            sources.extend(TEXT_TYPES.map(|mime| mime_source(mime, text.as_bytes().to_vec())))
        }
        ClipContent::Image(png) if png.len() <= MAX_IMAGE_BYTES => {
            sources.push(mime_source(PNG, png.clone()));
        }
        ClipContent::Image(_) => return Err(ClipError::Os("PNG exceeds the clipboard limit".into())),
        ClipContent::Files(paths) => {
            let uris = paths.iter().map(|path| file_uri(path)).collect::<Result<Vec<_>>>()?;
            let mut uri_list = uris.join("\r\n");
            if !uri_list.is_empty() {
                uri_list.push_str("\r\n");
            }
            sources.push(mime_source(URI_LIST, uri_list.into_bytes()));
            sources.push(mime_source(GNOME_FILES, format!("copy\n{}", uris.join("\n")).into_bytes()));
        }
    }
    Ok(sources)
}

fn file_uri(path: &Path) -> Result<String> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || bytes.contains(&0) {
        return Err(ClipError::Os("invalid local clipboard path".into()));
    }
    let mut uri = String::from("file://");
    let hex = b"0123456789ABCDEF";
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(hex[usize::from(byte >> 4)]));
            uri.push(char::from(hex[usize::from(byte & 15)]));
        }
    }
    Ok(uri)
}

fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    data.split(|&byte| byte == b'\n').filter_map(parse_file_uri).collect()
}

fn parse_file_uri(line: &[u8]) -> Option<PathBuf> {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let uri = line.strip_prefix(b"file://")?;
    let slash = uri.iter().position(|&byte| byte == b'/')?;
    let (host, mut path) = uri.split_at(slash);
    if (!host.is_empty() && !host.eq_ignore_ascii_case(b"localhost"))
        || path.contains(&b'?')
        || path.contains(&b'#')
    {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    while let Some((&byte, tail)) = path.split_first() {
        let byte = if byte == b'%' {
            let high = char::from(*tail.first()?).to_digit(16)?;
            let low = char::from(*tail.get(1)?).to_digit(16)?;
            path = &tail[2..];
            ((high << 4) | low) as u8
        } else {
            path = tail;
            byte
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn local_file_uris_round_trip_raw_path_bytes() -> Result<()> {
        let path = PathBuf::from(OsString::from_vec(b"/tmp/a b\r\n%#?\xff".to_vec()));
        let uri = file_uri(&path)?;
        assert!(uri == "file:///tmp/a%20b%0D%0A%25%23%3F%FF");
        assert!(parse_file_uri(uri.as_bytes()).as_ref() == Some(&path));
        let list = b"# comment\r\nfile://LOCALHOST/tmp/one%20two\r\nhttps://example.org/x\nfile://remote/tmp/x\nfile:///tmp/a%00b\nfile:///tmp/bad%Z1\nfile:///tmp/x?q=z\nfile:///tmp/last";
        assert!(parse_uri_list(list) == [PathBuf::from("/tmp/one two"), PathBuf::from("/tmp/last")]);
        Ok(())
    }

    #[test]
    fn bounded_reader_stops_at_limit_and_times_out_on_an_open_pipe() -> io::Result<()> {
        let (mut read, mut write) = io::pipe()?;
        fcntl_setfl(&read, OFlags::NONBLOCK)?;
        write.write_all(&[0; 5])?;
        assert_eq!(read_pipe(&mut read, 5, Instant::now() + TIMEOUT)?.len(), 5);
        let error = read_pipe(&mut read, 1, Instant::now() + Duration::from_millis(25))
            .expect_err("an idle clipboard pipe must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        Ok(())
    }

    #[test]
    #[ignore = "replaces the live Wayland clipboard"]
    fn wayland_round_trip() -> Result<()> {
        let mut clipboard = open()?;
        let file = PathBuf::from("/proc/self/stat");
        // A 1x1 transparent PNG.
        let png = vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0,
            0, 31, 21, 196, 137, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 96, 0, 2, 0, 0, 5, 0, 1, 233,
            250, 220, 216, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let mut previous = clipboard.change_count()?;
        for content in [
            ClipContent::Text("Clipboard ✓\n".into()),
            ClipContent::Image(png),
            ClipContent::Files(vec![file]),
        ] {
            let written = clipboard.write(&content)?;
            assert_ne!(previous, written);
            assert_eq!(clipboard.change_count()?, written);
            let expected = Snapshot { content, ours: true };
            assert_eq!(clipboard.read()?, Some(expected));
            previous = written;
        }
        Ok(())
    }
}
