//! Adaptive jitter buffer for the host's audio.
//!
//! Opus packets (10 ms each) arrive from the network with uneven spacing, out of order, or
//! not at all; the audio output asks for one packet every 10 ms. The buffer sits between
//! the two: it holds back `target` of audio so an arrival gap shorter than that does not
//! reach the speaker, grows the target when the network is rough, and drains back to it
//! after a burst so the delay does not stay.
//!
//! Pure logic: the caller passes the time (microseconds, any origin) to every call, and
//! packets are decoded in index order at playout, which keeps the codec's loss
//! concealment state right.

use std::collections::{BTreeMap, VecDeque};

use bytes::Bytes;

use super::audio::{Decode, PACKET_SAMPLES};

pub const PACKET_US: i64 = 10_000;
const START_TARGET_US: i64 = 60_000;
const MIN_TARGET_US: i64 = 40_000;
const MAX_TARGET_US: i64 = 200_000;
const TARGET_MARGIN_US: i64 = 20_000;
const TARGET_EVERY_US: i64 = 1_000_000;
/// Fewer recent packets than this say nothing about the network.
const MIN_SAMPLES: usize = 20;
const JITTER_WINDOW_US: i64 = 3_000_000;
/// Buffered audio above `target + DRAIN_SLACK` for `DRAIN_AFTER` starts dropping packets.
const DRAIN_SLACK_US: i64 = 30_000;
const DRAIN_AFTER_US: i64 = 500_000;
const DRAIN_EVERY_US: i64 = 50_000;
/// Lost packets concealed in a row; the rest of a longer gap is silence.
const MAX_CONCEAL: u32 = 3;
const MAX_PACKETS: usize = 100;
/// An index this far from the expected one means the stream restarted.
const RESTART_DISTANCE: i64 = 500;

/// What `pull` produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A real packet.
    Played,
    /// Opus loss concealment in place of a missing packet.
    Concealed,
    /// Nothing to play (prebuffering, or a long gap).
    Silence,
}

/// Counters since the last `take_stats`, plus the current state.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioStats {
    pub packets: u32,
    pub late: u32,
    pub lost: u32,
    pub concealed: u32,
    pub underruns: u32,
    pub drops: u32,
    pub target_ms: f64,
    pub buffered_ms: f64,
    pub jitter_p95_ms: f64,
}

pub struct Jitter<D: Decode> {
    decoder: D,
    /// Encoded packets by unwrapped index.
    packets: BTreeMap<i64, Bytes>,
    newest: Option<i64>,
    /// Next index to play.
    next: i64,
    playing: bool,
    started: bool,
    conceal_run: u32,
    /// Arrival minus the 10 ms grid, per recent packet: (arrival, deviation).
    samples: VecDeque<(i64, i64)>,
    anchor: Option<(i64, i64)>,
    target: i64,
    jitter_p95: i64,
    last_target_update: Option<i64>,
    over_since: Option<i64>,
    last_drop: i64,
    stats: AudioStats,
}

impl<D: Decode> Jitter<D> {
    pub fn new(decoder: D) -> Self {
        Self {
            decoder,
            packets: BTreeMap::new(),
            newest: None,
            next: 0,
            playing: false,
            started: false,
            conceal_run: 0,
            samples: VecDeque::new(),
            anchor: None,
            target: START_TARGET_US,
            jitter_p95: 0,
            last_target_update: None,
            over_since: None,
            last_drop: 0,
            stats: AudioStats::default(),
        }
    }

    /// Forget the stream (a new connection numbers packets afresh). The target stays.
    pub fn reset(&mut self) {
        self.packets.clear();
        self.newest = None;
        self.playing = false;
        self.started = false;
        self.conceal_run = 0;
        self.samples.clear();
        self.anchor = None;
        self.last_target_update = None;
        self.over_since = None;
    }

