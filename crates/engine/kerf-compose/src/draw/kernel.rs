//! Programmable pure kernel runtime (`kernel.fx` and `kernel.transition`) inside `kerf-compose`.
//!
//! Connects [`kerf_kernel::program::CompiledProgram`] and [`kerf_kernel::stdlib`] to both the
//! CPU compositor (`rayon` row-parallel `f32`) and GPU compositor (`wgpu` compute shaders via
//! 4-binding [`kerf_gpu::kernel_layout`] and 7-binding [`kerf_gpu::aov_kernel_layout`]).
//!
//! Adjacent `kernel.fx` effects (on clips, adjustment layers, or the active `gen=camera` optical
//! stack) compose as an operator monoid via [`CompiledProgram::compose`] into a single fused pass.

use super::*;
use kerf_draw::effect::{EffectRun, Files, PictureEffect};
use kerf_gpu::{wgpu, Frame as GpuFrame, Gpu, Picture as GpuPicture};
use kerf_kernel::program::{
    CompiledProgram, EvalContext, ImageView, InputMask, ProgramUniforms, StageParams,
    MAX_COMPOSED_STAGES,
};
use kerf_kernel::stdlib::{self, StdlibKernel};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Catalog id of the programmable clip/camera kernel effect.
pub(crate) const KERNEL_FX: &str = "kernel.fx";
/// Catalog id of the programmable binary transition.
pub(crate) const KERNEL_TRANSITION: &str = "kernel.transition";

/// Static `PictureEffect` implementation registered in [`crate::domains::effect`].
pub(crate) struct KernelEffect;

pub(crate) static KERNEL_EFFECT: KernelEffect = KernelEffect;

impl PictureEffect for KernelEffect {
    fn id(&self) -> &'static str {
        KERNEL_FX
    }

    fn prepare(&self, effect: &Effect, _files: &mut Files) -> std::result::Result<(), String> {
        let (src, _) = resolve_fx_source(&effect.params)?;
        compile_cached(&[src])?;
        Ok(())
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun<'_>) {
        let Ok((src, stdlib_def)) = resolve_fx_source(&effect.params) else {
            return;
        };
        let Ok(program) = compile_cached(&[src]) else {
            return;
        };
        let stage = eval_stage_params(&effect.params, stdlib_def, run.at);
        let mix = eval_mix(&effect.params, run.at);
        let uniforms = ProgramUniforms {
            time: run.at.seconds() as f32,
            progress: 0.0,
            onset: 0.0,
            mix,
            audio: [0.0; 4],
            stages: vec![stage],
        };
        run_program_cpu(picture, &program, &uniforms, None, (None, None, None));
    }
}

/// Resolve the DSL source string and optional stdlib definition for `kernel.fx`.
pub(super) fn resolve_fx_source(
    params: &Params,
) -> std::result::Result<(String, Option<&'static StdlibKernel>), String> {
    let code = static_text(params, "code").unwrap_or("").trim();
    if !code.is_empty() {
        return Ok((code.to_owned(), None));
    }
    let stdlib_id = static_text(params, "stdlib").unwrap_or("").trim();
    if !stdlib_id.is_empty() {
        let def = stdlib::get(stdlib_id).ok_or_else(|| {
            format!("unknown kernel stdlib `{stdlib_id}` (try e.g. `optics.depth_fog`, `optics.chromatic`, `grade.filmic`)")
        })?;
        return Ok((def.code.to_owned(), Some(def)));
    }
    Ok(("color".to_owned(), None))
}

/// Resolve the DSL source string and optional stdlib definition for `kernel.transition`.
pub(super) fn resolve_transition_source(
    params: &Params,
) -> std::result::Result<(String, Option<&'static StdlibKernel>), String> {
    let code = static_text(params, "code").unwrap_or("").trim();
    if !code.is_empty() {
        return Ok((code.to_owned(), None));
    }
    let stdlib_id = static_text(params, "stdlib")
        .unwrap_or("transition.dissolve")
        .trim();
    let id = if stdlib_id.is_empty() {
        "transition.dissolve"
    } else {
        stdlib_id
    };
    let def = stdlib::get(id).ok_or_else(|| {
        format!("unknown transition kernel stdlib `{id}` (try e.g. `transition.radial_wave`, `transition.luma_wipe`)")
    })?;
    Ok((def.code.to_owned(), Some(def)))
}

