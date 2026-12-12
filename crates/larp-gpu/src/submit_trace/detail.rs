//! Physical submissions. R joins each held part to a release, G connects a
//! release to its actual submission. A release can be inside an unrelated S.
//! X/F are actual queue calls/signals. C records the existing clock observer,
//! with both queue sequences at the start of a gap. All times are CPU QPC.
use super::{Event, OUT, STATE, now, publish, tid};
use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

fn issuer() -> u64 {
    STATE.with_borrow(|s| if s.depth == 1 { s.batch.id } else { 0 })
}
fn next() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Origin {
    source: u64,
    queued: u64,
    part: u32,
    waits: u32,
    behind: bool,
}
impl Origin {
    pub(crate) fn held(part: usize, waits: usize, behind: bool) -> Self {
        if OUT.get().is_none() {
            return Self::default();
        }
        Self {
            source: issuer(),
            queued: now(),
            part: part as u32,
            waits: waits as u32,
            behind,
        }
    }
}

thread_local! {
    static RELEASE: Cell<u64> = const { Cell::new(0) };
    static CURRENT: RefCell<Option<Group>> = const { RefCell::new(None) };
}
pub(crate) struct Release(u64);
pub(crate) fn release() -> Option<Release> {
    OUT.get()?;
    Some(Release(RELEASE.replace(next())))
}
impl Drop for Release {
    fn drop(&mut self) {
        RELEASE.set(self.0);
    }
}

pub(crate) fn released(origin: Origin, n: usize, at_present: bool) {
    if let Some(out) = OUT.get() {
        publish(
            out,
            Event::Detail(Row::Released([
                RELEASE.get(),
                origin.source,
                origin.part as u64,
                origin.queued,
                now(),
                n as u64,
                origin.waits as u64,
                origin.behind as u64,
                at_present as u64,
            ])),
        );
    }
}

#[derive(Default)]
pub(super) struct Group {
    id: u64,
    issuer: u64,
    release: u64,
    frame: u64,
    tid: u32,
    queue: usize,
    own: bool,
    lists: usize,
    after: [u64; 2],
    start: u64,
    phases: [u64; 6],
    blocks: usize,
    cuts: usize,
    flush_ticks: u64,
}

pub(crate) struct Scope(Option<Group>);
pub(crate) fn begin(queue: usize, lists: usize, own: bool, after: [u64; 2]) -> Option<Scope> {
    OUT.get()?;
    let group = Group {
        id: next(),
        issuer: issuer(),
        release: if own { 0 } else { RELEASE.get() },
        frame: crate::frame::current(),
        tid: tid(),
        queue,
        own,
        lists,
        after,
        start: now(),
        ..Group::default()
    };
    Some(Scope(CURRENT.replace(Some(group))))
}
impl Drop for Scope {
    fn drop(&mut self) {
        if let Some(group) = CURRENT.replace(self.0.take()) {
            publish(OUT.get().unwrap(), Event::Detail(Row::Group(group, now())));
        }
    }
}
pub(crate) enum Phase {
    Open,
    Readers,
    Upload,
    Mapped,
    Textures,
    Send,
}
pub(crate) fn phase(p: Phase) {
    if OUT.get().is_some() {
        CURRENT.with_borrow_mut(|g| {
            if let Some(g) = g {
                g.phases[p as usize] = now()
            }
        });
    }
}
pub(crate) fn staging(start: u64, blocks: usize, cuts: usize) {
    if start == 0 {
        return;
    }
    CURRENT.with_borrow_mut(|g| {
        if let Some(g) = g {
            g.blocks += blocks;
            g.cuts += cuts;
            g.flush_ticks += now().saturating_sub(start);
        } else if let Some(out) = OUT.get() {
            // Capacity flushes may run on a recording thread outside submit_locked.
            publish(
                out,
                Event::Detail(Row::Outside([
                    start,
                    now(),
                    tid() as u64,
                    blocks as u64,
                    cuts as u64,
                ])),
            );
        }
    });
}

