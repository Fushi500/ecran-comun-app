//! Pure geometry of the cursor a station draws itself: how the video is fitted into the
//! window, how window points map to the host display and back, when the station moves its
//! own cursor to follow the host, how often positions are sent, and how a cursor image is
//! scaled with the picture. No OS calls, so it is tested on every platform.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A rectangle in window pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// Where a picture of `source_width` x `source_height` lands in a `width` x `height`
/// window: as large as fits, centred, aspect kept. The presenter draws the video here, so
/// the cursor mapping and the clip rectangle use this same function.
pub fn fit(source_width: i32, source_height: i32, width: u32, height: u32) -> Rect {
    let w = u64::from(width);
    let h = u64::from(height);
    let sw = u64::try_from(source_width.max(1)).unwrap_or(1);
    let sh = u64::try_from(source_height.max(1)).unwrap_or(1);
    let dw = w.min(h * sw / sh).max(1);
    let dh = h.min(w * sh / sw).max(1);
    let x = (w - dw.min(w)) / 2;
    let y = (h - dh.min(h)) / 2;
    Rect { left: x as i32, top: y as i32, right: (x + dw) as i32, bottom: (y + dh) as i32 }
}

/// A point on the host display, scaled to `ref_width` x `ref_height` like
/// `Input::MousePosition` and `CursorState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostPoint {
    pub x: u16,
    pub y: u16,
    pub ref_width: u16,
    pub ref_height: u16,
}

/// The host point under a window point. The point is clamped into the video rectangle.
/// `None` for an empty rectangle or a zero reference size.
pub fn window_to_host(video: Rect, ref_width: u16, ref_height: u16, wx: i32, wy: i32) -> Option<HostPoint> {
    let (w, h) = (i64::from(video.width()), i64::from(video.height()));
    if w <= 0 || h <= 0 || ref_width == 0 || ref_height == 0 {
        return None;
    }
    let dx = i64::from(wx - video.left).clamp(0, w - 1);
    let dy = i64::from(wy - video.top).clamp(0, h - 1);
    // The centre of the window pixel, so that host_to_window gives the same pixel back.
    let x = (2 * dx + 1) * i64::from(ref_width) / (2 * w);
    let y = (2 * dy + 1) * i64::from(ref_height) / (2 * h);
    Some(HostPoint {
        x: x.clamp(0, i64::from(ref_width) - 1) as u16,
        y: y.clamp(0, i64::from(ref_height) - 1) as u16,
        ref_width,
        ref_height,
    })
}

/// The window point where a host point is drawn; `None` for an empty rectangle or a zero
/// reference size. The result is inside the video rectangle.
pub fn host_to_window(video: Rect, p: HostPoint) -> Option<(i32, i32)> {
    let (w, h) = (i64::from(video.width()), i64::from(video.height()));
    if w <= 0 || h <= 0 || p.ref_width == 0 || p.ref_height == 0 {
        return None;
    }
    let dx = (2 * i64::from(p.x) + 1) * w / (2 * i64::from(p.ref_width));
    let dy = (2 * i64::from(p.y) + 1) * h / (2 * i64::from(p.ref_height));
    Some((video.left + dx.clamp(0, w - 1) as i32, video.top + dy.clamp(0, h - 1) as i32))
}

/// Host pixels of difference above which the station moves its own cursor to the host's.
pub const RECONCILE_PX: u32 = 4;
/// The station does not move its cursor within this time of the user moving it.
pub const RECONCILE_QUIET: Duration = Duration::from_millis(100);
/// The least time between two positions sent to the host.
pub const SEND_INTERVAL: Duration = Duration::from_millis(4);
/// How long sent positions are remembered: the host's answers to them arrive later and
/// must not be mistaken for the host moving the cursor itself.
const RECENT: Duration = Duration::from_millis(500);
const RECENT_MAX: usize = 256;

/// Whether `a` and `b` are at most `tolerance` host pixels apart on both axes, compared in
/// `b`'s reference space.
pub fn near(a: HostPoint, b: HostPoint, tolerance: u32) -> bool {
    if a.ref_width == 0 || a.ref_height == 0 {
        return false;
    }
    let ax = u64::from(a.x) * u64::from(b.ref_width) / u64::from(a.ref_width);
    let ay = u64::from(a.y) * u64::from(b.ref_height) / u64::from(a.ref_height);
    ax.abs_diff(u64::from(b.x)) <= u64::from(tolerance) && ay.abs_diff(u64::from(b.y)) <= u64::from(tolerance)
}

