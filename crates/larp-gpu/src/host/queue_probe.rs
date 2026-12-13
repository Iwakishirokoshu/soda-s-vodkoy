//! Opt-in queues trace. Raw GPU ticks only become comparable via the calibration
//! of the queue that produced them. CPU observations of SDK fences are bounds,
//! never substituted for GPU timestamps. No new submissions, signals or waits.
use super::CopyRef;
use crate::queue::system_timestamp as now;
use std::io::{self, Write};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::{Direct3D12::*, Dxgi::Common::DXGI_SAMPLE_DESC};
use windows::core::Interface;

pub(super) const DMA: usize = 2;
pub(super) const SCATTER: usize = 3;
pub(super) const TILES: usize = 4;
pub(super) const PRESENT: usize = 5;
pub(crate) const SDK: usize = 6;
const SLOTS: usize = 512;
static TRACE: OnceLock<Trace> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);
static MISSED: AtomicU64 = AtomicU64::new(0);
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Bank {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    mapped: usize,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    hz: u64,
    next: AtomicU64,
    busy: [AtomicBool; SLOTS],
}

impl Bank {
    fn new(
        device: &ID3D12Device,
        queue: &ID3D12CommandQueue,
        fence: &ID3D12Fence,
        copy: bool,
    ) -> Option<Self> {
        let mut heap: Option<ID3D12QueryHeap> = None;
        let mut back: Option<ID3D12Resource> = None;
        let mut addr = std::ptr::null_mut();
        let hz;
        // SAFETY: queue, fence and all newly allocated objects share this device.
        // Query support is optional for COPY. Do not issue queries if unsupported.
        unsafe {
            if copy {
                let mut opt = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
                device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS3,
                        (&raw mut opt).cast(),
                        size_of_val(&opt) as u32,
                    )
                    .ok()?;
                if !opt.CopyQueueTimestampQueriesSupported.as_bool() {
                    return None;
                }
            }
            hz = queue.GetTimestampFrequency().ok()?;
            if hz == 0 {
                return None;
            }
            let ty = if copy {
                D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP
            } else {
                D3D12_QUERY_HEAP_TYPE_TIMESTAMP
            };
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: ty,
                        Count: (SLOTS * 2) as u32,
                        NodeMask: 0,
                    },
                    &mut heap,
                )
                .ok()?;
            let props = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: (SLOTS * 16) as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            device
                .CreateCommittedResource(
                    &props,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut back,
                )
                .ok()?;
            back.as_ref()?.Map(0, None, Some(&mut addr)).ok()?;
            if addr.is_null() {
                return None;
            }
        }
        Some(Self {
            heap: heap?,
            back: back?,
            mapped: addr as usize,
            queue: queue.clone(),
            fence: fence.clone(),
            hz,
            next: AtomicU64::new(0),
            busy: [const { AtomicBool::new(false) }; SLOTS],
        })
    }
    fn claim(&self) -> Option<usize> {
        let i = self.next.fetch_add(1, Ordering::Relaxed) as usize % SLOTS;
        if self.busy[i].swap(true, Ordering::AcqRel) {
            MISSED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(i)
    }
    fn calibration(&self) -> (u64, u64) {
        let (mut gpu, mut qpc) = (0, 0);
        // SAFETY: plain output parameters on the live source queue.
        if unsafe { self.queue.GetClockCalibration(&mut gpu, &mut qpc) }.is_err() {
            return (0, 0);
        }
        (gpu, qpc)
    }
    fn read_done(&self, slot: usize) -> [u64; 2] {
        // SAFETY: only the writer calls this, after the corresponding signal
        // completed. Never recycle the range while CPU or GPU can still use it.
        let pair = unsafe { std::ptr::read_volatile((self.mapped as *const [u64; 2]).add(slot)) };
        self.busy[slot].store(false, Ordering::Release);
        pair
    }
}

