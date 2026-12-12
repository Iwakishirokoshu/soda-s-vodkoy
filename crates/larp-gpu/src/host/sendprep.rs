//! Group-wise submission pipelining (`sendprep`): splits a large title
//! submission's command lists at safe closed prefix boundaries so each group
//! goes to the host GPU queue as soon as it is prepared while the CPU prepares
//! the next group in parallel.
//!
//! Planning and all groups execute under a single `host.submitted` lock hold so
//! no other submission path (`drain_held`, `execute_own`, `watch_values`, or the
//! other queue) can interleave between groups or invalidate the `LINE` snapshot.
//!
//! A cut between `lists[..j]` and `lists[j..]` is taken only when the suffix
//! cannot invalidate or depend on the prefix's preparation:
//! - No `Step::Run` (arbitrary title memory write) in the suffix;
//! - No title buffer copy (`Step::Copy`) in the suffix overlapping any
//!   `watch::PAGE`-aligned range read by the prefix;
//! - No read in the suffix overlapping any `watch::PAGE`-aligned write (GPU
//!   write, readback, or in-flight card copy) produced by the prefix (with
//!   same-copy refreshes distinguished via `touches_other`);
//! - No non-carded `Shadow` refreshed in both the prefix and the suffix
//!   (preventing write-after-read into host-readable shadow memory while the
//!   prefix is still executing on the GPU).

use crate::object::This;
use std::sync::OnceLock;

pub(crate) mod early;
pub(super) mod held;
pub(crate) mod retro;

#[derive(Clone, Copy)]
struct Split {
    parts: usize,
    min_weight: u64,
}

impl Split {
    fn for_threads(logical_threads: usize) -> Self {
        // Smaller CPUs need fewer submits to trade off against the overlap.
        if logical_threads <= 12 {
            Self { parts: 2, min_weight: 512 }
        } else {
            Self { parts: 3, min_weight: 256 }
        }
    }
}

fn split() -> Split {
    static SPLIT: OnceLock<Split> = OnceLock::new();
    *SPLIT.get_or_init(|| {
        let logical_threads = std::thread::available_parallelism().map_or(8, |n| n.get());
        let split = Split::for_threads(logical_threads);
        tracing::info!(logical_threads, parts = split.parts, min_weight = split.min_weight, "adaptive sendprep enabled");
        split
    })
}
/// Maximum failed cut checks before sending the remainder as one group.
const MAX_TRIES: usize = 4;

const K_REFRESH: u8 = 0;
const K_COPY: u8 = 1;
const K_FILL: u8 = 2;
const K_HOST: u8 = 3;

/// Aligns `[from, to)` outward to `crate::watch::PAGE` (64 KiB) boundaries so
/// overlap checks match the page granularity of `watch` / `Shadow::copy_stale`.
#[inline]
fn page_align(from: usize, to: usize) -> (usize, usize) {
    let page = crate::watch::PAGE;
    let mask = page - 1;
    let a = from & !mask;
    let b = to.saturating_add(mask) & !mask;
    (a, b.max(a))
}

#[derive(Default)]
struct Summary {
    weight: u64,
    /// A step that may write title memory anywhere (`Step::Run`).
    run: bool,
    /// What its steps read: `(copy_ptr for Refresh/Exact else 0, from, to, kind)` (page-aligned).
    reads: Vec<(usize, usize, usize, u8)>,
    /// What it writes for later preparation to see: `(owner_copy_ptr else 0, from, to)` (page-aligned).
    writes: Vec<(usize, usize, usize)>,
    /// Title memory ranges its buffer copies write: `(from, to)` (page-aligned).
    title_writes: Vec<(usize, usize)>,
    /// Non-carded `Shadow` pointers refreshed in this list (cannot be refreshed
    /// again in a later group while the earlier group is still reading them).
    non_carded_refreshes: Vec<usize>,
}

