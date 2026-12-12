//! Offline replay of first-cut decisions. The title thread only transfers
//! owned, pointer-free metadata from the actual plan (addresses are opaque
//! integer identities). Never touch a live list on the trace writer.
use super::{MAX_TRIES, Prefix, Split, Summary, This, cut_issue};

pub(crate) struct Snapshot {
    sums: Vec<Summary>,
    split: Split,
    small: bool,
    work: u64,
    setup: u64,
    effect: u64,
    keep: u64,
}

// Called only for sampled, fully translated lists under Host::submitted,
// before detach. Small batches have no plan summaries, so take the same
// LINE snapshot they would have used if they cleared the weight test.
pub(super) fn snapshot(lists: &[This], split: Split, sums: Option<Vec<Summary>>) -> Snapshot {
    let small = sums.is_none();
    let sums = sums.unwrap_or_else(|| {
        let (written, by_copy) = {
            let line = super::super::line();
            (line.written.clone(), line.by_copy.clone())
        };
        lists.iter().map(|&l| super::summary(crate::list::host_lists_of(l), Some((&written, &by_copy)))).collect()
    });
    let mut snap = Snapshot { sums, split, small, work: 0, setup: 0, effect: 0, keep: 0 };
    for (i, &list) in lists.iter().enumerate() {
        let bit = 1u64 << i;
        if !crate::list::early_candidate(list) {
            snap.setup |= bit;
        }
        for h in crate::list::host_lists_of(list) {
            if !h.untouched() {
                snap.work |= bit;
            }
            let d = h.deferred();
            if !d.writes.is_empty()
                || !d.backs.is_empty()
                || !d.readbacks.is_empty()
                || !d.horizon.is_empty()
                || d.rr_snapshot.is_some()
            {
                snap.effect |= bit;
            }
            if !d.held.is_empty() {
                snap.keep |= bit;
            }
        }
    }
    snap
}

// Plan outcome: 1 below min weight, 2 first group already ready, 3 first
// group later, 4 search stopped with untested cuts, 5 all candidates
// failed, 6 target only reached at the last slot. Bits identify cuts after
// slots 1..63, or (for setup/effect/keep) the slots themselves.
#[derive(Default, Debug)]
pub(crate) struct Report {
    pub plan: u64,
    pub total: u64,
    pub target: u64,
    pub reached: u64,
    pub tried: u64,
    pub useful: u64,
    pub safe: u64,
    pub strict: u64,
    pub conflicts: u64,
    pub setup: u64,
    pub effect: u64,
    pub keep: u64,
    pub writes: u64,
    pub shared: u64,
    pub copies: u64,
    pub run: u64,
}

