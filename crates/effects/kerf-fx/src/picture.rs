//! This crate's effects as the compositor runs them, each a
//! [`PictureEffect`]: the color correction and the Gaussian blur every Kerf
//! has had, the EffectCraft effects Kerf keeps ([`crate::kept`]), and the
//! video effects carried from FilmCraft ([`crate::video`]). The
//! compositor finds them by id beside the other crates' effects, and need
//! not know which of these one is.

use crate::kept;
use crate::video::catalog::CARRIED;
use crate::video::instance::{self, Picture};
use crate::video::project::EffectInstance;
use crate::video::vfx::{self, FxEnv};
use kerf_draw::correct::Correction;
use kerf_draw::effect::{EffectHost, EffectRun, Files, PictureEffect};
use kerf_draw::{blur, Affine, Image};
use kerf_model::{Effect, Time};
use std::collections::HashMap;
use std::sync::OnceLock;

/// This crate's effect with the catalog id `id`.
pub fn effect(id: &str) -> Option<&'static dyn PictureEffect> {
    all().get(id).map(|effect| &**effect as &dyn PictureEffect)
}

/// Every effect of this crate.
pub fn effects() -> impl Iterator<Item = &'static dyn PictureEffect> {
    all().values().map(|effect| &**effect as &dyn PictureEffect)
}

/// Where and when a kernel of one of this crate's effects would run: what the compositor
/// knows of a clip's picture before any of it is drawn.
pub struct KernelRun<'a> {
    /// The time in the clip, and the sequence's timecode then.
    pub at: Time,
    pub timecode: &'a str,
    /// The picture's size, how many of its pixels a source pixel is, and how many a canvas
    /// pixel is.
    pub size: (usize, usize),
    pub per_source: f64,
    pub per_canvas: f64,
    /// A number of the clip's and the effect's own, for what is drawn by chance.
    pub seed: u32,
    pub working: kerf_color::WorkingSpace,
    pub clip_name: &'a str,
    pub sequence_name: &'a str,
    pub media_timecode: &'a dyn Fn() -> String,
    pub frame_rate: f64,
    pub files: &'a Files,
    /// A picture track's place from 1, by its id.
    pub track: &'a dyn Fn(&str) -> Option<usize>,
}

/// What an effect is on the GPU.
pub enum OnGpu {
    /// It changes nothing as it is set, and there is nothing to run.
    Nothing,
    Effect(instance::GpuEffect),
    /// Track Matte Key (`key.trackmatte`): multiplies the layer by 0-based video track `track`.
    TrackMatte {
        track: usize,
        use_luma: bool,
        reverse: bool,
    },
    /// Posterize Time (`time.posterizetime`): replaces the layer with the clip evaluated `dt`
    /// seconds earlier (up to this effect index, with nested temporal effects skipped).
    PosterizeTime {
        dt: f64,
    },
    /// Tight premultiplied linear HUD overlay patch (`text.timecode`, `text.clipname`,
    /// `text.burnin`) composited directly over the GPU picture at `(x0, y0)`.
    Overlay {
        patch: Image,
        x0: i32,
        y0: i32,
        key: String,
    },
    /// L1-optimal temporal camera warp (`transform.autoreframe`, `distort.warpstabilizer`),
    /// whose trajectory is solved via cached analysis and executed natively on the GPU texture.
    TemporalWarp(Box<EffectInstance>),
    /// Physically-based multiscale anamorphic HDR optical bloom (`stylize.bloom@1`).
    Bloom(kerf_gpu::pyramid::BloomSpec),
}

/// An effect of this crate as the GPU runs it, beside how the CPU does: the same effect,
/// found by the same id, so that what plans a frame for the GPU asks the effect and not a
/// table of names.
pub trait KernelEffect: PictureEffect {
    /// Its kernel for `effect` as `run` has it: none where it has none, or none for these
    /// settings, and the frame is the CPU's.
    fn on_gpu(&self, _effect: &Effect, _run: &KernelRun) -> Option<OnGpu> {
        None
    }
}

/// This crate's effect with the catalog id `id`, as the GPU runs it.
pub fn kernel(id: &str) -> Option<&'static dyn KernelEffect> {
    all().get(id).map(|effect| &**effect as &dyn KernelEffect)
}

type Boxed = Box<dyn KernelEffect + Send>;

