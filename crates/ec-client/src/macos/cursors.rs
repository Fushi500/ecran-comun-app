//! Host cursor shapes rendered as native Retina-crisp `NSCursor` objects.
//!
//! Straight RGBA shapes arrive once per shape id. We wrap the RGBA pixels in an
//! `NSBitmapImageRep` (non-premultiplied RGBA) inside an `NSImage` whose logical size in
//! points equals the scaled cursor size (`host_px * video_points / host_ref_px`), so macOS
//! displays crisp HiDPI cursors on Retina monitors without blurring.

use std::collections::{BTreeMap, VecDeque};
use std::ptr;

use ec_platform::cursor_map::{scaled_hot_spot, scaled_size};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{NSBitmapFormat, NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSImage};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::NSInteger;

/// Maximum cached cursor shapes per active host.
const MAX_SHAPES: usize = 32;

struct Entry {
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    rgba: Vec<u8>,
    cursor: Option<Retained<NSCursor>>,
    failed: bool,
}

/// Cache of host cursor shapes converted to `NSCursor` for the current scale factor.
/// Must be used on the macOS main thread.
pub struct Cursors {
    entries: BTreeMap<u32, Entry>,
    order: VecDeque<u32>,
    scale: (u32, u32),
}

impl Default for Cursors {
    fn default() -> Self {
        Self::new()
    }
}

impl Cursors {
    pub fn new() -> Self {
        Self { entries: BTreeMap::new(), order: VecDeque::new(), scale: (1, 1) }
    }

    /// Stores a shape by id, replacing any existing entry with the same id.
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
        self.entries.remove(&id);
    }

    /// Returns the `NSCursor` for `id` scaled to `num / den` (window points per host pixel).
    pub fn get(&mut self, id: u32, num: u32, den: u32) -> Option<Retained<NSCursor>> {
        if num == 0 || den == 0 {
            return None;
        }
        if u64::from(self.scale.0) * u64::from(den) != u64::from(num) * u64::from(self.scale.1) {
            for entry in self.entries.values_mut() {
                entry.cursor = None;
                entry.failed = false;
            }
            self.scale = (num, den);
        }
        let entry = self.entries.get_mut(&id)?;
        if entry.cursor.is_none() && !entry.failed {
            match build_cursor(entry, num, den) {
                Some(cursor) => entry.cursor = Some(cursor),
                None => {
                    eprintln!("Could not build host cursor {id}");
                    entry.failed = true;
                }
            }
        }
        entry.cursor.clone()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.scale = (1, 1);
    }
}

fn build_cursor(entry: &Entry, num: u32, den: u32) -> Option<Retained<NSCursor>> {
    let pw = usize::from(entry.width);
    let ph = usize::from(entry.height);
    let (lw, lh) = scaled_size(entry.width, entry.height, num, den);
    let hx = scaled_hot_spot(entry.hot_x, lw, num, den);
    let hy = scaled_hot_spot(entry.hot_y, lh, num, den);

    // Allocate an AppKit-owned bitmap rep (`planes = NULL`) and copy the straight RGBA bytes
    // into it so `NSBitmapImageRep` owns its pixel memory for the lifetime of the `NSCursor`.
    // SAFETY: valid bitmap dimensions, RGBA8 non-premultiplied format, copying exact byte count.
    unsafe {
        let rep = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            ptr::null_mut(),
            pw as NSInteger,
            ph as NSInteger,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            (pw * 4) as NSInteger,
            32,
        )?;
        let dst = rep.bitmapData();
        if dst.is_null() {
            return None;
        }
        ptr::copy_nonoverlapping(entry.rgba.as_ptr(), dst, entry.rgba.len());

        let logical_size = CGSize { width: f64::from(lw), height: f64::from(lh) };
        let image = NSImage::initWithSize(NSImage::alloc(), logical_size);
        image.addRepresentation(&rep);
        Some(NSCursor::initWithImage_hotSpot(
            NSCursor::alloc(),
            &image,
            CGPoint { x: f64::from(hx), y: f64::from(hy) },
        ))
    }
}
