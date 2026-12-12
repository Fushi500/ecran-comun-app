//! macOS host backend: ScreenCaptureKit capture, VideoToolbox HEVC, Core Audio tap and
//! CGEvent input, behind the `ec_core::media` seams.
//!
//! The idle-screen repeat (a kept frame is encoded again when the capture is silent) follows
//! Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/sc_capture_loop.cpp (on a poll timeout the loop pushes the
//!          previous frame again, "so the pipeline can repeat the previous frame")
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Different: Sunshine repeats on every timeout; here a repeat happens when a keyframe is
//! wanted, followed by a short run of repeated delta frames so the client notices a lost
//! keyframe from a later frame index and asks again (see `submit.rs`).

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_core::clock::now_us;
use ec_core::media::{
    AudioStream, CursorUpdate, EXTENDER_DISPLAY_BASE, EncodedFrame, InputSink, MediaBackend, StreamControl,
    StreamWake, SyntheticBackend, VideoParams, VideoStream, extender_ids,
};
use ec_core::proto::input::{Input, InputEvent, MouseButton};
use ec_core::proto::msg::{AudioCodec, Codec, DisplayInfo, Side};
use ec_platform::cursor_math::{CursorEvent, Delivery};
use ec_platform::inject::Rect;
use ec_platform::macos::audio::{SystemAudioTap, TapConfig};
use ec_platform::macos::capture::{Capture, CaptureConfig, SharedPixelBuffer, prioritize_capture_thread};
use ec_platform::macos::cursor::{CursorConfig, CursorPoller};
use ec_platform::macos::encode::{EncoderConfig, EncoderEvent, HevcEncoder};
use ec_platform::macos::input::{MacInjector, new_injector};
use ec_platform::macos::virtual_display::{self, Helper, Spec};
use ec_platform::macos::{display, permissions, synthetic};
use tokio::sync::mpsc;

use crate::HostBackend;
use crate::submit::{Encode, Submitter, idle_tail_for_fps};

/// Frames queued for the network. Small on purpose: a full channel drops the frame.
const CHANNEL_DEPTH: usize = 4;
/// Frames VideoToolbox may hold before new ones are dropped instead of queued.
const MAX_IN_FLIGHT: usize = 2;
const STATS_PERIOD: Duration = Duration::from_secs(10);
const MAX_TIMING_SAMPLES: usize = 4096;

use ec_core::{Error, Result};

fn fail(message: impl std::fmt::Display) -> Error {
    Error::Protocol(message.to_string())
}

/// The real backend, or the permission that is missing. Never prompts. `view_only` serves
/// capture and audio without input injection, so Accessibility is not needed.
pub fn backend(view_only: bool) -> std::result::Result<HostBackend, String> {
    let state = permissions::check();
    let mut missing = Vec::new();
    if !state.screen_capture {
        missing.push("Screen Recording");
    }
    if !state.accessibility && !view_only {
        missing.push("Accessibility");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing macOS permission: {}. Grant it to the app \"Ecran comun\" (see scripts/macos/README.md; \
             run `open \"$HOME/ecran-comun/Ecran comun.app\" --args host --request-permissions` once, at the Mac). \
             Use `host --synthetic` or `host --synthetic-hevc` to test the network without permissions",
            missing.join(" and ")
        ));
    }
    let listed = display::list();
    if listed.is_empty() {
        return Err("macOS reports no active display".into());
    }
    // Main display first (`display::list` sorts it), so protocol display 0 is the main one.
    let displays: Vec<(u8, u32)> = listed
        .iter()
        .take(usize::from(EXTENDER_DISPLAY_BASE))
        .enumerate()
        .map(|(i, d)| (i as u8, d.id))
        .collect();
    let mut infos: Vec<DisplayInfo> = listed.iter().zip(&displays).map(|(d, (id, _))| d.info(*id)).collect();
    // The extender screens: virtual displays made when an extender subscribes to one.
    if virtual_display::available() {
        infos.extend(extender_ids().map(|id| DisplayInfo {
            id,
            name: format!("Extender {} (virtual)", id - EXTENDER_DISPLAY_BASE + 1),
            width: EXTENDER_DEFAULT.0 as u16,
            height: EXTENDER_DEFAULT.1 as u16,
            refresh_hz: 60,
            is_virtual: true,
        }));
    }
    let displays = Arc::new(Mutex::new(DisplayMap::new(displays)));
    let input = (!view_only).then(|| MacInput::start(displays.clone()));
    let input_tx = input.as_ref().and_then(MacInput::sender);
    Ok(HostBackend {
        displays: infos,
        input: match input {
            Some(input) => Arc::new(input),
            None => Arc::new(ec_core::media::NoopInputSink),
        },
        media: Arc::new(MacBackend {
            displays,
            input_tx,
            extender_turns: ExtenderTurns::new(),
            placing: Arc::default(),
        }),
    })
}

/// A moving 2560x1440 pattern through the real encoder, synthetic audio, no input.
pub fn synthetic_hevc() -> HostBackend {
    HostBackend {
        displays: vec![DisplayInfo {
            id: 0,
            name: "Synthetic HEVC pattern".into(),
            width: SYNTHETIC_WIDTH as u16,
            height: SYNTHETIC_HEIGHT as u16,
            refresh_hz: 60,
            is_virtual: false,
        }],
        media: Arc::new(SyntheticHevcBackend::default()),
        input: Arc::new(ec_core::media::NoopInputSink),
    }
}

/// The picture-quality pattern (`ec_quality`) as `420v`, the format ScreenCaptureKit
/// delivers, through the real encoder; sent only when it changes, like a captured screen.
pub fn quality_pattern() -> HostBackend {
    HostBackend {
        displays: vec![DisplayInfo {
            id: 0,
            name: "Quality pattern".into(),
            width: ec_quality::WIDTH as u16,
            height: ec_quality::HEIGHT as u16,
            refresh_hz: QUALITY_REFRESH_HZ,
            is_virtual: false,
        }],
        media: Arc::new(SyntheticHevcBackend { quality: true, ..Default::default() }),
        input: Arc::new(ec_core::media::NoopInputSink),
    }
}

// ---------------------------------------------------------------------------------------
// Video pipeline shared by the capture and synthetic sources
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct VideoStats {
    captured: u64,
    submitted: u64,
    encoder_busy: u64,
    channel_full: u64,
    /// Frames VideoToolbox dropped itself (rate control).
    encoder_dropped: u64,
    capture_delay: Vec<Duration>,
    encode_time: Vec<Duration>,
    capture_interval: Vec<Duration>,
    /// Spacing of encoded frames handed to the network, before packetization.
    output_interval: Vec<Duration>,
    /// Time inside the encoder's submit call. Near 0 when VideoToolbox pipelines; about one
    /// encode time when it encodes inside the call (and then caps the frame rate).
    submit_call: Vec<Duration>,
    last_capture_pts: Option<Duration>,
    last_output: Option<Instant>,
}

impl VideoStats {
    fn record_output(&mut self, now: Instant) {
        if let Some(last) = self.last_output.replace(now) {
            record_timing(&mut self.output_interval, now.duration_since(last));
        }
    }

    fn take_window(&mut self) -> Self {
        let stats = std::mem::take(self);
        self.last_capture_pts = stats.last_capture_pts;
        self.last_output = stats.last_output;
        stats
    }
}

fn record_timing(samples: &mut Vec<Duration>, time: Duration) {
    if samples.len() < MAX_TIMING_SAMPLES {
        samples.push(time);
    }
}

