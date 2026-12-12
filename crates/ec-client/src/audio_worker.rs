//! Dedicated epoch-isolated Opus decode + audio playback worker thread.
//!
//! Owns the Opus decoder and the OS audio output exclusively so Opus decode and audio
//! driver operations never block the UI/video thread. Every mute, host switch, or route
//! change increments an epoch and purges queued packets so late audio from a previous
//! host can never play.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use ec_core::Bytes;
use ec_platform::opus_dec::{OpusDecoder, Pcm};

/// Maximum queued compressed Opus packets waiting for the audio worker (~320 ms).
const AUDIO_QUEUE_CAP: usize = 32;

/// Abstraction over the OS audio output stream (SDL3/PipeWire on Linux, CoreAudio on macOS)
/// so [`AudioWorker`] is shared across platforms and testable without live audio hardware.
pub trait AudioOutput: Send + 'static {
    /// Device ID representing the OS default playback output (e.g. `SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK`
    /// on Linux, `0` on macOS).
    fn default_device_id(&self) -> u32;
    /// Opens the stream on `device_id`, returning the bound physical device ID (or 0 for default).
    fn open(&mut self, device_id: u32) -> Result<u32, String>;
    fn close(&mut self);
    fn is_open(&self) -> bool;
    fn mute(&mut self, muted: bool);
    fn play(&mut self, pcm: &[i16]) -> Result<(), String>;
    fn jitter(&self) -> Option<(u32, u32)>;
}

struct QueuedAudio {
    epoch: u64,
    index: u32,
    data: Bytes,
}

struct AudioQueue {
    epoch: u64,
    selection_epoch: Option<u64>,
    muted: bool,
    device_id: Option<u32>,
    reopen: bool,
    close: bool,
    /// `true` while a `close()` is executing on the worker thread so `has_open_stream()` never
    /// mistakes an in-flight teardown for an open stream.
    closing: bool,
    epoch_dirty: bool,
    quit: bool,
    packets: VecDeque<QueuedAudio>,
}

impl Default for AudioQueue {
    fn default() -> Self {
        Self {
            epoch: 0,
            selection_epoch: None,
            muted: true,
            device_id: None,
            reopen: false,
            close: false,
            closing: false,
            epoch_dirty: false,
            quit: false,
            packets: VecDeque::new(),
        }
    }
}

struct AudioShared {
    queue: Mutex<AudioQueue>,
    cv: Condvar,
    current_epoch: AtomicU64,
    muted: AtomicBool,
    stream_open: AtomicBool,
    fell_back: AtomicBool,
    bound_device: AtomicU32,
    target_ms: AtomicU32,
    underruns: AtomicU32,
}

impl Default for AudioShared {
    fn default() -> Self {
        Self {
            queue: Mutex::new(AudioQueue::default()),
            cv: Condvar::new(),
            current_epoch: AtomicU64::new(0),
            muted: AtomicBool::new(true),
            stream_open: AtomicBool::new(false),
            fell_back: AtomicBool::new(false),
            bound_device: AtomicU32::new(0),
            target_ms: AtomicU32::new(crate::jitter::MIN_MS),
            underruns: AtomicU32::new(0),
        }
    }
}

/// Thread-safe handle passed to network forwarding tasks so compressed Opus audio packets
/// reach the audio playback worker directly without waiting behind the video/UI event queue.
#[derive(Clone)]
pub struct AudioIngest {
    shared: Arc<AudioShared>,
}

impl AudioIngest {
    #[cfg(test)]
    pub(crate) fn noop() -> Self {
        Self { shared: Arc::new(AudioShared::default()) }
    }

    #[cfg(test)]
    pub(crate) fn test_listening(selection_epoch: u64) -> Self {
        let shared = Arc::new(AudioShared::default());
        {
            let mut q = shared.queue.lock().unwrap();
            q.muted = false;
            q.selection_epoch = Some(selection_epoch);
        }
        Self { shared }
    }

    #[cfg(test)]
    pub(crate) fn test_queued_len(&self) -> usize {
        self.shared.queue.lock().unwrap().packets.len()
    }

