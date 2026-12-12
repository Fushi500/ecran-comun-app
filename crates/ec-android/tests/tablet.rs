//! The tablet's setups against synthetic hosts on loopback: the link announces the tablet,
//! a setup another device sends reaches it, and connect before leaving with real sessions.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ec_android::session::{CodecChoice, Core, Hooks, Link, SessionOptions, SessionRole, Subscription};
use ec_android::tablet::{Controller, detected_device};
use ec_core::Role;
use ec_core::client::{Client, ClientConfig};
use ec_core::host::{Host, HostConfig, HostEvent};
use ec_core::identity::Identity;
use ec_core::proto::msg::{
    Assignment, DeviceInfo, DisplayInfo, Setup, SetupAction, device_caps, os_code, product_code,
};
use ec_core::trust::TrustStore;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

struct Rig {
    rt: Runtime,
    host: Host,
    events: tokio::sync::mpsc::UnboundedReceiver<HostEvent>,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Rig {
        // Two workers, like the app's own runtime: nextest runs every test in its own process at
        // once, and a runtime per CPU in each one runs out of threads under the CI's task limit.
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let display = |id, is_virtual| DisplayInfo {
            id,
            name: format!("d{id}"),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            is_virtual,
        };
        let cfg = HostConfig::synthetic(vec![display(0, false), display(1, true)], dir.path().join("in"));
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
        Rig { rt, host, events, _dir: dir }
    }

    fn addr(&self) -> SocketAddr {
        self.host.local_addr()
    }

    fn pin(&self) -> String {
        let _enter = self.rt.enter();
        self.host.open_pairing(Duration::from_secs(60))
    }
}

fn tablet(dir: &std::path::Path, rigs: &[&Rig]) -> (Arc<Controller>, Vec<String>) {
    let core = Arc::new(Core::open(dir, "tab").unwrap());
    let fps = rigs.iter().map(|rig| core.pair(rig.addr(), &rig.pin()).unwrap().fingerprint).collect();
    (Controller::open(core, detected_device("tab", product_code::TABLET, true)), fps)
}

