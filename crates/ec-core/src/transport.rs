//! QUIC endpoint setup (quinn).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};

use crate::identity::Identity;
use crate::tls::{self, Policy};
use crate::{Error, Result};

/// Server name sent in the handshake. Ignored by our verifiers (we pin certificates).
pub const SERVER_NAME: &str = "ecran-comun";

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Stream priorities (higher is sent first when the connection is congested).
pub mod priority {
    pub const INPUT: i32 = 100;
    pub const CONTROL: i32 = 50;
    pub const TRANSFER: i32 = -100;
}

/// Transport settings shared by both sides.
///
/// MTU discovery is off and the initial MTU is 1200, so loopback (MTU 64K)
/// behaves like Tailscale (MTU 1280) and nothing larger than our datagram
/// budget can be sent by accident.
pub fn transport_config() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.initial_mtu(1200);
    t.mtu_discovery_config(None);
    // Random loss (Wi-Fi, a phone hotspot) is not congestion: see `congestion`.
    t.congestion_controller_factory(Arc::new(crate::congestion::LossTolerantConfig::default()));
    t.keep_alive_interval(Some(Duration::from_millis(500)));
    t.max_idle_timeout(Some(Duration::from_secs(5).try_into().expect("idle timeout")));
    // Receive side: room for bursts (a 1440p keyframe is a few hundred datagrams).
    t.datagram_receive_buffer_size(Some(4 << 20));
    // Send side: small on purpose. When the path is congested, quinn drops the
    // oldest queued datagrams; a big queue would only add latency (stale video).
    // A host's video sender raises it (`host_transport_config`).
    t.datagram_send_buffer_size(1 << 20);
    t.stream_receive_window((8u32 << 20).into());
    t.receive_window((32u32 << 20).into());
    t.send_window(32 << 20);
    t
}

/// Datagram send queue of a host. It must hold the largest keyframe whole: a frame is queued
/// only when all of it fits, so a keyframe bigger than the queue could never be sent (a
/// 1440p keyframe at a high rate passes 1 MB). 4 MiB holds a 3.4 MB keyframe with 20% parity
/// and matches the receive buffer above. Inter frames get a smaller budget of their own in
/// the video sender, so the bigger queue does not add latency to them.
pub const HOST_DATAGRAM_SEND_BUFFER: usize = 4 << 20;

/// `transport_config` with a host's datagram send queue. Local to the sender: nothing on the
/// wire changes.
pub fn host_transport_config() -> quinn::TransportConfig {
    let mut t = transport_config();
    t.datagram_send_buffer_size(HOST_DATAGRAM_SEND_BUFFER);
    t
}

/// Whether `ip` is a Tailscale address: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
pub fn tailnet(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Whether `ip` is on a private network: IPv4 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
/// (RFC 1918), IPv6 unique local fc00::/7 and link-local fe80::/10.
pub fn private_lan(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
    }
}

/// The addresses a host listens for and a client connects to: Tailscale, a private LAN
/// and loopback (tests, local tools). Anything else, the public internet above all, is
/// refused at the transport, pairing windows included. An IPv4-mapped IPv6 address
/// counts as its IPv4 address.
pub fn allowed_peer(ip: IpAddr) -> bool {
    ip.to_canonical().is_loopback() || tailnet(ip) || private_lan(ip)
}

fn check_addr(addr: SocketAddr) -> Result<()> {
    if allowed_peer(addr.ip()) {
        Ok(())
    } else {
        Err(Error::Protocol(format!("{} is not a private (LAN), Tailscale or loopback address", addr.ip())))
    }
}

/// A host may also listen on every interface (`0.0.0.0` or `::`): each connection is
/// still checked by its source address.
fn check_bind(addr: SocketAddr) -> Result<()> {
    if addr.ip().is_unspecified() { Ok(()) } else { check_addr(addr) }
}

/// UDP socket buffer size asked for on every endpoint. A 1440p keyframe is a burst of a few
/// hundred datagrams; with Windows' small default receive buffer such a burst overflows the
/// socket and is lost before quinn reads it. The OS may grant less (Linux caps at
/// `net.core.rmem_max`); that is logged, not fatal.
pub const UDP_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// Bind a UDP socket with the same burst capacity on the media path and the
/// diagnostic loss relay. Callers remain responsible for their address policy.
pub fn udp_socket(addr: SocketAddr) -> Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        // Same as quinn's default binding: accept only IPv6 on an IPv6 socket.
        socket.set_only_v6(true)?;
    }
    for (what, r) in [
        ("receive", socket.set_recv_buffer_size(UDP_BUFFER_BYTES)),
        ("send", socket.set_send_buffer_size(UDP_BUFFER_BYTES)),
    ] {
        if let Err(e) = r {
            tracing::warn!("could not set the UDP {what} buffer to {UDP_BUFFER_BYTES} bytes: {e}");
        }
    }
    tracing::debug!(
        "UDP buffers: receive {:?}, send {:?}",
        socket.recv_buffer_size().ok(),
        socket.send_buffer_size().ok()
    );
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

fn endpoint(addr: SocketAddr, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
    let runtime = quinn::default_runtime()
        .ok_or_else(|| Error::Protocol("no async runtime for the QUIC endpoint".into()))?;
    Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, udp_socket(addr)?, runtime)?)
}

