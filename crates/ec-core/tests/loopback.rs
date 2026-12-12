//! Loopback tests for piece 2: one host with two simulated displays, a station
//! and an extender connected at once, pairing, input routing, clipboard,
//! reconnects. Everything binds to 127.0.0.1.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use common::*;
use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::host::{Host, HostConfig, HostEvent};
use ec_core::identity::Identity;
use ec_core::media::{
    AudioStream, CursorUpdate, EncodedFrame, InputSink, MediaBackend, StreamControl, VideoParams, VideoStream,
};
use ec_core::pairing::{MAX_ATTEMPTS, pair_with_host};
use ec_core::proto::input::{Input, InputEvent, KeyAction, MouseButton};
use ec_core::proto::msg::{
    Assignment, AudioCodec, Codec, DeviceEntry, DeviceInfo, ErrorCode, ErrorMsg, FileEntry, Hello, Message,
    Role as WireRole, Setup, SetupAction, SubscribeResult, TransferKind, os_code, product_code,
};
use ec_core::proto::{MAX_DATAGRAM, PROTOCOL_MAJOR, PROTOCOL_MINOR};
use ec_core::tls::Policy;
use ec_core::transfer::{Outgoing, Source};
use ec_core::transport;
use ec_core::trust::TrustStore;
use ec_core::wire::{read_known, write_msg};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::{self, UnboundedReceiver};

fn key(code: u16) -> Input {
    Input::Key { key_code: code, action: KeyAction::Down, modifiers: 0 }
}

struct RecordingInput(mpsc::UnboundedSender<InputEvent>);

impl InputSink for RecordingInput {
    fn inject(&self, ev: &InputEvent) {
        let _ = self.0.send(ev.clone());
    }
}

#[tokio::test]
async fn held_input_is_released_when_replaced_and_on_network_drop() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, mut injected) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.input = Some(Arc::new(RecordingInput(tx)));
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let proxy = Proxy::start(host.local_addr()).await;
    let mut cfg =
        client_cfg(Role::Station, proxy.addr, host.fingerprint(), vec![sub(1, 30)], false, dir.path());
    cfg.reconnect = false;
    let (old, mut old_events) = start_client(&station, cfg.clone());
    wait_for(&mut old_events, 5, "old subscription", subscribed_display_one).await;

    let button = |pressed| Input::MouseButton { button: MouseButton::Right, pressed };
    let key_up = |key_code| Input::Key { key_code, action: KeyAction::Up, modifiers: 0 };
    old.send_input(1, key(65));
    old.send_input(1, button(true));
    expect_injected(&mut injected, key(65)).await;
    expect_injected(&mut injected, button(true)).await;

    // Use a different socket so the proxy continues to route old QUIC packets
    // to the original client until the replacement arrives.
    let replacement_proxy = Proxy::start(host.local_addr()).await;
    cfg.host_addr = replacement_proxy.addr;
    let (replacement, mut replacement_events) = start_client(&station, cfg);
    wait_for(&mut replacement_events, 5, "new subscription", subscribed_display_one).await;
    expect_injected(&mut injected, key_up(65)).await;
    expect_injected(&mut injected, button(false)).await;
    replacement.send_input(1, key(66));
    replacement.send_input(1, button(true));
    expect_injected(&mut injected, key(66)).await;
    expect_injected(&mut injected, button(true)).await;

    replacement_proxy.cut.store(true, Ordering::SeqCst);
    expect_injected(&mut injected, key_up(66)).await;
    expect_injected(&mut injected, button(false)).await;
    assert!(injected.try_recv().is_err());
    old.stop().await;
    replacement.stop().await;
    host.shutdown().await;
}

fn subscribed_display_one(event: &ClientEvent) -> Option<()> {
    matches!(event, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 1 })).then_some(())
}

async fn expect_injected(injected: &mut mpsc::UnboundedReceiver<InputEvent>, input: Input) {
    let ev = tokio::time::timeout(Duration::from_secs(10), injected.recv()).await.unwrap().unwrap();
    assert_eq!((ev.display_id, ev.input), (1, input));
}

struct TestMedia {
    stopped: mpsc::UnboundedSender<()>,
}

struct CaptureGuard {
    _frames: mpsc::Sender<EncodedFrame>,
    stopped: mpsc::UnboundedSender<()>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        let _ = self.stopped.send(());
    }
}

impl MediaBackend for TestMedia {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Opus]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        if p.display.id == 1 {
            return Err(ec_core::Error::Protocol("test display unavailable".into()));
        }
        assert_eq!((p.codec, p.fps), (Codec::H264, 60));
        // The station's VideoLimits for display 0 reach the backend with the subscription.
        assert_eq!(p.limits, Some(LIMITS));
        let (tx, frames) = mpsc::channel(4);
        tx.try_send(encoded(b"opaque video")).unwrap();
        Ok(VideoStream {
            frames,
            keyframe_request: Arc::default(),
            guard: Box::new(CaptureGuard { _frames: tx, stopped: self.stopped.clone() }),
            cursor: None,
        })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        let (tx, frames) = mpsc::channel(4);
        tx.try_send(encoded(b"opaque audio")).unwrap();
        Ok(AudioStream { frames, guard: Box::new(tx) })
    }
}

const LIMITS: ec_core::proto::msg::VideoLimits =
    ec_core::proto::msg::VideoLimits { display_id: 0, max_width: 1920, max_height: 1080, max_kbps: 8_000 };

fn encoded(data: &'static [u8]) -> EncodedFrame {
    EncodedFrame { data: Bytes::from_static(data), keyframe: true, pts_us: ec_core::clock::now_us() }
}

struct ControlledStream {
    control: StreamControl,
    request: Arc<AtomicBool>,
    frames: mpsc::Sender<EncodedFrame>,
}

struct ControlledVideo(mpsc::UnboundedSender<ControlledStream>);

impl MediaBackend for ControlledVideo {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        let (tx, frames) = mpsc::channel(4);
        let keyframe_request: Arc<AtomicBool> = Arc::default();
        self.0
            .send(ControlledStream {
                control: p.control.clone(),
                request: keyframe_request.clone(),
                frames: tx,
            })
            .unwrap();
        Ok(VideoStream { frames, keyframe_request, guard: Box::new(()), cursor: None })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        Err(ec_core::Error::Protocol("no audio in this test".into()))
    }
}

#[tokio::test]
async fn unwatched_video_is_dropped_and_resumes_with_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, mut streams) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(ControlledVideo(tx));
    let (host, mut host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust.clone(), LOOPBACK.parse().unwrap())
            .unwrap();
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let (client, mut events) = start_client(
        &station,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![video], false, dir.path()),
    );
    let ControlledStream { control, request, frames } =
        tokio::time::timeout(Duration::from_secs(5), streams.recv()).await.unwrap().unwrap();
    wait_for(&mut events, 5, "subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    // A station that does not show this host yet starts it paused.
    assert!(control.paused.load(Ordering::SeqCst), "a station's unshown host must start paused");
    client.activate(true);
    wait_for(&mut host_events, 5, "first activation", |e| {
        matches!(e, HostEvent::Activated { .. }).then_some(())
    })
    .await;
    assert!(!control.paused.load(Ordering::SeqCst));
    request.store(false, Ordering::SeqCst);

    client.activate(false);
    client.ping(1);
    wait_for(&mut events, 5, "pong after deactivation", |e| {
        matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())
    })
    .await;
    assert!(control.paused.load(Ordering::SeqCst));
    // This backend ignores pause and produces a frame anyway.
    let stale = encoded(b"encoded while paused");
    frames.send(stale.clone()).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), async {
            while let Some(event) = events.recv().await {
                if matches!(event, ClientEvent::Frame { .. }) {
                    return;
                }
            }
        })
        .await
        .is_err(),
        "an unwatched client received a frame"
    );

    client.activate(true);
    wait_for(&mut host_events, 5, "activation", |e| matches!(e, HostEvent::Activated { .. }).then_some(()))
        .await;
    assert!(!control.paused.load(Ordering::SeqCst));
    assert!(request.swap(false, Ordering::SeqCst));
    frames.send(stale).await.unwrap();
    frames.send(EncodedFrame { keyframe: false, ..encoded(b"inter frame") }).await.unwrap();
    frames.send(encoded(b"fresh keyframe")).await.unwrap();
    let (keyframe, data) = wait_for(&mut events, 5, "first resumed frame", |e| match e {
        ClientEvent::Frame { keyframe, data, .. } => Some((*keyframe, data.clone())),
        _ => None,
    })
    .await;
    assert!(keyframe);
    assert_eq!(data.as_ref(), b"fresh keyframe");
    client.stop().await;
    host.shutdown().await;
}

/// A keyframe bigger than the old 1 MiB datagram queue (a busy 1440p screen at a high rate)
/// is sent whole, and the inter frames after it follow without another keyframe.
#[tokio::test]
async fn a_keyframe_over_one_mebibyte_is_delivered() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, mut streams) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(ControlledVideo(tx));
    let (host, _host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let (client, mut events) = start_client(
        &station,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![video], true, dir.path()),
    );
    let ControlledStream { control, request, frames } =
        tokio::time::timeout(Duration::from_secs(5), streams.recv()).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while control.paused.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the station watches the host");
    // 1.3 MB of incompressible bytes: about 1.6 MB of datagrams with 20% parity.
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let big: Vec<u8> = (0..1_300_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let big = Bytes::from(big);
    request.store(false, Ordering::SeqCst);
    frames
        .send(EncodedFrame { data: big.clone(), keyframe: true, pts_us: ec_core::clock::now_us() })
        .await
        .unwrap();
    for _ in 0..3 {
        frames
            .send(EncodedFrame { keyframe: false, ..encoded(b"inter frame after the big keyframe") })
            .await
            .unwrap();
    }
    let data = wait_for(&mut events, 5, "the big keyframe", |e| match e {
        ClientEvent::Frame { keyframe: true, intact: true, data, .. } if data.len() == big.len() => {
            Some(data.clone())
        }
        _ => None,
    })
    .await;
    assert!(data == big, "the keyframe arrived changed");
    for n in 0..3 {
        let keyframe = wait_for(&mut events, 5, "an inter frame", |e| match e {
            ClientEvent::Frame { keyframe, .. } => Some(*keyframe),
            _ => None,
        })
        .await;
        assert!(!keyframe, "frame {n} after the big keyframe");
    }
    assert!(!request.load(Ordering::SeqCst), "the host asked for another keyframe");
    client.stop().await;
    host.shutdown().await;
}

/// Waits until `want` shows up among the recorded `on_watched` calls from index `from` on
/// and returns the index after it. A client that resubscribes quickly cannot hide a call.
async fn watched_settles(
    calls: &Arc<std::sync::Mutex<Vec<bool>>>,
    from: usize,
    want: bool,
    what: &str,
) -> usize {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(at) = calls.lock().unwrap()[from..].iter().position(|w| *w == want) {
            return from + at + 1;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_watched_signal_follows_activate_deactivate_and_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let recorder = calls.clone();
    cfg.on_watched = Some(Arc::new(move |watched| recorder.lock().unwrap().push(watched)));
    let (host, mut host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust.clone(), LOOPBACK.parse().unwrap())
            .unwrap();
    assert_eq!(*calls.lock().unwrap(), [false], "the host reports false once at start");

    let (client, mut events) = start_client(
        &station,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 60)], false, dir.path()),
    );
    wait_for(&mut events, 5, "subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    // A station that does not show this host does not watch it, whatever it subscribed to.
    client.ping(1);
    wait_for(&mut events, 5, "pong", |e| matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())).await;
    assert_eq!(*calls.lock().unwrap(), [false], "a subscribed but unshown host is not watched");

    client.activate(true);
    wait_for(&mut host_events, 5, "activation", |e| matches!(e, HostEvent::Activated { .. }).then_some(()))
        .await;
    let seen = watched_settles(&calls, 1, true, "watched after Activate").await;

    client.activate(false);
    let seen = watched_settles(&calls, seen, false, "unwatched after Deactivate").await;

    client.activate(true);
    let seen = watched_settles(&calls, seen, true, "watched again").await;

    client.stop().await;
    watched_settles(&calls, seen, false, "unwatched after the station left").await;
    host.shutdown().await;
    let calls = calls.lock().unwrap();
    assert!(calls.windows(2).all(|pair| pair[0] != pair[1]), "only changes are reported: {calls:?}");
}

#[tokio::test]
async fn the_watched_signal_drops_when_the_stream_ends_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (tx, mut streams) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(ControlledVideo(tx));
    let recorder = calls.clone();
    cfg.on_watched = Some(Arc::new(move |watched| recorder.lock().unwrap().push(watched)));
    let (host, _host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let (client, mut events) = start_client(
        &station,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![video], true, dir.path()),
    );
    let stream = tokio::time::timeout(Duration::from_secs(5), streams.recv()).await.unwrap().unwrap();
    wait_for(&mut events, 5, "subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    let seen = watched_settles(&calls, 1, true, "watched while streaming").await;

    // The capture ends: its frame channel closes and the host drops the stream.
    drop(stream);
    watched_settles(&calls, seen, false, "unwatched after the stream ended").await;
    client.stop().await;
    host.shutdown().await;
}

/// Reports the side every video start was asked for.
struct SideProbe(mpsc::UnboundedSender<ec_core::proto::msg::Side>);

impl MediaBackend for SideProbe {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        self.0.send(p.side).unwrap();
        let (tx, frames) = mpsc::channel(4);
        Ok(VideoStream { frames, keyframe_request: Arc::default(), guard: Box::new(tx), cursor: None })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        Err(ec_core::Error::Protocol("no audio in this test".into()))
    }
}

#[tokio::test]
async fn the_display_side_reaches_the_backend_and_defaults_to_right() {
    use ec_core::proto::msg::{DisplaySide, Side};
    let dir = tempfile::tempdir().unwrap();
    let extender = Arc::new(Identity::generate("extender").unwrap());
    let trust = TrustStore::new();
    trust.add(extender.fingerprint, "extender");
    let (tx, mut sides) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(SideProbe(tx));
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let config = || {
        client_cfg(
            Role::Extender,
            host.local_addr(),
            host.fingerprint(),
            vec![video.clone()],
            false,
            dir.path(),
        )
    };
    let (client, _ev) = ec_core::client::Client::start_with_sides(
        extender.clone(),
        config(),
        [],
        [DisplaySide { display_id: 0, side: Side::Left }],
    );
    let side = tokio::time::timeout(Duration::from_secs(5), sides.recv()).await.unwrap();
    assert_eq!(side, Some(Side::Left));
    client.stop().await;

    let (client, _ev) = ec_core::client::Client::start_with_limits(extender.clone(), config(), []);
    let side = tokio::time::timeout(Duration::from_secs(5), sides.recv()).await.unwrap();
    assert_eq!(side, Some(Side::Right));
    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn an_extender_that_reconnects_for_a_new_side_gets_its_display_on_that_side() {
    use ec_core::proto::msg::{DisplaySide, Side};
    let dir = tempfile::tempdir().unwrap();
    let extender = Arc::new(Identity::generate("extender").unwrap());
    let trust = TrustStore::new();
    trust.add(extender.fingerprint, "extender");
    let (tx, mut sides) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(SideProbe(tx));
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let config = || {
        client_cfg(
            Role::Extender,
            host.local_addr(),
            host.fingerprint(),
            vec![video.clone()],
            false,
            dir.path(),
        )
    };
    let start = |side| {
        ec_core::client::Client::start_with_sides(
            extender.clone(),
            config(),
            [],
            [DisplaySide { display_id: 0, side }],
        )
    };
    let (old, _old_events) = start(Side::Left);
    let side = tokio::time::timeout(Duration::from_secs(5), sides.recv()).await.unwrap();
    assert_eq!(side, Some(Side::Left));

    // As a station does on a side change: the old client is stopped without waiting for it,
    // and the new one, same identity, starts at once.
    let stopping = tokio::spawn(old.stop());
    let (new, mut events) = start(Side::Right);
    wait_for(&mut events, 5, "the new extender subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    let side = tokio::time::timeout(Duration::from_secs(5), sides.recv()).await.unwrap();
    assert_eq!(side, Some(Side::Right));
    stopping.await.unwrap();
    new.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn platform_backend_advertises_codecs_and_delivers_encoded_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (stopped, mut capture) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(TestMedia { stopped });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let mut video = sub(0, 120);
    video.codec = Codec::H264;
    let unavailable = ec_core::proto::msg::Subscribe { display_id: 1, ..video.clone() };
    let (client, mut events) = ec_core::client::Client::start_with_limits(
        station.clone(),
        client_cfg(
            Role::Station,
            host.local_addr(),
            host.fingerprint(),
            vec![video, unavailable, sub(1, 60)],
            true,
            dir.path(),
        ),
        [LIMITS],
    );
    let (mut capabilities, mut video, mut audio, mut refused) = (false, false, false, Vec::new());
    wait_for(&mut events, 5, "capabilities, payloads and refusals", |e| {
        match e {
            ClientEvent::Capabilities(caps) => {
                assert_eq!(caps.video_codecs, [Codec::H264]);
                assert_eq!(caps.audio_codecs, [AudioCodec::Opus]);
                capabilities = true;
            }
            ClientEvent::Frame { display_id: 0, intact, data, .. } => {
                assert!(*intact);
                assert_eq!(data.as_ref(), b"opaque video");
                video = true;
            }
            ClientEvent::Audio { data, .. } => {
                assert_eq!(data.as_ref(), b"opaque audio");
                audio = true;
            }
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 1, reason }) => {
                refused.push(reason.clone());
            }
            _ => {}
        }
        let both = ["codec not available on this host", "protocol: test display unavailable"]
            .iter()
            .all(|reason| refused.iter().any(|got| got == reason));
        (capabilities && video && audio && both).then_some(())
    })
    .await;
    // The Activate repeats the refusal of what the station still wants, so one may come twice.
    assert_eq!(host.assignment(1), None);
    assert!(capture.try_recv().is_err());
    client.stop().await;
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), capture.recv()).await.unwrap(), Some(()));
    host.shutdown().await;
}

#[tokio::test]
async fn pairing_finishes_promptly_after_a_slow_first_reply() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::generate("host").unwrap();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, mut events) = Host::start(cfg, id, TrustStore::new(), LOOPBACK.parse().unwrap()).unwrap();
    let proxy = Proxy::with_cold_start(host.local_addr(), Duration::from_millis(450)).await;
    let pin = host.open_pairing(Duration::from_secs(30));
    let station = Identity::generate("station").unwrap();
    let paired =
        tokio::spawn(async move { pair_with_host(&station, &TrustStore::new(), proxy.addr, &pin).await });
    wait_for(&mut events, 6, "paired", |e| matches!(e, HostEvent::Paired { .. }).then_some(())).await;
    // Measure after the handshake. A high initial RTT can make QUIC retain
    // a closed connection for seconds even though the result has arrived.
    let (fp, _) = tokio::time::timeout(Duration::from_secs(1), paired)
        .await
        .expect("waiting for transport cleanup after pairing")
        .unwrap()
        .unwrap();
    assert_eq!(fp, host.fingerprint());
    host.shutdown().await;
}

