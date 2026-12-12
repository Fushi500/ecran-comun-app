//! The task that turns `ClientEvent`s into the three queues Kotlin drains.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_core::client::ClientEvent;
use ec_core::proto::msg::{DisplayInfo, SubscribeResult, TransferKind};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::audio::AudioDecoder;
use super::jitter::{AudioStats, Jitter};
use super::queue::{Popped, Queue};
use super::{News, NewsSender};

pub const VIDEO_QUEUE: usize = 6;
pub const EVENT_QUEUE: usize = 64;
const KEYFRAME_RETRY: Duration = Duration::from_millis(250);
// ec-core retries on incoming datagrams with up to one second of backoff.
// Only intervene for transport loss after a full quiet window.
const TRANSPORT_IDLE: Duration = Duration::from_secs(1);

/// One reassembled video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoItem {
    pub data: Bytes,
    pub keyframe: bool,
    pub index: u32,
    pub latency_us: u64,
    pub received_at: Instant,
}

pub struct Shared {
    video: Queue<VideoItem, VideoGate>,
    /// The jitter buffer for the host's audio; `None` when the session plays no audio.
    pub audio: Option<Mutex<Jitter<AudioDecoder>>>,
    pub events: Queue<String>,
    stopped: AtomicBool,
    connected: AtomicBool,
    subscribed: Mutex<Subscription>,
    subscribed_changed: Condvar,
    /// The host's displays from its last `capabilities`.
    displays: Mutex<Option<Vec<DisplayInfo>>>,
    epoch: Instant,
}

/// How the host answered the session's display request so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subscription {
    /// No answer yet.
    Waiting,
    /// The host streams this display.
    Ok(u8),
    /// The host refused, with its reason.
    Refused(String),
    /// The connection failed before the host answered.
    Failed(String),
}

impl Shared {
    pub fn new(audio: bool) -> Self {
        let audio = if audio { AudioDecoder::new().ok().map(|d| Mutex::new(Jitter::new(d))) } else { None };
        Self {
            video: Queue::with_state(VIDEO_QUEUE, VideoGate::default()),
            audio,
            events: Queue::new(EVENT_QUEUE),
            stopped: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            subscribed: Mutex::new(Subscription::Waiting),
            subscribed_changed: Condvar::new(),
            displays: Mutex::new(None),
            epoch: Instant::now(),
        }
    }

    pub fn next_video(
        &self,
        timeout: Duration,
        capacity: usize,
        mut ask: impl FnMut(u8),
    ) -> Popped<VideoItem> {
        self.video.pop_waiting(
            timeout,
            |item| if item.data.len() <= capacity { Ok(()) } else { Err(item.data.len()) },
            |gate| gate.waiting(Instant::now(), &mut ask),
        )
    }

    /// Count frames dropped here separately from losses on the wire.
    fn push_video(&self, display: u8, item: VideoItem, intact: bool) -> usize {
        self.video.update(|items, gate| {
            let count = items.len() + 1;
            gate.push(items, display, item, intact);
            count - items.len()
        })
    }

