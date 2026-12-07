//! Sovereign 4D World core: exact camera-world bijection, multi-frame visibility-tested
//! projective UV atlas fusion with structure-tensor anisotropic PDE hole filling, Rank-2
//! view-dependent specular residual atlases, non-rigid deformed observations, Bounded Biharmonic
//! Weights ($\Delta^2 w_k = 0$) $K$-handle deformation cages, Order-2 Spherical Harmonics light
//! probes, and single-pass multi-object batch baking.
//!
//! All 3D quantities live in Kerf's canonical right-handed normalized world coordinates
//! (units of frame height `H = 1.0`, canvas width `W = aspect = width / height`,
//! `+X` right, `+Y` down, `+Z` away from the viewer), using [`kerf_geom::place::Camera::of`]
//! as the single source of truth so zero-edit re-renders obey exact geometric identity.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::f64::consts::FRAC_1_SQRT_2;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use kerf_geom::place::{Camera, Lens};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use kerf_media::error::{EngineError, Result};

/// Kerf camera keyframe in normalized frame coordinates (`gen=camera@1`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorldCameraKey {
    /// Horizontal camera offset in canvas widths.
    #[serde(default)]
    pub x: f64,
    /// Vertical camera offset in frame heights (`+Y` down).
    #[serde(default)]
    pub y: f64,
    /// Depth camera offset in frame heights (`+Z` forward into the scene).
    #[serde(default)]
    pub z: f64,
    /// Yaw in degrees (`+pan` turns camera right).
    #[serde(default)]
    pub pan: f64,
    /// Pitch in degrees (`+tilt` tilts camera up).
    #[serde(default)]
    pub tilt: f64,
    /// Roll in degrees (clockwise about forward axis).
    #[serde(default)]
    pub roll: f64,
    /// Vertical field of view in degrees (defaults to Kerf's resting 40°).
    #[serde(default = "default_fov")]
    pub fov: f64,
}

const fn default_fov() -> f64 {
    Camera::RESTING_FOV
}

impl Default for WorldCameraKey {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            pan: 0.0,
            tilt: 0.0,
            roll: 0.0,
            fov: Camera::RESTING_FOV,
        }
    }
}

fn valid_aspect(aspect: f64) -> f64 {
    if aspect.is_finite() && aspect > 1e-6 {
        aspect
    } else {
        16.0 / 9.0
    }
}

impl WorldCameraKey {
    /// Construct the exact Kerf [`Camera`] in normalized frame-height world coordinates
    /// (`width = aspect`, `height = 1.0`).
    pub fn to_kerf_camera(self, aspect: f64) -> Camera {
        let aspect = valid_aspect(aspect);
        let lens = Lens {
            at: [self.x, self.y, self.z],
            tilt: self.tilt,
            pan: self.pan,
            roll: self.roll,
            fov: self.fov.clamp(1.0, 170.0),
        };
        Camera::of(&lens, (aspect, 1.0), None)
    }

    /// Project a world-space point `p` (frame heights) to normalized image UV `(u, v) ∈ [0, 1]²`
    /// and forward camera depth `ahead > 0`. Returns `None` if behind the near plane.
    pub fn project_world(self, p: [f64; 3], aspect: f64) -> Option<(f64, f64, f64)> {
        let aspect = valid_aspect(aspect);
        let cam = self.to_kerf_camera(aspect);
        project_with_camera(&cam, p, aspect)
    }

    /// Exact algebraic inverse of [`Self::project_world`]: unproject normalized UV `(u, v)` at
    /// positive forward camera depth `ahead` back into Kerf world coordinates.
    pub fn unproject_pixel(self, u: f64, v: f64, ahead: f64, aspect: f64) -> [f64; 3] {
        let aspect = valid_aspect(aspect);
        let cam = self.to_kerf_camera(aspect);
        unproject_with_camera(&cam, u, v, ahead, aspect)
    }
}

#[inline]
pub fn project_with_camera(cam: &Camera, p: [f64; 3], aspect: f64) -> Option<(f64, f64, f64)> {
    let d = sub3(p, cam.eye);
    let ahead = dot3(d, cam.forward);
    if !(ahead > 1e-9 && ahead.is_finite()) {
        return None;
    }
    let sx = cam.center.0 + cam.focal * dot3(d, cam.right) / ahead;
    let sy = cam.center.1 + cam.focal * dot3(d, cam.down) / ahead;
    let u = sx / aspect.max(1e-9);
    let v = sy;
    if !(u.is_finite() && v.is_finite()) {
        return None;
    }
    Some((u, v, ahead))
}

#[inline]
pub fn unproject_with_camera(cam: &Camera, u: f64, v: f64, ahead: f64, aspect: f64) -> [f64; 3] {
    let rx = (u * aspect - cam.center.0) / cam.focal.max(1e-9);
    let ry = (v - cam.center.1) / cam.focal.max(1e-9);
    let dir = [
        cam.forward[0] + rx * cam.right[0] + ry * cam.down[0],
        cam.forward[1] + rx * cam.right[1] + ry * cam.down[1],
        cam.forward[2] + rx * cam.right[2] + ry * cam.down[2],
    ];
    [
        cam.eye[0] + ahead * dir[0],
        cam.eye[1] + ahead * dir[1],
        cam.eye[2] + ahead * dir[2],
    ]
}

/// Exact glTF Y-up centering & placement matching `kerf-compose`'s `Mesh::fitted` (`gltf.rs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GltfWorldPlacement {
    /// Centered glTF Y-up, Z-toward vertices (`[x - mid_x, -(y - mid_y), -(z - mid_z)]`).
    pub gltf_positions: Vec<[f32; 3]>,
    /// World-space AABB center in Kerf frame heights.
    pub mid_world: [f64; 3],
    /// World-space `tall` metric height matching `gltf::Read::fit_bounds()`.
    pub tall_world: f64,
    /// World-space AABB `[min, max]`.
    pub bbox_min: [f64; 3],
    pub bbox_max: [f64; 3],
}

/// Convert world-space Kerf vertices (`+X` right, `+Y` down, `+Z` away) into centered glTF Y-up
/// vertices plus the exact `(mid_world, tall_world)` placement parameters such that Kerf's
/// `gen=mesh@1` (`x = mid_world[0]/aspect, y = mid_world[1], z = mid_world[2], height = tall_world`)
/// reproduces every vertex in world space to floating-point precision.
pub fn world_to_gltf_centered(world_positions: &[[f64; 3]]) -> GltfWorldPlacement {
    if world_positions.is_empty() {
        return GltfWorldPlacement {
            gltf_positions: Vec::new(),
            mid_world: [0.0; 3],
            tall_world: 1.0,
            bbox_min: [0.0; 3],
            bbox_max: [0.0; 3],
        };
    }
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for p in world_positions {
        for a in 0..3 {
            let v = if p[a].is_finite() { p[a] } else { 0.0 };
            lo[a] = lo[a].min(v);
            hi[a] = hi[a].max(v);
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
        size[0].max(size[2]).max(1e-6)
    };
    let gltf_positions = world_positions
        .iter()
        .map(|p| {
            let px = if p[0].is_finite() { p[0] } else { mid[0] };
            let py = if p[1].is_finite() { p[1] } else { mid[1] };
            let pz = if p[2].is_finite() { p[2] } else { mid[2] };
            [
                (px - mid[0]) as f32,
                -(py - mid[1]) as f32,
                -(pz - mid[2]) as f32,
            ]
        })
        .collect();
    GltfWorldPlacement {
        gltf_positions,
        mid_world: mid,
        tall_world: tall,
        bbox_min: lo,
        bbox_max: hi,
    }
}

/// Optional rigid transform $T = (R, t) \in SE(3)$ mapping a canonical object mesh vertex
/// `p_can` into world space at one frame observation: `p_w = R * p_can + t`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RigidFramePose {
    /// Row-major 3×3 rotation matrix in Kerf world space.
    pub r: [[f64; 3]; 3],
    /// Translation in Kerf world space (frame heights).
    pub t: [f64; 3],
}

impl Default for RigidFramePose {
    fn default() -> Self {
        Self {
            r: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            t: [0.0; 3],
        }
    }
}

impl RigidFramePose {
    #[inline]
    pub fn transform_point(&self, p: [f64; 3]) -> [f64; 3] {
        [
            self.r[0][0] * p[0] + self.r[0][1] * p[1] + self.r[0][2] * p[2] + self.t[0],
            self.r[1][0] * p[0] + self.r[1][1] * p[1] + self.r[1][2] * p[2] + self.t[1],
            self.r[2][0] * p[0] + self.r[2][1] * p[1] + self.r[2][2] * p[2] + self.t[2],
        ]
    }

    #[inline]
    pub fn transform_normal(&self, n: [f64; 3]) -> [f64; 3] {
        unit3([
            self.r[0][0] * n[0] + self.r[0][1] * n[1] + self.r[0][2] * n[2],
            self.r[1][0] * n[0] + self.r[1][1] * n[1] + self.r[1][2] * n[2],
            self.r[2][0] * n[0] + self.r[2][1] * n[1] + self.r[2][2] * n[2],
        ])
    }
}

/// One RGB video frame observation used to bake a multi-frame projective UV atlas.
#[derive(Clone, Debug)]
pub struct FrameObservation {
    pub width: u32,
    pub height: u32,
    /// Interleaved sRGB `u8` pixels (`width * height * 3`).
    pub rgb_u8: Vec<u8>,
    /// Camera pose at this observation frame.
    pub camera: WorldCameraKey,
    /// Optional rigid world motion of the object at this observation (identity when `None`).
    pub object_pose: Option<RigidFramePose>,
    /// Optional per-pixel validity mask (`width * height`; nonzero = valid to fuse).
    /// For background shells, foreground object masks should be set to `0` so foreground motion
    /// never contaminates the fused background clean plate.
    pub valid_mask: Option<Vec<u8>>,
    /// Optional per-vertex deformed world positions matching `positions.len()` at this frame
    /// (enables non-rigid multi-frame atlas fusion via deformed Z-buffer + projective pullback).
    pub deformed_positions: Option<Vec<[f64; 3]>>,
}

/// Configuration for [`bake_multiframe_uv_atlas`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AtlasBakeConfig {
    /// Treat open surface sheets as double-sided during view-angle weighting.
    #[serde(default = "default_true")]
    pub double_sided: bool,
    /// Relative self-occlusion depth tolerance (`ahead <= zbuf * (1 + rel) + abs`).
    #[serde(default = "default_depth_tol_rel")]
    pub depth_tol_rel: f64,
    /// Absolute self-occlusion depth tolerance in frame heights.
    #[serde(default = "default_depth_tol_abs")]
    pub depth_tol_abs: f64,
    /// Number of PDE diffusion sweeps for hole filling & UV gutter extension.
    #[serde(default = "default_pde_iters")]
    pub pde_iters: usize,
    /// Minimum view cosine threshold below which grazing samples are ignored.
    #[serde(default = "default_min_view_cos")]
    pub min_view_cos: f64,
    /// Use Structure-Tensor Anisotropic PDE inpainting (isophote-preserving tangent-ray seeding +
    /// maximum-principle-safe 8-neighbor anisotropic diffusion) when `true`, or isotropic BFS +
    /// Red-Black SOR Laplace (`\Delta A = 0`) when `false`.
    #[serde(default = "default_true")]
    pub anisotropic_inpaint: bool,
}

const fn default_true() -> bool {
    true
}
const fn default_depth_tol_rel() -> f64 {
    0.02
}
const fn default_depth_tol_abs() -> f64 {
    0.006
}
const fn default_pde_iters() -> usize {
    48
}
const fn default_min_view_cos() -> f64 {
    0.05
}

impl Default for AtlasBakeConfig {
    fn default() -> Self {
        Self {
            double_sided: true,
            depth_tol_rel: default_depth_tol_rel(),
            depth_tol_abs: default_depth_tol_abs(),
            pde_iters: default_pde_iters(),
            min_view_cos: default_min_view_cos(),
            anisotropic_inpaint: true,
        }
    }
}

/// Output of [`bake_multiframe_uv_atlas`].
#[derive(Clone, Debug)]
pub struct AtlasBakeResult {
    pub width: u32,
    pub height: u32,
    /// Interleaved sRGB `u8` RGB texels (`width * height * 3`), fully filled with zero black gutters.
    pub rgb_u8: Vec<u8>,
    /// Linear RGB texels (`width * height`) useful for downstream SH lighting estimation.
    pub linear_rgb: Vec<[f32; 3]>,
    /// Optional Rank-2 directional specular/Fresnel residual atlas (`width * height * 3` sRGB `u8`),
    /// normalized by `specular_gain`. `None` for diffuse scenes or static cameras so zero-edit
    /// identity is completely untouched.
    pub specular_rgb_u8: Option<Vec<u8>>,
    /// Peak linear RGB scale factor of `specular_rgb_u8` (`0.0` when `specular_rgb_u8` is `None`).
    pub specular_gain: f64,
    /// Dominant world-space light reflection direction for the Rank-2 specular lobe (`[0, 0, 0]`
    /// when inactive).
    pub specular_dir_world: [f64; 3],
    /// Fitted Blinn-Phong specular lobe exponent (`0.0` when inactive).
    pub specular_exponent: f64,
    /// Number of atlas texels covered by at least one UV triangle.
    pub total_mesh_texels: usize,
    /// Number of covered texels directly observed in at least one visibility-passing frame.
    pub observed_texels: usize,
    /// Number of covered texels synthesized via PDE hole filling.
    pub filled_texels: usize,
    /// Fraction `observed_texels / total_mesh_texels` in `[0, 1]`.
    pub observed_ratio: f64,
}

/// Compute area-weighted unit vertex normals in Kerf world space.
pub fn compute_vertex_normals(positions: &[[f64; 3]], triangles: &[[u32; 3]]) -> Vec<[f64; 3]> {
    let mut accum = vec![[0.0f64; 3]; positions.len()];
    for &[i0, i1, i2] in triangles {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= positions.len() || b >= positions.len() || c >= positions.len() {
            continue;
        }
        let e1 = sub3(positions[b], positions[a]);
        let e2 = sub3(positions[c], positions[a]);
        let fnrm = cross3(e1, e2);
        for idx in [a, b, c] {
            accum[idx][0] += fnrm[0];
            accum[idx][1] += fnrm[1];
            accum[idx][2] += fnrm[2];
        }
    }
    accum
        .into_iter()
        .map(|n| {
            let l = norm3(n);
            if l > 1e-12 && l.is_finite() {
                [n[0] / l, n[1] / l, n[2] / l]
            } else {
                [0.0, 0.0, -1.0]
            }
        })
        .collect()
}

/// Borrowed pre-linearized frame observation used internally by both [`bake_multiframe_uv_atlas`]
/// and [`run_world_bake_batch_spec`] so multi-object batches linearize RGB frames only once.
struct LinearObsRef<'a> {
    width: u32,
    height: u32,
    aspect: f64,
    cam: Camera,
    pose: RigidFramePose,
    linear_rgb: &'a [[f32; 3]],
    valid_mask: Option<&'a [u8]>,
    deformed_positions: Option<&'a [[f64; 3]]>,
}

/// Prepared observation with borrowed linear RGB, exact Kerf camera, optional deformed geometry,
/// and rasterized mesh depth buffer.
struct PreparedObs<'a> {
    width: usize,
    height: usize,
    cam: Camera,
    aspect: f64,
    pose: RigidFramePose,
    linear_rgb: &'a [[f32; 3]],
    valid_mask: Option<&'a [u8]>,
    deformed_positions: Option<&'a [[f64; 3]]>,
    deformed_normals: Option<Vec<[f64; 3]>>,
    zbuf: Vec<f32>,
}

/// Single visibility-passing multi-view observation of one UV texel.
#[derive(Clone, Copy)]
struct TexelSample {
    rgb: [f64; 3],
    weight: f64,
    view_dir: [f64; 3],
    normal: [f64; 3],
}

/// Sanitized tolerances for multi-frame projective atlas sampling.
#[derive(Clone, Copy)]
struct BakeTolerances {
    double_sided: bool,
    depth_tol_rel: f64,
    depth_tol_abs: f64,
    min_view_cos: f64,
}

/// Rasterize an exact floating-point camera depth buffer (`ahead` in frame heights) of the mesh
/// for self-occlusion rejection during multi-frame projective UV atlas baking.
fn rasterize_zbuffer(
    positions: &[[f64; 3]],
    triangles: &[[u32; 3]],
    pose: &RigidFramePose,
    cam: &Camera,
    width: usize,
    height: usize,
) -> Vec<f32> {
    let aspect = width as f64 / height.max(1) as f64;
    let w_f = width as f64;
    let h_f = height as f64;
    let projected: Vec<Option<(f64, f64, f64)>> = positions
        .iter()
        .map(|&p| {
            let pw = pose.transform_point(p);
            let (u, v, ahead) = project_with_camera(cam, pw, aspect)?;
            Some((u * w_f - 0.5, v * h_f - 0.5, ahead))
        })
        .collect();

    let mut zbuf = vec![f32::INFINITY; width * height];
    for &[i0, i1, i2] in triangles {
        let (Some(p0), Some(p1), Some(p2)) = (
            projected.get(i0 as usize).copied().flatten(),
            projected.get(i1 as usize).copied().flatten(),
            projected.get(i2 as usize).copied().flatten(),
        ) else {
            continue;
        };
        let min_x = p0.0.min(p1.0).min(p2.0).floor().max(0.0) as i64;
        let max_x = p0.0.max(p1.0).max(p2.0).ceil().min((width - 1) as f64) as i64;
        let min_y = p0.1.min(p1.1).min(p2.1).floor().max(0.0) as i64;
        let max_y = p0.1.max(p1.1).max(p2.1).ceil().min((height - 1) as f64) as i64;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let area = edge2d(p0.0, p0.1, p1.0, p1.1, p2.0, p2.1);
        if area.abs() < 1e-8 {
            continue;
        }
        let inv_area = 1.0 / area;
        let inv_z0 = 1.0 / p0.2;
        let inv_z1 = 1.0 / p1.2;
        let inv_z2 = 1.0 / p2.2;
        for py in min_y..=max_y {
            let y = py as f64;
            let row = py as usize * width;
            for px in min_x..=max_x {
                let x = px as f64;
                let w0 = edge2d(p1.0, p1.1, p2.0, p2.1, x, y) * inv_area;
                let w1 = edge2d(p2.0, p2.1, p0.0, p0.1, x, y) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 {
                    let inv_z = w0 * inv_z0 + w1 * inv_z1 + w2 * inv_z2;
                    if inv_z > 1e-9 {
                        let depth = (1.0 / inv_z) as f32;
                        let idx = row + px as usize;
                        if depth < zbuf[idx] {
                            zbuf[idx] = depth;
                        }
                    }
                }
            }
        }
    }
    zbuf
}

/// Borrowed canonical mesh geometry passed into [`bake_multiframe_uv_atlas`].
#[derive(Clone, Copy, Debug)]
pub struct AtlasMeshRef<'a> {
    pub positions: &'a [[f64; 3]],
    pub normals: Option<&'a [[f64; 3]]>,
    pub uvs: &'a [[f32; 2]],
    pub triangles: &'a [[u32; 3]],
}

/// Gather all visibility- and mask-passing multi-frame samples for one atlas texel.
fn sample_texel_observations(
    tri: [u32; 3],
    bary: [f64; 3],
    canon_positions: &[[f64; 3]],
    canon_normals: &[[f64; 3]],
    prepared: &[PreparedObs<'_>],
    tol: BakeTolerances,
    out: &mut Vec<TexelSample>,
) {
    out.clear();
    let [i0, i1, i2] = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
    let [b0, b1, b2] = bary;
    let p_can = [0, 1, 2].map(|a| {
        b0 * canon_positions[i0][a] + b1 * canon_positions[i1][a] + b2 * canon_positions[i2][a]
    });
    let n_can = unit3([0, 1, 2].map(|a| {
        b0 * canon_normals[i0][a] + b1 * canon_normals[i1][a] + b2 * canon_normals[i2][a]
    }));

    for prep in prepared {
        let (p_local, n_local) = if let (Some(dp), Some(dn)) =
            (prep.deformed_positions, prep.deformed_normals.as_deref())
        {
            let pd = [0, 1, 2].map(|a| b0 * dp[i0][a] + b1 * dp[i1][a] + b2 * dp[i2][a]);
            let nd = unit3([0, 1, 2].map(|a| b0 * dn[i0][a] + b1 * dn[i1][a] + b2 * dn[i2][a]));
            (pd, nd)
        } else {
            (p_can, n_can)
        };

        let p_w = prep.pose.transform_point(p_local);
        let mut n_w = prep.pose.transform_normal(n_local);
        let Some((u, v, ahead)) = project_with_camera(&prep.cam, p_w, prep.aspect) else {
            continue;
        };
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            continue;
        }
        let view_dir = unit3(sub3(prep.cam.eye, p_w));
        let raw_cos = dot3(n_w, view_dir);
        let facing = if tol.double_sided {
            if raw_cos < 0.0 {
                n_w = [-n_w[0], -n_w[1], -n_w[2]];
            }
            raw_cos.abs()
        } else {
            raw_cos
        };
        if facing < tol.min_view_cos {
            continue;
        }

        let ow = prep.width;
        let oh = prep.height;
        let fx = u * ow as f64 - 0.5;
        let fy = v * oh as f64 - 0.5;
        let ix = fx.round().clamp(0.0, (ow - 1) as f64) as usize;
        let iy = fy.round().clamp(0.0, (oh - 1) as f64) as usize;

        // Exact center-pixel Z-buffer self-occlusion test with grazing-angle slope bias:
        // blocks occluded rear surfaces near silhouettes.
        let z_ref = prep.zbuf[iy * ow + ix];
        let slope_tol = tol.depth_tol_rel + 0.02 * (1.0 - facing.clamp(0.0, 1.0));
        if z_ref.is_finite() && ahead > f64::from(z_ref) * (1.0 + slope_tol) + tol.depth_tol_abs {
            continue;
        }

        // 4-tap bilinear sampling with strict mask anti-bleed guard.
        let x0 = fx.floor().clamp(0.0, (ow - 1) as f64) as usize;
        let y0 = fy.floor().clamp(0.0, (oh - 1) as f64) as usize;
        let x1 = (x0 + 1).min(ow - 1);
        let y1 = (y0 + 1).min(oh - 1);
        if let Some(mask) = prep.valid_mask
            && (mask[y0 * ow + x0] == 0
                || mask[y0 * ow + x1] == 0
                || mask[y1 * ow + x0] == 0
                || mask[y1 * ow + x1] == 0)
        {
            continue;
        }

        let wx = (fx - x0 as f64).clamp(0.0, 1.0);
        let wy = (fy - y0 as f64).clamp(0.0, 1.0);
        let c00 = prep.linear_rgb[y0 * ow + x0];
        let c10 = prep.linear_rgb[y0 * ow + x1];
        let c01 = prep.linear_rgb[y1 * ow + x0];
        let c11 = prep.linear_rgb[y1 * ow + x1];
        let rgb = [0, 1, 2].map(|ch| {
            let top = f64::from(c00[ch]) * (1.0 - wx) + f64::from(c10[ch]) * wx;
            let bot = f64::from(c01[ch]) * (1.0 - wx) + f64::from(c11[ch]) * wx;
            top * (1.0 - wy) + bot * wy
        });

        // Weight prefers head-on, close-up observations with mild border taper.
        let border_u = u.min(1.0 - u).clamp(0.0, 0.05) / 0.05;
        let border_v = v.min(1.0 - v).clamp(0.0, 0.05) / 0.05;
        let border_w = 0.25 + 0.75 * border_u.min(border_v);
        let weight = (facing * facing * border_w) / (ahead * ahead + 0.05);
        if weight > 0.0 && weight.is_finite() {
            out.push(TexelSample {
                rgb,
                weight,
                view_dir,
                normal: n_w,
            });
        }
    }
}

