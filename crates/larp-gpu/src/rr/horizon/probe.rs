use super::*;
use std::sync::atomic::AtomicUsize;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

// Addresses are only compared with the live RTV. Never dereference a remembered address.
static LAST: AtomicUsize = AtomicUsize::new(0);
static PREVIOUS: AtomicUsize = AtomicUsize::new(0);
pub(crate) fn observe(host_address: usize) {
    PREVIOUS.store(LAST.swap(host_address, AcqRel), Release);
}
static GPU: AtomicU64 = AtomicU64::new(0);
pub(super) static DISK: AtomicU64 = AtomicU64::new(0);
pub(super) fn pending() -> bool {
    GPU.load(Relaxed) != 0
}
const STEP: u32 = 16;
fn rows(top: u32, bottom: u32) -> u32 {
    (bottom - top).div_ceil(STEP)
}
fn admit(slots: &mut [u64; BUCKETS], us: u128, n: u64) -> bool {
    let Some(x) = slots.get_mut((us / (BUCKET_MS as u128 * 1000)) as usize) else {
        return false;
    };
    if n > (256 * MIB).saturating_sub(*x) {
        return false;
    }
    *x += n;
    true
}

pub(crate) struct Pair {
    clip: Arc<Clip>,
    tex: ID3D12Resource,
    buf: ID3D12Resource,
    lease: Lease,
    w: u32,
    h: u32,
    top: u32,
    bottom: u32,
    nrows: u32,
    pitch: u32,
    layout: u32,
    fmt: i32,
    id: u64,
    f: u64,
    us: u128,
    ph: &'static str,
    name: String,
}
fn record_rows(
    list: &ID3D12GraphicsCommandList,
    tex: &ID3D12Resource,
    buf: &ID3D12Resource,
    w: u32,
    top: u32,
    nrows: u32,
    pitch: u32,
    layout: u32,
    fmt: i32,
    second: bool,
) {
    let [mut to, mut back] = barriers::around(tex, [0; 6], layout, barriers::ACCESS_COPY_SOURCE);
    // The surrounding graphics command uses this exact resource as an RTV.
    to.access[0] = D3D12_BARRIER_ACCESS_RENDER_TARGET.0 as u32;
    back.access[1] = to.access[0];
    barriers::record_textures(list, &[to]);
    let footprint = D3D12_SUBRESOURCE_FOOTPRINT {
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(fmt),
        Width: w,
        Height: nrows * 2,
        Depth: 1,
        RowPitch: pitch,
    };
    unsafe {
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buf),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: footprint,
                },
            },
        };
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(tex),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        for i in 0..nrows {
            let y = top + i * STEP;
            let b = D3D12_BOX {
                left: 0,
                right: w,
                top: y,
                bottom: y + 1,
                front: 0,
                back: 1,
            };
            list.CopyTextureRegion(
                &dst,
                0,
                i + if second { nrows } else { 0 },
                0,
                &src,
                Some(&b),
            );
        }
    }
    barriers::record_textures(list, &[back]);
}
impl Pair {
    fn sample(&self, list: &HostList, second: bool) {
        record_rows(
            &list.list,
            &self.tex,
            &self.buf,
            self.w,
            self.top,
            self.nrows,
            self.pitch,
            self.layout,
            self.fmt,
            second,
        )
    }
    pub(crate) fn after(self, list: &HostList) {
        self.sample(list, true);
        let Self {
            clip,
            buf,
            lease,
            w,
            h,
            top,
            bottom,
            nrows,
            pitch,
            layout,
            fmt,
            id,
            f,
            us,
            ph,
            name,
            tex,
        } = self;
        clip.note_at(f,format_args!("copy\t{name} dispatch=0 phase={ph} resource={:p} layout={layout} format={fmt} size={w}x{} roi=0,0,{w}x{}",tex.as_raw(),2*nrows,2*nrows));
        let meta = format!(
            "{f}\t{us}\t{}\t{id}\tprobe-pair\t0\t{ph}\t{:p}\t{fmt}\t{w}x{h}\t{top}..{bottom}/{STEP}x2\t{name}",
            list.id(),
            tex.as_raw()
        );
        list.push_horizon(Image {
            clip,
            buf,
            pitch: pitch as usize,
            offset: 0,
            lease,
            meta,
            name,
            fmt,
            bpp: 8,
            w,
            h: 2 * nrows,
            top: 0,
            bottom: 2 * nrows,
            overview: false,
        });
    }
}
pub(crate) fn before(
    list: &HostList,
    targets: &[usize],
    pipeline: This,
    op: impl FnOnce() -> String,
) -> Option<Pair> {
    let ph = phase();
    if !matches!(phase_id(ph), 11 | 13 | 14) {
        return None;
    }
    let clip = current()?;
    let (a, b) = (LAST.load(Acquire), PREVIOUS.load(Acquire));
    let host = targets
        .iter()
        .filter_map(|&t| crate::resource::host_copy_made(t as This))
        .find(|t| {
            let p = t.texture.as_raw() as usize;
            p == a || p == b
        })?;
    let tex = &host.texture;
    let ds = unsafe { tex.GetDesc() };
    let f = frame();
    let us = clip.start.elapsed().as_micros();
    let id = SEQ.fetch_add(1, Relaxed);
    let name = format!("f{f:06}-l{}-e{id}-probe-pair", list.id());
    let skip = |why: &str| {
        clip.miss.fetch_add(1, Relaxed);
        clip.note_at(
            f,
            format_args!(
                "skip\t{name} phase={ph} resource={:p} reason={why}",
                tex.as_raw()
            ),
        );
        None
    };
    if ds.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || ds.Width == 0
        || ds.Width > 8192
        || ds.Height == 0
        || ds.Height > 8192
        || ds.SampleDesc.Count != 1
        || ds.DepthOrArraySize != 1
        || ds.MipLevels != 1
        || !matches!(ds.Format.0, 9 | 10)
    {
        return skip("unsupported RTV shape or format");
    }
    // One concrete render target, immediately adjacent to a real draw. A non-simultaneous
    // texture used as RTV requires RENDER_TARGET layout. For simultaneous-access resources
    // the common layout may be used, so do not guess from the output binding alone.
    let layout = if let Some(rest) = host.rest() {
        barriers::state_layout(if rest & 4 != 0 { rest } else { 4 })
    } else if ds
        .Flags
        .contains(D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS)
    {
        match list.layout_now(&host) {
            Some(x @ (0 | 2)) => x,
            _ => return skip("ambiguous simultaneous RTV layout"),
        }
    } else {
        2
    };
    if !matches!(layout, 0 | 2) {
        return skip("unsupported RTV layout");
    }
    let (w, h) = (ds.Width as u32, ds.Height);
    let rect = band(w, h);
    let nrows = rows(rect.top, rect.bottom);
    let pitch = (w * 8).next_multiple_of(256);
    let n = u64::from(pitch) * u64::from(2 * nrows);
    let Some(lease) = Lease::take(&GPU, n.max(65536), 768 * MIB) else {
        return skip("paired readback pool full");
    };
    if !admit(&mut lock(&clip.probe_budget), us, n) {
        return skip("paired readback time slice exhausted");
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: n,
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
    let mut buf = None;
    if unsafe {
        crate::host::host()?.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut buf,
        )
    }
    .is_err()
    {
        return skip("paired readback allocation failed");
    }
    let buf = buf?;
    crate::hostmem::committed(crate::hostmem::Pool::Diagnostics, &heap, &buf);
    let stages = crate::pipeline::host_pipeline(pipeline)
        .map(|p| {
            p.stages
                .iter()
                .map(|s| format!("{}:{}", s.shader.stage, s.shader.hash))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    clip.note_at(
        f,
        format_args!(
            "probe-begin\t{name} list={} phase={ph} resource={:p} size={w}x{h} y0={} step={STEP} rows_per_plane={nrows} planes=before,after stages={stages} op={}",
            list.id(),
            tex.as_raw(),rect.top,
            op()
        ),
    );
    list.keep(tex);
    list.keep(&buf);
    let p = Pair {
        clip,
        tex: tex.clone(),
        buf,
        lease,
        w,
        h,
        top: rect.top,
        bottom: rect.bottom,
        nrows,
        pitch,
        layout,
        fmt: ds.Format.0,
        id,
        f,
        us,
        ph,
        name,
    };
    p.sample(list, false);
    Some(p)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_pair_rows() {
        for (top, bottom) in [(0, 1), (369, 826), (40, 72)] {
            let n = rows(top, bottom);
            assert!(top + (n - 1) * STEP < bottom && top + n * STEP >= bottom);
            assert_eq!((top..bottom).step_by(STEP as usize).count(), n as usize);
        }
    }
    #[test]
    fn pair_budget_reserved_once() {
        let mut s = [0; BUCKETS];
        for t in 0..BUCKETS {
            let us = t as u128 * 50000;
            assert!(admit(&mut s, us, 256 * MIB));
            assert!(!admit(&mut s, us, 1));
        }
        assert!(!admit(&mut s, 2000000, 1));
    }
}

#[cfg(test)]
mod gpu_test {
    use super::*;
    use windows::Win32::Graphics::{Direct3D::D3D_FEATURE_LEVEL_12_0, Dxgi::Common::*};
    #[test]
    #[ignore = "requires a Windows D3D12 adapter with enhanced barriers"]
    fn native_pair_preserves_rows_and_restores_rtv() {
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
            let device = device.unwrap();
            let q: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let a: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let l: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None)
                .unwrap();
            let make = |ty, desc: &D3D12_RESOURCE_DESC, state| {
                let hp = D3D12_HEAP_PROPERTIES {
                    Type: ty,
                    ..Default::default()
                };
                let mut obj: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut obj)
                    .unwrap();
                obj.unwrap()
            };
            let (w, h, top, nrows, pitch) = (65, 64, 5, 3, 768);
            let sd = DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            };
            let tex = make(
                D3D12_HEAP_TYPE_DEFAULT,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: w as u64,
                    Height: h,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                    SampleDesc: sd,
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            );
            let bytes = (2 * nrows * pitch) as usize;
            let buf = make(
                D3D12_HEAP_TYPE_READBACK,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes as u64,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: sd,
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
            );
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let rtv = heap.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&tex, None, rtv);
            l.ClearRenderTargetView(rtv, &[1., 0., 0., 1.], None);
            record_rows(&l, &tex, &buf, w, top, nrows, pitch, 2, 10, false);
            let r = windows::Win32::Foundation::RECT {
                left: 4,
                top: 21,
                right: 9,
                bottom: 22,
            };
            l.ClearRenderTargetView(rtv, &[0., 1., 0., 1.], Some(&[r]));
            record_rows(&l, &tex, &buf, w, top, nrows, pitch, 2, 10, true);
            l.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            q.ExecuteCommandLists(&[Some(l.cast().unwrap())]);
            q.Signal(&fence, 1).unwrap();
            let at = Instant::now();
            while fence.GetCompletedValue() < 1 {
                assert!(at.elapsed() < Duration::from_secs(8));
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_ne!(fence.GetCompletedValue(), u64::MAX);
            let mut ptr = std::ptr::null_mut();
            buf.Map(
                0,
                Some(&D3D12_RANGE {
                    Begin: 0,
                    End: bytes,
                }),
                Some(&mut ptr),
            )
            .unwrap();
            let data = std::slice::from_raw_parts(ptr.cast::<u16>(), bytes / 2);
            for y in 0..2 * nrows {
                for x in 0..w {
                    let i = (y * pitch / 2 + x * 4) as usize;
                    assert_eq!(
                        &data[i..i + 4],
                        if y == nrows + 1 && (4..9).contains(&x) {
                            &[0, 0x3c00, 0, 0x3c00]
                        } else {
                            &[0x3c00, 0, 0, 0x3c00]
                        }
                    );
                }
            }
            buf.Unmap(0, Some(&D3D12_RANGE::default()));
        }
    }
}
