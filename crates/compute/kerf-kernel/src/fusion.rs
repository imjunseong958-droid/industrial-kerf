//! Multi-op pointwise kernel fusion compiler.
//!
//! Composes chains of pointwise [`PixelOp`]s into a single optimized WGSL compute shader via
//! [`crate::ir::Graph`], eliminating intermediate full-frame `Rgba32Float` VRAM round-trips and
//! canceling redundant `srgb_to_linear` / `linear_to_srgb` gauge conversions between adjacent ops.
//! The exact same generic [`Num`] math evaluates on CPU (`f32`) and with forward-mode AD
//! ([`crate::dual::Dual`]).

use crate::egraph::{apply_color_matrix_num, EGraphLimits, ToneLut1D, LUT1D_ENTRIES};
use crate::ir::{Graph, GraphStats};
use crate::{cineon, unmult, Balance, Cineon, Num, PhotoFilter, Unmult};
use std::sync::Arc;

/// Maximum `vec4<f32>` slots packed into one fused uniform buffer (2048 bytes, well inside the
/// 16 KB guaranteed uniform buffer limit while fitting 10+ stacked `Lumetri` looks in one pass).
pub const MAX_FUSED_VEC4S: usize = 128;

/// Bitmask flags specializing [`OpKind::Lumetri`] so inactive stages emit zero GPU instructions
/// and omit unused uniform slots.
pub const LUMETRI_GAIN: u8 = 1 << 0;
pub const LUMETRI_TONE: u8 = 1 << 1;
pub const LUMETRI_CONTRAST: u8 = 1 << 2;
pub const LUMETRI_FADED: u8 = 1 << 3;
pub const LUMETRI_SAT: u8 = 1 << 4;
pub const LUMETRI_CREATIVE: u8 = 1 << 5;
pub const LUMETRI_VIGNETTE: u8 = 1 << 6;
pub const LUMETRI_WHEELS: u8 = 1 << 7;

const LUMETRI_CORE_MASK: u8 = LUMETRI_CONTRAST | LUMETRI_FADED | LUMETRI_SAT;

/// Bitmask flags specializing [`OpKind::ColorBasic`] so inactive stages emit zero GPU instructions
/// and omit unused uniform slots.
pub const BASIC_EXPOSURE: u8 = 1 << 0;
pub const BASIC_EQ_Y_AFFINE: u8 = 1 << 1;
pub const BASIC_EQ_Y_GAMMA: u8 = 1 << 2;
pub const BASIC_EQ_CHROMA_AFFINE: u8 = 1 << 3;
pub const BASIC_EQ_CHROMA_GAMMA: u8 = 1 << 4;
pub const BASIC_BALANCE: u8 = 1 << 5;
pub const BASIC_VIBRANCE: u8 = 1 << 6;

const BASIC_CORE_MASK: u8 = BASIC_EXPOSURE | BASIC_VIBRANCE;
const BASIC_EQ_Y_MASK: u8 = BASIC_EQ_Y_AFFINE | BASIC_EQ_Y_GAMMA;
const BASIC_EQ_CHROMA_MASK: u8 = BASIC_EQ_CHROMA_AFFINE | BASIC_EQ_CHROMA_GAMMA;
const BASIC_EQ_MASK: u8 = BASIC_EQ_Y_MASK | BASIC_EQ_CHROMA_MASK;

/// Precompute FFmpeg `eq` affine plane `(slope, offset)` (`code * slope + offset`) matching
/// `kerf_draw::correct::plane` when `gamma == 1.0 && contrast.abs() < 7.9`.
#[inline]
pub fn color_basic_eq_affine(contrast: f32, brightness: f32) -> (f32, f32) {
    let c_t = (contrast * 4096.0).trunc();
    let b_t = (((100.0 * brightness + 100.0).trunc() * 511.0) / 200.0).trunc()
        - 128.0
        - (c_t / 32.0).trunc();
    (c_t / 4096.0, b_t)
}

/// Pixel coordinate and canvas size context supplied to coordinate-dependent fused ops
/// (e.g. `Vignette` and `Lumetri` vignette).
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoordCtx<N> {
    pub px: [N; 2],
    pub size: [N; 2],
}

/// Structural signature of a fusible pointwise op (used as the GPU pipeline cache key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpKind {
    BrightnessContrast,
    Tint,
    BlackWhite,
    ColorBalance,
    Gamma,
    Levels,
    Extract {
        invert: bool,
        soft: bool,
    },
    Invert(u32),
    AscCdl,
    ChannelMix,
    AlphaAdjust,
    Vignette {
        round_sign: i8,
    },
    Lumetri {
        flags: u8,
        look: u8,
    },
    PhotoFilter,
    Unmult,
    Cineon(u32),
    /// Homogeneous `4x4` (`GL(3)` / `Aff(3)`) color transform in linear or sRGB space.
    ColorMatrix {
        linear: bool,
        clamp_out: bool,
    },
    /// 1024-interval 1D per-channel sRGB tone LUT stored in `aux` texture row `row`.
    ToneLut1D {
        row: u16,
    },
    /// Bitmask-specialized `color.basic` (exposure, BT.601 YCbCr eq, lightness-preserving balance,
    /// BT.709 vibrance) fused directly into the Fiber-Bundle E-Graph pipeline.
    ColorBasic {
        flags: u8,
    },
}

impl OpKind {
    /// Number of `vec4<f32>` uniform slots consumed by this op.
    pub const fn vec4s(self) -> usize {
        match self {
            Self::BrightnessContrast => 1,
            Self::Tint => 2,
            Self::BlackWhite => 0,
            Self::ColorBalance => 3,
            Self::Gamma => 1,
            Self::Levels => 2,
            Self::Extract { .. } => 1,
            Self::Invert(_) => 1,
            Self::AscCdl => 3,
            Self::ChannelMix => 3,
            Self::AlphaAdjust => 1,
            Self::Vignette { .. } => 2,
            Self::Lumetri { flags, look } => {
                let mut n = 0usize;
                if (flags & LUMETRI_GAIN) != 0 {
                    n += 1;
                }
                if (flags & LUMETRI_TONE) != 0 {
                    n += 1;
                }
                if (flags & LUMETRI_CORE_MASK) != 0 {
                    n += 1;
                }
                if (flags & LUMETRI_CREATIVE) != 0 {
                    n += 2;
                }
                if (flags & LUMETRI_VIGNETTE) != 0 {
                    n += 1;
                }
                if look > 0 {
                    n += 1;
                }
                if (flags & LUMETRI_WHEELS) != 0 {
                    n += 3;
                }
                n
            }
            Self::PhotoFilter => 2,
            Self::Unmult => 2,
            Self::Cineon(_) => 2,
            Self::ColorMatrix { .. } => 3,
            Self::ToneLut1D { .. } => 0,
            Self::ColorBasic { flags } => {
                let mut n = 0usize;
                if (flags & BASIC_CORE_MASK) != 0 {
                    n += 1;
                }
                if (flags & BASIC_EQ_Y_MASK) != 0 {
                    n += 1;
                }
                if (flags & BASIC_EQ_CHROMA_MASK) != 0 {
                    n += 1;
                }
                if (flags & BASIC_BALANCE) != 0 {
                    n += 1;
                }
                n
            }
        }
    }

    /// Whether this op only modifies straight linear RGB (preserving alpha and leaving `a <= 1e-6`
    /// pixels unchanged).
    pub const fn rgb_only(self) -> bool {
        !matches!(self, Self::Invert(4) | Self::AlphaAdjust | Self::Unmult)
    }

    /// Whether this op already benefits from fused compilation even when run alone (all `Lumetri`
    /// grades strip dead stages via bitmask specialization and fuse Basic+Look+Wheels into one
    /// pass, keeping standalone and stacked grades bit-identical; folded `ColorMatrix` and
    /// `ToneLut1D` ops also execute through the fused path).
    pub const fn prefers_fused(self) -> bool {
        matches!(
            self,
            Self::Lumetri { .. } | Self::ColorMatrix { .. } | Self::ToneLut1D { .. }
        )
    }
}

