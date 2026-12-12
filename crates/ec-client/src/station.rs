//! Station state and switch latency. Presentation acknowledges the current selection.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use ec_clipboard::sync::{ClipboardHub, ShowNotice};

/// Network events (frames, audio, cursor, connection changes) that may wait for a station's
/// UI thread. A bad internet link delivers seconds of frames at once after a stall: a frame
/// dropped here breaks the picture until the next keyframe, so the queue holds such a burst
/// whole (frames are tens of KB; the UI decodes far faster than any link delivers).
pub const EVENT_QUEUE: usize = 2048;

/// The station's clipboard hub on the desktop clipboard, or none when the config turns it off
/// or the desktop has no clipboard to reach. Call inside the station's Tokio runtime. The
/// hub starts on the local desktop; `incoming` is where the connections put received files.
/// Notices go to `show` when set, else to the desktop's notification helper.
pub fn start_clipboard(enabled: bool, incoming: &Path, show: Option<ShowNotice>) -> Option<ClipboardHub<u8>> {
    if !enabled {
        return None;
    }
    if ec_core::transfer::cleanup_clipboard_batches(incoming).is_err() {
        eprintln!("Clipboard: could not remove the batches of an earlier run");
    }
    let hub = ec_clipboard::open().map_err(|e| e.to_string()).and_then(|os| {
        ClipboardHub::start_with_notices(os, None, incoming.to_owned(), show).map_err(|e| e.to_string())
    });
    hub.map_err(|e| eprintln!("Clipboard: {e}; clipboard sync is off")).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Deactivate(u8),
    Activate(u8),
    RequestKeyframe(u8),
    ShowDesktop,
    Disconnect,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SwitchStats {
    pub samples: usize,
    pub median: Duration,
    pub p95: Duration,
    pub max: Duration,
}

pub struct Station {
    /// The slot that shows the local desktop.
    local: u8,
    hosts: BTreeSet<u8>,
    running: bool,
    active: u8,
    pending: Option<Instant>,
    samples: VecDeque<Duration>,
}

impl Station {
    /// A station whose local desktop is slot 1 (the Windows PC).
    pub fn new(hosts: impl IntoIterator<Item = u8>) -> Self {
        Self::with_local(hosts, crate::config::LOCAL)
    }

    /// A station whose local desktop is `local`.
    pub fn with_local(hosts: impl IntoIterator<Item = u8>, local: u8) -> Self {
        Self {
            local,
            hosts: hosts.into_iter().filter(|slot| *slot != local).collect(),
            running: false,
            active: local,
            pending: None,
            samples: VecDeque::new(),
        }
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn audible_host(&self) -> Option<u8> {
        (self.active != self.local).then_some(self.active)
    }

    pub fn start(&mut self) -> bool {
        if self.running {
            return false;
        }
        self.running = true;
        true
    }

    pub fn stop(&mut self) -> Vec<Action> {
        if !self.running {
            return vec![];
        }
        let mut actions = self.switch(self.local, Instant::now());
        self.running = false;
        actions.push(Action::Disconnect);
        actions
    }

    pub fn switch(&mut self, slot: u8, at: Instant) -> Vec<Action> {
        if !self.running || slot == self.active || (slot != self.local && !self.hosts.contains(&slot)) {
            return vec![];
        }
        let mut actions = Vec::new();
        if let Some(old) = self.audible_host() {
            actions.push(Action::Deactivate(old));
        }
        self.active = slot;
        self.pending = (slot != self.local).then_some(at);
        if slot == self.local {
            actions.push(Action::ShowDesktop);
        } else {
            actions.extend([Action::Activate(slot), Action::RequestKeyframe(slot)]);
        }
        actions
    }

    pub fn awaiting_presentation(&self) -> bool {
        self.pending.is_some()
    }

    pub fn presented(&mut self, slot: u8, at: Instant) -> Option<Duration> {
        if self.audible_host() != Some(slot) {
            return None;
        }
        let latency = at.checked_duration_since(self.pending?)?;
        self.pending = None;
        // Keep the most recent 1,024 successful switches for a bounded rolling report.
        if self.samples.len() == 1024 {
            self.samples.pop_front();
        }
        self.samples.push_back(latency);
        Some(latency)
    }

    pub fn stats(&self) -> Option<SwitchStats> {
        let mut sorted: Vec<_> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let n = sorted.len();
        let max = *sorted.last()?;
        Some(SwitchStats {
            samples: n,
            median: sorted[(n - 1) / 2] + (sorted[n / 2] - sorted[(n - 1) / 2]) / 2,
            p95: sorted[(n * 95).div_ceil(100) - 1],
            max,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_activation_and_audio_through_local_desktop() {
        use Action::*;
        let mut station = Station::new([2, 4]);
        let t = Instant::now();
        assert!(station.switch(2, t).is_empty());
        assert!(station.start());
        assert!(!station.start());
        assert_eq!(station.switch(2, t), [Activate(2), RequestKeyframe(2)]);
        assert_eq!(station.audible_host(), Some(2));
        assert!(station.switch(3, t).is_empty());
        assert_eq!(station.switch(4, t), [Deactivate(2), Activate(4), RequestKeyframe(4)]);
        assert_eq!(station.stop(), [Deactivate(4), ShowDesktop, Disconnect]);
        assert_eq!(station.audible_host(), None);
    }

    #[test]
    fn a_laptop_station_shows_its_desktop_on_slot_four_and_hosts_on_one() {
        use Action::*;
        let mut station = Station::with_local([1, 2, 4], 4);
        station.start();
        let t = Instant::now();
        assert_eq!(station.switch(1, t), [Activate(1), RequestKeyframe(1)]);
        assert_eq!(station.switch(4, t), [Deactivate(1), ShowDesktop]);
        assert_eq!(station.audible_host(), None);
        assert_eq!(station.stop(), [Disconnect]);
    }

    #[test]
    fn counts_only_first_presentation_of_the_current_host() {
        let mut station = Station::new([2, 3]);
        station.start();
        let t = Instant::now();
        station.switch(2, t);
        station.switch(3, t);
        assert_eq!(station.presented(2, t), None);
        let latency = Duration::from_millis(50);
        assert_eq!(station.presented(3, t + latency), Some(latency));
        assert_eq!(station.presented(3, t + latency), None);
        station.switch(2, t);
        station.presented(2, t + latency * 2);
        let stats = station.stats().unwrap();
        assert_eq!(stats.samples, 2);
        assert_eq!(stats.median, Duration::from_millis(75));
        assert_eq!(stats.p95, latency * 2);
        assert_eq!(stats.max, latency * 2);
    }
}
