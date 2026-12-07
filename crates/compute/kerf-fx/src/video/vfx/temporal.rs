//! Effects that look at other frames: Posterize Time, Echo, Auto Reframe and Warp Stabilizer.
//!
//! Warp Stabilizer is a 2-D (similarity / translation) stabilizer: on first use it analyses the
//! clip — every frame decoded small, Shi–Tomasi features tracked frame to frame with pyramidal
//! Lucas–Kanade and a RANSAC similarity fit (the mask tracker in [`crate::video::track`]) — and caches
//! the per-frame steps in memory with deterministic keys binding clip identity, analysis window,
//! and parameters. Rendering solves a Grundmann–Kwatra–Essa (CVPR 2011) convex L1 optimal camera
//! path via Charbonnier-IRLS + ADMM box constraints (`|P_t - C_t| <= m_crop`) using an `O(T)`
//! banded heptadiagonal Cholesky solver (or holds fixed for No Motion), then warps each frame on
//! GPU or CPU with exact border handling (`crop` / `auto-scale` / `synthesize_edges`).

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ThreadId};

use crate::video::project::{EffectInstance, TrackMethod};
use rayon::prelude::*;

use super::*;
use crate::video::track::{track_step, Gray, Prepared};

fn hash_u64<T: Hash>(value: &T) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

/// Resolved per-frame geometric warp for GPU or CPU execution of `transform.autoreframe` and
/// `distort.warpstabilizer`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TemporalWarp {
    /// Forward affine mapping source pixels -> output pixels.
    pub affine: Affine,
    /// Framing mode: `0` = transparent borders (Stabilize Only / Auto Reframe),
    /// `1` = hard crop to `crop_px` (Stabilize, Crop),
    /// `2` = auto-scaled full coverage (Stabilize, Crop, Auto-scale),
    /// `3` = synthesize uncovered border pixels from clamped source (Synthesize Edges).
    pub framing: u32,
    /// Inclusive-exclusive crop box `[x0, y0, x1, y1]` in layer pixels (used when `framing == 1`).
    pub crop_px: [f32; 4],
}

impl TemporalWarp {
    pub fn identity(w: usize, h: usize) -> Self {
        Self {
            affine: Affine::IDENTITY,
            framing: 0,
            crop_px: [0.0, 0.0, w as f32, h as f32],
        }
    }

    pub fn is_identity(&self, w: usize, h: usize) -> bool {
        let m = &self.affine;
        let id_m = (m.a - 1.0).abs() < 1e-9
            && m.b.abs() < 1e-9
            && m.c.abs() < 1e-9
            && (m.d - 1.0).abs() < 1e-9
            && m.e.abs() < 1e-6
            && m.f.abs() < 1e-6;
        if !id_m {
            return false;
        }
        if self.framing == 1 {
            self.crop_px[0] <= 1e-5
                && self.crop_px[1] <= 1e-5
                && self.crop_px[2] >= w as f32 - 1e-5
                && self.crop_px[3] >= h as f32 - 1e-5
        } else {
            true
        }
    }
}

// ------------------------------------------------------------------ L1 Optimal Camera Path

/// Weights and solver settings for Grundmann–Kwatra–Essa (CVPR 2011) L1 optimal camera path
/// optimization:
/// `min_P Σ (w1 ψ(D^1 P) + w2 ψ(D^2 P) + w3 ψ(D^3 P)) + λ ||P - C||_2^2`
/// subject to `lo_t <= P_t <= hi_t`, where `ψ(r) = sqrt(r^2 + eps^2)` is the Charbonnier L1 proxy.
#[derive(Clone, Copy, Debug)]
pub struct L1PathWeights {
    pub w1: f64,
    pub w2: f64,
    pub w3: f64,
    pub lambda: f64,
    pub eps: f64,
    pub iters: usize,
}

impl Default for L1PathWeights {
    fn default() -> Self {
        Self {
            w1: 1.0,
            w2: 2.0,
            w3: 3.0,
            lambda: 1.0,
            eps: 1e-4,
            iters: 18,
        }
    }
}

/// Exact `O(T)` banded Cholesky (`A = L L^T`) solver for a symmetric positive-definite
/// heptadiagonal matrix (half-bandwidth `B = 3`), where `upper[i][d]` stores `A_{i, i + d}`
/// for `d ∈ 0..=3`. Solves `A x = rhs` in place (`rhs` becomes `x`).
pub fn solve_banded_spd_b3(upper: &[[f64; 4]], rhs: &mut [f64]) {
    let n = upper.len();
    debug_assert_eq!(rhs.len(), n);
    if n == 0 {
        return;
    }
    // Lower Cholesky factor `l[i][d]` stores `L_{i, i - d}` for `d ∈ 0..=3`.
    let mut l = vec![[0.0f64; 4]; n];
    for i in 0..n {
        let j_start = i.saturating_sub(3);
        for j in j_start..=i {
            let mut sum = upper[j][i - j];
            for k in j_start..j {
                sum -= l[i][i - k] * l[j][j - k];
            }
            if i == j {
                l[i][0] = sum.max(1e-18).sqrt();
            } else {
                l[i][i - j] = sum / l[j][0];
            }
        }
    }
    // Forward substitution: `L y = rhs`.
    for i in 0..n {
        let mut sum = rhs[i];
        let k_start = i.saturating_sub(3);
        for k in k_start..i {
            sum -= l[i][i - k] * rhs[k];
        }
        rhs[i] = sum / l[i][0];
    }
    // Backward substitution: `L^T x = y`.
    for i in (0..n).rev() {
        let mut sum = rhs[i];
        let k_end = (i + 3).min(n - 1);
        for k in (i + 1)..=k_end {
            sum -= l[k][k - i] * rhs[k];
        }
        rhs[i] = sum / l[i][0];
    }
}

