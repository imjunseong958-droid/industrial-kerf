//! Tests for `kerf-kernel`'s SSA graph IR, color-gauge cancellation, forward-mode AD (`Dual`),
//! and multi-op pointwise fusion compiler.

use kerf_kernel::dual::{derivative, gradient, jacobian, Dual};
use kerf_kernel::fusion::{compile_fused, eval_fused, OpKind, PixelOp};
use kerf_kernel::ir::Graph;
use kerf_kernel::{
    cineon_offset, cineon_px, color_balance, photo_filter, unmult, wipe, Balance, Cineon, Num,
    PhotoFilter, Unmult, WipeEdge,
};

#[test]
fn ssa_graph_simplifies_algebra_and_cancels_color_gauge_round_trips() {
    let kinds = [
        OpKind::BrightnessContrast,
        OpKind::Gamma,
        OpKind::Levels,
        OpKind::AscCdl,
        OpKind::ColorBalance,
    ];
    let compiled = compile_fused(&kinds);
    // 5 sRGB-space ops have 4 adjacent boundaries × 3 channels = 12 redundant sRGB↔linear
    // conversions that MUST cancel in the SSA graph!
    assert!(
        compiled.stats.gauge_cancellations >= 12,
        "expected >= 12 color-gauge cancellations, got {:?}",
        compiled.stats
    );
    // Only the initial entry `lin_to_srgb` (3 channels) and final exit `srgb_to_lin` (3 channels)
    // should remain in the emitted WGSL body (excluding the helper function definitions).
    let fn_start = compiled
        .wgsl
        .find("fn fused(")
        .expect("fused entry point present");
    let body = &compiled.wgsl[fn_start..];
    assert_eq!(
        body.matches("lin_to_srgb(").count(),
        3,
        "expected exactly 3 lin_to_srgb calls in fused body:\n{body}"
    );
    assert_eq!(
        body.matches("srgb_to_lin(").count(),
        3,
        "expected exactly 3 srgb_to_lin calls in fused body:\n{body}"
    );
    assert!(
        compiled.stats.cse_hits > 0 && compiled.stats.algebraic_rewrites > 0,
        "expected CSE and algebraic rewrites, got {:?}",
        compiled.stats
    );

    // Dead-code elimination & algebraic identities on a direct graph.
    let (graph, roots) = Graph::trace(|| {
        let x = Graph::input("x");
        let _dead = (x + Num::lit(7.0)) * Num::lit(9.0);
        let redundant = ((x + Num::lit(0.0)) * Num::lit(1.0) - Num::lit(0.0)).pow(1.0);
        let zero = x - x;
        let round_trip = redundant
            .max(Num::lit(0.0))
            .srgb_to_linear()
            .linear_to_srgb();
        vec![round_trip + zero]
    });
    let (wgsl_body, exprs, stats) = graph.emit_wgsl_body(&roots, "");
    assert_eq!(stats.gauge_cancellations, 1);
    assert_eq!(
        stats.live_nodes, 1,
        "only max(x, 0.0) should stay live:\n{wgsl_body}"
    );
    assert!(
        wgsl_body.contains(&format!("let {}: f32 = max(x, 0.0);", exprs[0]))
            || wgsl_body.contains(&format!("let {}: f32 = max(0.0, x);", exprs[0])),
        "unexpected simplified WGSL:\n{wgsl_body}"
    );
}

