//! The host side of `host-control.sock` (`ec_client::host_control`): the socket, and the
//! answers the host loop gives the menu app's Host panel.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use ec_client::host_control::{HostStatus, PairedDevice, Pairing};
use ec_core::host::Host;
use ec_core::pairing::{MAX_PAIR_ADDRS, pair_uri};
use ec_core::proto::fingerprint_hex;
use ec_core::transport::{private_lan, tailnet};

/// The longest device name the panel shows.
const MAX_NAME_CHARS: usize = 64;

/// Interfaces that are never a way in from another device (containers, VMs).
const VIRTUAL_PREFIXES: [&str; 9] =
    ["docker", "br-", "veth", "virbr", "vboxnet", "vmnet", "lxc", "cni", "podman"];

/// Where devices reach a host listening on `bound` (its real address, port included): for an
/// unspecified address, this machine's private LAN addresses of the same family first, then
/// its Tailscale ones (virtual interfaces and IPv6 link-local, which needs a scope, left
/// out); otherwise `bound` itself. At most `MAX_PAIR_ADDRS`, each once.
pub fn reach_addresses(bound: SocketAddr, interfaces: &[(String, IpAddr)]) -> Vec<SocketAddr> {
    if !bound.ip().is_unspecified() {
        return vec![bound];
    }
    let mut lan: Vec<IpAddr> = Vec::new();
    let mut tail: Vec<IpAddr> = Vec::new();
    for (name, ip) in interfaces {
        let same_family = ip.is_ipv4() == bound.is_ipv4();
        let link_local = matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80);
        if !same_family || link_local || VIRTUAL_PREFIXES.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let list = if tailnet(*ip) {
            &mut tail
        } else if private_lan(*ip) {
            &mut lan
        } else {
            continue;
        };
        if !list.contains(ip) {
            list.push(*ip);
        }
    }
    // Keep a tailnet route in the panel and QR code even with many LAN aliases.
    if !tail.is_empty() {
        lan.truncate(MAX_PAIR_ADDRS - 1);
    }
    lan.into_iter().chain(tail).take(MAX_PAIR_ADDRS).map(|ip| SocketAddr::new(ip, bound.port())).collect()
}

/// A scanner tries these in sequence. Try both networks before making someone
/// wait for each inactive LAN alias. Keep the panel's addresses grouped by network.
fn pairing_code(addrs: &[SocketAddr], pin: &str) -> String {
    let mut routes = addrs.to_vec();
    if let Some(i) = routes.iter().position(|a| tailnet(a.ip())).filter(|&i| i > 1) {
        routes[1..=i].rotate_right(1);
    }
    pair_uri(&routes, pin)
}

/// This machine's interfaces now.
pub fn interfaces() -> Vec<(String, IpAddr)> {
    if_addrs::get_if_addrs().unwrap_or_default().into_iter().map(|i| (i.name.clone(), i.ip())).collect()
}

/// The pairing window the host has open, as far as the panel knows.
pub struct OpenWindow {
    pub pin: String,
    pub until: Instant,
}

impl OpenWindow {
    pub fn new(pin: String, ttl: Duration) -> Self {
        Self { pin, until: Instant::now() + ttl }
    }
}

/// The status the Host panel shows.
pub fn status(
    host: &Host,
    bind: SocketAddr,
    output: Option<&str>,
    window: Option<&OpenWindow>,
    trust: &ec_core::trust::TrustStore,
) -> HostStatus {
    let addrs = reach_addresses(bind, &interfaces());
    let pairing = window.filter(|_| host.pairing_open()).and_then(|w| {
        let left = w.until.checked_duration_since(Instant::now())?;
        // No address to put in a code (none found): no code, the PIN and a typed address only.
        let uri = if addrs.is_empty() { String::new() } else { pairing_code(&addrs, &w.pin) };
        Some(Pairing { pin: w.pin.clone(), uri, seconds_left: left.as_secs() })
    });
    let connected = host.connected_clients();
    let own = host.fingerprint();
    let devices = trust
        .entries()
        .into_iter()
        // The station and host share trust. Every trusted peer except this
        // machine can reconnect, even when it is also a saved station target.
        .filter(|(fp, _)| *fp != own)
        .map(|(fp, name)| PairedDevice {
            fingerprint: fingerprint_hex(&fp),
            // A device picks its own name: shown at most `MAX_NAME_CHARS` long.
            name: name.chars().take(MAX_NAME_CHARS).collect(),
            connected: connected.contains(&fp),
        })
        .collect();
    HostStatus {
        name: ec_platform::device_info::machine_name().unwrap_or_default(),
        fingerprint: fingerprint_hex(&own),
        pid: Some(std::process::id()),
        output: output.map(str::to_owned),
        addrs: addrs.iter().map(ToString::to_string).collect(),
        pairing,
        devices,
        permissions: permissions(),
    }
}

