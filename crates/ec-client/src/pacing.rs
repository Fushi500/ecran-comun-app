//! Pacing numbers of the Linux station: how frames move from the network to the screen.
//!
//! The 10 s summary shows how often the main loop woke for video, how many frames it
//! decoded per wake, how many decoded frames a newer one replaced before they were shown,
//! the time between presents, the time from a frame's arrival to its present, and how busy
//! the main thread was. With `EC_FRAME_LOG=1` every decoded frame also gets a row in a log
//! file. Everything here takes its times as arguments, so it runs without a GPU.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// The log stops after this many rows, like the Windows station's.
pub const ROW_LIMIT: usize = 200_000;

const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// A decoded frame waiting to be presented.
#[derive(Clone, Copy, Debug)]
pub struct Decoded {
    pub index: u32,
    /// The last packet of the frame reached the station.
    pub arrival: Instant,
    /// The picture left the decoder.
    pub decode_done: Instant,
    /// A texture was ready to draw (EGL import, or copy and upload).
    pub import_done: Instant,
}

/// The pacing counters of one summary window.
#[derive(Default)]
pub struct Pacing {
    /// The newest decoded frame that is not on the screen yet.
    pending: Option<Decoded>,
    last_present: Option<Instant>,
    /// Video packets and decoded frames of the loop iteration that is running.
    wake_packets: u32,
    wake_frames: u32,
    /// Loop iterations that handled at least one video packet.
    pub wakes: u32,
    /// Most frames decoded in one such iteration.
    pub max_per_wake: u32,
    /// Frames decoded and then superseded by a newer one before they were presented.
    pub replaced: u32,
    /// Time between consecutive presents.
    pub frame_to_frame: Vec<Duration>,
    /// From the arrival of a frame's last packet to the end of its present.
    pub arrival_to_present: Vec<Duration>,
    /// Time the main thread spent waiting for events.
    waited: Duration,
}

impl Pacing {
    /// The next window: the counters start again, the frame that is waiting for its present
    /// and the time of the last present carry over.
    pub fn next_window(&mut self) -> Self {
        Self { pending: self.pending.take(), last_present: self.last_present, ..Self::default() }
    }

    /// A video packet reached the main loop.
    pub fn packet(&mut self) {
        self.wake_packets += 1;
    }

    /// The main loop finished one iteration.
    pub fn end_wake(&mut self) {
        if self.wake_packets > 0 {
            self.wakes += 1;
            self.max_per_wake = self.max_per_wake.max(self.wake_frames);
        }
        self.wake_packets = 0;
        self.wake_frames = 0;
    }

    /// The main thread waited `time` for events.
    pub fn waited(&mut self, time: Duration) {
        self.waited += time;
    }

    /// Starts counting the wait again.
    pub fn reset_wait(&mut self) {
        self.waited = Duration::ZERO;
    }

    /// Share of `elapsed` the main thread was not waiting, in percent.
    pub fn busy_percent(&self, elapsed: Duration) -> u32 {
        busy_percent(self.waited, elapsed)
    }

    /// A frame was decoded. Returns the frame it replaced, if one was still unpresented.
    pub fn decoded(&mut self, frame: Decoded) -> Option<Decoded> {
        self.wake_frames += 1;
        let old = self.pending.replace(frame);
        self.replaced += u32::from(old.is_some());
        old
    }

    /// The window was presented from `_start` to `end`. Returns the frame it showed.
    ///
    /// Frame-to-frame runs from one present's end to the next one's: when the compositor
    /// holds the present until its next refresh, the ends are what keep its rhythm.
    pub fn presented(&mut self, _start: Instant, end: Instant) -> Option<Decoded> {
        if let Some(last) = self.last_present.replace(end) {
            self.frame_to_frame.push(end.saturating_duration_since(last));
        }
        let shown = self.pending.take()?;
        self.arrival_to_present.push(end.saturating_duration_since(shown.arrival));
        Some(shown)
    }
}

/// Share of `elapsed` that was not spent `waited`, in percent (0 for an empty window).
pub fn busy_percent(waited: Duration, elapsed: Duration) -> u32 {
    if elapsed.is_zero() {
        return 0;
    }
    let idle = (waited.as_secs_f64() / elapsed.as_secs_f64()).clamp(0.0, 1.0);
    ((1.0 - idle) * 100.0).round() as u32
}

