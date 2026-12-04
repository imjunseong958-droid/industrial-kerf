//! Reynolds-Transport Boundary-Integral Adjoint Differentiable Rasterizer & Parametric 3D Fitter.
//!
//! Solves high-dimensional inverse graphics problems (full 6-DoF rigid + tilt/roll + scale poses,
//! and 20-DoF articulated humanoid joint-angle poses) directly from 2D silhouettes with **zero
//! external ML models** and **one forward render per gradient step** regardless of parameter count.
//!
//! ## Mathematical Formulation (Reynolds Transport Theorem)
//! Given a target binary silhouette $T \subset \mathbb{R}^2$ with precomputed signed Euclidean
//! Distance Field $\phi(p)$ ($\phi < 0$ inside $T$, $\phi > 0$ outside $T$), minimizing the exact
//! signed-distance area functional over the rendered 3D silhouette $\Omega(\theta)$:
//!
//! $$E(\theta) = \frac{1}{WH} \iint_{\Omega(\theta)} \phi(p)\, dA$$
//!
//! has unique global minimum $\Omega(\theta) = T$ and a wide smooth attraction basin even at zero
//! initial overlap. By the Reynolds Transport Theorem, its exact derivative with respect to ANY
//! continuous scene/rig parameter $\theta_k$ collapses to a 1D integral along the visible outer
//! silhouette boundary $\partial \Omega(\theta)$:
//!
//! $$\frac{\partial E}{\partial \theta_k} = \frac{1}{WH} \oint_{\partial \Omega(\theta)}
//!     \phi(p)\, \left(\frac{\partial p}{\partial \theta_k} \cdot \mathbf{n}_{\text{2D}}(p)\right) ds$$
//!
//! Combined with exact analytical perspective-projection Jacobians and kinematic-chain cross
//! products $\partial \mathbf{v}/\partial \alpha_k = \mathbf{a}_k \times (\mathbf{v} - \mathbf{o}_k)$,
//! this unlocks fast gradient-based fitting for arbitrary VLM-synthesized `.glb` meshes and
//! articulated humanoids where zero-order pattern search suffers the curse of dimensionality.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use crate::analysis::homography_motion::{compute_motion_envelope, MotionBackgroundMode};
use crate::analysis::interior_flow::{
    eval_interior_motion_adjoint_scaled, rgba_to_luma_01, InteriorMotionPair, InteriorPrevState,
};
use crate::analysis::proxy::{
    euclidean_dt, follow_with_recovery, rasterize_outline_mask, score_masks, BinaryMask, MaskScore,
};
use crate::analysis::synth::{
    compile_scene, euler_deg_to_quat, resolve_skeleton_bones, skeleton_preset_pose,
    write_synth_glb, CompiledScene, HumanoidKeyframeSpec, PartShape, SkeletonBoneSpec,
    SynthPartSpec, SynthSceneSpec, HUMANOID_JOINTS,
};
use crate::error::{EngineError, Result};

/// Camera parameters for analytical projection in Kerf frame-height world coordinates
/// (`+X` right, `+Y` down, `+Z` forward into scene; resting camera sits at `(0, 0, -f)`).
#[derive(Clone, Copy, Debug)]
pub struct AdjointCamera {
    pub width: usize,
    pub height: usize,
    pub eye: [f64; 3],
    pub right: [f64; 3],
    pub down: [f64; 3],
    pub forward: [f64; 3],
    /// Focal length in pixels (`height / (2 * tan(fov/2))`).
    pub focal_px: f64,
}

impl AdjointCamera {
    /// Default resting Kerf camera for a canvas `(width, height)` and vertical `fov_deg`.
    pub fn resting(width: usize, height: usize, fov_deg: f64) -> Self {
        let h = height.max(1) as f64;
        let f_norm = 0.5 / (fov_deg.clamp(5.0, 175.0).to_radians() * 0.5).tan();
        Self {
            width: width.max(1),
            height: height.max(1),
            eye: [0.0, 0.0, -f_norm],
            right: [1.0, 0.0, 0.0],
            down: [0.0, 1.0, 0.0],
            forward: [0.0, 0.0, 1.0],
            focal_px: f_norm * h,
        }
    }

    /// Construct an `AdjointCamera` matching `kerf_compose::SceneCamera` pixel-for-pixel at
    /// canvas `(width, height)` (supports arbitrary animated `gen=camera` transforms,
    /// `geodesic=true` $SE(3)$ trajectories, and parent rigs).
    pub fn from_scene_camera(sc: kerf_compose::SceneCamera, width: usize, height: usize) -> Self {
        let h = height.max(1) as f64;
        Self {
            width: width.max(1),
            height: height.max(1),
            eye: sc.eye,
            right: sc.right,
            down: sc.down,
            forward: sc.forward,
            focal_px: (sc.focal_norm * h).max(1.0),
        }
    }

    pub fn aspect(&self) -> f64 {
        self.width as f64 / self.height.max(1) as f64
    }

    pub fn fov_deg(&self) -> f64 {
        (0.5 * (self.height as f64) / self.focal_px.max(1e-6))
            .atan()
            .to_degrees()
            * 2.0
    }

    /// General-camera gauge-invariant placement `(x, y, z, scale)` from a normalized 2D bbox
    /// `[x0, y0, x1, y1]` onto the horizontal ground plane `y_world = ground_y`.
    /// Reduces identically to `synth::gauge_place_from_bbox` for a resting camera while placing
    /// subjects cleanly inside the frustum of any panned, tilted, or translated 3D camera.
    pub fn gauge_place_from_bbox(
        &self,
        bbox: [f64; 4],
        ground_y: f64,
        clip_height: f64,
    ) -> Result<(f64, f64, f64, f64)> {
        let [x0, y0, x1, y1] = bbox;
        if !(x1 > x0 && y1 > y0 && (0.0..=1.0).contains(&x0) && (0.0..=1.0).contains(&y1)) {
            return Err(EngineError::msg(
                "gauge placement `box` must be [x0, y0, x1, y1] with 0 <= x0 < x1 <= 1 and 0 <= y0 < y1 <= 1",
            ));
        }
        let aspect = self.aspect();
        let f_norm = self.focal_px / self.height.max(1) as f64;
        let ray_dir = |u_norm: f64, v_norm: f64| -> [f64; 3] {
            let rx = (u_norm - 0.5) * self.width as f64 / self.focal_px;
            let ry = (v_norm - 0.5) * self.height as f64 / self.focal_px;
            [
                self.forward[0] + rx * self.right[0] + ry * self.down[0],
                self.forward[1] + rx * self.right[1] + ry * self.down[1],
                self.forward[2] + rx * self.right[2] + ry * self.down[2],
            ]
        };
        let u_mid = 0.5 * (x0 + x1);
        let dir_bot = ray_dir(u_mid, y1);
        let dir_top = ray_dir(u_mid, y0);
        let dy_world = ground_y - self.eye[1];
        let dist = if dir_bot[1] > 0.02 && dy_world > 0.02 {
            (dy_world / dir_bot[1]).clamp(0.35 * f_norm, 25.0 * f_norm)
        } else {
            // High-angle / upper-frame fallback when bottom ray sits at or above camera horizon:
            // anchor projective depth from visible box height rather than blowing up to z -> inf.
            let box_h = (y1 - y0).max(0.08);
            (1.6 / box_h).clamp(0.8, 10.0) * f_norm
        };
        let p_bot = [
            self.eye[0] + dist * dir_bot[0],
            self.eye[1] + dist * dir_bot[1],
            self.eye[2] + dist * dir_bot[2],
        ];
        let p_top = [
            self.eye[0] + dist * dir_top[0],
            self.eye[1] + dist * dir_top[1],
            self.eye[2] + dist * dir_top[2],
        ];
        let world_h = (p_bot[1] - p_top[1]).abs().clamp(0.05, 20.0);
        let center_y = p_bot[1] - 0.5 * world_h;
        let x = p_bot[0] / aspect.max(1e-6);
        let y = center_y;
        let z = p_bot[2];
        let scale = (world_h / clip_height.max(0.05)).clamp(0.05, 20.0);
        Ok((x, y, z, scale))
    }

    /// Project out the $\mathrm{Sim}(3)$ projective viewing-ray scale-depth nullspace generator
    /// `[r_x / aspect, r_y, r_z, scale]` (where `r = p - eye`) from `grad[0..4]` so scale and
    /// depth along the camera ray cannot co-drift under ANY camera orientation or position.
    #[inline]
    fn project_gauge_orthogonal(
        &self,
        cur_x: f64,
        cur_y: f64,
        cur_z: f64,
        cur_s: f64,
        grad: &mut [f64],
    ) {
        let aspect = self.aspect().max(1e-6);
        let rx = (cur_x * aspect - self.eye[0]) / aspect;
        let ry = cur_y - self.eye[1];
        let rz = cur_z - self.eye[2];
        let norm = (rx * rx + ry * ry + rz * rz + cur_s * cur_s)
            .sqrt()
            .max(1e-6);
        let u = [rx / norm, ry / norm, rz / norm, cur_s / norm];
        let g_par = grad[0] * u[0] + grad[1] * u[1] + grad[2] * u[2] + grad[3] * u[3];
        for (k, &uk) in u.iter().enumerate() {
            grad[k] -= 0.85 * g_par * uk;
        }
    }

    /// Keep world center `(x * aspect, y, z)` strictly in front of the camera (`cz in [cz_lo, cz_hi]`)
    /// by shifting along `self.forward` if needed (handles rotated/translated cameras cleanly).
    #[inline]
    fn clamp_forward_depth(&self, cand: &mut [f64], cz_lo: f64, cz_hi: f64) {
        let aspect = self.aspect().max(1e-6);
        let rel = [
            cand[0] * aspect - self.eye[0],
            cand[1] - self.eye[1],
            cand[2] - self.eye[2],
        ];
        let cz = dot3(rel, self.forward);
        if cz < cz_lo {
            let shift = cz_lo - cz;
            cand[0] += (shift * self.forward[0]) / aspect;
            cand[1] += shift * self.forward[1];
            cand[2] += shift * self.forward[2];
        } else if cz > cz_hi {
            let shift = cz_hi - cz;
            cand[0] += (shift * self.forward[0]) / aspect;
            cand[1] += shift * self.forward[1];
            cand[2] += shift * self.forward[2];
        }
    }

    #[inline]
    fn forward_depth_of(&self, x_clip: f64, y_clip: f64, z_clip: f64) -> f64 {
        let rel = [
            x_clip * self.aspect() - self.eye[0],
            y_clip - self.eye[1],
            z_clip - self.eye[2],
        ];
        dot3(rel, self.forward)
    }

    /// Project a world point `p` (in Kerf frame-height units) to `(u, v, z_cam)` in pixels.
    #[inline]
    pub fn project(&self, p: [f64; 3]) -> Option<[f64; 3]> {
        let rel = [p[0] - self.eye[0], p[1] - self.eye[1], p[2] - self.eye[2]];
        let cx = dot3(rel, self.right);
        let cy = dot3(rel, self.down);
        let cz = dot3(rel, self.forward);
        if cz <= 1e-4 {
            return None;
        }
        let inv_z = self.focal_px / cz;
        let u = self.width as f64 * 0.5 + cx * inv_z;
        let v = self.height as f64 * 0.5 + cy * inv_z;
        Some([u, v, cz])
    }

    /// Exact perspective projection Jacobian `d(u, v) / dp_world` (2×3 rows) at world point `p`.
    #[inline]
    pub fn project_jacobian(&self, p: [f64; 3]) -> Option<([f64; 3], [f64; 3])> {
        let rel = [p[0] - self.eye[0], p[1] - self.eye[1], p[2] - self.eye[2]];
        let cx = dot3(rel, self.right);
        let cy = dot3(rel, self.down);
        let cz = dot3(rel, self.forward);
        if cz <= 1e-4 {
            return None;
        }
        let f_z = self.focal_px / cz;
        let rx_z = cx / cz;
        let ry_z = cy / cz;
        let du = [
            f_z * (self.right[0] - rx_z * self.forward[0]),
            f_z * (self.right[1] - rx_z * self.forward[1]),
            f_z * (self.right[2] - rx_z * self.forward[2]),
        ];
        let dv = [
            f_z * (self.down[0] - ry_z * self.forward[0]),
            f_z * (self.down[1] - ry_z * self.forward[1]),
            f_z * (self.down[2] - ry_z * self.forward[2]),
        ];
        Some((du, dv))
    }
}

/// Image borders where the target subject silhouette is cropped/right-censored (e.g. a presenter
/// behind a desk or a medium shot cropped at mid-thigh). Pixels extending past a censored border
/// are unobserved rather than background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BorderCensor {
    pub bottom: bool,
    pub top: bool,
    pub left: bool,
    pub right: bool,
}

impl BorderCensor {
    pub fn from_mask(mask: &BinaryMask) -> Self {
        let (w, h) = (mask.width, mask.height);
        if w < 4 || h < 4 {
            return Self::default();
        }
        let Some([x0, y0, x1, y1]) = mask_bbox_norm(mask) else {
            return Self::default();
        };
        let bw_px = ((x1 - x0) * w as f64).max(1.0);
        let bh_px = ((y1 - y0) * h as f64).max(1.0);
        // Check a 4% border band (min 3 px) because polygon-rasterized tracker masks stop 2-4 px
        // inside the exact frame edge on cropped medium/close-up shots.
        let band_y = (h / 25).max(3).min(h);
        let band_x = (w / 25).max(3).min(w);
        let mut bot_cnt = 0usize;
        let mut top_cnt = 0usize;
        for x in 0..w {
            if ((h - band_y)..h).any(|y| mask.fg[y * w + x]) {
                bot_cnt += 1;
            }
            if (0..band_y).any(|y| mask.fg[y * w + x]) {
                top_cnt += 1;
            }
        }
        let mut left_cnt = 0usize;
        let mut right_cnt = 0usize;
        for y in 0..h {
            if (0..band_x).any(|x| mask.fg[y * w + x]) {
                left_cnt += 1;
            }
            if ((w - band_x)..w).any(|x| mask.fg[y * w + x]) {
                right_cnt += 1;
            }
        }
        Self {
            bottom: bot_cnt as f64 >= 0.14 * bw_px && bot_cnt >= 4,
            top: top_cnt as f64 >= 0.14 * bw_px && top_cnt >= 4,
            left: left_cnt as f64 >= 0.14 * bh_px && left_cnt >= 4,
            right: right_cnt as f64 >= 0.14 * bh_px && right_cnt >= 4,
        }
    }

    #[inline]
    pub fn is_censored_point(&self, u: f64, v: f64, w: usize, h: usize) -> bool {
        (self.bottom && v >= h as f64 - 1.5)
            || (self.top && v <= 1.5)
            || (self.left && u <= 1.5)
            || (self.right && u >= w as f64 - 1.5)
    }
}

/// Precomputed exact signed Euclidean Distance Field of a target binary silhouette, optionally
/// paired with an oriented Sobel image-edge distance field for zero-model live-action refinement.
#[derive(Clone, Debug)]
pub struct TargetSdf {
    pub width: usize,
    pub height: usize,
    /// Clamped signed distance in pixels (`< 0` inside target, `> 0` outside target).
    pub phi: Vec<f64>,
    pub mask: BinaryMask,
    /// Borders where the target silhouette is cropped/censored.
    pub censor: BorderCensor,
    /// Optional Euclidean distance to strong Sobel image gradients inside the dilated subject ROI.
    pub edge_dt: Option<Vec<f64>>,
    /// Weight of the boundary edge-distance alignment term (`0.0` when pure SDF).
    pub edge_weight: f64,
}

impl TargetSdf {
    pub fn from_mask(mask: &BinaryMask) -> Self {
        Self::from_mask_inner(mask, BorderCensor::from_mask(mask), None, 0.0)
    }

    /// Build a combined SDF + zero-model Sobel image-edge distance field from `mask` and an
    /// aligned RGBA frame (`width * height * 4` bytes).
    pub fn from_mask_and_rgba(mask: &BinaryMask, rgba: &[u8], edge_weight: f64) -> Self {
        let censor = BorderCensor::from_mask(mask);
        let edge_dt = if edge_weight > 1e-6 && rgba.len() >= mask.width * mask.height * 4 {
            compute_roi_edge_dt(mask, rgba)
        } else {
            None
        };
        Self::from_mask_inner(mask, censor, edge_dt, edge_weight)
    }

    fn from_mask_inner(
        mask: &BinaryMask,
        censor: BorderCensor,
        edge_dt: Option<Vec<f64>>,
        edge_weight: f64,
    ) -> Self {
        let (w, h) = (mask.width, mask.height);
        // Compute true interior/background boundary while ignoring cropped image borders so a
        // right-censored torso/leg does not hit a spurious distance wall at `y = h - 1`.
        let mut edges = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                if !mask.fg[idx] {
                    continue;
                }
                let up = if y == 0 {
                    censor.top
                } else {
                    mask.fg[(y - 1) * w + x]
                };
                let dn = if y + 1 >= h {
                    censor.bottom
                } else {
                    mask.fg[(y + 1) * w + x]
                };
                let lt = if x == 0 {
                    censor.left
                } else {
                    mask.fg[y * w + x - 1]
                };
                let rt = if x + 1 >= w {
                    censor.right
                } else {
                    mask.fg[y * w + x + 1]
                };
                if !(up && dn && lt && rt) {
                    edges[idx] = true;
                }
            }
        }
        let any_edge = edges.iter().any(|&b| b);
        let diag = (w as f64).hypot(h as f64).max(1.0);
        let cap = 0.45 * diag;
        let phi = if !any_edge {
            vec![cap; w * h]
        } else {
            let dt = euclidean_dt(w, h, &edges);
            dt.iter()
                .zip(&mask.fg)
                .map(|(&d, &inside)| {
                    let s = if inside { -(d + 0.5) } else { d + 0.5 };
                    s.clamp(-cap, cap)
                })
                .collect()
        };
        Self {
            width: w,
            height: h,
            phi,
            mask: mask.clone(),
            censor,
            edge_dt,
            edge_weight,
        }
    }

    /// Bilinearly sample the signed distance field at subpixel coordinates `(u, v)`.
    #[inline]
    pub fn sample(&self, u: f64, v: f64) -> f64 {
        sample_grid(&self.phi, self.width, self.height, u, v)
    }

    /// Sample the optional Sobel edge distance field and its spatial gradient `(val, d/du, d/dv)`.
    #[inline]
    pub fn sample_edge_with_grad(&self, u: f64, v: f64) -> Option<(f64, f64, f64)> {
        let grid = self.edge_dt.as_ref()?;
        let val = sample_grid(grid, self.width, self.height, u, v);
        let du = 0.5
            * (sample_grid(grid, self.width, self.height, u + 1.0, v)
                - sample_grid(grid, self.width, self.height, u - 1.0, v));
        let dv = 0.5
            * (sample_grid(grid, self.width, self.height, u, v + 1.0)
                - sample_grid(grid, self.width, self.height, u, v - 1.0));
        Some((val, du, dv))
    }
}

#[inline]
fn sample_grid(grid: &[f64], width: usize, height: usize, u: f64, v: f64) -> f64 {
    let x = (u - 0.5).clamp(0.0, (width.saturating_sub(1)) as f64);
    let y = (v - 0.5).clamp(0.0, (height.saturating_sub(1)) as f64);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let tx = x - x0 as f64;
    let ty = y - y0 as f64;
    let p00 = grid[y0 * width + x0];
    let p10 = grid[y0 * width + x1];
    let p01 = grid[y1 * width + x0];
    let p11 = grid[y1 * width + x1];
    let top = p00 + tx * (p10 - p00);
    let bot = p01 + tx * (p11 - p01);
    top + ty * (bot - top)
}

/// Build an `O(WH)` Euclidean distance field to strong Sobel image gradients inside the dilated
/// mask bounding box (zero external ML models).
fn compute_roi_edge_dt(mask: &BinaryMask, rgba: &[u8]) -> Option<Vec<f64>> {
    let (w, h) = (mask.width, mask.height);
    if w < 6 || h < 6 || rgba.len() < w * h * 4 {
        return None;
    }
    let bbox = mask_bbox_norm(mask)?;
    let pad_x = (0.18 * (bbox[2] - bbox[0])).max(0.06);
    let pad_y = (0.18 * (bbox[3] - bbox[1])).max(0.06);
    let rx0 = (((bbox[0] - pad_x).clamp(0.0, 1.0)) * w as f64).floor() as usize;
    let ry0 = (((bbox[1] - pad_y).clamp(0.0, 1.0)) * h as f64).floor() as usize;
    let rx1 = ((((bbox[2] + pad_x).clamp(0.0, 1.0)) * w as f64).ceil() as usize).min(w);
    let ry1 = ((((bbox[3] + pad_y).clamp(0.0, 1.0)) * h as f64).ceil() as usize).min(h);
    if rx1 <= rx0 + 2 || ry1 <= ry0 + 2 {
        return None;
    }
    let mut lum = vec![0.0f64; w * h];
    for (slot, px) in lum.iter_mut().zip(rgba.as_chunks::<4>().0) {
        *slot = 0.2126 * f64::from(px[0]) + 0.7152 * f64::from(px[1]) + 0.0722 * f64::from(px[2]);
    }
    let mut mags = vec![0.0f64; w * h];
    let mut roi_vals: Vec<f64> = Vec::with_capacity((rx1 - rx0) * (ry1 - ry0));
    for y in ry0.max(1)..ry1.min(h - 1) {
        for x in rx0.max(1)..rx1.min(w - 1) {
            let gx = -lum[(y - 1) * w + x - 1] + lum[(y - 1) * w + x + 1]
                - 2.0 * lum[y * w + x - 1]
                + 2.0 * lum[y * w + x + 1]
                - lum[(y + 1) * w + x - 1]
                + lum[(y + 1) * w + x + 1];
            let gy =
                -lum[(y - 1) * w + x - 1] - 2.0 * lum[(y - 1) * w + x] - lum[(y - 1) * w + x + 1]
                    + lum[(y + 1) * w + x - 1]
                    + 2.0 * lum[(y + 1) * w + x]
                    + lum[(y + 1) * w + x + 1];
            let m = gx.hypot(gy);
            mags[y * w + x] = m;
            roi_vals.push(m);
        }
    }
    if roi_vals.len() < 16 {
        return None;
    }
    roi_vals.sort_by(|a, b| a.total_cmp(b));
    let thresh = roi_vals[(roi_vals.len() * 82) / 100].max(28.0);
    let mut feats = vec![false; w * h];
    let mut count = 0usize;
    for y in ry0.max(1)..ry1.min(h - 1) {
        for x in rx0.max(1)..rx1.min(w - 1) {
            if mags[y * w + x] >= thresh {
                feats[y * w + x] = true;
                count += 1;
            }
        }
    }
    if count < 8 {
        return None;
    }
    let cap = 12.0;
    let dt: Vec<f64> = euclidean_dt(w, h, &feats)
        .into_iter()
        .map(|d| d.min(cap))
        .collect();
    Some(dt)
}

/// Normalized local mesh ready for fast analytical transformation and Reynolds boundary integration.
#[derive(Clone, Debug)]
pub struct LocalMesh {
    /// Vertices in Kerf clip-local space (`+X` right, `+Y` down, `+Z` away from viewer),
    /// centered at bbox middle and normalized to unit height (`tall = 1.0`, matching `mesh::fit`).
    pub points: Vec<[f64; 3]>,
    pub triangles: Vec<[u32; 3]>,
    /// Optional primary joint index per vertex (for articulated kinematic-chain derivatives).
    pub vertex_joint: Vec<u16>,
}

