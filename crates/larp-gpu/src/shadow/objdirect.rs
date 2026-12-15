//! `LARP_OBJECT_DIRECT=1` (opt-in, default off; originally by Nipeno,
//! `RicerBoy/DropItLikeItsHot#289`, GPL-3.0): a buffer
//! object's copy in card memory the CPU maps (`Shadow::uploaded_copy`), and
//! the whole object written there in place at a write lock's close, where
//! that is as safe as the queued upload it replaces.
//!
//! A close's upload is queued while a copy is pending or the most recent
//! submission that can read the buffer has not finished. A shader using the
//! address directory can reach any copy published there, even a copy the
//! recording did not explicitly hold.
//! Submission publishes the reader marks before taking the owned-upload lock
//! at the cut. The lock drains direct writes already underway and makes the
//! marks visible to writers before the submitted lists can run.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use super::{OWNED_SENDS, Shadow};

pub(crate) mod prefill;

/// A copy's mark while an upload of it waits for a take.
const PENDING: u64 = u64::MAX;

/// The last submission whose shaders used the address directory.
static DIRECTORY_READER: AtomicU64 = AtomicU64::new(0);
static DIRECTORY_READERS: ReaderHistory = ReaderHistory::new();

/// Logical submissions, by host queue. The newest may be the submission
/// currently publishing its CPU-write guard, which COPY cannot wait for.
/// Only the thread holding the submission lock changes or consults these.
struct ReaderHistory {
    latest: [AtomicU64; 2],
    previous: [AtomicU64; 2],
}

impl ReaderHistory {
    const fn new() -> Self {
        Self {
            latest: [const { AtomicU64::new(0) }; 2],
            previous: [const { AtomicU64::new(0) }; 2],
        }
    }

    fn note(&self, queue: usize, number: u64) {
        let latest = self.latest[queue].load(Relaxed);
        if latest != number {
            self.previous[queue].store(latest, Relaxed);
            self.latest[queue].store(number, Relaxed);
        }
    }

    fn before(&self, number: u64) -> [u64; 2] {
        std::array::from_fn(|queue| {
            let latest = self.latest[queue].load(Relaxed);
            if latest == number { self.previous[queue].load(Relaxed) } else { latest }
        })
    }
}

/// What a buffer object's copy in card memory the CPU maps has.
pub(super) struct Direct {
    /// Where the CPU maps the copy's buffer (`len` bytes at least).
    map: usize,
    /// Eligible for return if lookup abandons the copy before publishing it.
    prefilled: bool,
    /// The newest submission that took an upload, or [`PENDING`].
    copy: AtomicU64,
    /// The newest submission with a list that holds this buffer.
    reader: AtomicU64,
    readers: ReaderHistory,
    /// Once published in the address directory, treat the buffer as reachable
    /// through it for the rest of the buffer's lifetime.
    in_directory: AtomicBool,
    /// Held while bytes are written in place (and by the check), so two
    /// closes write in turn. Taken with `OWNED_SENDS` held, in that order only.
    lock: Mutex<()>,
}

impl Direct {
    pub(super) fn new(map: *mut u8, prefilled: bool) -> Direct {
        Direct {
            map: map as usize,
            prefilled,
            copy: AtomicU64::new(0),
            reader: AtomicU64::new(0),
            readers: ReaderHistory::new(),
            in_directory: AtomicBool::new(false),
            lock: Mutex::new(()),
        }
    }

    pub(super) fn prefilled_mapping(&self) -> Option<usize> {
        self.prefilled.then_some(self.map)
    }

    fn note_reader(&self, queue: usize, number: u64) {
        // Submission is serialized. Skip stores for copies shared by several lists.
        if self.reader.load(Relaxed) != number {
            self.readers.note(queue, number);
            self.reader.store(number, Relaxed);
        }
    }

    fn may_write(&self, finished: u64, directory_reader: &AtomicU64) -> bool {
        self.copy.load(Relaxed) <= finished
            && self.reader.load(Relaxed) <= finished
            && (!self.in_directory.load(Relaxed) || directory_reader.load(Relaxed) <= finished)
    }
}

pub(crate) fn note_reader(shadow: &Shadow, queue: usize, number: u64) {
    if let Some(direct) = &shadow.object_direct {
        direct.note_reader(queue, number);
    }
}

pub(crate) fn note_directory_reader(queue: usize, number: u64) {
    DIRECTORY_READERS.note(queue, number);
    DIRECTORY_READER.store(number, Relaxed);
}

pub(crate) fn prior_directory_readers(number: u64) -> [u64; 2] {
    DIRECTORY_READERS.before(number)
}

pub(crate) fn prior_readers(shadow: &Shadow, number: u64) -> [u64; 2] {
    shadow.object_direct.as_ref().expect("mapped object upload").readers.before(number)
}

/// Called before publishing a new directory entry. An earlier directory
/// reader could reach it as soon as the entry is visible to the GPU.
pub(crate) fn note_directory_entry(shadow: &Shadow) {
    if let Some(direct) = &shadow.object_direct {
        let _sends = OWNED_SENDS.lock().unwrap_or_else(|e| e.into_inner());
        direct.in_directory.store(true, Relaxed);
    }
}

