use kerf_kernel::program::{
    CompiledProgram, DualSeed, EvalContext, ImageView, InputMask, ProgramUniforms, StageParams,
};
use kerf_kernel::stdlib;

fn synthetic_plane(w: usize, h: usize, f: impl Fn(f32, f32) -> [f32; 4]) -> Vec<f32> {
    let mut out = vec![0.0f32; w * h * 4];
    for y in 0..h {
        let v = (y as f32 + 0.5) / h as f32;
        for x in 0..w {
            let u = (x as f32 + 0.5) / w as f32;
            let px = f(u, v);
            let base = (y * w + x) * 4;
            out[base..base + 4].copy_from_slice(&px);
        }
    }
    out
}

#[test]
fn all_stdlib_kernels_compile_emit_wgsl_and_evaluate_finitely() {
    let (w, h) = (16, 12);
    let color = synthetic_plane(w, h, |u, v| [u, v, 0.5 * (u + v), 1.0]);
    let aux = synthetic_plane(w, h, |u, v| [1.0 - u, 0.3, v, 1.0]);
    let depth = synthetic_plane(w, h, |u, v| {
        let z = 0.2 + 0.6 * u * v;
        [z, z, z, 1.0]
    });
    let normal = synthetic_plane(w, h, |u, v| {
        let nx = (u - 0.5) * 0.6;
        let ny = (v - 0.5) * 0.6;
        let nz = (1.0 - nx * nx - ny * ny).max(0.0).sqrt();
        [nx * 0.5 + 0.5, ny * 0.5 + 0.5, nz * 0.5 + 0.5, 1.0]
    });
    let velocity = synthetic_plane(w, h, |u, _| [0.5 + 0.1 * u, 0.52, 1.0, 1.0]);

    for k in stdlib::ALL {
        let compiled = CompiledProgram::compile(k.code)
            .unwrap_or_else(|e| panic!("stdlib kernel `{}` failed to compile: {e}", k.id));
        let shader = compiled.emit_wgsl();
        assert!(
            shader.wgsl.contains("fn fused("),
            "stdlib `{}` missing fused entry point",
            k.id
        );
        if compiled.inputs().needs_aov_layout() {
            assert!(
                shader.wgsl.contains("@binding(4) var aov_depth"),
                "AOV kernel `{}` must declare AOV bindings",
                k.id
            );
        }

        let stage = StageParams {
            p: k.defaults,
            c0: [0.9, 0.7, 0.5, 1.0],
            c1: [0.1, 0.15, 0.25, 1.0],
        };
        let uniforms = ProgramUniforms {
            time: 1.25,
            progress: 0.45,
            onset: 0.3,
            mix: 1.0,
            audio: [0.4, 0.6, 0.3, 0.2],
            stages: vec![stage],
        };
        let ctx = EvalContext {
            color: ImageView::new(&color, w, h),
            aux: Some(ImageView::new(&aux, w, h)),
            depth: Some(ImageView::new(&depth, w, h)),
            normal: Some(ImageView::new(&normal, w, h)),
            velocity: Some(ImageView::new(&velocity, w, h)),
            ids: Some(ImageView::new(&color, w, h)),
            uniforms: &uniforms,
        };
        let img = compiled.eval_image(&ctx);
        assert_eq!(img.len(), w * h * 4);
        assert!(
            img.iter().all(|v| v.is_finite()),
            "stdlib `{}` produced non-finite pixel",
            k.id
        );
    }
}

