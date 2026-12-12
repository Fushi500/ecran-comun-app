mod decoder;
mod loss;
mod marker;
mod probe;

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ec_clipboard::sync::ClipboardHub;
use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::identity::Identity;
use ec_core::proto::Fingerprint;
use ec_core::proto::msg::{Codec, CursorMode, Subscribe, SubscribeResult, TransferKind, VideoLimits};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval, interval_at, sleep_until};

use crate::Result;
use decoder::{DecodedFrame, Decoder};
use probe::Probe;

pub use loss::LossPlan;
pub use probe::{ProbeOptions, Rect};

pub struct TestOptions {
    pub codec: Codec,
    pub seconds: Option<u64>,
    pub max_size: Option<(u16, u16)>,
    pub max_kbps: Option<u32>,
    /// `Subscribe.max_fps`.
    pub max_fps: u16,
    /// Pause/resume cycles to time (see `WatchToggle`).
    pub watch_toggle: Option<u32>,
    pub dump: Option<PathBuf>,
    /// One CSV row per received frame and loss event (`ec_quality::compare::FrameLog`).
    pub frame_log: Option<PathBuf>,
    /// Drop host packets during the quality pattern's second scroll (through a loopback
    /// relay, timed by the pattern's marker).
    pub loss: Option<LossPlan>,
    pub decode: bool,
    pub probe: Option<ProbeOptions>,
    /// Once, 500 ms after display 0 is subscribed: move the host cursor to this point (host
    /// pixels) and, if `click`, press and release the left button there.
    pub mouse: Option<MouseAction>,
    /// The host display to stream (0 is the main one; 16 the Mac's extender screen).
    pub display: u8,
    /// Connect as an extender: no Activate, so the host keeps its audio and active state
    /// for the station.
    pub extender: bool,
    /// Ask the host to send the cursor instead of drawing it into display 0's video, and
    /// report what arrives (`CursorStats`).
    pub client_cursor: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseAction {
    pub x: u16,
    pub y: u16,
    pub click: bool,
}

impl MouseAction {
    /// The input events for this action on a display of `width` x `height` pixels.
    pub fn inputs(self, width: u16, height: u16) -> Vec<ec_core::proto::input::Input> {
        use ec_core::proto::input::{Input, MouseButton};
        let mut inputs =
            vec![Input::MousePosition { x: self.x, y: self.y, ref_width: width, ref_height: height }];
        if self.click {
            inputs.push(Input::MouseButton { button: MouseButton::Left, pressed: true });
            inputs.push(Input::MouseButton { button: MouseButton::Left, pressed: false });
        }
        inputs
    }
}

#[derive(Clone, Copy, Default)]
pub struct ClientReport {
    pub frames: u64,
    pub keyframes: u64,
    pub bytes: u64,
    pub frames_lost: u64,
    pub frame_gaps_over_100ms: u64,
    pub audio_packets: u64,
    /// Opus audio packets that decode to something louder than silence (-80 dBFS peak).
    pub audio_audible: u64,
    pub decoded_frames: u64,
    pub resolution: Option<(usize, usize)>,
}

impl ClientReport {
    fn since(&self, previous: &Self) -> Self {
        Self {
            frames: self.frames - previous.frames,
            keyframes: self.keyframes - previous.keyframes,
            bytes: self.bytes - previous.bytes,
            frames_lost: self.frames_lost - previous.frames_lost,
            frame_gaps_over_100ms: self.frame_gaps_over_100ms - previous.frame_gaps_over_100ms,
            audio_packets: self.audio_packets - previous.audio_packets,
            audio_audible: self.audio_audible - previous.audio_audible,
            decoded_frames: self.decoded_frames - previous.decoded_frames,
            resolution: self.resolution,
        }
    }

