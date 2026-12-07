//! GPU against CPU on the effects: [`FxOp::apply`] is the reference. Carried from FilmCraft's
//! `fx_tests.rs`.
//!
//! The working picture read back as f32 must match to [`EXACT`] per value (f32 arithmetic and the
//! GPU's `pow` and `sqrt` differ in the last bits). Step functions (Color Pass, Leave Color and
//! Change to Color keys, Extract) may flip a pixel that lands on a threshold; at most
//! [`FLIPS`] of the values may differ by more, and the others by up to [`STEP`].

use super::*;
use crate::video::effects::FxCtx;
use crate::video::project::{find_effect, EffectInstance, ParamValue};
use crate::video::tick::Tick;
use kerf_draw::Image;
use kerf_geom::Vec2;

const EXACT: f32 = 1e-4;
const FLIPS: f64 = 0.01;
const STEP: f32 = 1.0 / 255.0;

fn cx(t: Tick, px_scale: f32) -> FxCtx<'static> {
    FxCtx {
        t,
        px_scale,
        seconds: 0.0,
        timecode: "",
        clip_name: "",
        project: None,
        env: None,
        frame_rate: 24.0,
        working: kerf_color::WorkingSpace::Rec709,
    }
}

fn effect(id: &str, params: &[(&str, ParamValue)]) -> EffectInstance {
    let mut e = find_effect(id).unwrap_or_else(|| panic!("{id}")).instance();
    for (k, v) in params {
        e.params
            .get_mut(*k)
            .unwrap_or_else(|| panic!("{id}.{k}"))
            .value = v.clone();
    }
    e
}

fn fl(v: f64) -> ParamValue {
    ParamValue::Float(v)
}
fn col(r: f32, g: f32, b: f32) -> ParamValue {
    ParamValue::Color([r, g, b, 1.0])
}
fn ch(c: u32) -> ParamValue {
    ParamValue::Choice(c)
}
fn pt(x: f64, y: f64) -> ParamValue {
    ParamValue::Vec2(Vec2::new(x, y))
}

/// Linear premultiplied test picture: hue sweep along
/// x, lightness along y, a grey ramp, black and white columns, super-whites (up to 1.6), and
/// alpha 1 / partial / 0 bands.
fn picture(w: u32, h: u32) -> Vec<f32> {
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / (w - 1) as f32;
            let fy = y as f32 / (h - 1) as f32;
            let c = match x % 11 {
                0 => [0.0, 0.0, 0.0],
                1 => [1.0, 1.0, 1.0],
                2 => [fy, fy, fy],
                3 => [1.6 * fy, 1.2 * fy, 0.3],
                _ => {
                    let rgb = kerf_color::hsl_to_rgb(
                        fx,
                        0.25 + 0.75 * ((y % 5) as f32 / 4.0),
                        0.1 + 0.8 * fy,
                    );
                    rgb.map(kerf_color::srgb_to_linear)
                }
            };
            let a = match y % 7 {
                0 => 0.0,
                1 | 2 => 0.5 + 0.4 * fx,
                3 => 0.25,
                _ => 1.0,
            };
            px.extend_from_slice(&[c[0] * a, c[1] * a, c[2] * a, a]);
        }
    }
    px
}

/// Max |cpu − gpu| (finite values required) and the share of values off by more than 0.02.
fn compare(cpu: &[f32], gpu: &[f32]) -> (f32, f64) {
    assert_eq!(cpu.len(), gpu.len());
    let mut worst = 0f32;
    let mut flips = 0usize;
    for (a, b) in cpu.iter().zip(gpu) {
        assert!(b.is_finite(), "non-finite GPU value");
        let d = (a - b).abs() / (1.0 + a.abs());
        if d > 0.02 {
            flips += 1;
        } else {
            worst = worst.max(d);
        }
    }
    (worst, flips as f64 / cpu.len() as f64)
}

/// An effect id, its parameters, and whether a threshold may flip pixels.
type Case = (&'static str, Vec<(&'static str, ParamValue)>, bool);

