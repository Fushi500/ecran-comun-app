//! Pairing a new device with a host using a 6-digit PIN.
//!
//! The host opens a pairing window and shows a PIN. The new device connects
//! (its certificate is unknown, so the host routes it to pairing only), and
//! both run SPAKE2 (a password-authenticated key exchange) with the PIN,
//! bound to both certificate fingerprints. Each side then proves it knows
//! the resulting key with an HMAC over the TLS exporter of this connection,
//! so a machine-in-the-middle that terminates TLS on both sides sees
//! different exporters and fails. A wrong PIN costs one of `MAX_ATTEMPTS`
//! attempts; an eavesdropper or active attacker learns nothing that allows
//! offline PIN guessing.

use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ec_proto::Fingerprint;
use ec_proto::msg::Message;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};

use crate::identity::Identity;
use crate::tls::{self, Policy};
use crate::transport;
use crate::trust::TrustStore;
use crate::wire::{read_known, write_msg};
use crate::{Error, Result};

/// Wrong PINs allowed per pairing window before it closes.
pub const MAX_ATTEMPTS: u32 = 5;
const EXPORTER_LABEL: &[u8] = b"EXPORTER-ecran-comun-pairing";
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const EXCHANGE_TIMEOUT: Duration = STEP_TIMEOUT.saturating_mul(2);
const CLOSE_FLUSH: Duration = Duration::from_millis(50);

/// Time allowed for up to two handshakes, the full pairing exchange and flushing
/// the close packet. Local callers should also allow time to save the pairing.
pub const PAIRING_NETWORK_BUDGET: Duration =
    transport::CONNECT_TIMEOUT.saturating_mul(2).saturating_add(EXCHANGE_TIMEOUT).saturating_add(CLOSE_FLUSH);

/// An open pairing window on a host. One whose attempts are used up stays until it
/// expires or is replaced, so the last attempt can still finish, but takes no new one.
pub struct PairingWindow {
    /// Tells this window from the next one: an attempt only commits into its own.
    id: u64,
    pin: String,
    attempts_left: u32,
    expires: Instant,
}

static NEXT_WINDOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl PairingWindow {
    pub fn new(ttl: Duration) -> Self {
        Self {
            id: NEXT_WINDOW.fetch_add(1, Ordering::Relaxed),
            pin: new_pin(),
            attempts_left: MAX_ATTEMPTS,
            expires: Instant::now() + ttl,
        }
    }

    pub fn pin(&self) -> &str {
        &self.pin
    }

    pub fn expired(&self) -> bool {
        self.expires <= Instant::now()
    }
}

/// What a pairing QR code holds: `ecrancomun://pair?addrs=<ip>:<port>,...&pin=<6 digits>`,
/// the host's addresses in the order a device tries them (LAN first, then Tailscale).
pub const PAIR_URI_PREFIX: &str = "ecrancomun://pair?";
/// At most this many addresses in one code (a device tries each in turn).
pub const MAX_PAIR_ADDRS: usize = 8;

/// The pairing code text for `addrs` and `pin`. IPv6 addresses are written `[addr]:port`
/// with the brackets percent-encoded.
pub fn pair_uri(addrs: &[SocketAddr], pin: &str) -> String {
    let list: Vec<String> = addrs
        .iter()
        .take(MAX_PAIR_ADDRS)
        .map(|a| match a {
            SocketAddr::V4(v4) => v4.to_string(),
            SocketAddr::V6(v6) => format!("%5B{}%5D:{}", v6.ip(), v6.port()),
        })
        .collect();
    format!("{PAIR_URI_PREFIX}addrs={}&pin={pin}", list.join(","))
}

