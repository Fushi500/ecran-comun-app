//! Scores a screenshot of a station that shows the quality pattern (`dev quality-shot`).
//!
//! The screenshot is a binary PPM (P6, 8-bit), as `grim -t ppm` writes it. The pattern
//! must be in it 1:1, with its top-left corner at a given point (0,0 for a fullscreen
//! station on a 2560x1440 output), and show a still phase at offset 0. Its luma is scored
//! against the reference with the same text-section and full-screen measures as
//! `dev quality-compare`. Given the static picture the compare step exports
//! (`static_decoded.yuv`), the decode is scored too, and the screenshot against it.

use std::io::Write;
use std::path::Path;

use crate::compare::{full_luma_ssim, text_luma};
use crate::pattern::{Page, Reference};
use crate::{HEADER, HEIGHT, MARKER_X, MARKER_Y, Marker, Phase, WIDTH, ycbcr};

// The pass rule. Measured (README, "Station screenshot"): 1:1 renders of Linux decodes
// score text SSIM 0.9453-0.9807, Laplacian ratio 0.799-0.868 and 0.9982-0.9995 against
// the decode; the same decodes stretched from 2559 px wide score at most 0.9398, 0.494 and
// 0.9366, and from 1600x900 at most 0.7634, 0.133 and 0.7210.

/// Without the decode: the screenshot's text luma SSIM against the reference.
pub const SHOT_TEXT_SSIM: f64 = 0.90;
/// Without the decode: the screenshot's Laplacian ratio (text section).
pub const SHOT_LAPLACIAN_RATIO: f64 = 0.7;
/// With the decode: the screenshot's luma against the decode's through the same 8-bit RGB
/// step, below the header: GOAL.md's T8.
pub const SHOT_VS_DECODED_SSIM: f64 = 0.995;

/// An 8-bit RGB picture, `width * height * 3` bytes.
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

/// Parses a binary PPM (P6) with a maximum value of 255.
pub fn parse_ppm(bytes: &[u8]) -> Result<Rgb, String> {
    let mut at = 0;
    let mut field = || -> Result<&[u8], String> {
        loop {
            match bytes.get(at) {
                Some(b'#') => {
                    while bytes.get(at).is_some_and(|b| *b != b'\n') {
                        at += 1;
                    }
                }
                Some(b) if b.is_ascii_whitespace() => at += 1,
                Some(_) => break,
                None => return Err("the PPM header ends early".into()),
            }
        }
        let start = at;
        while bytes.get(at).is_some_and(|b| !b.is_ascii_whitespace()) {
            at += 1;
        }
        Ok(&bytes[start..at])
    };
    if field()? != b"P6" {
        return Err("not a binary PPM (P6); take the screenshot with `grim -t ppm`".into());
    }
    let mut number = |name: &str| -> Result<usize, String> {
        std::str::from_utf8(field()?)
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("bad PPM {name}"))
    };
    let (width, height, max) = (number("width")?, number("height")?, number("maximum value")?);
    if max != 255 {
        return Err(format!("the PPM has maximum value {max}; only 8-bit (255) is read"));
    }
    // Exactly one whitespace byte ends the header.
    let data = bytes.get(at + 1..).unwrap_or_default();
    let size = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| format!("bad PPM size {width}x{height}"))?;
    if data.len() != size {
        return Err(format!("the PPM says {width}x{height} ({size} bytes of pixels) but has {}", data.len()));
    }
    Ok(Rgb { width, height, data: data.to_vec() })
}