/// Add `weight * stencil * stencil^T` into the symmetric upper band `upper[i][d] = A_{i, i+d}`
/// starting at row/col `base`.
#[inline]
fn add_stencil_b3<const K: usize>(
    upper: &mut [[f64; 4]],
    base: usize,
    stencil: [f64; K],
    weight: f64,
) {
    for i in 0..K {
        let wi = weight * stencil[i];
        for j in i..K {
            upper[base + i][j - i] += wi * stencil[j];
        }
    }
}

/// Solve the 1-D convex Grundmann–Kwatra–Essa L1 optimal camera path using Charbonnier-smoothed
/// IRLS coupled with ADMM box projection (`bounds = Some(&[(lo_t, hi_t)])`) and an exact `O(T)`
/// banded heptadiagonal Cholesky solver.
///
/// Invariant: when `bounds` is `Some(b)` with `b[t].0 <= b[t].1`, every output element satisfies
/// `b[t].0 <= out[t] <= b[t].1` strictly.
pub fn l1_optimal_path_1d(
    raw: &[f64],
    bounds: Option<&[(f64, f64)]>,
    weights: L1PathWeights,
) -> Vec<f64> {
    let n = raw.len();
    if n == 0 {
        return Vec::new();
    }
    let clamp_to_bounds = |v: f64, t: usize| -> f64 {
        if let Some(b) = bounds {
            let (lo, hi) = b[t];
            if lo <= hi {
                return v.clamp(lo, hi);
            }
        }
        v
    };
    if n == 1 {
        return vec![clamp_to_bounds(raw[0], 0)];
    }

    let eps2 = (weights.eps.max(1e-8)).powi(2);
    let lam2 = 2.0 * weights.lambda.max(1e-9);
    let rho = if bounds.is_some() {
        (lam2 * 4.0).max(1.0)
    } else {
        0.0
    };

    let mut p: Vec<f64> = (0..n).map(|t| clamp_to_bounds(raw[t], t)).collect();
    let mut z = p.clone();
    let mut u = vec![0.0f64; n];
    let mut upper = vec![[0.0f64; 4]; n];
    let mut rhs = vec![0.0f64; n];

    let iters = weights.iters.max(1);
    for _ in 0..iters {
        for t in 0..n {
            upper[t] = [lam2 + rho, 0.0, 0.0, 0.0];
            rhs[t] = lam2 * raw[t] + rho * (z[t] - u[t]);
        }

        // D^1: P_{t+1} - P_t (constant segments / static tripod lock)
        if weights.w1 > 0.0 {
            for t in 0..n.saturating_sub(1) {
                let r = p[t + 1] - p[t];
                let w = weights.w1 / (r * r + eps2).sqrt();
                add_stencil_b3(&mut upper, t, [-1.0, 1.0], w);
            }
        }
        // D^2: P_{t+2} - 2 P_{t+1} + P_t (constant-velocity pans)
        if weights.w2 > 0.0 {
            for t in 0..n.saturating_sub(2) {
                let r = p[t + 2] - 2.0 * p[t + 1] + p[t];
                let w = weights.w2 / (r * r + eps2).sqrt();
                add_stencil_b3(&mut upper, t, [1.0, -2.0, 1.0], w);
            }
        }
        // D^3: P_{t+3} - 3 P_{t+2} + 3 P_{t+1} - P_t (smooth parabolic ease-in/out)
        if weights.w3 > 0.0 {
            for t in 0..n.saturating_sub(3) {
                let r = p[t + 3] - 3.0 * p[t + 2] + 3.0 * p[t + 1] - p[t];
                let w = weights.w3 / (r * r + eps2).sqrt();
                add_stencil_b3(&mut upper, t, [-1.0, 3.0, -3.0, 1.0], w);
            }
        }

        solve_banded_spd_b3(&upper, &mut rhs);
        p.copy_from_slice(&rhs);

        if bounds.is_some() {
            for t in 0..n {
                z[t] = clamp_to_bounds(p[t] + u[t], t);
                u[t] += p[t] - z[t];
            }
        } else {
            z.copy_from_slice(&p);
        }
    }

    z
}

