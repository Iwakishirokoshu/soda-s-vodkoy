//! HDR-aware compositor and MRT shader used only by Parallel Streamline.
//! The shared plane compositor and its shaders stay on the upstream path.
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use crate::planes::{aspect_viewport, exposure_ev};

// Streamline's two-source compositor writes color, HUDless and UI alpha
// with identical geometry, exposure and color encoding. The default HDR
// path follows upstream planes.rs. The opt-in linear-light composition
// follows Darner's compose.rs at
// 8758f2b32103ee0ffb894b66861fc922b7794788 (GPL-3.0-or-later).
const CONSTANTS: u32 = 22;

fn linear_hdr_composition() -> bool {
    static LINEAR: OnceLock<bool> = OnceLock::new();
    *LINEAR.get_or_init(|| {
        let linear = std::env::var("LARP_PARALLEL_HDR_COMPOSITION")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("linear"));
        tracing::info!(
            mode = if linear { "linear" } else { "upstream" },
            "Parallel Streamline: HDR composition"
        );
        linear
    })
}

const COMPOSITE_SOURCE: &str = r#"
// PS variants define these to compile out uniform color-space branches.
// The vertex shader is built from the same source without specialization.
#ifndef OUTPUT_SPACE
#define OUTPUT_SPACE output_space
#define SCENE_SPACE scene_space
#define OVERLAY_SPACE overlay_space
#define HAS_OVERLAY has_overlay
#endif
#ifndef UPSTREAM_HDR
#define UPSTREAM_HDR 0
#endif
Texture2D<float4> scene : register(t0);
Texture2D<float4> overlay : register(t1);
SamplerState stretch : register(s0);
cbuffer Params : register(b0) {
    float4 scene_source;
    float4 scene_place;
    float4 overlay_source;
    float4 overlay_place;
    uint has_overlay;
    uint scene_space;
    uint overlay_space;
    uint output_space;
    float exposure_mul;
    float paper_white_nits;
};
struct Corner {
    float4 at : SV_Position;
    float2 uv : TEXCOORD0;
};
Corner corner(uint i : SV_VertexID) {
    Corner c;
    c.uv = float2(float(i & 1), float(i >> 1)) * 2.0;
    c.at = float4(c.uv.x * 2.0 - 1.0, 1.0 - c.uv.y * 2.0, 0.0, 1.0);
    return c;
}
float4 sample_plane(Texture2D<float4> tex, float4 source, float4 place, float2 uv) {
    float2 position = (uv - place.xy) / (place.zw - place.xy);
    if (any(position < 0) || any(position > 1)) return 0;
    float2 sample_uv = lerp(source.xy, source.zw, position);
    if (any(source.xy != 0) || any(source.zw != 1)) {
        uint width, height;
        tex.GetDimensions(width, height);
        float2 half_texel = 0.5 / float2(width, height);
        sample_uv = clamp(sample_uv, source.xy + half_texel, source.zw - half_texel);
    }
    return tex.SampleLevel(stretch, sample_uv, 0);
}
// Keep NaNs from becoming black highlights. Float/scRGB values retain their
// finite range, including negative wide-gamut values and values above one.
float clean1(float value) {
    return (asuint(value) & 0x7fffffffu) > 0x7f800000u ? 1.0 : saturate(value);
}
float3 clean(float3 value) {
    return float3(clean1(value.r), clean1(value.g), clean1(value.b));
}
float finite1(float value) {
    uint bits = asuint(value) & 0x7fffffffu;
    if (bits > 0x7f800000u) return 1.0;
    if (bits == 0x7f800000u) return value < 0 ? -65504.0 : 65504.0;
    return value;
}
float3 finite_color(float3 value) {
    return float3(finite1(value.r), finite1(value.g), finite1(value.b));
}
float3 pq_to_linear(float3 pq) {
    float3 p = pow(clean(pq), 1.0 / 78.84375);
    float3 numerator = max(p - 0.8359375, 0.0);
    float3 denominator = max(18.8515625 - 18.6875 * p, 1e-6);
    return pow(numerator / denominator, 1.0 / 0.1593017578125) * 10000.0;
}
float3 linear_to_pq(float3 nits) {
    float3 p = pow(saturate(nits / 10000.0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), 78.84375);
}
static const float3x3 BT709_TO_BT2020 = {
    0.6274039, 0.3292830, 0.0433131,
    0.0690973, 0.9195404, 0.0113623,
    0.0163914, 0.0880133, 0.8955953,
};
static const float3x3 BT2020_TO_BT709 = {
     1.6604910, -0.5876411, -0.0728499,
    -0.1245505,  1.1328999, -0.0083494,
    -0.0181508, -0.1005789,  1.1187297,
};
// The working space is linear BT.709 with 1.0 = 80 nits, as in scRGB.
float3 decode_color(float3 value, uint space) {
    if (space == 12u) return mul(BT2020_TO_BT709, pq_to_linear(value)) / 80.0;
    if (space == 1u) return finite_color(value);
    return pow(clean(value), 2.2) * (paper_white_nits / 80.0);
}
float3 encode_color(float3 value) {
    if (OUTPUT_SPACE == 12u) return linear_to_pq(mul(BT709_TO_BT2020, value) * 80.0);
    if (OUTPUT_SPACE == 1u) return finite_color(value);
    return pow(saturate(value * (80.0 / paper_white_nits)), 1.0 / 2.2);
}
struct Composite {
    float4 color : SV_Target0;
    float4 hudless : SV_Target1;
    float ui_alpha : SV_Target2;
};
Composite compose(Corner c) {
    float4 s = sample_plane(scene, scene_source, scene_place, c.uv);
    float4 o = HAS_OVERLAY != 0u
        ? sample_plane(overlay, overlay_source, overlay_place, c.uv) : 0;
    float alpha = clean1(o.a);
    Composite result;
    result.ui_alpha = alpha;
#if UPSTREAM_HDR
    // Match planes.rs: the HDR10 scene is already PQ / BT.2020.
    // Decode and encode it only when an exposure adjustment is requested.
    float3 background_pq = s.rgb;
    if (SCENE_SPACE == 12u) {
        if (exposure_mul != 1.0) {
            background_pq = linear_to_pq(pq_to_linear(background_pq) * exposure_mul);
        }
    } else {
        // A scene-only capture in another encoding still needs conversion
        // to the HDR10 format of the back buffer.
        background_pq = encode_color(decode_color(s.rgb, SCENE_SPACE) * exposure_mul);
    }
    result.hudless = float4(background_pq, 1);
    if (HAS_OVERLAY == 0u) {
        result.color = result.hudless;
        return result;
    }
    // Upstream draws the scene into an R10G10B10A2_UNORM render target
    // before blending. Match that intermediate RGB quantization in MRT.
    background_pq = round(saturate(background_pq) * 1023.0) / 1023.0;
    // Preserve upstream's premultiplied PQ-space blend, including RGB
    // contributions from pixels with zero alpha. A black UI sample needs
    // no per-pixel transfer function or gamut conversion.
    float3 ui_pq = linear_to_pq(float3(0.0, 0.0, 0.0));
    [branch] if (any(o.rgb != 0.0)) {
        float3 lin709 = pow(saturate(o.rgb), 2.2);
        ui_pq = linear_to_pq(mul(BT709_TO_BT2020, lin709) * paper_white_nits);
    }
    result.color = float4(saturate(ui_pq + background_pq * (1.0 - alpha)), 1);
    return result;
#else
    if (OUTPUT_SPACE == 0u && SCENE_SPACE == 0u && OVERLAY_SPACE == 0u) {
        // Preserve SDR's premultiplied display-space blend and exposure.
        if (exposure_mul != 1.0) {
            float3 scene_linear = pow(max(s.rgb, 0.0), 2.2) * exposure_mul;
            s.rgb = pow(clean(scene_linear), 1.0 / 2.2);
        }
        result.hudless = float4(clean(s.rgb), 1);
        result.color = float4(clean(o.rgb + s.rgb * (1.0 - alpha)), 1);
        return result;
    }
    float3 background = decode_color(s.rgb, SCENE_SPACE) * exposure_mul;
    result.hudless = float4(encode_color(background), 1);
    // Most scene pixels have no UI coverage. Reuse the already encoded
    // HUDless value and avoid both the foreground decode and second encode.
    [branch] if (alpha == 0.0) {
        result.color = result.hudless;
        return result;
    }
    // Decode straight colour, then apply coverage in linear light.
    float3 foreground = decode_color(o.rgb / alpha, OVERLAY_SPACE);
    result.color = float4(encode_color(foreground * alpha + background * (1.0 - alpha)), 1);
    return result;
#endif
}
float4 texel(Corner c) : SV_Target {
    return compose(c).color;
}
Composite frame_generation(Corner c) {
    return compose(c);
}
"#;

