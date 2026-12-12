//! Opus encoder and decoder for 48 kHz stereo, 10 ms frames.
//!
//! A thin safe wrapper over libopus (`opusic-sys`). It is platform independent: the
//! macOS audio tap, the Windows loopback capture and the clients all use it.
//! `opus` 0.4 cannot be used because it forces the `bundled` build of libopus,
//! which needs cmake, and the Mac has none; the Mac links the Homebrew
//! `libopus.a` statically instead (`.cargo/config.toml`).

#![allow(unsafe_code)]

use std::ffi::c_int;
use std::ptr::NonNull;

use opusic_sys as sys;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 10 ms at 48 kHz, per channel.
pub const FRAME_SAMPLES: usize = 480;
/// Interleaved f32 values in one frame.
pub const FRAME_VALUES: usize = FRAME_SAMPLES * CHANNELS;
/// Largest packet we ever ask libopus for (one 10 ms frame is far below this).
pub const MAX_PACKET_BYTES: usize = 1275;
/// Default stereo bitrate in bit/s.
pub const DEFAULT_BITRATE: u32 = 128_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OpusError {
    #[error("libopus error {0}")]
    Lib(i32),
    #[error("expected {expected} interleaved samples, got {got}")]
    BadFrameSize { expected: usize, got: usize },
}

fn check(code: c_int) -> Result<(), OpusError> {
    if code < 0 { Err(OpusError::Lib(code)) } else { Ok(()) }
}

pub struct Encoder {
    raw: NonNull<sys::OpusEncoder>,
}

// SAFETY: an OpusEncoder has no thread affinity; it is only unsafe to use from two
// threads at once, and `Encoder` needs `&mut self` for every call. It is not `Sync`.
unsafe impl Send for Encoder {}

impl Encoder {
    /// Low-delay stereo encoder at `bitrate` bit/s.
    pub fn new(bitrate: u32) -> Result<Self, OpusError> {
        let mut err: c_int = 0;
        // SAFETY: valid rate and channel count; `err` is a valid out pointer.
        let raw = unsafe {
            sys::opus_encoder_create(
                SAMPLE_RATE as c_int,
                CHANNELS as c_int,
                sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            )
        };
        check(err)?;
        let raw = NonNull::new(raw).ok_or(OpusError::Lib(sys::OPUS_ALLOC_FAIL))?;
        let mut enc = Encoder { raw };
        enc.set_bitrate(bitrate)?;
        Ok(enc)
    }

    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), OpusError> {
        // SAFETY: OPUS_SET_BITRATE takes one opus_int32 argument.
        let code = unsafe {
            sys::opus_encoder_ctl(self.raw.as_ptr(), sys::OPUS_SET_BITRATE_REQUEST, bitrate as i32)
        };
        check(code)
    }

    /// Encodes one 10 ms frame of interleaved stereo f32 (`FRAME_VALUES` values).
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, OpusError> {
        if pcm.len() != FRAME_VALUES {
            return Err(OpusError::BadFrameSize { expected: FRAME_VALUES, got: pcm.len() });
        }
        let mut out = vec![0u8; MAX_PACKET_BYTES];
        // SAFETY: `pcm` holds FRAME_SAMPLES * CHANNELS floats and `out` has
        // MAX_PACKET_BYTES writable bytes, which is what libopus is told.
        let n = unsafe {
            sys::opus_encode_float(
                self.raw.as_ptr(),
                pcm.as_ptr(),
                FRAME_SAMPLES as c_int,
                out.as_mut_ptr(),
                MAX_PACKET_BYTES as i32,
            )
        };
        check(n)?;
        out.truncate(n as usize);
        Ok(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from opus_encoder_create and is destroyed once.
        unsafe { sys::opus_encoder_destroy(self.raw.as_ptr()) }
    }
}

pub struct Decoder {
    raw: NonNull<sys::OpusDecoder>,
}

