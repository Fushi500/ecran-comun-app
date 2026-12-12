//! Windows virtual-key codes to macOS key codes, and the modifier flag bits.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/input.cpp (`kKeyCodesMap`, `modifier_flags_for_key`)
//!   commit cf52f4b6f33cc9d143f0f6bb67c9891fe3563e54 (the parent of 687e12d0, which
//!          replaced this code with libvirtualhid; the key table is gone from
//!          433c876056c36f762428921a8b0a7760afe3911f)
//! Differences from Sunshine: `VK_BACKTAB` (0x0A) is unmapped (Sunshine's 0x21E4 is
//! not a key code), and the table is a `match` with the numeric `kVK_*` values from
//! Carbon's `Events.h`. Where Sunshine lists a Windows code twice (0x15, 0x19) the
//! first entry wins, as in its binary search.

/// macOS virtual key codes (`kVK_*` in Carbon `Events.h`) used by the table.
pub mod kvk {
    pub const ANSI_A: u16 = 0x00;
    pub const ANSI_S: u16 = 0x01;
    pub const ANSI_D: u16 = 0x02;
    pub const ANSI_F: u16 = 0x03;
    pub const ANSI_H: u16 = 0x04;
    pub const ANSI_G: u16 = 0x05;
    pub const ANSI_Z: u16 = 0x06;
    pub const ANSI_X: u16 = 0x07;
    pub const ANSI_C: u16 = 0x08;
    pub const ANSI_V: u16 = 0x09;
    pub const ANSI_B: u16 = 0x0B;
    pub const ANSI_Q: u16 = 0x0C;
    pub const ANSI_W: u16 = 0x0D;
    pub const ANSI_E: u16 = 0x0E;
    pub const ANSI_R: u16 = 0x0F;
    pub const ANSI_Y: u16 = 0x10;
    pub const ANSI_T: u16 = 0x11;
    pub const ANSI_1: u16 = 0x12;
    pub const ANSI_2: u16 = 0x13;
    pub const ANSI_3: u16 = 0x14;
    pub const ANSI_4: u16 = 0x15;
    pub const ANSI_6: u16 = 0x16;
    pub const ANSI_5: u16 = 0x17;
    pub const ANSI_EQUAL: u16 = 0x18;
    pub const ANSI_9: u16 = 0x19;
    pub const ANSI_7: u16 = 0x1A;
    pub const ANSI_MINUS: u16 = 0x1B;
    pub const ANSI_8: u16 = 0x1C;
    pub const ANSI_0: u16 = 0x1D;
    pub const ANSI_RIGHT_BRACKET: u16 = 0x1E;
    pub const ANSI_O: u16 = 0x1F;
    pub const ANSI_U: u16 = 0x20;
    pub const ANSI_LEFT_BRACKET: u16 = 0x21;
    pub const ANSI_I: u16 = 0x22;
    pub const ANSI_P: u16 = 0x23;
    pub const RETURN: u16 = 0x24;
    pub const ANSI_L: u16 = 0x25;
    pub const ANSI_J: u16 = 0x26;
    pub const ANSI_QUOTE: u16 = 0x27;
    pub const ANSI_K: u16 = 0x28;
    pub const ANSI_SEMICOLON: u16 = 0x29;
    pub const ANSI_BACKSLASH: u16 = 0x2A;
    pub const ANSI_COMMA: u16 = 0x2B;
    pub const ANSI_SLASH: u16 = 0x2C;
    pub const ANSI_N: u16 = 0x2D;
    pub const ANSI_M: u16 = 0x2E;
    pub const ANSI_PERIOD: u16 = 0x2F;
    pub const TAB: u16 = 0x30;
    pub const SPACE: u16 = 0x31;
    pub const ANSI_GRAVE: u16 = 0x32;
    pub const DELETE: u16 = 0x33;
    pub const ESCAPE: u16 = 0x35;
    pub const RIGHT_COMMAND: u16 = 0x36;
    pub const COMMAND: u16 = 0x37;
    pub const SHIFT: u16 = 0x38;
    pub const CAPS_LOCK: u16 = 0x39;
    pub const OPTION: u16 = 0x3A;
    pub const CONTROL: u16 = 0x3B;
    pub const RIGHT_SHIFT: u16 = 0x3C;
    pub const RIGHT_OPTION: u16 = 0x3D;
    pub const RIGHT_CONTROL: u16 = 0x3E;
    pub const F17: u16 = 0x40;
    pub const ANSI_KEYPAD_DECIMAL: u16 = 0x41;
    pub const ANSI_KEYPAD_MULTIPLY: u16 = 0x43;
    pub const ANSI_KEYPAD_PLUS: u16 = 0x45;
    pub const ANSI_KEYPAD_CLEAR: u16 = 0x47;
    pub const ANSI_KEYPAD_DIVIDE: u16 = 0x4B;
    pub const ANSI_KEYPAD_MINUS: u16 = 0x4E;
    pub const F18: u16 = 0x4F;
    pub const F19: u16 = 0x50;
    pub const ANSI_KEYPAD_0: u16 = 0x52;
    pub const ANSI_KEYPAD_1: u16 = 0x53;
    pub const ANSI_KEYPAD_2: u16 = 0x54;
    pub const ANSI_KEYPAD_3: u16 = 0x55;
    pub const ANSI_KEYPAD_4: u16 = 0x56;
    pub const ANSI_KEYPAD_5: u16 = 0x57;
    pub const ANSI_KEYPAD_6: u16 = 0x58;
    pub const ANSI_KEYPAD_7: u16 = 0x59;
    pub const F20: u16 = 0x5A;
    pub const ANSI_KEYPAD_8: u16 = 0x5B;
    pub const ANSI_KEYPAD_9: u16 = 0x5C;
    pub const F5: u16 = 0x60;
    pub const F6: u16 = 0x61;
    pub const F7: u16 = 0x62;
    pub const F3: u16 = 0x63;
    pub const F8: u16 = 0x64;
    pub const F9: u16 = 0x65;
    pub const F11: u16 = 0x67;
    pub const JIS_KANA: u16 = 0x68;
    pub const F13: u16 = 0x69;
    pub const F16: u16 = 0x6A;
    pub const F14: u16 = 0x6B;
    pub const F10: u16 = 0x6D;
    pub const F12: u16 = 0x6F;
    pub const F15: u16 = 0x71;
    pub const HELP: u16 = 0x72;
    pub const HOME: u16 = 0x73;
    pub const PAGE_UP: u16 = 0x74;
    pub const FORWARD_DELETE: u16 = 0x75;
    pub const F4: u16 = 0x76;
    pub const END: u16 = 0x77;
    pub const F2: u16 = 0x78;
    pub const PAGE_DOWN: u16 = 0x79;
    pub const F1: u16 = 0x7A;
    pub const LEFT_ARROW: u16 = 0x7B;
    pub const RIGHT_ARROW: u16 = 0x7C;
    pub const DOWN_ARROW: u16 = 0x7D;
    pub const UP_ARROW: u16 = 0x7E;
}