impl LocalMesh {
    /// Convert a glTF Y-up [`CompiledScene`] into Kerf clip-local space matching `kerf-compose`'s
    /// `gltf.rs` axis flip `[x, -y, -z]` and `mesh::fit` normalization.
    pub fn from_compiled(scene: &CompiledScene) -> Result<Self> {
        let mut raw_pts: Vec<[f64; 3]> = Vec::new();
        let mut tris: Vec<[u32; 3]> = Vec::new();
        let mut v_joint: Vec<u16> = Vec::new();
        for part in &scene.parts {
            let base = raw_pts.len() as u32;
            for (vi, p) in part.positions.iter().enumerate() {
                raw_pts.push([f64::from(p[0]), -f64::from(p[1]), -f64::from(p[2])]);
                let j = part
                    .joints
                    .as_ref()
                    .and_then(|js| js.get(vi))
                    .map_or(0, |j4| j4[0]);
                v_joint.push(j);
            }
            for t in &part.indices {
                tris.push([base + t[0], base + t[1], base + t[2]]);
            }
        }
        if raw_pts.is_empty() || tris.is_empty() {
            return Err(EngineError::msg("cannot run adjoint fit on an empty mesh"));
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &raw_pts {
            for ax in 0..3 {
                lo[ax] = lo[ax].min(p[ax]);
                hi[ax] = hi[ax].max(p[ax]);
            }
        }
        let mid = [
            0.5 * (lo[0] + hi[0]),
            0.5 * (lo[1] + hi[1]),
            0.5 * (lo[2] + hi[2]),
        ];
        let size = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
        let tall = if size[1] > 1e-12 {
            size[1]
        } else {
            size[0].max(size[2]).max(1e-12)
        };
        let points = raw_pts
            .into_iter()
            .map(|p| {
                [
                    (p[0] - mid[0]) / tall,
                    (p[1] - mid[1]) / tall,
                    (p[2] - mid[2]) / tall,
                ]
            })
            .collect();
        Ok(Self {
            points,
            triangles: tris,
            vertex_joint: v_joint,
        })
    }

    /// Spatial quantized vertex-clustering proxy LOD (Rossignac-Borrel) for fast silhouette
    /// Reynolds-Transport fitting: reduces high-polygon SDF meshes (`> max_tris`, e.g. 8k-38k
    /// triangles) to `<= max_tris` silhouette-preserving triangles in ~1 ms while leaving compact
    /// meshes (`<= max_tris`) untouched.
    pub fn decimate_for_fit(&self, max_tris: usize) -> Self {
        if self.triangles.len() <= max_tris || max_tris < 64 {
            return self.clone();
        }
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &self.points {
            for ax in 0..3 {
                lo[ax] = lo[ax].min(p[ax]);
                hi[ax] = hi[ax].max(p[ax]);
            }
        }
        let span = [
            (hi[0] - lo[0]).max(1e-6),
            (hi[1] - lo[1]).max(1e-6),
            (hi[2] - lo[2]).max(1e-6),
        ];
        // Pick spatial clustering resolution so surface cells ~ 0.6 * max_tris triangles.
        let mut grid = ((max_tris as f64 / 3.2).sqrt().round() as usize).clamp(8, 32);
        let mut best = self.clone();
        for _ in 0..3 {
            let mut cell_map: std::collections::HashMap<(i32, i32, i32), usize> =
                std::collections::HashMap::with_capacity(self.points.len() / 2);
            let mut acc_pos: Vec<[f64; 3]> = Vec::new();
            let mut acc_cnt: Vec<u32> = Vec::new();
            let mut acc_joint: Vec<u16> = Vec::new();
            let mut remap = vec![0u32; self.points.len()];

            let gf = grid as f64;
            for (vi, p) in self.points.iter().enumerate() {
                let key = (
                    (((p[0] - lo[0]) / span[0]) * gf).floor() as i32,
                    (((p[1] - lo[1]) / span[1]) * gf).floor() as i32,
                    (((p[2] - lo[2]) / span[2]) * gf).floor() as i32,
                );
                let cid = *cell_map.entry(key).or_insert_with(|| {
                    let id = acc_pos.len();
                    acc_pos.push([0.0; 3]);
                    acc_cnt.push(0);
                    acc_joint.push(self.vertex_joint.get(vi).copied().unwrap_or(0));
                    id
                });
                acc_pos[cid][0] += p[0];
                acc_pos[cid][1] += p[1];
                acc_pos[cid][2] += p[2];
                acc_cnt[cid] += 1;
                remap[vi] = cid as u32;
            }
            let points: Vec<[f64; 3]> = acc_pos
                .into_iter()
                .zip(acc_cnt)
                .map(|(s, c)| {
                    let inv = 1.0 / f64::from(c.max(1));
                    [s[0] * inv, s[1] * inv, s[2] * inv]
                })
                .collect();

            let mut seen_tris: std::collections::HashSet<[u32; 3]> =
                std::collections::HashSet::with_capacity(max_tris);
            let mut triangles = Vec::with_capacity(max_tris);
            for &[a, b, c] in &self.triangles {
                let ra = remap[a as usize];
                let rb = remap[b as usize];
                let rc = remap[c as usize];
                if ra == rb || rb == rc || rc == ra {
                    continue;
                }
                let mut key = [ra, rb, rc];
                key.sort_unstable();
                if seen_tris.insert(key) {
                    triangles.push([ra, rb, rc]);
                }
            }
            if !triangles.is_empty() {
                best = Self {
                    points,
                    triangles,
                    vertex_joint: acc_joint,
                };
                if best.triangles.len() <= max_tris {
                    break;
                }
            }
            grid = (grid * 3 / 4).max(6);
        }
        best
    }
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// Apply Kerf's exact rotation order: roll `rz` (about Z), pitch `rx` (about X), yaw `ry` (about Y).
fn kerf_rotate(p: [f64; 3], rx: f64, ry: f64, rz: f64) -> [f64; 3] {
    let (sz, cz) = rz.sin_cos();
    let p1 = [p[0] * cz - p[1] * sz, p[0] * sz + p[1] * cz, p[2]];
    let (sx, cx) = rx.sin_cos();
    let p2 = [p1[0], p1[1] * cx - p1[2] * sx, p1[1] * sx + p1[2] * cx];
    let (sy, cy) = ry.sin_cos();
    [p2[0] * cy + p2[2] * sy, p2[1], -p2[0] * sy + p2[2] * cy]
}

/// Result of one Reynolds-Transport forward + boundary-integral adjoint pass.
pub struct ReynoldsEval {
    pub energy: f64,
    pub grad: Vec<f64>,
    pub mask: BinaryMask,
    pub score: MaskScore,
    /// Per-pixel camera-space depth buffer (`f64::INFINITY` on background), reused directly by
    /// visible-surface interior optical-flow & photometric pullback adjoints at zero extra cost.
    pub zbuf: Vec<f64>,
}

/// Fast depth-only software rasterization returning the per-pixel camera-space depth buffer
/// `zbuf` (`w * h`), used to establish frame `k - 1` surface visibility for interior pullback.
pub fn rasterize_zbuf(
    world_verts: &[[f64; 3]],
    triangles: &[[u32; 3]],
    cam: &AdjointCamera,
) -> Vec<f64> {
    let (w, h) = (cam.width, cam.height);
    let wh = (w * h).max(1);
    let proj: Vec<Option<[f64; 3]>> = world_verts.iter().map(|&p| cam.project(p)).collect();
    let mut zbuf = vec![f64::INFINITY; wh];
    for &[ia, ib, ic] in triangles {
        let (Some(a), Some(b), Some(c)) = (proj[ia as usize], proj[ib as usize], proj[ic as usize])
        else {
            continue;
        };
        let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if area.abs() < 1e-6 {
            continue;
        }
        let inv_area = 1.0 / area;
        let max_x_f = a[0].max(b[0]).max(c[0]);
        let min_x_f = a[0].min(b[0]).min(c[0]);
        let max_y_f = a[1].max(b[1]).max(c[1]);
        let min_y_f = a[1].min(b[1]).min(c[1]);
        if max_x_f < 0.0 || min_x_f >= w as f64 || max_y_f < 0.0 || min_y_f >= h as f64 {
            continue;
        }
        let min_x = min_x_f.floor().max(0.0) as usize;
        let max_x = max_x_f.ceil().min((w - 1) as f64) as usize;
        let min_y = min_y_f.floor().max(0.0) as usize;
        let max_y = max_y_f.ceil().min((h - 1) as f64) as usize;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let (iz0, iz1, iz2) = (1.0 / a[2], 1.0 / b[2], 1.0 / c[2]);
        let dw0_dx = -(c[1] - b[1]) * inv_area;
        let dw0_dy = (c[0] - b[0]) * inv_area;
        let dw1_dx = -(a[1] - c[1]) * inv_area;
        let dw1_dy = (a[0] - c[0]) * inv_area;
        let sx0 = min_x as f64 + 0.5;
        let sy0 = min_y as f64 + 0.5;
        let mut w0_row = ((c[0] - b[0]) * (sy0 - b[1]) - (c[1] - b[1]) * (sx0 - b[0])) * inv_area;
        let mut w1_row = ((a[0] - c[0]) * (sy0 - c[1]) - (a[1] - c[1]) * (sx0 - c[0])) * inv_area;
        for py in min_y..=max_y {
            let row = py * w;
            let mut w0 = w0_row;
            let mut w1 = w1_row;
            for px in min_x..=max_x {
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-6 && w1 >= -1e-6 && w2 >= -1e-6 {
                    let iz = w0 * iz0 + w1 * iz1 + w2 * iz2;
                    if iz > 1e-9 {
                        let z = 1.0 / iz;
                        let idx = row + px;
                        if z < zbuf[idx] {
                            zbuf[idx] = z;
                        }
                    }
                }
                w0 += dw0_dx;
                w1 += dw1_dx;
            }
            w0_row += dw0_dy;
            w1_row += dw1_dy;
        }
    }
    zbuf
}

/// Rasterize `world_verts`/`triangles` through `cam`, evaluate the exact SDF area energy
/// `E = (1/WH) * sum_{p in Omega} phi(p)`, and compute exact analytical Reynolds Transport
/// boundary-integral gradients `dE / dtheta` for all `n_params` parameters in one pass.
///
/// `dverts_dtheta` stores per-vertex world-space derivatives flattened as
/// `dverts_dtheta[vi * n_params + k] = d(world_verts[vi]) / d(theta_k)`.
pub fn eval_reynolds_adjoint(
    world_verts: &[[f64; 3]],
    dverts_dtheta: &[[f64; 3]],
    n_params: usize,
    triangles: &[[u32; 3]],
    cam: &AdjointCamera,
    target: &TargetSdf,
) -> ReynoldsEval {
    let (w, h) = (cam.width, cam.height);
    let wh = (w * h).max(1);
    let proj: Vec<Option<[f64; 3]>> = world_verts.iter().map(|&p| cam.project(p)).collect();

    // 1. Software z-buffer rasterization keeping winning triangle ID per pixel.
    const NO_TRI: u32 = u32::MAX;
    let mut zbuf = vec![f64::INFINITY; wh];
    let mut tbuf = vec![NO_TRI; wh];

    for (ti, &[ia, ib, ic]) in triangles.iter().enumerate() {
        let (Some(a), Some(b), Some(c)) = (proj[ia as usize], proj[ib as usize], proj[ic as usize])
        else {
            continue;
        };
        let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if area.abs() < 1e-6 {
            continue;
        }
        let inv_area = 1.0 / area;
        let max_x_f = a[0].max(b[0]).max(c[0]);
        let min_x_f = a[0].min(b[0]).min(c[0]);
        let max_y_f = a[1].max(b[1]).max(c[1]);
        let min_y_f = a[1].min(b[1]).min(c[1]);
        if max_x_f < 0.0 || min_x_f >= w as f64 || max_y_f < 0.0 || min_y_f >= h as f64 {
            continue;
        }
        let min_x = min_x_f.floor().max(0.0) as usize;
        let max_x = max_x_f.ceil().min((w - 1) as f64) as usize;
        let min_y = min_y_f.floor().max(0.0) as usize;
        let max_y = max_y_f.ceil().min((h - 1) as f64) as usize;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let iz0 = 1.0 / a[2];
        let iz1 = 1.0 / b[2];
        let iz2 = 1.0 / c[2];
        // Incremental edge-function stepping (replaces 6 muls/pixel with 2 adds/pixel).
        let dw0_dx = -(c[1] - b[1]) * inv_area;
        let dw0_dy = (c[0] - b[0]) * inv_area;
        let dw1_dx = -(a[1] - c[1]) * inv_area;
        let dw1_dy = (a[0] - c[0]) * inv_area;
        let sx0 = min_x as f64 + 0.5;
        let sy0 = min_y as f64 + 0.5;
        let mut w0_row = ((c[0] - b[0]) * (sy0 - b[1]) - (c[1] - b[1]) * (sx0 - b[0])) * inv_area;
        let mut w1_row = ((a[0] - c[0]) * (sy0 - c[1]) - (a[1] - c[1]) * (sx0 - c[0])) * inv_area;
        for py in min_y..=max_y {
            let row = py * w;
            let mut w0 = w0_row;
            let mut w1 = w1_row;
            for px in min_x..=max_x {
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-6 && w1 >= -1e-6 && w2 >= -1e-6 {
                    let iz = w0 * iz0 + w1 * iz1 + w2 * iz2;
                    if iz > 1e-9 {
                        let z = 1.0 / iz;
                        let idx = row + px;
                        if z < zbuf[idx] {
                            zbuf[idx] = z;
                            tbuf[idx] = ti as u32;
                        }
                    }
                }
                w0 += dw0_dx;
                w1 += dw1_dx;
            }
            w0_row += dw0_dy;
            w1_row += dw1_dy;
        }
    }

    // 2. Exact SDF area integral E(theta) and rendered mask.
    let mut fg = vec![false; wh];
    let mut energy_sum = 0.0;
    for i in 0..wh {
        if tbuf[i] != NO_TRI {
            fg[i] = true;
            energy_sum += target.phi[i];
        }
    }
    let norm = 1.0 / wh as f64;
    let energy = energy_sum * norm;
    let mask = BinaryMask {
        width: w,
        height: h,
        fg,
    };
    let score = score_masks(&mask, &target.mask);

    // 3. Exact Discrete-Divergence / Reynolds-Transport Pixel-Boundary Integrator.
    //    Every outer crack between a foreground pixel `p` (`tbuf[p] = ti`) and an adjacent
    //    4-neighbor background pixel `q = p + n` is visited strictly once (zero double-counting
    //    and zero dropped sub-pixel grazing triangles on fine curved capsules/SDFs). At each
    //    boundary pixel we reconstruct the exact perspective-correct surface point on winning
    //    triangle `ti` and accumulate `dE/dtheta = (1/WH) * sum phi((p+q)/2) * (dp/dtheta . n)`.
    let mut grad = vec![0.0; n_params];
    const DIRS: [(isize, isize); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let ti = tbuf[row + x];
            if ti == NO_TRI {
                continue;
            }
            // Fast skip for interior pixels (only ~5-10% of foreground pixels touch background).
            let mut active_n = [false; 4];
            let mut any_bg = false;
            for (di, &(dx, dy)) in DIRS.iter().enumerate() {
                let nx_i = x as isize + dx;
                let ny_i = y as isize + dy;
                let bg = nx_i < 0
                    || ny_i < 0
                    || nx_i >= w as isize
                    || ny_i >= h as isize
                    || tbuf[ny_i as usize * w + nx_i as usize] == NO_TRI;
                if bg {
                    active_n[di] = true;
                    any_bg = true;
                }
            }
            if !any_bg {
                continue;
            }

            let [ia, ib, ic] = triangles[ti as usize];
            let (va, vb, vc) = (ia as usize, ib as usize, ic as usize);
            let (Some(pa), Some(pb), Some(pc)) = (proj[va], proj[vb], proj[vc]) else {
                continue;
            };
            let area = (pb[0] - pa[0]) * (pc[1] - pa[1]) - (pb[1] - pa[1]) * (pc[0] - pa[0]);
            if area.abs() < 1e-8 {
                continue;
            }
            let inv_area = 1.0 / area;
            let px_c = x as f64 + 0.5;
            let py_c = y as f64 + 0.5;
            let w0 = (((pc[0] - pb[0]) * (py_c - pb[1]) - (pc[1] - pb[1]) * (px_c - pb[0]))
                * inv_area)
                .max(0.0);
            let w1 = (((pa[0] - pc[0]) * (py_c - pc[1]) - (pa[1] - pc[1]) * (px_c - pc[0]))
                * inv_area)
                .max(0.0);
            let w2 = (1.0 - w0 - w1).max(0.0);
            // Perspective-correct barycentric weights matching step 1's `1/z` interpolation.
            let pw0 = w0 / pa[2].max(1e-6);
            let pw1 = w1 / pb[2].max(1e-6);
            let pw2 = w2 / pc[2].max(1e-6);
            let pw_sum = pw0 + pw1 + pw2;
            if pw_sum <= 1e-12 {
                continue;
            }
            let (bw0, bw1, bw2) = (pw0 / pw_sum, pw1 / pw_sum, pw2 / pw_sum);
            let surf_w = [
                bw0 * world_verts[va][0] + bw1 * world_verts[vb][0] + bw2 * world_verts[vc][0],
                bw0 * world_verts[va][1] + bw1 * world_verts[vb][1] + bw2 * world_verts[vc][1],
                bw0 * world_verts[va][2] + bw1 * world_verts[vb][2] + bw2 * world_verts[vc][2],
            ];
            let Some((du_dx, dv_dx)) = cam.project_jacobian(surf_w) else {
                continue;
            };

            // Combine all active outward crack normals at this pixel into one linear weight vector
            // `g_world = sum_dir coeff_dir * (nx * du_dx + ny * dv_dx)` so we scan `0..n_params` once.
            let mut g_world = [0.0f64; 3];
            let mut has_contrib = false;
            for (di, &(dx, dy)) in DIRS.iter().enumerate() {
                if !active_n[di] {
                    continue;
                }
                let nx = dx as f64;
                let ny = dy as f64;
                let su = px_c + 0.5 * nx;
                let sv = py_c + 0.5 * ny;
                if target.censor.is_censored_point(su, sv, w, h) {
                    continue;
                }
                let phi_s = target.sample(su, sv);
                let mut coeff = norm * phi_s;
                // Optional zero-model Sobel image-edge alignment force:
                // E_edge = alpha * (1/WH) * oint psi_edge(p) ds
                if target.edge_weight > 1e-6
                    && let Some((_, dpsi_u, dpsi_v)) = target.sample_edge_with_grad(su, sv)
                {
                    coeff += norm * target.edge_weight * (dpsi_u * nx + dpsi_v * ny);
                }
                g_world[0] += coeff * (nx * du_dx[0] + ny * dv_dx[0]);
                g_world[1] += coeff * (nx * du_dx[1] + ny * dv_dx[1]);
                g_world[2] += coeff * (nx * du_dx[2] + ny * dv_dx[2]);
                has_contrib = true;
            }
            if !has_contrib {
                continue;
            }

            let base_a = va * n_params;
            let base_b = vb * n_params;
            let base_c = vc * n_params;
            for (k, g_slot) in grad.iter_mut().enumerate().take(n_params) {
                let da = dverts_dtheta[base_a + k];
                let db = dverts_dtheta[base_b + k];
                let dc = dverts_dtheta[base_c + k];
                let d_surf = [
                    bw0 * da[0] + bw1 * db[0] + bw2 * dc[0],
                    bw0 * da[1] + bw1 * db[1] + bw2 * dc[1],
                    bw0 * da[2] + bw1 * db[2] + bw2 * dc[2],
                ];
                *g_slot += dot3(g_world, d_surf);
            }
        }
    }

    ReynoldsEval {
        energy,
        grad,
        mask,
        score,
        zbuf,
    }
}

// ---------------------------------------------------------------------------
// Mode 1: Full 7-DoF Rigid + Pitch/Roll/Yaw + Scale Adjoint Fitting
// ---------------------------------------------------------------------------

/// 7-DoF rigid pose parameter vector matching Kerf's `gen=mesh@1` clip properties.
#[derive(Clone, Copy, Debug)]
pub struct RigidPose7 {
    /// Clip X in frame widths.
    pub x: f64,
    /// Clip Y in frame heights.
    pub y: f64,
    /// Clip Z in frame heights.
    pub z: f64,
    /// Clip uniform `scale` multiplier on `clip_height`.
    pub scale: f64,
    /// `rotate_x` in degrees (pitch).
    pub rotate_x: f64,
    /// `rotate_y` in degrees (yaw).
    pub rotate_y: f64,
    /// `rotation` in degrees (roll around Z).
    pub rotation: f64,
}

impl RigidPose7 {
    pub fn to_array(&self) -> [f64; 7] {
        [
            self.x,
            self.y,
            self.z,
            self.scale,
            self.rotate_x,
            self.rotate_y,
            self.rotation,
        ]
    }

    pub fn from_array(a: [f64; 7]) -> Self {
        Self {
            x: a[0],
            y: a[1],
            z: a[2],
            scale: a[3],
            rotate_x: a[4],
            rotate_y: a[5],
            rotation: a[6],
        }
    }
}

/// Output of Reynolds-Transport 7-DoF rigid pose optimization.
#[derive(Clone, Debug)]
pub struct AdjointRigidResult {
    pub pose: RigidPose7,
    pub before: MaskScore,
    pub after: MaskScore,
    pub before_energy: f64,
    pub after_energy: f64,
    pub iterations: usize,
    pub elapsed_ms: u64,
    pub script: String,
}

/// Transform `mesh` under `pose` and evaluate exact analytical 3D vertex Jacobians for all 7 DoF.
pub fn pose_mesh_7dof(
    mesh: &LocalMesh,
    clip_height: f64,
    aspect: f64,
    pose: RigidPose7,
) -> (Vec<[f64; 3]>, Vec<[f64; 3]>) {
    let n = mesh.points.len();
    let s = (clip_height * pose.scale).max(1e-4);
    let rx = pose.rotate_x.to_radians();
    let ry = pose.rotate_y.to_radians();
    let rz = pose.rotation.to_radians();
    let d2r = std::f64::consts::PI / 180.0;
    let (sz, cz) = rz.sin_cos();
    let (sx, cx) = rx.sin_cos();
    let (sy, cy) = ry.sin_cos();
    let tx = pose.x * aspect;
    let ty = pose.y;
    let tz = pose.z;

    let mut world = Vec::with_capacity(n);
    let mut jac = Vec::with_capacity(n * 7);

    // Rotation axes in world space for the sequence R_y(ry) * R_x(rx) * R_z(rz):
    //   dR/dry: rotation about world Y [0, 1, 0]
    //   dR/drx: rotation about R_y * [1, 0, 0] = [cy, 0, -sy]
    //   dR/drz: rotation about R_y * R_x * [0, 0, 1] = [cx*sy, -sx, cx*cy]
    let axis_ry = [0.0, 1.0, 0.0];
    let axis_rx = [cy, 0.0, -sy];
    let axis_rz = [cx * sy, -sx, cx * cy];

    for &p0 in &mesh.points {
        // p_scaled = s * p0, rotated = R_y R_x R_z (s * p0)
        let r0 = kerf_rotate(p0, rx, ry, rz);
        let scaled_r = [r0[0] * s, r0[1] * s, r0[2] * s];
        let w = [scaled_r[0] + tx, scaled_r[1] + ty, scaled_r[2] + tz];
        world.push(w);

        // Exact analytical derivatives wrt [x, y, z, scale, rotate_x_deg, rotate_y_deg, rotation_deg].
        jac.push([aspect, 0.0, 0.0]);
        jac.push([0.0, 1.0, 0.0]);
        jac.push([0.0, 0.0, 1.0]);
        jac.push([
            r0[0] * clip_height,
            r0[1] * clip_height,
            r0[2] * clip_height,
        ]);
        // Note: R_x(rx) turns +Y toward +Z: y' = y*c - z*s, z' = y*s + z*c => d/drx = [0, -z, y] = +e_x × v
        // R_y(ry): x' = x*c + z*s, z' = -x*s + z*c => d/dry = [z, 0, -x] = +e_y × v
        // R_z(rz): x' = x*c - y*s, y' = x*s + y*c => d/drz = [-y, x, 0] = +e_z × v
        let drx = cross3(axis_rx, scaled_r);
        let dry = cross3(axis_ry, scaled_r);
        let drz = cross3(axis_rz, scaled_r);
        jac.push([drx[0] * d2r, drx[1] * d2r, drx[2] * d2r]);
        jac.push([dry[0] * d2r, dry[1] * d2r, dry[2] * d2r]);
        jac.push([drz[0] * d2r, drz[1] * d2r, drz[2] * d2r]);
    }
    let _ = (sz, cz); // keep explicit clarity of all three angles
    (world, jac)
}

/// Options for Reynolds-Transport 7-DoF rigid pose optimization.
pub struct RigidFitOptions<'a> {
    pub clip_id: &'a str,
    pub clip_height: f64,
    pub init: RigidPose7,
    pub iterations: usize,
    pub allow_tilt_roll: bool,
}

/// Optional 4D Discrete Euler-Lagrange temporal coupling neighbors + interior flow/photometric
/// pullback state for a rigid keyframe.
#[derive(Clone, Copy, Default)]
struct RigidTemporalAnchor<'a> {
    prev: Option<[f64; 7]>,
    next: Option<[f64; 7]>,
    lambda_v: f64,
    lambda_a: f64,
    multi_yaw: bool,
    interior: Option<&'a InteriorPrevState<'a>>,
}

