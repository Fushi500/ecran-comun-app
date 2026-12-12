//! A fresh desktop using the app's two local sockets. No running service,
//! desktop session, physical display, input injection or clipboard is needed.
//! Run with `cargo test --locked -p ecran-comun --test station_onboarding -- --ignored`.
#![cfg(target_os = "linux")]

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ec_client::control_api::{self, PrimaryTarget, Request, Response, StationState};
use ec_client::host_control::{self, HostRequest, HostStatus};
use ec_client::{own_host, station_control};

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Keep every process and its runtime directory isolated, even on a failed assertion.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Computer(tempfile::TempDir);

impl Computer {
    fn spawn(&self, args: &[&str]) -> Process {
        let dir = self.0.path();
        let child = Command::new(env!("CARGO_BIN_EXE_ecran-comun"))
            .env_clear()
            // CI builds FFmpeg and SDL outside the system library directories.
            // Keep the loader's search path while isolating the desktop and user state.
            .envs(std::env::var_os("LD_LIBRARY_PATH").map(|path| ("LD_LIBRARY_PATH", path)))
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env(host_control::REQUIRE_CONTROL_ENV, "1")
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/no-bus", dir.display()))
            .env("SDL_VIDEODRIVER", "offscreen")
            .env("SDL_AUDIO_DRIVER", "dummy")
            .env("LIBGL_ALWAYS_SOFTWARE", "true")
            .arg("--state-dir")
            .arg(dir)
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        Process(child)
    }

    fn host(&self, request: HostRequest) -> Result<Option<HostStatus>, String> {
        host_control::send_at(&self.0.path().join("ecran-comun/host-control.sock"), &request)
    }

    fn start_host(&self) -> Process {
        self.start_media("--synthetic")
    }

    fn start_media(&self, source: &str) -> Process {
        let mut child = self.spawn(&["host", source, "--bind", "127.0.0.1:0", "--no-clipboard"]);
        wait_for("the host panel", || {
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("host exited before opening its control socket: {status}");
            }
            self.host(HostRequest::Status).ok().flatten()
        });
        child
    }

    fn pin(&self) -> String {
        self.host(HostRequest::Pair { seconds: None }).unwrap().unwrap().pairing.unwrap().pin
    }

    fn call(&self, request: Request) -> Result<Response, String> {
        let line = control_api::encode_request(&request)?;
        let path = self.0.path().join("ecran-comun/control.sock");
        control_api::parse_response(&station_control::send_json_at(&path, &line)?)
    }

    fn state(&self) -> Option<StationState> {
        match self.call(Request::State).ok()? {
            Response::State(state) => Some(state),
            other => panic!("unexpected station response: {other:?}"),
        }
    }
}

#[test]
fn an_app_launch_cannot_start_without_control_or_disturb_the_running_host() {
    let computer = Computer(tempfile::tempdir().unwrap());
    let first = computer.start_host();
    let dir = computer.0.path();
    let address = own_host::read_address(dir).unwrap();
    let pin = computer.pin();
    let mut second = computer.spawn(&["host", "--synthetic", "--bind", "127.0.0.1:0", "--no-clipboard"]);
    assert!(!wait_for("refused duplicate", || second.0.try_wait().unwrap()).success());
    assert_eq!(own_host::read_address(dir), Some(address));
    let status = computer.host(HostRequest::Status).unwrap().unwrap();
    assert_eq!(status.pid, Some(first.0.id()));
    assert!(status.pairing.unwrap().pin == pin);
}

#[test]
fn a_disconnected_outbound_host_stays_visible_among_all_trusted_peers_except_self() {
    let computer = Computer(tempfile::tempdir().unwrap());
    let dir = computer.0.path();
    let me = ec_core::identity::Identity::generate("this computer").unwrap();
    me.save(&dir.join("identity")).unwrap();
    let trust = ec_core::trust::TrustStore::new();
    trust.add(me.fingerprint, "this computer");
    let laptop = [1; 32];
    trust.add(laptop, "laptop");
    trust.add([2; 32], "tablet");
    trust.save(&dir.join("trusted")).unwrap();
    let hosts = serde_json::json!([{
        "name": "laptop", "addr": "127.0.0.1:47900", "fingerprint": laptop
    }]);
    std::fs::write(dir.join("known-hosts.json"), hosts.to_string()).unwrap();

    let _host = computer.start_host();
    let status = computer.host(HostRequest::Status).unwrap().unwrap();
    let devices: Vec<_> = status.devices.iter().map(|d| (d.name.as_str(), d.connected)).collect();
    assert_eq!(devices, [("laptop", false), ("tablet", false)]);
}