/// Posterize Time: the clip shows a new frame only at the effect's frame rate.
pub fn posterize_time(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let Some(env) = cx.env else { return };
    let rate = fv(e, "rate", cx).max(0.01) as f64;
    let t = cx.seconds;
    let q = (t * rate + 1e-6).floor() / rate;
    let dt = q - t;
    if dt.abs() < 1e-6 {
        return;
    }
    if let Some(f) = env.frame(dt, e) {
        *img = f;
    }
}

fn gray_of(img: &Image) -> Gray {
    let px = img
        .px
        .par_chunks(4)
        .map(|p| kerf_color::linear_to_srgb(luma([p[0], p[1], p[2]]).clamp(0.0, 1.0)))
        .collect();
    Gray::new(img.w, img.h, px)
}

/// Saliency centroid (0..1 of the frame): gradient energy weighted, mildly centre-biased.
pub(crate) fn saliency_centroid(img: &Image) -> (f32, f32) {
    let g = gray_of(img);
    let (w, h) = (g.w, g.h);
    let (mut sx, mut sy, mut sw) = (0.0f64, 0.0f64, 0.0f64);
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let gx = g.px[y * w + x + 1] - g.px[y * w + x - 1];
            let gy = g.px[(y + 1) * w + x] - g.px[(y - 1) * w + x];
            let (u, v) = (x as f32 / w as f32 - 0.5, y as f32 / h as f32 - 0.5);
            let bias = 1.0 - (u * u + v * v) * 0.8;
            let e = ((gx * gx + gy * gy) * bias.max(0.1)) as f64;
            let e = e * e;
            sx += e * x as f64;
            sy += e * y as f64;
            sw += e;
        }
    }
    if sw <= 1e-12 {
        return (0.5, 0.5);
    }
    (
        ((sx / sw + 0.5) / w as f64) as f32,
        ((sy / sw + 0.5) / h as f64) as f32,
    )
}

type CentroidCache = Mutex<HashMap<(u64, i64), (f32, f32)>>;
fn centroid_cache() -> &'static CentroidCache {
    static C: OnceLock<CentroidCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

#[derive(Clone, Debug)]
struct ReframeTrajectory {
    step_sec: f64,
    xs: Vec<f64>,
    ys: Vec<f64>,
}

type ReframeTrajectoryCache = Mutex<HashMap<u64, Arc<ReframeTrajectory>>>;
fn reframe_trajectory_cache() -> &'static ReframeTrajectoryCache {
    static C: OnceLock<ReframeTrajectoryCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Deterministic cache key for an Auto Reframe L1 trajectory binding clip identity,
/// parameters (`aspect`, `preset`, `zoom`), and analysis window (`fps`, clip frames, sizes).
pub fn auto_reframe_cache_key(
    clip_key: u64,
    aspect: usize,
    preset: usize,
    zoom: f64,
    fps: f64,
    clip_frames: usize,
    sizes: ((u32, u32), (u32, u32)),
) -> u64 {
    hash_u64(&(
        0x5245_4652_414Du64,
        clip_key,
        aspect,
        preset,
        zoom.to_bits(),
        fps.to_bits(),
        clip_frames,
        sizes,
    ))
}

fn auto_reframe_trajectory(
    env: &dyn FxEnv,
    now: f64,
    aspect: usize,
    preset: usize,
    zoom: f64,
    bounds_uv: ((f64, f64), (f64, f64)),
) -> Arc<ReframeTrajectory> {
    let fps = env.frame_rate().max(1.0);
    let clip_secs = env.clip_seconds().max(0.0);
    let clip_frames = ((clip_secs * fps).round() as usize).clamp(1, 20_000);
    let src_size = env.source_size();
    let seq_size = env.sequence_size();
    let key = auto_reframe_cache_key(
        env.clip_key(),
        aspect,
        preset,
        zoom,
        fps,
        clip_frames,
        (src_size, seq_size),
    );
    if let Some(hit) = reframe_trajectory_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned()
    {
        return hit;
    }

    let base_step = [0.25, 0.125, 0.05][preset.min(2)];
    let max_samples = 480usize;
    let step_sec = (clip_secs / max_samples as f64).max(base_step);
    let sample_count = ((clip_secs / step_sec).ceil() as usize + 1).clamp(1, max_samples + 1);
    let scale = (160.0 / src_size.0.max(1) as f32).min(1.0);
    let clip_key = env.clip_key();
    let centroid_bucket = hash_u64(&(clip_key, src_size, fps.to_bits()));

    let samples: Vec<(f64, f64)> = (0..sample_count)
        .into_par_iter()
        .map(|i| {
            let t = (i as f64 * step_sec).min(clip_secs);
            let id = (t * fps).round() as i64;
            let cached = centroid_cache()
                .lock()
                .ok()
                .and_then(|c| c.get(&(centroid_bucket, id)).copied());
            let c = cached.or_else(|| {
                let f = env.source_frame(id as f64 / fps - now, scale)?;
                let c = saliency_centroid(&f);
                if let Ok(mut m) = centroid_cache().lock() {
                    if m.len() > 100_000 {
                        m.clear();
                    }
                    m.insert((centroid_bucket, id), c);
                }
                Some(c)
            });
            c.map_or((0.5, 0.5), |(u, v)| (f64::from(u), f64::from(v)))
        })
        .collect();

    let raw_x: Vec<f64> = samples.iter().map(|s| s.0).collect();
    let raw_y: Vec<f64> = samples.iter().map(|s| s.1).collect();
    let bx = vec![bounds_uv.0; raw_x.len()];
    let by = vec![bounds_uv.1; raw_y.len()];
    // Motion preset controls L1 camera rigidity: Slower = strong tripod/pan lock, Faster = responsive.
    let strength = [1.8, 0.9, 0.3][preset.min(2)];
    let weights = L1PathWeights {
        w1: 0.6 * strength,
        w2: 1.2 * strength,
        w3: 2.0 * strength,
        lambda: 1.0,
        eps: 1e-4,
        iters: 16,
    };
    let xs = l1_optimal_path_1d(&raw_x, Some(&bx), weights);
    let ys = l1_optimal_path_1d(&raw_y, Some(&by), weights);
    let traj = Arc::new(ReframeTrajectory { step_sec, xs, ys });
    if let Ok(mut cache) = reframe_trajectory_cache().lock() {
        if cache.len() > 128 {
            cache.clear();
        }
        cache.insert(key, traj.clone());
    }
    traj
}

