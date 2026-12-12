//! The host cursor as data: position, visibility and image, polled from the window server,
//! so a station can draw the cursor itself while ScreenCaptureKit leaves it out of the video.
//!
//! One thread per stream polls at 250 Hz (4 ms):
//! - position: `CGEventCreate` with no source, `CGEventGetLocation` (global points), converted
//!   to the captured display's pixels by [`crate::cursor_math::point_to_pixel`], the same
//!   convention as `Input::MousePosition`;
//! - visibility: hidden while the cursor is outside the captured display. The system's own
//!   hide state is NOT read: `CGCursorIsVisible` is marked "No longer supported" in
//!   the CoreGraphics headers and the bindings, so the cursor counts as visible whenever it
//!   is on the display. A cursor that an app hides while typing therefore stays drawn.
//! - shape: `NSCursor.currentSystemCursor` (image and hot spot), rendered into an RGBA8
//!   bitmap at the display's backing scale, at most 256x256, straight alpha. The shape is read
//!   every [`SHAPE_EVERY`] ticks (20 ms), not every tick, because it needs an image render and
//!   the cursor image rarely changes. The shape id is a hash of the pixels, size and hot spot.
//!
//! Known risks, to be measured on a Mac (this file was written without compiling it):
//! - `currentSystemCursor` is deprecated ("will always be nil in a future version of macOS").
//!   When it returns nil, the 16x16 fallback arrow is sent; nothing else is used (private
//!   change counters such as `CGSCurrentCursorSeed` are off limits).
//! - AppKit does not promise thread safety for `NSCursor`. objc2 does not mark these classes
//!   main-thread-only and the calls only read, so the poller makes them from its own thread
//!   inside an autorelease pool. If that misbehaves on the Mac, the fallback is a dispatch to
//!   the main queue, which the host process does not run a loop for today.
//! - A cursor image can be an `NSImage` with several representations; `CGImageForProposedRect`
//!   picks the best one for a proposed rectangle of the target pixel size (so a 2x
//!   representation is used on a Retina display) and the render scales it to the target size.
//! - Every AppKit call runs inside `objc2::exception::catch`: an Objective-C exception is
//!   logged once and the poller goes on with the last shape or the fallback arrow.

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGEvent, CGImage, CGImageAlphaInfo,
};

use super::display;
use crate::cursor_math::{
    CursorEvent, CursorTracker, Delivery, ShapeData, fallback_arrow, point_to_pixel, shape_target,
    unpremultiply,
};

/// Time between two position reads (250 Hz).
const POLL_INTERVAL: Duration = Duration::from_millis(4);
/// While the stream is paused nobody is watching: park this long and send nothing. The host's
/// unpause path wakes the thread through [`CursorPoller::waker`].
const PAUSED_INTERVAL: Duration = Duration::from_millis(100);
/// The shape is read every this many ticks (20 ms).
const SHAPE_EVERY: u32 = 5;

#[derive(Debug, Clone)]
pub struct CursorConfig {
    /// `CGDirectDisplayID` of the captured display.
    pub display_id: u32,
    /// The display's native pixel size (the reference size of the reported positions).
    pub width: u32,
    pub height: u32,
}

/// Dropping it stops the poller thread; it ends within one poll interval on its own.
pub struct CursorPoller {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CursorPoller {
    fn drop(&mut self) {
        // Signal and return, like the other stream guards: no waiting in a drop.
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
        }
    }
}

impl CursorPoller {
    /// Starts polling. `deliver` gets each change (the shape, then the state) and says
    /// whether it was taken; `paused` silences the poller while nobody watches.
    pub fn start(
        cfg: &CursorConfig,
        paused: Arc<AtomicBool>,
        deliver: impl FnMut(CursorEvent) -> Delivery + Send + 'static,
    ) -> std::io::Result<CursorPoller> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            let cfg = cfg.clone();
            std::thread::Builder::new()
                .name("ec-cursor".into())
                .spawn(move || run(&cfg, &paused, &stop, deliver))?
        };
        Ok(CursorPoller { stop, thread: Some(thread) })
    }

    /// The poller's thread. Unparking it ends the paused wait at once: call it when `paused`
    /// turns false, or the first position goes out up to [`PAUSED_INTERVAL`] late.
    pub fn waker(&self) -> Option<std::thread::Thread> {
        self.thread.as_ref().map(|thread| thread.thread().clone())
    }
}

