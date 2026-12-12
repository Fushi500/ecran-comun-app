//! The host on the station's own machine (`docs/setups.md` section 4).
//!
//! The station and the host of one machine share the identity in the same state folder, and
//! the host writes where it listens to [`ADDRESS_FILE`] there. The station keeps a control
//! link to it, so setups and the devices list reach a phone or tablet connected only to this
//! machine. The link carries no video and is not a host the user picks: "this machine" is the
//! station's own desktop.
//!
//! The station also checks each setup it sends: a device that no connected host lists did
//! not get it, and the menus say so (`notice`) instead of nothing happening.

use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ec_core::Role;
use ec_core::client::ClientConfig;
use ec_core::identity::Identity;
use ec_core::proto::Fingerprint;
use ec_core::proto::msg::{DeviceInfo, Setup, SetupAction};

use crate::config::Config;
use crate::control_api::{Notice, NoticeKind};

/// The file in the state folder where a running host keeps the address it listens on.
pub const ADDRESS_FILE: &str = "host-address";

/// The link's key among the station's connections, beside the configured slots 1 to 9 and
/// the extender view's 0. It is never a switch target.
pub const OWN_SLOT: u8 = 255;

/// How often a station looks for its machine's host while that host has not started.
pub const POLL: Duration = Duration::from_secs(2);

/// The end of the notice for devices a setup did not reach.
const UNREACHED_TAIL: &str = "not connected to a host this machine reaches, so the change did not get there.";

/// Hold the returned file while updating shared state from the host, CLI or station.
pub fn lock_state(dir: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("state.lock"))?;
    file.lock()?;
    Ok(file)
}

/// Host and station may start at the same time. Publish a new identity only after
/// all its files are ready, and never replace an existing, unreadable identity.
pub fn load_or_create_identity(dir: &Path, name: impl FnOnce() -> String) -> ec_core::Result<Identity> {
    let parent = dir.parent().ok_or_else(|| io::Error::other("missing identity parent directory"))?;
    let _lock = lock_state(parent)?;
    if dir.try_exists()? {
        return Identity::load(dir);
    }
    let identity = Identity::generate(&name())?;
    let staging = tempfile::tempdir_in(parent)?;
    identity.save(staging.path())?;
    fs::rename(staging.path(), dir)?;
    Ok(identity)
}

/// Where the host of this machine listens, from `dir`, or `None` when no host wrote it. An
/// unspecified address (a host bound to every interface) is reached on loopback.
pub fn read_address(dir: &Path) -> Option<SocketAddr> {
    let text = fs::read_to_string(dir.join(ADDRESS_FILE)).ok()?;
    let mut addr: SocketAddr = text.trim().parse().ok()?;
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    Some(addr)
}

/// The address file of a running host: written when the host listens, removed when it is
/// dropped (a host that is killed leaves it, and the station then retries like any host).
pub struct AddressFile(PathBuf);

impl AddressFile {
    pub fn write(dir: &Path, addr: SocketAddr) -> io::Result<Self> {
        let mut staging = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(staging, "{addr}")?;
        let path = dir.join(ADDRESS_FILE);
        staging.persist(&path).map_err(|e| e.error)?;
        Ok(Self(path))
    }
}

impl Drop for AddressFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Whether the station links to its own machine's host: it has an identity, and no
/// configured host already is this machine.
pub fn wanted(config: &Config, own: Fingerprint) -> bool {
    !config.hosts.values().any(|h| h.fingerprint == own)
}

/// The station's control link to its own host: no video and no activation. It says what this
/// device is, like every link, so a phone or tablet connected only to this host sees which
/// station controls it.
pub fn client_config(
    addr: SocketAddr,
    own: Fingerprint,
    incoming: &Path,
    device: DeviceInfo,
) -> ClientConfig {
    ClientConfig {
        role: Role::Station,
        host_addr: addr,
        host_fingerprint: own,
        subscribe: Vec::new(),
        activate: false,
        incoming_dir: incoming.to_owned(),
        reconnect: true,
        device: Some(device),
    }
}

