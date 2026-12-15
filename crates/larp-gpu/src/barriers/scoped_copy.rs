//! Opt-in variant of larpcity/larp #6560 (98754c58), restricted to
//! FED -> dedicated GPU buffer copies on a native DIRECT list.
//!
//! FED is a buffer-only heap, including its alternate typed grids. A
//! committed destination or a fresh ownedslab range cannot share it or a
//! render target. Keep a GLOBAL barrier so the other grids are covered.
//! Do not infer access history from a list's other copies. Include every
//! buffer producer and consumer, including WAR on the copy source, even
//! when the first ray-tracing build is recorded later in the same list.
//! Texture layout transitions, queue waits and reader fences are separate.
use super::*;
use crate::shadow::Shadow;
use std::sync::OnceLock;

// ALL_SHADING covers vertex/pixel/compute, but not index fetch, indirect,
// clear or DXR. PREDICATION is the EXECUTE_INDIRECT alias in D3D12.
const BUFFER_SYNC: u32 = SYNC_ALL_SHADING
    | D3D12_BARRIER_SYNC_INDEX_INPUT.0 as u32
    | SYNC_EXECUTE_INDIRECT
    | SYNC_COPY
    | SYNC_CLEAR_UAV
    | SYNC_RAYTRACING
    | SYNC_BUILD_RTAS
    | SYNC_COPY_RTAS
    | D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO.0 as u32;
const COPY_ACCESS: u32 = ACCESS_COPY_SOURCE | ACCESS_COPY_DEST;
const BUFFER_ACCESS: u32 = D3D12_BARRIER_ACCESS_VERTEX_BUFFER.0 as u32
    | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0 as u32
    | D3D12_BARRIER_ACCESS_INDEX_BUFFER.0 as u32
    | D3D12_BARRIER_ACCESS_STREAM_OUTPUT.0 as u32
    | ACCESS_INDIRECT_ARGUMENT
    | ACCESS_SHADER_RESOURCE
    | ACCESS_UNORDERED_ACCESS
    | COPY_ACCESS
    | ACCESS_RTAS_READ
    | ACCESS_RTAS_WRITE;

pub(super) const BEFORE: Global = Global {
    sync: [BUFFER_SYNC, SYNC_COPY],
    access: [BUFFER_ACCESS, COPY_ACCESS],
};
pub(super) const AFTER: Global = Global {
    sync: [SYNC_COPY, BUFFER_SYNC],
    access: [COPY_ACCESS, BUFFER_ACCESS],
};

fn supported(native: bool, tier: Option<i32>) -> bool {
    native && tier.is_some_and(|t| t >= D3D12_RAYTRACING_TIER_1_1.0)
}

fn requested(value: Option<&std::ffi::OsStr>) -> bool {
    let words = ["1", "on", "true", "yes", "0", "off", "false", "no"];
    matches!(
        larp_core::switch::word_in("LARP_SCOPED_COPY_BARRIER", value, &words),
        Some("1" | "on" | "true" | "yes")
    )
}

fn enabled(host: &Host) -> bool {
    // Host is a process singleton. Query the actual device once, independent
    // of lazy RT initialisation. Unknown capabilities keep the full waits.
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        if !requested(std::env::var_os("LARP_SCOPED_COPY_BARRIER").as_deref()) {
            return false;
        }
        let tier = crate::host::raytracing_tier(&host.device);
        let on = supported(!crate::host::on_wine(), tier);
        tracing::info!(?tier, on, "FED copy barriers on isolated graphics buffers");
        on
    })
}

#[inline]
fn choose(
    direct: bool,
    fed: bool,
    distinct: bool,
    isolated: Option<bool>,
    active: impl FnOnce() -> bool,
) -> (Wait, Wait) {
    if direct && fed && distinct && isolated == Some(true) && active() {
        (Wait::FedBefore, Wait::FedAfter)
    } else {
        (Wait::CopyBefore, Wait::CopyAfter)
    }
}

