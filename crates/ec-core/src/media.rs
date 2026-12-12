//! Capture, encoding, and input seams for platform backends.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_proto::input::InputEvent;
use ec_proto::msg::{AudioCodec, Codec, DisplayInfo, Side, VideoLimits};
use tokio::sync::mpsc;

use crate::Result;
use crate::clock::now_us;

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub keyframe: bool,
    /// Capture timestamp in microseconds from [the session clock](crate::clock::now_us).
    pub pts_us: u64,
}

#[derive(Debug, Clone)]
pub struct VideoParams {
    pub display: DisplayInfo,
    pub codec: Codec,
    pub fps: u16,
    /// What the client asked for with `VideoLimits` before subscribing, if anything. A
    /// backend scales down to fit `max_width` x `max_height` (keeping the aspect ratio)
    /// and caps its bitrate at `max_kbps`; 0 means no limit. Backends may ignore it.
    pub limits: Option<VideoLimits>,
    /// The station asked for `CursorMode { client_side: true }` on this display: the backend
    /// leaves the cursor out of the video and, if it can read the cursor, delivers it through
    /// [`VideoStream::cursor`]. A backend that cannot returns `cursor: None` and keeps
    /// drawing it, as before.
    pub client_cursor: bool,
    /// Which side of the main display an extender screen goes (`DisplaySide`; right when the
    /// client did not say). Only extender screens use it; a side change while the screen
    /// exists applies when the extender subscribes again.
    pub side: Side,
    pub control: StreamControl,
}