/// Fuse multiple observed video frames onto a canonical fixed-topology UV atlas using:
/// 1. Exact Kerf `Camera::of` projection, optional non-rigid deformed vertex pullback, and
///    Z-buffer self-occlusion rejection,
/// 2. 4-tap validity-mask anti-bleed guard so moving foreground objects never contaminate a
///    background clean plate,
/// 3. Linear-light Huber consensus fusion + optional Rank-2 view-dependent Blinn-Phong specular
///    residual separation (activated only for multi-view orbits with angular spread > 3° and
///    significant directional specular energy, leaving diffuse/static zero-edit identity untouched),
/// 4. Structure-Tensor Anisotropic PDE inpainting (or isotropic BFS + SOR Laplace when
///    `config.anisotropic_inpaint == false`) filling occluded holes and UV seam gutters.
pub fn bake_multiframe_uv_atlas(
    mesh: AtlasMeshRef<'_>,
    observations: &[FrameObservation],
    atlas_w: u32,
    atlas_h: u32,
    config: AtlasBakeConfig,
) -> Result<AtlasBakeResult> {
    if observations.is_empty() {
        return Err(EngineError::msg(
            "bake_multiframe_uv_atlas requires at least one frame observation",
        ));
    }
    for (i, obs) in observations.iter().enumerate() {
        let expected_rgb = (obs.width as usize)
            .saturating_mul(obs.height as usize)
            .saturating_mul(3);
        if obs.width == 0 || obs.height == 0 || obs.rgb_u8.len() != expected_rgb {
            return Err(EngineError::msg(format!(
                "observation {i} rgb length {} != {}*{}*3",
                obs.rgb_u8.len(),
                obs.width,
                obs.height
            )));
        }
        if let Some(mask) = &obs.valid_mask {
            let expected_m = (obs.width as usize).saturating_mul(obs.height as usize);
            if mask.len() != expected_m {
                return Err(EngineError::msg(format!(
                    "observation {i} mask length {} != {}*{}",
                    mask.len(),
                    obs.width,
                    obs.height
                )));
            }
        }
        if let Some(dp) = &obs.deformed_positions
            && dp.len() != mesh.positions.len()
        {
            return Err(EngineError::msg(format!(
                "observation {i} deformed_positions length {} != mesh vertex count {}",
                dp.len(),
                mesh.positions.len()
            )));
        }
    }

    let srgb_lut = srgb_to_linear_lut();
    let linear_frames: Vec<Vec<[f32; 3]>> = observations
        .par_iter()
        .map(|obs| {
            obs.rgb_u8
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| {
                    [
                        srgb_lut[c[0] as usize],
                        srgb_lut[c[1] as usize],
                        srgb_lut[c[2] as usize],
                    ]
                })
                .collect()
        })
        .collect();

    let obs_refs: Vec<LinearObsRef<'_>> = observations
        .iter()
        .zip(&linear_frames)
        .map(|(obs, lin)| {
            let aspect = obs.width as f64 / obs.height as f64;
            LinearObsRef {
                width: obs.width,
                height: obs.height,
                aspect,
                cam: obs.camera.to_kerf_camera(aspect),
                pose: obs.object_pose.unwrap_or_default(),
                linear_rgb: lin.as_slice(),
                valid_mask: obs.valid_mask.as_deref(),
                deformed_positions: obs.deformed_positions.as_deref(),
            }
        })
        .collect();

    bake_multiframe_uv_atlas_linear(mesh, &obs_refs, atlas_w, atlas_h, config)
}

