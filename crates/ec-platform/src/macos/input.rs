//! CGEvent injection: the macOS [`EventSink`] for the platform-independent
//! [`Injector`](crate::inject::Injector).
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/input.cpp (`keyboard_update`, `post_mouse`, `post_scroll`,
//!          `input()`, `get_scroll_lines_per_detent`)
//!   commit cf52f4b6f33cc9d143f0f6bb67c9891fe3563e54 (the parent of 687e12d0, which
//!          replaced this code with libvirtualhid; absent at
//!          433c876056c36f762428921a8b0a7760afe3911f)
//! Kept: a HID-system-state source for mouse and scroll, a private-state source for
//! keyboard events, keyboard events posted at the session tap, mouse and scroll at the
//! HID tap, modifier keys as flags-changed events, `CGWarpMouseCursorPosition` after
//! every mouse event, continuous pixel scrolling. The logic is in `crate::inject`;
//! this file only turns it into CGEvents. Posting needs the Accessibility permission.

use objc2_core_foundation::CGPoint;
use objc2_core_foundation::{
    CFNumber, CFRetained, CFString, CFType, kCFPreferencesAnyApplication, kCFPreferencesAnyHost,
    kCFPreferencesCurrentUser,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventType,
    CGMouseButton, CGScrollEventUnit, CGWarpMouseCursorPosition,
};

use crate::inject::{DEFAULT_SCROLLWHEEL_SCALING, EventSink, Injector, MouseEvent, MouseKind, Point, Rect};

/// Injector wired to CGEvents for one display.
pub type MacInjector = Injector<CgSink>;

/// Creates an injector for display `display_id` (a `CGDirectDisplayID`). Nothing is
/// posted until an input arrives, so this never prompts.
pub fn new_injector(display_id: u32) -> Option<MacInjector> {
    let sink = CgSink::new(display_id)?;
    Some(Injector::new(sink, scroll_scaling()))
}

/// `com.apple.scrollwheel.scaling` from the user's global preferences (Sunshine's default
/// 0.3125 when unset).
pub fn scroll_scaling() -> f64 {
    let key = CFString::from_str("com.apple.scrollwheel.scaling");
    // SAFETY: valid CoreFoundation preference constants.
    let value = unsafe {
        objc2_core_foundation::CFPreferencesCopyValue(
            &key,
            kCFPreferencesAnyApplication,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost,
        )
    };
    value
        .and_then(|v: CFRetained<CFType>| v.downcast_ref::<CFNumber>().and_then(CFNumber::as_f64))
        .unwrap_or(DEFAULT_SCROLLWHEEL_SCALING)
}

pub struct CgSink {
    display: u32,
    /// Mouse and scroll events.
    source: CFRetained<CGEventSource>,
    /// Keyboard events (private state, so injected keys do not mix with the real keyboard).
    keyboard_source: CFRetained<CGEventSource>,
}

// SAFETY: CGEventSource objects may be used from any thread, and the sink needs `&mut self`.
unsafe impl Send for CgSink {}

impl CgSink {
    pub fn new(display: u32) -> Option<Self> {
        Some(CgSink {
            display,
            source: CGEventSource::new(CGEventSourceStateID::HIDSystemState)?,
            keyboard_source: CGEventSource::new(CGEventSourceStateID::Private)?,
        })
    }
}

fn event_type(kind: MouseKind) -> CGEventType {
    match kind {
        MouseKind::Moved => CGEventType::MouseMoved,
        MouseKind::LeftDown => CGEventType::LeftMouseDown,
        MouseKind::LeftUp => CGEventType::LeftMouseUp,
        MouseKind::LeftDragged => CGEventType::LeftMouseDragged,
        MouseKind::RightDown => CGEventType::RightMouseDown,
        MouseKind::RightUp => CGEventType::RightMouseUp,
        MouseKind::RightDragged => CGEventType::RightMouseDragged,
        MouseKind::OtherDown => CGEventType::OtherMouseDown,
        MouseKind::OtherUp => CGEventType::OtherMouseUp,
        MouseKind::OtherDragged => CGEventType::OtherMouseDragged,
    }
}

impl EventSink for CgSink {
    fn key(&mut self, mac_keycode: u16, down: bool, is_modifier: bool, flags: u64) {
        let Some(event) = CGEvent::new_keyboard_event(Some(&self.keyboard_source), mac_keycode, down) else {
            return;
        };
        if is_modifier {
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::KeyboardEventKeycode,
                i64::from(mac_keycode),
            );
            CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
        } else {
            CGEvent::set_type(Some(&event), if down { CGEventType::KeyDown } else { CGEventType::KeyUp });
        }
        CGEvent::set_flags(Some(&event), objc2_core_graphics::CGEventFlags(flags));
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&event));
    }

    fn mouse(&mut self, ev: MouseEvent) {
        let location = CGPoint { x: ev.location.x, y: ev.location.y };
        let Some(event) = CGEvent::new_mouse_event(
            Some(&self.source),
            event_type(ev.kind),
            location,
            CGMouseButton(u32::from(ev.button)),
        ) else {
            return;
        };
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::MouseEventButtonNumber,
            i64::from(ev.button),
        );
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, ev.click_count);
        CGEvent::set_double_value_field(Some(&event), CGEventField::MouseEventDeltaX, ev.delta.0);
        CGEvent::set_double_value_field(Some(&event), CGEventField::MouseEventDeltaY, ev.delta.1);
        CGEvent::set_flags(Some(&event), objc2_core_graphics::CGEventFlags(ev.flags));
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        // Without the warp, some apps do not see the pointer move
        // (https://stackoverflow.com/questions/15194409, as in Sunshine).
        let _ = CGWarpMouseCursorPosition(location);
    }

    fn scroll(&mut self, dy: i32, dx: i32) {
        let Some(event) =
            CGEvent::new_scroll_wheel_event2(Some(&self.source), CGScrollEventUnit::Pixel, 2, dy, dx, 0)
        else {
            return;
        };
        CGEvent::set_integer_value_field(Some(&event), CGEventField::ScrollWheelEventIsContinuous, 1);
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }

    fn text(&mut self, utf16: &[u16]) {
        for down in [true, false] {
            let Some(event) = CGEvent::new_keyboard_event(Some(&self.keyboard_source), 0, down) else {
                return;
            };
            // SAFETY: the pointer and length describe `utf16`, which outlives the call.
            unsafe {
                CGEvent::keyboard_set_unicode_string(Some(&event), utf16.len() as _, utf16.as_ptr());
            }
            CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&event));
        }
    }

    fn cursor_location(&mut self) -> Point {
        // A fresh event every time, so no stale state is reused (as in Sunshine).
        match CGEvent::new(Some(&self.source)) {
            Some(e) => {
                let p = CGEvent::location(Some(&e));
                Point { x: p.x, y: p.y }
            }
            None => Point { x: 0.0, y: 0.0 },
        }
    }

    fn display_bounds(&mut self) -> Rect {
        super::display::bounds(self.display)
    }

    /// A move may land on any active display, so the cursor crosses from the monitor onto
    /// a virtual extender screen like on a second monitor ([`crate::inject::land_move`]).
    fn clamp_move(&mut self, target: Point) -> Point {
        let rects: Vec<Rect> = super::display::list().iter().map(|d| d.bounds).collect();
        let here = self.cursor_location();
        let fallback = self.display_bounds();
        crate::inject::land_move(&rects, here, target, fallback)
    }

    fn pixels_per_line(&mut self) -> f64 {
        CGEventSource::pixels_per_line(Some(&self.source))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_constants_match_coregraphics() {
        use crate::keymap::flag;
        // CGEventFlags raw values from CGEventTypes.h.
        assert_eq!(flag::SHIFT, objc2_core_graphics::CGEventFlags::MaskShift.0);
        assert_eq!(flag::CONTROL, objc2_core_graphics::CGEventFlags::MaskControl.0);
        assert_eq!(flag::ALTERNATE, objc2_core_graphics::CGEventFlags::MaskAlternate.0);
        assert_eq!(flag::COMMAND, objc2_core_graphics::CGEventFlags::MaskCommand.0);
    }

    #[test]
    fn creating_the_sink_posts_nothing() {
        // Creating event sources is allowed without any permission; only posting is not.
        assert!(CgSink::new(objc2_core_graphics::CGMainDisplayID()).is_some());
    }

    /// Posts a real key press: needs Accessibility and moves nothing else. Never run over ssh.
    #[test]
    #[ignore = "injects input; needs Accessibility permission and a person at the Mac"]
    fn injects_a_shift_tap() {
        let mut inj = new_injector(objc2_core_graphics::CGMainDisplayID()).unwrap();
        inj.inject(&ec_proto::input::Input::Key {
            key_code: 0x10,
            action: ec_proto::input::KeyAction::Down,
            modifiers: 0,
        });
        inj.release_all();
    }
}
