//! The settings both stations offer in their tray menus, and how each choice changes
//! `station.json` (through [`crate::config::edit_file`]).

use serde_json::{Map, Value};

use crate::config::{Config, HotkeyScheme, MIC_OFF, Resolution};

pub const RESOLUTIONS: [(Resolution, &str); 4] = [
    (Resolution::Screen, "This screen's size"),
    (Resolution::Native, "Host's own size"),
    (Resolution::P1080, "1080p"),
    (Resolution::P720, "720p"),
];

/// Bitrate caps in Mbit/s; 0 lets the host decide.
pub const BITRATES: [u32; 6] = [0, 50, 30, 20, 10, 5];

pub fn bitrate_label(mbps: u32) -> String {
    if mbps == 0 { "Host decides".into() } else { format!("At most {mbps} Mbit/s") }
}

pub fn set_resolution(file: &mut Map<String, Value>, resolution: Resolution) {
    video(file).insert("resolution".into(), serde_json::to_value(resolution).expect("resolution"));
}

pub fn set_max_mbps(file: &mut Map<String, Value>, mbps: u32) {
    video(file).insert("max_mbps".into(), mbps.into());
}

pub fn set_present_without_vsync(file: &mut Map<String, Value>, on: bool) {
    video(file).insert("present_without_vsync".into(), on.into());
}

pub fn set_hotkeys(file: &mut Map<String, Value>, scheme: HotkeyScheme) {
    let keys: Map<String, Value> =
        crate::config::STATION_SLOTS.map(|s| (s.to_string(), scheme.chord(s).into())).collect();
    file.insert("hotkeys".into(), keys.into());
}

pub fn set_devices(file: &mut Map<String, Value>, roster: &crate::setups::Roster) {
    file.insert("devices".into(), serde_json::to_value(roster).expect("roster"));
}

pub fn set_screens(file: &mut Map<String, Value>, screens: &crate::setups::Arrangement) {
    file.insert("screens".into(), serde_json::to_value(screens).expect("screens"));
}

pub fn set_device_name(file: &mut Map<String, Value>, name: &str) {
    device(file).insert("name".into(), name.into());
}

pub fn set_device_product(file: &mut Map<String, Value>, product: u8) {
    device(file).insert("product".into(), product.into());
}

fn device(file: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let device = file.entry("device").or_insert_with(|| Value::Object(Map::new()));
    if !device.is_object() {
        *device = Value::Object(Map::new());
    }
    device.as_object_mut().expect("object")
}

fn video(file: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let video = file.entry("video").or_insert_with(|| Value::Object(Map::new()));
    if !video.is_object() {
        *video = Value::Object(Map::new());
    }
    video.as_object_mut().expect("object")
}

/// The audio devices a menu offers: (key, name) pairs, the key being what `station.json`
/// stores (see [`crate::config::Audio`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Devices {
    pub outputs: Vec<(String, String)>,
    pub inputs: Vec<(String, String)>,
}

pub const DEFAULT_DEVICE: &str = "System default";
pub const MIC_TITLE: &str = "Microphone (soon)";

/// The output choices: the default, then each device. Index 0 is the default.
pub fn output_options(devices: &Devices) -> Vec<String> {
    std::iter::once(DEFAULT_DEVICE.to_owned()).chain(devices.outputs.iter().map(|(_, n)| n.clone())).collect()
}

/// The microphone choices: the default, off, then each device.
pub fn input_options(devices: &Devices) -> Vec<String> {
    [DEFAULT_DEVICE.to_owned(), "Off".to_owned()]
        .into_iter()
        .chain(devices.inputs.iter().map(|(_, n)| n.clone()))
        .collect()
}

/// The selected output option (`None` when the saved device is not in the list).
pub fn output_selected(config: &Config, devices: &Devices) -> Option<usize> {
    match &config.audio.output {
        None => Some(0),
        Some(key) => devices.outputs.iter().position(|(k, _)| k == key).map(|i| i + 1),
    }
}

