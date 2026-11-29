//! Differentiable Auto-Grade Solver built on [`crate::dual::Dual`] forward-mode AD.
//!
//! Solves for the 10-parameter ASC CDL grade (`slope`, `offset`, `power`, `saturation`) that
//! maps a source frame's color distribution onto a reference target using exact analytical
//! Jacobians (`∂cdl_srgb / ∂θ`) and damped Levenberg-Marquardt nonlinear least squares.

use crate::dual::Dual;
use crate::fusion::{asc_cdl_srgb, luma709};
use crate::Num;

/// Number of optimizable CDL parameters: `slope[3], offset[3], power[3], saturation`.
const PARAMS: usize = 10;

/// Parameter bounds matching `color.asccdl`'s practical grading range.
const BOUNDS: [(f32, f32); PARAMS] = [
    (0.1, 4.0),  // r_slope
    (0.1, 4.0),  // g_slope
    (0.1, 4.0),  // b_slope
    (-0.5, 0.5), // r_offset
    (-0.5, 0.5), // g_offset
    (-0.5, 0.5), // b_offset
    (0.2, 4.0),  // r_power
    (0.2, 4.0),  // g_power
    (0.2, 4.0),  // b_power
    (0.0, 2.5),  // saturation
];

/// Identity CDL parameter vector.
const IDENTITY: [f32; PARAMS] = [1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0];

/// Solved ASC CDL grade parameters matching Kerf's `color.asccdl` effect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CdlGrade {
    pub slope: [f32; 3],
    pub offset: [f32; 3],
    pub power: [f32; 3],
    pub saturation: f32,
}

impl Default for CdlGrade {
    fn default() -> Self {
        Self::from_vec(IDENTITY)
    }
}

impl CdlGrade {
    pub const fn to_vec(self) -> [f32; PARAMS] {
        [
            self.slope[0],
            self.slope[1],
            self.slope[2],
            self.offset[0],
            self.offset[1],
            self.offset[2],
            self.power[0],
            self.power[1],
            self.power[2],
            self.saturation,
        ]
    }

    pub const fn from_vec(p: [f32; PARAMS]) -> Self {
        Self {
            slope: [p[0], p[1], p[2]],
            offset: [p[3], p[4], p[5]],
            power: [p[6], p[7], p[8]],
            saturation: p[9],
        }
    }

    /// Apply this CDL grade to a straight linear RGB pixel, returning straight linear RGB.
    pub fn apply_linear(self, rgb: [f32; 3]) -> [f32; 3] {
        let e = [
            rgb[0].max(0.0).linear_to_srgb(),
            rgb[1].max(0.0).linear_to_srgb(),
            rgb[2].max(0.0).linear_to_srgb(),
        ];
        let o = asc_cdl_srgb(e, self.slope, self.offset, self.power, self.saturation);
        [
            o[0].clamp(0.0, 1.0).srgb_to_linear(),
            o[1].clamp(0.0, 1.0).srgb_to_linear(),
            o[2].clamp(0.0, 1.0).srgb_to_linear(),
        ]
    }

    /// Apply this CDL grade directly in sRGB-encoded space (`[0, 1]³`).
    pub fn apply_srgb(self, srgb: [f32; 3]) -> [f32; 3] {
        asc_cdl_srgb(srgb, self.slope, self.offset, self.power, self.saturation)
    }
}

/// Output of [`solve_cdl_match`] / [`solve_cdl_match_srgb`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoGradeSolution {
    pub grade: CdlGrade,
    /// Initial RMS error in sRGB `[0, 1]` before grading.
    pub before_rms: f32,
    /// Final RMS error in sRGB `[0, 1]` after applying `grade`.
    pub after_rms: f32,
    pub iterations: usize,
    pub converged: bool,
}