/// One row of the frame log: times in microseconds since `session`, empty when the frame
/// was replaced before it reached the screen.
fn format_row(session: Instant, frame: &Decoded, shown: Option<(Instant, Instant)>) -> String {
    let us = |at: Instant| at.saturating_duration_since(session).as_micros();
    let (start, end, state) = match shown {
        Some((start, end)) => (us(start).to_string(), us(end).to_string(), "shown"),
        None => (String::new(), String::new(), "replaced"),
    };
    format!(
        "{},{},{},{},{start},{end},{state}",
        frame.index,
        us(frame.arrival),
        us(frame.decode_done),
        us(frame.import_done)
    )
}

const HEADER: &str = "frame,arrival_us,decode_done_us,import_done_us,present_start_us,present_end_us,state";

/// The per-frame log of `EC_FRAME_LOG=1`.
pub struct FrameLog<W: Write> {
    out: W,
    /// False once the row limit is reached or a write failed.
    open: bool,
    session: Instant,
    rows: usize,
    limit: usize,
    last_flush: Instant,
}

pub type FileLog = FrameLog<BufWriter<File>>;

impl FileLog {
    /// Creates `frames-<stamp>.log` in `dir` (the stamp is a UTC time without colons).
    pub fn create(dir: &Path, stamp: &str, session: Instant) -> io::Result<Self> {
        let path = dir.join(format!("frames-{}.log", stamp.replace(':', "-")));
        eprintln!("Station: logging every frame to {}", path.display());
        Self::new(BufWriter::new(File::create(path)?), session, ROW_LIMIT)
    }
}

impl<W: Write> FrameLog<W> {
    fn new(mut out: W, session: Instant, limit: usize) -> io::Result<Self> {
        writeln!(out, "{HEADER}")?;
        out.flush()?;
        Ok(Self { out, open: true, session, rows: 0, limit, last_flush: Instant::now() })
    }

    /// Writes the row of a frame: `shown` holds the present's start and end, or is `None`
    /// for a frame that a newer one replaced.
    pub fn row(&mut self, frame: &Decoded, shown: Option<(Instant, Instant)>) {
        if !self.open {
            return;
        }
        if let Err(e) = writeln!(self.out, "{}", format_row(self.session, frame, shown)) {
            eprintln!("Station: could not write the frame log: {e}; logging stopped");
            self.open = false;
            return;
        }
        self.rows += 1;
        if self.rows == self.limit {
            let _ = self.out.flush();
            self.open = false;
            eprintln!("Station: the frame log reached {} rows; logging stopped", self.limit);
        }
    }

    /// Flushes about once a second, so a crash loses little.
    pub fn tick(&mut self) {
        if !self.open || self.last_flush.elapsed() < FLUSH_INTERVAL {
            return;
        }
        self.last_flush = Instant::now();
        if let Err(e) = self.out.flush() {
            eprintln!("Station: could not write the frame log: {e}; logging stopped");
            self.open = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn frame(t0: Instant, index: u32, arrival: u64) -> Decoded {
        Decoded {
            index,
            arrival: t0 + ms(arrival),
            decode_done: t0 + ms(arrival + 2),
            import_done: t0 + ms(arrival + 3),
        }
    }

    #[test]
    fn a_frame_decoded_over_an_unshown_one_replaces_it() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        assert!(pacing.decoded(frame(t0, 1, 0)).is_none());
        // Two more arrive before the loop presents: the first and the second are lost.
        assert_eq!(pacing.decoded(frame(t0, 2, 5)).map(|f| f.index), Some(1));
        assert_eq!(pacing.decoded(frame(t0, 3, 10)).map(|f| f.index), Some(2));
        assert_eq!(pacing.replaced, 2);
        let shown = pacing.presented(t0 + ms(12), t0 + ms(14)).expect("the newest is shown");
        assert_eq!(shown.index, 3);
        // Presented frames are not replaced afterwards.
        assert!(pacing.decoded(frame(t0, 4, 20)).is_none());
        assert_eq!(pacing.replaced, 2);
    }

    #[test]
    fn presenting_without_a_new_frame_shows_nothing_and_still_times_the_gap() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        pacing.decoded(frame(t0, 1, 0));
        assert!(pacing.presented(t0 + ms(4), t0 + ms(5)).is_some());
        assert!(pacing.presented(t0 + ms(20), t0 + ms(21)).is_none());
        assert_eq!(pacing.frame_to_frame, [ms(16)]);
        assert_eq!(pacing.arrival_to_present, [ms(5)]);
    }

