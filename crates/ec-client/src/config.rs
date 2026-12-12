//! Persisted station configuration. The station's own slot (`local_slot`, 1 unless set)
//! shows the local desktop; the other slots from 1 through 9 can hold hosts.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ec_core::proto::Fingerprint;
use ec_core::proto::input::modifier;
use serde::Deserialize;

/// The CLI and the desktop launcher's read-only view of the saved stations
/// must resolve the same directory without creating an identity or starting a viewer.
pub fn default_dir() -> Result<PathBuf, &'static str> {
    let root = if cfg!(target_os = "macos") {
        env::var_os("HOME").map(|home| Path::new(&home).join("Library/Application Support"))
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(".config")))
    };
    Ok(root
        .filter(|root| root.is_absolute())
        .ok_or("could not locate your configuration directory; pass --state-dir")?
        .join("ecran-comun"))
}

/// The default local slot: the Windows PC is slot 1.
pub const LOCAL: u8 = 1;

/// Single digit slots. Zero belongs to the quick menu.
pub const MAX_SLOT: u8 = 9;
/// One slot always returns to the local desktop.
pub const MAX_HOSTS: u8 = MAX_SLOT - 1;
pub const STATION_SLOTS: std::ops::RangeInclusive<u8> = 1..=MAX_SLOT;
/// Older configurations explicitly saved all four keys when picking a tray preset.
const ORIGINAL_SLOTS: std::ops::RangeInclusive<u8> = 1..=4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hotkey {
    pub modifiers: u8,
    pub vk: u16,
}

impl Hotkey {
    pub fn label(self) -> String {
        let mut label = String::new();
        for (bit, text) in [
            (modifier::CTRL, "Ctrl+"),
            (modifier::SHIFT, "Shift+"),
            (modifier::ALT, "Alt+"),
            (modifier::META, "Win+"),
        ] {
            if self.modifiers & bit != 0 {
                label.push_str(text);
            }
        }
        label.push(char::from(self.vk as u8));
        label
    }
}

impl FromStr for Hotkey {
    type Err = &'static str;

    fn from_str(chord: &str) -> Result<Self, Self::Err> {
        let mut parts = chord.split('+').map(str::trim);
        let key = parts.next_back().unwrap_or_default().as_bytes();
        let &[vk @ (b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z')] = key else {
            return Err("hotkey must end with a letter or digit");
        };
        let mut modifiers = 0;
        for part in parts {
            let bit = match part.to_ascii_lowercase().as_str() {
                "ctrl" => modifier::CTRL,
                "alt" => modifier::ALT,
                "shift" => modifier::SHIFT,
                "win" => modifier::META,
                _ => return Err("unknown hotkey modifier"),
            };
            if modifiers & bit != 0 {
                return Err("duplicate hotkey modifier");
            }
            modifiers |= bit;
        }
        if modifiers & (modifier::CTRL | modifier::ALT | modifier::META) == 0 {
            return Err("hotkey needs Ctrl, Alt or Win");
        }
        Ok(Self { modifiers, vk: u16::from(vk.to_ascii_uppercase()) })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub slot: u8,
    pub name: String,
    pub address: SocketAddr,
    #[serde(deserialize_with = "fingerprint")]
    pub fingerprint: Fingerprint,
    #[serde(default)]
    pub display_id: u8,
}

fn fingerprint<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Fingerprint, D::Error> {
    let value = String::deserialize(d)?;
    let mut fingerprint = [0; 32];
    if value.len() != 64 || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(serde::de::Error::custom("fingerprint must have 64 hex digits"));
    }
    for (index, byte) in fingerprint.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).map_err(serde::de::Error::custom)?;
    }
    Ok(fingerprint)
}

/// The picture size a station asks its hosts for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
pub enum Resolution {
    /// This station's screen size (the laptop: 1920x1080).
    #[default]
    #[serde(rename = "screen")]
    Screen,
    /// Whatever the host's display is.
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
}

