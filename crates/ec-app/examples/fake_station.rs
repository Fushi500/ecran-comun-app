//! A stand-in station for trying the menu app: serves the JSON control endpoint at
//! `$XDG_RUNTIME_DIR/ecran-comun/control.sock` with made-up devices and hosts, and applies
//! `screen`, `screens`, `show`, `primary`, `start`, `stop`, `rename` and `change_product`
//! to that state through the same helpers the real station uses. Nothing is sent anywhere.
//!
//! Point `XDG_RUNTIME_DIR` at an empty temporary directory so a real station's socket is
//! never touched:
//!
//! ```text
//! XDG_RUNTIME_DIR=$(mktemp -d) cargo run -p ec-app --example fake_station
//! ```

#[cfg(target_os = "linux")]
fn main() {
    use std::sync::mpsc;

    use ec_client::config::DeviceOverride;
    use ec_client::control_api::{
        self, HostSlot, HostStatus, PrimaryTarget, Request, Response, StationState,
    };
    use ec_client::linux::control::{ControlRequest, listen_json};
    use ec_client::setups::{Roster, Screen, ScreenMode, Side, Stamp, Target};
    use ec_core::proto::msg::{DeviceEntry, DeviceInfo, device_caps, os_code, product_code};

    const HOST_A: [u8; 32] = [0xa1; 32];
    const HOST_B: [u8; 32] = [0xb2; 32];
    let info = |name: &str, product, caps, sure| DeviceInfo {
        name: name.into(),
        os: os_code::LINUX,
        product,
        caps,
        sure,
    };
    let screen = device_caps::OWN_SCREEN | device_caps::EXTEND | device_caps::STATION;
    let mut roster = Roster::default();
    roster.merge(&[
        DeviceEntry { fingerprint: [0x11; 32], info: info("laptop-1", product_code::LAPTOP, screen, true) },
        DeviceEntry {
            fingerprint: [0x22; 32],
            info: info("tablet-1", product_code::TABLET, device_caps::OWN_SCREEN | device_caps::EXTEND, true),
        },
        // A device that can show a host but not be an extra screen (no extend capability).
        DeviceEntry {
            fingerprint: [0x33; 32],
            info: info(
                "screen-1",
                product_code::LAPTOP,
                device_caps::OWN_SCREEN | device_caps::STATION,
                true,
            ),
        },
        DeviceEntry {
            fingerprint: HOST_A,
            info: info("host-a", product_code::DESKTOP, device_caps::HOST, true),
        },
        DeviceEntry {
            fingerprint: HOST_B,
            info: info("host-b", product_code::LAPTOP, device_caps::HOST, true),
        },
    ]);
    let mut arrangement = ec_client::setups::Arrangement::new();
    arrangement.insert(
        "laptop-1".into(),
        Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
    );
    arrangement.insert(
        "tablet-1".into(),
        Screen { mode: ScreenMode::Extend, place: 3, target: Target::Stay(HOST_B), side: Side::Left },
    );
    arrangement.insert(
        "screen-1".into(),
        Screen { mode: ScreenMode::View, place: 2, target: Target::Stay(HOST_B), side: Side::Right },
    );
    let mut state = StationState {
        device: info("station-1", product_code::DESKTOP, device_caps::STATION, false),
        roster,
        arrangement,
        primary: PrimaryTarget::Host(HOST_A),
        running: true,
        local_slot: 4,
        hosts: vec![
            HostSlot {
                slot: 1,
                name: "Host A".into(),
                address: "127.0.0.1:47901".parse().expect("address"),
                fingerprint: HOST_A,
                connected: true,
                status: HostStatus::Online,
                last_seen_ms: None,
                reason: None,
            },
            HostSlot {
                slot: 2,
                name: "Host B".into(),
                address: "127.0.0.1:47902".parse().expect("address"),
                fingerprint: HOST_B,
                connected: false,
                status: HostStatus::Refused,
                last_seen_ms: None,
                reason: Some("the host does not trust this device".into()),
            },
        ],
        notice: None,
    };

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let (tx, rx) = mpsc::channel();
    {
        let _guard = runtime.enter();
        if let Err(e) = listen_json(tx, std::sync::Arc::new(|| {})) {
            eprintln!("fake station: {e}");
            std::process::exit(1);
        }
    }
    eprintln!(
        "fake station: serving {}",
        ec_client::linux::control::control_socket_path().expect("path").display()
    );
    let mut overrides = DeviceOverride::default();
    while let Ok((request, reply)) = rx.recv() {
        let ControlRequest::Api(request) = request else { continue };
        eprintln!("fake station: {request:?}");
        let primary = match state.primary {
            PrimaryTarget::Host(fp) => Some(fp),
            PrimaryTarget::This => None,
        };
        let response = match request {
            Request::State => Response::State(state.clone()),
            Request::Start => {
                state.running = true;
                Response::Ok
            }
            Request::Stop => {
                state.running = false;
                Response::Ok
            }
            Request::Primary { host } => {
                state.primary = host;
                Response::Ok
            }
            Request::Screen { name, mode, place, target, side } => control_api::apply_screen(
                &mut state.arrangement,
                &name,
                Screen { mode, place, target, side },
                primary,
                Stamp::now(),
            )
            .map_or_else(Response::error, |_| Response::Ok),
            Request::Screens { screens } => {
                control_api::apply_screens(&mut state.arrangement, &screens, primary, Stamp::now())
                    .map_or_else(Response::error, |_| Response::Ok)
            }
            Request::Show { name, host } => {
                control_api::apply_show(&mut state.arrangement, &name, host, primary, Stamp::now())
                    .map_or_else(Response::error, |_| Response::Ok)
            }
            Request::Rename { name } => control_api::apply_rename(&mut state.device, &mut overrides, &name)
                .map_or_else(Response::error, |_| Response::Ok),
            Request::ChangeProduct { name, product } => control_api::apply_change_product(
                &mut state.device,
                &mut overrides,
                &mut state.roster,
                &name,
                product,
            )
            .map_or_else(Response::error, |_| Response::Ok),
            Request::PairHost { .. } | Request::PairExtender { .. } => {
                Response::error("the stand-in station cannot pair")
            }
            Request::ExtendHere { host } => {
                if state.hosts.iter().any(|slot| slot.fingerprint == host) {
                    state.primary = PrimaryTarget::Host(host);
                    Response::Ok
                } else {
                    Response::error("That computer is not paired here.")
                }
            }
        };
        let _ = reply.send(response);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the stand-in station runs on Linux only");
}
