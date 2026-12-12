//! Unix-socket control plane shared by the Linux and macOS stations:
//! - `station.sock`: plain-text CLI requests (`start`, `stop`, `switch N`, `extend N`, `quit`).
//! - `control.sock`: JSON-line API (`crate::control_api`) used by `ecran-comun-app` and `ecran-comun control`.

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use ec_core::proto::Fingerprint;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::control_api::{self, MAX_LINE_BYTES};
use crate::network::Wake;
use crate::unix_socket::{check_owned_entry, ensure_private_dir};

/// A request to the running station.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Start,
    Stop,
    Switch(u8, Instant),
    Quit,
    /// Settings from the tray: written to station.json and applied (a running station
    /// reconnects with them).
    SetResolution(crate::config::Resolution),
    SetMaxMbps(u32),
    /// Show each picture at once (true) or on the screen's vertical blank (false).
    SetPresentWithoutVsync(bool),
    SetHotkeys(crate::config::HotkeyScheme),
    /// Audio output device (None: the system default); applied live.
    SetAudioOutput(Option<String>),
    /// Microphone device, [`crate::config::MIC_OFF`] or None for the default.
    SetAudioInput(Option<String>),
    OpenConfig,
    /// Show host `slot`'s extra (virtual) display on this screen, as its extender.
    Extend(u8),
}

impl Request {
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let request = match (words.next()?, words.next()) {
            ("start", None) => Self::Start,
            ("stop", None) => Self::Stop,
            ("quit", None) => Self::Quit,
            ("switch", Some(slot)) => Self::Switch(
                slot.parse().ok().filter(|s| crate::config::STATION_SLOTS.contains(s))?,
                Instant::now(),
            ),
            ("extend", Some(slot)) => {
                Self::Extend(slot.parse().ok().filter(|s| crate::config::STATION_SLOTS.contains(s))?)
            }
            _ => return None,
        };
        words.next().is_none().then_some(request)
    }
}

/// Private per-user runtime directory for station sockets (`$XDG_RUNTIME_DIR/ecran-comun` on
/// Linux; on macOS, where `XDG_RUNTIME_DIR` is usually unset, `$TMPDIR/ecran-comun`).
fn runtime_dir() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(target_os = "macos") => std::env::temp_dir(),
        None => return Err("XDG_RUNTIME_DIR is not set".into()),
    };
    Ok(base.join("ecran-comun"))
}

/// `$XDG_RUNTIME_DIR/ecran-comun/station.sock` (macOS fallback: `$TMPDIR/ecran-comun/station.sock`).
pub fn socket_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join("station.sock"))
}

/// Sends one request line to the running station and returns its answer.
pub fn send(line: &str) -> Result<String, String> {
    let path = socket_path()?;
    send_at(&path, line)
}

/// Sends one request line to the station socket at `path` and returns its answer.
pub fn send_at(path: &Path, line: &str) -> Result<String, String> {
    let mut stream =
        UnixStream::connect(path).map_err(|e| format!("no station is running ({}: {e})", path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    writeln!(stream, "{line}").map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).map_err(|e| e.to_string())?;
    let answer = answer.trim_end().to_owned();
    match answer.strip_prefix("error: ") {
        Some(error) => Err(error.to_owned()),
        None if answer == "ok" => Ok(answer),
        None => Err(format!("the station closed the connection without an answer ({answer:?})")),
    }
}

/// The UI thread's answer to one request.
pub type Reply = tokio::sync::oneshot::Sender<Result<(), String>>;

/// Listens on the control socket and hands each request to the UI thread, which answers it.
/// Call inside the runtime. Refuses to start when another station answers on the socket.
pub fn listen(requests: std_mpsc::Sender<(Request, Reply)>, wake: Wake) -> Result<(), String> {
    listen_at(&socket_path()?, requests, wake)
}

/// Listens on the plain-text station socket at `path`. Call inside the tokio runtime.
pub fn listen_at(
    path: &Path,
    requests: std_mpsc::Sender<(Request, Reply)>,
    wake: Wake,
) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| format!("{}: socket has no parent", path.display()))?;
    ensure_private_dir(dir)?;
    check_owned_entry(path)?;
    if UnixStream::connect(path).is_ok() {
        return Err("another station is already running".into());
    }
    // A socket left by a station that crashed: nobody answers on it.
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (requests, wake) = (requests.clone(), wake.clone());
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut read = tokio::io::BufReader::new(read);
                if read.read_line(&mut line).await.is_err() {
                    return;
                }
                let answer = match Request::parse(&line) {
                    Some(request) => {
                        let (reply, answer) = tokio::sync::oneshot::channel();
                        if requests.send((request, reply)).is_err() {
                            "error: the station is closing\n".to_owned()
                        } else {
                            wake();
                            match tokio::time::timeout(Duration::from_secs(5), answer).await {
                                Ok(Ok(Ok(()))) => "ok\n".to_owned(),
                                Ok(Ok(Err(e))) => format!("error: {}\n", e.replace('\n', " ")),
                                Ok(Err(_)) => "error: the station is closing\n".to_owned(),
                                Err(_) => "error: the station did not answer in 5 s\n".to_owned(),
                            }
                        }
                    }
                    None => format!("error: unknown request {:?}\n", line.trim()),
                };
                let _ = write.write_all(answer.as_bytes()).await;
            });
        }
    });
    Ok(())
}

