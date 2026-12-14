//! Input capture and camera history for the opt-in Parallel Streamline backend.
//! The ordinary NGX and Streamline input caches are not used here.

use super::*;
use std::sync::Weak;

const COPY_SETS: usize = 6;
const CACHE_IDLE_MS: u64 = 30_000;

type CopyKey = [(u64, u32, i32); 2];

struct CopyEntry<T> {
    copies: Arc<T>,
    key: CopyKey,
    last_used: u64,
    bytes: Option<u64>,
}

/// A bounded pool of immutable input leases. Diagnostics reuse the
/// allocation sizes already obtained by the host memory account.
struct CopyPool<T> {
    entries: Vec<CopyEntry<T>>,
    peak_sets: usize,
    peak_bytes: Option<u64>,
    exhausted: u64,
}

impl<T> CopyPool<T> {
    const fn new() -> Self {
        Self { entries: Vec::new(), peak_sets: 0, peak_bytes: Some(0), exhausted: 0 }
    }

    fn bytes(&self) -> Option<u64> {
        self.entries.iter().try_fold(0u64, |sum, entry| sum.checked_add(entry.bytes?))
    }

    fn reserve(
        &mut self,
        key: CopyKey,
        now: u64,
        report: bool,
        make: impl FnOnce() -> Option<(T, Option<u64>)>,
    ) -> Option<Arc<T>> {
        self.entries.retain(|entry| Arc::strong_count(&entry.copies) > 1 || entry.key == key);
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.key == key && Arc::strong_count(&entry.copies) == 1
        }) {
            entry.last_used = now;
            return Some(entry.copies.clone());
        }
        if self.entries.len() >= COPY_SETS {
            if report {
                self.exhausted += 1;
            }
            return None;
        }
        let (copies, bytes) = make()?;
        let copies = Arc::new(copies);
        self.entries.push(CopyEntry { copies: copies.clone(), key, last_used: now, bytes });
        if report {
            self.peak_sets = self.peak_sets.max(self.entries.len());
            self.peak_bytes = self.peak_bytes.zip(self.bytes()).map(|(peak, current)| peak.max(current));
        }
        Some(copies)
    }

    fn sweep_idle(&mut self, now: u64) {
        self.entries.retain(|entry| Arc::strong_count(&entry.copies) > 1
            || now.saturating_sub(entry.last_used) < CACHE_IDLE_MS);
    }
}

static COPIES: Mutex<CopyPool<InputCopies>> = Mutex::new(CopyPool::new());

struct Recording(Mutex<Option<Inputs>>);

/// Weak entries are owned by the actual HostList recording, not its title
/// handle. Resetting or discarding a recording drops its lease automatically.
/// The HUDless capture uses the same one-shot publication rules.
pub(crate) struct PendingRecordings<T> {
    entries: Mutex<Vec<(u64, Weak<T>)>>,
    mask: AtomicU64,
}

