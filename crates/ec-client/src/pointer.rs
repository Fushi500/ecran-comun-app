//! The station's own pointer while the host's cursor is drawn here (absolute mode): local
//! motion becomes `Input::MousePosition` through the letterbox, at most every 4 ms with the
//! latest position winning, and the host's own moves are followed with a reconcile.
//!
//! The same rules as the Windows station (`ec_platform::cursor_map` holds the mapping and the
//! rate limit); this type has no SDL calls so the rules can be tested.

use std::time::Instant;

use ec_core::proto::input::Input;
use ec_platform::cursor_map::{self, HostPoint, Reconcile, Rect, SentLog, Throttle};

/// Where the host's picture is on the window (window coordinates, as SDL reports the mouse)
/// and how big the host's display is, while the host's cursor is drawn here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub video: Rect,
    pub ref_width: u16,
    pub ref_height: u16,
}

/// Absolute mode when a layout is set, otherwise the station sends relative motion.
#[derive(Debug, Default)]
pub struct Pointer {
    layout: Option<Layout>,
    sent: SentLog,
    throttle: Throttle<(i32, i32)>,
    /// The last window position seen, so a warp or a repeated event is not a local move.
    last_pos: Option<(i32, i32)>,
    /// When the user last moved the mouse.
    last_local: Option<Instant>,
    /// The host's position that fell in the quiet time after local motion, and when to look
    /// at it again.
    deferred: Option<(Instant, HostPoint)>,
}

impl Pointer {
    pub fn absolute(&self) -> bool {
        self.layout.is_some()
    }

    /// Sets (or clears) the layout. True when absolute mode starts now or its layout changed
    /// (a resized window, a new host resolution): the pointer must be put back on the host's
    /// cursor. Every entry, change and exit starts from a clean state, because positions in
    /// the old layout mean other places in the new one.
    pub fn set_layout(&mut self, layout: Option<Layout>) -> bool {
        let entering = layout.is_some() && self.layout != layout;
        if entering || layout.is_none() {
            self.sent.clear();
            self.throttle.clear();
            self.last_pos = None;
            self.last_local = None;
            self.deferred = None;
        }
        self.layout = layout;
        entering
    }

    /// The host moved its cursor to `host`. When that is not where this pointer is and the
    /// user is not moving the mouse, the window position to warp the pointer to.
    pub fn reconcile(&mut self, host: HostPoint, now: Instant) -> Option<(i32, i32)> {
        let layout = self.layout?;
        match self.sent.reconcile_plan(host, now, self.last_local) {
            Reconcile::Leave => {
                self.deferred = None;
                return None;
            }
            // The user is moving the mouse: the host's move is looked at when they stop.
            Reconcile::At(at) => {
                self.deferred = Some((at, host));
                return None;
            }
            Reconcile::Now => self.deferred = None,
        }
        let at = cursor_map::host_to_window(layout.video, host)?;
        // The motion event the warp causes finds the position known: not a local move.
        self.last_pos = Some(at);
        self.sent.record(now, host);
        self.throttle.clear();
        Some(at)
    }

    /// When a host move that waited for the mouse to be still is due to be looked at again.
    pub fn reconcile_due(&self) -> Option<Instant> {
        self.deferred.map(|(at, _)| at)
    }

    /// Looks at the deferred host move again if its time has come: the window position to
    /// warp the pointer to, if it is still needed.
    pub fn due_reconcile(&mut self, now: Instant) -> Option<(i32, i32)> {
        let (_, host) = self.deferred.filter(|(at, _)| *at <= now)?;
        self.deferred = None;
        self.reconcile(host, now)
    }

    /// A mouse position (window coordinates): the position to send now, if the rate limit
    /// allows it. Otherwise it waits in the throttle for [`Pointer::due_position`].
    pub fn moved(&mut self, x: i32, y: i32, now: Instant) -> Option<Input> {
        if !self.absolute() || self.last_pos == Some((x, y)) {
            return None;
        }
        self.last_pos = Some((x, y));
        self.last_local = Some(now);
        let point = self.throttle.push(now, (x, y))?;
        self.position(point, now)
    }

    /// The position that waited for the rate limit, once its time has come.
    pub fn due_position(&mut self, now: Instant) -> Option<Input> {
        let point = self.throttle.poll(now)?;
        self.position(point, now)
    }

