//! Low-delay HEVC and the host's moving hardware-encode diagnostic pattern.

use crate::annexb::{hevc_nal_type, split_nal_units};

pub use ec_linux_media::Encoder;
pub use ec_linux_media::XRGB8888;

use super::capture::{Frame, Pixels};

pub const SYNTHETIC_WIDTH: u16 = 2560;
pub const SYNTHETIC_HEIGHT: u16 = 1440;
/// The constant rate the host encodes at until the core asks for another.
pub const DEFAULT_BITRATE_BPS: u32 = 30_000_000;

pub fn captured<'a>(encoder: &'a mut Encoder, frame: &Frame, force: bool) -> Result<&'a [u8], String> {
    match frame.pixels() {
        Pixels::Dmabuf(buffer) => encoder.dmabuf(buffer, force),
        Pixels::Shm { data, format, stride } => encoder.rgb(*format, data, *stride, frame.flipped, force),
    }
}

pub fn is_idr(data: &[u8]) -> bool {
    split_nal_units(data)
        .iter()
        .any(|nal| nal.first().is_some_and(|header| matches!(hevc_nal_type(*header), 19 | 20)))
}

pub struct Pattern {
    pixels: Vec<u8>,
    index: usize,
}

impl Pattern {
    pub fn new() -> Self {
        let (width, height) = (usize::from(SYNTHETIC_WIDTH), usize::from(SYNTHETIC_HEIGHT));
        let mut pixels = vec![0; width * height * 4];
        for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let shade = if (x / 64 + y / 64).is_multiple_of(2) { 32 } else { 72 };
                pixel.copy_from_slice(&[shade, shade, shade, 255]);
            }
        }
        Self { pixels, index: 0 }
    }

    pub fn encode<'a>(&mut self, encoder: &'a mut Encoder, force: bool) -> Result<&'a [u8], String> {
        let (width, height) = (usize::from(SYNTHETIC_WIDTH), usize::from(SYNTHETIC_HEIGHT));
        let square = width / 8;
        let x = self.index.wrapping_mul(20) % (width - square);
        let y = height / 2 - square / 2;
        let mut previous = Vec::with_capacity(square * square * 4);
        for row in self.pixels.chunks_exact_mut(width * 4).skip(y).take(square) {
            let span = &mut row[x * 4..(x + square) * 4];
            previous.extend_from_slice(span);
            for pixel in span.chunks_exact_mut(4) {
                pixel.copy_from_slice(&[40, 170, 245, 255]);
            }
        }
        let result = encoder.rgb(XRGB8888, &self.pixels, width as u32 * 4, false, force);
        for (row, saved) in self
            .pixels
            .chunks_exact_mut(width * 4)
            .skip(y)
            .take(square)
            .zip(previous.chunks_exact(square * 4))
        {
            row[x * 4..(x + square) * 4].copy_from_slice(saved);
        }
        self.index = self.index.wrapping_add(1);
        result
    }
}

impl Default for Pattern {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annexb::split_hevc_access_units;

    #[test]
    #[ignore = "uses the Intel VA-API render node"]
    fn first_and_requested_frames_are_idr_with_parameter_sets() {
        let mut encoder = Encoder::open(SYNTHETIC_WIDTH, SYNTHETIC_HEIGHT, 60, DEFAULT_BITRATE_BPS).unwrap();
        let mut pattern = Pattern::new();
        let mut stream = Vec::new();
        let start = std::time::Instant::now();
        for i in 0..60 {
            let data = pattern.encode(&mut encoder, i == 30).unwrap();
            assert_eq!(is_idr(data), i == 0 || i == 30, "frame {i}");
            stream.extend_from_slice(data);
        }
        let units = split_hevc_access_units(&stream);
        assert_eq!(units.len(), 60);
        for (index, (unit, key)) in units.into_iter().enumerate() {
            assert_eq!(key, index == 0 || index == 30);
            if key {
                let nals: Vec<_> = split_nal_units(unit).iter().map(|nal| hevc_nal_type(nal[0])).collect();
                let idr = nals.iter().position(|ty| matches!(ty, 19 | 20)).unwrap();
                assert!(nals[..idr].windows(3).any(|w| w == [32, 33, 34]), "frame {index}: {nals:?}");
            }
        }
        eprintln!(
            "60 synthetic 2560x1440 frames, first and frame 30 IDR, {:.2} fps",
            60.0 / start.elapsed().as_secs_f64()
        );
    }
}
