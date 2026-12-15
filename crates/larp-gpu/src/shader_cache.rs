//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content, by the translator
//! that translated it (the BLAKE3 of its sources and settings, [`build`]),
//! and by the rules by hash that apply to the container's program
//! (`larp_shader::emit::rules_for`), so a changed translator never serves
//! an old translation, one that did not change keeps its translations
//! through a rebuild, and a rule by hash edited, added or removed translates
//! again only the programs it applies to. Entries go through
//! `larp-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use larp_pipeline::{Cache, Converter};
use larp_shader::emit::{DirectConstant, HostShader, StaticSampler, UserData};
use larp_shader::resource::RootIndexedView;
use larp_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "shader cache: cannot be opened, every shader is translated afresh"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

#[derive(Clone, Copy)]
struct ShaderModes {
    wave32: bool,
    w32_barriers: bool,
    float_bits: u32,
    nvidia: bool,
    native_fp16: bool,
    passes: u32,
}

/// What identifies this translator: the BLAKE3 of its sources
/// (`larp_shader::sources`: the rules by hash are not among them, each
/// program's key takes its own, [`cached`]), of this file (the entries' encoding),
/// and of the translation settings it runs with (the loop limit, the view heap's null slot and the
/// end of the title's slots there, the clean-up passes, and every
/// `LARP_` switch a translation reads, `larp_shader::SWITCHES`).
fn build_hash_with(
    limit: u32,
    view_heap_limit: u32,
    view_title_limit: u32,
    modes: ShaderModes,
    mut env_var: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    for source in larp_shader::sources().iter().copied().chain([include_str!("shader_cache.rs")]) {
        hash.update(&(source.len() as u64).to_le_bytes());
        hash.update(source.as_bytes());
    }
    hash.update(&limit.to_le_bytes());
    // So are the view heap's null slot (it differs by host GPU) and the
    // null slot that ends the title's slots there (it follows from the
    // host's own regions, `descriptor/host.rs`): a translation cached
    // with another clamp must not be served.
    hash.update(&view_heap_limit.to_le_bytes());
    hash.update(&view_title_limit.to_le_bytes());
    // And whether the host runs waves of 32 (wave64 programs are made
    // for them then) and whether Wave32 barrier optimization is active.
    hash.update(&[u8::from(modes.wave32), u8::from(modes.w32_barriers)]);
    hash.update(&modes.float_bits.to_le_bytes());
    hash.update(&[u8::from(modes.nvidia)]);
    // So are the switches a translation reads: without them here a
    // run with a translator switch set is served the translations an
    // earlier run of the same executable cached with the switch unset.
    for name in larp_shader::SWITCHES {
        hash.update(name.as_bytes());
        hash.update(b"=");
        if let Some(value) = env_var(name) {
            hash.update(value.as_encoded_bytes());
        }
        hash.update(&[0]);
    }
    // And which clean-up passes ran over the translated code.
    hash.update(&[u8::from(modes.native_fp16)]);
    hash.update(&modes.passes.to_le_bytes());
    *hash.finalize().as_bytes()
}

fn build() -> &'static [u8; 32] {
    static BUILD: OnceLock<[u8; 32]> = OnceLock::new();
    BUILD.get_or_init(|| {
        let limit = larp_shader::emit::loop_limit();
        if limit != larp_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::info!(
                limit,
                "LARP_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        crate::descriptor::host::probe_view_limit();
        build_hash_with(
            limit,
            larp_shader::emit::view_heap_limit(),
            larp_shader::emit::view_title_limit(),
            ShaderModes {
                wave32: larp_shader::emit::host_uses_wave32(),
                w32_barriers: larp_shader::emit::w32_barrier_opt(),
                float_bits: larp_shader::emit::host_float_bits(),
                nvidia: larp_shader::emit::host_nvidia(),
                native_fp16: larp_shader::emit::host_uses_native_f16(),
                passes: larp_shader::emit::shader_opt(),
            },
            |name| std::env::var_os(name),
        )
    })
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate(c).map_err(|e| e.to_string());
    translation(container, "shader.dxil", translate)
}

