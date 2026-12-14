//! Collapse the fixed-descriptor SampleLevel waterfall in known Wave32 mesh programs.
//!
//! Each round serves the lanes whose four words match the first active lane.
//! At least that lane leaves, so all lanes are served before the 256-round cap.
//! Here the sample already uses each lane's own invariant arguments. Keep
//! that sample once and let the normal optimiser prune the loop.

use super::{Bin, Cast, Module, Op, Term, V, for_each_operand, pred};

// Check the complete set of sites before changing any one program.
fn expected(hash: u64) -> usize {
    match hash {
        0xadc5_c689_b055_2cc2 | 0x89a6_2261_7919_c92a => 16,
        0xfe66_0f2d_6d57_de76 | 0x9037_76ba_469c_8bac => 10,
        0xff2a_fa5e_9a46_0ff0 | 0x910b_4be0_59bf_b28f | 0x93b7_1eca_ee34_1239 => 8,
        0x9b33_0a4c_15bc_3e97 | 0x321d_411b_20a3_5ef9 | 0xc0f0_db84_d228_f441 => 5,
        _ => 0,
    }
}

impl Module {
    pub(in crate::emit) fn fold_mesh_samples(&mut self, hash: u64) -> bool {
        let n = expected(hash);
        if n == 0 {
            return false;
        }
        let mut uses = vec![0usize; self.insts.len()];
        let mut count = |v| {
            if let V::Inst(i) = v {
                uses[i as usize] += 1;
            }
        };
        for block in &self.blocks {
            for &i in block.phis.iter().chain(&block.body) {
                for_each_operand(&self.insts[i as usize].op, &mut count);
            }
            if let Some(Term::CondBr(v, _, _)) = block.term {
                count(v);
            }
        }
        let sites: Vec<_> = (0..self.blocks.len())
            .filter_map(|b| self.mesh_sample_loop(b, &uses).map(|hit| (b, hit)))
            .collect();
        if sites.len() != n {
            return false;
        }
        let yes = self.bool(true);
        let no = self.bool(false);
        for (b, hit) in sites {
            // Take the sample for every lane and exit on the first round.
            // Let optimise() prune the back edge and repair the phis.
            for &i in &self.blocks[b].body {
                if let Op::Select(cond, _, _) = &mut self.insts[i as usize].op {
                    if *cond == V::Inst(hit) {
                        *cond = yes;
                    }
                }
            }
            if let Some(Term::CondBr(cond, _, _)) = &mut self.blocks[b].term {
                *cond = no;
            }
        }
        true
    }