/// The pattern's luma below the header (`WIDTH` x `HEIGHT - HEADER`) from the screenshot
/// at (`x`, `y`), after checking its marker shows a still phase at offset 0.
fn pattern_luma(shot: &Rgb, x: usize, y: usize) -> Result<(Marker, Vec<u8>), String> {
    if x + WIDTH > shot.width || y + HEIGHT > shot.height {
        return Err(format!(
            "the screenshot is {}x{}: the {WIDTH}x{HEIGHT} pattern at {x},{y} does not fit. Take it at the \
             output's full pixel size (no grim -s) on a {WIDTH}x{HEIGHT} output",
            shot.width, shot.height
        ));
    }
    let mut luma = Vec::with_capacity(WIDTH * HEIGHT);
    for row in y..y + HEIGHT {
        let start = (row * shot.width + x) * 3;
        for px in shot.data[start..start + WIDTH * 3].chunks_exact(3) {
            luma.push(ycbcr(px[0], px[1], px[2]).0.round() as u8);
        }
    }
    let marker = Marker::read_at(&luma, WIDTH, MARKER_X, MARKER_Y).ok_or_else(|| {
        format!("no pattern marker at {x},{y}; pass --at x,y with the pattern's top-left corner")
    })?;
    still(marker, "the screenshot")?;
    luma.drain(..HEADER * WIDTH);
    Ok((marker, luma))
}

/// The luma a station shows for a decoded yuv420p frame, rows `HEADER..HEIGHT`: BT.709
/// limited range to 8-bit RGB (each chroma sample over its 2x2 block, rounded and
/// clamped), then back to luma as for a screenshot, so both sides of the station vs
/// decode figure go through the same 8-bit RGB step.
fn rgb_luma(frame: &[u8]) -> Vec<u8> {
    let (y, rest) = frame.split_at(WIDTH * HEIGHT);
    let (u, v) = rest.split_at(WIDTH * HEIGHT / 4);
    let to8 = |c: f32| (c * 255.0).round().clamp(0.0, 255.0) as u8;
    let mut out = Vec::with_capacity(WIDTH * (HEIGHT - HEADER));
    for row in HEADER..HEIGHT {
        for col in 0..WIDTH {
            let c = (row / 2) * (WIDTH / 2) + col / 2;
            let l = (f32::from(y[row * WIDTH + col]) - 16.0) / 219.0;
            let cb = (f32::from(u[c]) - 128.0) / 224.0;
            let cr = (f32::from(v[c]) - 128.0) / 224.0;
            let (r, b) = (l + 1.5748 * cr, l + 1.8556 * cb);
            let g = (l - 0.2126 * r - 0.0722 * b) / 0.7152;
            out.push(ycbcr(to8(r), to8(g), to8(b)).0.round() as u8);
        }
    }
    out
}

fn still(marker: Marker, what: &str) -> Result<(), String> {
    let phase_still = matches!(marker.phase, Phase::Warmup | Phase::Static | Phase::Settle);
    if !phase_still || marker.offset != 0 {
        return Err(format!(
            "{what} shows phase {:?} at offset {}; it needs a still phase (Warmup, Static or Settle) at offset 0: \
             take it once the pattern has stopped scrolling for good",
            marker.phase, marker.offset
        ));
    }
    Ok(())
}

