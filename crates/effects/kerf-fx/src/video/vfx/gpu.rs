//! The GPU's side of the effects Kerf's looks are made of, and of those an editor needs exact
//! (`kernels.wgsl`, and what `kerf_kernel` writes out on the end of it). The CPU code stays the
//! reference and is unchanged: [`Kernel::eval`] reads the same parameters the same way, and a test
//! compares each kernel with [`effects::apply`](crate::video::effects::apply).

mod eval;
mod lumetri;
mod run;
mod stage;
#[cfg(test)]
mod tests;

pub use lumetri::Lumetri;

use super::*;
use crate::video::gpufx::FxOp;
use kerf_color::luma709;
use kerf_gpu::Gpu;

/// One of these effects with its parameters read.
#[derive(Clone, Debug, PartialEq)]
pub enum Kernel {
    /// It changes nothing as set.
    Nothing,
    Noise {
        amount: f32,
        grain: f32,
        colored: bool,
        clip: bool,
        /// The frame's three hashes, each by `hash3`'s constant.
        hashes: [u64; 3],
    },
    ColorKey {
        /// The key's y, cb, cr.
        key: [f32; 3],
        tolerance: f32,
        softness: f32,
    },
    LumaKey {
        threshold: f32,
        cutoff: f32,
    },
    LogoCutout {
        background: [f32; 3],
        threshold: f32,
        softness: f32,
        unmultiply: bool,
        invert: bool,
    },
    UltraKey(Box<UltraKey>),
    RadialZoom {
        kind: u32,
        center: [f32; 2],
        zoom: f32,
        arc: f32,
        quality: f32,
    },
    /// A Lumetri using what its plain numbers do not say.
    Lumetri(Box<Lumetri>),
    /// Add Grain, whose picture is encoded and decoded as a kept effect's is.
    Grain(Box<Grain>),
    Mosaic {
        /// A block's width and height, in pixels.
        block: [f32; 2],
        /// How many blocks there are across and down.
        blocks: [u32; 2],
        soft: f32,
    },
    /// A color effect kept from EffectCraft, on a pixel as `kept::encoded` makes one, which goes back
    /// as `kept::decode_into` takes one, all in a pass.
    Kept(Box<KeptColor>),
    Cineon {
        /// From log to linear (0), from linear to log (1), or from log to log.
        way: u32,
        told: kerf_kernel::Cineon<f32>,
    },
    /// The Key Cleaner, kept from EffectCraft: a key's soft edge given the colors around it, and
    /// its matte more contrast.
    KeyCleaner {
        /// The box passes that find the colors around a pixel, each way, where it looks for any.
        around: Option<Vec<u32>>,
        strength: f32,
        contrast: f32,
        reduce_chatter: bool,
    },
    /// The Simple Choker, kept from EffectCraft, drawing its matte in or spreading it out.
    Choke {
        /// The whole pixels its matte moves by, and how far toward one more.
        radius: u32,
        between: f32,
        /// Whether it moves at all: a view of the matte alone does not.
        choked: bool,
        /// True when spreading the matte outward (`chokeMatte < 0`), false when choking inward.
        dilate: bool,
        matte: bool,
    },
    /// Optics Compensation, kept from EffectCraft: a lens's curve put in or taken out.
    Optics {
        center: [f32; 2],
        /// How much the result is scaled to fit or fill the picture.
        fit: f32,
        focal: f32,
        /// The distance from the center its field of view is measured to, and half that field.
        reach: f32,
        half: f32,
        reverse: bool,
    },
    /// A 360° frame turned, or seen through another field of view (`immersive`).
    Sphere {
        turn: [[f32; 3]; 3],
        /// How much of the sphere the frame holds, across and down.
        share: [f32; 2],
        layout: u32,
    },
    /// A flat picture put on a 360° frame.
    PlaneToSphere {
        turn: [[f32; 3]; 3],
        /// The tangent of half the picture's width on the sphere.
        half: f32,
        feather: f32,
        layout: u32,
    },
    Lens {
        center: [f32; 2],
        /// Half of the picture's diagonal, which its curvature is measured by.
        reach: f32,
        curvature: f32,
    },
    /// Bilateral Blur (`blur.bilateral`): Gaussian spatial × Gaussian range edge-preserving blur.
    Bilateral {
        ri: u32,
        stride: u32,
        r2_lim: f32,
        sig_s2: f32,
        sig_r2: f32,
        colorize: bool,
    },
    /// Median filter (`noise.median`) on linear RGBA over `(2r+1)²`.
    Median {
        radius: u32,
    },
    /// Dust & Scratches (`noise.dustscratches`): 512-level median replacement above `threshold`.
    DustScratches {
        radius: u32,
        threshold: f32,
        on_alpha: bool,
    },
    /// Auto Levels (`kind = 0`), Auto Contrast (`kind = 1`), Auto Color (`kind = 2`).
    AutoCorrect {
        kind: u32,
        black_clip: f32,
        white_clip: f32,
        snap_midtones: bool,
        blend: f32,
    },
    /// Shadow/Highlight tonal recovery with optional GPU histogram auto-amounts & black/white clip.
    ShadowHighlight(Box<ShadowHighlight>),
    /// Advanced Spill Suppressor Standard (`method = 0`): GPU auto-dominant-channel detection.
    AutoSpill {
        amount: f32,
        range: f32,
        luma: f32,
    },
    /// Detail-preserving Upscale (`distort.upscale`): Catmull-Rom 4×4 bicubic + pre-denoise + detail.
    Upscale(Box<Upscale>),
    /// 360° VR Blur (`mode = 0`), VR Sharpen (`mode = 1`), and VR De-Noise (`mode = 2`).
    VrFilter {
        mode: u32,
        layout: u32,
        sigma: f32,
        param: f32,
        show_noise: bool,
    },
}

