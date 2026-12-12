//! The picture-quality check (`scripts/quality/run.sh`).
//!
//! A host in pattern mode (`host --quality-pattern`) shows a fixed RGB page ([`pattern`])
//! that follows one timeline ([`state_at`]): still, a scroll at a constant speed, still
//! again, a short scroll during which the test client drops packets, then still. The top
//! [`HEADER`] rows stay in place, like an app's toolbar, and carry a [`Marker`] with the
//! phase and the scroll offset, so the compare step ([`compare`]) knows exactly which
//! reference picture each decoded frame shows. The marker changes only when the picture
//! moves: a still pattern is a still screen, and the host takes its idle path.

use std::time::Duration;

pub mod compare;
mod font;
pub mod metrics;
pub mod pattern;
pub mod shot;

/// The pattern's screen size.
pub const WIDTH: usize = 2560;
pub const HEIGHT: usize = 1440;
/// Rows at the top that never scroll; the marker is drawn there.
pub const HEADER: usize = 48;
/// Height of the page that scrolls under the header; it repeats past its end.
pub const PAGE_HEIGHT: usize = 2400;
/// Scroll speed in pixels per second.
pub const SCROLL_PX_PER_S: f64 = 1200.0;

/// Timeline, in seconds from the first frame.
pub const SCROLL_START_S: f64 = 2.0;
pub const SCROLL_END_S: f64 = 12.0;
pub const LOSS_SCROLL_START_S: f64 = 16.0;
pub const LOSS_SCROLL_END_S: f64 = 18.0;
/// The test client drops this share of the host's packets during the last [`LOSS_SECONDS`]
/// of the second scroll. It times the loss from the arrival of the first frame whose
/// marker shows that scroll (the scroll's start, as the client sees the host's clock), so
/// the loss ends when the still phase starts, and recovery is measured from there.
pub const LOSS_PERCENT: u32 = 5;
pub const LOSS_SECONDS: f64 = 1.0;
/// From the arrival of the first frame of the second scroll to the start of the loss.
pub const LOSS_AFTER_MARKER_S: f64 = LOSS_SCROLL_END_S - LOSS_SCROLL_START_S - LOSS_SECONDS;
/// How far the loss's start and end may be from where the timeline puts them for the T7
/// figure to count.
pub const LOSS_TOLERANCE_S: f64 = 0.02;
/// The static picture is taken this long after the first scroll stops.
pub const STATIC_AFTER_S: f64 = 3.0;
/// Seconds the test client runs: the timeline plus a few still seconds.
pub const RUN_SECONDS: u64 = 23;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Still at offset 0 from the first frame on.
    Warmup = 0,
    Scroll = 1,
    /// Still at offset 0 (the scroll ends exactly one page further on).
    Static = 2,
    /// Scroll with injected loss in its second half.
    LossScroll = 3,
    /// Still at offset 0 after the loss.
    Settle = 4,
}

impl Phase {
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Warmup,
            1 => Self::Scroll,
            2 => Self::Static,
            3 => Self::LossScroll,
            4 => Self::Settle,
            _ => return None,
        })
    }
}

/// What the pattern shows: the phase and how far the page has scrolled (even, so 4:2:0
/// chroma rows of the page line up with the screen's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marker {
    pub phase: Phase,
    pub offset: u16,
}

/// The pattern's state `elapsed` after its first frame.
pub fn state_at(elapsed: Duration) -> Marker {
    let t = elapsed.as_secs_f64();
    let scrolled = |start: f64| {
        let px = ((t - start) * SCROLL_PX_PER_S) as u64 & !1;
        (px % PAGE_HEIGHT as u64) as u16
    };
    if t < SCROLL_START_S {
        Marker { phase: Phase::Warmup, offset: 0 }
    } else if t < SCROLL_END_S {
        Marker { phase: Phase::Scroll, offset: scrolled(SCROLL_START_S) }
    } else if t < LOSS_SCROLL_START_S {
        Marker { phase: Phase::Static, offset: 0 }
    } else if t < LOSS_SCROLL_END_S {
        Marker { phase: Phase::LossScroll, offset: scrolled(LOSS_SCROLL_START_S) }
    } else {
        Marker { phase: Phase::Settle, offset: 0 }
    }
}

/// Marker cells: 16 px squares in one row of the header, black for 0 and white for 1.
pub const MARKER_CELL: usize = 16;
pub const MARKER_X: usize = 16;
pub const MARKER_Y: usize = 16;
const MARKER_BITS: usize = 32;
const SYNC_HEAD: u32 = 0b1010;
const SYNC_TAIL: u32 = 0b0101;

