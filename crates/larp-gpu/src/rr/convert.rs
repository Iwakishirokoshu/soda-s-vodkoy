//! Compute pass that converts the title's G-buffer targets into the linear guides
//! expected by DLSS Ray Reconstruction (`NVSDK_NGX_Feature_SuperSamplingDenoising`):
//! - Diffuse albedo (`RGBA16F`, linearized via sRGB SRV when the backing is typeless)
//! - Specular albedo (`RGBA16F`, integrated with `EnvBRDFApprox2` from F0 and N·V)
//! - Normals + packed roughness (`RGBA16F`, `oct24` decoded + normalized, `1 - gloss`)
//! - Optional hit distance (`R16F`, resampled from half-res reflection hit distance)

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{Map, Normals, Roughness, Specular};
use crate::barriers::{Texture, record_textures, srv_to_uav_around};
use crate::host::HostList;

pub(super) const NOV: f32 = 0.5;
pub(super) const UNWRITTEN: f32 = 0.5;
const FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16G16B16A16_FLOAT;
const HIT_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R16_FLOAT;
const REACTIVE_FORMAT: DXGI_FORMAT = DXGI_FORMAT_R8_UNORM;
const GROUP: u32 = 8;

pub(super) fn reactive_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        super::env_flag("LARP_RR_REACTIVE")
            .or_else(|| super::env_flag("DARNER_RR_REACTIVE"))
            .unwrap_or(true)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Kinds {
    pub oct24: bool,
    pub rough_channel: u32,
    pub rough_from_normals: bool,
    pub gloss: bool,
    pub specular: u32,
}

impl Kinds {
    pub(super) fn of(map: &Map) -> Kinds {
        Kinds {
            oct24: map.normals_kind == Normals::Oct24,
            rough_channel: if map.roughness == Roughness::Packed { 3 } else { 0 },
            rough_from_normals: map.roughness_slot() == map.normals,
            gloss: matches!(map.roughness, Roughness::Gloss(_)),
            specular: match map.specular_kind {
                Specular::Albedo => 0,
                Specular::F0 => 1,
                Specular::F0Squared => 2,
            },
        }
    }

    fn defines(&self) -> String {
        format!(
            "#define OCT24 {}\n#define ROUGH_CHANNEL {}\n#define ROUGH_FROM_NORMALS {}\n#define GLOSS {}\n#define SPECULAR {}\n#define UNWRITTEN {:?}\n",
            u32::from(self.oct24),
            self.rough_channel,
            u32::from(self.rough_from_normals),
            u32::from(self.gloss),
            self.specular,
            UNWRITTEN
        )
    }
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=16, b0), DescriptorTable(SRV(t0, numDescriptors=6), UAV(u0, numDescriptors=5))"
cbuffer Constants : register(b0) {
    uint width;
    uint height;
    float nov;
    uint camera;
    float3 right;
    float scale_x;
    float3 up;
    float scale_y;
    float3 back;
    uint flags;
};
Texture2D<float4> albedo_in : register(t0);
Texture2D<float4> normals_in : register(t1);
Texture2D<float4> rough_in : register(t2);
Texture2D<float4> specular_in : register(t3);
Texture2D<float4> hit_in : register(t4);
Texture2D<float4> color_in : register(t5);
RWTexture2D<float4> albedo_out : register(u0);
RWTexture2D<float4> specular_out : register(u1);
RWTexture2D<float4> normals_out : register(u2);
RWTexture2D<float> hit_out : register(u3);
RWTexture2D<unorm float> reactive_out : register(u4);

float3 oct24(float3 gba) {
    uint3 b = (uint3)round(saturate(gba) * 255.0);
    uint p = b.x | (b.y << 8) | (b.z << 16);
    float2 e = float2((float)(p & 0xfff), (float)((p >> 12) & 0xfff)) / 2047.5 - 1.0;
    float3 n = float3(e, 1.0 - abs(e.x) - abs(e.y));
    float t = saturate(-n.z);
    n.x -= n.x >= 0.0 ? t : -t;
    n.y -= n.y >= 0.0 ? t : -t;
    return n;
}

