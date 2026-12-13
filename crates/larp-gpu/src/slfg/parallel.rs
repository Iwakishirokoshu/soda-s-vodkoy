//! Optional parallel presentation and input ownership for the existing
//! Streamline SDK integration. Serial Streamline retains its original path.

use super::*;
use std::sync::Arc;
use windows::Win32::Graphics::Dxgi::Common::*;
use crate::host::{Host, HostList};

mod composition;
use composition::{Composer, FrameGenerationTargets, Plane};

const BUFFER_UI_ALPHA: u32 = 69;
const CACHE_IDLE_MS: u64 = 30_000;
const TARGET_LIMIT: usize = 4;

pub(crate) fn selected() -> bool {
    static SELECTED: OnceLock<bool> = OnceLock::new();
    *SELECTED.get_or_init(|| std::env::var("LARP_FG_BACKEND").is_ok_and(|v|
        v.trim().eq_ignore_ascii_case("streamline-parallel")))
}

pub(crate) fn wanted() -> bool {
    live() && crate::dlssfg::asked_count() != 0
}

/// The periodic report's INFO filter also controls its data collection.
/// All report messages use this module's target, including when the user
/// enables it independently of the global log level.
pub(crate) fn diagnostics_enabled() -> bool {
    tracing::enabled!(tracing::Level::INFO)
}

static PRESENT_US: AtomicU64 = AtomicU64::new(0);
static PRESENT_MAX_US: AtomicU64 = AtomicU64::new(0);
static SDK_INPUT_FENCES: AtomicU64 = AtomicU64::new(0);
static FALLBACK_INPUT_FENCES: AtomicU64 = AtomicU64::new(0);
static LAST_REFLEX_REPORT: AtomicU64 = AtomicU64::new(0);

struct RetainedInputs {
    fence: ID3D12Fence,
    value: u64,
    _resources: Box<dyn std::any::Any + Send>,
}

fn fence_reached(completed: u64, value: u64) -> bool {
    completed != u64::MAX && completed >= value
}

#[derive(Default)]
struct InputLifetime {
    pending: Option<Box<dyn std::any::Any + Send>>,
    retained: Vec<RetainedInputs>,
}

impl InputLifetime {
    fn reap(&mut self) {
        self.retained.retain(|input|
            !fence_reached(unsafe { input.fence.GetCompletedValue() }, input.value));
    }

    fn drain(&mut self) {
        for input in &self.retained {
            crate::host::parallel_streamline::wait_cpu(&input.fence, input.value);
        }
        self.retained.clear();
    }
}

static INPUT_LIFETIME: Mutex<InputLifetime> = Mutex::new(InputLifetime {
    pending: None, retained: Vec::new(),
});

pub(crate) fn reap_inputs() {
    INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner()).reap();
}

pub(crate) fn drain_inputs() {
    INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner()).drain();
}

/// Invoked by the native D3D12 debug-layer test with its actual device.
/// The leases must survive until their own fence completes, including
/// when a different (present-queue fallback) fence completes first.
#[cfg(test)]
pub(crate) fn test_input_lifetime(device: &ID3D12Device) {
    let fence = || unsafe {
        device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
    }.expect("input lifetime fence");
    let sdk = fence();
    let present = fence();
    let sdk_lease = Arc::new(());
    let present_lease = Arc::new(());
    let mut lifetime = InputLifetime::default();
    lifetime.retained.push(RetainedInputs {
        fence: sdk.clone(), value: 2, _resources: Box::new(sdk_lease.clone()),
    });
    lifetime.retained.push(RetainedInputs {
        fence: present.clone(), value: 1, _resources: Box::new(present_lease.clone()),
    });
    lifetime.reap();
    assert_eq!(lifetime.retained.len(), 2);
    unsafe {
        present.Signal(1).expect("present fence complete");
        sdk.Signal(1).expect("earlier SDK fence value");
    }
    lifetime.reap();
    assert_eq!(lifetime.retained.len(), 1);
    assert_eq!(Arc::strong_count(&present_lease), 1);
    assert_eq!(Arc::strong_count(&sdk_lease), 2);

    // The resize drain must wait for the SDK's own point before dropping
    // the last retained input set, even after presentation has completed.
    let signal = sdk.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        unsafe { signal.Signal(2) }.expect("SDK fence complete");
    });
    lifetime.drain();
    let completed = unsafe { sdk.GetCompletedValue() };
    worker.join().expect("SDK completion thread");
    assert_eq!(completed, 2);
    assert!(lifetime.retained.is_empty());
    assert_eq!(Arc::strong_count(&sdk_lease), 1);
}