/// Video settings, the same on every station.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Video {
    #[serde(default)]
    pub resolution: Resolution,
    /// Bitrate cap in Mbit/s; 0 lets the host choose.
    #[serde(default)]
    pub max_mbps: u32,
    /// Present each picture as soon as it is decoded instead of waiting for the screen's
    /// vertical blank (tearing allowed where the system supports it).
    #[serde(default = "default_present_without_vsync")]
    pub present_without_vsync: bool,
}

fn default_present_without_vsync() -> bool {
    true
}

impl Default for Video {
    fn default() -> Self {
        Self { resolution: Resolution::default(), max_mbps: 0, present_without_vsync: true }
    }
}

impl Video {
    /// The `VideoLimits` for one display, given this station's screen size in pixels.
    pub fn limits(&self, display_id: u8, screen: (u16, u16)) -> ec_core::proto::msg::VideoLimits {
        let (max_width, max_height) = match self.resolution {
            Resolution::Screen => screen,
            Resolution::Native => (0, 0),
            Resolution::P1080 => (1920, 1080),
            Resolution::P720 => (1280, 720),
        };
        ec_core::proto::msg::VideoLimits {
            display_id,
            max_width,
            max_height,
            max_kbps: self.max_mbps.saturating_mul(1000),
        }
    }
}

/// Ready-made switch chords for slots 1 to 9, offered in the tray menus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyScheme {
    CtrlAlt,
    CtrlShift,
    SuperAlt,
}

impl HotkeyScheme {
    pub const ALL: [Self; 3] = [Self::CtrlAlt, Self::CtrlShift, Self::SuperAlt];

    pub fn label(self) -> &'static str {
        match self {
            Self::CtrlAlt => "Ctrl+Alt+1..9",
            Self::CtrlShift => "Ctrl+Shift+1..9",
            Self::SuperAlt => "Super+Alt+1..9",
        }
    }

    pub fn chord(self, slot: u8) -> String {
        let mods = match self {
            Self::CtrlAlt => "Ctrl+Alt",
            Self::CtrlShift => "Ctrl+Shift",
            Self::SuperAlt => "Win+Alt",
        };
        format!("{mods}+{slot}")
    }

    /// The scheme these hotkeys follow, if they follow one.
    pub fn of(hotkeys: &BTreeMap<u8, Hotkey>) -> Option<Self> {
        Self::matching(hotkeys, STATION_SLOTS)
    }

    fn matching(hotkeys: &BTreeMap<u8, Hotkey>, slots: std::ops::RangeInclusive<u8>) -> Option<Self> {
        Self::ALL.into_iter().find(|scheme| {
            slots.clone().all(|slot| hotkeys.get(&slot).copied() == scheme.chord(slot).parse().ok())
        })
    }
}

/// Changes `station.json` in place, keeping every field the change does not touch.
pub fn edit_file(
    path: &std::path::Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<(), String> {
    try_edit_file(path, |object| {
        change(object);
        Ok(())
    })
}

/// Like [`edit_file`], when the change itself can fail and leave the file untouched.
pub fn try_edit_file<T>(
    path: &std::path::Path,
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T, String>,
) -> Result<T, String> {
    // A missing file is an empty configuration.
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "{}".into(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let object = value.as_object_mut().ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let result = change(object)?;
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())? + "\n";
    Config::parse(&text)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(result)
}

/// User overrides for what this device announces about itself (`docs/setups.md` section 1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceOverride {
    /// Overrides the auto-detected device name (`[a-z0-9-]`, 1..=16 bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Overrides an unsure auto-detected product (`product_code::LAPTOP | TABLET | PHONE | DESKTOP`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<u8>,
}

/// The station's audio devices. A device is named by a key: the WASAPI endpoint id on
/// Windows, the device name on Linux. Missing means the system default. A saved device
/// that is gone falls back to the default (and the station logs it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Audio {
    /// Where the active host's sound plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The microphone sent to the host (piece 6), or [`MIC_OFF`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

