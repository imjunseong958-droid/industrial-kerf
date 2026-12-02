//! Projective-group ($\mathrm{PGL}(3)$) homography-stabilized zero-model motion background
//! separation for both stationary and moving (panning / tilting / handheld) cameras.
//!
//! When a shot's camera is stationary (`raw_border_mad < 5.5`), this reduces with zero overhead to
//! a parallel per-pixel temporal median. When the camera moves (`raw_border_mad >= 5.5`), we track
//! background Shi-Tomasi corners outside the subject `bbox` across consecutive frames via a
//! 3-level pyramidal inverse-compositional Lucas-Kanade tracker with forward-backward filtering,
//! fit pairwise homographies $\Delta H_{i \to i+1} \in \mathrm{PGL}(3)$ via deterministic RANSAC
//! (`kerf_track::planar::fit_robustly`), compose them to the central reference frame to halve chain
//! drift, build a parallel temporal-median background mosaic, and gate activation on a strict
//! post-compensation border-MAD drop so high-parallax shots are never falsely carved.

use kerf_track::planar::{fit_robustly, Homography};
use rayon::prelude::*;

/// Whether motion-background separation ran directly on a stationary camera or after
/// $\mathrm{PGL}(3)$ homography compensation on a moving camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionBackgroundMode {
    Static,
    HomographyCompensated,
}

/// Result of zero-model background motion separation across sampled video frames.
#[derive(Clone, Debug)]
pub struct MotionEnvelope {
    pub mode: MotionBackgroundMode,
    pub raw_border_mad: f64,
    pub comp_border_mad: f64,
    /// Motion envelope in frame-0 coordinates (`Static`: clip-max; `HomographyCompensated`:
    /// temporally smoothed frame-0 compensated motion map for hint seeding).
    pub env: Vec<f64>,
    /// Per-frame motion map in each frame's own pixel coordinates (for moving-camera pocket
    /// carving, smoothed over a 3-frame homography-warped temporal window so briefly paused limbs
    /// remain intact while moving backgrounds stay near zero).
    pub per_frame: Vec<Vec<f64>>,
    /// Homographies mapping each decoded frame into the central reference frame (`Identity` for
    /// `Static`).
    pub homographies_to_ref: Vec<Homography>,
}

const IDENTITY_H: Homography = Homography([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);

#[inline]
fn mul_h(a: &Homography, b: &Homography) -> Homography {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a.0[r][0] * b.0[0][c] + a.0[r][1] * b.0[1][c] + a.0[r][2] * b.0[2][c];
        }
    }
    let s = if out[2][2].abs() > 1e-12 {
        1.0 / out[2][2]
    } else {
        1.0
    };
    for row in &mut out {
        for v in row {
            *v *= s;
        }
    }
    Homography(out)
}

#[inline]
fn det3(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// Verify that `h` is a physically plausible inter-frame background homography (positive
/// determinant, no horizon fold across the image corners, bounded displacement).
fn is_plausible_homography(h: &Homography, w: usize, h_px: usize, max_shift: f64) -> bool {
    let d = det3(&h.0);
    if !d.is_finite() || d <= 1e-4 || d > 1e4 {
        return false;
    }
    let wf = w as f64;
    let hf = h_px as f64;
    let corners = [[0.0, 0.0], [wf, 0.0], [wf, hf], [0.0, hf]];
    let mut mapped = [[0.0; 2]; 4];
    for (i, &[x, y]) in corners.iter().enumerate() {
        let denom = h.0[2][0] * x + h.0[2][1] * y + h.0[2][2];
        if !denom.is_finite() || denom <= 0.15 {
            return false;
        }
        let q = h.apply([x, y]);
        if !q[0].is_finite() || !q[1].is_finite() {
            return false;
        }
        if (q[0] - x).hypot(q[1] - y) > max_shift {
            return false;
        }
        mapped[i] = q;
    }
    // Preserve positive quad orientation (no projective reflection / fold).
    let area = 0.5
        * ((mapped[1][0] - mapped[0][0]) * (mapped[2][1] - mapped[0][1])
            - (mapped[1][1] - mapped[0][1]) * (mapped[2][0] - mapped[0][0])
            + (mapped[2][0] - mapped[0][0]) * (mapped[3][1] - mapped[0][1])
            - (mapped[2][1] - mapped[0][1]) * (mapped[3][0] - mapped[0][0]));
    let orig_area = wf * hf;
    area > 0.25 * orig_area && area < 4.0 * orig_area
}

fn rgba_to_luma_f32(rgba: &[u8]) -> Vec<f32> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .map(|px| {
            (0.299 * f32::from(px[0]) + 0.587 * f32::from(px[1]) + 0.114 * f32::from(px[2])) / 255.0
        })
        .collect()
}