/// Core multi-frame UV atlas baker operating directly on pre-linearized frame buffers (shared by
/// [`bake_multiframe_uv_atlas`] and [`run_world_bake_batch_spec`]).
fn bake_multiframe_uv_atlas_linear(
    mesh: AtlasMeshRef<'_>,
    observations: &[LinearObsRef<'_>],
    atlas_w: u32,
    atlas_h: u32,
    config: AtlasBakeConfig,
) -> Result<AtlasBakeResult> {
    let positions = mesh.positions;
    let normals = mesh.normals;
    let uvs = mesh.uvs;
    let triangles = mesh.triangles;
    let tol = BakeTolerances {
        double_sided: config.double_sided,
        depth_tol_rel: if config.depth_tol_rel.is_finite() {
            config.depth_tol_rel.clamp(0.0, 1.0)
        } else {
            default_depth_tol_rel()
        },
        depth_tol_abs: if config.depth_tol_abs.is_finite() {
            config.depth_tol_abs.clamp(0.0, 10.0)
        } else {
            default_depth_tol_abs()
        },
        min_view_cos: if config.min_view_cos.is_finite() {
            config.min_view_cos.clamp(0.0, 1.0)
        } else {
            default_min_view_cos()
        },
    };
    let pde_iters = config.pde_iters.min(512);
    if atlas_w == 0 || atlas_h == 0 || atlas_w > 4096 || atlas_h > 4096 {
        return Err(EngineError::msg(format!(
            "atlas dimensions {atlas_w}x{atlas_h} out of valid range 1..=4096"
        )));
    }
    if positions.is_empty() || uvs.len() != positions.len() || triangles.is_empty() {
        return Err(EngineError::msg(
            "bake_multiframe_uv_atlas requires non-empty positions, matching uvs, and triangles",
        ));
    }
    if observations.is_empty() {
        return Err(EngineError::msg(
            "bake_multiframe_uv_atlas requires at least one frame observation",
        ));
    }

    let owned_normals: Vec<[f64; 3]>;
    let nrms: &[[f64; 3]] = match normals {
        Some(n) if n.len() == positions.len() => n,
        _ => {
            owned_normals = compute_vertex_normals(positions, triangles);
            &owned_normals
        }
    };

    // Prepare every observation in parallel: optional deformed normals + exact Z-buffer.
    let prepared: Vec<PreparedObs<'_>> = observations
        .par_iter()
        .map(|obs| {
            let def_pos = obs
                .deformed_positions
                .filter(|dp| dp.len() == positions.len());
            let active_positions = def_pos.unwrap_or(positions);
            let deformed_normals = def_pos.map(|dp| compute_vertex_normals(dp, triangles));
            let zbuf = rasterize_zbuffer(
                active_positions,
                triangles,
                &obs.pose,
                &obs.cam,
                obs.width as usize,
                obs.height as usize,
            );
            PreparedObs {
                width: obs.width as usize,
                height: obs.height as usize,
                cam: obs.cam,
                aspect: obs.aspect,
                pose: obs.pose,
                linear_rgb: obs.linear_rgb,
                valid_mask: obs.valid_mask,
                deformed_positions: def_pos,
                deformed_normals,
                zbuf,
            }
        })
        .collect();

    let aw = atlas_w as usize;
    let ah = atlas_h as usize;
    let npix = aw * ah;

    // Step 1: Rasterize UV triangles into texel ownership table (`tri_idx` + barycentric coords).
    let mut owner_tri = vec![u32::MAX; npix];
    let mut owner_bary = vec![[0.0f32; 3]; npix];

    for (ti, &[i0, i1, i2]) in triangles.iter().enumerate() {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= uvs.len() || b >= uvs.len() || c >= uvs.len() {
            continue;
        }
        let p0 = (
            f64::from(uvs[a][0]) * aw as f64 - 0.5,
            f64::from(uvs[a][1]) * ah as f64 - 0.5,
        );
        let p1 = (
            f64::from(uvs[b][0]) * aw as f64 - 0.5,
            f64::from(uvs[b][1]) * ah as f64 - 0.5,
        );
        let p2 = (
            f64::from(uvs[c][0]) * aw as f64 - 0.5,
            f64::from(uvs[c][1]) * ah as f64 - 0.5,
        );
        if !(p0.0.is_finite()
            && p0.1.is_finite()
            && p1.0.is_finite()
            && p1.1.is_finite()
            && p2.0.is_finite()
            && p2.1.is_finite())
        {
            continue;
        }
        let min_x = p0.0.min(p1.0).min(p2.0).floor().max(0.0) as i64;
        let max_x = p0.0.max(p1.0).max(p2.0).ceil().min((aw - 1) as f64) as i64;
        let min_y = p0.1.min(p1.1).min(p2.1).floor().max(0.0) as i64;
        let max_y = p0.1.max(p1.1).max(p2.1).ceil().min((ah - 1) as f64) as i64;
        if min_x > max_x || min_y > max_y {
            continue;
        }
        let area = edge2d(p0.0, p0.1, p1.0, p1.1, p2.0, p2.1);
        if area.abs() < 1e-8 {
            continue;
        }
        let inv_area = 1.0 / area;
        for ty in min_y..=max_y {
            let y = ty as f64;
            let row = ty as usize * aw;
            for tx in min_x..=max_x {
                let x = tx as f64;
                let w0 = edge2d(p1.0, p1.1, p2.0, p2.1, x, y) * inv_area;
                let w1 = edge2d(p2.0, p2.1, p0.0, p0.1, x, y) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 >= -1e-3 && w1 >= -1e-3 && w2 >= -1e-3 {
                    let idx = row + tx as usize;
                    if owner_tri[idx] == u32::MAX {
                        let cw0 = w0.max(0.0);
                        let cw1 = w1.max(0.0);
                        let cw2 = w2.max(0.0);
                        let s = (cw0 + cw1 + cw2).max(1e-12);
                        owner_tri[idx] = ti as u32;
                        owner_bary[idx] = [(cw0 / s) as f32, (cw1 / s) as f32, (cw2 / s) as f32];
                    }
                }
            }
        }
    }

    // Check multi-view angular spread to gate Rank-2 view-dependent specular estimation:
    // requires >= 3 observations and > 3° relative camera/object angular spread.
    let allow_specular =
        prepared.len() >= 3 && multi_view_angular_spread_deg(positions, &prepared) > 3.0;

    // Step 2a: Parallel multi-frame visibility-tested projection, Huber consensus fusion, and
    // reflected-ray specular peak accumulation.
    struct Pass2aOut {
        in_mesh: bool,
        rgb: [f32; 3],
        weight: f32,
        luma_spread: f32,
        refl_vec: [f64; 3],
        refl_weight: f64,
    }

    let baked_samples: Vec<Pass2aOut> = (0..npix)
        .into_par_iter()
        .map_init(
            || {
                (
                    Vec::<TexelSample>::with_capacity(prepared.len().min(32)),
                    Vec::<([f64; 3], f64)>::with_capacity(prepared.len().min(32)),
                )
            },
            |(samples, huber_buf), idx| {
                let ti = owner_tri[idx];
                if ti == u32::MAX {
                    return Pass2aOut {
                        in_mesh: false,
                        rgb: [0.0; 3],
                        weight: 0.0,
                        luma_spread: 0.0,
                        refl_vec: [0.0; 3],
                        refl_weight: 0.0,
                    };
                }
                let tri = triangles[ti as usize];
                let bary = owner_bary[idx].map(f64::from);
                sample_texel_observations(tri, bary, positions, nrms, &prepared, tol, samples);

                if samples.is_empty() {
                    return Pass2aOut {
                        in_mesh: true,
                        rgb: [0.0; 3],
                        weight: 0.0,
                        luma_spread: 0.0,
                        refl_vec: [0.0; 3],
                        refl_weight: 0.0,
                    };
                }

                huber_buf.clear();
                for s in samples.iter() {
                    huber_buf.push((s.rgb, s.weight));
                }
                let (fused, total_w) = fuse_multiview_huber(huber_buf);
                if total_w <= 1e-12 {
                    return Pass2aOut {
                        in_mesh: true,
                        rgb: [0.0; 3],
                        weight: 0.0,
                        luma_spread: 0.0,
                        refl_vec: [0.0; 3],
                        refl_weight: 0.0,
                    };
                }

                let mut pos_excess_max = 0.0f32;
                let mut refl_vec = [0.0f64; 3];
                let mut refl_weight = 0.0f64;

                if allow_specular && samples.len() >= 3 {
                    // Measure positive excess ABOVE the robust Huber consensus base `fused` on
                    // well-facing views (`ndotv > 0.20`). Comparing against `fused` (not `min`)
                    // makes specular detection immune to dark silhouette-edge bleed on diffuse meshes.
                    for s in samples.iter() {
                        let ndotv = dot3(s.normal, s.view_dir);
                        if ndotv <= 0.20 {
                            continue;
                        }
                        let dr = (s.rgb[0] - fused[0]).max(0.0);
                        let dg = (s.rgb[1] - fused[1]).max(0.0);
                        let db = (s.rgb[2] - fused[2]).max(0.0);
                        let excess = luma64([dr, dg, db]);
                        if excess as f32 > pos_excess_max {
                            pos_excess_max = excess as f32;
                        }
                        if excess > 0.025 {
                            let rdir = unit3([
                                2.0 * ndotv * s.normal[0] - s.view_dir[0],
                                2.0 * ndotv * s.normal[1] - s.view_dir[1],
                                2.0 * ndotv * s.normal[2] - s.view_dir[2],
                            ]);
                            let rw = s.weight * excess * excess;
                            refl_vec[0] += rw * rdir[0];
                            refl_vec[1] += rw * rdir[1];
                            refl_vec[2] += rw * rdir[2];
                            refl_weight += rw;
                        }
                    }
                }

                Pass2aOut {
                    in_mesh: true,
                    rgb: [fused[0] as f32, fused[1] as f32, fused[2] as f32],
                    weight: total_w as f32,
                    luma_spread: pos_excess_max,
                    refl_vec,
                    refl_weight,
                }
            },
        )
        .collect();

    let mut total_mesh_texels = 0usize;
    let mut observed_texels = 0usize;
    let mut linear = vec![[0.0f32; 3]; npix];
    let mut known = vec![false; npix];
    let mut refl_sum = [0.0f64; 3];
    let mut refl_w_sum = 0.0f64;
    let mut active_spec_texels: Vec<usize> = Vec::new();

    for (idx, item) in baked_samples.iter().enumerate() {
        if item.in_mesh {
            total_mesh_texels += 1;
            if item.weight > 0.0 {
                observed_texels += 1;
            }
        }
        if item.weight > 0.0 {
            linear[idx] = item.rgb;
            known[idx] = true;
            if allow_specular && item.luma_spread > 0.04 {
                active_spec_texels.push(idx);
            }
            if item.refl_weight > 0.0 {
                refl_sum[0] += item.refl_vec[0];
                refl_sum[1] += item.refl_vec[1];
                refl_sum[2] += item.refl_vec[2];
                refl_w_sum += item.refl_weight;
            }
        }
    }

    // Step 2b: Optional Rank-2 view-dependent Blinn-Phong specular residual decomposition.
    let mut specular_rgb_u8: Option<Vec<u8>> = None;
    let mut specular_gain = 0.0f64;
    let mut specular_dir_world = [0.0f64; 3];
    let mut specular_exponent = 0.0f64;

    if allow_specular && refl_w_sum > 1e-8 && active_spec_texels.len() >= 16 {
        let s_norm = norm3(refl_sum);
        let r_bar = s_norm / refl_w_sum;
        if s_norm > 1e-9 && r_bar >= 0.30 {
            let init_dir = [
                refl_sum[0] / s_norm,
                refl_sum[1] / s_norm,
                refl_sum[2] / s_norm,
            ];
            // Subsample up to 1024 active texels evenly for fast global (dir, exponent) refinement.
            let step = (active_spec_texels.len() / 1024).max(1);
            let probe_samples: Vec<Vec<TexelSample>> = active_spec_texels
                .iter()
                .step_by(step)
                .take(1024)
                .map(|&idx| {
                    let ti = owner_tri[idx];
                    let tri = triangles[ti as usize];
                    let bary = owner_bary[idx].map(f64::from);
                    let mut buf = Vec::with_capacity(prepared.len());
                    sample_texel_observations(tri, bary, positions, nrms, &prepared, tol, &mut buf);
                    buf
                })
                .filter(|v| v.len() >= 3)
                .collect();

            if let Some((opt_dir, opt_exp)) = fit_global_specular_lobe(&probe_samples, init_dir) {
                // Separate base diffuse + directional specular across all observed texels in parallel.
                let rank2_out: Vec<Option<([f32; 3], [f32; 3])>> = (0..npix)
                    .into_par_iter()
                    .map_init(
                        || Vec::<TexelSample>::with_capacity(prepared.len().min(32)),
                        |samples, idx| {
                            if !known[idx] {
                                return None;
                            }
                            let ti = owner_tri[idx];
                            if ti == u32::MAX {
                                return None;
                            }
                            let tri = triangles[ti as usize];
                            let bary = owner_bary[idx].map(f64::from);
                            sample_texel_observations(
                                tri, bary, positions, nrms, &prepared, tol, samples,
                            );
                            if samples.len() < 2 {
                                return Some((linear[idx], [0.0; 3]));
                            }
                            let (base, spec) = fit_texel_rank2_nnls(samples, opt_dir, opt_exp);
                            Some((
                                [
                                    base[0].clamp(0.0, 1.0) as f32,
                                    base[1].clamp(0.0, 1.0) as f32,
                                    base[2].clamp(0.0, 1.0) as f32,
                                ],
                                [
                                    spec[0].max(0.0) as f32,
                                    spec[1].max(0.0) as f32,
                                    spec[2].max(0.0) as f32,
                                ],
                            ))
                        },
                    )
                    .collect();

                let mut peak_spec = 0.0f64;
                for pair in rank2_out.iter().flatten() {
                    let s = pair.1;
                    let m = f64::from(s[0].max(s[1]).max(s[2]));
                    if m.is_finite() && m > peak_spec {
                        peak_spec = m;
                    }
                }

                if peak_spec >= 0.03 {
                    let gain = peak_spec.min(4.0);
                    let inv_gain = (1.0 / gain) as f32;
                    let mut spec_norm = vec![[0.0f32; 3]; npix];
                    for (idx, pair) in rank2_out.into_iter().enumerate() {
                        if let Some((base, spec)) = pair {
                            linear[idx] = base;
                            spec_norm[idx] = [
                                (spec[0] * inv_gain).clamp(0.0, 1.0),
                                (spec[1] * inv_gain).clamp(0.0, 1.0),
                                (spec[2] * inv_gain).clamp(0.0, 1.0),
                            ];
                        }
                    }
                    // Smoothly extend specular atlas across holes/UV gutters to prevent seam bleed.
                    if known.iter().any(|&k| !k) {
                        fill_holes_isotropic(&mut spec_norm, &known, aw, ah, pde_iters.min(16));
                    }
                    let mut spec_u8 = Vec::with_capacity(npix * 3);
                    for c in &spec_norm {
                        spec_u8.push(linear_to_srgb_u8(c[0]));
                        spec_u8.push(linear_to_srgb_u8(c[1]));
                        spec_u8.push(linear_to_srgb_u8(c[2]));
                    }
                    specular_rgb_u8 = Some(spec_u8);
                    specular_gain = gain;
                    specular_dir_world = opt_dir;
                    specular_exponent = opt_exp;
                }
            }
        }
    }

    // Step 3: Hole filling & UV gutter extension (Structure-Tensor Anisotropic PDE or Isotropic SOR).
    let any_known = known.iter().any(|&k| k);
    if any_known && known.iter().any(|&k| !k) {
        if config.anisotropic_inpaint {
            fill_holes_anisotropic(&mut linear, &known, aw, ah, pde_iters);
        } else {
            fill_holes_isotropic(&mut linear, &known, aw, ah, pde_iters);
        }
    }

    let mut rgb_u8 = Vec::with_capacity(npix * 3);
    for c in &linear {
        rgb_u8.push(linear_to_srgb_u8(c[0]));
        rgb_u8.push(linear_to_srgb_u8(c[1]));
        rgb_u8.push(linear_to_srgb_u8(c[2]));
    }

    let filled_texels = total_mesh_texels.saturating_sub(observed_texels);
    let observed_ratio = if total_mesh_texels > 0 {
        observed_texels as f64 / total_mesh_texels as f64
    } else {
        0.0
    };

    Ok(AtlasBakeResult {
        width: atlas_w,
        height: atlas_h,
        rgb_u8,
        linear_rgb: linear,
        specular_rgb_u8,
        specular_gain,
        specular_dir_world,
        specular_exponent,
        total_mesh_texels,
        observed_texels,
        filled_texels,
        observed_ratio,
    })
}

/// Evaluate the Rank-2 view-dependent plenoptic atlas at normalized UV `(u, v) ∈ [0, 1]²` for
/// world-space unit surface normal `normal_world` and unit camera view direction `view_dir_world`
/// (pointing from surface point toward camera eye).
///
/// Returns linear RGB `A_base(u, v) + A_spec(u, v) * max(n · unit(v + l_s), 0)^p`, seamlessly
/// reducing to the static Rank-1 base atlas `A_base(u, v)` whenever `specular_rgb_u8` is `None`.
pub fn evaluate_rank2_atlas(
    baked: &AtlasBakeResult,
    u: f64,
    v: f64,
    normal_world: [f64; 3],
    view_dir_world: [f64; 3],
) -> [f32; 3] {
    let aw = baked.width as usize;
    let ah = baked.height as usize;
    if aw == 0 || ah == 0 || baked.linear_rgb.len() != aw * ah {
        return [0.0; 3];
    }
    let fx = (u * aw as f64 - 0.5).clamp(0.0, (aw - 1) as f64);
    let fy = (v * ah as f64 - 0.5).clamp(0.0, (ah - 1) as f64);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(aw - 1);
    let y1 = (y0 + 1).min(ah - 1);
    let wx = (fx - x0 as f64) as f32;
    let wy = (fy - y0 as f64) as f32;

    let b00 = baked.linear_rgb[y0 * aw + x0];
    let b10 = baked.linear_rgb[y0 * aw + x1];
    let b01 = baked.linear_rgb[y1 * aw + x0];
    let b11 = baked.linear_rgb[y1 * aw + x1];
    let mut rgb = [0, 1, 2].map(|ch| {
        let top = b00[ch] * (1.0 - wx) + b10[ch] * wx;
        let bot = b01[ch] * (1.0 - wx) + b11[ch] * wx;
        top * (1.0 - wy) + bot * wy
    });

    if let Some(spec_u8) = &baked.specular_rgb_u8
        && baked.specular_gain > 0.0
        && baked.specular_exponent > 0.0
        && spec_u8.len() == aw * ah * 3
    {
        let mut n = unit3(normal_world);
        let vd = unit3(view_dir_world);
        if dot3(n, vd) < 0.0 {
            n = [-n[0], -n[1], -n[2]];
        }
        let h_raw = [
            vd[0] + baked.specular_dir_world[0],
            vd[1] + baked.specular_dir_world[1],
            vd[2] + baked.specular_dir_world[2],
        ];
        let h_len = norm3(h_raw);
        if h_len > 1e-9 {
            let h = [h_raw[0] / h_len, h_raw[1] / h_len, h_raw[2] / h_len];
            let ndoth = dot3(n, h).max(0.0);
            let lobe = (ndoth.powf(baked.specular_exponent) * baked.specular_gain) as f32;
            if lobe > 0.0 {
                let lut = &*SRGB_TO_LINEAR_LUT;
                let s_at = |x: usize, y: usize| {
                    let o = (y * aw + x) * 3;
                    [
                        lut[spec_u8[o] as usize],
                        lut[spec_u8[o + 1] as usize],
                        lut[spec_u8[o + 2] as usize],
                    ]
                };
                let s00 = s_at(x0, y0);
                let s10 = s_at(x1, y0);
                let s01 = s_at(x0, y1);
                let s11 = s_at(x1, y1);
                for ch in 0..3 {
                    let top = s00[ch] * (1.0 - wx) + s10[ch] * wx;
                    let bot = s01[ch] * (1.0 - wx) + s11[ch] * wx;
                    let s_val = top * (1.0 - wy) + bot * wy;
                    rgb[ch] = (rgb[ch] + s_val * lobe).max(0.0);
                }
            }
        }
    }

    rgb
}

/// Compute maximum pairwise viewing angle (degrees) in canonical object space across observations.
fn multi_view_angular_spread_deg(positions: &[[f64; 3]], prepared: &[PreparedObs<'_>]) -> f64 {
    if prepared.len() < 2 || positions.is_empty() {
        return 0.0;
    }
    let mut c = [0.0f64; 3];
    let mut cnt = 0usize;
    for p in positions {
        if p[0].is_finite() && p[1].is_finite() && p[2].is_finite() {
            c[0] += p[0];
            c[1] += p[1];
            c[2] += p[2];
            cnt += 1;
        }
    }
    if cnt > 0 {
        let inv = 1.0 / cnt as f64;
        c = [c[0] * inv, c[1] * inv, c[2] * inv];
    }
    let dirs: Vec<[f64; 3]> = prepared
        .iter()
        .map(|prep| {
            let cw = prep.pose.transform_point(c);
            let vw = unit3(sub3(prep.cam.eye, cw));
            // Map world view vector into canonical object frame via R^T.
            let r = prep.pose.r;
            unit3([
                r[0][0] * vw[0] + r[1][0] * vw[1] + r[2][0] * vw[2],
                r[0][1] * vw[0] + r[1][1] * vw[1] + r[2][1] * vw[2],
                r[0][2] * vw[0] + r[1][2] * vw[1] + r[2][2] * vw[2],
            ])
        })
        .collect();

    let mut min_cos = 1.0f64;
    for i in 0..dirs.len() {
        for j in (i + 1)..dirs.len() {
            min_cos = min_cos.min(dot3(dirs[i], dirs[j]).clamp(-1.0, 1.0));
        }
    }
    min_cos.acos().to_degrees()
}

/// Blinn-Phong directional basis function $\phi(n, v; l_s, p) = \max(n \cdot \text{unit}(v + l_s), 0)^p$.
#[inline]
fn blinn_phong_lobe(normal: [f64; 3], view_dir: [f64; 3], light_dir: [f64; 3], exp: f64) -> f64 {
    let hx = view_dir[0] + light_dir[0];
    let hy = view_dir[1] + light_dir[1];
    let hz = view_dir[2] + light_dir[2];
    let hlen = (hx * hx + hy * hy + hz * hz).sqrt();
    if hlen <= 1e-12 {
        return 0.0;
    }
    let ndoth = ((normal[0] * hx + normal[1] * hy + normal[2] * hz) / hlen).max(0.0);
    ndoth.powf(exp)
}

/// Exact ridge-regularized non-negative 2-variable least squares:
/// $\min_{a \ge 0, b \ge 0} \sum_t w_t (a + b \phi_t - y_t)^2 + \lambda_s (\sum_t w_t) b^2$.
#[inline]
fn solve_2x2_nnls_ridge(s00: f64, s01: f64, s11: f64, r0: f64, r1: f64) -> (f64, f64) {
    if s00 <= 1e-15 {
        return (0.0, 0.0);
    }
    let det = s00 * s11 - s01 * s01;
    if det > 1e-18 {
        let a = (s11 * r0 - s01 * r1) / det;
        let b = (s00 * r1 - s01 * r0) / det;
        if a >= 0.0 && b >= 0.0 {
            return (a, b);
        }
    }
    // Check boundary rays (b = 0) and (a = 0) and pick exact lower quadratic energy.
    let a1 = (r0 / s00).max(0.0);
    let e1 = 0.5 * s00 * a1 * a1 - r0 * a1;
    let b2 = if s11 > 1e-15 {
        (r1 / s11).max(0.0)
    } else {
        0.0
    };
    let e2 = 0.5 * s11 * b2 * b2 - r1 * b2;
    if e1 <= e2 {
        (a1, 0.0)
    } else {
        (0.0, b2)
    }
}

/// Fit per-texel Rank-2 `(base_rgb, spec_rgb)` via ridge-NNLS + 1 Huber IRLS refinement pass.
fn fit_texel_rank2_nnls(
    samples: &[TexelSample],
    light_dir: [f64; 3],
    exp: f64,
) -> ([f64; 3], [f64; 3]) {
    const SPEC_RIDGE: f64 = 1e-3;
    const HUBER_DELTA: f64 = 0.08;
    let mut phis = [0.0f64; 64];
    let n = samples.len().min(64);
    for (i, s) in samples.iter().take(n).enumerate() {
        phis[i] = blinn_phong_lobe(s.normal, s.view_dir, light_dir, exp);
    }
    let mut eff_w = [0.0f64; 64];
    for (i, s) in samples.iter().take(n).enumerate() {
        eff_w[i] = s.weight;
    }

    let mut base = [0.0f64; 3];
    let mut spec = [0.0f64; 3];
    for pass in 0..2 {
        let mut s00 = 0.0f64;
        let mut s01 = 0.0f64;
        let mut s11 = 0.0f64;
        let mut r0 = [0.0f64; 3];
        let mut r1 = [0.0f64; 3];
        for (i, s) in samples.iter().take(n).enumerate() {
            let w = eff_w[i];
            let p = phis[i];
            s00 += w;
            s01 += w * p;
            s11 += w * p * p;
            for ch in 0..3 {
                r0[ch] += w * s.rgb[ch];
                r1[ch] += w * p * s.rgb[ch];
            }
        }
        let s11_reg = s11 + SPEC_RIDGE * s00;
        for ch in 0..3 {
            let (a, b) = solve_2x2_nnls_ridge(s00, s01, s11_reg, r0[ch], r1[ch]);
            base[ch] = a;
            spec[ch] = b;
        }
        if pass == 0 && n >= 4 {
            for (i, s) in samples.iter().take(n).enumerate() {
                let p = phis[i];
                let mut err2 = 0.0f64;
                for ch in 0..3 {
                    let pred = base[ch] + spec[ch] * p;
                    let d = s.rgb[ch] - pred;
                    err2 += d * d;
                }
                let r = err2.sqrt();
                let huber = if r > HUBER_DELTA {
                    HUBER_DELTA / r
                } else {
                    1.0
                };
                eff_w[i] = s.weight * huber;
            }
        }
    }
    (base, spec)
}

/// Optimize global specular reflection direction `l_s` and Blinn-Phong exponent `p` on active
/// high-variance texels; returns `None` if Rank-2 fails to cut reconstruction MSE by >= 25%.
fn fit_global_specular_lobe(
    probe_samples: &[Vec<TexelSample>],
    init_dir: [f64; 3],
) -> Option<([f64; 3], f64)> {
    if probe_samples.len() < 12 {
        return None;
    }
    // Baseline Rank-1 MSE (per-texel weighted mean across views).
    let mut mse1_num = 0.0f64;
    let mut mse_den = 0.0f64;
    for samples in probe_samples {
        let mut w_sum = 0.0f64;
        let mut mean = [0.0f64; 3];
        for s in samples {
            w_sum += s.weight;
            for ch in 0..3 {
                mean[ch] += s.weight * s.rgb[ch];
            }
        }
        if w_sum <= 1e-12 {
            continue;
        }
        for m in &mut mean {
            *m /= w_sum;
        }
        for s in samples {
            let mut e2 = 0.0;
            for ch in 0..3 {
                let d = s.rgb[ch] - mean[ch];
                e2 += d * d;
            }
            mse1_num += s.weight * e2;
            mse_den += s.weight;
        }
    }
    if mse_den <= 1e-12 || mse1_num <= 1e-9 {
        return None;
    }
    let mse1 = mse1_num / mse_den;

    let eval_mse = |dir: [f64; 3], exp: f64| -> f64 {
        let mut num = 0.0f64;
        for samples in probe_samples {
            let (base, spec) = fit_texel_rank2_nnls(samples, dir, exp);
            for s in samples {
                let phi = blinn_phong_lobe(s.normal, s.view_dir, dir, exp);
                let mut e2 = 0.0;
                for ch in 0..3 {
                    let d = s.rgb[ch] - (base[ch] + spec[ch] * phi);
                    e2 += d * d;
                }
                num += s.weight * e2;
            }
        }
        num / mse_den
    };

    const CANDIDATE_EXPS: [f64; 8] = [8.0, 12.0, 16.0, 24.0, 32.0, 48.0, 64.0, 96.0];
    let mut best_dir = unit3(init_dir);
    let mut best_exp = 24.0;
    let mut best_mse = f64::INFINITY;
    for &exp in &CANDIDATE_EXPS {
        let m = eval_mse(best_dir, exp);
        if m < best_mse {
            best_mse = m;
            best_exp = exp;
        }
    }

    // Two tangent-plane coordinate-refinement rounds on S^2 around `best_dir`.
    for &step_deg in &[6.0f64, 2.0f64] {
        let step_rad = step_deg.to_radians();
        let ref_axis = if best_dir[1].abs() < 0.9 {
            [0.0, 1.0, 0.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let t1 = unit3(cross3(best_dir, ref_axis));
        let t2 = unit3(cross3(best_dir, t1));
        let offsets = [
            (1.0, 0.0),
            (-1.0, 0.0),
            (0.0, 1.0),
            (0.0, -1.0),
            (FRAC_1_SQRT_2, FRAC_1_SQRT_2),
            (FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
            (-FRAC_1_SQRT_2, FRAC_1_SQRT_2),
            (-FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
        ];
        let mut improved_dir = best_dir;
        for (a, b) in offsets {
            let cand = unit3([
                best_dir[0] + step_rad * (a * t1[0] + b * t2[0]),
                best_dir[1] + step_rad * (a * t1[1] + b * t2[1]),
                best_dir[2] + step_rad * (a * t1[2] + b * t2[2]),
            ]);
            let m = eval_mse(cand, best_exp);
            if m < best_mse {
                best_mse = m;
                improved_dir = cand;
            }
        }
        best_dir = improved_dir;
        for &exp in &CANDIDATE_EXPS {
            let m = eval_mse(best_dir, exp);
            if m < best_mse {
                best_mse = m;
                best_exp = exp;
            }
        }
    }

    if best_mse < 0.75 * mse1 {
        Some((best_dir, best_exp))
    } else {
        None
    }
}

/// Multi-source BFS seeding of unknown texels from known Dirichlet boundary texels.
fn seed_bfs_unknowns(linear: &mut [[f32; 3]], known: &[bool], aw: usize, ah: usize) {
    let mut visited = known.to_vec();
    let mut queue = VecDeque::with_capacity((aw * ah) / 4);
    for y in 0..ah {
        let row = y * aw;
        for x in 0..aw {
            let idx = row + x;
            if known[idx] {
                let has_unknown_nb = (x > 0 && !known[idx - 1])
                    || (x + 1 < aw && !known[idx + 1])
                    || (y > 0 && !known[idx - aw])
                    || (y + 1 < ah && !known[idx + aw]);
                if has_unknown_nb {
                    queue.push_back((x, y));
                }
            }
        }
    }
    while let Some((x, y)) = queue.pop_front() {
        let src = linear[y * aw + x];
        let neighbors = [
            (x.wrapping_sub(1), y, x > 0),
            (x + 1, y, x + 1 < aw),
            (x, y.wrapping_sub(1), y > 0),
            (x, y + 1, y + 1 < ah),
        ];
        for (nx, ny, ok) in neighbors {
            if ok {
                let nidx = ny * aw + nx;
                if !visited[nidx] {
                    visited[nidx] = true;
                    linear[nidx] = src;
                    queue.push_back((nx, ny));
                }
            }
        }
    }
}

/// Original isotropic harmonic Laplace PDE ($\Delta \mathcal{A} = 0$) hole filler via BFS +
/// Red-Black Gauss-Seidel SOR.
fn fill_holes_isotropic(
    linear: &mut [[f32; 3]],
    known: &[bool],
    aw: usize,
    ah: usize,
    pde_iters: usize,
) {
    seed_bfs_unknowns(linear, known, aw, ah);
    let omega = 1.65f32;
    let one_minus_omega = 1.0 - omega;
    for _ in 0..pde_iters {
        for parity in 0..2 {
            for y in 0..ah {
                let row = y * aw;
                let mut x = (y + parity) & 1;
                while x < aw {
                    let idx = row + x;
                    if !known[idx] {
                        let mut sum = [0.0f32; 3];
                        let mut cnt = 0.0f32;
                        if x > 0 {
                            let c = linear[idx - 1];
                            sum[0] += c[0];
                            sum[1] += c[1];
                            sum[2] += c[2];
                            cnt += 1.0;
                        }
                        if x + 1 < aw {
                            let c = linear[idx + 1];
                            sum[0] += c[0];
                            sum[1] += c[1];
                            sum[2] += c[2];
                            cnt += 1.0;
                        }
                        if y > 0 {
                            let c = linear[idx - aw];
                            sum[0] += c[0];
                            sum[1] += c[1];
                            sum[2] += c[2];
                            cnt += 1.0;
                        }
                        if y + 1 < ah {
                            let c = linear[idx + aw];
                            sum[0] += c[0];
                            sum[1] += c[1];
                            sum[2] += c[2];
                            cnt += 1.0;
                        }
                        if cnt > 0.0 {
                            let inv = 1.0 / cnt;
                            let old = linear[idx];
                            linear[idx] = [
                                (one_minus_omega * old[0] + omega * sum[0] * inv).clamp(0.0, 1.0),
                                (one_minus_omega * old[1] + omega * sum[1] * inv).clamp(0.0, 1.0),
                                (one_minus_omega * old[2] + omega * sum[2] * inv).clamp(0.0, 1.0),
                            ];
                        }
                    }
                    x += 2;
                }
            }
        }
    }
}

/// Trace one sub-pixel ray from `(x, y)` along unit direction `(dx, dy)` up to `max_dist` texels
/// until hitting a known boundary texel, returning `(hit_distance, known_bilinear_linear_rgb)`.
fn trace_isophote_ray(
    origin: (usize, usize),
    dir: (f32, f32),
    known: &[bool],
    linear: &[[f32; 3]],
    dims: (usize, usize),
    max_dist: usize,
) -> Option<(f32, [f32; 3])> {
    let (x, y) = origin;
    let (dx, dy) = dir;
    let (aw, ah) = dims;
    let steps = max_dist * 2;
    let fx0 = x as f32;
    let fy0 = y as f32;
    for s in 1..=steps {
        let t = s as f32 * 0.5;
        let rx = fx0 + dx * t;
        let ry = fy0 + dy * t;
        let ix = rx.round() as i32;
        let iy = ry.round() as i32;
        if ix < 0 || ix >= aw as i32 || iy < 0 || iy >= ah as i32 {
            return None;
        }
        let ux = ix as usize;
        let uy = iy as usize;
        if known[uy * aw + ux] {
            // Sub-pixel bilinear sample strictly restricted to known corners of the 2x2 cell.
            let x0 = rx.floor().clamp(0.0, (aw - 1) as f32) as usize;
            let y0 = ry.floor().clamp(0.0, (ah - 1) as f32) as usize;
            let x1 = (x0 + 1).min(aw - 1);
            let y1 = (y0 + 1).min(ah - 1);
            let wx = (rx - x0 as f32).clamp(0.0, 1.0);
            let wy = (ry - y0 as f32).clamp(0.0, 1.0);
            let corners = [
                (x0, y0, (1.0 - wx) * (1.0 - wy)),
                (x1, y0, wx * (1.0 - wy)),
                (x0, y1, (1.0 - wx) * wy),
                (x1, y1, wx * wy),
            ];
            let mut sum = [0.0f32; 3];
            let mut wsum = 0.0f32;
            for (cx, cy, cw) in corners {
                let cidx = cy * aw + cx;
                if known[cidx] && cw > 0.0 {
                    let c = linear[cidx];
                    sum[0] += cw * c[0];
                    sum[1] += cw * c[1];
                    sum[2] += cw * c[2];
                    wsum += cw;
                }
            }
            let color = if wsum > 1e-6 {
                [sum[0] / wsum, sum[1] / wsum, sum[2] / wsum]
            } else {
                linear[uy * aw + ux]
            };
            return Some((t, color));
        }
    }
    None
}

/// Structure-Tensor Anisotropic PDE inpainting (isophote-preserving hole filling):
/// 1. Compute interior color/luminance gradients (Di Zenzo Scharr/central stencil strictly inside
///    the known mask so hole boundaries never create spurious edges) and form the smoothed 2×2
///    Structure Tensor $J = (J_{xx}, J_{xy}, J_{yy})$ via separable Gaussian smoothing ($\sigma=1.5$).
/// 2. Diffuse $(J_{xx}, J_{xy}, J_{yy})$ smoothly into unknown texels via BFS + 16 Jacobi sweeps,
///    extracting local edge tangent $\mathbf{e}_\parallel$ (eigenvector of $\lambda_2$) and
///    coherence $c = (\lambda_1 - \lambda_2)^2 / (\lambda_1 + \lambda_2 + 10^{-8})^2 \in [0, 1]$.
/// 3. Seed high-coherence unknown texels ($c > 0.15$) via bidirectional tangent-ray isophote
///    interpolation along $\pm\mathbf{e}_\parallel$ (falling back cleanly to BFS seed).
/// 4. Relax via `pde_iters` maximum-principle-safe positive 8-neighbor anisotropic diffusion sweeps
///    solving $\nabla \cdot (D \nabla \mathcal{A}) = 0$ with strictly convex neighbor weights.
fn fill_holes_anisotropic(
    linear: &mut [[f32; 3]],
    known: &[bool],
    aw: usize,
    ah: usize,
    pde_iters: usize,
) {
    let npix = aw * ah;
    // Step A: Interior Di Zenzo structure tensor on known pixels (zero boundary jump leakage).
    let mut raw_j = vec![[0.0f32; 3]; npix]; // [jxx, jxy, jyy]
    let mut grad_valid = vec![0.0f32; npix];

    if aw >= 3 && ah >= 3 {
        for y in 1..(ah - 1) {
            let row = y * aw;
            for x in 1..(aw - 1) {
                let idx = row + x;
                if !known[idx] {
                    continue;
                }
                let k_l = known[idx - 1];
                let k_r = known[idx + 1];
                let k_u = known[idx - aw];
                let k_d = known[idx + aw];
                if !(k_l && k_r && k_u && k_d) {
                    continue;
                }
                let all9 = known[idx - aw - 1]
                    && known[idx - aw + 1]
                    && known[idx + aw - 1]
                    && known[idx + aw + 1];
                let mut jxx = 0.0f32;
                let mut jxy = 0.0f32;
                let mut jyy = 0.0f32;
                if all9 {
                    // 3x3 Scharr operator (rotational error < 0.02° at 45°).
                    let tl = linear[idx - aw - 1];
                    let tc = linear[idx - aw];
                    let tr = linear[idx - aw + 1];
                    let ml = linear[idx - 1];
                    let mr = linear[idx + 1];
                    let bl = linear[idx + aw - 1];
                    let bc = linear[idx + aw];
                    let br = linear[idx + aw + 1];
                    for ch in 0..3 {
                        let gx = (3.0 * (tr[ch] - tl[ch])
                            + 10.0 * (mr[ch] - ml[ch])
                            + 3.0 * (br[ch] - bl[ch]))
                            * (1.0 / 32.0);
                        let gy = (3.0 * (bl[ch] - tl[ch])
                            + 10.0 * (bc[ch] - tc[ch])
                            + 3.0 * (br[ch] - tr[ch]))
                            * (1.0 / 32.0);
                        jxx += gx * gx;
                        jxy += gx * gy;
                        jyy += gy * gy;
                    }
                } else {
                    let ml = linear[idx - 1];
                    let mr = linear[idx + 1];
                    let tc = linear[idx - aw];
                    let bc = linear[idx + aw];
                    for ch in 0..3 {
                        let gx = 0.5 * (mr[ch] - ml[ch]);
                        let gy = 0.5 * (bc[ch] - tc[ch]);
                        jxx += gx * gx;
                        jxy += gx * gy;
                        jyy += gy * gy;
                    }
                }
                raw_j[idx] = [jxx, jxy, jyy];
                grad_valid[idx] = 1.0;
            }
        }
    }

    // Separable Gaussian smoothing (sigma = 1.5 px, radius = 4, normalized by valid mask weight).
    const G_RAD: isize = 4;
    let mut g_kern = [0.0f32; 9];
    for d in -G_RAD..=G_RAD {
        let df = d as f32;
        g_kern[(d + G_RAD) as usize] = (-0.5 * df * df / (1.5 * 1.5)).exp();
    }

    let mut tmp_j = vec![[0.0f32; 3]; npix];
    let mut tmp_w = vec![0.0f32; npix];
    for y in 0..ah {
        let row = y * aw;
        for x in 0..aw {
            let mut acc = [0.0f32; 3];
            let mut wsum = 0.0f32;
            for d in -G_RAD..=G_RAD {
                let nx = x as isize + d;
                if nx >= 0 && nx < aw as isize {
                    let nidx = row + nx as usize;
                    let w = g_kern[(d + G_RAD) as usize] * grad_valid[nidx];
                    if w > 0.0 {
                        let j = raw_j[nidx];
                        acc[0] += w * j[0];
                        acc[1] += w * j[1];
                        acc[2] += w * j[2];
                        wsum += w;
                    }
                }
            }
            tmp_j[row + x] = acc;
            tmp_w[row + x] = wsum;
        }
    }

    let mut tensor = vec![[0.0f32; 3]; npix];
    let mut tensor_known = vec![false; npix];
    let mut any_tensor_known = false;
    for y in 0..ah {
        let row = y * aw;
        for x in 0..aw {
            let idx = row + x;
            if !known[idx] {
                continue;
            }
            let mut acc = [0.0f32; 3];
            let mut wsum = 0.0f32;
            for d in -G_RAD..=G_RAD {
                let ny = y as isize + d;
                if ny >= 0 && ny < ah as isize {
                    let nidx = ny as usize * aw + x;
                    let w = g_kern[(d + G_RAD) as usize];
                    let tw = tmp_w[nidx];
                    if tw > 0.0 {
                        let j = tmp_j[nidx];
                        acc[0] += w * j[0];
                        acc[1] += w * j[1];
                        acc[2] += w * j[2];
                        wsum += w * tw;
                    }
                }
            }
            if wsum > 1e-6 {
                let inv = 1.0 / wsum;
                tensor[idx] = [acc[0] * inv, acc[1] * inv, acc[2] * inv];
                tensor_known[idx] = true;
                any_tensor_known = true;
            }
        }
    }

    // Step B: Diffuse structure tensor (Jxx, Jxy, Jyy) into unknown hole via BFS + 16 Jacobi sweeps.
    if any_tensor_known {
        let mut t_visited = tensor_known.clone();
        let mut t_queue = VecDeque::with_capacity(npix / 4);
        for y in 0..ah {
            let row = y * aw;
            for x in 0..aw {
                let idx = row + x;
                if tensor_known[idx] {
                    let has_nb = (x > 0 && !tensor_known[idx - 1])
                        || (x + 1 < aw && !tensor_known[idx + 1])
                        || (y > 0 && !tensor_known[idx - aw])
                        || (y + 1 < ah && !tensor_known[idx + aw]);
                    if has_nb {
                        t_queue.push_back((x, y));
                    }
                }
            }
        }
        while let Some((x, y)) = t_queue.pop_front() {
            let src = tensor[y * aw + x];
            let neighbors = [
                (x.wrapping_sub(1), y, x > 0),
                (x + 1, y, x + 1 < aw),
                (x, y.wrapping_sub(1), y > 0),
                (x, y + 1, y + 1 < ah),
            ];
            for (nx, ny, ok) in neighbors {
                if ok {
                    let nidx = ny * aw + nx;
                    if !t_visited[nidx] {
                        t_visited[nidx] = true;
                        tensor[nidx] = src;
                        t_queue.push_back((nx, ny));
                    }
                }
            }
        }

        let mut tensor_nxt = tensor.clone();
        for _ in 0..16 {
            for y in 0..ah {
                let row = y * aw;
                for x in 0..aw {
                    let idx = row + x;
                    if tensor_known[idx] {
                        tensor_nxt[idx] = tensor[idx];
                        continue;
                    }
                    let mut sum = [0.0f32; 3];
                    let mut cnt = 0.0f32;
                    if x > 0 {
                        let t = tensor[idx - 1];
                        sum[0] += t[0];
                        sum[1] += t[1];
                        sum[2] += t[2];
                        cnt += 1.0;
                    }
                    if x + 1 < aw {
                        let t = tensor[idx + 1];
                        sum[0] += t[0];
                        sum[1] += t[1];
                        sum[2] += t[2];
                        cnt += 1.0;
                    }
                    if y > 0 {
                        let t = tensor[idx - aw];
                        sum[0] += t[0];
                        sum[1] += t[1];
                        sum[2] += t[2];
                        cnt += 1.0;
                    }
                    if y + 1 < ah {
                        let t = tensor[idx + aw];
                        sum[0] += t[0];
                        sum[1] += t[1];
                        sum[2] += t[2];
                        cnt += 1.0;
                    }
                    if cnt > 0.0 {
                        let inv = 1.0 / cnt;
                        tensor_nxt[idx] = [sum[0] * inv, sum[1] * inv, sum[2] * inv];
                    }
                }
            }
            std::mem::swap(&mut tensor, &mut tensor_nxt);
        }
    }

    // Extract per-texel tangent vector e_parallel = (tx, ty) (minor eigenvector for lambda_2),
    // coherence c in [0, 1], and precomputed positive 4-axis diffusion weights.
    let mut tangent_coh = vec![(1.0f32, 0.0f32, 0.0f32); npix];
    let mut axis_weights = vec![[1.0f32; 4]; npix];
    for idx in 0..npix {
        if known[idx] {
            continue;
        }
        let [jxx, jxy, jyy] = tensor[idx];
        let trace = jxx + jyy;
        let diff = jxx - jyy;
        let disc = (diff * diff + 4.0 * jxy * jxy).sqrt();
        let lam1 = 0.5 * (trace + disc);
        let lam2 = (0.5 * (trace - disc)).max(0.0);
        let denom = lam1 + lam2 + 1e-8;
        let coh = ((lam1 - lam2) / denom).powi(2).clamp(0.0, 1.0);
        // Major eigenvector (gradient) has angle phi = 0.5 * atan2(2*Jxy, Jxx - Jyy);
        // minor eigenvector (isophote tangent e_parallel) is orthogonal: (-sin phi, cos phi).
        let phi = 0.5 * (2.0 * jxy).atan2(diff);
        let tx = -phi.sin();
        let ty = phi.cos();
        tangent_coh[idx] = (tx, ty, coh);

        // Positive 4-axis weights aligned with ±e_parallel:
        // Axis 0: (±1, 0) [0°], Axis 1: (±1, ±1) [45°], Axis 2: (0, ±1) [90°], Axis 3: (∓1, ±1) [135°].
        let mut theta = ty.atan2(tx);
        if theta < 0.0 {
            theta += std::f32::consts::PI;
        }
        let s = (theta / (std::f32::consts::FRAC_PI_4)).clamp(0.0, 4.0 - 1e-6);
        let a0 = (s.floor() as usize) & 3;
        let a1 = (a0 + 1) & 3;
        let frac = s - s.floor();
        let w_orth = 0.01 + 0.99 * (1.0 - coh) * (1.0 - coh);
        let boost = (1.0 + 6.0 * coh) - w_orth;
        let mut aw4 = [w_orth; 4];
        aw4[a0] += (1.0 - frac) * boost;
        aw4[a1] += frac * boost;
        axis_weights[idx] = aw4;
    }

    // Step C: Multi-source BFS fallback seed, upgraded by bidirectional tangent-ray isophote
    // interpolation along ±e_parallel for coherent hole texels (c > 0.15).
    seed_bfs_unknowns(linear, known, aw, ah);
    let known_snapshot = linear.to_vec();
    let seeded: Vec<[f32; 3]> = (0..npix)
        .into_par_iter()
        .map(|idx| {
            if known[idx] {
                return known_snapshot[idx];
            }
            let (tx, ty, coh) = tangent_coh[idx];
            if coh <= 0.15 {
                return known_snapshot[idx];
            }
            let x = idx % aw;
            let y = idx / aw;
            let hit_pos =
                trace_isophote_ray((x, y), (tx, ty), known, &known_snapshot, (aw, ah), 96);
            let hit_neg =
                trace_isophote_ray((x, y), (-tx, -ty), known, &known_snapshot, (aw, ah), 96);
            let ray_rgb = match (hit_pos, hit_neg) {
                (Some((dp, cp)), Some((dn, cn))) => {
                    let wp = 1.0 / dp.max(0.5);
                    let wn = 1.0 / dn.max(0.5);
                    let inv = 1.0 / (wp + wn);
                    [
                        (wp * cp[0] + wn * cn[0]) * inv,
                        (wp * cp[1] + wn * cn[1]) * inv,
                        (wp * cp[2] + wn * cn[2]) * inv,
                    ]
                }
                (Some((_, cp)), None) => cp,
                (None, Some((_, cn))) => cn,
                (None, None) => return known_snapshot[idx],
            };
            let alpha = ((coh - 0.15) / 0.15).clamp(0.0, 1.0);
            let bfs = known_snapshot[idx];
            [
                (bfs[0] * (1.0 - alpha) + ray_rgb[0] * alpha).clamp(0.0, 1.0),
                (bfs[1] * (1.0 - alpha) + ray_rgb[1] * alpha).clamp(0.0, 1.0),
                (bfs[2] * (1.0 - alpha) + ray_rgb[2] * alpha).clamp(0.0, 1.0),
            ]
        })
        .collect();
    linear.copy_from_slice(&seeded);

    // Step D: Maximum-principle-safe positive 8-neighbor anisotropic diffusion sweeps.
    // Every unknown pixel update is a strictly convex combination of its 8 neighbors, guaranteeing
    // zero overshoot outside [min_known, max_known] and smooth reduction to isotropic Laplace at c=0.
    let mut cur = linear.to_vec();
    let mut nxt = cur.clone();
    for _ in 0..pde_iters {
        nxt.par_chunks_mut(aw).enumerate().for_each(|(y, out_row)| {
            let row = y * aw;
            for (x, slot) in out_row.iter_mut().enumerate() {
                let idx = row + x;
                if known[idx] {
                    *slot = cur[idx];
                    continue;
                }
                let [w0, w1, w2, w3] = axis_weights[idx];
                let mut sum = [0.0f32; 3];
                let mut wsum = 0.0f32;
                let mut acc = |nidx: usize, w: f32| {
                    let c = cur[nidx];
                    sum[0] += w * c[0];
                    sum[1] += w * c[1];
                    sum[2] += w * c[2];
                    wsum += w;
                };
                if x > 0 {
                    acc(idx - 1, w0);
                }
                if x + 1 < aw {
                    acc(idx + 1, w0);
                }
                if y > 0 {
                    acc(idx - aw, w2);
                }
                if y + 1 < ah {
                    acc(idx + aw, w2);
                }
                if x > 0 && y > 0 {
                    acc(idx - aw - 1, w1);
                }
                if x + 1 < aw && y + 1 < ah {
                    acc(idx + aw + 1, w1);
                }
                if x + 1 < aw && y > 0 {
                    acc(idx - aw + 1, w3);
                }
                if x > 0 && y + 1 < ah {
                    acc(idx + aw - 1, w3);
                }
                if wsum > 0.0 {
                    let inv = 1.0 / wsum;
                    *slot = [
                        (sum[0] * inv).clamp(0.0, 1.0),
                        (sum[1] * inv).clamp(0.0, 1.0),
                        (sum[2] * inv).clamp(0.0, 1.0),
                    ];
                } else {
                    *slot = cur[idx];
                }
            }
        });
        std::mem::swap(&mut cur, &mut nxt);
    }
    linear.copy_from_slice(&cur);
}

/// One spatial control handle in a topology-agnostic harmonic cage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CageHandle {
    pub index: usize,
    pub name: String,
    pub vertex_index: usize,
    /// Anchor position in Kerf world coordinates (frame heights).
    pub anchor_world: [f64; 3],
}

/// Output of [`build_harmonic_cage`]: $K$ well-spaced handles + glTF 2.0 `SKIN` top-4 weights.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HarmonicCage {
    pub handles: Vec<CageHandle>,
    /// Per-vertex `JOINTS_0` indices (length == `positions.len()`).
    pub joints: Vec<[u16; 4]>,
    /// Per-vertex `WEIGHTS_0` normalized positive weights summing to `1.0` (length == `positions.len()`).
    pub weights: Vec<[f32; 4]>,
}

/// Discrete positive cotangent Laplacian $L$ and lumped barycentric triangle-area mass matrix $M$.
struct CotangentOperator {
    /// Sorted symmetric adjacency lists `(neighbor, w_ij, edge_len)` with
    /// `w_ij = 0.5 * (cot_alpha + cot_beta)_+ + eps_reg`.
    adj: Vec<Vec<(usize, f64, f64)>>,
    /// Diagonal entries `L_ii = sum_{j in N(i)} w_ij`.
    diag_l: Vec<f64>,
    /// Lumped barycentric triangle-area inverse mass `1 / max((1/3) sum_{T ni i} Area(T), 1e-12)`.
    #[cfg(test)]
    inv_mass: Vec<f64>,
    /// Scale-normalized inverse mass `mean_mass / M_i` (leaves minimizer invariant across scales).
    scaled_inv_mass: Vec<f64>,
}

impl CotangentOperator {
    fn build(positions: &[[f64; 3]], triangles: &[[u32; 3]]) -> Self {
        const EPS_REG: f64 = 1e-4;
        let n = positions.len();
        let mut adj_raw: Vec<Vec<(usize, f64, f64)>> = vec![Vec::new(); n];
        let mut mass = vec![0.0f64; n];

        for &[i0, i1, i2] in triangles {
            let verts = [i0 as usize, i1 as usize, i2 as usize];
            if verts.iter().any(|&v| v >= n) {
                continue;
            }
            let p = [
                positions[verts[0]],
                positions[verts[1]],
                positions[verts[2]],
            ];
            let tri_area = 0.5 * norm3(cross3(sub3(p[1], p[0]), sub3(p[2], p[0])));
            if tri_area.is_finite() && tri_area > 0.0 {
                let third = tri_area / 3.0;
                mass[verts[0]] += third;
                mass[verts[1]] += third;
                mass[verts[2]] += third;
            }
            let pairs = [(0, 1, 2), (1, 2, 0), (2, 0, 1)];
            for (a, b, opp) in pairs {
                let va = verts[a];
                let vb = verts[b];
                if va == vb {
                    continue;
                }
                let e_len = dist2(p[a], p[b]).sqrt().max(1e-9);
                let u = sub3(p[a], p[opp]);
                let v = sub3(p[b], p[opp]);
                let cross_len = norm3(cross3(u, v));
                let half_cot = if cross_len > 1e-12 {
                    0.5 * (dot3(u, v) / cross_len).clamp(-20.0, 20.0)
                } else {
                    0.0
                };
                adj_raw[va].push((vb, half_cot, e_len));
                adj_raw[vb].push((va, half_cot, e_len));
            }
        }

        let adj: Vec<Vec<(usize, f64, f64)>> = adj_raw
            .into_iter()
            .map(|mut list| {
                list.sort_unstable_by_key(|&(nb, _, _)| nb);
                let mut merged: Vec<(usize, f64, f64)> = Vec::with_capacity(list.len());
                for (nb, w, len) in list {
                    if let Some(last) = merged.last_mut()
                        && last.0 == nb
                    {
                        last.1 += w;
                        last.2 = last.2.min(len);
                    } else {
                        merged.push((nb, w, len));
                    }
                }
                for item in &mut merged {
                    item.1 = item.1.max(0.0) + EPS_REG;
                }
                merged
            })
            .collect();

        let diag_l: Vec<f64> = adj
            .iter()
            .map(|nbs| nbs.iter().map(|&(_, w, _)| w).sum())
            .collect();

        let mut pos_sum = 0.0f64;
        let mut pos_cnt = 0usize;
        for m in &mut mass {
            if *m > 1e-12 && m.is_finite() {
                pos_sum += *m;
                pos_cnt += 1;
            } else {
                *m = 1e-12;
            }
        }
        let mean_mass = if pos_cnt > 0 {
            (pos_sum / pos_cnt as f64).max(1e-12)
        } else {
            1.0
        };
        #[cfg(test)]
        let inv_mass: Vec<f64> = mass.iter().map(|&m| 1.0 / m).collect();
        let scaled_inv_mass: Vec<f64> = mass.iter().map(|&m| mean_mass / m).collect();

        Self {
            adj,
            diag_l,
            #[cfg(test)]
            inv_mass,
            scaled_inv_mass,
        }
    }

    /// Evaluate exact unscaled bi-Laplacian bending energy `0.5 * w^T (L M^{-1} L) w`.
    #[cfg(test)]
    fn energy_raw(&self, w: &[f64]) -> f64 {
        let mut e = 0.0f64;
        for (i, nbs) in self.adj.iter().enumerate() {
            let mut lw = self.diag_l[i] * w[i];
            for &(j, wij, _) in nbs {
                lw -= wij * w[j];
            }
            e += 0.5 * lw * lw * self.inv_mass[i];
        }
        e
    }

    /// Evaluate scale-normalized energy `0.5 * w^T (L M_scaled^{-1} L) w`.
    fn energy_scaled(&self, w: &[f64]) -> f64 {
        let mut e = 0.0f64;
        for (i, nbs) in self.adj.iter().enumerate() {
            let mut lw = self.diag_l[i] * w[i];
            for &(j, wij, _) in nbs {
                lw -= wij * w[j];
            }
            e += 0.5 * lw * lw * self.scaled_inv_mass[i];
        }
        e
    }

    /// Compute scale-normalized bi-Laplacian gradient `g = (L M_scaled^{-1} L) w`.
    fn apply_q_scaled(&self, w: &[f64], q_buf: &mut [f64], g_out: &mut [f64]) {
        for (i, nbs) in self.adj.iter().enumerate() {
            let mut lw = self.diag_l[i] * w[i];
            for &(j, wij, _) in nbs {
                lw -= wij * w[j];
            }
            q_buf[i] = lw * self.scaled_inv_mass[i];
        }
        for (i, nbs) in self.adj.iter().enumerate() {
            let mut g = self.diag_l[i] * q_buf[i];
            for &(j, wij, _) in nbs {
                g -= wij * q_buf[j];
            }
            g_out[i] = g;
        }
    }

    /// Exact diagonal of the scale-normalized bi-Laplacian operator `Q_ii = (L M_scaled^{-1} L)_ii`.
    fn diag_q_scaled(&self) -> Vec<f64> {
        self.adj
            .iter()
            .enumerate()
            .map(|(i, nbs)| {
                let mut d = self.diag_l[i] * self.diag_l[i] * self.scaled_inv_mass[i];
                for &(j, wij, _) in nbs {
                    d += wij * wij * self.scaled_inv_mass[j];
                }
                d
            })
            .collect()
    }
}

/// Exact Euclidean projection onto the probability simplex $\Delta^{k-1} = \{w \ge 0 : \sum w_j = 1\}$
/// (Duchi et al., ICML 2008), stack-allocated for $k \le 64$.
fn project_simplex_duchi(v: &mut [f64]) {
    let k = v.len();
    if k == 0 {
        return;
    }
    if k == 1 {
        v[0] = 1.0;
        return;
    }
    debug_assert!(k <= 64);
    let mut u = [0.0f64; 64];
    u[..k].copy_from_slice(v);
    u[..k].sort_unstable_by(|a, b| b.total_cmp(a));
    let mut cssv = 0.0f64;
    let mut rho = 0usize;
    for (j, &uj) in u[..k].iter().enumerate() {
        cssv += uj;
        let t = (cssv - 1.0) / (j + 1) as f64;
        if uj > t {
            rho = j;
        }
    }
    let sum_rho: f64 = u[..=rho].iter().sum();
    let theta = (sum_rho - 1.0) / (rho + 1) as f64;
    for slot in v.iter_mut() {
        *slot = (*slot - theta).max(0.0);
    }
}

/// Compute intrinsic geodesic Shepard weights $w_k^{(0)}(v) = d_g(v, h_k)^{-2} / \sum_j d_g(v, h_j)^{-2}$
/// with exact Kronecker delta at pinned handles and Euclidean fallback on disconnected islands.
fn compute_geodesic_shepard_weights(
    clean_pos: &[[f64; 3]],
    op: &CotangentOperator,
    handle_verts: &[usize],
    is_handle: &[Option<usize>],
) -> Vec<Vec<f64>> {
    let n = clean_pos.len();
    let k = handle_verts.len();
    let geodesic_dists: Vec<Vec<f64>> = (0..k)
        .into_par_iter()
        .map(|hi| {
            let start = handle_verts[hi];
            let mut dist = vec![f64::INFINITY; n];
            let mut heap = BinaryHeap::new();
            dist[start] = 0.0;
            heap.push(MinDistNode { d: 0.0, v: start });
            while let Some(MinDistNode { d, v }) = heap.pop() {
                if d > dist[v] {
                    continue;
                }
                for &(nb, _, e_len) in &op.adj[v] {
                    let nd = d + e_len;
                    if nd < dist[nb] {
                        dist[nb] = nd;
                        heap.push(MinDistNode { d: nd, v: nb });
                    }
                }
            }
            let anchor = clean_pos[start];
            for (vi, d) in dist.iter_mut().enumerate() {
                if !d.is_finite() {
                    *d = dist2(clean_pos[vi], anchor).sqrt();
                }
            }
            dist
        })
        .collect();

    let mut per_handle: Vec<Vec<f64>> = vec![vec![0.0; n]; k];
    for vi in 0..n {
        if let Some(h_owner) = is_handle[vi] {
            per_handle[h_owner][vi] = 1.0;
            continue;
        }
        let mut min_d = f64::INFINITY;
        let mut min_h = 0usize;
        for (hi, dists) in geodesic_dists.iter().enumerate() {
            if dists[vi] < min_d {
                min_d = dists[vi];
                min_h = hi;
            }
        }
        if min_d <= 1e-12 {
            per_handle[min_h][vi] = 1.0;
            continue;
        }
        let mut sum = 0.0f64;
        for (hi, dists) in geodesic_dists.iter().enumerate() {
            let r = (dists[vi] / min_d).max(1.0);
            let val = 1.0 / (r * r);
            per_handle[hi][vi] = val;
            sum += val;
        }
        let inv = 1.0 / sum.max(1e-12);
        for field in &mut per_handle {
            field[vi] *= inv;
        }
    }
    per_handle
}

/// Minimize the true thin-shell Bounded Biharmonic Weights energy
/// $E(W) = \frac{1}{2} \sum_{k=0}^{K-1} w_k^T (L M^{-1} L) w_k$ subject to
/// $w_k(v) \ge 0$, $\sum_k w_k(v) = 1$, and pinned handle Dirichlet conditions $w_k(h_j) = \delta_{kj}$
/// via diagonally preconditioned Nesterov accelerated projected gradient (FISTA with adaptive
/// O'Donoghue–Candès restart + exact Duchi simplex projection + monotonic energy safeguard).
fn solve_bounded_biharmonic_weights(
    op: &CotangentOperator,
    init_weights: Vec<Vec<f64>>,
    is_handle: &[Option<usize>],
) -> Vec<Vec<f64>> {
    let k = init_weights.len();
    let n = is_handle.len();
    if k <= 1 || n == 0 {
        return init_weights;
    }

    let diag_q = op.diag_q_scaled();
    let active_free: Vec<bool> = (0..n)
        .map(|i| is_handle[i].is_none() && diag_q[i] > 1e-18)
        .collect();
    if !active_free.iter().any(|&f| f) {
        return init_weights;
    }

    // Estimate largest eigenvalue of D^{-1/2} Q_ff D^{-1/2} via 14 power iterations so step size
    // alpha = 1 / (1.15 * rho) satisfies the global quadratic majorization bound Q <= L_lip * D.
    let inv_sqrt_d: Vec<f64> = diag_q
        .iter()
        .enumerate()
        .map(|(i, &d)| if active_free[i] { 1.0 / d.sqrt() } else { 0.0 })
        .collect();
    let mut u = vec![0.0f64; n];
    let mut u_norm2 = 0.0f64;
    for (i, slot) in u.iter_mut().enumerate() {
        if active_free[i] {
            let v = if i % 2 == 0 { 1.0 } else { -1.0 }
                + 0.25 * (i as f64 * std::f64::consts::SQRT_2).sin()
                + 0.1 * (i as f64 * std::f64::consts::E).cos();
            *slot = v;
            u_norm2 += v * v;
        }
    }
    let mut rho = 4.0f64;
    if u_norm2 > 1e-18 {
        let inv_n = 1.0 / u_norm2.sqrt();
        for slot in &mut u {
            *slot *= inv_n;
        }
        let mut x_buf = vec![0.0f64; n];
        let mut q_buf = vec![0.0f64; n];
        let mut g_buf = vec![0.0f64; n];
        for _ in 0..14 {
            for i in 0..n {
                x_buf[i] = u[i] * inv_sqrt_d[i];
            }
            op.apply_q_scaled(&x_buf, &mut q_buf, &mut g_buf);
            let mut rayleigh = 0.0f64;
            let mut v_norm2 = 0.0f64;
            for i in 0..n {
                let vi = g_buf[i] * inv_sqrt_d[i];
                rayleigh += u[i] * vi;
                v_norm2 += vi * vi;
                g_buf[i] = vi;
            }
            if v_norm2 <= 1e-24 {
                break;
            }
            rho = rayleigh.max(1e-6);
            let inv_v = 1.0 / v_norm2.sqrt();
            for i in 0..n {
                u[i] = g_buf[i] * inv_v;
            }
        }
    }

    let mut alpha = 1.0 / (rho * 1.15).max(1.0);
    let max_iters = if n <= 2048 {
        400
    } else if n <= 8192 {
        240
    } else {
        120
    };

    let total_energy =
        |fields: &[Vec<f64>]| -> f64 { fields.par_iter().map(|f| op.energy_scaled(f)).sum() };

    let mut w = init_weights;
    let mut y = w.clone();
    let mut best_e = total_energy(&w);
    let mut best_w = w.clone();
    let mut prev_e = best_e;
    let mut t_fista = 1.0f64;
    let mut stall_iters = 0usize;
    let mut w_next = vec![vec![0.0f64; n]; k];

    for iter in 0..max_iters {
        // Compute bi-Laplacian gradients Q * y_k across all K handles in parallel.
        let grads: Vec<Vec<f64>> = y
            .par_iter()
            .map(|yk| {
                let mut q_buf = vec![0.0f64; n];
                let mut g_out = vec![0.0f64; n];
                op.apply_q_scaled(yk, &mut q_buf, &mut g_out);
                g_out
            })
            .collect();

        // Preconditioned projected gradient step + exact Duchi simplex projection per free vertex.
        let mut scratch = [0.0f64; 64];
        for i in 0..n {
            if let Some(h_owner) = is_handle[i] {
                for (hi, col) in w_next.iter_mut().enumerate() {
                    col[i] = if hi == h_owner { 1.0 } else { 0.0 };
                }
            } else if active_free[i] {
                let step = alpha / diag_q[i];
                for hi in 0..k {
                    scratch[hi] = y[hi][i] - step * grads[hi][i];
                }
                project_simplex_duchi(&mut scratch[..k]);
                for hi in 0..k {
                    w_next[hi][i] = scratch[hi];
                }
            } else {
                for hi in 0..k {
                    w_next[hi][i] = w[hi][i];
                }
            }
        }

        let e_next = total_energy(&w_next);
        if e_next < best_e {
            best_e = e_next;
            for hi in 0..k {
                best_w[hi].copy_from_slice(&w_next[hi]);
            }
        }

        // O'Donoghue–Candès function-value restart + automatic step-size backtracking safeguard.
        if e_next > prev_e + 1e-14 * prev_e.max(1.0) {
            if t_fista > 1.0 {
                t_fista = 1.0;
                for hi in 0..k {
                    y[hi].copy_from_slice(&w[hi]);
                }
                continue;
            }
            alpha *= 0.5;
            if alpha < 1e-12 {
                break;
            }
            for hi in 0..k {
                y[hi].copy_from_slice(&w[hi]);
            }
            continue;
        }

        // O'Donoghue–Candès gradient-momentum alignment restart in the D-metric.
        let mut align = 0.0f64;
        for hi in 0..k {
            for i in 0..n {
                if active_free[i] {
                    align += diag_q[i] * (y[hi][i] - w_next[hi][i]) * (w_next[hi][i] - w[hi][i]);
                }
            }
        }
        let beta = if align > 0.0 {
            t_fista = 1.0;
            0.0
        } else {
            let t_next = 0.5 * (1.0 + (1.0 + 4.0 * t_fista * t_fista).sqrt());
            let b = (t_fista - 1.0) / t_next;
            t_fista = t_next;
            b
        };

        for hi in 0..k {
            for i in 0..n {
                if active_free[i] {
                    y[hi][i] = w_next[hi][i] + beta * (w_next[hi][i] - w[hi][i]);
                } else {
                    y[hi][i] = w_next[hi][i];
                }
            }
        }

        let rel_drop = (prev_e - e_next) / prev_e.max(1e-12);
        if iter >= 24 && rel_drop < 1e-7 {
            stall_iters += 1;
            if stall_iters >= 8 {
                break;
            }
        } else {
            stall_iters = 0;
        }

        std::mem::swap(&mut w, &mut w_next);
        prev_e = e_next;
    }

    best_w
}

/// Build a topology-agnostic Bounded Biharmonic Weights ($\Delta^2 w_k = 0$) $K$-handle deformation
/// cage on an arbitrary triangle mesh via Farthest-Point Sampling (or user-specified anchor
/// points), intrinsic Dijkstra geodesic Shepard initialization $w^{(0)}$, and exact thin-shell
/// bi-Laplacian energy minimization $\min \frac{1}{2} \sum_k w_k^T (L M^{-1} L) w_k$ via
/// preconditioned Nesterov accelerated projected gradient with Duchi simplex projection.
///
/// Guarantees:
/// - **Partition of unity & non-negativity**: $\sum_{m=0}^3 w_m(v) = 1.0$, $w_m(v) \ge 0$ everywhere.
/// - **Smooth Kronecker delta (zero 1-vertex spike)**: $w_k(h_k) = 1$, $w_{j \neq k}(h_k) = 0$,
///   and $C^1$ smooth support across 1-ring handle neighbors.
/// - **Monotonic bending-energy reduction**: $E(W_{\text{final}}) \le E(W^{(0)})$ strictly guaranteed.
/// - **Zero humanoid assumption**: works identically on vehicles, terrain, props, foliage, or reliefs.
pub fn build_harmonic_cage(
    positions: &[[f64; 3]],
    triangles: &[[u32; 3]],
    k_handles: usize,
    explicit_anchors: Option<&[[f64; 3]]>,
) -> Result<HarmonicCage> {
    let n = positions.len();
    if n == 0 {
        return Err(EngineError::msg(
            "build_harmonic_cage requires non-empty mesh positions",
        ));
    }

    // Sanitize non-finite input coordinates upfront so centroid, FPS, and anchors never emit NaN.
    let finite_centroid = {
        let mut c = [0.0f64; 3];
        let mut cnt = 0usize;
        for p in positions {
            if p[0].is_finite() && p[1].is_finite() && p[2].is_finite() {
                c[0] += p[0];
                c[1] += p[1];
                c[2] += p[2];
                cnt += 1;
            }
        }
        if cnt > 0 {
            let inv = 1.0 / cnt as f64;
            [c[0] * inv, c[1] * inv, c[2] * inv]
        } else {
            [0.0; 3]
        }
    };
    let clean_pos: Vec<[f64; 3]> = positions
        .iter()
        .map(|p| {
            [
                if p[0].is_finite() {
                    p[0]
                } else {
                    finite_centroid[0]
                },
                if p[1].is_finite() {
                    p[1]
                } else {
                    finite_centroid[1]
                },
                if p[2].is_finite() {
                    p[2]
                } else {
                    finite_centroid[2]
                },
            ]
        })
        .collect();

    let k_req = k_handles.clamp(1, n.min(64));

    // Step 1: Select K handle anchor vertices.
    let mut handle_verts: Vec<usize> = Vec::with_capacity(k_req);
    if let Some(anchors) = explicit_anchors
        && !anchors.is_empty()
    {
        for &a in anchors.iter().take(64) {
            if !(a[0].is_finite() && a[1].is_finite() && a[2].is_finite()) {
                continue;
            }
            let mut best_v = 0usize;
            let mut best_d2 = f64::INFINITY;
            for (vi, &p) in clean_pos.iter().enumerate() {
                if handle_verts.contains(&vi) {
                    continue;
                }
                let d2 = dist2(a, p);
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_v = vi;
                }
            }
            if !handle_verts.contains(&best_v) {
                handle_verts.push(best_v);
            }
        }
    }

    if handle_verts.is_empty() {
        let mut first = 0usize;
        let mut best_d2 = -1.0f64;
        for (vi, &p) in clean_pos.iter().enumerate() {
            let d2 = dist2(p, finite_centroid);
            if d2 > best_d2 {
                best_d2 = d2;
                first = vi;
            }
        }
        handle_verts.push(first);

        let mut min_d2: Vec<f64> = clean_pos
            .iter()
            .map(|&p| dist2(p, clean_pos[first]))
            .collect();
        while handle_verts.len() < k_req {
            let mut next_v = 0usize;
            let mut max_d2 = -1.0f64;
            for (vi, &d2) in min_d2.iter().enumerate() {
                if d2 > max_d2 {
                    max_d2 = d2;
                    next_v = vi;
                }
            }
            if max_d2 <= 1e-18 || handle_verts.contains(&next_v) {
                break;
            }
            handle_verts.push(next_v);
            let pv = clean_pos[next_v];
            for (vi, d2) in min_d2.iter_mut().enumerate() {
                *d2 = d2.min(dist2(clean_pos[vi], pv));
            }
        }
    }

    let k = handle_verts.len();
    if k == 1 {
        let hv = handle_verts[0];
        let handles = vec![CageHandle {
            index: 0,
            name: "handle_0_center".to_owned(),
            vertex_index: hv,
            anchor_world: clean_pos[hv],
        }];
        return Ok(HarmonicCage {
            handles,
            joints: vec![[0, 0, 0, 0]; n],
            weights: vec![[1.0, 0.0, 0.0, 0.0]; n],
        });
    }

    // Step 2: Construct exact positive cotangent Laplacian L and lumped barycentric mass M.
    let op = CotangentOperator::build(&clean_pos, triangles);

    let mut is_handle = vec![None::<usize>; n];
    for (hi, &hv) in handle_verts.iter().enumerate() {
        is_handle[hv] = Some(hi);
    }

    // Step 3: Intrinsic Dijkstra geodesic Shepard initialization w^(0) (good initial basin).
    let shepard = compute_geodesic_shepard_weights(&clean_pos, &op, &handle_verts, &is_handle);

    // Step 4: Minimize true thin-shell bi-Laplacian bending energy 0.5 * sum_k w_k^T L M^-1 L w_k
    // on the probability simplex with pinned handle Dirichlet constraints.
    let per_handle = solve_bounded_biharmonic_weights(&op, shepard, &is_handle);

    // Step 5: Extract top-4 normalized skinning weights per vertex.
    let mut joints = Vec::with_capacity(n);
    let mut weights = Vec::with_capacity(n);
    for vi in 0..n {
        if let Some(h_owner) = is_handle[vi] {
            joints.push([h_owner as u16, 0, 0, 0]);
            weights.push([1.0, 0.0, 0.0, 0.0]);
            continue;
        }
        let mut pairs: Vec<(u16, f64)> = (0..k)
            .map(|hi| (hi as u16, per_handle[hi][vi].max(0.0)))
            .collect();
        pairs.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        let mut j4 = [0u16; 4];
        let mut w4 = [0.0f64; 4];
        let mut sum = 0.0f64;
        for m in 0..pairs.len().min(4) {
            j4[m] = pairs[m].0;
            w4[m] = pairs[m].1;
            sum += pairs[m].1;
        }
        if sum > 1e-12 {
            let inv = 1.0 / sum;
            joints.push(j4);
            weights.push([
                (w4[0] * inv) as f32,
                (w4[1] * inv) as f32,
                (w4[2] * inv) as f32,
                (w4[3] * inv) as f32,
            ]);
        } else {
            joints.push([0, 0, 0, 0]);
            weights.push([1.0, 0.0, 0.0, 0.0]);
        }
    }

    // Step 6: Assign human/agent-readable spatial names to handles relative to mesh center.
    let handles: Vec<CageHandle> = handle_verts
        .iter()
        .enumerate()
        .map(|(idx, &vi)| {
            let p = clean_pos[vi];
            let d = sub3(p, finite_centroid);
            let tag = spatial_handle_tag(d);
            CageHandle {
                index: idx,
                name: format!("handle_{idx}_{tag}"),
                vertex_index: vi,
                anchor_world: p,
            }
        })
        .collect();

    Ok(HarmonicCage {
        handles,
        joints,
        weights,
    })
}

#[derive(Clone, Copy, PartialEq)]
struct MinDistNode {
    d: f64,
    v: usize,
}

impl Eq for MinDistNode {}

impl Ord for MinDistNode {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .d
            .total_cmp(&self.d)
            .then_with(|| self.v.cmp(&other.v))
    }
}

impl PartialOrd for MinDistNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn spatial_handle_tag(d: [f64; 3]) -> &'static str {
    let ax = d[0].abs();
    let ay = d[1].abs();
    let az = d[2].abs();
    if ax.max(ay).max(az) < 1e-5 {
        return "center";
    }
    if ay >= ax && ay >= az {
        // Kerf world space: +Y is down, -Y is up.
        if d[1] < 0.0 {
            "top"
        } else {
            "bottom"
        }
    } else if ax >= ay && ax >= az {
        if d[0] < 0.0 {
            "left"
        } else {
            "right"
        }
    } else if d[2] < 0.0 {
        "front"
    } else {
        "back"
    }
}

/// Exact 9-term unnormalized real Order-2 Spherical Harmonics basis for unit world normal `n`:
/// `B(n) = [1.0, ny, nz, nx, nx*ny, ny*nz, 3.0*nz*nz - 1.0, nx*nz, nx*nx - ny*ny]`,
/// shared identically by `kerf-compose::draw::three_d::eval_sh_order2` and `kerf-gpu::depth.wgsl::sh_eval`.
#[inline]
fn sh9_basis(n: [f64; 3]) -> [f64; 9] {
    let (x, y, z) = (n[0], n[1], n[2]);
    [
        1.0,
        y,
        z,
        x,
        x * y,
        y * z,
        3.0 * z * z - 1.0,
        x * z,
        x * x - y * y,
    ]
}

/// Estimated scene illumination from observed surface normals and linear radiance via
/// Order-1 ($L_0, L_1$) and Order-2 ($L_0, L_1, L_2$) Spherical Harmonics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShLightProbe {
    /// Order-1 SH coefficients per RGB channel: `[c0, cx, cy, cz]` where
    /// `E(n) ≈ c0 + cx*nx + cy*ny + cz*nz`.
    pub sh_rgb: [[f64; 4]; 3],
    /// Order-2 SH coefficients per RGB channel (`[[r0..r8], [g0..g8], [b0..b8]]`) over the exact
    /// 9-term basis `[1, ny, nz, nx, nx*ny, ny*nz, 3*nz*nz - 1, nx*nz, nx*nx - ny*ny]`.
    #[serde(default)]
    pub sh9_rgb: [[f64; 9]; 3],
    /// Extracted ambient light linear RGB `[r, g, b]`.
    pub ambient_rgb: [f64; 3],
    /// Unit direction pointing *toward* the dominant key light in Kerf world coordinates.
    pub key_to_light_dir: [f64; 3],
    /// Unit shine direction for Kerf's `gen=light@1 kind=directional` (`-key_to_light_dir`).
    pub key_shine_dir: [f64; 3],
    /// Extracted key light normalized linear RGB tint `[r, g, b]`.
    pub key_color_rgb: [f64; 3],
    /// Extracted key light scalar intensity.
    pub key_intensity: f64,
    /// Number of valid surface samples used in the fit.
    pub sample_count: usize,
}

