//! End-to-end bad-network benchmark and regression tests for streaming over shaped UDP
//! links (bandwidth cap, RTT, jitter, packet loss, and finite router queue).

mod common;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::clock::now_us;
use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::media::{AudioStream, EncodedFrame, MediaBackend, VideoParams, VideoStream, synthetic_frame};
use ec_core::proto::msg::{AudioCodec, Codec, DisplayInfo, Subscribe, SubscribeResult};
use ec_core::trust::TrustStore;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use common::{LOOPBACK, wait_for};

#[derive(Clone, Copy, Debug)]
struct LinkProfile {
    name: &'static str,
    bandwidth_bps: u64,
    one_way_delay: Duration,
    jitter_ms: u64,
    /// Random loss on the way to the client, in tenths of a percent (a third of it back).
    loss_permille: u32,
    router_queue_bytes: usize,
}

impl LinkProfile {
    /// A late timer wake may release several queued packets together. It must
    /// never lower the configured bandwidth by one timer tick per datagram.
    fn finish(self, next_free: Instant, arrived: Instant, payload_bytes: usize) -> Instant {
        let wire_bits = (payload_bytes as u128 + 28) * 8;
        let nanos = wire_bits * 1_000_000_000 / u128::from(self.bandwidth_bps);
        next_free.max(arrived) + Duration::from_nanos(nanos as u64)
    }
}

#[test]
fn queued_datagrams_share_the_link_clock_but_idle_time_is_not_credit() {
    let path = LinkProfile {
        name: "test",
        bandwidth_bps: 8_000_000,
        one_way_delay: Duration::ZERO,
        jitter_ms: 0,
        loss_permille: 0,
        router_queue_bytes: 4096,
    };
    let start = Instant::now();
    let ms = Duration::from_millis(1);
    let first = path.finish(start, start, 972);
    assert_eq!(first, start + ms);
    assert_eq!(path.finish(first, start, 972), start + ms * 2);
    assert_eq!(path.finish(first, start + ms * 10, 972), start + ms * 11);
}

/// Realistic shaped UDP link: finite-buffer router queue + token-bucket serialization +
/// propagation delay + jitter + packet loss.
struct ShapedProxy {
    addr: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for ShapedProxy {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn udp_sock() -> UdpSocket {
    let addr: SocketAddr = LOOPBACK.parse().unwrap();
    let socket =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
            .unwrap();
    let _ = socket.set_recv_buffer_size(ec_core::transport::UDP_BUFFER_BYTES);
    let _ = socket.set_send_buffer_size(ec_core::transport::UDP_BUFFER_BYTES);
    socket.set_nonblocking(true).unwrap();
    socket.bind(&addr.into()).unwrap();
    UdpSocket::from_std(socket.into()).unwrap()
}

/// Deterministic xorshift64 PRNG for reproducible loss and jitter.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn permille_hit(&mut self, permille: u32) -> bool {
        permille != 0 && (self.next() % 1000) < u64::from(permille)
    }

    fn jitter(&mut self, max_ms: u64) -> Duration {
        if max_ms == 0 {
            return Duration::ZERO;
        }
        Duration::from_micros(self.next() % (max_ms * 1000 + 1))
    }
}