fn state(controller: &Controller) -> Value {
    serde_json::from_str::<Value>(&controller.state_event()).unwrap()["state"].clone()
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn station(display: u8) -> SessionOptions {
    SessionOptions {
        role: SessionRole::Station,
        display: Some(display),
        max_width: 0,
        max_height: 0,
        max_kbps: 0,
        max_fps: 30,
        codec: CodecChoice::Synthetic,
        video: true,
        audio: false,
        mirror: false,
        side: ec_core::proto::msg::Side::Right,
    }
}

#[test]
fn the_link_announces_the_tablet_and_a_setup_from_another_device_opens_the_viewer() {
    let rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = tablet(dir.path(), &[&rig]);

    // The link connects by itself and the host lists the tablet in its `Devices`.
    wait_for("the link and the roster", || {
        let s = state(&controller);
        let listed = s["roster"].as_array()?.iter().any(|d| d["name"] == "tab");
        (s["hosts"][0]["connected"] == true && listed).then_some(())
    });

    // Another device, paired with the same host, picks "tab shows this host".
    let desk = Arc::new(Identity::generate("desk").unwrap());
    let (host_fp, _) = rig
        .rt
        .block_on(ec_core::pairing::pair_with_host(&desk, &TrustStore::new(), rig.addr(), &rig.pin()))
        .unwrap();
    let config = ClientConfig {
        role: Role::Station,
        host_addr: rig.addr(),
        host_fingerprint: host_fp,
        subscribe: Vec::new(),
        activate: false,
        incoming_dir: dir.path().join("desk-in"),
        reconnect: false,
        device: Some(DeviceInfo {
            name: "desk".into(),
            os: os_code::LINUX,
            product: product_code::DESKTOP,
            caps: device_caps::STATION,
            sure: true,
        }),
    };
    let client = {
        let _enter = rig.rt.enter();
        let (client, mut events) = Client::start(desk, config);
        rig.rt.block_on(async {
            while let Some(event) = events.recv().await {
                if matches!(event, ec_core::client::ClientEvent::Connected { .. }) {
                    break;
                }
            }
        });
        client
    };
    let view = |issued_ms, action| Setup {
        issued_ms,
        nonce: 1,
        label: "desk picks".into(),
        assignments: vec![Assignment { device: "tab".into(), action }],
    };
    client.send_setup(view(10, SetupAction::View { host: host_fp }));
    let action: Value = serde_json::from_str(&wait_for("the open action", || {
        controller.next_action(Duration::from_millis(200))
    }))
    .unwrap();
    assert_eq!(
        action,
        json!({ "type": "open", "host": fps[0], "mode": "view", "place": 0, "origin": "remote", "revision": 1 })
    );

    // A host this tablet has not paired: one line, nothing opened.
    std::thread::sleep(Duration::from_millis(300));
    client.send_setup(view(20, SetupAction::View { host: [9; 32] }));
    let action: Value =
        serde_json::from_str(&wait_for("the notice", || controller.next_action(Duration::from_millis(200))))
            .unwrap();
    assert_eq!(action, json!({ "type": "notice", "text": "Setup desk picks: that host is not paired here" }));
    rig.rt.block_on(client.stop());
}

#[test]
fn connect_before_leaving_with_real_sessions() {
    let (a, b) = (Rig::new(), Rig::new());
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = tablet(dir.path(), &[&a, &b]);
    let timeout = Duration::from_secs(5);

    let on_a = controller.start_session(&fps[0], station(0)).unwrap();
    let session = controller.session(on_a).unwrap();
    assert_eq!(session.wait_subscribed(timeout), Subscription::Ok(0));
    assert_eq!(state(&controller)["primary"], fps[0]);

    // B has no display 7: refused, and A keeps streaming.
    let refused = controller.handover(&fps[1], station(7), &[7], timeout).unwrap_err();
    assert_eq!(refused, "no such display");
    assert!(controller.session(on_a).is_some());
    assert_eq!(state(&controller)["primary"], fps[0]);

    // B streams, then A stops.
    let (on_b, display) = controller.handover(&fps[1], station(0), &[0], timeout).unwrap();
    assert_eq!(display, 0);
    assert!(controller.session(on_a).is_none());
    assert!(controller.session(on_b).unwrap().is_connected());
    assert_eq!(state(&controller)["primary"], fps[1]);

    // Once A is free again its link comes back.
    wait_for("A's link", || (state(&controller)["hosts"][0]["connected"] == true).then_some(()));

    // Showing B already: choosing B again opens nothing; choosing A does.
    let primary = |fp: &str| json!({ "name": "primary", "args": { "host": fp } }).to_string();
    assert_eq!(controller.call(&primary(&fps[1])), r#"{"value":null}"#);
    assert_eq!(controller.next_action(Duration::ZERO), None);
    controller.call(&primary(&fps[0]));
    let action: Value = serde_json::from_str(&controller.next_action(Duration::ZERO).unwrap()).unwrap();
    assert_eq!((action["type"].clone(), action["host"].clone()), (json!("open"), json!(fps[0])));

    // Another screen of the same host: the old session stops first, so a refusal closes the viewer.
    assert!(controller.handover(&fps[1], station(7), &[7], timeout).is_err());
    assert!(controller.session(on_b).is_none());
    assert_eq!(controller.next_action(Duration::ZERO).as_deref(), Some(r#"{"type":"close"}"#));
    assert_eq!(state(&controller)["primary"], "this");
}

#[test]
fn a_link_still_connecting_never_comes_back_after_stop() {
    let rig = Rig::new();
    let (dir, fingerprint, silent) = silent_host(&rig);
    let core = Core::open(dir.path(), "tab").unwrap();
    let fp = ec_client::control_api::parse_fingerprint(&fingerprint).unwrap();
    let link = Link::start(&core, fp, Hooks::default()).unwrap();
    let mut buf = [0u8; 2048];
    wait_for("the first handshake packet", || silent.recv(&mut buf).ok());

    let started = Instant::now();
    link.stop();
    let stopped = started.elapsed();
    eprintln!("Stopped a pending handshake in {stopped:?}");
    assert!(stopped < Duration::from_secs(1), "stop took {stopped:?}");
    // Packets already on their way are drained; after that the attempt sends nothing more.
    std::thread::sleep(Duration::from_millis(300));
    silent.set_nonblocking(true).unwrap();
    while silent.recv(&mut buf).is_ok() {}
    silent.set_nonblocking(false).unwrap();
    let quiet_until = Instant::now() + Duration::from_secs(3);
    let mut late = 0;
    while Instant::now() < quiet_until {
        if silent.recv(&mut buf).is_ok() {
            late += 1;
        }
    }
    assert_eq!(late, 0, "a stopped link kept connecting");
}

/// Pairs a tablet with `rig`, then moves that host to a socket that answers nothing, so a
/// connection to it hangs in its handshake. Returns the core's directory, the host's
/// fingerprint and the silent socket.
fn silent_host(rig: &Rig) -> (tempfile::TempDir, String, std::net::UdpSocket) {
    let dir = tempfile::tempdir().unwrap();
    let entry = Core::open(dir.path(), "tab").unwrap().pair(rig.addr(), &rig.pin()).unwrap();
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    silent.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let hosts = dir.path().join("hosts.json");
    let mut list: Value = serde_json::from_slice(&std::fs::read(&hosts).unwrap()).unwrap();
    list[0]["addr"] = json!(silent.local_addr().unwrap().to_string());
    std::fs::write(&hosts, list.to_string()).unwrap();
    (dir, entry.fingerprint, silent)
}

#[test]
fn a_handover_waits_for_a_link_of_its_host_that_is_still_closing() {
    let rig = Rig::new();
    let (dir, fp, silent) = silent_host(&rig);
    let core = Arc::new(Core::open(dir.path(), "tab").unwrap());
    let controller = Controller::open(core, detected_device("tab", product_code::TABLET, true));
    // The controller's link to the host is connecting, and stays stuck there. Every client
    // has its own UDP port, so the link's packets are told apart from the session's.
    let mut buf = [0u8; 2048];
    let link_port = wait_for("the link's first handshake packet", || {
        silent.recv_from(&mut buf).ok().map(|(_, from)| from.port())
    });

    // Stop drops the link on another thread, racing the new handover.
    let stopping = {
        let controller = controller.clone();
        std::thread::spawn(move || {
            assert_eq!(controller.call(r#"{"name":"stop"}"#), r#"{"value":null}"#);
            Instant::now()
        })
    };
    // Stop first supersedes any older open. Start this one only after that intent
    // has reached the viewer, while the link can still be closing in the background.
    let close = controller.next_action(Duration::from_secs(3)).unwrap();
    assert_eq!(close, r#"{"type":"close"}"#);
    // The host never answers, so the handover fails; what matters is when it connects.
    let handover = {
        let controller = controller.clone();
        std::thread::spawn(move || controller.handover(&fp, station(0), &[0], Duration::from_millis(100)))
    };
    let first_packet = wait_for("the handover's first packet", || match silent.recv_from(&mut buf) {
        Ok((_, from)) if from.port() != link_port => Some(Instant::now()),
        _ => None,
    });
    let link_stopped = stopping.join().unwrap();
    assert!(handover.join().unwrap().is_err());
    // The session connected only once the link had closed (the stop call returns just after).
    assert!(
        first_packet + Duration::from_millis(250) >= link_stopped,
        "the session connected {:?} before the link stopped",
        link_stopped - first_packet
    );
}

#[test]
fn dropping_the_controller_stops_its_sessions_and_the_host_sees_the_client_go() {
    let mut rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = tablet(dir.path(), &[&rig]);
    let me = ec_client::control_api::parse_fingerprint(&controller.core().fingerprint()).unwrap();
    // Not running: no link to the host, only the session.
    controller.call(r#"{"name":"stop"}"#);
    let on = controller.start_session(&fps[0], station(0)).unwrap();
    assert_eq!(controller.session(on).unwrap().wait_subscribed(Duration::from_secs(5)), Subscription::Ok(0));
    while rig.events.try_recv().is_ok() {}

    // The control thread holds the controller only for a moment: wait until this is the last.
    while Arc::strong_count(&controller) > 1 {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(controller);
    // The session closes its connection: the host hears it at once, not only when the
    // connection times out on its side (5 s).
    rig.rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = rig.events.recv().await {
                if matches!(event, HostEvent::ClientDisconnected { client } if client == me) {
                    return;
                }
            }
            panic!("the host stopped");
        })
        .await
        .expect("the host never saw the tablet go");
    });
}

/// A UDP relay to `upstream` that delays every packet by `delay` each way, like a slow
/// network. Each client gets its own upstream socket, so the host tells them apart.
fn relay(rt: &Runtime, upstream: SocketAddr, delay: Duration) -> SocketAddr {
    use tokio::net::UdpSocket;
    rt.block_on(async {
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = front.local_addr().unwrap();
        tokio::spawn(async move {
            let mut backs: std::collections::HashMap<SocketAddr, Arc<UdpSocket>> = Default::default();
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                let back = match backs.get(&from) {
                    Some(back) => back.clone(),
                    None => {
                        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                        back.connect(upstream).await.unwrap();
                        let (theirs, front) = (back.clone(), front.clone());
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 65536];
                            while let Ok(n) = theirs.recv(&mut buf).await {
                                let (data, front) = (buf[..n].to_vec(), front.clone());
                                tokio::spawn(async move {
                                    tokio::time::sleep(delay).await;
                                    let _ = front.send_to(&data, from).await;
                                });
                            }
                        });
                        backs.insert(from, back.clone());
                        back
                    }
                };
                let data = buf[..n].to_vec();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = back.send(&data).await;
                });
            }
        });
        addr
    })
}

