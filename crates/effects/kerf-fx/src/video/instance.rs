//! A clip's Kerf effect as the FilmCraft effect it carries, at a time drawn: its parameters
//! read back from the way [`super::catalog`] writes them, and its LUT files read.

use super::catalog::{axes, carried, written, Written};
use super::project::{
    EffectDef, EffectInstance, Param as FxParam, ParamDef, ParamValue, Project, ProjectLut,
};
use crate::video::tick::Tick;
use kerf_draw::effect::Files;
use kerf_geom::Vec2;
use kerf_model::{Effect, Param, Rgba, Time, Value};
use std::collections::BTreeMap;

/// FilmCraft ticks per Kerf flick.
const TICKS_PER_FLICK: i64 =
    crate::video::tick::TICKS_PER_SECOND / kerf_model::time::FLICKS_PER_SECOND;

/// A Kerf time as FilmCraft's.
pub fn tick(time: Time) -> Tick {
    Tick(time.flicks().saturating_mul(TICKS_PER_FLICK))
}

fn time(tick: Tick) -> Time {
    Time::from_flicks(tick.0.div_euclid(TICKS_PER_FLICK))
}

/// The picture an effect runs on.
#[derive(Clone, Copy, Debug)]
pub struct Picture {
    /// Its size, in its own pixels.
    pub size: (usize, usize),
    /// How many of its pixels a source pixel is (FilmCraft's `px_scale`).
    pub per_source: f32,
}

impl Picture {
    /// A point across the picture (0 to 1) in source pixels, as FilmCraft writes points.
    fn source_point(self, x: f64, y: f64) -> Vec2 {
        let per_source = f64::from(self.per_source.max(1e-6));
        Vec2::new(
            x * self.size.0 as f64 / per_source,
            y * self.size.1 as f64 / per_source,
        )
    }
}

/// The FilmCraft effect a clip's `effect` carries, with its parameters at clip time `at` on
/// `picture`; `track` is the place (from 1, as FilmCraft's `Video 1`) of a picture track by id.
pub fn instance(
    effect: &Effect,
    at: Time,
    picture: Picture,
    track: &dyn Fn(&str) -> Option<usize>,
) -> Option<EffectInstance> {
    let def = carried(effect.fx.as_str())?;
    let mut params = BTreeMap::new();
    for param in &def.params {
        let value = read(def, param, effect, at, picture, track)
            .unwrap_or_else(|| FxParam::new(param.default.clone()));
        params.insert(param.id.to_owned(), value);
    }
    Some(EffectInstance {
        effect: def.id.to_owned(),
        enabled: true,
        params,
    })
}

/// Whether `effect` at clip time `at` leaves any picture as it is, as a grade does at no amount, so
/// that drawing can go on as if it were not there, down to the byte.
pub fn leaves_alone(effect: &Effect, at: Time, working: kerf_color::WorkingSpace) -> bool {
    if !matches!(effect.fx.as_str(), "color.lumetri" | "color.levels") {
        return false;
    }
    let on = Picture {
        size: (1, 1),
        per_source: 1.0,
    };
    let Some(instance) = instance(effect, at, on, &|_| None) else {
        return false;
    };
    let cx = super::effects::FxCtx {
        t: tick(at),
        px_scale: 1.0,
        seconds: at.seconds(),
        timecode: "",
        clip_name: "",
        project: None,
        env: None,
        frame_rate: 24.0,
        working,
    };
    super::gpufx::FxOp::eval(&instance, &cx, 1, 1).is_some_and(|op| op.leaves_alone())
}

/// What a FilmCraft effect knows beyond its parameters as it runs.
pub struct Run<'a> {
    /// The sequence's working color space, which Lumetri grades in.
    pub working: kerf_color::WorkingSpace,
    /// Clip time.
    pub at: Time,
    /// How many of the picture's pixels a source pixel is.
    pub per_source: f32,
    /// The sequence's timecode now, for burn-ins.
    pub timecode: &'a str,
    pub clip_name: &'a str,
    /// The LUT files the effect names.
    pub library: Option<&'a Project>,
    /// The clip's other frames and the sequence's other tracks; none on an adjustment layer.
    pub env: Option<&'a dyn super::vfx::FxEnv>,
    pub frame_rate: f64,
}

