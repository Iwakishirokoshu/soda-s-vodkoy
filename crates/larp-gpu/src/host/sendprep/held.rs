//! Split an already released graphics run at most once. Never speculate
//! about a value wait, an open recording, or the next queue entry.
use super::{Prefix, cut_issue, summary};
use crate::host::{self, Step};
use crate::list::Detached;
use crate::submit_trace::{detail, stamp};
use std::sync::OnceLock;
pub(crate) mod review;

// Trial only. Promote or remove after comparing first physical send,
// total idle time and long frames against the unsplit release.
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !cfg!(feature = "diagnostics") && larp_core::switch::on("LARP_HELD_SPLIT");
        if on {
            tracing::info!(target: "larp_gpu::host", "held graphics split enabled after resolved waits");
        }
        on
    })
}

// V codes in the existing submission trace. 1 = sent, 16+ = CutIssue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
enum Skip {
    Order = 2,
    Repeat,
    Opaque,
    Small,
    NoBoundary,
    SharedHostCopy,
}

const LIMIT: usize = 64;

#[derive(Default, Clone, Copy)]
struct Part {
    weight: usize,
    end: bool,
    gpu: bool,
    setup: bool,
    effects: u16,
}

// The first group should contain real work and leave substantial preparation
// behind. Allow only a whole title-list boundary, including the first list's
// wait-cut pieces. A setup anywhere orders the whole release on both queues.
fn boundary(parts: &[Part], minimum: usize) -> Result<usize, Skip> {
    let total: usize = parts.iter().map(|p| p.weight).sum();
    if total < minimum {
        return Err(Skip::Small);
    }
    let mut setup = !parts.iter().any(|p| p.setup);
    let mut work = false;
    let mut prefix = 0;
    for (i, p) in parts.iter().enumerate() {
        prefix += p.weight;
        if p.effects != 0 || total - prefix < total.div_ceil(3) {
            break;
        }
        setup |= p.setup;
        work |= p.gpu;
        if p.end
            && setup
            && work
            && prefix >= total.div_ceil(4)
            && parts[i + 1..].iter().any(|s| s.gpu)
        {
            return Ok(i + 1);
        }
    }
    Err(Skip::NoBoundary)
}

fn canonical(n: usize, order: &[usize]) -> bool {
    n <= LIMIT && order.iter().copied().eq(0..n)
}

fn candidate(
    lists: &[Detached],
    order: &[usize],
    minimum: usize,
    parts: &mut [Part; LIMIT],
    traced: bool,
) -> Result<usize, Skip> {
    // detach_parts appends in physical order except when a list is named
    // twice. Never duplicate, drop or reorder a non-canonical submission.
    if !canonical(lists.len(), order) {
        return Err(Skip::Order);
    }
    for (slot, list) in parts.iter_mut().zip(lists) {
        let h = list.host();
        let repeat = h.repeat();
        if repeat.again || h.released() {
            return Err(Skip::Repeat);
        }
        let d = h.deferred();
        // Keep the entire open-object snapshot before the first send. Never
        // move it across a possible CPU write to the source bytes.
        if d.copies
            .iter()
            .any(|s| matches!(s, Step::Run(_) | Step::Copy(..)))
        {
            return Err(Skip::Opaque);
        }
        *slot = Part {
            weight: 1 + d.copies.len() + d.held_copy_ids.len(),
            end: list.ends_title_list(),
            gpu: !d.kept.is_empty() || !d.textures.is_empty(),
            setup: repeat.syncs,
            effects: review::effects(&d, h.hudless() != 0, traced),
        };
    }
    boundary(&parts[..lists.len()], minimum)
}

pub(in crate::host) enum Plan {
    Live {
        cut: usize,
        start: u64,
        planned: u64,
    },
    ReviewOnly,
}

/// Stage one uses only immutable metadata after the real wait/coalescing
/// decisions. It neither reads title bytes nor retains host object pointers.
pub(in crate::host) fn plan(
    lists: &[Detached],
    order: &[usize],
    queue: usize,
    forced: bool,
) -> Option<Plan> {
    if forced
        || queue != crate::queues::GRAPHICS
        || !(16..=LIMIT).contains(&lists.len())
        || !enabled()
    {
        return None;
    }
    let start = stamp();
    let mut parts = [Part::default(); LIMIT];
    let result = if crate::pix::capturing() {
        Err(Skip::Opaque)
    } else {
        candidate(
            lists,
            order,
            super::split().min_weight as usize,
            &mut parts,
            start != 0,
        )
    };
    let planned = stamp();
    match result {
        Ok(cut) => Some(Plan::Live {
            cut,
            start,
            planned,
        }),
        Err(code) => {
            detail::held_plan(code as u64, 0, [start, planned, 0]);
            if start != 0 && code == Skip::NoBoundary {
                detail::held_rejected(review::masks(&parts[..lists.len()]));
                if review::sample() {
                    return Some(Plan::ReviewOnly);
                }
            }
            None
        }
    }
}