/// Median, nearest-rank p95, and maximum in milliseconds.
fn summary(mut samples: Vec<Duration>) -> Option<[f64; 3]> {
    let len = samples.len();
    if len == 0 {
        return None;
    }
    samples.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let median = (ms(samples[(len - 1) / 2]) + ms(samples[len / 2])) / 2.0;
    Some([median, ms(samples[(len * 95).div_ceil(100) - 1]), ms(samples[len - 1])])
}

thread_local! {
    // Submitter returns false both at the in-flight limit and on a synchronous encode error.
    // The encode call and its return run on the submitting thread.
    static ENCODE_FAILED: Cell<bool> = const { Cell::new(false) };
}

/// One VideoToolbox session feeding a bounded channel. Frames that arrive while the encoder
/// is busy or the channel is full are dropped, never queued, and a drop that breaks the
/// reference chain asks for a keyframe.
struct Pipeline {
    /// Submission to the encoder and the idle-screen repeat, under one lock.
    submitter: Submitter<HevcEncoder>,
    /// The sender of the frame channel. Taking it out ends the stream (see [`Pipeline::close`]).
    output: Arc<Mutex<Option<mpsc::Sender<EncodedFrame>>>>,
    stats: Arc<Mutex<VideoStats>>,
    /// Pause and bitrate from the host (see `StreamControl`).
    control: StreamControl,
    encoder: Arc<HevcEncoder>,
    /// The bitrate the session runs at now; the config's when the host asks for the default.
    applied_bps: AtomicU32,
}

impl Encode for HevcEncoder {
    type Buffer = SharedPixelBuffer;

    fn request_keyframe(&self) {
        self.force_keyframe();
    }

    fn encode_buffer(&self, buffer: &SharedPixelBuffer) -> std::result::Result<(), String> {
        self.encode(buffer, now_us()).map_err(|e| {
            ENCODE_FAILED.set(true);
            e.to_string()
        })
    }
}