/// `LARP_OBJECT_DIRECT`: since the last line, closes written in place
/// (count, bytes), and queued instead because the marks did not allow it
/// (count, bytes).
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Mapped-object COPY batches, bytes, actual waits and unresolved reader fences.
static PROTECTED_COPIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn copied_behind_readers(bytes: u64, waits: u64, unresolved: u64) {
    PROTECTED_COPIES[0].fetch_add(1, Relaxed);
    PROTECTED_COPIES[1].fetch_add(bytes, Relaxed);
    PROTECTED_COPIES[2].fetch_add(waits, Relaxed);
    PROTECTED_COPIES[3].fetch_add(unresolved, Relaxed);
}

/// An upload of `shadow` was queued (under `OWNED_SENDS`): pending until a
/// take.
pub(super) fn queued(shadow: &Shadow) {
    if let Some(d) = &shadow.object_direct {
        d.copy.store(PENDING, Relaxed);
    }
}

/// Submission `number` took the queued uploads, `shadow`'s among them
/// (under `OWNED_SENDS`; a take empties the list).
pub(super) fn taken(shadow: &Shadow, number: u64) {
    if let Some(d) = &shadow.object_direct {
        d.copy.store(number, Relaxed);
    }
}

/// The close of a write lock on the buffer object whose copy `shadow` is in
/// card memory the CPU maps. If no queued upload of the copy is still to run
/// and no submission in flight can use it, the write is completed under
/// the owned-upload lock. False leaves the
/// caller to queue the upload.
pub(super) fn written(shadow: &Arc<Shadow>, probe: Option<&mut crate::submit_trace::uploads::Open>) -> bool {
    let (Some(d), Some(object)) = (&shadow.object_direct, &shadow.uploaded) else { return false };
    let len = shadow.len as usize;
    let sends = OWNED_SENDS.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::finished();
    let allowed = d.may_write(finished, &DIRECTORY_READER);
    // Keep the original predicate authoritative. Observe the same flight
    // under OWNED_SENDS, without consulting the hardware fence again.
    if let Some(p) = probe {
        p.acquired = crate::queue::system_timestamp();
        p.finished = finished;
        p.copy = d.copy.load(Relaxed);
        p.reader = d.reader.load(Relaxed);
        if d.in_directory.load(Relaxed) {
            p.directory = DIRECTORY_READER.load(Relaxed);
        }
    }
    if !allowed {
        drop(sends);
        COUNTS[2].fetch_add(1, Relaxed);
        COUNTS[3].fetch_add(len as u64, Relaxed);
        return false;
    }
    #[cfg(feature = "diagnostics")]
    check::written(shadow);
    let writing = d.lock.lock().unwrap_or_else(|e| e.into_inner());
    super::clear_bufobj_mirror(shadow);
    // SAFETY: the copy is mapped whole at `map`, `len` bytes at least;
    // written only under `lock`.
    let into = unsafe { std::slice::from_raw_parts_mut(d.map as *mut u8, len) };
    // Diagnostics builds' check hashes what goes up: read beside, not from
    // the copy (write-combined).
    #[cfg(feature = "diagnostics")]
    {
        let mut beside = vec![0u8; len];
        if !crate::host::read_title(shadow.start as *const u8, &mut beside) {
            beside.fill(0);
        }
        into.copy_from_slice(&beside);
        crate::bufobj::sent(object, crate::bufobj::Sent::Close, &beside);
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        if !crate::host::read_title(shadow.start as *const u8, into) {
            into.fill(0);
        }
        crate::bufobj::sent(object, crate::bufobj::Sent::Close, into);
    }
    // (Drains the write-combining buffers before the lock goes.)
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    drop(writing);
    drop(sends);
    COUNTS[0].fetch_add(1, Relaxed);
    COUNTS[1].fetch_add(len as u64, Relaxed);
    true
}

