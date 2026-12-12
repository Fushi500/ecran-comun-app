//! Linux host wiring for Wayland capture/input, VA-API HEVC and Pulse monitor audio.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_core::clock::now_us;
use ec_core::media::{
    AudioStream, EXTENDER_DISPLAY_BASE, EncodedFrame, InputSink, MediaBackend, NoopInputSink, StreamControl,
    StreamWake, SyntheticBackend, VideoParams, VideoStream, extender_ids,
};
use ec_core::proto::input::InputEvent;
use ec_core::proto::msg::{AudioCodec, Codec, DisplayInfo, VideoLimits};
use ec_core::{Error, Result};
use ec_platform::audio_pipeline::OpusStage;
use ec_platform::linux::audio::Monitor;
use ec_platform::linux::capture::{Capture, Frame, Pixels};
use ec_platform::linux::encode::{
    self, DEFAULT_BITRATE_BPS, Encoder, Pattern, SYNTHETIC_HEIGHT, SYNTHETIC_WIDTH,
};
use ec_platform::linux::input::InputWorker;
use ec_platform::linux::outputs::{self, ExtenderOutput, Outputs};
use ec_platform::linux::route::{self, Lease, RealPactl};
use ec_platform::opus::{DEFAULT_BITRATE, FRAME_VALUES, SAMPLE_RATE};
use tokio::sync::mpsc;

use crate::HostBackend;
use crate::pacing::{PAUSE_POLL, PauseGate, Phase, RateFollower, wanted_bps};
use crate::submit::{Encode, Submitter, idle_tail_for_fps};

