//! Spatial/stencil and UV-pullback kernel fusion compiler.
//!
//! Extends [`crate::fusion`] so a spatial sampling stage (affine UV pullback / resample,
//! separable 1D box stencil, or rectangular feather crop) fuses directly with any trailing
//! chain of pointwise [`PixelOp`]s into a single OpenCL-safe WGSL compute shader via
//! [`crate::ir::Graph`]. This eliminates the intermediate full-frame `Rgba32Float` VRAM
//! round-trip between transform/blur/crop and color grading while preserving algebraic
//! simplification, CSE, and color-gauge cancellation (`linear_to_srgb ∘ srgb_to_linear → id`).

use crate::dual::Dual;
use crate::egraph::{EGraphLimits, Homography3};
use crate::fusion::{
    apply_rgb_op, eval_chain_at, eval_fused_at, CoordCtx, FusedShader, OpKind, PixelOp,
    FUSED_HELPERS, FUSED_LUT1D_HELPERS,
};
use crate::ir::Graph;

/// Maximum anisotropy ratio (`rho = sqrt(lambda_max / lambda_min)`) sampled by Heckbert EWA.
pub const EWA_MAX_ANISOTROPY: f32 = 8.0;

/// Riemannian pullback metric tensor `G = J^T J` of a 2D UV pullback `φ(x, y) = (u, v)`.
///
/// Given Jacobian `J = ∂(u, v) / ∂(x, y) = [[ux, uy], [vx, vy]]`, `G = [[a, b], [b, c]]` is
/// symmetric positive semi-definite with eigenvalues `lambda_max >= lambda_min >= 0`, mipmap level
/// `l = 0.5 * log2(max(lambda_min, 1))`, and anisotropy ratio `rho = min(sqrt(lambda_max /
/// lambda_min), 8)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PullbackMetric {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub lambda_max: f32,
    pub lambda_min: f32,
    pub mip_level: f32,
    pub anisotropy: f32,
    /// Unit screen-space eigenvector corresponding to `lambda_max`.
    pub v_max: [f32; 2],
    /// Pushforward major axis `J * v_max` in source UV pixels (length `sqrt(lambda_max)`).
    pub major_uv: [f32; 2],
    /// Pushforward minor axis `J * v_min` in source UV pixels (length `sqrt(lambda_min)`).
    pub minor_uv: [f32; 2],
}

impl PullbackMetric {
    /// Compute the exact pullback metric `G = J^T J` and its eigendecomposition from the `2×2`
    /// Jacobian `j = [[du/dx, du/dy], [dv/dx, dv/dy]]`.
    pub fn from_jacobian(j: [[f32; 2]; 2]) -> Self {
        let [ux, uy] = j[0];
        let [vx, vy] = j[1];
        if !(ux.is_finite() && uy.is_finite() && vx.is_finite() && vy.is_finite()) {
            return Self {
                a: 1.0,
                b: 0.0,
                c: 1.0,
                lambda_max: 1.0,
                lambda_min: 1.0,
                mip_level: 0.0,
                anisotropy: 1.0,
                v_max: [1.0, 0.0],
                major_uv: [1.0, 0.0],
                minor_uv: [0.0, 1.0],
            };
        }
        let scale = ux.abs().max(uy.abs()).max(vx.abs()).max(vy.abs());
        if scale == 0.0 {
            return Self {
                a: 0.0,
                b: 0.0,
                c: 0.0,
                lambda_max: 0.0,
                lambda_min: 0.0,
                mip_level: 0.0,
                anisotropy: 1.0,
                v_max: [1.0, 0.0],
                major_uv: [0.0, 0.0],
                minor_uv: [0.0, 0.0],
            };
        }
        // Prescale to unit peak magnitude so `a, b, c` lie in `[-2, 2]` and `diff^2 + b^2` /
        // eigenvector norms never overflow or lose scale invariance across the full `f32` range.
        let inv_s = 1.0 / scale;
        let (sux, suy, svx, svy) = (ux * inv_s, uy * inv_s, vx * inv_s, vy * inv_s);
        let sa = sux * sux + svx * svx;
        let sb = sux * suy + svx * svy;
        let sc = suy * suy + svy * svy;
        let half_tr = 0.5 * (sa + sc);
        let diff = 0.5 * (sa - sc);
        let disc = (diff * diff + sb * sb).sqrt();
        let sl_max = (half_tr + disc).max(0.0);
        let sl_min = (half_tr - disc).max(0.0);
        let sigma_max = scale * sl_max.sqrt();
        let sigma_min = scale * sl_min.sqrt();
        let s2 = scale * scale;
        let a = sa * s2;
        let b = sb * s2;
        let c = sc * s2;
        let lambda_max = sigma_max * sigma_max;
        let lambda_min = sigma_min * sigma_min;
        let mip_level = sigma_min.max(1.0).log2();
        let anisotropy = if sl_min <= 1e-8 * sl_max {
            EWA_MAX_ANISOTROPY
        } else {
            (sl_max / sl_min).sqrt().clamp(1.0, EWA_MAX_ANISOTROPY)
        };
        let v_max = if sb.abs() > 1e-10 * (sa + sc) {
            let e1 = [sl_max - sc, sb];
            let e2 = [sb, sl_max - sa];
            let n1 = e1[0] * e1[0] + e1[1] * e1[1];
            let n2 = e2[0] * e2[0] + e2[1] * e2[1];
            let chosen = if n1 >= n2 { e1 } else { e2 };
            let inv = 1.0
                / (chosen[0] * chosen[0] + chosen[1] * chosen[1])
                    .max(1e-20)
                    .sqrt();
            [chosen[0] * inv, chosen[1] * inv]
        } else if sa >= sc {
            [1.0, 0.0]
        } else {
            [0.0, 1.0]
        };
        let v_min = [-v_max[1], v_max[0]];
        let major_uv = [ux * v_max[0] + uy * v_max[1], vx * v_max[0] + vy * v_max[1]];
        let minor_uv = [ux * v_min[0] + uy * v_min[1], vx * v_min[0] + vy * v_min[1]];
        Self {
            a,
            b,
            c,
            lambda_max,
            lambda_min,
            mip_level,
            anisotropy,
            v_max,
            major_uv,
            minor_uv,
        }
    }

