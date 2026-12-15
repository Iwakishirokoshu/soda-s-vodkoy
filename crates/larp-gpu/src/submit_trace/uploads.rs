//! Temporary CNF 13a/b and 13g probe. Retire LARP_UPLOAD_TRACE after measuring the
//! open snapshot and write-back paths. All rows use the existing async writer.
//! No mapped-memory reads, hashing, or waiting on the log consumer.
use super::{Event, OUT, detail, now, publish, tid};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) fn init() {
    ACTIVE.store(larp_core::switch::on("LARP_UPLOAD_TRACE"), Relaxed);
}

#[inline]
pub(crate) fn enabled() -> bool {
    ACTIVE.load(Relaxed)
}

pub(crate) fn object_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    if enabled() { NEXT.fetch_add(1, Relaxed) } else { 0 }
}

// One O row per *unique* object in the physical submission, after its locks
// have been released. A repeated event sequence does not imply equal bytes:
// the title may still be writing through an existing open lock.
#[derive(Default)]
pub(crate) struct Open {
    pub start: u64,
    pub route: u64,
    pub bytes: u64,
    pub finished: u64,
    pub copy: u64,
    pub reader: u64,
    pub directory: u64,
    pub acquired: u64,
}

impl Open {
    pub const DIRECT: u64 = 1;
    pub const DIFF: u64 = 2;
    pub const FULL: u64 = 3;
    pub const FAILED: u64 = 4;

    pub(crate) fn begin() -> Option<Self> {
        enabled().then(|| Self { start: now(), ..Self::default() })
    }

    pub(crate) fn emit(self, object: u64, event: u64, len: usize, open: bool, last_open: u64) {
        let end = now();
        if let Some(out) = OUT.get() {
            let row = detail::Row::Open([
                detail::current(), object, event, len as u64, open as u64, last_open,
                self.route, self.bytes, self.finished, self.copy, self.reader, self.directory,
                self.start, self.acquired, end,
            ]);
            publish(out, Event::Detail(row));
        }
    }
}

// One randomly positioned timing sample in each block of 64 writebacks on
// this thread. Count calls and requested bytes independently of timings.
// The tail before the last incomplete block may have no sample.
#[derive(Default, Clone, Copy)]
struct Sampler {
    sequence: u64,
    bytes: u64,
    state: u32,
}

impl Sampler {
    fn next(&mut self, len: usize) -> bool {
        let slot = (self.sequence & 63) as u32;
        if slot == 0 {
            self.state = self.state.wrapping_mul(1664525).wrapping_add(1013904223);
        }
        self.sequence += 1;
        self.bytes += len as u64;
        slot == self.state >> 26
    }
}

thread_local! {
    static SAMPLE: Cell<Sampler> = Cell::new(Sampler { state: tid(), ..Sampler::default() });
}

#[derive(Default)]
pub(crate) struct Feed {
    sequence: u64,
    total: u64,
    start: u64,
    pub acquired: u64,
    pub direct: u64,
    pub queued: u64,
    pub pieces: u64,
    pub completed: u64,
}

/// Unsampled COPY contention. Request is the entry into the FEED path,
/// or zero for a barrier. Only start..end measures the actual lock call.
pub(crate) struct CopyWait {
    pub from: u64,
    pub to: u64,
    pub owner_from: u64,
    pub owner_to: u64,
    pub reason: u64,
    pub start: u64,
    pub end: u64,
    pub cut: u64,
}

impl CopyWait {
    fn fields(&self, thread: u64, event: u64, caller: u32, request: u64) -> [u64; 13] {
        [
            thread, event, caller as u64, self.reason, self.from, self.to,
            self.owner_from, self.owner_to, request, self.start, self.end,
            self.end.saturating_sub(self.start), self.cut,
        ]
    }

    pub(crate) fn emit(self, event: u64, caller: u32, request: u64) {
        if let Some(out) = OUT.get() {
            let row = detail::Row::CopyWait(self.fields(tid() as u64, event, caller, request));
            publish(out, Event::Detail(row));
        }
    }
}

/// Heap-relative request, clipped to the mapping, before subtracting GPU
/// ownership. Treat partial, split and retried attempts conservatively.
pub(crate) struct Interval {
    pub event: u64,
    pub large: bool,
    pub from: u64,
    pub to: u64,
    pub started: u64,
    pub cut: u64,
    pub drained: u64,
}

