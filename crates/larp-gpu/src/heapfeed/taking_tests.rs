//! Bytes taken with the feed's lock let go ([`Taking`]): the feed's own
//! queue, arenas and drain, with upload memory that has no host behind it
//! (`crate::staging::fake`). The drains here are for submission 0, which has
//! always finished: nothing but the pieces that wait keeps an arena.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use super::*;
use crate::staging::fake::{self, Upload};

const MIB: usize = 1 << 20;

/// Long enough for a drain that does not wait to come back.
const SOON: Duration = Duration::from_millis(100);

/// Title memory of `len` bytes, each `byte`.
fn title(len: usize, byte: u8) -> Vec<AtomicU8> {
    (0..len).map(|_| AtomicU8::new(byte)).collect()
}

/// Title bytes `[from, to)` of `title` queued, in `made` where there is some.
fn queue(feed: &mut Feed, title: &[AtomicU8], from: usize, to: usize, made: Option<Made>) -> Result<Owed, Want> {
    let start = title.as_ptr() as usize;
    let mut made = made;
    feed.queue(start, start + title.len(), start + from, start + to, &mut made).map(|owed| owed.expect("no check in a test"))
}

/// What a drained copy would send, read as plain memory: only the drain
/// orders this read after the takers' writes.
fn sent(upload: &Upload, q: &Queued) -> Vec<u8> {
    let piece = &upload.bytes[q.offset as usize..][..q.len as usize];
    let mut bytes = vec![0; piece.len()];
    // SAFETY: the piece's bytes; its copy is drained, so no one writes them.
    unsafe { std::ptr::copy_nonoverlapping(piece.as_ptr().cast(), bytes.as_mut_ptr(), bytes.len()) };
    bytes
}

/// Every idle arena but the current one is given back.
fn trim(feed: &mut Feed) -> usize {
    feed.staging.trim(u64::MAX, 0);
    feed.staging.trim(u64::MAX, u64::MAX).len()
}

fn snapshot(feed: &mut Feed, at: u64, bytes: &[u8]) {
    let scratch_off = feed.scratch.len() as u32;
    take_append(bytes.as_ptr() as usize, &mut feed.scratch, bytes.len());
    feed.pending_small.push(SmallWrite { at, scratch_off, len: bytes.len() as u32 });
}

