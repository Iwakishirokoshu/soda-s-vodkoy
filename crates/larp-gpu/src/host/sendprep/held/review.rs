//! Offline analysis of NoBoundary releases. Nothing here selects a live cut.
use super::super::{Prefix, Summary, cut_issue, summary};
use super::{Part, Skip};
use crate::host::{self, Deferred};
use crate::list::Detached;
use crate::queue::Written;
use crate::submit_trace::stamp;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

// Column order follows the D header. Outside a trace, a nonempty write
// vector is still a veto but we need not inspect each write.
pub(super) fn effects(d: &Deferred, hudless: bool, traced: bool) -> u16 {
    let mut mask = (d.ends_at_write as u16)
        | ((!d.backs.is_empty() as u16) << 5)
        | ((!d.readbacks.is_empty() as u16) << 6)
        | ((!d.held.is_empty() as u16) << 7)
        | ((!d.horizon.is_empty() as u16) << 8)
        | ((d.rr_snapshot.is_some() as u16) << 9)
        | ((hudless as u16) << 10);
    if !d.writes.is_empty() {
        if !traced {
            return mask | 2;
        }
        for (_, kind, _) in &d.writes {
            mask |= match kind {
                Written::Value(_) => 1 << 1,
                Written::GpuTimestamp | Written::SystemTimestamp => 1 << 2,
                Written::Mapped(_) => 1 << 3,
                Written::Own(_) | Written::Answer(_) | Written::Add(_) => 1 << 4,
            };
        }
    }
    mask
}

// Bit i identifies part i (or the boundary immediately after it). Inspect
// the whole release, including everything after the first prefix veto.
pub(super) fn masks(parts: &[Part]) -> [u64; 18] {
    let total: usize = parts.iter().map(|p| p.weight).sum();
    let mut row = [0; 18];
    row[1] = parts.len() as u64;
    row[2] = total as u64;
    let mut prefix = 0;
    for (i, p) in parts.iter().enumerate() {
        prefix += p.weight;
        let bit = 1u64 << i;
        if prefix >= total.div_ceil(4) && total - prefix >= total.div_ceil(3) {
            row[3] |= bit;
        }
        if p.end {
            row[4] |= bit;
        }
        if p.gpu {
            row[5] |= bit;
        }
        if p.setup {
            row[6] |= bit;
        }
        let mut flags = p.effects;
        while flags != 0 {
            row[7 + flags.trailing_zeros() as usize] |= bit;
            flags &= flags - 1;
        }
    }
    row
}

pub(super) fn sample() -> bool {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    COUNT.fetch_add(1, Ordering::Relaxed) % 61 == 0
}

// In-process integer identities for equality only. Never dereference,
// retain COM objects, copy guest bytes or write addresses to the trace.
pub(crate) struct Snapshot {
    sums: Vec<Summary>,
    held: Vec<Vec<usize>>,
    weights: Vec<usize>,
    ticks: u64,
}

pub(super) fn snapshot(lists: &[Detached]) -> Box<Snapshot> {
    let start = stamp();
    let (written, by_copy) = {
        let line = host::line();
        (line.written.clone(), line.by_copy.clone())
    };
    let sums: Vec<_> = lists
        .iter()
        .map(|l| summary(std::iter::once(l.host()), Some((&written, &by_copy))))
        .collect();
    let refreshed: HashSet<_> = sums
        .iter()
        .flat_map(|s| s.non_carded_refreshes.iter().copied())
        .collect();
    let mut held = Vec::with_capacity(lists.len());
    let mut weights = Vec::with_capacity(lists.len());
    for list in lists {
        let d = list.host().deferred();
        weights.push(1 + d.copies.len() + d.held_copy_ids.len());
        held.push(
            refreshed
                .iter()
                .copied()
                .filter(|id| d.held_copy_ids.contains(id))
                .collect(),
        );
    }
    drop((written, by_copy, refreshed));
    Box::new(Snapshot {
        sums,
        held,
        weights,
        ticks: stamp().saturating_sub(start),
    })
}

impl Snapshot {
    // Writer thread only. Code 1 means resource checks alone passed.
    pub(crate) fn report(&self, release: u64) -> impl Iterator<Item = [u64; 5]> + '_ {
        let mut prefix = Prefix::default();
        let mut held = HashSet::<usize>::new();
        let mut weight = 0;
        (1..self.sums.len()).map(move |cut| {
            prefix.take(&self.sums[cut - 1]);
            held.extend(self.held[cut - 1].iter().copied());
            weight += self.weights[cut - 1];
            let rest = &self.sums[cut..];
            let code = if let Some(issue) = cut_issue(&prefix, rest) {
                16 + issue as u64
            } else if rest
                .iter()
                .flat_map(|s| &s.non_carded_refreshes)
                .any(|id| held.contains(id))
            {
                Skip::SharedHostCopy as u64
            } else {
                1
            };
            [release, cut as u64, weight as u64, code, self.ticks]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_writes_veto_even_when_not_tracing() {
        let mut d = Deferred::default();
        assert_eq!(effects(&d, false, true), 0);
        for (v, bit) in [
            (Written::Value(1), 1),
            (Written::GpuTimestamp, 2),
            (Written::SystemTimestamp, 2),
            (Written::Mapped(3), 3),
            (Written::Own(4), 4),
            (Written::Answer(5), 4),
            (Written::Add(6), 4),
        ] {
            d.writes.push((0, v, 0));
            assert_ne!(effects(&d, false, false), 0);
            assert_eq!(effects(&d, false, true), 1 << bit);
            d.writes.clear();
        }
        d.ends_at_write = true;
        assert_eq!(effects(&d, true, true), 1025);
    }
    #[test]
    fn all_parts_survive_first_veto() {
        let mut parts = [Part {
            weight: 1,
            end: true,
            gpu: true,
            ..Default::default()
        }; 64];
        parts[0].effects = 1 << 7;
        parts[63].effects = 1 << 10;
        parts[19].setup = true;
        assert_eq!(super::super::boundary(&parts, 1), Err(Skip::NoBoundary));
        let m = masks(&parts);
        assert_eq!(m[3], (1u64 << 42) - (1 << 15));
        assert_eq!(m[4], u64::MAX);
        assert_eq!(m[6], 1 << 19);
        assert_eq!(m[14], 1);
        assert_eq!(m[17], 1 << 63);
    }
    #[test]
    fn replay_distinguishes_held_readers_and_shared_refreshes() {
        let mut s = Snapshot {
            sums: (0..4).map(|_| Summary::default()).collect(),
            weights: vec![10, 20, 30, 40],
            held: vec![vec![42], vec![], vec![], vec![]],
            ticks: 13,
        };
        s.sums[1].non_carded_refreshes.push(42);
        s.sums[2].non_carded_refreshes.push(42);
        assert_eq!(
            s.report(9).collect::<Vec<_>>(),
            [[9, 1, 10, 7, 13], [9, 2, 30, 17, 13], [9, 3, 60, 1, 13]]
        );
    }
}
