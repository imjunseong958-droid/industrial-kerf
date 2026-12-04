//! Sovereign 4D World core: exact camera-world bijection, multi-frame visibility-tested
//! projective UV atlas fusion with harmonic PDE hole filling, topology-agnostic harmonic
//! $K$-handle deformation cages, and order-1 Spherical Harmonics light probes.
//!
//! All 3D quantities live in Kerf's canonical right-handed normalized world coordinates
//! (units of frame height `H = 1.0`, canvas width `W = aspect = width / height`,
//! `+X` right, `+Y` down, `+Z` away from the viewer), using [`kerf_geom::place::Camera::of`]
//! as the single source of truth so zero-edit re-renders obey exact geometric identity.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::f64::consts::FRAC_1_SQRT_2;
use std::path::{Path, PathBuf};

use kerf_geom::place::{Camera, Lens};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::{EngineError, Result};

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
    /// Number of Successive Over-Relaxation (SOR) Laplace PDE sweeps ($\Delta \mathcal{A} = 0$)
    /// for harmonic hole filling & UV gutter extension.
    #[serde(default = "default_pde_iters")]
    pub pde_iters: usize,
    /// Minimum view cosine threshold below which grazing samples are ignored.
    #[serde(default = "default_min_view_cos")]
    pub min_view_cos: f64,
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
    /// Number of atlas texels covered by at least one UV triangle.
    pub total_mesh_texels: usize,
    /// Number of covered texels directly observed in at least one visibility-passing frame.
    pub observed_texels: usize,
    /// Number of covered texels synthesized via harmonic Laplace PDE hole filling.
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

/// Prepared observation with precomputed linear RGB, exact Kerf camera, and mesh depth buffer.
struct PreparedObs<'a> {
    obs: &'a FrameObservation,
    cam: Camera,
    aspect: f64,
    pose: RigidFramePose,
    linear_rgb: Vec<[f32; 3]>,
    zbuf: Vec<f32>,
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