const CHANNEL_DEPTH: usize = 4;
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Fallback wait cap for event-driven PulseAudio capture (normal fragments wake immediately
/// via eventfd; this only bounds stop/silence latency).
const AUDIO_WAIT: Duration = Duration::from_millis(50);
/// A new target rate reopens the encoder (the next frame is an IDR), so small moves are
/// ignored and changes are spaced out.
const RATE_BAND_PERCENT: u64 = 20;
const RATE_INTERVAL: Duration = Duration::from_secs(1);
/// The extender screen's size when the extender does not say (`VideoLimits`).
const EXTENDER_DEFAULT: (u32, u32) = (1920, 1080);
const EXTENDER_MIN: u32 = 320;
const EXTENDER_MAX: u32 = 7680;
/// A new extender output shows up as a Wayland global a moment after Hyprland made it.
const EXTENDER_OPEN_WAIT: Duration = Duration::from_secs(3);
/// How long a new start of an extender screen waits for the previous one of the same display
/// to be fully gone.
const TURN_WAIT: Duration = Duration::from_secs(10);

fn fail(error: impl ToString) -> Error {
    Error::Protocol(error.to_string())
}

/// `state_dir` holds the audio restore file; with it the host silences its own speakers while
/// a station listens (see `ec_platform::linux::route`), without it the speakers stay on.
pub(super) fn backend(
    output: &str,
    view_only: bool,
    state_dir: Option<&Path>,
) -> std::result::Result<HostBackend, String> {
    // First of all: an output the operator keeps off limits is neither captured nor driven.
    outputs::preflight(output)?;
    if let Some(dir) = state_dir {
        // A host and its guard that both died left the speakers diverted.
        route::recover(&RealPactl, dir);
    }
    let geometry = Capture::open(output)?.geometry();
    let input: Option<Arc<InputWorker>> =
        if view_only { None } else { Some(Arc::new(InputWorker::start(output.to_owned())?)) };
    let mut displays = vec![display(output, geometry.width, geometry.height, geometry.refresh_hz)];
    let extenders = extenders(output, input.clone(), &mut displays)?;
    Ok(HostBackend {
        displays,
        media: Arc::new(LinuxBackend {
            output: Some(output.to_owned()),
            state_dir: state_dir.map(Path::to_owned),
            extenders,
            quality: false,
        }),
        input: match input {
            Some(worker) => Arc::new(WaylandInput(worker)),
            None => Arc::new(NoopInputSink),
        },
    })
}

/// The extender screens this host can make: one Hyprland output per extender, up to
/// `MAX_EXTENDERS`. Outputs a crashed host left behind (named exactly `ecran-ext-<id>` for
/// one of those ids) are removed first. Without a Hyprland control socket there are none;
/// a served output the operator keeps off limits (`EC_PROTECTED_OUTPUTS`) or a malformed
/// `EC_LEASE_STATUS_COMMAND` is an error (the host does not start).
fn extenders(
    output: &str,
    input: Option<Arc<InputWorker>>,
    displays: &mut Vec<DisplayInfo>,
) -> std::result::Result<Option<Extenders>, String> {
    let Some(outputs) = Outputs::from_env(output)? else {
        tracing::info!(
            "no Hyprland control socket (is HYPRLAND_INSTANCE_SIGNATURE or WAYLAND_DISPLAY set?); no extender screens"
        );
        return Ok(None);
    };
    outputs.can_serve()?;
    let ids: Vec<u8> = extender_ids().collect();
    match outputs.cleanup_leftovers(&ids) {
        Ok(removed) if !removed.is_empty() => {
            tracing::info!(outputs = %removed.join(", "), "removed extender outputs a previous host left behind");
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not look for leftover extender outputs"),
    }
    displays.extend(extender_ids().map(|id| DisplayInfo {
        id,
        name: format!("Extender {} (virtual)", id - EXTENDER_DISPLAY_BASE + 1),
        width: EXTENDER_DEFAULT.0 as u16,
        height: EXTENDER_DEFAULT.1 as u16,
        refresh_hz: 60,
        is_virtual: true,
    }));
    let turns = ids.into_iter().map(|id| (id, Arc::default())).collect();
    Ok(Some(Extenders { outputs, input, turns }))
}

fn display(name: &str, width: u16, height: u16, refresh_hz: u16) -> DisplayInfo {
    DisplayInfo { id: 0, name: name.into(), width, height, refresh_hz, is_virtual: false }
}

pub(super) fn synthetic_hevc() -> HostBackend {
    HostBackend {
        displays: vec![display("Synthetic HEVC pattern", SYNTHETIC_WIDTH, SYNTHETIC_HEIGHT, 60)],
        media: Arc::new(LinuxBackend { output: None, state_dir: None, extenders: None, quality: false }),
        input: Arc::new(NoopInputSink),
    }
}

/// The picture-quality pattern (`ec_quality`) as XRGB, the format the screen capture
/// delivers, through the real encoder; sent only when it changes, like a captured screen.
pub(super) fn quality_pattern() -> HostBackend {
    let (width, height) = (ec_quality::WIDTH as u16, ec_quality::HEIGHT as u16);
    HostBackend {
        displays: vec![display("Quality pattern", width, height, 60)],
        media: Arc::new(LinuxBackend { output: None, state_dir: None, extenders: None, quality: true }),
        input: Arc::new(NoopInputSink),
    }
}

struct WaylandInput(Arc<InputWorker>);

impl InputSink for WaylandInput {
    fn inject(&self, event: &InputEvent) {
        self.0.inject(event);
    }
}

struct LinuxBackend {
    output: Option<String>,
    state_dir: Option<PathBuf>,
    extenders: Option<Extenders>,
    /// Without an output: the quality pattern instead of the moving diagnostic pattern.
    quality: bool,
}

/// What an extender screen is made of: the outputs of the compositor and the input worker
/// that gets a pointer bound to each of them (none when the host is view-only).
struct Extenders {
    outputs: Arc<Outputs>,
    input: Option<Arc<InputWorker>>,
    /// One turn per extender display id.
    turns: Vec<(u8, Arc<Turn>)>,
}

/// A flag a new extender screen of one display waits on while the previous one of that
/// display is being taken down: the output of the old stream must not be removed by the new
/// start, and the old stream's guard must not detach the new one's pointer.
#[derive(Default)]
struct Turn {
    busy: Mutex<bool>,
    freed: Condvar,
}

/// Holding the turn; dropping it lets the next start of that display go on.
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

/// The size of an extender screen: what the extender asked for (`VideoLimits`), else
/// 1920x1080, rounded down to even numbers.
fn extender_size(limits: Option<&VideoLimits>) -> Result<(u32, u32)> {
    let (width, height) = limits
        .filter(|l| l.max_width > 0 && l.max_height > 0)
        .map_or(EXTENDER_DEFAULT, |l| (u32::from(l.max_width), u32::from(l.max_height)));
    let (width, height) = (width & !1, height & !1);
    if !(EXTENDER_MIN..=EXTENDER_MAX).contains(&width) || !(EXTENDER_MIN..=EXTENDER_MAX).contains(&height) {
        return Err(fail(format!("an extender screen of {width}x{height} is out of range")));
    }
    Ok((width, height))
}

/// The pointer of an extender display on the input thread; dropping it takes the display
/// out of the layout and destroys the pointer (and waits until the compositor has seen it).
struct DisplayInput {
    worker: Arc<InputWorker>,
    display_id: u8,
}

impl Drop for DisplayInput {
    fn drop(&mut self) {
        self.worker.detach(self.display_id);
    }
}

/// An extender screen's stream. Fields drop in order: the video worker is stopped and
/// joined (its capture hands everything back to the compositor first), then the input
/// mapping goes, then the output itself is removed, and only then the display's turn is
/// given up so the next start of it can go on.
struct ExtenderStream {
    _video: Box<dyn Send>,
    _input: Option<DisplayInput>,
    _output: ExtenderOutput,
    _turn: TurnHeld,
}

impl MediaBackend for LinuxBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::Hevc]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        if self.output.is_some() { vec![AudioCodec::Opus] } else { vec![AudioCodec::Synthetic] }
    }

    fn start_video(&self, params: &VideoParams) -> Result<VideoStream> {
        if extender_ids().contains(&params.display.id) {
            return self.start_extender(params);
        }
        self.spawn_video(params, self.output.as_deref(), None)
    }

    fn start_audio(&self) -> Result<AudioStream> {
        if self.output.is_none() {
            return SyntheticBackend::default().start_audio();
        }
        let (tx, frames) = mpsc::channel(CHANNEL_DEPTH);
        let stop = Arc::new(AtomicBool::new(false));
        let (startup, ready) = std_mpsc::sync_channel(1);
        let worker_stop = stop.clone();
        // Held until the audio worker has joined: the speakers come back after the capture ends.
        let lease = self.state_dir.as_deref().and_then(Lease::acquire);
        let source = lease.as_ref().map(|_| route::MONITOR);
        let thread = thread::Builder::new()
            .name("ec-pulse-audio".into())
            .spawn(move || {
                let result = Monitor::open(source).and_then(|mut monitor| {
                    while !monitor.ready()? {
                        if worker_stop.load(Ordering::Acquire) {
                            return Err("Pulse monitor startup canceled".into());
                        }
                        monitor.wait(AUDIO_WAIT);
                    }
                    let stage =
                        OpusStage::new(SAMPLE_RATE, DEFAULT_BITRATE).map_err(|err| err.to_string())?;
                    Ok((monitor, stage))
                });
                match result {
                    Ok((monitor, stage)) => {
                        if startup.send(Ok(())).is_ok()
                            && let Err(error) = run_audio(monitor, stage, &worker_stop, &tx)
                        {
                            tracing::warn!(%error, "Linux audio stopped");
                        }
                    }
                    Err(error) => {
                        let _ = startup.send(Err(error));
                    }
                }
            })
            .map_err(fail)?;
        let guard = Box::new(AudioGuard { stop, thread: Some(thread), _lease: lease });
        ready.recv_timeout(START_TIMEOUT).map_err(fail)?.map_err(fail)?;
        Ok(AudioStream { frames, guard })
    }
}

