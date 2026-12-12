//! ScreenCaptureKit display capture.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/sc_capture.mm (`SCCapture`: `copyShareableContent`,
//!          `findDisplayWithIDRetrying`, `captureVideo`, `startConfiguredStream`,
//!          `stream:didOutputSampleBuffer:ofType:`, `stream:didStopWithError:`,
//!          `stopCapture`), src/platform/macos/sc_capture_loop.cpp (stream start failure
//!          handling), src/platform/macos/display_helpers.mm (native pixel size)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Kept: the display's native pixel size, NV12 video range (`420v`) first with BGRA as
//! the fallback when the stream refuses it, the cursor shown (unless the station draws it: `show_cursor`),
//! `SCCaptureResolutionBest`,
//! aspect ratio preserved, `minimumFrameInterval` of 9/(fps*10) (slightly below 1/fps:
//! exactly 1/fps beats against WindowServer's clock and drops frames that arrive a
//! hair early), `queueDepth` 8, up to three one-second retries when the display is
//! not in the shareable content yet, no frame-status filtering (any sample with an
//! image buffer is a real update), and no wait for the stream-stop callback.
//! Different: frames go to a callback instead of Sunshine's capture loop (use
//! [`crate::slot::LatestSlot`] for latest-wins), and the callback gets the retained
//! `CMSampleBuffer` so the IOSurface stays valid while it is encoded.
//!
//! Starting needs the Screen Recording permission and shows the macOS prompt the first
//! time; nothing here is exercised by non-ignored tests.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, GlobalQueueIdentifier};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime};
use objc2_core_video::CVPixelBuffer;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSQualityOfService, NSThread};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
};