impl Plan {
    /// Stage two uses the same in-flight ranges and dependency rules as
    /// sendprep. No state is consumed until the entire cut has passed.
    pub(in crate::host) fn check(self, lists: &[Detached]) -> Option<usize> {
        let Self::Live {
            cut,
            start,
            planned,
        } = self
        else {
            // Same lock and LINE snapshot as the live planner. A rejected
            // release always stays intact, even if a replay finds a cut.
            detail::held_review(review::snapshot(lists));
            return None;
        };
        let locked = stamp();
        let (head, tail) = lists.split_at(cut);
        let (written, by_copy) = {
            let line = host::line();
            (line.written.clone(), line.by_copy.clone())
        };
        let mut prefix = Prefix::default();
        prefix.take(&summary(
            head.iter().map(Detached::host),
            Some((&written, &by_copy)),
        ));
        // Only the suffix reads, CPU writes and refresh set enter cut_issue.
        let rest = summary(tail.iter().map(Detached::host), None);
        let code = if let Some(issue) = cut_issue(&prefix, std::slice::from_ref(&rest)) {
            16 + issue as u64
        } else if !rest.non_carded_refreshes.is_empty()
            && head.iter().any(|list| {
                let d = list.host().deferred();
                rest.non_carded_refreshes
                    .iter()
                    .any(|id| d.held_copy_ids.contains(id))
            })
        {
            // A buffer held without a refresh is still a potential reader.
            Skip::SharedHostCopy as u64
        } else {
            1
        };
        detail::held_plan(code, cut, [start, planned, locked]);
        (code == 1).then_some(cut)
    }
}

/// Ownership follows the two fences. Only canonical orders can reach here.
pub(in crate::host) fn take_tail<T>(
    lists: &mut Vec<T>,
    order: &mut Vec<usize>,
    cut: usize,
) -> (Vec<T>, Vec<usize>) {
    debug_assert!(order.iter().copied().eq(0..lists.len()));
    debug_assert!(cut > 0 && cut < lists.len());
    let tail = lists.split_off(cut);
    order.truncate(cut);
    let indices = (0..tail.len()).collect();
    (tail, indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> Part {
        Part {
            weight: 100,
            end: true,
            gpu: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_cut_never_splits_a_title_list_or_loses_a_setup_wait() {
        let mut parts = [work(); 8];
        assert_eq!(boundary(&parts, 256), Ok(2));
        parts[1].end = false;
        assert_eq!(boundary(&parts, 256), Ok(3));
        parts[3].setup = true;
        assert_eq!(boundary(&parts, 256), Ok(4));
        parts[2].effects = 1;
        assert_eq!(boundary(&parts, 256), Err(Skip::NoBoundary));
        parts[0].setup = true;
        parts[1].end = true;
        assert_eq!(boundary(&parts, 256), Ok(2));
    }

    #[test]
    fn no_empty_or_disproportionate_split() {
        assert_eq!(boundary(&[work(); 2], 256), Err(Skip::Small));
        let mut parts = [work(); 8];
        parts[0].weight = 2000;
        assert_eq!(boundary(&parts, 256), Err(Skip::NoBoundary));
        let mut parts = [Part {
            gpu: false,
            ..work()
        }; 8];
        parts[0].gpu = true;
        assert_eq!(boundary(&parts, 256), Err(Skip::NoBoundary));
        parts[0].gpu = false;
        parts[7].gpu = true;
        assert_eq!(boundary(&parts, 256), Err(Skip::NoBoundary));
    }

    #[test]
    fn noncanonical_detached_order_is_never_rebased() {
        assert!(!canonical(3, &[0, 1, 2, 1]));
        assert!(!canonical(3, &[0, 2, 1]));
        assert!(!canonical(3, &[0, 1]));
        assert!(!canonical(3, &[0, 1, 1]));
        assert!(!canonical(65, &(0..65).collect::<Vec<_>>()));
    }

    #[test]
    fn both_flights_own_exactly_the_lists_their_indices_name() {
        for cut in 1..33 {
            let mut lists = (100..133).collect::<Vec<_>>();
            let mut order = (0..33).collect::<Vec<_>>();
            assert!(canonical(lists.len(), &order));
            let (tail, rest) = take_tail(&mut lists, &mut order, cut);
            assert!(canonical(lists.len(), &order) && canonical(tail.len(), &rest));
            assert!(
                order
                    .iter()
                    .map(|&i| lists[i])
                    .chain(rest.iter().map(|&i| tail[i]))
                    .eq(100..133)
            );
        }
    }
}
