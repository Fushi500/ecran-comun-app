//! SDL scancodes to Windows virtual-key codes (the protocol's key codes).
//!
//! SDL3 scancodes are USB HID keyboard usages (page 0x07), so this is the physical key,
//! independent of the laptop's layout, as the Windows station sends it. Modifiers keep
//! their side (VK_LSHIFT and so on), like the Windows low-level hook.

use ec_core::proto::input::modifier;

/// The Windows virtual key for an SDL scancode, or `None` for keys we do not forward.
pub fn vk(scancode: i32) -> Option<u16> {
    let code = u16::try_from(scancode).ok()?;
    Some(match code {
        4..=29 => 0x41 + (code - 4),      // A..Z
        30..=38 => 0x31 + (code - 30),    // 1..9
        39 => 0x30,                       // 0
        40 => 0x0D,                       // Return
        41 => 0x1B,                       // Escape
        42 => 0x08,                       // Backspace
        43 => 0x09,                       // Tab
        44 => 0x20,                       // Space
        45 => 0xBD,                       // - (VK_OEM_MINUS)
        46 => 0xBB,                       // = (VK_OEM_PLUS)
        47 => 0xDB,                       // [
        48 => 0xDD,                       // ]
        49 | 50 => 0xDC,                  // \ and the ISO key next to Return
        51 => 0xBA,                       // ;
        52 => 0xDE,                       // '
        53 => 0xC0,                       // `
        54 => 0xBC,                       // ,
        55 => 0xBE,                       // .
        56 => 0xBF,                       // /
        57 => 0x14,                       // Caps Lock
        58..=69 => 0x70 + (code - 58),    // F1..F12
        70 => 0x2C,                       // Print Screen
        71 => 0x91,                       // Scroll Lock
        72 => 0x13,                       // Pause
        73 => 0x2D,                       // Insert
        74 => 0x24,                       // Home
        75 => 0x21,                       // Page Up
        76 => 0x2E,                       // Delete
        77 => 0x23,                       // End
        78 => 0x22,                       // Page Down
        79 => 0x27,                       // Right
        80 => 0x25,                       // Left
        81 => 0x28,                       // Down
        82 => 0x26,                       // Up
        83 => 0x90,                       // Num Lock
        84 => 0x6F,                       // keypad /
        85 => 0x6A,                       // keypad *
        86 => 0x6D,                       // keypad -
        87 => 0x6B,                       // keypad +
        88 => 0x0D,                       // keypad Enter
        89..=97 => 0x61 + (code - 89),    // keypad 1..9
        98 => 0x60,                       // keypad 0
        99 => 0x6E,                       // keypad .
        100 => 0xE2,                      // ISO key next to left Shift (VK_OEM_102)
        101 => 0x5D,                      // Menu (VK_APPS)
        104..=115 => 0x7C + (code - 104), // F13..F24
        127 => 0xAD,                      // Mute
        128 => 0xAF,                      // Volume Up
        129 => 0xAE,                      // Volume Down
        224 => 0xA2,                      // Left Ctrl
        225 => 0xA0,                      // Left Shift
        226 => 0xA4,                      // Left Alt
        227 => 0x5B,                      // Left Super
        228 => 0xA3,                      // Right Ctrl
        229 => 0xA1,                      // Right Shift
        230 => 0xA5,                      // Right Alt
        231 => 0x5C,                      // Right Super
        _ => return None,
    })
}

/// SDL key modifier state (`SDL_Keymod`) to protocol modifier bits.
pub fn sdl_mods(kmod: u16) -> u8 {
    let mut bits = 0;
    for (mask, bit) in [
        (0x0003, modifier::SHIFT),
        (0x00C0, modifier::CTRL),
        (0x0300, modifier::ALT),
        (0x0C00, modifier::META),
    ] {
        if kmod & mask != 0 {
            bits |= bit;
        }
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::modifier_of;

    #[test]
    fn maps_letters_digits_and_sided_modifiers() {
        assert_eq!(vk(4), Some(u16::from(b'A')));
        assert_eq!(vk(29), Some(u16::from(b'Z')));
        assert_eq!(vk(30), Some(u16::from(b'1')));
        assert_eq!(vk(39), Some(u16::from(b'0')));
        assert_eq!(vk(58), Some(0x70));
        assert_eq!(vk(69), Some(0x7B));
        assert_eq!(vk(104), Some(0x7C)); // F13, the latency probe key
        assert_eq!(vk(224).map(modifier_of), Some(modifier::CTRL));
        assert_eq!(vk(230).map(modifier_of), Some(modifier::ALT));
        assert_eq!(vk(227).map(modifier_of), Some(modifier::META));
        assert_eq!(vk(0), None);
        assert_eq!(vk(-1), None);
    }

    #[test]
    fn every_mapped_key_but_pc_only_ones_has_a_mac_key_code() {
        let missing: Vec<u16> =
            (0..512).filter_map(vk).filter(|&vk| ec_platform::keymap::mac_keycode(vk).is_none()).collect();
        // The Mac key table (ported from Sunshine) has no Print Screen, Scroll Lock, Pause,
        // Num Lock, ISO 102nd key, F21 to F24 or volume keys; the host drops them.
        let pc_only = [0x13, 0x2C, 0x90, 0x91, 0xE2, 0x84, 0x85, 0x86, 0x87, 0xAD, 0xAE, 0xAF];
        assert!(missing.iter().all(|vk| pc_only.contains(vk)), "{missing:x?}");
    }

    #[test]
    fn sdl_modifier_state_maps_both_sides() {
        assert_eq!(sdl_mods(0x0040 | 0x0200), modifier::CTRL | modifier::ALT);
        assert_eq!(sdl_mods(0x0800), modifier::META);
        assert_eq!(sdl_mods(0x1000), 0); // Num Lock
    }
}