float3 EnvBRDFApprox2(float3 SpecularColor, float alpha, float NoV) {
    NoV = abs(NoV);
    float4 X;
    X.x = 1.f;
    X.y = NoV;
    X.z = NoV * NoV;
    X.w = NoV * X.z;
    float4 Y;
    Y.x = 1.f;
    Y.y = alpha;
    Y.z = alpha * alpha;
    Y.w = alpha * Y.z;
    float2x2 M1 = float2x2(0.99044f, -1.28514f, 1.29678f, -0.755907f);
    float3x3 M2 = float3x3(1.f, 2.92338f, 59.4188f, 20.3225f, -27.0302f, 222.592f, 121.563f, 626.13f, 316.627f);
    float2x2 M3 = float2x2(0.0365463f, 3.32707f, 9.0632f, -9.04756f);
    float3x3 M4 = float3x3(1.f, 3.59685f, -1.36772f, 9.04401f, -16.3174f, 9.22949f, 5.56589f, 19.7886f, -20.2123f);
    float bias = dot(mul(M1, X.xy), Y.xy) * rcp(dot(mul(M2, X.xyw), Y.xyw));
    float scale = dot(mul(M3, X.xy), Y.xy) * rcp(dot(mul(M4, X.xzw), Y.xyw));
    bias *= saturate(SpecularColor.g * 50);
    return mad(SpecularColor, max(0, scale), max(0, bias));
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    if ((flags & 1u) != 0u) {
        uint2 hit_size;
        hit_in.GetDimensions(hit_size.x, hit_size.y);
        float d = hit_in[min(id.xy * hit_size / uint2(width, height), hit_size - 1)].x;
        // Full-res carries a validity sign. In the half-res ray/PDF buffer
        // negative is a miss; the title resolves misses to its 10 km far value.
        hit_out[id.xy] = !isfinite(d) ? 0.0 : all(hit_size == uint2(width, height)) ? min(abs(d), 10000.0)
                            : d < 0.0 ? 10000.0 : min(d, 10000.0);
    }
    if ((flags & 2u) != 0u) {
        float3 c = color_in[id.xy].rgb;
        float3 safe = all(isfinite(c)) ? max(c, 0.0) : float3(0.0, 0.0, 0.0);
        float luma = dot(safe, float3(0.2126, 0.7152, 0.0722));
        reactive_out[id.xy] = saturate((luma - 4.0) / 12.0) * 0.85;
    }
    float4 normal_texel = normals_in[id.xy];
    float3 albedo = albedo_in[id.xy].rgb;
    float3 specular = specular_in[id.xy].rgb;
    if (!any(normal_texel.rgb) && !any(albedo) && !any(specular)) {
        albedo_out[id.xy] = float4(UNWRITTEN, UNWRITTEN, UNWRITTEN, 1.0);
        specular_out[id.xy] = float4(0.0, 0.0, 0.0, 1.0);
        normals_out[id.xy] = float4(0.0, 0.0, 0.0, 0.0);
        return;
    }
#if OCT24
    float3 n = oct24(normal_texel.gba);
#else
    float3 n = normal_texel.rgb;
#endif
    float length_squared = dot(n, n);
    n = length_squared > 1e-12 ? n * rsqrt(length_squared) : float3(0.0, 0.0, 1.0);
#if ROUGH_FROM_NORMALS
    float roughness = saturate(normal_texel[ROUGH_CHANNEL]);
#else
    float roughness = saturate(rough_in[id.xy][ROUGH_CHANNEL]);
#endif
#if GLOSS
    roughness = 1.0 - roughness;
#endif
#if SPECULAR == 2
    float3 x2 = specular * specular;
    specular = x2 * (2.0 - x2);
#endif
    float n_dot_v = nov;
    if (camera != 0) {
        float2 ndc = float2(((float)id.x + 0.5) / width * 2.0 - 1.0, 1.0 - ((float)id.y + 0.5) / height * 2.0);
        float3 ray = normalize(ndc.x / scale_x * right + ndc.y / scale_y * up - back);
        n_dot_v = saturate(dot(n, -ray));
    }
#if SPECULAR != 0
    specular = EnvBRDFApprox2(specular, roughness * roughness, n_dot_v);
#endif
    albedo_out[id.xy] = float4(albedo, 1.0);
    specular_out[id.xy] = float4(specular, 1.0);
    normals_out[id.xy] = float4(n, roughness);
}
"#;