fn current() -> u64 {
    CURRENT.with_borrow(|g| g.as_ref().map_or(0, |g| g.id))
}
pub(super) fn executed(queue: usize, helper: bool, lists: usize, start: u64, end: u64) {
    if let Some(out) = OUT.get() {
        publish(
            out,
            Event::Detail(Row::Execute([
                current(),
                queue as u64,
                helper as u64,
                lists as u64,
                start,
                end,
                tid() as u64,
            ])),
        );
    }
}
pub(crate) fn signal(queue: usize, value: u64) {
    if let Some(out) = OUT.get() {
        publish(
            out,
            Event::Detail(Row::Fence([current(), queue as u64, value, now()])),
        );
    }
}

// Sent after releasing the clock mutex. A start of zero means no observed gap.
// These fences already exist, no polling or extra GPU work is introduced.
pub(crate) fn clock(queue: usize, seq: u64, sent: u64, idle: Option<(u64, [u64; 2])>) {
    if let Some(out) = OUT.get() {
        let (start, prev) = idle.unwrap_or_default();
        publish(
            out,
            Event::Detail(Row::Clock([
                current(),
                queue as u64,
                seq,
                sent,
                start,
                prev[0],
                prev[1],
            ])),
        );
    }
}

pub(crate) fn heap_plan(id: u64, writes: usize, code: u64, times: [u64; 4]) {
    if let Some(out) = OUT.get() {
        let [request, copied, worker, ready] = times;
        publish(
            out,
            Event::Detail(Row::HeapPlan([
                current(),
                id,
                writes as u64,
                code,
                request,
                copied,
                worker,
                ready,
                now(),
            ])),
        );
    }
}

/// One verdict per eligible release, including a refusal before touching
/// the queue. Multiple G rows may share this release, in submission order.
pub(crate) fn held_plan(code: u64, cut: usize, times: [u64; 3]) {
    if let Some(out) = OUT.get() {
        let [start, planned, locked] = times;
        publish(out, Event::Detail(Row::HeldPlan([
            RELEASE.get(), code, cut as u64, start, planned, locked, now(),
        ])));
    }
}

use crate::host::sendprep::held::review::Snapshot;

pub(crate) fn held_rejected(mut fields: [u64; 18]) {
    if let Some(out) = OUT.get() {
        fields[0] = RELEASE.get();
        publish(out, Event::Detail(Row::HeldRejected(fields)));
    }
}

pub(crate) fn held_review(snapshot: Box<Snapshot>) {
    if let Some(out) = OUT.get() {
        publish(out, Event::Detail(Row::HeldReview(RELEASE.get(), snapshot)));
    }
}

pub(super) enum Row {
    HeldRejected([u64; 18]),
    HeldReview(u64, Box<Snapshot>),
    HeldPlan([u64; 7]),
    HeapPlan([u64; 9]),
    Outside([u64; 5]),
    Released([u64; 9]),
    Group(Group, u64),
    Execute([u64; 7]),
    Fence([u64; 4]),
    Clock([u64; 7]),
}
pub(super) fn header(w: &mut impl Write, frequency: i64) -> io::Result<()> {
    writeln!(w, "#qpc_hz\t{frequency}")?;
    writeln!(w, "#V\trelease\tcode\tcut\tstart\tplanned\tlocked\tchecked")?;
    writeln!(w, "#D\trelease\tlists\tweight\tweighted\tends\tgpu\tsetup\twrite_end\tvalue\ttimestamp\tmapped\tquery\tbacks\treadbacks\tkeep\thorizon\trr\thudless")?;
    writeln!(w, "#J\trelease\tcut\tweight\tdependency\tcapture_ticks")?;
    writeln!(
        w,
        "#H\tgroup\tplan\twrites\tcode\trequest\tcopied\tworker\tready\tconsume"
    )?;
    writeln!(w, "#B\tstart\tend\ttid\tblocks\tcuts")?;
    writeln!(
        w,
        "#R\trelease\tsource\tpart\tqueued\treleased\tlists\twaits\tbehind\tat_present"
    )?;
    writeln!(
        w,
        "#G\tid\tissuer\trelease\tframe\ttid\tqueue\town\tlists\tafter0\tafter1\tstart\topen\treaders\tupload\tmapped\ttextures\tsend\tend\tblocks\tcuts\tflush_ticks"
    )?;
    writeln!(w, "#X\tgroup\tqueue\tdirect_helper\tlists\tstart\tend\ttid")?;
    writeln!(w, "#F\tgroup\tqueue\tvalue\tat")?;
    writeln!(w, "#C\tgroup\tqueue\tseq\tsent\tidle_start\tprev0\tprev1")?;
    w.flush()
}