#[cfg(target_os = "macos")]
fn permissions() -> Option<ec_client::host_control::Permissions> {
    use ec_client::host_control::{Permission, Permissions};
    use ec_platform::macos::permissions;
    let state = |granted: bool| if granted { Permission::Granted } else { Permission::Missing };
    Some(Permissions {
        screen_recording: state(permissions::screen_capture_granted()),
        accessibility: state(permissions::accessibility_granted()),
        system_audio: match permissions::system_audio_granted() {
            Some(granted) => state(granted),
            None => Permission::Unknown,
        },
    })
}

#[cfg(not(target_os = "macos"))]
fn permissions() -> Option<ec_client::host_control::Permissions> {
    None
}

/// A request from the panel and where its answer goes.
pub type Ask = (ec_client::host_control::HostRequest, Reply);
type Reply = tokio::sync::oneshot::Sender<Result<Option<HostStatus>, String>>;

/// Serves `host-control.sock` at `path` until the returned guard is dropped, sending each
/// request to `asks`. Refuses to start when another host answers there.
#[cfg(unix)]
pub fn listen(path: &std::path::Path, asks: tokio::sync::mpsc::Sender<Ask>) -> Result<SocketGuard, String> {
    use std::os::unix::fs::PermissionsExt;

    use ec_client::host_control::{encode_reply, parse_request};
    use ec_client::unix_socket::{check_owned_entry, ensure_private_dir};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    let dir = path.parent().ok_or_else(|| format!("{}: socket has no parent", path.display()))?;
    ensure_private_dir(dir)?;
    check_owned_entry(path)?;
    // Only a leftover socket is cleaned up; any other file there is left alone.
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type())
    {
        return Err(format!("{}: not a socket, left alone", path.display()));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => return Err("another host already answers on host-control.sock".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let listener = tokio::net::UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let stop_written = std::sync::Arc::new(tokio::sync::Notify::new());
    let completed = stop_written.clone();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let asks = asks.clone();
            let completed = completed.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let limit = (ec_client::control_api::MAX_LINE_BYTES + 1) as u64;
                let mut reader = tokio::io::BufReader::new(read.take(limit));
                let mut line = String::new();
                let read = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await;
                let answer = match read {
                    Ok(Ok(n)) if n > 0 && line.ends_with('\n') => match parse_request(&line) {
                        Ok(request) => {
                            let (reply, rx) = tokio::sync::oneshot::channel();
                            if asks.send((request, reply)).await.is_err() {
                                Err("the host is stopping".to_owned())
                            } else {
                                match tokio::time::timeout(Duration::from_secs(5), rx).await {
                                    Ok(Ok(result)) => result,
                                    _ => Err("the host did not answer in time".to_owned()),
                                }
                            }
                        }
                        Err(e) => Err(e),
                    },
                    Ok(Ok(_)) => Err("one request line, at most 64 KiB, ending in a newline".to_owned()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("timed out reading the request".to_owned()),
                };
                // Stop is the only successful command without a status. Its
                // response must reach the socket before the runtime exits.
                let stopping = matches!(answer, Ok(None));
                let _ = write.write_all(encode_reply(answer).as_bytes()).await;
                if stopping {
                    completed.notify_one();
                }
            });
        }
    });
    Ok(SocketGuard { path: path.to_owned(), task, stop_written })
}

/// Removes the socket and stops serving it when dropped.
#[cfg(unix)]
pub struct SocketGuard {
    path: std::path::PathBuf,
    task: tokio::task::JoinHandle<()>,
    stop_written: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
impl SocketGuard {
    /// Stop accepting requests before the app refreshes its status. The
    /// accepted connection writes independently. A failed client cannot
    /// hold up shutdown indefinitely.
    pub async fn finish_stop(self, reply: Reply) {
        let written = self.stop_written.clone();
        drop(self);
        if reply.send(Ok(None)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(1), written.notified()).await;
        }
    }
}

