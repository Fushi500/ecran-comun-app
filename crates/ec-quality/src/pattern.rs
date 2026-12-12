//! The test page and the frames made from it.
//!
//! The page is 2560 x [`PAGE_HEIGHT`] RGB pixels, top to bottom:
//! - rows 0-1199, text: 24 panels (4 columns of 6) with a different text and background
//!   color each (black, white, saturated colors, colored on colored), each with lines at
//!   9, 10, 11, 12, 13, 14, 16, 18, 20 and 24 px, anti-aliased;
//! - rows 1200-1599, fine lines: 1 px stripes, checkerboards, grids and diagonals, in black
//!   and white and in colors;
//! - rows 1600-1999, gradients: gray, red, green, blue and a hue sweep;
//! - rows 2000-2399, a "photo": smooth colored value noise with fine grain.
//!
//! Everything is computed from code, so it is the same on every machine.

use crate::font;
use crate::{HEADER, HEIGHT, MARKER_CELL, MARKER_X, MARKER_Y, Marker, PAGE_HEIGHT, WIDTH, ycbcr};

/// Page rows of the text section; the static metrics are taken on it.
pub const TEXT_ROWS: usize = 1200;
pub const TEXT_SIZES: [usize; 10] = [9, 10, 11, 12, 13, 14, 16, 18, 20, 24];

const PANEL_WIDTH: usize = 640;
const PANEL_HEIGHT: usize = 200;
const SENTENCES: [&str; 3] = [
    "The quick brown fox jumps over the lazy dog. 0123456789 (2560x1440) ",
    "Sphinx of black quartz, judge my vow! Pack my box with five dozen jugs. ",
    "Fix 1/2 + 3:4 - 5/6? Wavy lines, sharp edges, kerning: rn m il1 IO0 ",
];
/// (text, background) of each panel, column by column.
const PANELS: [([u8; 3], [u8; 3]); 24] = [
    ([0, 0, 0], [255, 255, 255]),
    ([255, 255, 255], [0, 0, 0]),
    ([220, 0, 0], [255, 255, 255]),
    ([0, 0, 220], [255, 255, 255]),
    ([0, 140, 0], [255, 255, 255]),
    ([128, 128, 128], [255, 255, 255]),
    ([255, 220, 0], [0, 0, 0]),
    ([0, 220, 255], [0, 0, 0]),
    ([255, 0, 255], [0, 0, 0]),
    ([255, 64, 64], [0, 0, 0]),
    ([64, 255, 64], [0, 0, 0]),
    ([96, 128, 255], [0, 0, 0]),
    ([0, 0, 255], [255, 255, 0]),
    ([255, 0, 0], [0, 255, 255]),
    ([255, 255, 255], [0, 64, 200]),
    ([255, 255, 255], [200, 0, 0]),
    ([0, 0, 0], [255, 200, 0]),
    ([255, 255, 0], [0, 0, 160]),
    ([255, 0, 0], [0, 0, 255]),
    ([0, 255, 0], [255, 0, 255]),
    ([40, 40, 40], [230, 230, 230]),
    ([200, 200, 200], [30, 30, 30]),
    ([0, 100, 200], [240, 240, 240]),
    ([230, 120, 0], [20, 20, 40]),
];
const HEADER_BACKGROUND: [u8; 3] = [128, 128, 128];

/// The page and the fixed header, in RGB.
pub struct Page {
    rgb: Vec<u8>,
    header: Vec<u8>,
}

impl Page {
    pub fn new() -> Self {
        let mut rgb = vec![0u8; WIDTH * PAGE_HEIGHT * 3];
        draw_text(&mut rgb);
        draw_lines(&mut rgb);
        draw_gradients(&mut rgb);
        draw_photo(&mut rgb);
        let mut header = Vec::with_capacity(WIDTH * HEADER * 3);
        for _ in 0..WIDTH * HEADER {
            header.extend_from_slice(&HEADER_BACKGROUND);
        }
        let title: Vec<char> = "ecran-comun picture quality pattern".chars().collect();
        draw_line(&mut header, MARKER_X + 32 * MARKER_CELL + 32, 12, 24, &title, [255, 255, 255], 1200);
        Self { rgb, header }
    }

    /// RGB of page row `row`.
    pub fn row(&self, row: usize) -> &[u8] {
        &self.rgb[row * WIDTH * 3..(row + 1) * WIDTH * 3]
    }

    /// RGB of the header with `marker` drawn in.
    pub fn header(&self, marker: Marker) -> Vec<u8> {
        let mut header = self.header.clone();
        for i in 0..32 {
            let v = if marker.cell(i) { 255 } else { 0 };
            for y in MARKER_Y..MARKER_Y + MARKER_CELL {
                let start = (y * WIDTH + MARKER_X + i * MARKER_CELL) * 3;
                header[start..start + MARKER_CELL * 3].fill(v);
            }
        }
        header
    }

