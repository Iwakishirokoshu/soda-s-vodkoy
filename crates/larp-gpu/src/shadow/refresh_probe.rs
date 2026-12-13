//! First W refresh in a traced process. Only the heap sweep's own misses
//! are eligible. Never resolve a second host copy or change the chosen one.
use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Buffers, Shadow};
use crate::descriptor::{self, Heap, host::HostHeap};

const LIMIT: usize = 16;

#[derive(Default)]
pub(crate) struct Sweep {
    misses: Vec<Miss>,
    overflow: bool,
}

thread_local! {
    static SWEEP: RefCell<Option<Sweep>> = const { RefCell::new(None) };
}

struct Miss {
    from: u64,
    to: u64,
    inspected: usize,
    crossing: Option<(u64, u64, usize)>,
    deeper: Option<(u64, u64, usize)>,
}

struct Target {
    frame: u64,
    list: u64,
    shadow: u64,
    claimed: AtomicBool,
}

static TARGET: OnceLock<Target> = OnceLock::new();

pub(crate) fn begin() {
    SWEEP.with_borrow_mut(|s| *s = Some(Sweep::default()));
}

pub(crate) fn finish() -> Option<Sweep> {
    SWEEP.with_borrow_mut(Option::take)
}

pub(crate) fn pending() -> bool {
    TARGET.get().is_none()
}

// Inspect the table *under the original read guard*. An entry added later
// cannot be mistaken for a holder overlooked by the bounded search.
fn inspect(from: u64, to: u64, entries: impl Iterator<Item = (u64, u64, usize)>) -> Miss {
    let mut m = Miss {
        from,
        to,
        inspected: 0,
        crossing: None,
        deeper: None,
    };
    for (start, end, object) in entries {
        m.inspected += 1;
        if end >= to {
            m.deeper = Some((start, end, object));
            break;
        }
        if end > from && m.crossing.is_none_or(|(_, hi, _)| end > hi) {
            m.crossing = Some((start, end, object));
        }
    }
    m
}

pub(super) fn missed(map: &Buffers, from: u64, to: u64) {
    SWEEP.with_borrow_mut(|s| {
        let Some(s) = s else { return };
        if s.misses.iter().any(|m| (m.from, m.to) == (from, to)) {
            return;
        }
        if s.misses.len() == LIMIT {
            s.overflow = true;
            return;
        }
        let entries = map
            .range(..=(from, usize::MAX))
            .rev()
            .map(|(&(a, obj), e)| (a, e.end, obj));
        s.misses.push(inspect(from, to, entries));
    });
}

// Picked slot, exact view range, watched range and table entry at selection.
pub(crate) type Slot = (u32, (u64, u64), (u64, u64), Option<u32>);

fn ranges(slots: &[Slot]) -> Vec<(u64, u64)> {
    let mut spans: Vec<(u64, u64)> = Vec::new();
    for &(_, (lo, hi), _, _) in slots {
        if let Some(last) = spans.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            spans.push((lo, hi));
        }
    }
    spans
}

fn taken((lo, hi): (u64, u64)) -> String {
    if lo >= hi {
        return String::new();
    }
    crate::regions::taken_met(lo as usize, (hi - lo) as usize)
        .chars()
        .take(400)
        .collect()
}