pub fn input_selected(config: &Config, devices: &Devices) -> Option<usize> {
    match config.audio.input.as_deref() {
        None => Some(0),
        Some(MIC_OFF) => Some(1),
        Some(key) => devices.inputs.iter().position(|(k, _)| k == key).map(|i| i + 2),
    }
}

pub fn set_output(file: &mut Map<String, Value>, key: Option<String>) {
    audio(file, "output", key);
}

pub fn set_input(file: &mut Map<String, Value>, key: Option<String>) {
    audio(file, "input", key);
}

fn audio(file: &mut Map<String, Value>, field: &str, key: Option<String>) {
    let audio = file.entry("audio").or_insert_with(|| Value::Object(Map::new()));
    if !audio.is_object() {
        *audio = Value::Object(Map::new());
    }
    let audio = audio.as_object_mut().expect("object");
    match key {
        Some(key) => audio.insert(field.into(), key.into()),
        None => audio.remove(field),
    };
}

/// Group numbers in [`groups`].
pub const GROUP_OUTPUT: u8 = 3;
pub const GROUP_INPUT: u8 = 4;

/// The settings submenus for a menu that shows groups of exclusive choices (the Windows
/// tray): title, options and the selected option.
pub fn groups(config: &Config, devices: &Devices) -> Vec<(&'static str, Vec<String>, Option<usize>)> {
    vec![
        (
            "Resolution",
            RESOLUTIONS.iter().map(|(_, label)| (*label).into()).collect(),
            RESOLUTIONS.iter().position(|(r, _)| *r == config.video.resolution),
        ),
        (
            "Bitrate",
            BITRATES.iter().map(|b| bitrate_label(*b)).collect(),
            BITRATES.iter().position(|b| *b == config.video.max_mbps),
        ),
        (
            "Switch shortcuts",
            HotkeyScheme::ALL.iter().map(|h| h.label().into()).collect(),
            HotkeyScheme::of(&config.hotkeys).and_then(|h| HotkeyScheme::ALL.iter().position(|x| *x == h)),
        ),
        ("Audio output", output_options(devices), output_selected(config, devices)),
        (MIC_TITLE, input_options(devices), input_selected(config, devices)),
    ]
}

/// One change to the contents of `station.json`.
pub type Change = Box<dyn FnOnce(&mut Map<String, Value>)>;

