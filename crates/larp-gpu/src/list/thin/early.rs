//! Experimental 6b. Only try to overlap real, already running translations.
//! An unfinished back list must never be dereferenced. Instead use the sealed
//! front stream to exclude waits, CPU copies and outside recording on it.
//! A deferred WRITE32 is the only conditional exception.
use super::{Plain, SubmittedList, This};
use crate::host::sendprep::early::{self, Refusal, Sent};
use std::sync::OnceLock;

#[derive(Clone, Copy, Default)]
pub(super) struct Stream {
    indirect: u16,
    pub(super) mask: u32,
    first: u8,
    repeat: bool,
    // Two distinct destinations per list. Zero means unused. Never accept
    // a truncated set, a malformed command or an unaligned destination.
    write32: [u64; 2],
}

impl Stream {
    // Operations are constants at the call sites. In particular no per-draw
    // environment lookup or scan of a worker's mutable stream.
    #[inline(always)]
    pub(super) fn note(&mut self, op: u64, args: &[u64]) {
        if op == Plain::EXECUTE_INDIRECT as u64 {
            self.indirect = self.indirect.saturating_add(1);
        } else if !known(op) {
            if op == Plain::WRITE32 as u64 {
                self.note_write32(args);
            }
            self.block(class(op, args));
        }
    }

    fn note_write32(&mut self, args: &[u64]) {
        if let &[at, _, _, _] = args
            && at != 0
            && at & 3 == 0
            && at.checked_add(4).is_some()
        {
            if self.write32.contains(&at) {
                return;
            }
            if let Some(slot) = self.write32.iter_mut().find(|x| **x == 0) {
                *slot = at;
                return;
            }
        }
        self.write32[0] = u64::MAX;
    }

    fn append_write32(&self, pending: &mut early::PendingWrites) -> Result<(), Refusal> {
        // Bit zero alone, never WRITE64/timestamps, waits, copies or unknown ops.
        if self.mask != 1 {
            return Err(Refusal::Opaque);
        }
        if matches!(self.write32[0], 0 | u64::MAX) {
            return Err(Refusal::WriteAddress);
        }
        for at in self.write32.into_iter().filter(|&at| at != 0) {
            pending.add(usize::try_from(at).map_err(|_| Refusal::WriteAddress)?)?;
        }
        Ok(())
    }

    fn block(&mut self, code: u8) {
        if self.mask == 0 {
            self.first = code;
        }
        self.mask |= 1 << (code - 1);
    }

    pub(super) fn external(&mut self) {
        self.block(16);
    }
    pub(super) fn repeated(&mut self) {
        self.repeat = true;
    }
}

// Stable, one-based class IDs for the trace. Keep the bit even on a
// conditional WRITE32 so old and new open-stream masks remain comparable.
fn class(op: u64, args: &[u64]) -> u8 {
    use Plain::*;
    match op {
        v if v == WRITE32 as u64 => 1,
        v if v == WRITE64 as u64 => match args.get(3) {
            Some(1) => 3, // GPU timestamp
            Some(2) => 4, // system timestamp
            _ => 2,
        },
        v if v == WAIT_VALUE as u64 => 5,
        v if v == WAIT_VALUE64 as u64 => 6,
        v if v == SYNC_WAIT as u64 => 7,
        v if v == BEGIN_QUERY as u64 => 8,
        v if v == END_QUERY as u64 => 9,
        v if v == RESOLVE_QUERIES as u64 => 10,
        v if v == RESOLVE as u64 => 11,
        v if v == COPY_BUFFER as u64 => 12,
        v if v == COPY_MEMORY as u64 => 13,
        v if v == COPY_RESOURCE as u64 => 14,
        super::COPY_TEXTURE => 15,
        v if v == COPY_RESOURCE_X as u64 => 17,
        _ => 18,
    }
}