impl<T> PendingRecordings<T> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            mask: AtomicU64::new(0),
        }
    }

    fn bit(id: u64) -> u64 {
        1 << (id % 64)
    }

    /// Ordinary command lists need only this atomic load. Collisions can
    /// cause an extra lookup, but the full recording ID is always checked
    /// under the mutex before publishing or removing anything.
    fn may_contain(&self, id: u64) -> bool {
        self.mask.load(std::sync::atomic::Ordering::Acquire) & Self::bit(id) != 0
    }

    // Every update is made under the entries lock, including clears and
    // removal of colliding IDs. Publish before unlocking. Recording a list
    // finishes before that recording can be submitted or discarded.
    fn update_mask(&self, entries: &[(u64, Weak<T>)]) {
        let mask = entries.iter().fold(0, |mask, (id, _)| mask | Self::bit(*id));
        self.mask.store(mask, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn record(&self, id: u64, recording: &Arc<T>) {
        let mut entries = held(&self.entries);
        entries.retain(|(old, weak)| *old != id && weak.strong_count() != 0);
        entries.push((id, Arc::downgrade(recording)));
        self.update_mask(&entries);
    }

    pub(crate) fn contains_live(&self, id: u64) -> bool {
        self.may_contain(id)
            && held(&self.entries).iter().any(|(old, weak)| *old == id && weak.strong_count() != 0)
    }

    pub(crate) fn discard(&self, id: u64) {
        if !self.may_contain(id) {
            return;
        }
        let mut entries = held(&self.entries);
        if let Some(at) = entries.iter().position(|(old, _)| *old == id) {
            entries.swap_remove(at);
            self.update_mask(&entries);
        }
    }

    pub(crate) fn take(&self, id: u64) -> Option<Arc<T>> {
        if !self.may_contain(id) {
            return None;
        }
        let mut entries = held(&self.entries);
        let at = entries.iter().position(|(old, _)| *old == id)?;
        let recording = entries.swap_remove(at).1.upgrade();
        self.update_mask(&entries);
        recording
    }

    pub(crate) fn clear(&self) {
        let mut entries = held(&self.entries);
        entries.clear();
        self.update_mask(&entries);
    }
}

static PENDING: PendingRecordings<Recording> = PendingRecordings::new();

pub(crate) struct Frame {
    inputs: Inputs,
    compute_fence: u64,
}

static SUBMITTED: Mutex<Option<Frame>> = Mutex::new(None);

fn input_copies(depth: &ID3D12Resource, vectors: &ID3D12Resource) -> Option<Arc<InputCopies>> {
    let (depth_desc, depth_key) = describe(depth);
    let (vectors_desc, vectors_key) = describe(vectors);
    let key = [depth_key, vectors_key];
    let now = crate::host::now_ms();
    let report = crate::slfg::parallel::diagnostics_enabled();
    held(&COPIES).reserve(key, now, report, || {
        let like = |mut desc: D3D12_RESOURCE_DESC| {
            desc.Alignment = 0;
            desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
            desc
        };
        let (depth, depth_bytes) = texture_with_size(&like(depth_desc), INPUT_REST)?;
        let (vectors, vector_bytes) = texture_with_size(&like(vectors_desc), INPUT_REST)?;
        let bytes = if report {
            depth_bytes.zip(vector_bytes)
                .and_then(|(depth, vectors)| depth.checked_add(vectors))
                .filter(|&size| size != u64::MAX)
        } else {
            None
        };
        Some((InputCopies { depth, vectors, made_for: key }, bytes))
    })
}

/// Current and run-peak allocation bytes (not residency), and misses in
/// this reporting interval because every slot was occupied by a lease.
pub(crate) fn pool_stats() -> (usize, usize, Option<u64>, Option<u64>, u64) {
    let mut pool = held(&COPIES);
    (pool.entries.len(), pool.peak_sets, pool.bytes(), pool.peak_bytes,
        std::mem::take(&mut pool.exhausted))
}

pub(crate) fn release_cache() {
    held(&COPIES).entries.clear();
}

pub(crate) fn sweep_idle(now: u64) {
    if let Ok(mut pool) = COPIES.try_lock() {
        pool.sweep_idle(now);
    }
}

pub(crate) fn dispatched(list: &HostList, d: &Dispatched) {
    if !crate::slfg::live() || asked_count() == 0 {
        return;
    }
    let _zone = larp_tracy::zone!("frame generation: copy the frame's inputs");
    let (Some(depth), Some(vectors)) = (crate::resource::host_resource(d.depth), crate::resource::host_resource(d.vectors)) else {
        return;
    };
    let Some(copies) = input_copies(depth, vectors) else { return };
    const COPY_SOURCE: u32 = 0x800;
    crate::list::uses(list, d.depth, COPY_SOURCE);
    crate::list::uses(list, d.vectors, COPY_SOURCE);
    crate::cardzones::own(list, CARD_INPUTS);
    // SAFETY: an open host list; the title's two textures in the layouts
    // it hands them to its upscaler in, which shaders read and so a copy
    // may (`crate::barriers`); our two, which every list leaves in their
    // state of rest.
    unsafe {
        list.list.ResourceBarrier(&[
            transition(&copies.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
            transition(&copies.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.list.CopyResource(&copies.depth, depth);
        list.list.CopyResource(&copies.vectors, vectors);
        list.list.ResourceBarrier(&[
            transition(&copies.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
            transition(&copies.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
        ]);
    }
    list.hold(Box::new(copies.clone()));
    let inputs = Inputs {
        serial: 0,
        nr_epoch: 0,
        copies,
        render: d.render,
        vectors_size: if d.vectors_at_output { d.upscale } else { d.render },
        vectors_scale: d.vectors_scale,
        jitter: d.jitter,
        reset: d.reset,
        planes: d.planes,
        fov: d.fov,
        depth_inverted: d.depth_inverted,
        vectors_jittered: d.vectors_jittered,
        vectors_at_output: d.vectors_at_output,
        camera: CAMERA_SOURCE.get().and_then(|read| read()),
    };
    let recording = Arc::new(Recording(Mutex::new(Some(inputs))));
    PENDING.record(list.id(), &recording);
    list.hold(Box::new(recording));
}

// Publication runs only after the actual host recording's queue signal,
// while the host submission lock still serializes other producers.
pub(crate) fn discard(list: &HostList) {
    PENDING.discard(list.id());
}

pub(crate) fn submitted(list: &HostList, compute_fence: u64) {
    let recording = PENDING.take(list.id());
    let Some(recording) = recording else { return };
    let Some(mut inputs) = held(&recording.0).take() else { return };
    let mut submitted = held(&SUBMITTED);
    inputs.reset |= submitted.as_ref().is_some_and(|earlier| earlier.inputs.reset);
    *submitted = Some(Frame { inputs, compute_fence });
}

pub(crate) fn take() -> Option<Frame> {
    held(&SUBMITTED).take()
}

/// A camera as the feature wants it. Vectors are rows and a matrix stands
/// to their right, as in the title: translation in the fourth row.
#[derive(Clone, Copy)]
struct View {
    /// Camera space to the world, and back.
    to_world: M4,
    from_world: M4,
    /// Camera space to clip space without jitter, and back.
    to_clip: M4,
    from_clip: M4,
    near: f32,
    far: f32,
    /// Radians.
    fov: f32,
    aspect: f32,
}

impl View {
    /// From the title's camera, if it is one: finite, its axes of length
    /// one and at right angles, and its projection the one the dispatch
    /// names.
    fn of(camera: &Camera, planes: [f32; 2], dispatch_fov: f32, depth_inverted: bool) -> Option<View> {
        const FAR_LIMIT: f64 = 1e30;
        let m = camera.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let all = [right, up, back, at];
        if !all.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
            return None;
        }
        // Whichever way round the record has them (the title swaps the
        // dispatch's two when its depth is inverted).
        if [camera.near, camera.far, planes[0], planes[1]].iter().any(|plane| plane.is_nan()) {
            return None;
        }
        let (near, far) = (f64::from(camera.near.min(camera.far)), f64::from(camera.near.max(camera.far)));
        let fov = f64::from(camera.fov_degrees).to_radians();
        let aspect = f64::from(camera.aspect);
        if !(near > 0.0 && near < far.min(FAR_LIMIT) && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
            return None;
        }
        // The dispatch's planes and field of view come from this record.
        // Compare the raw far planes before replacing infinity in SDK constants.
        let (least, most) = (f64::from(planes[0].min(planes[1])), f64::from(planes[0].max(planes[1])));
        let close = |a: f64, b: f64| a == b || (a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-3 * a.abs().max(b.abs()));
        if !(close(near, least) && close(far, most) && close(fov, f64::from(dispatch_fov))) {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        // The inverse of a rotation and a translation.
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        // The camera looks down its negative third axis; depth runs from 0
        // at the near plane to 1 at the far one, or the other way round.
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = match (far >= FAR_LIMIT, depth_inverted) {
            (false, true) => (near / (far - near), near * far / (far - near)),
            (false, false) => (far / (near - far), near * far / (near - far)),
            (true, true) => (0.0, near),
            (true, false) => (-1.0, -near),
        };
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / sx, 0.0, 0.0, 0.0], [0.0, 1.0 / sy, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Some(View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far.min(FAR_LIMIT) as f32, fov: fov as f32, aspect: aspect as f32 })
    }

    /// This camera's clip space to `other`'s.
    fn clip_to_clip_of(&self, other: &View) -> M4 {
        mul(&mul(&mul(&self.from_clip, &self.to_world), &other.from_world), &other.to_clip)
    }

    /// The camera in the world: its right, up and forward axes and its
    /// position.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }
}


pub(crate) struct ForStreamline {
    pub depth: ID3D12Resource,
    pub vectors: ID3D12Resource,
    pub compute_fence: u64,
    pub render: [u32; 2],
    pub vectors_size: [u32; 2],
    view: View,
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    reset: bool,
    depth_inverted: bool,
    vectors_jittered: bool,
    /// Held until the Streamline input-processing fence has completed.
    pub keep: Box<dyn std::any::Any + Send>,
}

/// Camera-matrix history with the full Reflex frame ID. Only accepted
/// Streamline frames publish it; a skipped present must break continuity.
static SL_EARLIER: Mutex<Option<(u64, View)>> = Mutex::new(None);

pub(crate) fn clear_streamline_history() {
    *held(&SL_EARLIER) = None;
}

pub(crate) fn clear_streamline_inputs() {
    clear_streamline_history();
    PENDING.clear();
    let _ = held(&SUBMITTED).take();
}

/// Reprojection from consecutive accepted views, without temporal jitter.
/// A first frame, skipped frame, explicit reset or unrepresentable camera
/// jump starts history.
fn streamline_clip_matrices(
    view: &View,
    frame: u64,
    earlier: Option<(u64, View)>,
    reset: bool,
) -> ([[f32; 4]; 4], [[f32; 4]; 4], bool) {
    let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    if let Some((_, earlier)) = earlier.filter(|(previous, _)| !reset && previous.checked_add(1) == Some(frame)) {
        let to_prev = single(&view.clip_to_clip_of(&earlier));
        let from_prev = single(&earlier.clip_to_clip_of(view));
        if to_prev.iter().chain(&from_prev).flatten().all(|v| v.is_finite()) {
            return (to_prev, from_prev, false);
        }
    }
    (identity, identity, true)
}

#[cfg(test)]
#[test]
fn streamline_clip_matrices_track_camera_motion_and_reset() {
    let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let mut camera = Camera {
        matrix: single(&identity),
        near: 1.0,
        far: 100.0,
        fov_degrees: 90.0,
        aspect: 2.0,
    };
    let earlier = View::of(&camera, [1.0, 100.0], std::f32::consts::FRAC_PI_2, true).unwrap();
    camera.matrix[3][0] = 4.0;
    let current = View::of(&camera, [1.0, 100.0], std::f32::consts::FRAC_PI_2, true).unwrap();
    let (to_prev, from_prev, reset) = streamline_clip_matrices(&current, 41, Some((40, earlier)), false);
    assert!(!reset);
    assert_ne!(to_prev, single(&identity));
    let to_double = |m: [[f32; 4]; 4]| m.map(|row| row.map(f64::from));
    let in_previous_clip = mul(&current.to_clip, &to_double(to_prev));
    let point = [0.0, 0.0, -10.0, 1.0];
    let projected = [0, 1, 2, 3].map(|column| {
        (0..4).map(|row| point[row] * in_previous_clip[row][column]).sum::<f64>()
    });
    assert!((projected[0] / projected[3] - 0.2).abs() < 1e-6);
    let round_trip = mul(&to_double(to_prev), &to_double(from_prev));
    for (i, row) in round_trip.iter().enumerate() {
        for (j, value) in row.iter().enumerate() {
            assert!((value - f64::from(i == j)).abs() < 1e-6);
        }
    }
    for (frame, previous, explicit_reset) in [
        (41, None, false),
        (41, Some((40, earlier)), true),
        (42, Some((40, earlier)), false),
        (0, Some((u64::MAX, earlier)), false),
    ] {
        let (to_prev, from_prev, reset) = streamline_clip_matrices(&current, frame, previous, explicit_reset);
        assert!(reset);
        assert_eq!(to_prev, single(&identity));
        assert_eq!(from_prev, single(&identity));
    }
}

#[cfg(test)]
#[test]
fn camera_projection_supports_finite_and_infinite_far_planes() {
    let mut camera = Camera {
        matrix: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
        near: 0.2,
        far: 900.0,
        fov_degrees: 60.0,
        aspect: 2560.0 / 1080.0,
    };
    let fov = camera.fov_degrees.to_radians();
    for far in [900.0, f32::INFINITY, f32::MAX] {
        camera.far = far;
        for inverted in [false, true] {
            let planes = if inverted { [far, camera.near] } else { [camera.near, far] };
            let view = View::of(&camera, planes, fov, inverted).unwrap();
            let m = single(&view.to_clip);
            let depth = |distance: f32| -m[2][2] + m[3][2] / distance;
            let near_depth = if inverted { 1.0 } else { 0.0 };
            assert!((depth(camera.near) - near_depth).abs() < 1e-6);
            assert!((depth(far) - (1.0 - near_depth)).abs() < 1e-6);
            assert!((m[1][1] / m[0][0] - camera.aspect).abs() < 1e-6);
            assert!(view.far.is_finite());
            let to_double = |m: [[f32; 4]; 4]| m.map(|row| row.map(f64::from));
            let round_trip = mul(&to_double(m), &to_double(single(&view.from_clip)));
            for (i, row) in round_trip.iter().enumerate() {
                for (j, value) in row.iter().enumerate() {
                    assert!((value - f64::from(i == j)).abs() < 1e-6);
                }
            }
        }
    }
    camera.far = f32::INFINITY;
    assert!(View::of(&camera, [camera.near, 900.0], fov, true).is_none());
    camera.far = 900.0;
    assert!(View::of(&camera, [camera.near, f32::INFINITY], fov, true).is_none());
    for planes in [[f32::NAN, 900.0], [0.2, f32::NAN], [0.2, 0.2], [0.0, 900.0]] {
        assert!(View::of(&camera, planes, fov, true).is_none());
    }
    assert!(View::of(&camera, [camera.near, camera.far], f32::INFINITY, true).is_none());
}

/// The inputs of the frame last submitted, taken (each frame's once), for
/// Streamline's frame generation. Consume the frame even with generation off.
pub(crate) fn for_streamline(enabled: bool, frame: Option<Frame>) -> Option<ForStreamline> {
    let Frame { inputs, compute_fence } = frame?;
    if !enabled {
        return None;
    }
    for (size, (width, height, _)) in [inputs.render, inputs.vectors_size].into_iter().zip(inputs.copies.made_for) {
        if size.contains(&0) || u64::from(size[0]) > width || size[1] > height {
            return None;
        }
    }
    if !inputs.jitter.iter().chain(&inputs.vectors_scale).all(|v| v.is_finite()) {
        return None;
    }
    let view = inputs.camera.as_ref().and_then(|camera| View::of(camera, inputs.planes, inputs.fov, inputs.depth_inverted)).filter(|view| {
        let to_clip = single(&view.to_clip);
        let from_clip = single(&view.from_clip);
        to_clip.iter().chain(&from_clip).flatten().all(|v| v.is_finite())
    });
    let Some(view) = view else {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Relaxed) {
            tracing::warn!(camera_available = inputs.camera.is_some(),
                "Streamline: frame generation needs a valid camera matching this upscaler dispatch");
        }
        return None;
    };
    Some(ForStreamline {
        depth: inputs.copies.depth.clone(),
        vectors: inputs.copies.vectors.clone(),
        compute_fence,
        render: inputs.render,
        vectors_size: inputs.vectors_size,
        view,
        jitter: inputs.jitter,
        vectors_scale: inputs.vectors_scale,
        reset: inputs.reset,
        depth_inverted: inputs.depth_inverted,
        vectors_jittered: inputs.vectors_jittered,
        keep: Box::new(inputs.copies.clone()),
    })
}

impl ForStreamline {
    pub(crate) fn accept(&self, frame: u64) {
        *held(&SL_EARLIER) = Some((frame, self.view));
    }

    /// Camera motion in the vectors and camera reprojection are both required.
    /// Projection, axes and clip history come from the same validated view.
    pub(crate) fn constants(&self, frame: u64, reset_history: bool) -> crate::slfg::abi::Constants {
        use crate::slfg::abi;
        let scale = |v: f32| if v.is_finite() && v != 0.0 { v } else { 1.0 };
        let identity = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
        let view = &self.view;
        let (to_prev, from_prev, reset) = streamline_clip_matrices(view, frame, *held(&SL_EARLIER), self.reset || reset_history);
        let [right, up, forward, at] = view.axes();
        abi::Constants {
            base: abi::BaseStructure::new(abi::CONSTANTS, 2),
            camera_view_to_clip: single(&view.to_clip),
            clip_to_camera_view: single(&view.from_clip),
            clip_to_lens_clip: identity,
            clip_to_prev_clip: to_prev,
            prev_clip_to_clip: from_prev,
            jitter_offset: self.jitter,
            mvec_scale: [0, 1].map(|i| scale(self.vectors_scale[i]) / self.vectors_size[i] as f32),
            camera_pinhole_offset: [0.0, 0.0],
            camera_pos: at,
            camera_up: up,
            camera_right: right,
            camera_fwd: forward,
            camera_near: view.near,
            camera_far: view.far,
            camera_fov: view.fov,
            camera_aspect_ratio: view.aspect,
            motion_vectors_invalid_value: 0.0,
            depth_inverted: abi::boolean(self.depth_inverted),
            camera_motion_included: abi::TRUE,
            motion_vectors_3d: abi::FALSE,
            reset: abi::boolean(reset),
            orthographic_projection: abi::FALSE,
            motion_vectors_dilated: abi::FALSE,
            motion_vectors_jittered: abi::boolean(self.vectors_jittered),
            min_relative_linear_depth_object_separation: 40.0,
        }
    }
}


#[cfg(test)]
mod pool_tests {
    use super::*;

    #[test]
    fn input_pool_never_reuses_a_leased_copy_and_has_six_slots() {
        let mut pool = CopyPool::new();
        let key = [(1280, 720, 1), (1280, 720, 2)];
        let mut leases: Vec<_> = (0..COPY_SETS).map(|id| {
            pool.reserve(key, id as u64, true, || Some((id, Some(128)))).unwrap()
        }).collect();
        assert_eq!(pool.bytes(), Some(768));
        assert_eq!(pool.peak_bytes, Some(768));
        assert_eq!(pool.peak_sets, 6);
        assert!(pool.reserve(key, 10, true, || panic!("must not allocate a seventh pair")).is_none());
        assert_eq!(pool.exhausted, 1);
        let released = leases.remove(2);
        let old = Arc::downgrade(&released);
        drop(released);
        let reused = pool.reserve(key, 11, true, || panic!("must reuse the free matching pair")).unwrap();
        assert!(Arc::ptr_eq(&reused, &old.upgrade().unwrap()));
        assert_eq!(*reused, 2);
        assert_eq!(pool.entries.len(), 6);
        // Dropping the other leases must not evict the still-used pair.
        drop(leases);
        pool.sweep_idle(CACHE_IDLE_MS + 12);
        assert_eq!(pool.entries.len(), 1);
        assert_eq!(pool.bytes(), Some(128));
        drop(reused);
        pool.sweep_idle(CACHE_IDLE_MS + 13);
        assert_eq!(pool.bytes(), Some(0));
        assert_eq!(pool.peak_bytes, Some(768));
    }

    #[test]
    fn input_pool_keeps_leased_old_sizes_and_reclaims_free_old_sizes() {
        let mut pool = CopyPool::new();
        let small = [(1280, 720, 1), (1280, 720, 2)];
        let large = [(2560, 1440, 1), (2560, 1440, 2)];
        let in_flight = pool.reserve(small, 1, true, || Some((1, Some(128)))).unwrap();
        let old_free = pool.reserve(small, 2, true, || Some((2, Some(128)))).unwrap();
        drop(old_free);
        let next = pool.reserve(large, 3, true, || Some((3, Some(512)))).unwrap();
        assert_eq!(pool.entries.len(), 2);
        assert_eq!(pool.bytes(), Some(640));
        assert_eq!(pool.peak_bytes, Some(640));
        assert_eq!(*in_flight, 1);
        drop(in_flight);
        let another = pool.reserve(large, 4, true, || Some((4, Some(512)))).unwrap();
        assert_eq!(pool.entries.len(), 2);
        assert_eq!(pool.bytes(), Some(1024));
        assert_eq!(*next, 3);
        assert_eq!(*another, 4);
    }

    #[test]
    fn disabled_diagnostics_preserve_copy_pool_capacity_and_reuse() {
        let mut pool = CopyPool::new();
        let key = [(1280, 720, 1), (1280, 720, 2)];
        let mut leases: Vec<_> = (0..COPY_SETS).map(|id| {
            pool.reserve(key, id as u64, false, || Some((id, None))).unwrap()
        }).collect();
        assert!(pool.reserve(key, 10, false, || panic!("must not allocate a seventh pair")).is_none());
        drop(leases.remove(0));
        let reused = pool.reserve(key, 11, false, || panic!("must reuse the free pair")).unwrap();
        assert_eq!(*reused, 0);
        assert_eq!(pool.entries.len(), COPY_SETS);
        assert_eq!(pool.peak_sets, 0);
        assert_eq!(pool.peak_bytes, Some(0));
        assert_eq!(pool.exhausted, 0);
    }

    #[test]
    fn discarded_replaced_and_dropped_recordings_cannot_publish_old_inputs() {
        let pending = PendingRecordings::new();
        let first = Arc::new("first");
        let second = Arc::new("second");
        pending.record(1, &first);
        pending.record(2, &second);
        assert!(pending.contains_live(1));
        assert!(pending.take(99).is_none());
        pending.discard(1);
        assert!(pending.take(1).is_none());
        assert_eq!(*pending.take(2).unwrap(), "second");
        assert!(pending.take(2).is_none());
        pending.record(3, &first);
        pending.record(3, &second);
        assert_eq!(*pending.take(3).unwrap(), "second");
        pending.record(4, &first);
        drop(first);
        assert!(!pending.contains_live(4));
        assert!(pending.take(4).is_none());
        pending.record(5, &second);
        pending.clear();
        assert!(pending.take(5).is_none());
    }

    #[test]
    fn pending_recording_filter_preserves_colliding_ids_and_skips_unrelated_lists() {
        let pending = PendingRecordings::new();
        let first = Arc::new("first");
        let second = Arc::new("second");

        assert!(!pending.may_contain(1));
        pending.record(1, &first);
        pending.record(65, &second);
        // IDs 1 and 65 share a bit. A different bit is rejected without
        // touching the entries lock, even while both captures are pending.
        assert!(!pending.may_contain(2));
        assert!(pending.take(129).is_none());
        assert_eq!(*pending.take(1).unwrap(), "first");
        assert!(pending.may_contain(65));
        assert!(!pending.contains_live(1));
        assert_eq!(*pending.take(65).unwrap(), "second");
        assert!(!pending.may_contain(65));

        pending.record(1, &first);
        pending.record(65, &second);
        pending.discard(1);
        assert!(pending.contains_live(65));
        pending.clear();
        assert!(!pending.may_contain(65));
        pending.record(65, &second);
        assert_eq!(*pending.take(65).unwrap(), "second");
        assert_eq!(pending.mask.load(Relaxed), 0);
    }
}
