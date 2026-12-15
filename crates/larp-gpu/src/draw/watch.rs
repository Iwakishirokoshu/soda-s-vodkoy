//! Select heap slots for a pass. A coarse mask can rule out a change, but
//! only the exact range test can select slots on the strength of a change.

use super::{Picks, joined, meets};
use crate::submit_trace::{detail::HeapViews, stamp};

type Range = (u64, u64);

/// One bit per MiB, one word per 64 MiB. Folding every 32 GiB with OR
/// can only add candidates. All ranges here are half-open.
const CELL_SHIFT: u32 = 20;
const WORD_SHIFT: u32 = CELL_SHIFT + 6;
const WORDS: usize = 512;
struct ChangeMask([u64; WORDS]);

impl ChangeMask {
    fn index(word: u64) -> usize {
        word as usize % WORDS
    }

    fn from_bit(address: u64) -> u64 {
        u64::MAX << ((address >> CELL_SHIFT) & 63)
    }

    fn through_bit(address: u64) -> u64 {
        u64::MAX >> (63 - ((address >> CELL_SHIFT) & 63))
    }

    fn mark(&mut self, changes: &[Range]) -> bool {
        // Bound extra work for large spans, even across address wrap in the mask.
        let mut extra_words = 1024u64;
        for &(start, end) in changes {
            if start >= end {
                return false;
            }
            let last = end - 1;
            let first_word = start >> WORD_SHIFT;
            let last_word = last >> WORD_SHIFT;
            let left = Self::from_bit(start);
            let right = Self::through_bit(last);
            if first_word == last_word {
                self.0[Self::index(first_word)] |= left & right;
            } else {
                let Some(leftover) = extra_words.checked_sub(last_word - first_word) else {
                    return false;
                };
                extra_words = leftover;
                self.0[Self::index(first_word)] |= left;
                for word in first_word + 1..last_word {
                    self.0[Self::index(word)] = u64::MAX;
                }
                self.0[Self::index(last_word)] |= right;
            }
        }
        true
    }

    #[inline]
    fn rules_out(&self, (start, end): Range) -> bool {
        // Compare unfolded word numbers. A long watch can wrap back to
        // the same array index and cover changes anywhere in between.
        let word = start >> WORD_SHIFT;
        start < end
            && word == (end - 1) >> WORD_SHIFT
            && self.0[Self::index(word)] & Self::from_bit(start) & Self::through_bit(end - 1) == 0
    }
}

type Slots = crate::host::FastMap<Range, std::collections::BTreeSet<u32>>;

/// One owner per range. Folding is safe only AFTER checking that both
/// endpoints are in the same unfolded word. Crossings and malformed
/// ranges always go through the original exact test.
pub(super) struct Watches {
    words: Box<[Slots]>,
    wide: Slots,
}

impl Default for Watches {
    fn default() -> Self {
        Self {
            words: (0..WORDS).map(|_| Slots::default()).collect(),
            wide: Slots::default(),
        }
    }
}

impl Watches {
    fn group(&mut self, (start, end): Range) -> &mut Slots {
        let word = start >> WORD_SHIFT;
        if start < end && word == (end - 1) >> WORD_SHIFT {
            &mut self.words[ChangeMask::index(word)]
        } else {
            &mut self.wide
        }
    }

    pub(super) fn insert(&mut self, range: Range, slot: u32) {
        self.group(range).entry(range).or_default().insert(slot);
    }

    pub(super) fn remove(&mut self, range: Range, slot: u32) {
        let group = self.group(range);
        if let Some(at) = group.get_mut(&range) {
            at.remove(&slot);
            if at.is_empty() {
                group.remove(&range);
            }
        }
    }

    fn groups(&self) -> impl Iterator<Item = &Slots> {
        self.words.iter().chain(std::iter::once(&self.wide))
    }

    fn sizes(&self, trace: &mut HeapViews) {
        trace.watch_wide = self.wide.len();
        trace.watches = self.groups().map(Slots::len).sum();
        trace.watch_capacity = self.groups().map(Slots::capacity).sum();
    }

