//! End-to-end macOS station loopback test:
//! Real VideoToolbox HEVC host -> QUIC/mTLS/SPAKE2 -> `ec_client::network::Network` ->
//! VideoToolbox hardware decode -> zero-copy Metal BT.709 render + isolated `AudioWorker`
//! Opus playback + macOS keymap/mouse/scroll input round-trip.

#![cfg(target_os = "macos")]

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ec_client::audio_worker::{AudioOutput, AudioWorker};
use ec_client::capture::{Capture, Outcome};
use ec_client::config::Config;
use ec_client::macos::keymap;
use ec_client::macos::metal::MetalRenderer;
use ec_client::macos::vt_decode::VtDecoder;
use ec_client::network::Network;
use ec_core::client::ClientEvent;
use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::media::{AudioStream, EncodedFrame, InputSink, MediaBackend, VideoParams, VideoStream};
use ec_core::pairing::pair_with_host;
use ec_core::proto::fingerprint_hex;
use ec_core::proto::input::{Input, InputEvent, KeyAction, MouseButton, modifier};
use ec_core::proto::msg::{
    AudioCodec, Codec, DeviceInfo, SubscribeResult, device_caps, os_code, product_code,
};
use ec_core::trust::TrustStore;
use ec_platform::keymap::{flag, kvk};
use ec_platform::opus::{self, Encoder as OpusEncoder};

/// Wraps a video `MediaBackend` and replaces its synthetic audio with real 48 kHz
/// stereo Opus-encoded 440 Hz sine frames (10 ms each) so the loopback test verifies
/// the full Opus encode -> QUIC datagram -> `AudioWorker` jitter buffer -> decode path.
struct RealOpusAudioBackend {
    inner: Arc<dyn MediaBackend>,
}

impl MediaBackend for RealOpusAudioBackend {
    fn video_codecs(&self) -> Vec<Codec> {
        self.inner.video_codecs()
    }

    fn audio_codecs(&self) -> Vec<AudioCodec> {
        vec![AudioCodec::Opus]
    }

    fn start_video(&self, p: &VideoParams) -> ec_core::Result<VideoStream> {
        self.inner.start_video(p)
    }

    fn start_audio(&self) -> ec_core::Result<AudioStream> {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut enc = OpusEncoder::new(opus::DEFAULT_BITRATE).expect("opus encoder");
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut sample_idx = 0usize;
            let mut pcm = [0f32; opus::FRAME_VALUES];
            loop {
                tick.tick().await;
                for i in 0..opus::FRAME_SAMPLES {
                    let t = (sample_idx + i) as f32 / opus::SAMPLE_RATE as f32;
                    let s = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                    pcm[i * 2] = s;
                    pcm[i * 2 + 1] = s;
                }
                sample_idx = sample_idx.wrapping_add(opus::FRAME_SAMPLES);
                let pkt = enc.encode(&pcm).expect("opus encode");
                let frame =
                    EncodedFrame { data: Bytes::from(pkt), keyframe: true, pts_us: ec_core::clock::now_us() };
                if tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        Ok(AudioStream { frames: rx, guard: Box::new(AbortOnDrop(task)) })
    }
}

struct RecordingInputSink {
    events: Mutex<Vec<Input>>,
}

impl InputSink for RecordingInputSink {
    fn inject(&self, ev: &InputEvent) {
        self.events.lock().unwrap().push(ev.input.clone());
    }
}

struct RecordingAudioOutput {
    open: bool,
    muted: bool,
    packets: Arc<Mutex<Vec<usize>>>,
    max_abs: Arc<Mutex<i16>>,
}

impl AudioOutput for RecordingAudioOutput {
    fn default_device_id(&self) -> u32 {
        0
    }

    fn open(&mut self, device_id: u32) -> Result<u32, String> {
        self.open = true;
        Ok(device_id)
    }

