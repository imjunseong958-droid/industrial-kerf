//! The EffectCraft effects Kerf keeps beside FilmCraft's, which FilmCraft
//! has nothing like, run by Kerf's own renderer on its pictures: restoration
//! (grain, dust, rolling shutter, lens, upscaling), keying and matte
//! clean-up, curves and finer color tools, a few blurs and distortions, and
//! the audio visualizers.
//!
//! Kerf's pictures are premultiplied linear light; EffectCraft's effects
//! run on premultiplied sRGB-encoded floats, so a picture is encoded for
//! them and decoded after.

use crate::{spec, value_at};
use kerf_draw::color::{to_encoded, to_linear};
use kerf_draw::effect::EffectHost as Host;
use kerf_model::{Effect, Mask, Param, Time, Value};
use kerf_raster_fx::{
    Buf, EffectCtx, EffectEnv, EffectHost, Image, LayerPixels, ParamUi, Params, Value as FxValue,
};

/// The kept effects, by Kerf id.
pub const KEPT: &[&str] = &[
    "blur.bilateral",
    "blur.radialzoom",
    "color.autocolor",
    "color.autocontrast",
    "color.autolevels",
    "color.curves",
    "color.huesaturation",
    "color.photofilter",
    "color.selectivecolor",
    "color.shadowhighlight",
    "distort.opticscompensation",
    "distort.rollingshutterrepair",
    "distort.upscale",
    "key.advancedspill",
    "key.keycleaner",
    "key.unmult",
    "matte.simplechoker",
    "noise.addgrain",
    "noise.dustscratches",
    "noise.removegrain",
];

/// Whether Kerf's renderer runs the raster effect `id`.
pub fn kept(id: &str) -> bool {
    KEPT.contains(&id)
}

/// How a kept effect runs on a clip's picture.
pub struct Run<'a> {
    /// Clip time.
    pub at: Time,
    /// Sequence time, in seconds.
    pub sequence_time: f64,
    pub frame_rate: f64,
    /// The effect's place among the clip's effects.
    pub index: usize,
    /// Makes random effects differ between clips and stay the same between
    /// renders.
    pub seed: u32,
    /// How many of the picture's pixels a source pixel is.
    pub per_source: f64,
    /// The clip's masks, which effects read as paths.
    pub masks: &'a [Mask],
    /// The sequence's sound tracks, by id.
    pub sounds: &'a [String],
    /// The clip's other frames and the sequence's sound.
    pub host: Option<&'a dyn Host>,
}

/// Radial Zoom Blur as a kernel, with its parameters read as [`apply`] reads them.
pub fn radial_zoom_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::Kernel;
    let spec = spec("blur.radialzoom")?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let amount = values.f("amount");
    if amount == 0.0 {
        return Some(Kernel::Nothing);
    }
    let center = values.v2("center");
    Some(Kernel::RadialZoom {
        kind: values.e("type"),
        center: [
            (center[0] * per_source) as f32,
            (center[1] * per_source) as f32,
        ],
        zoom: ((amount / 100.0).clamp(-1.0, 1.0) * 0.5) as f32,
        arc: (amount.to_radians() * 0.25) as f32,
        quality: values.f("quality").clamp(1.0, 100.0) as f32,
    })
}

/// Optics Compensation as a kernel, with its parameters read as [`apply`] reads them, or `None`
/// for what stays on the CPU: a picture that grows to keep its stretched corners (`resize`).
pub fn optics_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::Kernel;
    use std::f64::consts::FRAC_PI_2;
    let spec = spec("distort.opticscompensation")?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let fov = values.f("fieldOfView").clamp(0.0, 179.0).to_radians();
    if fov < 1e-6 {
        return Some(Kernel::Nothing);
    }
    let reverse = values.b("reverseLensDistortion");
    let optimal = values.b("optimalPixels");
    if reverse && !optimal && values.e("resize") > 0 {
        return None;
    }
    let (lw, lh) = (size.0 as f64, size.1 as f64);
    let reach = match values.e("fovOrientation") {
        1 => lh * 0.5,
        2 => lw.hypot(lh) * 0.5,
        _ => lw * 0.5,
    }
    .max(1.0);
    let half = fov * 0.5;
    let focal = reach / half.tan();
    let center = values.v2("viewCenter").map(|v| v * per_source);
    let fit = if optimal {
        let far = [(0.0, 0.0), (lw, 0.0), (0.0, lh), (lw, lh)]
            .iter()
            .map(|p| (p.0 - center[0]).hypot(p.1 - center[1]))
            .fold(1.0, f64::max);
        if reverse {
            let th = (far / reach * half).min(FRAC_PI_2 - 1e-3);
            (focal * th.tan() / far).max(1.0)
        } else {
            ((far / focal).atan() / half * reach / far).min(1.0)
        }
    } else {
        1.0
    };
    Some(Kernel::Optics {
        center: [center[0] as f32, center[1] as f32],
        fit: fit as f32,
        focal: focal as f32,
        reach: reach as f32,
        half: half as f32,
        reverse,
    })
}

/// The Simple Choker as a kernel, with its parameters read as [`apply`] reads them: both matte
/// choke (`chokeMatte > 0`, erosion) and matte spread (`chokeMatte < 0`, dilation with σ=3 RGB fill).
pub fn choker_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::Kernel;
    let spec = spec("matte.simplechoker")?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let choke = values.f("chokeMatte") * per_source;
    let matte = values.e("view") == 1;
    let mag = choke.abs();
    if mag <= 1e-6 && !matte {
        return Some(Kernel::Nothing);
    }
    let whole = mag.floor();
    let between = (mag - whole) as f32;
    Some(Kernel::Choke {
        radius: whole as u32,
        between: if between < 1e-4 { 0.0 } else { between },
        choked: mag > 1e-6,
        dilate: choke < -1e-6,
        matte,
    })
}

/// The Key Cleaner as a kernel, with its parameters read as [`apply`] reads them (including
/// `reduceChatter` matte smoothing).
pub fn key_cleaner_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::Kernel;
    let spec = spec("key.keycleaner")?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let reduce_chatter = values.b("reduceChatter");
    let radius = (values.f("additionalEdgeRadius") * per_source).max(0.0);
    let strength = values.f("strength") as f32 / 100.0;
    let sigma = radius * 0.5;
    // As `gaussian_blur` takes them: under a twentieth of a pixel the colors around a pixel are
    // its own.
    let around = (radius > 0.0 && strength > 0.0).then(|| {
        if sigma > 0.05 {
            kerf_raster_fx::box_radii(sigma, 3)
                .into_iter()
                .map(|r| r as u32)
                .collect()
        } else {
            Vec::new()
        }
    });
    Some(Kernel::KeyCleaner {
        around,
        strength,
        contrast: values.f("alphaContrast") as f32 / 100.0,
        reduce_chatter,
    })
}

