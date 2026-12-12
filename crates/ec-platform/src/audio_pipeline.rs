//! Audio plumbing between an OS capture callback and the Opus encoder. Platform
//! independent so Linux CI tests it; the macOS Core Audio tap feeds it.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/av_audio.mm (`systemAudioIOProc`, `initializeAudioBuffer`)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Same shape: the real-time IO proc only copies into a ring buffer (no allocation, no locks, no Opus), converting the device's channel
//! layout to stereo and writing silence when it gets no data, and a separate thread
//! drains the ring. Sunshine converts sample rate and channels with an AudioConverter
//! inside the IO proc; here channels are converted in the IO proc and the sample rate
//! on the consumer thread with a linear resampler (the aggregate device is asked for
//! 48 kHz first, so resampling is the exception).

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::opus::{self, CHANNELS, FRAME_SAMPLES, FRAME_VALUES, OpusError};

/// Lock-free single-producer single-consumer ring of f32 samples. Memory safe even if
/// misused (every slot is an atomic), but only correct with one producer and one consumer.
pub struct Ring {
    buf: Box<[AtomicU32]>,
    /// Total samples ever written / read; the difference is the fill level.
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicUsize,
    /// Samples per frame: pushes and pops move whole frames only, so a full ring can
    /// never split a left/right pair and swap the channels for good.
    unit: usize,
}

impl Ring {
    /// A ring of single samples.
    pub fn new(capacity: usize) -> Self {
        Self::with_unit(capacity, 1)
    }

    /// A ring of interleaved stereo (frames of two samples); `capacity` is in samples.
    pub fn stereo(capacity: usize) -> Self {
        Self::with_unit(capacity, 2)
    }

    fn with_unit(capacity: usize, unit: usize) -> Self {
        let capacity = capacity.max(unit) / unit * unit;
        Ring {
            buf: (0..capacity).map(|_| AtomicU32::new(0)).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            unit,
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Samples waiting to be read.
    pub fn len(&self) -> usize {
        self.head.load(Ordering::Acquire) - self.tail.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Samples that did not fit and were discarded so far.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Producer side. Never blocks or allocates; what does not fit is dropped (counted).
    pub fn push(&self, data: &[f32]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let free = self.buf.len() - (head - tail);
        let n = data.len().min(free) / self.unit * self.unit;
        for (i, s) in data[..n].iter().enumerate() {
            self.buf[(head + i) % self.buf.len()].store(s.to_bits(), Ordering::Relaxed);
        }
        self.head.store(head + n, Ordering::Release);
        if n < data.len() {
            self.dropped.fetch_add(data.len() - n, Ordering::Relaxed);
        }
        n
    }

    /// Consumer side: appends up to `max` samples to `out`.
    pub fn pop_into(&self, out: &mut Vec<f32>, max: usize) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let n = (head - tail).min(max) / self.unit * self.unit;
        out.reserve(n);
        for i in 0..n {
            out.push(f32::from_bits(self.buf[(tail + i) % self.buf.len()].load(Ordering::Relaxed)));
        }
        self.tail.store(tail + n, Ordering::Release);
        n
    }
}

/// Writes `frames` of interleaved device audio into `ring` as stereo, without allocating:
/// stereo passes through, mono is duplicated, more channels keep the first two.
pub fn push_as_stereo(ring: &Ring, input: &[f32], channels: usize) {
    if channels == 0 {
        return;
    }
    let frames = input.len() / channels;
    if channels == 2 {
        ring.push(&input[..frames * 2]);
        return;
    }
    let mut chunk = [0f32; 512];
    let mut filled = 0;
    for frame in input.chunks_exact(channels) {
        let l = frame[0];
        let r = if channels == 1 { frame[0] } else { frame[1] };
        chunk[filled] = l;
        chunk[filled + 1] = r;
        filled += 2;
        if filled == chunk.len() {
            ring.push(&chunk);
            filled = 0;
        }
    }
    ring.push(&chunk[..filled]);
}

/// Writes `frames` of stereo silence (what Sunshine does when the callback has no data,
/// so the consumer keeps getting audio at the device's pace).
pub fn push_silence(ring: &Ring, frames: usize) {
    let zeros = [0f32; 512];
    let mut left = frames * 2;
    while left > 0 {
        let n = left.min(zeros.len());
        ring.push(&zeros[..n]);
        left -= n;
    }
}

/// Linear-interpolation resampler for interleaved stereo.
pub struct StereoResampler {
    /// Input frames consumed per output frame.
    step: f64,
    prev: [f32; 2],
    frac: f64,
    primed: bool,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        StereoResampler {
            step: f64::from(in_rate) / f64::from(out_rate),
            prev: [0.0; 2],
            frac: 0.0,
            primed: false,
        }
    }

    /// Resamples interleaved stereo `input`, appending to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        for frame in input.chunks_exact(2) {
            let cur = [frame[0], frame[1]];
            if !self.primed {
                self.prev = cur;
                self.primed = true;
                continue;
            }
            while self.frac < 1.0 {
                let f = self.frac as f32;
                out.push(self.prev[0] * (1.0 - f) + cur[0] * f);
                out.push(self.prev[1] * (1.0 - f) + cur[1] * f);
                self.frac += self.step;
            }
            self.frac -= 1.0;
            self.prev = cur;
        }
    }
}

