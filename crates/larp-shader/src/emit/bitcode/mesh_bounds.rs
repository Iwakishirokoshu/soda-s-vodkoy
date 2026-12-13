//! Remove unreachable loop-limit returns before the wave32 mesh fold.

use super::*;

// Full container keys of the programs verified in the CNF foliage and shadow capture.
const PROGRAMS: &[u64] = &[
    0x0689_ff63_c411_0813,
    0x2261_729d_6207_8bd2,
    0x5515_7e53_6826_fe12,
    0x729e_a928_9216_b46a,
    0x89a6_2261_7919_c92a,
    0x9037_76ba_469c_8bac,
    0x93b7_1eca_ee34_1239,
    0x9b33_0a4c_15bc_3e97,
    0x9d81_dbda_a685_de5f,
    0xadc5_c689_b055_2cc2,
    0xf1c6_2d49_965f_1c8b,
    0xfb5e_4cf7_091f_9525,
    0xfe66_0f2d_6d57_de76,
    0xff2a_fa5e_9a46_0ff0,
];

impl Module {
    // A natural do-while in SSA with a zero guard, a byte bound and
    // two unit counters starting at zero. Refuse all other exits.
    fn byte_loop_header(&self, latch: usize, preds: &[Vec<usize>], i32t: Ty) -> Option<usize> {
        let op = |x: V| match x {
            V::Inst(i) => Some(&self.insts[i as usize].op),
            _ => None,
        };
        let constant = |v: V, n: i64| self.int_value(v) == Some(n);
        let Some(Term::CondBr(test, h, exit)) = self.blocks[latch].term else {
            return None;
        };
        if h == exit
            || !matches!(self.blocks[exit].term, Some(Term::Ret))
            || !self.blocks[exit].body.is_empty()
            || !self.blocks[exit].phis.is_empty()
        {
            return None;
        }
        let &Op::Cmp(pred::IULT, lim, c) = op(test)? else {
            return None;
        };
        if !constant(c, 256) || preds[latch].len() != 1 || preds[h].len() != 2 {
            return None;
        }
        let pred = preds[latch][0];
        let Some(Term::CondBr(done, yes, no)) = self.blocks[pred].term else {
            return None;
        };
        if yes == latch || no != latch {
            return None;
        }
        let &Op::Cmp(pred::EQ, step, bound) = op(done)? else {
            return None;
        };
        let &Op::Bin(Bin::LShr, _, by) = op(bound)? else {
            return None;
        };
        if !constant(by, 24) || !matches!(bound, V::Inst(i) if self.insts[i as usize].ty == i32t) {
            return None;
        }
        let &pre = preds[h].iter().find(|&&x| x != latch)?;
        if preds[pre].len() != 1 || !matches!(self.blocks[pre].term, Some(Term::Br(w)) if w == h) {
            return None;
        }
        let Some(Term::CondBr(z, skip, go)) = self.blocks[preds[pre][0]].term else {
            return None;
        };
        if skip == pre || go != pre {
            return None;
        }
        let &Op::Cmp(pred::EQ, a, b) = op(z)? else {
            return None;
        };
        if a != bound || !constant(b, 0) {
            return None;
        }
        for inc in [step, lim] {
            let &Op::Bin(Bin::Add, base, one) = op(inc)? else {
                return None;
            };
            if !constant(one, 1) || !matches!(base, V::Inst(i) if self.blocks[h].phis.contains(&i))
            {
                return None;
            }
            let Op::Phi(arms) = op(base)? else {
                return None;
            };
            if arms.len() != 2
                || !arms.contains(&(inc, latch))
                || !arms.iter().any(|&(v, b)| b == pre && constant(v, 0))
            {
                return None;
            }
        }
        // The zero-test's nonzero edge dominates the header. Each visit to
        // the latch requires step != bound. Step reaches bound in [1,255]
        // before the test for 256 can fail.
        Some(h)
    }

