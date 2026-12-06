//! A world built from frames: the background as a shell, each layer in front of it as a
//! body of its own, where each layer is in each frame, and their atlases baked from the
//! frames — what `kerf world build` does.
//!
//! The frames, their cameras, their depths (if any were measured) and each layer's masks
//! come in; meshes in Kerf's world, a track for each layer and [`WorldBakeReport`]s go out.

use std::path::{Path, PathBuf};

use kerf_geom::place::Camera;
use serde::{Deserialize, Serialize};

use crate::analysis::world_atlas::{
    project_with_camera, run_world_bake_batch_spec, unproject_with_camera, ObservationSpec,
    RigidFramePose, WorldBakeBatchSpec, WorldBakeObjectSpec, WorldBakeReport, WorldCameraKey,
};
use crate::analysis::world_depth::fill_depth;
use crate::analysis::world_observe::{resized_bytes_by, Between};
use crate::error::{EngineError, Result};

/// The background's name among a world's objects.
const SHELL: &str = "bg_shell";

/// With no depth measured, a layer is no further than this share of the background's
/// distance: in front of what it covers.
const NEARER_THAN_BEHIND: f64 = 0.93;

/// How far the background's shell may reach past the reference frame, in frames.
const SHELL_REACH: f64 = 0.6;

/// A cell of a layer's grid is the layer's when its mask covers this much of it.
const CELL_COVERED: f32 = 0.45;

/// A corner of a layer's grid is inside the layer when its mask covers this much of it.
const CORNER_COVERED: f32 = 0.25;

/// Sweeps of the depth fill behind a layer's own edge.
const LAYER_FILL_SWEEPS: usize = 12;

/// Sweeps of the depth fill of the background behind the layers.
const SHELL_FILL_SWEEPS: usize = 40;

/// How many pixels a layer's footprint is grown by before the background's atlas reads a frame.
const FRINGE: usize = 2;

/// A layer's middle is the mean of about this many of its pixels.
const CENTROID_SAMPLES: usize = 512;

/// A frame shows a good deal less of a layer than the whole ones do below this share.
const CUT_OFF_BELOW: f64 = 0.85;

/// The most cells a grid has along a side.
const MOST_CELLS: usize = 4096;

/// A mask read at another size than its own is on where it covers this much of a pixel.
const MASK_COVERS: f32 = 0.5;

/// One frame of what a world is built from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildObservation {
    /// The frame's own size. The world has the first frame's; a frame of another size is
    /// resized to that, kept sharp.
    pub width: u32,
    pub height: u32,
    /// Raw `u8` RGB bytes, `width * height * 3`.
    pub rgb_path: PathBuf,
    pub camera: WorldCameraKey,
    /// When the frame is, in seconds.
    #[serde(default)]
    pub at: f64,
    /// How far ahead of the camera each pixel is, in frame heights: little-endian `f32`, a
    /// row after a row. Either every frame has one or none has.
    #[serde(default)]
    pub depth_f32_path: Option<PathBuf>,
    /// The depth's own size, `[width, height]`, where it is not the world's: it is read at
    /// the world's from corner to corner, between its values.
    #[serde(default)]
    pub depth_size: Option<[u32; 2]>,
}

/// One layer in front of the background.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildLayer {
    pub id: String,
    /// The layer's mask in each frame: a byte a pixel, 0 where it is not.
    pub mask_paths: Vec<PathBuf>,
    /// Each mask's own size, `[width, height]`, where they are not all the world's: a mask
    /// of another size is on where it covers half of a pixel or more.
    #[serde(default)]
    pub mask_sizes: Option<Vec<[u32; 2]>>,
    /// Where the layer is in each frame, if that is known; found from its masks otherwise.
    #[serde(default)]
    pub poses: Option<Vec<RigidFramePose>>,
}

/// What `kerf world build <spec.json>` reads.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBuildSpec {
    pub observations: Vec<BuildObservation>,
    #[serde(default)]
    pub layers: Vec<BuildLayer>,
    /// The frame the background's shape is taken from.
    #[serde(default)]
    pub ref_frame: usize,
    /// How far ahead everything is where no depth was measured, in frame heights.
    pub default_depth: f64,
    /// How deep a layer's body is behind its face, in frame heights.
    pub fg_relief: f64,
    /// The background's grid, cells across and down.
    pub bg_grid: [usize; 2],
    /// A layer's grid, cells across and down.
    pub fg_grid: [usize; 2],
    /// An atlas's size in texels.
    pub atlas: [u32; 2],
    /// How many handles each layer's cage has.
    #[serde(default)]
    pub k_handles: usize,
    /// The folder the meshes, atlases and cages are written into.
    pub out_dir: PathBuf,
}

/// Where an object is at a time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackKey {
    pub at: f64,
    pub pose: RigidFramePose,
}

/// One object of a built world.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuiltObject {
    /// `N * 3` little-endian `f64`, in Kerf's world.
    pub positions_f64_path: PathBuf,
    /// `N * 2` little-endian `f32`.
    pub uvs_f32_path: PathBuf,
    /// `T * 3` little-endian `u32`.
    pub triangles_u32_path: PathBuf,
    /// `N * 4` little-endian `u16`, for an object with a cage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cage_joints_path: Option<PathBuf>,
    /// `N * 4` little-endian `f32`, for an object with a cage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cage_weights_path: Option<PathBuf>,
    /// Where the object's middle is over time; empty for the background, which stays.
    pub track: Vec<TrackKey>,
    /// Its atlas, bounds, handles and light, by the object's `id`.
    pub bake: WorldBakeReport,
}

/// What `kerf world build` answers: the background first, then each layer that any frame shows.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldBuildReport {
    pub objects: Vec<BuiltObject>,
}

/// A mesh in Kerf's world.
#[derive(Clone, Debug, Default, PartialEq)]
struct SheetMesh {
    positions: Vec<[f64; 3]>,
    uvs: Vec<[f32; 2]>,
    triangles: Vec<[u32; 3]>,
}

/// What of a frame a sheet is made of.
#[derive(Clone, Copy, Debug)]
enum Cut<'a> {
    /// All of it, and as far past it as `(u0, u1, v0, v1)` reach in frames.
    Whole([f64; 4]),
    /// What a mask covers, closed behind by a back `back` deep at its thickest.
    Masked { mask: &'a [bool], back: Option<f64> },
}