/// Decide once for both sides. A full wait remains mandatory for the
/// alias pool (buffers can overlap textures), windows, objects, pieces,
/// readback, self-copies and native compute. No resource query or lock.
#[inline]
pub(crate) fn pair(list: &HostList, host: &Host, from: &Shadow, to: &Shadow) -> (Wait, Wait) {
    choose(
        list.allocator_kind == crate::allocators::DIRECT,
        from.fed() && from.has_grids(),
        from.buffer.as_raw() != to.buffer.as_raw(),
        to.isolated_copy_target(),
        || enabled(host),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn only_a_proven_direct_pair_can_opt_in() {
        for flag in [None, Some(""), Some("0"), Some("off"), Some("misspelled")] {
            assert!(!requested(flag.map(OsStr::new)));
        }
        for word in ["1", " On ", "YES", "true"] {
            assert!(requested(Some(OsStr::new(word))));
        }
        for mask in 0..16 {
            for target in [None, Some(false), Some(true)] {
                let (a, b) = choose(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, target, || {
                    assert_eq!(mask & 7, 7);
                    assert_eq!(target, Some(true));
                    mask & 8 != 0
                });
                if mask == 15 && target == Some(true) {
                    assert!(a == Wait::FedBefore && b == Wait::FedAfter);
                } else {
                    assert!(a == Wait::CopyBefore && b == Wait::CopyAfter);
                }
            }
        }
        assert!(!supported(true, None));
        assert!(!supported(true, Some(D3D12_RAYTRACING_TIER_1_0.0)));
        assert!(!supported(false, Some(D3D12_RAYTRACING_TIER_1_1.0)));
        assert!(supported(true, Some(D3D12_RAYTRACING_TIER_1_1.0)));
    }

    #[test]
    fn both_sides_cover_all_buffer_uses_including_indirect_and_dxr() {
        let a = Wait::FedBefore.global();
        let b = Wait::FedAfter.global();
        assert_eq!(a.sync[1], SYNC_COPY);
        assert_eq!(a.access[1], ACCESS_COPY_SOURCE | ACCESS_COPY_DEST);
        assert_eq!(a.sync, [b.sync[1], b.sync[0]]);
        assert_eq!(a.access, [b.access[1], b.access[0]]);
        for bit in [
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_SYNC_INDEX_INPUT,
            D3D12_BARRIER_SYNC_EXECUTE_INDIRECT,
            D3D12_BARRIER_SYNC_PREDICATION,
            D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_RAYTRACING,
            D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE,
            D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
            D3D12_BARRIER_SYNC_EMIT_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO,
        ] {
            assert_eq!(a.sync[0] & bit.0 as u32, bit.0 as u32);
        }
        for bit in [
            D3D12_BARRIER_ACCESS_VERTEX_BUFFER,
            D3D12_BARRIER_ACCESS_CONSTANT_BUFFER,
            D3D12_BARRIER_ACCESS_INDEX_BUFFER,
            D3D12_BARRIER_ACCESS_STREAM_OUTPUT,
            D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT,
            D3D12_BARRIER_ACCESS_PREDICATION,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
            D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE,
        ] {
            assert_eq!(a.access[0] & bit.0 as u32, bit.0 as u32);
        }
        let other =
            SYNC_ALL | SYNC_DRAW | SYNC_DEPTH_STENCIL | D3D12_BARRIER_SYNC_RENDER_TARGET.0 as u32;
        assert_eq!(a.sync[0] & other, 0);
        assert_eq!(Wait::CopyBefore.global().sync, [SYNC_ALL, SYNC_COPY]);
        assert_eq!(Wait::CopyAfter.global().sync, [SYNC_COPY, SYNC_ALL]);
        assert_eq!(Wait::CopyBetween.global().sync, [SYNC_COPY; 2]);
    }
}