/// Resolve the per-frame geometric warp for Auto Reframe (`transform.autoreframe`), shared
/// identically between the GPU and CPU execution paths.
pub fn auto_reframe_plan(
    (w, h): (usize, usize),
    e: &EffectInstance,
    cx: &FxCtx,
    fallback_subject: Option<(f64, f64)>,
) -> Option<TemporalWarp> {
    let (lw, lh) = (w as f64, h as f64);
    let aspect = chv(e, "aspect");
    let target = match (aspect, cx.env) {
        (0, Some(env)) => {
            let (sw, sh) = env.sequence_size();
            let (src_w, _) = env.source_size();
            let k = lw / src_w.max(1) as f64;
            (sw as f64 * k, sh as f64 * k)
        }
        (0, None) => return None,
        (a, _) => {
            let r = [16.0 / 9.0, 9.0 / 16.0, 1.0, 4.0 / 5.0, 16.0 / 9.0][a.min(4) as usize];
            if lw / lh > r {
                (lh * r, lh)
            } else {
                (lw, lw / r)
            }
        }
    };
    let zoom_user = (fv(e, "zoom", cx) as f64 / 100.0).max(1.0);
    let z = (target.0 / lw).max(target.1 / lh).max(1.0) * zoom_user;
    let (vw, vh) = (target.0.min(lw * z) / z, target.1.min(lh * z) / z);
    let lo_u = (vw / (2.0 * lw.max(1.0))).clamp(0.0, 0.5);
    let lo_v = (vh / (2.0 * lh.max(1.0))).clamp(0.0, 0.5);
    let preset = chv(e, "preset").min(2) as usize;
    let subject = match cx.env {
        Some(env) => {
            let traj = auto_reframe_trajectory(
                env,
                cx.seconds,
                aspect as usize,
                preset,
                zoom_user,
                ((lo_u, 1.0 - lo_u), (lo_v, 1.0 - lo_v)),
            );
            let pos = (cx.seconds.max(0.0) / traj.step_sec).clamp(0.0, (traj.xs.len() - 1) as f64);
            let i0 = pos.floor() as usize;
            let i1 = (i0 + 1).min(traj.xs.len() - 1);
            let frac = pos - i0 as f64;
            (
                traj.xs[i0] + (traj.xs[i1] - traj.xs[i0]) * frac,
                traj.ys[i0] + (traj.ys[i1] - traj.ys[i0]) * frac,
            )
        }
        None => fallback_subject.unwrap_or((0.5, 0.5)),
    };
    let off = offv(e, "offset", cx);
    let sx = (subject.0 * lw + off.x).clamp(vw / 2.0, lw - vw / 2.0);
    let sy = (subject.1 * lh + off.y).clamp(vh / 2.0, lh - vh / 2.0);
    let m = Affine::translate(lw / 2.0, lh / 2.0)
        .then_apply(&Affine::scale(z, z))
        .then_apply(&Affine::translate(-sx, -sy));
    Some(TemporalWarp {
        affine: m,
        framing: 0,
        crop_px: [0.0, 0.0, w as f32, h as f32],
    })
}

/// Auto Reframe: keeps the subject (tracked via an L1-optimal camera trajectory over saliency
/// centroids) in frame while zooming the clip to fill the sequence (or a chosen aspect).
pub fn auto_reframe(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let fallback = cx.env.is_none().then(|| {
        let (u, v) = saliency_centroid(&img.downsample2());
        (f64::from(u), f64::from(v))
    });
    let Some(plan) = auto_reframe_plan((img.w, img.h), e, cx, fallback) else {
        return;
    };
    if plan.is_identity(img.w, img.h) {
        return;
    }
    affine_warp(img, &plan.affine);
}