/// Detail-preserving Upscale parameters for GPU execution (`distort.upscale`).
#[derive(Clone, Debug, PartialEq)]
pub struct Upscale {
    pub w_up: u32,
    pub h_up: u32,
    pub kx: f32,
    pub ky: f32,
    pub off_x: f32,
    pub off_y: f32,
    pub bilinear_alpha: bool,
    pub noise_radii: Vec<u32>,
    pub detail: f32,
    pub detail_radii: Vec<u32>,
}

/// Shadow/Highlight parameters for GPU execution (`color.shadowhighlight`).
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowHighlight {
    pub auto_amounts: bool,
    pub shadow_amount: f32,
    pub highlight_amount: f32,
    pub shadow_tonal_width: f32,
    pub highlight_tonal_width: f32,
    pub shadow_radii: Vec<u32>,
    pub highlight_radii: Vec<u32>,
    pub color_correction: f32,
    pub midtone_contrast: f32,
    pub blend: f32,
    pub black_clip: f32,
    pub white_clip: f32,
}

/// What [`Kernel::Kept`] does between the way there and the way back.
#[derive(Clone, Debug, PartialEq)]
pub enum KeptColor {
    /// Nothing, which an effect that changes nothing as set still goes there and back for.
    Through,
    PhotoFilter(kerf_kernel::PhotoFilter<f32>),
    Unmult(kerf_kernel::Unmult<f32>),
    Curves {
        /// Which of the master, red, green, blue, and alpha have a curve, a bit to each.
        curved: u32,
        /// [`curves_table`].
        table: Vec<f32>,
    },
    HueSaturation {
        /// The master's hue, as a share of a turn, and its saturation and lightness.
        master: [f32; 3],
        /// The hue, saturation, and lightness it colorizes by, when it does.
        colorize: Option<[f32; 3]>,
        ranges: Vec<kerf_raster_fx::HueRange>,
    },
    SelectiveColor {
        /// The cyan, magenta, yellow, and black taken from each of its nine ranges.
        take: [[f32; 4]; 9],
        relative: bool,
    },
    /// The Advanced Spill Suppressor told its key (`keying::advanced_spill`, its Ultra method).
    Spill {
        /// Which of red, green, and blue the key is most of.
        primary: u32,
        amount: f32,
        range: f32,
        luma: f32,
        /// The key's hue, and how far from it, of a turn's half, spill is still taken.
        key_hue: f32,
        tolerance: f32,
        desaturate: f32,
        neutral: f32,
    },
}

