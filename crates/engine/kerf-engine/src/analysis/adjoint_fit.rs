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

use crate::analysis::proxy::{euclidean_dt, score_masks, BinaryMask, MaskScore};
use crate::analysis::synth::{
    compile_scene, euler_deg_to_quat, write_synth_glb, CompiledScene, PartShape, SynthPartSpec,
    SynthSceneSpec, HUMANOID_JOINTS,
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

    pub fn aspect(&self) -> f64 {
        self.width as f64 / self.height.max(1) as f64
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

/// Precomputed exact signed Euclidean Distance Field of a target binary silhouette.
#[derive(Clone, Debug)]
pub struct TargetSdf {
    pub width: usize,
    pub height: usize,
    /// Clamped signed distance in pixels (`< 0` inside target, `> 0` outside target).
    pub phi: Vec<f64>,
    pub mask: BinaryMask,
}

impl TargetSdf {
    pub fn from_mask(mask: &BinaryMask) -> Self {
        let (w, h) = (mask.width, mask.height);
        let edges = mask.boundary();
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
        }
    }

    /// Bilinearly sample the signed distance field at subpixel coordinates `(u, v)`.
    #[inline]
    pub fn sample(&self, u: f64, v: f64) -> f64 {
        let x = (u - 0.5).clamp(0.0, (self.width.saturating_sub(1)) as f64);
        let y = (v - 0.5).clamp(0.0, (self.height.saturating_sub(1)) as f64);
        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let tx = x - x0 as f64;
        let ty = y - y0 as f64;
        let p00 = self.phi[y0 * self.width + x0];
        let p10 = self.phi[y0 * self.width + x1];
        let p01 = self.phi[y1 * self.width + x0];
        let p11 = self.phi[y1 * self.width + x1];
        let top = p00 + tx * (p10 - p00);
        let bot = p01 + tx * (p11 - p01);
        top + ty * (bot - top)
    }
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
        let min_x = a[0].min(b[0]).min(c[0]).floor().max(0.0) as usize;
        let max_x = a[0].max(b[0]).max(c[0]).ceil().min((w - 1) as f64) as usize;
        let min_y = a[1].min(b[1]).min(c[1]).floor().max(0.0) as usize;
        let max_y = a[1].max(b[1]).max(c[1]).ceil().min((h - 1) as f64) as usize;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let iz0 = 1.0 / a[2];
        let iz1 = 1.0 / b[2];
        let iz2 = 1.0 / c[2];
        for py in min_y..=max_y {
            let sy = py as f64 + 0.5;
            let row = py * w;
            for px in min_x..=max_x {
                let sx = px as f64 + 0.5;
                let w0 = ((c[0] - b[0]) * (sy - b[1]) - (c[1] - b[1]) * (sx - b[0])) * inv_area;
                let w1 = ((a[0] - c[0]) * (sy - c[1]) - (a[1] - c[1]) * (sx - c[0])) * inv_area;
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
            }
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

    // 3. Exact Reynolds Transport boundary integral over visible outer silhouette edges.
    //    For every triangle edge belonging to the winning frontmost triangle `ti`, sample along
    //    the projected 2D segment; accumulate wherever the outward normal steps into background
    //    while the inward normal remains inside `ti`.
    let mut grad = vec![0.0; n_params];
    let mut screen_jac: Vec<Option<([f64; 3], [f64; 3])>> = Vec::with_capacity(world_verts.len());
    for &p in world_verts {
        screen_jac.push(cam.project_jacobian(p));
    }

    let is_bg = |u: f64, v: f64| -> bool {
        let ix = u.floor() as isize;
        let iy = v.floor() as isize;
        if ix < 0 || iy < 0 || ix >= w as isize || iy >= h as isize {
            return true;
        }
        tbuf[iy as usize * w + ix as usize] == NO_TRI
    };
    let owns_pixel = |u: f64, v: f64, ti: u32| -> bool {
        let ix = u.floor() as isize;
        let iy = v.floor() as isize;
        if ix < 0 || iy < 0 || ix >= w as isize || iy >= h as isize {
            return false;
        }
        tbuf[iy as usize * w + ix as usize] == ti
    };

    for (ti, &[ia, ib, ic]) in triangles.iter().enumerate() {
        let (Some(pa), Some(pb), Some(pc)) =
            (proj[ia as usize], proj[ib as usize], proj[ic as usize])
        else {
            continue;
        };
        let area = (pb[0] - pa[0]) * (pc[1] - pa[1]) - (pb[1] - pa[1]) * (pc[0] - pa[0]);
        if area.abs() < 1e-6 {
            continue;
        }
        let sign = if area > 0.0 { 1.0 } else { -1.0 };
        let edges = [
            (ia as usize, ib as usize, pa, pb),
            (ib as usize, ic as usize, pb, pc),
            (ic as usize, ia as usize, pc, pa),
        ];
        for (va, vb, p0, p1) in edges {
            let ex = p1[0] - p0[0];
            let ey = p1[1] - p0[1];
            let edge_len = ex.hypot(ey);
            if edge_len < 0.25 {
                continue;
            }
            // Outward 2D unit normal in screen (X right, Y down) coordinates.
            let nx = sign * ey / edge_len;
            let ny = -sign * ex / edge_len;
            let (Some((dua, dva)), Some((dub, dvb))) = (screen_jac[va], screen_jac[vb]) else {
                continue;
            };
            // Subpixel midpoint quadrature along the edge (~1 sample per pixel of edge length).
            let samples = (edge_len.ceil() as usize).clamp(1, 32);
            let ds = edge_len / samples as f64;
            let base_a = va * n_params;
            let base_b = vb * n_params;
            for s_idx in 0..samples {
                let s = (s_idx as f64 + 0.5) / samples as f64;
                let su = p0[0] + s * ex;
                let sv = p0[1] + s * ey;
                if su < -1.0 || sv < -1.0 || su > w as f64 + 1.0 || sv > h as f64 + 1.0 {
                    continue;
                }
                // True visible outer silhouette iff outward side is background and inward side
                // belongs to this exact winning frontmost triangle (no internal edge or double count).
                let out_bg = is_bg(su + 0.75 * nx, sv + 0.75 * ny);
                if !out_bg {
                    continue;
                }
                let in_own = owns_pixel(su - 0.75 * nx, sv - 0.75 * ny, ti as u32);
                if !in_own {
                    continue;
                }
                let phi_s = target.sample(su, sv);
                let coeff = norm * ds * phi_s;
                let wa = 1.0 - s;
                let wb = s;
                // Chain rule: (dp/dtheta . n) = (nx * du/dX + ny * dv/dX) . dX/dtheta
                let g_a = [
                    nx * dua[0] + ny * dva[0],
                    nx * dua[1] + ny * dva[1],
                    nx * dua[2] + ny * dva[2],
                ];
                let g_b = [
                    nx * dub[0] + ny * dvb[0],
                    nx * dub[1] + ny * dvb[1],
                    nx * dub[2] + ny * dvb[2],
                ];
                for k in 0..n_params {
                    let da = dverts_dtheta[base_a + k];
                    let db = dverts_dtheta[base_b + k];
                    let vn = wa * dot3(g_a, da) + wb * dot3(g_b, db);
                    grad[k] += coeff * vn;
                }
            }
        }
    }

    ReynoldsEval {
        energy,
        grad,
        mask,
        score,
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

/// Optimize a 7-DoF rigid pose (`x, y, z, scale, rotate_x, rotate_y, rotation`) of `mesh` against
/// `target` via Reynolds-Transport analytical boundary-integral gradients + Adam.
pub fn fit_rigid_adjoint(
    mesh: &LocalMesh,
    cam: &AdjointCamera,
    target: &TargetSdf,
    opts: &RigidFitOptions<'_>,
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

    let eval_at = |pose: RigidPose7| -> ReynoldsEval {
        let (w, j) = pose_mesh_7dof(mesh, clip_height, aspect, pose);
        eval_reynolds_adjoint(&w, &j, 7, &mesh.triangles, cam, target)
    };

    let first = eval_at(init);
    let before = first.score;
    let before_energy = first.energy;

    let mut cur = init.to_array();
    let mut best_pose = cur;
    let mut best_energy = before_energy;
    let mut best_score = before;

    // Per-parameter Adam learning rates scaled to physical parameter magnitudes.
    let lrs = [
        0.025,                                   // x (frame widths)
        0.025,                                   // y (frame heights)
        0.06,                                    // z (frame heights)
        0.04,                                    // scale
        if allow_tilt_roll { 3.5 } else { 0.0 }, // rotate_x (deg)
        4.5,                                     // rotate_y (deg)
        if allow_tilt_roll { 3.5 } else { 0.0 }, // rotation (deg)
    ];
    let mut m = [0.0f64; 7];
    let mut v = [0.0f64; 7];
    let (beta1, beta2, eps) = (0.85f64, 0.99f64, 1e-8f64);

    let mut last_eval = first;
    let mut ran = 0usize;
    for it in 1..=max_iter {
        ran = it;
        let decay = 1.0 / (1.0 + 0.03 * (it as f64));
        let b1_corr = 1.0 - beta1.powi(it as i32);
        let b2_corr = 1.0 - beta2.powi(it as i32);

        let mut step = [0.0f64; 7];
        for k in 0..7 {
            if lrs[k] == 0.0 {
                continue;
            }
            let g = last_eval.grad[k];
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
        // Keep physical parameter bounds sane.
        cand[0] = cand[0].clamp(-2.5, 2.5);
        cand[1] = cand[1].clamp(-2.0, 2.0);
        cand[2] = cand[2].clamp(-0.6, 20.0);
        cand[3] = cand[3].clamp(0.08, 12.0);
        cand[4] = cand[4].clamp(-85.0, 85.0);
        cand[6] = cand[6].clamp(-180.0, 180.0);

        let ev = eval_at(RigidPose7::from_array(cand));
        let improved = ev.energy < best_energy - 1e-6
            || (ev.energy <= best_energy + 1e-4 && ev.score.iou > best_score.iou + 1e-4);
        if improved {
            best_energy = ev.energy;
            best_score = ev.score;
            best_pose = cand;
        }
        cur = cand;
        last_eval = ev;
        if best_score.iou > 0.965 && best_score.chamfer < 0.006 {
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

fn pose_map_from_params(params: &[f64; POSE_N_PARAMS]) -> BTreeMap<String, [f64; 3]> {
    let mut map: BTreeMap<String, [f64; 3]> = BTreeMap::new();
    for (di, &(j_idx, axis, _, _)) in POSE_DOFS.iter().enumerate() {
        let entry = map
            .entry(HUMANOID_JOINTS[j_idx].to_owned())
            .or_insert([0.0, 0.0, 0.0]);
        entry[axis] = (params[6 + di] * 100.0).round() / 100.0;
    }
    map
}

/// Forward kinematics + exact analytical kinematic-chain Jacobians for the 20-DoF humanoid rig.
///
/// For any vertex `v` skinned to joint `j` and any ancestor joint `k` rotating around world axis
/// `a_k` through world pivot `o_k`, the exact derivative is `dv / dalpha_k = a_k × (v - o_k)`.
fn eval_humanoid_fk_and_jac(
    base_scene: &CompiledScene,
    local_mesh: &LocalMesh,
    clip_height: f64,
    aspect: f64,
    params: &[f64; POSE_N_PARAMS],
) -> (Vec<[f64; 3]>, Vec<[f64; 3]>) {
    let n_joints = base_scene.joints.len();
    let mut local_euler = vec![[0.0f64; 3]; n_joints];
    for (di, &(j_idx, axis, _, _)) in POSE_DOFS.iter().enumerate() {
        if j_idx < n_joints {
            local_euler[j_idx][axis] = params[6 + di];
        }
    }

    // 1. Forward kinematics in glTF Y-up space.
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

    // 2. Compute normalization matching `LocalMesh::from_compiled` (rest height & midpoint).
    let (lo, hi) = (base_scene.bounds_min, base_scene.bounds_max);
    let gltf_mid = [
        0.5 * (lo[0] + hi[0]),
        0.5 * (lo[1] + hi[1]),
        0.5 * (lo[2] + hi[2]),
    ];
    let tall = (hi[1] - lo[1]).max(1e-6);

    // Map any glTF Y-up point to Kerf normalized clip-local space `[x, -y, -z]` centered & scaled.
    let to_kerf_local = |g: [f64; 3]| -> [f64; 3] {
        [
            (g[0] - gltf_mid[0]) / tall,
            -(g[1] - gltf_mid[1]) / tall,
            -(g[2] - gltf_mid[2]) / tall,
        ]
    };

    // Global placement params: [x, y, z, scale, root_yaw_deg, root_pitch_deg]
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

    // Precompute joint pivots & rotation axes in final Kerf world space for each of the 14 DoFs.
    let mut dof_pivot_world = [[0.0f64; 3]; 14];
    let mut dof_axis_world = [[0.0f64; 3]; 14];
    for (di, &(j_idx, axis, _, _)) in POSE_DOFS.iter().enumerate() {
        let piv_local = to_kerf_local(world_p[j_idx]);
        let piv_rot = kerf_rotate(piv_local, rx, ry, 0.0);
        dof_pivot_world[di] = [
            piv_rot[0] * s + tx,
            piv_rot[1] * s + py,
            piv_rot[2] * s + pz,
        ];
        // Local rotation axis in glTF space for intrinsic/extrinsic Euler q = qz * qy * qx:
        //   Z (axis 2): e_z in parent frame
        //   Y (axis 1): qz * e_y in parent frame
        //   X (axis 0): qz * qy * e_x in parent frame
        let le = local_euler[j_idx];
        let qz = euler_deg_to_quat([0.0, 0.0, le[2]]);
        let qy = euler_deg_to_quat([0.0, le[1], 0.0]);
        let e_parent = match axis {
            2 => [0.0, 0.0, 1.0],
            1 => quat_rot3(qz, [0.0, 1.0, 0.0]),
            _ => quat_rot3(quat_mul4(qz, qy), [1.0, 0.0, 0.0]),
        };
        let a_gltf = quat_rot3(parent_q[j_idx], e_parent);
        // Flip glTF->Kerf ([+x, -y, -z], a proper 180° rotation about X, det = +1, so axes map directly!).
        let a_kerf = [a_gltf[0], -a_gltf[1], -a_gltf[2]];
        dof_axis_world[di] = kerf_rotate(a_kerf, rx, ry, 0.0);
    }

    // Ancestor bitmask per joint so checking `is_ancestor(dof_joint, vert_joint)` is O(1).
    let mut anc_mask = vec![0u32; n_joints];
    for (i, slot) in anc_mask.iter_mut().enumerate().take(n_joints) {
        let mut cur = Some(i);
        while let Some(u) = cur {
            *slot |= 1u32 << u;
            cur = base_scene.joints[u].parent;
        }
    }

    // 3. Skin every vertex and emit exact analytical 20-DoF world Jacobians.
    let raw_positions = &base_scene.parts[0].positions;
    let n_verts = local_mesh.points.len();
    let mut world = Vec::with_capacity(n_verts);
    let mut jac = vec![[0.0f64; 3]; n_verts * POSE_N_PARAMS];

    for vi in 0..n_verts {
        let j_idx = (local_mesh.vertex_joint[vi] as usize).min(n_joints - 1);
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

        let base = vi * POSE_N_PARAMS;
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
        for (di, &(dof_j, _, _, _)) in POSE_DOFS.iter().enumerate() {
            if (mask & (1u32 << dof_j)) != 0 {
                let dv = cross3(dof_axis_world[di], sub3(wpos, dof_pivot_world[di]));
                jac[base + 6 + di] = [dv[0] * d2r, dv[1] * d2r, dv[2] * d2r];
            }
        }
    }

    (world, jac)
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
    let init_place = (
        spec.init_x,
        spec.init_y,
        spec.init_z,
        spec.init_scale,
        spec.init_rotate_y,
    );
    let init_preset = spec.init_preset;
    let iterations = spec.iterations;
    let out_glb = spec.out_glb;
    let started = Instant::now();
    let aspect = cam.aspect();
    // Compile neutral T/bind humanoid skeleton once for fast in-memory FK skinning.
    let base_spec = SynthSceneSpec {
        parts: vec![SynthPartSpec {
            name: "actor".to_owned(),
            shape: PartShape::Humanoid {
                height: Some(1.75),
                build: Some(1.0),
                preset: None,
                pose: BTreeMap::new(),
                keyframes: Vec::new(),
            },
            pos: [0.0; 3],
            rot: [0.0; 3],
            scale: [1.0; 3],
            color: Some("#cfd4dc".to_owned()),
            parent: None,
            contact: None,
        }],
        ground_base: true,
        center_xz: true,
    };
    let base_scene = compile_scene(&base_spec)?;
    let local_mesh = LocalMesh::from_compiled(&base_scene)?;

    let mut cur = [0.0f64; POSE_N_PARAMS];
    cur[0] = init_place.0;
    cur[1] = init_place.1;
    cur[2] = init_place.2;
    cur[3] = init_place.3.max(0.1);
    cur[4] = init_place.4;
    cur[5] = 0.0;

    // Seed initial angles from optional preset if named.
    if let Some(preset_name) = init_preset {
        let seeded_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: "seed".to_owned(),
                shape: PartShape::Humanoid {
                    height: Some(1.75),
                    build: Some(1.0),
                    preset: Some(preset_name.to_owned()),
                    pose: BTreeMap::new(),
                    keyframes: Vec::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: None,
                parent: None,
                contact: None,
            }],
            ground_base: true,
            center_xz: true,
        };
        let _ = seeded_spec; // preset hints can also be set via joint priors below
        match preset_name.trim().to_ascii_lowercase().as_str() {
            "sit" | "sitting" => {
                cur[6 + 10] = -85.0;
                cur[6 + 11] = 85.0;
                cur[6 + 12] = -85.0;
                cur[6 + 13] = 85.0;
            }
            "wave" => {
                cur[6 + 7] = -135.0;
                cur[6 + 8] = -25.0;
                cur[6 + 9] = -30.0;
            }
            "crouch" => {
                cur[6] = 20.0;
                cur[6 + 10] = -60.0;
                cur[6 + 11] = 100.0;
                cur[6 + 12] = -60.0;
                cur[6 + 13] = 100.0;
            }
            _ => {}
        }
    }

    let eval_at = |p: &[f64; POSE_N_PARAMS]| -> ReynoldsEval {
        let (w, j) = eval_humanoid_fk_and_jac(&base_scene, &local_mesh, clip_height, aspect, p);
        eval_reynolds_adjoint(&w, &j, POSE_N_PARAMS, &local_mesh.triangles, cam, target)
    };

    let first = eval_at(&cur);
    let before = first.score;
    let mut best = cur;
    let mut best_energy = first.energy;
    let mut best_score = before;

    let mut lrs = [0.0f64; POSE_N_PARAMS];
    lrs[0] = 0.02;
    lrs[1] = 0.02;
    lrs[2] = 0.05;
    lrs[3] = 0.03;
    lrs[4] = 3.0;
    lrs[5] = 1.5;
    for slot in lrs.iter_mut().skip(6) {
        *slot = 5.0;
    }

    let mut m = [0.0f64; POSE_N_PARAMS];
    let mut v = [0.0f64; POSE_N_PARAMS];
    let (beta1, beta2, eps) = (0.85f64, 0.99f64, 1e-8f64);
    let max_iter = iterations.clamp(10, 140);
    let mut last = first;
    let mut ran = 0usize;

    for it in 1..=max_iter {
        ran = it;
        let decay = 1.0 / (1.0 + 0.025 * (it as f64));
        let b1c = 1.0 - beta1.powi(it as i32);
        let b2c = 1.0 - beta2.powi(it as i32);

        let mut cand = cur;
        for k in 0..POSE_N_PARAMS {
            // Mild L2 pose prior keeps unconstrained joints neutral.
            let reg = if k >= 6 { 1e-5 * cur[k] } else { 0.0 };
            let g = last.grad[k] + reg;
            m[k] = beta1 * m[k] + (1.0 - beta1) * g;
            v[k] = beta2 * v[k] + (1.0 - beta2) * g * g;
            let step = lrs[k] * decay * (m[k] / b1c) / ((v[k] / b2c).sqrt() + eps);
            cand[k] -= step;
        }
        cand[0] = cand[0].clamp(-2.0, 2.0);
        cand[1] = cand[1].clamp(-1.5, 1.5);
        cand[2] = cand[2].clamp(-0.5, 18.0);
        cand[3] = cand[3].clamp(0.1, 10.0);
        cand[5] = cand[5].clamp(-35.0, 35.0);
        for (di, &(_, _, lo_deg, hi_deg)) in POSE_DOFS.iter().enumerate() {
            cand[6 + di] = cand[6 + di].clamp(lo_deg, hi_deg);
        }

        let ev = eval_at(&cand);
        if ev.energy < best_energy - 1e-6
            || (ev.energy <= best_energy + 1e-4 && ev.score.iou > best_score.iou + 1e-4)
        {
            best_energy = ev.energy;
            best_score = ev.score;
            best = cand;
        }
        cur = cand;
        last = ev;
        if best_score.iou > 0.95 && best_score.chamfer < 0.008 {
            break;
        }
    }

    let pose = pose_map_from_params(&best);
    // Compute exact posed rest bounding box to compensate `kerf-compose`'s `mesh::fit`
    // recentering/height-normalization so the exported `.glb` lands pixel-exact on `after`.
    let (mut exp_x, mut exp_y, mut exp_z, mut exp_scale) = (best[0], best[1], best[2], best[3]);
    let written_rel = if let Some((out_path, rel_label)) = out_glb {
        let final_spec = SynthSceneSpec {
            parts: vec![SynthPartSpec {
                name: clip_id.to_owned(),
                shape: PartShape::Humanoid {
                    height: Some(1.75),
                    build: Some(1.0),
                    preset: None,
                    pose: pose.clone(),
                    keyframes: Vec::new(),
                },
                pos: [0.0; 3],
                rot: [0.0; 3],
                scale: [1.0; 3],
                color: Some("#cfd4dc".to_owned()),
                parent: None,
                contact: None,
            }],
            ground_base: false,
            center_xz: false,
        };
        let (final_scene, _) = write_synth_glb(&final_spec, out_path, rel_label)?;
        // Evaluate actual skinned rest vertices to find the posed bounding box `kerf-compose` sees.
        let (posed_world, _) =
            eval_humanoid_fk_and_jac(&base_scene, &local_mesh, clip_height, aspect, &best);
        let base_tall = (base_scene.bounds_max[1] - base_scene.bounds_min[1]).max(1e-6);
        let (mut plo, mut phi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &posed_world {
            for ax in 0..3 {
                plo[ax] = plo[ax].min(p[ax]);
                phi[ax] = phi[ax].max(p[ax]);
            }
        }
        let _ = final_scene;
        // World bbox center & height of the fitted humanoid in Kerf world coordinates.
        let world_h = (phi[1] - plo[1]).max(1e-4);
        exp_x = 0.5 * (plo[0] + phi[0]) / aspect.max(1e-6);
        exp_y = 0.5 * (plo[1] + phi[1]);
        exp_z = 0.5 * (plo[2] + phi[2]);
        exp_scale = (world_h / clip_height.max(1e-4)).clamp(0.05, 12.0);
        let _ = base_tall;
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
        .unwrap_or(39.597_75);
    let fit_h = 120u32;
    let fit_w = ((f64::from(seq.width.max(1)) * f64::from(fit_h) / f64::from(seq.height.max(1)))
        .round() as u32)
        .clamp(32, 320);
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
                        keyframes: Vec::new(),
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
                        contact: None,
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

/// Gauge-initialize from the matte's 2D silhouette box and solve a 20-DoF articulated humanoid
/// pose via Reynolds-Transport adjoint gradients, writing the fitted rigged `.glb`.
pub fn fit_humanoid_pose_adjoint_video(
    project: &kerf_model::Project,
    sequence: Option<&str>,
    spec: &VideoPoseFitSpec<'_>,
) -> Result<AdjointPoseResult> {
    let (cam, fw, fh, fps) = sequence_camera_and_size(project, sequence, spec.at)?;
    let mask = load_matte_mask_at(spec.matte_path, fw, fh, fps, spec.at.seconds())?;
    let bbox = mask_bbox_norm(&mask)
        .ok_or_else(|| EngineError::msg("matte frame is empty (no foreground pixels)"))?;
    let clip_height = 0.55;
    let fov = (0.5 * (fh as f64) / cam.focal_px).atan().to_degrees() * 2.0;
    let (ix, iy, iz, iscale) = crate::analysis::synth::gauge_place_from_bbox(
        bbox,
        cam.aspect(),
        fov,
        spec.ground_y,
        clip_height,
    )?;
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
