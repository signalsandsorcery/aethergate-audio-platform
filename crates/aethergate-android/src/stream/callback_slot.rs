use std::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU8, Ordering},
};

const BUSY: u8 = 1;
const CLOSED: u8 = 2;
const DRAINED: u8 = 4;

/// One callback may borrow the state at a time. Closing bars all future borrows.
pub(super) struct CallbackSlot<T> {
    gate: AtomicU8,
    state: UnsafeCell<Option<T>>,
}

// SAFETY: the gate grants exactly one mutable access; close drains it before taking state.
unsafe impl<T: Send> Sync for CallbackSlot<T> {}

impl<T> CallbackSlot<T> {
    pub(super) fn new(state: T) -> Self {
        Self {
            gate: AtomicU8::new(0),
            state: UnsafeCell::new(Some(state)),
        }
    }

    pub(super) fn with_state<R>(&self, callback: impl FnOnce(&mut T) -> R) -> Option<R> {
        if self
            .gate
            .compare_exchange(0, BUSY, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        struct Release<'a>(&'a AtomicU8);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.fetch_and(!BUSY, Ordering::Release);
            }
        }
        let _release = Release(&self.gate);
        // SAFETY: BUSY was acquired exclusively and the release guard covers unwinding.
        unsafe { &mut *self.state.get() }.as_mut().map(callback)
    }

    pub(super) fn close(&self) {
        self.gate.fetch_or(CLOSED, Ordering::AcqRel);
    }

    /// Called once by the native handle's serialized control owner, after requesting close.
    pub(super) fn drain(&self) -> Option<T> {
        self.close();
        while self.gate.load(Ordering::Acquire) & BUSY != 0 {
            std::thread::yield_now();
        }
        if self.gate.fetch_or(DRAINED, Ordering::AcqRel) & DRAINED != 0 {
            return None;
        }
        // SAFETY: CLOSED forbids all new borrows, BUSY has drained, and only one drainer wins.
        unsafe { &mut *self.state.get() }.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, atomic::AtomicUsize};

    #[test]
    fn close_excludes_late_wakes_and_releases_after_in_flight() {
        struct Probe(Arc<AtomicUsize>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let drops = Arc::new(AtomicUsize::new(0));
        let slot = CallbackSlot::new(Probe(drops.clone()));
        let started = Barrier::new(2);
        let release = Barrier::new(2);
        std::thread::scope(|scope| {
            let slot = &slot;
            scope.spawn(|| {
                assert_eq!(
                    slot.with_state(|_| {
                        started.wait();
                        release.wait();
                        17
                    }),
                    Some(17)
                );
            });
            started.wait();
            assert_eq!(slot.with_state(|_| 0), None);
            slot.close();
            assert_eq!(slot.with_state(|_| 0), None);
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            release.wait();
        });
        assert_eq!(slot.with_state(|_| 0), None);
        drop(slot.drain());
        assert_eq!(slot.with_state(|_| 0), None);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let fresh = CallbackSlot::new(());
        assert_eq!(fresh.with_state(|_| 19), Some(19));
    }
}