#[derive(Clone, Copy)]
pub(crate) struct Plane<'a> {
    pub(crate) texture: &'a ID3D12Resource,
    pub(crate) format: DXGI_FORMAT,
    pub(crate) color_space: Option<u32>,
}

impl Plane<'_> {
    fn color_space(self, output_space: u32) -> u32 {
        source_color_space(self.format, self.color_space, output_space)
    }
}

fn source_color_space(format: DXGI_FORMAT, color_space: Option<u32>, output_space: u32) -> u32 {
    match color_space {
        Some(space @ (0 | 1 | 12)) => space,
        _ if output_space == 0 => 0,
        _ if format == DXGI_FORMAT_R10G10B10A2_UNORM => 12,
        _ if matches!(format.0, 10 | 26 | 67) => 1,
        _ => 0,
    }
}

/// Device-wide pipelines contain no per-frame descriptors or resources.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PipelineKey {
    format: i32,
    frame_generation: bool,
    scene_space: u32,
    overlay_space: Option<u32>,
    output_space: u32,
    upstream_hdr: bool,
}

impl PipelineKey {
    fn shader_source(self) -> String {
        format!(
            "#define SCENE_SPACE {}u\n#define OVERLAY_SPACE {}u\n#define OUTPUT_SPACE {}u\n#define HAS_OVERLAY {}u\n#define UPSTREAM_HDR {}\n{}",
            self.scene_space, self.overlay_space.unwrap_or(0), self.output_space,
            u32::from(self.overlay_space.is_some()), u32::from(self.upstream_hdr), COMPOSITE_SOURCE,
        )
    }
}

