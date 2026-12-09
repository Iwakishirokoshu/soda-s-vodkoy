//! One native RR evaluation, before frame generation. No GPU work without a request.
use crate::{barriers, host::HostList, object::This};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Graphics::Direct3D12::*;

static REQUEST: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
fn control_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os("LARP_RR_CAPTURE_DIR")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    })
    .as_ref()
}
pub(crate) fn arm() {
    REQUEST.store(true, Ordering::Release);
}
pub(crate) struct Token {
    dispatch: u64,
}
impl Drop for Token {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}
pub(crate) fn request(dispatch: u64) -> Option<Token> {
    // Optional hands-free trigger in a diagnostic run, no file polling in normal runs.
    if dispatch.is_multiple_of(60)
        && let Some(d) = control_dir()
        && std::fs::remove_file(d.join("capture-next")).is_ok()
    {
        arm();
    }
    if !REQUEST.load(Ordering::Acquire)
        || BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return None;
    }
    REQUEST.store(false, Ordering::Release);
    Some(Token { dispatch })
}

struct Plane {
    buffer: ID3D12Resource,
    pitch: usize,
    offset: usize,
    size: [u32; 2],
    format: i32,
    bpp: usize,
}
struct Info {
    token: Token,
    exposure: f32,
    jitter: [f32; 2],
    hit: bool,
}
pub(crate) struct Before {
    info: Info,
    input: Plane,
    mask: Plane,
    out: ID3D12Resource,
    out_layout: u32,
    output_size: [u32; 2],
}
pub(crate) struct Recorded {
    info: Info,
    planes: [Plane; 3],
    reset: bool,
}