impl Feed {
    // Keep Y at one sample per 64 original WriteBack calls. I needs the
    // request time even on unsampled attempts, including staging retries.
    #[inline]
    pub(crate) fn begin(len: usize, sample_writeback: bool) -> (Option<Self>, u64) {
        if !enabled() {
            return (None, 0);
        }
        if !sample_writeback {
            return (None, now());
        }
        let sample = SAMPLE.with(|cell| {
            let mut s = cell.get();
            let sample = s.next(len);
            cell.set(s);
            sample.then(|| Self { sequence: s.sequence, total: s.bytes, ..Self::default() })
        });
        (sample, now())
    }

    /// Called just inside FEED. Record large requests and every immediate
    /// writer whose wait may intersect one. A tie is possible at QPC precision.
    #[inline]
    pub(crate) fn acquired(sample: &mut Option<Self>, request: u64, remaining: usize, last_release: u64) -> Option<bool> {
        if request == 0 {
            return None;
        }
        let large = remaining >= 1 << 20;
        let observe = large || request <= last_release;
        if observe || sample.is_some() {
            let acquired = now();
            let p = sample.get_or_insert_with(Self::default);
            p.start = request;
            p.acquired = acquired;
        }
        observe.then_some(large)
    }

    // One timing per sampled announcement, even on a staging retry. Stop at
    // the first unlock and explicitly mark incomplete attempts.
    pub(crate) fn emit(self, len: usize, release: u64, released: u64, retry: bool, caller: u32, interval: Option<Interval>) {
        let Some(out) = OUT.get() else { return };
        let thread = tid() as u64;
        if self.sequence != 0 {
            let row = detail::Row::WriteBack([
                thread, self.sequence, self.total, len as u64, self.start, self.acquired,
                release, released, self.direct, self.queued, self.pieces, retry as u64, caller as u64,
            ]);
            publish(out, Event::Detail(row));
        }
        if let Some(i) = interval {
            // Keep I and Y scoped to FEED. Z measures the copy outside it.
            if self.completed != 0 {
                publish(out, Event::Detail(detail::Row::DirectCopy([
                    thread, self.acquired, released, self.completed, i.from, i.to, i.cut,
                ])));
            }
            let row = detail::Row::Interval([
                thread, i.event, caller as u64, i.large as u64, i.from, i.to,
                self.start, self.acquired, release, released, self.direct, self.queued,
                self.pieces, retry as u64, i.started, i.cut, i.drained,
            ]);
            publish(out, Event::Detail(row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_wait_excludes_time_before_lock() {
        let wait = CopyWait {
            from: 4, to: 20, owner_from: 123, owner_to: 456, reason: 2,
            start: 3100, end: 3117, cut: 55,
        };
        assert_eq!(wait.fields(13, 5, 800, 2000),
                   [13, 5, 800, 2, 4, 20, 123, 456, 2000, 3100, 3117, 17, 55]);
    }

    #[test]
    fn trace_large_and_all_potential_waiters_without_inventing_y_samples() {
        let mut p = None;
        assert_eq!(Feed::acquired(&mut p, 0, 1 << 20, 100), None);
        assert_eq!(Feed::acquired(&mut p, 101, (1 << 20) - 1, 100), None);
        assert!(p.is_none());
        for (request, len, large) in [(101, 1 << 20, true), (99, 4, false), (100, 8, false)] {
            let mut p = None;
            assert_eq!(Feed::acquired(&mut p, request, len, 100), Some(large));
            let p = p.unwrap();
            assert_eq!((p.sequence, p.start), (0, request));
        }
        let mut p = Some(Feed { sequence: 23, total: 1024, ..Feed::default() });
        assert_eq!(Feed::acquired(&mut p, 101, 128, 100), None);
        let p = p.unwrap();
        assert_eq!((p.sequence, p.total, p.start), (23, 1024, 101));
    }

    #[test]
    fn one_writeback_sample_per_block_with_exact_cumulative_counts() {
        let mut s = Sampler { state: 1387, ..Sampler::default() };
        let mut slots = 0u64;
        for _ in 0..32 {
            let mut samples = 0;
            for k in 0..64 {
                if s.next(k + 1) {
                    samples += 1;
                    slots |= 1 << k;
                }
            }
            assert_eq!(samples, 1);
        }
        assert!(slots.count_ones() > 8);
        assert_eq!((s.sequence, s.bytes), (2048, 32 * 2080));
    }
}
