//! Sort pending snapshot descriptions while recording finishes or lists are held.
//! One reusable slot for the single FEED. No mapped pointer, staging allocation,
//! live gap read or copy publication goes to the background thread.
use super::{
    COALESCE_GAP, CoalescedBlock, FEED, Feed, MAX_BRIDGED_GAP_BYTES, MAX_SPAN_BYTES, SmallWrite,
    coalesce_spans_into,
};
use crate::{ahead, submit_trace};
use std::sync::{LazyLock, Mutex, OnceLock};

// Avoid waking the shared memory worker for short runs.
pub(crate) const MIN_LISTS: usize = 16;
const MIN_WRITES: usize = 128;
static PLAN: LazyLock<Mutex<Plan>> = LazyLock::new(Default::default);

// Trial switch. Promote or remove after the road measurement.
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = larp_core::switch::on("LARP_HEAP_PLAN_AHEAD");
        tracing::info!(target: "larp_gpu::host", enabled = on, minimum = MIN_WRITES, "heapfeed: background snapshot plans");
        on
    })
}

#[derive(Default)]
struct Plan {
    generation: u64,
    pending: bool,
    start: usize,
    max_gap: u64,
    scratch_len: usize,
    own: Vec<(usize, usize)>,
    writes: Vec<SmallWrite>,
    blocks: Vec<CoalescedBlock>,
    // CPU QPC: request, metadata copied, worker start and finish.
    times: [u64; 4],
}

// Codes in the H rows of the companion trace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
enum Outcome {
    Unscheduled = 0,
    Used = 1,
    Busy = 2,
    Pending = 3,
    Stale = 4,
    Appended = 5,
    OwnershipChanged = 6,
}

impl Plan {
    fn capture(&mut self, feed: &mut Feed, start: usize, max_gap: u64, requested: u64) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.start = start;
        self.max_gap = max_gap;
        self.scratch_len = feed.scratch.len();
        self.own.clone_from(&feed.cards_own);
        self.writes.clone_from(&feed.pending_small);
        self.pending = true;
        self.times = [requested, submit_trace::stamp(), 0, 0];
        feed.plan_id = self.generation;
    }

    fn build(&mut self) {
        if !self.pending {
            return;
        }
        self.times[2] = submit_trace::stamp();
        coalesce_spans_into(
            &mut self.writes,
            self.start,
            &self.own,
            self.max_gap,
            MAX_SPAN_BYTES,
            MAX_BRIDGED_GAP_BYTES,
            &mut self.blocks,
        );
        self.times[3] = submit_trace::stamp();
        self.pending = false;
    }

    fn apply(&mut self, feed: &mut Feed, id: u64, start: usize, max_gap: u64) -> Outcome {
        if id == 0 || self.generation != id {
            return Outcome::Stale;
        }
        if self.pending {
            return Outcome::Pending;
        }
        // While a ticket is live both vectors are append-only under FEED.
        // Every flush (even a partial one) and compaction consume the ticket.
        if self.writes.len() != feed.pending_small.len() || self.scratch_len != feed.scratch.len() {
            return Outcome::Appended;
        }
        if self.start != start || self.max_gap != max_gap || self.own != feed.cards_own {
            return Outcome::OwnershipChanged;
        }
        std::mem::swap(&mut self.writes, &mut feed.pending_small);
        std::mem::swap(&mut self.blocks, &mut feed.coalesced_blocks);
        Outcome::Used
    }
}

/// No READY or recording locks held. The submitter never waits for the slot
/// or for a writer. Copy only the metadata; scratch bytes stay with the feed.
pub(crate) fn request() {
    if !enabled() || !super::queued() || !ahead::running() {
        return;
    }
    let requested = submit_trace::stamp();
    {
        let Ok(mut feed) = FEED.try_lock() else {
            return;
        };
        let Some(start) = feed.heap.as_ref().map(|h| h.start) else {
            return;
        };
        if !try_capture(&PLAN, &mut feed, start, requested) {
            return;
        }
    }
    ahead::want(ahead::Job::HeapPlan);
}

fn try_capture(slot: &Mutex<Plan>, feed: &mut Feed, start: usize, requested: u64) -> bool {
    // Both request sites share the same ticket until the consumer takes it.
    if feed.plan_id != 0 || feed.pending_small.len() < MIN_WRITES {
        return false;
    }
    let Ok(mut plan) = slot.try_lock() else {
        return false;
    };
    let max_gap = if feed.may_fill() { COALESCE_GAP } else { 0 };
    plan.capture(feed, start, max_gap, requested);
    true
}

