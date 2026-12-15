use super::{Arc, pix_test_support::mock_host_list};
use crate::bufobj::{Heap, Object};

#[test]
fn fed_holds_never_displace_an_address_bucket() {
    use super::{HELD_BUCKETS, HELD_LATELY, held_slot};

    // Alternate two distinct addresses that used to collide, in every bucket.
    for bucket in 0..HELD_BUCKETS {
        let fed = 0x10000 + (bucket << 6);
        let other = fed + (HELD_BUCKETS << 6);
        let mut slots = [0; HELD_LATELY];
        let mut misses = 0;
        for _ in 0..16 {
            for (copy, is_fed) in [(fed, true), (other, false)] {
                let slot = &mut slots[held_slot(copy, is_fed)];
                if *slot != copy {
                    *slot = copy;
                    misses += 1;
                }
            }
        }
        assert_eq!(misses, 2, "only the first hold of each copy may miss");
        assert_eq!(slots[bucket], other);
        assert_eq!(slots[held_slot(fed, true)], fed);
    }
}

#[test]
fn open_uses_are_unique_by_identity_in_first_use_order() {
    let (list, log) = mock_host_list();
    let object = || Object::new(0x10000, 256, 0, 0, Heap::WcHeap, false, false);
    let (a, b) = (object(), object());
    assert!(list.note_open_use(&a));
    assert!(!list.deferred().note_open_use(&a));
    assert!(list.deferred().note_open_use(&b));
    assert!(!list.note_open_use(&b));
    let used = list.take_open_uses();
    assert_eq!(used.len(), 2);
    assert!(Arc::ptr_eq(&used[0], &a) && Arc::ptr_eq(&used[1], &b));
    assert!(list.deferred().note_open_use(&a));
    list.clear();
    assert!(list.take_open_uses().is_empty());
    log.assert_no_failures();
}

#[cfg(not(feature = "diagnostics"))]
#[test]
#[ignore = "requires a D3D12 GPU with GPU_UPLOAD support and LARP_OBJECT_DIRECT=1"]
fn heap_holds_match_individual_uses_through_reset_and_reader_tracking() {
    use super::{HELD_LATELY, HostList, PreludeNotes, Touch};
    use crate::askwhy::{Ask, Who};
    use crate::bufobj::{lock_closing, lock_opened};
    use crate::shadow::{Shadow, objdirect};
    use std::sync::atomic::Ordering::Relaxed;

    // More copies than cache entries guarantees collisions. No title bytes
    // are read: the lists only retain the resources and track dependencies.
    let copies: Vec<_> = (0..HELD_LATELY + 4)
        .map(|i| Shadow::heap_copy_for_test((i + 1) << 16, i == 1))
        .collect();
    let (single, _) = mock_host_list();
    let (batch, _) = mock_host_list();
    let compare = |items: &[&Arc<Shadow>]| {
        for &shadow in items {
            let (start, len) = shadow.span();
            shadow.owned_use(&single, start, len, Ask::sized(Who::HeapViews, len));
        }
        batch.hold_heap_copies(items);
        let cache = |list: &HostList| list.held_lately.each_ref().map(|v| v.load(Relaxed));
        assert_eq!(cache(&single), cache(&batch));
        let a = single.deferred();
        let b = batch.deferred();
        assert_eq!(a.held_copy_ids, b.held_copy_ids);
        for held in [&*a, &*b] {
            assert_eq!(held.direct_readers.len() + held.other_copies.len(), held.held_copy_ids.len());
            for copy in &copies {
                let present = held.held_copy_ids.contains(&(Arc::as_ptr(copy) as usize));
                let has = |v: &[Arc<Shadow>]| v.iter().any(|item| Arc::ptr_eq(item, copy));
                assert_eq!(has(&held.direct_readers), present && !copy.fed());
                assert_eq!(has(&held.other_copies), present && copy.fed());
            }
        }
        assert_eq!(a.open_uses.len(), b.open_uses.len());
        for (x, y) in a.open_uses.iter().zip(&b.open_uses) {
            assert!(Arc::ptr_eq(x, y));
        }
    };
    let first = &copies[0];
    let object = first.object().unwrap();
    compare(&[]);
    compare(&[first]);
    assert!(batch.deferred().open_uses.is_empty());
    lock_opened(object);
    compare(&[first, first]); // A held_lately hit must still see the open write.
    assert_eq!(batch.deferred().open_uses.len(), 1);
    let other = copies[2].object().unwrap();
    lock_opened(other);
    let all: Vec<_> = copies.iter().collect();
    compare(&all);
    compare(&all);
    let fed = &copies[1];
    let fed_ptr = Arc::as_ptr(fed) as usize;
    for list in [&single, &batch] {
        assert_eq!(list.held_lately[super::held_slot(fed_ptr, true)].load(Relaxed), fed_ptr);
        assert!(!list.hold_copy(fed));
    }
    assert_eq!(batch.deferred().open_uses.len(), 2);
    assert!(lock_closing(object) && lock_closing(other));
    let touch = |list| Touch::of(&[list], None, &PreludeNotes::default(), 0).held;
    assert_eq!(touch(&single), touch(&batch));
    assert_eq!(touch(&batch).len(), copies.len());
    batch.deferred().note_object_readers(0, 7);
    batch.deferred().note_object_readers(1, 9);
    for copy in &copies {
        assert_eq!(Arc::strong_count(copy), 3);
        if !copy.fed() {
            assert_eq!(objdirect::prior_readers(copy, 10), [7, 9]);
        }
    }
    single.clear();
    batch.clear();
    for list in [&single, &batch] {
        assert!(list.held_lately.iter().all(|slot| slot.load(Relaxed) == 0));
    }
    assert!(touch(&batch).is_empty());
    assert!(batch.take_open_uses().is_empty());
    assert!(copies.iter().all(|c| Arc::strong_count(c) == 1));
    compare(&[&copies[1], &copies[1]]); // Only the fed heap survives this recording.
    assert!(batch.deferred().direct_readers.is_empty());
    batch.deferred().note_object_readers(0, 11);
    compare(&[first, first]);
    batch.deferred().note_object_readers(0, 12);
    for (i, copy) in copies.iter().enumerate().filter(|(_, c)| !c.fed()) {
        assert_eq!(objdirect::prior_readers(copy, 13), if i == 0 { [12, 9] } else { [7, 9] });
    }
    compare(&all);
    assert_eq!(touch(&batch).len(), copies.len());
    assert!(batch.take_open_uses().is_empty());
}
