//! Zero-model monocular visual odometry & epipolar $\mathrm{SO}(3)/\mathrm{SE}(3)$ camera tracker.
//!
//! Recovers Kerf `gen=camera@1` keyframes (`x`, `y`, `z`, `pan`, `tilt`, `roll`, `fov`,
//! `geodesic=true`) directly from raw moving-camera video frames with 100% classical projective &
//! Lie-group geometry (zero ML):
//!
//! 1. **Pyramidal KLT background feature tracks**: detects a spatially balanced Shi-Tomasi corner
//!    grid outside any optional subject `exclude_bbox`, tracks corners frame-to-frame with
//!    3-level inverse-compositional Lucas-Kanade + forward-backward consistency filtering, and
//!    replenishes features when tracks exit the viewport.
//! 2. **GRIC dual-regime model selection**: compares Torr's Geometric Robust Information Criterion
//!    between a planar/pure-rotation projective homography $H \in \mathrm{PGL}(3)$ ($d=2, k=8$)
//!    and a calibrated Essential Matrix $E = [t]_\times R$ ($d=3, k=5$, Hartley-normalized 8-point
//!    RANSAC + SVD projection onto the Essential manifold $\operatorname{diag}(1,1,0)$):
//!    - [`CameraTrackRegime::Static`]: tripod / locked-off camera (sub-pixel background motion).
//!    - [`CameraTrackRegime::PureRotation`]: pan / tilt / roll / nodal zoom via infinite
//!      homography $H_\infty = K R K^{-1}$, optional IAC focal-length self-calibration
//!      ($M^\top M = I$), Polar $\mathrm{SO}(3)$ SVD, and multi-frame $\mathfrak{so}(3)$ ray
//!      bundle adjustment.
//!    - [`CameraTrackRegime::ParallaxSe3`]: translating / dollying / orbiting camera via 4-way
//!      Cheirality disambiguation of $E$, linear DLT 3D landmark triangulation, canonical Kerf
//!      `z = 0` depth-gauge scaling, and alternating multi-frame left-invariant $\mathfrak{se}(3)$
//!      Huber-IRLS PnP Gauss-Newton + 3D structure bundle adjustment.
//! 3. **Exact Kerf camera coordinates**: decomposes $R_{c \to w} = R_{w \to c}^\top$ using the
//!    exact `tilt → pan → roll` order and `Camera::RESTING_FOV = 40.0°` convention of
//!    `kerf_geom::place::Camera::of`, emitting a ready-to-apply `.kerf` edit script.

use std::time::Instant;

use kerf_compose::{ComposeOptions, Compositor, Pass};
use kerf_model::{Catalog, Project, Time};
use kerf_track::planar::{fit_robustly, Homography};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::analysis::homography_motion::{
    is_plausible_homography, lk_track_point, mul_h, rgba_to_luma_f32, LumaPyramid, IDENTITY_H,
};
use crate::error::{EngineError, Result};

/// Kerf's canonical resting vertical field of view in degrees (matches `kerf_geom::place::Camera::RESTING_FOV`).
pub const KERF_RESTING_FOV_DEG: f64 = 40.0;

/// Physical camera motion regime selected automatically via Torr's GRIC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraTrackRegime {
    Static,
    PureRotation,
    ParallaxSe3,
}

/// Configuration for zero-model camera tracking.
#[derive(Clone, Debug)]
pub struct CameraTrackSpec {
    /// Optional start time within the sequence (defaults to `Time::ZERO`).
    pub from: Option<Time>,
    /// Optional end time within the sequence (defaults to sequence duration).
    pub to: Option<Time>,
    /// Maximum number of sampled frames to track (`3..=64`, default `24`).
    pub max_frames: usize,
    /// Optional known vertical field of view in degrees; when `None`, uses Kerf's resting 40°
    /// (with IAC self-calibration enabled for wide pure-rotation shots).
    pub fov: Option<f64>,
    /// Optional normalized `[x0, y0, x1, y1]` subject box excluded from background corner seeding.
    pub exclude_bbox: Option<[f64; 4]>,
    /// Target track id for the emitted `.kerf` edit script (default `"V_cam"`).
    pub track_id: String,
    /// Target clip id for the emitted `.kerf` edit script (default `"cam1"`).
    pub clip_id: String,
    /// Working resolution width in pixels (`160..=640`, default `384`).
    pub work_width: u32,
}

impl Default for CameraTrackSpec {
    fn default() -> Self {
        Self {
            from: None,
            to: None,
            max_frames: 24,
            fov: None,
            exclude_bbox: None,
            track_id: "V_cam".to_owned(),
            clip_id: "cam1".to_owned(),
            work_width: 384,
        }
    }
}

/// One solved camera pose keyframe in Kerf `gen=camera@1` parameter coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraKeyframe {
    pub at_secs: f64,
    /// Horizontal camera offset in canvas widths.
    pub x: f64,
    /// Vertical camera offset in canvas heights (+Y down).
    pub y: f64,
    /// Depth camera offset in canvas heights (+Z forward).
    pub z: f64,
    /// Yaw in degrees (+pan turns camera right).
    pub pan: f64,
    /// Pitch in degrees (+tilt tilts camera up).
    pub tilt: f64,
    /// Roll in degrees (clockwise about forward axis).
    pub roll: f64,
    /// Vertical field of view in degrees.
    pub fov: f64,
}

/// Complete output of zero-model camera tracking.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CameraTrackResult {
    pub regime: CameraTrackRegime,
    pub fov_deg: f64,
    pub keyframes: Vec<CameraKeyframe>,
    pub tracked_points: usize,
    pub inlier_points: usize,
    /// Mean reprojection error in working-resolution pixels, verified directly against Kerf's
    /// pinhole projection (`kerf_geom::place::Camera::of` model).
    pub mean_reproj_px: f64,
    pub gric_homography: f64,
    pub gric_essential: f64,
    pub elapsed_ms: u64,
    /// Ready-to-apply Kerf edit script adding/updating a `gen=camera@1` clip.
    pub script: String,
}

// ---------------------------------------------------------------------------
// Compact 3x3 / N-dim linear algebra & Lie-group helpers
// ---------------------------------------------------------------------------

type Vec3 = [f64; 3];
type Mat3 = [[f64; 3]; 3];

const EYE3: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