    /// A packet arrived at `now`.
    #[cfg(test)]
    pub fn push(&mut self, index: u32, data: &[u8], now: i64) {
        self.push_bytes(index, Bytes::copy_from_slice(data), now);
    }

    /// Zero-copy push for an incoming `Bytes` audio packet.
    pub fn push_bytes(&mut self, index: u32, data: Bytes, now: i64) {
        let idx = match self.newest {
            None => i64::from(index),
            Some(newest) => {
                let diff = i64::from(index.wrapping_sub(newest as u32) as i32);
                if diff.abs() > RESTART_DISTANCE {
                    self.reset();
                    i64::from(index)
                } else {
                    newest + diff
                }
            }
        };
        if self.newest.is_none() {
            self.next = idx;
        }
        self.newest = Some(self.newest.map_or(idx, |n| n.max(idx)));
        self.stats.packets += 1;
        if self.packets.contains_key(&idx) {
            return;
        }
        // A late packet still says how late the network delivers: it counts for the jitter.
        let (anchor_idx, anchor_at) = *self.anchor.get_or_insert((idx, now));
        self.samples.push_back((now, (now - anchor_at) - (idx - anchor_idx) * PACKET_US));
        if idx < self.next {
            if self.started {
                self.stats.late += 1;
                self.update_target(now);
                return;
            }
            self.next = idx;
        }
        self.packets.insert(idx, data);
        while self.packets.len() > MAX_PACKETS {
            self.packets.pop_first();
            self.stats.drops += 1;
            if let Some((&first, _)) = self.packets.first_key_value() {
                self.next = self.next.max(first);
            }
        }
        self.update_target(now);
    }

    /// The output wants the next 10 ms packet, decoded straight into `out` without allocating.
    pub fn pull_into(&mut self, now: i64, out: &mut [i16]) -> (Kind, usize) {
        let n = PACKET_SAMPLES.min(out.len());
        let dst = &mut out[..n];
        self.update_target(now);
        if !self.playing {
            // Packets older than the target window are stale (a stall or a gap before them):
            // starting at them would step through silence to reach the live audio. The window
            // keeps the drain's slack above the target, so the start check (span >= target)
            // has a band to land in even when packets are missing.
            let window = ((self.target + DRAIN_SLACK_US) / PACKET_US).max(1);
            while let (Some((&first, _)), Some((&last, _))) =
                (self.packets.first_key_value(), self.packets.last_key_value())
            {
                if last - first < window {
                    break;
                }
                self.packets.pop_first();
                self.stats.drops += 1;
            }
            let Some(&first) = self.packets.keys().next() else { return Self::fill_silence(dst) };
            let span = self.packets.keys().next_back().map_or(0, |last| (last - first + 1) * PACKET_US);
            if span < self.target {
                return Self::fill_silence(dst);
            }
            self.playing = true;
            self.started = true;
            self.next = first;
            self.over_since = None;
        }
        self.drain(now);
        if let Some(data) = self.packets.remove(&self.next) {
            self.next += 1;
            self.conceal_run = 0;
            return if self.decoder.decode_into(Some(&data), dst) {
                (Kind::Played, n)
            } else {
                Self::fill_silence(dst)
            };
        }
        if self.packets.is_empty() {
            // Nothing left to play: fade out and wait for the buffer to fill again.
            self.stats.underruns += 1;
            self.playing = false;
            self.conceal_run = 0;
            return self.conceal_into(dst);
        }
        // The packet for this slot never came but later ones did.
        self.next += 1;
        self.stats.lost += 1;
        if self.conceal_run < MAX_CONCEAL {
            self.conceal_run += 1;
            self.conceal_into(dst)
        } else {
            Self::fill_silence(dst)
        }
    }

    /// The output wants the next 10 ms packet.
    #[cfg(test)]
    pub fn pull(&mut self, now: i64) -> (Kind, Vec<i16>) {
        let mut pcm = vec![0; PACKET_SAMPLES];
        let (kind, _) = self.pull_into(now, &mut pcm);
        (kind, pcm)
    }