/// The translation of a console shader container with every table constant
/// view read through the lists (`larp_shader::emit::translate_with_lists`),
/// for a program with a replacement (`crate::shader_replace`), whose code
/// reads them so: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_with_lists(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_with_lists(c).map_err(|e| e.to_string());
    translation(container, "shader-lists.dxil", translate)
}

/// The quad mask variant of a pixel program's translation
/// (`larp_shader::emit::translate_quad_masked`), from the cache when there
/// is one: an entry of its own, beside the program's translation.
pub(crate) fn host_shader_quad_masked(container: &[u8]) -> Result<HostShader, String> {
    let translate = |c: &[u8]| larp_shader::emit::translate_quad_masked(c).map_err(|e| e.to_string());
    translation(container, "shader-quad-mask.dxil", translate)
}

fn translation(
    container: &[u8],
    id: &'static str,
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    match CACHE.get() {
        Some(cache) => cached(
            cache,
            id,
            build(),
            larp_shader::emit::host_uses_wave32(),
            larp_shader::emit::differs_by_diagnostics(container),
            &larp_shader::emit::rules_for(container),
            container,
            translate,
        ),
        None => translate(container),
    }
}

/// The cache entry's converter: the build, host wave mode, diagnostics mark,
/// rules and container in ([`KEYED`] bytes before the container), the encoded
/// translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    /// The converter's name: the translation or its quad mask variant.
    id: &'static str,
    translate: F,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        self.id
    }
    fn version(&self) -> u32 {
        // Version 1 did not distinguish translations made for 32-lane hosts; 2 had no
        // `direct_constants`.
        // Version 3 carried per-view biases without table metadata.
        4
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[KEYED..]).map_err(anyhow::Error::msg)?;
        let _zone = larp_tracy::zone!("shader cache: encode");
        Ok(encode(&shader))
    }
}

/// The key's bytes before the container: the build, the host wave mode, the
/// diagnostics mark and the rules.
const KEYED: usize = 32 + 1 + 1 + 32;

