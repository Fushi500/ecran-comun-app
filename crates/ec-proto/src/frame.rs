//! Framing for messages on reliable QUIC streams.
//!
//! Every message is `type: u16 BE | len: u32 BE | payload[len]`. The explicit
//! length lets a receiver skip a message type it does not know, which is how
//! newer peers can add messages without breaking older ones.

/// Bytes in a frame header.
pub const HEADER_LEN: usize = 6;

/// Largest payload accepted in one framed message (1 MiB). Bulk data (files,
/// images) never goes through framed messages; it streams raw after a header.
pub const MAX_FRAME_LEN: u32 = 1 << 20;

/// A decoded frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub type_id: u16,
    pub len: u32,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("frame payload of {0} bytes exceeds the {MAX_FRAME_LEN} byte limit")]
    TooLarge(u32),
}

impl FrameHeader {
    pub fn to_bytes(self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..2].copy_from_slice(&self.type_id.to_be_bytes());
        out[2..6].copy_from_slice(&self.len.to_be_bytes());
        out
    }

    pub fn parse(buf: &[u8; HEADER_LEN]) -> Result<Self, FrameError> {
        let type_id = u16::from_be_bytes([buf[0], buf[1]]);
        let len = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
        if len > MAX_FRAME_LEN {
            return Err(FrameError::TooLarge(len));
        }
        Ok(Self { type_id, len })
    }
}

/// Encode one frame (header plus payload).
pub fn encode_frame(type_id: u16, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
    let len = u32::try_from(payload.len()).map_err(|_| FrameError::TooLarge(u32::MAX))?;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(len));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&type_id.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_header() {
        let f = encode_frame(7, b"abc").unwrap();
        let h = FrameHeader::parse(f[..HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!(h, FrameHeader { type_id: 7, len: 3 });
        assert_eq!(&f[HEADER_LEN..], b"abc");
    }

    #[test]
    fn oversize_is_refused_on_both_sides() {
        let mut hdr = [0u8; HEADER_LEN];
        hdr[2..].copy_from_slice(&(MAX_FRAME_LEN + 1).to_be_bytes());
        assert!(FrameHeader::parse(&hdr).is_err());
        assert!(encode_frame(1, &vec![0; MAX_FRAME_LEN as usize + 1]).is_err());
    }
}