impl Pipeline {
    fn new(
        config: EncoderConfig,
        keyframe_request: Arc<AtomicBool>,
        control: StreamControl,
    ) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        let (tx, rx) = mpsc::channel::<EncodedFrame>(CHANNEL_DEPTH);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let output = Arc::new(Mutex::new(Some(tx)));
        let stats = Arc::new(Mutex::new(VideoStats::default()));
        let on_event = {
            let in_flight = in_flight.clone();
            let request = keyframe_request.clone();
            let wake = control.wake.clone();
            let output = output.clone();
            let stats = stats.clone();
            move |event: EncoderEvent| {
                // A requested keyframe that the encoder dropped: ask again before the slot
                // frees, so the next submit carries the request (never a doubled retry).
                if matches!(event, EncoderEvent::Dropped { keyframe_lost: true, .. }) {
                    request.store(true, Ordering::SeqCst);
                }
                let _ = in_flight.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                match event {
                    EncoderEvent::Frame(frame) => {
                        if frame.keyframe {
                            let bytes = frame.data.len();
                            let ms = frame.encode_time.as_secs_f64() * 1000.0;
                            tracing::info!("keyframe out: {bytes} bytes, encode {ms:.2} ms");
                        }
                        let out = EncodedFrame {
                            data: Bytes::from(frame.data),
                            keyframe: frame.keyframe,
                            pts_us: frame.pts_us,
                        };
                        let sent = output
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .map(|tx| tx.try_send(out));
                        {
                            let mut stats = stats.lock().unwrap_or_else(|e| e.into_inner());
                            record_timing(&mut stats.encode_time, frame.encode_time);
                            match sent {
                                Some(Ok(())) => stats.record_output(Instant::now()),
                                Some(Err(mpsc::error::TrySendError::Full(_))) => stats.channel_full += 1,
                                _ => {}
                            }
                        }
                        if !matches!(sent, Some(Ok(()))) {
                            // Network side is behind (or gone): the dropped frame was a
                            // reference for the next ones.
                            request.store(true, Ordering::SeqCst);
                        }
                    }
                    // The encoder skipped this frame on its own and keeps its references
                    // consistent: count it, no keyframe.
                    EncoderEvent::Dropped { .. } => {
                        // A lost requested keyframe was asked for again above.
                        stats.lock().unwrap_or_else(|e| e.into_inner()).encoder_dropped += 1;
                    }
                    EncoderEvent::Failed { message, .. } => {
                        tracing::warn!("VideoToolbox frame failed: {message}");
                        request.store(true, Ordering::SeqCst);
                    }
                }
                if request.load(Ordering::Acquire) {
                    wake.notify();
                }
            }
        };
        let encoder = Arc::new(HevcEncoder::new(config, Box::new(on_event)).map_err(fail)?);
        tracing::info!(
            "HEVC encoder {}x{} @ {} fps, {} Mbit/s",
            encoder.config().width,
            encoder.config().height,
            encoder.config().fps,
            encoder.config().bitrate_bps / 1_000_000,
        );
        let applied_bps = AtomicU32::new(encoder.config().bitrate_bps);
        control.applied_bitrate_bps.store(encoder.config().bitrate_bps, Ordering::Relaxed);
        let idle_tail = idle_tail_for_fps(encoder.config().fps.min(u32::from(u16::MAX)) as u16);
        let submitter =
            Submitter::with_idle_tail(encoder.clone(), in_flight, MAX_IN_FLIGHT, keyframe_request, idle_tail);
        Ok((Pipeline { submitter, output, stats, control, encoder, applied_bps }, rx))
    }

    fn paused(&self) -> bool {
        self.control.paused.load(Ordering::SeqCst)
    }

    /// Follows the host's target bitrate (0 = the encoder's configured default). Called before
    /// each submit; a change costs one VideoToolbox property call.
    fn apply_bitrate(&self) {
        let target = match self.control.bitrate_bps.load(Ordering::Relaxed) {
            0 => self.encoder.config().bitrate_bps,
            bps => bps,
        };
        if self.applied_bps.swap(target, Ordering::Relaxed) != target {
            let ok = self.encoder.set_bitrate(target);
            if ok {
                self.control.applied_bitrate_bps.store(target, Ordering::Relaxed);
            }
            tracing::info!("encoder bitrate now {:.1} Mbit/s (accepted: {ok})", f64::from(target) / 1e6);
        }
    }

    fn record_submit_call(&self, time: Duration) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        record_timing(&mut stats.submit_call, time);
    }

    fn record_capture(&self, pts: Duration, delay: Option<Duration>, submitted: bool, busy: bool) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.captured += 1;
        stats.submitted += u64::from(submitted);
        stats.encoder_busy += u64::from(busy);
        if let Some(delay) = delay {
            record_timing(&mut stats.capture_delay, delay);
        }
        if let Some(interval) = stats.last_capture_pts.replace(pts).and_then(|last| pts.checked_sub(last)) {
            record_timing(&mut stats.capture_interval, interval);
        }
    }

    fn report_stats(&self, next_report: &mut Instant) {
        let now = Instant::now();
        if now < *next_report {
            return;
        }
        *next_report = now + STATS_PERIOD;
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner()).take_window();
        tracing::info!(
            captured = stats.captured,
            submitted = stats.submitted,
            encoder_busy = stats.encoder_busy,
            encoder_dropped = stats.encoder_dropped,
            channel_full = stats.channel_full,
            capture_delay_ms = ?summary(stats.capture_delay),
            encode_time_ms = ?summary(stats.encode_time),
            capture_interval_ms = ?summary(stats.capture_interval),
            output_interval_ms = ?summary(stats.output_interval),
            submit_call_ms = ?summary(stats.submit_call),
            "video timing (median/p95/max)",
        );
    }

    /// Ends the frame channel: the host sees the stream end once the frames already
    /// queued are read. Used when the system stops the capture.
    fn close(&self) {
        drop(self.output.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

/// Resubmits the kept frame when a keyframe is wanted on an idle screen.
struct Repeater {
    stop: Arc<AtomicBool>,
    wake: Arc<StreamWake>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Repeater {
    /// `wake` is a thread to unpark when the stream stops being paused (the cursor poller,
    /// which parks while paused).
    fn start(
        pipeline: Arc<Pipeline>,
        fps: u32,
        keyframe_request: Arc<AtomicBool>,
        wake: Option<std::thread::Thread>,
    ) -> std::io::Result<Self> {
        let interval = Duration::from_secs(1) / fps.max(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stream_wake = pipeline.control.wake.clone();
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new().name("ec-keyframe-repeat".into()).spawn(move || {
                let mut next_report = Instant::now() + STATS_PERIOD;
                let mut last_try = Instant::now();
                // The cursor poller parks while the stream is paused, and a stream starts paused:
                // an Activate within the first wake must still wake it.
                let mut was_paused = true;
                while !stop.load(Ordering::Acquire) {
                    let paused = pipeline.paused();
                    let resumed = was_paused && !paused;
                    if resumed && let Some(thread) = &wake {
                        thread.unpark();
                    }
                    was_paused = paused;
                    if paused {
                        pipeline.control.wait_while_paused(&stop, Duration::from_secs(1));
                        continue;
                    }
                    let wake_seq = pipeline.control.wake.seq();
                    if resumed || keyframe_request.load(Ordering::SeqCst) || last_try.elapsed() >= interval {
                        last_try = Instant::now();
                        pipeline.apply_bitrate();
                        // On explicit resume, encode the kept frame immediately without waiting
                        // for an idle interval (avoids up to a full frame period + 4 ms retry).
                        let min_idle = if resumed { Duration::ZERO } else { interval };
                        if pipeline.submitter.repeat_idle(min_idle) {
                            pipeline.stats.lock().unwrap_or_else(|e| e.into_inner()).submitted += 1;
                        }
                        pipeline.report_stats(&mut next_report);
                    }
                    let still_pending = keyframe_request.load(Ordering::SeqCst);
                    let wait = interval.saturating_sub(last_try.elapsed());
                    let wait = if still_pending { wait.min(Duration::from_millis(4)) } else { wait };
                    if !wait.is_zero() {
                        pipeline.control.wait_timeout_if_unchanged(&stop, wake_seq, wait, || {
                            !pipeline.paused() && (still_pending || !keyframe_request.load(Ordering::SeqCst))
                        });
                    }
                }
            })?
        };
        Ok(Repeater { stop, wake: stream_wake, thread: Some(thread) })
    }
}

impl Drop for Repeater {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // It is at most one encode call away from seeing the flag.
            let _ = thread.join();
        }
    }
}

/// Stops the repeater and capture first, then the encoder. Dropping never waits on
/// ScreenCaptureKit.
struct CaptureGuard {
    _cursor: Option<CursorPoller>,
    _repeater: Repeater,
    _capture: Capture,
    _pipeline: Arc<Pipeline>,
}

/// The host's system audio tap: the Mac stays silent while a station plays the sound.
fn host_tap_config() -> TapConfig {
    TapConfig { mute_local: true, ..TapConfig::default() }
}

/// Cursor updates queued for the host. Small on purpose: a full queue drops a state (the
/// poller offers the latest again on its next tick).
const CURSOR_CHANNEL_DEPTH: usize = 8;

/// Starts the cursor poller of one display. `width` and `height` are the display's native
/// pixel size, the reference size of the reported positions.
fn start_cursor(
    display_id: u32,
    width: u32,
    height: u32,
    paused: Arc<AtomicBool>,
) -> Result<(CursorPoller, mpsc::Receiver<CursorUpdate>)> {
    let (tx, rx) = mpsc::channel::<CursorUpdate>(CURSOR_CHANNEL_DEPTH);
    let poller = CursorPoller::start(&CursorConfig { display_id, width, height }, paused, move |event| {
        let update = match event {
            CursorEvent::Shape(s) => CursorUpdate::Shape {
                id: s.id,
                width: s.width,
                height: s.height,
                hot_x: s.hot_x,
                hot_y: s.hot_y,
                rgba: s.rgba,
            },
            CursorEvent::State { x, y, ref_width, ref_height, shape_id, visible } => {
                CursorUpdate::State { x, y, ref_width, ref_height, shape_id, visible }
            }
        };
        match tx.try_send(update) {
            Ok(()) => Delivery::Sent,
            Err(mpsc::error::TrySendError::Full(_)) => Delivery::Full,
            Err(mpsc::error::TrySendError::Closed(_)) => Delivery::Closed,
        }
    })
    .map_err(fail)?;
    Ok((poller, rx))
}

fn audio_stream() -> Result<AudioStream> {
    let (tx, frames) = mpsc::channel::<EncodedFrame>(CHANNEL_DEPTH);
    // Watched from a station, the sound comes out of the station, not the Mac. The
    // host only taps audio while a station is active, so the Mac is silent exactly then.
    let tap = SystemAudioTap::start(&host_tap_config(), move |packet| {
        // Audio is never queued behind a slow network: a full channel drops the packet.
        let _ =
            tx.try_send(EncodedFrame { data: Bytes::from(packet.data), keyframe: true, pts_us: now_us() });
    })
    .map_err(fail)?;
    Ok(AudioStream { frames, guard: Box::new(tap) })
}

// ---------------------------------------------------------------------------------------
// Real capture
// ---------------------------------------------------------------------------------------

/// The extender screen's size when the extender does not say (`VideoLimits`).
const EXTENDER_DEFAULT: (u32, u32) = (1920, 1080);

struct MacBackend {
    /// Protocol display id to `CGDirectDisplayID`, shared with the input thread. An extender
    /// screen is in it only while its virtual display exists.
    displays: Arc<Mutex<DisplayMap>>,
    /// The input thread's queue (None when view-only), to retire an extender's injector
    /// after the input queued before it.
    input_tx: Option<std_mpsc::Sender<InputMessage>>,
    /// One turn per extender screen: a new stream of an id waits until the last one of that
    /// id is fully gone. The other id is independent.
    extender_turns: ExtenderTurns,
    /// Held while a new virtual display is placed, made, checked and put in the map, so two
    /// starting at once get their places one after the other, each seeing the other's display.
    placing: Arc<Mutex<()>>,
}

/// Protocol display id to `CGDirectDisplayID` for the displays the host serves: the real
/// ones at start, the extender screens while they exist.
#[derive(Debug, Default)]
struct DisplayMap {
    entries: Vec<(u8, u32)>,
}

impl DisplayMap {
    fn new(entries: Vec<(u8, u32)>) -> Self {
        DisplayMap { entries }
    }

    fn cg(&self, id: u8) -> Option<u32> {
        self.entries.iter().find(|(p, _)| *p == id).map(|(_, cg)| *cg)
    }

    /// `id` now is CoreGraphics display `cg`; an older entry of `id` is replaced.
    fn attach(&mut self, id: u8, cg: u32) {
        self.entries.retain(|(p, _)| *p != id);
        self.entries.push((id, cg));
    }

    /// Takes out exactly (`id`, `cg`): a late drop of an old screen never removes the entry
    /// of a newer one on the same id.
    fn detach(&mut self, id: u8, cg: u32) {
        self.entries.retain(|e| *e != (id, cg));
    }
}

/// A flag a new stream of one extender screen waits on while the previous one is being
/// removed.
#[derive(Default)]
struct Turn {
    busy: Mutex<bool>,
    freed: std::sync::Condvar,
}

/// Holding the turn; dropping it lets the next stream of that screen start.
struct TurnHeld(Arc<Turn>);

impl Turn {
    fn take(self: &Arc<Self>, timeout: Duration) -> Option<TurnHeld> {
        let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let (mut busy, wait) =
            self.freed.wait_timeout_while(busy, timeout, |busy| *busy).unwrap_or_else(|e| e.into_inner());
        if wait.timed_out() && *busy {
            return None;
        }
        *busy = true;
        Some(TurnHeld(self.clone()))
    }
}

impl Drop for TurnHeld {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.freed.notify_all();
    }
}

