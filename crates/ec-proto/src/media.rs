//! Media on QUIC datagrams: packetization, Reed-Solomon FEC and reassembly.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/stream.cpp (`fec::encode`, `fec::max_data_shards`, `videoBroadcastThread` frame split)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! and from moonlight-common-c (GPL-3.0):
//!   repo   https://github.com/moonlight-stream/moonlight-common-c
//!   path   src/RtpVideoQueue.c, src/VideoDepacketizer.c (in-order frame completion,
//!          drop-until-IDR after loss, IDR request on unrecoverable loss)
//!   commit b4ee1cea3d19e13c0b37c26585e6b1ee174effcb
//!
//! What is kept: frame split into equal shards with a zero-padded last shard,
//! parity count = ceil(data * percent / 100) with a minimum parity floor,
//! per-packet SOF/EOF-style frame metadata, completing frames in order,
//! declaring older incomplete frames lost when a newer one completes, then
//! dropping frames until a keyframe arrives and asking for one.
//! What differs: the header layout is ours, there is one FEC block per frame
//! (the RS codec here supports up to 32768 data shards, so Sunshine's 4-block
//! split for 8-bit RS is not needed), and the RS codec is `reed-solomon-simd`
//! (Leopard GF(2^16)), so the parity bytes are not GameStream-compatible.

use std::collections::BTreeMap;

use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};

/// Bytes in a media datagram header.
pub const HEADER_LEN: usize = 28;
/// Largest media frame we packetize (32 MiB).
pub const MAX_FRAME_LEN: usize = 32 << 20;
/// Most data shards in one frame (the RS codec's limit).
const MAX_DATA_SHARDS: usize = 32768;
/// Most incomplete frames a reassembler keeps per stream.
const MAX_PENDING: usize = 16;
/// Maximum total shard payload bytes held across all incomplete frames in one reassembler.
/// Easily accommodates several 1440p keyframes in flight while preventing multi-hundred-MiB
/// memory amplification from half-delivered hostile frames.
pub const MAX_PENDING_BYTES: usize = 8 << 20;
/// Data-shard limit for the zero-copy in-place flat frame buffer (fits a 64-bit presence mask
/// and covers typical P-frames up to ~75 KiB without an extra reassembly copy).
const FLAT_MAX_SHARDS: usize = 64;
/// Byte ceiling for the in-place flat frame buffer.
const FLAT_MAX_BYTES: usize = 80_000;
/// Shard count above which a pending frame stores shards in a sparse map instead of a
/// dense slot table (avoids pre-allocation from a single 65,536-shard hostile datagram).
const SPARSE_THRESHOLD: usize = 2048;
/// Once shards of frame N arrive, frames older than N - LOSS_WINDOW that are
/// still incomplete are given up (allows a little reordering, detects loss
/// even when no frame can complete, e.g. under heavy loss).
pub const LOSS_WINDOW: u32 = 3;
const HEADER_VERSION: u8 = 0;

/// Frame flag: decodable on its own (video IDR; every audio frame).
pub const FLAG_KEYFRAME: u8 = 0x01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    Video = 1,
    Audio = 2,
    Microphone = 3,
    /// Client to host; `stream` is the camera id.
    Camera = 4,
}

impl MediaKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Video),
            2 => Some(Self::Audio),
            3 => Some(Self::Microphone),
            4 => Some(Self::Camera),
            _ => None,
        }
    }
}

/// Header carried by every media datagram (all fields big-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    pub kind: MediaKind,
    /// Display id for video; audio/mic stream id otherwise.
    pub stream: u8,
    pub flags: u8,
    pub frame_index: u32,
    pub frame_len: u32,
    pub shard_index: u16,
    pub data_shards: u16,
    pub parity_shards: u16,
    pub shard_len: u16,
    /// Sender clock when the frame was produced, microseconds.
    pub pts_us: u64,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MediaError {
    #[error("datagram shorter than header")]
    Short,
    #[error("unknown media header version {0}")]
    Version(u8),
    #[error("unknown media kind {0}")]
    Kind(u8),
    #[error("inconsistent header")]
    Inconsistent,
    #[error("frame of {0} bytes is over the limit")]
    FrameTooLarge(usize),
    #[error("datagram budget {0} too small")]
    Budget(usize),
    #[error("reed-solomon: {0}")]
    Fec(String),
}

impl MediaHeader {
    pub fn write_array(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = self.kind as u8;
        out[1] = self.stream;
        out[2] = self.flags;
        out[3] = HEADER_VERSION;
        out[4..8].copy_from_slice(&self.frame_index.to_be_bytes());
        out[8..12].copy_from_slice(&self.frame_len.to_be_bytes());
        out[12..14].copy_from_slice(&self.shard_index.to_be_bytes());
        out[14..16].copy_from_slice(&self.data_shards.to_be_bytes());
        out[16..18].copy_from_slice(&self.parity_shards.to_be_bytes());
        out[18..20].copy_from_slice(&self.shard_len.to_be_bytes());
        out[20..28].copy_from_slice(&self.pts_us.to_be_bytes());
        out
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.write_array());
    }

    /// Parse and validate a header from an untrusted datagram.
    pub fn parse(d: &[u8]) -> Result<Self, MediaError> {
        if d.len() < HEADER_LEN {
            return Err(MediaError::Short);
        }
        if d[3] != HEADER_VERSION {
            return Err(MediaError::Version(d[3]));
        }
        let kind = MediaKind::from_u8(d[0]).ok_or(MediaError::Kind(d[0]))?;
        let u16at = |i: usize| u16::from_be_bytes([d[i], d[i + 1]]);
        let u32at = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        let h = MediaHeader {
            kind,
            stream: d[1],
            flags: d[2],
            frame_index: u32at(4),
            frame_len: u32at(8),
            shard_index: u16at(12),
            data_shards: u16at(14),
            parity_shards: u16at(16),
            shard_len: u16at(18),
            pts_us: u64::from_be_bytes(d[20..28].try_into().expect("8 bytes")),
        };
        let (fl, ds, ps, sl) =
            (h.frame_len as usize, h.data_shards as usize, h.parity_shards as usize, h.shard_len as usize);
        let consistent = (1..=MAX_DATA_SHARDS).contains(&ds)
            && sl >= 2
            && sl % 2 == 0
            && fl <= MAX_FRAME_LEN
            && ps <= ds
            && (h.shard_index as usize) < ds + ps
            && ds * sl >= fl
            && (ds - 1) * sl < fl.max(1)
            && d.len() == HEADER_LEN + sl;
        if !consistent {
            return Err(MediaError::Inconsistent);
        }
        Ok(h)
    }
}