/// Reads a pairing code: its addresses (1 to `MAX_PAIR_ADDRS`, each with a port) and its
/// 6-digit PIN. Anything else, or a key given twice, is refused.
pub fn parse_pair_uri(text: &str) -> Result<(Vec<SocketAddr>, String)> {
    let bad = |why: &str| Error::Protocol(format!("not an Ecran comun pairing code: {why}"));
    let query = text.trim().strip_prefix(PAIR_URI_PREFIX).ok_or_else(|| bad("wrong prefix"))?;
    let (mut addrs, mut pin) = (None, None);
    for part in query.split('&') {
        let (key, value) = part.split_once('=').ok_or_else(|| bad("a field without a value"))?;
        let value = percent_decode(value).ok_or_else(|| bad("bad percent-encoding"))?;
        let slot = match key {
            "addrs" => &mut addrs,
            "pin" => &mut pin,
            _ => return Err(bad("unknown field")),
        };
        if slot.replace(value).is_some() {
            return Err(bad("a field given twice"));
        }
    }
    let pin = pin.ok_or_else(|| bad("no PIN"))?;
    if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad("the PIN is not 6 digits"));
    }
    let list = addrs.ok_or_else(|| bad("no addresses"))?;
    let addrs = list
        .split(',')
        .map(|a| a.parse::<SocketAddr>().ok().filter(|a| a.port() != 0))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad("an address without a port"))?;
    if addrs.is_empty() || addrs.len() > MAX_PAIR_ADDRS {
        return Err(bad("too few or too many addresses"));
    }
    Ok((addrs, pin))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Uniform random 6-digit PIN from the OS CSPRNG (rejection sampling, no modulo bias).
pub fn new_pin() -> String {
    let rng = tls::provider().secure_random;
    loop {
        let mut b = [0u8; 4];
        rng.fill(&mut b).expect("system random");
        let v = u32::from_be_bytes(b);
        if v < 4_294_000_000 {
            return format!("{:06}", v % 1_000_000);
        }
    }
}

type HmacSha256 = Hmac<Sha256>;

fn confirm_tag(key: &[u8], role: &[u8], exporter: &[u8]) -> [u8; 32] {
    let mut m = <HmacSha256 as KeyInit>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(role);
    m.update(exporter);
    m.finalize().into_bytes().into()
}

fn confirm_ok(key: &[u8], role: &[u8], exporter: &[u8], tag: &[u8; 32]) -> bool {
    let mut m = <HmacSha256 as KeyInit>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(role);
    m.update(exporter);
    m.verify_slice(tag).is_ok()
}

fn exporter(conn: &quinn::Connection, client: &Fingerprint, host: &Fingerprint) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    let ctx = [client.as_slice(), host.as_slice()].concat();
    conn.export_keying_material(&mut out, EXPORTER_LABEL, &ctx)
        .map_err(|_| Error::Pairing("TLS exporter unavailable".into()))?;
    Ok(out)
}

fn hex(fp: &Fingerprint) -> Vec<u8> {
    ec_proto::fingerprint_hex(fp).into_bytes()
}

async fn step<T>(f: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout(STEP_TIMEOUT, f).await.map_err(|_| Error::Timeout("pairing step"))
}

/// Host side of pairing, run on a connection from an unknown device.
/// On success the client is added to `trust` and the window closes.
pub(crate) async fn host_side(
    conn: &quinn::Connection,
    host: &Identity,
    trust: &TrustStore,
    window: &Mutex<Option<PairingWindow>>,
    allow_unknown: &AtomicBool,
    client_fp: Fingerprint,
) -> Result<String> {
    let (send, mut recv) = step(conn.accept_bi()).await??;
    let Some(Ok(Message::PairStart { client_name, spake })) = step(read_known(&mut recv)).await?? else {
        return Err(Error::Pairing("expected PairStart".into()));
    };
    host_pair(conn, send, recv, client_name, spake, host, trust, window, allow_unknown, client_fp).await
}

