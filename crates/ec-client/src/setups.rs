//! Setups (`docs/setups.md`): the remembered devices, the mode of every extra screen, the
//! setups built from them, and the rule that decides which received setup a device applies.
//! Pure logic, no platform code, and no device name or type is decided here: everything
//! comes from what the devices said about themselves.

use std::collections::BTreeMap;

use ec_core::proto::Fingerprint;
pub use ec_core::proto::msg::Side;
use ec_core::proto::msg::{
    Assignment, DeviceEntry, DeviceInfo, MAX_SETUP_ASSIGNMENTS, Setup, SetupAction, device_caps,
};
use ec_platform::device_info::has_own_screen;
use serde::{Deserialize, Serialize};

pub use crate::extender::preferred_virtual;

/// First place number for an extra screen (2nd screen).
pub const FIRST_PLACE: u8 = 2;

const fn default_place() -> u8 {
    FIRST_PLACE
}

/// What a placed screen shows (`docs/setups.md` section 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenMode {
    /// Shows its own desktop.
    #[default]
    Off,
    /// Shows the target host's main display beside its owner.
    Mirror,
    /// Shows an extra virtual display of the target host.
    Extend,
    /// Shows the target host full screen as its own primary (`View { host }`, the quick
    /// menu's "Shows H"). The target is always `Stay(host)`; it never follows a switch.
    View,
}

/// Which host a placed screen tracks (`docs/setups.md` section 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    /// Tracks this device's primary host and moves when it switches.
    #[default]
    Follow,
    /// Stays on this host when this device switches primary.
    Stay(#[serde(with = "hex_fp")] Fingerprint),
}

/// One placed screen's configuration (`docs/setups.md` section 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screen {
    #[serde(default)]
    pub mode: ScreenMode,
    #[serde(default = "default_place")]
    pub place: u8,
    #[serde(default)]
    pub target: Target,
    /// Which side of the host's main display an Extend screen goes; kept in every mode.
    #[serde(default)]
    pub side: Side,
}

impl Default for Screen {
    fn default() -> Self {
        Self { mode: ScreenMode::Off, place: FIRST_PLACE, target: Target::Follow, side: Side::Right }
    }
}

/// The arrangement of placed screens by device name (`station.json` `"screens"`). A name
/// that is not there is off.
pub type Arrangement = BTreeMap<String, Screen>;

/// A device a station remembers (`station.json` `"devices"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub name: String,
    pub os: u8,
    pub product: u8,
    pub caps: u8,
    pub sure: bool,
    /// Every identity the device proved (a laptop's station and its extender are two).
    #[serde(with = "hex_fps")]
    pub fingerprints: Vec<Fingerprint>,
    /// The identity that has the host capability, when one was seen.
    #[serde(default, with = "hex_opt_fp", skip_serializing_if = "Option::is_none")]
    pub host_fingerprint: Option<Fingerprint>,
}

impl DeviceRecord {
    fn new(fingerprint: Fingerprint, info: &DeviceInfo) -> Self {
        let mut record = DeviceRecord {
            name: info.name.clone(),
            os: info.os_or_other(),
            product: info.product_or_unknown(),
            caps: info.caps,
            sure: info.sure,
            fingerprints: vec![fingerprint],
            host_fingerprint: None,
        };
        record.note_host(fingerprint, info);
        record
    }

    fn note_host(&mut self, fingerprint: Fingerprint, info: &DeviceInfo) {
        if info.has_cap(device_caps::HOST) {
            self.host_fingerprint = Some(fingerprint);
        }
    }

    pub fn has_cap(&self, bit: u8) -> bool {
        self.caps & bit != 0
    }

    /// What a device says about itself now. A guess never replaces a certain record (the
    /// user's "Change" choice, or an earlier certain detection); capabilities of the two
    /// identities add up, and the own-screen bit follows the product that stays.
    fn absorb(&mut self, fingerprint: Fingerprint, info: &DeviceInfo) {
        if !self.fingerprints.contains(&fingerprint) {
            self.fingerprints.push(fingerprint);
        }
        self.os = info.os_or_other();
        let keep = self.sure && !info.sure;
        if !keep {
            self.product = info.product_or_unknown();
            self.sure = info.sure;
        }
        let own = if keep { self.caps } else { info.caps } & device_caps::OWN_SCREEN;
        self.caps = ((self.caps | info.caps) & !device_caps::OWN_SCREEN) | own;
        self.note_host(fingerprint, info);
    }
}

/// The remembered devices: merged by fingerprint (a renamed device keeps its record and
/// takes the new name), then by name (a device's two identities share one record).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Roster {
    pub devices: Vec<DeviceRecord>,
}

