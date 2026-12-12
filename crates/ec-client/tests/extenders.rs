//! Two extender devices on one host that lists two virtual displays, over loopback: the
//! second one finds the first one's display taken and moves on to the next, a third has no
//! display left. The choice is `ec_client::extender`, the rule every extender shares.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ec_client::extender::{choose_display, is_taken};
use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::host::{Host, HostConfig};
use ec_core::identity::Identity;
use ec_core::media::{EXTENDER_DISPLAY_BASE, MAX_EXTENDERS, extender_ids};
use ec_core::proto::msg::{Capabilities, Codec, DisplayInfo, Subscribe, SubscribeResult};
use ec_core::trust::TrustStore;
use tokio::sync::mpsc::UnboundedReceiver;

fn displays() -> Vec<DisplayInfo> {
    let mut list = vec![DisplayInfo {
        id: 0,
        name: "main".into(),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        is_virtual: false,
    }];
    list.extend(extender_ids().map(|id| DisplayInfo {
        id,
        name: format!("Extender {id} (virtual)"),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        is_virtual: true,
    }));
    list
}

fn config(
    role: Role,
    addr: SocketAddr,
    host_fp: [u8; 32],
    subscribe: Vec<Subscribe>,
    dir: &std::path::Path,
) -> ClientConfig {
    ClientConfig {
        role,
        host_addr: addr,
        host_fingerprint: host_fp,
        subscribe,
        activate: false,
        incoming_dir: dir.to_path_buf(),
        reconnect: true,
        device: None,
    }
}

async fn wait_for<T>(
    rx: &mut UnboundedReceiver<ClientEvent>,
    what: &str,
    mut f: impl FnMut(&ClientEvent) -> Option<T>,
) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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

/// One extender device: connects with its own identity and subscribes to the display the
/// shared rule picks, moving on while the host says another device streams it. `Ok` carries
/// the display it got and the running client; `Err` the last refusal when none is left.
async fn extend(
    id: &Arc<Identity>,
    advertised: &[DisplayInfo],
    addr: SocketAddr,
    host_fp: [u8; 32],
    dir: &std::path::Path,
) -> Result<(u8, Client, UnboundedReceiver<ClientEvent>), String> {
    let mut refused = Vec::new();
    while let Some(display) = choose_display(advertised, &refused) {
        let subscribe = vec![Subscribe {
            display_id: display,
            codec: Codec::Synthetic,
            max_fps: 30,
            fec_percent: 20,
            mirror: false,
        }];
        let (client, mut rx) =
            Client::start(id.clone(), config(Role::Extender, addr, host_fp, subscribe, dir));
        let result = wait_for(&mut rx, "subscribe result", |e| match e {
            ClientEvent::Subscribed(result) => Some(result.clone()),
            _ => None,
        })
        .await;
        match result {
            SubscribeResult::Ok { display_id } => {
                assert_eq!(display_id, display);
                return Ok((display, client, rx));
            }
            SubscribeResult::Refused { display_id, reason } => {
                assert_eq!(display_id, display);
                client.stop().await;
                if !is_taken(&reason) {
                    return Err(reason);
                }
                refused.push(display);
            }
        }
    }
    Err("every virtual display is taken".into())
}

async fn frames(rx: &mut UnboundedReceiver<ClientEvent>, display: u8) {
    for _ in 0..5 {
        let (shown, intact) = wait_for(rx, "frame", |e| match e {
            ClientEvent::Frame { display_id, intact, .. } => Some((*display_id, *intact)),
            _ => None,
        })
        .await;
        assert_eq!(shown, display, "frame for the wrong display");
        assert!(intact, "frame content corrupted");
    }
}

#[test]
fn the_host_serves_as_many_extenders_as_the_ids_allow() {
    assert_eq!(extender_ids(), EXTENDER_DISPLAY_BASE..EXTENDER_DISPLAY_BASE + MAX_EXTENDERS);
    assert_eq!(extender_ids().collect::<Vec<_>>(), [16, 17]);
}

