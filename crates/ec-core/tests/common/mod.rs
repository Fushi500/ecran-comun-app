//! Shared loopback test fixtures. Everything binds to 127.0.0.1 only.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::host::{Host, HostConfig, HostEvent};
use ec_core::identity::Identity;
use ec_core::proto::msg::{Codec, DisplayInfo, Subscribe};
use ec_core::trust::TrustStore;
use tokio::net::UdpSocket;
use tokio::sync::mpsc::UnboundedReceiver;

pub const LOOPBACK: &str = "127.0.0.1:0";

pub fn displays() -> Vec<DisplayInfo> {
    vec![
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
    ]
}

pub fn sub(display_id: u8, fps: u16) -> Subscribe {
    Subscribe { display_id, codec: Codec::Synthetic, max_fps: fps, fec_percent: 20, mirror: false }
}

pub struct Rig {
    pub host: Host,
    pub host_events: UnboundedReceiver<HostEvent>,
    pub host_trust: TrustStore,
    pub station_id: Arc<Identity>,
    pub extender_id: Arc<Identity>,
}

/// One host with two displays and the clipboard on; station and extender already paired
/// (trust added directly).
pub fn rig(dir: &Path) -> Rig {
    rig_with_clipboard(dir, true)
}

pub fn rig_with_clipboard(dir: &Path, clipboard: bool) -> Rig {
    rig_with(dir, clipboard, false)
}

/// A host that accepts (or, with `false`, refuses) a client camera.
pub fn rig_with_camera(dir: &Path, camera_input: bool) -> Rig {
    rig_with(dir, false, camera_input)
}

/// A host that lists itself in `Devices` with `info`.
pub fn rig_with_device(dir: &Path, info: ec_core::proto::msg::DeviceInfo) -> Rig {
    rig_inner(dir, false, false, Some(info))
}

fn rig_with(dir: &Path, clipboard: bool, camera_input: bool) -> Rig {
    rig_inner(dir, clipboard, camera_input, None)
}

fn rig_inner(
    dir: &Path,
    clipboard: bool,
    camera_input: bool,
    device: Option<ec_core::proto::msg::DeviceInfo>,
) -> Rig {
    let host_id = Identity::generate("host").unwrap();
    let station_id = Arc::new(Identity::generate("station").unwrap());
    let extender_id = Arc::new(Identity::generate("extender").unwrap());
    let host_trust = TrustStore::new();
    host_trust.add(station_id.fingerprint, "station");
    host_trust.add(extender_id.fingerprint, "extender");
    let mut cfg = HostConfig::synthetic(displays(), dir.join("host-incoming"));
    cfg.clipboard = clipboard;
    cfg.camera_input = camera_input;
    cfg.device = device;
    let (host, host_events) =
        Host::start(cfg, host_id, host_trust.clone(), LOOPBACK.parse().unwrap()).unwrap();
    Rig { host, host_events, host_trust, station_id, extender_id }
}

pub fn client_cfg(
    role: Role,
    addr: SocketAddr,
    host_fp: [u8; 32],
    subs: Vec<Subscribe>,
    activate: bool,
    dir: &Path,
) -> ClientConfig {
    ClientConfig {
        role,
        host_addr: addr,
        host_fingerprint: host_fp,
        subscribe: subs,
        activate,
        incoming_dir: dir.to_path_buf(),
        reconnect: true,
        device: None,
    }
}

pub fn start_client(id: &Arc<Identity>, cfg: ClientConfig) -> (Client, UnboundedReceiver<ClientEvent>) {
    Client::start(id.clone(), cfg)
}

/// Wait until `f` returns Some for an event, or panic after `secs`.
pub async fn wait_for<E: std::fmt::Debug, T>(
    rx: &mut UnboundedReceiver<E>,
    secs: u64,
    what: &str,
    mut f: impl FnMut(&E) -> Option<T>,
) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(e)) => {
                if let Some(t) = f(&e) {
                    return t;
                }
            }
            Ok(None) => panic!("channel closed while waiting for {what}"),
            Err(_) => panic!("timed out waiting for {what}"),
        }
    }
}

/// Drain whatever is queued right now.
pub fn drain<E>(rx: &mut UnboundedReceiver<E>) -> Vec<E> {
    let mut v = Vec::new();
    while let Ok(e) = rx.try_recv() {
        v.push(e);
    }
    v
}

/// UDP relay between one client and the host that can cut the link (to
/// simulate a network drop) or drop every Nth host-to-client packet.
pub struct Proxy {
    pub addr: SocketAddr,
    pub cut: Arc<AtomicBool>,
    pub drop_every: Arc<AtomicU32>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// A loopback UDP socket with the same large buffers as the real endpoints: with Windows'
/// small default (64 KiB) a keyframe burst overflowed the proxy itself, so on Windows a test
/// could lose every keyframe here, not in the code under test.
fn proxy_socket() -> UdpSocket {
    let addr: std::net::SocketAddr = LOOPBACK.parse().unwrap();
    let socket =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
            .unwrap();
    let _ = socket.set_recv_buffer_size(ec_core::transport::UDP_BUFFER_BYTES);
    let _ = socket.set_send_buffer_size(ec_core::transport::UDP_BUFFER_BYTES);
    socket.set_nonblocking(true).unwrap();
    socket.bind(&addr.into()).unwrap();
    UdpSocket::from_std(socket.into()).unwrap()
}

impl Proxy {
    pub async fn start(upstream: SocketAddr) -> Proxy {
        Self::with_cold_start(upstream, Duration::ZERO).await
    }

    /// Delay just the first reply burst, as when a sleeping route comes up.
    pub async fn with_cold_start(upstream: SocketAddr, delay: Duration) -> Proxy {
        let front = Arc::new(proxy_socket());
        let back = Arc::new(proxy_socket());
        back.connect(upstream).await.unwrap();
        let addr = front.local_addr().unwrap();
        let cut = Arc::new(AtomicBool::new(false));
        let drop_every = Arc::new(AtomicU32::new(0));
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let (f1, b1, c1, cut1) = (front.clone(), back.clone(), client.clone(), cut.clone());
        let t1 = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = f1.recv_from(&mut buf).await {
                *c1.lock().unwrap() = Some(from);
                if !cut1.load(Ordering::SeqCst) {
                    let _ = b1.send(&buf[..n]).await;
                }
            }
        });
        let (f2, b2, c2, cut2, de2) = (front, back, client, cut.clone(), drop_every.clone());
        let t2 = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let mut count = 0u32;
            while let Ok(n) = b2.recv(&mut buf).await {
                if count == 0 && !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                count = count.wrapping_add(1);
                let every = de2.load(Ordering::SeqCst);
                if cut2.load(Ordering::SeqCst) || (every > 0 && count.is_multiple_of(every)) {
                    continue;
                }
                let to = *c2.lock().unwrap();
                if let Some(to) = to {
                    let _ = f2.send_to(&buf[..n], to).await;
                }
            }
        });
        Proxy { addr, cut, drop_every, tasks: vec![t1, t2] }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