impl ShLightProbe {
    /// Flat 27-float Order-2 SH coefficient buffer `[r0..r8, g0..g8, b0..b8]` matching
    /// `kerf-compose::draw::three_d` and `kerf-gpu::depth.wgsl::sh_eval`.
    pub fn sh_coeffs_flat(&self) -> [f64; 27] {
        let mut out = [0.0f64; 27];
        out[0..9].copy_from_slice(&self.sh9_rgb[0]);
        out[9..18].copy_from_slice(&self.sh9_rgb[1]);
        out[18..27].copy_from_slice(&self.sh9_rgb[2]);
        out
    }

    /// Evaluate Order-2 SH irradiance `max(E(n), 0)` at world normal `normal`.
    pub fn eval_sh9(&self, normal: [f64; 3]) -> [f64; 3] {
        let b = sh9_basis(unit3(normal));
        [0, 1, 2].map(|ch| {
            let mut acc = 0.0;
            for (c, bv) in self.sh9_rgb[ch].iter().zip(&b) {
                acc += c * bv;
            }
            acc.max(0.0)
        })
    }

    /// Evaluate legacy Order-1 SH irradiance `max(E(n), 0)` at world normal `normal`.
    pub fn eval_sh4(&self, normal: [f64; 3]) -> [f64; 3] {
        let n = unit3(normal);
        [0, 1, 2].map(|ch| {
            (self.sh_rgb[ch][0]
                + self.sh_rgb[ch][1] * n[0]
                + self.sh_rgb[ch][2] * n[1]
                + self.sh_rgb[ch][3] * n[2])
                .max(0.0)
        })
    }
}