/// Host side after `PairStart` was read. Also used when an already trusted
/// device pairs again (its first pairing lost the final `PairResult`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn host_pair(
    conn: &quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    client_name: String,
    spake: Vec<u8>,
    host: &Identity,
    trust: &TrustStore,
    window: &Mutex<Option<PairingWindow>>,
    allow_unknown: &AtomicBool,
    client_fp: Fingerprint,
) -> Result<String> {
    // Charge the attempt before any key-exchange output leaves the host, so a
    // client cannot guess and disconnect without using up an attempt.
    let (pin, id) = {
        let mut w = window.lock().expect("pairing lock");
        let now = Instant::now();
        match w.as_mut() {
            Some(win) if win.expires > now && win.attempts_left > 0 => {
                win.attempts_left -= 1;
                if win.attempts_left == 0 {
                    // No new attempt (unknown devices are refused at the handshake again);
                    // this last one may still finish.
                    allow_unknown.store(false, Ordering::SeqCst);
                }
                (win.pin.clone(), win.id)
            }
            // Used up but not expired: kept for the attempt still running.
            Some(win) if win.expires > now => return Err(Error::Pairing("no open pairing window".into())),
            _ => {
                *w = None;
                allow_unknown.store(false, Ordering::SeqCst);
                return Err(Error::Pairing("no open pairing window".into()));
            }
        }
    };
    let fail = |why: &str| Error::Pairing(why.to_string());

    let (s, msg_b) = Spake2::<Ed25519Group>::start_b(
        &Password::new(pin.as_bytes()),
        &SpakeId::new(&hex(&client_fp)),
        &SpakeId::new(&hex(&host.fingerprint)),
    );
    let key = s.finish(&spake).map_err(|_| fail("bad key exchange message"))?;
    let exp = exporter(conn, &client_fp, &host.fingerprint)?;
    let confirm = confirm_tag(&key, b"host", &exp);
    write_msg(&mut send, &Message::PairReply { host_name: host.name.clone(), spake: msg_b, confirm }).await?;

    let msg = step(read_known(&mut recv)).await??;
    let Some(Ok(Message::PairConfirm { confirm })) = msg else {
        return Err(fail("wrong PIN"));
    };
    if !confirm_ok(&key, b"client", &exp, &confirm) {
        write_msg(&mut send, &Message::PairResult { ok: false, host_fingerprint: host.fingerprint }).await?;
        return Err(fail("wrong PIN"));
    }
    // Only into the window this attempt came from, still unexpired: not one that replaced
    // it (a new PIN and code), and not after another pairing closed it.
    let committed = {
        let mut w = window.lock().expect("pairing lock");
        if w.as_ref().is_some_and(|win| win.id == id && win.expires > Instant::now()) {
            trust.add(client_fp, &client_name);
            *w = None;
            allow_unknown.store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    };
    if !committed {
        write_msg(&mut send, &Message::PairResult { ok: false, host_fingerprint: host.fingerprint }).await?;
        return Err(fail("the pairing window closed"));
    }
    write_msg(&mut send, &Message::PairResult { ok: true, host_fingerprint: host.fingerprint }).await?;
    let _ = send.finish();
    // Wait for the client to read the result and close.
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(client_name)
}

/// Client side: pair with the host at `addr` using the PIN it shows.
/// On success the host is added to `trust`; returns its fingerprint and name.
pub async fn pair_with_host(
    id: &Identity,
    trust: &TrustStore,
    addr: SocketAddr,
    pin: &str,
) -> Result<(Fingerprint, String)> {
    pair(id, trust, addr, pin, Policy::AnyForPairing).await
}

/// Pair a desktop's separate extender identity to a host it has already
/// paired. Check the saved fingerprint before sending even the first pairing
/// message. The host is already pinned locally, so only the remote host needs
/// to save the extender and no changes to the station's trust list are made.
pub async fn pair_extender(
    extender: &Identity,
    addr: SocketAddr,
    expected: Fingerprint,
    pin: &str,
) -> Result<()> {
    pair(extender, &TrustStore::new(), addr, pin, Policy::Exactly(expected)).await?;
    Ok(())
}

/// A sleeping Tailscale peer can start answering just after QUIC gives up.
/// Retry only the initial handshake. The PIN exchange is outside this helper
/// because a lost reply can mean the host already accepted the pairing.
async fn connect_for_pairing<T, F: Future<Output = Result<T>>>(
    addr: SocketAddr,
    mut connect: impl FnMut() -> F,
) -> Result<T> {
    match connect().await {
        Err(e) if transport::tailnet(addr.ip()) && e.is_connect_timeout() => {
            tracing::debug!("Tailscale pairing handshake timed out, retrying once");
            connect().await
        }
        result => result,
    }
}

async fn pair(
    id: &Identity,
    trust: &TrustStore,
    addr: SocketAddr,
    pin: &str,
    policy: Policy,
) -> Result<(Fingerprint, String)> {
    let (endpoint, conn) = connect_for_pairing(addr, || {
        let policy = policy.clone();
        async move {
            let endpoint = transport::client_endpoint(addr)?;
            let conn = transport::connect(&endpoint, id, policy, addr).await?;
            Ok((endpoint, conn))
        }
    })
    .await?;
    // Bound opening the stream and both writes too. A peer can stay alive
    // without granting stream credit. Never retry a partially sent exchange.
    let result = tokio::time::timeout(EXCHANGE_TIMEOUT, client_side(&conn, id, trust, pin))
        .await
        .unwrap_or(Err(Error::Timeout("pairing exchange")));
    conn.close(0u32.into(), b"pairing done");
    // The full result has already been checked. Allow the close packet to
    // leave, but don't hold up saving the pairing during QUIC's drain period.
    // A cold route can stretch that period to tens of seconds.
    let _ = tokio::time::timeout(CLOSE_FLUSH, endpoint.wait_idle()).await;
    result
}

async fn client_side(
    conn: &quinn::Connection,
    id: &Identity,
    trust: &TrustStore,
    pin: &str,
) -> Result<(Fingerprint, String)> {
    let host_fp = tls::peer_fingerprint(conn)?;
    let (mut send, mut recv) = conn.open_bi().await?;
    let (s, msg_a) = Spake2::<Ed25519Group>::start_a(
        &Password::new(pin.as_bytes()),
        &SpakeId::new(&hex(&id.fingerprint)),
        &SpakeId::new(&hex(&host_fp)),
    );
    write_msg(&mut send, &Message::PairStart { client_name: id.name.clone(), spake: msg_a }).await?;
    let Some(Ok(Message::PairReply { host_name, spake, confirm })) = step(read_known(&mut recv)).await??
    else {
        return Err(Error::Pairing("host refused pairing (window closed?)".into()));
    };
    let key = s.finish(&spake).map_err(|_| Error::Pairing("bad key exchange message".into()))?;
    let exp = exporter(conn, &id.fingerprint, &host_fp)?;
    if !confirm_ok(&key, b"host", &exp, &confirm) {
        return Err(Error::Pairing("wrong PIN or the connection is intercepted".into()));
    }
    write_msg(&mut send, &Message::PairConfirm { confirm: confirm_tag(&key, b"client", &exp) }).await?;
    match step(read_known(&mut recv)).await?? {
        Some(Ok(Message::PairResult { ok: true, host_fingerprint })) if host_fingerprint == host_fp => {
            trust.add(host_fp, &host_name);
            Ok((host_fp, host_name))
        }
        _ => Err(Error::Pairing("host rejected the pairing".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_cold_tailnet_handshake_gets_one_more_attempt() {
        let tail = "100.101.102.103:47900".parse().unwrap();
        let v6 = "[fd7a:115c:a1e0::1]:47900".parse().unwrap();
        let lan = "192.168.1.20:47900".parse().unwrap();
        for addr in [tail, v6] {
            let mut attempts = 0;
            let value = connect_for_pairing(addr, || {
                attempts += 1;
                std::future::ready(if attempts == 1 { Err(Error::ConnectTimeout(addr)) } else { Ok(42) })
            })
            .await;
            assert_eq!(value.unwrap(), 42);
            assert_eq!(attempts, 2);
        }
        for (addr, expected) in [(lan, 1), (tail, 2)] {
            let mut attempts = 0;
            let result: Result<()> = connect_for_pairing(addr, || {
                attempts += 1;
                std::future::ready(Err(Error::ConnectTimeout(addr)))
            })
            .await;
            assert!(result.unwrap_err().is_connect_timeout());
            assert_eq!(attempts, expected);
        }
        let mut attempts = 0;
        let refused: Result<()> = connect_for_pairing(tail, || {
            attempts += 1;
            std::future::ready(Err(Error::Protocol("host identity mismatch".into())))
        })
        .await;
        assert!(matches!(refused, Err(Error::Protocol(_))));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn a_pairing_code_round_trips_in_order() {
        let addrs: Vec<SocketAddr> = ["192.168.1.20:47900", "100.101.102.103:47900", "[fd12::7]:47901"]
            .map(|a| a.parse().unwrap())
            .into();
        let text = pair_uri(&addrs, "012345");
        assert_eq!(
            text,
            "ecrancomun://pair?addrs=192.168.1.20:47900,100.101.102.103:47900,%5Bfd12::7%5D:47901&pin=012345"
        );
        assert_eq!(parse_pair_uri(&text).unwrap(), (addrs, "012345".to_string()));
        // The fields in either order, raw brackets too.
        let (a, pin) = parse_pair_uri("ecrancomun://pair?pin=999999&addrs=[fe80::1]:47900").unwrap();
        assert_eq!((a, pin.as_str()), (vec!["[fe80::1]:47900".parse().unwrap()], "999999"));
    }

    #[test]
    fn anything_else_is_not_a_pairing_code() {
        for text in [
            "",
            "https://example.com/?addrs=192.168.1.2:47900&pin=123456",
            "ecrancomun://pair?addrs=192.168.1.2:47900",
            "ecrancomun://pair?pin=123456",
            "ecrancomun://pair?addrs=&pin=123456",
            "ecrancomun://pair?addrs=192.168.1.2&pin=123456",
            "ecrancomun://pair?addrs=192.168.1.2:0&pin=123456",
            "ecrancomun://pair?addrs=192.168.1.2:47900&pin=12345",
            "ecrancomun://pair?addrs=192.168.1.2:47900&pin=1234567",
            "ecrancomun://pair?addrs=192.168.1.2:47900&pin=12345a",
            "ecrancomun://pair?addrs=192.168.1.2:47900&pin=123456&pin=654321",
            "ecrancomun://pair?addrs=192.168.1.2:47900&pin=123456&x=1",
            "ecrancomun://pair?addrs=192.168.1.2:47900,&pin=123456",
            "ecrancomun://pair?addrs=%ZZ&pin=123456",
            "ecrancomun://pair?addrs=host.example:47900&pin=123456",
        ] {
            assert!(parse_pair_uri(text).is_err(), "{text:?}");
        }
        let nine = ["10.0.0.1:47900"; MAX_PAIR_ADDRS + 1].join(",");
        assert!(parse_pair_uri(&format!("ecrancomun://pair?addrs={nine}&pin=123456")).is_err());
    }

    #[test]
    fn pins_are_six_digits() {
        for _ in 0..100 {
            let p = new_pin();
            assert_eq!(p.len(), 6);
            assert!(p.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    #[test]
    fn confirm_tags_depend_on_role_and_exporter() {
        let t = confirm_tag(b"k", b"host", &[1; 32]);
        assert!(confirm_ok(b"k", b"host", &[1; 32], &t));
        assert!(!confirm_ok(b"k", b"client", &[1; 32], &t));
        assert!(!confirm_ok(b"k", b"host", &[2; 32], &t));
        assert!(!confirm_ok(b"x", b"host", &[1; 32], &t));
    }
}
