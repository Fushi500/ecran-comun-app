//! The Android core against a synthetic host on loopback. Plain `#[test]`s: `Core` owns
//! its own runtime, so the host runs on a runtime the test owns.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ec_android::session::{
    CameraCodec, CodecChoice, Core, HostEntry, Next, Session, SessionOptions, SessionRole,
};
use ec_core::host::HostEvent;
use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::media::InputSink;
use ec_core::proto::input::{Input, InputEvent, KeyAction};
use ec_core::proto::msg::{CameraStart, Codec, DisplayInfo};
use ec_core::trust::TrustStore;
use tokio::runtime::Runtime;

struct Recorder(Mutex<Sender<InputEvent>>);

impl InputSink for Recorder {
    fn inject(&self, ev: &InputEvent) {
        let _ = self.0.lock().unwrap().send(ev.clone());
    }
}

struct Rig {
    rt: Runtime,
    host: Host,
    input: Receiver<InputEvent>,
    events: tokio::sync::mpsc::UnboundedReceiver<ec_core::host::HostEvent>,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn addr(&self) -> SocketAddr {
        self.host.local_addr()
    }

    fn pin(&self) -> String {
        let _enter = self.rt.enter();
        self.host.open_pairing(Duration::from_secs(60))
    }

    fn shutdown(self) {
        self.rt.block_on(self.host.shutdown());
    }
}

fn displays() -> Vec<DisplayInfo> {
    let display = |id, name: &str, width, height, is_virtual| DisplayInfo {
        id,
        name: name.into(),
        width,
        height,
        refresh_hz: 60,
        is_virtual,
    };
    vec![display(0, "main", 2560, 1440, false), display(1, "laptop", 1920, 1200, true)]
}

fn rig() -> Rig {
    rig_with_camera(false)
}

fn rig_with_camera(camera_input: bool) -> Rig {
    // Two workers, like the app's own runtime: nextest runs every test in its own process at
    // once, and a runtime per CPU in each one runs out of threads under the CI's task limit.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (tx, input) = channel();
    let mut cfg = HostConfig::synthetic(displays(), dir.path().join("host-in"));
    cfg.input = Some(Arc::new(Recorder(Mutex::new(tx))));
    cfg.camera_input = camera_input;
    let (host, events) = rt
        .block_on(async {
            Host::start(
                cfg,
                Identity::generate("test-host").unwrap(),
                TrustStore::new(),
                "127.0.0.1:0".parse().unwrap(),
            )
        })
        .unwrap();
    Rig { rt, host, input, events, _dir: dir }
}

fn paired(rig: &Rig, state: &Path) -> (Core, HostEntry) {
    let core = Core::open(state, "pixel").unwrap();
    let entry = core.pair(rig.addr(), &rig.pin()).unwrap();
    (core, entry)
}

fn options(display: Option<u8>, video: bool, audio: bool) -> SessionOptions {
    SessionOptions {
        role: SessionRole::Station,
        display,
        max_width: 0,
        max_height: 0,
        max_kbps: 0,
        max_fps: 30,
        codec: CodecChoice::Synthetic,
        video,
        audio,
        mirror: false,
        side: ec_core::proto::msg::Side::Right,
    }
}

fn wait_event(session: &Session, what: &str, f: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Next::Item(json) = session.next_event(Duration::from_millis(200)) {
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            if f(&value) {
                return value;
            }
        }
    }
    panic!("no {what} event");
}

#[test]
fn pairing_lists_the_host_and_survives_a_restart() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    assert_eq!(entry.name, "test-host");
    assert_eq!(entry.addr, rig.addr());
    assert_eq!(entry.fingerprint, ec_core::proto::fingerprint_hex(&rig.host.fingerprint()));
    assert_eq!(core.hosts(), vec![entry.clone()]);
    core.set_last_display(&entry.fingerprint, 1).unwrap();
    let our_fingerprint = core.fingerprint();
    drop(core);

    let core = Core::open(state.path(), "renamed").unwrap();
    let hosts = core.hosts();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].fingerprint, entry.fingerprint);
    assert_eq!(hosts[0].last_display, Some(1));
    assert_eq!(core.fingerprint(), our_fingerprint, "the identity is kept");

    // Pairing again replaces the entry instead of adding one.
    let again = core.pair(rig.addr(), &rig.pin()).unwrap();
    assert_eq!(core.hosts(), vec![again]);

    core.forget(&entry.fingerprint).unwrap();
    assert!(core.hosts().is_empty());
    assert!(Core::open(state.path(), "x").unwrap().hosts().is_empty());
    assert!(core.probe(&entry.fingerprint).is_err(), "a forgotten host cannot be used");
    rig.shutdown();
}

