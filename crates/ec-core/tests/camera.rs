//! A client sends its camera and microphone to the host (piece 11, mode 2). Loopback only.

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use ec_core::Role;
use ec_core::client::{Client, ClientEvent};
use ec_core::clock::now_us;
use ec_core::host::HostEvent;
use ec_core::proto::media::{FLAG_KEYFRAME, FrameMeta, MediaKind, packetize};
use ec_core::proto::msg::{CameraStart, Capabilities, Codec, Hello, Message, Role as WireRole};
use ec_core::proto::{MAX_DATAGRAM, PROTOCOL_MAJOR, PROTOCOL_MINOR};
use ec_core::tls::Policy;
use ec_core::transport;
use ec_core::wire::{read_known, write_msg};
use tokio::sync::mpsc::UnboundedReceiver;

fn info() -> CameraStart {
    CameraStart { camera_id: 0, codec: Codec::H264, width: 1280, height: 720, fps: 30 }
}

/// Recognizable contents: every frame differs from every other one.
fn contents(index: usize, len: usize) -> Vec<u8> {
    (0..len).map(|j| ((index * 37 + j * 13 + j / 251) % 251) as u8).collect()
}

/// 200 bytes for the first frame up to 300 KB for the last of 60.
fn size(index: usize) -> usize {
    200 + index * index * (300_000 - 200) / (59 * 59)
}

fn station(rig: &Rig, dir: &std::path::Path) -> (Client, UnboundedReceiver<ClientEvent>) {
    start_client(
        &rig.station_id,
        client_cfg(Role::Station, rig.host.local_addr(), rig.host.fingerprint(), vec![], false, dir),
    )
}

async fn host_advertises_camera(events: &mut UnboundedReceiver<ClientEvent>) -> bool {
    wait_for(events, 5, "capabilities", |e| match e {
        ClientEvent::Capabilities(c) => Some(c.camera_input),
        _ => None,
    })
    .await
}

async fn camera_started(events: &mut UnboundedReceiver<HostEvent>) -> CameraStart {
    wait_for(events, 5, "camera started", |e| match e {
        HostEvent::CameraStarted { info, .. } => Some(*info),
        _ => None,
    })
    .await
}

/// Waits for the next camera frame and returns `(index, keyframe, data)`.
async fn next_frame(events: &mut UnboundedReceiver<HostEvent>) -> (u32, bool, Bytes) {
    wait_for(events, 10, "camera frame", |e| match e {
        HostEvent::CameraFrame { camera_id: 0, index, keyframe, data, intact: true, .. } => {
            Some((*index, *keyframe, data.clone()))
        }
        _ => None,
    })
    .await
}

fn camera_events(events: Vec<HostEvent>) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                e,
                HostEvent::CameraStarted { .. }
                    | HostEvent::CameraFrame { .. }
                    | HostEvent::CameraFramesLost { .. }
                    | HostEvent::CameraStopped { .. }
            )
        })
        .count()
}