fn static_text<'a>(params: &'a Params, name: &str) -> Option<&'a str> {
    match params.get(name)? {
        Param::Static(Value::Text(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn eval_number(params: &Params, name: &str, default: f32, at: Time) -> f32 {
    match params.get(name) {
        Some(param) => match param.value_at(at) {
            Value::Number(v) => v as f32,
            _ => default,
        },
        None => default,
    }
}

fn eval_color_linear(params: &Params, name: &str, default: [f32; 4], at: Time) -> [f32; 4] {
    match params.get(name) {
        Some(param) => match param.value_at(at) {
            Value::Color(c) => [
                kerf_color::srgb_to_linear(f32::from(c.r) / 255.0),
                kerf_color::srgb_to_linear(f32::from(c.g) / 255.0),
                kerf_color::srgb_to_linear(f32::from(c.b) / 255.0),
                f32::from(c.a) / 255.0,
            ],
            _ => default,
        },
        None => default,
    }
}

pub(super) fn eval_mix(params: &Params, at: Time) -> f32 {
    eval_number(params, "mix", 1.0, at).clamp(0.0, 1.0)
}

pub(super) fn eval_stage_params(
    params: &Params,
    stdlib_def: Option<&StdlibKernel>,
    at: Time,
) -> StageParams {
    const NAMES: [&str; 8] = ["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7"];
    let defaults = stdlib_def.map_or([0.0; 8], |d| d.defaults);
    let p = std::array::from_fn(|i| eval_number(params, NAMES[i], defaults[i], at));
    let c0 = eval_color_linear(params, "c0", [1.0, 1.0, 1.0, 1.0], at);
    let c1 = eval_color_linear(params, "c1", [0.0, 0.0, 0.0, 1.0], at);
    StageParams { p, c0, c1 }
}

/// Compile (or fetch from cache) a single or fused multi-stage [`CompiledProgram`].
pub(super) fn compile_cached(
    sources: &[String],
) -> std::result::Result<Arc<CompiledProgram>, String> {
    static CACHE: OnceLock<Mutex<HashMap<Vec<String>, Arc<CompiledProgram>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(sources) {
            return Ok(Arc::clone(hit));
        }
    }
    let refs: Vec<&str> = sources.iter().map(String::as_str).collect();
    let compiled = Arc::new(CompiledProgram::compose(&refs).map_err(|e| e.to_string())?);
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= 256 {
        guard.clear();
    }
    guard.insert(sources.to_vec(), Arc::clone(&compiled));
    Ok(compiled)
}

/// Union of [`InputMask`] flags required by a clip's `kernel.fx` effects.
pub(super) fn required_inputs(effects: &[Effect]) -> InputMask {
    let mut mask = InputMask::EMPTY;
    for effect in effects {
        if !effect.enabled || effect.fx.as_str() != KERNEL_FX {
            continue;
        }
        if let Ok((src, _)) = resolve_fx_source(&effect.params)
            && let Ok(prog) = compile_cached(&[src])
        {
            mask = mask.union(prog.inputs());
        }
    }
    mask
}

/// Prepare maximal fused batches of consecutive `kernel.fx` effects.
///
/// Adjacent stages with `mix == 1.0` where stages `1..K` are pointwise in `color` are composed
/// into one [`CompiledProgram`] via [`CompiledProgram::compose`], eliminating intermediate passes
/// and enabling cross-stage E-Graph color-gauge cancellation.
pub(super) struct FusedKernelBatch {
    pub(super) program: Arc<CompiledProgram>,
    pub(super) uniforms: ProgramUniforms,
}

pub(super) fn fuse_kernel_run(
    effects: &[Effect],
    at: Time,
    audio: [f32; 4],
    onset: f32,
) -> Option<Vec<FusedKernelBatch>> {
    let mut batches = Vec::new();
    let mut i = 0;
    while i < effects.len() {
        let (src0, std0) = resolve_fx_source(&effects[i].params).ok()?;
        let mut program = compile_cached(std::slice::from_ref(&src0)).ok()?;
        let mix0 = eval_mix(&effects[i].params, at);
        let stage0 = eval_stage_params(&effects[i].params, std0, at);

        let mut sources = vec![src0];
        let mut stages = vec![stage0];
        let mut j = i + 1;

        // Only fuse subsequent stages when stage 0 has full mix (1.0) and each next stage is
        // pointwise in `color` and also has mix == 1.0. Speculatively compile before extending
        // so hitting an IR/loop cap flushes the valid prefix instead of failing the whole run.
        if (mix0 - 1.0).abs() <= 1e-6 {
            while j < effects.len() && sources.len() < MAX_COMPOSED_STAGES {
                let mix_j = eval_mix(&effects[j].params, at);
                if (mix_j - 1.0).abs() > 1e-6 {
                    break;
                }
                let (src_j, std_j) = resolve_fx_source(&effects[j].params).ok()?;
                let prog_j = compile_cached(std::slice::from_ref(&src_j)).ok()?;
                if !prog_j.inputs().is_pointwise_in_color() {
                    break;
                }
                sources.push(src_j);
                match compile_cached(&sources) {
                    Ok(composed) => {
                        program = composed;
                        stages.push(eval_stage_params(&effects[j].params, std_j, at));
                        j += 1;
                    }
                    Err(_) => {
                        sources.pop();
                        break;
                    }
                }
            }
        }

        batches.push(FusedKernelBatch {
            program,
            uniforms: ProgramUniforms {
                time: at.seconds() as f32,
                progress: 0.0,
                onset,
                mix: if sources.len() == 1 { mix0 } else { 1.0 },
                audio,
                stages,
            },
        });
        i = j;
    }
    Some(batches)
}

/// Evaluate a [`CompiledProgram`] on CPU over `picture` in parallel rows, optionally reading
/// secondary `aux` and 3D AOV planes (`depth`, `normal`, `velocity`).
pub(super) fn run_program_cpu(
    picture: &mut Image,
    program: &CompiledProgram,
    uniforms: &ProgramUniforms,
    aux: Option<&Image>,
    aovs: (Option<&Image>, Option<&Image>, Option<&Image>),
) {
    let (w, h) = (picture.w, picture.h);
    if w == 0 || h == 0 {
        return;
    }
    let packed = uniforms.pack();
    let src_px = picture.px.clone();
    let ctx = EvalContext {
        color: ImageView::new(&src_px, w, h),
        aux: aux.map(|img| ImageView::new(&img.px, img.w, img.h)),
        depth: aovs.0.map(|img| ImageView::new(&img.px, img.w, img.h)),
        normal: aovs.1.map(|img| ImageView::new(&img.px, img.w, img.h)),
        velocity: aovs.2.map(|img| ImageView::new(&img.px, img.w, img.h)),
        uniforms,
    };
    let row_len = w * 4;
    picture
        .px
        .par_chunks_mut(row_len)
        .enumerate()
        .for_each(|(y, row)| {
            for x in 0..w {
                let px = program.eval_pixel_packed(&ctx, &packed, x, y);
                let base = x * 4;
                row[base..base + 4].copy_from_slice(&px);
            }
        });
}

/// Evaluate a `kernel.transition` on CPU mixing `a` and `b` at progress `u` (`0..1`).
pub(super) fn run_transition_cpu(
    params: &Params,
    a: &Image,
    b: &Image,
    u: f32,
    at: Time,
) -> Option<Image> {
    let (src, stdlib_def) = resolve_transition_source(params).ok()?;
    let program = compile_cached(&[src]).ok()?;
    let stage = eval_stage_params(params, stdlib_def, at);
    let uniforms = ProgramUniforms {
        time: at.seconds() as f32,
        progress: u,
        onset: 0.0,
        mix: 1.0,
        audio: [0.0; 4],
        stages: vec![stage],
    };
    let mut out = a.clone();
    run_program_cpu(&mut out, &program, &uniforms, Some(b), (None, None, None));
    Some(out)
}

// ------------------------------------------------------------------------- GPU Pipeline Cache & Dispatch

struct CachedGpuProgram {
    pipeline: Arc<wgpu::ComputePipeline>,
    layout: Arc<wgpu::BindGroupLayout>,
    aov: bool,
}

type GpuProgramCache = Mutex<HashMap<(usize, u64, bool), Arc<CachedGpuProgram>>>;

fn gpu_program_pipeline(gpu: &Gpu, program: &CompiledProgram) -> Option<Arc<CachedGpuProgram>> {
    static GPU_CACHE: OnceLock<GpuProgramCache> = OnceLock::new();
    let shader = program.emit_wgsl();
    let mut hasher = DefaultHasher::new();
    shader.wgsl.hash(&mut hasher);
    let hash = hasher.finish();
    let device_key = std::ptr::from_ref(gpu) as usize;
    let aov = shader.inputs.needs_aov_layout();
    let key = (device_key, hash, aov);

    let cache = GPU_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(&key) {
            return Some(Arc::clone(hit));
        }
    }

    let built = gpu
        .build(|device| {
            let layout = if aov {
                kerf_gpu::aov_kernel_layout(device)
            } else {
                kerf_gpu::kernel_layout(device)
            };
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-program-kernel"),
                source: wgpu::ShaderSource::Wgsl(shader.wgsl.into()),
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-program-kernel"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("fused"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("fused"),
                compilation_options: Default::default(),
                cache: None,
            });
            (pipeline, layout)
        })
        .ok()?;
    let entry = Arc::new(CachedGpuProgram {
        pipeline: Arc::new(built.0),
        layout: Arc::new(built.1),
        aov,
    });
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= 256 {
        guard.clear();
    }
    guard.insert(key, Arc::clone(&entry));
    Some(entry)
}

