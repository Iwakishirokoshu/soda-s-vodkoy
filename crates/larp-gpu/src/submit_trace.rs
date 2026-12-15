//! Temporary 6a probe for deferred submissions. Remove LARP_SUBMIT_TRACE after
//! the early-preparation experiment. QPCs describe CPU events, never GPU completion.
//! Only the immediate sendprep path owns the native calls recorded here. A cut
//! suffix or a held submission can be released under a different title call.
//! The companion .groups.tsv follows those parts independently of the S scope.

pub(crate) mod detail;
pub(crate) mod probe;
pub(crate) mod uploads;
pub(crate) mod record;

use crate::queue::system_timestamp as now;
use crate::host::sendprep::retro;
use std::cell::RefCell;
use std::io::{self, BufWriter, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

static OUT: OnceLock<SyncSender<Event>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn init() {
    let Some(path) = std::env::var_os("LARP_SUBMIT_TRACE").filter(|p| !p.is_empty()) else { return };
    let start = || -> io::Result<()> {
        let file = std::fs::File::create_new(&path)?;
        let mut companion = path.clone();
        companion.push(".groups.tsv");
        let groups: Box<dyn Write + Send> = match std::fs::File::create_new(companion) {
            Ok(f) => Box::new(BufWriter::with_capacity(65536, f)),
            Err(error) => {
                tracing::warn!(%error, "submission group trace unavailable");
                Box::new(io::sink())
            }
        };
        let (tx, rx) = mpsc::sync_channel(4096);
        std::thread::Builder::new().name("cnf-submit-log".into()).spawn(move || {
            if let Err(error) = write_trace(rx, BufWriter::with_capacity(65536, file), groups) {
                tracing::warn!(%error, "submission trace stopped");
            }
        })?;
        let _ = OUT.set(tx);
        uploads::init();
        record::init(path.clone());
        crate::cardzones::road::init(path);
        Ok(())
    };
    if let Err(error) = start() {
        tracing::warn!(%error, "submission trace unavailable");
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Ready {
    at: u64,
    tid: u32,
}

fn tid() -> u32 {
    // SAFETY: returns the ID of this thread, no preconditions.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

pub(crate) fn closed() -> Ready {
    if OUT.get().is_none() { Ready::default() } else { Ready { at: now(), tid: tid() } }
}

pub(crate) fn stamp() -> u64 {
    if OUT.get().is_some() { now() } else { 0 }
}

#[derive(Default)]
struct Batch {
    id: u64,
    frame: u64,
    presents: u64,
    tid: u32,
    count: u32,
    start: u64,
    pending: usize,
    finish_start: u64,
    finish_end: u64,
    worker_wait: u64,
    slots: usize,
    at_entry: usize,
    first: u64,
    half: u64,
    all: u64,
    last_index: usize,
    last_tid: u32,
    prep: u64,
    queue: usize,
    immediate: usize,
    lock: u64,
    acquired: u64,
    plan: u64,
    groups: usize,
    prefix: usize,
    prefix_ready: u64,
    copy_ticks: u64,
    calls: u32,
    first_exec: u64,
    second_exec: u64,
    last_return: u64,
    exec_ticks: u64,
    fence: u64,
    prep_end: u64,
    end: u64,
    early_start: u64,
    early_code: u64,
    early_end: u64,
    early_calls: u32,
    probe_at: u64,
    probe_ready: usize,
    open_ops: u32,
    block_slot: usize,
    block_first: u8,
    block_ops: u32,
    write32_slots: u64,
    snapshot_ticks: u64,
    snapshot: Option<Box<retro::Snapshot>>,
}

enum Event {
    Detail(detail::Row),
    Submit(Batch),
    Present { frame: u64, presents: u64, at: u64, interval_us: u32, dropped: u64 },
}

fn publish(out: &SyncSender<Event>, event: Event) {
    if out.try_send(event).is_err() {
        DROPPED.fetch_add(1, Relaxed);
    }
}

pub(crate) fn present(interval_us: u32) {
    if let Some(out) = OUT.get() {
        publish(
            out,
            Event::Present {
                at: now(),
                frame: crate::frame::current(),
                presents: crate::queue::presented(),
                interval_us,
                dropped: DROPPED.load(Relaxed),
            },
        );
    }
}

// Scratch stays on the submitting thread. Each position is overwritten before
// use. Larger batches still have an exact all-ready time. Zero = unavailable.
const LIMIT: usize = 128;
struct State {
    depth: usize,
    batch: Batch,
    prefix: [u64; LIMIT],
}

impl State {
    fn new() -> Self {
        Self { depth: 0, batch: Batch::default(), prefix: [0; LIMIT] }
    }

    #[cfg(test)]
    fn push(&mut self, ready: Option<Ready>) {
        self.push_ops(ready, 0)
    }

    fn push_ops(&mut self, ready: Option<Ready>, ops: u32) {
        let b = &mut self.batch;
        // A direct list can be used at entry. Earlier closes cannot buy time
        // before the title actually asks us to submit.
        let Ready { at, tid } = ready.unwrap_or_default();
        let at = at.max(b.start);
        if b.probe_at != 0 {
            if at > b.probe_at {
                b.open_ops |= ops;
            } else if b.probe_ready == b.slots {
                b.probe_ready += 1;
            }
        }
        if b.at_entry == b.slots && at == b.start {
            b.at_entry += 1;
        }
        b.slots += 1;
        if at > b.all {
            b.all = at;
            if at > b.start {
                b.last_index = b.slots;
                b.last_tid = tid;
            }
        }
        if b.slots == 1 {
            b.first = at;
        }
        if b.slots <= LIMIT {
            self.prefix[b.slots - 1] = b.all;
        }
    }

    fn ready(&self, n: usize) -> u64 {
        if n == 0 || n > self.batch.slots {
            return 0;
        }
        if n == self.batch.slots {
            return self.batch.all;
        }
        self.prefix.get(n - 1).copied().unwrap_or(0)
    }
}

thread_local! { static STATE: RefCell<State> = RefCell::new(State::new()); }

pub(crate) struct Scope(&'static SyncSender<Event>);

pub(crate) fn begin(count: u32) -> Option<Scope> {
    let out = OUT.get()?;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    STATE.with_borrow_mut(|s| {
        s.depth += 1;
        if s.depth == 1 {
            s.batch = Batch {
                start: now(),
                id: NEXT.fetch_add(1, Relaxed),
                frame: crate::frame::current(),
                presents: crate::queue::presented(),
                tid: tid(),
                count,
                ..Batch::default()
            };
        }
    });
    Some(Scope(out))
}

impl Drop for Scope {
    fn drop(&mut self) {
        STATE.with_borrow_mut(|s| {
            s.depth -= 1;
            if s.depth == 0 {
                s.batch.end = now();
                publish(self.0, Event::Submit(std::mem::take(&mut s.batch)));
            }
        });
    }
}

fn update(f: impl FnOnce(&mut Batch)) {
    if OUT.get().is_some() {
        STATE.with_borrow_mut(|s| {
            if s.depth == 1 {
                f(&mut s.batch);
            }
        });
    }
}

pub(crate) fn finish_start(n: usize, single: bool) {
    update(|b| {
        b.pending = n;
        b.finish_start = now();
        // A hypothetical boundary for a single pending list. No probe
        // and no scheduling change. early_start remains zero in this case.
        if single { b.probe_at = b.finish_start; }
    });
}

pub(crate) fn finish_end() {
    update(|b| b.finish_end = now());
}

pub(crate) fn worker_wait(start: u64) {
    if start != 0 {
        update(|b| b.worker_wait += now() - start);
    }
}

pub(crate) fn slot(ready: Option<Ready>, ops: u32) {
    if OUT.get().is_some() {
        STATE.with_borrow_mut(|s| {
            if s.depth == 1 {
                s.push_ops(ready, ops);
            }
        });
    }
}

pub(crate) fn early_start() {
    update(|b| {
        b.early_start = now();
        b.probe_at = b.early_start;
    });
}

pub(crate) fn opaque(index: usize, first: u8, mask: u32) {
    update(|b| {
        b.block_slot = index;
        b.block_first = first;
        b.block_ops = mask;
    });
}

pub(crate) fn write32_slot(index: usize) {
    update(|b| b.write32_slots |= 1u64 << index);
}

impl Batch {
    fn candidate(&self, minimum: u64) -> bool {
        self.probe_at != 0 && self.early_code != 1 && self.queue == crate::queues::GRAPHICS
            && (16..=64).contains(&self.slots) && self.slots == self.immediate && self.slots == self.count as usize
            && self.probe_ready > 0 && self.probe_ready < self.slots
            && self.all.saturating_sub(self.probe_at) >= minimum
    }
}

// Only the first ordinary, uncut, immediate submit may transfer metadata
// for this event. Do not retain a TLS borrow while inspecting the lists.
pub(crate) fn review(snapshot: impl FnOnce() -> retro::Snapshot) {
    if OUT.get().is_none() { return; }
    static ONE_MS: OnceLock<u64> = OnceLock::new();
    let minimum = *ONE_MS.get_or_init(|| {
        let mut frequency = 0;
        // SAFETY: valid output pointer as in write_trace.
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency) };
        (frequency as u64).div_ceil(1000).max(1)
    });
    if !STATE.with_borrow(|s| s.depth == 1 && s.batch.snapshot.is_none() && s.batch.candidate(minimum)) {
        return;
    }
    let start = now();
    let data = Box::new(snapshot());
    update(|b| {
        b.snapshot = Some(data);
        b.snapshot_ticks = now() - start;
    });
}

pub(crate) fn early_result(code: u64) {
    update(|b| {
        b.early_code = code;
        b.early_end = now();
        b.early_calls = b.calls;
    });
}

// For early sends the final ordered readiness array is populated after
// the first ExecuteCommandLists. Preserve the actual time of the decision.
pub(crate) fn early_prep(n: usize, lock: u64, acquired: u64, prefix: usize) -> Option<Prep> {
    OUT.get()?;
    update(|b| {
        b.prep = b.early_start;
        b.queue = crate::queues::GRAPHICS;
        b.immediate = n;
        b.lock = lock;
        b.acquired = acquired;
        b.plan = now();
        b.groups = 2;
        b.prefix = prefix;
    });
    Some(Prep)
}

pub(crate) fn early_tail() {
    if OUT.get().is_none() { return; }
    STATE.with_borrow_mut(|s| {
        if s.depth == 1 {
            s.batch.prefix_ready = s.ready(s.batch.prefix);
            s.batch.half = s.ready(s.batch.slots.div_ceil(2));
        }
    });
}

pub(crate) struct Prep;
pub(crate) fn prep(queue: usize, n: usize) -> Option<Prep> {
    OUT.get()?;
    update(|b| {
        b.prep = now();
        b.queue = queue;
        b.immediate = n;
    });
    Some(Prep)
}

impl Drop for Prep {
    fn drop(&mut self) {
        update(|b| b.prep_end = now());
    }
}

pub(crate) fn acquired(start: u64) {
    update(|b| {
        b.lock = start;
        b.acquired = now();
    });
}

pub(crate) fn planned(prefix: usize, groups: usize) {
    if OUT.get().is_none() {
        return;
    }
    STATE.with_borrow_mut(|s| {
        if s.depth != 1 {
            return;
        }
        s.batch.plan = now();
        s.batch.groups = groups;
        s.batch.prefix = prefix;
        s.batch.prefix_ready = s.ready(prefix);
        s.batch.half = s.ready(s.batch.slots.div_ceil(2));
    });
}

fn sending(queue: usize, f: impl FnOnce(&mut Batch)) {
    update(|b| {
        if b.plan != 0 && b.prep_end == 0 && b.queue == queue {
            f(b);
        }
    });
}

pub(crate) fn copy_ordered(queue: usize, start: u64) {
    if start != 0 {
        sending(queue, |b| b.copy_ticks += now() - start);
    }
}

pub(crate) fn executed(queue: usize, start: u64, lists: usize, helper: bool) {
    if start == 0 {
        return;
    }
    let end = now();
    detail::executed(queue, helper, lists, start, end);
    sending(queue, |b| {
        b.calls += 1;
        if b.calls == 1 {
            b.first_exec = start;
        }
        if b.calls == 2 {
            b.second_exec = start;
        }
        b.last_return = end;
        b.exec_ticks += end - start;
    });
}

pub(crate) fn signalled(queue: usize, value: u64) {
    sending(queue, |b| b.fence = value);
}

fn write_trace(rx: Receiver<Event>, mut w: impl Write, mut groups: impl Write) -> io::Result<()> {
    let mut frequency = 0;
    // SAFETY: valid output pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency) };
    detail::header(&mut groups, frequency)?;
    writeln!(w, "#qpc_hz\t{frequency}")?;
    writeln!(w, "#P\tframe\tpresents\tat\tinterval_us\tdropped")?;
    writeln!(
        w,
        "#S\tid\tframe\tpresents\ttid\tcount\tstart\tpending\tfinish_start\tfinish_end\tworker_wait\tslots\tat_entry\tfirst\thalf\tall\tlast_index\tlast_tid\tprep\tqueue\timmediate\tlock\tacquired\tplan\tgroups\tprefix\tprefix_ready\tcopy_ticks\tcalls\tfirst_exec\tsecond_exec\tlast_return\texec_ticks\tfence\tprep_end\tend\tearly_start\tearly_code\tearly_end\tearly_calls\tprobe_at\tprobe_ready\topen_ops\tblock_slot\tblock_first\tblock_ops\tsnapshot_ticks\treview_ticks\tretro_plan\tweight\ttarget\ttarget_slot\ttried_bits\twork_bits\tsafe_bits\tstrict_bits\tconflicts\tsetup_slots\teffect_slots\tkeep_slots\twrite_slots\tshared_slots\tcopy_slots\trun_slots\twrite32_slots"
    )?;
    w.flush()?;
    // Drain in bursts instead of waking a sleeping consumer for every submit.
    loop {
        match rx.try_recv() {
            Ok(Event::Detail(row)) => row.write(&mut groups)?,
            Ok(Event::Present { frame, presents, at, interval_us, dropped }) => {
                writeln!(w, "P\t{frame}\t{presents}\t{at}\t{interval_us}\t{dropped}")?;
            }
            Ok(Event::Submit(b)) => {
                let (r, ticks) = if let Some(snapshot) = b.snapshot.as_ref() {
                    let start = now();
                    let result = snapshot.report(b.probe_ready, b.prefix);
                    (result, now() - start)
                } else {
                    (retro::Report::default(), 0)
                };
                write!(w, "S")?;
                for v in [
                    b.id,
                    b.frame,
                    b.presents,
                    b.tid.into(),
                    b.count.into(),
                    b.start,
                    b.pending as u64,
                    b.finish_start,
                    b.finish_end,
                    b.worker_wait,
                    b.slots as u64,
                    b.at_entry as u64,
                    b.first,
                    b.half,
                    b.all,
                    b.last_index as u64,
                    b.last_tid.into(),
                    b.prep,
                    b.queue as u64,
                    b.immediate as u64,
                    b.lock,
                    b.acquired,
                    b.plan,
                    b.groups as u64,
                    b.prefix as u64,
                    b.prefix_ready,
                    b.copy_ticks,
                    b.calls.into(),
                    b.first_exec,
                    b.second_exec,
                    b.last_return,
                    b.exec_ticks,
                    b.fence,
                    b.prep_end,
                    b.end,
                    b.early_start,
                    b.early_code,
                    b.early_end,
                    b.early_calls.into(),
                    b.probe_at,
                    b.probe_ready as u64,
                    b.open_ops.into(),
                    b.block_slot as u64,
                    b.block_first.into(),
                    b.block_ops.into(),
                    b.snapshot_ticks,
                    ticks,
                    r.plan,
                    r.total,
                    r.target,
                    r.reached,
                    r.tried,
                    r.useful,
                    r.safe,
                    r.strict,
                    r.conflicts,
                    r.setup,
                    r.effect,
                    r.keep,
                    r.writes,
                    r.shared,
                    r.copies,
                    r.run,
                    b.write32_slots,
                ] {
                    write!(w, "\t{v}")?;
                }
                writeln!(w)?;
            }
            Err(mpsc::TryRecvError::Empty) => {
                groups.flush()?;
                w.flush()?;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(mpsc::TryRecvError::Disconnected) => { groups.flush()?; return w.flush(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_schema_matches_both_event_types() {
        let (tx, rx) = mpsc::sync_channel(2);
        publish(&tx, Event::Submit(Batch { id: 8, end: 100, ..Batch::default() }));
        publish(&tx, Event::Present { frame: 2, presents: 3, at: 101, interval_us: 33333, dropped: 0 });
        drop(tx);
        let mut bytes = vec![];
        write_trace(rx, &mut bytes, io::sink()).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<_> = text.lines().collect();
        for (header, row) in [(2, 3), (1, 4)] {
            assert_eq!(lines[header].split('\t').count(), lines[row].split('\t').count());
        }
        let fields: std::collections::HashMap<_, _> = lines[2].split('\t').zip(lines[3].split('\t')).collect();
        assert_eq!((fields["id"], fields["end"], fields["retro_plan"]), ("8", "100", "0"));
        assert_eq!(lines[4], "P\t2\t3\t101\t33333\t0");
    }

    #[test]
    fn probe_time_gates_include_open_slots_past_the_first_hole() {
        let mut s = State::new();
        s.batch = Batch { count: 16, start: 5, probe_at: 20, immediate: 16, queue: crate::queues::GRAPHICS, ..Batch::default() };
        for i in 0..16 {
            let at = match i { 1 => 20, 3 => 30, 7 => 25, _ => 10 };
            s.push_ops(Some(Ready { at, tid: 2 }), 1 << i);
        }
        assert_eq!((s.batch.probe_ready, s.batch.open_ops), (3, 0x88));
        assert!(s.batch.candidate(10));
        assert!(!s.batch.candidate(11));
        s.batch.immediate = 15;
        assert!(!s.batch.candidate(10));
        s.batch.immediate = 16;
        s.batch.early_code = 1;
        assert!(!s.batch.candidate(10));
    }

    #[test]
    fn ready_in_order_even_if_translation_finishes_out_of_order() {
        let mut s = State::new();
        s.batch.start = 100;
        s.push(None);
        for at in [91, 145, 110, 155, 125] {
            s.push(Some(Ready { at, tid: at as u32 }));
        }
        assert_eq!(s.batch.at_entry, 2);
        assert_eq!(s.ready(1), 100);
        assert_eq!(s.ready(4), 145);
        assert_eq!(s.ready(6), 155);
        assert_eq!((s.batch.last_index, s.batch.last_tid), (5, 155));
    }

    #[test]
    fn no_stale_or_truncated_prefix_after_reuse() {
        let mut s = State::new();
        for at in 1..=LIMIT + 2 {
            s.push(Some(Ready { at: at as u64, tid: 1 }));
        }
        assert_eq!(s.ready(LIMIT + 1), 0);
        assert_eq!(s.ready(LIMIT + 2), (LIMIT + 2) as u64);
        s.batch = Batch { start: 17, ..Batch::default() };
        s.push(None);
        assert_eq!(s.ready(1), 17);
        assert_eq!(s.ready(2), 0);
    }
}