fn run(
    cfg: &CursorConfig,
    paused: &AtomicBool,
    stop: &AtomicBool,
    mut deliver: impl FnMut(CursorEvent) -> Delivery,
) {
    let mut tracker = CursorTracker::default();
    let mut shape: Option<ShapeData> = None;
    // Starts due, so the first tick reads the shape.
    let mut since_shape = SHAPE_EVERY;
    let mut next = Instant::now();
    let mut log = ShapeLog::default();
    let mut fallback = false;
    while !stop.load(Ordering::SeqCst) {
        if paused.load(Ordering::SeqCst) {
            std::thread::park_timeout(PAUSED_INTERVAL);
            // Whatever changed while paused is noticed on the first tick after the resume.
            since_shape = SHAPE_EVERY;
            next = Instant::now();
            continue;
        }
        next += POLL_INTERVAL;
        match next.checked_duration_since(Instant::now()) {
            Some(wait) => std::thread::sleep(wait),
            // Behind schedule: resync instead of polling in a burst.
            None => next = Instant::now(),
        }
        let bounds = display::bounds(cfg.display_id);
        let Some(location) = global_location() else { continue };
        let Some(position) = point_to_pixel(location.x, location.y, bounds, cfg.width, cfg.height) else {
            continue;
        };
        if since_shape >= SHAPE_EVERY || shape.is_none() {
            since_shape = 0;
            let scale = if bounds.w > 0.0 { f64::from(cfg.width) / bounds.w } else { 1.0 };
            // The exception is caught inside the pool, so the pool is left normally.
            let read = autoreleasepool(|_| objc2::exception::catch(AssertUnwindSafe(|| read_shape(scale))));
            let read = match read {
                Ok(read) => read,
                Err(exception) => {
                    log.exception(exception.as_deref());
                    None
                }
            };
            match read {
                Some(read) => {
                    shape = Some(read);
                    fallback = false;
                }
                // Nothing read and nothing known yet: the fallback arrow until a read works.
                None if shape.is_none() => {
                    shape = Some(fallback_arrow());
                    fallback = true;
                }
                None => {}
            }
            log.source(fallback);
        }
        since_shape += 1;
        let Some(shape) = shape.as_ref() else { continue };
        // `CGCursorIsVisible` is unsupported (see the module comment): visible when on the display.
        if !tracker.step(position, true, shape, &mut deliver) {
            break;
        }
    }
}

/// Logs, once each, that a real cursor shape is in use, that the fallback arrow is, and that
/// AppKit raised an exception.
#[derive(Default)]
struct ShapeLog {
    real: bool,
    fallback: bool,
    exception: bool,
}

impl ShapeLog {
    fn source(&mut self, fallback_in_use: bool) {
        if !fallback_in_use && !self.real {
            self.real = true;
            tracing::info!("cursor shape: read from the system cursor");
        } else if fallback_in_use && !self.fallback {
            self.fallback = true;
            tracing::warn!("cursor shape: the system cursor is unavailable, sending the fallback arrow");
        }
    }

    fn exception(&mut self, exception: Option<&objc2::exception::Exception>) {
        if !self.exception {
            self.exception = true;
            tracing::warn!("AppKit raised an exception reading the cursor shape: {exception:?}");
        }
    }
}

/// The global mouse location in points, from a source-less event, so no stale state is reused.
fn global_location() -> Option<CGPoint> {
    let event = CGEvent::new(None)?;
    Some(CGEvent::location(Some(&event)))
}

/// The system cursor rendered at `scale` pixels per point; `None` when AppKit has no cursor or
/// the image cannot be drawn.
fn read_shape(scale: f64) -> Option<ShapeData> {
    #[allow(deprecated)]
    let cursor = NSCursor::currentSystemCursor()?;
    let image = cursor.image();
    let hot = cursor.hotSpot();
    let size = image.size();
    let target = shape_target(size.width, size.height, hot.x, hot.y, scale)?;
    // A proposed rectangle of the target pixel size makes AppKit pick the representation that
    // fits it (the 2x one on a Retina display); it may adjust the rectangle, which is unused.
    let mut proposed =
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(f64::from(target.width), f64::from(target.height)));
    // SAFETY: `proposed` is a valid rectangle that outlives the call; no context or hints are
    // allowed; the call only reads `image`.
    let cg_image = unsafe { image.CGImageForProposedRect_context_hints(&raw mut proposed, None, None) }?;
    let rgba = render(&cg_image, target.width as usize, target.height as usize)?;
    Some(ShapeData::new(target.width as u16, target.height as u16, target.hot_x, target.hot_y, rgba))
}

/// Draws `image` scaled into a `width` x `height` RGBA8 bitmap and returns straight alpha.
fn render(image: &CGImage, width: usize, height: usize) -> Option<Vec<u8>> {
    let space = CGColorSpace::new_device_rgb()?;
    let mut buffer = vec![0u8; width * height * 4];
    // SAFETY: `buffer` holds `height` rows of `width * 4` bytes, 8 bits per component, as the
    // arguments say, and outlives `context`, which is dropped before the buffer is read.
    let context = unsafe {
        CGBitmapContextCreate(
            buffer.as_mut_ptr().cast::<c_void>(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width as f64, height as f64));
    CGContext::draw_image(Some(&context), rect, Some(image));
    drop(context);
    unpremultiply(&mut buffer);
    Some(buffer)
}
