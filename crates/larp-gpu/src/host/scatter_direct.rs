//! Experimental DIRECT scatter for coalesced, held graphics work. The
//! dedicated queue, its fence and its pools never own these commands.
use super::*;
use crate::queues::GRAPHICS;
use crate::submit_trace::detail::{Phase, phase};

pub(super) struct State {
    pool: Mutex<LeasePool<Lease>>,
    // The first GRAPHICS signal behind the latest direct dispatch. Only
    // published after the signal, while still holding the submission lock.
    sent: AtomicU64,
    copy_waited: AtomicU64,
    compute_waited: AtomicU64,
}

pub(super) struct Lease {
    cmd: ScatterCmd,
    buf: ScatterBuf,
}

fn simple_dma<T>(batch: &[T], kind: impl Fn(&T) -> CopyClass) -> Option<&T> {
    let [copy] = batch else { return None };
    matches!(kind(copy), CopyClass::Taken).then_some(copy)
}

// Reject shared endpoints even though the ordinary path orders COPY first.
// The size of an upload does not identify a resource or prove independence.
fn distinct(dma: [usize; 2], heap: [usize; 2]) -> bool {
    dma[0] != dma[1] && heap[0] != heap[1] && !dma.iter().any(|id| heap.contains(id))
}

pub(super) fn candidate<'a>(
    direct: Option<&State>,
    held: bool,
    prelude: Option<&'a mut PreludeSends>,
    dma: &[CopyRef<'_>],
) -> Option<(&'a mut PreludeSends, [usize; 2])> {
    direct?;
    let prelude = prelude?;
    if !held || prelude.direct.is_some() {
        return None;
    }
    let copy = simple_dma(dma, |c| c.class)?;
    Some((
        prelude,
        [copy.from.as_raw() as usize, copy.to.as_raw() as usize],
    ))
}

impl State {
    pub(super) fn configured() -> Option<Box<Self>> {
        if cfg!(feature = "diagnostics") || !larp_core::switch::on("LARP_SCATTER_DIRECT") {
            return None;
        }
        tracing::info!("direct scatter: held GRAPHICS trial enabled");
        Some(Box::new(Self {
            pool: Mutex::new(LeasePool::new(
                SCATTER_MAX_IDLE_CMDS,
                SCATTER_MAX_IDLE_BUF_BYTES,
            )),
            sent: AtomicU64::new(0),
            copy_waited: AtomicU64::new(0),
            compute_waited: AtomicU64::new(0),
        }))
    }

