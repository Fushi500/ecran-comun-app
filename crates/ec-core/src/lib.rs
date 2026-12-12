//! Session logic shared by every role (host, station, extender): device
//! identity and pairing, QUIC transport, channels, and the host and client
//! sessions. Media capture and input injection plug in through platform backends.

pub use bytes::Bytes;
pub use ec_proto as proto;

pub mod build;
pub mod client;
pub mod clock;
mod congestion;
mod held_inputs;
pub mod host;
pub mod identity;
pub mod media;
pub mod pairing;
pub mod release;
pub mod tls;
pub mod transfer;
pub mod transport;
pub mod trust;
pub mod wire;

/// The roles one `ecran-comun` binary can play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Runs the apps: captures displays, encodes, injects input.
    Host,
    /// Where the user sits: shows one host fullscreen, sends keyboard, mouse, microphone.
    Station,
    /// Extra screen for a host (laptop now; phones and tablets later).
    Extender,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Host => "host",
            Role::Station => "station",
            Role::Extender => "extender",
        }
    }

    pub fn to_wire(self) -> proto::msg::Role {
        match self {
            Role::Host => proto::msg::Role::Host,
            Role::Station => proto::msg::Role::Station,
            Role::Extender => proto::msg::Role::Extender,
        }
    }
}

/// Errors shared by the session code.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
    #[error("certificate: {0}")]
    Cert(#[from] rcgen::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("connect: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error(
        "Couldn’t reach {0} over UDP. Check sharing and the LAN or Tailscale address. \
         On macOS, check that the firewall allows incoming connections for Ecran comun."
    )]
    ConnectTimeout(std::net::SocketAddr),
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error(transparent)]
    Wire(#[from] wire::WireError),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("pairing failed: {0}")]
    Pairing(String),
    #[error("timed out: {0}")]
    Timeout(&'static str),
}

impl Error {
    /// True only when the initial QUIC handshake timed out, before any pairing
    /// request was sent. A later timeout may mean the host already used the PIN.
    pub fn is_connect_timeout(&self) -> bool {
        matches!(self, Self::ConnectTimeout(_))
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::Role;

    #[test]
    fn role_names() {
        assert_eq!(Role::Host.as_str(), "host");
        assert_eq!(Role::Station.as_str(), "station");
        assert_eq!(Role::Extender.as_str(), "extender");
    }
}