/// `diagnostics`: whether this build's translation of the container is one a
/// build without the diagnostics feature does not make
/// (`larp_shader::emit::differs_by_diagnostics`). Only those entries are
/// kept apart: every other translation is the same in both builds, which
/// share them. `rules`: the digest of the rules by hash that apply to the
/// container's program (`larp_shader::emit::rules_for`).
fn cached(
    cache: &Cache,
    id: &'static str,
    build: &[u8; 32],
    wave32: bool,
    diagnostics: bool,
    rules: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let input = [&build[..], &[u8::from(wave32)], &[u8::from(diagnostics)], &rules[..], container].concat();
    debug_assert_eq!(input.len(), KEYED + container.len());
    let converter = Translate {
        id,
        translate,
        ran: AtomicBool::new(false),
    };
    for _ in 0..2 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?;
        let read = {
            let _zone = larp_tracy::zone!("shader cache: read");
            std::fs::read(&path).ok().and_then(|b| decode(&b))
        };
        if let Some(shader) = read {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::trace!(path = %path.display(), "shader cache: {what}");
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "shader cache: entry unreadable, translated again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

const MAGIC: &[u8; 4] = b"VSH2";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    word(&mut out, s.half_accesses);
    for n in s.lds_meetings {
        word(&mut out, n);
    }
    word(&mut out, s.constant_reads.len() as u32);
    for &(slot, dword, end, computed) in &s.constant_reads {
        for value in [u32::from(slot), dword, end, computed] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.slot_views.len() as u32);
    for &(slot, entry) in &s.slot_views {
        word(&mut out, u32::from(slot));
        word(&mut out, entry);
    }
    word(&mut out, s.direct_constants.len() as u32);
    for d in &s.direct_constants {
        for value in [u32::from(d.root_slot), u32::from(d.table_param), d.entry, d.end] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.table_srvs.len() as u32);
    for t in &s.table_srvs {
        // Preserve the VSH2 layout. Only raw SRVs (kind 11) can be promoted.
        out.extend_from_slice(&[t.register, t.slot, 11, 0]);
        word(&mut out, t.entry);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let half_accesses = r.word()?;
    let lds_meetings = [r.word()?, r.word()?];
    let n = r.word()? as usize;
    let mut constant_reads = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        constant_reads.push((u8::try_from(r.word()?).ok()?, r.word()?, r.word()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut slot_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        slot_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.word()? as usize;
    let mut direct_constants = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        direct_constants.push(DirectConstant {
            root_slot: u8::try_from(r.word()?).ok().filter(|&s| larp_shader::emit::is_direct_constant_slot(s))?,
            table_param: u8::try_from(r.word()?).ok()?,
            entry: r.word()?,
            // (The host keeps that many bytes readable: none read is no entry's.)
            end: r.word().filter(|end| (1..=1 << 16).contains(end))?,
        });
    }
    use larp_shader::emit::{
        TableSrv, MAX_RAW_SLOTS, MAX_FULL_RAW_SLOTS, SLOT_RAW_BASE, USER_RAW_BIAS, USER_RAW_FULL, is_raw_table_slot,
    };
    let n = r.word()? as usize;
    if n > usize::from(MAX_RAW_SLOTS) || n != root_srvs.iter().filter(|&&s| is_raw_table_slot(s)).count() {
        return None;
    }
    // One packed word or a dense, register-indexed set of full offsets.
    // Validate before the hot path indexes its fixed-size scratch array.
    let mut packed = false;
    let mut offsets = 0u32;
    for u in &user_data {
        match u.root {
            RootType::Other(USER_RAW_BIAS) => {
                if packed || u.slot != 0 || u.dword != 0 {
                    return None;
                }
                packed = true;
            }
            RootType::Other(USER_RAW_FULL) => {
                if usize::from(u.slot) >= MAX_FULL_RAW_SLOTS || u.dword != 0 || offsets & (1 << u.slot) != 0 {
                    return None;
                }
                offsets |= 1 << u.slot;
            }
            _ => {}
        }
    }
    if packed && (n == 0 || offsets != 0) || !packed && offsets != (1 << n) - 1 {
        return None;
    }
    let mut table_srvs = Vec::<TableSrv>::with_capacity(n);
    for _ in 0..n {
        let [register, slot, shape, uint] = <[u8; 4]>::try_from(r.take(4)?).ok()?;
        let entry = r.word()?;
        if !is_raw_table_slot(register) || usize::from(register - SLOT_RAW_BASE) >= n || !root_srvs.contains(&register)
            || table_srvs.iter().any(|t| t.register == register)
            || shape != 11 || uint != 0
            || (packed && !slot_views.iter().any(|&(s, e)| s == slot && (e == entry || e == larp_shader::emit::EVERY_ENTRY)))
        {
            return None;
        }
        table_srvs.push(TableSrv { register, slot, entry });
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
        half_accesses,
        lds_meetings,
        constant_reads,
        slot_views,
        direct_constants,
        table_srvs,
    })
}

/// An entry of a translation with root SRVs of table constant views reads
/// back as it was written, and one cut short or with a slot that is not one
/// of theirs does not.
#[test]
fn direct_constants_read_back_as_written() {
    use larp_shader::emit::SLOT_DIRECT_BASE;
    let mut s = larp_shader::emit::host::stub_ps();
    s.root_srvs = vec![SLOT_DIRECT_BASE, SLOT_DIRECT_BASE + 1];
    s.direct_constants = vec![
        DirectConstant { root_slot: SLOT_DIRECT_BASE, table_param: 3, entry: 7, end: 64 },
        DirectConstant { root_slot: SLOT_DIRECT_BASE + 1, table_param: 0, entry: 0, end: 1 << 16 },
    ];
    let bytes = encode(&s);
    assert_eq!(decode(&bytes), Some(s.clone()));
    assert_eq!(decode(&bytes[..bytes.len() - 4]), None);
    let mut other = s.clone();
    other.direct_constants[0].root_slot = larp_shader::emit::SLOT_TABLES;
    assert_eq!(decode(&encode(&other)), None);
    s.direct_constants.clear();
    assert_ne!(encode(&s), bytes);
}

#[cfg(test)]
#[test]
fn raw_table_bindings_round_trip_with_their_bias_sources() {
    use larp_shader::emit::{SLOT_RAW_BASE, USER_RAW_BIAS};
    let mut shader = larp_shader::emit::host::stub_ps();
    use larp_shader::emit::TableSrv;
    shader.root_srvs = vec![SLOT_RAW_BASE, SLOT_RAW_BASE + 1];
    shader.user_data = vec![UserData { index: 4, root: RootType::Other(USER_RAW_BIAS), slot: 0, dword: 0 }];
    shader.slot_views = vec![(2, 5), (1, 7)];
    shader.table_srvs = vec![
        TableSrv { register: SLOT_RAW_BASE, slot: 2, entry: 5 },
        TableSrv { register: SLOT_RAW_BASE + 1, slot: 1, entry: 7 },
    ];
    let mut full = shader.clone();
    full.slot_views.clear();
    assert!(decode(&encode(&full)).is_none()); // Packed needs real views.
    full.user_data = (0..2).map(|k| UserData {
        index: 4 + u32::from(k), root: RootType::Other(larp_shader::emit::USER_RAW_FULL), slot: k, dword: 0,
    }).collect();
    assert_eq!(decode(&encode(&full)).as_ref(), Some(&full));
    // The full offsets can be in earlier live rows, out of register order.
    let mut sparse = full.clone();
    sparse.user_data[0].index = 14;
    sparse.user_data[1].index = 9;
    sparse.user_data.push(UserData { index: 8, root: RootType::Table, slot: 2, dword: 0 });
    sparse.user_data.sort_by_key(|u| u.index);
    assert_eq!(decode(&encode(&sparse)).as_ref(), Some(&sparse));
    full.slot_views.push((2, 5)); // Another use independently requires a descriptor.
    assert_eq!(decode(&encode(&full)).as_ref(), Some(&full));
    full.user_data.push(shader.user_data[0].clone());
    assert!(decode(&encode(&full)).is_none());
    full.user_data.pop();
    for invalid in [0, 2, 4, u8::MAX] {
        full.user_data[1].slot = invalid;
        assert!(decode(&encode(&full)).is_none());
    }
    full.user_data.pop();
    assert!(decode(&encode(&full)).is_none());
    let mut bytes = encode(&shader);
    assert_eq!(decode(&bytes), Some(shader));
    let n = bytes.len();
    assert!(decode(&bytes[..n - 1]).is_none());
    bytes[n - 6] = 10; // Typed Buffer from the previous experiment.
    assert!(decode(&bytes).is_none());
    bytes[n - 6] = 11;
    bytes[n - 8] = SLOT_RAW_BASE + larp_shader::emit::MAX_RAW_SLOTS;
    assert!(decode(&bytes).is_none());
}

#[cfg(test)]
#[test]
fn w32_barrier_opt_cache_key_matches_on_wave64_and_splits_on_wave32() {
    use std::ffi::OsString;

    let env_unset = |_: &str| -> Option<OsString> { None };
    let env_w32_on = |name: &str| -> Option<OsString> {
        (name == "LARP_W32_BARRIER_OPT").then(|| OsString::from("1"))
    };

    let wave64 = ShaderModes { wave32: false, w32_barriers: false, float_bits: 0, nvidia: false, native_fp16: false, passes: 0x7f };
    let wave32 = ShaderModes { wave32: true, ..wave64 };
    // Wave64 host: w32_barrier_opt() is effectively false even when LARP_W32_BARRIER_OPT=1,
    // and raw LARP_W32_BARRIER_OPT is not in crate::SWITCHES, so the build key must stay identical.
    let w64_unset = build_hash_with(4096, 999_999, 606_782, wave64, env_unset);
    let w64_env1 = build_hash_with(4096, 999_999, 606_782, wave64, env_w32_on);
    assert_eq!(
        w64_unset, w64_env1,
        "Wave64 cache key must not miss when LARP_W32_BARRIER_OPT=1 is set"
    );

    // Wave32 host: effective activation bit flips between 0 and 1, splitting the cache key.
    let w32_off = build_hash_with(4096, 999_999, 606_782, wave32, env_unset);
    let w32_on = build_hash_with(4096, 999_999, 606_782, ShaderModes { w32_barriers: true, ..wave32 }, env_w32_on);
    assert_ne!(
        w32_off, w32_on,
        "Wave32 cache key must differ when LARP_W32_BARRIER_OPT is active"
    );
    assert_ne!(w32_off, w64_unset);
    for mode in [
        ShaderModes { float_bits: 1, ..wave32 },
        ShaderModes { nvidia: true, ..wave32 },
        ShaderModes { native_fp16: true, ..wave32 },
    ] {
        assert_ne!(w32_off, build_hash_with(4096, 999_999, 606_782, mode, env_unset));
    }
}

#[cfg(test)]
#[path = "../../larp-shader/tests/page_boundaries/dispatch.rs"]
mod page_boundary;

#[cfg(test)]
#[test]
#[ignore = "requires D3D12 with shader model 6.6"]
fn page_boundary_shader_cache_replays_dispatch() {
    use larp_shader::emit::{self, host::Host};

    let host = Host::new().expect("D3D12 host");
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-shader-boundary-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("create empty shader cache");
    let lookup = |cache: &Cache, container: &[u8], translate: fn(&[u8]) -> Result<HostShader, String>| {
        let build = build();
        cached(
            cache,
            "shader.dxil",
            build,
            emit::host_uses_wave32(),
            emit::differs_by_diagnostics(container),
            &emit::rules_for(container),
            container,
            translate,
        )
        .expect("load shader translation")
    };

    let before = counts();
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |bytes| emit::translate(bytes).map_err(|e| e.to_string()))
    });
    assert_eq!(counts(), (before.0, before.1 + 1), "cold dispatch must translate");

    let cache = Cache::open(&dir).expect("reopen populated shader cache");
    page_boundary::resident_boundary_load(&host, |container| {
        lookup(&cache, container, |_| panic!("disk cache did not serve the translation"))
    });
    assert_eq!(counts(), (before.0 + 1, before.1 + 1), "warm dispatch must load from disk");
    std::fs::remove_dir_all(dir).expect("remove test shader cache");
}