#[test]
fn a_wrong_pin_is_a_readable_error_and_adds_nothing() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let core = Core::open(state.path(), "pixel").unwrap();
    let _ = rig.pin();
    let error = core.pair(rig.addr(), "000000").unwrap_err();
    assert!(!error.to_string().is_empty());
    assert!(core.hosts().is_empty());
    rig.shutdown();
}

#[test]
fn probe_returns_the_hosts_displays() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    assert_eq!(core.probe(&entry.fingerprint).unwrap(), displays());
    rig.shutdown();
}

#[test]
fn probe_of_an_unreachable_host_fails_with_a_message() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    rig.shutdown();
    let started = Instant::now();
    let error = core.probe(&entry.fingerprint).unwrap_err();
    assert!(!error.to_string().is_empty());
    // 5 s to answer plus at most 2 s to close; the margin covers a loaded CI machine.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(15), "probe took {elapsed:?}");
}

#[test]
fn video_flows_starting_with_a_keyframe_and_events_report_the_connection() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(Some(1), true, false)).unwrap();

    let Next::Item(first) = session.next_video(Duration::from_secs(10)) else { panic!("no frame") };
    assert!(first.keyframe, "the first delivered frame is a keyframe");
    assert!(!first.data.is_empty());
    let mut frames = 1;
    let mut last = first.index;
    while frames < 10 {
        let Next::Item(frame) = session.next_video(Duration::from_secs(5)) else { panic!("stream stalled") };
        assert!(frame.index > last || frame.keyframe);
        last = frame.index;
        frames += 1;
    }
    // A buffer that is too small leaves the frame queued.
    assert!(matches!(session.next_video_into(Duration::from_secs(5), 4), Next::TooSmall(n) if n > 4));
    assert!(matches!(session.next_video_into(Duration::from_secs(5), usize::MAX), Next::Item(_)));

    let connected = wait_event(&session, "connected", |e| e["type"] == "connected");
    assert_eq!(connected["host"], "test-host");
    let subscribed = wait_event(&session, "subscribed", |e| e["type"] == "subscribed");
    assert_eq!(subscribed["ok"], true);
    session.ping();
    wait_event(&session, "pong", |e| e["type"] == "pong");
    wait_event(&session, "stats", |e| e["type"] == "stats" && e["fps"].as_f64().unwrap() > 0.0);
    session.stop();
    rig.shutdown();
}

#[test]
fn a_session_with_no_display_delivers_no_video() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(None, true, false)).unwrap();
    wait_event(&session, "connected", |e| e["type"] == "connected");
    assert_eq!(session.next_video(Duration::from_millis(500)), Next::Timeout);
    session.stop();
    rig.shutdown();
}

#[test]
fn input_reaches_the_hosts_input_sink() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(Some(1), true, false)).unwrap();
    wait_event(&session, "subscribed", |e| e["type"] == "subscribed" && e["ok"] == true);

    session.mouse_position(1, 960, 600, 1920, 1200);
    session.key(1, 65, true, 0x02);
    session.text(1, "hi");
    let expected = [
        Input::MousePosition { x: 960, y: 600, ref_width: 1920, ref_height: 1200 },
        Input::Key { key_code: 65, action: KeyAction::Down, modifiers: 0x02 },
        Input::Text("hi".into()),
    ];
    for want in expected {
        let ev = rig.input.recv_timeout(Duration::from_secs(10)).expect("input reached the host");
        assert_eq!((ev.display_id, ev.input), (1, want));
    }
    session.stop();
    rig.shutdown();
}

#[test]
fn stop_wakes_a_blocked_reader_quickly() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Arc::new(Session::start(&core, &entry.fingerprint, options(None, false, false)).unwrap());
    let reader = {
        let session = session.clone();
        std::thread::spawn(move || (session.next_video(Duration::from_secs(30)), Instant::now()))
    };
    std::thread::sleep(Duration::from_millis(300));
    let stopped_at = Instant::now();
    session.stop();
    let (result, woke_at) = reader.join().unwrap();
    assert_eq!(result, Next::Stopped);
    assert!(woke_at.duration_since(stopped_at) < Duration::from_secs(1));
    assert_eq!(session.next_event(Duration::from_secs(1)), Next::Stopped);
    rig.shutdown();
}