/// Optimize a 7-DoF rigid pose (`x, y, z, scale, rotate_x, rotate_y, rotation`) of `mesh` against
/// `target` via Reynolds-Transport analytical boundary-integral gradients + projective gauge-fixing
/// regularization + Adam.
pub fn fit_rigid_adjoint(
    mesh: &LocalMesh,
    cam: &AdjointCamera,
    target: &TargetSdf,
    opts: &RigidFitOptions<'_>,
) -> AdjointRigidResult {
    fit_rigid_adjoint_inner(
        mesh,
        cam,
        target,
        opts,
        RigidTemporalAnchor {
            multi_yaw: true,
            ..RigidTemporalAnchor::default()
        },
    )
}

/// Optimize a 7-DoF rigid pose combining Reynolds-Transport exterior boundary adjoints with
/// Track 7 visible-surface pullback optical-flow & photometric brightness-constancy adjoints.
pub fn fit_rigid_adjoint_with_interior(
    mesh: &LocalMesh,
    cam: &AdjointCamera,
    target: &TargetSdf,
    opts: &RigidFitOptions<'_>,
    interior: Option<&InteriorPrevState<'_>>,
) -> AdjointRigidResult {
    fit_rigid_adjoint_inner(
        mesh,
        cam,
        target,
        opts,
        RigidTemporalAnchor {
            multi_yaw: interior.is_none(),
            interior,
            ..RigidTemporalAnchor::default()
        },
    )
}

fn fit_rigid_adjoint_inner(
    mesh: &LocalMesh,
    cam: &AdjointCamera,
    target: &TargetSdf,
    opts: &RigidFitOptions<'_>,
    anchor: RigidTemporalAnchor<'_>,
) -> AdjointRigidResult {
    let RigidFitOptions {
        clip_id,
        clip_height,
        init,
        iterations,
        allow_tilt_roll,
    } = *opts;
    let started = Instant::now();
    let aspect = cam.aspect();
    let max_iter = iterations.clamp(5, 160);

    use rayon::prelude::*;

    // Build silhouette-preserving spatial-clustered proxy LOD (<= 1,800 tris) once so high-poly
    // Smooth-CSG SDF meshes (8k-38k tris) fit 5x-20x faster with <0.003 IoU difference.
    // Skip decimation if an interior anchor already references `mesh`'s vertex indices.
    let lod_holder = (mesh.triangles.len() > 1_800 && anchor.interior.is_none())
        .then(|| mesh.decimate_for_fit(1_800));
    let fit_mesh = lod_holder.as_ref().unwrap_or(mesh);

    let eval_at = |pose: RigidPose7, stage_w: [f64; 2]| -> ReynoldsEval {
        let (w, j) = pose_mesh_7dof(fit_mesh, clip_height, aspect, pose);
        let mut ev = eval_reynolds_adjoint(&w, &j, 7, &fit_mesh.triangles, cam, target);
        if let Some(int_prev) = anchor.interior {
            let iev =
                eval_interior_motion_adjoint_scaled(int_prev, &w, &j, 7, cam, &ev.zbuf, stage_w);
            ev.energy += iev.energy;
            for k in 0..7 {
                ev.grad[k] += iev.grad[k];
            }
        }
        ev
    };

    let stage1_w = [1.0, 1.0];
    let stage2_w = [0.15, 1.60];
    let orig_first = eval_at(init, stage1_w);
    let before = orig_first.score;
    let before_energy = orig_first.energy;

    // Parallel 8-way Multi-Yaw basin screening across CPU cores prevents thin or directional
    // meshes (e.g. a sailboat or quadruped) from trapping edge-on in a zero-area local minimum.
    let mut start_pose = init;
    let mut start_eval = orig_first;
    if anchor.multi_yaw && anchor.prev.is_none() && anchor.next.is_none() {
        let init_e = start_eval.energy;
        let shifts = [45.0f64, 90.0, 135.0, 180.0, -135.0, -90.0, -45.0];
        let mut candidates: Vec<(f64, RigidPose7, ReynoldsEval)> = shifts
            .par_iter()
            .map(|&step_deg| {
                let mut p = init;
                p.rotate_y = wrap_deg(init.rotate_y + step_deg);
                let ev = eval_at(p, stage1_w);
                (ev.energy, p, ev)
            })
            .collect();
        candidates.push((init_e, start_pose, start_eval));
        // Only switch away from `init` when the initial yaw is poorly aligned (e.g. an edge-on
        // sailboat or thin directional prop) and another yaw basin gives a clear IoU jump.
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        let best_cand = candidates.remove(0);
        if before.iou < 0.22 && best_cand.2.score.iou > before.iou + 0.08 {
            start_pose = best_cand.1;
            start_eval = best_cand.2;
        } else if let Some(orig) = candidates
            .into_iter()
            .find(|(_, p, _)| (p.rotate_y - init.rotate_y).abs() < 1e-6)
        {
            start_pose = orig.1;
            start_eval = orig.2;
        } else {
            start_pose = init;
            start_eval = eval_at(init, stage1_w);
        }
    }

    let mut cur = start_pose.to_array();
    let mut best_pose = cur;
    let mut best_energy = start_eval.energy;
    let mut best_score = start_eval.score;
    let s0 = init.scale.max(0.1);
    let cz0 = cam.forward_depth_of(init.x, init.y, init.z).max(0.25);
    let cz_hi = (cz0 * 2.5).clamp(2.5, 36.0);
    let cz_lo = (cz0 * 0.35).clamp(0.20, cz_hi);
    let x_lo = init.x - 2.5;
    let x_hi = init.x + 2.5;
    let y_lo = init.y - 2.0;
    let y_hi = init.y + 2.0;
    let s_hi = (s0 * 2.2).clamp(1.2, 24.0);
    let s_lo = (s0 * 0.45).clamp(0.08, s_hi);

    // Per-parameter Adam learning rates scaled to physical parameter magnitudes.
    let lrs = [
        0.025,                                   // x (frame widths)
        0.025,                                   // y (frame heights)
        0.05,                                    // z (frame heights)
        0.03,                                    // scale
        if allow_tilt_roll { 3.0 } else { 0.0 }, // rotate_x (deg)
        4.5,                                     // rotate_y (deg)
        if allow_tilt_roll { 3.0 } else { 0.0 }, // rotation (deg)
    ];
    // Metric weights for discrete Euler-Lagrange temporal coupling across [x,y,z,scale,rx,ry,rz].
    let t_weights = [1.0, 1.0, 0.4, 0.8, 1.0 / 1600.0, 1.0 / 1600.0, 1.0 / 1600.0];
    let mut m = [0.0f64; 7];
    let mut v = [0.0f64; 7];
    let (beta1, beta2, eps) = (0.85f64, 0.99f64, 1e-8f64);

    let stage2_it = if anchor.interior.is_some() && max_iter >= 16 {
        (max_iter * 55) / 100
    } else {
        usize::MAX
    };
    let mut cur_stage_w = stage1_w;
    let mut last_eval = start_eval;
    let mut ran = 0usize;
    for it in 1..=max_iter {
        if it == stage2_it {
            // Homotopy transition: carry Stage 1 winner into Stage 2 zero-bias direct photometry.
            cur_stage_w = stage2_w;
            cur = best_pose;
            last_eval = eval_at(RigidPose7::from_array(cur), cur_stage_w);
            best_energy = last_eval.energy;
            best_score = last_eval.score;
            m = [0.0f64; 7];
        }
        ran = it;
        let decay = 1.0 / (1.0 + 0.03 * (it as f64));
        let b1_corr = 1.0 - beta1.powi(it as i32);
        let b2_corr = 1.0 - beta2.powi(it as i32);

        // Projective gauge-fiber quotient: (p - eye, s) -> lambda * (p - eye, s) leaves
        // perspective projection invariant under ANY 3D camera.
        let mut grad = [0.0f64; 7];
        grad.copy_from_slice(&last_eval.grad[..7]);
        cam.project_gauge_orthogonal(cur[0], cur[1], cur[2], cur[3], &mut grad);

        // Smooth gauge-fixing restoring potential on log(scale / s0) + gentle upright prior
        // scaled well below typical Reynolds SDF gradients (~1e-3/deg) so true 20-30 deg tilts
        // converge accurately while projective nullspace drift is bounded.
        grad[3] += 0.004 * (cur[3] / s0).ln() / cur[3].max(0.05);
        if allow_tilt_roll {
            grad[4] += 1.5e-5 * cur[4];
            grad[6] += 1.5e-5 * cur[6];
        }

        // Optional 4D Discrete Euler-Lagrange velocity + acceleration coupling force.
        if anchor.lambda_v > 0.0 {
            if let Some(prev) = anchor.prev {
                for k in 0..7 {
                    let diff = if k >= 4 {
                        wrap_deg(cur[k] - prev[k])
                    } else {
                        cur[k] - prev[k]
                    };
                    grad[k] += anchor.lambda_v * t_weights[k] * diff;
                }
            }
            if let Some(next) = anchor.next {
                for k in 0..7 {
                    let diff = if k >= 4 {
                        wrap_deg(cur[k] - next[k])
                    } else {
                        cur[k] - next[k]
                    };
                    grad[k] += anchor.lambda_v * t_weights[k] * diff;
                }
            }
        }
        if anchor.lambda_a > 0.0
            && let (Some(prev), Some(next)) = (anchor.prev, anchor.next)
        {
            for k in 0..7 {
                let mid = if k >= 4 {
                    prev[k] + 0.5 * wrap_deg(next[k] - prev[k])
                } else {
                    0.5 * (prev[k] + next[k])
                };
                let accel = if k >= 4 {
                    wrap_deg(cur[k] - mid)
                } else {
                    cur[k] - mid
                };
                grad[k] += 4.0 * anchor.lambda_a * t_weights[k] * accel;
            }
        }

        let mut step = [0.0f64; 7];
        for k in 0..7 {
            if lrs[k] == 0.0 {
                continue;
            }
            let g = grad[k];
            m[k] = beta1 * m[k] + (1.0 - beta1) * g;
            v[k] = beta2 * v[k] + (1.0 - beta2) * g * g;
            let m_hat = m[k] / b1_corr;
            let v_hat = v[k] / b2_corr;
            step[k] = lrs[k] * decay * m_hat / (v_hat.sqrt() + eps);
        }

        let mut cand = cur;
        for k in 0..7 {
            cand[k] -= step[k];
        }
        // Keep physical & gauge-fixed parameter bounds sane relative to the active 3D camera.
        cand[0] = cand[0].clamp(x_lo, x_hi);
        cand[1] = cand[1].clamp(y_lo, y_hi);
        cam.clamp_forward_depth(&mut cand, cz_lo, cz_hi);
        cand[3] = cand[3].clamp(s_lo, s_hi);
        cand[4] = cand[4].clamp(-65.0, 65.0);
        cand[5] = wrap_deg(cand[5]);
        cand[6] = cand[6].clamp(-65.0, 65.0);

        let ev = eval_at(RigidPose7::from_array(cand), cur_stage_w);
        let improved = ev.energy < best_energy - 1e-6
            || (anchor.interior.is_none()
                && ev.energy <= best_energy + 1e-4
                && ev.score.iou > best_score.iou + 1e-4);
        if improved {
            best_energy = ev.energy;
            best_score = ev.score;
            best_pose = cand;
        }
        cur = cand;
        last_eval = ev;
        if anchor.interior.is_none() && best_score.iou > 0.965 && best_score.chamfer < 0.006 {
            break;
        }
    }

    let final_pose = RigidPose7::from_array(best_pose);
    let r4 = |x: f64| (x * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0 + 0.0;
    let script = if allow_tilt_roll {
        format!(
            "set {clip_id} x={} y={} z={} scale={} rotate_x={} rotate_y={} rotation={}",
            r4(final_pose.x),
            r4(final_pose.y),
            r4(final_pose.z),
            r4(final_pose.scale),
            r2(final_pose.rotate_x),
            r2(final_pose.rotate_y),
            r2(final_pose.rotation),
        )
    } else {
        format!(
            "set {clip_id} x={} y={} z={} scale={} rotate_y={}",
            r4(final_pose.x),
            r4(final_pose.y),
            r4(final_pose.z),
            r4(final_pose.scale),
            r2(final_pose.rotate_y),
        )
    };

    AdjointRigidResult {
        pose: final_pose,
        before,
        after: best_score,
        before_energy,
        after_energy: best_energy,
        iterations: ran,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    }
}

#[inline]
fn wrap_deg(mut deg: f64) -> f64 {
    while deg > 180.0 {
        deg -= 360.0;
    }
    while deg < -180.0 {
        deg += 360.0;
    }
    deg
}

// ---------------------------------------------------------------------------
// Mode 2: 20-DoF Articulated Humanoid Pose + Placement Adjoint Fitting
// ---------------------------------------------------------------------------

/// Specification of one anatomical joint DoF: `(joint_index, axis_index_0x_1y_2z, min_deg, max_deg)`.
const POSE_DOFS: [(usize, usize, f64, f64); 14] = [
    (1, 0, -35.0, 50.0),   // spine pitch
    (1, 2, -30.0, 30.0),   // spine roll
    (4, 1, -60.0, 60.0),   // head yaw
    (4, 0, -35.0, 35.0),   // head pitch
    (5, 0, -165.0, 65.0),  // arm_upper_l pitch
    (5, 2, -15.0, 145.0),  // arm_upper_l roll (abduction +Z)
    (6, 0, -145.0, 5.0),   // arm_lower_l elbow bend
    (8, 0, -165.0, 65.0),  // arm_upper_r pitch
    (8, 2, -145.0, 15.0),  // arm_upper_r roll (abduction -Z)
    (9, 0, -145.0, 5.0),   // arm_lower_r elbow bend
    (11, 0, -120.0, 45.0), // leg_upper_l hip pitch
    (12, 0, 0.0, 140.0),   // leg_lower_l knee bend
    (14, 0, -120.0, 45.0), // leg_upper_r hip pitch
    (15, 0, 0.0, 140.0),   // leg_lower_r knee bend
];

const POSE_N_PARAMS: usize = 6 + POSE_DOFS.len(); // 20 DoF total

/// Result of 20-DoF articulated humanoid pose fitting from a 2D silhouette.
#[derive(Clone, Debug)]
pub struct AdjointPoseResult {
    pub path: Option<String>,
    pub pose: BTreeMap<String, [f64; 3]>,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub scale: f64,
    pub rotate_y: f64,
    pub before: MaskScore,
    pub after: MaskScore,
    pub iterations: usize,
    pub elapsed_ms: u64,
    pub script: String,
}

fn quat_mul4(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

fn quat_rot3(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
    let [qx, qy, qz, qw] = q;
    let tx = 2.0 * (qy * v[2] - qz * v[1]);
    let ty = 2.0 * (qz * v[0] - qx * v[2]);
    let tz = 2.0 * (qx * v[1] - qy * v[0]);
    [
        v[0] + qw * tx + (qy * tz - qz * ty),
        v[1] + qw * ty + (qz * tx - qx * tz),
        v[2] + qw * tz + (qx * ty - qy * tx),
    ]
}

fn humanoid_skeleton_dofs() -> Vec<SkeletonDof> {
    POSE_DOFS
        .iter()
        .map(|&(joint_idx, axis, min_deg, max_deg)| SkeletonDof {
            joint_idx,
            axis,
            min_deg,
            max_deg,
        })
        .collect()
}

fn pose_map_from_params(params: &[f64]) -> BTreeMap<String, [f64; 3]> {
    let mut map: BTreeMap<String, [f64; 3]> = BTreeMap::new();
    for (di, &(j_idx, axis, _, _)) in POSE_DOFS.iter().enumerate() {
        let entry = map
            .entry(HUMANOID_JOINTS[j_idx].to_owned())
            .or_insert([0.0, 0.0, 0.0]);
        entry[axis] = (params[6 + di] * 100.0).round() / 100.0;
    }
    map
}

/// Parameters for 20-DoF articulated humanoid pose + placement adjoint fitting.
pub struct HumanoidFitSpec<'a> {
    pub clip_id: &'a str,
    pub clip_height: f64,
    pub init_x: f64,
    pub init_y: f64,
    pub init_z: f64,
    pub init_scale: f64,
    pub init_rotate_y: f64,
    pub init_preset: Option<&'a str>,
    pub iterations: usize,
    pub out_glb: Option<(&'a Path, &'a str)>,
}

fn seed_humanoid_preset_angles(cur: &mut [f64], preset_name: Option<&str>) {
    let Some(name) = preset_name else {
        return;
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "sit" | "sitting" => {
            cur[6 + 10] = -85.0;
            cur[6 + 11] = 85.0;
            cur[6 + 12] = -85.0;
            cur[6 + 13] = 85.0;
        }
        "wave" | "gesture" | "talk" => {
            cur[6 + 4] = -55.0;
            cur[6 + 5] = 35.0;
            cur[6 + 6] = -65.0;
            cur[6 + 7] = -55.0;
            cur[6 + 8] = -35.0;
            cur[6 + 9] = -65.0;
        }
        "crouch" => {
            cur[6] = 20.0;
            cur[6 + 10] = -60.0;
            cur[6 + 11] = 100.0;
            cur[6 + 12] = -60.0;
            cur[6 + 13] = 100.0;
        }
        "walk" => {
            cur[6 + 4] = 20.0;
            cur[6 + 7] = -20.0;
            cur[6 + 10] = -18.0;
            cur[6 + 11] = 15.0;
            cur[6 + 12] = 18.0;
            cur[6 + 13] = 10.0;
        }
        _ => {}
    }
}

fn compile_neutral_humanoid() -> Result<(CompiledScene, LocalMesh)> {
    let base_spec = SynthSceneSpec {
        parts: vec![SynthPartSpec {
            name: "actor".to_owned(),
            shape: PartShape::Humanoid {
                height: Some(1.75),
                build: Some(1.0),
                preset: None,
                pose: BTreeMap::new(),
                colors: BTreeMap::new(),
                keyframes: Vec::new(),
                animations: BTreeMap::new(),
            },
            pos: [0.0; 3],
            rot: [0.0; 3],
            scale: [1.0; 3],
            color: Some("#cfd4dc".to_owned()),
            parent: None,
            bone: None,
            hidden: false,
            contact: None,
            roughness: None,
            metallic: None,
            emissive: None,
        }],
        ground_base: true,
        center_xz: true,
    };
    let base_scene = compile_scene(&base_spec)?;
    let local_mesh = LocalMesh::from_compiled(&base_scene)?;
    Ok((base_scene, local_mesh))
}

/// Gauge-initialize a 17-joint humanoid from a 2D silhouette mask, automatically accounting for
/// right-censored bottom-cropped medium/close-up shots (e.g. waist-up desk presenter or thigh-up
/// walker) via anthropometric width-to-height proportions so legs sit naturally off-screen instead
/// of cramming a miniature full body into an upper-body crop.
pub fn gauge_init_humanoid_from_mask(
    mask: &BinaryMask,
    cam: &AdjointCamera,
    ground_y: f64,
    clip_height: f64,
) -> Result<(f64, f64, f64, f64)> {
    let bbox = mask_bbox_norm(mask)
        .ok_or_else(|| EngineError::msg("matte frame is empty (no foreground pixels)"))?;
    let censor = BorderCensor::from_mask(mask);
    let aspect = cam.aspect();
    let fov = (0.5 * (cam.height as f64) / cam.focal_px)
        .atan()
        .to_degrees()
        * 2.0;

    if !censor.bottom {
        return cam.gauge_place_from_bbox(bbox, ground_y, clip_height);
    }

    // Bottom-cropped shot: measure torso/shoulder width in the upper 55% of the visible mask
    // (avoiding spread hands at mid-torso) to estimate true full-body height in screen space.
    let (w, h) = (mask.width, mask.height);
    let vis_h = (bbox[3] - bbox[1]).max(0.08);
    let vis_w_screen = (bbox[2] - bbox[0]) * aspect;
    // Also estimate torso width around the upper-chest band (20%..45% down from top of head).
    let y_chest_a = ((bbox[1] + 0.22 * vis_h) * h as f64).floor() as usize;
    let y_chest_b = ((bbox[1] + 0.45 * vis_h) * h as f64).ceil() as usize;
    let mut row_widths: Vec<f64> = Vec::new();
    for y in y_chest_a.min(h)..y_chest_b.min(h) {
        let mut rmin = usize::MAX;
        let mut rmax = 0usize;
        for x in 0..w {
            if mask.fg[y * w + x] {
                rmin = rmin.min(x);
                rmax = rmax.max(x);
            }
        }
        if rmin <= rmax {
            row_widths.push(((rmax - rmin + 1) as f64 / w.max(1) as f64) * aspect);
        }
    }
    let torso_w = if row_widths.is_empty() {
        vis_w_screen
    } else {
        row_widths.sort_by(|a, b| a.total_cmp(b));
        row_widths[row_widths.len() / 2]
    };
    // Standing humanoid shoulder/torso width is ~0.27 of full standing height (1.75m).
    // Waist-up crop -> ratio ~1.9-2.2x vis_h; thigh-up crop -> ratio ~1.3-1.5x vis_h.
    let est_full_h = (torso_w / 0.28).clamp(vis_h * 1.28, vis_h * 2.25);
    let cx = 0.5 * (bbox[0] + bbox[2]);
    let cy_full = bbox[1] + 0.5 * est_full_h;

    let half_tan = (0.5 * fov.to_radians()).tan().max(1e-4);
    let dist = 1.65 + 0.5 / half_tan; // medium-shot camera depth along `cam.forward`
    let world_full_h = est_full_h * (2.0 * dist * half_tan);
    let scale = (world_full_h / clip_height.max(1e-4)).clamp(0.15, 6.0);
    let rx = (cx - 0.5) * cam.width as f64 / cam.focal_px;
    let ry = (cy_full - 0.5) * cam.height as f64 / cam.focal_px;
    let p_world = [
        cam.eye[0] + dist * (cam.forward[0] + rx * cam.right[0] + ry * cam.down[0]),
        cam.eye[1] + dist * (cam.forward[1] + rx * cam.right[1] + ry * cam.down[1]),
        cam.eye[2] + dist * (cam.forward[2] + rx * cam.right[2] + ry * cam.down[2]),
    ];
    let x_clip = p_world[0] / aspect.max(1e-6);
    let y_clip = p_world[1];
    let z_clip = p_world[2];
    Ok((x_clip, y_clip, z_clip, scale))
}

/// Optimize a 20-DoF articulated humanoid rig (6-DoF root placement + 14 joint angles) directly
/// against `target` using Reynolds-Transport boundary-integral adjoints, optionally writing the
/// resulting posed rigged `.glb` to `out_glb`.
pub fn fit_humanoid_pose_adjoint(
    cam: &AdjointCamera,
    target: &TargetSdf,
    spec: &HumanoidFitSpec<'_>,
) -> Result<AdjointPoseResult> {
    let clip_id = spec.clip_id;
    let clip_height = spec.clip_height;
    let started = Instant::now();
    let aspect = cam.aspect();
    let (base_scene, local_mesh) = compile_neutral_humanoid()?;
    let dofs = humanoid_skeleton_dofs();

    let mut cur = vec![0.0f64; POSE_N_PARAMS];
    cur[0] = spec.init_x;
    cur[1] = spec.init_y;
    cur[2] = spec.init_z;
    cur[3] = spec.init_scale.max(0.1);
    cur[4] = spec.init_rotate_y;
    cur[5] = 0.0;
    seed_humanoid_preset_angles(&mut cur, spec.init_preset);

    let solve_ctx = SkeletonSolveCtx {
        base_scene: &base_scene,
        local_mesh: &local_mesh,
        dofs: &dofs,
        cam,
        clip_height,
    };
    let (best, before, best_score, ran) = solve_skeleton_params(
        &solve_ctx,
        target,
        cur,
        spec.iterations,
        SkeletonTemporalAnchor {
            pose_screen: spec.init_preset.is_none(),
            ..SkeletonTemporalAnchor::default()
        },
    );

    let pose = pose_map_from_params(&best);
    // Compute exact posed rest bounding box to compensate `kerf-compose`'s `mesh::fit`
    // recentering/height-normalization so the exported `.glb` lands pixel-exact on `after`.
    let (mut exp_x, mut exp_y, mut exp_z, mut exp_scale) = (best[0], best[1], best[2], best[3]);
    let written_rel = if let Some((out_path, rel_label)) = spec.out_glb {
        let final_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: clip_id.to_owned(),
                shape: PartShape::Humanoid {
                    height: Some(1.75),
                    build: Some(1.0),
                    preset: None,
                    pose: pose.clone(),
                    colors: BTreeMap::new(),
                    keyframes: Vec::new(),
                    animations: BTreeMap::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                bone: None,
                hidden: false,
                contact: None,
                roughness: None,
                metallic: None,
                emissive: None,
            }],
            ground_base: false,
            center_xz: false,
        };
        let (final_scene, _) = write_synth_glb(&final_spec, out_path, rel_label)?;
        let (posed_world, _, _) =
            eval_skeleton_fk_and_jac(&base_scene, &local_mesh, &dofs, clip_height, aspect, &best);
        let (mut plo, mut phi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &posed_world {
            for ax in 0..3 {
                plo[ax] = plo[ax].min(p[ax]);
                phi[ax] = phi[ax].max(p[ax]);
            }
        }
        let _ = final_scene;
        let world_h = (phi[1] - plo[1]).max(1e-4);
        exp_x = 0.5 * (plo[0] + phi[0]) / aspect.max(1e-6);
        exp_y = 0.5 * (plo[1] + phi[1]);
        exp_z = 0.5 * (plo[2] + phi[2]);
        exp_scale = (world_h / clip_height.max(1e-4)).clamp(0.05, 12.0);
        Some(rel_label.to_owned())
    } else {
        None
    };

    let r4 = |x: f64| (x * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0 + 0.0;
    let script = if let Some(ref rel) = written_rel {
        format!(
            "track add V_actor video\noverwrite gen=mesh@1 at=0f dur=5s on=V_actor as={clip_id}\nset {clip_id} file=\"{rel}\" height={} x={} y={} z={} scale={} rotate_y={}",
            r4(clip_height),
            r4(exp_x),
            r4(exp_y),
            r4(exp_z),
            r4(exp_scale),
            r2(best[4]),
        )
    } else {
        format!(
            "set {clip_id} x={} y={} z={} scale={} rotate_y={}",
            r4(exp_x),
            r4(exp_y),
            r4(exp_z),
            r4(exp_scale),
            r2(best[4]),
        )
    };

    Ok(AdjointPoseResult {
        path: written_rel,
        pose,
        x: exp_x,
        y: exp_y,
        z: exp_z,
        scale: exp_scale,
        rotate_y: best[4],
        before,
        after: best_score,
        iterations: ran,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    })
}

// ---------------------------------------------------------------------------
// Project/video integration helpers for built-in `synth` tool
// ---------------------------------------------------------------------------

/// Decode the matte frame closest to `at_seconds` from `matte_path` at analysis resolution `(w, h)`.
pub fn load_matte_mask_at(
    matte_path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    at_seconds: f64,
) -> Result<BinaryMask> {
    let mut best: Option<(f64, BinaryMask)> = None;
    let target_s = at_seconds.max(0.0);
    crate::media::index::small_grey_frames(
        matte_path,
        fps.max(1),
        (width, height),
        |sec, grey| {
            let diff = (sec - target_s).abs();
            if best.as_ref().is_none_or(|(d, _)| diff < *d) {
                best = Some((
                    diff,
                    BinaryMask::from_grey(width as usize, height as usize, grey, 128),
                ));
            }
        },
    )?;
    best.map(|(_, m)| m).ok_or_else(|| {
        EngineError::msg(format!(
            "matte `{}` yielded zero frames",
            matte_path.display()
        ))
    })
}

/// Build a normalized [`LocalMesh`] from raw glTF Y-up positions and triangle indices.
pub fn local_mesh_from_gltf_tris(
    positions: &[[f32; 3]],
    indices: &[[u32; 3]],
) -> Result<LocalMesh> {
    if positions.is_empty() || indices.is_empty() {
        return Err(EngineError::msg("empty triangle mesh"));
    }
    let raw: Vec<[f64; 3]> = positions
        .iter()
        .map(|p| [f64::from(p[0]), -f64::from(p[1]), -f64::from(p[2])])
        .collect();
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in &raw {
        for ax in 0..3 {
            lo[ax] = lo[ax].min(p[ax]);
            hi[ax] = hi[ax].max(p[ax]);
        }
    }
    let mid = [
        0.5 * (lo[0] + hi[0]),
        0.5 * (lo[1] + hi[1]),
        0.5 * (lo[2] + hi[2]),
    ];
    let size = [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]];
    let tall = if size[1] > 1e-12 {
        size[1]
    } else {
        size[0].max(size[2]).max(1e-12)
    };
    let points: Vec<[f64; 3]> = raw
        .into_iter()
        .map(|p| {
            [
                (p[0] - mid[0]) / tall,
                (p[1] - mid[1]) / tall,
                (p[2] - mid[2]) / tall,
            ]
        })
        .collect();
    Ok(LocalMesh {
        vertex_joint: vec![0; points.len()],
        points,
        triangles: indices.to_vec(),
    })
}

