//! What this device says about itself in setups (`docs/setups.md` section 1): name, OS,
//! product and whether the guess is certain. The mapping functions are pure and run on every
//! OS; only the readers of chassis, battery and model differ per target.

use ec_proto::msg::{DeviceInfo, MAX_SETUP_DEVICE, device_caps, os_code, product_code};

/// The OS this binary is built for.
pub const OS: u8 = if cfg!(target_os = "macos") {
    os_code::MACOS
} else if cfg!(target_os = "android") {
    os_code::ANDROID
} else if cfg!(target_os = "ios") {
    os_code::IOS
} else if cfg!(target_os = "linux") {
    os_code::LINUX
} else {
    os_code::OTHER
};

/// A name used when the machine name has no usable character.
pub const FALLBACK_NAME: &str = "device";

/// The machine's name: `HOSTNAME`, then the `hostname` command. Not
/// sanitized; `sanitize_name` makes it a device name.
pub fn machine_name() -> Option<String> {
    std::env::var("HOSTNAME").ok().filter(|name| !name.trim().is_empty()).or_else(|| {
        let output = std::process::Command::new("hostname").output().ok()?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && !name.is_empty()).then_some(name)
    })
}

/// A device name from a machine name: the part before the first dot, lowercased, every
/// other character turned into `-`, repeated and edge dashes dropped, at most 16 bytes.
/// `FALLBACK_NAME` when nothing is left.
pub fn sanitize_name(raw: &str) -> String {
    let host = raw.trim().split('.').next().unwrap_or("");
    let mut out = String::new();
    for c in host.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    out.truncate(MAX_SETUP_DEVICE);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { FALLBACK_NAME.to_string() } else { out }
}

/// The product for an SMBIOS chassis type number, and whether it is certain.
pub fn product_from_chassis(chassis_type: u32) -> (u8, bool) {
    match chassis_type {
        8 | 9 | 10 | 14 | 31 | 32 => (product_code::LAPTOP, true),
        30 => (product_code::TABLET, true),
        3 | 4 | 5 | 6 | 7 | 13 | 15 | 16 | 17 | 24 | 35 | 36 => (product_code::DESKTOP, true),
        _ => (product_code::UNKNOWN, false),
    }
}

/// The product for a macOS `hw.model` identifier, and whether it is certain. Newer Macs
/// use `Mac<n>,<m>` for laptops and desktops alike, so those are a guess.
pub fn product_from_mac_model(model: &str) -> (u8, bool) {
    let model = model.trim();
    if model.starts_with("MacBook") {
        (product_code::LAPTOP, true)
    } else if ["Macmini", "MacPro", "iMac"].iter().any(|p| model.starts_with(p)) {
        (product_code::DESKTOP, true)
    } else {
        (product_code::UNKNOWN, false)
    }
}

/// Whether a product has a screen of its own.
pub fn has_own_screen(product: u8) -> bool {
    matches!(product, product_code::LAPTOP | product_code::TABLET | product_code::PHONE)
}

/// `run_caps` (what this binary can be: `device_caps::HOST`, `EXTEND`, `STATION`) plus
/// `OWN_SCREEN` for a laptop, tablet or phone.
pub fn caps_for(product: u8, run_caps: u8) -> u8 {
    let own = if has_own_screen(product) { device_caps::OWN_SCREEN } else { 0 };
    run_caps | own
}

/// Builds the description from its parts.
pub fn describe(machine_name: &str, product: (u8, bool), run_caps: u8) -> DeviceInfo {
    DeviceInfo {
        name: sanitize_name(machine_name),
        os: OS,
        product: product.0,
        caps: caps_for(product.0, run_caps),
        sure: product.1,
    }
}

/// The product of this machine, read from the system.
pub fn detect_product() -> (u8, bool) {
    detect_product_impl()
}

/// This device's description: name from `machine_name()`, product from the system.
/// `run_caps` is what the binary runs (`HOST`, `EXTEND`, `STATION` bits).
pub fn detect(run_caps: u8) -> DeviceInfo {
    describe(&machine_name().unwrap_or_default(), detect_product(), run_caps)
}

#[cfg(target_os = "linux")]
fn detect_product_impl() -> (u8, bool) {
    std::fs::read_to_string("/sys/class/dmi/id/chassis_type")
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .map_or((product_code::UNKNOWN, false), product_from_chassis)
}