/// `n` values from `start` to `stop`, both ends among them.
pub(super) fn linspace(start: f64, stop: f64, n: usize) -> Vec<f64> {
    if n == 1 {
        return vec![start];
    }
    let step = (stop - start) / (n - 1) as f64;
    (0..n)
        .map(|i| {
            if i == n - 1 {
                stop
            } else {
                start + i as f64 * step
            }
        })
        .collect()
}

/// `a`, `iw` by `ih`, read at `ow` by `oh` places from corner to corner, between its pixels
/// in proportion.
pub(super) fn resampled(a: &[f32], iw: usize, ih: usize, ow: usize, oh: usize) -> Vec<f32> {
    if iw == ow && ih == oh {
        return a.to_vec();
    }
    let along = |from: usize, to: usize| -> Vec<(usize, usize, f64)> {
        linspace(0.0, from.saturating_sub(1) as f64, to)
            .into_iter()
            .map(|c| {
                let c = c as f32;
                let lo = c.floor() as usize;
                (lo, (lo + 1).min(from - 1), f64::from(c) - lo as f64)
            })
            .collect()
    };
    let (xs, ys) = (along(iw, ow), along(ih, oh));
    let mut out = Vec::with_capacity(ow * oh);
    for &(y0, y1, wy) in &ys {
        for &(x0, x1, wx) in &xs {
            let at = |y: usize, x: usize| f64::from(a[y * iw + x]);
            let top = at(y0, x0) * (1.0 - wx) + at(y0, x1) * wx;
            let bot = at(y1, x0) * (1.0 - wx) + at(y1, x1) * wx;
            out.push((top * (1.0 - wy) + bot * wy) as f32);
        }
    }
    out
}

/// The squared distance from each place of `f` to the nearest place of it that is 0, along
/// one line (Felzenszwalb and Huttenlocher's lower envelope of parabolas).
fn squared_distance_1d(f: &[f64], out: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    for q in 1..n {
        loop {
            let p = v[k];
            let s = ((f[q] + (q * q) as f64) - (f[p] + (p * p) as f64))
                / (2.0 * q as f64 - 2.0 * p as f64);
            if s <= z[k] && k > 0 {
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f64::INFINITY;
                break;
            }
        }
    }
    k = 0;
    for (q, slot) in out.iter_mut().enumerate().take(n) {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let d = q as f64 - v[k] as f64;
        *slot = d * d + f[v[k]];
    }
}

/// How far each pixel of `mask` is from the nearest pixel outside it, in pixels, the
/// picture's surround being outside: a mask that touches the edge still falls to zero there.
pub(super) fn distance_inside(mask: &[bool], w: usize, h: usize) -> Vec<f64> {
    let (pw, ph) = (w + 2, h + 2);
    let far = (ph * ph + pw * pw + 1) as f64;
    let mut f = vec![0.0f64; pw * ph];
    for y in 0..h {
        for x in 0..w {
            if mask[y * w + x] {
                f[(y + 1) * pw + x + 1] = far;
            }
        }
    }
    let longest = pw.max(ph);
    let (mut v, mut z) = (vec![0usize; longest], vec![0.0f64; longest + 1]);
    let mut line = vec![0.0f64; longest];
    let mut done = vec![0.0f64; longest];
    for y in 0..ph {
        line[..pw].copy_from_slice(&f[y * pw..(y + 1) * pw]);
        squared_distance_1d(&line[..pw], &mut done[..pw], &mut v, &mut z);
        f[y * pw..(y + 1) * pw].copy_from_slice(&done[..pw]);
    }
    for x in 0..pw {
        for y in 0..ph {
            line[y] = f[y * pw + x];
        }
        squared_distance_1d(&line[..ph], &mut done[..ph], &mut v, &mut z);
        for y in 0..ph {
            f[y * pw + x] = done[y];
        }
    }
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            out.push(f[(y + 1) * pw + x + 1].max(0.0).sqrt());
        }
    }
    out
}

/// The `x` of least `|rows·x − b|`, and of the least length among those if there are many
/// (a one-sided Jacobi singular value decomposition; a direction `rows` barely reaches,
/// under `1e-12` of the one it reaches most, counts as not reached).
fn least_squares(rows: &[[f64; 3]], b: &[f64]) -> [f64; 3] {
    let mut a = rows.to_vec();
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..60 {
        let mut turned = false;
        for p in 0..2 {
            for q in p + 1..3 {
                let (mut alpha, mut beta, mut gamma) = (0.0f64, 0.0f64, 0.0f64);
                for r in &a {
                    alpha += r[p] * r[p];
                    beta += r[q] * r[q];
                    gamma += r[p] * r[q];
                }
                if gamma == 0.0 || gamma.abs() <= 1e-15 * (alpha * beta).sqrt() {
                    continue;
                }
                turned = true;
                let zeta = (beta - alpha) / (2.0 * gamma);
                let t = zeta.signum() / (zeta.abs() + (1.0 + zeta * zeta).sqrt());
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = c * t;
                for r in a.iter_mut().chain(v.iter_mut()) {
                    let (x, y) = (r[p], r[q]);
                    r[p] = c * x - s * y;
                    r[q] = s * x + c * y;
                }
            }
        }
        if !turned {
            break;
        }
    }
    let squared: [f64; 3] = std::array::from_fn(|i| a.iter().map(|r| r[i] * r[i]).sum());
    let most = squared.iter().copied().fold(0.0f64, f64::max).sqrt();
    let mut x = [0.0f64; 3];
    for i in 0..3 {
        if squared[i].sqrt() <= 1e-12 * most || squared[i] == 0.0 {
            continue;
        }
        let onto: f64 = a.iter().zip(b).map(|(r, b)| r[i] * b).sum();
        for (k, slot) in x.iter_mut().enumerate() {
            *slot += v[k][i] * onto / squared[i];
        }
    }
    x
}