/// The change for option `index` of group `group` in [`groups`], if both exist. Audio
/// changes ([`GROUP_OUTPUT`], [`GROUP_INPUT`]) apply live; the others need a reconnect.
pub fn change(group: u8, index: u8, devices: &Devices) -> Option<Change> {
    let index = usize::from(index);
    Some(match group {
        0 => {
            let (r, _) = *RESOLUTIONS.get(index)?;
            Box::new(move |f| set_resolution(f, r))
        }
        1 => {
            let b = *BITRATES.get(index)?;
            Box::new(move |f| set_max_mbps(f, b))
        }
        2 => {
            let h = *HotkeyScheme::ALL.get(index)?;
            Box::new(move |f| set_hotkeys(f, h))
        }
        GROUP_OUTPUT => {
            let key = match index {
                0 => None,
                i => Some(devices.outputs.get(i - 1)?.0.clone()),
            };
            Box::new(move |f| set_output(f, key))
        }
        GROUP_INPUT => {
            let key = match index {
                0 => None,
                1 => Some(MIC_OFF.to_owned()),
                i => Some(devices.inputs.get(i - 2)?.0.clone()),
            };
            Box::new(move |f| set_input(f, key))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_choices_change_the_file() {
        let mut file = serde_json::json!({"local_slot": 1, "video": "broken"}).as_object().unwrap().clone();
        let devices = Devices {
            outputs: vec![("{id-a}".into(), "Speakers".into()), ("{id-b}".into(), "Headset".into())],
            inputs: vec![("{mic}".into(), "Headset mic".into())],
        };
        change(0, 2, &devices).unwrap()(&mut file);
        change(1, 4, &devices).unwrap()(&mut file);
        change(2, 1, &devices).unwrap()(&mut file);
        change(GROUP_OUTPUT, 2, &devices).unwrap()(&mut file);
        change(GROUP_INPUT, 1, &devices).unwrap()(&mut file);
        assert!(change(0, 9, &devices).is_none() && change(GROUP_OUTPUT, 3, &devices).is_none());
        assert!(change(5, 0, &devices).is_none());
        let config = Config::parse(&Value::Object(file).to_string()).unwrap();
        assert_eq!((config.video.resolution, config.video.max_mbps), (Resolution::P1080, 10));
        assert_eq!(HotkeyScheme::of(&config.hotkeys), Some(HotkeyScheme::CtrlShift));
        assert_eq!(config.audio.output.as_deref(), Some("{id-b}"));
        assert_eq!(config.audio.input.as_deref(), Some(crate::config::MIC_OFF));
        let groups = groups(&config, &devices);
        assert_eq!(
            groups.iter().map(|g| g.2).collect::<Vec<_>>(),
            [Some(2), Some(4), Some(1), Some(2), Some(1)]
        );
        // A saved device that is gone selects nothing; "System default" clears the field.
        let gone = Devices::default();
        assert_eq!(output_selected(&config, &gone), None);
        let mut file = serde_json::json!({"audio": {"output": "{id-b}"}}).as_object().unwrap().clone();
        change(GROUP_OUTPUT, 0, &gone).unwrap()(&mut file);
        assert_eq!(
            Config::parse(&Value::Object(file).to_string()).unwrap().audio,
            crate::config::Audio::default()
        );
    }

    #[test]
    fn presenting_without_vsync_is_on_until_the_file_says_otherwise() {
        let mut file = serde_json::Map::new();
        assert!(Config::parse(&Value::Object(file.clone()).to_string()).unwrap().video.present_without_vsync);
        set_present_without_vsync(&mut file, false);
        let config = Config::parse(&Value::Object(file.clone()).to_string()).unwrap();
        assert!(!config.video.present_without_vsync);
        set_present_without_vsync(&mut file, true);
        assert!(Config::parse(&Value::Object(file).to_string()).unwrap().video.present_without_vsync);
    }

    #[test]
    fn setups_helpers_write_valid_station_json_fields() {
        let mut file = serde_json::Map::new();
        let mut roster = crate::setups::Roster::default();
        roster.merge(&[ec_core::proto::msg::DeviceEntry {
            fingerprint: [0x11; 32],
            info: ec_core::proto::msg::DeviceInfo {
                name: "box-a".into(),
                os: ec_core::proto::msg::os_code::LINUX,
                product: ec_core::proto::msg::product_code::LAPTOP,
                caps: ec_core::proto::msg::device_caps::OWN_SCREEN | ec_core::proto::msg::device_caps::EXTEND,
                sure: true,
            },
        }]);
        let mut screens = crate::setups::Arrangement::new();
        screens.insert(
            "box-a".into(),
            crate::setups::Screen {
                mode: crate::setups::ScreenMode::Extend,
                place: 2,
                target: crate::setups::Target::Follow,
                side: crate::setups::Side::Left,
            },
        );
        set_devices(&mut file, &roster);
        set_screens(&mut file, &screens);
        set_device_name(&mut file, "my-station");
        set_device_product(&mut file, ec_core::proto::msg::product_code::DESKTOP);
        let config = Config::parse(&Value::Object(file).to_string()).unwrap();
        assert_eq!(config.devices, roster);
        assert_eq!(config.screens, screens);
        assert_eq!(config.device.name.as_deref(), Some("my-station"));
        assert_eq!(config.device.product, Some(ec_core::proto::msg::product_code::DESKTOP));
    }
}