#[tokio::test]
async fn pairing_with_pin_then_session() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("test-host").unwrap();
    let host_fp = host_id.fingerprint;
    let host_trust = TrustStore::new();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, mut hev) = Host::start(cfg, host_id, host_trust.clone(), LOOPBACK.parse().unwrap()).unwrap();

    let station = Arc::new(Identity::generate("pc").unwrap());
    let station_trust = TrustStore::new();
    let pin = host.open_pairing(Duration::from_secs(60));
    let (fp, name) = pair_with_host(&station, &station_trust, host.local_addr(), &pin).await.unwrap();
    assert_eq!(fp, host_fp);
    assert_eq!(name, "test-host");
    assert!(station_trust.contains(&host_fp));
    assert!(host_trust.contains(&station.fingerprint));
    assert!(!host.pairing_open(), "window closes after one successful pairing");
    wait_for(&mut hev, 5, "Paired", |e| matches!(e, HostEvent::Paired { .. }).then_some(())).await;

    // Now a normal pinned session works.
    let cfg = client_cfg(Role::Station, host.local_addr(), host_fp, vec![sub(0, 30)], true, dir.path());
    let (client, mut cev) = start_client(&station, cfg);
    wait_for(&mut cev, 5, "Connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    wait_for(&mut cev, 5, "frame", |e| matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(()))
        .await;
    // A station switching back to this session can ask for a fresh random-access frame.
    client.request_keyframe(0);
    wait_for(&mut hev, 5, "station keyframe request", |e| {
        matches!(e, HostEvent::KeyframeRequested { display_id: 0, .. }).then_some(())
    })
    .await;
    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn wrong_pin_is_refused_and_attempts_are_limited() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let host_trust = TrustStore::new();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, _hev) = Host::start(cfg, host_id, host_trust.clone(), LOOPBACK.parse().unwrap()).unwrap();
    let pin = host.open_pairing(Duration::from_secs(60));
    let wrong = if pin == "000000" { "000001" } else { "000000" };
    let dev = Identity::generate("attacker").unwrap();
    let dev_trust = TrustStore::new();
    for i in 0..MAX_ATTEMPTS {
        let r = pair_with_host(&dev, &dev_trust, host.local_addr(), wrong).await;
        assert!(r.is_err(), "attempt {i} with a wrong PIN must fail");
    }
    assert!(host_trust.is_empty() && dev_trust.is_empty());
    assert!(!host.pairing_open(), "window closes after {MAX_ATTEMPTS} wrong attempts");
    // Even the right PIN fails now: the host refuses unknown devices at the handshake.
    assert!(pair_with_host(&dev, &dev_trust, host.local_addr(), &pin).await.is_err());
    host.shutdown().await;
}

#[tokio::test]
async fn unknown_or_impostor_devices_are_refused_at_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();

    let ep = transport::client_endpoint(addr).unwrap();
    // In TLS 1.3 the client finishes before the server checks the client
    // certificate, so a refused client may see `connect` succeed and then
    // the host closes the connection at once. Either way: refused.
    async fn refused(r: ec_core::Result<quinn::Connection>) -> bool {
        match r {
            Err(_) => true,
            Ok(c) => tokio::time::timeout(Duration::from_secs(3), c.closed()).await.is_ok(),
        }
    }

    // 1. A device the host never paired with.
    let stranger = Identity::generate("stranger").unwrap();
    assert!(refused(transport::connect(&ep, &stranger, Policy::Exactly(host_fp), addr).await).await);

    // 2. A device that copies the station's (public) certificate but not its key.
    let other_key = Identity::generate("x").unwrap().key_pkcs8();
    let impostor = Identity::from_parts("impostor", rig.station_id.cert(), other_key);
    assert_eq!(impostor.fingerprint, rig.station_id.fingerprint);
    let r = transport::connect(&ep, &impostor, Policy::Exactly(host_fp), addr).await;
    assert!(refused(r).await, "pinned certificate without its private key must fail");

    // 3. The station refuses a host whose fingerprint is not the pinned one.
    let r = transport::connect(&ep, &rig.station_id, Policy::Exactly([9; 32]), addr).await;
    assert!(r.is_err(), "client must refuse an unpinned host");

    // 4. The real station gets in and stays connected.
    let conn = transport::connect(&ep, &rig.station_id, Policy::Exactly(host_fp), addr).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(500), conn.closed()).await.is_err());
    conn.close(0u32.into(), b"");
    // The host never opened a session for the refused devices.
    let evs = drain(&mut rig.host_events);
    assert!(!evs.iter().any(|e| matches!(e, HostEvent::ClientConnected { .. } | HostEvent::Paired { .. })));
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_client_the_host_does_not_trust_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let stranger = Arc::new(Identity::generate("stranger").unwrap());
    let cfg = client_cfg(
        Role::Station,
        rig.host.local_addr(),
        rig.host.fingerprint(),
        vec![sub(1, 30)],
        false,
        dir.path(),
    );
    let (_client, mut events) = start_client(&stranger, cfg);
    let reason = wait_for(&mut events, 5, "refusal", |e| match e {
        ClientEvent::Disconnected { reason } => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert!(ec_core::client::is_not_trusted(&reason), "{reason}");
}

#[tokio::test]
async fn datagram_budget_fits_tailscale_mtu() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let ep = transport::client_endpoint(addr).unwrap();
    let conn = transport::connect(&ep, &rig.station_id, Policy::Exactly(rig.host.fingerprint()), addr)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let max = conn.max_datagram_size().expect("datagrams enabled");
    // MTU discovery is off: loopback (MTU 64K) must not let datagrams grow past
    // what a 1200-byte QUIC packet carries, so the 1280-MTU Tailscale path works.
    assert!(max >= MAX_DATAGRAM, "budget {MAX_DATAGRAM} must fit, quinn allows {max}");
    assert!(max < 1200, "quinn allows {max}: MTU discovery must stay off");
    conn.close(0u32.into(), b"");
    rig.host.shutdown().await;
}

#[tokio::test]
async fn two_clients_two_displays_and_input_routing() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let st_fp = rig.station_id.fingerprint;
    let ex_fp = rig.extender_id.fingerprint;

    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("st")),
    );
    let (extender, mut eev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![sub(1, 30)], false, &dir.path().join("ex")),
    );

    // Each client gets intact frames of its own display only.
    for (rx, want) in [(&mut sev, 0u8), (&mut eev, 1u8)] {
        wait_for(rx, 5, "subscribe ok", |e| {
            matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id }) if *display_id == want)
                .then_some(())
        })
        .await;
        let mut keyframe_seen = false;
        for _ in 0..10 {
            let (d, intact, key) = wait_for(rx, 5, "frame", |e| match e {
                ClientEvent::Frame { display_id, intact, keyframe, .. } => {
                    Some((*display_id, *intact, *keyframe))
                }
                _ => None,
            })
            .await;
            assert_eq!(d, want, "frame for the wrong display");
            assert!(intact, "frame content corrupted");
            keyframe_seen |= key;
        }
        assert!(keyframe_seen, "stream starts with a keyframe");
    }
    assert_eq!(rig.host.assignment(0), Some(st_fp));
    assert_eq!(rig.host.assignment(1), Some(ex_fp));
    assert_eq!(rig.host.active_client(), Some(st_fp));

    // Input from each client reaches the right display.
    station.send_input(0, key(0x41));
    extender.send_input(1, Input::MouseButton { button: MouseButton::Left, pressed: true });
    let mut got = Vec::new();
    while got.len() < 2 {
        let (c, d) = wait_for(&mut rig.host_events, 5, "host input", |e| match e {
            HostEvent::Input { client, event, .. } => Some((*client, event.display_id)),
            _ => None,
        })
        .await;
        got.push((c, d));
    }
    got.sort_by_key(|x| x.1);
    assert_eq!(got, vec![(st_fp, 0), (ex_fp, 1)]);

    // A client cannot inject into a display it does not own.
    station.send_input(1, key(0x42));
    let (c, d) = wait_for(&mut rig.host_events, 5, "rejected input", |e| match e {
        HostEvent::InputRejected { client, display_id } => Some((*client, *display_id)),
        HostEvent::Input { .. } => panic!("input for a foreign display was accepted"),
        _ => None,
    })
    .await;
    assert_eq!((c, d), (st_fp, 1));
    wait_for(&mut sev, 5, "error to station", |e| match e {
        ClientEvent::HostError(err) if err.code == ErrorCode::NotSubscribed => Some(()),
        _ => None,
    })
    .await;

    station.stop().await;
    extender.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_setup_reaches_the_other_clients_and_the_host_event_but_not_the_sender() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let a_fp = rig.station_id.fingerprint;
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![], false, &dir.path().join("a")),
    );
    let (b, mut bev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![], false, &dir.path().join("b")),
    );
    for rx in [&mut aev, &mut bev] {
        wait_for(rx, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    }
    let mut seen = 0;
    while seen < 2 {
        wait_for(&mut rig.host_events, 5, "client connected", |e| {
            matches!(e, HostEvent::ClientConnected { .. }).then_some(())
        })
        .await;
        seen += 1;
    }

    let setup = Setup {
        issued_ms: 1_700_000_000_000,
        nonce: 42,
        label: "Only the tablet shows X".into(),
        assignments: vec![
            Assignment { device: "laptop".into(), action: SetupAction::Desktop },
            Assignment { device: "tablet".into(), action: SetupAction::View { host: [9; 32] } },
        ],
    };
    a.send_setup(setup.clone());
    let got = wait_for(&mut bev, 5, "setup at B", |e| match e {
        ClientEvent::Setup(s) => Some(s.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, setup);
    let (from, event) = wait_for(&mut rig.host_events, 5, "host setup event", |e| match e {
        HostEvent::Setup { client, setup } => Some((*client, setup.clone())),
        _ => None,
    })
    .await;
    assert_eq!((from, event), (a_fp, setup));

    // An invalid setup is answered with BadMessage and not forwarded. The error comes after
    // anything the host would have echoed to A, so seeing it first shows there was no echo.
    let mut bad = Setup { nonce: 43, ..got };
    bad.assignments[0].device = "Not Valid".into();
    a.send_setup(bad);
    wait_for(&mut aev, 5, "BadMessage at A", |e| match e {
        ClientEvent::HostError(err) if err.code == ErrorCode::BadMessage => Some(()),
        ClientEvent::Setup(_) => panic!("the sender got its own setup back"),
        _ => None,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    for e in drain(&mut bev) {
        assert!(!matches!(e, ClientEvent::Setup(_)), "an invalid setup was forwarded");
    }
    for e in drain(&mut aev) {
        assert!(!matches!(e, ClientEvent::Setup(_)), "the sender got its own setup back");
    }
    for e in drain(&mut rig.host_events) {
        assert!(!matches!(e, HostEvent::Setup { .. }), "an invalid setup was reported");
    }
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

fn sample_setup(nonce: u32) -> Setup {
    Setup {
        issued_ms: 1_700_000_000_000,
        nonce,
        label: "Only the tablet shows X".into(),
        assignments: vec![
            Assignment { device: "laptop".into(), action: SetupAction::Desktop },
            Assignment { device: "tablet".into(), action: SetupAction::View { host: [9; 32] } },
        ],
    }
}

/// A trusted peer made by hand at a chosen minor: Hello and Capabilities done.
struct RawPeer {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

async fn raw_peer(rig: &Rig, minor: u16) -> RawPeer {
    let id = Identity::generate("raw").unwrap();
    rig.host_trust.add(id.fingerprint, "raw");
    let addr = rig.host.local_addr();
    let ep = transport::client_endpoint(addr).unwrap();
    let conn = transport::connect(&ep, &id, Policy::Exactly(rig.host.fingerprint()), addr).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = Hello {
        proto_major: PROTOCOL_MAJOR,
        proto_minor: minor,
        role: WireRole::Extender,
        device_name: "raw".into(),
        software: "test".into(),
    };
    write_msg(&mut send, &Message::Hello(hello)).await.unwrap();
    let Some(Ok(Message::Hello(_))) = read_known(&mut recv).await.unwrap() else { panic!("host hello") };
    let Some(Ok(Message::Capabilities(_))) = read_known(&mut recv).await.unwrap() else {
        panic!("host capabilities")
    };
    let mut peer = RawPeer { conn, send, recv };
    // The host answers a ping only from its control loop, which starts after the session is
    // registered, so the peer is reachable for forwarding once the pong is back. Only the
    // live `Devices` list may come before it (a late peer must get no earlier setup).
    let first = peer.fence(0).await;
    assert!(
        first.iter().all(|m| matches!(m, Message::Devices(_))),
        "a new peer got messages other than Devices before its first pong"
    );
    assert_eq!(first.is_empty(), minor < 4, "Devices goes to minor 4 peers only");
    peer
}

impl RawPeer {
    /// Everything the host queued for this session before now: pings and waits for the pong,
    /// and returns the messages that came before it.
    async fn fence(&mut self, seq: u32) -> Vec<Message> {
        write_msg(&mut self.send, &Message::Ping { seq, ts_us: 0 }).await.unwrap();
        let mut seen = Vec::new();
        loop {
            let m = tokio::time::timeout(Duration::from_secs(5), read_known(&mut self.recv))
                .await
                .expect("pong in time")
                .unwrap()
                .expect("stream open")
                .expect("decodable");
            if matches!(m, Message::Pong { seq: s, .. } if s == seq) {
                return seen;
            }
            seen.push(m);
        }
    }
}

async fn connected_pair(
    rig: &mut Rig,
    dir: &std::path::Path,
) -> (Client, UnboundedReceiver<ClientEvent>, Client, UnboundedReceiver<ClientEvent>) {
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![], false, &dir.join("a")),
    );
    let (b, mut bev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![], false, &dir.join("b")),
    );
    for rx in [&mut aev, &mut bev] {
        wait_for(rx, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    }
    for _ in 0..2 {
        wait_for(&mut rig.host_events, 5, "client connected", |e| {
            matches!(e, HostEvent::ClientConnected { .. }).then_some(())
        })
        .await;
    }
    (a, aev, b, bev)
}

#[tokio::test]
async fn fast_edits_keep_other_displays_and_supersede_the_same_display() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let (a, _aev, b, mut bev) = connected_pair(&mut rig, dir.path()).await;
    let first = sample_setup(1);
    let mut laptop = sample_setup(2);
    laptop.assignments.truncate(1);
    let mut tablet = sample_setup(3);
    tablet.assignments.remove(0);
    let mut off = laptop.clone();
    off.nonce = 4;
    laptop.assignments[0].action = SetupAction::Mirror { host: [9; 32], follow: true };
    for setup in [&first, &laptop, &tablet, &off] {
        a.send_setup(setup.clone());
    }
    for expected in [first, tablet, off] {
        let got = wait_for(&mut bev, 5, "distinct display setup", |e| match e {
            ClientEvent::Setup(s) => Some(s.clone()),
            _ => None,
        })
        .await;
        assert_eq!(got, expected);
    }
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn setups_sent_too_soon_wait_and_the_newest_goes_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let (a, _aev, b, mut bev) = connected_pair(&mut rig, dir.path()).await;

    // Two setups 50 ms apart: the first goes at once, the second after the interval.
    a.send_setup(sample_setup(1));
    tokio::time::sleep(Duration::from_millis(50)).await;
    a.send_setup(sample_setup(2));
    let mut seen = Vec::new();
    while seen.last() != Some(&2) {
        let nonce = wait_for(&mut bev, 5, "setups", |e| match e {
            ClientEvent::Setup(s) => Some(s.nonce),
            _ => None,
        })
        .await;
        seen.push(nonce);
    }
    assert_eq!(seen, vec![1, 2]);

    // Three in a row inside one interval: the middle one is replaced by the newest.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drain(&mut bev);
    a.send_setup(sample_setup(3));
    tokio::time::sleep(Duration::from_millis(50)).await;
    a.send_setup(sample_setup(4));
    tokio::time::sleep(Duration::from_millis(50)).await;
    a.send_setup(sample_setup(5));
    let mut seen = Vec::new();
    while seen.last() != Some(&5) {
        let nonce = wait_for(&mut bev, 5, "setups", |e| match e {
            ClientEvent::Setup(s) => Some(s.nonce),
            _ => None,
        })
        .await;
        seen.push(nonce);
    }
    assert_eq!(seen, vec![3, 5]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!drain(&mut bev).iter().any(|e| matches!(e, ClientEvent::Setup(_))), "a replaced setup came");
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

/// The station on the host's own machine shares the host's identity: the host accepts it
/// without pairing, beside a tablet connected only to this host, and relays its setups.
#[tokio::test]
async fn the_station_on_the_hosts_own_machine_reaches_a_tablet_connected_only_here() {
    use ec_core::proto::msg::Side;
    let dir = tempfile::tempdir().unwrap();
    let id_dir = dir.path().join("identity");
    Identity::generate("box-a").unwrap().save(&id_dir).unwrap();
    let host_id = Identity::load(&id_dir).unwrap();
    let station_id = Arc::new(Identity::load(&id_dir).unwrap());
    let tablet_id = Arc::new(Identity::generate("tablet").unwrap());
    // The host trusts the tablet only: its own identity is never in its trust store.
    let trust = TrustStore::new();
    trust.add(tablet_id.fingerprint, "tablet");
    let cfg = HostConfig::synthetic(displays(), dir.path().join("host-incoming"));
    let (host, mut host_events) =
        Host::start(cfg, host_id, trust.clone(), LOOPBACK.parse().unwrap()).unwrap();
    let (addr, host_fp) = (host.local_addr(), host.fingerprint());
    assert_eq!(station_id.fingerprint, host_fp);

    let mut tablet_cfg = client_cfg(Role::Extender, addr, host_fp, vec![], false, &dir.path().join("t"));
    tablet_cfg.device = Some(info("tablet"));
    let (tablet, mut tev) = start_client(&tablet_id, tablet_cfg);
    wait_for(&mut tev, 5, "tablet connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(()))
        .await;
    // The station's link: no video, and its device info like any link.
    let mut station_cfg = client_cfg(Role::Station, addr, host_fp, vec![], false, &dir.path().join("s"));
    station_cfg.device = Some(info("box-a"));
    let (station, mut sev) = start_client(&station_id, station_cfg);
    wait_for(&mut sev, 5, "station connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(()))
        .await;
    let list = devices_until(&mut sev, "both in the station's list", |n| n.len() == 2).await;
    let mut got: Vec<_> = list.iter().map(|d| (d.info.name.as_str(), d.fingerprint)).collect();
    got.sort();
    assert_eq!(got, [("box-a", host_fp), ("tablet", tablet_id.fingerprint)]);
    // The tablet learns which station is on its host's machine.
    devices_until(&mut tev, "the station in the tablet's list", |n| n.iter().any(|x| x == "box-a")).await;
    assert!(!trust.contains(&host_fp), "the self link must not be written into the trust store");
    for e in drain(&mut host_events) {
        assert!(!matches!(e, HostEvent::Paired { .. } | HostEvent::PairingFailed { .. }), "{e:?}");
    }

    // Extend this machine: the setup names this host and reaches the tablet.
    let setup = Setup {
        issued_ms: 1_700_000_000_000,
        nonce: 7,
        label: "tablet extends".into(),
        assignments: vec![Assignment {
            device: "tablet".into(),
            action: SetupAction::Extend { host: host_fp, place: 2, follow: true, side: Some(Side::Right) },
        }],
    };
    station.send_setup(setup.clone());
    let got = wait_for(&mut tev, 5, "setup at the tablet", |e| match e {
        ClientEvent::Setup(s) => Some(s.clone()),
        ClientEvent::Disconnected { reason } => panic!("the tablet was dropped: {reason}"),
        _ => None,
    })
    .await;
    assert_eq!(got, setup);
    for e in drain(&mut sev) {
        assert!(!matches!(e, ClientEvent::Disconnected { .. }), "the station link was dropped: {e:?}");
    }

    station.stop().await;
    tablet.stop().await;
    host.shutdown().await;
}

fn info(name: &str) -> DeviceInfo {
    DeviceInfo { name: name.into(), os: os_code::LINUX, product: product_code::LAPTOP, caps: 3, sure: true }
}

fn devices_cfg(rig: &Rig, role: Role, name: &str, dir: &std::path::Path) -> ClientConfig {
    let mut cfg = client_cfg(role, rig.host.local_addr(), rig.host.fingerprint(), vec![], false, dir);
    cfg.device = Some(info(name));
    cfg
}

/// The names in the newest `Devices` list that satisfies `want`.
async fn devices_until(
    rx: &mut UnboundedReceiver<ClientEvent>,
    what: &str,
    want: impl Fn(&[String]) -> bool,
) -> Vec<DeviceEntry> {
    wait_for(rx, 5, what, |e| match e {
        ClientEvent::Devices(list) => {
            let names: Vec<String> = list.iter().map(|d| d.info.name.clone()).collect();
            want(&names).then(|| list.clone())
        }
        _ => None,
    })
    .await
}

#[tokio::test]
async fn devices_lists_the_host_first_and_every_connected_client_and_tracks_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig_with_device(dir.path(), info("box-host"));
    let (a, mut aev) =
        start_client(&rig.station_id, devices_cfg(&rig, Role::Station, "box-a", &dir.path().join("a")));
    let (b, mut bev) =
        start_client(&rig.extender_id, devices_cfg(&rig, Role::Extender, "box-b", &dir.path().join("b")));

    let both = |n: &[String]| {
        n.len() == 3 && n[0] == "box-host" && n.contains(&"box-a".into()) && n.contains(&"box-b".into())
    };
    let list = devices_until(&mut aev, "A sees all", both).await;
    devices_until(&mut bev, "B sees all", both).await;
    assert_eq!(list[0].fingerprint, rig.host.fingerprint());
    let fp_of = |name: &str| list.iter().find(|d| d.info.name == name).unwrap().fingerprint;
    assert_eq!(fp_of("box-a"), rig.station_id.fingerprint);
    assert_eq!(fp_of("box-b"), rig.extender_id.fingerprint);

    b.stop().await;
    devices_until(&mut aev, "B left", |n| n == ["box-host", "box-a"]).await;
    a.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_host_without_a_device_is_not_listed_and_a_minor_3_peer_gets_no_device_messages() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let (a, mut aev) =
        start_client(&rig.station_id, devices_cfg(&rig, Role::Station, "box-a", &dir.path().join("a")));
    devices_until(&mut aev, "A listed", |n| n == ["box-a"]).await;

    let mut old = raw_peer(&rig, 3).await;
    // A minor-3 peer sends no DeviceInfo; make the list change after it connected.
    let (b, mut bev) =
        start_client(&rig.extender_id, devices_cfg(&rig, Role::Extender, "box-b", &dir.path().join("b")));
    devices_until(&mut bev, "B listed", |n| n.len() == 2).await;
    let seen = old.fence(1).await;
    assert!(
        !seen.iter().any(|m| matches!(m, Message::Devices(_) | Message::DeviceInfo(_))),
        "a minor-3 peer got a device message"
    );
    old.conn.close(0u32.into(), b"");
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_setup_goes_only_to_sessions_at_the_setup_minor_that_are_connected_now() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let (a, _aev, b, mut bev) = connected_pair(&mut rig, dir.path()).await;
    let mut old = raw_peer(&rig, 3).await;
    let mut new = raw_peer(&rig, 4).await;

    a.send_setup(sample_setup(1));
    wait_for(&mut bev, 5, "setup at B", |e| matches!(e, ClientEvent::Setup(_)).then_some(())).await;
    // The host queued its relay for every session before B got it, so the pong comes after it.
    let old_seen = old.fence(1).await;
    assert!(!old_seen.iter().any(|m| matches!(m, Message::Setup(_))), "a minor-3 peer got a setup");
    let new_seen = new.fence(1).await;
    assert!(new_seen.iter().any(|m| matches!(m, Message::Setup(_))), "a minor-4 peer missed the setup");

    // A peer that connects after the send gets nothing: the host keeps no setup.
    let mut late = raw_peer(&rig, 4).await;
    let late_seen = late.fence(1).await;
    assert!(!late_seen.iter().any(|m| matches!(m, Message::Setup(_))), "a late peer got an old setup");

    for peer in [old, new, late] {
        peer.conn.close(0u32.into(), b"");
    }
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn display_owned_by_one_client_is_refused_to_another() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, dir.path()),
    );
    wait_for(&mut sev, 5, "subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    let (extender, mut eev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![sub(0, 30), sub(7, 30)], false, dir.path()),
    );
    let mut refused = Vec::new();
    while refused.len() < 2 {
        let id = wait_for(&mut eev, 5, "refusal", |e| match e {
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id, .. }) => Some(*display_id),
            ClientEvent::Subscribed(SubscribeResult::Ok { .. }) => panic!("display given to two clients"),
            _ => None,
        })
        .await;
        refused.push(id);
    }
    refused.sort();
    assert_eq!(refused, vec![0, 7]);
    station.stop().await;
    extender.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn the_station_that_shows_a_host_takes_its_display_from_an_unwatched_one_and_gives_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    // A connects without showing the host and holds display 0 (paused: no frames).
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], false, dir.path()),
    );
    wait_for(&mut aev, 5, "A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(rig.station_id.fingerprint));

    // B shows the host: it gets the display and its frames, A is told its stream ended.
    let (b, mut bev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path()),
    );
    wait_for(&mut bev, 5, "B subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    wait_for(&mut bev, 5, "B frame", |e| matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(()))
        .await;
    let mut a_frames = 0;
    wait_for(&mut aev, 5, "A told its stream ended", |e| {
        a_frames += usize::from(matches!(e, ClientEvent::Frame { .. }));
        matches!(e, ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(rig.extender_id.fingerprint));
    // A does not show this host, so it does not ask again: the host remembers what it wants.
    tokio::time::sleep(Duration::from_millis(400)).await;
    for event in drain(&mut aev) {
        assert!(!matches!(event, ClientEvent::Frame { .. }), "A got a frame after losing the display");
        assert!(
            !matches!(event, ClientEvent::Subscribed(SubscribeResult::Ok { .. })),
            "A got the display back"
        );
    }
    assert_eq!(a_frames, 0, "A got a frame while unwatched");

    // B stops showing the host and A shows it: A gets the display at once, without waiting for
    // its resubscribe backoff. Ping fences B's Deactivate before A's Activate.
    b.activate(false);
    b.ping(1);
    wait_for(&mut bev, 5, "B pong after deactivation", |e| {
        matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())
    })
    .await;
    drain(&mut bev);
    let activated = std::time::Instant::now();
    a.activate(true);
    wait_for(&mut aev, 5, "A's first keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, .. }).then_some(())
    })
    .await;
    let took = activated.elapsed();
    println!("display takeover: A's Activate to its first keyframe took {took:?}");
    assert!(took < Duration::from_secs(1), "takeover took {took:?}");
    assert_eq!(rig.host.assignment(0), Some(rig.station_id.fingerprint));
    wait_for(&mut bev, 5, "B told its stream ended", |e| {
        matches!(e, ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    // B was unwatched when it lost the display: no frame follows.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        drain(&mut bev).iter().all(|e| !matches!(e, ClientEvent::Frame { .. })),
        "B got a frame after losing the display"
    );
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn the_watched_signal_follows_a_display_that_changes_hands() {
    let dir = tempfile::tempdir().unwrap();
    let a_id = Arc::new(Identity::generate("a").unwrap());
    let b_id = Arc::new(Identity::generate("b").unwrap());
    let trust = TrustStore::new();
    trust.add(a_id.fingerprint, "a");
    trust.add(b_id.fingerprint, "b");
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let recorder = calls.clone();
    cfg.on_watched = Some(Arc::new(move |watched| recorder.lock().unwrap().push(watched)));
    let (host, _host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let (addr, host_fp) = (host.local_addr(), host.fingerprint());
    let (a, mut aev) =
        start_client(&a_id, client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], false, dir.path()));
    wait_for(&mut aev, 5, "A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    a.ping(1);
    wait_for(&mut aev, 5, "A pong", |e| matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())).await;
    assert_eq!(*calls.lock().unwrap(), [false], "an unwatched owner is not watched");

    // B shows the host and takes the display: watched, with A's stream gone.
    let (b, mut bev) =
        start_client(&b_id, client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path()));
    let seen = watched_settles(&calls, 1, true, "watched once B streams").await;
    wait_for(&mut bev, 5, "B frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    // B stops showing it: unwatched. A shows it and takes it back: watched.
    b.activate(false);
    let seen = watched_settles(&calls, seen, false, "unwatched after B deactivates").await;
    b.ping(2);
    wait_for(&mut bev, 5, "B pong", |e| matches!(e, ClientEvent::Pong { seq: 2, .. }).then_some(())).await;
    a.activate(true);
    let seen = watched_settles(&calls, seen, true, "watched once A has the display").await;
    wait_for(&mut aev, 5, "A frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    b.stop().await;
    a.stop().await;
    watched_settles(&calls, seen, false, "unwatched after both left").await;
    host.shutdown().await;
}

#[tokio::test]
async fn a_station_refused_on_activate_does_not_keep_asking() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], false, dir.path()),
    );
    wait_for(&mut aev, 5, "A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    // B shows the host and takes display 0 from A; A does not show it, so it does not ask again.
    let (b, mut bev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path()),
    );
    wait_for(&mut aev, 5, "A told its stream ended", |e| {
        matches!(e, ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    wait_for(&mut bev, 5, "B frame", |e| matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(()))
        .await;
    drain(&mut aev);

    // A shows the host while B watches it: refused, once.
    a.activate(true);
    wait_for(&mut aev, 5, "A refused on Activate", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, .. })).then_some(())
    })
    .await;
    // B stops watching. A asks no more, so it does not get the display behind B's back (a
    // station that kept subscribing would take it within its 2 s backoff).
    b.activate(false);
    b.ping(1);
    wait_for(&mut bev, 5, "B pong", |e| matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    for event in drain(&mut aev) {
        assert!(
            !matches!(event, ClientEvent::Subscribed(_) | ClientEvent::Frame { .. }),
            "A kept asking for display 0: {event:?}"
        );
    }
    assert_eq!(rig.host.assignment(0), Some(rig.extender_id.fingerprint));
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_watched_owner_keeps_its_display_and_the_second_station_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let mut host_events = rig.host_events;
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path()),
    );
    wait_for(&mut aev, 5, "A frame", |e| matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(()))
        .await;
    wait_for(&mut host_events, 5, "A active", |e| matches!(e, HostEvent::Activated { .. }).then_some(()))
        .await;
    assert_eq!(rig.host.active_client(), Some(rig.station_id.fingerprint));
    let (b, mut bev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path()),
    );
    // Refused when it subscribes, and again when its Activate is refused (it does not take
    // the active role from A).
    for what in ["B refused", "B refused again on Activate"] {
        wait_for(&mut bev, 5, what, |e| match e {
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, .. }) => Some(()),
            ClientEvent::Subscribed(SubscribeResult::Ok { .. }) => panic!("a watched display was taken"),
            _ => None,
        })
        .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.host.active_client(),
        Some(rig.station_id.fingerprint),
        "a refused Activate took the role"
    );
    drain(&mut aev);
    wait_for(&mut aev, 5, "A still streaming", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(rig.station_id.fingerprint));
    assert!(drain(&mut bev).iter().all(|e| !matches!(e, ClientEvent::Frame { .. })), "B got a frame");
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_refusal_that_can_never_change_is_repeated_when_the_station_activates() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let (a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(
            Role::Station,
            rig.host.local_addr(),
            rig.host.fingerprint(),
            vec![sub(7, 30)],
            false,
            dir.path(),
        ),
    );
    wait_for(&mut aev, 5, "first refusal", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 7, .. })).then_some(())
    })
    .await;
    a.activate(true);
    wait_for(&mut aev, 5, "refusal on Activate", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 7, .. })).then_some(())
    })
    .await;
    assert_eq!(rig.host.active_client(), None, "a station that can show nothing became the active one");
    a.stop().await;
    rig.host.shutdown().await;
}