/// The positions this station sent to the host lately (the newest one is always kept).
#[derive(Debug, Default)]
pub struct SentLog {
    entries: VecDeque<(Instant, HostPoint)>,
}

impl SentLog {
    pub fn record(&mut self, now: Instant, p: HostPoint) {
        self.entries.push_back((now, p));
        while self.entries.len() > 1
            && (self.entries.len() > RECENT_MAX
                || self.entries.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) > RECENT))
        {
            self.entries.pop_front();
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn last(&self) -> Option<HostPoint> {
        self.entries.back().map(|(_, p)| *p)
    }

    /// Whether the host moved its cursor by itself: `state` is farther than [`RECONCILE_PX`]
    /// from the newest position sent and from every position sent in the last 500 ms (the
    /// host's answers to those), and the user did not move the mouse in the last
    /// [`RECONCILE_QUIET`]. With nothing sent yet the station is simply not where the host is.
    pub fn needs_reconcile(&self, state: HostPoint, now: Instant, last_local: Option<Instant>) -> bool {
        if last_local.is_some_and(|at| now.saturating_duration_since(at) < RECONCILE_QUIET) {
            return false;
        }
        !self.entries.iter().any(|(at, p)| {
            let recent = now.saturating_duration_since(*at) <= RECENT;
            (recent || Some(*p) == self.last()) && near(*p, state, RECONCILE_PX)
        })
    }
}

/// What to do about a position the host reported, see [`SentLog::reconcile_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconcile {
    /// The station's cursor is where the host's is (or the host is answering a position sent).
    Leave,
    /// Move the station's cursor to the host's now.
    Now,
    /// The host moved its cursor, but the user moved the mouse a moment ago: look again then.
    At(Instant),
}

impl SentLog {
    /// [`needs_reconcile`](Self::needs_reconcile) with the quiet time turned into a deadline: a
    /// host move that falls inside it is not lost, it waits until the mouse has been still for
    /// [`RECONCILE_QUIET`] (and is checked again then, as the user may have moved on).
    pub fn reconcile_plan(&self, state: HostPoint, now: Instant, last_local: Option<Instant>) -> Reconcile {
        if self.needs_reconcile(state, now, last_local) {
            return Reconcile::Now;
        }
        match last_local {
            Some(at)
                if now.saturating_duration_since(at) < RECONCILE_QUIET
                    && self.needs_reconcile(state, now, None) =>
            {
                Reconcile::At(at + RECONCILE_QUIET)
            }
            _ => Reconcile::Leave,
        }
    }
}

/// At most one value per [`SEND_INTERVAL`]: the first goes at once, the others wait and only
/// the latest of them is kept.
#[derive(Debug)]
pub struct Throttle<P: Copy> {
    last: Option<Instant>,
    pending: Option<P>,
}

impl<P: Copy> Default for Throttle<P> {
    fn default() -> Self {
        Self { last: None, pending: None }
    }
}

impl<P: Copy> Throttle<P> {
    /// A new value: `Some` when it can go now, otherwise it waits as the pending one.
    pub fn push(&mut self, now: Instant, value: P) -> Option<P> {
        if self.last.is_none_or(|at| now.saturating_duration_since(at) >= SEND_INTERVAL) {
            self.last = Some(now);
            self.pending = None;
            Some(value)
        } else {
            self.pending = Some(value);
            None
        }
    }

    /// When the waiting value may go; `None` when nothing waits.
    pub fn due(&self) -> Option<Instant> {
        self.pending.and(self.last).map(|at| at + SEND_INTERVAL)
    }

    /// The waiting value once its time has come.
    pub fn poll(&mut self, now: Instant) -> Option<P> {
        if self.due().is_some_and(|at| now >= at) { self.take(now) } else { None }
    }

    /// The waiting value now, whatever the time (before a click that must come after it).
    pub fn take(&mut self, now: Instant) -> Option<P> {
        let value = self.pending.take()?;
        self.last = Some(now);
        Some(value)
    }

    pub fn clear(&mut self) {
        self.pending = None;
        self.last = None;
    }
}

/// Size of a cursor image of `width` x `height` drawn at `num / den` of its size (at least
/// one pixel each side).
pub fn scaled_size(width: u16, height: u16, num: u32, den: u32) -> (u32, u32) {
    let den = u64::from(den.max(1));
    let side = |v: u16| ((u64::from(v) * u64::from(num) + den / 2) / den).clamp(1, 1024) as u32;
    (side(width), side(height))
}