#[test]
fn append_preserves_prefix_and_exact_bytes_through_growth() {
    let source: Vec<u8> = (0..8192).map(|i| (i * 73 + 31) as u8).collect();
    let mut dst = vec![1, 7, 11];
    let mut expected = dst.clone();
    for len in [0, 1, 1024, 1025, 4095, 4096] {
        for offset in [1, 15, 4095] {
            let bytes = &source[offset..offset + len];
            take_append(bytes.as_ptr() as usize, &mut dst, len);
            expected.extend_from_slice(bytes);
            assert_eq!(dst, expected);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn append_discards_partial_page_reads_and_recovers() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
    };
    // SAFETY: both pages belong to this allocation. Only the first stays readable.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 8192, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    assert!(!base.is_null());
    let mut old = 0;
    // SAFETY: the two disjoint ranges are each one page in the allocation.
    unsafe {
        base.cast::<u8>().write_bytes(0xad, 4096);
        assert_ne!(VirtualProtect(base.cast::<u8>().add(4096).cast(), 4096, PAGE_NOACCESS, &mut old), 0);
    }
    let mut dst = vec![0x4c; 13];
    let mut expected = dst.clone();
    for (back, len) in [(0, 1), (63, 1024), (97, 1025), (2049, 4096)] {
        take_append(base as usize + 4096 - back, &mut dst, len);
        expected.resize(expected.len() + len, 0);
        assert_eq!(dst, expected);
        take_append(base as usize + 4096 - 97, &mut dst, 97);
        expected.extend_from_slice(&[0xad; 97]);
        assert_eq!(dst, expected);
    }
    // SAFETY: no outstanding reads. Release the original reservation as a whole.
    unsafe { VirtualFree(base, 0, MEM_RELEASE) };
}

#[test]
fn batch_matches_scalar_bytes_alignment_overlap_and_trim() {
    let memory = title(256, 7);
    let start = memory.as_ptr() as usize;
    let run = |batch| {
        let mut feed = Feed::new();
        let (made, upload) = fake::arena();
        feed.cards_own.push((start + 18, start + 24));
        snapshot(&mut feed, 32, &[8; 17]);
        snapshot(&mut feed, 0, &[1, 2, 3, 4]);
        snapshot(&mut feed, 2, &[5, 6]);
        snapshot(&mut feed, 8, &[9]);
        snapshot(&mut feed, 96, &[10]);
        assert!(feed.flush_snapshots(&mut Some(made), start, 32, batch).is_ok());
        let q = feed.drain(&Unfinished::new(), Vec::new(), 5);
        assert_eq!(q.len(), 3);
        assert_eq!(sent(&upload, &q[0]), [1, 2, 5, 6, 7, 7, 7, 7, 9]);
        assert_eq!([q[0].offset, q[1].offset, q[2].offset], [0, 16, 48]);
        assert!(q.windows(2).all(|p| p[0].seq < p[1].seq));
        assert_eq!(upload.references.load(SeqCst), if batch { 2 } else { 4 });
        let (kept, trimmed) = trim_sent_copies(q, start, &[(start + 35, start + 38)]);
        assert!(trimmed);
        drop(feed);
        assert_eq!(kept.len(), 4);
        assert_eq!(upload.references.load(SeqCst), if batch { 1 } else { 4 });
        let copies: Vec<_> = kept.iter().map(|q| (q.at, q.offset, q.pieces, sent(&upload, q))).collect();
        drop(kept);
        assert_eq!(upload.references.load(SeqCst), 0);
        copies
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn batch_publishes_all_aligned_offsets_from_a_nonzero_base() {
    let mut feed = Feed::new();
    let (made, upload) = fake::arena();
    let prefix = feed.staging.cut_from(19, &mut Some(made)).ok().unwrap();
    feed.staging.taken(prefix.arena, 0);
    drop(prefix);

    // Alternate exact and padded pieces, recorded in reverse address order.
    let lengths = [1, 16, 17, 63, 64, 65];
    for i in (0..732).rev() {
        snapshot(&mut feed, (i * 128) as u64, &[i as u8; 65][..lengths[i % lengths.len()]]);
    }
    assert!(feed.flush_snapshots(&mut None, 0, 0, true).is_ok());
    let copies = feed.drain(&Unfinished::new(), Vec::new(), 5);
    assert_eq!(copies.len(), 732);
    assert!(copies.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    let mut offset = 32;
    for (i, copy) in copies.iter().enumerate() {
        let len = lengths[i % lengths.len()];
        assert_eq!((copy.at, copy.offset, copy.pieces), ((i * 128) as u64, offset, 1));
        assert_eq!(sent(&upload, copy), [i as u8; 65][..len]);
        offset += len.next_multiple_of(16) as u64;
    }
    drop(feed);
    assert_eq!(upload.references.load(SeqCst), 1);
    drop(copies);
    assert_eq!(upload.references.load(SeqCst), 0);
}

#[test]
fn batch_retries_only_the_suffix_after_an_exact_arena_fill() {
    let mut feed = Feed::new();
    let (made, first) = fake::arena();
    let mut made = Some(made);
    let max = crate::staging::ARENA_PIECE_MOST;
    for len in [max, max, max, max - 32] {
        let p = feed.staging.cut_from(len, &mut made).ok().unwrap();
        feed.staging.taken(p.arena, 0);
    }
    for i in [3, 0, 1, 2] {
        snapshot(&mut feed, i * 32, &[i as u8; 3]);
    }
    assert!(feed.flush_snapshots(&mut None, 0, 0, true).is_err());
    // The coalescer sorts by destination. Capture order lives in scratch_off.
    let pending: Vec<_> = feed.pending_small.iter().map(|w| (w.at, w.scratch_off)).collect();
    assert_eq!(pending, [(64, 9), (96, 0)]);
    snapshot(&mut feed, 97, &[55]);
    assert_eq!(feed.queued.len(), 2);
    assert_eq!(first.references.load(SeqCst), 2);
    let (next, second) = fake::arena();
    assert!(feed.flush_snapshots(&mut Some(next), 0, 0, true).is_ok());
    assert_eq!(trim(&mut feed), 0);
    let q = feed.drain(&Unfinished::new(), Vec::new(), 7);
    assert_eq!(q.len(), 4);
    for (i, copy) in q.iter().enumerate() {
        assert_eq!(copy.at, i as u64 * 32);
        assert_eq!(copy.arena, Some(i / 2));
        let expected = if i == 3 { [3, 55, 3] } else { [i as u8; 3] };
        assert_eq!(sent(if i < 2 { &first } else { &second }, copy), expected);
    }
    assert_eq!(trim(&mut feed), 1);
    assert_eq!(first.references.load(SeqCst), 1);
    drop(q);
    assert_eq!(first.references.load(SeqCst), 0);
}

#[test]
fn batch_does_not_extend_an_independent_upload() {
    let mut feed = Feed::new();
    let (made, upload) = fake::own(64);
    snapshot(&mut feed, 0, &[1, 2]);
    snapshot(&mut feed, 32, &[3, 4]);
    assert!(feed.flush_snapshots(&mut Some(made), 0, 0, true).is_err());
    assert_eq!(feed.pending_small.len(), 1);
    assert!(feed.queued[0].arena.is_none());
    assert_eq!(sent(&upload, &feed.queued[0]), [1, 2]);
    drop(feed);
    assert_eq!(upload.references.load(SeqCst), 0);
}

/// A delayed taker: a drain does not come back, the arena is neither cut from
/// again nor given back, and the bytes arrive in it; then all of it happens.
#[test]
fn an_arena_is_kept_until_the_taking_has_ended() {
    let feed = Mutex::new(Feed::new());
    let unfinished = Unfinished::new();
    let title = title(4 * MIB, 7);
    let (made, first) = fake::arena();

    let mut held = feed.lock().unwrap();
    let owed = queue(&mut held, &title, 0, 4 * MIB, Some(made)).ok().unwrap();
    let taking = unfinished.begin(&mut held, owed);
    // The arena's other three pieces, their bytes taken.
    for _ in 0..3 {
        queue(&mut held, &title, 0, 4 * MIB, None).ok().unwrap().take();
    }
    // Full, and not begun again: another is wanted.
    assert!(queue(&mut held, &title, 0, 16, None).is_err());
    let (made, _second) = fake::arena();
    queue(&mut held, &title, 0, 16, Some(made)).ok().unwrap().take();
    // No longer the current one, and not given back.
    assert_eq!(trim(&mut held), 0);
    drop(held);

    std::thread::scope(|s| {
        let (done, drained) = channel();
        let (feed, unfinished) = (&feed, &unfinished);
        s.spawn(move || {
            let mut held = feed.lock().unwrap();
            let queued = held.drain(unfinished, Vec::new(), 0);
            done.send(queued).unwrap();
        });
        assert!(matches!(drained.recv_timeout(SOON), Err(RecvTimeoutError::Timeout)), "drained under a taker");
        assert!(first.references.load(SeqCst) > 0);
        taking.take();
        let queued = drained.recv().unwrap();
        assert_eq!(queued.len(), 5);
        assert!(sent(&first, &queued[0]).iter().all(|&b| b == 7));
    });

    // Nothing waits in it now: the same calls give it back.
    assert_eq!(trim(&mut feed.lock().unwrap()), 1);
    assert_eq!(first.references.load(SeqCst), 0);
}

/// The same for a buffer of its own, which only its queued copy holds.
#[test]
fn a_buffer_of_its_own_is_kept_until_the_taking_has_ended() {
    let feed = Mutex::new(Feed::new());
    let unfinished = Unfinished::new();
    let title = title(5 * MIB, 9);
    let (made, upload) = fake::own(5 * MIB as u64);

    let mut held = feed.lock().unwrap();
    let owed = queue(&mut held, &title, 0, 5 * MIB, Some(made)).ok().unwrap();
    let taking = unfinished.begin(&mut held, owed);
    drop(held);

    std::thread::scope(|s| {
        let (done, drained) = channel();
        let (feed, unfinished, upload) = (&feed, &unfinished, &upload);
        s.spawn(move || {
            let queued = feed.lock().unwrap().drain(unfinished, Vec::new(), 0);
            assert!(sent(upload, &queued[0]).iter().all(|&b| b == 9));
            drop(queued);
            done.send(()).unwrap();
        });
        assert!(matches!(drained.recv_timeout(SOON), Err(RecvTimeoutError::Timeout)), "drained under a taker");
        assert_eq!(upload.references.load(SeqCst), 1);
        taking.take();
        drained.recv().unwrap();
    });
    assert_eq!(upload.references.load(SeqCst), 0);
}

/// The count falls on every way out of a taking, each time after the last use
/// of the upload memory, and a drain then comes back.
#[test]
fn the_count_falls_on_every_way_out() {
    let feed = Mutex::new(Feed::new());
    let unfinished = Unfinished::new();
    let title = title(64, 3);
    let (made, _upload) = fake::arena();
    let mut made = Some(made);
    let mut begin = || {
        let mut held = feed.lock().unwrap_or_else(|e| e.into_inner());
        let owed = queue(&mut held, &title, 0, 64, made.take()).ok().unwrap();
        let taking = unfinished.begin(&mut held, owed);
        assert_eq!(unfinished.0.load(SeqCst), 1);
        taking
    };
    let ended = |way: &str| {
        assert_eq!(unfinished.0.load(SeqCst), 0, "{way}");
        let mut held = feed.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(held.drain(&unfinished, Vec::new(), 0).len(), 1, "{way}");
    };

    begin().take();
    ended("taken");

    // Counted through the whole of the copy.
    begin().take_by(|src, dst, len| {
        take(src, dst, len);
        assert_eq!(unfinished.0.load(SeqCst), 1);
    });
    ended("taken, counted to the end");

    let taking = begin();
    let early = |taking: Taking<'_>, leave: bool| {
        if leave {
            return;
        }
        taking.take();
    };
    early(taking, true);
    ended("returned before the bytes were taken");

    let taking = begin();
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        taking.take_by(|src, dst, len| {
            take(src, dst, len / 2);
            panic!("a test's: in the copy");
        })
    }));
    assert!(unwound.is_err());
    ended("unwound in the copy");

    let taking = begin();
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let _taking = taking;
        panic!("a test's: before the copy");
    }));
    assert!(unwound.is_err());
    ended("unwound before the copy");

    // Under the lock, which is poisoned: `feed()` goes on with it all the same.
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let mut held = feed.lock().unwrap();
        let owed = queue(&mut held, &title, 0, 64, None).ok().unwrap();
        let _taking = unfinished.begin(&mut held, owed);
        panic!("a test's: before the lock was let go");
    }));
    assert!(unwound.is_err() && feed.is_poisoned());
    ended("unwound under the lock");
}