fn pack_uniform_bytes(uniforms: &ProgramUniforms) -> Vec<u8> {
    let slots = uniforms.pack_padded();
    let mut bytes = Vec::with_capacity(slots.len() * 16);
    for v in slots {
        for f in v {
            bytes.extend_from_slice(&f.to_ne_bytes());
        }
    }
    bytes
}

/// Execute a [`CompiledProgram`] on GPU reading `src`, optional `aux`, and optional 3D AOV
/// textures (`depth`, `normal`, `velocity`), returning the newly written output [`GpuPicture`].
pub(super) fn run_program_gpu(
    frame: &mut GpuFrame<'static>,
    src: &GpuPicture,
    program: &CompiledProgram,
    uniforms: &ProgramUniforms,
    aux: Option<&GpuPicture>,
    aovs: (
        Option<&GpuPicture>,
        Option<&GpuPicture>,
        Option<&GpuPicture>,
    ),
) -> Option<GpuPicture> {
    let cached = gpu_program_pipeline(frame.gpu(), program)?;
    let dst = frame.take(src.w, src.h);
    let bytes = pack_uniform_bytes(uniforms);
    let groups = (src.w.div_ceil(16), src.h.div_ceil(16));
    if cached.aov {
        frame.dispatch_aov(
            &cached.pipeline,
            &cached.layout,
            &bytes,
            (&src.view, &dst.view, aux.map(|p| &p.view)),
            (
                aovs.0.map(|p| &p.view),
                aovs.1.map(|p| &p.view),
                aovs.2.map(|p| &p.view),
            ),
            groups,
        );
    } else {
        frame.dispatch(
            &cached.pipeline,
            &cached.layout,
            &bytes,
            (&src.view, &dst.view, aux.map(|p| &p.view)),
            groups,
        );
    }
    Some(dst)
}

