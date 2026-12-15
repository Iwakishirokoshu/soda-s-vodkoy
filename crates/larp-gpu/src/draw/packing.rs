//! The stage's own tables form a single upload. Keep the original write if
//! even one table has a word whose packed shift we cannot prove to be zero.
use super::{Built, Placed, Source, TableSlab, Viewed, write_table_words};
use crate::submit_trace::probe::Packing;
use std::sync::atomic::AtomicU8;

#[derive(Clone, Copy)]
pub(super) struct Part {
    shifted: bool,
    stale: bool,
    special: bool,
    pub(super) fed: bool,
}

impl Part {
    // stand() already validated the list, part, live serial, heap and writes.
    // The base was packed when placed. Live pins staged slots. The list
    // owns its dynamic slots. Replacing a BYTES_IN_HEAP marker with a
    // make_fed_held slot introduces no shift, including on a FedSlots hit.
    #[inline]
    pub(super) fn new(base: &Built, generation: u64, special: bool) -> Self {
        Self {
            shifted: base.has_shift,
            stale: base.packed_generation == 0 || base.packed_generation != generation,
            special,
            fed: true,
        }
    }

    #[inline]
    pub(super) fn clean(self) -> bool {
        !(self.shifted | self.stale | self.special) & self.fed
    }
}

// Everything below is limited to lists selected by sample_views. Only
// counts leave the worker. Compare CPU words, never read mapped scratch.
#[derive(Default, PartialEq)]
struct Key {
    compute: bool,
    // Root slot, immutable base location, base writes and size, patch count.
    bases: Vec<(u8, usize, u64, u64, usize, usize)>,
    indices: Vec<u32>,
}

#[derive(Default)]
pub(super) struct Sample {
    current: Key,
    previous: Key,
    words: Vec<u32>,
    prior: bool,
    valid: bool,
    slab: (usize, u64, u32),
    rejected: Option<Part>,
    any_clean: bool,
}

impl Sample {
    pub(super) fn clear(&mut self) {
        self.valid = false;
        self.prior = false;
    }

    pub(super) fn begin(&mut self, compute: bool) {
        // A failed bind, a bind without Own, or an unverified write
        // breaks adjacency. Only a successful bind can re-arm it.
        self.prior = std::mem::take(&mut self.valid);
        self.current.compute = compute;
        self.current.bases.clear();
        self.current.indices.clear();
        self.any_clean = false;
        self.rejected = None;
    }

    pub(super) fn part(
        &mut self,
        part: Part,
        slot: u8,
        base: (usize, u64, u64),
        len: usize,
        viewed: &[Viewed],
    ) {
        if !part.clean() {
            self.rejected.get_or_insert(part);
            return;
        }
        self.any_clean = true;
        self.current
            .bases
            .push((slot, base.0, base.1, base.2, len, viewed.len()));
        self.current.indices.extend(viewed.iter().map(|x| x.0));
    }

