//! Submission of captured buffers to an encoder, with the idle-screen repeat.
//!
//! ScreenCaptureKit sends nothing while the screen does not change, so a requested keyframe
//! (new subscription, a station switching in, a lost keyframe) would wait for the next
//! change. When one is wanted and nothing was submitted for one frame interval, the kept
//! buffer is encoded again as that keyframe, then [`IDLE_TAIL_FRAMES`] more times as delta
//! frames, one per interval. A client that lost the keyframe sees a later frame and asks
//! again.
//!
//! A capture that arrives while the encoder is busy is kept but not encoded. If the screen
//! then goes idle it is the last picture, so the idle path encodes it once the encoder has
//! room; otherwise the station would keep showing the picture before it.
//!
//! Choosing the buffer, consuming the keyframe request and submitting to the encoder happen
//! under one mutex, so the encoder never receives an older buffer after a newer one and a
//! keyframe request is consumed exactly once.

// The platform hosts share this submitter.
#![cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Idle-screen repeats after a forced keyframe. The client only notices a keyframe that was
/// lost beyond repair when a later frame arrives; these tiny identical frames are that later
/// frame (about half a second at 60 fps), and it then asks for another keyframe.
pub(crate) const IDLE_TAIL_FRAMES: u32 = 30;

/// Half a second of idle repeats at `fps`, with at least [`IDLE_TAIL_FRAMES`] frames.
pub(crate) fn idle_tail_for_fps(fps: u16) -> u32 {
    (u32::from(fps) / 2).max(IDLE_TAIL_FRAMES)
}

/// What the submitter needs from an encoder.
pub(crate) trait Encode: Send + Sync {
    type Buffer: Send + Sync;
    /// The next encoded buffer becomes a keyframe.
    fn request_keyframe(&self);
    /// Hands the buffer to the encoder; the encoder holds its own reference.
    fn encode_buffer(&self, buffer: &Self::Buffer) -> Result<(), String>;
}

struct State<B> {
    /// The last captured buffer, encoded again when a keyframe is wanted on an idle screen.
    last: Option<B>,
    last_submit: Instant,
    /// Repeats still to send after the last forced keyframe.
    tail: u32,
    /// `last` is a capture that was kept but never encoded (the encoder was busy).
    pending: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Capture,
    Repeat,
}

pub(crate) struct Submitter<E: Encode> {
    encoder: Arc<E>,
    /// Frames submitted and not yet delivered; the encoder's callback decrements it.
    in_flight: Arc<AtomicUsize>,
    max_in_flight: usize,
    /// Set by the host (and by dropped frames); consumed by the next submitted frame.
    keyframe_request: Arc<AtomicBool>,
    idle_tail: u32,
    state: Mutex<State<E::Buffer>>,
}