/// Differentiable CDL evaluation in sRGB space with a safe lower floor (`1e-5`) before `powf`
/// so forward-mode AD never divides by zero at exact black while preserving exact gradients on
/// all interior samples.
#[inline(always)]
fn eval_cdl_dual(e: [f32; 3], p: [Dual; PARAMS]) -> [Dual; 3] {
    let slope = [p[0], p[1], p[2]];
    let offset = [p[3], p[4], p[5]];
    let power = [p[6], p[7], p[8]];
    let sat = p[9];
    let eps = Dual::constant(1e-5);
    let one = Dual::constant(1.0);
    let v: [Dual; 3] = std::array::from_fn(|k| {
        let base = (Dual::constant(e[k]) * slope[k] + offset[k]).clamp(eps, one);
        base.powf(power[k].max(Dual::constant(0.05)))
    });
    let l = luma709(v);
    [0, 1, 2].map(|k| (l + sat * (v[k] - l)).clamp(Dual::constant(0.0), one))
}

fn clamp_params(mut p: [f32; PARAMS]) -> [f32; PARAMS] {
    for (slot, (lo, hi)) in p.iter_mut().zip(BOUNDS) {
        *slot = slot.clamp(lo, hi);
    }
    p
}

fn rms_srgb(src: &[[f32; 3]], dst: &[[f32; 3]], p: [f32; PARAMS]) -> f32 {
    if src.is_empty() {
        return 0.0;
    }
    let grade = CdlGrade::from_vec(p);
    let mut sum_sq = 0.0f64;
    for (&s, &t) in src.iter().zip(dst) {
        let out = grade.apply_srgb(s);
        for k in 0..3 {
            let d = f64::from(out[k] - t[k]);
            sum_sq += d * d;
        }
    }
    (sum_sq / (3 * src.len()) as f64).sqrt() as f32
}

