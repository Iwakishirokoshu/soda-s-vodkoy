//! Physical submissions. R joins each held part to a release, G connects a
//! release to its actual submission. A release can be inside an unrelated S.
//! X/F are actual queue calls/signals. C records the existing clock observer,
//! with both queue sequences at the start of a gap. All times are CPU QPC.
use super::{Event, OUT, STATE, now, publish, tid};
use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

// 10a: do not infer a frame from the most recent tick on a different thread.
// The Reflex ID links Tick -> Built -> Posted -> Origin, then token links S,
// and Present carries the counter used by P. Zero means no matching event.
#[derive(Clone, Copy)]
#[repr(u64)]
pub(crate) enum FrameMark {
    Tick = 1,
    TickEnd,
    Built,
    Posted,
    Repeat,
    Evicted,
    Origin,
    Timeout,
    Present,
}

impl FrameMark {
    // Tick and Origin include the inner sleep boundaries. For Built, related
    // is the superseded tick. Posted/Repeat carry the consumed built tick.
    // Present uses related for the monotonically increasing present count.
    #[inline]
    pub(crate) fn record(self, reflex: u64, token: u64, related: u64, times: [u64; 4]) {
        if let Some(out) = OUT.get() {
            let [start, wait_start, wait_end, end] = times;
            publish(out, Event::Detail(Row::Timeline([
                self as u64, tid() as u64, reflex, token, related, start, wait_start, wait_end, end,
            ])));
        }
    }

    #[inline]
    pub(crate) fn point(self, reflex: u64, token: u64, related: u64, at: u64) {
        self.record(reflex, token, related, [at, 0, 0, at]);
    }
}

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