/// Largest shard payload that fits a datagram budget (even, as RS requires).
pub fn max_shard_len(max_datagram: usize) -> Result<usize, MediaError> {
    let room = max_datagram.checked_sub(HEADER_LEN).ok_or(MediaError::Budget(max_datagram))?;
    let s = room & !1;
    if s < 2 { Err(MediaError::Budget(max_datagram)) } else { Ok(s) }
}

/// Parameters for one frame to packetize.
#[derive(Debug, Clone, Copy)]
pub struct FrameMeta {
    pub kind: MediaKind,
    pub stream: u8,
    pub frame_index: u32,
    pub flags: u8,
    pub pts_us: u64,
}

/// Contiguous slab of equal-sized datagrams produced for one media frame.
///
/// Storing every datagram for a frame in a single backing buffer avoids 50–800 per-shard heap
/// allocations per frame; callers using `bytes::Bytes` can convert `buf` once and hand zero-copy
/// `Bytes::slice` views straight to QUIC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketBatch {
    pub buf: Vec<u8>,
    pub dgram_len: usize,
    pub count: usize,
}

impl PacketBatch {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn total_bytes(&self) -> usize {
        self.buf.len()
    }

    pub fn get(&self, index: usize) -> &[u8] {
        let start = index * self.dgram_len;
        &self.buf[start..start + self.dgram_len]
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.buf.chunks_exact(self.dgram_len)
    }
}

/// Reusable frame packetizer that keeps its Reed-Solomon SIMD encoder workspace and tail
/// padding buffer warm across frames, reducing per-frame allocations to a single contiguous
/// [`PacketBatch`] slab.
#[derive(Default)]
pub struct Packetizer {
    encoder: Option<ReedSolomonEncoder>,
    last_padded: Vec<u8>,
}

impl Packetizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Split a frame into a single contiguous [`PacketBatch`] of equal-length datagrams, with
    /// Reed-Solomon parity shards appended. Every datagram is at most `max_datagram` bytes.
    pub fn packetize_batch(
        &mut self,
        meta: FrameMeta,
        payload: &[u8],
        fec_percent: u8,
        min_parity: u16,
        max_datagram: usize,
    ) -> Result<PacketBatch, MediaError> {
        if payload.len() > MAX_FRAME_LEN {
            return Err(MediaError::FrameTooLarge(payload.len()));
        }
        let max_shard = max_shard_len(max_datagram)?;
        let data_shards = payload.len().div_ceil(max_shard).max(1);
        if data_shards > MAX_DATA_SHARDS {
            return Err(MediaError::FrameTooLarge(payload.len()));
        }
        // Spread bytes evenly so small frames (audio) do not pay for a full shard.
        let shard_len = (payload.len().div_ceil(data_shards).max(2) + 1) & !1;
        let mut parity_shards = 0usize;
        if fec_percent > 0 {
            // Sunshine: parity = ceil(data * pct / 100), raised to the minimum floor.
            parity_shards = (data_shards * fec_percent as usize).div_ceil(100).max(min_parity as usize);
            parity_shards = parity_shards.min(data_shards);
        }

        let total = data_shards + parity_shards;
        let dgram_len = HEADER_LEN + shard_len;
        debug_assert!(dgram_len <= max_datagram);
        let mut buf = Vec::with_capacity(total * dgram_len);
        let mut hdr = MediaHeader {
            kind: meta.kind,
            stream: meta.stream,
            flags: meta.flags,
            frame_index: meta.frame_index,
            frame_len: payload.len() as u32,
            shard_index: 0,
            data_shards: data_shards as u16,
            parity_shards: parity_shards as u16,
            shard_len: shard_len as u16,
            pts_us: meta.pts_us,
        }
        .write_array();

        let mut enc = if parity_shards > 0 {
            let encoder = match self.encoder.as_mut() {
                Some(enc) => {
                    enc.reset(data_shards, parity_shards, shard_len)
                        .map_err(|e| MediaError::Fec(e.to_string()))?;
                    enc
                }
                None => self.encoder.insert(
                    ReedSolomonEncoder::new(data_shards, parity_shards, shard_len)
                        .map_err(|e| MediaError::Fec(e.to_string()))?,
                ),
            };
            Some(encoder)
        } else {
            None
        };

        for i in 0..data_shards {
            let start = (i * shard_len).min(payload.len());
            let end = ((i + 1) * shard_len).min(payload.len());
            let raw = &payload[start..end];
            let shard = if raw.len() == shard_len {
                raw
            } else {
                // Only the final shard can be shorter than `shard_len` (including empty payloads).
                debug_assert_eq!(i + 1, data_shards);
                self.last_padded.clear();
                self.last_padded.reserve(shard_len);
                self.last_padded.extend_from_slice(raw);
                self.last_padded.resize(shard_len, 0); // zero-pad the last shard, as Sunshine does
                self.last_padded.as_slice()
            };
            hdr[12..14].copy_from_slice(&(i as u16).to_be_bytes());
            buf.extend_from_slice(&hdr);
            buf.extend_from_slice(shard);
            if let Some(encoder) = enc.as_deref_mut() {
                encoder.add_original_shard(shard).map_err(|e| MediaError::Fec(e.to_string()))?;
            }
        }

        if let Some(encoder) = enc {
            let result = encoder.encode().map_err(|e| MediaError::Fec(e.to_string()))?;
            for (p_idx, parity_shard) in result.recovery_iter().enumerate() {
                hdr[12..14].copy_from_slice(&((data_shards + p_idx) as u16).to_be_bytes());
                buf.extend_from_slice(&hdr);
                buf.extend_from_slice(parity_shard);
            }
        }

        debug_assert_eq!(buf.len(), total * dgram_len);
        Ok(PacketBatch { buf, dgram_len, count: total })
    }
}