    fn restart_video(&self, lost_display: Option<u8>) -> usize {
        self.video.update(|items, gate| {
            let count = items.len();
            items.clear();
            // ec-core handles the first transport repair. If that request was
            // coalesced and the screen goes idle, no further packet will wake
            // it. Keep a delayed retry for an active reader until a keyframe.
            *gate = VideoGate {
                ready: false,
                repair: lost_display.map(|display| {
                    let delay = gate.repair.map_or(TRANSPORT_IDLE, |(_, delay)| delay);
                    (display, delay)
                }),
                last_request: lost_display.map(|_| Instant::now()),
            };
            count
        })
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// The host's displays, once it sent its capabilities.
    pub fn displays(&self) -> Option<Vec<DisplayInfo>> {
        self.displays.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Records the first answer to the display request; later ones (reconnects) change nothing.
    fn answer(&self, answer: Subscription) {
        let mut slot = self.subscribed.lock().unwrap_or_else(PoisonError::into_inner);
        if *slot == Subscription::Waiting {
            *slot = answer;
            self.subscribed_changed.notify_all();
        }
    }

    /// Waits up to `timeout` for the host's first answer to the display request.
    pub fn wait_subscribed(&self, timeout: Duration) -> Subscription {
        let slot = self.subscribed.lock().unwrap_or_else(PoisonError::into_inner);
        let (slot, _) = self
            .subscribed_changed
            .wait_timeout_while(slot, timeout, |s| *s == Subscription::Waiting && !self.is_stopped())
            .unwrap_or_else(PoisonError::into_inner);
        slot.clone()
    }

    /// Microseconds on the clock the jitter buffer runs on.
    pub fn now_us(&self) -> i64 {
        self.epoch.elapsed().as_micros() as i64
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        self.video.stop();
        self.events.stop();
        self.answer(Subscription::Failed("the session stopped".into()));
    }
}

/// Ask for repairs only while a decoder is reading. Give ec-core the first
/// opportunity to recover a transport gap.
#[derive(Default)]
struct VideoGate {
    ready: bool,
    repair: Option<(u8, Duration)>,
    // Keep retries bounded across consecutive overflows, even if a keyframe
    // arrives between them and the decoder still cannot keep up.
    last_request: Option<Instant>,
}

impl VideoGate {
    fn push(&mut self, items: &mut VecDeque<VideoItem>, display: u8, item: VideoItem, intact: bool) {
        if !intact {
            items.clear();
            self.ready = false;
            self.repair = Some((display, KEYFRAME_RETRY));
            return;
        }
        if item.keyframe {
            self.ready = true;
            self.repair = None;
        } else if !self.ready {
            return;
        }

        if items.len() == VIDEO_QUEUE {
            // Keep a complete newer chain if one fits. A keyframe arriving at
            // capacity is itself enough to restart without any round trip.
            if item.keyframe {
                items.clear();
            } else if let Some(start) = items.iter().rposition(|f| f.keyframe).filter(|&i| i > 0) {
                items.drain(..start);
            } else {
                items.clear();
                self.ready = false;
                self.repair = Some((display, KEYFRAME_RETRY));
                return;
            }
        }
        items.push_back(item);
    }

    fn waiting(&mut self, now: Instant, ask: impl FnOnce(u8)) -> Duration {
        let Some((display, retry)) = self.repair else { return Duration::MAX };
        if let Some(last) = self.last_request {
            let left = retry.saturating_sub(now.saturating_duration_since(last));
            if !left.is_zero() {
                return left;
            }
        }
        self.last_request = Some(now);
        ask(display);
        retry
    }
}

#[derive(Default)]
struct Stats {
    frames: u32,
    bytes: u64,
    lost: u64,
    queue_dropped: usize,
    latencies_us: Vec<u64>,
}

impl Stats {
    fn take_json(&mut self, elapsed: Duration, audio: Option<AudioStats>) -> Value {
        let secs = elapsed.as_secs_f64().max(0.001);
        self.latencies_us.sort_unstable();
        let p50_ms = self.latencies_us.get(self.latencies_us.len() / 2).map_or(0.0, |&us| us as f64 / 1000.0);
        let mut value = json!({
            "type": "stats",
            "fps": (f64::from(self.frames) / secs * 10.0).round() / 10.0,
            "kbps": (self.bytes as f64 * 8.0 / 1000.0 / secs).round(),
            "lost": self.lost,
            "queue_dropped": self.queue_dropped,
            "latency_ms_p50": (p50_ms * 10.0).round() / 10.0,
        });
        if let Some(a) = audio {
            value["audio"] = json!({
                "packets": a.packets, "late": a.late, "lost": a.lost, "concealed": a.concealed,
                "underruns": a.underruns, "drops": a.drops, "target_ms": a.target_ms,
                "buffered_ms": a.buffered_ms, "jitter_p95_ms": a.jitter_p95_ms,
            });
        }
        *self = Stats::default();
        value
    }
}

pub struct PumpConfig {
    pub display: Option<u8>,
    pub video: bool,
    /// Where the host's `Devices` and `Setup` go.
    pub news: Option<NewsSender>,
}

pub async fn run(mut events: UnboundedReceiver<ClientEvent>, shared: Arc<Shared>, config: PumpConfig) {
    let mut stats = Stats::default();
    let mut window = Instant::now();
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Some(event) => event,
                None => break,
            },
            _ = tick.tick() => {
                let audio = shared.audio.as_ref().map(|j| j.lock().unwrap_or_else(PoisonError::into_inner).take_stats());
                let json = stats.take_json(window.elapsed(), audio);
                window = Instant::now();
                shared.events.push_drop_oldest(json.to_string());
                continue;
            }
        };
        if let Some(news) = &config.news {
            forward(news, &event);
        }
        match &event {
            ClientEvent::Connected { .. } => {
                shared.connected.store(true, Ordering::SeqCst);
                stats.queue_dropped += shared.restart_video(None);
                if let Some(jitter) = &shared.audio {
                    jitter.lock().unwrap_or_else(PoisonError::into_inner).reset();
                }
            }
            ClientEvent::Frame {
                display_id,
                index,
                keyframe,
                bytes,
                data,
                latency_us,
                received_at,
                intact,
                ..
            } if config.video && Some(*display_id) == config.display => {
                stats.frames += 1;
                stats.bytes += *bytes as u64;
                stats.latencies_us.push(*latency_us);
                let item = VideoItem {
                    data: data.clone(),
                    keyframe: *keyframe,
                    index: *index,
                    latency_us: *latency_us,
                    received_at: *received_at,
                };
                stats.queue_dropped += shared.push_video(*display_id, item, *intact);
            }
            ClientEvent::Capabilities(c) => {
                *shared.displays.lock().unwrap_or_else(PoisonError::into_inner) = Some(c.displays.clone());
            }
            ClientEvent::Disconnected { reason } => {
                shared.connected.store(false, Ordering::SeqCst);
                shared.answer(Subscription::Failed(reason.clone()));
            }
            ClientEvent::Subscribed(SubscribeResult::Ok { display_id })
                if Some(*display_id) == config.display =>
            {
                shared.answer(Subscription::Ok(*display_id));
            }
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id, reason })
                if Some(*display_id) == config.display =>
            {
                shared.answer(Subscription::Refused(reason.clone()));
            }
            ClientEvent::FramesLost { display_id, first, last } if Some(*display_id) == config.display => {
                stats.lost += u64::from(last.wrapping_sub(*first)) + 1;
                // ec-core asks for a repair unless this same datagram
                // already completed the recovery keyframe.
                stats.queue_dropped += shared.restart_video(Some(*display_id));
            }
            ClientEvent::Audio { index, data, .. } => {
                if let Some(jitter) = &shared.audio {
                    let now = shared.now_us();
                    jitter.lock().unwrap_or_else(PoisonError::into_inner).push_bytes(
                        *index,
                        data.clone(),
                        now,
                    );
                }
            }
            // A host shares its clipboard with every extender; this client has none, so the
            // image it sent is not kept.
            ClientEvent::FileReceived(file) if file.kind == TransferKind::Image => {
                let _ = std::fs::remove_file(&file.path);
            }
            _ => {}
        }
        if let Some(json) = event_json(&event) {
            shared.events.push_drop_oldest(json.to_string());
        }
    }
    shared.stop();
}

