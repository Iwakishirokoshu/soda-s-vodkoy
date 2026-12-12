use std::cell::{Cell, RefCell};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

#[derive(Debug, PartialEq)]
enum Step {
    Slept { spins: u32, duration: Duration },
    Copied,
}

thread_local! {
    static SPINS: Cell<u32> = const { Cell::new(0) };
    static COPIES: Cell<usize> = const { Cell::new(0) };
    static STEPS: RefCell<Option<Sender<(Step, Sender<()>)>>> = const { RefCell::new(None) };
}

// Only the instrumented reader pauses. Dropping the reply lets it continue.
fn pause_at(step: Step) {
    STEPS.with_borrow(|steps| {
        if let Some(steps) = steps {
            let (resume, wait) = channel();
            if steps.send((step, resume)).is_ok() {
                let _ = wait.recv();
            }
        }
    });
}

pub(super) fn spin_loop() {
    std::hint::spin_loop();
    SPINS.set(SPINS.get().saturating_add(1));
}

pub(super) fn sleep(duration: Duration) {
    std::thread::sleep(duration);
    pause_at(Step::Slept {
        spins: SPINS.replace(0),
        duration,
    });
}

pub(super) fn read_words<const N: usize>(handle: u64) -> [u32; N] {
    let words = super::read_words(handle);
    COPIES.set(COPIES.get() + 1);
    pause_at(Step::Copied);
    words
}

#[test]
fn fallback_reuses_only_an_unchanged_locked_table_slot() {
    use super::{View, staged_slot, write_record};
    let mut slot = [0u64; 4];
    let handle = slot.as_mut_ptr() as u64;
    let mut desc = [0; 16];
    desc[10] = 0x2000;
    assert!(write_record(handle, View::Placed(false, [0; 14], desc)));

    // Other parallel tests can write unrelated slots in the same stripe.
    let probe = (0..64)
        .find_map(|_| {
            let probe = staged_slot(handle);
            COPIES.set(0);
            let view = probe.fallback_view(true);
            if super::stripe(handle).load(std::sync::atomic::Ordering::Acquire) != probe.version {
                return None;
            }
            assert!(matches!(view, Some(View::Placed(_, _, d)) if d[10] == 0x2000));
            assert_eq!(COPIES.get(), 0);
            Some(probe)
        })
        .expect("no stable read of the test slot");
    assert!(matches!(probe.fallback_view(false), Some(View::Placed(_, _, d)) if d[10] == 0x2000));
    assert!(COPIES.get() >= 1);

    // A later device write must win even when the table guard is still held.
    assert!(write_record(handle, View::Constant(0x4000, 256)));
    assert!(matches!(probe.fallback_view(true), Some(View::Constant(0x4000, 256))));
    assert!(staged_slot(handle).record.is_none());
}

#[test]
fn fallback_treats_empty_and_expired_views_as_absent() {
    let mut slot = [0u64; 4];
    let handle = slot.as_mut_ptr() as u64;
    assert!(super::staged_slot(handle).fallback_view(true).is_none());
    super::write_words(handle, u32::MAX, 1, Some([0; 5]));
    let expired = super::staged_slot(handle);
    assert!(expired.record.is_some());
    assert!(expired.fallback_view(true).is_none());
    assert!(expired.fallback_view(false).is_none());
}

#[test]
fn contended_reader_retries_until_the_record_is_published() {
    #[repr(align(32))]
    struct Slot([u32; 8]);
    let mut slot = Slot([0; 8]);
    let record = &raw mut slot.0;
    let handle = record as u64;
    let first = [1; 8];
    let last = [2; 8];

    std::thread::scope(|scope| {
        let (steps, events) = channel();
        let next = || {
            events
                .recv_timeout(Duration::from_secs(10))
                .expect("reader did not reach checkpoint")
        };
        let writer = super::writing(handle);
        // SAFETY: this aligned slot outlives the reader; it has not started yet.
        unsafe { (*record)[0] = first[0] };
        let reader = scope.spawn(move || {
            STEPS.set(Some(steps));
            super::read_record::<8>(handle)
        });

        let (step, resume) = next();
        assert_eq!(
            step,
            Step::Slept {
                spins: super::READ_SPINS,
                duration: Duration::from_millis(1)
            }
        );
        // SAFETY: the reader is paused after sleeping. Finish the partial record.
        unsafe { record.write(first) };
        drop(writer);
        drop(resume);

        // Other tests may briefly write a different slot in the same stripe.
        let resume = loop {
            let (step, resume) = next();
            if step == Step::Copied {
                break resume;
            }
        };
        let writer = super::writing(handle);
        // SAFETY: the reader copied the first record and is paused before validation.
        unsafe { record.write(last) };
        drop(writer);
        drop(events);
        drop(resume);
        assert_eq!(reader.join().unwrap(), last);
    });
}
