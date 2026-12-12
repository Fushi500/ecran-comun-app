//! Packet loss for the quality check: a UDP relay on loopback between the test client and
//! the host that drops a share of the host's packets while a loss is switched on. Every
//! host packet (video, audio, acknowledgements) can be dropped, as on a real lossy link;
//! the client's packets pass untouched.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::Result;

/// `percent` of the host's packets dropped during the last `ec_quality::LOSS_SECONDS` of
/// the quality pattern's second scroll, timed from the arrival of the first frame whose
/// marker shows that scroll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LossPlan {
    percent: f64,
}

impl LossPlan {
    /// A share of packets from 0 (exclusive) to 100.
    pub fn new(percent: f64) -> std::result::Result<Self, String> {
        if percent.is_finite() && percent > 0.0 && percent <= 100.0 {
            Ok(Self { percent })
        } else {
            Err(format!("the loss must be a percentage above 0 and at most 100, got {percent}"))
        }
    }

    pub fn percent(self) -> f64 {
        self.percent
    }
}

pub(super) struct Relay {
    /// Where the client connects instead of the host.
    pub addr: SocketAddr,
    /// Packets to drop, in parts per million.
    rate: Arc<AtomicU32>,
    pub dropped: Arc<AtomicU64>,
    pub passed: Arc<AtomicU64>,
    tasks: [JoinHandle<()>; 2],
}

/// A fixed-seed xorshift, so two runs drop the same packet positions.
struct Rng(u64);

impl Rng {
    fn next_million(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 1_000_000) as u32
    }
}

// Do not introduce extra, uncontrolled loss during large keyframe bursts. The
// OS default queue can be smaller than a single frame, even on loopback.
fn relay_socket(bind: SocketAddr) -> Result<Arc<UdpSocket>> {
    let socket = ec_core::transport::udp_socket(bind)?;
    socket.set_nonblocking(true)?;
    Ok(Arc::new(UdpSocket::from_std(socket)?))
}

impl Relay {
    pub async fn start(host: SocketAddr) -> Result<Self> {
        let local = relay_socket((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
        let bind: SocketAddr = if host.is_ipv6() { "[::]:0".parse()? } else { "0.0.0.0:0".parse()? };
        let bind = if host.ip().is_loopback() { SocketAddr::new(host.ip(), 0) } else { bind };
        let upstream = relay_socket(bind)?;
        upstream.connect(host).await?;
        let addr = local.local_addr()?;
        let rate = Arc::new(AtomicU32::new(0));
        let (dropped, passed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let client = Arc::new(std::sync::Mutex::new(None::<SocketAddr>));
        let up = {
            let (local, upstream, client) = (local.clone(), upstream.clone(), client.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                while let Ok((n, from)) = local.recv_from(&mut buf).await {
                    *client.lock().expect("relay client lock") = Some(from);
                    let _ = upstream.send(&buf[..n]).await;
                }
            })
        };
        let down = {
            let (rate, dropped, passed) = (rate.clone(), dropped.clone(), passed.clone());
            tokio::spawn(async move {
                let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
                let mut buf = vec![0u8; 65_536];
                while let Ok(n) = upstream.recv(&mut buf).await {
                    let Some(to) = *client.lock().expect("relay client lock") else { continue };
                    let rate = rate.load(Ordering::Relaxed);
                    if rate > 0 && rng.next_million() < rate {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    passed.fetch_add(1, Ordering::Relaxed);
                    let _ = local.send_to(&buf[..n], to).await;
                }
            })
        };
        Ok(Self { addr, rate, dropped, passed, tasks: [up, down] })
    }

    pub fn set_percent(&self, percent: f64) {
        self.rate.store((percent * 10_000.0).round() as u32, Ordering::Relaxed);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_plans_take_only_a_real_percentage() {
        assert_eq!(LossPlan::new(5.0).map(LossPlan::percent), Ok(5.0));
        assert!(LossPlan::new(100.0).is_ok());
        for bad in [0.0, -1.0, 100.5, f64::NAN, f64::INFINITY, 1e30] {
            assert!(LossPlan::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_rng_drops_about_the_asked_share() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let dropped = (0..100_000).filter(|_| rng.next_million() < 50_000).count();
        assert!((4_500..5_500).contains(&dropped), "{dropped}");
    }

    #[tokio::test]
    async fn the_relay_forwards_both_ways_and_drops_only_when_asked() {
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay = Relay::start(host.local_addr().unwrap()).await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.send_to(b"hi", relay.addr).await.unwrap();
        let mut buf = [0u8; 16];
        let (n, from) = host.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"hi");
        host.send_to(b"back", from).await.unwrap();
        let n = client.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"back");
        relay.set_percent(100.0);
        host.send_to(b"lost", from).await.unwrap();
        let late = tokio::time::timeout(std::time::Duration::from_millis(200), client.recv(&mut buf)).await;
        assert!(late.is_err(), "a packet passed at 100% loss");
        assert_eq!(relay.dropped.load(Ordering::Relaxed), 1);
    }
}
