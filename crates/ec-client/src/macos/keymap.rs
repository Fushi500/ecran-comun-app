//! macOS Carbon hardware keycodes (`kVK_*`) and `NSEventModifierFlags` to protocol
//! Windows virtual-key codes and modifier bits.
//!
//! Hardware keycodes come from `NSEvent::keyCode()` and are layout-independent physical
//! positions. Modifier transitions arrive on macOS as `NSEventType::FlagsChanged` rather
//! than `KeyDown`/`KeyUp`, so `modifier_key_down` checks the device-dependent side bit
//! (`NX_DEVICE*KEYMASK`) first and falls back to the generic modifier flag bit.

use ec_core::proto::input::modifier;
use ec_platform::keymap::{flag, kvk};

/// ISO extra key next to left Shift (`kVK_ISO_Section`).
const KVK_ISO_SECTION: u16 = 0x0A;
/// Keypad Enter (`kVK_ANSI_KeypadEnter`).
const KVK_KEYPAD_ENTER: u16 = 0x4C;
/// Keypad Equals (`kVK_ANSI_KeypadEquals`).
const KVK_KEYPAD_EQUALS: u16 = 0x51;

/// Maps a macOS hardware virtual keycode (`NSEvent::keyCode`) to a protocol Windows virtual key.
pub fn vk(mac_keycode: u16) -> Option<u16> {
    use kvk::*;
    Some(match mac_keycode {
        ANSI_A => 0x41,
        ANSI_B => 0x42,
        ANSI_C => 0x43,
        ANSI_D => 0x44,
        ANSI_E => 0x45,
        ANSI_F => 0x46,
        ANSI_G => 0x47,
        ANSI_H => 0x48,
        ANSI_I => 0x49,
        ANSI_J => 0x4A,
        ANSI_K => 0x4B,
        ANSI_L => 0x4C,
        ANSI_M => 0x4D,
        ANSI_N => 0x4E,
        ANSI_O => 0x4F,
        ANSI_P => 0x50,
        ANSI_Q => 0x51,
        ANSI_R => 0x52,
        ANSI_S => 0x53,
        ANSI_T => 0x54,
        ANSI_U => 0x55,
        ANSI_V => 0x56,
        ANSI_W => 0x57,
        ANSI_X => 0x58,
        ANSI_Y => 0x59,
        ANSI_Z => 0x5A,
        ANSI_0 => 0x30,
        ANSI_1 => 0x31,
        ANSI_2 => 0x32,
        ANSI_3 => 0x33,
        ANSI_4 => 0x34,
        ANSI_5 => 0x35,
        ANSI_6 => 0x36,
        ANSI_7 => 0x37,
        ANSI_8 => 0x38,
        ANSI_9 => 0x39,
        RETURN | KVK_KEYPAD_ENTER => 0x0D,
        TAB => 0x09,
        SPACE => 0x20,
        DELETE => 0x08,         // Backspace
        FORWARD_DELETE => 0x2E, // Delete
        ESCAPE => 0x1B,
        ANSI_MINUS => 0xBD,
        ANSI_EQUAL | KVK_KEYPAD_EQUALS => 0xBB,
        ANSI_LEFT_BRACKET => 0xDB,
        ANSI_RIGHT_BRACKET => 0xDD,
        ANSI_BACKSLASH => 0xDC,
        ANSI_SEMICOLON => 0xBA,
        ANSI_QUOTE => 0xDE,
        ANSI_GRAVE => 0xC0,
        ANSI_COMMA => 0xBC,
        ANSI_PERIOD => 0xBE,
        ANSI_SLASH => 0xBF,
        KVK_ISO_SECTION => 0xE2, // VK_OEM_102
        CAPS_LOCK => 0x14,
        SHIFT => 0xA0,         // VK_LSHIFT
        RIGHT_SHIFT => 0xA1,   // VK_RSHIFT
        CONTROL => 0xA2,       // VK_LCONTROL
        RIGHT_CONTROL => 0xA3, // VK_RCONTROL
        OPTION => 0xA4,        // VK_LMENU (Left Alt)
        RIGHT_OPTION => 0xA5,  // VK_RMENU (Right Alt)
        COMMAND => 0x5B,       // VK_LWIN (Super / Meta)
        RIGHT_COMMAND => 0x5C, // VK_RWIN
        F1 => 0x70,
        F2 => 0x71,
        F3 => 0x72,
        F4 => 0x73,
        F5 => 0x74,
        F6 => 0x75,
        F7 => 0x76,
        F8 => 0x77,
        F9 => 0x78,
        F10 => 0x79,
        F11 => 0x7A,
        F12 => 0x7B,
        F13 => 0x7C,
        F14 => 0x7D,
        F15 => 0x7E,
        F16 => 0x7F,
        F17 => 0x80,
        F18 => 0x81,
        F19 => 0x82,
        F20 => 0x83,
        HELP => 0x2D, // Insert
        HOME => 0x24,
        END => 0x23,
        PAGE_UP => 0x21,
        PAGE_DOWN => 0x22,
        LEFT_ARROW => 0x25,
        UP_ARROW => 0x26,
        RIGHT_ARROW => 0x27,
        DOWN_ARROW => 0x28,
        ANSI_KEYPAD_0 => 0x60,
        ANSI_KEYPAD_1 => 0x61,
        ANSI_KEYPAD_2 => 0x62,
        ANSI_KEYPAD_3 => 0x63,
        ANSI_KEYPAD_4 => 0x64,
        ANSI_KEYPAD_5 => 0x65,
        ANSI_KEYPAD_6 => 0x66,
        ANSI_KEYPAD_7 => 0x67,
        ANSI_KEYPAD_8 => 0x68,
        ANSI_KEYPAD_9 => 0x69,
        ANSI_KEYPAD_DECIMAL => 0x6E,
        ANSI_KEYPAD_MULTIPLY => 0x6A,
        ANSI_KEYPAD_PLUS => 0x6B,
        ANSI_KEYPAD_CLEAR => 0x0C,
        ANSI_KEYPAD_DIVIDE => 0x6F,
        ANSI_KEYPAD_MINUS => 0x6D,
        JIS_KANA => 0x15,
        _ => return None,
    })
}

