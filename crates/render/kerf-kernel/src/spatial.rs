//! Spatial/stencil and UV-pullback kernel fusion compiler.
//!
//! Extends [`crate::fusion`] so a spatial sampling stage (affine UV pullback / resample,
//! separable 1D box stencil, or rectangular feather crop) fuses directly with any trailing
//! chain of pointwise [`PixelOp`]s into a single OpenCL-safe WGSL compute shader via
//! [`crate::ir::Graph`]. This eliminates the intermediate full-frame `Rgba32Float` VRAM
//! round-trip between transform/blur/crop and color grading while preserving algebraic
//! simplification, CSE, and color-gauge cancellation (`linear_to_srgb ∘ srgb_to_linear → id`).

use crate::egraph::{EGraphLimits, Homography3};
use crate::fusion::{
    apply_rgb_op, eval_chain_at, eval_fused_at, CoordCtx, FusedShader, OpKind, PixelOp,
    FUSED_HELPERS, FUSED_LUT1D_HELPERS,
};
use crate::ir::Graph;

/// Structural signature of a fusible spatial entry stage (part of the GPU pipeline cache key).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpatialEntry {
    /// Inverse affine UV pullback with bilinear sampling, output rect bounds, and opacity scale.
    Pullback,
    /// Inverse projective `PGL(3)` `3x3` homography UV pullback with bilinear sampling.
    Homography,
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
            Self::Homography => 4,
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
    let fx = x - 0.5;
    let fy = y - 0.5;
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