/// Counts the captures that run at once and slows their stop down.
struct Exclusive {
    live: Arc<std::sync::atomic::AtomicU32>,
    overlapped: Arc<AtomicBool>,
}

struct ExclusiveCapture {
    live: Arc<std::sync::atomic::AtomicU32>,
    _frames: mpsc::Sender<EncodedFrame>,
}

impl Drop for ExclusiveCapture {
    fn drop(&mut self) {
        std::thread::sleep(Duration::from_millis(150));
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MediaBackend for Exclusive {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![]
    }

    fn start_video(&self, _: &VideoParams) -> ec_core::Result<VideoStream> {
        if self.live.fetch_add(1, Ordering::SeqCst) > 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        let (tx, frames) = mpsc::channel(4);
        Ok(VideoStream {
            frames,
            keyframe_request: Arc::default(),
            guard: Box::new(ExclusiveCapture { live: self.live.clone(), _frames: tx }),
            cursor: None,
        })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        Err(ec_core::Error::Protocol("no audio in this test".into()))
    }
}

#[tokio::test]
async fn a_display_taken_over_stops_its_capture_before_the_next_one_starts() {
    let dir = tempfile::tempdir().unwrap();
    let a_id = Arc::new(Identity::generate("a").unwrap());
    let b_id = Arc::new(Identity::generate("b").unwrap());
    let trust = TrustStore::new();
    trust.add(a_id.fingerprint, "a");
    trust.add(b_id.fingerprint, "b");
    let live = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let overlapped = Arc::new(AtomicBool::new(false));
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(Exclusive { live: live.clone(), overlapped: overlapped.clone() });
    let (host, _host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let (addr, host_fp) = (host.local_addr(), host.fingerprint());
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 30) };
    let (a, mut aev) =
        start_client(&a_id, client_cfg(Role::Station, addr, host_fp, vec![video.clone()], false, dir.path()));
    wait_for(&mut aev, 5, "A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    let (b, mut bev) =
        start_client(&b_id, client_cfg(Role::Station, addr, host_fp, vec![video], true, dir.path()));
    wait_for(&mut bev, 5, "B subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    // Back again: B stops showing the host, A shows it.
    b.activate(false);
    b.ping(1);
    wait_for(&mut bev, 5, "pong", |e| matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())).await;
    a.activate(true);
    wait_for(&mut aev, 5, "A subscribed again", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { .. })).then_some(())
    })
    .await;
    assert!(!overlapped.load(Ordering::SeqCst), "a capture started while the old one still ran");
    assert_eq!(live.load(Ordering::SeqCst), 1);
    a.stop().await;
    b.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn clipboard_text_and_files_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let st_fp = rig.station_id.fingerprint;
    let st_dir = dir.path().join("station-incoming");
    let (station, mut sev) =
        start_client(&rig.station_id, client_cfg(Role::Station, addr, host_fp, vec![], true, &st_dir));
    wait_for(&mut rig.host_events, 5, "activated", |e| {
        matches!(e, HostEvent::Activated { .. }).then_some(())
    })
    .await;

    // Text, station -> host and host -> station.
    station.send_clipboard_text("salut din stație 👋").unwrap();
    let text = wait_for(&mut rig.host_events, 5, "text at host", |e| match e {
        HostEvent::ClipboardText { text, .. } => Some(text.clone()),
        _ => None,
    })
    .await;
    assert_eq!(text, "salut din stație 👋");
    assert!(rig.host.send_clipboard_text(&st_fp, "înapoi de la gazdă"));
    let text = wait_for(&mut sev, 5, "text at station", |e| match e {
        ClientEvent::ClipboardText { text, .. } => Some(text.clone()),
        _ => None,
    })
    .await;
    assert_eq!(text, "înapoi de la gazdă");

    // File, station -> host, from disk, with a hostile name.
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let src = dir.path().join("payload.bin");
    std::fs::write(&src, &data).unwrap();
    let out = Outgoing {
        kind: TransferKind::File,
        name: "../../escape/raport.bin".into(),
        mime: "application/octet-stream".into(),
        source: Source::Path(src),
    };
    let sent = station.send_file(out).await.unwrap();
    assert_eq!(sent.size, data.len() as u64);
    let file = wait_for(&mut rig.host_events, 10, "file at host", |e| match e {
        HostEvent::FileReceived { file, .. } => Some(file.clone()),
        _ => None,
    })
    .await;
    assert_eq!(file.path, dir.path().join("host-incoming").join("raport.bin"), "name sanitized, kept in dir");
    assert_eq!(Sha256::digest(std::fs::read(&file.path).unwrap()), Sha256::digest(&data));

    // Image, host -> station, from memory.
    let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    let out = Outgoing {
        kind: TransferKind::Image,
        name: "clip.png".into(),
        mime: "image/png".into(),
        source: Source::Bytes(png.clone()),
    };
    rig.host.send_file(&st_fp, out).await.unwrap();
    let file = wait_for(&mut sev, 10, "image at station", |e| match e {
        ClientEvent::FileReceived(f) => Some(f.clone()),
        _ => None,
    })
    .await;
    assert_eq!(file.kind, TransferKind::Image);
    assert_eq!(std::fs::read(&file.path).unwrap(), png);

    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn clipboard_announcement_fetches_a_complete_batch() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let incoming = dir.path().join("station-incoming");
    let (station, mut events) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, rig.host.local_addr(), rig.host.fingerprint(), vec![], true, &incoming),
    );
    wait_for(&mut rig.host_events, 5, "activated", |e| {
        matches!(e, HostEvent::Activated { .. }).then_some(())
    })
    .await;
    let client = rig.station_id.fingerprint;
    let seq = 42;
    let samples = [("one.txt", b"one".as_slice()), ("two", b"two"), ("three.dat", b"")];
    let paths = samples
        .iter()
        .map(|(name, bytes)| {
            let path = dir.path().join(name);
            assert!(std::fs::write(&path, bytes).is_ok());
            path
        })
        .collect();
    let entries = samples
        .iter()
        .map(|(name, bytes)| FileEntry { name: (*name).into(), size: bytes.len() as u64 })
        .collect::<Vec<_>>();

    assert!(rig.host.send_clipboard_files(&client, seq, entries.clone(), 1));
    wait_for(&mut events, 5, "file announcement", |e| {
        matches!(e, ClientEvent::ClipboardFiles { seq: n, files, folders: 1 } if *n == seq && *files == entries)
            .then_some(())
    }).await;
    station.activate(false);
    station.fetch_clipboard_files(seq).unwrap();
    wait_for(&mut rig.host_events, 5, "fetch request", |e| {
        matches!(e, HostEvent::ClipboardFetch { client: fp, seq: n } if *fp == client && *n == seq)
            .then_some(())
    })
    .await;

    rig.host.send_clipboard_batch(&client, seq, paths).await.unwrap();
    let files = wait_for(&mut events, 5, "completed batch", |e| match e {
        ClientEvent::ClipboardBatch { batch, files } if *batch == seq => Some(files.clone()),
        _ => None,
    })
    .await;
    assert_eq!(files.len(), samples.len());
    let batch_dir = files[0].path.parent().unwrap();
    assert!(batch_dir.parent() == Some(incoming.join("clipboard").as_path()));
    for (file, (name, bytes)) in files.iter().zip(samples) {
        assert!(file.path.parent() == Some(batch_dir));
        assert!(file.path.file_name().is_some_and(|actual| actual == name));
        assert!(std::fs::read(&file.path).is_ok_and(|actual| actual == bytes));
    }

    // Reuse the station's received paths to forward the same batch to the host.
    station.activate(true);
    station.send_clipboard_batch(1, files.into_iter().map(|f| f.path).collect()).await.unwrap();
    let files = wait_for(&mut rig.host_events, 5, "forwarded batch", |e| match e {
        HostEvent::ClipboardBatch { batch: 1, files, .. } => Some(files.clone()),
        _ => None,
    })
    .await;
    assert_eq!(files.len(), samples.len());
    for (file, (name, bytes)) in files.iter().zip(samples) {
        assert!(file.path.file_name().is_some_and(|actual| actual == name));
        assert!(std::fs::read(&file.path).is_ok_and(|actual| actual == bytes));
    }
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn host_without_clipboard_advertises_none_and_refuses_clipboard_traffic() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_clipboard(dir.path(), false);
    let incoming = dir.path().join("station-incoming");
    let (station, mut events) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, rig.host.local_addr(), rig.host.fingerprint(), vec![], true, &incoming),
    );
    let caps = wait_for(&mut events, 5, "capabilities", |e| match e {
        ClientEvent::Capabilities(caps) => Some(caps.clipboard.clone()),
        _ => None,
    })
    .await;
    assert!(!caps.text && !caps.image && !caps.files);
    wait_for(&mut rig.host_events, 5, "activated", |e| {
        matches!(e, HostEvent::Activated { .. }).then_some(())
    })
    .await;

    let png = Outgoing {
        kind: TransferKind::Image,
        name: "clip.png".into(),
        mime: "image/png".into(),
        source: Source::Bytes(vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4]),
    };
    assert!(station.send_file(png).await.is_err());
    let file = dir.path().join("one.txt");
    assert!(std::fs::write(&file, b"one").is_ok());
    assert!(station.send_clipboard_batch(1, vec![file]).await.is_err());
    station.send_clipboard_text("text").unwrap();
    station.send_clipboard_files(2, vec![FileEntry { name: "one.txt".into(), size: 3 }], 0).unwrap();
    station.fetch_clipboard_files(2).unwrap();

    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(500), rig.host_events.recv()).await
    {
        assert!(
            !matches!(
                event,
                HostEvent::ClipboardText { .. }
                    | HostEvent::ClipboardFiles { .. }
                    | HostEvent::ClipboardFetch { .. }
                    | HostEvent::ClipboardBatch { .. }
                    | HostEvent::FileReceived { .. }
            ),
            "clipboard traffic reached a host with the clipboard off"
        );
    }
    let stored = std::fs::read_dir(dir.path().join("host-incoming")).map_or(0, Iterator::count);
    assert_eq!(stored, 0);
    station.stop().await;
    rig.host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn clipboard_batch_over_one_gib_is_refused_before_the_first_stream() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let incoming = dir.path().join("station-incoming");
    let (station, _) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, rig.host.local_addr(), rig.host.fingerprint(), vec![], true, &incoming),
    );
    wait_for(&mut rig.host_events, 5, "activated", |e| {
        matches!(e, HostEvent::Activated { .. }).then_some(())
    })
    .await;

    let paths = vec![dir.path().join("small"), dir.path().join("sparse")];
    assert!(std::fs::write(&paths[0], b"x").is_ok());
    assert!(
        std::fs::File::create(&paths[1]).and_then(|f| f.set_len(ec_core::proto::MAX_CLIPBOARD_FILE)).is_ok()
    );
    let result = rig.host.send_clipboard_batch(&rig.station_id.fingerprint, 1, paths).await;
    assert!(result.is_err_and(|e| e.to_string().contains("limit")));
    assert!(!incoming.join("clipboard").exists());
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn file_over_the_limit_is_refused_before_data_moves() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let host_fp = host_id.fingerprint;
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.max_file_bytes = 1000; // stands in for the 1 GiB limit
    let (host, _hev) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let (client, mut cev) = start_client(
        &station,
        client_cfg(Role::Station, host.local_addr(), host_fp, vec![], false, dir.path()),
    );
    wait_for(&mut cev, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    let out = Outgoing {
        kind: TransferKind::File,
        name: "big.bin".into(),
        mime: "application/octet-stream".into(),
        source: Source::Bytes(vec![0; 2000]),
    };
    let err = client.send_file(out).await.unwrap_err().to_string();
    assert!(err.contains("rejected"), "{err}");
    let entries = std::fs::read_dir(dir.path().join("in")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(entries, 0, "nothing written for a refused offer");
    client.stop().await;
    host.shutdown().await;
}

/// The sender refuses anything over 1 GiB before opening a stream. A sparse
/// file keeps this cheap (Unix only; NTFS would allocate the full size).
#[cfg(unix)]
#[tokio::test]
async fn sender_refuses_files_over_one_gib() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let p = dir.path().join("huge.bin");
    std::fs::File::create(&p).unwrap().set_len(ec_core::proto::MAX_CLIPBOARD_FILE + 1).unwrap();
    let (client, mut cev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], false, dir.path()),
    );
    wait_for(&mut cev, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    let out = Outgoing {
        kind: TransferKind::File,
        name: "huge.bin".into(),
        mime: String::new(),
        source: Source::Path(p),
    };
    let err = client.send_file(out).await.unwrap_err().to_string();
    assert!(err.contains("limit"), "{err}");
    client.stop().await;
    rig.host.shutdown().await;
}