impl Roster {
    /// Merges a `Devices` list: a known device keeps every fingerprint it has had.
    pub fn merge(&mut self, entries: &[DeviceEntry]) {
        for entry in entries {
            let known = self.devices.iter().position(|d| d.fingerprints.contains(&entry.fingerprint));
            let index = known.or_else(|| self.devices.iter().position(|d| d.name == entry.info.name));
            match index.map(|i| &mut self.devices[i]) {
                Some(record) => {
                    record.name.clone_from(&entry.info.name);
                    record.absorb(entry.fingerprint, &entry.info)
                }
                None => self.devices.push(DeviceRecord::new(entry.fingerprint, &entry.info)),
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&DeviceRecord> {
        self.devices.iter().find(|d| d.name == name)
    }

    /// The user's "Change" choice: this product, certain, with the own-screen bit to match.
    /// False when the device is not remembered.
    pub fn set_product(&mut self, name: &str, product: u8) -> bool {
        let Some(record) = self.devices.iter_mut().find(|d| d.name == name) else { return false };
        record.product = product;
        record.sure = true;
        record.caps &= !device_caps::OWN_SCREEN;
        if has_own_screen(product) {
            record.caps |= device_caps::OWN_SCREEN;
        }
        true
    }
}

/// Devices that can be an extra screen: own screen and the extend capability.
pub fn extenders(roster: &Roster) -> Vec<&DeviceRecord> {
    let want = device_caps::OWN_SCREEN | device_caps::EXTEND;
    roster.devices.iter().filter(|d| d.caps & want == want).collect()
}

/// Devices that can host.
pub fn hosts(roster: &Roster) -> Vec<&DeviceRecord> {
    roster.devices.iter().filter(|d| d.has_cap(device_caps::HOST)).collect()
}

/// Devices that can be the station.
pub fn stations(roster: &Roster) -> Vec<&DeviceRecord> {
    roster.devices.iter().filter(|d| d.has_cap(device_caps::STATION)).collect()
}

/// What identifies a setup: the picker's clock and a random number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub issued_ms: u64,
    pub nonce: u32,
}

impl Stamp {
    /// The wall clock now and a random nonce.
    pub fn now() -> Self {
        use std::hash::{BuildHasher, Hasher};
        let issued_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let nonce = std::collections::hash_map::RandomState::new().build_hasher().finish() as u32;
        Stamp { issued_ms, nonce }
    }
}

fn screen_action(screen: &Screen, primary: Fingerprint) -> SetupAction {
    let (host, follow) = match screen.target {
        Target::Follow => (primary, true),
        Target::Stay(host) => (host, false),
    };
    match screen.mode {
        ScreenMode::Off => SetupAction::Desktop,
        ScreenMode::View => SetupAction::View { host },
        ScreenMode::Mirror => SetupAction::Mirror { host, follow },
        ScreenMode::Extend => SetupAction::Extend {
            host,
            place: screen.place.max(FIRST_PLACE),
            follow,
            side: Some(screen.side),
        },
    }
}

fn build(stamp: Stamp, label: String, assignments: Vec<Assignment>) -> Setup {
    Setup { issued_ms: stamp.issued_ms, nonce: stamp.nonce, label, assignments }
}

/// The setup for the named screens in `arrangement`: one assignment per screen (`Mirror`
/// or `Extend` of `primary` with `follow: true` for `Follow`, or of the stay host with
/// `follow: false` for `Stay`, and `Desktop` for `Off` or a screen absent from
/// `arrangement`). A `View` screen is left out: it is only ever set by a `show` (see
/// [`show_setup`]). `None` when no screen is left.
pub fn setup_for_screens(
    arrangement: &Arrangement,
    names: impl IntoIterator<Item: AsRef<str>>,
    primary: Fingerprint,
    stamp: Stamp,
) -> Option<Setup> {
    let mut assignments: Vec<Assignment> = Vec::new();
    for name in names {
        let name = name.as_ref();
        if assignments.iter().any(|a| a.device == name) {
            continue;
        }
        if assignments.len() == MAX_SETUP_ASSIGNMENTS {
            break;
        }
        let screen = arrangement.get(name);
        if screen.is_some_and(|s| s.mode == ScreenMode::View) {
            continue;
        }
        let action = screen.map_or(SetupAction::Desktop, |screen| screen_action(screen, primary));
        assignments.push(Assignment { device: name.to_string(), action });
    }
    if assignments.is_empty() {
        return None;
    }
    let label = if assignments.len() == 1 {
        let a = &assignments[0];
        match a.action {
            SetupAction::Desktop => format!("{} is off", a.device),
            SetupAction::View { .. } => format!("{} shows a host", a.device),
            SetupAction::Mirror { .. } => format!("{} mirrors", a.device),
            SetupAction::Extend { .. } => format!("{} extends", a.device),
        }
    } else {
        "Screens updated".into()
    };
    Some(build(stamp, label, assignments))
}

/// The setup sent on every switch of the primary host: a `Mirror` or `Extend` of
/// `new_primary` with `follow: true` for every Mirror or Extend screen that follows, ordered
/// by `(place, name)`. `None` when no such screen follows.
pub fn follow_setup(arrangement: &Arrangement, new_primary: Fingerprint, stamp: Stamp) -> Option<Setup> {
    let mut followers: Vec<(&str, &Screen)> = arrangement
        .iter()
        .filter(|(_, s)| {
            matches!(s.mode, ScreenMode::Mirror | ScreenMode::Extend) && s.target == Target::Follow
        })
        .map(|(name, s)| (name.as_str(), s))
        .collect();
    followers.sort_by_key(|(name, s)| (s.place, *name));
    let assignments: Vec<Assignment> = followers
        .into_iter()
        .take(MAX_SETUP_ASSIGNMENTS)
        .map(|(name, s)| Assignment { device: name.to_string(), action: screen_action(s, new_primary) })
        .collect();
    (!assignments.is_empty()).then(|| build(stamp, "Extra screens follow the primary".into(), assignments))
}

/// "`name` shows `host`" (`docs/setups.md` section 0): `Mirror { host, follow: false }`
/// when the main station already shows `host`, otherwise `View { host }`.
pub fn show_setup(name: &str, host: Fingerprint, main_shown: Option<Fingerprint>, stamp: Stamp) -> Setup {
    let (action, label) = if main_shown == Some(host) {
        (SetupAction::Mirror { host, follow: false }, format!("{name} mirrors"))
    } else {
        (SetupAction::View { host }, format!("{name} shows a host"))
    };
    let assignment = Assignment { device: name.into(), action };
    build(stamp, label, vec![assignment])
}

fn target_for(host: Fingerprint, follow: bool) -> Target {
    if follow { Target::Follow } else { Target::Stay(host) }
}

/// Updates `arrangement` from a setup received from another device (`docs/setups.md`
/// sections 0 and 2), so every device's arrangement mirrors the main station's and never
/// pulls a screen back by mistake:
/// - `Desktop` sets that screen to `Off` (keeping its place, target and side).
/// - `View { host }` sets that screen to `View`, staying on `host` (keeping its place and
///   side), so "Shows H" is visible on every device.
/// - `Extend` sets the screen's place and, when the setup carries one, its side; the other
///   actions keep its side.
/// - `Mirror` or `Extend` with `follow: true` sets that screen's target to `Follow`, on the
///   main station and on other devices alike.
/// - `Mirror` or `Extend` with `follow: false` sets that screen's target to `Stay(host)`.
pub fn update_arrangement(arrangement: &mut Arrangement, setup: &Setup) {
    for a in &setup.assignments {
        let existing = arrangement.get(&a.device).copied();
        let place = existing.map_or(FIRST_PLACE, |s| s.place);
        let side = existing.map_or(Side::Right, |s| s.side);
        let next = match a.action {
            SetupAction::Desktop => Screen {
                mode: ScreenMode::Off,
                place,
                target: existing.map_or(Target::Follow, |s| s.target),
                side,
            },
            SetupAction::View { host } => {
                Screen { mode: ScreenMode::View, place, target: Target::Stay(host), side }
            }
            SetupAction::Mirror { host, follow } => {
                Screen { mode: ScreenMode::Mirror, place, target: target_for(host, follow), side }
            }
            // A setup from a peer that sends no side keeps the side this device has.
            SetupAction::Extend { host, place, follow, side: given } => Screen {
                mode: ScreenMode::Extend,
                place: place.max(FIRST_PLACE),
                target: target_for(host, follow),
                side: given.unwrap_or(side),
            },
        };
        arrangement.insert(a.device.clone(), next);
    }
}

/// Fingerprints in JSON as 64 lowercase hex digits.
mod hex_fp {
    use ec_core::proto::{Fingerprint, fingerprint_hex};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(fp: &Fingerprint, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&fingerprint_hex(fp))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Fingerprint, D::Error> {
        let text = String::deserialize(d)?;
        parse(&text).ok_or_else(|| D::Error::custom("fingerprint must have 64 hex digits"))
    }

    pub fn parse(text: &str) -> Option<Fingerprint> {
        if text.len() != 64 || !text.is_ascii() {
            return None;
        }
        let mut fp = [0u8; 32];
        for (i, byte) in fp.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(fp)
    }
}

mod hex_fps {
    use ec_core::proto::{Fingerprint, fingerprint_hex};
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(list: &[Fingerprint], s: S) -> Result<S::Ok, S::Error> {
        list.iter().map(fingerprint_hex).collect::<Vec<_>>().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Fingerprint>, D::Error> {
        Vec::<String>::deserialize(d)?
            .iter()
            .map(|t| {
                super::hex_fp::parse(t).ok_or_else(|| D::Error::custom("fingerprint must have 64 hex digits"))
            })
            .collect()
    }
}

mod hex_opt_fp {
    use ec_core::proto::{Fingerprint, fingerprint_hex};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(fp: &Option<Fingerprint>, s: S) -> Result<S::Ok, S::Error> {
        match fp {
            Some(fp) => s.serialize_str(&fingerprint_hex(fp)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Fingerprint>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|t| {
                super::hex_fp::parse(&t)
                    .ok_or_else(|| D::Error::custom("fingerprint must have 64 hex digits"))
            })
            .transpose()
    }
}

/// Decides which received setup a device applies. Keeps the `(issued_ms, nonce)` of the
/// newest valid setup it has seen, so a late copy of an older one never undoes a newer one.
#[derive(Debug, Default)]
pub struct Receiver {
    last: Option<(u64, u32)>,
}

impl Receiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records `setup` if it is valid and newer than the newest seen, returning `true` when
    /// it is new (so a station can update its arrangement even when the setup names only
    /// other devices).
    pub fn accept(&mut self, setup: &Setup) -> bool {
        if setup.validate().is_err() {
            return false;
        }
        let id = (setup.issued_ms, setup.nonce);
        if self.last.is_some_and(|last| id <= last) {
            return false;
        }
        self.last = Some(id);
        true
    }

    /// The action this device takes for `setup`, or `None` when it takes none: the device
    /// has no name, the setup is malformed, not newer than the newest seen (a duplicate
    /// or an older one), or has no assignment for this device. Every newer valid setup is
    /// recorded, also one without an assignment for this device.
    pub fn receive(&mut self, device: Option<&str>, setup: &Setup) -> Option<SetupAction> {
        let device = device?;
        if !self.accept(setup) {
            return None;
        }
        Some(setup.assignments.iter().find(|a| a.device == device)?.action)
    }

    /// Records a setup the device applied itself (the picker), so an echo is dropped.
    pub fn mark_applied(&mut self, setup: &Setup) {
        let id = (setup.issued_ms, setup.nonce);
        if self.last.is_none_or(|last| id > last) {
            self.last = Some(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SetupAction::{Desktop, Extend, Mirror, View};
    use ec_core::proto::msg::{DisplayInfo, os_code, product_code};

    const X: Fingerprint = [1; 32];
    const Y: Fingerprint = [2; 32];
    const STAMP: Stamp = Stamp { issued_ms: 5, nonce: 6 };

    fn info(name: &str, product: u8, caps: u8, sure: bool) -> DeviceInfo {
        DeviceInfo { name: name.into(), os: os_code::LINUX, product, caps, sure }
    }

    fn entry(fp: u8, info: DeviceInfo) -> DeviceEntry {
        DeviceEntry { fingerprint: [fp; 32], info }
    }

    const SCREEN_EXT: u8 = device_caps::OWN_SCREEN | device_caps::EXTEND;

    #[test]
    fn merging_joins_identities_by_name_and_keeps_every_fingerprint() {
        let mut roster = Roster::default();
        roster.merge(&[
            entry(
                1,
                info("box-a", product_code::LAPTOP, device_caps::OWN_SCREEN | device_caps::STATION, true),
            ),
            entry(2, info("box-a", product_code::LAPTOP, SCREEN_EXT, true)),
            entry(3, info("box-b", product_code::DESKTOP, device_caps::HOST, true)),
        ]);
        assert_eq!(roster.devices.len(), 2);
        let a = roster.get("box-a").unwrap();
        assert_eq!(a.fingerprints, vec![[1; 32], [2; 32]]);
        assert_eq!(a.caps, SCREEN_EXT | device_caps::STATION);
        assert_eq!(a.host_fingerprint, None);
        assert_eq!(roster.get("box-b").unwrap().host_fingerprint, Some([3; 32]));
        // The same list again changes nothing.
        let before = roster.clone();
        roster.merge(&[entry(2, info("box-a", product_code::LAPTOP, SCREEN_EXT, true))]);
        assert_eq!(roster, before);
    }

    #[test]
    fn a_guess_never_replaces_a_certain_record_and_the_own_screen_bit_follows_the_product() {
        let mut roster = Roster::default();
        roster.merge(&[entry(1, info("box-a", product_code::UNKNOWN, device_caps::EXTEND, false))]);
        assert!(!roster.get("box-a").unwrap().sure);
        // The user says it is a laptop.
        assert!(roster.set_product("box-a", product_code::LAPTOP));
        assert!(!roster.set_product("nope", product_code::LAPTOP));
        let r = roster.get("box-a").unwrap();
        assert!(r.sure && r.has_cap(device_caps::OWN_SCREEN) && r.product == product_code::LAPTOP);
        assert_eq!(extenders(&roster).len(), 1);
        // The device reports its guess again: the choice stays.
        roster.merge(&[entry(1, info("box-a", product_code::UNKNOWN, device_caps::EXTEND, false))]);
        let r = roster.get("box-a").unwrap();
        assert!(r.sure && r.product == product_code::LAPTOP && r.has_cap(device_caps::OWN_SCREEN));
        // Changed to a desktop, the own screen goes.
        roster.set_product("box-a", product_code::DESKTOP);
        roster.merge(&[entry(1, info("box-a", product_code::UNKNOWN, device_caps::EXTEND, false))]);
        assert!(!roster.get("box-a").unwrap().has_cap(device_caps::OWN_SCREEN));
        assert!(extenders(&roster).is_empty());
        // A certain report does replace it.
        roster.merge(&[entry(1, info("box-a", product_code::TABLET, SCREEN_EXT, true))]);
        assert_eq!(roster.get("box-a").unwrap().product, product_code::TABLET);
    }

    #[test]
    fn unknown_codes_are_stored_as_other_and_unknown() {
        let mut roster = Roster::default();
        let mut i = info("box-a", 77, 0, true);
        i.os = 99;
        roster.merge(&[entry(1, i)]);
        let r = roster.get("box-a").unwrap();
        assert_eq!((r.os, r.product), (os_code::OTHER, product_code::UNKNOWN));
    }

    #[test]
    fn the_role_lists_come_from_capabilities_not_names() {
        let mut roster = Roster::default();
        roster.merge(&[
            entry(1, info("one", product_code::LAPTOP, SCREEN_EXT | device_caps::HOST, true)),
            entry(2, info("two", product_code::TABLET, SCREEN_EXT, true)),
            entry(3, info("three", product_code::DESKTOP, device_caps::HOST | device_caps::STATION, true)),
            // Extend without an own screen is not an extra screen.
            entry(4, info("four", product_code::DESKTOP, device_caps::EXTEND, true)),
        ]);
        let names = |v: Vec<&DeviceRecord>| v.iter().map(|d| d.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(extenders(&roster)), ["one", "two"]);
        assert_eq!(names(hosts(&roster)), ["one", "three"]);
        assert_eq!(names(stations(&roster)), ["three"]);
    }

    #[test]
    fn a_renamed_device_keeps_its_record_and_takes_the_new_name() {
        let mut roster = Roster::default();
        roster.merge(&[entry(1, info("box-a", product_code::UNKNOWN, device_caps::EXTEND, false))]);
        roster.set_product("box-a", product_code::TABLET);
        roster.merge(&[entry(1, info("box-z", product_code::UNKNOWN, device_caps::EXTEND, false))]);
        assert_eq!(roster.devices.len(), 1);
        let record = roster.get("box-z").expect("renamed");
        assert_eq!((record.product, record.sure), (product_code::TABLET, true));
        assert!(roster.get("box-a").is_none());
    }

    #[test]
    fn the_roster_round_trips_through_json_with_hex_fingerprints() {
        let mut roster = Roster::default();
        roster.merge(&[
            entry(1, info("box-a", product_code::LAPTOP, SCREEN_EXT | device_caps::HOST, true)),
            entry(2, info("box-a", product_code::LAPTOP, SCREEN_EXT, true)),
        ]);
        let json = serde_json::to_string(&roster).unwrap();
        assert!(json.contains(&"01".repeat(32)));
        assert_eq!(serde_json::from_str::<Roster>(&json).unwrap(), roster);
        // A record without `host_fingerprint` (older file) reads fine.
        let text = format!(
            r#"[{{"name":"x","os":3,"product":1,"caps":5,"sure":true,"fingerprints":["{}"]}}]"#,
            "ab".repeat(32)
        );
        assert_eq!(serde_json::from_str::<Roster>(&text).unwrap().devices[0].fingerprints, vec![[0xab; 32]]);
        assert!(serde_json::from_str::<Roster>(&text.replace("abab", "zz")).is_err());
    }

    #[test]
    fn arrangement_serializes_as_documented() {
        let mut arr = Arrangement::new();
        arr.insert(
            "a".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Left },
        );
        arr.insert("b".into(), Screen::default());
        arr.insert(
            "c".into(),
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Stay(X), side: Side::Right },
        );
        let json = serde_json::to_string(&arr).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"a":{{"mode":"extend","place":2,"target":"follow","side":"left"}},"b":{{"mode":"off","place":2,"target":"follow","side":"right"}},"c":{{"mode":"mirror","place":3,"target":{{"stay":"{}"}},"side":"right"}}}}"#,
                "01".repeat(32)
            )
        );
        assert_eq!(serde_json::from_str::<Arrangement>(&json).unwrap(), arr);
        assert_eq!(
            Screen::default(),
            Screen { mode: ScreenMode::Off, place: 2, target: Target::Follow, side: Side::Right }
        );
    }