/// How many steps a curve of Curves is kept at between 0 and 1, as `Curve::eval` reads it.
const KEPT_CURVE_STEPS: usize = 1024;

/// The table `curves` reads: a row with a step of the master, red, green, and blue curves to a pixel,
/// a row of alpha's, and two rows with each curve's first and last point and the slope it goes on by
/// past it. `None` for a curve with a point outside 0 to 1, where it is not a line past its ends.
pub fn curves_table(curves: &[Option<kerf_raster_fx::Curve>; 5]) -> Option<Vec<f32>> {
    let w = KEPT_CURVE_STEPS + 1;
    let mut px = vec![0.0; w * 4 * 4];
    for (which, curve) in curves.iter().enumerate() {
        let Some(curve) = curve else {
            continue;
        };
        let [first, last] = curve.ends();
        if first[0] < 0.0 || last[0] > 1.0 || curve.table().len() != w {
            return None;
        }
        let (row, channel) = (which / 4, which % 4);
        for (step, value) in curve.table().iter().enumerate() {
            px[(row * w + step) * 4 + channel] = *value;
        }
        for (row, end) in [(2, first), (3, last)] {
            let at = (row * w + which) * 4;
            px[at..at + 3].copy_from_slice(&end);
        }
    }
    Some(px)
}

/// `add_grain`'s numbers, from [`kerf_raster_fx::GrainLook`].
#[derive(Clone, Debug, PartialEq)]
pub struct Grain {
    pub mode: u32,
    pub mono: bool,
    pub seeds: [u32; 3],
    /// What each channel's grain is multiplied by.
    pub gains: [f32; 3],
    pub aspect: f32,
    /// Each channel's grain size, in pixels.
    pub sizes: [f32; 3],
    pub frame: f32,
    pub tones: [f32; 3],
    pub midpoint: f32,
    pub saturation: f32,
}

/// The tint and balance of Add Grain's Color, as `GrainLook::color` applies them, with its intensity.
pub fn grain_gains(look: &kerf_raster_fx::GrainLook) -> [f32; 3] {
    let amp = look.intensity * 0.25;
    let tint = look.tint;
    let tinted = |k: usize| {
        if look.tint_amount > 0.0 {
            let l = luma709(tint[0], tint[1], tint[2]).max(1e-3);
            (1.0 - look.tint_amount) + look.tint_amount * tint[k] / l
        } else {
            1.0
        }
    };
    [0, 1, 2].map(|k| tinted(k) * look.balance[k] * amp * look.channel_intensity[k])
}

/// Ultra Key's numbers as `color::ultra_key` works them out.
#[derive(Clone, Debug, PartialEq)]
pub struct UltraKey {
    /// How far its matte is cleaned up, which blurs it, and the size of a pixel for that.
    choke: f32,
    soften: f32,
    px_scale: f32,
    key: [f32; 3],
    key_size: f32,
    gain: f32,
    highlight: f32,
    shadow: f32,
    tolerance: f32,
    pedestal: f32,
    contrast: f32,
    mid: f32,
    spill: f32,
    desaturate: f32,
    range: f32,
    spill_luma: f32,
    correction: [f32; 3],
    output: u32,
    dominant: u32,
    corrects: bool,
}

/// Convert an RGB-only [`KeptColor::Curves`] table (no alpha curve) into a 1024-interval
/// [`kerf_kernel::egraph::ToneLut1D`] so `color.curves` fuses directly with adjacent tone/color
/// ops inside the E-Graph compiler.
pub fn curves_as_tone_lut(
    curved: u32,
    table: &[f32],
) -> Option<std::sync::Arc<kerf_kernel::egraph::ToneLut1D>> {
    if (curved & (1u32 << 4)) != 0 {
        return None;
    }
    let w = KEPT_CURVE_STEPS + 1;
    if table.len() != w * 4 * 4 {
        return None;
    }
    let curve_of = |which: usize, x: f32| -> f32 {
        if (curved & (1u32 << which)) == 0 {
            return x;
        }
        if !(0.0..=1.0).contains(&x) {
            let end_row = if x < 0.0 { 2 } else { 3 };
            let at = (end_row * w + which) * 4;
            return table[at + 1] + (x - table[at]) * table[at + 2];
        }
        let f = x * KEPT_CURVE_STEPS as f32;
        let i = (f as usize).min(KEPT_CURVE_STEPS - 1);
        let row = which / 4;
        let ch = which % 4;
        let lo = table[(row * w + i) * 4 + ch];
        let hi = table[(row * w + i + 1) * 4 + ch];
        lo + (hi - lo) * (f - i as f32)
    };
    let lut = kerf_kernel::egraph::ToneLut1D::from_fn(|x, ch| {
        curve_of(ch + 1, curve_of(0, x)).clamp(0.0, 1.0)
    });
    Some(std::sync::Arc::new(lut))
}