/// Converts raw `NSEventModifierFlags` bits to protocol `ec_core::proto::input::modifier` bits.
pub fn mac_mods(raw_flags: u64) -> u8 {
    let mut bits = 0;
    if raw_flags & flag::SHIFT != 0 {
        bits |= modifier::SHIFT;
    }
    if raw_flags & flag::CONTROL != 0 {
        bits |= modifier::CTRL;
    }
    if raw_flags & flag::ALTERNATE != 0 {
        bits |= modifier::ALT;
    }
    if raw_flags & flag::COMMAND != 0 {
        bits |= modifier::META;
    }
    bits
}

/// Determines whether a `FlagsChanged` event for `mac_keycode` represents a key press (`true`)
/// or release (`false`) given the event's raw `NSEventModifierFlags`.
///
/// For sided modifiers (Shift, Control, Option, Command), checks the side-specific device bit
/// (`NX_DEVICE*KEYMASK`) when any device bit of that pair is populated, and falls back to the
/// generic flag bit otherwise (e.g. synthetic events). For Caps Lock (`kVK_CapsLock`), checks
/// `NSEventModifierFlagCapsLock` (`0x0001_0000`).
pub fn modifier_key_down(mac_keycode: u16, raw_flags: u64) -> Option<bool> {
    const CAPS_LOCK_FLAG: u64 = 0x0001_0000;
    if mac_keycode == kvk::CAPS_LOCK {
        return Some(raw_flags & CAPS_LOCK_FLAG != 0);
    }
    let m = ec_platform::keymap::modifier_flags(mac_keycode)?;
    if raw_flags & m.generic == 0 {
        return Some(false);
    }
    // If either side's device bit is present (normal macOS hardware events), use our exact side bit.
    if raw_flags & m.all_devices != 0 { Some(raw_flags & m.device != 0) } else { Some(true) }
}

