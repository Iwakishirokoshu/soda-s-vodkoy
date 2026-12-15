//! Watches `OMSetRenderTargets` bindings to track the title's G-buffer pass at render
//! size (or any pass named by `LARP_RR_GBUFFER`), plus optional `LARP_RR_PROBE=<n>`
//! binding dump to inspect target formats on unknown scenes/builds.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use super::Map;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    resource: usize,
    view_format: u32,
    format: u32,
    width: u64,
    height: u32,
}

impl Slot {
    const EMPTY: Self = Self { resource: 0, view_format: 0, format: 0, width: 0, height: 0 };
}

pub(crate) const MAX_SLOTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bound {
    pub frame: u64,
    pub dispatch_epoch: u64,
    pub slots: [usize; MAX_SLOTS],
    pub slot_count: usize,
    pub size: [u32; 2],
}

impl Bound {
    pub(crate) fn slot(&self, index: usize) -> Option<usize> {
        (index < self.slot_count && index < MAX_SLOTS).then_some(self.slots[index])
    }
}

const MAX_CACHED_SIZES: usize = 8;

struct SizeCache {
    entries: [Option<Bound>; MAX_CACHED_SIZES],
}

impl Default for SizeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SizeCache {
    const fn new() -> Self {
        Self { entries: [None; MAX_CACHED_SIZES] }
    }

    fn record(&mut self, bound: Bound) {
        if let Some(existing) = self.entries.iter_mut().flatten().find(|e| e.size == bound.size) {
            *existing = bound;
            return;
        }
        if let Some(empty) = self.entries.iter_mut().find(|e| e.is_none()) {
            *empty = Some(bound);
            return;
        }
        if let Some((oldest, _)) = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|b| (i, (b.dispatch_epoch, b.frame))))
            .min_by_key(|&(_, key)| key)
        {
            self.entries[oldest] = Some(bound);
        }
    }

    fn latest_for_epoch(&self, render: [u32; 2], epoch: u64) -> Option<Bound> {
        self.entries
            .iter()
            .flatten()
            .copied()
            .find(|b| b.size == render && b.dispatch_epoch == epoch)
    }

    fn latest_for(&self, render: [u32; 2]) -> Option<Bound> {
        self.entries.iter().flatten().copied().find(|b| b.size == render)
    }

    fn latest(&self) -> Option<Bound> {
        self.entries
            .iter()
            .flatten()
            .copied()
            .max_by_key(|b| (b.dispatch_epoch, b.frame))
    }
}

static LATEST: Mutex<SizeCache> = Mutex::new(SizeCache::new());
static DISPATCH_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatch_epoch() -> u64 {
    DISPATCH_EPOCH.load(Relaxed)
}

pub(crate) fn advance_dispatch_epoch() -> u64 {
    DISPATCH_EPOCH.fetch_add(1, Relaxed).wrapping_add(1)
}

pub(crate) fn latest() -> Option<Bound> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).latest()
}

pub(crate) fn latest_for(render: [u32; 2]) -> Option<Bound> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).latest_for(render)
}

pub(crate) fn latest_for_epoch(render: [u32; 2], epoch: u64) -> Option<Bound> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).latest_for_epoch(render, epoch)
}

pub(crate) fn pass_key(formats: &[u32]) -> String {
    let formats: Vec<String> = formats.iter().map(|&f| if f == 0 { "_".to_owned() } else { f.to_string() }).collect();
    format!("pass:{}", formats.join("/"))
}

/// Only the layout is constant. Depth and RR availability can change
/// between bindings, including on replay of the same target handles.
fn tracking_map<'a>(
    count: usize,
    eligible: bool,
    configured: impl FnOnce() -> Option<Result<&'a Map, &'a str>>,
) -> Option<&'a Map> {
    if !eligible || count > MAX_SLOTS {
        return None;
    }
    configured()?.ok().filter(|map| map.pass.len() == count)
}

pub(crate) fn active(count: usize, has_depth: bool) -> bool {
    probe_frames().is_some() || tracking_map(count, has_depth && super::ready(), super::map).is_some()
}

fn probe_frames() -> Option<u64> {
    static FRAMES: OnceLock<Option<u64>> = OnceLock::new();
    let frames = (*FRAMES.get_or_init(|| {
        let val = std::env::var("LARP_RR_PROBE").or_else(|_| std::env::var("DARNER_RR_PROBE")).ok()?;
        match val.trim().parse::<u64>().ok()? {
            0 => None,
            1 => Some(120),
            n => Some(n.min(10_000)),
        }
    }))?;
    (!PROBE.finished.load(Relaxed) && crate::dlss::evaluated_count() > 0).then_some(frames)
}