// sweep precedes Group creation and the submission lock. Key by the release,
// which may produce multiple groups or run on another thread than the caller.
pub(crate) fn sweep(start: u64, work: u64, end: u64) {
    if start != 0 && let Some(out) = OUT.get() {
        let release = RELEASE.get();
        if release != 0 {
            publish(out, Event::Detail(Row::Sweep([release, tid() as u64, start, work, end])));
        }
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
    phases: [u64; Phase::CopiesDone as usize + 1],
    copies: usize,
    scatter: usize,
    prepared_scatter: usize,
    prepared_staged: usize,
    blocks: usize,
    cuts: usize,
    flush_ticks: u64,
    flush_first: u64,
    flush_last: u64,
    flush_count: u64,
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
#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Open,
    Readers,
    Upload,
    Mapped,
    Textures,
    Send,
    // Extra marks only for held submissions. Preserve the existing G schema.
    Ask,
    Refresh,
    Flush,
    Snapshots,
    Snapped,
    HeapTake,
    HeapTaken,
    Pack,
    Split,
    Dispatch,
    Scatter,
    ScatterPack,
    ScatterPacked,
    ScatterExecute,
    ScatterSent,
    CopiesDone,
}
pub(crate) fn phase(p: Phase) {
    if OUT.get().is_some() {
        CURRENT.with_borrow_mut(|g| {
            if let Some(g) = g && (g.release != 0 || p as usize <= Phase::Send as usize) {
                g.phases[p as usize] = now()
            }
        });
    }
}
pub(crate) fn copy_batch(copies: usize, scatter: usize, prepared: usize) {
    if OUT.get().is_some() {
        CURRENT.with_borrow_mut(|g| {
            if let Some(g) = g && g.release != 0 {
                g.copies = copies;
                g.scatter = scatter;
                g.prepared_scatter = prepared;
                g.phases[Phase::Dispatch as usize] = now();
            }
        });
    }
}
pub(crate) fn staging(start: u64, blocks: usize, cuts: usize, prepared: usize) {
    if start == 0 {
        return;
    }
    CURRENT.with_borrow_mut(|g| {
        if let Some(g) = g {
            g.blocks += blocks;
            g.cuts += cuts;
            g.prepared_staged += prepared;
            let end = now();
            g.flush_ticks += end.saturating_sub(start);
            if g.flush_count == 0 {
                g.flush_first = start;
            }
            g.flush_last = end;
            g.flush_count += 1;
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

pub(crate) fn current() -> u64 {
    CURRENT.with_borrow(|g| g.as_ref().map_or(0, |g| g.id))
}

/// Exact totals for one held graphics drain. Emit after releasing both
/// OWNED_SENDS and FEED, even if the gate did not divert a write.
pub(crate) fn post_drain(number: u64, ranges: u64, bytes: u64, redirected: u64, redirected_bytes: u64) {
    if let Some(out) = OUT.get() {
        let row = Row::PostDrain([current(), number, ranges, bytes, redirected, redirected_bytes]);
        publish(out, Event::Detail(row));
    }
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

/// One W row per admitted heap pass. The recorder can run before the S scope
/// exists, so use its own frame, list ID, thread and QPC, never issuer().
#[derive(Default)]
pub(crate) struct HeapViews {
    pub start: u64,
    pub scan: u64,
    pub scanned: u64,
    pub selected: u64,
    pub mirrored: u64,
    pub snapshot: u64,
    pub batched: u64,
    pub first: bool,
    pub changes_lost: bool,
    pub ended_lost: bool,
    pub watches: usize,
    pub joined: usize,
    pub mask_rejects: usize,
    pub exact_checks: usize,
    pub watch_visited: usize,
    pub watch_wide: usize,
    pub watch_capacity: usize,
    pub slots: usize,
    pub before: usize,
    pub copies: usize,
    pub rebuilt: bool,
    pub refresh: usize,
    pub fed: usize,
    pub uploaded: usize,
}

impl HeapViews {
    fn row(self, frame: u64, list: u64, thread: u32, end: u64) -> Row {
        let plain = self.copies - self.refresh - self.fed - self.uploaded;
        Row::HeapViews([
            frame, list, thread as u64, self.start, self.scan, self.scanned, self.selected,
            self.mirrored, self.snapshot, self.batched, end, self.first as u64,
            self.changes_lost as u64, self.ended_lost as u64, self.watches as u64,
            self.joined as u64, self.slots as u64, self.before as u64, self.copies as u64,
            self.rebuilt as u64, self.refresh as u64, plain as u64, self.fed as u64, self.uploaded as u64,
            self.mask_rejects as u64, self.exact_checks as u64,
            self.watch_visited as u64, self.watch_wide as u64, self.watch_capacity as u64,
        ])
    }

    pub(crate) fn record(self, frame: u64, list: u64) {
        if self.start != 0 && let Some(out) = OUT.get() {
            publish(out, Event::Detail(self.row(frame, list, tid(), now())));
        }
    }
}

// E joins S.id to the first blocker, even when S.early_code reports success.
// The remaining columns are per-title-slot masks, not physical list indices.
pub(crate) fn early_limit(mut fields: [u64; 26]) {
    if let Some(out) = OUT.get() {
        fields[0] = issuer();
        if fields[0] != 0 {
            publish(out, Event::Detail(Row::EarlyLimit(fields)));
        }
    }
}

/// Sample whole lists independently of the more expensive record trace.
/// Mix the monotonically assigned host ID to avoid a fixed stride per frame.
#[inline]
pub(crate) fn sample_views(list: u64) -> bool {
    OUT.get().is_some() && list.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 59 == 0
}

#[derive(Default)]
pub(crate) struct SrvCounts {
    pub tables: Option<Box<super::probe::Tables>>,
    pub calls: u32,
    pub fast: u32,
    pub repeats: u32,
    pub reused: u32,
}

impl SrvCounts {
    pub(crate) fn report(self, slot: usize) {
        if let Some(out) = OUT.get() {
            if let Some(tables) = self.tables { tables.report(issuer(), slot); }
            if self.calls == 0 { return; }
            publish(out, Event::Detail(Row::SrvViews([
                issuer(), slot as u64, self.calls.into(), self.fast.into(), self.repeats.into(), self.reused.into(),
            ])));
        }
    }
}

pub(super) enum Row {
    CopyProbe([u64; 25]),
    DecodeProbe([u64; 13]),
    TableProbe([u64; 20]),
    Packing([u64; 22]),
    Segments([u64; 24]),
    StepProbe([u64; 24]),
    FeedProbe([u64; 5]),
    MixedProbe([u64; 12]),
    SrvViews([u64; 6]),
    EarlyLimit([u64; 26]),
    HeapViews([u64; 29]),
    Open([u64; 15]),
    WriteBack([u64; 13]),
    Interval([u64; 17]),
    DirectCopy([u64; 7]),
    CopyWait([u64; 13]),
    PostDrain([u64; 6]),
    Timeline([u64; 9]),
    Sweep([u64; 5]),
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
    writeln!(w, "#c\tgroup\tbefore\tbetween\tafter\tdirect\tthrough\tfailed\ttexture\towned_upload\tupload_via\towned_readback\tb2t\tt2b\tdirect_bytes\tthrough_bytes\tfed_src\tfed_dst\treadback_src\treadback_dst\tobject_src\tobject_dst\tbuffer_only_lists\tmixed_lists\tbuffer_only_ops\ttexture_only_lists")?;
    writeln!(w, "#b\tgroup\tbatches\ttemp\tkept\trepeat_temp\trepeat_kept\toutput_bytes\trepeat_bytes\tcross_kind\treused\tkept_failed\ttemp_failed\trehydrate")?;
    writeln!(w, "#d\tissuer\tslot0\tcopied\twords\twith_views\tview_words\tview_only\tview_only_words\tevery\tindexed\thalf\tbound_fed\tbound_words\tstatic_fed\tstatic_words\tstatic_entries\thits_only\thit_words\tone_view\tone_words")?;
    writeln!(w, "#p\tissuer\tslot0\tspans\twords\tplain_words\tshift_words\tgeneration_words\tspecial_words\tfallback_words\tmixed_words\tverified\tmismatch\tskipped\tskipped_words\tequal\tequal_words\texact\texact_words\tshort\tshort_words\tready\tready_words")?;
    writeln!(w, "#v\tissuer\tslot0\tmixed\tmixed_words\tclean_parts\tclean_words\truns\tsub16\tn16\tn32\tn64\tn128\tsub16_words\tw16\tw32\tw64\tw128\tattempted\tverified\tmismatch\tsaved_spans\tsaved_runs\tsaved_words\tsaved_reads")?;
    writeln!(w, "#s\tgroup\tplan\tblocked\tdeferred\tprelude\tlayouts\tcopyback\tlists\tcopy\tfill\trefresh\texact\trun\thost\thost_read\tgpu_write\tlists_refresh\tlists_gpu_write\tlists_deferred\tlists_layout\tlists_prelude\twait_read\twait_stale\treaders")?;
    writeln!(w, "#h\tgroup\tlock\toverlap\tunfinished\tattempts")?;
    writeln!(w, "#m\tgroup\tscatter\tprepared\tbad_scatter\ttaken\ttaken_conflict\theap\tdistinct_heap_dst\theap_src_is_dst\theap_src_shared\tother\tdma_conflict")?;
    writeln!(w, "#U\tgroup\tsubmission\tranges\tbytes\tredirected\tredirected_bytes")?;
    writeln!(w, "#O\tgroup\tobject\tevent\tlen\topen\tlast_open_frame\troute\tbytes\tfinished\tcopy\treader\tdirectory\tstart\tacquired\tend")?;
    writeln!(w, "#K\ttid\tevent\tcaller\treason\tfrom\tto\towner_from\towner_to\trequest\tstart\tend\tticks\tcut")?;
    writeln!(w, "#Z\ttid\tacquired\treleased\tcompleted\tfrom\tto\tcut")?;
    writeln!(w, "#I\ttid\tevent\tcaller\tlarge\tfrom\tto\tstart\tacquired\trelease\treleased\tdirect\tqueued\tpieces\tretry\tstarted\tcut\tdrained")?;
    writeln!(w, "#Y\ttid\tsequence\ttotal_bytes\tlen\tstart\tacquired\trelease\treleased\tdirect\tqueued\tpieces\tretry\tcaller")?;
    writeln!(w, "#E\tissuer\thead\tprefix\tstop\treason\tstart\tend\tchecked\treviewed\tvalue32\tvalue64\tgpu_clock\tsystem_clock\tmapped\tquery\tother\twrite_end\tbacks\treadbacks\tkeep\thorizon\trr\twrites\tshared\toverlap\talias32")?;
    writeln!(w, "#Q\tissuer\tslot0\tcalls\tfast\trepeats\treused")?;
    writeln!(w, "#W\tframe\tlist\ttid\tstart\tscan\tscanned\tselected\tmirrored\tsnapshot\tbatched\tend\tfirst\tchanges_lost\tended_lost\twatches\tjoined\tslots\tbefore\tcopies\trebuilt\trefresh\tplain\tfed\tuploaded\tmask_rejects\texact_checks\twatch_visited\twatch_wide\twatch_capacity")?;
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
    writeln!(w, "#T\tkind\ttid\treflex\ttoken\trelated\tstart\twait_start\twait_end\tend")?;
    writeln!(w, "#L\trelease\ttid\tstart\twork\tend")?;
    writeln!(w, "#A\tgroup\task\trefresh\tflush\tsnapshots\tsnapped\theap_take\theap_taken\tpack\tsplit\tdispatch\tscatter\tscatter_pack\tscatter_packed\tscatter_execute\tscatter_sent\tcopies_done\tcopies\tscatter_copies\tflush_first\tflush_last\tflush_count\tprepared_scatter\tprepared_staged")?;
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
            Self::CopyProbe(v) => line(w, 'c', &v),
            Self::DecodeProbe(v) => line(w, 'b', &v),
            Self::TableProbe(v) => line(w, 'd', &v),
            Self::Packing(v) => line(w, 'p', &v),
            Self::Segments(v) => line(w, 'v', &v),
            Self::StepProbe(v) => line(w, 's', &v),
            Self::FeedProbe(v) => line(w, 'h', &v),
            Self::MixedProbe(v) => line(w, 'm', &v),
            Self::SrvViews(v) => line(w, 'Q', &v),
            Self::EarlyLimit(v) => line(w, 'E', &v),
            Self::HeapViews(v) => line(w, 'W', &v),
            Self::Open(v) => line(w, 'O', &v),
            Self::WriteBack(v) => line(w, 'Y', &v),
            Self::Interval(v) => line(w, 'I', &v),
            Self::DirectCopy(v) => line(w, 'Z', &v),
            Self::CopyWait(v) => line(w, 'K', &v),
            Self::PostDrain(v) => line(w, 'U', &v),
            Self::Timeline(v) => line(w, 'T', &v),
            Self::Sweep(v) => line(w, 'L', &v),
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
                let [open, readers, upload, mapped, textures, send, ..] = g.phases;
                if g.release != 0 {
                    const N: usize = Phase::CopiesDone as usize + 1 - Phase::Ask as usize;
                    let mut a = [0; N + 8];
                    a[0] = g.id;
                    a[1..1 + N].copy_from_slice(&g.phases[Phase::Ask as usize..]);
                    a[1 + N..].copy_from_slice(&[
                        g.copies as u64, g.scatter as u64, g.flush_first, g.flush_last, g.flush_count,
                        g.prepared_scatter as u64, g.prepared_staged as u64,
                    ]);
                    line(w, 'A', &a)?;
                }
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
    fn probe_rows_match_their_headers_and_keep_join_keys() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        for row in [
            Row::CopyProbe([71; 25]), Row::DecodeProbe([71; 13]), Row::TableProbe([71; 20]),
            Row::Packing([71; 22]), Row::Segments([71; 24]),
            Row::StepProbe([71; 24]), Row::FeedProbe([71; 5]), Row::MixedProbe([71; 12]),
        ] {
            row.write(&mut bytes).unwrap();
        }
        let text = String::from_utf8(bytes).unwrap();
        for tag in ['c', 'b', 'd', 'p', 'v', 's', 'h', 'm'] {
            let schema = text.lines().find(|line| line.starts_with(&format!("#{tag}\t"))).unwrap();
            let data = text.lines().find(|line| line.starts_with(&format!("{tag}\t71\t"))).unwrap();
            assert_eq!(schema.split('\t').count(), data.split('\t').count());
            assert_eq!(schema.split('\t').nth(1), Some(if matches!(tag, 'd' | 'p' | 'v') { "issuer" } else { "group" }));
        }
    }

    #[test]
    fn fed_srv_sample_joins_submission_and_zero_based_slot() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        Row::SrvViews([71, 0, 20, 18, 7, 6]).write(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.lines().any(|l| l == "#Q\tissuer\tslot0\tcalls\tfast\trepeats\treused"));
        assert!(text.lines().any(|l| l == "Q\t71\t0\t20\t18\t7\t6"));
    }
    #[test]
    fn heap_views_report_the_winning_list_and_partition_copies() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        HeapViews {
            start: 10, scan: 11, scanned: 12, selected: 13, mirrored: 14, snapshot: 15,
            batched: 16, joined: 4, watches: 80, mask_rejects: 71, exact_checks: 9, slots: 120, before: 31, copies: 30,
            rebuilt: true, refresh: 2, fed: 3, uploaded: 5,
            watch_visited: 22, watch_wide: 4, watch_capacity: 112, ..Default::default()
        }.row(40, 912, 71, 17).write(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let head = text.lines().find(|l| l.starts_with("#W\t")).unwrap();
        let row = text.lines().find(|l| l.starts_with("W\t")).unwrap();
        assert_eq!(head.split('\t').count(), row.split('\t').count());
        assert!(head.ends_with("\tmask_rejects\texact_checks\twatch_visited\twatch_wide\twatch_capacity"));
        assert_eq!(row, "W\t40\t912\t71\t10\t11\t12\t13\t14\t15\t16\t17\t0\t0\t0\t80\t4\t120\t31\t30\t1\t2\t20\t3\t5\t71\t9\t22\t4\t112");
    }

    #[test]
    fn merged_sources_and_physical_calls_have_separate_keys() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        for row in [
            Row::Timeline([FrameMark::Origin as u64, 51, 45, 28, 0, 100, 102, 110, 115]),
            Row::Sweep([7, 51, 104, 0, 110]),
            Row::EarlyLimit([5; 26]),
            Row::Open([1; 15]),
            Row::WriteBack([2; 13]),
            Row::Interval([3; 17]),
            Row::DirectCopy([4; 7]),
            Row::CopyWait([5; 13]),
            Row::PostDrain([8, 29, 7, 1000, 3, 500]),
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
        assert!(text.contains("U\t8\t29\t7\t1000\t3\t500\n"));
        assert!(text.contains("A\t8\t"));
        assert!(text.contains("T\t7\t51\t45\t28\t0\t100\t102\t110\t115\n"));
        assert!(text.contains("L\t7\t51\t104\t0\t110\n"));
        assert!(text.contains("R\t7\t3\t1\t"));
        assert!(text.contains("R\t7\t4\t0\t"));
    }

    #[test]
    fn preparation_stays_with_the_released_group_even_on_scatter_fallback() {
        let mut bytes = Vec::new();
        header(&mut bytes, 10_000_000).unwrap();
        let mut g = Group {
            release: 11,
            id: 64,
            copies: 200,
            scatter: 155,
            prepared_scatter: 155,
            prepared_staged: 191,
            flush_first: 110,
            flush_last: 129,
            flush_count: 2,
            flush_ticks: 15,
            ..Group::default()
        };
        for (stage, value) in [
            (Phase::Refresh, 80),
            (Phase::Snapshots, 91),
            (Phase::HeapTake, 101),
            (Phase::Dispatch, 150),
            (Phase::Scatter, 151),
            // Acquisition failed. DMA fallback ends at CopiesDone, no scatter signal.
            (Phase::CopiesDone, 180),
            (Phase::Mapped, 184),
        ] {
            g.phases[stage as usize] = value;
        }
        Row::Group(g, 200).write(&mut bytes).unwrap();
        Row::Group(Group { id: 65, ..Group::default() }, 210).write(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let get = |kind: &str, key: &str| {
            let head = text.lines().find(|l| l.starts_with(&format!("#{kind}\t"))).unwrap();
            let line = text.lines().find(|l| l.starts_with(&format!("{kind}\t64\t"))).unwrap();
            let col = head.split('\t').position(|s| s == key).unwrap();
            line.split('\t').nth(col).unwrap().parse::<u64>().unwrap()
        };
        assert_eq!(text.lines().filter(|l| l.starts_with("A\t")).count(), 1);
        for (key, value) in [
            ("refresh", 80), ("snapshots", 91), ("heap_take", 101), ("dispatch", 150),
            ("scatter", 151), ("scatter_sent", 0), ("copies_done", 180), ("copies", 200),
            ("scatter_copies", 155), ("flush_first", 110), ("flush_last", 129), ("flush_count", 2), ("prepared_scatter", 155),
            ("prepared_staged", 191),
        ] {
            assert_eq!(get("A", key), value);
        }
        assert_eq!(get("G", "flush_ticks"), 15);
        assert_eq!(get("G", "mapped"), 184);
        assert_eq!(get("G", "release"), 11);
    }
}
