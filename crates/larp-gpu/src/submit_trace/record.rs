//! Deferred-list recording costs joined by (S.id, one-based slot). This sidecar
//! leaves the existing submission and group formats unchanged. QPCs are wall
//! time, not thread CPU. Timings are inclusive and must not be added together.
use super::{Ready, STATE, now, tid};
use std::cell::RefCell;
use std::io::{self, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, SyncSender};

static OUT: OnceLock<SyncSender<Batch>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

pub(super) fn init(mut path: std::ffi::OsString) {
    if !larp_core::switch::on("LARP_RECORD_TRACE") {
        return;
    }
    path.push(".record.tsv");
    let start = || -> io::Result<()> {
        let file = std::fs::File::create_new(path)?;
        let (tx, rx) = mpsc::sync_channel::<Batch>(128);
        std::thread::Builder::new()
            .name("cnf-record-log".into())
            .spawn(move || {
                if let Err(e) = write_trace(rx, io::BufWriter::with_capacity(256 * 1024, file)) {
                    tracing::warn!(error = %e, "recording trace stopped");
                }
            })?;
        let _ = OUT.set(tx);
        Ok(())
    };
    if let Err(e) = start() {
        tracing::warn!(error = %e, "recording trace unavailable");
    }
}

#[inline]
pub(crate) fn published() -> u64 {
    if OUT.get().is_some() { now() } else { 0 }
}

#[derive(Clone, Copy, Default)]
struct Cost {
    count: u32,
    ticks: u64,
    max: u64,
    at: u64,
    shader: [u8; 16],
}

impl Cost {
    fn add(&mut self, start: u64, end: u64) {
        let dt = end.saturating_sub(start);
        self.count += 1;
        self.ticks += dt;
        if dt > self.max {
            self.max = dt;
            self.at = start;
        }
    }
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Part {
    Bind,
    Lists,
    Promoted,
    View,
    Root,
    Pipeline,
    Indirect,
    Close,
    ReadLock,
    Graphics,
    Compute,
}
const LABELS: [&str; Part::Compute as usize + 1] = [
    "bind",
    "lists",
    "promoted",
    "view",
    "root",
    "pso",
    "indirect",
    "close",
    "read_lock",
    "gfx_table",
    "cs_table",
];

#[derive(Default)]
pub(crate) struct Data {
    sampled: bool,
    chunks: u32,
    words: u64,
    first_pub: u64,
    first_take: u64,
    first_begin: u64,
    first_tid: u32,
    last_pub: u64,
    last_take: u64,
    last_begin: u64,
    last_end: u64,
    last_tid: u32,
    switches: u32,
    queue: u64,
    queue_max: u64,
    feed: u64,
    setup: u64,
    active: u64,
    local: u64,
    longest: u64,
    longest_at: u64,
    longest_tid: u32,
    costs: [Cost; LABELS.len()],
    // [graphics, compute][ordinary, promoted raw, promoted typed][unchanged, sent]
    tables: [[[u32; 2]; 3]; 2],
}

impl Data {
    fn start(&mut self, published: u64, taken: u64, begin: u64, thread: u32, words: usize) {
        if self.chunks == 0 {
            self.first_pub = published;
            self.first_take = taken;
            self.first_begin = begin;
            self.first_tid = thread;
            // Scramble the timestamp so a periodic list order cannot lock the sample to one slot.
            self.sampled = published.wrapping_mul(0x9e3779b97f4a7c15) >> 61 == 0;
        } else {
            self.switches += u32::from(self.last_tid != thread);
            self.feed += published.saturating_sub(self.last_end);
        }
        // A chunk published during translation cannot be picked up until that
        // earlier chunk finishes. Only count the exposed delay here.
        let delay = taken.saturating_sub(published.max(self.last_end));
        self.queue += delay;
        self.queue_max = self.queue_max.max(delay);
        self.setup += begin.saturating_sub(taken);
        self.last_pub = published;
        self.last_take = taken;
        self.last_begin = begin;
        self.last_tid = thread;
        self.chunks += 1;
        self.words += words as u64;
    }

    fn finish(&mut self, end: u64, worker: bool) {
        self.last_end = end;
        let dt = end.saturating_sub(self.last_begin);
        self.active += dt;
        if !worker {
            self.local += dt;
        }
        if dt > self.longest {
            self.longest = dt;
            self.longest_at = self.last_begin;
            self.longest_tid = self.last_tid;
        }
    }
}

// One owner per chunk. Accumulate in the same object even when the list
// migrates between workers. No TLS borrow spans a driver or game call.
thread_local! {
    static CURRENT: RefCell<Option<Box<Data>>> = const { RefCell::new(None) };
}

pub(crate) struct Chunk {
    previous: Option<Option<Box<Data>>>,
}

impl Chunk {
    pub(crate) fn enter(data: Option<Box<Data>>, published: u64, taken: u64, words: usize) -> Self {
        let mut data = data.unwrap_or_default();
        data.start(published, taken, now(), tid(), words);
        Self {
            previous: Some(CURRENT.replace(Some(data))),
        }
    }