/// Runtime-evaluated parameters of a fusible pointwise pixel op.
#[derive(Clone, Debug, PartialEq)]
pub enum PixelOp {
    BrightnessContrast {
        br: f32,
        co: f32,
    },
    Tint {
        black: [f32; 3],
        white: [f32; 3],
        amount: f32,
    },
    BlackWhite,
    ColorBalance {
        shadows: [f32; 3],
        middles: [f32; 3],
        highlights: [f32; 3],
        preserve: bool,
    },
    Gamma {
        g: f32,
    },
    Levels {
        ib: f32,
        iw: f32,
        ob: f32,
        ow: f32,
        g: f32,
    },
    Extract {
        lo: f32,
        hi: f32,
        soft: f32,
        invert: bool,
    },
    Invert {
        channel: u32,
        blend: f32,
    },
    AscCdl {
        slope: [f32; 3],
        offset: [f32; 3],
        power: [f32; 3],
        sat: f32,
    },
    ChannelMix {
        m: [[f32; 4]; 3],
    },
    AlphaAdjust {
        opacity: f32,
        ignore: bool,
        invert: bool,
        mask_only: bool,
    },
    Vignette {
        amount: f32,
        midpoint: f32,
        roundness: f32,
        feather: f32,
        target: [f32; 3],
    },
    Lumetri {
        ge: [f32; 3],
        b0: f32,
        w0: f32,
        sh_k: f32,
        hl_k: f32,
        contrast: f32,
        faded: f32,
        sat: f32,
        vib: f32,
        creative_on: bool,
        st_k: [f32; 3],
        ht_k: [f32; 3],
        vignette_on: bool,
        va: f32,
        vmid: f32,
        vfeather: f32,
        vround_aspect: f32,
        look: u8,
        look_k: f32,
        wheels: Option<[[f32; 3]; 3]>,
    },
    PhotoFilter {
        told: PhotoFilter<f32>,
    },
    Unmult {
        told: Unmult<f32>,
    },
    Cineon {
        way: u32,
        told: Cineon<f32>,
    },
    /// Folded `GL(3)` / `Aff(3)` homogeneous `4x4` color matrix (3 rows of `[r, g, b, offset]`).
    ColorMatrix {
        linear: bool,
        m: [[f32; 4]; 3],
        clamp_out: bool,
    },
    /// Folded 1024-interval 1D per-channel sRGB tone LUT (uploaded in `aux` texture).
    ToneLut1D {
        lut: Arc<ToneLut1D>,
    },
    /// `color.basic` (`kerf_draw::correct::Correction`) with `mix` already folded into fields.
    ColorBasic {
        exposure: f32,
        gain: f32,
        contrast: f32,
        brightness: f32,
        saturation: f32,
        gamma: f32,
        shadows: [f32; 3],
        highlights: f32,
        vibrance: f32,
    },
}

impl PixelOp {
    pub fn kind(&self) -> OpKind {
        self.kind_with_lut_row(0)
    }

    pub fn kind_with_lut_row(&self, lut_row: u16) -> OpKind {
        match self {
            Self::BrightnessContrast { .. } => OpKind::BrightnessContrast,
            Self::Tint { .. } => OpKind::Tint,
            Self::BlackWhite => OpKind::BlackWhite,
            Self::ColorBalance { .. } => OpKind::ColorBalance,
            Self::Gamma { .. } => OpKind::Gamma,
            Self::Levels { .. } => OpKind::Levels,
            Self::Extract { soft, invert, .. } => OpKind::Extract {
                invert: *invert,
                soft: *soft > 0.0,
            },
            Self::Invert { channel, .. } => OpKind::Invert(*channel),
            Self::AscCdl { .. } => OpKind::AscCdl,
            Self::ChannelMix { .. } => OpKind::ChannelMix,
            Self::AlphaAdjust { .. } => OpKind::AlphaAdjust,
            Self::Vignette { roundness, .. } => OpKind::Vignette {
                round_sign: if *roundness > 0.0 {
                    1
                } else if *roundness < 0.0 {
                    -1
                } else {
                    0
                },
            },
            Self::Lumetri {
                ge,
                b0,
                w0,
                sh_k,
                hl_k,
                contrast,
                faded,
                sat,
                vib,
                creative_on,
                st_k,
                ht_k,
                vignette_on,
                va,
                look,
                look_k,
                wheels,
                ..
            } => {
                let mut flags = 0u8;
                if (ge[0] - 1.0).abs() > 1e-6
                    || (ge[1] - 1.0).abs() > 1e-6
                    || (ge[2] - 1.0).abs() > 1e-6
                {
                    flags |= LUMETRI_GAIN;
                }
                if b0.abs() > 1e-6
                    || (w0 - 1.0).abs() > 1e-6
                    || sh_k.abs() > 1e-6
                    || hl_k.abs() > 1e-6
                {
                    flags |= LUMETRI_TONE;
                }
                if contrast.abs() > 1e-4 {
                    flags |= LUMETRI_CONTRAST;
                }
                if *faded > 0.0 {
                    flags |= LUMETRI_FADED;
                }
                if (sat - 1.0).abs() > 1e-6 || vib.abs() > 1e-6 {
                    flags |= LUMETRI_SAT;
                }
                if *creative_on
                    && (st_k[0].abs() > 1e-6
                        || st_k[1].abs() > 1e-6
                        || st_k[2].abs() > 1e-6
                        || ht_k[0].abs() > 1e-6
                        || ht_k[1].abs() > 1e-6
                        || ht_k[2].abs() > 1e-6)
                {
                    flags |= LUMETRI_CREATIVE;
                }
                if *vignette_on && va.abs() > 1e-4 {
                    flags |= LUMETRI_VIGNETTE;
                }
                if wheels.is_some() {
                    flags |= LUMETRI_WHEELS;
                }
                let active_look = if *look > 0 && look_k.abs() > 1e-6 {
                    *look
                } else {
                    0
                };
                OpKind::Lumetri {
                    flags,
                    look: active_look,
                }
            }
            Self::PhotoFilter { .. } => OpKind::PhotoFilter,
            Self::Unmult { .. } => OpKind::Unmult,
            Self::Cineon { way, .. } => OpKind::Cineon(*way),
            Self::ColorMatrix {
                linear, clamp_out, ..
            } => OpKind::ColorMatrix {
                linear: *linear,
                clamp_out: *clamp_out,
            },
            Self::ToneLut1D { .. } => OpKind::ToneLut1D { row: lut_row },
            Self::ColorBasic {
                exposure,
                contrast,
                brightness,
                saturation,
                gamma,
                shadows,
                highlights,
                vibrance,
                ..
            } => {
                let mut flags = 0u8;
                if *exposure != 0.0 {
                    flags |= BASIC_EXPOSURE;
                }
                if *contrast != 1.0 || *brightness != 0.0 || *gamma != 1.0 {
                    if *gamma == 1.0 && contrast.abs() < 7.9 {
                        flags |= BASIC_EQ_Y_AFFINE;
                    } else {
                        flags |= BASIC_EQ_Y_GAMMA;
                    }
                }
                if *saturation != 1.0 {
                    if saturation.abs() < 7.9 {
                        flags |= BASIC_EQ_CHROMA_AFFINE;
                    } else {
                        flags |= BASIC_EQ_CHROMA_GAMMA;
                    }
                }
                if shadows.iter().any(|s| *s != 0.0) || *highlights != 0.0 {
                    flags |= BASIC_BALANCE;
                }
                if *vibrance != 0.0 {
                    flags |= BASIC_VIBRANCE;
                }
                OpKind::ColorBasic { flags }
            }
        }
    }

