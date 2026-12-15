//! Invariant slot lookups and float expressions in six lighting programs.
//! Run after the shape-dependent rewrites. Only a loop header can donate
//! instructions, and only its unconditional preheader can receive them.

use super::{
    Bin, Cast, Const, FixedFuncs, Module, Op, SLOT_TABLES, Term, TypeDef, V, for_each_operand,
};
use crate::emit::shader::{TABLE_SLOT_MASK, view_heap_limit};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Site {
    Slot(u32),
    Gather,
    Filter,
    Spatial,
}

struct Move {
    header: usize,
    pre: usize,
    ids: Vec<u32>,
    site: Site,
}

impl Module {
    pub(in crate::emit) fn hoist_light_loops(&mut self, hash: u64) {
        use Site::*;
        let expected = match hash {
            0x2fe0_7814_6e70_45ff | 0x5a51_983c_7d66_607b => [Slot(384), Slot(2016)].repeat(6),
            0x2bf9_1065_944b_cff4 => [Slot(1120), Slot(4192)].repeat(4),
            0xbc6c_a78d_5425_c179 => vec![Gather],
            0xc7fe_ccae_4e01_e454 => vec![Gather, Filter],
            0x6338_1c32_50b2_87fa => vec![Spatial],
            _ => return,
        };
        self.move_light_sites(expected, view_heap_limit());
    }

    fn move_light_sites(&mut self, mut expected: Vec<Site>, limit: u32) -> bool {
        let slots = matches!(expected.first(), Some(Site::Slot(_)));
        if expected.is_empty() || self.blocks.len() < 2 || (slots && limit == 0) {
            return false;
        }
        let tree = self.dominator_tree();
        let mut parent = vec![usize::MAX; self.blocks.len()];
        let mut def = vec![usize::MAX; self.insts.len()];
        let mut uses = vec![0usize; if slots { self.insts.len() } else { 0 }];
        let mut count = |v| {
            if let V::Inst(i) = v {
                uses[i as usize] += 1;
            }
        };
        for &b in &tree.order {
            for &child in &tree.children[b] {
                parent[child] = b;
            }
            let block = &self.blocks[b];
            for &i in block.phis.iter().chain(&block.body) {
                def[i as usize] = b;
                if slots {
                    for_each_operand(&self.insts[i as usize].op, &mut count);
                }
            }
            if slots && let Some(Term::CondBr(v, _, _)) = block.term {
                count(v);
            }
        }
        let dominates = |a: usize, mut b: usize| {
            while b != usize::MAX && b != a {
                b = parent[b];
            }
            b != usize::MAX
        };
        let effects = self.effects();
        let fixed = slots.then(|| self.fixed_funcs());
        let mut moves = Vec::new();
        let mut seen = vec![false; self.blocks.len()];
        let mut todo = Vec::new();
        for &h in &tree.order {
            let &[p, q] = tree.preds[h].as_slice() else {
                continue;
            };
            let pre = parent[h];
            let latch = if p == pre {
                q
            } else if q == pre {
                p
            } else {
                continue;
            };
            if !dominates(h, latch)
                || !matches!(self.blocks[pre].term, Some(Term::Br(to)) if to == h)
            {
                continue;
            }

            // Reject the whole natural loop on writes, barriers, discard or
            // an extra entry. Wave operations stay in place.
            seen.fill(false);
            todo.push(latch);
            let mut reject = false;
            while let Some(b) = todo.pop() {
                if std::mem::replace(&mut seen[b], true) {
                    continue;
                }
                if !dominates(h, b)
                    || self.blocks[b]
                        .body
                        .iter()
                        .any(|&i| self.has_effect(&effects, i))
                {
                    reject = true;
                    todo.clear();
                    break;
                }
                if b != h {
                    todo.extend_from_slice(&tree.preds[b]);
                }
            }
            if reject {
                continue;
            }
            let available = |v: V| match v {
                V::Inst(i) => dominates(def[i as usize], pre),
                V::Const(k) => !matches!(self.consts[k as usize].1, Const::Undef),
                _ => false,
            };
            let ids = &self.blocks[h].body;
            if let Some(ff) = &fixed {
                let start = moves.len();
                for seq in ids.windows(8) {
                    if let Some(offset) = self.light_slot(seq, ff, &uses, limit, &available) {
                        // Each recognised loop has exactly one such lookup.
                        if moves.len() != start {
                            return false;
                        }
                        moves.push(Move {
                            pre,
                            header: h,
                            ids: seq.to_vec(),
                            site: Site::Slot(offset),
                        });
                    }
                }
            } else {
                let mut selected = Vec::new();
                for &i in ids {
                    let inst = &self.insts[i as usize];
                    let Op::Bin(Bin::Sub | Bin::Mul, x, y) = inst.op else {
                        continue;
                    };
                    let ready =
                        |v| available(v) || matches!(v, V::Inst(k) if selected.contains(&k));
                    if matches!(self.types[inst.ty.0 as usize], TypeDef::Float)
                        && ready(x)
                        && ready(y)
                    {
                        selected.push(i);
                    }
                }
                if selected.is_empty() {
                    continue;
                }
                let Some(site) = self.light_math(&selected) else {
                    return false;
                };
                moves.push(Move {
                    pre,
                    header: h,
                    ids: selected,
                    site,
                });
            }
        }

        // All or nothing. No new block, operand change or speculative read.
        let mut found: Vec<_> = moves.iter().map(|m| m.site).collect();
        found.sort_unstable();
        expected.sort_unstable();
        if found != expected {
            return false;
        }
        for m in moves {
            self.blocks[m.header].body.retain(|i| !m.ids.contains(i));
            self.blocks[m.pre].body.extend(m.ids);
        }
        true
    }

