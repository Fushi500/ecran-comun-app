//! A host, a station and an extender on loopback with fake OS clipboards: text and images go
//! between all of them, and one device that is both a station and an extender of the same host
//! gets each item once.
#![cfg(feature = "session")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ec_clipboard::sync::{ClipboardHub, HostClip};
use ec_clipboard::{ClipContent, OsClipboard, Result, Snapshot};
use ec_core::Role;
use ec_core::client::{Client, ClientConfig};
use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::proto::msg::DisplayInfo;
use ec_core::trust::TrustStore;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(15);
/// Long enough for an echo, if there were one, to have come back.
const QUIET: Duration = Duration::from_millis(1200);

/// An OS clipboard in memory. `copy` is a user copy; the program's own writes are counted.
#[derive(Clone, Default)]
struct Fake {
    state: Arc<Mutex<(u64, Option<Snapshot>)>>,
    writes: Arc<AtomicU64>,
}

impl Fake {
    fn copy(&self, content: ClipContent) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        state.1 = Some(Snapshot { content, ours: false });
    }

    fn content(&self) -> Option<ClipContent> {
        self.state.lock().unwrap().1.as_ref().map(|snapshot| snapshot.content.clone())
    }

    fn writes(&self) -> u64 {
        self.writes.load(Ordering::SeqCst)
    }

    async fn becomes(&self, expected: &ClipContent) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.content().as_ref() != Some(expected) {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {expected:?}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl OsClipboard for Fake {
    fn change_count(&mut self) -> Result<u64> {
        Ok(self.state.lock().unwrap().0)
    }

    fn read(&mut self) -> Result<Option<Snapshot>> {
        Ok(self.state.lock().unwrap().1.clone())
    }

    fn write(&mut self, content: &ClipContent) -> Result<u64> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        state.1 = Some(Snapshot { content: content.clone(), ours: true });
        Ok(state.0)
    }
}

struct World {
    host: Arc<Host>,
    host_clipboard: Fake,
    host_task: JoinHandle<()>,
    trust: TrustStore,
    dir: tempfile::TempDir,
}

impl Drop for World {
    fn drop(&mut self) {
        self.host_task.abort();
    }
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let incoming = dir.path().join("host-incoming");
    let display = DisplayInfo {
        id: 0,
        name: "main".into(),
        width: 640,
        height: 360,
        refresh_hz: 30,
        is_virtual: false,
    };
    let mut config = HostConfig::synthetic(vec![display], incoming.clone());
    config.clipboard = true;
    let trust = TrustStore::new();
    let (host, mut events) = Host::start(
        config,
        Identity::generate("host").unwrap(),
        trust.clone(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let host = Arc::new(host);
    let host_clipboard = Fake::default();
    let mut clip = HostClip::new(Box::new(host_clipboard.clone()), incoming).unwrap();
    let host_task = tokio::spawn({
        let host = host.clone();
        async move {
            loop {
                tokio::select! {
                    Some(change) = clip.next_local() => clip.local_change(&host, change).await,
                    Some(event) = events.recv() => clip.handle_event(&host, &event).await,
                    else => break,
                }
            }
        }
    });
    World { host, host_clipboard, host_task, trust, dir }
}

/// One device: an OS clipboard and a hub with one or more connections to the host.
struct Device {
    clipboard: Fake,
    hub: Arc<ClipboardHub<u8>>,
    clients: Vec<Client>,
    pumps: Vec<JoinHandle<()>>,
}

impl Drop for Device {
    fn drop(&mut self) {
        for pump in &self.pumps {
            pump.abort();
        }
    }
}

impl Device {
    fn new(world: &World, name: &str, active: Option<u8>) -> Self {
        let clipboard = Fake::default();
        let incoming = world.dir.path().join(format!("{name}-incoming"));
        let hub = ClipboardHub::start(Box::new(clipboard.clone()), active, incoming).unwrap();
        Self { clipboard, hub: Arc::new(hub), clients: Vec::new(), pumps: Vec::new() }
    }

    /// Connect to the host as `role` under hub slot `slot`; `mirrored` is the extender case.
    fn connect(&mut self, world: &World, name: &str, role: Role, slot: u8, mirrored: Option<Option<u8>>) {
        let id = Arc::new(Identity::generate(name).unwrap());
        world.trust.add(id.fingerprint, name);
        let config = ClientConfig {
            role,
            host_addr: world.host.local_addr(),
            host_fingerprint: world.host.fingerprint(),
            subscribe: Vec::new(),
            device: None,
            activate: role == Role::Station,
            incoming_dir: world.dir.path().join(format!("{name}-client")),
            reconnect: false,
        };
        let (client, mut events) = Client::start(id, config);
        // The connection is known to the hub before any of its events.
        self.hub.set_peer(slot, client.clipboard_sender(), mirrored);
        let hub = self.hub.clone();
        self.pumps.push(tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                hub.event(slot, &event);
            }
        }));
        self.clients.push(client);
    }
}