/// A tablet paired with `rigs`, each reached through a relay that adds `delay` each way.
fn slow_tablet(dir: &std::path::Path, rigs: &[&Rig], delay: Duration) -> (Arc<Controller>, Vec<String>) {
    let fps: Vec<String> = {
        let core = Core::open(dir, "tab").unwrap();
        rigs.iter().map(|rig| core.pair(rig.addr(), &rig.pin()).unwrap().fingerprint).collect()
    };
    let hosts = dir.join("hosts.json");
    let mut list: Value = serde_json::from_slice(&std::fs::read(&hosts).unwrap()).unwrap();
    for (i, rig) in rigs.iter().enumerate() {
        list[i]["addr"] = json!(relay(&rig.rt, rig.addr(), delay).to_string());
    }
    std::fs::write(&hosts, list.to_string()).unwrap();
    let core = Arc::new(Core::open(dir, "tab").unwrap());
    (Controller::open(core, detected_device("tab", product_code::TABLET, true)), fps)
}

fn extender(display: u8) -> SessionOptions {
    SessionOptions { role: SessionRole::Extender, ..station(display) }
}

/// Connections the host saw the tablet make or close since the last call.
fn comings_and_goings(rig: &mut Rig, me: [u8; 32]) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(event) = rig.events.try_recv() {
        match event {
            HostEvent::ClientConnected { client, .. } if client == me => seen.push("connected".to_owned()),
            HostEvent::ClientDisconnected { client } if client == me => seen.push("disconnected".to_owned()),
            _ => {}
        }
    }
    seen
}