async fn expect_streaming_again(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientEvent>, display: u8) {
    wait_for(rx, 15, "reconnected", |e| match e {
        ClientEvent::Connected { attempt, .. } if *attempt > 1 => Some(()),
        _ => None,
    })
    .await;
    wait_for(rx, 5, "subscribed again", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id }) if *display_id == display)
            .then_some(())
    })
    .await;
    wait_for(rx, 5, "frames again", |e| matches!(e, ClientEvent::Frame { intact: true, .. }).then_some(()))
        .await;
}

#[tokio::test]
async fn client_reconnects_after_host_drops_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let st_fp = rig.station_id.fingerprint;
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![sub(0, 30)], true, dir.path()),
    );
    wait_for(&mut sev, 5, "frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    assert!(rig.host.kick(&st_fp));
    wait_for(&mut sev, 5, "disconnected", |e| matches!(e, ClientEvent::Disconnected { .. }).then_some(()))
        .await;
    expect_streaming_again(&mut sev, 0).await;
    assert_eq!(rig.host.assignment(0), Some(st_fp));
    assert_eq!(rig.host.active_client(), Some(st_fp), "activation restored");
    drain(&mut rig.host_events);
    station.send_input(0, key(0x43));
    wait_for(&mut rig.host_events, 5, "input after reconnect", |e| {
        matches!(e, HostEvent::Input { .. }).then_some(())
    })
    .await;
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_revoked_device_is_dropped_at_once_and_cannot_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let st_fp = rig.station_id.fingerprint;
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![sub(0, 30)], true, dir.path()),
    );
    wait_for(&mut sev, 5, "frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    assert!(rig.host.revoke(&st_fp));
    assert!(!rig.host_trust.contains(&st_fp), "gone from the trust store");
    assert!(rig.host_trust.contains(&rig.extender_id.fingerprint), "the others stay");
    wait_for(&mut sev, 5, "disconnected", |e| matches!(e, ClientEvent::Disconnected { .. }).then_some(()))
        .await;
    // It keeps trying and never gets a session again.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!rig.host.connected_clients().contains(&st_fp));
    assert_eq!(rig.host.assignment(0), None);
    assert!(!rig.host.revoke(&st_fp), "a second revoke finds nothing");
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn client_reconnects_after_network_drop() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let proxy = Proxy::start(rig.host.local_addr()).await;
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, proxy.addr, rig.host.fingerprint(), vec![sub(0, 30)], true, dir.path()),
    );
    wait_for(&mut sev, 5, "frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    // Silent drop: no packets either way, no CONNECTION_CLOSE. Both sides hit the 5 s idle timeout.
    proxy.cut.store(true, Ordering::SeqCst);
    wait_for(&mut sev, 10, "drop noticed", |e| matches!(e, ClientEvent::Disconnected { .. }).then_some(()))
        .await;
    proxy.cut.store(false, Ordering::SeqCst);
    expect_streaming_again(&mut sev, 0).await;
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn new_connection_from_same_device_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let mut cfg = client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, dir.path());
    cfg.reconnect = false;
    let (old, mut oev) = start_client(&rig.station_id, cfg.clone());
    wait_for(&mut oev, 5, "old frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    // Same device restarts (or noticed a drop first) and connects again.
    let (new, mut nev) = start_client(&rig.station_id, cfg);
    wait_for(&mut nev, 5, "new subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    wait_for(&mut nev, 5, "new frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    wait_for(&mut oev, 5, "old replaced", |e| matches!(e, ClientEvent::Disconnected { .. }).then_some(()))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The device never left: the replaced connection ending is not a disconnect.
    let evs = drain(&mut rig.host_events);
    assert!(!evs.iter().any(|e| matches!(e, HostEvent::ClientDisconnected { .. })), "spurious disconnect");
    assert_eq!(rig.host.assignment(0), Some(rig.station_id.fingerprint));
    old.stop().await;
    new.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn video_survives_packet_loss_with_fec_and_keyframe_requests() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let proxy = Proxy::start(rig.host.local_addr()).await;
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, proxy.addr, rig.host.fingerprint(), vec![sub(0, 60)], true, dir.path()),
    );
    // A first keyframe lost on the way (a burst through the proxy's UDP socket) is recovered
    // through requests that back off, which can take a few seconds on a loaded machine.
    wait_for(&mut sev, 20, "frame", |e| matches!(e, ClientEvent::Frame { .. }).then_some(())).await;
    // Drop every 25th packet host -> client (4% loss, deterministic).
    proxy.drop_every.store(25, Ordering::SeqCst);
    let mut fec_frames = 0;
    let mut frames = 0;
    while frames < 60 {
        let (intact, fec) = wait_for(&mut sev, 20, "frame under loss", |e| match e {
            ClientEvent::Frame { intact, used_fec, .. } => Some((*intact, *used_fec)),
            _ => None,
        })
        .await;
        assert!(intact);
        frames += 1;
        fec_frames += fec as u32;
    }
    assert!(fec_frames > 0, "some frames must have needed FEC");
    // Heavy loss: every 3rd packet. Frames get lost, the client asks for a keyframe.
    drain(&mut rig.host_events);
    proxy.drop_every.store(3, Ordering::SeqCst);
    wait_for(&mut sev, 30, "frames lost", |e| matches!(e, ClientEvent::FramesLost { .. }).then_some(()))
        .await;
    // The client asks for a keyframe (backing off while the loss lasts). The host may already
    // be producing one for a skipped frame and then coalesces the request, so what this test
    // checks is the recovery below, not a `KeyframeRequested` event.
    proxy.drop_every.store(0, Ordering::SeqCst);
    wait_for(&mut sev, 30, "keyframe after loss", |e| {
        matches!(e, ClientEvent::Frame { keyframe: true, intact: true, .. }).then_some(())
    })
    .await;
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn audio_follows_active_station_and_mic_reaches_host() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let (station, mut sev) =
        start_client(&rig.station_id, client_cfg(Role::Station, addr, host_fp, vec![], true, dir.path()));
    let (extender, mut eev) =
        start_client(&rig.extender_id, client_cfg(Role::Extender, addr, host_fp, vec![], false, dir.path()));
    wait_for(&mut sev, 5, "audio at station", |e| matches!(e, ClientEvent::Audio { .. }).then_some(())).await;
    wait_for(&mut eev, 5, "extender up", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !drain(&mut eev).iter().any(|e| matches!(e, ClientEvent::Audio { .. })),
        "inactive client gets no audio"
    );

    // The laptop's microphone goes to the host.
    for _ in 0..5 {
        extender.send_mic(vec![7; 160]);
    }
    let from = wait_for(&mut rig.host_events, 5, "mic", |e| match e {
        HostEvent::Microphone { client, .. } => Some(*client),
        _ => None,
    })
    .await;
    assert_eq!(from, rig.extender_id.fingerprint);
    station.stop().await;
    extender.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn oversize_clipboard_text_is_refused_and_session_survives() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], true, dir.path()),
    );
    wait_for(&mut sev, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    let big = "a".repeat(2 << 20);
    assert!(station.send_clipboard_text(&big).is_err(), "text over the limit must be refused");
    assert!(!rig.host.send_clipboard_text(&rig.station_id.fingerprint, &big));
    station.ping(7);
    wait_for(&mut sev, 5, "pong after oversize text", |e| match e {
        ClientEvent::Pong { seq: 7, .. } => Some(()),
        ClientEvent::Disconnected { reason } => panic!("session dropped: {reason}"),
        _ => None,
    })
    .await;
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn concurrent_transfers_with_the_same_name_keep_both_files() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], true, dir.path()),
    );
    wait_for(&mut sev, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    let img = |b: u8| Outgoing {
        kind: TransferKind::Image,
        name: "image.png".into(),
        mime: "image/png".into(),
        source: Source::Bytes(vec![b; 300_000]),
    };
    let (a, b) = tokio::join!(station.send_file(img(1)), station.send_file(img(2)));
    a.unwrap();
    b.unwrap();
    let mut contents: Vec<u8> = std::fs::read_dir(dir.path().join("host-incoming"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .map(|p| std::fs::read(p).unwrap()[0])
        .collect();
    contents.sort();
    assert_eq!(contents, vec![1, 2], "both files must be kept");
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn pairing_window_closes_when_its_time_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, _hev) = Host::start(cfg, host_id, TrustStore::new(), LOOPBACK.parse().unwrap()).unwrap();
    let pin = host.open_pairing(Duration::from_millis(100));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!host.pairing_open(), "expired window must report closed");
    let dev = Identity::generate("late").unwrap();
    assert!(pair_with_host(&dev, &TrustStore::new(), host.local_addr(), &pin).await.is_err());
    host.shutdown().await;
}

#[tokio::test]
async fn audio_resumes_after_switching_away_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let (station, mut sev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], true, dir.path()),
    );
    // Let audio run for a while so the frame index grows.
    for _ in 0..150 {
        wait_for(&mut sev, 5, "audio", |e| matches!(e, ClientEvent::Audio { .. }).then_some(())).await;
    }
    station.activate(false);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drain(&mut sev);
    station.activate(true);
    let idx = wait_for(&mut sev, 1, "audio after switching back", |e| match e {
        ClientEvent::Audio { index, .. } => Some(*index),
        _ => None,
    })
    .await;
    assert!(idx >= 150, "audio sequence continues across activations (got {idx})");
    station.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn pairing_can_be_repeated_after_a_lost_result() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let host_trust = TrustStore::new();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, _hev) = Host::start(cfg, host_id, host_trust.clone(), LOOPBACK.parse().unwrap()).unwrap();
    let dev = Identity::generate("pc").unwrap();
    let pin = host.open_pairing(Duration::from_secs(60));
    pair_with_host(&dev, &TrustStore::new(), host.local_addr(), &pin).await.unwrap();
    assert!(host_trust.contains(&dev.fingerprint));
    // Simulate the device never receiving PairResult: it does not trust the host.
    let dev_trust = TrustStore::new();
    let pin = host.open_pairing(Duration::from_secs(60));
    let (fp, _) = pair_with_host(&dev, &dev_trust, host.local_addr(), &pin).await.unwrap();
    assert_eq!(fp, host.fingerprint());
    assert!(dev_trust.contains(&fp));
    // Without an open window a trusted device cannot pair again.
    assert!(pair_with_host(&dev, &TrustStore::new(), host.local_addr(), &pin).await.is_err());
    host.shutdown().await;
}

#[tokio::test]
async fn host_refuses_a_public_bind_address_but_listens_on_every_interface() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let r =
        Host::start(cfg, Identity::generate("h").unwrap(), TrustStore::new(), "8.8.8.8:0".parse().unwrap());
    assert!(r.is_err(), "a public bind address must be refused");
    let cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let (host, _events) =
        Host::start(cfg, Identity::generate("h").unwrap(), TrustStore::new(), "0.0.0.0:0".parse().unwrap())
            .expect("every interface: each connection is checked by its source");
    assert!(host.local_addr().ip().is_unspecified());
    host.shutdown().await;
}

fn display_key_up(code: u16) -> Input {
    Input::Key { key_code: code, action: KeyAction::Up, modifiers: 0 }
}

#[tokio::test]
async fn unsubscribe_releases_held_input() {
    let dir = tempfile::tempdir().unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, mut injected) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.input = Some(Arc::new(RecordingInput(tx)));
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let cfg =
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(1, 30)], false, dir.path());
    let (client, mut events) = start_client(&station, cfg);
    wait_for(&mut events, 5, "subscription", subscribed_display_one).await;

    let button = |pressed| Input::MouseButton { button: MouseButton::Left, pressed };
    client.send_input(1, key(65));
    client.send_input(1, button(true));
    expect_injected(&mut injected, key(65)).await;
    expect_injected(&mut injected, button(true)).await;

    client.unsubscribe(1);
    expect_injected(&mut injected, display_key_up(65)).await;
    expect_injected(&mut injected, button(false)).await;
    assert_eq!(host.assignment(1), None);
    assert!(injected.try_recv().is_err());
    client.stop().await;
    host.shutdown().await;
}

/// Starts video for display 0 slowly; display 1 and audio start at once.
struct SlowVideo {
    inner: ec_core::media::SyntheticBackend,
    entered: mpsc::UnboundedSender<()>,
    delay: Duration,
}

impl MediaBackend for SlowVideo {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.inner.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        if p.display.id == 0 {
            let _ = self.entered.send(());
            std::thread::sleep(self.delay);
        }
        self.inner.start_video(p)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        self.inner.start_audio()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_backend_start_does_not_block_other_clients() {
    let dir = tempfile::tempdir().unwrap();
    let a_id = Arc::new(Identity::generate("a").unwrap());
    let b_id = Arc::new(Identity::generate("b").unwrap());
    let trust = TrustStore::new();
    trust.add(a_id.fingerprint, "a");
    trust.add(b_id.fingerprint, "b");
    let (tx, mut injected) = mpsc::unbounded_channel();
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.input = Some(Arc::new(RecordingInput(tx)));
    cfg.backend = Arc::new(SlowVideo {
        inner: ec_core::media::SyntheticBackend::default(),
        entered: entered_tx,
        delay: Duration::from_secs(2),
    });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let b_cfg = client_cfg(
        Role::Extender,
        host.local_addr(),
        host.fingerprint(),
        vec![sub(1, 30)],
        false,
        dir.path(),
    );
    let (b, mut b_events) = start_client(&b_id, b_cfg);
    wait_for(&mut b_events, 5, "B subscription", subscribed_display_one).await;

    let a_cfg =
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 30)], false, dir.path());
    let (a, mut a_events) = start_client(&a_id, a_cfg);
    tokio::time::timeout(Duration::from_secs(5), entered.recv()).await.unwrap().unwrap();

    // A's start_video is now sleeping for 2 s. B's input must not wait for it.
    let sent = std::time::Instant::now();
    b.send_input(1, key(66));
    let ev = tokio::time::timeout(Duration::from_millis(500), injected.recv())
        .await
        .expect("B's input was injected while A's video was starting")
        .unwrap();
    assert_eq!((ev.display_id, ev.input), (1, key(66)));
    assert!(sent.elapsed() < Duration::from_millis(500));

    // A's subscription still completes afterwards.
    wait_for(&mut a_events, 10, "A subscription", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    a.stop().await;
    b.stop().await;
    host.shutdown().await;
}