    /// Analytic projective Jacobian and pullback metric of a `PGL(3)` [`Homography3`] at `(x, y)`.
    pub fn from_homography_at(h: &Homography3, x: f32, y: f32) -> Option<Self> {
        let w = h.m[2][0] * x + h.m[2][1] * y + h.m[2][2];
        if w.abs() <= 1e-6 {
            return None;
        }
        let inv_w = 1.0 / w;
        let u = (h.m[0][0] * x + h.m[0][1] * y + h.m[0][2]) * inv_w;
        let v = (h.m[1][0] * x + h.m[1][1] * y + h.m[1][2]) * inv_w;
        let ux = (h.m[0][0] - u * h.m[2][0]) * inv_w;
        let uy = (h.m[0][1] - u * h.m[2][1]) * inv_w;
        let vx = (h.m[1][0] - v * h.m[2][0]) * inv_w;
        let vy = (h.m[1][1] - v * h.m[2][1]) * inv_w;
        Some(Self::from_jacobian([[ux, uy], [vx, vy]]))
    }

    /// Forward-mode [`Dual`] AD pullback metric for any smooth UV map `φ(x, y) = (u, v)`
    /// (e.g. lens distortion, projective warps, or procedural distortions).
    pub fn from_dual_map<F: Fn([Dual; 2]) -> [Dual; 2]>(map: F, x: f32, y: f32) -> Self {
        let dx = map([Dual::variable(x), Dual::constant(y)]);
        let dy = map([Dual::constant(x), Dual::variable(y)]);
        Self::from_jacobian([[dx[0].deriv, dy[0].deriv], [dx[1].deriv, dy[1].deriv]])
    }

    /// True when the pullback does not minify along any direction (`lambda_max <= 1 + 1e-4`), so
    /// EWA reduces identically to standard single-tap bilinear sampling.
    #[inline]
    pub fn is_unit_or_magnifying(&self) -> bool {
        self.lambda_max <= 1.0 + 1e-4
    }
}

/// Structural signature of a fusible spatial entry stage (part of the GPU pipeline cache key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpatialEntry {
    /// Inverse affine UV pullback with bilinear sampling, output rect bounds, and opacity scale.
    Pullback,
    /// Inverse projective `PGL(3)` `3x3` homography UV pullback with bilinear sampling.
    Homography,
    /// Inverse projective `PGL(3)` `3x3` homography UV pullback with Riemannian pullback-metric
    /// (`G = J^T J`) anisotropic Heckbert EWA filtering (reduces identically to bilinear at unit
    /// scale `lambda_max <= 1`).
    HomographyEwa,
    /// Separable 1D box stencil (`2r + 1` taps) along X (`vertical = false`) or Y (`vertical = true`).
    BoxStencil { vertical: bool, repeat: bool },
    /// Axis-aligned rectangular feather crop.
    Crop,
}

impl SpatialEntry {
    /// Number of leading `vec4<f32>` uniform slots consumed by this spatial entry.
    pub const fn vec4s(self) -> usize {
        match self {
            Self::Pullback => 3,
            Self::Homography | Self::HomographyEwa => 4,
            Self::BoxStencil { .. } => 1,
            Self::Crop => 2,
        }
    }
}

/// Complete GPU pipeline cache key for a fused spatial + pointwise chain.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpatialSignature {
    pub entry: SpatialEntry,
    pub tail: Vec<OpKind>,
}

impl SpatialSignature {
    /// Total `vec4<f32>` uniform slots required by this signature (at least 1).
    pub fn param_vec4s(&self) -> usize {
        let tail_slots: usize = self.tail.iter().map(|k| k.vec4s()).sum();
        (self.entry.vec4s() + tail_slots).max(1)
    }
}

