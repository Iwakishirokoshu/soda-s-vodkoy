use super::*;
use std::hint::black_box;
use std::sync::OnceLock;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_FREE, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
    VirtualQuery,
};

const PAGE: usize = 4096;

// Model the lifetime of the pager's reservation. Tests use disjoint pages.
// Keep it reserved until process exit so the published bounds never go stale.
fn pages() -> usize {
    static BASE: OnceLock<usize> = OnceLock::new();
    *BASE.get_or_init(|| unsafe {
        let base = VirtualAlloc(std::ptr::null(), 16 * PAGE, MEM_RESERVE, PAGE_READWRITE) as usize;
        assert_ne!(base, 0);
        register_rt_read_range(base, 15 * PAGE);
        base
    })
}

fn piece_address() -> u64 {
    static ADDRESS: OnceLock<usize> = OnceLock::new();
    *ADDRESS.get_or_init(|| unsafe {
        let address = VirtualAlloc(
            std::ptr::null(),
            crate::pieces::LARGE as usize,
            MEM_RESERVE,
            PAGE_NOACCESS,
        ) as usize;
        assert_ne!(address, 0);
        crate::pieces::install_test_piece(address, pages(), 15 * PAGE);
        address
    }) as u64
}

fn commit(at: usize, len: usize, protect: u32) {
    // SAFETY: this test owns these pages of the reservation.
    assert_eq!(
        unsafe { VirtualAlloc(at as _, len, MEM_COMMIT, protect) } as usize,
        at
    );
}

fn packed(blocks: u32) -> Vec<u8> {
    let mut bytes = vec![0; 12 + blocks as usize * 16];
    bytes[..4].copy_from_slice(&(0xfa00_0000 | blocks).to_le_bytes());
    bytes[4..8].copy_from_slice(&1234u32.to_le_bytes());
    for (i, row) in bytes[12..].chunks_exact_mut(16).enumerate() {
        row[..4].copy_from_slice(&0x4000u32.to_le_bytes());
        row[4..8].copy_from_slice(&(i as u32 * 37).to_le_bytes());
    }
    bytes
}

// The pre-M1 read and packed-index path, including the piece lookup, kernel
// fallback, zero-filled allocation, and format-maximum fallback.
fn baseline_read<T: ReadValue>(at: u64) -> Option<T> {
    if at == 0 {
        return None;
    }
    let mut value = T::default();
    // SAFETY: ReadValue has no padding or invalid bit patterns.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut value).cast(), size_of::<T>()) };
    crate::host::read_into(at as _, bytes).then_some(value)
}

fn baseline_packed(at: u64) -> u64 {
    let at = crate::pieces::readable(at, 12, crate::pieces::Reader::PackedIndices);
    let (Some(d0), Some(d1)) = (baseline_read::<u32>(at), baseline_read::<u32>(at + 4)) else {
        return 0;
    };
    let mut records = vec![0; (d0 as usize & 0x1ffff) * 16];
    if records.is_empty() || crate::host::read_into((at + 12) as _, &mut records) {
        packed_indices_len(d0, d1, &records)
    } else {
        packed_indices_len(d0, d1, &[])
    }
}