impl Sweep {
    #[cold]
    pub(crate) fn report(
        self,
        frame: u64,
        list: u64,
        heap: &Heap,
        host: &HostHeap,
        (shadow, from, to): (&Shadow, u64, u64),
        mut slots: Vec<Slot>,
    ) {
        let id = shadow.id();
        if TARGET
            .set(Target {
                frame,
                list,
                shadow: id,
                claimed: AtomicBool::new(false),
            })
            .is_err()
        {
            return;
        }
        slots.sort_unstable_by_key(|&(i, span, ..)| (span, i));
        let spans = ranges(&slots);
        let covered: u64 = spans.iter().map(|(a, b)| b - a).sum();
        let (base, bytes) = shadow.span();
        tracing::info!(target: "larp_gpu::host", frame, list, shadow=id, heap=?std::ptr::from_ref(host),
            window=shadow.window(), base=format_args!("{base:#x}"), bytes,
            span=format_args!("{from:#x}..{to:#x}"), covered, gaps=(to-from).saturating_sub(covered),
            slots=slots.len(), intervals=spans.len(), misses=self.misses.len(), overflow=self.overflow,
            "W.refresh=1 first");
        for m in self.misses {
            let reason = if m.deeper.is_some() {
                "beyond64"
            } else if m.crossing.is_some() {
                "crossing"
            } else {
                "unregistered"
            };
            tracing::info!(target: "larp_gpu::host", frame, list, shadow=id,
                at=format_args!("{:#x}",m.from), len=m.to-m.from, reason, inspected=m.inspected,
                crossing=format_args!("{:x?}",m.crossing), deeper=format_args!("{:x?}",m.deeper),
                owners=%taken((m.from,m.to)), "W.refresh lookup miss");
        }
        for pair in spans.windows(2).take(LIMIT) {
            let (lo, hi) = (pair[0].1, pair[1].0);
            tracing::info!(target: "larp_gpu::host", frame, list, shadow=id,
                gap=format_args!("{lo:#x}..{hi:#x}"), len=hi-lo, owners=%taken((lo,hi)), "W.refresh gap");
        }
        // Include both outer bounds even if many slots alias this copy.
        let skip = slots.len().saturating_sub(LIMIT / 2).max(LIMIT / 2);
        for &(slot, read, watch, entry) in
            slots.iter().take(LIMIT / 2).chain(slots.iter().skip(skip))
        {
            let record = heap.handle(slot).and_then(descriptor::staged_record);
            let view = record.as_ref().and_then(descriptor::view_of_record);
            tracing::info!(target: "larp_gpu::host", frame, list, shadow=id, slot, picked_entry=?entry,
                record=?record.map(|r| (r.i,r.generation)), view=?view, shows=?host.shows(slot, &shadow.buffer),
                read=format_args!("{:#x}..{:#x}",read.0,read.1), len=read.1-read.0,
                watch=format_args!("{:#x}..{:#x}",watch.0,watch.1), owners=%taken(read), "W.refresh slot");
        }
    }
}

// Tag the exact list's first matching plain refresh, even if a worker
// subsequently flushes the merged batch on a different thread.
pub(crate) fn claim(shadow: &Shadow, list: &crate::host::HostList) -> bool {
    TARGET.get().is_some_and(|t| {
        t.shadow == shadow.id()
            && !t.claimed.load(Ordering::Relaxed)
            && t.list == list.id()
            && !t.claimed.swap(true, Ordering::Relaxed)
    })
}

#[cold]
pub(crate) fn flushed(from: usize, to: usize, copied: usize, us: u64) {
    if let Some(t) = TARGET.get() {
        tracing::info!(target: "larp_gpu::host", frame=t.frame, list=t.list, shadow=t.shadow,
            span=format_args!("{from:#x}..{to:#x}"), requested=to-from, copied, us, "W.refresh flush");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_crossing_from_a_holder_beyond_64() {
        let entries = (1..=64).rev().map(|i| (i, 80 + i, 0));
        let m = inspect(70, 145, entries.clone());
        assert_eq!((m.crossing, m.deeper), (Some((64, 144, 0)), None));
        let m = inspect(70, 145, entries.chain([(0, 145, 42)]));
        assert_eq!((m.inspected, m.deeper), (65, Some((0, 145, 42))));
        let m = inspect(70, 145, [(0, 70, 0)].into_iter());
        assert_eq!((m.crossing, m.deeper), (None, None));
    }

    #[test]
    fn joins_duplicates_overlap_and_adjacent_views_without_counting_holes() {
        let slot = |a, b| (0, (a, b), (a, b), None);
        let spans = ranges(&[
            slot(1, 8),
            slot(1, 8),
            slot(3, 5),
            slot(7, 11),
            slot(11, 14),
            slot(18, 19),
        ]);
        assert_eq!(spans, [(1, 14), (18, 19)]);
    }
}