/// Removes the socket file when the station leaves.
pub fn remove_socket() {
    if let Ok(path) = socket_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Request handed from the JSON control socket (or async pairing task) to the UI thread.
#[derive(Debug)]
pub enum ControlRequest {
    Api(control_api::Request),
    FinishPairExtender {
        host: Fingerprint,
    },
    FinishPairHost {
        /// Kept through the config write so two requests cannot claim the last slot.
        reservation: tokio::sync::MutexGuard<'static, ()>,
        address: SocketAddr,
        fingerprint: Fingerprint,
        name: String,
        own_fingerprint: Fingerprint,
    },
}

/// The UI thread's JSON response to one control request.
pub type ControlReply = tokio::sync::oneshot::Sender<control_api::Response>;

/// Validate capacity against the saved configuration before loading an identity,
/// exchanging the PIN or updating trust. A known address may reuse its current slot.
fn reserve_host(path: &Path, address: SocketAddr) -> Result<tokio::sync::MutexGuard<'static, ()>, String> {
    static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let reservation = PAIRING.try_lock().map_err(|_| "Finish pairing the other computer first.")?;
    let text = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(reservation),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let config = crate::config::Config::parse(&text)?;
    if config.hosts.len() >= usize::from(crate::config::MAX_HOSTS)
        && !config.hosts.values().any(|host| host.address == address)
    {
        return Err(control_api::FULL_STATION.into());
    }
    Ok(reservation)
}

/// Called on the UI thread inside either station's runtime. The network operation is
/// asynchronous, and the station writes its configuration on receipt of FinishPairHost.
pub(crate) fn pair_host(
    path: &Path,
    address: &str,
    pin: String,
    load: fn(&Path) -> Result<ec_core::identity::Identity, Box<dyn std::error::Error>>,
    tx: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    wake: Wake,
    reply: ControlReply,
) {
    let addr = match control_api::parse_host_address(address) {
        Ok(addr) => addr,
        Err(e) => {
            let _ = reply.send(control_api::Response::error(e));
            return;
        }
    };
    if !control_api::valid_pin(&pin) {
        let _ = reply.send(control_api::Response::error("PIN must contain six ASCII digits"));
        return;
    }
    let path = path.to_owned();
    tokio::spawn(async move {
        let reservation = match reserve_host(&path, addr) {
            Ok(guard) => guard,
            Err(e) => {
                let _ = reply.send(control_api::Response::error(e));
                return;
            }
        };
        let dir = path.parent().expect("station config has a parent");
        let identity = match load(&dir.join("identity")) {
            Ok(id) => id,
            Err(e) => {
                let _ = reply.send(control_api::Response::error(e.to_string()));
                return;
            }
        };
        match control_api::pair_and_save_trust(dir, &identity, addr, &pin).await {
            Ok((fingerprint, name)) => {
                let req = ControlRequest::FinishPairHost {
                    reservation,
                    address: addr,
                    fingerprint,
                    name,
                    own_fingerprint: identity.fingerprint,
                };
                if tx.send((req, reply)).is_ok() {
                    wake();
                }
            }
            Err(e) => {
                let _ = reply.send(control_api::Response::error(e));
            }
        }
    });
}