fn summary<'a>(
    hosts: impl Iterator<Item = &'a super::HostList>,
    line: Option<(&[(usize, usize)], &[(usize, usize, usize)])>,
) -> Summary {
    use super::Step;
    let mut s = Summary::default();
    for h in hosts {
        let d = h.deferred();
        s.weight += 1;
        for step in &d.copies {
            s.weight += 1;
            match step {
                &Step::Copy(dst, src, len, _) => {
                    s.weight += (len >> 16) as u64;
                    let src_end = src.saturating_add(len);
                    let dst_end = dst.saturating_add(len);
                    let (sa, sb) = page_align(src, src_end);
                    let (da, db) = page_align(dst, dst_end);
                    s.reads.push((0, sa, sb, K_COPY));
                    s.reads.push((0, da, db, K_COPY));
                    s.title_writes.push((da, db));
                    if let Some((w, _)) = line
                        && (super::touches(w, src, src_end) || super::touches(w, dst, dst_end))
                    {
                        s.writes.push((0, da, db));
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    s.weight += (len >> 16) as u64;
                    let (sa, sb) = page_align(src, src.saturating_add(len));
                    s.reads.push((0, sa, sb, K_FILL));
                }
                &Step::HostRead(src, len, _) => {
                    let (sa, sb) = page_align(src, src.saturating_add(len));
                    s.reads.push((0, sa, sb, K_HOST));
                }
                Step::Refresh(copy, address, len, _) | Step::Exact(copy, address, len, _) => {
                    let (from, to) = (*address, address.saturating_add(*len));
                    let (pa, pb) = page_align(from, to);
                    let mine = std::sync::Arc::as_ptr(copy) as usize;
                    s.reads.push((mine, pa, pb, K_REFRESH));
                    if !copy.carded() && !s.non_carded_refreshes.contains(&mine) {
                        s.non_carded_refreshes.push(mine);
                    }
                    if matches!(step, Step::Refresh(..))
                        && let Some((w, by)) = line
                        && super::touches_other(w, by, mine, from, to)
                    {
                        for &(o, a, b) in by.iter().filter(|&&(o, a, b)| o != mine && a < to && from < b) {
                            let (oa, ob) = page_align(a.max(from), b.min(to));
                            s.writes.push((o, oa, ob));
                        }
                    }
                }
                Step::GpuWrite(copy, address, len) => {
                    let (wa, wb) = page_align(*address, address.saturating_add(*len));
                    s.writes.push((std::sync::Arc::as_ptr(copy) as usize, wa, wb));
                }
                Step::Run(_) => s.run = true,
                Step::Host(_) => {}
            }
        }
        for &(_, at, [row, rows, pitch]) in d.backs.iter() {
            if row > 0 && rows > 0 {
                let span = rows.saturating_sub(1).saturating_mul(pitch).saturating_add(row);
                let (ba, bb) = page_align(at, at.saturating_add(span));
                s.writes.push((0, ba, bb));
            }
        }
    }
    s
}

#[derive(Default)]
struct Prefix {
    written: Vec<(usize, usize)>,
    by_copy: Vec<(usize, usize, usize)>,
    read: Vec<(usize, usize)>,
    non_carded_refreshes: Vec<usize>,
}

impl Prefix {
    fn take(&mut self, s: &Summary) {
        super::join_ranges(&mut self.written, s.writes.iter().map(|&(_, a, b)| (a, b)));
        super::join_copy_ranges(&mut self.by_copy, s.writes.iter().copied());
        super::join_ranges(&mut self.read, s.reads.iter().map(|&(_, a, b, _)| (a, b)));
        for &copy in &s.non_carded_refreshes {
            if !self.non_carded_refreshes.contains(&copy) {
                self.non_carded_refreshes.push(copy);
            }
        }
    }
}

/// Whether `[from, to)` of `copy` overlaps a prefix write belonging to `copy`
/// itself.
fn touches_same(by_copy: &[(usize, usize, usize)], copy: usize, from: usize, to: usize) -> bool {
    copy != 0
        && from < to
        && by_copy
            .iter()
            .any(|&(owner, a, b)| owner == copy && a < to && b > from)
}

/// Returns `true` if `rest` is closed against `p` (safe to cut before `rest`).
fn is_cut_safe(p: &Prefix, rest: &[Summary]) -> bool {
    cut_issue(p, rest).is_none()
}

// The planner and the postmortem must apply the very same dependency rules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum CutIssue {
    ArbitraryWrite,
    SharedUpload,
    TitleOverwrite,
    CrossRefresh,
    WidenedRefresh,
    LaterRead,
}