fn downsample_luma_2x(src: &[f32], w: usize, h: usize) -> (Vec<f32>, usize, usize) {
    let nw = (w / 2).max(1);
    let nh = (h / 2).max(1);
    let mut out = vec![0.0f32; nw * nh];
    for y in 0..nh {
        let sy0 = (y * 2).min(h - 1);
        let sy1 = (sy0 + 1).min(h - 1);
        for x in 0..nw {
            let sx0 = (x * 2).min(w - 1);
            let sx1 = (sx0 + 1).min(w - 1);
            out[y * nw + x] = 0.25
                * (src[sy0 * w + sx0]
                    + src[sy0 * w + sx1]
                    + src[sy1 * w + sx0]
                    + src[sy1 * w + sx1]);
        }
    }
    (out, nw, nh)
}

#[inline]
fn sample_luma_bilinear(img: &[f32], w: usize, h: usize, x: f64, y: f64) -> Option<f64> {
    if x < 0.0 || y < 0.0 || x >= (w - 1) as f64 || y >= (h - 1) as f64 {
        return None;
    }
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;
    let r0 = y0 * w + x0;
    let r1 = r0 + w;
    let v00 = f64::from(img[r0]);
    let v10 = f64::from(img[r0 + 1]);
    let v01 = f64::from(img[r1]);
    let v11 = f64::from(img[r1 + 1]);
    let top = v00 + (v10 - v00) * fx;
    let bot = v01 + (v11 - v01) * fx;
    Some(top + (bot - top) * fy)
}

#[inline]
fn sample_rgba_bilinear(rgba: &[u8], w: usize, h: usize, x: f64, y: f64) -> Option<[f64; 3]> {
    if x < 0.0 || y < 0.0 || x >= (w - 1) as f64 || y >= (h - 1) as f64 {
        return None;
    }
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;
    let i00 = (y0 * w + x0) * 4;
    let i10 = i00 + 4;
    let i01 = i00 + w * 4;
    let i11 = i01 + 4;
    let mut rgb = [0.0f64; 3];
    for c in 0..3 {
        let v00 = f64::from(rgba[i00 + c]);
        let v10 = f64::from(rgba[i10 + c]);
        let v01 = f64::from(rgba[i01 + c]);
        let v11 = f64::from(rgba[i11 + c]);
        let top = v00 + (v10 - v00) * fx;
        let bot = v01 + (v11 - v01) * fx;
        rgb[c] = top + (bot - top) * fy;
    }
    Some(rgb)
}

/// Extract well-distributed Shi-Tomasi background corners strictly outside the dilated `bbox`.
fn detect_background_corners(luma: &[f32], w: usize, h: usize, bbox: [f64; 4]) -> Vec<[f64; 2]> {
    if w < 16 || h < 16 {
        return Vec::new();
    }
    // Dilate subject bbox slightly so foreground boundary edges don't seed background tracks.
    let pad = 0.04;
    let bx0 = ((bbox[0] - pad).clamp(0.0, 1.0) * w as f64).floor() as usize;
    let by0 = ((bbox[1] - pad).clamp(0.0, 1.0) * h as f64).floor() as usize;
    let bx1 = ((bbox[2] + pad).clamp(0.0, 1.0) * w as f64).ceil() as usize;
    let by1 = ((bbox[3] + pad).clamp(0.0, 1.0) * h as f64).ceil() as usize;

    let mut ix = vec![0.0f32; w * h];
    let mut iy = vec![0.0f32; w * h];
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            ix[row + x] = 0.5 * (luma[row + x + 1] - luma[row + x - 1]);
            iy[row + x] = 0.5 * (luma[row + w + x] - luma[row - w + x]);
        }
    }

    // Divide image into a 10x8 spatial grid and take the strongest Shi-Tomasi corner per cell
    // outside `bbox` so homography correspondences cover all four borders evenly.
    let gx_n = 10usize;
    let gy_n = 8usize;
    let mut pts = Vec::with_capacity(gx_n * gy_n);
    for gy in 0..gy_n {
        let y0 = (gy * h / gy_n).max(4);
        let y1 = (((gy + 1) * h) / gy_n).min(h - 4);
        for gx in 0..gx_n {
            let x0 = (gx * w / gx_n).max(4);
            let x1 = (((gx + 1) * w) / gx_n).min(w - 4);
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
                            let gx_v = f64::from(ix[idx]);
                            let gy_v = f64::from(iy[idx]);
                            sxx += gx_v * gx_v;
                            syy += gy_v * gy_v;
                            sxy += gx_v * gy_v;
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
            if best.0 > 1.5e-3 {
                pts.push([best.1 as f64, best.2 as f64]);
            }
        }
    }
    pts
}