/// Diagnostics, `LARP_OBJECT_DIRECT`: buffer objects' copies written in
/// place against title memory. An object with no write lock open, still in
/// its class (no GPU writes), and no queued upload of its copy still to run
/// has a copy equal to title memory, unless the title wrote it without a
/// lock (`crate::bufobj`'s check counts those). Up to [`check::EACH`]
/// copies a submission, in turn, under each copy's lock.
#[cfg(feature = "diagnostics")]
pub(crate) mod check {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Arc, Mutex, Weak};

    use super::Shadow;

    /// Copies compared a submission at most.
    pub(crate) const EACH: usize = 16;

    /// The copies written in place so far, by address.
    static COPIES: Mutex<Vec<(usize, Weak<Shadow>)>> = Mutex::new(Vec::new());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    /// Since the last line: compared, passed over (lock open, left, upload
    /// pending), differing copies, differing bytes.
    static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

    /// `shadow` was written in place: compared from now on.
    pub(super) fn written(shadow: &Arc<Shadow>) {
        let at = Arc::as_ptr(shadow) as usize;
        let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
        if !copies.iter().any(|(a, w)| *a == at && w.strong_count() > 0) {
            copies.retain(|(_, w)| w.strong_count() > 0);
            copies.push((at, Arc::downgrade(shadow)));
        }
    }

    /// At a submission: the next copies compared.
    pub(crate) fn sweep() {
        let picked: Vec<Arc<Shadow>> = {
            let copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
            if copies.is_empty() {
                return;
            }
            let from = NEXT.fetch_add(EACH as u64, Relaxed) as usize;
            (0..EACH.min(copies.len())).filter_map(|k| copies[(from + k) % copies.len()].1.upgrade()).collect()
        };
        let finished = crate::host::finished();
        for copy in picked {
            let (Some(object), Some(d)) = (&copy.uploaded, &copy.object_direct) else { continue };
            let pending = d.copy.load(Relaxed) > finished;
            if object.lock_open() || !object.in_class() || pending {
                COUNTS[1].fetch_add(1, Relaxed);
                continue;
            }
            let len = copy.len as usize;
            let _writing = d.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut card = vec![0u8; len];
            // SAFETY: the copy is mapped whole at `map`; read only, under
            // its lock (no write in place meanwhile).
            unsafe { std::ptr::copy_nonoverlapping(d.map as *const u8, card.as_mut_ptr(), len) };
            let mut title = vec![0u8; len];
            if !crate::host::read_title(copy.start as *const u8, &mut title) {
                COUNTS[1].fetch_add(1, Relaxed);
                continue;
            }
            COUNTS[0].fetch_add(1, Relaxed);
            let differ = card.iter().zip(&title).filter(|(a, b)| a != b).count() as u64;
            if differ > 0 {
                COUNTS[2].fetch_add(1, Relaxed);
                COUNTS[3].fetch_add(differ, Relaxed);
            }
        }
    }

    /// The line, since the last one.
    pub(super) fn line() {
        let [compared, passed, copies, bytes] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed));
        if compared + passed > 0 {
            tracing::debug!(
                "buffer objects' copies written in place against title memory (LARP_OBJECT_DIRECT): {compared} compared, \
                 {passed} passed over (a lock open, left the class or an upload pending), {copies} differing ({bytes} bytes)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_cannot_be_overwritten_until_its_last_reader_finishes() {
        let direct = Direct::new(std::ptr::null_mut(), false);
        let directory_reader = AtomicU64::new(0);
        direct.copy.store(6, Relaxed);
        direct.note_reader(0, 7);
        direct.note_reader(1, 9);
        direct.note_reader(1, 9);
        assert!(!direct.may_write(7, &directory_reader));
        assert!(!direct.may_write(8, &directory_reader));
        assert!(direct.may_write(9, &directory_reader));
        direct.copy.store(PENDING, Relaxed);
        assert!(!direct.may_write(9, &directory_reader));
    }

    #[test]
    fn reader_history_preserves_prior_reader_on_each_queue() {
        let readers = ReaderHistory::new();
        readers.note(0, 7);
        readers.note(1, 9);
        readers.note(0, 12);
        readers.note(0, 12);
        assert_eq!(readers.before(12), [7, 9]);
        assert_eq!(readers.before(13), [12, 9]);

        readers.note(1, 13);
        assert_eq!(readers.before(13), [12, 9]);
        assert_eq!(readers.before(14), [12, 13]);
    }

    #[test]
    fn directory_reader_protects_only_copies_published_in_the_directory() {
        let direct = Direct::new(std::ptr::null_mut(), false);
        let directory_reader = AtomicU64::new(12);
        assert!(direct.may_write(11, &directory_reader));
        direct.in_directory.store(true, Relaxed);
        assert!(!direct.may_write(11, &directory_reader));
        assert!(direct.may_write(12, &directory_reader));
    }
}

/// `LARP_OBJECT_DIRECT`'s line with the frame line, when in use.
pub(crate) fn line(frames: f64) {
    if !crate::bufobj::direct_wanted() {
        return;
    }
    prefill::line();
    #[cfg(feature = "diagnostics")]
    check::line();
    let c: [u64; 4] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed));
    let all = c[0] + c[2];
    tracing::info!(
        "buffer objects written in place at their closes (LARP_OBJECT_DIRECT=1) per frame: {:.1} ({:.2} MB); queued \
         instead, an upload pending or a submission in flight saw it {:.1} ({:.2} MB); {:.1} % in place",
        c[0] as f64 / frames,
        c[1] as f64 / 1e6 / frames,
        c[2] as f64 / frames,
        c[3] as f64 / 1e6 / frames,
        if all == 0 { 0.0 } else { 100.0 * c[0] as f64 / all as f64 },
    );
    let [batches, bytes, waits, unresolved] = PROTECTED_COPIES.each_ref().map(|n| n.swap(0, Relaxed));
    if batches != 0 {
        tracing::info!(
            batches, bytes, waits, unresolved,
            "mapped buffer object uploads ordered behind earlier GPU readers"
        );
    }
}