/// One encoded 10 ms packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub data: Vec<u8>,
    /// Microseconds from the first sample, by sample count (48 kHz).
    pub pts_us: u64,
}

/// Device-rate stereo in, 10 ms Opus packets out.
pub struct OpusStage {
    encoder: opus::Encoder,
    resampler: Option<StereoResampler>,
    resampled: Vec<f32>,
    pending: Vec<f32>,
    frames_emitted: u64,
}

impl OpusStage {
    /// `device_rate` is the sample rate of the stereo data fed to [`OpusStage::feed`].
    pub fn new(device_rate: u32, bitrate: u32) -> Result<Self, OpusError> {
        Ok(OpusStage {
            encoder: opus::Encoder::new(bitrate)?,
            resampler: (device_rate != opus::SAMPLE_RATE)
                .then(|| StereoResampler::new(device_rate, opus::SAMPLE_RATE)),
            resampled: Vec::new(),
            pending: Vec::new(),
            frames_emitted: 0,
        })
    }

    /// Feeds interleaved stereo samples; every full 10 ms frame is encoded and passed to `emit`.
    pub fn feed(&mut self, stereo: &[f32], mut emit: impl FnMut(AudioPacket)) -> Result<(), OpusError> {
        let block: &[f32] = match &mut self.resampler {
            Some(r) => {
                self.resampled.clear();
                r.process(stereo, &mut self.resampled);
                &self.resampled
            }
            None => stereo,
        };
        self.pending.extend_from_slice(block);
        let mut used = 0;
        while self.pending.len() - used >= FRAME_VALUES {
            let data = self.encoder.encode(&self.pending[used..used + FRAME_VALUES])?;
            used += FRAME_VALUES;
            emit(AudioPacket {
                data,
                pts_us: self.frames_emitted * (FRAME_SAMPLES as u64) * 1_000_000
                    / u64::from(opus::SAMPLE_RATE),
            });
            self.frames_emitted += 1;
        }
        self.pending.drain(..used);
        debug_assert_eq!(CHANNELS, 2);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_order_wraps_and_counts_drops() {
        let ring = Ring::new(8);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]), 6);
        let mut out = Vec::new();
        assert_eq!(ring.pop_into(&mut out, 4), 4);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        // wraps around the end of the buffer
        assert_eq!(ring.push(&[7.0, 8.0, 9.0, 10.0, 11.0, 12.0]), 6);
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.push(&[99.0, 98.0]), 0, "full: dropped, not overwritten");
        assert_eq!(ring.dropped(), 2);
        out.clear();
        ring.pop_into(&mut out, 100);
        assert_eq!(out, [5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0]);
        assert!(ring.is_empty());
    }

    #[test]
    fn ring_works_across_threads() {
        let ring = std::sync::Arc::new(Ring::new(1024));
        let producer = {
            let ring = ring.clone();
            std::thread::spawn(move || {
                let mut sent = 0u32;
                while sent < 100_000 {
                    if ring.push(&[sent as f32]) == 1 {
                        sent += 1;
                    } else {
                        std::thread::yield_now();
                    }
                }
            })
        };
        let mut expect = 0u32;
        let mut out = Vec::new();
        while expect < 100_000 {
            out.clear();
            ring.pop_into(&mut out, 256);
            for v in &out {
                assert_eq!(*v, expect as f32);
                expect += 1;
            }
        }
        producer.join().unwrap();
    }

    #[test]
    fn stereo_ring_never_splits_a_frame() {
        let ring = Ring::stereo(6);
        assert_eq!(ring.push(&[1.0, 2.0, 3.0, 4.0]), 4);
        // two free slots left: a 3-sample push takes one whole frame, not 2 + half
        assert_eq!(ring.push(&[5.0, 6.0, 7.0]), 2);
        assert_eq!(ring.dropped(), 1);
        let mut out = Vec::new();
        assert_eq!(ring.pop_into(&mut out, 5), 4, "pops whole frames only");
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn channel_conversion_duplicates_mono_and_truncates_surround() {
        let ring = Ring::stereo(64);
        push_as_stereo(&ring, &[1.0, 2.0], 1);
        push_as_stereo(&ring, &[3.0, 4.0, 5.0, 6.0], 2);
        push_as_stereo(&ring, &[7.0, 8.0, 9.0, 10.0, 11.0, 12.0], 3);
        let mut out = Vec::new();
        ring.pop_into(&mut out, 64);
        assert_eq!(out, [1.0, 1.0, 2.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 10.0, 11.0]);
    }

    #[test]
    fn silence_fills_whole_frames() {
        let ring = Ring::stereo(4096);
        push_silence(&ring, 1000);
        assert_eq!(ring.len(), 2000);
        let mut out = Vec::new();
        ring.pop_into(&mut out, 4096);
        assert!(out.iter().all(|s| *s == 0.0));
    }

    fn sine(rate: u32, secs: f32, hz: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5;
            v.push(s);
            v.push(s);
        }
        v
    }

    fn zero_crossings(v: &[f32]) -> usize {
        v.chunks_exact(2)
            .map(|f| f[0])
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count()
    }

    #[test]
    fn resampler_keeps_length_and_pitch() {
        let input = sine(44_100, 1.0, 440.0);
        let mut r = StereoResampler::new(44_100, 48_000);
        let mut out = Vec::new();
        // feed in odd-sized pieces to exercise the carried state
        for piece in input.chunks(2 * 333) {
            r.process(piece, &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_990..=48_010).contains(&frames), "{frames} frames");
        let hz = zero_crossings(&out) as f32 * 48_000.0 / frames as f32;
        assert!((hz - 440.0).abs() < 2.0, "pitch {hz}");
        let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!((0.45..=0.51).contains(&peak), "peak {peak}");
    }

    #[test]
    fn stage_emits_ten_ms_packets_with_sample_clock_timestamps() {
        let mut stage = OpusStage::new(48_000, opus::DEFAULT_BITRATE).unwrap();
        let input = sine(48_000, 1.0, 440.0);
        let mut packets = Vec::new();
        // uneven feeds: 7 ms worth at a time
        for piece in input.chunks(336 * 2) {
            stage.feed(piece, |p| packets.push(p)).unwrap();
        }
        assert_eq!(packets.len(), 100);
        assert_eq!(packets[0].pts_us, 0);
        assert_eq!(packets[1].pts_us, 10_000);
        assert_eq!(packets[99].pts_us, 990_000);
        assert!(packets.iter().all(|p| !p.data.is_empty()));
    }

    #[test]
    fn stage_resamples_other_device_rates() {
        let mut stage = OpusStage::new(44_100, opus::DEFAULT_BITRATE).unwrap();
        let input = sine(44_100, 1.0, 440.0);
        let mut packets = 0;
        stage.feed(&input, |_| packets += 1).unwrap();
        assert!((98..=100).contains(&packets), "{packets} packets");
    }
}
