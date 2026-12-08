//! Low-level linear algebra, color-transfer LUTs, robust Huber consensus fusion,
//! analytical surface-to-image pullback metrics $G_t = J_t^\top J_t$, and calibrated
//! epistemic trust mapping for multi-frame camera projection.

use std::sync::LazyLock;

use kerf_geom::place::Camera;

pub(crate) static SRGB_TO_LINEAR_LUT: LazyLock<[f32; 256]> = LazyLock::new(srgb_to_linear_lut);

fn srgb_to_linear_lut() -> [f32; 256] {
    let mut lut = [0.0f32; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let c = i as f64 / 255.0;
        let lin = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        };
        *slot = lin as f32;
    }
    lut
}

#[inline]
pub(crate) fn linear_to_srgb_u8(lin: f32) -> u8 {
    let c = if lin.is_finite() {
        f64::from(lin.clamp(0.0, 1.0))
    } else {
        0.0
    };
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[inline]
pub(crate) fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
pub(crate) fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
pub(crate) fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
pub(crate) fn norm3(a: [f64; 3]) -> f64 {
    dot3(a, a).sqrt()
}

#[inline]
pub(crate) fn unit3(a: [f64; 3]) -> [f64; 3] {
    let l = norm3(a);
    if l > 1e-12 && l.is_finite() {
        [a[0] / l, a[1] / l, a[2] / l]
    } else {
        [0.0, 0.0, -1.0]
    }
}

#[inline]
pub(crate) fn luma709(rgb: [f64; 3]) -> f64 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

#[inline]
pub(crate) fn edge2d(ax: f64, ay: f64, bx: f64, by: f64, px: f64, py: f64) -> f64 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

/// Antisymmetric weighted median of sorted `(value, weight)` pairs with positive total weight.
///
/// Averages the two straddling samples when cumulative weight lands exactly on `0.5 * total_w`,
/// so negating all values negates the median exactly (`median(-x) == -median(x)`).
#[inline]
pub(crate) fn weighted_median_sorted(vals: &[(f64, f64)], total_w: f64) -> f64 {
    let half = 0.5 * total_w;
    let mut cum = 0.0;
    for (i, &(v, w)) in vals.iter().enumerate() {
        cum += w;
        if (cum - half).abs() <= 1e-15 * total_w {
            return if let Some(&(next_v, _)) = vals.get(i + 1) {
                0.5 * (v + next_v)
            } else {
                v
            };
        }
        if cum > half {
            return v;
        }
    }
    vals.last().map_or(0.0, |&(v, _)| v)
}

/// Output of multi-view robust Huber consensus fusion at one UV texel.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HuberFusion {
    /// Fused linear-light RGB estimate.
    pub(crate) rgb: [f64; 3],
    /// Total effective Huber-weighted precision $\Lambda = \sum_t w_{\mathrm{eff},t}$.
    pub(crate) precision: f64,
    /// Raw-weight RMS multi-view RGB $L_2$ disagreement around `rgb` (`0.0` for $\le 1$ view).
    pub(crate) residual_rms: f64,
}