/// The devices `setup` asks to show something (Mirror, Extend, View) that no connected host
/// lists in `reached`, in setup order. This device (`own_name`) applies its part itself.
pub fn unreached<'a>(
    setup: &Setup,
    own_name: &str,
    reached: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let reached: Vec<&str> = reached.into_iter().collect();
    setup
        .assignments
        .iter()
        .filter(|a| !matches!(a.action, SetupAction::Desktop))
        .filter(|a| a.device != own_name && !reached.contains(&a.device.as_str()))
        .map(|a| a.device.clone())
        .collect()
}

/// The failed-switch notice for devices a setup did not reach, or `None` when it reached
/// every one. It names no host: "Try again" switches hosts, which would not help.
pub fn unreached_notice(names: &[String]) -> Option<Notice> {
    let (last, rest) = names.split_last()?;
    let who = if rest.is_empty() { last.clone() } else { format!("{} and {last}", rest.join(", ")) };
    let verb = if rest.is_empty() { "is" } else { "are" };
    Some(Notice {
        kind: NoticeKind::SwitchFailed,
        message: format!("{who} {verb} {UNREACHED_TAIL}"),
        host: None,
    })
}

/// Whether `notice` is one [`unreached_notice`] made, so a later setup that reaches every
/// device clears it (and leaves a failed switch alone).
pub fn is_unreached_notice(notice: &Notice) -> bool {
    notice.kind == NoticeKind::SwitchFailed
        && notice.host.is_none()
        && notice.message.ends_with(UNREACHED_TAIL)
}