pub(crate) fn reset_history() {
    crate::dlssfg::parallel::clear_streamline_inputs();
    crate::hudless::parallel::clear();
    if let Some(state) = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        state.previous_sizes = None;
    }
}

#[cfg(test)]
#[test]
fn input_fence_rejects_device_removed_and_incomplete_values() {
    assert!(!fence_reached(6, 7));
    assert!(fence_reached(7, 7));
    assert!(fence_reached(8, 7));
    assert!(!fence_reached(u64::MAX, 7));
}

pub(crate) struct TaggedTexture {
    pub(crate) texture: ID3D12Resource,
    state: u32,
    _lease: Box<dyn std::any::Any + Send>,
}

impl TaggedTexture {
    fn leased(texture: ID3D12Resource, lease: impl std::any::Any + Send) -> Self {
        Self { texture, state: INPUT_STATE, _lease: Box::new(lease) }
    }

    pub(crate) fn capture(capture: Arc<crate::hudless::parallel::Capture>) -> Option<Self> {
        let texture = capture.texture.as_deref()?.clone();
        Some(Self::leased(texture, capture))
    }
}

// A target and its descriptor heap cannot be reused until both the GPU
// command list and the SDK's input-completion fence release the lease.
struct Targets {
    hudless: ID3D12Resource,
    alpha: Option<ID3D12Resource>,
    size: [u32; 2],
    format: DXGI_FORMAT,
    composer: Mutex<Composer>,
    last_used: AtomicU64,
}

static TARGETS: Mutex<Vec<Arc<Targets>>> = Mutex::new(Vec::new());
static SNAPSHOTS: Mutex<Vec<(Arc<ID3D12Resource>, u64)>> = Mutex::new(Vec::new());

/// A failed proxy cannot consume these caches again. Any GPU recordings
/// still in flight keep their own leases.
pub(crate) fn release_caches() {
    crate::dlssfg::parallel::release_cache();
    crate::hudless::parallel::release_cache();
    TARGETS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub(crate) fn sweep_idle(now: u64) {
    if let Ok(mut pool) = TARGETS.try_lock() {
        pool.retain(|t| Arc::strong_count(t) > 1
            || now.saturating_sub(t.last_used.load(Relaxed)) < CACHE_IDLE_MS);
    }
    if let Ok(mut pool) = SNAPSHOTS.try_lock() {
        pool.retain(|(t, used)| Arc::strong_count(t) > 1 || now.saturating_sub(*used) < CACHE_IDLE_MS);
    }
}

fn reserve(host: &Host, size: [u32; 2], format: DXGI_FORMAT, alpha: bool) -> Option<Arc<Targets>> {
    let now = crate::host::now_ms();
    let matches = |t: &Targets| t.size == size && t.format == format;
    let mut pool = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    pool.retain(|t| Arc::strong_count(t) > 1 || matches(t));
    if let Some(t) = pool.iter().find(|t| matches(t) && Arc::strong_count(t) == 1
        && (!alpha || t.alpha.is_some())) {
        t.last_used.store(now, Relaxed);
        return Some(t.clone());
    }
    // A free scene-only target may be replaced by an MRT pair.
    if alpha && let Some(at) = pool.iter().position(|t| Arc::strong_count(t) == 1 && t.alpha.is_none()) {
        pool.swap_remove(at);
    }
    if pool.len() >= TARGET_LIMIT { return None; }
    let make = |format| crate::dlssfg::texture(&D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]), Height: size[1], DepthOrArraySize: 1, MipLevels: 1,
        Format: format, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..Default::default()
    }, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    let targets = Arc::new(Targets {
        hudless: make(format)?,
        alpha: if alpha { Some(make(DXGI_FORMAT_R8_UNORM)?) } else { None },
        size, format, composer: Mutex::new(Composer::new(&host.device).ok()?),
        last_used: AtomicU64::new(now),
    });
    pool.push(targets.clone());
    Some(targets)
}