/// Runtime parameters of a fusible spatial entry stage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpatialOp {
    /// Inverse affine `dst -> src` (`[a, b, c, d, e, f]`), output rect `[x0, x1, y0, y1]`,
    /// alpha scale `opacity`, and whether the inverse map is non-singular (`valid`).
    Pullback {
        inv: [f32; 6],
        rect: [u32; 4],
        opacity: f32,
        valid: bool,
    },
    /// Inverse projective `3x3` homography (`PGL(3)`) `dst -> src`, output rect `[x0, x1, y0, y1]`,
    /// alpha scale `opacity`, validity flag, and whether `rect` covers the entire frame (no interior
    /// clipping, enabling exact `PGL(3)` composition with subsequent pullbacks).
    Homography {
        h: Homography3,
        rect: [u32; 4],
        opacity: f32,
        valid: bool,
        full_rect: bool,
    },
    /// Inverse projective `3x3` homography (`PGL(3)`) with Riemannian pullback metric tensor
    /// (`G = J^T J`) anisotropic Heckbert EWA filtering.
    HomographyEwa {
        h: Homography3,
        rect: [u32; 4],
        opacity: f32,
        valid: bool,
        full_rect: bool,
    },
    /// Separable 1D box blur pass with integer radius `radius`.
    BoxStencil {
        radius: u32,
        vertical: bool,
        repeat: bool,
    },
    /// Rectangular feather crop in output pixels.
    Crop {
        x0: f32,
        x1: f32,
        y0: f32,
        y1: f32,
        feather: f32,
    },
}

impl SpatialOp {
    pub const fn entry(&self) -> SpatialEntry {
        match *self {
            Self::Pullback { .. } => SpatialEntry::Pullback,
            Self::Homography { .. } => SpatialEntry::Homography,
            Self::HomographyEwa { .. } => SpatialEntry::HomographyEwa,
            Self::BoxStencil {
                vertical, repeat, ..
            } => SpatialEntry::BoxStencil { vertical, repeat },
            Self::Crop { .. } => SpatialEntry::Crop,
        }
    }

    /// Append this spatial op's leading `vec4<f32>` uniform slots into `out`.
    pub fn pack(&self, out: &mut Vec<[f32; 4]>) {
        match *self {
            Self::Pullback {
                inv,
                rect,
                opacity,
                valid,
            } => {
                out.push([inv[0], inv[1], inv[2], inv[3]]);
                out.push([inv[4], inv[5], opacity, if valid { 1.0 } else { 0.0 }]);
                out.push([
                    rect[0] as f32,
                    rect[1] as f32,
                    rect[2] as f32,
                    rect[3] as f32,
                ]);
            }
            Self::Homography {
                h,
                rect,
                opacity,
                valid,
                ..
            }
            | Self::HomographyEwa {
                h,
                rect,
                opacity,
                valid,
                ..
            } => {
                out.push([h.m[0][0], h.m[0][1], h.m[0][2], h.m[1][0]]);
                out.push([h.m[1][1], h.m[1][2], h.m[2][0], h.m[2][1]]);
                out.push([h.m[2][2], opacity, if valid { 1.0 } else { 0.0 }, 0.0]);
                out.push([
                    rect[0] as f32,
                    rect[1] as f32,
                    rect[2] as f32,
                    rect[3] as f32,
                ]);
            }
            Self::BoxStencil { radius, .. } => {
                out.push([radius as f32, 0.0, 0.0, 0.0]);
            }
            Self::Crop {
                x0,
                x1,
                y0,
                y1,
                feather,
            } => {
                out.push([x0, x1, y0, y1]);
                out.push([feather, 0.0, 0.0, 0.0]);
            }
        }
    }
}

/// Pack a spatial entry followed by pointwise `tail` ops into uniform `vec4<f32>` slots matching
/// [`compile_spatial`].
pub fn pack_spatial_params(spatial: &SpatialOp, tail: &[PixelOp]) -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    spatial.pack(&mut out);
    for op in tail {
        op.pack(&mut out);
    }
    if out.is_empty() {
        out.push([0.0; 4]);
    }
    out
}

const PULLBACK_HELPERS: &str = r#"fn ld_or_clear(p: vec2<i32>, s: vec2<i32>) -> vec4<f32> {
    if p.x < 0 || p.y < 0 || p.x >= s.x || p.y >= s.y {
        return vec4(0.0);
    }
    return textureLoad(src, p, 0);
}

fn sample_bilinear(x: f32, y: f32, s: vec2<i32>) -> vec4<f32> {
    let fx = x - 0.5;
    let fy = y - 0.5;
    let x0 = floor(fx);
    let y0 = floor(fy);
    let tx = fx - x0;
    let ty = fy - y0;
    let i = vec2<i32>(i32(x0), i32(y0));
    let a = ld_or_clear(i, s);
    let b = ld_or_clear(i + vec2(1, 0), s);
    let c = ld_or_clear(i + vec2(0, 1), s);
    let d = ld_or_clear(i + vec2(1, 1), s);
    let top = a + (b - a) * tx;
    let bot = c + (d - c) * tx;
    return top + (bot - top) * ty;
}
"#;

const EWA_PULLBACK_HELPERS: &str = r#"fn ld_or_clear(p: vec2<i32>, s: vec2<i32>) -> vec4<f32> {
    if p.x < 0 || p.y < 0 || p.x >= s.x || p.y >= s.y {
        return vec4(0.0);
    }
    return textureLoad(src, p, 0);
}

fn sample_bilinear(x: f32, y: f32, s: vec2<i32>) -> vec4<f32> {
    let fx = x - 0.5;
    let fy = y - 0.5;
    let x0 = floor(fx);
    let y0 = floor(fy);
    let tx = fx - x0;
    let ty = fy - y0;
    let i = vec2<i32>(i32(x0), i32(y0));
    let a = ld_or_clear(i, s);
    let b = ld_or_clear(i + vec2(1, 0), s);
    let c = ld_or_clear(i + vec2(0, 1), s);
    let d = ld_or_clear(i + vec2(1, 1), s);
    let top = a + (b - a) * tx;
    let bot = c + (d - c) * tx;
    return top + (bot - top) * ty;
}