impl Row {
    pub(super) fn write(self, w: &mut impl Write) -> io::Result<()> {
        fn line(w: &mut impl Write, tag: char, values: &[u64]) -> io::Result<()> {
            write!(w, "{tag}")?;
            for v in values {
                write!(w, "\t{v}")?;
            }
            writeln!(w)
        }
        match self {
            Self::HeldPlan(v) => line(w, 'V', &v),
            Self::HeldRejected(v) => line(w, 'D', &v),
            Self::HeldReview(release, snapshot) => {
                for values in snapshot.report(release) {
                    line(w, 'J', &values)?;
                }
                Ok(())
            }
            Self::HeapPlan(v) => line(w, 'H', &v),
            Self::Outside(v) => line(w, 'B', &v),
            Self::Released(v) => line(w, 'R', &v),
            Self::Execute(v) => line(w, 'X', &v),
            Self::Fence(v) => line(w, 'F', &v),
            Self::Clock(v) => line(w, 'C', &v),
            Self::Group(g, end) => {
                let [open, readers, upload, mapped, textures, send] = g.phases;
                line(
                    w,
                    'G',
                    &[
                        g.id,
                        g.issuer,
                        g.release,
                        g.frame,
                        g.tid as u64,
                        g.queue as u64,
                        g.own as u64,
                        g.lists as u64,
                        g.after[0],
                        g.after[1],
                        g.start,
                        open,
                        readers,
                        upload,
                        mapped,
                        textures,
                        send,
                        end,
                        g.blocks as u64,
                        g.cuts as u64,
                        g.flush_ticks,
                    ],
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merged_sources_and_physical_calls_have_separate_keys() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        for row in [
            Row::HeldPlan([7; 7]),
            Row::HeldRejected([7; 18]),
            Row::HeapPlan([8, 77, 800, 1, 1, 2, 3, 4, 5]),
            Row::Outside([1, 2, 9, 8, 1]),
            Row::Released([7, 3, 1, 1, 3, 1, 1, 0, 0]),
            Row::Released([7, 4, 0, 2, 4, 2, 0, 1, 0]),
            Row::Group(
                Group {
                    id: 8,
                    issuer: 5,
                    release: 7,
                    lists: 3,
                    ..Group::default()
                },
                12,
            ),
            Row::Execute([8, 0, 0, 3, 7, 8, 90]),
            Row::Fence([8, 0, 32, 9]),
            Row::Clock([8, 0, 21, 10, 6, 20, 11]),
        ] {
            row.write(&mut bytes).unwrap();
        }
        let text = String::from_utf8(bytes).unwrap();
        for l in text.lines().filter(|l| !l.starts_with('#')) {
            let h = text
                .lines()
                .find(|h| h.starts_with(&format!("#{}\t", &l[..1])))
                .unwrap();
            assert_eq!(l.split('\t').count(), h.split('\t').count());
        }
        assert!(text.contains("G\t8\t5\t7\t"));
        assert!(text.contains("R\t7\t3\t1\t"));
        assert!(text.contains("R\t7\t4\t0\t"));
    }
}