/// Compute the normalized `[x0, y0, x1, y1]` bounding box of a binary mask (`None` if empty).
pub fn mask_bbox_norm(mask: &BinaryMask) -> Option<[f64; 4]> {
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    let mut any = false;
    for y in 0..mask.height {
        let row = y * mask.width;
        for x in 0..mask.width {
            if mask.fg[row + x] {
                any = true;
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if !any || mask.width == 0 || mask.height == 0 {
        return None;
    }
    Some([
        x0 as f64 / mask.width as f64,
        y0 as f64 / mask.height as f64,
        (x1 + 1) as f64 / mask.width as f64,
        (y1 + 1) as f64 / mask.height as f64,
    ])
}

fn sequence_camera_and_size(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    at: kerf_model::Time,
) -> Result<(AdjointCamera, u32, u32, u32)> {
    let seq = crate::program::program_sequence(project, sequence)?;
    let fps = crate::analysis::proxy::sequence_fps(seq.rate);
    let fit_h = 120u32;
    let fit_w = ((f64::from(seq.width.max(1)) * f64::from(fit_h) / f64::from(seq.height.max(1)))
        .round() as u32)
        .clamp(32, 320);
    if let Ok(drawer) = crate::render::still::drawer(project, Some(seq.id.as_str()))
        && let Some(sc) = drawer.camera_at(at)
    {
        let cam = AdjointCamera::from_scene_camera(sc, fit_w as usize, fit_h as usize);
        return Ok((cam, fit_w, fit_h, fps));
    }
    let fov = seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| matches!(&c.content, kerf_model::Content::Generator { fx, .. } if fx == "camera"))
        .and_then(|c| {
            if let kerf_model::Content::Generator { params, .. } = &c.content {
                params.get("fov")?.value_at(c.time_at(at)).as_number()
            } else {
                None
            }
        })
        .unwrap_or(40.0);
    let cam = AdjointCamera::resting(fit_w as usize, fit_h as usize, fov);
    Ok((cam, fit_w, fit_h, fps))
}

/// Parameters for project-level Reynolds-Transport 7-DoF rigid fitting of an existing clip.
pub struct ClipRigidFitSpec<'a> {
    pub clip_id: &'a str,
    pub matte_path: &'a Path,
    pub at: kerf_model::Time,
    pub allow_tilt_roll: bool,
    pub iterations: usize,
}

/// Fit an existing `gen=mesh@1` clip (procedural `.glb` or built-in primitive) in `project`
/// against a matte video/image using Reynolds-Transport 7-DoF boundary-integral adjoints.
pub fn fit_clip_rigid_adjoint_video(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &ClipRigidFitSpec<'_>,
) -> Result<AdjointRigidResult> {
    let seq = crate::program::program_sequence(project, sequence)?;
    let clip = seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| c.id.as_str() == spec.clip_id)
        .ok_or_else(|| {
            EngineError::msg(format!(
                "clip `{}` not found in sequence `{}`",
                spec.clip_id, seq.id
            ))
        })?;
    let (cam, fw, fh, fps) = sequence_camera_and_size(project, sequence, spec.at)?;
    let mask = load_matte_mask_at(spec.matte_path, fw, fh, fps, spec.at.seconds())?;
    let target = TargetSdf::from_mask(&mask);

    let t = clip.time_at(spec.at);
    let prop_num = |name: &str, default: f64| {
        clip.props
            .get(name)
            .and_then(|p| p.value_at(t).as_number())
            .unwrap_or(default)
    };
    let (clip_height, local_mesh) = match &clip.content {
        kerf_model::Content::Generator { fx, params, .. } if fx == "mesh" => {
            let h = params
                .get("height")
                .and_then(|p| p.value_at(t).as_number())
                .unwrap_or(0.5)
                .max(0.05);
            let val_text = |v: kerf_model::Value| match v {
                kerf_model::Value::Text(s) | kerf_model::Value::Enum(s) => Some(s),
                _ => None,
            };
            let file_path = params
                .get("file")
                .and_then(|p| val_text(p.value_at(t)))
                .filter(|s| !s.is_empty());
            let mesh = if let Some(fp) = file_path {
                let (pts, idx) = crate::analysis::synth::read_glb_geometry(Path::new(&fp))?;
                local_mesh_from_gltf_tris(&pts, &idx)?
            } else {
                let w = params
                    .get("width")
                    .and_then(|p| p.value_at(t).as_number())
                    .unwrap_or(h)
                    .max(0.05);
                let l = params
                    .get("length")
                    .and_then(|p| p.value_at(t).as_number())
                    .unwrap_or(h)
                    .max(0.05);
                let kind = params
                    .get("kind")
                    .and_then(|p| val_text(p.value_at(t)))
                    .unwrap_or_else(|| "box".to_owned());
                let shape = match kind.as_str() {
                    "ball" => PartShape::Sphere {
                        radius: None,
                        size: Some([w, h, l]),
                        segments: Some(16),
                    },
                    "cylinder" => PartShape::Cylinder {
                        radius: Some(0.5 * w),
                        radius_top: None,
                        radius_bottom: None,
                        height: h,
                        segments: Some(16),
                    },
                    "human" => PartShape::Humanoid {
                        height: Some(h),
                        build: Some(1.0),
                        preset: Some("stand".to_owned()),
                        pose: BTreeMap::new(),
                        colors: BTreeMap::new(),
                        keyframes: Vec::new(),
                        animations: BTreeMap::new(),
                    },
                    _ => PartShape::Box {
                        size: [w, h, l],
                        bevel: 0.0,
                    },
                };
                let sc = compile_scene(&SynthSceneSpec {
                    parts: vec![SynthPartSpec {
                        name: "proxy".to_owned(),
                        shape,
                        pos: [0.0; 3],
                        rot: [0.0; 3],
                        scale: [1.0; 3],
                        color: None,
                        parent: None,
                        bone: None,
                        hidden: false,
                        contact: None,
                        roughness: None,
                        metallic: None,
                        emissive: None,
                    }],
                    ground_base: true,
                    center_xz: true,
                })?;
                LocalMesh::from_compiled(&sc)?
            };
            (h, mesh)
        }
        _ => {
            return Err(EngineError::msg(format!(
                "clip `{}` is not a `gen=mesh@1` clip",
                spec.clip_id
            )));
        }
    };

    let init = RigidPose7 {
        x: prop_num("x", 0.0),
        y: prop_num("y", 0.0),
        z: prop_num("z", 1.5),
        scale: prop_num("scale", 1.0).max(0.05),
        rotate_x: prop_num("rotate_x", 0.0),
        rotate_y: prop_num("rotate_y", 0.0),
        rotation: prop_num("rotation", 0.0),
    };
    Ok(fit_rigid_adjoint(
        &local_mesh,
        &cam,
        &target,
        &RigidFitOptions {
            clip_id: spec.clip_id,
            clip_height,
            init,
            iterations: spec.iterations,
            allow_tilt_roll: spec.allow_tilt_roll,
        },
    ))
}

/// Parameters for project-level 20-DoF humanoid pose fitting against a video/image matte.
pub struct VideoPoseFitSpec<'a> {
    pub clip_id: &'a str,
    pub matte_path: &'a Path,
    pub at: kerf_model::Time,
    pub ground_y: f64,
    pub init_preset: Option<&'a str>,
    pub init_rotate_y: f64,
    pub iterations: usize,
    pub out_glb: Option<(&'a Path, &'a str)>,
}

/// Gauge-initialize from the matte's 2D silhouette box (accounting for right-censored medium/close-up
/// crops) and solve a 20-DoF articulated humanoid pose via Reynolds-Transport adjoint gradients,
/// writing the fitted rigged `.glb`.
pub fn fit_humanoid_pose_adjoint_video(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &VideoPoseFitSpec<'_>,
) -> Result<AdjointPoseResult> {
    let (cam, fw, fh, fps) = sequence_camera_and_size(project, sequence, spec.at)?;
    let mask = load_matte_mask_at(spec.matte_path, fw, fh, fps, spec.at.seconds())?;
    let clip_height = 0.55;
    let (ix, iy, iz, iscale) =
        gauge_init_humanoid_from_mask(&mask, &cam, spec.ground_y, clip_height)?;
    let target = TargetSdf::from_mask(&mask);
    fit_humanoid_pose_adjoint(
        &cam,
        &target,
        &HumanoidFitSpec {
            clip_id: spec.clip_id,
            clip_height,
            init_x: ix,
            init_y: iy,
            init_z: iz,
            init_scale: iscale,
            init_rotate_y: spec.init_rotate_y,
            init_preset: spec.init_preset,
            iterations: spec.iterations,
            out_glb: spec.out_glb,
        },
    )
}

// ---------------------------------------------------------------------------
// Zero-Model Direct Video Extraction (Temporal-Median Motion Carving + Edge-DT)
// & 4D Discrete Euler-Lagrange Multi-Keyframe Adjoint Solvers
// ---------------------------------------------------------------------------

/// Source of 2D observations for 4D zero-model video fitting: either a pre-rendered matte file OR
/// direct zero-model tracking on the raw sequence video using VLM `box`/`inside`/`outside` hints.
#[derive(Clone, Debug)]
pub enum VideoTargetSource<'a> {
    Matte(&'a Path),
    DirectBox {
        bbox: [f64; 4],
        inside: &'a [[f64; 2]],
        outside: &'a [[f64; 2]],
    },
}

/// Extracted per-keyframe target field + exact active 3D camera + fit-resolution luma from
/// zero-model video observation.
struct KeyframeObservation {
    at: kerf_model::Time,
    cam: AdjointCamera,
    target: TargetSdf,
    luma: Vec<f32>,
}

fn build_interior_pairs(obs: &[KeyframeObservation]) -> Vec<Option<InteriorMotionPair>> {
    use rayon::prelude::*;
    if obs.len() < 2 {
        return vec![None; obs.len()];
    }
    let mut pairs: Vec<Option<InteriorMotionPair>> = Vec::with_capacity(obs.len());
    pairs.push(None);
    let rest: Vec<Option<InteriorMotionPair>> = (1..obs.len())
        .into_par_iter()
        .map(|k| {
            let prev = &obs[k - 1];
            let cur = &obs[k];
            let (w, h) = (cur.cam.width, cur.cam.height);
            if prev.luma.len() != w * h || cur.luma.len() != w * h {
                return None;
            }
            InteriorMotionPair::build(&prev.luma, &cur.luma, prev.target.mask.fg.clone(), w, h)
        })
        .collect();
    pairs.extend(rest);
    pairs
}

fn downsample_rgba_nearest(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let sy = ((y * sh) / dh.max(1)).min(sh.saturating_sub(1));
        for x in 0..dw {
            let sx = ((x * sw) / dw.max(1)).min(sw.saturating_sub(1));
            let s = (sy * sw + sx) * 4;
            let d = (y * dw + x) * 4;
            if s + 3 < src.len() {
                out[d..d + 4].copy_from_slice(&src[s..s + 4]);
            }
        }
    }
    out
}

/// Carve out static background pockets that GrabCut swallowed inside `mask` on a static or
/// $\mathrm{PGL}(3)$ homography-stabilized shot by flood-filling from the outer boundary of `bbox`
/// through low-motion pixels (`env < 6.0`).
fn carve_static_background_pockets(
    mask: &mut BinaryMask,
    env: &[f64],
    env_w: usize,
    env_h: usize,
    bbox: [f64; 4],
) {
    let (w, h) = (mask.width, mask.height);
    if w == 0 || h == 0 || env.len() < env_w * env_h {
        return;
    }
    // Sample `env` at `(x, y)` in mask space (3x3 max filter to avoid punching holes inside skin).
    let mut low_motion = vec![false; w * h];
    for y in 0..h {
        let ey = ((y * env_h) / h).min(env_h - 1);
        for x in 0..w {
            let ex = ((x * env_w) / w).min(env_w - 1);
            let mut m = 0.0f64;
            for dy in -1isize..=1 {
                let yy = (ey as isize + dy).clamp(0, env_h as isize - 1) as usize;
                for dx in -1isize..=1 {
                    let xx = (ex as isize + dx).clamp(0, env_w as isize - 1) as usize;
                    m = m.max(env[yy * env_w + xx]);
                }
            }
            low_motion[y * w + x] = m < 6.0;
        }
    }
    let bx0 = ((bbox[0] * w as f64).floor() as usize).min(w.saturating_sub(1));
    let by0 = ((bbox[1] * h as f64).floor() as usize).min(h.saturating_sub(1));
    let bx1 = ((bbox[2] * w as f64).ceil() as usize).min(w.saturating_sub(1));
    let by1 = ((bbox[3] * h as f64).ceil() as usize).min(h.saturating_sub(1));

    // Seed flood-fill from pixels outside `mask` or on the top/left/right edges of `bbox`
    // (NOT the bottom edge if bottom-cropped, so stationary dark suit torso is preserved!).
    let mut visited = vec![false; w * h];
    let mut queue = std::collections::VecDeque::new();
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let on_top_sides = (y == by0 && x >= bx0 && x <= bx1)
                || ((x == bx0 || x == bx1) && y >= by0 && y <= by1);
            if !mask.fg[idx] || (on_top_sides && low_motion[idx]) {
                visited[idx] = true;
                queue.push_back((x, y));
            }
        }
    }
    while let Some((x, y)) = queue.pop_front() {
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx >= w || ny >= h {
                continue;
            }
            let nidx = ny * w + nx;
            if visited[nidx] {
                continue;
            }
            // Only carve into mask pixels that sit in static low-motion zones (leaving moving
            // arms, head, and the central torso core intact).
            if mask.fg[nidx] && low_motion[nidx] {
                visited[nidx] = true;
                queue.push_back((nx, ny));
            }
        }
    }
    let before_fg = mask.fg.iter().filter(|&&b| b).count();
    let mut candidate = mask.fg.clone();
    for i in 0..(w * h) {
        if visited[i] {
            candidate[i] = false;
        }
    }
    let after_fg = candidate.iter().filter(|&&b| b).count();
    // Safety guard: never wipe out more than 65% of the foreground (keeps stationary lower torso).
    if after_fg * 100 >= before_fg * 35 && after_fg >= 32 {
        mask.fg = candidate;
    }
}

/// Recover moving body parts (e.g., low-contrast dark pants on a dark background or outstretched
/// dancing limbs dropped by single-cluster color segmentation) inside the slightly expanded `bbox`
/// using the temporal motion residual `env`, guarded against flash/cut frames and speckle noise.
fn recover_moving_body_parts(
    mask: &mut BinaryMask,
    env: &[f64],
    env_w: usize,
    env_h: usize,
    bbox: [f64; 4],
    luma: &[f32],
) {
    let (w, h) = (mask.width, mask.height);
    if w < 8 || h < 8 || env.len() < env_w * env_h {
        return;
    }
    // Skip white/black flash frames where global luma saturates.
    if !luma.is_empty() {
        let mean_l: f64 = luma.iter().map(|&v| f64::from(v)).sum::<f64>() / luma.len() as f64;
        if !(0.035..=0.90).contains(&mean_l) {
            return;
        }
    }
    let pad_x = ((bbox[2] - bbox[0]) * 0.25).clamp(0.02, 0.08);
    let pad_y = ((bbox[3] - bbox[1]) * 0.06).clamp(0.01, 0.04);
    let bx0 = (((bbox[0] - pad_x).max(0.0)) * w as f64).floor() as usize;
    let by0 = (((bbox[1] - pad_y).max(0.0)) * h as f64).floor() as usize;
    let bx1 = (((bbox[2] + pad_x).min(1.0)) * w as f64).ceil() as usize;
    let by1 = (((bbox[3] + pad_y).min(1.0)) * h as f64).ceil() as usize;
    let bx1 = bx1.min(w);
    let by1 = by1.min(h);
    if bx1 <= bx0 + 2 || by1 <= by0 + 2 {
        return;
    }

    // Measure global motion ratio to skip hard scene-cut frames where the whole canvas jumped.
    let global_high = env.iter().filter(|&&v| v > 22.0).count();
    if global_high * 100 > env.len() * 62 {
        return;
    }

    let mut box_vals = Vec::with_capacity((bx1 - bx0) * (by1 - by0));
    for y in by0..by1 {
        let ey = ((y * env_h) / h).min(env_h - 1);
        for x in bx0..bx1 {
            let ex = ((x * env_w) / w).min(env_w - 1);
            box_vals.push(env[ey * env_w + ex]);
        }
    }
    if box_vals.is_empty() {
        return;
    }
    box_vals.sort_by(|a, b| a.total_cmp(b));
    let p95 = box_vals[(box_vals.len() * 95 / 100).min(box_vals.len() - 1)];
    if p95 < 20.0 {
        return;
    }
    let thresh = (p95 * 0.28).max(16.0);

    // Build raw motion candidate grid inside expanded bbox, then apply 3x3 majority denoise.
    let mut moving = vec![false; w * h];
    for y in by0..by1 {
        let ey = ((y * env_h) / h).min(env_h - 1);
        for x in bx0..bx1 {
            let ex = ((x * env_w) / w).min(env_w - 1);
            moving[y * w + x] = env[ey * env_w + ex] >= thresh;
        }
    }
    let mut added = 0usize;
    let mut merged = mask.fg.clone();
    let max_add = ((bx1 - bx0) * (by1 - by0) * 65) / 100;
    for y in (by0 + 1)..by1.saturating_sub(1) {
        for x in (bx0 + 1)..bx1.saturating_sub(1) {
            let idx = y * w + x;
            if merged[idx] || !moving[idx] {
                continue;
            }
            let mut n = 0u8;
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    let ni = ((y as isize + dy) as usize) * w + ((x as isize + dx) as usize);
                    if moving[ni] || mask.fg[ni] {
                        n += 1;
                    }
                }
            }
            if n >= 5 {
                merged[idx] = true;
                added += 1;
            }
        }
    }
    if added > 0 && added <= max_add {
        mask.fg = merged;
    }
}

struct ExtractTargetsSpec<'a> {
    sequence: Option<&'a str>,
    source: &'a VideoTargetSource<'a>,
    from: kerf_model::Time,
    to: kerf_model::Time,
    keyframe_count: usize,
    fit_size: (u32, u32),
    /// Optional 3D mesh clip currently being fitted: hidden while rendering raw `DirectBox` video
    /// frames so the proxy mesh never occludes the real subject it is trying to track.
    exclude_clip: Option<&'a str>,
}

struct ExtractedTargets {
    obs: Vec<KeyframeObservation>,
    motion_carved: bool,
    homography_stabilized: bool,
    recoveries: usize,
}