fn all() -> &'static HashMap<&'static str, Boxed> {
    static ALL: OnceLock<HashMap<&'static str, Boxed>> = OnceLock::new();
    ALL.get_or_init(|| {
        let basics: [Boxed; 3] = [Box::new(Correct), Box::new(Gaussian), Box::new(Bloom)];
        let kept = kept::KEPT.iter().map(|id| Box::new(Kept(id)) as Boxed);
        let carried = CARRIED
            .iter()
            .map(|(_, id, ..)| Box::new(Carried(id)) as Boxed);
        let mut all = HashMap::new();
        for effect in basics.into_iter().chain(kept).chain(carried) {
            all.entry(effect.id()).or_insert(effect);
        }
        all
    })
}

/// `color.basic`: brightness, contrast, saturation, and gamma.
struct Correct;

impl PictureEffect for Correct {
    fn id(&self) -> &'static str {
        "color.basic"
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun) {
        let correction = Correction::new(&|name| run.number(effect, name));
        if !correction.is_identity() {
            picture.map_encoded(|rgb| correction.apply(rgb));
        }
    }
}

impl KernelEffect for Correct {
    fn on_gpu(&self, effect: &Effect, run: &KernelRun) -> Option<OnGpu> {
        let correction = Correction::new(&|name| number(effect, name, run.at));
        Some(if correction.is_identity() {
            OnGpu::Nothing
        } else {
            OnGpu::Effect(instance::GpuEffect::Correct(correction))
        })
    }
}

/// A number parameter of `effect` at `at`, or the catalog's when it sets none.
fn number(effect: &Effect, name: &str, at: Time) -> f64 {
    match effect.params.get(name) {
        Some(param) => param.value_at(at).as_number().unwrap_or(0.0),
        None => kerf_model::Catalog::builtin()
            .fx(effect.fx.as_str())
            .and_then(|def| def.find(name))
            .and_then(|def| def.default.as_number())
            .unwrap_or(0.0),
    }
}

/// `blur.gaussian`.
struct Gaussian;

impl PictureEffect for Gaussian {
    fn id(&self) -> &'static str {
        "blur.gaussian"
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun) {
        // Half the radius, in canvas pixels, as the render graph blurred.
        let sigma = (run.number(effect, "radius") / 2.0 * run.per_canvas) as f32;
        blur::gaussian(picture, sigma, sigma, true);
    }
}

impl KernelEffect for Gaussian {
    fn on_gpu(&self, effect: &Effect, run: &KernelRun) -> Option<OnGpu> {
        let sigma = (number(effect, "radius", run.at) / 2.0 * run.per_canvas) as f32;
        let (across, down) = blur::gaussian_radii(run.size.0, run.size.1, sigma, sigma);
        let radii = |radii: Vec<usize>| radii.into_iter().map(|r| r as u32).collect();
        Some(OnGpu::Effect(instance::GpuEffect::Op(
            crate::video::gpufx::FxOp::Gaussian {
                rx: radii(across),
                ry: radii(down),
                repeat: true,
            },
        )))
    }
}

/// A color parameter of `effect` at `at`, or the catalog's default when unset.
fn color(effect: &Effect, name: &str, at: Time) -> kerf_model::Rgba {
    match effect.params.get(name) {
        Some(param) => match param.value_at(at) {
            kerf_model::Value::Color(c) => c,
            _ => kerf_model::Rgba::WHITE,
        },
        None => kerf_model::Catalog::builtin()
            .fx(effect.fx.as_str())
            .and_then(|def| def.find(name))
            .and_then(|def| match def.default {
                kerf_model::Value::Color(c) => Some(c),
                _ => None,
            })
            .unwrap_or(kerf_model::Rgba::WHITE),
    }
}

fn bloom_spec(effect: &Effect, at: Time, per_canvas: f64) -> kerf_gpu::pyramid::BloomSpec {
    let tint = color(effect, "tint", at);
    let lin = kerf_draw::source::premultiplied(kerf_model::Rgba::rgb(tint.r, tint.g, tint.b));
    kerf_gpu::pyramid::BloomSpec {
        threshold: number(effect, "threshold", at) as f32,
        knee: number(effect, "knee", at) as f32,
        intensity: number(effect, "intensity", at) as f32,
        radius: (number(effect, "radius", at) * per_canvas) as f32,
        scatter: number(effect, "scatter", at) as f32,
        anamorphic: number(effect, "anamorphic", at) as f32,
        tint: [lin[0], lin[1], lin[2]],
    }
}

/// `stylize.bloom`: physically-based multiscale anamorphic HDR optical bloom.
struct Bloom;