impl<E: Encode> Submitter<E> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(
        encoder: Arc<E>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: usize,
        keyframe_request: Arc<AtomicBool>,
    ) -> Self {
        Self::with_idle_tail(encoder, in_flight, max_in_flight, keyframe_request, IDLE_TAIL_FRAMES)
    }

    pub(crate) fn with_idle_tail(
        encoder: Arc<E>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: usize,
        keyframe_request: Arc<AtomicBool>,
        idle_tail: u32,
    ) -> Self {
        Self {
            encoder,
            in_flight,
            max_in_flight,
            keyframe_request,
            idle_tail,
            state: Mutex::new(State { last: None, last_submit: Instant::now(), tail: 0, pending: false }),
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    /// A captured buffer: kept as the picture to repeat, then encoded unless the encoder is
    /// busy. Returns whether it was submitted.
    pub(crate) fn on_frame(&self, buffer: E::Buffer) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State { last, last_submit, tail, pending } = &mut *guard;
        let buffer = last.insert(buffer);
        let submitted = self.encode_locked(buffer, last_submit, tail, Source::Capture);
        *pending = !submitted;
        submitted
    }

    /// A captured buffer while nobody watches: kept as the picture to send on resume (the
    /// screen may not change again), not encoded.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // only the macOS backend pauses this way
    pub(crate) fn keep(&self, buffer: E::Buffer) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last = Some(buffer);
        // Sent on resume as the requested keyframe, not as a pending capture.
        state.pending = false;
    }

    /// A buffer from a source that never idles (the synthetic pattern): encoded, not kept.
    pub(crate) fn submit(&self, buffer: &E::Buffer) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State { last_submit, tail, .. } = &mut *guard;
        // `last` is not this buffer, so a pending `last` stays pending: it is still the only
        // picture of that capture.
        self.encode_locked(buffer, last_submit, tail, Source::Capture)
    }

    /// Encodes the kept buffer when a keyframe is wanted, a repeat run is still going, or it
    /// is a capture the busy encoder never took, and nothing was submitted for `idle`.
    /// Returns whether it submitted.
    pub(crate) fn repeat_idle(&self, idle: Duration) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State { last, last_submit, tail, pending } = &mut *guard;
        if !self.keyframe_request.load(Ordering::SeqCst) && *tail == 0 && !*pending {
            return false;
        }
        if last_submit.elapsed() < idle {
            return false;
        }
        let Some(buffer) = last.as_ref() else { return false };
        // A pending capture is sent as the capture it is (it does not count down a repeat run).
        let source = if *pending { Source::Capture } else { Source::Repeat };
        let submitted = self.encode_locked(buffer, last_submit, tail, source);
        if submitted {
            *pending = false;
        }
        submitted
    }

    /// Runs with the state lock held (the caller passes its fields).
    fn encode_locked(
        &self,
        buffer: &E::Buffer,
        last_submit: &mut Instant,
        tail: &mut u32,
        source: Source,
    ) -> bool {
        if self.in_flight() >= self.max_in_flight {
            return false;
        }
        let forced = self.keyframe_request.swap(false, Ordering::SeqCst);
        if forced {
            self.encoder.request_keyframe();
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        match self.encoder.encode_buffer(buffer) {
            Ok(()) => {
                *last_submit = Instant::now();
                *tail = match (forced, source) {
                    // Every forced keyframe is followed by a run of repeats, wherever it came from.
                    (true, _) => self.idle_tail,
                    (false, Source::Repeat) => tail.saturating_sub(1),
                    // An ordinary capture is not the keyframe's follow-up (it may be dropped, or
                    // be the only change on an otherwise idle screen): the run goes on.
                    (false, Source::Capture) => *tail,
                };
                true
            }
            Err(error) => {
                let _ = self.in_flight.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
                self.keyframe_request.store(true, Ordering::SeqCst);
                tracing::warn!("encode failed: {error}");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    enum Call {
        Keyframe,
        Encode(u32),
    }

    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<Call>>,
        fail: AtomicBool,
        /// The next encode announces itself on `entered`, then waits for `release`.
        gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    impl Encode for Fake {
        type Buffer = u32;

        fn request_keyframe(&self) {
            self.calls.lock().unwrap().push(Call::Keyframe);
        }

        fn encode_buffer(&self, buffer: &u32) -> Result<(), String> {
            self.calls.lock().unwrap().push(Call::Encode(*buffer));
            if let Some((entered, release)) = self.gate.lock().unwrap().take() {
                entered.send(()).unwrap();
                release.recv().unwrap();
            }
            if self.fail.load(Ordering::SeqCst) { Err("boom".into()) } else { Ok(()) }
        }
    }

    struct Rig {
        fake: Arc<Fake>,
        request: Arc<AtomicBool>,
        in_flight: Arc<AtomicUsize>,
        submitter: Arc<Submitter<Fake>>,
    }

    fn rig() -> Rig {
        let fake = Arc::new(Fake::default());
        let request = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let submitter = Arc::new(Submitter::new(fake.clone(), in_flight.clone(), 1000, request.clone()));
        Rig { fake, request, in_flight, submitter }
    }

    impl Rig {
        fn calls(&self) -> Vec<Call> {
            self.fake.calls.lock().unwrap().clone()
        }

        /// Repeats until the submitter stops, returning how many frames it sent.
        fn repeat_all(&self) -> usize {
            (0..1000).take_while(|_| self.submitter.repeat_idle(Duration::ZERO)).count()
        }
    }

    #[test]
    fn an_older_buffer_is_never_submitted_after_a_newer_one() {
        let rig = rig();
        rig.submitter.on_frame(1);
        rig.request.store(true, Ordering::SeqCst);
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *rig.fake.gate.lock().unwrap() = Some((entered_tx, release_rx));
        let repeat = {
            let s = rig.submitter.clone();
            std::thread::spawn(move || s.repeat_idle(Duration::ZERO))
        };
        // The repeat of buffer 1 is inside the encoder; a new capture arrives meanwhile.
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let capture = {
            let s = rig.submitter.clone();
            std::thread::spawn(move || s.on_frame(2))
        };
        std::thread::sleep(Duration::from_millis(150));
        let before: Vec<Call> = rig.calls();
        release_tx.send(()).unwrap();
        assert!(repeat.join().unwrap());
        capture.join().unwrap();
        assert!(!before.contains(&Call::Encode(2)), "buffer 2 was submitted while buffer 1 was: {before:?}");
        let order: Vec<u32> = rig
            .calls()
            .into_iter()
            .filter_map(|c| if let Call::Encode(b) = c { Some(b) } else { None })
            .collect();
        assert_eq!(order, [1, 1, 2]);
    }

    #[test]
    fn a_keyframe_forced_by_a_capture_arms_the_repeat_run() {
        let rig = rig();
        rig.request.store(true, Ordering::SeqCst);
        assert!(rig.submitter.on_frame(7));
        assert_eq!(rig.calls(), [Call::Keyframe, Call::Encode(7)]);
        assert_eq!(rig.repeat_all(), IDLE_TAIL_FRAMES as usize);
        let calls = rig.calls();
        assert_eq!(calls.iter().filter(|c| **c == Call::Keyframe).count(), 1, "repeats are delta frames");
        assert_eq!(calls.len(), 2 + IDLE_TAIL_FRAMES as usize);
    }

    #[test]
    fn a_repeated_keyframe_arms_the_run_and_a_new_request_inside_it_starts_it_over() {
        let rig = rig();
        rig.submitter.on_frame(1);
        assert!(!rig.submitter.repeat_idle(Duration::ZERO), "nothing is wanted on a quiet stream");
        rig.request.store(true, Ordering::SeqCst);
        assert!(rig.submitter.repeat_idle(Duration::ZERO));
        for _ in 0..10 {
            assert!(rig.submitter.repeat_idle(Duration::ZERO));
        }
        // A lost keyframe is asked for again in the middle of the run.
        rig.request.store(true, Ordering::SeqCst);
        assert!(rig.submitter.repeat_idle(Duration::ZERO));
        assert_eq!(rig.repeat_all(), IDLE_TAIL_FRAMES as usize, "the run started over, it did not shrink");
        let keyframes = rig.calls().iter().filter(|c| **c == Call::Keyframe).count();
        assert_eq!(keyframes, 2);
    }

    #[test]
    fn an_ordinary_capture_does_not_cut_the_repeat_run_a_keyframe_armed() {
        let rig = rig();
        rig.request.store(true, Ordering::SeqCst);
        assert!(rig.submitter.on_frame(1));
        // The screen changes a little right after the keyframe: that capture is not the keyframe.
        assert!(rig.submitter.on_frame(2));
        assert_eq!(rig.repeat_all(), IDLE_TAIL_FRAMES as usize);
        assert_eq!(rig.calls().iter().filter(|c| **c == Call::Keyframe).count(), 1);
    }

    #[test]
    fn repeats_count_down_and_an_ordinary_capture_does_not_reset_the_count() {
        let rig = rig();
        rig.request.store(true, Ordering::SeqCst);
        rig.submitter.on_frame(1);
        for _ in 0..10 {
            assert!(rig.submitter.repeat_idle(Duration::ZERO));
        }
        rig.submitter.on_frame(2);
        assert_eq!(rig.repeat_all(), IDLE_TAIL_FRAMES as usize - 10);
    }

    #[test]
    fn nothing_repeats_before_one_idle_interval_has_passed() {
        let rig = rig();
        rig.submitter.on_frame(1);
        rig.request.store(true, Ordering::SeqCst);
        assert!(!rig.submitter.repeat_idle(Duration::from_secs(3600)));
        assert!(rig.request.load(Ordering::SeqCst), "the request is still waiting");
    }

    #[test]
    fn a_failed_encode_keeps_the_keyframe_request_and_frees_the_slot() {
        let rig = rig();
        rig.request.store(true, Ordering::SeqCst);
        rig.fake.fail.store(true, Ordering::SeqCst);
        assert!(!rig.submitter.on_frame(1));
        assert!(rig.request.load(Ordering::SeqCst));
        assert_eq!(rig.in_flight.load(Ordering::SeqCst), 0);
        rig.fake.fail.store(false, Ordering::SeqCst);
        assert!(rig.submitter.repeat_idle(Duration::ZERO), "the kept buffer is repeated as the keyframe");
    }

    #[test]
    fn a_busy_encoder_drops_the_frame_but_the_buffer_is_kept_for_a_repeat() {
        let rig = rig();
        rig.in_flight.store(1000, Ordering::SeqCst);
        rig.request.store(true, Ordering::SeqCst);
        assert!(!rig.submitter.on_frame(9));
        assert!(rig.request.load(Ordering::SeqCst), "not consumed by a frame that was not submitted");
        rig.in_flight.store(0, Ordering::SeqCst);
        assert!(rig.submitter.repeat_idle(Duration::ZERO));
        assert_eq!(rig.calls(), [Call::Keyframe, Call::Encode(9)]);
    }

    #[test]
    fn a_capture_the_busy_encoder_skipped_is_sent_when_the_screen_goes_idle() {
        let rig = rig();
        assert!(rig.submitter.on_frame(1));
        // The last change before the screen goes idle arrives while the encoder is full.
        rig.in_flight.store(1000, Ordering::SeqCst);
        assert!(!rig.submitter.on_frame(2));
        rig.in_flight.store(0, Ordering::SeqCst);
        // No keyframe is wanted and no repeat run is going, yet capture 2 must go out, once.
        assert!(rig.submitter.repeat_idle(Duration::ZERO), "the skipped capture was never encoded");
        assert!(!rig.submitter.repeat_idle(Duration::ZERO), "sent once, then the stream is quiet");
        assert_eq!(rig.calls(), [Call::Encode(1), Call::Encode(2)]);
    }

    #[test]
    fn a_source_that_never_idles_is_encoded_but_not_kept() {
        let rig = rig();
        assert!(rig.submitter.submit(&4));
        rig.request.store(true, Ordering::SeqCst);
        assert!(!rig.submitter.repeat_idle(Duration::ZERO), "nothing was kept to repeat");
        assert_eq!(rig.calls(), [Call::Encode(4)]);
    }
}