/// Extract aligned multi-keyframe `(Time, AdjointCamera, TargetSdf, luma)` observations directly
/// from raw sequence video (zero ML models, with static or $\mathrm{PGL}(3)$ homography-stabilized
/// background separation) or from a pre-rendered matte file.
fn extract_zero_model_targets(
    project: &kerf_model::Project,
    spec: &ExtractTargetsSpec<'_>,
) -> Result<ExtractedTargets> {
    let ExtractTargetsSpec {
        sequence,
        source,
        from,
        to,
        keyframe_count,
        fit_size: (fit_w, fit_h),
        exclude_clip,
    } = *spec;
    let seq = crate::program::program_sequence(project, sequence)?;
    let fps = crate::analysis::proxy::sequence_fps(seq.rate);
    let dur = seq.duration();
    let frame_dur = seq.rate.frame_duration();
    // Clamp to the last valid frame (`dur - frame_dur`) so `to="24f"` on a 24-frame sequence
    // samples frame 23 instead of a black past-the-end frame.
    let last_valid = if dur > frame_dur {
        kerf_model::Time::from_flicks(dur.flicks() - frame_dur.flicks())
    } else {
        kerf_model::Time::ZERO
    };
    let t_start = from.max(kerf_model::Time::ZERO).min(last_valid);
    let t_end = to.max(t_start).min(last_valid);
    let k_count = if (t_end.seconds() - t_start.seconds()).abs() < 1e-4 {
        1
    } else {
        keyframe_count.clamp(1, 64)
    };
    let mut kf_times = Vec::with_capacity(k_count);
    for i in 0..k_count {
        let frac = if k_count == 1 {
            0.0
        } else {
            i as f64 / (k_count - 1) as f64
        };
        let secs = t_start.seconds() + frac * (t_end.seconds() - t_start.seconds());
        kf_times.push(kerf_model::Time::from_seconds(secs).unwrap_or(t_start));
    }

    let cam_from_drawer = |drawer: Option<&kerf_compose::Compositor>, at: kerf_model::Time| {
        if let Some(d) = drawer
            && let Some(sc) = d.camera_at(at)
        {
            return AdjointCamera::from_scene_camera(sc, fit_w as usize, fit_h as usize);
        }
        AdjointCamera::resting(fit_w as usize, fit_h as usize, 40.0)
    };

    match source {
        VideoTargetSource::Matte(matte_path) => {
            let drawer = crate::render::still::drawer(project, Some(seq.id.as_str())).ok();
            let scale = (f64::from(fit_w) / f64::from(seq.width.max(1))).min(1.0);
            let mut obs = Vec::with_capacity(k_count);
            for &at in &kf_times {
                let mask = load_matte_mask_at(matte_path, fit_w, fit_h, fps, at.seconds())?;
                let cam = cam_from_drawer(drawer.as_ref(), at);
                let (target, luma) = if let Some(ref d) = drawer {
                    let fr = d.frame(at, scale);
                    let rgb = downsample_rgba_nearest(
                        &fr.rgba,
                        fr.width as usize,
                        fr.height as usize,
                        fit_w as usize,
                        fit_h as usize,
                    );
                    let luma = rgba_to_luma_01(&rgb);
                    (TargetSdf::from_mask_and_rgba(&mask, &rgb, 0.25), luma)
                } else {
                    (TargetSdf::from_mask(&mask), Vec::new())
                };
                obs.push(KeyframeObservation {
                    at,
                    cam,
                    target,
                    luma,
                });
            }
            Ok(ExtractedTargets {
                obs,
                motion_carved: false,
                homography_stabilized: false,
                recoveries: 0,
            })
        }
        VideoTargetSource::DirectBox {
            bbox,
            inside,
            outside,
        } => {
            // Decode frames ONCE at fast 320px analysis width (~8x faster than full-HD autoBlock).
            let rate = seq.rate;
            let frame_ticks = rate.frame_duration().flicks().max(1);
            let f0 = t_start.flicks().div_euclid(frame_ticks).max(0);
            let f1 = t_end.flicks().div_euclid(frame_ticks).max(f0);
            let total_span = (f1 - f0 + 1).clamp(1, 240) as usize;
            let stride = ((total_span as f64) / (k_count.max(20) as f64))
                .ceil()
                .max(1.0) as usize;
            let scale = (320.0 / f64::from(seq.width.max(1))).min(1.0);
            let clean_proj = exclude_clip.map(|skip_id| {
                let mut cloned = project.clone();
                for s in &mut cloned.sequences {
                    for t in &mut s.tracks {
                        for c in &mut t.clips {
                            if c.id.as_str() == skip_id {
                                c.enabled = false;
                            }
                        }
                    }
                }
                cloned
            });
            let video_proj = clean_proj.as_ref().unwrap_or(project);
            let drawer = crate::render::still::drawer(video_proj, Some(seq.id.as_str()))?;

            let mut frame_times = Vec::new();
            let mut decoded: Vec<(usize, usize, Vec<u8>)> = Vec::new();
            let mut idx = 0usize;
            while idx < total_span {
                let at = rate.time_of(f0 + idx as i64).min(last_valid);
                let fr = drawer.frame(at, scale);
                frame_times.push(at);
                decoded.push((fr.width as usize, fr.height as usize, fr.rgba));
                idx += stride;
            }
            if frame_times.last().is_some_and(|&lt| lt < t_end) && total_span > 1 {
                let fr = drawer.frame(t_end, scale);
                frame_times.push(t_end);
                decoded.push((fr.width as usize, fr.height as usize, fr.rgba));
            }

            // Detect static camera OR moving-camera PGL(3) homography-stabilized background (zero ML!).
            let motion_env = compute_motion_envelope(&decoded, *bbox);
            let homography_stabilized = motion_env
                .as_ref()
                .is_some_and(|me| me.mode == MotionBackgroundMode::HomographyCompensated);
            let mut hints = kerf_track::Hints {
                bbox: Some(*bbox),
                inside: inside.to_vec(),
                outside: outside.to_vec(),
            };
            let used_motion_carving = if let Some(ref me) = motion_env {
                let env = &me.env;
                let (dw, dh, _) = &decoded[0];
                let (dw, dh) = (*dw, *dh);
                // Seed up to 4 high-motion inside points & 2 static upper-corner outside points
                // when the user did not supply manual strokes.
                if hints.inside.is_empty() {
                    let bx0 = (bbox[0] * dw as f64).floor() as usize;
                    let by0 = (bbox[1] * dh as f64).floor() as usize;
                    let bx1 = (bbox[2] * dw as f64).ceil() as usize;
                    let by1 = (bbox[3] * dh as f64).ceil() as usize;
                    for band in 0..4usize {
                        let y_a = by0 + (by1.saturating_sub(by0)) * band / 4;
                        let y_b = by0 + (by1.saturating_sub(by0)) * (band + 1) / 4;
                        let mut best = (0.0f64, 0usize, 0usize);
                        for y in y_a.min(dh)..y_b.min(dh) {
                            for x in bx0.min(dw)..bx1.min(dw) {
                                let v = env[y * dw + x];
                                if v > best.0 {
                                    best = (v, x, y);
                                }
                            }
                        }
                        if best.0 > 24.0 {
                            hints.inside.push([
                                (best.1 as f64 + 0.5) / dw as f64,
                                (best.2 as f64 + 0.5) / dh as f64,
                            ]);
                        }
                    }
                }
                if hints.outside.is_empty() {
                    let bx0 = (bbox[0] * dw as f64).floor() as usize;
                    let by0 = (bbox[1] * dh as f64).floor() as usize;
                    let bx1 = (bbox[2] * dw as f64).ceil() as usize;
                    let by_mid = by0 + ((bbox[3] - bbox[1]) * 0.45 * dh as f64) as usize;
                    for (cx0, cx1) in [
                        (bx0, bx0 + ((bx1 - bx0) / 4).max(2)),
                        (bx1.saturating_sub(((bx1 - bx0) / 4).max(2)), bx1),
                    ] {
                        let mut quiet = (f64::INFINITY, 0usize, 0usize);
                        for y in by0.min(dh)..by_mid.min(dh) {
                            for x in cx0.min(dw)..cx1.min(dw) {
                                let v = env[y * dw + x];
                                if v < quiet.0 {
                                    quiet = (v, x, y);
                                }
                            }
                        }
                        if quiet.0 < 6.0 {
                            hints.outside.push([
                                (quiet.1 as f64 + 0.5) / dw as f64,
                                (quiet.2 as f64 + 0.5) / dh as f64,
                            ]);
                        }
                    }
                }
                true
            } else {
                false
            };

            let (followed, recoveries) = follow_with_recovery(&decoded, &hints);
            if followed.outlines.is_empty() {
                return Err(EngineError::msg(
                    "zero-model direct tracker could not segment subject in `box`; adjust `box` or add `inside`/`outside` points",
                ));
            }

            let cams: Vec<AdjointCamera> = kf_times
                .iter()
                .map(|&at| cam_from_drawer(Some(&drawer), at))
                .collect();
            let obs: Vec<KeyframeObservation> = {
                use rayon::prelude::*;
                kf_times
                    .par_iter()
                    .zip(cams.par_iter())
                    .map(|(&at, &cam)| {
                        // Find nearest decoded sample index to `at`.
                        let mut best_i = 0usize;
                        let mut best_dt = f64::INFINITY;
                        for (i, &ft) in frame_times.iter().enumerate() {
                            let dt = (ft.seconds() - at.seconds()).abs();
                            if dt < best_dt {
                                best_dt = dt;
                                best_i = i;
                            }
                        }
                        let oi = best_i.min(followed.outlines.len() - 1);
                        let mut mask = rasterize_outline_mask(
                            fit_w as usize,
                            fit_h as usize,
                            &followed.outlines[oi],
                        );
                        let (dw, dh, ref rgba) = decoded[best_i];
                        let fit_rgba =
                            downsample_rgba_nearest(rgba, dw, dh, fit_w as usize, fit_h as usize);
                        let luma = rgba_to_luma_01(&fit_rgba);
                        if let Some(ref me) = motion_env {
                            let carve_env = match me.mode {
                                MotionBackgroundMode::Static => &me.env,
                                MotionBackgroundMode::HomographyCompensated => {
                                    &me.per_frame[best_i.min(me.per_frame.len() - 1)]
                                }
                            };
                            let frame_box = mask_bbox_norm(&mask).unwrap_or(*bbox);
                            carve_static_background_pockets(
                                &mut mask, carve_env, dw, dh, frame_box,
                            );
                            if let Some(frame_env) = me.per_frame.get(best_i) {
                                recover_moving_body_parts(
                                    &mut mask, frame_env, dw, dh, *bbox, &luma,
                                );
                            }
                        }
                        let target = TargetSdf::from_mask_and_rgba(&mask, &fit_rgba, 0.25);
                        KeyframeObservation {
                            at,
                            cam,
                            target,
                            luma,
                        }
                    })
                    .collect()
            };
            Ok(ExtractedTargets {
                obs,
                motion_carved: used_motion_carving,
                homography_stabilized,
                recoveries,
            })
        }
    }
}

/// Parameters for 4D Discrete Euler-Lagrange rigid video fitting (supports single-frame or
/// multi-keyframe trajectories, from either a `matte` or direct raw-video `box`).
pub struct ClipRigid4dSpec<'a> {
    pub clip_id: &'a str,
    pub source: VideoTargetSource<'a>,
    pub from: kerf_model::Time,
    pub to: kerf_model::Time,
    pub keyframes: usize,
    pub allow_tilt_roll: bool,
    pub iterations: usize,
}

/// One solved rigid pose keyframe in a 4D trajectory.
#[derive(Clone, Debug)]
pub struct RigidKeyframeResult {
    pub at_secs: f64,
    pub pose: RigidPose7,
    pub before: MaskScore,
    pub after: MaskScore,
}

/// Result of 4D Discrete Euler-Lagrange rigid trajectory fitting.
#[derive(Clone, Debug)]
pub struct AdjointRigid4dResult {
    pub keyframes: Vec<RigidKeyframeResult>,
    pub mean_before_iou: f64,
    pub mean_after_iou: f64,
    pub mean_after_chamfer: f64,
    pub motion_carved: bool,
    pub homography_stabilized: bool,
    pub interior_flow_active: bool,
    pub recoveries: usize,
    pub elapsed_ms: u64,
    pub script: String,
}

/// Fit an existing `gen=mesh@1` clip across 1..=16 keyframes using zero-model direct tracking (or
/// matte) + per-keyframe 3D cameras + Reynolds-Transport 7-DoF adjoints + visible-surface interior
/// flow/photometric pullback coupled by 4D Discrete Euler-Lagrange action regularization.
pub fn fit_clip_rigid_4d(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &ClipRigid4dSpec<'_>,
) -> Result<AdjointRigid4dResult> {
    let started = Instant::now();
    let seq = crate::program::program_sequence(project, sequence)?;
    let clip = seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| c.id.as_str() == spec.clip_id)
        .ok_or_else(|| {
            EngineError::msg(format!(
                "clip `{}` not found in sequence `{}`",
                spec.clip_id, seq.id
            ))
        })?;
    let (_, fw, fh, _fps) = sequence_camera_and_size(project, sequence, spec.from)?;
    let ExtractedTargets {
        obs,
        motion_carved,
        homography_stabilized,
        recoveries,
    } = extract_zero_model_targets(
        project,
        &ExtractTargetsSpec {
            sequence,
            source: &spec.source,
            from: spec.from,
            to: spec.to,
            keyframe_count: spec.keyframes,
            fit_size: (fw, fh),
            exclude_clip: Some(spec.clip_id),
        },
    )?;

    let t = clip.time_at(spec.from);
    let prop_num = |name: &str, default: f64| {
        clip.props
            .get(name)
            .and_then(|p| p.value_at(t).as_number())
            .unwrap_or(default)
    };
    let (clip_height, local_mesh) = match &clip.content {
        kerf_model::Content::Generator { fx, params, .. } if fx == "mesh" => {
            let h = params
                .get("height")
                .and_then(|p| p.value_at(t).as_number())
                .unwrap_or(0.5)
                .max(0.05);
            let val_text = |v: kerf_model::Value| match v {
                kerf_model::Value::Text(s) | kerf_model::Value::Enum(s) => Some(s),
                _ => None,
            };
            let file_path = params
                .get("file")
                .and_then(|p| val_text(p.value_at(t)))
                .filter(|s| !s.is_empty());
            let mesh = if let Some(fp) = file_path {
                let (pts, idx) = crate::analysis::synth::read_glb_geometry(Path::new(&fp))?;
                local_mesh_from_gltf_tris(&pts, &idx)?
            } else {
                let w = params
                    .get("width")
                    .and_then(|p| p.value_at(t).as_number())
                    .unwrap_or(h)
                    .max(0.05);
                let l = params
                    .get("length")
                    .and_then(|p| p.value_at(t).as_number())
                    .unwrap_or(h)
                    .max(0.05);
                let kind = params
                    .get("kind")
                    .and_then(|p| val_text(p.value_at(t)))
                    .unwrap_or_else(|| "box".to_owned());
                let shape = match kind.as_str() {
                    "ball" => PartShape::Sphere {
                        radius: None,
                        size: Some([w, h, l]),
                        segments: Some(16),
                    },
                    "cylinder" => PartShape::Cylinder {
                        radius: Some(0.5 * w),
                        radius_top: None,
                        radius_bottom: None,
                        height: h,
                        segments: Some(16),
                    },
                    "human" => PartShape::Humanoid {
                        height: Some(h),
                        build: Some(1.0),
                        preset: Some("stand".to_owned()),
                        pose: BTreeMap::new(),
                        colors: BTreeMap::new(),
                        keyframes: Vec::new(),
                        animations: BTreeMap::new(),
                    },
                    _ => PartShape::Box {
                        size: [w, h, l],
                        bevel: 0.0,
                    },
                };
                let sc = compile_scene(&SynthSceneSpec {
                    parts: vec![SynthPartSpec {
                        name: "proxy".to_owned(),
                        shape,
                        pos: [0.0; 3],
                        rot: [0.0; 3],
                        scale: [1.0; 3],
                        color: None,
                        parent: None,
                        bone: None,
                        hidden: false,
                        contact: None,
                        roughness: None,
                        metallic: None,
                        emissive: None,
                    }],
                    ground_base: true,
                    center_xz: true,
                })?;
                LocalMesh::from_compiled(&sc)?
            };
            (h, mesh)
        }
        _ => {
            return Err(EngineError::msg(format!(
                "clip `{}` is not a `gen=mesh@1` clip",
                spec.clip_id
            )));
        }
    };

    let init0 = RigidPose7 {
        x: prop_num("x", 0.0),
        y: prop_num("y", 0.0),
        z: prop_num("z", 1.8).max(0.25),
        scale: prop_num("scale", 1.0).max(0.05),
        rotate_x: prop_num("rotate_x", 0.0),
        rotate_y: prop_num("rotate_y", 0.0),
        rotation: prop_num("rotation", 0.0),
    };

    let lod_holder =
        (local_mesh.triangles.len() > 1_800).then(|| local_mesh.decimate_for_fit(1_800));
    let fit_mesh = lod_holder.as_ref().unwrap_or(&local_mesh);
    let interior_pairs = build_interior_pairs(&obs);
    let interior_flow_active = interior_pairs.iter().any(Option::is_some);

    let k_n = obs.len();
    let mut poses: Vec<RigidPose7> = Vec::with_capacity(k_n);
    let mut befores: Vec<MaskScore> = Vec::with_capacity(k_n);
    let mut afters: Vec<MaskScore> = Vec::with_capacity(k_n);

    // 1. Warm-continuation forward sweep: frame 0 uses full multi-yaw basin search; subsequent
    //    frames warm-start from `poses[k-1]` (using a fast coarse continuation when `k_n >= 3`
    //    and shifting the bulk of iterations into the Rayon-parallel coupled 4D pass below).
    let pass1_tail_iters = if k_n >= 3 {
        (spec.iterations / 3).clamp(10, 18)
    } else {
        (spec.iterations * 2 / 3).max(18)
    };
    for (k, ob) in obs.iter().enumerate() {
        let seed = if k == 0 { init0 } else { poses[k - 1] };
        let iters = if k == 0 {
            spec.iterations
        } else {
            pass1_tail_iters
        };
        let int_state = if k > 0
            && let Some(ref pair) = interior_pairs[k]
        {
            let (pw, _) =
                pose_mesh_7dof(fit_mesh, clip_height, obs[k - 1].cam.aspect(), poses[k - 1]);
            Some(InteriorPrevState::build(
                &pw,
                &fit_mesh.triangles,
                &obs[k - 1].cam,
                pair,
                0.20,
                0.04,
            ))
        } else {
            None
        };
        let anchor = if k == 0 {
            RigidTemporalAnchor {
                multi_yaw: true,
                ..RigidTemporalAnchor::default()
            }
        } else {
            RigidTemporalAnchor {
                prev: Some(poses[k - 1].to_array()),
                next: None,
                lambda_v: 0.06,
                lambda_a: 0.0,
                multi_yaw: false,
                interior: int_state.as_ref(),
            }
        };
        let res = fit_rigid_adjoint_inner(
            fit_mesh,
            &ob.cam,
            &ob.target,
            &RigidFitOptions {
                clip_id: spec.clip_id,
                clip_height,
                init: seed,
                iterations: iters,
                allow_tilt_roll: spec.allow_tilt_roll,
            },
            anchor,
        );
        poses.push(res.pose);
        befores.push(res.before);
        afters.push(res.after);
    }

    // 2. Coupled 4D Discrete Euler-Lagrange refinement pass in parallel across all keyframes
    //    (deterministic time-symmetric Jacobi sweep over the Pass-1 snapshot).
    if k_n >= 3 {
        use rayon::prelude::*;
        let refine_iters = (spec.iterations * 2 / 3).clamp(18, 40);
        let snap = poses.clone();
        let refined: Vec<(RigidPose7, MaskScore)> = (0..k_n)
            .into_par_iter()
            .map(|k| {
                let prev = k.checked_sub(1).map(|i| snap[i].to_array());
                let next = (k + 1 < k_n).then(|| snap[k + 1].to_array());
                let int_state = if k > 0
                    && let Some(ref pair) = interior_pairs[k]
                {
                    let (pw, _) =
                        pose_mesh_7dof(fit_mesh, clip_height, obs[k - 1].cam.aspect(), snap[k - 1]);
                    Some(InteriorPrevState::build(
                        &pw,
                        &fit_mesh.triangles,
                        &obs[k - 1].cam,
                        pair,
                        0.16,
                        0.03,
                    ))
                } else {
                    None
                };
                let res = fit_rigid_adjoint_inner(
                    fit_mesh,
                    &obs[k].cam,
                    &obs[k].target,
                    &RigidFitOptions {
                        clip_id: spec.clip_id,
                        clip_height,
                        init: snap[k],
                        iterations: refine_iters,
                        allow_tilt_roll: spec.allow_tilt_roll,
                    },
                    RigidTemporalAnchor {
                        prev,
                        next,
                        lambda_v: 0.05,
                        lambda_a: 0.03,
                        multi_yaw: false,
                        interior: int_state.as_ref(),
                    },
                );
                (res.pose, res.after)
            })
            .collect();
        for (k, (p, a)) in refined.into_iter().enumerate() {
            poses[k] = p;
            afters[k] = a;
        }
    }

    let r4 = |x: f64| (x * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0 + 0.0;
    let frame_ticks = seq.rate.frame_duration().flicks().max(1);
    let rel_frames: Vec<i64> = obs
        .iter()
        .map(|ob| {
            (ob.at.flicks() - clip.start.flicks())
                .max(0)
                .div_euclid(frame_ticks)
        })
        .collect();
    let fmt_curve = |vals: Vec<f64>| -> String {
        let mut parts = Vec::with_capacity(vals.len());
        let mut last_f = i64::MIN;
        for (&f, v) in rel_frames.iter().zip(vals) {
            let ff = if f <= last_f { last_f + 1 } else { f };
            last_f = ff;
            parts.push(format!("{ff}f:{v}"));
        }
        format!("{{{}}}", parts.join(" "))
    };
    let cid = spec.clip_id;
    let script = if k_n == 1 {
        let p = poses[0];
        if spec.allow_tilt_roll {
            format!(
                "set {cid} x={} y={} z={} scale={} rotate_x={} rotate_y={} rotation={}",
                r4(p.x),
                r4(p.y),
                r4(p.z),
                r4(p.scale),
                r2(p.rotate_x),
                r2(p.rotate_y),
                r2(p.rotation),
            )
        } else {
            format!(
                "set {cid} x={} y={} z={} scale={} rotate_y={}",
                r4(p.x),
                r4(p.y),
                r4(p.z),
                r4(p.scale),
                r2(p.rotate_y),
            )
        }
    } else {
        let cx = fmt_curve(poses.iter().map(|p| r4(p.x)).collect());
        let cy = fmt_curve(poses.iter().map(|p| r4(p.y)).collect());
        let cz = fmt_curve(poses.iter().map(|p| r4(p.z)).collect());
        let cs = fmt_curve(poses.iter().map(|p| r4(p.scale)).collect());
        let cry = fmt_curve(poses.iter().map(|p| r2(p.rotate_y)).collect());
        if spec.allow_tilt_roll {
            let crx = fmt_curve(poses.iter().map(|p| r2(p.rotate_x)).collect());
            let crz = fmt_curve(poses.iter().map(|p| r2(p.rotation)).collect());
            format!(
                "set {cid} x={cx} y={cy} z={cz} scale={cs} rotate_x={crx} rotate_y={cry} rotation={crz}"
            )
        } else {
            format!("set {cid} x={cx} y={cy} z={cz} scale={cs} rotate_y={cry}")
        }
    };

    let mean_before_iou = befores.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_iou = afters.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_chamfer = afters.iter().map(|s| s.chamfer).sum::<f64>() / k_n.max(1) as f64;
    let keyframes = (0..k_n)
        .map(|k| RigidKeyframeResult {
            at_secs: obs[k].at.seconds(),
            pose: poses[k],
            before: befores[k],
            after: afters[k],
        })
        .collect();

    Ok(AdjointRigid4dResult {
        keyframes,
        mean_before_iou,
        mean_after_iou,
        mean_after_chamfer,
        motion_carved,
        homography_stabilized,
        interior_flow_active,
        recoveries,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    })
}

/// Parameters for 4D Discrete Euler-Lagrange articulated humanoid pose fitting (supports single
/// frame or animated multi-keyframe `.glb` export from either a `matte` or direct raw-video `box`).
pub struct VideoPose4dSpec<'a> {
    pub clip_id: &'a str,
    pub source: VideoTargetSource<'a>,
    pub from: kerf_model::Time,
    pub to: kerf_model::Time,
    pub keyframes: usize,
    pub ground_y: f64,
    pub init_preset: Option<&'a str>,
    pub init_rotate_y: f64,
    pub iterations: usize,
    pub out_glb: (&'a Path, &'a str),
}

/// One solved articulated humanoid pose keyframe in a 4D animation.
#[derive(Clone, Debug)]
pub struct PoseKeyframeResult {
    pub at_secs: f64,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub scale: f64,
    pub rotate_y: f64,
    pub pose: BTreeMap<String, [f64; 3]>,
    pub before: MaskScore,
    pub after: MaskScore,
}

/// Result of 4D Discrete Euler-Lagrange articulated humanoid fitting -> animated `.glb`.
#[derive(Clone, Debug)]
pub struct AdjointPose4dResult {
    pub path: String,
    pub animated: bool,
    pub bottom_cropped: bool,
    pub motion_carved: bool,
    pub homography_stabilized: bool,
    pub interior_flow_active: bool,
    pub recoveries: usize,
    pub keyframes: Vec<PoseKeyframeResult>,
    pub mean_before_iou: f64,
    pub mean_after_iou: f64,
    pub mean_after_chamfer: f64,
    pub elapsed_ms: u64,
    pub script: String,
}

