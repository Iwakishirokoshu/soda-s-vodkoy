//! CPU-only counters for existing submit traces. Lowercase tags in groups.tsv.
//! List facts live until reset, so workers and repeated executions use the
//! original recording. No resource handles or title memory are retained.
use super::{
    Event, OUT,
    detail::{self, Row},
    now, publish,
};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering::Relaxed},
};

#[inline]
pub(crate) fn enabled() -> bool {
    OUT.get().is_some()
}
fn emit(row: Row) {
    if let Some(out) = OUT.get() {
        publish(out, Event::Detail(row));
    }
}

#[repr(usize)]
#[derive(Clone, Copy)]
pub(crate) enum Op {
    Before,
    Between,
    After,
    Buffer,
    Through,
    TempFailed,
    Texture,
    OwnedFootprint,
    FootThrough,
    OwnedReadback,
    BufferTexture,
    TextureBuffer,
    BufferBytes,
    ThroughBytes,
    FedSrc,
    FedDst,
    ReadbackSrc,
    ReadbackDst,
    UploadedSrc,
    UploadedDst,
    FedScoped,
    FedPool,
    FedUnknown,
    FedFull,
}
const COPY_BASE: usize = 20;
const COPY: usize = 24;
const RT: usize = 12;
#[derive(Default)]
pub(crate) struct List(OnceLock<Box<[AtomicU64; COPY + RT]>>);
impl List {
    fn add(&self, i: usize, n: u64) {
        if n != 0 {
            self.0
                .get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU64::default())))[i]
                .fetch_add(n, Relaxed);
        }
    }
    pub(crate) fn op(&self, op: Op) {
        if enabled() {
            self.add(op as usize, 1);
        }
    }
    pub(crate) fn buffer(
        &self,
        through: bool,
        n: u64,
        from: &crate::shadow::Shadow,
        to: &crate::shadow::Shadow,
        scoped: bool,
    ) {
        if !enabled() {
            return;
        }
        self.add(if through { Op::Through } else { Op::Buffer } as usize, 1);
        self.add(
            if through {
                Op::ThroughBytes
            } else {
                Op::BufferBytes
            } as usize,
            n,
        );
        if from.fed() {
            let kind = match (scoped, to.isolated_copy_target()) {
                (true, _) => Op::FedScoped,
                (_, Some(false)) => Op::FedPool,
                (_, None) => Op::FedUnknown,
                (_, Some(true)) => Op::FedFull,
            };
            self.add(kind as usize, 1);
        }
        for (op, v) in [
            (Op::FedSrc, from.fed()),
            (Op::FedDst, to.fed()),
            (Op::ReadbackSrc, from.readback().is_some()),
            (Op::ReadbackDst, to.readback().is_some()),
            (Op::UploadedSrc, from.uploaded()),
            (Op::UploadedDst, to.uploaded()),
        ] {
            self.add(op as usize, v as u64);
        }
    }
    pub(crate) fn reset(&self) {
        if let Some(a) = self.0.get() {
            for v in a.iter() {
                v.store(0, Relaxed)
            }
        }
    }
    fn decode(&self, counts: Decode) {
        for (i, n) in counts.stats.into_iter().enumerate() {
            self.add(COPY + i, n)
        }
    }
}

