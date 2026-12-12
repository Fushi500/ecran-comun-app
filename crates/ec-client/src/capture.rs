//! What a station forwards from the keyboard, trackpad and mouse.
//!
//! A key keeps the decision made when it went down until it goes up, switch chords are eaten,
//! keys pressed during a handoff are eaten, and a key-up is only sent for a key-down the host
//! received.

use std::time::Instant;

use ec_core::proto::input::{Input, KeyAction, MouseButton, WHEEL_DELTA, modifier};
use ec_platform::cursor_map::HostPoint;

use crate::config::Hotkey;
use crate::pointer::{self, Layout, Pointer};

/// The modifier bit a Windows virtual key sets while held, or 0.
pub fn modifier_of(vk: u16) -> u8 {
    match vk {
        0xA0 | 0xA1 => modifier::SHIFT,
        0xA2 | 0xA3 => modifier::CTRL,
        0xA4 | 0xA5 => modifier::ALT,
        0x5B | 0x5C => modifier::META,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Up,
    Forwarded,
    Consumed,
}

/// What a key event turns into.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Nothing,
    Forward(Input),
    Switch(u8),
    /// The quick menu chord: open the setups menu.
    QuickMenu,
}

pub struct Capture {
    /// Capture is on: the stream window is in front and showing a host.
    on: bool,
    /// A handoff between hosts waits for the new host's first frame: input is dropped.
    swallow: bool,
    keys: [Key; 256],
    buttons: [bool; 5],
    motion: (f32, f32),
    scroll: (f32, f32),
    bindings: Vec<(u8, Hotkey)>,
    /// The quick menu chord, caught like a switch chord (a switch binding on the same chord wins).
    menu: Hotkey,
    /// Absolute pointer positions, while the host's cursor is drawn here.
    pointer: Pointer,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            on: false,
            swallow: false,
            keys: [Key::Up; 256],
            buttons: [false; 5],
            motion: (0.0, 0.0),
            scroll: (0.0, 0.0),
            bindings: Vec::new(),
            menu: crate::quick_menu::hotkey(),
            pointer: Pointer::default(),
        }
    }
}

impl Capture {
    pub fn set_bindings(&mut self, bindings: impl IntoIterator<Item = (u8, Hotkey)>) {
        self.bindings = bindings.into_iter().collect();
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Turning capture off forgets what is held; call [`Capture::release`] first to tell the host.
    pub fn set_on(&mut self, on: bool) {
        if !on {
            self.keys = [Key::Up; 256];
            self.buttons = [false; 5];
        }
        self.motion = (0.0, 0.0);
        self.scroll = (0.0, 0.0);
        self.on = on;
    }

    pub fn set_swallow(&mut self, swallow: bool) {
        self.swallow = swallow;
    }

    /// The pointer sends absolute positions (the host's cursor is drawn here), not relative
    /// motion.
    pub fn absolute(&self) -> bool {
        self.pointer.absolute()
    }

    /// Sets the layout of absolute mode, or `None` for relative motion. True when absolute
    /// mode starts now.
    pub fn set_layout(&mut self, layout: Option<Layout>) -> bool {
        self.pointer.set_layout(layout)
    }

    /// The window position to warp the pointer to so it matches the host's own cursor move.
    pub fn reconcile(&mut self, host: HostPoint, now: Instant) -> Option<(i32, i32)> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.reconcile(host, now)
    }