#[tokio::test]
async fn pairing_an_extender_requires_the_configured_computer_and_a_new_pin() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::generate("host").unwrap();
    let station = Identity::generate("station").unwrap();
    let extender = Identity::generate("station extender").unwrap();
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    let cfg = HostConfig::synthetic(displays(), dir.path().join("host-incoming"));
    let (host, _events) = Host::start(cfg, id, trust.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
    let pin = host.open_pairing(Duration::from_secs(60));
    let addr = host.local_addr();
    // Even if the PIN is correct, a different computer at the configured
    // address must never acquire the new pairing.
    let other = Identity::generate("different-host").unwrap();
    assert!(ec_core::pairing::pair_extender(&extender, addr, other.fingerprint, &pin).await.is_err());
    assert!(!trust.contains(&extender.fingerprint));
    assert!(host.pairing_open());

    let wrong = if pin == "000000" { "111111" } else { "000000" };
    assert!(ec_core::pairing::pair_extender(&extender, addr, host.fingerprint(), wrong).await.is_err());
    assert!(!trust.contains(&extender.fingerprint));

    ec_core::pairing::pair_extender(&extender, addr, host.fingerprint(), &pin).await.unwrap();
    assert!(trust.contains(&extender.fingerprint));
    assert!(trust.contains(&station.fingerprint));
    assert!(!host.pairing_open());
    host.shutdown().await;
}

#[tokio::test]
async fn two_extenders_get_a_display_each_and_a_third_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let host_id = Identity::generate("host").unwrap();
    let station = Arc::new(Identity::generate("station").unwrap());
    let devices: Vec<Arc<Identity>> =
        (1..=3).map(|n| Arc::new(Identity::generate(&format!("extender{n}")).unwrap())).collect();
    let trust = TrustStore::new();
    trust.add(station.fingerprint, "station");
    for (n, id) in devices.iter().enumerate() {
        trust.add(id.fingerprint, &format!("extender{}", n + 1));
    }
    let cfg = HostConfig::synthetic(displays(), dir.path().join("host-incoming"));
    let (host, _events) = Host::start(cfg, host_id, trust, "127.0.0.1:0".parse().unwrap()).unwrap();
    let (addr, host_fp) = (host.local_addr(), host.fingerprint());

    // What a station's host link learns from the capabilities: the advertised displays.
    let (probe, mut probe_rx) =
        Client::start(station, config(Role::Station, addr, host_fp, vec![], dir.path()));
    let caps: Capabilities = wait_for(&mut probe_rx, "capabilities", |e| match e {
        ClientEvent::Capabilities(caps) => Some(caps.clone()),
        _ => None,
    })
    .await;
    let advertised = caps.displays;
    assert_eq!(choose_display(&advertised, &[]), Some(16));
    assert_eq!(choose_display(&advertised, &[16]), Some(17));

    // The first device takes 16; with 16 taken the second one's choice is 17.
    let (first, first_client, mut first_rx) =
        extend(&devices[0], &advertised, addr, host_fp, dir.path()).await.unwrap();
    assert_eq!(first, 16);
    let (second, second_client, mut second_rx) =
        extend(&devices[1], &advertised, addr, host_fp, dir.path()).await.unwrap();
    assert_eq!(second, 17);

    // Both get a stream of their own display; the host records one owner each.
    frames(&mut first_rx, 16).await;
    frames(&mut second_rx, 17).await;
    assert_eq!(host.assignment(16), Some(devices[0].fingerprint));
    assert_eq!(host.assignment(17), Some(devices[1].fingerprint));

    // A third has nothing left: it was refused 16 and 17, and the host kept both owners.
    let third = extend(&devices[2], &advertised, addr, host_fp, dir.path()).await;
    // Refused only because both displays are taken, not for another reason.
    assert_eq!(third.err().as_deref(), Some("every virtual display is taken"));
    assert_eq!(host.assignment(16), Some(devices[0].fingerprint));
    assert_eq!(host.assignment(17), Some(devices[1].fingerprint));

    probe.stop().await;
    first_client.stop().await;
    second_client.stop().await;
    host.shutdown().await;
}
