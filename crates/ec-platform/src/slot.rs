//! A one-item "latest wins" hand-off between a capture callback and the encode loop.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/sc_capture.mm (`storeSampleBuffer`, `copyLatestSampleBuffer`),
//!          src/platform/macos/sc_capture_loop.cpp (`run_capture_loop`: wait for a frame
//!          with a timeout, treat a timeout as "no new frame")
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Putting a new item replaces an unread one (the older frame is dropped and handed
//! back, so the caller can release it), and the consumer waits with a timeout.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub struct LatestSlot<T> {
    inner: Mutex<State<T>>,
    ready: Condvar,
}

struct State<T> {
    item: Option<T>,
    closed: bool,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        LatestSlot { inner: Mutex::new(State { item: None, closed: false }), ready: Condvar::new() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stores `item`, returning the unread item it replaced. After [`close`](Self::close)
    /// the item is handed straight back.
    pub fn put(&self, item: T) -> Option<T> {
        let mut s = self.lock();
        if s.closed {
            return Some(item);
        }
        let old = s.item.replace(item);
        self.ready.notify_one();
        old
    }

    /// Takes the latest item without waiting.
    pub fn try_take(&self) -> Option<T> {
        self.lock().item.take()
    }

    /// Waits up to `timeout` for an item. `None` on timeout or when closed with nothing left.
    pub fn take_timeout(&self, timeout: Duration) -> Option<T> {
        let s = self.lock();
        let (mut s, _) = self
            .ready
            .wait_timeout_while(s, timeout, |s| s.item.is_none() && !s.closed)
            .unwrap_or_else(|e| e.into_inner());
        s.item.take()
    }

    /// Wakes waiters and refuses further items (stream stopped).
    pub fn close(&self) -> Option<T> {
        let mut s = self.lock();
        s.closed = true;
        self.ready.notify_all();
        s.item.take()
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn newest_item_wins_and_the_old_one_comes_back() {
        let slot = LatestSlot::new();
        assert_eq!(slot.put(1), None);
        assert_eq!(slot.put(2), Some(1));
        assert_eq!(slot.try_take(), Some(2));
        assert_eq!(slot.try_take(), None);
    }

    #[test]
    fn timeout_means_no_new_frame() {
        let slot: LatestSlot<u32> = LatestSlot::new();
        let t = Instant::now();
        assert_eq!(slot.take_timeout(Duration::from_millis(30)), None);
        assert!(t.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn waiter_wakes_when_an_item_arrives() {
        let slot = Arc::new(LatestSlot::new());
        let producer = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                slot.put(7);
            })
        };
        assert_eq!(slot.take_timeout(Duration::from_secs(2)), Some(7));
        producer.join().unwrap();
    }

    #[test]
    fn close_wakes_waiters_and_refuses_items() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let waiter = {
            let slot = slot.clone();
            std::thread::spawn(move || slot.take_timeout(Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(slot.close(), None);
        assert_eq!(waiter.join().unwrap(), None);
        assert_eq!(slot.put(3), Some(3));
        assert!(slot.is_closed());
    }
}