    fn print(&self, out: &mut impl Write, label: &str, pings: &mut [u128], decode: bool) -> Result<()> {
        write!(
            out,
            "{label} frames={} keyframes={} bytes={} frames_lost={} frame_gaps_over_100ms={} audio_packets={} audio_audible={} ping_rtt={}",
            self.frames,
            self.keyframes,
            self.bytes,
            self.frames_lost,
            self.frame_gaps_over_100ms,
            self.audio_packets,
            self.audio_audible,
            summary(pings)
                .map_or_else(|| "n/a".to_owned(), |s| format!("median {}us p95 {}us", s.median, s.p95))
        )?;
        if decode {
            write!(out, " decoded_frames={}", self.decoded_frames)?;
            if let Some((w, h)) = self.resolution {
                write!(out, " resolution={w}x{h}")?;
            }
        }
        writeln!(out)?;
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct Summary {
    median: u128,
    p95: u128,
    min: u128,
    max: u128,
}

fn summary(samples: &mut [u128]) -> Option<Summary> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    let middle = samples[n / 2];
    let median = if n.is_multiple_of(2) { samples[n / 2 - 1].midpoint(middle) } else { middle };
    Some(Summary {
        median,
        p95: samples[n - n / 20 - 1], // nearest rank, ceil(0.95 * n)
        min: samples[0],
        max: samples[n - 1],
    })
}

fn print_summary(out: &mut impl Write, label: &str, samples: &mut [u128], context: &str) -> Result<()> {
    if let Some(s) = summary(samples) {
        writeln!(
            out,
            "{label} samples={} median={}us p95={}us min={}us max={}us {context}",
            samples.len(),
            s.median,
            s.p95,
            s.min,
            s.max
        )?;
    } else {
        writeln!(out, "{label} samples=0 {context}")?;
    }
    Ok(())
}

/// What the host's cursor messages looked like from the station: how many shapes and states
/// arrived and how far apart the states were.
#[derive(Default)]
struct CursorStats {
    shapes: u64,
    states: Vec<std::time::Instant>,
}

impl CursorStats {
    /// `(states per second, intervals between consecutive states in microseconds)`. The rate
    /// is over the time from the first to the last state, so a stream that starts late or
    /// ends early is not diluted.
    fn rate_and_intervals(&self) -> (f64, Vec<u128>) {
        let intervals: Vec<u128> = self.states.windows(2).map(|w| (w[1] - w[0]).as_micros()).collect();
        let span = self
            .states
            .last()
            .zip(self.states.first())
            .map_or(Duration::ZERO, |(last, first)| *last - *first);
        let rate = if span.is_zero() { 0.0 } else { (self.states.len() - 1) as f64 / span.as_secs_f64() };
        (rate, intervals)
    }