    /// Append this op's uniform `vec4<f32>` slots into `out`.
    pub fn pack(&self, out: &mut Vec<[f32; 4]>) {
        match self {
            Self::BrightnessContrast { br, co } => out.push([*br, *co, 0.0, 0.0]),
            Self::Tint {
                black,
                white,
                amount,
            } => {
                out.push([black[0], black[1], black[2], *amount]);
                out.push([white[0], white[1], white[2], 0.0]);
            }
            Self::BlackWhite => {}
            Self::ColorBalance {
                shadows,
                middles,
                highlights,
                preserve,
            } => {
                out.push([
                    shadows[0],
                    shadows[1],
                    shadows[2],
                    if *preserve { 1.0 } else { 0.0 },
                ]);
                out.push([middles[0], middles[1], middles[2], 0.0]);
                out.push([highlights[0], highlights[1], highlights[2], 0.0]);
            }
            Self::Gamma { g } => out.push([*g, 0.0, 0.0, 0.0]),
            Self::Levels { ib, iw, ob, ow, g } => {
                out.push([*ib, *iw, *ob, *ow]);
                out.push([*g, 0.0, 0.0, 0.0]);
            }
            Self::Extract { lo, hi, soft, .. } => out.push([*lo, *hi, *soft, 0.0]),
            Self::Invert { blend, .. } => out.push([*blend, 0.0, 0.0, 0.0]),
            Self::AscCdl {
                slope,
                offset,
                power,
                sat,
            } => {
                out.push([slope[0], slope[1], slope[2], *sat]);
                out.push([offset[0], offset[1], offset[2], 0.0]);
                out.push([power[0], power[1], power[2], 0.0]);
            }
            Self::ChannelMix { m } | Self::ColorMatrix { m, .. } => {
                out.push(m[0]);
                out.push(m[1]);
                out.push(m[2]);
            }
            Self::AlphaAdjust {
                opacity,
                ignore,
                invert,
                mask_only,
            } => {
                out.push([
                    *opacity,
                    if *ignore { 1.0 } else { 0.0 },
                    if *invert { 1.0 } else { 0.0 },
                    if *mask_only { 1.0 } else { 0.0 },
                ]);
            }
            Self::Vignette {
                amount,
                midpoint,
                roundness,
                feather,
                target,
            } => {
                out.push([amount.abs(), *midpoint, *roundness, *feather]);
                out.push([target[0], target[1], target[2], 0.0]);
            }
            Self::Lumetri {
                ge,
                b0,
                w0,
                sh_k,
                hl_k,
                contrast,
                faded,
                sat,
                vib,
                st_k,
                ht_k,
                va,
                vmid,
                vfeather,
                vround_aspect,
                look_k,
                wheels,
                ..
            } => {
                let OpKind::Lumetri { flags, look } = self.kind() else {
                    unreachable!();
                };
                if (flags & LUMETRI_GAIN) != 0 {
                    out.push([ge[0], ge[1], ge[2], 0.0]);
                }
                if (flags & LUMETRI_TONE) != 0 {
                    let inv_denom = 1.0 / (w0 - b0).max(1e-3);
                    out.push([*b0, inv_denom, *sh_k, *hl_k]);
                }
                if (flags & LUMETRI_CORE_MASK) != 0 {
                    out.push([*contrast, *faded, *sat, *vib]);
                }
                if (flags & LUMETRI_CREATIVE) != 0 {
                    out.push([st_k[0], st_k[1], st_k[2], 0.0]);
                    out.push([ht_k[0], ht_k[1], ht_k[2], 0.0]);
                }
                if (flags & LUMETRI_VIGNETTE) != 0 {
                    out.push([*va, *vmid, vfeather.max(0.01), *vround_aspect]);
                }
                if look > 0 {
                    out.push([*look_k, 0.0, 0.0, 0.0]);
                }
                if (flags & LUMETRI_WHEELS) != 0 {
                    let [lift, mid, gain] = wheels.unwrap_or([[0.0; 3]; 3]);
                    out.push([lift[0], lift[1], lift[2], 0.0]);
                    out.push([mid[0], mid[1], mid[2], 0.0]);
                    out.push([gain[0], gain[1], gain[2], 0.0]);
                }
            }
            Self::PhotoFilter { told } => {
                out.push([told.color[0], told.color[1], told.color[2], told.density]);
                out.push([told.keep, 0.0, 0.0, 0.0]);
            }
            Self::Unmult { told } => {
                out.push([told.white, told.start, told.width, told.decontaminate]);
                out.push([told.clip, 0.0, 0.0, 0.0]);
            }
            Self::Cineon { told, .. } => {
                out.push([told.black, told.white, told.black_inside, told.white_inside]);
                out.push([told.gamma, told.rolloff, told.offset, 0.0]);
            }
            Self::ToneLut1D { .. } => {}
            Self::ColorBasic {
                gain,
                contrast,
                brightness,
                saturation,
                gamma,
                shadows,
                highlights,
                vibrance,
                ..
            } => {
                let OpKind::ColorBasic { flags } = self.kind() else {
                    unreachable!();
                };
                if (flags & BASIC_CORE_MASK) != 0 {
                    let vib_sign = if *vibrance > 0.0 { 1.0 } else { -1.0 };
                    out.push([*gain, *vibrance, vib_sign, 0.0]);
                }
                if (flags & BASIC_EQ_Y_AFFINE) != 0 {
                    let (m, b) = color_basic_eq_affine(*contrast, *brightness);
                    out.push([m, b, 0.0, 0.0]);
                } else if (flags & BASIC_EQ_Y_GAMMA) != 0 {
                    out.push([*contrast, *brightness, 1.0 / *gamma, 0.0]);
                }
                if (flags & BASIC_EQ_CHROMA_AFFINE) != 0 {
                    let (m, b) = color_basic_eq_affine(*saturation, 0.0);
                    out.push([m, b, 0.0, 0.0]);
                } else if (flags & BASIC_EQ_CHROMA_GAMMA) != 0 {
                    out.push([*saturation, 0.0, 1.0, 0.0]);
                }
                if (flags & BASIC_BALANCE) != 0 {
                    out.push([shadows[0], shadows[1], shadows[2], *highlights]);
                }
            }
        }
    }
}

/// Extract structural [`OpKind`]s for `ops`, assigning sequential `aux` texture rows to any
/// [`PixelOp::ToneLut1D`] entries.
pub fn op_kinds(ops: &[PixelOp]) -> Vec<OpKind> {
    let mut lut_row = 0u16;
    ops.iter()
        .map(|op| {
            let kind = op.kind_with_lut_row(lut_row);
            if matches!(op, PixelOp::ToneLut1D { .. }) {
                lut_row = lut_row.saturating_add(1);
            }
            kind
        })
        .collect()
}

/// Pack all [`PixelOp::ToneLut1D`] tables in `ops` into an RGBA32F `(1025, num_luts)` texture
/// payload for binding as `aux` (`None` when no `ToneLut1D` ops are present).
pub fn pack_luts(ops: &[PixelOp]) -> Option<(usize, usize, Vec<f32>)> {
    let count = ops
        .iter()
        .filter(|op| matches!(op, PixelOp::ToneLut1D { .. }))
        .count();
    if count == 0 {
        return None;
    }
    let width = LUT1D_ENTRIES + 1;
    let mut px = Vec::with_capacity(width * count * 4);
    for op in ops {
        if let PixelOp::ToneLut1D { lut } = op {
            lut.write_rgba_row(&mut px);
        }
    }
    Some((width, count, px))
}

/// Pack a slice of [`PixelOp`]s into a uniform byte buffer matching [`compile_fused`].
pub fn pack_params(ops: &[PixelOp]) -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    for op in ops {
        op.pack(&mut out);
    }
    if out.is_empty() {
        out.push([0.0; 4]);
    }
    out
}

/// Total uniform `vec4<f32>` count needed by `kinds` (at least 1).
pub fn param_vec4s(kinds: &[OpKind]) -> usize {
    kinds.iter().map(|k| k.vec4s()).sum::<usize>().max(1)
}