struct LumaPyramid {
    levels: Vec<(Vec<f32>, usize, usize)>,
}

impl LumaPyramid {
    fn build(luma: Vec<f32>, w: usize, h: usize) -> Self {
        let mut levels = Vec::with_capacity(3);
        levels.push((luma, w, h));
        for _ in 1..3 {
            let (ref prev, pw, ph) = levels[levels.len() - 1];
            if pw < 24 || ph < 24 {
                break;
            }
            levels.push(downsample_luma_2x(prev, pw, ph));
        }
        Self { levels }
    }
}

/// Track a single point from pyramid `a` to pyramid `b` using 3-level pyramidal inverse-
/// compositional Lucas-Kanade (`7x7` window, 7 iterations/level).
fn lk_track_point(a: &LumaPyramid, b: &LumaPyramid, pt: [f64; 2]) -> Option<[f64; 2]> {
    let n_lvl = a.levels.len().min(b.levels.len());
    let scale_top = (1usize << (n_lvl - 1)) as f64;
    let mut px = pt[0] / scale_top;
    let mut py = pt[1] / scale_top;
    let mut ux = 0.0f64;
    let mut uy = 0.0f64;
    const RAD: isize = 3;

    for lvl in (0..n_lvl).rev() {
        let (ref img_a, w, h) = a.levels[lvl];
        let (ref img_b, bw, bh) = b.levels[lvl];
        if bw != w || bh != h || w < 12 || h < 12 {
            return None;
        }
        if lvl + 1 < n_lvl {
            px = pt[0] / (1usize << lvl) as f64;
            py = pt[1] / (1usize << lvl) as f64;
            ux *= 2.0;
            uy *= 2.0;
        }
        // Precompute template patch values and spatial gradients in `img_a` around `(px, py)`.
        let mut patch = [0.0f64; 49];
        let mut gx = [0.0f64; 49];
        let mut gy = [0.0f64; 49];
        let mut h00 = 0.0f64;
        let mut h01 = 0.0f64;
        let mut h11 = 0.0f64;
        let mut k = 0usize;
        for dy in -RAD..=RAD {
            for dx in -RAD..=RAD {
                let sx = px + dx as f64;
                let sy = py + dy as f64;
                let c = sample_luma_bilinear(img_a, w, h, sx, sy)?;
                let xp = sample_luma_bilinear(img_a, w, h, sx + 1.0, sy)?;
                let xm = sample_luma_bilinear(img_a, w, h, sx - 1.0, sy)?;
                let yp = sample_luma_bilinear(img_a, w, h, sx, sy + 1.0)?;
                let ym = sample_luma_bilinear(img_a, w, h, sx, sy - 1.0)?;
                let dx_v = 0.5 * (xp - xm);
                let dy_v = 0.5 * (yp - ym);
                patch[k] = c;
                gx[k] = dx_v;
                gy[k] = dy_v;
                h00 += dx_v * dx_v;
                h01 += dx_v * dy_v;
                h11 += dy_v * dy_v;
                k += 1;
            }
        }
        let det = h00 * h11 - h01 * h01;
        if det <= 1e-7 {
            return None;
        }
        let inv_det = 1.0 / det;

        for _ in 0..7 {
            let mut b0 = 0.0f64;
            let mut b1 = 0.0f64;
            let mut idx = 0usize;
            for dy in -RAD..=RAD {
                for dx in -RAD..=RAD {
                    let qx = px + ux + dx as f64;
                    let qy = py + uy + dy as f64;
                    let bv = sample_luma_bilinear(img_b, w, h, qx, qy)?;
                    let diff = bv - patch[idx];
                    b0 += gx[idx] * diff;
                    b1 += gy[idx] * diff;
                    idx += 1;
                }
            }
            let du = -(h11 * b0 - h01 * b1) * inv_det;
            let dv = -(-h01 * b0 + h00 * b1) * inv_det;
            ux += du;
            uy += dv;
            if du * du + dv * dv < 1e-4 {
                break;
            }
        }
    }
    Some([pt[0] + ux, pt[1] + uy])
}