impl PictureEffect for Bloom {
    fn id(&self) -> &'static str {
        "stylize.bloom"
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun) {
        let spec = bloom_spec(effect, run.at, run.per_canvas);
        if spec.intensity <= 0.0 || spec.radius <= 0.25 {
            return;
        }
        *picture = kerf_gpu::pyramid::anamorphic_bloom_cpu(picture, spec);
    }
}

impl KernelEffect for Bloom {
    fn on_gpu(&self, effect: &Effect, run: &KernelRun) -> Option<OnGpu> {
        let spec = bloom_spec(effect, run.at, run.per_canvas);
        Some(if spec.intensity <= 0.0 || spec.radius <= 0.25 {
            OnGpu::Nothing
        } else {
            OnGpu::Bloom(spec)
        })
    }
}

/// An EffectCraft effect Kerf keeps.
struct Kept(&'static str);

impl PictureEffect for Kept {
    fn id(&self) -> &'static str {
        self.0
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun) {
        let run = kept::Run {
            at: run.at,
            sequence_time: run.sequence_at.seconds(),
            frame_rate: run.frame_rate,
            index: run.index,
            seed: run.seed,
            per_source: run.per_source,
            masks: run.masks,
            sounds: run.sounds,
            host: run.host,
        };
        kept::apply(picture, effect, &run);
    }
}

impl KernelEffect for Kept {
    fn on_gpu(&self, effect: &Effect, run: &KernelRun) -> Option<OnGpu> {
        let kernel = match self.0 {
            "blur.radialzoom" => {
                kept::radial_zoom_kernel(effect, run.at, run.size, run.per_source)?
            }
            "key.keycleaner" => kept::key_cleaner_kernel(effect, run.at, run.size, run.per_source)?,
            "matte.simplechoker" => kept::choker_kernel(effect, run.at, run.size, run.per_source)?,
            "distort.opticscompensation" => {
                kept::optics_kernel(effect, run.at, run.size, run.per_source)?
            }
            "noise.addgrain" => {
                kept::grain_kernel(effect, run.at, run.size, run.per_source, run.seed)?
            }
            "blur.bilateral"
            | "color.autocolor"
            | "color.autocontrast"
            | "color.autolevels"
            | "color.curves"
            | "color.huesaturation"
            | "color.photofilter"
            | "color.selectivecolor"
            | "color.shadowhighlight"
            | "distort.upscale"
            | "key.unmult"
            | "key.advancedspill"
            | "noise.dustscratches" => {
                kept::color_kernel(effect, run.at, run.size, run.per_source)?
            }
            _ => return None,
        };
        Some(OnGpu::Effect(instance::GpuEffect::Kernel(kernel)))
    }
}

/// A video effect carried from FilmCraft.
struct Carried(&'static str);

impl PictureEffect for Carried {
    fn id(&self) -> &'static str {
        self.0
    }

    fn prepare(&self, effect: &Effect, files: &mut Files) -> Result<(), String> {
        instance::read_luts(effect, files)
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun) {
        let on = Picture {
            size: (picture.w, picture.h),
            per_source: run.per_source as f32,
        };
        let Some(instance) = carried_instance(effect, run, on) else {
            return;
        };
        // One that reads the clip's other frames is left out of a picture drawn for another.
        if run.nested && vfx::is_temporal(&instance.effect) {
            return;
        }
        let env = run.host.map(|host| Env { host, run });
        let library = instance::luts(effect, run.files);
        let run = instance::Run {
            working: run.working,
            at: run.at,
            per_source: run.per_source as f32,
            timecode: run.timecode,
            clip_name: run.clip_name,
            library: library.as_ref(),
            env: env.as_ref().map(|env| env as &dyn FxEnv),
            frame_rate: run.frame_rate,
        };
        instance::apply(picture, &instance, &run);
    }
}