    /// When a position is waiting for the rate limit.
    pub fn due(&self) -> Option<Instant> {
        self.throttle.due()
    }

    /// The position a click or scroll at `at` must be preceded by: where the mouse is now,
    /// or the position still waiting for the rate limit.
    pub fn before_click(&mut self, at: (i32, i32), now: Instant) -> Option<Input> {
        if !self.absolute() {
            return None;
        }
        if let Some(position) = self.moved(at.0, at.1, now) {
            return Some(position);
        }
        let point = self.throttle.take(now)?;
        self.position(point, now)
    }

    fn position(&mut self, (x, y): (i32, i32), now: Instant) -> Option<Input> {
        let layout = self.layout?;
        let p = cursor_map::window_to_host(layout.video, layout.ref_width, layout.ref_height, x, y)?;
        self.sent.record(now, p);
        Some(Input::MousePosition { x: p.x, y: p.y, ref_width: p.ref_width, ref_height: p.ref_height })
    }
}

/// A window coordinate from SDL (a float) as the integer the mapping works on.
pub fn window_coordinate(v: f32) -> i32 {
    v.floor() as i32
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn layout() -> Layout {
        // A 1920x1080 picture letterboxed on a 1920x1200 window, shown for a 1920x1080 display.
        Layout { video: cursor_map::fit(1920, 1080, 1920, 1200), ref_width: 1920, ref_height: 1080 }
    }

    fn pointer() -> Pointer {
        let mut p = Pointer::default();
        assert!(p.set_layout(Some(layout())));
        p
    }

    fn at(p: &Input) -> (u16, u16) {
        match p {
            Input::MousePosition { x, y, .. } => (*x, *y),
            other => panic!("not a position: {other:?}"),
        }
    }

    #[test]
    fn relative_mode_sends_no_positions() {
        let mut p = Pointer::default();
        assert!(!p.absolute());
        assert_eq!(p.moved(10, 10, Instant::now()), None);
        assert!(!p.set_layout(None));
    }

    #[test]
    fn positions_go_through_the_letterbox() {
        let mut p = pointer();
        let t0 = Instant::now();
        // The picture starts 60 px down the window.
        let first = p.moved(0, 60, t0).unwrap();
        assert_eq!(at(&first), (0, 0));
        let bottom = p.moved(1919, 1139, t0 + Duration::from_millis(10)).unwrap();
        assert_eq!(at(&bottom), (1919, 1079));
    }

    #[test]
    fn a_burst_sends_the_first_then_only_the_latest_every_four_ms() {
        let mut p = pointer();
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        assert!(p.moved(100, 100, ms(0)).is_some());
        assert_eq!(p.moved(200, 200, ms(1)), None);
        assert_eq!(p.moved(300, 300, ms(2)), None);
        assert_eq!(p.due(), Some(ms(4)));
        assert_eq!(p.due_position(ms(3)), None);
        let latest = p.due_position(ms(4)).unwrap();
        assert_eq!(at(&latest), (300, 300 - 60));
        assert_eq!(p.due(), None);
    }

    #[test]
    fn a_click_is_preceded_by_the_waiting_position() {
        let mut p = pointer();
        let t0 = Instant::now();
        assert!(p.moved(100, 100, t0).is_some());
        assert_eq!(p.moved(400, 400, t0 + Duration::from_millis(1)), None);
        // The click arrives at the same place as the waiting move: it goes out first.
        let before = p.before_click((400, 400), t0 + Duration::from_millis(2)).unwrap();
        assert_eq!(at(&before), (400, 400 - 60));
        // Nothing waits any more, and the same place sends nothing twice.
        assert_eq!(p.before_click((400, 400), t0 + Duration::from_millis(3)), None);
        assert_eq!(p.due(), None);
    }

    #[test]
    fn a_click_at_a_new_place_sends_that_place() {
        let mut p = pointer();
        let t0 = Instant::now();
        assert!(p.moved(100, 100, t0).is_some());
        let before = p
            .before_click((500, 600), t0 + Duration::from_millis(1))
            .unwrap_or_else(|| panic!("a click at a new place needs its position"));
        assert_eq!(at(&before), (500, 600 - 60));
    }

    #[test]
    fn the_hosts_own_move_warps_the_pointer_once_and_the_warp_is_not_a_local_move() {
        let mut p = pointer();
        let t0 = Instant::now();
        let host = HostPoint { x: 960, y: 540, ref_width: 1920, ref_height: 1080 };
        let (wx, wy) = p.reconcile(host, t0).unwrap();
        assert_eq!(cursor_map::window_to_host(layout().video, 1920, 1080, wx, wy), Some(host));
        // The motion event of the warp sends nothing and the host's answer asks for no warp.
        assert_eq!(p.moved(wx, wy, t0 + Duration::from_millis(1)), None);
        assert_eq!(p.reconcile(host, t0 + Duration::from_millis(30)), None);
    }

    #[test]
    fn the_host_does_not_pull_the_pointer_while_the_user_moves_it() {
        let mut p = pointer();
        let t0 = Instant::now();
        assert!(p.moved(100, 100, t0).is_some());
        let far = HostPoint { x: 1500, y: 900, ref_width: 1920, ref_height: 1080 };
        assert_eq!(p.reconcile(far, t0 + Duration::from_millis(50)), None);
        assert!(p.reconcile(far, t0 + Duration::from_millis(600)).is_some());
    }

    #[test]
    fn a_host_move_during_local_motion_is_followed_when_the_mouse_stops() {
        let mut p = pointer();
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        assert!(p.moved(100, 100, ms(0)).is_some());
        let far = HostPoint { x: 1500, y: 900, ref_width: 1920, ref_height: 1080 };
        // The host warped 50 ms after the user moved: not now, but at 100 ms.
        assert_eq!(p.reconcile(far, ms(50)), None);
        assert_eq!(p.reconcile_due(), Some(ms(100)));
        assert_eq!(p.due_reconcile(ms(99)), None);
        let (wx, wy) = p.due_reconcile(ms(100)).unwrap();
        assert_eq!(cursor_map::window_to_host(layout().video, 1920, 1080, wx, wy), Some(far));
        assert_eq!(p.reconcile_due(), None);
        // The mouse moving on pushes the deadline out instead of warping under the user.
        assert!(p.moved(300, 300, ms(200)).is_some());
        assert_eq!(p.reconcile(HostPoint { x: 10, y: 10, ..far }, ms(250)), None);
        assert!(p.moved(310, 310, ms(290)).is_some());
        assert_eq!(p.due_reconcile(ms(350)), None);
        assert_eq!(p.reconcile_due(), Some(ms(390)));
        assert!(p.due_reconcile(ms(390)).is_some());
    }

    #[test]
    fn every_entry_starts_clean() {
        let mut p = pointer();
        let t0 = Instant::now();
        assert!(p.moved(100, 100, t0).is_some());
        assert!(!p.set_layout(Some(layout())));
        assert_eq!(p.moved(100, 100, t0 + Duration::from_millis(1)), None);
        p.set_layout(None);
        assert!(p.set_layout(Some(layout())));
        assert!(p.moved(100, 100, t0 + Duration::from_millis(10)).is_some());
    }

    #[test]
    fn a_resized_window_starts_clean_and_puts_the_pointer_back_on_the_hosts_cursor() {
        let mut p = pointer();
        let t0 = Instant::now();
        // A burst in the old layout leaves a position waiting for the rate limit.
        assert!(p.moved(100, 100, t0).is_some());
        assert_eq!(p.moved(200, 200, t0 + Duration::from_millis(1)), None);
        assert!(p.due().is_some());
        // The fullscreen window grows to 2560x1440: the waiting old-layout position is gone.
        let bigger = Layout { video: cursor_map::fit(1920, 1080, 2560, 1440), ..layout() };
        assert!(p.set_layout(Some(bigger)));
        assert_eq!(p.due(), None);
        // The host's cursor at the centre is the centre of the new window, at once.
        let host = HostPoint { x: 960, y: 540, ref_width: 1920, ref_height: 1080 };
        assert_eq!(p.reconcile(host, t0 + Duration::from_millis(2)), Some((1280, 720)));
    }

    #[test]
    fn window_coordinates_round_down() {
        assert_eq!(window_coordinate(10.9), 10);
        assert_eq!(window_coordinate(-0.5), -1);
        assert_eq!(window_coordinate(7.0), 7);
    }
}