/// Scores the screenshot `shot` (PPM bytes) with the pattern at (`x`, `y`), and `decoded`
/// (a yuv420p `WIDTH` x `HEIGHT` frame) if given, against `reference`. Writes one line
/// per metric and the verdict to `out` and returns whether it passed.
pub fn check(
    shot: &[u8],
    at: (usize, usize),
    decoded: Option<&[u8]>,
    reference: &Reference,
    out: &mut impl Write,
) -> Result<bool, String> {
    let shot = parse_ppm(shot)?;
    let (marker, luma) = pattern_luma(&shot, at.0, at.1)?;
    let decoded = decoded
        .map(|frame| {
            if frame.len() != WIDTH * HEIGHT * 3 / 2 {
                return Err(format!(
                    "the decoded picture has {} bytes; a {WIDTH}x{HEIGHT} yuv420p frame has {}",
                    frame.len(),
                    WIDTH * HEIGHT * 3 / 2
                ));
            }
            let y = &frame[..WIDTH * HEIGHT];
            let m = Marker::read(y, WIDTH).ok_or("no pattern marker in the decoded picture")?;
            still(m, "the decoded picture")?;
            Ok((&y[HEADER * WIDTH..], rgb_luma(frame)))
        })
        .transpose()?;
    let [ry, _, _] = reference.screen(0);
    let w = |out: &mut dyn Write, line: String| writeln!(out, "{line}").map_err(|e| e.to_string());

    w(out, format!("shot_marker {:?} offset {} at {},{}", marker.phase, marker.offset, at.0, at.1))?;
    let (text_ssim, laplacian) = text_luma(&ry, &luma);
    w(out, format!("shot_text_luma_ssim {text_ssim:.4}  (station / reference; pass >= {SHOT_TEXT_SSIM})"))?;
    w(
        out,
        format!(
            "shot_laplacian_ratio {laplacian:.3}  (station / reference, text section; pass >= {SHOT_LAPLACIAN_RATIO})"
        ),
    )?;
    w(
        out,
        format!("shot_full_luma_ssim {:.4}  (whole screen below the header)", full_luma_ssim(&ry, &luma)),
    )?;
    let mut pass = text_ssim >= SHOT_TEXT_SSIM && laplacian >= SHOT_LAPLACIAN_RATIO;
    let mut rule = format!("text SSIM >= {SHOT_TEXT_SSIM} and Laplacian ratio >= {SHOT_LAPLACIAN_RATIO}");
    if let Some((dy, d_rgb)) = &decoded {
        let dy: &[u8] = dy;
        let (d_text, d_laplacian) = text_luma(&ry, dy);
        w(out, format!("decoded_text_luma_ssim {d_text:.4}  (T1 >= 0.985)"))?;
        w(out, format!("decoded_laplacian_ratio {d_laplacian:.3}  (decoded / reference, text section)"))?;
        w(
            out,
            format!("decoded_full_luma_ssim {:.4}  (whole screen below the header)", full_luma_ssim(&ry, dy)),
        )?;
        let vs = full_luma_ssim(d_rgb, &luma);
        w(
            out,
            format!(
                "shot_vs_decoded_luma_ssim {vs:.4}  (station / decode through 8-bit RGB, below the header; T8, pass >= {SHOT_VS_DECODED_SSIM})"
            ),
        )?;
        pass &= vs >= SHOT_VS_DECODED_SSIM;
        rule += &format!(" and station vs decode SSIM >= {SHOT_VS_DECODED_SSIM}");
    }
    w(out, format!("verdict {} ({rule})", if pass { "pass" } else { "fail" }))?;
    Ok(pass)
}