/// One [`Turn`] per extender display id.
struct ExtenderTurns(Vec<(u8, Arc<Turn>)>);

impl ExtenderTurns {
    fn new() -> Self {
        ExtenderTurns(extender_ids().map(|id| (id, Arc::default())).collect())
    }

    /// The turn of `id`, or `None` when `id` is not an extender screen.
    fn of(&self, id: u8) -> Option<&Arc<Turn>> {
        self.0.iter().find(|(i, _)| *i == id).map(|(_, turn)| turn)
    }
}

/// Keeps the extender's virtual display and its entry in the display map; dropped after
/// the capture of it has stopped. Fields drop in order: the map entry and the input
/// injector go first (in `drop`), then the display (the helper), then the turn.
struct ExtenderDisplay {
    id: u8,
    displays: Arc<Mutex<DisplayMap>>,
    cg_id: u32,
    input_tx: Option<std_mpsc::Sender<InputMessage>>,
    _helper: Helper,
    _turn: TurnHeld,
}

impl Drop for ExtenderDisplay {
    fn drop(&mut self) {
        // Input stops going to this display now. Placement does not read the map: it reads
        // CoreGraphics, which lists the display until the helper (dropped after this) is gone.
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).detach(self.id, self.cg_id);
        // After every input queued so far (the host's key-ups and button-ups for this
        // display come first), the input thread lifts what is still down and drops it.
        if let Some(tx) = &self.input_tx {
            let _ = tx.send(InputMessage::Retire(self.id, self.cg_id));
        }
    }
}

/// The capture of the extender screen, then the screen itself (fields drop in order).
struct ExtenderStream {
    _stream: Box<dyn Send>,
    _display: ExtenderDisplay,
}

/// What a new extender screen must leave alone: the main display's id, size in pixels,
/// refresh rate (whole Hz) and frame in points (position and point size, so a changed scale
/// shows too).
#[derive(Debug, Clone, PartialEq)]
struct MainState {
    id: u32,
    pixels: (u32, u32),
    hz: u32,
    frame: Rect,
}

impl MainState {
    fn read() -> Option<Self> {
        Self::of(&display::list())
    }

    /// The main display among `displays`.
    fn of(displays: &[display::Display]) -> Option<Self> {
        displays.iter().find(|d| d.is_main).map(|d| MainState {
            id: d.id,
            pixels: (d.width, d.height),
            hz: d.refresh_hz.round() as u32,
            frame: d.bounds,
        })
    }

    /// Why the main display after a change is not the one before, if it is not.
    fn changed(&self, after: &MainState) -> Option<String> {
        (self != after).then(|| format!("the main display changed from {self:?} to {after:?}"))
    }
}

/// How long macOS may take to settle the layout after a new display, before the main
/// display is looked at again.
const LAYOUT_SETTLE: Duration = Duration::from_millis(250);

impl MediaBackend for MacBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::Hevc]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Opus]
    }

    fn start_video(&self, p: &VideoParams) -> Result<VideoStream> {
        if extender_ids().contains(&p.display.id) {
            return self.start_extender(p);
        }
        let cg_id = self
            .displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cg(p.display.id)
            .ok_or_else(|| fail("no such display"))?;
        self.start_capture(p, cg_id)
    }

    fn start_audio(&self) -> Result<AudioStream> {
        audio_stream()
    }
}

impl MacBackend {
    /// Makes the extender screen `p.display.id` at the size the extender asked for
    /// (`VideoLimits`), right of the main display and of the other extender screen, in a
    /// helper process, and captures it.
    fn start_extender(&self, p: &VideoParams) -> Result<VideoStream> {
        let id = p.display.id;
        let slot = id.checked_sub(EXTENDER_DISPLAY_BASE).ok_or_else(|| fail("no such extender screen"))?;
        let (width, height) = p
            .limits
            .as_ref()
            .filter(|l| l.max_width > 0 && l.max_height > 0)
            .map_or(EXTENDER_DEFAULT, |l| (u32::from(l.max_width), u32::from(l.max_height)));
        let exe = std::env::current_exe().map_err(|e| fail(format!("own executable: {e}")))?;
        // A quick reconnect waits for the previous screen of this id to be gone.
        let turn = self
            .extender_turns
            .of(id)
            .ok_or_else(|| fail("no such extender screen"))?
            .take(Duration::from_secs(10))
            .ok_or_else(|| fail("the previous extender screen is still being removed"))?;
        let spec = Spec { slot, width, height, hidpi: false, origin: None };
        let helper = self.make_screen(id, &exe, spec, p.side)?;
        let cg_id = helper.id();
        tracing::info!("extender screen {id}: virtual display {cg_id}, {width}x{height}, {:?}", p.side);
        // `make_screen` put it in the map; from here its drop takes it out again.
        let display = ExtenderDisplay {
            id,
            displays: self.displays.clone(),
            cg_id,
            input_tx: self.input_tx.clone(),
            _helper: helper,
            _turn: turn,
        };
        let stream = self.start_capture(p, cg_id)?;
        Ok(VideoStream {
            frames: stream.frames,
            keyframe_request: stream.keyframe_request,
            guard: Box::new(ExtenderStream { _stream: stream.guard, _display: display }),
            // The station draws no cursor of its own on the extender screen.
            cursor: None,
        })
    }

