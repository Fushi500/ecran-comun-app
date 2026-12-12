//! Opus decoding for the station's 10 ms, 48 kHz stereo packets.

use ec_platform::opus_dec::{CHANNELS, FRAMES, OpusDecoder, Pcm};

/// Interleaved samples in one decoded packet.
pub const PACKET_SAMPLES: usize = FRAMES * CHANNELS;

/// Turns one packet (or a lost one, `None`) into PCM. A trait so the jitter buffer can be
/// tested without the codec.
pub trait Decode {
    /// `None` conceals a lost packet. A packet that does not decode yields `None` too.
    fn decode(&mut self, packet: Option<&[u8]>) -> Option<Vec<i16>>;

    /// Decodes directly into `out` (at least [`PACKET_SAMPLES`] long) without allocating.
    fn decode_into(&mut self, packet: Option<&[u8]>, out: &mut [i16]) -> bool {
        let Some(pcm) = self.decode(packet) else { return false };
        let n = pcm.len().min(out.len());
        out[..n].copy_from_slice(&pcm[..n]);
        true
    }
}

pub struct AudioDecoder {
    decoder: OpusDecoder,
}

impl AudioDecoder {
    pub fn new() -> Result<Self, String> {
        Ok(Self { decoder: OpusDecoder::new().map_err(|e| e.to_string())? })
    }
}

impl Decode for AudioDecoder {
    fn decode(&mut self, packet: Option<&[u8]>) -> Option<Vec<i16>> {
        let mut pcm: Pcm = [0; PACKET_SAMPLES];
        if self.decode_into(packet, &mut pcm) { Some(pcm.to_vec()) } else { None }
    }

    fn decode_into(&mut self, packet: Option<&[u8]>, out: &mut [i16]) -> bool {
        if out.len() >= PACKET_SAMPLES {
            let pcm: &mut Pcm = (&mut out[..PACKET_SAMPLES]).try_into().expect("PACKET_SAMPLES");
            match self.decoder.decode(packet, pcm) {
                Ok(()) => true,
                Err(error) => {
                    tracing::debug!("audio packet did not decode: {error}");
                    false
                }
            }
        } else {
            let mut pcm: Pcm = [0; PACKET_SAMPLES];
            match self.decoder.decode(packet, &mut pcm) {
                Ok(()) => {
                    out.copy_from_slice(&pcm[..out.len()]);
                    true
                }
                Err(error) => {
                    tracing::debug!("audio packet did not decode: {error}");
                    false
                }
            }
        }
    }
}