    pub(crate) fn finish(mut self, worker: bool) -> Option<Box<Data>> {
        let end = now();
        let mut data = CURRENT.replace(self.previous.take().unwrap_or_default());
        if let Some(d) = data.as_mut() {
            d.finish(end, worker);
        }
        data
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            CURRENT.set(previous);
        }
    }
}

#[must_use]
pub(crate) struct Span<'a>(Part, u64, Option<&'a str>);
impl Drop for Span<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.1 != 0 {
            let end = now();
            CURRENT.with_borrow_mut(|current| {
                if let Some(d) = current {
                    let cost = &mut d.costs[self.0 as usize];
                    if let Some(hash) = self.2
                        && (cost.count == 0 || end.saturating_sub(self.1) > cost.max)
                    {
                        cost.shader = hash.as_bytes().first_chunk().copied().unwrap_or_default();
                    }
                    cost.add(self.1, end);
                }
            });
        }
    }
}

#[inline]
pub(crate) fn stage(kind: Part, hash: &str) -> Span<'_> {
    Span(kind, if enabled(kind) { now() } else { 0 }, Some(hash))
}

#[inline]
pub(crate) fn pipeline(kind: Part, p: &crate::pipeline::host::HostPipeline) -> Span<'_> {
    if !enabled(kind) {
        return Span(kind, 0, None);
    }
    let shader = p
        .stages
        .iter()
        .find(|s| s.shader.stage == "pixel")
        .or_else(|| p.stages.first())
        .map(|s| s.shader.hash.as_str());
    Span(kind, now(), shader)
}

#[inline]
fn enabled(kind: Part) -> bool {
    OUT.get().is_some()
        && CURRENT.with_borrow(|d| {
            d.as_ref()
                .is_some_and(|d| d.sampled || !matches!(kind, Part::ReadLock))
        })
}

#[inline]
pub(crate) fn span(kind: Part) -> Span<'static> {
    Span(kind, if enabled(kind) { now() } else { 0 }, None)
}

#[derive(Clone, Copy)]
pub(crate) enum Origin {
    Other,
    Raw,
    // Keep the third (typed) column in the file format for comparison with 14b.
}

/// Count every lookup. Only one in eight lists times each actual driver
/// call. Skips never acquire a timestamp. The full promoted loop is timed
/// on every list, including descriptor lookup and cache hits.
#[inline]
pub(crate) fn table(compute: bool, origin: Origin, changed: bool) -> Span<'static> {
    let timed = OUT.get().is_some()
        && CURRENT.with_borrow_mut(|d| {
            let Some(d) = d else { return false };
            d.tables[compute as usize][origin as usize][changed as usize] += 1;
            changed && d.sampled
        });
    Span(
        if compute {
            Part::Compute
        } else {
            Part::Graphics
        },
        if timed { now() } else { 0 },
        None,
    )
}

pub(crate) struct Batch {
    frame: u64,
    id: u64,
    dropped: u64,
    rows: Vec<(Option<Ready>, Option<Box<Data>>)>,
}

impl Batch {
    pub(crate) fn begin() -> Option<Self> {
        OUT.get()?;
        STATE.with_borrow(|s| {
            (s.depth == 1).then(|| Self {
                frame: s.batch.frame,
                id: s.batch.id,
                dropped: LOST.load(Relaxed),
                rows: Vec::with_capacity(s.batch.count.min(256) as usize),
            })
        })
    }

    pub(crate) fn push(&mut self, ready: Option<Ready>, data: Option<Box<Data>>) {
        self.rows.push((ready, data));
    }

    pub(crate) fn send(self) {
        if let Some(out) = OUT.get()
            && out.try_send(self).is_err()
        {
            LOST.fetch_add(1, Relaxed);
        }
    }
}