    /// RGB of screen row `y` (below the header) at scroll `offset`.
    pub fn screen_row(&self, offset: u16, y: usize) -> &[u8] {
        self.row(page_row(offset, y))
    }

    /// The frame for `marker` as XRGB8888 (bytes B, G, R, X), the Linux capture format.
    pub fn xrgb(&self, marker: Marker) -> Vec<u8> {
        let header = self.header(marker);
        let mut out = Vec::with_capacity(WIDTH * HEIGHT * 4);
        for y in 0..HEIGHT {
            let row = if y < HEADER {
                &header[y * WIDTH * 3..(y + 1) * WIDTH * 3]
            } else {
                self.screen_row(marker.offset, y)
            };
            for px in row.chunks_exact(3) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        out
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

/// The page row shown on screen row `y` (at or below the header).
pub fn page_row(offset: u16, y: usize) -> usize {
    (usize::from(offset) + y - HEADER) % PAGE_HEIGHT
}

/// Packed NV12 (BT.709 video range) of the page, for hosts whose capture delivers `420v`.
/// Chroma is the mean of each 2x2 block.
pub struct PageNv12 {
    page: Page,
    y: Vec<u8>,
    uv: Vec<u8>,
}

impl PageNv12 {
    pub fn new() -> Self {
        let page = Page::new();
        let (y, uv) = to_nv12(&page.rgb, PAGE_HEIGHT);
        Self { page, y, uv }
    }

    /// Fills packed planes (`WIDTH` bytes per row) for `marker`.
    pub fn frame(&self, marker: Marker, y_out: &mut [u8], uv_out: &mut [u8]) {
        let (hy, huv) = to_nv12(&self.page.header(marker), HEADER);
        y_out[..WIDTH * HEADER].copy_from_slice(&hy);
        uv_out[..WIDTH * HEADER / 2].copy_from_slice(&huv);
        for y in HEADER..HEIGHT {
            let p = page_row(marker.offset, y);
            y_out[y * WIDTH..(y + 1) * WIDTH].copy_from_slice(&self.y[p * WIDTH..(p + 1) * WIDTH]);
        }
        // Offsets and the header height are even, so chroma rows map one to one.
        for cy in HEADER / 2..HEIGHT / 2 {
            let p = page_row(marker.offset, cy * 2) / 2;
            uv_out[cy * WIDTH..(cy + 1) * WIDTH].copy_from_slice(&self.uv[p * WIDTH..(p + 1) * WIDTH]);
        }
    }
}

impl Default for PageNv12 {
    fn default() -> Self {
        Self::new()
    }
}

fn to_nv12(rgb: &[u8], rows: usize) -> (Vec<u8>, Vec<u8>) {
    let mut y = vec![0u8; WIDTH * rows];
    let mut uv = vec![0u8; WIDTH * rows / 2];
    for cy in 0..rows / 2 {
        for cx in 0..WIDTH / 2 {
            let (mut cb, mut cr) = (0.0, 0.0);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let (row, col) = (cy * 2 + dy, cx * 2 + dx);
                let i = (row * WIDTH + col) * 3;
                let (l, b, r) = ycbcr(rgb[i], rgb[i + 1], rgb[i + 2]);
                y[row * WIDTH + col] = l.round() as u8;
                cb += b;
                cr += r;
            }
            uv[cy * WIDTH + cx * 2] = (cb / 4.0).round() as u8;
            uv[cy * WIDTH + cx * 2 + 1] = (cr / 4.0).round() as u8;
        }
    }
    (y, uv)
}

/// Full-resolution reference planes of the page (rounded BT.709 limited range): what a
/// perfect 4:4:4 picture would decode to.
pub struct Reference {
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
}

impl Reference {
    pub fn new(page: &Page) -> Self {
        let n = WIDTH * PAGE_HEIGHT;
        let (mut y, mut cb, mut cr) = (Vec::with_capacity(n), Vec::with_capacity(n), Vec::with_capacity(n));
        for px in page.rgb.chunks_exact(3) {
            let (l, b, r) = ycbcr(px[0], px[1], px[2]);
            y.push(l.round() as u8);
            cb.push(b.round() as u8);
            cr.push(r.round() as u8);
        }
        Self { y, cb, cr }
    }

    /// Screen rows `HEADER..HEIGHT` at `offset`, as packed planes (`WIDTH` per row): Y, Cb, Cr.
    pub fn screen(&self, offset: u16) -> [Vec<u8>; 3] {
        [&self.y, &self.cb, &self.cr].map(|plane| {
            let mut out = Vec::with_capacity(WIDTH * (HEIGHT - HEADER));
            for y in HEADER..HEIGHT {
                let p = page_row(offset, y);
                out.extend_from_slice(&plane[p * WIDTH..(p + 1) * WIDTH]);
            }
            out
        })
    }
}

fn put(rgb: &mut [u8], x: usize, y: usize, c: [u8; 3]) {
    let i = (y * WIDTH + x) * 3;
    rgb[i..i + 3].copy_from_slice(&c);
}

fn fill(rgb: &mut [u8], x0: usize, y0: usize, w: usize, h: usize, c: [u8; 3]) {
    for y in y0..y0 + h {
        for x in x0..x0 + w {
            put(rgb, x, y, c);
        }
    }
}

/// One anti-aliased line of `text`, `size` px tall, from (x0, y0), at most `max_width` px
/// wide, over what is already there (4x4 samples per pixel). Rows are `WIDTH` pixels.
fn draw_line(
    rgb: &mut [u8],
    x0: usize,
    y0: usize,
    size: usize,
    text: &[char],
    fg: [u8; 3],
    max_width: usize,
) {
    let unit = size as f64 / 8.0;
    let chars = ((max_width as f64) / (6.0 * unit)).floor() as usize;
    let text = &text[..chars.min(text.len())];
    let width = (text.len() as f64 * 6.0 * unit).ceil() as usize;
    for py in 0..size {
        for px in 0..width {
            let mut covered = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let ux = ((px as f64 + (f64::from(sx) + 0.5) / 4.0) / unit) as usize;
                    let uy = ((py as f64 + (f64::from(sy) + 0.5) / 4.0) / unit) as usize;
                    covered += u32::from(font::ink(text, ux, uy));
                }
            }
            if covered == 0 {
                continue;
            }
            let i = ((y0 + py) * WIDTH + x0 + px) * 3;
            for c in 0..3 {
                let bg = f64::from(rgb[i + c]);
                let v = bg + (f64::from(fg[c]) - bg) * f64::from(covered) / 16.0;
                rgb[i + c] = v.round() as u8;
            }
        }
    }
}