// Heckbert Elliptical Weighted Average (EWA) driven by the Riemannian pullback metric tensor
// G = J^T J. Reduces identically to `sample_bilinear(uu, vv, s)` at unit/magnifying scale
// (`lambda_max <= 1 + 1e-4`), and otherwise evaluates energy-normalized Gaussian taps along
// the principal pushforward ellipse axes `(major_uv, minor_uv)` with anisotropy clamped to 8.
fn sample_ewa(uu: f32, vv: f32, ux: f32, uy: f32, vx: f32, vy: f32, s: vec2<i32>) -> vec4<f32> {
    let scale = max(max(abs(ux), abs(uy)), max(abs(vx), abs(vy)));
    if !(scale > 0.0) || scale > 3.4e38 {
        return sample_bilinear(uu, vv, s);
    }
    let inv_s = 1.0 / scale;
    let sux = ux * inv_s;
    let suy = uy * inv_s;
    let svx = vx * inv_s;
    let svy = vy * inv_s;
    let sa = sux * sux + svx * svx;
    let sb = sux * suy + svx * svy;
    let sc = suy * suy + svy * svy;
    let half_tr = 0.5 * (sa + sc);
    let diff = 0.5 * (sa - sc);
    let disc = sqrt(diff * diff + sb * sb);
    let sl_max = max(half_tr + disc, 0.0);
    let sl_min = max(half_tr - disc, 0.0);
    let sigma_maj = scale * sqrt(sl_max);
    let sigma_min = scale * sqrt(sl_min);
    if sigma_maj <= 1.00005 {
        return sample_bilinear(uu, vv, s);
    }
    var vmax = vec2<f32>(1.0, 0.0);
    if abs(sb) > 1e-10 * (sa + sc) {
        let e1 = vec2<f32>(sl_max - sc, sb);
        let e2 = vec2<f32>(sb, sl_max - sa);
        let n1 = dot(e1, e1);
        let n2 = dot(e2, e2);
        let chosen = select(e2, e1, n1 >= n2);
        vmax = chosen * (1.0 / sqrt(max(dot(chosen, chosen), 1e-20)));
    } else if sc > sa {
        vmax = vec2<f32>(0.0, 1.0);
    }
    let vmin = vec2<f32>(-vmax.y, vmax.x);
    let major_uv = vec2<f32>(ux * vmax.x + uy * vmax.y, vx * vmax.x + vy * vmax.y);
    let minor_uv = vec2<f32>(ux * vmin.x + uy * vmin.y, vx * vmin.x + vy * vmin.y);
    let n_maj = i32(clamp(ceil(sigma_maj), 1.0, 8.0));
    let n_min = i32(clamp(ceil(sigma_min), 1.0, 4.0));
    var acc = vec4<f32>(0.0);
    var wsum = 0.0;
    for (var j = 0; j < n_min; j++) {
        var tj = 0.0;
        if n_min > 1 {
            tj = (f32(j) + 0.5) / f32(n_min) - 0.5;
        }
        for (var i = 0; i < n_maj; i++) {
            var ti = 0.0;
            if n_maj > 1 {
                ti = (f32(i) + 0.5) / f32(n_maj) - 0.5;
            }
            let r2 = ti * ti + tj * tj;
            if r2 > 0.25 {
                continue;
            }
            let w = exp(-2.0 * r2);
            let pos = vec2<f32>(uu, vv) + major_uv * ti + minor_uv * tj;
            acc += sample_bilinear(pos.x, pos.y, s) * w;
            wsum += w;
        }
    }
    return acc * (1.0 / max(wsum, 1e-8));
}
"#;

