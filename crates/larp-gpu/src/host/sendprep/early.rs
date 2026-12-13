//! An opt-in overlap experiment. A successful cut is irrevocable. Never
//! use the preceding frame's split or inspect a translator's open HostList.
//! See list/thin/early.rs for the unfinished suffix's side of the proof.
use super::{Summary, This};
use crate::host::{self, Host, Step};
use crate::queues::GRAPHICS;
use crate::submit_trace;
use std::sync::MutexGuard;

mod review;

/// Stable numeric codes in the submission trace (0 not tried, 1 sent).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
pub(crate) enum Refusal {
    Queue = 2,
    NoHeavyTail,
    Capture,
    Mixed,
    HeadBusy,
    Opaque,
    Cut,
    Busy,
    CpuCopy,
    Writes,
    SharedUpload,
    SideEffect,
    Empty,
    AlreadyReady,
    WriteAddress,
    WriteUnhosted,
    WriteWaited,
    WriteResource,
    WriteInFlight,
    WriteOverlap,
}

/// WRITE32 is deferred on a hosted list. It stays in the suffix, including
/// its normal waited()/end_at_write decision and any fence signal. A newly
/// registered wait can only split that suffix, never publish before the
/// prefix. The guest must keep the destination live through completion.
/// We additionally decline known waits, special mappings and aliases.
#[derive(Default)]
pub(crate) struct PendingWrites {
    addresses: [usize; 8],
    len: usize,
}

impl PendingWrites {
    pub(crate) fn add(&mut self, at: usize) -> Result<(), Refusal> {
        if at == 0 || at & 3 != 0 || at.checked_add(4).is_none() {
            return Err(Refusal::WriteAddress);
        }
        if !self.destinations().contains(&at) {
            *self.addresses.get_mut(self.len).ok_or(Refusal::WriteAddress)? = at;
            self.len += 1;
        }
        Ok(())
    }

    fn destinations(&self) -> &[usize] {
        &self.addresses[..self.len]
    }

    fn check(&self, written: &[(usize, usize)]) -> Result<(), Refusal> {
        if self.len == 0 {
            return Ok(());
        }
        if crate::list::early_waited32(self.destinations()).ok_or(Refusal::Busy)? {
            return Err(Refusal::WriteWaited);
        }
        for &at in self.destinations() {
            if host::touches(written, at, at + 4) {
                return Err(Refusal::WriteInFlight);
            }
            if crate::pieces::holds(at as u64, 4)
                || crate::regions::touches_owned(at, 4)
                || crate::regions::touches_taken(at, 4)
                || crate::bufobj::meets(at, 4)
            {
                return Err(Refusal::WriteResource);
            }
        }
        Ok(())
    }

    // Summary reads are already widened to watch pages. A prefix with any
    // writes, held buffers or shared refreshes is independently disallowed.
    fn overlaps(&self, summary: &Summary) -> bool {
        self.destinations()
            .iter()
            .any(|&at| summary.reads.iter().any(|&(_, lo, hi, _)| at < hi && lo < at + 4))
    }
}

// A sufficient (stricter) form of is_cut_safe for an unknown suffix:
// no prefix writes or shared CPU-refreshable shadows, and no title memory
// copies or arbitrary writes anywhere in the suffix. This leaves no suffix
// read or widened refresh envelope that could conflict with the prefix.
fn independent(s: &Summary) -> Result<(), Refusal> {
    if !s.writes.is_empty() {
        return Err(Refusal::Writes);
    }
    if !s.non_carded_refreshes.is_empty() {
        return Err(Refusal::SharedUpload);
    }
    Ok(())
}

fn eligible(
    ready: &[This],
    pending: &PendingWrites,
    review: &mut Option<review::Boundary>,
) -> Result<usize, Refusal> {
    let head = ready.iter().position(|l| l.is_null()).ok_or(Refusal::AlreadyReady)?;
    if head == 0 {
        return Err(Refusal::HeadBusy);
    }
    // Completed members (including those after a hole) have exact steps.
    // Unknown members have the independent sealed-stream proof.
    for &list in ready.iter().filter(|l| !l.is_null()) {
        for h in crate::list::host_lists_of(list) {
            if h.deferred()
                .copies
                .iter()
                .any(|step| matches!(step, Step::Run(_) | Step::Copy(..)))
            {
                return Err(Refusal::CpuCopy);
            }
        }
    }
    let (written, by_copy) = {
        let line = host::line();
        (line.written.clone(), line.by_copy.clone())
    };
    pending.check(&written)?;
    let mut length = 0;
    let mut stop = head;
    let mut reason = Refusal::Empty;
    let mut work = false;
    for (index, &list) in ready[..head].iter().enumerate() {
        let hosts = || crate::list::host_lists_of(list);
        // Keep bottom-of-pipe notifications, readbacks and frame captures
        // in the original path. Never expose a completion during translation.
        if hosts().any(|h| {
            let d = h.deferred();
            !d.writes.is_empty()
                || !d.backs.is_empty()
                || !d.readbacks.is_empty()
                || !d.horizon.is_empty()
                || d.rr_snapshot.is_some()
                || !d.held.is_empty()
        }) {
            stop = index;
            reason = Refusal::SideEffect;
            break;
        }
        let info = super::summary(hosts(), Some((&written, &by_copy)));
        if let Err(why) = independent(&info) {
            stop = index;
            reason = why;
            break;
        }
        if pending.overlaps(&info) {
            // Lists before the first alias are still independent.
            stop = index;
            reason = Refusal::WriteOverlap;
            break;
        }
        work |= hosts().any(|h| !h.untouched());
        if work {
            length = index + 1;
        }
    }
    if host::queue_probe::enabled() {
        // Move the existing dependency snapshot. Do not query the live line
        // again after the first group changes it.
        *review = Some(review::Boundary { head, prefix: length, stop, reason, written, by_copy });
    }
    if length == 0 { Err(reason) } else { Ok(length) }
}