/// Add Grain as a kernel, with its parameters read as [`apply`] reads them, or `None` for what stays
/// on the CPU: a Softness, whose blur of each plane costs what it costs there, and a view of its
/// matte or a preview of its region.
pub fn grain_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
    seed: u32,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::{grain_gains, Grain, Kernel};
    let spec = spec("noise.addgrain")?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let ctx = EffectCtx {
        params: &values,
        time: at.seconds(),
        layer_size,
        seed,
        adjustment: false,
        env: EffectEnv::default(),
    };
    let look = kerf_raster_fx::GrainLook::from_params(&ctx);
    if values.e("viewingMode") != 2 || look.softness * per_source > 0.05 {
        return None;
    }
    if look.intensity <= 0.0 {
        return Some(Kernel::Nothing);
    }
    let size = look.size * per_source as f32;
    let sizes = [0, 1, 2].map(|k| {
        let by = if look.mono {
            1.0
        } else {
            look.channel_size[k].max(0.05)
        };
        (size * by).max(0.05)
    });
    Some(Kernel::Grain(Box::new(Grain {
        mode: look.mode,
        mono: look.mono,
        seeds: [0u32, 1, 2].map(|k| look.seed.wrapping_add(k * 101)),
        gains: grain_gains(&look),
        aspect: look.aspect,
        sizes,
        frame: look.frame,
        tones: look.tones,
        midpoint: look.midpoint,
        saturation: look.saturation,
    })))
}

/// One of the kept color effects as a kernel (Curves, Hue/Saturation, Photo Filter, Selective Color,
/// Unmult), with its parameters read as [`apply`] reads them, or `None` for what stays on the CPU: any
/// other effect, and Curves with a point outside 0 to 1, where a curve is no line past its ends.
pub fn color_kernel(
    effect: &Effect,
    at: Time,
    size: (usize, usize),
    per_source: f64,
) -> Option<crate::video::vfx::gpu::Kernel> {
    use crate::video::vfx::gpu::{curves_table, KeptColor, Kernel};
    let id = effect.fx.as_str();
    let spec = spec(id)?;
    let per_source = per_source.max(1e-6);
    let layer_size = [size.0 as f64 / per_source, size.1 as f64 / per_source];
    let mut values = Params::default();
    for param in &spec.params {
        values.values.insert(
            param.id.to_owned(),
            value_at(param, &effect.params, at, layer_size),
        );
    }
    let flag = |on: bool| if on { 1.0 } else { 0.0 };
    let kept = match id {
        "color.photofilter" => {
            let filter = values.e("filter");
            let color = match kerf_raster_fx::PHOTO_FILTERS.get(filter as usize) {
                Some((_, rgb)) if filter != kerf_raster_fx::PHOTO_FILTER_CUSTOM => {
                    rgb.map(|value| f32::from(value) / 255.0)
                }
                _ => {
                    let color = values.color("color");
                    [color[0], color[1], color[2]]
                }
            };
            KeptColor::PhotoFilter(kerf_kernel::PhotoFilter {
                color,
                density: values.f("density") as f32 / 100.0,
                keep: flag(values.b("preserveLuminosity")),
            })
        }
        "key.unmult" => {
            let white = values.e("backgroundColor") == 1;
            let level = if white {
                values.f("whiteLevel")
            } else {
                values.f("blackLevel")
            };
            let level = level.clamp(0.0, 100.0) as f32 / 100.0;
            let soft = values.f("softness").clamp(0.0, 100.0) as f32 / 100.0;
            let start = if white { 1.0 - level } else { level };
            KeptColor::Unmult(kerf_kernel::Unmult {
                white: flag(white),
                start,
                width: soft * (1.0 - start),
                decontaminate: flag(values.b("removeColorMatting")),
                clip: flag(values.b("clipHdrResults")),
            })
        }
        "color.curves" => {
            let curves = ["rgb", "red", "green", "blue", "alpha"]
                .map(|id| kerf_raster_fx::Curve::parse(values.s(id)));
            let curved = (0u32..)
                .zip(&curves)
                .map(|(which, curve)| u32::from(curve.is_some()) << which)
                .sum();
            match curved {
                0 => KeptColor::Through,
                _ => KeptColor::Curves {
                    curved,
                    table: curves_table(&curves)?,
                },
            }
        }
        "color.huesaturation" => {
            let ctx = EffectCtx {
                params: &values,
                time: at.seconds(),
                layer_size,
                seed: 0,
                adjustment: false,
                env: EffectEnv::default(),
            };
            let turn = |id: &str| values.f(id) as f32 / 360.0;
            let share = |id: &str| values.f(id) as f32 / 100.0;
            KeptColor::HueSaturation {
                master: [turn("hue"), share("saturation"), share("lightness")],
                colorize: values.b("colorize").then(|| {
                    [
                        turn("colorizeHue"),
                        share("colorizeSaturation"),
                        share("colorizeLightness"),
                    ]
                }),
                ranges: kerf_raster_fx::huesat_ranges(&ctx),
            }
        }
        "color.selectivecolor" => {
            let take: [[f32; 4]; 9] = std::array::from_fn(|range| {
                kerf_raster_fx::SC_IDS[range]
                    .map(|leaf| values.f(&kerf_raster_fx::sc_param_id(range, leaf)) as f32 / 100.0)
            });
            if take.iter().flatten().all(|value| *value == 0.0) {
                KeptColor::Through
            } else {
                KeptColor::SelectiveColor {
                    take,
                    relative: values.e("method") == 0,
                }
            }
        }
        "key.advancedspill" if values.e("method") == 0 => {
            let share = |id: &str| values.f(id) as f32 / 100.0;
            return Some(Kernel::AutoSpill {
                amount: share("suppression"),
                range: share("ultraSettings/spillRange"),
                luma: share("ultraSettings/lumaCorrection"),
            });
        }
        "key.advancedspill" if values.e("method") == 1 => {
            let key = values.color("ultraSettings/keyColor");
            let primary = if key[1] >= key[0] && key[1] >= key[2] {
                1
            } else if key[2] >= key[0] && key[2] >= key[1] {
                2
            } else {
                0
            };
            let share = |id: &str| values.f(id) as f32 / 100.0;
            KeptColor::Spill {
                primary,
                amount: share("suppression"),
                range: share("ultraSettings/spillRange"),
                luma: share("ultraSettings/lumaCorrection"),
                key_hue: kerf_color::rgb_to_hsl(key[0], key[1], key[2])[0],
                tolerance: values
                    .get("ultraSettings/tolerance")
                    .map_or(100.0, FxValue::as_f64) as f32
                    / 100.0,
                desaturate: share("ultraSettings/desaturate"),
                neutral: share("ultraSettings/spillColorCorrection"),
            }
        }
        "blur.bilateral" => {
            let r = values.f("radius") * per_source;
            if r < 0.5 {
                KeptColor::Through
            } else {
                let range = values.f("threshold") as f32 / 100.0;
                return Some(Kernel::Bilateral {
                    ri: r.ceil() as u32,
                    stride: ((r / 6.0).ceil() as u32).max(1),
                    r2_lim: (r * r + 0.5) as f32,
                    sig_s2: (2.0 * (r / 2.0).max(0.5).powi(2)) as f32,
                    sig_r2: 2.0 * range.max(1e-3).powi(2),
                    colorize: values.b("colorize"),
                });
            }
        }
        "noise.dustscratches" => {
            let r = (values.f("radius") * per_source).round().max(0.0) as usize;
            if r == 0 {
                KeptColor::Through
            } else if r <= 12 {
                return Some(Kernel::DustScratches {
                    radius: r as u32,
                    threshold: values.f("threshold") as f32 / 255.0,
                    on_alpha: values.b("operateOnAlpha"),
                });
            } else {
                return None;
            }
        }
        "color.autolevels" | "color.autocontrast" | "color.autocolor" => {
            if values.f("temporalSmoothing") > 0.0 {
                return None;
            }
            let kind = match effect.fx.as_str() {
                "color.autolevels" => 0,
                "color.autocontrast" => 1,
                _ => 2,
            };
            return Some(Kernel::AutoCorrect {
                kind,
                black_clip: (values.f("blackClip").clamp(0.0, 49.0) / 100.0) as f32,
                white_clip: (values.f("whiteClip").clamp(0.0, 49.0) / 100.0) as f32,
                snap_midtones: kind == 2 && values.b("snapNeutralMidtones"),
                blend: (values.f("blend") / 100.0).clamp(0.0, 1.0) as f32,
            });
        }
        "color.shadowhighlight" => {
            let auto_amounts = values.b("autoAmounts");
            if auto_amounts && values.f("temporalSmoothing") > 0.0 {
                return None;
            }
            let s_r = values.f("moreOptions/shadowRadius").max(0.0) * per_source / 2.0;
            let h_r = values.f("moreOptions/highlightRadius").max(0.0) * per_source / 2.0;
            let radii = |sigma: f64| -> Vec<u32> {
                if sigma > 0.05 {
                    kerf_raster_fx::box_radii(sigma, 3)
                        .into_iter()
                        .map(|r| r as u32)
                        .collect()
                } else {
                    Vec::new()
                }
            };
            return Some(Kernel::ShadowHighlight(Box::new(
                crate::video::vfx::gpu::ShadowHighlight {
                    auto_amounts,
                    shadow_amount: values.f("shadowAmount") as f32 / 100.0,
                    highlight_amount: values.f("highlightAmount") as f32 / 100.0,
                    shadow_tonal_width: (values.f("moreOptions/shadowTonalWidth") as f32 / 100.0)
                        .max(0.01),
                    highlight_tonal_width: (values.f("moreOptions/highlightTonalWidth") as f32
                        / 100.0)
                        .max(0.01),
                    shadow_radii: radii(s_r),
                    highlight_radii: radii(h_r),
                    color_correction: values.f("moreOptions/colorCorrection") as f32 / 100.0,
                    midtone_contrast: values.f("moreOptions/midtoneContrast") as f32 / 100.0,
                    blend: (values.f("blend") / 100.0).clamp(0.0, 1.0) as f32,
                    black_clip: (values.f("moreOptions/blackClip").clamp(0.0, 49.0) / 100.0) as f32,
                    white_clip: (values.f("moreOptions/whiteClip").clamp(0.0, 49.0) / 100.0) as f32,
                },
            )));
        }
        "distort.upscale" => {
            if size.0 == 0 || size.1 == 0 {
                return None;
            }
            let k = (values.f("scale") / 100.0).clamp(1.0, 10.0);
            if (k - 1.0).abs() < 1e-9 {
                KeptColor::Through
            } else {
                let w_up = ((size.0 as f64 * k).round() as u32).clamp(1, 16384);
                let h_up = ((size.1 as f64 * k).round() as u32).clamp(1, 16384);
                let kx = w_up as f64 / size.0 as f64;
                let ky = h_up as f64 / size.1 as f64;
                let off_x = (size.0 as f64 * 0.5 * (kx - 1.0)).round() as f32;
                let off_y = (size.1 as f64 * 0.5 * (ky - 1.0)).round() as f32;
                let detail = (values.f("detail") / 100.0) as f32;
                let noise = values.f("reduceNoise") / 100.0;
                let radii = |sigma: f64| -> Vec<u32> {
                    if sigma > 0.05 {
                        kerf_raster_fx::box_radii(sigma, 3)
                            .into_iter()
                            .map(|r| r as u32)
                            .collect()
                    } else {
                        Vec::new()
                    }
                };
                let noise_radii = if noise > 0.0 {
                    radii(noise * 1.5)
                } else {
                    Vec::new()
                };
                let detail_radii = if detail > 0.0 {
                    radii(0.6 * k)
                } else {
                    Vec::new()
                };
                return Some(Kernel::Upscale(Box::new(crate::video::vfx::gpu::Upscale {
                    w_up,
                    h_up,
                    kx: kx as f32,
                    ky: ky as f32,
                    off_x,
                    off_y,
                    detail,
                    bilinear_alpha: values.e("alpha") == 0,
                    noise_radii,
                    detail_radii,
                })));
            }
        }
        _ => return None,
    };
    Some(Kernel::Kept(Box::new(kept)))
}