// Whitelist, not numeric ranges: unknown extensions must fall back. The
// lowerings for these commands cannot emit Step::Copy/Run or a title wait.
#[inline(always)]
fn known(op: u64) -> bool {
    use Plain::*;
    macro_rules! one_of {
        ($($tag:ident),*) => { $(op == $tag as u64)||* };
    }
    one_of!(
        TOPOLOGY,
        STENCIL_REF,
        DEPTH_BOUNDS,
        QUAD_MASK,
        COMPUTE_CONSTANT,
        GRAPHICS_CONSTANT,
        COMPUTE_VIEW,
        GRAPHICS_VIEW,
        SET_PIPELINE,
        DRAW,
        DRAW_INDEXED,
        DISPATCH,
        DISPATCH_X,
        DISPATCH_MESH,
        DISPATCH_MESH_X,
        SYNC_CACHE
    ) || matches!(
        op,
        super::RESET
            | super::CLOSE
            | super::UPLOAD
            | super::BARRIER
            | super::BARRIER_GROUPS
            | super::VIEWPORTS
            | super::SCISSORS
            | super::BLEND_FACTOR
            | super::HEAPS
            | super::COMPUTE_CONSTANTS
            | super::GRAPHICS_CONSTANTS
            | super::INDEX_BUFFER
            | super::VERTEX_BUFFERS
            | super::TARGETS
            | super::CLEAR_RTV
            | super::CLEAR_DSV
            | super::TABLE
            | super::ROOT_VIEW
    )
}

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !cfg!(feature = "diagnostics") && larp_core::switch::on("LARP_EARLY_SUBMIT");
        if on {
            tracing::info!(target: "larp_gpu::host", "early graphics submission enabled for deferred indirect batches");
        }
        on
    })
}

pub(super) fn attempt(queue: This, slots: &[SubmittedList], count: usize) -> Option<Sent> {
    if !enabled() || !(16..=64).contains(&count) || !crate::host::late() {
        return None;
    }
    crate::submit_trace::early_start();
    match check(queue, slots, count) {
        Ok(sent) => {
            crate::submit_trace::early_result(1);
            Some(sent)
        }
        Err(reason) => {
            crate::submit_trace::early_result(reason as u64);
            None
        }
    }
}