/// Spatial Domain-of-Definition (DoD) / Region-of-Interest (RoI) semantics of a GPU effect.
///
/// Any operation that breaks transparency preservation (`f(0, 0, 0, 0) != (0, 0, 0, 0)`),
/// introduces a non-zero color offset on black, depends on frame coordinates, or reads global
/// image statistics conservatively promotes to [`OpDomain::FullFrame`], guaranteeing zero RoI
/// clipping artifacts across all effect combinations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OpDomain {
    /// Shift-invariant, transparency-preserving pointwise op (`f(0) = 0`):
    /// `F(B) = B`, `B(R) = R`.
    Pointwise,
    /// Shift-invariant, transparency-preserving local stencil with half-width `(rx, ry)`:
    /// `F(B) = B ⊕ [-rx, rx] × [-ry, ry]`, `B(R) = R ⊕ [-rx, rx] × [-ry, ry]`.
    /// When `repeat_edge` is true, out-of-bounds taps clamp to the texture border, so tight-RoI
    /// buffers include a 1-pixel transparent guard ring wherever the RoI edge is strictly inside
    /// the full frame.
    Stencil { rx: i32, ry: i32, repeat_edge: bool },
    /// Axis-aligned rectangular crop `[x0, x1) × [y0, y1)` in source pixels (`F(B) = B ∩ C`,
    /// `B(R) = R ∩ C`), shift-invariant once its bounds are shifted by `(-roi.x0, -roi.y0)`.
    Crop { x0: i32, y0: i32, x1: i32, y1: i32 },
    /// Affine / projective resample (`inv: dst -> src`, output bounds `rect = [x0, x1, y0, y1]`):
    /// `F(B) = AABB(M(B)) ∩ rect`, `B(R) = AABB(M^{-1}(R ∩ rect))`.
    Affine {
        inv: Option<kerf_geom::Affine>,
        rect: [u32; 4],
    },
    /// Conservative full-frame promotion: breaks transparency preservation, depends on global
    /// frame coordinates/histograms, or performs a general spatial warp.
    FullFrame,
}