impl Snapshot {
    /// Runs on the file writer, never changes the chosen boundary. "safe"
    /// means sendprep's closed-list dependency test only. Even "strict"
    /// cannot vouch for the state at an earlier time.
    pub(crate) fn report(&self, ready: usize, first: usize) -> Report {
        let n = self.sums.len();
        let total: u64 = self.sums.iter().map(|s| s.weight).sum();
        let target = total / self.split.parts as u64;
        let mut r =
            Report { total, target, setup: self.setup, effect: self.effect, keep: self.keep, ..Report::default() };
        let mut weight = 0;
        for (i, s) in self.sums.iter().enumerate() {
            weight += s.weight;
            let bit = 1u64 << i;
            if weight >= target && r.reached == 0 {
                r.reached = (i + 1) as u64;
            }
            if s.run {
                r.run |= bit;
            }
            if !s.title_writes.is_empty() {
                r.copies |= bit;
            }
            if !s.writes.is_empty() {
                r.writes |= bit;
            }
            if !s.non_carded_refreshes.is_empty() {
                r.shared |= bit;
            }
        }
        let start = r.reached as usize;
        let end = (start + MAX_TRIES).min(n);
        r.plan = if self.small {
            1
        } else if first < n {
            if first <= ready { 2 } else { 3 }
        } else if end < n {
            4
        } else if start < n {
            5
        } else {
            6
        };
        if !self.small {
            for j in start..end.min(first + 1) {
                r.tried |= 1 << (j - 1);
            }
        }
        let mut prefix = Prefix::default();
        for j in 1..=ready.min(n - 1) {
            prefix.take(&self.sums[j - 1]);
            let cut = 1u64 << (j - 1);
            let before = (1u64 << j) - 1;
            if self.work & before == 0 || self.work & !before == 0 {
                continue;
            }
            r.useful |= cut;
            if let Some(issue) = cut_issue(&prefix, &self.sums[j..]) {
                r.conflicts |= 1 << issue as u8;
                continue;
            }
            r.safe |= cut;
            // Keep the 6b guard separate from the ordinary closed-list
            // predicate, so one rejection cannot hide the next blocker.
            if (r.setup | r.run | r.copies) == 0 && (r.effect | r.keep | r.writes | r.shared) & before == 0 {
                r.strict |= cut;
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CutIssue, K_COPY, plan_bounds};
    use super::*;

    fn sample(n: usize, weight: u64) -> Snapshot {
        let split = Split::for_threads(32);
        let sums = (0..n).map(|_| Summary { weight, ..Default::default() }).collect();
        Snapshot {
            sums,
            split,
            small: n as u64 * weight < split.min_weight,
            work: u64::MAX >> (64 - n),
            setup: 0,
            effect: 0,
            keep: 0,
        }
    }

    fn actual(s: &Snapshot, ready: usize) -> Report {
        let bounds = plan_bounds(&s.sums, s.split);
        s.report(ready, bounds[1])
    }

    #[test]
    fn small_is_policy_not_conflict_and_only_useful_ready_cuts_count() {
        let mut s = sample(6, 1);
        s.work = 0b010010;
        let r = actual(&s, 3);
        assert_eq!((r.plan, r.tried, r.useful, r.safe, r.strict), (1, 0, 0b110, 0b110, 0b110));
        assert_eq!(actual(&s, 5).useful, 0b1110);
    }

    #[test]
    fn separate_search_limit_from_data_dependencies() {
        let mut s = sample(12, 30);
        s.sums[0].reads.push((0, 0, 65536, K_COPY));
        s.sums[7].title_writes.push((0, 65536));
        let r = actual(&s, 9);
        assert_eq!((r.plan, r.target, r.reached, r.tried), (4, 120, 4, 0b1111000));
        assert_eq!(r.conflicts, 1 << CutIssue::TitleOverwrite as u8);
        assert_eq!(r.safe, (1 << 7) | (1 << 8));
        assert_eq!(r.strict, 0);
        assert_eq!(actual(&s, 7).safe, 0);
        s.sums[7].title_writes.clear();
        assert_eq!(actual(&s, 3).plan, 3);
        assert_eq!(actual(&s, 4).plan, 2);
    }

    #[test]
    fn full_search_and_late_weight_are_distinct() {
        let mut s = sample(6, 50);
        s.sums[5].run = true;
        let r = actual(&s, 5);
        assert_eq!((r.plan, r.safe, r.conflicts), (5, 0, 1 << CutIssue::ArbitraryWrite as u8));
        s.sums[5].weight = 2000;
        assert_eq!(actual(&s, 5).plan, 6);
    }

    #[test]
    fn conservative_guards_and_last_bit_at_capacity() {
        let mut s = sample(64, 50);
        let r = actual(&s, 63);
        assert_eq!(r.strict, u64::MAX >> 1);
        s.keep = 1 << 1;
        s.effect = 1 << 62;
        assert_eq!(actual(&s, 63).strict, 1);
        s.setup = 1 << 63;
        let r = actual(&s, 63);
        assert_eq!((r.safe, r.strict), (u64::MAX >> 1, 0));
    }
}
