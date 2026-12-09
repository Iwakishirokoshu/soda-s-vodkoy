//! Manual burst, no matching of pixels or disk polling. GPU copies belong to the
//! original command list; only its fence callback may map or hand them to the writer.
pub(crate) mod probe;
use super::snapshot;
use crate::{barriers, host::HostList, object::This, pipeline::host::HostPipeline};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::*},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{Win32::Graphics::Direct3D12::*, core::Interface};
const SPAN: Duration = Duration::from_secs(2);
const MIB: u64 = 1 << 20;
static LIVE: AtomicBool = AtomicBool::new(false);
static CLIP: Mutex<Option<Arc<Clip>>> = Mutex::new(None);
// Independent GPU readback pools. Disk backlog holds ordinary RAM, never a GPU reservation.
static STAGE_BYTES: AtomicU64 = AtomicU64::new(0);
static RR_BYTES: AtomicU64 = AtomicU64::new(0);
static DISK_BYTES: AtomicU64 = AtomicU64::new(0);
const BUCKET_MS: u64 = 50;
const BUCKETS: usize = (SPAN.as_millis() as u64 / BUCKET_MS) as usize;
struct Budget([[u64; 2]; BUCKETS]);
impl Default for Budget {
    fn default() -> Self {
        Self([[0; 2]; BUCKETS])
    }
}
impl Budget {
    fn admit(&mut self, time: Duration, stage: bool, bytes: u64) -> bool {
        let bucket = (time.as_millis() / BUCKET_MS as u128) as usize;
        let Some(row) = self.0.get_mut(bucket) else {
            return false;
        };
        let used = &mut row[usize::from(stage)];
        let limit = if stage { 512 * MIB } else { 256 * MIB };
        if bytes > limit.saturating_sub(*used) {
            return false;
        }
        *used += bytes;
        true
    }
}
static SEQ: AtomicU64 = AtomicU64::new(1);
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
pub fn enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| std::env::var_os("LARP_RR_CAPTURE_DIR").is_some())
}
pub(crate) fn pending() -> bool {
    STAGE_BYTES.load(Relaxed) != 0 || RR_BYTES.load(Relaxed) != 0 || probe::pending()
}
pub(crate) fn active() -> bool {
    LIVE.load(Acquire)
}
pub(crate) fn current() -> Option<Arc<Clip>> {
    if !active() {
        return None;
    }
    lock(&CLIP)
        .as_ref()
        .filter(|c| c.start.elapsed() < SPAN)
        .cloned()
}
fn frame() -> u64 {
    crate::queue::presented() + 1
}
fn phase() -> &'static str {
    crate::cardzones::title_scope().unwrap_or("outside")
}
fn phase_id(name: &str) -> u32 {
    name.strip_prefix("phase ")
        .and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok())
        .unwrap_or(0)
}
fn band(w: u32, h: u32) -> D3D12_BOX {
    D3D12_BOX {
        left: 0,
        right: w,
        top: h * 34 / 100,
        bottom: (h * 76 / 100).max(h * 34 / 100 + 1).min(h),
        front: 0,
        back: 1,
    }
}
struct Lease(u64, &'static AtomicU64);
impl Lease {
    fn take(pool: &'static AtomicU64, n: u64, cap: u64) -> Option<Self> {
        pool.fetch_update(AcqRel, Relaxed, |b| b.checked_add(n).filter(|v| *v <= cap))
            .ok()
            .map(|_| Self(n, pool))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.1.fetch_sub(self.0, Release);
    }
}
pub(crate) struct Clip {
    dir: PathBuf,
    start: Instant,
    log: Mutex<BufWriter<File>>,
    selected: Mutex<HashMap<(u64, u32), Vec<usize>>>,
    binds: Mutex<HashMap<(u64, u64), (usize, u64, bool, &'static str)>>,
    budget: Mutex<Budget>,
    probe_budget: Mutex<[u64; BUCKETS]>,
    index: Mutex<BufWriter<File>>,
    saved: AtomicU64,
    miss: AtomicU64,
    events: AtomicU64,
}
impl Clip {
    fn note(&self, s: std::fmt::Arguments<'_>) {
        self.note_at(frame(), s)
    }
    fn note_at(&self, window: u64, s: std::fmt::Arguments<'_>) {
        let mut l = lock(&self.log);
        let i = self.events.fetch_add(1, Relaxed);
        {
            let _ = writeln!(
                l,
                "{}\t{}\t{}\t{}",
                i,
                self.start.elapsed().as_micros(),
                window,
                s
            );
        }
    }
    fn skip(&self, s: &str) {
        self.miss.fetch_add(1, Relaxed);
        self.note(format_args!("skip\t{s}"));
    }
    pub(crate) fn rr_info(
        &self,
        list: &HostList,
        d: u64,
        r: [u32; 2],
        u: [u32; 2],
        j: [f32; 2],
        e: f32,
        ms: f32,
        hit: bool,
        view: Option<[[f32; 4]; 4]>,
    ) {
        self.note(format_args!("rr-begin\tlist={} dispatch={d} render={r:?} output={u:?} jitter={j:?} exposure={e} frame_ms={ms} hit={hit} world_to_view={view:?}",list.id()));
    }
    pub(crate) fn evaluation(&self, list: &HostList, d: u64, reset: bool, ok: bool) {
        self.note(format_args!(
            "rr-end\tlist={} dispatch={d} reset={reset} success={ok}",
            list.id()
        ));
    }
    pub(crate) fn title(
        self: &Arc<Self>,
        list: &HostList,
        t: This,
        state: u32,
        size: [u32; 2],
        role: &str,
        d: u64,
    ) {
        match snapshot::source(list, t, state) {
            Ok((tex, layout)) => self.plane(list, &tex, size, layout, role, d),
            Err(e) => self.skip(&e),
        }
    }
    pub(crate) fn plane(
        self: &Arc<Self>,
        list: &HostList,
        tex: &ID3D12Resource,
        size: [u32; 2],
        layout: u32,
        role: &str,
        d: u64,
    ) {
        let desc = unsafe { tex.GetDesc() };
        let [w, h] = size;
        let fmt = desc.Format.0;
        let Some(bpp) = snapshot::size_of_pixel(fmt).or_else(|| {
            if role == "stage" && matches!(fmt, 23 | 27 | 29 | 90 | 91) {
                Some(4)
            } else {
                None
            }
        }) else {
            return;
        };
        if w == 0
            || h == 0
            || w > 8192
            || h > 8192
            || u64::from(w) > desc.Width
            || h > desc.Height
            || desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
        {
            return;
        }
        let rect = band(w, h);
        let overview = role == "rr-input";
        let area = if overview {
            D3D12_BOX {
                top: 0,
                bottom: h,
                ..rect
            }
        } else {
            rect
        };
        let pitch = (w as u64 * bpp as u64).next_multiple_of(256);
        let n = pitch * u64::from(area.bottom - area.top);
        let f = frame();
        let elapsed = self.start.elapsed();
        let stage = role == "stage";
        let id = SEQ.fetch_add(1, Relaxed);
        let name = format!("f{f:06}-l{}-e{id}-{role}", list.id());
        let lost = |why: &str| {
            self.miss.fetch_add(1, Relaxed);
            self.note_at(
                f,
                format_args!(
                    "skip\t{name} list={} dispatch={d} phase={} resource={:p} reason={why}",
                    list.id(),
                    phase(),
                    tex.as_raw()
                ),
            );
        };
        let (pool, cap) = if stage {
            (&STAGE_BYTES, 1024 * MIB)
        } else {
            (&RR_BYTES, 768 * MIB)
        };
        let Some(lease) = Lease::take(pool, n, cap) else {
            lost("GPU readback pool full");
            return;
        };
        if !lock(&self.budget).admit(elapsed, stage, n) {
            lost("time slice exhausted or capture ended");
            return;
        }
        let Some(host) = crate::host::host() else {
            return;
        };
        let [mut to, mut back] =
            barriers::around(tex, [0; 6], layout, barriers::ACCESS_COPY_SOURCE);
        if snapshot::copy_compatible(layout) {
            to.layout = [layout; 2];
            back.layout = [layout; 2];
        }
        barriers::record_textures(&list.list, &[to]);
        let read = crate::capture::read_back_region(&host.device, &list.list, tex, 0, Some(area));
        barriers::record_textures(&list.list, &[back]);
        let Some((buf, fp)) = read else {
            lost("readback allocation failed");
            return;
        };
        list.keep(tex);
        list.keep(&buf);
        self.note_at(f,format_args!("copy\t{name} dispatch={d} phase={} resource={:p} layout={layout} format={fmt} size={w}x{h} roi=0,{},{}x{}",phase(),tex.as_raw(),rect.top,w,rect.bottom-rect.top));
        list.push_horizon(Image {
            clip: self.clone(),
            buf,
            pitch: fp.Footprint.RowPitch as usize,
            offset: fp.Offset as usize,
            lease,
            meta: format!(
                "{f}\t{}\t{}\t{id}\t{role}\t{d}\t{}\t{:p}\t{fmt}\t{w}x{h}\t{}..{}\t{}",
                elapsed.as_micros(),
                list.id(),
                phase(),
                tex.as_raw(),
                rect.top,
                rect.bottom,
                name
            ),
            name,
            fmt,
            bpp,
            w,
            h,
            top: rect.top,
            bottom: rect.bottom,
            overview,
        });
    }
}
// The packaged launcher redirects stdout and tracing stderr separately until exit.
fn log_positions() -> Vec<(PathBuf, u64)> {
    ["play.log", "play.log.err"]
        .into_iter()
        .filter_map(|name| {
            let p = PathBuf::from("logs").join(name);
            let end = fs::metadata(&p).ok()?.len();
            Some((p, end))
        })
        .collect()
}
fn collect_logs(c: &Clip, at: Vec<(PathBuf, u64)>) {
    for (p, start) in at {
        let result = (|| -> io::Result<()> {
            let mut f = File::open(&p)?;
            let end = f.metadata()?.len();
            let from = start.saturating_sub(32768).min(end);
            f.seek(SeekFrom::Start(from))?;
            let mut out = File::create(c.dir.join(format!(
                "runtime-{}.txt",
                p.file_name().unwrap_or_default().to_string_lossy()
            )))?;
            writeln!(
                out,
                "Source byte offsets: excerpt starts {from}, hotkey {start}, end {end}"
            )?;
            io::copy(&mut f.take(end - from), &mut out)?;
            Ok(())
        })();
        if let Err(e) = result {
            c.note(format_args!("runtime-log-unavailable {p:?} {e}"));
        }
    }
}
impl Drop for Clip {
    fn drop(&mut self) {
        let _ = lock(&self.log).flush();
        let _ = lock(&self.index).flush();
        let _ = fs::write(
            self.dir.join("summary.txt"),
            format!(
                "images_saved={} skips={} logged_events={} event_limit=none; frames.tsv contains fence-completed images and write results\nWall clock recording is two seconds. Counts and filenames refer to CPU recording windows, not generated frames. Join copies by event/list to submission. Missing images must not be interpreted as clean pixels. Raw files are little-endian packed native DXGI, full width, ROI in timeline.tsv. PPM is a tonemapped overview of the native RR input.\n",
                self.saved.load(Relaxed),
                self.miss.load(Relaxed),
                self.events.load(Relaxed)
            ),
        );
    }
}
pub(crate) fn arm() {
    if !enabled() {
        return;
    }
    let mut slot = lock(&CLIP);
    if slot.is_some() {
        return;
    }
    let base = PathBuf::from(std::env::var_os("LARP_RR_CAPTURE_DIR").unwrap_or_default());
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let dir = base.join(format!("horizon-{id}-{}", std::process::id()));
    let file = fs::create_dir_all(&dir).and_then(|_| File::create(dir.join("timeline.tsv")));
    let Ok(f) = file else {
        tracing::warn!("horizon capture directory unavailable: {:?}", dir);
        return;
    };
    let index=File::create(dir.join("frames.tsv")).and_then(|f|{
        let mut w=BufWriter::new(f);
        writeln!(w,"record_window\trecord_us\tlist\tcopy_id\trole\trr_dispatch_or_0\tphase\tresource\tformat\tsize\troi_y\tstem\tstatus")?;
        Ok(w)
    });
    let Ok(index) = index else {
        tracing::warn!("horizon capture index unavailable: {:?}", dir);
        return;
    };
    let offsets = log_positions();
    let clip = Arc::new(Clip {
        dir,
        start: Instant::now(),
        log: Mutex::new(BufWriter::with_capacity(1024 * 1024, f)),
        selected: Default::default(),
        binds: Default::default(),
        budget: Default::default(),
        probe_budget: Mutex::new([0; BUCKETS]),
        index: Mutex::new(index),
        saved: 0.into(),
        miss: 0.into(),
        events: 0.into(),
    });
    clip.note(format_args!(
        "start\tseq/us/record-window/event; ctrl+[; RR={:?} FG={:?} title-denoisers={:?}",
        std::env::var("LARP_RR").ok(),
        std::env::var("LARP_FG_BACKEND").ok(),
        std::env::var("LARP_TITLE_DENOISERS").ok()
    ));
    tracing::info!(target:"larp_gpu::host", folder=%clip.dir.display(),"horizon capture started");
    *slot = Some(clip.clone());
    LIVE.store(true, Release);
    if std::thread::Builder::new().name("horizon timer".into()).spawn(move||{
 std::thread::sleep(SPAN.saturating_sub(clip.start.elapsed()));let mut s=lock(&CLIP);LIVE.store(false,Release);s.take();drop(s);
 collect_logs(&clip,offsets);clip.note(format_args!("stop\treadbacks may still be landing"));tracing::info!(target:"larp_gpu::host",folder=%clip.dir.display(),"horizon capture stopped");
 }).is_err(){LIVE.store(false,Release);slot.take();}
}
fn chord_edge(prev: &AtomicBool, down: bool) -> bool {
    let was = prev.swap(down, AcqRel);
    down && !was
}

fn poll_capture_key() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_OEM_4};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    static WAS_DOWN: AtomicBool = AtomicBool::new(false);
    if !enabled() {
        return;
    }
    // Only consult the foreground owner while the chord is actually held.
    let down = unsafe {
        GetAsyncKeyState(i32::from(VK_OEM_4.0)) < 0 && GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0
    };
    if !chord_edge(&WAS_DOWN, down) {
        return;
    }
    let mut pid = 0;
    let ours = unsafe {
        let w = GetForegroundWindow();
        !w.is_invalid()
            && GetWindowThreadProcessId(w, Some(&mut pid)) != 0
            && pid == std::process::id()
    };
    if ours {
        tracing::info!(target:"larp_gpu::host","horizon hotkey observed at native present");
        arm();
    }
}