/// What the station's notice is after it sent `setup`: the unreached notice when a device
/// did not get it, else `current` unless that was an unreached notice.
pub fn notice_after(
    current: Option<Notice>,
    setup: &Setup,
    own_name: &str,
    reached: impl IntoIterator<Item: AsRef<str>>,
) -> Option<Notice> {
    let reached: Vec<_> = reached.into_iter().collect();
    let missing = unreached(setup, own_name, reached.iter().map(AsRef::as_ref));
    match unreached_notice(&missing) {
        Some(notice) => Some(notice),
        None => current.filter(|n| !is_unreached_notice(n)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::proto::msg::{Assignment, Side};

    const OWN: Fingerprint = [7; 32];

    #[test]
    fn simultaneous_starts_publish_a_single_identity() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("identity");
        let barrier = Barrier::new(4);
        let created = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let starts: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        load_or_create_identity(&dir, || {
                            created.fetch_add(1, Ordering::SeqCst);
                            "computer".into()
                        })
                        .unwrap()
                        .fingerprint
                    })
                })
                .collect();
            for start in starts {
                assert_eq!(start.join().unwrap(), Identity::load(&dir).unwrap().fingerprint);
            }
        });
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_damaged_existing_identity_is_preserved() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("identity");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("name"), "existing").unwrap();
        assert!(load_or_create_identity(&dir, || panic!("cannot replace identity")).is_err());
        assert_eq!(fs::read_to_string(dir.join("name")).unwrap(), "existing");
        assert!(!dir.join("cert.der").exists());
    }

    fn setup(assignments: &[(&str, SetupAction)]) -> Setup {
        Setup {
            issued_ms: 1,
            nonce: 1,
            label: "test".into(),
            assignments: assignments
                .iter()
                .map(|(device, action)| Assignment { device: (*device).into(), action: *action })
                .collect(),
        }
    }

    fn extend(host: Fingerprint) -> SetupAction {
        SetupAction::Extend { host, place: 2, follow: true, side: Some(Side::Right) }
    }

    #[test]
    fn the_address_file_round_trips_and_goes_when_the_host_stops() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_address(dir.path()), None);
        let addr: SocketAddr = "192.0.2.9:47900".parse().unwrap();
        let file = AddressFile::write(dir.path(), addr).unwrap();
        assert_eq!(read_address(dir.path()), Some(addr));
        drop(file);
        assert_eq!(read_address(dir.path()), None);
        // A host bound to every interface is reached on loopback; garbage is no address.
        let _any = AddressFile::write(dir.path(), "0.0.0.0:47900".parse().unwrap()).unwrap();
        assert_eq!(read_address(dir.path()), Some("127.0.0.1:47900".parse().unwrap()));
        fs::write(dir.path().join(ADDRESS_FILE), "not an address").unwrap();
        assert_eq!(read_address(dir.path()), None);
    }

    #[test]
    fn the_link_is_wanted_unless_a_configured_host_is_this_machine() {
        let json = |fp: &str| {
            format!(
                r#"{{"local_slot":4,"hosts":[{{"slot":1,"name":"box-b","address":"127.0.0.1:47901","fingerprint":"{fp}"}}]}}"#
            )
        };
        let other = Config::parse(&json(&"01".repeat(32))).unwrap();
        assert!(wanted(&other, OWN));
        let itself = Config::parse(&json(&"07".repeat(32))).unwrap();
        assert!(!wanted(&itself, OWN));
        let device = DeviceInfo { name: "box-a".into(), os: 3, product: 1, caps: 13, sure: true };
        let cfg = client_config(
            "127.0.0.1:47900".parse().unwrap(),
            OWN,
            Path::new("/state/incoming"),
            device.clone(),
        );
        assert!(cfg.subscribe.is_empty() && !cfg.activate);
        assert_eq!(cfg.device, Some(device));
        assert_eq!((cfg.role, cfg.host_fingerprint), (Role::Station, OWN));
    }

    /// The live case: the laptop is the station and a host, the tablet is connected only to
    /// the laptop's host, and the laptop is the primary.
    #[test]
    fn extend_of_this_machine_reaches_a_tablet_only_through_the_own_host() {
        let arrangement = crate::setups::Arrangement::from([(
            "tablet".to_string(),
            crate::setups::Screen {
                mode: crate::setups::ScreenMode::Extend,
                place: 2,
                target: crate::setups::Target::Follow,
                side: Side::Right,
            },
        )]);
        let s = crate::setups::setup_for_screens(
            &arrangement,
            ["tablet"],
            OWN,
            crate::setups::Stamp { issued_ms: 1, nonce: 1 },
        )
        .unwrap();
        assert_eq!(s.assignments[0].action, extend(OWN));
        // Only the remote host is connected: nothing there lists the tablet.
        let remote = ["laptop", "box-b"];
        let notice = notice_after(None, &s, "laptop", remote).unwrap();
        assert_eq!(notice.host, None);
        assert_eq!(
            notice.message,
            "tablet is not connected to a host this machine reaches, so the change did not get there."
        );
        // With the link to the laptop's own host, whose list has the tablet: it gets there,
        // and the earlier notice goes.
        let with_own = ["laptop", "box-b", "tablet"];
        assert_eq!(notice_after(Some(notice), &s, "laptop", with_own), None);
    }

    #[test]
    fn only_devices_asked_to_show_something_count_and_a_failed_switch_stays() {
        let s = setup(&[
            ("tablet", extend(OWN)),
            ("phone", SetupAction::View { host: OWN }),
            ("old-tab", SetupAction::Desktop),
            ("laptop", SetupAction::Mirror { host: OWN, follow: true }),
        ]);
        assert_eq!(unreached(&s, "laptop", []), ["tablet", "phone"]);
        let both = unreached_notice(&unreached(&s, "laptop", [])).unwrap();
        assert!(both.message.starts_with("tablet and phone are not connected"), "{}", both.message);
        let three = unreached_notice(&["a".into(), "b".into(), "c".into()]).unwrap();
        assert!(three.message.starts_with("a, b and c are"), "{}", three.message);
        assert!(is_unreached_notice(&both));

        let failed =
            Notice { kind: NoticeKind::SwitchFailed, message: "box-b sent no picture".into(), host: None };
        assert!(!is_unreached_notice(&failed));
        assert_eq!(notice_after(Some(failed.clone()), &s, "laptop", ["tablet", "phone"]), Some(failed));
    }
}