// SAFETY: same reasoning as `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self, OpusError> {
        let mut err: c_int = 0;
        // SAFETY: valid rate and channel count; `err` is a valid out pointer.
        let raw = unsafe { sys::opus_decoder_create(SAMPLE_RATE as c_int, CHANNELS as c_int, &mut err) };
        check(err)?;
        let raw = NonNull::new(raw).ok_or(OpusError::Lib(sys::OPUS_ALLOC_FAIL))?;
        Ok(Decoder { raw })
    }

    /// Decodes one packet into `FRAME_VALUES` interleaved f32 values. `None` means the
    /// packet was lost: libopus conceals it (packet-loss concealment).
    pub fn decode(&mut self, packet: Option<&[u8]>) -> Result<Vec<f32>, OpusError> {
        let mut out = vec![0f32; FRAME_VALUES];
        let (data, len) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32),
            None => (std::ptr::null(), 0),
        };
        // SAFETY: `data` is null with len 0 (PLC) or points at `len` readable bytes;
        // `out` has room for FRAME_SAMPLES frames of CHANNELS floats.
        let n = unsafe {
            sys::opus_decode_float(self.raw.as_ptr(), data, len, out.as_mut_ptr(), FRAME_SAMPLES as c_int, 0)
        };
        check(n)?;
        out.truncate(n as usize * CHANNELS);
        Ok(out)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: `raw` came from opus_decoder_create and is destroyed once.
        unsafe { sys::opus_decoder_destroy(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second of a stereo sine: 440 Hz left, 880 Hz right, amplitude 0.5.
    fn sine_second() -> Vec<f32> {
        let mut v = Vec::with_capacity(SAMPLE_RATE as usize * CHANNELS);
        for i in 0..SAMPLE_RATE as usize {
            let t = i as f32 / SAMPLE_RATE as f32;
            v.push(0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
            v.push(0.5 * (2.0 * std::f32::consts::PI * 880.0 * t).sin());
        }
        v
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn one_second_of_sine_survives_encode_and_decode() {
        let pcm = sine_second();
        let mut enc = Encoder::new(DEFAULT_BITRATE).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut decoded = Vec::new();
        let mut packets = 0;
        let mut bytes = 0;
        for frame in pcm.chunks(FRAME_VALUES) {
            let packet = enc.encode(frame).unwrap();
            assert!(!packet.is_empty() && packet.len() < 1200, "{} bytes", packet.len());
            packets += 1;
            bytes += packet.len();
            decoded.extend(dec.decode(Some(&packet)).unwrap());
        }
        assert_eq!(packets, 100, "10 ms frames");
        assert_eq!(decoded.len(), pcm.len(), "same number of samples back");
        // The codec delay shifts the signal slightly, so compare loudness after warm-up.
        let tail_in = rms(&pcm[pcm.len() / 2..]);
        let tail_out = rms(&decoded[decoded.len() / 2..]);
        assert!((tail_out - tail_in).abs() < 0.1 * tail_in, "rms in {tail_in}, out {tail_out}");
        // 128 kbit/s is 1600 bytes per 100 ms of stereo; a pure tone is far below that.
        assert!(bytes < 16_000 * 2, "{bytes} bytes for 1 s");
    }

    #[test]
    fn lost_packet_is_concealed_to_a_full_frame() {
        let pcm = sine_second();
        let mut enc = Encoder::new(DEFAULT_BITRATE).unwrap();
        let mut dec = Decoder::new().unwrap();
        for frame in pcm.chunks(FRAME_VALUES).take(10) {
            dec.decode(Some(&enc.encode(frame).unwrap())).unwrap();
        }
        assert_eq!(dec.decode(None).unwrap().len(), FRAME_VALUES);
    }

    #[test]
    fn wrong_frame_size_is_refused() {
        let mut enc = Encoder::new(DEFAULT_BITRATE).unwrap();
        assert_eq!(
            enc.encode(&[0.0; 100]),
            Err(OpusError::BadFrameSize { expected: FRAME_VALUES, got: 100 })
        );
    }

    #[test]
    fn garbage_packet_is_an_error_not_a_crash() {
        let mut dec = Decoder::new().unwrap();
        assert!(dec.decode(Some(&[0xFF, 0xFF, 0xFF])).is_err());
    }
}