/// Estimate consecutive background homography $\Delta H_{a \to b} \in \mathrm{PGL}(3)$ using
/// background corners outside `bbox` + forward-backward LK + deterministic RANSAC (`fit_robustly`).
fn estimate_pair_homography(
    pyr_a: &LumaPyramid,
    pyr_b: &LumaPyramid,
    w: usize,
    h: usize,
    bbox: [f64; 4],
) -> Option<Homography> {
    let corners = detect_background_corners(&pyr_a.levels[0].0, w, h, bbox);
    if corners.len() < 10 {
        return None;
    }
    let mut from = Vec::with_capacity(corners.len());
    let mut to = Vec::with_capacity(corners.len());
    for &p in &corners {
        let Some(q) = lk_track_point(pyr_a, pyr_b, p) else {
            continue;
        };
        // Forward-backward consistency filter rejects occluded / foreground-drifting corners.
        let Some(p_back) = lk_track_point(pyr_b, pyr_a, q) else {
            continue;
        };
        if (p_back[0] - p[0]).hypot(p_back[1] - p[1]) > 1.5 {
            continue;
        }
        from.push(p);
        to.push(q);
    }
    if from.len() < 10 {
        return None;
    }
    let (hom, inliers) = fit_robustly(&from, &to, 2.0)?;
    let inlier_count = inliers.iter().filter(|&&b| b).count();
    if inlier_count < 10 || inlier_count * 100 < from.len() * 45 {
        return None;
    }
    let max_shift = 0.40 * (w.max(h) as f64);
    if !is_plausible_homography(&hom, w, h, max_shift) {
        return None;
    }
    Some(hom)
}

/// Measure border MAD on background border pixels strictly outside `bbox`.
fn measure_raw_border_mad(
    decoded: &[(usize, usize, Vec<u8>)],
    sample_ids: &[usize],
    med: &[u8],
    w: usize,
    h: usize,
    bbox: [f64; 4],
) -> Option<f64> {
    let bx0 = (bbox[0] * w as f64).floor() as usize;
    let by0 = (bbox[1] * h as f64).floor() as usize;
    let bx1 = (bbox[2] * w as f64).ceil() as usize;
    let by1 = (bbox[3] * h as f64).ceil() as usize;
    let margin_x = (w / 12).max(4);
    let margin_y = (h / 12).max(4);
    let mut border_sum = 0.0f64;
    let mut border_cnt = 0usize;
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let on_border = x < margin_x || x + margin_x >= w || y < margin_y || y + margin_y >= h;
            let in_box = x >= bx0 && x <= bx1 && y >= by0 && y <= by1;
            if !on_border || in_box {
                continue;
            }
            let p = y * w + x;
            let mr = f64::from(med[p * 3]);
            let mg = f64::from(med[p * 3 + 1]);
            let mb = f64::from(med[p * 3 + 2]);
            for &si in sample_ids {
                let rgba = &decoded[si].2;
                let off = p * 4;
                let d = ((f64::from(rgba[off]) - mr).abs()
                    + (f64::from(rgba[off + 1]) - mg).abs()
                    + (f64::from(rgba[off + 2]) - mb).abs())
                    / 3.0;
                border_sum += d;
                border_cnt += 1;
            }
        }
    }
    (border_cnt >= 32).then_some(border_sum / border_cnt as f64)
}