/// [`check`] on files.
pub fn run(
    shot: &Path,
    at: (usize, usize),
    decoded: Option<&Path>,
    out: &mut impl Write,
) -> Result<bool, String> {
    let read = |path: &Path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
    let shot = read(shot)?;
    let decoded = decoded.map(read).transpose()?;
    let reference = Reference::new(&Page::new());
    check(&shot, at, decoded.as_deref(), &reference, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::PageNv12;

    /// The pattern for `marker` as a P6 screenshot of `width` x `height` with the pattern
    /// drawn through `draw` (its RGB in, the screen's RGB out).
    fn ppm(page: &Page, marker: Marker, draw: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let rgb: Vec<u8> = page.xrgb(marker).chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        let mut out = format!("P6\n# test shot\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
        out.extend(draw(&rgb));
        out
    }

    /// Bilinear resize of an RGB picture, sample centers aligned (as a GPU's linear filter).
    fn resize(rgb: &[u8], (w, h): (usize, usize), (nw, nh): (usize, usize)) -> Vec<u8> {
        let mut out = Vec::with_capacity(nw * nh * 3);
        for y in 0..nh {
            let sy = ((y as f64 + 0.5) * h as f64 / nh as f64 - 0.5).clamp(0.0, (h - 1) as f64);
            let (y0, fy) = (sy.floor() as usize, sy.fract());
            let y1 = (y0 + 1).min(h - 1);
            for x in 0..nw {
                let sx = ((x as f64 + 0.5) * w as f64 / nw as f64 - 0.5).clamp(0.0, (w - 1) as f64);
                let (x0, fx) = (sx.floor() as usize, sx.fract());
                let x1 = (x0 + 1).min(w - 1);
                for c in 0..3 {
                    let p = |x: usize, y: usize| f64::from(rgb[(y * w + x) * 3 + c]);
                    let top = p(x0, y0) + (p(x1, y0) - p(x0, y0)) * fx;
                    let bottom = p(x0, y1) + (p(x1, y1) - p(x0, y1)) * fx;
                    out.push((top + (bottom - top) * fy).round() as u8);
                }
            }
        }
        out
    }

    #[test]
    fn a_sharp_shot_passes_scaled_ones_fail_and_a_moving_one_is_refused() {
        let page = Page::new();
        let reference = Reference::new(&page);
        let still = Marker { phase: Phase::Settle, offset: 0 };
        let mut out = Vec::new();

        let sharp = ppm(&page, still, <[u8]>::to_vec);
        assert_eq!(check(&sharp, (0, 0), None, &reference, &mut out), Ok(true));
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(
            text.contains("shot_text_luma_ssim 1.0000")
                && text.ends_with("verdict pass (text SSIM >= 0.9 and Laplacian ratio >= 0.7)\n"),
            "{text}"
        );

        // The bug a scaled screen had: drawn at 1600x900, stretched to 2560x1440.
        let soft = ppm(&page, still, |rgb| {
            resize(&resize(rgb, (WIDTH, HEIGHT), (1600, 900)), (1600, 900), (WIDTH, HEIGHT))
        });
        out.clear();
        assert_eq!(check(&soft, (0, 0), None, &reference, &mut out), Ok(false));
        assert!(String::from_utf8(out.clone()).unwrap().contains("verdict fail"));
        // A barely scaled one: drawn 2559 px wide, stretched back.
        let slight = ppm(&page, still, |rgb| {
            resize(&resize(rgb, (WIDTH, HEIGHT), (WIDTH - 1, HEIGHT)), (WIDTH - 1, HEIGHT), (WIDTH, HEIGHT))
        });
        out.clear();
        assert_eq!(
            check(&slight, (0, 0), None, &reference, &mut out),
            Ok(false),
            "{}",
            String::from_utf8_lossy(&out)
        );

        // Against the decode: the pattern's own 4:2:0 frame, as yuv420p.
        let nv12 = PageNv12::new();
        let (mut y, mut uv) = (vec![0; WIDTH * HEIGHT], vec![0; WIDTH * HEIGHT / 2]);
        nv12.frame(still, &mut y, &mut uv);
        y.extend(uv.iter().step_by(2));
        y.extend(uv.iter().skip(1).step_by(2));
        out.clear();
        assert_eq!(
            check(&sharp, (0, 0), Some(&y), &reference, &mut out),
            Ok(true),
            "{}",
            String::from_utf8_lossy(&out)
        );
        out.clear();
        assert_eq!(check(&slight, (0, 0), Some(&y), &reference, &mut out), Ok(false));
        assert!(check(&sharp, (0, 0), Some(&y[1..]), &reference, &mut out).unwrap_err().contains("yuv420p"));

        let moving = ppm(&page, Marker { phase: Phase::Scroll, offset: 640 }, <[u8]>::to_vec);
        let err = check(&moving, (0, 0), None, &reference, &mut out).unwrap_err();
        assert!(err.contains("phase Scroll at offset 640") && err.contains("still phase"), "{err}");

        // Not where the pattern is, and a shot too small for it.
        assert!(check(&sharp, (0, 8), None, &reference, &mut out).unwrap_err().contains("does not fit"));
        let small = b"P6 16 16 255\n".iter().copied().chain([0; 16 * 16 * 3]).collect::<Vec<u8>>();
        assert!(check(&small, (0, 0), None, &reference, &mut out).unwrap_err().contains("does not fit"));
    }

    #[test]
    fn ppm_headers_are_checked() {
        assert!(parse_ppm(b"P5 1 1 255\n\0").is_err());
        assert!(parse_ppm(b"P6 1 1 65535\n\0\0\0\0\0\0").is_err());
        assert!(parse_ppm(b"P6 2 1 255\n\0\0\0").is_err());
        assert!(
            parse_ppm(b"P6\n18446744073709551615 2\n255\n").err().is_some_and(|e| e.contains("bad PPM size"))
        );
        let rgb = parse_ppm(b"P6\n# comment\n1 1\n255\n\x01\x02\x03").unwrap();
        assert_eq!((rgb.width, rgb.height, rgb.data), (1, 1, vec![1, 2, 3]));
    }
}