impl Kernel {
    /// Conservative DoD/RoI spatial semantics for this [`Kernel`].
    pub fn domain_semantics(&self) -> OpDomain {
        match self {
            Kernel::Nothing | Kernel::ColorKey { .. } | Kernel::LumaKey { .. } => {
                OpDomain::Pointwise
            }
            Kernel::LogoCutout { invert, .. } => {
                if *invert {
                    OpDomain::FullFrame
                } else {
                    OpDomain::Pointwise
                }
            }
            Kernel::Choke {
                radius,
                choked,
                dilate,
                matte,
                ..
            } => {
                if *matte {
                    OpDomain::FullFrame
                } else if !*choked {
                    OpDomain::Pointwise
                } else if *dilate {
                    let fill_r =
                        kerf_raster_fx::box_radii(3.0, 3).into_iter().sum::<usize>() as i32;
                    let r = (*radius as i32 + 1).max(fill_r);
                    OpDomain::Stencil {
                        rx: r,
                        ry: r,
                        repeat_edge: false,
                    }
                } else {
                    let r = *radius as i32 + 1;
                    OpDomain::Stencil {
                        rx: r,
                        ry: r,
                        repeat_edge: true,
                    }
                }
            }
            Kernel::KeyCleaner { around, .. } => match around {
                Some(radii) => {
                    let r = radii.iter().copied().sum::<u32>() as i32 + 1;
                    OpDomain::Stencil {
                        rx: r,
                        ry: r,
                        repeat_edge: true,
                    }
                }
                None => OpDomain::Pointwise,
            },
            Kernel::Kept(kept) => match kept.as_ref() {
                KeptColor::Through | KeptColor::PhotoFilter(_) | KeptColor::Spill { .. } => {
                    OpDomain::Pointwise
                }
                KeptColor::Curves { curved, table } => {
                    if (curved & (1u32 << 4)) != 0 {
                        return OpDomain::FullFrame;
                    }
                    let w = KEPT_CURVE_STEPS + 1;
                    if table.len() != w * 4 * 4 {
                        return OpDomain::FullFrame;
                    }
                    // Any active master/R/G/B curve that lifts 0 to a non-zero value promotes to
                    // FullFrame as a non-zero offset color op.
                    for (which, &val) in table.iter().enumerate().take(4) {
                        if (curved & (1u32 << which)) != 0 && val.abs() > 1e-5 {
                            return OpDomain::FullFrame;
                        }
                    }
                    OpDomain::Pointwise
                }
                KeptColor::HueSaturation {
                    master, colorize, ..
                } => {
                    if colorize.is_some() || master[2] > 1e-6 {
                        OpDomain::FullFrame
                    } else {
                        OpDomain::Pointwise
                    }
                }
                KeptColor::SelectiveColor { .. } | KeptColor::Unmult(_) => OpDomain::FullFrame,
            },
            Kernel::Bilateral { ri, colorize, .. } => {
                if *colorize {
                    OpDomain::FullFrame
                } else {
                    OpDomain::Stencil {
                        rx: *ri as i32,
                        ry: *ri as i32,
                        repeat_edge: true,
                    }
                }
            }
            Kernel::Median { radius } | Kernel::DustScratches { radius, .. } => OpDomain::Stencil {
                rx: *radius as i32,
                ry: *radius as i32,
                repeat_edge: true,
            },
            Kernel::Noise { .. }
            | Kernel::Grain(_)
            | Kernel::Cineon { .. }
            | Kernel::UltraKey(_)
            | Kernel::RadialZoom { .. }
            | Kernel::Lumetri(_)
            | Kernel::Mosaic { .. }
            | Kernel::Optics { .. }
            | Kernel::Sphere { .. }
            | Kernel::PlaneToSphere { .. }
            | Kernel::Lens { .. }
            | Kernel::AutoCorrect { .. }
            | Kernel::ShadowHighlight(_)
            | Kernel::AutoSpill { .. }
            | Kernel::Upscale(_)
            | Kernel::VrFilter { .. } => OpDomain::FullFrame,
        }
    }
}

/// Whether `gpu` can run these kernels.
pub fn available(gpu: &'static Gpu) -> bool {
    stage::stage(gpu).is_some()
}

/// Apply Track Matte Key (`key.trackmatte`) directly on GPU: multiplies `layer` by `matte`
/// (output-sized track picture) sampled through affine `to_output = [a, b, c, d, e, f]`.
pub fn apply_track_matte(
    frame: &mut kerf_gpu::Frame<'static>,
    layer: kerf_gpu::Picture,
    matte: &kerf_gpu::Picture,
    to_output: [f32; 6],
    use_luma: bool,
    reverse: bool,
) -> Option<kerf_gpu::Picture> {
    let stage = stage::stage(frame.gpu())?;
    let numbers = stage::U {
        a: [u32::from(use_luma), u32::from(reverse), 0, 0],
        p0: [to_output[0], to_output[1], to_output[2], to_output[3]],
        p1: [to_output[4], to_output[5], 0.0, 0.0],
        ..stage::U::default()
    };
    let out = stage.pass(frame, &stage.track_matte, &layer, Some(matte), &numbers);
    frame.release(layer);
    Some(out)
}

