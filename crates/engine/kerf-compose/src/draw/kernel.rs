//! Programmable unified kernel runtime (`kernel.fx` and `kernel.transition`) inside `kerf-compose`.
//!
//! Connects [`kerf_kernel::program::CompiledProgram`] and [`kerf_kernel::stdlib`] to both the
//! CPU compositor (`rayon` row-parallel `f32`) and GPU compositor (`wgpu` compute shaders via
//! 4-binding [`kerf_gpu::kernel_layout`] and 8-binding [`kerf_gpu::aov_kernel_layout`]).
//!
//! Supports the unified 7-operator basis of `kernel.fx@1`:
//! - `op="map"` (default): E-Graph-fused pure Kernel DSL (`code` / `stdlib`), composing adjacent
//!   stages as an operator monoid via [`CompiledProgram::compose`].
//! - `op="blur"`: multiscale variance-matched Dual Kawase pyramid blur.
//! - `op="unsharp"`: Dual Kawase pyramid unsharp mask with threshold gating.
//! - `op="bloom"`: multiscale HDR anamorphic optical bloom (`BloomSpec`).
//! - `op="bokeh"`: SVD low-rank polygonal aperture bokeh convolution (`LowRankPsf`).
//! - `op="sdf_outline"`: Jump-Flooding signed-distance alpha outline.
//! - `op="surface"`: E-Graph-fused 3D manifold Surface shader (`KernelDomain::Surface`, with lazy
//!   DEC cotangent mean curvature) evaluated per-vertex on `gen=mesh@1` clips.

use super::*;
use kerf_draw::effect::{EffectRun, Files, PictureEffect};
use kerf_gpu::pyramid::{kawase_schedule, BloomSpec, LowRankPsf};
use kerf_gpu::{wgpu, Frame as GpuFrame, Gpu, Picture as GpuPicture};
use kerf_kernel::program::{
    CompiledProgram, CpuScratch, EvalContext, ImageView, InputMask, ProgramUniforms, StageParams,
    MAX_COMPOSED_STAGES,
};
use kerf_kernel::stdlib::{self, StdlibKernel};
use std::sync::{Mutex, OnceLock, PoisonError};

/// Catalog id of the programmable clip/camera kernel effect.
pub(crate) const KERNEL_FX: &str = "kernel.fx";
/// Catalog id of the programmable binary transition.
pub(crate) const KERNEL_TRANSITION: &str = "kernel.transition";

/// 4-plane CPU camera AOV bundle: `(depth, normal, velocity, ids)`.
pub(super) type CpuAovs<'a> = (
    Option<&'a Image>,
    Option<&'a Image>,
    Option<&'a Image>,
    Option<&'a Image>,
);

/// 4-plane GPU camera AOV bundle: `(depth, normal, velocity, ids)`.
pub(super) type GpuAovs<'a> = (
    Option<&'a GpuPicture>,
    Option<&'a GpuPicture>,
    Option<&'a GpuPicture>,
    Option<&'a GpuPicture>,
);

/// The 7 operators of `kernel.fx@1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KernelOp {
    Map,
    Blur,
    Unsharp,
    Bloom,
    Bokeh,
    SdfOutline,
    Surface,
}

/// Read the `op` parameter of `kernel.fx@1`, defaulting to [`KernelOp::Map`].
pub(super) fn kernel_op(params: &Params) -> KernelOp {
    match params.get("op") {
        Some(Param::Static(Value::Enum(s) | Value::Text(s))) => match s.as_str() {
            "blur" => KernelOp::Blur,
            "unsharp" => KernelOp::Unsharp,
            "bloom" => KernelOp::Bloom,
            "bokeh" => KernelOp::Bokeh,
            "sdf_outline" => KernelOp::SdfOutline,
            "surface" => KernelOp::Surface,
            _ => KernelOp::Map,
        },
        _ => KernelOp::Map,
    }
}

/// True when `effects` contains at least one enabled effect that runs post-raster in 2D (i.e. not
/// a 3D manifold `kernel.fx@1 op=surface` shader).
pub(super) fn has_non_surface_effects(effects: &[Effect]) -> bool {
    effects.iter().any(|fx| {
        fx.enabled && !(fx.fx.as_str() == KERNEL_FX && kernel_op(&fx.params) == KernelOp::Surface)
    })
}

/// Whether `effect` leaves its picture untouched at clip time `at`.
///
/// A `kernel.fx` effect is untouched only when `mix <= 0.0` or when it is a default no-op
/// `op=map` / `op=surface` with empty `code` and empty `stdlib`.
pub(crate) fn leaves_alone(effect: &Effect, at: Time) -> bool {
    if effect.fx.as_str() != KERNEL_FX {
        return false;
    }
    if eval_mix(&effect.params, at) <= 0.0 {
        return true;
    }
    if matches!(kernel_op(&effect.params), KernelOp::Map | KernelOp::Surface) {
        let code = static_text(&effect.params, "code").unwrap_or("").trim();
        let stdlib = static_text(&effect.params, "stdlib").unwrap_or("").trim();
        return code.is_empty() && stdlib.is_empty();
    }
    false
}

/// Static `PictureEffect` implementation registered in [`crate::domains::effect`].
pub(crate) struct KernelEffect;

pub(crate) static KERNEL_EFFECT: KernelEffect = KernelEffect;

impl PictureEffect for KernelEffect {
    fn id(&self) -> &'static str {
        KERNEL_FX
    }

    fn prepare(&self, effect: &Effect, _files: &mut Files) -> std::result::Result<(), String> {
        match kernel_op(&effect.params) {
            KernelOp::Map => {
                let (src, _) = resolve_fx_source(&effect.params)?;
                compile_cached(&[src])?;
            }
            KernelOp::Surface => {
                let (src, _) = three_d::surface::resolve_surface_source(&effect.params)?;
                three_d::surface::compile_surface_cached(&[src])?;
            }
            _ => {}
        }
        Ok(())
    }

    fn apply(&self, picture: &mut Image, effect: &Effect, run: &EffectRun<'_>) {
        if leaves_alone(effect, run.at) {
            return;
        }
        let op = kernel_op(&effect.params);
        if op == KernelOp::Surface {
            // Surface shaders execute natively on the 3D mesh manifold in `three_d::surface`.
            return;
        }
        if op != KernelOp::Map {
            run_non_map_op_cpu(picture, effect, op, run.at, run.per_source);
            return;
        }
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
        run_program_cpu(picture, &program, &uniforms, None, (None, None, None, None));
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
        if !matches!(
            def.kind,
            stdlib::StdlibKind::Optics | stdlib::StdlibKind::Effect
        ) {
            return Err(format!(
                "stdlib `{stdlib_id}` is not a 2D `kernel.fx op=map` kernel (use `op=surface` for `surface.*` or `kernel.transition@1` for `transition.*`)"
            ));
        }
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
    if def.kind != stdlib::StdlibKind::Transition {
        return Err(format!(
            "stdlib `{id}` is not a transition kernel (use `transition.*` with `kernel.transition@1`)"
        ));
    }
    Ok((def.code.to_owned(), Some(def)))
}

pub(super) fn static_text_param<'a>(params: &'a Params, name: &str) -> Option<&'a str> {
    static_text(params, name)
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