impl KernelEffect for Carried {
    fn on_gpu(&self, effect: &Effect, run: &KernelRun) -> Option<OnGpu> {
        let on = Picture {
            size: run.size,
            per_source: run.per_source as f32,
        };
        let Some(instance) = instance::instance(effect, run.at, on, run.track) else {
            return Some(OnGpu::Nothing);
        };
        if instance.effect == "track_matte" {
            let choice = |key: &str| {
                instance.params.get(key).map_or(0, |p| match p.value {
                    crate::video::project::ParamValue::Choice(v) => v,
                    _ => 0,
                })
            };
            let flag = |key: &str| {
                instance.params.get(key).is_some_and(|p| {
                    matches!(p.value, crate::video::project::ParamValue::Bool(true))
                })
            };
            let idx = choice("matte") as usize;
            if idx == 0 {
                return Some(OnGpu::Nothing);
            }
            return Some(OnGpu::TrackMatte {
                track: idx - 1,
                use_luma: choice("composite") == 1,
                reverse: flag("reverse"),
            });
        }
        if instance.effect == "posterize_time" {
            let rate = instance
                .params
                .get("rate")
                .map_or(24.0, |p| match p.value {
                    crate::video::project::ParamValue::Float(v) => v,
                    _ => 24.0,
                })
                .max(0.01);
            let t = run.at.seconds();
            let q = (t * rate + 1e-6).floor() / rate;
            let dt = q - t;
            if dt.abs() < 1e-6 {
                return Some(OnGpu::Nothing);
            }
            return Some(OnGpu::PosterizeTime { dt });
        }
        if matches!(
            instance.effect.as_str(),
            "timecode" | "clip_name" | "metadata_burnin"
        ) {
            struct BurninEnv<'a> {
                frame_rate: f64,
                media_timecode: String,
                clip_name: &'a str,
                sequence_name: &'a str,
                size: (u32, u32),
            }
            impl FxEnv for BurninEnv<'_> {
                fn frame(&self, _: f64, _: &EffectInstance) -> Option<Image> {
                    None
                }
                fn source_frame(&self, _: f64, _: f32) -> Option<Image> {
                    None
                }
                fn track(&self, _: usize) -> Option<Image> {
                    None
                }
                fn layer_to_output(&self) -> Affine {
                    Affine::IDENTITY
                }
                fn clip_seconds(&self) -> f64 {
                    0.0
                }
                fn clip_offset(&self) -> f64 {
                    0.0
                }
                fn frame_rate(&self) -> f64 {
                    self.frame_rate
                }
                fn media_timecode(&self) -> String {
                    self.media_timecode.clone()
                }
                fn file_name(&self) -> String {
                    self.clip_name.to_owned()
                }
                fn sequence_name(&self) -> String {
                    self.sequence_name.to_owned()
                }
                fn sequence_size(&self) -> (u32, u32) {
                    self.size
                }
                fn source_size(&self) -> (u32, u32) {
                    self.size
                }
                fn clip_key(&self) -> u64 {
                    0
                }
            }
            let env = BurninEnv {
                frame_rate: run.frame_rate,
                media_timecode: (run.media_timecode)(),
                clip_name: run.clip_name,
                sequence_name: run.sequence_name,
                size: (run.size.0 as u32, run.size.1 as u32),
            };
            let cx = crate::video::effects::FxCtx {
                t: crate::video::tick::Tick(run.at.flicks()),
                seconds: run.at.seconds(),
                timecode: run.timecode,
                clip_name: run.clip_name,
                px_scale: run.per_source as f32,
                project: None,
                env: Some(&env),
                frame_rate: run.frame_rate,
                working: run.working,
            };
            return Some(
                match crate::video::vfx::text::burnin_gpu_patch(run.size, &instance, &cx) {
                    Some((patch, x0, y0, key)) => OnGpu::Overlay { patch, x0, y0, key },
                    None => OnGpu::Nothing,
                },
            );
        }
        if matches!(instance.effect.as_str(), "auto_reframe" | "warp_stabilizer") {
            return Some(OnGpu::TemporalWarp(Box::new(instance)));
        }
        // One that reads the clip's other frames reads them on the CPU.
        if vfx::is_temporal(&instance.effect) {
            return None;
        }
        let library = instance::luts(effect, run.files);
        let told = instance::Run {
            working: run.working,
            at: run.at,
            per_source: run.per_source as f32,
            timecode: run.timecode,
            clip_name: run.clip_name,
            library: library.as_ref(),
            env: None,
            frame_rate: run.frame_rate,
        };
        instance::gpu_effect(&instance, &told, run.size).map(OnGpu::Effect)
    }
}

/// `effect` as the FilmCraft effect it carries, on `picture` as `run` has it. A picture track
/// goes by its place from 1, as FilmCraft's `Video 1`.
fn carried_instance(effect: &Effect, run: &EffectRun, on: Picture) -> Option<EffectInstance> {
    let track = |id: &str| {
        run.tracks
            .iter()
            .position(|track| track == id)
            .map(|place| place + 1)
    };
    instance::instance(effect, run.at, on, &track)
}