/// Pair the same identity used by `station extend`. Resolve the address only
/// from the active config. Load the identity on the station thread so a second
/// request cannot race its first creation. Only the network exchange is async.
pub(crate) fn pair_extender(
    config: &crate::config::Config,
    host: Fingerprint,
    pin: String,
    load: impl FnOnce() -> Result<ec_core::identity::Identity, Box<dyn std::error::Error>>,
    tx: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    wake: Wake,
    reply: ControlReply,
) {
    let Some(slot) = control_api::host_slot_by_fingerprint(config, host) else {
        let _ = reply.send(control_api::Response::error("That computer is not paired here."));
        return;
    };
    let addr = config.hosts[&slot].address;
    let identity = match load() {
        Ok(id) => id,
        Err(e) => {
            let _ = reply.send(control_api::Response::error(e.to_string()));
            return;
        }
    };
    tokio::spawn(async move {
        match ec_core::pairing::pair_extender(&identity, addr, host, &pin).await {
            Ok(()) => {
                if tx.send((ControlRequest::FinishPairExtender { host }, reply)).is_ok() {
                    wake();
                }
            }
            Err(error) => {
                let _ = reply.send(control_api::Response::error(error.to_string()));
            }
        }
    });
}

/// `$XDG_RUNTIME_DIR/ecran-comun/control.sock` (macOS fallback: `$TMPDIR/ecran-comun/control.sock`).
pub fn control_socket_path() -> Result<PathBuf, String> {
    Ok(runtime_dir()?.join("control.sock"))
}

/// Removes the JSON control socket file when the station leaves.
pub fn remove_control_socket() {
    if let Ok(path) = control_socket_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Sends one raw JSON line to the station's control socket and returns the trimmed JSON response.
pub fn send_json(line: &str) -> Result<String, String> {
    send_json_at(&control_socket_path()?, line)
}

struct ReplyTiming {
    station: Duration,
    socket: Duration,
    expired: &'static str,
}

const STANDARD_REPLY: ReplyTiming = ReplyTiming {
    station: Duration::from_secs(5),
    socket: Duration::from_secs(25),
    expired: "the station did not answer in time",
};

fn reply_timing(request: &control_api::Request) -> ReplyTiming {
    match request {
        control_api::Request::PairHost { .. } | control_api::Request::PairExtender { .. } => {
            // Leave time for the UI thread to save the pairing, then for the
            // socket to deliver the station's answer (including a timeout).
            let station = ec_core::pairing::PAIRING_NETWORK_BUDGET + STANDARD_REPLY.station;
            ReplyTiming {
                station,
                socket: station + Duration::from_secs(5),
                // The worker can still finish after this response is sent.
                expired: "Pairing is taking longer than expected. Check paired devices before trying again.",
            }
        }
        _ => STANDARD_REPLY,
    }
}

fn socket_read_timeout(line: &str) -> Duration {
    // Keep forwarding invalid requests to the station for its usual error response.
    control_api::parse_request(line).map_or(STANDARD_REPLY.socket, |request| reply_timing(&request).socket)
}

/// Sends one raw JSON line to the Unix socket at `path` and returns the trimmed response line.
pub fn send_json_at(path: &Path, line: &str) -> Result<String, String> {
    crate::unix_socket::send_line(path, line, "no station is running", socket_read_timeout(line))
}

async fn read_line_bounded_async<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let mut limited = tokio::io::BufReader::new(reader.take((MAX_LINE_BYTES + 1) as u64));
    let n = limited.read_until(b'\n', &mut buf).await.map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(format!("line exceeds {MAX_LINE_BYTES} bytes"));
    }
    String::from_utf8(buf).map(Some).map_err(|_| "line is not valid UTF-8".to_owned())
}

/// Listens for JSON-line control requests on the station's `control.sock`
/// (directory mode `0700`, socket mode `0600`, refused if owned by another user).
/// Call inside the tokio runtime.
pub fn listen_json(
    requests: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    wake: Wake,
) -> Result<(), String> {
    listen_json_at(&control_socket_path()?, requests, wake)
}

