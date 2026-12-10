//! The host's command allocators, shared by the lists a thread records one
//! after another in a frame.
//!
//! D3D12's rules: an allocator backs any number of lists, but only one of
//! them may be recording at a time; it may be reset only once the card
//! runs no list recorded from it; a list may be reset onto any allocator of
//! its type once it is closed, its earlier submission still running or
//! not. Its memory grows with what is recorded and is reused, not given
//! back, at its reset.
//!
//! So an allocator is taken by a thread for the frame (`crate::queue`'s
//! presents) it is taken in, and every list that thread opens in that frame
//! records from it while no other list is recording from it (a second list
//! the thread has open at the same time takes a second allocator). Each
//! list opened on it holds a [`Lease`] until its recording is done with:
//! the list is opened again (its submission has finished by then), given
//! back once its flight has landed, or dropped. When the frame has moved on
//! and every lease is back, the allocator is reset and returned to the
//! thread that created it (or dropped if that thread has ended). Keeping
//! reset allocators affine to their thread prevents a thread that records
//! dozens of lists a frame from rotating its allocators into lighter
//! threads' pools and inflating every pool's command-buffer high-water
//! mark. The lists the card may still run hold their
//! leases, and only those: that is what keeps an allocator from being reset
//! under them, whichever thread recorded, submitted or landed them.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Graphics::Direct3D12::*;

/// Pool indices for the physical D3D12 command-list types.
pub(crate) const DIRECT: usize = 0;
pub(crate) const COPY: usize = 1;
pub(crate) const COMPUTE: usize = 2;
const KIND_COUNT: usize = 3;
const KINDS: [D3D12_COMMAND_LIST_TYPE; KIND_COUNT] = [
    D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_COMPUTE,
];

/// One thread's reset-and-free allocators, by kind (LIFO for hot reuse).
struct Home<T> {
    by_kind: Mutex<Option<[Vec<T>; KIND_COUNT]>>,
}

impl<T> Home<T> {
    fn new() -> Self {
        Self { by_kind: Mutex::new(Some(Default::default())) }
    }

    fn push(&self, kind: usize, item: T, free_count: &AtomicUsize) {
        let mut pool = self.by_kind.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(by_kind) = pool.as_mut() {
            by_kind[kind].push(item);
            free_count.fetch_add(1, Relaxed);
        }
    }

    fn pop(&self, kind: usize, free_count: &AtomicUsize) -> Option<T> {
        let mut pool = self.by_kind.lock().unwrap_or_else(|e| e.into_inner());
        let item = pool.as_mut()?[kind].pop()?;
        free_count.fetch_sub(1, Relaxed);
        Some(item)
    }

    /// Closes the pool before draining so a concurrent reaper cannot return
    /// another allocator after the owning thread has exited.
    fn close(&self, free_count: &AtomicUsize) -> [Vec<T>; KIND_COUNT] {
        let mut pool = self.by_kind.lock().unwrap_or_else(|e| e.into_inner());
        let by_kind = pool.take().unwrap_or_default();
        free_count.fetch_sub(by_kind.iter().map(Vec::len).sum(), Relaxed);
        by_kind
    }
}

/// Reset allocators currently held across all threads' [`Home`] pools.
static FREE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// One allocator and what it is used for.
struct Pooled {
    allocator: ID3D12CommandAllocator,
    kind: usize,
    home: Weak<Home<Arc<Pooled>>>,
    state: Mutex<State>,
}

// SAFETY: D3D12 allocators may be used from any thread; every use of this
// one (a list opened on it, its reset) is claimed under `state` first, so
// two threads never use it at once.
unsafe impl Send for Pooled {}
// SAFETY: as above.
unsafe impl Sync for Pooled {}

#[derive(Default)]
struct State {
    /// Leases out: lists recorded from it since its reset whose recording
    /// is not done with.
    leases: u32,
    /// One of those lists is recording.
    recording: bool,
    /// In a thread's allocators for the frame ([`Taken`]): lists may still
    /// be opened on it.
    taken: bool,
    /// The last frame a list was opened on it, for the counts.
    frame: u64,
}

impl Drop for Pooled {
    fn drop(&mut self) {
        COUNTS[ALIVE].fetch_sub(1, Relaxed);
    }
}