    fn conceal_into(&mut self, dst: &mut [i16]) -> (Kind, usize) {
        if self.decoder.decode_into(None, dst) {
            self.stats.concealed += 1;
            (Kind::Concealed, dst.len())
        } else {
            Self::fill_silence(dst)
        }
    }

    fn fill_silence(dst: &mut [i16]) -> (Kind, usize) {
        dst.fill(0);
        (Kind::Silence, dst.len())
    }

    /// Audio waiting to be played, in microseconds.
    pub fn buffered_us(&self) -> i64 {
        let first = if self.playing { Some(self.next) } else { self.packets.keys().next().copied() };
        match (first, self.packets.keys().next_back()) {
            (Some(first), Some(&last)) if last >= first => (last - first + 1) * PACKET_US,
            _ => 0,
        }
    }

    #[cfg(test)]
    pub fn target_us(&self) -> i64 {
        self.target
    }

    /// Drop one packet now and then while the buffer stays well above the target.
    fn drain(&mut self, now: i64) {
        if self.buffered_us() <= self.target + DRAIN_SLACK_US {
            self.over_since = None;
            return;
        }
        let since = *self.over_since.get_or_insert(now);
        if now - since < DRAIN_AFTER_US || now - self.last_drop < DRAIN_EVERY_US {
            return;
        }
        self.last_drop = now;
        // Decode the dropped packet and throw it away so the codec state stays in step.
        match self.packets.remove(&self.next) {
            Some(data) => {
                let _ = self.decoder.decode(Some(&data));
                self.stats.drops += 1;
            }
            // The slot was already empty: a loss, not a drop. Conceal to keep the codec in step.
            None => {
                let _ = self.decoder.decode(None);
                self.stats.lost += 1;
            }
        }
        self.next += 1;
    }

    fn update_target(&mut self, now: i64) {
        let last = *self.last_target_update.get_or_insert(now);
        if now - last < TARGET_EVERY_US || self.samples.len() < MIN_SAMPLES {
            return;
        }
        self.last_target_update = Some(now);
        while self.samples.front().is_some_and(|&(at, _)| now - at > JITTER_WINDOW_US) {
            self.samples.pop_front();
        }
        if self.samples.len() < MIN_SAMPLES {
            return;
        }
        let Some(min) = self.samples.iter().map(|&(_, dev)| dev).min() else { return };
        let mut jitter: Vec<i64> = self.samples.iter().map(|&(_, dev)| dev - min).collect();
        jitter.sort_unstable();
        let p95 = jitter[(jitter.len() * 95).div_ceil(100) - 1];
        self.jitter_p95 = p95;
        let wanted = (p95 + TARGET_MARGIN_US).clamp(MIN_TARGET_US, MAX_TARGET_US);
        self.target = (wanted + PACKET_US - 1) / PACKET_US * PACKET_US;
    }

