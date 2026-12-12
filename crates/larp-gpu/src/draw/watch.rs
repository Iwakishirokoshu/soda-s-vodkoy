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

impl Picks {
    /// Keep the mask off the stack of draws which skip the heap pass.
    #[inline(never)]
    fn changed_slots(&self, changes: &[Range], slots: &mut Vec<u32>) -> usize {
        let mut mask = ChangeMask([0; WORDS]);
        if changes.len() > 1 && mask.mark(changes) {
            self.scan_watches(changes, slots, |watch| mask.rules_out(watch))
        } else {
            self.scan_watches(changes, slots, |_| false)
        }
    }

    fn scan_watches(
        &self,
        changes: &[Range],
        slots: &mut Vec<u32>,
        skip: impl Fn(Range) -> bool,
    ) -> usize {
        let mut rejected = 0;
        for (&watch, at) in &self.by_watch {
            if skip(watch) {
                rejected += 1;
            } else if meets(changes, watch) {
                slots.extend(at.iter().copied());
            }
        }
        rejected
    }

    pub(super) fn select_slots(
        &self,
        slots: &mut Vec<u32>,
        changes: Option<Vec<Range>>,
        entries: Option<Vec<u32>>,
        buffer_slots: impl FnOnce() -> Vec<u32>,
        trace: &mut HeapViews,
    ) -> (bool, [u64; 5]) {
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
            trace.mask_rejects = self.changed_slots(&changes, slots);
            trace.exact_checks = self.by_watch.len() - trace.mask_rejects;
            trace.scanned = stamp();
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
            let mut trace = HeapViews::default();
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
            let mut trace = HeapViews::default();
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
            for (&watch, at) in &p.by_watch {
                if meets(&changes, watch) {
                    want.extend(at.iter().copied());
                }
            }
            let mut got = Vec::new();
            let skipped = p.changed_slots(&changes, &mut got);
            assert_eq!(got, want, "{changes:?}");
            assert_eq!(skipped > 0, filtered, "{changes:?}");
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
