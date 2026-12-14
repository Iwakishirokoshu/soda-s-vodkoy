//! Fixed, read-only SRV tables. Use the same resolved heap slots as
//! list-based handles. The selection only affects the binding ABI.
use super::super::{MAX_RAW_SLOTS, MAX_TYPED_SLOTS, SLOT_RAW_BASE, SLOT_TYPED_BASE, TableSrv};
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
            let shape = match &inst.fields {
                Fields::Smem { .. } if name.starts_with("s_buffer_load_dword") => 11,
                Fields::Buffer {
                    format,
                    lds: false,
                    tfe: false,
                    ..
                } if name.starts_with("buffer_load_")
                    || name.starts_with("tbuffer_load_format_") =>
                {
                    if name.contains("_format_") && format.is_none() {
                        10
                    } else {
                        11
                    }
                }
                Fields::Image {
                    dim,
                    tfe: false,
                    lwe: false,
                    ..
                } if !name.starts_with("image_store") && !name.starts_with("image_atomic") => {
                    match dim {
                        0 => 1,
                        1 => 2,
                        2 => 4,
                        3 => 5,
                        4 => 6,
                        5 => 7,
                        _ => 0,
                    }
                }
                _ => 0,
            };
            let (kind, score) = stats.entry(key).or_insert((shape, 0u64));
            if *kind != shape {
                *kind = 0;
            }
            *score += (if shape == 11 { 2 } else { 1 }) * 8u64.pow(depth[b].min(3));
        }
        let mut order: Vec<_> = stats.into_iter().collect();
        order.sort_unstable_by_key(|&(key, (_, score))| (std::cmp::Reverse(score), key));
        let (mut raw, mut typed) = (MAX_RAW_SLOTS, MAX_TYPED_SLOTS);
        for (key, (shape, _)) in order {
            if self.selected.len() == self.direct.table_limit {
                break;
            }
            let left = if shape == 11 { &mut raw } else { &mut typed };
            if shape != 0 && *left > 0 {
                *left -= 1;
                self.selected.insert(key, shape);
            }
        }
    }

    pub(super) fn typed_table(&mut self, src: &Source, props: (u32, u32)) -> Option<V> {
        if self.selected.is_empty() || !matches!(props, (1 | 2 | 4 | 5 | 6 | 7 | 10, 0x409 | 0x405))
        {
            return None;
        }
        let key @ (slot, entry) = self.srv_place(src, self.used_kind(src))?;
        let shape = props.0 as u8;
        if self.selected.get(&key) != Some(&shape) {
            return None;
        }
        let uint = props.1 == 0x405;
        if let Some(t) = self.s.table_srvs.iter().find(|t| (t.slot, t.entry) == key) {
            // Different interpretations of one slot keep the original handle.
            if t.shape != shape || t.uint != uint {
                return None;
            }
            return Some(self.s.bound_srv(t.register, props));
        }
        let k = self.s.table_srvs.len() - self.raw_tables.len();
        if k >= usize::from(MAX_TYPED_SLOTS) {
            return None;
        }
        let register = SLOT_TYPED_BASE + k as u8;
        self.note_slot(src);
        self.s.table_srvs.push(TableSrv {
            register,
            slot,
            entry,
            shape,
            uint,
        });
        Some(self.s.bound_srv(register, props))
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
        if self.selected.get(&key) != Some(&11) {
            return None;
        }
        if let Some(&(_, pair)) = self.raw_tables.iter().find(|r| r.0 == key) {
            return Some(pair);
        }
        let k = self.raw_tables.len();
        if k >= usize::from(MAX_RAW_SLOTS) {
            return None;
        }
        // Request a real view even for bytes embedded in the heap. Its aligned
        // base absorbs the full offset, only the low two DWORD bits remain.
        self.note_slot(src);
        let register = SLOT_RAW_BASE + k as u8;
        self.s.table_srvs.push(TableSrv {
            register,
            slot,
            entry,
            shape: 11,
            uint: false,
        });
        let h = self.s.root_srv_handle(register);
        let packed = self.host_word(RootType::Other(super::super::USER_RAW_BIAS), 0, 0);
        let shift = self.s.m.i32(2 * k as u32);
        let value = self.s.m.bin(self.s.entry, Bin::LShr, packed, shift);
        let mask = self.s.m.i32(3);
        let low = self.s.m.bin(self.s.entry, Bin::And, value, mask);
        let two = self.s.m.i32(2);
        let bias = self.s.m.bin(self.s.entry, Bin::Shl, low, two);
        self.raw_tables.push((key, (h, bias)));
        Some((h, bias))
    }
}
