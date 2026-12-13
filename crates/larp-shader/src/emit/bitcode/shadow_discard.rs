//! Fold identical terminal discards in alpha-tested cascade shadows.

use super::*;

// Full container keys of the programs verified in the CNF foliage and shadow capture.
const PROGRAMS: &[u64] = &[
    0x0b12_6926_eb19_f19f,
    0x0dd7_73b4_aec5_f1db,
    0x24ea_f586_4a91_d35c,
    0x2e33_fbed_3c0c_433a,
    0x3084_ebdc_38f9_b9ec,
    0x3282_b147_6e8c_cc7e,
    0x32ec_d968_0761_43af,
    0x369c_51f8_ac2a_aca0,
    0x3841_8d68_f1df_6b8a,
    0x3879_52df_cc8d_309c,
    0x3c62_430c_3db4_2328,
    0x41a3_abc0_10f0_e04d,
    0x4292_4368_1957_1190,
    0x4c29_1aaf_af37_e2b0,
    0x4fce_7e37_ecdb_1486,
    0x603b_d461_af1e_4b8b,
    0x87e9_8c17_9263_4956,
    0x8b24_403f_3770_8a44,
    0xa071_5f55_63c5_a8ee,
    0xa88f_e119_4214_6689,
    0xb322_8882_9bb0_3114,
    0xb4f8_9936_3a54_3ccb,
    0xb5c5_4ddf_c0b7_f056,
    0xb77b_4d5c_a164_7d1c,
    0xbb30_1df6_f7de_2e00,
    0xbb35_7417_2185_706a,
    0xc016_7939_dc38_9778,
    0xd8cc_43a2_f177_cddc,
    0xe81f_634f_4832_432c,
    0xf26f_1264_4061_0484,
    0xf6fb_5d0c_99ca_49c2,
    0xf717_3dbe_efc0_3829,
    0xf91e_e51a_edf0_b7ba,
    0xfa29_6f2a_382a_55e2,
];

impl Module {
    // Both successors must be leaves with exactly discard(xor lhs, rhs),
    // ret void. Never move a kill across derivatives or other side effects.
    pub(in crate::emit) fn fold_shadow_discards(&mut self, hash: u64) {
        if PROGRAMS.binary_search(&hash).is_err() {
            return;
        }
        let leaf = |idx: usize| {
            let b = &self.blocks[idx];
            if !matches!(b.term, Some(Term::Ret)) || !b.phis.is_empty() {
                return None;
            }
            let &[x, y] = b.body.as_slice() else {
                return None;
            };
            let Op::Bin(Bin::Xor, a, c) = self.insts[x as usize].op else {
                return None;
            };
            let Op::Call(f, args) = &self.insts[y as usize].op else {
                return None;
            };
            if self.funcs[*f as usize].name != "dx.op.discard"
                || args.len() != 2
                || self.int_value(args[0]) != Some(82)
                || args[1] != V::Inst(x)
            {
                return None;
            }
            Some((*f, a, c))
        };
        let mut cuts = Vec::new();
        for (i, b) in self.blocks.iter().enumerate() {
            let Some(Term::CondBr(_, u, v)) = b.term else {
                continue;
            };
            if u != v
                && let Some(l) = leaf(u)
                && leaf(v) == Some(l)
            {
                cuts.push((i, u));
            }
        }
        if !cuts.is_empty() {
            for (i, u) in cuts {
                self.blocks[i].term = Some(Term::Br(u));
            }
            self.optimise(opt::DEAD | opt::FOLD);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pixel(different: bool, extra: bool) -> bool {
        let mut m = Module::default();
        for _ in 0..3 {
            m.new_block();
        }
        let t = m.int(32);
        let b = m.int(1);
        let vt = m.void();
        let ft = m.func_ty(vt, vec![t, b]);
        let f = m.function("dx.op.discard", ft, Some(Attr::NoUnwind), false);
        let op = m.i32(82);
        let yes = m.bool(true);
        let no = m.bool(false);
        let x = m.i32(7);
        let y = m.i32(8);
        let c = m.cmp(0, pred::EQ, x, y);
        m.terminate(0, Term::CondBr(c, 1, 2));
        for i in [1, 2] {
            let v = m.bin(i, Bin::Xor, c, if different && i == 2 { no } else { yes });
            if extra && i == 1 {
                m.call(i, f, vec![op, c]);
            }
            m.call(i, f, vec![op, v]);
            m.terminate(i, Term::Ret);
        }
        m.fold_shadow_discards(0);
        assert!(matches!(m.term(0), Some(Term::CondBr(..))));
        m.fold_shadow_discards(PROGRAMS[0]);
        !matches!(m.blocks[0].term, Some(Term::CondBr(..)))
    }
    #[test]
    fn terminal_pixel_kill_only() {
        assert_eq!(PROGRAMS.len(), 34);
        assert!(PROGRAMS.windows(2).all(|p| p[0] < p[1]));
        assert!(pixel(false, false));
        assert!(!pixel(true, false));
        assert!(!pixel(false, true));
    }
}