#[cfg(unix)]
impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn ifs(list: &[(&str, &str)]) -> Vec<(String, IpAddr)> {
        list.iter().map(|(n, ip)| (n.to_string(), ip.parse().unwrap())).collect()
    }

    #[test]
    fn lan_first_then_tailscale_without_loopback_virtual_or_public() {
        let found = reach_addresses(
            "0.0.0.0:47900".parse().unwrap(),
            &ifs(&[
                ("lo", "127.0.0.1"),
                ("tailscale0", "100.101.102.103"),
                ("docker0", "172.17.0.1"),
                ("enp5s0", "192.168.1.20"),
                ("wlan0", "10.0.0.7"),
                ("enp5s0", "192.168.1.20"),
                ("eth1", "8.8.4.4"),
                ("enp5s0", "fe80::1"),
            ]),
        );
        let want: Vec<SocketAddr> = ["192.168.1.20:47900", "10.0.0.7:47900", "100.101.102.103:47900"]
            .map(|a| a.parse().unwrap())
            .into();
        assert_eq!(found, want);
    }

    #[test]
    fn a_host_bound_to_one_address_is_reached_there() {
        let bind: SocketAddr = "100.101.102.103:47950".parse().unwrap();
        assert_eq!(reach_addresses(bind, &ifs(&[("enp5s0", "192.168.1.20")])), vec![bind]);
    }

    #[test]
    fn a_host_on_every_ipv6_interface_gives_ipv6_addresses_without_link_local() {
        let found = reach_addresses(
            "[::]:47900".parse().unwrap(),
            &ifs(&[
                ("enp5s0", "192.168.1.20"),
                ("enp5s0", "fe80::1"),
                ("enp5s0", "fd12::20"),
                ("tailscale0", "fd7a:115c:a1e0::5"),
                ("enp5s0", "2a00:1450::1"),
            ]),
        );
        let want: Vec<SocketAddr> =
            ["[fd12::20]:47900", "[fd7a:115c:a1e0::5]:47900"].map(|a| a.parse().unwrap()).into();
        assert_eq!(found, want);
    }

    #[test]
    fn at_most_eight_addresses() {
        let many: Vec<(String, IpAddr)> =
            (1..=12).map(|i| (format!("eth{i}"), IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)))).collect();
        assert_eq!(reach_addresses("0.0.0.0:47900".parse().unwrap(), &many).len(), MAX_PAIR_ADDRS);
    }

    #[test]
    fn a_full_lan_list_keeps_a_tailnet_route_in_the_panel_and_pairing_code() {
        let mut interfaces: Vec<_> =
            (1..=12).map(|i| ("en0".into(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)))).collect();
        interfaces.extend(ifs(&[("utun3", "100.101.102.103"), ("utun4", "100.101.102.103")]));
        let addrs = reach_addresses("0.0.0.0:47950".parse().unwrap(), &interfaces);
        assert_eq!(addrs.len(), MAX_PAIR_ADDRS);
        for (addr, (_, ip)) in addrs[..MAX_PAIR_ADDRS - 1].iter().zip(&interfaces) {
            assert_eq!(*addr, SocketAddr::new(*ip, 47950));
        }
        assert_eq!(addrs[MAX_PAIR_ADDRS - 1], "100.101.102.103:47950".parse().unwrap());
        let uri = pairing_code(&addrs, "000000");
        let routes = ec_core::pairing::parse_pair_uri(&uri).unwrap().0;
        assert_eq!(routes[0], addrs[0]);
        assert_eq!(routes[1], addrs[MAX_PAIR_ADDRS - 1]);
        assert_eq!(routes[2..], addrs[1..MAX_PAIR_ADDRS - 1]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_is_private_answers_and_refuses_a_second_host() {
        use std::os::unix::fs::PermissionsExt;

        use ec_client::host_control::{HostRequest, send_at};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ecran-comun").join("host-control.sock");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Ask>(4);
        let guard = listen(&path, tx.clone()).unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&path), 0o600);
        let server = tokio::spawn(async move {
            while let Some((request, reply)) = rx.recv().await {
                let answer = match request {
                    HostRequest::Status => Ok(Some(HostStatus { name: "h".into(), ..HostStatus::default() })),
                    HostRequest::Revoke { .. } => Err("not paired".into()),
                    HostRequest::Stop => return guard.finish_stop(reply).await,
                    HostRequest::Pair { .. } => unreachable!(),
                };
                let _ = reply.send(answer);
            }
        });
        let p = path.clone();
        let status = tokio::task::spawn_blocking(move || send_at(&p, &HostRequest::Status)).await.unwrap();
        assert_eq!(status.unwrap().unwrap().name, "h");
        let p = path.clone();
        let refused = tokio::task::spawn_blocking(move || {
            send_at(&p, &HostRequest::Revoke { fingerprint: "aa".into() })
        })
        .await
        .unwrap();
        assert_eq!(refused, Err("not paired".into()));
        assert!(listen(&path, tx).is_err(), "a second host does not take the socket");
        let p = path.clone();
        let stopped = tokio::task::spawn_blocking(move || send_at(&p, &HostRequest::Stop));
        assert_eq!(stopped.await.unwrap(), Ok(None));
        assert!(!path.exists(), "the socket goes with the host");
        server.await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_socket_or_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _enter = rt.enter();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Ask>(1);
        assert!(listen(&link.join("host-control.sock"), tx.clone()).is_err(), "symlinked directory");
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "").unwrap();
        let sock_dir = dir.path().join("sock");
        std::fs::create_dir(&sock_dir).unwrap();
        std::os::unix::fs::symlink(&target, sock_dir.join("host-control.sock")).unwrap();
        assert!(listen(&sock_dir.join("host-control.sock"), tx).is_err(), "symlinked socket entry");
    }
}
