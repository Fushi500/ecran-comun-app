//! The platform-independent half of a host cursor source: pixel conversion, shape sizing and
//! ids, and the change tracker that decides what a poller sends. The macOS poller
//! (`macos::cursor`) only reads the system and renders the image; everything it decides
//! lives here, so Linux and Windows build and test it too.

use crate::inject::Rect;

/// Largest cursor image the protocol accepts, per side.
pub const MAX_SHAPE_SIDE: u32 = 256;

/// A cursor image as the poller reads it: straight (not premultiplied) RGBA8, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeData {
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

impl ShapeData {
    /// Wraps `rgba` (`width * height * 4` bytes) and computes its id.
    pub fn new(width: u16, height: u16, hot_x: u16, hot_y: u16, rgba: Vec<u8>) -> Self {
        let id = shape_id(&rgba, width, height, hot_x, hot_y);
        ShapeData { id, width, height, hot_x, hot_y, rgba }
    }
}

/// What a poller delivers: a new image, or the cursor's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorEvent {
    Shape(ShapeData),
    State { x: u16, y: u16, ref_width: u16, ref_height: u16, shape_id: u32, visible: bool },
}

/// What happened to an event handed to the consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The consumer's queue is full: the event was dropped and is offered again next tick.
    Full,
    /// Nobody listens any more: the poller stops.
    Closed,
}

/// Where the cursor is, in the display's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelPosition {
    pub x: u16,
    pub y: u16,
    /// The display's pixel size, the reference of `x` and `y`.
    pub ref_width: u16,
    pub ref_height: u16,
    /// False when the point lies outside the display (`x` and `y` are then clamped to it).
    pub inside: bool,
}

/// Converts a global point (in points, the space of `CGEvent` locations) to the display's
/// pixels. `bounds` is the display's frame in global points; `width` and `height` its pixel
/// size. Points are mapped linearly, so a Retina display (2 pixels per point) doubles them.
pub fn point_to_pixel(x: f64, y: f64, bounds: Rect, width: u32, height: u32) -> Option<PixelPosition> {
    if !(bounds.w > 0.0 && bounds.h > 0.0 && width > 0 && height > 0 && x.is_finite() && y.is_finite()) {
        return None;
    }
    let ref_width = width.min(u32::from(u16::MAX)) as u16;
    let ref_height = height.min(u32::from(u16::MAX)) as u16;
    let (fx, fy) = ((x - bounds.x) / bounds.w, (y - bounds.y) / bounds.h);
    let inside = (0.0..1.0).contains(&fx) && (0.0..1.0).contains(&fy);
    let px = (fx * f64::from(ref_width)).floor().clamp(0.0, f64::from(ref_width - 1));
    let py = (fy * f64::from(ref_height)).floor().clamp(0.0, f64::from(ref_height - 1));
    Some(PixelPosition { x: px as u16, y: py as u16, ref_width, ref_height, inside })
}

/// The id of a shape: FNV-1a over the pixels, the size and the hot spot.
pub fn shape_id(rgba: &[u8], width: u16, height: u16, hot_x: u16, hot_y: u16) -> u32 {
    const OFFSET: u32 = 0x811c_9dc5;
    const PRIME: u32 = 0x0100_0193;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash = (hash ^ u32::from(b)).wrapping_mul(PRIME);
        }
    };
    for v in [width, height, hot_x, hot_y] {
        feed(&v.to_le_bytes());
    }
    feed(rgba);
    hash
}

/// The pixel size and hot spot a cursor image is rendered at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShapeTarget {
    pub width: u32,
    pub height: u32,
    pub hot_x: u16,
    pub hot_y: u16,
}

