//! Temporary CNF 13a/b probe. Retire LARP_UPLOAD_TRACE after measuring the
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
}

impl Feed {
    #[inline]
    pub(crate) fn sample(len: usize) -> Option<Self> {
        if !enabled() {
            return None;
        }
        SAMPLE.with(|cell| {
            let mut s = cell.get();
            let sample = s.next(len);
            cell.set(s);
            sample.then(|| Self { sequence: s.sequence, total: s.bytes, start: now(), ..Self::default() })
        })
    }

    // One timing per sampled announcement, even on a staging retry. Stop at
    // the first unlock and explicitly mark incomplete attempts.
    pub(crate) fn emit(self, len: usize, release: u64, released: u64, retry: bool, caller: u32) {
        if let Some(out) = OUT.get() {
            let row = detail::Row::WriteBack([
                tid() as u64, self.sequence, self.total, len as u64, self.start, self.acquired,
                release, released, self.direct, self.queued, self.pieces, retry as u64, caller as u64,
            ]);
            publish(out, Event::Detail(row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