    /// Starts the helper that makes the virtual display of `spec`, on `side` of the main
    /// display beyond every display CoreGraphics lists there (real ones, the other extender
    /// screen, one still being removed), and checks that the main display did not move or
    /// change its mode. If it did, the new display is removed again and this fails. On success
    /// the display is in the map before the placing lock is released, so the next start sees
    /// it either way.
    fn make_screen(&self, id: u8, exe: &std::path::Path, mut spec: Spec, side: Side) -> Result<Helper> {
        let _placing = self.placing.lock().unwrap_or_else(|e| e.into_inner());
        // One snapshot of every active display, taken under the lock. A display leaves the
        // list only once its helper is gone, so this also covers an extender still leaving.
        let snapshot = display::list();
        let before = MainState::of(&snapshot).ok_or_else(|| fail("macOS reports no active display"))?;
        let frames: Vec<Rect> = snapshot.iter().map(|d| d.bounds).collect();
        let points = if spec.hidpi { spec.width / 2 } else { spec.width };
        spec.origin = Some(virtual_display::origin_beside(before.frame, &frames, points, side));
        let helper = Helper::spawn(exe, &spec).map_err(fail)?;
        std::thread::sleep(LAYOUT_SETTLE);
        let after = MainState::read().ok_or_else(|| fail("macOS reports no active display"))?;
        if let Some(why) = before.changed(&after) {
            // Dropping the helper removes the new display.
            drop(helper);
            return Err(fail(why));
        }
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).attach(id, helper.id());
        Ok(helper)
    }

    fn start_capture(&self, p: &VideoParams, cg_id: u32) -> Result<VideoStream> {
        let fps = u32::from(p.fps.max(1));
        // The display's size right now, once: the encoder and the capture get the same values.
        let (native_width, native_height) = display::list()
            .into_iter()
            .find(|d| d.id == cg_id)
            .map(|d| (d.width, d.height))
            .filter(|&(w, h)| w > 0 && h > 0)
            .ok_or_else(|| fail("the display is gone or has no size"))?;
        // ScreenCaptureKit scales to this size, so the encoder never sees more pixels than the
        // station asked for. Absolute pointer positions carry their reference size, so input
        // still lands where the station means it.
        let (width, height) = ec_core::media::fit_to_limits(native_width, native_height, p.limits.as_ref());
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let config = EncoderConfig::new(width, height, fps);
        let (pipeline, frames) = Pipeline::new(config, keyframe_request.clone(), p.control.clone())?;
        let pipeline = Arc::new(pipeline);
        let on_frame = {
            let pipeline = pipeline.clone();
            let request = keyframe_request.clone();
            Arc::new(move |frame: ec_platform::macos::capture::CapturedFrame| {
                if pipeline.paused() {
                    // Nobody watches: no encoding, but keep the picture for the resume.
                    pipeline.submitter.keep(SharedPixelBuffer::new(frame.pixel_buffer.clone()));
                    return;
                }
                pipeline.apply_bitrate();
                // `frame.sample` keeps the IOSurface alive until VideoToolbox holds its own reference.
                ENCODE_FAILED.set(false);
                let call = Instant::now();
                let submitted =
                    pipeline.submitter.on_frame(SharedPixelBuffer::new(frame.pixel_buffer.clone()));
                if submitted {
                    pipeline.record_submit_call(call.elapsed());
                } else if request.load(Ordering::Acquire) {
                    pipeline.control.notify();
                }
                pipeline.record_capture(
                    Duration::from_micros(frame.pts_us),
                    frame.capture_delay,
                    submitted,
                    !submitted && !ENCODE_FAILED.get(),
                );
            })
        };
        let on_stop = {
            let pipeline = pipeline.clone();
            Arc::new(move |reason: String| {
                tracing::error!("screen capture stopped: {reason}");
                // Ends the frame channel; the host drops the assignment and tells the client.
                pipeline.close();
            })
        };
        // The station draws the cursor itself: leave it out of the video and poll it instead.
        let capture = Capture::start(
            &CaptureConfig { display_id: cg_id, fps, width, height, show_cursor: !p.client_cursor },
            on_frame,
            on_stop,
        )
        .map_err(fail)?;
        let (cursor, cursor_poller) = if p.client_cursor {
            let (poller, rx) = start_cursor(cg_id, native_width, native_height, p.control.paused.clone())?;
            (Some(rx), Some(poller))
        } else {
            (None, None)
        };
        let wake = cursor_poller.as_ref().and_then(CursorPoller::waker);
        let repeater = Repeater::start(pipeline.clone(), fps, keyframe_request.clone(), wake)?;
        Ok(VideoStream {
            frames,
            keyframe_request,
            guard: Box::new(CaptureGuard {
                _cursor: cursor_poller,
                _repeater: repeater,
                _capture: capture,
                _pipeline: pipeline,
            }),
            cursor,
        })
    }
}

// ---------------------------------------------------------------------------------------
// Synthetic HEVC (real encoder, no capture)
// ---------------------------------------------------------------------------------------

const SYNTHETIC_WIDTH: usize = 2560;
const SYNTHETIC_HEIGHT: usize = 1440;
/// Pixel buffers in rotation. With at most [`MAX_IN_FLIGHT`] frames held by the encoder, the
/// next buffer is always free.
const SYNTHETIC_BUFFERS: usize = MAX_IN_FLIGHT + 1;

/// Quality pattern buffers in rotation: the encoder holds at most [`MAX_IN_FLIGHT`], and the
/// submitter keeps one more for the idle repeat.
const QUALITY_BUFFERS: usize = MAX_IN_FLIGHT + 2;
/// The quality pattern stands in for the Mac's 144 Hz screen (GOAL.md T4); the core picks
/// the stream's rate up to it, as for a captured display.
const QUALITY_REFRESH_HZ: u16 = 144;

#[derive(Default)]
struct SyntheticHevcBackend {
    audio: SyntheticBackend,
    /// The quality pattern instead of the moving diagnostic pattern.
    quality: bool,
}

/// Stops the quality pattern's producer, then its idle repeater, then the encoder.
struct QualityGuard {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _repeater: Repeater,
    _pipeline: Arc<Pipeline>,
}

impl Drop for QualityGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        drop(self.thread.take());
    }
}

impl SyntheticHevcBackend {
    /// The quality pattern: a new frame only when the pattern changes (as ScreenCaptureKit
    /// sends one only when the screen changes), and the capture path's idle repeater.
    fn start_quality(&self, p: &VideoParams) -> Result<VideoStream> {
        let (width, height) = (ec_quality::WIDTH, ec_quality::HEIGHT);
        // As the capture path: the rate the core chose, up to the screen's refresh.
        let fps = u32::from(p.fps.max(1));
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let config = EncoderConfig::new(width as u32, height as u32, fps);
        let (pipeline, frames) = Pipeline::new(config, keyframe_request.clone(), p.control.clone())?;
        let pipeline = Arc::new(pipeline);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std_mpsc::channel::<std::result::Result<(), String>>();
        let thread = {
            let pipeline = pipeline.clone();
            let stop = stop.clone();
            std::thread::Builder::new().name("ec-quality-pattern".into()).spawn(move || {
                let buffers: std::result::Result<Vec<_>, String> = (0..QUALITY_BUFFERS)
                    .map(|_| {
                        synthetic::new_nv12_buffer(width, height)
                            .map_err(|status| format!("CVPixelBufferCreate: {status}"))
                    })
                    .collect();
                let buffers = match buffers {
                    Ok(buffers) => buffers,
                    Err(message) => {
                        let _ = ready_tx.send(Err(message));
                        return;
                    }
                };
                let page = ec_quality::pattern::PageNv12::new();
                let (mut y, mut uv) = (vec![0u8; width * height], vec![0u8; width * height / 2]);
                prioritize_capture_thread();
                let _ = ready_tx.send(Ok(()));
                let interval = Duration::from_secs(1) / fps;
                // As with screen capture, only the repeater reports the shared timing window.
                let mut start = None;
                let mut next = Instant::now();
                let mut shown = None;
                let mut n = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    next += interval;
                    if let Some(wait) = next.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    } else {
                        next = Instant::now();
                    }
                    if pipeline.paused() {
                        continue;
                    }
                    let start = *start.get_or_insert_with(Instant::now);
                    let marker = ec_quality::state_at(start.elapsed());
                    if shown == Some(marker) {
                        continue;
                    }
                    pipeline.apply_bitrate();
                    if pipeline.submitter.in_flight() >= MAX_IN_FLIGHT {
                        pipeline.stats.lock().unwrap_or_else(|e| e.into_inner()).encoder_busy += 1;
                        continue;
                    }
                    let buffer = &buffers[n % buffers.len()];
                    page.frame(marker, &mut y, &mut uv);
                    if synthetic::fill_nv12(buffer, &y, &uv).is_err() {
                        continue;
                    }
                    let call = Instant::now();
                    let submitted = pipeline.submitter.on_frame(SharedPixelBuffer::new(buffer.clone()));
                    if submitted {
                        pipeline.record_submit_call(call.elapsed());
                    }
                    pipeline.record_capture(start.elapsed(), None, submitted, false);
                    if submitted {
                        shown = Some(marker);
                        n = n.wrapping_add(1);
                    }
                }
            })?
        };
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err(fail(message)),
            Err(_) => return Err(fail("quality pattern thread failed to start")),
        }
        let repeater = Repeater::start(pipeline.clone(), fps, keyframe_request.clone(), None)?;
        Ok(VideoStream {
            frames,
            keyframe_request,
            guard: Box::new(QualityGuard {
                stop,
                thread: Some(thread),
                _repeater: repeater,
                _pipeline: pipeline,
            }),
            cursor: None,
        })
    }
}

