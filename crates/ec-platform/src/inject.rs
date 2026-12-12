//! Input injection logic that does not touch the OS: key and modifier state, mouse
//! scaling, click counting, scroll conversion, text chunking and `release_all`.
//! The OS part is an [`EventSink`]; on macOS it posts CGEvents, in tests it records.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/input.cpp (`keyboard_update`, `post_mouse`, `move_mouse`,
//!          `abs_mouse`, `button_mouse`, `get_scroll_lines_per_detent`, `scroll_pixels`)
//!   commit cf52f4b6f33cc9d143f0f6bb67c9891fe3563e54 (the parent of 687e12d0, which
//!          replaced this code with libvirtualhid; absent at
//!          433c876056c36f762428921a8b0a7760afe3911f)
//! Not ported, new here: mouse buttons 4 and 5, text input (Sunshine logs "not yet
//! implemented"), the held-key and held-button tracking behind [`Injector::release_all`],
//! scroll remainder carry, and absolute positions scaled from the event's reference size.
//! Sunshine's drag detection indexes its button array in the wrong order (right and
//! middle swapped); here the drag type follows the button that is really held.

use std::time::{Duration, Instant};

use ec_proto::input::{Input, KeyAction, MouseButton, WHEEL_DELTA};

use crate::keymap::{self, ModifierFlags};

/// Two clicks of one button closer than this are a double click (Sunshine `MULTICLICK_DELAY_MS`).
pub const MULTICLICK_DELAY: Duration = Duration::from_millis(500);
/// Sunshine's defaults for `com.apple.scrollwheel.scaling`.
pub const DEFAULT_SCROLLWHEEL_SCALING: f64 = 0.3125;
pub const DEFAULT_SCROLL_LINES_PER_DETENT: i64 = 5;
/// Longest run of UTF-16 units posted in one keyboard event (CGEventKeyboardSetUnicodeString allows 20).
pub const MAX_TEXT_UNITS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A display rectangle in CoreGraphics global coordinates (points, origin top left of the main display).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    /// Clamps to the last addressable point inside the rectangle (`origin + size - 1`), as Sunshine does.
    pub fn clamp(&self, p: Point) -> Point {
        let max_x = (self.x + self.w - 1.0).max(self.x);
        let max_y = (self.y + self.h - 1.0).max(self.y);
        Point { x: p.x.clamp(self.x, max_x), y: p.y.clamp(self.y, max_y) }
    }

    /// Whether `p` is on the rectangle (the right and bottom edges are outside, as in clamp).
    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.y >= self.y && p.x < self.x + self.w && p.y < self.y + self.h
    }
}

/// The screens one pointer can reach, in one coordinate space: the served output and the
/// extender screens placed beside it. The pointer lives in the union of the rectangles:
/// moving across an edge two rectangles share just works, and anything else (a gap, the
/// area above a shorter screen, the outside) is clamped to the nearest point of a listed
/// rectangle, never to one that is not in the list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Layout {
    rects: Vec<Rect>,
}

impl Layout {
    pub fn new(rects: Vec<Rect>) -> Self {
        Self { rects }
    }

    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// Whether `p` is on one of the rectangles.
    pub fn contains(&self, p: Point) -> bool {
        self.rects.iter().any(|r| r.contains(p))
    }

    /// `p` itself when it is on a rectangle, else the nearest point (last addressable pixel
    /// included, as [`Rect::clamp`]) on any rectangle; the first of equally near ones. An
    /// empty layout leaves `p` alone.
    pub fn clamp(&self, p: Point) -> Point {
        if self.contains(p) {
            return p;
        }
        let distance = |q: Point| (q.x - p.x).powi(2) + (q.y - p.y).powi(2);
        self.rects
            .iter()
            .map(|r| r.clamp(p))
            .min_by(|a, b| distance(*a).total_cmp(&distance(*b)))
            .unwrap_or(p)
    }
}

/// Where a new extender screen of `size` (width, height) goes: right of everything already
/// placed (`main` and `existing`), touching it and not overlapping, its top level with
/// `main`'s. Each further extender chains on the previous one.
pub fn place_right_of(main: Rect, existing: &[Rect], size: (f64, f64)) -> Rect {
    let edge = existing.iter().fold(main.x + main.w, |edge, r| edge.max(r.x + r.w));
    Rect { x: edge, y: main.y, w: size.0, h: size.1 }
}

/// [`place_right_of`] mirrored: left of everything already placed (`main` and `existing`),
/// touching it and not overlapping, its top level with `main`'s.
pub fn place_left_of(main: Rect, existing: &[Rect], size: (f64, f64)) -> Rect {
    let edge = existing.iter().fold(main.x, |edge, r| edge.min(r.x));
    Rect { x: edge - size.0, y: main.y, w: size.0, h: size.1 }
}

/// Where a new extender screen of `size` goes on `side` of `main`: [`place_right_of`] or
/// [`place_left_of`]. Screens on the other side are never in the way.
pub fn place_beside(main: Rect, existing: &[Rect], size: (f64, f64), side: ec_proto::msg::Side) -> Rect {
    match side {
        ec_proto::msg::Side::Right => place_right_of(main, existing, size),
        ec_proto::msg::Side::Left => place_left_of(main, existing, size),
    }
}