pub(super) fn size_of_pixel(f: i32) -> Option<usize> {
    match f {
        1 | 2 => Some(16),
        9 | 10 => Some(8),
        26 | 24 | 28 | 87 => Some(4),
        61 => Some(1),
        _ => None,
    }
}
fn valid_size(active: [u32; 2], width: u64, height: u32) -> bool {
    active.into_iter().all(|v| v > 0) && u64::from(active[0]) <= width && active[1] <= height
}
fn shot(
    list: &HostList,
    tex: &ID3D12Resource,
    active: [u32; 2],
    layout: u32,
) -> Result<Plane, String> {
    let d = unsafe { tex.GetDesc() };
    let bpp = size_of_pixel(d.Format.0)
        .ok_or_else(|| format!("unsupported DXGI format {}", d.Format.0))?;
    if d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.DepthOrArraySize != 1
        || d.MipLevels != 1
        || d.SampleDesc.Count != 1
        || !valid_size(active, d.Width, d.Height)
        || d.Width
            .saturating_mul(d.Height as u64)
            .saturating_mul(bpp as u64)
            > 256 * 1024 * 1024
    {
        return Err(format!(
            "invalid capture footprint {:?}, active {active:?}",
            d
        ));
    }
    let host = crate::host::host().ok_or("no device")?;
    let [mut to, mut back] = barriers::around(tex, [0; 6], layout, barriers::ACCESS_COPY_SOURCE);
    // Preserve a read-compatible title layout. Keep the ordering scopes for NGX's writes.
    if copy_compatible(layout) {
        to.layout = [layout; 2];
        back.layout = [layout; 2];
    }
    barriers::record_textures(&list.list, &[to]);
    let read = crate::capture::read_back(&host.device, &list.list, tex);
    barriers::record_textures(&list.list, &[back]);
    let (buffer, fp) = read.ok_or("could not allocate readback")?;
    // The list can be discarded or replayed, and NGX can fail after the first two copies.
    list.keep(&buffer);
    list.keep(tex);
    Ok(Plane {
        buffer,
        pitch: fp.Footprint.RowPitch as usize,
        offset: fp.Offset as usize,
        size: active,
        format: d.Format.0,
        bpp,
    })
}
pub(super) fn copy_compatible(layout: u32) -> bool {
    matches!(layout, 0 | 1 | 7 | 18 | 19 | 22)
}
pub(super) fn source(list: &HostList, title: This, state: u32) -> Result<(ID3D12Resource, u32), String> {
    let (t, _) = crate::resource::host_side(title).ok_or("title texture missing")?;
    let layout = if let Some(rest) = t.rest() {
        barriers::state_layout(if state & !rest == 0 { rest } else { state })
    } else {
        list.layout_now(&t)
            .ok_or("could not resolve layout of subresource zero")?
    };
    let allowed = copy_compatible(layout)
        || if state == 8 {
            matches!(layout, 0 | 3 | 18 | 20)
        } else {
            matches!(layout, 0 | 1 | 6 | 18 | 19 | 21)
        };
    if !allowed {
        return Err(format!("ambiguous title layout {layout} for state {state}"));
    }
    Ok((t.texture.clone(), layout))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn before(
    token: Token,
    list: &HostList,
    color: This,
    out: This,
    mask: Option<&ID3D12Resource>,
    render: [u32; 2],
    upscale: [u32; 2],
    exposure: f32,
    jitter: [f32; 2],
    hit: bool,
) -> Option<Before> {
    let dispatch = token.dispatch;
    let start = || -> Result<Before, String> {
        let mask = mask.ok_or("RR did not receive a reactive mask on this dispatch")?;
        let (color, layout) = source(list, color, 0x40)?;
        let (out, out_layout) = source(list, out, 8)?;
        let input = shot(list, &color, render, layout)?;
        let mask = shot(
            list,
            mask,
            render,
            D3D12_BARRIER_LAYOUT_SHADER_RESOURCE.0 as u32,
        )?;
        Ok(Before {
            info: Info {
                token,
                exposure,
                jitter,
                hit,
            },
            input,
            mask,
            out,
            out_layout,
            output_size: upscale,
        })
    };
    start()
        .map_err(|why| tracing::warn!(target:"larp_gpu::host",dispatch,%why,"RR capture skipped"))
        .ok()
}
impl Before {
    pub(crate) fn after(self, list: &HostList, reset: bool) {
        match shot(list, &self.out, self.output_size, self.out_layout) {
            Ok(output) => list.set_rr_snapshot(Recorded {
                info: self.info,
                planes: [self.input, self.mask, output],
                reset,
            }),
            Err(why) => {
                tracing::warn!(target:"larp_gpu::host",dispatch=self.info.token.dispatch,%why,"RR output capture skipped")
            }
        }
    }
}
struct Pixels {
    size: [u32; 2],
    format: i32,
    bpp: usize,
    data: Vec<u8>,
}
impl Plane {
    // Only called by read_backs after the queue fence for precisely this list. Own the bytes
    // before leaving that callback: the game may reset or resubmit the list.
    fn pixels(&self) -> io::Result<Pixels> {
        let row = self.size[0] as usize * self.bpp;
        let h = self.size[1] as usize;
        let end = self.offset + (h - 1) * self.pitch + row;
        if row > self.pitch || end as u64 > unsafe { self.buffer.GetDesc() }.Width {
            return Err(io::Error::other("invalid row bounds"));
        }
        let mut bytes = Vec::with_capacity(row * h);
        let mut ptr = std::ptr::null_mut();
        unsafe {
            self.buffer
                .Map(
                    0,
                    Some(&D3D12_RANGE {
                        Begin: self.offset,
                        End: end,
                    }),
                    Some(&mut ptr),
                )
                .map_err(io::Error::other)?;
            if ptr.is_null() {
                self.buffer.Unmap(0, Some(&D3D12_RANGE::default()));
                return Err(io::Error::other("null mapped buffer"));
            }
            let src = std::slice::from_raw_parts(ptr.cast::<u8>(), end);
            for y in 0..h {
                let i = self.offset + y * self.pitch;
                bytes.extend_from_slice(&src[i..i + row]);
            }
            self.buffer.Unmap(0, Some(&D3D12_RANGE::default()));
        }
        Ok(Pixels {
            size: self.size,
            format: self.format,
            bpp: self.bpp,
            data: bytes,
        })
    }
}
impl Recorded {
    pub(crate) fn landed(self: Box<Self>) {
        let inputs = self
            .planes
            .iter()
            .map(Plane::pixels)
            .collect::<io::Result<Vec<_>>>();
        let dispatch = self.info.token.dispatch;
        let Ok(images) = inputs else {
            tracing::warn!(target:"larp_gpu::host",dispatch,error=?inputs.err(),"RR capture map failed");
            return;
        };
        let Self { info, reset, .. } = *self;
        if let Err(e)=std::thread::Builder::new().name("RR snapshot".into()).spawn(move||{
            match write(&info,reset,&images){
                Ok(folder)=>tracing::info!(target:"larp_gpu::host",dispatch,folder=%folder.display(),"RR capture saved"),
                Err(e)=>tracing::warn!(target:"larp_gpu::host",dispatch,error=%e,"RR capture write failed"),
            }
        }) {tracing::warn!(target:"larp_gpu::host",error=%e,"RR capture writer unavailable");}
    }
}
fn write(info: &Info, reset: bool, images: &[Pixels]) -> io::Result<PathBuf> {
    let base = control_dir()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("logs/rr-captures"));
    std::fs::create_dir_all(&base)?;
    let id = info.token.dispatch;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let dir = base.join(format!("rr-{stamp}-{}-{id}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let mut meta = format!(
        "NGX RR dispatch {id}, result=success, before FG, jitter={:?}, pre_exposure={}, reset={reset}, hit_distance={}\nRaw files: tightly packed native DXGI texels, little endian, rows top to bottom. PNG colors share per-channel x/(1+x) then sRGB, exposure multiplier 1. Mask PNG is exact R8. Aligned origin top-left.\n",
        info.jitter, info.exposure, info.hit
    );
    for (name, img) in ["01-input", "02-reactive-mask", "03-output"]
        .into_iter()
        .zip(images)
    {
        std::fs::write(dir.join(format!("{name}.raw")), &img.data)?;
        preview(&dir.join(format!("{name}.png")), img)?;
        meta.push_str(&format!(
            "{name} {}x{} DXGI={} bytes/pixel={}\n",
            img.size[0], img.size[1], img.format, img.bpp
        ));
        if name == "02-reactive-mask" {
            let nonzero = img.data.iter().filter(|v| **v != 0).count();
            meta.push_str(&format!(
                "mask_nonzero={nonzero}/{} mask_max={}\n",
                img.data.len(),
                img.data.iter().max().unwrap_or(&0)
            ));
        }
    }
    // Completion marker written last.
    std::fs::write(dir.join("frame.txt"), meta)?;
    Ok(dir)
}
// Signless 5-bit-exponent mini-float (also used for half after removing sign).
fn uf(n: u32, m: u32) -> f32 {
    let e = n >> m;
    let f = n & ((1 << m) - 1);
    match e {
        0 => (f as f32) * 2f32.powi(1 - 15 - m as i32),
        31 => {
            if f == 0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => f32::from_bits(((e + 112) << 23) | (f << (23 - m))),
    }
}
pub(super) fn rgb(p: &[u8], f: i32) -> [f32; 3] {
    match f {
        1 | 2 => {
            std::array::from_fn(|i| f32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().unwrap()))
        }
        9 | 10 => std::array::from_fn(|i| {
            let v = u16::from_le_bytes([p[2 * i], p[2 * i + 1]]);
            uf((v & 32767) as u32, 10) * if v & 32768 != 0 { -1. } else { 1. }
        }),
        26 => {
            let v = u32::from_le_bytes(p.try_into().unwrap());
            [uf(v & 2047, 6), uf((v >> 11) & 2047, 6), uf(v >> 22, 5)]
        }
        24 => {
            let v = u32::from_le_bytes(p.try_into().unwrap());
            std::array::from_fn(|i| ((v >> (10 * i)) & 1023) as f32 / 1023.)
        }
        28 => [p[0], p[1], p[2]].map(|v| v as f32 / 255.),
        87 => [p[2], p[1], p[0]].map(|v| v as f32 / 255.),
        _ => unreachable!(),
    }
}
pub(super) fn display(x: f32) -> u8 {
    if x == f32::INFINITY {
        return 255;
    }
    if !(x > 0.) {
        return 0;
    }
    let v = x / (1. + x);
    let srgb = if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1. / 2.4) - 0.055
    };
    (srgb * 255.).round() as u8
}
fn preview(path: &Path, img: &Pixels) -> io::Result<()> {
    let gray = img.format == 61;
    let mut raw = Vec::with_capacity(
        (1 + img.size[0] as usize * if gray { 1 } else { 3 }) * img.size[1] as usize,
    );
    for row in img.data.chunks_exact(img.size[0] as usize * img.bpp) {
        raw.push(0);
        if gray {
            raw.extend_from_slice(row)
        } else {
            for p in row.chunks_exact(img.bpp) {
                raw.extend(rgb(p, img.format).map(display));
            }
        }
    }
    let mut buf = vec![0; zlib_rs::compress_bound(raw.len())];
    let (compressed, rc) = zlib_rs::compress_slice(&mut buf, &raw, zlib_rs::DeflateConfig::new(1));
    if rc != zlib_rs::ReturnCode::Ok {
        return Err(io::Error::other("PNG compression failed"));
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut head = img.size[0].to_be_bytes().to_vec();
    head.extend(img.size[1].to_be_bytes());
    head.extend([8, if gray { 0 } else { 2 }, 0, 0, 0]);
    crate::capture::chunk(&mut png, b"IHDR", &head);
    crate::capture::chunk(&mut png, b"IDAT", compressed);
    crate::capture::chunk(&mut png, b"IEND", &[]);
    std::fs::File::create(path)?.write_all(&png)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generic_read_output_can_be_copied_without_a_layout_change() {
        assert!(copy_compatible(D3D12_BARRIER_LAYOUT_GENERIC_READ.0 as u32));
        assert!(!copy_compatible(
            D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS.0 as u32
        ));
        assert!(!copy_compatible(D3D12_BARRIER_LAYOUT_UNDEFINED.0 as u32));
    }
    #[test]
    fn packed_and_half_preserve_hdr() {
        assert_eq!(uf(0x3c00, 10), 1.);
        assert_eq!(uf(1, 10), 2f32.powi(-24));
        assert_eq!(uf(0x7c00, 10), f32::INFINITY);
        let word = (15u32 << 6) | ((16u32 << 6) << 11) | ((17u32 << 5) << 22);
        assert_eq!(rgb(&word.to_le_bytes(), 26), [1., 2., 4.]);
        assert_eq!(rgb(&[0, 60, 0, 188, 0, 64, 0, 0], 10), [1., -1., 2.]);
    }
    #[test]
    fn same_curve_for_both_images_and_linear_mask() {
        assert_eq!(display(1.), 188);
        assert_eq!(display(-1.), 0);
        assert_eq!(display(f32::NAN), 0);
        assert_eq!(size_of_pixel(61), Some(1));
        assert!(!valid_size([1920, 1081], 1920, 1080));
    }
}
