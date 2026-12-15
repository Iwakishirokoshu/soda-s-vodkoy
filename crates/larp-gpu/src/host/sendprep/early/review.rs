//! Read-only explanation of a 6g prefix. No decision or live object leaves this module.
//! Only enabled by the existing queue trace. The selected prefix may have been
//! detached already. The blocker and the following *closed* slots have not.
use super::{PendingWrites, Refusal, This};
use crate::host::Deferred;
use crate::queue::Written;
use crate::submit_trace;

pub(super) struct Boundary {
    pub head: usize,
    pub prefix: usize,
    pub stop: usize,
    pub reason: Refusal,
    pub written: Vec<(usize, usize)>,
    pub by_copy: Vec<(usize, usize, usize)>,
}

// The last 17 fields of E, in schema order. Multiple effects can coexist.
#[repr(usize)]
enum Flag {
    Value32, Value64, GpuClock, SystemClock, Mapped, Query, Other,
    WriteEnd, Backs, Readbacks, Keep, Horizon, Rr, Writes, Shared, Overlap, Alias32,
}

#[derive(Default)]
struct Masks([u64; 17]);

impl Masks {
    fn effects(&mut self, bit: u64, d: &Deferred, pending: &PendingWrites, written: &[(usize, usize)]) {
        use Flag::*;
        for &(at, what, bytes) in &d.writes {
            let kind = match (what, bytes) {
                (Written::Value(_), 4) => {
                    // Only report hazards visible in this snapshot. No wait
                    // registration, mapping query, memory read or safety proof.
                    if at == 0 || at & 3 != 0 || at.checked_add(4).is_none()
                        || pending.destinations().contains(&at)
                        || crate::host::touches(written, at, at.saturating_add(4))
                    {
                        self.0[Alias32 as usize] |= bit;
                    }
                    Value32
                }
                (Written::Value(_), 8) => Value64,
                (Written::GpuTimestamp, _) => GpuClock,
                (Written::SystemTimestamp, _) => SystemClock,
                (Written::Mapped(_), _) => Mapped,
                (Written::Answer(_) | Written::Own(_) | Written::Add(_), _) => Query,
                _ => Other,
            };
            self.0[kind as usize] |= bit;
        }
        for (flag, set) in [
            (WriteEnd, d.ends_at_write),
            (Backs, !d.backs.is_empty()),
            (Readbacks, !d.readbacks.is_empty()),
            (Keep, !d.held.is_empty()),
            (Horizon, !d.horizon.is_empty()),
            (Rr, d.rr_snapshot.is_some()),
        ] {
            if set {
                self.0[flag as usize] |= bit;
            }
        }
    }

    fn dependencies(&mut self, bit: u64, info: &super::super::Summary, pending: &PendingWrites) {
        if !info.writes.is_empty() {
            self.0[Flag::Writes as usize] |= bit;
        }
        if !info.non_carded_refreshes.is_empty() {
            self.0[Flag::Shared as usize] |= bit;
        }
        if pending.overlaps(info) {
            self.0[Flag::Overlap as usize] |= bit;
        }
    }
}

impl Boundary {
    fn range(&self, sampled: bool) -> std::ops::Range<usize> {
        debug_assert!(self.prefix <= self.stop && self.stop <= self.head && self.head <= 64);
        self.stop..if sampled { self.head } else { self.head.min(self.stop + 1) }
    }

    #[cold]
    pub(super) fn record(self, ready: &[This], pending: &PendingWrites) {
        let start = submit_trace::stamp();
        let sampled = crate::frame::current() % 7 == 0;
        let mut masks = Masks::default();
        let mut checked = 0;
        let mut reviewed = 0;
        // Never re-read a slot from the detached prefix, a hole, or a list
        // that happened to finish while the first group was being submitted.
        for i in self.range(sampled) {
            let bit = 1u64 << i;
            let list = ready[i];
            debug_assert!(!list.is_null());
            checked |= bit;
            for h in crate::list::host_lists_of(list) {
                masks.effects(bit, &h.deferred(), pending, &self.written);
            }
            if sampled {
                let info = super::super::summary(
                    crate::list::host_lists_of(list), Some((&self.written, &self.by_copy)),
                );
                masks.dependencies(bit, &info, pending);
                reviewed |= bit;
            }
        }
        let mut row = [0; 26];
        row[1] = self.head as u64;
        row[2] = self.prefix as u64;
        if self.stop < self.head {
            row[3] = (self.stop + 1) as u64;
            row[4] = self.reason as u64;
        }
        row[5] = start;
        row[6] = submit_trace::stamp();
        row[7] = checked;
        row[8] = reviewed;
        row[9..].copy_from_slice(&masks.0);
        submit_trace::detail::early_limit(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_only_unchanged_closed_suffix_even_when_the_cut_is_empty() {
        let mut b = Boundary { head: 26, prefix: 5, stop: 5, reason: Refusal::SideEffect,
            written: vec![], by_copy: vec![] };
        assert_eq!(b.range(false), 5..6);
        assert_eq!(b.range(true), 5..26);
        b.prefix = 0;
        b.stop = 0;
        assert_eq!(b.range(false), 0..1);
        b.stop = b.head;
        assert!(b.range(true).is_empty() && b.range(false).is_empty());
        b.head = 63;
        b.stop = 62;
        assert_eq!(b.range(true), 62..63);
    }

    #[test]
    fn one_slot_can_have_multiple_kinds_and_another_can_be_plain() {
        let mut m = Masks::default();
        let mut pending = PendingWrites::default();
        pending.add(0x10000).unwrap();
        let mut d = Deferred::default();
        d.writes.push((0x20000, Written::Value(7), 4));
        m.effects(1, &d, &pending, &[]);
        assert_eq!(m.0[0], 1);
        assert!(m.0[1..].iter().all(|v| *v == 0));
        d.writes.extend([
            (0x10000, Written::Value(0), 4),
            (0x40000, Written::Value(0), 8),
            (0x50000, Written::GpuTimestamp, 8),
            (0x60000, Written::SystemTimestamp, 8),
            (0x70000, Written::Mapped(0), 8),
            (0x80000, Written::Answer(0), 8),
        ]);
        d.ends_at_write = true;
        m.effects(1 << 5, &d, &pending, &[]);
        assert_eq!(m.0[0], 33);
        for col in [1,2,3,4,5,7,16] {
            assert_eq!(m.0[col], 32);
        }
        let mut info = super::super::super::Summary::default();
        info.reads.push((0, 0x10000, 0x20000, 0));
        info.writes.push((1, 4, 8));
        info.non_carded_refreshes.push(42);
        m.dependencies(1 << 5, &info, &pending);
        assert_eq!(m.0[13..16], [32, 32, 32]);
    }
}