/// Size of a cursor of `points_w` x `points_h` points with its hot spot (in points from the
/// top left) at `scale` pixels per point, scaled down to at most [`MAX_SHAPE_SIDE`] per side.
/// `None` for an empty or non-finite image.
pub fn shape_target(points_w: f64, points_h: f64, hot_x: f64, hot_y: f64, scale: f64) -> Option<ShapeTarget> {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    if !(points_w.is_finite() && points_h.is_finite() && points_w > 0.0 && points_h > 0.0) {
        return None;
    }
    let (mut w, mut h) = (points_w * scale, points_h * scale);
    let max = f64::from(MAX_SHAPE_SIDE);
    let mut factor = scale;
    if w > max || h > max {
        let shrink = (max / w).min(max / h);
        w *= shrink;
        h *= shrink;
        factor *= shrink;
    }
    let width = (w.round() as u32).clamp(1, MAX_SHAPE_SIDE);
    let height = (h.round() as u32).clamp(1, MAX_SHAPE_SIDE);
    let hot = |v: f64, side: u32| -> u16 {
        let v = if v.is_finite() { v } else { 0.0 };
        (v * factor).round().clamp(0.0, f64::from(side - 1)) as u16
    };
    Some(ShapeTarget { width, height, hot_x: hot(hot_x, width), hot_y: hot(hot_y, height) })
}

/// Turns premultiplied RGBA8 (what a CoreGraphics bitmap context holds) into straight RGBA8.
pub fn unpremultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = u32::from(px[3]);
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// A 16x16 arrow, white inside and black at its edges, hot spot at the tip: what is sent when
/// the system's cursor image cannot be read.
pub fn fallback_arrow() -> ShapeData {
    const SIDE: usize = 16;
    let mut rgba = vec![0u8; SIDE * SIDE * 4];
    for y in 0..SIDE {
        let right = (y / 2).min(7);
        for x in 0..=right {
            let px = if x == 0 || x == right { [0, 0, 0, 255] } else { [255, 255, 255, 255] };
            rgba[(y * SIDE + x) * 4..][..4].copy_from_slice(&px);
        }
    }
    ShapeData::new(SIDE as u16, SIDE as u16, 0, 0, rgba)
}

/// Decides what to send. It remembers the last shape id and state that were delivered and
/// offers only what changed.
#[derive(Debug, Default)]
pub struct CursorTracker {
    sent_shape: Option<u32>,
    last_state: Option<CursorEvent>,
}