    fn print(&self, out: &mut impl Write) -> Result<()> {
        let (rate, mut intervals) = self.rate_and_intervals();
        write!(out, "cursor shapes={} states={} state_rate={rate:.1}/s", self.shapes, self.states.len())?;
        match summary(&mut intervals) {
            Some(s) => {
                writeln!(out, " state_interval median={}us p95={}us max={}us", s.median, s.p95, s.max)?
            }
            None => writeln!(out, " state_interval n/a")?,
        }
        Ok(())
    }
}

/// Splits an Annex B HEVC stream into access units (each NAL with a four-byte start code).
fn split_access_units(data: &[u8]) -> Vec<bytes::Bytes> {
    use ec_platform::annexb::{hevc_nal_type, split_nal_units};
    let mut units = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut has_picture = false;
    for nal in split_nal_units(data) {
        if nal.len() < 3 {
            continue;
        }
        let kind = hevc_nal_type(nal[0]);
        let vcl = kind < 32;
        // A picture ends where the next one's parameter sets, delimiter, prefix SEI or first slice starts.
        let starts_next = (vcl && nal[2] & 0x80 != 0) || matches!(kind, 32..=35 | 39);
        if has_picture && starts_next {
            units.push(bytes::Bytes::from(std::mem::take(&mut current)));
            has_picture = false;
        }
        current.extend_from_slice(&[0, 0, 0, 1]);
        current.extend_from_slice(nal);
        has_picture |= vcl;
    }
    if !current.is_empty() {
        units.push(bytes::Bytes::from(current));
    }
    units
}

/// Feeds a dumped HEVC file to the test client's ffmpeg decoder at `fps` and reports the time
/// from writing each access unit to reading its decoded frame (the `decode_pipe` figure).
pub async fn bench_decode(file: &std::path::Path, fps: u32, out: &mut impl Write) -> Result<()> {
    let units = split_access_units(&tokio::fs::read(file).await?);
    if units.is_empty() || fps == 0 {
        return Err("no access units to decode".into());
    }
    let mut decoder = Decoder::start(None)?;
    let mut ticks = interval(Duration::from_secs(1) / fps);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut delays = Vec::new();
    let mut decoded = 0usize;
    for unit in &units {
        ticks.tick().await;
        decoder.submit(unit.clone())?;
        while let Ok(frame) = decoder.frames.try_recv() {
            decoded += 1;
            delays.extend(frame.pipe_delay.map(|d| d.as_micros()));
        }
    }
    decoder.finish().await?;
    while let Ok(frame) = decoder.frames.try_recv() {
        decoded += 1;
        delays.extend(frame.pipe_delay.map(|d| d.as_micros()));
    }
    writeln!(out, "access_units={} decoded={decoded}", units.len())?;
    print_summary(out, "decode_pipe", &mut delays, &format!("fps={fps} file={}", file.display()))
}

/// Subscribe as a station, receive audio and report video, audio, RTT, and optional decoder data.
pub async fn run_test_client(
    id: Arc<Identity>,
    host_addr: SocketAddr,
    host_fingerprint: Fingerprint,
    incoming_dir: PathBuf,
    options: TestOptions,
    out: &mut impl Write,
) -> Result<ClientReport> {
    run_test_client_with_clipboard(id, host_addr, host_fingerprint, incoming_dir, options, false, out).await
}

pub async fn run_test_client_with_clipboard(
    id: Arc<Identity>,
    host_addr: SocketAddr,
    host_fingerprint: Fingerprint,
    incoming_dir: PathBuf,
    options: TestOptions,
    clipboard: bool,
    out: &mut impl Write,
) -> Result<ClientReport> {
    let decode = options.decode || options.probe.is_some();
    if !matches!(options.codec, Codec::Hevc | Codec::Synthetic) {
        return Err("test client supports only HEVC and synthetic video".into());
    }
    if (decode || options.dump.is_some()) && options.codec != Codec::Hevc {
        return Err("--dump, --decode and --latency-probe require --codec hevc".into());
    }
    if options.seconds == Some(0) || options.probe.is_some_and(|probe| probe.samples == 0) {
        return Err("duration and sample count must be positive".into());
    }
    let seconds = options
        .seconds
        .or_else(|| (!clipboard && options.probe.is_none() && options.watch_toggle.is_none()).then_some(5));
    let now = Instant::now();
    let deadline = seconds
        .map(|seconds| now.checked_add(Duration::from_secs(seconds)).ok_or("duration is too large"))
        .transpose()?;
    let decoder = decode.then(|| Decoder::start(options.probe.map(|p| p.rect))).transpose()?;
    let dump = match options.dump {
        Some(path) => Some(BufWriter::new(tokio::fs::File::create(path).await?)),
        None => None,
    };
    if clipboard && ec_core::transfer::cleanup_clipboard_batches(&incoming_dir).is_err() {
        tracing::warn!("clipboard batch cleanup failed");
    }
    let frame_log = match &options.frame_log {
        Some(path) => {
            let mut log = std::io::BufWriter::new(std::fs::File::create(path)?);
            writeln!(log, "{}", ec_quality::compare::FRAME_LOG_HEADER)?;
            Some(log)
        }
        None => None,
    };
    if options.loss.is_some() && options.codec != Codec::Hevc {
        return Err("--loss needs --codec hevc (it reads the quality pattern's marker)".into());
    }
    let relay = match options.loss {
        Some(_) => Some(loss::Relay::start(host_addr).await?),
        None => None,
    };
    let marker_watch = options.loss.map(|_| marker::MarkerWatch::start()).transpose()?;
    let display = options.display;
    let config = ClientConfig {
        role: if options.extender { Role::Extender } else { Role::Station },
        host_addr: relay.as_ref().map_or(host_addr, |relay| relay.addr),
        host_fingerprint,
        subscribe: vec![Subscribe {
            display_id: display,
            codec: options.codec,
            max_fps: options.max_fps,
            fec_percent: 20,
            mirror: false,
        }],
        activate: !options.extender,
        incoming_dir: incoming_dir.clone(),
        reconnect: false,
        device: None,
    };
    // The limits go with the first subscription, so the stream starts at the asked size.
    let limits = (options.max_size.is_some() || options.max_kbps.is_some()).then(|| {
        let (max_width, max_height) = options.max_size.unwrap_or_default();
        VideoLimits {
            display_id: display,
            max_width,
            max_height,
            max_kbps: options.max_kbps.unwrap_or_default(),
        }
    });
    let cursor_modes = options.client_cursor.then_some(CursorMode { display_id: display, client_side: true });
    let (client, mut events) = Client::start_with_wants(id, config, limits, cursor_modes);
    let clipboard =
        clipboard.then(|| TestClipboard::start(&client, incoming_dir, options.extender)).flatten();
    let mut session = Session {
        display,
        out,
        decoder,
        dump,
        probe: options.probe.map(Probe::new),
        report: ClientReport::default(),
        subscribed_at: None,
        last_frame_at: None,
        recent_rtts: Vec::new(),
        all_rtts: Vec::new(),
        pipe_delays: Vec::new(),
        mouse: options.mouse,
        extender: options.extender,
        cursor: options.client_cursor.then(CursorStats::default),
        watch: options.watch_toggle.map(WatchToggle::new),
        opus: matches!(options.codec, Codec::Hevc).then(|| ec_platform::opus::Decoder::new().ok()).flatten(),
        frame_log,
        first_frame_at: None,
        marker_watch,
        loss: options.loss.zip(relay).map(|(plan, relay)| LossRun {
            plan,
            relay,
            next: None,
            end: None,
            on: false,
            done: false,
        }),
    };
    let result = session.stream(&client, &mut events, now, deadline, clipboard).await;
    let elapsed = session.subscribed_at.map(|start| start.elapsed());
    client.stop().await;
    let finish = session.finish(result.is_ok(), elapsed).await;
    match (result, finish) {
        (Err(stream), Err(finish)) => Err(format!("{stream}; finalizing the test client: {finish}").into()),
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(session.report),
    }
}

struct TestClipboard {
    hub: ClipboardHub<()>,
    switches: mpsc::UnboundedReceiver<bool>,
}

impl TestClipboard {
    fn start(client: &Client, incoming_dir: PathBuf, extender: bool) -> Option<Self> {
        // An extender never activates the host: its clipboard is mirrored all the time.
        let active = (!extender).then_some(());
        let result =
            ec_clipboard::open().ok().and_then(|os| ClipboardHub::start(os, active, incoming_dir).ok());
        let Some(hub) = result else {
            tracing::warn!("could not open the clipboard; clipboard sync disabled");
            return None;
        };
        hub.set_peer((), client.clipboard_sender(), extender.then_some(None));
        let (tx, switches) = mpsc::unbounded_channel();
        // A blocking stdin read must not keep the Tokio runtime alive after the stream ends.
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(std::result::Result::ok) {
                let host = match line.trim() {
                    "host" => true,
                    "local" => false,
                    _ => continue,
                };
                if tx.send(host).is_err() {
                    break;
                }
            }
        });
        Some(Self { hub, switches })
    }
}