    // t252 is a snapshot in list scratch. Only move the lookup of the
    // clamped index. The descriptor and the scene data stay in the loop.
    fn light_slot(
        &self,
        ids: &[u32],
        ff: &FixedFuncs,
        uses: &[usize],
        limit: u32,
        available: &impl Fn(V) -> bool,
    ) -> Option<u32> {
        let &[base, shr, addr, load, extract, word, slot, clamp] = ids else {
            return None;
        };
        if ids[..7].iter().any(|&i| uses[i as usize] != 1)
            || ids[..3]
                .iter()
                .any(|&i| self.int_bits(self.insts[i as usize].ty) != Some(32))
            || self.host_table_slot(V::Inst(word)) != Some(SLOT_TABLES)
        {
            return None;
        }
        let op = |i: u32| &self.insts[i as usize].op;
        let Op::Bin(Bin::Add, input, offset) = *op(base) else {
            return None;
        };
        let (32, off) = self.int_k(offset)? else {
            return None;
        };
        let Op::Bin(Bin::LShr, V::Inst(a), five) = *op(shr) else {
            return None;
        };
        let Op::Bin(Bin::Shl, V::Inst(b), two) = *op(addr) else {
            return None;
        };
        if !available(input)
            || a != base
            || b != shr
            || self.int_k(five) != Some((32, 5))
            || self.int_k(two) != Some((32, 2))
        {
            return None;
        }
        let Op::Call(_, args) = op(load) else {
            return None;
        };
        let &[
            opcode,
            handle,
            V::Inst(byte),
            V::Const(element),
            mask,
            align,
        ] = args.as_slice()
        else {
            return None;
        };
        if byte != addr
            || !available(handle)
            || self.int_k(opcode) != Some((32, 139))
            || !matches!(self.consts[element as usize].1, Const::Undef)
            || self.int_k(mask) != Some((8, 1))
            || self.int_k(align) != Some((32, 4))
            || !matches!(*op(extract), Op::Extract(V::Inst(x), 0) if x == load)
            || !matches!(*op(word), Op::Cast(Cast::Bitcast, V::Inst(x)) if x == extract)
            || !self.fixed_read(load, false, ff)
        {
            return None;
        }
        let Op::Bin(Bin::And, V::Inst(w), bits) = *op(slot) else {
            return None;
        };
        let Op::Call(f, args) = op(clamp) else {
            return None;
        };
        let &[umin, V::Inst(s), bound] = args.as_slice() else {
            return None;
        };
        (w == word
            && self.int_k(bits) == Some((32, u64::from(TABLE_SLOT_MASK)))
            && self.funcs[*f as usize].name == "dx.op.binary.i32"
            && s == slot
            && self.int_k(umin) == Some((32, 40))
            && self.int_k(bound) == Some((32, u64::from(limit))))
        .then_some(off as u32)
    }