    fn close(&mut self) {
        self.open = false;
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn mute(&mut self, muted: bool) {
        self.muted = muted;
    }

    fn play(&mut self, pcm: &[i16]) -> Result<(), String> {
        if !self.muted {
            self.packets.lock().unwrap().push(pcm.len());
            let peak = pcm.iter().map(|&s| s.saturating_abs()).max().unwrap_or(0);
            let mut best = self.max_abs.lock().unwrap();
            if peak > *best {
                *best = peak;
            }
        }
        Ok(())
    }

    fn jitter(&self) -> Option<(u32, u32)> {
        self.open.then_some((40, 0))
    }
}

fn pct_ms(samples: &mut [Duration], p: f64) -> f64 {
    samples.sort_unstable();
    let idx = ((samples.len() as f64 - 1.0) * p).round() as usize;
    samples[idx.min(samples.len() - 1)].as_secs_f64() * 1e3
}

#[tokio::test(flavor = "multi_thread")]
async fn macos_station_end_to_end_video_audio_and_input_loopback() {
    let scratch = tempfile::tempdir().unwrap();
    let backend = ec_host::synthetic_hevc_backend().unwrap();
    let input_sink = Arc::new(RecordingInputSink { events: Mutex::new(Vec::new()) });

    let mut cfg = HostConfig::synthetic(backend.displays, scratch.path().join("host-incoming"));
    cfg.backend = Arc::new(RealOpusAudioBackend { inner: backend.media });
    cfg.input = Some(input_sink.clone());

    let host_trust = TrustStore::new();
    let (host, _host_events) = Host::start(
        cfg,
        Identity::generate("mac-loopback-host").unwrap(),
        host_trust.clone(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();

    // 1. Pair station identity via SPAKE2 + verify mTLS trust.
    let pin = host.open_pairing(Duration::from_secs(10));
    let station_id = Arc::new(Identity::generate("mac-loopback-station").unwrap());
    let station_trust = TrustStore::new();
    let (fp, host_name) = pair_with_host(&station_id, &station_trust, host.local_addr(), &pin).await.unwrap();
    assert_eq!(fp, host.fingerprint());
    assert_eq!(host_name, "mac-loopback-host");

    // 2. Start AudioWorker + Network configured with the paired host on slot 1 (local slot 2).
    let audio_packets = Arc::new(Mutex::new(Vec::new()));
    let audio_peak = Arc::new(Mutex::new(0i16));
    let audio_worker = AudioWorker::start_with(RecordingAudioOutput {
        open: false,
        muted: true,
        packets: audio_packets.clone(),
        max_abs: audio_peak.clone(),
    });

    let station_json = format!(
        r#"{{
            "local_slot": 2,
            "hosts": [
                {{
                    "slot": 1,
                    "name": "linux-host-test",
                    "address": "{}",
                    "fingerprint": "{}"
                }}
            ]
        }}"#,
        host.local_addr(),
        fingerprint_hex(&fp)
    );
    let config = Config::parse(&station_json).unwrap();
    let epoch = Arc::new(AtomicU64::new(0));
    let wake_notify = Arc::new(tokio::sync::Notify::new());
    let wake_for_net = wake_notify.clone();
    let wake = Arc::new(move || wake_for_net.notify_one());
    let device = DeviceInfo {
        name: "mac-mini".into(),
        os: os_code::MACOS,
        product: product_code::DESKTOP,
        caps: device_caps::STATION,
        sure: true,
    };

    let mut network = Network::new(
        &config,
        station_id.clone(),
        scratch.path(),
        (2560, 1440),
        device,
        wake,
        epoch.clone(),
        audio_worker.ingest(),
    );

    // Select slot 1, activate host, request keyframe, and unmute audio under the live epoch.
    network.select(Some(1));
    let sel = epoch.load(std::sync::atomic::Ordering::Acquire);
    audio_worker.set_muted(false, Some(sel), Some(0));
    network.links[&1].client.activate(true);

    let mut decoder = VtDecoder::new();
    let mut renderer = MetalRenderer::new().unwrap();
    let mut capture = Capture::default();
    capture.set_on(true);

    let mut decode_times = Vec::new();
    let mut import_times = Vec::new();
    let mut render_times = Vec::new();
    let mut total_times = Vec::new();
    let mut subscribed = false;
    let mut sent_inputs = false;
    let mut non_black_verified = false;

    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && decode_times.len() < 45 {
        while let Some(queued) = network.receive() {
            match queued.event {
                ClientEvent::Subscribed(SubscribeResult::Ok { .. }) => {
                    subscribed = true;
                    network.links[&1].client.request_keyframe(0);
                    if !sent_inputs {
                        sent_inputs = true;
                        // Translate real macOS Shift + 'A' + mouse move + click + scroll.
                        let shift_down =
                            keymap::modifier_key_down(kvk::SHIFT, flag::SHIFT | flag::L_SHIFT).unwrap();
                        let shift_vk = keymap::vk(kvk::SHIFT).unwrap();
                        if let Outcome::Forward(inp) =
                            capture.key_vk(shift_vk, shift_down, false, modifier::SHIFT)
                        {
                            network.send(1, inp);
                        }
                        let a_vk = keymap::vk(kvk::ANSI_A).unwrap();
                        if let Outcome::Forward(inp) = capture.key_vk(a_vk, true, false, modifier::SHIFT) {
                            network.send(1, inp);
                        }
                        for inp in capture.motion(14.0, -7.0) {
                            network.send(1, inp);
                        }
                        if let Some(inp) = capture.button(1, true) {
                            network.send(1, inp);
                        }
                        for inp in capture.scroll(0.0, 1.0) {
                            network.send(1, inp);
                        }
                        for inp in capture.release() {
                            network.send(1, inp);
                        }
                    }
                }
                ClientEvent::Frame { data, .. } if network.current(queued.epoch) => {
                    let t_start = Instant::now();
                    if let Some(frame) = decoder.decode(&data).unwrap() {
                        let t_dec = Instant::now();
                        renderer
                            .import_pixel_buffer(
                                frame.pixel_buffer,
                                frame.width,
                                frame.height,
                                frame.full_range,
                            )
                            .unwrap();
                        let t_imp = Instant::now();
                        if !non_black_verified {
                            let bgra = renderer.render_offscreen_bgra(frame.width, frame.height).unwrap();
                            let non_zero = bgra.chunks_exact(4).any(|px| px[0] > 8 || px[1] > 8 || px[2] > 8);
                            assert!(non_zero, "Metal BT.709 output frame was completely black");
                            non_black_verified = true;
                        } else {
                            renderer.render_offscreen_gpu(frame.width, frame.height).unwrap();
                        }
                        let t_ren = Instant::now();

                        decode_times.push(frame.decode_time);
                        import_times.push(t_imp.saturating_duration_since(t_dec));
                        if decode_times.len() > 1 {
                            render_times.push(t_ren.saturating_duration_since(t_imp));
                            total_times.push(t_ren.saturating_duration_since(t_start));
                        }
                    }
                }
                _ => {}
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(20), wake_notify.notified()).await;
    }

    // Wait briefly for any in-flight input/audio packets to finish arriving.
    tokio::time::sleep(Duration::from_millis(150)).await;

    network.stop().await;
    drop(audio_worker);
    host.shutdown().await;

    assert!(subscribed, "station never received Subscribed::Ok");
    assert!(non_black_verified, "never verified non-black Metal rendered picture");
    assert!(decode_times.len() >= 20, "expected >=20 decoded HEVC frames, got {}", decode_times.len());
    assert_eq!(decoder.is_hardware(), Some(true), "expected hardware VideoToolbox HEVC decoder");

    let audio_count = audio_packets.lock().unwrap().len();
    let peak = *audio_peak.lock().unwrap();
    assert!(audio_count >= 20, "expected >=20 decoded Opus audio packets via AudioWorker, got {audio_count}");
    assert!(peak > 1000, "expected non-silent decoded 440 Hz Opus sine wave, peak={peak}");

    let received_inputs = input_sink.events.lock().unwrap().clone();
    assert!(
        received_inputs.iter().any(|i| matches!(
            i,
            Input::Key { key_code: 0x41, action: KeyAction::Down, modifiers } if *modifiers == modifier::SHIFT
        )),
        "host did not receive Shift+A key down: {received_inputs:?}"
    );
    assert!(
        received_inputs.iter().any(|i| matches!(i, Input::MouseMove { dx: 14, dy: -7 })),
        "host did not receive mouse motion: {received_inputs:?}"
    );
    assert!(
        received_inputs
            .iter()
            .any(|i| matches!(i, Input::MouseButton { button: MouseButton::Left, pressed: true })),
        "host did not receive left mouse press: {received_inputs:?}"
    );
    assert!(
        received_inputs.iter().any(|i| matches!(i, Input::Scroll { amount: 120, horizontal: false })),
        "host did not receive scroll event: {received_inputs:?}"
    );

    eprintln!(
        "macOS 2560x1440 loopback ({} frames, {} audio pkts, {} inputs): decode p50/p95/p99 {:.2}/{:.2}/{:.2} ms; metal-import p50/p95/p99 {:.2}/{:.2}/{:.2} ms; metal-gpu-present p50/p95/p99 {:.2}/{:.2}/{:.2} ms; total decode+import+present p50/p95/p99 {:.2}/{:.2}/{:.2} ms",
        decode_times.len(),
        audio_count,
        received_inputs.len(),
        pct_ms(&mut decode_times, 0.50),
        pct_ms(&mut decode_times, 0.95),
        pct_ms(&mut decode_times, 0.99),
        pct_ms(&mut import_times, 0.50),
        pct_ms(&mut import_times, 0.95),
        pct_ms(&mut import_times, 0.99),
        pct_ms(&mut render_times, 0.50),
        pct_ms(&mut render_times, 0.95),
        pct_ms(&mut render_times, 0.99),
        pct_ms(&mut total_times, 0.50),
        pct_ms(&mut total_times, 0.95),
        pct_ms(&mut total_times, 0.99),
    );
}