/// The slopes `(a, b)` of the plane `1/d = a·u + b·v + c` nearest the valid pixels of
/// `inv_depth`, in frames, the pixels near the picture's edge counting double: it is the
/// edge the plane is carried on from.
fn inverse_depth_slopes(inv_depth: &[f64], valid: &[bool], w: usize, h: usize) -> (f64, f64) {
    if h < 1 || w < 1 || valid.iter().filter(|v| **v).count() < 3 {
        return (0.0, 0.0);
    }
    let (step_y, step_x) = ((h / 48).max(1), (w / 48).max(1));
    let (bx, by) = ((w / 16).max(1), (h / 16).max(1));
    let (half_x, half_y) = ((step_x / 2).max(1), (step_y / 2).max(1));
    let on_border = |y: usize, x: usize| {
        ((y < by || y >= h.saturating_sub(by)) && x.is_multiple_of(half_x))
            || ((x < bx || x >= w.saturating_sub(bx)) && y.is_multiple_of(half_y))
    };
    let sampled = |y: usize, x: usize| {
        (y.is_multiple_of(step_y) && x.is_multiple_of(step_x)) || on_border(y, x)
    };
    let places = |only_sampled: bool| -> Vec<(usize, usize)> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (y, x)))
            .filter(|&(y, x)| valid[y * w + x] && (!only_sampled || sampled(y, x)))
            .collect()
    };
    let mut at = places(true);
    if at.len() < 3 {
        at = places(false);
        if at.len() < 3 {
            return (0.0, 0.0);
        }
    }
    let mut rows = Vec::with_capacity(at.len());
    let mut b = Vec::with_capacity(at.len());
    for &(y, x) in &at {
        let du = (x as f64 + 0.5) / w as f64 - 0.5;
        let dv = (y as f64 + 0.5) / h as f64 - 0.5;
        let weight = if on_border(y, x) { 2.0f64.sqrt() } else { 1.0 };
        rows.push([du * weight, dv * weight, weight]);
        b.push(inv_depth[y * w + x] * weight);
    }
    let fit = least_squares(&rows, &b);
    let a_slope = if w >= 2 { fit[0] } else { 0.0 };
    let b_slope = if h >= 2 { fit[1] } else { 0.0 };
    if a_slope.is_finite() && b_slope.is_finite() {
        (a_slope, b_slope)
    } else {
        (0.0, 0.0)
    }
}

/// The middle of a sorted-or-not list: the mean of its two middle values when it has an
/// even number.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        0.5 * (values[n / 2 - 1] + values[n / 2])
    }
}

/// The depth at each corner of a `gw` by `gh` grid over `(u0, u1, v0, v1)` of a frame, which
/// may reach past it. Past the frame the depth goes on as the plane nearest the frame's own
/// does: a flat thing has `1/d` affine in the frame, so a wall or a floor is carried on as
/// the wall or floor it is, and inside the frame the depth is the one given.
fn depth_past_the_frame(
    depth: &[f32],
    w: usize,
    h: usize,
    [u0, u1, v0, v1]: [f64; 4],
    gw: usize,
    gh: usize,
    rest: f64,
) -> Vec<f64> {
    let valid: Vec<bool> = depth
        .iter()
        .map(|d| d.is_finite() && f64::from(*d) > 1e-6)
        .collect();
    let known: Vec<f64> = depth
        .iter()
        .zip(&valid)
        .filter(|(_, v)| **v)
        .map(|(d, _)| f64::from(*d))
        .collect();
    let (min_d, max_d, med_d) = if known.is_empty() {
        (rest, rest, rest)
    } else {
        (
            known.iter().copied().fold(f64::INFINITY, f64::min),
            known.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            median(known),
        )
    };
    let inv: Vec<f64> = depth
        .iter()
        .zip(&valid)
        .map(|(d, v)| 1.0 / (if *v { f64::from(*d) } else { med_d }).max(1e-6))
        .collect();
    let (a_slope, b_slope) = inverse_depth_slopes(&inv, &valid, w, h);

    let us = linspace(u0, u1, gw + 1);
    let vs = linspace(v0, v1, gh + 1);
    let inside = |n: usize| {
        if n >= 2 {
            (0.5 / n as f64, 1.0 - 0.5 / n as f64)
        } else {
            (0.5, 0.5)
        }
    };
    let ((u_lo, u_hi), (v_lo, v_hi)) = (inside(w), inside(h));
    let held = |at: &[f64], lo: f64, hi: f64, n: usize| -> Vec<(f64, usize, usize, f64)> {
        at.iter()
            .map(|c| {
                let c = c.clamp(lo, hi);
                let f = (c * n as f64 - 0.5).clamp(0.0, n.saturating_sub(1) as f64);
                let first = f.floor() as usize;
                (
                    c,
                    first,
                    (first + 1).min(n.saturating_sub(1)),
                    f - first as f64,
                )
            })
            .collect()
    };
    let (xs, ys) = (held(&us, u_lo, u_hi, w), held(&vs, v_lo, v_hi, h));
    let d_min = (0.25 * min_d).max(1e-4);
    let d_max = (d_min * 1.01).max(4.0 * max_d);
    let mut out = Vec::with_capacity((gw + 1) * (gh + 1));
    for (v, &(vc, y0, y1, wy)) in vs.iter().zip(&ys) {
        for (u, &(uc, x0, x1, wx)) in us.iter().zip(&xs) {
            let top = inv[y0 * w + x0] * (1.0 - wx) + inv[y0 * w + x1] * wx;
            let bot = inv[y1 * w + x0] * (1.0 - wx) + inv[y1 * w + x1] * wx;
            let within = top * (1.0 - wy) + bot * wy;
            let carried = within + a_slope * (u - uc) + b_slope * (v - vc);
            out.push(1.0 / carried.clamp(1.0 / d_max, 1.0 / d_min));
        }
    }
    out
}