#[cfg(target_os = "macos")]
fn detect_product_impl() -> (u8, bool) {
    std::process::Command::new("sysctl")
        .args(["-n", "hw.model"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map_or((product_code::UNKNOWN, false), |output| {
            product_from_mac_model(&String::from_utf8_lossy(&output.stdout))
        })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_product_impl() -> (u8, bool) {
    (product_code::UNKNOWN, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercase_dashed_and_at_most_16_bytes() {
        assert_eq!(sanitize_name("Box-A.local"), "box-a");
        assert_eq!(sanitize_name("  My Laptop_2 "), "my-laptop-2");
        assert_eq!(sanitize_name("A very long machine name indeed"), "a-very-long-mach");
        assert_eq!(sanitize_name("abc-def-ghi-jkl-"), "abc-def-ghi-jkl");
        assert_eq!(sanitize_name("--x--"), "x");
        assert_eq!(sanitize_name("Țară"), "ar");
        assert_eq!(sanitize_name(""), FALLBACK_NAME);
        assert_eq!(sanitize_name("---"), FALLBACK_NAME);
        assert_eq!(sanitize_name(".local"), FALLBACK_NAME);
    }

    #[test]
    fn every_sanitized_name_is_a_valid_device_name() {
        for raw in ["Box-A.local", "ÀÉ ÎÔ", "a".repeat(40).as_str(), "x y z", "", "-", "日本語"] {
            let info = describe(raw, (product_code::UNKNOWN, false), 0);
            info.validate().unwrap_or_else(|e| panic!("{raw:?}: {e}"));
        }
    }

    #[test]
    fn chassis_types_map_to_products() {
        for n in [8, 9, 10, 14, 31, 32] {
            assert_eq!(product_from_chassis(n), (product_code::LAPTOP, true), "{n}");
        }
        assert_eq!(product_from_chassis(30), (product_code::TABLET, true));
        for n in [3, 4, 5, 6, 7, 13, 15, 16, 17, 24, 35, 36] {
            assert_eq!(product_from_chassis(n), (product_code::DESKTOP, true), "{n}");
        }
        for n in [0, 1, 2, 11, 12, 33, 99, u32::MAX] {
            assert_eq!(product_from_chassis(n), (product_code::UNKNOWN, false), "{n}");
        }
    }

    #[test]
    fn mac_models_map_to_products() {
        assert_eq!(product_from_mac_model("MacBookPro18,3\n"), (product_code::LAPTOP, true));
        assert_eq!(product_from_mac_model("MacBookAir10,1"), (product_code::LAPTOP, true));
        assert_eq!(product_from_mac_model("Macmini9,1"), (product_code::DESKTOP, true));
        assert_eq!(product_from_mac_model("MacPro7,1"), (product_code::DESKTOP, true));
        assert_eq!(product_from_mac_model("iMac21,1"), (product_code::DESKTOP, true));
        // The new naming does not say which it is.
        assert_eq!(product_from_mac_model("Mac14,2"), (product_code::UNKNOWN, false));
        assert_eq!(product_from_mac_model(""), (product_code::UNKNOWN, false));
    }

    #[test]
    fn own_screen_follows_the_product_and_run_caps_are_kept() {
        let run = device_caps::HOST | device_caps::STATION;
        assert_eq!(caps_for(product_code::DESKTOP, run), run);
        assert_eq!(caps_for(product_code::UNKNOWN, run), run);
        for p in [product_code::LAPTOP, product_code::TABLET, product_code::PHONE] {
            assert_eq!(
                caps_for(p, run | device_caps::EXTEND),
                run | device_caps::EXTEND | device_caps::OWN_SCREEN
            );
        }
    }

    #[test]
    fn describe_fills_every_field() {
        let info = describe("Box-B", (product_code::LAPTOP, false), device_caps::EXTEND);
        assert_eq!(info.name, "box-b");
        assert_eq!(info.os, OS);
        assert_eq!(info.product, product_code::LAPTOP);
        assert_eq!(info.caps, device_caps::EXTEND | device_caps::OWN_SCREEN);
        assert!(!info.sure);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn detect_gives_a_valid_description_on_this_machine() {
        let info = detect(device_caps::HOST);
        info.validate().unwrap();
        assert_eq!(info.os, os_code::LINUX);
    }
}