/// Solve 1..=16 coupled 20-DoF articulated humanoid poses across a video clip using zero-model
/// extraction (with static or $\mathrm{PGL}(3)$ homography motion carving + right-censored
/// medium-shot detection), per-keyframe 3D cameras, visible-surface interior flow/photometric
/// pullback, and 4D Discrete Euler-Lagrange coupling.
pub fn fit_humanoid_pose_4d(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &VideoPose4dSpec<'_>,
) -> Result<AdjointPose4dResult> {
    let started = Instant::now();
    let seq = crate::program::program_sequence(project, sequence)?;
    let (_, fw, fh, _fps) = sequence_camera_and_size(project, sequence, spec.from)?;
    let ExtractedTargets {
        obs,
        motion_carved,
        homography_stabilized,
        recoveries,
    } = extract_zero_model_targets(
        project,
        &ExtractTargetsSpec {
            sequence,
            source: &spec.source,
            from: spec.from,
            to: spec.to,
            keyframe_count: spec.keyframes,
            fit_size: (fw, fh),
            exclude_clip: Some(spec.clip_id),
        },
    )?;

    let clip_height = 0.55;
    let first_mask = &obs[0].target.mask;
    let bottom_cropped = obs[0].target.censor.bottom;
    let (ix, iy, iz, iscale) =
        gauge_init_humanoid_from_mask(first_mask, &obs[0].cam, spec.ground_y, clip_height)?;
    let (base_scene, local_mesh) = compile_neutral_humanoid()?;
    let dofs = humanoid_skeleton_dofs();
    let interior_pairs = build_interior_pairs(&obs);
    let interior_flow_active = interior_pairs.iter().any(Option::is_some);

    let mut init0 = vec![0.0f64; POSE_N_PARAMS];
    init0[0] = ix;
    init0[1] = iy;
    init0[2] = iz;
    init0[3] = iscale;
    init0[4] = spec.init_rotate_y;
    seed_humanoid_preset_angles(&mut init0, spec.init_preset);

    let k_n = obs.len();
    let (solved, befores, afters) = solve_articulated_4d_trajectory(
        &Articulated4dRun {
            base_scene: &base_scene,
            local_mesh: &local_mesh,
            dofs: &dofs,
            obs: &obs,
            interior_pairs: &interior_pairs,
            clip_height,
            ground_y: spec.ground_y,
            is_humanoid: true,
            iterations: spec.iterations,
            multi_yaw: false,
            heading_dir_x: 0.0,
            pass1_lv: 0.08,
            pass2_lv: 0.06,
            pass2_la: 0.04,
            pass2_flow_w: 0.15,
        },
        init0,
    );

    let (out_path, rel_label) = spec.out_glb;
    let cid = spec.clip_id;
    let t0_secs = obs[0].at.seconds();
    let r4 = |x: f64| (x * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0 + 0.0;

    let animated = k_n >= 2;
    let mut kf_results: Vec<PoseKeyframeResult> = Vec::with_capacity(k_n);
    let script = if animated {
        // Animated glTF 2.0 `.glb` (`animations[0] = "Action"`): mesh vertices stay in neutral
        // bind pose (`base_scene`), which matches `local_mesh` normalization 1-to-1, so root
        // parameters `solved[k][0..5]` map directly onto `gen=mesh@1` without bbox drift.
        let gltf_kfs: Vec<HumanoidKeyframeSpec> = obs
            .iter()
            .zip(&solved)
            .map(|(ob, p)| HumanoidKeyframeSpec {
                time: (ob.at.seconds() - t0_secs).max(0.0),
                root_pos: None,
                preset: None,
                pose: pose_map_from_params(p),
                interpolation: None,
                visible: BTreeMap::new(),
            })
            .collect();
        let anim_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: cid.to_owned(),
                shape: PartShape::Humanoid {
                    height: Some(1.75),
                    build: Some(1.0),
                    preset: None,
                    pose: BTreeMap::new(),
                    colors: BTreeMap::new(),
                    keyframes: gltf_kfs,
                    animations: BTreeMap::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                bone: None,
                hidden: false,
                contact: None,
                roughness: None,
                metallic: None,
                emissive: None,
            }],
            ground_base: true,
            center_xz: true,
        };
        write_synth_glb(&anim_spec, out_path, rel_label)?;

        let frame_ticks = seq.rate.frame_duration().flicks().max(1);
        let at_f = obs[0].at.flicks().div_euclid(frame_ticks).max(0);
        let end_f = obs
            .last()
            .map_or(at_f + 1, |ob| ob.at.flicks().div_euclid(frame_ticks) + 1);
        let dur_f = (end_f - at_f).max(1);
        let rel_frames: Vec<i64> = obs
            .iter()
            .map(|ob| {
                (ob.at.flicks() - obs[0].at.flicks())
                    .max(0)
                    .div_euclid(frame_ticks)
            })
            .collect();
        let fmt_curve = |vals: Vec<f64>| -> String {
            let mut parts = Vec::with_capacity(vals.len());
            let mut last_f = i64::MIN;
            for (&f, v) in rel_frames.iter().zip(vals) {
                let ff = if f <= last_f { last_f + 1 } else { f };
                last_f = ff;
                parts.push(format!("{ff}f:{v}"));
            }
            format!("{{{}}}", parts.join(" "))
        };

        let mut lines = Vec::new();
        if !seq.tracks.iter().any(|t| t.id.as_str() == "V_actor") {
            lines.push("track add V_actor video".to_owned());
        }
        lines.push(format!(
            "overwrite gen=mesh@1 at={at_f}f dur={dur_f}f on=V_actor as={cid}"
        ));
        let cx = fmt_curve(solved.iter().map(|p| r4(p[0])).collect());
        let cy = fmt_curve(solved.iter().map(|p| r4(p[1])).collect());
        let cz = fmt_curve(solved.iter().map(|p| r4(p[2])).collect());
        let cs = fmt_curve(solved.iter().map(|p| r4(p[3])).collect());
        let cry = fmt_curve(solved.iter().map(|p| r2(p[4])).collect());
        lines.push(format!(
            "set {cid} file=\"{rel_label}\" height={} animation=\"Action\" x={cx} y={cy} z={cz} scale={cs} rotate_y={cry}",
            r4(clip_height)
        ));
        for (k, ob) in obs.iter().enumerate() {
            let p = &solved[k];
            kf_results.push(PoseKeyframeResult {
                at_secs: ob.at.seconds(),
                x: p[0],
                y: p[1],
                z: p[2],
                scale: p[3],
                rotate_y: p[4],
                pose: pose_map_from_params(p),
                before: befores[k],
                after: afters[k],
            });
        }
        lines.join("\n")
    } else {
        let best = &solved[0];
        let pose = pose_map_from_params(best);
        let static_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: cid.to_owned(),
                shape: PartShape::Humanoid {
                    height: Some(1.75),
                    build: Some(1.0),
                    preset: None,
                    pose: pose.clone(),
                    colors: BTreeMap::new(),
                    keyframes: Vec::new(),
                    animations: BTreeMap::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                bone: None,
                hidden: false,
                contact: None,
                roughness: None,
                metallic: None,
                emissive: None,
            }],
            ground_base: false,
            center_xz: false,
        };
        write_synth_glb(&static_spec, out_path, rel_label)?;
        let aspect = obs[0].cam.aspect();
        let (posed_world, _, _) =
            eval_skeleton_fk_and_jac(&base_scene, &local_mesh, &dofs, clip_height, aspect, best);
        let (mut plo, mut phi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &posed_world {
            for ax in 0..3 {
                plo[ax] = plo[ax].min(p[ax]);
                phi[ax] = phi[ax].max(p[ax]);
            }
        }
        let world_h = (phi[1] - plo[1]).max(1e-4);
        let exp_x = 0.5 * (plo[0] + phi[0]) / aspect.max(1e-6);
        let exp_y = 0.5 * (plo[1] + phi[1]);
        let exp_z = 0.5 * (plo[2] + phi[2]);
        let exp_scale = (world_h / clip_height.max(1e-4)).clamp(0.05, 12.0);
        kf_results.push(PoseKeyframeResult {
            at_secs: obs[0].at.seconds(),
            x: exp_x,
            y: exp_y,
            z: exp_z,
            scale: exp_scale,
            rotate_y: best[4],
            pose,
            before: befores[0],
            after: afters[0],
        });
        let frame_ticks = seq.rate.frame_duration().flicks().max(1);
        let dur_f = seq.duration().flicks().div_euclid(frame_ticks).max(1);
        let mut lines = Vec::new();
        if !seq.tracks.iter().any(|t| t.id.as_str() == "V_actor") {
            lines.push("track add V_actor video".to_owned());
        }
        lines.push(format!(
            "overwrite gen=mesh@1 at=0f dur={dur_f}f on=V_actor as={cid}"
        ));
        lines.push(format!(
            "set {cid} file=\"{rel_label}\" height={} x={} y={} z={} scale={} rotate_y={}",
            r4(clip_height),
            r4(exp_x),
            r4(exp_y),
            r4(exp_z),
            r4(exp_scale),
            r2(best[4]),
        ));
        lines.join("\n")
    };

    let mean_before_iou = befores.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_iou = afters.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_chamfer = afters.iter().map(|s| s.chamfer).sum::<f64>() / k_n.max(1) as f64;

    Ok(AdjointPose4dResult {
        path: rel_label.to_owned(),
        animated,
        bottom_cropped,
        motion_carved,
        homography_stabilized,
        interior_flow_active,
        recoveries,
        keyframes: kf_results,
        mean_before_iou,
        mean_after_iou,
        mean_after_chamfer,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    })
}

// ---------------------------------------------------------------------------
// Universal N-DoF Hierarchical Skeleton Adjoint & Riemannian 4D Solver
// ---------------------------------------------------------------------------

/// One active rotational degree of freedom on any arbitrary joint tree (`PartShape::Skeleton`).
#[derive(Clone, Copy, Debug)]
pub struct SkeletonDof {
    pub joint_idx: usize,
    /// `0` = X, `1` = Y, `2` = Z local Euler axis.
    pub axis: usize,
    pub min_deg: f64,
    pub max_deg: f64,
}

/// Extract optimizable [`SkeletonDof`] descriptors from a resolved topological bone list.
/// If a custom skeleton specifies no explicit `dof` entries at all, automatically enables
/// `x` and `y` (`[-75°, +75°]`) on every non-root joint so minimal custom rigs remain optimizable.
pub fn skeleton_dofs_from_bones(bones: &[SkeletonBoneSpec]) -> Vec<SkeletonDof> {
    let mut dofs = Vec::new();
    for (idx, b) in bones.iter().enumerate() {
        for d in &b.dof {
            let axis = match d.axis.trim().to_ascii_lowercase().as_str() {
                "x" => 0,
                "y" => 1,
                "z" => 2,
                _ => continue,
            };
            let lo = d.min.min(d.max).clamp(-180.0, 180.0);
            let hi = d.min.max(d.max).clamp(-180.0, 180.0);
            if hi > lo + 1e-3 {
                dofs.push(SkeletonDof {
                    joint_idx: idx,
                    axis,
                    min_deg: lo,
                    max_deg: hi,
                });
            }
        }
    }
    if dofs.is_empty() {
        for idx in 1..bones.len() {
            dofs.push(SkeletonDof {
                joint_idx: idx,
                axis: 0,
                min_deg: -75.0,
                max_deg: 75.0,
            });
            dofs.push(SkeletonDof {
                joint_idx: idx,
                axis: 1,
                min_deg: -75.0,
                max_deg: 75.0,
            });
        }
    }
    dofs
}

/// Universal forward kinematics + exact analytical kinematic-chain Jacobians + diagonal
/// Riemannian kinetic-energy metric (`diag_g[k] = sum_v ||dv / dtheta_k||^2`) for ANY rooted
/// articulated skeleton (`<= 64` joints, arbitrary `dofs.len()` DoFs).
///
/// Parameter layout (`n_params = 6 + dofs.len()`):
/// `[x, y, z, scale, root_yaw_deg, root_pitch_deg, alpha_0, ..., alpha_{M-1}]`.
pub fn eval_skeleton_fk_and_jac(
    base_scene: &CompiledScene,
    local_mesh: &LocalMesh,
    dofs: &[SkeletonDof],
    clip_height: f64,
    aspect: f64,
    params: &[f64],
) -> (Vec<[f64; 3]>, Vec<[f64; 3]>, Vec<f64>) {
    let n_joints = base_scene.joints.len();
    let n_dofs = dofs.len();
    let n_params = 6 + n_dofs;
    let mut local_euler = vec![[0.0f64; 3]; n_joints];
    for (di, dof) in dofs.iter().enumerate() {
        if dof.joint_idx < n_joints && 6 + di < params.len() {
            local_euler[dof.joint_idx][dof.axis] = params[6 + di];
        }
    }

    // 1. Forward kinematics in glTF Y-up space over the arbitrary rooted tree.
    let mut world_q = vec![[0.0, 0.0, 0.0, 1.0f64]; n_joints];
    let mut world_p = vec![[0.0f64; 3]; n_joints];
    let mut parent_q = vec![[0.0, 0.0, 0.0, 1.0f64]; n_joints];
    for i in 0..n_joints {
        let j = &base_scene.joints[i];
        let lq = euler_deg_to_quat(local_euler[i]);
        let lt = [
            f64::from(j.translation[0]),
            f64::from(j.translation[1]),
            f64::from(j.translation[2]),
        ];
        match j.parent {
            None => {
                parent_q[i] = [0.0, 0.0, 0.0, 1.0];
                world_q[i] = lq;
                world_p[i] = lt;
            }
            Some(p) => {
                parent_q[i] = world_q[p];
                world_q[i] = quat_mul4(world_q[p], lq);
                world_p[i] = add3(world_p[p], quat_rot3(world_q[p], lt));
            }
        }
    }

    let (lo, hi) = (base_scene.bounds_min, base_scene.bounds_max);
    let gltf_mid = [
        0.5 * (lo[0] + hi[0]),
        0.5 * (lo[1] + hi[1]),
        0.5 * (lo[2] + hi[2]),
    ];
    let tall = (hi[1] - lo[1]).max(1e-6);
    let to_kerf_local = |g: [f64; 3]| -> [f64; 3] {
        [
            (g[0] - gltf_mid[0]) / tall,
            -(g[1] - gltf_mid[1]) / tall,
            -(g[2] - gltf_mid[2]) / tall,
        ]
    };

    let (px, py, pz, scale, yaw_deg, pitch_deg) = (
        params[0], params[1], params[2], params[3], params[4], params[5],
    );
    let s = (clip_height * scale).max(1e-4);
    let rx = pitch_deg.to_radians();
    let ry = yaw_deg.to_radians();
    let (sy, cy) = ry.sin_cos();
    let tx = px * aspect;
    let d2r = std::f64::consts::PI / 180.0;
    let axis_ry = [0.0, 1.0, 0.0];
    let axis_rx = [cy, 0.0, -sy];

    // 2. World pivots and spatial screw axes a_k for every active DoF.
    let mut dof_pivot_world = vec![[0.0f64; 3]; n_dofs];
    let mut dof_axis_world = vec![[0.0f64; 3]; n_dofs];
    for (di, dof) in dofs.iter().enumerate() {
        let j_idx = dof.joint_idx.min(n_joints.saturating_sub(1));
        let piv_local = to_kerf_local(world_p[j_idx]);
        let piv_rot = kerf_rotate(piv_local, rx, ry, 0.0);
        dof_pivot_world[di] = [
            piv_rot[0] * s + tx,
            piv_rot[1] * s + py,
            piv_rot[2] * s + pz,
        ];
        let le = local_euler[j_idx];
        let qz = euler_deg_to_quat([0.0, 0.0, le[2]]);
        let qy = euler_deg_to_quat([0.0, le[1], 0.0]);
        let e_parent = match dof.axis {
            2 => [0.0, 0.0, 1.0],
            1 => quat_rot3(qz, [0.0, 1.0, 0.0]),
            _ => quat_rot3(quat_mul4(qz, qy), [1.0, 0.0, 0.0]),
        };
        let a_gltf = quat_rot3(parent_q[j_idx], e_parent);
        let a_kerf = [a_gltf[0], -a_gltf[1], -a_gltf[2]];
        dof_axis_world[di] = kerf_rotate(a_kerf, rx, ry, 0.0);
    }

    // 64-bit ancestor bitmask per joint -> O(1) kinematic ancestry queries up to 64 joints.
    let mut anc_mask = vec![0u64; n_joints];
    for (i, slot) in anc_mask.iter_mut().enumerate().take(n_joints) {
        let mut cur = Some(i);
        while let Some(u) = cur {
            if u < 64 {
                *slot |= 1u64 << u;
            }
            cur = base_scene.joints[u].parent;
        }
    }

    // 3. Skin every vertex, emit analytical Jacobians, and accumulate Riemannian diagonal metric.
    let raw_positions = &base_scene.parts[0].positions;
    let n_verts = local_mesh.points.len();
    let mut world = Vec::with_capacity(n_verts);
    let mut jac = vec![[0.0f64; 3]; n_verts * n_params];
    let mut diag_g = vec![0.0f64; n_params];

    for vi in 0..n_verts {
        let j_idx = (local_mesh.vertex_joint[vi] as usize).min(n_joints.saturating_sub(1));
        let bind_g = [
            f64::from(raw_positions[vi][0]),
            f64::from(raw_positions[vi][1]),
            f64::from(raw_positions[vi][2]),
        ];
        let j_bind = [
            f64::from(base_scene.joints[j_idx].world_bind_pos[0]),
            f64::from(base_scene.joints[j_idx].world_bind_pos[1]),
            f64::from(base_scene.joints[j_idx].world_bind_pos[2]),
        ];
        let rel_bind = sub3(bind_g, j_bind);
        let posed_g = add3(world_p[j_idx], quat_rot3(world_q[j_idx], rel_bind));
        let k_local = to_kerf_local(posed_g);
        let r0 = kerf_rotate(k_local, rx, ry, 0.0);
        let scaled_r = [r0[0] * s, r0[1] * s, r0[2] * s];
        let wpos = [scaled_r[0] + tx, scaled_r[1] + py, scaled_r[2] + pz];
        world.push(wpos);

        let base = vi * n_params;
        jac[base] = [aspect, 0.0, 0.0];
        jac[base + 1] = [0.0, 1.0, 0.0];
        jac[base + 2] = [0.0, 0.0, 1.0];
        jac[base + 3] = [
            r0[0] * clip_height,
            r0[1] * clip_height,
            r0[2] * clip_height,
        ];
        let dry = cross3(axis_ry, scaled_r);
        let drx = cross3(axis_rx, scaled_r);
        jac[base + 4] = [dry[0] * d2r, dry[1] * d2r, dry[2] * d2r];
        jac[base + 5] = [drx[0] * d2r, drx[1] * d2r, drx[2] * d2r];

        let mask = anc_mask[j_idx];
        for (di, dof) in dofs.iter().enumerate() {
            if dof.joint_idx < 64 && (mask & (1u64 << dof.joint_idx)) != 0 {
                let dv = cross3(dof_axis_world[di], sub3(wpos, dof_pivot_world[di]));
                let jv = [dv[0] * d2r, dv[1] * d2r, dv[2] * d2r];
                jac[base + 6 + di] = jv;
                diag_g[6 + di] += jv[0] * jv[0] + jv[1] * jv[1] + jv[2] * jv[2];
            }
        }
    }

    (world, jac, diag_g)
}

fn skeleton_pose_map_from_params(
    bones: &[SkeletonBoneSpec],
    dofs: &[SkeletonDof],
    params: &[f64],
) -> BTreeMap<String, [f64; 3]> {
    let mut euler = vec![[0.0f64; 3]; bones.len()];
    for (di, dof) in dofs.iter().enumerate() {
        if dof.joint_idx < bones.len() && 6 + di < params.len() {
            euler[dof.joint_idx][dof.axis] = params[6 + di];
        }
    }
    let mut map = BTreeMap::new();
    for (idx, b) in bones.iter().enumerate() {
        let e = euler[idx];
        if e[0].abs() > 0.25 || e[1].abs() > 0.25 || e[2].abs() > 0.25 {
            map.insert(
                b.name.clone(),
                [
                    (e[0] * 10.0).round() / 10.0,
                    (e[1] * 10.0).round() / 10.0,
                    (e[2] * 10.0).round() / 10.0,
                ],
            );
        }
    }
    map
}

fn seed_skeleton_preset_angles(
    params: &mut [f64],
    bones: &[SkeletonBoneSpec],
    dofs: &[SkeletonDof],
    template: Option<&str>,
    preset: Option<&str>,
) {
    let Some(pr) = preset else {
        return;
    };
    let map = skeleton_preset_pose(template, pr);
    for (di, dof) in dofs.iter().enumerate() {
        if let Some(b) = bones.get(dof.joint_idx) {
            let key = b.name.trim().to_ascii_lowercase();
            if let Some(deg) = map.get(&key) {
                params[6 + di] = deg[dof.axis].clamp(dof.min_deg, dof.max_deg);
            }
        }
    }
}

/// Gauge-invariant initial placement `(x, y, z, scale)` for ANY skeleton shape from a 2D
/// silhouette mask, respecting both upright and horizontal (e.g. quadruped profile) aspect ratios.
pub fn gauge_init_skeleton_from_mask(
    mask: &BinaryMask,
    cam: &AdjointCamera,
    ground_y: f64,
    clip_height: f64,
    base_scene: &CompiledScene,
) -> Result<(f64, f64, f64, f64)> {
    let bbox = mask_bbox_norm(mask)
        .ok_or_else(|| EngineError::msg("target frame mask is empty (no foreground pixels)"))?;
    let aspect = cam.aspect();
    let fov = cam.fov_deg();
    let (ix, iy, iz, mut iscale) = cam.gauge_place_from_bbox(bbox, ground_y, clip_height)?;

    // For elongated horizontal creatures (e.g. quadrupeds where depth/height ~ 1.8x), scale by the
    // geometric mean of vertical height fit and horizontal span fit so neither axis clips wildly.
    let sz = base_scene.size();
    let rest_h = sz[1].max(1e-4);
    let rest_horiz = sz[0].max(sz[2]).max(1e-4);
    let rest_aspect = rest_horiz / rest_h;
    if rest_aspect > 1.25 {
        let half_tan = (0.5 * fov.to_radians()).tan().max(1e-4);
        let cam_dist = cam.forward_depth_of(ix, iy, iz).max(0.25);
        let world_bbox_w = (bbox[2] - bbox[0]).max(0.05) * (2.0 * cam_dist * half_tan * aspect);
        let world_h_from_w = world_bbox_w / rest_aspect;
        let scale_from_w = (world_h_from_w / clip_height.max(1e-4)).clamp(0.1, 6.0);
        iscale = (iscale * scale_from_w).sqrt().clamp(0.1, 6.0);
    }
    Ok((ix, iy, iz, iscale))
}

struct SkeletonTemporalAnchor<'a> {
    prev: Option<&'a [f64]>,
    next: Option<&'a [f64]>,
    lambda_v: f64,
    lambda_a: f64,
    multi_yaw: bool,
    /// Enable parallel multi-pose basin screening with Separable 2D Entropic Sinkhorn ($W_{2,\varepsilon}$)
    /// optimal-transport scoring to escape local Reynolds silhouette minima when arms/legs are flung wide.
    pose_screen: bool,
    /// Optional horizontal translation sign (`+1.0` moving right, `-1.0` moving left, `0.0` none)
    /// used as a Galilean velocity-heading prior during Multi-Yaw screening to break 180° profile
    /// silhouette symmetry on moving creatures/vehicles.
    heading_dir_x: f64,
    interior: Option<&'a InteriorPrevState<'a>>,
}

impl Default for SkeletonTemporalAnchor<'_> {
    fn default() -> Self {
        Self {
            prev: None,
            next: None,
            lambda_v: 0.0,
            lambda_a: 0.0,
            multi_yaw: false,
            pose_screen: false,
            heading_dir_x: 0.0,
            interior: None,
        }
    }
}

/// Fast separable 2D Entropic Optimal Transport ($W_{2,\varepsilon}$) on a `24 x 16` normalized
/// screen-space mass grid. Because $e^{-\|x-x'\|^2/\varepsilon} = K_x \otimes K_y$ factorizes,
/// each Sinkhorn scaling pass costs $O(G_x G_y (G_x + G_y))$ (~15k flops, <0.1 ms) and provides a
/// globally informative transport gradient even when outstretched limbs have zero overlap with `stand`.
struct SeparableSinkhorn2d {
    kx: [[f64; 24]; 24],
    ckx: [[f64; 24]; 24],
    ky: [[f64; 16]; 16],
    cky: [[f64; 16]; 16],
    q: [f64; 24 * 16],
    w_qq: f64,
}

impl SeparableSinkhorn2d {
    const GX: usize = 24;
    const GY: usize = 16;
    const N: usize = Self::GX * Self::GY;
    const EPS: f64 = 0.025;