/// Many takers end before one drain, which then reads what each of them wrote.
/// The writes and the reads are plain and the threads share nothing else that
/// orders them: the count alone does, for every taker and not only the last.
/// Processors of this kind hide a missing order; Miri does not (`cargo miri
/// test -p larp-gpu --lib every_takers_plain_writes`).
#[test]
fn a_drain_sees_every_takers_plain_writes() {
    const TAKERS: usize = 4;
    const LEN: usize = 64;
    for round in 0..if cfg!(miri) { 2 } else { 500 } {
        let feed = Mutex::new(Feed::new());
        let unfinished = Unfinished::new();
        let titles: Vec<_> = (0..TAKERS).map(|t| title(LEN, (round + t + 1) as u8)).collect();
        let mut uploads = Vec::new();
        std::thread::scope(|s| {
            // All begun, then all let go: they end in any order.
            let mut held = feed.lock().unwrap();
            for title in &titles {
                let (made, upload) = fake::own(LEN as u64);
                uploads.push(upload);
                let owed = queue(&mut held, title, 0, LEN, Some(made)).ok().unwrap();
                let taking = Sent(unfinished.begin(&mut held, owed));
                s.spawn(move || {
                    let taking = taking;
                    let Sent(taking) = taking;
                    if cfg!(miri) {
                        // SAFETY: the title's bytes and the piece's, both of
                        // `len` bytes (the copy routine is assembly).
                        taking.take_by(|src, dst, len| unsafe {
                            std::ptr::copy_nonoverlapping(src as *const u8, dst, len)
                        });
                    } else {
                        taking.take();
                    }
                });
            }
            let queued = held.drain(&unfinished, Vec::new(), 0);
            // Before the threads are joined, which would order it all.
            for (t, (q, upload)) in queued.iter().zip(&uploads).enumerate() {
                assert_eq!(sent(upload, q), [(round + t + 1) as u8; LEN]);
            }
        });
    }
}

