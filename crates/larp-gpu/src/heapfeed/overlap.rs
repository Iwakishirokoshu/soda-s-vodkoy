//! LARP_HEAP_DIRECT_OVERLAP=1. One whole, large direct write may keep
//! exclusive ownership of its stripes while releasing FEED. Small independent
//! writes and bounded CPU snapshots can pass it. Material updates keep their
//! original direct or queued route. Only forced-queued instance lists can pass,
//! and only as CPU snapshots. The caller still copies synchronously.
use super::{Event, Owed, direct};
use crate::submit_trace::uploads::{self, CopyWait};
use std::ops::Range;
use std::sync::{Mutex, MutexGuard, TryLockError};

const MIN_LARGE: usize = 8 << 20;
// Bound the synchronous WriteBack under FEED. Ownership is still checked
// across every 64 KiB stripe the span touches.
const MAX_DIRECT_WRITEBACK: usize = 144 << 10;
pub(super) const SNAPSHOT_BYTES: usize = 92;
const MAX_MATERIAL: usize = 512;
const MAX_INSTANCE_LIST: usize = 512;

/// Only Direct can start a reservation. Snapshot stays on the queued route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Access {
    Direct,
    Snapshot,
    MaterialDirect,
    MaterialSnapshot,
    InstanceSnapshot,
    NoRoom,
    Queued,
    Protected,
    Other,
}

// Stable reason codes in the K rows of the upload trace.
#[repr(u64)]
enum Reason {
    Stripe = 1,
    NoRoom = 2,
    Queued = 3,
    Protected = 4,
    Other = 5,
    Size = 6,
    Barrier = 7,
}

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
    pub passed92: u64,
    pub material_direct: u64,
    pub material_queued: u64,
    pub instances_queued: u64,
    pub no_room: u64,
    pub stripe: u64,
    pub queued: u64,
    pub protected: u64,
    pub other: u64,
}

pub(super) struct Slot {
    pub enabled: bool,
    pending: Option<Range<usize>>,
    pub counts: Counts,
    // Only one owner can be joined per FEED acquisition. Publish after unlock.
    pub wait: Option<CopyWait>,
    #[cfg(test)]
    joining: Option<std::sync::mpsc::Sender<()>>,
}