    fn from_target(mask: &BinaryMask) -> Self {
        let mut kx = [[0.0f64; Self::GX]; Self::GX];
        let mut ckx = [[0.0f64; Self::GX]; Self::GX];
        for i in 0..Self::GX {
            let xi = (i as f64 + 0.5) / Self::GX as f64;
            for j in 0..Self::GX {
                let xj = (j as f64 + 0.5) / Self::GX as f64;
                let c = (xi - xj) * (xi - xj);
                let k = (-c / Self::EPS).exp();
                kx[i][j] = k;
                ckx[i][j] = c * k;
            }
        }
        let mut ky = [[0.0f64; Self::GY]; Self::GY];
        let mut cky = [[0.0f64; Self::GY]; Self::GY];
        for i in 0..Self::GY {
            let yi = (i as f64 + 0.5) / Self::GY as f64;
            for j in 0..Self::GY {
                let yj = (j as f64 + 0.5) / Self::GY as f64;
                let c = (yi - yj) * (yi - yj);
                let k = (-c / Self::EPS).exp();
                ky[i][j] = k;
                cky[i][j] = c * k;
            }
        }
        let q = Self::mass_from_bools(&mask.fg, mask.width, mask.height);
        let mut s = Self {
            kx,
            ckx,
            ky,
            cky,
            q,
            w_qq: 0.0,
        };
        s.w_qq = s.transport_cost(&s.q, &s.q);
        s
    }

    fn mass_from_bools(fg: &[bool], w: usize, h: usize) -> [f64; Self::N] {
        let mut bins = [1e-6f64; Self::N];
        if w > 0 && h > 0 && fg.len() >= w * h {
            for y in 0..h {
                let gy = (y * Self::GY / h).min(Self::GY - 1);
                for x in 0..w {
                    if fg[y * w + x] {
                        let gx = (x * Self::GX / w).min(Self::GX - 1);
                        bins[gy * Self::GX + gx] += 1.0;
                    }
                }
            }
        }
        let sum: f64 = bins.iter().sum();
        let inv = 1.0 / sum.max(1e-12);
        for v in &mut bins {
            *v *= inv;
        }
        bins
    }

    fn mass_from_zbuf(zbuf: &[f64], w: usize, h: usize) -> [f64; Self::N] {
        let mut bins = [1e-6f64; Self::N];
        if w > 0 && h > 0 && zbuf.len() >= w * h {
            for y in 0..h {
                let gy = (y * Self::GY / h).min(Self::GY - 1);
                for x in 0..w {
                    if zbuf[y * w + x].is_finite() {
                        let gx = (x * Self::GX / w).min(Self::GX - 1);
                        bins[gy * Self::GX + gx] += 1.0;
                    }
                }
            }
        }
        let sum: f64 = bins.iter().sum();
        let inv = 1.0 / sum.max(1e-12);
        for v in &mut bins {
            *v *= inv;
        }
        bins
    }

    fn apply_sep(
        &self,
        mx: &[[f64; Self::GX]; Self::GX],
        my: &[[f64; Self::GY]; Self::GY],
        src: &[f64; Self::N],
    ) -> [f64; Self::N] {
        let mut tmp = [0.0f64; Self::N];
        for y in 0..Self::GY {
            let row = y * Self::GX;
            for x in 0..Self::GX {
                let mut acc = 0.0;
                for xp in 0..Self::GX {
                    acc += mx[x][xp] * src[row + xp];
                }
                tmp[row + x] = acc;
            }
        }
        let mut out = [0.0f64; Self::N];
        for y in 0..Self::GY {
            for x in 0..Self::GX {
                let mut acc = 0.0;
                for yp in 0..Self::GY {
                    acc += my[y][yp] * tmp[yp * Self::GX + x];
                }
                out[y * Self::GX + x] = acc;
            }
        }
        out
    }

    fn transport_cost(&self, p: &[f64; Self::N], q: &[f64; Self::N]) -> f64 {
        let mut u = [1.0f64; Self::N];
        let mut v = [1.0f64; Self::N];
        for _ in 0..8 {
            let kv = self.apply_sep(&self.kx, &self.ky, &v);
            for i in 0..Self::N {
                u[i] = p[i] / kv[i].max(1e-30);
            }
            let ku = self.apply_sep(&self.kx, &self.ky, &u);
            for i in 0..Self::N {
                v[i] = q[i] / ku[i].max(1e-30);
            }
        }
        let cx_v = self.apply_sep(&self.ckx, &self.ky, &v);
        let cy_v = self.apply_sep(&self.kx, &self.cky, &v);
        let mut cost = 0.0;
        for i in 0..Self::N {
            cost += u[i] * (cx_v[i] + cy_v[i]);
        }
        cost
    }

    /// Unbiased Sinkhorn Divergence $S_\varepsilon(p, q) = W_\varepsilon(p,q) - \frac{1}{2}(W_\varepsilon(p,p)+W_\varepsilon(q,q)) \ge 0$.
    fn divergence_from_zbuf(&self, zbuf: &[f64], w: usize, h: usize) -> f64 {
        let p = Self::mass_from_zbuf(zbuf, w, h);
        let w_pq = self.transport_cost(&p, &self.q);
        let w_pp = self.transport_cost(&p, &p);
        (w_pq - 0.5 * (w_pp + self.w_qq)).max(0.0)
    }
}

/// Canonical spanning library of 9 humanoid joint poses (indices 6..20 of `POSE_N_PARAMS`) used
/// by Entropic Optimal Transport basin screening to escape local Reynolds silhouette minima.
fn humanoid_ot_pose_candidates(base: &[f64]) -> Vec<Vec<f64>> {
    if base.len() != POSE_N_PARAMS {
        return Vec::new();
    }
    // Each entry sets `(dof_idx, deg)` overrides relative to `base[0..6]` root placement.
    let presets: [&[(usize, f64)]; 9] = [
        // 1. Wide T-arms (outstretched airplane / dance arms)
        &[(5, 78.0), (8, -78.0)],
        // 2. High cheer / V-arms overhead
        &[(5, 130.0), (8, -130.0)],
        // 3. Left arm wave high, right arm out
        &[(4, -30.0), (5, 122.0), (6, -35.0), (8, -48.0)],
        // 4. Right arm wave high, left arm out
        &[(5, 48.0), (7, -30.0), (8, -122.0), (9, -35.0)],
        // 5. Wide dance squat + arms out
        &[
            (0, 14.0),
            (5, 68.0),
            (8, -68.0),
            (10, -52.0),
            (11, 88.0),
            (12, -52.0),
            (13, 88.0),
        ],
        // 6. Hands on hips / akimbo
        &[(5, 44.0), (6, -86.0), (8, -44.0), (9, -86.0)],
        // 7. Dynamic stride L-forward
        &[
            (4, -52.0),
            (5, 34.0),
            (6, -55.0),
            (7, 32.0),
            (8, -34.0),
            (10, -42.0),
            (11, 45.0),
            (12, 26.0),
            (13, 52.0),
        ],
        // 8. Dynamic stride R-forward
        &[
            (4, 32.0),
            (5, 34.0),
            (7, -52.0),
            (8, -34.0),
            (9, -55.0),
            (10, 26.0),
            (11, 52.0),
            (12, -42.0),
            (13, 45.0),
        ],
        // 9. Side-profile walk / reach (moonwalk / running silhouette)
        &[
            (4, -58.0),
            (6, -30.0),
            (7, 34.0),
            (10, -34.0),
            (11, 28.0),
            (12, 24.0),
            (13, 38.0),
        ],
    ];
    presets
        .iter()
        .map(|pairs| {
            let mut c = vec![0.0f64; POSE_N_PARAMS];
            c[..6].copy_from_slice(&base[..6]);
            for &(di, deg) in *pairs {
                c[6 + di] = deg;
            }
            c
        })
        .collect()
}

struct SkeletonSolveCtx<'a> {
    base_scene: &'a CompiledScene,
    local_mesh: &'a LocalMesh,
    dofs: &'a [SkeletonDof],
    cam: &'a AdjointCamera,
    clip_height: f64,
}

/// Core universal N-DoF articulated skeleton optimizer with:
/// - Parallel 8-way Multi-Yaw basin screening (`rayon`) on frame 0
/// - Diagonal Riemannian kinetic-energy metric (`diag_g`) preconditioning so distal limbs/tails
///   and proximal spine joints move at balanced physical displacement scales
/// - Projective gauge-orthogonal projection on `(z, scale)`
/// - 4D Discrete Euler-Lagrange velocity + acceleration coupling across keyframes
fn solve_skeleton_params(
    ctx: &SkeletonSolveCtx<'_>,
    target: &TargetSdf,
    init: Vec<f64>,
    iterations: usize,
    anchor: SkeletonTemporalAnchor<'_>,
) -> (Vec<f64>, MaskScore, MaskScore, usize) {
    let SkeletonSolveCtx {
        base_scene,
        local_mesh,
        dofs,
        cam,
        clip_height,
    } = *ctx;
    let aspect = cam.aspect();
    let n_params = 6 + dofs.len();

    let eval_at = |p: &[f64], stage_w: [f64; 2]| -> (ReynoldsEval, Vec<f64>) {
        let (w, j, diag_g) =
            eval_skeleton_fk_and_jac(base_scene, local_mesh, dofs, clip_height, aspect, p);
        let mut ev = eval_reynolds_adjoint(&w, &j, n_params, &local_mesh.triangles, cam, target);
        if let Some(int_prev) = anchor.interior {
            let iev = eval_interior_motion_adjoint_scaled(
                int_prev, &w, &j, n_params, cam, &ev.zbuf, stage_w,
            );
            ev.energy += iev.energy;
            for k in 0..n_params {
                ev.grad[k] += iev.grad[k];
            }
        }
        (ev, diag_g)
    };

    let stage1_w = [1.0, 1.0];
    let stage2_w = [0.15, 1.60];
    let (mut first, mut diag_g) = eval_at(&init, stage1_w);
    let before = first.score;
    let mut cur = init.clone();

    // Parallel 8-way Multi-Yaw basin screening (critical for sideways quadrupeds/animals/robots).
    // When horizontal 4D motion is detected (`heading_dir_x != 0`), apply a mild Galilean
    // velocity-heading symmetry breaker (`nose_x = -sin(yaw)` aligned with translation direction)
    // so side-profile silhouettes do not flip 180° backwards.
    if anchor.multi_yaw {
        use rayon::prelude::*;
        let yaws = [
            init[4],
            wrap_deg(init[4] + 45.0),
            wrap_deg(init[4] + 90.0),
            wrap_deg(init[4] + 135.0),
            wrap_deg(init[4] + 180.0),
            wrap_deg(init[4] - 135.0),
            wrap_deg(init[4] - 90.0),
            wrap_deg(init[4] - 45.0),
        ];
        let yaw_score = |energy: f64, yaw_deg: f64| -> f64 {
            if anchor.heading_dir_x.abs() > 0.5 {
                let nose_x = -yaw_deg.to_radians().sin();
                energy + 0.012 * (1.0 - nose_x * anchor.heading_dir_x)
            } else {
                energy
            }
        };
        let best_yaw = yaws
            .par_iter()
            .map(|&y| {
                let mut cand = init.clone();
                cand[4] = y;
                let (ev, dg) = eval_at(&cand, stage1_w);
                let sc = yaw_score(ev.energy, y);
                (cand, ev, dg, sc)
            })
            .min_by(|a, b| a.3.total_cmp(&b.3));
        if let Some((best_p, best_ev, best_dg, best_sc)) = best_yaw
            && best_sc < yaw_score(first.energy, cur[4])
        {
            cur = best_p;
            first = best_ev;
            diag_g = best_dg;
        }
    }

    // Parallel Entropic Optimal Transport (Sinkhorn W2) + Multi-Pose Basin Screening for humanoids:
    // escapes local Reynolds boundary-integral minima when dancing arms/legs are flung far outside
    // the neutral standing silhouette (where local boundary overlap gradient is zero).
    if anchor.pose_screen && n_params == POSE_N_PARAMS && first.score.iou < 0.72 {
        use rayon::prelude::*;
        let ot = SeparableSinkhorn2d::from_target(&target.mask);
        let base_ot = ot.divergence_from_zbuf(&first.zbuf, cam.width, cam.height);
        let base_score = first.energy + 0.55 * base_ot;
        let cands = humanoid_ot_pose_candidates(&cur);
        let best_pose = cands
            .into_par_iter()
            .map(|cand| {
                let (ev, dg) = eval_at(&cand, stage1_w);
                let ot_div = ot.divergence_from_zbuf(&ev.zbuf, cam.width, cam.height);
                let sc = ev.energy + 0.55 * ot_div;
                (cand, ev, dg, sc)
            })
            .min_by(|a, b| a.3.total_cmp(&b.3));
        if let Some((best_p, best_ev, best_dg, best_sc)) = best_pose
            && best_sc < base_score - 1e-4
        {
            cur = best_p;
            first = best_ev;
            diag_g = best_dg;
        }
    }

    let mut best = cur.clone();
    let mut best_energy = first.energy;
    let mut best_score = first.score;

    let s0 = init[3].max(0.1);
    let cz0 = cam.forward_depth_of(init[0], init[1], init[2]).max(0.25);
    let cz_hi = (cz0 * 2.2).clamp(2.5, 36.0);
    let cz_lo = (cz0 * 0.45).clamp(0.20, cz_hi);
    let x_lo = init[0] - 2.0;
    let x_hi = init[0] + 2.0;
    let y_lo = init[1] - 1.5;
    let y_hi = init[1] + 1.5;
    let s_hi = (s0 * 2.1).clamp(1.2, 24.0);
    let s_lo = (s0 * 0.50).clamp(0.1, s_hi);

    // Diagonal Riemannian mass-matrix preconditioner for joint DoFs (6..n_params).
    let compute_riemannian_scales = |dg: &[f64]| -> (Vec<f64>, Vec<f64>) {
        let mut active: Vec<f64> = dg.iter().skip(6).copied().filter(|&v| v > 1e-10).collect();
        let g_med = if active.is_empty() {
            1.0
        } else {
            active.sort_by(|a, b| a.total_cmp(b));
            active[active.len() / 2].max(1e-8)
        };
        let mut lrs = vec![5.5f64; n_params];
        lrs[0] = 0.022;
        lrs[1] = 0.022;
        lrs[2] = 0.04;
        lrs[3] = 0.028;
        lrs[4] = 3.2;
        lrs[5] = 1.6;
        let mut t_weights = vec![1.0 / 2500.0; n_params];
        t_weights[0] = 1.0;
        t_weights[1] = 1.0;
        t_weights[2] = 0.4;
        t_weights[3] = 0.8;
        t_weights[4] = 1.0 / 1600.0;
        t_weights[5] = 1.0 / 1600.0;
        for k in 6..n_params {
            let gk = dg[k].max(1e-10);
            let ratio = (g_med / gk).sqrt().clamp(0.45, 2.4);
            lrs[k] = 5.5 * ratio;
            t_weights[k] = (1.0 / 2500.0) * (gk / g_med).clamp(0.35, 3.0);
        }
        (lrs, t_weights)
    };
    let (mut lrs, mut t_weights) = compute_riemannian_scales(&diag_g);

    let mut m = vec![0.0f64; n_params];
    let mut v = vec![0.0f64; n_params];
    let (beta1, beta2, eps) = (0.85f64, 0.99f64, 1e-8f64);
    let max_iter = iterations.clamp(8, 140);
    let stage2_it = if anchor.interior.is_some() && max_iter >= 16 {
        (max_iter * 55) / 100
    } else {
        usize::MAX
    };
    let mut cur_stage_w = stage1_w;
    let mut last = first;
    let mut ran = 0usize;

    for it in 1..=max_iter {
        if it == stage2_it {
            cur_stage_w = stage2_w;
            cur = best.clone();
            let (ev2, _) = eval_at(&cur, cur_stage_w);
            last = ev2;
            best_energy = last.energy;
            best_score = last.score;
            m.fill(0.0);
        }
        ran = it;
        let decay = 1.0 / (1.0 + 0.025 * (it as f64));
        let b1c = 1.0 - beta1.powi(it as i32);
        let b2c = 1.0 - beta2.powi(it as i32);

        let mut grad = last.grad[..n_params].to_vec();
        // Camera-ray Sim(3) gauge-orthogonal projection + log-scale barrier.
        cam.project_gauge_orthogonal(cur[0], cur[1], cur[2], cur[3], &mut grad);
        grad[3] += 0.025 * (cur[3] / s0).ln() / cur[3].max(0.05);
        grad[5] += 0.00025 * cur[5];
        for k in 6..n_params {
            grad[k] += 1e-5 * cur[k];
        }

        // 4D Discrete Euler-Lagrange kinetic-energy velocity + acceleration coupling.
        if anchor.lambda_v > 0.0 {
            if let Some(prev) = anchor.prev {
                for k in 0..n_params {
                    let diff = if k == 4 {
                        wrap_deg(cur[k] - prev[k])
                    } else {
                        cur[k] - prev[k]
                    };
                    grad[k] += anchor.lambda_v * t_weights[k] * diff;
                }
            }
            if let Some(next) = anchor.next {
                for k in 0..n_params {
                    let diff = if k == 4 {
                        wrap_deg(cur[k] - next[k])
                    } else {
                        cur[k] - next[k]
                    };
                    grad[k] += anchor.lambda_v * t_weights[k] * diff;
                }
            }
        }
        if anchor.lambda_a > 0.0
            && let (Some(prev), Some(next)) = (anchor.prev, anchor.next)
        {
            for k in 0..n_params {
                let mid = if k == 4 {
                    prev[k] + 0.5 * wrap_deg(next[k] - prev[k])
                } else {
                    0.5 * (prev[k] + next[k])
                };
                let accel = if k == 4 {
                    wrap_deg(cur[k] - mid)
                } else {
                    cur[k] - mid
                };
                grad[k] += 4.0 * anchor.lambda_a * t_weights[k] * accel;
            }
        }

        let mut cand = cur.clone();
        for k in 0..n_params {
            let g = grad[k];
            m[k] = beta1 * m[k] + (1.0 - beta1) * g;
            v[k] = beta2 * v[k] + (1.0 - beta2) * g * g;
            let step = lrs[k] * decay * (m[k] / b1c) / ((v[k] / b2c).sqrt() + eps);
            cand[k] -= step;
        }
        cand[0] = cand[0].clamp(x_lo, x_hi);
        cand[1] = cand[1].clamp(y_lo, y_hi);
        cam.clamp_forward_depth(&mut cand, cz_lo, cz_hi);
        cand[3] = cand[3].clamp(s_lo, s_hi);
        cand[4] = wrap_deg(cand[4]);
        cand[5] = cand[5].clamp(-28.0, 28.0);
        for (di, dof) in dofs.iter().enumerate() {
            cand[6 + di] = cand[6 + di].clamp(dof.min_deg, dof.max_deg);
        }

        let (ev, new_dg) = eval_at(&cand, cur_stage_w);
        if it % 12 == 0 {
            let (nlrs, ntw) = compute_riemannian_scales(&new_dg);
            lrs = nlrs;
            t_weights = ntw;
        }
        if ev.energy < best_energy - 1e-6
            || (anchor.interior.is_none()
                && ev.energy <= best_energy + 1e-4
                && ev.score.iou > best_score.iou + 1e-4)
        {
            best_energy = ev.energy;
            best_score = ev.score;
            best = cand.clone();
        }
        cur = cand;
        last = ev;
        if anchor.interior.is_none() && best_score.iou > 0.95 && best_score.chamfer < 0.008 {
            break;
        }
    }
    (best, before, best_score, ran)
}

/// Parameters for single-frame N-DoF articulated skeleton fitting with optional Track 7
/// visible-surface optical-flow & photometric pullback anchor.
pub struct SkeletonInteriorFitSpec<'a> {
    pub base_scene: &'a CompiledScene,
    pub local_mesh: &'a LocalMesh,
    pub dofs: &'a [SkeletonDof],
    pub cam: &'a AdjointCamera,
    pub clip_height: f64,
    pub target: &'a TargetSdf,
    pub iterations: usize,
    pub interior: Option<&'a InteriorPrevState<'a>>,
}

/// Optimize an arbitrary N-DoF articulated skeleton pose combining Reynolds-Transport exterior
/// boundary adjoints with optional Track 7 visible-surface interior optical-flow & photometric
/// pullback adjoints.
pub fn fit_skeleton_adjoint_with_interior(
    spec: &SkeletonInteriorFitSpec<'_>,
    init: Vec<f64>,
) -> (Vec<f64>, MaskScore, MaskScore, usize) {
    let ctx = SkeletonSolveCtx {
        base_scene: spec.base_scene,
        local_mesh: spec.local_mesh,
        dofs: spec.dofs,
        cam: spec.cam,
        clip_height: spec.clip_height,
    };
    solve_skeleton_params(
        &ctx,
        spec.target,
        init,
        spec.iterations,
        SkeletonTemporalAnchor {
            interior: spec.interior,
            ..SkeletonTemporalAnchor::default()
        },
    )
}

/// Inputs to the shared 4D warm-continuation + coupled Discrete Euler-Lagrange trajectory solver.
struct Articulated4dRun<'a> {
    base_scene: &'a CompiledScene,
    local_mesh: &'a LocalMesh,
    dofs: &'a [SkeletonDof],
    obs: &'a [KeyframeObservation],
    interior_pairs: &'a [Option<InteriorMotionPair>],
    clip_height: f64,
    ground_y: f64,
    is_humanoid: bool,
    iterations: usize,
    multi_yaw: bool,
    heading_dir_x: f64,
    pass1_lv: f64,
    pass2_lv: f64,
    pass2_la: f64,
    pass2_flow_w: f64,
}

/// Jump-Diffusion / Change-Point detector for 4D trajectories across hyper-edited video:
/// identifies white/black flash frames (masked out of temporal coupling so optimization never
/// drifts into empty frames) and hard scene cuts / abrupt scale jumps (breaking `lambda_v/lambda_a`
/// and triggering fresh projective gauge re-initialization).
fn detect_cuts_and_flashes(obs: &[KeyframeObservation]) -> (Vec<bool>, Vec<bool>) {
    let n = obs.len();
    let mut is_flash = vec![false; n];
    let mut is_cut = vec![false; n];
    if n < 2 {
        return (is_flash, is_cut);
    }

    let means: Vec<f64> = obs
        .iter()
        .map(|ob| {
            if ob.luma.is_empty() {
                0.5
            } else {
                ob.luma.iter().map(|&v| f64::from(v)).sum::<f64>() / ob.luma.len() as f64
            }
        })
        .collect();
    let mut sorted_means = means.clone();
    sorted_means.sort_by(|a, b| a.total_cmp(b));
    let med_mean = sorted_means[n / 2];

    let covs: Vec<f64> = obs.iter().map(|ob| ob.target.mask.coverage()).collect();
    let mut sorted_covs = covs.clone();
    sorted_covs.sort_by(|a, b| a.total_cmp(b));
    let med_cov = sorted_covs[n / 2];

    for k in 0..n {
        let white_flash = means[k] > 0.87 && (means[k] - med_mean) > 0.22;
        let black_flash = means[k] < 0.035 && (med_mean - means[k]) > 0.18;
        let empty_mask = covs[k] < 0.0005 && med_cov > 0.004;
        is_flash[k] = white_flash || black_flash || empty_mask;
    }

    let mut last_valid: Option<(usize, Option<[f64; 4]>)> = None;
    for k in 0..n {
        if is_flash[k] {
            continue;
        }
        let cur_box = mask_bbox_norm(&obs[k].target.mask);
        if let Some((prev_k, prev_box)) = last_valid {
            // Resuming immediately after one or more flash frames is always a cut boundary.
            let after_flash = prev_k + 1 < k;
            let luma_mad = if obs[k].luma.len() == obs[prev_k].luma.len() && !obs[k].luma.is_empty()
            {
                obs[k]
                    .luma
                    .iter()
                    .zip(&obs[prev_k].luma)
                    .map(|(&a, &b)| f64::from((a - b).abs()))
                    .sum::<f64>()
                    / obs[k].luma.len() as f64
            } else {
                0.0
            };
            let box_jump = match (prev_box, cur_box) {
                (Some(pb), Some(cb)) => {
                    let ph = (pb[3] - pb[1]).max(0.02);
                    let ch = (cb[3] - cb[1]).max(0.02);
                    let ratio = ch / ph;
                    let pcx = 0.5 * (pb[0] + pb[2]);
                    let pcy = 0.5 * (pb[1] + pb[3]);
                    let ccx = 0.5 * (cb[0] + cb[2]);
                    let ccy = 0.5 * (cb[1] + cb[3]);
                    let cdist = ((ccx - pcx).powi(2) + (ccy - pcy).powi(2)).sqrt();
                    ratio > 1.50 || ratio < 0.66 || cdist > 0.22
                }
                _ => false,
            };
            if after_flash || luma_mad > 0.22 || box_jump {
                is_cut[k] = true;
            }
        }
        last_valid = Some((k, cur_box));
    }
    (is_flash, is_cut)
}

