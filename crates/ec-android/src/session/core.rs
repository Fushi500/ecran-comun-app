//! The app's long-lived state: one runtime, our identity, the trust store and the host list.

use std::fmt;
use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ec_core::Role;
use ec_core::client::{Client, ClientConfig, ClientEvent};
use ec_core::identity::Identity;
use ec_core::pairing::pair_with_host;
use ec_core::proto::msg::DisplayInfo;
use ec_core::proto::{Fingerprint, fingerprint_hex};
use ec_core::trust::TrustStore;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Runtime};

/// A readable error message, ready to show in the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(error: E) -> Self {
        Error(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Keep a pre-PIN timeout distinct until JNI can tell the QR scanner that
/// another address is safe to try. All other failures end the attempt.
#[derive(Debug)]
pub(crate) enum PairError {
    ConnectTimeout(Error),
    Other(Error),
}

impl From<ec_core::Error> for PairError {
    fn from(error: ec_core::Error) -> Self {
        if error.is_connect_timeout() {
            Self::ConnectTimeout(error.into())
        } else {
            Self::Other(error.into())
        }
    }
}

impl PairError {
    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::ConnectTimeout(error) | Self::Other(error) => error,
        }
    }
}

pub(super) fn err<T>(message: impl Into<String>) -> Result<T> {
    Err(Error(message.into()))
}

/// One paired host, as kept in `hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEntry {
    pub name: String,
    pub addr: SocketAddr,
    /// Lowercase hex SHA-256 of the host certificate.
    pub fingerprint: String,
    pub last_display: Option<u8>,
}

pub struct Core {
    runtime: Option<Runtime>,
    pub(crate) identity: Arc<Identity>,
    trust: TrustStore,
    hosts: Mutex<Vec<HostEntry>>,
    dir: PathBuf,
}

