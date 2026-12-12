//! Keys and buttons that must be released when a session ends.

use std::collections::BTreeMap;

use ec_proto::input::{Input, InputEvent, KeyAction, MouseButton};

#[derive(Default)]
pub(crate) struct HeldInputs {
    keys: BTreeMap<u16, u8>,
    buttons: [Option<u8>; 5],
}

impl HeldInputs {
    pub(crate) fn record(&mut self, ev: &InputEvent) {
        match ev.input {
            Input::Key { key_code, action: KeyAction::Down, .. } => {
                self.keys.insert(key_code, ev.display_id);
            }
            Input::Key { key_code, action: KeyAction::Up, .. } => {
                self.keys.remove(&key_code);
            }
            Input::MouseButton { button, pressed } => {
                self.buttons[button as usize - 1] = pressed.then_some(ev.display_id);
            }
            _ => {}
        }
    }

    /// Takes out and releases everything held on `display_id`.
    pub(crate) fn release_display(&mut self, display_id: u8, ts_us: u64) -> Vec<InputEvent> {
        let mut released = Vec::new();
        self.keys.retain(|&key_code, display| {
            let release = *display == display_id;
            if release {
                released.push(InputEvent {
                    display_id,
                    ts_us,
                    input: Input::Key { key_code, action: KeyAction::Up, modifiers: 0 },
                });
            }
            !release
        });
        let buttons =
            [MouseButton::Left, MouseButton::Middle, MouseButton::Right, MouseButton::X1, MouseButton::X2];
        for (button, held) in buttons.into_iter().zip(&mut self.buttons) {
            if *held == Some(display_id) {
                *held = None;
                released.push(InputEvent {
                    display_id,
                    ts_us,
                    input: Input::MouseButton { button, pressed: false },
                });
            }
        }
        released
    }

    pub(crate) fn releases(self, ts_us: u64) -> impl Iterator<Item = InputEvent> {
        let keys = self.keys.into_iter().map(move |(key_code, display_id)| InputEvent {
            display_id,
            ts_us,
            input: Input::Key { key_code, action: KeyAction::Up, modifiers: 0 },
        });
        let buttons =
            [MouseButton::Left, MouseButton::Middle, MouseButton::Right, MouseButton::X1, MouseButton::X2];
        let buttons = buttons.into_iter().zip(self.buttons).filter_map(move |(button, display_id)| {
            Some(InputEvent {
                display_id: display_id?,
                ts_us,
                input: Input::MouseButton { button, pressed: false },
            })
        });
        keys.chain(buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_only_held_keys_and_buttons() {
        let key = |key_code, action| Input::Key { key_code, action, modifiers: 0 };
        let button = |button, pressed| Input::MouseButton { button, pressed };
        let event = |display_id, input| InputEvent { display_id, input, ts_us: 0 };
        let mut held = HeldInputs::default();
        for (display, input) in [
            (0, key(65, KeyAction::Down)),
            (1, key(65, KeyAction::Down)),
            (0, key(66, KeyAction::Down)),
            (1, key(66, KeyAction::Up)),
            (0, button(MouseButton::Left, true)),
            (1, button(MouseButton::Left, false)),
            (1, button(MouseButton::X2, true)),
            (1, Input::MouseMove { dx: 1, dy: 0 }),
        ] {
            held.record(&event(display, input));
        }
        let mut other = HeldInputs::default();
        for (display, input) in [
            (0, key(70, KeyAction::Down)),
            (1, key(71, KeyAction::Down)),
            (1, button(MouseButton::Left, true)),
        ] {
            other.record(&event(display, input));
        }
        assert_eq!(
            other.release_display(1, 0),
            [event(1, key(71, KeyAction::Up)), event(1, button(MouseButton::Left, false))],
        );
        assert_eq!(other.releases(0).collect::<Vec<_>>(), [event(0, key(70, KeyAction::Up))]);
        assert_eq!(
            held.releases(0).collect::<Vec<_>>(),
            [event(1, key(65, KeyAction::Up)), event(1, button(MouseButton::X2, false))],
        );
    }
}
