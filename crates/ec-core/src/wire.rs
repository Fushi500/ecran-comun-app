//! Reading and writing framed messages on quinn streams.

use ec_proto::frame::{FrameError, FrameHeader, HEADER_LEN};
use ec_proto::msg::{Message, MsgError};
use quinn::{ReadExactError, RecvStream, SendStream};

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("stream read: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("stream write: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("stream ended inside a frame")]
    Truncated,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Msg(#[from] MsgError),
}

/// Stack buffer size for small high-frequency control and input frames (eliminates heap
/// allocations on 1000 Hz mouse motion, key presses, pings, and cursor updates).
const STACK_FRAME_BYTES: usize = 256;

/// Read one message. `Ok(None)` when the peer finished the stream cleanly.
/// A known type with a bad payload gives `Ok(Some(Err(_)))`: the frame was
/// consumed, so the caller may report it and keep reading.
pub async fn read_msg(r: &mut RecvStream) -> Result<Option<Result<Message, MsgError>>, WireError> {
    let mut hdr = [0u8; HEADER_LEN];
    match r.read_exact(&mut hdr).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(ReadExactError::FinishedEarly(_)) => return Err(WireError::Truncated),
        Err(ReadExactError::ReadError(e)) => return Err(e.into()),
    }
    let h = FrameHeader::parse(&hdr)?;
    let len = h.len as usize;
    if len <= STACK_FRAME_BYTES {
        let mut stack = [0u8; STACK_FRAME_BYTES];
        let payload = &mut stack[..len];
        match r.read_exact(payload).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(_)) => return Err(WireError::Truncated),
            Err(ReadExactError::ReadError(e)) => return Err(e.into()),
        }
        Ok(Some(Message::decode(h.type_id, payload)))
    } else {
        let mut payload = vec![0u8; len];
        match r.read_exact(&mut payload).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(_)) => return Err(WireError::Truncated),
            Err(ReadExactError::ReadError(e)) => return Err(e.into()),
        }
        Ok(Some(Message::decode(h.type_id, &payload)))
    }
}

/// Read messages until one that is not `Unknown` (unknown types are skipped).
pub async fn read_known(r: &mut RecvStream) -> Result<Option<Result<Message, MsgError>>, WireError> {
    loop {
        match read_msg(r).await? {
            Some(Ok(Message::Unknown { type_id })) => {
                tracing::debug!(type_id, "skipping unknown message type");
            }
            other => return Ok(other),
        }
    }
}

pub async fn write_msg(w: &mut SendStream, m: &Message) -> Result<(), WireError> {
    let mut stack = [0u8; STACK_FRAME_BYTES];
    if let Some(n) = m.write_frame_into(&mut stack)? {
        w.write_all(&stack[..n]).await?;
    } else {
        w.write_all(&m.to_frame()?).await?;
    }
    Ok(())
}