#[test]
fn a_probe_answers_from_the_link_and_leaves_it_connected() {
    let mut rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = tablet(dir.path(), &[&rig]);
    let me = ec_client::control_api::parse_fingerprint(&controller.core().fingerprint()).unwrap();
    wait_for("the link", || (state(&controller)["hosts"][0]["connected"] == true).then_some(()));
    // Let the link's own connect settle, then watch only what the probe does.
    std::thread::sleep(Duration::from_millis(300));
    comings_and_goings(&mut rig, me);

    let displays = controller.probe(&fps[0]).unwrap();
    assert_eq!(displays.iter().map(|d| (d.id, d.is_virtual)).collect::<Vec<_>>(), [(0, false), (1, true)]);
    // A follow probes the next host first: stopping its link and connecting again cost
    // two closes and a handshake before the switch even started.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(comings_and_goings(&mut rig, me), Vec::<String>::new());
    assert_eq!(state(&controller)["hosts"][0]["connected"], true);
}

#[test]
fn stopping_a_session_on_a_slow_network_does_not_wait_for_the_close_to_drain() {
    let mut rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    // 250 ms each way: QUIC keeps a closed connection draining 3 PTOs, over 1.5 s here.
    let (controller, fps) = slow_tablet(dir.path(), &[&rig], Duration::from_millis(250));
    let me = ec_client::control_api::parse_fingerprint(&controller.core().fingerprint()).unwrap();
    controller.call(r#"{"name":"stop"}"#);
    let on = controller.start_session(&fps[0], extender(1)).unwrap();
    assert_eq!(controller.session(on).unwrap().wait_subscribed(Duration::from_secs(10)), Subscription::Ok(1));
    comings_and_goings(&mut rig, me);

    let started = Instant::now();
    controller.stop_session(on);
    let took = started.elapsed();
    assert!(took < Duration::from_millis(800), "stopping the session took {took:?}");
    // The close still reaches the host at once (one trip), not after its idle timeout.
    wait_for("the host to see the tablet go", || {
        comings_and_goings(&mut rig, me).contains(&"disconnected".to_owned()).then_some(())
    });
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the host saw the close after {:?}",
        started.elapsed()
    );
}