impl LinuxBackend {
    /// Makes the extender's output at the size it asked for, puts a pointer on it, and
    /// captures it.
    fn start_extender(&self, params: &VideoParams) -> Result<VideoStream> {
        let extenders =
            self.extenders.as_ref().ok_or_else(|| fail("this host serves no extender screens"))?;
        let (width, height) = extender_size(params.limits.as_ref())?;
        let display_id = params.display.id;
        // A quick resubscribe waits until the previous stream of this display is fully gone.
        // First thing and so dropped last: every early return below gives the turn up only
        // after what it made has been undone.
        let turn = extenders
            .turns
            .iter()
            .find(|(id, _)| *id == display_id)
            .ok_or_else(|| fail("this host serves no such extender screen"))?
            .1
            .take(TURN_WAIT)
            .ok_or_else(|| fail("the previous extender screen is still being removed"))?;
        // Declared in the order they are made: dropped in reverse, so a failure anywhere
        // below undoes the earlier steps (pointer first, then the output).
        let output = extenders.outputs.create(display_id, width, height, params.side).map_err(fail)?;
        let input = match &extenders.input {
            Some(worker) => {
                worker.attach(display_id, output.name(), output.rect()).map_err(fail)?;
                Some(DisplayInput { worker: worker.clone(), display_id })
            }
            None => None,
        };
        // The stream is the size the output was made at, not the advertised default.
        let mut params = params.clone();
        params.display.width = width as u16;
        params.display.height = height as u16;
        tracing::info!(display_id, output = output.name(), width, height, side = ?params.side, "extender screen");
        let stream = self.spawn_video(&params, Some(output.name()), Some(EXTENDER_OPEN_WAIT))?;
        Ok(VideoStream {
            frames: stream.frames,
            keyframe_request: stream.keyframe_request,
            guard: Box::new(ExtenderStream {
                _video: stream.guard,
                _input: input,
                _output: output,
                _turn: turn,
            }),
            cursor: stream.cursor,
        })
    }

    /// Starts the capture and encode worker for `output` (None: the synthetic pattern).
    /// With `wait_for_output` the output may still be appearing, and the guard joins the
    /// worker, so everything it holds is released when the guard is gone; without, the
    /// worker is left to finish on its own.
    fn spawn_video(
        &self,
        params: &VideoParams,
        output: Option<&str>,
        wait_for_output: Option<Duration>,
    ) -> Result<VideoStream> {
        let (tx, frames) = mpsc::channel(CHANNEL_DEPTH);
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let request = keyframe_request.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let (startup, ready) = std_mpsc::sync_channel(1);
        let params = params.clone();
        let output = output.map(str::to_owned);
        let quality = self.quality && output.is_none();
        let worker_stop = stop.clone();
        let wake = params.control.wake.clone();
        let thread = thread::Builder::new()
            .name("ec-vaapi-video".into())
            .spawn(move || {
                let result =
                    VideoWorker::open(output.as_deref(), wait_for_output, &params, tx, request, quality);
                match result {
                    Ok(mut worker) => {
                        if startup.send(Ok(())).is_ok()
                            && let Err(error) = worker.run(&worker_stop)
                        {
                            tracing::warn!(%error, "Linux video stopped");
                        }
                    }
                    Err(error) => {
                        let _ = startup.send(Err(error));
                    }
                }
            })
            .map_err(fail)?;
        let guard = Box::new(VideoGuard { stop, wake, thread: wait_for_output.is_some().then_some(thread) });
        ready.recv_timeout(START_TIMEOUT).map_err(fail)?.map_err(fail)?;
        Ok(VideoStream { frames, keyframe_request, guard, cursor: None })
    }
}