async fn recv_optional<T>(receiver: Option<&mut mpsc::UnboundedReceiver<T>>) -> T {
    if let Some(receiver) = receiver
        && let Some(item) = receiver.recv().await
    {
        return item;
    }
    std::future::pending().await
}

struct Session<'a, W> {
    display: u8,
    out: &'a mut W,
    decoder: Option<Decoder>,
    dump: Option<BufWriter<tokio::fs::File>>,
    probe: Option<Probe>,
    report: ClientReport,
    subscribed_at: Option<Instant>,
    last_frame_at: Option<std::time::Instant>,
    recent_rtts: Vec<u128>,
    all_rtts: Vec<u128>,
    pipe_delays: Vec<u128>,
    /// Decodes Opus audio to tell real sound from silence (`None` for synthetic audio).
    opus: Option<ec_platform::opus::Decoder>,
    mouse: Option<MouseAction>,
    extender: bool,
    /// Set when the cursor was asked for.
    cursor: Option<CursorStats>,
    watch: Option<WatchToggle>,
    frame_log: Option<std::io::BufWriter<std::fs::File>>,
    /// The frame log's and the loss plan's time zero.
    first_frame_at: Option<std::time::Instant>,
    /// Reads the pattern's marker until the loss is scheduled.
    marker_watch: Option<marker::MarkerWatch>,
    loss: Option<LossRun>,
}

/// A loss plan being carried out: `next` is when the loss switches on (or off, when `on`);
/// `end` is when it switches off, fixed when the start is.
struct LossRun {
    plan: LossPlan,
    relay: loss::Relay,
    next: Option<Instant>,
    end: Option<Instant>,
    on: bool,
    done: bool,
}

/// Unwatched for `unwatched_for()`, then watched until the first keyframe and `WATCHED_FOR`
/// more; repeated `cycles` times. Records Activate-to-keyframe and frames that still arrived
/// while unwatched (after a short drain).
struct WatchToggle {
    cycles: u32,
    watched: bool,
    next: Option<Instant>,
    changed_at: Instant,
    resumed_at: Option<Instant>,
    resume_times: Vec<Duration>,
    frames_unwatched: u64,
}