/// The hot spot of a scaled cursor, kept inside the image.
pub fn scaled_hot_spot(hot: u16, scaled_side: u32, num: u32, den: u32) -> u32 {
    let den = u64::from(den.max(1));
    let h = (u64::from(hot) * u64::from(num) + den / 2) / den;
    u32::try_from(h).unwrap_or(u32::MAX).min(scaled_side.saturating_sub(1))
}

/// Resamples straight RGBA8 with bilinear filtering on premultiplied colour, so a soft edge
/// does not pick up the colour of fully transparent pixels. `rgba` must hold
/// `width * height * 4` bytes.
pub fn scale_rgba(rgba: &[u8], width: u32, height: u32, new_width: u32, new_height: u32) -> Vec<u8> {
    assert_eq!(rgba.len(), width as usize * height as usize * 4, "pixel buffer size");
    if (width, height) == (new_width, new_height) || width == 0 || height == 0 {
        return rgba.to_vec();
    }
    let px = |x: u32, y: u32| {
        let i = (y as usize * width as usize + x as usize) * 4;
        let a = f32::from(rgba[i + 3]) / 255.0;
        [f32::from(rgba[i]) * a, f32::from(rgba[i + 1]) * a, f32::from(rgba[i + 2]) * a, a * 255.0]
    };
    let mut out = Vec::with_capacity(new_width as usize * new_height as usize * 4);
    for oy in 0..new_height {
        let sy =
            ((oy as f32 + 0.5) * height as f32 / new_height as f32 - 0.5).clamp(0.0, (height - 1) as f32);
        let (y0, fy) = (sy.floor() as u32, sy.fract());
        let y1 = (y0 + 1).min(height - 1);
        for ox in 0..new_width {
            let sx =
                ((ox as f32 + 0.5) * width as f32 / new_width as f32 - 0.5).clamp(0.0, (width - 1) as f32);
            let (x0, fx) = (sx.floor() as u32, sx.fract());
            let x1 = (x0 + 1).min(width - 1);
            let (p00, p10, p01, p11) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
            let mix: [f32; 4] = std::array::from_fn(|c| {
                let top = p00[c] + (p10[c] - p00[c]) * fx;
                let bottom = p01[c] + (p11[c] - p01[c]) * fx;
                top + (bottom - top) * fy
            });
            let alpha = mix[3] / 255.0;
            for c in mix.iter().take(3) {
                let v = if alpha > 0.0 { c / alpha } else { 0.0 };
                out.push(v.round().clamp(0.0, 255.0) as u8);
            }
            out.push(mix[3].round().clamp(0.0, 255.0) as u8);
        }
    }
    out
}