// ------------------------------------------------------------------ Warp Stabilizer

/// A clip's analysed camera motion: per-frame steps (frame k → k+1) in analysis pixels.
#[derive(Clone, Debug)]
pub struct StabilizerPath {
    pub w: usize,
    pub h: usize,
    pub steps: Vec<Affine>,
    pub fps: f64,
    pub analysis_key: u64,
}

/// How many frames an analysis decodes at a time. It tracks each chunk and drops its pyramids
/// before decoding the next, so a long clip holds a chunk of pyramids rather than all of them.
pub(super) const CHUNK: usize = 64;

/// A clip's analysis, shared by every caller that asks for it while it runs.
struct Flight {
    /// The thread running it, which may ask for the same clip again from inside its own
    /// analysis (while it waits for its frames, it runs other pool work), and must not wait
    /// on itself.
    analyst: ThreadId,
    path: OnceLock<Option<Arc<StabilizerPath>>>,
}

/// Forget `flight` as the analysis of `key`, unless another has already replaced it.
fn forget(key: u64, flight: &Arc<Flight>) {
    let mut c = path_cache().lock().unwrap_or_else(PoisonError::into_inner);
    if c.get(&key).is_some_and(|f| Arc::ptr_eq(f, flight)) {
        c.remove(&key);
    }
}

/// Forgets an analysis that panicked, so the next caller starts a new one rather than finding
/// it never finished.
struct Unwinding<'a>(u64, &'a Arc<Flight>);
impl Drop for Unwinding<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            forget(self.0, self.1);
        }
    }
}

type PathCache = Mutex<HashMap<u64, Arc<Flight>>>;
fn path_cache() -> &'static PathCache {
    static C: OnceLock<PathCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

type CorrectionsCache = Mutex<HashMap<u64, Arc<Vec<Affine>>>>;
fn corrections_cache() -> &'static CorrectionsCache {
    static C: OnceLock<CorrectionsCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Forget cached stabilizer analyses and trajectories (e.g. after media changed or in tests).
#[cfg(test)]
pub fn clear_stabilizer_cache() {
    if let Ok(mut c) = path_cache().lock() {
        c.retain(|_, f| f.path.get().is_none());
    }
    if let Ok(mut c) = corrections_cache().lock() {
        c.clear();
    }
    if let Ok(mut c) = reframe_trajectory_cache().lock() {
        c.clear();
    }
    if let Ok(mut c) = centroid_cache().lock() {
        c.clear();
    }
}

/// Deterministic cache key for Warp Stabilizer raw motion analysis binding clip identity,
/// tracking method, resolution mode, and analysis window (`fps`, frame count, source size).
pub fn stabilizer_analysis_key(
    clip_key: u64,
    method: TrackMethod,
    detailed: bool,
    fps: f64,
    n_frames: usize,
    src_size: (u32, u32),
) -> u64 {
    hash_u64(&(
        0x5354_4142_414Eu64,
        clip_key,
        method as u8,
        detailed,
        fps.to_bits(),
        n_frames,
        src_size,
    ))
}

/// Deterministic cache key for Warp Stabilizer L1 smoothed corrections binding the analysis key
/// and all path-shaping parameters.
pub fn stabilizer_corrections_key(
    analysis_key: u64,
    smooth_frames: f64,
    no_motion: bool,
    preserve_scale: bool,
    framing: u32,
    max_scale: f64,
) -> u64 {
    hash_u64(&(
        0x5354_4142_434Fu64,
        analysis_key,
        smooth_frames.to_bits(),
        no_motion,
        preserve_scale,
        framing,
        max_scale.to_bits(),
    ))
}

/// Analyse (or fetch the cached analysis of) the clip `env` describes. A caller that asks
/// while the clip is being analysed waits for that analysis rather than starting another.
pub fn stabilizer_path(
    env: &dyn FxEnv,
    now: f64,
    method: TrackMethod,
    detailed: bool,
) -> Option<Arc<StabilizerPath>> {
    let fps = env.frame_rate().max(1.0);
    let n = ((env.clip_seconds() * fps).round() as usize).clamp(1, 20_000);
    let key = stabilizer_analysis_key(env.clip_key(), method, detailed, fps, n, env.source_size());
    let me = thread::current().id();
    let (flight, ours) = {
        let mut c = path_cache().lock().unwrap_or_else(PoisonError::into_inner);
        match c.get(&key) {
            Some(f) => (f.clone(), false),
            None => {
                if c.len() > 64 {
                    c.retain(|_, f| f.path.get().is_none());
                }
                let f = Arc::new(Flight {
                    analyst: me,
                    path: OnceLock::new(),
                });
                c.insert(key, f.clone());
                (f, true)
            }
        }
    };
    if !ours
        && flight.path.get().is_none()
        && (flight.analyst == me || rayon::current_thread_index().is_some())
    {
        return analyse(env, now, method, detailed, key).map(Arc::new);
    }
    let unwinding = Unwinding(key, &flight);
    let path = flight
        .path
        .get_or_init(|| analyse(env, now, method, detailed, key).map(Arc::new))
        .clone();
    drop(unwinding);
    if path.is_none() {
        forget(key, &flight);
    }
    path
}