struct Made {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

unsafe impl Send for Made {}
unsafe impl Sync for Made {}

impl Made {
    fn new(device: &ID3D12Device, kinds: Kinds) -> Result<Made, String> {
        let source = format!("{}{SOURCE}", kinds.defines());
        let code = crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .map_err(|e| format!("HLSL compile: {e}"))?;
        // SAFETY: valid compiled DXBC blob containing `[RootSignature(RS)]`.
        unsafe {
            let root: ID3D12RootSignature = device
                .CreateRootSignature(0, &code)
                .map_err(|e| format!("CreateRootSignature: {e}"))?;
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
            Ok(Made { root, pso })
        }
    }
}

fn made(device: &ID3D12Device, kinds: Kinds) -> Result<&'static Made, String> {
    static MADE: OnceLock<Result<(Kinds, Made), String>> = OnceLock::new();
    let entry = MADE.get_or_init(|| {
        let res = Made::new(device, kinds).map(|m| (kinds, m));
        let reactive_mask = reactive_enabled();
        match &res {
            Ok(_) => tracing::info!(?kinds, reactive_mask, "Ray Reconstruction: G-buffer conversion pass ready"),
            Err(why) => tracing::warn!(reactive_mask, "Ray Reconstruction: conversion pass failed: {why}"),
        }
        res
    });
    match entry {
        Ok((k, m)) if *k == kinds => Ok(m),
        Ok((k, _)) => Err(format!("compiled for {k:?}, asked for {kinds:?}")),
        Err(why) => Err(why.clone()),
    }
}

pub(super) struct Input<'a> {
    pub texture: &'a ID3D12Resource,
    pub view_format: u32,
}

pub(super) fn view_format(input: &Input<'_>) -> DXGI_FORMAT {
    // SAFETY: live D3D12 resource.
    let own = unsafe { input.texture.GetDesc() }.Format;
    if super::typeless(own.0 as u32) { DXGI_FORMAT(input.view_format as i32) } else { own }
}

struct Targets {
    size: [u32; 2],
    textures: [ID3D12Resource; 5],
    views: VecDeque<Arc<Views>>,
}

// Immutable after creation. Keeping the input resources also prevents COM address reuse.
struct Views {
    inputs: [ID3D12Resource; 4],
    formats: [u32; 4],
    hit: Option<ID3D12Resource>,
    color: Option<ID3D12Resource>,
    heap: ID3D12DescriptorHeap,
}

unsafe impl Send for Targets {}
static TARGETS: Mutex<Option<Targets>> = Mutex::new(None);

fn create_texture(device: &ID3D12Device, size: [u32; 2], format: DXGI_FORMAT) -> windows::core::Result<ID3D12Resource> {
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: committed texture created in `D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE` (`LAYOUT_SHADER_RESOURCE`).
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(size[0]),
                Height: size[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
            None,
            &mut texture,
        )?;
    }
    texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

fn new_targets(device: &ID3D12Device, size: [u32; 2]) -> Result<Targets, String> {
    let made = (|| -> windows::core::Result<[ID3D12Resource; 5]> {
        Ok([
            create_texture(device, size, FORMAT)?,
            create_texture(device, size, FORMAT)?,
            create_texture(device, size, FORMAT)?,
            create_texture(device, size, HIT_FORMAT)?,
            create_texture(device, size, REACTIVE_FORMAT)?,
        ])
    })()
    .map_err(|e| format!("failed creating {}x{} RR guide textures: {e}", size[0], size[1]))?;
    tracing::info!(?size, "Ray Reconstruction: created 3x RGBA16F + R16F + R8 guide textures");
    Ok(Targets { size, textures: made, views: VecDeque::new() })
}

impl Targets {
    fn views(&mut self, device: &ID3D12Device, inputs: &[Input<'_>; 4], hit: Option<&ID3D12Resource>, color: Option<&ID3D12Resource>) -> Result<Arc<Views>, String> {
        let formats = inputs.each_ref().map(|input| input.view_format);
        if let Some(views) = self.views.iter().find(|views| {
            views.hit.as_ref() == hit && views.color.as_ref() == color
                && views.formats == formats
                && views.inputs.iter().zip(inputs).all(|(texture, input)| texture == input.texture)
        }) {
            static FIRST_REUSE: std::sync::Once = std::sync::Once::new();
            FIRST_REUSE.call_once(|| tracing::info!(
                target: "larp_gpu::host", hit_distance = hit.is_some(), reactive = color.is_some(), "RR guide descriptors reused"
            ));
            return Ok(Arc::clone(views));
        }
        let heap = make_views(device, inputs, hit, color, &self.textures)
            .map_err(|e| format!("failed creating RR guide descriptor heap: {e}"))?;
        let views = Arc::new(Views {
            inputs: inputs.each_ref().map(|input| input.texture.clone()),
            formats, hit: hit.cloned(), color: color.cloned(), heap,
        });
        if self.views.len() == 4 {
            self.views.pop_front();
        }
        self.views.push_back(Arc::clone(&views));
        Ok(views)
    }
}

fn hdr_srv_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_TYPELESS => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        DXGI_FORMAT_R11G11B10_FLOAT => Some(format),
        DXGI_FORMAT_R32G32B32A32_FLOAT | DXGI_FORMAT_R32G32B32A32_TYPELESS => Some(DXGI_FORMAT_R32G32B32A32_FLOAT),
        _ => None,
    }
}

