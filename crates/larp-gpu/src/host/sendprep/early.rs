//! An opt-in overlap experiment. A successful cut is irrevocable. Never
//! use the preceding frame's split or inspect a translator's open HostList.
//! See list/thin/early.rs for the unfinished suffix's side of the proof.
use super::{Summary, This};
use crate::host::{self, Host, Step};
use crate::queues::GRAPHICS;
use crate::submit_trace;
use std::sync::MutexGuard;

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

fn eligible(ready: &[This]) -> Result<usize, Refusal> {
    let head = ready.iter().position(|l| l.is_null()).ok_or(Refusal::AlreadyReady)?;
    if head == 0 {
        return Err(Refusal::HeadBusy);
    }
    // Completed members (including those after a hole) have exact steps.
    // Unknown members have the independent sealed-stream proof.
    for &list in ready.iter().filter(|l| !l.is_null()) {
        for h in crate::list::host_lists_of(list) {
            if h.deferred().copies.iter().any(|step| matches!(step, Step::Run(_) | Step::Copy(..))) {
                return Err(Refusal::CpuCopy);
            }
        }
    }
    let (written, by_copy) = {
        let line = host::line();
        (line.written.clone(), line.by_copy.clone())
    };
    let mut length = 0;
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
            reason = Refusal::SideEffect;
            break;
        }
        let info = super::summary(hosts(), Some((&written, &by_copy)));
        if let Err(why) = independent(&info) {
            reason = why;
            break;
        }
        work |= hosts().any(|h| !h.untouched());
        if work {
            length = index + 1;
        }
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

pub(crate) fn send(queue: This, ready: &[This], done: impl Fn() -> bool) -> Result<Sent, Refusal> {
    let host = host::host().ok_or(Refusal::Queue)?;
    let start = submit_trace::stamp();
    let mut submitted = host.submitted.try_lock().map_err(|_| Refusal::Busy)?;
    let acquired = submit_trace::stamp();
    if !crate::queue::early_graphics(queue) {
        return Err(Refusal::Queue);
    }
    let prefix = eligible(ready)?;
    if done() {
        return Err(Refusal::AlreadyReady);
    }

    // From here on both halves go through the ordinary late path. Do not
    // run the idle sweep under submitted or while a tail is translating.
    // Leave it to the next normal submit, and advance its coarse timer.
    host::tick();
    let trace = submit_trace::early_prep(ready.len(), start, acquired, prefix);
    let (taken, order) = crate::list::detach(&ready[..prefix]);
    let graphics = host.execute_late_locked(&mut submitted, taken, order, GRAPHICS, [0; 2]);
    Ok(Sent { submitted, host, prefix, total: ready.len(), graphics, trace })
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
        self.graphics += self.host.execute_late_locked(&mut self.submitted, taken, order, GRAPHICS, [0; 2]);
        drop(self.submitted);
        drop(self.trace);
        crate::dlssfg::graphics_submitted(self.host, self.graphics);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(eligible(&[std::ptr::null()]), Err(Refusal::HeadBusy));
        assert_eq!(eligible(&[]), Err(Refusal::AlreadyReady));
    }
}
