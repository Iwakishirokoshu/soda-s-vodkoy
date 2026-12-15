//! Disable the title's depth of field without discarding colour or temporal resolves.
//! CoC substitution adapted from VODKA 16cf2f1 (skuza-oss, based on Larp #591).
//! The menu writes the next launch's value. One process must use one setting
//! for both cache lookups and translation, including parallel PSO warmup.

use super::by_hash;
use crate::{HwStage, NativeProgram, gfx10};
use std::sync::OnceLock;

static KEEP: OnceLock<bool> = OnceLock::new();

/// Called with the resolved environment/settings value before PSO warmup.
pub fn configure(keep: bool) {
    let _ = KEEP.set(keep);
}

/// Expected CoC clamps in the verified containers of build 1.0.2.1.
/// Keep this closed to unknown shaders, including other composites with
/// similar names. A replacement must not restore the original blur.
fn clamps(hash: u64) -> usize {
    match hash {
        0x317f9d22d946ff2e | 0x291822a279c07067 => 2, // tile classification
        0x8bdf68156179f2a0 | 0xfc1d3a0b71275bae | 0x456f02b52910aabc => 2, // composite
        0x83d6b67393c1aa6d | 0x857144d087e8dbcb | 0xc89f7bd38af4f529 | 0xb2b1ea29bc3987db => 1, // DOFAware
        0xf987c56098b9faff | 0x4786c6423491f17d => 1, // colour and CoC
        0x1dca253e4b0cc674 => 4,                      // horizontal tile downsample
        _ => 0,
    }
}

/// Whether this container needs the in-focus translation.
pub fn stripped(hash: u64) -> bool {
    KEEP.get() == Some(&false) && clamps(hash) != 0
}

pub(super) fn apply(c: &crate::Container, p: &mut NativeProgram) {
    if KEEP.get() != Some(&false) {
        return;
    }
    let count = clamps(by_hash::hash(c));
    if count > 0 && matches!(p.stage, HwStage::Ps | HwStage::Cs) {
        clear_coc(&mut p.code, count);
    }
}

// Replace v_med3_f32 dst, x, {-23 or 0}, 23 with v_mov_b32 dst, 0
// and two s_nop. Keep the stream length, branch targets and export offsets.
fn clear_coc(code: &mut [u8], expected: usize) -> bool {
    let Ok(insns) = gfx10::decode(code) else {
        return false;
    };
    let mut lows = Vec::new();
    let mut edits = Vec::new();
    for i in &insns {
        match *i.words.as_slice() {
            [w, 0xc1b8_0000] if w & 0xff80_ffff == 0xbe80_03ff => lows.push((w >> 16) & 0x7f),
            [op, args, 0x41b8_0000] if op >> 8 == 0x00d5_5700 && args >> 27 == 0 => {
                let low = (args >> 9) & 0x1ff;
                if (args >> 18) & 0x1ff == 0xff && (low == 0x80 || lows.contains(&low)) {
                    edits.push((i.offset, 0x7e00_0280 | ((op & 0xff) << 17)));
                }
            }
            _ => {}
        }
    }
    if edits.len() != expected {
        return false;
    }
    for (offset, mov) in edits {
        for (i, word) in [mov, 0xbf80_0000, 0xbf80_0000].into_iter().enumerate() {
            let at = offset + 4 * i;
            code[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn only_verified_clamps_change_and_instruction_offsets_survive() {
        let mut code = bytes(&[
            0xbe88_03ff,
            0xc1b8_0000,
            0xd557_0001,
            0x03fc_1102,
            0x41b8_0000,
            0xd557_0007,
            0x03fd_0107,
            0x41b8_0000,
            0xd557_0002,
            0x03fc_1302,
            0x41b8_0000,
            0xbf81_0000,
        ]);
        let original = code.clone();
        assert!(!clear_coc(&mut code, 3));
        assert_eq!(code, original);
        assert!(clear_coc(&mut code, 2));
        assert_eq!(
            &code[8..32],
            bytes(&[
                0x7e02_0280,
                0xbf80_0000,
                0xbf80_0000,
                0x7e0e_0280,
                0xbf80_0000,
                0xbf80_0000,
            ])
        );
        assert_eq!(code[32..], original[32..]);
        assert!(gfx10::decode(&code).is_ok());
        assert_eq!(clamps(0x7c649c422f6208e4), 0);
        assert_eq!(clamps(0x291822a279c07067), 2);
    }
}