/// A depth map as a sheet of triangles in Kerf's world, seen from `cam`: all of the frame,
/// or what a mask covers of it with a back behind.
///
/// A masked sheet's grid covers the mask's bounding box. Its back is pushed straight away
/// from the camera, thickest where the mask is widest, and stitched to the face around the
/// edge; the face and the back have a half of the atlas each.
fn sheet_mesh(
    depth: &[f32],
    w: usize,
    h: usize,
    cam: &Camera,
    aspect: f64,
    grid: [usize; 2],
    cut: Cut<'_>,
) -> SheetMesh {
    let (gw, gh) = (grid[0].max(4), grid[1].max(4));
    let corners = (gw + 1) * (gh + 1);
    let (bounds, d_grid, cell_active, swell): ([f64; 4], Vec<f64>, Vec<bool>, Vec<f32>);
    match cut {
        Cut::Masked { mask, .. } => {
            let covered = (0..h)
                .flat_map(|y| (0..w).map(move |x| (y, x)))
                .filter(|&(y, x)| mask[y * w + x]);
            let Some((y0, y1, x0, x1)) = covered.fold(None, |acc, (y, x)| match acc {
                None => Some((y, y, x, x)),
                Some((y0, y1, x0, x1)) => Some((y0.min(y), y1.max(y), x0.min(x), x1.max(x))),
            }) else {
                return SheetMesh::default();
            };
            let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
            let mut depth_crop = Vec::with_capacity(cw * ch);
            let mut mask_crop = Vec::with_capacity(cw * ch);
            for y in y0..=y1 {
                depth_crop.extend_from_slice(&depth[y * w + x0..=y * w + x1]);
                mask_crop.extend_from_slice(&mask[y * w + x0..=y * w + x1]);
            }
            let as_f32: Vec<f32> = mask_crop.iter().map(|m| f32::from(u8::from(*m))).collect();
            let cover = resampled(&as_f32, cw, ch, gw, gh);
            let mut active: Vec<bool> = cover.iter().map(|c| *c >= CELL_COVERED).collect();
            if !active.iter().any(|a| *a) {
                active = cover.iter().map(|c| *c > 0.0).collect();
            }
            let inside: Vec<f32> = resampled(&as_f32, cw, ch, gw + 1, gh + 1)
                .iter()
                .map(|c| f32::from(u8::from(*c >= CORNER_COVERED)))
                .collect();
            // The depth just outside the layer is the background's: a corner on the layer's
            // edge reads the layer's own depth carried outwards, not a mix of the two.
            let own = fill_depth(&depth_crop, &mask_crop, cw, ch, LAYER_FILL_SWEEPS);
            d_grid = resampled(&own, cw, ch, gw + 1, gh + 1)
                .iter()
                .map(|d| f64::from(*d))
                .collect();
            let mut round = vec![0.0f32; corners];
            if matches!(cut, Cut::Masked { back: Some(_), .. }) {
                let far: Vec<f32> = distance_inside(&mask_crop, cw, ch)
                    .iter()
                    .map(|d| *d as f32)
                    .collect();
                let far: Vec<f32> = resampled(&far, cw, ch, gw + 1, gh + 1)
                    .iter()
                    .zip(&inside)
                    .map(|(d, m)| d * m)
                    .collect();
                let most = far.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                if f64::from(most) > 1e-6 {
                    round = far.iter().map(|d| (d.max(0.0) / most).sqrt()).collect();
                }
            }
            bounds = [
                x0 as f64 / w as f64,
                (x1 + 1) as f64 / w as f64,
                y0 as f64 / h as f64,
                (y1 + 1) as f64 / h as f64,
            ];
            cell_active = active;
            swell = round;
        }
        Cut::Whole(reach) => {
            d_grid = if reach == [0.0, 1.0, 0.0, 1.0] {
                resampled(depth, w, h, gw + 1, gh + 1)
                    .iter()
                    .map(|d| f64::from(*d))
                    .collect()
            } else {
                let rest = 0.5 / (Camera::RESTING_FOV.to_radians() / 2.0).tan();
                depth_past_the_frame(depth, w, h, reach, gw, gh, rest)
            };
            bounds = reach;
            cell_active = vec![true; gw * gh];
            swell = vec![0.0; corners];
        }
    }
    let [u0, u1, v0, v1] = bounds;
    let (us, vs) = (linspace(u0, u1, gw + 1), linspace(v0, v1, gh + 1));
    // Each object has the whole of its atlas: its own corner-to-corner, not the frame's.
    let local = |n: usize| -> Vec<f32> {
        linspace(0.0, 1.0, n + 1)
            .iter()
            .map(|c| *c as f32)
            .collect()
    };
    let (lu, lv) = (local(gw), local(gh));
    let focal = cam.focal.max(1e-9);

    let mut used = vec![false; corners];
    for cy in 0..gh {
        for cx in 0..gw {
            if cell_active[cy * gw + cx] {
                for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    used[(cy + dy) * (gw + 1) + cx + dx] = true;
                }
            }
        }
    }
    let mut id = vec![u32::MAX; corners];
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut ways = Vec::new();
    for gy in 0..=gh {
        for gx in 0..=gw {
            let at = gy * (gw + 1) + gx;
            if !used[at] {
                continue;
            }
            id[at] = positions.len() as u32;
            let rx = ((us[gx] - 0.5) * aspect) / focal;
            let ry = (vs[gy] - 0.5) / focal;
            let d = d_grid[at];
            positions.push(std::array::from_fn(|k| {
                cam.eye[k] + d * (cam.forward[k] + rx * cam.right[k] + ry * cam.down[k])
            }));
            uvs.push([lu[gx], lv[gy]]);
            ways.push(at);
        }
    }
    let front = positions.len() as u32;
    let cells: Vec<(usize, usize, [u32; 4])> = (0..gh)
        .flat_map(|cy| (0..gw).map(move |cx| (cy, cx)))
        .filter(|&(cy, cx)| cell_active[cy * gw + cx])
        .map(|(cy, cx)| {
            let corner = |dy: usize, dx: usize| id[(cy + dy) * (gw + 1) + cx + dx];
            (
                cy,
                cx,
                [corner(0, 0), corner(0, 1), corner(1, 0), corner(1, 1)],
            )
        })
        .collect();
    // Wound to face the camera.
    let mut triangles: Vec<[u32; 3]> = Vec::with_capacity(cells.len() * 2);
    triangles.extend(cells.iter().map(|&(_, _, [a, _, c, d])| [a, c, d]));
    triangles.extend(cells.iter().map(|&(_, _, [a, b, _, d])| [a, d, b]));

    let Cut::Masked {
        back: Some(deep), ..
    } = cut
    else {
        return SheetMesh {
            positions,
            uvs,
            triangles,
        };
    };
    let behind: Vec<[f64; 3]> = positions
        .iter()
        .zip(&ways)
        .map(|(p, at)| {
            let thick = deep * (0.12 + 0.88 * f64::from(swell[*at]));
            std::array::from_fn(|k| p[k] + thick * cam.forward[k])
        })
        .collect();
    // The face in the left half of the atlas and the back in the right, with a gutter
    // between: a texel is read for one of them only.
    let half = |from: f32| -> Vec<[f32; 2]> {
        uvs.iter()
            .map(|uv| [from + uv[0] * 0.47, 0.01 + uv[1] * 0.98])
            .collect()
    };
    let (face_uvs, back_uvs) = (half(0.01), half(0.52));
    triangles.extend(
        cells
            .iter()
            .map(|&(_, _, [a, _, c, d])| [a + front, d + front, c + front]),
    );
    triangles.extend(
        cells
            .iter()
            .map(|&(_, _, [a, b, _, d])| [a + front, b + front, d + front]),
    );
    // Closed around the edge: a wall wherever a cell of the layer has none beside it.
    let active = |cy: usize, cx: usize| cell_active[cy * gw + cx];
    for &(cy, cx, [a, b, c, d]) in &cells {
        let mut wall = |from: u32, to: u32| {
            triangles.push([from, to, to + front]);
            triangles.push([from, to + front, from + front]);
        };
        if cy == 0 || !active(cy - 1, cx) {
            wall(a, b);
        }
        if cy == gh - 1 || !active(cy + 1, cx) {
            wall(d, c);
        }
        if cx == 0 || !active(cy, cx - 1) {
            wall(c, a);
        }
        if cx == gw - 1 || !active(cy, cx + 1) {
            wall(b, d);
        }
    }
    positions.extend(behind);
    SheetMesh {
        positions,
        uvs: face_uvs.into_iter().chain(back_uvs).collect(),
        triangles,
    }
}