#[tokio::test]
async fn sixty_camera_frames_arrive_in_order_with_their_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), true);
    let (client, mut cev) = station(&rig, dir.path());
    assert!(host_advertises_camera(&mut cev).await, "the host says it takes a camera");

    client.camera_start(info());
    assert_eq!(camera_started(&mut rig.host_events).await, info());
    for i in 0..60 {
        let keyframe = i % 30 == 0;
        client.send_camera_frame(0, contents(i, size(i)), keyframe, now_us());
        let (index, key, data) = next_frame(&mut rig.host_events).await;
        assert_eq!((index as usize, key), (i, keyframe), "frame {i}");
        assert_eq!(data.len(), size(i), "frame {i}");
        assert!(data[..] == contents(i, size(i))[..], "frame {i} arrived with other bytes");
    }
    assert_eq!(size(59), 300_000);
    client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_burst_of_frames_without_waiting_stays_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), true);
    let (client, mut cev) = station(&rig, dir.path());
    assert!(host_advertises_camera(&mut cev).await);
    client.camera_start(info());
    camera_started(&mut rig.host_events).await;
    // 30 fps of a 1 KB to 40 KB picture, a keyframe first: what the phone really sends.
    for i in 0..30usize {
        let len = if i == 0 { 40_000 } else { 1_000 + i * 50 };
        client.send_camera_frame(0, contents(i, len), i == 0, now_us());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for i in 0..30usize {
        let (index, key, data) = next_frame(&mut rig.host_events).await;
        assert_eq!((index as usize, key), (i, i == 0));
        let len = if i == 0 { 40_000 } else { 1_000 + i * 50 };
        assert!(data[..] == contents(i, len)[..]);
    }
    client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_host_without_camera_input_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), false);
    let (client, mut cev) = station(&rig, dir.path());
    assert!(!host_advertises_camera(&mut cev).await);
    client.camera_start(info());
    for i in 0..5 {
        client.send_camera_frame(0, contents(i, 5_000), i == 0, now_us());
    }
    client.camera_stop(0);
    // The microphone is unaffected by the camera switch.
    client.send_mic(vec![1, 2, 3]);
    wait_for(&mut rig.host_events, 5, "mic", |e| matches!(e, HostEvent::Microphone { .. }).then_some(()))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(camera_events(drain(&mut rig.host_events)), 0);
    client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn microphone_packets_arrive_with_their_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig(dir.path());
    let (client, mut cev) = station(&rig, dir.path());
    wait_for(&mut cev, 5, "connected", |e| matches!(e, ClientEvent::Connected { .. }).then_some(())).await;
    let packet = |i: usize| contents(i + 100, 20 + i * 7);
    for i in 0..20 {
        client.send_mic(packet(i));
    }
    for i in 0..20 {
        let (index, data) = wait_for(&mut rig.host_events, 5, "mic", |e| match e {
            HostEvent::Microphone { index, data, .. } => Some((*index as usize, data.clone())),
            _ => None,
        })
        .await;
        assert_eq!(index, i);
        assert_eq!(data[..], packet(i)[..], "packet {i}");
    }
    client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn camera_is_announced_again_after_the_host_drops_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), true);
    let fp = rig.station_id.fingerprint;
    let (client, mut cev) = station(&rig, dir.path());
    assert!(host_advertises_camera(&mut cev).await);
    client.camera_start(info());
    camera_started(&mut rig.host_events).await;
    client.send_camera_frame(0, contents(1, 3_000), true, now_us());
    assert_eq!(next_frame(&mut rig.host_events).await.0, 0);

    assert!(rig.host.kick(&fp));
    // The host reports the end of the camera before the disconnect.
    wait_for(&mut rig.host_events, 5, "camera stopped", |e| {
        matches!(e, HostEvent::CameraStopped { camera_id: 0, client } if *client == fp).then_some(())
    })
    .await;
    // The client reconnects and starts the camera again without being asked.
    assert_eq!(camera_started(&mut rig.host_events).await, info());
    client.send_camera_frame(0, contents(2, 4_000), true, now_us());
    let (_, key, data) = next_frame(&mut rig.host_events).await;
    assert!(key);
    assert!(data[..] == contents(2, 4_000)[..]);
    client.send_camera_frame(0, contents(3, 500), false, now_us());
    assert!(next_frame(&mut rig.host_events).await.2[..] == contents(3, 500)[..]);
    client.stop().await;
    rig.host.shutdown().await;
}