/// Run a FilmCraft effect on `picture`, premultiplied linear light.
pub fn apply(picture: &mut kerf_draw::Image, instance: &EffectInstance, run: &Run) {
    let cx = super::effects::FxCtx {
        t: tick(run.at),
        px_scale: run.per_source,
        seconds: run.at.seconds(),
        timecode: run.timecode,
        clip_name: run.clip_name,
        project: run.library,
        env: run.env,
        frame_rate: run.frame_rate,
        working: run.working,
    };
    super::effects::apply(picture, instance, &cx);
}

pub use super::vfx::gpu::OpDomain;

/// An effect as the GPU runs it.
#[derive(Clone, Debug, PartialEq)]
pub enum GpuEffect {
    Op(super::gpufx::FxOp),
    Kernel(super::vfx::gpu::Kernel),
    Correct(kerf_draw::correct::Correction),
}

impl GpuEffect {
    /// The effect on `picture` with each pixel brought under 1 and put back, for a picture holding
    /// values over 1 and an effect written for 0 to 1.
    pub fn run_held(
        &self,
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
    ) -> Option<kerf_gpu::Picture> {
        super::vfx::gpu::Kernel::held(frame, picture, |frame, unit| self.run(frame, unit))
    }

    /// The effect on `picture` with each pixel brought inside BT.709 and put back, for a picture
    /// holding colors past it and an effect that only keeps what is above 1.
    pub fn run_in_gamut(
        &self,
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
    ) -> Option<kerf_gpu::Picture> {
        super::vfx::gpu::Kernel::in_gamut(frame, picture, |frame, inside| self.run(frame, inside))
    }

    /// The effect as a fusible pointwise [`kerf_kernel::fusion::PixelOp`], when covered.
    pub fn as_pixel_op(&self) -> Option<kerf_kernel::fusion::PixelOp> {
        match self {
            Self::Op(op) => super::gpu::as_pixel_op(op),
            Self::Kernel(super::vfx::gpu::Kernel::Cineon { way, told }) => {
                Some(kerf_kernel::fusion::PixelOp::Cineon {
                    way: *way,
                    told: *told,
                })
            }
            Self::Kernel(super::vfx::gpu::Kernel::Kept(kept)) => match kept.as_ref() {
                super::vfx::gpu::KeptColor::PhotoFilter(told) => {
                    Some(kerf_kernel::fusion::PixelOp::PhotoFilter { told: *told })
                }
                super::vfx::gpu::KeptColor::Unmult(told) => {
                    Some(kerf_kernel::fusion::PixelOp::Unmult { told: *told })
                }
                super::vfx::gpu::KeptColor::Curves { curved, table } => {
                    super::vfx::gpu::curves_as_tone_lut(*curved, table)
                        .map(|lut| kerf_kernel::fusion::PixelOp::ToneLut1D { lut })
                }
                _ => None,
            },
            Self::Kernel(_) => None,
            Self::Correct(c) => Some(kerf_kernel::fusion::PixelOp::ColorBasic {
                exposure: c.exposure,
                gain: c.gain,
                contrast: c.contrast,
                brightness: c.brightness,
                saturation: c.saturation,
                gamma: c.gamma,
                shadows: c.shadows,
                highlights: c.highlights,
                vibrance: c.vibrance,
            }),
        }
    }

    /// The effect as a fusible spatial [`kerf_kernel::spatial::SpatialOp`] (`Resample` or `Crop`),
    /// when covered.
    pub fn as_spatial_op(&self) -> Option<kerf_kernel::spatial::SpatialOp> {
        match self {
            Self::Op(op) => super::gpu::as_spatial_op(op),
            Self::Kernel(_) | Self::Correct(_) => None,
        }
    }

    /// The effect as a fusible spatial [`kerf_kernel::spatial::SpatialOp`] annotated with whether
    /// a `Resample` covers the full `(w, h)` frame (enabling exact `PGL(3)` homography folding).
    pub fn as_spatial_op_sized(&self, size: (u32, u32)) -> Option<kerf_kernel::spatial::SpatialOp> {
        match self {
            Self::Op(op) => super::gpu::as_spatial_op_sized(op, size),
            Self::Kernel(_) | Self::Correct(_) => None,
        }
    }

