//! Distort effects, batch 3: CC Bender, CC Blobbylize, CC Power Pin, CC Ripple Pulse, CC Slant,
//! CC Smear, CC Split, CC Split 2, Smear and Reshape (mask driven), Twirl (Legacy), Warp (the
//! fifteen warp styles) and Detail-preserving Upscale.
//!
//! All warps are inverse mapped: every output pixel finds the source point that lands on it.
//! Pixel-sized parameters are multiplied by the buffer scale (downsampled previews).
use crate::Value;
use crate::{num, p, popup, slider, Buf, EffectCtx, EffectSpec};
use kerf_raster::{Image, Px};
use rayon::prelude::*;

fn spec(
    id: &'static str,
    name: &'static str,
    params: Vec<crate::ParamSpec>,
    render: crate::RenderFn,
) -> EffectSpec {
    EffectSpec {
        id,
        name,
        category: "Distort",
        params,
        render,
        gpu: false,
        float: true,
    }
}

// ---------------------------------------------------------------- CC Bender

// ---------------------------------------------------------------- shading helpers

// ---------------------------------------------------------------- CC Blobbylize

// ---------------------------------------------------------------- CC Power Pin

// ---------------------------------------------------------------- CC Ripple Pulse

// ---------------------------------------------------------------- CC Slant

// ---------------------------------------------------------------- CC Smear

// ---------------------------------------------------------------- CC Split / CC Split 2

// ---------------------------------------------------------------- Smear (mask based)

// ---------------------------------------------------------------- Reshape

// ---------------------------------------------------------------- Twirl (Legacy)

// ---------------------------------------------------------------- Warp

// ---------------------------------------------------------------- Detail-preserving Upscale

/// Catmull-Rom weight.
fn cubic_w(t: f64) -> f64 {
    let t = t.abs();
    if t < 1.0 {
        1.5 * t * t * t - 2.5 * t * t + 1.0
    } else if t < 2.0 {
        -0.5 * t * t * t + 2.5 * t * t - 4.0 * t + 2.0
    } else {
        0.0
    }
}

fn bicubic(img: &Image, x: f64, y: f64) -> Px {
    let fx = x - 0.5;
    let fy = y - 0.5;
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let wx = [
        cubic_w(1.0 + tx),
        cubic_w(tx),
        cubic_w(1.0 - tx),
        cubic_w(2.0 - tx),
    ];
    let wy = [
        cubic_w(1.0 + ty),
        cubic_w(ty),
        cubic_w(1.0 - ty),
        cubic_w(2.0 - ty),
    ];
    let mut o = [0.0f64; 4];
    for (j, wyj) in wy.iter().enumerate() {
        for (i, wxi) in wx.iter().enumerate() {
            let p = img.get_clamped(x0 as isize - 1 + i as isize, y0 as isize - 1 + j as isize);
            let w = wxi * wyj;
            for c in 0..4 {
                o[c] += p[c] as f64 * w;
            }
        }
    }
    let a = o[3].clamp(0.0, 1.0) as f32;
    [
        (o[0] as f32).clamp(0.0, a.max(o[0] as f32)),
        (o[1] as f32).clamp(0.0, a.max(o[1] as f32)),
        (o[2] as f32).clamp(0.0, a.max(o[2] as f32)),
        a,
    ]
}

fn upscale(ctx: &EffectCtx, mut b: Buf) -> Buf {
    let k = (ctx.params.f("scale") / 100.0).clamp(1.0, 10.0);
    if (k - 1.0).abs() < 1e-9 {
        return b;
    }
    let detail = (ctx.params.f("detail") / 100.0) as f32;
    let noise = ctx.params.f("reduceNoise") / 100.0;
    let src = if noise > 0.0 {
        kerf_raster::gaussian_blur(&b.img, noise * 1.5, noise * 1.5, true)
    } else {
        b.img.clone()
    };
    let lc = [ctx.layer_size[0] * 0.5, ctx.layer_size[1] * 0.5];
    // Alpha: Bilinear (index 0) resamples the alpha channel bilinearly, Bicubic like the colour.
    let bilinear_alpha = ctx.params.e("alpha") == 0;
    let up = |img: &Image, x: f64, y: f64| -> Px {
        let p = bicubic(img, x, y);
        if !bilinear_alpha {
            return p;
        }
        let a = img.sample_bilinear_clamped_f64(x, y)[3];
        let k = if p[3] > 1e-6 { a / p[3] } else { 0.0 };
        [p[0] * k, p[1] * k, p[2] * k, a]
    };
    let mut out = if ctx.adjustment {
        // Scale in place about the layer centre.
        let c = b.to_px(lc);
        let mut o = Image::with_encoding(src.w, src.h, src.encoding);
        o.rows_mut().for_each(|(y, row)| {
            for (x, px) in row.iter_mut().enumerate() {
                let sx = c.0 + (x as f64 + 0.5 - c.0) / k;
                let sy = c.1 + (y as f64 + 0.5 - c.1) / k;
                *px = if sx < 0.0 || sy < 0.0 || sx > src.w as f64 || sy > src.h as f64 {
                    [0.0; 4]
                } else {
                    up(&src, sx, sy)
                };
            }
        });
        o
    } else {
        let w = ((src.w as f64 * k).round() as usize).clamp(1, 16384);
        let h = ((src.h as f64 * k).round() as usize).clamp(1, 16384);
        let (kx, ky) = (w as f64 / src.w as f64, h as f64 / src.h as f64);
        let mut o = Image::with_encoding(w, h, src.encoding);
        o.rows_mut().for_each(|(y, row)| {
            for (x, px) in row.iter_mut().enumerate() {
                *px = up(&src, (x as f64 + 0.5) / kx, (y as f64 + 0.5) / ky);
            }
        });
        let c_sc = [lc[0] * b.scale, lc[1] * b.scale];
        b.offset = [
            b.offset[0] * kx + c_sc[0] * (kx - 1.0),
            b.offset[1] * ky + c_sc[1] * (ky - 1.0),
        ];
        o
    };
    if detail > 0.0 {
        let sigma = 0.6 * k;
        let blur = kerf_raster::gaussian_blur(&out, sigma, sigma, true);
        out.pixels_mut()
            .par_iter_mut()
            .zip(blur.pixels().par_iter())
            .for_each(|(p, q)| {
                let a = p[3];
                for c in 0..3 {
                    p[c] = (p[c] + (p[c] - q[c]) * detail * 1.5).clamp(0.0, a.max(p[c]));
                }
            });
    }
    b.img = out;
    b
}

// ---------------------------------------------------------------- registry

pub fn specs() -> Vec<EffectSpec> {
    let pct = || slider(0.0, 100.0, 0.0, 100.0, 1);
    vec![spec(
        "ec.distort.upscale",
        "Detail-preserving Upscale",
        vec![
            p(
                "scale",
                "Scale",
                num(100.0),
                slider(100.0, 1000.0, 100.0, 400.0, 1),
            ),
            p("reduceNoise", "Reduce Noise", num(0.0), pct()),
            p("detail", "Detail", num(20.0), pct()),
            p(
                "alpha",
                "Alpha",
                Value::Enum(1),
                popup(&["Bilinear", "Bicubic"]),
            ),
        ],
        upscale,
    )]
}