/// A relative move that leaves display `from` sideways onto a display that touches it there:
/// the point on that display at the same relative height (top to top, middle to middle,
/// bottom to bottom), so the whole shared side works even when the displays differ in
/// height. `None` when no display touches that side.
pub fn cross_sideways(displays: &[Rect], from: Rect, target: Point) -> Option<Point> {
    let right = target.x >= from.x + from.w;
    let left = target.x < from.x;
    if !right && !left {
        return None;
    }
    let edge = if right { from.x + from.w } else { from.x };
    let fy = ((target.y - from.y) / from.h).clamp(0.0, 1.0);
    // Displays that touch that side and overlap `from` vertically; with several stacked
    // there, the one level with the cursor (else the first).
    let touching: Vec<Rect> = displays
        .iter()
        .copied()
        .filter(|d| {
            let side = if right { d.x } else { d.x + d.w };
            (side - edge).abs() < 1.0 && d.y < from.y + from.h && d.y + d.h > from.y
        })
        .collect();
    let next = touching
        .iter()
        .copied()
        .find(|d| target.y >= d.y && target.y < d.y + d.h)
        .or_else(|| touching.first().copied())?;
    let x = if right { next.x + (target.x - edge) } else { next.x + next.w + (target.x - edge) };
    Some(next.clamp(Point { x, y: next.y + fy * next.h }))
}

/// Where a relative pointer move from `here` to `target` lands among `displays`: inside the
/// display under the cursor it stays as is; leaving it sideways it crosses at the same
/// relative height ([`cross_sideways`]); up or down onto another display it lands there; a
/// slanted move across a seam lands on the display beside or below, clamped; otherwise it
/// is clamped to the display under the cursor (or `fallback`).
pub fn land_move(displays: &[Rect], here: Point, target: Point, fallback: Rect) -> Point {
    let from = displays.iter().copied().find(|d| d.contains(here));
    if let Some(from) = from {
        if from.contains(target) {
            return target;
        }
        if let Some(p) = cross_sideways(displays, from, target) {
            return p;
        }
    }
    if displays.iter().any(|d| d.contains(target)) {
        return target;
    }
    let beside = Point { x: target.x, y: here.y };
    let below = Point { x: here.x, y: target.y };
    displays
        .iter()
        .copied()
        .find(|d| d.contains(beside) || d.contains(below))
        .or(from)
        .unwrap_or(fallback)
        .clamp(target)
}

/// CoreGraphics mouse event kinds the injector posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Moved,
    LeftDown,
    LeftUp,
    LeftDragged,
    RightDown,
    RightUp,
    RightDragged,
    OtherDown,
    OtherUp,
    OtherDragged,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    /// CoreGraphics button number: 0 left, 1 right, 2 middle, 3 and 4 the side buttons.
    pub button: u8,
    pub location: Point,
    pub delta: (f64, f64),
    pub click_count: i64,
    /// Held modifier flags, so shift-click and friends work.
    pub flags: u64,
}

/// The OS side of injection.
pub trait EventSink {
    /// Posts a key event. Modifier keys are posted as flags-changed events.
    fn key(&mut self, mac_keycode: u16, down: bool, is_modifier: bool, flags: u64);
    fn mouse(&mut self, event: MouseEvent);
    /// Pixel scroll: `dy` positive is up, `dx` positive is right (Sunshine passes both straight through).
    fn scroll(&mut self, dy: i32, dx: i32);
    /// Types up to [`MAX_TEXT_UNITS`] UTF-16 units as one key-down plus key-up.
    fn text(&mut self, utf16: &[u16]);
    fn cursor_location(&mut self) -> Point;
    fn display_bounds(&mut self) -> Rect;
    /// Where a pointer move to `target` may land. The default keeps it on this sink's
    /// display; a sink can let relative moves cross onto the OS's other displays.
    fn clamp_move(&mut self, target: Point) -> Point {
        self.display_bounds().clamp(target)
    }
    /// CoreGraphics pixels per scroll line of the event source (0 when unknown).
    fn pixels_per_line(&mut self) -> f64;
}

/// Lines per wheel detent from the mouse scroll speed slider (Sunshine `get_scroll_lines_per_detent`).
/// `scaling` is `com.apple.scrollwheel.scaling` (0..1, Apple's default 0.3125): 0 is one line
/// per detent, the default is five.
pub fn scroll_lines_per_detent(scaling: f64) -> i64 {
    let scale = if scaling.is_finite() { scaling.clamp(0.0, 1.0) } else { DEFAULT_SCROLLWHEEL_SCALING };
    let lines_per_scale = (DEFAULT_SCROLL_LINES_PER_DETENT as f64 - 1.0) / DEFAULT_SCROLLWHEEL_SCALING;
    ((1.0 + scale * lines_per_scale).ceil() as i64).max(1)
}

/// Pixels per line, rounded as Sunshine does, 10 when the source reports nothing.
pub fn pixels_per_line_or_default(reported: f64) -> i64 {
    if reported > 0.0 { (reported + 0.5) as i64 } else { 10 }
}

/// Scroll pixels for `amount` high-resolution units, plus the carried remainder in 1/120 pixel.
/// Sunshine truncates; carrying the remainder keeps small precision-wheel steps from vanishing.
pub fn scroll_pixels(amount: i64, pixels_per_line: i64, lines_per_detent: i64, carry: i64) -> (i64, i64) {
    let total = carry + amount * pixels_per_line.max(1) * lines_per_detent.max(1);
    let wheel = i64::from(WHEEL_DELTA);
    (total / wheel, total % wheel)
}