/// Robust multi-view RGB fusion: antisymmetric weighted coordinate median initialization (50%
/// breakdown point) followed by 2 Huber IRLS steps (`delta = 0.06` linear RGB).
///
/// Writes the final per-sample effective Huber weights `w_eff,t` into `eff_weights_out` so callers
/// can accumulate `anisotropy = sum(w_eff,t * J_t^T J_t)` strictly under the same natural-parameter
/// weighting as `precision = sum(w_eff,t)`, while `residual_rms` stays raw-weighted so outliers
/// remain visible to uncertainty reporting.
pub(crate) fn fuse_multiview_huber(
    samples: &[([f64; 3], f64)],
    eff_weights_out: &mut Vec<f64>,
) -> HuberFusion {
    eff_weights_out.clear();
    if samples.is_empty() {
        return HuberFusion {
            rgb: [0.0; 3],
            precision: 0.0,
            residual_rms: 0.0,
        };
    }
    let total_w: f64 = samples.iter().map(|(_, w)| *w).sum();
    if !(total_w > 1e-15 && total_w.is_finite()) {
        eff_weights_out.resize(samples.len(), 0.0);
        return HuberFusion {
            rgb: [0.0; 3],
            precision: 0.0,
            residual_rms: 0.0,
        };
    }
    if samples.len() == 1 {
        eff_weights_out.push(samples[0].1.max(0.0));
        return HuberFusion {
            rgb: samples[0].0,
            precision: samples[0].1.max(0.0),
            residual_rms: 0.0,
        };
    }
    let (est, eff_total) = if samples.len() == 2 {
        eff_weights_out.push(samples[0].1);
        eff_weights_out.push(samples[1].1);
        let rgb = [0, 1, 2]
            .map(|c| (samples[0].0[c] * samples[0].1 + samples[1].0[c] * samples[1].1) / total_w);
        (rgb, total_w)
    } else {
        let mut est = [0.0f64; 3];
        let mut vals: Vec<(f64, f64)> = Vec::with_capacity(samples.len());
        for c in 0..3 {
            vals.clear();
            for &(rgb, w) in samples {
                vals.push((rgb[c], w));
            }
            vals.sort_by(|a, b| a.0.total_cmp(&b.0));
            est[c] = weighted_median_sorted(&vals, total_w);
        }
        const HUBER_DELTA: f64 = 0.06;
        eff_weights_out.resize(samples.len(), 0.0);
        for (slot, &(_, w)) in eff_weights_out.iter_mut().zip(samples) {
            *slot = w;
        }
        let mut cand_w = vec![0.0f64; samples.len()];
        let mut eff_total = total_w;
        for _ in 0..2 {
            let mut num = [0.0f64; 3];
            let mut den = 0.0f64;
            for (slot, &(rgb, w)) in cand_w.iter_mut().zip(samples) {
                let dr = rgb[0] - est[0];
                let dg = rgb[1] - est[1];
                let db = rgb[2] - est[2];
                let r = (dr * dr + dg * dg + db * db).sqrt();
                let huber = if r > HUBER_DELTA {
                    HUBER_DELTA / r
                } else {
                    1.0
                };
                let ww = w * huber;
                *slot = ww;
                num[0] += rgb[0] * ww;
                num[1] += rgb[1] * ww;
                num[2] += rgb[2] * ww;
                den += ww;
            }
            if den > 1e-15 && den.is_finite() {
                est = [num[0] / den, num[1] / den, num[2] / den];
                eff_total = den;
                eff_weights_out.copy_from_slice(&cand_w);
            } else {
                break;
            }
        }
        (est, eff_total)
    };

    let mut err2_sum = 0.0f64;
    for &(rgb, w) in samples {
        let dr = rgb[0] - est[0];
        let dg = rgb[1] - est[1];
        let db = rgb[2] - est[2];
        err2_sum += w * (dr * dr + dg * dg + db * db);
    }
    let residual_rms = (err2_sum / total_w).max(0.0).sqrt();

    HuberFusion {
        rgb: est,
        precision: eff_total,
        residual_rms,
    }
}

/// Compute constant world-space surface tangents `(\partial p / \partial u, \partial p / \partial v)`
/// over one triangle with world positions `(p0, p1, p2)` and normalized UV coords `(uv0, uv1, uv2)`.
/// Returns `None` for degenerate UV triangles.
#[inline]
pub(crate) fn triangle_uv_tangents(
    p0: [f64; 3],
    p1: [f64; 3],
    p2: [f64; 3],
    uv0: [f32; 2],
    uv1: [f32; 2],
    uv2: [f32; 2],
) -> Option<([f64; 3], [f64; 3])> {
    let du1 = f64::from(uv1[0]) - f64::from(uv0[0]);
    let dv1 = f64::from(uv1[1]) - f64::from(uv0[1]);
    let du2 = f64::from(uv2[0]) - f64::from(uv0[0]);
    let dv2 = f64::from(uv2[1]) - f64::from(uv0[1]);
    let det = du1 * dv2 - du2 * dv1;
    if !(det.is_finite() && det.abs() > 1e-16) {
        return None;
    }
    let inv = 1.0 / det;
    let e1 = sub3(p1, p0);
    let e2 = sub3(p2, p0);
    let dp_du = [0, 1, 2].map(|a| (dv2 * e1[a] - dv1 * e2[a]) * inv);
    let dp_dv = [0, 1, 2].map(|a| (-du2 * e1[a] + du1 * e2[a]) * inv);
    if dp_du.iter().all(|v| v.is_finite()) && dp_dv.iter().all(|v| v.is_finite()) {
        Some((dp_du, dp_dv))
    } else {
        None
    }
}