fn cut_issue(p: &Prefix, rest: &[Summary]) -> Option<CutIssue> {
    if rest.iter().any(|s| s.run) {
        return Some(CutIssue::ArbitraryWrite);
    }
    if !p.non_carded_refreshes.is_empty()
        && rest
            .iter()
            .flat_map(|s| s.non_carded_refreshes.iter())
            .any(|copy| p.non_carded_refreshes.contains(copy))
    {
        return Some(CutIssue::SharedUpload);
    }
    if rest.iter().flat_map(|s| s.title_writes.iter()).any(|&(a, b)| super::touches(&p.read, a, b)) {
        return Some(CutIssue::TitleOverwrite);
    }
    if p.written.is_empty() {
        return None;
    }
    // Page-aligned per-shadow refresh envelopes across the suffix (`(copy, min, max, count)`),
    // matching `Batch::add`'s `[min(from), max(to)]` widening.
    // - Cross-copy (`touches_other`): any suffix refresh envelope meeting a
    //   prefix write of *another* shadow or read-back blocks the cut.
    // - Same-copy (`touches_same`): a single same-copy refresh is safe, but a
    //   *widened* envelope (`count > 1`) spanning across a prefix `GpuWrite` of
    //   that same shadow would cause `Batch::update` to re-upload the intermediate
    //   stale host page over the bytes the prefix GPU write just produced.
    let mut envelopes: Vec<(usize, usize, usize, usize)> = Vec::new();
    for s in rest {
        for &(copy, a, b, kind) in &s.reads {
            if kind == K_REFRESH {
                if let Some(entry) = envelopes.iter_mut().find(|e| e.0 == copy) {
                    entry.1 = entry.1.min(a);
                    entry.2 = entry.2.max(b);
                    entry.3 += 1;
                } else {
                    envelopes.push((copy, a, b, 1));
                }
            }
        }
    }
    for &(copy, ea, eb, count) in &envelopes {
        if super::touches_other(&p.written, &p.by_copy, copy, ea, eb) {
            return Some(CutIssue::CrossRefresh);
        }
        if count > 1 && touches_same(&p.by_copy, copy, ea, eb) {
            return Some(CutIssue::WidenedRefresh);
        }
    }
    for s in rest {
        for &(_, a, b, kind) in &s.reads {
            if kind != K_REFRESH && super::touches(&p.written, a, b) {
                return Some(CutIssue::LaterRead);
            }
        }
    }
    None
}

/// Computes group boundaries `[0, ..., sums.len()]` for `sums`.
fn plan_bounds(sums: &[Summary], split: Split) -> Vec<usize> {
    let n = sums.len();
    if n < 2 {
        return vec![0, n];
    }
    let total: u64 = sums.iter().map(|s| s.weight).sum();
    if total < split.min_weight {
        return vec![0, n];
    }
    let thirds = [total / 3, total - total.div_ceil(3)];
    let half = [total / 2];
    let targets: &[u64] = if split.parts == 3 { &thirds } else { &half };
    let mut bounds = Vec::with_capacity(split.parts + 1);
    bounds.push(0);
    let mut t = 0;
    let mut weight = 0u64;
    let mut prefix = Prefix::default();
    let mut tries = 0;
    for j in 1..n {
        weight += sums[j - 1].weight;
        prefix.take(&sums[j - 1]);
        if t >= targets.len() || weight < targets[t] {
            continue;
        }
        if is_cut_safe(&prefix, &sums[j..]) {
            bounds.push(j);
            while t < targets.len() && weight >= targets[t] {
                t += 1;
            }
            if t == targets.len() {
                break;
            }
        } else {
            tries += 1;
            if tries >= MAX_TRIES {
                break;
            }
        }
    }
    bounds.push(n);
    bounds
}