/// Compile a [`SpatialSignature`] (`entry` + trailing pointwise `tail` ops) into a single
/// OpenCL-safe WGSL compute shader with entry point `fused` matching `kerf_gpu::kernel_layout`.
pub fn compile_spatial(sig: &SpatialSignature) -> FusedShader {
    let vec4s = sig.param_vec4s();
    let entry_slots = sig.entry.vec4s();
    let all_rgb = sig.tail.iter().all(|k| k.rgb_only());
    let has_lut = sig
        .tail
        .iter()
        .any(|k| matches!(k, OpKind::ToneLut1D { .. }));

    let (graph, roots) = if all_rgb {
        Graph::trace(|| {
            let mut cursor = entry_slots;
            let coord = CoordCtx {
                px: [Graph::input("f32(id.x)"), Graph::input("f32(id.y)")],
                size: [Graph::input("f32(size.x)"), Graph::input("f32(size.y)")],
            };
            let mut c = [
                Graph::input("c.x"),
                Graph::input("c.y"),
                Graph::input("c.z"),
            ];
            let mut prev_lumetri = false;
            for &kind in &sig.tail {
                let is_lumetri = matches!(kind, OpKind::Lumetri { .. });
                c = apply_rgb_op(c, kind, coord, prev_lumetri && is_lumetri, &[], || {
                    let slot = cursor;
                    cursor += 1;
                    [
                        Graph::input(format!("u.p[{slot}u].x")),
                        Graph::input(format!("u.p[{slot}u].y")),
                        Graph::input(format!("u.p[{slot}u].z")),
                        Graph::input(format!("u.p[{slot}u].w")),
                    ]
                });
                prev_lumetri = is_lumetri;
            }
            vec![c[0], c[1], c[2]]
        })
    } else {
        Graph::trace(|| {
            let mut cursor = entry_slots;
            let coord = CoordCtx {
                px: [Graph::input("f32(id.x)"), Graph::input("f32(id.y)")],
                size: [Graph::input("f32(size.x)"), Graph::input("f32(size.y)")],
            };
            let q = [
                Graph::input("q.x"),
                Graph::input("q.y"),
                Graph::input("q.z"),
                Graph::input("q.w"),
            ];
            let out = eval_chain_at(q, &sig.tail, coord, &[], || {
                let slot = cursor;
                cursor += 1;
                [
                    Graph::input(format!("u.p[{slot}u].x")),
                    Graph::input(format!("u.p[{slot}u].y")),
                    Graph::input(format!("u.p[{slot}u].z")),
                    Graph::input(format!("u.p[{slot}u].w")),
                ]
            });
            out.to_vec()
        })
    };

    let (graph, roots) = graph.saturate_egraph(&roots, EGraphLimits::default());
    let (body, exprs, stats) = graph.emit_wgsl_body(&roots, "    ");

    let extra_helpers = match sig.entry {
        SpatialEntry::Pullback | SpatialEntry::Homography => PULLBACK_HELPERS,
        SpatialEntry::HomographyEwa => EWA_PULLBACK_HELPERS,
        SpatialEntry::BoxStencil { .. } | SpatialEntry::Crop => "",
    };
    let lut_helpers = if has_lut { FUSED_LUT1D_HELPERS } else { "" };

    let prologue = match sig.entry {
        SpatialEntry::Pullback => r#"    let s = vec2<i32>(size);
    let fx = f32(id.x);
    let fy = f32(id.y);
    var q = vec4(0.0);
    if u.p[1u].w != 0.0 && fx >= u.p[2u].x && fx < u.p[2u].y && fy >= u.p[2u].z && fy < u.p[2u].w {
        let pc = vec2<f32>(id.xy) + vec2(0.5, 0.5);
        let uu = u.p[0u].x * pc.x + u.p[0u].z * pc.y + u.p[1u].x;
        let vv = u.p[0u].y * pc.x + u.p[0u].w * pc.y + u.p[1u].y;
        if uu >= -1.0 && vv >= -1.0 && uu <= f32(s.x) + 1.0 && vv <= f32(s.y) + 1.0 {
            q = sample_bilinear(uu, vv, s) * u.p[1u].z;
        }
    }
"#
        .to_owned(),
        SpatialEntry::Homography => r#"    let s = vec2<i32>(size);
    let fx = f32(id.x);
    let fy = f32(id.y);
    var q = vec4(0.0);
    if u.p[2u].z != 0.0 && fx >= u.p[3u].x && fx < u.p[3u].y && fy >= u.p[3u].z && fy < u.p[3u].w {
        let pc = vec2<f32>(id.xy) + vec2(0.5, 0.5);
        let hw = u.p[1u].z * pc.x + u.p[1u].w * pc.y + u.p[2u].x;
        if abs(hw) > 1e-6 {
            let inv_w = 1.0 / hw;
            let uu = (u.p[0u].x * pc.x + u.p[0u].y * pc.y + u.p[0u].z) * inv_w;
            let vv = (u.p[0u].w * pc.x + u.p[1u].x * pc.y + u.p[1u].y) * inv_w;
            if uu >= -1.0 && vv >= -1.0 && uu <= f32(s.x) + 1.0 && vv <= f32(s.y) + 1.0 {
                q = sample_bilinear(uu, vv, s) * u.p[2u].y;
            }
        }
    }
"#
        .to_owned(),
        SpatialEntry::HomographyEwa => r#"    let s = vec2<i32>(size);
    let fx = f32(id.x);
    let fy = f32(id.y);
    var q = vec4(0.0);
    if u.p[2u].z != 0.0 && fx >= u.p[3u].x && fx < u.p[3u].y && fy >= u.p[3u].z && fy < u.p[3u].w {
        let pc = vec2<f32>(id.xy) + vec2(0.5, 0.5);
        let hw = u.p[1u].z * pc.x + u.p[1u].w * pc.y + u.p[2u].x;
        if abs(hw) > 1e-6 {
            let inv_w = 1.0 / hw;
            let uu = (u.p[0u].x * pc.x + u.p[0u].y * pc.y + u.p[0u].z) * inv_w;
            let vv = (u.p[0u].w * pc.x + u.p[1u].x * pc.y + u.p[1u].y) * inv_w;
            if uu >= -1.0 && vv >= -1.0 && uu <= f32(s.x) + 1.0 && vv <= f32(s.y) + 1.0 {
                let ux = (u.p[0u].x - uu * u.p[1u].z) * inv_w;
                let uy = (u.p[0u].y - uu * u.p[1u].w) * inv_w;
                let vx = (u.p[0u].w - vv * u.p[1u].z) * inv_w;
                let vy = (u.p[1u].x - vv * u.p[1u].w) * inv_w;
                q = sample_ewa(uu, vv, ux, uy, vx, vy, s) * u.p[2u].y;
            }
        }
    }
"#
        .to_owned(),
        SpatialEntry::BoxStencil { vertical, repeat } => {
            let axis_n = if vertical { "s.y" } else { "s.x" };
            let axis_x = if vertical { "coord.y" } else { "coord.x" };
            let tap = if vertical {
                "vec2<i32>(coord.x, j)"
            } else {
                "vec2<i32>(j, coord.y)"
            };
            let loop_body = if repeat {
                format!(
                    "        let j = clamp(i, 0, n - 1);\n        acc += textureLoad(src, {tap}, 0);\n"
                )
            } else {
                format!(
                    "        if i >= 0 && i < n {{\n            let j = i;\n            acc += textureLoad(src, {tap}, 0);\n        }}\n"
                )
            };
            format!(
                "    let s = vec2<i32>(size);\n    let r = i32(u.p[0u].x);\n    let n = {axis_n};\n    let x = {axis_x};\n    var acc = vec4(0.0);\n    for (var i = x - r; i <= x + r; i++) {{\n{loop_body}    }}\n    let q = acc * (1.0 / f32(2 * r + 1));\n"
            )
        }
        SpatialEntry::Crop => r#"    let pc = vec2<f32>(id.xy) + vec2(0.5, 0.5);
    let d = min(min(pc.x - u.p[0u].x, u.p[0u].y - pc.x), min(pc.y - u.p[0u].z, u.p[0u].w - pc.y));
    let fe = u.p[1u].x;
    var ca: f32;
    if fe > 0.0 {
        ca = clamp(d / fe, 0.0, 1.0);
    } else {
        ca = clamp(d + 0.5, 0.0, 1.0);
    }
    let o = textureLoad(src, coord, 0);
    let q = select(o, o * ca, ca < 1.0);
"#
        .to_owned(),
    };

    let store = if sig.tail.is_empty() {
        "    textureStore(dst, coord, q);\n".to_owned()
    } else if all_rgb {
        format!(
            "    if q.a <= 1e-6 {{\n        textureStore(dst, coord, q);\n        return;\n    }}\n    let c = q.rgb / q.a;\n{body}    textureStore(dst, coord, vec4({} * q.a, {} * q.a, {} * q.a, q.a));\n",
            exprs[0], exprs[1], exprs[2]
        )
    } else {
        format!(
            "{body}    textureStore(dst, coord, vec4({}, {}, {}, {}));\n",
            exprs[0], exprs[1], exprs[2], exprs[3]
        )
    };

    let wgsl = format!(
        "struct U {{\n    p: array<vec4<f32>, {vec4s}>,\n}};\n\n@group(0) @binding(0) var<uniform> u: U;\n@group(0) @binding(1) var src: texture_2d<f32>;\n@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;\n@group(0) @binding(3) var aux: texture_2d<f32>;\n\n{FUSED_HELPERS}{lut_helpers}{extra_helpers}\n@compute @workgroup_size(16, 16)\nfn fused(@builtin(global_invocation_id) id: vec3<u32>) {{\n    let size = textureDimensions(dst);\n    if id.x >= size.x || id.y >= size.y {{\n        return;\n    }}\n    let coord = vec2<i32>(id.xy);\n{prologue}{store}}}\n"
    );

    FusedShader {
        wgsl,
        param_vec4s: vec4s,
        stats,
    }
}