/// Kept on the title thread until both groups have been handed off. No
/// intervening host submissions may observe half of a title submission.
pub(crate) struct Sent {
    submitted: MutexGuard<'static, [u64; 2]>,
    host: &'static Host,
    prefix: usize,
    total: usize,
    graphics: usize,
    trace: Option<submit_trace::Prep>,
}

pub(crate) fn send(
    queue: This,
    ready: &[This],
    pending: &PendingWrites,
    done: impl Fn() -> bool,
) -> Result<Sent, Refusal> {
    let host = host::host().ok_or(Refusal::Queue)?;
    let start = submit_trace::stamp();
    let mut submitted = host.submitted.try_lock().map_err(|_| Refusal::Busy)?;
    let acquired = submit_trace::stamp();
    if !crate::queue::early_graphics(queue) {
        return Err(Refusal::Queue);
    }
    let mut review = None;
    let choice = eligible(ready, pending, &mut review);
    let prefix = match choice {
        Ok(prefix) if !done() => prefix,
        other => {
            if let Some(boundary) = review {
                boundary.record(ready, pending);
            }
            return Err(other.err().unwrap_or(Refusal::AlreadyReady));
        }
    };

    // From here on both halves go through the ordinary late path. Do not
    // run the idle sweep under submitted or while a tail is translating.
    // Leave it to the next normal submit, and advance its coarse timer.
    host::tick();
    let trace = submit_trace::early_prep(ready.len(), start, acquired, prefix);
    let (taken, order) = crate::list::detach(&ready[..prefix]);
    let graphics = host.execute_late_locked(&mut submitted, taken, order, GRAPHICS, [0; 2]);
    if let Some(boundary) = review {
        boundary.record(ready, pending);
    }
    Ok(Sent {
        submitted,
        host,
        prefix,
        total: ready.len(),
        graphics,
        trace,
    })
}

impl Sent {
    pub(crate) fn finish(mut self, lists: &[This]) {
        // Every slot is a distinct, first-use deferred recording. A closed
        // recording always owns a non-null back, including an empty stream.
        assert_eq!(lists.len(), self.total);
        let tail = &lists[self.prefix..];
        assert!(!tail.iter().any(|&l| crate::list::cut_list(l)));
        submit_trace::early_tail();
        let (taken, order) = crate::list::detach(tail);
        self.graphics += self
            .host
            .execute_late_locked(&mut self.submitted, taken, order, GRAPHICS, [0; 2]);
        drop(self.submitted);
        drop(self.trace);
        crate::dlssfg::graphics_submitted(self.host, self.graphics);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_set_is_bounded_and_never_uses_a_truncated_address() {
        let mut pending = PendingWrites::default();
        for at in [0, 1, usize::MAX - 3] {
            assert_eq!(pending.add(at), Err(Refusal::WriteAddress));
        }
        for i in 1..=8 {
            pending.add(4 * i).unwrap();
        }
        assert_eq!(pending.add(4), Ok(()));
        assert_eq!(pending.add(36), Err(Refusal::WriteAddress));
    }

    #[test]
    fn only_a_prefix_before_the_first_aliased_page_is_eligible() {
        let mut pending = PendingWrites::default();
        pending.add(0x10000).unwrap();
        pending.add(0x3fffc).unwrap();
        let mut s = Summary::default();
        for (lo, hi, overlaps) in [
            (0, 0x10000, false),
            (0x10000, 0x20000, true),
            (0x20000, 0x30000, false),
            (0x30000, 0x40000, true),
            (0x40000, 0x50000, false),
        ] {
            s.reads.clear();
            s.reads.push((0, lo, hi, super::super::K_HOST));
            assert_eq!(pending.overlaps(&s), overlaps);
        }
    }

    #[test]
    fn early_proof_is_stricter_than_the_normal_cut() {
        let mut s = Summary::default();
        s.reads.push((3, 0, 65536, super::super::K_REFRESH));
        assert_eq!(independent(&s), Ok(()));
        let mut p = super::super::Prefix::default();
        p.take(&s);
        let mut later = Summary::default();
        later.reads.push((4, 0, 65536, super::super::K_REFRESH));
        later.writes.push((4, 0, 65536));
        assert!(super::super::is_cut_safe(&p, &[later]));
        s.non_carded_refreshes.push(3);
        assert_eq!(independent(&s), Err(Refusal::SharedUpload));
        s.non_carded_refreshes.clear();
        s.writes.push((3, 0, 65536));
        assert_eq!(independent(&s), Err(Refusal::Writes));
    }

    #[test]
    fn never_send_past_a_hole_or_without_work() {
        let empty = PendingWrites::default();
        assert_eq!(eligible(&[std::ptr::null()], &empty, &mut None), Err(Refusal::HeadBusy));
        assert_eq!(eligible(&[], &empty, &mut None), Err(Refusal::AlreadyReady));
    }
}