#[test]
fn packed_and_unaligned_reads_match_kernel_and_format() {
    let base = pages();
    commit(base, 2 * PAGE, PAGE_READWRITE);
    let at = base + 3;
    for blocks in [0, 1, 4, 64, 255, 256, 257, 300] {
        let data = packed(blocks);
        unsafe { (at as *mut u8).copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        let expected = packed_indices_len(blocks, 1234, &data[12..]);
        let piece = piece_address() + 3;
        assert_eq!(crate::pieces::system(piece), Some(at as u64));
        assert_eq!(packed_indices(piece), expected);
        for addr in [at as u64, data.as_ptr() as u64] {
            assert_eq!(read::<u64>(addr), baseline_read::<u64>(addr));
            assert_eq!(packed_indices(addr), expected);
            assert_eq!(packed_indices(addr), baseline_packed(addr));
        }
    }
}

#[test]
fn incomplete_fast_copies_discard_the_partial_record_buffer() {
    let base = pages() + 2 * PAGE;
    commit(base, PAGE, PAGE_READWRITE);
    // One readable record, then reserved memory. Exercise both destinations.
    let at = base + PAGE - 28;
    for blocks in [4, 256, 300] {
        let data = packed(blocks);
        unsafe { (at as *mut u8).copy_from_nonoverlapping(data.as_ptr(), 28) };
        let expected = packed_indices_len(blocks, 1234, &[]);
        assert_eq!(packed_indices(at as u64), expected);
        assert_eq!(baseline_packed(at as u64), expected);
    }
    assert_eq!(read::<u64>((base + PAGE - 4) as u64), None);
}

#[test]
fn unreadable_and_overflowing_addresses_are_refused() {
    let at = pages() + 4 * PAGE;
    commit(at, PAGE, PAGE_NOACCESS);
    for addr in [
        0,
        1,
        at as u64,
        (at + PAGE) as u64,
        0x7fff_fffe_fffc,
        0x7fff_ffff_0000,
        u64::MAX,
    ] {
        assert_eq!(read::<u64>(addr), None);
        assert_eq!(packed_indices(addr), 0);
    }
    let bad_vtable = u64::MAX;
    let object = &raw const bad_vtable as u64;
    assert_eq!(arena_entry_at(&raw const object as u64, 0x48), None);

    // Check an address Windows reports MEM_FREE, distinct from a reservation.
    // Allocate from the top to stay away from normal test heap allocations.
    const MEM_TOP_DOWN: u32 = 0x10_0000;
    unsafe {
        let ptr = VirtualAlloc(
            std::ptr::null(),
            PAGE,
            MEM_RESERVE | MEM_TOP_DOWN,
            PAGE_NOACCESS,
        );
        assert!(!ptr.is_null());
        assert_ne!(VirtualFree(ptr, 0, MEM_RELEASE), 0);
        let mut info = MEMORY_BASIC_INFORMATION::default();
        assert_ne!(VirtualQuery(ptr, &mut info, size_of_val(&info)), 0);
        assert_eq!(info.State, MEM_FREE);
        assert_eq!(read::<u64>(ptr as u64), None);
    }

    // Zero-length registration is a no-op and neither burns inline slots nor matches.
    let zero_probe = 0x1000usize;
    // SAFETY: `zero_probe` is paired with length 0, which returns before recording.
    unsafe { crate::regions::register_rt_read_range(zero_probe, 0) };
    assert!(!crate::regions::in_rt_read_range(zero_probe, 1));
    assert!(!crate::regions::in_rt_read_range(zero_probe, 0));
    // Keep reference parity check for arena_handed_out against legacy helpers.
    assert_eq!(in_arena(0), arena_handed_out(0).is_some());
    assert_eq!(handed_out(0), arena_handed_out(0).unwrap_or(0));
}

#[test]
fn unknown_guard_page_uses_the_same_kernel_path_as_before() {
    let guard = pages() + 15 * PAGE;
    commit(guard - PAGE, PAGE, PAGE_READWRITE);
    commit(guard, PAGE, PAGE_READWRITE | PAGE_GUARD);
    // The title can pass both its coherent tag and Windows' guard bit.
    crate::regions::reserved(
        guard,
        PAGE,
        MEM_RESERVE | MEM_COMMIT,
        0x183,
        0x22000 | PAGE_READWRITE | PAGE_GUARD,
        false,
    );
    assert!(!crate::regions::in_committed_heap(guard, 1));
    for at in [guard, guard - 4] {
        assert!(!crate::regions::in_rt_read_range(at, 8));
        let arm = || unsafe {
            let mut old = 0;
            assert_ne!(
                VirtualProtect(guard as _, PAGE, PAGE_READWRITE | PAGE_GUARD, &mut old),
                0
            );
        };
        let protection = || unsafe {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            assert_ne!(VirtualQuery(guard as _, &mut info, size_of_val(&info)), 0);
            info.Protect
        };
        arm();
        let baseline = baseline_read::<u64>(at as u64);
        let after = protection();
        arm();
        assert_eq!(read::<u64>(at as u64), baseline);
        assert_eq!(baseline, None);
        assert_eq!(protection(), after);
    }
}

#[test]
fn reads_survive_concurrent_pager_decommit_and_recommit() {
    let at = pages() + 6 * PAGE;
    commit(at, PAGE, PAGE_READWRITE);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        s.spawn(|| {
            barrier.wait();
            for _ in 0..2000 {
                assert_ne!(unsafe { VirtualFree(at as _, PAGE, MEM_DECOMMIT) }, 0);
                commit(at, PAGE, PAGE_READWRITE);
            }
        });
        barrier.wait();
        for _ in 0..20_000 {
            assert!(matches!(read::<u64>(at as u64), None | Some(0)));
        }
    });
}