    fn light_math(&self, ids: &[u32]) -> Option<Site> {
        let op = |i: u32| &self.insts[i as usize].op;
        let scale = |v: V, factor: f32| {
            let V::Const(i) = v else { return false };
            matches!(self.consts[i as usize].1, Const::Float(k) if k == factor.to_bits())
        };
        match *ids {
            [a, b, c]
                if matches!(op(a), Op::Bin(Bin::Sub, ..))
                    && matches!(op(b), Op::Bin(Bin::Sub, ..))
                    && matches!(*op(c), Op::Bin(Bin::Mul, k, V::Inst(i)) if i == a && scale(k, 0.25)) =>
            {
                Some(Site::Gather)
            }
            [a, b, c, d]
                if matches!(op(a), Op::Bin(Bin::Sub, ..))
                    && matches!(*op(b), Op::Bin(Bin::Mul, V::Inst(i), _) if i == a)
                    && [c, d]
                        .into_iter()
                        .all(|j| matches!(*op(j), Op::Bin(Bin::Mul, _, V::Inst(i)) if i == b)) =>
            {
                Some(Site::Filter)
            }
            [a, b]
                if matches!(*op(a), Op::Bin(Bin::Mul, k, _) if scale(k, 0.5))
                    && matches!(*op(b), Op::Bin(Bin::Mul, _, V::Inst(i)) if i == a) =>
            {
                Some(Site::Spatial)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::{bitcode::Attr, shader::Shader};

    const LIMIT: u32 = 0x1ffff;
    const GATHER: u64 = 0xbc6c_a78d_5425_c179;

    fn slot_loop(slot: u8, uav: bool) -> (Module, usize, usize) {
        let mut s = Shader::new(false);
        let pre = s.entry;
        let h = s.m.new_block();
        let exit = s.m.new_block();
        let handle = if uav {
            s.root_uav_handle(slot)
        } else {
            s.root_srv_handle(slot)
        };
        let base = s.m.i32(32);
        let off = s.m.i32(384);
        let five = s.m.i32(5);
        let two = s.m.i32(2);
        let addr = s.m.bin(h, Bin::Add, base, off);
        let addr = s.m.bin(h, Bin::LShr, addr, five);
        let addr = s.m.bin(h, Bin::Shl, addr, two);
        // Build the post-fold form without the redundant pre-fold address clamp.
        let i8t = s.m.int(8);
        let t = s.t.i32;
        let ty = s.m.func_ty(s.t.res_ret, vec![t, s.t.handle, t, t, i8t, t]);
        let raw =
            s.m.function("dx.op.rawBufferLoad.f32", ty, Some(Attr::ReadOnly), false);
        let args = vec![
            s.m.i32(139),
            handle,
            addr,
            s.m.undef(t),
            s.m.i8(1),
            s.m.i32(4),
        ];
        let value = s.m.call(h, raw, args);
        let value = s.m.extract(h, value, 0);
        let value = s.m.cast(h, Cast::Bitcast, value, t);
        let mask = s.m.i32(TABLE_SLOT_MASK);
        let word = s.m.bin(h, Bin::And, value, mask);
        let limit = s.m.i32(LIMIT);
        let index = s.op(h, "binary.i32", Attr::ReadNone, t, 40, &[word, limit]);
        let done = s.m.cmp(h, super::super::pred::EQ, index, limit);
        s.m.terminate(pre, Term::Br(h));
        s.m.terminate(h, Term::CondBr(done, exit, h));
        s.m.terminate(exit, Term::Ret);
        (s.m, pre, h)
    }

    #[test]
    fn only_the_checked_table_word_moves_and_the_user_stays_inside() {
        let (mut m, pre, h) = slot_loop(SLOT_TABLES, false);
        let before = m.blocks[h].body.clone();
        let n = m.blocks[pre].body.len();
        assert!(m.move_light_sites(vec![Site::Slot(384)], LIMIT));
        assert_eq!(&m.blocks[pre].body[n..], &before[..8]);
        assert_eq!(m.blocks[h].body, before[8..]);
        assert!(!m.move_light_sites(vec![Site::Slot(384)], LIMIT));
    }

    #[test]
    fn wrong_binding_limit_or_incomplete_program_preserves_the_original() {
        for (slot, uav, limit) in [
            (SLOT_TABLES, true, LIMIT),
            (SLOT_TABLES - 1, false, LIMIT),
            (SLOT_TABLES, false, LIMIT + 1),
            (SLOT_TABLES, false, 0),
        ] {
            let (mut m, _, h) = slot_loop(slot, uav);
            let before = m.blocks[h].body.clone();
            assert!(!m.move_light_sites(vec![Site::Slot(384)], limit));
            assert_eq!(m.blocks[h].body, before);
        }
        let (mut m, pre, h) = slot_loop(SLOT_TABLES, false);
        let before = (m.blocks[pre].body.clone(), m.blocks[h].body.clone());
        assert!(!m.move_light_sites(vec![Site::Slot(384), Site::Slot(2016)], LIMIT));
        assert_eq!(
            (m.blocks[pre].body.clone(), m.blocks[h].body.clone()),
            before
        );
        let yes = m.bool(true);
        m.blocks[pre].term = Some(Term::CondBr(yes, h, h + 1));
        assert!(!m.move_light_sites(vec![Site::Slot(384)], LIMIT));
    }

    #[test]
    fn same_register_in_a_different_space_is_not_the_snapshot() {
        let (mut m, pre, _) = slot_loop(SLOT_TABLES, false);
        let id = m.blocks[pre].body[0];
        let Op::Call(_, args) = &m.insts[id as usize].op else {
            unreachable!()
        };
        let V::Const(binding) = args[1] else {
            unreachable!()
        };
        let V::Const(other) = m.i32(super::super::ROOT_CBV_SPACE + 1) else {
            unreachable!()
        };
        let Const::Aggregate(fields) = &mut m.consts[binding as usize].1 else {
            unreachable!()
        };
        fields[2] = other;
        assert!(!m.move_light_sites(vec![Site::Slot(384)], LIMIT));
    }

    #[test]
    fn loop_carried_or_shared_address_and_writes_prevent_motion() {
        for case in 0..5 {
            let (mut m, pre, h) = slot_loop(SLOT_TABLES, false);
            let addr = m.blocks[h].body[0];
            let t = m.int(32);
            let zero = m.i32(0);
            match case {
                0 => {
                    let phi = m.phi(h, t);
                    m.set_phi(phi, vec![(zero, pre), (V::Inst(addr), h)]);
                    let Op::Bin(_, ref mut v, _) = m.insts[addr as usize].op else {
                        unreachable!()
                    };
                    *v = phi;
                }
                1 => {
                    m.bin(h, Bin::Add, V::Inst(addr), zero);
                }
                2 => {
                    let ptr = m.global("group", t, 3);
                    m.store(h, ptr, zero);
                }
                _ => {
                    let ty = m.func_ty(t, vec![t]);
                    let name = if case == 3 {
                        "dx.op.barrier"
                    } else {
                        "dx.op.discard"
                    };
                    let barrier = m.function(name, ty, Some(Attr::NoDuplicate), false);
                    m.call(h, barrier, vec![zero]);
                }
            }
            assert!(!m.move_light_sites(vec![Site::Slot(384)], LIMIT));
        }
    }

    #[test]
    fn gather_keeps_float_order_and_requires_the_entire_key_and_shape() {
        let mut s = Shader::new(false);
        let h = s.m.new_block();
        let exit = s.m.new_block();
        let one = s.m.f32(1.0f32.to_bits());
        let quarter = s.m.f32(0.25f32.to_bits());
        let diff = s.m.bin(h, Bin::Sub, one, quarter);
        s.m.bin(h, Bin::Sub, quarter, one);
        s.m.bin(h, Bin::Mul, quarter, diff);
        let divide = s.m.bin(h, Bin::SDiv, one, diff);
        let yes = s.m.bool(true);
        s.m.terminate(s.entry, Term::Br(h));
        s.m.terminate(h, Term::CondBr(yes, h, exit));
        s.m.terminate(exit, Term::Ret);
        let ids = s.m.blocks[h].body.clone();
        s.m.hoist_light_loops(GATHER ^ 1);
        assert_eq!(s.m.blocks[h].body, ids);
        s.m.hoist_light_loops(0xc7fe_ccae_4e01_e454);
        assert_eq!(s.m.blocks[h].body, ids);
        s.m.hoist_light_loops(GATHER);
        assert!(s.m.blocks[s.entry].body.ends_with(&ids[..3]));
        assert_eq!(s.m.blocks[h].body.len(), 1);
        assert_eq!(V::Inst(s.m.blocks[h].body[0]), divide);
    }
}