/// `CGEventFlags` bits (`kCGEventFlagMask*`).
pub mod flag {
    pub const SHIFT: u64 = 0x0002_0000;
    pub const CONTROL: u64 = 0x0004_0000;
    pub const ALTERNATE: u64 = 0x0008_0000;
    pub const COMMAND: u64 = 0x0010_0000;
    /// Device-dependent bits (`NX_DEVICE*KEYMASK` in IOLLEvent.h).
    pub const L_CTRL: u64 = 0x0000_0001;
    pub const L_SHIFT: u64 = 0x0000_0002;
    pub const R_SHIFT: u64 = 0x0000_0004;
    pub const L_CMD: u64 = 0x0000_0008;
    pub const R_CMD: u64 = 0x0000_0010;
    pub const L_ALT: u64 = 0x0000_0020;
    pub const R_ALT: u64 = 0x0000_0040;
    pub const R_CTRL: u64 = 0x0000_2000;
}

/// Maps a Windows virtual-key code (as sent by Moonlight-style clients) to a macOS key code.
/// `None` for keys macOS has no equivalent for.
pub fn mac_keycode(vk: u16) -> Option<u16> {
    use kvk::*;
    let code = match vk {
        0x08 => DELETE,
        0x09 => TAB,
        0x0C => ANSI_KEYPAD_CLEAR,
        0x0D => RETURN,
        0x10 | 0xA0 => SHIFT,
        0x11 | 0xA2 => CONTROL,
        0x12 | 0xA4 => OPTION,
        0x14 => CAPS_LOCK,
        0x15 => JIS_KANA,
        0x1B => ESCAPE,
        0x20 => SPACE,
        0x21 => PAGE_UP,
        0x22 => PAGE_DOWN,
        0x23 => END,
        0x24 => HOME,
        0x25 => LEFT_ARROW,
        0x26 => UP_ARROW,
        0x27 => RIGHT_ARROW,
        0x28 => DOWN_ARROW,
        0x2D | 0x2F => HELP,
        0x2E => FORWARD_DELETE,
        0x30 => ANSI_0,
        0x31 => ANSI_1,
        0x32 => ANSI_2,
        0x33 => ANSI_3,
        0x34 => ANSI_4,
        0x35 => ANSI_5,
        0x36 => ANSI_6,
        0x37 => ANSI_7,
        0x38 => ANSI_8,
        0x39 => ANSI_9,
        0x41 => ANSI_A,
        0x42 => ANSI_B,
        0x43 => ANSI_C,
        0x44 => ANSI_D,
        0x45 => ANSI_E,
        0x46 => ANSI_F,
        0x47 => ANSI_G,
        0x48 => ANSI_H,
        0x49 => ANSI_I,
        0x4A => ANSI_J,
        0x4B => ANSI_K,
        0x4C => ANSI_L,
        0x4D => ANSI_M,
        0x4E => ANSI_N,
        0x4F => ANSI_O,
        0x50 => ANSI_P,
        0x51 => ANSI_Q,
        0x52 => ANSI_R,
        0x53 => ANSI_S,
        0x54 => ANSI_T,
        0x55 => ANSI_U,
        0x56 => ANSI_V,
        0x57 => ANSI_W,
        0x58 => ANSI_X,
        0x59 => ANSI_Y,
        0x5A => ANSI_Z,
        0x5B => COMMAND,
        // VK_RWIN and VK_APPS both map to the right Command key, as in Sunshine.
        0x5C | 0x5D => RIGHT_COMMAND,
        0x60 => ANSI_KEYPAD_0,
        0x61 => ANSI_KEYPAD_1,
        0x62 => ANSI_KEYPAD_2,
        0x63 => ANSI_KEYPAD_3,
        0x64 => ANSI_KEYPAD_4,
        0x65 => ANSI_KEYPAD_5,
        0x66 => ANSI_KEYPAD_6,
        0x67 => ANSI_KEYPAD_7,
        0x68 => ANSI_KEYPAD_8,
        0x69 => ANSI_KEYPAD_9,
        0x6A => ANSI_KEYPAD_MULTIPLY,
        0x6B => ANSI_KEYPAD_PLUS,
        0x6D => ANSI_KEYPAD_MINUS,
        0x6E => ANSI_KEYPAD_DECIMAL,
        0x6F => ANSI_KEYPAD_DIVIDE,
        0x70 => F1,
        0x71 => F2,
        0x72 => F3,
        0x73 => F4,
        0x74 => F5,
        0x75 => F6,
        0x76 => F7,
        0x77 => F8,
        0x78 => F9,
        0x79 => F10,
        0x7A => F11,
        0x7B => F12,
        0x7C => F13,
        0x7D => F14,
        0x7E => F15,
        0x7F => F16,
        0x80 => F17,
        0x81 => F18,
        0x82 => F19,
        0x83 => F20,
        0xA1 => RIGHT_SHIFT,
        0xA3 => RIGHT_CONTROL,
        0xA5 => RIGHT_OPTION,
        0xBA => ANSI_SEMICOLON,
        0xBB => ANSI_EQUAL,
        0xBC => ANSI_COMMA,
        0xBD => ANSI_MINUS,
        0xBE => ANSI_PERIOD,
        0xBF => ANSI_SLASH,
        0xC0 => ANSI_GRAVE,
        0xDB => ANSI_LEFT_BRACKET,
        0xDC => ANSI_BACKSLASH,
        0xDD => ANSI_RIGHT_BRACKET,
        0xDE => ANSI_QUOTE,
        0xFE => ANSI_KEYPAD_CLEAR,
        _ => return None,
    };
    Some(code)
}