// ------------------------------------------------------------------------- Generic Num primitives

#[inline(always)]
pub(crate) fn enc3<N: Num>(c: [N; 3]) -> [N; 3] {
    let zero = N::lit(0.0);
    [
        c[0].max(zero).linear_to_srgb(),
        c[1].max(zero).linear_to_srgb(),
        c[2].max(zero).linear_to_srgb(),
    ]
}

#[inline(always)]
fn enc3_exact<N: Num>(c: [N; 3]) -> [N; 3] {
    let zero = N::lit(0.0);
    [
        c[0].max(zero).linear_to_srgb_exact(),
        c[1].max(zero).linear_to_srgb_exact(),
        c[2].max(zero).linear_to_srgb_exact(),
    ]
}

#[inline(always)]
pub(crate) fn dec3<N: Num>(c: [N; 3]) -> [N; 3] {
    let (zero, one) = (N::lit(0.0), N::lit(1.0));
    [
        c[0].clamp(zero, one).srgb_to_linear(),
        c[1].clamp(zero, one).srgb_to_linear(),
        c[2].clamp(zero, one).srgb_to_linear(),
    ]
}

#[inline(always)]
pub(crate) fn luma709<N: Num>(c: [N; 3]) -> N {
    N::lit(0.2126) * c[0] + N::lit(0.7152) * c[1] + N::lit(0.0722) * c[2]
}

/// Core ASC CDL transfer in sRGB-encoded space (`[0, 1]³`), generic over [`Num`] so CPU (`f32`),
/// GPU SSA (`Sym`), and forward-mode AD (`Dual`) execute identical arithmetic.
#[inline(always)]
pub fn asc_cdl_srgb<N: Num>(
    e: [N; 3],
    slope: [N; 3],
    offset: [N; 3],
    power: [N; 3],
    sat: N,
) -> [N; 3] {
    let (zero, one) = (N::lit(0.0), N::lit(1.0));
    let pw = [power[0].max(zero), power[1].max(zero), power[2].max(zero)];
    let v: [N; 3] =
        std::array::from_fn(|k| (e[k] * slope[k] + offset[k]).clamp(zero, one).powf(pw[k]));
    let l = luma709(v);
    [0, 1, 2].map(|k| (l + sat * (v[k] - l)).clamp(zero, one))
}

#[inline(always)]
fn look_curve<N: Num>(c: [N; 3], k: f32) -> [N; 3] {
    let (zero, one, two, three, kf) = (
        N::lit(0.0),
        N::lit(1.0),
        N::lit(2.0),
        N::lit(3.0),
        N::lit(k),
    );
    [0, 1, 2].map(|i| {
        let x = c[i].clamp(zero, one);
        x + (x * x * (three - two * x) - x) * kf
    })
}

#[inline(always)]
fn apply_lumetri_look<N: Num>(look: u8, c: [N; 3]) -> [N; 3] {
    let l = luma709(c);
    let one = N::lit(1.0);
    let grey = [l, l, l];
    match look {
        1 => {
            let nl = one - l;
            look_curve(
                [
                    c[0] + N::lit(0.1) * l,
                    c[1] + N::lit(0.08) * nl + N::lit(0.04) * l,
                    c[2] + N::lit(0.1) * nl - N::lit(0.06) * l,
                ],
                0.35,
            )
        }
        2 => {
            let warm = [
                c[0] * N::lit(1.06) + N::lit(0.02),
                c[1] + N::lit(0.01),
                c[2] * N::lit(0.9),
            ];
            [0, 1, 2].map(|k| {
                (warm[k] + (grey[k] - warm[k]) * N::lit(0.15)) * N::lit(0.94) + N::lit(0.04)
            })
        }
        3 => look_curve(
            [
                c[0] * N::lit(0.9),
                c[1] * N::lit(0.98),
                c[2] * N::lit(1.1) + N::lit(0.02),
            ],
            0.2,
        ),
        4 => look_curve(
            [0, 1, 2].map(|k| c[k] + (grey[k] - c[k]) * N::lit(0.55)),
            0.6,
        ),
        5 => [0, 1, 2]
            .map(|k| (c[k] + (grey[k] - c[k]) * N::lit(0.25)) * N::lit(0.84) + N::lit(0.08)),
        6 => look_curve(grey, 0.3),
        7 => look_curve(
            [
                c[0] * N::lit(1.1) + N::lit(0.03),
                c[1] * N::lit(1.02) + N::lit(0.01),
                c[2] * N::lit(0.82),
            ],
            0.15,
        ),
        8 => [
            c[0] * N::lit(0.75 * 0.8),
            c[1] * N::lit(0.85 * 0.8),
            c[2] * N::lit(1.15 * 0.8),
        ],
        _ => c,
    }
}