/// The connections are up, the active station is set and the host has said what it accepts.
async fn connected(world: &World, count: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while world.host.connected_clients().len() < count || world.host.active_client().is_none() {
        assert!(tokio::time::Instant::now() < deadline, "the clients did not connect");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
}

fn text(value: &str) -> ClipContent {
    ClipContent::Text(value.into())
}

fn image(value: u8) -> ClipContent {
    ClipContent::Image(vec![value; 2048])
}

#[tokio::test]
async fn station_and_extender_exchange_text_and_images_through_the_host() {
    let world = world();
    let mut station = Device::new(&world, "station-device", Some(1));
    station.connect(&world, "station", Role::Station, 1, None);
    let mut extender = Device::new(&world, "extender-device", None);
    extender.connect(&world, "extender", Role::Extender, 0, Some(None));
    connected(&world, 2).await;

    // Station to host and extender.
    for content in [text("from the station"), image(1)] {
        station.clipboard.copy(content.clone());
        world.host_clipboard.becomes(&content).await;
        extender.clipboard.becomes(&content).await;
    }
    // Host to station and extender.
    for content in [text("from the host"), image(2)] {
        world.host_clipboard.copy(content.clone());
        station.clipboard.becomes(&content).await;
        extender.clipboard.becomes(&content).await;
    }
    // Extender to host and station.
    for content in [text("from the extender"), image(3)] {
        extender.clipboard.copy(content.clone());
        world.host_clipboard.becomes(&content).await;
        station.clipboard.becomes(&content).await;
    }
    // Every item was written once where it did not start, and none came back to its origin.
    tokio::time::sleep(QUIET).await;
    assert_eq!(world.host_clipboard.writes(), 4, "the host wrote the items of the two devices");
    assert_eq!(station.clipboard.writes(), 4, "the host's and the extender's items, once each");
    assert_eq!(extender.clipboard.writes(), 4, "the host's and the station's items, once each");
}

#[tokio::test]
async fn one_device_as_station_and_extender_gets_each_item_once_and_no_echo_loop() {
    let world = world();
    let mut device = Device::new(&world, "both", Some(1));
    device.connect(&world, "both-station", Role::Station, 1, None);
    device.connect(&world, "both-extender", Role::Extender, 0, Some(Some(1)));
    connected(&world, 2).await;

    // A copy on the device reaches the host once and is not written back to the device.
    for content in [text("device copy"), image(4)] {
        device.clipboard.copy(content.clone());
        world.host_clipboard.becomes(&content).await;
    }
    tokio::time::sleep(QUIET).await;
    assert_eq!(world.host_clipboard.writes(), 2, "the host wrote an item twice");
    assert_eq!(device.clipboard.writes(), 0, "the device's own copy came back to it");

    // A copy on the host reaches the device through both connections but is written once.
    for (index, content) in [text("host copy"), image(5)].into_iter().enumerate() {
        world.host_clipboard.copy(content.clone());
        device.clipboard.becomes(&content).await;
        tokio::time::sleep(QUIET).await;
        assert_eq!(device.clipboard.writes(), index as u64 + 1, "the device wrote an item twice");
    }
    assert_eq!(world.host_clipboard.writes(), 2, "the host's own copy came back to it");
}