    /// Whether this effect can participate in the bounded Fiber-Bundle E-Graph pipeline compiler.
    pub fn as_pipeline_stage(
        &self,
        size: (u32, u32),
    ) -> Option<kerf_kernel::egraph::PipelineStage> {
        if let Some(sp) = self.as_spatial_op_sized(size) {
            Some(kerf_kernel::egraph::PipelineStage::Spatial(sp))
        } else {
            self.as_pixel_op()
                .map(kerf_kernel::egraph::PipelineStage::Pixel)
        }
    }

    /// Whether this single effect prefers execution through the fused E-Graph path even alone.
    pub fn prefers_fused(&self) -> bool {
        if matches!(
            self,
            Self::Op(super::gpufx::FxOp::Resample(r)) if r.ewa
        ) {
            return true;
        }
        self.as_pixel_op()
            .is_some_and(|op| op.kind().prefers_fused())
    }

    /// Optimize and execute a contiguous sequence of fusible [`GpuEffect`]s through the bounded
    /// Fiber-Bundle E-Graph compiler.
    pub fn run_effect_chain(
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
        effects: &[&Self],
    ) -> Option<kerf_gpu::Picture> {
        let size = (picture.w, picture.h);
        let stages: Vec<kerf_kernel::egraph::PipelineStage> = effects
            .iter()
            .filter_map(|e| e.as_pipeline_stage(size))
            .collect();
        super::gpu::run_pipeline(frame, picture, &stages)
    }

    /// Optimize and execute a contiguous sequence of fusible spatial/pointwise stages through the
    /// bounded Fiber-Bundle E-Graph compiler.
    pub fn run_pipeline(
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
        stages: &[kerf_kernel::egraph::PipelineStage],
    ) -> Option<kerf_gpu::Picture> {
        super::gpu::run_pipeline(frame, picture, stages)
    }

    /// The effect as a fusible `Crop` spatial op (commutable past RGB-only pointwise ops).
    pub fn as_crop_op(&self) -> Option<kerf_kernel::spatial::SpatialOp> {
        self.as_spatial_op()
            .filter(|op| matches!(op, kerf_kernel::spatial::SpatialOp::Crop { .. }))
    }

    /// Run a spatial entry fused with a trailing chain of pointwise ops in a single GPU dispatch.
    pub fn run_spatial_fused(
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
        spatial: kerf_kernel::spatial::SpatialOp,
        tail: &[kerf_kernel::fusion::PixelOp],
    ) -> Option<kerf_gpu::Picture> {
        super::gpu::run_spatial_fused(frame, picture, spatial, tail)
    }

    /// Run a chain of fusible pointwise ops in a single fused GPU dispatch.
    pub fn run_fused(
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
        ops: &[kerf_kernel::fusion::PixelOp],
    ) -> Option<kerf_gpu::Picture> {
        super::gpu::run_fused(frame, picture, ops)
    }

    /// The effect on `picture`, or `None` when its kernels did not build.
    pub fn run(
        &self,
        frame: &mut kerf_gpu::Frame<'static>,
        picture: kerf_gpu::Picture,
    ) -> Option<kerf_gpu::Picture> {
        match self {
            Self::Op(op) => super::gpu::run(frame, picture, std::slice::from_ref(op)),
            Self::Kernel(kernel) => kernel.run(frame, picture),
            Self::Correct(correction) => Some(frame.correct(picture, correction)),
        }
    }