    /// When a host move that waited for the mouse to be still is due to be looked at again.
    pub fn reconcile_due(&self) -> Option<Instant> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.reconcile_due()
    }

    /// The window position to warp the pointer to for a host move that waited, once its time
    /// has come.
    pub fn due_reconcile(&mut self, now: Instant) -> Option<(i32, i32)> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.due_reconcile(now)
    }

    /// A pointer position in window coordinates (absolute mode): what to send now.
    pub fn position(&mut self, x: f32, y: f32, now: Instant) -> Option<Input> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.moved(pointer::window_coordinate(x), pointer::window_coordinate(y), now)
    }

    /// When a position waits for the 4 ms rate limit.
    pub fn position_due(&self) -> Option<Instant> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.due()
    }

    /// The position that waited for the rate limit, once its time has come.
    pub fn due_position(&mut self, now: Instant) -> Option<Input> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.due_position(now)
    }

    /// The position a click or scroll at this window position must be preceded by.
    pub fn position_before_click(&mut self, x: f32, y: f32, now: Instant) -> Option<Input> {
        if !self.on || self.swallow {
            return None;
        }
        self.pointer.before_click((pointer::window_coordinate(x), pointer::window_coordinate(y)), now)
    }

    /// A key transition for a protocol Windows virtual key code (`vk`). `held` is the modifier
    /// bits physically held at this moment, used to match switch and quick-menu chords.
    pub fn key_vk(&mut self, vk: u16, down: bool, repeat: bool, held: u8) -> Outcome {
        if vk as usize >= self.keys.len() {
            return Outcome::Nothing;
        }
        let state = self.keys[usize::from(vk)];
        let action = if down { KeyAction::Down } else { KeyAction::Up };
        match (state, down) {
            (Key::Consumed, false) => {
                self.keys[usize::from(vk)] = Key::Up;
                Outcome::Nothing
            }
            (Key::Consumed, true) => Outcome::Nothing,
            (Key::Forwarded, _) if !self.on || self.swallow => {
                if !down {
                    self.keys[usize::from(vk)] = Key::Up;
                }
                Outcome::Nothing
            }
            (Key::Forwarded, _) => {
                if !down {
                    self.keys[usize::from(vk)] = Key::Up;
                }
                Outcome::Forward(Input::Key { key_code: vk, action, modifiers: self.modifiers() })
            }
            (Key::Up, false) => Outcome::Nothing,
            (Key::Up, true) => {
                if !repeat
                    && let Some(&(slot, _)) =
                        self.bindings.iter().find(|(_, b)| b.vk == vk && b.modifiers == held)
                {
                    self.keys[usize::from(vk)] = Key::Consumed;
                    return Outcome::Switch(slot);
                }
                if !repeat && self.menu.vk == vk && self.menu.modifiers == held {
                    self.keys[usize::from(vk)] = Key::Consumed;
                    return Outcome::QuickMenu;
                }
                if !self.on {
                    return Outcome::Nothing;
                }
                if self.swallow || repeat {
                    self.keys[usize::from(vk)] = Key::Consumed;
                    return Outcome::Nothing;
                }
                self.keys[usize::from(vk)] = Key::Forwarded;
                Outcome::Forward(Input::Key { key_code: vk, action, modifiers: self.modifiers() })
            }
        }
    }

    /// Mouse buttons 1 to 5 are left, middle, right, back, forward, as in the protocol.
    pub fn button(&mut self, button_num: u8, pressed: bool) -> Option<Input> {
        let button = match button_num {
            1 => MouseButton::Left,
            2 => MouseButton::Middle,
            3 => MouseButton::Right,
            4 => MouseButton::X1,
            5 => MouseButton::X2,
            _ => return None,
        };
        let held = &mut self.buttons[usize::from(button_num - 1)];
        if *held == pressed || (pressed && (!self.on || self.swallow)) {
            return None;
        }
        *held = pressed;
        Some(Input::MouseButton { button, pressed })
    }

    /// Relative motion in pixels; fractions carry over to the next event.
    pub fn motion(&mut self, dx: f32, dy: f32) -> Vec<Input> {
        // In absolute mode SDL still reports relative motion; positions are sent instead.
        if !self.on || self.swallow || self.pointer.absolute() {
            return Vec::new();
        }
        let (x, y) = (self.motion.0 + dx, self.motion.1 + dy);
        let (mut ix, mut iy) = (x.trunc() as i32, y.trunc() as i32);
        self.motion = (x - ix as f32, y - iy as f32);
        let mut out = Vec::new();
        while ix != 0 || iy != 0 {
            let sx = ix.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
            let sy = iy.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
            out.push(Input::MouseMove { dx: sx, dy: sy });
            ix -= i32::from(sx);
            iy -= i32::from(sy);
        }
        out
    }

    /// An absolute pointer position on the picture (`x`, `y` in a `w` x `h` picture), for an
    /// extender screen.
    pub fn picture_position(&mut self, x: u16, y: u16, w: u16, h: u16) -> Option<Input> {
        (self.on && !self.swallow).then_some(Input::MousePosition { x, y, ref_width: w, ref_height: h })
    }

    /// Scroll in notches (fractional for a trackpad), positive up and right, as SDL reports
    /// it once a flipped direction is undone.
    pub fn scroll(&mut self, x: f32, y: f32) -> Vec<Input> {
        if !self.on || self.swallow {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (amount, carry, horizontal) in [(y, &mut self.scroll.1, false), (x, &mut self.scroll.0, true)] {
            let units = *carry + amount * f32::from(WHEEL_DELTA);
            let whole = units.trunc().clamp(f32::from(i16::MIN), f32::from(i16::MAX));
            *carry = units - whole;
            if whole != 0.0 {
                out.push(Input::Scroll { amount: whole as i16, horizontal });
            }
        }
        out
    }

    /// Key-ups and button-ups for everything the host holds from us. Ordinary keys first so
    /// their key-up carries the original modifiers.
    pub fn release(&mut self) -> Vec<Input> {
        let mut released = Vec::new();
        for mods in [false, true] {
            for vk in 0..self.keys.len() {
                if self.keys[vk] == Key::Forwarded && (modifier_of(vk as u16) != 0) == mods {
                    self.keys[vk] = Key::Up;
                    released.push(Input::Key {
                        key_code: vk as u16,
                        action: KeyAction::Up,
                        modifiers: self.modifiers(),
                    });
                }
            }
        }
        for (index, button) in
            [MouseButton::Left, MouseButton::Middle, MouseButton::Right, MouseButton::X1, MouseButton::X2]
                .into_iter()
                .enumerate()
        {
            if std::mem::take(&mut self.buttons[index]) {
                released.push(Input::MouseButton { button, pressed: false });
            }
        }
        released
    }

    fn modifiers(&self) -> u8 {
        self.keys
            .iter()
            .enumerate()
            .filter(|(_, k)| **k == Key::Forwarded)
            .fold(0, |bits, (vk, _)| bits | modifier_of(vk as u16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::proto::input::modifier;

    const LCTRL: u16 = 0xA2;
    const LALT: u16 = 0xA4;
    const KEY_0: u16 = 0x30;
    const KEY_2: u16 = 0x32;
    const KEY_A: u16 = 0x41;

    fn capture() -> Capture {
        let mut c = Capture::default();
        c.set_bindings([(2, "Ctrl+Alt+2".parse().unwrap())]);
        c.set_on(true);
        c
    }

    #[test]
    fn forwards_keys_with_modifiers_and_eats_the_switch_chord() {
        let mut c = capture();
        let ctrl = modifier::CTRL;
        assert!(matches!(
            c.key_vk(LCTRL, true, false, ctrl),
            Outcome::Forward(Input::Key { key_code: 0xA2, .. })
        ));
        assert!(matches!(
            c.key_vk(KEY_A, true, false, ctrl),
            Outcome::Forward(Input::Key { key_code: 0x41, action: KeyAction::Down, modifiers }) if modifiers == ctrl
        ));
        c.key_vk(LALT, true, false, ctrl | modifier::ALT);
        assert_eq!(c.key_vk(KEY_2, true, false, ctrl | modifier::ALT), Outcome::Switch(2));
        assert_eq!(c.key_vk(KEY_2, true, true, ctrl | modifier::ALT), Outcome::Nothing);
        assert_eq!(c.key_vk(KEY_2, false, false, ctrl | modifier::ALT), Outcome::Nothing);
        // A, then the modifiers, are released with the modifiers still set on A's key-up.
        let released = c.release();
        assert_eq!(released.len(), 3);
        assert!(
            matches!(released[0], Input::Key { key_code: 0x41, modifiers, .. } if modifiers == ctrl | modifier::ALT)
        );
        assert!(c.release().is_empty());
    }

    #[test]
    fn the_quick_menu_chord_is_eaten_with_or_without_capture() {
        let held = modifier::CTRL | modifier::ALT;
        let mut c = capture();
        c.set_on(true);
        assert_eq!(c.key_vk(KEY_0, true, false, held), Outcome::QuickMenu);
        // Its key-up and repeats never reach the host.
        assert_eq!(c.key_vk(KEY_0, true, true, held), Outcome::Nothing);
        assert_eq!(c.key_vk(KEY_0, false, false, held), Outcome::Nothing);
        // Without both modifiers it is an ordinary key.
        assert!(matches!(c.key_vk(KEY_0, true, false, modifier::CTRL), Outcome::Forward(_)));
        let mut off = capture();
        off.set_on(false);
        assert_eq!(off.key_vk(KEY_0, true, false, held), Outcome::QuickMenu);
    }

    #[test]
    fn switch_chords_work_without_capture_and_nothing_else_is_forwarded() {
        let mut c = capture();
        c.set_on(false);
        assert_eq!(c.key_vk(KEY_A, true, false, 0), Outcome::Nothing);
        assert_eq!(c.key_vk(KEY_2, true, false, modifier::CTRL | modifier::ALT), Outcome::Switch(2));
        assert_eq!(c.button(1, true), None);
        assert!(c.motion(5.0, 5.0).is_empty());
    }

    #[test]
    fn keys_held_before_capture_never_send_a_key_up() {
        let mut c = Capture::default();
        c.set_on(true);
        assert_eq!(c.key_vk(LCTRL, false, false, 0), Outcome::Nothing);
    }

    #[test]
    fn a_handoff_eats_new_presses_until_their_key_up() {
        let mut c = capture();
        c.set_swallow(true);
        assert_eq!(c.key_vk(KEY_A, true, false, 0), Outcome::Nothing);
        c.set_swallow(false);
        assert_eq!(c.key_vk(KEY_A, true, true, 0), Outcome::Nothing);
        assert_eq!(c.key_vk(KEY_A, false, false, 0), Outcome::Nothing);
        assert!(matches!(c.key_vk(KEY_A, true, false, 0), Outcome::Forward(_)));
    }

    #[test]
    fn motion_and_scroll_carry_fractions() {
        let mut c = capture();
        assert!(c.motion(0.6, -0.4).is_empty());
        assert_eq!(c.motion(0.6, -0.8), [Input::MouseMove { dx: 1, dy: -1 }]);
        assert!(c.scroll(0.0, 0.5 / 120.0).is_empty());
        assert_eq!(c.scroll(0.0, 1.0), [Input::Scroll { amount: 120, horizontal: false }]);
        assert_eq!(c.scroll(-0.25, 0.0), [Input::Scroll { amount: -30, horizontal: true }]);
    }

    #[test]
    fn absolute_positions_only_while_capturing() {
        let mut c = capture();
        assert_eq!(
            c.picture_position(960, 540, 1920, 1080),
            Some(Input::MousePosition { x: 960, y: 540, ref_width: 1920, ref_height: 1080 })
        );
        c.set_swallow(true);
        assert_eq!(c.picture_position(1, 1, 1920, 1080), None);
        c.set_swallow(false);
        c.set_on(false);
        assert_eq!(c.picture_position(1, 1, 1920, 1080), None);
    }

    #[test]
    fn buttons_are_released_once() {
        let mut c = capture();
        assert_eq!(c.button(3, true), Some(Input::MouseButton { button: MouseButton::Right, pressed: true }));
        assert_eq!(c.button(3, true), None);
        assert_eq!(c.release(), [Input::MouseButton { button: MouseButton::Right, pressed: false }]);
        assert_eq!(c.button(3, false), None);
    }
}