/// How long each unwatched phase lasts; `EC_UNWATCHED_MS` overrides it (resource sampling).
fn unwatched_for() -> Duration {
    std::env::var("EC_UNWATCHED_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(2), Duration::from_millis)
}
const WATCHED_FOR: Duration = Duration::from_secs(1);
const UNWATCH_DRAIN: Duration = Duration::from_millis(300);

impl WatchToggle {
    fn new(cycles: u32) -> Self {
        Self {
            cycles,
            watched: true,
            next: None,
            changed_at: Instant::now(),
            resumed_at: None,
            resume_times: Vec::new(),
            frames_unwatched: 0,
        }
    }

    fn report(&self, out: &mut impl Write) -> Result<()> {
        let mut times = self.resume_times.clone();
        times.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let at = |q: f64| {
            times.get(((times.len() as f64 * q) as usize).min(times.len().saturating_sub(1))).copied()
        };
        writeln!(
            out,
            "watch_toggle: {} resumes, Activate to first keyframe median {:.1} ms, p95 {:.1} ms, max {:.1} ms; frames while unwatched {}",
            times.len(),
            at(0.5).map_or(0.0, ms),
            at(0.95).map_or(0.0, ms),
            times.last().copied().map_or(0.0, ms),
            self.frames_unwatched,
        )?;
        Ok(())
    }
}

impl<W: Write> Session<'_, W> {
    async fn stream(
        &mut self,
        client: &Client,
        events: &mut mpsc::UnboundedReceiver<ClientEvent>,
        start: Instant,
        deadline: Option<Instant>,
        mut clipboard: Option<TestClipboard>,
    ) -> Result<()> {
        let second = Duration::from_secs(1);
        let mut report_tick = interval_at(start + second, second);
        let mut ping_tick = interval(Duration::from_millis(100));
        let mut probe_tick = interval(Duration::from_millis(20));
        report_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ping_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        probe_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut subscribed = false;
        let mut display_size: Option<(u16, u16)> = None;
        let mut mouse_at: Option<Instant> = None;
        let mut mouse = self.mouse.take();
        let mut seq = 0u32;
        let mut previous = ClientReport::default();
        let mut period = 0u64;
        let time_limit = async {
            if let Some(deadline) = deadline {
                sleep_until(deadline).await;
            } else {
                std::future::pending().await
            }
        };
        tokio::pin!(time_limit);
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);

        let (hub, mut switches) = match clipboard.as_mut() {
            Some(clip) => (Some(&clip.hub), Some(&mut clip.switches)),
            None => (None, None),
        };
        loop {
            tokio::select! {
                biased;
                signal = &mut interrupt => {
                    signal?;
                    return Ok(());
                }
                _ = report_tick.tick() => {
                    period += 1;
                    self.report.since(&previous).print(
                        self.out, &format!("t={period}s"), &mut self.recent_rtts, self.decoder.is_some(),
                    )?;
                    previous = self.report;
                    self.recent_rtts.clear();
                }
                _ = &mut time_limit => {
                    if !subscribed {
                        return Err("time limit reached before display 0 was subscribed".into());
                    }
                    return Ok(());
                }
                _ = ping_tick.tick(), if subscribed => {
                    seq = seq.wrapping_add(1);
                    client.ping(seq);
                }
                () = sleep_until(mouse_at.unwrap_or_else(Instant::now)), if mouse_at.is_some() && mouse.is_some() => {
                    let action = mouse.take().expect("pending mouse action");
                    let (width, height) = display_size.ok_or("the host announced no size for this display")?;
                    for input in action.inputs(width, height) {
                        client.send_input(self.display, input);
                    }
                    writeln!(self.out, "mouse: moved to {},{}{} on a {width}x{height} display", action.x, action.y,
                        if action.click { " and clicked" } else { "" })?;
                }
                () = sleep_until(self.watch.as_ref().and_then(|w| w.next).unwrap_or_else(Instant::now)),
                    if self.watch.as_ref().is_some_and(|w| w.next.is_some()) => {
                    let watch = self.watch.as_mut().expect("watch toggle");
                    watch.next = None;
                    watch.changed_at = Instant::now();
                    if watch.watched {
                        if watch.cycles == 0 {
                            watch.report(self.out)?;
                            return Ok(());
                        }
                        watch.watched = false;
                        client.activate(false);
                        watch.next = Some(Instant::now() + unwatched_for());
                    } else {
                        watch.watched = true;
                        watch.cycles -= 1;
                        watch.resumed_at = Some(Instant::now());
                        client.activate(true);
                    }
                }
                () = sleep_until(self.loss.as_ref().and_then(|l| l.next).unwrap_or_else(Instant::now)),
                    if self.loss.as_ref().is_some_and(|l| l.next.is_some()) => {
                    let t_us = self.since_first(std::time::Instant::now());
                    let run = self.loss.as_mut().expect("loss run");
                    let row = if run.on {
                        run.relay.set_percent(0.0);
                        run.on = false;
                        run.done = true;
                        run.next = None;
                        ec_quality::compare::Row::LossEnd { t_us }
                    } else {
                        run.relay.set_percent(run.plan.percent());
                        run.on = true;
                        run.next = run.end;
                        ec_quality::compare::Row::LossStart { t_us, percent: run.plan.percent().round() as u32 }
                    };
                    self.log_row(row)?;
                }
                read = recv_optional(self.marker_watch.as_mut().map(|w| &mut w.markers)), if self.marker_watch.is_some() => {
                    // The second scroll started when its first frame arrived (the host's clock
                    // as the client sees it): the loss takes its last second, ending as the
                    // still phase starts.
                    let (arrived, marker) = read;
                    match marker.map(|m| m.phase) {
                        Some(ec_quality::Phase::LossScroll) => {
                            self.marker_watch = None;
                            if let Some(run) = &mut self.loss && !run.done && run.next.is_none() {
                                let start = Instant::from_std(arrived)
                                    .checked_add(Duration::from_secs_f64(ec_quality::LOSS_AFTER_MARKER_S));
                                run.end = start.and_then(|s| s.checked_add(Duration::from_secs_f64(ec_quality::LOSS_SECONDS)));
                                run.next = start.filter(|_| run.end.is_some());
                            }
                        }
                        Some(phase) if phase > ec_quality::Phase::LossScroll => self.marker_watch = None,
                        _ => {}
                    }
                }
                _ = probe_tick.tick(), if self.probe.is_some() => {
                    self.probe.as_mut().expect("active probe").tick(client)?;
                }
                decoded = recv_decoded(self.decoder.as_mut()), if self.decoder.is_some() => {
                    let Some(frame) = decoded else {
                        return Err("ffmpeg stopped before the stream ended".into());
                    };
                    self.count_decoded(frame, true);
                    if self.probe.as_ref().is_some_and(Probe::complete) {
                        return Ok(());
                    }
                }
                host = recv_optional(switches.as_deref_mut()) => {
                    if let Some(hub) = hub && !self.extender {
                        client.activate(host);
                        hub.switch_to(host.then_some(()));
                    }
                }
                event = events.recv() => {
                    match (hub, &event) {
                        (Some(hub), Some(event)) => hub.event((), event),
                        // Without the clipboard, a received image has no consumer.
                        (None, Some(ClientEvent::FileReceived(file))) if file.kind == TransferKind::Image => {
                            let _ = std::fs::remove_file(&file.path);
                        }
                        _ => {}
                    }
                    match event {
                        Some(ClientEvent::Connected { host_name, .. }) => {
                            writeln!(self.out, "Connected to {host_name:?}")?;
                        }
                        Some(ClientEvent::Capabilities(caps)) => {
                            display_size = caps.displays.iter().find(|d| d.id == self.display).map(|d| (d.width, d.height));
                        }
                        Some(ClientEvent::Subscribed(SubscribeResult::Ok { display_id })) if display_id == self.display => {
                            subscribed = true;
                            self.subscribed_at.get_or_insert_with(Instant::now);
                            if let Some(watch) = &mut self.watch && watch.next.is_none() && watch.resumed_at.is_none() && watch.watched {
                                watch.next = Some(Instant::now() + WATCHED_FOR);
                            }
                            mouse_at.get_or_insert(Instant::now() + Duration::from_millis(500));
                        }
                        Some(ClientEvent::Subscribed(SubscribeResult::Refused { display_id, reason })) => {
                            return Err(format!("display {display_id} subscription refused: {reason}").into());
                        }
                        Some(ClientEvent::Disconnected { reason }) => {
                            return Err(format!("disconnected: {reason}").into());
                        }
                        Some(ClientEvent::Frame { display_id, index, keyframe, data, received_at, used_fec, .. }) if display_id == self.display => {
                            let started = self.subscribed_at.get_or_insert(received_at.into());
                            *started = (*started).min(received_at.into());
                            if self.last_frame_at.replace(received_at).is_some_and(|last| received_at - last > Duration::from_millis(100)) {
                                self.report.frame_gaps_over_100ms += 1;
                            }
                            self.report.frames += 1;
                            self.report.keyframes += u64::from(keyframe);
                            self.first_frame_at.get_or_insert(received_at);
                            if let Some(watch) = &mut self.marker_watch {
                                watch.submit(data.clone(), received_at)?;
                            }
                            let t_us = self.since_first(received_at);
                            self.log_row(ec_quality::compare::Row::Frame { t_us, index, bytes: data.len(), keyframe, used_fec })?;
                            if let Some(watch) = &mut self.watch {
                                if !watch.watched && watch.changed_at.elapsed() > UNWATCH_DRAIN {
                                    watch.frames_unwatched += 1;
                                }
                                if keyframe && let Some(at) = watch.resumed_at.take() {
                                    watch.resume_times.push(at.elapsed());
                                    watch.next = Some(Instant::now() + WATCHED_FOR);
                                }
                            }
                            self.report.bytes += data.len() as u64;
                            if let Some(dump) = &mut self.dump {
                                dump.write_all(&data).await?;
                            }
                            if let Some(decoder) = &self.decoder {
                                decoder.submit(data)?;
                            }
                        }
                        Some(ClientEvent::FramesLost { display_id, first, last }) if display_id == self.display => {
                            let count = u64::from(last.wrapping_sub(first)) + 1;
                            self.report.frames_lost += count;
                            let t_us = self.since_first(std::time::Instant::now());
                            self.log_row(ec_quality::compare::Row::Lost { t_us, count })?;
                        }
                        Some(ClientEvent::Audio { data, .. }) => {
                            self.report.audio_packets += 1;
                            let audible = self.opus.as_mut().and_then(|d| d.decode(Some(&data)).ok()).is_some_and(|pcm| {
                                pcm.iter().fold(0f32, |m, x| m.max(x.abs())) > 1e-4
                            });
                            self.report.audio_audible += u64::from(audible);
                        }
                        Some(ClientEvent::Pong { rtt_us, .. }) => {
                            self.recent_rtts.push(u128::from(rtt_us));
                            self.all_rtts.push(u128::from(rtt_us));
                        }
                        Some(ClientEvent::CursorShape { .. }) => {
                            if let Some(cursor) = &mut self.cursor {
                                cursor.shapes += 1;
                            }
                        }
                        Some(ClientEvent::CursorState { display_id, .. }) if display_id == self.display => {
                            if let Some(cursor) = &mut self.cursor {
                                cursor.states.push(std::time::Instant::now());
                            }
                        }
                        Some(ClientEvent::HostError(error)) => {
                            tracing::warn!(?error.code, detail = %error.detail, "host error");
                        }
                        Some(_) => {}
                        None => return Err("client stopped before the test completed".into()),
                    }
                }
            }
        }
    }

    /// Microseconds from the first received frame to `at` (0 before it).
    fn since_first(&self, at: std::time::Instant) -> u64 {
        self.first_frame_at.map_or(0, |first| at.saturating_duration_since(first).as_micros() as u64)
    }

    fn log_row(&mut self, row: ec_quality::compare::Row) -> Result<()> {
        if let Some(log) = &mut self.frame_log {
            writeln!(log, "{}", row.csv())?;
        }
        Ok(())
    }

    fn count_decoded(&mut self, frame: DecodedFrame, observe_probe: bool) {
        self.report.decoded_frames += 1;
        self.report.resolution = Some(frame.size);
        if let Some(delay) = frame.pipe_delay {
            self.pipe_delays.push(delay.as_micros());
        }
        if observe_probe && let (Some(probe), Some(luma)) = (&mut self.probe, frame.luma) {
            probe.observe(luma, frame.at);
        }
    }

    async fn finish(&mut self, completed_stream: bool, elapsed: Option<Duration>) -> Result<()> {
        if let Some(dump) = &mut self.dump {
            dump.flush().await?;
        }
        if let Some(log) = &mut self.frame_log {
            log.flush()?;
        }
        if let Some(run) = &self.loss {
            writeln!(
                self.out,
                "loss_relay planned={}% for the last {:.1}s of the second scroll ({:.1}s after its first frame): dropped={} passed={}",
                run.plan.percent(),
                ec_quality::LOSS_SECONDS,
                ec_quality::LOSS_AFTER_MARKER_S,
                run.relay.dropped.load(std::sync::atomic::Ordering::Relaxed),
                run.relay.passed.load(std::sync::atomic::Ordering::Relaxed)
            )?;
            if !run.done {
                writeln!(
                    self.out,
                    "loss_relay: the loss did not run (no marker of the second scroll was read)"
                )?;
            }
        }
        let decoding = self.decoder.is_some();
        let decode_result = if let Some(mut decoder) = self.decoder.take() {
            let result = decoder.finish().await;
            while let Ok(frame) = decoder.frames.try_recv() {
                self.count_decoded(frame, false);
            }
            if result.is_ok() && self.report.frames == self.report.decoded_frames {
                print_summary(
                    self.out,
                    "decode_pipe",
                    &mut self.pipe_delays,
                    "method=ordered low-delay HEVC access-unit write to decoded gray frame read",
                )?;
            } else {
                writeln!(
                    self.out,
                    "decode_pipe unavailable (ffmpeg decoded {} of {} access units)",
                    self.report.decoded_frames, self.report.frames
                )?;
            }
            result
        } else {
            Ok(())
        };
        self.report.print(self.out, "Total", &mut self.all_rtts, decoding)?;
        let received_fps =
            elapsed.filter(|e| !e.is_zero()).map_or(0.0, |e| self.report.frames as f64 / e.as_secs_f64());
        writeln!(self.out, "received_fps={received_fps:.2}")?;
        if let Some(cursor) = &self.cursor {
            cursor.print(self.out)?;
        }
        if let Some(probe) = &mut self.probe {
            let ping =
                summary(&mut self.all_rtts).map_or_else(|| "n/a".into(), |s| format!("{}us", s.median));
            print_summary(
                self.out,
                "input_to_luma",
                &mut probe.samples,
                &format!(
                    "ping_rtt_median={ping} method=client monotonic time from key down submission to first decoded black/white patch toggle"
                ),
            )?;
            if completed_stream && !probe.complete() {
                return Err("test ended before the requested latency samples were collected".into());
            }
        }
        decode_result
    }
}