/// A taking handed to another thread, as no announcement does.
struct Sent<'a>(Taking<'a>);

// SAFETY: its upload memory is written by whoever has it, and no one else.
unsafe impl Send for Sent<'_> {}

/// Two announcements of the same bytes, the first taken last: the queue keeps
/// the order of the places, each copy holds the bytes as they were when it
/// took them, and the last has every write announced before it.
#[test]
fn a_late_taker_keeps_its_place_before_a_later_announcement() {
    let mut feed = Feed::new();
    let unfinished = Unfinished::new();
    let title = title(96, 1);
    let write = |from: usize, to: usize, byte: u8| title[from..to].iter().for_each(|b| b.store(byte, SeqCst));
    let (made, upload) = fake::arena();

    write(0, 64, 2);
    let owed = queue(&mut feed, &title, 0, 64, Some(made)).ok().unwrap();
    let first = unfinished.begin(&mut feed, owed);
    write(32, 96, 3);
    let owed = queue(&mut feed, &title, 32, 96, None).ok().unwrap();
    let second = unfinished.begin(&mut feed, owed);

    second.take();
    // Written, and announced by neither: the first still takes it, the second
    // has taken its bytes.
    write(0, 96, 4);
    first.take();

    let queued = feed.drain(&unfinished, Vec::new(), 0);
    assert_eq!(queued.iter().map(|q| (q.at, q.len)).collect::<Vec<_>>(), [(0, 64), (32, 64)]);
    assert_eq!(sent(&upload, &queued[0]), [4; 64]);
    assert_eq!(sent(&upload, &queued[1]), [3; 64]);
}