    /// Keep the mask off the stack of draws which skip the heap pass.
    /// The caller sorts and deduplicates all slot sources together.
    #[inline(never)]
    fn changed_slots(&self, changes: &[Range], slots: &mut Vec<u32>, trace: &mut HeapViews) {
        let mut mask = ChangeMask([0; WORDS]);
        let mut visited = self.wide.len();
        let mut rejected = 0;
        if changes.len() > 1 && mask.mark(changes) {
            for (group, &bits) in self.words.iter().zip(&mask.0) {
                if bits != 0 {
                    visited += group.len();
                    rejected += scan(group, changes, slots, |watch| mask.rules_out(watch));
                }
            }
        } else {
            // Single change, invalid change or oversized mask: scan all keys.
            for group in &self.words {
                visited += group.len();
                scan(group, changes, slots, |_| false);
            }
        }
        scan(&self.wide, changes, slots, |_| false);
        trace.watch_visited = visited;
        trace.exact_checks = visited - rejected;
    }
}

fn scan(
    group: &Slots,
    changes: &[Range],
    slots: &mut Vec<u32>,
    skip: impl Fn(Range) -> bool,
) -> usize {
    let mut rejected = 0;
    for (&watch, at) in group {
        if skip(watch) {
            rejected += 1;
        } else if meets(changes, watch) {
            slots.extend(at.iter().copied());
        }
    }
    rejected
}