pub(super) fn usable_color(tex: &ID3D12Resource, render: [u32; 2]) -> bool {
    // SAFETY: the live color input is held by the dispatch.
    let d = unsafe { tex.GetDesc() };
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.DepthOrArraySize == 1 && d.SampleDesc.Count == 1
        && d.Width >= u64::from(render[0]) && d.Height >= render[1] && hdr_srv_format(d.Format).is_some()
}

fn make_views(
    device: &ID3D12Device,
    inputs: &[Input<'_>; 4],
    hit: Option<&ID3D12Resource>,
    color: Option<&ID3D12Resource>,
    outputs: &[ID3D12Resource; 5],
) -> windows::core::Result<ID3D12DescriptorHeap> {
    let srv = |format: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
    };
    // SAFETY: creates a private shader-visible heap populated with live resources.
    unsafe {
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 11,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            ..Default::default()
        })?;
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = heap.GetCPUDescriptorHandleForHeapStart();
        let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i * step };
        for (i, input) in inputs.iter().enumerate() {
            device.CreateShaderResourceView(input.texture, Some(&srv(view_format(input))), at(i));
        }
        let hit_format = hit.map_or(DXGI_FORMAT_R16G16_FLOAT, |h| match h.GetDesc().Format {
            DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
            DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
            typed => typed,
        });
        device.CreateShaderResourceView(hit, Some(&srv(hit_format)), at(4));
        let color_format = color.and_then(|c| hdr_srv_format(c.GetDesc().Format)).unwrap_or(FORMAT);
        device.CreateShaderResourceView(color, Some(&srv(color_format)), at(5));
        for (i, output) in outputs.iter().enumerate() {
            let format = match i {
                3 => HIT_FORMAT,
                4 => REACTIVE_FORMAT,
                _ => FORMAT,
            };
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
            };
            device.CreateUnorderedAccessView(output, None, Some(&desc), at(6 + i));
        }
        Ok(heap)
    }
}

fn constants(render: [u32; 2], view: Option<super::View>, hit: bool, reactive: bool) -> [u32; 16] {
    let camera = view.filter(|v| v.scale[0] > 0.0 && v.scale[1] > 0.0);
    let flags = u32::from(hit) | (u32::from(reactive) << 1);
    let mut words = [render[0], render[1], NOV.to_bits(), u32::from(camera.is_some()), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, flags];
    if let Some(v) = camera {
        for (row, axis) in v.view_to_world.iter().take(3).enumerate() {
            words[4 + row * 4..7 + row * 4].copy_from_slice(&[axis[0], axis[1], axis[2]].map(f32::to_bits));
        }
        (words[7], words[11]) = (v.scale[0].to_bits(), v.scale[1].to_bits());
    }
    words
}

fn barriers_for(outputs: &[ID3D12Resource; 5]) -> ([Texture; 5], [Texture; 5]) {
    let pairs: [[Texture; 2]; 5] = std::array::from_fn(|i| srv_to_uav_around(&outputs[i]));
    let to_uav = std::array::from_fn(|i| pairs[i][0]);
    let to_srv = std::array::from_fn(|i| pairs[i][1]);
    (to_uav, to_srv)
}