struct SyntheticGuard {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _pipeline: Arc<Pipeline>,
}

impl Drop for SyntheticGuard {
    fn drop(&mut self) {
        // Signal and return: the producer ends within one frame interval on its own.
        self.stop.store(true, Ordering::SeqCst);
        drop(self.thread.take());
    }
}

impl MediaBackend for SyntheticHevcBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::Hevc]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.audio.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> Result<VideoStream> {
        if self.quality {
            return self.start_quality(p);
        }
        let fps = u32::from(p.fps.clamp(1, 60));
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let config = EncoderConfig::new(SYNTHETIC_WIDTH as u32, SYNTHETIC_HEIGHT as u32, fps);
        let (pipeline, frames) = Pipeline::new(config, keyframe_request.clone(), p.control.clone())?;
        let pipeline = Arc::new(pipeline);
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std_mpsc::channel::<std::result::Result<(), String>>();
        let thread = {
            let pipeline = pipeline.clone();
            let stop = stop.clone();
            std::thread::Builder::new().name("ec-synthetic-hevc".into()).spawn(move || {
                let buffers: std::result::Result<Vec<_>, String> = (0..SYNTHETIC_BUFFERS)
                    .map(|_| {
                        synthetic::new_nv12_buffer(SYNTHETIC_WIDTH, SYNTHETIC_HEIGHT)
                            .map(SharedPixelBuffer::new)
                            .map_err(|status| format!("CVPixelBufferCreate: {status}"))
                    })
                    .collect();
                let buffers = match buffers {
                    Ok(buffers) => {
                        prioritize_capture_thread();
                        let _ = ready_tx.send(Ok(()));
                        buffers
                    }
                    Err(message) => {
                        let _ = ready_tx.send(Err(message));
                        return;
                    }
                };
                let interval = Duration::from_secs(1) / fps;
                let started = Instant::now();
                let mut next = started;
                let mut next_report = started + STATS_PERIOD;
                let mut n = 0u32;
                while !stop.load(Ordering::SeqCst) {
                    next += interval;
                    if let Some(wait) = next.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    } else {
                        // Behind schedule (pattern fill slower than one interval): resync.
                        next = Instant::now();
                    }
                    pipeline.report_stats(&mut next_report);
                    if pipeline.paused() {
                        continue;
                    }
                    pipeline.apply_bitrate();
                    if pipeline.submitter.in_flight() >= MAX_IN_FLIGHT {
                        pipeline.stats.lock().unwrap_or_else(|e| e.into_inner()).encoder_busy += 1;
                        continue;
                    }
                    let buffer = &buffers[n as usize % buffers.len()];
                    if synthetic::fill_moving_pattern(buffer, n).is_err() {
                        continue;
                    }
                    let pts = started.elapsed();
                    let submitted = pipeline.submitter.submit(buffer);
                    pipeline.record_capture(pts, None, submitted, false);
                    if submitted {
                        n = n.wrapping_add(1);
                    }
                }
            })?
        };
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err(fail(message)),
            Err(_) => return Err(fail("synthetic source thread failed to start")),
        }
        Ok(VideoStream {
            frames,
            keyframe_request,
            guard: Box::new(SyntheticGuard { stop, thread: Some(thread), _pipeline: pipeline }),
            // The macOS backend keeps drawing the cursor into the video for now.
            cursor: None,
        })
    }

    fn start_audio(&self) -> Result<AudioStream> {
        self.audio.start_audio()
    }
}

// ---------------------------------------------------------------------------------------
// CGEvent input
// ---------------------------------------------------------------------------------------

enum InputMessage {
    Event(Box<InputEvent>),
    /// Display (protocol id, CG id) is gone: lift what its injector holds and drop it.
    Retire(u8, u32),
    /// Lift everything and end the thread.
    Shutdown,
}

/// Which display's injector holds each pressed mouse button. All displays share one pointer,
/// so a button pressed through one extender screen may be released by an event addressed to
/// another (the pointer moved on while the button was down): the release still goes to the
/// injector that pressed it, which is the one that lifts it.
#[derive(Debug, Default)]
struct ButtonOwners {
    held: Vec<(MouseButton, u8)>,
}

impl ButtonOwners {
    /// The display whose injector gets `input`, sent through `display`. Reads only: call
    /// [`ButtonOwners::injected`] once the event was really posted.
    fn target(&self, display: u8, input: &Input) -> u8 {
        let Input::MouseButton { button, .. } = input else { return display };
        self.held.iter().find(|(b, _)| b == button).map_or(display, |(_, owner)| *owner)
    }

    /// `input` was posted through the injector of `target`: a press now belongs to it (if the
    /// button had no owner), a release ends the ownership.
    fn injected(&mut self, target: u8, input: &Input) {
        let Input::MouseButton { button, pressed } = input else { return };
        let owner = self.held.iter().position(|(b, _)| b == button);
        match (owner, *pressed) {
            (None, true) => self.held.push((*button, target)),
            (Some(pos), false) => {
                self.held.remove(pos);
            }
            (Some(_), true) | (None, false) => {}
        }
    }

    /// The injector of `display` is gone and lifted what it held.
    fn retire(&mut self, display: u8) {
        self.held.retain(|(_, d)| *d != display);
    }
}