impl Drop for Core {
    fn drop(&mut self) {
        // Dropping a runtime waits for its workers; never block (or panic) here.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Core {
    /// Open (or create) the app state in `state_dir`: `identity/`, `trust.json` (one
    /// `<hex fingerprint> <name>` line per paired host), `hosts.json`, `incoming/`.
    pub fn open(state_dir: &Path, device_name: &str) -> Result<Core> {
        fs::create_dir_all(state_dir.join("incoming"))?;
        let identity_dir = state_dir.join("identity");
        let identity = if identity_dir.try_exists()? {
            Identity::load(&identity_dir)?
        } else {
            let identity = Identity::generate(device_name)?;
            let staging = tempfile::tempdir_in(state_dir)?;
            identity.save(staging.path())?;
            fs::rename(staging.keep(), &identity_dir)?;
            identity
        };
        let trust = match TrustStore::load(&state_dir.join("trust.json")) {
            Ok(trust) => trust,
            Err(ec_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => TrustStore::new(),
            Err(e) => return Err(e.into()),
        };
        let hosts = match fs::read(state_dir.join("hosts.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let runtime =
            Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("ec-core").build()?;
        Ok(Core {
            runtime: Some(runtime),
            identity: Arc::new(identity),
            trust,
            hosts: Mutex::new(hosts),
            dir: state_dir.to_path_buf(),
        })
    }

    pub(crate) fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().expect("runtime lives until drop")
    }

    pub(crate) fn incoming_dir(&self) -> PathBuf {
        self.dir.join("incoming")
    }

    /// The directory the app state lives in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Our own fingerprint, lowercase hex.
    pub fn fingerprint(&self) -> String {
        fingerprint_hex(&self.identity.fingerprint)
    }

    fn lock_hosts(&self) -> MutexGuard<'_, Vec<HostEntry>> {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn hosts(&self) -> Vec<HostEntry> {
        self.lock_hosts().clone()
    }

    pub fn host(&self, fingerprint: &str) -> Result<HostEntry> {
        let fingerprint = fingerprint.to_ascii_lowercase();
        match self.lock_hosts().iter().find(|h| h.fingerprint == fingerprint) {
            Some(host) => Ok(host.clone()),
            None => err("unknown host; pair with it first"),
        }
    }

    pub(crate) fn host_fingerprint(&self, fingerprint: &str) -> Result<(HostEntry, Fingerprint)> {
        let host = self.host(fingerprint)?;
        let Some(fp) = parse_fingerprint(&host.fingerprint) else {
            return err("the stored host fingerprint is damaged; pair again");
        };
        if !self.trust.contains(&fp) {
            return err("this host is no longer trusted; pair with it again");
        }
        Ok((host, fp))
    }

    /// Pair with the host at `addr` using the PIN it shows. Pairing the same host again
    /// replaces its entry (new address and name) and keeps its last display.
    pub fn pair(&self, addr: SocketAddr, pin: &str) -> Result<HostEntry> {
        self.pair_route(addr, pin).map_err(PairError::into_error)
    }

    pub(crate) fn pair_route(
        &self,
        addr: SocketAddr,
        pin: &str,
    ) -> std::result::Result<HostEntry, PairError> {
        let (fp, name) = self.runtime().block_on(pair_with_host(&self.identity, &self.trust, addr, pin))?;
        let mut hosts = self.lock_hosts();
        let fingerprint = fingerprint_hex(&fp);
        let last_display = hosts.iter().find(|h| h.fingerprint == fingerprint).and_then(|h| h.last_display);
        let entry = HostEntry { name, addr, fingerprint, last_display };
        hosts.retain(|h| h.fingerprint != entry.fingerprint);
        hosts.push(entry.clone());
        self.save_trust().map_err(PairError::Other)?;
        self.save_hosts(&hosts).map_err(PairError::Other)?;
        Ok(entry)
    }

    /// Remove a host from the list and the trust store. An unknown host is not an error.
    pub fn forget(&self, fingerprint: &str) -> Result<()> {
        let fingerprint = fingerprint.to_ascii_lowercase();
        let mut hosts = self.lock_hosts();
        hosts.retain(|h| h.fingerprint != fingerprint);
        if let Some(fp) = parse_fingerprint(&fingerprint) {
            self.trust.remove(&fp);
        }
        self.save_trust()?;
        self.save_hosts(&hosts)
    }

    pub fn set_last_display(&self, fingerprint: &str, display_id: u8) -> Result<()> {
        let fingerprint = fingerprint.to_ascii_lowercase();
        let mut hosts = self.lock_hosts();
        if let Some(host) = hosts.iter_mut().find(|h| h.fingerprint == fingerprint) {
            host.last_display = Some(display_id);
            self.save_hosts(&hosts)?;
        }
        Ok(())
    }

    /// Connect briefly and list the host's displays. Uses our device identity like a
    /// session does, so a host takes the newer connection over: do not probe a host that
    /// has a running session; answer from that session's `capabilities` event instead.
    pub fn probe(&self, fingerprint: &str) -> Result<Vec<DisplayInfo>> {
        let (host, host_fp) = self.host_fingerprint(fingerprint)?;
        let config = ClientConfig {
            role: Role::Station,
            host_addr: host.addr,
            host_fingerprint: host_fp,
            subscribe: Vec::new(),
            activate: false,
            incoming_dir: self.incoming_dir(),
            reconnect: false,
            device: None,
        };
        self.runtime().block_on(async {
            let (client, mut events) = Client::start(self.identity.clone(), config);
            let wait = async {
                while let Some(event) = events.recv().await {
                    match event {
                        ClientEvent::Capabilities(c) => return Ok(c.displays),
                        ClientEvent::Disconnected { reason } => {
                            return err(format!("could not connect: {reason}"));
                        }
                        _ => {}
                    }
                }
                err("the connection ended before the host answered")
            };
            let result = match tokio::time::timeout(Duration::from_secs(5), wait).await {
                Ok(result) => result,
                Err(_) => err("the host did not answer within 5 seconds"),
            };
            // Bounded like Session::stop: a probe never waits long for a clean close.
            client.stop_within(Duration::from_secs(2)).await;
            result
        })
    }

    fn save_trust(&self) -> Result<()> {
        let staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        self.trust.save(staging.path())?;
        staging.as_file().sync_all()?;
        staging.persist(self.dir.join("trust.json")).map_err(|e| e.error)?;
        Ok(())
    }

    fn save_hosts(&self, hosts: &[HostEntry]) -> Result<()> {
        let mut staging = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer_pretty(staging.as_file_mut(), hosts)?;
        staging.write_all(b"\n")?;
        staging.as_file().sync_all()?;
        staging.persist(self.dir.join("hosts.json")).map_err(|e| e.error)?;
        Ok(())
    }
}

/// The port a host listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 47900;

/// `ip:port`, `[v6]:port`, or a bare IP (default port).
pub fn parse_host_address(value: &str) -> Result<SocketAddr> {
    let value = value.trim();
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Ok(addr);
    }
    match value.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(ip) => Ok(SocketAddr::new(ip, DEFAULT_PORT)),
        Err(_) => err(format!("invalid address {value:?}; use an IP with an optional port")),
    }
}

fn parse_fingerprint(hex: &str) -> Option<Fingerprint> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut fp = [0u8; 32];
    for (byte, pair) in fp.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(fp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_handshake_timeout_allows_pairing_at_another_address() {
        let addr = "127.0.0.1:47900".parse().unwrap();
        let timeout = ec_core::Error::ConnectTimeout(addr);
        let message = timeout.to_string();
        let failure = PairError::from(timeout);
        assert!(matches!(failure, PairError::ConnectTimeout(_)));
        assert_eq!(failure.into_error().0, message);

        for error in [
            ec_core::Error::Pairing("wrong PIN".into()),
            ec_core::Error::Timeout("pairing step"),
            ec_core::Error::Protocol("invalid reply".into()),
            ec_core::Error::Io(std::io::ErrorKind::TimedOut.into()),
        ] {
            let message = error.to_string();
            let failure = PairError::from(error);
            assert!(matches!(failure, PairError::Other(_)));
            assert_eq!(failure.into_error().0, message);
        }
    }

    #[test]
    fn addresses_default_to_the_host_port() {
        assert_eq!(parse_host_address("100.64.0.9").unwrap(), "100.64.0.9:47900".parse().unwrap());
        assert_eq!(parse_host_address(" 100.64.0.9:5000 ").unwrap(), "100.64.0.9:5000".parse().unwrap());
        assert_eq!(parse_host_address("[::1]").unwrap().port(), DEFAULT_PORT);
        assert!(parse_host_address("not an ip").is_err());
    }

    #[test]
    fn fingerprints_round_trip_through_hex() {
        let fp = [0xab; 32];
        assert_eq!(parse_fingerprint(&fingerprint_hex(&fp)), Some(fp));
        assert_eq!(parse_fingerprint("zz"), None);
    }
}