impl Slot {
    pub const fn new() -> Self {
        Self {
            enabled: false,
            pending: None,
            wait: None,
            counts: Counts {
                large: 0, passed: 0, blocked: 0, barriers: 0,
                passed92: 0, material_direct: 0, material_queued: 0, instances_queued: 0,
                no_room: 0, stripe: 0, queued: 0, protected: 0, other: 0,
            },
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
    #[track_caller]
    pub fn barrier(&mut self) {
        if self.busy() {
            self.counts.barriers += 1;
            if let Some(wait) = self.join(0..0, Reason::Barrier) {
                // No written() caller. Use the first non-event id for barriers.
                wait.emit(super::EVENTS as u64, std::panic::Location::caller().line(), 0);
            }
        }
    }

    #[cold]
    fn join(&mut self, span: Range<usize>, reason: Reason) -> Option<CopyWait> {
        #[cfg(test)]
        if let Some(tx) = self.joining.take() {
            tx.send(()).unwrap();
        }
        let owner = self.pending.take().expect("busy COPY has an owner");
        let trace = cfg!(test) || uploads::enabled();
        let start = if trace { crate::queue::system_timestamp() } else { 0 };
        let held = COPY.lock().unwrap_or_else(|e| e.into_inner());
        let end = if trace { crate::queue::system_timestamp() } else { 0 };
        drop(held);
        trace.then(|| CopyWait {
            from: span.start as u64, to: span.end as u64,
            owner_from: owner.start as u64, owner_to: owner.end as u64,
            reason: reason as u64, start, end, cut: direct::current_cut(),
        })
    }

    // Called with FEED held, after the usual eligibility and ownership checks.
    // The span is heap-relative. A cut cannot advance under our feet.
    #[inline]
    pub fn enter(&mut self, span: Range<usize>, access: Access) -> Option<Permit> {
        if self.busy() {
            let separate = direct::separate_stripes(self.pending.as_ref().unwrap(), &span);
            let reason = match access {
                Access::Direct if separate && span.len() <= MAX_DIRECT_WRITEBACK => {
                    self.counts.passed += 1;
                    return None;
                }
                Access::Snapshot if separate && span.len() == SNAPSHOT_BYTES => {
                    self.counts.passed92 += 1;
                    return None;
                }
                Access::MaterialDirect if separate && span.len() <= MAX_MATERIAL => {
                    self.counts.material_direct += 1;
                    return None;
                }
                Access::MaterialSnapshot if separate && span.len() <= MAX_MATERIAL => {
                    self.counts.material_queued += 1;
                    return None;
                }
                Access::InstanceSnapshot if separate && span.len() <= MAX_INSTANCE_LIST => {
                    self.counts.instances_queued += 1;
                    return None;
                }
                Access::Snapshot | Access::Direct | Access::MaterialDirect | Access::MaterialSnapshot
                | Access::InstanceSnapshot if !separate => Reason::Stripe,
                Access::NoRoom => Reason::NoRoom,
                Access::Queued => Reason::Queued,
                Access::Protected => Reason::Protected,
                Access::Other => Reason::Other,
                _ => Reason::Size,
            };
            match reason {
                Reason::Stripe => self.counts.stripe += 1,
                Reason::NoRoom => self.counts.no_room += 1,
                Reason::Queued => self.counts.queued += 1,
                Reason::Protected => self.counts.protected += 1,
                Reason::Other | Reason::Size => self.counts.other += 1,
                Reason::Barrier => unreachable!(),
            }
            self.counts.blocked += 1;
            self.wait = self.join(span, reason);
            return None;
        }
        if self.enabled && access == Access::Direct && span.len() >= MIN_LARGE {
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
pub(super) fn access(
    event: Event, whole: bool, direct: bool, drained: bool, started: u64, cut: u64, force_instances: bool,
) -> Access {
    // Even when direct::may succeeds, the foliage guard forces these bytes
    // through queue(). Without that guard keep the original COPY wait.
    match event {
        Event::WriteBack | Event::Material => {}
        Event::InstanceLists if force_instances => {}
        _ => return Access::Other,
    }
    if !whole || drained || started != cut {
        Access::Protected
    } else if !direct || event == Event::InstanceLists {
        Access::Queued
    } else if event == Event::Material {
        Access::MaterialDirect
    } else {
        Access::Direct
    }
}

/// A queued update can pass only if it can be appended to CPU scratch
/// without flushing or resizing. Never upgrade it to a mapped write.
#[inline]
pub(super) fn snapshot(event: Event, len: usize, room: bool) -> Access {
    let candidate = match event {
        Event::WriteBack if len == SNAPSHOT_BYTES => Access::Snapshot,
        Event::Material if (1..=MAX_MATERIAL).contains(&len) => Access::MaterialSnapshot,
        Event::InstanceLists if (1..=MAX_INSTANCE_LIST).contains(&len) => Access::InstanceSnapshot,
        _ => return Access::Queued,
    };
    if room { candidate } else { Access::NoRoom }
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

    const STRIPE: usize = 64 << 10;

    #[test]
    fn only_whole_writebacks_between_submissions() {
        let w = Event::WriteBack;
        assert_eq!(access(w, true, true, false, 17, 17, false), Access::Direct);
        assert_eq!(access(w, true, false, false, 17, 17, false), Access::Queued);
        for direct in [true, false] {
            assert_eq!(access(w, false, direct, false, 17, 17, false), Access::Protected);
            assert_eq!(access(w, true, direct, true, 17, 17, false), Access::Protected);
            assert_eq!(access(w, true, direct, false, 18, 17, false), Access::Protected);
            assert_eq!(access(Event::InstanceLists, true, direct, false, 17, 17, false), Access::Other);
            assert_eq!(access(Event::Layer, true, direct, false, 17, 17, false), Access::Other);
        }
    }

    #[test]
    fn only_bounded_whole_materials_can_pass_on_their_original_route() {
        let m = Event::Material;
        assert_eq!(access(m, true, true, false, 17, 17, false), Access::MaterialDirect);
        assert_eq!(access(m, true, false, false, 17, 17, false), Access::Queued);
        for direct in [true, false] {
            assert_eq!(access(m, false, direct, false, 17, 17, false), Access::Protected);
            assert_eq!(access(m, true, direct, true, 17, 17, false), Access::Protected);
            assert_eq!(access(m, true, direct, false, 18, 17, false), Access::Protected);
        }
        for len in [1, 16, 92, 512] {
            assert_eq!(snapshot(m, len, true), Access::MaterialSnapshot);
            assert_eq!(snapshot(m, len, false), Access::NoRoom);
        }
        for len in [0, 513, MIN_LARGE] {
            assert_eq!(snapshot(m, len, true), Access::Queued);
        }
        assert_eq!(snapshot(Event::WriteBack, 512, true), Access::Queued);
        assert_eq!(snapshot(Event::WriteBack, 92, true), Access::Snapshot);
        assert_eq!(snapshot(Event::WriteBack, 92, false), Access::NoRoom);
    }

    #[test]
    fn instance_lists_only_pass_as_bounded_forced_snapshots() {
        let event = Event::InstanceLists;
        for direct in [true, false] {
            assert_eq!(access(event, true, direct, false, 17, 17, false), Access::Other);
            assert_eq!(access(event, true, direct, false, 17, 17, true), Access::Queued);
            assert_eq!(access(event, false, direct, false, 17, 17, true), Access::Protected);
            assert_eq!(access(event, true, direct, true, 17, 17, true), Access::Protected);
            assert_eq!(access(event, true, direct, false, 18, 17, true), Access::Protected);
        }
        for len in [4, 92, 416, 512] {
            assert_eq!(snapshot(event, len, true), Access::InstanceSnapshot);
            assert_eq!(snapshot(event, len, false), Access::NoRoom);
        }
        for len in [0, 513, MIN_LARGE] {
            assert_eq!(snapshot(event, len, true), Access::Queued);
        }
    }

    #[test]
    fn adjacent_bytes_are_independent_only_at_a_stripe_boundary() {
        let base = 3 * STRIPE;
        let a = base..base + MIN_LARGE;
        for (b, separate) in [
            (base - STRIPE..base, true),
            (base - MAX_DIRECT_WRITEBACK..base, true),
            (base - 1..base + 1, false),
            (a.end..a.end + STRIPE, true),
            (a.end..a.end + MAX_DIRECT_WRITEBACK, true),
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
        assert!(slot.enter(span.clone(), Access::Direct).is_none());
        slot.enabled = true;
        assert!(slot.enter(0..MIN_LARGE - 1, Access::Direct).is_none());
        assert!(slot.enter(span.clone(), Access::Queued).is_none());
        assert!(slot.enter(span.clone(), Access::MaterialDirect).is_none());
        let next = MIN_LARGE + STRIPE;
        let limit = 144 * 1024;
        // The second thread owns the whole slot (as a writer or a submitter
        // would under FEED) while the first one finishes without borrowing it.
        let small = next..next + SNAPSHOT_BYTES;
        let cases = [
            (Some(0..1), Access::Direct),
            (Some(next - 1..next - 1 + limit), Access::Direct), // shares the final stripe
            (Some(next..next + limit + 1), Access::Direct),
            (Some(next..next + MIN_LARGE), Access::Direct),
            (Some(small.clone()), Access::Queued),
            (Some(small.clone()), Access::NoRoom),
            (Some(small.clone()), Access::Protected),
            (Some(small.clone()), Access::Other),
            (Some(span.end..span.end + SNAPSHOT_BYTES), Access::Snapshot),
            (Some(next..next + SNAPSHOT_BYTES - 1), Access::Snapshot),
            (Some(next..next + SNAPSHOT_BYTES + 1), Access::Snapshot),
            (Some(span.end..span.end + 16), Access::MaterialDirect),
            (Some(span.end..span.end + 16), Access::MaterialSnapshot),
            (Some(next..next + 513), Access::MaterialDirect),
            (Some(next..next + 513), Access::MaterialSnapshot),
            (Some(span.end..span.end + 4), Access::InstanceSnapshot),
            (Some(next..next + 513), Access::InstanceSnapshot),
            (None, Access::Other), // cut, drain or ownership
        ];
        let count = cases.len() as u64;
        for (range, access) in cases {
            dst.fill(0);
            let permit = slot.enter(span.clone(), Access::Direct).unwrap();
            let bytes = Owed { src: src.as_ptr() as usize, dst: dst.as_mut_ptr(), len: dst.len() };
            let copy = CopyOut { permit, bytes };
            let (tx, rx) = channel();
            slot.joining = Some(tx.clone());
            std::thread::scope(|scope| {
                let slot = &mut slot;
                let worker = scope.spawn(move || {
                    assert!(slot.enter(next..next + STRIPE, Access::Direct).is_none());
                    assert!(slot.enter(next..next + STRIPE + 1, Access::Direct).is_none());
                    assert!(slot.enter(next..next + limit, Access::Direct).is_none());
                    assert!(slot.enter(next..next + SNAPSHOT_BYTES, Access::Snapshot).is_none());
                    assert!(slot.enter(next..next + 512, Access::MaterialDirect).is_none());
                    assert!(slot.enter(next..next + 512, Access::MaterialSnapshot).is_none());
                    assert!(slot.enter(next..next + 4, Access::InstanceSnapshot).is_none());
                    assert!(slot.enter(next..next + 512, Access::InstanceSnapshot).is_none());
                    assert!(slot.busy());
                    assert!(slot.wait.is_none());
                    if let Some(span) = range {
                        assert!(slot.enter(span.clone(), access).is_none());
                        let wait = slot.wait.take().unwrap();
                        assert!(wait.start != 0 && wait.end >= wait.start);
                        assert_eq!((wait.from, wait.to), (span.start as u64, span.end as u64));
                        assert_eq!((wait.owner_from, wait.owner_to), (1, MIN_LARGE as u64 + 1));
                        if access == Access::Direct {
                            let reason = if span.len() > limit { Reason::Size } else { Reason::Stripe };
                            assert_eq!(wait.reason, reason as u64);
                        }
                        if matches!(access, Access::MaterialDirect | Access::MaterialSnapshot | Access::InstanceSnapshot) {
                            let reason = if span.len() == 513 { Reason::Size } else { Reason::Stripe };
                            assert_eq!(wait.reason, reason as u64);
                        }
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
        assert_eq!(slot.counts.large, count);
        assert_eq!(slot.counts.passed, 3 * count);
        assert_eq!(slot.counts.passed92, count);
        assert_eq!(slot.counts.blocked, count - 1);
        assert_eq!(slot.counts.material_direct, count);
        assert_eq!(slot.counts.material_queued, count);
        assert_eq!(slot.counts.instances_queued, 2 * count);
        assert_eq!(slot.counts.stripe, 6);
        assert_eq!(slot.counts.no_room, 1);
        assert_eq!(slot.counts.queued, 1);
        assert_eq!(slot.counts.protected, 1);
        assert_eq!(slot.counts.other, 8);
        assert_eq!(slot.counts.barriers, 1);
    }
}