struct CompositePass {
    root: ID3D12RootSignature,
    vertex: Vec<u8>,
    made: Mutex<Vec<(PipelineKey, Option<ID3D12PipelineState>)>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for CompositePass {}
// SAFETY: as above.
unsafe impl Sync for CompositePass {}

fn composite_pass(device: &ID3D12Device) -> Option<&'static CompositePass> {
    static PASS: OnceLock<Option<CompositePass>> = OnceLock::new();
    PASS.get_or_init(|| match CompositePass::new(device) {
        Ok(pass) => Some(pass),
        Err(error) => {
            tracing::warn!(%error, "present planes: could not create the compositor");
            None
        }
    }).as_ref()
}

impl CompositePass {
    fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        let vertex = crate::host::compile(COMPOSITE_SOURCE, windows::core::s!("corner"), windows::core::s!("vs_5_1"))?;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 2,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: D3D12_DESCRIPTOR_RANGE_OFFSET_APPEND,
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: CONSTANTS,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            },
        ];
        let sampler = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            NumStaticSamplers: 1,
            pStaticSamplers: &sampler,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        // SAFETY: the signature description and serialized bytes remain live
        // throughout each call.
        unsafe {
            let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            let root = device.CreateRootSignature(0, bytes)?;
            Ok(Self { root, vertex, made: Mutex::default() })
        }
    }

    fn pipeline(&self, device: &ID3D12Device, key: PipelineKey) -> Option<ID3D12PipelineState> {
        let mut made = self.made.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((_, pipeline)) = made.iter().find(|entry| entry.0 == key) {
            return pipeline.clone();
        }
        let pipeline = match self.make(device, key) {
            Ok(pipeline) => Some(pipeline),
            Err(error) => {
                tracing::warn!(%error, format = key.format, "present planes: could not create the composite pipeline");
                None
            }
        };
        made.push((key, pipeline.clone()));
        pipeline
    }

    fn make(&self, device: &ID3D12Device, key: PipelineKey) -> windows::core::Result<ID3D12PipelineState> {
        use windows::core::s;
        let format = DXGI_FORMAT(key.format);
        let frame_generation = key.frame_generation;
        let entry = if frame_generation { s!("frame_generation") } else { s!("texel") };
        let ps = crate::host::compile(&key.shader_source(), entry, s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blending = D3D12_BLEND_DESC::default();
        blending.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let mut targets = [DXGI_FORMAT_UNKNOWN; 8];
        targets[0] = format;
        if frame_generation {
            targets[1] = format;
            targets[2] = DXGI_FORMAT_R8_UNORM;
        }
        // SAFETY: the description points at live shaders and root signature.
        unsafe {
            device.CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&self.root),
                VS: code(&self.vertex),
                PS: code(&ps),
                BlendState: blending,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: if frame_generation { 3 } else { 1 },
                RTVFormats: targets,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            })
        }
    }
}