/// What a list holds of the allocator it was opened on, until its recording
/// is done with: dropped, it gives the allocator back.
pub(crate) struct Lease {
    /// `Some` while the lease is active; taken only by [`Lease::try_reclaim`]
    /// or [`Drop::drop`].
    pooled: Option<Arc<Pooled>>,
    /// The list is recording (opened and not closed yet).
    recording: AtomicBool,
}

impl Lease {
    /// The list was closed: the allocator may take another list.
    pub(crate) fn closed(&self) {
        if self.recording.swap(false, Relaxed)
            && let Some(pooled) = &self.pooled
        {
            lock(pooled).recording = false;
        }
    }

    fn matches_home(&self, kind: usize, home: &Weak<Home<Arc<Pooled>>>) -> bool {
        self.pooled.as_ref().is_some_and(|p| p.kind == kind && p.home.ptr_eq(home))
    }

    /// Releases a lease from this thread's pool and directly reclaims its
    /// allocator if it is exclusively idle. Other threads' leases stay queued
    /// for the reaper.
    fn try_reclaim(mut self, taken: bool) -> Option<Arc<Pooled>> {
        let pooled = self.pooled.take()?;
        let mut state = lock(&pooled);
        if *self.recording.get_mut() {
            state.recording = false;
        }
        state.leases -= 1;
        if state.leases != 0 || state.taken {
            return None;
        }
        state.taken = taken;
        drop(state);
        reset_pooled(&pooled);
        Some(pooled)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(pooled) = self.pooled.take() else {
            return;
        };
        let mut state = lock(&pooled);
        if *self.recording.get_mut() {
            state.recording = false;
        }
        state.leases -= 1;
        if state.leases == 0 && !state.taken {
            drop(state);
            free(pooled);
        }
    }
}

fn lock(pooled: &Pooled) -> std::sync::MutexGuard<'_, State> {
    pooled.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn reset_pooled(pooled: &Pooled) {
    // SAFETY: every list recorded from it since its reset gave its lease
    // back: none is recording, and none the card may still run.
    if let Err(e) = unsafe { pooled.allocator.Reset() } {
        crate::host::fail(format_args!("a command allocator did not reset ({e})"));
    }
    COUNTS[RESET].fetch_add(1, Relaxed);
}

/// Resets an unused allocator and returns it to its owning thread's pool.
/// (Nothing else can reach it: no thread takes it, no list is on it.)
fn free(pooled: Arc<Pooled>) {
    let Some(home) = pooled.home.upgrade() else { return };
    reset_pooled(&pooled);
    let kind = pooled.kind;
    home.push(kind, pooled, &FREE_COUNT);
}

/// A thread's allocators for the frame, by kind, and its affine free pool.
struct Taken {
    frame: u64,
    by_kind: [Vec<Arc<Pooled>>; KIND_COUNT],
    home: Option<Arc<Home<Arc<Pooled>>>>,
}