    /// Enqueues a compressed Opus packet only if playback is unmuted and `selection_epoch`
    /// matches the station's currently active audible host selection. Never blocks.
    pub fn push_for_selection(&self, selection_epoch: u64, index: u32, data: impl Into<Bytes>) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.muted || q.quit || q.selection_epoch != Some(selection_epoch) {
            return;
        }
        if q.packets.len() >= AUDIO_QUEUE_CAP {
            q.packets.pop_front();
        }
        let epoch = q.epoch;
        q.packets.push_back(QueuedAudio { epoch, index, data: data.into() });
        self.shared.cv.notify_one();
    }
}

/// Dedicated audio playback worker thread.
pub struct AudioWorker {
    shared: Arc<AudioShared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl AudioWorker {
    pub fn start_with<O: AudioOutput>(output: O) -> Self {
        let shared = Arc::new(AudioShared::default());
        let worker_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("ec-audio-play".into())
            .spawn(move || run_audio_worker(worker_shared, output))
            .expect("spawn audio playback worker");
        Self { shared, thread: Some(thread) }
    }

    /// Cheap cloneable handle for network forwarders to deliver audio directly to this worker.
    pub fn ingest(&self) -> AudioIngest {
        AudioIngest { shared: self.shared.clone() }
    }

    /// Mutes or unmutes playback, advancing the epoch and clearing any queued packets from
    /// the prior stream. When unmuting, `selection_epoch` gates direct network ingestion to
    /// the currently selected host and `device_id` is opened if no stream is open yet, a close
    /// was pending, or the target device changed.
    pub fn set_muted(&self, muted: bool, selection_epoch: Option<u64>, device_id: Option<u32>) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.epoch = q.epoch.wrapping_add(1);
        self.shared.current_epoch.store(q.epoch, Ordering::Release);
        self.shared.muted.store(muted, Ordering::Release);
        q.packets.clear();
        q.muted = muted;
        q.selection_epoch = if muted { None } else { selection_epoch };
        q.epoch_dirty = true;
        if !muted && let Some(id) = device_id {
            let was_closing = q.close || q.closing;
            q.close = false;
            if was_closing || q.device_id != Some(id) || !self.shared.stream_open.load(Ordering::Acquire) {
                q.device_id = Some(id);
                q.reopen = true;
            }
        }
        self.shared.cv.notify_one();
    }