#[test]
fn operator_monoid_fusion_matches_sequential_and_cancels_color_gauge() {
    let (w, h) = (12, 8);
    let src = synthetic_plane(w, h, |u, v| [0.1 + 0.7 * u, 0.15 + 0.6 * v, 0.35, 1.0]);

    // Stage 0 outputs linear after an sRGB round-trip; Stage 1 immediately converts linear->sRGB,
    // tweaks contrast, and converts back to linear; Stage 2 applies vignette.
    // Composing all 3 stages into one SSA graph cancels the adjacent srgb_to_lin / lin_to_srgb
    // gauge boundary between stages 0 and 1!
    let s0 = r#"
        let s = lin_to_srgb(color.xyz);
        let lifted = clamp(s * (1.0 + p0) + vec3(0.02), vec3(0.0), vec3(1.0));
        vec4(srgb_to_lin(lifted), color.w)
    "#;
    let s1 = r#"
        let s = lin_to_srgb(color.xyz);
        let ctr = clamp((s - vec3(0.5)) * p0 + vec3(0.5), vec3(0.0), vec3(1.0));
        vec4(srgb_to_lin(ctr), color.w)
    "#;
    let s2 = stdlib::get("grade.vignette").unwrap().code;

    let p0 = StageParams {
        p: [0.12, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    };
    let p1 = StageParams {
        p: [1.18, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    };
    let p2 = StageParams {
        p: [0.6, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    };

    // Sequential 3-pass reference
    let c0 = CompiledProgram::compile(s0).unwrap();
    let c1 = CompiledProgram::compile(s1).unwrap();
    let c2 = CompiledProgram::compile(s2).unwrap();

    let u0 = ProgramUniforms::single(p0);
    let u1 = ProgramUniforms::single(p1);
    let u2 = ProgramUniforms::single(p2);

    let img0 = c0.eval_image(&EvalContext {
        color: ImageView::new(&src, w, h),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &u0,
    });
    let img1 = c1.eval_image(&EvalContext {
        color: ImageView::new(&img0, w, h),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &u1,
    });
    let seq_out = c2.eval_image(&EvalContext {
        color: ImageView::new(&img1, w, h),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &u2,
    });

    // Fused single-pass operator monoid
    let fused = CompiledProgram::compose(&[s0, s1, s2]).unwrap();
    assert_eq!(fused.stage_count(), 3);
    assert!(
        fused.stats().gauge_cancellations >= 3,
        "expected >=3 RGB cross-stage gauge cancellations, got {:?}",
        fused.stats()
    );

    let u_fused = ProgramUniforms {
        stages: vec![p0, p1, p2],
        ..ProgramUniforms::default()
    };
    let fused_out = fused.eval_image(&EvalContext {
        color: ImageView::new(&src, w, h),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &u_fused,
    });

    let max_diff = seq_out
        .iter()
        .zip(fused_out.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff < 1e-5,
        "fused operator monoid diverged from sequential passes: max_diff={max_diff}"
    );
}

#[test]
fn dual_ad_matches_finite_differences_across_spatial_aov_and_transition_kernels() {
    let (w, h) = (32, 24);
    // Smooth bilinear field so spatial derivatives match central finite differences accurately.
    let color = synthetic_plane(w, h, |u, v| {
        [
            0.2 + 0.5 * u + 0.1 * v,
            0.15 + 0.2 * u + 0.55 * v,
            0.3 + 0.3 * u * v,
            1.0,
        ]
    });
    let aux = synthetic_plane(w, h, |u, v| [0.8 - 0.4 * u, 0.2 + 0.4 * v, 0.5, 1.0]);
    let depth = synthetic_plane(w, h, |u, v| {
        let z = 0.25 + 0.5 * u + 0.1 * v;
        [z, z, z, 1.0]
    });

    // 1. Chromatic aberration (differentiates through bilinear `sample(color, uv + shift)`!)
    let chrom = CompiledProgram::compile(stdlib::get("optics.chromatic").unwrap().code).unwrap();
    assert!(chrom.inputs().contains(InputMask::SPATIAL));
    let eps = 1e-3f32;
    let base_stage = StageParams {
        p: [0.8, 1.3, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    };
    let u_base = ProgramUniforms::single(base_stage);
    let dual = chrom.eval_dual(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_base,
        },
        11,
        9,
        DualSeed::Param { stage: 0, index: 0 },
    );

    let mut plus = base_stage;
    plus.p[0] += eps;
    let mut minus = base_stage;
    minus.p[0] -= eps;
    let u_plus = ProgramUniforms::single(plus);
    let u_minus = ProgramUniforms::single(minus);
    let f_plus = chrom.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_plus,
        },
        11,
        9,
    );
    let f_minus = chrom.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_minus,
        },
        11,
        9,
    );
    for ch in 0..3 {
        let fd = (f_plus[ch] - f_minus[ch]) / (2.0 * eps);
        assert!(
            (dual[ch].deriv - fd).abs() < 2e-3,
            "chromatic AD mismatch on ch {ch}: dual={} fd={fd}",
            dual[ch].deriv
        );
    }

    // 2. Depth fog AOV kernel w.r.t. fog density `p0`
    let fog = CompiledProgram::compile(stdlib::get("optics.depth_fog").unwrap().code).unwrap();
    assert!(fog.inputs().contains(InputMask::DEPTH));
    let fog_stage = StageParams {
        p: [0.75, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        c0: [0.7, 0.8, 0.95, 1.0],
        ..StageParams::default()
    };
    let u_fog = ProgramUniforms::single(fog_stage);
    let fog_dual = fog.eval_dual(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: Some(ImageView::new(&depth, w, h)),
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_fog,
        },
        14,
        10,
        DualSeed::Param { stage: 0, index: 0 },
    );
    let mut fp = fog_stage;
    fp.p[0] += eps;
    let mut fm = fog_stage;
    fm.p[0] -= eps;
    let u_fp = ProgramUniforms::single(fp);
    let u_fm = ProgramUniforms::single(fm);
    let y_p = fog.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: Some(ImageView::new(&depth, w, h)),
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_fp,
        },
        14,
        10,
    );
    let y_m = fog.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: None,
            depth: Some(ImageView::new(&depth, w, h)),
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_fm,
        },
        14,
        10,
    );
    for ch in 0..3 {
        let fd = (y_p[ch] - y_m[ch]) / (2.0 * eps);
        assert!(
            (fog_dual[ch].deriv - fd).abs() < 1e-3,
            "depth_fog AD mismatch on ch {ch}: dual={} fd={fd}",
            fog_dual[ch].deriv
        );
    }

    // 3. Binary transition w.r.t. progress `u`
    let wave =
        CompiledProgram::compile(stdlib::get("transition.radial_wave").unwrap().code).unwrap();
    assert!(wave.inputs().contains(InputMask::AUX));
    let st = StageParams {
        p: [18.0, 0.8, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    };
    let u_mid = ProgramUniforms {
        progress: 0.42,
        stages: vec![st],
        ..ProgramUniforms::default()
    };
    let d_u = wave.eval_dual(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: Some(ImageView::new(&aux, w, h)),
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_mid,
        },
        18,
        11,
        DualSeed::Progress,
    );
    let u_up = ProgramUniforms {
        progress: 0.42 + eps,
        stages: vec![st],
        ..ProgramUniforms::default()
    };
    let u_dn = ProgramUniforms {
        progress: 0.42 - eps,
        stages: vec![st],
        ..ProgramUniforms::default()
    };
    let a_up = wave.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: Some(ImageView::new(&aux, w, h)),
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_up,
        },
        18,
        11,
    );
    let a_dn = wave.eval_pixel(
        &EvalContext {
            color: ImageView::new(&color, w, h),
            aux: Some(ImageView::new(&aux, w, h)),
            depth: None,
            normal: None,
            velocity: None,
            ids: None,
            uniforms: &u_dn,
        },
        18,
        11,
    );
    for ch in 0..3 {
        let fd = (a_up[ch] - a_dn[ch]) / (2.0 * eps);
        assert!(
            (d_u[ch].deriv - fd).abs() < 3e-3,
            "radial_wave progress AD mismatch on ch {ch}: dual={} fd={fd}",
            d_u[ch].deriv
        );
    }
}