// ------------------------------------------------------------------------- CPU reference evaluator

fn load_or_clear(src: &[[f32; 4]], w: usize, h: usize, x: i32, y: i32) -> [f32; 4] {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        [0.0; 4]
    } else {
        src[y as usize * w + x as usize]
    }
}

fn sample_bilinear_cpu(src: &[[f32; 4]], w: usize, h: usize, x: f32, y: f32) -> [f32; 4] {
    if w == 0 || h == 0 || !x.is_finite() || !y.is_finite() {
        return [0.0; 4];
    }
    let fx = x - 0.5;
    let fy = y - 0.5;
    if fx < -1.0 || fy < -1.0 || fx >= w as f32 || fy >= h as f32 {
        return [0.0; 4];
    }
    let x0 = fx.floor();
    let y0 = fy.floor();
    let tx = fx - x0;
    let ty = fy - y0;
    let ix = x0 as i32;
    let iy = y0 as i32;
    let a = load_or_clear(src, w, h, ix, iy);
    let b = load_or_clear(src, w, h, ix + 1, iy);
    let c = load_or_clear(src, w, h, ix, iy + 1);
    let d = load_or_clear(src, w, h, ix + 1, iy + 1);
    std::array::from_fn(|k| {
        let top = a[k] + (b[k] - a[k]) * tx;
        let bot = c[k] + (d[k] - c[k]) * tx;
        top + (bot - top) * ty
    })
}