fn write_trace(rx: mpsc::Receiver<Batch>, mut out: impl Write) -> io::Result<()> {
    let mut frequency = 0;
    // SAFETY: valid output pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency) };
    writeln!(out, "#qpc_hz\t{frequency}")?;
    write!(
        out,
        "#R\tid\tframe\tslot\tkind\tdropped\tclosed\tclose_tid\tsampled\tchunks\twords\tfirst_pub\tfirst_take\tfirst_begin\tfirst_tid\tlast_pub\tlast_take\tlast_begin\tlast_end\tlast_tid\tswitches\tqueue\tqueue_max\tfeed\tsetup\tactive\tlocal\tlongest\tlongest_at\tlongest_tid"
    )?;
    for label in LABELS {
        write!(out, "\t{label}_n\t{label}_ticks\t{label}_max\t{label}_at")?;
    }
    write!(
        out,
        "\tlists_shader\tpromoted_shader\tpso_shader\tindirect_shader"
    )?;
    for bp in ["gfx", "cs"] {
        for t in ["other", "raw", "typed"] {
            write!(out, "\t{bp}_{t}_hit\t{bp}_{t}_set")?;
        }
    }
    writeln!(out)?;
    out.flush()?;
    let empty = Data::default();
    let mut flush = std::time::Instant::now();
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(300)) {
            Ok(b) => {
                for (i, (ready, data)) in b.rows.into_iter().enumerate() {
                    // A direct list has no deferred work. Re-submissions share
                    // the original close stamp, but must not double-count work.
                    let kind = if ready.is_none() {
                        "direct"
                    } else if data.is_some() {
                        "record"
                    } else {
                        "reused"
                    };
                    let ready = ready.unwrap_or_default();
                    let d = data.as_deref().unwrap_or(&empty);
                    write!(
                        out,
                        "R\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        b.id,
                        b.frame,
                        i + 1,
                        kind,
                        b.dropped,
                        ready.at,
                        ready.tid
                    )?;
                    for v in [
                        u64::from(d.sampled),
                        u64::from(d.chunks),
                        d.words,
                        d.first_pub,
                        d.first_take,
                        d.first_begin,
                        u64::from(d.first_tid),
                        d.last_pub,
                        d.last_take,
                        d.last_begin,
                        d.last_end,
                        u64::from(d.last_tid),
                        u64::from(d.switches),
                        d.queue,
                        d.queue_max,
                        d.feed,
                        d.setup,
                        d.active,
                        d.local,
                        d.longest,
                        d.longest_at,
                        u64::from(d.longest_tid),
                    ] {
                        write!(out, "\t{v}")?;
                    }
                    for c in &d.costs {
                        write!(out, "\t{}\t{}\t{}\t{}", c.count, c.ticks, c.max, c.at)?;
                    }
                    for k in [Part::Lists, Part::Promoted, Part::Pipeline, Part::Indirect] {
                        let bytes = &d.costs[k as usize].shader;
                        let hash = if bytes[0] == 0 {
                            "-"
                        } else {
                            std::str::from_utf8(bytes).unwrap_or("-")
                        };
                        write!(out, "\t{hash}")?;
                    }
                    for n in d.tables.iter().flatten().flatten() {
                        write!(out, "\t{n}")?;
                    }
                    writeln!(out)?;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return out.flush(),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
        if flush.elapsed() >= std::time::Duration::from_millis(300) {
            out.flush()?;
            flush = std::time::Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapped_publications_do_not_double_count_wait_or_feed() {
        let mut d = Data::default();
        d.start(10, 15, 20, 1, 7);
        d.finish(40, true);
        d.start(25, 41, 43, 1, 11);
        d.finish(55, true);
        d.start(70, 74, 75, 2, 13);
        d.finish(95, false);
        assert_eq!(
            (d.first_pub, d.last_end, d.queue, d.feed, d.setup, d.active),
            (10, 95, 10, 15, 8, 52)
        );
        assert_eq!(
            d.last_end - d.first_pub,
            d.active + d.feed + d.setup + d.queue
        );
        assert_eq!((d.words, d.chunks, d.switches, d.local), (31, 3, 1, 20));
    }

    #[test]
    fn nested_and_unwound_chunks_restore_the_previous_list() {
        let outer = Chunk::enter(None, 1, 2, 4);
        let _ = std::panic::catch_unwind(|| {
            let _nested = Chunk::enter(None, 2, 3, 10);
            panic!("test")
        });
        let d = outer.finish(true).unwrap();
        assert_eq!(d.words, 4);
        assert!(CURRENT.with_borrow(Option::is_none));
        let next = Chunk::enter(Some(d), 3, 4, 3);
        assert_eq!(next.finish(true).unwrap().words, 7);
    }

    #[test]
    fn reports_keep_one_based_positions_and_distinguish_reuse() {
        let (tx, rx) = mpsc::sync_channel(2);
        let mut b = Batch {
            frame: 42,
            id: 90,
            dropped: 5,
            rows: Vec::new(),
        };
        b.push(None, None);
        let mut d = Box::<Data>::default();
        d.tables[1][2] = [4, 3];
        d.costs[Part::Compute as usize].add(10, 55);
        let ready = Some(Ready { at: 73, tid: 2 });
        b.push(ready, Some(d));
        b.push(ready, None);
        assert!(tx.send(b).is_ok());
        drop(tx);
        let mut out = Vec::new();
        write_trace(rx, &mut out).unwrap();
        let data = String::from_utf8(out).unwrap();
        let rows: Vec<Vec<_>> = data
            .lines()
            .skip(1)
            .map(|s| s.split('\t').collect())
            .collect();
        assert!(rows.iter().all(|r| r.len() == rows[0].len()));
        assert_eq!(&rows[2][1..8], &["90", "42", "2", "record", "5", "73", "2"]);
        assert_eq!((rows[1][4], rows[3][4]), ("direct", "reused"));
        for (k, v) in [
            ("cs_typed_hit", "4"),
            ("cs_typed_set", "3"),
            ("cs_table_ticks", "45"),
        ] {
            assert_eq!(rows[2][rows[0].iter().position(|&s| s == k).unwrap()], v);
        }
    }
}