/// Track the clip `env` describes frame to frame, [`CHUNK`] frames at a time.
fn analyse(
    env: &dyn FxEnv,
    now: f64,
    method: TrackMethod,
    detailed: bool,
    analysis_key: u64,
) -> Option<StabilizerPath> {
    let fps = env.frame_rate().max(1.0);
    let n = ((env.clip_seconds() * fps).round() as usize).clamp(1, 20_000);
    let src_w = env.source_size().0.max(1) as f32;
    let target_w = if detailed { 960.0 } else { 480.0 };
    let scale = (target_w / src_w).min(1.0);
    let mut size = None;
    let mut steps: Vec<Affine> = Vec::with_capacity(n - 1);
    let mut last: Option<Prepared> = None;
    for start in (0..n).step_by(CHUNK) {
        let mut frames: Vec<Option<Prepared>> = Vec::with_capacity(CHUNK + 1);
        if start > 0 {
            frames.push(last.take());
        }
        frames.par_extend((start..(start + CHUNK).min(n)).into_par_iter().map(|k| {
            if crate::video::cancelled() {
                return None;
            }
            env.source_frame(k as f64 / fps - now, scale)
                .map(|f| Prepared::new(gray_of(&f)))
        }));
        if crate::video::cancelled() {
            return None;
        }
        if size.is_none() {
            size = frames
                .iter()
                .flatten()
                .next()
                .map(|p| (p.base().w, p.base().h));
        }
        let region = size.map(|(w, h)| {
            let m = 8.0;
            [
                Vec2::new(m, m),
                Vec2::new(w as f64 - m, m),
                Vec2::new(w as f64 - m, h as f64 - m),
                Vec2::new(m, h as f64 - m),
            ]
        });
        steps.par_extend(frames.par_windows(2).map(|pair| {
            match (&pair[0], &pair[1], &region) {
                (Some(a), Some(b), Some(region)) if a.base().w == b.base().w => {
                    track_step(a, b, region, method)
                        .map(|s| s.transform)
                        .unwrap_or(Affine::IDENTITY)
                }
                _ => Affine::IDENTITY,
            }
        }));
        last = frames.pop().flatten();
    }
    let (w, h) = size?;
    Some(StabilizerPath {
        w,
        h,
        steps,
        fps,
        analysis_key,
    })
}

/// Similarity parameters (tx, ty, angle, log-scale) of an affine.
fn decompose(m: &Affine) -> [f64; 4] {
    let s = (m.a * m.a + m.b * m.b).sqrt().max(1e-9);
    [m.e, m.f, m.b.atan2(m.a), s.ln()]
}

fn compose(p: [f64; 4]) -> Affine {
    let s = p[3].exp();
    let (sn, cs) = p[2].sin_cos();
    Affine {
        a: s * cs,
        b: s * sn,
        c: -s * sn,
        d: s * cs,
        e: p[0],
        f: p[1],
    }
}

/// Whether zooming `corr` about `(w/2, h/2)` by `z` keeps all four output corners strictly inside
/// the source frame `[0, w] × [0, h]`.
fn corners_covered(corr: &Affine, w: f64, h: f64, z: f64) -> bool {
    let Some(inv) = corr.inverse() else {
        return false;
    };
    let (cx, cy) = (w / 2.0, h / 2.0);
    [(0.0, 0.0), (w, 0.0), (0.0, h), (w, h)]
        .iter()
        .all(|&(x, y)| {
            let q = inv.apply(Vec2::new(cx + (x - cx) / z, cy + (y - cy) / z));
            q.x >= 0.0 && q.y >= 0.0 && q.x <= w && q.y <= h
        })
}