/// The first stream of display 0 sends `OLD_FRAMES` frames and ends on its own (the system
/// stopped the capture). The next `refusals` starts are refused, later ones live on.
struct EndingVideo {
    inner: ec_core::media::SyntheticBackend,
    starts: std::sync::atomic::AtomicU32,
    refusals: u32,
}

const OLD_FRAMES: u32 = 50;

impl MediaBackend for EndingVideo {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.inner.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        let start = self.starts.fetch_add(1, Ordering::SeqCst);
        if start > 0 {
            if start <= self.refusals {
                return Err(ec_core::Error::Protocol("capture is not ready yet".into()));
            }
            return self.inner.start_video(p);
        }
        let (tx, frames) = mpsc::channel(OLD_FRAMES as usize);
        for _ in 0..OLD_FRAMES {
            tx.try_send(encoded(b"last frame")).unwrap();
        }
        drop(tx);
        Ok(VideoStream { frames, keyframe_request: Arc::default(), guard: Box::new(()), cursor: None })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        self.inner.start_audio()
    }
}

async fn ending_video_host(
    dir: &std::path::Path,
    refusals: u32,
) -> (Host, Arc<Identity>, mpsc::UnboundedReceiver<InputEvent>) {
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, injected) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.join("in"));
    cfg.input = Some(Arc::new(RecordingInput(tx)));
    cfg.backend = Arc::new(EndingVideo {
        inner: ec_core::media::SyntheticBackend::default(),
        starts: std::sync::atomic::AtomicU32::new(0),
        refusals,
    });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    (host, station, injected)
}

#[tokio::test]
async fn host_tells_the_client_when_capture_ends_and_it_subscribes_again() {
    let dir = tempfile::tempdir().unwrap();
    let (host, station, mut injected) = ending_video_host(dir.path(), 0).await;
    let cfg =
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 30)], true, dir.path());
    let (client, mut events) = start_client(&station, cfg);
    let (mut ended, mut subscribed, mut last_old) = (false, 0, None);
    let first_new = wait_for(&mut events, 10, "stream end, then a new stream", |e| {
        match e {
            ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded => ended = true,
            ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 }) => subscribed += 1,
            ClientEvent::Frame { display_id: 0, data, index, keyframe, intact, .. } => {
                if data.as_ref() == b"last frame" {
                    last_old = Some(*index);
                } else if ended {
                    // Media datagrams and the SubscribeResult on the control stream are not
                    // ordered against each other: the new stream may arrive first.
                    return Some((*index, *keyframe, *intact));
                }
            }
            _ => {}
        }
        None
    })
    .await;
    // The frame index goes on where the old stream stopped: the client's reassembler drops
    // every index it has passed, which would freeze the screen for as long as the old stream ran.
    assert_eq!(last_old, Some(OLD_FRAMES - 1), "the whole old stream arrived");
    // `intact`: the synthetic payload still checks out although the wire index went on from 50.
    assert_eq!(first_new, (OLD_FRAMES, true, true), "the new stream starts with a keyframe right after it");
    if subscribed < 2 {
        wait_for(&mut events, 5, "the second SubscribeResult", |e| {
            matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
        })
        .await;
    }
    assert!(host.assignment(0).is_some(), "the display is assigned again after the new subscription");
    // Input keeps working for the new subscription.
    client.send_input(0, key(70));
    let ev = tokio::time::timeout(Duration::from_secs(5), injected.recv()).await.unwrap().unwrap();
    assert_eq!((ev.display_id, ev.input), (0, key(70)));
    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn client_keeps_resubscribing_after_the_host_refuses_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (host, station, _injected) = ending_video_host(dir.path(), 2).await;
    let cfg =
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 30)], true, dir.path());
    let (client, mut events) = start_client(&station, cfg);
    // The host refuses the first two re-subscriptions; the client retries by itself and does
    // not report those transient refusals (a station would show an error for them).
    let (mut ended, mut refused) = (false, 0);
    wait_for(&mut events, 10, "frames from a new stream after the host refused twice", |e| {
        match e {
            ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded => ended = true,
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, .. }) if ended => refused += 1,
            ClientEvent::Frame { display_id: 0, data, .. } if ended => {
                return (data.as_ref() != b"last frame").then_some(());
            }
            _ => {}
        }
        None
    })
    .await;
    assert_eq!(refused, 0, "transient refusals during a retry are not reported");
    assert!(host.assignment(0).is_some());
    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn a_stream_end_does_not_make_the_client_retry_displays_the_host_never_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let (host, station, _injected) = ending_video_host(dir.path(), 0).await;
    // Display 9 does not exist: it is refused once, for good.
    let cfg = client_cfg(
        Role::Station,
        host.local_addr(),
        host.fingerprint(),
        vec![sub(0, 30), sub(9, 30)],
        true,
        dir.path(),
    );
    let (client, mut events) = start_client(&station, cfg);
    let (mut ended, mut subscribed, mut refused_nine) = (false, 0, 0);
    wait_for(&mut events, 10, "the new stream of display 0", |e| {
        match e {
            ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded => ended = true,
            ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 }) => subscribed += 1,
            ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 9, .. }) => refused_nine += 1,
            ClientEvent::Frame { display_id: 0, data, .. } if ended && subscribed == 2 => {
                return (data.as_ref() != b"last frame").then_some(());
            }
            _ => {}
        }
        None
    })
    .await;
    // The refusal comes once with the subscription and once with the activation; a wrong retry
    // loop would add more over the next seconds (its backoff reaches 2 s).
    let at_first = refused_nine;
    let until = tokio::time::Instant::now() + Duration::from_secs(3);
    while let Ok(Some(e)) = tokio::time::timeout_at(until, events.recv()).await {
        if matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 9, .. })) {
            refused_nine += 1;
        }
    }
    assert_eq!(refused_nine, at_first, "display 9 was refused and never asked again");
    assert!(at_first <= 2, "display 9 was refused {at_first} times at the start");
    client.stop().await;
    host.shutdown().await;
}

/// `start_video` of display 0 sleeps, then fails or succeeds; a started stream tells when it is dropped.
struct SlowStart {
    inner: ec_core::media::SyntheticBackend,
    entered: mpsc::UnboundedSender<()>,
    stopped: mpsc::UnboundedSender<()>,
    delay: Duration,
    fail: bool,
}

impl MediaBackend for SlowStart {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.inner.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        let _ = self.entered.send(());
        std::thread::sleep(self.delay);
        if self.fail {
            return Err(ec_core::Error::Protocol("capture failed to start".into()));
        }
        let mut stream = self.inner.start_video(p)?;
        stream.guard = Box::new((stream.guard, StopSignal(self.stopped.clone())));
        Ok(stream)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        self.inner.start_audio()
    }
}

struct StopSignal(mpsc::UnboundedSender<()>);

impl Drop for StopSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

struct SlowStartRig {
    host: Host,
    client: ec_core::client::Client,
    events: mpsc::UnboundedReceiver<ClientEvent>,
    injected: mpsc::UnboundedReceiver<InputEvent>,
    entered: mpsc::UnboundedReceiver<()>,
    stopped: mpsc::UnboundedReceiver<()>,
}

fn slow_start_rig(dir: &std::path::Path, delay: Duration, fail: bool) -> SlowStartRig {
    let station = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let (tx, injected) = mpsc::unbounded_channel();
    let (entered_tx, entered) = mpsc::unbounded_channel();
    let (stopped_tx, stopped) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.join("in"));
    cfg.input = Some(Arc::new(RecordingInput(tx)));
    cfg.backend = Arc::new(SlowStart {
        inner: ec_core::media::SyntheticBackend::default(),
        entered: entered_tx,
        stopped: stopped_tx,
        delay,
        fail,
    });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let cfg = client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 30)], true, dir);
    let (client, events) = start_client(&station, cfg);
    SlowStartRig { host, client, events, injected, entered, stopped }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_for_a_display_that_is_still_starting_is_never_injected() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = slow_start_rig(dir.path(), Duration::from_millis(800), true);
    tokio::time::timeout(Duration::from_secs(5), rig.entered.recv()).await.unwrap().unwrap();
    // The display is reserved but its capture is not running: a key-down must not get through.
    rig.client.send_input(0, key(65));
    wait_for(&mut rig.events, 10, "start refused", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, .. })).then_some(())
    })
    .await;
    rig.client.unsubscribe(0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rig.injected.try_recv().is_err(), "nothing was injected, so nothing can stay held");
    assert_eq!(rig.host.assignment(0), None);
    rig.client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsubscribe_is_not_delayed_by_a_slow_start_and_its_late_commit_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = slow_start_rig(dir.path(), Duration::from_secs(2), false);
    tokio::time::timeout(Duration::from_secs(5), rig.entered.recv()).await.unwrap().unwrap();
    let sent = std::time::Instant::now();
    rig.client.unsubscribe(0);
    while rig.host.assignment(0).is_some() {
        assert!(sent.elapsed() < Duration::from_millis(1000), "Unsubscribe waited for the slow start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The start finishes later: its stream is dropped, not committed.
    tokio::time::timeout(Duration::from_secs(10), rig.stopped.recv())
        .await
        .expect("the late stream was dropped")
        .unwrap();
    wait_for(&mut rig.events, 5, "subscription refused", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, .. })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), None);
    rig.client.stop().await;
    rig.host.shutdown().await;
}

/// The first `endings` streams of every display end at once with no frame at all; later ones are normal.
struct EndsAtOnce {
    inner: ec_core::media::SyntheticBackend,
    starts: std::sync::atomic::AtomicU32,
    endings: u32,
}

impl MediaBackend for EndsAtOnce {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.inner.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        if self.starts.fetch_add(1, Ordering::SeqCst) < self.endings {
            let (_tx, frames) = mpsc::channel(1);
            return Ok(VideoStream {
                frames,
                keyframe_request: Arc::default(),
                guard: Box::new(()),
                cursor: None,
            });
        }
        self.inner.start_video(p)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        self.inner.start_audio()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_that_ends_at_once_never_overtakes_its_subscribe_result() {
    for round in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let station = Arc::new(Identity::generate("station").unwrap());
        let trust = TrustStore::new();
        trust.add(station.fingerprint, "station");
        let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
        cfg.backend = Arc::new(EndsAtOnce {
            inner: ec_core::media::SyntheticBackend::default(),
            starts: std::sync::atomic::AtomicU32::new(0),
            endings: 2,
        });
        let (host, _events) =
            Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
        let cfg = client_cfg(
            Role::Station,
            host.local_addr(),
            host.fingerprint(),
            vec![sub(0, 30)],
            true,
            dir.path(),
        );
        let (client, mut events) = start_client(&station, cfg);
        // Both short streams end before anything is shown; the client asks again and the
        // third stream delivers frames.
        wait_for(
            &mut events,
            10,
            &format!("frames after two streams that ended at once (round {round})"),
            |e| matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(()),
        )
        .await;
        client.stop().await;
        host.shutdown().await;
    }
}

/// Native starts that take a while; remembers the most that ever ran at the same time.
struct OverlapProbe {
    inner: ec_core::media::SyntheticBackend,
    video_running: std::sync::atomic::AtomicU32,
    video_overlap: std::sync::atomic::AtomicU32,
    audio_running: std::sync::atomic::AtomicU32,
    audio_overlap: std::sync::atomic::AtomicU32,
    entered: mpsc::UnboundedSender<&'static str>,
}

const PROBE_START: Duration = Duration::from_millis(700);

impl OverlapProbe {
    fn slow_start(running: &std::sync::atomic::AtomicU32, overlap: &std::sync::atomic::AtomicU32) {
        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
        overlap.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(PROBE_START);
        running.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MediaBackend for OverlapProbe {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        self.inner.audio_codecs()
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        let _ = self.entered.send("video");
        Self::slow_start(&self.video_running, &self.video_overlap);
        self.inner.start_video(p)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        let _ = self.entered.send("audio");
        Self::slow_start(&self.audio_running, &self.audio_overlap);
        self.inner.start_audio()
    }
}

struct OverlapRig {
    host: Host,
    probe: Arc<OverlapProbe>,
    entered: mpsc::UnboundedReceiver<&'static str>,
    station: Arc<Identity>,
    extender: Arc<Identity>,
}

fn overlap_rig(dir: &std::path::Path) -> OverlapRig {
    let station = Arc::new(Identity::generate("station").unwrap());
    let extender = Arc::new(Identity::generate("extender").unwrap());
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    trust.add(extender.fingerprint, "extender");
    let (entered_tx, entered) = mpsc::unbounded_channel();
    let probe = Arc::new(OverlapProbe {
        inner: ec_core::media::SyntheticBackend::default(),
        video_running: Default::default(),
        video_overlap: Default::default(),
        audio_running: Default::default(),
        audio_overlap: Default::default(),
        entered: entered_tx,
    });
    let mut cfg = HostConfig::synthetic(displays(), dir.join("in"));
    cfg.backend = probe.clone();
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    OverlapRig { host, probe, entered, station, extender }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_video_start_waits_for_the_cancelled_start_of_the_same_display() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = overlap_rig(dir.path());
    let addr = rig.host.local_addr();
    let (a, _aev) = start_client(
        &rig.station,
        // Not activated: only the video start is under test, and an activation would
        // start audio too, racing it to the backend's first entry.
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![sub(0, 30)], false, dir.path()),
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rig.entered.recv()).await.unwrap(),
        Some("video")
    );
    // The first start is still inside the backend; its subscriber gives the display up.
    a.unsubscribe(0);
    while rig.host.assignment(0).is_some() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (b, mut bev) = start_client(
        &rig.extender,
        client_cfg(Role::Extender, addr, rig.host.fingerprint(), vec![sub(0, 30)], false, dir.path()),
    );
    wait_for(&mut bev, 10, "frames for the second subscriber", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;
    assert_eq!(
        rig.probe.video_overlap.load(Ordering::SeqCst),
        1,
        "two native starts of one display overlapped"
    );
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_audio_start_waits_for_the_cancelled_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = overlap_rig(dir.path());
    let addr = rig.host.local_addr();
    let (a, _aev) = start_client(
        &rig.station,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], true, dir.path()),
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rig.entered.recv()).await.unwrap(),
        Some("audio")
    );
    // Another station takes over while the first start is still inside the backend.
    a.activate(false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (b, mut bev) = start_client(
        &rig.extender,
        client_cfg(Role::Station, addr, rig.host.fingerprint(), vec![], true, dir.path()),
    );
    wait_for(&mut bev, 10, "audio for the second station", |e| {
        matches!(e, ClientEvent::Audio { .. }).then_some(())
    })
    .await;
    assert_eq!(rig.probe.audio_overlap.load(Ordering::SeqCst), 1, "two native audio starts overlapped");
    a.stop().await;
    b.stop().await;
    rig.host.shutdown().await;
}

fn cursor_event(event: &ClientEvent) -> Option<ClientEvent> {
    matches!(event, ClientEvent::CursorShape { .. } | ClientEvent::CursorState { .. }).then(|| event.clone())
}

/// The cursor events that arrive within `window`.
async fn cursor_events_within(
    events: &mut mpsc::UnboundedReceiver<ClientEvent>,
    window: Duration,
) -> Vec<ClientEvent> {
    let mut seen = Vec::new();
    let _ = tokio::time::timeout(window, async {
        while let Some(event) = events.recv().await {
            seen.extend(cursor_event(&event));
        }
    })
    .await;
    seen
}

#[tokio::test]
async fn client_cursor_gets_one_shape_then_states_and_a_station_that_does_not_ask_gets_none() {
    use ec_core::proto::msg::CursorMode;
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let host_addr = rig.host.local_addr();
    let fp = rig.host.fingerprint();
    // The station draws the cursor of display 0 itself; the extender, on display 1, does not.
    let (station, mut station_events) = ec_core::client::Client::start_with_wants(
        rig.station_id.clone(),
        client_cfg(Role::Station, host_addr, fp, vec![sub(0, 30)], true, dir.path()),
        [],
        [CursorMode { display_id: 0, client_side: true }],
    );
    let (extender, mut extender_events) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, host_addr, fp, vec![sub(1, 30)], true, dir.path()),
    );
    wait_for(&mut extender_events, 5, "extender frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 1, .. }).then_some(())
    })
    .await;

    // The shape comes first, once, then states that name it.
    let first = wait_for(&mut station_events, 5, "first cursor event", cursor_event).await;
    let ClientEvent::CursorShape { id, width, height, rgba, .. } = first else {
        panic!("the first cursor event must be the shape, got {first:?}");
    };
    assert_eq!((width, height, rgba.len()), (16, 16, 16 * 16 * 4));
    let events = cursor_events_within(&mut station_events, Duration::from_millis(1500)).await;
    // A second copy of the same shape (a resync racing the subscribe) is harmless; any other
    // shape or message is not.
    let states: Vec<_> = events
        .iter()
        .filter(|e| !matches!(e, ClientEvent::CursorShape { id: again, .. } if *again == id))
        .map(|e| match e {
            ClientEvent::CursorState { display_id, x, y, ref_width, ref_height, shape_id, visible } => {
                (*display_id, *x, *y, *ref_width, *ref_height, *shape_id, *visible)
            }
            other => panic!("only states follow the shape, got {other:?}"),
        })
        .collect();
    assert!(states.len() >= 20, "expected a steady stream of states, got {}", states.len());
    // The host sends at most one state per 8 ms, and the synthetic cursor moves every 16 ms.
    assert!(states.len() <= 1500 / 8 + 1, "{} states in 1.5 s is over the 8 ms limit", states.len());
    assert!(states.iter().all(|s| (s.0, s.3, s.4, s.5, s.6) == (0, 2560, 1440, id, true)));
    assert!(states.windows(2).any(|w| (w[0].1, w[0].2) != (w[1].1, w[1].2)), "the cursor never moved");

    let silent = cursor_events_within(&mut extender_events, Duration::from_millis(300)).await;
    assert!(silent.is_empty(), "a client that did not ask got cursor messages: {silent:?}");
    station.stop().await;
    extender.stop().await;
    rig.host.shutdown().await;
}

/// A backend whose cursor the test drives by hand. It hands the sender to the test and, like
/// a careless backend, returns a cursor even when the client did not ask for one.
struct HandCursor {
    feed: mpsc::UnboundedSender<mpsc::Sender<CursorUpdate>>,
    /// The video sender of the newest stream; the test drops it to end that stream.
    frames: Arc<std::sync::Mutex<Option<mpsc::Sender<ec_core::media::EncodedFrame>>>>,
}

impl MediaBackend for HandCursor {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![]
    }

    fn start_video(&self, _: &VideoParams) -> ec_core::Result<VideoStream> {
        let (frames_tx, frames) = mpsc::channel(4);
        let (updates, cursor) = mpsc::channel(256);
        self.feed.send(updates).unwrap();
        *self.frames.lock().unwrap() = Some(frames_tx);
        Ok(VideoStream {
            frames,
            keyframe_request: Arc::default(),
            guard: Box::new(()),
            cursor: Some(cursor),
        })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        Err(ec_core::Error::Protocol("no audio in this test".into()))
    }
}