pub fn server_endpoint(addr: SocketAddr, id: &Identity, policy: Policy) -> Result<quinn::Endpoint> {
    check_bind(addr)?;
    let crypto = QuicServerConfig::try_from(tls::server_crypto(id, policy)?)
        .map_err(|e| Error::Protocol(format!("quic server config: {e}")))?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(Arc::new(host_transport_config()));
    // Refusing migration keeps every connection on its checked source address.
    cfg.migration(false);
    endpoint(addr, Some(cfg))
}

pub fn client_config(id: &Identity, policy: Policy) -> Result<quinn::ClientConfig> {
    let crypto = QuicClientConfig::try_from(tls::client_crypto(id, policy)?)
        .map_err(|e| Error::Protocol(format!("quic client config: {e}")))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport_config()));
    Ok(cfg)
}

/// A client endpoint bound to an ephemeral port on the same address family as `peer`.
pub fn client_endpoint(peer: SocketAddr) -> Result<quinn::Endpoint> {
    let bind: SocketAddr =
        if peer.is_ipv6() { "[::]:0".parse() } else { "0.0.0.0:0".parse() }.expect("valid bind address");
    let bind = if peer.ip().is_loopback() { SocketAddr::new(peer.ip(), 0) } else { bind };
    endpoint(bind, None)
}

pub async fn connect(
    endpoint: &quinn::Endpoint,
    id: &Identity,
    policy: Policy,
    addr: SocketAddr,
) -> Result<quinn::Connection> {
    check_addr(addr)?;
    let cfg = client_config(id, policy)?;
    let connecting = endpoint.connect_with(cfg, addr, SERVER_NAME)?;
    tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| Error::ConnectTimeout(addr))?
        .map_err(|e| handshake_error(addr, e))
}

// Quinn's idle timer can expire before our deadline. Only translate that error
// here: a timeout on an established connection has different retry semantics.
fn handshake_error(addr: SocketAddr, error: quinn::ConnectionError) -> Error {
    match error {
        quinn::ConnectionError::TimedOut => Error::ConnectTimeout(addr),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Error, Identity, allowed_peer, check_bind, handshake_error, private_lan, tailnet};
    use crate::{pairing::pair_with_host, trust::TrustStore};

    #[tokio::test]
    async fn pairing_with_a_silent_udp_peer_reports_the_destination_before_sending_a_pin() {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let identity = Identity::generate("station").unwrap();
        let err = pair_with_host(&identity, &TrustStore::new(), addr, "123456").await.unwrap_err();
        assert!(err.is_connect_timeout(), "{err}");
        let message = err.to_string();
        assert!(message.starts_with(&format!("Couldn’t reach {addr} over UDP.")), "{message}");
        for hint in ["sharing", "LAN", "Tailscale", "macOS", "incoming connections"] {
            assert!(message.contains(hint), "{message}");
        }
        assert!(!message.contains("PIN"));
    }

    #[test]
    fn only_a_timeout_during_the_handshake_is_a_connect_timeout() {
        let addr = "[::1]:47900".parse().unwrap();
        let timeout = handshake_error(addr, quinn::ConnectionError::TimedOut);
        assert!(matches!(timeout, Error::ConnectTimeout(peer) if peer == addr));
        assert!(matches!(
            handshake_error(addr, quinn::ConnectionError::LocallyClosed),
            Error::Connection(quinn::ConnectionError::LocallyClosed)
        ));
        assert!(!Error::from(quinn::ConnectionError::TimedOut).is_connect_timeout());
        assert!(!Error::Timeout("pairing step").is_connect_timeout());
        assert!(!Error::Pairing("wrong PIN".into()).is_connect_timeout());
    }

    #[test]
    fn tailnet_lan_and_loopback_are_allowed() {
        for ok in [
            "127.0.0.1",
            "100.64.0.1",
            "100.101.102.103",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.1.20",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "febf::1",
            "::ffff:192.168.1.20",
            "::ffff:100.64.0.1",
        ] {
            assert!(allowed_peer(ok.parse().unwrap()), "{ok}");
        }
    }

    #[test]
    fn the_public_internet_is_refused() {
        for bad in [
            "0.0.0.0",
            "8.8.8.8",
            "1.1.1.1",
            "100.63.0.1",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "11.0.0.1",
            "169.254.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "2001:4860:4860::8888",
            "2a00:1450::1",
            "fec0::1",
            "ff02::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!allowed_peer(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn the_ranges_are_told_apart() {
        assert!(
            tailnet("100.101.102.103".parse().unwrap()) && !private_lan("100.101.102.103".parse().unwrap())
        );
        assert!(private_lan("192.168.1.20".parse().unwrap()) && !tailnet("192.168.1.20".parse().unwrap()));
        // Outside Tailscale's /48 but still a unique local address.
        assert!(
            !tailnet("fd7a:115c:a1e1::1".parse().unwrap())
                && private_lan("fd7a:115c:a1e1::1".parse().unwrap())
        );
    }

    #[test]
    fn a_host_may_listen_on_every_interface_but_not_on_a_public_address() {
        assert!(check_bind("0.0.0.0:47900".parse().unwrap()).is_ok());
        assert!(check_bind("[::]:47900".parse().unwrap()).is_ok());
        assert!(check_bind("192.168.1.20:47900".parse().unwrap()).is_ok());
        assert!(check_bind("8.8.8.8:47900".parse().unwrap()).is_err());
    }
}