/// Absolute position inside `bounds` for a point given in a `ref_width` x `ref_height` space.
/// `None` when the reference size is zero.
pub fn scale_absolute(bounds: Rect, x: u16, y: u16, ref_width: u16, ref_height: u16) -> Option<Point> {
    if ref_width == 0 || ref_height == 0 {
        return None;
    }
    let fx = (f64::from(x) / f64::from(ref_width)).clamp(0.0, 1.0);
    let fy = (f64::from(y) / f64::from(ref_height)).clamp(0.0, 1.0);
    Some(bounds.clamp(Point { x: bounds.x + fx * bounds.w, y: bounds.y + fy * bounds.h }))
}

/// Splits text into UTF-16 chunks of at most `max` units without splitting a surrogate pair.
pub fn utf16_chunks(text: &str, max: usize) -> Vec<Vec<u16>> {
    let mut chunks = Vec::new();
    let mut cur: Vec<u16> = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let units = ch.encode_utf16(&mut buf);
        if cur.len() + units.len() > max {
            chunks.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(units);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

fn button_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

fn mouse_kind(index: usize, release: bool) -> MouseKind {
    match (index, release) {
        (0, false) => MouseKind::LeftDown,
        (0, true) => MouseKind::LeftUp,
        (1, false) => MouseKind::RightDown,
        (1, true) => MouseKind::RightUp,
        (_, false) => MouseKind::OtherDown,
        (_, true) => MouseKind::OtherUp,
    }
}

/// Key, button and scroll state of one injector. One `Injector` per client connection
/// is the intended use, so that [`Injector::release_all`] lifts exactly what that client holds.
pub struct Injector<S: EventSink> {
    sink: S,
    flags: u64,
    /// Mac key codes currently down, in press order.
    held_keys: Vec<u16>,
    held_buttons: [bool; 5],
    last_click: [[Option<Instant>; 2]; 5],
    lines_per_detent: i64,
    scroll_carry: [i64; 2],
}

impl<S: EventSink> Injector<S> {
    pub fn new(sink: S, scroll_scaling: f64) -> Self {
        Injector {
            sink,
            flags: 0,
            held_keys: Vec::new(),
            held_buttons: [false; 5],
            last_click: [[None; 2]; 5],
            lines_per_detent: scroll_lines_per_detent(scroll_scaling),
            scroll_carry: [0, 0],
        }
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    pub fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Currently held modifier flags (as posted with every event).
    pub fn flags(&self) -> u64 {
        self.flags
    }

    pub fn held_keys(&self) -> &[u16] {
        &self.held_keys
    }

    pub fn held_buttons(&self) -> [bool; 5] {
        self.held_buttons
    }

    /// Injects one client input. Returns false for events this injector does not handle
    /// (touch, unmapped keys, zero reference sizes).
    pub fn inject(&mut self, input: &Input) -> bool {
        self.inject_at(input, Instant::now())
    }

    pub fn inject_at(&mut self, input: &Input, now: Instant) -> bool {
        match input {
            // The client's `modifiers` byte is ignored on purpose: modifier state is
            // rebuilt from the key events themselves, as Sunshine does.
            Input::Key { key_code, action, .. } => self.key(*key_code, *action == KeyAction::Down),
            Input::MouseMove { dx, dy } => {
                let cur = self.sink.cursor_location();
                let target = Point { x: cur.x + f64::from(*dx), y: cur.y + f64::from(*dy) };
                self.post_move(target, cur);
                true
            }
            Input::MousePosition { x, y, ref_width, ref_height } => {
                let bounds = self.sink.display_bounds();
                match scale_absolute(bounds, *x, *y, *ref_width, *ref_height) {
                    Some(target) => {
                        let cur = self.sink.cursor_location();
                        // Already on this sink's display: no crossing logic for absolute moves.
                        self.post_event_at(target, target, cur);
                        true
                    }
                    None => false,
                }
            }
            Input::MouseButton { button, pressed } => {
                self.button(button_index(*button), !*pressed, now);
                true
            }
            Input::Scroll { amount, horizontal } => {
                self.scroll(i64::from(*amount), *horizontal);
                true
            }
            Input::Text(text) => {
                for chunk in utf16_chunks(text, MAX_TEXT_UNITS) {
                    self.sink.text(&chunk);
                }
                true
            }
            Input::Touch { .. } => false,
        }
    }

    fn key(&mut self, vk: u16, down: bool) -> bool {
        let Some(code) = keymap::mac_keycode(vk) else {
            return false;
        };
        let modifier = keymap::modifier_flags(code);
        if let Some(ModifierFlags { generic, device, all_devices }) = modifier {
            if down {
                self.flags |= generic | device;
            } else {
                self.flags &= !device;
                if self.flags & all_devices == 0 {
                    self.flags &= !generic;
                }
            }
        }
        if down {
            if !self.held_keys.contains(&code) {
                self.held_keys.push(code);
            }
        } else {
            self.held_keys.retain(|k| *k != code);
        }
        self.sink.key(code, down, modifier.is_some(), self.flags);
        true
    }

    fn drag_kind(&self) -> MouseKind {
        if self.held_buttons[0] {
            MouseKind::LeftDragged
        } else if self.held_buttons[1] {
            MouseKind::RightDragged
        } else if self.held_buttons[2..].iter().any(|b| *b) {
            MouseKind::OtherDragged
        } else {
            MouseKind::Moved
        }
    }

    fn drag_button(&self) -> u8 {
        self.held_buttons.iter().position(|b| *b).map_or(0, |i| i as u8)
    }

    fn post_move(&mut self, target: Point, previous: Point) {
        let location = self.sink.clamp_move(target);
        self.post_event_at(location, target, previous);
    }

    fn post_event_at(&mut self, location: Point, target: Point, previous: Point) {
        let ev = MouseEvent {
            kind: self.drag_kind(),
            button: self.drag_button(),
            location,
            // Deltas let games that read relative motion see the move.
            delta: (target.x - previous.x, target.y - previous.y),
            click_count: 0,
            flags: self.flags,
        };
        self.sink.mouse(ev);
    }

    fn button(&mut self, index: usize, release: bool, now: Instant) {
        self.held_buttons[index] = !release;
        let location = self.sink.cursor_location();
        let slot = &mut self.last_click[index][usize::from(release)];
        let click_count = match *slot {
            Some(prev) if now.saturating_duration_since(prev) < MULTICLICK_DELAY => 2,
            _ => 1,
        };
        *slot = Some(now);
        let ev = MouseEvent {
            kind: mouse_kind(index, release),
            button: index as u8,
            location,
            delta: (0.0, 0.0),
            click_count,
            flags: self.flags,
        };
        self.sink.mouse(ev);
    }

    fn scroll(&mut self, amount: i64, horizontal: bool) {
        if amount == 0 {
            return;
        }
        let ppl = pixels_per_line_or_default(self.sink.pixels_per_line());
        let axis = usize::from(horizontal);
        let (px, rest) = scroll_pixels(amount, ppl, self.lines_per_detent, self.scroll_carry[axis]);
        self.scroll_carry[axis] = rest;
        let px = px.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        if px == 0 {
            return;
        }
        if horizontal {
            self.sink.scroll(0, px);
        } else {
            self.sink.scroll(px, 0);
        }
    }

    /// Lifts every key and mouse button this injector holds down (newest key first), then
    /// clears the modifier flags. Call it when the client's session ends.
    pub fn release_all(&mut self) {
        let keys: Vec<u16> = self.held_keys.drain(..).rev().collect();
        for code in keys {
            let modifier = keymap::modifier_flags(code);
            if let Some(m) = modifier {
                self.flags &= !m.device;
                if self.flags & m.all_devices == 0 {
                    self.flags &= !m.generic;
                }
            }
            self.sink.key(code, false, modifier.is_some(), self.flags);
        }
        self.flags = 0;
        let now = Instant::now();
        for index in 0..self.held_buttons.len() {
            if self.held_buttons[index] {
                self.button(index, true, now);
            }
        }
        self.scroll_carry = [0, 0];
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn crossing_maps_the_whole_shared_side() {
        let main = Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 };
        let laptop = Rect { x: 2560.0, y: 0.0, w: 1920.0, h: 1080.0 };
        let displays = [main, laptop];
        let land = |here: (f64, f64), target: (f64, f64)| {
            land_move(&displays, Point { x: here.0, y: here.1 }, Point { x: target.0, y: target.1 }, main)
        };
        // Bottom of the monitor's right edge, below the laptop screen: lands near its bottom.
        let p = land((2559.0, 1400.0), (2565.0, 1400.0));
        assert!(laptop.contains(p) && (p.y - 1050.0).abs() < 1.0 && (p.x - 2565.0).abs() < 1e-9);
        // No jump between neighbouring rows: 1079 and 1080 on the monitor land next to each
        // other on the laptop (both scaled, not one 1:1 and one scaled).
        let a = land((2559.0, 1079.0), (2561.0, 1079.0));
        let b = land((2559.0, 1080.0), (2561.0, 1080.0));
        assert!((b.y - a.y).abs() < 1.0, "{a:?} {b:?}");
        // Middle to middle, and back to the same height.
        assert_eq!(land((2559.0, 720.0), (2561.0, 720.0)).y, 540.0);
        let back = land((2560.0, 540.0), (2555.0, 540.0));
        assert!(main.contains(back) && back.y == 720.0 && back.x == 2555.0);
        // The bottom of the laptop goes back to the bottom of the monitor.
        assert!(land((2560.0, 1079.0), (2555.0, 1079.0)).y > 1430.0);
        // A slanted move into the corner keeps its vertical step.
        assert_eq!(land((2559.0, 10.0), (2564.0, -10.0)).y, 0.0);
        // Inside a display nothing changes; off the left of the monitor it is clamped.
        assert_eq!(land((10.0, 10.0), (20.0, 15.0)), Point { x: 20.0, y: 15.0 });
        assert_eq!(land((0.0, 10.0), (-5.0, 10.0)), Point { x: 0.0, y: 10.0 });
    }

    #[test]
    fn crossing_needs_a_shared_side() {
        // A display below the monitor does not cross onto the laptop beside the monitor.
        let main = Rect { x: 0.0, y: 0.0, w: 2560.0, h: 1440.0 };
        let bottom = Rect { x: 0.0, y: 1440.0, w: 2560.0, h: 1080.0 };
        let laptop = Rect { x: 2560.0, y: 0.0, w: 1920.0, h: 1080.0 };
        let displays = [main, bottom, laptop];
        assert_eq!(cross_sideways(&displays, bottom, Point { x: 2565.0, y: 2000.0 }), None);
        let p = land_move(&displays, Point { x: 2559.0, y: 2000.0 }, Point { x: 2565.0, y: 2000.0 }, main);
        assert!(bottom.contains(p));
        // Straight down from the monitor onto the display below.
        let p = land_move(&displays, Point { x: 100.0, y: 1439.0 }, Point { x: 100.0, y: 1445.0 }, main);
        assert_eq!(p, Point { x: 100.0, y: 1445.0 });
    }

    #[test]
    fn rect_contains_matches_clamp() {
        let r = Rect { x: 2560.0, y: 0.0, w: 1920.0, h: 1080.0 };
        assert!(r.contains(Point { x: 2560.0, y: 0.0 }));
        assert!(r.contains(Point { x: 4479.0, y: 1079.0 }));
        assert!(!r.contains(Point { x: 4480.0, y: 10.0 }));
        assert!(!r.contains(Point { x: 2559.9, y: 10.0 }));
        assert!(r.contains(r.clamp(Point { x: 9999.0, y: -5.0 })));
    }

    use super::*;
    use crate::keymap::{flag, kvk};

    #[derive(Debug, PartialEq)]
    enum Ev {
        Key(u16, bool, bool, u64),
        Mouse(MouseEvent),
        Scroll(i32, i32),
        Text(Vec<u16>),
    }

    struct Rec {
        events: Vec<Ev>,
        cursor: Point,
        bounds: Rect,
        ppl: f64,
        /// How many moves went through `clamp_move` (the crossing logic).
        relative_moves: usize,
    }

    impl Rec {
        fn new() -> Self {
            Rec {
                events: Vec::new(),
                cursor: Point { x: 100.0, y: 100.0 },
                bounds: Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 },
                ppl: 10.0,
                relative_moves: 0,
            }
        }
    }

    impl EventSink for Rec {
        fn key(&mut self, code: u16, down: bool, is_mod: bool, flags: u64) {
            self.events.push(Ev::Key(code, down, is_mod, flags));
        }
        fn mouse(&mut self, ev: MouseEvent) {
            self.cursor = ev.location;
            self.events.push(Ev::Mouse(ev));
        }
        fn scroll(&mut self, dy: i32, dx: i32) {
            self.events.push(Ev::Scroll(dy, dx));
        }
        fn text(&mut self, utf16: &[u16]) {
            self.events.push(Ev::Text(utf16.to_vec()));
        }
        fn cursor_location(&mut self) -> Point {
            self.cursor
        }
        fn display_bounds(&mut self) -> Rect {
            self.bounds
        }
        fn clamp_move(&mut self, target: Point) -> Point {
            self.relative_moves += 1;
            self.bounds.clamp(target)
        }
        fn pixels_per_line(&mut self) -> f64 {
            self.ppl
        }
    }

    fn key(vk: u16, down: bool) -> Input {
        Input::Key { key_code: vk, action: if down { KeyAction::Down } else { KeyAction::Up }, modifiers: 0 }
    }

    fn injector() -> Injector<Rec> {
        Injector::new(Rec::new(), DEFAULT_SCROLLWHEEL_SCALING)
    }

    #[test]
    fn plain_key_posts_down_and_up_without_flags() {
        let mut inj = injector();
        assert!(inj.inject(&key(0x41, true)));
        assert!(inj.inject(&key(0x41, false)));
        assert_eq!(
            inj.sink().events,
            vec![Ev::Key(kvk::ANSI_A, true, false, 0), Ev::Key(kvk::ANSI_A, false, false, 0)]
        );
        assert!(inj.held_keys().is_empty());
    }

    #[test]
    fn unmapped_key_is_not_handled() {
        let mut inj = injector();
        assert!(!inj.inject(&key(0xAD, true)));
        assert!(inj.sink().events.is_empty());
    }

    #[test]
    fn modifier_flags_follow_both_sides() {
        let mut inj = injector();
        inj.inject(&key(0xA0, true)); // left shift
        inj.inject(&key(0xA1, true)); // right shift
        assert_eq!(inj.flags(), flag::SHIFT | flag::L_SHIFT | flag::R_SHIFT);
        inj.inject(&key(0xA0, false));
        assert_eq!(inj.flags(), flag::SHIFT | flag::R_SHIFT, "right shift still holds Shift");
        inj.inject(&key(0xA1, false));
        assert_eq!(inj.flags(), 0);
        let last = inj.sink().events.last().unwrap();
        assert_eq!(*last, Ev::Key(kvk::RIGHT_SHIFT, false, true, 0));
    }

    #[test]
    fn flags_ride_on_later_keys_and_clicks() {
        let mut inj = injector();
        inj.inject(&key(0x5B, true)); // Command
        inj.inject(&key(0x43, true)); // C
        let expect = flag::COMMAND | flag::L_CMD;
        assert_eq!(inj.sink().events[1], Ev::Key(kvk::ANSI_C, true, false, expect));
        inj.inject(&Input::MouseButton { button: MouseButton::Left, pressed: true });
        match &inj.sink().events[2] {
            Ev::Mouse(m) => assert_eq!(m.flags, expect),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn repeated_key_down_is_tracked_once() {
        let mut inj = injector();
        inj.inject(&key(0x41, true));
        inj.inject(&key(0x41, true));
        assert_eq!(inj.held_keys(), &[kvk::ANSI_A]);
    }

    #[test]
    fn absolute_mouse_scales_from_reference_size_into_the_display() {
        let mut inj = injector();
        inj.sink_mut().bounds = Rect { x: 1440.0, y: 0.0, w: 1280.0, h: 720.0 };
        // centre of a 1920x1080 reference space
        assert!(inj.inject(&Input::MousePosition { x: 960, y: 540, ref_width: 1920, ref_height: 1080 }));
        match &inj.sink().events[0] {
            Ev::Mouse(m) => {
                assert_eq!(m.kind, MouseKind::Moved);
                assert_eq!(m.location, Point { x: 2080.0, y: 360.0 });
            }
            e => panic!("{e:?}"),
        }
        // the far corner clamps to the last point of the display
        inj.inject(&Input::MousePosition { x: 1920, y: 1080, ref_width: 1920, ref_height: 1080 });
        match &inj.sink().events[1] {
            Ev::Mouse(m) => assert_eq!(m.location, Point { x: 2719.0, y: 719.0 }),
            e => panic!("{e:?}"),
        }
        assert!(!inj.inject(&Input::MousePosition { x: 1, y: 1, ref_width: 0, ref_height: 10 }));
        // Absolute positions are already on this display: they never cross to another one.
        assert_eq!(inj.sink().relative_moves, 0);
        inj.inject(&Input::MouseMove { dx: 5, dy: 0 });
        assert_eq!(inj.sink().relative_moves, 1);
    }

    #[test]
    fn relative_mouse_adds_to_the_cursor_and_clamps() {
        let mut inj = injector();
        inj.inject(&Input::MouseMove { dx: 30, dy: -20 });
        match &inj.sink().events[0] {
            Ev::Mouse(m) => {
                assert_eq!(m.location, Point { x: 130.0, y: 80.0 });
                assert_eq!(m.delta, (30.0, -20.0));
            }
            e => panic!("{e:?}"),
        }
        inj.inject(&Input::MouseMove { dx: -5000, dy: 5000 });
        match &inj.sink().events[1] {
            Ev::Mouse(m) => assert_eq!(m.location, Point { x: 0.0, y: 719.0 }),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn dragging_uses_the_held_button() {
        let mut inj = injector();
        inj.inject(&Input::MouseButton { button: MouseButton::Right, pressed: true });
        inj.inject(&Input::MouseMove { dx: 1, dy: 0 });
        match &inj.sink().events[1] {
            Ev::Mouse(m) => {
                assert_eq!(m.kind, MouseKind::RightDragged);
                assert_eq!(m.button, 1);
            }
            e => panic!("{e:?}"),
        }
        inj.inject(&Input::MouseButton { button: MouseButton::Right, pressed: false });
        inj.inject(&Input::MouseButton { button: MouseButton::Middle, pressed: true });
        inj.inject(&Input::MouseMove { dx: 1, dy: 0 });
        match inj.sink().events.last().unwrap() {
            Ev::Mouse(m) => assert_eq!(m.kind, MouseKind::OtherDragged),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn buttons_map_to_cg_numbers_and_kinds() {
        let mut inj = injector();
        for (b, kind, n) in [
            (MouseButton::Left, MouseKind::LeftDown, 0),
            (MouseButton::Right, MouseKind::RightDown, 1),
            (MouseButton::Middle, MouseKind::OtherDown, 2),
            (MouseButton::X1, MouseKind::OtherDown, 3),
            (MouseButton::X2, MouseKind::OtherDown, 4),
        ] {
            inj.inject(&Input::MouseButton { button: b, pressed: true });
            match inj.sink().events.last().unwrap() {
                Ev::Mouse(m) => {
                    assert_eq!((m.kind, m.button), (kind, n));
                }
                e => panic!("{e:?}"),
            }
        }
    }

    #[test]
    fn second_click_within_500ms_is_a_double_click() {
        let mut inj = injector();
        let t0 = Instant::now();
        let down = Input::MouseButton { button: MouseButton::Left, pressed: true };
        let up = Input::MouseButton { button: MouseButton::Left, pressed: false };
        inj.inject_at(&down, t0);
        inj.inject_at(&up, t0 + Duration::from_millis(50));
        inj.inject_at(&down, t0 + Duration::from_millis(300));
        inj.inject_at(&up, t0 + Duration::from_millis(350));
        inj.inject_at(&down, t0 + Duration::from_millis(2000));
        let counts: Vec<i64> = inj
            .sink()
            .events
            .iter()
            .map(|e| match e {
                Ev::Mouse(m) => m.click_count,
                e => panic!("{e:?}"),
            })
            .collect();
        assert_eq!(counts, vec![1, 1, 2, 2, 1]);
    }

    #[test]
    fn scroll_conversion_matches_sunshine() {
        // default slider: 5 lines per detent
        assert_eq!(scroll_lines_per_detent(DEFAULT_SCROLLWHEEL_SCALING), 5);
        assert_eq!(scroll_lines_per_detent(0.0), 1);
        assert_eq!(scroll_lines_per_detent(1.0), 14);
        assert_eq!(scroll_lines_per_detent(f64::NAN), 5);
        assert_eq!(scroll_lines_per_detent(7.0), 14, "clamped to the slider range");
        // one notch = 10 px/line * 5 lines
        assert_eq!(scroll_pixels(120, 10, 5, 0), (50, 0));
        assert_eq!(scroll_pixels(-120, 10, 5, 0), (-50, 0));
        assert_eq!(pixels_per_line_or_default(0.0), 10);
        assert_eq!(pixels_per_line_or_default(9.6), 10);
    }

    #[test]
    fn small_scroll_steps_accumulate_instead_of_vanishing() {
        let mut inj = injector();
        // 10 units = 10*10*5/120 = 4.16 px: whole pixels out, remainder carried
        for _ in 0..12 {
            inj.inject(&Input::Scroll { amount: 10, horizontal: false });
        }
        let total: i32 = inj
            .sink()
            .events
            .iter()
            .map(|e| match e {
                Ev::Scroll(dy, 0) => *dy,
                e => panic!("{e:?}"),
            })
            .sum();
        assert_eq!(total, 50, "12 * 10 units is exactly 120 * 10 * 5 / 120 px");
    }

    #[test]
    fn horizontal_scroll_uses_the_other_axis() {
        let mut inj = injector();
        inj.inject(&Input::Scroll { amount: 120, horizontal: true });
        assert_eq!(inj.sink().events, vec![Ev::Scroll(0, 50)]);
    }

    #[test]
    fn text_is_chunked_without_splitting_surrogate_pairs() {
        let chunks = utf16_chunks("héllo", 20);
        assert_eq!(chunks, vec!["héllo".encode_utf16().collect::<Vec<_>>()]);
        // 19 ASCII + one emoji (2 units): the emoji would straddle unit 20 and moves to the next chunk
        let text = format!("{}😀tail", "a".repeat(19));
        let chunks = utf16_chunks(&text, 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(String::from_utf16(&chunks[1]).unwrap(), "😀tail");
        for c in &chunks {
            assert!(c.len() <= 20);
            String::from_utf16(c).expect("every chunk is valid UTF-16");
        }
        assert!(utf16_chunks("", 20).is_empty());
        let long = "x".repeat(45);
        assert_eq!(utf16_chunks(&long, 20).iter().map(Vec::len).collect::<Vec<_>>(), vec![20, 20, 5]);
    }

    #[test]
    fn text_input_reaches_the_sink_in_chunks() {
        let mut inj = injector();
        inj.inject(&Input::Text("a".repeat(25)));
        assert_eq!(
            inj.sink()
                .events
                .iter()
                .map(|e| match e {
                    Ev::Text(t) => t.len(),
                    e => panic!("{e:?}"),
                })
                .collect::<Vec<_>>(),
            vec![20, 5]
        );
    }

    #[test]
    fn touch_is_not_handled() {
        let mut inj = injector();
        assert!(!inj.inject(&Input::Touch {
            phase: ec_proto::input::TouchPhase::Down,
            pointer_id: 1,
            x: 0.5,
            y: 0.5,
            pressure: 1.0
        }));
    }

    #[test]
    fn release_all_lifts_keys_newest_first_and_buttons() {
        let mut inj = injector();
        inj.inject(&key(0x11, true)); // Control
        inj.inject(&key(0x12, true)); // Alt
        inj.inject(&key(0x31, true)); // 1
        inj.inject(&Input::MouseButton { button: MouseButton::Left, pressed: true });
        inj.inject(&Input::MouseButton { button: MouseButton::X2, pressed: true });
        let before = inj.sink().events.len();
        inj.release_all();
        let ev = &inj.sink().events[before..];
        assert_eq!(
            ev[0],
            Ev::Key(kvk::ANSI_1, false, false, flag::CONTROL | flag::L_CTRL | flag::ALTERNATE | flag::L_ALT)
        );
        assert_eq!(ev[1], Ev::Key(kvk::OPTION, false, true, flag::CONTROL | flag::L_CTRL));
        assert_eq!(ev[2], Ev::Key(kvk::CONTROL, false, true, 0));
        match (&ev[3], &ev[4]) {
            (Ev::Mouse(a), Ev::Mouse(b)) => {
                assert_eq!((a.kind, a.button), (MouseKind::LeftUp, 0));
                assert_eq!((b.kind, b.button), (MouseKind::OtherUp, 4));
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(ev.len(), 5);
        assert!(inj.held_keys().is_empty());
        assert_eq!(inj.held_buttons(), [false; 5]);
        assert_eq!(inj.flags(), 0);
        // a second call does nothing
        inj.release_all();
        assert_eq!(inj.sink().events.len(), before + 5);
    }

    fn pt(x: f64, y: f64) -> Point {
        Point { x, y }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    /// The served output with two extenders chained on its right (the second a shorter one).
    fn chained() -> (Layout, [Rect; 3]) {
        let main = rect(0.0, 0.0, 2560.0, 1440.0);
        let first = place_right_of(main, &[], (1920.0, 1080.0));
        let second = place_right_of(main, &[first], (1280.0, 720.0));
        let rects = [main, first, second];
        (Layout::new(rects.to_vec()), rects)
    }

    #[test]
    fn layout_crosses_shared_edges_into_each_extender() {
        let (layout, [main, first, second]) = chained();
        assert_eq!(first, rect(2560.0, 0.0, 1920.0, 1080.0));
        assert_eq!(second, rect(4480.0, 0.0, 1280.0, 720.0));
        // Right edge of the output into extender 1, then on into extender 2: every point
        // is on a listed rectangle, so none is moved.
        for p in
            [pt(2559.0, 500.0), pt(2560.0, 500.0), pt(4479.0, 500.0), pt(4480.0, 500.0), pt(5759.0, 719.0)]
        {
            assert_eq!(layout.clamp(p), p, "{p:?}");
        }
        assert!(main.contains(pt(2559.0, 500.0)) && first.contains(pt(2560.0, 500.0)));
        assert!(first.contains(pt(4479.0, 500.0)) && second.contains(pt(4480.0, 500.0)));
        // The far edge of the last extender stops there.
        assert_eq!(layout.clamp(pt(6000.0, 500.0)), pt(5759.0, 500.0));
        assert_eq!(layout.clamp(pt(-30.0, 500.0)), pt(0.0, 500.0));
    }

    #[test]
    fn layout_clamps_above_and_below_a_shorter_extender() {
        let (layout, [main, first, second]) = chained();
        // Above everything: back to the top row.
        assert_eq!(layout.clamp(pt(5000.0, -40.0)), pt(5000.0, 0.0));
        // Below the shorter extender 2 (720 high), at its x: the nearest listed point is the
        // bottom of extender 2, not the taller screen beside it.
        let p = layout.clamp(pt(5000.0, 900.0));
        assert_eq!(p, pt(5000.0, 719.0));
        assert!(second.contains(p));
        // Below extender 1 (1080 high) at its x: its own bottom row.
        let p = layout.clamp(pt(3000.0, 1300.0));
        assert_eq!(p, pt(3000.0, 1079.0));
        assert!(first.contains(p));
        // Below the output, which is the tallest: its own bottom row.
        let p = layout.clamp(pt(100.0, 2000.0));
        assert_eq!(p, pt(100.0, 1439.0));
        assert!(main.contains(p));
        // Below extender 1 but just past the taller output's right edge: the output's last
        // column is nearer than extender 1's bottom row.
        let p = layout.clamp(pt(2570.0, 1300.0));
        assert_eq!(p, pt(2559.0, 1300.0));
        assert!(main.contains(p));
    }

    #[test]
    fn layout_never_enters_a_rect_that_is_not_listed() {
        let main = rect(0.0, 0.0, 1000.0, 800.0);
        let far = rect(3000.0, 0.0, 1000.0, 800.0);
        // A gap between the output and an extender that does not touch it.
        let layout = Layout::new(vec![main, far]);
        let gap = layout.clamp(pt(1500.0, 400.0));
        assert_eq!(gap, pt(999.0, 400.0));
        let gap = layout.clamp(pt(2600.0, 400.0));
        assert_eq!(gap, pt(3000.0, 400.0));
        // An unlisted rectangle inside that gap is never the result.
        let unlisted = rect(1200.0, 0.0, 1000.0, 800.0);
        for x in (0..4500).step_by(100) {
            for y in [-100.0, 0.0, 400.0, 799.0, 900.0] {
                let p = layout.clamp(pt(f64::from(x), y));
                assert!(layout.contains(p), "{p:?}");
                assert!(!unlisted.contains(p), "{p:?}");
            }
        }
        // Without extenders only the output; with nothing listed the point is left alone.
        let alone = Layout::new(vec![main]);
        assert_eq!(alone.clamp(pt(1500.0, 400.0)), pt(999.0, 400.0));
        assert_eq!(Layout::default().clamp(pt(1.0, 2.0)), pt(1.0, 2.0));
    }

    #[test]
    fn extenders_chain_to_the_right_without_overlap() {
        let main = rect(100.0, 50.0, 2560.0, 1440.0);
        let mut placed: Vec<Rect> = Vec::new();
        for size in [(1920.0, 1080.0), (1280.0, 720.0), (800.0, 600.0)] {
            let next = place_right_of(main, &placed, size);
            assert_eq!((next.y, next.w, next.h), (main.y, size.0, size.1));
            for other in placed.iter().chain([&main]) {
                assert!(next.x >= other.x + other.w, "{next:?} overlaps {other:?}");
            }
            placed.push(next);
        }
        assert_eq!(placed[0].x, 2660.0);
        assert_eq!(placed[1].x, 2660.0 + 1920.0);
        assert_eq!(placed[2].x, 2660.0 + 1920.0 + 1280.0);
        // Not placed in order: still beyond the rightmost one.
        assert_eq!(place_right_of(main, &[placed[1]], (10.0, 10.0)).x, placed[1].x + placed[1].w);
    }

    #[test]
    fn extenders_chain_to_the_left_without_overlap() {
        let main = rect(100.0, 50.0, 2560.0, 1440.0);
        let mut placed: Vec<Rect> = Vec::new();
        for size in [(1920.0, 1080.0), (1280.0, 720.0)] {
            let next = place_left_of(main, &placed, size);
            assert_eq!((next.y, next.w, next.h), (main.y, size.0, size.1));
            for other in placed.iter().chain([&main]) {
                assert!(next.x + next.w <= other.x, "{next:?} overlaps {other:?}");
            }
            placed.push(next);
        }
        // The 2nd touches the main output's left edge, the 3rd the 2nd's.
        assert_eq!(placed[0].x, 100.0 - 1920.0);
        assert_eq!(placed[1].x, 100.0 - 1920.0 - 1280.0);
    }

    #[test]
    fn left_and_right_extenders_do_not_push_each_other() {
        use ec_proto::msg::Side::{Left, Right};
        let main = rect(0.0, 0.0, 2560.0, 1440.0);
        let right = place_beside(main, &[], (1920.0, 1080.0), Right);
        let left = place_beside(main, &[right], (1280.0, 800.0), Left);
        assert_eq!((right.x, left.x), (2560.0, -1280.0));
        // A second one on each side chains on its own side only.
        let right2 = place_beside(main, &[right, left], (800.0, 600.0), Right);
        let left2 = place_beside(main, &[right, left, right2], (800.0, 600.0), Left);
        assert_eq!((right2.x, left2.x), (4480.0, -2080.0));
        assert!([right, left, right2, left2].iter().all(|r| r.y == main.y));
        // Left screens line up edge to edge, so the pointer crosses from the main output.
        let layout = Layout::new(vec![main, left, left2]);
        assert_eq!(layout.clamp(pt(-1.0, 100.0)), pt(-1.0, 100.0));
        assert!(left.contains(pt(-1.0, 100.0)) && left2.contains(pt(-1281.0, 100.0)));
    }
}
