//! Run this native test alone. It uses the process-wide heap pass, frame
//! counter, buffer registry and a real shader-visible D3D12 heap.
use super::{HEAP_PICKS, State};
use crate::{bufobj, descriptor, host::host, shadow};
use std::sync::Arc;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

const SLOT: u32 = 7; // test_registered_view_heap has 32 slots
const LEN: usize = 130 * 324;
const WINDOW: usize = 4 << 20;

// Placed records encode addresses below 2^40. Keep the whole loose window
// mapped, including the bytes preceding the SRV. Avoid relying on ASLR.
struct Guest(usize);

impl Guest {
    fn new() -> Self {
        for i in 0..64 {
            let at = 0x161400000usize + i * WINDOW;
            // SAFETY: requests a fresh aligned mapping. Occupied ranges fail.
            let p =
                unsafe { VirtualAlloc(at as _, WINDOW, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
            if !p.is_null() {
                assert_eq!(p as usize, at);
                return Self(at);
            }
        }
        panic!("no free low window for a placed SRV");
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // SAFETY: this test owns the mapping. All lists have been released,
        // there are no submissions, and no title object survives the fixture.
        unsafe { VirtualFree(self.0 as _, 0, MEM_RELEASE) };
    }
}

struct Buffer(Arc<bufobj::Object>);

impl Buffer {
    fn new(start: usize, len: usize) -> Self {
        let object = bufobj::Object::new(start, len, 0, 0, bufobj::Heap::Coherent, false, false);
        shadow::register_object(object.clone());
        assert!(bufobj::created(&object).is_empty());
        Self(object)
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(old) = bufobj::released(self.0.start) {
            shadow::let_go_object(&old);
        }
    }
}

#[test]
#[ignore = "requires D3D12 and a dedicated process for the global heap pass"]
fn placed_srv_reuse_at_same_address() {
    let device = host().expect("D3D12");
    let guest = Guest::new();
    let base = guest.0 + WINDOW / 2;
    let heap = descriptor::test_registered_view_heap();
    let h = heap.host().unwrap();
    let handle = heap.handle(SLOT).unwrap();
    // Structured SRV from W frame 2662. Use the actual placed record writer.
    let resource = [1, 0, 0, 0, LEN as u32, 0, 1, 65537, 0, 1, 0, 1, 0, 0];
    let desc = [
        0,
        1,
        5768,
        0,
        0,
        0,
        130,
        324,
        0,
        0,
        base as u32,
        (base >> 32) as u32,
        0,
        0,
        0,
        0,
    ];
    let write = || descriptor::create_placed_srv(std::ptr::null(), &resource, &desc, handle);
    let key = || {
        let r = descriptor::staged_record(handle).unwrap();
        assert_eq!(
            descriptor::placed_address(r.i, r.generation),
            Some(base as u64)
        );
        (r.i, r.generation)
    };
    let a = Buffer::new(base, LEN);
    write();
    let original = key();
    let pass = |label: &str, previous: Option<&shadow::Shadow>| {
        // The frame origin with TOKEN_ON_TIMEOUT advances without sleeping.
        let frame = crate::frame::current();
        crate::frame::wait(
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            2,
            std::ptr::null_mut(),
        );
        assert_eq!(crate::frame::current(), frame + 1);
        let list = device.new_list().unwrap();
        let mut state = Box::<State>::default();
        state.set_heaps(&[std::ptr::from_ref(heap.as_ref()).cast()]);
        assert_eq!(state.heap_buffers(&list), h.strides_gpu());
        let (copy, lo, hi) = {
            let guard = HEAP_PICKS.lock().unwrap();
            let picks = &guard.as_ref().unwrap()[&(std::ptr::from_ref(h) as usize)];
            picks.slots[&SLOT].copy.clone().unwrap()
        };
        assert_eq!(key(), original);
        assert_eq!((lo, hi - lo), (base as u64, LEN as u64));
        let found = shadow::find(lo, hi - lo).unwrap();
        assert!(Arc::ptr_eq(&copy, &found));
        let shows = h.shows(SLOT, &copy.buffer).expect("a live host slot");
        let old = previous.map(|s| h.shows(SLOT, &s.buffer).unwrap());
        println!(
            "{label}: frame={} key={original:x?} shadow={} window={} shows={shows} shows_previous={old:?}",
            frame + 1,
            copy.id(),
            copy.window()
        );
        list.close();
        list.release();
        (copy, shows, old)
    };

    let (first, shows, _) = pass("initial", None);
    assert!(shows && !first.window());
    let (same, shows, _) = pass("unchanged", Some(&first));
    assert!(shows && Arc::ptr_eq(&same, &first));

    drop(a);
    let b = Buffer::new(base, LEN);
    let (second, full, holds_a) = pass("same address, new allocation", Some(&first));
    assert!(!second.window() && !Arc::ptr_eq(&second, &first));
    assert!(full && holds_a == Some(false));
    write();
    let (rewritten, shows, old) = pass("explicit same-key write", Some(&first));
    assert!(shows && Arc::ptr_eq(&rewritten, &second) && old == Some(false));

    drop(b);
    // Matches the observed crossing: the new object ends 13,220 bytes short.
    let crossing = Buffer::new(base - 0xd00, 0xd00 + 28_900);
    let (loose, partial, holds_b) = pass("partial overlap", Some(&second));
    assert!(loose.window());
    assert_eq!(loose.span(), (guest.0 as u64, WINDOW as u64));
    assert!(partial && holds_b == Some(false));
    h.remake(SLOT, handle, descriptor::host::By::Draw);
    let (forced, shows, old) = pass("forced remake", Some(&second));
    assert!(shows && Arc::ptr_eq(&forced, &loose) && old == Some(false));

    drop(crossing);
    let c = Buffer::new(base, LEN);
    let (third, restored, holds_window) = pass("full coverage restored", Some(&loose));
    assert!(!third.window() && !Arc::ptr_eq(&third, &second));
    assert!(restored && holds_window == Some(false));
    write();
    assert!(pass("final explicit write", Some(&loose)).1);
    // Active registration is enough to prevent publication. Re-evaluate the
    // pending slot on the next pass even without a new registry change.
    drop(c);
    let next = Buffer::new(base, LEN);
    let fourth = crate::host::registering_for_test(|| {
        let (copy, shown, prev) = pass("registration active", Some(&third));
        assert!(!shown && prev == Some(true));
        let (again, shown, prev) = pass("registration still active", Some(&third));
        assert!(!shown && prev == Some(true) && Arc::ptr_eq(&copy, &again));
        copy
    });
    let (retried, shown, prev) = pass("retry after registration", Some(&third));
    assert!(shown && prev == Some(false) && Arc::ptr_eq(&fourth, &retried));

    // Replacing a pending target must never publish an intermediate copy.
    drop(next);
    let interim = Buffer::new(base, LEN);
    let (skipped, shown, prev) =
        crate::host::registering_for_test(|| pass("old target", Some(&fourth)));
    assert!(!shown && prev == Some(true));
    drop(interim);
    let _last = Buffer::new(base, LEN);
    let (latest, shown, prev) = pass("newest target", Some(&fourth));
    assert!(shown && prev == Some(false) && !Arc::ptr_eq(&latest, &skipped));
    assert_eq!(h.shows(SLOT, &skipped.buffer), Some(false));

    // A competing record write can name the very same host resource.
    // Checking only the resource pointer would clobber the newer SRV.
    let previous_view = descriptor::view(handle).unwrap();
    let mut other = desc;
    other[6] = 65;
    other[7] = 648;
    descriptor::create_placed_srv(std::ptr::null(), &resource, &other, handle);
    h.mirror(SLOT, handle, true).unwrap();
    assert_ne!(key(), original);
    assert_eq!(h.shows(SLOT, &latest.buffer), Some(true));
    h.rebind_placed_srv(SLOT, handle, &previous_view, &latest, &skipped)
        .unwrap();
    assert_eq!(h.shows(SLOT, &latest.buffer), Some(true));
}
