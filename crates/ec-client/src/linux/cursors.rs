//! The host's cursor shapes as SDL colour cursors.
//!
//! A shape arrives once as straight RGBA. It is scaled by the same factor as the video (host
//! display pixels to window points, which is what SDL sizes cursors in) and turned into an
//! `SDL_Cursor` with `SDL_CreateColorCursor`. Cursors are cached by shape id and rebuilt when
//! the factor changes.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_int;

use ec_platform::cursor_map::{scale_rgba, scaled_hot_spot, scaled_size};
use sdl3_sys::mouse::{
    SDL_CreateColorCursor, SDL_Cursor, SDL_DestroyCursor, SDL_GetDefaultCursor, SDL_SetCursor,
};
use sdl3_sys::pixels::SDL_PIXELFORMAT_RGBA32;
use sdl3_sys::surface::{SDL_CreateSurfaceFrom, SDL_DestroySurface};

use super::sdl::sdl_error;

/// More shapes than this and the oldest one is forgotten.
const MAX_SHAPES: usize = 32;

/// A cursor ready to be set. Owned by [`Cursors`]; valid until it is cleared or replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorHandle(pub(super) *mut SDL_Cursor);

struct Entry {
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    rgba: Vec<u8>,
    cursor: Option<*mut SDL_Cursor>,
    /// Building the cursor failed for the current scale; do not try again until it changes.
    failed: bool,
}

/// The shapes of the host that is shown, and the cursors built from them. Create, use and
/// drop it on the UI thread while SDL is initialised.
pub struct Cursors {
    entries: BTreeMap<u32, Entry>,
    order: VecDeque<u32>,
    /// Cursors that are no longer wanted. They are destroyed once the window shows another.
    retired: Vec<*mut SDL_Cursor>,
    scale: (u32, u32),
}

impl Default for Cursors {
    fn default() -> Self {
        Self::new()
    }
}

impl Cursors {
    pub fn new() -> Self {
        Self { entries: BTreeMap::new(), order: VecDeque::new(), retired: Vec::new(), scale: (1, 1) }
    }

    /// Keeps a shape by id, replacing a shape with the same id. `rgba` must be
    /// `width * height * 4` bytes (the protocol checks it); a wrong size is dropped.
    pub fn insert(&mut self, id: u32, width: u16, height: u16, hot_x: u16, hot_y: u16, rgba: Vec<u8>) {
        if width == 0 || height == 0 || rgba.len() != usize::from(width) * usize::from(height) * 4 {
            return;
        }
        self.forget(id);
        while self.order.len() >= MAX_SHAPES {
            if let Some(old) = self.order.pop_front() {
                self.forget(old);
            }
        }
        self.order.push_back(id);
        self.entries.insert(
            id,
            Entry {
                width,
                height,
                hot_x: hot_x.min(width - 1),
                hot_y: hot_y.min(height - 1),
                rgba,
                cursor: None,
                failed: false,
            },
        );
    }

    fn forget(&mut self, id: u32) {
        self.order.retain(|&i| i != id);
        if let Some(entry) = self.entries.remove(&id)
            && let Some(cursor) = entry.cursor
        {
            self.retired.push(cursor);
        }
    }

    /// The cursor for a shape drawn at `num / den` of its size (window points per host
    /// pixel), built on first use. `None` for an unknown shape or when it cannot be built.
    pub fn get(&mut self, id: u32, num: u32, den: u32) -> Option<CursorHandle> {
        if num == 0 || den == 0 {
            return None;
        }
        if u64::from(self.scale.0) * u64::from(den) != u64::from(num) * u64::from(self.scale.1) {
            // The picture changed size: every cursor is rebuilt at the new size.
            for entry in self.entries.values_mut() {
                if let Some(cursor) = entry.cursor.take() {
                    self.retired.push(cursor);
                }
                entry.failed = false;
            }
            self.scale = (num, den);
        }
        let entry = self.entries.get_mut(&id)?;
        if entry.cursor.is_none() && !entry.failed {
            // SAFETY: plain SDL calls on the UI thread; the surface is destroyed inside.
            match unsafe { create(entry, num, den) } {
                Ok(cursor) => entry.cursor = Some(cursor),
                Err(e) => {
                    eprintln!("Could not build the host cursor {id}: {e}");
                    entry.failed = true;
                }
            }
        }
        entry.cursor.map(CursorHandle)
    }

    /// Destroys the retired cursors except `keep` (the shape set on the window). Call after
    /// a new cursor has been set.
    pub fn purge(&mut self, keep: Option<CursorHandle>) {
        self.retired.retain(|&cursor| {
            if keep.is_some_and(|keep| keep.0 == cursor) {
                return true;
            }
            // SAFETY: created by SDL_CreateColorCursor and owned here.
            unsafe { SDL_DestroyCursor(cursor) };
            false
        });
    }

    /// Forgets every shape and destroys every cursor. The window gets SDL's default cursor
    /// back first, so none of them is in use.
    pub fn clear(&mut self) {
        // SAFETY: the default cursor is owned by SDL.
        unsafe { SDL_SetCursor(SDL_GetDefaultCursor()) };
        for entry in std::mem::take(&mut self.entries).into_values() {
            if let Some(cursor) = entry.cursor {
                self.retired.push(cursor);
            }
        }
        self.order.clear();
        self.scale = (1, 1);
        for cursor in self.retired.drain(..) {
            // SAFETY: created by SDL_CreateColorCursor, owned here, no longer the window's.
            unsafe { SDL_DestroyCursor(cursor) };
        }
    }
}

impl Drop for Cursors {
    fn drop(&mut self) {
        self.clear();
    }
}

/// # Safety
/// Must run on the UI thread with SDL initialised.
unsafe fn create(entry: &Entry, num: u32, den: u32) -> Result<*mut SDL_Cursor, String> {
    let (w, h) = scaled_size(entry.width, entry.height, num, den);
    let mut rgba = if (w, h) == (u32::from(entry.width), u32::from(entry.height)) {
        entry.rgba.clone()
    } else {
        scale_rgba(&entry.rgba, u32::from(entry.width), u32::from(entry.height), w, h)
    };
    // SAFETY: `rgba` holds w * h pixels of 4 bytes, outlives the surface (which does not own
    // it) and is only read; the cursor keeps its own copy of the pixels.
    unsafe {
        let surface = SDL_CreateSurfaceFrom(
            w as c_int,
            h as c_int,
            SDL_PIXELFORMAT_RGBA32,
            rgba.as_mut_ptr().cast(),
            (w * 4) as c_int,
        );
        if surface.is_null() {
            return Err(sdl_error("SDL_CreateSurfaceFrom"));
        }
        let cursor = SDL_CreateColorCursor(
            surface,
            scaled_hot_spot(entry.hot_x, w, num, den) as c_int,
            scaled_hot_spot(entry.hot_y, h, num, den) as c_int,
        );
        let error = cursor.is_null().then(|| sdl_error("SDL_CreateColorCursor"));
        SDL_DestroySurface(surface);
        match error {
            Some(e) => Err(e),
            None => Ok(cursor),
        }
    }
}