async fn recv_decoded(decoder: Option<&mut Decoder>) -> Option<DecodedFrame> {
    decoder.expect("active decoder").frames.recv().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_units_split_at_parameter_sets_and_first_slices() {
        let nal = |kind: u8, first_slice: bool| {
            vec![0, 0, 0, 1, kind << 1, 1, if first_slice { 0x80 } else { 0 }, 9]
        };
        let stream = [
            nal(32, false),
            nal(33, false),
            nal(34, false),
            nal(19, true), // IDR
            nal(1, true),
            nal(1, true),
            nal(1, false), // second slice of the same picture
        ]
        .concat();
        let units = split_access_units(&stream);
        let sizes: Vec<_> = units.iter().map(|u| u.len() / 8).collect();
        assert_eq!(sizes, [4, 1, 2]);
    }

    #[test]
    fn latency_stats_handle_empty_single_odd_and_even_samples() {
        assert_eq!(summary(&mut []), None);
        assert_eq!(summary(&mut [3]), Some(Summary { median: 3, p95: 3, min: 3, max: 3 }));
        assert_eq!(summary(&mut [9, 1, 3]), Some(Summary { median: 3, p95: 9, min: 1, max: 9 }));
        let mut samples: Vec<_> = (1..=20).rev().map(|n| n * 10).collect();
        assert_eq!(summary(&mut samples), Some(Summary { median: 105, p95: 190, min: 10, max: 200 }));
    }
}