#[inline]
fn dot3(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm3(a: Vec3) -> f64 {
    dot3(a, a).sqrt()
}

#[inline]
fn unit3(a: Vec3) -> Vec3 {
    let n = norm3(a);
    if n > 1e-12 {
        [a[0] / n, a[1] / n, a[2] / n]
    } else {
        [0.0, 0.0, 1.0]
    }
}

#[inline]
fn add3(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub3(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale3(a: Vec3, s: f64) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn mat3_vec(m: &Mat3, v: Vec3) -> Vec3 {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
fn mat3_t_vec(m: &Mat3, v: Vec3) -> Vec3 {
    [
        m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2],
        m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2],
        m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
fn mat3_mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

#[inline]
fn mat3_t(a: &Mat3) -> Mat3 {
    [
        [a[0][0], a[1][0], a[2][0]],
        [a[0][1], a[1][1], a[2][1]],
        [a[0][2], a[1][2], a[2][2]],
    ]
}

#[inline]
fn mat3_det(m: &Mat3) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// Exact Rodrigues exponential map $\exp([\omega]_\times) \in \mathrm{SO}(3)$.
fn rodrigues(w: Vec3) -> Mat3 {
    let theta = norm3(w);
    let (a, b) = if theta < 1e-6 {
        let t2 = theta * theta;
        (1.0 - t2 / 6.0, 0.5 - t2 / 24.0)
    } else {
        (theta.sin() / theta, (1.0 - theta.cos()) / (theta * theta))
    };
    let [wx, wy, wz] = w;
    let k = [[0.0, -wz, wy], [wz, 0.0, -wx], [-wy, wx, 0.0]];
    let k2 = mat3_mul(&k, &k);
    let mut r = EYE3;
    for i in 0..3 {
        for j in 0..3 {
            r[i][j] += a * k[i][j] + b * k2[i][j];
        }
    }
    r
}

/// Cyclic Jacobi symmetric eigensolver returning `(eigenvalues, eigenvectors_columns)` sorted in
/// descending order of eigenvalue.
fn jacobi_eigen_sym<const N: usize>(mut a: [[f64; N]; N]) -> ([f64; N], [[f64; N]; N]) {
    let mut v = [[0.0f64; N]; N];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..40 {
        let mut max_off = 0.0f64;
        for p in 0..N {
            for q in (p + 1)..N {
                let apq = a[p][q];
                let abs_apq = apq.abs();
                if abs_apq > max_off {
                    max_off = abs_apq;
                }
                if abs_apq < 1e-14 {
                    continue;
                }
                let app = a[p][p];
                let aqq = a[q][q];
                let tau = (aqq - app) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;
                a[p][p] = app - t * apq;
                a[q][q] = aqq + t * apq;
                a[p][q] = 0.0;
                a[q][p] = 0.0;
                for r in 0..N {
                    if r != p && r != q {
                        let arp = a[r][p];
                        let arq = a[r][q];
                        let nrp = c * arp - s * arq;
                        let nrq = s * arp + c * arq;
                        a[r][p] = nrp;
                        a[p][r] = nrp;
                        a[r][q] = nrq;
                        a[q][r] = nrq;
                    }
                }
                for row in &mut v {
                    let vrp = row[p];
                    let vrq = row[q];
                    row[p] = c * vrp - s * vrq;
                    row[q] = s * vrp + c * vrq;
                }
            }
        }
        if max_off < 1e-13 {
            break;
        }
    }
    let mut vals = [0.0f64; N];
    for i in 0..N {
        vals[i] = a[i][i];
    }
    let mut order: [usize; N] = std::array::from_fn(|i| i);
    order.sort_by(|&i, &j| vals[j].total_cmp(&vals[i]));
    let mut sorted_vals = [0.0f64; N];
    let mut sorted_vecs = [[0.0f64; N]; N];
    for (new_c, &old_c) in order.iter().enumerate() {
        sorted_vals[new_c] = vals[old_c];
        for r in 0..N {
            sorted_vecs[r][new_c] = v[r][old_c];
        }
    }
    (sorted_vals, sorted_vecs)
}

/// Exact 3x3 SVD $A = U \operatorname{diag}(s_0, s_1, s_2) V^\top$ with proper rotations
/// $\det(U) = \det(V) = +1$ (so $s_2$ may carry the sign of $\det(A)$).
fn svd3(a: &Mat3) -> (Mat3, Vec3, Mat3) {
    let ata = mat3_mul(&mat3_t(a), a);
    let (evals, mut v) = jacobi_eigen_sym(ata);
    if mat3_det(&v) < 0.0 {
        for row in &mut v {
            row[2] = -row[2];
        }
    }
    let v0 = [v[0][0], v[1][0], v[2][0]];
    let v1 = [v[0][1], v[1][1], v[2][1]];
    let v2 = [v[0][2], v[1][2], v[2][2]];
    let av0 = mat3_vec(a, v0);
    let av1 = mat3_vec(a, v1);
    let av2 = mat3_vec(a, v2);
    let s0 = norm3(av0);
    let u0 = if s0 > 1e-12 {
        scale3(av0, 1.0 / s0)
    } else {
        [1.0, 0.0, 0.0]
    };
    // Orthogonalize av1 against u0 for exact numerical orthonormality even for degenerate singular values.
    let av1_orth = sub3(av1, scale3(u0, dot3(av1, u0)));
    let s1 = norm3(av1_orth);
    let u1 = if s1 > 1e-12 {
        scale3(av1_orth, 1.0 / s1)
    } else {
        let seed = if u0[0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        unit3(cross3(u0, seed))
    };
    let u2 = unit3(cross3(u0, u1));
    let s2 = dot3(av2, u2);
    let u = [
        [u0[0], u1[0], u2[0]],
        [u0[1], u1[1], u2[1]],
        [u0[2], u1[2], u2[2]],
    ];
    let _ = evals;
    (u, [s0, s1, s2], v)
}

/// Optimal Frobenius projection of a 3x3 matrix `m` onto $\mathrm{SO}(3)$ via Polar SVD.
fn polar_project_so3(m: &Mat3) -> Mat3 {
    let mut scaled = *m;
    if mat3_det(&scaled) < 0.0 {
        for row in &mut scaled {
            for v in row {
                *v = -*v;
            }
        }
    }
    let (u, _s, v) = svd3(&scaled);
    mat3_mul(&u, &mat3_t(&v))
}

/// Gaussian elimination with partial pivoting for small `N x N` dense linear systems.
fn solve_linear<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> Option<[f64; N]> {
    for col in 0..N {
        let mut piv = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                piv = r;
            }
        }
        if !best.is_finite() || best < 1e-12 {
            return None;
        }
        if piv != col {
            a.swap(col, piv);
            b.swap(col, piv);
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
        let mut sum = b[r];
        for c in (r + 1)..N {
            sum -= a[r][c] * x[c];
        }
        x[r] = sum / a[r][r];
        if !x[r].is_finite() {
            return None;
        }
    }
    Some(x)
}

// ---------------------------------------------------------------------------
// Exact Kerf camera conventions (matching `kerf_geom::place::Camera::of`)
// ---------------------------------------------------------------------------

#[inline]
fn kerf_focal_px(height: f64, fov_deg: f64) -> f64 {
    height / 2.0 / (fov_deg.clamp(1.0, 170.0).to_radians() / 2.0).tan()
}

/// Matches `kerf_geom::place::turned`: pitch about X, then yaw about Y.
#[inline]
fn kerf_turned(a: Vec3, pitch: f64, yaw: f64) -> Vec3 {
    let (sp, cp) = pitch.sin_cos();
    let [x, y, z] = a;
    let (y, z) = (y * cp - z * sp, y * sp + z * cp);
    let (sy, cy) = yaw.sin_cos();
    [x * cy + z * sy, y, -x * sy + z * cy]
}

/// Convert a world-to-camera pose `(r_wc, t_wc)` (in frame-0 camera coordinates, pixel units)
/// into exact Kerf `gen=camera@1` parameters (`x`, `y`, `z`, `pan`, `tilt`, `roll`, `fov`).
pub(crate) fn pose_to_kerf_keyframe(
    at_secs: f64,
    r_wc: &Mat3,
    t_wc: Vec3,
    width: f64,
    height: f64,
    fov_deg: f64,
) -> CameraKeyframe {
    // Camera eye offset from frame 0 in pixels: C = -R_wc^T * t_wc.
    let c_px = scale3(mat3_t_vec(r_wc, t_wc), -1.0);
    // Camera basis in world coordinates = rows of R_wc (columns of R_cw = R_wc^T).
    let right = r_wc[0];
    let forward = r_wc[2];
    let tilt_rad = (-forward[1]).clamp(-1.0, 1.0).asin();
    let pan_rad = forward[0].atan2(forward[2]);
    let level_right = kerf_turned([1.0, 0.0, 0.0], tilt_rad, pan_rad);
    let level_down = cross3(forward, level_right);
    let roll_rad = dot3(right, level_down).atan2(dot3(right, level_right));
    CameraKeyframe {
        at_secs,
        x: c_px[0] / width.max(1.0),
        y: c_px[1] / height.max(1.0),
        z: c_px[2] / height.max(1.0),
        pan: pan_rad.to_degrees(),
        tilt: tilt_rad.to_degrees(),
        roll: roll_rad.to_degrees(),
        fov: fov_deg,
    }
}

/// Reconstruct the exact world-to-camera pose `(r_wc, t_wc)` from a [`CameraKeyframe`]
/// (exact mirror of `kerf_geom::place::Camera::of`) for direct reprojection verification.
fn kerf_keyframe_to_pose(kf: &CameraKeyframe, width: f64, height: f64) -> (Mat3, Vec3, f64) {
    let (pitch, yaw, roll) = (
        kf.tilt.to_radians(),
        kf.pan.to_radians(),
        kf.roll.to_radians(),
    );
    let forward = kerf_turned([0.0, 0.0, 1.0], pitch, yaw);
    let level_right = kerf_turned([1.0, 0.0, 0.0], pitch, yaw);
    let level_down = cross3(forward, level_right);
    let (sr, cr) = roll.sin_cos();
    let right = add3(scale3(level_right, cr), scale3(level_down, sr));
    let down = add3(scale3(level_down, cr), scale3(level_right, -sr));
    let r_wc = [right, down, forward];
    let c_px = [kf.x * width, kf.y * height, kf.z * height];
    let t_wc = scale3(mat3_vec(&r_wc, c_px), -1.0);
    let f_px = kerf_focal_px(height, kf.fov);
    (r_wc, t_wc, f_px)
}

#[inline]
fn project_point(
    r_wc: &Mat3,
    t_wc: Vec3,
    x_w: Vec3,
    f_px: f64,
    cx: f64,
    cy: f64,
) -> Option<[f64; 2]> {
    let xc = add3(mat3_vec(r_wc, x_w), t_wc);
    if xc[2] <= 1e-6 {
        return None;
    }
    Some([cx + f_px * xc[0] / xc[2], cy + f_px * xc[1] / xc[2]])
}

// ---------------------------------------------------------------------------
// Dense grid corner detection & multi-frame KLT feature track pool
// ---------------------------------------------------------------------------

struct FeatureTrack {
    obs: Vec<(usize, [f64; 2])>,
}

fn detect_grid_corners(
    luma: &[f32],
    w: usize,
    h: usize,
    exclude_bbox: Option<[f64; 4]>,
    gx_n: usize,
    gy_n: usize,
    existing: &[[f64; 2]],
) -> Vec<[f64; 2]> {
    if w < 16 || h < 16 {
        return Vec::new();
    }
    let (bx0, by0, bx1, by1) = if let Some(bb) = exclude_bbox {
        let pad = 0.03;
        (
            ((bb[0] - pad).clamp(0.0, 1.0) * w as f64).floor() as usize,
            ((bb[1] - pad).clamp(0.0, 1.0) * h as f64).floor() as usize,
            ((bb[2] + pad).clamp(0.0, 1.0) * w as f64).ceil() as usize,
            ((bb[3] + pad).clamp(0.0, 1.0) * h as f64).ceil() as usize,
        )
    } else {
        (w, h, 0, 0)
    };

    let mut ix = vec![0.0f32; w * h];
    let mut iy = vec![0.0f32; w * h];
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            ix[row + x] = 0.5 * (luma[row + x + 1] - luma[row + x - 1]);
            iy[row + x] = 0.5 * (luma[row + w + x] - luma[row - w + x]);
        }
    }

    let min_dist_sq = 100.0f64;
    let mut pts = Vec::with_capacity(gx_n * gy_n);
    for gy in 0..gy_n {
        let y0 = (gy * h / gy_n).max(5);
        let y1 = (((gy + 1) * h) / gy_n).min(h - 5);
        for gx in 0..gx_n {
            let x0 = (gx * w / gx_n).max(5);
            let x1 = (((gx + 1) * w) / gx_n).min(w - 5);
            let mut best = (0.0f64, 0usize, 0usize);
            for y in y0..y1 {
                for x in x0..x1 {
                    if x >= bx0 && x <= bx1 && y >= by0 && y <= by1 {
                        continue;
                    }
                    let mut sxx = 0.0f64;
                    let mut syy = 0.0f64;
                    let mut sxy = 0.0f64;
                    for dy in -2isize..=2 {
                        let rr = (y as isize + dy) as usize * w;
                        for dx in -2isize..=2 {
                            let idx = rr + (x as isize + dx) as usize;
                            let gxv = f64::from(ix[idx]);
                            let gyv = f64::from(iy[idx]);
                            sxx += gxv * gxv;
                            syy += gyv * gyv;
                            sxy += gxv * gyv;
                        }
                    }
                    let tr = sxx + syy;
                    let disc = ((sxx - syy) * (sxx - syy) + 4.0 * sxy * sxy).sqrt();
                    let lam_min = 0.5 * (tr - disc);
                    if lam_min > best.0 {
                        best = (lam_min, x, y);
                    }
                }
            }
            if best.0 > 8e-4 {
                let cand = [best.1 as f64, best.2 as f64];
                let too_close = existing.iter().any(|p| {
                    let dx = p[0] - cand[0];
                    let dy = p[1] - cand[1];
                    dx * dx + dy * dy < min_dist_sq
                });
                if !too_close {
                    pts.push(cand);
                }
            }
        }
    }
    pts
}

fn build_feature_tracks(
    pyramids: &[LumaPyramid],
    w: usize,
    h: usize,
    exclude_bbox: Option<[f64; 4]>,
) -> Vec<FeatureTrack> {
    let n = pyramids.len();
    if n < 2 {
        return Vec::new();
    }
    let init_pts = detect_grid_corners(&pyramids[0].levels[0].0, w, h, exclude_bbox, 14, 10, &[]);
    let mut tracks: Vec<FeatureTrack> = init_pts
        .into_iter()
        .map(|p| FeatureTrack { obs: vec![(0, p)] })
        .collect();
    let mut active: Vec<usize> = (0..tracks.len()).collect();

    for t in 0..(n - 1) {
        let mut next_active = Vec::with_capacity(active.len());
        let mut cur_pts = Vec::with_capacity(active.len());
        for &tid in &active {
            let p = tracks[tid].obs.last().map(|o| o.1).unwrap_or([0.0, 0.0]);
            let Some(q) = lk_track_point(&pyramids[t], &pyramids[t + 1], p) else {
                continue;
            };
            if q[0] < 4.0 || q[1] < 4.0 || q[0] > (w - 5) as f64 || q[1] > (h - 5) as f64 {
                continue;
            }
            let Some(p_back) = lk_track_point(&pyramids[t + 1], &pyramids[t], q) else {
                continue;
            };
            if (p_back[0] - p[0]).hypot(p_back[1] - p[1]) > 1.25 {
                continue;
            }
            tracks[tid].obs.push((t + 1, q));
            next_active.push(tid);
            cur_pts.push(q);
        }
        // Replenish fresh background tracks if active count drops below 70.
        if next_active.len() < 70 && t + 2 < n {
            let fresh = detect_grid_corners(
                &pyramids[t + 1].levels[0].0,
                w,
                h,
                exclude_bbox,
                14,
                10,
                &cur_pts,
            );
            for p in fresh {
                let tid = tracks.len();
                tracks.push(FeatureTrack {
                    obs: vec![(t + 1, p)],
                });
                next_active.push(tid);
            }
        }
        active = next_active;
    }

    tracks.retain(|tr| tr.obs.len() >= 2);
    tracks
}

fn shared_pairs(tracks: &[FeatureTrack], f0: usize, f1: usize) -> Vec<(usize, [f64; 2], [f64; 2])> {
    let mut out = Vec::new();
    for (tid, tr) in tracks.iter().enumerate() {
        let mut p0 = None;
        let mut p1 = None;
        for &(f, pt) in &tr.obs {
            if f == f0 {
                p0 = Some(pt);
            } else if f == f1 {
                p1 = Some(pt);
            }
        }
        if let (Some(a), Some(b)) = (p0, p1) {
            out.push((tid, a, b));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Hartley-normalized 8-point Essential Matrix RANSAC, Cheirality & DLT
// ---------------------------------------------------------------------------

#[inline]
fn to_norm_ray(p: [f64; 2], f_px: f64, cx: f64, cy: f64) -> [f64; 2] {
    [(p[0] - cx) / f_px, (p[1] - cy) / f_px]
}

/// Hartley isotropic normalization of 2D points to zero mean and RMS distance $\sqrt{2}$.
fn hartley_normalize(pts: &[[f64; 2]]) -> (Vec<[f64; 2]>, Mat3) {
    let n = pts.len().max(1) as f64;
    let mut mx = 0.0;
    let mut my = 0.0;
    for p in pts {
        mx += p[0];
        my += p[1];
    }
    mx /= n;
    my /= n;
    let mut mean_d = 0.0;
    for p in pts {
        mean_d += (p[0] - mx).hypot(p[1] - my);
    }
    mean_d /= n;
    let s = if mean_d > 1e-9 {
        std::f64::consts::SQRT_2 / mean_d
    } else {
        1.0
    };
    let normed = pts
        .iter()
        .map(|p| [(p[0] - mx) * s, (p[1] - my) * s])
        .collect();
    let t = [[s, 0.0, -s * mx], [0.0, s, -s * my], [0.0, 0.0, 1.0]];
    (normed, t)
}

/// Project a 3x3 matrix onto the calibrated Essential manifold $\sigma_1 = \sigma_2 = 1, \sigma_3 = 0$.
fn project_essential(e_raw: &Mat3) -> Mat3 {
    let (u, _s, v) = svd3(e_raw);
    let diag = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.0]];
    mat3_mul(&mat3_mul(&u, &diag), &mat3_t(&v))
}

/// Fit an Essential Matrix $E$ from normalized camera coordinates `(x0, x1)` using Hartley
/// normalization + 9x9 normal-equations Jacobi SVD + projection onto the Essential manifold.
fn fit_essential_8pt(x0: &[[f64; 2]], x1: &[[f64; 2]]) -> Option<Mat3> {
    if x0.len() < 8 || x0.len() != x1.len() {
        return None;
    }
    let (n0, t0) = hartley_normalize(x0);
    let (n1, t1) = hartley_normalize(x1);

    let mut ata = [[0.0f64; 9]; 9];
    for (a, b) in n0.iter().zip(&n1) {
        let row = [
            b[0] * a[0],
            b[0] * a[1],
            b[0],
            b[1] * a[0],
            b[1] * a[1],
            b[1],
            a[0],
            a[1],
            1.0,
        ];
        for r in 0..9 {
            for c in r..9 {
                ata[r][c] += row[r] * row[c];
            }
        }
    }
    for r in 0..9 {
        for c in 0..r {
            ata[r][c] = ata[c][r];
        }
    }
    let (_vals, vecs) = jacobi_eigen_sym(ata);
    // Smallest eigenvalue is at column 8 (descending sort).
    let mut e_norm = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            e_norm[r][c] = vecs[r * 3 + c][8];
        }
    }
    let e_unnorm = mat3_mul(&mat3_t(&t1), &mat3_mul(&e_norm, &t0));
    Some(project_essential(&e_unnorm))
}

/// Sampson epipolar distance in **exact pixels** for calibrated Essential matrix `e`.
#[inline]
fn essential_sampson_px(e: &Mat3, x0: [f64; 2], x1: [f64; 2], f_px: f64) -> f64 {
    let p0 = [x0[0], x0[1], 1.0];
    let p1 = [x1[0], x1[1], 1.0];
    let ex0 = mat3_vec(e, p0);
    let etx1 = mat3_t_vec(e, p1);
    let num = dot3(p1, ex0).abs() * f_px;
    let den = (ex0[0] * ex0[0] + ex0[1] * ex0[1] + etx1[0] * etx1[0] + etx1[1] * etx1[1]).sqrt();
    if den > 1e-12 {
        num / den
    } else {
        1e6
    }
}

/// Deterministic RANSAC Essential Matrix estimation from pixel correspondences.
fn fit_essential_ransac(
    p0: &[[f64; 2]],
    p1: &[[f64; 2]],
    f_px: f64,
    cx: f64,
    cy: f64,
) -> Option<(Mat3, Vec<bool>)> {
    let m = p0.len();
    if m < 12 || m != p1.len() {
        return None;
    }
    let x0: Vec<[f64; 2]> = p0.iter().map(|&p| to_norm_ray(p, f_px, cx, cy)).collect();
    let x1: Vec<[f64; 2]> = p1.iter().map(|&p| to_norm_ray(p, f_px, cx, cy)).collect();

    let thresh_px = 2.0;
    let mut best_e = None;
    let mut best_score = f64::INFINITY;
    let mut best_inliers = vec![false; m];
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut pick = [0usize; 8];
    let mut sub0 = [[0.0f64; 2]; 8];
    let mut sub1 = [[0.0f64; 2]; 8];

    for _ in 0..240 {
        let mut k = 0usize;
        let mut guard = 0usize;
        while k < 8 && guard < 128 {
            guard += 1;
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = ((rng >> 33) as usize) % m;
            if !pick[..k].contains(&idx) {
                pick[k] = idx;
                sub0[k] = x0[idx];
                sub1[k] = x1[idx];
                k += 1;
            }
        }
        if k < 8 {
            continue;
        }
        let Some(cand) = fit_essential_8pt(&sub0, &sub1) else {
            continue;
        };
        // MSAC score (capped squared Sampson pixel residual).
        let cap = thresh_px * thresh_px;
        let mut score = 0.0;
        let mut count = 0usize;
        for i in 0..m {
            let err = essential_sampson_px(&cand, x0[i], x1[i], f_px);
            let e2 = err * err;
            if e2 < cap {
                score += e2;
                count += 1;
            } else {
                score += cap;
            }
        }
        if count >= 10 && score < best_score {
            best_score = score;
            best_e = Some(cand);
            for i in 0..m {
                best_inliers[i] = essential_sampson_px(&cand, x0[i], x1[i], f_px) < thresh_px;
            }
        }
    }

    let mut e = best_e?;
    // Refit on all RANSAC inliers for maximum precision.
    let in0: Vec<[f64; 2]> = (0..m).filter(|&i| best_inliers[i]).map(|i| x0[i]).collect();
    let in1: Vec<[f64; 2]> = (0..m).filter(|&i| best_inliers[i]).map(|i| x1[i]).collect();
    if in0.len() >= 10
        && let Some(refined) = fit_essential_8pt(&in0, &in1)
    {
        let mut ref_in = vec![false; m];
        let mut ref_cnt = 0usize;
        for i in 0..m {
            if essential_sampson_px(&refined, x0[i], x1[i], f_px) < thresh_px {
                ref_in[i] = true;
                ref_cnt += 1;
            }
        }
        if ref_cnt >= in0.len() {
            e = refined;
            best_inliers = ref_in;
        }
    }
    Some((e, best_inliers))
}

/// Linear DLT triangulation of one 3D point from two normalized camera observations `(x0, x1)`
/// given camera 0 at `(I, 0)` and camera 1 at `(r1, t1)`.
fn triangulate_dlt_two_view(x0: [f64; 2], x1: [f64; 2], r1: &Mat3, t1: Vec3) -> Option<Vec3> {
    let rows = [
        [-1.0, 0.0, x0[0], 0.0],
        [0.0, -1.0, x0[1], 0.0],
        [
            x1[0] * r1[2][0] - r1[0][0],
            x1[0] * r1[2][1] - r1[0][1],
            x1[0] * r1[2][2] - r1[0][2],
            x1[0] * t1[2] - t1[0],
        ],
        [
            x1[1] * r1[2][0] - r1[1][0],
            x1[1] * r1[2][1] - r1[1][1],
            x1[1] * r1[2][2] - r1[1][2],
            x1[1] * t1[2] - t1[1],
        ],
    ];
    let mut btb = [[0.0f64; 4]; 4];
    for row in &rows {
        for r in 0..4 {
            for c in r..4 {
                btb[r][c] += row[r] * row[c];
            }
        }
    }
    for r in 0..4 {
        for c in 0..r {
            btb[r][c] = btb[c][r];
        }
    }
    let (_vals, vecs) = jacobi_eigen_sym(btb);
    let w = vecs[3][3];
    if w.abs() < 1e-10 {
        return None;
    }
    let x = [vecs[0][3] / w, vecs[1][3] / w, vecs[2][3] / w];
    if x.iter().all(|v| v.is_finite()) {
        Some(x)
    } else {
        None
    }
}

/// Multi-view linear DLT triangulation of one 3D landmark across `obs` (`(r_wc, t_wc, x_norm)`).
fn triangulate_dlt_multiview(obs: &[(Mat3, Vec3, [f64; 2])]) -> Option<Vec3> {
    if obs.len() < 2 {
        return None;
    }
    let mut btb = [[0.0f64; 4]; 4];
    for (r_wc, t_wc, xn) in obs {
        let row_u = [
            xn[0] * r_wc[2][0] - r_wc[0][0],
            xn[0] * r_wc[2][1] - r_wc[0][1],
            xn[0] * r_wc[2][2] - r_wc[0][2],
            xn[0] * t_wc[2] - t_wc[0],
        ];
        let row_v = [
            xn[1] * r_wc[2][0] - r_wc[1][0],
            xn[1] * r_wc[2][1] - r_wc[1][1],
            xn[1] * r_wc[2][2] - r_wc[1][2],
            xn[1] * t_wc[2] - t_wc[1],
        ];
        for row in [&row_u, &row_v] {
            for r in 0..4 {
                for c in r..4 {
                    btb[r][c] += row[r] * row[c];
                }
            }
        }
    }
    for r in 0..4 {
        for c in 0..r {
            btb[r][c] = btb[c][r];
        }
    }
    let (_vals, vecs) = jacobi_eigen_sym(btb);
    let w = vecs[3][3];
    if w.abs() < 1e-10 {
        return None;
    }
    let x = [vecs[0][3] / w, vecs[1][3] / w, vecs[2][3] / w];
    if x.iter().all(|v| v.is_finite()) {
        Some(x)
    } else {
        None
    }
}

/// Decompose $E$ into the unique physically valid `(R, t)` via 4-way Cheirality disambiguation,
/// returning `(R, t, cheirality_ratio, median_parallax_deg, triangulated_points)`.
struct EssentialDecomposition {
    r: Mat3,
    t: Vec3,
    cheirality_ratio: f64,
    median_parallax_deg: f64,
    points: Vec<(usize, Vec3)>,
}

#[inline]
fn skew3(v: Vec3) -> Mat3 {
    [[0.0, -v[2], v[1]], [v[2], 0.0, -v[0]], [-v[1], v[0], 0.0]]
}

/// Nonlinear 5-DoF Levenberg-Marquardt MLE refinement of a calibrated two-view Essential pose
/// `(R, t̂) ∈ SO(3) × S²` minimizing Huber-weighted geometric Sampson pixel error directly on
/// the Essential manifold $E = [\hat{t}]_\times R$ (eliminates algebraic 8-point bias under
/// coupled pan/truck orbit motion).
fn refine_essential_pose_sampson(
    mut r: Mat3,
    mut t: Vec3,
    x0: &[[f64; 2]],
    x1: &[[f64; 2]],
    f_px: f64,
) -> (Mat3, Vec3) {
    const HUBER_DELTA: f64 = 2.0;
    const EPS: f64 = 1e-6;
    t = unit3(t);
    let m = x0.len();
    if m < 8 {
        return (r, t);
    }

    let signed_sampson = |e: &Mat3, a: [f64; 2], b: [f64; 2]| -> f64 {
        let p0 = [a[0], a[1], 1.0];
        let p1 = [b[0], b[1], 1.0];
        let ex0 = mat3_vec(e, p0);
        let etx1 = mat3_t_vec(e, p1);
        let num = dot3(p1, ex0) * f_px;
        let den =
            (ex0[0] * ex0[0] + ex0[1] * ex0[1] + etx1[0] * etx1[0] + etx1[1] * etx1[1]).sqrt();
        if den > 1e-12 {
            num / den
        } else {
            0.0
        }
    };

    let mut lambda = 1e-3f64;
    for _ in 0..14 {
        // Orthonormal tangent basis (b1, b2) of S² at `t`.
        let seed = if t[0].abs() < 0.8 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        let b1 = unit3(cross3(t, seed));
        let b2 = unit3(cross3(t, b1));

        let eval_pose = |dp: [f64; 5]| -> (Mat3, Vec3, Mat3) {
            let nr = mat3_mul(&rodrigues([dp[0], dp[1], dp[2]]), &r);
            let nt = unit3(add3(t, add3(scale3(b1, dp[3]), scale3(b2, dp[4]))));
            let ne = mat3_mul(&skew3(nt), &nr);
            (nr, nt, ne)
        };

        let e0 = mat3_mul(&skew3(t), &r);
        let mut e_pert = [EYE3; 5];
        for k in 0..5 {
            let mut dp = [0.0f64; 5];
            dp[k] = EPS;
            e_pert[k] = eval_pose(dp).2;
        }

        let mut h_mat = [[0.0f64; 5]; 5];
        let mut g_vec = [0.0f64; 5];
        let mut cur_cost = 0.0f64;
        for i in 0..m {
            let r0 = signed_sampson(&e0, x0[i], x1[i]);
            let ra = r0.abs();
            let w_h = if ra <= HUBER_DELTA {
                1.0
            } else {
                HUBER_DELTA / ra
            };
            cur_cost += if ra <= HUBER_DELTA {
                0.5 * ra * ra
            } else {
                HUBER_DELTA * (ra - 0.5 * HUBER_DELTA)
            };
            let mut j = [0.0f64; 5];
            for k in 0..5 {
                j[k] = (signed_sampson(&e_pert[k], x0[i], x1[i]) - r0) / EPS;
            }
            for row in 0..5 {
                g_vec[row] += w_h * j[row] * r0;
                for col in 0..5 {
                    h_mat[row][col] += w_h * j[row] * j[col];
                }
            }
        }
        for (i, row) in h_mat.iter_mut().enumerate() {
            row[i] += lambda * (1.0 + row[i]);
        }
        let neg_g = [-g_vec[0], -g_vec[1], -g_vec[2], -g_vec[3], -g_vec[4]];
        let Some(step) = solve_linear(h_mat, neg_g) else {
            break;
        };
        let step_norm: f64 = step.iter().map(|v| v * v).sum::<f64>().sqrt();
        if step_norm > 0.4 {
            lambda *= 4.0;
            continue;
        }
        let (nr, nt, ne) = eval_pose(step);
        let mut new_cost = 0.0f64;
        for i in 0..m {
            let ra = signed_sampson(&ne, x0[i], x1[i]).abs();
            new_cost += if ra <= HUBER_DELTA {
                0.5 * ra * ra
            } else {
                HUBER_DELTA * (ra - 0.5 * HUBER_DELTA)
            };
        }
        if new_cost <= cur_cost + 1e-9 {
            r = nr;
            t = nt;
            lambda = (lambda * 0.4).max(1e-6);
            if step_norm < 1e-6 {
                break;
            }
        } else {
            lambda = (lambda * 4.0).min(1e4);
        }
    }
    (r, t)
}

fn decompose_essential_cheirality(
    e: &Mat3,
    pairs: &[(usize, [f64; 2], [f64; 2])],
    inliers: &[bool],
    f_px: f64,
    cx: f64,
    cy: f64,
) -> Option<EssentialDecomposition> {
    let (u, _s, v) = svd3(e);
    let w_mat: Mat3 = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
    let wt_mat = mat3_t(&w_mat);
    let vt = mat3_t(&v);

    let mut r1 = mat3_mul(&mat3_mul(&u, &w_mat), &vt);
    if mat3_det(&r1) < 0.0 {
        for row in &mut r1 {
            for val in row {
                *val = -*val;
            }
        }
    }
    let mut r2 = mat3_mul(&mat3_mul(&u, &wt_mat), &vt);
    if mat3_det(&r2) < 0.0 {
        for row in &mut r2 {
            for val in row {
                *val = -*val;
            }
        }
    }
    let t_pos = unit3([u[0][2], u[1][2], u[2][2]]);
    let t_neg = scale3(t_pos, -1.0);
    let candidates = [(r1, t_pos), (r1, t_neg), (r2, t_pos), (r2, t_neg)];

    let inlier_total = inliers.iter().filter(|&&b| b).count();
    if inlier_total < 8 {
        return None;
    }

    let in_x0: Vec<[f64; 2]> = pairs
        .iter()
        .enumerate()
        .filter(|&(i, _)| inliers[i])
        .map(|(_, &(_, p0, _))| to_norm_ray(p0, f_px, cx, cy))
        .collect();
    let in_x1: Vec<[f64; 2]> = pairs
        .iter()
        .enumerate()
        .filter(|&(i, _)| inliers[i])
        .map(|(_, &(_, _, p1))| to_norm_ray(p1, f_px, cx, cy))
        .collect();

    let eval_candidate = |rc: Mat3, tc: Vec3| -> EssentialDecomposition {
        let cam1_center = scale3(mat3_t_vec(&rc, tc), -1.0);
        let mut pts = Vec::new();
        let mut parallaxes = Vec::new();
        for (idx, &(tid, p0, p1)) in pairs.iter().enumerate() {
            if !inliers[idx] {
                continue;
            }
            let x0 = to_norm_ray(p0, f_px, cx, cy);
            let x1 = to_norm_ray(p1, f_px, cx, cy);
            let Some(xw) = triangulate_dlt_two_view(x0, x1, &rc, tc) else {
                continue;
            };
            let xc1 = add3(mat3_vec(&rc, xw), tc);
            if xw[2] <= 1e-4 || xc1[2] <= 1e-4 {
                continue;
            }
            let Some(proj0) = project_point(&EYE3, [0.0; 3], xw, f_px, cx, cy) else {
                continue;
            };
            let Some(proj1) = project_point(&rc, tc, xw, f_px, cx, cy) else {
                continue;
            };
            let e0 = (proj0[0] - p0[0]).hypot(proj0[1] - p0[1]);
            let e1 = (proj1[0] - p1[0]).hypot(proj1[1] - p1[1]);
            if e0 < 3.5 && e1 < 3.5 {
                let ray0 = unit3(xw);
                let ray1 = unit3(sub3(xw, cam1_center));
                let ang = dot3(ray0, ray1).clamp(-1.0, 1.0).acos().to_degrees();
                pts.push((tid, xw));
                parallaxes.push(ang);
            }
        }
        let ratio = pts.len() as f64 / inlier_total as f64;
        let med_par = if parallaxes.is_empty() {
            0.0
        } else {
            parallaxes.sort_by(|a, b| a.total_cmp(b));
            parallaxes[parallaxes.len() / 2]
        };
        EssentialDecomposition {
            r: rc,
            t: tc,
            cheirality_ratio: ratio,
            median_parallax_deg: med_par,
            points: pts,
        }
    };

    let mut best: Option<EssentialDecomposition> = None;
    for (rc, tc) in candidates {
        let cand = eval_candidate(rc, tc);
        if best
            .as_ref()
            .is_none_or(|b| cand.points.len() > b.points.len())
        {
            best = Some(cand);
        }
    }
    let best = best?;
    // Refine the winning (R, t̂) directly on SO(3) × S² via geometric Sampson MLE and re-triangulate.
    let (r_ref, t_ref) = refine_essential_pose_sampson(best.r, best.t, &in_x0, &in_x1, f_px);
    let refined = eval_candidate(r_ref, t_ref);
    if refined.points.len() >= best.points.len().saturating_sub(2) {
        Some(refined)
    } else {
        Some(best)
    }
}

/// Torr's Geometric Robust Information Criterion (GRIC) comparing a 2D homography (`d=2, k=8`)
/// against a 3D calibrated Essential model (`d=3, k=5`) in $\mathbb{R}^4$ correspondence space.
fn compute_gric(errors_px: &[f64], d: f64, k: f64) -> f64 {
    const SIGMA: f64 = 1.5;
    const R_DIM: f64 = 4.0;
    const LAMBDA3: f64 = 2.0;
    let n = errors_px.len().max(1) as f64;
    let lam1 = R_DIM.ln();
    let lam2 = (R_DIM * n).ln();
    let cap = LAMBDA3 * (R_DIM - d);
    let inv_sig2 = 1.0 / (SIGMA * SIGMA);
    let rho_sum: f64 = errors_px.iter().map(|&e| (e * e * inv_sig2).min(cap)).sum();
    rho_sum + lam1 * d * n + lam2 * k
}

/// Symmetric pixel transfer error for a homography `h` (`p0 -> p1`).
fn homography_sym_error_px(
    h: &Homography,
    h_inv: Option<&Homography>,
    p0: [f64; 2],
    p1: [f64; 2],
) -> f64 {
    let q1 = h.apply(p0);
    let ef = if q1[0].is_finite() && q1[1].is_finite() {
        (q1[0] - p1[0]).hypot(q1[1] - p1[1])
    } else {
        1e6
    };
    if let Some(hi) = h_inv {
        let q0 = hi.apply(p1);
        let eb = if q0[0].is_finite() && q0[1].is_finite() {
            (q0[0] - p0[0]).hypot(q0[1] - p0[1])
        } else {
            1e6
        };
        (0.5 * (ef * ef + eb * eb)).sqrt()
    } else {
        ef
    }
}

// ---------------------------------------------------------------------------
// PureRotation solver: IAC FOV self-calibration + SO(3) Huber-IRLS ray BA
// ---------------------------------------------------------------------------

fn iac_orthogonality_cost(homs_0_to_t: &[Homography], w: f64, h: f64, fov_deg: f64) -> f64 {
    let f = kerf_focal_px(h, fov_deg);
    let cx = w * 0.5;
    let cy = h * 0.5;
    let k: Mat3 = [[f, 0.0, cx], [0.0, f, cy], [0.0, 0.0, 1.0]];
    let k_inv: Mat3 = [
        [1.0 / f, 0.0, -cx / f],
        [0.0, 1.0 / f, -cy / f],
        [0.0, 0.0, 1.0],
    ];
    let mut sum = 0.0;
    let mut cnt = 0usize;
    for hom in homs_0_to_t.iter().skip(1) {
        let mut hm = hom.0;
        let mut d = mat3_det(&hm);
        if d < 0.0 {
            for row in &mut hm {
                for v in row {
                    *v = -*v;
                }
            }
            d = -d;
        }
        if !d.is_finite() || d <= 1e-12 {
            continue;
        }
        let s = d.cbrt().recip();
        for row in &mut hm {
            for v in row {
                *v *= s;
            }
        }
        let m = mat3_mul(&k_inv, &mat3_mul(&hm, &k));
        let mtm = mat3_mul(&mat3_t(&m), &m);
        let mut frob2 = 0.0;
        for (r, row) in mtm.iter().enumerate() {
            for (c, &val) in row.iter().enumerate() {
                let target = if r == c { 1.0 } else { 0.0 };
                let diff = val - target;
                frob2 += diff * diff;
            }
        }
        sum += frob2;
        cnt += 1;
    }
    if cnt == 0 {
        1e6
    } else {
        sum / cnt as f64
    }
}

fn self_calibrate_fov_iac(homs_0_to_t: &[Homography], w: f64, h: f64) -> f64 {
    // Check baseline max rotation angle at resting 40°: IAC is degenerate under tiny rotations.
    let f40 = kerf_focal_px(h, KERF_RESTING_FOV_DEG);
    let cx = w * 0.5;
    let cy = h * 0.5;
    let k40: Mat3 = [[f40, 0.0, cx], [0.0, f40, cy], [0.0, 0.0, 1.0]];
    let k40_inv: Mat3 = [
        [1.0 / f40, 0.0, -cx / f40],
        [0.0, 1.0 / f40, -cy / f40],
        [0.0, 0.0, 1.0],
    ];
    let mut max_rot_deg = 0.0f64;
    for hom in homs_0_to_t.iter().skip(1) {
        let m = mat3_mul(&k40_inv, &mat3_mul(&hom.0, &k40));
        let r = polar_project_so3(&m);
        let tr = (r[0][0] + r[1][1] + r[2][2] - 1.0) * 0.5;
        max_rot_deg = max_rot_deg.max(tr.clamp(-1.0, 1.0).acos().to_degrees());
    }
    if max_rot_deg < 6.0 {
        return KERF_RESTING_FOV_DEG;
    }

    let base_cost = iac_orthogonality_cost(homs_0_to_t, w, h, KERF_RESTING_FOV_DEG);
    let obj = |fov: f64| {
        iac_orthogonality_cost(homs_0_to_t, w, h, fov) + 1e-5 * (fov - KERF_RESTING_FOV_DEG).powi(2)
    };
    let mut lo = 26.0f64;
    let mut hi = 70.0f64;
    let phi = 0.5 * (5.0f64.sqrt() - 1.0);
    let mut c = hi - phi * (hi - lo);
    let mut d = lo + phi * (hi - lo);
    let mut fc = obj(c);
    let mut fd = obj(d);
    for _ in 0..24 {
        if fc < fd {
            hi = d;
            d = c;
            fd = fc;
            c = hi - phi * (hi - lo);
            fc = obj(c);
        } else {
            lo = c;
            c = d;
            fc = fd;
            d = lo + phi * (hi - lo);
            fd = obj(d);
        }
    }
    let best_fov = 0.5 * (lo + hi);
    let best_raw = iac_orthogonality_cost(homs_0_to_t, w, h, best_fov);
    if best_raw < 0.65 * base_cost && best_raw < 0.05 {
        best_fov
    } else {
        KERF_RESTING_FOV_DEG
    }
}

/// Optimize `r_wc ∈ SO(3)` for one frame against infinite world rays `rays` observed at `obs_px`
/// via 3-DoF left-invariant $\mathfrak{so}(3)$ Huber-IRLS Levenberg-Marquardt.
fn optimize_rotation_so3(
    mut r_wc: Mat3,
    rays: &[Vec3],
    obs_px: &[[f64; 2]],
    f_px: f64,
    cx: f64,
    cy: f64,
) -> Mat3 {
    const HUBER_DELTA: f64 = 2.0;
    let mut lambda = 1e-3f64;
    for _ in 0..10 {
        let mut h_mat = [[0.0f64; 3]; 3];
        let mut g_vec = [0.0f64; 3];
        let mut cur_cost = 0.0f64;
        let mut used = 0usize;
        for (&ray, &uv) in rays.iter().zip(obs_px) {
            let xc = mat3_vec(&r_wc, ray);
            if xc[2] <= 1e-4 {
                continue;
            }
            let inv_z = 1.0 / xc[2];
            let inv_z2 = inv_z * inv_z;
            let u_pred = cx + f_px * xc[0] * inv_z;
            let v_pred = cy + f_px * xc[1] * inv_z;
            let ru = u_pred - uv[0];
            let rv = v_pred - uv[1];
            let r_norm = ru.hypot(rv);
            let w_h = if r_norm <= HUBER_DELTA {
                1.0
            } else {
                HUBER_DELTA / r_norm
            };
            cur_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
            let ju = [
                -f_px * xc[0] * xc[1] * inv_z2,
                f_px * (1.0 + xc[0] * xc[0] * inv_z2),
                -f_px * xc[1] * inv_z,
            ];
            let jv = [
                -f_px * (1.0 + xc[1] * xc[1] * inv_z2),
                f_px * xc[0] * xc[1] * inv_z2,
                f_px * xc[0] * inv_z,
            ];
            for r in 0..3 {
                g_vec[r] += w_h * (ju[r] * ru + jv[r] * rv);
                for c in 0..3 {
                    h_mat[r][c] += w_h * (ju[r] * ju[c] + jv[r] * jv[c]);
                }
            }
            used += 1;
        }
        if used < 4 {
            break;
        }
        for (i, row) in h_mat.iter_mut().enumerate() {
            row[i] += lambda * (1.0 + row[i]);
        }
        let neg_g = [-g_vec[0], -g_vec[1], -g_vec[2]];
        let Some(dw) = solve_linear(h_mat, neg_g) else {
            break;
        };
        let step_norm = norm3(dw);
        if step_norm > 0.35 {
            lambda *= 4.0;
            continue;
        }
        let cand_r = mat3_mul(&rodrigues(dw), &r_wc);
        let mut new_cost = 0.0f64;
        for (&ray, &uv) in rays.iter().zip(obs_px) {
            let xc = mat3_vec(&cand_r, ray);
            if xc[2] <= 1e-4 {
                new_cost += 1e4;
                continue;
            }
            let r_norm =
                (cx + f_px * xc[0] / xc[2] - uv[0]).hypot(cy + f_px * xc[1] / xc[2] - uv[1]);
            new_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
        }
        if new_cost <= cur_cost + 1e-9 {
            r_wc = cand_r;
            lambda = (lambda * 0.4).max(1e-6);
            if step_norm < 1e-6 {
                break;
            }
        } else {
            lambda = (lambda * 4.0).min(1e4);
        }
    }
    r_wc
}

// ---------------------------------------------------------------------------
// ParallaxSe3 solver: Left-invariant SE(3) Huber-IRLS PnP + Structure BA
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Intrinsics {
    f: f64,
    cx: f64,
    cy: f64,
}

/// Optimize one frame's 6-DoF pose `(r_wc, t_wc) ∈ SE(3)` via left-invariant $\mathfrak{se}(3)$
/// Huber-IRLS Levenberg-Marquardt PnP against triangulated 3D landmarks `pts_w`.
fn optimize_pose_se3(
    mut r_wc: Mat3,
    mut t_wc: Vec3,
    pts_w: &[Vec3],
    obs_px: &[[f64; 2]],
    cam: Intrinsics,
    iters: usize,
) -> (Mat3, Vec3) {
    let Intrinsics { f: f_px, cx, cy } = cam;
    const HUBER_DELTA: f64 = 2.0;
    let mut lambda = 1e-3f64;
    for _ in 0..iters {
        let mut h_mat = [[0.0f64; 6]; 6];
        let mut g_vec = [0.0f64; 6];
        let mut cur_cost = 0.0f64;
        let mut used = 0usize;
        for (&xw, &uv) in pts_w.iter().zip(obs_px) {
            let xc = add3(mat3_vec(&r_wc, xw), t_wc);
            if xc[2] <= 1e-4 {
                continue;
            }
            let inv_z = 1.0 / xc[2];
            let inv_z2 = inv_z * inv_z;
            let ru = cx + f_px * xc[0] * inv_z - uv[0];
            let rv = cy + f_px * xc[1] * inv_z - uv[1];
            let r_norm = ru.hypot(rv);
            let w_h = if r_norm <= HUBER_DELTA {
                1.0
            } else {
                HUBER_DELTA / r_norm
            };
            cur_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
            let ju = [
                -f_px * xc[0] * xc[1] * inv_z2,
                f_px * (1.0 + xc[0] * xc[0] * inv_z2),
                -f_px * xc[1] * inv_z,
                f_px * inv_z,
                0.0,
                -f_px * xc[0] * inv_z2,
            ];
            let jv = [
                -f_px * (1.0 + xc[1] * xc[1] * inv_z2),
                f_px * xc[0] * xc[1] * inv_z2,
                f_px * xc[0] * inv_z,
                0.0,
                f_px * inv_z,
                -f_px * xc[1] * inv_z2,
            ];
            for r in 0..6 {
                g_vec[r] += w_h * (ju[r] * ru + jv[r] * rv);
                for c in 0..6 {
                    h_mat[r][c] += w_h * (ju[r] * ju[c] + jv[r] * jv[c]);
                }
            }
            used += 1;
        }
        if used < 6 {
            break;
        }
        for (i, row) in h_mat.iter_mut().enumerate() {
            row[i] += lambda * (1.0 + row[i]);
        }
        let neg_g = [
            -g_vec[0], -g_vec[1], -g_vec[2], -g_vec[3], -g_vec[4], -g_vec[5],
        ];
        let Some(xi) = solve_linear(h_mat, neg_g) else {
            break;
        };
        let dw = [xi[0], xi[1], xi[2]];
        let dv = [xi[3], xi[4], xi[5]];
        if norm3(dw) > 0.35 {
            lambda *= 4.0;
            continue;
        }
        let dr = rodrigues(dw);
        let cand_r = mat3_mul(&dr, &r_wc);
        let cand_t = add3(mat3_vec(&dr, t_wc), dv);
        let mut new_cost = 0.0f64;
        let mut valid_cnt = 0usize;
        for (&xw, &uv) in pts_w.iter().zip(obs_px) {
            let xc = add3(mat3_vec(&cand_r, xw), cand_t);
            if xc[2] <= 1e-4 {
                new_cost += 1e4;
                continue;
            }
            valid_cnt += 1;
            let r_norm =
                (cx + f_px * xc[0] / xc[2] - uv[0]).hypot(cy + f_px * xc[1] / xc[2] - uv[1]);
            new_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
        }
        if valid_cnt >= 6 && new_cost <= cur_cost + 1e-9 {
            r_wc = cand_r;
            t_wc = cand_t;
            lambda = (lambda * 0.4).max(1e-6);
            if norm3(dw) < 1e-6 && norm3(dv) < 1e-4 {
                break;
            }
        } else {
            lambda = (lambda * 4.0).min(1e4);
        }
    }
    (r_wc, t_wc)
}

/// Refine one 3D world landmark `xw` across all observing cameras `(r_wc, t_wc, uv)` via 3x3
/// Huber-IRLS Gauss-Newton.
fn refine_landmark_3d(
    mut xw: Vec3,
    obs: &[(Mat3, Vec3, [f64; 2])],
    f_px: f64,
    cx: f64,
    cy: f64,
) -> Option<Vec3> {
    const HUBER_DELTA: f64 = 2.0;
    let mut lambda = 1e-3f64;
    for _ in 0..6 {
        let mut h_mat = [[0.0f64; 3]; 3];
        let mut g_vec = [0.0f64; 3];
        let mut cur_cost = 0.0f64;
        for (r_wc, t_wc, uv) in obs {
            let xc = add3(mat3_vec(r_wc, xw), *t_wc);
            if xc[2] <= 1e-4 {
                return None;
            }
            let inv_z = 1.0 / xc[2];
            let inv_z2 = inv_z * inv_z;
            let ru = cx + f_px * xc[0] * inv_z - uv[0];
            let rv = cy + f_px * xc[1] * inv_z - uv[1];
            let r_norm = ru.hypot(rv);
            let w_h = if r_norm <= HUBER_DELTA {
                1.0
            } else {
                HUBER_DELTA / r_norm
            };
            cur_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
            // du/dXw = (f/Z) * r_wc[0] - (f*X/Z^2) * r_wc[2]
            let ju = [
                f_px * (inv_z * r_wc[0][0] - xc[0] * inv_z2 * r_wc[2][0]),
                f_px * (inv_z * r_wc[0][1] - xc[0] * inv_z2 * r_wc[2][1]),
                f_px * (inv_z * r_wc[0][2] - xc[0] * inv_z2 * r_wc[2][2]),
            ];
            let jv = [
                f_px * (inv_z * r_wc[1][0] - xc[1] * inv_z2 * r_wc[2][0]),
                f_px * (inv_z * r_wc[1][1] - xc[1] * inv_z2 * r_wc[2][1]),
                f_px * (inv_z * r_wc[1][2] - xc[1] * inv_z2 * r_wc[2][2]),
            ];
            for r in 0..3 {
                g_vec[r] += w_h * (ju[r] * ru + jv[r] * rv);
                for c in 0..3 {
                    h_mat[r][c] += w_h * (ju[r] * ju[c] + jv[r] * jv[c]);
                }
            }
        }
        for (i, row) in h_mat.iter_mut().enumerate() {
            row[i] += lambda * (1.0 + row[i]);
        }
        let neg_g = [-g_vec[0], -g_vec[1], -g_vec[2]];
        let Some(dx) = solve_linear(h_mat, neg_g) else {
            break;
        };
        let cand = add3(xw, dx);
        let mut new_cost = 0.0f64;
        let mut ok = true;
        for (r_wc, t_wc, uv) in obs {
            let xc = add3(mat3_vec(r_wc, cand), *t_wc);
            if xc[2] <= 1e-4 {
                ok = false;
                break;
            }
            let r_norm =
                (cx + f_px * xc[0] / xc[2] - uv[0]).hypot(cy + f_px * xc[1] / xc[2] - uv[1]);
            new_cost += if r_norm <= HUBER_DELTA {
                0.5 * r_norm * r_norm
            } else {
                HUBER_DELTA * (r_norm - 0.5 * HUBER_DELTA)
            };
        }
        if ok && new_cost <= cur_cost + 1e-9 {
            xw = cand;
            lambda = (lambda * 0.4).max(1e-6);
            if norm3(dx) < 1e-4 {
                break;
            }
        } else {
            lambda = (lambda * 4.0).min(1e4);
        }
    }
    Some(xw)
}

// ---------------------------------------------------------------------------
// Kerf edit script generator
// ---------------------------------------------------------------------------

fn build_camera_script(
    keyframes: &[CameraKeyframe],
    fps: f64,
    start_secs: f64,
    dur_secs: f64,
    track_id: &str,
    clip_id: &str,
    add_track: bool,
) -> String {
    let r4 = |v: f64| (v * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |v: f64| (v * 100.0).round() / 100.0 + 0.0;
    let at_f = (start_secs * fps).round().max(0.0) as i64;
    let dur_f = (dur_secs * fps).round().max(1.0) as i64;

    let mut rel_frames = Vec::with_capacity(keyframes.len());
    let mut last_f = i64::MIN;
    for kf in keyframes {
        let mut rf = ((kf.at_secs - start_secs) * fps).round().max(0.0) as i64;
        if rf <= last_f {
            rf = last_f + 1;
        }
        last_f = rf;
        rel_frames.push(rf);
    }

    let fmt_curve = |vals: Vec<f64>| -> String {
        if vals.len() <= 1 || vals.iter().all(|&v| (v - vals[0]).abs() < 1e-6) {
            return format!("{}", vals.first().copied().unwrap_or(0.0));
        }
        let parts: Vec<String> = rel_frames
            .iter()
            .zip(vals)
            .map(|(&f, v)| format!("{f}f:{v}"))
            .collect();
        format!("{{{}}}", parts.join(" "))
    };

    let cx = fmt_curve(keyframes.iter().map(|k| r4(k.x)).collect());
    let cy = fmt_curve(keyframes.iter().map(|k| r4(k.y)).collect());
    let cz = fmt_curve(keyframes.iter().map(|k| r4(k.z)).collect());
    let cpan = fmt_curve(keyframes.iter().map(|k| r2(k.pan)).collect());
    let ctilt = fmt_curve(keyframes.iter().map(|k| r2(k.tilt)).collect());
    let croll = fmt_curve(keyframes.iter().map(|k| r2(k.roll)).collect());
    let fov = r2(keyframes.first().map_or(KERF_RESTING_FOV_DEG, |k| k.fov));

    let mut lines = Vec::new();
    if add_track {
        lines.push(format!("track add {track_id} video"));
    }
    lines.push(format!(
        "overwrite gen=camera@1 at={at_f}f dur={dur_f}f on={track_id} as={clip_id}"
    ));
    lines.push(format!(
        "set {clip_id} geodesic=true fov={fov} x={cx} y={cy} z={cz} pan={cpan} tilt={ctilt} roll={croll}"
    ));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Core frame-level & sequence-level entry points
// ---------------------------------------------------------------------------

/// Track camera motion directly from a sequence of decoded RGBA8 frames `(width, height, rgba)`
/// sampled at timestamps `timestamps_secs` (100% zero ML).
pub fn track_camera_frames(
    frames: &[(usize, usize, Vec<u8>)],
    timestamps_secs: &[f64],
    fps: f64,
    spec: &CameraTrackSpec,
    add_track: bool,
) -> Result<CameraTrackResult> {
    let started = Instant::now();
    let n = frames.len();
    if n < 3 || timestamps_secs.len() != n {
        return Err(EngineError::msg(
            "camera tracking requires at least 3 frames with matching timestamps",
        ));
    }
    let (w, h, _) = frames[0];
    if w < 32 || h < 32 {
        return Err(EngineError::msg(
            "camera tracking requires at least 32x32 frames",
        ));
    }
    for (fw, fh, buf) in frames {
        if *fw != w || *fh != h || buf.len() != w * h * 4 {
            return Err(EngineError::msg(
                "camera tracking frames must share identical RGBA8 dimensions",
            ));
        }
    }
    let wf = w as f64;
    let hf = h as f64;
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let back = kerf_focal_px(hf, KERF_RESTING_FOV_DEG);
    let start_secs = timestamps_secs[0];
    let dur_secs = (timestamps_secs[n - 1] - start_secs).max(1.0 / fps.max(1.0));

    // 1. Build 3-level luma pyramids in parallel and extract multi-frame KLT tracks.
    let pyramids: Vec<LumaPyramid> = frames
        .par_iter()
        .map(|(_, _, rgba)| LumaPyramid::build(rgba_to_luma_f32(rgba), w, h))
        .collect();
    let tracks = build_feature_tracks(&pyramids, w, h, spec.exclude_bbox);
    if tracks.len() < 12 {
        return Err(EngineError::msg(
            "not enough textured background corners to track camera motion",
        ));
    }

    // 2. Measure max median background displacement to detect Static / locked-off cameras.
    let mut max_med_disp = 0.0f64;
    let mut best_base_frame = n - 1;
    let mut best_base_score = -1.0f64;
    for t in 1..n {
        let pairs = shared_pairs(&tracks, 0, t);
        if pairs.len() < 12 {
            continue;
        }
        let mut disps: Vec<f64> = pairs
            .iter()
            .map(|&(_, a, b)| (b[0] - a[0]).hypot(b[1] - a[1]))
            .collect();
        disps.sort_by(|a, b| a.total_cmp(b));
        let med = disps[disps.len() / 2];
        max_med_disp = max_med_disp.max(med);
        if pairs.len() >= 20 {
            let score = med * (pairs.len() as f64).sqrt();
            if score > best_base_score {
                best_base_score = score;
                best_base_frame = t;
            }
        }
    }

    let init_fov = spec.fov.unwrap_or(KERF_RESTING_FOV_DEG).clamp(15.0, 120.0);

    if max_med_disp < 1.25 {
        let kfs: Vec<CameraKeyframe> = timestamps_secs
            .iter()
            .map(|&ts| CameraKeyframe {
                at_secs: ts,
                x: 0.0,
                y: 0.0,
                z: 0.0,
                pan: 0.0,
                tilt: 0.0,
                roll: 0.0,
                fov: init_fov,
            })
            .collect();
        let mut err_sum = 0.0;
        let mut err_cnt = 0usize;
        for tr in &tracks {
            let p0 = tr.obs[0].1;
            for &(_, pt) in tr.obs.iter().skip(1) {
                err_sum += (pt[0] - p0[0]).hypot(pt[1] - p0[1]);
                err_cnt += 1;
            }
        }
        let mean_reproj_px = if err_cnt > 0 {
            err_sum / err_cnt as f64
        } else {
            0.0
        };
        let script = build_camera_script(
            &kfs,
            fps,
            start_secs,
            dur_secs,
            &spec.track_id,
            &spec.clip_id,
            add_track,
        );
        return Ok(CameraTrackResult {
            regime: CameraTrackRegime::Static,
            fov_deg: init_fov,
            keyframes: kfs,
            tracked_points: tracks.len(),
            inlier_points: tracks.len(),
            mean_reproj_px,
            gric_homography: 0.0,
            gric_essential: 0.0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            script,
        });
    }

    // 3. Evaluate Homography vs Calibrated Essential Matrix on baseline pair (0, best_base_frame)
    //    and apply Torr's GRIC model selection.
    let base_pairs = shared_pairs(&tracks, 0, best_base_frame);
    let p0_base: Vec<[f64; 2]> = base_pairs.iter().map(|&(_, a, _)| a).collect();
    let pb_base: Vec<[f64; 2]> = base_pairs.iter().map(|&(_, _, b)| b).collect();

    let f_init = kerf_focal_px(hf, init_fov);
    let hom_base = fit_robustly(&p0_base, &pb_base, 2.0);
    let (gric_h, p75_h_err) = if let Some((h_mat, _)) = hom_base {
        let h_inv = h_mat.inverse();
        let mut errs: Vec<f64> = p0_base
            .iter()
            .zip(&pb_base)
            .map(|(&a, &b)| homography_sym_error_px(&h_mat, h_inv.as_ref(), a, b))
            .collect();
        let gric = compute_gric(&errs, 2.0, 8.0);
        errs.sort_by(|a, b| a.total_cmp(b));
        let p75 = errs[(errs.len() * 3) / 4];
        (gric, p75)
    } else {
        (f64::INFINITY, 100.0)
    };

    let ess_fit = fit_essential_ransac(&p0_base, &pb_base, f_init, cx, cy);
    let (gric_e, ess_decomp) = if let Some((e_mat, ref inliers)) = ess_fit {
        let errs: Vec<f64> = p0_base
            .iter()
            .zip(&pb_base)
            .map(|(&a, &b)| {
                let x0 = to_norm_ray(a, f_init, cx, cy);
                let x1 = to_norm_ray(b, f_init, cx, cy);
                essential_sampson_px(&e_mat, x0, x1, f_init)
            })
            .collect();
        let gric = compute_gric(&errs, 3.0, 5.0);
        let decomp = decompose_essential_cheirality(&e_mat, &base_pairs, inliers, f_init, cx, cy);
        (gric, decomp)
    } else {
        (f64::INFINITY, None)
    };

    let prefer_parallax = gric_e < gric_h
        && p75_h_err > 1.8
        && ess_decomp.as_ref().is_some_and(|d| {
            d.cheirality_ratio >= 0.65 && d.points.len() >= 14 && d.median_parallax_deg >= 1.2
        });

    let ctx = TrackSolveContext {
        tracks: &tracks,
        n,
        wf,
        hf,
        back,
        timestamps_secs,
        fps,
        spec,
        add_track,
        gric_h,
        gric_e,
        started,
    };

    // 4A. Try ParallaxSe3 (6-DoF SE(3) PnP + alternating 3D structure BA) when GRIC prefers E.
    if prefer_parallax
        && let Some(decomp) = ess_decomp
        && let Some(se3_res) = solve_parallax_se3(&ctx, best_base_frame, &decomp, init_fov)
    {
        return Ok(se3_res);
    }

    // 4B. PureRotation: chain pairwise homographies H_{0 -> t}, optional IAC FOV calibration,
    //     Polar SO(3) projection, and drift-free multi-frame so(3) ray bundle adjustment.
    solve_pure_rotation(&ctx)
}

struct TrackSolveContext<'a> {
    tracks: &'a [FeatureTrack],
    n: usize,
    wf: f64,
    hf: f64,
    back: f64,
    timestamps_secs: &'a [f64],
    fps: f64,
    spec: &'a CameraTrackSpec,
    add_track: bool,
    gric_h: f64,
    gric_e: f64,
    started: Instant,
}

fn solve_pure_rotation_inner(
    tracks: &[FeatureTrack],
    n: usize,
    wf: f64,
    hf: f64,
    fixed_fov: Option<f64>,
) -> Result<(f64, Vec<Mat3>, usize, f64)> {
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let max_shift = 0.45 * wf.max(hf);

    // Chain pairwise homographies ΔH_{t -> t+1} -> H_{0 -> t}.
    let mut homs_0_to_t = vec![IDENTITY_H; n];
    for t in 0..(n - 1) {
        let pairs = shared_pairs(tracks, t, t + 1);
        let step = if pairs.len() >= 8 {
            let p0: Vec<[f64; 2]> = pairs.iter().map(|&(_, a, _)| a).collect();
            let p1: Vec<[f64; 2]> = pairs.iter().map(|&(_, _, b)| b).collect();
            fit_robustly(&p0, &p1, 2.0)
                .map(|(h, _)| h)
                .filter(|h| is_plausible_homography(h, wf as usize, hf as usize, max_shift))
                .unwrap_or(IDENTITY_H)
        } else {
            IDENTITY_H
        };
        homs_0_to_t[t + 1] = mul_h(&step, &homs_0_to_t[t]);
    }

    let fov_deg = fixed_fov
        .map(|v| v.clamp(15.0, 120.0))
        .unwrap_or_else(|| self_calibrate_fov_iac(&homs_0_to_t, wf, hf));
    let f_px = kerf_focal_px(hf, fov_deg);
    let k: Mat3 = [[f_px, 0.0, cx], [0.0, f_px, cy], [0.0, 0.0, 1.0]];
    let k_inv: Mat3 = [
        [1.0 / f_px, 0.0, -cx / f_px],
        [0.0, 1.0 / f_px, -cy / f_px],
        [0.0, 0.0, 1.0],
    ];

    // Initial rotations from infinite homography H_{0 -> t} = K R_{w->c}(t) K^{-1}.
    let mut rots = vec![EYE3; n];
    for t in 1..n {
        let m = mat3_mul(&k_inv, &mat3_mul(&homs_0_to_t[t].0, &k));
        rots[t] = polar_project_so3(&m);
    }

    // 2 outer iterations of multi-frame SO(3) ray bundle adjustment (eliminates chaining drift).
    let mut world_rays: Vec<Option<Vec3>> = vec![None; tracks.len()];
    for _pass in 0..2 {
        for (tid, tr) in tracks.iter().enumerate() {
            let mut sum = [0.0f64; 3];
            for &(frame_t, uv) in &tr.obs {
                let ray_c = unit3([(uv[0] - cx) / f_px, (uv[1] - cy) / f_px, 1.0]);
                let ray_w = mat3_t_vec(&rots[frame_t], ray_c);
                sum = add3(sum, ray_w);
            }
            if norm3(sum) > 1e-6 {
                world_rays[tid] = Some(unit3(sum));
            }
        }
        for (t, rot) in rots.iter_mut().enumerate().take(n).skip(1) {
            let mut rays_t = Vec::new();
            let mut obs_t = Vec::new();
            for (tid, tr) in tracks.iter().enumerate() {
                let Some(rw) = world_rays[tid] else {
                    continue;
                };
                if let Some(&(_, uv)) = tr.obs.iter().find(|&&(f, _)| f == t) {
                    rays_t.push(rw);
                    obs_t.push(uv);
                }
            }
            if rays_t.len() >= 6 {
                *rot = optimize_rotation_so3(*rot, &rays_t, &obs_t, f_px, cx, cy);
            }
        }
    }

    // Verify reprojection error directly through Kerf's camera convention.
    let mut err_sum = 0.0f64;
    let mut err_cnt = 0usize;
    let mut inlier_tracks = 0usize;
    for (tid, tr) in tracks.iter().enumerate() {
        let Some(rw) = world_rays[tid] else {
            continue;
        };
        let mut tr_sum = 0.0;
        let mut tr_cnt = 0usize;
        for &(frame_t, uv) in &tr.obs {
            let kf = pose_to_kerf_keyframe(0.0, &rots[frame_t], [0.0; 3], wf, hf, fov_deg);
            let (r_chk, t_chk, f_chk) = kerf_keyframe_to_pose(&kf, wf, hf);
            if let Some(proj) = project_point(&r_chk, t_chk, rw, f_chk, cx, cy) {
                let e = (proj[0] - uv[0]).hypot(proj[1] - uv[1]);
                tr_sum += e;
                tr_cnt += 1;
            }
        }
        if tr_cnt > 0 && tr_sum / (tr_cnt as f64) < 3.0 {
            inlier_tracks += 1;
            err_sum += tr_sum;
            err_cnt += tr_cnt;
        }
    }
    let mean_reproj_px = if err_cnt > 0 {
        err_sum / err_cnt as f64
    } else {
        0.0
    };
    Ok((fov_deg, rots, inlier_tracks, mean_reproj_px))
}

fn solve_pure_rotation(ctx: &TrackSolveContext<'_>) -> Result<CameraTrackResult> {
    let (fov_deg, rots, inlier_tracks, mean_reproj_px) =
        solve_pure_rotation_inner(ctx.tracks, ctx.n, ctx.wf, ctx.hf, ctx.spec.fov)?;
    let kfs: Vec<CameraKeyframe> = (0..ctx.n)
        .map(|t| {
            pose_to_kerf_keyframe(
                ctx.timestamps_secs[t],
                &rots[t],
                [0.0; 3],
                ctx.wf,
                ctx.hf,
                fov_deg,
            )
        })
        .collect();
    let start_secs = ctx.timestamps_secs[0];
    let dur_secs = (ctx.timestamps_secs[ctx.n - 1] - start_secs).max(1.0 / ctx.fps.max(1.0));
    let script = build_camera_script(
        &kfs,
        ctx.fps,
        start_secs,
        dur_secs,
        &ctx.spec.track_id,
        &ctx.spec.clip_id,
        ctx.add_track,
    );
    Ok(CameraTrackResult {
        regime: CameraTrackRegime::PureRotation,
        fov_deg,
        keyframes: kfs,
        tracked_points: ctx.tracks.len(),
        inlier_points: inlier_tracks,
        mean_reproj_px,
        gric_homography: ctx.gric_h,
        gric_essential: ctx.gric_e,
        elapsed_ms: ctx.started.elapsed().as_millis() as u64,
        script,
    })
}

type Pose3 = (Mat3, Vec3);

fn solve_parallax_se3_inner(
    ctx: &TrackSolveContext<'_>,
    base_frame: usize,
    decomp: &EssentialDecomposition,
    fov_deg: f64,
) -> Option<(Vec<Pose3>, usize, f64)> {
    let tracks = ctx.tracks;
    let n = ctx.n;
    let wf = ctx.wf;
    let hf = ctx.hf;
    let back = ctx.back;
    let f_px = kerf_focal_px(hf, fov_deg);
    let cx = wf * 0.5;
    let cy = hf * 0.5;
    let cam = Intrinsics { f: f_px, cx, cy };

    // Rescale initial two-view reconstruction so median landmark depth equals Kerf's canonical
    // `z = 0` plane distance (`back = height / (2 tan(40°/2))`).
    let mut zs: Vec<f64> = decomp.points.iter().map(|&(_, x)| x[2]).collect();
    if zs.len() < 12 {
        return None;
    }
    zs.sort_by(|a, b| a.total_cmp(b));
    let med_z = zs[zs.len() / 2];
    if !med_z.is_finite() || med_z <= 1e-6 {
        return None;
    }
    let scale = back / med_z;

    let mut landmarks: Vec<Option<Vec3>> = vec![None; tracks.len()];
    for &(tid, xw) in &decomp.points {
        let sx = scale3(xw, scale);
        if sx[2] > 0.1 * back && sx[2] < 10.0 * back {
            landmarks[tid] = Some(sx);
        }
    }

    let mut poses: Vec<(Mat3, Vec3)> = vec![(EYE3, [0.0; 3]); n];
    let mut posed = vec![false; n];
    posed[0] = true;
    poses[base_frame] = (decomp.r, scale3(decomp.t, scale));
    posed[base_frame] = true;

    // Incrementally localize all remaining frames via 6-DoF SE(3) PnP.
    for t in 1..n {
        if t == base_frame {
            continue;
        }
        // Interpolate an initial seed between frame 0 and base_frame (or previous frame).
        let (mut r_init, mut t_init) = if posed[t - 1] {
            poses[t - 1]
        } else {
            (EYE3, [0.0; 3])
        };
        let mut pts_w = Vec::new();
        let mut obs_px = Vec::new();
        for (tid, tr) in tracks.iter().enumerate() {
            let Some(xw) = landmarks[tid] else {
                continue;
            };
            if let Some(&(_, uv)) = tr.obs.iter().find(|&&(f, _)| f == t) {
                pts_w.push(xw);
                obs_px.push(uv);
            }
        }
        // If too few initial landmarks remain visible, triangulate newly-observed tracks from
        // already-posed frames before localizing frame `t`.
        if pts_w.len() < 10 {
            for (tid, tr) in tracks.iter().enumerate() {
                if landmarks[tid].is_some() {
                    continue;
                }
                let mut m_obs = Vec::new();
                for &(f, uv) in &tr.obs {
                    if posed[f] {
                        let (rf, tf) = poses[f];
                        m_obs.push((rf, tf, to_norm_ray(uv, f_px, cx, cy)));
                    }
                }
                if m_obs.len() >= 2
                    && let Some(xw) = triangulate_dlt_multiview(&m_obs)
                    && xw[2] > 0.1 * back
                    && xw[2] < 12.0 * back
                {
                    landmarks[tid] = Some(xw);
                    if let Some(&(_, uv)) = tr.obs.iter().find(|&&(f, _)| f == t) {
                        pts_w.push(xw);
                        obs_px.push(uv);
                    }
                }
            }
        }
        if pts_w.len() >= 6 {
            (r_init, t_init) = optimize_pose_se3(r_init, t_init, &pts_w, &obs_px, cam, 14);
        }
        poses[t] = (r_init, t_init);
        posed[t] = true;
    }

    // 8 alternating Bundle Adjustment passes (3D structure refinement -> scale gauge -> 6-DoF PnP).
    for _ba in 0..8 {
        // Structure pass: triangulate/refine all tracks with >= 2 views and >= 0.8° parallax.
        for (tid, tr) in tracks.iter().enumerate() {
            if tr.obs.len() < 2 {
                continue;
            }
            // Check ray parallax between first and last observation.
            let (f_first, _) = tr.obs[0];
            let (f_last, _) = tr.obs[tr.obs.len() - 1];
            let c0 = scale3(mat3_t_vec(&poses[f_first].0, poses[f_first].1), -1.0);
            let c1 = scale3(mat3_t_vec(&poses[f_last].0, poses[f_last].1), -1.0);
            if norm3(sub3(c1, c0)) < 0.01 * back && landmarks[tid].is_none() {
                continue;
            }
            let init_x = match landmarks[tid] {
                Some(x) => x,
                None => {
                    let m_obs: Vec<(Mat3, Vec3, [f64; 2])> = tr
                        .obs
                        .iter()
                        .map(|&(f, uv)| (poses[f].0, poses[f].1, to_norm_ray(uv, f_px, cx, cy)))
                        .collect();
                    let Some(x) = triangulate_dlt_multiview(&m_obs) else {
                        continue;
                    };
                    x
                }
            };
            let px_obs: Vec<(Mat3, Vec3, [f64; 2])> = tr
                .obs
                .iter()
                .map(|&(f, uv)| (poses[f].0, poses[f].1, uv))
                .collect();
            let Some(ref_x) = refine_landmark_3d(init_x, &px_obs, f_px, cx, cy) else {
                landmarks[tid] = None;
                continue;
            };
            // Verify positive depth and bounded reprojection error across all observing frames.
            let mut sum_e = 0.0;
            let mut valid = true;
            for &(rf, tf, uv) in &px_obs {
                let xc = add3(mat3_vec(&rf, ref_x), tf);
                if xc[2] <= 0.08 * back || xc[2] > 15.0 * back {
                    valid = false;
                    break;
                }
                sum_e +=
                    (cx + f_px * xc[0] / xc[2] - uv[0]).hypot(cy + f_px * xc[1] / xc[2] - uv[1]);
            }
            if valid && sum_e / (px_obs.len() as f64) < 3.5 {
                landmarks[tid] = Some(ref_x);
            } else {
                landmarks[tid] = None;
            }
        }

        // Fix global scale gauge: median landmark depth in frame 0 == `back`.
        let mut z0s: Vec<f64> = landmarks
            .iter()
            .filter_map(|opt| opt.map(|x| x[2]).filter(|&z| z > 1e-4))
            .collect();
        if z0s.len() < 10 {
            return None;
        }
        z0s.sort_by(|a, b| a.total_cmp(b));
        let cur_med = z0s[z0s.len() / 2];
        if cur_med > 1e-4 {
            let renorm = back / cur_med;
            for lm in landmarks.iter_mut().flatten() {
                *lm = scale3(*lm, renorm);
            }
            for (_, t_wc) in poses.iter_mut().skip(1) {
                *t_wc = scale3(*t_wc, renorm);
            }
        }

        // Motion pass: refine every pose t = 1..n-1 with 6-DoF SE(3) LM PnP.
        for (t, pose) in poses.iter_mut().enumerate().take(n).skip(1) {
            let mut pts_w = Vec::new();
            let mut obs_px = Vec::new();
            for (tid, tr) in tracks.iter().enumerate() {
                let Some(xw) = landmarks[tid] else {
                    continue;
                };
                if let Some(&(_, uv)) = tr.obs.iter().find(|&&(f, _)| f == t) {
                    pts_w.push(xw);
                    obs_px.push(uv);
                }
            }
            if pts_w.len() >= 6 {
                *pose = optimize_pose_se3(pose.0, pose.1, &pts_w, &obs_px, cam, 10);
            }
        }
    }

    // Verify all camera centers are bounded and reprojection through Kerf's exact camera is tight.
    for (r_wc, t_wc) in &poses {
        let c_px = scale3(mat3_t_vec(r_wc, *t_wc), -1.0);
        if !c_px.iter().all(|v| v.is_finite()) || norm3(c_px) > 5.0 * back {
            return None;
        }
    }

    let mut err_sum = 0.0f64;
    let mut err_cnt = 0usize;
    let mut inlier_tracks = 0usize;
    for (tid, tr) in tracks.iter().enumerate() {
        let Some(xw) = landmarks[tid] else {
            continue;
        };
        let mut tr_sum = 0.0;
        let mut tr_cnt = 0usize;
        for &(frame_t, uv) in &tr.obs {
            let kf =
                pose_to_kerf_keyframe(0.0, &poses[frame_t].0, poses[frame_t].1, wf, hf, fov_deg);
            let (r_chk, t_chk, f_chk) = kerf_keyframe_to_pose(&kf, wf, hf);
            if let Some(proj) = project_point(&r_chk, t_chk, xw, f_chk, cx, cy) {
                tr_sum += (proj[0] - uv[0]).hypot(proj[1] - uv[1]);
                tr_cnt += 1;
            }
        }
        if tr_cnt > 0 && tr_sum / (tr_cnt as f64) < 3.5 {
            inlier_tracks += 1;
            err_sum += tr_sum;
            err_cnt += tr_cnt;
        }
    }
    if inlier_tracks < 10 || err_cnt == 0 {
        return None;
    }
    let mean_reproj_px = err_sum / err_cnt as f64;
    if mean_reproj_px > 4.5 {
        return None;
    }
    Some((poses, inlier_tracks, mean_reproj_px))
}

fn solve_parallax_se3(
    ctx: &TrackSolveContext<'_>,
    base_frame: usize,
    decomp: &EssentialDecomposition,
    fov_deg: f64,
) -> Option<CameraTrackResult> {
    let (poses, inlier_tracks, mean_reproj_px) =
        solve_parallax_se3_inner(ctx, base_frame, decomp, fov_deg)?;
    let kfs: Vec<CameraKeyframe> = (0..ctx.n)
        .map(|t| {
            pose_to_kerf_keyframe(
                ctx.timestamps_secs[t],
                &poses[t].0,
                poses[t].1,
                ctx.wf,
                ctx.hf,
                fov_deg,
            )
        })
        .collect();
    let start_secs = ctx.timestamps_secs[0];
    let dur_secs = (ctx.timestamps_secs[ctx.n - 1] - start_secs).max(1.0 / ctx.fps.max(1.0));
    let script = build_camera_script(
        &kfs,
        ctx.fps,
        start_secs,
        dur_secs,
        &ctx.spec.track_id,
        &ctx.spec.clip_id,
        ctx.add_track,
    );
    Some(CameraTrackResult {
        regime: CameraTrackRegime::ParallaxSe3,
        fov_deg,
        keyframes: kfs,
        tracked_points: ctx.tracks.len(),
        inlier_points: inlier_tracks,
        mean_reproj_px,
        gric_homography: ctx.gric_h,
        gric_essential: ctx.gric_e,
        elapsed_ms: ctx.started.elapsed().as_millis() as u64,
        script,
    })
}

/// Track camera motion across a Kerf sequence (rendering the sequence's background picture at
/// working resolution and emitting a ready-to-apply `gen=camera@1` edit script).
pub fn track_sequence_camera(
    project: &Project,
    sequence: Option<&str>,
    spec: &CameraTrackSpec,
) -> Result<CameraTrackResult> {
    let seq = crate::program::program_sequence(project, sequence)?;
    let seq_id = seq.id.as_str();
    let fps = seq.rate.fps().max(1.0);
    let seq_dur = seq.duration().seconds().max(0.0);
    let from_s = spec
        .from
        .map(|t| t.seconds())
        .unwrap_or(0.0)
        .clamp(0.0, seq_dur);
    let to_s = spec
        .to
        .map(|t| t.seconds())
        .unwrap_or(seq_dur)
        .clamp(from_s, seq_dur);
    let span = to_s - from_s;
    if span <= 1e-4 {
        return Err(EngineError::msg(
            "camera tracking requires a non-empty time span",
        ));
    }

    let max_frames = spec.max_frames.clamp(3, 64);
    let total_seq_frames = ((span * fps).round() as usize + 1).max(3);
    let sample_count = total_seq_frames.min(max_frames).max(3);
    let work_w = spec.work_width.clamp(160, 640);
    let scale = (f64::from(work_w) / f64::from(seq.width.max(1))).min(1.0);

    let comp = Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: Some(seq_id.to_owned()),
            pass: Pass::Picture,
            captions: false,
            ..ComposeOptions::default()
        },
    )?;

    let mut frames = Vec::with_capacity(sample_count);
    let mut timestamps = Vec::with_capacity(sample_count);
    for i in 0..sample_count {
        let frac = i as f64 / (sample_count - 1) as f64;
        let ts = from_s + span * frac;
        let at = Time::from_seconds(ts).unwrap_or(Time::ZERO);
        let fr = comp.frame(at, scale);
        frames.push((fr.width as usize, fr.height as usize, fr.rgba));
        timestamps.push(ts);
    }

    let add_track = !seq.tracks.iter().any(|t| t.id.as_str() == spec.track_id);
    track_camera_frames(&frames, &timestamps, fps, spec, add_track)
}