/// Detect camera motion and compute either a stationary temporal-median motion envelope or a
/// $\mathrm{PGL}(3)$ homography-stabilized moving-camera motion envelope (100% zero ML).
pub fn compute_motion_envelope(
    decoded: &[(usize, usize, Vec<u8>)],
    bbox: [f64; 4],
) -> Option<MotionEnvelope> {
    if decoded.len() < 4 {
        return None;
    }
    let (w, h, _) = &decoded[0];
    let (w, h) = (*w, *h);
    if w < 16 || h < 16 {
        return None;
    }
    let n = decoded.len();
    let sample_step = (n / 12).max(1);
    let sample_ids: Vec<usize> = (0..n).step_by(sample_step).collect();
    let sn = sample_ids.len();
    if sn < 3 {
        return None;
    }

    // 1. Fast stationary-camera temporal median (zero extra work for tripod/static shots).
    let mut med = vec![0u8; w * h * 3];
    med.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
        let mut vals_r = Vec::with_capacity(sn);
        let mut vals_g = Vec::with_capacity(sn);
        let mut vals_b = Vec::with_capacity(sn);
        let m = sn / 2;
        for (x, px) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            vals_r.clear();
            vals_g.clear();
            vals_b.clear();
            let off = (y * w + x) * 4;
            for &si in &sample_ids {
                let rgba = &decoded[si].2;
                vals_r.push(rgba[off]);
                vals_g.push(rgba[off + 1]);
                vals_b.push(rgba[off + 2]);
            }
            vals_r.sort_unstable();
            vals_g.sort_unstable();
            vals_b.sort_unstable();
            px[0] = vals_r[m];
            px[1] = vals_g[m];
            px[2] = vals_b[m];
        }
    });

    let raw_border_mad = measure_raw_border_mad(decoded, &sample_ids, &med, w, h, bbox)?;
    let bx0 = (bbox[0] * w as f64).floor() as usize;
    let by0 = (bbox[1] * h as f64).floor() as usize;
    let bx1 = (bbox[2] * w as f64).ceil() as usize;
    let by1 = (bbox[3] * h as f64).ceil() as usize;

    if raw_border_mad < 5.5 {
        let mut env = vec![0.0f64; w * h];
        let mut per_frame = Vec::with_capacity(n);
        for (_, _, rgba) in decoded {
            let mut dm = vec![0.0f64; w * h];
            for i in 0..(w * h) {
                let off = i * 4;
                let d = ((f64::from(rgba[off]) - f64::from(med[i * 3])).abs()
                    + (f64::from(rgba[off + 1]) - f64::from(med[i * 3 + 1])).abs()
                    + (f64::from(rgba[off + 2]) - f64::from(med[i * 3 + 2])).abs())
                    / 3.0;
                dm[i] = d;
                if d > env[i] {
                    env[i] = d;
                }
            }
            per_frame.push(dm);
        }
        let p95 = roi_p95(&env, w, h, bx0, by0, bx1, by1)?;
        if p95 < 14.0 {
            return None;
        }
        return Some(MotionEnvelope {
            mode: MotionBackgroundMode::Static,
            raw_border_mad,
            comp_border_mad: raw_border_mad,
            env,
            per_frame,
            homographies_to_ref: vec![IDENTITY_H; n],
        });
    }

    // 2. Moving / panning / handheld camera: PGL(3) homography-stabilized background mosaic.
    let pyramids: Vec<LumaPyramid> = decoded
        .par_iter()
        .map(|(_, _, rgba)| LumaPyramid::build(rgba_to_luma_f32(rgba), w, h))
        .collect();

    // Estimate consecutive pairwise homographies ΔH_{i -> i+1} in parallel across CPU cores.
    let pair_homs: Vec<Option<Homography>> = (0..(n - 1))
        .into_par_iter()
        .map(|i| estimate_pair_homography(&pyramids[i], &pyramids[i + 1], w, h, bbox))
        .collect();
    if pair_homs.iter().any(Option::is_none) {
        return None;
    }

    // Compose homographies into central reference frame `ref_idx = n / 2` to halve chain drift.
    let ref_idx = n / 2;
    let mut h_to_ref = vec![IDENTITY_H; n];
    for i in (0..ref_idx).rev() {
        let step = pair_homs[i]?;
        h_to_ref[i] = mul_h(&h_to_ref[i + 1], &step);
    }
    for i in (ref_idx + 1)..n {
        let step_inv = pair_homs[i - 1]?.inverse()?;
        h_to_ref[i] = mul_h(&h_to_ref[i - 1], &step_inv);
    }
    let mut h_from_ref = Vec::with_capacity(n);
    for hom in &h_to_ref {
        h_from_ref.push(hom.inverse()?);
    }

    // Build homography-stabilized temporal median background mosaic `B_ref` in reference coords.
    let mut bg_ref = vec![0.0f32; w * h * 3];
    let mut valid_ref = vec![false; w * h];
    bg_ref
        .par_chunks_mut(w * 3)
        .zip(valid_ref.par_chunks_mut(w))
        .enumerate()
        .for_each(|(y, (row, vrow))| {
            let mut vr = Vec::with_capacity(sn);
            let mut vg = Vec::with_capacity(sn);
            let mut vb = Vec::with_capacity(sn);
            let yf = y as f64;
            for x in 0..w {
                vr.clear();
                vg.clear();
                vb.clear();
                let p_ref = [x as f64, yf];
                for &si in &sample_ids {
                    let q = h_from_ref[si].apply(p_ref);
                    if let Some(rgb) = sample_rgba_bilinear(&decoded[si].2, w, h, q[0], q[1]) {
                        vr.push(rgb[0] as f32);
                        vg.push(rgb[1] as f32);
                        vb.push(rgb[2] as f32);
                    }
                }
                if vr.len() >= 3 {
                    let mid = vr.len() / 2;
                    vr.sort_by(|a, b| a.total_cmp(b));
                    vg.sort_by(|a, b| a.total_cmp(b));
                    vb.sort_by(|a, b| a.total_cmp(b));
                    row[x * 3] = vr[mid];
                    row[x * 3 + 1] = vg[mid];
                    row[x * 3 + 2] = vb[mid];
                    vrow[x] = true;
                }
            }
        });

    // Verify stabilization gain on background border pixels strictly outside `bbox`.
    let margin_x = (w / 12).max(4);
    let margin_y = (h / 12).max(4);
    let mut comp_sum = 0.0f64;
    let mut comp_cnt = 0usize;
    for &si in &sample_ids {
        let rgba = &decoded[si].2;
        let hom = &h_to_ref[si];
        for y in (0..h).step_by(2) {
            for x in (0..w).step_by(2) {
                let on_border =
                    x < margin_x || x + margin_x >= w || y < margin_y || y + margin_y >= h;
                let in_box = x >= bx0 && x <= bx1 && y >= by0 && y <= by1;
                if !on_border || in_box {
                    continue;
                }
                let pr = hom.apply([x as f64, y as f64]);
                let Some(bg_rgb) = sample_bg_ref_bilinear(&bg_ref, &valid_ref, w, h, pr[0], pr[1])
                else {
                    continue;
                };
                let off = (y * w + x) * 4;
                let d = ((f64::from(rgba[off]) - bg_rgb[0]).abs()
                    + (f64::from(rgba[off + 1]) - bg_rgb[1]).abs()
                    + (f64::from(rgba[off + 2]) - bg_rgb[2]).abs())
                    / 3.0;
                comp_sum += d;
                comp_cnt += 1;
            }
        }
    }
    if comp_cnt < 32 {
        return None;
    }
    let comp_border_mad = comp_sum / comp_cnt as f64;
    // Strict acceptance gate: homography must meaningfully quiet the moving background.
    if comp_border_mad >= 7.5
        || (comp_border_mad >= 5.5 && comp_border_mad >= 0.78 * raw_border_mad)
    {
        return None;
    }

    // Compute per-frame homography-compensated motion residual in each frame's native coordinates.
    let raw_per_frame: Vec<Vec<f64>> = (0..n)
        .into_par_iter()
        .map(|i| {
            let rgba = &decoded[i].2;
            let hom = &h_to_ref[i];
            let mut dm = vec![0.0f64; w * h];
            for y in 0..h {
                let yf = y as f64;
                let row = y * w;
                for x in 0..w {
                    let pr = hom.apply([x as f64, yf]);
                    let Some(bg_rgb) =
                        sample_bg_ref_bilinear(&bg_ref, &valid_ref, w, h, pr[0], pr[1])
                    else {
                        continue;
                    };
                    let off = (row + x) * 4;
                    dm[row + x] = ((f64::from(rgba[off]) - bg_rgb[0]).abs()
                        + (f64::from(rgba[off + 1]) - bg_rgb[1]).abs()
                        + (f64::from(rgba[off + 2]) - bg_rgb[2]).abs())
                        / 3.0;
                }
            }
            dm
        })
        .collect();

    // 3-frame local max warped into frame `i`'s coordinates so momentarily still limbs retain
    // foreground motion support while background remains quiet.
    let per_frame: Vec<Vec<f64>> = (0..n)
        .into_par_iter()
        .map(|i| {
            let mut smoothed = raw_per_frame[i].clone();
            let neighbors = [i.saturating_sub(1), (i + 1).min(n - 1)];
            for &j in &neighbors {
                if j == i {
                    continue;
                }
                let h_i_to_j = mul_h(&h_from_ref[j], &h_to_ref[i]);
                for y in 0..h {
                    let yf = y as f64;
                    let row = y * w;
                    for x in 0..w {
                        let q = h_i_to_j.apply([x as f64, yf]);
                        let qx = q[0].round() as isize;
                        let qy = q[1].round() as isize;
                        if qx >= 0 && qy >= 0 && (qx as usize) < w && (qy as usize) < h {
                            let v = raw_per_frame[j][qy as usize * w + qx as usize];
                            if v > smoothed[row + x] {
                                smoothed[row + x] = v;
                            }
                        }
                    }
                }
            }
            smoothed
        })
        .collect();

    let env = per_frame[0].clone();
    let p95 = roi_p95(&env, w, h, bx0, by0, bx1, by1)?;
    if p95 < 14.0 {
        return None;
    }

    Some(MotionEnvelope {
        mode: MotionBackgroundMode::HomographyCompensated,
        raw_border_mad,
        comp_border_mad,
        env,
        per_frame,
        homographies_to_ref: h_to_ref,
    })
}