/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` ('420v').
pub const PIXEL_FORMAT_NV12: u32 = 0x3432_3076;
/// `kCVPixelFormatType_32BGRA` ('BGRA').
pub const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("ScreenCaptureKit: {0}")]
    Framework(String),
    #[error("display {0} is not in the shareable content (permission missing, or unplugged)")]
    DisplayNotFound(u32),
    #[error("display {0} has no size")]
    NoSize(u32),
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// `CGDirectDisplayID` from [`super::display::list`].
    pub display_id: u32,
    pub fps: u32,
    /// The display's current pixel size, resolved once by the caller and also given to the
    /// encoder, so capture and encoder cannot disagree after a mode change.
    pub width: u32,
    pub height: u32,
    /// Draw the cursor into the video. False when the station draws it itself.
    pub show_cursor: bool,
}

/// One captured frame.
pub struct CapturedFrame {
    /// Keeps the IOSurface alive; hold it until the encoder is done with the frame.
    pub sample: CFRetained<CMSampleBuffer>,
    pub pixel_buffer: CFRetained<CVPixelBuffer>,
    /// Microseconds since the first frame, from the sample's own presentation time.
    pub pts_us: u64,
    /// Time from the sample's host-clock presentation timestamp to delivery.
    pub capture_delay: Option<Duration>,
    pub pixel_format: u32,
}

/// A retained pixel buffer that other threads may hold or read.
///
/// The host keeps the last captured buffer so an idle screen can be sent again as a keyframe.
pub struct SharedPixelBuffer(CFRetained<CVPixelBuffer>);

// SAFETY: CVPixelBuffer is a reference-counted CoreVideo object; retaining, releasing and
// handing it to VideoToolbox are thread-safe, and nothing here mutates its pixels.
unsafe impl Send for SharedPixelBuffer {}
// SAFETY: see above; only shared reads go through `&SharedPixelBuffer`.
unsafe impl Sync for SharedPixelBuffer {}

impl SharedPixelBuffer {
    pub fn new(buffer: CFRetained<CVPixelBuffer>) -> Self {
        Self(buffer)
    }
}

impl std::ops::Deref for SharedPixelBuffer {
    type Target = CVPixelBuffer;

    fn deref(&self) -> &CVPixelBuffer {
        &self.0
    }
}

pub type FrameCallback = Arc<dyn Fn(CapturedFrame) + Send + Sync + 'static>;
/// Called once when the stream dies underneath us (display change, permission revoked).
pub type StopCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

/// Match the capture queue on a dedicated video producer thread. Never call this
/// from a shared executor or dispatch queue, since its thread may run other work.
pub fn prioritize_capture_thread() {
    NSThread::currentThread().setQualityOfService(NSQualityOfService::UserInitiated);
}

struct Ivars {
    on_frame: FrameCallback,
    on_stop: StopCallback,
    stopping: AtomicBool,
    first_pts_us: AtomicI64,
    pixel_format: u32,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "ECScreenStreamHandler"]
    #[ivars = Ivars]
    struct StreamHandler;

    unsafe impl NSObjectProtocol for StreamHandler {}

    unsafe impl SCStreamOutput for StreamHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // SAFETY: `sample` is valid for the duration of this callback.
            let (valid, image) = unsafe { (sample.is_valid(), sample.image_buffer()) };
            let Some(pixel_buffer) = image.filter(|_| valid) else {
                return;
            };
            let iv = self.ivars();
            // SAFETY: the sample is valid, and ScreenCaptureKit timestamps it on the host clock.
            let (t, delay_seconds) = unsafe {
                let pts = sample.presentation_time_stamp();
                let now = CMClock::host_time_clock().time();
                (pts, now.subtract(pts).seconds())
            };
            let (value, scale) = (t.value, t.timescale);
            let now_us = crate::timebase::ticks_to_us(value, scale);
            let first = match iv.first_pts_us.compare_exchange(
                i64::MIN,
                now_us,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => now_us,
                Err(first) => first,
            };
            // `retain` extends the sample's life past the callback.
            // SAFETY: `sample` is a live CF object; retain adds our own reference.
            let sample = unsafe { CFRetained::retain(std::ptr::NonNull::from(sample)) };
            (iv.on_frame)(CapturedFrame {
                sample,
                pixel_buffer,
                pts_us: (now_us - first).max(0) as u64,
                capture_delay: Duration::try_from_secs_f64(delay_seconds).ok(),
                pixel_format: iv.pixel_format,
            });
        }
    }

    unsafe impl SCStreamDelegate for StreamHandler {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            let iv = self.ivars();
            if iv.stopping.load(Ordering::SeqCst) {
                return;
            }
            (iv.on_stop)(error.localizedDescription().to_string());
        }
    }
);

impl StreamHandler {
    fn new(on_frame: FrameCallback, on_stop: StopCallback, pixel_format: u32) -> Retained<StreamHandler> {
        let this = Self::alloc().set_ivars(Ivars {
            on_frame,
            on_stop,
            stopping: AtomicBool::new(false),
            first_pts_us: AtomicI64::new(i64::MIN),
            pixel_format,
        });
        // SAFETY: NSObject's `init` on a freshly allocated, ivar-initialized object.
        unsafe { msg_send![super(this), init] }
    }
}

/// A running capture. Dropping it stops the stream.
pub struct Capture {
    stream: Retained<SCStream>,
    handler: Retained<StreamHandler>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
}

// SAFETY: SCStream is thread-safe; the handler's state is atomics and `Fn + Send + Sync`
// callbacks. We only call `stopCapture` from `Drop`.
unsafe impl Send for Capture {}

fn framework_error(prefix: &str, e: &NSError) -> CaptureError {
    CaptureError::Framework(format!("{prefix}: {}", e.localizedDescription()))
}

/// Blocks until ScreenCaptureKit hands back the shareable content (Sunshine `copyShareableContent`).
fn shareable_content() -> Result<Retained<SCShareableContent>, CaptureError> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: both pointers are either null or valid for the duration of the block;
        // `retain` takes our own reference before it returns.
        let result = unsafe {
            match Retained::retain(content) {
                Some(c) => Ok(c),
                None => Err(match error.as_ref() {
                    Some(e) => framework_error("getShareableContent", e),
                    None => CaptureError::Framework("getShareableContent returned nothing".into()),
                }),
            }
        };
        let _ = tx.send(result);
    });
    // SAFETY: the block lives through the call and ScreenCaptureKit copies it.
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    rx.recv_timeout(Duration::from_secs(30))
        .map_err(|_| CaptureError::Framework("getShareableContent timed out".into()))?
}

fn find_display(content: &SCShareableContent, id: u32) -> Option<Retained<SCDisplay>> {
    // SAFETY: plain property reads on live objects.
    unsafe { content.displays().iter().find(|d| d.displayID() == id) }
}

/// Finds the display, refreshing the shareable content up to three times a second apart
/// (Sunshine `findDisplayWithIDRetrying`).
fn find_display_retrying(id: u32) -> Result<Retained<SCDisplay>, CaptureError> {
    let mut content = shareable_content()?;
    if let Some(d) = find_display(&content, id) {
        return Ok(d);
    }
    for attempt in 1..=3 {
        tracing::warn!("display {id} not found in shareable content, refreshing ({attempt}/3)");
        std::thread::sleep(Duration::from_secs(1));
        content = shareable_content()?;
        if let Some(d) = find_display(&content, id) {
            return Ok(d);
        }
    }
    Err(CaptureError::DisplayNotFound(id))
}

fn configuration(
    width: u32,
    height: u32,
    fps: u32,
    pixel_format: u32,
    show_cursor: bool,
) -> Retained<SCStreamConfiguration> {
    // SAFETY: property setters on a freshly created configuration.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(width as usize);
        c.setHeight(height as usize);
        c.setPixelFormat(pixel_format);
        c.setShowsCursor(show_cursor);
        c.setCaptureResolution(SCCaptureResolutionType::Best);
        c.setPreservesAspectRatio(true);
        // Slightly below the target interval, see the module comment.
        c.setMinimumFrameInterval(CMTime::new(9, (fps.max(1) * 10) as i32));
        c.setQueueDepth(8);
        c
    }
}

fn start_stream(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    handler: &Retained<StreamHandler>,
    queue: &DispatchQueue,
) -> Result<Retained<SCStream>, CaptureError> {
    // SAFETY: objc2 message sends with valid arguments; `handler` implements both protocols.
    unsafe {
        let delegate = ProtocolObject::from_ref(&**handler);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            filter,
            config,
            Some(delegate),
        );
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&**handler),
                SCStreamOutputType::Screen,
                Some(queue),
            )
            .map_err(|e| framework_error("addStreamOutput", &e))?;

        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |error: *mut NSError| {
            let r = match error.as_ref() {
                Some(e) => Err(framework_error("startCapture", e)),
                None => Ok(()),
            };
            let _ = tx.send(r);
        });
        stream.startCaptureWithCompletionHandler(Some(&done));
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| CaptureError::Framework("startCapture timed out".into()))??;
        Ok(stream)
    }
}

impl Capture {
    /// Starts capturing `cfg.display_id` at its native pixel size.
    pub fn start(
        cfg: &CaptureConfig,
        on_frame: FrameCallback,
        on_stop: StopCallback,
    ) -> Result<Capture, CaptureError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(CaptureError::NoSize(cfg.display_id));
        }
        let sc_display = find_display_retrying(cfg.display_id)?;
        // SAFETY: building a filter from a live display and an empty exclusion list.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &sc_display,
                &NSArray::new(),
            )
        };
        // A late callback eats into the next frame's encode budget. Keep delivery
        // serial and give only capture and submission a user-initiated target.
        let target =
            DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated));
        let queue = DispatchQueue::new_with_target(
            "app.ecrancomun.capture",
            DispatchQueueAttr::SERIAL,
            Some(&target),
        );

        // NV12 first; BGRA when the runtime does not offer it.
        let mut last_err = None;
        for pixel_format in [PIXEL_FORMAT_NV12, PIXEL_FORMAT_BGRA] {
            let config = configuration(cfg.width, cfg.height, cfg.fps, pixel_format, cfg.show_cursor);
            // A fresh handler per attempt; the callbacks are shared.
            let handler = StreamHandler::new(on_frame.clone(), on_stop.clone(), pixel_format);
            match start_stream(&filter, &config, &handler, &queue) {
                Ok(stream) => {
                    tracing::info!(
                        "SCCapture stream configured: {}x{} @ {} fps, format {:#x}",
                        cfg.width,
                        cfg.height,
                        cfg.fps,
                        pixel_format
                    );
                    return Ok(Capture {
                        stream,
                        handler,
                        _queue: queue,
                        width: cfg.width,
                        height: cfg.height,
                        pixel_format,
                    });
                }
                Err(e) => {
                    tracing::warn!("capture with format {pixel_format:#x} failed: {e}");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.expect("two attempts were made"))
    }

    /// Stops the stream. Also done on drop.
    pub fn stop(&self) {
        self.handler.ivars().stopping.store(true, Ordering::SeqCst);
        let done = RcBlock::new(|_error: *mut NSError| {});
        // SAFETY: valid stream; the block is copied by ScreenCaptureKit.
        unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&done)) };
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}