#[inline(always)]
pub(crate) fn apply_rgb_op<N: Num>(
    c: [N; 3],
    kind: OpKind,
    coord: CoordCtx<N>,
    exact_srgb_entry: bool,
    luts: &[Arc<ToneLut1D>],
    mut next: impl FnMut() -> [N; 4],
) -> [N; 3] {
    let (zero, half, one) = (N::lit(0.0), N::lit(0.5), N::lit(1.0));
    match kind {
        OpKind::BrightnessContrast => {
            let p0 = next();
            let (br, co) = (p0[0], p0[1]);
            let e = enc3(c);
            dec3([0, 1, 2].map(|k| (e[k] - half) * co + half + br))
        }
        OpKind::Tint => {
            let p0 = next();
            let p1 = next();
            let bl = [p0[0], p0[1], p0[2]];
            let amt = p0[3];
            let wh = [p1[0], p1[1], p1[2]];
            let l = luma709(c).max(zero).linear_to_srgb();
            let e = enc3(c);
            dec3([0, 1, 2].map(|k| {
                let t = bl[k] + (wh[k] - bl[k]) * l;
                e[k] + (t - e[k]) * amt
            }))
        }
        OpKind::BlackWhite => {
            let l = luma709(c);
            [l, l, l]
        }
        OpKind::ColorBalance => {
            let p0 = next();
            let p1 = next();
            let p2 = next();
            let b = Balance {
                shadows: [p0[0], p0[1], p0[2]],
                middles: [p1[0], p1[1], p1[2]],
                highlights: [p2[0], p2[1], p2[2]],
                keep: p0[3],
            };
            let e = enc3(c);
            let l = luma709(e);
            let ws = (one - l) * (one - l);
            let wh = l * l;
            let wm = (one - ws - wh).max(zero);
            let o: [N; 3] = std::array::from_fn(|k| {
                e[k] + b.shadows[k] * ws + b.middles[k] * wm + b.highlights[k] * wh
            });
            let d = (l - luma709(o)) * b.keep;
            dec3([o[0] + d, o[1] + d, o[2] + d])
        }
        OpKind::Gamma => {
            let g = next()[0];
            let e = enc3(c);
            dec3([0, 1, 2].map(|k| e[k].max(zero).powf(g)))
        }
        OpKind::Levels => {
            let p0 = next();
            let p1 = next();
            let (ib, iw, ob, ow, g) = (p0[0], p0[1], p0[2], p0[3], p1[0]);
            let e = enc3(c);
            let inv_span = one / (iw - ib);
            let out_span = ow - ob;
            dec3([0, 1, 2].map(|k| {
                let v = ((e[k] - ib) * inv_span).clamp(zero, one);
                ob + v.powf(g) * out_span
            }))
        }
        OpKind::Extract { invert, soft } => {
            let p0 = next();
            let (lo, hi, soft_w) = (p0[0], p0[1], p0[2]);
            let l = luma709(c).max(zero).linear_to_srgb();
            let inside = if soft {
                ((l - lo) / soft_w)
                    .clamp(zero, one)
                    .min(((hi - l) / soft_w).clamp(zero, one))
            } else {
                let [gt_lo] = l.if_at_most(lo, || [zero], || [one]);
                let [lt_hi] = hi.if_at_most(l, || [zero], || [one]);
                gt_lo * lt_hi
            };
            let out = if invert { one - inside } else { inside };
            [out, out, out]
        }
        OpKind::Invert(ch) => {
            let blend = next()[0];
            let e = enc3(c);
            let o: [N; 3] = std::array::from_fn(|k| {
                if ch == 0 || ch as usize == k + 1 {
                    one - e[k]
                } else {
                    e[k]
                }
            });
            dec3([0, 1, 2].map(|k| o[k] + (e[k] - o[k]) * blend))
        }
        OpKind::AscCdl => {
            let p0 = next();
            let p1 = next();
            let p2 = next();
            let (s, sat) = ([p0[0], p0[1], p0[2]], p0[3]);
            let o = [p1[0], p1[1], p1[2]];
            let pw = [p2[0], p2[1], p2[2]];
            let e = enc3(c);
            dec3(asc_cdl_srgb(e, s, o, pw, sat))
        }
        OpKind::ChannelMix => {
            let r = next();
            let g = next();
            let b = next();
            let v = enc3(c);
            let row = |m: [N; 4]| (m[0] * v[0] + m[1] * v[1] + m[2] * v[2] + m[3]).clamp(zero, one);
            dec3([row(r), row(g), row(b)])
        }
        OpKind::Vignette { round_sign } => {
            let p0 = next();
            let p1 = next();
            let (abs_amt, mid, round, feather) = (p0[0], p0[1], p0[2], p0[3]);
            let tgt = [p1[0], p1[1], p1[2]];
            let two = N::lit(2.0);
            let three = N::lit(3.0);
            let w = coord.size[0];
            let h = coord.size[1];
            let mut nx = (coord.px[0] + half) / w * two - one;
            let ny = (coord.px[1] + half) / h * two - one;
            if round_sign > 0 {
                let aspect = w / h;
                nx = nx * (one + (aspect - one) * round);
            }
            let d = if round_sign < 0 {
                let p_exp = two + (-round) * N::lit(6.0);
                let inv_p = one / p_exp;
                (nx.abs().powf(p_exp) + ny.abs().powf(p_exp)).powf(inv_p) / two.powf(inv_p)
            } else {
                (nx * nx + ny * ny).sqrt() / N::lit(std::f32::consts::SQRT_2)
            };
            let e0 = mid - feather * half;
            let e1 = mid + feather * half;
            let t = ((d - e0) / (e1 - e0).max(N::lit(1e-6))).clamp(zero, one);
            let edge = t * t * (three - two * t);
            let ec = enc3(c);
            let k = edge * abs_amt;
            dec3([0, 1, 2].map(|i| ec[i] + (tgt[i] - ec[i]) * k))
        }
        OpKind::Lumetri { flags, look } => {
            let two = N::lit(2.0);
            let three = N::lit(3.0);
            let lin_in = if (flags & LUMETRI_GAIN) != 0 {
                let ge = next();
                [c[0] * ge[0], c[1] * ge[1], c[2] * ge[2]]
            } else {
                c
            };
            let mut v = if exact_srgb_entry {
                enc3_exact(lin_in)
            } else {
                enc3(lin_in)
            };
            if (flags & LUMETRI_TONE) != 0 {
                let p = next();
                let (b0, inv_denom, sh_k, hl_k) = (p[0], p[1], p[2], p[3]);
                v = [0, 1, 2].map(|k| (v[k] - b0) * inv_denom);
                let l = luma709(v);
                let ws_val = (one - l).clamp(zero, one);
                let ws = ws_val * ws_val * ws_val;
                let whl_val = l.clamp(zero, one);
                let whl = whl_val * whl_val * whl_val;
                let nl = (l + sh_k * ws + hl_k * whl).max(zero);
                v = l.if_at_most(
                    N::lit(1e-5),
                    || v,
                    || {
                        let k = nl / l;
                        [v[0] * k, v[1] * k, v[2] * k]
                    },
                );
            }
            if (flags & LUMETRI_CORE_MASK) != 0 {
                let p = next();
                let (contrast, faded, sat, vib) = (p[0], p[1], p[2], p[3]);
                if (flags & LUMETRI_CONTRAST) != 0 {
                    let k = one + contrast;
                    let q = [
                        v[0].clamp(zero, one),
                        v[1].clamp(zero, one),
                        v[2].clamp(zero, one),
                    ];
                    let sc = [0, 1, 2].map(|i| q[i] * q[i] * (three - two * q[i]));
                    v = one.if_at_most(
                        k,
                        || [0, 1, 2].map(|i| q[i] + (sc[i] - q[i]) * (k - one)),
                        || [0, 1, 2].map(|i| half + (q[i] - half) * k),
                    );
                }
                if (flags & LUMETRI_FADED) != 0 {
                    let scale = one - N::lit(0.25) * faded;
                    let lift = N::lit(0.12) * faded;
                    v = [0, 1, 2].map(|i| v[i] * scale + lift);
                }
                if (flags & LUMETRI_CREATIVE) != 0 {
                    let st_k = next();
                    let ht_k = next();
                    let l2 = luma709(v).clamp(zero, one);
                    let nl2 = one - l2;
                    v = [0, 1, 2].map(|i| v[i] + st_k[i] * nl2 + ht_k[i] * l2);
                }
                if (flags & LUMETRI_SAT) != 0 {
                    let l3 = luma709(v);
                    let cur_sat = v[0].max(v[1]).max(v[2]) - v[0].min(v[1]).min(v[2]);
                    let sat_mult = sat * (one + vib * (one - cur_sat.clamp(zero, one)));
                    v = [0, 1, 2].map(|i| l3 + (v[i] - l3) * sat_mult);
                }
            } else if (flags & LUMETRI_CREATIVE) != 0 {
                let st_k = next();
                let ht_k = next();
                let l2 = luma709(v).clamp(zero, one);
                let nl2 = one - l2;
                v = [0, 1, 2].map(|i| v[i] + st_k[i] * nl2 + ht_k[i] * l2);
            }
            if (flags & LUMETRI_VIGNETTE) != 0 {
                let p = next();
                let (va, vmid, vfeather, vround_aspect) = (p[0], p[1], p[2], p[3]);
                let nx = (coord.px[0] / coord.size[0] - half) * two * vround_aspect;
                let ny = (coord.px[1] / coord.size[1] - half) * two;
                let d = (nx * nx + ny * ny).sqrt() / N::lit(std::f32::consts::SQRT_2);
                let edge = ((d - vmid * N::lit(0.9)) / (vfeather * N::lit(0.9))).clamp(zero, one);
                let e2 = edge * edge * (three - two * edge);
                let k = one + va * N::lit(0.2) * e2;
                v = va.if_at_most(
                    zero,
                    || {
                        let km = k.max(zero);
                        [v[0] * km, v[1] * km, v[2] * km]
                    },
                    || [0, 1, 2].map(|i| v[i] + (one - v[i]) * (k - one)),
                );
            }
            if look > 0 || (flags & LUMETRI_WHEELS) != 0 {
                // Exact equivalence to `dec(v)` followed by `enc(c)` between basic and look/wheels
                // without paying any sRGB <-> linear transcendental round-trip!
                v = [
                    v[0].clamp(zero, one),
                    v[1].clamp(zero, one),
                    v[2].clamp(zero, one),
                ];
                if look > 0 {
                    let look_k = next()[0];
                    let looked = apply_lumetri_look(look, v);
                    v = [0, 1, 2].map(|i| v[i] + (looked[i] - v[i]) * look_k);
                }
                if (flags & LUMETRI_WHEELS) != 0 {
                    let lift = next();
                    let mid = next();
                    let gain = next();
                    let l = luma709(v).clamp(zero, one);
                    let wsh = (one - l) * (one - l);
                    let whi = l * l;
                    let wmid = (one - wsh - whi).max(zero);
                    v = [0, 1, 2]
                        .map(|i| (v[i] + lift[i] * wsh + mid[i] * wmid) * (one + gain[i] * whi));
                }
            }
            dec3(v)
        }
        OpKind::PhotoFilter => {
            let p0 = next();
            let p1 = next();
            let (color, density, keep) = ([p0[0], p0[1], p0[2]], p0[3], p1[0]);
            let x = [
                c[0].clamp(zero, one).linear_to_srgb(),
                c[1].clamp(zero, one).linear_to_srgb(),
                c[2].clamp(zero, one).linear_to_srgb(),
            ];
            let o: [N; 3] = std::array::from_fn(|k| x[k] + (x[k] * color[k] - x[k]) * density);
            let o = keep.if_at_most(
                zero,
                || o,
                || {
                    let (was, is) = (luma709(x), luma709(o).max(N::lit(1e-6)));
                    [o[0] * was / is, o[1] * was / is, o[2] * was / is]
                },
            );
            dec3(o)
        }
        OpKind::Cineon(way) => {
            let p0 = next();
            let p1 = next();
            let told = Cineon {
                black: p0[0],
                white: p0[1],
                black_inside: p0[2],
                white_inside: p0[3],
                gamma: p1[0],
                rolloff: p1[1],
                offset: p1[2],
            };
            let e = enc3(c);
            dec3([0, 1, 2].map(|k| cineon(e[k], way, &told).clamp(zero, one)))
        }
        OpKind::ColorMatrix { linear, clamp_out } => {
            let r = next();
            let g = next();
            let b = next();
            if linear {
                let out = apply_color_matrix_num(c, [r, g, b]);
                if clamp_out {
                    [
                        out[0].clamp(zero, one),
                        out[1].clamp(zero, one),
                        out[2].clamp(zero, one),
                    ]
                } else {
                    out
                }
            } else {
                let e = enc3(c);
                let out = apply_color_matrix_num(e, [r, g, b]);
                if clamp_out {
                    dec3(out)
                } else {
                    [
                        out[0].max(zero).srgb_to_linear(),
                        out[1].max(zero).srgb_to_linear(),
                        out[2].max(zero).srgb_to_linear(),
                    ]
                }
            }
        }
        OpKind::ToneLut1D { row } => {
            let e = enc3(c);
            let lut = luts.get(row as usize).map(Arc::as_ref);
            dec3([0, 1, 2].map(|k| e[k].sample_lut1d(lut, k, row)))
        }
        OpKind::ColorBasic { flags } => {
            let core = if (flags & BASIC_CORE_MASK) != 0 {
                Some(next())
            } else {
                None
            };
            let eq_y = if (flags & BASIC_EQ_Y_MASK) != 0 {
                Some(next())
            } else {
                None
            };
            let eq_c = if (flags & BASIC_EQ_CHROMA_MASK) != 0 {
                Some(next())
            } else {
                None
            };
            let bal = if (flags & BASIC_BALANCE) != 0 {
                Some(next())
            } else {
                None
            };
            let mut e = enc3(c);
            if (flags & BASIC_EXPOSURE) != 0
                && let Some(p) = core
            {
                let gain = p[0];
                e = [0, 1, 2].map(|i| (e[i] * gain).clamp(zero, one));
            }
            if (flags & BASIC_EQ_MASK) != 0 {
                let c255 = N::lit(255.0);
                let c256 = N::lit(256.0);
                let y0 = N::lit(16.0)
                    + N::lit(219.0)
                        * (N::lit(0.299) * e[0] + N::lit(0.587) * e[1] + N::lit(0.114) * e[2]);
                let cb0 = N::lit(128.0)
                    + N::lit(224.0)
                        * (N::lit(-0.168_736) * e[0] - N::lit(0.331_264) * e[1] + half * e[2]);
                let cr0 = N::lit(128.0)
                    + N::lit(224.0)
                        * (half * e[0] - N::lit(0.418_688) * e[1] - N::lit(0.081_312) * e[2]);
                let y_code = if (flags & BASIC_EQ_Y_AFFINE) != 0
                    && let Some(p) = eq_y
                {
                    (y0 * p[0] + p[1]).clamp(zero, c255)
                } else if (flags & BASIC_EQ_Y_GAMMA) != 0
                    && let Some(p) = eq_y
                {
                    let v = p[0] * (y0 / c255 - half) + half + p[1];
                    let [out] = v.if_at_most(
                        zero,
                        || [zero],
                        || [(v.max(N::lit(1e-12)).powf(p[2]) * c256).min(c255)],
                    );
                    out.clamp(zero, c255)
                } else {
                    y0
                };
                let (cb_code, cr_code) = if (flags & BASIC_EQ_CHROMA_AFFINE) != 0
                    && let Some(p) = eq_c
                {
                    (
                        (cb0 * p[0] + p[1]).clamp(zero, c255),
                        (cr0 * p[0] + p[1]).clamp(zero, c255),
                    )
                } else if (flags & BASIC_EQ_CHROMA_GAMMA) != 0
                    && let Some(p) = eq_c
                {
                    let apply_g = |code: N| {
                        let v = p[0] * (code / c255 - half) + half;
                        let [out] = v.if_at_most(
                            zero,
                            || [zero],
                            || [(v.max(N::lit(1e-12)) * c256).min(c255)],
                        );
                        out.clamp(zero, c255)
                    };
                    (apply_g(cb0), apply_g(cr0))
                } else {
                    (cb0, cr0)
                };
                let y = (y_code - N::lit(16.0)) / N::lit(219.0);
                let cb = (cb_code - N::lit(128.0)) / N::lit(224.0);
                let cr = (cr_code - N::lit(128.0)) / N::lit(224.0);
                e = [
                    (y + N::lit(1.402) * cr).clamp(zero, one),
                    (y - N::lit(0.344_136) * cb - N::lit(0.714_136) * cr).clamp(zero, one),
                    (y + N::lit(1.772) * cb).clamp(zero, one),
                ];
            }
            if (flags & BASIC_BALANCE) != 0
                && let Some(p) = bal
            {
                let l = e[0].max(e[1]).max(e[2]) + e[0].min(e[1]).min(e[2]);
                let ws = ((N::lit(0.333) - l) * N::lit(4.0) + half).clamp(zero, one) * N::lit(0.7);
                let wh =
                    ((l + N::lit(0.333) - one) * N::lit(4.0) + half).clamp(zero, one) * N::lit(0.7);
                let hl = p[3];
                let r1 = (e[0] + p[0] * ws + hl * wh).clamp(zero, one);
                let g1 = (e[1] + p[1] * ws + hl * wh).clamp(zero, one);
                let b1 = (e[2] + p[2] * ws + hl * wh).clamp(zero, one);
                // Preserve lightness matching `kerf_draw::correct::preserve_lightness`, avoiding
                // `0/0` in eager `select` via `sat * min(l_half, 1 - l_half) = 0.5 * (mx - mn)`.
                let mx = r1.max(g1).max(b1);
                let mn = r1.min(g1).min(b1);
                let d = mx - mn;
                let safe_d = d.max(N::lit(1e-6));
                let h_r = N::lit(60.0) * ((g1 - b1) / safe_d);
                let h_g = N::lit(60.0) * (N::lit(2.0) + (b1 - r1) / safe_d);
                let h_b = N::lit(60.0) * (N::lit(4.0) + (r1 - g1) / safe_d);
                let [h_gb] = mx.if_at_most(g1, || [h_g], || [h_b]);
                let [h_rgb] = mx.if_at_most(r1, || [h_r], || [h_gb]);
                let [h_raw] = d.if_at_most(zero, || [zero], || [h_rgb]);
                let [hue] = zero.if_at_most(h_raw, || [h_raw], || [h_raw + N::lit(360.0)]);
                let l_half = l * half;
                let min_l = l_half.min(one - l_half);
                let [a_l] = min_l.if_at_most(N::lit(1e-7), || [zero], || [half * d]);
                let [a_mn] = mn.if_at_most(zero, || [zero], || [a_l]);
                let [a] = one.if_at_most(mx, || [zero], || [a_mn]);
                let ch = |n: f32| {
                    let k = (N::lit(n) + hue / N::lit(30.0)).rem_euclid(N::lit(12.0));
                    let f = (k - N::lit(3.0)).min(N::lit(9.0) - k).clamp(-one, one);
                    (l_half - a * f).clamp(zero, one)
                };
                e = [ch(0.0), ch(8.0), ch(4.0)];
            }
            if (flags & BASIC_VIBRANCE) != 0
                && let Some(p) = core
            {
                let vib = p[1];
                let vib_sign = p[2];
                let sat = e[0].max(e[1]).max(e[2]) - e[0].min(e[1]).min(e[2]);
                let luma =
                    N::lit(0.212_656) * e[0] + N::lit(0.715_158) * e[1] + N::lit(0.072_186) * e[2];
                let scale = one + vib * (one + vib_sign * sat);
                e = [0, 1, 2].map(|i| (luma + (e[i] - luma) * scale).clamp(zero, one));
            }
            dec3(e)
        }
        OpKind::AlphaAdjust | OpKind::Unmult => c,
    }
}