fn drain_preserving_capacity<T>(items: &mut Vec<T>, mut consume: impl FnMut(T)) {
    for item in items.drain(..) {
        consume(item);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use super::{COMPUTE, COPY, DIRECT, Home, drain_preserving_capacity};

    #[test]
    fn draining_allocators_keeps_the_per_kind_vector_allocation() {
        let mut allocators = Vec::with_capacity(8);
        allocators.extend([1, 2, 3]);
        let allocation = allocators.as_ptr();
        let capacity = allocators.capacity();
        let mut released = Vec::new();

        drain_preserving_capacity(&mut allocators, |allocator| released.push(allocator));

        assert_eq!(released, [1, 2, 3]);
        assert!(allocators.is_empty());
        assert_eq!(allocators.as_ptr(), allocation);
        assert_eq!(allocators.capacity(), capacity);
    }

    #[test]
    fn home_keeps_allocators_affine_per_thread_and_tracks_free_count() {
        let free_count = AtomicUsize::new(0);
        let heavy = Arc::new(Home::new());
        let light = Arc::new(Home::new());

        heavy.push(DIRECT, "heavy-1", &free_count);
        heavy.push(DIRECT, "heavy-2", &free_count);
        light.push(DIRECT, "light-1", &free_count);
        light.push(COPY, "light-copy", &free_count);
        assert_eq!(free_count.load(Relaxed), 4);

        assert_eq!(light.pop(DIRECT, &free_count), Some("light-1"));
        assert_eq!(light.pop(DIRECT, &free_count), None);
        assert_eq!(heavy.pop(DIRECT, &free_count), Some("heavy-2"));
        assert_eq!(heavy.pop(DIRECT, &free_count), Some("heavy-1"));
        assert_eq!(light.pop(COPY, &free_count), Some("light-copy"));
        assert_eq!(free_count.load(Relaxed), 0);
    }

    #[test]
    fn dropping_home_drains_buffered_items_and_invalidates_weak_return() {
        let free_count = AtomicUsize::new(0);
        let home = Arc::new(Home::new());
        let weak = Arc::downgrade(&home);

        home.push(DIRECT, 10u32, &free_count);
        home.push(COPY, 20u32, &free_count);
        home.push(COMPUTE, 30u32, &free_count);
        assert_eq!(free_count.load(Relaxed), 3);

        let drained = home.close(&free_count);
        assert_eq!(drained, [vec![10], vec![20], vec![30]]);
        home.push(DIRECT, 30, &free_count);
        assert!(home.pop(DIRECT, &free_count).is_none());
        assert_eq!(free_count.load(Relaxed), 0);

        drop(home);
        assert!(weak.upgrade().is_none());
    }
}

impl Taken {
    /// The frame moved on (or the thread ends): its allocators take no
    /// more lists, and those with no lease out are reset.
    fn let_go(&mut self) {
        for kind in &mut self.by_kind {
            drain_preserving_capacity(kind, |pooled| {
                let mut state = lock(&pooled);
                state.taken = false;
                if state.leases == 0 {
                    drop(state);
                    free(pooled);
                }
            });
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.let_go();
        if let Some(home) = self.home.take() {
            drop(home.close(&FREE_COUNT));
        }
    }
}

thread_local! {
    static TAKEN: RefCell<Taken> = const {
        RefCell::new(Taken { frame: 0, by_kind: [const { Vec::new() }; KIND_COUNT], home: None })
    };
}

/// Opens a list on an allocator of `kind` of this thread's (`with` resets a
/// list onto it, or makes one on it): the lease it holds, and what `with`
/// gave. When this thread needs a fresh allocator and its free pool is empty,
/// reclaims one finished lease directly from `reusable` (leaving the rest for
/// the caller to offload to `larp-reaper`).
fn open_with<T>(
    kind: usize,
    reusable: &mut Vec<Lease>,
    with: impl FnOnce(&ID3D12CommandAllocator) -> windows::core::Result<T>,
) -> windows::core::Result<(Lease, T)> {
    let frame = crate::queue::presented();
    let pooled = TAKEN
        .try_with(|taken| -> windows::core::Result<Arc<Pooled>> {
            let mut taken = taken.borrow_mut();
            if taken.frame != frame {
                taken.let_go();
                taken.frame = frame;
            }
            let found = taken.by_kind[kind].iter().find(|p| claim(p, frame)).cloned();
            match found {
                Some(p) => Ok(p),
                None => {
                    let home = taken.home.get_or_insert_with(|| Arc::new(Home::new()));
                    let p = take(kind, true, Some(home), reusable)?;
                    claim(&p, frame);
                    taken.by_kind[kind].push(p.clone());
                    Ok(p)
                }
            }
        })
        .unwrap_or_else(|_| {
            // The thread is ending: one allocator for this list alone.
            let p = take(kind, false, None, reusable)?;
            claim(&p, frame);
            Ok(p)
        })?;
    let lease = Lease { pooled: Some(pooled), recording: AtomicBool::new(true) };
    COUNTS[LISTS].fetch_add(1, Relaxed);
    let made = with(&lease.pooled.as_ref().expect("active lease").allocator)?;
    Ok((lease, made))
}

/// Claims `pooled` for a list to record on, if none is recording on it.
fn claim(pooled: &Pooled, frame: u64) -> bool {
    let mut state = lock(pooled);
    if state.recording {
        return false;
    }
    state.recording = true;
    state.leases += 1;
    if state.frame != frame {
        state.frame = frame;
        COUNTS[USED].fetch_add(1, Relaxed);
    }
    true
}

/// Takes a reset allocator from `pop_free`, or directly reclaims one from
/// `reusable` without publishing it to the shared free pool, falling back to
/// `create` only when neither yields an allocator.
fn take_or_reclaim<P, L, E>(
    pop_free: impl FnOnce() -> Option<P>,
    reusable: &mut Vec<L>,
    mut matches_home: impl FnMut(&L) -> bool,
    mut try_reclaim: impl FnMut(L) -> Option<P>,
    create: impl FnOnce() -> Result<P, E>,
) -> Result<P, E> {
    if let Some(p) = pop_free() {
        return Ok(p);
    }
    let mut end = reusable.len();
    while let Some(index) = reusable[..end].iter().rposition(&mut matches_home) {
        if let Some(p) = try_reclaim(reusable.swap_remove(index)) {
            return Ok(p);
        }
        end = index;
    }
    create()
}

/// A reset allocator of `kind`, kept, directly reclaimed from `reusable`, or
/// made, taken by a thread (`taken`) or by one list alone.
fn take(
    kind: usize,
    taken: bool,
    home: Option<&Arc<Home<Arc<Pooled>>>>,
    reusable: &mut Vec<Lease>,
) -> windows::core::Result<Arc<Pooled>> {
    let owner = home.map(Arc::downgrade);
    take_or_reclaim(
        || {
            let p = home?.pop(kind, &FREE_COUNT)?;
            lock(&p).taken = taken;
            Some(p)
        },
        reusable,
        |lease| owner.as_ref().is_some_and(|owner| lease.matches_home(kind, owner)),
        |lease| lease.try_reclaim(taken),
        || {
            let Some(host) = crate::host::host() else {
                return Err(windows::core::Error::empty());
            };
            crate::made::at(if kind == COPY { "copy command allocator" } else { "command allocator" }, 0);
            // SAFETY: plain object creation.
            let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(KINDS[kind]) }?;
            COUNTS[ALIVE].fetch_add(1, Relaxed);
            let pooled = Arc::new(Pooled {
                allocator,
                kind,
                home: home.map(Arc::downgrade).unwrap_or_default(),
                state: Mutex::default(),
            });
            lock(&pooled).taken = taken;
            Ok(pooled)
        },
    )
}

/// Opens the closed list `list`, of `kind`, for recording on one of this
/// thread's allocators: the lease it holds until its recording is done
/// with. The list's earlier submission need not have finished.
pub(crate) fn open(kind: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<Lease> {
    // SAFETY: a closed list of ours, onto an allocator of its type no other
    // list is recording on.
    open_with(kind, &mut Vec::new(), |allocator| unsafe { list.Reset(allocator, None) }).map(|(lease, ())| lease)
}

/// Like [`open`], but when this thread needs a fresh allocator and its free pool is
/// empty, directly reclaims one exclusively-idle allocator from `reusable`
/// without returning it to the free pool first. Any leases left in `reusable` may be
/// dropped asynchronously on `larp-reaper`.
pub(crate) fn open_reusing(
    kind: usize,
    list: &ID3D12GraphicsCommandList,
    reusable: &mut Vec<Lease>,
) -> windows::core::Result<Lease> {
    // SAFETY: a closed list of ours, onto an allocator of its type no other
    // list is recording on.
    open_with(kind, reusable, |allocator| unsafe { list.Reset(allocator, None) }).map(|(lease, ())| lease)
}

/// A new list of `kind`, open for recording on one of this thread's
/// allocators, and its lease.
pub(crate) fn create(kind: usize, device: &ID3D12Device) -> windows::core::Result<(Lease, ID3D12GraphicsCommandList)> {
    // SAFETY: plain object creation, on an allocator of its type no other
    // list is recording on.
    open_with(kind, &mut Vec::new(), |allocator| unsafe {
        device.CreateCommandList(0, KINDS[kind], allocator, None)
    })
}

/// A new list of `kind`, closed, on no allocator ([`open`] opens it).
pub(crate) fn closed_list(kind: usize, device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList> {
    use windows::core::Interface;
    // SAFETY: plain object creation.
    unsafe { device.cast::<ID3D12Device4>()?.CreateCommandList1(0, KINDS[kind], D3D12_COMMAND_LIST_FLAG_NONE) }
}

const USED: usize = 0;
const RESET: usize = 1;
const LISTS: usize = 2;
const SKIPPED: usize = 3;
const ALIVE: usize = 4;
/// Since the last report: allocators a list was opened on in a frame
/// (counted once a frame each), allocator resets, lists opened on them,
/// host lists a submission did not send as they held nothing
/// ([`skipped`]); and allocators alive.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A submission did not send a host list: it was given back with nothing
/// recorded since (a title list submitted again with no reset).
pub(crate) fn skipped() {
    COUNTS[SKIPPED].fetch_add(1, Relaxed);
}

/// Since the last report (diagnostics): untouched host lists skipped without
/// submission (`crate::host::HostList::untouched`: no draw, dispatch, copy,
/// clear, texture state, barrier, or bottom-of-pipe write).
#[cfg(feature = "diagnostics")]
static UNTOUCHED: AtomicU64 = AtomicU64::new(0);

/// An untouched host list with no work was skipped without submission (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn skipped_untouched() {
    UNTOUCHED.fetch_add(1, Relaxed);
}

/// The report's line, per frame (every build, beside the host objects
/// made).
pub(crate) fn log(frames: f64) {
    let [used, reset, lists, skipped] = [USED, RESET, LISTS, SKIPPED].map(|i| COUNTS[i].swap(0, Relaxed));
    let free = FREE_COUNT.load(Relaxed);
    #[cfg(feature = "diagnostics")]
    let untouched = format!(
        "; host lists skipped as untouched (no work or barriers) {:.1}",
        UNTOUCHED.swap(0, Relaxed) as f64 / frames
    );
    #[cfg(not(feature = "diagnostics"))]
    let untouched = "";
    tracing::debug!(
        "command allocators a frame: {:.1} recorded into, {:.1} lists opened on them ({:.1} an allocator), {:.1} reset; \
         {} alive, {free} of them reset and free; host lists not sent as they held nothing {:.1}{untouched}",
        used as f64 / frames,
        lists as f64 / frames,
        lists as f64 / used.max(1) as f64,
        reset as f64 / frames,
        COUNTS[ALIVE].load(Relaxed),
        skipped as f64 / frames,
    );
}

#[cfg(test)]
mod reclaim_tests {
    use super::{State, take_or_reclaim};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    struct MockPooled {
        resets: AtomicUsize,
        state: Mutex<State>,
    }

    impl MockPooled {
        fn new(leases: u32, taken: bool) -> Arc<Self> {
            Arc::new(Self {
                resets: AtomicUsize::new(0),
                state: Mutex::new(State { leases, recording: false, taken, frame: 0 }),
            })
        }
    }

    struct MockLease {
        pooled: Option<Arc<MockPooled>>,
    }

    impl MockLease {
        fn try_reclaim(mut self) -> Option<Arc<MockPooled>> {
            let pooled = self.pooled.take()?;
            let mut st = pooled.state.lock().unwrap();
            st.leases -= 1;
            if st.leases == 0 && !st.taken {
                st.taken = true;
                drop(st);
                pooled.resets.fetch_add(1, Ordering::Relaxed);
                return Some(pooled);
            }
            None
        }
    }

    #[test]
    fn take_or_reclaim_prefers_free_without_touching_reusable_and_skips_shared_leases() {
        let free_alloc = MockPooled::new(0, false);
        let free = Mutex::new(vec![free_alloc.clone()]);
        let idle = MockPooled::new(1, false);
        let mut reusable = vec![MockLease { pooled: Some(idle.clone()) }];

        // When `free` has an allocator, take it and leave `reusable` untouched for async reap.
        let got: Arc<MockPooled> = take_or_reclaim(
            || free.lock().unwrap().pop(),
            &mut reusable,
            |_| true,
            MockLease::try_reclaim,
            || -> Result<Arc<MockPooled>, ()> { panic!("must not create") },
        )
        .unwrap();
        assert!(Arc::ptr_eq(&got, &free_alloc));
        assert_eq!(reusable.len(), 1);
        assert_eq!(idle.resets.load(Ordering::Relaxed), 0);

        // When `free` is empty, skip still-taken/shared leases and directly reclaim the idle one.
        let still_taken = MockPooled::new(1, true);
        let shared = MockPooled::new(2, false);
        let extra_idle = MockPooled::new(1, false);
        let foreign = MockPooled::new(1, false);
        let mut reusable = vec![
            MockLease { pooled: Some(extra_idle.clone()) },
            MockLease { pooled: Some(idle.clone()) },
            MockLease { pooled: Some(shared.clone()) },
            MockLease { pooled: Some(still_taken.clone()) },
            MockLease { pooled: Some(foreign.clone()) },
        ];
        let got: Arc<MockPooled> = take_or_reclaim(
            || free.lock().unwrap().pop(),
            &mut reusable,
            |lease| !lease.pooled.as_ref().is_some_and(|p| Arc::ptr_eq(p, &foreign)),
            MockLease::try_reclaim,
            || -> Result<Arc<MockPooled>, ()> { panic!("must not create") },
        )
        .unwrap();
        assert!(Arc::ptr_eq(&got, &idle));
        assert_eq!(idle.resets.load(Ordering::Relaxed), 1);
        assert!(idle.state.lock().unwrap().taken);
        assert_eq!(shared.state.lock().unwrap().leases, 1);
        assert_eq!(still_taken.state.lock().unwrap().leases, 0);
        // Both the extra idle lease and the foreign lease stay for async reap.
        assert_eq!(reusable.len(), 2);
        assert_eq!(extra_idle.resets.load(Ordering::Relaxed), 0);
        assert_eq!(foreign.state.lock().unwrap().leases, 1);
        assert_eq!(foreign.resets.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn direct_reclaim_never_loses_allocator_to_concurrent_free_pool_takers() {
        const ITERS: usize = 500;
        let free: Arc<Mutex<Vec<Arc<MockPooled>>>> = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let start = Arc::new(Barrier::new(3));
        let created = AtomicUsize::new(0);
        let stolen = Arc::new(AtomicUsize::new(0));

        // Two contender threads aggressively drain `free` to expose any TOCTOU
        // window if reclamation ever passed through `free`.
        let mut contenders = Vec::new();
        for _ in 0..2 {
            let free = Arc::clone(&free);
            let done = Arc::clone(&done);
            let start = Arc::clone(&start);
            let stolen = Arc::clone(&stolen);
            contenders.push(std::thread::spawn(move || {
                start.wait();
                while !done.load(Ordering::Relaxed) {
                    let popped = free.lock().unwrap().pop();
                    if let Some(p) = popped {
                        stolen.fetch_add(1, Ordering::Relaxed);
                        // Return it on the next cycle so `free` stays contested.
                        free.lock().unwrap().push(p);
                    }
                    std::thread::yield_now();
                }
            }));
        }

        start.wait();
        for i in 0..ITERS {
            // Seed `free` intermittently so contenders stay active and race with `pop_free`.
            if i % 8 == 0 {
                free.lock().unwrap().push(MockPooled::new(0, false));
            }
            let own_idle = MockPooled::new(1, false);
            let extra_idle = MockPooled::new(1, false);
            let mut reusable = vec![
                MockLease { pooled: Some(extra_idle.clone()) },
                MockLease { pooled: Some(own_idle.clone()) },
            ];
            let got: Arc<MockPooled> = take_or_reclaim(
                || {
                    let p = free.lock().unwrap().pop()?;
                    p.state.lock().unwrap().taken = true;
                    Some(p)
                },
                &mut reusable,
                |_| true,
                MockLease::try_reclaim,
                || -> Result<Arc<MockPooled>, ()> {
                    created.fetch_add(1, Ordering::Relaxed);
                    Ok(MockPooled::new(0, true))
                },
            )
            .unwrap();
            assert!(got.state.lock().unwrap().taken);
            assert_eq!(got.state.lock().unwrap().leases, 0);
            // At most one finished lease is reclaimed inline; the other stays for async reap.
            assert!(!reusable.is_empty());
        }
        done.store(true, Ordering::Relaxed);
        for h in contenders {
            h.join().unwrap();
        }
        assert_eq!(
            created.load(Ordering::Relaxed),
            0,
            "direct reclaim must never fall back to creating a new allocator under FREE contention"
        );
    }
}