/// `audio.input` value for "send no microphone".
pub const MIC_OFF: &str = "off";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    hosts: Vec<Host>,
    #[serde(default)]
    hotkeys: BTreeMap<u8, String>,
    #[serde(default = "default_local")]
    local_slot: u8,
    #[serde(default)]
    video: Video,
    #[serde(default)]
    audio: Audio,
    #[serde(default = "default_audio_queue_ms")]
    audio_queue_ms: u32,
    #[serde(default = "default_clipboard")]
    clipboard: bool,
    /// Remembered devices learned from hosts (`docs/setups.md` section 1).
    #[serde(default)]
    devices: crate::setups::Roster,
    /// Placed extra screens arrangement (`docs/setups.md` section 2).
    #[serde(default)]
    screens: crate::setups::Arrangement,
    /// Overrides for this device's own name and product.
    #[serde(default)]
    device: DeviceOverride,
    /// Where an earlier build kept the setting: now `video.present_without_vsync`. Read and
    /// ignored, so such a file still opens and the tray toggle can rewrite it.
    #[serde(default, rename = "present_without_vsync")]
    _legacy_present_without_vsync: Option<serde::de::IgnoredAny>,
}

fn default_local() -> u8 {
    LOCAL
}

fn default_audio_queue_ms() -> u32 {
    20
}

fn default_clipboard() -> bool {
    true
}

/// Allowed `audio_queue_ms` values.
pub const AUDIO_QUEUE_MS: std::ops::RangeInclusive<u32> = 10..=60;

#[derive(Debug)]
pub struct Config {
    pub hosts: BTreeMap<u8, Host>,
    pub hotkeys: BTreeMap<u8, Hotkey>,
    /// This station's own slot: selecting it shows the local desktop.
    pub local_slot: u8,
    pub video: Video,
    pub audio: Audio,
    /// Decoded audio kept waiting for the endpoint, in milliseconds.
    pub audio_queue_ms: u32,
    /// Share the clipboard with the hosts (`"clipboard": false` turns it off).
    pub clipboard: bool,
    pub devices: crate::setups::Roster,
    pub screens: crate::setups::Arrangement,
    pub device: DeviceOverride,
}

impl Config {
    /// Only claim shortcuts that switch to a paired computer or back from one.
    /// A controller for this machine's own extra screens needs no switch keys.
    pub fn switch_bindings(&self) -> Vec<(u8, Hotkey)> {
        if self.hosts.is_empty() {
            return Vec::new();
        }
        self.hotkeys
            .iter()
            .filter(|(slot, _)| **slot == self.local_slot || self.hosts.contains_key(slot))
            .map(|(&slot, &key)| (slot, key))
            .collect()
    }