    /// Counters since the last call, with the current target, level and jitter.
    pub fn take_stats(&mut self) -> AudioStats {
        let stats = AudioStats {
            target_ms: self.target as f64 / 1000.0,
            buffered_ms: self.buffered_us() as f64 / 1000.0,
            jitter_p95_ms: self.jitter_p95 as f64 / 1000.0,
            ..self.stats
        };
        self.stats = AudioStats::default();
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::audio::AudioDecoder;
    use ec_platform::opus::{DEFAULT_BITRATE, Encoder, FRAME_VALUES};

    fn packet() -> Vec<u8> {
        let pcm: Vec<f32> = (0..FRAME_VALUES).map(|i| ((i / 2) as f32 * 0.05).sin() * 0.5).collect();
        Encoder::new(DEFAULT_BITRATE).unwrap().encode(&pcm).unwrap()
    }

    fn buffer() -> Jitter<AudioDecoder> {
        Jitter::new(AudioDecoder::new().unwrap())
    }

    /// Runs a fake clock in milliseconds. `arrivals` is (arrival_ms, index); the output
    /// pulls every 10 ms from `pull_from_ms`. Returns what each pull produced and the
    /// buffered level (ms) after it.
    struct Run {
        kinds: Vec<(i64, Kind)>,
        levels: Vec<(i64, i64)>,
        targets: Vec<(i64, i64)>,
    }

    fn simulate(
        jitter: &mut Jitter<AudioDecoder>,
        mut arrivals: Vec<(i64, u32)>,
        pull_from_ms: i64,
        until_ms: i64,
    ) -> Run {
        arrivals.sort();
        let data = packet();
        let mut next = 0;
        let mut run = Run { kinds: Vec::new(), levels: Vec::new(), targets: Vec::new() };
        for ms in 0..until_ms {
            while next < arrivals.len() && arrivals[next].0 <= ms {
                jitter.push(arrivals[next].1, &data, ms * 1000);
                next += 1;
            }
            if ms >= pull_from_ms && (ms - pull_from_ms) % 10 == 0 {
                let (kind, pcm) = jitter.pull(ms * 1000);
                assert_eq!(pcm.len(), PACKET_SAMPLES);
                run.kinds.push((ms, kind));
                run.levels.push((ms, jitter.buffered_us() / 1000));
                run.targets.push((ms, jitter.target_us() / 1000));
            }
        }
        run
    }

    fn count(run: &Run, kind: Kind, from_ms: i64) -> usize {
        run.kinds.iter().filter(|&&(ms, k)| ms >= from_ms && k == kind).count()
    }

    #[test]
    fn steady_arrivals_play_steadily_and_the_target_settles_at_the_floor() {
        let mut jitter = buffer();
        let arrivals = (0..600).map(|n| (n * 10, n as u32)).collect();
        let run = simulate(&mut jitter, arrivals, 0, 6_000);
        // After the first prebuffer every packet plays.
        let first_played = run.kinds.iter().find(|k| k.1 == Kind::Played).unwrap().0;
        assert!(first_played <= 100, "playback starts after about the start target: {first_played}");
        assert_eq!(count(&run, Kind::Concealed, 0), 0);
        assert_eq!(count(&run, Kind::Silence, first_played), 0);
        let stats = jitter.take_stats();
        assert_eq!((stats.underruns, stats.drops, stats.late, stats.lost), (0, 0, 0, 0));
        assert_eq!(stats.target_ms, 40.0);
    }

    #[test]
    fn a_grown_target_rides_out_a_stall_and_a_big_stall_drains_back() {
        let mut jitter = buffer();
        // Two seconds steady, then until 8 s a stall of 100 ms every 500 ms with its burst.
        let rough = |n: i64| {
            let at = n * 10;
            let phase = at % 500;
            if at >= 2_000 && phase < 100 { at - phase + 100 } else { at }
        };
        let mut arrivals: Vec<(i64, u32)> = (0..800).map(|n| (rough(n), n as u32)).collect();
        // Then a 60 ms stall at 8.5 s, one 150 ms stall at 9 s (packets 900..915 arrive
        // together at 9.15 s) and steady arrivals afterwards.
        arrivals.extend((800..1500).map(|n| {
            (
                match n {
                    900..915 => 9_150,
                    850..856 => 8_560,
                    _ => n * 10,
                },
                n as u32,
            )
        }));
        let run = simulate(&mut jitter, arrivals, 0, 15_000);
        let grown = run
            .targets
            .iter()
            .filter(|&&(ms, _)| (3_000..8_000).contains(&ms))
            .map(|&(_, t)| t)
            .max()
            .unwrap();
        assert!(grown >= 100, "the target grew from 60 to {grown} ms");
        // A 60 ms stall at 8.5 s is covered by the grown target: nothing is heard.
        let later_gaps =
            run.kinds.iter().filter(|&&(ms, k)| (8_300..8_900).contains(&ms) && k == Kind::Concealed).count();
        assert_eq!(later_gaps, 0, "a stall shorter than the target is not heard");
        // The 150 ms stall may underrun, but the delay drains back to the target within about
        // 3 s (the refill may start up to DRAIN_SLACK above the target, then drains).
        let target_ms = jitter.target_us() / 1000;
        let after =
            run.levels.iter().filter(|&&(ms, _)| ms >= 12_000).map(|&(_, level)| level).max().unwrap();
        assert!(after <= target_ms + 40, "buffered {after} ms against target {target_ms} ms");
    }

    #[test]
    fn a_burst_after_an_underrun_does_not_keep_its_delay() {
        let mut jitter = buffer();
        // Steady, then a 400 ms stall, then the burst of everything held back.
        let arrivals =
            (0..1000).map(|n| (if (200..240).contains(&n) { 2_400 } else { n * 10 }, n as u32)).collect();
        let run = simulate(&mut jitter, arrivals, 0, 10_000);
        let stats = jitter.take_stats();
        assert!(stats.underruns >= 1);
        let late_level = run.levels.iter().filter(|&&(ms, _)| ms >= 8_000).map(|&(_, l)| l).max().unwrap();
        let target_ms = run.targets.last().unwrap().1;
        assert!(late_level <= target_ms + 40, "{late_level} ms buffered against a {target_ms} ms target");
    }

    /// Packets are one byte, their index; output is tagged with it (-1 for concealment).
    struct Tagged;

    impl Decode for Tagged {
        fn decode(&mut self, packet: Option<&[u8]>) -> Option<Vec<i16>> {
            Some(vec![packet.map_or(-1, |p| i16::from(p[0])); PACKET_SAMPLES])
        }
    }

    #[test]
    fn reordered_packets_play_in_order_and_a_late_one_is_dropped() {
        let mut jitter = Jitter::new(Tagged);
        // 3 and 4 swap places; packet 10 arrives after its slot was played.
        let mut arrivals: Vec<(i64, u32)> = (0..40).map(|n| (n * 10, n as u32)).collect();
        arrivals[3].0 = 41;
        arrivals[4].0 = 30;
        arrivals.retain(|&(_, i)| i != 10);
        arrivals.push((400, 10));
        arrivals.sort();
        let mut next = 0;
        let mut out = Vec::new();
        for ms in 0..440 {
            while next < arrivals.len() && arrivals[next].0 <= ms {
                jitter.push(arrivals[next].1, &[arrivals[next].1 as u8], ms * 1000);
                next += 1;
            }
            if ms % 10 == 0 {
                let (kind, pcm) = jitter.pull(ms * 1000);
                if kind != Kind::Silence {
                    out.push(pcm[0]);
                }
            }
        }
        let want: Vec<i16> = (0..40).map(|n| if n == 10 { -1 } else { n }).collect();
        assert!(out.len() >= 38, "{out:?}");
        assert_eq!(out[..], want[..out.len()], "in order, with the missing slot concealed");
        let stats = jitter.take_stats();
        assert_eq!((stats.late, stats.lost), (1, 1), "{stats:?}");
    }

    #[test]
    fn late_packets_still_raise_the_target() {
        let mut jitter = buffer();
        let data = packet();
        // One second of steady audio, already playing.
        for n in 0..100u32 {
            let now = i64::from(n) * 10_000;
            jitter.push(n, &data, now);
            jitter.pull(now);
        }
        // Then ten packets whose slots are long gone arrive: all late, all very late.
        for n in 0..10u32 {
            jitter.push(n, &data, 990_000);
        }
        jitter.pull(1_000_000);
        let stats = jitter.take_stats();
        assert_eq!(stats.late, 10, "{stats:?}");
        assert_eq!(jitter.target_us(), 200_000, "{stats:?}");
    }

    #[test]
    fn stale_packets_before_a_long_gap_are_not_played() {
        let mut jitter = buffer();
        let data = packet();
        for n in 0..3u32 {
            jitter.push(n, &data, i64::from(n) * 10_000);
        }
        // Two seconds of nothing, then the live stream (packet 203 on).
        let mut kinds = Vec::new();
        for n in 203..230u32 {
            let now = 2_000_000 + i64::from(n - 203) * 10_000;
            jitter.push(n, &data, now);
            kinds.push(jitter.pull(now).0);
        }
        let first_played = kinds.iter().position(|&k| k == Kind::Played).unwrap();
        assert!(!kinds[first_played..].contains(&Kind::Concealed), "{kinds:?}");
        assert_eq!(jitter.take_stats().lost, 0);
    }

    #[test]
    fn prebuffering_starts_even_when_every_other_packet_is_lost() {
        let mut jitter = buffer();
        let data = packet();
        let mut played = false;
        for n in (0..60u32).step_by(2) {
            let now = i64::from(n) * 10_000;
            jitter.push(n, &data, now);
            played |= jitter.pull(now).0 == Kind::Played;
        }
        assert!(played, "playback never started with alternate packets lost");
    }

    #[test]
    fn one_packet_after_a_reconnect_does_not_collapse_the_target() {
        let mut jitter = buffer();
        let data = packet();
        for n in 0..300u32 {
            jitter.push(n, &data, i64::from(n) * 10_000 + if n % 3 == 0 { 90_000 } else { 0 });
        }
        jitter.pull(3_000_000);
        let before = jitter.target_us();
        assert!(before > 40_000);
        jitter.reset();
        jitter.push(0, &data, 10_000_000);
        jitter.pull(11_500_000);
        assert_eq!(jitter.target_us(), before);
    }

    #[test]
    fn short_losses_are_concealed_and_long_ones_end_in_silence() {
        let mut jitter = buffer();
        // Packets 30..33 (3) and 60..65 (5) are lost.
        let arrivals = (0..120)
            .filter(|n| !(30..33).contains(n) && !(60..65).contains(n))
            .map(|n| (n * 10, n as u32))
            .collect();
        let run = simulate(&mut jitter, arrivals, 0, 1_200);
        let stats = jitter.take_stats();
        assert_eq!(stats.lost, 8);
        assert_eq!(stats.concealed, 6, "3 + 3");
        assert_eq!(stats.underruns, 0);
        let silent_in_gap = run.kinds.iter().filter(|&&(ms, k)| ms >= 600 && k == Kind::Silence).count();
        assert_eq!(silent_in_gap, 2, "the last two of the five-packet gap");
    }

    #[test]
    fn a_sender_half_a_percent_fast_keeps_the_buffer_bounded() {
        let mut jitter = buffer();
        // Arrivals every 9.95 ms against a reader that pulls every 10 ms, for a minute.
        let count_sent = 6_030u32;
        let arrivals: Vec<(i64, u32)> = (0..count_sent).map(|n| ((i64::from(n) * 9_950) / 1000, n)).collect();
        let run = simulate(&mut jitter, arrivals, 0, 60_000);
        let stats = jitter.take_stats();
        let worst = run.levels.iter().map(|&(_, l)| l).max().unwrap();
        assert!(worst <= 120, "buffered up to {worst} ms");
        assert!(stats.drops >= 1, "the extra packets are dropped: {stats:?}");
        assert_eq!(stats.underruns, 0);
    }

    #[test]
    fn a_restarted_stream_is_taken_as_new() {
        let mut jitter = buffer();
        let data = packet();
        for n in 0..10u32 {
            jitter.push(40_000 + n, &data, i64::from(n) * 10_000);
        }
        // The host numbers packets from zero again.
        for n in 0..10u32 {
            jitter.push(n, &data, 100_000 + i64::from(n) * 10_000);
        }
        assert_eq!(jitter.buffered_us(), 100_000);
    }
}