/// Exact analytical 2×2 Jacobian
/// `J = ∂(px_obs, py_obs) / ∂(tx_atlas, ty_atlas) = [[j00, j01], [j10, j11]]`
/// measured in `source pixels / atlas texel`.
#[inline]
pub(crate) fn camera_pullback_jacobian(
    cam: &Camera,
    p_w: [f64; 3],
    dp_du: [f64; 3],
    dp_dv: [f64; 3],
    obs_size: (usize, usize),
    atlas_size: (usize, usize),
    aspect: f64,
) -> Option<[[f64; 2]; 2]> {
    let d = sub3(p_w, cam.eye);
    let z = dot3(d, cam.forward);
    if !(z > 1e-9 && z.is_finite()) {
        return None;
    }
    let inv_z = 1.0 / z;
    let xz = dot3(d, cam.right) * inv_z;
    let yz = dot3(d, cam.down) * inv_z;

    let sx_scale = (obs_size.0 as f64) * cam.focal / aspect.max(1e-9) * inv_z;
    let sy_scale = (obs_size.1 as f64) * cam.focal * inv_z;
    let inv_aw = 1.0 / (atlas_size.0.max(1) as f64);
    let inv_ah = 1.0 / (atlas_size.1.max(1) as f64);

    let dx_du = dot3(dp_du, cam.right);
    let dy_du = dot3(dp_du, cam.down);
    let dz_du = dot3(dp_du, cam.forward);

    let dx_dv = dot3(dp_dv, cam.right);
    let dy_dv = dot3(dp_dv, cam.down);
    let dz_dv = dot3(dp_dv, cam.forward);

    let j00 = sx_scale * (dx_du - xz * dz_du) * inv_aw;
    let j10 = sy_scale * (dy_du - yz * dz_du) * inv_aw;
    let j01 = sx_scale * (dx_dv - xz * dz_dv) * inv_ah;
    let j11 = sy_scale * (dy_dv - yz * dz_dv) * inv_ah;

    if j00.is_finite() && j01.is_finite() && j10.is_finite() && j11.is_finite() {
        Some([[j00, j01], [j10, j11]])
    } else {
        None
    }
}

/// Symmetric positive semi-definite 2×2 pullback metric `G = J^T J = [g_uu, g_uv, g_vv]` from
/// Jacobian `j = [[j00, j01], [j10, j11]]`.
#[inline]
pub(crate) fn metric_from_jacobian(j: [[f64; 2]; 2]) -> [f64; 3] {
    let [[j00, j01], [j10, j11]] = j;
    let guu = j00 * j00 + j10 * j10;
    let guv = j00 * j01 + j10 * j11;
    let gvv = j01 * j01 + j11 * j11;
    if guu.is_finite() && guv.is_finite() && gvv.is_finite() {
        [guu, guv, gvv]
    } else {
        [0.0; 3]
    }
}

#[inline]
fn sym2_eigenvalues_f64(g: [f32; 3]) -> (f64, f64) {
    let g0 = f64::from(g[0]);
    let g1 = f64::from(g[1]);
    let g2 = f64::from(g[2]);
    if !(g0.is_finite() && g1.is_finite() && g2.is_finite()) {
        return (0.0, 0.0);
    }
    let trace = g0 + g2;
    let disc = (g0 - g2).hypot(2.0 * g1);
    let lam_max = (0.5 * (trace + disc)).max(0.0);
    let lam_min = if lam_max > 0.0 {
        let det = (g0 * g2 - g1 * g1).max(0.0);
        if det.is_finite() {
            (det / lam_max).min(lam_max)
        } else {
            (0.5 * (trace - disc)).max(0.0)
        }
    } else {
        0.0
    };
    (lam_max, lam_min)
}

/// Eigenvalues `(lambda_max, lambda_min)` of a symmetric positive semi-definite 2×2 tensor
/// `[g_uu, g_uv, g_vv]` computed in `f64` without overflow or catastrophic cancellation.
#[inline]
pub fn sym2_eigenvalues(g: [f32; 3]) -> (f32, f32) {
    let (lam_max, lam_min) = sym2_eigenvalues_f64(g);
    let cap = f64::from(f32::MAX);
    (lam_max.min(cap) as f32, lam_min.min(cap) as f32)
}

/// Scale a finite symmetric `f64` 2×2 metric uniformly into `[-0.5 * f32::MAX, 0.5 * f32::MAX]`
/// whenever any entry overflows, preserving positive semi-definiteness, eigenvector orientation,
/// and eigenvalue ratio while ensuring `lambda_max <= f32::MAX`.
#[inline]
pub(crate) fn clamp_metric_f32(g: [f64; 3]) -> [f32; 3] {
    if !(g[0].is_finite() && g[1].is_finite() && g[2].is_finite()) {
        return [0.0; 3];
    }
    let max_abs = g[0].abs().max(g[1].abs()).max(g[2].abs());
    let limit = 0.5 * f64::from(f32::MAX);
    if max_abs > limit {
        let s = limit / max_abs;
        [(g[0] * s) as f32, (g[1] * s) as f32, (g[2] * s) as f32]
    } else {
        [g[0] as f32, g[1] as f32, g[2] as f32]
    }
}