impl Picks {
    pub(super) fn select_slots(
        &self,
        slots: &mut Vec<u32>,
        changes: Option<Vec<Range>>,
        entries: Option<Vec<u32>>,
        buffer_slots: impl FnOnce() -> Vec<u32>,
        trace: &mut HeapViews,
    ) -> (bool, [u64; 5]) {
        if trace.start != 0 {
            self.by_watch.sizes(trace);
        }
        let mut why = [0; 5];
        let (1.., Some(changes), Some(entries)) = (self.passes, changes, entries) else {
            slots.extend(buffer_slots());
            slots.extend(self.slots.keys().copied());
            return (true, why);
        };
        let written = slots.len();
        for entry in entries {
            slots.extend(
                self.by_entry
                    .range((entry, 0)..=(entry, u32::MAX))
                    .map(|&(_, slot)| slot),
            );
        }
        let released = slots.len();
        if !changes.is_empty() {
            let changes = joined(changes);
            trace.joined = changes.len();
            trace.scan = stamp();
            self.by_watch.changed_slots(&changes, slots, trace);
            trace.scanned = stamp();
            if trace.start != 0 {
                trace.mask_rejects = trace.watches - trace.exact_checks;
            }
        }
        why[0] = written as u64;
        why[1] = (released - written) as u64;
        why[2] = (slots.len() - released) as u64;
        (false, why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::Picked;

    const M: u64 = 1 << 20;
    const WRAP: u64 = 32 * 1024 * M;

    fn put(picks: &mut Picks, slot: u32, watch: Range) {
        picks.put(
            slot,
            Picked {
                watch,
                entry: Some(slot + 10),
                copy: None,
            },
        );
    }

    #[test]
    fn shared_watches_rebindings_and_other_slot_sources_survive_filtering() {
        let mut p = Picks {
            passes: 1,
            ..Default::default()
        };
        put(&mut p, 1, (M, 2 * M));
        put(&mut p, 2, (M, 2 * M));
        put(&mut p, 3, (5 * M, 6 * M));
        put(&mut p, 4, (WRAP + M, WRAP + 2 * M));
        let check = |p: &Picks, expected: &[u32], rejected, checked| {
            let mut trace = HeapViews {
                start: 1,
                ..Default::default()
            };
            let mut slots = vec![8];
            let (all, why) = p.select_slots(
                &mut slots,
                Some(vec![(8 * M, 8 * M + 1), (M - 1, M), (M, M + 1)]),
                Some(vec![13]),
                || panic!("unexpected full sweep"),
                &mut trace,
            );
            assert!(!all);
            assert_eq!(why, [1, 1, expected.len() as u64 - 2, 0, 0]);
            assert_eq!(trace.joined, 2);
            assert_eq!(
                (trace.mask_rejects, trace.exact_checks),
                (rejected, checked)
            );
            slots.sort_unstable();
            assert_eq!(slots, expected);
        };
        // Slot 4 aliases the changed cell but must fail the exact test.
        check(&p, &[1, 2, 3, 8], 1, 2);
        p.take(1);
        put(&mut p, 1, (7 * M, 8 * M));
        check(&p, &[2, 3, 8], 2, 2);
        p.take(2);
        check(&p, &[3, 8], 2, 1);
    }

    #[test]
    fn first_pass_and_lost_journals_always_include_old_and_current_slots() {
        for (passes, lost_changes, lost_entries) in
            [(0, false, false), (1, true, false), (1, false, true)]
        {
            let mut p = Picks {
                passes,
                ..Default::default()
            };
            put(&mut p, 2, (M, 2 * M));
            let mut slots = vec![7];
            let mut trace = HeapViews {
                start: 1,
                ..Default::default()
            };
            let (all, _) = p.select_slots(
                &mut slots,
                (!lost_changes).then_some(vec![(0, 1), (4 * M, 5 * M)]),
                (!lost_entries).then_some(vec![]),
                || vec![3],
                &mut trace,
            );
            assert!(all);
            slots.sort_unstable();
            assert_eq!(slots, [2, 3, 7]);
            assert_eq!(
                (trace.joined, trace.mask_rejects, trace.exact_checks),
                (0, 0, 0)
            );
        }
    }

    #[test]
    fn boundary_and_fallback_cases_match_the_exact_slot_sequence() {
        let mut p = Picks::default();
        for base in [0, M, 64 * M, WRAP, u64::MAX] {
            for delta in [0, 1, M - 1, M, 2 * M + 1] {
                let start = base.saturating_sub(delta);
                for len in [0, 1, 2, M, 64 * M + 1, WRAP + 1, u64::MAX] {
                    let slot = p.slots.len() as u32;
                    put(&mut p, slot, (start, start.saturating_add(len)));
                }
            }
        }
        put(&mut p, 500, (100, 1));
        for (changes, filtered) in [
            (vec![], false),
            (vec![(0, 1)], false),
            (vec![(1, 2), (3, 3)], false),
            (vec![(1, 2), (9, 8)], false),
            (vec![(0, 1), (2, u64::MAX)], false),
            (vec![(0, 1), (u64::MAX - 1, u64::MAX)], true),
            (vec![(M - 1, M + 1), (64 * M - 1, 64 * M + 1)], true),
            (vec![(0, 3 * M), (WRAP - 1, WRAP + 1)], true),
            (vec![(M, 129 * M + 1), (WRAP + 3, WRAP + 5)], true),
        ] {
            let mut want = Vec::new();
            for (&slot, picked) in &p.slots {
                if meets(&changes, picked.watch) {
                    want.push(slot);
                }
            }
            let mut got = Vec::new();
            let mut trace = HeapViews {
                start: 1,
                ..Default::default()
            };
            p.by_watch.sizes(&mut trace);
            p.by_watch.changed_slots(&changes, &mut got, &mut trace);
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want, "{changes:?}");
            assert_eq!(trace.watches > trace.exact_checks, filtered, "{changes:?}");
        }
    }

    #[test]
    fn only_marked_words_and_crossings_are_visited() {
        let mut p = Picks {
            passes: 1,
            ..Default::default()
        };
        for word in 0..WORDS as u32 {
            let at = u64::from(word) << WORD_SHIFT;
            put(&mut p, word, (at, at + M));
        }
        // Two slots with the same range, a folded alias, a crossing and a
        // range whose endpoints alias after an entire turn around the mask.
        put(&mut p, 600, (0, M));
        put(&mut p, 601, (WRAP, WRAP + M));
        put(&mut p, 602, (64 * M - 1, 64 * M + 1));
        put(&mut p, 603, (1, WRAP + 1));
        put(&mut p, 604, (M, 2 * M));
        let check = |p: &Picks, expected: &[u32], visited, checks| {
            let mut trace = HeapViews {
                start: 1,
                ..Default::default()
            };
            let mut out = Vec::new();
            p.select_slots(
                &mut out,
                Some(vec![(0, 1), (64 * M, 64 * M + 1)]),
                Some(vec![]),
                Vec::new,
                &mut trace,
            );
            out.sort_unstable();
            assert_eq!(out, expected);
            assert_eq!(trace.watch_visited, visited);
            assert_eq!(trace.watch_wide, 2);
            assert_eq!(trace.exact_checks, checks);
            assert_eq!(trace.mask_rejects, trace.watches - checks);
            assert!(trace.watch_capacity >= trace.watches);
        };
        check(&p, &[0, 1, 600, 602, 603], 6, 5);
        p.take(600);
        check(&p, &[0, 1, 602, 603], 6, 5);
        p.take(0);
        put(&mut p, 0, (128 * M, 128 * M + 1));
        check(&p, &[1, 602, 603], 5, 4);
    }

    #[test]
    fn mutations_match_flat_scan_with_or_without_tracing() {
        let mut p = Picks {
            passes: 1,
            ..Default::default()
        };
        let mut seed = 0xc36a_d88e_95bd_f5f1u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut flat = Slots::default();
        for step in 0..512 {
            for _ in 0..12 {
                let slot = (next() % 256) as u32;
                if let Some(old) = p.take(slot) {
                    let at = flat.get_mut(&old.watch).unwrap();
                    assert!(at.remove(&slot));
                    if at.is_empty() {
                        flat.remove(&old.watch);
                    }
                }
                if next() % 5 == 0 {
                    continue;
                }
                let base = (next() % 1024) << WORD_SHIFT;
                let start = base.saturating_sub(next() % 3);
                let len = [1, M, M + 1, 64 * M, WRAP + 1][next() as usize % 5];
                let range = (start, start + len);
                put(&mut p, slot, range);
                flat.entry(range).or_default().insert(slot);
            }
            let changes = joined(
                (0..1 + step % 17)
                    .map(|_| {
                        let start = (next() % 1024) << WORD_SHIFT;
                        (start, start + 1 + next() % (3 * M))
                    })
                    .collect(),
            );
            let mut mask = ChangeMask([0; WORDS]);
            let filtered = changes.len() > 1 && mask.mark(&changes);
            let mut expected = Vec::new();
            let skipped = scan(&flat, &changes, &mut expected, |w| {
                filtered && mask.rules_out(w)
            });
            expected.sort_unstable();
            for start in [0, 1] {
                let mut trace = HeapViews {
                    start,
                    ..Default::default()
                };
                let mut actual = Vec::new();
                p.select_slots(
                    &mut actual,
                    Some(changes.clone()),
                    Some(vec![]),
                    Vec::new,
                    &mut trace,
                );
                actual.sort_unstable();
                assert_eq!(actual, expected, "iteration {step}");
                if start != 0 {
                    assert_eq!(trace.watches, flat.len());
                    assert_eq!(trace.mask_rejects, skipped);
                    assert_eq!(trace.exact_checks, flat.len() - skipped);
                }
            }
        }
    }

    #[test]
    fn mask_cannot_reject_any_part_of_a_changed_word_or_its_alias() {
        for base in [0, WRAP - 64 * M, WRAP, u64::MAX - 256 * M + 1] {
            for first in 0..64 {
                for len in [1, 2, 63, 64, 65, 132] {
                    let start = base + first * M;
                    let end = start + len * M;
                    let mut mask = ChangeMask([0; WORDS]);
                    assert!(mask.mark(&[(start, end)]));
                    for i in 0..200 {
                        let at = base + i * M;
                        let alias = at ^ WRAP;
                        let clean = at < start || at >= end;
                        assert_eq!(mask.rules_out((at, at + M)), clean);
                        assert_eq!(mask.rules_out((alias, alias + 1)), clean);
                    }
                    assert!(!mask.rules_out((0, WRAP + 1)));
                    assert!(!mask.rules_out((0, 0)));
                }
            }
        }
    }
}