/// Maps a protocol `Hotkey` (which uses ASCII uppercase letter/digit VK) to a macOS Carbon
/// keycode + Carbon modifier mask (`cmdKey`, `shiftKey`, `optionKey`, `controlKey`) for
/// `RegisterEventHotKey`.
pub fn carbon_hotkey(hotkey: crate::config::Hotkey) -> Option<(u32, u32)> {
    const CMD_KEY: u32 = 1 << 8;
    const SHIFT_KEY: u32 = 1 << 9;
    const OPTION_KEY: u32 = 1 << 11;
    const CONTROL_KEY: u32 = 1 << 12;

    let keycode = ec_platform::keymap::mac_keycode(hotkey.vk)?;
    let mut mods = 0u32;
    if hotkey.modifiers & modifier::META != 0 {
        mods |= CMD_KEY;
    }
    if hotkey.modifiers & modifier::SHIFT != 0 {
        mods |= SHIFT_KEY;
    }
    if hotkey.modifiers & modifier::ALT != 0 {
        mods |= OPTION_KEY;
    }
    if hotkey.modifiers & modifier::CTRL != 0 {
        mods |= CONTROL_KEY;
    }
    Some((u32::from(keycode), mods))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letters_digits_arrows_and_modifiers_round_trip() {
        assert_eq!(vk(kvk::ANSI_A), Some(0x41));
        assert_eq!(vk(kvk::ANSI_Z), Some(0x5A));
        assert_eq!(vk(kvk::ANSI_0), Some(0x30));
        assert_eq!(vk(kvk::ANSI_1), Some(0x31));
        assert_eq!(vk(kvk::RETURN), Some(0x0D));
        assert_eq!(vk(kvk::DELETE), Some(0x08));
        assert_eq!(vk(kvk::FORWARD_DELETE), Some(0x2E));
        assert_eq!(vk(kvk::COMMAND), Some(0x5B));
        assert_eq!(vk(kvk::RIGHT_COMMAND), Some(0x5C));
        assert_eq!(vk(kvk::CONTROL), Some(0xA2));
        assert_eq!(vk(kvk::OPTION), Some(0xA4));
        assert_eq!(vk(kvk::F13), Some(0x7C));
        assert_eq!(vk(0xFFFF), None);
    }

    #[test]
    fn flags_changed_distinguishes_left_and_right_modifiers() {
        // Press Left Shift, then Right Shift, then release Left Shift, then release Right Shift.
        let l_only = flag::SHIFT | flag::L_SHIFT;
        let both = flag::SHIFT | flag::L_SHIFT | flag::R_SHIFT;
        let r_only = flag::SHIFT | flag::R_SHIFT;

        assert_eq!(modifier_key_down(kvk::SHIFT, l_only), Some(true));
        assert_eq!(modifier_key_down(kvk::RIGHT_SHIFT, both), Some(true));
        assert_eq!(modifier_key_down(kvk::SHIFT, r_only), Some(false));
        assert_eq!(modifier_key_down(kvk::RIGHT_SHIFT, 0), Some(false));

        // Synthetic event without device bits falls back to generic flag.
        assert_eq!(modifier_key_down(kvk::CONTROL, flag::CONTROL), Some(true));
        assert_eq!(modifier_key_down(kvk::CONTROL, 0), Some(false));
        assert_eq!(modifier_key_down(kvk::ANSI_A, flag::SHIFT), None);
    }

    #[test]
    fn mac_mods_maps_all_four_modifiers() {
        assert_eq!(mac_mods(flag::CONTROL | flag::ALTERNATE), modifier::CTRL | modifier::ALT);
        assert_eq!(mac_mods(flag::COMMAND | flag::SHIFT), modifier::META | modifier::SHIFT);
        assert_eq!(mac_mods(0), 0);
    }

    #[test]
    fn carbon_hotkey_encodes_ctrl_alt_digits() {
        let hk: crate::config::Hotkey = "Ctrl+Alt+1".parse().unwrap();
        let (kc, mods) = carbon_hotkey(hk).unwrap();
        assert_eq!(kc, u32::from(kvk::ANSI_1));
        assert_eq!(mods, (1 << 12) | (1 << 11));
    }
}