/// Posts CGEvents from its own thread, in arrival order, so `inject` never blocks the
/// async runtime. The host sends explicit key-up and button-up events when a session ends;
/// the injector tracks what is held and lifts the rest when this sink is dropped.
struct MacInput {
    tx: Mutex<Option<std_mpsc::Sender<InputMessage>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl MacInput {
    fn start(displays: Arc<Mutex<DisplayMap>>) -> Self {
        let (tx, rx) = std_mpsc::channel::<InputMessage>();
        let thread = std::thread::Builder::new()
            .name("ec-cgevent-input".into())
            .spawn(move || {
                // Protocol id -> (CGDirectDisplayID, injector), made on first use and again
                // when a protocol display maps to a new CG display (a new extender screen).
                let mut injectors: Vec<(u8, u32, MacInjector)> = Vec::new();
                let mut buttons = ButtonOwners::default();
                for message in rx {
                    match message {
                        InputMessage::Event(event) => {
                            // A button goes up through the display that pressed it, wherever
                            // the pointer is now.
                            let id = buttons.target(event.display_id, &event.input);
                            let cg = displays.lock().unwrap_or_else(|e| e.into_inner()).cg(id);
                            // A display that maps to a new CG display (a new extender screen)
                            // gets a new injector; the old one lifts what it holds first.
                            if let Some(cg) = cg
                                && let Some(pos) = injectors.iter().position(|(p, c, _)| *p == id && *c != cg)
                            {
                                let (_, _, mut old) = injectors.remove(pos);
                                old.release_all();
                                buttons.retire(id);
                            }
                            if let Some(cg) = cg
                                && !injectors.iter().any(|(p, _, _)| *p == id)
                            {
                                match new_injector(cg) {
                                    Some(injector) => injectors.push((id, cg, injector)),
                                    None => {
                                        tracing::warn!("no CGEvent source for display {id}");
                                        buttons.retire(id);
                                        continue;
                                    }
                                }
                            }
                            // Also after the map lost the display: the host's releases for a
                            // display being removed still reach its injector.
                            if let Some((_, _, injector)) = injectors.iter_mut().find(|(p, _, _)| *p == id) {
                                injector.inject(&event.input);
                                // Ownership changes only now, after the event went out (and
                                // after any retire above, which must not undo it).
                                buttons.injected(id, &event.input);
                            } else {
                                buttons.retire(id);
                            }
                        }
                        InputMessage::Retire(id, cg) => {
                            if let Some(pos) = injectors.iter().position(|(p, c, _)| *p == id && *c == cg) {
                                let (_, _, mut old) = injectors.remove(pos);
                                old.release_all();
                                buttons.retire(id);
                            }
                        }
                        // The host is going away. Other senders (an extender screen still
                        // being torn down) may outlive this one, so leave without waiting
                        // for the channel to close.
                        InputMessage::Shutdown => {
                            injectors.iter_mut().for_each(|(_, _, i)| i.release_all());
                            return;
                        }
                    }
                }
                // Channel closed: the host is shutting down. Lift whatever is still down.
                injectors.iter_mut().for_each(|(_, _, i)| i.release_all());
            })
            .expect("spawn input thread");
        MacInput { tx: Mutex::new(Some(tx)), thread: Mutex::new(Some(thread)) }
    }

    fn sender(&self) -> Option<std_mpsc::Sender<InputMessage>> {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn send(&self, message: InputMessage) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send(message);
        }
    }
}

impl InputSink for MacInput {
    fn inject(&self, ev: &InputEvent) {
        self.send(InputMessage::Event(Box::new(ev.clone())));
    }
}