/// Per-frame correction transforms (current frame px → stabilised px, analysis pixels) computed
/// via Grundmann–Kwatra–Essa L1 optimal camera path optimization with optional hard crop-boundary
/// enforcement (`max_cover_scale`).
pub fn corrections_constrained(
    path: &StabilizerPath,
    smooth_frames: f64,
    no_motion: bool,
    preserve_scale: bool,
    max_cover_scale: Option<f64>,
) -> Vec<Affine> {
    let n = path.steps.len() + 1;
    let (aw, ah) = (path.w as f64, path.h as f64);
    let (cxp, cyp) = (aw / 2.0, ah / 2.0);
    let to_c = Affine::translate(-cxp, -cyp);
    let from_c = Affine::translate(cxp, cyp);
    let mut cum = vec![Affine::IDENTITY; n];
    for k in 1..n {
        cum[k] = path.steps[k - 1].then_apply(&cum[k - 1]);
    }
    let mut params: Vec<[f64; 4]> = cum
        .iter()
        .map(|c| decompose(&to_c.then_apply(c).then_apply(&from_c)))
        .collect();
    // Unwrap angles continuously across the clip.
    for k in 1..n {
        let d = params[k][2] - params[k - 1][2];
        let wrap = (d / std::f64::consts::TAU).round() * std::f64::consts::TAU;
        params[k][2] -= wrap;
    }

    // Channel-wise box crop margin `|P_t - C_t| <= m_crop` derived from allowed auto-scale zoom.
    let crop_margins: Option<[f64; 4]> = max_cover_scale.map(|z| {
        let z = z.max(1.0);
        let budget = (1.0 - 1.0 / z).max(0.0);
        let aspect = (aw.min(ah) / aw.max(ah).max(1.0)).clamp(0.1, 1.0);
        [
            0.42 * aw * budget,
            0.42 * ah * budget,
            (0.20 * budget * aspect).min(0.35),
            if preserve_scale {
                0.0
            } else {
                (0.20 * budget).ln_1p()
            },
        ]
    });

    let mut smoothed: Vec<[f64; 4]> = if no_motion {
        let mean = params
            .iter()
            .fold([0.0; 4], |a, p| {
                [a[0] + p[0], a[1] + p[1], a[2] + p[2], a[3] + p[3]]
            })
            .map(|v| v / n as f64);
        vec![mean; n]
    } else if smooth_frames <= 1e-4 {
        params.clone()
    } else {
        // Normalize each channel to dimensionless scale so L1 weights behave identically across
        // translations (px), rotation (rad), and log-scale.
        let scales = [(aw * 0.05).max(1.0), (ah * 0.05).max(1.0), 0.05, 0.05];
        let strength = (smooth_frames / 10.0).max(0.05);
        let weights = L1PathWeights {
            w1: 0.8 * strength,
            w2: 1.6 * strength,
            w3: 2.4 * strength,
            lambda: 1.0,
            eps: 1e-4,
            iters: 18,
        };
        let mut out = vec![[0.0; 4]; n];
        for c in 0..4 {
            if c == 3 && preserve_scale {
                for k in 0..n {
                    out[k][3] = params[k][3];
                }
                continue;
            }
            let sc = scales[c];
            let base = params[0][c];
            let raw_norm: Vec<f64> = params.iter().map(|p| (p[c] - base) / sc).collect();
            let bounds_norm: Option<Vec<(f64, f64)>> = crop_margins.map(|m| {
                let dm = m[c] / sc;
                raw_norm.iter().map(|&r| (r - dm, r + dm)).collect()
            });
            let solved = l1_optimal_path_1d(&raw_norm, bounds_norm.as_deref(), weights);
            for k in 0..n {
                out[k][c] = base + solved[k] * sc;
            }
        }
        out
    };

    // Enforce hard crop boundary coverage invariant: when `max_cover_scale` is active, ensure
    // every frame's combined similarity correction maps all 4 corners strictly inside `[0, aw]×[0, ah]`
    // under zoom `max_cover_scale`, guaranteeing 0 black border pixels.
    let make_corr = |raw_p: [f64; 4], sm_p: [f64; 4]| -> Affine {
        let raw = compose(raw_p);
        let sm = compose(sm_p);
        let corr = raw
            .inverse()
            .map(|ri| sm.then_apply(&ri))
            .unwrap_or(Affine::IDENTITY);
        from_c.then_apply(&corr).then_apply(&to_c)
    };

    (0..n)
        .map(|k| {
            if preserve_scale {
                smoothed[k][3] = params[k][3];
            }
            let mut corr = make_corr(params[k], smoothed[k]);
            if let Some(max_z) = max_cover_scale {
                let max_z = max_z.max(1.0);
                if !corners_covered(&corr, aw, ah, max_z) {
                    let (mut lo, mut hi) = (0.0f64, 1.0f64);
                    for _ in 0..24 {
                        let mid = 0.5 * (lo + hi);
                        let cand_p = std::array::from_fn(|c| {
                            params[k][c] + (smoothed[k][c] - params[k][c]) * mid
                        });
                        let cand = make_corr(params[k], cand_p);
                        if corners_covered(&cand, aw, ah, max_z) {
                            lo = mid;
                            corr = cand;
                        } else {
                            hi = mid;
                        }
                    }
                    if lo == 0.0 {
                        corr = Affine::IDENTITY;
                    }
                }
            }
            corr
        })
        .collect()
}