/// Synchronized wake-up signal shared by [`StreamControl`] and backend workers.
///
/// Writers publish state transitions (clearing `paused`, setting `keyframe_request`,
/// setting a worker's `stop` flag) and then call [`notify`](Self::notify). Because the
/// wait path checks its predicate under the same mutex that `notify` increments `seq`
/// under, a wake-up racing with a check cannot be missed.
#[derive(Debug, Default)]
pub struct StreamWake {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl StreamWake {
    pub fn seq(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn notify(&self) {
        let mut seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.cv.notify_all();
    }

    /// Waits up to `timeout` while `predicate()` remains true, returning early if
    /// [`notify`](Self::notify) runs or `predicate()` becomes false.
    pub fn wait_timeout_while(&self, timeout: Duration, predicate: impl FnMut() -> bool) {
        let seen = self.seq();
        self.wait_timeout_while_unchanged(seen, timeout, predicate);
    }

    /// Waits up to `timeout` while [`seq`](Self::seq) still equals `seen` and `predicate()`
    /// remains true. Callers that snapshot `seq()` before checking state avoid busy-spinning
    /// when a flag stays set across an unsuccessful retry while still waking immediately on
    /// any concurrent notification.
    pub fn wait_timeout_while_unchanged(
        &self,
        seen: u64,
        timeout: Duration,
        mut predicate: impl FnMut() -> bool,
    ) {
        let mut guard = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != seen || !predicate() {
            return;
        }
        let deadline = Instant::now() + timeout;
        while *guard == seen && predicate() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (next, res) = self.cv.wait_timeout(guard, remaining).unwrap_or_else(|e| e.into_inner());
            guard = next;
            if res.timed_out() {
                break;
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StreamControl {
    /// True while nobody is watching this stream.
    pub paused: Arc<AtomicBool>,
    /// The current target bitrate in bits per second, or 0 for the backend default.
    pub bitrate_bps: Arc<AtomicU32>,
    /// The actual bitrate currently applied by the platform encoder (0 if unknown/synthetic),
    /// reported for live link-stats telemetry when congestion control leaves `bitrate_bps` at 0.
    pub applied_bitrate_bps: Arc<AtomicU32>,
    /// Notified when `paused` changes, a keyframe is requested, or a stream shuts down.
    pub wake: Arc<StreamWake>,
}

impl StreamControl {
    /// Wakes workers waiting on this stream's state. Call after updating the relevant atomic.
    pub fn notify(&self) {
        self.wake.notify();
    }

    /// Waits up to `timeout` while `paused` stays true and `stop` stays clear.
    pub fn wait_while_paused(&self, stop: &AtomicBool, timeout: Duration) {
        self.wait_timeout_while(stop, timeout, || self.paused.load(Ordering::SeqCst));
    }

    /// Waits up to `timeout` while `predicate()` stays true and `stop` stays clear.
    pub fn wait_timeout_while(
        &self,
        stop: &AtomicBool,
        timeout: Duration,
        mut predicate: impl FnMut() -> bool,
    ) {
        self.wake.wait_timeout_while(timeout, || !stop.load(Ordering::Acquire) && predicate());
    }

    /// Waits up to `timeout` while `wake` has not advanced past `seen`, `stop` stays clear,
    /// and `predicate()` stays true.
    pub fn wait_timeout_if_unchanged(
        &self,
        stop: &AtomicBool,
        seen: u64,
        timeout: Duration,
        mut predicate: impl FnMut() -> bool,
    ) {
        self.wake
            .wait_timeout_while_unchanged(seen, timeout, || !stop.load(Ordering::Acquire) && predicate());
    }
}

/// The protocol id of a host's first extender screen: fixed, so a monitor plugged in later
/// does not move it. Real displays take ids 0..16; extender screens (virtual displays made
/// for an extender device) follow from here, see [`extender_ids`].
pub const EXTENDER_DISPLAY_BASE: u8 = 16;

/// How many extender screens one host can serve at once.
pub const MAX_EXTENDERS: u8 = 2;

/// The protocol ids a host can give its extender screens: `EXTENDER_DISPLAY_BASE` and the
/// next `MAX_EXTENDERS - 1`.
pub fn extender_ids() -> std::ops::Range<u8> {
    EXTENDER_DISPLAY_BASE..EXTENDER_DISPLAY_BASE + MAX_EXTENDERS
}

/// The size a backend should encode at: the display's size scaled down to fit the client's
/// `VideoLimits` (0 = no limit on that side), keeping the aspect ratio, never scaled up, and
/// rounded down to even numbers (4:2:0 video). Without limits the display's size unchanged.
pub fn fit_to_limits(width: u32, height: u32, limits: Option<&VideoLimits>) -> (u32, u32) {
    let even = |v: u64| (v.min(u64::from(u32::MAX)) as u32 & !1).max(2);
    if width == 0 || height == 0 {
        return (even(u64::from(width)), even(u64::from(height)));
    }
    let Some(l) = limits else { return (even(u64::from(width)), even(u64::from(height))) };
    let max_w = if l.max_width == 0 { width } else { u32::from(l.max_width).min(width) };
    let max_h = if l.max_height == 0 { height } else { u32::from(l.max_height).min(height) };
    if max_w >= width && max_h >= height {
        return (even(u64::from(width)), even(u64::from(height)));
    }
    // Scale by the tighter side; u64 avoids overflow.
    let (w, h) = (u64::from(width), u64::from(height));
    let (fw, fh) = if u64::from(max_w) * h <= u64::from(max_h) * w {
        (u64::from(max_w), u64::from(max_w) * h / w)
    } else {
        (u64::from(max_h) * w / h, u64::from(max_h))
    };
    (even(fw), even(fh))
}

/// The host's cursor as a backend reads it: a new image, or where the cursor is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorUpdate {
    /// A cursor image the station has not seen. `rgba` is straight RGBA8, row-major,
    /// `width * height * 4` bytes, at most 256x256 (the host drops anything else).
    Shape { id: u32, width: u16, height: u16, hot_x: u16, hot_y: u16, rgba: Vec<u8> },
    /// The cursor's position in the display scaled to `ref_width` x `ref_height` (like
    /// `Input::MousePosition`), the shape to draw and whether it is shown.
    State { x: u16, y: u16, ref_width: u16, ref_height: u16, shape_id: u32, visible: bool },
}

pub struct VideoStream {
    /// Use a small bounded channel and drop frames when it fills. If a drop
    /// breaks the reference chain, send a keyframe before resuming inter-frames.
    pub frames: mpsc::Receiver<EncodedFrame>,
    /// The host sets this to request a keyframe. The backend clears it when
    /// handling the request and always begins the stream with a keyframe.
    pub keyframe_request: Arc<AtomicBool>,
    /// Dropping this stops capture and encoding.
    pub guard: Box<dyn Send>,
    /// The cursor, when the backend delivers it instead of drawing it into the video
    /// (`None`: it draws the cursor itself). Only set when `VideoParams::client_cursor`
    /// is true. The stream starts with the current `Shape` and then a `State`; after that a
    /// `Shape` only when the image changes and a `State` whenever anything changed. Use a small
    /// bounded channel and drop a `State` when it fills: the host sends only the latest one.
    /// The host re-sends what it last saw whenever the session resumes.
    pub cursor: Option<mpsc::Receiver<CursorUpdate>>,
}

pub struct AudioStream {
    /// Use a small bounded channel. Audio packets always set `keyframe`.
    pub frames: mpsc::Receiver<EncodedFrame>,
    /// Dropping this stops capture and encoding.
    pub guard: Box<dyn Send>,
}

/// Starts streams synchronously. Backends should keep startup and guard drop
/// short and run capture and encoding on their own workers as needed.
/// A video backend should stop capturing and encoding while `VideoParams::control`
/// is paused and apply bitrate changes to its running encoder when supported.
pub trait MediaBackend: Send + Sync + 'static {
    fn video_codecs(&self) -> Vec<Codec>;
    fn audio_codecs(&self) -> Vec<AudioCodec>;
    fn start_video(&self, p: &VideoParams) -> Result<VideoStream>;
    fn start_audio(&self) -> Result<AudioStream>;
}

/// Input submission is serialized with session cleanup. `inject` must return
/// promptly. Sinks with blocking OS calls must queue events in order for a
/// worker outside the async runtime.
pub trait InputSink: Send + Sync + 'static {
    fn inject(&self, ev: &InputEvent);
}

pub struct NoopInputSink;

impl InputSink for NoopInputSink {
    fn inject(&self, _: &InputEvent) {}
}

#[derive(Debug, Clone)]
pub struct SyntheticBackend {
    pub frame_bytes: usize,
    pub keyframe_bytes: usize,
    pub audio_frame_bytes: usize,
    pub audio_interval: Duration,
}

impl Default for SyntheticBackend {
    fn default() -> Self {
        Self {
            frame_bytes: 40_000,
            keyframe_bytes: 250_000,
            audio_frame_bytes: 240,
            audio_interval: Duration::from_millis(10),
        }
    }
}

impl MediaBackend for SyntheticBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::Synthetic]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Synthetic]
    }

    fn start_video(&self, p: &VideoParams) -> Result<VideoStream> {
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let request = keyframe_request.clone();
        let paused = p.control.paused.clone();
        let frame_bytes = self.frame_bytes;
        let keyframe_bytes = self.keyframe_bytes;
        let (cursor, cursor_task) = if p.client_cursor {
            let (rx, task) = synthetic_cursor(&p.display);
            (Some(rx), Some(task))
        } else {
            (None, None)
        };
        let (frames, guard) = synthetic_stream(Duration::from_secs(1) / u32::from(p.fps.max(1)), move || {
            if paused.load(Ordering::SeqCst) {
                return None;
            }
            let keyframe = request.swap(false, Ordering::SeqCst);
            Some((keyframe, if keyframe { keyframe_bytes } else { frame_bytes }))
        });
        let guard: Box<dyn Send> = Box::new((guard, cursor_task));
        Ok(VideoStream { frames, keyframe_request, guard, cursor })
    }

    fn start_audio(&self) -> Result<AudioStream> {
        let frame_bytes = self.audio_frame_bytes;
        let (frames, guard) = synthetic_stream(self.audio_interval, move || Some((true, frame_bytes)));
        Ok(AudioStream { frames, guard })
    }
}