    /// Conservative Domain-of-Definition (DoD) / Region-of-Interest (RoI) spatial semantics for
    /// this effect.
    pub fn domain_semantics(&self) -> OpDomain {
        use super::gpufx::FxOp;
        match self {
            Self::Kernel(kernel) => kernel.domain_semantics(),
            Self::Correct(c) => {
                let zero_offset = c.brightness.abs() <= 1e-6
                    && (c.contrast - 1.0).abs() <= 1e-6
                    && c.shadows.iter().all(|v| v.abs() <= 1e-6);
                if zero_offset {
                    OpDomain::Pointwise
                } else {
                    OpDomain::FullFrame
                }
            }
            Self::Op(op) => match op {
                FxOp::BlackWhite
                | FxOp::LeaveColor { .. }
                | FxOp::ChangeToColor { .. }
                | FxOp::ColorPass { .. } => OpDomain::Pointwise,
                FxOp::BrightnessContrast { br, co } | FxOp::ProcAmp { br, co, .. } => {
                    if (br + 0.5 * (1.0 - co)).abs() <= 1e-6 {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::Tint { black, amount, .. } => {
                    if (black[0].abs() + black[1].abs() + black[2].abs()) * amount.abs() <= 1e-6 {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::ColorBalance { sh, .. } => {
                    if sh.iter().all(|v| v.abs() <= 1e-6) {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::Gamma { g } => {
                    if *g > 0.0 {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::Levels { ib, ob, .. } => {
                    if *ib >= 0.0 && ob.abs() <= 1e-6 {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::Extract {
                    lo, soft, invert, ..
                } => {
                    if *invert || *lo < 0.0 || (*lo == 0.0 && *soft > 0.0) {
                        OpDomain::FullFrame
                    } else {
                        OpDomain::Pointwise
                    }
                }
                FxOp::Invert { .. } | FxOp::Vignette { .. } => OpDomain::FullFrame,
                FxOp::Resample(r) => OpDomain::Affine {
                    inv: r.inv,
                    rect: r.rect,
                },
                FxOp::Gaussian { rx, ry, repeat } => OpDomain::Stencil {
                    rx: rx.iter().copied().sum::<u32>() as i32,
                    ry: ry.iter().copied().sum::<u32>() as i32,
                    repeat_edge: *repeat,
                },
                FxOp::DirectionalBlur { dx, dy, steps } => {
                    if *steps < 2 {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::Stencil {
                            rx: (dx.abs() * 0.5).ceil() as i32 + 1,
                            ry: (dy.abs() * 0.5).ceil() as i32 + 1,
                            repeat_edge: true,
                        }
                    }
                }
                FxOp::Unsharp { rx, ry, amount, .. } => {
                    if *amount >= 0.0 {
                        OpDomain::Stencil {
                            rx: rx.iter().copied().sum::<u32>() as i32,
                            ry: ry.iter().copied().sum::<u32>() as i32,
                            repeat_edge: true,
                        }
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::Crop { x0, x1, y0, y1, .. } => OpDomain::Crop {
                    x0: x0.floor() as i32 - 1,
                    y0: y0.floor() as i32 - 1,
                    x1: x1.ceil() as i32 + 1,
                    y1: y1.ceil() as i32 + 1,
                },
                FxOp::AscCdl { offset, power, .. } => {
                    if offset.iter().all(|v| v.abs() <= 1e-6) && power.iter().all(|v| *v > 0.0) {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::ChannelMix { m } => {
                    if m.iter().all(|row| row[3].abs() <= 1e-6) {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::ColorReplace { target, sim, .. } => {
                    let black_dist =
                        (target[0] * target[0] + target[1] * target[1] + target[2] * target[2])
                            .sqrt();
                    if black_dist > *sim {
                        OpDomain::Pointwise
                    } else {
                        OpDomain::FullFrame
                    }
                }
                FxOp::AlphaAdjust {
                    ignore,
                    invert,
                    mask_only,
                    ..
                } => {
                    if *ignore || *invert || *mask_only {
                        OpDomain::FullFrame
                    } else {
                        OpDomain::Pointwise
                    }
                }
                FxOp::VideoLimiter { warn, .. } => {
                    if *warn {
                        OpDomain::FullFrame
                    } else {
                        OpDomain::Pointwise
                    }
                }
                FxOp::Lumetri {
                    contrast,
                    bl,
                    creative_on,
                    faded,
                    st,
                    vignette_on,
                    va,
                    look,
                    look_k,
                    wheels,
                    ..
                } => {
                    let has_vignette = *vignette_on && va.abs() > 1e-4;
                    let lifts_black = *faded > 1e-6
                        || *bl < -1e-6
                        || *contrast < -1e-4
                        || (*creative_on && st.iter().any(|&v| v > 0.5 + 1e-6))
                        || (*look > 0 && look_k.abs() > 1e-6)
                        || wheels.is_some();
                    if has_vignette || lifts_black {
                        OpDomain::FullFrame
                    } else {
                        OpDomain::Pointwise
                    }
                }
            },
        }
    }

    /// Return a copy of this effect shifted into a tight RoI subrectangle whose top-left sits at
    /// `(ox, oy)` in the full source picture, or `None` when the effect requires full-frame
    /// coordinates.
    pub fn shifted_for_roi(&self, ox: i32, oy: i32) -> Option<Self> {
        match self.domain_semantics() {
            OpDomain::FullFrame | OpDomain::Affine { .. } => None,
            OpDomain::Pointwise | OpDomain::Stencil { .. } => Some(self.clone()),
            OpDomain::Crop { .. } => match self {
                Self::Op(super::gpufx::FxOp::Crop {
                    x0,
                    x1,
                    y0,
                    y1,
                    feather,
                }) => Some(Self::Op(super::gpufx::FxOp::Crop {
                    x0: x0 - ox as f32,
                    x1: x1 - ox as f32,
                    y0: y0 - oy as f32,
                    y1: y1 - oy as f32,
                    feather: *feather,
                })),
                _ => None,
            },
        }
    }
}

/// `instance` on a picture of `size` as the GPU runs it, when it can run it as `apply` would.
pub fn gpu_effect(instance: &EffectInstance, run: &Run, size: (usize, usize)) -> Option<GpuEffect> {
    let cx = super::effects::FxCtx {
        t: tick(run.at),
        px_scale: run.per_source,
        seconds: run.at.seconds(),
        timecode: run.timecode,
        clip_name: run.clip_name,
        project: run.library,
        env: None,
        frame_rate: run.frame_rate,
        working: run.working,
    };
    if let Some(kernel) = super::vfx::gpu::Kernel::eval(instance, &cx, size) {
        return Some(GpuEffect::Kernel(kernel));
    }
    super::gpufx::FxOp::eval(instance, &cx, size.0, size.1)
        .filter(super::gpufx::FxOp::gpu_ok)
        .map(GpuEffect::Op)
}

/// A parameter as FilmCraft's effect reads it; `None` keeps FilmCraft's default.
fn read(
    def: &EffectDef,
    param: &ParamDef,
    effect: &Effect,
    at: Time,
    picture: Picture,
    track: &dyn Fn(&str) -> Option<usize>,
) -> Option<FxParam> {
    let get = |name: &str| effect.params.get(name).cloned();
    let one = |name: &str, convert: fn(&Value, &ParamValue) -> ParamValue| {
        let set = get(name)?;
        let default = param.default.clone();
        Some(over_time([set], at, move |[value]| {
            convert(value, &default)
        }))
    };
    match written(def.id, param) {
        Written::Number => one(param.id, |value, default| match value {
            Value::Number(n) => ParamValue::Float(*n),
            _ => default.clone(),
        }),
        Written::Bool => one(param.id, |value, default| match value {
            Value::Bool(b) => ParamValue::Bool(*b),
            _ => default.clone(),
        }),
        Written::Color => one(param.id, |value, default| match value {
            Value::Color(c) => ParamValue::Color(straight(*c)),
            _ => default.clone(),
        }),
        Written::Text => one(param.id, |value, default| match value {
            Value::Text(t) => ParamValue::Text(t.clone()),
            _ => default.clone(),
        }),
        Written::Choice(words) => {
            let word = text(&get(param.id)?.value_at(at))?;
            let index = words.iter().position(|w| *w == word)?;
            Some(FxParam::new(ParamValue::Choice(index as u32)))
        }
        Written::Track => {
            let id = text(&get(param.id)?.value_at(at))?;
            let place = if id.is_empty() {
                0
            } else {
                track(&id).unwrap_or(0)
            };
            Some(FxParam::new(ParamValue::Choice(place as u32)))
        }
        Written::Point { offset } => {
            let [x, y] = axes(param.id);
            let (sx, sy) = (get(&x), get(&y));
            if sx.is_none() && sy.is_none() && !offset {
                // Where the catalog starts it.
                let (fx, fy) = start(param);
                return Some(FxParam::new(ParamValue::Vec2(picture.source_point(fx, fy))));
            }
            let default = param.default.as_vec2().unwrap_or_default();
            let (dx, dy) = if offset {
                (
                    if default.x.is_nan() { 0.0 } else { default.x },
                    if default.y.is_nan() { 0.0 } else { default.y },
                )
            } else {
                start(param)
            };
            let sx = sx.unwrap_or(Param::Static(Value::Number(dx)));
            let sy = sy.unwrap_or(Param::Static(Value::Number(dy)));
            Some(over_time([sx, sy], at, move |[x, y]| {
                let (x, y) = (x.as_number().unwrap_or(dx), y.as_number().unwrap_or(dy));
                ParamValue::Vec2(if offset {
                    Vec2::new(x, y)
                } else {
                    picture.source_point(x, y)
                })
            }))
        }
        Written::Wheel => {
            let [x, y] = axes(param.id);
            let (sx, sy) = (get(&x), get(&y));
            if sx.is_none() && sy.is_none() {
                return None;
            }
            let zero = || Param::Static(Value::Number(0.0));
            Some(over_time(
                [sx.unwrap_or_else(zero), sy.unwrap_or_else(zero)],
                at,
                |[x, y]| {
                    ParamValue::Vec2(Vec2::new(
                        x.as_number().unwrap_or(0.0),
                        y.as_number().unwrap_or(0.0),
                    ))
                },
            ))
        }
        Written::Curve => {
            let text = text(&get(param.id)?.value_at(at))?;
            Some(FxParam::new(ParamValue::Curve(curve(&text)?)))
        }
        Written::Lut => {
            let path = get(param.id)
                .and_then(|p| text(&p.value_at(at)))
                .filter(|p| !p.trim().is_empty());
            let camera = (param.id == "input_lut")
                .then(|| get("camera_lut").and_then(|p| text(&p.value_at(at))))
                .flatten()
                .filter(|c| c != "none");
            let spec = match (path, camera) {
                (Some(path), _) => format!("lib:{path}"),
                (None, Some(camera)) => format!("builtin:{camera}"),
                (None, None) => return None,
            };
            Some(FxParam::new(ParamValue::Text(spec)))
        }
    }
}

/// A parameter from Kerf parameters `set`, as `convert` reads their values: its value at `at`,
/// and, when any of them animate, at any time.
fn over_time<const N: usize>(
    set: [Param; N],
    at: Time,
    convert: impl Fn([&Value; N]) -> ParamValue + Send + Sync + 'static,
) -> FxParam {
    let values = |time: Time| set.each_ref().map(|p| p.value_at(time));
    let now = {
        let v = values(at);
        convert(v.each_ref())
    };
    if set.iter().all(|p| matches!(p, Param::Static(_))) {
        return FxParam::new(now);
    }
    FxParam::over_time(now, move |t| {
        let v = set.each_ref().map(|p| p.value_at(time(t)));
        convert(v.each_ref())
    })
}

/// Where the catalog starts a point, across the picture.
fn start(param: &ParamDef) -> (f64, f64) {
    let v = param
        .default
        .as_vec2()
        .unwrap_or(Vec2::new(f64::NAN, f64::NAN));
    let (ax, ay) = (0.5, if param.id == "end" { 1.0 } else { 0.5 });
    (
        if v.x.is_nan() { ax } else { 0.0 },
        if v.y.is_nan() { ay } else { 0.0 },
    )
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::Text(t) | Value::Enum(t) => Some(t.clone()),
        _ => None,
    }
}

/// A Kerf color as FilmCraft's: sRGB-encoded, straight.
fn straight(c: Rgba) -> [f32; 4] {
    [c.r, c.g, c.b, c.a].map(|v| f32::from(v) / 255.0)
}

/// A curve's `x,y` points, sorted by `x`; `None` when one does not read.
pub(crate) fn curve(text: &str) -> Option<Vec<[f32; 2]>> {
    let mut points = Vec::new();
    for point in text.split_whitespace() {
        let (x, y) = point.split_once(',')?;
        let (x, y): (f32, f32) = (x.trim().parse().ok()?, y.trim().parse().ok()?);
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        points.push([x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)]);
    }
    points.sort_by(|a, b| a[0].total_cmp(&b[0]));
    Some(points)
}

/// The LUT files `effect` names, by the path its parameters give.
fn lut_paths(effect: &Effect) -> Vec<&String> {
    let Some(def) = carried(effect.fx.as_str()) else {
        return Vec::new();
    };
    def.params
        .iter()
        .filter(|param| written(def.id, param) == Written::Lut)
        .filter_map(|param| match effect.params.get(param.id) {
            Some(Param::Static(Value::Text(path))) if !path.trim().is_empty() => Some(path),
            _ => None,
        })
        .collect()
}

/// The file at `path` as text.
fn lut_text(path: &str) -> Result<std::sync::Arc<str>, String> {
    std::fs::read_to_string(path)
        .map(crate::video::luts::shared_text)
        .map_err(|error| format!("cannot read LUT `{path}`: {error}"))
}

/// A LUT file as Lumetri reads it (`lib:<path>`).
fn lut(path: &str, text: std::sync::Arc<str>) -> ProjectLut {
    let format = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("cube")
        .to_ascii_lowercase();
    ProjectLut {
        id: path.to_owned(),
        name: path.to_owned(),
        source_path: Some(path.to_owned()),
        format,
        text,
    }
}

/// Read the LUT files `effect` names into `files`, each once. A file that cannot be read is an
/// error naming it.
pub fn read_luts(effect: &Effect, files: &mut Files) -> Result<(), String> {
    for path in lut_paths(effect) {
        if files.text(path).is_none() {
            files.insert(path.as_str(), lut_text(path)?);
        }
    }
    Ok(())
}

/// The LUT files `effect` names, from those the program had read; none when it names none.
pub fn luts(effect: &Effect, files: &Files) -> Option<Project> {
    let mut library = Project::new("kerf");
    for path in lut_paths(effect) {
        if let Some(text) = files
            .text(path)
            .filter(|_| library.luts.iter().all(|l| l.id != *path))
        {
            library.luts.push(lut(path, text.clone()));
        }
    }
    (!library.luts.is_empty()).then_some(library)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::effects::{apply, FxCtx};
    use kerf_draw::Image;
    use kerf_model::{Catalog, Id};

    fn effect(id: &str, params: &[(&str, Param)]) -> Effect {
        Effect {
            fx: Id::new(id).unwrap(),
            version: 2,
            enabled: true,
            params: params
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        }
    }

    #[test]
    fn every_carried_effect_runs_from_its_catalog_defaults() {
        let catalog = Catalog::builtin();
        for (id, _) in crate::video::catalog::definitions() {
            let def = catalog
                .fx(id)
                .unwrap_or_else(|| panic!("the catalog lists {id}"));
            // Every parameter set to its catalog default reads as FilmCraft's default.
            let params: Vec<(&str, Param)> = def
                .params
                .iter()
                .map(|p| (p.name.as_str(), Param::Static(p.default.clone())))
                .collect();
            let set = instance(
                &effect(id, &params),
                Time::ZERO,
                Picture {
                    size: (24, 16),
                    per_source: 1.0,
                },
                &|_| None,
            )
            .unwrap();
            let bare = instance(
                &effect(id, &[]),
                Time::ZERO,
                Picture {
                    size: (24, 16),
                    per_source: 1.0,
                },
                &|_| None,
            )
            .unwrap();
            for (name, param) in &bare.params {
                let read = &set.params[name].value;
                let close = match (read, &param.value) {
                    (ParamValue::Color(a), ParamValue::Color(b)) => a
                        .iter()
                        .zip(b)
                        .all(|(a, b)| (a - b).abs() <= 0.5 / 255.0 + 1e-6),
                    (a, b) => a == b,
                };
                assert!(close, "{id}: {name} reads {read:?}, not {:?}", param.value);
            }
            let mut picture = Image::filled(24, 16, [0.2, 0.4, 0.1, 1.0]);
            let cx = FxCtx {
                t: Tick(0),
                px_scale: 1.0,
                seconds: 0.0,
                timecode: "00:00:00:00",
                clip_name: "clip",
                project: None,
                env: None,
                frame_rate: 24.0,
                working: kerf_color::WorkingSpace::Rec709,
            };
            apply(&mut picture, &set, &cx);
            assert!(picture.px.iter().all(|v| v.is_finite()), "{id}");
        }
    }
}