/// How far past the reference frame, `(u0, u1, v0, v1)` in its own frames, the other frames
/// see: where the corners and the middles of the sides of each land in it, at their depths.
fn shell_reach(cams: &[Camera], depths: &[Vec<f32>], w: usize, h: usize, at: usize) -> [f64; 4] {
    let aspect = w as f64 / h as f64;
    let (mut u0, mut u1, mut v0, mut v1) = (0.0f64, 1.0f64, 0.0f64, 1.0f64);
    if cams.len() <= 1 {
        return [u0, u1, v0, v1];
    }
    for (frame, (cam, depth)) in cams.iter().zip(depths).enumerate() {
        if frame == at {
            continue;
        }
        let d = |y: usize, x: usize| f64::from(depth[y * w + x]);
        let seen = [
            (0.0, 0.0, d(0, 0)),
            (1.0, 0.0, d(0, w - 1)),
            (0.0, 1.0, d(h - 1, 0)),
            (1.0, 1.0, d(h - 1, w - 1)),
            (0.5, 0.0, d(0, w / 2)),
            (0.5, 1.0, d(h - 1, w / 2)),
            (0.0, 0.5, d(h / 2, 0)),
            (1.0, 0.5, d(h / 2, w - 1)),
        ];
        for (u, v, ahead) in seen {
            let p = unproject_with_camera(cam, u, v, ahead, aspect);
            if let Some((ru, rv, _)) = project_with_camera(&cams[at], p, aspect) {
                u0 = u0.min(ru);
                u1 = u1.max(ru);
                v0 = v0.min(rv);
                v1 = v1.max(rv);
            }
        }
    }
    [
        u0.max(-SHELL_REACH),
        u1.min(1.0 + SHELL_REACH),
        v0.max(-SHELL_REACH),
        v1.min(1.0 + SHELL_REACH),
    ]
}

/// The mean of where a mask's pixels are in the world, at their depths; of about
/// [`CENTROID_SAMPLES`] of them, evenly taken. `None` for an empty mask.
fn middle_in_the_world(
    depth: &[f32],
    mask: &[bool],
    w: usize,
    h: usize,
    cam: &Camera,
) -> Option<[f64; 3]> {
    let aspect = w as f64 / h as f64;
    let at: Vec<usize> = (0..w * h).filter(|i| mask[*i]).collect();
    if at.is_empty() {
        return None;
    }
    let step = (at.len() / CENTROID_SAMPLES).max(1);
    let focal = cam.focal.max(1e-9);
    let mut sum = [0.0f64; 3];
    let mut count = 0usize;
    for &i in at.iter().step_by(step) {
        let (x, y) = (i % w, i / w);
        let rx = (((x as f64 + 0.5) / w as f64 - 0.5) * aspect) / focal;
        let ry = ((y as f64 + 0.5) / h as f64 - 0.5) / focal;
        let d = f64::from(depth[i]);
        for (k, slot) in sum.iter_mut().enumerate() {
            *slot += cam.eye[k] + d * (cam.forward[k] + rx * cam.right[k] + ry * cam.down[k]);
        }
        count += 1;
    }
    Some(sum.map(|s| s / count as f64))
}

/// Whether a mask reaches the edge of its frame, so that the frame may show only part of it.
fn runs_off(mask: &[bool], w: usize, h: usize) -> bool {
    (0..w).any(|x| mask[x] || mask[(h - 1) * w + x])
        || (0..h).any(|y| mask[y * w] || mask[y * w + w - 1])
}

/// The frame whose mask shows the most of a layer: one that does not run off the frame's
/// edge before one that does, then the largest, then `preferred`. `None` when no frame
/// shows any of it.
fn fullest_frame(masks: &[Vec<bool>], w: usize, h: usize, preferred: usize) -> Option<usize> {
    let mut best: Option<(usize, (bool, usize, bool))> = None;
    for (index, mask) in masks.iter().enumerate() {
        let area = mask.iter().filter(|m| **m).count();
        if area == 0 {
            continue;
        }
        let key = (!runs_off(mask, w, h), area, index == preferred);
        if best.is_none_or(|(_, held)| key > held) {
            best = Some((index, key));
        }
    }
    best.map(|(index, _)| index)
}