fn output_space() -> DXGI_COLOR_SPACE_TYPE {
    if crate::hdr::hdr_active() { DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 }
    else { DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_mrt(
    host: &Host, copy: &HostList, back: &ID3D12Resource, size: [u32; 2], format: DXGI_FORMAT,
    scene: &ID3D12Resource, overlay: &ID3D12Resource, overlay_format: DXGI_FORMAT,
) -> Option<(TaggedTexture, TaggedTexture)> {
    let targets = reserve(host, size, format, true)?;
    let alpha = targets.alpha.as_ref()?;
    let ok = targets.composer.lock().unwrap_or_else(|e| e.into_inner()).record(
        host, &copy.list, back, size, format, output_space(),
        Plane { texture: scene, format, color_space: None },
        &[Plane { texture: overlay, format: overlay_format, color_space: None }],
        Some(FrameGenerationTargets { hudless: &targets.hudless, ui_alpha: alpha }),
    );
    if !ok { return None; }
    copy.hold(Box::new(targets.clone()));
    Some((TaggedTexture::leased(targets.hudless.clone(), targets.clone()),
        TaggedTexture::leased(alpha.clone(), targets.clone())))
}

/// Record a scene-only draw when MRT is unavailable or several UI planes
/// are present. Its output uses the same display coordinates as the frame.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_scene(
    host: &Host, copy: &HostList, size: [u32; 2], format: DXGI_FORMAT,
    scene: &ID3D12Resource, viewed: DXGI_FORMAT,
) -> Option<TaggedTexture> {
    let targets = reserve(host, size, format, false)?;
    let list = &copy.list;
    unsafe {
        list.ResourceBarrier(&[crate::host::transition(&targets.hudless,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
    }
    let ok = targets.composer.lock().unwrap_or_else(|e| e.into_inner()).record(
        host, list, &targets.hudless, size, format, output_space(),
        Plane { texture: scene, format: viewed, color_space: None }, &[], None,
    );
    unsafe {
        list.ResourceBarrier(&[crate::host::transition(&targets.hudless,
            D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
    }
    copy.hold(Box::new(targets.clone()));
    ok.then(|| TaggedTexture::leased(targets.hudless.clone(), targets.clone()))
}

/// Snapshot a title-owned texture before the graphics queue is allowed to
/// overwrite it. The pool owns a reference and each flight keeps a lease.
pub(crate) fn snapshot(copy: &HostList, source: &crate::resource::HostTexture) -> Option<TaggedTexture> {
    let mut desc = unsafe { source.texture.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.DepthOrArraySize != 1
        || desc.MipLevels != 1 || desc.SampleDesc.Count != 1 { return None; }
    desc.Alignment = 0;
    desc.Flags = D3D12_RESOURCE_FLAG_NONE;
    let matches = |t: &ID3D12Resource| {
        let old = unsafe { t.GetDesc() };
        old.Width == desc.Width && old.Height == desc.Height && old.Format == desc.Format
    };
    let now = crate::host::now_ms();
    let texture = {
        let mut pool = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((t, used)) = pool.iter_mut().find(|(t, _)| Arc::strong_count(t) == 1 && matches(t)) {
            *used = now;
            t.clone()
        } else {
            if pool.len() >= TARGET_LIMIT {
                let at = pool.iter().position(|(t, _)| Arc::strong_count(t) == 1)?;
                pool.swap_remove(at);
            }
            let t = Arc::new(crate::dlssfg::texture(&desc, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)?);
            pool.push((t.clone(), now));
            t
        }
    };
    let (read, unread) = crate::barriers::bracket(source, crate::barriers::ACCESS_COPY_SOURCE);
    let list = &copy.list;
    crate::barriers::record_textures(list, &read);
    unsafe {
        list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
        list.CopyResource(texture.as_ref(), &source.texture);
        list.ResourceBarrier(&[crate::host::transition(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
    }
    crate::barriers::record_textures(list, &unread);
    copy.hold(Box::new(texture.clone()));
    Some(TaggedTexture::leased(texture.as_ref().clone(), texture))
}

fn apply_after_present_state(fg_per: &AtomicU32, presented: Option<u32>) {
    fg_per.store(presented.map_or(1, |n| n.max(1)), Relaxed);
}

fn reflex_get_state() -> Option<abi::SlReflexGetState> {
    static GET: OnceLock<Option<abi::SlReflexGetState>> = OnceLock::new();
    *GET.get_or_init(|| {
        let sl = SL.get()?;
        let mut raw = std::ptr::null_mut();
        let result = unsafe { (sl.get_feature_function)(abi::FEATURE_REFLEX, c"slReflexGetState".as_ptr(), &mut raw) };
        (result == 0 && !raw.is_null()).then(|| unsafe {
            std::mem::transmute::<*mut c_void, abi::SlReflexGetState>(raw)
        })
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn before_present(
    frame: u64,
    size: [u32; 2],
    format: DXGI_FORMAT,
    inputs: Option<crate::dlssfg::parallel::ForStreamline>,
    hudless: Option<TaggedTexture>,
    ui_color: Option<TaggedTexture>,
    ui_alpha: Option<TaggedTexture>,
    overlay_shown: bool,
) {
    if !live() {
        return;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    let report = diagnostics_enabled();
    if report {
        PRESENTS.fetch_add(1, Relaxed);
    }
    let wanted = crate::dlssfg::asked_count();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = state.get_or_insert_with(State::default);
    let previous_sizes = state.previous_sizes.take();
    if frame == 0 {
        // Reflex is not active: no frame number, no markers, no generation.
        if wanted != 0 {
            once!(warn, "Streamline: a present without a Reflex frame number (Reflex refused?): frame generation needs Reflex");
        }
        crate::dlssfg::parallel::clear_streamline_history();
        switch(functions, state, false, wanted, size, PresentTags::default());
        return;
    }
    let Some(token) = frame_token(sl, index(frame)) else {
        once!(warn, frame, "Streamline: no frame token");
        crate::dlssfg::parallel::clear_streamline_history();
        switch(functions, state, false, wanted, size, PresentTags::default());
        return;
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let sizes = inputs.as_ref().map(|f| [f.render, f.vectors_size, size]);
    let has_hudless = hudless.is_some();
    let has_ui = ui_color.is_some();
    let has_ui_alpha = ui_alpha.is_some();
    let tagged = inputs.as_ref().is_some_and(|f| {
        let constants = f.constants(frame, previous_sizes != sizes);
        // SAFETY: constants for this frame and viewport.
        let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
        if code != 0 {
            once!(warn, "Streamline: slSetConstants: {} ({code})", abi::result_name(code));
            return false;
        }
        let mut depth = abi::Resource::texture(f.depth.as_raw(), INPUT_STATE);
        let mut vectors = abi::Resource::texture(f.vectors.as_raw(), INPUT_STATE);
        let resource = |t: &TaggedTexture| abi::Resource::texture(t.texture.as_raw(), t.state);
        let mut bare = hudless.as_ref().map(resource);
        let mut color = ui_color.as_ref().map(resource);
        let mut alpha = ui_alpha.as_ref().map(resource);
        // A null tag releases an optional input that this frame does not have.
        let optional_tag = |resource: Option<&mut abi::Resource>, kind| {
            let resource = resource.map_or(std::ptr::null_mut(), std::ptr::from_mut);
            abi::ResourceTag::new(resource, kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(size))
        };
        let tags = [
            abi::ResourceTag::new(&mut depth, abi::BUFFER_DEPTH, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.render)),
            abi::ResourceTag::new(&mut vectors, abi::BUFFER_MOTION_VECTORS, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.vectors_size)),
            optional_tag(bare.as_mut(), abi::BUFFER_HUDLESS_COLOR),
            optional_tag(color.as_mut(), abi::BUFFER_UI_COLOR_AND_ALPHA),
            optional_tag(alpha.as_mut(), BUFFER_UI_ALPHA),
        ];
        // SAFETY: tags of live textures of ours in their state of rest;
        // the lists that wrote them were submitted before this present.
        let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        if code != 0 {
            once!(warn, "Streamline: slSetTagForFrame: {} ({code})", abi::result_name(code));
            return false;
        }
        once!(
            info,
            render = ?f.render,
            motion_vectors = ?f.vectors_size,
            back_buffer = ?size,
            hudless = has_hudless,
            ui_color = has_ui,
            ui_alpha = has_ui_alpha,
            near = constants.camera_near,
            far = constants.camera_far,
            fov = constants.camera_fov,
            depth_inverted = constants.depth_inverted,
            jitter = ?constants.jitter_offset,
            mvec_scale = ?constants.mvec_scale,
            "Streamline: the first frame with depth, motion vectors, and UI exclusion tagged"
        );
        true
    });
    if !tagged && state.on {
        // A menu, load or rejected input invalidates the previous tags.
        let tags = [
            abi::BUFFER_DEPTH,
            abi::BUFFER_MOTION_VECTORS,
            abi::BUFFER_HUDLESS_COLOR,
            abi::BUFFER_UI_COLOR_AND_ALPHA,
            BUFFER_UI_ALPHA,
        ]
        .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(size)));
        // SAFETY: null tags.
        unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
    }
    if report {
        if tagged { &TAGGED } else { &UNTAGGED }.fetch_add(1, Relaxed);
    }
    let tags = PresentTags {
        // Keep the last format when only the optional HUD-less tag is absent.
        // A resize clears it, so a temporary gap needs no SDK reconfiguration.
        hudless_format: if tagged && has_hudless { format.0 as u32 } else { state.hudless_format },
        ui_format: 0,
        // Streamline accepts the alpha-only UI tag for recomposition. The
        // separately drawn debug overlay is absent from both tagged inputs.
        recompose_ui: has_hudless && has_ui_alpha && !overlay_shown && ui_wanted(),
    };
    switch(functions, state, tagged, wanted, size, tags);
    if tagged && state.on {
        state.previous_sizes = sizes;
        if let Some(f) = inputs.as_ref() {
            f.accept(frame);
        }
    } else {
        crate::dlssfg::parallel::clear_streamline_history();
    }
    if let Some(f) = inputs {
        // A failed tag can have been partially consumed. Keep its resources
        // until after Present even when DLSS-G was switched off.
        let mut lifetime = INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(lifetime.pending.is_none());
        lifetime.pending = Some(Box::new((f.keep, hudless, ui_color, ui_alpha)));
    }
}


pub(crate) fn after_present(
    present_ok: bool,
    completion: (ID3D12Fence, u64),
    call: std::time::Duration,
    frame: u64,
    reflex_frame: u64,
) {
    let report = diagnostics_enabled();
    if report {
        let us = call.as_micros() as u64;
        PRESENT_US.fetch_add(us, Relaxed);
        PRESENT_MAX_US.fetch_max(us, Relaxed);
    }
    let pending = INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner()).pending.take();
    let on = live() && STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.on);
    let mut state = abi::DlssgState::default();
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let code = if on {
        FUNCTIONS.get().and_then(|f| f.dlssg_get_state).map_or(-1, |get| {
            // SAFETY: a structure to fill, no options, on the present thread.
            unsafe { get(&viewport, &mut state, std::ptr::null()) }
        })
    } else {
        -1
    };
    if crate::host::queue_probe::enabled() {
        crate::host::queue_probe::fg(reflex_frame, code as i64, u64::from(state.status),
            u64::from(state.num_frames_actually_presented), state.last_present_inputs_processing_completion_fence_value);
    }
    if let Some(resources) = pending {
        let value = state.last_present_inputs_processing_completion_fence_value;
        let sdk = if present_ok && code == 0 && state.status == 0 && value != 0
        {
            // SAFETY: the SDK returns a borrowed ID3D12Fence pointer on
            // D3D12. Take our own COM reference before leaving this call.
            unsafe { ID3D12Fence::from_raw_borrowed(&state.inputs_processing_completion_fence) }
                .cloned()
                .map(|fence| (fence, value))
        } else {
            None
        };
        if let Some((fence, value)) = sdk.as_ref() {
            use crate::host::queue_probe;
            queue_probe::watch(frame, reflex_frame, queue_probe::SDK, fence, *value);
        }
        let (fence, value) = sdk.map_or_else(|| {
            if report {
                FALLBACK_INPUT_FENCES.fetch_add(1, Relaxed);
            }
            once!(info, "Streamline: using presenting-queue fence when the SDK input fence is unavailable");
            completion
        }, |point| {
            if report {
                SDK_INPUT_FENCES.fetch_add(1, Relaxed);
            }
            once!(info, "Streamline: using DLSS-G input-processing completion fence");
            point
        });
        INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner()).retained.push(RetainedInputs {
            fence, value, _resources: resources,
        });
    }
    reap_inputs();
    if !present_ok || code != 0 || state.status != 0 {
        crate::dlssfg::parallel::clear_streamline_history();
    }
    if code != 0 {
        apply_after_present_state(&FG_PER, None);
        return;
    }
    apply_after_present_state(&FG_PER, Some(state.num_frames_actually_presented));
    if report {
        SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
    }
    let before = FG_STATUS.swap(state.status, Relaxed);
    if state.status != before {
        tracing::warn!(
            status = format_args!("{:#x}", state.status),
            "Streamline: DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
        );
    }
}


fn reflex_gpu_times(reports: &[abi::ReflexReport], after: u64) -> Option<(u64, usize, f64, f64)> {
    let mut completed: Vec<_> = reports.iter().filter(|report| {
        report.frame_id > after
            && report.gpu_render_start_time != 0
            && report.gpu_render_end_time > report.gpu_render_start_time
            && report.gpu_active_render_time_us != 0
            && report.gpu_frame_time_us != 0
    }).collect();
    completed.sort_unstable_by_key(|report| report.frame_id);
    completed.dedup_by_key(|report| report.frame_id);
    let latest = completed.last()?.frame_id;
    let samples = completed.len();
    let active_us: u64 = completed.iter().map(|report| u64::from(report.gpu_active_render_time_us)).sum();
    let frame_us: u64 = completed.iter().map(|report| u64::from(report.gpu_frame_time_us)).sum();
    Some((latest, samples, active_us as f64 / samples as f64 / 1e3, frame_us as f64 / samples as f64 / 1e3))
}

/// Called once by the ordinary five-second frame-rate report, including
/// release builds. Reflex's latest completed samples have their own count;
/// they need not cover every frame since the previous report.
pub(crate) fn line(frames: f64) {
    if !diagnostics_enabled() {
        return;
    }
    let presents = PRESENTS.swap(0, Relaxed);
    if presents == 0 {
        return;
    }
    let tagged = TAGGED.swap(0, Relaxed);
    let untagged = UNTAGGED.swap(0, Relaxed);
    let shown = SHOWN.swap(0, Relaxed);
    let present_us = PRESENT_US.swap(0, Relaxed);
    let present_max_us = PRESENT_MAX_US.swap(0, Relaxed);
    let sdk_fences = SDK_INPUT_FENCES.swap(0, Relaxed);
    let fallback_fences = FALLBACK_INPUT_FENCES.swap(0, Relaxed);
    let retained = INPUT_LIFETIME.lock().unwrap_or_else(|e| e.into_inner()).retained.len();
    tracing::info!(
        "  Parallel Streamline frame generation: {presents} presents ({:.2} per title frame), {tagged} tagged, {untagged} without inputs, {shown} frames shown by DLSS-G, status {:#x}; \
         Present CPU {:.2} ms on average, {:.2} ms the longest; input fences {sdk_fences} SDK, {fallback_fences} presenting-queue fallback, {retained} retained input sets",
        presents as f64 / frames.max(1.0),
        FG_STATUS.load(Relaxed),
        present_us as f64 / presents as f64 / 1e3,
        present_max_us as f64 / 1e3,
    );
    let [back, capture, graphics, compute] = crate::host::parallel_streamline::take_wait_counts();
    tracing::info!(
        "  Parallel Streamline queued GPU waits: graphics<-present {back} (back-buffer reuse), graphics<-compute {capture} (capture), present<-graphics {graphics}, present<-compute {compute}"
    );
    let (sets, peak_sets, bytes, peak_bytes, exhausted) = crate::dlssfg::parallel::pool_stats();
    let bytes_text = |value: Option<u64>| value.map_or_else(|| "unknown".to_owned(), |n| format!("{n} bytes"));
    tracing::info!(
        "  Parallel Streamline depth/vector copy pool: {sets}/6 sets, {} allocated, run peak {peak_sets}/6 sets and {}, {exhausted} pool-full misses",
        bytes_text(bytes), bytes_text(peak_bytes),
    );
    let Some(get) = reflex_get_state() else {
        tracing::info!("  Parallel Streamline Reflex GPU timings unavailable: slReflexGetState is unavailable");
        return;
    };
    let mut state = abi::ReflexState::default();
    // SAFETY: the SDK fills the initialized state and its report arrays.
    let code = unsafe { get(&mut state) };
    if code != 0 || !state.latency_report_available {
        tracing::info!("  Parallel Streamline Reflex GPU timings unavailable: result {code}, latency reports available {}", state.latency_report_available);
        return;
    }
    let Some((latest, samples, active_ms, frame_ms)) = reflex_gpu_times(&state.frame_report, LAST_REFLEX_REPORT.load(Relaxed)) else {
        tracing::info!("  Parallel Streamline Reflex GPU timings unavailable: no new completed reports with GPU timing data");
        return;
    };
    LAST_REFLEX_REPORT.store(latest, Relaxed);
    tracing::info!(
        "  Parallel Streamline Reflex GPU timings over {samples} new completed frame reports: GPU active render {active_ms:.2} ms/frame, GPU frame {frame_ms:.2} ms/frame (averages)"
    );
}