/// Run the kept effect `effect` on `picture`, premultiplied linear light.
pub fn apply(picture: &mut kerf_draw::Image, effect: &Effect, run: &Run) {
    let Some(spec) = spec(effect.fx.as_str()).filter(|_| kept(effect.fx.as_str())) else {
        return;
    };
    let per_source = run.per_source.max(1e-6);
    // The layer is the picture in source pixels.
    let layer_size = [picture.w as f64 / per_source, picture.h as f64 / per_source];
    let masks: Vec<kerf_raster_fx::MaskShape> = run
        .masks
        .iter()
        .map(|mask| kerf_raster_fx::MaskShape {
            name: mask.name.to_string(),
            points: kerf_draw::mask::outline(
                &mask.shape.at(run.at),
                layer_size[0],
                layer_size[1],
                1.0,
            )
            .into_iter()
            .map(|[x, y]| [f64::from(x), f64::from(y)])
            .collect(),
            closed: mask.shape.is_closed(),
            inverted: mask.inverted,
        })
        .collect();
    let mut values = Params::default();
    for param in &spec.params {
        let value = match param.ui {
            // A mask by name, from 1; 0 for none.
            ParamUi::Mask => FxValue::Scalar(
                text(effect.params.get(param.id))
                    .and_then(|name| run.masks.iter().position(|mask| mask.name.as_str() == name))
                    .map_or(0.0, |index| (index + 1) as f64),
            ),
            // A sound track by id, from 1; another picture track reads as
            // none, as no kept effect reads one.
            ParamUi::Layer => FxValue::Layer(
                text(effect.params.get(param.id))
                    .and_then(|track| run.sounds.iter().position(|id| *id == track))
                    .map(|index| index as u64 + 1),
            ),
            _ => value_at(param, &effect.params, run.at, layer_size),
        };
        values.values.insert(param.id.to_owned(), value);
    }
    let host = run.host.map(|host| Adapter {
        host,
        sounds: run.sounds,
        per_source,
    });
    let ctx = EffectCtx {
        params: &values,
        time: run.at.seconds(),
        layer_size,
        seed: run.seed,
        adjustment: false,
        env: EffectEnv {
            masks: &masks,
            host: host.as_ref().map(|host| host as &dyn EffectHost),
            comp_time: run.sequence_time,
            frame_rate: run.frame_rate,
            effect_index: run.index,
            ..EffectEnv::default()
        },
    };
    let buf = Buf {
        img: encoded(picture),
        offset: [0.0; 2],
        scale: per_source,
    };
    let buf = kerf_raster_fx::apply(spec, &ctx, buf);
    decode_into(&buf, picture, per_source);
}