#[tokio::test]
async fn camera_stop_ends_the_stream_and_a_stopped_camera_is_not_resent() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), true);
    let fp = rig.station_id.fingerprint;
    let (client, mut cev) = station(&rig, dir.path());
    assert!(host_advertises_camera(&mut cev).await);
    client.camera_start(info());
    camera_started(&mut rig.host_events).await;
    client.send_camera_frame(0, contents(1, 2_000), true, now_us());
    next_frame(&mut rig.host_events).await;

    client.camera_stop(0);
    wait_for(&mut rig.host_events, 5, "camera stopped", |e| {
        matches!(e, HostEvent::CameraStopped { camera_id: 0, client } if *client == fp).then_some(())
    })
    .await;
    // Frames of a stopped camera go nowhere.
    client.send_camera_frame(0, contents(2, 2_000), true, now_us());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(camera_events(drain(&mut rig.host_events)), 0);

    // After a reconnect the stopped camera is not started again, and the host stops nothing twice.
    assert!(rig.host.kick(&fp));
    wait_for(&mut rig.host_events, 5, "disconnect", |e| {
        matches!(e, HostEvent::ClientDisconnected { .. }).then_some(())
    })
    .await;
    wait_for(&mut rig.host_events, 5, "reconnect", |e| {
        matches!(e, HostEvent::ClientConnected { .. }).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(camera_events(drain(&mut rig.host_events)), 0);

    // Starting it again works.
    client.camera_start(info());
    camera_started(&mut rig.host_events).await;
    client.send_camera_frame(0, contents(3, 1_000), true, now_us());
    assert!(next_frame(&mut rig.host_events).await.2[..] == contents(3, 1_000)[..]);
    client.stop().await;
    rig.host.shutdown().await;
}

/// A connection made by hand: Hello and Capabilities done, the control stream kept open.
struct Raw {
    conn: quinn::Connection,
    send: quinn::SendStream,
    _recv: quinn::RecvStream,
    caps: Capabilities,
}

async fn raw_connect(rig: &Rig, minor: u16) -> Raw {
    let addr = rig.host.local_addr();
    let ep = transport::client_endpoint(addr).unwrap();
    let conn = transport::connect(&ep, &rig.station_id, Policy::Exactly(rig.host.fingerprint()), addr)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = Hello {
        proto_major: PROTOCOL_MAJOR,
        proto_minor: minor,
        role: WireRole::Station,
        device_name: "raw".into(),
        software: "test".into(),
    };
    write_msg(&mut send, &Message::Hello(hello)).await.unwrap();
    let Some(Ok(Message::Hello(_))) = read_known(&mut recv).await.unwrap() else { panic!("host hello") };
    let Some(Ok(Message::Capabilities(caps))) = read_known(&mut recv).await.unwrap() else {
        panic!("host capabilities")
    };
    Raw { conn, send, _recv: recv, caps }
}

fn send_raw_camera_frame(conn: &quinn::Connection, index: u32, data: &[u8]) {
    let meta = FrameMeta {
        kind: MediaKind::Camera,
        stream: 0,
        frame_index: index,
        flags: FLAG_KEYFRAME,
        pts_us: now_us(),
    };
    for d in packetize(meta, data, 20, 2, MAX_DATAGRAM).unwrap() {
        conn.send_datagram(Bytes::from(d)).unwrap();
    }
}

#[tokio::test]
async fn camera_data_before_camera_start_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let mut rig = rig_with_camera(dir.path(), true);
    let mut raw = raw_connect(&rig, PROTOCOL_MINOR).await;
    assert!(raw.caps.camera_input);
    wait_for(&mut rig.host_events, 5, "connected", |e| {
        matches!(e, HostEvent::ClientConnected { .. }).then_some(())
    })
    .await;

    for i in 0..3 {
        send_raw_camera_frame(&raw.conn, i, &contents(i as usize, 2_000));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(camera_events(drain(&mut rig.host_events)), 0, "nothing without CameraStart");

    write_msg(&mut raw.send, &Message::CameraStart(info())).await.unwrap();
    camera_started(&mut rig.host_events).await;
    send_raw_camera_frame(&raw.conn, 3, &contents(3, 2_000));
    let (index, key, data) = next_frame(&mut rig.host_events).await;
    assert_eq!((index, key), (3, true));
    assert!(data[..] == contents(3, 2_000)[..]);
    raw.conn.close(0u32.into(), b"");
    rig.host.shutdown().await;
}

#[tokio::test]
async fn a_peer_below_the_camera_minor_is_told_the_host_takes_no_camera() {
    let dir = tempfile::tempdir().unwrap();
    let rig = rig_with_camera(dir.path(), true);
    let old = raw_connect(&rig, 2).await;
    assert!(!old.caps.camera_input);
    old.conn.close(0u32.into(), b"");
    rig.host.shutdown().await;
}