fn compare<T: Eq + std::fmt::Debug>(label: &str, old: impl Fn() -> T, new: impl Fn() -> T) {
    const N: usize = 20_000;
    fn time<T>(f: &impl Fn() -> T) -> f64 {
        let start = std::time::Instant::now();
        for _ in 0..N {
            black_box(f());
        }
        start.elapsed().as_secs_f64() * 1e9 / N as f64
    }
    assert_eq!(old(), new());
    for _ in 0..1000 {
        black_box(old());
        black_box(new());
    }
    let mut a = [0.; 9];
    let mut b = [0.; 9];
    for i in 0..9 {
        if i % 2 == 0 {
            a[i] = time(&old);
            b[i] = time(&new);
        } else {
            b[i] = time(&new);
            a[i] = time(&old);
        }
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    println!(
        "{label}: {:.2} -> {:.2} ns/call ({:.2}x)",
        a[4],
        b[4],
        a[4] / b[4]
    );
}

#[test]
#[ignore = "CPU microbenchmark; run in release with --ignored --nocapture"]
fn benchmark_rt_reads() {
    let base = pages() + 8 * PAGE;
    commit(base, 2 * PAGE, PAGE_READWRITE);
    let piece = piece_address() + (8 * PAGE) as u64;
    assert_eq!(crate::pieces::system(piece), Some(base as u64));
    for blocks in [4, 64, 300] {
        let bytes = packed(blocks);
        unsafe { (base as *mut u8).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        compare(
            &format!("packed {blocks}"),
            || baseline_packed(black_box(piece)),
            || packed_indices(black_box(piece)),
        );
    }
    compare(
        "RT u64 (known)",
        || baseline_read::<u64>(black_box(base as u64)),
        || read::<u64>(black_box(base as u64)),
    );
    let ordinary = Box::new(base as u64 + 64);
    let unknown = std::ptr::from_ref(&*ordinary) as u64;
    compare(
        "RT u64 (unknown)",
        || baseline_read::<u64>(black_box(unknown)),
        || read::<u64>(black_box(unknown)),
    );
    for (case, object) in [("known", base as u64 + 32), ("mixed", unknown)] {
        unsafe {
            (base as *mut u64).write(object);
            ((base + 32) as *mut u64).write(base as u64 + 64);
            ((base + 64 + 0x48) as *mut u64).write(0x1234);
        }
        arena_at(base, None);
        let old = || -> Option<(u64, u64)> {
            let arena =
                baseline_read::<u64>(ARENA.load(Ordering::Acquire) as u64).filter(|&v| v != 0)?;
            let entry =
                baseline_read::<u64>(baseline_read::<u64>(arena)? + 0x48).filter(|&v| v != 0)?;
            Some((arena, entry))
        };
        compare(&format!("arena_entry ({case})"), old, || arena_entry(0x48));
    }
    arena_at(0, None);
}