#[test]
fn sandbox_limits_reject_unsafe_or_malformed_kernels() {
    // Excessive loop bound
    assert!(CompiledProgram::compile("for i in 0..100 (s = vec4(0.0)) { s + color }").is_err());
    // Nested loop explosion (> 256 total iterations)
    assert!(CompiledProgram::compile(
        "for i in 0..20 (a = vec4(0.0)) { for j in 0..20 (b = a) { b + color } }"
    )
    .is_err());
    // Wrong output arity (float instead of vec3/vec4)
    assert!(CompiledProgram::compile("luma(color.xyz)").is_err());
    // Unknown identifier
    assert!(CompiledProgram::compile("vec4(nope, 0.0, 0.0, 1.0)").is_err());
    // Spatial stage after stage 0 in fused chain
    let spatial = "sample(color, uv + vec2(0.01, 0.0))";
    assert!(CompiledProgram::compose(&["color", spatial]).is_err());
    // Empty loop range and accumulator shadowing loop variable
    assert!(CompiledProgram::compile("for i in 0..0 (s = color) { s }").is_err());
    assert!(CompiledProgram::compile("for i in 0..4 (i = color) { i }").is_err());
}

#[test]
fn parser_and_numeric_edge_cases() {
    // Parenthesized LHS expression inside `if` condition
    let p_if = CompiledProgram::compile(
        "if (uv.x + uv.y) < 1.0 { vec4(1.0, 0.0, 0.0, 1.0) } else { vec4(0.0, 1.0, 0.0, 1.0) }",
    )
    .expect("parenthesized LHS in if");
    let color = vec![0.0f32; 4 * 4 * 4];
    let uniforms = ProgramUniforms::default();
    let ctx = EvalContext {
        color: ImageView::new(&color, 4, 4),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &uniforms,
    };
    assert_eq!(p_if.eval_pixel(&ctx, 0, 0), [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(p_if.eval_pixel(&ctx, 3, 3), [0.0, 1.0, 0.0, 1.0]);

    // Constant-fold overflow / div-by-zero must never emit `inf` or `NaN` tokens in WGSL
    let p_edge = CompiledProgram::compile(
        "let a = 1.0 / 0.0; let b = min(exp(100.0), 1.0); vec4(a, b, mod(uv.x, 0.0), 1.0)",
    )
    .expect("compile edge arithmetic");
    let wgsl = p_edge.emit_wgsl().wgsl;
    assert!(
        !wgsl.contains("inf") && !wgsl.contains("NaN"),
        "invalid WGSL literal: {wgsl}"
    );

    // Black pixel `rgb_to_hsv` stays finite in both CPU and Forward-mode AD
    let p_hsv = CompiledProgram::compile("vec4(rgb_to_hsv(color.xyz), 1.0)").unwrap();
    let px = p_hsv.eval_pixel(&ctx, 1, 1);
    let dual = p_hsv.eval_dual(&ctx, 1, 1, DualSeed::ColorChannel(0));
    assert!(
        px.iter().all(|v| v.is_finite()),
        "non-finite rgb_to_hsv: {px:?}"
    );
    assert!(
        dual.iter()
            .all(|d| d.value.is_finite() && d.deriv.is_finite()),
        "non-finite rgb_to_hsv dual: {dual:?}"
    );
}

#[test]
fn hardened_semantics_nan_depth_nearest_ids_velocity_and_hdr_grain() {
    let base_img = vec![0.5f32; 4 * 4 * 4];
    let uniforms = ProgramUniforms::default();

    // 1. IEEE-754 runtime NaN comparisons (`NaN < x`, `NaN > x`, `NaN <= NaN`) must be false (`else`).
    let nan_img = [f32::NAN, 0.5, 0.5, 1.0];
    let ctx_nan = EvalContext {
        color: ImageView::new(&nan_img, 1, 1),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &uniforms,
    };
    let p_gt = CompiledProgram::compile(
        "if color.x > 0.0 { vec4(1.0, 0.0, 0.0, 1.0) } else { vec4(0.0, 1.0, 0.0, 1.0) }",
    )
    .expect("compile runtime NaN > 0");
    let p_lt = CompiledProgram::compile(
        "if color.x < 0.0 { vec4(1.0, 0.0, 0.0, 1.0) } else { vec4(0.0, 1.0, 0.0, 1.0) }",
    )
    .expect("compile runtime NaN < 0");
    let p_le_self = CompiledProgram::compile(
        "if color.x <= color.x { vec4(1.0, 0.0, 0.0, 1.0) } else { vec4(0.0, 1.0, 0.0, 1.0) }",
    )
    .expect("compile runtime NaN <= NaN");
    assert_eq!(p_gt.eval_pixel(&ctx_nan, 0, 0), [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(p_lt.eval_pixel(&ctx_nan, 0, 0), [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(p_le_self.eval_pixel(&ctx_nan, 0, 0), [0.0, 1.0, 0.0, 1.0]);

    // 1b. Distinct uniform slots (`p0` vs `p4`, `c0` vs `c1`) must never collide on fingerprint().
    let fp_p0 = CompiledProgram::compile("vec4(color.xyz * p0, color.w)")
        .unwrap()
        .fingerprint();
    let fp_p4 = CompiledProgram::compile("vec4(color.xyz * p4, color.w)")
        .unwrap()
        .fingerprint();
    let fp_c0 = CompiledProgram::compile("vec4(c0.xyz, color.w)")
        .unwrap()
        .fingerprint();
    let fp_c1 = CompiledProgram::compile("vec4(c1.xyz, color.w)")
        .unwrap()
        .fingerprint();
    assert_ne!(
        fp_p0, fp_p4,
        "p0 and p4 must produce distinct GPU cache fingerprints"
    );
    assert_ne!(
        fp_c0, fp_c1,
        "c0 and c1 must produce distinct GPU cache fingerprints"
    );

    // 2. Long left-associative chains must respect MAX_AST_DEPTH instead of recursing unboundedly.
    let chain = std::iter::repeat_n("p0", 128)
        .collect::<Vec<_>>()
        .join(" + ");
    let long_src = format!("vec4({chain}, 0.0, 0.0, 1.0)");
    assert!(
        CompiledProgram::compile(&long_src).is_err(),
        "128-term addition chain must exceed MAX_AST_DEPTH"
    );

    // 3. `ids(uv)` must use nearest-neighbor sampling (never blend two adjacent IDs).
    let mut ids_buf = vec![0.0f32; 4 * 2 * 4];
    for y in 0..2 {
        for x in 0..4 {
            let base = (y * 4 + x) * 4;
            let px = if x < 2 {
                [1.0, 0.0, 0.0, 1.0]
            } else {
                [0.0, 0.0, 1.0, 1.0]
            };
            ids_buf[base..base + 4].copy_from_slice(&px);
        }
    }
    let p_ids = CompiledProgram::compile("ids(vec2(0.49, 0.5))").unwrap();
    let ctx_ids = EvalContext {
        color: ImageView::new(&base_img, 4, 2),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: Some(ImageView::new(&ids_buf, 4, 2)),
        uniforms: &uniforms,
    };
    assert_eq!(p_ids.eval_pixel(&ctx_ids, 0, 0), [1.0, 0.0, 0.0, 1.0]);

    // 4. `optics.id_isolate` separates adjacent dark-ring sRGB ID colors (125/255 vs 135/255).
    let srgb_to_lin = |v: f32| -> f32 {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let target_lin = srgb_to_lin(125.0 / 255.0);
    let neighbor_lin = srgb_to_lin(135.0 / 255.0);
    let color_buf = [0.8, 0.2, 0.1, 1.0, 0.8, 0.2, 0.1, 1.0];
    let id_pair = [target_lin, 0.0, 0.0, 1.0, neighbor_lin, 0.0, 0.0, 1.0];
    let iso_k = stdlib::get("optics.id_isolate").unwrap();
    let p_iso = CompiledProgram::compile(iso_k.code).unwrap();
    let mut iso_stage = StageParams {
        p: iso_k.defaults,
        c0: [target_lin, 0.0, 0.0, 1.0],
        c1: [0.0, 0.0, 0.0, 1.0],
    };
    iso_stage.p[1] = 1.0; // full desat on background
    iso_stage.p[2] = 0.9; // strong dim on background
    let iso_u = ProgramUniforms::single(iso_stage);
    let ctx_iso = EvalContext {
        color: ImageView::new(&color_buf, 2, 1),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: Some(ImageView::new(&id_pair, 2, 1)),
        uniforms: &iso_u,
    };
    let hit = p_iso.eval_pixel(&ctx_iso, 0, 0);
    let miss = p_iso.eval_pixel(&ctx_iso, 1, 0);
    assert!(
        (hit[0] - 0.8).abs() < 1e-4,
        "target ID must stay full color: {hit:?}"
    );
    assert!(
        miss[0] < 0.15,
        "adjacent sRGB ID (135 vs 125) must be suppressed: {miss:?}"
    );

    // 5. `velocity(uv)` unpremultiplies by coverage so zero motion at cov=0.5 stays 0.0.
    let zero_vel_lin = srgb_to_lin(0.5);
    let cov = 0.5f32;
    let vel_buf = [zero_vel_lin * cov, zero_vel_lin * cov, cov, cov];
    let p_vel = CompiledProgram::compile("let v = velocity(uv); vec4(v.x, v.y, 0.0, 1.0)").unwrap();
    let ctx_vel = EvalContext {
        color: ImageView::new(&base_img[..4], 1, 1),
        aux: None,
        depth: None,
        normal: None,
        velocity: Some(ImageView::new(&vel_buf, 1, 1)),
        ids: None,
        uniforms: &uniforms,
    };
    let v_out = p_vel.eval_pixel(&ctx_vel, 0, 0);
    assert!(
        v_out[0].abs() < 1e-4 && v_out[1].abs() < 1e-4,
        "semi-covered zero velocity must decode to ~0, got {v_out:?}"
    );

    // 6. `grade.film_grain` changes every 60fps frame and preserves HDR > 1.0 & negative BT.2020.
    let grain_k = stdlib::get("grade.film_grain").unwrap();
    let p_grain = CompiledProgram::compile(grain_k.code).unwrap();
    let hdr_px = [2.4f32, -0.08, 0.5, 1.0];
    let mut g_u0 = ProgramUniforms::single(StageParams {
        p: [0.08, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0],
        ..StageParams::default()
    });
    g_u0.time = 0.0;
    let mut g_u1 = g_u0.clone();
    g_u1.time = 1.0 / 60.0;
    let ctx_g0 = EvalContext {
        color: ImageView::new(&hdr_px, 1, 1),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &g_u0,
    };
    let ctx_g1 = EvalContext {
        uniforms: &g_u1,
        ..ctx_g0
    };
    let out0 = p_grain.eval_pixel(&ctx_g0, 0, 0);
    let out1 = p_grain.eval_pixel(&ctx_g1, 0, 0);
    assert!(out0[0] > 2.0, "HDR headroom must be preserved: {out0:?}");
    assert!(
        out0[1] < -0.05,
        "negative BT.2020 channel must be preserved: {out0:?}"
    );
    assert!(
        (out0[2] - out1[2]).abs() > 1e-5,
        "60fps consecutive frames must produce distinct grain: {out0:?} vs {out1:?}"
    );

    // 7. `mix = 0.0` short-circuits in `eval_dual` (zero param derivative, unit color derivative).
    let p_gain = CompiledProgram::compile("vec4(color.xyz * p0, color.w)").unwrap();
    let mut u_zero_mix = ProgramUniforms::single(StageParams {
        p: [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        ..StageParams::default()
    });
    u_zero_mix.mix = 0.0;
    let ctx_zm = EvalContext {
        color: ImageView::new(&base_img, 4, 4),
        aux: None,
        depth: None,
        normal: None,
        velocity: None,
        ids: None,
        uniforms: &u_zero_mix,
    };
    let d_param = p_gain.eval_dual(&ctx_zm, 0, 0, DualSeed::Param { stage: 0, index: 0 });
    let d_col = p_gain.eval_dual(&ctx_zm, 0, 0, DualSeed::ColorChannel(0));
    assert_eq!(d_param[0].value, 0.5);
    assert_eq!(d_param[0].deriv, 0.0);
    assert_eq!(d_col[0].deriv, 1.0);
}