/// Stops the video worker. An extender's worker is joined (its capture is closed when the
/// guard is gone); the served display's is not waited for.
struct VideoGuard {
    stop: Arc<AtomicBool>,
    wake: Arc<StreamWake>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for VideoGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct AudioGuard {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    /// Dropped after `drop` has joined the worker.
    _lease: Option<Lease>,
}

impl Drop for AudioGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

struct VideoWorker {
    // Field order is load-bearing: fields drop top to bottom, so every frame (a `wl_buffer`
    // the submitter keeps for the idle repeat, or the encoder still holds) is released
    // before `Capture::drop` hands everything back to the compositor and does its roundtrip.
    // A frame destroyed after that roundtrip would be flushed late, racing the removal of
    // the output.
    submitter: Submitter<VideoEncoder>,
    encoder: Arc<VideoEncoder>,
    capture: Option<Capture>,
    tick: Duration,
    limit_capture_rate: bool,
    control: StreamControl,
    max_kbps: u32,
    rate: RateFollower,
    request: Arc<AtomicBool>,
    quality: Option<QualitySource>,
}

/// The quality pattern's clock and the state last handed to the encoder.
struct QualitySource {
    page: ec_quality::pattern::Page,
    start: Option<Instant>,
    shown: Option<ec_quality::Marker>,
}

// A capture can finish before the next encode slot and be the last change on an idle output.
struct CapturePacer<T> {
    interval: Duration,
    next: Instant,
    deferred: Option<T>,
}

impl<T> CapturePacer<T> {
    fn new(interval: Duration, now: Instant) -> Self {
        Self { interval, next: now, deferred: None }
    }

    fn poll_timeout(&self, now: Instant, tick: Duration) -> Duration {
        if self.deferred.is_some() { self.next.saturating_duration_since(now).min(tick) } else { tick }
    }

    fn update(&mut self, now: Instant, captured: Option<T>) -> Option<T> {
        if captured.is_some() {
            self.deferred = captured;
        }
        if now < self.next {
            return None;
        }
        let frame = self.deferred.take()?;
        self.next = now + self.interval;
        Some(frame)
    }
}

enum Picture {
    /// `submitted` turns true on the first encode. An idle-screen repeat of the same frame is
    /// stamped with the submit time instead of the old capture time, so a host resumed after a
    /// pause (which accepts keyframes from the resume time on) takes the repeat.
    Screen {
        frame: Frame,
        pts_us: u64,
        submitted: AtomicBool,
    },
    Pattern {
        pts_us: u64,
    },
    /// A quality pattern frame in XRGB; `submitted` as for `Screen`.
    Xrgb {
        pixels: Vec<u8>,
        pts_us: u64,
        submitted: AtomicBool,
    },
}

struct EncoderState {
    encoder: Encoder,
    width: u16,
    height: u16,
    fps: u16,
    pattern: Option<Pattern>,
    force: bool,
    error: Option<String>,
}

struct VideoEncoder {
    state: Mutex<EncoderState>,
    output: mpsc::Sender<EncodedFrame>,
    in_flight: Arc<AtomicUsize>,
    request: Arc<AtomicBool>,
}

impl Encode for VideoEncoder {
    type Buffer = Picture;

    fn request_keyframe(&self) {
        self.state.lock().unwrap().force = true;
    }

    fn encode_buffer(&self, picture: &Picture) -> std::result::Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let EncoderState { encoder, pattern, force, error, .. } = &mut *state;
        // A keyframe is stamped at submit: one requested for a resumed stream is only accepted
        // with a stamp from the resume on, and the picture may have been captured before it.
        let (result, pts_us) = match picture {
            Picture::Screen { frame, pts_us, submitted } => {
                let repeat = submitted.swap(true, Ordering::Relaxed);
                let pts_us = if repeat || *force { now_us() } else { *pts_us };
                (encode::captured(encoder, frame, *force), pts_us)
            }
            Picture::Pattern { pts_us } => {
                let pts_us = if *force { now_us() } else { *pts_us };
                (pattern.as_mut().unwrap().encode(encoder, *force), pts_us)
            }
            Picture::Xrgb { pixels, pts_us, submitted } => {
                let repeat = submitted.swap(true, Ordering::Relaxed);
                let pts_us = if repeat || *force { now_us() } else { *pts_us };
                let stride = ec_quality::WIDTH as u32 * 4;
                (encoder.rgb(encode::XRGB8888, pixels, stride, false, *force), pts_us)
            }
        };
        let packet = result.and_then(|data| {
            let keyframe = encode::is_idr(data);
            if *force && !keyframe {
                return Err("VA-API did not emit the requested IDR".into());
            }
            if let Ok(slot) = self.output.try_reserve() {
                slot.send(EncodedFrame { data: Bytes::copy_from_slice(data), keyframe, pts_us });
            } else {
                self.request.store(true, Ordering::SeqCst);
            }
            Ok(())
        });
        if let Err(err) = packet {
            *error = Some(err.clone());
            return Err(err);
        }
        *force = false;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

impl VideoWorker {
    /// `wait_for_output`: the output was just made and may take that long to be there.
    fn open(
        output: Option<&str>,
        wait_for_output: Option<Duration>,
        params: &VideoParams,
        tx: mpsc::Sender<EncodedFrame>,
        request: Arc<AtomicBool>,
        quality: bool,
    ) -> std::result::Result<Self, String> {
        if !(params.display.id == 0 || extender_ids().contains(&params.display.id))
            || params.codec != Codec::Hevc
        {
            return Err("Linux host only serves HEVC on display 0 and its extender screens".into());
        }
        let capture = output
            .map(|name| match wait_for_output {
                Some(wait) => Capture::open_waiting(name, wait),
                None => Capture::open(name),
            })
            .transpose()?;
        if let Some(capture) = &capture {
            let geometry = capture.geometry();
            if (geometry.width, geometry.height) != (params.display.width, params.display.height) {
                return Err("Wayland output mode changed; restart the host".into());
            }
        }
        let fps = params.fps.clamp(1, 240);
        let limit_capture_rate = capture.as_ref().is_some_and(|source| fps < source.geometry().refresh_hz);
        let max_kbps = params.limits.map_or(0, |limits| limits.max_kbps);
        let bitrate =
            wanted_bps(params.control.bitrate_bps.load(Ordering::Relaxed), DEFAULT_BITRATE_BPS, max_kbps);
        let encoder = Encoder::open(params.display.width, params.display.height, fps, bitrate)?;
        params.control.applied_bitrate_bps.store(bitrate, Ordering::Relaxed);
        let in_flight = Arc::new(AtomicUsize::new(0));
        let encoder = Arc::new(VideoEncoder {
            state: Mutex::new(EncoderState {
                encoder,
                width: params.display.width,
                height: params.display.height,
                fps,
                pattern: (capture.is_none() && !quality).then(Pattern::new),
                force: true,
                error: None,
            }),
            output: tx,
            in_flight: in_flight.clone(),
            request: request.clone(),
        });
        let submitter =
            Submitter::with_idle_tail(encoder.clone(), in_flight, 1, request.clone(), idle_tail_for_fps(fps));
        Ok(Self {
            submitter,
            encoder,
            capture,
            tick: Duration::from_secs(1) / u32::from(fps),
            limit_capture_rate,
            control: params.control.clone(),
            max_kbps,
            rate: RateFollower::new(bitrate, max_kbps, RATE_BAND_PERCENT, RATE_INTERVAL),
            request,
            quality: quality.then(|| QualitySource { page: Default::default(), start: None, shown: None }),
        })
    }

