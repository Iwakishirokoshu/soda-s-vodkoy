//! A reserve of fresh, mapped GPU upload buffers for small direct object copies.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::ahead::{Job, Step, want};

const SIZE: u64 = 64 << 10;
const CAPACITY: usize = 128;
const LOG: &str = "larp_gpu::shadow::objdirect::prefill";

struct Slot {
    buffer: ID3D12Resource,
    map: usize,
}

static READY: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
static READY_COUNT: AtomicUsize = AtomicUsize::new(0);
static UNSUPPORTED: AtomicBool = AtomicBool::new(false);
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static MADE: AtomicU64 = AtomicU64::new(0);
static RETURNED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::bufobj::direct_wanted() && larp_core::switch::on("LARP_OBJECT_DIRECT_POOL"))
}

pub(in crate::shadow) fn take(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if size != SIZE || !enabled() || UNSUPPORTED.load(Relaxed) {
        return None;
    }
    let slot = {
        let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
        let slot = ready.pop();
        READY_COUNT.store(ready.len(), Relaxed);
        slot
    };
    want(Job::ObjectUpload);
    match slot {
        Some(slot) => {
            HITS.fetch_add(1, Relaxed);
            Some((slot.buffer, slot.map as *mut u8))
        }
        None => {
            MISSES.fetch_add(1, Relaxed);
            None
        }
    }
}

// Keep a ready slot, or let the caller drop it after the pool lock is released.
fn store(slot: Slot) -> Result<usize, Slot> {
    let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
    if ready.len() == CAPACITY {
        return Err(slot);
    }
    ready.push(slot);
    READY_COUNT.store(ready.len(), Relaxed);
    Ok(ready.len())
}

pub(in crate::shadow) fn give_unpublished(buffer: ID3D12Resource, map: usize) {
    if store(Slot { buffer, map }).is_ok() {
        RETURNED.fetch_add(1, Relaxed);
    }
}

pub(crate) fn make_ahead() -> Step {
    if UNSUPPORTED.load(Relaxed) || READY_COUNT.load(Relaxed) == CAPACITY {
        return Step::Done;
    }
    let Some(host) = crate::host::host() else { return Step::Failed };
    if !host.gpu_upload_heap_supported() {
        UNSUPPORTED.store(true, Relaxed);
        tracing::info!(target: LOG, "64 KiB direct object reserve unavailable on this device");
        return Step::Done;
    }
    let Some((buffer, map)) = host.card_mapped_buffer_as(crate::hostmem::Pool::Copies, SIZE, true) else {
        return Step::Failed;
    };
    crate::host::name(&buffer, || "64 KiB direct object reserve".into());
    MADE.fetch_add(1, Relaxed);
    match store(Slot { buffer, map: map as usize }) {
        Ok(count) if count < CAPACITY => Step::More,
        _ => Step::Done,
    }
}

pub(super) fn line() {
    if enabled() && !UNSUPPORTED.load(Relaxed) {
        tracing::info!(
            target: LOG,
            ready = READY_COUNT.load(Relaxed),
            capacity = CAPACITY,
            hits = HITS.swap(0, Relaxed),
            misses = MISSES.swap(0, Relaxed),
            made = MADE.swap(0, Relaxed),
            returned_unpublished = RETURNED.swap(0, Relaxed),
            "64 KiB direct object reserve since the previous frame report"
        );
    }
}