/// Fit Order-1 ($4 \times 4$) and Order-2 ($9 \times 9$) Spherical Harmonics irradiance probes
/// from `(world_normal, linear_rgb)` samples via Tikhonov-regularized normal equations.
pub fn estimate_sh_lighting(samples: &[([f64; 3], [f32; 3])]) -> ShLightProbe {
    let mut ata4 = [[0.0f64; 4]; 4];
    let mut aty4 = [[0.0f64; 4]; 3];
    let mut ata9 = [[0.0f64; 9]; 9];
    let mut aty9 = [[0.0f64; 9]; 3];
    let mut count = 0usize;

    for &(n_raw, rgb) in samples {
        let len = norm3(n_raw);
        if !(len > 1e-6 && len.is_finite()) {
            continue;
        }
        if !(rgb[0].is_finite() && rgb[1].is_finite() && rgb[2].is_finite()) {
            continue;
        }
        let n = [n_raw[0] / len, n_raw[1] / len, n_raw[2] / len];
        let b4 = [1.0, n[0], n[1], n[2]];
        let b9 = sh9_basis(n);
        let y_rgb = [
            f64::from(rgb[0].max(0.0)),
            f64::from(rgb[1].max(0.0)),
            f64::from(rgb[2].max(0.0)),
        ];
        for r in 0..4 {
            for c in 0..4 {
                ata4[r][c] += b4[r] * b4[c];
            }
            for ch in 0..3 {
                aty4[ch][r] += b4[r] * y_rgb[ch];
            }
        }
        for r in 0..9 {
            for c in 0..9 {
                ata9[r][c] += b9[r] * b9[c];
            }
            for ch in 0..3 {
                aty9[ch][r] += b9[r] * y_rgb[ch];
            }
        }
        count += 1;
    }

    if count == 0 {
        return ShLightProbe {
            sh_rgb: [[0.5, 0.0, 0.0, 0.0]; 3],
            sh9_rgb: [[0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 3],
            ambient_rgb: [0.45, 0.45, 0.45],
            key_to_light_dir: [0.0, -FRAC_1_SQRT_2, -FRAC_1_SQRT_2],
            key_shine_dir: [0.0, FRAC_1_SQRT_2, FRAC_1_SQRT_2],
            key_color_rgb: [1.0, 1.0, 1.0],
            key_intensity: 0.8,
            sample_count: 0,
        };
    }

    // Mild Tikhonov regularization scaled by sample count prevents degeneracy on flat sheets
    // (where all normals point in nearly one direction).
    let lambda4 = (count as f64 * 1e-3).max(1e-4);
    for (i, row) in ata4.iter_mut().enumerate() {
        row[i] += lambda4;
    }
    let cnt_f = count as f64;
    let reg9 = [
        (cnt_f * 1e-5).max(1e-6),
        (cnt_f * 1e-4).max(1e-5),
        (cnt_f * 1e-4).max(1e-5),
        (cnt_f * 1e-4).max(1e-5),
        (cnt_f * 5e-4).max(1e-4),
        (cnt_f * 5e-4).max(1e-4),
        (cnt_f * 5e-4).max(1e-4),
        (cnt_f * 5e-4).max(1e-4),
        (cnt_f * 5e-4).max(1e-4),
    ];
    for (i, row) in ata9.iter_mut().enumerate() {
        row[i] += reg9[i];
    }

    let mut sh_rgb = [[0.0f64; 4]; 3];
    let mut sh9_rgb = [[0.0f64; 9]; 3];
    for ch in 0..3 {
        sh_rgb[ch] = solve_4x4(ata4, aty4[ch]).unwrap_or([0.5, 0.0, 0.0, 0.0]);
        sh9_rgb[ch] = solve_9x9(ata9, aty9[ch]).unwrap_or([
            sh_rgb[ch][0],
            sh_rgb[ch][2],
            sh_rgb[ch][3],
            sh_rgb[ch][1],
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
        ]);
    }

    // Extract dominant key light direction from luminance-weighted L1 gradient.
    let luma_grad = [
        0.2126 * sh_rgb[0][1] + 0.7152 * sh_rgb[1][1] + 0.0722 * sh_rgb[2][1],
        0.2126 * sh_rgb[0][2] + 0.7152 * sh_rgb[1][2] + 0.0722 * sh_rgb[2][2],
        0.2126 * sh_rgb[0][3] + 0.7152 * sh_rgb[1][3] + 0.0722 * sh_rgb[2][3],
    ];
    let grad_mag = norm3(luma_grad);
    let key_to_light_dir = if grad_mag > 1e-6 {
        [
            luma_grad[0] / grad_mag,
            luma_grad[1] / grad_mag,
            luma_grad[2] / grad_mag,
        ]
    } else {
        // Gentle default front-top key light in Kerf coordinates (-Y up, -Z toward camera).
        unit3([-0.3, -0.65, -0.7])
    };
    let key_shine_dir = [
        -key_to_light_dir[0],
        -key_to_light_dir[1],
        -key_to_light_dir[2],
    ];

    // Project each RGB channel's L1 vector onto `key_to_light_dir` to recover key color & intensity.
    let key_proj = [0, 1, 2].map(|ch| {
        (sh_rgb[ch][1] * key_to_light_dir[0]
            + sh_rgb[ch][2] * key_to_light_dir[1]
            + sh_rgb[ch][3] * key_to_light_dir[2])
            .max(0.0)
    });
    // For a Lambertian diffuse hemisphere, the first-order SH coefficient equals `(2/3) * I`
    // while `c0 = ambient + 0.25 * I` (approx). Recover balanced key + ambient energy.
    let key_raw = [key_proj[0] * 1.5, key_proj[1] * 1.5, key_proj[2] * 1.5];
    let key_max = key_raw[0].max(key_raw[1]).max(key_raw[2]);
    let (key_color_rgb, key_intensity) = if key_max > 1e-4 {
        (
            [
                key_raw[0] / key_max,
                key_raw[1] / key_max,
                key_raw[2] / key_max,
            ],
            key_max.clamp(0.15, 4.0),
        )
    } else {
        ([1.0, 1.0, 1.0], 0.35)
    };
    let ambient_rgb = [0, 1, 2].map(|ch| (sh_rgb[ch][0] - 0.35 * key_raw[ch]).clamp(0.08, 1.5));

    ShLightProbe {
        sh_rgb,
        sh9_rgb,
        ambient_rgb,
        key_to_light_dir,
        key_shine_dir,
        key_color_rgb,
        key_intensity,
        sample_count: count,
    }
}

/// JSON specification consumed by `kerf world bake <spec.json>` for fast Rust/Rayon execution
/// from Python (`kerf.world`) or direct CLI calls.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeSpec {
    /// Inline vertex positions (`[[x, y, z], ...]`) in Kerf world space (frame heights).
    #[serde(default)]
    pub positions: Option<Vec<[f64; 3]>>,
    /// Raw little-endian `f64` binary file of `N * 3` positions (faster for large meshes).
    #[serde(default)]
    pub positions_f64_path: Option<PathBuf>,
    /// Inline vertex UVs (`[[u, v], ...]`).
    #[serde(default)]
    pub uvs: Option<Vec<[f32; 2]>>,
    /// Raw little-endian `f32` binary file of `N * 2` UVs.
    #[serde(default)]
    pub uvs_f32_path: Option<PathBuf>,
    /// Inline triangle indices (`[[i0, i1, i2], ...]`).
    #[serde(default)]
    pub triangles: Option<Vec<[u32; 3]>>,
    /// Raw little-endian `u32` binary file of `T * 3` triangle indices.
    #[serde(default)]
    pub triangles_u32_path: Option<PathBuf>,
    /// Multi-frame observations to projectively fuse into the UV atlas.
    #[serde(default)]
    pub observations: Vec<ObservationSpec>,
    /// Output atlas width in texels (default 512).
    #[serde(default = "default_atlas_dim")]
    pub atlas_width: u32,
    /// Output atlas height in texels (default 512).
    #[serde(default = "default_atlas_dim")]
    pub atlas_height: u32,
    /// Optional path to write the baked raw RGB `u8` atlas (`atlas_width * atlas_height * 3`).
    #[serde(default)]
    pub out_atlas_rgb_path: Option<PathBuf>,
    /// Optional path to write the baked Rank-2 specular residual RGB `u8` atlas (only written
    /// when a directional specular lobe is active).
    #[serde(default)]
    pub out_specular_rgb_path: Option<PathBuf>,
    /// Atlas baking configuration.
    #[serde(default)]
    pub config: AtlasBakeConfig,
    /// Optional Bounded Biharmonic cage handle count (`> 0` builds a BBW cage).
    #[serde(default)]
    pub k_handles: Option<usize>,
    /// Optional explicit anchor positions in Kerf world coordinates.
    #[serde(default)]
    pub explicit_anchors: Option<Vec<[f64; 3]>>,
    /// Optional path to write cage `joints` (`N * 4` little-endian `u16`) + `weights` (`N * 4` `f32`).
    #[serde(default)]
    pub out_cage_joints_path: Option<PathBuf>,
    #[serde(default)]
    pub out_cage_weights_path: Option<PathBuf>,
    /// Whether to estimate Order-2 Spherical Harmonics lighting from the baked atlas + normals.
    #[serde(default)]
    pub estimate_lighting: bool,
}

const fn default_atlas_dim() -> u32 {
    512
}

/// One observation entry inside [`WorldBakeSpec`] or [`WorldBakeBatchSpec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObservationSpec {
    pub width: u32,
    pub height: u32,
    /// Inline flat `u8` RGB array (`width * height * 3`), for small tests.
    #[serde(default)]
    pub rgb_u8: Option<Vec<u8>>,
    /// Path to raw `u8` RGB bytes (`width * height * 3`), for high-res frames.
    #[serde(default)]
    pub rgb_path: Option<PathBuf>,
    pub camera: WorldCameraKey,
    #[serde(default)]
    pub object_pose: Option<RigidFramePose>,
    /// Optional inline `u8` validity mask (`width * height`).
    #[serde(default)]
    pub valid_mask: Option<Vec<u8>>,
    /// Optional path to raw `u8` validity mask (`width * height`).
    #[serde(default)]
    pub valid_mask_path: Option<PathBuf>,
    /// Optional raw little-endian `f64` binary file of `N * 3` deformed vertex positions at this
    /// frame (enables non-rigid multi-frame atlas fusion).
    #[serde(default)]
    pub deformed_positions_f64_path: Option<PathBuf>,
}

/// Structured JSON report returned by [`run_world_bake_spec`] and per object in
/// [`WorldBakeBatchReport`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub vertex_count: usize,
    pub triangle_count: usize,
    pub mid_world: [f64; 3],
    pub tall_world: f64,
    pub bbox_min: [f64; 3],
    pub bbox_max: [f64; 3],
    pub atlas_width: u32,
    pub atlas_height: u32,
    pub total_mesh_texels: usize,
    pub observed_texels: usize,
    pub filled_texels: usize,
    pub observed_ratio: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_atlas_rgb_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out_specular_rgb_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specular_gain: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specular_dir_world: Option<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specular_exponent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handles: Option<Vec<CageHandle>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_probe: Option<ShLightProbe>,
}