    /// Moves the encoder to the core's target rate when it is far enough from the current one.
    /// VA-API fixes the rate when the encoder opens, so this opens a new encoder; its first
    /// frame is an IDR with parameter sets, and the next submitted frame is asked to be one.
    fn follow_bitrate(&mut self) {
        let wanted =
            wanted_bps(self.control.bitrate_bps.load(Ordering::Relaxed), DEFAULT_BITRATE_BPS, self.max_kbps);
        let previous = self.rate.current();
        let Some(bps) = self.rate.update(Instant::now(), wanted) else { return };
        let mut state = self.encoder.state.lock().unwrap();
        match Encoder::open(state.width, state.height, state.fps, bps) {
            Ok(encoder) => {
                state.encoder = encoder;
                state.force = true;
                self.control.applied_bitrate_bps.store(bps, Ordering::Relaxed);
                self.request.store(true, Ordering::SeqCst);
                tracing::info!(from_bps = previous, to_bps = bps, "Linux video bitrate changed");
            }
            Err(error) => {
                self.rate.rollback(previous);
                tracing::warn!(%error, bps, "Linux video bitrate change failed; keeping {previous} bit/s");
            }
        }
    }

    fn run(&mut self, stop: &AtomicBool) -> std::result::Result<(), String> {
        let mut primed = false;
        let mut next = Instant::now();
        let capture_interval = if self.limit_capture_rate { self.tick } else { Duration::ZERO };
        let mut pacer = CapturePacer::new(capture_interval, next);
        let mut gate = PauseGate::default();
        while !stop.load(Ordering::Acquire) && !self.encoder.output.is_closed() {
            match gate.observe(self.control.paused.load(Ordering::SeqCst)) {
                Phase::Run => {}
                Phase::Pausing | Phase::Paused => {
                    if let Some(capture) = &mut self.capture {
                        // No screencopy request stays outstanding while nobody watches.
                        capture.cancel()?;
                    }
                    self.control.wait_timeout_while(stop, PAUSE_POLL, || {
                        self.control.paused.load(Ordering::SeqCst) && !self.encoder.output.is_closed()
                    });
                    continue;
                }
                Phase::Resumed => {
                    // Nothing taken before the pause is used again: the next capture is a full
                    // copy (not a wait for damage), the idle repeat waits for it, and the core's
                    // keyframe request is made sure of.
                    primed = false;
                    next = Instant::now();
                    pacer = CapturePacer::new(capture_interval, next);
                    self.request.store(true, Ordering::SeqCst);
                }
            }
            self.follow_bitrate();
            if let Some(capture) = &mut self.capture {
                capture.request(primed)?;
                let captured = capture
                    .poll(pacer.poll_timeout(Instant::now(), self.tick))?
                    .map(|frame| (frame, now_us()));
                if let Some((frame, pts_us)) = pacer.update(Instant::now(), captured) {
                    let dma = matches!(frame.pixels(), Pixels::Dmabuf(_));
                    if self.submitter.on_frame(Picture::Screen {
                        frame,
                        pts_us,
                        submitted: AtomicBool::new(false),
                    }) {
                        primed = true;
                    } else if let Some(err) = self.encoder.state.lock().unwrap().error.take() {
                        if dma && err.starts_with("map DRM PRIME into VA-API") {
                            capture.use_shm(&err)?;
                            primed = false;
                        } else {
                            return Err(err);
                        }
                    }
                } else if primed
                    && pacer.deferred.is_none()
                    && !self.submitter.repeat_idle(self.tick)
                    && let Some(err) = self.encoder.state.lock().unwrap().error.take()
                {
                    return Err(err);
                }
            } else if let Some(quality) = &mut self.quality {
                thread::sleep(next.saturating_duration_since(Instant::now()));
                // Like a captured screen: a new picture only when it changes, else the
                // idle path (a requested keyframe, then its repeats).
                let start = *quality.start.get_or_insert_with(Instant::now);
                let marker = ec_quality::state_at(start.elapsed());
                if quality.shown != Some(marker) {
                    let pixels = quality.page.xrgb(marker);
                    let picture =
                        Picture::Xrgb { pixels, pts_us: now_us(), submitted: AtomicBool::new(false) };
                    if self.submitter.on_frame(picture) {
                        quality.shown = Some(marker);
                    }
                } else {
                    self.submitter.repeat_idle(self.tick);
                }
                if let Some(err) = self.encoder.state.lock().unwrap().error.take() {
                    return Err(err);
                }
                next = (next + self.tick).max(Instant::now());
            } else {
                thread::sleep(next.saturating_duration_since(Instant::now()));
                self.submitter.submit(&Picture::Pattern { pts_us: now_us() });
                if let Some(err) = self.encoder.state.lock().unwrap().error.take() {
                    return Err(err);
                }
                next = (next + self.tick).max(Instant::now());
            }
        }
        Ok(())
    }
}

fn run_audio(
    mut monitor: Monitor,
    mut stage: OpusStage,
    stop: &AtomicBool,
    output: &mpsc::Sender<EncodedFrame>,
) -> std::result::Result<(), String> {
    let mut pcm = [0.0; FRAME_VALUES];
    let mut filled = 0;
    let mut origin = None;
    while !stop.load(Ordering::Acquire) && !output.is_closed() {
        let samples = monitor.read(&mut pcm[filled..])?;
        if samples == 0 {
            monitor.wait(AUDIO_WAIT);
            continue;
        }
        filled += samples;
        if filled != pcm.len() {
            continue;
        }
        filled = 0;
        let base = *origin.get_or_insert_with(|| now_us().saturating_sub(10_000));
        stage
            .feed(&pcm, |packet| {
                let _ = output.try_send(EncodedFrame {
                    data: packet.data.into(),
                    keyframe: true,
                    pts_us: base + packet.pts_us,
                });
            })
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_platform::annexb::{hevc_nal_type, split_hevc_access_units, split_nal_units};
    use ec_platform::opus_dec::OpusDecoder;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn latest_early_capture_is_submitted_at_the_deadline_without_more_damage() {
        let start = Instant::now();
        let tick = Duration::from_millis(16);
        let mut pacer = CapturePacer::new(tick, start);
        assert_eq!(pacer.update(start, Some("initial")), Some("initial"));
        assert_eq!(pacer.update(start + tick / 4, Some("early")), None);
        assert_eq!(pacer.update(start + tick / 2, Some("latest")), None);
        assert_eq!(pacer.poll_timeout(start + tick / 2, tick), tick / 2);
        assert_eq!(pacer.update(start + tick, None), Some("latest"));
        assert_eq!(pacer.update(start + tick * 2, None), None);
    }

    fn limits(w: u16, h: u16) -> VideoLimits {
        VideoLimits { display_id: 16, max_width: w, max_height: h, max_kbps: 0 }
    }

    #[test]
    fn an_extender_screen_is_the_size_the_extender_asked_for_rounded_to_even() {
        assert_eq!(extender_size(None).unwrap(), (1920, 1080));
        assert_eq!(extender_size(Some(&limits(0, 0))).unwrap(), (1920, 1080));
        assert_eq!(extender_size(Some(&limits(1280, 800))).unwrap(), (1280, 800));
        assert_eq!(extender_size(Some(&limits(1281, 721))).unwrap(), (1280, 720));
        assert!(extender_size(Some(&limits(100, 100))).is_err());
        assert!(extender_size(Some(&limits(9000, 1080))).is_err());
    }

    #[test]
    fn extender_displays_are_the_shared_virtual_ids() {
        let ids: Vec<u8> = extender_ids().collect();
        assert_eq!(ids, [EXTENDER_DISPLAY_BASE, EXTENDER_DISPLAY_BASE + 1]);
        let (tx, _rx) = mpsc::channel(1);
        let params = VideoParams {
            display: DisplayInfo {
                id: 3,
                name: "x".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: false,
            },
            codec: Codec::Hevc,
            fps: 60,
            limits: None,
            control: Default::default(),
            client_cursor: false,
            side: Default::default(),
        };
        let err = VideoWorker::open(None, None, &params, tx, Arc::default(), false).err().unwrap();
        assert!(err.contains("extender"), "{err}");
    }

    #[test]
    fn an_extender_video_guard_waits_for_its_worker_and_the_served_one_does_not() {
        let finished = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, finished) = (stop.clone(), finished.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(50));
                finished.store(true, Ordering::Release);
            })
        };
        drop(VideoGuard { stop, wake: Arc::default(), thread: Some(thread) });
        assert!(finished.load(Ordering::Acquire), "the guard returned before the worker ended");