/// Apply a `3×3` projective homography UV pullback (`dst -> src`) on GPU with Riemannian pullback
/// metric (`G = J^T J`) anisotropic Heckbert EWA filtering (`kernels.wgsl::ewa_homography`).
pub fn apply_ewa_homography(
    frame: &mut kerf_gpu::Frame<'static>,
    picture: kerf_gpu::Picture,
    h: [[f32; 3]; 3],
    opacity: f32,
    repeat_edge: bool,
) -> Option<kerf_gpu::Picture> {
    let stage = stage::stage(frame.gpu())?;
    let numbers = stage::U {
        p0: [h[0][0], h[0][1], h[0][2], h[1][0]],
        p1: [h[1][1], h[1][2], h[2][0], h[2][1]],
        p2: [h[2][2], opacity, if repeat_edge { 1.0 } else { 0.0 }, 0.0],
        ..stage::U::default()
    };
    let out = stage.pass(frame, &stage.ewa_homography, &picture, None, &numbers);
    frame.release(picture);
    Some(out)
}

/// Multi-resolution Dual Kawase blur (`O(N)` bandwidth for large blur radii `r > 16 px`).
pub fn dual_kawase_blur(
    frame: &mut kerf_gpu::Frame<'static>,
    picture: kerf_gpu::Picture,
    sigma: f32,
    repeat_edge: bool,
) -> Option<kerf_gpu::Picture> {
    frame.dual_kawase_blur(picture, sigma, repeat_edge)
}

/// Multi-resolution Dual Kawase glow/bloom (`O(N)` bandwidth with soft-knee luminance extract).
pub fn dual_kawase_glow(
    frame: &mut kerf_gpu::Frame<'static>,
    picture: kerf_gpu::Picture,
    sigma: f32,
    threshold: f32,
    knee: f32,
    intensity: f32,
) -> Option<kerf_gpu::Picture> {
    frame.dual_kawase_glow(picture, sigma, threshold, knee, intensity)
}

/// SVD low-rank 2D PSF convolution (`O(k r)` separable passes, `k ∈ {1, 2, 3}`).
pub fn convolve_low_rank_psf(
    frame: &mut kerf_gpu::Frame<'static>,
    picture: kerf_gpu::Picture,
    psf: &kerf_gpu::pyramid::LowRankPsf,
    repeat_edge: bool,
) -> Option<kerf_gpu::Picture> {
    frame.convolve_low_rank_psf(picture, psf, repeat_edge)
}

/// Apply a resolved [`temporal::TemporalWarp`] (`transform.autoreframe` or `distort.warpstabilizer`
/// with `Stabilize Only`, `Crop`, `Auto-scale`, or `Synthesize Edges` border handling) directly on
/// the GPU texture without a CPU readback round-trip.
pub fn apply_temporal_warp(
    frame: &mut kerf_gpu::Frame<'static>,
    picture: kerf_gpu::Picture,
    plan: &temporal::TemporalWarp,
) -> Option<kerf_gpu::Picture> {
    let (w, h) = (picture.w as usize, picture.h as usize);
    if plan.is_identity(w, h) {
        return Some(picture);
    }
    let whole = kerf_draw::Rect::new(0.0, 0.0, picture.w as f64, picture.h as f64);
    let blank = frame.clear(picture.w, picture.h);
    let warped = frame.composite(
        blank,
        &picture,
        &plan.affine,
        whole,
        1.0,
        kerf_draw::Blend::Normal,
    );
    match plan.framing {
        1 => {
            frame.release(picture);
            let [x0, y0, x1, y1] = plan.crop_px;
            crate::video::gpu::run(
                frame,
                warped,
                &[FxOp::Crop {
                    x0,
                    x1,
                    y0,
                    y1,
                    feather: 0.0,
                }],
            )
        }
        3 => {
            let Some(inv) = plan.affine.inverse() else {
                frame.release(picture);
                return Some(warped);
            };
            let stage = stage::stage(frame.gpu())?;
            let numbers = stage::U {
                p0: [inv.a as f32, inv.b as f32, inv.c as f32, inv.d as f32],
                p1: [inv.e as f32, inv.f as f32, 0.0, 0.0],
                ..stage::U::default()
            };
            let out = stage.pass(
                frame,
                &stage.warp_synthesize_edges,
                &picture,
                Some(&warped),
                &numbers,
            );
            frame.release(warped);
            frame.release(picture);
            Some(out)
        }
        _ => {
            frame.release(picture);
            Some(warped)
        }
    }
}