    #[test]
    fn arrival_to_present_runs_from_the_last_packet_to_the_end_of_the_present() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        for (i, (arrival, start, end)) in [(0, 3, 4), (16, 20, 23)].into_iter().enumerate() {
            pacing.decoded(frame(t0, i as u32, arrival));
            pacing.presented(t0 + ms(start), t0 + ms(end));
        }
        assert_eq!(pacing.arrival_to_present, [ms(4), ms(7)]);
        assert_eq!(pacing.frame_to_frame, [ms(19)]);
    }

    #[test]
    fn frame_to_frame_follows_the_ends_of_presents_the_compositor_holds() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        // A present entered late returns at the refresh; one entered early waits for the next.
        for (i, (start, end)) in [(15, 17), (19, 33), (48, 50)].into_iter().enumerate() {
            pacing.decoded(frame(t0, i as u32, start));
            pacing.presented(t0 + ms(start), t0 + ms(end));
        }
        assert_eq!(pacing.frame_to_frame, [ms(16), ms(17)]);
    }

    #[test]
    fn a_wake_counts_only_with_video_and_remembers_the_most_frames() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        // Idle iterations (no video packet) are not wakes.
        pacing.end_wake();
        // One wake with a burst of three packets, three frames.
        for i in 0..3 {
            pacing.packet();
            pacing.decoded(frame(t0, i, 0));
        }
        pacing.end_wake();
        // One wake with a packet that decoded nothing (waiting for a keyframe).
        pacing.packet();
        pacing.end_wake();
        // One wake with one frame.
        pacing.packet();
        pacing.decoded(frame(t0, 9, 0));
        pacing.end_wake();
        assert_eq!((pacing.wakes, pacing.max_per_wake), (3, 3));
    }

    #[test]
    fn the_next_window_keeps_the_waiting_frame_and_the_last_present() {
        let t0 = Instant::now();
        let mut pacing = Pacing::default();
        pacing.decoded(frame(t0, 1, 0));
        pacing.presented(t0 + ms(4), t0 + ms(5));
        pacing.decoded(frame(t0, 2, 10));
        pacing.packet();
        pacing.end_wake();
        let mut next = pacing.next_window();
        assert_eq!((next.wakes, next.replaced, next.frame_to_frame.len()), (0, 0, 0));
        assert!(next.presented(t0 + ms(20), t0 + ms(21)).is_some_and(|f| f.index == 2));
        assert_eq!(next.frame_to_frame, [ms(16)]);
    }

    #[test]
    fn busy_share_is_the_time_not_spent_waiting() {
        assert_eq!(busy_percent(ms(7_500), ms(10_000)), 25);
        assert_eq!(busy_percent(ms(0), ms(10_000)), 100);
        // A wait that began before the window cannot make the share negative or over 100.
        assert_eq!(busy_percent(ms(10_500), ms(10_000)), 0);
        assert_eq!(busy_percent(ms(5), Duration::ZERO), 0);
        let mut pacing = Pacing::default();
        pacing.waited(ms(2_000));
        pacing.waited(ms(5_500));
        assert_eq!(pacing.busy_percent(ms(10_000)), 25);
    }

    #[test]
    fn rows_show_microseconds_since_the_session_and_blank_the_present_of_a_replaced_frame() {
        let t0 = Instant::now();
        let session = t0;
        let f = frame(t0, 7, 100);
        assert_eq!(
            format_row(session, &f, Some((t0 + ms(110), t0 + ms(112)))),
            "7,100000,102000,103000,110000,112000,shown"
        );
        assert_eq!(format_row(session, &f, None), "7,100000,102000,103000,,,replaced");
    }

    #[test]
    fn the_log_is_the_header_then_one_row_per_frame_and_stops_at_its_limit() {
        let t0 = Instant::now();
        let mut log = FrameLog::new(Vec::new(), t0, 3).expect("header");
        log.row(&frame(t0, 0, 1), None);
        log.row(&frame(t0, 1, 2), Some((t0 + ms(5), t0 + ms(6))));
        log.row(&frame(t0, 2, 3), None);
        // Past the limit nothing more is written.
        log.row(&frame(t0, 3, 4), None);
        log.row(&frame(t0, 4, 5), None);
        assert_eq!(
            String::from_utf8(log.out).expect("utf8"),
            format!(
                "{HEADER}\n0,1000,3000,4000,,,replaced\n1,2000,4000,5000,5000,6000,shown\n2,3000,5000,6000,,,replaced\n"
            )
        );
    }
}