        let stop = Arc::new(AtomicBool::new(false));
        drop(VideoGuard { stop: stop.clone(), wake: Arc::default(), thread: None });
        assert!(stop.load(Ordering::Acquire));

        // Dropping VideoGuard while the worker is parked on StreamControl wakes teardown immediately.
        let control = StreamControl::default();
        control.paused.store(true, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let (c_worker, s_worker) = (control.clone(), stop.clone());
        let parked = thread::spawn(move || {
            while !s_worker.load(Ordering::Acquire) {
                c_worker.wait_while_paused(&s_worker, Duration::from_secs(5));
            }
        });
        thread::sleep(Duration::from_millis(20));
        let started = Instant::now();
        drop(VideoGuard { stop, wake: control.wake, thread: Some(parked) });
        assert!(started.elapsed() < Duration::from_millis(500), "paused teardown should not wait on timeout");
    }

    #[test]
    fn a_display_turn_is_held_until_the_whole_stream_is_gone() {
        let turn = Arc::new(Turn::default());
        let held = turn.take(Duration::from_millis(10)).unwrap();
        // A resubscribe while the old stream is still stopping waits, then gives up.
        assert!(turn.take(Duration::from_millis(30)).is_none());
        // And goes on as soon as the old stream has dropped its turn.
        let waiter = {
            let turn = turn.clone();
            thread::spawn(move || turn.take(Duration::from_secs(5)).is_some())
        };
        thread::sleep(Duration::from_millis(50));
        drop(held);
        assert!(waiter.join().unwrap());
    }