/// Split a frame into datagrams, with Reed-Solomon parity shards appended.
///
/// Every returned datagram is at most `max_datagram` bytes.
pub fn packetize(
    meta: FrameMeta,
    payload: &[u8],
    fec_percent: u8,
    min_parity: u16,
    max_datagram: usize,
) -> Result<Vec<Vec<u8>>, MediaError> {
    let batch = Packetizer::new().packetize_batch(meta, payload, fec_percent, min_parity, max_datagram)?;
    Ok(batch.iter().map(<[u8]>::to_vec).collect())
}

/// A completed frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: MediaKind,
    pub stream: u8,
    pub index: u32,
    pub keyframe: bool,
    pub pts_us: u64,
    pub data: Vec<u8>,
    /// True when parity shards were needed to rebuild the frame.
    pub used_fec: bool,
}

/// What the reassembler reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    Frame(Frame),
    /// Frames `first..=last` cannot be completed. Frames are dropped until a
    /// keyframe arrives; the receiver should ask for one.
    Lost {
        first: u32,
        last: u32,
    },
    /// A frame was dropped because no keyframe has arrived since the stream
    /// started or since a loss. Sent for every such frame; rate-limit upstream.
    NeedKeyframe,
}

const MISSING_SLOT: u32 = u32::MAX;

enum ShardStore {
    /// Zero-copy in-place frame buffer for small/medium frames (`ds <= FLAT_MAX_SHARDS` and
    /// `ds * sl <= FLAT_MAX_BYTES`): data shards write straight into the final `Frame::data`
    /// allocation, so non-FEC assembly moves `data` out with zero extra copies.
    Flat { data: Vec<u8>, present: u64, parity: Vec<(u16, Vec<u8>)>, ds: usize, sl: usize },
    /// Growable contiguous byte slab for larger frames (`<= SPARSE_THRESHOLD` shards): avoids
    /// hundreds of per-shard `Vec<u8>` mallocs/frees while growing strictly with received bytes
    /// (zero memory amplification from partial hostile frames).
    Slab { slots: Vec<u32>, slab: Vec<u8> },
    /// Sparse map for frames above `SPARSE_THRESHOLD` shards.
    Sparse(BTreeMap<u16, Vec<u8>>),
}

impl ShardStore {
    fn new(ds: usize, total: usize, sl: usize, allow_flat: bool) -> Self {
        if allow_flat && ds <= FLAT_MAX_SHARDS && ds.saturating_mul(sl) <= FLAT_MAX_BYTES {
            Self::Flat { data: vec![0u8; ds * sl], present: 0, parity: Vec::new(), ds, sl }
        } else if total <= SPARSE_THRESHOLD {
            Self::Slab { slots: vec![MISSING_SLOT; total], slab: Vec::new() }
        } else {
            Self::Sparse(BTreeMap::new())
        }
    }

    fn contains(&self, index: u16) -> bool {
        match self {
            Self::Flat { present, parity, ds, .. } => {
                let idx = index as usize;
                if idx < *ds {
                    (*present & (1u64 << idx)) != 0
                } else {
                    let p_idx = (idx - *ds) as u16;
                    parity.iter().any(|(pi, _)| *pi == p_idx)
                }
            }
            Self::Slab { slots, .. } => slots[index as usize] != MISSING_SLOT,
            Self::Sparse(m) => m.contains_key(&index),
        }
    }

    fn insert(&mut self, index: u16, payload: &[u8]) {
        match self {
            Self::Flat { data, present, parity, ds, sl } => {
                let idx = index as usize;
                if idx < *ds {
                    let start = idx * *sl;
                    data[start..start + *sl].copy_from_slice(payload);
                    *present |= 1u64 << idx;
                } else {
                    parity.push(((idx - *ds) as u16, payload.to_vec()));
                }
            }
            Self::Slab { slots, slab } => {
                let off = slab.len() as u32;
                slab.extend_from_slice(payload);
                slots[index as usize] = off;
            }
            Self::Sparse(m) => {
                m.insert(index, payload.to_vec());
            }
        }
    }
}

struct Partial {
    hdr: MediaHeader,
    shards: ShardStore,
    received: usize,
    bytes: usize,
}

/// Rebuilds frames of one stream (one display, or one audio stream).
#[derive(Default)]
pub struct Reassembler {
    pending: BTreeMap<u32, Partial>,
    pending_bytes: usize,
    decoder: Option<ReedSolomonDecoder>,
    last_done: Option<u32>,
    waiting_for_key: bool,
    asked_for_key: bool,
    started: bool,
    /// Datagrams rejected as malformed or inconsistent.
    pub rejected: u64,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes of shard payloads currently buffered across incomplete frames.
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Feed one datagram; returns completed frames and loss notices.
    pub fn push(&mut self, datagram: &[u8]) -> Vec<MediaEvent> {
        let mut events = Vec::new();
        self.push_into(datagram, &mut events);
        events
    }