impl ShapedProxy {
    async fn start(upstream: SocketAddr, profile: LinkProfile) -> Self {
        let front = Arc::new(udp_sock());
        let back = Arc::new(udp_sock());
        back.connect(upstream).await.unwrap();
        let addr = front.local_addr().unwrap();
        let client: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::new(std::sync::Mutex::new(None));

        // Client -> Host (uplink: delay + modest loss, never bandwidth bottlenecked for ACKs/input).
        let (f1, b1, c1) = (front.clone(), back.clone(), client.clone());
        let t1 = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut rng = Rng(0x1234_5678_9abc_def1);
            let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
            let b_send = b1.clone();
            let sender = tokio::spawn(async move {
                while let Some((due, pkt)) = rx.recv().await {
                    let now = Instant::now();
                    if due > now {
                        tokio::time::sleep(due - now).await;
                    }
                    let _ = b_send.send(&pkt).await;
                }
            });
            while let Ok((n, from)) = f1.recv_from(&mut buf).await {
                *c1.lock().unwrap() = Some(from);
                if rng.permille_hit(profile.loss_permille / 3) {
                    continue;
                }
                let delay = profile.one_way_delay + rng.jitter(profile.jitter_ms / 2);
                let _ = tx.send((Instant::now() + delay, buf[..n].to_vec()));
            }
            sender.abort();
        });

        // Host -> Client (downlink: router FIFO buffer + serialization rate + propagation delay + jitter + loss).
        let (f2, b2, c2) = (front, back, client);
        let t2 = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut rng = Rng(0xfedc_ba98_7654_3211);
            // Bounded router queue with serialization pacing.
            let queue = Arc::new(std::sync::Mutex::new((VecDeque::<(Instant, Vec<u8>)>::new(), 0usize)));
            let notify = Arc::new(tokio::sync::Notify::new());
            let q_drain = queue.clone();
            let n_drain = notify.clone();
            let c_drain = c2.clone();
            let f_drain = f2.clone();
            let drainer = tokio::spawn(async move {
                let mut dr_rng = Rng(0x9988_7766_5544_3321);
                let mut next_free = Instant::now();
                // Radio and cell links jitter in spells, not per packet: the extra delay holds
                // for JITTER_SPELL, and packets stay in order (a spell ending releases a burst).
                let (mut extra, mut extra_until, mut last_due) =
                    (Duration::ZERO, Instant::now(), Instant::now());
                let mut in_flight: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
                loop {
                    let now = Instant::now();
                    // Serialize as many queued packets as the link clock allows right now.
                    loop {
                        if next_free > now + Duration::from_millis(1) {
                            break;
                        }
                        let next_pkt = {
                            let mut guard = q_drain.lock().unwrap();
                            if let Some((arrived, pkt)) = guard.0.pop_front() {
                                guard.1 = guard.1.saturating_sub(pkt.len());
                                Some((arrived, pkt))
                            } else {
                                None
                            }
                        };
                        let Some((arrived, pkt)) = next_pkt else { break };
                        let finish = profile.finish(next_free, arrived, pkt.len());
                        next_free = finish;
                        if now >= extra_until {
                            extra = dr_rng.jitter(profile.jitter_ms);
                            extra_until = now + JITTER_SPELL;
                        }
                        let deliver_at = (finish + profile.one_way_delay + extra).max(last_due);
                        last_due = deliver_at;
                        in_flight.push_back((deliver_at, pkt));
                    }
                    // Deliver any packets whose propagation delay has elapsed.
                    let now = Instant::now();
                    while let Some((due, _)) = in_flight.front() {
                        if *due <= now {
                            let (_, pkt) = in_flight.pop_front().unwrap();
                            let to = *c_drain.lock().unwrap();
                            if let Some(to) = to {
                                let _ = f_drain.send_to(&pkt, to).await;
                            }
                        } else {
                            break;
                        }
                    }
                    let has_queued = !q_drain.lock().unwrap().0.is_empty();
                    let next_flight = in_flight.front().map(|(d, _)| *d);
                    let wake = match (has_queued, next_flight) {
                        (true, Some(f)) => Some(next_free.min(f)),
                        (true, None) => Some(next_free),
                        (false, Some(f)) => Some(f),
                        (false, None) => None,
                    };
                    if let Some(wake) = wake {
                        let wait = wake.saturating_duration_since(Instant::now());
                        if wait.is_zero() {
                            tokio::task::yield_now().await;
                        } else {
                            tokio::select! {
                                _ = tokio::time::sleep(wait) => {}
                                _ = n_drain.notified() => {}
                            }
                        }
                    } else {
                        n_drain.notified().await;
                    }
                }
            });

            while let Ok(n) = b2.recv(&mut buf).await {
                if rng.permille_hit(profile.loss_permille) {
                    continue;
                }
                let mut guard = queue.lock().unwrap();
                if guard.1 + n <= profile.router_queue_bytes {
                    guard.1 += n;
                    guard.0.push_back((Instant::now(), buf[..n].to_vec()));
                    drop(guard);
                    notify.notify_one();
                }
                // Otherwise router tail-drops the packet!
            }
            drainer.abort();
        });

        Self { addr, tasks: vec![t1, t2] }
    }
}