fn text(param: Option<&Param>) -> Option<String> {
    match param? {
        Param::Static(Value::Text(text) | Value::Enum(text)) if !text.is_empty() => {
            Some(text.clone())
        }
        _ => None,
    }
}

/// Kerf's picture as EffectCraft's: premultiplied, sRGB-encoded.
fn encoded(picture: &kerf_draw::Image) -> Image {
    let mut image = Image::new(picture.w as u32, picture.h as u32);
    for (pixel, linear) in image
        .data
        .iter_mut()
        .zip(picture.px.as_chunks::<4>().0.iter())
    {
        let alpha = linear[3];
        *pixel = if alpha <= 1e-6 {
            [0.0; 4]
        } else {
            let channel = |c: f32| to_encoded((c / alpha).max(0.0)) * alpha;
            [
                channel(linear[0]),
                channel(linear[1]),
                channel(linear[2]),
                alpha,
            ]
        };
    }
    image
}

/// EffectCraft's buffer back over the picture it came from. An effect may
/// grow the buffer or move its origin; the picture keeps its rectangle.
fn decode_into(buf: &Buf, picture: &mut kerf_draw::Image, per_source: f64) {
    let ratio = buf.scale / per_source;
    let (bw, bh) = (i64::from(buf.img.width), i64::from(buf.img.height));
    let width = picture.w;
    for (index, out) in picture.px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = ((index % width) as f64, (index / width) as f64);
        let column = (x * ratio + buf.offset[0]).round() as i64;
        let row = (y * ratio + buf.offset[1]).round() as i64;
        let pixel = if (0..bw).contains(&column) && (0..bh).contains(&row) {
            buf.img.data[(row * bw + column) as usize]
        } else {
            [0.0; 4]
        };
        let alpha = pixel[3].clamp(0.0, 1.0);
        let channel = |c: f32| {
            if alpha <= 1e-6 {
                0.0
            } else {
                to_linear((c / alpha).max(0.0)) * alpha
            }
        };
        out.copy_from_slice(&[
            channel(pixel[0]),
            channel(pixel[1]),
            channel(pixel[2]),
            alpha,
        ]);
    }
}

/// Kerf's host as EffectCraft's.
struct Adapter<'a> {
    host: &'a dyn Host,
    sounds: &'a [String],
    per_source: f64,
}