#[inline]
fn sample_bg_ref_bilinear(
    bg_ref: &[f32],
    valid_ref: &[bool],
    w: usize,
    h: usize,
    x: f64,
    y: f64,
) -> Option<[f64; 3]> {
    if x < 0.0 || y < 0.0 || x >= (w - 1) as f64 || y >= (h - 1) as f64 {
        return None;
    }
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let p00 = y0 * w + x0;
    let p10 = p00 + 1;
    let p01 = p00 + w;
    let p11 = p01 + 1;
    if !(valid_ref[p00] && valid_ref[p10] && valid_ref[p01] && valid_ref[p11]) {
        return None;
    }
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;
    let mut out = [0.0f64; 3];
    for c in 0..3 {
        let v00 = f64::from(bg_ref[p00 * 3 + c]);
        let v10 = f64::from(bg_ref[p10 * 3 + c]);
        let v01 = f64::from(bg_ref[p01 * 3 + c]);
        let v11 = f64::from(bg_ref[p11 * 3 + c]);
        let top = v00 + (v10 - v00) * fx;
        let bot = v01 + (v11 - v01) * fx;
        out[c] = top + (bot - top) * fy;
    }
    Some(out)
}

fn roi_p95(
    env: &[f64],
    w: usize,
    h: usize,
    bx0: usize,
    by0: usize,
    bx1: usize,
    by1: usize,
) -> Option<f64> {
    let mut roi_vals: Vec<f64> = Vec::new();
    for y in by0.min(h)..by1.min(h) {
        for x in bx0.min(w)..bx1.min(w) {
            roi_vals.push(env[y * w + x]);
        }
    }
    if roi_vals.len() < 16 {
        return None;
    }
    roi_vals.sort_by(|a, b| a.total_cmp(b));
    Some(roi_vals[(roi_vals.len() * 95) / 100])
}