#[test]
fn dual_ad_matches_central_finite_differences_across_kernels() {
    let eps = 1e-3f32;
    let check_scalar = |name: &str, f: &dyn Fn(Dual) -> Dual, g: &dyn Fn(f32) -> f32, x: f32| {
        let (val, deriv) = derivative(f, x);
        let fd = (g(x + eps) - g(x - eps)) / (2.0 * eps);
        assert!(
            (val - g(x)).abs() < 1e-5,
            "{name} value mismatch: {val} vs {}",
            g(x)
        );
        assert!(
            (deriv - fd).abs() < 2e-2 * (1.0 + fd.abs()),
            "{name} derivative mismatch at {x}: dual={deriv} fd={fd}"
        );
    };

    // Core transcendental & transfer ops.
    check_scalar(
        "srgb_to_linear",
        &|x: Dual| x.srgb_to_linear(),
        &|x: f32| x.srgb_to_linear(),
        0.37,
    );
    check_scalar(
        "linear_to_srgb",
        &|x: Dual| x.linear_to_srgb(),
        &|x: f32| x.linear_to_srgb(),
        0.21,
    );
    check_scalar(
        "powf_exp_log10_hypot",
        &|x: Dual| (x.powf(x + Dual::lit(0.5)) + x.exp().log10()).hypot(x.sqrt()),
        &|x: f32| (x.powf(x + 0.5) + x.exp().log10()).hypot(x.sqrt()),
        0.85,
    );

    // Gradient of color_balance w.r.t. RGB pixel channels.
    let balance_f = Balance {
        shadows: [0.08, -0.04, 0.05],
        middles: [-0.03, 0.06, -0.02],
        highlights: [0.04, 0.02, -0.07],
        keep: 1.0,
    };
    let balance_d = Balance {
        shadows: balance_f.shadows.map(Dual::constant),
        middles: balance_f.middles.map(Dual::constant),
        highlights: balance_f.highlights.map(Dual::constant),
        keep: Dual::constant(1.0),
    };
    let at = [0.28f32, 0.42, 0.19];
    let (vals, jac) = jacobian(
        |[r, g, b]| {
            let out = color_balance([r, g, b, Dual::constant(0.85)], &balance_d);
            [out[0], out[1], out[2]]
        },
        at,
    );
    let ref_out = color_balance([at[0], at[1], at[2], 0.85], &balance_f);
    for c in 0..3 {
        assert!((vals[c] - ref_out[c]).abs() < 1e-6);
    }
    for col in 0..3 {
        let mut p_plus = at;
        let mut p_minus = at;
        p_plus[col] += eps;
        p_minus[col] -= eps;
        let o_plus = color_balance([p_plus[0], p_plus[1], p_plus[2], 0.85], &balance_f);
        let o_minus = color_balance([p_minus[0], p_minus[1], p_minus[2], 0.85], &balance_f);
        for row in 0..3 {
            let fd = (o_plus[row] - o_minus[row]) / (2.0 * eps);
            assert!(
                (jac[row][col] - fd).abs() < 5e-3,
                "color_balance J[{row}][{col}]: dual={} fd={fd}",
                jac[row][col]
            );
        }
    }

    // Gradient through a multi-op fused grading chain!
    let ops = [
        PixelOp::BrightnessContrast { br: 0.05, co: 1.15 },
        PixelOp::Gamma { g: 1.2 },
        PixelOp::Levels {
            ib: 0.05,
            iw: 0.95,
            ob: 0.02,
            ow: 0.98,
            g: 0.9,
        },
        PixelOp::AscCdl {
            slope: [1.05, 0.98, 1.02],
            offset: [0.01, -0.01, 0.02],
            power: [1.1, 0.95, 1.05],
            sat: 1.1,
        },
    ];
    let loss = |[r, g, b]: [Dual; 3]| -> Dual {
        let out = eval_fused([r, g, b, Dual::constant(1.0)], &ops);
        let target = [Dual::lit(0.5), Dual::lit(0.4), Dual::lit(0.3)];
        (out[0] - target[0]).pow(2.0)
            + (out[1] - target[1]).pow(2.0)
            + (out[2] - target[2]).pow(2.0)
    };
    let loss_f = |c: [f32; 3]| -> f32 {
        let out = eval_fused([c[0], c[1], c[2], 1.0], &ops);
        (out[0] - 0.5).powi(2) + (out[1] - 0.4).powi(2) + (out[2] - 0.3).powi(2)
    };
    let (v, grad) = gradient(loss, [0.35, 0.25, 0.45]);
    assert!((v - loss_f([0.35, 0.25, 0.45])).abs() < 1e-6);
    for k in 0..3 {
        let mut a = [0.35, 0.25, 0.45];
        let mut b = a;
        a[k] += eps;
        b[k] -= eps;
        let fd = (loss_f(a) - loss_f(b)) / (2.0 * eps);
        assert!(
            (grad[k] - fd).abs() < 5e-3,
            "fused loss grad[{k}]: dual={} fd={fd}",
            grad[k]
        );
    }

    // Sanity-check Dual on photo_filter, unmult, cineon_px, wipe.
    let pf_d = PhotoFilter {
        color: [Dual::lit(0.9), Dual::lit(0.6), Dual::lit(0.3)],
        density: Dual::variable(0.4),
        keep: Dual::lit(1.0),
    };
    let pf_out = photo_filter([0.3, 0.4, 0.5, 1.0].map(Dual::constant), &pf_d);
    assert!(pf_out
        .iter()
        .all(|d| d.value.is_finite() && d.deriv.is_finite()));

    let um_d = Unmult {
        white: Dual::lit(0.0),
        start: Dual::variable(0.1),
        width: Dual::lit(0.5),
        decontaminate: Dual::lit(1.0),
        clip: Dual::lit(1.0),
    };
    let um_out = unmult([0.3, 0.4, 0.5, 1.0].map(Dual::constant), &um_d);
    assert!(um_out
        .iter()
        .all(|d| d.value.is_finite() && d.deriv.is_finite()));

    let cin_d = Cineon {
        black: Dual::lit(95.0),
        white: Dual::lit(685.0),
        black_inside: Dual::lit(0.0),
        white_inside: Dual::lit(1.0),
        gamma: Dual::variable(0.6),
        rolloff: Dual::lit(0.1),
        offset: Dual::lit(cineon_offset(95.0, 685.0)),
    };
    let cin_out = cineon_px([0.3, 0.4, 0.5, 1.0].map(Dual::constant), 0, &cin_d);
    assert!(cin_out
        .iter()
        .all(|d| d.value.is_finite() && d.deriv.is_finite()));

    let edge = WipeEdge {
        feather: Dual::lit(4.0),
        border: Dual::lit(2.0),
        border_color: [Dual::lit(1.0); 4],
        aa: Dual::lit(1.0),
    };
    let wipe_out = wipe(
        &edge,
        [0.1, 0.2, 0.3, 1.0].map(Dual::constant),
        [0.8, 0.7, 0.6, 1.0].map(Dual::constant),
        Dual::variable(0.5),
    );
    assert!(wipe_out[0].deriv.is_finite() && wipe_out[0].deriv != 0.0);
}

#[test]
fn eval_fused_matches_sequential_evaluation() {
    let ops = [
        PixelOp::BrightnessContrast { br: 0.08, co: 1.2 },
        PixelOp::Tint {
            black: [0.05, 0.02, 0.1],
            white: [0.98, 0.95, 0.88],
            amount: 0.35,
        },
        PixelOp::ColorBalance {
            shadows: [0.05, -0.02, 0.03],
            middles: [0.01, 0.04, -0.02],
            highlights: [-0.03, 0.02, 0.04],
            preserve: true,
        },
        PixelOp::Gamma { g: 1.1 },
        PixelOp::Levels {
            ib: 0.04,
            iw: 0.96,
            ob: 0.02,
            ow: 0.98,
            g: 0.95,
        },
        PixelOp::AscCdl {
            slope: [1.02, 0.99, 1.04],
            offset: [0.01, 0.0, -0.01],
            power: [1.05, 0.98, 1.0],
            sat: 1.15,
        },
        PixelOp::AlphaAdjust {
            opacity: 0.8,
            ignore: false,
            invert: false,
            mask_only: false,
        },
        PixelOp::Invert {
            channel: 2,
            blend: 0.65,
        },
    ];
    for step in 0..200 {
        let a = match step % 5 {
            0 => 0.0,
            1 => 1e-7,
            2 => 0.4,
            _ => 1.0,
        };
        let p = [
            ((step * 37) % 101) as f32 / 100.0 * a,
            ((step * 53) % 101) as f32 / 100.0 * a,
            ((step * 71) % 101) as f32 / 100.0 * a,
            a,
        ];
        let fused = eval_fused(p, &ops);
        let mut seq = p;
        for op in &ops {
            seq = eval_fused(seq, std::slice::from_ref(op));
        }
        for c in 0..4 {
            assert!(
                (fused[c] - seq[c]).abs() < 1e-5,
                "step {step} channel {c}: fused={} seq={}",
                fused[c],
                seq[c]
            );
        }
    }
}