/// Fuse multiple observed video frames onto a canonical fixed-topology UV atlas using:
/// 1. Exact Kerf `Camera::of` projection and Z-buffer self-occlusion rejection,
/// 2. 4-tap validity-mask anti-bleed guard so moving foreground objects never contaminate a
///    background clean plate,
/// 3. Linear-light foreshortening + inverse-distance consensus weighting,
/// 4. Jump/BFS initialization + SOR harmonic Laplace PDE ($\Delta \mathcal{A} = 0$) filling both
///    occluded interior holes and UV seam gutters.
pub fn bake_multiframe_uv_atlas(
    mesh: AtlasMeshRef<'_>,
    observations: &[FrameObservation],
    atlas_w: u32,
    atlas_h: u32,
    config: AtlasBakeConfig,
) -> Result<AtlasBakeResult> {
    let positions = mesh.positions;
    let normals = mesh.normals;
    let uvs = mesh.uvs;
    let triangles = mesh.triangles;
    let depth_tol_rel = if config.depth_tol_rel.is_finite() {
        config.depth_tol_rel.clamp(0.0, 1.0)
    } else {
        default_depth_tol_rel()
    };
    let depth_tol_abs = if config.depth_tol_abs.is_finite() {
        config.depth_tol_abs.clamp(0.0, 10.0)
    } else {
        default_depth_tol_abs()
    };
    let min_view_cos = if config.min_view_cos.is_finite() {
        config.min_view_cos.clamp(0.0, 1.0)
    } else {
        default_min_view_cos()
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
    }

    let owned_normals: Vec<[f64; 3]>;
    let nrms: &[[f64; 3]] = match normals {
        Some(n) if n.len() == positions.len() => n,
        _ => {
            owned_normals = compute_vertex_normals(positions, triangles);
            &owned_normals
        }
    };

    let srgb_lut = srgb_to_linear_lut();

    // Prepare every observation in parallel: linearize RGB + build exact Z-buffer.
    let prepared: Vec<PreparedObs<'_>> = observations
        .par_iter()
        .map(|obs| {
            let aspect = obs.width as f64 / obs.height as f64;
            let cam = obs.camera.to_kerf_camera(aspect);
            let pose = obs.object_pose.unwrap_or_default();
            let linear_rgb: Vec<[f32; 3]> = obs
                .rgb_u8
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
                .collect();
            let zbuf = rasterize_zbuffer(
                positions,
                triangles,
                &pose,
                &cam,
                obs.width as usize,
                obs.height as usize,
            );
            PreparedObs {
                obs,
                cam,
                aspect,
                pose,
                linear_rgb,
                zbuf,
            }
        })
        .collect();

    let aw = atlas_w as usize;
    let ah = atlas_h as usize;
    let npix = aw * ah;

    // Step 1: Rasterize UV triangles into texel ownership table (`tri_idx` + barycentric coords).
    // This makes Step 2 embarrassingly parallel per texel with zero write contention.
    let mut owner_tri = vec![u32::MAX; npix];
    let mut owner_bary = vec![[0.0f32; 3]; npix];

    for (ti, &[i0, i1, i2]) in triangles.iter().enumerate() {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= uvs.len() || b >= uvs.len() || c >= uvs.len() {
            continue;
        }
        // Match `kerf-compose`'s `texture.rs::Level::at`: texel `(tx, ty)` has center at
        // `u = (tx + 0.5) / aw`, `v = (ty + 0.5) / ah`.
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

    // Step 2: Parallel multi-frame visibility-tested projection & consensus fusion.
    let baked_samples: Vec<(bool, [f32; 3], f32)> = (0..npix)
        .into_par_iter()
        .map(|idx| {
            let ti = owner_tri[idx];
            if ti == u32::MAX {
                return (false, [0.0; 3], 0.0);
            }
            let [i0, i1, i2] = triangles[ti as usize];
            let [b0, b1, b2] = owner_bary[idx].map(f64::from);
            let p_can = [0, 1, 2].map(|a| {
                b0 * positions[i0 as usize][a]
                    + b1 * positions[i1 as usize][a]
                    + b2 * positions[i2 as usize][a]
            });
            let n_can = unit3([0, 1, 2].map(|a| {
                b0 * nrms[i0 as usize][a] + b1 * nrms[i1 as usize][a] + b2 * nrms[i2 as usize][a]
            }));

            let mut samples: Vec<([f64; 3], f64)> = Vec::with_capacity(prepared.len().min(32));

            for prep in &prepared {
                let p_w = prep.pose.transform_point(p_can);
                let n_w = prep.pose.transform_normal(n_can);
                let Some((u, v, ahead)) = project_with_camera(&prep.cam, p_w, prep.aspect) else {
                    continue;
                };
                if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                    continue;
                }
                let view_dir = unit3(sub3(prep.cam.eye, p_w));
                let raw_cos = dot3(n_w, view_dir);
                let facing = if config.double_sided {
                    raw_cos.abs()
                } else {
                    raw_cos
                };
                if facing < min_view_cos {
                    continue;
                }

                let ow = prep.obs.width as usize;
                let oh = prep.obs.height as usize;
                let fx = u * ow as f64 - 0.5;
                let fy = v * oh as f64 - 0.5;
                let ix = fx.round().clamp(0.0, (ow - 1) as f64) as usize;
                let iy = fy.round().clamp(0.0, (oh - 1) as f64) as usize;

                // Exact center-pixel Z-buffer self-occlusion test with grazing-angle slope bias:
                // blocks occluded rear surfaces near silhouettes (unlike 3x3 max depth, which
                // leaked background Z into occluded front pixels).
                let z_ref = prep.zbuf[iy * ow + ix];
                let slope_tol = depth_tol_rel + 0.02 * (1.0 - facing.clamp(0.0, 1.0));
                if z_ref.is_finite() && ahead > f64::from(z_ref) * (1.0 + slope_tol) + depth_tol_abs
                {
                    continue;
                }

                // 4-tap bilinear sampling with strict mask anti-bleed guard.
                let x0 = fx.floor().clamp(0.0, (ow - 1) as f64) as usize;
                let y0 = fy.floor().clamp(0.0, (oh - 1) as f64) as usize;
                let x1 = (x0 + 1).min(ow - 1);
                let y1 = (y0 + 1).min(oh - 1);
                if let Some(mask) = &prep.obs.valid_mask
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
                let w = (facing * facing * border_w) / (ahead * ahead + 0.05);
                if w > 0.0 && w.is_finite() {
                    samples.push((rgb, w));
                }
            }

            if samples.is_empty() {
                (true, [0.0; 3], 0.0)
            } else {
                let (fused, total_w) = fuse_multiview_huber(&samples);
                if total_w > 1e-12 {
                    (
                        true,
                        [fused[0] as f32, fused[1] as f32, fused[2] as f32],
                        total_w as f32,
                    )
                } else {
                    (true, [0.0; 3], 0.0)
                }
            }
        })
        .collect();

    let mut total_mesh_texels = 0usize;
    let mut observed_texels = 0usize;
    let mut linear = vec![[0.0f32; 3]; npix];
    let mut known = vec![false; npix];

    for (idx, &(in_mesh, rgb, w)) in baked_samples.iter().enumerate() {
        if in_mesh {
            total_mesh_texels += 1;
            if w > 0.0 {
                observed_texels += 1;
            }
        }
        if w > 0.0 {
            linear[idx] = rgb;
            known[idx] = true;
        }
    }

    // Step 3: Harmonic Laplace PDE ($\Delta \mathcal{A} = 0$) hole filler & gutter bleed.
    // Seed every unknown texel via multi-source BFS from known Dirichlet boundary texels, then
    // relax via Successive Over-Relaxation (SOR) with fixed boundary conditions.
    let any_known = known.iter().any(|&k| k);
    if any_known && known.iter().any(|&k| !k) {
        let mut visited = known.clone();
        let mut queue = VecDeque::with_capacity(npix / 4);
        for y in 0..ah {
            for x in 0..aw {
                let idx = y * aw + x;
                if known[idx] {
                    // Enqueue only boundary known pixels to keep BFS tight.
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

        // Red-black Gauss-Seidel SOR sweeps ($\Delta A = 0$) preserving known Dirichlet texels.
        let omega = 1.65f32;
        let one_minus_omega = 1.0 - omega;
        for _ in 0..pde_iters {
            for parity in 0..2 {
                for y in 0..ah {
                    let row = y * aw;
                    let start_x = (y + parity) & 1;
                    let mut x = start_x;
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
                                    (one_minus_omega * old[0] + omega * sum[0] * inv)
                                        .clamp(0.0, 1.0),
                                    (one_minus_omega * old[1] + omega * sum[1] * inv)
                                        .clamp(0.0, 1.0),
                                    (one_minus_omega * old[2] + omega * sum[2] * inv)
                                        .clamp(0.0, 1.0),
                                ];
                            }
                        }
                        x += 2;
                    }
                }
            }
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
        total_mesh_texels,
        observed_texels,
        filled_texels,
        observed_ratio,
    })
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