fn probe_dir() -> PathBuf {
    std::env::var_os("LARP_RR_PROBE_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[derive(Default)]
struct Entry {
    count: u64,
    first_order: usize,
    last_frame: u64,
    depth_format: u32,
    depth_resource: usize,
    example: Vec<Slot>,
}

#[derive(Default)]
struct Probe {
    finished: AtomicBool,
    samples: Mutex<Option<Samples>>,
}

struct Samples {
    first_frame: u64,
    bindings: u64,
    entries: BTreeMap<String, Entry>,
}

static PROBE: Probe = Probe { finished: AtomicBool::new(false), samples: Mutex::new(None) };
const G_BUFFER_LIKE: (usize, u64, u32) = (3, 640, 360);

fn looks_like_gbuffer(slots: &[Slot]) -> bool {
    let mut live = slots.iter().filter(|s| s.resource != 0);
    live.clone().count() >= G_BUFFER_LIKE.0
        && live.all(|s| s.width >= G_BUFFER_LIKE.1 && s.height >= G_BUFFER_LIKE.2)
}

fn fits(slots: &[Slot], map: &Map) -> Option<[u32; 2]> {
    debug_assert_eq!(slots.len(), map.pass.len());
    if !slots.iter().zip(&map.pass).all(|(s, &f)| (s.resource == 0 && f == 0) || (s.resource != 0 && s.view_format == f)) {
        return None;
    }
    let mut size: Option<[u32; 2]> = None;
    for (_, slot) in map.slots() {
        let s = slots.get(slot)?;
        if s.resource == 0 {
            return None;
        }
        let target = [u32::try_from(s.width).ok()?, s.height];
        if *size.get_or_insert(target) != target {
            return None;
        }
    }
    size
}

impl Probe {
    /// The completing thread owns the report. Waiting producers recheck
    /// finished under the lock so they cannot recreate a completed capture.
    fn record(&self, frame: u64, slots: &[Slot], depth: usize, format: u32, key: String, frames: u64) -> Option<Samples> {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        if self.finished.load(Relaxed) || (guard.is_none() && !looks_like_gbuffer(slots)) {
            return None;
        }
        let samples = guard.get_or_insert_with(|| Samples {
            first_frame: frame,
            bindings: 0,
            entries: BTreeMap::new(),
        });
        if frame >= samples.first_frame + frames {
            self.finished.store(true, Relaxed);
            return guard.take();
        }
        samples.bindings += 1;
        let order = samples.entries.len() + 1;
        let entry = samples.entries.entry(key).or_insert_with(|| Entry {
            first_order: order,
            ..Default::default()
        });
        entry.count += 1;
        entry.last_frame = frame;
        entry.depth_format = format;
        entry.depth_resource = depth;
        entry.example.clear();
        entry.example.extend_from_slice(slots);
        None
    }
}

fn write_probe(probe: Samples, frames: u64) {
    let first = probe.first_frame;
    let mut rows: Vec<_> = probe.entries.iter().collect();
    rows.sort_by_key(|(_, e)| (std::cmp::Reverse(e.count), e.first_order));
    let mut out = String::new();
    let _ = writeln!(out, "# Ray Reconstruction G-buffer probe: {} bindings across frames {first}..{}", probe.bindings, first + frames);
    for (k, e) in rows {
        let _ = writeln!(out, "{}  (count={}, order={}, last_frame={}, depth={:#x} f{})", k, e.count, e.first_order, e.last_frame, e.depth_resource, e.depth_format);
        for (i, s) in e.example.iter().enumerate() {
            let _ = writeln!(out, "  slot {i}: res={:#x} view=f{} tex=f{} {}x{}", s.resource, s.view_format, s.format, s.width, s.height);
        }
    }
    let end = first + frames - 1;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let path = probe_dir().join(format!("rr-gbuffer-{secs}.txt"));
    match std::fs::write(&path, out) {
        Ok(()) => tracing::info!(path = %path.display(), frames = format_args!("{first}..={end}"), "LARP_RR_PROBE: wrote G-buffer bindings"),
        Err(e) => tracing::warn!(path = %path.display(), "LARP_RR_PROBE: write failed: {e}"),
    }
}

/// A zero view format on a live texture still needs the resource format.
/// Null slots must stay at the same indices as the configured pass.
fn possible_formats(slots: &[(usize, u32)], map: &Map) -> bool {
    slots.iter().zip(&map.pass).all(|(&(resource, format), &expected)| {
        if resource == 0 { expected == 0 } else { expected != 0 && (format == 0 || format == expected) }
    })
}

/// Inspects the original RTV slots, including typed nulls and probe holes.
pub(crate) fn bound(slots: &[(usize, u32)], depth_resource: usize, depth_format: u32, complete: bool) {
    let eligible = complete && depth_resource != 0 && super::ready();
    let rr_map = tracking_map(slots.len(), eligible, super::map).filter(|map| possible_formats(slots, map));
    let want_probe = probe_frames();
    if rr_map.is_none() && want_probe.is_none() {
        return;
    }
    let count = slots.len().min(MAX_SLOTS);
    let mut resolved = [Slot::EMPTY; MAX_SLOTS];
    for (dst, &(resource, view_format)) in resolved[..count].iter_mut().zip(&slots[..count]) {
        if resource == 0 {
            continue;
        }
        let Some(held) = crate::resource::held_texture(resource) else {
            continue;
        };
        let Some(host_tex) = crate::resource::host_copy_made(held.get()) else {
            continue;
        };
        // SAFETY: live host texture while `held` keeps the title resource referenced.
        let desc = unsafe { host_tex.texture.GetDesc() };
        *dst = Slot {
            resource,
            view_format: if view_format != 0 { view_format } else { desc.Format.0 as u32 },
            format: desc.Format.0 as u32,
            width: desc.Width,
            height: desc.Height,
        };
    }
    let frame = crate::queue::presented() + 1;
    let resolved_slice = &resolved[..count];
    if let Some(map) = rr_map && let Some(size) = fits(resolved_slice, map) {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.load(Relaxed) && !LOGGED.swap(true, Relaxed) {
            let mut formats = [0u32; MAX_SLOTS];
            for (i, s) in resolved_slice.iter().enumerate() {
                formats[i] = if s.resource == 0 { 0 } else { s.view_format };
            }
            let key = pass_key(&formats[..count]);
            let slot_desc: Vec<(usize, u32, u32)> = resolved_slice
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.view_format, s.format))
                .collect();
            tracing::info!(pass = %key, ?size, slots = ?slot_desc, "Ray Reconstruction: G-buffer pass matched");
        }
        let mut slot_addrs = [0usize; MAX_SLOTS];
        for (i, s) in resolved_slice.iter().enumerate() {
            slot_addrs[i] = s.resource;
        }
        LATEST.lock().unwrap_or_else(|e| e.into_inner()).record(Bound {
            frame,
            dispatch_epoch: dispatch_epoch(),
            slots: slot_addrs,
            slot_count: count,
            size,
        });
    }
    if let Some(frames) = want_probe {
        let mut formats = [0u32; MAX_SLOTS];
        for (i, s) in resolved_slice.iter().enumerate() {
            formats[i] = if s.resource == 0 { 0 } else { s.view_format };
        }
        let key = pass_key(&formats[..count]);
        if let Some(report) = PROBE.record(frame, resolved_slice, depth_resource, depth_format, key, frames) {
            write_probe(report, frames);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound_with(frame: u64, dispatch_epoch: u64, addrs: &[usize], size: [u32; 2]) -> Bound {
        let mut slots = [0usize; MAX_SLOTS];
        let slot_count = addrs.len().min(MAX_SLOTS);
        slots[..slot_count].copy_from_slice(&addrs[..slot_count]);
        Bound { frame, dispatch_epoch, slots, slot_count, size }
    }

    #[test]
    fn tracking_requires_complete_depth_and_exact_slot_count_on_each_bind() {
        let map = Map::parse(super::super::BUILT_IN).unwrap();
        let configured = || Some(Ok(&map));
        assert!(tracking_map(6, false, || panic!("ineligible binding")).is_none());
        for count in [0, 5, 7, MAX_SLOTS + 1] {
            assert!(tracking_map(count, true, configured).is_none());
        }
        assert!(tracking_map(6, true, || None).is_none());
        assert!(tracking_map(6, true, || Some(Err("invalid"))).is_none());
        assert_eq!(tracking_map(6, true, configured), Some(&map));
        assert!(tracking_map(6, false, configured).is_none());
        assert_eq!(tracking_map(6, true, configured), Some(&map));
        assert_eq!(map.slots().map(|(_, i)| i).collect::<Vec<_>>(), [0, 2, 1, 1]);
    }

    #[test]
    fn null_rtv_keeps_its_position_and_unknown_view_formats_need_resolution() {
        let mut map = Map::parse(super::super::BUILT_IN).unwrap();
        map.pass.insert(1, 0);
        map.normals += 1;
        map.specular += 1;
        map.roughness = super::super::Roughness::Gloss(map.normals);
        let mut slots = [(1, 29), (0, 0), (3, 0), (4, 28), (5, 28), (6, 34), (7, 28)];
        assert!(possible_formats(&slots, &map));
        slots.swap(1, 2);
        assert!(!possible_formats(&slots, &map));
        slots.swap(1, 2);
        slots[2].1 = 34;
        assert!(!possible_formats(&slots, &map));
        slots[2] = (0, 0);
        assert!(!possible_formats(&slots, &map));
        let mut resolved = slots.map(|(resource, view_format)| Slot {
            resource, view_format, width: 1920, height: 1088, ..Slot::EMPTY
        });
        assert!(fits(&resolved, &map).is_none());
        resolved[2].resource = 3;
        resolved[2].view_format = 34;
        assert!(fits(&resolved, &map).is_none());
        resolved[2].view_format = 28;
        resolved[2].height = 544;
        assert!(fits(&resolved, &map).is_none());
        resolved[2].height = 1088;
        assert_eq!(fits(&resolved, &map), Some([1920, 1088]));
    }

    #[test]
    fn probe_observes_other_passes_then_releases_samples_and_stays_finished() {
        let probe = Probe::default();
        let live = Slot { resource: 9, width: 1920, height: 1088, ..Slot::EMPTY };
        let start = [live, Slot::EMPTY, live, live];
        assert!(probe.record(1, &[], 0, 0, "empty".into(), 2).is_none());
        assert!(probe.record(5, &start, 0, 0, "start".into(), 2).is_none());
        for frame in [5, 6] {
            assert!(probe.record(frame, &[], 0, 0, "empty".into(), 2).is_none());
        }
        let report = probe.record(7, &[], 0, 0, "empty".into(), 2).unwrap();
        assert_eq!((report.first_frame, report.bindings), (5, 3));
        assert_eq!(report.entries["empty"].count, 2);
        assert_eq!(report.entries["empty"].last_frame, 6);
        assert_eq!(report.entries["start"].example, start);
        assert!(probe.finished.load(Relaxed));
        assert!(probe.record(8, &start, 0, 0, "start".into(), 2).is_none());
        assert!(probe.samples.lock().unwrap().is_none());
    }

    #[test]
    fn auxiliary_pass_does_not_overwrite_main_render_size() {
        let mut cache = SizeCache::new();
        cache.record(bound_with(100, 1, &[1, 2, 3], [2560, 1440]));
        cache.record(bound_with(100, 1, &[9, 8, 7], [1024, 1024]));
        let main = cache.latest_for([2560, 1440]).expect("main render size must stay cached");
        assert_eq!(&main.slots[..main.slot_count], &[1, 2, 3]);
        assert_eq!(main.frame, 100);
    }

    #[test]
    fn latest_for_returns_none_when_only_other_size_exists() {
        let mut cache = SizeCache::new();
        cache.record(bound_with(100, 1, &[9, 8, 7], [1024, 1024]));
        assert!(cache.latest_for([2560, 1440]).is_none());
        assert_eq!(cache.latest().map(|b| b.size), Some([1024, 1024]));
    }

    #[test]
    fn same_size_new_frame_overwrites_old_frame_and_evicts_oldest_over_cap() {
        let mut cache = SizeCache::new();
        cache.record(bound_with(10, 1, &[1], [2560, 1440]));
        cache.record(bound_with(11, 2, &[2], [2560, 1440]));
        let updated = cache.latest_for([2560, 1440]).unwrap();
        assert_eq!(updated.frame, 11);
        assert_eq!(updated.dispatch_epoch, 2);
        assert_eq!(&updated.slots[..updated.slot_count], &[2]);

        for i in 1..=MAX_CACHED_SIZES {
            cache.record(bound_with(20 + i as u64, 10 + i as u64, &[i], [640 + i as u32, 480]));
        }
        assert!(cache.latest_for([2560, 1440]).is_none(), "oldest size must be evicted when cap is exceeded");
    }

    #[test]
    fn latest_for_epoch_matches_current_dispatch_epoch_strictly() {
        let mut cache = SizeCache::new();
        cache.record(bound_with(100, 5, &[1, 2], [1920, 1088]));
        assert!(cache.latest_for_epoch([1920, 1088], 6).is_none());
        assert!(cache.latest_for_epoch([1920, 1088], 5).is_some());
        cache.record(bound_with(100, 6, &[3, 4], [1920, 1088]));
        let matched = cache.latest_for_epoch([1920, 1088], 6).unwrap();
        assert_eq!(&matched.slots[..matched.slot_count], &[3, 4]);
    }
}