#[test]
fn spatial_fusion_pullback_box_and_crop_cancel_gauge_and_match_sequential() {
    use kerf_kernel::spatial::{
        compile_spatial, eval_spatial_fused, SpatialEntry, SpatialOp, SpatialSignature,
    };

    let tail_kinds = vec![
        OpKind::BrightnessContrast,
        OpKind::Gamma,
        OpKind::AscCdl,
        OpKind::ColorBalance,
    ];
    let tail_ops = vec![
        PixelOp::BrightnessContrast { br: 0.04, co: 1.12 },
        PixelOp::Gamma { g: 1.08 },
        PixelOp::AscCdl {
            slope: [1.06, 0.98, 0.92],
            offset: [0.02, -0.01, 0.01],
            power: [1.04, 1.0, 0.96],
            sat: 1.12,
        },
        PixelOp::ColorBalance {
            shadows: [0.04, -0.02, 0.01],
            middles: [0.01, 0.02, -0.03],
            highlights: [-0.01, 0.01, 0.03],
            preserve: true,
        },
    ];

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
        let sig = SpatialSignature {
            entry,
            tail: tail_kinds.clone(),
        };
        let compiled = compile_spatial(&sig);
        // 4 sRGB-space tail ops have 3 adjacent boundaries × 3 channels = 9 redundant conversions
        // that must cancel in the SSA graph even when fused behind a spatial entry stage.
        assert!(
            compiled.stats.gauge_cancellations >= 9,
            "entry {entry:?}: expected >= 9 gauge cancellations, got {:?}",
            compiled.stats
        );
        let fn_start = compiled
            .wgsl
            .find("fn fused(")
            .expect("fused entry present");
        let body = &compiled.wgsl[fn_start..];
        assert_eq!(
            body.matches("lin_to_srgb(").count(),
            3,
            "{entry:?}:\n{body}"
        );
        assert_eq!(
            body.matches("srgb_to_lin(").count(),
            3,
            "{entry:?}:\n{body}"
        );
    }

    // Verify CPU fused evaluation matches sequential (spatial -> pointwise) identically.
    let (w, h) = (16usize, 12usize);
    let mut img = vec![[0.0f32; 4]; w * h];
    for y in 0..h {
        for x in 0..w {
            let a = if (x + y) % 7 == 0 { 0.0 } else { 0.85 };
            img[y * w + x] = [
                (x as f32 / w as f32) * a,
                (y as f32 / h as f32) * a,
                (((x * 3 + y * 5) % 17) as f32 / 16.0) * a,
                a,
            ];
        }
    }

    let spatial_ops = [
        SpatialOp::Pullback {
            inv: [0.95, 0.08, -0.08, 0.95, 0.4, 0.2],
            rect: [1, 15, 1, 11],
            opacity: 0.9,
            valid: true,
        },
        SpatialOp::BoxStencil {
            radius: 2,
            vertical: true,
            repeat: true,
        },
        SpatialOp::Crop {
            x0: 2.0,
            x1: 14.0,
            y0: 1.5,
            y1: 10.5,
            feather: 2.5,
        },
    ];
    for spatial_op in spatial_ops {
        let fused = eval_spatial_fused(&img, w, h, &spatial_op, &tail_ops);
        let stage1 = eval_spatial_fused(&img, w, h, &spatial_op, &[]);
        for (idx, (&f_px, &s1_px)) in fused.iter().zip(&stage1).enumerate() {
            let seq_px = eval_fused(s1_px, &tail_ops);
            for ch in 0..4 {
                assert!(
                    (f_px[ch] - seq_px[ch]).abs() < 1e-5,
                    "spatial {spatial_op:?} px {idx} ch {ch}: fused={} seq={}",
                    f_px[ch],
                    seq_px[ch]
                );
            }
        }
    }
}

#[test]
fn dual_ad_autograde_recovers_cdl_grade_and_handles_edge_cases() {
    use kerf_kernel::autograde::{
        extract_srgb_palette, solve_cdl_match, solve_cdl_match_srgb, CdlGrade,
    };

    // Synthetic diverse linear palette transformed by a ground-truth 10-parameter ASC CDL.
    let truth = CdlGrade {
        slope: [1.18, 0.94, 0.82],
        offset: [0.04, -0.02, 0.03],
        power: [0.88, 1.05, 1.16],
        saturation: 1.24,
    };
    let mut src_lin = Vec::new();
    for i in 0..32 {
        let r = 0.02 + 0.85 * ((i * 7) % 31) as f32 / 30.0;
        let g = 0.02 + 0.85 * ((i * 13 + 5) % 31) as f32 / 30.0;
        let b = 0.02 + 0.85 * ((i * 19 + 11) % 31) as f32 / 30.0;
        src_lin.push([r.srgb_to_linear(), g.srgb_to_linear(), b.srgb_to_linear()]);
    }
    let dst_lin: Vec<[f32; 3]> = src_lin.iter().map(|&c| truth.apply_linear(c)).collect();

    let sol = solve_cdl_match(&src_lin, &dst_lin, 40);
    assert!(
        sol.before_rms > 0.05,
        "expected non-trivial initial error, got {}",
        sol.before_rms
    );
    assert!(
        sol.after_rms < 2e-3,
        "expected Dual-AD LM solver to recover ground-truth CDL within 2e-3 sRGB RMS, got {:?}",
        sol
    );
    assert!(sol.converged, "expected convergence: {sol:?}");

    // Edge case: underdetermined single solid color should match cleanly with finite parameters.
    let solid = solve_cdl_match_srgb(&[[0.35, 0.40, 0.50]], &[[0.60, 0.45, 0.30]], 30);
    assert!(solid.after_rms < 1e-3, "solid match failed: {solid:?}");
    for v in solid.grade.to_vec() {
        assert!(v.is_finite(), "non-finite CDL parameter: {solid:?}");
    }

    // Palette extraction from 8-bit RGBA preserves tonal ordering and skips transparent pixels.
    let mut rgba = Vec::new();
    for i in 0..64u8 {
        rgba.extend_from_slice(&[i * 4, (i * 3) % 255, 255 - i * 3, 255]);
    }
    rgba.extend_from_slice(&[255, 0, 0, 0]); // transparent pixel ignored
    let palette = extract_srgb_palette(&rgba, 12);
    assert_eq!(palette.len(), 12);
    for pair in palette.windows(2) {
        let l0 = 0.2126 * pair[0][0] + 0.7152 * pair[0][1] + 0.0722 * pair[0][2];
        let l1 = 0.2126 * pair[1][0] + 0.7152 * pair[1][1] + 0.0722 * pair[1][2];
        assert!(
            l0 <= l1 + 1e-5,
            "palette luma must be monotonic: {l0} > {l1}"
        );
    }
}