/// Execute a `kernel.transition` on GPU mixing `a` (`src`) and `b` (`aux`) at progress `u`.
pub(super) fn run_transition_gpu(
    frame: &mut GpuFrame<'static>,
    params: &Params,
    a: &GpuPicture,
    b: &GpuPicture,
    u: f32,
    at: Time,
) -> Option<GpuPicture> {
    let (src, stdlib_def) = resolve_transition_source(params).ok()?;
    let program = compile_cached(&[src]).ok()?;
    let stage = eval_stage_params(params, stdlib_def, at);
    let uniforms = ProgramUniforms {
        time: at.seconds() as f32,
        progress: u,
        onset: 0.0,
        mix: 1.0,
        audio: [0.0; 4],
        stages: vec![stage],
    };
    run_program_gpu(frame, a, &program, &uniforms, Some(b), (None, None, None))
}

/// Sample audio envelopes `(audio=[rms, bass, mid, high], onset)` for a sequence at `at` from
/// its first sound track (or zeros if the sequence has no sound).
pub(super) fn sequence_audio_at(_sequence: &SequencePlan, _at: Time) -> ([f32; 4], f32) {
    // Sequence audio tables are bound on expressions; scalar fallback stays deterministic zero
    // until explicit track-bound audio envelopes are attached.
    ([0.0; 4], 0.0)
}