pub(crate) fn present(f: u64) {
    poll_capture_key();
    if let Some(c) = current() {
        c.note(format_args!(
            "native-present\tframe={f} host_submission_counter={}",
            crate::host::started()
        ));
    }
}
pub(crate) fn submit(l: &HostList, retained: Option<Arc<Clip>>) {
    if let Some(c) = retained.or_else(current) {
        c.note(format_args!(
            "submit-list\tlist={} host_submission_counter={}",
            l.id(),
            crate::host::started()
        ));
    }
}
pub(crate) fn bind(l: &HostList, p: &HostPipeline, targets: &[usize], compute: bool) {
    if let Some(c) = current() {
        let key = p.pso.as_raw() as usize;
        let tg = targets
            .iter()
            .fold(0u64, |acc, &v| acc.rotate_left(9) ^ v as u64);
        let signature = (key, tg, compute, phase());
        if lock(&c.binds).insert((frame(), l.id()), signature) == Some(signature) {
            return;
        }
        let host_targets = targets
            .iter()
            .map(|&t| {
                crate::resource::host_copy_made(t as This)
                    .map(|h| h.texture.as_raw() as usize)
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        c.note(format_args!(
            "bind\tlist={} phase={} compute={} stages={} title_targets={targets:x?} host_targets={host_targets:x?}",
            l.id(),
            phase(),
            compute,
            p.stages
                .iter()
                .map(|s| format!("{}:{}", s.shader.stage, s.shader.hash))
                .collect::<Vec<_>>()
                .join(",")
        ));
    }
}
pub(crate) fn stage(list: &HostList, tex: &ID3D12Resource, before: u32, layout: u32) {
    let Some(c) = current() else { return };
    let ds = unsafe { tex.GetDesc() };
    if !(160..=4096).contains(&ds.Width)
        || !(90..=2304).contains(&ds.Height)
        || ds.DepthOrArraySize != 1
        || ds.MipLevels != 1
        || ds.SampleDesc.Count != 1
        || !matches!(
            ds.Format.0,
            9 | 10 | 26 | 23 | 24 | 27 | 28 | 29 | 87 | 90 | 91
        )
    {
        return;
    }
    let p = phase_id(phase());
    let cap = match p {
        11 | 15 | 17 | 36 => 4,
        1 | 10 | 18 | 19 => 2,
        0 => 4,
        _ => return,
    };
    let res = tex.as_raw() as usize;
    {
        let mut sel = lock(&c.selected);
        let v = sel.entry((frame(), p)).or_default();
        if v.len() >= cap || v.contains(&res) {
            return;
        }
        v.push(res);
    }
    c.note(format_args!(
        "stage-transition\tlist={} phase={} resource={res:x} layout={before}->{layout}",
        list.id(),
        phase()
    ));
    c.plane(list, tex, [ds.Width as u32, ds.Height], layout, "stage", 0);
}

pub(crate) struct Image {
    pub(crate) clip: Arc<Clip>,
    buf: ID3D12Resource,
    pitch: usize,
    offset: usize,
    lease: Lease,
    meta: String,
    name: String,
    fmt: i32,
    bpp: usize,
    w: u32,
    h: u32,
    top: u32,
    bottom: u32,
    overview: bool,
}
struct Job {
    clip: Arc<Clip>,
    name: String,
    raw: Vec<u8>,
    ppm: Vec<u8>,
    _lease: Lease,
    meta: String,
}
fn writer(probe: bool) -> Option<&'static SyncSender<Job>> {
    static TX: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();
    static PROBE: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();
    (if probe { &PROBE } else { &TX })
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Job>(4096);
            std::thread::Builder::new()
                .name("horizon disk".into())
                .spawn(move || {
                    for j in rx {
                        let result = (|| -> io::Result<()> {
                            fs::write(j.clip.dir.join(format!("{}.raw", j.name)), j.raw)?;
                            if !j.ppm.is_empty() {
                                fs::write(j.clip.dir.join(format!("{}.ppm", j.name)), j.ppm)?;
                            }
                            Ok(())
                        })();
                        let status = match &result {
                            Ok(()) => "saved".to_string(),
                            Err(e) => format!("write failed {e}"),
                        };
                        let _ = writeln!(lock(&j.clip.index), "{}\t{status}", j.meta);
                        if let Err(e) = result {
                            j.clip.skip(&format!("write failed {e}"))
                        } else {
                            j.clip.saved.fetch_add(1, Relaxed);
                        }
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}
impl Image {
    fn failed(&self, why: &str) {
        let _ = writeln!(lock(&self.clip.index), "{}\t{why}", self.meta);
        self.clip.skip(&format!("{} {why}", self.name));
    }
    pub(crate) fn submitted(&self, list: u64, submission: u64) {
        self.clip.note(format_args!(
            "submit-copy\t{} list={list} host_submission_counter={submission}",
            self.name
        ));
    }
    pub(crate) fn landed(self) {
        let rows = if self.overview {
            self.h
        } else {
            self.bottom - self.top
        } as usize;
        let row = self.w as usize * self.bpp;
        let end = self.offset + (rows - 1) * self.pitch + row;
        if row > self.pitch || end as u64 > unsafe { self.buf.GetDesc() }.Width {
            self.failed("readback bounds");
            return;
        }
        let approx = (row * (self.bottom - self.top) as usize) as u64
            + if self.overview { 512 * 1024 } else { 0 };
        let paired = self.name.ends_with("-probe-pair");
        let pool = if paired { &probe::DISK } else { &DISK_BYTES };
        let Some(cpu_lease) = Lease::take(
            pool,
            approx,
            if paired {
                4 * 1024 * MIB
            } else {
                8 * 1024 * MIB
            },
        ) else {
            self.failed("disk RAM queue full");
            return;
        };
        let mut ptr = std::ptr::null_mut();
        let range = D3D12_RANGE {
            Begin: self.offset,
            End: end,
        };
        if unsafe { self.buf.Map(0, Some(&range), Some(&mut ptr)) }.is_err() || ptr.is_null() {
            self.failed("map failed");
            return;
        }
        let src = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), end) };
        let mut raw = Vec::with_capacity(row * (self.bottom - self.top) as usize);
        let y0 = if self.overview { self.top as usize } else { 0 };
        for y in y0..y0 + (self.bottom - self.top) as usize {
            let i = self.offset + y * self.pitch;
            raw.extend_from_slice(&src[i..i + row]);
        }
        let mut ppm = Vec::new();
        if self.overview {
            let step = self.w.div_ceil(240) as usize;
            let _ = write!(
                ppm,
                "P6\n{} {}\n255\n",
                (self.w as usize).div_ceil(step),
                rows.div_ceil(step)
            );
            for y in (0..rows).step_by(step) {
                for x in (0..self.w as usize).step_by(step) {
                    let i = self.offset + y * self.pitch + x * self.bpp;
                    ppm.extend(
                        snapshot::rgb(&src[i..i + self.bpp], self.fmt).map(snapshot::display),
                    );
                }
            }
        }
        unsafe { self.buf.Unmap(0, Some(&D3D12_RANGE::default())) };
        drop(self.buf);
        drop(self.lease);
        let c = self.clip.clone();
        let j = Job {
            clip: self.clip,
            name: self.name,
            raw,
            ppm,
            _lease: cpu_lease,
            meta: self.meta,
        };
        let dropped = match writer(paired) {
            Some(tx) => tx.try_send(j).err().map(|e| match e {
                mpsc::TrySendError::Full(j) | mpsc::TrySendError::Disconnected(j) => j,
            }),
            None => Some(j),
        };
        if let Some(j) = dropped {
            let _ = writeln!(lock(&c.index), "{}\tdisk backlog", j.meta);
            c.skip(&format!("{} disk backlog", j.name));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capture_chord_requires_release_to_rearm() {
        let latch = AtomicBool::new(false);
        assert_eq!(
            [false, true, true, false, true].map(|d| chord_edge(&latch, d)),
            [false, true, false, false, true]
        );
    }
    #[test]
    fn horizon_band_includes_reported_sunset() {
        let b = band(1920, 1088);
        assert!(b.top < 521 && b.bottom > 750);
        assert_eq!((b.left, b.right), (0, 1920));
    }
    #[test]
    fn budget_survives_two_seconds_of_overload() {
        let mut b = Budget::default();
        for t in (0..2000).step_by(50) {
            let at = Duration::from_millis(t);
            assert!(b.admit(at, true, 512 * MIB));
            assert!(!b.admit(at, true, 1));
            assert!(b.admit(at, false, 256 * MIB));
            assert!(!b.admit(at, false, 1));
        }
        assert!(!b.admit(SPAN, true, 1));
    }
    #[test]
    fn routes_pass_names() {
        assert_eq!(phase_id("phase 36: sky and environment prepass"), 36);
        assert_eq!(phase_id("outside"), 0);
    }
}