/// Two announcements that touch, joined into one copy, the first one's bytes
/// still being taken: a drain waits for them, the copy has both, and both
/// pieces stop waiting in the arena, which is then given back.
#[test]
fn a_joined_copy_waits_for_each_of_its_takers() {
    let feed = Mutex::new(Feed::new());
    let unfinished = Unfinished::new();
    let title = title(8 * MIB, 5);
    let (made, upload) = fake::arena();

    let mut held = feed.lock().unwrap();
    let owed = queue(&mut held, &title, 0, 4 * MIB, Some(made)).ok().unwrap();
    let first = unfinished.begin(&mut held, owed);
    let owed = queue(&mut held, &title, 4 * MIB, 8 * MIB, None).ok().unwrap();
    let second = unfinished.begin(&mut held, owed);
    assert_eq!(held.queued.len(), 1, "not joined");
    // The arena's other two pieces; then it is no longer the current one.
    for _ in 0..2 {
        queue(&mut held, &title, 0, 4 * MIB, None).ok().unwrap().take();
    }
    let (made, _second) = fake::arena();
    queue(&mut held, &title, 0, 16, Some(made)).ok().unwrap().take();
    drop(held);
    second.take();

    std::thread::scope(|s| {
        let (done, drained) = channel();
        let (feed, unfinished) = (&feed, &unfinished);
        s.spawn(move || {
            let queued = feed.lock().unwrap().drain(unfinished, Vec::new(), 0);
            done.send(queued).unwrap();
        });
        assert!(matches!(drained.recv_timeout(SOON), Err(RecvTimeoutError::Timeout)), "drained under a taker");
        first.take();
        let queued = drained.recv().unwrap();
        assert_eq!((queued[0].at, queued[0].len, queued[0].pieces), (0, 8 * MIB as u64, 2));
        assert!(sent(&upload, &queued[0]).iter().all(|&b| b == 5));
    });

    assert_eq!(trim(&mut feed.lock().unwrap()), 1);
    assert_eq!(upload.references.load(SeqCst), 0);
}

/// One writer fewer when it goes, also where it fails: the drain ends.
struct Left<'a>(&'a AtomicUsize);

impl Drop for Left<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