#[cfg(test)]
mod cursor_tests {
    use std::time::{Duration, Instant};

    use super::CursorStats;

    #[test]
    fn cursor_rate_and_intervals_cover_first_to_last_state() {
        let start = Instant::now();
        let stats = CursorStats {
            shapes: 1,
            states: [0, 10, 20, 40].iter().map(|ms| start + Duration::from_millis(*ms)).collect(),
        };
        let (rate, intervals) = stats.rate_and_intervals();
        assert_eq!(intervals, [10_000, 10_000, 20_000]);
        assert!((rate - 75.0).abs() < 1e-9, "3 intervals in 40 ms is 75/s, got {rate}");
        let mut out = Vec::new();
        stats.print(&mut out).unwrap();
        let line = String::from_utf8(out).unwrap();
        assert!(line.contains("shapes=1 states=4 state_rate=75.0/s"), "{line}");
        assert!(line.contains("median=10000us p95=20000us"), "{line}");
    }

    #[test]
    fn no_states_print_without_dividing_by_zero() {
        let mut out = Vec::new();
        CursorStats::default().print(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "cursor shapes=0 states=0 state_rate=0.0/s state_interval n/a\n"
        );
    }
}

#[cfg(test)]
mod mouse_tests {
    use ec_core::proto::input::{Input, MouseButton};

    use super::MouseAction;

    #[test]
    fn a_click_is_a_move_then_press_then_release_scaled_to_the_display() {
        let inputs = MouseAction { x: 350, y: 350, click: true }.inputs(2560, 1440);
        assert_eq!(
            inputs,
            [
                Input::MousePosition { x: 350, y: 350, ref_width: 2560, ref_height: 1440 },
                Input::MouseButton { button: MouseButton::Left, pressed: true },
                Input::MouseButton { button: MouseButton::Left, pressed: false },
            ]
        );
        assert_eq!(MouseAction { x: 1, y: 2, click: false }.inputs(10, 10).len(), 1);
    }
}