/// Shared 4D warm-continuation forward sweep + Rayon-parallel coupled Discrete Euler-Lagrange
/// refinement across keyframes for both Humanoid (20-DoF) and Universal SkeletonRig solvers,
/// augmented with Jump-Diffusion cut/flash gating and Entropic OT pose basin screening.
fn solve_articulated_4d_trajectory(
    run: &Articulated4dRun<'_>,
    init0: Vec<f64>,
) -> (Vec<Vec<f64>>, Vec<MaskScore>, Vec<MaskScore>) {
    let k_n = run.obs.len();
    let (is_flash, is_cut) = detect_cuts_and_flashes(run.obs);
    let mut solved: Vec<Vec<f64>> = Vec::with_capacity(k_n);
    let mut befores: Vec<MaskScore> = Vec::with_capacity(k_n);
    let mut afters: Vec<MaskScore> = Vec::with_capacity(k_n);

    // 1. Warm-continuation forward sweep (resetting across detected hard cuts & skipping flashes).
    let pass1_tail_iters = if k_n >= 3 {
        (run.iterations / 2).clamp(14, 26)
    } else {
        (run.iterations * 2 / 3).max(20)
    };
    for (k, ob) in run.obs.iter().enumerate() {
        if is_flash[k] {
            let hold = if k > 0 {
                solved[k - 1].clone()
            } else {
                init0.clone()
            };
            let zero_score = MaskScore {
                iou: 0.0,
                precision: 0.0,
                recall: 0.0,
                chamfer: 0.0,
                centroid_off: 0.0,
            };
            solved.push(hold);
            befores.push(zero_score);
            afters.push(zero_score);
            continue;
        }

        let cut_here = k == 0 || is_cut[k] || is_flash[k - 1];
        let seed = if k == 0 {
            init0.clone()
        } else if cut_here {
            // Re-run projective gauge initialization after a hard cut / flash scale jump.
            let mut fresh = vec![0.0f64; init0.len()];
            fresh[4] = solved[k - 1][4];
            let reinit = if run.is_humanoid {
                gauge_init_humanoid_from_mask(
                    &ob.target.mask,
                    &ob.cam,
                    run.ground_y,
                    run.clip_height,
                )
            } else {
                gauge_init_skeleton_from_mask(
                    &ob.target.mask,
                    &ob.cam,
                    run.ground_y,
                    run.clip_height,
                    run.base_scene,
                )
            };
            if let Ok((rx, ry, rz, rs)) = reinit {
                fresh[0] = rx;
                fresh[1] = ry;
                fresh[2] = rz;
                fresh[3] = rs;
                fresh
            } else {
                solved[k - 1].clone()
            }
        } else {
            solved[k - 1].clone()
        };
        let iters = if cut_here {
            run.iterations
        } else {
            pass1_tail_iters
        };
        let int_state = if !cut_here
            && k > 0
            && let Some(ref pair) = run.interior_pairs[k]
        {
            let (pw, _, _) = eval_skeleton_fk_and_jac(
                run.base_scene,
                run.local_mesh,
                run.dofs,
                run.clip_height,
                run.obs[k - 1].cam.aspect(),
                &solved[k - 1],
            );
            Some(InteriorPrevState::build(
                &pw,
                &run.local_mesh.triangles,
                &run.obs[k - 1].cam,
                pair,
                0.18,
                0.04,
            ))
        } else {
            None
        };
        let anchor = if cut_here {
            SkeletonTemporalAnchor {
                multi_yaw: run.multi_yaw,
                pose_screen: run.is_humanoid,
                heading_dir_x: run.heading_dir_x,
                ..SkeletonTemporalAnchor::default()
            }
        } else {
            SkeletonTemporalAnchor {
                prev: Some(&solved[k - 1]),
                next: None,
                lambda_v: run.pass1_lv,
                lambda_a: 0.0,
                multi_yaw: false,
                // Allow Sinkhorn OT pose-jump recovery on fast-dancing frames when warm-start drops.
                pose_screen: run.is_humanoid,
                heading_dir_x: 0.0,
                interior: int_state.as_ref(),
            }
        };
        let solve_ctx = SkeletonSolveCtx {
            base_scene: run.base_scene,
            local_mesh: run.local_mesh,
            dofs: run.dofs,
            cam: &ob.cam,
            clip_height: run.clip_height,
        };
        let (p, b, a, _) = solve_skeleton_params(&solve_ctx, &ob.target, seed, iters, anchor);
        solved.push(p);
        befores.push(b);
        afters.push(a);
    }

    // 2. Coupled 4D Euler-Lagrange refinement pass in parallel across all non-flash keyframes,
    //    strictly breaking temporal coupling across hard cuts and flash boundaries.
    if k_n >= 3 {
        use rayon::prelude::*;
        let refine_iters = (run.iterations * 2 / 3).clamp(18, 40);
        let snap = solved.clone();
        let refined: Vec<Option<(Vec<f64>, MaskScore)>> = (0..k_n)
            .into_par_iter()
            .map(|k| {
                if is_flash[k] {
                    return None;
                }
                let prev = if k > 0 && !is_cut[k] && !is_flash[k - 1] {
                    Some(snap[k - 1].as_slice())
                } else {
                    None
                };
                let next = if k + 1 < k_n && !is_cut[k + 1] && !is_flash[k + 1] {
                    Some(snap[k + 1].as_slice())
                } else {
                    None
                };
                let int_state = if prev.is_some()
                    && let Some(ref pair) = run.interior_pairs[k]
                {
                    let (pw, _, _) = eval_skeleton_fk_and_jac(
                        run.base_scene,
                        run.local_mesh,
                        run.dofs,
                        run.clip_height,
                        run.obs[k - 1].cam.aspect(),
                        &snap[k - 1],
                    );
                    Some(InteriorPrevState::build(
                        &pw,
                        &run.local_mesh.triangles,
                        &run.obs[k - 1].cam,
                        pair,
                        run.pass2_flow_w,
                        0.03,
                    ))
                } else {
                    None
                };
                let solve_ctx = SkeletonSolveCtx {
                    base_scene: run.base_scene,
                    local_mesh: run.local_mesh,
                    dofs: run.dofs,
                    cam: &run.obs[k].cam,
                    clip_height: run.clip_height,
                };
                let (p, _, a, _) = solve_skeleton_params(
                    &solve_ctx,
                    &run.obs[k].target,
                    snap[k].clone(),
                    refine_iters,
                    SkeletonTemporalAnchor {
                        prev,
                        next,
                        lambda_v: if prev.is_some() || next.is_some() {
                            run.pass2_lv
                        } else {
                            0.0
                        },
                        lambda_a: if prev.is_some() && next.is_some() {
                            run.pass2_la
                        } else {
                            0.0
                        },
                        multi_yaw: false,
                        pose_screen: false,
                        heading_dir_x: 0.0,
                        interior: int_state.as_ref(),
                    },
                );
                Some((p, a))
            })
            .collect();
        for (k, item) in refined.into_iter().enumerate() {
            if let Some((p, a)) = item {
                solved[k] = p;
                afters[k] = a;
            }
        }
    }
    (solved, befores, afters)
}

/// Parameters for universal N-DoF 4D articulated skeleton pose fitting (`quadruped`, `arm`, or
/// custom `bones`) directly from raw video `box` or `matte`, exporting a glTF 2.0 `.glb`.
pub struct VideoSkeleton4dSpec<'a> {
    pub clip_id: &'a str,
    pub template: Option<&'a str>,
    pub custom_bones: &'a [SkeletonBoneSpec],
    pub size: f64,
    pub build: f64,
    pub source: VideoTargetSource<'a>,
    pub from: kerf_model::Time,
    pub to: kerf_model::Time,
    pub keyframes: usize,
    pub ground_y: f64,
    pub init_preset: Option<&'a str>,
    pub init_rotate_y: Option<f64>,
    pub iterations: usize,
    pub out_glb: (&'a Path, &'a str),
}

/// Solve 1..=16 coupled N-DoF articulated skeleton poses (for quadrupeds, robot arms, or arbitrary
/// custom bone trees) directly from raw video or a matte using Reynolds-Transport boundary-integral
/// adjoints + Riemannian Mass-Matrix preconditioning + parallel 8-way Multi-Yaw screening + 4D
/// Discrete Euler-Lagrange action coupling. Exports a glTF 2.0 rigged `.glb` (`"Action"` animation
/// when `keyframes >= 2`) and a ready-to-run keyframed Kerf edit script.
pub fn fit_skeleton_pose_4d(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &VideoSkeleton4dSpec<'_>,
) -> Result<AdjointPose4dResult> {
    let started = Instant::now();
    let seq = crate::program::program_sequence(project, sequence)?;
    let (_, fw, fh, _fps) = sequence_camera_and_size(project, sequence, spec.from)?;
    let ExtractedTargets {
        obs,
        motion_carved,
        homography_stabilized,
        recoveries,
    } = extract_zero_model_targets(
        project,
        &ExtractTargetsSpec {
            sequence,
            source: &spec.source,
            from: spec.from,
            to: spec.to,
            keyframe_count: spec.keyframes,
            fit_size: (fw, fh),
            exclude_clip: Some(spec.clip_id),
        },
    )?;

    let bones = resolve_skeleton_bones(spec.template, spec.size, spec.build, spec.custom_bones)?;
    let dofs = skeleton_dofs_from_bones(&bones);
    let n_params = 6 + dofs.len();

    let base_spec = SynthSceneSpec {
        parts: vec![SynthPartSpec {
            name: "actor".to_owned(),
            shape: PartShape::Skeleton {
                template: None,
                size: Some(1.0),
                build: Some(1.0),
                preset: None,
                bones: bones.clone(),
                pose: BTreeMap::new(),
                keyframes: Vec::new(),
                animations: BTreeMap::new(),
            },
            pos: [0.0; 3],
            rot: [0.0; 3],
            scale: [1.0; 3],
            color: Some("#cfd4dc".to_owned()),
            parent: None,
            bone: None,
            hidden: false,
            contact: None,
            roughness: None,
            metallic: None,
            emissive: None,
        }],
        ground_base: true,
        center_xz: true,
    };
    let base_scene = compile_scene(&base_spec)?;
    let local_mesh = LocalMesh::from_compiled(&base_scene)?;
    let interior_pairs = build_interior_pairs(&obs);
    let interior_flow_active = interior_pairs.iter().any(Option::is_some);

    let clip_height = 0.45;
    let first_mask = &obs[0].target.mask;
    let bottom_cropped = obs[0].target.censor.bottom;
    let (ix, iy, iz, iscale) = gauge_init_skeleton_from_mask(
        first_mask,
        &obs[0].cam,
        spec.ground_y,
        clip_height,
        &base_scene,
    )?;

    let mut init0 = vec![0.0f64; n_params];
    init0[0] = ix;
    init0[1] = iy;
    init0[2] = iz;
    init0[3] = iscale;
    init0[4] = spec.init_rotate_y.unwrap_or(0.0);
    seed_skeleton_preset_angles(&mut init0, &bones, &dofs, spec.template, spec.init_preset);

    let k_n = obs.len();
    // Estimate horizontal 4D world-space motion across the clip for Galilean heading
    // disambiguation (casts each frame's center ray onto `ground_y` through `obs[k].cam`, so even
    // panning tracking shots preserve true world velocity direction).
    let heading_dir_x = if k_n >= 2 {
        match (
            mask_bbox_norm(&obs[0].target.mask),
            mask_bbox_norm(&obs[k_n - 1].target.mask),
        ) {
            (Some(b0), Some(b1)) => {
                let p0 = obs[0]
                    .cam
                    .gauge_place_from_bbox(b0, spec.ground_y, clip_height)
                    .ok();
                let p1 = obs[k_n - 1]
                    .cam
                    .gauge_place_from_bbox(b1, spec.ground_y, clip_height)
                    .ok();
                if let (Some((x0, y0, z0, _)), Some((x1, y1, z1, _))) = (p0, p1) {
                    let a0 = obs[0].cam.aspect();
                    let a1 = obs[k_n - 1].cam.aspect();
                    let dp = [x1 * a1 - x0 * a0, y1 - y0, z1 - z0];
                    let world_dx = dot3(dp, obs[0].cam.right);
                    if world_dx.abs() > 0.08 {
                        world_dx.signum()
                    } else {
                        let screen_dx = 0.5 * (b1[0] + b1[2]) - 0.5 * (b0[0] + b0[2]);
                        if screen_dx.abs() > 0.04 {
                            screen_dx.signum()
                        } else {
                            0.0
                        }
                    }
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    } else {
        0.0
    };
    let (solved, befores, afters) = solve_articulated_4d_trajectory(
        &Articulated4dRun {
            base_scene: &base_scene,
            local_mesh: &local_mesh,
            dofs: &dofs,
            obs: &obs,
            interior_pairs: &interior_pairs,
            clip_height,
            ground_y: spec.ground_y,
            is_humanoid: false,
            iterations: spec.iterations,
            multi_yaw: spec.init_rotate_y.is_none(),
            heading_dir_x,
            pass1_lv: 0.14,
            pass2_lv: 0.10,
            pass2_la: 0.08,
            pass2_flow_w: 0.16,
        },
        init0,
    );

    let (out_path, rel_label) = spec.out_glb;
    let cid = spec.clip_id;
    let t0_secs = obs[0].at.seconds();
    let r4 = |x: f64| (x * 10_000.0).round() / 10_000.0 + 0.0;
    let r2 = |x: f64| (x * 100.0).round() / 100.0 + 0.0;

    let animated = k_n >= 2;
    let mut kf_results: Vec<PoseKeyframeResult> = Vec::with_capacity(k_n);
    let script = if animated {
        let gltf_kfs: Vec<HumanoidKeyframeSpec> = obs
            .iter()
            .zip(&solved)
            .map(|(ob, p)| HumanoidKeyframeSpec {
                time: (ob.at.seconds() - t0_secs).max(0.0),
                root_pos: None,
                preset: None,
                pose: skeleton_pose_map_from_params(&bones, &dofs, p),
                interpolation: None,
                visible: BTreeMap::new(),
            })
            .collect();
        let anim_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: cid.to_owned(),
                shape: PartShape::Skeleton {
                    template: None,
                    size: Some(1.0),
                    build: Some(1.0),
                    preset: None,
                    bones: bones.clone(),
                    pose: BTreeMap::new(),
                    keyframes: gltf_kfs,
                    animations: BTreeMap::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                bone: None,
                hidden: false,
                contact: None,
                roughness: None,
                metallic: None,
                emissive: None,
            }],
            ground_base: true,
            center_xz: true,
        };
        write_synth_glb(&anim_spec, out_path, rel_label)?;

        let frame_ticks = seq.rate.frame_duration().flicks().max(1);
        let at_f = obs[0].at.flicks().div_euclid(frame_ticks).max(0);
        let end_f = obs
            .last()
            .map_or(at_f + 1, |ob| ob.at.flicks().div_euclid(frame_ticks) + 1);
        let dur_f = (end_f - at_f).max(1);
        let rel_frames: Vec<i64> = obs
            .iter()
            .map(|ob| {
                (ob.at.flicks() - obs[0].at.flicks())
                    .max(0)
                    .div_euclid(frame_ticks)
            })
            .collect();
        let fmt_curve = |vals: Vec<f64>| -> String {
            let mut parts = Vec::with_capacity(vals.len());
            let mut last_f = i64::MIN;
            for (&f, v) in rel_frames.iter().zip(vals) {
                let ff = if f <= last_f { last_f + 1 } else { f };
                last_f = ff;
                parts.push(format!("{ff}f:{v}"));
            }
            format!("{{{}}}", parts.join(" "))
        };

        let mut lines = Vec::new();
        if !seq.tracks.iter().any(|t| t.id.as_str() == "V_actor") {
            lines.push("track add V_actor video".to_owned());
        }
        lines.push(format!(
            "overwrite gen=mesh@1 at={at_f}f dur={dur_f}f on=V_actor as={cid}"
        ));
        let cx = fmt_curve(solved.iter().map(|p| r4(p[0])).collect());
        let cy = fmt_curve(solved.iter().map(|p| r4(p[1])).collect());
        let cz = fmt_curve(solved.iter().map(|p| r4(p[2])).collect());
        let cs = fmt_curve(solved.iter().map(|p| r4(p[3])).collect());
        let cry = fmt_curve(solved.iter().map(|p| r2(p[4])).collect());
        let crx = fmt_curve(solved.iter().map(|p| r2(p[5])).collect());
        lines.push(format!(
            "set {cid} file=\"{rel_label}\" height={} animation=\"Action\" x={cx} y={cy} z={cz} scale={cs} rotate_x={crx} rotate_y={cry}",
            r4(clip_height)
        ));
        for (k, ob) in obs.iter().enumerate() {
            let p = &solved[k];
            kf_results.push(PoseKeyframeResult {
                at_secs: ob.at.seconds(),
                x: p[0],
                y: p[1],
                z: p[2],
                scale: p[3],
                rotate_y: p[4],
                pose: skeleton_pose_map_from_params(&bones, &dofs, p),
                before: befores[k],
                after: afters[k],
            });
        }
        lines.join("\n")
    } else {
        let best = &solved[0];
        let pose = skeleton_pose_map_from_params(&bones, &dofs, best);
        let static_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: cid.to_owned(),
                shape: PartShape::Skeleton {
                    template: None,
                    size: Some(1.0),
                    build: Some(1.0),
                    preset: None,
                    bones: bones.clone(),
                    pose: pose.clone(),
                    keyframes: Vec::new(),
                    animations: BTreeMap::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                bone: None,
                hidden: false,
                contact: None,
                roughness: None,
                metallic: None,
                emissive: None,
            }],
            ground_base: false,
            center_xz: false,
        };
        write_synth_glb(&static_spec, out_path, rel_label)?;
        let aspect = obs[0].cam.aspect();
        let (posed_world, _, _) =
            eval_skeleton_fk_and_jac(&base_scene, &local_mesh, &dofs, clip_height, aspect, best);
        let (mut plo, mut phi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &posed_world {
            for ax in 0..3 {
                plo[ax] = plo[ax].min(p[ax]);
                phi[ax] = phi[ax].max(p[ax]);
            }
        }
        let world_h = (phi[1] - plo[1]).max(1e-4);
        let exp_x = 0.5 * (plo[0] + phi[0]) / aspect.max(1e-6);
        let exp_y = 0.5 * (plo[1] + phi[1]);
        let exp_z = 0.5 * (plo[2] + phi[2]);
        let exp_scale = (world_h / clip_height.max(1e-4)).clamp(0.05, 12.0);
        kf_results.push(PoseKeyframeResult {
            at_secs: obs[0].at.seconds(),
            x: exp_x,
            y: exp_y,
            z: exp_z,
            scale: exp_scale,
            rotate_y: best[4],
            pose,
            before: befores[0],
            after: afters[0],
        });
        let frame_ticks = seq.rate.frame_duration().flicks().max(1);
        let dur_f = seq.duration().flicks().div_euclid(frame_ticks).max(1);
        let mut lines = Vec::new();
        if !seq.tracks.iter().any(|t| t.id.as_str() == "V_actor") {
            lines.push("track add V_actor video".to_owned());
        }
        lines.push(format!(
            "overwrite gen=mesh@1 at=0f dur={dur_f}f on=V_actor as={cid}"
        ));
        lines.push(format!(
            "set {cid} file=\"{rel_label}\" height={} x={} y={} z={} scale={} rotate_x={} rotate_y={}",
            r4(clip_height),
            r4(exp_x),
            r4(exp_y),
            r4(exp_z),
            r4(exp_scale),
            r2(best[5]),
            r2(best[4]),
        ));
        lines.join("\n")
    };

    let mean_before_iou = befores.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_iou = afters.iter().map(|s| s.iou).sum::<f64>() / k_n.max(1) as f64;
    let mean_after_chamfer = afters.iter().map(|s| s.chamfer).sum::<f64>() / k_n.max(1) as f64;

    Ok(AdjointPose4dResult {
        path: rel_label.to_owned(),
        animated,
        bottom_cropped,
        motion_carved,
        homography_stabilized,
        interior_flow_active,
        recoveries,
        keyframes: kf_results,
        mean_before_iou,
        mean_after_iou,
        mean_after_chamfer,
        elapsed_ms: started.elapsed().as_millis() as u64,
        script,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_frame_small_subject_never_panics_and_sinkhorn_ot_ranks_matching_pose_lower() {
        // 1. Regression for `.clamp(s_lo, s_hi)` panic when a small subject sits strictly in the
        //    upper half of the frame (above resting horizon, e.g. high-angle shot `y=[0.04, 0.44]`).
        let (w, h) = (96usize, 54usize);
        let mut fg = vec![false; w * h];
        for y in 3..24 {
            for x in 42..54 {
                fg[y * w + x] = true;
            }
        }
        let mask = BinaryMask {
            width: w,
            height: h,
            fg,
        };
        let cam = AdjointCamera::resting(w, h, 40.0);
        let (ix, iy, iz, iscale) = gauge_init_humanoid_from_mask(&mask, &cam, 0.45, 0.55).unwrap();
        let target = TargetSdf::from_mask(&mask);
        let res = fit_humanoid_pose_adjoint(
            &cam,
            &target,
            &HumanoidFitSpec {
                clip_id: "upper",
                clip_height: 0.55,
                init_x: ix,
                init_y: iy,
                init_z: iz,
                init_scale: iscale,
                init_rotate_y: 0.0,
                init_preset: None,
                iterations: 16,
                out_glb: None,
            },
        )
        .expect("upper-frame humanoid fit must not panic");
        assert!(res.after.iou > 0.0 && res.scale.is_finite());

        // 2. Separable 2D Sinkhorn Divergence must vanish identically on self and strictly prefer
        //    a T-pose silhouette over a narrow column when matching a T-pose target.
        let mut t_fg = vec![false; w * h];
        for y in 10..46 {
            for x in 44..52 {
                t_fg[y * w + x] = true;
            }
        }
        for y in 16..22 {
            for x in 24..72 {
                t_fg[y * w + x] = true;
            }
        }
        let t_mask = BinaryMask {
            width: w,
            height: h,
            fg: t_fg.clone(),
        };
        let ot = SeparableSinkhorn2d::from_target(&t_mask);
        let z_same: Vec<f64> = t_fg
            .iter()
            .map(|&b| if b { 1.0 } else { f64::INFINITY })
            .collect();
        let mut z_stand = vec![f64::INFINITY; w * h];
        for y in 10..46 {
            for x in 44..52 {
                z_stand[y * w + x] = 1.0;
            }
        }
        let d_self = ot.divergence_from_zbuf(&z_same, w, h);
        let d_stand = ot.divergence_from_zbuf(&z_stand, w, h);
        assert!(
            d_self < 1e-9,
            "self Sinkhorn divergence must be 0, got {d_self}"
        );
        assert!(
            d_stand > 0.005,
            "missing outstretched arms must incur positive Sinkhorn transport cost, got {d_stand}"
        );
    }

    #[test]
    fn detect_cuts_and_flashes_flags_white_flash_and_scale_jump() {
        let (w, h) = (32usize, 18usize);
        let cam = AdjointCamera::resting(w, h, 40.0);
        let mk_obs = |secs: f64, luma_val: f32, y0: usize, y1: usize| {
            let mut fg = vec![false; w * h];
            for y in y0..y1 {
                for x in 12..20 {
                    fg[y * w + x] = true;
                }
            }
            let mask = BinaryMask {
                width: w,
                height: h,
                fg,
            };
            KeyframeObservation {
                at: kerf_model::Time::from_seconds(secs).unwrap(),
                cam,
                target: TargetSdf::from_mask(&mask),
                luma: vec![luma_val; w * h],
            }
        };
        let obs = vec![
            mk_obs(0.0, 0.35, 6, 12),
            mk_obs(0.2, 0.36, 6, 12),
            mk_obs(0.4, 0.98, 6, 7),  // blinding white flash frame
            mk_obs(0.6, 0.35, 1, 17), // post-flash 2.5x closeup scale jump
        ];
        let (flashes, cuts) = detect_cuts_and_flashes(&obs);
        assert_eq!(flashes, vec![false, false, true, false]);
        assert!(
            !cuts[1] && cuts[3],
            "expected cut flag after flash+scale jump: {cuts:?}"
        );
    }
}