/// Owned by one presenter command-list slot. Reuse only after its previous
/// GPU submission completes; every draw within a submission gets distinct SRVs.
pub(crate) struct Composer {
    views: ID3D12DescriptorHeap,
    step: u32,
    sources: Vec<ID3D12Resource>,
}

/// Outputs of the same scene/UI draw, in the back buffer's coordinates.
/// Both textures rest in NON_PIXEL_SHADER_RESOURCE between submissions.
#[derive(Clone, Copy)]
pub(crate) struct FrameGenerationTargets<'a> {
    pub hudless: &'a ID3D12Resource,
    pub ui_alpha: &'a ID3D12Resource,
}

impl Composer {
    pub(crate) fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        // SAFETY: a new descriptor heap owned by this command-list slot.
        unsafe {
            Ok(Self {
                views: device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 2,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })?,
                step: device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
                sources: Vec::new(),
            })
        }
    }

    /// Compose readable source planes into `back`, already in render-target
    /// state. The slot retains its sources until its GPU submission completes.
    /// A failed allocation or pipeline returns false before recording any draw.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        size: [u32; 2],
        format: DXGI_FORMAT,
        output_color_space: DXGI_COLOR_SPACE_TYPE,
        base: Plane<'_>,
        overlays: &[Plane<'_>],
        frame_generation: Option<FrameGenerationTargets<'_>>,
    ) -> bool {
        if size.contains(&0) || !matches!(output_color_space.0, 0 | 1 | 12) || overlays.len() > 1
            || (frame_generation.is_some() && overlays.len() != 1)
        {
            return false;
        }
        let Some(pass) = composite_pass(&host.device) else { return false };
        let output_space = output_color_space.0 as u32;
        let key = PipelineKey {
            format: format.0,
            frame_generation: frame_generation.is_some(),
            scene_space: base.color_space(output_space),
            overlay_space: overlays.first().map(|plane| plane.color_space(output_space)),
            output_space,
            upstream_hdr: output_space == 12 && !linear_hdr_composition(),
        };
        let Some(pipeline) = pass.pipeline(&host.device, key) else { return false };
        self.sources.clear();
        self.sources.push(base.texture.clone());
        self.sources.extend(overlays.iter().map(|plane| plane.texture.clone()));
        if let Some(targets) = frame_generation {
            self.sources.extend([targets.hudless.clone(), targets.ui_alpha.clone()]);
            // SAFETY: the caller exclusively leases both outputs for this draw.
            unsafe {
                list.ResourceBarrier(&[targets.hudless, targets.ui_alpha].map(|texture| {
                    crate::host::transition(texture, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)
                }));
            }
        }
        self.draw(host, list, pass, &pipeline, back, size, output_color_space.0 as u32,
            base, overlays.first().copied(), exposure_ev().exp2(), frame_generation);
        if let Some(targets) = frame_generation {
            // SAFETY: the draw has finished writing the two tagged outputs.
            unsafe {
                list.ResourceBarrier(&[targets.hudless, targets.ui_alpha].map(|texture| {
                    crate::host::transition(texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)
                }));
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        pass: &CompositePass,
        pipeline: &ID3D12PipelineState,
        back: &ID3D12Resource,
        size: [u32; 2],
        output_space: u32,
        base: Plane<'_>,
        overlay: Option<Plane<'_>>,
        exposure: f32,
        frame_generation: Option<FrameGenerationTargets<'_>>,
    ) {
        let mut constants = [0u32; CONSTANTS as usize];
        // SAFETY: this slot owns its heap and these sources remain live until
        // the caller's submission completes.
        unsafe {
            let start = self.views.GetCPUDescriptorHandleForHeapStart();
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: self.views.GetGPUDescriptorHandleForHeapStart().ptr,
            };
            for (index, plane) in [Some(base), overlay].into_iter().enumerate() {
                let cpu = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + index * self.step as usize };
                let (texture, format) = plane.map_or((None, DXGI_FORMAT_R8G8B8A8_UNORM), |plane| (Some(plane.texture), plane.format));
                let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
                    },
                };
                host.device.CreateShaderResourceView(texture, Some(&view), cpu);
                crate::shows::wrote(cpu, texture, "as a pass's view of a plane");
                if let Some(plane) = plane {
                    let desc = plane.texture.GetDesc();
                    let mut uv = [0.0f32, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0];
                    if index == 1 && !crate::hud_layout::active()
                        && larp_core::NATIVE_OUTPUT.get() == Some(&(size[0], size[1]))
                        && desc.Height > 0 && desc.Width * 9 == u64::from(desc.Height) * 16
                    {
                        let width = (size[1] as f32 * 16.0 / 9.0) / size[0] as f32;
                        uv[4] = (1.0 - width) * 0.5;
                        uv[6] = (1.0 + width) * 0.5;
                    }
                    for (offset, value) in uv.into_iter().enumerate() {
                        constants[index * 8 + offset] = value.to_bits();
                    }
                }
            }
            constants[16] = u32::from(overlay.is_some());
            constants[17] = base.color_space(output_space);
            constants[18] = overlay.map_or(0, |plane| plane.color_space(output_space));
            constants[19] = output_space;
            constants[20] = exposure.to_bits();
            constants[21] = crate::hdr::paper_white().to_bits();
            let target = host.rtv(0, Some(back), None);
            let mut targets = [target; 3];
            let target_count = if let Some(outputs) = frame_generation {
                targets[1] = host.rtv(1, Some(outputs.hudless), None);
                targets[2] = host.rtv(2, Some(outputs.ui_alpha), None);
                3
            } else {
                1
            };
            let window_viewport = aspect_viewport(size);
            if window_viewport.is_some() {
                list.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0], None);
                if frame_generation.is_some() {
                    list.ClearRenderTargetView(targets[1], &[0.0, 0.0, 0.0, 1.0], None);
                    list.ClearRenderTargetView(targets[2], &[0.0; 4], None);
                }
            }
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRootSignature(&pass.root);
            list.SetPipelineState(pipeline);
            list.SetGraphicsRootDescriptorTable(0, gpu);
            list.SetGraphicsRoot32BitConstants(1, CONSTANTS, constants.as_ptr().cast(), 0);
            list.OMSetRenderTargets(target_count, Some(targets.as_ptr()), false, None);
            list.RSSetViewports(&[window_viewport.unwrap_or(D3D12_VIEWPORT {
                Width: size[0] as f32,
                Height: size[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            })]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size[0] as i32, bottom: size[1] as i32 }]);
            list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.DrawInstanced(3, 1, 0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::s;

    #[test]
    fn hdr_composition_shader_variants_compile() {
        crate::host::compile(COMPOSITE_SOURCE, s!("corner"), s!("vs_5_1"))
            .expect("composition vertex shader");
        for upstream_hdr in [true, false] {
            for (scene_space, overlay_space, frame_generation) in [
                (12, Some(0), true),
                (12, None, false),
                (1, None, false),
            ] {
                let key = PipelineKey {
                    format: DXGI_FORMAT_R10G10B10A2_UNORM.0,
                    frame_generation,
                    scene_space,
                    overlay_space,
                    output_space: 12,
                    upstream_hdr,
                };
                let entry = if frame_generation { s!("frame_generation") } else { s!("texel") };
                crate::host::compile(&key.shader_source(), entry, s!("ps_5_1"))
                    .unwrap_or_else(|error| panic!("HDR composition: upstream={upstream_hdr}, scene={scene_space}, MRT={frame_generation}: {error}"));
            }
        }
    }
}