#[test]
fn after_stop_a_new_session_gets_frames_and_the_host_sees_one_client() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let first = Session::start(&core, &entry.fingerprint, options(Some(1), true, false)).unwrap();
    assert!(matches!(first.next_video(Duration::from_secs(10)), Next::Item(_)));
    // Input and keyframe calls racing with stop must not keep the connection open.
    first.request_keyframe(1);
    first.key(1, 65, true, 0);
    first.stop();
    assert!(
        rig.host.connected_clients().is_empty() || {
            std::thread::sleep(Duration::from_millis(500));
            rig.host.connected_clients().is_empty()
        },
        "the host still sees the stopped session"
    );

    let second = Session::start(&core, &entry.fingerprint, options(Some(1), true, false)).unwrap();
    let Next::Item(frame) = second.next_video(Duration::from_secs(10)) else { panic!("no frame") };
    assert!(frame.keyframe);
    assert_eq!(rig.host.connected_clients().len(), 1);
    second.stop();
    rig.shutdown();
}

/// Waits for the next host event `f` accepts.
fn host_event<T>(rig: &mut Rig, what: &str, f: impl Fn(&HostEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match rig.events.try_recv() {
            Ok(event) => {
                if let Some(found) = f(&event) {
                    return found;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    panic!("no {what} on the host");
}

#[test]
fn camera_and_microphone_reach_the_host_from_a_session_with_no_display_and_no_audio() {
    let mut rig = rig_with_camera(true);
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(None, false, false)).unwrap();

    let caps = wait_event(&session, "capabilities", |e| e["type"] == "capabilities");
    assert_eq!(caps["camera_input"], true);
    assert_eq!(caps["microphone"], true);

    session.camera_start(1280, 720, 30, CameraCodec::H264);
    let started = host_event(&mut rig, "camera start", |e| match e {
        HostEvent::CameraStarted { info, .. } => Some(*info),
        _ => None,
    });
    assert_eq!(started, CameraStart { camera_id: 0, codec: Codec::H264, width: 1280, height: 720, fps: 30 });
    let key: Vec<u8> = (0..60_000u32).map(|i| (i % 251) as u8).collect();
    let inter: Vec<u8> = (0..900u32).map(|i| (i % 13) as u8).collect();
    session.send_camera(&key, true, 1_000);
    session.send_camera(&inter, false, 34_000);
    for (want, want_key) in [(&key, true), (&inter, false)] {
        let (data, keyframe) = host_event(&mut rig, "camera frame", |e| match e {
            HostEvent::CameraFrame { data, keyframe, .. } => Some((data.clone(), *keyframe)),
            _ => None,
        });
        assert_eq!((data.as_ref(), keyframe), (want.as_slice(), want_key));
    }

    // Three 10 ms packets of a tone, as the phone's microphone would deliver them.
    let tone: Vec<i16> = (0..2880).map(|i| ((i as f32 / 20.0).sin() * 8000.0) as i16).collect();
    session.send_mic_pcm(&tone);
    for _ in 0..3 {
        let packet = host_event(&mut rig, "microphone packet", |e| match e {
            HostEvent::Microphone { data, .. } => Some(data.clone()),
            _ => None,
        });
        assert!(!packet.is_empty());
    }

    session.camera_stop();
    host_event(&mut rig, "camera stop", |e| matches!(e, HostEvent::CameraStopped { .. }).then_some(()));
    session.stop();
    rig.shutdown();
}

#[test]
fn a_host_without_camera_input_says_so_and_gets_no_camera() {
    let mut rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(None, false, false)).unwrap();
    let caps = wait_event(&session, "capabilities", |e| e["type"] == "capabilities");
    assert_eq!(caps["camera_input"], false);
    session.camera_start(640, 480, 15, CameraCodec::Hevc);
    session.send_camera(&[1; 500], true, 1);
    std::thread::sleep(Duration::from_millis(300));
    while let Ok(event) = rig.events.try_recv() {
        assert!(!matches!(event, HostEvent::CameraStarted { .. } | HostEvent::CameraFrame { .. }));
    }
    session.stop();
    rig.shutdown();
}

#[test]
fn audio_pulls_never_run_dry_and_stats_report_the_jitter_buffer() {
    let rig = rig();
    let state = tempfile::tempdir().unwrap();
    let (core, entry) = paired(&rig, state.path());
    let session = Session::start(&core, &entry.fingerprint, options(None, false, true)).unwrap();
    let mut pcm = [0i16; 960];
    // Even before any packet is decoded the output gets a full 10 ms packet to play.
    for _ in 0..5 {
        assert_eq!(session.next_audio(Duration::from_millis(50), &mut pcm), Next::Item(960));
    }
    let stats = wait_event(&session, "stats", |e| e["type"] == "stats");
    for key in [
        "packets",
        "late",
        "lost",
        "concealed",
        "underruns",
        "drops",
        "target_ms",
        "buffered_ms",
        "jitter_p95_ms",
    ] {
        assert!(stats["audio"].get(key).is_some(), "missing audio.{key}: {stats}");
    }
    session.stop();
    assert_eq!(session.next_audio(Duration::from_millis(50), &mut pcm), Next::Stopped);
    rig.shutdown();
}