impl Drop for MacInput {
    fn drop(&mut self) {
        // Lift everything and end the thread, then wait: the thread posts the releases before
        // it exits, so they are out before the process can end. An explicit message, because
        // senders held by an extender screen being torn down would keep the channel open.
        self.send(InputMessage::Shutdown);
        drop(self.tx.lock().unwrap_or_else(|e| e.into_inner()).take());
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_platform::annexb::{HEVC_VPS, hevc_nal_type, split_nal_units};

    #[test]
    fn the_host_tap_mutes_the_mac_while_a_station_plays_its_audio() {
        // Watched from a station, the sound must come out of the station only.
        assert!(host_tap_config().mute_local);
    }

    #[test]
    fn timing_summary_reports_median_p95_and_max() {
        assert_eq!(summary(Vec::new()), None);
        let samples = (1..=20).rev().map(Duration::from_millis).collect();
        assert_eq!(summary(samples), Some([10.5, 19.0, 20.0]));
    }

    #[test]
    fn output_timing_counts_each_handoff_gap_once_across_reports() {
        let mut stats = VideoStats::default();
        let start = Instant::now();
        stats.record_output(start);
        assert!(stats.output_interval.is_empty());
        stats.record_output(start + Duration::from_millis(6));
        assert_eq!(stats.take_window().output_interval, [Duration::from_millis(6)]);
        stats.record_output(start + Duration::from_millis(14));
        assert_eq!(stats.take_window().output_interval, [Duration::from_millis(8)]);
    }

    const FIRST: u8 = EXTENDER_DISPLAY_BASE;
    const SECOND: u8 = EXTENDER_DISPLAY_BASE + 1;

    fn press(button: MouseButton, pressed: bool) -> Input {
        Input::MouseButton { button, pressed }
    }

    #[test]
    fn the_input_map_holds_both_extender_screens_next_to_the_real_displays() {
        let mut map = DisplayMap::new(vec![(0, 1), (1, 2)]);
        map.attach(FIRST, 100);
        map.attach(SECOND, 101);
        assert_eq!([0, 1, FIRST, SECOND].map(|id| map.cg(id)), [Some(1), Some(2), Some(100), Some(101)]);
        assert_eq!(map.cg(FIRST + 2), None, "only two extender ids exist");
        // One leaves: the other stays mapped.
        map.detach(FIRST, 100);
        assert_eq!((map.cg(FIRST), map.cg(SECOND)), (None, Some(101)));
        // A new first screen takes the id again, with a new CoreGraphics id.
        map.attach(FIRST, 102);
        assert_eq!(map.cg(FIRST), Some(102));
        // A late drop of the old screen (id and CG id of the old one) leaves the new one alone.
        map.detach(FIRST, 100);
        assert_eq!(map.cg(FIRST), Some(102));
        // The same id attached again replaces its entry instead of doubling it.
        map.attach(SECOND, 103);
        assert_eq!(map.entries.iter().filter(|(id, _)| *id == SECOND).count(), 1);
        assert_eq!(map.cg(SECOND), Some(103));
    }

    #[test]
    fn every_extender_id_has_its_own_turn() {
        let turns = ExtenderTurns::new();
        assert_eq!(turns.0.len(), usize::from(ec_core::media::MAX_EXTENDERS));
        assert!(turns.of(0).is_none(), "a real display has no turn");
        assert!(turns.of(SECOND + 1).is_none());
        let first = turns.of(FIRST).unwrap();
        let second = turns.of(SECOND).unwrap();
        assert!(!Arc::ptr_eq(first, second));
        let held = first.take(Duration::from_millis(10)).unwrap();
        // The other id is not held up by it.
        let other = second.take(Duration::from_millis(10)).expect("the second id is independent");
        // The same id waits.
        assert!(first.take(Duration::from_millis(30)).is_none());
        // A fast reconnect goes on as soon as the old stream has dropped its turn.
        let waiter = {
            let first = first.clone();
            std::thread::spawn(move || first.take(Duration::from_secs(5)).is_some())
        };
        std::thread::sleep(Duration::from_millis(30));
        drop(held);
        assert!(waiter.join().unwrap());
        drop(other);
    }

    #[test]
    fn each_extender_id_gets_its_own_serial_number_and_name() {
        use ec_platform::macos::virtual_display::{display_name, serial_for};
        let slots: Vec<u8> = extender_ids().map(|id| id - EXTENDER_DISPLAY_BASE).collect();
        assert_eq!(slots, [0, 1]);
        let serials: std::collections::HashSet<_> = slots
            .iter()
            .map(|s| serial_for(*s, EXTENDER_DEFAULT.0, EXTENDER_DEFAULT.1, false).unwrap())
            .collect();
        let names: std::collections::HashSet<_> = slots.iter().map(|s| display_name(*s)).collect();
        assert_eq!((serials.len(), names.len()), (slots.len(), slots.len()));
    }

    /// What the input thread does for one event: pick the target, post, then record.
    fn send(buttons: &mut ButtonOwners, display: u8, input: &Input) -> u8 {
        let target = buttons.target(display, input);
        buttons.injected(target, input);
        target
    }

    #[test]
    fn a_button_is_released_through_the_display_that_pressed_it() {
        let mut buttons = ButtonOwners::default();
        let left = |down| press(MouseButton::Left, down);
        assert_eq!(send(&mut buttons, FIRST, &left(true)), FIRST);
        // The pointer moved to the other screen; the release comes through it.
        assert_eq!(
            send(&mut buttons, SECOND, &left(false)),
            FIRST,
            "the release goes to the pressing injector"
        );
        // Released once: a stray second release goes where it was sent.
        assert_eq!(send(&mut buttons, SECOND, &left(false)), SECOND);
        // Moves, keys and scrolls always stay on the display they are addressed to.
        assert_eq!(send(&mut buttons, SECOND, &Input::MouseMove { dx: 1, dy: 1 }), SECOND);
        assert_eq!(send(&mut buttons, 0, &Input::Scroll { amount: 120, horizontal: false }), 0);
    }

    #[test]
    fn looking_up_a_target_records_nothing() {
        let mut buttons = ButtonOwners::default();
        assert_eq!(buttons.target(FIRST, &press(MouseButton::Left, true)), FIRST);
        assert!(buttons.held.is_empty(), "nothing is owned before the event is posted");
        buttons.injected(FIRST, &press(MouseButton::Left, true));
        assert_eq!(buttons.target(SECOND, &press(MouseButton::Left, false)), FIRST);
        assert_eq!(buttons.held.len(), 1, "a release is not recorded until it is posted");
    }

    #[test]
    fn a_press_that_swaps_the_injector_still_owns_the_button_so_the_release_follows() {
        let mut buttons = ButtonOwners::default();
        // The press is addressed to FIRST; its injector is replaced (new CoreGraphics id) and
        // `retire` runs before the press is posted through the new injector.
        let down = press(MouseButton::Left, true);
        let target = buttons.target(FIRST, &down);
        buttons.retire(target);
        buttons.injected(target, &down);
        assert_eq!(buttons.held, [(MouseButton::Left, FIRST)]);
        // The release from the other screen goes to the new injector, which lifts the button.
        assert_eq!(buttons.target(SECOND, &press(MouseButton::Left, false)), FIRST);
    }

    #[test]
    fn buttons_of_different_displays_are_kept_apart_and_a_retire_lets_go_of_that_displays_only() {
        let mut buttons = ButtonOwners::default();
        assert_eq!(send(&mut buttons, FIRST, &press(MouseButton::Left, true)), FIRST);
        assert_eq!(send(&mut buttons, SECOND, &press(MouseButton::Right, true)), SECOND);
        // A press of a button another display holds goes to that holder.
        assert_eq!(send(&mut buttons, SECOND, &press(MouseButton::Left, true)), FIRST);
        // The first screen goes away (its injector lifted the left button).
        buttons.retire(FIRST);
        assert_eq!(send(&mut buttons, SECOND, &press(MouseButton::Left, false)), SECOND);
        // The right button is still the second screen's.
        assert_eq!(send(&mut buttons, FIRST, &press(MouseButton::Right, false)), SECOND);
        assert!(buttons.held.is_empty());
    }

    #[test]
    fn a_main_display_that_moved_or_changed_its_mode_is_noticed() {
        let main = MainState {
            id: 1,
            pixels: (3024, 1964),
            hz: 120,
            frame: Rect { x: 0.0, y: 0.0, w: 1512.0, h: 982.0 },
        };
        assert_eq!(main.changed(&main.clone()), None);
        let moved = MainState { frame: Rect { x: -1920.0, ..main.frame }, ..main.clone() };
        assert!(main.changed(&moved).is_some());
        let mode = MainState { pixels: (1920, 1080), ..main.clone() };
        assert!(main.changed(&mode).is_some());
        let rate = MainState { hz: 60, ..main.clone() };
        assert!(main.changed(&rate).is_some());
        let scale = MainState { frame: Rect { w: 3024.0, h: 1964.0, ..main.frame }, ..main.clone() };
        assert!(main.changed(&scale).is_some());
    }

    fn params() -> VideoParams {
        VideoParams {
            display: DisplayInfo {
                id: 0,
                name: "test".into(),
                width: SYNTHETIC_WIDTH as u16,
                height: SYNTHETIC_HEIGHT as u16,
                refresh_hz: 60,
                is_virtual: false,
            },
            codec: Codec::Hevc,
            fps: 30,
            limits: None,
            client_cursor: false,
            side: Default::default(),
            control: Default::default(),
        }
    }

    async fn next(frames: &mut mpsc::Receiver<EncodedFrame>) -> EncodedFrame {
        tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .expect("a frame within 5 s")
            .expect("stream open")
    }

    /// A static screen sends no new capture frames: the kept frame is encoded again when a
    /// keyframe is wanted. No permission needed (real VideoToolbox, a synthetic buffer).
    #[test]
    fn idle_screen_repeats_the_kept_frame_as_a_keyframe_on_request() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let request = Arc::new(AtomicBool::new(true));
            let (pipeline, mut frames) =
                Pipeline::new(EncoderConfig::new(1280, 720, 30), request.clone(), StreamControl::default())
                    .unwrap();
            let pipeline = Arc::new(pipeline);
            let buffer = synthetic::new_nv12_buffer(1280, 720).unwrap();
            synthetic::fill_moving_pattern(&buffer, 3).unwrap();
            assert!(
                pipeline.submitter.on_frame(SharedPixelBuffer::new(buffer)),
                "the capture's one and only frame"
            );
            let first = next(&mut frames).await;
            assert!(first.keyframe, "the stream starts with a keyframe");

            // The screen stays idle (no further capture). The first keyframe armed a run of
            // repeated delta frames; a keyframe is wanted again in the middle of it.
            let _repeater = Repeater::start(pipeline.clone(), 30, request.clone(), None).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            request.store(true, Ordering::SeqCst);
            let mut again = next(&mut frames).await;
            let mut skipped = 0;
            while !again.keyframe {
                skipped += 1;
                assert!(skipped < 10, "no repeated keyframe within 10 frames of the request");
                again = next(&mut frames).await;
            }
            let units = split_nal_units(&again.data);
            assert_eq!(hevc_nal_type(units[0][0]), HEVC_VPS, "with the parameter sets in front");
            assert!(!request.load(Ordering::SeqCst), "the request is served");
            // A client that lost that keyframe needs a later frame to notice: the idle screen
            // keeps sending (small) frames for a while without any new capture.
            let later = next(&mut frames).await;
            assert!(!later.keyframe, "a repeated delta frame follows the repeated keyframe");
        });
    }

    /// The system stopping the capture ends the frame channel, which ends the host's video loop.
    #[test]
    fn closing_the_pipeline_ends_the_frame_channel() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let (pipeline, mut frames) = Pipeline::new(
                EncoderConfig::new(1280, 720, 30),
                Arc::new(AtomicBool::new(false)),
                StreamControl::default(),
            )
            .unwrap();
            pipeline.close();
            let ended = tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("the channel closes");
            assert!(ended.is_none());
        });
    }

    /// Real VideoToolbox encoding of the synthetic pattern: needs no permission.
    #[test]
    fn synthetic_hevc_starts_with_a_keyframe_and_keyframes_on_request() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        runtime.block_on(async {
            let backend = SyntheticHevcBackend::default();
            let mut stream = backend.start_video(&params()).expect("start");
            let first = next(&mut stream.frames).await;
            assert!(first.keyframe, "the stream starts with a keyframe");
            let units = split_nal_units(&first.data);
            assert_eq!(hevc_nal_type(units[0][0]), HEVC_VPS, "VPS before the first picture");
            let mut deltas = 0;
            while deltas < 5 {
                if !next(&mut stream.frames).await.keyframe {
                    deltas += 1;
                }
            }
            stream.keyframe_request.store(true, Ordering::SeqCst);
            let mut waited = 0;
            while !next(&mut stream.frames).await.keyframe {
                waited += 1;
                assert!(waited < 30, "no keyframe within 30 frames of the request");
            }
            assert!(!stream.keyframe_request.load(Ordering::SeqCst), "the backend clears the request");
        });
    }
}