/// The follow switch the main station asks for, timed: the tablet extends host A, has a link
/// to host B, and moves to B as the viewer does (probe, then connect before leaving). Run
/// with `--ignored --nocapture` to see the phases.
#[test]
#[ignore = "timing report, not a check"]
fn follow_switch_timing() {
    let (a, b) = (Rig::new(), Rig::new());
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = slow_tablet(dir.path(), &[&a, &b], Duration::from_millis(40));
    let timeout = Duration::from_secs(8);
    wait_for("both links", || {
        let s = state(&controller);
        (s["hosts"][0]["connected"] == true && s["hosts"][1]["connected"] == true).then_some(())
    });
    let (on_a, _) = controller.handover(&fps[0], extender(1), &[1], timeout).unwrap();
    assert!(controller.session(on_a).is_some());
    wait_for("B's link", || (state(&controller)["hosts"][1]["connected"] == true).then_some(()));
    std::thread::sleep(Duration::from_millis(500));

    let started = Instant::now();
    let displays = controller.probe(&fps[1]).unwrap();
    let probed = started.elapsed();
    assert!(displays.iter().any(|d| d.is_virtual));
    let (on_b, _) = controller.handover(&fps[1], extender(1), &[1], timeout).unwrap();
    let total = started.elapsed();
    assert!(controller.session(on_a).is_none() && controller.session(on_b).is_some());
    println!("follow over 80 ms RTT: probe {probed:?}, handover {:?}, total {total:?}", total - probed);
}

/// Repeatedly switch back before the next reconciliation tick, like a quick check on
/// the other PC. Use the same relay for each host and print each phase separately.
#[test]
#[ignore = "timing report, not a check"]
fn rapid_follow_timing() {
    let (a, b) = (Rig::new(), Rig::new());
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = slow_tablet(dir.path(), &[&a, &b], Duration::from_millis(40));
    let timeout = Duration::from_secs(8);
    wait_for("both links", || {
        let s = state(&controller);
        (s["hosts"][0]["connected"] == true && s["hosts"][1]["connected"] == true).then_some(())
    });
    let (mut current, _) = controller.handover(&fps[0], extender(1), &[1], timeout).unwrap();
    for index in 1..=8 {
        std::thread::sleep(Duration::from_millis(250));
        let target = &fps[index % 2];
        let started = Instant::now();
        assert!(controller.probe(target).unwrap().iter().any(|d| d.is_virtual));
        let probed = started.elapsed();
        let (next, _) = controller.handover(target, extender(1), &[1], timeout).unwrap();
        let total = started.elapsed();
        assert!(controller.session(current).is_none());
        assert!(controller.session(next).unwrap().is_connected());
        current = next;
        println!(
            "switch {index} over 80 ms RTT: probe {probed:?}, handover {:?}, total {total:?}",
            total - probed
        );
    }
}