/// Cheap zero-allocation weight pre-check: returns `true` only if `hosts`
/// reaches `min_weight`, stopping as soon as the threshold is crossed so small
/// submissions skip cloning `line` and allocating per-list `Summary` vectors.
fn reaches_min_weight<'a>(hosts: impl Iterator<Item = &'a super::HostList>, min_weight: u64) -> bool {
    let mut weight = 0u64;
    for h in hosts {
        let d = h.deferred();
        weight += 1 + d.copies.len() as u64;
        if weight >= min_weight {
            return true;
        }
        for step in &d.copies {
            match step {
                &super::Step::Copy(_, _, len, _) | &super::Step::Fill(_, _, len, _) => {
                    weight += (len >> 16) as u64;
                    if weight >= min_weight {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Splits `lists` into safe closed groups when worthwhile and sends each group
/// atomically under a single `host.submitted` lock hold via `execute_late_locked`.
pub(crate) fn execute(host: &super::Host, lists: &[This], queue: usize) {
    let n = lists.len();
    if n == 0 {
        return;
    }
    let _trace = crate::submit_trace::prep(queue, n);
    host.sweep(true);
    if n < 2 || (1..n).any(|i| !lists[i].is_null() && lists[..i].contains(&lists[i])) {
        let lock = crate::submit_trace::stamp();
        let mut submitted = host.lock_submission();
        crate::submit_trace::acquired(lock);
        crate::submit_trace::planned(n, 1);
        let (taken, order) = crate::list::detach(lists);
        let n_lists = host.execute_late_locked(&mut submitted, taken, order, queue, [0; 2]);
        drop(submitted);
        crate::dlssfg::graphics_submitted(host, n_lists);
        return;
    }
    let split = split();
    let lock = crate::submit_trace::stamp();
    let mut submitted = host.lock_submission();
    crate::submit_trace::acquired(lock);
    let hosts = lists.iter().flat_map(|&l| crate::list::host_lists_of(l));
    if !reaches_min_weight(hosts, split.min_weight) {
        crate::submit_trace::planned(n, 1);
        crate::submit_trace::review(|| retro::snapshot(lists, split, None));
        let (taken, order) = crate::list::detach(lists);
        let n_lists = host.execute_late_locked(&mut submitted, taken, order, queue, [0; 2]);
        drop(submitted);
        crate::dlssfg::graphics_submitted(host, n_lists);
        return;
    }
    let (written, by_copy) = {
        let line = super::line();
        (line.written.clone(), line.by_copy.clone())
    };
    let mut sums: Vec<Summary> = lists
        .iter()
        .map(|&l| summary(crate::list::host_lists_of(l), Some((&written, &by_copy))))
        .collect();
    let bounds = plan_bounds(&sums, split);
    crate::submit_trace::planned(bounds[1], bounds.len() - 1);
    crate::submit_trace::review(|| retro::snapshot(lists, split, Some(std::mem::take(&mut sums))));
    if bounds.len() > 2 {
        static FIRST_SPLIT: std::sync::Once = std::sync::Once::new();
        FIRST_SPLIT.call_once(|| tracing::info!(groups = bounds.len() - 1, title_lists = n, "adaptive sendprep selected split groups"));
    }
    let mut graphics_lists = 0;
    for pair in bounds.windows(2) {
        let (taken, order) = crate::list::detach(&lists[pair[0]..pair[1]]);
        graphics_lists += host.execute_late_locked(&mut submitted, taken, order, queue, [0; 2]);
    }
    drop(submitted);
    crate::dlssfg::graphics_submitted(host, graphics_lists);
}

#[cfg(test)]
mod tests {
    use super::{K_COPY, K_REFRESH, Split, Summary, page_align};

    fn plan_bounds(sums: &[Summary]) -> Vec<usize> {
        super::plan_bounds(sums, Split { parts: 2, min_weight: 96 })
    }

    #[test]
    fn adaptive_policy_uses_more_groups_on_larger_cpus() {
        let sums: Vec<Summary> = (0..9).map(|_| Summary { weight: 64, ..Default::default() }).collect();
        assert_eq!(super::plan_bounds(&sums[..6], Split::for_threads(12)), [0, 6]);
        assert_eq!(super::plan_bounds(&sums, Split::for_threads(12)), [0, 5, 9]);
        assert_eq!(super::plan_bounds(&sums, Split::for_threads(32)), [0, 3, 6, 9]);
    }

    #[test]
    fn third_group_still_respects_prefix_writes() {
        let mut sums: Vec<Summary> = (0..9).map(|_| Summary { weight: 64, ..Default::default() }).collect();
        sums[4].writes.push((1, 0x40000, 0x50000));
        sums[8].reads.push((2, 0x40000, 0x50000, K_REFRESH));
        assert_eq!(super::plan_bounds(&sums, Split::for_threads(32)), [0, 3, 9]);
    }

    #[test]
    fn splits_independent_heavy_lists_into_groups() {
        let sums: Vec<Summary> = (0..8)
            .map(|_| Summary { weight: 20, ..Default::default() })
            .collect();
        let bounds = plan_bounds(&sums);
        assert_eq!(bounds, vec![0, 4, 8]);
    }

    #[test]
    fn refuses_cut_when_suffix_has_run_or_overlapping_write() {
        // Suffix with `Step::Run` blocks all cuts before it.
        let mut sums: Vec<Summary> = (0..8)
            .map(|_| Summary { weight: 20, ..Default::default() })
            .collect();
        sums[7].run = true;
        assert_eq!(plan_bounds(&sums), vec![0, 8]);

        // Suffix title write overlapping prefix read (even on different bytes
        // within the same 64 KiB watch::PAGE) blocks the cut.
        let mut sums2: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        let (ra, rb) = page_align(0x10_0000, 0x10_0100);
        let (wa, wb) = page_align(0x10_8000, 0x10_8100);
        sums2[0].reads.push((0, ra, rb, K_COPY));
        sums2[3].title_writes.push((wa, wb));
        assert_eq!(plan_bounds(&sums2), vec![0, 4]);

        // Suffix refresh of another copy overlapping prefix GPU write blocks cut,
        // while same-copy refresh (carded) allows cut.
        let mut sums3: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums3[0].writes.push((0xAAA, 0x40000, 0x50000));
        sums3[3].reads.push((0xBBB, 0x40000, 0x50000, K_REFRESH));
        assert_eq!(plan_bounds(&sums3), vec![0, 4]);

        sums3[3].reads[0].0 = 0xAAA;
        assert!(plan_bounds(&sums3).len() > 2);

        // Non-carded shadow refreshed in both prefix and suffix blocks the cut
        // (prevents WAR into host-readable shadow memory while prefix runs on GPU).
        let mut sums4: Vec<Summary> = (0..4)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums4[0].non_carded_refreshes.push(0xCCC);
        sums4[3].non_carded_refreshes.push(0xCCC);
        assert_eq!(plan_bounds(&sums4), vec![0, 4]);
    }

    #[test]
    fn refuses_cut_when_disjoint_suffix_refreshes_envelope_covers_prefix_write() {
        // Kronik19's exact same-copy envelope case:
        // - Prefix list 0: Step::GpuWrite(S, 0x40000..0x50000)
        // - Suffix list 2: Step::Refresh(S, 0x30000..0x31000) and Step::Refresh(S, 0x60000..0x61000)
        // Neither suffix refresh touches [0x40000..0x50000) on its own, but
        // `Batch::add` widens S's refresh to [0x30000..0x61000), which covers
        // the prefix write. Both cuts before list 2 (`j = 1` and `j = 2`) must
        // be refused.
        let mut sums: Vec<Summary> = (0..3)
            .map(|_| Summary { weight: 32, ..Default::default() })
            .collect();
        sums[0].writes.push((0xAAA, 0x40000, 0x50000));
        sums[1].reads.push((0xAAA, 0x30000, 0x31000, K_REFRESH));
        sums[2].reads.push((0xAAA, 0x30000, 0x31000, K_REFRESH));
        sums[2].reads.push((0xAAA, 0x60000, 0x61000, K_REFRESH));

        let mut p1 = super::Prefix::default();
        p1.take(&sums[0]);
        assert!(!super::is_cut_safe(&p1, &sums[1..]));

        p1.take(&sums[1]);
        assert!(!super::is_cut_safe(&p1, &sums[2..]));
        assert_eq!(plan_bounds(&sums), vec![0, 3]);

        // Cross-copy envelope case: S_a written in prefix at [0x40000..0x50000),
        // S_b refreshed in suffix at [0x30000..0x31000) and [0x60000..0x61000).
        let mut cross: Vec<Summary> = (0..2)
            .map(|_| Summary { weight: 64, ..Default::default() })
            .collect();
        cross[0].writes.push((0xAAA, 0x40000, 0x50000));
        cross[1].reads.push((0xBBB, 0x30000, 0x31000, K_REFRESH));
        cross[1].reads.push((0xBBB, 0x60000, 0x61000, K_REFRESH));
        assert_eq!(plan_bounds(&cross), vec![0, 2]);
    }
}