fn cases() -> Vec<Case> {
    let mut cases = vec![
        (
            "brightness_contrast",
            vec![("brightness", fl(30.0)), ("contrast", fl(40.0))],
            false,
        ),
        (
            "brightness_contrast",
            vec![("brightness", fl(-100.0)), ("contrast", fl(-100.0))],
            false,
        ),
        (
            "brightness_contrast",
            vec![("brightness", fl(100.0)), ("contrast", fl(100.0))],
            false,
        ),
        (
            "brightness_contrast",
            vec![("brightness", fl(-20.0)), ("contrast", fl(900.0))],
            false,
        ),
        (
            "proc_amp",
            vec![
                ("brightness", fl(10.0)),
                ("contrast", fl(130.0)),
                ("hue", fl(200.0)),
                ("saturation", fl(150.0)),
            ],
            false,
        ),
        (
            "proc_amp",
            vec![("hue", fl(-400.0)), ("saturation", fl(0.0))],
            false,
        ),
        ("tint", vec![], false),
        (
            "tint",
            vec![
                ("black", col(0.2, 0.1, 0.5)),
                ("white", col(1.0, 0.9, 0.3)),
                ("amount", fl(60.0)),
            ],
            false,
        ),
        ("black_white", vec![], false),
        (
            "color_balance",
            vec![
                ("shadow_r", fl(50.0)),
                ("mid_g", fl(-40.0)),
                ("hi_b", fl(80.0)),
                ("shadow_b", fl(-100.0)),
                ("hi_r", fl(100.0)),
            ],
            false,
        ),
        (
            "color_balance",
            vec![
                ("mid_r", fl(70.0)),
                ("hi_g", fl(-60.0)),
                ("preserve", ParamValue::Bool(true)),
            ],
            false,
        ),
        (
            "leave_color",
            vec![
                ("amount", fl(80.0)),
                ("tolerance", fl(20.0)),
                ("softness", fl(30.0)),
            ],
            true,
        ),
        (
            "leave_color",
            vec![
                ("amount", fl(100.0)),
                ("color", col(0.1, 0.8, 0.2)),
                ("tolerance", fl(0.0)),
                ("softness", fl(0.0)),
            ],
            true,
        ),
        ("change_to_color", vec![], true),
        (
            "change_to_color",
            vec![
                ("hue_tol", fl(30.0)),
                ("softness", fl(10.0)),
                ("to", col(0.9, 0.9, 0.1)),
            ],
            true,
        ),
        ("color_pass", vec![("similarity", fl(30.0))], true),
        (
            "color_pass",
            vec![
                ("similarity", fl(45.0)),
                ("reverse", ParamValue::Bool(true)),
                ("color", col(0.2, 0.4, 0.9)),
            ],
            true,
        ),
        ("gamma_correction", vec![("gamma", fl(5.0))], false),
        ("gamma_correction", vec![("gamma", fl(28.0))], false),
        ("gamma_correction", vec![("gamma", fl(0.0))], false),
        ("gamma_correction", vec![("gamma", fl(-3.0))], false),
        (
            "levels",
            vec![
                ("in_black", fl(20.0)),
                ("in_white", fl(230.0)),
                ("out_black", fl(10.0)),
                ("out_white", fl(240.0)),
                ("gamma", fl(150.0)),
            ],
            false,
        ),
        (
            "levels",
            vec![
                ("in_black", fl(200.0)),
                ("in_white", fl(0.0)),
                ("gamma", fl(5.0)),
                ("out_white", fl(-50.0)),
            ],
            true,
        ),
        ("extract", vec![], true),
        ("extract", vec![("invert", ParamValue::Bool(true))], true),
        (
            "extract",
            vec![
                ("black", fl(40.0)),
                ("white", fl(200.0)),
                ("softness", fl(30.0)),
            ],
            true,
        ),
        (
            "extract",
            vec![
                ("black", fl(90.0)),
                ("white", fl(160.0)),
                ("invert", ParamValue::Bool(true)),
            ],
            true,
        ),
        (
            "extract",
            vec![
                ("black", fl(90.0)),
                ("white", fl(160.0)),
                ("softness", fl(1.0)),
            ],
            true,
        ),
        (
            "extract",
            vec![
                ("black", fl(40.0)),
                ("white", fl(200.0)),
                ("softness", fl(100.0)),
            ],
            true,
        ),
        (
            "extract",
            vec![("black", fl(160.0)), ("white", fl(90.0))],
            true,
        ),
        (
            "extract",
            vec![("black", fl(90.0)), ("white", fl(90.0))],
            true,
        ),
        ("invert", vec![("blend", fl(30.0))], false),
        ("invert", vec![("channel", ParamValue::Choice(1))], false),
        (
            "invert",
            vec![("channel", ParamValue::Choice(2)), ("blend", fl(70.0))],
            false,
        ),
        ("invert", vec![("channel", ParamValue::Choice(3))], false),
        (
            "invert",
            vec![("channel", ParamValue::Choice(4)), ("blend", fl(20.0))],
            false,
        ),
        ("invert", vec![("channel", ParamValue::Choice(9))], false),
        ("gaussian_blur", vec![("blurriness", fl(0.0))], false),
        (
            "reduce_interlace_flicker",
            vec![("softness", fl(1.0))],
            false,
        ),
        (
            "reduce_interlace_flicker",
            vec![("softness", fl(12.0))],
            false,
        ),
        ("gaussian_blur", vec![("blurriness", fl(5.0))], false),
        (
            "gaussian_blur",
            vec![
                ("blurriness", fl(5.0)),
                ("repeat_edge", ParamValue::Bool(true)),
            ],
            false,
        ),
        ("gaussian_blur", vec![("blurriness", fl(80.0))], false),
        (
            "gaussian_blur",
            vec![
                ("blurriness", fl(80.0)),
                ("repeat_edge", ParamValue::Bool(true)),
            ],
            false,
        ),
        (
            "gaussian_blur",
            vec![
                ("blurriness", fl(12.0)),
                ("dimensions", ParamValue::Choice(1)),
            ],
            false,
        ),
        (
            "gaussian_blur",
            vec![
                ("blurriness", fl(12.0)),
                ("dimensions", ParamValue::Choice(2)),
                ("repeat_edge", ParamValue::Bool(true)),
            ],
            false,
        ),
        (
            "gaussian_blur",
            vec![
                ("blurriness", fl(3000.0)),
                ("repeat_edge", ParamValue::Bool(true)),
            ],
            false,
        ),
        ("gaussian_blur", vec![("blurriness", fl(1e9))], false),
        ("gaussian_blur", vec![("blurriness", fl(-50.0))], false),
        (
            "directional_blur",
            vec![("length", fl(10.0)), ("direction", fl(30.0))],
            false,
        ),
        ("directional_blur", vec![("length", fl(0.2))], false),
        (
            "directional_blur",
            vec![("length", fl(1000.0)), ("direction", fl(-100.0))],
            false,
        ),
        ("sharpen", vec![("amount", fl(80.0))], false),
        ("sharpen", vec![("amount", fl(4000.0))], false),
        (
            "unsharp_mask",
            vec![
                ("amount", fl(150.0)),
                ("radius", fl(3.0)),
                ("threshold", fl(10.0)),
            ],
            true,
        ),
        ("unsharp_mask", vec![("radius", fl(0.1))], false),
        (
            "unsharp_mask",
            vec![("amount", fl(300.0)), ("radius", fl(250.0))],
            false,
        ),
        (
            "crop",
            vec![
                ("left", fl(10.0)),
                ("top", fl(5.0)),
                ("right", fl(20.0)),
                ("bottom", fl(15.0)),
            ],
            false,
        ),
        (
            "crop",
            vec![
                ("left", fl(10.0)),
                ("top", fl(5.0)),
                ("right", fl(20.0)),
                ("bottom", fl(15.0)),
                ("feather", fl(12.0)),
            ],
            false,
        ),
        (
            "crop",
            vec![
                ("left", fl(12.0)),
                ("top", fl(5.0)),
                ("right", fl(20.0)),
                ("zoom", ParamValue::Bool(true)),
            ],
            false,
        ),
        (
            "crop",
            vec![
                ("left", fl(70.0)),
                ("right", fl(70.0)),
                ("feather", fl(5000.0)),
            ],
            false,
        ),
        ("edge_feather", vec![("amount", fl(30.0))], false),
        (
            "asc_cdl",
            vec![
                ("r_slope", fl(1.4)),
                ("g_offset", fl(-0.1)),
                ("b_power", fl(2.2)),
                ("saturation", fl(1.6)),
            ],
            false,
        ),
        (
            "asc_cdl",
            vec![
                ("r_power", fl(0.0)),
                ("g_slope", fl(0.0)),
                ("saturation", fl(0.0)),
            ],
            false,
        ),
        (
            "channel_mix",
            vec![
                ("rr", fl(50.0)),
                ("rg", fl(60.0)),
                ("gb", fl(-80.0)),
                ("bc", fl(30.0)),
            ],
            false,
        ),
        (
            "channel_mix",
            vec![("rb", fl(120.0)), ("monochrome", ParamValue::Bool(true))],
            false,
        ),
        ("color_replace", vec![("similarity", fl(40.0))], true),
        (
            "color_replace",
            vec![
                ("similarity", fl(25.0)),
                ("solid", ParamValue::Bool(true)),
                ("target", col(0.3, 0.6, 0.2)),
            ],
            true,
        ),
        ("color_replace", vec![("similarity", fl(0.0))], true),
        ("alpha_adjust", vec![("opacity", fl(60.0))], false),
        (
            "alpha_adjust",
            vec![
                ("ignore", ParamValue::Bool(true)),
                ("invert", ParamValue::Bool(true)),
            ],
            false,
        ),
        (
            "alpha_adjust",
            vec![
                ("invert", ParamValue::Bool(true)),
                ("mask_only", ParamValue::Bool(true)),
                ("opacity", fl(150.0)),
            ],
            false,
        ),
        ("vignette", vec![], false),
        (
            "vignette",
            vec![
                ("amount", fl(-100.0)),
                ("midpoint", fl(50.0)),
                ("roundness", fl(0.0)),
                ("feather", fl(50.0)),
            ],
            false,
        ),
        (
            "vignette",
            vec![
                ("amount", fl(-30.0)),
                ("midpoint", fl(20.0)),
                ("roundness", fl(-100.0)),
                ("feather", fl(0.0)),
                ("color", col(0.1, 0.4, 0.7)),
            ],
            false,
        ),
        (
            "vignette",
            vec![
                ("amount", fl(40.0)),
                ("midpoint", fl(90.0)),
                ("roundness", fl(100.0)),
                ("feather", fl(100.0)),
            ],
            false,
        ),
        ("video_limiter", vec![], false),
        (
            "video_limiter",
            vec![
                ("axis", ch(0)),
                ("clip_level", ch(0)),
                ("compression", ch(0)),
            ],
            false,
        ),
        (
            "video_limiter",
            vec![
                ("axis", ch(1)),
                ("clip_level", ch(9)),
                ("compression", ch(4)),
            ],
            false,
        ),
        (
            "video_limiter",
            vec![
                ("axis", ch(2)),
                ("clip_level", ch(5)),
                ("compression", ch(2)),
            ],
            false,
        ),
        (
            "video_limiter",
            vec![
                ("axis", ch(3)),
                ("clip_level", ch(0)),
                ("compression", ch(1)),
            ],
            false,
        ),
        (
            "video_limiter",
            vec![
                ("axis", ch(2)),
                ("clip_level", ch(0)),
                ("compression", ch(0)),
                ("gamut_warning", ParamValue::Bool(true)),
                ("warning_color", col(0.0, 1.0, 0.0)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("temperature", fl(20.0)),
                ("tint", fl(-10.0)),
                ("exposure", fl(0.5)),
                ("contrast", fl(15.0)),
                ("highlights", fl(-20.0)),
                ("shadows", fl(25.0)),
                ("whites", fl(10.0)),
                ("blacks", fl(-15.0)),
                ("saturation", fl(110.0)),
                ("creative_on", ParamValue::Bool(false)),
                ("vignette_on", ParamValue::Bool(false)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("basic_on", ParamValue::Bool(false)),
                ("creative_sat", fl(120.0)),
                ("vibrance", fl(30.0)),
                ("faded_film", fl(25.0)),
                ("shadow_tint", col(0.4, 0.45, 0.6)),
                ("highlight_tint", col(0.6, 0.55, 0.4)),
                ("vignette_on", ParamValue::Bool(false)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("basic_on", ParamValue::Bool(false)),
                ("creative_on", ParamValue::Bool(false)),
                ("vignette_amount", fl(-3.0)),
                ("vignette_midpoint", fl(45.0)),
                ("vignette_roundness", fl(-30.0)),
                ("vignette_feather", fl(60.0)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("temperature", fl(-15.0)),
                ("tint", fl(10.0)),
                ("exposure", fl(0.3)),
                ("contrast", fl(20.0)),
                ("highlights", fl(-10.0)),
                ("shadows", fl(15.0)),
                ("whites", fl(-5.0)),
                ("blacks", fl(5.0)),
                ("saturation", fl(105.0)),
                ("creative_sat", fl(110.0)),
                ("vibrance", fl(20.0)),
                ("faded_film", fl(15.0)),
                ("shadow_tint", col(0.48, 0.5, 0.55)),
                ("highlight_tint", col(0.52, 0.5, 0.45)),
                ("vignette_amount", fl(2.0)),
                ("vignette_midpoint", fl(50.0)),
                ("vignette_roundness", fl(20.0)),
                ("vignette_feather", fl(50.0)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("exposure", fl(4.0)),
                ("contrast", fl(100.0)),
                ("temperature", fl(100.0)),
                ("tint", fl(100.0)),
                ("whites", fl(100.0)),
                ("blacks", fl(100.0)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("exposure", fl(-4.0)),
                ("contrast", fl(-100.0)),
                ("temperature", fl(-100.0)),
                ("tint", fl(-100.0)),
                ("whites", fl(-100.0)),
                ("blacks", fl(-100.0)),
            ],
            false,
        ),
    ];
    cases.extend(lumetri_look_and_wheel_cases());
    cases
}

/// Each named look at full, part, and over-full strength, and each wheel's three terms (hue on
/// its own, lightness on its own) alone and together, on their own and after the basic grade.
fn lumetri_look_and_wheel_cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for look in 1..=8 {
        for strength in [100.0, 37.0, 200.0] {
            cases.push((
                "lumetri",
                vec![("look", ch(look)), ("look_intensity", fl(strength))],
                false,
            ));
        }
    }
    for wheel in ["wheel_shadows", "wheel_midtones", "wheel_highlights"] {
        // The three channels of a wheel each take their own cosine, so two angles tell them apart.
        cases.push(("lumetri", vec![(wheel, pt(0.4, 0.0))], false));
        cases.push(("lumetri", vec![(wheel, pt(-0.21, 0.33))], false));
        // Past the rim the direction is what counts.
        cases.push(("lumetri", vec![(wheel, pt(3.0, -4.0))], false));
    }
    for (lightness, amount) in [
        ("wheel_shadows_l", 30.0),
        ("wheel_midtones_l", -45.0),
        ("wheel_highlights_l", 60.0),
    ] {
        cases.push(("lumetri", vec![(lightness, fl(amount))], false));
    }
    cases.extend([
        (
            "lumetri",
            vec![
                ("wheel_shadows", pt(-0.25, -0.04)),
                ("wheel_shadows_l", fl(-20.0)),
                ("wheel_midtones", pt(0.3, 0.17)),
                ("wheel_midtones_l", fl(15.0)),
                ("wheel_highlights", pt(0.12, 0.09)),
                ("wheel_highlights_l", fl(-35.0)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("temperature", fl(-45.0)),
                ("exposure", fl(-0.9)),
                ("contrast", fl(15.0)),
                ("creative_sat", fl(70.0)),
                ("look", ch(4)),
                ("look_intensity", fl(80.0)),
                ("wheel_shadows", pt(-0.1, -0.12)),
                ("wheel_highlights", pt(0.14, 0.14)),
                ("vignette_amount", fl(-2.0)),
            ],
            false,
        ),
        // A look over-full on grey near white goes past 1, and near black below 0, where the
        // wheels weigh the pixel by a luma held to 0 to 1.
        (
            "lumetri",
            vec![
                ("look", ch(1)),
                ("look_intensity", fl(200.0)),
                ("wheel_highlights", pt(-0.5, -0.3)),
                ("wheel_shadows", pt(0.4, 0.2)),
            ],
            false,
        ),
        (
            "lumetri",
            vec![
                ("look", ch(4)),
                ("look_intensity", fl(200.0)),
                ("wheel_shadows", pt(0.5, -0.2)),
                ("wheel_midtones", pt(-0.3, 0.4)),
            ],
            false,
        ),
        // The look off with its section, the wheels still on.
        (
            "lumetri",
            vec![
                ("creative_on", ParamValue::Bool(false)),
                ("look", ch(6)),
                ("wheel_midtones", pt(0.3, 0.17)),
            ],
            false,
        ),
        // The wheels off with their section, the look still on.
        (
            "lumetri",
            vec![
                ("wheels_on", ParamValue::Bool(false)),
                ("look", ch(6)),
                ("wheel_midtones", pt(0.3, 0.17)),
            ],
            false,
        ),
    ]);
    cases
}

/// `ops` on the GPU, read back.
fn on_gpu(gpu: &'static Gpu, image: &Image, ops: &[FxOp]) -> Vec<f32> {
    let mut frame = gpu.frame();
    let picture = frame.image(image);
    let out = run(&mut frame, picture, ops).expect("the stage builds");
    frame.read_floats(&out).expect("read back")
}

/// An accelerator with no graphics queue runs these kernels through OpenCL, which writes each out
/// from its WGSL: every one of them has to be something it writes.
#[test]
fn every_kernel_is_written_out_for_opencl() {
    let kernels = kerf_gpu::written_for_opencl(&source()).unwrap_or_else(|why| panic!("{why}"));
    assert!(kernels > 0);
}

#[test]
fn gpu_effects_match_cpu_exactly() {
    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };
    let (w, h) = (67usize, 41usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let mut failures = Vec::new();
    for (id, params, steps) in cases() {
        let e = effect(id, &params);
        let op = FxOp::eval(&e, &cx(Tick::ZERO, 1.0), w, h)
            .unwrap_or_else(|| panic!("{id} has no GPU op"));
        assert!(op.gpu_ok(), "{id} {params:?}: not GPU-capable");
        let mut cpu = image.clone();
        op.apply(&mut cpu);
        let gpu_px = on_gpu(gpu, &image, std::slice::from_ref(&op));
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        // A step function's pixel on a threshold moves a whole step.
        let exact = if steps { STEP } else { EXACT };
        if worst > exact || flips > if steps { FLIPS } else { 0.0 } {
            failures.push(format!("{id} {params:?}: {worst:.2e}, flips {flips:.4}"));
        }
    }
    assert!(
        failures.is_empty(),
        "GPU effects differ from the CPU:\n{}",
        failures.join("\n")
    );
}

/// Chains run in order, and Unsharp keeps its original while blurring, between other blurs.
#[test]
fn gpu_effect_chains_match_cpu() {
    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };
    let (w, h) = (96usize, 54usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let chains: Vec<Vec<EffectInstance>> = vec![
        vec![
            effect(
                "brightness_contrast",
                &[("brightness", fl(20.0)), ("contrast", fl(30.0))],
            ),
            effect("gaussian_blur", &[("blurriness", fl(8.0))]),
            effect("tint", &[("amount", fl(50.0))]),
        ],
        vec![
            effect(
                "gaussian_blur",
                &[
                    ("blurriness", fl(90.0)),
                    ("repeat_edge", ParamValue::Bool(true)),
                ],
            ),
            effect(
                "unsharp_mask",
                &[("amount", fl(200.0)), ("radius", fl(4.0))],
            ),
            effect(
                "gaussian_blur",
                &[
                    ("blurriness", fl(3.0)),
                    ("dimensions", ParamValue::Choice(1)),
                ],
            ),
            effect("sharpen", &[("amount", fl(50.0))]),
        ],
        vec![
            effect(
                "crop",
                &[
                    ("left", fl(10.0)),
                    ("bottom", fl(20.0)),
                    ("feather", fl(4.0)),
                ],
            ),
            effect("levels", &[("in_black", fl(15.0)), ("gamma", fl(80.0))]),
            effect("invert", &[("channel", ParamValue::Choice(4))]),
            effect(
                "directional_blur",
                &[("length", fl(6.0)), ("direction", fl(90.0))],
            ),
        ],
    ];
    for chain in chains {
        let cx = cx(Tick::ZERO, 1.0);
        let ops: Vec<FxOp> = chain
            .iter()
            .map(|e| FxOp::eval(e, &cx, w, h).expect("a GPU op"))
            .collect();
        let mut cpu = image.clone();
        for op in &ops {
            op.apply(&mut cpu);
        }
        let gpu_px = on_gpu(gpu, &image, &ops);
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        assert!(
            worst <= EXACT * 4.0 && flips <= FLIPS,
            "{worst:.2e}, flips {flips:.4}"
        );
    }
}

#[test]
fn fused_pointwise_wgsl_is_written_out_for_opencl() {
    use kerf_kernel::fusion::{compile_fused, OpKind};
    let signatures: &[&[OpKind]] = &[
        &[
            OpKind::BrightnessContrast,
            OpKind::Tint,
            OpKind::ColorBalance,
            OpKind::Gamma,
            OpKind::Levels,
            OpKind::AscCdl,
            OpKind::ChannelMix,
            OpKind::Invert(0),
            OpKind::BlackWhite,
            OpKind::Cineon(0),
        ],
        &[
            OpKind::BrightnessContrast,
            OpKind::AlphaAdjust,
            OpKind::Invert(4),
            OpKind::Gamma,
            OpKind::Cineon(1),
        ],
        &[OpKind::BlackWhite, OpKind::Invert(2)],
    ];
    for sig in signatures {
        let compiled = compile_fused(sig);
        let kernels = kerf_gpu::written_for_opencl(&compiled.wgsl).unwrap_or_else(|why| {
            panic!(
                "fused {sig:?} failed OpenCL translation: {why}\n{}",
                compiled.wgsl
            )
        });
        assert_eq!(kernels, 1, "expected 1 fused kernel for {sig:?}");
    }
}

#[test]
fn fused_pointwise_chains_match_cpu_on_gpu() {
    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };
    let (w, h) = (96usize, 54usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let chains: Vec<Vec<EffectInstance>> = vec![
        vec![
            effect(
                "brightness_contrast",
                &[("brightness", fl(15.0)), ("contrast", fl(20.0))],
            ),
            effect("gamma_correction", &[("gamma", fl(12.0))]),
            effect(
                "levels",
                &[
                    ("in_black", fl(12.0)),
                    ("in_white", fl(240.0)),
                    ("out_black", fl(6.0)),
                    ("out_white", fl(248.0)),
                    ("gamma", fl(110.0)),
                ],
            ),
            effect(
                "color_balance",
                &[
                    ("shadow_r", fl(15.0)),
                    ("mid_g", fl(-10.0)),
                    ("hi_b", fl(20.0)),
                    ("preserve", ParamValue::Bool(true)),
                ],
            ),
            effect(
                "asc_cdl",
                &[
                    ("r_slope", fl(1.05)),
                    ("g_offset", fl(0.02)),
                    ("b_power", fl(0.95)),
                    ("saturation", fl(1.15)),
                ],
            ),
        ],
        vec![
            effect(
                "tint",
                &[
                    ("black", col(0.05, 0.02, 0.1)),
                    ("white", col(0.98, 0.94, 0.85)),
                    ("amount", fl(35.0)),
                ],
            ),
            effect(
                "channel_mix",
                &[("rr", fl(90.0)), ("rg", fl(15.0)), ("bb", fl(95.0))],
            ),
            effect(
                "invert",
                &[("channel", ParamValue::Choice(1)), ("blend", fl(75.0))],
            ),
            effect("black_white", &[]),
        ],
        vec![
            effect(
                "brightness_contrast",
                &[("brightness", fl(10.0)), ("contrast", fl(15.0))],
            ),
            effect(
                "alpha_adjust",
                &[("opacity", fl(70.0)), ("invert", ParamValue::Bool(false))],
            ),
            effect("gamma_correction", &[("gamma", fl(8.5))]),
        ],
    ];
    for (idx, chain) in chains.iter().enumerate() {
        let cx = cx(Tick::ZERO, 1.0);
        let ops: Vec<FxOp> = chain
            .iter()
            .map(|e| FxOp::eval(e, &cx, w, h).expect("a GPU op"))
            .collect();
        let mut cpu = image.clone();
        for op in &ops {
            op.apply(&mut cpu);
        }
        let gpu_px = on_gpu(gpu, &image, &ops);
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        println!("fused chain {idx}: worst {worst:.2e}, flips {flips:.4}");
        assert!(
            worst <= EXACT * 6.0 && flips <= FLIPS,
            "fused chain {idx}: worst {worst:.2e}, flips {flips:.4}"
        );
    }
}

#[test]
fn spatial_fused_chains_translate_to_opencl_and_match_cpu_on_gpu() {
    use kerf_kernel::fusion::OpKind;
    use kerf_kernel::spatial::{compile_spatial, SpatialEntry, SpatialSignature};

    for entry in [
        SpatialEntry::Pullback,
        SpatialEntry::BoxStencil {
            vertical: false,
            repeat: true,
        },
        SpatialEntry::BoxStencil {
            vertical: true,
            repeat: false,
        },
        SpatialEntry::Crop,
    ] {
        for tail in [
            vec![OpKind::BrightnessContrast, OpKind::AscCdl, OpKind::Gamma],
            vec![OpKind::Levels, OpKind::AlphaAdjust, OpKind::Invert(4)],
        ] {
            let sig = SpatialSignature { entry, tail };
            let compiled = compile_spatial(&sig);
            let kernels = kerf_gpu::written_for_opencl(&compiled.wgsl).unwrap_or_else(|why| {
                panic!(
                    "spatial fused {sig:?} failed OpenCL translation: {why}\n{}",
                    compiled.wgsl
                )
            });
            assert_eq!(kernels, 1, "expected 1 spatial fused kernel for {sig:?}");
        }
    }

    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };
    let (w, h) = (96usize, 54usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let chains: Vec<(&str, Vec<EffectInstance>)> = vec![
        (
            "resample (crop zoom) + grade",
            vec![
                effect(
                    "crop",
                    &[
                        ("left", fl(15.0)),
                        ("right", fl(10.0)),
                        ("top", fl(12.0)),
                        ("bottom", fl(8.0)),
                        ("zoom", ParamValue::Bool(true)),
                    ],
                ),
                effect(
                    "brightness_contrast",
                    &[("brightness", fl(12.0)), ("contrast", fl(18.0))],
                ),
                effect(
                    "asc_cdl",
                    &[
                        ("r_slope", fl(1.12)),
                        ("g_offset", fl(-0.02)),
                        ("b_power", fl(0.92)),
                        ("saturation", fl(1.15)),
                    ],
                ),
                effect("gamma_correction", &[("gamma", fl(11.0))]),
            ],
        ),
        (
            "crop + levels + color_balance",
            vec![
                effect(
                    "crop",
                    &[
                        ("left", fl(12.0)),
                        ("right", fl(10.0)),
                        ("top", fl(8.0)),
                        ("bottom", fl(14.0)),
                        ("feather", fl(6.0)),
                    ],
                ),
                effect(
                    "levels",
                    &[
                        ("in_black", fl(10.0)),
                        ("in_white", fl(245.0)),
                        ("gamma", fl(105.0)),
                    ],
                ),
                effect(
                    "color_balance",
                    &[
                        ("shadow_r", fl(12.0)),
                        ("mid_g", fl(-8.0)),
                        ("hi_b", fl(14.0)),
                        ("preserve", ParamValue::Bool(true)),
                    ],
                ),
            ],
        ),
        (
            "gaussian + cdl + tint",
            vec![
                effect(
                    "gaussian_blur",
                    &[
                        ("blurriness", fl(4.0)),
                        ("repeat_edge", ParamValue::Bool(true)),
                    ],
                ),
                effect(
                    "brightness_contrast",
                    &[("brightness", fl(8.0)), ("contrast", fl(14.0))],
                ),
                effect(
                    "asc_cdl",
                    &[
                        ("r_slope", fl(1.08)),
                        ("b_slope", fl(0.92)),
                        ("saturation", fl(1.2)),
                    ],
                ),
                effect(
                    "tint",
                    &[
                        ("black", col(0.04, 0.02, 0.08)),
                        ("white", col(0.96, 0.92, 0.84)),
                        ("amount", fl(25.0)),
                    ],
                ),
            ],
        ),
        (
            "resample (crop zoom) + alpha_adjust",
            vec![
                effect(
                    "crop",
                    &[
                        ("left", fl(10.0)),
                        ("right", fl(10.0)),
                        ("zoom", ParamValue::Bool(true)),
                    ],
                ),
                effect(
                    "alpha_adjust",
                    &[("opacity", fl(75.0)), ("invert", ParamValue::Bool(true))],
                ),
            ],
        ),
        (
            "lumetri look+wheels + crop commutation + cdl + vignette",
            vec![
                effect(
                    "lumetri",
                    &[
                        ("contrast", fl(25.0)),
                        ("saturation", fl(120.0)),
                        ("faded_film", fl(15.0)),
                        ("look", ch(1)),
                        ("look_intensity", fl(65.0)),
                        ("vignette_amount", fl(-1.5)),
                    ],
                ),
                effect(
                    "crop",
                    &[
                        ("left", fl(10.0)),
                        ("right", fl(10.0)),
                        ("top", fl(8.0)),
                        ("bottom", fl(8.0)),
                        ("feather", fl(5.0)),
                    ],
                ),
                effect(
                    "asc_cdl",
                    &[
                        ("r_slope", fl(1.1)),
                        ("b_slope", fl(0.92)),
                        ("saturation", fl(1.12)),
                    ],
                ),
                effect("vignette", &[("amount", fl(35.0)), ("midpoint", fl(45.0))]),
            ],
        ),
    ];

    for (name, chain) in chains {
        let cx = cx(Tick::ZERO, 1.0);
        let ops: Vec<FxOp> = chain
            .iter()
            .map(|e| FxOp::eval(e, &cx, w, h).expect("a GPU op"))
            .collect();
        let mut cpu = image.clone();
        for op in &ops {
            op.apply(&mut cpu);
        }
        let gpu_px = on_gpu(gpu, &image, &ops);
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        println!("spatial fused `{name}`: worst {worst:.2e}, flips {flips:.4}");
        assert!(
            worst <= EXACT * 6.0 && flips <= FLIPS,
            "spatial fused `{name}`: worst {worst:.2e}, flips {flips:.4}"
        );
    }

    // Also test a rotated & scaled affine UV pullback (`FxOp::Resample`) fused with CDL + Gamma.
    let rot_inv = kerf_geom::Affine::translate(w as f64 * 0.5, h as f64 * 0.5)
        .then_apply(&kerf_geom::Affine::rotate_deg(12.0))
        .then_apply(&kerf_geom::Affine::scale(0.88, 0.92))
        .then_apply(&kerf_geom::Affine::translate(
            -(w as f64) * 0.5,
            -(h as f64) * 0.5,
        ));
    let rot_ops = vec![
        FxOp::Resample(crate::video::gpufx::Resample {
            inv: Some(rot_inv),
            rect: [4, (w - 4) as u32, 3, (h - 3) as u32],
            opacity: 0.85,
            ewa: false,
        }),
        FxOp::AscCdl {
            slope: [1.14, 0.96, 0.88],
            offset: [0.02, -0.01, 0.01],
            power: [0.95, 1.02, 1.08],
            sat: 1.18,
        },
        FxOp::Gamma { g: 1.1 },
    ];
    let mut cpu = image.clone();
    for op in &rot_ops {
        op.apply(&mut cpu);
    }
    let gpu_px = on_gpu(gpu, &image, &rot_ops);
    let (worst, flips) = compare(&cpu.px, &gpu_px);
    println!("spatial fused `rotated pullback + cdl + gamma`: worst {worst:.2e}, flips {flips:.4}");
    assert!(
        worst <= EXACT * 6.0 && flips <= FLIPS,
        "rotated pullback + cdl + gamma: worst {worst:.2e}, flips {flips:.4}"
    );
}

/// Strip-parallel transposed O(1) box blur across non-square multi-strip dimensions matches CPU
/// `FxOp::apply` for horizontal-only, vertical-only, mixed-radius 2D, radius > dimension, and
/// large-radius Unsharp Mask (where `original` stays untransposed).
#[test]
fn strip_parallel_box_blur_matches_cpu_across_strips() {
    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };
    let (w, h) = (257usize, 149usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let cases: &[(&str, FxOp)] = &[
        (
            "horizontal-only repeat=false",
            FxOp::Gaussian {
                rx: vec![12, 12, 3],
                ry: vec![],
                repeat: false,
            },
        ),
        (
            "horizontal-only repeat=true",
            FxOp::Gaussian {
                rx: vec![19, 19, 18],
                ry: vec![],
                repeat: true,
            },
        ),
        (
            "vertical-only repeat=false",
            FxOp::Gaussian {
                rx: vec![],
                ry: vec![17, 17, 16],
                repeat: false,
            },
        ),
        (
            "2d large radius > height repeat=true",
            FxOp::Gaussian {
                rx: vec![45, 45, 44],
                ry: vec![180],
                repeat: true,
            },
        ),
        (
            "2d large radius > height repeat=false",
            FxOp::Gaussian {
                rx: vec![31, 31],
                ry: vec![160],
                repeat: false,
            },
        ),
        (
            "unsharp large radius",
            FxOp::Unsharp {
                rx: vec![14, 14, 13],
                ry: vec![11, 11, 10],
                amount: 1.5,
                threshold: 0.02,
            },
        ),
    ];
    for (name, op) in cases {
        let mut cpu = image.clone();
        op.apply(&mut cpu);
        let gpu_px = on_gpu(gpu, &image, std::slice::from_ref(op));
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        assert!(
            worst <= EXACT && flips == 0.0,
            "{name}: worst {worst:.2e}, flips {flips:.4}"
        );
    }
}

#[test]
fn egraph_wave2_opencl_lowering_gpu_parity_and_lru_cache() {
    use kerf_kernel::egraph::{
        eval_pipeline_cpu, optimize_pipeline, ColorMatrix4, EGraphLimits, Homography3,
        PipelineStage, ToneLut1D,
    };
    use kerf_kernel::fusion::{compile_fused, OpKind, PixelOp};
    use kerf_kernel::spatial::{compile_spatial, SpatialEntry, SpatialOp, SpatialSignature};
    use std::sync::Arc;

    // 1. Register every new Wave 2 WGSL shape (ColorMatrix, ToneLut1D, Homography) in OpenCL lowering.
    let fused_cases: &[&[OpKind]] = &[
        &[
            OpKind::ColorMatrix {
                linear: true,
                clamp_out: false,
            },
            OpKind::ToneLut1D { row: 0 },
        ],
        &[
            OpKind::ColorMatrix {
                linear: false,
                clamp_out: true,
            },
            OpKind::ToneLut1D { row: 0 },
            OpKind::ColorBalance,
            OpKind::ToneLut1D { row: 1 },
        ],
    ];
    for kinds in fused_cases {
        let compiled = compile_fused(kinds);
        let n = kerf_gpu::written_for_opencl(&compiled.wgsl)
            .unwrap_or_else(|why| panic!("Wave 2 fused {kinds:?} failed OpenCL lowering: {why}"));
        assert_eq!(n, 1);
    }
    let hom_sig = SpatialSignature {
        entry: SpatialEntry::Homography,
        tail: vec![
            OpKind::ColorMatrix {
                linear: true,
                clamp_out: false,
            },
            OpKind::ToneLut1D { row: 0 },
        ],
    };
    let hom_shader = compile_spatial(&hom_sig);
    let n = kerf_gpu::written_for_opencl(&hom_shader.wgsl)
        .unwrap_or_else(|why| panic!("Wave 2 Homography shader failed OpenCL lowering: {why}"));
    assert_eq!(n, 1);

    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping");
        return;
    };

    // 2. Real GPU parity (AMD MI250 OpenCL & llvmpipe software) for fiber-bundle E-Graph folding:
    //    (a) `[LinearGain, Homography1, LinearGain2, Homography2, Gamma, Levels, Curves, AscCdl(sat=1)]`
    let (w, h) = (96usize, 54usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let src_px: Vec<[f32; 4]> = image.px.as_chunks::<4>().0.to_vec();

    let curve_lut = Arc::new(ToneLut1D::from_fn(|x, ch| {
        let s = x * x * (3.0 - 2.0 * x);
        let k = [0.25f32, 0.15, 0.35][ch];
        (x + (s - x) * k).clamp(0.0, 1.0)
    }));
    let h1 = Homography3::from_affine([1.0, 0.0, 0.0, 1.0, 2.0, -1.0]);
    let h2 = Homography3 {
        m: [
            [0.88, 0.015, 5.0],
            [-0.015, 0.88, 4.0],
            [0.0004, -0.0002, 1.0],
        ],
    };
    let stages = vec![
        PipelineStage::Pixel(PixelOp::ColorMatrix {
            linear: true,
            m: ColorMatrix4::diag(1.12, 0.94, 1.06).m,
            clamp_out: false,
        }),
        PipelineStage::Spatial(SpatialOp::Homography {
            h: h1,
            rect: [0, w as u32, 0, h as u32],
            opacity: 0.95,
            valid: true,
            full_rect: true,
        }),
        PipelineStage::Pixel(PixelOp::ColorMatrix {
            linear: true,
            m: ColorMatrix4::diag(0.95, 1.05, 0.92).m,
            clamp_out: false,
        }),
        PipelineStage::Spatial(SpatialOp::Homography {
            h: h2,
            rect: [0, w as u32, 0, h as u32],
            opacity: 0.9,
            valid: true,
            full_rect: true,
        }),
        PipelineStage::Pixel(PixelOp::Gamma { g: 1.14 }),
        PipelineStage::Pixel(PixelOp::Levels {
            ib: 0.03,
            iw: 0.97,
            ob: 0.02,
            ow: 0.98,
            g: 1.06,
        }),
        PipelineStage::Pixel(PixelOp::ToneLut1D { lut: curve_lut }),
        PipelineStage::Pixel(PixelOp::AscCdl {
            slope: [1.04, 0.98, 0.96],
            offset: [0.01, 0.0, -0.01],
            power: [0.97, 1.03, 1.08],
            sat: 1.0,
        }),
    ];
    let (opt, stats) = optimize_pipeline(&stages, EGraphLimits::default());
    assert_eq!(
        opt.len(),
        3,
        "expected 8-stage pipeline to collapse to [Homography, ColorMatrix, ToneLut1D], got {opt:?}"
    );
    assert!(stats.homographies_folded >= 1 && stats.matrices_folded >= 1 && stats.luts_folded >= 3);

    // Note: h1 is an exact integer shift, so H1 o H2 has zero double-blur difference vs sequential!
    let cpu_ref: Vec<f32> = eval_pipeline_cpu(&src_px, w, h, &stages)
        .into_iter()
        .flatten()
        .collect();
    let mut frame = gpu.frame();
    let pic = frame.image(&image);
    let out = run_pipeline(&mut frame, pic, &stages).expect("run_pipeline builds");
    let gpu_px = frame.read_floats(&out).expect("read back");
    let (worst, flips) = compare(&cpu_ref, &gpu_px);
    println!("wave2 egraph pipeline (8->3->1 dispatch): worst {worst:.2e}, flips {flips:.4}");
    assert!(
        worst <= 1.0 / 255.0 && flips == 0.0,
        "Wave 2 GPU pipeline exceeded 1/255 invariant: worst {worst:.2e}, flips {flips:.4}"
    );

    // 3. Test `KeptColor::Curves` -> `ToneLut1D` parity against CPU `KeptColor::Curves` shader.
    let curves_table = crate::video::vfx::gpu::curves_table(&[
        Some(kerf_raster_fx::Curve::parse("0,0 0.5,0.62 1,1").unwrap()),
        Some(kerf_raster_fx::Curve::parse("0,0.05 1,0.95").unwrap()),
        None,
        Some(kerf_raster_fx::Curve::parse("0,0 0.5,0.42 1,1").unwrap()),
        None,
    ])
    .expect("curves table");
    let lut = crate::video::vfx::gpu::curves_as_tone_lut(0b1011, &curves_table)
        .expect("RGB-only curves converts to ToneLut1D");
    assert!(
        crate::video::vfx::gpu::curves_as_tone_lut(0b10001, &curves_table).is_none(),
        "alpha curve must not convert to RGB-only ToneLut1D"
    );
    let kept_kernel =
        crate::video::vfx::gpu::Kernel::Kept(Box::new(crate::video::vfx::gpu::KeptColor::Curves {
            curved: 0b1011,
            table: curves_table,
        }));
    let mut frame_ref = gpu.frame();
    let p_ref = frame_ref.image(&image);
    let out_ref = kept_kernel
        .run(&mut frame_ref, p_ref)
        .expect("curves kernel");
    let ref_px = frame_ref.read_floats(&out_ref).expect("read back");

    let mut frame_lut = gpu.frame();
    let p_lut = frame_lut.image(&image);
    let out_lut = run_fused(&mut frame_lut, p_lut, &[PixelOp::ToneLut1D { lut }]).expect("lut");
    let lut_px = frame_lut.read_floats(&out_lut).expect("read back");
    let (c_worst, c_flips) = compare(&ref_px, &lut_px);
    assert!(
        c_worst <= 1e-4 && c_flips == 0.0,
        "curves_as_tone_lut drifted from KeptColor::Curves: worst {c_worst:.2e}, flips {c_flips:.4}"
    );

    // 4. Bounded LRU eviction on pipeline cache (`LruPipelines`).
    let stage_ref = stage(gpu).expect("stage builds");
    let dummy_pipe = stage_ref
        .fused_pipeline(gpu, &[OpKind::BlackWhite])
        .expect("pipeline builds");
    let mut lru: LruPipelines<u32> = LruPipelines::new(3);
    lru.insert(1, Arc::clone(&dummy_pipe));
    lru.insert(2, Arc::clone(&dummy_pipe));
    lru.insert(3, Arc::clone(&dummy_pipe));
    assert!(lru.get(&1).is_some()); // touch 1 so 2 becomes least recently used
    lru.insert(4, Arc::clone(&dummy_pipe));
    assert_eq!(lru.len(), 3);
    assert!(
        lru.get(&1).is_some(),
        "recently touched entry 1 must remain"
    );
    assert!(
        lru.get(&2).is_none(),
        "least-recently-used entry 2 must be evicted"
    );
    assert!(lru.get(&3).is_some() && lru.get(&4).is_some());
}

#[test]
fn wave4_fused_homography_ewa_and_vfx_ewa_match_cpu_and_opencl_lower() {
    use kerf_kernel::egraph::Homography3;
    use kerf_kernel::fusion::{OpKind, PixelOp};
    use kerf_kernel::spatial::{
        compile_spatial, eval_spatial_fused, SpatialEntry, SpatialOp, SpatialSignature,
    };

    // 1. OpenCL lowering for fused `HomographyEwa + Gamma` WGSL shader.
    let ewa_wgsl = compile_spatial(&SpatialSignature {
        entry: SpatialEntry::HomographyEwa,
        tail: vec![OpKind::Gamma],
    })
    .wgsl;
    let lowered = kerf_gpu::written_for_opencl(&ewa_wgsl)
        .unwrap_or_else(|why| panic!("HomographyEwa OpenCL lowering failed: {why}"));
    assert!(lowered > 0);

    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping wave4_fused_homography_ewa GPU execution");
        return;
    };

    let (w, h) = (96usize, 64usize);
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let src_px: Vec<[f32; 4]> = image.px.as_chunks::<4>().0.to_vec();

    // 2. Fused anisotropic projective `HomographyEwa` + `Gamma` matches CPU `eval_spatial_fused`.
    let hom = Homography3 {
        m: [[2.4, 0.35, 3.0], [-0.25, 1.35, 2.0], [0.002, 0.001, 1.0]],
    };
    let spatial = SpatialOp::HomographyEwa {
        h: hom,
        rect: [0, w as u32, 0, h as u32],
        opacity: 0.92,
        valid: true,
        full_rect: true,
    };
    let tail = [PixelOp::Gamma { g: 1.12 }];
    let cpu_ref: Vec<f32> = eval_spatial_fused(&src_px, w, h, &spatial, &tail)
        .into_iter()
        .flatten()
        .collect();
    let mut frame = gpu.frame();
    let pic = frame.image(&image);
    let out = run_spatial_fused(&mut frame, pic, spatial, &tail).expect("fused HomographyEwa");
    let gpu_px = frame.read_floats(&out).expect("read back");
    let (worst, flips) = compare(&cpu_ref, &gpu_px);
    assert!(
        worst <= 2e-4 && flips == 0.0,
        "fused HomographyEwa drifted from CPU: worst {worst:.2e}, flips {flips:.4}"
    );

    // 3. Standalone `vfx::gpu::apply_ewa_homography` matches `eval_spatial_fused` with empty tail.
    let cpu_raw: Vec<f32> = eval_spatial_fused(&src_px, w, h, &spatial, &[])
        .into_iter()
        .flatten()
        .collect();
    let mut frame2 = gpu.frame();
    let pic2 = frame2.image(&image);
    let out2 = crate::video::vfx::gpu::apply_ewa_homography(&mut frame2, pic2, hom.m, 0.92, false)
        .expect("vfx ewa_homography");
    let gpu_px2 = frame2.read_floats(&out2).expect("read back");
    let (worst2, flips2) = compare(&cpu_raw, &gpu_px2);
    assert!(
        worst2 <= 2e-4 && flips2 == 0.0,
        "vfx::gpu::apply_ewa_homography drifted from CPU: worst {worst2:.2e}, flips {flips2:.4}"
    );
}

#[test]
fn wave5_l1_camera_path_crop_invariant_cache_and_gpu_temporal_warp_match_cpu() {
    use crate::video::effects::FxCtx;
    use crate::video::project::{find_effect, EffectInstance, ParamValue, TrackMethod};
    use crate::video::tick::Tick;
    use crate::video::vfx::temporal::{
        auto_reframe_cache_key, auto_reframe_plan, clear_stabilizer_cache, l1_optimal_path_1d,
        solve_banded_spd_b3, stabilizer_analysis_key, stabilizer_corrections_key,
        warp_stabilizer_plan, L1PathWeights,
    };
    use crate::video::vfx::FxEnv;

    // 1. Exact O(T) banded heptadiagonal Cholesky solver residual check.
    let n = 64usize;
    let mut upper = vec![[0.0f64; 4]; n];
    for (i, row) in upper.iter_mut().enumerate() {
        row[0] = 12.0 + (i % 5) as f64;
        if i + 1 < n {
            row[1] = -2.5;
        }
        if i + 2 < n {
            row[2] = 0.75;
        }
        if i + 3 < n {
            row[3] = -0.2;
        }
    }
    let rhs_orig: Vec<f64> = (0..n).map(|i| ((i as f64) * 0.37).sin() * 5.0).collect();
    let mut x = rhs_orig.clone();
    solve_banded_spd_b3(&upper, &mut x);
    let mut max_res = 0.0f64;
    for i in 0..n {
        let mut ax = upper[i][0] * x[i];
        for d in 1..=3 {
            if i + d < n {
                ax += upper[i][d] * x[i + d];
            }
            if i >= d {
                ax += upper[i - d][d] * x[i - d];
            }
        }
        max_res = max_res.max((ax - rhs_orig[i]).abs());
    }
    assert!(
        max_res < 1e-11,
        "banded heptadiagonal Cholesky residual too large: {max_res:.3e}"
    );

    // 2. L1 optimal camera path: jitter suppression + exact hard crop-boundary invariant `|P_t - C_t| <= m_crop`.
    let t_len = 80usize;
    let raw_pan: Vec<f64> = (0..t_len)
        .map(|t| {
            let trend = if t < 25 {
                0.0
            } else if t < 55 {
                (t - 25) as f64 * 1.4
            } else {
                42.0
            };
            let jitter = ((t as f64 * 1.9).sin() * 4.5) + ((t as f64 * 3.1).cos() * 2.5);
            trend + jitter
        })
        .collect();
    let m_crop = 3.2f64;
    let bounds: Vec<(f64, f64)> = raw_pan.iter().map(|&c| (c - m_crop, c + m_crop)).collect();
    let solved = l1_optimal_path_1d(&raw_pan, Some(&bounds), L1PathWeights::default());
    for (t, (&p, &c)) in solved.iter().zip(&raw_pan).enumerate() {
        assert!(
            (p - c).abs() <= m_crop + 1e-12,
            "crop boundary violated at t={t}: |{p} - {c}| = {} > {m_crop}",
            (p - c).abs()
        );
    }
    let tv_d2 = |xs: &[f64]| -> f64 {
        xs.windows(3)
            .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
            .sum::<f64>()
    };
    assert!(
        tv_d2(&solved) < tv_d2(&raw_pan) * 0.45,
        "L1 path did not suppress camera acceleration jitter: solved={} raw={}",
        tv_d2(&solved),
        tv_d2(&raw_pan)
    );

    // 3. Deterministic cache keys distinguish clip ID, parameters, and analysis window.
    let k0 = stabilizer_analysis_key(10, TrackMethod::Position, false, 24.0, 48, (1920, 1080));
    assert_ne!(
        k0,
        stabilizer_analysis_key(11, TrackMethod::Position, false, 24.0, 48, (1920, 1080))
    );
    assert_ne!(
        k0,
        stabilizer_analysis_key(
            10,
            TrackMethod::PositionScaleRotation,
            false,
            24.0,
            48,
            (1920, 1080)
        )
    );
    assert_ne!(
        k0,
        stabilizer_analysis_key(10, TrackMethod::Position, true, 24.0, 48, (1920, 1080))
    );
    assert_ne!(
        k0,
        stabilizer_analysis_key(10, TrackMethod::Position, false, 30.0, 48, (1920, 1080))
    );
    assert_ne!(
        k0,
        stabilizer_analysis_key(10, TrackMethod::Position, false, 24.0, 60, (1920, 1080))
    );
    let ck0 = stabilizer_corrections_key(k0, 12.0, false, false, 2, 1.5);
    assert_ne!(
        ck0,
        stabilizer_corrections_key(k0, 18.0, false, false, 2, 1.5)
    );
    assert_ne!(
        ck0,
        stabilizer_corrections_key(k0, 12.0, true, false, 2, 1.5)
    );
    assert_ne!(
        ck0,
        stabilizer_corrections_key(k0, 12.0, false, false, 1, 1.5)
    );
    let rk0 = auto_reframe_cache_key(10, 1, 1, 1.0, 24.0, 48, ((1920, 1080), (1080, 1920)));
    assert_ne!(
        rk0,
        auto_reframe_cache_key(10, 2, 1, 1.0, 24.0, 48, ((1920, 1080), (1080, 1920)))
    );
    assert_ne!(
        rk0,
        auto_reframe_cache_key(10, 1, 0, 1.0, 24.0, 48, ((1920, 1080), (1080, 1920)))
    );

    // 4. Synthetic shaking clip: verify zero black borders under heavy shake + bit-identical
    //    random seek + GPU-vs-CPU parity across all framing modes and Auto Reframe.
    struct ShakeEnv {
        w: usize,
        h: usize,
        fps: f64,
        secs: f64,
        now: f64,
        key: u64,
        seq: (u32, u32),
    }
    impl ShakeEnv {
        fn render(&self, t: f64, scale: f32) -> Image {
            let w = ((self.w as f32 * scale).round() as usize).max(16);
            let h = ((self.h as f32 * scale).round() as usize).max(16);
            // Violent shake (±18 px on 160x120 exceeds 120% zoom crop if unconstrained!)
            let dx = (t * 29.0).sin() * 14.0 + (t * 53.0).cos() * 6.0;
            let dy = (t * 23.0).cos() * 11.0 + (t * 47.0).sin() * 5.0;
            let sx = self.w as f64 / w as f64;
            let sy = self.h as f64 / h as f64;
            let mut img = Image::new(w, h);
            for y in 0..h {
                for x in 0..w {
                    let u = x as f64 * sx + dx;
                    let v = y as f64 * sy + dy;
                    let r = 0.5 + 0.35 * (u * 0.14).sin() * (v * 0.11).cos();
                    let g = 0.45 + 0.35 * (u * 0.09 + v * 0.12).cos();
                    let b = 0.4 + 0.35 * ((u - v) * 0.08).sin();
                    let at = (y * w + x) * 4;
                    img.px[at..at + 4].copy_from_slice(&[r as f32, g as f32, b as f32, 1.0]);
                }
            }
            img
        }
    }
    impl FxEnv for ShakeEnv {
        fn frame(&self, dt: f64, _: &EffectInstance) -> Option<Image> {
            Some(self.render((self.now + dt).clamp(0.0, self.secs), 1.0))
        }
        fn source_frame(&self, dt: f64, scale: f32) -> Option<Image> {
            Some(self.render((self.now + dt).clamp(0.0, self.secs), scale))
        }
        fn track(&self, _: usize) -> Option<Image> {
            None
        }
        fn layer_to_output(&self) -> kerf_draw::Affine {
            kerf_draw::Affine::IDENTITY
        }
        fn clip_seconds(&self) -> f64 {
            self.secs
        }
        fn clip_offset(&self) -> f64 {
            self.now
        }
        fn frame_rate(&self) -> f64 {
            self.fps
        }
        fn media_timecode(&self) -> String {
            String::new()
        }
        fn file_name(&self) -> String {
            String::new()
        }
        fn sequence_name(&self) -> String {
            String::new()
        }
        fn sequence_size(&self) -> (u32, u32) {
            self.seq
        }
        fn source_size(&self) -> (u32, u32) {
            (self.w as u32, self.h as u32)
        }
        fn clip_key(&self) -> u64 {
            self.key
        }
    }

    let inst = |id: &str| find_effect(id).expect("def").instance();
    let set = |e: &mut EffectInstance, k: &str, v: ParamValue| {
        if let Some(p) = e.params.get_mut(k) {
            p.value = v;
        }
    };
    fn mk_cx<'a>(now: f64, env: &'a dyn FxEnv) -> FxCtx<'a> {
        FxCtx {
            t: Tick::ZERO,
            px_scale: 1.0,
            seconds: now,
            timecode: "01:00:00:00",
            clip_name: "clip",
            project: None,
            env: Some(env),
            frame_rate: 24.0,
            working: kerf_color::WorkingSpace::Rec709,
        }
    }
    let (w, h) = (160usize, 120usize);
    let mk_env = |now: f64| ShakeEnv {
        w,
        h,
        fps: 24.0,
        secs: 1.0,
        now,
        key: 0x0057_4156_4535_u64,
        seq: (90, 120),
    };

    let mut stab = inst("warp_stabilizer");
    set(&mut stab, "result", ParamValue::Choice(0)); // Smooth Motion
    set(&mut stab, "smoothness", ParamValue::Float(80.0));
    set(&mut stab, "framing", ParamValue::Choice(2)); // Auto-scale
    set(&mut stab, "max_scale", ParamValue::Float(120.0)); // tight 120% budget

    // Bit-identical random seek vs sequential seek after cache clear.
    clear_stabilizer_cache();
    let seq_order = [0usize, 5, 11, 17, 22];
    let seq_plans: Vec<_> = seq_order
        .iter()
        .map(|&f| {
            let now = f as f64 / 24.0;
            let env = mk_env(now);
            let cx = mk_cx(now, &env);
            warp_stabilizer_plan((w, h), &stab, &cx).expect("stab plan")
        })
        .collect();
    clear_stabilizer_cache();
    let scrambled = [22usize, 5, 0, 17, 11];
    for &f in &scrambled {
        let now = f as f64 / 24.0;
        let env = mk_env(now);
        let cx = mk_cx(now, &env);
        let got = warp_stabilizer_plan((w, h), &stab, &cx).expect("stab plan");
        let pos = seq_order.iter().position(|&x| x == f).unwrap();
        assert_eq!(got, seq_plans[pos], "random seek diverged at frame {f}");
    }

    // Zero black border pixels invariant on Auto-scale (framing == 2) even under heavy shake.
    for &f in &seq_order {
        let now = f as f64 / 24.0;
        let env = mk_env(now);
        let mut cpu = env.render(now, 1.0);
        let cx = mk_cx(now, &env);
        crate::video::effects::apply(&mut cpu, &stab, &cx);
        let min_alpha = cpu
            .px
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3])
            .fold(1.0f32, f32::min);
        assert!(
            min_alpha >= 0.999,
            "Auto-scale exposed border pixel at frame {f}: min_alpha={min_alpha}"
        );
    }

    // GPU vs CPU pixel parity for all 4 Warp Stabilizer framing modes and Auto Reframe.
    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping wave5 GPU execution");
        return;
    };
    let now = 9.0 / 24.0;
    let env = mk_env(now);
    let src = env.render(now, 1.0);
    let cx = mk_cx(now, &env);

    for framing in 0..=3u32 {
        let mut e = stab.clone();
        set(&mut e, "framing", ParamValue::Choice(framing));
        let mut cpu = src.clone();
        crate::video::effects::apply(&mut cpu, &e, &cx);
        let plan = warp_stabilizer_plan((w, h), &e, &cx).expect("plan");
        let mut frame = gpu.frame();
        let pic = frame.image(&src);
        let out = crate::video::vfx::gpu::apply_temporal_warp(&mut frame, pic, &plan)
            .expect("gpu temporal warp");
        let gpu_px = frame.read_floats(&out).expect("read back");
        let (worst, flips) = compare(&cpu.px, &gpu_px);
        assert!(
            worst <= 1e-3 && flips == 0.0,
            "warp_stabilizer framing={framing} GPU drifted from CPU: worst {worst:.2e}, flips {flips:.4}"
        );
    }

    let mut reframe = inst("auto_reframe");
    set(&mut reframe, "aspect", ParamValue::Choice(1)); // Vertical 9:16
    set(&mut reframe, "zoom", ParamValue::Float(115.0));
    let mut cpu_rf = src.clone();
    crate::video::effects::apply(&mut cpu_rf, &reframe, &cx);
    let rf_plan = auto_reframe_plan((w, h), &reframe, &cx, None).expect("reframe plan");
    let mut frame_rf = gpu.frame();
    let pic_rf = frame_rf.image(&src);
    let out_rf = crate::video::vfx::gpu::apply_temporal_warp(&mut frame_rf, pic_rf, &rf_plan)
        .expect("gpu auto_reframe");
    let gpu_rf = frame_rf.read_floats(&out_rf).expect("read back");
    let (worst_rf, flips_rf) = compare(&cpu_rf.px, &gpu_rf);
    assert!(
        worst_rf <= 1e-3 && flips_rf == 0.0,
        "auto_reframe GPU drifted from CPU: worst {worst_rf:.2e}, flips {flips_rf:.4}"
    );
    let min_alpha_rf = gpu_rf
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| p[3])
        .fold(1.0f32, f32::min);
    assert!(
        min_alpha_rf >= 0.999,
        "auto_reframe exposed border pixel: min_alpha={min_alpha_rf}"
    );
}

