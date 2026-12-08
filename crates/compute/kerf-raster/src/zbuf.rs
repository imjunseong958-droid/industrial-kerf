//! Canonical perspective-correct incremental software Z-buffer rasterizer.
//!
//! Used by both `kerf-world` (multi-frame camera projection self-occlusion on authored meshes)
//! and `kerf-solve` (Reynolds adjoint visibility and visible-surface interior flow), so every
//! depth buffer shares one exact, incremental edge-function implementation.

/// Sentinel triangle index for uncovered background pixels.
pub const NO_TRI: u32 = u32::MAX;

/// Configuration for [`rasterize_depth_tris`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthRasterConfig {
    /// Minimum absolute signed 2D screen-space area (2x triangle area in px^2)
    /// below which degenerate triangles are skipped.
    pub min_area: f64,
    /// Barycentric inside tolerance (`w_i >= -edge_eps`).
    pub edge_eps: f64,
    /// Offset added to integer pixel indices `(px, py)` when evaluating edge
    /// functions (`0.5` for pixel-center screen coords, `0.0` when projected
    /// coordinates are already shifted by `-0.5`).
    pub pixel_center_offset: f64,
}

impl DepthRasterConfig {
    /// Default pixel-center configuration used by 4D inverse solvers.
    pub const DEFAULT: Self = Self {
        min_area: 1e-6,
        edge_eps: 1e-6,
        pixel_center_offset: 0.5,
    };

    /// Conservative tolerance configuration used for projection self-occlusion Z-buffers
    /// where projected coordinates are pre-shifted to integer pixel centers.
    pub const ATLAS: Self = Self {
        min_area: 1e-8,
        edge_eps: 1e-6,
        pixel_center_offset: 0.0,
    };
}