#[cfg(test)]
#[test]
fn scoped_rules_invalidation_preserves_unaffected_cache_entries() {
    use std::sync::atomic::AtomicUsize;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("larp-shader-scoped-{}-{unique}", std::process::id()));
    let cache = Cache::open(&dir).expect("open scoped cache");

    let stub = |tag: u8| -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil: vec![0x44, 0x58, 0x42, 0x43, tag],
            user_data: Vec::new(),
            direct_constants: Vec::new(),
            table_srvs: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_indexed_views: Vec::new(),
            half_views: Vec::new(),
            half_accesses: 0,
            lds_meetings: [0, 0],
            constant_reads: Vec::new(),
            slot_views: Vec::new(),
        }
    };

    let build_digest = [0xAAu8; 32];
    let containers: [&[u8]; 4] = [
        b"bucket-rayquery",
        b"bucket-alike",
        b"bucket-own-bits",
        b"bucket-plain",
    ];
    let base_rules: [[u8; 32]; 4] = [[1u8; 32], [2u8; 32], [3u8; 32], [0u8; 32]];

    let run_pass = |rules: &[[u8; 32]; 4]| -> usize {
        let misses = AtomicUsize::new(0);
        for (i, &c) in containers.iter().enumerate() {
            let tag = i as u8;
            let got = cached(&cache, "shader.dxil", &build_digest, true, false, &rules[i], c, |_| {
                misses.fetch_add(1, Ordering::Relaxed);
                Ok(stub(tag))
            })
            .expect("cached lookup");
            assert_eq!(got.dxil, vec![0x44, 0x58, 0x42, 0x43, tag]);
        }
        misses.load(Ordering::Relaxed)
    };

    // Cold pass: all 4 entries miss.
    assert_eq!(run_pass(&base_rules), 4);
    // Warm pass: all 4 hit on disk.
    assert_eq!(run_pass(&base_rules), 0);

    // Independent change in each scoped bucket invalidates only that 1 entry; 3 remain warm.
    for bucket in 0..3 {
        let mut mutated = base_rules;
        mutated[bucket][0] ^= 0xFF;
        assert_eq!(run_pass(&mutated), 1, "bucket {bucket} flip must miss exactly 1 entry");
        // Immediate replay with the mutated rules is 100% warm again.
        assert_eq!(run_pass(&mutated), 0);
    }

    // Aux-only edit leaves both `build_digest` and `rules` unchanged: 0 misses.
    assert_eq!(run_pass(&base_rules), 0);
    std::fs::remove_dir_all(dir).expect("remove test scoped cache");
}
