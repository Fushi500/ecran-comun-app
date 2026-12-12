//! Keys and mouse buttons an injector holds down, which display pressed each one, and the
//! release events still owed when the OS refused one.
//!
//! All displays of a host share one keyboard and one pointer, so a button pressed through one
//! screen may be released by an event addressed to another (the pointer moved on while the
//! button was down): the release still goes out, and ends the press of the display that made
//! it. When a screen goes away, what it holds is lifted.

use ec_proto::input::{Input, KeyAction, MouseButton};

/// A key (Windows virtual-key code) or a mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Key(u16),
    Button(MouseButton),
}

impl Control {
    /// The control `input` presses or releases, and whether it presses it.
    pub fn of(input: &Input) -> Option<(Control, bool)> {
        match *input {
            Input::Key { key_code, action, .. } => Some((Control::Key(key_code), action == KeyAction::Down)),
            Input::MouseButton { button, pressed } => Some((Control::Button(button), pressed)),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Entry<R> {
    control: Control,
    owner: u8,
    release: R,
    pending: bool,
}

/// Held controls with the OS event `R` that releases each one.
#[derive(Debug)]
pub struct Held<R> {
    entries: Vec<Entry<R>>,
}

impl<R> Default for Held<R> {
    fn default() -> Self {
        Held { entries: Vec::new() }
    }
}

impl<R: Copy> Held<R> {
    /// `control` went down through display `owner`. A repeat press keeps the first owner.
    pub fn press(&mut self, control: Control, owner: u8, release: R) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.control == control) {
            entry.pending = false;
        } else {
            self.entries.push(Entry { control, owner, release, pending: false });
        }
    }

    /// Releases `control` with the event recorded at its press, wherever the release was
    /// addressed. Returns false for an untracked release, for which the caller supplies the
    /// event. A refused release stays pending for [`Held::retry`].
    pub fn release(&mut self, control: Control, mut send: impl FnMut(R) -> bool) -> bool {
        let Some(index) = self.entries.iter().position(|e| e.control == control) else { return false };
        if send(self.entries[index].release) {
            self.entries.remove(index);
        } else {
            self.entries[index].pending = true;
        }
        true
    }

    /// Sends the pending releases again, in reverse press order (modifiers last).
    pub fn retry(&mut self, mut send: impl FnMut(R) -> bool) {
        for index in (0..self.entries.len()).rev() {
            let entry = &self.entries[index];
            if entry.pending && send(entry.release) {
                self.entries.remove(index);
            }
        }
    }

    /// Display `owner` is gone: lifts everything it pressed (what the OS refuses stays
    /// pending for [`Held::retry`]).
    pub fn retire(&mut self, owner: u8, send: impl FnMut(R) -> bool) {
        self.entries.iter_mut().filter(|e| e.owner == owner).for_each(|e| e.pending = true);
        self.retry(send);
    }

    /// Everything is to be lifted (the injector is going away).
    pub fn release_all(&mut self, send: impl FnMut(R) -> bool) {
        self.entries.iter_mut().for_each(|e| e.pending = true);
        self.retry(send);
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The display that pressed `control`, while it is held.
    pub fn owner(&self, control: Control) -> Option<u8> {
        self.entries.iter().find(|e| e.control == control).map(|e| e.owner)
    }

    /// Whether `input`, addressed to a display that is not served (any more), may still go
    /// out: only the release of something that display pressed and still holds, so a screen
    /// being removed gets its key-ups and button-ups and nothing else.
    pub fn owed_release(&self, display: u8, input: &Input) -> bool {
        matches!(Control::of(input), Some((control, false)) if self.owner(control) == Some(display))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(button: MouseButton, pressed: bool) -> Input {
        Input::MouseButton { button, pressed }
    }

    #[test]
    fn a_button_is_released_through_the_display_that_pressed_it() {
        let mut held = Held::default();
        let left = Control::Button(MouseButton::Left);
        held.press(left, 16, "left up");
        // A second press through another display does not take the button over.
        held.press(left, 0, "other");
        assert_eq!(held.owner(left), Some(16));
        // The release addressed to display 0 sends the event recorded at the press.
        let mut sent = Vec::new();
        assert!(held.release(left, |r| {
            sent.push(r);
            true
        }));
        assert_eq!(sent, ["left up"]);
        assert!(held.is_empty());
        assert!(!held.release(left, |_| panic!("untracked")));
    }

    #[test]
    fn retiring_a_display_lifts_only_what_it_holds() {
        let mut held = Held::default();
        held.press(Control::Key(0x41), 16, "a up");
        held.press(Control::Button(MouseButton::Right), 16, "right up");
        held.press(Control::Key(0x10), 0, "shift up");
        held.press(Control::Button(MouseButton::Left), 17, "left up");
        let mut sent = Vec::new();
        held.retire(16, |r| {
            sent.push(r);
            true
        });
        assert_eq!(sent, ["right up", "a up"]);
        assert_eq!(held.owner(Control::Key(0x10)), Some(0));
        assert_eq!(held.owner(Control::Button(MouseButton::Left)), Some(17));
        // A refused lift stays owed and goes out on retry.
        held.retire(17, |_| false);
        assert_eq!(held.owner(Control::Button(MouseButton::Left)), Some(17));
        sent.clear();
        held.retry(|r| {
            sent.push(r);
            true
        });
        assert_eq!(sent, ["left up"]);
        held.release_all(|r| {
            sent.push(r);
            true
        });
        assert_eq!(sent, ["left up", "shift up"]);
        assert!(held.is_empty());
    }

    #[test]
    fn a_display_not_served_gets_only_the_releases_it_owes() {
        let mut held = Held::default();
        held.press(Control::Button(MouseButton::Left), 16, ());
        held.press(Control::Key(0x41), 0, ());
        assert!(held.owed_release(16, &button(MouseButton::Left, false)));
        assert!(!held.owed_release(16, &button(MouseButton::Left, true)));
        assert!(!held.owed_release(16, &button(MouseButton::Right, false)));
        // A key display 0 holds is not 16's to release.
        let up = Input::Key { key_code: 0x41, action: KeyAction::Up, modifiers: 0 };
        assert!(!held.owed_release(16, &up));
        assert!(held.owed_release(0, &up));
        assert!(!held.owed_release(16, &Input::MouseMove { dx: 1, dy: 1 }));
        assert!(!held.owed_release(17, &button(MouseButton::Left, false)));
    }
}
