//! Loopback latency per channel (piece 2 measurement).
//!
//! Run on one machine, release build:
//!   cargo run --release -p ec-core --example loopback_latency
//!
//! One host (two synthetic displays), a station (display 0, active) and an
//! extender (display 1) connect over QUIC on 127.0.0.1. Host and clients
//! share one process clock, so every number is one-way except the control
//! round trip. Nothing here is LAN or Tailscale latency (piece 3).

use std::sync::Arc;
use std::time::{Duration, Instant};

use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::host::{Host, HostConfig, HostEvent};
use ec_core::identity::Identity;
use ec_core::proto::input::{Input, KeyAction};
use ec_core::proto::msg::{Codec, DisplayInfo, Subscribe, TransferKind};
use ec_core::transfer::{Outgoing, Source};
use ec_core::trust::TrustStore;
use tokio::sync::mpsc::UnboundedReceiver;

fn pct(v: &mut [u64], p: f64) -> f64 {
    v.sort_unstable();
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i] as f64 / 1000.0
}

fn row(name: &str, kind: &str, v: &mut [u64]) {
    if v.is_empty() {
        println!("| {name} | {kind} | 0 | - | - | - | - |");
        return;
    }
    let (p50, p95, p99) = (pct(v, 0.50), pct(v, 0.95), pct(v, 0.99));
    let max = *v.iter().max().unwrap() as f64 / 1000.0;
    println!("| {name} | {kind} | {} | {p50:.3} | {p95:.3} | {p99:.3} | {max:.3} |", v.len());
}

fn drain<E>(rx: &mut UnboundedReceiver<E>) -> Vec<E> {
    let mut out = Vec::new();
    while let Ok(e) = rx.try_recv() {
        out.push(e);
    }
    out
}