    fn acquire(&self, host: &Host, bytes: u64) -> Option<Lease> {
        // SAFETY: this pool only contains lists signalled on GRAPHICS.
        let completed = unsafe { host.fences[GRAPHICS].GetCompletedValue() };
        let reuse = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_best_idle(completed, |_, capacity| capacity >= bytes);
        if let Some(lease) = reuse {
            // SAFETY: this closed list and its own allocator are idle.
            unsafe {
                lease.cmd.alloc.Reset().ok()?;
                lease.cmd.list.Reset(&lease.cmd.alloc, None).ok()?;
            }
            return Some(lease);
        }
        let buf = HeapScatter::make_buf(host, bytes)?;
        let cmd = HeapScatter::make_cmd(host, D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        Some(Lease { cmd, buf })
    }

    /// The caller already proved an eligible disjoint set with a single
    /// source. No queue operation or ownership transfer until Close succeeds.
    pub(super) fn prepare(
        &self,
        host: &Host,
        scatter: &HeapScatter,
        prelude: &mut PreludeSends,
        dma: [usize; 2],
        copies: &[CopyRef<'_>],
        bytes: u64,
    ) -> bool {
        let first = &copies[0];
        if !distinct(
            dma,
            [first.from.as_raw() as usize, first.to.as_raw() as usize],
        ) {
            return false;
        }
        let Some(mut lease) = self.acquire(host, bytes) else {
            return false;
        };
        let list = &lease.cmd.list;
        let Ok(command) = list.cast::<ID3D12CommandList>() else {
            return false;
        };
        phase(Phase::ScatterPack);
        let packed = lease.buf.pack(copies, true);
        phase(Phase::ScatterPacked);
        crate::cardzones::layer(list, false, "layer: DIRECT heap scatter");
        scatter.record(list, first.to, lease.buf.gpu_va, packed.as_slice());
        crate::cardzones::layer_close(list);
        // SAFETY: this list is open, private, and has never been submitted.
        let closed = unsafe { list.Close() }.is_ok();
        crate::cardzones::finish_direct_layer(list, closed);
        if !closed {
            return false;
        }
        // Insert before pre-existing texture helpers as well as title lists.
        // The normal prepend shifts every group end, even an empty first run.
        prelude.lists.insert(0, Some(command));
        prelude.direct = Some(lease);
        true
    }

    pub(super) fn publish(&self, host: &Host, lease: Lease, first_mark: u64) {
        // Both normal and early-flushed preludes precede this signal. The
        // regular title COMPUTE waits include sends_at, even with no flights.
        // Do not lower an existing, later marker for coalesced texture work.
        host.sends_at.fetch_max(first_mark, Ordering::Release);
        self.sent.store(first_mark, Ordering::Release);
        // SAFETY: a plain query of this pool's only completion fence.
        let completed = unsafe { host.fences[GRAPHICS].GetCompletedValue() };
        let bytes = lease.buf.cap_bytes;
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(lease, first_mark, bytes, completed);
        static DIRECT: AtomicU64 = AtomicU64::new(0);
        let count = DIRECT.fetch_add(1, Ordering::Relaxed) + 1;
        if count == 1 || count % 1024 == 0 {
            tracing::info!(count, first_mark, "direct scatter: graphics submissions");
        }
    }

    /// A later writer on either other engine must not race the previous
    /// DIRECT writer. Never use a graphics value with the scatter fence.
    pub(super) fn order_writer(&self, host: &Host, engine: usize) {
        let (queue, waited) = match engine {
            queue_probe::DMA => (&host.copy_queue, &self.copy_waited),
            queue_probe::SCATTER => (&host.scatter_queue, &self.compute_waited),
            _ => unreachable!(),
        };
        let fence = &host.fences[GRAPHICS];
        let value = self.sent.load(Ordering::Acquire);
        // SAFETY: a plain query. All submissions and waits are serialized.
        if let Some(v) = fence_wait_needed(value, waited, || unsafe { fence.GetCompletedValue() }) {
            // SAFETY: this value has already been signalled on GRAPHICS.
            if let Err(e) = unsafe { queue.Wait(fence, v) } {
                fail(format_args!(
                    "could not order heap writer behind DIRECT scatter ({e})"
                ));
            }
            queue_probe::wait(engine, GRAPHICS, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_taken_upload_with_distinct_endpoints_is_eligible() {
        use CopyClass::*;
        let pick = |items: &[CopyClass]| simple_dma(items, |x| *x).is_some();
        assert!(pick(&[Taken]));
        for no in [
            &[][..],
            &[Pieces],
            &[Heap],
            &[Object],
            &[Taken, Taken],
            &[Taken, Heap],
        ] {
            assert!(!pick(no));
        }
        assert!(distinct([1, 2], [3, 4]));
        for other in [[1, 3], [3, 2], [3, 1], [2, 3], [3, 3]] {
            assert!(!distinct([1, 2], other));
        }
    }

    #[test]
    fn both_other_writers_wait_once_and_only_graphics_completion_releases_the_lease() {
        let copy = AtomicU64::new(0);
        let compute = AtomicU64::new(0);
        let mut pool = LeasePool::new(2, 128);
        pool.put("direct", 15, 64, 13);
        for engine in [&copy, &compute] {
            assert_eq!(fence_wait_needed(15, engine, || 13), Some(15));
            assert_eq!(
                fence_wait_needed(15, engine, || panic!("duplicate wait")),
                None
            );
            assert_eq!(fence_wait_needed(16, engine, || 16), None);
        }
        assert_eq!(pool.take_best_idle(14, |_, _| true), None);
        assert_eq!(pool.take_best_idle(15, |_, _| true), Some("direct"));
    }

    #[test]
    fn direct_precedes_existing_helpers_and_moves_group_marks() {
        let mut prefix = vec!["texture", "mip"];
        prefix.insert(0, "direct");
        let mut lists = vec!["first", "second"];
        let mut ends = [0, 1, 2];
        prepend_batch(&mut prefix, &mut lists, &mut ends);
        assert_eq!(lists, ["direct", "texture", "mip", "first", "second"]);
        assert_eq!(ends, [3, 4, 5]);
    }

    #[test]
    #[ignore = "requires a fresh native D3D12 process with LARP_SCATTER_DIRECT=1"]
    fn direct_scatter_roundtrip() {
        use std::time::{Duration, Instant};
        let host = crate::host::host().expect("native D3D12");
        let direct = host.direct_scatter.as_ref().expect("enable DIRECT scatter");
        let mut submitted = host.submitted.lock().unwrap();
        let size = (MIN_SCATTER_COPIES * 4) as u64;
        let (src, ptr) = host.upload_buffer(Pool::Upload, 2 * size).unwrap();
        let dst = host.uav_buffer(Pool::FedHeap, size).unwrap();
        let taken = host.uav_buffer(Pool::FedHeap, size).unwrap();
        let (other, _) = host.upload_buffer(Pool::Upload, size).unwrap();
        let rb = host.read_back_buffer(Pool::FedHeap, 4 * size).unwrap();
        let batches = |offset: u64| -> Vec<CopyRef<'_>> {
            (0..MIN_SCATTER_COPIES)
                .map(|k| CopyRef {
                    class: CopyClass::Heap,
                    to: &dst,
                    from: &src,
                    offset: offset + 4 * k as u64,
                    at: size - 4 * (k as u64 + 1),
                    len: 4,
                })
                .collect()
        };
        let dma = [CopyRef {
            class: CopyClass::Taken,
            to: &taken,
            from: &other,
            offset: 0,
            at: 0,
            len: size,
        }];
        // SAFETY: mapped private upload allocation, all resources and lists
        // live until the last signal. No other threads submit in this test.
        unsafe {
            let input: Vec<u32> = (1..=2 * MIN_SCATTER_COPIES as u32).collect();
            std::ptr::copy_nonoverlapping(input.as_ptr(), ptr.cast::<u32>(), input.len());
            let mut held = Vec::new();
            for pass in 0..4 {
                let mut prelude = PreludeSends::default();
                let batch = batches(if pass % 2 == 0 { 0 } else { size });
                assert!(candidate(Some(direct), false, Some(&mut prelude), &dma).is_none());
                assert!(candidate(None, true, Some(&mut prelude), &dma).is_none());
                assert!(candidate(Some(direct), true, None, &dma).is_none());
                if pass == 3 {
                    host.copy_send_refs(
                        1,
                        &[CopyRef {
                            class: CopyClass::Heap,
                            from: &src,
                            to: &dst,
                            at: 0,
                            offset: size,
                            len: size,
                        }],
                    );
                    host.signal_copies();
                } else {
                    host.copy_send_refs(1, &dma);
                    host.signal_copies();
                    let route = candidate(Some(direct), pass != 1, Some(&mut prelude), &dma);
                    assert!(host.send_disjoint_heap_scatter(&batch, route));
                }
                assert_eq!(prelude.direct.is_some(), pass == 0 || pass == 2);
                // The normal case and the early helper flush both have to
                // observe all earlier COPY work and the previous COMPUTE pass.
                if pass == 2 {
                    host.flush_prelude_sends(&mut prelude);
                }
                let reader = HeapScatter::make_cmd(host, D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                reader
                    .list
                    .CopyBufferRegion(&rb, pass * size, &dst, 0, size);
                reader.list.Close().unwrap();
                let mut lists = vec![Some(reader.list.cast().unwrap())];
                let mut ends = Vec::new();
                prelude.prepend_into(&mut lists, &mut ends);
                host.behind_copies(GRAPHICS);
                let (_, fence) = host
                    .send_groups(&mut submitted, GRAPHICS, &lists, &ends)
                    .unwrap();
                if let Some(lease) = prelude.direct.take() {
                    direct.publish(host, lease, fence);
                }
                held.push(reader);
            }
            let target = submitted[GRAPHICS];
            let end = Instant::now() + Duration::from_secs(8);
            while host.fences[GRAPHICS].GetCompletedValue() < target {
                assert!(Instant::now() < end, "DIRECT/COPY/COMPUTE ordering timeout");
                std::thread::yield_now();
            }
            host.device.GetDeviceRemovedReason().unwrap();
            let mut ptr = std::ptr::null_mut();
            rb.Map(0, None, Some(&mut ptr)).unwrap();
            let words = std::slice::from_raw_parts(ptr.cast::<u32>(), 4 * MIN_SCATTER_COPIES);
            for (pass, chunk) in words.chunks_exact(MIN_SCATTER_COPIES).enumerate() {
                for (i, &got) in chunk.iter().enumerate() {
                    let k = if pass == 3 {
                        i
                    } else {
                        MIN_SCATTER_COPIES - i - 1
                    };
                    assert_eq!(
                        got,
                        input[(pass % 2) * MIN_SCATTER_COPIES + k],
                        "pass {pass}, word {i}"
                    );
                }
            }
            rb.Unmap(0, None);
            eprintln!("D3D12 message queue active: {}", host.messages.is_some());
            assert_eq!(host.log_messages(), None);
        }
    }
}