    /// The output the hardware tests capture: `EC_TEST_OUTPUT`, or the default
    /// output (a laptop panel is usually `EC_TEST_OUTPUT=eDP-1`).
    fn test_output() -> String {
        std::env::var("EC_TEST_OUTPUT").unwrap_or_else(|_| ec_platform::linux::DEFAULT_OUTPUT.into())
    }

    #[test]
    #[ignore = "read-only capture of EC_TEST_OUTPUT (default HDMI-A-2), requires the Wayland session and VA-API"]
    fn capture_sixty_frames_and_measure_encode() {
        let output = test_output();
        let mut capture = Capture::open(&output).unwrap();
        let geometry = capture.geometry();
        assert!(geometry.width > 0 && geometry.height > 0);
        let mut encoder = Encoder::open(geometry.width, geometry.height, 60, DEFAULT_BITRATE_BPS).unwrap();
        let mut timings = Vec::new();
        let mut stream = Vec::new();
        let mut dma_frames = 0;
        let start = Instant::now();
        while timings.len() < 60 && start.elapsed() < Duration::from_secs(20) {
            capture.request(false).unwrap();
            if let Some(frame) = capture.poll(Duration::from_millis(20)).unwrap() {
                let begin = Instant::now();
                let data = encode::captured(&mut encoder, &frame, timings.len() == 30);
                let dma = matches!(frame.pixels(), Pixels::Dmabuf(_));
                match data {
                    Ok(data) => {
                        timings.push(begin.elapsed().as_secs_f64() * 1_000.0);
                        stream.extend_from_slice(data);
                        dma_frames += usize::from(dma);
                    }
                    Err(err) if dma && timings.is_empty() && err.starts_with("map DRM PRIME into VA-API") => {
                        eprintln!("DMA-BUF fallback: {err}");
                        capture.use_shm(&err).unwrap();
                    }
                    Err(err) => panic!("{err}"),
                }
            }
        }
        let elapsed = start.elapsed().as_secs_f64();
        assert_eq!(timings.len(), 60);
        let units = split_hevc_access_units(&stream);
        assert_eq!(units.len(), 60);
        for (i, (unit, key)) in units.into_iter().enumerate() {
            assert_eq!(key, i == 0 || i == 30);
            if key {
                let nals: Vec<_> = split_nal_units(unit).iter().map(|nal| hevc_nal_type(nal[0])).collect();
                assert!(
                    nals.windows(4).any(|w| w[..3] == [32, 33, 34] && matches!(w[3], 19 | 20)),
                    "{nals:?}"
                );
            }
        }
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-capture.hevc");
        let mut staging = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(target.parent().unwrap())
            .unwrap();
        staging.write_all(&stream).unwrap();
        staging.persist(&target).unwrap();
        timings.sort_by(f64::total_cmp);
        eprintln!(
            "60 {output} {}x{} frames ({dma_frames} DMA-BUF), {:.2} fps; encode median {:.2} ms, p95 {:.2} ms; {}",
            geometry.width,
            geometry.height,
            60.0 / elapsed,
            (timings[29] + timings[30]) / 2.0,
            timings[56],
            target.display()
        );
    }

    #[tokio::test]
    #[ignore = "read-only capture through the media backend of EC_TEST_OUTPUT (default HDMI-A-2)"]
    async fn real_stream_emits_a_requested_idr() {
        let backend = backend(&test_output(), true, None).unwrap();
        let params = VideoParams {
            display: backend.displays[0].clone(),
            codec: Codec::Hevc,
            fps: 60,
            limits: None,
            client_cursor: false,
            side: Default::default(),
            control: Default::default(),
        };
        let mut stream = backend.media.start_video(&params).unwrap();
        let (first, requested) = tokio::time::timeout(Duration::from_secs(5), async {
            let first = stream.frames.recv().await.unwrap();
            stream.keyframe_request.store(true, Ordering::SeqCst);
            loop {
                let frame = stream.frames.recv().await.unwrap();
                if frame.keyframe {
                    break (first, frame);
                }
            }
        })
        .await
        .unwrap();
        assert!(first.keyframe && encode::is_idr(&first.data));
        assert!(encode::is_idr(&requested.data));
        assert!(requested.pts_us >= first.pts_us);
    }