/// Per-object specification inside a [`WorldBakeBatchSpec`], reusing the batch's pre-loaded and
/// pre-linearized video frame observations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeObjectSpec {
    /// Optional identifier echoed into the corresponding [`WorldBakeReport`] (e.g. `"bg_shell"`).
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub positions: Option<Vec<[f64; 3]>>,
    #[serde(default)]
    pub positions_f64_path: Option<PathBuf>,
    #[serde(default)]
    pub uvs: Option<Vec<[f32; 2]>>,
    #[serde(default)]
    pub uvs_f32_path: Option<PathBuf>,
    #[serde(default)]
    pub triangles: Option<Vec<[u32; 3]>>,
    #[serde(default)]
    pub triangles_u32_path: Option<PathBuf>,
    /// Optional per-frame inline validity masks overriding the shared observation masks.
    #[serde(default)]
    pub valid_masks: Option<Vec<Option<Vec<u8>>>>,
    /// Optional per-frame raw validity mask paths overriding the shared observation masks.
    #[serde(default)]
    pub valid_mask_paths: Option<Vec<Option<PathBuf>>>,
    /// Optional per-frame rigid object poses overriding the shared observation poses.
    #[serde(default)]
    pub object_poses: Option<Vec<Option<RigidFramePose>>>,
    /// Optional per-frame deformed vertex position binary paths (`N * 3` little-endian `f64`).
    #[serde(default)]
    pub deformed_positions_f64_paths: Option<Vec<Option<PathBuf>>>,
    #[serde(default = "default_atlas_dim")]
    pub atlas_width: u32,
    #[serde(default = "default_atlas_dim")]
    pub atlas_height: u32,
    #[serde(default)]
    pub out_atlas_rgb_path: Option<PathBuf>,
    #[serde(default)]
    pub out_specular_rgb_path: Option<PathBuf>,
    #[serde(default)]
    pub config: AtlasBakeConfig,
    #[serde(default)]
    pub k_handles: Option<usize>,
    #[serde(default)]
    pub explicit_anchors: Option<Vec<[f64; 3]>>,
    #[serde(default)]
    pub out_cage_joints_path: Option<PathBuf>,
    #[serde(default)]
    pub out_cage_weights_path: Option<PathBuf>,
    #[serde(default)]
    pub estimate_lighting: bool,
}

/// Multi-object batch bake specification sharing one set of video frame observations (reads &
/// sRGB-linearizes RGB video frames once across `[bg_shell, fg_0, ...]`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeBatchSpec {
    #[serde(default)]
    pub observations: Vec<ObservationSpec>,
    #[serde(default)]
    pub objects: Vec<WorldBakeObjectSpec>,
}

/// Structured report returned by [`run_world_bake_batch_spec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeBatchReport {
    pub objects: Vec<WorldBakeReport>,
}

/// Shared pre-loaded and pre-linearized frame observation reused across all objects in a batch.
struct SharedObservationFrame {
    width: u32,
    height: u32,
    aspect: f64,
    cam: Camera,
    default_pose: Option<RigidFramePose>,
    default_mask: Option<Vec<u8>>,
    default_deformed_positions: Option<Vec<[f64; 3]>>,
    linear_rgb: Vec<[f32; 3]>,
}

fn resolve_rel_path(base_dir: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

fn load_shared_observations(
    specs: &[ObservationSpec],
    base_dir: &Path,
) -> Result<Vec<SharedObservationFrame>> {
    let lut = &*SRGB_TO_LINEAR_LUT;
    specs
        .par_iter()
        .enumerate()
        .map(|(i, o)| {
            let expected_rgb = (o.width as usize)
                .saturating_mul(o.height as usize)
                .saturating_mul(3);
            let rgb_u8 = if let Some(raw) = &o.rgb_u8 {
                raw.clone()
            } else if let Some(path) = &o.rgb_path {
                std::fs::read(resolve_rel_path(base_dir, path)).map_err(|e| {
                    EngineError::msg(format!("reading observation rgb {}: {e}", path.display()))
                })?
            } else {
                return Err(EngineError::msg(
                    "observation requires `rgb_u8` or `rgb_path`",
                ));
            };
            if o.width == 0 || o.height == 0 || rgb_u8.len() != expected_rgb {
                return Err(EngineError::msg(format!(
                    "observation {i} rgb length {} != {}*{}*3",
                    rgb_u8.len(),
                    o.width,
                    o.height
                )));
            }
            let linear_rgb: Vec<[f32; 3]> = rgb_u8
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| [lut[c[0] as usize], lut[c[1] as usize], lut[c[2] as usize]])
                .collect();

            let default_mask = if let Some(m) = &o.valid_mask {
                let expected_m = (o.width as usize).saturating_mul(o.height as usize);
                if m.len() != expected_m {
                    return Err(EngineError::msg(format!(
                        "observation {i} mask length {} != {}*{}",
                        m.len(),
                        o.width,
                        o.height
                    )));
                }
                Some(m.clone())
            } else if let Some(path) = &o.valid_mask_path {
                let m = std::fs::read(resolve_rel_path(base_dir, path)).map_err(|e| {
                    EngineError::msg(format!("reading observation mask {}: {e}", path.display()))
                })?;
                let expected_m = (o.width as usize).saturating_mul(o.height as usize);
                if m.len() != expected_m {
                    return Err(EngineError::msg(format!(
                        "observation {i} mask length {} != {}*{}",
                        m.len(),
                        o.width,
                        o.height
                    )));
                }
                Some(m)
            } else {
                None
            };

            let default_deformed_positions = if let Some(path) = &o.deformed_positions_f64_path {
                Some(read_f64_triples(&resolve_rel_path(base_dir, path))?)
            } else {
                None
            };

            let aspect = o.width as f64 / o.height as f64;
            let cam = o.camera.to_kerf_camera(aspect);
            Ok(SharedObservationFrame {
                width: o.width,
                height: o.height,
                aspect,
                cam,
                default_pose: o.object_pose,
                default_mask,
                default_deformed_positions,
                linear_rgb,
            })
        })
        .collect()
}

fn bake_object_with_shared_frames(
    obj: &WorldBakeObjectSpec,
    shared: &[SharedObservationFrame],
    base_dir: &Path,
) -> Result<WorldBakeReport> {
    let resolve = |p: &Path| resolve_rel_path(base_dir, p);

    let positions: Vec<[f64; 3]> = if let Some(p) = &obj.positions {
        p.clone()
    } else if let Some(path) = &obj.positions_f64_path {
        read_f64_triples(&resolve(path))?
    } else {
        return Err(EngineError::msg(
            "WorldBakeSpec requires `positions` or `positions_f64_path`",
        ));
    };

    let uvs: Vec<[f32; 2]> = if let Some(u) = &obj.uvs {
        u.clone()
    } else if let Some(path) = &obj.uvs_f32_path {
        read_f32_pairs(&resolve(path))?
    } else {
        vec![[0.5, 0.5]; positions.len()]
    };

    let triangles: Vec<[u32; 3]> = if let Some(t) = &obj.triangles {
        t.clone()
    } else if let Some(path) = &obj.triangles_u32_path {
        read_u32_triples(&resolve(path))?
    } else {
        return Err(EngineError::msg(
            "WorldBakeSpec requires `triangles` or `triangles_u32_path`",
        ));
    };

    let placement = world_to_gltf_centered(&positions);
    let normals = compute_vertex_normals(&positions, &triangles);

    let mut total_mesh_texels = 0usize;
    let mut observed_texels = 0usize;
    let mut filled_texels = 0usize;
    let mut observed_ratio = 0.0f64;
    let mut out_atlas_path: Option<PathBuf> = None;
    let mut out_specular_path: Option<PathBuf> = None;
    let mut specular_gain: Option<f64> = None;
    let mut specular_dir_world: Option<[f64; 3]> = None;
    let mut specular_exponent: Option<f64> = None;
    let mut light_probe: Option<ShLightProbe> = None;

    if !shared.is_empty() {
        let n_obs = shared.len();
        if let Some(ms) = &obj.valid_masks
            && !ms.is_empty()
            && ms.len() != n_obs
        {
            return Err(EngineError::msg(format!(
                "object valid_masks length {} != observations length {n_obs}",
                ms.len()
            )));
        }
        if let Some(mps) = &obj.valid_mask_paths
            && !mps.is_empty()
            && mps.len() != n_obs
        {
            return Err(EngineError::msg(format!(
                "object valid_mask_paths length {} != observations length {n_obs}",
                mps.len()
            )));
        }
        if let Some(ps) = &obj.object_poses
            && !ps.is_empty()
            && ps.len() != n_obs
        {
            return Err(EngineError::msg(format!(
                "object_poses length {} != observations length {n_obs}",
                ps.len()
            )));
        }
        if let Some(dps) = &obj.deformed_positions_f64_paths
            && !dps.is_empty()
            && dps.len() != n_obs
        {
            return Err(EngineError::msg(format!(
                "deformed_positions_f64_paths length {} != observations length {n_obs}",
                dps.len()
            )));
        }

        // Load optional per-object per-frame mask / deformed-position overrides.
        let mut owned_masks: Vec<Option<Vec<u8>>> = vec![None; n_obs];
        for (i, frame) in shared.iter().enumerate() {
            let expected_m = (frame.width as usize).saturating_mul(frame.height as usize);
            if let Some(ms) = &obj.valid_masks
                && let Some(Some(m)) = ms.get(i)
            {
                if m.len() != expected_m {
                    return Err(EngineError::msg(format!(
                        "object mask {i} length {} != {}*{}",
                        m.len(),
                        frame.width,
                        frame.height
                    )));
                }
                owned_masks[i] = Some(m.clone());
            } else if let Some(mps) = &obj.valid_mask_paths
                && let Some(Some(path)) = mps.get(i)
            {
                let m = std::fs::read(resolve(path)).map_err(|e| {
                    EngineError::msg(format!("reading object mask {}: {e}", path.display()))
                })?;
                if m.len() != expected_m {
                    return Err(EngineError::msg(format!(
                        "object mask {i} length {} != {}*{}",
                        m.len(),
                        frame.width,
                        frame.height
                    )));
                }
                owned_masks[i] = Some(m);
            }
        }

        let mut owned_def_pos: Vec<Option<Vec<[f64; 3]>>> = vec![None; n_obs];
        if let Some(dps) = &obj.deformed_positions_f64_paths {
            for (i, opt_path) in dps.iter().enumerate() {
                if let Some(path) = opt_path {
                    let dp = read_f64_triples(&resolve(path))?;
                    if dp.len() != positions.len() {
                        return Err(EngineError::msg(format!(
                            "object deformed_positions {i} length {} != vertex count {}",
                            dp.len(),
                            positions.len()
                        )));
                    }
                    owned_def_pos[i] = Some(dp);
                }
            }
        }
        for (i, frame) in shared.iter().enumerate() {
            if owned_def_pos[i].is_none()
                && let Some(dp) = &frame.default_deformed_positions
                && dp.len() != positions.len()
            {
                return Err(EngineError::msg(format!(
                    "observation {i} deformed_positions length {} != vertex count {}",
                    dp.len(),
                    positions.len()
                )));
            }
        }

        let obs_refs: Vec<LinearObsRef<'_>> = shared
            .iter()
            .enumerate()
            .map(|(i, frame)| {
                let pose = obj
                    .object_poses
                    .as_ref()
                    .and_then(|ps| ps.get(i).copied().flatten())
                    .or(frame.default_pose)
                    .unwrap_or_default();
                let valid_mask = owned_masks[i].as_deref().or(frame.default_mask.as_deref());
                let deformed_positions = owned_def_pos[i]
                    .as_deref()
                    .or(frame.default_deformed_positions.as_deref());
                LinearObsRef {
                    width: frame.width,
                    height: frame.height,
                    aspect: frame.aspect,
                    cam: frame.cam,
                    pose,
                    linear_rgb: frame.linear_rgb.as_slice(),
                    valid_mask,
                    deformed_positions,
                }
            })
            .collect();

        let baked = bake_multiframe_uv_atlas_linear(
            AtlasMeshRef {
                positions: &positions,
                normals: Some(&normals),
                uvs: &uvs,
                triangles: &triangles,
            },
            &obs_refs,
            obj.atlas_width,
            obj.atlas_height,
            obj.config,
        )?;

        if let Some(out) = &obj.out_atlas_rgb_path {
            let abs = resolve(out);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    EngineError::msg(format!("creating atlas dir {}: {e}", parent.display()))
                })?;
            }
            std::fs::write(&abs, &baked.rgb_u8)
                .map_err(|e| EngineError::msg(format!("writing atlas {}: {e}", abs.display())))?;
            out_atlas_path = Some(abs);
        }

        if let Some(spec_bytes) = &baked.specular_rgb_u8 {
            specular_gain = Some(baked.specular_gain);
            specular_dir_world = Some(baked.specular_dir_world);
            specular_exponent = Some(baked.specular_exponent);
            if let Some(out_spec) = &obj.out_specular_rgb_path {
                let abs = resolve(out_spec);
                if let Some(parent) = abs.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        EngineError::msg(format!("creating specular dir {}: {e}", parent.display()))
                    })?;
                }
                std::fs::write(&abs, spec_bytes).map_err(|e| {
                    EngineError::msg(format!("writing specular atlas {}: {e}", abs.display()))
                })?;
                out_specular_path = Some(abs);
            }
        }

        if obj.estimate_lighting {
            let aw = baked.width as usize;
            let ah = baked.height as usize;
            let step = (positions.len() / 2048).max(1);
            let samples: Vec<([f64; 3], [f32; 3])> = positions
                .iter()
                .enumerate()
                .step_by(step)
                .map(|(vi, _)| {
                    let uv = uvs[vi];
                    let tx = ((f64::from(uv[0]) * aw as f64 - 0.5).round())
                        .clamp(0.0, (aw - 1) as f64) as usize;
                    let ty = ((f64::from(uv[1]) * ah as f64 - 0.5).round())
                        .clamp(0.0, (ah - 1) as f64) as usize;
                    (normals[vi], baked.linear_rgb[ty * aw + tx])
                })
                .collect();
            light_probe = Some(estimate_sh_lighting(&samples));
        }

        total_mesh_texels = baked.total_mesh_texels;
        observed_texels = baked.observed_texels;
        filled_texels = baked.filled_texels;
        observed_ratio = baked.observed_ratio;
    }

    let handles = if let Some(k) = obj.k_handles
        && k > 0
    {
        let cage = build_harmonic_cage(&positions, &triangles, k, obj.explicit_anchors.as_deref())?;
        if let Some(out_j) = &obj.out_cage_joints_path {
            let abs = resolve(out_j);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| EngineError::msg(format!("creating cage dir: {e}")))?;
            }
            let mut bytes = Vec::with_capacity(cage.joints.len() * 8);
            for j in &cage.joints {
                for &v in j {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            std::fs::write(&abs, &bytes)
                .map_err(|e| EngineError::msg(format!("writing cage joints: {e}")))?;
        }
        if let Some(out_w) = &obj.out_cage_weights_path {
            let abs = resolve(out_w);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| EngineError::msg(format!("creating cage dir: {e}")))?;
            }
            let mut bytes = Vec::with_capacity(cage.weights.len() * 16);
            for w in &cage.weights {
                for &v in w {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            std::fs::write(&abs, &bytes)
                .map_err(|e| EngineError::msg(format!("writing cage weights: {e}")))?;
        }
        Some(cage.handles)
    } else {
        None
    };

    Ok(WorldBakeReport {
        id: obj.id.clone(),
        vertex_count: positions.len(),
        triangle_count: triangles.len(),
        mid_world: placement.mid_world,
        tall_world: placement.tall_world,
        bbox_min: placement.bbox_min,
        bbox_max: placement.bbox_max,
        atlas_width: obj.atlas_width,
        atlas_height: obj.atlas_height,
        total_mesh_texels,
        observed_texels,
        filled_texels,
        observed_ratio,
        out_atlas_rgb_path: out_atlas_path,
        out_specular_rgb_path: out_specular_path,
        specular_gain,
        specular_dir_world,
        specular_exponent,
        handles,
        light_probe,
    })
}

/// Execute a single-object [`WorldBakeSpec`] from disk/memory (used by `kerf world bake`).
pub fn run_world_bake_spec(spec: &WorldBakeSpec, base_dir: &Path) -> Result<WorldBakeReport> {
    let shared = load_shared_observations(&spec.observations, base_dir)?;
    let obj = WorldBakeObjectSpec {
        id: None,
        positions: spec.positions.clone(),
        positions_f64_path: spec.positions_f64_path.clone(),
        uvs: spec.uvs.clone(),
        uvs_f32_path: spec.uvs_f32_path.clone(),
        triangles: spec.triangles.clone(),
        triangles_u32_path: spec.triangles_u32_path.clone(),
        valid_masks: None,
        valid_mask_paths: None,
        object_poses: None,
        deformed_positions_f64_paths: None,
        atlas_width: spec.atlas_width,
        atlas_height: spec.atlas_height,
        out_atlas_rgb_path: spec.out_atlas_rgb_path.clone(),
        out_specular_rgb_path: spec.out_specular_rgb_path.clone(),
        config: spec.config,
        k_handles: spec.k_handles,
        explicit_anchors: spec.explicit_anchors.clone(),
        out_cage_joints_path: spec.out_cage_joints_path.clone(),
        out_cage_weights_path: spec.out_cage_weights_path.clone(),
        estimate_lighting: spec.estimate_lighting,
    };
    bake_object_with_shared_frames(&obj, &shared, base_dir)
}

/// Execute a multi-object [`WorldBakeBatchSpec`] in one pass: reads and sRGB-linearizes the shared
/// video frame observations once, then bakes every object (`[bg_shell, fg_0, ...]`) in parallel.
pub fn run_world_bake_batch_spec(
    spec: &WorldBakeBatchSpec,
    base_dir: &Path,
) -> Result<WorldBakeBatchReport> {
    let shared = load_shared_observations(&spec.observations, base_dir)?;
    let objects: Result<Vec<WorldBakeReport>> = spec
        .objects
        .par_iter()
        .map(|obj| bake_object_with_shared_frames(obj, &shared, base_dir))
        .collect();
    Ok(WorldBakeBatchReport { objects: objects? })
}

fn read_f64_triples(path: &Path) -> Result<Vec<[f64; 3]>> {
    let bytes = std::fs::read(path)
        .map_err(|e| EngineError::msg(format!("reading {}: {e}", path.display())))?;
    if !bytes.len().is_multiple_of(24) {
        return Err(EngineError::msg(format!(
            "{}: byte length {} not divisible by 24",
            path.display(),
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<24>()
        .0
        .iter()
        .map(|c| {
            [
                f64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]),
                f64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]),
                f64::from_le_bytes([c[16], c[17], c[18], c[19], c[20], c[21], c[22], c[23]]),
            ]
        })
        .collect())
}

