//! The stage's own tables form one upload. Only omit shift packing for
//! complete tables whose words are known to have zero alignment shifts.
use super::{Built, Placed, Source, TableSlab, Viewed, write_table_words};
use crate::submit_trace::probe::{Packing, Segments};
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

// Coalesce contiguous clean pieces, even if a resident table sits
// between them in the binding order. Only Own consumes words here.
#[inline]
fn runs(starts: &[Placed]) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut pieces = starts
        .iter()
        .filter_map(|p| match p.source {
            Source::Own(at) if p.plain => Some(at..at + p.len),
            _ => None,
        })
        .peekable();
    std::iter::from_fn(move || {
        let mut run = pieces.next()?;
        while let Some(next) = pieces.next_if(|next| run.end == next.start) {
            run.end = next.end;
        }
        Some(run)
    })
}

pub(super) const MIN_WORDS: usize = 32;

/// Write the same combined allocation in order. Short clean runs stay
/// in the surrounding packed range. No write targets a previous allocation.
///
/// # Safety
/// As for write_table_words: dst has raw.len() writable, disjoint words.
/// starts describes the current raw data in ascending Own order.
#[inline]
pub(super) unsafe fn write_mixed(
    dst: *mut u32,
    raw: &[u32],
    shifts: &[AtomicU8],
    starts: &[Placed],
) {
    let mut at = 0;
    for run in runs(starts).filter(|r| r.len() >= MIN_WORDS) {
        let packed = &raw[at..run.start];
        let plain = &raw[run.clone()];
        // SAFETY: both slices are in bounds and use matching offsets
        // in the disjoint output. The two ranges touch but never overlap.
        unsafe {
            if !packed.is_empty() {
                write_table_words(dst.add(at), packed, Some(shifts), true);
            }
            std::ptr::copy_nonoverlapping(plain.as_ptr(), dst.add(run.start), plain.len());
        }
        at = run.end;
    }
    if at < raw.len() {
        // SAFETY: this is the remaining disjoint suffix.
        unsafe { write_table_words(dst.add(at), &raw[at..], Some(shifts), true) };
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
    segmented: Vec<u32>,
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

    /// Compare a proposed split with a complete packed CPU write before
    /// selecting the upload path. Mixed spans never seed the reuse probe.
    pub(super) fn verify_mixed(
        &mut self,
        counts: &mut Segments,
        raw: &[u32],
        shifts: &[AtomicU8],
        starts: &[Placed],
        clean_words: usize,
    ) -> bool {
        counts.mixed += 1;
        counts.mixed_words += raw.len() as u32;
        counts.clean_parts += starts.iter().filter(|p| p.plain).count() as u32;
        counts.clean_words += clean_words as u32;
        let (mut spans, mut words, mut reads) = (0, 0, 0);
        for run in runs(starts) {
            let n = run.len() as u32;
            counts.runs += 1;
            let (freq, size) = match n {
                0..16 => (&mut counts.sub16, &mut counts.sub16_words),
                16..32 => (&mut counts.n16, &mut counts.w16),
                32..64 => (&mut counts.n32, &mut counts.w32),
                64..128 => (&mut counts.n64, &mut counts.w64),
                _ => (&mut counts.n128, &mut counts.w128),
            };
            *freq += 1;
            *size += n;
            if run.len() >= MIN_WORDS {
                spans += 1;
                words += n;
                reads += raw[run]
                    .iter()
                    .filter(|&&w| {
                        w & larp_shader::emit::BYTES_IN_HEAP == 0 && (w as usize) < shifts.len()
                    })
                    .count() as u32;
            }
        }
        counts.attempted += u32::from(clean_words >= MIN_WORDS);
        if words == 0 {
            return false;
        }
        counts.verified += 1;
        self.words.resize(raw.len(), 0);
        self.segmented.resize(raw.len(), 0);
        // SAFETY: two disjoint CPU buffers sized for the complete span.
        unsafe {
            write_table_words(self.words.as_mut_ptr(), raw, Some(shifts), true);
            write_mixed(self.segmented.as_mut_ptr(), raw, shifts, starts);
        }
        if self.words != self.segmented {
            counts.mismatch += 1;
            return false;
        }
        counts.saved_spans += 1;
        counts.saved_runs += spans;
        counts.saved_words += words;
        counts.saved_reads += reads;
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
            plain: true,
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
    fn a_single_rejection_disables_whole_span_copy_in_either_order() {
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
                plain: false,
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

    fn piece(at: usize, len: usize, plain: bool) -> Placed {
        Placed {
            source: Source::Own(at),
            len,
            plain,
            ..own()
        }
    }

    #[test]
    fn only_own_words_define_adjacency_and_the_threshold_applies_after_merging() {
        let starts = [
            piece(0, 7, false),
            piece(7, 15, true),
            Placed {
                source: Source::Table(At::Slot(1)),
                len: 150,
                plain: false,
                ..own()
            },
            piece(22, 17, true),
            piece(39, 3, false),
            piece(42, 31, true),
        ];
        assert_eq!(runs(&starts).collect::<Vec<_>>(), [7..39, 42..73]);
        let mut s = Sample::default();
        let mut c = Segments::default();
        let mut raw = [0; 73];
        raw[6] = 1;
        raw[7] = larp_shader::emit::BYTES_IN_HEAP | 1;
        raw[8] = u32::MAX >> 3; // no shift entry
        raw[39] = 2;
        let shifts = [AtomicU8::new(0), AtomicU8::new(4), AtomicU8::new(12)];
        assert!(s.verify_mixed(&mut c, &raw, &shifts, &starts, 63));
        assert_eq!(
            (c.clean_parts, c.runs, c.n16, c.n32, c.clean_words),
            (3, 2, 1, 1, 63)
        );
        assert_eq!((c.saved_words, c.saved_runs, c.saved_reads), (32, 1, 30));
        assert_eq!(s.segmented[6], 1 | (4 << 27));
        assert_eq!(s.segmented[39], 2 | (12 << 27));
        assert_eq!(s.segmented[7], raw[7]);
    }

    #[test]
    fn separate_short_runs_stay_packed_and_count_no_savings() {
        let starts = [piece(0, 18, true), piece(18, 1, false), piece(19, 18, true)];
        let mut raw = [0; 37];
        raw[18] = 1;
        let shifts = [AtomicU8::new(0), AtomicU8::new(8)];
        let mut s = Sample::default();
        let mut c = Segments::default();
        assert!(!s.verify_mixed(&mut c, &raw, &shifts, &starts, 36));
        assert_eq!(
            (c.attempted, c.verified, c.saved_words, c.w16),
            (1, 0, 0, 36)
        );
        let mut dst = [u32::MAX; 37];
        unsafe { write_mixed(dst.as_mut_ptr(), &raw, &shifts, &starts) };
        raw[18] |= 8 << 27;
        assert_eq!(dst, raw);
    }

    #[test]
    fn incorrect_clean_certificate_for_one_segment_falls_back_before_upload() {
        let mut s = Sample::default();
        let mut c = Segments::default();
        let mut raw = [0; 68];
        raw[32] = 1;
        raw[40] = 1;
        let starts = [piece(0, 32, true), piece(32, 4, false), piece(36, 32, true)];
        let shifts = [AtomicU8::new(0), AtomicU8::new(4)];
        assert!(!s.verify_mixed(&mut c, &raw, &shifts, &starts, 64));
        assert_eq!(
            (c.verified, c.mismatch, c.saved_runs, c.saved_words),
            (1, 1, 0, 0)
        );
        assert_ne!(s.words[40], s.segmented[40]);
        raw[40] = 0;
        assert!(s.verify_mixed(&mut c, &raw, &shifts, &starts, 64));
        assert_eq!(
            (c.verified, c.mismatch, c.saved_runs, c.saved_words),
            (2, 1, 2, 64)
        );
    }

    #[test]
    fn segmented_writer_matches_full_packing_across_boundaries_and_preserves_guards() {
        let shifts = [
            AtomicU8::new(0),
            AtomicU8::new(4),
            AtomicU8::new(8),
            AtomicU8::new(12),
        ];
        let sizes = [1, 8, 15, 16, 31, 32, 33, 63, 64, 127, 128, 173];
        let mut value = 9u32;
        let mut next = || {
            value = value.wrapping_mul(1664525).wrapping_add(1013904223);
            value >> 8
        };
        for _ in 0..4096 {
            let mut raw = Vec::new();
            let mut starts = Vec::new();
            for _ in 0..1 + next() % 8 {
                let plain = next() % 2 == 0;
                let len = sizes[next() as usize % sizes.len()];
                starts.push(piece(raw.len(), len, plain));
                for _ in 0..len {
                    let x = next();
                    let word = match x % 7 {
                        0 => larp_shader::emit::BYTES_IN_HEAP | x,
                        1 => 1234567,
                        _ if plain => 0,
                        _ => x % 4,
                    };
                    raw.push(word);
                }
            }
            let mut reference = vec![0; raw.len()];
            let mut got = vec![u32::MAX; raw.len() + 2];
            unsafe {
                write_table_words(reference.as_mut_ptr(), &raw, Some(&shifts), true);
                write_mixed(got.as_mut_ptr().add(1), &raw, &shifts, &starts);
            }
            assert_eq!(got[0], u32::MAX);
            assert_eq!(got[raw.len() + 1], u32::MAX);
            assert_eq!(reference, got[1..raw.len() + 1]);
        }
    }
}