#[test]
#[ignore = "requires SDL3 with an offscreen OpenGL renderer"]
fn fresh_station_links_locally_then_pairs_a_computer_and_its_second_screen() {
    let local = Computer(tempfile::tempdir().unwrap());
    let remote = Computer(tempfile::tempdir().unwrap());
    let mut station = local.spawn(&["station"]);
    let initial = wait_for("a fresh station", || local.state().filter(|s| s.running));
    assert_eq!(initial.primary, PrimaryTarget::This);
    assert!(initial.hosts.is_empty());
    assert_eq!(local.call(Request::Stop).unwrap(), Response::Ok);
    wait_for("station resume", || (local.call(Request::Start).ok()? == Response::Ok).then_some(()));

    // Unknown fingerprints are rejected before creating an extender identity.
    let unknown = Request::PairExtender { host: [1; 32], pin: "123456".into() };
    assert!(matches!(local.call(unknown).unwrap(), Response::Error { .. }));
    assert!(!local.0.path().join("identity-extender").exists());
    let mut own_host = local.start_host();
    wait_for("a local control link with no paired computers", || {
        local.state().filter(|s| s.hosts.is_empty() && s.roster.get(&s.device.name).is_some())
    });

    let mut other_host = remote.start_host();
    let address = own_host::read_address(remote.0.path()).unwrap().to_string();
    let pair = Request::PairHost { address, pin: remote.pin() };
    assert_eq!(local.call(pair).unwrap(), Response::Ok);
    let state = wait_for("the first paired computer to connect", || {
        local.state().filter(|s| s.running && s.hosts.len() == 1 && s.hosts[0].connected)
    });
    let host = state.hosts[0].fingerprint;
    let trust = local.0.path().join("trusted");
    let before = std::fs::read(&trust).unwrap();
    let pair = Request::PairExtender { host, pin: remote.pin() };
    assert_eq!(local.call(pair).unwrap(), Response::Ok);
    assert_eq!(remote.host(HostRequest::Status).unwrap().unwrap().devices.len(), 2);
    assert_eq!(local.state().unwrap().hosts.len(), 1);
    assert_eq!(std::fs::read(trust).unwrap(), before);
    // The synthetic backend has one main screen and no virtual display.
    let result = local.call(Request::ExtendHere { host }).unwrap();
    assert!(matches!(result, Response::Error { message } if message.contains("no extra display")));

    station_control::send_at(&local.0.path().join("ecran-comun/station.sock"), "quit").unwrap();
    assert_eq!(local.host(HostRequest::Stop).unwrap(), None);
    assert_eq!(remote.host(HostRequest::Stop).unwrap(), None);
    for process in [&mut station, &mut own_host, &mut other_host] {
        assert!(wait_for("clean shutdown", || process.0.try_wait().unwrap()).success());
    }
}

/// The original four slots include the local desktop. Fill the five new slots and
/// verify a rejected ninth host keeps its PIN, its trust list and this station intact.
#[test]
#[ignore = "requires SDL3 with an offscreen OpenGL renderer and a Linux HEVC encoder"]
fn eight_paired_computers_and_a_safe_full_station() {
    let local = Computer(tempfile::tempdir().unwrap());
    let mut station = local.spawn(&["station"]);
    wait_for("the empty station", || local.state().filter(|s| s.running));
    let mut peers = Vec::new();
    for count in 1..=8 {
        let remote = Computer(tempfile::tempdir().unwrap());
        let child = remote.start_media(if count == 8 { "--synthetic-hevc" } else { "--synthetic" });
        let address = own_host::read_address(remote.0.path()).unwrap().to_string();
        let pair = Request::PairHost { address, pin: remote.pin() };
        assert_eq!(local.call(pair).unwrap(), Response::Ok);
        let state = wait_for("every paired computer", || {
            local
                .state()
                .filter(|s| s.running && s.hosts.len() == count && s.hosts.iter().all(|h| h.connected))
        });
        assert_eq!(state.local_slot, 4);
        peers.push((remote, child));
    }

    let state = local.state().unwrap();
    let mut slots: Vec<_> = state.hosts.iter().map(|h| h.slot).collect();
    slots.sort_unstable();
    assert_eq!(slots, [1, 2, 3, 5, 6, 7, 8, 9]);
    let socket = local.0.path().join("ecran-comun/station.sock");
    let ninth = state.hosts.iter().find(|h| h.slot == 9).unwrap().fingerprint;
    for (slot, target) in [("9", PrimaryTarget::Host(ninth)), ("4", PrimaryTarget::This)] {
        let mut switch = local.spawn(&["station", "switch", slot]);
        assert!(wait_for("switch command", || switch.0.try_wait().unwrap()).success());
        wait_for("the selected desktop", || local.state().filter(|s| s.primary == target));
    }

    let known = &peers[7].0;
    let address = own_host::read_address(known.0.path()).unwrap().to_string();
    assert_eq!(local.call(Request::PairHost { address, pin: known.pin() }).unwrap(), Response::Ok);
    wait_for("re-pairing the same address in the last slot", || {
        local.state().filter(|s| {
            s.hosts.len() == 8 && s.hosts.iter().any(|h| h.slot == 9 && h.connected && h.fingerprint == ninth)
        })
    });

    let other = Computer(tempfile::tempdir().unwrap());
    let other_host = other.start_host();
    let address = own_host::read_address(other.0.path()).unwrap().to_string();
    let pin = other.pin();
    let file = local.0.path().join("trusted");
    let trust = std::fs::read(&file).unwrap();
    let response = local.call(Request::PairHost { address, pin: pin.clone() }).unwrap();
    assert!(matches!(response, Response::Error { message } if message.contains("eight computers")));
    assert_eq!(std::fs::read(file).unwrap(), trust);
    let status = other.host(HostRequest::Status).unwrap().unwrap();
    assert!(status.devices.is_empty());
    assert_eq!(status.pairing.unwrap().pin, pin);
    assert_eq!(local.state().unwrap().hosts.len(), 8);

    station_control::send_at(&socket, "quit").unwrap();
    assert!(wait_for("station shutdown", || station.0.try_wait().unwrap()).success());
    peers.push((other, other_host));
    for (peer, mut process) in peers {
        assert_eq!(peer.host(HostRequest::Stop).unwrap(), None);
        assert!(wait_for("host shutdown", || process.0.try_wait().unwrap()).success());
    }
}