    #[tokio::test]
    #[ignore = "read-only capture through the media backend of EC_TEST_OUTPUT (default HDMI-A-2)"]
    async fn paused_stream_is_silent_and_resumes_with_a_fresh_idr() {
        let backend = backend(&test_output(), true, None).unwrap();
        let control = StreamControl::default();
        let params = VideoParams {
            display: backend.displays[0].clone(),
            codec: Codec::Hevc,
            fps: 60,
            limits: None,
            client_cursor: false,
            side: Default::default(),
            control: control.clone(),
        };
        let mut stream = backend.media.start_video(&params).unwrap();
        let first =
            tokio::time::timeout(Duration::from_secs(5), stream.frames.recv()).await.unwrap().unwrap();
        assert!(first.keyframe && encode::is_idr(&first.data));

        control.paused.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        while stream.frames.try_recv().is_ok() {}
        // Without the pause gate this request makes the idle repeat emit an IDR within a tick.
        stream.keyframe_request.store(true, Ordering::SeqCst);
        let silent = tokio::time::timeout(Duration::from_secs(1), stream.frames.recv()).await;
        assert!(silent.is_err(), "a frame arrived while paused");

        let resumed_at = now_us();
        stream.keyframe_request.store(true, Ordering::SeqCst);
        control.paused.store(false, Ordering::SeqCst);
        let frame =
            tokio::time::timeout(Duration::from_secs(5), stream.frames.recv()).await.unwrap().unwrap();
        assert!(frame.keyframe && encode::is_idr(&frame.data), "the first frame after a resume is an IDR");
        assert!(frame.pts_us >= resumed_at, "{} < {resumed_at}", frame.pts_us);
        eprintln!(
            "paused 1 s with no frames; resume IDR stamped {} us after the unpause",
            frame.pts_us - resumed_at
        );
    }

    #[tokio::test]
    #[ignore = "read-only capture through the media backend of EC_TEST_OUTPUT (default HDMI-A-2)"]
    async fn a_new_target_bitrate_reopens_the_encoder_with_an_idr() {
        let backend = backend(&test_output(), true, None).unwrap();
        let control = StreamControl::default();
        let params = VideoParams {
            display: backend.displays[0].clone(),
            codec: Codec::Hevc,
            fps: 60,
            limits: None,
            client_cursor: false,
            side: Default::default(),
            control: control.clone(),
        };
        let mut stream = backend.media.start_video(&params).unwrap();
        let first =
            tokio::time::timeout(Duration::from_secs(5), stream.frames.recv()).await.unwrap().unwrap();
        assert!(first.keyframe);
        // Drain the idle repeats that follow the first keyframe, then move the target by 50%.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        while stream.frames.try_recv().is_ok() {}
        control.bitrate_bps.store(15_000_000, Ordering::Relaxed);
        let begin = Instant::now();
        let idr = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame = stream.frames.recv().await.unwrap();
                if frame.keyframe {
                    break frame;
                }
            }
        })
        .await
        .unwrap();
        let nals: Vec<_> = ec_platform::annexb::split_nal_units(&idr.data)
            .iter()
            .map(|nal| ec_platform::annexb::hevc_nal_type(nal[0]))
            .collect();
        assert!(nals.windows(3).any(|w| w == [32, 33, 34]), "{nals:?}");
        eprintln!("bitrate 30 -> 15 Mbit/s: IDR with parameter sets after {:?}", begin.elapsed());
    }

    #[tokio::test]
    #[ignore = "read-only capture from the running PulseAudio monitor on this machine"]
    async fn system_audio_produces_three_seconds_of_opus() {
        let backend =
            LinuxBackend { output: Some(test_output()), state_dir: None, extenders: None, quality: false };
        let mut stream = backend.start_audio().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let mut pcm = [0; FRAME_VALUES];
        let first =
            tokio::time::timeout(Duration::from_secs(5), stream.frames.recv()).await.unwrap().unwrap();
        decoder.decode(Some(&first.data), &mut pcm).unwrap();
        let start = Instant::now();
        for index in 1..300 {
            let packet =
                tokio::time::timeout(Duration::from_secs(1), stream.frames.recv()).await.unwrap().unwrap();
            assert_eq!(packet.pts_us, first.pts_us + index * 10_000);
            assert!(packet.keyframe);
            decoder.decode(Some(&packet.data), &mut pcm).unwrap();
        }
        eprintln!(
            "300 Opus packets, 10 ms PTS steps over 2.990 s, wall time {:.3} s",
            start.elapsed().as_secs_f64()
        );
    }

    #[test]
    #[ignore = "read-only capture from the running PulseAudio monitor on this machine"]
    fn dropping_audio_guard_joins_promptly() {
        let backend =
            LinuxBackend { output: Some(test_output()), state_dir: None, extenders: None, quality: false };
        let stream = backend.start_audio().unwrap();
        thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        drop(stream.guard);
        let elapsed = start.elapsed();
        eprintln!("Pulse audio worker joined in {:.2} ms", elapsed.as_secs_f64() * 1000.0);
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
        assert!(stream.frames.is_closed());
    }
}