/// A layer's middle in each frame, with the frames that cut it off at the frame's edge put
/// right. The middle of the part still in the frame is not the middle of the thing, so where
/// two frames or more show all of it, its middle in a frame that does not is carried on in a
/// straight line from the two such frames nearest in time.
fn whole_middles(
    middles: &[Option<[f64; 3]>],
    masks: &[Vec<bool>],
    w: usize,
    h: usize,
    times: &[f64],
) -> Vec<Option<[f64; 3]>> {
    let area = |index: usize| masks[index].iter().filter(|m| **m).count() as f64;
    let whole: Vec<usize> = (0..middles.len())
        .filter(|&index| middles[index].is_some() && !runs_off(&masks[index], w, h))
        .collect();
    if whole.len() < 2 {
        return middles.to_vec();
    }
    // Cut off, not merely touching the edge: it shows a good deal less than the whole frames do.
    let usual = median(whole.iter().map(|&index| area(index)).collect());
    let mut out = middles.to_vec();
    for index in 0..middles.len() {
        if whole.contains(&index) || middles[index].is_none() || area(index) > CUT_OFF_BELOW * usual
        {
            continue;
        }
        let mut nearest = whole.clone();
        nearest.sort_by(|p, q| {
            (times[*p] - times[index])
                .abs()
                .total_cmp(&(times[*q] - times[index]).abs())
        });
        let (a, b) = (nearest[0], nearest[1]);
        let span = times[b] - times[a];
        if span.abs() < 1e-9 {
            continue;
        }
        let along = (times[index] - times[a]) / span;
        if let (Some(from), Some(to)) = (middles[a], middles[b]) {
            out[index] = Some(std::array::from_fn(|k| from[k] + along * (to[k] - from[k])));
        }
    }
    out
}

/// A mask shrunk by `radius` pixels, the picture's edge counting as more of what is at it.
fn shrunk(mask: &[bool], w: usize, h: usize, radius: usize) -> Vec<bool> {
    let mut now = mask.to_vec();
    for _ in 0..radius {
        let mut next = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                next[y * w + x] = (y.saturating_sub(1)..=(y + 1).min(h - 1)).all(|ny| {
                    (x.saturating_sub(1)..=(x + 1).min(w - 1)).all(|nx| now[ny * w + nx])
                });
            }
        }
        now = next;
    }
    now
}

const IDENTITY: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

fn moved(t: [f64; 3]) -> RigidFramePose {
    RigidFramePose { r: IDENTITY, t }
}

fn turn(r: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| r[i][0] * v[0] + r[i][1] * v[1] + r[i][2] * v[2])
}

/// `a` after `b`.
fn composed(a: &RigidFramePose, b: &RigidFramePose) -> RigidFramePose {
    let turned = turn(&a.r, b.t);
    RigidFramePose {
        r: std::array::from_fn(|i| {
            std::array::from_fn(|j| (0..3).map(|k| a.r[i][k] * b.r[k][j]).sum())
        }),
        t: std::array::from_fn(|k| a.t[k] + turned[k]),
    }
}

fn inverse(p: &RigidFramePose) -> RigidFramePose {
    let back: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| p.r[j][i]));
    RigidFramePose {
        t: turn(&back, p.t.map(|v| -v)),
        r: back,
    }
}

fn stays(p: &RigidFramePose, within: f64) -> bool {
    p.t.iter().all(|v| v.abs() <= within)
        && (0..3).all(|i| (0..3).all(|j| (p.r[i][j] - IDENTITY[i][j]).abs() <= within))
}

fn read_exact(path: &Path, bytes: usize, what: &str) -> Result<Vec<u8>> {
    let raw = std::fs::read(path)
        .map_err(|e| EngineError::msg(format!("reading {what} {}: {e}", path.display())))?;
    if raw.len() != bytes {
        return Err(EngineError::msg(format!(
            "{what} {} is {} bytes, not the {bytes} its frame has",
            path.display(),
            raw.len()
        )));
    }
    Ok(raw)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)
        .map_err(|e| EngineError::msg(format!("writing {}: {e}", path.display())))
}

/// One object on its way to the bake.
struct Prepared {
    id: String,
    mesh: SheetMesh,
    masks: Vec<Option<Vec<u8>>>,
    poses: Option<Vec<RigidFramePose>>,
    track: Vec<TrackKey>,
    layer: bool,
}