    fn mesh_sample_loop(&self, b: usize, uses: &[usize]) -> Option<u32> {
        use V::Inst;
        let block = &self.blocks[b];
        let Term::CondBr(branch, again, exit) = block.term? else {
            return None;
        };
        let (&counter, colors) = block.phis.split_first()?;
        if again != b || exit == b || !(1..=3).contains(&colors.len()) {
            return None;
        }
        let op = |i: u32| &self.insts[i as usize].op;
        let refs = |i: u32| uses[i as usize];
        let and = |i: u32, x, y| matches!(*op(i), Op::Bin(Bin::And, a, c) if (a, c) == (x, y) || (a, c) == (y, x));
        let incoming = |id| {
            let Op::Phi(edges) = op(id) else { return None };
            let &[(init, from), (next, back)] = edges.as_slice() else {
                return None;
            };
            (from != b && back == b && refs(id) == 1).then_some((init, next))
        };

        // Four invariant words, their first-lane reads and exact comparisons.
        // Count uses across the entire program. This excludes escaping masks
        // and any path from a wave result or a phi to the sample arguments.
        let &[r0, r1, r2, r3, q0, q1, lo, q2, q3, hi, hit, ref rest @ ..] = block.body.as_slice()
        else {
            return None;
        };
        let comparisons = [q0, q1, q2, q3];
        for (r, q) in [r0, r1, r2, r3].into_iter().zip(comparisons) {
            let Op::Call(f, args) = op(r) else {
                return None;
            };
            let &[code, word] = args.as_slice() else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.waveReadLaneFirst.i32"
                || self.int_value(code) != Some(118)
                || refs(r) != 1
                || refs(q) != 1
                || !matches!(*op(q), Op::Cmp(pred::EQ, a, c) if a == Inst(r) && c == word)
            {
                return None;
            }
        }
        if !and(lo, Inst(q0), Inst(q1))
            || !and(hi, Inst(q2), Inst(q3))
            || !and(hit, Inst(lo), Inst(hi))
            || refs(lo) != 2
            || refs(hi) != 2
            || refs(hit) != colors.len()
        {
            return None;
        }

        // Continue iff !hit && ++counter < 256. The counter must start at zero.
        let &[ref middle @ .., invert, miss, inc, limit, go] = rest else {
            return None;
        };
        let (zero, next) = incoming(counter)?;
        if self.int_k(zero) != Some((32, 0))
            || next != Inst(inc)
            || !matches!(*op(invert), Op::Bin(Bin::Xor, a, k) if a == Inst(lo) && self.int_k(k) == Some((1, 1)))
            || !matches!(*op(miss), Op::Select(c, t, f) if c == Inst(hi) && t == Inst(invert) && self.int_k(f) == Some((1, 1)))
            || !matches!(*op(inc), Op::Bin(Bin::Add, a, k) if a == Inst(counter) && self.int_k(k) == Some((32, 1)))
            || !matches!(*op(limit), Op::Cmp(pred::IULT, a, k) if a == Inst(inc) && self.int_k(k) == Some((32, 256)))
            || !and(go, Inst(miss), Inst(limit))
            || branch != Inst(go)
            || refs(inc) != 2
            || [invert, miss, limit, go].into_iter().any(|i| refs(i) != 1)
        {
            return None;
        }

        // Allow only the pure view setup and one explicit-LOD read. No stores,
        // implicit derivatives, barriers or other wave operations. An invariant
        // handle may be reused by the next block.
        let n = colors.len();
        let (setup, out) = middle.split_at(middle.len().checked_sub(3 * n)?);
        let (&sample, setup) = setup.split_last()?;
        if !matches!(setup.len(), 0 | 12) {
            return None;
        }
        for &i in setup {
            match op(i) {
                Op::Bin(Bin::Add | Bin::LShr | Bin::Shl | Bin::And, _, _)
                | Op::Extract(..)
                | Op::Cast(Cast::Bitcast, _) => {}
                Op::Call(f, args) => {
                    let opcode = self.int_value(*args.first()?)?;
                    match (self.funcs[*f as usize].name.as_str(), opcode) {
                        ("dx.op.rawBufferLoad.f32", 139)
                            if args.len() == 6
                                && self.root_srv_slot(args[1])
                                    == Some(super::super::shader::SLOT_TABLES) => {}
                        ("dx.op.binary.i32", 40)
                        | ("dx.op.annotateHandle", 216)
                        | ("dx.op.createHandleFromHeap", 218) => {}
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
        let Op::Call(f, args) = op(sample) else {
            return None;
        };
        if self.funcs[*f as usize].name != "dx.op.sampleLevel.f32"
            || args.len() != 11
            || self.int_value(args[0]) != Some(62)
        {
            return None;
        }
        for (i, &phi) in colors.iter().enumerate() {
            let (field, bits, sel) = (out[2 * i], out[2 * i + 1], out[2 * n + i]);
            if !matches!(*op(field), Op::Extract(s, k) if s == Inst(sample) && k < 4)
                || !matches!(*op(bits), Op::Cast(Cast::Bitcast, a) if a == Inst(field))
                || !matches!(*op(sel), Op::Select(c, t, f) if c == Inst(hit) && t == Inst(bits) && f == Inst(phi))
                || incoming(phi)?.1 != Inst(sel)
            {
                return None;
            }
        }
        Some(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::{bitcode::Attr, shader::Shader};

    const FIVE: u64 = 0x321d_411b_20a3_5ef9;

    // Five independent one-component sites, with each result used after exit.
    fn program() -> Module {
        let mut s = Shader::new(false);
        let zero = s.m.i32(0);
        let one = s.m.i32(1);
        let cap = s.m.i32(256);
        let yes = s.m.bool(true);
        let h = s.m.undef(s.t.handle);
        let f = s.m.f32(0);
        let mut prev = s.entry;
        let mut last = zero;
        for _ in 0..5 {
            let b = s.m.new_block();
            let exit = s.m.new_block();
            s.m.terminate(prev, Term::Br(b));
            let count = s.m.phi(b, s.t.i32);
            let color = s.m.phi(b, s.t.i32);
            let words = [last, zero, one, cap];
            let read = words.map(|w| {
                s.op(
                    b,
                    "waveReadLaneFirst.i32",
                    Attr::NoUnwind,
                    s.t.i32,
                    118,
                    &[w],
                )
            });
            let [lo, hi] = [0, 2].map(|i| {
                let x = s.m.cmp(b, pred::EQ, read[i], words[i]);
                let y = s.m.cmp(b, pred::EQ, read[i + 1], words[i + 1]);
                s.m.bin(b, Bin::And, x, y)
            });
            let hit = s.m.bin(b, Bin::And, hi, lo);
            let sample = s.op(
                b,
                "sampleLevel.f32",
                Attr::ReadOnly,
                s.t.res_ret,
                62,
                &[h, h, f, f, f, f, zero, zero, zero, f],
            );
            let field = s.m.extract(b, sample, 0);
            let bits = s.m.cast(b, Cast::Bitcast, field, s.t.i32);
            last = s.m.select(b, hit, bits, color);
            let invert = s.m.bin(b, Bin::Xor, lo, yes);
            let miss = s.m.select(b, hi, invert, yes);
            let next = s.m.bin(b, Bin::Add, count, one);
            let limit = s.m.cmp(b, pred::IULT, next, cap);
            let go = s.m.bin(b, Bin::And, miss, limit);
            s.m.set_phi(count, vec![(zero, prev), (next, b)]);
            s.m.set_phi(color, vec![(zero, prev), (last, b)]);
            s.m.terminate(b, Term::CondBr(go, b, exit));
            prev = exit;
        }
        s.m.terminate(prev, Term::Ret);
        s.m
    }

    #[test]
    fn only_a_complete_known_program_takes_the_sample_and_exits() {
        let mut m = program();
        assert!(!m.fold_mesh_samples(0));
        assert!(!m.fold_mesh_samples(0x910b_4be0_59bf_b28f)); // eight expected
        assert!(m.fold_mesh_samples(FIVE));
        for b in m.blocks.iter().filter(|b| !b.phis.is_empty()) {
            let Op::Select(cond, _, _) = m.insts[b.body[14] as usize].op else {
                panic!()
            };
            assert_eq!(m.int_k(cond), Some((1, 1)));
            let Some(Term::CondBr(go, _, _)) = b.term else {
                panic!()
            };
            assert_eq!(m.int_k(go), Some((1, 0)));
        }
        assert!(!m.fold_mesh_samples(FIVE));
    }

    #[test]
    fn a_changed_last_site_leaves_all_sites_intact() {
        for case in 0..5 {
            let mut m = program();
            let b = m.blocks.iter().rposition(|b| !b.phis.is_empty()).unwrap();
            let ids = m.blocks[b].body.clone();
            let word = V::Inst(ids[0]);
            let one = m.i32(1);
            let sample = ids[11] as usize;
            match case {
                0 => m.insts[ids[4] as usize].op = Op::Cmp(pred::EQ, word, one),
                1 => m.insts[ids[18] as usize].op = Op::Cmp(pred::IULT, V::Inst(ids[17]), one),
                2 => {
                    m.bin(b + 1, Bin::Add, word, one);
                }
                3 => {
                    let Op::Call(f, _) = m.insts[sample].op else {
                        panic!()
                    };
                    m.funcs[f as usize].name = "dx.op.sample.f32".into();
                }
                _ => {
                    let Op::Call(_, args) = &mut m.insts[sample].op else {
                        panic!()
                    };
                    args[7] = V::Inst(m.blocks[b].phis[0]);
                }
            }
            assert!(!m.fold_mesh_samples(FIVE), "case {case}");
            let first = m.blocks.iter().find(|b| !b.phis.is_empty()).unwrap();
            assert!(matches!(first.term, Some(Term::CondBr(V::Inst(_), _, _))));
        }
    }
}