/// Map continuous projection diagnostics to an 8-bit epistemic trust byte.
///
/// Invariants:
/// - Strictly `0` if and only if the texel is unobserved (`obs_count == 0` or `precision <= 0`).
/// - Strictly monotonic in `precision` (holding residual and sampling density fixed).
/// - Strictly decreasing in multi-view `residual_rms` calibrated to `sensor_sigma`.
/// - Downweights severely foreshortened texels via the smaller singular value of the
///   effective-weight pullback metric $G = \sum_t V_t w_{\mathrm{eff},t} J_t^\top J_t$.
#[inline]
pub(crate) fn compute_trust_u8(
    precision: f32,
    residual_rms: f32,
    metric: [f32; 3],
    obs_count: u16,
    sensor_sigma: f64,
) -> u8 {
    if obs_count == 0 || !(precision.is_finite() && precision > 0.0) {
        return 0;
    }
    let p = f64::from(precision);
    let r = if residual_rms.is_finite() && residual_rms > 0.0 {
        f64::from(residual_rms)
    } else {
        0.0
    };
    let t_prec = p / (p + 0.25);
    let r_scale = (sensor_sigma.max(0.0) * 3.0).max(0.06);
    let ratio = r / r_scale;
    let t_cons = 1.0 / (1.0 + ratio * ratio);

    let (lam_max, lam_min) = sym2_eigenvalues_f64(metric);
    let t_samp = if lam_max > 0.0 && lam_max.is_finite() {
        let min_sv = (lam_min / p.max(1e-15)).max(0.0).sqrt();
        min_sv / (min_sv + 0.25)
    } else {
        // Degenerate zero-area world or UV triangle: penalize conservatively instead of full trust.
        0.0
    };

    let trust = (t_prec * t_cons * t_samp).clamp(0.0, 1.0);
    ((trust * 255.0).round() as u8).max(1)
}

/// Exact partial-pivoting Gaussian elimination on a fixed-size $N \times N$ linear system.
pub(crate) fn solve_linear<const N: usize>(
    mut a: [[f64; N]; N],
    mut b: [f64; N],
) -> Option<[f64; N]> {
    for col in 0..N {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                pivot = r;
            }
        }
        if best < 1e-12 || !best.is_finite() {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for r in (col + 1)..N {
            let f = a[r][col] / diag;
            a[r][col] = 0.0;
            for c in (col + 1)..N {
                a[r][c] -= f * a[col][c];
            }
            b[r] -= f * b[col];
        }
    }
    let mut x = [0.0f64; N];
    for r in (0..N).rev() {
        let mut s = b[r];
        for c in (r + 1)..N {
            s -= a[r][c] * x[c];
        }
        let val = s / a[r][r];
        if !val.is_finite() {
            return None;
        }
        x[r] = val;
    }
    Some(x)
}

/// Partial-pivoting Gaussian elimination on a dense row-major `n × n` linear system.
pub(crate) fn solve_dense(mut a: Vec<f64>, mut b: Vec<f64>, n: usize) -> Option<Vec<f64>> {
    if n == 0 {
        return Some(Vec::new());
    }
    if a.len() != n.checked_mul(n)? || b.len() != n {
        return None;
    }
    for col in 0..n {
        let mut pivot = col;
        let mut best = a[col * n + col].abs();
        for r in (col + 1)..n {
            let v = a[r * n + col].abs();
            if v > best {
                best = v;
                pivot = r;
            }
        }
        if best < 1e-12 || !best.is_finite() {
            return None;
        }
        if pivot != col {
            for c in col..n {
                a.swap(col * n + c, pivot * n + c);
            }
            b.swap(col, pivot);
        }
        let diag = a[col * n + col];
        for r in (col + 1)..n {
            let f = a[r * n + col] / diag;
            a[r * n + col] = 0.0;
            for c in (col + 1)..n {
                a[r * n + c] -= f * a[col * n + c];
            }
            b[r] -= f * b[col];
        }
    }
    let mut x = vec![0.0f64; n];
    for r in (0..n).rev() {
        let mut s = b[r];
        for c in (r + 1)..n {
            s -= a[r * n + c] * x[c];
        }
        let val = s / a[r * n + r];
        if !val.is_finite() {
            return None;
        }
        x[r] = val;
    }
    Some(x)
}