/// What Kerf's host gives, as FilmCraft's effects ask for it.
struct Env<'a> {
    host: &'a dyn EffectHost,
    run: &'a EffectRun<'a>,
}

impl FxEnv for Env<'_> {
    fn frame(&self, dt: f64, _: &EffectInstance) -> Option<Image> {
        let at = self.run.at + Time::from_seconds(dt)?;
        self.host.picture_at(at, self.run.index)
    }

    fn source_frame(&self, dt: f64, scale: f32) -> Option<Image> {
        self.host
            .source_at(self.run.at + Time::from_seconds(dt)?, scale)
    }

    fn track(&self, index: usize) -> Option<Image> {
        self.host.track(self.run.tracks.get(index)?)
    }

    fn layer_to_output(&self) -> Affine {
        self.host.to_output()
    }

    fn clip_seconds(&self) -> f64 {
        self.run.duration.seconds()
    }

    fn clip_offset(&self) -> f64 {
        self.run.at.seconds()
    }

    fn frame_rate(&self) -> f64 {
        self.run.frame_rate
    }

    fn media_timecode(&self) -> String {
        self.host.source_timecode()
    }

    fn file_name(&self) -> String {
        self.run.clip_name.to_owned()
    }

    fn sequence_name(&self) -> String {
        self.host.sequence_name()
    }

    fn sequence_size(&self) -> (u32, u32) {
        self.host.sequence_size()
    }

    fn source_size(&self) -> (u32, u32) {
        self.host.source_size()
    }

    fn clip_key(&self) -> u64 {
        self.host.clip_key()
    }
}

/// Host context needed to resolve a cached L1-optimal GPU warp for `transform.autoreframe` or
/// `distort.warpstabilizer`.
pub struct TemporalResolve<'a> {
    pub at: Time,
    pub duration: Time,
    pub size: (usize, usize),
    pub per_source: f64,
    pub frame_rate: f64,
    pub working: kerf_color::WorkingSpace,
    pub host: &'a dyn EffectHost,
}

struct TemporalHostEnv<'a>(&'a TemporalResolve<'a>);

impl FxEnv for TemporalHostEnv<'_> {
    fn frame(&self, _: f64, _: &EffectInstance) -> Option<Image> {
        None
    }

    fn source_frame(&self, dt: f64, scale: f32) -> Option<Image> {
        self.0
            .host
            .source_at(self.0.at + Time::from_seconds(dt)?, scale)
    }

    fn track(&self, _: usize) -> Option<Image> {
        None
    }

    fn layer_to_output(&self) -> Affine {
        self.0.host.to_output()
    }

    fn clip_seconds(&self) -> f64 {
        self.0.duration.seconds()
    }

    fn clip_offset(&self) -> f64 {
        self.0.at.seconds()
    }

    fn frame_rate(&self) -> f64 {
        self.0.frame_rate
    }

    fn media_timecode(&self) -> String {
        String::new()
    }

    fn file_name(&self) -> String {
        String::new()
    }

    fn sequence_name(&self) -> String {
        self.0.host.sequence_name()
    }

    fn sequence_size(&self) -> (u32, u32) {
        self.0.host.sequence_size()
    }

    fn source_size(&self) -> (u32, u32) {
        self.0.host.source_size()
    }

    fn clip_key(&self) -> u64 {
        self.0.host.clip_key()
    }
}

/// Resolve the cached L1-optimal geometric warp for `auto_reframe` or `warp_stabilizer` so the
/// GPU pipeline executes the exact same transform and border mode as the CPU path.
pub fn resolve_temporal_warp(
    instance: &EffectInstance,
    req: &TemporalResolve<'_>,
) -> Option<vfx::temporal::TemporalWarp> {
    let env = TemporalHostEnv(req);
    let cx = crate::video::effects::FxCtx {
        t: crate::video::tick::Tick(req.at.flicks()),
        seconds: req.at.seconds(),
        timecode: "",
        clip_name: "",
        px_scale: req.per_source as f32,
        project: None,
        env: Some(&env),
        frame_rate: req.frame_rate,
        working: req.working,
    };
    match instance.effect.as_str() {
        "auto_reframe" => vfx::temporal::auto_reframe_plan(req.size, instance, &cx, None),
        "warp_stabilizer" => vfx::temporal::warp_stabilizer_plan(req.size, instance, &cx),
        _ => None,
    }
}