fn read_f32_pairs(path: &Path) -> Result<Vec<[f32; 2]>> {
    let bytes = std::fs::read(path)
        .map_err(|e| EngineError::msg(format!("reading {}: {e}", path.display())))?;
    if !bytes.len().is_multiple_of(8) {
        return Err(EngineError::msg(format!(
            "{}: byte length {} not divisible by 8",
            path.display(),
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| {
            [
                f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                f32::from_le_bytes([c[4], c[5], c[6], c[7]]),
            ]
        })
        .collect())
}

fn read_u32_triples(path: &Path) -> Result<Vec<[u32; 3]>> {
    let bytes = std::fs::read(path)
        .map_err(|e| EngineError::msg(format!("reading {}: {e}", path.display())))?;
    if !bytes.len().is_multiple_of(12) {
        return Err(EngineError::msg(format!(
            "{}: byte length {} not divisible by 12",
            path.display(),
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<12>()
        .0
        .iter()
        .map(|c| {
            [
                u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                u32::from_le_bytes([c[8], c[9], c[10], c[11]]),
            ]
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Low-level numerical helpers
// ---------------------------------------------------------------------------

#[inline]
fn sub3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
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
fn norm3(a: [f64; 3]) -> f64 {
    dot3(a, a).sqrt()
}

#[inline]
fn unit3(a: [f64; 3]) -> [f64; 3] {
    let l = norm3(a);
    if l > 1e-12 && l.is_finite() {
        [a[0] / l, a[1] / l, a[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

#[inline]
fn dist2(a: [f64; 3], b: [f64; 3]) -> f64 {
    let d = sub3(a, b);
    dot3(d, d)
}

#[inline]
fn luma64(rgb: [f64; 3]) -> f64 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

#[inline]
fn edge2d(ax: f64, ay: f64, bx: f64, by: f64, px: f64, py: f64) -> f64 {
    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
}

/// Robust multi-view RGB fusion: weighted coordinate median initialization (50% breakdown point)
/// followed by 2 Huber IRLS steps (`delta = 0.06` linear RGB) so a single ghosted/mis-tracked
/// frame cannot corrupt the baked UV texel.
fn fuse_multiview_huber(samples: &[([f64; 3], f64)]) -> ([f64; 3], f64) {
    if samples.len() == 1 {
        return samples[0];
    }
    let total_w: f64 = samples.iter().map(|(_, w)| *w).sum();
    if total_w <= 1e-12 {
        return ([0.0; 3], 0.0);
    }
    if samples.len() == 2 {
        let rgb = [0, 1, 2]
            .map(|c| (samples[0].0[c] * samples[0].1 + samples[1].0[c] * samples[1].1) / total_w);
        return (rgb, total_w);
    }
    // Weighted coordinate median initializer.
    let mut est = [0.0f64; 3];
    let mut vals: Vec<(f64, f64)> = Vec::with_capacity(samples.len());
    for c in 0..3 {
        vals.clear();
        for &(rgb, w) in samples {
            vals.push((rgb[c], w));
        }
        vals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let half = 0.5 * total_w;
        let mut cum = 0.0;
        let mut med = vals[vals.len() / 2].0;
        for &(v, w) in &vals {
            cum += w;
            if cum >= half {
                med = v;
                break;
            }
        }
        est[c] = med;
    }
    // 2 Huber IRLS refinement passes with isotropic RGB L2 residual.
    const HUBER_DELTA: f64 = 0.06;
    let mut eff_total = total_w;
    for _ in 0..2 {
        let mut num = [0.0f64; 3];
        let mut den = 0.0f64;
        for &(rgb, w) in samples {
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
            num[0] += rgb[0] * ww;
            num[1] += rgb[1] * ww;
            num[2] += rgb[2] * ww;
            den += ww;
        }
        if den > 1e-12 {
            est = [num[0] / den, num[1] / den, num[2] / den];
            eff_total = den;
        }
    }
    (est, eff_total)
}

static SRGB_TO_LINEAR_LUT: LazyLock<[f32; 256]> = LazyLock::new(srgb_to_linear_lut);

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
fn linear_to_srgb_u8(lin: f32) -> u8 {
    let c = lin.clamp(0.0, 1.0) as f64;
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Exact partial-pivoting Gaussian elimination on an $N \times N$ linear system.
fn solve_linear<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> Option<[f64; N]> {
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
        x[r] = s / a[r][r];
    }
    Some(x)
}

/// Exact partial-pivoting Gaussian elimination on a $4 \times 4$ linear system.
fn solve_4x4(a: [[f64; 4]; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    solve_linear(a, b)
}

/// Exact partial-pivoting Gaussian elimination on a $9 \times 9$ linear system.
fn solve_9x9(a: [[f64; 9]; 9], b: [f64; 9]) -> Option<[f64; 9]> {
    solve_linear(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    type GridMesh = (Vec<[f64; 3]>, Vec<[f32; 2]>, Vec<[u32; 3]>);

    fn make_grid_sheet(
        nx: usize,
        ny: usize,
        cam: WorldCameraKey,
        aspect: f64,
        depth: f64,
    ) -> GridMesh {
        let mut positions = Vec::with_capacity((nx + 1) * (ny + 1));
        let mut uvs = Vec::with_capacity((nx + 1) * (ny + 1));
        for iy in 0..=ny {
            let v = iy as f64 / ny as f64;
            for ix in 0..=nx {
                let u = ix as f64 / nx as f64;
                positions.push(cam.unproject_pixel(u, v, depth, aspect));
                uvs.push([u as f32, v as f32]);
            }
        }
        let mut triangles = Vec::with_capacity(nx * ny * 2);
        let row = (nx + 1) as u32;
        for iy in 0..ny as u32 {
            for ix in 0..nx as u32 {
                let a = iy * row + ix;
                let b = a + 1;
                let c = a + row;
                let d = c + 1;
                triangles.push([a, b, d]);
                triangles.push([a, d, c]);
            }
        }
        (positions, uvs, triangles)
    }

    #[test]
    fn camera_unproject_project_exact_bijection() {
        let aspect = 16.0 / 9.0;
        let cams = [
            WorldCameraKey::default(),
            WorldCameraKey {
                x: 0.25,
                y: -0.15,
                z: 0.35,
                pan: 18.5,
                tilt: -11.2,
                roll: 7.4,
                fov: 52.0,
            },
            WorldCameraKey {
                x: -0.4,
                y: 0.2,
                z: -0.3,
                pan: -32.0,
                tilt: 21.0,
                roll: -14.0,
                fov: 28.0,
            },
        ];
        for cam in cams {
            for &u in &[0.05, 0.25, 0.5, 0.8, 0.95] {
                for &v in &[0.1, 0.5, 0.9] {
                    for &ahead in &[0.4, 1.3737, 3.5] {
                        let p = cam.unproject_pixel(u, v, ahead, aspect);
                        let (u2, v2, d2) = cam.project_world(p, aspect).expect("visible");
                        assert!((u2 - u).abs() < 1e-11, "u mismatch: {u} vs {u2}");
                        assert!((v2 - v).abs() < 1e-11, "v mismatch: {v} vs {v2}");
                        assert!(
                            (d2 - ahead).abs() < 1e-11,
                            "depth mismatch: {ahead} vs {d2}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn multiframe_atlas_fuses_disoccluded_clean_plate_and_fills_hole() {
        let aspect = 1.0;
        let cam = WorldCameraKey::default();
        let depth = 1.3737387097;
        let (positions, uvs, triangles) = make_grid_sheet(16, 16, cam, aspect, depth);

        let w = 64usize;
        let h = 64usize;
        // Ground-truth red-green gradient image.
        let mut gt_rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                gt_rgb[idx] = ((x * 255) / (w - 1)) as u8;
                gt_rgb[idx + 1] = ((y * 255) / (h - 1)) as u8;
                gt_rgb[idx + 2] = 128;
            }
        }

        // Frame 0 has a bright magenta occluder on the left half (masked out).
        let mut f0_rgb = gt_rgb.clone();
        let mut f0_mask = vec![255u8; w * h];
        for y in 0..h {
            for x in 0..(w / 2 + 4) {
                f0_mask[y * w + x] = 0;
                let idx = (y * w + x) * 3;
                f0_rgb[idx] = 255;
                f0_rgb[idx + 1] = 0;
                f0_rgb[idx + 2] = 255;
            }
        }

        // Frame 1 has the occluder moved to the right half (revealing the left half!), plus a
        // small never-observed center patch (6x6) that the harmonic PDE must smoothly fill.
        let mut f1_rgb = gt_rgb.clone();
        let mut f1_mask = vec![255u8; w * h];
        for y in 0..h {
            for x in (w / 2 - 4)..w {
                f1_mask[y * w + x] = 0;
                let idx = (y * w + x) * 3;
                f1_rgb[idx] = 0;
                f1_rgb[idx + 1] = 255;
                f1_rgb[idx + 2] = 255;
            }
        }
        // Punch a tiny common hole at center `(28..36, 28..36)` masked in BOTH frames.
        for y in 28..36 {
            for x in 28..36 {
                f0_mask[y * w + x] = 0;
                f1_mask[y * w + x] = 0;
            }
        }

        let obs = vec![
            FrameObservation {
                width: w as u32,
                height: h as u32,
                rgb_u8: f0_rgb,
                camera: cam,
                object_pose: None,
                valid_mask: Some(f0_mask),
                deformed_positions: None,
            },
            FrameObservation {
                width: w as u32,
                height: h as u32,
                rgb_u8: f1_rgb,
                camera: cam,
                object_pose: None,
                valid_mask: Some(f1_mask),
                deformed_positions: None,
            },
        ];

        let baked = bake_multiframe_uv_atlas(
            AtlasMeshRef {
                positions: &positions,
                normals: None,
                uvs: &uvs,
                triangles: &triangles,
            },
            &obs,
            w as u32,
            h as u32,
            AtlasBakeConfig::default(),
        )
        .expect("atlas bake");

        assert!(
            baked.observed_ratio > 0.75,
            "observed_ratio={}",
            baked.observed_ratio
        );
        assert!(
            baked.filled_texels > 0,
            "expected PDE to fill the shared center hole"
        );

        // Compare baked clean-plate against ground-truth gradient across ALL pixels (including
        // disoccluded left/right halves AND PDE-filled center hole!): zero magenta/cyan bleed!
        let mut mse = 0.0f64;
        for i in 0..(w * h * 3) {
            let d = f64::from(baked.rgb_u8[i]) - f64::from(gt_rgb[i]);
            mse += d * d;
        }
        mse /= (w * h * 3) as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10();
        assert!(
            psnr > 34.0,
            "multi-frame clean-plate + harmonic PDE PSNR {psnr:.2} dB < 34 dB"
        );
    }

    #[test]
    fn harmonic_cage_satisfies_partition_of_unity_and_kronecker_delta() {
        let cam = WorldCameraKey::default();
        let (positions, _uvs, triangles) = make_grid_sheet(12, 12, cam, 1.0, 1.4);
        let cage = build_harmonic_cage(&positions, &triangles, 6, None).expect("cage");

        assert_eq!(cage.handles.len(), 6);
        assert_eq!(cage.joints.len(), positions.len());
        assert_eq!(cage.weights.len(), positions.len());

        // Partition of unity & non-negativity at every vertex.
        for (vi, (js, ws)) in cage.joints.iter().zip(&cage.weights).enumerate() {
            let mut sum = 0.0f32;
            for m in 0..4 {
                assert!(
                    (js[m] as usize) < cage.handles.len(),
                    "vertex {vi} joint {} out of bounds",
                    js[m]
                );
                assert!(
                    ws[m] >= 0.0 && ws[m].is_finite(),
                    "negative/NaN weight at {vi}"
                );
                sum += ws[m];
            }
            assert!((sum - 1.0).abs() < 1e-4, "vertex {vi} weight sum = {sum}");
        }

        // Exact Kronecker delta at every handle anchor vertex, plus smooth 1-ring continuity
        // (zero single-vertex needle spike: immediate neighbors carry >= 0.70 weight of the handle).
        for h in &cage.handles {
            assert_eq!(cage.joints[h.vertex_index][0] as usize, h.index);
            assert!((cage.weights[h.vertex_index][0] - 1.0).abs() < 1e-6);
            assert_eq!(cage.weights[h.vertex_index][1], 0.0);
        }
        // Check 1-ring neighbors of handle 0 have strong smooth support (no 1-vertex spike).
        let h0 = cage.handles[0].vertex_index;
        let mut nb_weights = Vec::new();
        for &[a, b, c] in &triangles {
            let tri = [a as usize, b as usize, c as usize];
            if tri.contains(&h0) {
                for &v in &tri {
                    if v != h0 {
                        let w0: f32 = cage.joints[v]
                            .iter()
                            .zip(cage.weights[v])
                            .filter(|&(&j, _)| j == 0)
                            .map(|(_, w)| w)
                            .sum();
                        nb_weights.push(w0);
                    }
                }
            }
        }
        let min_nb_w = nb_weights.iter().copied().fold(f32::INFINITY, f32::min);
        assert!(
            min_nb_w >= 0.70,
            "1-ring neighbor of handle 0 has weak support {min_nb_w:.3} (single-vertex spike)"
        );
    }

    #[test]
    fn sh_light_probe_recovers_directional_key_light() {
        let true_dir = unit3([-0.5, -0.6, -0.62]);
        let ambient = [0.2f32, 0.22, 0.25];
        let key_rgb = [0.9f32, 0.85, 0.7];
        let mut samples = Vec::new();
        for iy in 0..16 {
            let theta = (iy as f64 + 0.5) / 16.0 * std::f64::consts::PI;
            for ix in 0..32 {
                let phi = (ix as f64 + 0.5) / 32.0 * std::f64::consts::TAU;
                let n = [
                    theta.sin() * phi.cos(),
                    theta.cos(),
                    theta.sin() * phi.sin(),
                ];
                let ndotl = dot3(n, true_dir).max(0.0) as f32;
                let rgb = [
                    ambient[0] + key_rgb[0] * ndotl,
                    ambient[1] + key_rgb[1] * ndotl,
                    ambient[2] + key_rgb[2] * ndotl,
                ];
                samples.push((n, rgb));
            }
        }
        let probe = estimate_sh_lighting(&samples);
        let cos_err = dot3(probe.key_to_light_dir, true_dir).clamp(-1.0, 1.0);
        let deg_err = cos_err.acos().to_degrees();
        assert!(
            deg_err < 3.0,
            "SH key light direction error {deg_err:.2}° (got {:?}, expected {true_dir:?})",
            probe.key_to_light_dir
        );
    }

    #[test]
    fn huber_multiview_fusion_rejects_outlier_frame_contamination() {
        // 4 clean views observe dark teal [0.10, 0.50, 0.60], 1 ghosted outlier observes bright red [0.95, 0.05, 0.05].
        let samples = vec![
            ([0.10, 0.50, 0.60], 1.0),
            ([0.11, 0.49, 0.59], 1.0),
            ([0.09, 0.51, 0.61], 1.0),
            ([0.10, 0.50, 0.60], 1.0),
            ([0.95, 0.05, 0.05], 1.0),
        ];
        let (fused, _) = fuse_multiview_huber(&samples);
        assert!(
            (fused[0] - 0.10).abs() < 0.03 && (fused[1] - 0.50).abs() < 0.03,
            "Huber IRLS must reject single outlier frame (got {fused:?}, plain mean would give R=0.27)"
        );
    }

    #[test]
    fn bbw_reduces_bilaplacian_energy_and_cross_fold_leakage_vs_shepard() {
        // Construct a U-shaped folded strip: top arm (z = 1.40, x in [0, 1]), tight semicircular
        // bend at x = 1.0 (radius 0.06), and bottom arm returning (z = 1.52, x in [1, 0]).
        // The two arms are separated by only 0.12 in 3D Euclidean space, while intrinsic geodesic
        // distance travels ~2.19 around the fold.
        let ny = 4usize;
        let arm_steps = 12usize;
        let bend_steps = 6usize;
        let total_s = arm_steps + bend_steps + arm_steps;
        let mut spine: Vec<[f64; 2]> = Vec::with_capacity(total_s + 1);
        for i in 0..=arm_steps {
            let t = i as f64 / arm_steps as f64;
            spine.push([t, 1.40]);
        }
        for i in 1..bend_steps {
            let ang = -std::f64::consts::FRAC_PI_2
                + (i as f64 / bend_steps as f64) * std::f64::consts::PI;
            spine.push([1.0 + 0.06 * ang.cos(), 1.46 + 0.06 * ang.sin()]);
        }
        for i in 0..=arm_steps {
            let t = 1.0 - i as f64 / arm_steps as f64;
            spine.push([t, 1.52]);
        }

        let ns = spine.len();
        let mut positions = Vec::with_capacity(ns * (ny + 1));
        for &[x, z] in &spine {
            for iy in 0..=ny {
                let y = -0.15 + 0.30 * (iy as f64 / ny as f64);
                positions.push([x, y, z]);
            }
        }
        let mut triangles = Vec::with_capacity((ns - 1) * ny * 2);
        let stride = (ny + 1) as u32;
        for is in 0..(ns - 1) as u32 {
            for iy in 0..ny as u32 {
                let a = is * stride + iy;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                triangles.push([a, b, d]);
                triangles.push([a, d, c]);
            }
        }

        // Three handles along the U: top-arm tip (h0), bend apex (h1), bottom-arm tip (h2).
        let anchors = [[0.0, 0.0, 1.40], [1.06, 0.0, 1.46], [0.0, 0.0, 1.52]];
        let cage =
            build_harmonic_cage(&positions, &triangles, 3, Some(&anchors)).expect("bbw cage");
        assert_eq!(cage.handles.len(), 3);

        let handle_verts: Vec<usize> = cage.handles.iter().map(|h| h.vertex_index).collect();
        let mut is_handle = vec![None; positions.len()];
        for (hi, &hv) in handle_verts.iter().enumerate() {
            is_handle[hv] = Some(hi);
        }
        let op = CotangentOperator::build(&positions, &triangles);
        let shepard = compute_geodesic_shepard_weights(&positions, &op, &handle_verts, &is_handle);
        let bbw = solve_bounded_biharmonic_weights(&op, shepard.clone(), &is_handle);

        let energy_shepard: f64 = shepard.iter().map(|w| op.energy_raw(w)).sum();
        let energy_bbw: f64 = bbw.iter().map(|w| op.energy_raw(w)).sum();

        // Cross-fold leakage: weight of bottom-arm tip handle (index 2) leaking onto the top arm
        // (first 7 spine rings, x <= 0.58, z == 1.40).
        let mut shepard_leak_sum = 0.0f64;
        let mut shepard_leak_max = 0.0f64;
        let mut bbw_leak_sum = 0.0f64;
        let mut bbw_leak_max = 0.0f64;
        let mut top_cnt = 0usize;
        for is in 0..7 {
            for iy in 0..=ny {
                let vi = is * (ny + 1) + iy;
                if is_handle[vi].is_some() {
                    continue;
                }
                let ws = shepard[2][vi];
                let wb = bbw[2][vi];
                shepard_leak_sum += ws;
                shepard_leak_max = shepard_leak_max.max(ws);
                bbw_leak_sum += wb;
                bbw_leak_max = bbw_leak_max.max(wb);
                top_cnt += 1;
            }
        }
        let shepard_leak_mean = shepard_leak_sum / top_cnt as f64;
        let bbw_leak_mean = bbw_leak_sum / top_cnt as f64;

        eprintln!(
            "[BBW vs Shepard U-fold] energy: shepard={energy_shepard:.4} -> bbw={energy_bbw:.4} ({:.2}x reduction) | cross-fold leakage mean: shepard={shepard_leak_mean:.5} -> bbw={bbw_leak_mean:.5} (max: {shepard_leak_max:.5} -> {bbw_leak_max:.5})",
            energy_shepard / energy_bbw.max(1e-12)
        );

        // Verify invariants: exact Kronecker delta, non-negativity, partition of unity.
        for vi in 0..positions.len() {
            let sum: f64 = (0..3).map(|k| bbw[k][vi]).sum();
            assert!(
                (sum - 1.0).abs() < 1e-6,
                "partition of unity violated at {vi}: {sum}"
            );
            for col in &bbw {
                assert!(
                    col[vi] >= -1e-12,
                    "negative BBW weight at {vi}: {}",
                    col[vi]
                );
            }
        }
        for (hi, &hv) in handle_verts.iter().enumerate() {
            assert!((bbw[hi][hv] - 1.0).abs() < 1e-9);
        }
        assert!(
            energy_bbw < 0.65 * energy_shepard,
            "expected BBW to substantially reduce bi-Laplacian energy: bbw={energy_bbw:.4} vs shepard={energy_shepard:.4}"
        );
        assert!(
            bbw_leak_mean < 0.30 * shepard_leak_mean,
            "expected BBW to suppress U-fold cross-gap leakage: bbw={bbw_leak_mean:.5} vs shepard={shepard_leak_mean:.5}"
        );
    }

    #[test]
    fn anisotropic_structure_tensor_pde_beats_isotropic_laplace_on_diagonal_stripes() {
        let aspect = 1.0;
        let cam = WorldCameraKey::default();
        let depth = 1.3737387097;
        let (positions, uvs, triangles) = make_grid_sheet(16, 16, cam, aspect, depth);

        let w = 128usize;
        let h = 128usize;
        // High-contrast 45° diagonal-stripe pattern (isophotes along (+1, +1)).
        let mut gt_rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let s = (((x as f64 - y as f64) / 14.0) * std::f64::consts::TAU).sin();
                // Sharp smooth stripes alternating warm amber and deep slate blue.
                let t = (0.5 + 0.5 * (3.0 * s).tanh()).clamp(0.0, 1.0);
                let r = (35.0 + 205.0 * t).round() as u8;
                let g = (60.0 + 145.0 * t).round() as u8;
                let b = (195.0 - 150.0 * t).round() as u8;
                let o = (y * w + x) * 3;
                gt_rgb[o] = r;
                gt_rgb[o + 1] = g;
                gt_rgb[o + 2] = b;
            }
        }

        // Persistent occluded 24x24 center hole (52..76, 52..76) masked out of every frame.
        let mut mask = vec![255u8; w * h];
        let mut obs_rgb = gt_rgb.clone();
        for y in 52..76 {
            for x in 52..76 {
                mask[y * w + x] = 0;
                let o = (y * w + x) * 3;
                obs_rgb[o] = 255;
                obs_rgb[o + 1] = 0;
                obs_rgb[o + 2] = 255;
            }
        }

        let obs = vec![FrameObservation {
            width: w as u32,
            height: h as u32,
            rgb_u8: obs_rgb,
            camera: cam,
            object_pose: None,
            valid_mask: Some(mask),
            deformed_positions: None,
        }];

        let mesh = AtlasMeshRef {
            positions: &positions,
            normals: None,
            uvs: &uvs,
            triangles: &triangles,
        };
        let cfg_iso = AtlasBakeConfig {
            anisotropic_inpaint: false,
            ..Default::default()
        };
        let cfg_aniso = AtlasBakeConfig {
            anisotropic_inpaint: true,
            ..Default::default()
        };
        let baked_iso = bake_multiframe_uv_atlas(mesh, &obs, w as u32, h as u32, cfg_iso)
            .expect("isotropic bake");
        let baked_aniso = bake_multiframe_uv_atlas(mesh, &obs, w as u32, h as u32, cfg_aniso)
            .expect("anisotropic bake");

        let hole_psnr = |rgb: &[u8]| -> f64 {
            let mut mse = 0.0f64;
            let mut cnt = 0usize;
            for y in 52..76 {
                for x in 52..76 {
                    let o = (y * w + x) * 3;
                    for ch in 0..3 {
                        let d = f64::from(rgb[o + ch]) - f64::from(gt_rgb[o + ch]);
                        mse += d * d;
                        cnt += 1;
                    }
                }
            }
            10.0 * (255.0 * 255.0 / (mse / cnt as f64).max(1e-9)).log10()
        };

        let psnr_iso = hole_psnr(&baked_iso.rgb_u8);
        let psnr_aniso = hole_psnr(&baked_aniso.rgb_u8);
        eprintln!(
            "[Anisotropic PDE vs Isotropic Laplace] 45° diagonal-stripe 24x24 hole PSNR: isotropic={psnr_iso:.2} dB -> anisotropic={psnr_aniso:.2} dB (gain={:+.2} dB)",
            psnr_aniso - psnr_iso
        );

        // Verify strict maximum principle inside hole (no overshoot beyond known min/max).
        let mut min_k = [f32::INFINITY; 3];
        let mut max_k = [f32::NEG_INFINITY; 3];
        for y in 0..h {
            for x in 0..w {
                if !(52..76).contains(&x) || !(52..76).contains(&y) {
                    let c = baked_aniso.linear_rgb[y * w + x];
                    for ch in 0..3 {
                        min_k[ch] = min_k[ch].min(c[ch]);
                        max_k[ch] = max_k[ch].max(c[ch]);
                    }
                }
            }
        }
        for y in 52..76 {
            for x in 52..76 {
                let c = baked_aniso.linear_rgb[y * w + x];
                for ch in 0..3 {
                    assert!(
                        c[ch] >= min_k[ch] - 1e-4 && c[ch] <= max_k[ch] + 1e-4,
                        "maximum principle violated at ({x},{y}) ch {ch}: {} not in [{}, {}]",
                        c[ch],
                        min_k[ch],
                        max_k[ch]
                    );
                }
            }
        }
        assert!(
            psnr_aniso - psnr_iso >= 8.0,
            "expected >= +8 dB PSNR gain on 45° diagonal stripes (iso={psnr_iso:.2} dB, aniso={psnr_aniso:.2} dB)"
        );
    }

    #[test]
    fn order2_sh_outperforms_order1_on_multilight_studio_hemisphere() {
        // Multi-light studio rig: warm key + cool opposing rim + warm bounce floor.
        // Opposing key + rim lights partially cancel in L=1 dipole and live strongly in L=2!
        let key_dir = unit3([-0.60, -0.55, -0.58]);
        let key_col = [1.15f64, 0.85, 0.55];
        let rim_dir = unit3([0.65, -0.45, 0.61]);
        let rim_col = [0.30f64, 0.65, 1.20];
        let floor_dir = [0.0f64, 1.0, 0.0];
        let floor_col = [0.42f64, 0.34, 0.26];
        let ambient = [0.06f64, 0.07, 0.08];

        let mut samples = Vec::new();
        for iy in 0..24 {
            let theta = (iy as f64 + 0.5) / 24.0 * std::f64::consts::PI;
            for ix in 0..48 {
                let phi = (ix as f64 + 0.5) / 48.0 * std::f64::consts::TAU;
                let n = [
                    theta.sin() * phi.cos(),
                    theta.cos(),
                    theta.sin() * phi.sin(),
                ];
                let lk = dot3(n, key_dir).max(0.0);
                let lr = dot3(n, rim_dir).max(0.0);
                let lf = dot3(n, floor_dir).max(0.0);
                let rgb = [0, 1, 2].map(|c| {
                    (ambient[c] + key_col[c] * lk + rim_col[c] * lr + floor_col[c] * lf) as f32
                });
                samples.push((n, rgb));
            }
        }

        let probe = estimate_sh_lighting(&samples);
        let flat = probe.sh_coeffs_flat();
        // Verify exact 27-float [r0..r8, g0..g8, b0..b8] layout matches `eval_sh9`.
        for &(n, _) in samples.iter().step_by(37) {
            let b = sh9_basis(n);
            let from_flat = [0, 1, 2].map(|ch| {
                let mut acc = 0.0;
                for k in 0..9 {
                    acc += flat[ch * 9 + k] * b[k];
                }
                acc.max(0.0)
            });
            let direct = probe.eval_sh9(n);
            for ch in 0..3 {
                assert!((from_flat[ch] - direct[ch]).abs() < 1e-12);
            }
        }

        let mut sq_err1 = 0.0f64;
        let mut sq_err2 = 0.0f64;
        for &(n, gt) in &samples {
            let p1 = probe.eval_sh4(n);
            let p2 = probe.eval_sh9(n);
            for ch in 0..3 {
                let d1 = p1[ch] - f64::from(gt[ch]);
                let d2 = p2[ch] - f64::from(gt[ch]);
                sq_err1 += d1 * d1;
                sq_err2 += d2 * d2;
            }
        }
        let n_vals = (samples.len() * 3) as f64;
        let rmse1 = (sq_err1 / n_vals).sqrt();
        let rmse2 = (sq_err2 / n_vals).sqrt();
        eprintln!(
            "[Order-2 SH vs Order-1 SH] studio multi-light irradiance RMSE: L1={rmse1:.5} -> L2={rmse2:.5} ({:.2}x lower error)",
            rmse1 / rmse2.max(1e-12)
        );
        assert!(
            rmse2 < 0.35 * rmse1,
            "expected Order-2 SH RMSE ({rmse2:.5}) < 35% of Order-1 RMSE ({rmse1:.5})"
        );
    }

    /// Helper: render a synthetic mesh observation with exact Kerf projection, Z-buffer, and
    /// per-pixel analytic shading callback `shade(uv, p_world, n_world, view_dir) -> linear_rgb`.
    fn render_synthetic_frame<F>(
        mesh: AtlasMeshRef<'_>,
        cam_key: WorldCameraKey,
        dims: (usize, usize),
        shade: F,
    ) -> Vec<u8>
    where
        F: Fn([f64; 2], [f64; 3], [f64; 3], [f64; 3]) -> [f32; 3],
    {
        let (w, h) = dims;
        let positions = mesh.positions;
        let owned_n;
        let normals = match mesh.normals {
            Some(n) => n,
            None => {
                owned_n = compute_vertex_normals(mesh.positions, mesh.triangles);
                &owned_n
            }
        };
        let uvs = mesh.uvs;
        let triangles = mesh.triangles;
        let aspect = w as f64 / h as f64;
        let cam = cam_key.to_kerf_camera(aspect);
        let projected: Vec<Option<(f64, f64, f64)>> = positions
            .iter()
            .map(|&p| {
                let (u, v, ahead) = project_with_camera(&cam, p, aspect)?;
                Some((u * w as f64 - 0.5, v * h as f64 - 0.5, ahead))
            })
            .collect();
        let mut zbuf = vec![f64::INFINITY; w * h];
        let mut rgb = vec![0u8; w * h * 3];
        for &[i0, i1, i2] in triangles {
            let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
            let (Some(p0), Some(p1), Some(p2)) = (projected[a], projected[b], projected[c]) else {
                continue;
            };
            let min_x = p0.0.min(p1.0).min(p2.0).floor().max(0.0) as i64;
            let max_x = p0.0.max(p1.0).max(p2.0).ceil().min((w - 1) as f64) as i64;
            let min_y = p0.1.min(p1.1).min(p2.1).floor().max(0.0) as i64;
            let max_y = p0.1.max(p1.1).max(p2.1).ceil().min((h - 1) as f64) as i64;
            if min_x > max_x || min_y > max_y {
                continue;
            }
            let area = edge2d(p0.0, p0.1, p1.0, p1.1, p2.0, p2.1);
            if area.abs() < 1e-8 {
                continue;
            }
            let inv_area = 1.0 / area;
            let (iz0, iz1, iz2) = (1.0 / p0.2, 1.0 / p1.2, 1.0 / p2.2);
            for py in min_y..=max_y {
                let y = py as f64;
                for px in min_x..=max_x {
                    let x = px as f64;
                    let w0 = edge2d(p1.0, p1.1, p2.0, p2.1, x, y) * inv_area;
                    let w1 = edge2d(p2.0, p2.1, p0.0, p0.1, x, y) * inv_area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 >= -1e-4 && w1 >= -1e-4 && w2 >= -1e-4 {
                        let inv_z = w0 * iz0 + w1 * iz1 + w2 * iz2;
                        if inv_z <= 1e-9 {
                            continue;
                        }
                        let depth = 1.0 / inv_z;
                        let idx = py as usize * w + px as usize;
                        if depth < zbuf[idx] {
                            zbuf[idx] = depth;
                            // Perspective-correct barycentric weights.
                            let bw0 = (w0 * iz0) * depth;
                            let bw1 = (w1 * iz1) * depth;
                            let bw2 = (w2 * iz2) * depth;
                            let pw = [0, 1, 2].map(|k| {
                                bw0 * positions[a][k]
                                    + bw1 * positions[b][k]
                                    + bw2 * positions[c][k]
                            });
                            let nw = unit3([0, 1, 2].map(|k| {
                                bw0 * normals[a][k] + bw1 * normals[b][k] + bw2 * normals[c][k]
                            }));
                            let uv = [
                                bw0 * f64::from(uvs[a][0])
                                    + bw1 * f64::from(uvs[b][0])
                                    + bw2 * f64::from(uvs[c][0]),
                                bw0 * f64::from(uvs[a][1])
                                    + bw1 * f64::from(uvs[b][1])
                                    + bw2 * f64::from(uvs[c][1]),
                            ];
                            let vdir = unit3(sub3(cam.eye, pw));
                            let lin = shade(uv, pw, nw, vdir);
                            let o = idx * 3;
                            rgb[o] = linear_to_srgb_u8(lin[0]);
                            rgb[o + 1] = linear_to_srgb_u8(lin[1]);
                            rgb[o + 2] = linear_to_srgb_u8(lin[2]);
                        }
                    }
                }
            }
        }
        rgb
    }

    #[test]
    fn rank2_view_dependent_atlas_beats_rank1_on_glossy_orbiting_sphere() {
        // Build a curved UV sphere centered at (0, 0, 1.55) with radius 0.30.
        let center = [0.0f64, 0.0, 1.55];
        let radius = 0.30f64;
        let n_lat = 24usize;
        let n_lon = 36usize;
        let mut positions = Vec::with_capacity((n_lat + 1) * (n_lon + 1));
        let mut normals = Vec::with_capacity((n_lat + 1) * (n_lon + 1));
        let mut uvs = Vec::with_capacity((n_lat + 1) * (n_lon + 1));
        for iy in 0..=n_lat {
            let v = iy as f64 / n_lat as f64;
            let theta = 0.08 + v * (std::f64::consts::PI - 0.16);
            for ix in 0..=n_lon {
                let u = ix as f64 / n_lon as f64;
                // Center u=0.5 facing camera (-Z) so the visible hemisphere lies cleanly inside UV.
                let phi = (u - 0.5) * std::f64::consts::TAU;
                let nx = theta.sin() * phi.sin();
                let ny = -theta.cos();
                let nz = -theta.sin() * phi.cos();
                let n = unit3([nx, ny, nz]);
                normals.push(n);
                positions.push([
                    center[0] + radius * n[0],
                    center[1] + radius * n[1],
                    center[2] + radius * n[2],
                ]);
                uvs.push([u as f32, v as f32]);
            }
        }
        let mut triangles = Vec::with_capacity(n_lat * n_lon * 2);
        let row = (n_lon + 1) as u32;
        for iy in 0..n_lat as u32 {
            for ix in 0..n_lon as u32 {
                let a = iy * row + ix;
                let b = a + 1;
                let c = a + row;
                let d = c + 1;
                triangles.push([a, d, b]);
                triangles.push([a, c, d]);
            }
        }

        // 5 orbiting cameras around the sphere center at constant orbital radius 1.55.
        let orbit_deg = [-28.0f64, -14.0, 0.0, 14.0, 28.0];
        let cams: Vec<WorldCameraKey> = orbit_deg
            .iter()
            .map(|&deg| {
                let rad = deg.to_radians();
                WorldCameraKey {
                    x: -center[2] * rad.sin(),
                    y: 0.0,
                    z: center[2] * (1.0 - rad.cos()),
                    pan: deg,
                    tilt: 0.0,
                    roll: 0.0,
                    fov: 40.0,
                }
            })
            .collect();

        let l_true = unit3([-0.22, -0.35, -0.91]);
        let true_exp = 32.0f64;
        let diffuse_base = |uv: [f64; 2], n: [f64; 3]| -> [f32; 3] {
            let ndotl = dot3(n, l_true).max(0.0);
            let pat = 0.85 + 0.15 * (uv[0] * 12.0 * std::f64::consts::PI).sin();
            [
                ((0.06 + 0.22 * ndotl) * pat) as f32,
                ((0.10 + 0.28 * ndotl) * pat) as f32,
                ((0.14 + 0.32 * ndotl) * pat) as f32,
            ]
        };

        let mesh = AtlasMeshRef {
            positions: &positions,
            normals: Some(&normals),
            uvs: &uvs,
            triangles: &triangles,
        };
        let fw = 128usize;
        let fh = 128usize;
        let glossy_obs: Vec<FrameObservation> = cams
            .iter()
            .map(|&ck| {
                let rgb = render_synthetic_frame(mesh, ck, (fw, fh), |uv, _p, n, vdir| {
                    let d = diffuse_base(uv, n);
                    let lobe = blinn_phong_lobe(n, vdir, l_true, true_exp) as f32;
                    [
                        (d[0] + 0.72 * lobe).min(1.0),
                        (d[1] + 0.70 * lobe).min(1.0),
                        (d[2] + 0.68 * lobe).min(1.0),
                    ]
                });
                FrameObservation {
                    width: fw as u32,
                    height: fh as u32,
                    rgb_u8: rgb,
                    camera: ck,
                    object_pose: None,
                    valid_mask: None,
                    deformed_positions: None,
                }
            })
            .collect();

        let baked =
            bake_multiframe_uv_atlas(mesh, &glossy_obs, 128, 128, AtlasBakeConfig::default())
                .expect("glossy bake");

        assert!(
            baked.specular_rgb_u8.is_some(),
            "expected Rank-2 specular atlas to activate on glossy orbiting sphere"
        );
        assert!(
            baked.specular_gain > 0.25,
            "expected specular_gain > 0.25, got {}",
            baked.specular_gain
        );
        let dir_err_deg = dot3(baked.specular_dir_world, l_true)
            .clamp(-1.0, 1.0)
            .acos()
            .to_degrees();

        // Measure multi-view reprojection PSNR across all 5 orbiting camera views for both
        // Static Rank-1 (base atlas only) and Rank-2 (`evaluate_rank2_atlas`) on front-facing
        // glossy sphere texels!
        let mut baked_rank1_only = baked.clone();
        baked_rank1_only.specular_rgb_u8 = None;
        baked_rank1_only.specular_gain = 0.0;

        let mut mse_r1 = 0.0f64;
        let mut mse_r2 = 0.0f64;
        let mut cnt = 0usize;
        for &ck in &cams {
            let cam = ck.to_kerf_camera(1.0);
            for (vi, (&pw, (&nw, &uv))) in positions
                .iter()
                .zip(normals.iter().zip(uvs.iter()))
                .enumerate()
            {
                let _ = vi;
                let vdir = unit3(sub3(cam.eye, pw));
                if dot3(nw, vdir) < 0.25 {
                    continue;
                }
                let d = diffuse_base([f64::from(uv[0]), f64::from(uv[1])], nw);
                let lobe = blinn_phong_lobe(nw, vdir, l_true, true_exp) as f32;
                let gt_u8 = [
                    linear_to_srgb_u8((d[0] + 0.72 * lobe).min(1.0)),
                    linear_to_srgb_u8((d[1] + 0.70 * lobe).min(1.0)),
                    linear_to_srgb_u8((d[2] + 0.68 * lobe).min(1.0)),
                ];
                let p1 = evaluate_rank2_atlas(
                    &baked_rank1_only,
                    f64::from(uv[0]),
                    f64::from(uv[1]),
                    nw,
                    vdir,
                );
                let p2 = evaluate_rank2_atlas(&baked, f64::from(uv[0]), f64::from(uv[1]), nw, vdir);
                for ch in 0..3 {
                    let e1 = f64::from(linear_to_srgb_u8(p1[ch])) - f64::from(gt_u8[ch]);
                    let e2 = f64::from(linear_to_srgb_u8(p2[ch])) - f64::from(gt_u8[ch]);
                    mse_r1 += e1 * e1;
                    mse_r2 += e2 * e2;
                    cnt += 1;
                }
            }
        }
        let psnr_r1 = 10.0 * (255.0 * 255.0 / (mse_r1 / cnt as f64).max(1e-9)).log10();
        let psnr_r2 = 10.0 * (255.0 * 255.0 / (mse_r2 / cnt as f64).max(1e-9)).log10();
        eprintln!(
            "[Rank-2 Specular Atlas vs Rank-1 Static] glossy orbiting sphere PSNR: Rank-1={psnr_r1:.2} dB -> Rank-2={psnr_r2:.2} dB (gain={:+.2} dB, dir_err={dir_err_deg:.2}°, gain_scale={:.3}, exp={:.1})",
            psnr_r2 - psnr_r1,
            baked.specular_gain,
            baked.specular_exponent
        );
        assert!(
            dir_err_deg < 8.0,
            "specular light direction error {dir_err_deg:.2}° >= 8°"
        );
        assert!(
            psnr_r2 - psnr_r1 >= 8.0 && psnr_r2 >= 30.0,
            "expected Rank-2 PSNR ({psnr_r2:.2} dB) to beat Rank-1 ({psnr_r1:.2} dB) by >= 8 dB"
        );

        // Verify a purely diffuse orbiting sphere leaves specular inactive (Zero-Edit Identity).
        let diffuse_obs: Vec<FrameObservation> = cams
            .iter()
            .map(|&ck| {
                let rgb = render_synthetic_frame(mesh, ck, (fw, fh), |uv, _p, n, _vdir| {
                    diffuse_base(uv, n)
                });
                FrameObservation {
                    width: fw as u32,
                    height: fh as u32,
                    rgb_u8: rgb,
                    camera: ck,
                    object_pose: None,
                    valid_mask: None,
                    deformed_positions: None,
                }
            })
            .collect();
        let baked_diff =
            bake_multiframe_uv_atlas(mesh, &diffuse_obs, 128, 128, AtlasBakeConfig::default())
                .expect("diffuse bake");
        assert!(
            baked_diff.specular_rgb_u8.is_none() && baked_diff.specular_gain == 0.0,
            "diffuse orbiting sphere must keep specular_rgb_u8 = None (got gain={})",
            baked_diff.specular_gain
        );
    }

    #[test]
    fn nonrigid_deformed_observations_fuse_clean_canonical_atlas() {
        let aspect = 1.0;
        let cam = WorldCameraKey::default();
        let depth = 1.3737387097;
        let (positions, uvs, triangles) = make_grid_sheet(16, 16, cam, aspect, depth);

        let canonical_tex = |uv: [f64; 2]| -> [f32; 3] {
            let cx = ((uv[0] * 8.0).floor() as i32) & 1;
            let cy = ((uv[1] * 8.0).floor() as i32) & 1;
            if (cx ^ cy) == 0 {
                [0.78, 0.22, 0.14]
            } else {
                [0.12, 0.52, 0.72]
            }
        };

        let w = 96usize;
        let h = 96usize;
        let mut obs_deformed = Vec::new();
        let mut obs_rigid = Vec::new();

        for fi in 0..4 {
            let phase = fi as f64 * std::f64::consts::FRAC_PI_2;
            let def_pos: Vec<[f64; 3]> = positions
                .iter()
                .zip(&uvs)
                .map(|(&p, &uv)| {
                    let env = (f64::from(uv[0]) * std::f64::consts::PI).sin()
                        * (f64::from(uv[1]) * std::f64::consts::PI).sin();
                    [
                        p[0] + 0.12
                            * env
                            * (f64::from(uv[1]) * std::f64::consts::TAU + phase).sin(),
                        p[1] + 0.08
                            * env
                            * (f64::from(uv[0]) * std::f64::consts::TAU + phase).cos(),
                        p[2] + 0.05 * env * phase.sin(),
                    ]
                })
                .collect();
            let def_nrms = compute_vertex_normals(&def_pos, &triangles);
            let rgb = render_synthetic_frame(
                AtlasMeshRef {
                    positions: &def_pos,
                    normals: Some(&def_nrms),
                    uvs: &uvs,
                    triangles: &triangles,
                },
                cam,
                (w, h),
                |uv, _p, _n, _v| canonical_tex(uv),
            );
            obs_rigid.push(FrameObservation {
                width: w as u32,
                height: h as u32,
                rgb_u8: rgb.clone(),
                camera: cam,
                object_pose: None,
                valid_mask: None,
                deformed_positions: None,
            });
            obs_deformed.push(FrameObservation {
                width: w as u32,
                height: h as u32,
                rgb_u8: rgb,
                camera: cam,
                object_pose: None,
                valid_mask: None,
                deformed_positions: Some(def_pos),
            });
        }

        let mesh = AtlasMeshRef {
            positions: &positions,
            normals: None,
            uvs: &uvs,
            triangles: &triangles,
        };
        let baked_rigid = bake_multiframe_uv_atlas(
            mesh,
            &obs_rigid,
            w as u32,
            h as u32,
            AtlasBakeConfig::default(),
        )
        .expect("rigid bake");
        let baked_def = bake_multiframe_uv_atlas(
            mesh,
            &obs_deformed,
            w as u32,
            h as u32,
            AtlasBakeConfig::default(),
        )
        .expect("deformed bake");

        let interior_psnr = |rgb: &[u8]| -> f64 {
            let mut mse = 0.0f64;
            let mut cnt = 0usize;
            for y in 12..(h - 12) {
                let v = (y as f64 + 0.5) / h as f64;
                for x in 12..(w - 12) {
                    let u = (x as f64 + 0.5) / w as f64;
                    let gt = canonical_tex([u, v]).map(linear_to_srgb_u8);
                    let o = (y * w + x) * 3;
                    for ch in 0..3 {
                        let d = f64::from(rgb[o + ch]) - f64::from(gt[ch]);
                        mse += d * d;
                        cnt += 1;
                    }
                }
            }
            10.0 * (255.0 * 255.0 / (mse / cnt as f64).max(1e-9)).log10()
        };

        let psnr_rigid = interior_psnr(&baked_rigid.rgb_u8);
        let psnr_def = interior_psnr(&baked_def.rgb_u8);
        eprintln!(
            "[Non-Rigid Deformed Pullback] waving mesh canonical atlas PSNR: rigid_baseline={psnr_rigid:.2} dB -> deformed_pullback={psnr_def:.2} dB (gain={:+.2} dB)",
            psnr_def - psnr_rigid
        );
        assert!(
            psnr_def > psnr_rigid + 5.0 && psnr_def > 24.0,
            "expected deformed pullback ({psnr_def:.2} dB) to beat rigid baseline ({psnr_rigid:.2} dB)"
        );
    }

    #[test]
    fn batch_multi_object_bake_matches_single_and_reuses_observations() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "kerf_world_atlas_batch_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("mkdir tmp");

        let w = 160u32;
        let h = 90u32;
        let aspect = f64::from(w) / f64::from(h);
        let cam = WorldCameraKey::default();
        let (bg_pos, bg_uvs, bg_tris) = make_grid_sheet(12, 12, cam, aspect, 1.5);
        let (fg_pos, fg_uvs, fg_tris) = make_grid_sheet(10, 10, cam, aspect, 1.1);

        let mut obs_specs = Vec::new();
        let mut bg_mask_paths = Vec::new();
        let mut fg_mask_paths = Vec::new();
        for fi in 0..5usize {
            let rgb_file = tmp_dir.join(format!("frame_{fi}.rgb"));
            let bg_mask_file = tmp_dir.join(format!("bg_mask_{fi}.u8"));
            let fg_mask_file = tmp_dir.join(format!("fg_mask_{fi}.u8"));
            let mut rgb = vec![0u8; (w * h * 3) as usize];
            let mut bg_m = vec![255u8; (w * h) as usize];
            let mut fg_m = vec![0u8; (w * h) as usize];
            let fg_x0 = 20 + fi * 14;
            let fg_x1 = fg_x0 + 40;
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let idx = y * w as usize + x;
                    let in_fg = (fg_x0..fg_x1).contains(&x) && (20..70).contains(&y);
                    if in_fg {
                        bg_m[idx] = 0;
                        fg_m[idx] = 255;
                        rgb[idx * 3] = 220;
                        rgb[idx * 3 + 1] = 80;
                        rgb[idx * 3 + 2] = 40;
                    } else {
                        rgb[idx * 3] = ((x * 255) / (w as usize - 1)) as u8;
                        rgb[idx * 3 + 1] = ((y * 255) / (h as usize - 1)) as u8;
                        rgb[idx * 3 + 2] = 140;
                    }
                }
            }
            std::fs::write(&rgb_file, &rgb).expect("write rgb");
            std::fs::write(&bg_mask_file, &bg_m).expect("write bg mask");
            std::fs::write(&fg_mask_file, &fg_m).expect("write fg mask");

            obs_specs.push(ObservationSpec {
                width: w,
                height: h,
                rgb_u8: None,
                rgb_path: Some(rgb_file),
                camera: cam,
                object_pose: None,
                valid_mask: None,
                valid_mask_path: None,
                deformed_positions_f64_path: None,
            });
            bg_mask_paths.push(Some(bg_mask_file));
            fg_mask_paths.push(Some(fg_mask_file));
        }

        // Separate per-object specs (legacy 2-call flow).
        let bg_obs_sep: Vec<ObservationSpec> = obs_specs
            .iter()
            .zip(&bg_mask_paths)
            .map(|(o, mp)| {
                let mut c = o.clone();
                c.valid_mask_path = mp.clone();
                c
            })
            .collect();
        let fg_obs_sep: Vec<ObservationSpec> = obs_specs
            .iter()
            .zip(&fg_mask_paths)
            .map(|(o, mp)| {
                let mut c = o.clone();
                c.valid_mask_path = mp.clone();
                c
            })
            .collect();

        let sep_bg_out = tmp_dir.join("sep_bg.rgb");
        let sep_fg_out = tmp_dir.join("sep_fg.rgb");
        let t0 = std::time::Instant::now();
        let sep_bg = run_world_bake_spec(
            &WorldBakeSpec {
                positions: Some(bg_pos.clone()),
                positions_f64_path: None,
                uvs: Some(bg_uvs.clone()),
                uvs_f32_path: None,
                triangles: Some(bg_tris.clone()),
                triangles_u32_path: None,
                observations: bg_obs_sep,
                atlas_width: 128,
                atlas_height: 128,
                out_atlas_rgb_path: Some(sep_bg_out.clone()),
                out_specular_rgb_path: None,
                config: AtlasBakeConfig::default(),
                k_handles: None,
                explicit_anchors: None,
                out_cage_joints_path: None,
                out_cage_weights_path: None,
                estimate_lighting: true,
            },
            &tmp_dir,
        )
        .expect("sep bg bake");
        let sep_fg = run_world_bake_spec(
            &WorldBakeSpec {
                positions: Some(fg_pos.clone()),
                positions_f64_path: None,
                uvs: Some(fg_uvs.clone()),
                uvs_f32_path: None,
                triangles: Some(fg_tris.clone()),
                triangles_u32_path: None,
                observations: fg_obs_sep,
                atlas_width: 128,
                atlas_height: 128,
                out_atlas_rgb_path: Some(sep_fg_out.clone()),
                out_specular_rgb_path: None,
                config: AtlasBakeConfig::default(),
                k_handles: Some(6),
                explicit_anchors: None,
                out_cage_joints_path: None,
                out_cage_weights_path: None,
                estimate_lighting: false,
            },
            &tmp_dir,
        )
        .expect("sep fg bake");
        let dt_sep_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Single batch spec sharing observations once.
        let batch_bg_out = tmp_dir.join("batch_bg.rgb");
        let batch_fg_out = tmp_dir.join("batch_fg.rgb");
        let batch_spec = WorldBakeBatchSpec {
            observations: obs_specs,
            objects: vec![
                WorldBakeObjectSpec {
                    id: Some("bg_shell".to_owned()),
                    positions: Some(bg_pos),
                    positions_f64_path: None,
                    uvs: Some(bg_uvs),
                    uvs_f32_path: None,
                    triangles: Some(bg_tris),
                    triangles_u32_path: None,
                    valid_masks: None,
                    valid_mask_paths: Some(bg_mask_paths),
                    object_poses: None,
                    deformed_positions_f64_paths: None,
                    atlas_width: 128,
                    atlas_height: 128,
                    out_atlas_rgb_path: Some(batch_bg_out.clone()),
                    out_specular_rgb_path: None,
                    config: AtlasBakeConfig::default(),
                    k_handles: None,
                    explicit_anchors: None,
                    out_cage_joints_path: None,
                    out_cage_weights_path: None,
                    estimate_lighting: true,
                },
                WorldBakeObjectSpec {
                    id: Some("fg_0".to_owned()),
                    positions: Some(fg_pos),
                    positions_f64_path: None,
                    uvs: Some(fg_uvs),
                    uvs_f32_path: None,
                    triangles: Some(fg_tris),
                    triangles_u32_path: None,
                    valid_masks: None,
                    valid_mask_paths: Some(fg_mask_paths),
                    object_poses: None,
                    deformed_positions_f64_paths: None,
                    atlas_width: 128,
                    atlas_height: 128,
                    out_atlas_rgb_path: Some(batch_fg_out.clone()),
                    out_specular_rgb_path: None,
                    config: AtlasBakeConfig::default(),
                    k_handles: Some(6),
                    explicit_anchors: None,
                    out_cage_joints_path: None,
                    out_cage_weights_path: None,
                    estimate_lighting: false,
                },
            ],
        };

        let t1 = std::time::Instant::now();
        let batch_rep = run_world_bake_batch_spec(&batch_spec, &tmp_dir).expect("batch bake");
        let dt_batch_ms = t1.elapsed().as_secs_f64() * 1000.0;

        eprintln!(
            "[Batch Multi-Object Bake] 2 objects (5x 160x90 frames, 128x128 atlases + 6-handle BBW + SH9): separate={dt_sep_ms:.2} ms -> batch={dt_batch_ms:.2} ms ({:.2}x speedup)",
            dt_sep_ms / dt_batch_ms.max(1e-6)
        );

        assert_eq!(batch_rep.objects.len(), 2);
        assert_eq!(batch_rep.objects[0].id.as_deref(), Some("bg_shell"));
        assert_eq!(batch_rep.objects[1].id.as_deref(), Some("fg_0"));
        assert_eq!(batch_rep.objects[0].observed_texels, sep_bg.observed_texels);
        assert_eq!(batch_rep.objects[1].observed_texels, sep_fg.observed_texels);
        assert_eq!(batch_rep.objects[0].light_probe, sep_bg.light_probe);
        assert_eq!(batch_rep.objects[1].handles, sep_fg.handles);
        assert_eq!(
            std::fs::read(&batch_bg_out).expect("read batch bg"),
            std::fs::read(&sep_bg_out).expect("read sep bg"),
            "batch bg atlas must be byte-identical to separate bake"
        );
        assert_eq!(
            std::fs::read(&batch_fg_out).expect("read batch fg"),
            std::fs::read(&sep_fg_out).expect("read sep fg"),
            "batch fg atlas must be byte-identical to separate bake"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