#[test]
fn returning_to_the_previous_computer_during_handover_is_not_ignored() {
    let (a, b) = (Rig::new(), Rig::new());
    let dir = tempfile::tempdir().unwrap();
    // Enough delay to make both sessions visible to the controller during handover.
    let (controller, fps) = slow_tablet(dir.path(), &[&a, &b], Duration::from_millis(80));
    let timeout = Duration::from_secs(8);
    let primary = |host: &str| {
        let request = json!({"name":"primary","args":{"host":host}});
        assert_eq!(controller.call(&request.to_string()), r#"{"value":null}"#);
    };
    let expect_open = |host: &str| {
        let open = controller.next_action(Duration::ZERO).expect("switch queued");
        let action: Value = serde_json::from_str(&open).unwrap();
        assert_eq!(action["host"], host);
        action["revision"].as_u64().unwrap()
    };
    let old = controller.start_session(&fps[0], extender(1)).unwrap();
    assert_eq!(controller.session(old).unwrap().wait_subscribed(timeout), Subscription::Ok(1));
    // A close and immediate return to the same live screen can be coalesced.
    // Delivering the obsolete close to Android would finish the viewer.
    primary("this");
    primary(&fps[0]);
    expect_open(&fps[0]);
    assert!(controller.next_action(Duration::ZERO).is_none());
    assert_eq!(controller.handover_from(old, &fps[0], extender(1), &[1], timeout).unwrap(), (old, 1));
    // Kotlin has taken B off the queue but has not started its worker yet.
    primary(&fps[1]);
    let b_revision = expect_open(&fps[1]);
    primary(&fps[0]);
    assert_eq!(controller.probe_for(b_revision, &fps[1]).unwrap_err(), "the screen choice changed");
    let stale = controller.handover_for(b_revision, old, &fps[1], extender(1), &[1], timeout);
    assert_eq!(stale.unwrap_err(), "the screen choice changed");
    assert!(controller.session(old).unwrap().is_connected());
    let a_revision = expect_open(&fps[0]);
    assert_eq!(
        controller.handover_for(a_revision, old, &fps[0], extender(1), &[1], timeout).unwrap(),
        (old, 1)
    );
    // During handover A and B are both live. Repeating B changes nothing, but switching
    // back to A cancels B without stopping A or posting a false connection failure.
    primary(&fps[1]);
    expect_open(&fps[1]);
    let change = {
        let controller = controller.clone();
        let host = fps[1].clone();
        std::thread::spawn(move || controller.handover_from(old, &host, extender(1), &[1], timeout))
    };
    wait_for("the pending viewer", || (state(&controller)["primary"] == fps[1]).then_some(()));
    primary(&fps[1]);
    assert!(controller.next_action(Duration::ZERO).is_none(), "duplicate switch");
    primary(&fps[0]);
    expect_open(&fps[0]);
    assert_eq!(change.join().unwrap().unwrap_err(), "the screen choice changed");
    assert!(controller.session(old).unwrap().is_connected());
    // Kotlin consumes that final return action. It must not reconnect, re-adopt or
    // remove A's extra display. A stale Android handle cannot retain the session.
    let live = controller.session(old).unwrap();
    let (kept, display) = controller.handover_from(old, &fps[0], extender(1), &[1], timeout).unwrap();
    assert_eq!((kept, display), (old, 1));
    assert!(Arc::ptr_eq(&live, &controller.session(kept).unwrap()));
    let menu = state(&controller);
    assert_eq!(menu["primary"], fps[0]);
    assert!(menu["notice"].is_null());
    assert!(controller.next_action(Duration::ZERO).is_none());
    let (new, _) = controller.handover_from(old + 99, &fps[0], extender(1), &[1], timeout).unwrap();
    assert_ne!(new, old);
    assert!(controller.session(old).is_none());
    let (changed, display) = controller.handover_from(new, &fps[0], station(0), &[0], timeout).unwrap();
    assert_ne!(changed, new);
    assert_eq!(display, 0);
}

#[test]
fn probing_a_connecting_link_uses_one_connection() {
    let mut rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let (controller, fps) = slow_tablet(dir.path(), &[&rig], Duration::from_millis(35));
    let me = ec_client::control_api::parse_fingerprint(&controller.core().fingerprint()).unwrap();
    // Start the idle link, then immediately probe while its first packets are in flight.
    controller.reconcile();
    let displays = controller.probe(&fps[0]).unwrap();
    assert!(displays.iter().any(|d| d.is_virtual));
    assert_eq!(state(&controller)["hosts"][0]["connected"], true);
    assert_eq!(comings_and_goings(&mut rig, me), ["connected"]);
}