/// Solve `A x = b` for a small symmetric/general dense system via Gaussian elimination with
/// partial pivoting. Returns `None` if singular.
fn solve_linear<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> Option<[f64; N]> {
    for col in 0..N {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (row, r_vals) in a.iter().enumerate().skip(col + 1) {
            let v = r_vals[col].abs();
            if v > best {
                best = v;
                pivot = row;
            }
        }
        if best < 1e-14 || !best.is_finite() {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for row in (col + 1)..N {
            let factor = a[row][col] / diag;
            a[row][col] = 0.0;
            for k in (col + 1)..N {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = [0.0f64; N];
    for row in (0..N).rev() {
        let mut sum = b[row];
        for k in (row + 1)..N {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
        if !x[row].is_finite() {
            return None;
        }
    }
    Some(x)
}

/// Solve for the optimal [`CdlGrade`] mapping paired `source_srgb` samples (`[0, 1]³`) to
/// `target_srgb` samples via exact [`Dual`] forward-mode AD Jacobians and Levenberg-Marquardt.
pub fn solve_cdl_match_srgb(
    source_srgb: &[[f32; 3]],
    target_srgb: &[[f32; 3]],
    max_iters: usize,
) -> AutoGradeSolution {
    let n = source_srgb.len().min(target_srgb.len());
    let src = &source_srgb[..n];
    let dst = &target_srgb[..n];
    if n == 0 {
        return AutoGradeSolution {
            grade: CdlGrade::default(),
            before_rms: 0.0,
            after_rms: 0.0,
            iterations: 0,
            converged: true,
        };
    }

    let before_rms = rms_srgb(src, dst, IDENTITY);
    // Warm-start per-channel linear slope/offset from mean & std so LM begins inside the basin.
    let mut p = IDENTITY;
    for ch in 0..3 {
        let mean_s = src.iter().map(|c| f64::from(c[ch])).sum::<f64>() / n as f64;
        let mean_t = dst.iter().map(|c| f64::from(c[ch])).sum::<f64>() / n as f64;
        let var_s = src
            .iter()
            .map(|c| {
                let d = f64::from(c[ch]) - mean_s;
                d * d
            })
            .sum::<f64>()
            / n as f64;
        let var_t = dst
            .iter()
            .map(|c| {
                let d = f64::from(c[ch]) - mean_t;
                d * d
            })
            .sum::<f64>()
            / n as f64;
        let slope = if var_s > 1e-6 {
            (var_t.sqrt() / var_s.sqrt()).clamp(0.25, 3.0)
        } else {
            1.0
        };
        let offset = (mean_t - slope * mean_s).clamp(-0.45, 0.45);
        p[ch] = slope as f32;
        p[3 + ch] = offset as f32;
    }
    p = clamp_params(p);
    if rms_srgb(src, dst, p) > before_rms {
        p = IDENTITY;
    }

    // Small Tikhonov prior keeps underdetermined single-color / grayscale frames well-conditioned.
    let reg = 1e-5 * n as f64;
    let obj = |theta: [f32; PARAMS]| -> f64 {
        let grade = CdlGrade::from_vec(theta);
        let mut sse = 0.0f64;
        for (&s, &t) in src.iter().zip(dst) {
            let out = grade.apply_srgb(s);
            for k in 0..3 {
                let r = f64::from(out[k] - t[k]);
                sse += r * r;
            }
        }
        let mut prior = 0.0f64;
        for j in 0..PARAMS {
            let d = f64::from(theta[j] - IDENTITY[j]);
            prior += d * d;
        }
        0.5 * (sse + reg * prior)
    };

    let mut cost = obj(p);
    let mut lambda = 1e-2f64;
    let mut iters = 0usize;
    let mut converged = cost < 1e-9;

    for iter in 0..max_iters {
        if converged {
            break;
        }
        iters = iter + 1;
        let mut h = [[0.0f64; PARAMS]; PARAMS];
        let mut g = [0.0f64; PARAMS];

        // Exact analytical 3x10 Jacobian per sample via Dual forward-mode AD.
        for (&s, &t) in src.iter().zip(dst) {
            let mut jac_t = [[0.0f64; 3]; PARAMS];
            let mut res = [0.0f64; 3];
            for (col, j_col) in jac_t.iter_mut().enumerate() {
                let dual_p = std::array::from_fn(|j| {
                    if j == col {
                        Dual::variable(p[j])
                    } else {
                        Dual::constant(p[j])
                    }
                });
                let out = eval_cdl_dual(s, dual_p);
                for ch in 0..3 {
                    if col == 0 {
                        res[ch] = f64::from(out[ch].value - t[ch]);
                    }
                    j_col[ch] = f64::from(out[ch].deriv);
                }
            }
            for (ch, &r) in res.iter().enumerate() {
                for a in 0..PARAMS {
                    let ja = jac_t[a][ch];
                    g[a] += ja * r;
                    for b in a..PARAMS {
                        h[a][b] += ja * jac_t[b][ch];
                    }
                }
            }
        }
        for a in 0..PARAMS {
            for b in 0..a {
                h[a][b] = h[b][a];
            }
            g[a] += reg * f64::from(p[a] - IDENTITY[a]);
            h[a][a] += reg;
        }

        let mut accepted = false;
        for _ in 0..8 {
            let mut damped = h;
            for (a, row) in damped.iter_mut().enumerate() {
                row[a] += lambda * (row[a].max(1e-3));
            }
            let rhs = g.map(|v| -v);
            if let Some(step) = solve_linear(damped, rhs) {
                let mut cand = [0.0f32; PARAMS];
                let mut step_sq = 0.0f64;
                for j in 0..PARAMS {
                    cand[j] = (f64::from(p[j]) + step[j]) as f32;
                }
                cand = clamp_params(cand);
                for j in 0..PARAMS {
                    let d = f64::from(cand[j] - p[j]);
                    step_sq += d * d;
                }
                let cand_cost = obj(cand);
                if cand_cost < cost {
                    let improvement = cost - cand_cost;
                    p = cand;
                    cost = cand_cost;
                    lambda = (lambda * 0.35).max(1e-7);
                    accepted = true;
                    if step_sq.sqrt() < 1e-5 || improvement < 1e-9 {
                        converged = true;
                    }
                    break;
                }
            }
            lambda = (lambda * 5.0).min(1e6);
        }
        if !accepted {
            converged = true;
            break;
        }
    }

    let after_rms = rms_srgb(src, dst, p);
    AutoGradeSolution {
        grade: CdlGrade::from_vec(p),
        before_rms,
        after_rms,
        iterations: iters,
        converged,
    }
}

/// Convenience wrapper matching linear RGB sample pairs (`[0, ∞)³`) via [`solve_cdl_match_srgb`].
pub fn solve_cdl_match(
    source_linear: &[[f32; 3]],
    target_linear: &[[f32; 3]],
    max_iters: usize,
) -> AutoGradeSolution {
    let to_srgb = |rgb: &[f32; 3]| {
        [
            rgb[0].max(0.0).linear_to_srgb().clamp(0.0, 1.0),
            rgb[1].max(0.0).linear_to_srgb().clamp(0.0, 1.0),
            rgb[2].max(0.0).linear_to_srgb().clamp(0.0, 1.0),
        ]
    };
    let src: Vec<[f32; 3]> = source_linear.iter().map(to_srgb).collect();
    let dst: Vec<[f32; 3]> = target_linear.iter().map(to_srgb).collect();
    solve_cdl_match_srgb(&src, &dst, max_iters)
}

/// Extract a representative `bands`-point sRGB tonal/chroma palette from an 8-bit sRGB RGBA
/// buffer (ignoring transparent pixels `a < 16`) by sorting pixels by Rec.709 luma and averaging
/// each quantile band. Pairing the palettes of two frames gives a monotonic tonal, color-cast,
/// and saturation target suitable for cross-shot [`solve_cdl_match_srgb`].
pub fn extract_srgb_palette(rgba: &[u8], bands: usize) -> Vec<[f32; 3]> {
    let bands = bands.max(1);
    let total_px = rgba.len() / 4;
    if total_px == 0 {
        return Vec::new();
    }
    // Subsample evenly up to ~16,384 opaque pixels so even 4K frames run in <1ms.
    let stride = (total_px / 16_384).max(1);
    let mut samples: Vec<(f32, [f32; 3])> = Vec::with_capacity((total_px / stride).min(16_384));
    for idx in (0..total_px).step_by(stride) {
        let base = idx * 4;
        if rgba[base + 3] < 16 {
            continue;
        }
        let rgb = [
            f32::from(rgba[base]) / 255.0,
            f32::from(rgba[base + 1]) / 255.0,
            f32::from(rgba[base + 2]) / 255.0,
        ];
        let luma = luma709(rgb);
        samples.push((luma, rgb));
    }
    if samples.is_empty() {
        return Vec::new();
    }
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));

    let count = samples.len();
    let mut palette = Vec::with_capacity(bands);
    for b in 0..bands {
        let start = b * count / bands;
        let end = ((b + 1) * count / bands).max(start + 1).min(count);
        let mut sum = [0.0f64; 3];
        for &(_, rgb) in &samples[start..end] {
            for k in 0..3 {
                sum[k] += f64::from(rgb[k]);
            }
        }
        let inv = 1.0 / (end - start) as f64;
        palette.push([
            (sum[0] * inv) as f32,
            (sum[1] * inv) as f32,
            (sum[2] * inv) as f32,
        ]);
    }
    palette
}

/// Seven deterministic unit projection directions spanning `[0, 1]³` for 3D Sliced Wasserstein
/// optimal transport color matching: Rec.709 luma, R, G, B, R−G opponent, Yellow−Blue opponent,
/// and neutral sum.
const OT_AXES: [[f64; 3]; 7] = [
    [0.283_504_1, 0.953_725_2, 0.096_279_4], // unit(0.2126, 0.7152, 0.0722)
    [1.0, 0.0, 0.0],                         // R
    [0.0, 1.0, 0.0],                         // G
    [0.0, 0.0, 1.0],                         // B
    [
        std::f64::consts::FRAC_1_SQRT_2,
        -std::f64::consts::FRAC_1_SQRT_2,
        0.0,
    ], // (R - G) / sqrt(2)
    [0.408_248_3, 0.408_248_3, -0.816_496_6], // (R + G - 2B) / sqrt(6)
    [0.577_350_3, 0.577_350_3, 0.577_350_3], // (R + G + B) / sqrt(3)
];

/// Quantile ranks per projection axis for Sliced Wasserstein-2 matching.
const OT_QUANTILES: usize = 32;

/// Extract up to `max_samples` uniformly subsampled opaque sRGB pixels (`[0, 1]³`, skipping
/// `a < 16`) from an 8-bit RGBA buffer, preserving full 3D chromatic variance for
/// [`solve_cdl_match_sliced_ot`].
pub fn extract_srgb_samples(rgba: &[u8], max_samples: usize) -> Vec<[f32; 3]> {
    let max_samples = max_samples.max(1);
    let total_px = rgba.len() / 4;
    if total_px == 0 {
        return Vec::new();
    }
    let stride = (total_px / (max_samples * 2)).max(1);
    let mut opaque = Vec::with_capacity((total_px / stride).min(max_samples * 2));
    for idx in (0..total_px).step_by(stride) {
        let base = idx * 4;
        if rgba[base + 3] < 16 {
            continue;
        }
        opaque.push([
            f32::from(rgba[base]) / 255.0,
            f32::from(rgba[base + 1]) / 255.0,
            f32::from(rgba[base + 2]) / 255.0,
        ]);
    }
    if opaque.len() <= max_samples {
        return opaque;
    }
    let n = opaque.len();
    (0..max_samples)
        .map(|k| opaque[k * n / max_samples])
        .collect()
}

#[inline]
fn dot_axis(c: [f32; 3], axis: [f64; 3]) -> f64 {
    f64::from(c[0]) * axis[0] + f64::from(c[1]) * axis[1] + f64::from(c[2]) * axis[2]
}

fn sorted_quantiles<const Q: usize>(vals: &mut [f64]) -> [f64; Q] {
    vals.sort_by(f64::total_cmp);
    let n = vals.len();
    std::array::from_fn(|q| {
        if n <= 1 {
            return vals.first().copied().unwrap_or(0.0);
        }
        let pos = (q as f64 + 0.5) / (Q as f64) * (n - 1) as f64;
        let lo = (pos.floor() as usize).min(n - 1);
        let hi = (lo + 1).min(n - 1);
        let frac = pos - lo as f64;
        vals[lo] + (vals[hi] - vals[lo]) * frac
    })
}

/// Solve for the optimal 10-parameter [`CdlGrade`] aligning two **unpaired** 3D sRGB color clouds
/// (`source_srgb`, `target_srgb` in `[0, 1]³`) by minimizing the 3D **Sliced Wasserstein-2**
/// optimal transport distance across 7 luma + RGB + opponent chromatic axes using exact [`Dual`]
/// forward-mode AD Jacobians and Levenberg-Marquardt.
///
/// Unlike 1D luma-band palette averaging, Sliced Wasserstein OT preserves 3D chromatic variance,
/// recovering cross-channel tint, split slopes, and saturation shifts even across completely
/// different shot compositions.
pub fn solve_cdl_match_sliced_ot(
    source_srgb: &[[f32; 3]],
    target_srgb: &[[f32; 3]],
    max_iters: usize,
) -> AutoGradeSolution {
    if source_srgb.is_empty() || target_srgb.is_empty() {
        return AutoGradeSolution {
            grade: CdlGrade::default(),
            before_rms: 0.0,
            after_rms: 0.0,
            iterations: 0,
            converged: true,
        };
    }

    // Cap working sample set deterministically so even raw buffers stay sub-millisecond.
    let src_owned: Vec<[f32; 3]>;
    let src: &[[f32; 3]] = if source_srgb.len() > 256 {
        let n = source_srgb.len();
        src_owned = (0..256).map(|k| source_srgb[k * n / 256]).collect();
        &src_owned
    } else {
        source_srgb
    };
    let n_src = src.len();

    // Precompute exact 1D quantile distributions of `target_srgb` along every projection axis.
    let mut target_q = [[0.0f64; OT_QUANTILES]; OT_AXES.len()];
    let mut proj_buf = vec![0.0f64; target_srgb.len()];
    for (ax_idx, &axis) in OT_AXES.iter().enumerate() {
        for (slot, &c) in proj_buf.iter_mut().zip(target_srgb) {
            *slot = dot_axis(c, axis);
        }
        target_q[ax_idx] = sorted_quantiles::<OT_QUANTILES>(&mut proj_buf);
    }

    let sw2_sse = |theta: [f32; PARAMS]| -> f64 {
        let grade = CdlGrade::from_vec(theta);
        let mapped: Vec<[f32; 3]> = src.iter().map(|&c| grade.apply_srgb(c)).collect();
        let mut buf = vec![0.0f64; n_src];
        let mut sse = 0.0f64;
        for (ax_idx, &axis) in OT_AXES.iter().enumerate() {
            for (slot, &c) in buf.iter_mut().zip(&mapped) {
                *slot = dot_axis(c, axis);
            }
            let src_q = sorted_quantiles::<OT_QUANTILES>(&mut buf);
            for q in 0..OT_QUANTILES {
                let r = src_q[q] - target_q[ax_idx][q];
                sse += r * r;
            }
        }
        sse
    };
    let total_residuals = (OT_AXES.len() * OT_QUANTILES) as f64;
    let sw2_rms =
        |theta: [f32; PARAMS]| -> f32 { (sw2_sse(theta) / total_residuals).sqrt() as f32 };

    let before_rms = sw2_rms(IDENTITY);

    // Warm-start per-channel slope & offset from marginal R, G, B mean and standard deviation.
    let mut p = IDENTITY;
    for ch in 0..3 {
        let mean_s = src.iter().map(|c| f64::from(c[ch])).sum::<f64>() / n_src as f64;
        let mean_t =
            target_srgb.iter().map(|c| f64::from(c[ch])).sum::<f64>() / target_srgb.len() as f64;
        let var_s = src
            .iter()
            .map(|c| {
                let d = f64::from(c[ch]) - mean_s;
                d * d
            })
            .sum::<f64>()
            / n_src as f64;
        let var_t = target_srgb
            .iter()
            .map(|c| {
                let d = f64::from(c[ch]) - mean_t;
                d * d
            })
            .sum::<f64>()
            / target_srgb.len() as f64;
        let slope = if var_s > 1e-6 {
            (var_t.sqrt() / var_s.sqrt()).clamp(0.25, 3.0)
        } else {
            1.0
        };
        let offset = (mean_t - slope * mean_s).clamp(-0.45, 0.45);
        p[ch] = slope as f32;
        p[3 + ch] = offset as f32;
    }
    p = clamp_params(p);
    if sw2_rms(p) > before_rms {
        p = IDENTITY;
    }

    let reg = 1e-4;
    let obj = |theta: [f32; PARAMS]| -> f64 {
        let sse = sw2_sse(theta);
        let mut prior = 0.0f64;
        for j in 0..PARAMS {
            let d = f64::from(theta[j] - IDENTITY[j]);
            prior += d * d;
        }
        0.5 * (sse + reg * prior)
    };

    let mut cost = obj(p);
    let mut lambda = 1e-2f64;
    let mut iters = 0usize;
    let mut converged = cost < 1e-9;

    let mut ranked: Vec<(usize, f64)> = Vec::with_capacity(n_src);
    for iter in 0..max_iters {
        if converged {
            break;
        }
        iters = iter + 1;

        let grade = CdlGrade::from_vec(p);
        let mapped: Vec<[f32; 3]> = src.iter().map(|&c| grade.apply_srgb(c)).collect();
        type SampleJac = ([f64; 3], [[f64; 3]; PARAMS]);
        // Lazy per-sample exact 3x10 Dual Jacobian cache for this iteration.
        let mut jac_cache: Vec<Option<SampleJac>> = vec![None; n_src];
        let mut ensure_jac = |idx: usize| -> SampleJac {
            if let Some(cached) = jac_cache[idx] {
                return cached;
            }
            let s = src[idx];
            let mut val = [0.0f64; 3];
            let mut jac_t = [[0.0f64; 3]; PARAMS];
            for (col, j_col) in jac_t.iter_mut().enumerate() {
                let dual_p = std::array::from_fn(|j| {
                    if j == col {
                        Dual::variable(p[j])
                    } else {
                        Dual::constant(p[j])
                    }
                });
                let out = eval_cdl_dual(s, dual_p);
                for ch in 0..3 {
                    if col == 0 {
                        val[ch] = f64::from(out[ch].value);
                    }
                    j_col[ch] = f64::from(out[ch].deriv);
                }
            }
            let entry = (val, jac_t);
            jac_cache[idx] = Some(entry);
            entry
        };

        let mut h = [[0.0f64; PARAMS]; PARAMS];
        let mut g = [0.0f64; PARAMS];

        for (ax_idx, &axis) in OT_AXES.iter().enumerate() {
            ranked.clear();
            for (idx, &c) in mapped.iter().enumerate() {
                ranked.push((idx, dot_axis(c, axis)));
            }
            ranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

            for (q, &target_val) in target_q[ax_idx].iter().enumerate() {
                let pos = if n_src <= 1 {
                    0.0
                } else {
                    (q as f64 + 0.5) / (OT_QUANTILES as f64) * (n_src - 1) as f64
                };
                let lo = (pos.floor() as usize).min(n_src - 1);
                let hi = (lo + 1).min(n_src - 1);
                let frac = pos - lo as f64;
                let w_lo = 1.0 - frac;
                let w_hi = frac;

                let (idx_lo, _) = ranked[lo];
                let (val_lo, jac_lo) = ensure_jac(idx_lo);
                let (val_hi, jac_hi) = if hi == lo {
                    (val_lo, jac_lo)
                } else {
                    ensure_jac(ranked[hi].0)
                };

                let proj_lo = val_lo[0] * axis[0] + val_lo[1] * axis[1] + val_lo[2] * axis[2];
                let proj_hi = val_hi[0] * axis[0] + val_hi[1] * axis[1] + val_hi[2] * axis[2];
                let r = (w_lo * proj_lo + w_hi * proj_hi) - target_val;

                let mut j_row = [0.0f64; PARAMS];
                for a in 0..PARAMS {
                    let d_lo =
                        jac_lo[a][0] * axis[0] + jac_lo[a][1] * axis[1] + jac_lo[a][2] * axis[2];
                    let d_hi =
                        jac_hi[a][0] * axis[0] + jac_hi[a][1] * axis[1] + jac_hi[a][2] * axis[2];
                    j_row[a] = w_lo * d_lo + w_hi * d_hi;
                }
                for a in 0..PARAMS {
                    let ja = j_row[a];
                    g[a] += ja * r;
                    for b in a..PARAMS {
                        h[a][b] += ja * j_row[b];
                    }
                }
            }
        }

        for a in 0..PARAMS {
            for b in 0..a {
                h[a][b] = h[b][a];
            }
            g[a] += reg * f64::from(p[a] - IDENTITY[a]);
            h[a][a] += reg;
        }

        let mut accepted = false;
        for _ in 0..8 {
            let mut damped = h;
            for (a, row) in damped.iter_mut().enumerate() {
                row[a] += lambda * row[a].max(1e-3);
            }
            let rhs = g.map(|v| -v);
            if let Some(step) = solve_linear(damped, rhs) {
                let mut cand = [0.0f32; PARAMS];
                let mut step_sq = 0.0f64;
                for j in 0..PARAMS {
                    cand[j] = (f64::from(p[j]) + step[j]) as f32;
                }
                cand = clamp_params(cand);
                for j in 0..PARAMS {
                    let d = f64::from(cand[j] - p[j]);
                    step_sq += d * d;
                }
                let cand_cost = obj(cand);
                if cand_cost < cost {
                    let improvement = cost - cand_cost;
                    p = cand;
                    cost = cand_cost;
                    lambda = (lambda * 0.35).max(1e-7);
                    accepted = true;
                    if step_sq.sqrt() < 1e-5 || improvement < 1e-9 {
                        converged = true;
                    }
                    break;
                }
            }
            lambda = (lambda * 5.0).min(1e6);
        }
        if !accepted {
            converged = true;
            break;
        }
    }

    let after_rms = sw2_rms(p);
    AutoGradeSolution {
        grade: CdlGrade::from_vec(p),
        before_rms,
        after_rms,
        iterations: iters,
        converged,
    }
}