impl Default for DepthRasterConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Rasterize projected triangles (`[screen_x, screen_y, camera_z]`) into `zbuf`
/// (length `>= width * height`, typically pre-filled with `f64::INFINITY`) and
/// optional winning triangle index buffer `tbuf` (length `>= width * height`,
/// typically pre-filled with [`NO_TRI`]).
///
/// Uses incremental edge-function stepping and perspective-correct reciprocal
/// depth (`1 / z`) interpolation.
pub fn rasterize_depth_tris(
    projected: &[Option<[f64; 3]>],
    triangles: &[[u32; 3]],
    width: usize,
    height: usize,
    cfg: DepthRasterConfig,
    zbuf: &mut [f64],
    mut tbuf: Option<&mut [u32]>,
) {
    if width == 0 || height == 0 {
        return;
    }
    let wh = width.saturating_mul(height);
    if zbuf.len() < wh {
        return;
    }
    if let Some(tb) = tbuf.as_deref()
        && tb.len() < wh
    {
        return;
    }

    let w_f = width as f64;
    let h_f = height as f64;
    let max_px = (width - 1) as f64;
    let max_py = (height - 1) as f64;
    let neg_eps = -cfg.edge_eps;

    for (ti, &[ia, ib, ic]) in triangles.iter().enumerate() {
        let (Some(a), Some(b), Some(c)) = (
            projected.get(ia as usize).copied().flatten(),
            projected.get(ib as usize).copied().flatten(),
            projected.get(ic as usize).copied().flatten(),
        ) else {
            continue;
        };
        if !(a[2] > 0.0 && b[2] > 0.0 && c[2] > 0.0) {
            continue;
        }
        let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if !area.is_finite() || area.abs() < cfg.min_area {
            continue;
        }

        let min_x_f = a[0].min(b[0]).min(c[0]);
        let max_x_f = a[0].max(b[0]).max(c[0]);
        let min_y_f = a[1].min(b[1]).min(c[1]);
        let max_y_f = a[1].max(b[1]).max(c[1]);
        if !min_x_f.is_finite()
            || !max_x_f.is_finite()
            || !min_y_f.is_finite()
            || !max_y_f.is_finite()
            || max_x_f < 0.0
            || min_x_f >= w_f
            || max_y_f < 0.0
            || min_y_f >= h_f
        {
            continue;
        }

        let min_x = min_x_f.floor().max(0.0) as usize;
        let max_x = max_x_f.ceil().min(max_px) as usize;
        let min_y = min_y_f.floor().max(0.0) as usize;
        let max_y = max_y_f.ceil().min(max_py) as usize;
        if min_x > max_x || min_y > max_y {
            continue;
        }

        let inv_area = 1.0 / area;
        let iz0 = 1.0 / a[2];
        let iz1 = 1.0 / b[2];
        let iz2 = 1.0 / c[2];

        let dw0_dx = -(c[1] - b[1]) * inv_area;
        let dw0_dy = (c[0] - b[0]) * inv_area;
        let dw1_dx = -(a[1] - c[1]) * inv_area;
        let dw1_dy = (a[0] - c[0]) * inv_area;

        let sx0 = min_x as f64 + cfg.pixel_center_offset;
        let sy0 = min_y as f64 + cfg.pixel_center_offset;
        let mut w0_row = ((c[0] - b[0]) * (sy0 - b[1]) - (c[1] - b[1]) * (sx0 - b[0])) * inv_area;
        let mut w1_row = ((a[0] - c[0]) * (sy0 - c[1]) - (a[1] - c[1]) * (sx0 - c[0])) * inv_area;
        let tri_id = ti as u32;

        if let Some(tb) = tbuf.as_deref_mut() {
            for py in min_y..=max_y {
                let row = py * width;
                let mut w0 = w0_row;
                let mut w1 = w1_row;
                for px in min_x..=max_x {
                    let w2 = 1.0 - w0 - w1;
                    if w0 >= neg_eps && w1 >= neg_eps && w2 >= neg_eps {
                        let iz = w0 * iz0 + w1 * iz1 + w2 * iz2;
                        if iz > 1e-9 {
                            let z = 1.0 / iz;
                            let idx = row + px;
                            if z < zbuf[idx] {
                                zbuf[idx] = z;
                                tb[idx] = tri_id;
                            }
                        }
                    }
                    w0 += dw0_dx;
                    w1 += dw1_dx;
                }
                w0_row += dw0_dy;
                w1_row += dw1_dy;
            }
        } else {
            for py in min_y..=max_y {
                let row = py * width;
                let mut w0 = w0_row;
                let mut w1 = w1_row;
                for px in min_x..=max_x {
                    let w2 = 1.0 - w0 - w1;
                    if w0 >= neg_eps && w1 >= neg_eps && w2 >= neg_eps {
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
    }
}

/// Allocate and rasterize a `f64` depth buffer using [`DepthRasterConfig::DEFAULT`].
pub fn rasterize_zbuf_f64(
    projected: &[Option<[f64; 3]>],
    triangles: &[[u32; 3]],
    width: usize,
    height: usize,
) -> Vec<f64> {
    let wh = (width * height).max(1);
    let mut zbuf = vec![f64::INFINITY; wh];
    rasterize_depth_tris(
        projected,
        triangles,
        width,
        height,
        DepthRasterConfig::DEFAULT,
        &mut zbuf,
        None,
    );
    zbuf
}

/// Allocate and rasterize both the `f64` depth buffer and winning triangle ID buffer
/// using [`DepthRasterConfig::DEFAULT`].
pub fn rasterize_zbuf_with_tri_id(
    projected: &[Option<[f64; 3]>],
    triangles: &[[u32; 3]],
    width: usize,
    height: usize,
) -> (Vec<f64>, Vec<u32>) {
    let wh = (width * height).max(1);
    let mut zbuf = vec![f64::INFINITY; wh];
    let mut tbuf = vec![NO_TRI; wh];
    rasterize_depth_tris(
        projected,
        triangles,
        width,
        height,
        DepthRasterConfig::DEFAULT,
        &mut zbuf,
        Some(&mut tbuf),
    );
    (zbuf, tbuf)
}

/// Allocate and rasterize an `f32` depth buffer with an explicit [`DepthRasterConfig`].
pub fn rasterize_zbuf_f32_with_config(
    projected: &[Option<[f64; 3]>],
    triangles: &[[u32; 3]],
    width: usize,
    height: usize,
    cfg: DepthRasterConfig,
) -> Vec<f32> {
    let Some(wh) = width.checked_mul(height) else {
        return Vec::new();
    };
    if wh == 0 {
        return Vec::new();
    }
    let mut zbuf = vec![f64::INFINITY; wh];
    rasterize_depth_tris(projected, triangles, width, height, cfg, &mut zbuf, None);
    zbuf.into_iter().map(|z| z as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closer_triangle_occludes_farther_and_records_tri_id() {
        let proj = vec![
            // Far triangle at z = 4.0 covering [2, 14] x [2, 14]
            Some([2.0, 2.0, 4.0]),
            Some([14.0, 2.0, 4.0]),
            Some([2.0, 14.0, 4.0]),
            // Near triangle at z = 2.0 covering [4, 10] x [4, 10]
            Some([4.0, 4.0, 2.0]),
            Some([10.0, 4.0, 2.0]),
            Some([4.0, 10.0, 2.0]),
        ];
        let tris = vec![[0, 1, 2], [3, 4, 5]];
        let (zbuf, tbuf) = rasterize_zbuf_with_tri_id(&proj, &tris, 16, 16);

        // Inside near triangle -> z = 2.0, tri 1
        let idx_near = 5 * 16 + 5;
        assert!((zbuf[idx_near] - 2.0).abs() < 1e-12);
        assert_eq!(tbuf[idx_near], 1);

        // Inside far only -> z = 4.0, tri 0
        let idx_far = 3 * 16 + 3;
        assert!((zbuf[idx_far] - 4.0).abs() < 1e-12);
        assert_eq!(tbuf[idx_far], 0);

        // Outside both -> infinity, NO_TRI
        let idx_bg = 15 * 16 + 15;
        assert!(zbuf[idx_bg].is_infinite());
        assert_eq!(tbuf[idx_bg], NO_TRI);
    }

    #[test]
    fn perspective_correct_depth_matches_harmonic_interpolation() {
        // Right triangle with z0 = 1.0, z1 = 3.0, z2 = 1.0.
        // At centroid (w0 = w1 = w2 = 1/3), 1/z = (1 + 1/3 + 1)/3 = 7/9 => z = 9/7.
        let proj = vec![
            Some([0.0, 0.0, 1.0]),
            Some([9.0, 0.0, 3.0]),
            Some([0.0, 9.0, 1.0]),
        ];
        let zbuf = rasterize_zbuf_f64(&proj, &[[0, 1, 2]], 10, 10);
        // Pixel (2, 2) has center (2.5, 2.5): w1 = 2.5/9, w2 = 2.5/9, w0 = 4/9.
        let expected_iz = (4.0 / 9.0) * 1.0 + (2.5 / 9.0) * (1.0 / 3.0) + (2.5 / 9.0) * 1.0;
        let expected_z = 1.0 / expected_iz;
        assert!((zbuf[2 * 10 + 2] - expected_z).abs() < 1e-12);
    }
}