/// Passes what the setups need to the control thread. Never blocks: the channel is unbounded.
pub fn forward(news: &NewsSender, event: &ClientEvent) {
    let item = match event {
        ClientEvent::Devices(entries) => News::Devices(entries.clone()),
        ClientEvent::Setup(setup) => News::Setup(setup.clone()),
        _ => return,
    };
    let _ = news.send(item);
}

/// The UI event for a client event, if it has one.
pub fn event_json(event: &ClientEvent) -> Option<Value> {
    Some(match event {
        ClientEvent::Connected { attempt, host_name, .. } => {
            json!({"type": "connected", "host": host_name, "attempt": attempt})
        }
        ClientEvent::Disconnected { reason } => json!({"type": "disconnected", "reason": reason}),
        ClientEvent::Capabilities(c) => json!({
            "type": "capabilities",
            "displays": c.displays,
            "microphone": c.microphone,
            "camera_input": c.camera_input,
        }),
        ClientEvent::Subscribed(SubscribeResult::Ok { display_id }) => {
            json!({"type": "subscribed", "ok": true, "display": display_id, "reason": null})
        }
        ClientEvent::Subscribed(SubscribeResult::Refused { display_id, reason }) => {
            json!({"type": "subscribed", "ok": false, "display": display_id, "reason": reason})
        }
        ClientEvent::HostError(e) => {
            json!({"type": "host_error", "code": format!("{:?}", e.code), "text": e.detail})
        }
        ClientEvent::Pong { rtt_us, .. } => json!({"type": "pong", "rtt_us": rtt_us}),
        ClientEvent::ClipboardText { text, .. } => json!({"type": "clipboard_text", "text": text}),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(index: u32, keyframe: bool) -> VideoItem {
        VideoItem {
            data: Bytes::from_static(b"frame"),
            keyframe,
            index,
            latency_us: 0,
            received_at: Instant::now(),
        }
    }

    fn push(shared: &Shared, index: u32, keyframe: bool) -> usize {
        shared.push_video(3, frame(index, keyframe), true)
    }

    fn take(shared: &Shared) -> Option<u32> {
        match shared.next_video(Duration::ZERO, 10, |_| panic!("unexpected refresh")) {
            Popped::Item(item) => Some(item.index),
            Popped::Timeout => None,
            _ => panic!("unexpected queue result"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overflow_requests_a_repair_on_read_even_if_the_display_is_now_idle() {
        let shared = Arc::new(Shared::new(false));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let config = PumpConfig { display: Some(3), video: true, news: None };
        let pump = tokio::spawn(run(rx, shared.clone(), config));
        let send = |index, keyframe| {
            tx.send(ClientEvent::Frame {
                display_id: 3,
                index,
                keyframe,
                bytes: 5,
                data: Bytes::from_static(b"frame"),
                latency_us: 0,
                received_at: Instant::now(),
                used_fec: false,
                intact: true,
            })
            .unwrap();
        };
        // A 24-second pause at 60 fps. Use the subscription event as a barrier.
        for i in 0..1440 {
            send(i, i == 0);
        }
        tx.send(ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 3 })).unwrap();
        let timeout = Duration::from_secs(3);
        assert_eq!(shared.wait_subscribed(timeout), Subscription::Ok(3));
        let result = shared.next_video(timeout, 4, |display| {
            assert_eq!(display, 3);
            send(1440, true);
        });
        assert!(matches!(result, Popped::Rejected(5)));
        assert_eq!(take(&shared), Some(1440));
        drop(tx);
        pump.await.unwrap();
    }

    #[test]
    fn overflow_keeps_the_latest_decodable_chain() {
        for key in [4, VIDEO_QUEUE as u32, VIDEO_QUEUE as u32 + 1] {
            let shared = Shared::new(false);
            let dropped: usize =
                (0..=VIDEO_QUEUE as u32 + 1).map(|i| push(&shared, i, i == 0 || i == key)).sum();
            assert_eq!(dropped, key as usize);
            for i in key..=VIDEO_QUEUE as u32 + 1 {
                assert_eq!(take(&shared), Some(i));
            }
            assert_eq!(take(&shared), None);
        }
    }

    #[test]
    fn a_damaged_frame_needs_an_intact_keyframe_and_retries_only_on_demand() {
        let mut gate = VideoGate::default();
        let mut items = VecDeque::new();
        gate.push(&mut items, 0, frame(0, true), true);
        gate.push(&mut items, 0, frame(1, true), false);
        gate.push(&mut items, 0, frame(2, false), true);
        assert!(items.is_empty());
        let start = Instant::now();
        let mut requests = Vec::new();
        for t in [0, 10, 249, 250, 499, 500] {
            if t == 10 {
                // A second gap must respect the first request's cooldown.
                gate.push(&mut items, 0, frame(3, true), true);
                gate.push(&mut items, 0, frame(4, false), false);
            }
            gate.waiting(start + Duration::from_millis(t), |_| requests.push(t));
        }
        assert_eq!(requests, [0, 250, 500]);
        gate.push(&mut items, 0, frame(5, true), true);
        assert_eq!(items.front().unwrap().index, 5);
    }

    #[test]
    fn a_transport_gap_discards_the_old_chain_without_duplicating_the_core_request() {
        let shared = Shared::new(false);
        push(&shared, 0, true);
        shared.restart_video(Some(3));
        push(&shared, 2, false);
        assert_eq!(take(&shared), None);
        push(&shared, 3, true);
        assert_eq!(take(&shared), Some(3));
    }

    #[test]
    fn overflow_then_loss_can_recover_even_without_more_packets() {
        let shared = Shared::new(false);
        for i in 0..=VIDEO_QUEUE as u32 {
            push(&shared, i, i == 0);
        }
        let start = Instant::now();
        shared.restart_video(Some(3));
        let mut requests = Vec::new();
        let result = shared.next_video(KEYFRAME_RETRY + Duration::from_millis(100), 10, |display| {
            requests.push((display, start.elapsed()));
        });
        assert!(matches!(result, Popped::Timeout));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, 3);
        assert!(requests[0].1 >= KEYFRAME_RETRY);
        shared.restart_video(None);
        assert_eq!(take(&shared), None);
    }
}