fn sub(id: u8) -> Subscribe {
    Subscribe { display_id: id, codec: Codec::Synthetic, max_fps: 60, fec_percent: 20, mirror: false }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let host_fp = host_id.fingerprint;
    let st_id = Arc::new(Identity::generate("station").unwrap());
    let ex_id = Arc::new(Identity::generate("extender").unwrap());
    let trust = TrustStore::new();
    trust.add(st_id.fingerprint, "station");
    trust.add(ex_id.fingerprint, "extender");
    let displays = vec![
        DisplayInfo {
            id: 0,
            name: "main".into(),
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            is_virtual: false,
        },
        DisplayInfo {
            id: 1,
            name: "laptop".into(),
            width: 1920,
            height: 1200,
            refresh_hz: 60,
            is_virtual: true,
        },
    ];
    let mut cfg = HostConfig::synthetic(displays, dir.path().join("host-in"));
    cfg.clipboard = true;
    let (frame_b, key_b) = (cfg.frame_bytes, cfg.keyframe_bytes);
    let (host, mut hev) = Host::start(cfg, host_id, trust, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = host.local_addr();
    let ccfg = |role, subs, activate, d: &str| ClientConfig {
        role,
        host_addr: addr,
        host_fingerprint: host_fp,
        subscribe: subs,
        activate,
        incoming_dir: dir.path().join(d),
        reconnect: false,
        device: None,
    };
    let (station, mut sev) = Client::start(st_id.clone(), ccfg(Role::Station, vec![sub(0)], true, "st"));
    let (extender, mut eev) = Client::start(ex_id.clone(), ccfg(Role::Extender, vec![sub(1)], false, "ex"));
    tokio::time::sleep(Duration::from_secs(1)).await;
    drain(&mut sev);
    drain(&mut eev);
    drain(&mut hev);

    println!("ecran-comun loopback latency, release build, 127.0.0.1, one process");
    println!(
        "video: 60 fps per display, {frame_b} B frames, {key_b} B keyframes, 20% FEC; audio: 240 B / 10 ms"
    );
    println!();
    println!("| Channel | Measure | Samples | p50 ms | p95 ms | p99 ms | max ms |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");

    // 1. Control stream round trip.
    let mut rtt = Vec::new();
    for seq in 0..1000u32 {
        station.ping(seq);
        loop {
            match sev.recv().await {
                Some(ClientEvent::Pong { seq: s, rtt_us }) if s == seq => {
                    rtt.push(rtt_us);
                    break;
                }
                Some(_) => {}
                None => panic!("station closed"),
            }
        }
    }
    let mut half: Vec<u64> = rtt.iter().map(|r| r / 2).collect();
    row("control (reliable stream)", "round trip", &mut rtt);
    row("control (reliable stream)", "round trip / 2", &mut half);

    // 2-4. Media and input while both displays stream: run 6 s.
    drain(&mut sev);
    drain(&mut eev);
    drain(&mut hev);
    let (mut video0, mut video1, mut keyframes, mut audio, mut input, mut mic, mut text) =
        (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    let start = Instant::now();
    let mut n = 0u32;
    while start.elapsed() < Duration::from_secs(6) {
        n += 1;
        station.send_input(0, Input::Key { key_code: 0x41, action: KeyAction::Down, modifiers: 0 });
        if n.is_multiple_of(2) {
            extender.send_input(1, Input::MouseMove { dx: 1, dy: 1 });
        }
        if n.is_multiple_of(10) {
            extender.send_mic(vec![0; 160]);
        }
        if n.is_multiple_of(25) {
            station.send_clipboard_text("text").unwrap();
        }
        if n.is_multiple_of(500) {
            host.request_keyframe(0);
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        for e in drain(&mut sev) {
            match e {
                ClientEvent::Frame { keyframe: true, latency_us, .. } => keyframes.push(latency_us),
                ClientEvent::Frame { latency_us, .. } => video0.push(latency_us),
                ClientEvent::Audio { latency_us, .. } => audio.push(latency_us),
                _ => {}
            }
        }
        for e in drain(&mut eev) {
            if let ClientEvent::Frame { keyframe: false, latency_us, .. } = e {
                video1.push(latency_us);
            }
        }
        for e in drain(&mut hev) {
            match e {
                HostEvent::Input { latency_us, .. } => input.push(latency_us),
                HostEvent::Microphone { latency_us, .. } => mic.push(latency_us),
                HostEvent::ClipboardText { latency_us, .. } => text.push(latency_us),
                _ => {}
            }
        }
    }
    row("input (reliable uni stream)", "one-way", &mut input);
    row("video display 0 (datagrams)", "one-way, encode-to-frame", &mut video0);
    row("video display 1 (datagrams)", "one-way, encode-to-frame", &mut video1);
    row("video keyframes (datagrams)", "one-way, encode-to-frame", &mut keyframes);
    row("audio (datagrams)", "one-way", &mut audio);
    row("microphone (datagrams)", "one-way", &mut mic);
    row("clipboard text (control)", "one-way", &mut text);

    // 5. File transfer throughput, and input latency while it runs.
    let size = 256usize << 20;
    let src = dir.path().join("big.bin");
    std::fs::write(&src, vec![7u8; size]).unwrap();
    drain(&mut hev);
    let out = Outgoing {
        kind: TransferKind::File,
        name: "big.bin".into(),
        mime: "application/octet-stream".into(),
        source: Source::Path(src),
    };
    let st = Arc::new(station);
    let st2 = st.clone();
    let send = tokio::spawn(async move { st2.send_file(out).await });
    let mut busy_input = Vec::new();
    while !send.is_finished() {
        st.send_input(0, Input::Key { key_code: 0x42, action: KeyAction::Up, modifiers: 0 });
        tokio::time::sleep(Duration::from_millis(1)).await;
        for e in drain(&mut hev) {
            if let HostEvent::Input { latency_us, .. } = e {
                busy_input.push(latency_us);
            }
        }
    }
    let info = send.await.unwrap().unwrap();
    row("input during 256 MiB file transfer", "one-way", &mut busy_input);
    let mbps = info.size as f64 * 8.0 / info.elapsed.as_secs_f64() / 1e6;
    println!();
    println!(
        "file transfer: {} MiB in {:.2} s = {:.0} Mbit/s (SHA-256 verified, written to disk)",
        info.size >> 20,
        info.elapsed.as_secs_f64(),
        mbps
    );

    if let Ok(st) = Arc::try_unwrap(st) {
        st.stop().await;
    }
    extender.stop().await;
    host.shutdown().await;
}