    /// Reopens the audio stream on `device_id`, resetting Opus and jitter state under a fresh epoch.
    pub fn reopen(&self, device_id: u32, selection_epoch: Option<u64>, unmute: bool) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.epoch = q.epoch.wrapping_add(1);
        self.shared.current_epoch.store(q.epoch, Ordering::Release);
        self.shared.muted.store(!unmute, Ordering::Release);
        q.packets.clear();
        q.device_id = Some(device_id);
        q.reopen = true;
        q.close = false;
        q.muted = !unmute;
        q.selection_epoch = if unmute { selection_epoch } else { None };
        q.epoch_dirty = true;
        self.shared.cv.notify_one();
    }

    /// Closes the underlying audio stream and mutes playback.
    pub fn close(&self) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.epoch = q.epoch.wrapping_add(1);
        self.shared.current_epoch.store(q.epoch, Ordering::Release);
        self.shared.muted.store(true, Ordering::Release);
        q.packets.clear();
        q.selection_epoch = None;
        q.device_id = None;
        q.reopen = false;
        q.close = true;
        q.muted = true;
        q.epoch_dirty = true;
        self.shared.cv.notify_one();
    }

    /// Enqueues a compressed Opus packet tagged with the current epoch (for tests).
    #[cfg(test)]
    pub fn push(&self, index: u32, data: impl Into<Bytes>) {
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.muted || q.quit {
            return;
        }
        if q.packets.len() >= AUDIO_QUEUE_CAP {
            q.packets.pop_front();
        }
        let epoch = q.epoch;
        q.packets.push_back(QueuedAudio { epoch, index, data: data.into() });
        self.shared.cv.notify_one();
    }

    /// Whether the open stream is bound to playback device `id`.
    pub fn bound_to(&self, id: u32) -> bool {
        id != 0
            && self.shared.stream_open.load(Ordering::Acquire)
            && self.shared.bound_device.load(Ordering::Acquire) == id
    }

    /// Queue-synchronized view of whether a stream is (or is about to be) open, so neither a
    /// pending nor an in-flight `close()` is ever mistaken for an open stream by a follow-up unmute.
    pub fn has_open_stream(&self) -> bool {
        let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        !q.close
            && q.device_id.is_some()
            && (q.reopen || (!q.closing && self.shared.stream_open.load(Ordering::Acquire)))
    }

    /// Whether playback is currently muted.
    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Acquire)
    }

    /// Whether the worker fell back to the default device because opening the named output failed.
    pub fn fell_back(&self) -> bool {
        self.shared.fell_back.load(Ordering::Acquire)
    }

    /// Latest playout delay and stutter count, if a stream is open.
    pub fn jitter(&self) -> Option<(u32, u32)> {
        self.shared.stream_open.load(Ordering::Acquire).then(|| {
            (self.shared.target_ms.load(Ordering::Relaxed), self.shared.underruns.load(Ordering::Relaxed))
        })
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.epoch = q.epoch.wrapping_add(1);
            self.shared.current_epoch.store(q.epoch, Ordering::Release);
            self.shared.muted.store(true, Ordering::Release);
            q.quit = true;
            q.packets.clear();
            self.shared.cv.notify_one();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_audio_worker<O: AudioOutput>(shared: Arc<AudioShared>, mut output: O) {
    let default_id = output.default_device_id();
    let mut opus: Option<OpusDecoder> = None;
    let mut last_audio: Option<u32> = None;
    let mut worker_epoch: u64 = 0;
    let mut worker_muted = true;
    let mut pcm: Pcm = [0; _];

    loop {
        let (close, reopen, device_id, muted, epoch, epoch_dirty, packet) = {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            while !q.quit && !q.close && !q.reopen && !q.epoch_dirty && q.packets.is_empty() {
                q = shared.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
            if q.quit {
                break;
            }
            let close = std::mem::take(&mut q.close);
            let reopen = std::mem::take(&mut q.reopen);
            let epoch_dirty = std::mem::take(&mut q.epoch_dirty);
            if close {
                q.closing = true;
                shared.stream_open.store(false, Ordering::Release);
                shared.fell_back.store(false, Ordering::Release);
                shared.bound_device.store(0, Ordering::Release);
            }
            let device_id = q.device_id;
            let muted = q.muted;
            let epoch = q.epoch;
            let packet = if close || reopen || epoch_dirty { None } else { q.packets.pop_front() };
            (close, reopen, device_id, muted, epoch, epoch_dirty, packet)
        };

        if close || reopen || epoch_dirty {
            // Always silence, flush, and reset decoder state before changing route or unmuting.
            output.mute(true);
            opus = None;
            last_audio = None;
            worker_epoch = epoch;
            worker_muted = muted;
            if close {
                output.close();
                let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                q.closing = false;
                shared.stream_open.store(false, Ordering::Release);
                shared.fell_back.store(false, Ordering::Release);
                shared.bound_device.store(0, Ordering::Release);
            } else if reopen || (!muted && !output.is_open()) {
                if let Some(id) = device_id {
                    let mut fell_back = false;
                    let open_res = match output.open(id) {
                        Ok(bound) => Ok(bound),
                        Err(e) if id != default_id => {
                            eprintln!("Audio: {e}; falling back to the default output");
                            fell_back = true;
                            output.open(default_id)
                        }
                        Err(e) => Err(e),
                    };
                    match open_res {
                        Ok(bound) => {
                            shared.bound_device.store(bound, Ordering::Release);
                            shared.fell_back.store(fell_back, Ordering::Release);
                            shared.stream_open.store(true, Ordering::Release);
                            let still_unmuted = !muted
                                && !shared.muted.load(Ordering::Acquire)
                                && shared.current_epoch.load(Ordering::Acquire) == worker_epoch;
                            output.mute(!still_unmuted);
                        }
                        Err(e) => {
                            eprintln!("Audio: {e}");
                            shared.stream_open.store(false, Ordering::Release);
                            shared.fell_back.store(false, Ordering::Release);
                            shared.bound_device.store(0, Ordering::Release);
                        }
                    }
                }
            } else {
                let still_unmuted = !muted
                    && !shared.muted.load(Ordering::Acquire)
                    && shared.current_epoch.load(Ordering::Acquire) == worker_epoch;
                output.mute(!still_unmuted);
            }
            if let Some((target, underruns)) = output.jitter() {
                shared.target_ms.store(target, Ordering::Relaxed);
                shared.underruns.store(underruns, Ordering::Relaxed);
            }
            continue;
        }

        let Some(pkt) = packet else { continue };
        let still_current = |shared: &AudioShared| {
            !shared.muted.load(Ordering::Acquire)
                && shared.current_epoch.load(Ordering::Acquire) == worker_epoch
        };
        if worker_muted || pkt.epoch != worker_epoch || !output.is_open() || !still_current(&shared) {
            continue;
        }
        if opus.is_none() {
            match OpusDecoder::new() {
                Ok(dec) => opus = Some(dec),
                Err(e) => {
                    eprintln!("Opus: {e}");
                    continue;
                }
            }
        }
        let dec = opus.as_mut().expect("opus decoder");
        // Conceal up to 3 lost 10 ms packets; a longer gap restarts the stream.
        let lost = last_audio.map_or(0, |last| pkt.index.wrapping_sub(last).wrapping_sub(1));
        if (1..=3).contains(&lost) {
            for _ in 0..lost {
                if !still_current(&shared) {
                    break;
                }
                if dec.decode(None, &mut pcm).is_ok() && still_current(&shared) {
                    let _ = output.play(&pcm);
                }
            }
        }
        if !still_current(&shared) {
            continue;
        }
        last_audio = Some(pkt.index);
        match dec.decode(Some(&pkt.data), &mut pcm) {
            Ok(()) if still_current(&shared) => {
                if let Err(e) = output.play(&pcm) {
                    eprintln!("Audio: {e}");
                }
            }
            Ok(()) => {}
            Err(e) => eprintln!("Opus rejected packet {}: {e}", pkt.index),
        }
        if let Some((target, underruns)) = output.jitter() {
            shared.target_ms.store(target, Ordering::Relaxed);
            shared.underruns.store(underruns, Ordering::Relaxed);
        }
    }

    output.mute(true);
    output.close();
    shared.stream_open.store(false, Ordering::Release);
    shared.bound_device.store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const TEST_DEFAULT_DEV: u32 = 0xFFFF_FFFF;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeAudioEvent {
        Open(u32),
        Close,
        Mute(bool),
        Play { max_abs: i16 },
    }

    type OpenGate = Arc<Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>>;

    struct FakeAudioOutput {
        log: Arc<Mutex<Vec<FakeAudioEvent>>>,
        open_dev: Option<u32>,
        muted: bool,
        gate: OpenGate,
        close_gate: OpenGate,
        play_gate: OpenGate,
        fail_dev: Option<u32>,
    }

    impl AudioOutput for FakeAudioOutput {
        fn default_device_id(&self) -> u32 {
            TEST_DEFAULT_DEV
        }

        fn open(&mut self, device_id: u32) -> Result<u32, String> {
            if let Some((entered, release)) = self.gate.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
            if self.fail_dev == Some(device_id) {
                return Err(format!("device {device_id} vanished"));
            }
            self.open_dev = Some(device_id);
            self.muted = true;
            self.log.lock().unwrap().push(FakeAudioEvent::Open(device_id));
            Ok(device_id)
        }

        fn close(&mut self) {
            if let Some((entered, release)) = self.close_gate.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
            if self.open_dev.take().is_some() {
                self.log.lock().unwrap().push(FakeAudioEvent::Close);
            }
        }

        fn is_open(&self) -> bool {
            self.open_dev.is_some()
        }

        fn mute(&mut self, muted: bool) {
            self.muted = muted;
            self.log.lock().unwrap().push(FakeAudioEvent::Mute(muted));
        }

        fn play(&mut self, pcm: &[i16]) -> Result<(), String> {
            if self.muted {
                return Ok(());
            }
            let max_abs = pcm.iter().map(|&s| s.saturating_abs()).max().unwrap_or(0);
            self.log.lock().unwrap().push(FakeAudioEvent::Play { max_abs });
            if let Some((entered, release)) = self.play_gate.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
            Ok(())
        }

        fn jitter(&self) -> Option<(u32, u32)> {
            self.open_dev.map(|_| (crate::jitter::MIN_MS, 0))
        }
    }

    fn opus_tone_packets(amplitude: f32, count: usize) -> Vec<Vec<u8>> {
        let mut enc = ec_platform::opus::Encoder::new(ec_platform::opus::DEFAULT_BITRATE).unwrap();
        let mut out = Vec::with_capacity(count);
        for p in 0..count {
            let mut pcm = [0.0f32; ec_platform::opus::FRAME_VALUES];
            for i in 0..ec_platform::opus::FRAME_SAMPLES {
                let t = (p * ec_platform::opus::FRAME_SAMPLES + i) as f32 / 48_000.0;
                let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * amplitude;
                pcm[i * 2] = s;
                pcm[i * 2 + 1] = s;
            }
            out.push(enc.encode(&pcm).unwrap());
        }
        out
    }

    #[test]
    fn audio_worker_isolates_epochs_across_rapid_switches_and_route_changes() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *gate.lock().unwrap() = Some((entered_tx, release_rx));

        let worker = AudioWorker::start_with(FakeAudioOutput {
            log: log.clone(),
            open_dev: None,
            muted: true,
            gate: gate.clone(),
            close_gate: Arc::new(Mutex::new(None)),
            play_gate: Arc::new(Mutex::new(None)),
            fail_dev: None,
        });
        let ingest = worker.ingest();

        let loud = opus_tone_packets(0.8, 5);
        let silent = opus_tone_packets(0.0, 5);

        worker.set_muted(false, Some(0x101), Some(101));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for (i, pkt) in loud.iter().enumerate() {
            ingest.push_for_selection(0x101, i as u32, pkt.clone());
        }

        worker.set_muted(true, None, None);
        worker.reopen(202, Some(0x202), true);
        ingest.push_for_selection(0x101, 99, loud[0].clone());
        for (i, pkt) in silent.iter().enumerate() {
            ingest.push_for_selection(0x202, i as u32, pkt.clone());
        }
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let plays =
                log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
            if plays >= silent.len() && worker.bound_to(202) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(worker.bound_to(202), "worker should be bound to new output device 202");
        assert!(!worker.bound_to(101), "worker must not remain bound to stale device 101");
        drop(worker);

        let events = log.lock().unwrap();
        assert!(events.contains(&FakeAudioEvent::Open(202)), "route change opened 202: {events:?}");
        assert_eq!(events.last(), Some(&FakeAudioEvent::Close), "drop closed output cleanly");
        let played: Vec<i16> = events
            .iter()
            .filter_map(|e| match e {
                FakeAudioEvent::Play { max_abs } => Some(*max_abs),
                _ => None,
            })
            .collect();
        assert_eq!(played.len(), silent.len(), "only Host B's silent packets should play: {events:?}");
        assert!(played.iter().all(|&amp| amp < 100), "Host A loud tone leaked after switch: {played:?}");
    }

    #[test]
    fn audio_worker_close_followed_by_unmute_before_drain_reopens_stream() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *gate.lock().unwrap() = Some((entered_tx, release_rx));

        let worker = AudioWorker::start_with(FakeAudioOutput {
            log: log.clone(),
            open_dev: None,
            muted: true,
            gate,
            close_gate: Arc::new(Mutex::new(None)),
            play_gate: Arc::new(Mutex::new(None)),
            fail_dev: None,
        });
        let ingest = worker.ingest();
        let packets = opus_tone_packets(0.4, 3);

        worker.set_muted(false, Some(1), Some(101));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.close();
        assert!(!worker.has_open_stream(), "pending close() must report no open stream");
        worker.set_muted(false, Some(2), Some(202));
        assert!(worker.has_open_stream(), "follow-up unmute with device_id must schedule reopen");
        for (i, pkt) in packets.iter().enumerate() {
            ingest.push_for_selection(2, i as u32, pkt.clone());
        }
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let plays =
                log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
            if plays >= packets.len() && worker.bound_to(202) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.bound_to(202), "unmute after pending close must reopen on 202");
        let plays = log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
        assert_eq!(plays, packets.len());
    }

    #[test]
    fn audio_worker_failed_named_device_falls_back_to_default_output() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let worker = AudioWorker::start_with(FakeAudioOutput {
            log: log.clone(),
            open_dev: None,
            muted: true,
            gate: Arc::new(Mutex::new(None)),
            close_gate: Arc::new(Mutex::new(None)),
            play_gate: Arc::new(Mutex::new(None)),
            fail_dev: Some(303),
        });
        let ingest = worker.ingest();
        let packets = opus_tone_packets(0.3, 2);

        worker.set_muted(false, Some(7), Some(303));
        for (i, pkt) in packets.iter().enumerate() {
            ingest.push_for_selection(7, i as u32, pkt.clone());
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let plays =
                log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
            if plays >= packets.len() && worker.fell_back() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.fell_back(), "failed named device should record fallback");
        assert!(worker.bound_to(TEST_DEFAULT_DEV));
        let plays = log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
        assert_eq!(plays, packets.len());
    }

    #[test]
    fn audio_worker_cancels_inflight_plc_and_decode_when_muted_mid_packet() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let play_gate = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let worker = AudioWorker::start_with(FakeAudioOutput {
            log: log.clone(),
            open_dev: None,
            muted: true,
            gate: Arc::new(Mutex::new(None)),
            close_gate: Arc::new(Mutex::new(None)),
            play_gate: play_gate.clone(),
            fail_dev: None,
        });
        let packets = opus_tone_packets(0.8, 2);

        worker.set_muted(false, Some(9), Some(101));
        worker.push(0, packets[0].clone());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let plays =
                log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
            if plays >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        *play_gate.lock().unwrap() = Some((entered_tx, release_rx));
        worker.push(3, packets[1].clone());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.set_muted(true, None, None);
        release_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(40));
        drop(worker);

        let plays = log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
        assert_eq!(
            plays,
            2,
            "remaining PLC and decoded frames must cancel after mute: {:?}",
            *log.lock().unwrap()
        );
    }

    #[test]
    fn audio_worker_inflight_close_reports_not_open_and_unmute_reopens() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let close_gate = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let worker = AudioWorker::start_with(FakeAudioOutput {
            log: log.clone(),
            open_dev: None,
            muted: true,
            gate: Arc::new(Mutex::new(None)),
            close_gate: close_gate.clone(),
            play_gate: Arc::new(Mutex::new(None)),
            fail_dev: None,
        });
        let ingest = worker.ingest();
        let packets = opus_tone_packets(0.5, 2);

        worker.set_muted(false, Some(1), Some(101));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !worker.bound_to(101) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.bound_to(101));

        *close_gate.lock().unwrap() = Some((entered_tx, release_rx));
        worker.close();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!worker.has_open_stream(), "in-flight close() must not report an open stream");
        worker.set_muted(false, Some(2), Some(202));
        for (i, pkt) in packets.iter().enumerate() {
            ingest.push_for_selection(2, i as u32, pkt.clone());
        }
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let plays =
                log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
            if plays >= packets.len() && worker.bound_to(202) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.bound_to(202), "unmute during in-flight close() must reopen dev 202");
        let plays = log.lock().unwrap().iter().filter(|e| matches!(e, FakeAudioEvent::Play { .. })).count();
        assert_eq!(plays, packets.len());
    }
}
