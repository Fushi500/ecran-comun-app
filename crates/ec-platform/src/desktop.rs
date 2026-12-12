//! Desktop geometry shared by hosts that add monitors to a desktop: where a new monitor goes,
//! where relative pointer motion may go, and where an absolute position lands.

/// A rectangle in desktop pixels, `right` and `bottom` exclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, width: u32, height: u32) -> Self {
        let span = |start: i32, len: u32| start.saturating_add(i32::try_from(len).unwrap_or(i32::MAX));
        Rect { left, top, right: span(left, width), bottom: span(top, height) }
    }

    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    pub fn contains(&self, (x, y): (i32, i32)) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    pub fn overlaps(&self, other: &Rect) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }

    /// The point of this rectangle nearest to `point`. Call only on a non-empty rectangle.
    fn clamp(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (x.clamp(self.left, self.right - 1), y.clamp(self.top, self.bottom - 1))
    }
}

/// The top-left corner of a new `width` x `height` monitor: right of `primary` and of every
/// monitor in `others` that would be in its way, top edge aligned with the primary's. The
/// result overlaps none of them and never needs any of them moved.
pub fn right_of(primary: Rect, others: &[Rect], (width, height): (u32, u32)) -> (i32, i32) {
    let band = Rect::new(primary.right, primary.top, width, height);
    // Anything that reaches into the new monitor's rows and ends right of the primary's right
    // edge pushes it further right; repeat until nothing is in the way.
    let mut left = primary.right;
    loop {
        let candidate = Rect { left, right: band.right - band.left + left, ..band };
        let pushed = others.iter().filter(|r| !r.is_empty() && r.overlaps(&candidate)).map(|r| r.right).max();
        match pushed {
            Some(right) if right > left => left = right,
            _ => return (left, primary.top),
        }
    }
}

/// [`right_of`] mirrored: the top-left corner of a new `width` x `height` monitor left of
/// `primary` and of every monitor in `others` that would be in its way, top edge aligned
/// with the primary's.
pub fn left_of(primary: Rect, others: &[Rect], (width, height): (u32, u32)) -> (i32, i32) {
    let w = i32::try_from(width).unwrap_or(i32::MAX);
    // Anything that reaches into the new monitor's rows and starts left of the primary's left
    // edge pushes it further left; repeat until nothing is in the way.
    let mut right = primary.left;
    loop {
        let candidate = Rect::new(right.saturating_sub(w), primary.top, width, height);
        let pushed = others.iter().filter(|r| !r.is_empty() && r.overlaps(&candidate)).map(|r| r.left).min();
        match pushed {
            Some(left) if left < right => right = left,
            _ => return (right.saturating_sub(w), primary.top),
        }
    }
}

/// Where a new monitor goes on `side` of `primary`: [`right_of`] or [`left_of`].
pub fn beside(primary: Rect, others: &[Rect], size: (u32, u32), side: ec_proto::msg::Side) -> (i32, i32) {
    match side {
        ec_proto::msg::Side::Right => right_of(primary, others, size),
        ec_proto::msg::Side::Left => left_of(primary, others, size),
    }
}

/// Where relative pointer motion from `cursor` by (`dx`, `dy`) ends: the moved point if it lies
/// on one of `allowed`, else the nearest point of them. `None` when nothing is allowed.
pub fn move_within((x, y): (i32, i32), (dx, dy): (i32, i32), allowed: &[Rect]) -> Option<(i32, i32)> {
    let target = (x.saturating_add(dx), y.saturating_add(dy));
    allowed.iter().filter(|r| !r.is_empty()).map(|r| r.clamp(target)).min_by_key(|&(cx, cy)| {
        let (ex, ey) = (i64::from(cx) - i64::from(target.0), i64::from(cy) - i64::from(target.1));
        ex * ex + ey * ey
    })
}

/// Where the `screens` (display id, monitor name) are now, read from the active `monitors`
/// (name, rectangle). A screen whose monitor is not active is left out. Monitors move when
/// another one leaves the desktop, so a screen is followed by its name, never by where it was.
pub fn rects_by_name(screens: &[(u8, String)], monitors: &[(String, Rect)]) -> Vec<(u8, Rect)> {
    screens
        .iter()
        .filter_map(|(id, name)| {
            monitors
                .iter()
                .find(|(monitor, _)| monitor.eq_ignore_ascii_case(name))
                .map(|(_, rect)| (*id, *rect))
        })
        .collect()
}