pub(super) fn record(
    list: &HostList,
    render: [u32; 2],
    kinds: Kinds,
    inputs: &[Input<'_>; 4],
    hit: Option<&ID3D12Resource>,
    color: Option<&ID3D12Resource>,
    view: Option<super::View>,
) -> Result<[ID3D12Resource; 5], String> {
    let Some(host) = crate::host::host() else {
        return Err("host device unavailable".to_owned());
    };
    let made = made(&host.device, kinds)?;
    let (outputs, views) = {
        let mut guard = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
        let targets = match guard.as_mut() {
            Some(targets) if targets.size == render => targets,
            _ => guard.insert(new_targets(&host.device, render)?),
        };
        (targets.textures.clone(), targets.views(&host.device, inputs, hit, color)?)
    };
    let words = constants(render, view, hit.is_some(), color.is_some());
    for tex in &outputs {
        list.keep(tex);
    }
    let heap = &views.heap;

    let (to_uav, to_srv) = barriers_for(&outputs);
    record_textures(&list.list, &to_uav);
    // SAFETY: open command list, private shader-visible heap & compiled root signature/PSO.
    unsafe {
        list.list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.list.SetComputeRootSignature(&made.root);
        list.list.SetPipelineState(&made.pso);
        list.list.SetComputeRoot32BitConstants(0, 16, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, heap.GetGPUDescriptorHandleForHeapStart());
        list.list.Dispatch(render[0].div_ceil(GROUP), render[1].div_ceil(GROUP), 1);
    }
    record_textures(&list.list, &to_srv);
    // Keep even an evicted set alive until this command list retires.
    list.hold(Box::new(views));
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_hlsl_compiles_for_shared_and_separate_roughness() {
        let default = super::super::BUILT_IN;
        for (text, shared, channel) in [
            (default.to_owned(), true, 0),
            (default.replace("1gloss", "3gloss"), false, 0),
            (default.replace("1oct24", "1").replace("1gloss", "1a"), true, 3),
        ] {
            let kinds = Kinds::of(&Map::parse(&text).unwrap());
            assert_eq!((kinds.rough_from_normals, kinds.rough_channel), (shared, channel));
            let source = format!("{}{SOURCE}", kinds.defines());
            let code = crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .expect("RR convert HLSL must compile under FXC cs_5_1");
            assert!(!code.is_empty());
        }
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn rr_views_reuse_only_identical_bindings() {
        let mut device = None;
        unsafe { D3D12CreateDevice(None, windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();
        let mut targets = new_targets(&device, [16, 16]).unwrap();
        let texture = create_texture(&device, [16, 16], FORMAT).unwrap();
        let mut inputs = std::array::from_fn(|_| Input { texture: &texture, view_format: FORMAT.0 as u32 });
        let first = targets.views(&device, &inputs, None, None).unwrap();
        assert!(Arc::ptr_eq(&first, &targets.views(&device, &inputs, None, None).unwrap()));
        let color = create_texture(&device, [16, 16], FORMAT).unwrap();
        let with_color = targets.views(&device, &inputs, None, Some(&color)).unwrap();
        assert!(!Arc::ptr_eq(&first, &with_color));
        assert!(Arc::ptr_eq(&with_color, &targets.views(&device, &inputs, None, Some(&color)).unwrap()));
        let hit = create_texture(&device, [8, 8], DXGI_FORMAT_R16G16_FLOAT).unwrap();
        assert!(!Arc::ptr_eq(&first, &targets.views(&device, &inputs, Some(&hit), None).unwrap()));
        for _ in 0..4 {
            let other = create_texture(&device, [16, 16], FORMAT).unwrap();
            let changed = std::array::from_fn(|_| Input { texture: &other, view_format: FORMAT.0 as u32 });
            let next = targets.views(&device, &changed, None, None).unwrap();
            assert!(!Arc::ptr_eq(&first, &next));
        }
        assert_eq!(targets.views.len(), 4);
        let again = targets.views(&device, &inputs, None, None).unwrap();
        assert_ne!(again.heap, first.heap);
        inputs[0].view_format = DXGI_FORMAT_UNKNOWN.0 as u32;
        assert!(!Arc::ptr_eq(&again, &targets.views(&device, &inputs, None, None).unwrap()));
    }

    #[test]
    fn oct24_extracts_x_from_low_12_bits_and_y_from_high_12_bits() {
        assert!(SOURCE.contains("float2((float)(p & 0xfff), (float)((p >> 12) & 0xfff))"));
        let decode = |gba: [u8; 3]| -> [f32; 3] {
            let p = u32::from(gba[0]) | (u32::from(gba[1]) << 8) | (u32::from(gba[2]) << 16);
            let ex = (p & 0xfff) as f32 / 2047.5 - 1.0;
            let ey = ((p >> 12) & 0xfff) as f32 / 2047.5 - 1.0;
            let mut n = [ex, ey, 1.0 - ex.abs() - ey.abs()];
            let t = (-n[2]).clamp(0.0, 1.0);
            n[0] -= if n[0] >= 0.0 { t } else { -t };
            n[1] -= if n[1] >= 0.0 { t } else { -t };
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            [n[0] / len, n[1] / len, n[2] / len]
        };
        let xq = 3071u32; // ~+0.5 in [0, 4095]
        let yq = 1024u32; // ~-0.5 in [0, 4095]
        let p = xq | (yq << 12);
        let gba = [(p & 0xff) as u8, ((p >> 8) & 0xff) as u8, ((p >> 16) & 0xff) as u8];
        let n = decode(gba);
        assert!(n[0] > 0.4 && n[1] < -0.4 && n[2] < 0.1);
    }
}