    pub(in crate::emit) fn remove_redundant_mesh_limits(&mut self, hash: u64, i32t: Ty) {
        if PROGRAMS.binary_search(&hash).is_err() {
            return;
        }
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for (i, b) in self.blocks.iter().enumerate() {
            for &to in successors(b.term).iter() {
                preds[to].push(i);
            }
        }
        // Check all candidates against the same, unmodified graph.
        let cuts: Vec<_> = (0..self.blocks.len())
            .filter_map(|l| self.byte_loop_header(l, &preds, i32t).map(|h| (l, h)))
            .collect();
        if !cuts.is_empty() {
            for (l, h) in cuts {
                self.blocks[l].term = Some(Term::Br(h));
            }
            self.optimise(opt::DEAD | opt::FOLD);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Case {
        Valid,
        Wider,
        NoZeroGuard,
        Stride,
        Initial,
        Comparison,
        ExtraEntry,
        Limit,
        GuardStride,
        OtherBound,
        ExitWork,
    }
    fn matches_loop(case: Case) -> bool {
        use Case::*;
        let mut m = Module::default();
        for _ in 0..6 {
            m.new_block();
        }
        let t = m.int(32);
        let x = m.i32(0x04000000);
        let by = m.i32(if case == Wider { 23 } else { 24 });
        let z = m.i32(0);
        let one = m.i32(1);
        let n = m.bin(0, Bin::LShr, x, by);
        let zero = m.cmp(0, pred::EQ, if case != OtherBound { n } else { x }, z);
        m.terminate(
            0,
            if case != NoZeroGuard {
                Term::CondBr(zero, 4, 1)
            } else {
                Term::Br(1)
            },
        );
        m.terminate(1, Term::Br(2));
        let p = m.phi(2, t);
        let q = m.phi(2, t);
        let k = m.i32(if case == Stride { 2 } else { 1 });
        let init = m.i32(u32::from(case == Initial));
        let s = m.bin(2, Bin::Add, p, k);
        let done = m.cmp(
            2,
            if case == Comparison {
                pred::IULT
            } else {
                pred::EQ
            },
            s,
            n,
        );
        m.terminate(2, Term::CondBr(done, 4, 3));
        let c = m.i32(if case == GuardStride { 2 } else { 1 });
        let l = m.bin(3, Bin::Add, q, c);
        let cap = m.i32(if case == Limit { 128 } else { 256 });
        let guard = m.cmp(3, pred::IULT, l, cap);
        m.terminate(3, Term::CondBr(guard, 2, 5));
        m.set_phi(p, vec![(init, 1), (s, 3)]);
        m.set_phi(q, vec![(z, 1), (l, 3)]);
        m.terminate(
            4,
            if case == ExtraEntry {
                Term::Br(2)
            } else {
                Term::Ret
            },
        );
        if case == ExitWork {
            m.bin(5, Bin::Add, z, one);
        }
        m.terminate(5, Term::Ret);
        m.remove_redundant_mesh_limits(0, t);
        assert!(matches!(m.term(3), Some(Term::CondBr(..))));
        m.remove_redundant_mesh_limits(PROGRAMS[0], t);
        !matches!(m.term(3), Some(Term::CondBr(..)))
    }
    #[test]
    fn only_a_proven_byte_loop_loses_its_guard() {
        use Case::*;
        assert_eq!(PROGRAMS.len(), 14);
        assert!(PROGRAMS.windows(2).all(|p| p[0] < p[1]));
        assert!(matches_loop(Valid));
        for case in [
            Wider,
            NoZeroGuard,
            Stride,
            Initial,
            Comparison,
            ExtraEntry,
            Limit,
            GuardStride,
            OtherBound,
            ExitWork,
        ] {
            assert!(!matches_loop(case), "{case:?}");
        }
    }
    #[test]
    fn byte_range_exhaustive() {
        for n in 0..=255 {
            let (mut p, mut q) = (0, 0);
            if n != 0 {
                loop {
                    p += 1;
                    if p == n {
                        break;
                    }
                    q += 1;
                    assert!(q < 256);
                }
            }
            assert_eq!(p, n);
        }
    }
}
