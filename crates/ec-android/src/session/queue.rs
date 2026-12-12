//! A bounded queue that threads drain with blocking-with-timeout calls and that can be
//! stopped, which wakes every waiter.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub struct Queue<T, S = ()> {
    state: Mutex<State<T, S>>,
    wake: Condvar,
    capacity: usize,
}

struct State<T, S> {
    items: VecDeque<T>,
    extra: S,
    stopped: bool,
}

/// Outcome of [`Queue::pop`].
pub enum Popped<T> {
    Item(T),
    Timeout,
    Stopped,
    /// The caller's check refused the front item; it stays queued.
    Rejected(usize),
}

impl<T> Queue<T> {
    pub fn new(capacity: usize) -> Self {
        Self::with_state(capacity, ())
    }

    /// Push; when full the oldest item is dropped.
    pub fn push_drop_oldest(&self, item: T) {
        self.update(|items, _| {
            if items.len() >= self.capacity {
                items.pop_front();
            }
            items.push_back(item);
        });
    }

    pub fn pop(&self, timeout: Duration, accept: impl FnOnce(&T) -> Result<(), usize>) -> Popped<T> {
        self.pop_waiting(timeout, accept, |_| Duration::MAX)
    }
}

impl<T, S> Queue<T, S> {
    pub fn with_state(capacity: usize, extra: S) -> Self {
        Self {
            state: Mutex::new(State { items: VecDeque::with_capacity(capacity), extra, stopped: false }),
            wake: Condvar::new(),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<T, S>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the queue and its recovery state together, then wake a reader.
    pub fn update<R>(&self, change: impl FnOnce(&mut VecDeque<T>, &mut S) -> R) -> R {
        let mut state = self.lock();
        let State { items, extra, .. } = &mut *state;
        let result = change(items, extra);
        debug_assert!(items.len() <= self.capacity);
        drop(state);
        self.wake.notify_one();
        result
    }

    /// Wake every waiter; from now on `pop` returns `Stopped`.
    pub fn stop(&self) {
        self.lock().stopped = true;
        self.wake.notify_all();
    }

    /// Wait up to `timeout` for an item. `accept` sees the front item first and may refuse
    /// it by returning `Err(size)`; the item then stays queued. While empty, `waiting`
    /// may initiate a non-blocking repair and set the delay before the next retry.
    pub fn pop_waiting(
        &self,
        timeout: Duration,
        accept: impl FnOnce(&T) -> Result<(), usize>,
        mut waiting: impl FnMut(&mut S) -> Duration,
    ) -> Popped<T> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.stopped {
                return Popped::Stopped;
            }
            if let Some(front) = state.items.front() {
                return match accept(front) {
                    Ok(()) => Popped::Item(state.items.pop_front().expect("front exists")),
                    Err(size) => Popped::Rejected(size),
                };
            }
            let retry = waiting(&mut state.extra);
            let left = deadline.saturating_duration_since(Instant::now()).min(retry);
            if left.is_zero() {
                return Popped::Timeout;
            }
            state = self.wake.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn drop_oldest_keeps_the_newest_items() {
        let q = Queue::new(2);
        for i in 0..5 {
            q.push_drop_oldest(i);
        }
        let take = || match q.pop(Duration::ZERO, |_| Ok(())) {
            Popped::Item(i) => Some(i),
            _ => None,
        };
        assert_eq!((take(), take(), take()), (Some(3), Some(4), None));
    }

    #[test]
    fn rejected_items_stay() {
        let q = Queue::new(1);
        q.push_drop_oldest(7);
        assert!(matches!(q.pop(Duration::ZERO, |_| Err(99)), Popped::Rejected(99)));
        assert!(matches!(q.pop(Duration::ZERO, |_| Ok(())), Popped::Item(7)));
    }

    #[test]
    fn stop_wakes_a_blocked_waiter() {
        let q = Arc::new(Queue::<u8>::new(1));
        let waiter = {
            let q = q.clone();
            std::thread::spawn(move || matches!(q.pop(Duration::from_secs(30), |_| Ok(())), Popped::Stopped))
        };
        std::thread::sleep(Duration::from_millis(50));
        q.stop();
        assert!(waiter.join().unwrap());
    }
}