impl Marker {
    /// CRC-8 (polynomial 0x07) of the 16 data bits: any single wrong cell is caught.
    fn check(phase: u8, offset: u16) -> u32 {
        let data = ((offset & 0xFFF) << 4) | u16::from(phase & 0xF);
        let mut crc = 0u8;
        for byte in data.to_be_bytes() {
            crc ^= byte;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 { (crc << 1) ^ 0x07 } else { crc << 1 };
            }
        }
        u32::from(crc)
    }

    /// The 32 bits drawn, first cell first: sync, offset (12 bits), phase (4), check (8), sync.
    pub fn bits(self) -> u32 {
        let phase = self.phase as u8;
        (SYNC_HEAD << 28)
            | (u32::from(self.offset & 0xFFF) << 16)
            | (u32::from(phase) << 12)
            | (Self::check(phase, self.offset) << 4)
            | SYNC_TAIL
    }

    pub fn from_bits(bits: u32) -> Option<Self> {
        if bits >> 28 != SYNC_HEAD || bits & 0xF != SYNC_TAIL {
            return None;
        }
        let offset = ((bits >> 16) & 0xFFF) as u16;
        let phase = ((bits >> 12) & 0xF) as u8;
        if (bits >> 4) & 0xFF != Self::check(phase, offset) || usize::from(offset) >= PAGE_HEIGHT {
            return None;
        }
        Some(Self { phase: Phase::from_u8(phase)?, offset })
    }

    /// Whether marker cell `i` is white.
    pub fn cell(self, i: usize) -> bool {
        (self.bits() >> (MARKER_BITS - 1 - i)) & 1 == 1
    }

    /// Reads the marker from a luma plane (`stride` bytes per row): each cell's middle 8x8
    /// pixels, white above mid-gray.
    pub fn read(luma: &[u8], stride: usize) -> Option<Self> {
        Self::read_at(luma, stride, MARKER_X, MARKER_Y)
    }

    /// [`Marker::read`] on a plane whose first marker cell starts at (`x`, `y`), such as
    /// the marker strip cropped out of a frame.
    pub fn read_at(luma: &[u8], stride: usize, x: usize, y: usize) -> Option<Self> {
        let mut bits = 0u32;
        for i in 0..MARKER_BITS {
            let x0 = x + i * MARKER_CELL + MARKER_CELL / 4;
            let y0 = y + MARKER_CELL / 4;
            let mut sum = 0u32;
            for y in y0..y0 + MARKER_CELL / 2 {
                for x in x0..x0 + MARKER_CELL / 2 {
                    sum += u32::from(*luma.get(y * stride + x)?);
                }
            }
            let mean = sum / (MARKER_CELL as u32 / 2).pow(2);
            bits = (bits << 1) | u32::from(mean > 126);
        }
        Self::from_bits(bits)
    }
}

/// BT.709 limited-range Y, Cb, Cr (as 8-bit code values, unrounded) of an sRGB-coded pixel,
/// the conversion every host applies before encoding.
pub fn ycbcr(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0);
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb = (b - y) / 1.8556;
    let cr = (r - y) / 1.5748;
    (16.0 + 219.0 * y, 128.0 + 224.0 * cb, 128.0 + 224.0 * cr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_round_trip_and_reject_noise() {
        for phase in 0..5 {
            for offset in (0..PAGE_HEIGHT as u16).step_by(2) {
                let m = Marker { phase: Phase::from_u8(phase).unwrap(), offset };
                assert_eq!(Marker::from_bits(m.bits()), Some(m));
                // Any single flipped cell is caught.
                for bit in 0..32 {
                    assert_eq!(Marker::from_bits(m.bits() ^ (1 << bit)), None, "{m:?} bit {bit}");
                }
            }
        }
        assert_eq!(Marker::from_bits(0), None);
        assert_eq!(Marker::from_bits(u32::MAX), None);
    }

    #[test]
    fn marker_reads_back_from_a_luma_plane() {
        let m = Marker { phase: Phase::LossScroll, offset: 1234 };
        let mut luma = vec![128u8; WIDTH * HEADER];
        for i in 0..32 {
            let v = if m.cell(i) { 235 } else { 16 };
            for y in MARKER_Y..MARKER_Y + MARKER_CELL {
                for x in MARKER_X + i * MARKER_CELL..MARKER_X + (i + 1) * MARKER_CELL {
                    luma[y * WIDTH + x] = v;
                }
            }
        }
        assert_eq!(Marker::read(&luma, WIDTH), Some(m));
    }

    #[test]
    fn timeline_scrolls_whole_pages_and_ends_still() {
        let at = |s: f64| state_at(Duration::from_secs_f64(s));
        assert_eq!(at(0.0), Marker { phase: Phase::Warmup, offset: 0 });
        assert_eq!(at(2.5), Marker { phase: Phase::Scroll, offset: 600 });
        assert_eq!(at(4.0).offset, 0, "two seconds are one page");
        assert_eq!(at(12.0), Marker { phase: Phase::Static, offset: 0 });
        assert_eq!(at(17.0), Marker { phase: Phase::LossScroll, offset: 1200 });
        assert_eq!(at(18.0), Marker { phase: Phase::Settle, offset: 0 });
        for ms in (0..20_000).step_by(7) {
            assert_eq!(at(f64::from(ms) / 1000.0).offset % 2, 0);
        }
        const {
            assert!(
                LOSS_AFTER_MARKER_S > 0.5
                    && LOSS_SCROLL_START_S + LOSS_AFTER_MARKER_S + LOSS_SECONDS == LOSS_SCROLL_END_S
            )
        };
        const { assert!(SCROLL_END_S + STATIC_AFTER_S < LOSS_SCROLL_START_S) };
    }

    #[test]
    fn white_black_and_primaries_convert_to_bt709_limited_range() {
        let round = |(y, cb, cr): (f32, f32, f32)| (y.round() as i32, cb.round() as i32, cr.round() as i32);
        assert_eq!(round(ycbcr(255, 255, 255)), (235, 128, 128));
        assert_eq!(round(ycbcr(0, 0, 0)), (16, 128, 128));
        assert_eq!(round(ycbcr(255, 0, 0)), (63, 102, 240));
        assert_eq!(round(ycbcr(0, 0, 255)), (32, 240, 118));
    }
}