/// Build a world from `spec`: the background's shell and each layer's body as meshes, each
/// layer's track, and every atlas baked from the frames. Paths in `spec` are from `base_dir`.
pub fn run_world_build_spec(spec: &WorldBuildSpec, base_dir: &Path) -> Result<WorldBuildReport> {
    let from = |p: &Path| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    let base_dir = &std::path::absolute(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    for grid in [spec.bg_grid, spec.fg_grid] {
        if grid.iter().any(|cells| *cells > MOST_CELLS) {
            return Err(EngineError::msg(format!(
                "a grid of {} by {} cells is more than {MOST_CELLS} a side",
                grid[0], grid[1]
            )));
        }
    }
    for (index, layer) in spec.layers.iter().enumerate() {
        let taken = spec.layers[..index]
            .iter()
            .any(|other| other.id == layer.id);
        if layer.id.is_empty() || layer.id == SHELL || taken {
            return Err(EngineError::msg(format!(
                "layer {index} is named `{}`: a layer has a name of its own, and not `{SHELL}`",
                layer.id
            )));
        }
    }
    if !(spec.default_depth as f32).is_finite() {
        return Err(EngineError::msg("`default_depth` is not a depth"));
    }
    let frames = spec.observations.len();
    let Some(first) = spec.observations.first() else {
        return Err(EngineError::msg("a world is built from at least one frame"));
    };
    let (w, h) = (first.width as usize, first.height as usize);
    if w == 0 || h == 0 {
        return Err(EngineError::msg("a frame has no pixels"));
    }
    let pixels = w
        .checked_mul(h)
        .filter(|n| n.checked_mul(8).is_some())
        .ok_or_else(|| EngineError::msg("a frame is too large"))?;
    // What comes at a size of its own, in pixels, if it has any and not too many.
    let sized = |size: [u32; 2], what: &str| -> Result<(usize, usize)> {
        let (sw, sh) = (size[0] as usize, size[1] as usize);
        sw.checked_mul(sh)
            .filter(|n| *n > 0 && n.checked_mul(8).is_some())
            .map(|_| (sw, sh))
            .ok_or_else(|| EngineError::msg(format!("a {what} has no pixels, or too many")))
    };
    // A frame of another size than the world's, at the world's.
    let mut resized_frames: Vec<Option<Vec<u8>>> = Vec::with_capacity(frames);
    for o in &spec.observations {
        let own = sized([o.width, o.height], "frame")?;
        resized_frames.push(if own == (w, h) {
            None
        } else {
            let rgb = read_exact(&from(&o.rgb_path), own.0 * own.1 * 3, "frame")?;
            Some(resized_bytes_by(&rgb, own, (w, h), 3, Between::Lanczos))
        });
    }
    for (name, value) in [
        ("default_depth", spec.default_depth),
        ("fg_relief", spec.fg_relief),
    ] {
        if !value.is_finite() {
            return Err(EngineError::msg(format!("`{name}` is not a number")));
        }
    }
    let measured = spec
        .observations
        .iter()
        .filter(|o| o.depth_f32_path.is_some())
        .count();
    if measured != 0 && measured != frames {
        return Err(EngineError::msg(
            "either every frame has a depth or none has",
        ));
    }
    let aspect = w as f64 / h as f64;
    let cams: Vec<Camera> = spec
        .observations
        .iter()
        .map(|o| o.camera.to_kerf_camera(aspect))
        .collect();
    let times: Vec<f64> = spec.observations.iter().map(|o| o.at).collect();

    // Depths: what was measured, with what is not a depth made the middle one; or one plane.
    let mut depths: Vec<Vec<f32>> = Vec::with_capacity(frames);
    for o in &spec.observations {
        let Some(path) = &o.depth_f32_path else {
            depths.push(vec![spec.default_depth as f32; pixels]);
            continue;
        };
        let own = match o.depth_size {
            Some(size) => sized(size, "depth")?,
            None => (w, h),
        };
        let raw = read_exact(&from(path), own.0 * own.1 * 4, "depth")?;
        let depth: Vec<f32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let mut depth = resampled(&depth, own.0, own.1, w, h);
        let good = |d: f32| d.is_finite() && d > 1e-3;
        let mut known: Vec<f32> = depth.iter().copied().filter(|d| good(*d)).collect();
        let fill = if known.is_empty() {
            spec.default_depth as f32
        } else {
            known.sort_by(f32::total_cmp);
            let n = known.len();
            if n % 2 == 1 {
                known[n / 2]
            } else {
                0.5 * (known[n / 2 - 1] + known[n / 2])
            }
        };
        for d in &mut depth {
            if !good(*d) {
                *d = fill;
            }
        }
        depths.push(depth);
    }

    let mut layers: Vec<Vec<Vec<bool>>> = Vec::with_capacity(spec.layers.len());
    for layer in &spec.layers {
        if layer.mask_paths.len() != frames {
            return Err(EngineError::msg(format!(
                "layer `{}` has {} masks for {frames} frames",
                layer.id,
                layer.mask_paths.len()
            )));
        }
        if let Some(poses) = &layer.poses
            && poses.len() != frames
        {
            return Err(EngineError::msg(format!(
                "layer `{}` has {} poses for {frames} frames",
                layer.id,
                poses.len()
            )));
        }
        if let Some(sizes) = &layer.mask_sizes
            && sizes.len() != frames
        {
            return Err(EngineError::msg(format!(
                "layer `{}` has {} mask sizes for {frames} frames",
                layer.id,
                sizes.len()
            )));
        }
        let mut masks = Vec::with_capacity(frames);
        for (frame, path) in layer.mask_paths.iter().enumerate() {
            let own = match &layer.mask_sizes {
                Some(sizes) => sized(sizes[frame], "mask")?,
                None => (w, h),
            };
            let raw = read_exact(&from(path), own.0 * own.1, "mask")?;
            masks.push(if own == (w, h) {
                raw.iter().map(|b| *b != 0).collect::<Vec<bool>>()
            } else {
                let cover: Vec<f32> = raw.iter().map(|b| f32::from(u8::from(*b != 0))).collect();
                resampled(&cover, own.0, own.1, w, h)
                    .iter()
                    .map(|c| *c >= MASK_COVERS)
                    .collect()
            });
        }
        layers.push(masks);
    }
    let at = spec.ref_frame.min(frames - 1);
    let covered: Vec<Vec<bool>> = (0..frames)
        .map(|frame| {
            (0..pixels)
                .map(|i| layers.iter().any(|masks| masks[frame][i]))
                .collect()
        })
        .collect();
    let any = |mask: &[bool]| mask.iter().any(|m| *m);

    // The background: its depth behind the layers filled from around them, so that a layer
    // which moves away leaves a surface behind and not a cliff.
    let shell_depth = if any(&covered[at]) {
        let open: Vec<bool> = covered[at].iter().map(|c| !c).collect();
        fill_depth(&depths[at], &open, w, h, SHELL_FILL_SWEEPS)
    } else {
        depths[at].clone()
    };
    let reach = shell_reach(&cams, &depths, w, h, at);
    let shell = sheet_mesh(
        &shell_depth,
        w,
        h,
        &cams[at],
        aspect,
        spec.bg_grid,
        Cut::Whole(reach),
    );
    let shell_masks: Vec<Option<Vec<u8>>> = covered
        .iter()
        .map(|c| {
            any(c).then(|| {
                let open: Vec<bool> = c.iter().map(|c| !c).collect();
                shrunk(&open, w, h, FRINGE)
                    .iter()
                    .map(|m| if *m { 255 } else { 0 })
                    .collect()
            })
        })
        .collect();
    let mut prepared = vec![Prepared {
        id: SHELL.to_owned(),
        mesh: shell,
        masks: shell_masks,
        poses: None,
        track: Vec::new(),
        layer: false,
    }];

    // With no depth measured, the background and what moves in front of it would lie on one
    // plane, and a layer's back behind the background that it hides. A layer is in front of
    // what it covers: it is brought toward each frame's camera along that camera's own rays,
    // which leaves every pixel of it where the frame has it. By the usual share, or by as
    // much as clears the layer's own back if that is more.
    let nearer: Option<Vec<Vec<f32>>> = (measured == 0).then(|| {
        depths
            .iter()
            .map(|depth| {
                let mean = depth.iter().map(|d| f64::from(*d)).sum::<f64>() / pixels as f64;
                let share = NEARER_THAN_BEHIND
                    .min((1.0 - 1.5 * spec.fg_relief / mean.max(1e-6)).max(0.5))
                    as f32;
                depth.iter().map(|d| d * share).collect()
            })
            .collect()
    });
    for (layer, masks) in spec.layers.iter().zip(&layers) {
        // The layer's shape is taken from the frame that shows the most of it.
        let Some(shown) = fullest_frame(masks, w, h, at) else {
            continue;
        };
        // A layer the caller gave poses for is where those poses put it.
        let its_depths = match (&layer.poses, &nearer) {
            (None, Some(nearer)) => nearer,
            _ => &depths,
        };
        let mesh = sheet_mesh(
            &its_depths[shown],
            w,
            h,
            &cams[shown],
            aspect,
            spec.fg_grid,
            Cut::Masked {
                mask: &masks[shown],
                back: Some(spec.fg_relief),
            },
        );
        if mesh.triangles.is_empty() {
            continue;
        }
        let bound = |pick: fn(f64, f64) -> f64, from: f64| -> [f64; 3] {
            std::array::from_fn(|k| mesh.positions.iter().map(|p| p[k]).fold(from, pick))
        };
        let (lo, hi) = (
            bound(f64::min, f64::INFINITY),
            bound(f64::max, f64::NEG_INFINITY),
        );
        let mid: [f64; 3] = std::array::from_fn(|k| 0.5 * (lo[k] + hi[k]));
        let (relative, mut track): (Vec<RigidFramePose>, Vec<TrackKey>);
        if let Some(poses) = &layer.poses {
            let back = inverse(&poses[shown]);
            relative = poses.iter().map(|p| composed(p, &back)).collect();
            track = relative
                .iter()
                .zip(&times)
                .map(|(pose, time)| TrackKey {
                    at: *time,
                    pose: RigidFramePose {
                        r: pose.r,
                        t: pose.transform_point(mid),
                    },
                })
                .collect();
        } else {
            // Where the layer's middle goes from frame to frame is how it moves.
            let middle = |frame: usize| {
                middle_in_the_world(&its_depths[frame], &masks[frame], w, h, &cams[frame])
            };
            let home = middle(shown).unwrap_or(mid);
            let middles: Vec<Option<[f64; 3]>> = (0..frames).map(middle).collect();
            let middles = whole_middles(&middles, masks, w, h, &times);
            relative = middles
                .iter()
                .map(|m| moved(m.map_or([0.0; 3], |m| std::array::from_fn(|k| m[k] - home[k]))))
                .collect();
            track = relative
                .iter()
                .zip(&times)
                .map(|(pose, time)| TrackKey {
                    at: *time,
                    pose: moved(std::array::from_fn(|k| mid[k] + pose.t[k])),
                })
                .collect();
        }
        // A layer that stays has one key.
        if track.len() > 1 {
            let back = inverse(&track[0].pose);
            if track[1..]
                .iter()
                .all(|key| stays(&composed(&back, &key.pose), 1e-5))
            {
                track.truncate(1);
            }
        }
        prepared.push(Prepared {
            id: layer.id.clone(),
            mesh,
            masks: masks
                .iter()
                .map(|mask| Some(mask.iter().map(|m| if *m { 255 } else { 0 }).collect()))
                .collect(),
            poses: Some(relative),
            track,
            layer: true,
        });
    }

    let out_dir = from(&spec.out_dir);
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| EngineError::msg(format!("creating {}: {e}", out_dir.display())))?;
    let file = |index: usize, name: &str| out_dir.join(format!("obj_{index}_{name}"));
    let mut objects = Vec::with_capacity(prepared.len());
    for (index, object) in prepared.iter().enumerate() {
        let flat = |bytes: Vec<u8>, name: &str| -> Result<PathBuf> {
            let path = file(index, name);
            write(&path, &bytes)?;
            Ok(path)
        };
        let mesh = &object.mesh;
        let positions = flat(
            mesh.positions
                .iter()
                .flatten()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            "pos.f64",
        )?;
        let uvs = flat(
            mesh.uvs
                .iter()
                .flatten()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            "uv.f32",
        )?;
        let triangles = flat(
            mesh.triangles
                .iter()
                .flatten()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            "tri.u32",
        )?;
        let caged = object.layer && spec.k_handles > 0;
        let moves = object
            .poses
            .as_ref()
            .is_some_and(|poses| poses.iter().any(|p| !stays(p, 1e-7)));
        objects.push((
            WorldBakeObjectSpec {
                id: Some(object.id.clone()),
                positions: Some(mesh.positions.clone()),
                positions_f64_path: None,
                uvs: Some(mesh.uvs.clone()),
                uvs_f32_path: None,
                triangles: Some(mesh.triangles.clone()),
                triangles_u32_path: None,
                valid_masks: object
                    .masks
                    .iter()
                    .any(Option::is_some)
                    .then(|| object.masks.clone()),
                valid_mask_paths: None,
                object_poses: moves.then(|| {
                    object
                        .poses
                        .iter()
                        .flatten()
                        .map(|p| (!stays(p, 1e-7)).then_some(*p))
                        .collect()
                }),
                deformed_positions_f64_paths: None,
                atlas_width: spec.atlas[0],
                atlas_height: spec.atlas[1],
                out_atlas_rgb_path: Some(file(index, "atlas.rgb")),
                out_specular_rgb_path: Some(file(index, "specular.rgb")),
                config: Default::default(),
                k_handles: caged.then_some(spec.k_handles),
                explicit_anchors: None,
                out_cage_joints_path: caged.then(|| file(index, "joints.u16")),
                out_cage_weights_path: caged.then(|| file(index, "weights.f32")),
                estimate_lighting: !object.layer,
            },
            (positions, uvs, triangles),
        ));
    }
    let batch = WorldBakeBatchSpec {
        observations: spec
            .observations
            .iter()
            .zip(resized_frames)
            .map(|(o, resized)| ObservationSpec {
                width: first.width,
                height: first.height,
                rgb_path: resized.is_none().then(|| from(&o.rgb_path)),
                rgb_u8: resized,
                camera: o.camera,
                object_pose: None,
                valid_mask: None,
                valid_mask_path: None,
                deformed_positions_f64_path: None,
            })
            .collect(),
        objects: objects.iter().map(|(object, _)| object.clone()).collect(),
    };
    let baked = run_world_bake_batch_spec(&batch, base_dir)?;
    Ok(WorldBuildReport {
        objects: baked
            .objects
            .into_iter()
            .zip(objects)
            .zip(prepared)
            .map(
                |((bake, (asked, (positions, uvs, triangles))), object)| BuiltObject {
                    positions_f64_path: positions,
                    uvs_f32_path: uvs,
                    triangles_u32_path: triangles,
                    cage_joints_path: asked.out_cage_joints_path,
                    cage_weights_path: asked.out_cage_weights_path,
                    track: object.track,
                    bake,
                },
            )
            .collect(),
    })
}