/// The desktop pixel of `rect` that (`x`, `y`) in a `ref_width` x `ref_height` reference frame
/// names: 0 is the first pixel, `ref - 1` the last. `None` for an empty reference or rectangle.
pub fn scale_into(rect: Rect, [x, y, ref_width, ref_height]: [u16; 4]) -> Option<(i32, i32)> {
    fn axis(value: u16, reference: u16, start: i32, end: i32) -> Option<i32> {
        if reference == 0 || end <= start {
            return None;
        }
        let value = i64::from(value.min(reference - 1));
        let span = i64::from(end) - i64::from(start) - 1;
        Some((i64::from(start) + value * span / i64::from(reference.saturating_sub(1).max(1))) as i32)
    }
    Some((axis(x, ref_width, rect.left, rect.right)?, axis(y, ref_height, rect.top, rect.bottom)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Rect = Rect { left: 0, top: 0, right: 2560, bottom: 1440 };

    #[test]
    fn a_new_monitor_goes_right_of_the_primary_top_edges_aligned() {
        assert_eq!(right_of(PRIMARY, &[], (1920, 1080)), (2560, 0));
        // A monitor left of the primary is not in the way.
        assert_eq!(right_of(PRIMARY, &[Rect::new(-1920, 0, 1920, 1080)], (1920, 1080)), (2560, 0));
    }

    #[test]
    fn a_new_monitor_goes_right_of_monitors_in_its_way() {
        // A second real monitor right of the primary, and the first extender after it.
        let real = Rect::new(2560, 200, 1920, 1080);
        assert_eq!(right_of(PRIMARY, &[real], (1920, 1080)), (4480, 0));
        let first = Rect::new(4480, 0, 1920, 1080);
        let place = right_of(PRIMARY, &[real, first], (1280, 720));
        assert_eq!(place, (6400, 0));
        let new = Rect::new(place.0, place.1, 1280, 720);
        assert!(![PRIMARY, real, first].iter().any(|r| r.overlaps(&new)));
        // A monitor below the new one's rows is not in the way; one reaching into them is.
        assert_eq!(right_of(PRIMARY, &[Rect::new(2560, 1080, 1920, 1080)], (1920, 1080)), (2560, 0));
        assert_eq!(right_of(PRIMARY, &[Rect::new(2600, 1079, 100, 100)], (1920, 1080)), (2700, 0));
        // Pushed right by one, then into the way of one it did not reach before.
        let chain = [Rect::new(3000, 900, 500, 500), Rect::new(4000, 0, 100, 100)];
        assert_eq!(right_of(PRIMARY, &chain, (1000, 1080)), (4100, 0));
    }

    #[test]
    fn a_left_monitor_goes_left_of_the_primary_and_of_monitors_in_its_way() {
        assert_eq!(left_of(PRIMARY, &[], (1920, 1080)), (-1920, 0));
        // A monitor right of the primary is not in the way.
        assert_eq!(left_of(PRIMARY, &[Rect::new(2560, 0, 1920, 1080)], (1920, 1080)), (-1920, 0));
        // The second left one goes left of the first; a real one in the way pushes further.
        let first = Rect::new(-1920, 0, 1920, 1080);
        assert_eq!(left_of(PRIMARY, &[first], (1280, 720)), (-3200, 0));
        let real = Rect::new(-1000, 200, 1000, 1000);
        assert_eq!(left_of(PRIMARY, &[real], (1920, 1080)), (-2920, 0));
        // One below the new one's rows is not in the way.
        assert_eq!(left_of(PRIMARY, &[Rect::new(-1920, 1080, 1920, 1080)], (1920, 1080)), (-1920, 0));
        // Mixed: one on each side never pushes the other.
        let right = right_of(PRIMARY, &[first], (1920, 1080));
        assert_eq!(right, (2560, 0));
        assert_eq!(
            beside(PRIMARY, &[Rect::new(2560, 0, 1920, 1080)], (800, 600), ec_proto::msg::Side::Left),
            (-800, 0)
        );
    }

    #[test]
    fn relative_motion_crosses_onto_allowed_monitors_and_stops_at_their_edges() {
        let extender = Rect::new(2560, 0, 1920, 1080);
        let allowed = [PRIMARY, extender];
        // Right edge of the primary onto the extender.
        assert_eq!(move_within((2550, 500), (30, 0), &allowed), Some((2580, 500)));
        // Below the extender's bottom: stays on the primary, at its right edge.
        assert_eq!(move_within((2550, 1200), (30, 0), &allowed), Some((2559, 1200)));
        // Past the extender's right edge: stops there.
        assert_eq!(move_within((4470, 10), (100, -50), &allowed), Some((4479, 0)));
        // Only the primary allowed: clamped to it, as before.
        assert_eq!(move_within((2559, 0), (8, -3), &[PRIMARY]), Some((2559, 0)));
        assert_eq!(move_within((-50, 1439), (-1, 10), &[PRIMARY]), Some((0, 1439)));
        assert_eq!(move_within((0, 0), (1, 1), &[]), None);
    }

    #[test]
    fn screens_follow_their_monitor_after_another_one_leaves() {
        let screens = [(16, r"\\.\DISPLAY10".to_string()), (17, r"\\.\DISPLAY11".to_string())];
        let both = [
            (r"\\.\DISPLAY1".to_string(), PRIMARY),
            (r"\\.\DISPLAY10".to_string(), Rect::new(2560, 0, 1920, 1080)),
            (r"\\.\DISPLAY11".to_string(), Rect::new(4480, 0, 1280, 720)),
        ];
        assert_eq!(
            rects_by_name(&screens, &both),
            [(16, Rect::new(2560, 0, 1920, 1080)), (17, Rect::new(4480, 0, 1280, 720))]
        );
        // 16's monitor left and Windows closed the gap: 17 is found where it is now, and 16
        // is not served anywhere (not even at 17's old or new place).
        let moved = [
            (r"\\.\DISPLAY1".to_string(), PRIMARY),
            (r"\\.\display11".to_string(), Rect::new(2560, 0, 1280, 720)),
        ];
        assert_eq!(rects_by_name(&screens, &moved), [(17, Rect::new(2560, 0, 1280, 720))]);
        assert_eq!(rects_by_name(&[], &moved), []);
    }

    #[test]
    fn absolute_positions_land_on_the_named_rectangle() {
        let extender = Rect::new(2560, 0, 1920, 1080);
        assert_eq!(scale_into(extender, [0, 0, 1920, 1080]), Some((2560, 0)));
        assert_eq!(scale_into(extender, [1919, 1079, 1920, 1080]), Some((4479, 1079)));
        assert_eq!(scale_into(extender, [640, 360, 1280, 720]), Some((2560 + 960, 540)));
        assert_eq!(scale_into(extender, [5000, 5000, 1280, 720]), Some((4479, 1079)));
        assert_eq!(scale_into(extender, [1, 1, 0, 720]), None);
        assert_eq!(scale_into(Rect::default(), [1, 1, 10, 10]), None);
    }
}