/// The `CGEventFlags` bits a modifier key sets: the generic bit, its own
/// device-dependent bit, and the mask of both sides' device bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierFlags {
    pub generic: u64,
    pub device: u64,
    pub all_devices: u64,
}

/// Flags for a macOS key code when it is a modifier key (Shift, Command, Option, Control, either side).
pub fn modifier_flags(mac_key: u16) -> Option<ModifierFlags> {
    use flag::*;
    let m = |generic, device, all_devices| Some(ModifierFlags { generic, device, all_devices });
    match mac_key {
        kvk::SHIFT => m(SHIFT, L_SHIFT, L_SHIFT | R_SHIFT),
        kvk::RIGHT_SHIFT => m(SHIFT, R_SHIFT, L_SHIFT | R_SHIFT),
        kvk::COMMAND => m(COMMAND, L_CMD, L_CMD | R_CMD),
        kvk::RIGHT_COMMAND => m(COMMAND, R_CMD, L_CMD | R_CMD),
        kvk::OPTION => m(ALTERNATE, L_ALT, L_ALT | R_ALT),
        kvk::RIGHT_OPTION => m(ALTERNATE, R_ALT, L_ALT | R_ALT),
        kvk::CONTROL => m(CONTROL, L_CTRL, L_CTRL | R_CTRL),
        kvk::RIGHT_CONTROL => m(CONTROL, R_CTRL, L_CTRL | R_CTRL),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_specials_match_carbon_values() {
        assert_eq!(mac_keycode(0x41), Some(0x00), "A");
        assert_eq!(mac_keycode(0x53), Some(0x01), "S");
        assert_eq!(mac_keycode(0x5A), Some(0x06), "Z");
        assert_eq!(mac_keycode(0x51), Some(0x0C), "Q");
        assert_eq!(mac_keycode(0x31), Some(0x12), "1");
        assert_eq!(mac_keycode(0x30), Some(0x1D), "0");
        assert_eq!(mac_keycode(0x0D), Some(0x24), "Return");
        assert_eq!(mac_keycode(0x09), Some(0x30), "Tab");
        assert_eq!(mac_keycode(0x20), Some(0x31), "Space");
        assert_eq!(mac_keycode(0x08), Some(0x33), "Backspace is kVK_Delete");
        assert_eq!(mac_keycode(0x2E), Some(0x75), "Delete is kVK_ForwardDelete");
        assert_eq!(mac_keycode(0x1B), Some(0x35), "Escape");
        assert_eq!(mac_keycode(0x25), Some(0x7B), "Left");
        assert_eq!(mac_keycode(0x26), Some(0x7E), "Up");
        assert_eq!(mac_keycode(0x70), Some(0x7A), "F1");
        assert_eq!(mac_keycode(0x7B), Some(0x6F), "F12");
        assert_eq!(mac_keycode(0xC0), Some(0x32), "grave");
        assert_eq!(mac_keycode(0x60), Some(0x52), "keypad 0");
    }

    #[test]
    fn modifiers_map_to_the_right_side() {
        assert_eq!(mac_keycode(0x5B), Some(0x37), "left Windows is Command");
        assert_eq!(mac_keycode(0x5C), Some(0x36), "right Windows is right Command");
        assert_eq!(mac_keycode(0x10), Some(0x38), "generic Shift is left Shift");
        assert_eq!(mac_keycode(0xA1), Some(0x3C), "right Shift");
        assert_eq!(mac_keycode(0xA2), Some(0x3B), "left Control");
        assert_eq!(mac_keycode(0xA3), Some(0x3E), "right Control");
        assert_eq!(mac_keycode(0xA4), Some(0x3A), "left Alt is Option");
        assert_eq!(mac_keycode(0xA5), Some(0x3D), "right Alt is right Option");
    }

    #[test]
    fn keys_without_a_mac_equivalent_are_dropped() {
        for vk in [0x0A, 0x13, 0x2C, 0x5F, 0x84, 0x90, 0x91, 0xA6, 0xAD, 0xB3, 0xE2, 0xE7, 0xFF] {
            assert_eq!(mac_keycode(vk), None, "vk {vk:#x}");
        }
        assert_eq!(mac_keycode(0x1000), None);
    }

    #[test]
    fn no_two_windows_keys_share_a_mac_code_except_the_documented_aliases() {
        let mut seen = std::collections::HashMap::new();
        let mut dupes = Vec::new();
        for vk in 0u16..=0xFF {
            if let Some(code) = mac_keycode(vk)
                && let Some(prev) = seen.insert(code, vk)
            {
                dupes.push((prev, vk));
            }
        }
        // Generic and left modifiers, Insert/Help, RWIN/APPS, Clear/OEM_CLEAR.
        dupes.sort();
        assert_eq!(
            dupes,
            vec![(0x0C, 0xFE), (0x10, 0xA0), (0x11, 0xA2), (0x12, 0xA4), (0x2D, 0x2F), (0x5C, 0x5D)]
        );
    }

    #[test]
    fn modifier_flags_cover_exactly_the_eight_modifier_keys() {
        let mut count = 0;
        for key in 0u16..=0x7F {
            if let Some(f) = modifier_flags(key) {
                count += 1;
                assert_ne!(f.generic, 0);
                assert_eq!(f.device & f.all_devices, f.device);
                assert_eq!(f.device.count_ones(), 1);
                assert_eq!(f.all_devices.count_ones(), 2);
            }
        }
        assert_eq!(count, 8);
        let rs = modifier_flags(kvk::RIGHT_SHIFT).unwrap();
        assert_eq!(rs.generic, flag::SHIFT);
        assert_eq!(rs.device, flag::R_SHIFT);
        assert_eq!(modifier_flags(kvk::ANSI_A), None);
    }
}