/// Runs on the existing make-ahead worker. Never takes FEED or a host lock.
pub(crate) fn build() -> ahead::Step {
    if let Ok(mut plan) = PLAN.lock() {
        plan.build();
    }
    ahead::Step::Done
}

fn consume(slot: &Mutex<Plan>, feed: &mut Feed, start: usize, max_gap: u64) -> (Outcome, [u64; 4]) {
    let id = std::mem::take(&mut feed.plan_id);
    if id == 0 {
        return (Outcome::Unscheduled, [0; 4]);
    }
    let Ok(mut plan) = slot.try_lock() else {
        return (Outcome::Busy, [0; 4]);
    };
    let outcome = plan.apply(feed, id, start, max_gap);
    let times = if outcome == Outcome::Stale {
        [0; 4]
    } else {
        plan.times
    };
    (outcome, times)
}

/// Called under FEED immediately before sorting. On any miss the original
/// vectors are untouched and the submitter does the normal synchronous work.
pub(super) fn take(feed: &mut Feed, start: usize, max_gap: u64) -> bool {
    if feed.plan_id == 0 && (feed.pending_small.len() < MIN_WRITES || !enabled()) {
        return false;
    }
    let id = feed.plan_id;
    let (outcome, times) = consume(&PLAN, feed, start, max_gap);
    submit_trace::detail::heap_plan(id, feed.pending_small.len(), outcome as u64, times);
    outcome == Outcome::Used
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::staging::fake;
    use std::sync::atomic::Ordering::SeqCst;

    fn push(feed: &mut Feed, at: u64, bytes: &[u8]) {
        feed.pending_small.push(SmallWrite {
            at,
            scratch_off: feed.scratch.len() as u32,
            len: bytes.len() as u32,
        });
        feed.scratch.extend_from_slice(bytes);
    }

    fn two_writes() -> Feed {
        let mut f = Feed::new();
        push(&mut f, 8, &[4, 5]);
        push(&mut f, 0, &[1, 2]);
        f
    }

    #[test]
    fn held_retry_can_fill_a_miss_but_cannot_replace_a_pending_or_ready_plan() {
        let slot = Mutex::new(Plan::default());
        let mut f = Feed::new();
        for i in 0..MIN_WRITES - 1 {
            push(&mut f, (i * 4) as u64, &[1; 4]);
        }
        assert!(!try_capture(&slot, &mut f, 0, 10));
        push(&mut f, ((MIN_WRITES - 1) * 4) as u64, &[2; 4]);
        {
            let _busy = slot.lock().unwrap();
            assert!(!try_capture(&slot, &mut f, 0, 20));
        }
        assert_eq!(f.plan_id, 0);
        assert!(try_capture(&slot, &mut f, 0, 30));
        let ticket = f.plan_id;
        assert!(!try_capture(&slot, &mut f, 0, 40));
        slot.lock().unwrap().build();
        assert!(!try_capture(&slot, &mut f, 0, 50));
        assert_eq!(f.plan_id, ticket);
        let gap = if f.may_fill() { COALESCE_GAP } else { 0 };
        let (outcome, times) = consume(&slot, &mut f, 0, gap);
        assert_eq!(outcome, Outcome::Used);
        assert_eq!(times[0], 30);
        assert_eq!(f.plan_id, 0);
    }

    #[test]
    fn no_wait_and_no_late_reuse_after_the_consumer_fell_back() {
        let slot = Mutex::new(Plan::default());
        let mut f = two_writes();
        let original = f.pending_small.clone();
        let mut plan = slot.lock().unwrap();
        plan.capture(&mut f, 0, 0, 0);
        assert_eq!(consume(&slot, &mut f, 0, 0).0, Outcome::Busy);
        plan.build();
        drop(plan);
        assert_eq!(consume(&slot, &mut f, 0, 0).0, Outcome::Unscheduled);
        slot.lock().unwrap().capture(&mut f, 0, 0, 0);
        assert_eq!(consume(&slot, &mut f, 0, 0).0, Outcome::Pending);
        slot.lock().unwrap().build();
        assert_eq!(consume(&slot, &mut f, 0, 0).0, Outcome::Unscheduled);
        assert_eq!(f.pending_small, original);
        assert!(f.coalesced_blocks.is_empty());
    }

    #[test]
    fn changes_after_capture_leave_the_original_snapshots_intact() {
        let slot = Mutex::new(Plan::default());
        for case in 0..5 {
            let mut f = two_writes();
            let mut plan = slot.lock().unwrap();
            plan.capture(&mut f, 4096, 32, 0);
            let mut start = 4096;
            let mut gap = 32;
            let expected = match case {
                0 => {
                    push(&mut f, 1, &[9]);
                    Outcome::Appended
                }
                1 => {
                    f.cards_own.push((4099, 4102));
                    Outcome::OwnershipChanged
                }
                2 => {
                    gap = 0;
                    Outcome::OwnershipChanged
                }
                3 => {
                    start = 2048;
                    Outcome::OwnershipChanged
                }
                _ => {
                    plan.capture(&mut two_writes(), 4096, 32, 0);
                    Outcome::Stale
                }
            };
            plan.build();
            drop(plan);
            let original = f.pending_small.clone();
            assert_eq!(consume(&slot, &mut f, start, gap).0, expected);
            assert_eq!(f.pending_small, original);
            assert!(f.coalesced_blocks.is_empty());
            assert_eq!(f.plan_id, 0);
        }
    }

    #[test]
    fn planned_and_inline_spans_match_at_both_gap_policies_on_reused_storage() {
        let slot = Mutex::new(Plan::default());
        let mut f = Feed::new();
        let mut seed = 41_u64;
        for n in [128, 2000, 300, 8192, 1024, 256] {
            f.scratch.clear();
            f.pending_small.clear();
            f.coalesced_blocks.clear();
            f.cards_own = vec![(1500, 1532), (35040, 35360)];
            for _ in 0..n {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                push(
                    &mut f,
                    (seed >> 20) % 500_000,
                    &[5; 64][..1 + (seed as usize % 64)],
                );
            }
            let gap = if n % 3 == 2 { 0 } else { COALESCE_GAP };
            let mut writes = f.pending_small.clone();
            let mut blocks = Vec::new();
            coalesce_spans_into(
                &mut writes,
                0,
                &f.cards_own,
                gap,
                MAX_SPAN_BYTES,
                MAX_BRIDGED_GAP_BYTES,
                &mut blocks,
            );
            slot.lock().unwrap().capture(&mut f, 0, gap, 0);
            std::thread::scope(|s| {
                s.spawn(|| slot.lock().unwrap().build());
            });
            assert_eq!(consume(&slot, &mut f, 0, gap).0, Outcome::Used);
            assert_eq!(f.pending_small, writes);
            assert_eq!(f.coalesced_blocks, blocks);
            assert_eq!(consume(&slot, &mut f, 0, gap).0, Outcome::Unscheduled);
        }
    }

    #[test]
    fn planned_flush_reads_gaps_at_publication_and_retries_with_fresh_writes() {
        let mut f = two_writes();
        push(&mut f, 1, &[6]);
        push(&mut f, 24, &[7]);
        let mut title = vec![3u8; 64];
        let start = title.as_ptr() as usize;
        let (made, upload) = fake::arena();
        {
            let mut plan = PLAN.lock().unwrap();
            plan.capture(&mut f, start, 8, 0);
        }
        build();
        title[4] = 77;
        assert!(f.flush_snapshots(&mut Some(made), start, 8, true).is_ok());
        assert_eq!(f.plan_id, 0);
        assert_eq!(f.queued.len(), 2);
        let bytes: Vec<_> = upload.bytes[..10].iter().map(|b| b.load(SeqCst)).collect();
        assert_eq!(bytes, [1, 6, 3, 3, 77, 3, 3, 3, 4, 5]);

        let mut f = two_writes();
        let (single, _) = fake::own(4);
        PLAN.lock().unwrap().capture(&mut f, start, 0, 0);
        build();
        assert!(
            f.flush_snapshots(&mut Some(single), start, 0, true)
                .is_err()
        );
        assert_eq!(f.plan_id, 0);
        assert_eq!(f.pending_small.len(), 1);
        push(&mut f, 9, &[99]);
        let (next, second) = fake::own(4);
        assert!(f.flush_snapshots(&mut Some(next), start, 0, true).is_ok());
        assert_eq!(f.queued.len(), 2);
        assert_eq!(second.bytes[0].load(SeqCst), 4);
        assert_eq!(second.bytes[1].load(SeqCst), 99);
    }
}