    /// Feed one datagram, appending completed frames and loss notices into `events` so hot
    /// receive loops can reuse one event buffer across datagrams.
    pub fn push_into(&mut self, datagram: &[u8], events: &mut Vec<MediaEvent>) {
        let Ok(h) = MediaHeader::parse(datagram) else {
            self.rejected += 1;
            return;
        };
        if self.last_done.is_some_and(|l| h.frame_index <= l) {
            return; // late shard of a frame already done or given up
        }
        self.give_up_before(h.frame_index.saturating_sub(LOSS_WINDOW), events);
        let shard_payload = &datagram[HEADER_LEN..];
        let shard_bytes = shard_payload.len();

        // Fast path for single-shard frames (100% of audio and small frames): complete
        // immediately without touching `self.pending` or `ShardStore`.
        if h.data_shards == 1
            && h.shard_index == 0
            && self.pending.len() < MAX_PENDING
            && !self.pending.contains_key(&h.frame_index)
        {
            let frame = Frame {
                kind: h.kind,
                stream: h.stream,
                index: h.frame_index,
                keyframe: h.flags & FLAG_KEYFRAME != 0,
                pts_us: h.pts_us,
                data: shard_payload[..h.frame_len as usize].to_vec(),
                used_fec: false,
            };
            self.complete(frame, events);
            return;
        }

        if let Some(p) = self.pending.get(&h.frame_index) {
            if !same_frame(&p.hdr, &h) {
                self.rejected += 1;
                return;
            }
            if p.shards.contains(h.shard_index) {
                return;
            }
        } else if self.pending.len() >= MAX_PENDING {
            // Evict the oldest pending frame and advance `last_done` so late shards cannot thrash.
            let oldest = *self.pending.keys().next().expect("non-empty");
            if oldest < h.frame_index {
                self.give_up_through(oldest, events);
            } else {
                // Incoming frame is older than every queued frame while at capacity: give up on it.
                self.give_up_through(h.frame_index, events);
                return;
            }
        }
        // Enforce the total byte budget BEFORE allocating/inserting this shard.
        while self.pending_bytes.saturating_add(shard_bytes) > MAX_PENDING_BYTES {
            let Some(&oldest) = self.pending.keys().next() else {
                self.rejected += 1;
                return;
            };
            self.give_up_through(oldest, events);
            if self.last_done.is_some_and(|l| h.frame_index <= l) {
                // The incoming frame itself breached the per-stream byte budget.
                self.rejected += 1;
                return;
            }
        }
        let ds = h.data_shards as usize;
        let sl = h.shard_len as usize;
        let total = ds + h.parity_shards as usize;
        let allow_flat = self.pending_bytes.saturating_add(ds.saturating_mul(sl)) <= MAX_PENDING_BYTES;
        let p = self.pending.entry(h.frame_index).or_insert_with(|| Partial {
            hdr: h,
            shards: ShardStore::new(ds, total, sl, allow_flat),
            received: 0,
            bytes: 0,
        });
        if !same_frame(&p.hdr, &h) {
            self.rejected += 1;
            return;
        }
        if !p.shards.contains(h.shard_index) {
            p.shards.insert(h.shard_index, shard_payload);
            p.received += 1;
            p.bytes += shard_bytes;
            self.pending_bytes += shard_bytes;
        }
        if p.received >= ds {
            let p = self.pending.remove(&h.frame_index).expect("present");
            self.pending_bytes = self.pending_bytes.saturating_sub(p.bytes);
            match assemble(p, &mut self.decoder) {
                Ok(frame) => self.complete(frame, events),
                Err(_) => self.rejected += 1,
            }
        }
        debug_assert_eq!(self.pending_bytes, self.pending.values().map(|p| p.bytes).sum::<usize>());
    }

    fn retain_pending(&mut self, mut keep: impl FnMut(u32) -> bool) {
        self.pending.retain(|&k, p| {
            if keep(k) {
                true
            } else {
                self.pending_bytes = self.pending_bytes.saturating_sub(p.bytes);
                false
            }
        });
    }

    /// Declare every frame up to and including `last` that is not done yet as lost.
    fn give_up_through(&mut self, last: u32, events: &mut Vec<MediaEvent>) {
        let first = match self.last_done {
            Some(l) => match l.checked_add(1) {
                Some(next) => next,
                None => {
                    self.retain_pending(|k| k > last);
                    return;
                }
            },
            None => match self.pending.keys().next() {
                Some(&k) => k,
                None => return,
            },
        };
        if first > last {
            self.retain_pending(|k| k > last);
            return;
        }
        self.retain_pending(|k| k > last);
        events.push(MediaEvent::Lost { first, last });
        self.last_done = Some(last);
        self.waiting_for_key = true;
    }

    /// Declare every frame below `cutoff` that is not done yet as lost.
    fn give_up_before(&mut self, cutoff: u32, events: &mut Vec<MediaEvent>) {
        if let Some(last) = cutoff.checked_sub(1) {
            self.give_up_through(last, events);
        }
    }

    fn complete(&mut self, frame: Frame, events: &mut Vec<MediaEvent>) {
        let idx = frame.index;
        // Older incomplete frames can never be delivered in order any more.
        self.retain_pending(|k| k > idx);
        if !self.started {
            self.waiting_for_key = true;
        }
        let expected = self.last_done.map(|l| l.wrapping_add(1));
        self.last_done = Some(idx);
        if let Some(exp) = expected
            && idx != exp
        {
            events.push(MediaEvent::Lost { first: exp, last: idx.wrapping_sub(1) });
            self.waiting_for_key = true;
            self.asked_for_key = true;
        }
        if self.waiting_for_key && !frame.keyframe {
            // Like Moonlight: drop until the next IDR, and keep asking (the
            // keyframe we asked for may itself have been lost). The receiver
            // rate-limits the requests it sends.
            if !self.asked_for_key {
                events.push(MediaEvent::NeedKeyframe);
            }
            self.asked_for_key = false;
            return;
        }
        self.started = true;
        self.waiting_for_key = false;
        self.asked_for_key = false;
        events.push(MediaEvent::Frame(frame));
    }
}