// One map per record_jobs call, after index reuse, allocation and pruning.
// Use exactly the SRV address and the five shader constants. A match does
// not prove source stability. Kept and scratch outputs have distinct lives.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key(pub u64, pub [u32; 5]);
#[derive(Default)]
pub(crate) struct Decode {
    sources: std::collections::HashMap<Key, u8>,
    stats: [u64; RT],
}
impl Decode {
    pub(crate) fn begin(kept_failed: bool, temp_failed: bool, rehydrate: bool) -> Self {
        let mut d = Self::default();
        d.stats[0] = 1;
        d.stats[9] = kept_failed as u64;
        d.stats[10] = temp_failed as u64;
        d.stats[11] = rehydrate as u64;
        d
    }
    pub(crate) fn record(&mut self, key: Key, keep: bool, bytes: u64) {
        let kind = keep as usize;
        let mask = 1u8 << kind;
        let found = self.sources.entry(key).or_default();
        self.stats[1 + kind] += 1;
        self.stats[5] += bytes;
        if *found & mask != 0 {
            self.stats[3 + kind] += 1;
            self.stats[6] += bytes;
        } else if *found != 0 {
            self.stats[7] += 1;
        }
        *found |= mask;
    }
    pub(crate) fn finish(mut self, list: &List, reused: u64) {
        self.stats[8] = reused;
        if self.stats[1] + self.stats[2] + reused + self.stats[9] + self.stats[10] > 0 {
            list.decode(self)
        }
    }
}