#[test]
fn color_basic_fuses_into_grade_chains_and_crop_minification_uses_gpu_ewa() {
    use crate::video::instance::GpuEffect;
    use kerf_draw::correct::Correction;
    use kerf_geom::Affine;

    // 1. `GpuEffect::Correct` exposes `PixelOp::ColorBasic`, so `color.basic` inside a grade
    //    chain fuses into a single GPU pass and matches CPU `Correction::apply` on GPU.
    let corr = Correction {
        exposure: 0.4,
        gain: 0.4_f32.exp2(),
        contrast: 1.18,
        brightness: -0.03,
        saturation: 0.75,
        gamma: 1.08,
        shadows: [0.1, -0.04, -0.06],
        highlights: 0.05,
        vibrance: 0.3,
    };
    let basic_op = GpuEffect::Correct(corr);
    let basic_pixel = basic_op
        .as_pixel_op()
        .expect("GpuEffect::Correct must fuse as PixelOp::ColorBasic");

    // 2. Minified `Resample { ewa: true }` lowers to `SpatialOp::HomographyEwa` and matches CPU.
    let (w, h) = (96usize, 64usize);
    let minify_op = FxOp::Resample(crate::video::gpufx::Resample {
        inv: Some(Affine::scale(3.2, 2.5)),
        rect: [0, w as u32, 0, h as u32],
        opacity: 1.0,
        ewa: true,
    });
    assert!(
        matches!(
            GpuEffect::Op(minify_op.clone()).as_spatial_op_sized((w as u32, h as u32)),
            Some(kerf_kernel::spatial::SpatialOp::HomographyEwa { .. })
        ),
        "minified Resample must lower to HomographyEwa"
    );

    let Some(gpu) = kerf_gpu::shared() else {
        eprintln!("no GPU; skipping GPU parity check");
        return;
    };
    let image = Image {
        w,
        h,
        px: picture(w as u32, h as u32),
    };
    let mut cpu_basic = image.clone();
    cpu_basic.map_encoded(|rgb| corr.apply(rgb));
    let cx0 = cx(Tick::ZERO, 1.0);
    let bc = FxOp::eval(
        &effect(
            "brightness_contrast",
            &[("brightness", fl(10.0)), ("contrast", fl(15.0))],
        ),
        &cx0,
        w,
        h,
    )
    .expect("bc");
    bc.apply(&mut cpu_basic);
    let bc_pixel = GpuEffect::Op(bc).as_pixel_op().expect("bc pixel op");
    let mut frame = gpu.frame();
    let pic = frame.image(&image);
    let out = super::run_fused(&mut frame, pic, &[basic_pixel, bc_pixel]).expect("fused run");
    let gpu_px = frame.read_floats(&out).expect("read back");
    let (worst, flips) = compare(&cpu_basic.px, &gpu_px);
    assert!(
        worst <= EXACT * 4.0 && flips <= FLIPS,
        "ColorBasic fused chain drifted from CPU: worst={worst:.2e}, flips={flips:.4}"
    );

    let mut cpu_ewa = image.clone();
    minify_op.apply(&mut cpu_ewa);
    let gpu_ewa = on_gpu(gpu, &image, &[minify_op]);
    let (worst_e, flips_e) = compare(&cpu_ewa.px, &gpu_ewa);
    assert!(
        worst_e <= 1e-3 && flips_e == 0.0,
        "Resample EWA GPU drifted from CPU: worst={worst_e:.2e}, flips={flips_e:.4}"
    );
}
