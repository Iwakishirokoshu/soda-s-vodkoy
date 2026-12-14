//! Fixed, read-only raw SRV tables. Use the same resolved heap slots as
//! list-based handles. The selection only affects the binding ABI.
use super::super::{MAX_RAW_SLOTS, SLOT_RAW_BASE, TableSrv};
use super::*;

/// Count natural loops, merging back edges to the same header. Use the
/// translation's RPO and only visit reachable blocks (VODKA 0.7.2 heuristic).
fn depths(blocks: &[crate::ir::Block], order: &[usize], index: &[usize]) -> Vec<u32> {
    let mut depth = vec![0; blocks.len()];
    let mut bodies = BTreeMap::<usize, HashSet<usize>>::new();
    let idom = crate::ir::idoms(blocks, order, index);
    for &b in order {
        for header in blocks[b].exit.successors() {
            if index[header] > index[b] {
                continue;
            }
            let mut x = b;
            while x != header && idom[x] != usize::MAX && index[idom[x]] < index[x] {
                x = idom[x];
            }
            if x != header {
                continue;
            }
            let body = bodies.entry(header).or_default();
            body.insert(header);
            let mut todo = vec![b];
            while let Some(x) = todo.pop() {
                if index[x] != usize::MAX && body.insert(x) {
                    todo.extend(blocks[x].preds.iter().copied());
                }
            }
        }
    }
    for body in bodies.values() {
        for &b in body {
            depth[b] += 1;
        }
    }
    depth
}

impl Lower<'_> {
    fn srv_place(&self, src: &Source, used: Option<&UsedResource>) -> Option<(u8, u32)> {
        let Source::Loaded { load, .. } = src else {
            return None;
        };
        let (slot, word) = self.table_place(src)?;
        let u = used?;
        let key = (slot, word / 8);
        (u.kind == ResourceType::Srv
            && u.root == RootType::Table
            && u.slot == slot
            && u.table_offset_dwords == word
            && word % 8 == 0
            && !self.x.res.waterfall.loads.contains(load)
            && !self.halves_only.contains(&(slot, word))
            && !self.direct.places.contains_key(&key))
        .then_some(key)
    }

    pub(super) fn select_tables(&mut self, order: &[usize]) {
        if self.direct.table_limit == 0 || self.descriptors.is_empty() || order.is_empty() {
            return;
        }
        let blocks = &self.x.p.blocks;
        let depth = depths(blocks, order, &self.rpo);
        let mut stats = BTreeMap::new();
        for (&((b, i), sampler), &src) in self.descriptors {
            if sampler {
                continue;
            }
            let used = self.used_kind(src);
            let Some(key) = self.srv_place(src, used) else {
                continue;
            };
            let inst = &blocks[b].insts[i];
            let name = inst.name();
            // Keep mixed interpretations on lists regardless of iteration order.
            // A typed format load reads a typed view unless the instruction
            // supplies the format and the lowering reads raw bytes.
            let raw = match &inst.fields {
                Fields::Smem { .. } => name.starts_with("s_buffer_load_dword"),
                Fields::Buffer {
                    format,
                    lds: false,
                    tfe: false,
                    ..
                } => {
                    (name.starts_with("buffer_load_") || name.starts_with("tbuffer_load_format_"))
                        && (!name.contains("_format_") || format.is_some())
                }
                _ => false,
            };
            let score = stats.entry(key).or_insert(Some(0u64));
            if !raw || !used.is_some_and(|u| u.dwords == 4) {
                *score = None;
            } else if let Some(n) = score {
                *n += 8u64.pow(depth[b].min(3));
            }
        }
        let mut ranked: Vec<_> = stats
            .into_iter()
            .filter_map(|(key, score)| Some((std::cmp::Reverse(score?), key)))
            .collect();
        ranked.sort_unstable();
        self.selected.extend(
            ranked
                .into_iter()
                .take(self.direct.table_limit)
                .map(|(_, key)| key),
        );
    }

    pub(super) fn raw_table(
        &mut self,
        src: &Source,
        used: Option<&UsedResource>,
    ) -> Option<(V, V)> {
        if self.selected.is_empty() || used?.dwords != 4 {
            return None;
        }
        let key @ (slot, entry) = self.srv_place(src, used)?;
        if !self.selected.contains(&key) {
            return None;
        }
        if let Some(&(_, pair)) = self.raw_tables.iter().find(|r| r.0 == key) {
            return Some(pair);
        }
        let k = self.raw_tables.len();
        if k >= usize::from(MAX_RAW_SLOTS) {
            return None;
        }
        let register = SLOT_RAW_BASE + k as u8;
        self.s.table_srvs.push(TableSrv {
            register,
            slot,
            entry,
        });
        let h = self.s.root_srv_handle(register);
        // A singleton takes exactly one word either way. For multiple
        // views lower_program checks the final packed layout first.
        let full = self.direct.full_bias.is_some() || self.selected.len() == 1;
        #[cfg(test)]
        let full = full && !FORCE_PACKED.get();
        let bias = if full {
            // Accept the heap marker. Other uses of this entry still record
            // their own slot requirements (including dynamically indexed ones).
            let root = RootType::Other(super::super::USER_RAW_FULL);
            let rows = match self.direct.full_bias {
                Some(BiasLayout::Rows(indices)) => Some(indices),
                _ => None,
            };
            let offset = if let Some(index) = rows.and_then(|indices| indices.get(k).copied()) {
                // BiasLayout::preserves verifies the completed trial before use.
                self.user_reads.entry(index).or_insert(UserData { index, root, slot: k as u8, dword: 0 });
                self.user_at(index)
            } else {
                self.host_word(root, k as u8, 0)
            };
            const _: () = assert!(super::super::CONSTANTS_REACH < 1 << 31);
            if rows.is_some() || super::super::by_hash::bound_meshlet_bias() {
                // raw_table_view supplies 0/4/8/12 or a 16-byte aligned
                // offset into HostHeap::heap_view, capped at CONSTANTS_REACH.
                // Expose that bound to max_u32_bound before adding load offsets.
                let end = self.s.m.i32(super::super::CONSTANTS_REACH as u32);
                self.s.op(self.s.entry, "binary.i32", Attr::ReadNone, self.s.t.i32, 40, &[offset, end])
            } else {
                let mask = self.s.m.i32(0x7fff_fffc);
                self.s.m.bin(self.s.entry, Bin::And, offset, mask)
            }
        } else {
            // A real descriptor absorbs the aligned part of the offset.
            self.note_slot(src);
            let packed = self.host_word(RootType::Other(super::super::USER_RAW_BIAS), 0, 0);
            let shift = self.s.m.i32(2 * k as u32);
            let value = self.s.m.bin(self.s.entry, Bin::LShr, packed, shift);
            let mask = self.s.m.i32(3);
            let low = self.s.m.bin(self.s.entry, Bin::And, value, mask);
            let two = self.s.m.i32(2);
            self.s.m.bin(self.s.entry, Bin::Shl, low, two)
        };
        self.raw_tables.push((key, (h, bias)));
        Some((h, bias))
    }
}