fn check(queue: This, slots: &[SubmittedList], count: usize) -> Result<Sent, Refusal> {
    if slots.len() != count || !crate::queue::early_graphics(queue) {
        return Err(Refusal::Queue);
    }
    // Focus the experiment on the large indirect streams from the trace.
    // Avoid all back-list lookups for the much more frequent short waits.
    let slow = slots
        .iter()
        .find_map(|s| match s {
            SubmittedList::Deferred(r, info) if info.indirect >= 64 && !r.done() => Some(r),
            _ => None,
        })
        .ok_or(Refusal::NoHeavyTail)?;
    if crate::cardzones::on() || crate::rr::horizon::active() {
        return Err(Refusal::Capture);
    }
    let mut ready = [std::ptr::null(); 64];
    let mut pending = early::PendingWrites::default();
    for (i, slot) in slots.iter().enumerate() {
        let SubmittedList::Deferred(r, info) = slot else {
            return Err(Refusal::Mixed);
        };
        if info.repeat || r.kind != 0 {
            return Err(Refusal::Mixed);
        }
        if !r.done() {
            if i == 0 {
                return Err(Refusal::HeadBusy);
            }
            if info.mask != 0 {
                if info.mask == 1 {
                    crate::submit_trace::write32_slot(i);
                } else {
                    crate::submit_trace::opaque(i + 1, info.first, info.mask);
                }
                info.append_write32(&mut pending)?;
                // Only immutable bookkeeping, never the active back list.
                if !r.inner.try_lock().map_err(|_| Refusal::Busy)?.hosted {
                    return Err(Refusal::WriteUnhosted);
                }
            }
            continue;
        }
        let back = r.back();
        if !crate::list::early_candidate(back) || ready[..i].contains(&back) {
            return Err(Refusal::Cut);
        }
        ready[i] = back;
    }
    early::send(queue, &ready[..count], &pending, || slow.done())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_reset_does_not_inherit_the_previous_proof() {
        let mut front = super::super::Front::default();
        front.begin(0, std::ptr::null());
        front.put(Plain::EXECUTE_INDIRECT as u64, &[]);
        front.put(Plain::SYNC_WAIT as u64, &[]);
        front.put(Plain::WRITE32 as u64, &[0x1000, 0, 0, 0]);
        front.early.repeated();
        assert!(front.early.mask != 0 && front.early.repeat && front.early.indirect == 1);
        front.begin(0, std::ptr::null());
        assert!(front.early.mask == 0 && front.early.first == 0 && !front.early.repeat && front.early.indirect == 0);
        assert_eq!(front.early.write32, [0; 2]);
    }

    #[test]
    fn pending_write32_requires_a_complete_set_of_plain_writes() {
        let mut info = Stream::default();
        let validate = |s: Stream| s.append_write32(&mut early::PendingWrites::default());
        for at in [0x1000, 0x1000, 0x1004] {
            info.note(Plain::WRITE32 as u64, &[at, 0, 0, 0]);
        }
        assert_eq!(info.write32, [0x1000, 0x1004]);
        assert_eq!(validate(info), Ok(()));
        for op in [Plain::WRITE64, Plain::WAIT_VALUE, Plain::COPY_BUFFER, Plain::SYNC_WAIT] {
            let mut mixed = info;
            mixed.note(op as u64, &[0x1000, 0, 0, 0]);
            assert_eq!(validate(mixed), Err(Refusal::Opaque));
        }
        let mut outside = info;
        outside.external();
        assert_eq!(validate(outside), Err(Refusal::Opaque));
        info.note(Plain::WRITE32 as u64, &[0x1008, 0, 0, 0]);
        info.note(Plain::WRITE32 as u64, &[0x1000, 0, 0, 0]);
        assert_eq!(validate(info), Err(Refusal::WriteAddress));
    }

    #[test]
    fn malformed_write_invalidates_the_entire_recording() {
        for args in [&[][..], &[0, 0, 0, 0], &[3, 0, 0, 0], &[u64::MAX - 3, 0, 0, 0]] {
            let mut info = Stream::default();
            info.note(Plain::WRITE32 as u64, args);
            info.note(Plain::WRITE32 as u64, &[0x2000, 0, 0, 0]);
            assert_eq!(
                info.append_write32(&mut early::PendingWrites::default()),
                Err(Refusal::WriteAddress)
            );
        }
    }

    #[test]
    fn opaque_causes_accumulate_without_changing_the_first() {
        let mut info = Stream::default();
        for flag in [1, 0, 2] {
            info.note(Plain::WRITE64 as u64, &[42, 0, 0, flag]);
        }
        info.note(Plain::WRITE32 as u64, &[]);
        info.note(super::super::COPY_TEXTURE, &[]);
        info.external();
        info.note(u64::MAX, &[]);
        assert_eq!(info.first, 3);
        assert_eq!(info.mask, 15 | 1 << 14 | 1 << 15 | 1 << 17);
    }

    #[test]
    fn only_a_known_closed_stream_can_vouch_for_untranslated_work() {
        let mut info = Stream::default();
        for op in [
            super::super::RESET,
            Plain::SET_PIPELINE as u64,
            Plain::DISPATCH as u64,
            Plain::EXECUTE_INDIRECT as u64,
            super::super::CLOSE,
        ] {
            info.note(op, &[]);
        }
        assert_eq!(info.mask, 0);
        assert_eq!(info.indirect, 1);
        for op in [
            Plain::COPY_BUFFER,
            Plain::COPY_MEMORY,
            Plain::COPY_RESOURCE,
            Plain::COPY_RESOURCE_X,
            Plain::WAIT_VALUE,
            Plain::WAIT_VALUE64,
            Plain::SYNC_WAIT,
            Plain::WRITE32,
            Plain::WRITE64,
        ] {
            let mut denied = info;
            denied.note(op as u64, &[]);
            denied.note(super::super::CLOSE, &[]);
            assert_ne!(denied.mask, 0);
        }
        assert!(!known(u64::MAX));
        info.external();
        assert_ne!(info.mask, 0);
        info.repeated();
        assert!(info.repeat);
    }
}