fn same_frame(a: &MediaHeader, b: &MediaHeader) -> bool {
    a.frame_len == b.frame_len
        && a.data_shards == b.data_shards
        && a.parity_shards == b.parity_shards
        && a.shard_len == b.shard_len
        && a.kind == b.kind
        && a.stream == b.stream
}

fn get_decoder(
    slot: &mut Option<ReedSolomonDecoder>,
    ds: usize,
    ps: usize,
    sl: usize,
) -> Result<&mut ReedSolomonDecoder, MediaError> {
    if let Some(dec) = slot.as_mut() {
        dec.reset(ds, ps, sl).map_err(|e| MediaError::Fec(e.to_string()))?;
    } else {
        *slot = Some(ReedSolomonDecoder::new(ds, ps, sl).map_err(|e| MediaError::Fec(e.to_string()))?);
    }
    Ok(slot.as_mut().expect("decoder initialized"))
}

fn assemble(p: Partial, decoder: &mut Option<ReedSolomonDecoder>) -> Result<Frame, MediaError> {
    let h = p.hdr;
    let ds = h.data_shards as usize;
    let ps = h.parity_shards as usize;
    let sl = h.shard_len as usize;
    let mut used_fec = false;
    let mut out = match p.shards {
        ShardStore::Flat { mut data, present, parity, .. } => {
            let all_mask = if ds == 64 { u64::MAX } else { (1u64 << ds) - 1 };
            if present != all_mask {
                used_fec = true;
                let dec = get_decoder(decoder, ds, ps, sl)?;
                for i in 0..ds {
                    if (present & (1u64 << i)) != 0 {
                        dec.add_original_shard(i, &data[i * sl..(i + 1) * sl])
                            .map_err(|e| MediaError::Fec(e.to_string()))?;
                    }
                }
                for (r, p_bytes) in &parity {
                    dec.add_recovery_shard(*r as usize, p_bytes)
                        .map_err(|e| MediaError::Fec(e.to_string()))?;
                }
                let result = dec.decode().map_err(|e| MediaError::Fec(e.to_string()))?;
                for (i, restored) in result.restored_original_iter() {
                    data[i * sl..(i + 1) * sl].copy_from_slice(restored);
                }
            }
            data
        }
        ShardStore::Slab { slots, slab } => {
            let mut out = vec![0u8; ds * sl];
            let mut missing = false;
            for (i, &off) in slots[..ds].iter().enumerate() {
                if off != MISSING_SLOT {
                    let off = off as usize;
                    out[i * sl..(i + 1) * sl].copy_from_slice(&slab[off..off + sl]);
                } else {
                    missing = true;
                }
            }
            if missing {
                used_fec = true;
                let dec = get_decoder(decoder, ds, ps, sl)?;
                for (i, &off) in slots[..ds].iter().enumerate() {
                    if off != MISSING_SLOT {
                        dec.add_original_shard(i, &out[i * sl..(i + 1) * sl])
                            .map_err(|e| MediaError::Fec(e.to_string()))?;
                    }
                }
                for (r, &off) in slots[ds..].iter().enumerate() {
                    if off != MISSING_SLOT {
                        let off = off as usize;
                        dec.add_recovery_shard(r, &slab[off..off + sl])
                            .map_err(|e| MediaError::Fec(e.to_string()))?;
                    }
                }
                let result = dec.decode().map_err(|e| MediaError::Fec(e.to_string()))?;
                for (i, restored) in result.restored_original_iter() {
                    out[i * sl..(i + 1) * sl].copy_from_slice(restored);
                }
            }
            out
        }
        ShardStore::Sparse(map) => {
            let mut out = vec![0u8; ds * sl];
            let mut missing = false;
            for i in 0..ds {
                if let Some(s) = map.get(&(i as u16)) {
                    out[i * sl..(i + 1) * sl].copy_from_slice(s);
                } else {
                    missing = true;
                }
            }
            if missing {
                used_fec = true;
                let dec = get_decoder(decoder, ds, ps, sl)?;
                for i in 0..ds {
                    if map.contains_key(&(i as u16)) {
                        dec.add_original_shard(i, &out[i * sl..(i + 1) * sl])
                            .map_err(|e| MediaError::Fec(e.to_string()))?;
                    }
                }
                for (&idx, s) in &map {
                    if idx as usize >= ds {
                        dec.add_recovery_shard(idx as usize - ds, s)
                            .map_err(|e| MediaError::Fec(e.to_string()))?;
                    }
                }
                let result = dec.decode().map_err(|e| MediaError::Fec(e.to_string()))?;
                for (i, restored) in result.restored_original_iter() {
                    out[i * sl..(i + 1) * sl].copy_from_slice(restored);
                }
            }
            out
        }
    };
    out.truncate(h.frame_len as usize);
    Ok(Frame {
        kind: h.kind,
        stream: h.stream,
        index: h.frame_index,
        keyframe: h.flags & FLAG_KEYFRAME != 0,
        pts_us: h.pts_us,
        data: out,
        used_fec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_DATAGRAM;

    fn meta(i: u32, key: bool) -> FrameMeta {
        FrameMeta {
            kind: MediaKind::Video,
            stream: 1,
            frame_index: i,
            flags: if key { FLAG_KEYFRAME } else { 0 },
            pts_us: 42,
        }
    }

    fn payload(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    fn frames(ev: Vec<MediaEvent>) -> Vec<Frame> {
        ev.into_iter().filter_map(|e| if let MediaEvent::Frame(f) = e { Some(f) } else { None }).collect()
    }

    #[test]
    fn every_datagram_fits_the_budget() {
        for len in [0, 1, 2, 1071, 1072, 1073, 50_000, 300_000] {
            let pk = packetize(meta(0, true), &payload(len, 1), 20, 2, MAX_DATAGRAM).unwrap();
            assert!(pk.iter().all(|d| d.len() <= MAX_DATAGRAM), "len {len}");
        }
    }

    #[test]
    fn parity_count_follows_sunshine() {
        let pk = packetize(meta(0, true), &payload(100 * 1072, 1), 20, 2, MAX_DATAGRAM).unwrap();
        let h = MediaHeader::parse(&pk[0]).unwrap();
        assert_eq!((h.data_shards, h.parity_shards), (100, 20));
        // tiny frame: the minimum parity floor applies (capped at 100%)
        let pk = packetize(meta(0, true), &payload(10, 1), 20, 2, MAX_DATAGRAM).unwrap();
        let h = MediaHeader::parse(&pk[0]).unwrap();
        assert_eq!((h.data_shards, h.parity_shards), (1, 1));
    }

    #[test]
    fn roundtrip_without_loss() {
        let data = payload(123_457, 3);
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        for d in packetize(meta(0, true), &data, 20, 2, MAX_DATAGRAM).unwrap() {
            out.extend(frames(r.push(&d)));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, data);
        assert!(!out[0].used_fec);
    }

    #[test]
    fn camera_frames_use_the_video_packetization_and_keep_their_stream() {
        let data = payload(300_000, 5);
        let camera = FrameMeta { kind: MediaKind::Camera, stream: 2, ..meta(7, true) };
        let pk = packetize(camera, &data, 20, 2, MAX_DATAGRAM).unwrap();
        assert_eq!(pk[0][0], 4);
        assert_eq!(pk[0][1], 2);
        let mut r = Reassembler::new();
        let out: Vec<Frame> = pk.iter().flat_map(|d| frames(r.push(d))).collect();
        assert_eq!(out.len(), 1);
        assert_eq!(
            (out[0].kind, out[0].stream, out[0].index, out[0].keyframe),
            (MediaKind::Camera, 2, 7, true)
        );
        assert_eq!(out[0].data, data);
    }

    #[test]
    fn fec_recovers_chosen_losses() {
        let data = payload(100 * 1072 - 5, 9);
        let pk = packetize(meta(0, true), &data, 20, 2, MAX_DATAGRAM).unwrap();
        assert_eq!(pk.len(), 120);
        // drop 15 data shards (incl. first and last) and 5 parity: exactly at the limit
        let drop: Vec<usize> = (0..14).map(|i| i * 7 % 100).chain([99, 100, 105, 110, 115, 119]).collect();
        let mut r = Reassembler::new();
        let mut out = Vec::new();
        for (i, d) in pk.iter().enumerate().rev() {
            if !drop.contains(&i) {
                out.extend(frames(r.push(d)));
            }
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, data);
        assert!(out[0].used_fec);
    }

    #[test]
    fn too_many_losses_then_keyframe_recovery() {
        let mut r = Reassembler::new();
        let mut ev = Vec::new();
        let f0 = payload(5000, 0);
        for d in packetize(meta(0, true), &f0, 20, 2, MAX_DATAGRAM).unwrap() {
            ev.extend(r.push(&d));
        }
        // frame 1 loses more shards than parity can rebuild
        let f1 = packetize(meta(1, false), &payload(20_000, 1), 20, 2, MAX_DATAGRAM).unwrap();
        for d in &f1[5..] {
            ev.extend(r.push(d));
        }
        // frame 2 (not a keyframe) completes: 1 is lost, 2 is dropped
        for d in packetize(meta(2, false), &payload(4000, 2), 20, 2, MAX_DATAGRAM).unwrap() {
            ev.extend(r.push(&d));
        }
        // frame 3 is a keyframe: delivered
        for d in packetize(meta(3, true), &payload(4000, 3), 20, 2, MAX_DATAGRAM).unwrap() {
            ev.extend(r.push(&d));
        }
        let idx: Vec<String> = ev
            .iter()
            .map(|e| match e {
                MediaEvent::Frame(f) => format!("F{}", f.index),
                MediaEvent::Lost { first, last } => format!("L{first}-{last}"),
                MediaEvent::NeedKeyframe => "K".into(),
            })
            .collect();
        // Lost reports 1; frame 2 is dropped (already asked via Lost); 3 is the keyframe.
        assert_eq!(idx, ["F0", "L1-1", "F3"]);
    }

    #[test]
    fn loss_is_reported_even_when_nothing_completes() {
        let mut r = Reassembler::new();
        let mut ev = Vec::new();
        for d in packetize(meta(0, true), &payload(3000, 0), 20, 2, MAX_DATAGRAM).unwrap() {
            ev.extend(r.push(&d));
        }
        // frames 1..=5 each arrive with only their first shard (heavy loss)
        for i in 1..=5 {
            let d = packetize(meta(i, false), &payload(20_000, 1), 20, 2, MAX_DATAGRAM).unwrap().remove(0);
            ev.extend(r.push(&d));
        }
        // shards of frame 5 arrive: frame 1 (older than 5 - LOSS_WINDOW) is given up
        let lost: Vec<_> = ev.iter().filter(|e| matches!(e, MediaEvent::Lost { .. })).cloned().collect();
        assert_eq!(lost, vec![MediaEvent::Lost { first: 1, last: 1 }]);
        // a keyframe after the loss is delivered
        ev.clear();
        for d in packetize(meta(9, true), &payload(3000, 9), 20, 2, MAX_DATAGRAM).unwrap() {
            ev.extend(r.push(&d));
        }
        assert!(ev.iter().any(|e| matches!(e, MediaEvent::Frame(f) if f.index == 9)));
    }

    #[test]
    fn stream_starting_without_keyframe_keeps_asking() {
        let mut r = Reassembler::new();
        let mut ev = Vec::new();
        for i in 5..8 {
            for d in packetize(meta(i, false), &payload(100, 0), 0, 0, MAX_DATAGRAM).unwrap() {
                ev.extend(r.push(&d));
            }
        }
        assert_eq!(ev, vec![MediaEvent::NeedKeyframe; 3]);
    }

    #[test]
    fn hostile_shard_counts_do_not_panic() {
        let mut d = Vec::new();
        MediaHeader {
            kind: MediaKind::Video,
            stream: 0,
            flags: FLAG_KEYFRAME,
            frame_index: 0,
            frame_len: 65536,
            shard_index: 0,
            data_shards: 32768,
            parity_shards: 32768,
            shard_len: 2,
            pts_us: 0,
        }
        .write(&mut d);
        d.extend_from_slice(&[0, 0]);
        let mut r = Reassembler::new();
        let _ = r.push(&d);
    }

    #[test]
    fn malformed_datagrams_are_rejected() {
        let mut r = Reassembler::new();
        assert!(r.push(&[1, 2, 3]).is_empty());
        let mut d = packetize(meta(0, true), &payload(3000, 0), 20, 2, MAX_DATAGRAM).unwrap().remove(0);
        d[14] = 0xff; // data_shards no longer matches frame_len
        assert!(r.push(&d).is_empty());
        assert_eq!(r.rejected, 2);
    }

    #[test]
    fn packetize_wire_format_is_stable_across_empty_tiny_and_multi_shard_frames() {
        // Golden invariants for installed<->new wire compatibility: header bytes, shard sizing,
        // zero-padding of the final shard, and Reed-Solomon parity bytes.
        let empty = packetize(meta(0, true), &[], 20, 2, MAX_DATAGRAM).unwrap();
        assert_eq!(empty.len(), 2, "empty payload keeps data_shards=1, parity=1");
        let eh = MediaHeader::parse(&empty[0]).unwrap();
        assert_eq!((eh.frame_len, eh.data_shards, eh.parity_shards, eh.shard_len), (0, 1, 1, 2));
        assert_eq!(&empty[0][HEADER_LEN..], &[0, 0]);
        assert_eq!(&empty[1][HEADER_LEN..], &[0, 0]);

        for len in [0usize, 1, 2, 3, 1071, 1072, 1073, 10_000, 65_537] {
            let data = payload(len, (len & 0xff) as u8);
            let pk = packetize(meta(42, true), &data, 20, 2, MAX_DATAGRAM).unwrap();
            let h = MediaHeader::parse(&pk[0]).unwrap();
            let ds = h.data_shards as usize;
            let sl = h.shard_len as usize;
            let expected_data: Vec<Vec<u8>> = (0..ds)
                .map(|i| {
                    let s = (i * sl).min(data.len());
                    let e = ((i + 1) * sl).min(data.len());
                    let mut v = data[s..e].to_vec();
                    v.resize(sl, 0);
                    v
                })
                .collect();
            let expected_parity =
                reed_solomon_simd::encode(ds, h.parity_shards as usize, &expected_data).unwrap();
            for (i, shard) in expected_data.iter().chain(&expected_parity).enumerate() {
                assert_eq!(&pk[i][HEADER_LEN..], shard.as_slice(), "len={len} shard={i}");
            }
        }
    }

    #[test]
    fn hostile_65536_shard_flood_uses_sparse_store_without_amplification() {
        let mut r = Reassembler::new();
        for frame_index in 0..16u32 {
            let mut d = Vec::with_capacity(HEADER_LEN + 2);
            MediaHeader {
                kind: MediaKind::Video,
                stream: 0,
                flags: FLAG_KEYFRAME,
                frame_index,
                frame_len: 65536,
                shard_index: 0,
                data_shards: 32768,
                parity_shards: 32768,
                shard_len: 2,
                pts_us: 0,
            }
            .write(&mut d);
            d.extend_from_slice(&[0xaa, 0xbb]);
            let _ = r.push(&d);
        }
        // Only the 2-byte payloads retained within LOSS_WINDOW are buffered (<= 8 bytes total).
        assert!(r.pending_bytes() <= 16, "unexpected buffered bytes: {}", r.pending_bytes());

        // A legitimate sparse frame (> SPARSE_THRESHOLD shards) still completes and repairs via FEC.
        let big = payload(2500 * 1072 - 7, 13);
        let pk = packetize(meta(100, true), &big, 5, 2, MAX_DATAGRAM).unwrap();
        assert!(pk.len() > SPARSE_THRESHOLD);
        let mut r2 = Reassembler::new();
        let mut got = Vec::new();
        for (i, d) in pk.iter().enumerate() {
            if i == 0 || i == 1234 || i == 2499 {
                continue; // drop 3 data shards; parity must rebuild them through Sparse store
            }
            got.extend(frames(r2.push(d)));
        }
        assert_eq!(got.len(), 1);
        assert!(got[0].used_fec);
        assert_eq!(got[0].data, big);
        assert_eq!(r2.pending_bytes(), 0);
    }

    #[test]
    fn pending_byte_budget_evicts_oldest_emits_lost_and_prevents_reallocation_thrash() {
        let mut r = Reassembler::new();
        let mut saw_lost = false;
        // Stream 4 incomplete ~3 MiB frames (within LOSS_WINDOW of each other so only the
        // 8 MiB byte budget triggers eviction).
        let big = payload(3 << 20, 7);
        for idx in 0..4u32 {
            let pk = packetize(meta(idx, idx == 0), &big, 0, 0, MAX_DATAGRAM).unwrap();
            // Feed all shards except the last so none completes.
            for d in &pk[..pk.len() - 1] {
                let ev = r.push(d);
                if ev.iter().any(|e| matches!(e, MediaEvent::Lost { .. })) {
                    saw_lost = true;
                }
                assert!(
                    r.pending_bytes() <= MAX_PENDING_BYTES,
                    "budget exceeded: {} > {MAX_PENDING_BYTES}",
                    r.pending_bytes()
                );
            }
        }
        assert!(saw_lost, "byte budget eviction must emit MediaEvent::Lost");
        let after_evict = r.pending_bytes();
        // Late shards of frame 0 (already evicted and passed by `last_done`) must not re-allocate.
        let late = packetize(meta(0, true), &big, 0, 0, MAX_DATAGRAM).unwrap().remove(0);
        assert!(r.push(&late).is_empty());
        assert_eq!(r.pending_bytes(), after_evict, "late shard of evicted frame must not allocate");

        // Next IDR recovers cleanly.
        let idr_data = payload(4096, 99);
        let mut recovered = Vec::new();
        for d in packetize(meta(4, true), &idr_data, 20, 2, MAX_DATAGRAM).unwrap() {
            recovered.extend(frames(r.push(&d)));
        }
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].index, 4);
        assert_eq!(recovered[0].data, idr_data);
    }

    #[test]
    fn ten_thousand_half_frames_stay_bounded_and_recover_on_idr() {
        let mut r = Reassembler::new();
        let sample = payload(4096, 11);
        for idx in 0..10_000u32 {
            let shard0 = packetize(meta(idx, false), &sample, 20, 2, MAX_DATAGRAM).unwrap().remove(0);
            let _ = r.push(&shard0);
            assert!(r.pending_bytes() <= MAX_PENDING_BYTES);
            assert!(r.pending.len() <= MAX_PENDING);
        }
        let idr = payload(8192, 55);
        let got: Vec<Frame> = packetize(meta(10_000, true), &idr, 20, 2, MAX_DATAGRAM)
            .unwrap()
            .into_iter()
            .flat_map(|d| frames(r.push(&d)))
            .collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].index, 10_000);
        assert_eq!(got[0].data, idr);
    }

    #[test]
    fn lossy_and_reordered_stream_recovers_cleanly_at_5_and_10_percent_loss() {
        for loss_pct in [5u64, 10u64] {
            let mut r = Reassembler::new();
            let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ loss_pct;
            let mut next_u64 = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut expected = BTreeMap::new();
            let mut wire = Vec::new();
            for idx in 0..120u32 {
                let key = idx % 20 == 0;
                let data = payload(if key { 18_000 } else { 6_000 }, (idx & 0xff) as u8);
                expected.insert(idx, data.clone());
                let mut pk = packetize(meta(idx, key), &data, 20, 2, MAX_DATAGRAM).unwrap();
                // Deterministic drop at `loss_pct`%.
                pk.retain(|_| next_u64() % 100 >= loss_pct);
                wire.extend(pk);
            }
            // Mild bursty reordering across neighboring datagrams.
            for chunk in wire.chunks_mut(7) {
                if chunk.len() >= 2 && next_u64().is_multiple_of(3) {
                    let last = chunk.len() - 1;
                    chunk.swap(0, last);
                }
            }
            let mut delivered = 0usize;
            let mut repaired = 0usize;
            for d in &wire {
                for ev in r.push(d) {
                    if let MediaEvent::Frame(f) = ev {
                        assert_eq!(f.data, expected[&f.index], "corrupted frame {} at {loss_pct}%", f.index);
                        delivered += 1;
                        repaired += usize::from(f.used_fec);
                    }
                }
            }
            assert!(delivered > 40, "too few frames delivered at {loss_pct}% loss: {delivered}");
            assert!(repaired > 0, "expected FEC repairs at {loss_pct}% loss");
            assert!(r.pending_bytes() <= MAX_PENDING_BYTES);
        }
    }

    #[test]
    fn max_frame_index_byte_budget_eviction_terminates() {
        let mut r = Reassembler::new();
        let shard_len = 1072usize;
        let data_shards = 8_396u16;
        let frame_len = (data_shards as u32) * (shard_len as u32);
        assert!((frame_len as usize) <= MAX_FRAME_LEN);
        let mut hdr = MediaHeader {
            kind: MediaKind::Video,
            stream: 0,
            flags: FLAG_KEYFRAME,
            frame_index: u32::MAX,
            pts_us: 1,
            frame_len,
            data_shards,
            parity_shards: 0,
            shard_index: 0,
            shard_len: shard_len as u16,
        };
        let mut buf = Vec::with_capacity(HEADER_LEN + shard_len);
        let mut evicted = false;
        // Pushing ~8,000 shards (~8.57 MiB) crosses the 8 MiB MAX_PENDING_BYTES budget on u32::MAX.
        for s in 0..8_000u16 {
            hdr.shard_index = s;
            buf.clear();
            hdr.write(&mut buf);
            buf.resize(HEADER_LEN + shard_len, 0);
            let events = r.push(&buf);
            if events.iter().any(|e| matches!(e, MediaEvent::Lost { last: u32::MAX, .. })) {
                evicted = true;
                break;
            }
        }
        assert!(evicted, "u32::MAX frame exceeding byte budget must evict and never spin");
        assert_eq!(r.pending_bytes(), 0);
        // Trailing shards of u32::MAX must now be silently rejected without panicking or allocating.
        hdr.shard_index = 8_001;
        buf.clear();
        hdr.write(&mut buf);
        buf.resize(HEADER_LEN + shard_len, 0);
        assert!(r.push(&buf).is_empty());
        assert_eq!(r.pending_bytes(), 0);
    }
}