struct Trace {
    banks: [Option<Bank>; 2],
    tx: mpsc::SyncSender<Event>,
}
impl Trace {
    fn bank(&self, queue: usize) -> Option<&Bank> {
        self.banks[queue - DMA].as_ref()
    }
    fn emit(&self, event: Event) {
        // A dropped timestamp event leaves its slot quarantined, not reusable
        // before the fence. Report loss rather than blocking a recording thread.
        if self.tx.try_send(event).is_err() {
            LOST.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[inline]
pub(crate) fn enabled() -> bool {
    TRACE.get().is_some()
}

pub(super) fn init(
    device: &ID3D12Device,
    dma: &ID3D12CommandQueue,
    dma_fence: &ID3D12Fence,
    scatter: &ID3D12CommandQueue,
    scatter_fence: &ID3D12Fence,
) {
    if !crate::cardzones::road::endpoints() || !crate::cardzones::road::enabled() || enabled() {
        return;
    }
    let Some(mut path) = std::env::var_os("LARP_SUBMIT_TRACE") else {
        return;
    };
    path.push(".queues.tsv");
    let start = || -> io::Result<()> {
        let file = std::fs::File::create_new(&path)?;
        let (tx, rx) = mpsc::sync_channel(8192);
        let banks = [
            Bank::new(device, dma, dma_fence, true),
            Bank::new(device, scatter, scatter_fence, false),
        ];
        let support = (banks[0].is_some(), banks[1].is_some());
        if TRACE.set(Trace { banks, tx }).is_err() {
            return Ok(());
        }
        let device = device.clone();
        std::thread::Builder::new()
            .name("cnf-queues".into())
            .spawn(move || {
                if let Err(e) = writer(rx, io::BufWriter::with_capacity(256 * 1024, file), device) {
                    tracing::error!(%e,"queue timeline writer stopped");
                }
            })?;
        tracing::info!(target:"larp_gpu::host", ?path, dma=support.0, scatter=support.1,"queue timestamp probes");
        Ok(())
    };
    if let Err(e) = start() {
        tracing::error!(%e, "queue trace unavailable");
    }
}

#[derive(Clone, Copy)]
struct Key {
    group: u64,
    frame: u64,
}
impl Key {
    fn current() -> Self {
        Self {
            group: crate::submit_trace::detail::current(),
            frame: crate::frame::current(),
        }
    }
}
struct Marker {
    key: Key,
    id: u64,
    queue: usize,
    slot: Option<usize>,
    list: usize,
    start: u64,
}
struct Sent {
    marker: Marker,
    value: u64,
    submitted: u64,
    counts: [u64; 8],
    dst: usize,
    sources: usize,
}
pub(super) struct Stamp(Option<Marker>);
impl Stamp {
    pub(super) fn start(queue: usize, list: &ID3D12GraphicsCommandList) -> Self {
        let Some(t) = TRACE.get() else {
            return Self(None);
        };
        let slot = t.bank(queue).and_then(|b| {
            let i = b.claim()?;
            // SAFETY: open list on the matching queue, reserved query index.
            unsafe { list.EndQuery(&b.heap, D3D12_QUERY_TYPE_TIMESTAMP, (i * 2) as u32) };
            Some(i)
        });
        Self(Some(Marker {
            key: Key::current(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            queue,
            slot,
            list: list.as_raw() as usize,
            start: now(),
        }))
    }
    pub(super) fn end(&self, list: &ID3D12GraphicsCommandList) {
        let Some(m) = &self.0 else { return };
        if let Some(i) = m.slot {
            let b = TRACE.get().unwrap().bank(m.queue).unwrap();
            // SAFETY: both timestamps belong to this list and slot. The heap
            // and mapped destination are retained until process termination.
            unsafe {
                list.EndQuery(&b.heap, D3D12_QUERY_TYPE_TIMESTAMP, (i * 2 + 1) as u32);
                list.ResolveQueryData(
                    &b.heap,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    (i * 2) as u32,
                    2,
                    &b.back,
                    (i * 16) as u64,
                );
            }
        }
    }
    pub(super) fn resource(&self, c: &CopyRef<'_>, len: u64) {
        if let Some(m) = &self.0 {
            TRACE.get().unwrap().emit(Event::Range([
                m.id,
                c.class as u64,
                c.from.as_raw() as u64,
                c.offset,
                c.to.as_raw() as u64,
                c.at,
                len,
            ]));
        }
    }
    pub(super) fn sent(self, value: u64, counts: [u64; 8], dst: usize, sources: usize) {
        if let Some(marker) = self.0 {
            TRACE.get().unwrap().emit(Event::Sent(Sent {
                marker,
                value,
                submitted: now(),
                counts,
                dst,
                sources,
            }));
        }
    }
}

struct Texture {
    key: Key,
    list: usize,
    upload: bool,
    src: usize,
    dst: usize,
    desc: D3D12_RESOURCE_DESC,
    source: u64,
    sub: u32,
}

pub(super) fn show(list: &ID3D12GraphicsCommandList, handle: u64, texture: &ID3D12Resource) {
    if let Some(t) = TRACE.get() {
        let k = Key::current();
        t.emit(Event::Show([
            k.group,
            k.frame,
            now(),
            list.as_raw() as u64,
            handle,
            texture.as_raw() as u64,
        ]));
    }
}

pub(super) fn mip(
    list: &ID3D12GraphicsCommandList,
    upload: bool,
    src: &ID3D12Resource,
    dst: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
    source: u64,
    sub: u32,
) {
    let Some(t) = TRACE.get() else { return };
    t.emit(Event::Mip(Texture {
        key: Key::current(),
        list: list.as_raw() as usize,
        upload,
        src: src.as_raw() as usize,
        dst: dst.as_raw() as usize,
        desc: *desc,
        source,
        sub,
    }));
}

pub(super) fn wait(queue: usize, producer: usize, value: u64) {
    if let Some(t) = TRACE.get() {
        let k = Key::current();
        t.emit(Event::Wait([
            k.group,
            k.frame,
            now(),
            queue as u64,
            producer as u64,
            value,
        ]));
    }
}
pub(super) fn signal(queue: usize, value: u64) {
    if let Some(t) = TRACE.get() {
        let k = Key::current();
        t.emit(Event::Signal([
            k.group,
            k.frame,
            now(),
            queue as u64,
            value,
        ]));
    }
}

struct Watch {
    frame: u64,
    reflex: u64,
    queue: usize,
    fence: ID3D12Fence,
    value: u64,
    from: u64,
    not_done: u64,
}
pub(crate) fn watch(frame: u64, reflex: u64, queue: usize, fence: &ID3D12Fence, value: u64) {
    if value == 0 {
        return;
    }
    if let Some(t) = TRACE.get() {
        t.emit(Event::Watch(Watch {
            frame,
            reflex,
            queue,
            fence: fence.clone(),
            value,
            from: now(),
            not_done: 0,
        }));
    }
}
pub(super) fn present(
    frame: u64,
    reflex: u64,
    index: u32,
    began: u64,
    returned: u64,
    result: bool,
) {
    if let Some(t) = TRACE.get() {
        t.emit(Event::Present([
            frame,
            reflex,
            index as u64,
            began,
            returned,
            result as u64,
        ]));
    }
}
pub(crate) fn fg(reflex: u64, code: i64, status: u64, shown: u64, sdk_value: u64) {
    if let Some(t) = TRACE.get() {
        t.emit(Event::Fg([
            reflex,
            now(),
            code as u64,
            status,
            shown,
            sdk_value,
        ]));
    }
}

enum Event {
    Sent(Sent),
    Range([u64; 7]),
    Mip(Texture),
    Show([u64; 6]),
    Wait([u64; 6]),
    Signal([u64; 5]),
    Watch(Watch),
    Present([u64; 6]),
    Fg([u64; 6]),
}

fn line(w: &mut impl Write, tag: char, data: &[u64]) -> io::Result<()> {
    write!(w, "{tag}")?;
    for value in data {
        write!(w, "\t{value}")?;
    }
    writeln!(w)
}
fn header(w: &mut impl Write) -> io::Result<()> {
    let mut hz = 0;
    // SAFETY: simple output value.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut hz) };
    writeln!(w, "#qpc_hz\t{hz}")?;
    writeln!(
        w,
        "#K\tqueue\tavailable\tgpu_hz\tgpu_cal\tqpc_cal\tobserved"
    )?;
    writeln!(
        w,
        "#Q\tid\tgroup\tframe\tqueue\tlist\tvalue\tbegin_cpu\tsent_cpu\tgpu_start\tgpu_end\theap_n\theap_bytes\tobject_n\tobject_bytes\ttaken_n\ttaken_bytes\tpieces_n\tpieces_bytes\tdst\tsource_runs"
    )?;
    writeln!(w, "#R\tid\tclass\tsrc\toffset\tdst\tat\tbytes")?;
    writeln!(w, "#H\tgroup\tframe\tat\tlist\thandle\tdst")?;
    writeln!(
        w,
        "#M\tgroup\tframe\tlist\tupload\tsrc\tdst\tsrc_offset_or_sub\tdst_sub\twidth\theight\tdepth\tformat\trows\trow_bytes\tpayload\tfootprint"
    )?;
    writeln!(w, "#W\tgroup\tframe\tat\tqueue\tproducer\tvalue")?;
    writeln!(w, "#S\tgroup\tframe\tat\tqueue\tvalue")?;
    writeln!(
        w,
        "#P\tframe\treflex\tindex\tpresent_start\tpresent_return\tok"
    )?;
    writeln!(w, "#F\treflex\tat\tcode_bits\tstatus\tshown\tsdk_value")?;
    writeln!(
        w,
        "#B\tframe\treflex\tqueue\tfence\tvalue\trequested\tlast_incomplete\tfirst_complete"
    )?;
    writeln!(w, "#D\tat\tlost\tbusy\tinvalid\tpending\twatches")
}
fn calibration(t: &Trace, w: &mut impl Write) -> io::Result<()> {
    for queue in [DMA, SCATTER] {
        let bank = t.bank(queue);
        let (gpu, qpc) = bank.map_or((0, 0), Bank::calibration);
        line(
            w,
            'K',
            &[
                queue as u64,
                bank.is_some() as u64,
                bank.map_or(0, |b| b.hz),
                gpu,
                qpc,
                now(),
            ],
        )?;
    }
    Ok(())
}
fn texture(w: &mut impl Write, device: &ID3D12Device, m: Texture) -> io::Result<()> {
    let (mut placed, mut rows, mut row_bytes, mut footprint) =
        (D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(), 0, 0, 0);
    // SAFETY: a copied resource description and one valid destination index.
    // No original resource is touched by the worker.
    unsafe {
        device.GetCopyableFootprints(
            &m.desc,
            m.sub,
            1,
            0,
            Some(&mut placed),
            Some(&mut rows),
            Some(&mut row_bytes),
            Some(&mut footprint),
        )
    };
    let d = placed.Footprint;
    let payload = row_bytes
        .saturating_mul(rows as u64)
        .saturating_mul(d.Depth as u64);
    line(
        w,
        'M',
        &[
            m.key.group,
            m.key.frame,
            m.list as u64,
            m.upload as u64,
            m.src as u64,
            m.dst as u64,
            m.source,
            m.sub as u64,
            d.Width as u64,
            d.Height as u64,
            d.Depth as u64,
            d.Format.0 as u64,
            rows as u64,
            row_bytes,
            payload,
            footprint,
        ],
    )
}
fn write_sent(w: &mut impl Write, s: Sent, ticks: [u64; 2]) -> io::Result<()> {
    let m = s.marker;
    let [a, b, c, d, e, f, g, h] = s.counts;
    line(
        w,
        'Q',
        &[
            m.id,
            m.key.group,
            m.key.frame,
            m.queue as u64,
            m.list as u64,
            s.value,
            m.start,
            s.submitted,
            ticks[0],
            ticks[1],
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            s.dst as u64,
            s.sources as u64,
        ],
    )
}
fn reached(done: u64, requested: u64) -> bool {
    done != u64::MAX && requested != 0 && done >= requested
}
fn writer(rx: mpsc::Receiver<Event>, mut w: impl Write, device: ID3D12Device) -> io::Result<()> {
    let t = TRACE.get().unwrap();
    header(&mut w)?;
    calibration(t, &mut w)?;
    w.flush()?;
    let mut last = Instant::now();
    let mut poll = Instant::now();
    let mut spans = Vec::<Sent>::new();
    let mut watches = Vec::<Watch>::new();
    let mut invalid = 0u64;
    loop {
        let timeout = if spans.is_empty() && watches.is_empty() {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(1)
        };
        match rx.recv_timeout(timeout) {
            Ok(Event::Sent(s)) if s.marker.slot.is_some() => spans.push(s),
            Ok(Event::Sent(s)) => write_sent(&mut w, s, [0; 2])?,
            Ok(Event::Range(v)) => line(&mut w, 'R', &v)?,
            Ok(Event::Mip(m)) => texture(&mut w, &device, m)?,
            Ok(Event::Show(v)) => line(&mut w, 'H', &v)?,
            Ok(Event::Signal(v)) => line(&mut w, 'S', &v)?,
            Ok(Event::Wait(v)) => line(&mut w, 'W', &v)?,
            Ok(Event::Watch(v)) => watches.push(v),
            Ok(Event::Present(v)) => line(&mut w, 'P', &v)?,
            Ok(Event::Fg(v)) => line(&mut w, 'F', &v)?,
            Err(mpsc::RecvTimeoutError::Disconnected) => return w.flush(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if poll.elapsed() < Duration::from_micros(150) {
            continue;
        }
        poll = Instant::now();
        if !spans.is_empty() {
            // Poll the original queue fences on this thread. No completion
            // lookup, event registration or fence wait in the submitter.
            let done = t.banks.each_ref().map(|b| {
                b.as_ref().map_or(0, |b| {
                    // SAFETY: retained queue fence.
                    unsafe { b.fence.GetCompletedValue() }
                })
            });
            let mut i = 0;
            while i < spans.len() {
                let s = &spans[i];
                let q = s.marker.queue;
                if !reached(done[q - DMA], s.value) {
                    i += 1;
                    continue;
                }
                let s = spans.swap_remove(i);
                let ticks = t.bank(q).unwrap().read_done(s.marker.slot.unwrap());
                if ticks[0] == 0 || ticks[1] < ticks[0] {
                    invalid += 1;
                }
                write_sent(&mut w, s, ticks)?;
            }
        }
        let mut i = 0;
        while i < watches.len() {
            let v = &mut watches[i];
            let at = now();
            // SAFETY: the observer retains only an independent fence reference.
            let done = unsafe { v.fence.GetCompletedValue() };
            let ok = reached(done, v.value);
            if !ok && done != u64::MAX && watches.len() <= 256 {
                watches[i].not_done = at;
                i += 1;
                continue;
            }
            let v = watches.swap_remove(i);
            if !ok {
                invalid += 1;
            }
            line(
                &mut w,
                'B',
                &[
                    v.frame,
                    v.reflex,
                    v.queue as u64,
                    v.fence.as_raw() as u64,
                    v.value,
                    v.from,
                    v.not_done,
                    if ok { now() } else { 0 },
                ],
            )?;
        }
        if last.elapsed() >= Duration::from_millis(250) {
            calibration(t, &mut w)?;
            line(
                &mut w,
                'D',
                &[
                    now(),
                    LOST.load(Ordering::Relaxed),
                    MISSED.load(Ordering::Relaxed),
                    invalid,
                    spans.len() as u64,
                    watches.len() as u64,
                ],
            )?;
            w.flush()?;
            last = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_or_removed_fences_never_release_readbacks() {
        assert!(!reached(u64::MAX, 1));
        assert!(!reached(3, 0));
        assert!(!reached(22, 23));
        assert!(reached(23, 23));
        assert!(reached(24, 23));
    }

    #[test]
    fn queue_headers_match_data_and_empty_calibration_is_explicit() {
        let mut v = vec![];
        header(&mut v).unwrap();
        let marker = Marker {
            key: Key {
                group: 18,
                frame: 22,
            },
            id: 11,
            queue: DMA,
            slot: None,
            list: 95,
            start: 812,
        };
        write_sent(
            &mut v,
            Sent {
                marker,
                value: 7,
                submitted: 920,
                counts: [1, 16, 0, 0, 0, 0, 0, 0],
                dst: 0,
                sources: 0,
            },
            [0, 0],
        )
        .unwrap();
        let text = String::from_utf8(v).unwrap();
        let keys = text
            .lines()
            .find(|r| r.starts_with("#Q\t"))
            .unwrap()
            .split('\t');
        let data = text.lines().last().unwrap().split('\t');
        assert_eq!(keys.clone().count(), data.clone().count());
        let cols = keys.zip(data).collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            (cols["group"], cols["frame"], cols["value"]),
            ("18", "22", "7")
        );
        assert_eq!(
            (cols["gpu_start"], cols["gpu_end"], cols["heap_bytes"]),
            ("0", "0", "16")
        );
    }

    #[test]
    #[ignore = "requires D3D12 and a fresh LARP_SUBMIT_TRACE with LARP_CARD_TIMES=queues, run alone"]
    fn queue_trace_native_roundtrip() {
        let _host = crate::host::host().expect("native D3D12");
        let trace = TRACE.get().expect("queues mode");
        let mut path = std::env::var_os("LARP_SUBMIT_TRACE").unwrap();
        path.push(".queues.tsv");
        let mut keep_alive = Vec::new();
        let mut expected = 0;
        for (q, ty) in [
            (DMA, D3D12_COMMAND_LIST_TYPE_COPY),
            (SCATTER, D3D12_COMMAND_LIST_TYPE_COMPUTE),
        ] {
            let Some(b) = trace.bank(q) else {
                assert_eq!(q, DMA);
                continue;
            };
            let (g, p) = b.calibration();
            assert!(g > 0 && p > 0 && b.hz > 0);
            let mut value = 0;
            for _ in 0..3 {
                // SAFETY: private allocator per list, kept alive through completion.
                unsafe {
                    let alloc: ID3D12CommandAllocator =
                        _host.device.CreateCommandAllocator(ty).unwrap();
                    let list: ID3D12GraphicsCommandList =
                        _host.device.CreateCommandList(0, ty, &alloc, None).unwrap();
                    let stamp = Stamp::start(q, &list);
                    stamp.end(&list);
                    list.Close().unwrap();
                    b.queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                    value += 1;
                    b.queue.Signal(&b.fence, value).unwrap();
                    stamp.sent(value, [0; 8], 0, 0);
                    watch(22, 23, q, &b.fence, value);
                    keep_alive.push((alloc, list));
                }
                expected += 1;
            }
        }
        let start = Instant::now();
        loop {
            let text = std::fs::read_to_string(&path).unwrap();
            let gpu: Vec<_> = text.lines().filter(|l| l.starts_with("Q\t")).collect();
            let bounds = text.lines().filter(|l| l.starts_with("B\t")).count();
            if gpu.len() == expected && bounds == expected {
                for l in gpu {
                    let vals: Vec<u64> =
                        l.split('\t').skip(1).map(|s| s.parse().unwrap()).collect();
                    assert!(vals[8] > 0 && vals[9] >= vals[8], "{l}");
                }
                assert!(
                    trace
                        .banks
                        .iter()
                        .flatten()
                        .all(|b| b.busy.iter().all(|x| !x.load(Ordering::Acquire)))
                );
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(8), "{text}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
