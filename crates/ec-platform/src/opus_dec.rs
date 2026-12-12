//! Decoder for the station's 10 ms, 48 kHz stereo Opus packets, as 16-bit PCM.
//!
//! A thin adapter over [`crate::opus::Decoder`]: one libopus binding serves the macOS
//! encoder and the Windows decoder.

use std::error::Error;

use crate::opus::{self, FRAME_SAMPLES, FRAME_VALUES};

pub const FRAMES: usize = FRAME_SAMPLES;
pub const CHANNELS: usize = opus::CHANNELS;
pub const RATE: u32 = opus::SAMPLE_RATE;
pub type Pcm = [i16; FRAMES * CHANNELS];

pub struct OpusDecoder {
    inner: opus::Decoder,
    scratch: Vec<f32>,
}

impl OpusDecoder {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        Ok(Self { inner: opus::Decoder::new()?, scratch: Vec::with_capacity(FRAME_VALUES) })
    }

    /// Pass None to conceal a lost 10 ms packet.
    pub fn decode(&mut self, packet: Option<&[u8]>, pcm: &mut Pcm) -> Result<(), Box<dyn Error>> {
        if matches!(packet, Some([])) {
            return Err("empty Opus packet".into());
        }
        self.scratch = self.inner.decode(packet)?;
        if self.scratch.len() != FRAME_VALUES {
            return Err(format!(
                "expected {FRAMES} Opus frames, decoder returned {}",
                self.scratch.len() / CHANNELS
            )
            .into());
        }
        for (out, sample) in pcm.iter_mut().zip(&self.scratch) {
            *out = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        }
        Ok(())
    }
}

pub fn selftest() -> Result<String, Box<dyn Error>> {
    // A 10 ms stereo 440 Hz tone encoded with libopus, restricted-low-delay mode, 24 kbps.
    const TONE: &[u8] = &[
        244, 127, 5, 156, 48, 200, 126, 118, 150, 248, 65, 55, 231, 84, 78, 159, 176, 237, 142, 212, 1, 144,
        38, 88, 99, 157, 141, 71, 4, 182, 242, 116, 193, 245, 204, 15, 24, 25, 111, 48, 0,
    ];
    let mut decoder = OpusDecoder::new()?;
    let mut pcm = [0; FRAMES * CHANNELS];
    decoder.decode(Some(TONE), &mut pcm)?;
    let peak = pcm.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
    if peak == 0 {
        return Err("Opus self-test produced silence for the test tone".into());
    }
    decoder.decode(None, &mut pcm)?;
    Ok(format!(
        "Opus self-test: {FRAMES} frames at {RATE} Hz stereo, peak {peak}; 10 ms loss concealment passed"
    ))
}