fn draw_text(rgb: &mut [u8]) {
    let sentences: Vec<Vec<char>> = SENTENCES.iter().map(|s| s.repeat(4).chars().collect()).collect();
    for (n, (fg, bg)) in PANELS.iter().enumerate() {
        let (x0, y0) = ((n / 6) * PANEL_WIDTH, (n % 6) * PANEL_HEIGHT);
        fill(rgb, x0, y0, PANEL_WIDTH, PANEL_HEIGHT, *bg);
        let mut y = y0 + 8;
        for (line, size) in TEXT_SIZES.iter().enumerate() {
            let text = &sentences[(n + line) % sentences.len()];
            draw_line(rgb, x0 + 12, y, *size, text, *fg, PANEL_WIDTH - 24);
            y += size + 4;
        }
    }
}

fn draw_lines(rgb: &mut [u8]) {
    const TILE: usize = 320;
    let (black, white) = ([0, 0, 0], [255, 255, 255]);
    let (red, green, blue, magenta) = ([255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 0, 255]);
    let pick = |on: bool, a: [u8; 3], b: [u8; 3]| if on { a } else { b };
    for y in 0..400usize {
        for x in 0..WIDTH {
            let tx = x % TILE;
            let c = match x / TILE {
                0 => pick(y.is_multiple_of(2), black, white),
                1 => pick(tx.is_multiple_of(2), black, white),
                2 => pick((tx + y).is_multiple_of(2), black, white),
                3 => pick(tx.is_multiple_of(8) || y.is_multiple_of(8), black, white),
                4 => pick(y.is_multiple_of(2), red, blue),
                5 => pick(tx.is_multiple_of(2), red, green),
                6 => pick((tx / 2 + y / 2).is_multiple_of(2), magenta, green),
                _ => pick((tx + y).is_multiple_of(6) || (tx + 400 - y).is_multiple_of(9), black, white),
            };
            put(rgb, x, TEXT_ROWS + y, c);
        }
    }
}

fn hue(h: f64) -> [u8; 3] {
    let h = h * 6.0;
    let f = h.fract();
    let (q, t) = (1.0 - f, f);
    let (r, g, b) = match h as u32 % 6 {
        0 => (1.0, t, 0.0),
        1 => (q, 1.0, 0.0),
        2 => (0.0, 1.0, t),
        3 => (0.0, q, 1.0),
        4 => (t, 0.0, 1.0),
        _ => (1.0, 0.0, q),
    };
    [r, g, b].map(|v: f64| (v * 255.0).round() as u8)
}