fn synthetic_stream(
    interval: Duration,
    frame: impl Fn() -> Option<(bool, usize)> + Send + 'static,
) -> (mpsc::Receiver<EncodedFrame>, Box<dyn Send>) {
    let (tx, rx) = mpsc::channel(4);
    let task = tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut index = 0u32;
        loop {
            tick.tick().await;
            let slot = match tx.try_reserve() {
                Ok(slot) => slot,
                Err(mpsc::error::TrySendError::Full(_)) => continue,
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            };
            let Some((keyframe, len)) = frame() else { continue };
            let pts_us = now_us();
            slot.send(EncodedFrame { data: synthetic_frame(index, len).into(), keyframe, pts_us });
            index = index.wrapping_add(1);
        }
    });
    (rx, Box::new(AbortOnDrop(task.abort_handle())))
}

/// How often the synthetic cursor moves.
const SYNTHETIC_CURSOR_INTERVAL: Duration = Duration::from_millis(16);
/// Ticks of one lap of the synthetic cursor around its circle (two seconds).
const SYNTHETIC_CURSOR_LAP: u32 = 125;
const SYNTHETIC_CURSOR_SHAPE_ID: u32 = 1;

/// A 16x16 arrow: white inside, black on its left and right edges, hot spot at the tip.
pub fn synthetic_cursor_shape() -> CursorUpdate {
    const SIDE: usize = 16;
    let mut rgba = vec![0u8; SIDE * SIDE * 4];
    for y in 0..SIDE {
        // The arrow widens by one pixel every second row, down to eight pixels.
        let right = (y / 2).min(7);
        for x in 0..=right {
            let px = if x == 0 || x == right { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
            rgba[(y * SIDE + x) * 4..][..4].copy_from_slice(&px);
        }
    }
    CursorUpdate::Shape { id: SYNTHETIC_CURSOR_SHAPE_ID, width: 16, height: 16, hot_x: 0, hot_y: 0, rgba }
}

/// The synthetic cursor: its shape once, then a state every 16 ms moving along a circle
/// around the middle of the display. Dropping the guard stops it.
fn synthetic_cursor(display: &DisplayInfo) -> (mpsc::Receiver<CursorUpdate>, AbortOnDrop) {
    let (ref_width, ref_height) = (display.width.max(1), display.height.max(1));
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(async move {
        if tx.send(synthetic_cursor_shape()).await.is_err() {
            return;
        }
        let (cx, cy) = (f32::from(ref_width) / 2.0, f32::from(ref_height) / 2.0);
        let radius = f32::from(ref_width.min(ref_height)) / 8.0;
        let mut tick = tokio::time::interval(SYNTHETIC_CURSOR_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut step = 0u32;
        loop {
            tick.tick().await;
            let angle =
                std::f32::consts::TAU * (step % SYNTHETIC_CURSOR_LAP) as f32 / SYNTHETIC_CURSOR_LAP as f32;
            step = step.wrapping_add(1);
            let state = CursorUpdate::State {
                x: (cx + radius * angle.cos()).round() as u16,
                y: (cy + radius * angle.sin()).round() as u16,
                ref_width,
                ref_height,
                shape_id: SYNTHETIC_CURSOR_SHAPE_ID,
                visible: true,
            };
            match tx.try_send(state) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    });
    (rx, AbortOnDrop(task.abort_handle()))
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Deterministic synthetic frame. The first four bytes carry `seed` and every other byte
/// depends on it, so [`synthetic_frame_intact`] needs nothing but the payload: the seed is
/// the backend's own counter, which restarts with each stream, not the wire frame index.
pub fn synthetic_frame(seed: u32, len: usize) -> Vec<u8> {
    let mix = seed.wrapping_mul(2_654_435_761);
    (0..len)
        .map(|i| match seed.to_le_bytes().get(i) {
            Some(&byte) => byte,
            None => (mix.wrapping_add(i as u32 * 31) >> 3) as u8,
        })
        .collect()
}

/// True if `data` is a [`synthetic_frame`] that arrived whole and unchanged.
pub fn synthetic_frame_intact(data: &[u8]) -> bool {
    let Some(seed) = data.first_chunk::<4>() else { return false };
    data == synthetic_frame(u32::from_le_bytes(*seed), data.len())
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    fn limits(w: u16, h: u16) -> VideoLimits {
        VideoLimits { display_id: 0, max_width: w, max_height: h, max_kbps: 0 }
    }

    #[test]
    fn scales_down_keeping_aspect_never_up_and_even() {
        assert_eq!(fit_to_limits(2560, 1440, None), (2560, 1440));
        assert_eq!(fit_to_limits(2560, 1440, Some(&limits(1920, 1080))), (1920, 1080));
        assert_eq!(fit_to_limits(2560, 1440, Some(&limits(0, 0))), (2560, 1440));
        assert_eq!(fit_to_limits(1920, 1080, Some(&limits(2560, 1440))), (1920, 1080));
        // A 16:10 display into a 16:9 box: the height decides.
        assert_eq!(fit_to_limits(2880, 1800, Some(&limits(1920, 1080))), (1728, 1080));
        // Only a width limit; odd results round down to even.
        assert_eq!(fit_to_limits(3024, 1964, Some(&limits(1280, 0))), (1280, 830));
        // Odd native sizes become even even without limits; no division by zero.
        assert_eq!(fit_to_limits(1728, 1117, None), (1728, 1116));
        assert_eq!(fit_to_limits(0, 1080, Some(&limits(1920, 720))), (2, 1080));
    }

    #[test]
    fn stream_control_wakes_immediately_on_resume_and_on_stop_while_paused() {
        let control = StreamControl::default();
        control.paused.store(true, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));

        // Unpause wakes a parked worker far sooner than its 2s timeout.
        let c1 = control.clone();
        let s1 = stop.clone();
        let started = Instant::now();
        let t1 = std::thread::spawn(move || {
            c1.wait_while_paused(&s1, Duration::from_secs(2));
        });
        std::thread::sleep(Duration::from_millis(20));
        control.paused.store(false, Ordering::SeqCst);
        control.notify();
        t1.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500), "unpause should wake immediately");

        // Shutdown while paused also wakes immediately and never strands teardown.
        control.paused.store(true, Ordering::SeqCst);
        let c2 = control.clone();
        let s2 = stop.clone();
        let started = Instant::now();
        let t2 = std::thread::spawn(move || {
            c2.wait_while_paused(&s2, Duration::from_secs(2));
        });
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::SeqCst);
        control.notify();
        t2.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500), "stop while paused should wake immediately");
    }

    #[test]
    fn stream_wake_unchanged_sleeps_without_spin_and_wakes_on_concurrent_notify() {
        let control = StreamControl::default();
        let stop = Arc::new(AtomicBool::new(false));

        // Unchanged seq sleeps the requested duration instead of busy-spinning.
        let snap = control.wake.seq();
        let started = Instant::now();
        control.wait_timeout_if_unchanged(&stop, snap, Duration::from_millis(25), || true);
        assert!(
            started.elapsed() >= Duration::from_millis(18),
            "unchanged seq should wait instead of spinning: {:?}",
            started.elapsed()
        );

        // A notify between snapshotting seq and waiting returns immediately.
        let snap = control.wake.seq();
        control.notify();
        let started = Instant::now();
        control.wait_timeout_if_unchanged(&stop, snap, Duration::from_secs(2), || true);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "advanced seq should wake immediately: {:?}",
            started.elapsed()
        );
    }
}