impl CursorTracker {
    /// Offers the current cursor to `deliver`: the shape first when its id changed, then the
    /// state when it differs from the last delivered one. A `Full` answer keeps the change
    /// pending for the next call. Returns false once the consumer is gone.
    pub fn step(
        &mut self,
        position: PixelPosition,
        visible: bool,
        shape: &ShapeData,
        mut deliver: impl FnMut(CursorEvent) -> Delivery,
    ) -> bool {
        if self.sent_shape != Some(shape.id) {
            match deliver(CursorEvent::Shape(shape.clone())) {
                Delivery::Sent => self.sent_shape = Some(shape.id),
                // A state must not name a shape the station has not got.
                Delivery::Full => return true,
                Delivery::Closed => return false,
            }
        }
        let visible = visible && position.inside;
        let (mut x, mut y) = (position.x, position.y);
        if !visible
            && let Some(CursorEvent::State { x: last_x, y: last_y, visible: false, .. }) = &self.last_state
        {
            // A hidden cursor that moves anywhere is not news.
            (x, y) = (*last_x, *last_y);
        }
        let state = CursorEvent::State {
            x,
            y,
            ref_width: position.ref_width,
            ref_height: position.ref_height,
            shape_id: shape.id,
            visible,
        };
        if self.last_state.as_ref() == Some(&state) {
            return true;
        }
        match deliver(state.clone()) {
            Delivery::Sent => {
                self.last_state = Some(state);
                true
            }
            Delivery::Full => true,
            Delivery::Closed => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETINA: Rect = Rect { x: 0.0, y: 0.0, w: 1512.0, h: 982.0 };

    fn pos(x: u16, y: u16, inside: bool) -> PixelPosition {
        PixelPosition { x, y, ref_width: 3024, ref_height: 1964, inside }
    }

    #[test]
    fn points_scale_to_the_display_pixels() {
        let p = point_to_pixel(756.0, 491.0, RETINA, 3024, 1964).unwrap();
        assert_eq!((p.x, p.y, p.ref_width, p.ref_height, p.inside), (1512, 982, 3024, 1964, true));
        let p = point_to_pixel(0.0, 0.0, RETINA, 3024, 1964).unwrap();
        assert_eq!((p.x, p.y, p.inside), (0, 0, true));
    }

    #[test]
    fn a_second_display_is_offset_by_its_origin() {
        let right = Rect { x: 1512.0, y: -200.0, w: 1920.0, h: 1080.0 };
        let p = point_to_pixel(1512.0 + 960.0, -200.0 + 540.0, right, 1920, 1080).unwrap();
        assert_eq!((p.x, p.y, p.inside), (960, 540, true));
    }

    #[test]
    fn points_outside_the_display_are_clamped_and_flagged() {
        let p = point_to_pixel(-5.0, 100.0, RETINA, 3024, 1964).unwrap();
        assert_eq!((p.x, p.inside), (0, false));
        let p = point_to_pixel(1512.0, 982.0, RETINA, 3024, 1964).unwrap();
        assert_eq!((p.x, p.y, p.inside), (3023, 1963, false));
    }

    #[test]
    fn degenerate_displays_and_points_give_nothing() {
        assert!(point_to_pixel(1.0, 1.0, RETINA, 0, 100).is_none());
        assert!(point_to_pixel(f64::NAN, 1.0, RETINA, 100, 100).is_none());
        assert!(point_to_pixel(1.0, 1.0, Rect { x: 0.0, y: 0.0, w: 0.0, h: 10.0 }, 100, 100).is_none());
    }

    #[test]
    fn ids_follow_pixels_size_and_hot_spot() {
        let a = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let id = shape_id(&a, 2, 1, 0, 0);
        assert_eq!(id, shape_id(&a.clone(), 2, 1, 0, 0));
        assert_ne!(id, shape_id(&a, 2, 1, 1, 0));
        assert_ne!(id, shape_id(&a, 1, 2, 0, 0));
        let mut b = a.clone();
        b[7] = 9;
        assert_ne!(id, shape_id(&b, 2, 1, 0, 0));
    }

    #[test]
    fn small_cursors_scale_by_the_backing_factor() {
        let t = shape_target(17.0, 23.0, 4.0, 3.0, 2.0).unwrap();
        assert_eq!((t.width, t.height, t.hot_x, t.hot_y), (34, 46, 8, 6));
    }

    #[test]
    fn large_cursors_shrink_to_the_limit_with_their_hot_spot() {
        let t = shape_target(400.0, 200.0, 200.0, 100.0, 2.0).unwrap();
        assert_eq!((t.width, t.height), (256, 128));
        assert_eq!((t.hot_x, t.hot_y), (128, 64));
        let t = shape_target(100.0, 400.0, 0.0, 0.0, 1.0).unwrap();
        assert_eq!((t.width, t.height), (64, 256));
    }

    #[test]
    fn the_hot_spot_stays_inside_the_image_and_bad_input_gives_nothing() {
        let t = shape_target(10.0, 10.0, 99.0, -4.0, 1.0).unwrap();
        assert_eq!((t.hot_x, t.hot_y), (9, 0));
        assert!(shape_target(0.0, 10.0, 0.0, 0.0, 1.0).is_none());
        assert!(shape_target(f64::NAN, 10.0, 0.0, 0.0, 1.0).is_none());
        // An unusable scale counts as 1.
        let t = shape_target(10.0, 10.0, 0.0, 0.0, 0.0).unwrap();
        assert_eq!((t.width, t.height), (10, 10));
    }

    #[test]
    fn unpremultiply_restores_straight_alpha() {
        let mut px = [64, 32, 0, 128, 10, 20, 30, 255, 9, 9, 9, 0];
        unpremultiply(&mut px);
        assert_eq!(px, [128, 64, 0, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn the_fallback_arrow_is_a_valid_shape() {
        let s = fallback_arrow();
        assert_eq!(s.rgba.len(), usize::from(s.width) * usize::from(s.height) * 4);
        assert_eq!(s.id, shape_id(&s.rgba, s.width, s.height, s.hot_x, s.hot_y));
    }

    /// Runs `step` and collects what was delivered, answering `answer`.
    fn run(
        t: &mut CursorTracker,
        p: PixelPosition,
        visible: bool,
        shape: &ShapeData,
        answer: Delivery,
    ) -> (Vec<CursorEvent>, bool) {
        let mut out = Vec::new();
        let go = t.step(p, visible, shape, |e| {
            out.push(e);
            answer
        });
        (out, go)
    }

    #[test]
    fn the_first_step_sends_the_shape_then_the_state_and_repeats_send_nothing() {
        let mut t = CursorTracker::default();
        let shape = fallback_arrow();
        let (out, _) = run(&mut t, pos(5, 6, true), true, &shape, Delivery::Sent);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], CursorEvent::Shape(s) if s.id == shape.id));
        assert!(matches!(&out[1], CursorEvent::State { x: 5, y: 6, visible: true, .. }));
        assert!(run(&mut t, pos(5, 6, true), true, &shape, Delivery::Sent).0.is_empty());
        let (out, _) = run(&mut t, pos(7, 6, true), true, &shape, Delivery::Sent);
        assert!(matches!(out.as_slice(), [CursorEvent::State { x: 7, .. }]));
    }

    #[test]
    fn a_new_shape_id_sends_the_shape_before_the_state() {
        let mut t = CursorTracker::default();
        let arrow = fallback_arrow();
        run(&mut t, pos(1, 1, true), true, &arrow, Delivery::Sent);
        let beam = ShapeData::new(1, 1, 0, 0, vec![0, 0, 0, 255]);
        let (out, _) = run(&mut t, pos(1, 1, true), true, &beam, Delivery::Sent);
        assert!(matches!(&out[0], CursorEvent::Shape(s) if s.id == beam.id));
        assert!(matches!(&out[1], CursorEvent::State { shape_id, .. } if *shape_id == beam.id));
    }

    #[test]
    fn a_full_queue_keeps_the_change_pending() {
        let mut t = CursorTracker::default();
        let shape = fallback_arrow();
        // The shape is refused: no state follows it.
        let (out, go) = run(&mut t, pos(1, 1, true), true, &shape, Delivery::Full);
        assert!(go);
        assert_eq!(out.len(), 1);
        // The shape goes through, the state is refused.
        let mut first = true;
        let mut sent = Vec::new();
        t.step(pos(1, 1, true), true, &shape, |e| {
            sent.push(e);
            if std::mem::take(&mut first) { Delivery::Sent } else { Delivery::Full }
        });
        assert_eq!(sent.len(), 2);
        // The shape was accepted, so only the state is offered again.
        let (out, _) = run(&mut t, pos(1, 1, true), true, &shape, Delivery::Sent);
        assert!(matches!(out.as_slice(), [CursorEvent::State { .. }]));
    }

    #[test]
    fn a_closed_consumer_stops_the_poller() {
        let mut t = CursorTracker::default();
        assert!(!run(&mut t, pos(1, 1, true), true, &fallback_arrow(), Delivery::Closed).1);
    }

    #[test]
    fn outside_the_display_the_cursor_is_hidden_and_moving_there_is_silent() {
        let mut t = CursorTracker::default();
        let shape = fallback_arrow();
        run(&mut t, pos(10, 10, true), true, &shape, Delivery::Sent);
        let (out, _) = run(&mut t, pos(0, 10, false), true, &shape, Delivery::Sent);
        assert!(matches!(out.as_slice(), [CursorEvent::State { visible: false, .. }]));
        assert!(run(&mut t, pos(0, 500, false), true, &shape, Delivery::Sent).0.is_empty());
        let (out, _) = run(&mut t, pos(30, 40, true), true, &shape, Delivery::Sent);
        assert!(matches!(out.as_slice(), [CursorEvent::State { x: 30, y: 40, visible: true, .. }]));
    }

    #[test]
    fn a_system_hidden_cursor_is_not_visible() {
        let mut t = CursorTracker::default();
        let (out, _) = run(&mut t, pos(3, 3, true), false, &fallback_arrow(), Delivery::Sent);
        assert!(matches!(&out[1], CursorEvent::State { visible: false, .. }));
    }
}