/// Smallest zoom about the centre (≥ 1) that hides the borders a correction exposes.
pub(crate) fn cover_scale(corr: &Affine, w: f64, h: f64, max: f64) -> f64 {
    if corr.inverse().is_none() {
        return 1.0;
    }
    if corners_covered(corr, w, h, 1.0) {
        return 1.0;
    }
    let (mut lo, mut hi) = (1.0, max.max(1.0));
    if !corners_covered(corr, w, h, hi) {
        return hi;
    }
    for _ in 0..30 {
        let mid = (lo + hi) / 2.0;
        if corners_covered(corr, w, h, mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

/// Resolve the per-frame geometric warp and border framing plan for Warp Stabilizer
/// (`distort.warpstabilizer`), shared identically between GPU and CPU execution paths.
pub fn warp_stabilizer_plan(
    (w, h): (usize, usize),
    e: &EffectInstance,
    cx: &FxCtx,
) -> Option<TemporalWarp> {
    let env = cx.env?;
    let method = if chv(e, "method") == 0 {
        TrackMethod::Position
    } else {
        TrackMethod::PositionScaleRotation
    };
    let path = stabilizer_path(env, cx.seconds, method, bv(e, "detailed"))?;
    let n = path.steps.len() + 1;
    let k = ((cx.seconds * path.fps).round().max(0.0) as usize).min(n - 1);
    let smooth = fv(e, "smoothness", cx) as f64 / 100.0 * path.fps;
    let crop_less = fv(e, "crop_less", cx) as f64 / 100.0;
    let smooth_frames = smooth * (0.5 + crop_less);
    let no_motion = chv(e, "result") == 1;
    let preserve_scale = bv(e, "preserve_scale");
    let framing = chv(e, "framing");
    let max_scale = (fv(e, "max_scale", cx) as f64 / 100.0).max(1.0);
    let max_cover = (framing == 2).then_some(max_scale);

    let ckey = stabilizer_corrections_key(
        path.analysis_key,
        smooth_frames,
        no_motion,
        preserve_scale,
        framing,
        max_scale,
    );
    let corr = {
        let cached = corrections_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&ckey)
            .cloned();
        match cached {
            Some(c) => c,
            None => {
                let computed = Arc::new(corrections_constrained(
                    &path,
                    smooth_frames,
                    no_motion,
                    preserve_scale,
                    max_cover,
                ));
                let mut cache = corrections_cache()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if cache.len() > 128 {
                    cache.clear();
                }
                cache.insert(ckey, computed.clone());
                computed
            }
        }
    };

    let (aw, ah) = (path.w as f64, path.h as f64);
    let safe = 1.0 + fv(e, "action_safe", cx) as f64 / 100.0;
    let extra = fv(e, "additional_scale", cx) as f64 / 100.0;
    let zoom = match framing {
        2 => {
            corr.iter()
                .map(|c| cover_scale(c, aw, ah, max_scale))
                .fold(1.0, f64::max)
                * safe
        }
        _ => 1.0,
    } * extra;

    let s = w as f64 / aw;
    let to_layer = Affine::scale(s, s);
    let from_layer = Affine::scale(1.0 / s, 1.0 / s);
    let (lw, lh) = (w as f64, h as f64);
    let z = Affine::translate(lw / 2.0, lh / 2.0)
        .then_apply(&Affine::scale(zoom, zoom))
        .then_apply(&Affine::translate(-lw / 2.0, -lh / 2.0));
    let m = z
        .then_apply(&to_layer)
        .then_apply(&corr[k])
        .then_apply(&from_layer);

    let crop_px = if framing == 1 {
        let worst = corr
            .iter()
            .map(|c| cover_scale(c, aw, ah, 4.0))
            .fold(1.0, f64::max);
        let mx = (lw * (1.0 - 1.0 / worst) / 2.0) as f32;
        let my = (lh * (1.0 - 1.0 / worst) / 2.0) as f32;
        [mx, my, lw as f32 - mx, lh as f32 - my]
    } else {
        [0.0, 0.0, lw as f32, lh as f32]
    };

    Some(TemporalWarp {
        affine: m,
        framing,
        crop_px,
    })
}

/// Warp Stabilizer: see the module docs.
pub fn warp_stabilizer(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let Some(plan) = warp_stabilizer_plan((img.w, img.h), e, cx) else {
        return;
    };
    if plan.is_identity(img.w, img.h) {
        return;
    }
    let src = (plan.framing == 3).then(|| img.clone());
    affine_warp(img, &plan.affine);
    match plan.framing {
        1 => {
            let [x0, y0, x1, y1] = plan.crop_px;
            let (lw, lh) = (img.w.max(1) as f32, img.h.max(1) as f32);
            crate::video::effects::crop(img, x0 / lw, y0 / lh, (lw - x1) / lw, (lh - y1) / lh, 0.0);
        }
        3 => {
            if let (Some(src), Some(inv)) = (src.as_ref(), plan.affine.inverse()) {
                let w = img.w;
                img.px
                    .par_chunks_mut(w * 4)
                    .enumerate()
                    .for_each(|(y, row)| {
                        for x in 0..w {
                            let p = &mut row[x * 4..x * 4 + 4];
                            if p[3] < 0.999 {
                                let q = inv.apply(Vec2::new(x as f64 + 0.5, y as f64 + 0.5));
                                let fill = src.sample_bilinear_clamped(q.x as f32, q.y as f32);
                                let mut b = fill;
                                over(&mut b, [p[0], p[1], p[2], p[3]]);
                                p.copy_from_slice(&b);
                            }
                        }
                    });
            }
        }
        _ => {}
    }
}