/// How long one jitter value holds on the shaped link.
const JITTER_SPELL: Duration = Duration::from_millis(20);

/// Smallest synthetic keyframe, whatever the target rate.
const KEYFRAME_FLOOR: usize = 60_000;

/// Realistic adaptive-bitrate synthetic backend: frame sizes scale with `control.bitrate_bps`
/// (defaulting to 30 Mbit/s when `0`, matching Linux/Mac hosts), keyframes are ~5x inter-frame
/// size, and audio emits 80-byte frames every 10 ms.
struct AdaptiveBackend {
    last_target_bps: Arc<AtomicU32>,
}

impl MediaBackend for AdaptiveBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::Synthetic]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Synthetic]
    }

    fn start_video(&self, params: &VideoParams) -> ec_core::Result<VideoStream> {
        let (tx, rx) = mpsc::channel(4);
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let req = keyframe_request.clone();
        let control = params.control.clone();
        let fps = u32::from(params.fps.max(1));
        let last_bps = self.last_target_bps.clone();
        let task = tokio::spawn(async move {
            let mut seed = 0u32;
            let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // Stay on the source display clock even when a timer wakes late.
                tick.tick().await;
                if control.paused.load(Ordering::SeqCst) {
                    continue;
                }
                let raw_bps = control.bitrate_bps.load(Ordering::Relaxed);
                last_bps.store(raw_bps, Ordering::Relaxed);
                let bps = if raw_bps == 0 { 30_000_000u64 } else { u64::from(raw_bps) };
                let key = req.swap(false, Ordering::SeqCst);
                let inter_bytes = (bps / (8 * u64::from(fps))).clamp(800, 120_000) as usize;
                // A real HEVC IDR of a desktop does not shrink with the rate the way inter frames
                // do: never below KEYFRAME_FLOOR.
                // Every 30th inter frame is a scroll or a scene change: four times the rest.
                let len = if key {
                    (inter_bytes * 6).clamp(KEYFRAME_FLOOR, 420_000)
                } else if seed % 30 == 29 {
                    inter_bytes * 4
                } else {
                    inter_bytes
                };
                let frame = EncodedFrame {
                    data: Bytes::from(synthetic_frame(seed, len)),
                    keyframe: key,
                    pts_us: now_us(),
                };
                seed = seed.wrapping_add(1);
                match tx.try_send(frame) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        req.store(true, Ordering::SeqCst);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
        struct Abort(tokio::task::AbortHandle);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        Ok(VideoStream {
            frames: rx,
            keyframe_request,
            guard: Box::new(Abort(task.abort_handle())),
            cursor: None,
        })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut seed = 0u32;
            loop {
                tick.tick().await;
                let frame = EncodedFrame {
                    data: Bytes::from(synthetic_frame(seed, 80)),
                    keyframe: true,
                    pts_us: now_us(),
                };
                seed = seed.wrapping_add(1);
                match tx.try_send(frame) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
        struct Abort(tokio::task::AbortHandle);
        impl Drop for Abort {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        Ok(AudioStream { frames: rx, guard: Box::new(Abort(task.abort_handle())) })
    }
}

struct Metrics {
    first_picture: Option<Duration>,
    resume_picture: Option<Duration>,
    delivered_fps: f64,
    p95_gap_ms: f64,
    max_gap_ms: f64,
    p50_lat_ms: f64,
    p95_lat_ms: f64,
    frames_lost_events: u32,
    keyframes_rx: u32,
    audio_rx: u32,
    audio_max_gap_ms: f64,
    final_target_mbps: f64,
    goodput_mbps: f64,
}

fn quantile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

async fn run_profile(profile: LinkProfile, secs: u64, fps: u16) -> Metrics {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let client_id = Arc::new(Identity::generate("laptop").unwrap());
    let trust = TrustStore::new();
    trust.add(client_id.fingerprint, "laptop");
    let last_target_bps = Arc::new(AtomicU32::new(0));
    let mut cfg = HostConfig::synthetic(
        vec![DisplayInfo {
            id: 0,
            name: "main".into(),
            width: 1920,
            height: 1080,
            refresh_hz: fps,
            is_virtual: false,
        }],
        dir.path().join("in"),
    );
    cfg.backend = Arc::new(AdaptiveBackend { last_target_bps: last_target_bps.clone() });
    let (host, _host_events) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let _proxy = ShapedProxy::start(host.local_addr(), profile).await;
    let client_cfg = ClientConfig {
        role: Role::Station,
        host_addr: _proxy.addr,
        host_fingerprint: host.fingerprint(),
        subscribe: vec![Subscribe {
            display_id: 0,
            codec: Codec::Synthetic,
            max_fps: fps,
            fec_percent: 20,
            mirror: false,
        }],
        activate: true,
        incoming_dir: dir.path().join("client-in"),
        reconnect: true,
        device: None,
    };
    let launched = Instant::now();
    let mut first_picture = None;
    let mut seen = |ev: &ClientEvent| {
        if let ClientEvent::Frame { keyframe: true, received_at, .. } = ev {
            first_picture.get_or_insert(received_at.saturating_duration_since(launched));
        }
    };
    let (client, mut events) = Client::start(client_id, client_cfg);
    wait_for(&mut events, 10, "subscribe ok", |e| {
        seen(e);
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;

    // Warm-up 1.5 s so bitrate adaptation settles, then measure `secs` seconds.
    let warmup_end = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < warmup_end {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(50), events.recv()).await {
            seen(&ev);
        }
    }

    let start = Instant::now();
    let deadline = start + Duration::from_secs(secs);
    let mut last_frame_at: Option<Instant> = None;
    let mut last_audio_at: Option<Instant> = None;
    let mut gaps_ms = Vec::new();
    let mut lats_ms = Vec::new();
    let mut frames_rx = 0u32;
    let mut keyframes_rx = 0u32;
    let mut frames_lost_events = 0u32;
    let mut audio_rx = 0u32;
    let mut audio_max_gap_ms = 0.0f64;
    let mut frame_bytes = 0u64;

    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem.min(Duration::from_millis(100)), events.recv()).await {
            Ok(Some(frame @ ClientEvent::Frame { keyframe, latency_us, received_at, bytes, .. })) => {
                seen(&frame);
                frames_rx += 1;
                frame_bytes += bytes as u64;
                keyframes_rx += u32::from(keyframe);
                lats_ms.push(latency_us as f64 / 1000.0);
                if let Some(prev) = last_frame_at.replace(received_at) {
                    gaps_ms.push(received_at.saturating_duration_since(prev).as_secs_f64() * 1000.0);
                }
            }
            Ok(Some(ClientEvent::FramesLost { .. })) => {
                frames_lost_events += 1;
            }
            Ok(Some(ClientEvent::Audio { .. })) => {
                let now = Instant::now();
                audio_rx += 1;
                if let Some(prev) = last_audio_at.replace(now) {
                    let g = now.saturating_duration_since(prev).as_secs_f64() * 1000.0;
                    if g > audio_max_gap_ms {
                        audio_max_gap_ms = g;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {}
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let final_bps = last_target_bps.load(Ordering::Relaxed);
    // Stop delivery, then measure the return to an existing session.
    // Wait for a control round trip first so queued frames cannot count as a resume.
    let resume_picture = tokio::time::timeout(Duration::from_secs(8), async {
        client.activate(false);
        client.ping(1);
        while !matches!(events.recv().await?, ClientEvent::Pong { seq: 1, .. }) {}
        let resumed = Instant::now();
        client.activate(true);
        while let Some(ev) = events.recv().await {
            if let ClientEvent::Frame { keyframe: true, latency_us, received_at, .. } = ev {
                // Both endpoints share the monotonic clock in this benchmark.
                if u128::from(latency_us) <= resumed.elapsed().as_micros() {
                    return Some(received_at.saturating_duration_since(resumed));
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    client.stop().await;
    host.shutdown().await;
    Metrics {
        first_picture,
        resume_picture,
        delivered_fps: f64::from(frames_rx) / elapsed,
        p95_gap_ms: quantile(&mut gaps_ms, 0.95),
        max_gap_ms: quantile(&mut gaps_ms, 1.0),
        p50_lat_ms: quantile(&mut lats_ms, 0.50),
        p95_lat_ms: quantile(&mut lats_ms, 0.95),
        frames_lost_events,
        keyframes_rx,
        audio_rx,
        audio_max_gap_ms,
        final_target_mbps: f64::from(final_bps) / 1e6,
        goodput_mbps: frame_bytes as f64 * 8.0 / elapsed / 1e6,
    }
}

#[tokio::test]
#[ignore = "benchmark harness: run explicitly with --ignored --nocapture"]
async fn bad_network_benchmark() {
    let profile = |name, kbit: u64, rtt_ms: u64, jitter_ms, loss_permille, queue_kb: usize| LinkProfile {
        name,
        bandwidth_bps: kbit * 1000,
        one_way_delay: Duration::from_millis(rtt_ms) / 2,
        jitter_ms,
        loss_permille,
        router_queue_bytes: queue_kb * 1024,
    };
    let profiles = [
        profile("LAN (1ms, 0% loss, 100Mbps)", 100_000, 1, 0, 0, 2048),
        profile("Broadband (100ms RTT, 2ms jit, 0% loss, 100Mbps)", 100_000, 100, 2, 0, 2048),
        profile("Home Wi-Fi (6ms RTT, 8ms jit, 0.5% loss, 40Mbps)", 40_000, 6, 8, 5, 512),
        // What the laptop measured to the Mac over a phone hotspot (2026-12-03): 19 ms at
        // best, 69 on average, 178 at worst idle; loaded, seconds of buffer.
        profile("Hotspot (40ms RTT, 80ms jit, 0.2% loss, 8Mbps, 4MB buf)", 8_000, 40, 80, 2, 4096),
        profile("Laptop WAN (50ms RTT, 20ms jit, 1% loss, 8Mbps)", 8_000, 50, 20, 10, 250),
        profile("Bad Wi-Fi (80ms RTT, 30ms jit, 5% loss, 2.5Mbps)", 2_500, 80, 30, 50, 128),
        profile("Brutal 4G (120ms RTT, 40ms jit, 10% loss, 1Mbps)", 1_000, 120, 40, 100, 64),
    ];
    eprintln!(
        "\n{:<52} | {:>6} | {:>8} | {:>8} | {:>7} | {:>7} | {:>4} | {:>3} | {:>5} | {:>8} | {:>6} | {:>6} | {:>7} | {:>7}",
        "Profile",
        "FPS",
        "p95_gap",
        "max_gap",
        "p50_lat",
        "p95_lat",
        "lost",
        "key",
        "audio",
        "aud_gap",
        "enc",
        "good",
        "cold_ms",
        "warm_ms"
    );
    eprintln!("{}", "-".repeat(169));
    let only = std::env::var("EC_PROFILE").ok();
    let fps = std::env::var("EC_BENCH_FPS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    assert!((1..=240).contains(&fps), "EC_BENCH_FPS must be between 1 and 240");
    for p in profiles {
        if only.as_deref().is_some_and(|o| !p.name.contains(o)) {
            continue;
        }
        let secs = std::env::var("EC_BENCH_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        let m = run_profile(p, secs, fps).await;
        let ms = |d: Option<Duration>| d.map(|v| v.as_millis().to_string()).unwrap_or_else(|| "-".into());
        eprintln!(
            "{:<52} | {:>6.1} | {:>6.1}ms | {:>6.1}ms | {:>5.1}ms | {:>5.1}ms | {:>4} | {:>3} | {:>5} | {:>6.1}ms | {:>6.2} | {:>6.2} | {:>7} | {:>7}",
            p.name,
            m.delivered_fps,
            m.p95_gap_ms,
            m.max_gap_ms,
            m.p50_lat_ms,
            m.p95_lat_ms,
            m.frames_lost_events,
            m.keyframes_rx,
            m.audio_rx,
            m.audio_max_gap_ms,
            m.final_target_mbps,
            m.goodput_mbps,
            ms(m.first_picture),
            ms(m.resume_picture),
        );
    }
}