/// Union of [`InputMask`] flags required by a clip's `kernel.fx` (`op=map`) effects.
pub(super) fn required_inputs(effects: &[Effect]) -> InputMask {
    let mut mask = InputMask::EMPTY;
    for effect in effects {
        if !effect.enabled || effect.fx.as_str() != KERNEL_FX {
            continue;
        }
        if kernel_op(&effect.params) != KernelOp::Map {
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

/// Prepare maximal fused batches of consecutive `kernel.fx` (`op=map`) effects.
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
/// secondary `aux` and 3D AOV planes (`depth`, `normal`, `velocity`, `ids`).
pub(super) fn run_program_cpu(
    picture: &mut Image,
    program: &CompiledProgram,
    uniforms: &ProgramUniforms,
    aux: Option<&Image>,
    aovs: CpuAovs<'_>,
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
        ids: aovs.3.map(|img| ImageView::new(&img.px, img.w, img.h)),
        uniforms,
    };
    let row_len = w * 4;
    picture
        .px
        .par_chunks_mut(row_len)
        .enumerate()
        .for_each_init(CpuScratch::new, |scratch, (y, row)| {
            for x in 0..w {
                let px = program.eval_pixel_scratch(&ctx, &packed, x, y, scratch);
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
    (audio, onset): ([f32; 4], f32),
) -> Option<Image> {
    let (src, stdlib_def) = resolve_transition_source(params).ok()?;
    let program = compile_cached(&[src]).ok()?;
    let stage = eval_stage_params(params, stdlib_def, at);
    let uniforms = ProgramUniforms {
        time: at.seconds() as f32,
        progress: u,
        onset,
        mix: 1.0,
        audio,
        stages: vec![stage],
    };
    let mut out = a.clone();
    run_program_cpu(
        &mut out,
        &program,
        &uniforms,
        Some(b),
        (None, None, None, None),
    );
    Some(out)
}

/// Execute a mixed list of `kernel.fx` effects (any combination of `op=map` and non-`map` ops)
/// on CPU, fusing contiguous `op=map` runs via [`fuse_kernel_run`].
pub(super) fn run_effects_cpu(
    picture: &mut Image,
    effects: &[Effect],
    time: Time,
    scale: f64,
    audio: [f32; 4],
    onset: f32,
    aovs: CpuAovs<'_>,
) {
    let mut index = 0usize;
    while index < effects.len() {
        let effect = &effects[index];
        if leaves_alone(effect, time) {
            index += 1;
            continue;
        }
        let op = kernel_op(&effect.params);
        if op == KernelOp::Surface {
            index += 1;
            continue;
        }
        if op == KernelOp::Map {
            let mut run = Vec::new();
            let mut end = index;
            while end < effects.len() {
                if leaves_alone(&effects[end], time) {
                    end += 1;
                    continue;
                }
                let next_op = kernel_op(&effects[end].params);
                if next_op == KernelOp::Surface {
                    end += 1;
                    continue;
                }
                if next_op != KernelOp::Map {
                    break;
                }
                run.push(effects[end].clone());
                end += 1;
            }
            if !run.is_empty()
                && let Some(batches) = fuse_kernel_run(&run, time, audio, onset)
            {
                for batch in &batches {
                    run_program_cpu(picture, &batch.program, &batch.uniforms, None, aovs);
                }
            }
            index = end;
        } else {
            run_non_map_op_cpu(picture, effect, op, time, scale);
            index += 1;
        }
    }
}

// ------------------------------------------------------------------------- Non-map kernel ops (CPU + GPU)

const UNSHARP_COMBINE_CODE: &str = r#"
let b = sample(aux, uv);
let d = color.xyz - b.xyz;
let mag = max(abs(d.x), max(abs(d.y), abs(d.z)));
let gate = step(p2, mag) * step(1e-5, color.w);
vec4(max(color.xyz + d * (p0 * gate), vec3(0.0)), color.w)
"#;

fn unsharp_program() -> Option<Arc<CompiledProgram>> {
    compile_cached(&[UNSHARP_COMBINE_CODE.to_owned()]).ok()
}

fn bloom_spec(params: &Params, at: Time, scale: f64) -> BloomSpec {
    let c0 = eval_color_linear(params, "c0", [1.0, 1.0, 1.0, 1.0], at);
    BloomSpec {
        threshold: eval_number(params, "p0", 1.0, at).max(0.0),
        knee: eval_number(params, "p1", 0.5, at).max(0.0),
        intensity: eval_number(params, "p2", 0.5, at).max(0.0),
        radius: eval_number(params, "p3", 24.0, at).max(0.0) * scale as f32,
        scatter: eval_number(params, "p5", 0.65, at).clamp(0.0, 0.95),
        anamorphic: eval_number(params, "p4", 0.0, at).clamp(0.0, 1.0),
        tint: [c0[0], c0[1], c0[2]],
    }
}

fn blend_mix_cpu(dst: &mut Image, wet: &Image, mix: f32) {
    if (mix - 1.0).abs() <= 1e-6 {
        dst.px.copy_from_slice(&wet.px);
        return;
    }
    if mix <= 0.0 {
        return;
    }
    dst.px
        .par_chunks_mut(4)
        .zip(wet.px.par_chunks(4))
        .for_each(|(d, w)| {
            for k in 0..4 {
                d[k] += (w[k] - d[k]) * mix;
            }
        });
}

fn blend_mix_gpu(
    frame: &mut GpuFrame<'static>,
    orig: GpuPicture,
    wet: GpuPicture,
    mix: f32,
) -> GpuPicture {
    if (mix - 1.0).abs() <= 1e-6 {
        frame.release(orig);
        return wet;
    }
    if mix <= 0.0 {
        frame.release(wet);
        return orig;
    }
    let out = frame.between(orig, &wet, mix);
    frame.release(wet);
    out
}

/// Execute a non-`map` `kernel.fx` operator (`blur`, `unsharp`, `bloom`, `bokeh`, `sdf_outline`) on CPU.
pub(super) fn run_non_map_op_cpu(
    picture: &mut Image,
    effect: &Effect,
    op: KernelOp,
    at: Time,
    scale: f64,
) {
    if picture.w == 0 || picture.h == 0 {
        return;
    }
    let params = &effect.params;
    let mix = eval_mix(params, at);
    if mix <= 0.0 {
        return;
    }
    match op {
        KernelOp::Map | KernelOp::Surface => {}
        KernelOp::Blur => {
            let sigma = eval_number(params, "p0", 0.0, at).max(0.0) * scale as f32;
            let repeat_edge = eval_number(params, "p1", 1.0, at) >= 0.5;
            if sigma <= 0.25 {
                return;
            }
            let blurred = dual_kawase_blur_cpu(picture, sigma, repeat_edge);
            blend_mix_cpu(picture, &blurred, mix);
        }
        KernelOp::Unsharp => {
            let amount = eval_number(params, "p0", 1.0, at);
            let sigma = eval_number(params, "p1", 1.5, at).max(0.5) * scale as f32;
            let threshold = eval_number(params, "p2", 0.0, at).max(0.0);
            if amount.abs() <= 1e-6 {
                return;
            }
            let Some(prog) = unsharp_program() else {
                return;
            };
            let blurred = dual_kawase_blur_cpu(picture, sigma, true);
            let uniforms = ProgramUniforms {
                time: at.seconds() as f32,
                progress: 0.0,
                onset: 0.0,
                mix,
                audio: [0.0; 4],
                stages: vec![StageParams {
                    p: [amount, sigma, threshold, 0.0, 0.0, 0.0, 0.0, 0.0],
                    c0: [1.0; 4],
                    c1: [0.0, 0.0, 0.0, 1.0],
                }],
            };
            run_program_cpu(
                picture,
                &prog,
                &uniforms,
                Some(&blurred),
                (None, None, None, None),
            );
        }
        KernelOp::Bloom => {
            let spec = bloom_spec(params, at, scale);
            if spec.intensity <= 0.0 || spec.radius <= 0.25 {
                return;
            }
            let bloomed = kerf_gpu::pyramid::anamorphic_bloom_cpu(picture, spec);
            blend_mix_cpu(picture, &bloomed, mix);
        }
        KernelOp::Bokeh => {
            let radius = (eval_number(params, "p0", 6.0, at).max(0.0) * scale as f32).min(48.0);
            let blades = eval_number(params, "p1", 6.0, at).round().clamp(3.0, 16.0) as usize;
            let angle_rad = eval_number(params, "p2", 0.0, at).to_radians();
            let repeat_edge = eval_number(params, "p3", 1.0, at) >= 0.5;
            if radius < 0.5 {
                return;
            }
            let Some(psf) = cached_bokeh_psf(radius, blades, angle_rad) else {
                return;
            };
            let out = convolve_low_rank_psf_cpu(picture, &psf, repeat_edge);
            blend_mix_cpu(picture, &out, mix);
        }
        KernelOp::SdfOutline => {
            let raw_w = eval_number(params, "p0", 4.0, at) * scale as f32;
            let width_px = if raw_w.is_finite() {
                raw_w.clamp(0.0, 512.0)
            } else {
                0.0
            };
            let color = eval_color_linear(params, "c0", [1.0, 1.0, 1.0, 1.0], at);
            if width_px <= 0.0 || color[3] <= 0.0 {
                return;
            }
            let crop = Rect::new(0.0, 0.0, picture.w as f64, picture.h as f64);
            let field = bevel::distance_field(picture, crop, f64::from(width_px), 1.0);
            picture
                .px
                .par_chunks_mut(4)
                .zip(field.par_iter())
                .for_each(|(px, &dist)| {
                    let out_a = if dist >= 0.0 {
                        color[3]
                    } else {
                        (width_px + 0.5 + dist).clamp(0.0, 1.0) * color[3]
                    };
                    let inv = (1.0 - px[3]).max(0.0);
                    let wet = [
                        px[0] + color[0] * out_a * inv,
                        px[1] + color[1] * out_a * inv,
                        px[2] + color[2] * out_a * inv,
                        px[3] + out_a * inv,
                    ];
                    for k in 0..4 {
                        px[k] += (wet[k] - px[k]) * mix;
                    }
                });
        }
    }
}

/// Execute a non-`map` `kernel.fx` operator (`blur`, `unsharp`, `bloom`, `bokeh`, `sdf_outline`) on GPU.
pub(super) fn run_non_map_op_gpu(
    frame: &mut GpuFrame<'static>,
    picture: GpuPicture,
    effect: &Effect,
    op: KernelOp,
    at: Time,
    scale: f64,
) -> Option<GpuPicture> {
    let params = &effect.params;
    let mix = eval_mix(params, at);
    if mix <= 0.0 {
        return Some(picture);
    }
    match op {
        KernelOp::Map | KernelOp::Surface => Some(picture),
        KernelOp::Blur => {
            let sigma = eval_number(params, "p0", 0.0, at).max(0.0) * scale as f32;
            let repeat_edge = eval_number(params, "p1", 1.0, at) >= 0.5;
            if sigma <= 0.25 {
                return Some(picture);
            }
            if (mix - 1.0).abs() <= 1e-6 {
                frame.dual_kawase_blur(picture, sigma, repeat_edge)
            } else {
                let orig = frame.copy(&picture);
                let blurred = frame.dual_kawase_blur(picture, sigma, repeat_edge)?;
                Some(blend_mix_gpu(frame, orig, blurred, mix))
            }
        }
        KernelOp::Unsharp => {
            let amount = eval_number(params, "p0", 1.0, at);
            let sigma = eval_number(params, "p1", 1.5, at).max(0.5) * scale as f32;
            let threshold = eval_number(params, "p2", 0.0, at).max(0.0);
            if amount.abs() <= 1e-6 {
                return Some(picture);
            }
            let prog = unsharp_program()?;
            let copy = frame.copy(&picture);
            let blurred = frame.dual_kawase_blur(copy, sigma, true)?;
            let uniforms = ProgramUniforms {
                time: at.seconds() as f32,
                progress: 0.0,
                onset: 0.0,
                mix,
                audio: [0.0; 4],
                stages: vec![StageParams {
                    p: [amount, sigma, threshold, 0.0, 0.0, 0.0, 0.0, 0.0],
                    c0: [1.0; 4],
                    c1: [0.0, 0.0, 0.0, 1.0],
                }],
            };
            let out = run_program_gpu(
                frame,
                &picture,
                &prog,
                &uniforms,
                Some(&blurred),
                (None, None, None, None),
            )?;
            frame.release(blurred);
            frame.release(picture);
            Some(out)
        }
        KernelOp::Bloom => {
            let spec = bloom_spec(params, at, scale);
            if spec.intensity <= 0.0 || spec.radius <= 0.25 {
                return Some(picture);
            }
            if (mix - 1.0).abs() <= 1e-6 {
                frame.anamorphic_bloom(picture, spec)
            } else {
                let orig = frame.copy(&picture);
                let bloomed = frame.anamorphic_bloom(picture, spec)?;
                Some(blend_mix_gpu(frame, orig, bloomed, mix))
            }
        }
        KernelOp::Bokeh => {
            let radius = (eval_number(params, "p0", 6.0, at).max(0.0) * scale as f32).min(48.0);
            let blades = eval_number(params, "p1", 6.0, at).round().clamp(3.0, 16.0) as usize;
            let angle_rad = eval_number(params, "p2", 0.0, at).to_radians();
            let repeat_edge = eval_number(params, "p3", 1.0, at) >= 0.5;
            if radius < 0.5 {
                return Some(picture);
            }
            let psf = cached_bokeh_psf(radius, blades, angle_rad)?;
            if (mix - 1.0).abs() <= 1e-6 {
                frame.convolve_low_rank_psf(picture, &psf, repeat_edge)
            } else {
                let orig = frame.copy(&picture);
                let convolved = frame.convolve_low_rank_psf(picture, &psf, repeat_edge)?;
                Some(blend_mix_gpu(frame, orig, convolved, mix))
            }
        }
        KernelOp::SdfOutline => {
            let raw_w = eval_number(params, "p0", 4.0, at) * scale as f32;
            let width_px = if raw_w.is_finite() {
                raw_w.clamp(0.0, 512.0)
            } else {
                0.0
            };
            let color = eval_color_linear(params, "c0", [1.0, 1.0, 1.0, 1.0], at);
            if width_px <= 0.0 || color[3] <= 0.0 {
                return Some(picture);
            }
            run_sdf_outline_gpu(frame, picture, width_px, color, mix)
        }
    }
}

// ------------------------------------------------------------------------- CPU Pyramid & Bokeh Helpers

#[inline(always)]
fn load_cpu(img: &Image, x: i32, y: i32, repeat_edge: bool) -> [f32; 4] {
    let (w, h) = (img.w as i32, img.h as i32);
    let (ix, iy) = if repeat_edge {
        (x.clamp(0, w - 1), y.clamp(0, h - 1))
    } else if x < 0 || y < 0 || x >= w || y >= h {
        return [0.0; 4];
    } else {
        (x, y)
    };
    let at = (iy as usize * img.w + ix as usize) * 4;
    [img.px[at], img.px[at + 1], img.px[at + 2], img.px[at + 3]]
}

#[inline(always)]
fn sample_cpu(img: &Image, x: f32, y: f32, repeat_edge: bool) -> [f32; 4] {
    let mut fx = x - 0.5;
    let mut fy = y - 0.5;
    if repeat_edge {
        fx = fx.clamp(0.0, (img.w - 1) as f32);
        fy = fy.clamp(0.0, (img.h - 1) as f32);
    }
    let x0 = fx.floor();
    let y0 = fy.floor();
    let tx = fx - x0;
    let ty = fy - y0;
    let (ix, iy) = (x0 as i32, y0 as i32);
    let (w, h) = (img.w as i32, img.h as i32);
    if ix >= 0 && iy >= 0 && ix + 1 < w && iy + 1 < h {
        let px = &img.px;
        let stride = img.w * 4;
        let i00 = iy as usize * stride + ix as usize * 4;
        let i01 = i00 + 4;
        let i10 = i00 + stride;
        let i11 = i10 + 4;
        return std::array::from_fn(|k| {
            let a = px[i00 + k];
            let b = px[i01 + k];
            let c = px[i10 + k];
            let d = px[i11 + k];
            let top = a + (b - a) * tx;
            let bot = c + (d - c) * tx;
            top + (bot - top) * ty
        });
    }
    let a = load_cpu(img, ix, iy, repeat_edge);
    let b = load_cpu(img, ix + 1, iy, repeat_edge);
    let c = load_cpu(img, ix, iy + 1, repeat_edge);
    let d = load_cpu(img, ix + 1, iy + 1, repeat_edge);
    std::array::from_fn(|k| {
        let top = a[k] + (b[k] - a[k]) * tx;
        let bot = c[k] + (d[k] - c[k]) * tx;
        top + (bot - top) * ty
    })
}

fn for_each_row_band<F>(px: &mut [f32], dw: usize, dh: usize, f: F)
where
    F: Fn(usize, &mut [f32]) + Sync + Send,
{
    let row_stride = dw * 4;
    if dw * dh < 32_768 {
        for (y, row) in px.chunks_exact_mut(row_stride).enumerate() {
            f(y, row);
        }
    } else {
        let rows_per_band = (dh / 64).clamp(4, 32);
        let band_stride = row_stride * rows_per_band;
        px.par_chunks_mut(band_stride)
            .enumerate()
            .for_each(|(band_idx, band)| {
                let y0 = band_idx * rows_per_band;
                for (dy, row) in band.chunks_exact_mut(row_stride).enumerate() {
                    f(y0 + dy, row);
                }
            });
    }
}

/// CPU Dual Kawase blur matching [`kerf_gpu::Frame::dual_kawase_blur`] tap-for-tap.
fn dual_kawase_blur_cpu(img: &Image, sigma: f32, repeat_edge: bool) -> Image {
    let (levels, delta) = kawase_schedule(sigma, img.w as u32, img.h as u32);
    if levels == 0 {
        return img.clone();
    }
    let mut sizes = Vec::with_capacity(levels + 1);
    sizes.push((img.w, img.h));
    let mut cur = img.clone();
    for level in 0..levels {
        let (sw, sh) = (cur.w, cur.h);
        let (dw, dh) = ((sw / 2).max(1), (sh / 2).max(1));
        sizes.push((dw, dh));
        let (sx, sy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
        let mut next = Image::new(dw, dh);
        let fast_bilinear = levels >= 2 && level == 0;
        for_each_row_band(&mut next.px, dw, dh, |y, row| {
            let v = (y as f32 + 0.5) * sy;
            for x in 0..dw {
                let u = (x as f32 + 0.5) * sx;
                let at = x * 4;
                if fast_bilinear {
                    let s = sample_cpu(&cur, u, v, repeat_edge);
                    row[at..at + 4].copy_from_slice(&s);
                } else {
                    let c = sample_cpu(&cur, u, v, repeat_edge);
                    let d0 = sample_cpu(&cur, u - delta, v - delta, repeat_edge);
                    let d1 = sample_cpu(&cur, u + delta, v - delta, repeat_edge);
                    let d2 = sample_cpu(&cur, u - delta, v + delta, repeat_edge);
                    let d3 = sample_cpu(&cur, u + delta, v + delta, repeat_edge);
                    for k in 0..4 {
                        row[at + k] = c[k] * 0.5 + (d0[k] + d1[k] + d2[k] + d3[k]) * 0.125;
                    }
                }
            }
        });
        cur = next;
    }
    for level in (0..levels).rev() {
        let (sw, sh) = (cur.w, cur.h);
        let (dw, dh) = sizes[level];
        let (sx, sy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
        let mut next = Image::new(dw, dh);
        let fast_bilinear = levels >= 2 && level == 0;
        for_each_row_band(&mut next.px, dw, dh, |y, row| {
            let v = (y as f32 + 0.5) * sy;
            for x in 0..dw {
                let u = (x as f32 + 0.5) * sx;
                let at = x * 4;
                if fast_bilinear {
                    let s = sample_cpu(&cur, u, v, repeat_edge);
                    row[at..at + 4].copy_from_slice(&s);
                } else {
                    let a0 = sample_cpu(&cur, u - 2.0 * delta, v, repeat_edge);
                    let a1 = sample_cpu(&cur, u + 2.0 * delta, v, repeat_edge);
                    let a2 = sample_cpu(&cur, u, v - 2.0 * delta, repeat_edge);
                    let a3 = sample_cpu(&cur, u, v + 2.0 * delta, repeat_edge);
                    let d0 = sample_cpu(&cur, u - delta, v - delta, repeat_edge);
                    let d1 = sample_cpu(&cur, u + delta, v - delta, repeat_edge);
                    let d2 = sample_cpu(&cur, u - delta, v + delta, repeat_edge);
                    let d3 = sample_cpu(&cur, u + delta, v + delta, repeat_edge);
                    for k in 0..4 {
                        row[at + k] = (a0[k] + a1[k] + a2[k] + a3[k]) * (1.0 / 12.0)
                            + (d0[k] + d1[k] + d2[k] + d3[k]) * (1.0 / 6.0);
                    }
                }
            }
        });
        cur = next;
    }
    cur
}

/// Generate a normalized 2D regular polygonal aperture bokeh PSF.
fn polygonal_bokeh_psf(radius: f32, blades: usize, angle_rad: f32) -> (Vec<f32>, usize, usize) {
    let r = radius.max(1.0);
    let n = blades.max(3) as f32;
    let bound = r.ceil() as usize + 1;
    let size = 2 * bound + 1;
    let mut k = vec![0.0f32; size * size];
    let mut sum = 0.0f64;
    let sector = std::f32::consts::TAU / n;
    let apothem = r * (sector * 0.5).cos();
    for y in 0..size {
        let dy = y as f32 - bound as f32;
        for x in 0..size {
            let dx = x as f32 - bound as f32;
            let mut max_proj = f32::NEG_INFINITY;
            for b in 0..blades.max(3) {
                let theta = angle_rad + b as f32 * sector;
                let proj = dx * theta.cos() + dy * theta.sin();
                max_proj = max_proj.max(proj);
            }
            let cov = (apothem - max_proj + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                k[y * size + x] = cov;
                sum += f64::from(cov);
            }
        }
    }
    if sum > 0.0 {
        let inv = (1.0 / sum) as f32;
        for v in &mut k {
            *v *= inv;
        }
    }
    (k, size, size)
}

/// Classical cyclic Jacobi eigendecomposition for a symmetric `n × n` matrix.
fn jacobi_symmetric_eigen(a: &mut [f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut v = vec![0.0f64; n * n];
    for i in 0..n {
        v[i * n + i] = 1.0;
    }
    for _ in 0..64 {
        let mut max_off = 0.0f64;
        for p in 0..n {
            for q in (p + 1)..n {
                let apq = a[p * n + q];
                let abs_apq = apq.abs();
                if abs_apq > max_off {
                    max_off = abs_apq;
                }
                if abs_apq <= 1e-15 {
                    continue;
                }
                let app = a[p * n + p];
                let aqq = a[q * n + q];
                let tau = (aqq - app) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;
                a[p * n + p] = app - t * apq;
                a[q * n + q] = aqq + t * apq;
                a[p * n + q] = 0.0;
                a[q * n + p] = 0.0;
                for r in 0..n {
                    if r == p || r == q {
                        continue;
                    }
                    let arp = a[r * n + p];
                    let arq = a[r * n + q];
                    let nrp = c * arp - s * arq;
                    let nrq = s * arp + c * arq;
                    a[r * n + p] = nrp;
                    a[p * n + r] = nrp;
                    a[r * n + q] = nrq;
                    a[q * n + r] = nrq;
                }
                for r in 0..n {
                    let vrp = v[r * n + p];
                    let vrq = v[r * n + q];
                    v[r * n + p] = c * vrp - s * vrq;
                    v[r * n + q] = s * vrp + c * vrq;
                }
            }
        }
        if max_off <= 1e-13 {
            break;
        }
    }
    let evals = (0..n).map(|i| a[i * n + i]).collect();
    (evals, v)
}

/// Decompose a square/rectangular 2D PSF kernel into its rank-`k` (`1..=3`) [`LowRankPsf`].
fn decompose_low_rank_psf(
    kernel: &[f32],
    width: usize,
    height: usize,
    rank: usize,
) -> Option<LowRankPsf> {
    if width == 0 || height == 0 || kernel.len() != width * height {
        return None;
    }
    let k = rank.clamp(1, 3).min(width).min(height);
    let total_energy: f64 = kernel.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    if total_energy <= 1e-18 {
        return None;
    }
    let mut raw_components: Vec<(f64, Vec<f64>, Vec<f64>)> = Vec::with_capacity(k);
    let mut captured = 0.0f64;
    let mut gram = vec![0.0f64; width * width];
    for r in 0..height {
        let row = &kernel[r * width..(r + 1) * width];
        for i in 0..width {
            let ri = f64::from(row[i]);
            if ri == 0.0 {
                continue;
            }
            for j in i..width {
                gram[i * width + j] += ri * f64::from(row[j]);
            }
        }
    }
    for i in 0..width {
        for j in 0..i {
            gram[i * width + j] = gram[j * width + i];
        }
    }
    let (evals, evecs) = jacobi_symmetric_eigen(&mut gram, width);
    let mut order: Vec<usize> = (0..width).collect();
    order.sort_by(|&a, &b| evals[b].total_cmp(&evals[a]));
    for &idx in order.iter().take(k) {
        let lam = evals[idx];
        if lam <= 1e-16 * total_energy {
            break;
        }
        let sigma = lam.sqrt();
        let v: Vec<f64> = (0..width).map(|r| evecs[r * width + idx]).collect();
        let mut u = vec![0.0f64; height];
        for y in 0..height {
            let mut sum = 0.0f64;
            let row = &kernel[y * width..(y + 1) * width];
            for x in 0..width {
                sum += f64::from(row[x]) * v[x];
            }
            u[y] = sum / sigma;
        }
        captured += lam;
        raw_components.push((sigma, u, v));
    }
    if raw_components.is_empty() {
        return None;
    }
    let dc_gain: f64 = raw_components
        .iter()
        .map(|(s, u, v)| s * u.iter().sum::<f64>() * v.iter().sum::<f64>())
        .sum();
    let norm = if dc_gain.abs() > 1e-9 {
        1.0 / dc_gain
    } else {
        1.0
    };
    let components = raw_components
        .into_iter()
        .map(|(s, u, v)| {
            (
                (s * norm) as f32,
                u.into_iter().map(|x| x as f32).collect(),
                v.into_iter().map(|x| x as f32).collect(),
            )
        })
        .collect();
    Some(LowRankPsf {
        width,
        height,
        components,
        energy_captured: (captured / total_energy).clamp(0.0, 1.0) as f32,
    })
}

fn cached_bokeh_psf(radius: f32, blades: usize, angle_rad: f32) -> Option<Arc<LowRankPsf>> {
    type Key = (u32, usize, u32);
    static PSF_CACHE: OnceLock<Mutex<HashMap<Key, Arc<LowRankPsf>>>> = OnceLock::new();
    let key: Key = (radius.to_bits(), blades, angle_rad.to_bits());
    let cache = PSF_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(&key) {
            return Some(Arc::clone(hit));
        }
    }
    let (k, w, h) = polygonal_bokeh_psf(radius, blades, angle_rad);
    let psf = Arc::new(decompose_low_rank_psf(&k, w, h, 3)?);
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert(key, Arc::clone(&psf));
    Some(psf)
}

/// CPU separable low-rank PSF convolution matching [`kerf_gpu::Frame::convolve_low_rank_psf`].
fn convolve_low_rank_psf_cpu(img: &Image, psf: &LowRankPsf, repeat_edge: bool) -> Image {
    let (w, h) = (img.w, img.h);
    let mut out = Image::new(w, h);
    let rx = (psf.width / 2) as i32;
    let ry = (psf.height / 2) as i32;
    let mut horiz = Image::new(w, h);
    for (sigma, u_vec, v_vec) in &psf.components {
        for_each_row_band(&mut horiz.px, w, h, |y, row| {
            for x in 0..w {
                let mut acc = [0.0f32; 4];
                for (k, &wt) in v_vec.iter().enumerate() {
                    if wt != 0.0 {
                        let p = load_cpu(img, x as i32 + k as i32 - rx, y as i32, repeat_edge);
                        for c in 0..4 {
                            acc[c] += p[c] * wt;
                        }
                    }
                }
                let at = x * 4;
                row[at..at + 4].copy_from_slice(&acc);
            }
        });
        for_each_row_band(&mut out.px, w, h, |y, row| {
            for x in 0..w {
                let mut acc = [0.0f32; 4];
                for (k, &wt) in u_vec.iter().enumerate() {
                    if wt != 0.0 {
                        let p = load_cpu(&horiz, x as i32, y as i32 + k as i32 - ry, repeat_edge);
                        for c in 0..4 {
                            acc[c] += p[c] * wt;
                        }
                    }
                }
                let at = x * 4;
                for c in 0..4 {
                    row[at + c] += acc[c] * sigma;
                }
            }
        });
    }
    out
}

// ------------------------------------------------------------------------- GPU JFA SDF Outline

const SDF_OUTLINE_WGSL: &str = r#"
struct SdfUniforms {
    params: vec4<f32>,
    color: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: SdfUniforms;
@group(0) @binding(1) var src: texture_2d<f32>;
@group(0) @binding(2) var dst: texture_storage_2d<rgba32float, write>;
@group(0) @binding(3) var aux: texture_2d<f32>;

fn alpha_at(dims: vec2<i32>, p: vec2<i32>) -> f32 {
    if p.x < 0 || p.y < 0 || p.x >= dims.x || p.y >= dims.y {
        return 0.0;
    }
    return textureLoad(src, p, 0).w;
}

@compute @workgroup_size(16, 16)
fn sdf_seed(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(i32(gid.x), i32(gid.y));
    if p.x >= dims.x || p.y >= dims.y {
        return;
    }
    let here = alpha_at(dims, p);
    let at = vec2<f32>(f32(p.x) + 0.5, f32(p.y) + 0.5);
    var best = vec2<f32>(-1e6, -1e6);
    var best_d2 = dot(best - at, best - at);
    let offsets = array<vec2<i32>, 4>(
        vec2<i32>(1, 0),
        vec2<i32>(-1, 0),
        vec2<i32>(0, 1),
        vec2<i32>(0, -1),
    );
    for (var i = 0; i < 4; i = i + 1) {
        let d = offsets[i];
        let there = alpha_at(dims, p + d);
        if (here >= 0.5) == (there >= 0.5) {
            continue;
        }
        let along = (here - 0.5) / (here - there);
        let met = at + vec2<f32>(f32(d.x), f32(d.y)) * along;
        let diff = met - at;
        let d2 = dot(diff, diff);
        if d2 < best_d2 {
            best = met;
            best_d2 = d2;
        }
    }
    textureStore(dst, p, vec4<f32>(best.x, best.y, 0.0, 0.0));
}

@compute @workgroup_size(16, 16)
fn sdf_jump(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(i32(gid.x), i32(gid.y));
    if p.x >= dims.x || p.y >= dims.y {
        return;
    }
    let step_px = i32(u.params.x);
    let at = vec2<f32>(f32(p.x) + 0.5, f32(p.y) + 0.5);
    var best = textureLoad(src, p, 0).xy;
    var best_d2 = dot(best - at, best - at);
    for (var dy = -1; dy <= 1; dy = dy + 1) {
        for (var dx = -1; dx <= 1; dx = dx + 1) {
            let np = p + vec2<i32>(dx * step_px, dy * step_px);
            if np.x < 0 || np.y < 0 || np.x >= dims.x || np.y >= dims.y {
                continue;
            }
            let cand = textureLoad(src, np, 0).xy;
            let diff = cand - at;
            let d2 = dot(diff, diff);
            if d2 < best_d2 {
                best = cand;
                best_d2 = d2;
            }
        }
    }
    textureStore(dst, p, vec4<f32>(best.x, best.y, 0.0, 0.0));
}

@compute @workgroup_size(16, 16)
fn sdf_composite(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = vec2<i32>(textureDimensions(src));
    let p = vec2<i32>(i32(gid.x), i32(gid.y));
    if p.x >= dims.x || p.y >= dims.y {
        return;
    }
    let px = textureLoad(src, p, 0);
    let seed = textureLoad(aux, p, 0).xy;
    let at = vec2<f32>(f32(p.x) + 0.5, f32(p.y) + 0.5);
    let width_px = u.params.x;
    let far = u.params.y;
    let mix_amt = u.params.z;
    let raw_dist = min(length(seed - at), far);
    let dist = select(-raw_dist, raw_dist, px.w >= 0.5);
    let out_a = select(
        clamp(width_px + 0.5 + dist, 0.0, 1.0) * u.color.w,
        u.color.w,
        dist >= 0.0,
    );
    let inv = max(1.0 - px.w, 0.0);
    let wet = vec4<f32>(
        px.x + u.color.x * out_a * inv,
        px.y + u.color.y * out_a * inv,
        px.z + u.color.z * out_a * inv,
        px.w + out_a * inv,
    );
    textureStore(dst, p, mix(px, wet, mix_amt));
}
"#;

struct SdfOutlinePipelines {
    layout: Arc<wgpu::BindGroupLayout>,
    seed: Arc<wgpu::ComputePipeline>,
    jump: Arc<wgpu::ComputePipeline>,
    composite: Arc<wgpu::ComputePipeline>,
}

fn sdf_outline_pipelines(gpu: &Gpu) -> Option<Arc<SdfOutlinePipelines>> {
    static CACHE: OnceLock<Mutex<HashMap<usize, Arc<SdfOutlinePipelines>>>> = OnceLock::new();
    let device_key = std::ptr::from_ref(gpu) as usize;
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(&device_key) {
            return Some(Arc::clone(hit));
        }
    }
    let built = gpu
        .build(|device| {
            let layout = kerf_gpu::kernel_layout(device);
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-sdf-outline"),
                source: wgpu::ShaderSource::Wgsl(SDF_OUTLINE_WGSL.into()),
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-sdf-outline"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let make = |entry: &str| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                })
            };
            (
                layout,
                make("sdf_seed"),
                make("sdf_jump"),
                make("sdf_composite"),
            )
        })
        .ok()?;
    let entry = Arc::new(SdfOutlinePipelines {
        layout: Arc::new(built.0),
        seed: Arc::new(built.1),
        jump: Arc::new(built.2),
        composite: Arc::new(built.3),
    });
    let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
    guard.insert(device_key, Arc::clone(&entry));
    Some(entry)
}

fn pack_sdf_uniforms(params: [f32; 4], color: [f32; 4]) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    for (i, v) in params.iter().chain(color.iter()).enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&v.to_ne_bytes());
    }
    bytes
}

fn run_sdf_outline_gpu(
    frame: &mut GpuFrame<'static>,
    picture: GpuPicture,
    width_px: f32,
    color: [f32; 4],
    mix: f32,
) -> Option<GpuPicture> {
    let pipes = sdf_outline_pipelines(frame.gpu())?;
    let (w, h) = (picture.w, picture.h);
    let groups = (w.div_ceil(16), h.div_ceil(16));
    let first = bevel::first_jump(f64::from(width_px));
    let far = bevel::reach(first);

    let mut cur = frame.take(w, h);
    let seed_u = pack_sdf_uniforms([0.0; 4], color);
    frame.dispatch(
        &pipes.seed,
        &pipes.layout,
        &seed_u,
        (&picture.view, &cur.view, None),
        groups,
    );
    for jump in bevel::jumps(first) {
        let next = frame.take(w, h);
        let jump_u = pack_sdf_uniforms([jump as f32, 0.0, 0.0, 0.0], color);
        frame.dispatch(
            &pipes.jump,
            &pipes.layout,
            &jump_u,
            (&cur.view, &next.view, None),
            groups,
        );
        frame.release(cur);
        cur = next;
    }
    let dst = frame.take(w, h);
    let comp_u = pack_sdf_uniforms([width_px, far, mix, 0.0], color);
    frame.dispatch(
        &pipes.composite,
        &pipes.layout,
        &comp_u,
        (&picture.view, &dst.view, Some(&cur.view)),
        groups,
    );
    frame.release(cur);
    frame.release(picture);
    Some(dst)
}

// ------------------------------------------------------------------------- GPU Pipeline Cache & Dispatch

struct CachedGpuProgram {
    pipeline: Arc<wgpu::ComputePipeline>,
    layout: Arc<wgpu::BindGroupLayout>,
    aov: bool,
}

type GpuProgramCache = Mutex<HashMap<(usize, (u64, u64), bool), Arc<CachedGpuProgram>>>;

fn gpu_program_pipeline(gpu: &Gpu, program: &CompiledProgram) -> Option<Arc<CachedGpuProgram>> {
    static GPU_CACHE: OnceLock<GpuProgramCache> = OnceLock::new();
    let device_key = std::ptr::from_ref(gpu) as usize;
    let aov = program.inputs().needs_aov_layout();
    let key = (device_key, program.fingerprint(), aov);

    let cache = GPU_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = guard.get(&key) {
            return Some(Arc::clone(hit));
        }
    }

    let shader = program.wgsl_cached();
    let built = gpu
        .build(|device| {
            let layout = if aov {
                kerf_gpu::aov_kernel_layout(device)
            } else {
                kerf_gpu::kernel_layout(device)
            };
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-program-kernel"),
                source: wgpu::ShaderSource::Wgsl(shader.wgsl.as_str().into()),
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
/// textures (`depth`, `normal`, `velocity`, `ids`), returning the newly written output [`GpuPicture`].
pub(super) fn run_program_gpu(
    frame: &mut GpuFrame<'static>,
    src: &GpuPicture,
    program: &CompiledProgram,
    uniforms: &ProgramUniforms,
    aux: Option<&GpuPicture>,
    aovs: GpuAovs<'_>,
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
                aovs.3.map(|p| &p.view),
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
    (audio, onset): ([f32; 4], f32),
) -> Option<GpuPicture> {
    let (src, stdlib_def) = resolve_transition_source(params).ok()?;
    let program = compile_cached(&[src]).ok()?;
    let stage = eval_stage_params(params, stdlib_def, at);
    let uniforms = ProgramUniforms {
        time: at.seconds() as f32,
        progress: u,
        onset,
        mix: 1.0,
        audio,
        stages: vec![stage],
    };
    run_program_gpu(
        frame,
        a,
        &program,
        &uniforms,
        Some(b),
        (None, None, None, None),
    )
}

/// True if the `kernel.fx` or `kernel.transition` parameter block compiles to a program that
/// reads `audio` or `onset` reactive uniforms.
pub(super) fn params_read_audio(params: &Params, is_transition: bool) -> bool {
    if is_transition {
        let Ok((src, _)) = resolve_transition_source(params) else {
            return false;
        };
        return compile_cached(&[src])
            .map(|prog| prog.inputs().contains(InputMask::AUDIO))
            .unwrap_or(false);
    }
    match kernel_op(params) {
        KernelOp::Map => {
            let Ok((src, _)) = resolve_fx_source(params) else {
                return false;
            };
            compile_cached(&[src])
                .map(|prog| prog.inputs().contains(InputMask::AUDIO))
                .unwrap_or(false)
        }
        KernelOp::Surface => {
            let Ok((src, _)) = three_d::surface::resolve_surface_source(params) else {
                return false;
            };
            three_d::surface::compile_surface_cached(&[src])
                .map(|prog| prog.inputs().contains(InputMask::AUDIO))
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// Sample audio envelopes `(audio=[rms, bass, mid, high], onset)` for a sequence at `at`.
pub(super) fn sequence_audio_at(sequence: &SequencePlan, at: Time) -> ([f32; 4], f32) {
    let Some(table) = &sequence.audio_table else {
        return ([0.0; 4], 0.0);
    };
    let t = at.seconds();
    let mut bands = [0.0f32; 4];
    let mut onset = 0.0f32;
    for sound in &sequence.sounds {
        let id = sound.id.as_str();
        bands[0] = bands[0].max(table.sample(id, kerf_model::AudioBand::Audio, t) as f32);
        bands[1] = bands[1].max(table.sample(id, kerf_model::AudioBand::Bass, t) as f32);
        bands[2] = bands[2].max(table.sample(id, kerf_model::AudioBand::Mid, t) as f32);
        bands[3] = bands[3].max(table.sample(id, kerf_model::AudioBand::High, t) as f32);
        onset = onset.max(table.sample(id, kerf_model::AudioBand::Onset, t) as f32);
    }
    (bands, onset)
}

/// A Kernel DSL compile failure discovered during static project validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelCompileError {
    /// Sequence containing the clip or transition.
    pub sequence: String,
    /// Clip id (for `kernel.fx`) or transition id (for `kernel.transition`).
    pub entity: String,
    /// Human-readable error including entity context and byte offset from `kerf-kernel`.
    pub message: String,
}

/// Compile-check every inline `code` expression on `kernel.fx` (`op=map` and `op=surface`) and
/// `kernel.transition` across all sequences in `project`.
///
/// Unknown `stdlib` ids are validated by `kerf_model::validate`; this function focuses on
/// compiling inline Kernel DSL `code` so syntax, type, and limit errors surface at check/edit
/// time instead of failing silently at render time.
pub fn validate_kernels(project: &kerf_model::Project) -> Vec<KernelCompileError> {
    let mut errors = Vec::new();
    for sequence in &project.sequences {
        for track in &sequence.tracks {
            if !track.enabled {
                continue;
            }
            for clip in &track.clips {
                if !clip.enabled {
                    continue;
                }
                for (index, effect) in clip.effects.iter().enumerate() {
                    if !effect.enabled || effect.fx.as_str() != KERNEL_FX {
                        continue;
                    }
                    let op = kernel_op(&effect.params);
                    if !matches!(op, KernelOp::Map | KernelOp::Surface) {
                        continue;
                    }
                    let code = static_text(&effect.params, "code").unwrap_or("").trim();
                    if code.is_empty() {
                        continue;
                    }
                    let compiled = match op {
                        KernelOp::Surface => {
                            three_d::surface::compile_surface_cached(&[code.to_owned()])
                        }
                        _ => compile_cached(&[code.to_owned()]),
                    };
                    if let Err(err) = compiled {
                        errors.push(KernelCompileError {
                            sequence: sequence.id.to_string(),
                            entity: clip.id.to_string(),
                            message: format!(
                                "clip `{}` effect #{} (`kernel.fx`): {err}",
                                clip.id,
                                index + 1
                            ),
                        });
                    }
                }
            }
            for transition in &track.transitions {
                if transition.fx.as_str() != KERNEL_TRANSITION {
                    continue;
                }
                let code = static_text(&transition.params, "code").unwrap_or("").trim();
                if code.is_empty() {
                    continue;
                }
                if let Err(err) = compile_cached(&[code.to_owned()]) {
                    errors.push(KernelCompileError {
                        sequence: sequence.id.to_string(),
                        entity: transition.id.to_string(),
                        message: format!(
                            "transition `{}` (`kernel.transition`): {err}",
                            transition.id
                        ),
                    });
                }
            }
        }
    }
    errors
}

/// The 3D scene passes a kernel program reads, by the names its DSL gives them.
fn scene_passes_read(inputs: InputMask) -> Vec<&'static str> {
    [
        (InputMask::DEPTH, "depth"),
        (InputMask::NORMAL, "normal"),
        (InputMask::VELOCITY, "velocity"),
        (InputMask::IDS, "ids"),
    ]
    .into_iter()
    .filter(|(flag, _)| inputs.contains(*flag))
    .map(|(_, name)| name)
    .collect()
}

fn passes_said(passes: &[&str]) -> String {
    passes
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every `kernel.fx` (`op=map`) on a clip that is not a `gen=camera` clip, every
/// `kernel.fx` (`op=surface`) on a clip that is not a `gen=mesh` clip, and every
/// `kernel.transition` whose program reads a 3D scene pass (`depth`, `normal`, `velocity`,
/// `ids`), inline or through its `stdlib` kernel.
///
/// Only a camera's effects are given those passes: anywhere else the program reads an empty
/// scene on every pixel (depth 0, that is as far as can be; a normal facing the camera; no
/// motion; no ids), so it applies uniformly as if the whole frame were background, without a
/// word: a depth fog washes the whole clip over, a depth multiply turns it black. Footage carries
/// no depth of its own, so an effect that means to read it is told so here. Similarly,
/// `op=surface` executes on a 3D mesh manifold and has no effect on non-mesh clips. Programs that
/// do not compile are [`validate_kernels`]'s to say.
pub fn kernel_scene_warnings(project: &kerf_model::Project) -> Vec<KernelCompileError> {
    let reads = |source: (String, Option<&'static StdlibKernel>)| {
        compile_cached(&[source.0])
            .map(|program| scene_passes_read(program.inputs()))
            .unwrap_or_default()
    };
    let mut warnings = Vec::new();
    for sequence in &project.sequences {
        for track in &sequence.tracks {
            if !track.enabled {
                continue;
            }
            for clip in &track.clips {
                if !clip.enabled {
                    continue;
                }
                let is_camera = matches!(
                    &clip.content,
                    kerf_model::Content::Generator { fx, .. } if fx == "camera"
                );
                let is_mesh = matches!(
                    &clip.content,
                    kerf_model::Content::Generator { fx, .. } if fx == "mesh"
                );
                for (index, effect) in clip.effects.iter().enumerate() {
                    if !effect.enabled || effect.fx.as_str() != KERNEL_FX {
                        continue;
                    }
                    match kernel_op(&effect.params) {
                        KernelOp::Map if !is_camera => {
                            let Ok(source) = resolve_fx_source(&effect.params) else {
                                continue;
                            };
                            let passes = reads(source);
                            if passes.is_empty() {
                                continue;
                            }
                            warnings.push(KernelCompileError {
                                sequence: sequence.id.to_string(),
                                entity: clip.id.to_string(),
                                message: format!(
                                    "clip `{}` effect #{} (`kernel.fx`) reads {}, which only a `gen=camera@1` clip's effects are given; on this clip it reads an empty scene everywhere (depth 0 = as far as can be, a normal facing the camera, no motion, no ids), so the effect applies uniformly as if the whole frame were background. Footage has no depth of its own: put the effect on a camera over a 3D scene",
                                    clip.id,
                                    index + 1,
                                    passes_said(&passes)
                                ),
                            });
                        }
                        KernelOp::Surface if !is_mesh => {
                            warnings.push(KernelCompileError {
                                sequence: sequence.id.to_string(),
                                entity: clip.id.to_string(),
                                message: format!(
                                    "clip `{}` effect #{} (`kernel.fx op=surface`) runs on 3D mesh manifolds and has no effect on non-mesh clips; attach it to a `gen=mesh@1` clip (or use `op=map` for 2D/camera shaders)",
                                    clip.id,
                                    index + 1
                                ),
                            });
                        }
                        _ => {}
                    }
                }
            }
            for transition in &track.transitions {
                if transition.fx.as_str() != KERNEL_TRANSITION {
                    continue;
                }
                let Ok(source) = resolve_transition_source(&transition.params) else {
                    continue;
                };
                let passes = reads(source);
                if passes.is_empty() {
                    continue;
                }
                warnings.push(KernelCompileError {
                    sequence: sequence.id.to_string(),
                    entity: transition.id.to_string(),
                    message: format!(
                        "transition `{}` (`kernel.transition`) reads {}, which a transition is never given (its only images are `a` and `b`); it reads an empty scene everywhere (depth 0 = as far as can be, a normal facing the camera, no motion, no ids)",
                        transition.id,
                        passes_said(&passes)
                    ),
                });
            }
        }
    }
    warnings
}

#[cfg(test)]
mod old_against_shared {
    //! The CPU pyramid passes here against their shared copies in `kerf_raster::pyramid`,
    //! bit for bit, before these are deleted.
    use super::*;
    use kerf_raster::pyramid as shared;

    fn picture(w: usize, h: usize, seed: u32) -> Image {
        let mut img = Image::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let n = |k: u32| kerf_raster::hash_noise(x as u32, y as u32, seed * 8 + k);
                let a = 0.2 + 0.8 * n(3);
                let i = (y * w + x) * 4;
                img.px[i..i + 4].copy_from_slice(&[3.0 * n(0) * a, n(1) * a, 0.5 * n(2) * a, a]);
            }
        }
        img
    }

    fn bits(img: &Image) -> Vec<u32> {
        img.px.iter().map(|v| v.to_bits()).collect()
    }

    fn digest(values: impl IntoIterator<Item = u32>) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for v in values {
            for b in v.to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        }
        h
    }

    const SIZES: [(usize, usize); 7] = [
        (1, 1),
        (3, 2),
        (17, 9),
        (64, 48),
        (161, 97),
        (320, 180),
        (513, 257),
    ];

    #[test]
    fn dual_kawase_blur_is_the_shared_one() {
        for (k, &(w, h)) in SIZES.iter().enumerate() {
            let img = picture(w, h, k as u32);
            for sigma in [0.2f32, 0.3, 0.9, 2.0, 5.5, 12.0, 28.0, 60.0, 200.0] {
                for repeat_edge in [true, false] {
                    let old = dual_kawase_blur_cpu(&img, sigma, repeat_edge);
                    let new = shared::dual_kawase_blur(&img, sigma, repeat_edge);
                    assert_eq!((old.w, old.h), (new.w, new.h));
                    assert!(
                        bits(&old) == bits(&new),
                        "{w}x{h} sigma={sigma} {repeat_edge}"
                    );
                    assert_eq!(
                        kawase_schedule(sigma, w as u32, h as u32),
                        shared::kawase_schedule(sigma, w as u32, h as u32)
                    );
                }
            }
        }
    }

    #[test]
    fn bokeh_psf_and_its_convolution_are_the_shared_ones() {
        let img = picture(161, 97, 5);
        let same = |a: &[f32], b: &[f32]| {
            a.iter()
                .map(|v| v.to_bits())
                .eq(b.iter().map(|v| v.to_bits()))
        };
        for radius in [0.5f32, 1.0, 2.5, 6.0, 13.7, 31.0, 48.0] {
            for blades in [3usize, 5, 6, 9, 16] {
                for angle in [0.0f32, 0.26, 1.3] {
                    let (ko, wo, ho) = polygonal_bokeh_psf(radius, blades, angle);
                    let (kn, wn, hn) = shared::polygonal_bokeh_psf(radius, blades, angle);
                    assert_eq!((wo, ho), (wn, hn));
                    assert!(same(&ko, &kn));
                    for rank in [1usize, 2, 3] {
                        let old = decompose_low_rank_psf(&ko, wo, ho, rank);
                        let new = shared::LowRankPsf::decompose(&kn, wn, hn, rank);
                        let (Some(old), Some(new)) = (old, new) else {
                            panic!("radius={radius} blades={blades} rank={rank}");
                        };
                        assert_eq!((old.width, old.height), (new.width, new.height));
                        assert_eq!(old.energy_captured.to_bits(), new.energy_captured.to_bits());
                        assert_eq!(old.components.len(), new.components.len());
                        for (a, b) in old.components.iter().zip(&new.components) {
                            assert_eq!(a.0.to_bits(), b.0.to_bits());
                            assert!(same(&a.1, &b.1) && same(&a.2, &b.2));
                        }
                        if rank == 3 && blades == 6 {
                            for repeat_edge in [true, false] {
                                let o = convolve_low_rank_psf_cpu(&img, &old, repeat_edge);
                                let n = shared::convolve_low_rank_psf(&img, &new, repeat_edge);
                                assert!(bits(&o) == bits(&n), "radius={radius} {repeat_edge}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bloom_is_the_shared_one() {
        for (k, &(w, h)) in SIZES.iter().enumerate() {
            let img = picture(w, h, 40 + k as u32);
            for (threshold, knee, intensity, radius, scatter, anamorphic) in [
                (0.6f32, 0.3f32, 0.9f32, 20.0f32, 0.5f32, 0.0f32),
                (0.2, 0.05, 1.5, 4.0, 0.9, 0.7),
                (1.0, 0.5, 0.3, 64.0, 0.1, 1.0),
                (0.0, 0.0, 0.0, 8.0, 0.5, 0.2),
            ] {
                let tint = [1.0, 0.9, 0.7];
                let spec = BloomSpec {
                    threshold,
                    knee,
                    intensity,
                    radius,
                    scatter,
                    anamorphic,
                    tint,
                };
                let shared_spec = shared::BloomSpec {
                    threshold,
                    knee,
                    intensity,
                    radius,
                    scatter,
                    anamorphic,
                    tint,
                };
                let old = kerf_gpu::pyramid::anamorphic_bloom_cpu(&img, spec);
                let new = shared::anamorphic_bloom(&img, shared_spec);
                assert!(bits(&old) == bits(&new), "{w}x{h} {spec:?}");
                assert_eq!(
                    kerf_gpu::pyramid::bloom_schedule(radius, anamorphic, w as u32, h as u32),
                    shared::bloom_schedule(radius, anamorphic, w as u32, h as u32)
                );
            }
        }
    }

    /// The outputs the pinning tests in `kerf_raster::pyramid` are to keep, from the code here,
    /// and the time each pass takes here and there.
    #[test]
    #[ignore = "prints digests and timings"]
    fn digests_and_timings() {
        let img = picture(160, 120, 77);
        for (sigma, repeat_edge) in [(3.0f32, true), (12.0, false), (40.0, true)] {
            let out = dual_kawase_blur_cpu(&img, sigma, repeat_edge);
            println!("kawase {sigma} {repeat_edge}: {:#018x}", digest(bits(&out)));
        }
        let kernel: Vec<f32> = (0..9u32 * 7)
            .map(|i| kerf_raster::hash_noise(i % 9, i / 9, 3) + 0.05)
            .collect();
        let psf = decompose_low_rank_psf(&kernel, 9, 7, 3).expect("a psf");
        let psf_bits = psf
            .components
            .iter()
            .flat_map(|(s, u, v)| {
                std::iter::once(s.to_bits())
                    .chain(u.iter().map(|x| x.to_bits()))
                    .chain(v.iter().map(|x| x.to_bits()))
            })
            .collect::<Vec<_>>();
        println!("psf: {:#018x}", digest(psf_bits));
        for repeat_edge in [true, false] {
            let out = convolve_low_rank_psf_cpu(&img, &psf, repeat_edge);
            println!("psf conv {repeat_edge}: {:#018x}", digest(bits(&out)));
        }
        let spec = BloomSpec {
            threshold: 0.6,
            knee: 0.3,
            intensity: 0.9,
            radius: 20.0,
            scatter: 0.5,
            anamorphic: 0.4,
            tint: [1.0, 0.9, 0.7],
        };
        let out = kerf_gpu::pyramid::anamorphic_bloom_cpu(&img, spec);
        println!("bloom: {:#018x}", digest(bits(&out)));

        let big = picture(1920, 1080, 9);
        // Old and new alternate, and the fastest of each is kept: other work on the machine
        // only ever slows a run down.
        let time2 = |label: &str, old: &dyn Fn() -> Image, new: &dyn Fn() -> Image| {
            let (mut best_old, mut best_new) = (f64::INFINITY, f64::INFINITY);
            for _ in 0..9 {
                let start = std::time::Instant::now();
                std::hint::black_box(old());
                best_old = best_old.min(start.elapsed().as_secs_f64() * 1000.0);
                let start = std::time::Instant::now();
                std::hint::black_box(new());
                best_new = best_new.min(start.elapsed().as_secs_f64() * 1000.0);
            }
            println!("{label}: old {best_old:.1} ms, new {best_new:.1} ms");
        };
        time2(
            "kawase 1080p sigma 12",
            &|| dual_kawase_blur_cpu(&big, 12.0, true),
            &|| shared::dual_kawase_blur(&big, 12.0, true),
        );
        time2(
            "kawase 1080p sigma 3",
            &|| dual_kawase_blur_cpu(&big, 3.0, false),
            &|| shared::dual_kawase_blur(&big, 3.0, false),
        );
        let (k, w, h) = polygonal_bokeh_psf(8.0, 6, 0.26);
        let old_psf = decompose_low_rank_psf(&k, w, h, 3).expect("a psf");
        let new_psf = shared::LowRankPsf::decompose(&k, w, h, 3).expect("a psf");
        time2(
            "bokeh 1080p r 8",
            &|| convolve_low_rank_psf_cpu(&big, &old_psf, true),
            &|| shared::convolve_low_rank_psf(&big, &new_psf, true),
        );
        let shared_spec = shared::BloomSpec {
            threshold: 0.6,
            knee: 0.3,
            intensity: 0.9,
            radius: 20.0,
            scatter: 0.5,
            anamorphic: 0.4,
            tint: [1.0, 0.9, 0.7],
        };
        time2(
            "bloom 1080p",
            &|| kerf_gpu::pyramid::anamorphic_bloom_cpu(&big, spec),
            &|| shared::anamorphic_bloom(&big, shared_spec),
        );
    }
}