    pub fn parse(json: &str) -> Result<Self, String> {
        let File {
            hosts,
            mut hotkeys,
            local_slot,
            video,
            audio,
            audio_queue_ms,
            clipboard,
            devices,
            screens,
            device,
            ..
        } = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if !STATION_SLOTS.contains(&local_slot) {
            return Err("local_slot must be from 1 through 9".into());
        }
        if let Some(name) = &device.name
            && !crate::control_api::valid_device_name(name)
        {
            return Err("device.name must be 1 to 16 bytes of a-z, 0-9, -".into());
        }
        if let Some(product) = device.product
            && !crate::control_api::valid_product(product)
        {
            return Err(format!("device.product {product} is not a known product code"));
        }
        for (name, screen) in &screens {
            if !crate::control_api::valid_device_name(name) {
                return Err(format!("screens key {name:?} must be 1 to 16 bytes of a-z, 0-9, -"));
            }
            if screen.place < crate::setups::FIRST_PLACE {
                return Err(format!("screen {name:?} place must be at least {}", crate::setups::FIRST_PLACE));
            }
        }
        let mut by_slot = BTreeMap::new();
        let mut addresses = BTreeSet::new();
        let mut fingerprints = BTreeSet::new();
        for host in hosts {
            if !STATION_SLOTS.contains(&host.slot)
                || host.slot == local_slot
                || host.name.trim().is_empty()
                || host.name.contains('\0')
            {
                return Err(format!("host needs a name and a slot from 1 through 9 other than {local_slot}"));
            }
            if !ec_core::transport::allowed_peer(host.address.ip()) || host.address.port() == 0 {
                return Err(format!(
                    "{} needs a private (LAN), Tailscale or loopback socket address with a port",
                    host.name
                ));
            }
            if !addresses.insert(host.address) || !fingerprints.insert(host.fingerprint) {
                return Err("duplicate host address or fingerprint".into());
            }
            if by_slot.insert(host.slot, host).is_some() {
                return Err("duplicate host slot".into());
            }
        }
        if !AUDIO_QUEUE_MS.contains(&audio_queue_ms) {
            return Err(format!(
                "audio_queue_ms must be from {} through {}",
                AUDIO_QUEUE_MS.start(),
                AUDIO_QUEUE_MS.end()
            ));
        }
        // Preserve the original collision checks and the exact keys the user chose.
        for slot in ORIGINAL_SLOTS {
            hotkeys.entry(slot).or_insert_with(|| format!("Ctrl+Alt+{slot}"));
        }
        let mut chords = BTreeSet::new();
        let mut hotkeys: BTreeMap<u8, Hotkey> = hotkeys
            .into_iter()
            .map(|(slot, chord)| {
                if !STATION_SLOTS.contains(&slot) {
                    return Err(format!("invalid hotkey slot {slot}"));
                }
                let key = chord.parse().map_err(|e| format!("hotkey {slot}: {e}"))?;
                if !chords.insert(key) {
                    return Err(format!("duplicate hotkey for slot {slot}"));
                }
                Ok((slot, key))
            })
            .collect::<Result<_, _>>()?;
        // Carry the four-key tray presets forward. A custom binding such as slot 1
        // using Ctrl+Alt+5 owns that key. Do not steal it or register an unexpected
        // replacement for slot 5. The computer remains selectable from the desk.
        let scheme = HotkeyScheme::matching(&hotkeys, ORIGINAL_SLOTS).unwrap_or(HotkeyScheme::CtrlAlt);
        for slot in STATION_SLOTS {
            if let std::collections::btree_map::Entry::Vacant(entry) = hotkeys.entry(slot) {
                let key = scheme.chord(slot).parse().expect("single digit preset");
                if chords.insert(key) {
                    entry.insert(key);
                } else if slot == local_slot {
                    return Err(format!(
                        "Choose a shortcut for local slot {slot} in station.json. Its default is in use."
                    ));
                }
            }
        }
        Ok(Self {
            hosts: by_slot,
            hotkeys,
            local_slot,
            video,
            audio,
            audio_queue_ms,
            clipboard,
            devices,
            screens,
            device,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_and_fills_default_hotkeys() {
        let config = Config::parse(
            r#"{
            "hosts": [{"name":"Mac","slot":2,"address":"100.64.1.2:48620",
             "fingerprint":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}],
            "hotkeys":{"2":"Ctrl+Alt+M"}
        }"#,
        )
        .unwrap();
        assert_eq!(config.hosts[&2].fingerprint, [255; 32]);
        assert_eq!(config.hotkeys[&1], "Ctrl+Alt+1".parse().unwrap());
        assert_eq!(config.hotkeys[&2].vk, u16::from(b'M'));
        assert_eq!(config.switch_bindings(), vec![(1, config.hotkeys[&1]), (2, config.hotkeys[&2])]);
    }

    #[test]
    fn a_local_controller_does_not_claim_any_slots() {
        let config = Config::parse(r#"{"local_slot":4,"hosts":[]}"#).unwrap();
        assert!(config.switch_bindings().is_empty());
        assert!(crate::own_host::wanted(&config, [1; 32]));
    }

    #[test]
    fn local_slot_defaults_to_one_and_frees_slot_one_for_a_host() {
        let host = |slot| {
            format!(
                r#"{{"hosts":[{{"name":"PC","slot":{slot},"address":"100.64.1.3:47900",
                "fingerprint":"{}"}}],"local_slot":4}}"#,
                "ab".repeat(32)
            )
        };
        assert_eq!(Config::parse("{}").unwrap().local_slot, 1);
        let config = Config::parse(&host(1)).unwrap();
        assert_eq!((config.local_slot, config.hosts[&1].name.as_str()), (4, "PC"));
        assert!(Config::parse(&host(4)).is_err());
        assert!(Config::parse(r#"{"local_slot":9}"#).is_ok());
        assert!(Config::parse(r#"{"local_slot":10}"#).is_err());
        assert!(Config::parse(&host(10)).is_err());
    }

    #[test]
    fn video_settings_turn_into_limits() {
        let config = Config::parse("{}").unwrap();
        assert_eq!(config.video, Video::default());
        let limits = config.video.limits(0, (1920, 1080));
        assert_eq!((limits.max_width, limits.max_height, limits.max_kbps), (1920, 1080, 0));
        let config = Config::parse(r#"{"video":{"resolution":"720p","max_mbps":10}}"#).unwrap();
        let limits = config.video.limits(2, (2560, 1440));
        assert_eq!(
            (limits.display_id, limits.max_width, limits.max_height, limits.max_kbps),
            (2, 1280, 720, 10_000)
        );
        let native = Config::parse(r#"{"video":{"resolution":"native"}}"#).unwrap().video.limits(0, (1, 1));
        assert_eq!((native.max_width, native.max_height), (0, 0));
        assert!(Config::parse(r#"{"video":{"resolution":"4k"}}"#).is_err());
    }

    #[test]
    fn hotkey_schemes_round_trip_and_edits_keep_other_fields() {
        let config = Config::parse("{}").unwrap();
        assert_eq!(HotkeyScheme::of(&config.hotkeys), Some(HotkeyScheme::CtrlAlt));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("station.json");
        std::fs::write(&path, r#"{"local_slot":4,"hosts":[],"hotkeys":{}}"#).unwrap();
        edit_file(&path, |o| {
            let keys: serde_json::Map<_, _> =
                (1..=4).map(|s| (s.to_string(), HotkeyScheme::SuperAlt.chord(s).into())).collect();
            o.insert("hotkeys".into(), keys.into());
            o.insert("video".into(), serde_json::json!({"resolution": "1080p", "max_mbps": 20}));
        })
        .unwrap();
        let config = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(config.local_slot, 4);
        assert_eq!(HotkeyScheme::of(&config.hotkeys), Some(HotkeyScheme::SuperAlt));
        assert_eq!(
            config.video,
            Video { resolution: Resolution::P1080, max_mbps: 20, present_without_vsync: true }
        );
        // An edit that would make the file invalid is refused and the file is left alone.
        assert!(
            edit_file(&path, |o| {
                o.insert("local_slot".into(), 10.into());
            })
            .is_err()
        );
        assert_eq!(Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap().local_slot, 4);
    }

    #[test]
    fn new_settings_default_and_old_files_stay_valid() {
        let config = Config::parse("{}").unwrap();
        assert!(config.video.present_without_vsync);
        assert_eq!(config.audio_queue_ms, 20);
        assert!(config.clipboard);
        assert!(!Config::parse(r#"{"clipboard": false}"#).unwrap().clipboard);
        // Old files with a video section but no vsync setting keep the default.
        assert!(Config::parse(r#"{"video":{"resolution":"720p"}}"#).unwrap().video.present_without_vsync);
        let config =
            Config::parse(r#"{"video":{"present_without_vsync":false},"audio_queue_ms":10}"#).unwrap();
        assert!(!config.video.present_without_vsync);
        assert_eq!(config.audio_queue_ms, 10);
        // A file from the build that kept the setting at the top level still opens.
        assert!(Config::parse(r#"{"present_without_vsync":false}"#).unwrap().video.present_without_vsync);
        for bad in [5, 9, 61] {
            assert!(Config::parse(&format!(r#"{{"audio_queue_ms":{bad}}}"#)).is_err());
        }
    }

    #[test]
    fn editing_a_missing_file_starts_from_an_empty_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("station.json");
        edit_file(&path, |o| crate::settings::set_present_without_vsync(o, false)).unwrap();
        let config = Config::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!config.video.present_without_vsync);
        assert_eq!(config.local_slot, 1);
    }

    #[test]
    fn old_tray_presets_extend_to_nine_without_registering_unused_slots() {
        for preset in HotkeyScheme::ALL {
            let keys: BTreeMap<_, _> = ORIGINAL_SLOTS.map(|s| (s, preset.chord(s))).collect();
            let config = Config::parse(&serde_json::json!({
                "local_slot": 4,
                "hotkeys": keys,
                "hosts": [{"slot":9, "name":"desk", "address":"127.0.0.1:47900", "fingerprint":"aa".repeat(32)}]
            }).to_string()).unwrap();
            assert_eq!(HotkeyScheme::of(&config.hotkeys), Some(preset));
            let expected = [4, 9].map(|s| (s, preset.chord(s).parse().unwrap()));
            assert_eq!(config.switch_bindings(), expected);
        }
    }

    #[test]
    fn custom_high_digits_remain_assigned_to_their_original_computers() {
        for digit in 5..=9 {
            let shortcut = format!("Ctrl+Alt+{digit}");
            let json = serde_json::json!({
                "local_slot":4, "hotkeys":{"1":shortcut, "2":"Ctrl+Shift+Q"},
                "hosts":[{"slot":1,"name":"old","address":"127.0.0.1:47900","fingerprint":"ab".repeat(32)},
                         {"slot":digit,"name":"new","address":"127.0.0.1:47901","fingerprint":"cd".repeat(32)}]
            });
            let config = Config::parse(&json.to_string()).unwrap();
            assert_eq!(config.hotkeys[&1].label(), shortcut);
            assert_eq!(config.hotkeys[&2].label(), "Ctrl+Shift+Q");
            assert!(!config.hotkeys.contains_key(&digit));
            assert_eq!(config.switch_bindings().len(), 2);
        }
        assert!(Config::parse(r#"{"local_slot":8,"hotkeys":{"1":"Alt+Ctrl+8"}}"#).is_err());
        assert!(Config::parse(r#"{"hotkeys":{"1":"Ctrl+Alt+9", "9":"Alt+Ctrl+9"}}"#).is_err());
        assert!(Config::parse(r#"{"hotkeys":{"10":"Ctrl+Alt+Q"}}"#).is_err());
    }

    #[test]
    fn rejects_collisions_with_default_hotkeys() {
        assert!(Config::parse(r#"{"hotkeys":{"2":"ALT + ctrl + 1"}}"#).is_err());
    }

    #[test]
    fn hotkeys_parse_modifiers_in_any_order() {
        assert_eq!(
            "alt + CTRL + m".parse(),
            Ok(Hotkey { modifiers: modifier::CTRL | modifier::ALT, vk: 77 })
        );
        for invalid in ["m", "Ctrl+Ctrl+M", "Ctrl+", "Ctrl+猫", "Shift+M"] {
            assert!(invalid.parse::<Hotkey>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_setups_fields_and_rejects_invalid_device_overrides() {
        let fp = "ab".repeat(32);
        let json = format!(
            r#"{{
                "devices": [{{"name":"box-a","os":3,"product":1,"caps":5,"sure":true,"fingerprints":["{fp}"]}}],
                "screens": {{"box-a":{{"mode":"extend","place":2,"target":"follow"}}}},
                "device": {{"name":"my-pc","product":4}}
            }}"#
        );
        let config = Config::parse(&json).unwrap();
        assert_eq!(config.devices.devices.len(), 1);
        assert_eq!(config.screens["box-a"].mode, crate::setups::ScreenMode::Extend);
        assert_eq!(config.device.name.as_deref(), Some("my-pc"));
        assert_eq!(config.device.product, Some(4));

        assert!(Config::parse(r#"{"device":{"name":"BadName"}}"#).is_err());
        assert!(Config::parse(r#"{"device":{"product":0}}"#).is_err());
        assert!(Config::parse(r#"{"device":{"product":99}}"#).is_err());
        assert!(
            Config::parse(r#"{"screens":{"box-a":{"mode":"extend","place":1,"target":"follow"}}}"#).is_err()
        );
        assert!(Config::parse(r#"{"screens":{"Bad":{"mode":"off","place":2,"target":"follow"}}}"#).is_err());
    }
}