fn draw_gradients(rgb: &mut [u8]) {
    const TOP: usize = 1600;
    for y in 0..400 {
        for x in 0..WIDTH {
            let v = (x * 255 / (WIDTH - 1)) as u8;
            let c = match y / 80 {
                0 => [v, v, v],
                1 => [v, 0, 0],
                2 => [0, v, 0],
                3 => [0, 0, v],
                _ => hue(x as f64 / WIDTH as f64),
            };
            put(rgb, x, TOP + y, c);
        }
    }
}

fn hash(x: u64, y: u64, seed: u64) -> u64 {
    let mut z = x.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ y.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) ^ seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn unit_hash(x: u64, y: u64, seed: u64) -> f64 {
    (hash(x, y, seed) >> 11) as f64 / (1u64 << 53) as f64
}

/// Smooth value noise in 0..1 with lattice spacing `cell`.
fn value_noise(x: usize, y: usize, cell: usize, seed: u64) -> f64 {
    let (gx, gy) = ((x / cell) as u64, (y / cell) as u64);
    let s = |t: f64| t * t * (3.0 - 2.0 * t);
    let fx = s((x % cell) as f64 / cell as f64);
    let fy = s((y % cell) as f64 / cell as f64);
    let a = unit_hash(gx, gy, seed);
    let b = unit_hash(gx + 1, gy, seed);
    let c = unit_hash(gx, gy + 1, seed);
    let d = unit_hash(gx + 1, gy + 1, seed);
    let top = a + (b - a) * fx;
    let bottom = c + (d - c) * fx;
    top + (bottom - top) * fy
}

fn draw_photo(rgb: &mut [u8]) {
    const TOP: usize = 2000;
    for y in 0..400 {
        for x in 0..WIDTH {
            let mut c = [0u8; 3];
            for (channel, out) in c.iter_mut().enumerate() {
                let seed = 0x5EED_0000 + channel as u64;
                let mut v = 0.0;
                let mut amplitude = 0.5;
                for cell in [128, 64, 32, 16, 8, 4] {
                    v += amplitude * value_noise(x, y, cell, seed + cell as u64);
                    amplitude *= 0.5;
                }
                let grain = unit_hash(x as u64, y as u64, seed ^ 0xFF) - 0.5;
                *out = ((v / 0.984 + grain * 0.08) * 255.0).clamp(0.0, 255.0).round() as u8;
            }
            put(rgb, x, TOP + y, c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Phase;

    fn fnv(data: &[u8]) -> u64 {
        data.iter().fold(0xCBF2_9CE4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01B3))
    }

    #[test]
    fn the_page_is_the_same_every_time_and_has_every_section() {
        let (a, b) = (Page::new(), Page::new());
        assert_eq!(fnv(&a.rgb), fnv(&b.rgb));
        // Text in the first panel: both ink and paper.
        let first: Vec<_> = (8..30).flat_map(|y| a.row(y)[12 * 3..400 * 3].to_vec()).collect();
        assert!(first.contains(&0) && first.contains(&255));
        // 1 px vertical stripes alternate.
        assert_ne!(a.row(1300)[320 * 3..320 * 3 + 3], a.row(1300)[321 * 3..321 * 3 + 3]);
        // The gray ramp runs from black to white.
        assert_eq!(a.row(1610)[0..3], [0, 0, 0]);
        assert_eq!(a.row(1610)[(WIDTH - 1) * 3..], [255, 255, 255]);
    }

    #[test]
    fn frames_carry_their_marker_and_the_scrolled_page() {
        let page = Page::new();
        let marker = Marker { phase: Phase::Scroll, offset: 640 };
        let xrgb = page.xrgb(marker);
        assert_eq!(xrgb.len(), WIDTH * HEIGHT * 4);
        let luma: Vec<u8> = xrgb.chunks_exact(4).map(|p| ycbcr(p[2], p[1], p[0]).0.round() as u8).collect();
        assert_eq!(Marker::read(&luma, WIDTH), Some(marker));
        let row = HEADER + 10;
        let shown: Vec<u8> = xrgb[row * WIDTH * 4..(row + 1) * WIDTH * 4]
            .chunks_exact(4)
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect();
        assert_eq!(shown, page.row(650));
    }

    #[test]
    fn nv12_frames_match_the_reference_luma() {
        let nv12 = PageNv12::new();
        let reference = Reference::new(&nv12.page);
        let marker = Marker { phase: Phase::Static, offset: 0 };
        let (mut y, mut uv) = (vec![0; WIDTH * HEIGHT], vec![0; WIDTH * HEIGHT / 2]);
        nv12.frame(marker, &mut y, &mut uv);
        assert_eq!(Marker::read(&y, WIDTH), Some(marker));
        let [ry, _, _] = reference.screen(0);
        assert_eq!(&y[HEADER * WIDTH..], &ry[..]);
    }
}