fn arrow(id: u32) -> CursorUpdate {
    CursorUpdate::Shape { id, width: 2, height: 2, hot_x: 1, hot_y: 0, rgba: vec![id as u8; 16] }
}

fn at(x: u16) -> CursorUpdate {
    CursorUpdate::State { x, y: 5, ref_width: 100, ref_height: 50, shape_id: 1, visible: true }
}

async fn hand_cursor_station(
    mode: bool,
) -> (
    tempfile::TempDir,
    Host,
    mpsc::Sender<CursorUpdate>,
    ec_core::client::Client,
    mpsc::UnboundedReceiver<ClientEvent>,
) {
    let (dir, host, updates, client, events, _) = hand_cursor_station_ending(mode).await;
    (dir, host, updates, client, events)
}

type StreamSlot = Arc<std::sync::Mutex<Option<mpsc::Sender<ec_core::media::EncodedFrame>>>>;

/// Like [`hand_cursor_station`], plus the slot holding the video sender that keeps the stream alive.
async fn hand_cursor_station_ending(
    mode: bool,
) -> (
    tempfile::TempDir,
    Host,
    mpsc::Sender<CursorUpdate>,
    ec_core::client::Client,
    mpsc::UnboundedReceiver<ClientEvent>,
    StreamSlot,
) {
    use ec_core::proto::msg::CursorMode;
    let dir = tempfile::tempdir().unwrap();
    let station_id = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station_id.fingerprint, "station");
    let (tx, mut feeds) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    let slot: StreamSlot = Arc::default();
    cfg.backend = Arc::new(HandCursor { feed: tx, frames: slot.clone() });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    // Not activated: the host starts the stream paused.
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let (client, mut events) = ec_core::client::Client::start_with_wants(
        station_id,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![video], false, dir.path()),
        [],
        [CursorMode { display_id: 0, client_side: mode }],
    );
    let updates = tokio::time::timeout(Duration::from_secs(5), feeds.recv()).await.unwrap().unwrap();
    wait_for(&mut events, 5, "subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    (dir, host, updates, client, events, slot)
}

#[tokio::test]
async fn cursor_is_not_sent_while_paused_and_is_sent_again_on_activate() {
    let (_dir, host, updates, client, mut events) = hand_cursor_station(true).await;
    updates.send(arrow(1)).await.unwrap();
    updates.send(at(10)).await.unwrap();
    let silent = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(silent.is_empty(), "an unwatched station got cursor messages: {silent:?}");

    // Activating makes the host send what the cursor is now, shape first.
    client.activate(true);
    let seen = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(
        matches!(
            seen.as_slice(),
            [
                ClientEvent::CursorShape { id: 1, width: 2, height: 2, hot_x: 1, hot_y: 0, .. },
                ClientEvent::CursorState {
                    display_id: 0,
                    x: 10,
                    y: 5,
                    ref_width: 100,
                    ref_height: 50,
                    shape_id: 1,
                    visible: true
                },
            ]
        ),
        "{seen:?}"
    );

    // A burst is coalesced: the newest position arrives, not every one.
    for x in 20..70 {
        updates.send(at(x)).await.unwrap();
    }
    let seen = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(
        matches!(seen.last(), Some(ClientEvent::CursorState { x: 69, .. })),
        "the newest state must arrive last: {seen:?}"
    );
    assert!(seen.len() <= 6, "50 updates in a burst should coalesce, got {} messages", seen.len());

    // Back to unwatched: nothing more, then the same shape and the newest state on resume.
    client.activate(false);
    client.ping(1);
    wait_for(&mut events, 5, "pong", |e| matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())).await;
    updates.send(at(80)).await.unwrap();
    let silent = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(silent.is_empty(), "an unwatched station got cursor messages: {silent:?}");
    client.activate(true);
    let seen = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(
        matches!(
            seen.as_slice(),
            [ClientEvent::CursorShape { id: 1, .. }, ClientEvent::CursorState { x: 80, .. },]
        ),
        "{seen:?}"
    );
    client.stop().await;
    host.shutdown().await;
}

/// Whatever the backend sends in the instant the station deactivates must not arrive after the
/// host has answered the next message: the pause is final for the cursor, too.
#[tokio::test]
async fn no_cursor_update_follows_a_deactivate() {
    let (_dir, host, updates, client, mut events) = hand_cursor_station(true).await;
    client.activate(true);
    updates.send(arrow(1)).await.unwrap();
    for round in 0..15u32 {
        for x in 0..40 {
            updates.send(at(x)).await.unwrap();
        }
        client.activate(false);
        client.ping(round);
        wait_for(&mut events, 5, "pong", |e| {
            matches!(e, ClientEvent::Pong { seq, .. } if *seq == round).then_some(())
        })
        .await;
        for x in 40..80 {
            updates.send(at(x)).await.unwrap();
        }
        // A state the writer had already taken before the pause (x < 40) may still trail the
        // pong; one the backend produced after it (x >= 40) must not be written.
        let late = cursor_events_within(&mut events, Duration::from_millis(60)).await;
        assert!(
            late.iter().all(|e| matches!(e, ClientEvent::CursorState { x, .. } if *x < 40)),
            "round {round}: cursor updates after a deactivate: {late:?}"
        );
        client.activate(true);
        // The resume brings the newest state; let it settle before the next round.
        cursor_events_within(&mut events, Duration::from_millis(40)).await;
    }
    client.stop().await;
    host.shutdown().await;
}

/// The host does not write a cursor update for a display after it told the station that the
/// display's stream ended.
#[tokio::test]
async fn no_cursor_update_follows_a_stream_end() {
    let (_dir, host, updates, client, mut events, slot) = hand_cursor_station_ending(true).await;
    client.activate(true);
    updates.send(arrow(1)).await.unwrap();
    updates.send(at(1)).await.unwrap();
    wait_for(&mut events, 5, "first state", |e| matches!(e, ClientEvent::CursorState { .. }).then_some(()))
        .await;
    updates.send(at(2)).await.unwrap();
    drop(slot.lock().unwrap().take());
    wait_for(&mut events, 5, "stream end", |e| {
        matches!(e, ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    // The station subscribes again after 100 ms; until then the display has no cursor.
    let late = cursor_events_within(&mut events, Duration::from_millis(60)).await;
    assert!(late.is_empty(), "cursor updates after the stream ended: {late:?}");
    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn a_cursor_the_station_did_not_ask_for_is_not_forwarded() {
    let (_dir, host, updates, client, mut events) = hand_cursor_station(false).await;
    client.activate(true);
    // The receiver is dropped, so the backend's sender sees the channel close.
    tokio::time::timeout(Duration::from_secs(5), updates.closed()).await.unwrap();
    let seen = cursor_events_within(&mut events, Duration::from_millis(300)).await;
    assert!(seen.is_empty(), "{seen:?}");
    client.stop().await;
    host.shutdown().await;
}

/// A display that changes hands takes its cursor with it: the old owner gets no cursor message
/// after the takeover, the new owner gets the shape and the states.
#[tokio::test]
async fn a_takeover_moves_the_cursor_to_the_new_owner_only() {
    use ec_core::proto::msg::CursorMode;
    let dir = tempfile::tempdir().unwrap();
    let a_id = Arc::new(Identity::generate("a").unwrap());
    let b_id = Arc::new(Identity::generate("b").unwrap());
    let trust = TrustStore::new();
    trust.add(a_id.fingerprint, "a");
    trust.add(b_id.fingerprint, "b");
    let (tx, mut feeds) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("in"));
    cfg.backend = Arc::new(HandCursor { feed: tx, frames: Arc::default() });
    let (host, _events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust, LOOPBACK.parse().unwrap()).unwrap();
    let (addr, host_fp) = (host.local_addr(), host.fingerprint());
    let video = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let wants = [CursorMode { display_id: 0, client_side: true }];

    // A holds display 0 without showing the host.
    let (a, mut aev) = ec_core::client::Client::start_with_wants(
        a_id,
        client_cfg(Role::Station, addr, host_fp, vec![video.clone()], false, dir.path()),
        [],
        wants,
    );
    let a_updates = tokio::time::timeout(Duration::from_secs(5), feeds.recv()).await.unwrap().unwrap();
    wait_for(&mut aev, 5, "A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    a_updates.send(arrow(1)).await.unwrap();
    a_updates.send(at(10)).await.unwrap();

    // B shows the host and takes the display.
    let (b, mut bev) = ec_core::client::Client::start_with_wants(
        b_id,
        client_cfg(Role::Station, addr, host_fp, vec![video], true, dir.path()),
        [],
        wants,
    );
    let b_updates = tokio::time::timeout(Duration::from_secs(5), feeds.recv()).await.unwrap().unwrap();
    wait_for(&mut bev, 5, "B subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    wait_for(&mut aev, 5, "A told its stream ended", |e| {
        matches!(e, ClientEvent::HostError(m) if m.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    // The old stream's cursor feed is gone, and nothing it sent reaches A.
    let _ = a_updates.send(at(20)).await;
    let a_seen = cursor_events_within(&mut aev, Duration::from_millis(300)).await;
    assert!(a_seen.is_empty(), "the old owner got cursor messages after the takeover: {a_seen:?}");

    b_updates.send(arrow(2)).await.unwrap();
    b_updates.send(at(30)).await.unwrap();
    let b_seen = cursor_events_within(&mut bev, Duration::from_millis(300)).await;
    assert!(
        b_seen.iter().any(|e| matches!(e, ClientEvent::CursorShape { id: 2, .. }))
            && b_seen.iter().any(|e| matches!(e, ClientEvent::CursorState { x: 30, .. })),
        "the new owner must get the shape and the state: {b_seen:?}"
    );
    a.stop().await;
    b.stop().await;
    host.shutdown().await;
}

fn mirror_sub(display_id: u8, fps: u16) -> ec_core::proto::msg::Subscribe {
    ec_core::proto::msg::Subscribe { mirror: true, ..sub(display_id, fps) }
}

#[tokio::test]
async fn owner_and_mirror_both_receive_frames_and_mirror_input_and_audio_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let owner_fp = rig.station_id.fingerprint;
    let mirror_fp = rig.extender_id.fingerprint;

    let (owner, mut oev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("owner")),
    );
    wait_for(&mut oev, 5, "owner subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    // Let the owner receive at least two frames so the stream is past its initial keyframe.
    for _ in 0..2 {
        wait_for(&mut oev, 5, "owner frame", |e| {
            matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
        })
        .await;
    }

    // Even if a mirror asks to activate, it must not take ownership, active state, or audio.
    let (mirror, mut mev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![mirror_sub(0, 30)], true, &dir.path().join("mirror")),
    );
    wait_for(&mut mev, 5, "mirror subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(owner_fp));
    assert_eq!(rig.host.mirrors(0), vec![mirror_fp]);
    assert_eq!(rig.host.active_client(), Some(owner_fp));

    // Mirror gets a keyframe when joining, and both owner and mirror receive intact frames.
    wait_for(&mut mev, 5, "mirror join keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, intact: true, .. }).then_some(())
    })
    .await;
    for _ in 0..3 {
        wait_for(&mut mev, 5, "mirror frame", |e| {
            matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
        })
        .await;
        wait_for(&mut oev, 5, "owner frame", |e| {
            matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
        })
        .await;
    }

    // Mirror's KeyframeRequest reaches the backend and delivers a keyframe.
    tokio::time::sleep(Duration::from_millis(150)).await;
    drain(&mut rig.host_events);
    drain(&mut mev);
    mirror.request_keyframe(0);
    wait_for(&mut rig.host_events, 5, "mirror keyframe request", |e| {
        matches!(e, HostEvent::KeyframeRequested { client, display_id: 0 } if *client == mirror_fp)
            .then_some(())
    })
    .await;
    wait_for(&mut mev, 5, "mirror requested keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, intact: true, .. }).then_some(())
    })
    .await;

    // Input from a mirror is refused with NotSubscribed.
    mirror.send_input(0, key(0x41));
    wait_for(&mut mev, 5, "mirror input refused", |e| {
        matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::NotSubscribed).then_some(())
    })
    .await;
    wait_for(&mut rig.host_events, 5, "host rejected mirror input", |e| {
        matches!(e, HostEvent::InputRejected { client, display_id: 0 } if *client == mirror_fp).then_some(())
    })
    .await;

    // Owner gets audio; mirror gets none.
    wait_for(&mut oev, 5, "owner audio", |e| matches!(e, ClientEvent::Audio { .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !drain(&mut mev).iter().any(|e| matches!(e, ClientEvent::Audio { .. })),
        "mirror must not receive audio"
    );

    // Unsubscribe removes the mirror without disturbing the owner.
    mirror.unsubscribe(0);
    mirror.ping(77);
    wait_for(&mut mev, 5, "unsubscribe fence", |e| {
        matches!(e, ClientEvent::Pong { seq: 77, .. }).then_some(())
    })
    .await;
    assert!(rig.host.mirrors(0).is_empty());
    assert_eq!(rig.host.assignment(0), Some(owner_fp));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !drain(&mut mev).iter().any(|e| matches!(e, ClientEvent::Frame { .. })),
        "mirror still received frames after unsubscribe"
    );
    drain(&mut oev);
    wait_for(&mut oev, 5, "owner keeps streaming", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;

    mirror.stop().await;
    owner.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn mirror_waits_without_owner_and_resumes_when_a_new_owner_subscribes() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let mirror_fp = rig.extender_id.fingerprint;

    // Mirror subscribes while display 0 has no owner: accepted, waits with no frames.
    let (mirror, mut mev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![mirror_sub(0, 30)], false, &dir.path().join("mirror")),
    );
    wait_for(&mut mev, 5, "mirror subscribed with no owner", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), None);
    assert_eq!(rig.host.mirrors(0), vec![mirror_fp]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !drain(&mut mev).iter().any(|e| matches!(e, ClientEvent::Frame { .. })),
        "mirror received frames without an owner"
    );

    // First owner subscribes -> both owner and mirror receive frames.
    let (owner_a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("a")),
    );
    wait_for(&mut aev, 5, "owner A frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;
    wait_for(&mut mev, 5, "mirror frame from A", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;

    // Owner A leaves -> mirror stays attached, does not take over, waits with no frames.
    let owner_a_fp = rig.station_id.fingerprint;
    owner_a.stop().await;
    wait_for(&mut rig.host_events, 5, "owner A disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == owner_a_fp).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), None);
    assert_eq!(rig.host.mirrors(0), vec![mirror_fp]);
    drain(&mut mev);
    tokio::time::sleep(Duration::from_millis(150)).await;
    for e in drain(&mut mev) {
        assert!(!matches!(e, ClientEvent::Frame { .. }), "mirror got frames after owner left");
        assert!(
            !matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded),
            "mirror should not get StreamEnded when owner leaves"
        );
    }

    // New owner B subscribes -> mirror receives frames again.
    let owner_b_id = Arc::new(Identity::generate("station-b").unwrap());
    rig.host_trust.add(owner_b_id.fingerprint, "station-b");
    let (owner_b, mut bev) = start_client(
        &owner_b_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("b")),
    );
    wait_for(&mut bev, 5, "owner B frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;
    wait_for(&mut mev, 5, "mirror frame from B", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(owner_b_id.fingerprint));
    assert_eq!(rig.host.mirrors(0), vec![mirror_fp]);

    owner_b.stop().await;
    mirror.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn mirror_does_not_take_over_or_count_as_watched_for_takeover() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let owner_a_fp = rig.station_id.fingerprint;
    let mirror_fp = rig.extender_id.fingerprint;

    // Unwatched station A holds display 0 (paused).
    let (owner_a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], false, &dir.path().join("a")),
    );
    wait_for(&mut aev, 5, "owner A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;

    // Mirror attaches to display 0: must not take over from unwatched A.
    let (mirror, mut mev) = start_client(
        &rig.extender_id,
        client_cfg(Role::Extender, addr, host_fp, vec![mirror_sub(0, 30)], false, &dir.path().join("mirror")),
    );
    wait_for(&mut mev, 5, "mirror subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(owner_a_fp));
    assert_eq!(rig.host.mirrors(0), vec![mirror_fp]);

    // Watched station B takes display 0 from unwatched A; mirror does not block takeover.
    let owner_b_id = Arc::new(Identity::generate("station-b").unwrap());
    rig.host_trust.add(owner_b_id.fingerprint, "station-b");
    let (owner_b, mut bev) = start_client(
        &owner_b_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("b")),
    );
    wait_for(&mut aev, 5, "A StreamEnded", |e| {
        matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    wait_for(&mut bev, 5, "B frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;
    wait_for(&mut mev, 5, "mirror frame after takeover", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(owner_b_id.fingerprint));

    owner_b.stop().await;
    mirror.stop().await;
    owner_a.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn minor_3_client_never_sees_mirror_behavior_change() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();

    // Owner holds display 0.
    let (owner, mut oev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("owner")),
    );
    wait_for(&mut oev, 5, "owner subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;

    // A minor-3 peer cannot mirror even if a trailing `mirror = true` byte is present:
    // the host treats it as a normal subscribe and refuses it as taken.
    let mut old = raw_peer(&rig, 3).await;
    write_msg(&mut old.send, &Message::Subscribe(mirror_sub(0, 30))).await.unwrap();
    let seen = old.fence(1).await;
    assert!(
        seen.iter().any(|m| matches!(
            m,
            Message::SubscribeResult(SubscribeResult::Refused { display_id: 0, reason })
                if reason == ec_core::host::REFUSED_TAKEN
        )),
        "expected REFUSED_TAKEN for minor-3 peer, got {seen:?}"
    );
    assert!(rig.host.mirrors(0).is_empty());

    // A genuine shorter minor-3 Subscribe (without the appended mirror byte) works as before.
    let (id, full_payload) = Message::Subscribe(sub(1, 30)).encode_parts().unwrap();
    let old_payload = &full_payload[..full_payload.len() - 1];
    let frame = ec_core::proto::frame::encode_frame(id, old_payload).unwrap();
    old.send.write_all(&frame).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let msg = tokio::time::timeout_at(deadline, read_known(&mut old.recv))
            .await
            .expect("SubscribeResult in time")
            .unwrap()
            .expect("stream open")
            .expect("decodable");
        if matches!(msg, Message::SubscribeResult(SubscribeResult::Ok { display_id: 1 })) {
            break;
        }
    }
    assert!(rig.host.assignment(1).is_some());
    assert!(rig.host.mirrors(1).is_empty());
    let dgram = tokio::time::timeout(Duration::from_secs(5), old.conn.read_datagram())
        .await
        .expect("datagram in time")
        .unwrap();
    assert_eq!(dgram.get(1), Some(&1));

    old.conn.close(0u32.into(), b"");
    owner.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn refused_owner_that_switches_to_mirror_does_not_take_over_on_activate() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig(dir.path());
    let addr = rig.host.local_addr();
    let host_fp = rig.host.fingerprint();
    let owner_a_fp = rig.station_id.fingerprint;

    // Owner A is watched and owns display 0.
    let (owner_a, mut aev) = start_client(
        &rig.station_id,
        client_cfg(Role::Station, addr, host_fp, vec![sub(0, 30)], true, &dir.path().join("a")),
    );
    wait_for(&mut aev, 5, "owner A subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    assert_eq!(rig.host.assignment(0), Some(owner_a_fp));

    // B asks to own display 0 (refused because A is watched), then mirrors display 0 (accepted).
    let mut b = raw_peer(&rig, PROTOCOL_MINOR).await;
    write_msg(&mut b.send, &Message::Subscribe(sub(0, 30))).await.unwrap();
    let seen = b.fence(1).await;
    assert!(
        seen.iter().any(|m| matches!(
            m,
            Message::SubscribeResult(SubscribeResult::Refused { display_id: 0, reason })
                if reason == ec_core::host::REFUSED_TAKEN
        )),
        "expected REFUSED_TAKEN for B's owning request, got {seen:?}"
    );
    write_msg(&mut b.send, &Message::Subscribe(mirror_sub(0, 30))).await.unwrap();
    let seen = b.fence(2).await;
    assert!(
        seen.iter().any(|m| matches!(m, Message::SubscribeResult(SubscribeResult::Ok { display_id: 0 }))),
        "expected B's mirror subscribe to succeed, got {seen:?}"
    );
    assert_eq!(rig.host.assignment(0), Some(owner_a_fp));
    assert_eq!(rig.host.mirrors(0).len(), 1);
    let b_fp = rig.host.mirrors(0)[0];

    // A deactivates (unwatched), then B activates: B must remain a mirror, not take ownership.
    owner_a.activate(false);
    owner_a.ping(10);
    wait_for(&mut aev, 5, "A deactivate fence", |e| {
        matches!(e, ClientEvent::Pong { seq: 10, .. }).then_some(())
    })
    .await;
    drain(&mut aev);

    write_msg(&mut b.send, &Message::Activate).await.unwrap();
    let seen = b.fence(3).await;
    assert!(
        !seen.iter().any(|m| matches!(m, Message::SubscribeResult(_))),
        "activating a mirror must not trigger an owning subscribe, got {seen:?}"
    );
    assert_eq!(rig.host.assignment(0), Some(owner_a_fp));
    assert_eq!(rig.host.mirrors(0), vec![b_fp]);
    assert_ne!(rig.host.active_client(), Some(b_fp));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !drain(&mut aev)
            .iter()
            .any(|e| matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded)),
        "A must not lose ownership when mirror B activates"
    );

    b.conn.close(0u32.into(), b"");
    owner_a.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn slow_mirror_and_duplicate_mirror_subscribes_do_not_flood_keyframes() {
    // Part A: a slow mirror whose keyframes never fit in its send buffer must not make the
    // owner's stream all keyframes.
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let owner_id = Arc::new(Identity::generate("owner").unwrap());
    let mirror_id = Arc::new(Identity::generate("mirror").unwrap());
    let trust = TrustStore::new();
    trust.add(owner_id.fingerprint, "owner");
    trust.add(mirror_id.fingerprint, "mirror");
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.frame_bytes = 20_000;
    // At 100% FEC even the payload and parity alone exceed the host's queue.
    // At 0% the owner still has room for packet headers and audio.
    cfg.keyframe_bytes = ec_core::transport::HOST_DATAGRAM_SEND_BUFFER / 2 + 1;
    let (host, _hev) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let addr = host.local_addr();
    let host_fp = host.fingerprint();

    let owner_sub = ec_core::proto::msg::Subscribe { fec_percent: 0, ..sub(0, 60) };
    let (owner, mut oev) = start_client(
        &owner_id,
        client_cfg(Role::Station, addr, host_fp, vec![owner_sub], true, &dir.path().join("owner")),
    );
    wait_for(&mut oev, 5, "owner frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, intact: true, .. }).then_some(())
    })
    .await;

    let slow_mirror_sub = ec_core::proto::msg::Subscribe { fec_percent: 100, mirror: true, ..sub(0, 60) };
    let (mirror, mut mev) = start_client(
        &mirror_id,
        client_cfg(Role::Extender, addr, host_fp, vec![slow_mirror_sub], false, &dir.path().join("mirror")),
    );
    wait_for(&mut mev, 5, "slow mirror subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;

    drain(&mut oev);
    let mut keyframes = 0usize;
    let mut inter_frames = 0usize;
    for _ in 0..24 {
        let is_key = wait_for(&mut oev, 5, "owner frame with slow mirror", |e| match e {
            ClientEvent::Frame { display_id: 0, keyframe, intact: true, .. } => Some(*keyframe),
            _ => None,
        })
        .await;
        if is_key {
            keyframes += 1;
        } else {
            inter_frames += 1;
        }
    }
    assert!(
        inter_frames >= 10,
        "slow mirror turned owner stream into keyframes: {keyframes} keyframes, {inter_frames} inter-frames"
    );

    mirror.stop().await;
    owner.stop().await;
    host.shutdown().await;

    // Part B: duplicate mirror subscriptions are idempotent and rapid re-subscribes cannot
    // bypass the keyframe cooldown.
    let dir2 = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host2").unwrap();
    let owner_id = Arc::new(Identity::generate("owner2").unwrap());
    let mirror_id = Identity::generate("mirror2").unwrap();
    let trust = TrustStore::new();
    trust.add(owner_id.fingerprint, "owner2");
    trust.add(mirror_id.fingerprint, "mirror2");
    let (tx, mut streams) = mpsc::unbounded_channel();
    let mut cfg = HostConfig::synthetic(displays(), dir2.path().join("host-in"));
    cfg.backend = Arc::new(ControlledVideo(tx));
    let (host, _hev) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let addr = host.local_addr();
    let host_fp = host.fingerprint();

    let h264_sub = ec_core::proto::msg::Subscribe { codec: Codec::H264, ..sub(0, 60) };
    let h264_mirror = ec_core::proto::msg::Subscribe { mirror: true, ..h264_sub.clone() };
    let (owner, mut oev) = start_client(
        &owner_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264_sub], true, &dir2.path().join("owner")),
    );
    let ControlledStream { request, frames, .. } =
        tokio::time::timeout(Duration::from_secs(5), streams.recv()).await.unwrap().unwrap();
    wait_for(&mut oev, 5, "owner subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    request.store(false, Ordering::SeqCst);
    frames.send(encoded(b"init-key")).await.unwrap();
    wait_for(&mut oev, 5, "owner init frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;

    let ep = transport::client_endpoint(addr).unwrap();
    let conn = transport::connect(&ep, &mirror_id, Policy::Exactly(host_fp), addr).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_msg(
        &mut send,
        &Message::Hello(Hello {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            role: WireRole::Extender,
            device_name: "mirror2".into(),
            software: "test".into(),
        }),
    )
    .await
    .unwrap();
    let _ = read_known(&mut recv).await.unwrap();
    let _ = read_known(&mut recv).await.unwrap();
    let mut peer = RawPeer { conn, send, recv };
    peer.fence(0).await;

    // First mirror subscribe requests one keyframe.
    write_msg(&mut peer.send, &Message::Subscribe(h264_mirror.clone())).await.unwrap();
    let seen = peer.fence(1).await;
    assert!(
        seen.iter().any(|m| matches!(m, Message::SubscribeResult(SubscribeResult::Ok { display_id: 0 })))
    );
    assert!(request.swap(false, Ordering::SeqCst), "joining mirror should request a keyframe");

    // Deliver the requested keyframe so pending_since clears and cooldown begins.
    frames.send(encoded(b"join-key")).await.unwrap();
    wait_for(&mut oev, 5, "owner join keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, .. }).then_some(())
    })
    .await;

    // Duplicate mirror subscribes (both during and after cooldown) must be idempotent.
    for seq in 2..=4 {
        write_msg(&mut peer.send, &Message::Subscribe(h264_mirror.clone())).await.unwrap();
        let seen = peer.fence(seq).await;
        assert!(
            seen.iter().any(|m| matches!(m, Message::SubscribeResult(SubscribeResult::Ok { display_id: 0 })))
        );
        assert!(!request.load(Ordering::SeqCst), "duplicate mirror subscribe must not request a keyframe");
    }
    tokio::time::sleep(Duration::from_millis(130)).await;
    write_msg(&mut peer.send, &Message::Subscribe(h264_mirror.clone())).await.unwrap();
    peer.fence(5).await;
    assert!(
        !request.load(Ordering::SeqCst),
        "duplicate mirror subscribe after cooldown must remain idempotent"
    );

    // Unsubscribe + re-subscribe requests a keyframe once cooldown is clear...
    write_msg(&mut peer.send, &Message::Unsubscribe { display_id: 0 }).await.unwrap();
    write_msg(&mut peer.send, &Message::Subscribe(h264_mirror.clone())).await.unwrap();
    peer.fence(6).await;
    assert!(request.swap(false, Ordering::SeqCst), "fresh mirror join after cooldown requests a keyframe");
    frames.send(encoded(b"rejoin-key")).await.unwrap();
    wait_for(&mut oev, 5, "owner rejoin keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, .. }).then_some(())
    })
    .await;
    // ...but an immediate unsubscribe + re-subscribe inside the cooldown must NOT bypass it.
    write_msg(&mut peer.send, &Message::Unsubscribe { display_id: 0 }).await.unwrap();
    write_msg(&mut peer.send, &Message::Subscribe(h264_mirror)).await.unwrap();
    peer.fence(7).await;
    assert!(
        !request.load(Ordering::SeqCst),
        "repeated mirror unsubscribe/subscribe must not bypass keyframe cooldown"
    );

    // After the cooldown expires, even with no frames arriving (idle stream), the host's
    // periodic tick requests a keyframe for the waiting mirror so it can recover.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if request.swap(false, Ordering::SeqCst) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle mirror did not trigger a keyframe request after cooldown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    frames.send(encoded(b"recovery-key")).await.unwrap();
    wait_for(&mut oev, 5, "owner recovery keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, .. }).then_some(())
    })
    .await;
    let mut reassembler = ec_core::proto::media::Reassembler::new();
    let recovered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let dgram = peer.conn.read_datagram().await.unwrap();
            for ev in reassembler.push(&dgram) {
                if let ec_core::proto::media::MediaEvent::Frame(frame) = ev
                    && frame.stream == 0
                    && frame.keyframe
                    && frame.data == b"recovery-key"
                {
                    return frame;
                }
            }
        }
    })
    .await
    .expect("mirror did not receive recovery keyframe");
    assert_eq!(recovered.data, b"recovery-key");

    // One explicit refresh during the cooldown must survive an idle desktop
    // even if the mirror never repeats it. A delivered frame clears the debt.
    write_msg(&mut peer.send, &Message::KeyframeRequest { display_id: 0, last_good_frame: 0 }).await.unwrap();
    peer.fence(8).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !request.swap(false, Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deferred mirror refresh was lost");
    frames.send(encoded(b"refresh-key")).await.unwrap();
    wait_for(&mut oev, 5, "owner refresh keyframe", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, keyframe: true, .. }).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!request.load(Ordering::SeqCst), "a queued refresh must stop the retries");

    peer.conn.close(0u32.into(), b"");
    owner.stop().await;
    host.shutdown().await;
}