#[derive(Default)]
pub(crate) struct Group {
    pub id: u64,
    pub sample: bool,
    copies: [u64; 29],
    rt: [u64; 13],
    pub times: [u64; 24],
}
impl Group {
    pub(crate) fn begin(held: bool) -> Self {
        let id = if enabled() { detail::current() } else { 0 };
        Self {
            id,
            sample: held && sample(id),
            ..Self::default()
        }
    }
    #[inline]
    pub(crate) fn stamp(&self) -> u64 {
        if self.sample { now() } else { 0 }
    }
    #[inline]
    pub(crate) fn done(&mut self, index: usize, start: u64) {
        if start != 0 {
            self.times[index] += now().saturating_sub(start);
        }
    }
    pub(crate) fn list(&mut self, list: &List) {
        if self.id == 0 {
            return;
        }
        let Some(a) = list.0.get() else { return };
        let mut buffer = 0;
        let mut texture = 0;
        for (i, x) in a[..COPY_BASE].iter().enumerate() {
            let n = x.load(Relaxed);
            self.copies[1 + i] += n;
            match i {
                3 | 4 => buffer += n,
                6 | 10 | 11 => texture += n,
                _ => {}
            }
        }
        if buffer > 0 {
            self.copies[if texture > 0 { 22 } else { 21 }] += 1;
            if texture == 0 {
                self.copies[23] += buffer;
            }
        } else if texture > 0 {
            self.copies[24] += 1;
        }
        // Preserve the original c columns and append FED coverage after
        // the four per-list aggregates. Replays use the recorded decision.
        for (v, x) in self.copies[25..].iter_mut().zip(&a[COPY_BASE..COPY]) {
            *v += x.load(Relaxed);
        }
        for (i, x) in a[COPY..].iter().enumerate() {
            self.rt[1 + i] += x.load(Relaxed);
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        if self.copies[1..].iter().any(|&v| v != 0) {
            self.copies[0] = self.id;
            emit(Row::CopyProbe(self.copies));
        }
        if self.rt[1] != 0 {
            self.rt[0] = self.id;
            emit(Row::DecodeProbe(self.rt));
        }
        if self.sample {
            self.times[0] = self.id;
            emit(Row::StepProbe(self.times));
        }
    }
}
fn sample(id: u64) -> bool {
    id != 0 && id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60 == 0
}

// Aggregate acquisition and overlap waiting separately. Only publish once
// the feed has been released. No timestamp per upload or per shader.
#[derive(Default)]
pub(crate) struct Feed {
    pub id: u64,
    pub ticks: [u64; 5],
}
impl Feed {
    pub(crate) fn begin() -> Self {
        let id = if enabled() { detail::current() } else { 0 };
        Self {
            id: if sample(id) { id } else { 0 },
            ..Self::default()
        }
    }
    pub(crate) fn stamp(&self) -> u64 {
        if self.id != 0 { now() } else { 0 }
    }
    pub(crate) fn done(&mut self, i: usize, at: u64) {
        if at != 0 {
            self.ticks[i] += now().saturating_sub(at)
        }
    }
}
impl Drop for Feed {
    fn drop(&mut self) {
        if self.id != 0 {
            self.ticks[0] = self.id;
            emit(Row::FeedProbe(self.ticks));
        }
    }
}

/// Per sampled list. A span is a whole contiguous Source::Own write.
#[derive(Clone, Copy, Default)]
pub(crate) struct Packing {
    pub spans: u32,
    pub words: u32,
    pub plain_words: u32,
    pub shift_words: u32,
    pub generation_words: u32,
    pub special_words: u32,
    pub fallback_words: u32,
    pub mixed_words: u32,
    pub verified: u32,
    pub mismatch: u32,
    pub skipped: u32,
    pub skipped_words: u32,
    pub equal: u32,
    pub equal_words: u32,
    pub exact: u32,
    pub exact_words: u32,
    pub short: u32,
    pub short_words: u32,
    pub ready: u32,
    pub ready_words: u32,
}

impl Packing {
    fn report(self, issuer: u64, slot: usize) {
        if self.spans != 0 {
            emit(Row::Packing([
                issuer, slot as u64,
                self.spans.into(), self.words.into(), self.plain_words.into(),
                self.shift_words.into(), self.generation_words.into(), self.special_words.into(),
                self.fallback_words.into(), self.mixed_words.into(), self.verified.into(),
                self.mismatch.into(), self.skipped.into(), self.skipped_words.into(),
                self.equal.into(), self.equal_words.into(), self.exact.into(),
                self.exact_words.into(), self.short.into(), self.short_words.into(),
                self.ready.into(), self.ready_words.into(),
            ]));
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Tables(pub [u32; 18], pub Packing);
impl Tables {
    pub(crate) fn note(
        &mut self,
        n: usize,
        views: usize,
        fast: u32,
        hits: u32,
        forced: bool,
        explicit: bool,
        dynamic: bool,
        every: bool,
        halves: bool,
    ) {
        let n = n as u32;
        let c = &mut self.0;
        c[0] += 1;
        c[1] += n;
        if views == 0 {
            return;
        }
        c[2] += 1;
        c[3] += n;
        if forced {
            return;
        }
        c[4] += 1;
        c[5] += n;
        if every {
            c[6] += 1
        }
        if dynamic {
            c[7] += 1
        }
        if halves {
            c[8] += 1
        }
        if !explicit || fast as usize != views {
            return;
        }
        c[9] += 1;
        c[10] += n;
        if every || dynamic || halves {
            return;
        }
        c[11] += 1;
        c[12] += n;
        c[13] += fast;
        if fast == hits {
            c[14] += 1;
            c[15] += n
        }
        if views == 1 {
            c[16] += 1;
            c[17] += n
        }
    }
    pub(crate) fn report(self, issuer: u64, slot: usize) {
        if self.0[0] == 0 {
            return;
        }
        let mut row = [0; 20];
        row[0] = issuer;
        row[1] = slot as u64;
        for (v, k) in row[2..].iter_mut().zip(self.0) {
            *v = k.into();
        }
        emit(Row::TableProbe(row));
        self.1.report(issuer, slot);
    }
}

// One pass over the small DMA prefix. Join with A and Q for the final
// path and source_runs. Only the first scatter source is compared here.
pub(crate) fn scatter(
    copies: &[crate::host::CopyRef<'_>],
    tail: &[crate::host::CopyRef<'_>],
    prepared: usize,
    held: bool,
) {
    use crate::host::CopyClass;
    use windows::core::Interface;
    if !enabled() || !held || tail.is_empty() || copies.is_empty() {
        return;
    }
    let id = detail::current();
    if id == 0 {
        return;
    }
    let src = tail[0].from.as_raw();
    let dst = tail[0].to.as_raw();
    let mut m = [0; 12];
    m[0] = id;
    m[1] = tail.len() as u64;
    m[2] = prepared as u64;
    m[3] = (src == dst) as u64;
    for c in copies {
        let a = c.from.as_raw();
        let b = c.to.as_raw();
        match c.class {
            CopyClass::Taken => {
                m[4] += 1;
                m[5] += u64::from(b == dst || b == src || a == dst || a == src || a == b);
            }
            CopyClass::Heap => {
                m[6] += 1;
                m[7] += u64::from(b != dst);
                m[8] += u64::from(a == dst);
                m[9] += u64::from(a == src);
            }
            _ => m[10] += 1,
        }
    }
    if let [a, b] = copies {
        m[11] = u64::from(
            a.to.as_raw() == b.from.as_raw()
                || a.to.as_raw() == b.to.as_raw()
                || a.from.as_raw() == b.to.as_raw(),
        );
    }
    emit(Row::MixedProbe(m));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_checks_every_input_and_separates_lifetimes_and_batches() {
        let mut d = Decode::default();
        let k = Key(0x1100, [15, 0, 4, 320, 100]);
        d.record(k, false, 256);
        d.record(k, true, 256);
        d.record(k, true, 256);
        d.record(k, false, 256);
        d.record(Key(0x1200, k.1), false, 256);
        for i in 0..5 {
            let mut k = k;
            k.1[i] += 1;
            d.record(k, false, 256);
        }
        assert_eq!(&d.stats[1..8], &[8, 2, 1, 1, 2560, 512, 1]);
        let mut other = Decode::default();
        other.record(k, false, 256);
        assert_eq!(other.stats[3], 0);
    }
    #[test]
    fn copied_words_are_partitioned_by_real_bound_views_and_exclusions() {
        let mut t = Tables::default();
        for j in 0..8 {
            t.note(
                16,
                usize::from(j != 0),
                u32::from(j != 1),
                0,
                j == 2,
                j != 3,
                j == 4,
                j == 5,
                j == 6,
            );
        }
        assert_eq!(
            t.0,
            [8, 128, 7, 112, 6, 96, 1, 1, 1, 4, 64, 1, 16, 1, 0, 0, 1, 16]
        );
        t.note(32, 2, 2, 2, false, true, false, false, false);
        assert_eq!(&t.0[11..], &[2, 48, 3, 1, 32, 1, 16]);
    }
    #[test]
    fn fed_copy_scope_counts_survive_replay_without_touching_rt_or_list_totals() {
        let l = List::default();
        l.add(Op::Buffer as usize, 10);
        l.add(Op::FedSrc as usize, 10);
        l.add(Op::FedScoped as usize, 4);
        l.add(Op::FedPool as usize, 3);
        l.add(Op::FedUnknown as usize, 2);
        l.add(Op::FedFull as usize, 1);
        l.add(COPY, 7);
        let mut g = Group { id: 1, ..Default::default() };
        g.list(&l);
        g.list(&l);
        l.reset();
        g.list(&l);
        assert_eq!(&g.copies[21..], &[2, 0, 20, 0, 8, 6, 4, 2]);
        assert_eq!(g.copies[15], 20);
        assert_eq!(g.rt[1], 14);
        g.id = 0;
    }

    #[test]
    fn mixed_list_and_replay_survive_until_clear() {
        let l = List::default();
        l.add(Op::Buffer as usize, 2);
        l.add(Op::Through as usize, 1);
        let mut g = Group {
            id: 1,
            ..Default::default()
        };
        g.list(&l);
        assert_eq!(&g.copies[21..25], &[1, 0, 3, 0]);
        l.add(Op::TextureBuffer as usize, 1);
        g.list(&l);
        assert_eq!(&g.copies[21..25], &[1, 1, 3, 0]);
        assert_eq!(g.copies[4], 4);
        l.reset();
        g.list(&l);
        assert_eq!(g.copies[4], 4);
        assert_eq!(g.copies[22], 1);
        g.id = 0;
    }
}
