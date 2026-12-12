//! Shared clipboard (piece 9).
//!
//! - [`OsClipboard`]: one implementation per OS (`macos.rs` NSPasteboard, `linux.rs`
//!   Wayland data-control). It only reads and writes the local clipboard.
//! - The sync rules (who sends what to whom, loop guard, file moves at switch time) are
//!   OS independent and live outside the backends.
//!
//! **Privacy:** clipboard content and file names never go to logs. [`ClipContent`] and
//! [`Snapshot`] print only kinds and sizes in `Debug`; log those, never the fields.

use std::fmt;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

mod notice;
pub mod sync;

pub use notice::notify;

/// Largest PNG image put on or taken from the clipboard (larger images are skipped).
pub const MAX_IMAGE_BYTES: usize = 64 << 20;

/// Private format that marks content this program wrote, so a watcher can ignore its own
/// writes (no A -> B -> A loops). Used as a pasteboard type on macOS and a MIME type on
/// Wayland. The payload is empty.
pub const MARKER: &str = "application/x-ecran-comun-marker";
/// The same marker as a macOS pasteboard type (a reverse-DNS UTI).
pub const MARKER_UTI: &str = "app.ecrancomun.marker";

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("clipboard unavailable: {0}")]
    Unavailable(String),
    #[error("clipboard: {0}")]
    Os(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ClipError>;

/// One clipboard content in the form every OS can exchange.
#[derive(Clone, PartialEq, Eq)]
pub enum ClipContent {
    /// UTF-8 text (line endings as the source OS wrote them).
    Text(String),
    /// A PNG image.
    Image(Vec<u8>),
    /// Paths of existing local files (copied in a file manager). Folders are listed too;
    /// the sync rules decide what to do with them.
    Files(Vec<PathBuf>),
}

impl ClipContent {
    pub fn kind(&self) -> &'static str {
        match self {
            ClipContent::Text(_) => "text",
            ClipContent::Image(_) => "image",
            ClipContent::Files(_) => "files",
        }
    }

    /// SHA-256 of the kind and content, for the loop guard. Never logged.
    pub fn digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(self.kind().as_bytes());
        match self {
            ClipContent::Text(t) => h.update(t.as_bytes()),
            ClipContent::Image(png) => h.update(png),
            ClipContent::Files(paths) => {
                for p in paths {
                    h.update(p.as_os_str().as_encoded_bytes());
                    h.update([0]);
                }
            }
        }
        h.finalize().into()
    }
}

/// Kinds and sizes only: content and names stay out of logs.
impl fmt::Debug for ClipContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClipContent::Text(t) => write!(f, "Text({} bytes)", t.len()),
            ClipContent::Image(png) => write!(f, "Image({} bytes)", png.len()),
            ClipContent::Files(paths) => write!(f, "Files({} items)", paths.len()),
        }
    }
}

/// What a read found on the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub content: ClipContent,
    /// The content carries [`MARKER`]: this program wrote it.
    pub ours: bool,
}

/// The local OS clipboard. Implementations are blocking; call them from a dedicated
/// thread (`std::thread` or `spawn_blocking`), never from an async task directly.
pub trait OsClipboard: Send {
    /// A number that changes whenever the clipboard changes, whoever changed it
    /// (macOS `changeCount`, or a counter bumped by the Wayland selection watcher).
    /// Cheap: the sync loop polls it every 200 ms.
    fn change_count(&mut self) -> Result<u64>;

    /// Read the current content. Preference order: files, image (PNG; other image formats
    /// converted to PNG), text. `None` when the clipboard is empty, holds only formats we
    /// do not carry, holds an image over [`MAX_IMAGE_BYTES`], or holds content a password
    /// manager marked as concealed or not for history (macOS
    /// `org.nspasteboard.ConcealedType`/`TransientType`,
    /// Wayland `x-kde-passwordManagerHint`).
    fn read(&mut self) -> Result<Option<Snapshot>>;

    /// Replace the clipboard with `content`, tagged with [`MARKER`]. Text also goes out
    /// as the platform's plain text types, images as PNG plus the formats most apps paste
    /// (macOS TIFF), files as the file list formats (macOS file URLs, Wayland
    /// `text/uri-list` and `x-special/gnome-copied-files`). Returns
    /// [`OsClipboard::change_count`] right after the write.
    fn write(&mut self, content: &ClipContent) -> Result<u64>;
}

/// Open this OS's clipboard. Fails when there is none to reach (no Wayland session, no
/// window station), so the caller can run without clipboard sync.
pub fn open() -> Result<Box<dyn OsClipboard>> {
    #[cfg(target_os = "linux")]
    return linux::open();
    #[cfg(target_os = "macos")]
    return macos::open();
    #[allow(unreachable_code)]
    Err(ClipError::Unavailable("no clipboard backend for this OS".into()))
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::access_behavior;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_sizes_not_content() {
        let private = "words-only-the-user-sees";
        let items = [
            ClipContent::Text(private.into()),
            ClipContent::Image(private.as_bytes().to_vec()),
            ClipContent::Files(vec![PathBuf::from(format!("/home/x/{private}.pdf"))]),
        ];
        for c in items {
            let shown = format!("{c:?} {:?}", Snapshot { content: c.clone(), ours: false });
            assert!(!shown.contains(private), "{shown}");
            assert!(!shown.contains("pdf"), "{shown}");
        }
    }

    #[test]
    fn digest_depends_on_kind_and_content() {
        let a = ClipContent::Text("x".into()).digest();
        assert_eq!(a, ClipContent::Text("x".into()).digest());
        assert_ne!(a, ClipContent::Text("y".into()).digest());
        assert_ne!(a, ClipContent::Image(b"x".to_vec()).digest());
    }
}