#[test]
fn stacked_lumetri_cancels_color_gauge_and_new_algebraic_rules_fold() {
    use kerf_kernel::fusion::{
        eval_fused_at, LUMETRI_CONTRAST, LUMETRI_CREATIVE, LUMETRI_FADED, LUMETRI_SAT,
        LUMETRI_TONE, LUMETRI_VIGNETTE, LUMETRI_WHEELS,
    };

    // A Lumetri look+wheels followed by PhotoFilter, AscCdl, and Vignette cancels ALL intermediate
    // sRGB <-> linear transfers (3 boundaries × 3 channels = 9 gauge cancellations) and compiles
    // into one single compute shader with only 3 entry `lin_to_srgb` and 3 exit `srgb_to_lin`.
    let kinds = [
        OpKind::Lumetri {
            flags: LUMETRI_TONE | LUMETRI_CONTRAST | LUMETRI_SAT | LUMETRI_WHEELS,
            look: 1,
        },
        OpKind::PhotoFilter,
        OpKind::AscCdl,
        OpKind::Vignette { round_sign: 1 },
    ];
    let compiled = compile_fused(&kinds);
    assert!(
        compiled.stats.gauge_cancellations >= 9,
        "expected >= 9 gauge cancellations across Lumetri + PhotoFilter + AscCdl + Vignette, got {:?}",
        compiled.stats
    );
    let fn_start = compiled.wgsl.find("fn fused(").expect("fused entry");
    let body = &compiled.wgsl[fn_start..];
    assert_eq!(
        body.matches("lin_to_srgb(").count(),
        3,
        "expected exactly 3 lin_to_srgb calls:\n{body}"
    );
    assert_eq!(
        body.matches("srgb_to_lin(").count(),
        3,
        "expected exactly 3 srgb_to_lin calls:\n{body}"
    );

    // Consecutive Lumetri grades still fuse into one single GPU dispatch (zero intermediate VRAM
    // round-trip) while preserving the exact inter-grade sRGB boundary for bit-for-bit nested
    // sequence associativity across GPU backends.
    let stacked_lumetri = compile_fused(&[
        OpKind::Lumetri {
            flags: LUMETRI_TONE | LUMETRI_CONTRAST | LUMETRI_SAT | LUMETRI_WHEELS,
            look: 1,
        },
        OpKind::Lumetri {
            flags: LUMETRI_FADED | LUMETRI_CREATIVE | LUMETRI_WHEELS,
            look: 2,
        },
        OpKind::Lumetri {
            flags: LUMETRI_SAT | LUMETRI_VIGNETTE | LUMETRI_WHEELS,
            look: 7,
        },
    ]);
    let s_start = stacked_lumetri.wgsl.find("fn fused(").expect("fused entry");
    let s_body = &stacked_lumetri.wgsl[s_start..];
    assert_eq!(
        s_body.matches("lin_to_srgb(").count(),
        9,
        "expected exact inter-Lumetri sRGB boundaries (3 × 3):\n{s_body}"
    );

    // Stronger IR algebraic rules: nested power cancellation, constant reassociation, (x*c)/c -> x.
    let (graph, roots) = Graph::trace(|| {
        let x = Graph::input("x").max(Num::lit(0.0));
        let pow_id = x.pow(2.4).pow(1.0 / 2.4);
        let mul_div = (pow_id * Num::lit(3.5)) / Num::lit(3.5);
        let reassoc = (mul_div + Num::lit(2.0)) + Num::lit(-2.0);
        vec![reassoc]
    });
    let (wgsl_body, _, stats) = graph.emit_wgsl_body(&roots, "");
    assert_eq!(
        stats.live_nodes, 1,
        "expected only max(x, 0.0) live after power/mul-div/reassoc folds:\n{wgsl_body}"
    );

    // Verify `eval_fused_at` matches sequential evaluation for Lumetri + Vignette + Extract +
    // PhotoFilter + Unmult.
    let ops = [
        PixelOp::Lumetri {
            ge: [1.05, 1.0, 0.96],
            b0: -0.02,
            w0: 0.98,
            sh_k: 0.1,
            hl_k: -0.08,
            contrast: 0.25,
            faded: 0.15,
            sat: 1.15,
            vib: 0.2,
            creative_on: true,
            st_k: [0.02, -0.01, 0.03],
            ht_k: [-0.01, 0.02, 0.01],
            vignette_on: true,
            va: -1.5,
            vmid: 0.5,
            vfeather: 0.5,
            vround_aspect: 1.2,
            look: 1,
            look_k: 0.6,
            wheels: Some([[0.02, -0.01, 0.01], [0.0, 0.01, -0.01], [0.05, 0.0, -0.04]]),
        },
        PixelOp::Vignette {
            amount: 0.3,
            midpoint: 0.45,
            roundness: 0.2,
            feather: 0.5,
            target: [0.0, 0.0, 0.0],
        },
        PixelOp::PhotoFilter {
            told: PhotoFilter {
                color: [0.95, 0.7, 0.4],
                density: 0.35,
                keep: 1.0,
            },
        },
        PixelOp::Unmult {
            told: Unmult {
                white: 0.0,
                start: 0.05,
                width: 0.4,
                decontaminate: 1.0,
                clip: 1.0,
            },
        },
    ];
    let p = [0.32f32, 0.41, 0.24, 0.85];
    let fused = eval_fused_at(p, &ops, [40.0, 22.0], [160.0, 90.0]);
    let mut seq = p;
    for op in &ops {
        seq = eval_fused_at(seq, std::slice::from_ref(op), [40.0, 22.0], [160.0, 90.0]);
    }
    for ch in 0..4 {
        assert!(
            (fused[ch] - seq[ch]).abs() < 1e-5,
            "channel {ch}: fused={} seq={}",
            fused[ch],
            seq[ch]
        );
    }
}

#[test]
fn sliced_ot_autograde_recovers_chromatic_cdl_on_unpaired_clouds() {
    use kerf_kernel::autograde::{
        extract_srgb_palette, extract_srgb_samples, solve_cdl_match_sliced_ot,
        solve_cdl_match_srgb, CdlGrade,
    };

    // Construct a diverse 3D sRGB cloud containing opposite-hue pairs with IDENTICAL luma
    // (where 1D luma-band palette averaging collapses chroma toward grey, while 3D Sliced
    // Wasserstein OT preserves full chromatic variance across R, G, B, R-G, and Y-B axes).
    let mut src = Vec::with_capacity(192);
    for i in 0..192usize {
        let l = 0.12 + 0.72 * ((i / 6) as f32 / 31.0);
        let phase = i % 6;
        let (dr, dg, db) = match phase {
            0 => (0.22, -0.07, 0.02),
            1 => (-0.22, 0.07, -0.02),
            2 => (0.04, 0.10, -0.26),
            3 => (-0.04, -0.10, 0.26),
            4 => (0.16, -0.02, -0.18),
            _ => (-0.16, 0.02, 0.18),
        };
        src.push([
            (l + dr).clamp(0.02, 0.96),
            (l + dg).clamp(0.02, 0.96),
            (l + db).clamp(0.02, 0.96),
        ]);
    }

    // Pure chromatic grade (strong split slope + offset + saturation boost) applied to a
    // SHUFFLED copy of `src` so there is NO 1-to-1 sample pairing.
    let truth = CdlGrade {
        slope: [1.16, 0.96, 0.84],
        offset: [0.03, -0.01, 0.04],
        power: [0.92, 1.04, 1.12],
        saturation: 1.45,
    };
    let mut dst: Vec<[f32; 3]> = src.iter().map(|&c| truth.apply_srgb(c)).collect();
    dst.reverse(); // completely unpaired

    let ot = solve_cdl_match_sliced_ot(&src, &dst, 40);
    assert!(ot.converged, "expected Sliced OT convergence: {ot:?}");
    assert!(
        ot.after_rms < 5e-3,
        "expected Sliced OT SW2 RMS < 5e-3, got {ot:?}"
    );

    // Measure actual per-pixel 3D sRGB RMS against ground-truth graded pixels and compare
    // against legacy 1D luma-band palette matching on the exact same RGBA frames.
    let to_rgba = |pts: &[[f32; 3]]| -> Vec<u8> {
        let mut out = Vec::with_capacity(pts.len() * 4);
        for &c in pts {
            out.push((c[0] * 255.0).round() as u8);
            out.push((c[1] * 255.0).round() as u8);
            out.push((c[2] * 255.0).round() as u8);
            out.push(255);
        }
        out
    };
    let src_rgba = to_rgba(&src);
    let dst_rgba = to_rgba(&dst);
    let pal_s = extract_srgb_palette(&src_rgba, 24);
    let pal_t = extract_srgb_palette(&dst_rgba, 24);
    let legacy = solve_cdl_match_srgb(&pal_s, &pal_t, 40);

    let pixel_rms = |grade: CdlGrade| -> f32 {
        let mut sq = 0.0f64;
        for &s in &src {
            let expected = truth.apply_srgb(s);
            let got = grade.apply_srgb(s);
            for k in 0..3 {
                let d = f64::from(got[k] - expected[k]);
                sq += d * d;
            }
        }
        (sq / (3 * src.len()) as f64).sqrt() as f32
    };
    let ot_err = pixel_rms(ot.grade);
    let legacy_err = pixel_rms(legacy.grade);
    assert!(
        ot_err < 0.015 && ot_err * 2.0 < legacy_err,
        "expected Sliced OT ({ot_err:.4}) to beat 1D luma palette ({legacy_err:.4}) by >2x"
    );

    // Sample extractor skips transparent pixels and caps sample count cleanly.
    let mut mixed = src_rgba.clone();
    mixed.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 10]);
    let samples = extract_srgb_samples(&mixed, 64);
    assert_eq!(samples.len(), 64);
}

