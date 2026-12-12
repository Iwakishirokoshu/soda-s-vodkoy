//! Pack a disjoint set of heap destinations in one run. Source order is
//! first appearance, with original copy order within each source.
use super::ScatterEntry;
use std::mem::MaybeUninit;

type Batch = (bool, u64, u32, u32);

pub(super) fn entry(offset: u64, at: u64, len: u64) -> ScatterEntry {
    ScatterEntry {
        src_off: offset as u32,
        dst_off: at as u32,
        len_dw: (len >> 2) as u32,
        _pad: 0,
    }
}

pub(super) enum Batches {
    One(Batch),
    Many(Vec<Batch>),
}

impl Batches {
    pub(super) fn as_slice(&self) -> &[Batch] {
        match self {
            Self::One(batch) => std::slice::from_ref(batch),
            Self::Many(batches) => batches,
        }
    }
}

/// The caller checks the shader bounds on the whole slice and on each
/// copy before acquiring the upload buffer. Each copy fits in one entry.
pub(super) fn pack<T>(
    copies: &[T],
    single_source: bool,
    out: &mut [MaybeUninit<ScatterEntry>],
    source: impl Fn(&T) -> usize,
    gpu_address: impl Fn(&T) -> u64,
    entry: impl Fn(&T) -> ScatterEntry,
) -> Batches {
    assert_eq!(copies.len(), out.len());
    if single_source {
        let address = gpu_address(&copies[0]);
        for (slot, c) in out.iter_mut().zip(copies) {
            slot.write(entry(c));
        }
        return Batches::One((false, address, 0, copies.len() as u32));
    }

    let mut groups: Vec<(usize, Vec<&T>)> = Vec::new();
    for c in copies {
        let key = source(c);
        if let Some((_, group)) = groups.iter_mut().find(|(k, _)| *k == key) {
            group.push(c);
        } else {
            groups.push((key, vec![c]));
        }
    }
    let mut batches = Vec::with_capacity(groups.len());
    let mut start = 0;
    for (_, group) in groups {
        let address = gpu_address(group[0]);
        let count = group.len();
        for (slot, c) in out[start..start + count].iter_mut().zip(group) {
            slot.write(entry(c));
        }
        batches.push((false, address, start as u32, count as u32));
        start += count;
    }
    Batches::Many(batches)
}

#[cfg(test)]
mod tests {
    use super::super::{
        MIN_SCATTER_COPIES, SCATTER_MAX_BYTES, copy_runs_core, emit_scatter_sequence,
        partition_scatter_copies, split_heap_scatter,
    };
    use super::*;

    fn compare_split(prefix: usize, heap: &[(u64, u64)]) {
        let mut mask = partition_scatter_copies(heap);
        if mask.iter().filter(|&&b| b).count() < MIN_SCATTER_COPIES {
            mask.fill(false);
        }
        let keep = |&i: &usize| i < prefix || !mask[i - prefix];
        let ids = 0..prefix + heap.len();
        let mut dma: Vec<_> = ids.clone().collect();
        let small = split_heap_scatter(&mut dma, prefix, |&i| heap[i - prefix]);
        assert!(dma.into_iter().eq(ids.clone().filter(keep)));
        assert!(small.iter().copied().eq(ids.filter(|i| !keep(i))));
        if !small.is_empty() {
            let runs = copy_runs_core(small.len(), |i| {
                let (at, len) = heap[small[i] - prefix];
                (1, at, len)
            });
            assert_eq!(runs, [(0..small.len()).collect::<Vec<_>>()]);
        }
    }

    #[test]
    fn ordered_and_overlapping_batches_match_full_partition_and_one_run() {
        let mut v: Vec<_> = (0..160).map(|i| (i * 8192, SCATTER_MAX_BYTES)).collect();
        for n in [63, 64, 65, 160] {
            compare_split(0, &v[..n]);
            compare_split(3, &v[..n]);
        }
        for i in (0..160).step_by(2) {
            v[i].1 = 8192;
        }
        compare_split(3, &v);
        compare_split(0, &v[..127]);
        // Late overlaps with large and small destinations, after 64 candidates.
        v[151].0 -= 4;
        v[156].0 = v[155].0;
        v[156].1 = 4;
        compare_split(3, &v);
        v.reverse();
        compare_split(1, &v);
    }

    #[test]
    fn one_source_writes_exact_entries_and_chunks_dispatches() {
        let ids: Vec<_> = (0..65537u64).collect();
        let mut slots = vec![MaybeUninit::new(entry(0, 0, 0)); ids.len()];
        let batches = pack(
            &ids,
            true,
            &mut slots,
            |_| panic!("unexpected grouping"),
            |_| 77,
            |&i| entry(i * 16, i * 32, 12),
        );
        assert!(matches!(batches, Batches::One(_)));
        for (i, slot) in slots.into_iter().enumerate() {
            // SAFETY: all slots were initialized before packing.
            let e = unsafe { slot.assume_init() };
            assert_eq!(
                e,
                ScatterEntry {
                    src_off: i as u32 * 16,
                    dst_off: i as u32 * 32,
                    len_dw: 3,
                    _pad: 0
                }
            );
        }
        let mut calls = Vec::new();
        emit_scatter_sequence(
            batches.as_slice(),
            || {},
            || panic!("disjoint destinations"),
            |va, base, end, n| calls.push((va, base, end, n)),
            || {},
        );
        assert_eq!(calls, [(77, 0, 65537, 65535), (77, 65535, 65537, 2)]);
    }

    #[test]
    fn mixed_sources_are_stable_in_order_of_first_occurrence() {
        let ids = [3usize, 1, 3, 2, 1, 1];
        let copies: Vec<_> = ids.into_iter().enumerate().collect();
        let mut slots = [MaybeUninit::new(entry(0, 0, 0)); 6];
        let batches = pack(
            &copies,
            false,
            &mut slots,
            |c| c.1,
            |c| 100 * c.1 as u64,
            |c| entry(0, 4 * c.0 as u64, 4),
        );
        assert_eq!(
            batches.as_slice(),
            [(false, 300, 0, 2), (false, 100, 2, 3), (false, 200, 5, 1)]
        );
        // SAFETY: all slots were initialized before packing.
        let actual = slots.map(|slot| unsafe { slot.assume_init() });
        assert_eq!(actual, [0, 2, 1, 4, 5, 3].map(|i| entry(0, 4 * i, 4)));
    }
}