#[inline(always)]
fn apply_alpha_op<N: Num>(p: [N; 4], kind: OpKind, mut next: impl FnMut() -> [N; 4]) -> [N; 4] {
    let (zero, one, eps) = (N::lit(0.0), N::lit(1.0), N::lit(1e-6));
    match kind {
        OpKind::Invert(4) => {
            let blend = next()[0];
            let a = p[3];
            let na = one - a;
            let [k] = a.if_at_most(eps, || [zero], || [na / a]);
            let out_a = na * (one - blend) + a * blend;
            [p[0] * k, p[1] * k, p[2] * k, out_a]
        }
        OpKind::AlphaAdjust => {
            let p0 = next();
            let (opacity, ignore, invert, mask_only) = (p0[0], p0[1], p0[2], p0[3]);
            let a0 = p[3];
            let c = a0.if_at_most(
                eps,
                || [zero, zero, zero],
                || [p[0] / a0, p[1] / a0, p[2] / a0],
            );
            let [a1] = ignore.if_at_most(zero, || [a0], || [one]);
            let [a2] = invert.if_at_most(zero, || [a1], || [one - a1]);
            let a = (a2 * opacity).clamp(zero, one);
            mask_only.if_at_most(
                zero,
                || [c[0] * a, c[1] * a, c[2] * a, a],
                || {
                    let g = a.srgb_to_linear();
                    [g, g, g, one]
                },
            )
        }
        OpKind::Unmult => {
            let p0 = next();
            let p1 = next();
            let told = Unmult {
                white: p0[0],
                start: p0[1],
                width: p0[2],
                decontaminate: p0[3],
                clip: p1[0],
            };
            let a0 = p[3];
            let kept = a0.if_at_most(
                eps,
                || [zero; 4],
                || {
                    let v = [
                        (p[0] / a0).clamp(zero, one).linear_to_srgb(),
                        (p[1] / a0).clamp(zero, one).linear_to_srgb(),
                        (p[2] / a0).clamp(zero, one).linear_to_srgb(),
                    ];
                    [v[0] * a0, v[1] * a0, v[2] * a0, a0]
                },
            );
            let u = unmult(kept, &told);
            let a1 = u[3].clamp(zero, one);
            a1.if_at_most(
                eps,
                || [zero; 4],
                || {
                    let v = [
                        (u[0] / a1).clamp(zero, one).srgb_to_linear(),
                        (u[1] / a1).clamp(zero, one).srgb_to_linear(),
                        (u[2] / a1).clamp(zero, one).srgb_to_linear(),
                    ];
                    [v[0] * a1, v[1] * a1, v[2] * a1, a1]
                },
            )
        }
        _ => p,
    }
}