#[test]
fn egraph_fiber_bundle_homography_matrix_lut_folding_and_bounds() {
    use kerf_kernel::egraph::{
        eval_pipeline_cpu, optimize_pipeline, ColorMatrix4, EGraphLimits, Homography3,
        PipelineStage, ToneLut1D,
    };
    use kerf_kernel::spatial::SpatialOp;

    // 1. Fiber-bundle commutation (C o phi* == phi* o C) + PGL(3) homography composition
    //    (phi_2* o phi_1* == (phi_1 o phi_2)*) + GL(3) linear matrix contraction.
    let (w, h) = (32usize, 24usize);
    let mut img = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let u = x as f32 / (w - 1) as f32;
            let v = y as f32 / (h - 1) as f32;
            let a = if (x + y) % 9 == 0 { 0.5 } else { 1.0 };
            img.push([
                (0.15 + 0.6 * u) * a,
                (0.1 + 0.7 * v) * a,
                (0.2 + 0.5 * (1.0 - u)) * a,
                a,
            ]);
        }
    }

    let h1 = Homography3::from_affine([1.0, 0.0, 0.0, 1.0, 1.0, -1.0]);
    let h2 = Homography3::from_affine([1.0, 0.0, 0.0, 1.0, -2.0, 2.0]);
    let gain1 = PixelOp::ColorMatrix {
        linear: true,
        m: ColorMatrix4::diag(1.15, 0.95, 1.05).m,
        clamp_out: false,
    };
    let gain2 = PixelOp::ColorMatrix {
        linear: true,
        m: ColorMatrix4::diag(0.92, 1.08, 0.96).m,
        clamp_out: false,
    };
    let stages_bundle = vec![
        PipelineStage::Pixel(gain1),
        PipelineStage::Spatial(SpatialOp::Homography {
            h: h1,
            rect: [0, w as u32, 0, h as u32],
            opacity: 0.9,
            valid: true,
            full_rect: true,
        }),
        PipelineStage::Pixel(gain2),
        PipelineStage::Spatial(SpatialOp::Homography {
            h: h2,
            rect: [0, w as u32, 0, h as u32],
            opacity: 0.85,
            valid: true,
            full_rect: true,
        }),
        PipelineStage::Pixel(PixelOp::BlackWhite),
    ];
    let (opt_bundle, stats_bundle) = optimize_pipeline(&stages_bundle, EGraphLimits::default());
    assert_eq!(
        opt_bundle.len(),
        2,
        "expected 5-stage bundle to collapse to [Homography, ColorMatrix], got {opt_bundle:?}"
    );
    assert!(
        matches!(
            opt_bundle[0],
            PipelineStage::Spatial(SpatialOp::Homography { .. } | SpatialOp::Pullback { .. })
        ) && matches!(
            opt_bundle[1],
            PipelineStage::Pixel(PixelOp::ColorMatrix { linear: true, .. })
        ),
        "unexpected folded stages: {opt_bundle:?}"
    );
    assert!(
        stats_bundle.homographies_folded >= 1
            && stats_bundle.matrices_folded >= 2
            && stats_bundle.commutations >= 1,
        "expected homography, matrix, and commutation stats: {stats_bundle:?}"
    );

    let ref_bundle = eval_pipeline_cpu(&img, w, h, &stages_bundle);
    let opt_bundle_px = eval_pipeline_cpu(&img, w, h, &opt_bundle);
    let mut worst = 0.0f32;
    for (a, b) in ref_bundle.iter().zip(&opt_bundle_px) {
        for k in 0..4 {
            worst = worst.max((a[k] - b[k]).abs());
        }
    }
    assert!(
        worst <= 1e-4,
        "fiber-bundle folded output drifted from unfused reference: worst={worst:.3e}"
    );

    // 2. Non-trivial projective PGL(3) homography composition (`m[2][0], m[2][1] != 0`) matches
    //    exact mathematical composition `h1.compose(&h2)`.
    let p1 = Homography3 {
        m: [
            [1.02, 0.01, -0.5],
            [-0.01, 0.98, 0.4],
            [0.0005, -0.0003, 1.0],
        ],
    };
    let p2 = Homography3 {
        m: [
            [0.97, -0.02, 0.6],
            [0.015, 1.03, -0.3],
            [-0.0002, 0.0004, 1.0],
        ],
    };
    let p12 = p1.compose(&p2);
    for y in [2.5f32, 11.5, 20.5] {
        for x in [3.5f32, 16.5, 29.5] {
            let mid = p2.eval(x, y).unwrap();
            let seq = p1.eval(mid[0], mid[1]).unwrap();
            let comp = p12.eval(x, y).unwrap();
            assert!((seq[0] - comp[0]).abs() < 1e-4 && (seq[1] - comp[1]).abs() < 1e-4);
        }
    }

    // 3. Consecutive 1D nonlinear tone curves collapse into a single 1024-entry `ToneLut1D`
    //    within `<= 2e-4 < 1/255` across all channels, AND forward-mode AD (`Dual`) matches FD.
    let tone_chain = vec![
        PipelineStage::Pixel(PixelOp::BrightnessContrast { br: 0.03, co: 1.1 }),
        PipelineStage::Pixel(PixelOp::Gamma { g: 1.18 }),
        PipelineStage::Pixel(PixelOp::Levels {
            ib: 0.04,
            iw: 0.96,
            ob: 0.02,
            ow: 0.98,
            g: 1.07,
        }),
        PipelineStage::Pixel(PixelOp::AscCdl {
            slope: [1.05, 0.98, 0.94],
            offset: [0.01, -0.01, 0.02],
            power: [0.96, 1.04, 1.12],
            sat: 1.0,
        }),
        PipelineStage::Pixel(PixelOp::Cineon {
            way: 0,
            told: Cineon {
                black: 95.0,
                white: 685.0,
                black_inside: 0.0,
                white_inside: 1.0,
                gamma: 1.7,
                rolloff: 0.1,
                offset: cineon_offset(95.0, 685.0),
            },
        }),
    ];
    let (opt_tone, stats_tone) = optimize_pipeline(&tone_chain, EGraphLimits::default());
    assert_eq!(
        opt_tone.len(),
        1,
        "expected 5 consecutive 1D curves to fold into 1 ToneLut1D, got {opt_tone:?}"
    );
    assert!(
        matches!(opt_tone[0], PipelineStage::Pixel(PixelOp::ToneLut1D { .. })),
        "expected ToneLut1D stage, got {opt_tone:?}"
    );
    assert!(
        stats_tone.luts_folded >= 4,
        "expected >= 4 LUT folds, got {stats_tone:?}"
    );

    let ref_tone = eval_pipeline_cpu(&img, w, h, &tone_chain);
    let opt_tone_px = eval_pipeline_cpu(&img, w, h, &opt_tone);
    let mut tone_worst = 0.0f32;
    for (a, b) in ref_tone.iter().zip(&opt_tone_px) {
        for k in 0..4 {
            tone_worst = tone_worst.max((a[k] - b[k]).abs());
        }
    }
    assert!(
        tone_worst <= 1.0 / 255.0,
        "ToneLut1D exceeded 1/255 invariant: worst={tone_worst:.3e}"
    );

    // Dual AD through ToneLut1D matches central finite differences.
    if let PipelineStage::Pixel(lut_op @ PixelOp::ToneLut1D { .. }) = &opt_tone[0] {
        let eps = 2e-3f32;
        let base = [0.35f32, 0.52, 0.24];
        let (val, grad) = gradient(
            |c: [Dual; 3]| {
                let out = eval_fused(
                    [c[0], c[1], c[2], Dual::constant(1.0)],
                    std::slice::from_ref(lut_op),
                );
                out[0] + out[1] + out[2]
            },
            base,
        );
        let eval_sum = |c: [f32; 3]| -> f32 {
            let o = eval_fused([c[0], c[1], c[2], 1.0], std::slice::from_ref(lut_op));
            o[0] + o[1] + o[2]
        };
        assert!((val - eval_sum(base)).abs() < 1e-5);
        for axis in 0..3 {
            let mut p = base;
            let mut m = base;
            p[axis] += eps;
            m[axis] -= eps;
            let fd = (eval_sum(p) - eval_sum(m)) / (2.0 * eps);
            assert!(
                (grad[axis] - fd).abs() < 3e-2 * (1.0 + fd.abs()),
                "ToneLut1D AD mismatch on axis {axis}: dual={} fd={fd}",
                grad[axis]
            );
        }
    }

    // Singular cusp curve (`Gamma(0.05)`) stays within `<= 1/255` because LUT baking rejects
    // intervals whose linear error exceeds the threshold and falls back to exact analytical ops.
    let singular = vec![
        PipelineStage::Pixel(PixelOp::Gamma { g: 0.05 }),
        PipelineStage::Pixel(PixelOp::BrightnessContrast { br: 0.02, co: 0.95 }),
    ];
    let (opt_sing, _) = optimize_pipeline(&singular, EGraphLimits::default());
    let ref_sing = eval_pipeline_cpu(&img, w, h, &singular);
    let opt_sing_px = eval_pipeline_cpu(&img, w, h, &opt_sing);
    let mut sing_worst = 0.0f32;
    for (a, b) in ref_sing.iter().zip(&opt_sing_px) {
        for k in 0..4 {
            sing_worst = sing_worst.max((a[k] - b[k]).abs());
        }
    }
    assert!(
        sing_worst <= 1.0 / 255.0,
        "singular curve folding drifted beyond 1/255: worst={sing_worst:.3e}"
    );

    // 4. Scalar SSA E-Graph factoring (`0.3*x + 0.7*x -> x`) and affine contraction.
    let (raw_graph, raw_roots) = Graph::trace(|| {
        let x = Graph::input("x");
        let factored = x * Num::lit(0.3) + x * Num::lit(0.7);
        let affine = (x * Num::lit(2.0) + Num::lit(0.25)) * Num::lit(0.5) + Num::lit(0.125);
        vec![factored, affine]
    });
    let (sat_graph, sat_roots) = raw_graph.saturate_egraph(&raw_roots, EGraphLimits::default());
    let (body, exprs, stats) = sat_graph.emit_wgsl_body(&sat_roots, "");
    assert_eq!(
        exprs[0], "x",
        "expected `0.3*x + 0.7*x` to simplify to `x`, got {}:\n{body}",
        exprs[0]
    );
    assert!(
        stats.live_nodes <= 1 && stats.egraph_rewrites > 0,
        "expected affine contraction to <= 1 live op, got {stats:?}:\n{body}"
    );

    // 5. Strict node/iteration cap guarantees O(1) ms compile time on a 60-stage pipeline.
    let mut huge = Vec::with_capacity(60);
    for idx in 0..30 {
        let s = 0.98 + (idx % 5) as f32 * 0.01;
        huge.push(PipelineStage::Pixel(PixelOp::ColorMatrix {
            linear: true,
            m: ColorMatrix4::diag(s, 1.0 / s, 1.0).m,
            clamp_out: false,
        }));
        huge.push(PipelineStage::Pixel(PixelOp::Gamma { g: 1.02 }));
    }
    let limits = EGraphLimits {
        max_nodes: 2048,
        max_iters: 6,
    };
    let t0 = std::time::Instant::now();
    let (_, huge_stats) = optimize_pipeline(&huge, limits);
    let elapsed = t0.elapsed();
    assert!(
        huge_stats.egraph_nodes <= limits.max_nodes && huge_stats.egraph_iters <= limits.max_iters,
        "E-Graph exceeded resource caps: {huge_stats:?}"
    );
    assert!(
        elapsed.as_millis() < 200,
        "expected O(1) ms compile time, took {elapsed:?}"
    );
    // Keep ToneLut1D identity sanity covered.
    let id_lut = ToneLut1D::identity();
    assert!(id_lut.is_identity());

    // 6. Unfolded single-op `Lumetri` grades stay `PixelOp::Lumetri` so stacked grades preserve
    //    bit-exact `enc3_exact` inter-Lumetri boundaries across backends (OpenCL/Metal/llvmpipe).
    let lumetri_pair = vec![
        PipelineStage::Pixel(PixelOp::Lumetri {
            ge: [1.0; 3],
            b0: 0.0,
            w0: 1.0,
            sh_k: 0.0,
            hl_k: 0.0,
            contrast: 0.0,
            faded: 0.0,
            sat: 0.5,
            vib: 0.0,
            creative_on: false,
            st_k: [0.0; 3],
            ht_k: [0.0; 3],
            vignette_on: false,
            va: 0.0,
            vmid: 0.5,
            vfeather: 0.5,
            vround_aspect: 1.0,
            look: 0,
            look_k: 0.0,
            wheels: None,
        }),
        PipelineStage::Pixel(PixelOp::Lumetri {
            ge: [1.0; 3],
            b0: 0.0,
            w0: 1.0,
            sh_k: 0.0,
            hl_k: 0.0,
            contrast: 0.1,
            faded: 0.0,
            sat: 1.0,
            vib: 0.0,
            creative_on: false,
            st_k: [0.0; 3],
            ht_k: [0.0; 3],
            vignette_on: false,
            va: 0.0,
            vmid: 0.5,
            vfeather: 0.5,
            vround_aspect: 1.0,
            look: 0,
            look_k: 0.0,
            wheels: Some([[-0.125, -0.217, 0.0], [0.0; 3], [0.065, 0.241, 0.0]]),
        }),
    ];
    let (opt_lum, _) = optimize_pipeline(&lumetri_pair, EGraphLimits::default());
    assert_eq!(opt_lum.len(), 2);
    assert!(
        matches!(opt_lum[0], PipelineStage::Pixel(PixelOp::Lumetri { .. }))
            && matches!(opt_lum[1], PipelineStage::Pixel(PixelOp::Lumetri { .. })),
        "unfolded Lumetri pair must retain Lumetri op kind: {opt_lum:?}"
    );
}