/// Evaluate Heckbert Elliptical Weighted Average (EWA) around source pixel coordinate `(uu, vv)`
/// (where pixel `(0, 0)` center is `(0.5, 0.5)`) using the Riemannian pullback metric `G = J^T J`,
/// passing each tap's source pixel `(px, py)` and normalized principal-axis coordinates `(ti, tj)`
/// (`ti^2 + tj^2 <= 0.25`) so callers can evaluate exact tangent-plane quantities such as
/// predicted depth `z_pred`.
///
/// - Reduces **identically** to `tap(uu, vv, 0.0, 0.0)` when `metric.is_unit_or_magnifying()`.
/// - Returning `None` from `tap` cleanly omits masked or depth-occluded samples without bleeding
///   across silhouette edges; if every off-center elliptical tap is rejected, falls back to
///   `tap(uu, vv, 0.0, 0.0)`.
pub fn sample_ewa_taps<const N: usize>(
    uu: f32,
    vv: f32,
    metric: &PullbackMetric,
    mut tap: impl FnMut(f32, f32, f32, f32) -> Option<[f64; N]>,
) -> Option<[f64; N]> {
    if !(uu.is_finite() && vv.is_finite()) {
        return None;
    }
    if !(metric.major_uv[0].is_finite()
        && metric.major_uv[1].is_finite()
        && metric.minor_uv[0].is_finite()
        && metric.minor_uv[1].is_finite())
        || metric.lambda_max.is_nan()
        || metric.lambda_min.is_nan()
        || metric.is_unit_or_magnifying()
    {
        return tap(uu, vv, 0.0, 0.0);
    }
    let sigma_maj = metric.major_uv[0].hypot(metric.major_uv[1]);
    let sigma_min = metric.minor_uv[0].hypot(metric.minor_uv[1]);
    if !(sigma_maj.is_finite() && sigma_min.is_finite()) {
        return tap(uu, vv, 0.0, 0.0);
    }
    let n_maj = sigma_maj.max(0.0).ceil().clamp(1.0, 8.0) as i32;
    let n_min = sigma_min.max(0.0).ceil().clamp(1.0, 4.0) as i32;
    let mut acc = [0.0f64; N];
    let mut wsum = 0.0f64;
    for j in 0..n_min {
        let tj = if n_min > 1 {
            (j as f32 + 0.5) / n_min as f32 - 0.5
        } else {
            0.0
        };
        for i in 0..n_maj {
            let ti = if n_maj > 1 {
                (i as f32 + 0.5) / n_maj as f32 - 0.5
            } else {
                0.0
            };
            let r2 = ti * ti + tj * tj;
            if r2 > 0.25 {
                continue;
            }
            let px = uu + metric.major_uv[0] * ti + metric.minor_uv[0] * tj;
            let py = vv + metric.major_uv[1] * ti + metric.minor_uv[1] * tj;
            if !(px.is_finite() && py.is_finite()) {
                continue;
            }
            if let Some(sample) = tap(px, py, ti, tj) {
                let wt = f64::from((-2.0 * r2).exp());
                for k in 0..N {
                    acc[k] += sample[k] * wt;
                }
                wsum += wt;
            }
        }
    }
    if wsum > 1e-12 {
        let inv = 1.0 / wsum;
        Some(acc.map(|v| v * inv))
    } else {
        tap(uu, vv, 0.0, 0.0)
    }
}

/// Evaluate Heckbert Elliptical Weighted Average (EWA) around `(uu, vv)` using `metric`.
/// Wrapper around [`sample_ewa_taps`] for callers that do not need `(ti, tj)`.
pub fn sample_ewa_with<const N: usize>(
    uu: f32,
    vv: f32,
    metric: &PullbackMetric,
    mut tap: impl FnMut(f32, f32) -> Option<[f64; N]>,
) -> Option<[f64; N]> {
    sample_ewa_taps(uu, vv, metric, |px, py, _, _| tap(px, py))
}

fn sample_ewa_cpu(
    src: &[[f32; 4]],
    w: usize,
    h: usize,
    uu: f32,
    vv: f32,
    metric: &PullbackMetric,
) -> [f32; 4] {
    if !(uu.is_finite() && vv.is_finite()) {
        return [0.0; 4];
    }
    if !(metric.major_uv[0].is_finite()
        && metric.major_uv[1].is_finite()
        && metric.minor_uv[0].is_finite()
        && metric.minor_uv[1].is_finite())
        || metric.lambda_max.is_nan()
        || metric.lambda_min.is_nan()
        || metric.is_unit_or_magnifying()
    {
        return sample_bilinear_cpu(src, w, h, uu, vv);
    }
    let sigma_maj = metric.major_uv[0].hypot(metric.major_uv[1]);
    let sigma_min = metric.minor_uv[0].hypot(metric.minor_uv[1]);
    if !(sigma_maj.is_finite() && sigma_min.is_finite()) {
        return sample_bilinear_cpu(src, w, h, uu, vv);
    }
    let n_maj = sigma_maj.max(0.0).ceil().clamp(1.0, 8.0) as i32;
    let n_min = sigma_min.max(0.0).ceil().clamp(1.0, 4.0) as i32;
    let mut acc = [0.0f32; 4];
    let mut wsum = 0.0f32;
    for j in 0..n_min {
        let tj = if n_min > 1 {
            (j as f32 + 0.5) / n_min as f32 - 0.5
        } else {
            0.0
        };
        for i in 0..n_maj {
            let ti = if n_maj > 1 {
                (i as f32 + 0.5) / n_maj as f32 - 0.5
            } else {
                0.0
            };
            let r2 = ti * ti + tj * tj;
            if r2 > 0.25 {
                continue;
            }
            let px = uu + metric.major_uv[0] * ti + metric.minor_uv[0] * tj;
            let py = vv + metric.major_uv[1] * ti + metric.minor_uv[1] * tj;
            if !(px.is_finite() && py.is_finite()) {
                continue;
            }
            let wt = (-2.0 * r2).exp();
            let s = sample_bilinear_cpu(src, w, h, px, py);
            for k in 0..4 {
                acc[k] += s[k] * wt;
            }
            wsum += wt;
        }
    }
    if wsum > 1e-8 {
        let inv = 1.0 / wsum;
        acc.map(|v| v * inv)
    } else {
        sample_bilinear_cpu(src, w, h, uu, vv)
    }
}