/// Apply a sequence of [`OpKind`]s to a premultiplied linear RGBA pixel over any [`Num`].
/// Consecutive RGB-only ops share a single unpremultiply/repremultiply region so intermediate
/// color-gauge round-trips cancel automatically inside [`Graph`].
#[inline(always)]
pub(crate) fn eval_chain_at<N: Num>(
    mut p: [N; 4],
    kinds: &[OpKind],
    coord: CoordCtx<N>,
    luts: &[Arc<ToneLut1D>],
    mut next_param: impl FnMut() -> [N; 4],
) -> [N; 4] {
    let eps = N::lit(1e-6);
    let mut i = 0;
    while i < kinds.len() {
        if kinds[i].rgb_only() {
            let start = i;
            while i < kinds.len() && kinds[i].rgb_only() {
                i += 1;
            }
            let run = &kinds[start..i];
            let a = p[3];
            p = a.if_at_most(
                eps,
                || p,
                || {
                    let mut c = [p[0] / a, p[1] / a, p[2] / a];
                    let mut prev_lumetri = false;
                    for &kind in run {
                        let is_lumetri = matches!(kind, OpKind::Lumetri { .. });
                        c = apply_rgb_op(
                            c,
                            kind,
                            coord,
                            prev_lumetri && is_lumetri,
                            luts,
                            &mut next_param,
                        );
                        prev_lumetri = is_lumetri;
                    }
                    [c[0] * a, c[1] * a, c[2] * a, a]
                },
            );
        } else {
            p = apply_alpha_op(p, kinds[i], &mut next_param);
            i += 1;
        }
    }
    p
}

/// Apply a sequence of [`OpKind`]s to a premultiplied linear RGBA pixel over any [`Num`].
#[inline(always)]
pub fn eval_chain<N: Num>(
    p: [N; 4],
    kinds: &[OpKind],
    next_param: impl FnMut() -> [N; 4],
) -> [N; 4] {
    let coord = CoordCtx {
        px: [N::lit(0.0), N::lit(0.0)],
        size: [N::lit(1.0), N::lit(1.0)],
    };
    eval_chain_at(p, kinds, coord, &[], next_param)
}

/// Evaluate a slice of runtime [`PixelOp`]s over any [`Num`] (`f32` or [`crate::dual::Dual`]) at
/// pixel `(px_x, px_y)` on a canvas `(size_x, size_y)`.
pub fn eval_fused_at<N: Num>(mut p: [N; 4], ops: &[PixelOp], px: [N; 2], size: [N; 2]) -> [N; 4] {
    let packed = pack_params(ops);
    let kinds = op_kinds(ops);
    let luts: Vec<Arc<ToneLut1D>> = ops
        .iter()
        .filter_map(|op| match op {
            PixelOp::ToneLut1D { lut } => Some(Arc::clone(lut)),
            _ => None,
        })
        .collect();
    let coord = CoordCtx { px, size };
    let eps = N::lit(1e-6);
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < kinds.len() {
        if kinds[i].rgb_only() {
            let start = i;
            let mut run_vec4s = 0usize;
            while i < kinds.len() && kinds[i].rgb_only() {
                run_vec4s += kinds[i].vec4s();
                i += 1;
            }
            let run = &kinds[start..i];
            let run_start = cursor;
            cursor += run_vec4s;
            let a = p[3];
            p = a.if_at_most(
                eps,
                || p,
                || {
                    let mut idx = run_start;
                    let mut c = [p[0] / a, p[1] / a, p[2] / a];
                    let mut prev_lumetri = false;
                    for &kind in run {
                        let is_lumetri = matches!(kind, OpKind::Lumetri { .. });
                        c = apply_rgb_op(c, kind, coord, prev_lumetri && is_lumetri, &luts, || {
                            let row = packed[idx];
                            idx += 1;
                            row.map(N::lit)
                        });
                        prev_lumetri = is_lumetri;
                    }
                    [c[0] * a, c[1] * a, c[2] * a, a]
                },
            );
        } else {
            let mut idx = cursor;
            cursor += kinds[i].vec4s();
            p = apply_alpha_op(p, kinds[i], || {
                let row = packed[idx];
                idx += 1;
                row.map(N::lit)
            });
            i += 1;
        }
    }
    p
}

