//! Share repeated material predicates in a small set of vehicle pixel shaders.

use super::{Module, Op, Term, Ty, V, for_each_operand};
use std::collections::{HashMap, HashSet};

// Keys of whole containers, including the layout and stage.
const PROGRAMS: [u64; 4] = [
    0x19ac_d330_dacc_8f32,
    0x2af1_5279_e972_b948,
    0x4b3d_2c8f_7a15_e7a1,
    0x8866_d7d1_9733_564c,
];

#[derive(Default)]
struct Predicate {
    count: usize,
    shared: Option<u32>,
}

impl Module {
    /// Factor pairs of i1 selects, preserving the unchosen arm's poison barrier.
    ///   a ? (b ? x : y) : y  =>  (a ? b : false) ? x : y
    ///   a ? x : (b ? x : y)  =>  (a ? true : b)  ? x : y
    /// Using regular AND/OR here would evaluate b even when a masks it.
    pub(in crate::emit) fn share_vehicle_predicates(&mut self, hash: u64, i1: Ty) {
        if !PROGRAMS.contains(&hash) {
            return;
        }

        // A rewritten pair can expose another one. Bound translation work
        // independently of the nesting depth of the material expression.
        for _ in 0..3 {
            let mut uses = vec![0u32; self.insts.len()];
            let mut count = |v| {
                if let V::Inst(i) = v {
                    uses[i as usize] += 1;
                }
            };
            for block in &self.blocks {
                for &id in block.phis.iter().chain(&block.body) {
                    for_each_operand(&self.insts[id as usize].op, &mut count);
                }
                if let Some(Term::CondBr(v, _, _)) = block.term {
                    count(v);
                }
            }

            let mut changed = false;
            let mut available = vec![usize::MAX; self.insts.len()];
            for bi in 0..self.blocks.len() {
                let body = &self.blocks[bi].body;
                if body.len() < 4 {
                    continue;
                }
                for &id in body {
                    available[id as usize] = bi;
                }

                // Select disjoint pairs, outermost first. The inner value
                // must have no other users, even in a phi or a terminator.
                let mut predicates = HashMap::<_, Predicate>::new();
                let mut pairs = Vec::new();
                for &outer in body.iter().rev() {
                    let inst = &self.insts[outer as usize];
                    if inst.ty != i1 || available[outer as usize] != bi {
                        continue;
                    }
                    let Op::Select(a, t, f) = inst.op else {
                        continue;
                    };
                    for (child, common, positive) in [(t, f, true), (f, t, false)] {
                        let V::Inst(inner) = child else { continue };
                        if available[inner as usize] != bi || uses[inner as usize] != 1 {
                            continue;
                        }
                        let Op::Select(b, x, y) = self.insts[inner as usize].op else {
                            continue;
                        };
                        if common != (if positive { y } else { x }) {
                            continue;
                        }
                        let key = (a, b, positive);
                        predicates.entry(key).or_default().count += 1;
                        pairs.push((outer, inner, key, x, y));
                        available[inner as usize] = usize::MAX;
                        available[outer as usize] = usize::MAX;
                        break;
                    }
                }
                if !predicates.values().any(|p| p.count >= 2) {
                    continue;
                }

                let mut remove = HashSet::new();
                let mut insert_before = HashMap::new();
                for (outer, inner, key @ (a, b, positive), x, y) in pairs.into_iter().rev() {
                    let predicate = predicates.get_mut(&key).unwrap();
                    if predicate.count < 2 {
                        continue;
                    }
                    remove.insert(inner);
                    // Reuse the first child's id, but define it just before the
                    // first outer select. Its condition a can follow the child.
                    let id = *predicate.shared.get_or_insert_with(|| {
                        let gate = if positive {
                            Op::Select(a, b, self.bool(false))
                        } else {
                            Op::Select(a, self.bool(true), b)
                        };
                        self.insts[inner as usize].op = gate;
                        insert_before.insert(outer, inner);
                        inner
                    });
                    self.insts[outer as usize].op = Op::Select(V::Inst(id), x, y);
                }
                let old = std::mem::take(&mut self.blocks[bi].body);
                let mut new_body = Vec::with_capacity(old.len());
                for id in old {
                    if remove.contains(&id) {
                        continue;
                    }
                    if let Some(&gate) = insert_before.get(&id) {
                        new_body.push(gate);
                    }
                    new_body.push(id);
                }
                self.blocks[bi].body = new_body;
                changed = true;
            }
            if !changed {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::bitcode::pred;

    fn select(c: Option<bool>, x: Option<bool>, y: Option<bool>) -> Option<bool> {
        if c? { x } else { y }
    }

    #[test]
    fn both_arms_share_only_with_the_same_polarity_and_keep_poison_masked() {
        let mut m = Module::default();
        let i1 = m.int(1);
        let bb = m.new_block();
        let [a, b, x, y] = std::array::from_fn(|_| m.phi(bb, i1));
        let mut outputs = Vec::new();
        for (t, f) in [(x, y), (y, x)] {
            let yes = m.select(bb, b, t, f);
            outputs.push(m.select(bb, a, yes, f));
            let no = m.select(bb, b, t, f);
            outputs.push(m.select(bb, a, t, no));
        }
        m.terminate(bb, Term::Ret);
        m.share_vehicle_predicates(0, i1);
        assert_eq!(m.blocks[bb].body.len(), 8);
        m.share_vehicle_predicates(PROGRAMS[0], i1);
        assert_eq!(m.blocks[bb].body.len(), 6);

        // None represents a poison operand. Evaluate in block order to catch
        // a missing definition or use before definition as well.
        for mut digits in 0..81 {
            let mut values = HashMap::new();
            for v in [a, b, x, y] {
                values.insert(v, [Some(false), Some(true), None][digits % 3]);
                digits /= 3;
            }
            for &id in &m.blocks[bb].body {
                let read = |v| match v {
                    V::Const(_) => Some(m.int_value(v).unwrap() != 0),
                    _ => values[&v],
                };
                let Op::Select(c, t, f) = m.insts[id as usize].op else {
                    panic!()
                };
                let result = select(read(c), read(t), read(f));
                values.insert(V::Inst(id), result);
            }
            for (out, (t, f)) in outputs.chunks_exact(2).zip([(x, y), (y, x)]) {
                let nested = select(values[&b], values[&t], values[&f]);
                assert_eq!(values[&out[0]], select(values[&a], nested, values[&f]));
                assert_eq!(values[&out[1]], select(values[&a], values[&t], nested));
            }
        }
    }

    #[test]
    fn extra_users_and_separate_blocks_prevent_sharing() {
        for case in ["branch", "phi", "block", "different_arm"] {
            let mut m = Module::default();
            let i1 = m.int(1);
            let bb = m.new_block();
            let next = m.new_block();
            let end = m.new_block();
            let [a, b, x, y] = std::array::from_fn(|_| m.phi(bb, i1));
            let first = m.select(bb, b, x, y);
            m.select(bb, a, first, y);
            let second = m.select(bb, b, y, x);
            let block = if case == "block" { next } else { bb };
            m.select(
                block,
                a,
                second,
                if case == "different_arm" { y } else { x },
            );
            if case == "phi" {
                let phi = m.phi(next, i1);
                m.set_phi(phi, vec![(first, bb)]);
            }
            m.terminate(
                bb,
                Term::CondBr(if case == "branch" { first } else { a }, next, end),
            );
            m.terminate(next, Term::Br(end));
            m.terminate(end, Term::Ret);
            let old = m.blocks[bb].body.clone();
            m.share_vehicle_predicates(PROGRAMS[1], i1);
            assert_eq!(m.blocks[bb].body, old, "{case}");
        }
    }

    #[test]
    fn a_late_outer_condition_must_precede_the_shared_predicate() {
        let mut m = Module::default();
        let i1 = m.int(1);
        let bb = m.new_block();
        let [b, x, y] = std::array::from_fn(|_| m.phi(bb, i1));
        let first = m.select(bb, b, x, y);
        let a = m.cmp(bb, pred::EQ, x, y);
        m.select(bb, a, first, y);
        let second = m.select(bb, b, y, x);
        m.select(bb, a, second, x);
        m.terminate(bb, Term::Ret);
        m.share_vehicle_predicates(PROGRAMS[2], i1);
        let body = &m.blocks[bb].body;
        assert_eq!(body.len(), 4);
        assert_eq!(V::Inst(body[0]), a);
        assert_eq!(V::Inst(body[1]), first);
    }
}