/// Evaluate a [`SpatialOp`] fused with a trailing slice of pointwise [`PixelOp`]s on CPU over a
/// premultiplied RGBA32F image buffer of dimensions `(w, h)`.
pub fn eval_spatial_fused(
    src: &[[f32; 4]],
    w: usize,
    h: usize,
    spatial: &SpatialOp,
    tail: &[PixelOp],
) -> Vec<[f32; 4]> {
    let mut dst = vec![[0.0f32; 4]; w * h];
    for y in 0..h {
        for x in 0..w {
            let q = match *spatial {
                SpatialOp::Pullback {
                    inv,
                    rect,
                    opacity,
                    valid,
                } => {
                    let (ux, uy) = (x as u32, y as u32);
                    if !valid || ux < rect[0] || ux >= rect[1] || uy < rect[2] || uy >= rect[3] {
                        [0.0; 4]
                    } else {
                        let pcx = x as f32 + 0.5;
                        let pcy = y as f32 + 0.5;
                        let uu = inv[0] * pcx + inv[2] * pcy + inv[4];
                        let vv = inv[1] * pcx + inv[3] * pcy + inv[5];
                        if uu < -1.0 || vv < -1.0 || uu > w as f32 + 1.0 || vv > h as f32 + 1.0 {
                            [0.0; 4]
                        } else {
                            sample_bilinear_cpu(src, w, h, uu, vv).map(|v| v * opacity)
                        }
                    }
                }
                SpatialOp::Homography {
                    h: hom,
                    rect,
                    opacity,
                    valid,
                    ..
                } => {
                    let (ux, uy) = (x as u32, y as u32);
                    if !valid || ux < rect[0] || ux >= rect[1] || uy < rect[2] || uy >= rect[3] {
                        [0.0; 4]
                    } else {
                        let pcx = x as f32 + 0.5;
                        let pcy = y as f32 + 0.5;
                        match hom.eval(pcx, pcy) {
                            Some([uu, vv])
                                if uu >= -1.0
                                    && vv >= -1.0
                                    && uu <= w as f32 + 1.0
                                    && vv <= h as f32 + 1.0 =>
                            {
                                sample_bilinear_cpu(src, w, h, uu, vv).map(|v| v * opacity)
                            }
                            _ => [0.0; 4],
                        }
                    }
                }
                SpatialOp::HomographyEwa {
                    h: hom,
                    rect,
                    opacity,
                    valid,
                    ..
                } => {
                    let (ux, uy) = (x as u32, y as u32);
                    if !valid || ux < rect[0] || ux >= rect[1] || uy < rect[2] || uy >= rect[3] {
                        [0.0; 4]
                    } else {
                        let pcx = x as f32 + 0.5;
                        let pcy = y as f32 + 0.5;
                        match (
                            hom.eval(pcx, pcy),
                            PullbackMetric::from_homography_at(&hom, pcx, pcy),
                        ) {
                            (Some([uu, vv]), Some(metric))
                                if uu >= -1.0
                                    && vv >= -1.0
                                    && uu <= w as f32 + 1.0
                                    && vv <= h as f32 + 1.0 =>
                            {
                                sample_ewa_cpu(src, w, h, uu, vv, &metric).map(|v| v * opacity)
                            }
                            _ => [0.0; 4],
                        }
                    }
                }
                SpatialOp::BoxStencil {
                    radius,
                    vertical,
                    repeat,
                } => {
                    let r = radius as i32;
                    let n = if vertical { h as i32 } else { w as i32 };
                    let pos = if vertical { y as i32 } else { x as i32 };
                    let mut acc = [0.0f32; 4];
                    for i in (pos - r)..=(pos + r) {
                        if repeat || (i >= 0 && i < n) {
                            let j = i.clamp(0, n - 1) as usize;
                            let px = if vertical {
                                src[j * w + x]
                            } else {
                                src[y * w + j]
                            };
                            for k in 0..4 {
                                acc[k] += px[k];
                            }
                        }
                    }
                    let inv = 1.0 / (2 * r + 1) as f32;
                    acc.map(|v| v * inv)
                }
                SpatialOp::Crop {
                    x0,
                    x1,
                    y0,
                    y1,
                    feather,
                } => {
                    let pcx = x as f32 + 0.5;
                    let pcy = y as f32 + 0.5;
                    let d = (pcx - x0).min(x1 - pcx).min((pcy - y0).min(y1 - pcy));
                    let ca = if feather > 0.0 {
                        (d / feather).clamp(0.0, 1.0)
                    } else {
                        (d + 0.5).clamp(0.0, 1.0)
                    };
                    let o = src[y * w + x];
                    if ca < 1.0 {
                        o.map(|v| v * ca)
                    } else {
                        o
                    }
                }
            };
            dst[y * w + x] = if tail.is_empty() {
                q
            } else {
                eval_fused_at(q, tail, [x as f32, y as f32], [w as f32, h as f32])
            };
        }
    }
    dst
}
