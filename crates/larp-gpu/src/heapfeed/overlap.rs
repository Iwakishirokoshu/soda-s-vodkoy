//! LARP_HEAP_DIRECT_OVERLAP=1. One whole, large direct write may keep
//! exclusive ownership of its stripes while releasing FEED. Only a small,
//! independent direct write can pass it. The caller still copies synchronously.
use super::{Event, Owed, direct};
use std::ops::Range;
use std::sync::{Mutex, MutexGuard, TryLockError};

const MIN_LARGE: usize = 8 << 20;
const MAX_SMALL: usize = 64 << 10;

// Lock order FEED -> COPY. Once FEED has been released, the copier only
// touches its reserved bytes and releases COPY. No reacquisition of FEED,
// including when a submitter is already holding FEED and waiting for COPY.
static COPY: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub large: u64,
    pub passed: u64,
    pub blocked: u64,
    pub barriers: u64,
}

pub(super) struct Slot {
    pub enabled: bool,
    pending: Option<Range<usize>>,
    pub counts: Counts,
    #[cfg(test)]
    joining: Option<std::sync::mpsc::Sender<()>>,
}

impl Slot {
    pub const fn new() -> Self {
        Self {
            enabled: false,
            pending: None,
            counts: Counts { large: 0, passed: 0, blocked: 0, barriers: 0 },
            #[cfg(test)]
            joining: None,
        }
    }

    // Only the holder of FEED can set or retire pending. A successful
    // acquisition also imports the completed CPU stores before the next cut.
    #[inline]
    fn busy(&mut self) -> bool {
        if self.pending.is_none() {
            return false;
        }
        if matches!(COPY.try_lock(), Err(TryLockError::WouldBlock)) {
            return true;
        }
        self.pending = None;
        false
    }

    #[inline]
    pub fn barrier(&mut self) {
        if self.busy() {
            self.counts.barriers += 1;
            self.join();
        }
    }

    #[cold]
    fn join(&mut self) {
        #[cfg(test)]
        if let Some(tx) = self.joining.take() {
            tx.send(()).unwrap();
        }
        drop(COPY.lock().unwrap_or_else(|e| e.into_inner()));
        self.pending = None;
    }

    // Called with FEED held, after the usual eligibility and ownership checks.
    // The span is heap-relative. A cut cannot advance under our feet.
    #[inline]
    pub fn enter(&mut self, span: Range<usize>, independent: bool) -> Option<Permit> {
        if self.busy() {
            if independent && span.len() <= MAX_SMALL
                && direct::separate_stripes(self.pending.as_ref().unwrap(), &span)
            {
                self.counts.passed += 1;
                return None;
            }
            self.counts.blocked += 1;
            self.join();
            return None;
        }
        if self.enabled && independent && span.len() >= MIN_LARGE {
            let guard = COPY.lock().unwrap_or_else(|e| e.into_inner());
            self.pending = Some(span);
            self.counts.large += 1;
            return Some(Permit(guard));
        }
        None
    }

    #[inline]
    pub fn consider(&self, len: usize) -> bool {
        self.pending.is_some() || (self.enabled && len >= MIN_LARGE)
    }
}

#[inline]
pub(super) fn allowed(event: Event, whole: bool, direct: bool, drained: bool, started: u64, cut: u64) -> bool {
    event == Event::WriteBack && whole && direct && !drained && started == cut
}

// The heap and its mapping are installed once and held by FED for the run.
// Keep the permit and the one destination together across the FEED unlock.
#[must_use]
pub(super) struct Permit(MutexGuard<'static, ()>);

#[must_use]
pub(super) struct CopyOut {
    pub permit: Permit,
    pub bytes: Owed,
}

impl CopyOut {
    pub fn finish(self) {
        self.bytes.take();
        // Same store barrier as an ordinary mapped write, before unlocking.
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        drop(self.permit.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn only_whole_direct_writebacks_between_submissions() {
        let w = Event::WriteBack;
        assert!(allowed(w, true, true, false, 17, 17));
        assert!(!allowed(w, false, true, false, 17, 17));
        assert!(!allowed(w, true, false, false, 17, 17));
        assert!(!allowed(w, true, true, true, 17, 17));
        assert!(!allowed(w, true, true, false, 18, 17));
        assert!(!allowed(Event::InstanceLists, true, true, false, 17, 17));
        assert!(!allowed(Event::Layer, true, true, false, 17, 17));
    }

    #[test]
    fn adjacent_bytes_are_independent_only_at_a_stripe_boundary() {
        let base = 2 * MAX_SMALL;
        let a = base..base + MIN_LARGE;
        for (b, separate) in [
            (base - MAX_SMALL..base, true),
            (base - 1..base + 1, false),
            (a.end..a.end + MAX_SMALL, true),
            (a.end - 1..a.end, false),
            (0..a.end + 1, false),
            (base..base, false),
        ] {
            assert_eq!(direct::separate_stripes(&a, &b), separate);
            assert_eq!(direct::separate_stripes(&b, &a), separate);
        }
        let odd = base + 1..a.end + 1;
        assert!(!direct::separate_stripes(&odd, &(base..base + 1)));
        assert!(!direct::separate_stripes(&odd, &(odd.end..odd.end + 1)));
    }

    #[test]
    fn copy_does_not_need_feed_to_finish_and_conflicts_serialize() {
        let src = vec![0x67u8; MIN_LARGE];
        let mut dst = vec![0u8; MIN_LARGE];
        let mut slot = Slot::new();
        let span = 1..MIN_LARGE + 1; // both end stripes are only partially written
        assert!(!slot.consider(MIN_LARGE));
        assert!(slot.enter(span.clone(), true).is_none());
        slot.enabled = true;
        assert!(slot.enter(0..MIN_LARGE - 1, true).is_none());
        assert!(slot.enter(span.clone(), false).is_none());
        let next = MIN_LARGE + MAX_SMALL;
        // The second thread owns the whole slot (as a writer or a submitter
        // would under FEED) while the first one finishes without borrowing it.
        for (range, eligible) in [
            (Some(0..1), true),                         // same stripe
            (Some(next..next + MAX_SMALL + 1), true),  // too large to pass
            (Some(next..next + MIN_LARGE), true),      // second large request
            (Some(next..next + 1), false),             // staging or protected
            (None, false),                             // cut, drain or ownership
        ] {
            dst.fill(0);
            let permit = slot.enter(span.clone(), true).unwrap();
            let bytes = Owed { src: src.as_ptr() as usize, dst: dst.as_mut_ptr(), len: dst.len() };
            let copy = CopyOut { permit, bytes };
            let (tx, rx) = channel();
            slot.joining = Some(tx.clone());
            std::thread::scope(|scope| {
                let slot = &mut slot;
                let worker = scope.spawn(move || {
                    assert!(slot.enter(next..next + MAX_SMALL, true).is_none());
                    assert!(slot.busy());
                    if let Some(span) = range {
                        assert!(slot.enter(span, eligible).is_none());
                    } else {
                        slot.barrier();
                    }
                    assert!(slot.pending.is_none());
                    tx.send(()).unwrap();
                });
                let entered = rx.recv_timeout(Duration::from_secs(3));
                let early = rx.try_recv();
                copy.finish();
                entered.unwrap();
                assert!(matches!(early, Err(std::sync::mpsc::TryRecvError::Empty)));
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
                worker.join().unwrap();
            });
            assert!(dst == src);
        }
        assert_eq!(slot.counts.large, 5);
        assert_eq!(slot.counts.passed, 5);
        assert_eq!(slot.counts.blocked, 4);
        assert_eq!(slot.counts.barriers, 1);
    }
}