    /// Return true only if omitting the packing pass is bit-exact.
    pub(super) fn verify(
        &mut self,
        counts: &mut Packing,
        raw: &[u32],
        shifts: Option<&[AtomicU8]>,
        skip: bool,
        slab: &TableSlab,
        starts: &[Placed],
    ) -> bool {
        let n = raw.len() as u32;
        counts.spans += 1;
        counts.words += n;
        let Some(shifts) = shifts else {
            counts.plain_words += n;
            return false;
        };
        if let Some(reason) = self.rejected {
            if reason.shifted {
                counts.shift_words += n;
            } else if reason.stale {
                counts.generation_words += n;
            } else if reason.special {
                counts.special_words += n;
            } else {
                counts.fallback_words += n;
            }
            if self.any_clean {
                counts.mixed_words += n;
            }
            return false;
        }
        counts.verified += 1;
        let equal = self.prior && raw == self.words;
        self.words.resize(raw.len(), 0);
        // SAFETY: private CPU vector, fully sized, distinct from raw.
        unsafe { write_table_words(self.words.as_mut_ptr(), raw, Some(shifts), true) };
        if !skip || self.words != raw {
            counts.mismatch += 1;
            return false;
        }
        counts.skipped += 1;
        counts.skipped_words += n;
        if equal {
            counts.equal += 1;
            counts.equal_words += n;
            // Word equality covers the value at each changed index. Check
            // the index sequence and every base identity independently.
            if self.current == self.previous {
                counts.exact += 1;
                counts.exact_words += n;
                if self.current.bases.len() == 1 && self.current.indices.len() <= 4 {
                    counts.short += 1;
                    counts.short_words += n;
                    if self.slab.0 != 0
                        && self.slab == (slab.chunk, slab.base_offset, slab.view)
                        && starts
                            .iter()
                            .all(|p| matches!(p.source, Source::Own(_)) || p.chunk == slab.chunk)
                    {
                        counts.ready += 1;
                        counts.ready_words += n;
                    }
                }
            }
        }
        std::mem::swap(&mut self.previous, &mut self.current);
        true
    }