/// Threads write and announce overlapping ranges while others' bytes are
/// still being taken, late and in halves, and a drain runs all the time.
/// Bytes only grow, so a copy that missed a write announced before it, a
/// piece sent half taken and a copy out of its order are all seen.
#[test]
fn overlapping_announcements_with_late_takers_all_arrive() {
    const THREADS: usize = 6;
    const ROUNDS: usize = 250;
    const BYTES: usize = 4096;
    for pass in 0..4 {
        let title = title(BYTES, 0);
        let (made, upload) = fake::arena();
        let unfinished = Unfinished::new();
        let mut feed = Feed::new();
        queue(&mut feed, &title, 0, 1, Some(made)).ok().unwrap().take();
        feed.drain(&unfinished, Vec::new(), 0);
        // Under the one lock, beside the feed: what each place must hold at
        // least, the title's bytes when it was queued.
        let locked = Mutex::new((feed, Vec::<(u64, usize, Vec<u8>)>::new()));
        let (writing, late) = (AtomicUsize::new(THREADS), AtomicUsize::new(0));
        let mut over = false;
        let mut card = vec![0u8; BYTES];
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let (title, locked, unfinished, writing, late) = (&title, &locked, &unfinished, &writing, &late);
                s.spawn(move || {
                    let _left = Left(writing);
                    let mut seed = ((pass * THREADS + t + 1) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let mut random = move |below: usize| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        (seed >> 32) as usize % below
                    };
                    for round in 1..=ROUNDS {
                        let from = random(BYTES - 512);
                        let to = from + 1 + random(512);
                        for b in &title[from..to] {
                            b.fetch_max(round as u8, SeqCst);
                        }
                        let mut held = locked.lock().unwrap();
                        let (feed, least) = &mut *held;
                        let owed = queue(feed, title, from, to, None).ok().unwrap();
                        let seq = feed.queued.last().unwrap().seq;
                        least.push((seq, from, title[from..to].iter().map(|b| b.load(SeqCst)).collect()));
                        let taking = unfinished.begin(feed, owed);
                        drop(held);
                        match random(8) {
                            0 => {
                                late.fetch_add(1, SeqCst);
                                taking.take_by(|src, dst, len| {
                                    std::thread::sleep(Duration::from_micros(200));
                                    take(src, dst, len / 2);
                                    std::thread::sleep(Duration::from_micros(200));
                                    // SAFETY: the second half of the piece.
                                    take(src + len / 2, unsafe { dst.add(len / 2) }, len - len / 2);
                                });
                            }
                            1 => {
                                std::thread::yield_now();
                                taking.take();
                            }
                            _ => taking.take(),
                        }
                    }
                });
            }
            let mut places = 0;
            while !over {
                // Asked before the drain: what was announced by then is in it.
                over = writing.load(SeqCst) == 0;
                let mut held = locked.lock().unwrap();
                let (feed, least) = &mut *held;
                let queued = feed.drain(&unfinished, Vec::new(), 0);
                let least = std::mem::take(least);
                let mut waiting = least.iter().peekable();
                for q in &queued {
                    let bytes = sent(&upload, q);
                    // A padded or gap-filled copy can hold several announcements and
                    // additional bytes. Check each announcement at its title address.
                    while let Some((_, from, minimum)) = waiting.next_if(|(seq, _, _)| *seq == q.seq) {
                        let offset = from.checked_sub(q.at as usize).unwrap();
                        let actual = &bytes[offset..offset + minimum.len()];
                        assert!(actual.iter().zip(minimum).all(|(b, l)| b >= l), "a write announced before its place is missing");
                        places += 1;
                    }
                    card[q.at as usize..][..bytes.len()].copy_from_slice(&bytes);
                }
                assert!(waiting.next().is_none());
                drop(held);
                std::thread::yield_now();
            }
            assert_eq!(places, THREADS * ROUNDS);
        });
        assert!(late.load(SeqCst) > 0);
        let now: Vec<u8> = title.iter().map(|b| b.load(SeqCst)).collect();
        assert!(card == now, "the copies in the queue's order are not the title's bytes");
    }
}

#[test]
fn padded_copy_and_gap_survive_draining_and_a_change_of_ownership() {
    let mut feed = Feed::new();
    let unfinished = Unfinished::new();
    let title: Vec<_> = (0..128).map(AtomicU8::new).collect();
    let at = title.as_ptr() as usize;
    feed.cards_own = vec![(at + 104, at + 112)];
    let (made, upload) = fake::arena();
    queue(&mut feed, &title, 0, 20, Some(made)).ok().unwrap().take();
    queue(&mut feed, &title, 64, 96, None).ok().unwrap().take();
    let queued = feed.drain(&unfinished, Vec::new(), 0);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].pieces, 3);
    let (kept, trimmed) = trim_sent_copies(queued, at, &[(at + 24, at + 72)]);
    assert!(trimmed);
    assert_eq!(kept.len(), 2);
    assert_eq!(sent(&upload, &kept[0]), (0..24).collect::<Vec<_>>());
    assert_eq!(sent(&upload, &kept[1]), (72..96).collect::<Vec<_>>());
    assert_eq!(kept[0].seq, kept[1].seq);
}