#[test]
fn pullback_metric_ewa_matches_dual_ad_unit_scale_and_suppresses_aliasing() {
    use kerf_kernel::egraph::Homography3;
    use kerf_kernel::spatial::{
        compile_spatial, eval_spatial_fused, PullbackMetric, SpatialEntry, SpatialOp,
        SpatialSignature,
    };

    // 1. Analytic projective metric `G = J^T J` agrees with `Dual` forward-mode AD across points.
    let hom = Homography3 {
        m: [[3.2, 0.7, 4.0], [-0.4, 1.4, 2.5], [0.004, -0.002, 1.0]],
    };
    for (x, y) in [(5.5f32, 7.5f32), (24.5, 19.5), (41.5, 33.5)] {
        let analytic = PullbackMetric::from_homography_at(&hom, x, y).expect("valid point");
        let ad = PullbackMetric::from_dual_map(
            |[dx, dy]| {
                let c = Dual::constant;
                let w = c(hom.m[2][0]) * dx + c(hom.m[2][1]) * dy + c(hom.m[2][2]);
                let u = (c(hom.m[0][0]) * dx + c(hom.m[0][1]) * dy + c(hom.m[0][2])) / w;
                let v = (c(hom.m[1][0]) * dx + c(hom.m[1][1]) * dy + c(hom.m[1][2])) / w;
                [u, v]
            },
            x,
            y,
        );
        assert!((analytic.a - ad.a).abs() < 1e-4);
        assert!((analytic.b - ad.b).abs() < 1e-4);
        assert!((analytic.c - ad.c).abs() < 1e-4);
        assert!((analytic.lambda_max - ad.lambda_max).abs() < 1e-4);
        assert!((analytic.lambda_min - ad.lambda_min).abs() < 1e-4);
        assert!((analytic.mip_level - ad.mip_level).abs() < 1e-4);
        assert!((analytic.anisotropy - ad.anisotropy).abs() < 1e-4);
        // Verify G * v_max == lambda_max * v_max (eigenvector identity).
        let gx = analytic.a * analytic.v_max[0] + analytic.b * analytic.v_max[1];
        let gy = analytic.b * analytic.v_max[0] + analytic.c * analytic.v_max[1];
        assert!((gx - analytic.lambda_max * analytic.v_max[0]).abs() < 1e-3);
        assert!((gy - analytic.lambda_max * analytic.v_max[1]).abs() < 1e-3);
    }

    // 2. Core invariant: at unit scale (J = I, pure rotation, pure translation, magnification),
    //    EWA reduces BIT-IDENTICALLY to standard bilinear `Homography`.
    let (w, h) = (32, 24);
    let img: Vec<[f32; 4]> = (0..w * h)
        .map(|i| {
            let x = (i % w) as f32 / w as f32;
            let y = (i / w) as f32 / h as f32;
            let a = 0.25 + 0.75 * ((x + y) * 0.5);
            [x * a, y * a, (1.0 - x) * a, a]
        })
        .collect();
    let angle = 0.43f32;
    let (ca, sa) = (angle.cos(), angle.sin());
    let unit_cases = [
        Homography3::identity(),
        Homography3::from_affine([ca, sa, -sa, ca, 3.25, -1.75]),
        Homography3::from_affine([0.5, 0.0, 0.0, 0.5, 4.0, 3.0]), // 2x magnification
    ];
    for h_unit in unit_cases {
        let std_out = eval_spatial_fused(
            &img,
            w,
            h,
            &SpatialOp::Homography {
                h: h_unit,
                rect: [0, w as u32, 0, h as u32],
                opacity: 1.0,
                valid: true,
                full_rect: true,
            },
            &[],
        );
        let ewa_out = eval_spatial_fused(
            &img,
            w,
            h,
            &SpatialOp::HomographyEwa {
                h: h_unit,
                rect: [0, w as u32, 0, h as u32],
                opacity: 1.0,
                valid: true,
                full_rect: true,
            },
            &[],
        );
        assert_eq!(
            ewa_out, std_out,
            "EWA must match standard bilinear bit-for-bit at unit/magnifying scale"
        );
    }

    // 3. Anisotropic 5x horizontal minification of a 1-px vertical stripe pattern: EWA suppresses
    //    aliasing energy dramatically compared to single-tap bilinear while preserving DC average
    //    and constant premultiplied color.
    let (sw, sh) = (128, 32);
    let stripes: Vec<[f32; 4]> = (0..sw * sh)
        .map(|i| {
            let v = if (i % sw) % 2 == 0 { 1.0 } else { 0.0 };
            [v, v, v, 1.0]
        })
        .collect();
    // Minify horizontally by 4.37x (incommensurate with 2-px stripe period -> strong bilinear moire).
    let aniso = Homography3::from_affine([4.37, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let bil = eval_spatial_fused(
        &stripes,
        sw,
        sh,
        &SpatialOp::Homography {
            h: aniso,
            rect: [0, 24, 0, sh as u32],
            opacity: 1.0,
            valid: true,
            full_rect: false,
        },
        &[],
    );
    let ewa = eval_spatial_fused(
        &stripes,
        sw,
        sh,
        &SpatialOp::HomographyEwa {
            h: aniso,
            rect: [0, 24, 0, sh as u32],
            opacity: 1.0,
            valid: true,
            full_rect: false,
        },
        &[],
    );
    let interior_var = |buf: &[[f32; 4]]| {
        let mut vals = Vec::new();
        for y in 4..(sh - 4) {
            for x in 3..21 {
                vals.push(buf[y * sw + x][0]);
            }
        }
        let mean = vals.iter().sum::<f32>() / vals.len() as f32;
        let var = vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / vals.len() as f32;
        (mean, var)
    };
    let (bil_mean, bil_var) = interior_var(&bil);
    let (ewa_mean, ewa_var) = interior_var(&ewa);
    assert!(
        (ewa_mean - 0.5).abs() < 0.03 && (bil_mean - 0.5).abs() < 0.1,
        "DC mean drifted: ewa={ewa_mean}, bil={bil_mean}"
    );
    assert!(
        ewa_var < bil_var * 0.25,
        "expected EWA to cut moire variance by >4x: ewa_var={ewa_var:.5}, bil_var={bil_var:.5}"
    );

    // 4. Verify `compile_spatial` emits valid WGSL for `HomographyEwa` fused with color grading.
    let sig = SpatialSignature {
        entry: SpatialEntry::HomographyEwa,
        tail: vec![kerf_kernel::fusion::OpKind::Gamma],
    };
    let shader = compile_spatial(&sig);
    assert!(shader.wgsl.contains("fn sample_ewa("));
    assert!(shader.wgsl.contains("fn fused("));
}

#[test]
fn color_basic_fuses_in_egraph_and_ewa_homography_composes_in_pgl3() {
    use kerf_kernel::egraph::{optimize_pipeline, EGraphLimits, Homography3, PipelineStage};
    use kerf_kernel::spatial::SpatialOp;

    // 1. Full `PixelOp::ColorBasic` (exposure + eq + balance + vibrance) fuses with adjacent
    //    sRGB grade ops, cancels internal color-gauge round-trips, and matches sequential eval.
    let chain = vec![
        PixelOp::BrightnessContrast { br: 0.08, co: 1.15 },
        PixelOp::ColorBasic {
            exposure: 0.35,
            gain: 0.35_f32.exp2(),
            contrast: 1.12,
            brightness: -0.04,
            saturation: 0.85,
            gamma: 1.05,
            shadows: [0.08, -0.03, -0.05],
            highlights: 0.06,
            vibrance: 0.25,
        },
        PixelOp::Levels {
            ib: 0.02,
            iw: 0.96,
            ob: 0.01,
            ow: 0.99,
            g: 0.92,
        },
    ];
    let kinds: Vec<OpKind> = chain.iter().map(PixelOp::kind).collect();
    let compiled = compile_fused(&kinds);
    assert!(
        compiled.stats.gauge_cancellations >= 6,
        "expected >= 6 gauge cancellations across ColorBasic chain, got {:?}",
        compiled.stats
    );
    let sample = [0.24_f32, 0.41, 0.19, 0.85];
    let fused_px = eval_fused(sample, &chain);
    let mut seq_px = sample;
    for op in &chain {
        seq_px = eval_fused(seq_px, std::slice::from_ref(op));
    }
    for c in 0..4 {
        assert!(
            (fused_px[c] - seq_px[c]).abs() < 1e-5,
            "ColorBasic fused mismatch ch {c}: fused={} seq={}",
            fused_px[c],
            seq_px[c]
        );
    }

    // 2. Non-clipping affine EQ ColorBasic folds into a single sRGB ColorMatrix4 inside E-Graph.
    let affine_basic = PipelineStage::Pixel(PixelOp::ColorBasic {
        exposure: 0.0,
        gain: 1.0,
        contrast: 0.9,
        brightness: 0.0,
        saturation: 0.8,
        gamma: 1.0,
        shadows: [0.0; 3],
        highlights: 0.0,
        vibrance: 0.0,
    });
    let (_, mat_stats) = optimize_pipeline(
        &[
            affine_basic,
            PipelineStage::Pixel(PixelOp::BrightnessContrast { br: 0.02, co: 1.05 }),
        ],
        EGraphLimits::default(),
    );
    assert!(
        mat_stats.matrices_folded >= 1,
        "expected affine ColorBasic + BrightnessContrast to fold in E-Graph: {mat_stats:?}"
    );

    // 3. Adjacent `HomographyEwa` stages compose into a single `HomographyEwa` via PGL(3) when
    //    the outer mapping stays strictly inside the inner rect (+ 4 px EWA margin), and stay
    //    separate when the outer mapping reaches past the inner clipping boundary.
    let h1 = Homography3::from_affine([2.0, 0.0, 0.0, 1.5, 4.0, 2.0]);
    let h2_interior = Homography3::from_affine([0.5, 0.04, -0.04, 0.5, 16.0, 16.0]);
    let (ewa_stages, _) = optimize_pipeline(
        &[
            PipelineStage::Spatial(SpatialOp::HomographyEwa {
                h: h1,
                rect: [0, 64, 0, 64],
                opacity: 1.0,
                valid: true,
                full_rect: true,
            }),
            PipelineStage::Spatial(SpatialOp::HomographyEwa {
                h: h2_interior,
                rect: [0, 64, 0, 64],
                opacity: 0.8,
                valid: true,
                full_rect: true,
            }),
        ],
        EGraphLimits::default(),
    );
    assert_eq!(ewa_stages.len(), 1, "expected PGL(3) EWA composition");
    assert!(
        matches!(
            ewa_stages[0],
            PipelineStage::Spatial(SpatialOp::HomographyEwa { .. })
        ),
        "composed stage must retain HomographyEwa: {:?}",
        ewa_stages[0]
    );
    let h2_outside = Homography3::from_affine([1.5, 0.25, -0.1, 2.0, -3.0, 5.0]);
    let (guarded_stages, _) = optimize_pipeline(
        &[
            PipelineStage::Spatial(SpatialOp::HomographyEwa {
                h: h1,
                rect: [0, 64, 0, 64],
                opacity: 1.0,
                valid: true,
                full_rect: true,
            }),
            PipelineStage::Spatial(SpatialOp::HomographyEwa {
                h: h2_outside,
                rect: [0, 64, 0, 64],
                opacity: 0.8,
                valid: true,
                full_rect: true,
            }),
        ],
        EGraphLimits::default(),
    );
    assert_eq!(
        guarded_stages.len(),
        2,
        "boundary-crossing EWA homographies must not compose"
    );
}