struct MultiCodecVideo;

impl MediaBackend for MultiCodecVideo {
    fn video_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264, Codec::Hevc]
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        let keyframe_request = Arc::new(AtomicBool::new(true));
        let req = keyframe_request.clone();
        let paused = p.control.paused.clone();
        let tag = match p.codec {
            Codec::H264 => b"h264-frame".as_slice(),
            Codec::Hevc => b"hevc-frame".as_slice(),
            _ => b"other".as_slice(),
        };
        let (tx, frames) = mpsc::channel(4);
        let handle = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(16));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if paused.load(Ordering::SeqCst) {
                    continue;
                }
                let keyframe = req.swap(false, Ordering::SeqCst);
                let frame = EncodedFrame {
                    data: Bytes::from_static(tag),
                    keyframe,
                    pts_us: ec_core::clock::now_us(),
                };
                if tx.try_send(frame).is_err() && tx.is_closed() {
                    break;
                }
            }
        });
        struct AbortGuard(tokio::task::AbortHandle);
        impl Drop for AbortGuard {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        Ok(VideoStream {
            frames,
            keyframe_request,
            guard: Box::new(AbortGuard(handle.abort_handle())),
            cursor: None,
        })
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        Err(ec_core::Error::Protocol("no audio".into()))
    }
}

#[tokio::test]
async fn mirror_codec_must_match_owner_and_mismatched_new_owner_ends_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let owner_a_id = Arc::new(Identity::generate("owner-a").unwrap());
    let owner_c_id = Arc::new(Identity::generate("owner-c").unwrap());
    let mirror_b_id = Arc::new(Identity::generate("mirror-b").unwrap());
    let mirror_d_id = Arc::new(Identity::generate("mirror-d").unwrap());
    let trust = TrustStore::new();
    for id in [&owner_a_id, &owner_c_id, &mirror_b_id, &mirror_d_id] {
        trust.add(id.fingerprint, &id.name);
    }
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.backend = Arc::new(MultiCodecVideo);
    let (host, mut hev) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let addr = host.local_addr();
    let host_fp = host.fingerprint();

    let h264 = |display_id, mirror| ec_core::proto::msg::Subscribe {
        display_id,
        codec: Codec::H264,
        max_fps: 60,
        fec_percent: 20,
        mirror,
    };
    let hevc = |display_id, mirror| ec_core::proto::msg::Subscribe {
        display_id,
        codec: Codec::Hevc,
        max_fps: 60,
        fec_percent: 20,
        mirror,
    };

    // 1. Owner A holds display 0 with H264.
    let (owner_a, mut aev) = start_client(
        &owner_a_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264(0, false)], true, &dir.path().join("a")),
    );
    wait_for(&mut aev, 5, "owner A H264 frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;

    // Mirror asking for HEVC is refused with a clear reason.
    let (bad_mirror, mut bad_ev) = start_client(
        &mirror_b_id,
        client_cfg(Role::Extender, addr, host_fp, vec![hevc(0, true)], false, &dir.path().join("bad")),
    );
    let reason = wait_for(&mut bad_ev, 5, "mismatched mirror refused", |e| match e {
        ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 0, reason }) => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert!(
        reason.contains("H264") && reason.contains("Hevc"),
        "expected refusal reason to explain codec mismatch, got: {reason}"
    );
    assert!(host.mirrors(0).is_empty());
    bad_mirror.stop().await;
    wait_for(&mut hev, 5, "bad mirror disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == mirror_b_id.fingerprint)
            .then_some(())
    })
    .await;

    // Mirror asking for matching H264 is accepted and receives H264 frames.
    let (mirror_b, mut bev) = start_client(
        &mirror_b_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264(0, true)], false, &dir.path().join("b")),
    );
    wait_for(&mut bev, 5, "matching mirror subscribed", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 0 })).then_some(())
    })
    .await;
    let data = wait_for(&mut bev, 5, "mirror H264 frame", |e| match e {
        ClientEvent::Frame { display_id: 0, data, .. } => Some(data.clone()),
        _ => None,
    })
    .await;
    assert_eq!(&data[..], b"h264-frame");

    // 2. Owner A leaves; mirror B stays waiting. Then Owner C starts with HEVC -> mirror B
    //    gets Error::StreamEnded and is removed without receiving HEVC frames.
    owner_a.stop().await;
    wait_for(&mut hev, 5, "owner A disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == owner_a_id.fingerprint)
            .then_some(())
    })
    .await;
    assert_eq!(host.mirrors(0), vec![mirror_b_id.fingerprint]);
    drain(&mut bev);

    let (owner_c, mut cev) = start_client(
        &owner_c_id,
        client_cfg(Role::Station, addr, host_fp, vec![hevc(0, false)], true, &dir.path().join("c")),
    );
    wait_for(&mut cev, 5, "owner C HEVC frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;
    wait_for(&mut bev, 5, "mirror B StreamEnded on codec mismatch", |e| {
        matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    assert!(host.mirrors(0).is_empty());
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !drain(&mut bev)
            .iter()
            .any(|e| matches!(e, ClientEvent::Frame { data, .. } if &data[..] == b"hevc-frame")),
        "H264 mirror must never receive HEVC frames"
    );

    // 3. A mirror waiting with no owner on display 1 is accepted, and checked when an owner appears.
    //    First: mismatched H264 owner ends the waiting HEVC mirror with StreamEnded.
    let (mirror_d, mut dev) = start_client(
        &mirror_d_id,
        client_cfg(Role::Station, addr, host_fp, vec![hevc(1, true)], false, &dir.path().join("d")),
    );
    wait_for(&mut dev, 5, "waiting mirror D accepted", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 1 })).then_some(())
    })
    .await;
    assert_eq!(host.mirrors(1), vec![mirror_d_id.fingerprint]);

    let (owner_1_h264, mut o1ev) = start_client(
        &owner_a_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264(1, false)], true, &dir.path().join("o1a")),
    );
    wait_for(&mut o1ev, 5, "owner 1 H264 frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 1, .. }).then_some(())
    })
    .await;
    wait_for(&mut dev, 5, "waiting mirror D StreamEnded on mismatched owner", |e| {
        matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    assert!(host.mirrors(1).is_empty());
    owner_1_h264.stop().await;
    mirror_d.stop().await;
    wait_for(&mut hev, 5, "owner 1 H264 disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == owner_a_id.fingerprint)
            .then_some(())
    })
    .await;
    wait_for(&mut hev, 5, "mirror D disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == mirror_d_id.fingerprint)
            .then_some(())
    })
    .await;

    //    Second: waiting HEVC mirror + matching HEVC owner -> mirror receives HEVC frames.
    let (mirror_d2, mut d2ev) = start_client(
        &mirror_d_id,
        client_cfg(Role::Station, addr, host_fp, vec![hevc(1, true)], false, &dir.path().join("d2")),
    );
    wait_for(&mut d2ev, 5, "waiting mirror D2 accepted", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Ok { display_id: 1 })).then_some(())
    })
    .await;
    let (owner_1_hevc, mut o1hev) = start_client(
        &owner_a_id,
        client_cfg(Role::Station, addr, host_fp, vec![hevc(1, false)], true, &dir.path().join("o1b")),
    );
    wait_for(&mut o1hev, 5, "owner 1 HEVC frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 1, .. }).then_some(())
    })
    .await;
    let d_data = wait_for(&mut d2ev, 5, "waiting mirror D2 HEVC frame", |e| match e {
        ClientEvent::Frame { display_id: 1, data, .. } => Some(data.clone()),
        _ => None,
    })
    .await;
    assert_eq!(&d_data[..], b"hevc-frame");

    owner_1_hevc.stop().await;
    owner_c.stop().await;
    mirror_b.stop().await;
    mirror_d2.stop().await;
    host.shutdown().await;
}

struct MultiCodecAudioVideo;

impl MediaBackend for MultiCodecAudioVideo {
    fn video_codecs(&self) -> Vec<Codec> {
        MultiCodecVideo.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Synthetic]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        MultiCodecVideo.start_video(p)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        ec_core::media::SyntheticBackend::default().start_audio()
    }
}