/// The 1-bit AND mask of a cursor from straight RGBA8: a set bit where the pixel is fully
/// transparent, rows padded to 16 bits, top row first. Windows ignores the mask of a bitmap
/// that has alpha, but falls back to it when every alpha is zero.
pub fn transparency_mask(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let stride = (width as usize).div_ceil(16) * 2;
    let mut mask = vec![0u8; stride * height as usize];
    for y in 0..height as usize {
        for x in 0..width as usize {
            if rgba[(y * width as usize + x) * 4 + 3] == 0 {
                mask[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    mask
}

/// RGBA8 to BGRA8, the byte order of a Windows 32-bit bitmap.
pub fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    rgba.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hp(x: u16, y: u16) -> HostPoint {
        HostPoint { x, y, ref_width: 1920, ref_height: 1080 }
    }

    #[test]
    fn fit_letterboxes_and_pillarboxes() {
        // 16:9 video in a 16:10 window: bars above and below.
        assert_eq!(fit(1920, 1080, 1920, 1200), Rect { left: 0, top: 60, right: 1920, bottom: 1140 });
        // 4:3 video in a 16:9 window: bars left and right.
        assert_eq!(fit(1600, 1200, 1920, 1080), Rect { left: 240, top: 0, right: 1680, bottom: 1080 });
        // Same aspect fills the window.
        assert_eq!(fit(1280, 720, 1920, 1080), Rect { left: 0, top: 0, right: 1920, bottom: 1080 });
        // A degenerate source does not divide by zero.
        let r = fit(0, 0, 100, 100);
        assert!(r.width() >= 1 && r.height() >= 1);
    }

    #[test]
    fn window_and_host_points_round_trip_with_letterbox_offset() {
        let video = fit(1920, 1080, 1920, 1200);
        for (ref_w, ref_h) in [(1920, 1080), (1280, 720), (960, 540)] {
            for x in [0, 1, 17, 640, ref_w - 2, ref_w - 1] {
                for y in [0, 1, 99, ref_h / 2, ref_h - 1] {
                    let p = HostPoint { x, y, ref_width: ref_w, ref_height: ref_h };
                    let (wx, wy) = host_to_window(video, p).unwrap();
                    assert!(wx >= video.left && wx < video.right && wy >= video.top && wy < video.bottom);
                    assert_eq!(window_to_host(video, ref_w, ref_h, wx, wy), Some(p), "{p:?}");
                }
            }
        }
    }

    #[test]
    fn window_points_clamp_to_the_video_edges_exclusive() {
        let video = fit(1920, 1080, 1920, 1200);
        let top_left = window_to_host(video, 1920, 1080, -50, 0).unwrap();
        assert_eq!((top_left.x, top_left.y), (0, 0));
        let bottom_right = window_to_host(video, 1920, 1080, video.right, video.bottom).unwrap();
        assert_eq!((bottom_right.x, bottom_right.y), (1919, 1079));
        let far = window_to_host(video, 1920, 1080, 100_000, 100_000).unwrap();
        assert_eq!((far.x, far.y), (1919, 1079));
        // The last pixel inside maps to the last host pixel too.
        let last = window_to_host(video, 1920, 1080, video.right - 1, video.bottom - 1).unwrap();
        assert_eq!((last.x, last.y), (1919, 1079));
    }

    #[test]
    fn empty_video_or_zero_reference_maps_nothing() {
        let empty = Rect { left: 5, top: 5, right: 5, bottom: 9 };
        assert_eq!(window_to_host(empty, 1920, 1080, 5, 5), None);
        assert_eq!(host_to_window(empty, hp(1, 1)), None);
        let video = fit(1920, 1080, 1920, 1080);
        assert_eq!(window_to_host(video, 0, 1080, 1, 1), None);
        assert_eq!(window_to_host(video, 1920, 0, 1, 1), None);
        assert_eq!(host_to_window(video, HostPoint { x: 0, y: 0, ref_width: 0, ref_height: 10 }), None);
    }

    #[test]
    fn near_compares_in_the_states_reference_space() {
        let state = HostPoint { x: 100, y: 100, ref_width: 1920, ref_height: 1080 };
        // Same place expressed at half the reference size.
        let half = HostPoint { x: 50, y: 50, ref_width: 960, ref_height: 540 };
        assert!(near(half, state, 4));
        assert!(near(hp(104, 96), state, 4));
        assert!(!near(hp(105, 100), state, 4));
        assert!(!near(hp(100, 95), state, 4));
        assert!(!near(HostPoint { x: 1, y: 1, ref_width: 0, ref_height: 0 }, state, 4));
    }

    #[test]
    fn reconcile_needs_distance_and_a_quiet_mouse() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut sent = SentLog::default();
        // Nothing sent yet: the host's position wins, unless the user is moving the mouse.
        assert!(sent.needs_reconcile(hp(500, 500), ms(0), None));
        assert!(!sent.needs_reconcile(hp(500, 500), ms(50), Some(ms(0))));
        sent.record(ms(0), hp(100, 100));
        // The host answers where we are: no warp.
        assert!(!sent.needs_reconcile(hp(103, 100), ms(300), None));
        // The host moved the cursor by itself.
        assert!(sent.needs_reconcile(hp(300, 100), ms(300), None));
        // ... but not while the user moved the mouse in the last 100 ms ...
        assert!(!sent.needs_reconcile(hp(300, 100), ms(300), Some(ms(250))));
        // ... and again once the mouse has been still for 100 ms.
        assert!(sent.needs_reconcile(hp(300, 100), ms(350), Some(ms(250))));
    }

    #[test]
    fn a_host_move_inside_the_quiet_time_waits_for_its_end() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut sent = SentLog::default();
        sent.record(ms(0), hp(100, 100));
        // The user moved the mouse at 250 ms, the host jumped at 300 ms: look again at 350 ms.
        assert_eq!(sent.reconcile_plan(hp(300, 100), ms(300), Some(ms(250))), Reconcile::At(ms(350)));
        // At that time, with the mouse still, the warp happens.
        assert_eq!(sent.reconcile_plan(hp(300, 100), ms(350), Some(ms(250))), Reconcile::Now);
        // A mouse that moved again in between moves the deadline.
        assert_eq!(sent.reconcile_plan(hp(300, 100), ms(350), Some(ms(320))), Reconcile::At(ms(420)));
        // No wait for a host position that is only the answer to what was sent.
        assert_eq!(sent.reconcile_plan(hp(103, 100), ms(300), Some(ms(250))), Reconcile::Leave);
        assert_eq!(sent.reconcile_plan(hp(103, 100), ms(300), None), Reconcile::Leave);
        // Nothing sent yet and a moving mouse: wait too.
        assert_eq!(SentLog::default().reconcile_plan(hp(5, 5), ms(10), Some(ms(0))), Reconcile::At(ms(100)));
    }

    #[test]
    fn reconcile_ignores_the_hosts_late_answers_to_earlier_positions() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut sent = SentLog::default();
        sent.record(ms(0), hp(100, 100));
        sent.record(ms(40), hp(400, 100));
        // Long round trip: after the user stopped (100 ms quiet) the host still reports the
        // earlier position. That is an answer, not the host moving by itself.
        assert!(!sent.needs_reconcile(hp(100, 100), ms(160), Some(ms(40))));
        // An old position that was forgotten (older than 500 ms, not the newest) is not.
        sent.record(ms(800), hp(900, 100));
        assert!(sent.needs_reconcile(hp(100, 100), ms(1000), Some(ms(800))));
        // The newest position is kept however old it is.
        assert!(!sent.needs_reconcile(hp(900, 100), ms(60_000), None));
        sent.clear();
        assert_eq!(sent.last(), None);
    }

    #[test]
    fn throttle_sends_the_first_at_once_then_at_most_every_four_ms_with_the_latest() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut t = Throttle::<u32>::default();
        assert_eq!(t.push(ms(0), 1), Some(1));
        assert_eq!(t.push(ms(1), 2), None);
        assert_eq!(t.push(ms(2), 3), None);
        assert_eq!(t.due(), Some(ms(4)));
        assert_eq!(t.poll(ms(3)), None);
        assert_eq!(t.poll(ms(4)), Some(3), "only the latest waiting value goes");
        assert_eq!(t.poll(ms(9)), None);
        assert_eq!(t.due(), None);
        // After the wait, a new value goes at once.
        assert_eq!(t.push(ms(10), 4), Some(4));
        // A click flushes the waiting value whatever the time.
        assert_eq!(t.push(ms(11), 5), None);
        assert_eq!(t.take(ms(11)), Some(5));
        assert_eq!(t.take(ms(11)), None);
        // The flush counts as a send: the next value waits.
        assert_eq!(t.push(ms(12), 6), None);
        t.clear();
        assert_eq!(t.due(), None);
    }

    #[test]
    fn cursor_scaling_keeps_the_hot_spot_inside() {
        assert_eq!(scaled_size(32, 32, 1, 1), (32, 32));
        assert_eq!(scaled_size(32, 32, 1, 2), (16, 16));
        assert_eq!(scaled_size(32, 24, 3, 2), (48, 36));
        assert_eq!(scaled_size(1, 1, 1, 100), (1, 1));
        assert_eq!(scaled_hot_spot(31, 16, 1, 2), 15);
        assert_eq!(scaled_hot_spot(0, 16, 1, 2), 0);
        assert_eq!(scaled_hot_spot(40, 16, 1, 1), 15);
    }

    #[test]
    fn scale_rgba_keeps_size_and_does_not_bleed_transparent_colour() {
        // 2x2: left column opaque red, right column fully transparent with green RGB.
        let rgba = [255, 0, 0, 255, 0, 255, 0, 0, 255, 0, 0, 255, 0, 255, 0, 0];
        assert_eq!(scale_rgba(&rgba, 2, 2, 2, 2), rgba.to_vec());
        let up = scale_rgba(&rgba, 2, 2, 4, 4);
        assert_eq!(up.len(), 4 * 4 * 4);
        for p in up.chunks_exact(4) {
            if p[3] > 0 {
                assert_eq!((p[0], p[1], p[2]), (255, 0, 0), "no green from the transparent side");
            }
        }
        assert_eq!(up[3], 255);
        assert_eq!(up[(3) * 4 + 3], 0);
        let down = scale_rgba(&up, 4, 4, 1, 1);
        assert_eq!(down.len(), 4);
    }

    #[test]
    fn transparency_mask_sets_bits_for_transparent_pixels_with_padded_rows() {
        // 3x2: row 0 = opaque, clear, opaque; row 1 = all clear.
        let px = |a: u8| [9, 9, 9, a];
        let rgba: Vec<u8> = [px(255), px(0), px(7), px(0), px(0), px(0)].concat();
        let mask = transparency_mask(&rgba, 3, 2);
        assert_eq!(mask, vec![0b0100_0000, 0, 0b1110_0000, 0]);
    }

    #[test]
    fn bgra_swaps_red_and_blue_only() {
        assert_eq!(rgba_to_bgra(&[1, 2, 3, 4, 5, 6, 7, 8]), vec![3, 2, 1, 4, 7, 6, 5, 8]);
    }
}