/// Build a topology-agnostic intrinsic geodesic-harmonic $K$-handle deformation cage on an
/// arbitrary triangle mesh via Farthest-Point Sampling (or user-specified anchor points), exact
/// intrinsic shortest-path Shepard weights $u_k(v) = d_g(v, h_k)^{-2}$, and pinned scale-invariant
/// cotangent Laplacian smoothing.
///
/// Guarantees:
/// - **Partition of unity**: $\sum_{m=0}^3 w_m(v) = 1.0$, $w_m(v) \ge 0$ for every vertex $v$.
/// - **Smooth Kronecker delta (zero 1-vertex spike)**: $w_k(h_k) = 1$, $w_{j \neq k}(h_k) = 0$,
///   and $\nabla w_k(h_k) = 0$ so 1-ring neighbors move smoothly with each handle.
/// - **Resolution- & horizon-independent**: no diffusion-step cap underflow on high-res meshes,
///   graceful Euclidean fallback on disconnected islands, and NaN/Inf position sanitization.
/// - **Zero humanoid assumption**: works identically on vehicles, terrain, props, foliage, or video reliefs.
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

    // Step 2: Build scale-invariant mesh adjacency with edge lengths (for Dijkstra geodesic
    // distance) and dimensionless positive cotangent + normalized inverse-length weights.
    let mut edge_len_sum = 0.0f64;
    let mut edge_len_cnt = 0usize;
    for &[i0, i1, i2] in triangles {
        let verts = [i0 as usize, i1 as usize, i2 as usize];
        if verts.iter().any(|&v| v >= n) {
            continue;
        }
        for (a, b) in [(0, 1), (1, 2), (2, 0)] {
            if verts[a] != verts[b] {
                edge_len_sum += dist2(clean_pos[verts[a]], clean_pos[verts[b]]).sqrt();
                edge_len_cnt += 1;
            }
        }
    }
    let mean_edge = if edge_len_cnt > 0 {
        (edge_len_sum / edge_len_cnt as f64).max(1e-6)
    } else {
        1.0
    };

    let mut adj_raw: Vec<Vec<(usize, f64, f64)>> = vec![Vec::new(); n];
    for &[i0, i1, i2] in triangles {
        let verts = [i0 as usize, i1 as usize, i2 as usize];
        if verts.iter().any(|&v| v >= n) {
            continue;
        }
        let p = [
            clean_pos[verts[0]],
            clean_pos[verts[1]],
            clean_pos[verts[2]],
        ];
        let pairs = [(0, 1, 2), (1, 2, 0), (2, 0, 1)];
        for (a, b, opp) in pairs {
            let va = verts[a];
            let vb = verts[b];
            if va == vb {
                continue;
            }
            let e_len = dist2(p[a], p[b]).sqrt().max(1e-6);
            let u = sub3(p[a], p[opp]);
            let v = sub3(p[b], p[opp]);
            let cross_len = norm3(cross3(u, v));
            let cot = if cross_len > 1e-10 {
                (dot3(u, v) / cross_len).clamp(0.0, 8.0)
            } else {
                0.0
            };
            let w = 0.5 * cot + 0.15 * (mean_edge / e_len).min(10.0);
            adj_raw[va].push((vb, w, e_len));
            adj_raw[vb].push((va, w, e_len));
        }
    }

    // Merge duplicate edges into sorted adjacency lists `(neighbor, laplacian_weight, edge_len)`.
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
            merged
        })
        .collect();

    let mut is_handle = vec![None::<usize>; n];
    for (hi, &hv) in handle_verts.iter().enumerate() {
        is_handle[hv] = Some(hi);
    }

    let inv_deg: Vec<f64> = adj
        .iter()
        .map(|nbs| {
            let s: f64 = nbs.iter().map(|&(_, w, _)| w).sum();
            if s > 1e-12 {
                1.0 / s
            } else {
                0.0
            }
        })
        .collect();

    // Step 3: Exact intrinsic geodesic distances $d_g(v, h_k)$ via parallel Dijkstra per handle.
    // Disconnected islands automatically fall back to exact 3D Euclidean distance to each handle.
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
                for &(nb, _, e_len) in &adj[v] {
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

    // Step 4: Normalize intrinsic Shepard-Geodesic weights $w_k(v) = d_k(v)^{-2} / \sum_j d_j(v)^{-2}$
    // (C^1 zero-gradient plateau at every handle anchor, strictly positive, zero underflow at any
    // mesh resolution), then apply 6 gentle pinned cotangent smoothing sweeps to erase any crease.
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
        // Scale distances by `min_d` before squaring so `d_rel >= 1.0` never underflows/overflows.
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

    // Gentle interior cotangent smoothing (6 sweeps, pinned at handles) preserves strong 1-ring
    // support while producing C^infty-smooth transitions between handles.
    let per_handle: Vec<Vec<f64>> = per_handle
        .into_par_iter()
        .map(|mut cur| {
            let mut nxt = cur.clone();
            for _ in 0..6 {
                for vi in 0..n {
                    if is_handle[vi].is_some() || inv_deg[vi] == 0.0 {
                        nxt[vi] = cur[vi];
                        continue;
                    }
                    let mut acc = 0.0f64;
                    for &(nb, ew, _) in &adj[vi] {
                        acc += ew * cur[nb];
                    }
                    nxt[vi] = 0.55 * cur[vi] + 0.45 * (acc * inv_deg[vi]);
                }
                std::mem::swap(&mut cur, &mut nxt);
            }
            cur
        })
        .collect();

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

/// Estimated scene illumination from observed surface normals and linear radiance via
/// order-1 Spherical Harmonics ($L_0, L_1$).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShLightProbe {
    /// Order-1 SH coefficients per RGB channel: `[c0, cx, cy, cz]` where
    /// `E(n) ≈ c0 + cx*nx + cy*ny + cz*nz`.
    pub sh_rgb: [[f64; 4]; 3],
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

/// Fit an order-1 Spherical Harmonics irradiance probe from `(world_normal, linear_rgb)` samples
/// via Tikhonov-regularized $4 \times 4$ normal equations.
pub fn estimate_sh_lighting(samples: &[([f64; 3], [f32; 3])]) -> ShLightProbe {
    let mut ata = [[0.0f64; 4]; 4];
    let mut aty = [[0.0f64; 4]; 3];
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
        let b = [1.0, n[0], n[1], n[2]];
        for r in 0..4 {
            for c in 0..4 {
                ata[r][c] += b[r] * b[c];
            }
            for ch in 0..3 {
                aty[ch][r] += b[r] * f64::from(rgb[ch].max(0.0));
            }
        }
        count += 1;
    }

    if count == 0 {
        return ShLightProbe {
            sh_rgb: [[0.5, 0.0, 0.0, 0.0]; 3],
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
    let lambda = (count as f64 * 1e-3).max(1e-4);
    for (i, row) in ata.iter_mut().enumerate() {
        row[i] += lambda;
    }

    let mut sh_rgb = [[0.0f64; 4]; 3];
    for ch in 0..3 {
        sh_rgb[ch] = solve_4x4(ata, aty[ch]).unwrap_or([0.5, 0.0, 0.0, 0.0]);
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
    /// Atlas baking configuration.
    #[serde(default)]
    pub config: AtlasBakeConfig,
    /// Optional harmonic cage handle count (`> 0` builds a harmonic cage).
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
    /// Whether to estimate an order-1 Spherical Harmonics light probe from the baked atlas + normals.
    #[serde(default)]
    pub estimate_lighting: bool,
}

const fn default_atlas_dim() -> u32 {
    512
}

/// One observation entry inside [`WorldBakeSpec`].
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
}

/// Structured JSON report returned by [`run_world_bake_spec`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBakeReport {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handles: Option<Vec<CageHandle>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_probe: Option<ShLightProbe>,
}

/// Execute a [`WorldBakeSpec`] from disk/memory (used by `kerf world bake`).
pub fn run_world_bake_spec(spec: &WorldBakeSpec, base_dir: &Path) -> Result<WorldBakeReport> {
    let resolve = |p: &Path| -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };

    let positions: Vec<[f64; 3]> = if let Some(p) = &spec.positions {
        p.clone()
    } else if let Some(path) = &spec.positions_f64_path {
        read_f64_triples(&resolve(path))?
    } else {
        return Err(EngineError::msg(
            "WorldBakeSpec requires `positions` or `positions_f64_path`",
        ));
    };

    let uvs: Vec<[f32; 2]> = if let Some(u) = &spec.uvs {
        u.clone()
    } else if let Some(path) = &spec.uvs_f32_path {
        read_f32_pairs(&resolve(path))?
    } else {
        vec![[0.5, 0.5]; positions.len()]
    };

    let triangles: Vec<[u32; 3]> = if let Some(t) = &spec.triangles {
        t.clone()
    } else if let Some(path) = &spec.triangles_u32_path {
        read_u32_triples(&resolve(path))?
    } else {
        return Err(EngineError::msg(
            "WorldBakeSpec requires `triangles` or `triangles_u32_path`",
        ));
    };

    let placement = world_to_gltf_centered(&positions);
    let normals = compute_vertex_normals(&positions, &triangles);

    let (
        total_mesh_texels,
        observed_texels,
        filled_texels,
        observed_ratio,
        out_atlas_path,
        light_probe,
    ) = if !spec.observations.is_empty() {
        let mut obs_vec = Vec::with_capacity(spec.observations.len());
        for o in &spec.observations {
            let rgb_u8 = if let Some(raw) = &o.rgb_u8 {
                raw.clone()
            } else if let Some(path) = &o.rgb_path {
                std::fs::read(resolve(path)).map_err(|e| {
                    EngineError::msg(format!("reading observation rgb {}: {e}", path.display()))
                })?
            } else {
                return Err(EngineError::msg(
                    "observation requires `rgb_u8` or `rgb_path`",
                ));
            };
            let valid_mask = if let Some(m) = &o.valid_mask {
                Some(m.clone())
            } else if let Some(path) = &o.valid_mask_path {
                Some(std::fs::read(resolve(path)).map_err(|e| {
                    EngineError::msg(format!("reading observation mask {}: {e}", path.display()))
                })?)
            } else {
                None
            };
            obs_vec.push(FrameObservation {
                width: o.width,
                height: o.height,
                rgb_u8,
                camera: o.camera,
                object_pose: o.object_pose,
                valid_mask,
            });
        }

        let baked = bake_multiframe_uv_atlas(
            AtlasMeshRef {
                positions: &positions,
                normals: Some(&normals),
                uvs: &uvs,
                triangles: &triangles,
            },
            &obs_vec,
            spec.atlas_width,
            spec.atlas_height,
            spec.config,
        )?;

        let written_path = if let Some(out) = &spec.out_atlas_rgb_path {
            let abs = resolve(out);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    EngineError::msg(format!("creating atlas dir {}: {e}", parent.display()))
                })?;
            }
            std::fs::write(&abs, &baked.rgb_u8)
                .map_err(|e| EngineError::msg(format!("writing atlas {}: {e}", abs.display())))?;
            Some(abs)
        } else {
            None
        };

        let probe = if spec.estimate_lighting {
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
            Some(estimate_sh_lighting(&samples))
        } else {
            None
        };

        (
            baked.total_mesh_texels,
            baked.observed_texels,
            baked.filled_texels,
            baked.observed_ratio,
            written_path,
            probe,
        )
    } else {
        (0, 0, 0, 0.0, None, None)
    };

    let handles = if let Some(k) = spec.k_handles
        && k > 0
    {
        let cage =
            build_harmonic_cage(&positions, &triangles, k, spec.explicit_anchors.as_deref())?;
        if let Some(out_j) = &spec.out_cage_joints_path {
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
        if let Some(out_w) = &spec.out_cage_weights_path {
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
        vertex_count: positions.len(),
        triangle_count: triangles.len(),
        mid_world: placement.mid_world,
        tall_world: placement.tall_world,
        bbox_min: placement.bbox_min,
        bbox_max: placement.bbox_max,
        atlas_width: spec.atlas_width,
        atlas_height: spec.atlas_height,
        total_mesh_texels,
        observed_texels,
        filled_texels,
        observed_ratio,
        out_atlas_rgb_path: out_atlas_path,
        handles,
        light_probe,
    })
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

/// Exact partial-pivoting Gaussian elimination on a $4 \times 4$ linear system.
fn solve_4x4(mut a: [[f64; 4]; 4], mut b: [f64; 4]) -> Option<[f64; 4]> {
    for col in 0..4 {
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
        for r in (col + 1)..4 {
            let f = a[r][col] / diag;
            a[r][col] = 0.0;
            for c in (col + 1)..4 {
                a[r][c] -= f * a[col][c];
            }
            b[r] -= f * b[col];
        }
    }
    let mut x = [0.0f64; 4];
    for r in (0..4).rev() {
        let mut s = b[r];
        for c in (r + 1)..4 {
            s -= a[r][c] * x[c];
        }
        x[r] = s / a[r][r];
    }
    Some(x)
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
            },
            FrameObservation {
                width: w as u32,
                height: h as u32,
                rgb_u8: f1_rgb,
                camera: cam,
                object_pose: None,
                valid_mask: Some(f1_mask),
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
}