#[tokio::test]
async fn evicted_mirror_activate_does_not_steal_active_client_or_audio() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let owner_a_id = Arc::new(Identity::generate("owner-a").unwrap());
    let mirror_b_id = Arc::new(Identity::generate("mirror-b").unwrap());
    let owner_c_id = Arc::new(Identity::generate("owner-c").unwrap());
    let trust = TrustStore::new();
    for id in [&owner_a_id, &mirror_b_id, &owner_c_id] {
        trust.add(id.fingerprint, &id.name);
    }
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.clipboard = true;
    cfg.backend = Arc::new(MultiCodecAudioVideo);
    let (host, mut hev) = Host::start(cfg, host_id, trust, LOOPBACK.parse().unwrap()).unwrap();
    let addr = host.local_addr();
    let host_fp = host.fingerprint();

    let h264 = |mirror| ec_core::proto::msg::Subscribe {
        display_id: 0,
        codec: Codec::H264,
        max_fps: 60,
        fec_percent: 20,
        mirror,
    };
    let hevc = |mirror| ec_core::proto::msg::Subscribe {
        display_id: 0,
        codec: Codec::Hevc,
        max_fps: 60,
        fec_percent: 20,
        mirror,
    };

    // Owner A holds display 0 with H264, and mirror B mirrors it with H264.
    let (owner_a, mut aev) = start_client(
        &owner_a_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264(false)], true, &dir.path().join("a")),
    );
    wait_for(&mut aev, 5, "owner A H264 frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;

    let (mirror_b, mut bev) = start_client(
        &mirror_b_id,
        client_cfg(Role::Station, addr, host_fp, vec![h264(true)], false, &dir.path().join("b")),
    );
    wait_for(&mut bev, 5, "mirror B H264 frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, data, .. } if &data[..] == b"h264-frame")
            .then_some(())
    })
    .await;
    assert_eq!(host.mirrors(0), vec![mirror_b_id.fingerprint]);

    // Owner A leaves; new owner C starts with HEVC, evicting mirror B with StreamEnded.
    owner_a.stop().await;
    wait_for(&mut hev, 5, "owner A disconnected", |e| {
        matches!(e, HostEvent::ClientDisconnected { client } if *client == owner_a_id.fingerprint)
            .then_some(())
    })
    .await;
    drain(&mut bev);

    let (owner_c, mut cev) = start_client(
        &owner_c_id,
        client_cfg(Role::Station, addr, host_fp, vec![hevc(false)], true, &dir.path().join("c")),
    );
    wait_for(&mut cev, 5, "owner C HEVC frame", |e| {
        matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
    })
    .await;
    wait_for(&mut cev, 5, "owner C audio", |e| matches!(e, ClientEvent::Audio { .. }).then_some(())).await;
    wait_for(&mut bev, 5, "mirror B StreamEnded on codec mismatch", |e| {
        matches!(e, ClientEvent::HostError(err) if err.code == ErrorCode::StreamEnded).then_some(())
    })
    .await;
    assert!(host.mirrors(0).is_empty());
    assert_eq!(host.active_client(), Some(owner_c_id.fingerprint));

    // Mirror B sends Activate after codec eviction: active client, audio, and clipboard
    // routing must stay with owner C.
    drain(&mut hev);
    drain(&mut bev);
    drain(&mut cev);
    mirror_b.activate(true);
    mirror_b.ping(99);
    wait_for(&mut bev, 5, "mirror B activate fence", |e| {
        matches!(e, ClientEvent::Pong { seq: 99, .. }).then_some(())
    })
    .await;

    assert_eq!(
        host.active_client(),
        Some(owner_c_id.fingerprint),
        "evicted mirror must not steal active client on Activate"
    );
    assert_eq!(host.assignment(0), Some(owner_c_id.fingerprint));
    assert!(
        !drain(&mut hev)
            .iter()
            .any(|e| matches!(e, HostEvent::Activated { client } if *client == mirror_b_id.fingerprint)),
        "evicted mirror must not emit HostEvent::Activated"
    );
    wait_for(&mut cev, 5, "owner C keeps receiving audio", |e| {
        matches!(e, ClientEvent::Audio { .. }).then_some(())
    })
    .await;

    let active = host.active_client().expect("owner C stays active");
    assert_eq!(active, owner_c_id.fingerprint);
    assert!(host.send_clipboard_text(&active, "clip-for-c"));
    wait_for(&mut cev, 5, "owner C receives clipboard", |e| {
        matches!(e, ClientEvent::ClipboardText { text, .. } if text == "clip-for-c").then_some(())
    })
    .await;

    tokio::time::sleep(Duration::from_millis(80)).await;
    let b_after = drain(&mut bev);
    assert!(
        !b_after.iter().any(|e| matches!(
            e,
            ClientEvent::Audio { .. } | ClientEvent::ClipboardText { .. } | ClientEvent::Frame { .. }
        )),
        "evicted mirror must not receive audio, clipboard, or frames: {b_after:?}"
    );

    owner_c.stop().await;
    mirror_b.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn client_sends_four_field_subscribe_to_minor_3_host() {
    use ec_core::proto::frame::{FrameHeader, HEADER_LEN};
    use ec_core::proto::msg::{Capabilities, ClipboardCaps, type_id};

    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("old-host").unwrap();
    let client_id = Arc::new(Identity::generate("client").unwrap());
    let trust = TrustStore::new();
    trust.add(client_id.fingerprint, "client");
    let server_ep = transport::server_endpoint(
        LOOPBACK.parse().unwrap(),
        &host_id,
        Policy::Trusted { trust, allow_unknown: Arc::new(AtomicBool::new(false)) },
    )
    .unwrap();
    let addr = server_ep.local_addr().unwrap();
    let host_fp = host_id.fingerprint;

    let (payload_tx, mut payload_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let server = tokio::spawn(async move {
        let conn = server_ep.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let Some(Ok(Message::Hello(_))) = read_known(&mut recv).await.unwrap() else {
            panic!("expected client Hello");
        };
        write_msg(
            &mut send,
            &Message::Hello(Hello {
                proto_major: PROTOCOL_MAJOR,
                proto_minor: 3,
                role: WireRole::Host,
                device_name: "old-host".into(),
                software: "test 0.3".into(),
            }),
        )
        .await
        .unwrap();
        write_msg(
            &mut send,
            &Message::Capabilities(Capabilities {
                displays: displays(),
                video_codecs: vec![Codec::Synthetic],
                audio_codecs: vec![AudioCodec::Synthetic],
                input_kinds: 0,
                audio_out: false,
                microphone: false,
                clipboard: ClipboardCaps { text: false, image: false, files: false, max_file_bytes: 0 },
                camera_input: false,
            }),
        )
        .await
        .unwrap();

        let mut subs_seen = 0usize;
        loop {
            let mut hdr = [0u8; HEADER_LEN];
            if recv.read_exact(&mut hdr).await.is_err() {
                break;
            }
            let h = FrameHeader::parse(&hdr).unwrap();
            let mut payload = vec![0u8; h.len as usize];
            recv.read_exact(&mut payload).await.unwrap();
            if h.type_id == type_id::SUBSCRIBE {
                subs_seen += 1;
                let _ = payload_tx.send(payload);
                if subs_seen == 1 {
                    // Accept, then end the stream so the client takes the resubscribe path too.
                    write_msg(&mut send, &Message::SubscribeResult(SubscribeResult::Ok { display_id: 0 }))
                        .await
                        .unwrap();
                    write_msg(
                        &mut send,
                        &Message::Error(ErrorMsg {
                            code: ErrorCode::StreamEnded,
                            detail: "capture ended".into(),
                        }),
                    )
                    .await
                    .unwrap();
                } else {
                    break;
                }
            }
        }
        conn.close(0u32.into(), b"done");
        server_ep.wait_idle().await;
    });

    let want = ec_core::proto::msg::Subscribe {
        display_id: 0,
        codec: Codec::Synthetic,
        max_fps: 60,
        fec_percent: 20,
        mirror: false,
    };
    let (_, full_payload) = Message::Subscribe(want.clone()).encode_parts().unwrap();
    // Exact four-field minor-3 postcard encoding: display_id=0, Codec::Synthetic=3, max_fps=60, fec=20.
    let expected_v3_payload = vec![0u8, 3u8, 60u8, 20u8];
    assert_eq!(expected_v3_payload.as_slice(), &full_payload[..full_payload.len() - 1]);

    let (client, mut cev) = start_client(
        &client_id,
        client_cfg(
            Role::Extender,
            addr,
            host_fp,
            vec![want, mirror_sub(1, 30)],
            false,
            &dir.path().join("client"),
        ),
    );
    // Mirror subscription is refused locally for a minor-3 host and never sent on the wire.
    wait_for(&mut cev, 5, "mirror refused locally", |e| {
        matches!(e, ClientEvent::Subscribed(SubscribeResult::Refused { display_id: 1, .. })).then_some(())
    })
    .await;

    let first_payload = tokio::time::timeout(Duration::from_secs(5), payload_rx.recv())
        .await
        .expect("initial Subscribe payload")
        .unwrap();
    assert_eq!(
        first_payload, expected_v3_payload,
        "initial Subscribe to minor-3 host must use four-field encoding"
    );

    let resub_payload = tokio::time::timeout(Duration::from_secs(5), payload_rx.recv())
        .await
        .expect("resubscribe Subscribe payload")
        .unwrap();
    assert_eq!(
        resub_payload, expected_v3_payload,
        "resubscribe Subscribe to minor-3 host must use four-field encoding"
    );

    client.stop().await;
    server.await.unwrap();
}

#[tokio::test]
async fn revoking_both_parked_and_active_sessions_disconnects_immediately_and_blocks_clipboard() {
    let dir = tempfile::tempdir().unwrap();
    let active_id = Arc::new(Identity::generate("active-station").unwrap());
    let parked_id = Arc::new(Identity::generate("parked-station").unwrap());
    let trust = TrustStore::new();
    trust.add(active_id.fingerprint, "active-station");
    trust.add(parked_id.fingerprint, "parked-station");

    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.clipboard = true;
    let (host, mut host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust.clone(), LOOPBACK.parse().unwrap())
            .unwrap();

    let (active, mut a_ev) = start_client(
        &active_id,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 60)], true, dir.path()),
    );
    let (parked, mut p_ev) = start_client(
        &parked_id,
        client_cfg(Role::Station, host.local_addr(), host.fingerprint(), vec![sub(0, 60)], false, dir.path()),
    );

    wait_for(&mut a_ev, 5, "active connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(()))
        .await;
    wait_for(&mut p_ev, 5, "parked connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(()))
        .await;
    wait_for(&mut host_events, 5, "active activated", |e| {
        matches!(e, HostEvent::Activated { client } if *client == active_id.fingerprint).then_some(())
    })
    .await;

    // 1. Revoke the parked (unwatched) station: it must drop immediately and never reconnect.
    host.revoke(&parked_id.fingerprint);
    wait_for(&mut p_ev, 5, "parked disconnected on revoke", |e| {
        matches!(e, ClientEvent::Disconnected { .. }).then_some(())
    })
    .await;
    // Active station stays connected and unaffected.
    active.ping(7);
    wait_for(&mut a_ev, 5, "active pong", |e| matches!(e, ClientEvent::Pong { seq: 7, .. }).then_some(()))
        .await;

    // 2. Revoke the active station and send clipboard immediately after: must drop and not deliver.
    host.revoke(&active_id.fingerprint);
    let _ = active.send_clipboard_text("secret-after-revoke");
    wait_for(&mut a_ev, 5, "active disconnected on revoke", |e| {
        matches!(e, ClientEvent::Disconnected { .. }).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(ev) = host_events.try_recv() {
        assert!(
            !matches!(ev, HostEvent::ClipboardText { text, .. } if text == "secret-after-revoke"),
            "revoked active station delivered clipboard text"
        );
    }

    parked.stop().await;
    active.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn camera_start_is_capped_per_session_and_recovers_after_stop() {
    use ec_core::proto::msg::CameraStart;
    let dir = tempfile::tempdir().unwrap();
    let phone = Arc::new(Identity::generate("phone").unwrap());
    let trust = TrustStore::new();
    trust.add(phone.fingerprint, "phone");

    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.camera_input = true;
    let (host, mut host_events) =
        Host::start(cfg, Identity::generate("host").unwrap(), trust.clone(), LOOPBACK.parse().unwrap())
            .unwrap();

    let (client, mut cev) = start_client(
        &phone,
        client_cfg(Role::Extender, host.local_addr(), host.fingerprint(), vec![], false, dir.path()),
    );
    wait_for(&mut cev, 5, "phone connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(()))
        .await;

    for id in 0..8u8 {
        client.camera_start(CameraStart {
            camera_id: id,
            codec: Codec::Synthetic,
            width: 640,
            height: 480,
            fps: 30,
        });
    }
    client.ping(1);
    wait_for(&mut cev, 5, "pong after burst", |e| {
        matches!(e, ClientEvent::Pong { seq: 1, .. }).then_some(())
    })
    .await;

    let mut started = Vec::new();
    while let Ok(ev) = host_events.try_recv() {
        if let HostEvent::CameraStarted { info, .. } = ev {
            started.push(info.camera_id);
        }
    }
    assert_eq!(started, vec![0, 1, 2, 3], "host must cap simultaneous cameras per session at 4");

    // Stopping one frees a slot for camera 4.
    client.camera_stop(0);
    client.camera_start(CameraStart {
        camera_id: 4,
        codec: Codec::Synthetic,
        width: 640,
        height: 480,
        fps: 30,
    });
    wait_for(&mut host_events, 5, "camera 4 started after stop", |e| {
        matches!(e, HostEvent::CameraStarted { info, .. } if info.camera_id == 4).then_some(())
    })
    .await;

    // Verify via a raw peer that CameraStop retires and resets the camera's reassembler:
    // send frame index 5 + an incomplete shard of index 6, stop camera 4 without any trailing
    // datagrams, restart camera 4, and send frame index 0 — it can only deliver if the prior
    // reassembler (whose last_done was 5) was retired and replaced on CameraStop/CameraStart.
    let raw_id = Identity::generate("raw-cam").unwrap();
    trust.add(raw_id.fingerprint, "raw-cam");
    let addr = host.local_addr();
    let host_fp = host.fingerprint();
    let ep = transport::client_endpoint(addr).unwrap();
    let conn = transport::connect(&ep, &raw_id, Policy::Exactly(host_fp), addr).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_msg(
        &mut send,
        &Message::Hello(Hello {
            proto_major: PROTOCOL_MAJOR,
            proto_minor: PROTOCOL_MINOR,
            role: WireRole::Extender,
            device_name: "raw-cam".into(),
            software: "test".into(),
        }),
    )
    .await
    .unwrap();
    let _ = read_known(&mut recv).await.unwrap();
    let _ = read_known(&mut recv).await.unwrap();
    let cam4 = CameraStart { camera_id: 4, codec: Codec::Synthetic, width: 640, height: 480, fps: 30 };
    write_msg(&mut send, &Message::CameraStart(cam4)).await.unwrap();
    wait_for(&mut host_events, 5, "raw camera 4 started", |e| {
        matches!(e, HostEvent::CameraStarted { client: c, info } if *c == raw_id.fingerprint && info.camera_id == 4).then_some(())
    })
    .await;
    let frame5 = ec_core::proto::media::packetize(
        ec_core::proto::media::FrameMeta {
            kind: ec_core::proto::media::MediaKind::Camera,
            stream: 4,
            frame_index: 5,
            flags: ec_core::proto::media::FLAG_KEYFRAME,
            pts_us: 1_000,
        },
        &[0xaa; 64],
        0,
        0,
        1_100,
    )
    .unwrap();
    for d in frame5 {
        conn.send_datagram(d.into()).unwrap();
    }
    wait_for(&mut host_events, 5, "raw camera 4 frame 5", |e| {
        matches!(e, HostEvent::CameraFrame { client: c, camera_id: 4, index: 5, .. } if *c == raw_id.fingerprint).then_some(())
    })
    .await;
    // Leave an incomplete frame 6 buffered in camera 4's reassembler before stopping it.
    let partial6 = ec_core::proto::media::packetize(
        ec_core::proto::media::FrameMeta {
            kind: ec_core::proto::media::MediaKind::Camera,
            stream: 4,
            frame_index: 6,
            flags: 0,
            pts_us: 1_500,
        },
        &vec![0xab; 8_000],
        0,
        0,
        1_100,
    )
    .unwrap();
    conn.send_datagram(partial6[0].clone().into()).unwrap();
    write_msg(&mut send, &Message::CameraStop { camera_id: 4 }).await.unwrap();
    wait_for(&mut host_events, 5, "raw camera 4 stopped", |e| {
        matches!(e, HostEvent::CameraStopped { client: c, camera_id: 4 } if *c == raw_id.fingerprint)
            .then_some(())
    })
    .await;
    write_msg(&mut send, &Message::CameraStart(cam4)).await.unwrap();
    wait_for(&mut host_events, 5, "raw camera 4 restarted", |e| {
        matches!(e, HostEvent::CameraStarted { client: c, info } if *c == raw_id.fingerprint && info.camera_id == 4).then_some(())
    })
    .await;
    let frame0 = ec_core::proto::media::packetize(
        ec_core::proto::media::FrameMeta {
            kind: ec_core::proto::media::MediaKind::Camera,
            stream: 4,
            frame_index: 0,
            flags: ec_core::proto::media::FLAG_KEYFRAME,
            pts_us: 2_000,
        },
        &[0xbb; 64],
        0,
        0,
        1_100,
    )
    .unwrap();
    for d in frame0 {
        conn.send_datagram(d.into()).unwrap();
    }
    wait_for(&mut host_events, 5, "raw camera 4 frame 0 after restart", |e| {
        matches!(e, HostEvent::CameraFrame { client: c, camera_id: 4, index: 0, .. } if *c == raw_id.fingerprint).then_some(())
    })
    .await;
    conn.close(0u32.into(), b"done");

    client.stop().await;
    host.shutdown().await;
}

#[tokio::test]
async fn station_survives_rapid_host_restart_storm_and_resumes_video() {
    let dir = tempfile::tempdir().unwrap();
    let host_id_dir = dir.path().join("host-id");
    let host_id = Identity::generate("host").unwrap();
    host_id.save(&host_id_dir).unwrap();
    let host_fp = host_id.fingerprint;
    let station_id = Arc::new(Identity::generate("station").unwrap());
    let trust = TrustStore::new();
    trust.add(station_id.fingerprint, "station");

    let make_cfg = || {
        let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
        cfg.frame_bytes = 4_096;
        cfg.keyframe_bytes = 16_384;
        cfg
    };
    let (first_host, _hev) =
        Host::start(make_cfg(), host_id, trust.clone(), LOOPBACK.parse().unwrap()).unwrap();
    let addr = first_host.local_addr();
    let mut host = Some(first_host);

    let mut ccfg = client_cfg(Role::Station, addr, host_fp, vec![sub(0, 60)], true, dir.path());
    ccfg.reconnect = true;
    let (client, mut cev) = start_client(&station_id, ccfg);

    for round in 0..3 {
        wait_for(&mut cev, 5, &format!("video frame round {round}"), |e| {
            matches!(e, ClientEvent::Frame { display_id: 0, .. }).then_some(())
        })
        .await;
        if round < 2 {
            let old = host.take().unwrap();
            old.shutdown().await;
            drop(old);
            wait_for(&mut cev, 5, &format!("disconnect round {round}"), |e| {
                matches!(e, ClientEvent::Disconnected { .. }).then_some(())
            })
            .await;
            // Allow aborted accept/session tasks a tick to drop their cloned UDP socket handle.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let restarted = loop {
                match Host::start(make_cfg(), Identity::load(&host_id_dir).unwrap(), trust.clone(), addr) {
                    Ok((h, _hev2)) => break h,
                    Err(ec_core::Error::Io(e))
                        if e.kind() == std::io::ErrorKind::AddrInUse
                            && tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => panic!("failed to restart host on {addr}: {e}"),
                }
            };
            host = Some(restarted);
        }
    }

    client.stop().await;
    if let Some(h) = host {
        h.shutdown().await;
    }
}