impl EffectHost for Adapter<'_> {
    fn layer(&self, _: u64, _: bool) -> Option<LayerPixels> {
        None
    }

    fn audio(&self, id: u64, start: f64, frames: usize, rate: u32) -> Option<Vec<f32>> {
        let track = self.sounds.get(usize::try_from(id).ok()?.checked_sub(1)?)?;
        self.host.sound(track, start, frames, rate)
    }

    fn self_at(&self, layer_time: f64, effects: usize) -> Option<Buf> {
        let picture = self
            .host
            .picture_at(Time::from_seconds(layer_time)?, effects)?;
        Some(Buf {
            img: encoded(&picture),
            offset: [0.0; 2],
            scale: self.per_source,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_optics_kernel_matches_the_effect() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        let (w, h) = (96usize, 54usize);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let bright = (x / 9 + y / 7) % 3 == 0;
                let a = if y % 11 == 0 { 0.5 } else { 1.0 };
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let c = if bright {
                    [1.0, 0.9, 0.7]
                } else {
                    [u, v, 1.0 - u]
                };
                px.extend_from_slice(&[c[0] * a, c[1] * a, c[2] * a, a]);
            }
        }
        let image = kerf_draw::Image { w, h, px };
        let number = |value: f64| kerf_model::Param::Static(Value::Number(value));
        let flag = |on: bool| kerf_model::Param::Static(Value::Bool(on));
        let choice = |name: &str| kerf_model::Param::Static(Value::Enum(name.into()));
        // A lens's curve put in, taken out, measured each way, off its center, and fitted.
        let cases: Vec<Vec<(&str, kerf_model::Param)>> = vec![
            vec![("fieldOfView", number(70.0))],
            vec![
                ("fieldOfView", number(90.0)),
                ("reverseLensDistortion", flag(true)),
            ],
            vec![
                ("fieldOfView", number(120.0)),
                ("fovOrientation", choice("vertical")),
            ],
            vec![
                ("fieldOfView", number(60.0)),
                ("fovOrientation", choice("diagonal")),
                ("viewCenter_x", number(0.3)),
                ("viewCenter_y", number(0.6)),
            ],
            vec![
                ("fieldOfView", number(100.0)),
                ("optimalPixels", flag(true)),
            ],
            vec![
                ("fieldOfView", number(80.0)),
                ("reverseLensDistortion", flag(true)),
                ("optimalPixels", flag(true)),
            ],
        ];
        for params in cases {
            let mut effect = Effect {
                fx: kerf_model::Id::new("distort.opticscompensation").unwrap(),
                version: 1,
                enabled: true,
                params: Default::default(),
            };
            let said = format!(
                "{:?}",
                params.iter().map(|(name, _)| *name).collect::<Vec<_>>()
            );
            for (name, value) in params {
                effect.params.insert(name.into(), value);
            }
            let mut cpu = image.clone();
            apply(
                &mut cpu,
                &effect,
                &Run {
                    at: Time::ZERO,
                    sequence_time: 0.0,
                    frame_rate: 24.0,
                    index: 0,
                    seed: 1,
                    per_source: 1.0,
                    masks: &[],
                    sounds: &[],
                    host: None,
                },
            );
            let kernel = optics_kernel(&effect, Time::ZERO, (w, h), 1.0).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 4e-3, "{said}: differs by {worst:.2e}");
            assert_ne!(cpu.px, image.px, "{said} changes nothing");
        }
        // Nothing asked is nothing done, and a picture that grows is the CPU's.
        let mut effect = Effect {
            fx: kerf_model::Id::new("distort.opticscompensation").unwrap(),
            version: 1,
            enabled: true,
            params: Default::default(),
        };
        assert!(matches!(
            optics_kernel(&effect, Time::ZERO, (w, h), 1.0),
            Some(crate::video::vfx::gpu::Kernel::Nothing)
        ));
        effect.params.insert("fieldOfView".into(), number(60.0));
        effect
            .params
            .insert("reverseLensDistortion".into(), flag(true));
        effect.params.insert("resize".into(), choice("max-2x"));
        assert!(optics_kernel(&effect, Time::ZERO, (w, h), 1.0).is_none());
    }

    #[test]
    fn the_choker_kernel_matches_the_effect() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        // A picture with a soft round matte, and a hole in it.
        let (w, h) = (96usize, 54usize);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let (dx, dy) = (x as f32 - 48.0, y as f32 - 27.0);
                let far = (dx * dx + dy * dy).sqrt();
                let hole = ((x as f32 - 60.0).powi(2) + (y as f32 - 20.0).powi(2)).sqrt();
                let a = ((24.0 - far) / 6.0).clamp(0.0, 1.0) * ((hole - 3.0) / 2.0).clamp(0.0, 1.0);
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                px.extend_from_slice(&[u * a, v * a, (1.0 - u) * a, a]);
            }
        }
        let image = kerf_draw::Image { w, h, px };
        let number = |value: f64| kerf_model::Param::Static(Value::Number(value));
        let choice = |name: &str| kerf_model::Param::Static(Value::Enum(name.into()));
        let choker = |params: Vec<(&str, kerf_model::Param)>| {
            let mut effect = Effect {
                fx: kerf_model::Id::new("matte.simplechoker").unwrap(),
                version: 1,
                enabled: true,
                params: Default::default(),
            };
            for (name, value) in params {
                effect.params.insert(name.into(), value);
            }
            effect
        };
        // Choke (>0), spread (<0, with σ=3 RGB fill), fractional, large, and matte views.
        for (said, params) in [
            ("1", vec![("chokeMatte", number(1.0))]),
            ("2.4", vec![("chokeMatte", number(2.4))]),
            ("7.5", vec![("chokeMatte", number(7.5))]),
            (
                "3, its matte",
                vec![("chokeMatte", number(3.0)), ("view", choice("matte"))],
            ),
            ("its matte", vec![("view", choice("matte"))]),
            ("spread -1", vec![("chokeMatte", number(-1.0))]),
            ("spread -2.4", vec![("chokeMatte", number(-2.4))]),
            ("spread -5.5", vec![("chokeMatte", number(-5.5))]),
            (
                "spread -3, its matte",
                vec![("chokeMatte", number(-3.0)), ("view", choice("matte"))],
            ),
        ] {
            let effect = choker(params);
            let mut cpu = image.clone();
            apply(
                &mut cpu,
                &effect,
                &Run {
                    at: Time::ZERO,
                    sequence_time: 0.0,
                    frame_rate: 24.0,
                    index: 0,
                    seed: 1,
                    per_source: 1.0,
                    masks: &[],
                    sounds: &[],
                    host: None,
                },
            );
            let kernel = choker_kernel(&effect, Time::ZERO, (w, h), 1.0).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 2e-3, "{said}: differs by {worst:.2e}");
            assert_ne!(cpu.px, image.px, "{said} changes nothing");
        }
        // Nothing asked is nothing done.
        assert!(matches!(
            choker_kernel(&choker(vec![]), Time::ZERO, (w, h), 1.0),
            Some(crate::video::vfx::gpu::Kernel::Nothing)
        ));
    }

    #[test]
    fn the_key_cleaner_kernel_matches_the_effect() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        // A keyed picture: a soft round matte, its edge tinted as a screen leaves it.
        let (w, h) = (96usize, 54usize);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let (dx, dy) = (x as f32 - 48.0, y as f32 - 27.0);
                let a = ((22.0 - (dx * dx + dy * dy).sqrt()) / 8.0).clamp(0.0, 1.0);
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let edge = 1.0 - a;
                px.extend_from_slice(&[
                    u * a,
                    (v * (1.0 - edge) + 0.8 * edge) * a,
                    (1.0 - u) * a,
                    a,
                ]);
            }
        }
        let image = kerf_draw::Image { w, h, px };
        let number = |value: f64| kerf_model::Param::Static(Value::Number(value));
        let cleaner = |params: Vec<(&str, kerf_model::Param)>| {
            let mut effect = Effect {
                fx: kerf_model::Id::new("key.keycleaner").unwrap(),
                version: 1,
                enabled: true,
                params: Default::default(),
            };
            for (name, value) in params {
                effect.params.insert(name.into(), value);
            }
            effect
        };
        // As it comes, wider and half as strong, the matte's contrast alone, too near to blur,
        // and Reduce Chatter (alone and combined with edge cleaning and contrast).
        let flag = |value: bool| kerf_model::Param::Static(Value::Bool(value));
        for (said, params) in [
            ("as it comes", vec![]),
            (
                "wide",
                vec![
                    ("additionalEdgeRadius", number(12.0)),
                    ("strength", number(50.0)),
                ],
            ),
            (
                "contrast",
                vec![("alphaContrast", number(250.0)), ("strength", number(0.0))],
            ),
            ("near", vec![("additionalEdgeRadius", number(0.08))]),
            ("reduceChatter", vec![("reduceChatter", flag(true))]),
            (
                "reduceChatter + wide + contrast",
                vec![
                    ("reduceChatter", flag(true)),
                    ("additionalEdgeRadius", number(12.0)),
                    ("strength", number(60.0)),
                    ("alphaContrast", number(180.0)),
                ],
            ),
        ] {
            let effect = cleaner(params);
            let mut cpu = image.clone();
            apply(
                &mut cpu,
                &effect,
                &Run {
                    at: Time::ZERO,
                    sequence_time: 0.0,
                    frame_rate: 24.0,
                    index: 0,
                    seed: 1,
                    per_source: 1.0,
                    masks: &[],
                    sounds: &[],
                    host: None,
                },
            );
            let kernel = key_cleaner_kernel(&effect, Time::ZERO, (w, h), 1.0).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 2e-3, "{said}: differs by {worst:.2e}");
        }
    }

    #[test]
    fn the_radial_zoom_kernel_matches_the_effect() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        let (w, h) = (96usize, 54usize);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let bright = (x / 9 + y / 7) % 3 == 0;
                let a = if y % 11 == 0 { 0.5 } else { 1.0 };
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let c = if bright {
                    [1.0, 0.9, 0.7]
                } else {
                    [u, v, 1.0 - u]
                };
                px.extend_from_slice(&[c[0] * a, c[1] * a, c[2] * a, a]);
            }
        }
        let image = kerf_draw::Image { w, h, px };
        let number = |value: f64| kerf_model::Param::Static(Value::Number(value));
        for (kind, amount, center) in [
            ("straight-zoom", 40.0, (0.5, 0.5)),
            ("fading-zoom", -30.0, (0.2, 0.7)),
            ("centered", 60.0, (0.5, 0.2)),
            ("rotate", 25.0, (0.5, 0.5)),
            ("rotate-fading", -40.0, (0.8, 0.4)),
        ] {
            let mut effect = Effect {
                fx: kerf_model::Id::new("blur.radialzoom").unwrap(),
                version: 1,
                enabled: true,
                params: Default::default(),
            };
            effect.params.insert(
                "type".into(),
                kerf_model::Param::Static(Value::Enum(kind.into())),
            );
            effect.params.insert("amount".into(), number(amount));
            effect.params.insert("center_x".into(), number(center.0));
            effect.params.insert("center_y".into(), number(center.1));
            let mut cpu = image.clone();
            apply(
                &mut cpu,
                &effect,
                &Run {
                    at: Time::ZERO,
                    sequence_time: 0.0,
                    frame_rate: 24.0,
                    index: 0,
                    seed: 1,
                    per_source: 1.0,
                    masks: &[],
                    sounds: &[],
                    host: None,
                },
            );
            let kernel = radial_zoom_kernel(&effect, Time::ZERO, (w, h), 1.0).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 4e-3, "{kind}: differs by {worst:.2e}");
            assert_ne!(cpu.px, image.px, "{kind} changes nothing");
        }
    }

    /// Add Grain, its kernel against the effect, in each blending mode and each way it colors.
    #[test]
    fn the_grain_kernel_matches_the_effect() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        let (w, h) = (128usize, 72usize);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let a = if y % 11 == 0 { 0.5 } else { 1.0 };
                let a = if y % 13 == 0 { 0.0 } else { a };
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                px.extend_from_slice(&[u * a, v * a, (1.0 - u) * a, a]);
            }
        }
        let image = kerf_draw::Image { w, h, px };
        let number = |name: &str, value: f64| {
            (
                name.to_owned(),
                kerf_model::Param::Static(Value::Number(value)),
            )
        };
        let choice = |name: &str, value: &str| {
            (
                name.to_owned(),
                kerf_model::Param::Static(Value::Enum(value.into())),
            )
        };
        let flag = |name: &str, value: bool| {
            (
                name.to_owned(),
                kerf_model::Param::Static(Value::Bool(value)),
            )
        };
        let cases = [
            vec![number("tweaking/intensity", 1.0)],
            vec![
                number("tweaking/intensity", 3.0),
                choice("application/blendingMode", "multiply"),
            ],
            vec![
                number("tweaking/intensity", 2.0),
                choice("application/blendingMode", "add"),
                number("tweaking/size", 2.5),
            ],
            vec![
                number("tweaking/intensity", 2.0),
                choice("application/blendingMode", "screen"),
                number("tweaking/aspectRatio", 2.0),
            ],
            vec![
                number("tweaking/intensity", 2.0),
                choice("application/blendingMode", "overlay"),
                flag("color/monochromatic", true),
            ],
            vec![
                number("tweaking/intensity", 4.0),
                number("color/saturation", 0.4),
                number("color/tintAmount", 0.6),
                number("color/redBalance", 1.5),
                number("application/highlights", 0.2),
                number("animation/randomSeed", 9.0),
                number("tweaking/channelSize/greenSize", 2.0),
                number("tweaking/channelIntensities/blueIntensity", 2.0),
            ],
        ];
        let at = Time::from_seconds(0.5).expect("a time");
        for params in cases {
            let effect = Effect {
                fx: kerf_model::Id::new("noise.addgrain").unwrap(),
                version: 1,
                enabled: true,
                params: params.into_iter().collect(),
            };
            let mut cpu = image.clone();
            apply(
                &mut cpu,
                &effect,
                &Run {
                    at,
                    sequence_time: 0.5,
                    frame_rate: 24.0,
                    index: 0,
                    seed: 11,
                    per_source: 1.0,
                    masks: &[],
                    sounds: &[],
                    host: None,
                },
            );
            assert_ne!(cpu.px, image.px, "{:?} changes nothing", effect.params);
            let kernel = grain_kernel(&effect, at, (w, h), 1.0, 11).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 2e-3, "{:?}: differs by {worst:.2e}", effect.params);
        }
        assert!(kerf_gpu::shared().is_some(), "the device failed");
    }

    /// A picture of hues, grays, the corners of the cube, and every kind of alpha.
    fn colors(w: usize, h: usize) -> kerf_draw::Image {
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let (u, v) = (x as f32 / (w - 1) as f32, y as f32 / (h - 1) as f32);
                let c = match x % 7 {
                    0 => [v, v, v],
                    1 => [
                        f32::from(y % 2 == 0),
                        f32::from(y % 3 == 0),
                        f32::from(y % 5 == 0),
                    ],
                    2 => [u, u, 0.02],
                    _ => {
                        kerf_color::hsl_to_rgb(u, 0.2 + 0.8 * v, 0.1 + 0.8 * ((y % 9) as f32 / 8.0))
                            .map(kerf_color::srgb_to_linear)
                    }
                };
                let a = match y % 11 {
                    0 => 0.0,
                    1 | 2 => 0.35 + 0.5 * u,
                    _ => 1.0,
                };
                px.extend_from_slice(&[c[0] * a, c[1] * a, c[2] * a, a]);
            }
        }
        kerf_draw::Image { w, h, px }
    }

    /// The color effects with kernels, each way they can be set: an id and what a document says of it.
    fn color_cases() -> Vec<(&'static str, Vec<(&'static str, Value)>)> {
        let number = Value::Number;
        let choice = |word: &str| Value::Enum(word.into());
        let text = |text: &str| Value::Text(text.into());
        let color = |r, g, b| Value::Color(kerf_model::Rgba { r, g, b, a: 255 });
        vec![
            ("color.photofilter", vec![]),
            (
                "color.photofilter",
                vec![
                    ("filter", choice("cooling-filter-80")),
                    ("density", number(80.0)),
                ],
            ),
            (
                "color.photofilter",
                vec![
                    ("filter", choice("custom")),
                    ("color", color(64, 192, 255)),
                    ("density", number(100.0)),
                    ("preserveLuminosity", Value::Bool(false)),
                ],
            ),
            ("key.unmult", vec![]),
            ("key.unmult", vec![("backgroundColor", choice("white"))]),
            (
                "key.unmult",
                vec![("blackLevel", number(20.0)), ("softness", number(40.0))],
            ),
            (
                "key.unmult",
                vec![
                    ("backgroundColor", choice("white")),
                    ("whiteLevel", number(80.0)),
                    ("softness", number(30.0)),
                    ("removeColorMatting", Value::Bool(false)),
                    ("clipHdrResults", Value::Bool(false)),
                ],
            ),
            // No curve but the line it starts as: there and back, and nothing between.
            ("color.curves", vec![]),
            ("color.curves", vec![("rgb", text("0,0 0.5,0.7 1,1"))]),
            (
                "color.curves",
                vec![
                    ("red", text("0,0.1 0.4,0.3 1,0.9")),
                    ("blue", text("0,0 0.6,0.4 1,1")),
                ],
            ),
            // What has no alpha is given some.
            ("color.curves", vec![("alpha", text("0,0.2 1,0.8"))]),
            // The master goes below 0 and above 1, where the green curve is a line past its ends.
            (
                "color.curves",
                vec![
                    ("rgb", text("0.1,0 0.9,1")),
                    ("green", text("0,0.05 0.5,0.4 1,0.95")),
                ],
            ),
            ("color.huesaturation", vec![]),
            (
                "color.huesaturation",
                vec![
                    ("hue", number(40.0)),
                    ("saturation", number(30.0)),
                    ("lightness", number(-10.0)),
                ],
            ),
            ("color.huesaturation", vec![("saturation", number(-100.0))]),
            (
                "color.huesaturation",
                vec![
                    ("redsHue", number(60.0)),
                    ("redsSaturation", number(50.0)),
                    ("bluesLightness", number(-40.0)),
                    ("greensSaturation", number(-60.0)),
                    ("greensRangeStart", number(80.0)),
                    ("greensEndFalloff", number(0.0)),
                ],
            ),
            (
                "color.huesaturation",
                vec![
                    ("colorize", Value::Bool(true)),
                    ("colorizeHue", number(200.0)),
                    ("colorizeSaturation", number(60.0)),
                    ("colorizeLightness", number(20.0)),
                ],
            ),
            // A hue more than a turn back.
            (
                "color.huesaturation",
                vec![
                    ("colorize", Value::Bool(true)),
                    ("colorizeHue", number(-460.0)),
                    ("colorizeLightness", number(-30.0)),
                ],
            ),
            // The spill suppressor told its key: green, blue with what it takes put back as
            // light, and near the key's hue alone with the color taken out.
            ("key.advancedspill", vec![("method", choice("ultra"))]),
            (
                "key.advancedspill",
                vec![
                    ("method", choice("ultra")),
                    (
                        "ultraSettings/keyColor",
                        Value::Color(kerf_model::Rgba::rgb(20, 40, 230)),
                    ),
                    ("suppression", number(80.0)),
                    ("ultraSettings/spillRange", number(20.0)),
                    ("ultraSettings/lumaCorrection", number(60.0)),
                    ("ultraSettings/spillColorCorrection", number(40.0)),
                ],
            ),
            (
                "key.advancedspill",
                vec![
                    ("method", choice("ultra")),
                    (
                        "ultraSettings/keyColor",
                        Value::Color(kerf_model::Rgba::rgb(230, 30, 20)),
                    ),
                    ("ultraSettings/tolerance", number(30.0)),
                    ("ultraSettings/desaturate", number(70.0)),
                ],
            ),
            ("color.selectivecolor", vec![]),
            (
                "color.selectivecolor",
                vec![
                    ("details/reds/redsCyan", number(40.0)),
                    ("details/reds/redsBlack", number(-20.0)),
                    ("details/neutrals/neutralsYellow", number(30.0)),
                ],
            ),
            (
                "color.selectivecolor",
                vec![
                    ("method", choice("absolute")),
                    ("details/blues/bluesMagenta", number(50.0)),
                    ("details/whites/whitesBlack", number(30.0)),
                    ("details/blacks/blacksCyan", number(-40.0)),
                    ("details/cyans/cyansYellow", number(25.0)),
                    ("details/yellows/yellowsMagenta", number(-35.0)),
                ],
            ),
        ]
    }

    fn set(id: &str, params: &[(&'static str, Value)]) -> Effect {
        let params: Vec<(&str, Param)> = params
            .iter()
            .map(|(name, value)| (*name, Param::Static(value.clone())))
            .collect();
        effect(id, &params)
    }

    /// Curves, Hue/Saturation, Photo Filter, Selective Color, and Unmult, each kernel against the
    /// effect. The CPU encodes a picture from a table and the kernel by the curve itself, which is
    /// most of what there is between them.
    #[test]
    fn the_color_kernels_match_the_effects() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        let image = colors(96, 54);
        let mut failures = Vec::new();
        for (id, params) in color_cases() {
            let effect = set(id, &params);
            let mut cpu = image.clone();
            apply(&mut cpu, &effect, &run());
            let kernel =
                color_kernel(&effect, Time::ZERO, (image.w, image.h), 1.0).expect("a kernel");
            let mut frame = gpu.frame();
            let picture = frame.image(&image);
            let out = kernel.run(&mut frame, picture).expect("the stage builds");
            let drawn = frame.read_floats(&out).expect("read back");
            let worst = cpu
                .px
                .iter()
                .zip(&drawn)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            if worst > 2e-3 {
                failures.push(format!("{id} {params:?}: differs by {worst:.2e}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(kerf_gpu::shared().is_some(), "the device failed");
    }

    /// Wave 5 kept GPU kernels: Bilateral Blur, Dust & Scratches, Auto Levels/Contrast/Color,
    /// Shadow/Highlight, and Standard Auto-Spill against their CPU reference implementations.
    #[test]
    fn histogram_and_spatial_kept_kernels_match_the_effects() {
        let Some(gpu) = kerf_gpu::shared() else {
            eprintln!("no GPU; skipping");
            return;
        };
        let number = Value::Number;
        let choice = |s: &str| Value::Enum(s.into());
        type Case<'a> = (&'a str, Vec<(&'a str, Value)>, f64);
        let cases: Vec<Case<'_>> = vec![
            ("blur.bilateral", vec![], 0.0),
            (
                "blur.bilateral",
                vec![("radius", number(18.0)), ("threshold", number(25.0))],
                0.0,
            ),
            (
                "blur.bilateral",
                vec![
                    ("radius", number(6.0)),
                    ("threshold", number(15.0)),
                    ("colorize", Value::Bool(false)),
                ],
                0.0,
            ),
            ("blur.bilateral", vec![("radius", number(0.2))], 0.0),
            ("noise.dustscratches", vec![], 0.005),
            (
                "noise.dustscratches",
                vec![("radius", number(2.0)), ("threshold", number(12.0))],
                0.005,
            ),
            (
                "noise.dustscratches",
                vec![
                    ("radius", number(3.0)),
                    ("threshold", number(5.0)),
                    ("operateOnAlpha", Value::Bool(true)),
                ],
                0.005,
            ),
            ("noise.dustscratches", vec![("radius", number(0.0))], 0.0),
            ("color.autolevels", vec![], 0.0),
            (
                "color.autolevels",
                vec![
                    ("blackClip", number(5.0)),
                    ("whiteClip", number(5.0)),
                    ("blend", number(25.0)),
                ],
                0.0,
            ),
            ("color.autocontrast", vec![], 0.0),
            (
                "color.autocontrast",
                vec![
                    ("blackClip", number(3.0)),
                    ("whiteClip", number(4.0)),
                    ("blend", number(30.0)),
                ],
                0.0,
            ),
            ("color.autocolor", vec![], 0.0),
            (
                "color.autocolor",
                vec![
                    ("blackClip", number(2.0)),
                    ("whiteClip", number(2.0)),
                    ("snapNeutralMidtones", Value::Bool(true)),
                    ("blend", number(20.0)),
                ],
                0.0,
            ),
            ("color.shadowhighlight", vec![], 0.0),
            (
                "color.shadowhighlight",
                vec![
                    ("autoAmounts", Value::Bool(false)),
                    ("shadowAmount", number(50.0)),
                    ("highlightAmount", number(40.0)),
                    ("moreOptions/shadowRadius", number(12.0)),
                    ("moreOptions/highlightRadius", number(24.0)),
                    ("moreOptions/colorCorrection", number(30.0)),
                    ("moreOptions/midtoneContrast", number(20.0)),
                    ("blend", number(15.0)),
                ],
                0.0,
            ),
            (
                "color.shadowhighlight",
                vec![
                    ("autoAmounts", Value::Bool(true)),
                    ("moreOptions/shadowRadius", number(10.0)),
                    ("moreOptions/highlightRadius", number(10.0)),
                    ("moreOptions/blackClip", number(2.0)),
                    ("moreOptions/whiteClip", number(2.0)),
                ],
                0.0,
            ),
            (
                "key.advancedspill",
                vec![
                    ("method", choice("standard")),
                    ("suppression", number(85.0)),
                    ("ultraSettings/spillRange", number(40.0)),
                    ("ultraSettings/lumaCorrection", number(35.0)),
                ],
                0.0,
            ),
            ("distort.upscale", vec![("scale", number(100.0))], 0.0),
            (
                "distort.upscale",
                vec![("scale", number(200.0)), ("detail", number(20.0))],
                0.0,
            ),
            (
                "distort.upscale",
                vec![
                    ("scale", number(250.0)),
                    ("reduceNoise", number(40.0)),
                    ("detail", number(60.0)),
                    ("alpha", choice("bilinear")),
                ],
                0.0,
            ),
            (
                "distort.upscale",
                vec![("scale", number(150.0)), ("detail", number(0.0))],
                0.0,
            ),
        ];

        // Include green-, blue-, and red-dominant images so auto-spill argmax tests all 3 channels.
        let base = colors(96, 54);
        let tinted = |tint: [f32; 3]| -> kerf_draw::Image {
            let mut img = base.clone();
            for px in img.px.as_chunks_mut::<4>().0 {
                let a = px[3];
                if a > 1e-4 {
                    px[0] = (px[0] * tint[0]).min(a);
                    px[1] = (px[1] * tint[1]).min(a);
                    px[2] = (px[2] * tint[2]).min(a);
                }
            }
            img
        };

        let mut failures = Vec::new();
        for (id, params, allowed_flips) in cases {
            let imgs: Vec<(&str, kerf_draw::Image)> = if id == "key.advancedspill" {
                vec![
                    ("green-dom", tinted([0.3, 1.0, 0.3])),
                    ("blue-dom", tinted([0.3, 0.3, 1.0])),
                    ("red-dom", tinted([1.0, 0.3, 0.3])),
                ]
            } else {
                vec![("colors", base.clone())]
            };
            for (tag, image) in imgs {
                let effect = set(id, &params);
                let mut cpu = image.clone();
                apply(&mut cpu, &effect, &run());
                let kernel = color_kernel(&effect, Time::ZERO, (image.w, image.h), 1.0)
                    .unwrap_or_else(|| panic!("{id} {params:?} returned no kernel"));
                let mut frame = gpu.frame();
                let picture = frame.image(&image);
                let out = kernel.run(&mut frame, picture).expect("the stage builds");
                let drawn = frame.read_floats(&out).expect("read back");
                let mut worst = 0.0f32;
                let mut off = 0usize;
                for (a, b) in cpu.px.iter().zip(&drawn) {
                    let d = (a - b).abs();
                    worst = worst.max(d);
                    if d > 3e-3 {
                        off += 1;
                    }
                }
                let share = off as f64 / cpu.px.len() as f64;
                if share > allowed_flips {
                    failures.push(format!(
                        "{id} ({tag}) {params:?}: worst {worst:.2e}, {:.3}% off (> {:.3}%)",
                        share * 100.0,
                        allowed_flips * 100.0
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(kerf_gpu::shared().is_some(), "the device failed");
    }

    /// Photo Filter and Unmult are written once in `kerf_kernel`; as `f32`, between the CPU's own way
    /// there and back, they come to the very values the effects come to, with no GPU to say so.
    #[test]
    fn color_kernels_from_one_source_are_the_effects_to_the_bit() {
        use crate::video::vfx::gpu::{KeptColor, Kernel};
        let image = colors(96, 54);
        let number = Value::Number;
        // A hard edge too, which a kernel on a GPU may put a pixel either side of.
        let hard = [
            (
                "key.unmult",
                vec![("softness", number(0.0)), ("blackLevel", number(30.0))],
            ),
            (
                "key.unmult",
                vec![
                    ("backgroundColor", Value::Enum("white".into())),
                    ("softness", number(0.0)),
                ],
            ),
        ];
        let mut held = 0;
        for (id, params) in color_cases().into_iter().chain(hard) {
            let effect = set(id, &params);
            let Some(Kernel::Kept(kept)) =
                color_kernel(&effect, Time::ZERO, (image.w, image.h), 1.0)
            else {
                panic!("{id} has no kernel");
            };
            let mut twin = encoded(&image);
            match &*kept {
                KeptColor::PhotoFilter(told) => {
                    for px in &mut twin.data {
                        *px = kerf_kernel::photo_filter(*px, told);
                    }
                }
                KeptColor::Unmult(told) => {
                    for px in &mut twin.data {
                        *px = kerf_kernel::unmult(*px, told);
                    }
                }
                // Nothing between there and back, and the rest are written by hand.
                KeptColor::Through => {}
                _ => continue,
            }
            let twin = Buf {
                img: twin,
                offset: [0.0; 2],
                scale: 1.0,
            };
            let mut drawn = image.clone();
            decode_into(&twin, &mut drawn, 1.0);
            let mut cpu = image.clone();
            apply(&mut cpu, &effect, &run());
            // (equal rather than the same bits: a zero may come out with another sign)
            assert!(drawn.px == cpu.px, "{id} {params:?}");
            held += 1;
        }
        assert_eq!(held, 3 + 4 + 2 + 2);
    }

    use super::*;
    use kerf_model::Id;

    fn effect(id: &str, params: &[(&str, Param)]) -> Effect {
        Effect {
            fx: Id::new(id).unwrap(),
            version: 1,
            enabled: true,
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
        }
    }

    fn run<'a>() -> Run<'a> {
        Run {
            at: Time::ZERO,
            sequence_time: 0.0,
            frame_rate: 24.0,
            index: 0,
            seed: 0,
            per_source: 1.0,
            masks: &[],
            sounds: &[],
            host: None,
        }
    }
}