    #[test]
    fn setup_for_screens_builds_assignments_for_named_screens() {
        let mut arr = Arrangement::new();
        arr.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-b".into(),
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Stay(Y), side: Side::Right },
        );
        arr.insert(
            "box-c".into(),
            Screen { mode: ScreenMode::Off, place: 4, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-e".into(),
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-f".into(),
            Screen { mode: ScreenMode::Extend, place: 4, target: Target::Stay(Y), side: Side::Right },
        );

        assert_eq!(setup_for_screens(&arr, std::iter::empty::<&str>(), X, STAMP), None);

        let s =
            setup_for_screens(&arr, ["box-a", "box-b", "box-c", "box-e", "box-f", "box-missing"], X, STAMP)
                .unwrap();
        assert_eq!((s.issued_ms, s.nonce), (5, 6));
        s.validate().unwrap();
        let got: Vec<_> = s.assignments.iter().map(|a| (a.device.as_str(), a.action)).collect();
        assert_eq!(
            got,
            [
                ("box-a", Extend { host: X, place: 3, follow: true, side: Some(Side::Right) }),
                ("box-b", Mirror { host: Y, follow: false }),
                ("box-c", Desktop),
                ("box-e", Mirror { host: X, follow: true }),
                ("box-f", Extend { host: Y, place: 4, follow: false, side: Some(Side::Right) }),
                ("box-missing", Desktop),
            ]
        );

        // Single-screen setups are valid for every mode and clamp place < 2.
        arr.insert(
            "box-d".into(),
            Screen { mode: ScreenMode::Extend, place: 1, target: Target::Follow, side: Side::Right },
        );
        let clamped = setup_for_screens(&arr, ["box-d"], X, STAMP).unwrap();
        assert_eq!(
            clamped.assignments[0].action,
            Extend { host: X, place: 2, follow: true, side: Some(Side::Right) }
        );
        clamped.validate().unwrap();
        // Duplicates are skipped and the assignment cap is respected.
        let dup = setup_for_screens(&arr, ["box-a", "box-a"], X, STAMP).unwrap();
        assert_eq!(dup.assignments.len(), 1);
    }

    #[test]
    fn follow_setup_includes_only_active_followers_ordered_by_place() {
        let mut arr = Arrangement::new();
        assert_eq!(follow_setup(&arr, X, STAMP), None);
        arr.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-b".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Stay(Y), side: Side::Right },
        );
        arr.insert(
            "box-c".into(),
            Screen { mode: ScreenMode::Off, place: 2, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-d".into(),
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Follow, side: Side::Right },
        );
        let s = follow_setup(&arr, X, STAMP).unwrap();
        s.validate().unwrap();
        let got: Vec<_> = s.assignments.iter().map(|a| (a.device.as_str(), a.action)).collect();
        assert_eq!(
            got,
            [
                ("box-d", Mirror { host: X, follow: true }),
                ("box-a", Extend { host: X, place: 3, follow: true, side: Some(Side::Right) }),
            ]
        );
        arr.remove("box-a");
        arr.remove("box-d");
        assert_eq!(follow_setup(&arr, X, STAMP), None);
    }

    #[test]
    fn view_screens_are_never_sent_by_follow_or_screen_setups() {
        let mut arr = Arrangement::new();
        arr.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::View, place: 2, target: Target::Stay(Y), side: Side::Right },
        );
        // Even a View screen that (by a bad edit) says Follow is left out on a switch.
        arr.insert(
            "box-b".into(),
            Screen { mode: ScreenMode::View, place: 3, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-c".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
        );
        let s = follow_setup(&arr, X, STAMP).unwrap();
        let got: Vec<_> = s.assignments.iter().map(|a| a.device.as_str()).collect();
        assert_eq!(got, ["box-c"]);
        arr.remove("box-c");
        assert_eq!(follow_setup(&arr, X, STAMP), None);
        assert_eq!(setup_for_screens(&arr, ["box-a", "box-b"], X, STAMP), None);
        let s = setup_for_screens(&arr, ["box-a", "box-missing"], X, STAMP).unwrap();
        assert_eq!(s.assignments, vec![Assignment { device: "box-missing".into(), action: Desktop }]);
        // It serializes as "view".
        let json = serde_json::to_string(&arr["box-a"]).unwrap();
        assert!(json.contains(r#""mode":"view""#), "{json}");
    }

    #[test]
    fn a_follow_setup_never_exceeds_the_assignment_limit() {
        let arr: Arrangement = (0..12)
            .map(|i| {
                (
                    format!("d{i:02}"),
                    Screen {
                        mode: ScreenMode::Extend,
                        place: 2 + i as u8,
                        target: Target::Follow,
                        side: Side::Right,
                    },
                )
            })
            .collect();
        let s = follow_setup(&arr, X, STAMP).unwrap();
        assert_eq!(s.assignments.len(), MAX_SETUP_ASSIGNMENTS);
        s.validate().unwrap();
    }

    #[test]
    fn showing_a_host_is_a_view_unless_the_main_station_already_shows_it() {
        let view_none = show_setup("box-a", Y, None, STAMP);
        assert_eq!(
            view_none.assignments,
            vec![Assignment { device: "box-a".into(), action: View { host: Y } }]
        );
        view_none.validate().unwrap();

        let view_other = show_setup("box-a", Y, Some(X), STAMP);
        assert_eq!(
            view_other.assignments,
            vec![Assignment { device: "box-a".into(), action: View { host: Y } }]
        );
        view_other.validate().unwrap();

        let mirror = show_setup("box-a", Y, Some(Y), STAMP);
        assert_eq!(
            mirror.assignments,
            vec![Assignment { device: "box-a".into(), action: Mirror { host: Y, follow: false } }]
        );
        mirror.validate().unwrap();
    }

    fn one(name: &str, action: SetupAction) -> Setup {
        Setup {
            issued_ms: 1,
            nonce: 1,
            label: String::new(),
            assignments: vec![Assignment { device: name.into(), action }],
        }
    }

    #[test]
    fn the_side_travels_with_extend_and_stays_through_other_modes() {
        let left = Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Left };
        let mut arr = Arrangement::from([("box-a".to_string(), left)]);
        // Sent in a pick and on every switch of the primary.
        let picked = setup_for_screens(&arr, ["box-a"], X, STAMP).unwrap();
        assert_eq!(
            picked.assignments[0].action,
            Extend { host: X, place: 3, follow: true, side: Some(Side::Left) }
        );
        let followed = follow_setup(&arr, Y, STAMP).unwrap();
        assert_eq!(
            followed.assignments[0].action,
            Extend { host: Y, place: 3, follow: true, side: Some(Side::Left) }
        );

        // Off, Mirror and View keep the side for the next Extend; Extend sets it.
        update_arrangement(&mut arr, &one("box-a", Desktop));
        assert_eq!((arr["box-a"].mode, arr["box-a"].side), (ScreenMode::Off, Side::Left));
        update_arrangement(&mut arr, &one("box-a", Mirror { host: X, follow: true }));
        assert_eq!(arr["box-a"].side, Side::Left);
        update_arrangement(&mut arr, &one("box-a", View { host: X }));
        assert_eq!(arr["box-a"].side, Side::Left);
        update_arrangement(
            &mut arr,
            &one("box-a", Extend { host: X, place: 2, follow: true, side: Some(Side::Right) }),
        );
        assert_eq!(arr["box-a"].side, Side::Right);
        update_arrangement(
            &mut arr,
            &one("box-new", Extend { host: X, place: 2, follow: true, side: Some(Side::Left) }),
        );
        assert_eq!(arr["box-new"].side, Side::Left);

        // A setup without a side (an older peer, or relayed by an older host) keeps the
        // stored side.
        arr.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::Off, place: 2, target: Target::Follow, side: Side::Left },
        );
        update_arrangement(&mut arr, &one("box-a", Extend { host: X, place: 3, follow: true, side: None }));
        assert_eq!(
            (arr["box-a"].mode, arr["box-a"].place, arr["box-a"].side),
            (ScreenMode::Extend, 3, Side::Left)
        );
        update_arrangement(
            &mut arr,
            &one("box-other", Extend { host: X, place: 2, follow: true, side: None }),
        );
        assert_eq!(arr["box-other"].side, Side::Right);

        // Saved files from before the side read as right.
        let old: Screen = serde_json::from_str(r#"{"mode":"extend","place":2,"target":"follow"}"#).unwrap();
        assert_eq!(old.side, Side::Right);
    }

    #[test]
    fn a_received_setup_updates_the_arrangement() {
        let mut arr = Arrangement::new();
        arr.insert(
            "box-a".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-b".into(),
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Follow, side: Side::Right },
        );
        arr.insert(
            "box-c".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Stay(Y), side: Side::Right },
        );

        // Mirror/Extend with follow=true keeps a follower following (and updates mode/place).
        update_arrangement(&mut arr, &one("box-a", Mirror { host: X, follow: true }));
        assert_eq!(
            arr["box-a"],
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Follow, side: Side::Right }
        );
        update_arrangement(
            &mut arr,
            &one("box-a", Extend { host: X, place: 4, follow: true, side: Some(Side::Right) }),
        );
        assert_eq!(
            arr["box-a"],
            Screen { mode: ScreenMode::Extend, place: 4, target: Target::Follow, side: Side::Right }
        );

        // Mirror/Extend with follow=false makes it stay on that host.
        update_arrangement(
            &mut arr,
            &one("box-b", Extend { host: Y, place: 2, follow: false, side: Some(Side::Right) }),
        );
        assert_eq!(
            arr["box-b"],
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Stay(Y), side: Side::Right }
        );

        // Mirror/Extend with follow=false of the primary moves its stay to the primary.
        update_arrangement(&mut arr, &one("box-c", Mirror { host: X, follow: false }));
        assert_eq!(
            arr["box-c"],
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Stay(X), side: Side::Right }
        );

        // Desktop turns the screen off without losing its place/target.
        update_arrangement(&mut arr, &one("box-a", Desktop));
        assert_eq!(
            arr["box-a"],
            Screen { mode: ScreenMode::Off, place: 4, target: Target::Follow, side: Side::Right }
        );
        // View records "shows Y": its place stays, its target becomes Y.
        update_arrangement(&mut arr, &one("box-c", View { host: Y }));
        assert_eq!(
            arr["box-c"],
            Screen { mode: ScreenMode::View, place: 2, target: Target::Stay(Y), side: Side::Right }
        );
        update_arrangement(&mut arr, &one("box-view", View { host: X }));
        assert_eq!(
            arr["box-view"],
            Screen { mode: ScreenMode::View, place: 2, target: Target::Stay(X), side: Side::Right }
        );

        // A screen not listed before with follow=false is added as Stay.
        update_arrangement(
            &mut arr,
            &one("box-new", Extend { host: X, place: 3, follow: false, side: Some(Side::Right) }),
        );
        assert_eq!(
            arr["box-new"],
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Stay(X), side: Side::Right }
        );
        update_arrangement(&mut arr, &one("box-other", Mirror { host: Y, follow: false }));
        assert_eq!(
            arr["box-other"],
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Stay(Y), side: Side::Right }
        );
    }

    #[test]
    fn setup_from_another_device_sets_follow_or_stay_on_main_station_and_mirrors_on_others() {
        let mut main_arr = Arrangement::new();
        main_arr.insert(
            "laptop".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Stay(Y), side: Side::Right },
        );
        main_arr.insert(
            "tablet".into(),
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right },
        );

        // Another device picks laptop=Follow and tablet=Stay(X), plus a previously-unlisted screen following.
        let from_other = setup(
            10,
            1,
            &[
                ("laptop", Extend { host: X, place: 2, follow: true, side: Some(Side::Right) }),
                ("tablet", Mirror { host: X, follow: false }),
                ("extra", Mirror { host: X, follow: true }),
            ],
        );

        // Main station records Follow for follow=true and Stay for follow=false.
        update_arrangement(&mut main_arr, &from_other);
        assert_eq!(
            main_arr["laptop"],
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Follow, side: Side::Right }
        );
        assert_eq!(
            main_arr["tablet"],
            Screen { mode: ScreenMode::Mirror, place: 3, target: Target::Stay(X), side: Side::Right }
        );
        assert_eq!(
            main_arr["extra"],
            Screen { mode: ScreenMode::Mirror, place: 2, target: Target::Follow, side: Side::Right }
        );

        // Next follow_setup on the main station includes the followers and skips the Stay screen.
        let next = follow_setup(&main_arr, Y, STAMP).unwrap();
        let got: Vec<_> = next.assignments.iter().map(|a| (a.device.as_str(), a.action)).collect();
        assert_eq!(
            got,
            [
                ("extra", Mirror { host: Y, follow: true }),
                ("laptop", Extend { host: Y, place: 2, follow: true, side: Some(Side::Right) }),
            ]
        );

        // Another device records the same arrangement.
        let mut peer_arr = Arrangement::new();
        peer_arr.insert(
            "laptop".into(),
            Screen { mode: ScreenMode::Extend, place: 2, target: Target::Stay(Y), side: Side::Right },
        );
        peer_arr.insert(
            "tablet".into(),
            Screen { mode: ScreenMode::Extend, place: 3, target: Target::Follow, side: Side::Right },
        );
        update_arrangement(&mut peer_arr, &from_other);
        assert_eq!(peer_arr, main_arr);
    }

    #[test]
    fn preferred_virtual_is_reexported_from_setups() {
        let displays = [
            DisplayInfo {
                id: 0,
                name: "main".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: false,
            },
            DisplayInfo {
                id: 16,
                name: "v0".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: true,
            },
            DisplayInfo {
                id: 17,
                name: "v1".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                is_virtual: true,
            },
        ];
        assert_eq!(preferred_virtual(&displays, &[], 2), Some(16));
        assert_eq!(preferred_virtual(&displays, &[], 3), Some(17));
        assert_eq!(preferred_virtual(&displays, &[17], 3), Some(16));
    }

    #[test]
    fn stamps_differ_in_the_nonce() {
        let (a, b) = (Stamp::now(), Stamp::now());
        assert!(a.issued_ms > 1_600_000_000_000);
        assert_ne!(a.nonce, b.nonce);
    }

    fn setup(issued_ms: u64, nonce: u32, assignments: &[(&str, SetupAction)]) -> Setup {
        Setup {
            issued_ms,
            nonce,
            label: "test".into(),
            assignments: assignments
                .iter()
                .map(|(device, action)| Assignment { device: (*device).into(), action: *action })
                .collect(),
        }
    }

    #[test]
    fn a_setup_gives_this_devices_action() {
        let mut r = Receiver::new();
        let s = setup(10, 1, &[("laptop", Desktop), ("tablet", View { host: X })]);
        assert_eq!(r.receive(Some("tablet"), &s), Some(View { host: X }));
    }

    #[test]
    fn duplicates_and_older_setups_are_dropped() {
        let mut r = Receiver::new();
        let first = setup(10, 5, &[("tablet", Desktop)]);
        assert_eq!(r.receive(Some("tablet"), &first), Some(Desktop));
        // The same setup again, as when the PC sends it to every host.
        assert_eq!(r.receive(Some("tablet"), &first), None);
        // Older by time, and older by nonce at the same time.
        assert_eq!(r.receive(Some("tablet"), &setup(9, 99, &[("tablet", Desktop)])), None);
        assert_eq!(r.receive(Some("tablet"), &setup(10, 4, &[("tablet", Desktop)])), None);
        // Newer by nonce at the same time, and newer by time.
        assert_eq!(r.receive(Some("tablet"), &setup(10, 6, &[("tablet", Desktop)])), Some(Desktop));
        assert_eq!(
            r.receive(
                Some("tablet"),
                &setup(
                    11,
                    0,
                    &[("tablet", Extend { host: X, place: 2, follow: true, side: Some(Side::Right) })]
                )
            ),
            Some(Extend { host: X, place: 2, follow: true, side: Some(Side::Right) })
        );
        assert_eq!(
            r.receive(Some("tablet"), &setup(12, 0, &[("tablet", Mirror { host: Y, follow: false })])),
            Some(Mirror { host: Y, follow: false })
        );
    }

    #[test]
    fn a_device_without_a_name_or_an_assignment_does_nothing() {
        let mut r = Receiver::new();
        let s = setup(10, 1, &[("laptop", Desktop)]);
        assert_eq!(r.receive(None, &s), None);
        assert_eq!(r.receive(Some("tablet"), &s), None);
    }

    #[test]
    fn a_newer_setup_for_others_still_drops_a_late_older_one() {
        let mut r = Receiver::new();
        assert_eq!(r.receive(Some("tablet"), &setup(20, 1, &[("laptop", Desktop)])), None);
        // A copy of an older setup that names the tablet arrives late through another host.
        assert_eq!(r.receive(Some("tablet"), &setup(10, 1, &[("tablet", View { host: X })])), None);
    }

    #[test]
    fn a_malformed_setup_is_dropped() {
        let mut r = Receiver::new();
        assert_eq!(r.receive(Some("Tablet"), &setup(10, 1, &[("Tablet", Desktop)])), None);
    }

    #[test]
    fn the_pickers_own_setup_is_dropped_when_it_comes_back() {
        let mut r = Receiver::new();
        let own = setup(10, 1, &[("laptop", Desktop)]);
        r.mark_applied(&own);
        assert_eq!(r.receive(Some("laptop"), &own), None);
        // An older mark does not move the record back.
        r.mark_applied(&setup(5, 1, &[]));
        assert_eq!(r.receive(Some("laptop"), &own), None);
        assert_eq!(r.receive(Some("laptop"), &setup(11, 1, &[("laptop", Desktop)])), Some(Desktop));
    }

    #[test]
    fn accept_tracks_newest_valid_setup_regardless_of_target_device() {
        let mut r = Receiver::new();
        let s1 = setup(10, 1, &[("other", Desktop)]);
        assert!(r.accept(&s1));
        assert!(!r.accept(&s1));
        assert!(!r.accept(&setup(9, 99, &[("other", Desktop)])));
        assert!(!r.accept(&setup(11, 1, &[("BadName", Desktop)])));
        assert!(r.accept(&setup(11, 1, &[("other", Mirror { host: X, follow: false })])));
    }
}