    pub(super) fn published(&mut self, starts: &[Placed], slab: &TableSlab) {
        self.valid = true;
        // Count a currently reachable contiguous previous placement only.
        // Relocations or large separate allocations may no longer fit.
        self.slab = (0, 0, 0);
        if let Some(p) = starts.iter().find(|p| matches!(p.source, Source::Own(0)))
            && p.chunk == slab.chunk
            && p.offset >= slab.base_offset
            && p.offset - slab.base_offset + self.words.len() as u64 * 4 <= slab.used as u64
        {
            self.slab = (slab.chunk, slab.base_offset, slab.view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{At, ResourceType, ViewSample};
    use std::sync::atomic::Ordering;

    fn clean() -> Part {
        Part::new(
            &Built {
                packed_generation: 5,
                ..Built::default()
            },
            5,
            false,
        )
    }

    fn table(s: &mut Sample, part: Part, base: u64, index: u32) {
        s.part(
            part,
            0,
            (12, base, 0),
            3,
            &[(index, ResourceType::Srv, [0; 4])],
        );
    }

    fn slab() -> TableSlab {
        TableSlab {
            chunk: 12,
            base_offset: 64,
            used: 64,
            view: 3,
            ..Default::default()
        }
    }

    fn own() -> Placed {
        Placed {
            slot: 0,
            source: Source::Own(0),
            len: 3,
            chunk: 12,
            offset: 68,
        }
    }

    #[test]
    fn zero_shift_proof_needs_the_packed_base_and_all_fed_replacements() {
        let mut b = Built {
            packed_generation: 5,
            ..Default::default()
        };
        assert!(Part::new(&b, 5, false).clean());
        assert!(!Part::new(&b, 6, false).clean());
        assert!(!Part::new(&b, 5, true).clean());
        b.has_shift = true;
        assert!(!Part::new(&b, 5, false).clean());
        b.reuse();
        assert!(!Part::new(&b, 5, false).clean());
        assert!(!Part::new(&b, 0, false).clean());
        let mut part = clean();
        for fed in [true, false, true] {
            part.fed &= fed;
        }
        assert!(!part.clean());
    }

    #[test]
    fn a_single_rejection_keeps_the_whole_span_packed_in_either_order() {
        let mut s = Sample::default();
        let mut c = Packing::default();
        for bad in [
            Part {
                shifted: true,
                ..clean()
            },
            Part {
                stale: true,
                ..clean()
            },
            Part {
                special: true,
                ..clean()
            },
            Part {
                fed: false,
                ..clean()
            },
        ] {
            for parts in [[clean(), bad], [bad, clean()]] {
                s.begin(false);
                let mut skip = true;
                for part in parts {
                    skip &= part.clean();
                    table(&mut s, part, 1, 0);
                }
                assert!(!skip);
                assert!(!s.verify(&mut c, &[0; 6], Some(&[]), skip, &slab(), &[]));
            }
        }
        assert_eq!((c.spans, c.words, c.mixed_words, c.skipped), (8, 48, 48, 0));
        assert_eq!(
            (
                c.shift_words,
                c.generation_words,
                c.special_words,
                c.fallback_words
            ),
            (12, 12, 12, 12)
        );
    }

    #[test]
    fn sampled_packing_detects_a_changed_shift_before_upload_and_breaks_the_chain() {
        let mut s = Sample::default();
        let mut c = Packing::default();
        let shifts = [AtomicU8::new(0), AtomicU8::new(0)];
        let words = [larp_shader::emit::BYTES_IN_HEAP | 1, 0, 1];
        for shift in [0, 4, 8, 12, 0] {
            s.begin(false);
            table(&mut s, clean(), 1, 1);
            shifts[1].store(shift, Ordering::Relaxed);
            if s.verify(&mut c, &words, Some(&shifts), true, &slab(), &[own()]) {
                assert_eq!(shift, 0);
                s.published(&[own()], &slab());
            } else {
                assert_ne!(shift, 0);
                assert_eq!(s.words[2], 1 | (u32::from(shift) << 27));
            }
        }
        assert_eq!((c.verified, c.mismatch, c.skipped, c.equal), (5, 3, 2, 0));
        s.begin(false);
        table(&mut s, clean(), 1, 1);
        assert!(!s.verify(&mut c, &words, None, true, &slab(), &[]));
        assert_eq!(c.plain_words, 3);
    }

    #[test]
    fn sample_distinguishes_words_base_patch_index_scope_and_reachable_slab() {
        let mut sample = ViewSample::default();
        let mut c = Packing::default();
        let mut record = |base, index, compute, generation, word, slab: TableSlab, away| {
            sample.begin(1, 2, 3, generation);
            let s = &mut sample.packing;
            s.begin(compute);
            table(s, clean(), base, index);
            let other = Placed {
                slot: 1,
                source: Source::Table(At::Slot(1)),
                len: 4,
                chunk: if away { 90 } else { 12 },
                offset: 0,
            };
            let starts = [own(), other];
            assert!(s.verify(&mut c, &[word, 0, 1], Some(&[]), true, &slab, &starts));
            s.published(&starts, &slab);
            (c.equal, c.exact, c.ready)
        };
        assert_eq!(record(1, 1, false, 5, 0, slab(), false), (0, 0, 0));
        assert_eq!(record(1, 1, false, 5, 0, slab(), false), (1, 1, 1));
        assert_eq!(record(2, 1, false, 5, 0, slab(), false), (2, 1, 1));
        assert_eq!(record(2, 2, false, 5, 0, slab(), false), (3, 1, 1));
        assert_eq!(record(2, 2, true, 5, 0, slab(), false), (4, 1, 1));
        assert_eq!(record(2, 2, true, 5, 2, slab(), false), (4, 1, 1));
        assert_eq!(record(2, 2, true, 6, 2, slab(), false), (4, 1, 1));
        assert_eq!(record(2, 2, true, 6, 2, slab(), true), (5, 2, 1));
        assert_eq!(
            record(
                2,
                2,
                true,
                6,
                2,
                TableSlab {
                    base_offset: 128,
                    ..slab()
                },
                false
            ),
            (6, 3, 1)
        );
    }

    #[test]
    fn multi_table_writes_can_match_but_are_not_short_keys() {
        let mut s = Sample::default();
        let mut c = Packing::default();
        for i in 0..4 {
            s.begin(false);
            for k in 0..2 {
                table(&mut s, clean(), k * 32, 0);
            }
            assert!(s.verify(&mut c, &[0; 6], Some(&[]), true, &slab(), &[]));
            if i != 1 {
                s.published(&[own()], &slab());
            }
        }
        assert_eq!((c.equal, c.exact, c.short, c.ready), (2, 2, 0, 0));
        assert_eq!((c.skipped_words, c.exact_words), (24, 12));
    }
}