/// Evaluate a slice of runtime [`PixelOp`]s over any [`Num`] (`f32` or [`crate::dual::Dual`]) with
/// indexed parameter lookup (always safe under lazy short-circuiting).
pub fn eval_fused<N: Num>(p: [N; 4], ops: &[PixelOp]) -> [N; 4] {
    eval_fused_at(
        p,
        ops,
        [N::lit(0.0), N::lit(0.0)],
        [N::lit(1.0), N::lit(1.0)],
    )
}

/// Compiled WGSL compute shader for a fused sequence of pointwise ops.
#[derive(Clone, Debug)]
pub struct FusedShader {
    pub wgsl: String,
    pub param_vec4s: usize,
    pub stats: GraphStats,
}

pub(crate) const FUSED_HELPERS: &str = r#"fn lin_to_srgb(v: f32) -> f32 {
    if v <= 0.0031308 {
        return v * 12.92;
    }
    return 1.055 * pow(max(v, 0.0), 1.0 / 2.4) - 0.055;
}

fn srgb_to_lin(v: f32) -> f32 {
    if v <= 0.04045 {
        return v / 12.92;
    }
    return pow((max(v, 0.0) + 0.055) / 1.055, 2.4);
}

fn kpow(x: f32, y: f32) -> f32 {
    if x <= 0.0 {
        if y == 0.0 {
            return 1.0;
        }
        if y > 0.0 {
            return 0.0;
        }
        return 3.0e38;
    }
    return pow(x, y);
}

fn khash21(x: f32, y: f32) -> f32 {
    let x_ok = (x - x) == 0.0;
    let y_ok = (y - y) == 0.0;
    let xc = select(0.0, clamp(x, -2147483000.0, 2147483000.0), x_ok);
    let yc = select(0.0, clamp(y, -2147483000.0, 2147483000.0), y_ok);
    let xi = select(0u, bitcast<u32>(i32(floor(xc + 1e-4))), x_ok);
    let yi = select(0u, bitcast<u32>(i32(floor(yc + 1e-4))), y_ok);
    var h = xi * 374761393u + yi * 668265263u;
    h = (h ^ (h >> 13u)) * 1274126177u;
    h = h ^ (h >> 16u);
    return f32(h >> 8u) * (1.0 / 16777216.0);
}
"#;

pub(crate) const FUSED_LUT1D_HELPERS: &str = r#"fn sample_lut1d_r(v: f32, row: i32) -> f32 {
    let t = clamp(v, 0.0, 1.0) * 1024.0;
    let i0 = i32(t);
    let i1 = min(i0 + 1, 1024);
    let f = t - f32(i0);
    let a = textureLoad(aux, vec2<i32>(i0, row), 0).x;
    let b = textureLoad(aux, vec2<i32>(i1, row), 0).x;
    return a + (b - a) * f;
}

fn sample_lut1d_g(v: f32, row: i32) -> f32 {
    let t = clamp(v, 0.0, 1.0) * 1024.0;
    let i0 = i32(t);
    let i1 = min(i0 + 1, 1024);
    let f = t - f32(i0);
    let a = textureLoad(aux, vec2<i32>(i0, row), 0).y;
    let b = textureLoad(aux, vec2<i32>(i1, row), 0).y;
    return a + (b - a) * f;
}

fn sample_lut1d_b(v: f32, row: i32) -> f32 {
    let t = clamp(v, 0.0, 1.0) * 1024.0;
    let i0 = i32(t);
    let i1 = min(i0 + 1, 1024);
    let f = t - f32(i0);
    let a = textureLoad(aux, vec2<i32>(i0, row), 0).z;
    let b = textureLoad(aux, vec2<i32>(i1, row), 0).z;
    return a + (b - a) * f;
}
"#;

/// Compile a sequence of [`OpKind`]s into a single OpenCL-safe WGSL compute shader with entry point
/// `fused` matching `kerf_gpu::kernel_layout`.
pub fn compile_fused(kinds: &[OpKind]) -> FusedShader {
    let vec4s = param_vec4s(kinds);
    let all_rgb = kinds.iter().all(|k| k.rgb_only());
    let has_lut = kinds.iter().any(|k| matches!(k, OpKind::ToneLut1D { .. }));
    let (graph, roots) = if all_rgb {
        Graph::trace(|| {
            let mut cursor = 0usize;
            let coord = CoordCtx {
                px: [Graph::input("f32(id.x)"), Graph::input("f32(id.y)")],
                size: [Graph::input("f32(size.x)"), Graph::input("f32(size.y)")],
            };
            let mut c = [
                Graph::input("c.x"),
                Graph::input("c.y"),
                Graph::input("c.z"),
            ];
            let mut prev_lumetri = false;
            for &kind in kinds {
                let is_lumetri = matches!(kind, OpKind::Lumetri { .. });
                c = apply_rgb_op(c, kind, coord, prev_lumetri && is_lumetri, &[], || {
                    let slot = cursor;
                    cursor += 1;
                    [
                        Graph::input(format!("u.p[{slot}u].x")),
                        Graph::input(format!("u.p[{slot}u].y")),
                        Graph::input(format!("u.p[{slot}u].z")),
                        Graph::input(format!("u.p[{slot}u].w")),
                    ]
                });
                prev_lumetri = is_lumetri;
            }
            vec![c[0], c[1], c[2]]
        })
    } else {
        Graph::trace(|| {
            let mut cursor = 0usize;
            let coord = CoordCtx {
                px: [Graph::input("f32(id.x)"), Graph::input("f32(id.y)")],
                size: [Graph::input("f32(size.x)"), Graph::input("f32(size.y)")],
            };
            let q = [
                Graph::input("q.x"),
                Graph::input("q.y"),
                Graph::input("q.z"),
                Graph::input("q.w"),
            ];
            let out = eval_chain_at(q, kinds, coord, &[], || {
                let slot = cursor;
                cursor += 1;
                [
                    Graph::input(format!("u.p[{slot}u].x")),
                    Graph::input(format!("u.p[{slot}u].y")),
                    Graph::input(format!("u.p[{slot}u].z")),
                    Graph::input(format!("u.p[{slot}u].w")),
                ]
            });
            out.to_vec()
        })
    };

    let (graph, roots) = graph.saturate_egraph(&roots, EGraphLimits::default());
    let (body, exprs, stats) = graph.emit_wgsl_body(&roots, "    ");
    let lut_helpers = if has_lut { FUSED_LUT1D_HELPERS } else { "" };
    let store = if all_rgb {
        format!(
            "    if q.a <= 1e-6 {{\n        textureStore(dst, coord, q);\n        return;\n    }}\n    let c = q.rgb / q.a;\n{body}    textureStore(dst, coord, vec4({} * q.a, {} * q.a, {} * q.a, q.a));\n",
            exprs[0], exprs[1], exprs[2]
        )
    } else {
        format!(
            "{body}    textureStore(dst, coord, vec4({}, {}, {}, {}));\n",
            exprs[0], exprs[1], exprs[2], exprs[3]
        )
    };

    let wgsl = format!(
        "struct U {{\n    p: array<vec4<f32>, {vec4s}>,\n}};\n\n@group(0) @binding(0) var<uniform> u: U;\n@group(0) @binding(1) var src: texture_2d<f32>;\n@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;\n@group(0) @binding(3) var aux: texture_2d<f32>;\n\n{FUSED_HELPERS}{lut_helpers}\n@compute @workgroup_size(16, 16)\nfn fused(@builtin(global_invocation_id) id: vec3<u32>) {{\n    let size = textureDimensions(dst);\n    if id.x >= size.x || id.y >= size.y {{\n        return;\n    }}\n    let coord = vec2<i32>(id.xy);\n    let q = textureLoad(src, coord, 0);\n{store}}}\n"
    );

    FusedShader {
        wgsl,
        param_vec4s: vec4s,
        stats,
    }
}