/// Listens for JSON-line control requests at `path`. Call inside the tokio runtime.
pub fn listen_json_at(
    path: &Path,
    requests: std_mpsc::Sender<(ControlRequest, ControlReply)>,
    wake: Wake,
) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| format!("{}: socket has no parent", path.display()))?;
    ensure_private_dir(dir)?;
    check_owned_entry(path)?;
    if UnixStream::connect(path).is_ok() {
        return Err("another station is already running".into());
    }
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (requests, wake) = (requests.clone(), wake.clone());
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let line = match tokio::time::timeout(Duration::from_secs(5), read_line_bounded_async(read))
                    .await
                {
                    Ok(Ok(Some(line))) => line,
                    Ok(Ok(None)) => return,
                    Ok(Err(e)) => {
                        let _ = write.write_all(control_api::encode_error_line(&e).as_bytes()).await;
                        return;
                    }
                    Err(_) => {
                        let _ = write
                            .write_all(control_api::encode_error_line("timed out reading request").as_bytes())
                            .await;
                        return;
                    }
                };
                let answer = match control_api::parse_request(&line) {
                    Ok(request) => {
                        let timing = reply_timing(&request);
                        let (reply, rx) = tokio::sync::oneshot::channel();
                        if requests.send((ControlRequest::Api(request), reply)).is_err() {
                            control_api::encode_error_line("the station is closing")
                        } else {
                            wake();
                            match tokio::time::timeout(timing.station, rx).await {
                                Ok(Ok(response)) => control_api::encode_response(&response)
                                    .unwrap_or_else(|e| control_api::encode_error_line(&e)),
                                Ok(Err(_)) => control_api::encode_error_line("the station is closing"),
                                Err(_) => control_api::encode_error_line(timing.expired),
                            }
                        }
                    }
                    Err(e) => control_api::encode_error_line(&e),
                };
                let _ = write.write_all(answer.as_bytes()).await;
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_pairing_requests_allow_for_network_waits_then_saving_then_socket_delivery() {
        for request in [
            control_api::Request::PairHost { address: "100.64.1.2:47900".into(), pin: "123456".into() },
            control_api::Request::PairExtender { host: [1; 32], pin: "123456".into() },
        ] {
            let line = control_api::encode_request(&request).unwrap();
            let timing = reply_timing(&request);
            assert!(timing.station > ec_core::pairing::PAIRING_NETWORK_BUDGET);
            assert!(socket_read_timeout(&line) > timing.station);
            assert!(timing.expired.contains("Check paired devices"));
        }
        assert_eq!(reply_timing(&control_api::Request::State).station, Duration::from_secs(5));
        assert_eq!(socket_read_timeout(r#"{"cmd":"state"}"#), Duration::from_secs(25));
    }

    #[test]
    fn parses_requests() {
        assert_eq!(Request::parse("start\n"), Some(Request::Start));
        assert!(matches!(Request::parse("switch 4"), Some(Request::Switch(4, _))));
        assert!(matches!(Request::parse("switch 9"), Some(Request::Switch(9, _))));
        assert_eq!(Request::parse("extend 9"), Some(Request::Extend(9)));
        for bad in ["switch 0", "switch 10", "extend 0", "extend 10", "switch", "switch 2 3", "go", ""] {
            assert_eq!(Request::parse(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_full_station_declines_new_pairs_before_loading_an_identity_or_consuming_a_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("station.json");
        let hosts: Vec<_> = (1..=8u8)
            .map(|slot| {
                serde_json::json!({
                    "name":"one","slot":slot,"address": format!("127.0.0.1:4700{slot}"),
                    "fingerprint": format!("{slot:02x}").repeat(32)
                })
            })
            .collect();
        let file = serde_json::json!({"local_slot":9,"hosts":hosts}).to_string();
        std::fs::write(&path, &file).unwrap();
        let (tx, rx) = std_mpsc::channel();
        let (reply, result) = tokio::sync::oneshot::channel();
        pair_host(
            &path,
            "127.0.0.1:47009",
            "123456".into(),
            |_| panic!("unexpected identity load"),
            tx,
            std::sync::Arc::new(|| {}),
            reply,
        );
        assert_eq!(result.await.unwrap(), control_api::Response::error(control_api::FULL_STATION));
        assert!(rx.try_recv().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let known = "127.0.0.1:47001".parse().unwrap();
        let reservation = reserve_host(&path, known).unwrap();
        assert!(reserve_host(&path, known).is_err());
        drop(reservation);
        assert!(reserve_host(&path, known).is_ok());
    }

    #[tokio::test]
    async fn json_control_socket_sets_permissions_and_round_trips_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ecran-comun");
        let sock = dir.join("control.sock");
        let (tx, rx) = std_mpsc::channel();
        let wake: Wake = std::sync::Arc::new(|| {});
        listen_json_at(&sock, tx, wake).unwrap();

        let dir_mode = std::fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        let sock_mode = std::fs::symlink_metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(sock_mode, 0o600);

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (req, reply) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                match req {
                    ControlRequest::Api(control_api::Request::Start) => {
                        let _ = reply.send(control_api::Response::Ok);
                    }
                    ControlRequest::Api(control_api::Request::Stop) => {
                        let _ = reply.send(control_api::Response::error("already stopped"));
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
        });

        let sock_clone = sock.clone();
        let ok_raw = tokio::task::spawn_blocking(move || send_json_at(&sock_clone, r#"{"cmd":"start"}"#))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(control_api::parse_response(&ok_raw).unwrap(), control_api::Response::Ok);

        let sock_clone = sock.clone();
        let err_raw = tokio::task::spawn_blocking(move || send_json_at(&sock_clone, r#"{"cmd":"stop"}"#))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            control_api::parse_response(&err_raw).unwrap(),
            control_api::Response::error("already stopped")
        );

        let sock_clone = sock.clone();
        let bad_raw =
            tokio::task::spawn_blocking(move || send_json_at(&sock_clone, r#"{"cmd":"state","extra":1}"#))
                .await
                .unwrap()
                .unwrap();
        assert!(matches!(
            control_api::parse_response(&bad_raw).unwrap(),
            control_api::Response::Error { .. }
        ));

        let sock_clone = sock.clone();
        let big_resp = tokio::task::spawn_blocking(move || {
            let mut stream = UnixStream::connect(&sock_clone).unwrap();
            let big = "a".repeat(MAX_LINE_BYTES + 10) + "\n";
            let _ = stream.write_all(big.as_bytes());
            let mut reader = BufReader::new(stream);
            control_api::read_line_bounded(&mut reader).unwrap().unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            control_api::parse_response(&big_resp).unwrap(),
            control_api::Response::Error { .. }
        ));

        server.join().unwrap();
    }

    #[tokio::test]
    async fn json_control_socket_refuses_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (tx, _rx) = std_mpsc::channel();
        let wake: Wake = std::sync::Arc::new(|| {});
        assert!(listen_json_at(&link.join("control.sock"), tx, wake).is_err());
    }

    #[tokio::test]
    async fn json_control_socket_refuses_a_symlinked_socket_entry() {
        use std::os::unix::fs::FileTypeExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ecran-comun");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = tmp.path().join("elsewhere.sock");
        let live = std::os::unix::net::UnixListener::bind(&target).unwrap();
        live.set_nonblocking(true).unwrap();
        let sock = dir.join("control.sock");
        std::os::unix::fs::symlink(&target, &sock).unwrap();
        assert!(UnixStream::connect(&sock).is_ok(), "the symlink must lead to a live socket");
        drop(live.accept().unwrap());

        let sent = send_json_at(&sock, r#"{"cmd":"state"}"#);
        assert!(sent.as_ref().is_err_and(|e| e.contains("refusing")), "{sent:?}");
        let (tx, _rx) = std_mpsc::channel();
        let wake: Wake = std::sync::Arc::new(|| {});
        let listened = listen_json_at(&sock, tx, wake);
        assert!(listened.as_ref().is_err_and(|e| e.contains("refusing")), "{listened:?}");

        assert_eq!(live.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert!(std::fs::symlink_metadata(&sock).unwrap().file_type().is_symlink());
        assert!(std::fs::symlink_metadata(&target).unwrap().file_type().is_socket());
    }
}
