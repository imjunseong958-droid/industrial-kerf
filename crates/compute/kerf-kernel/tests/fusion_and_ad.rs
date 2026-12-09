//! Tests for `kerf-kernel`'s SSA graph IR, color-gauge cancellation, forward-mode AD (`Dual`),
//! the sliced-OT auto-grade, and the EWA pullback metric.

use kerf_kernel::autograde::asc_cdl_srgb;
use kerf_kernel::dual::{derivative, gradient, jacobian, Dual, Jet};
use kerf_kernel::ir::Graph;
use kerf_kernel::Num;

/// Every rule of [`Num`], the kinks of `abs`, `min`, `max`, `floor` and the branches of `pow`
/// included, on four inputs.
fn every_rule<N: Num>(v: [N; 4]) -> N {
    let [a, b, c, d] = v;
    let grade = asc_cdl_srgb([a, b, c], [d, b, a], [c, a, d], [b, d, c], a + d);
    let curve = (a.pow(2.2) + b.pow(0.5) + c.pow(1.0) + d.pow(0.0)).powf(b.abs() + N::lit(0.3));
    let wave = (a.sin() * b.cos() + c.tan())
        .atan2(d - a)
        .hypot(a.exp().ln() + b.log10());
    let grid =
        (a * N::lit(7.3)).fract() + (b * N::lit(3.1)).floor() + c.rem_euclid(d + N::lit(1.7));
    let pick = a.min(b).max(c.clamp(N::lit(-0.2), N::lit(0.4))) + d.hash21(a);
    let [branch] = a.if_at_most(b, || [a / b], || [b * a]);
    let [strict] = c.if_less(d, || [c.sqrt()], || [d.srgb_to_linear()]);
    grade[0] * grade[1] - grade[2] + curve / (wave + N::lit(2.0)) + grid * pick + branch - strict
}

/// Bit for bit, or both NaN: Rust leaves the sign and payload of a NaN unspecified (RFC 3514),
/// so two evaluations of one expression may give NaNs that differ in their bits.
fn same(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

/// A jet's lane `j` is the [`Dual`] seeded on input `j`, bit for bit: one ten-lane pass is the
/// ten single-direction passes it replaces, through every [`Num`] rule and the auto-grade's CDL.
#[test]
fn a_jet_pass_is_its_dual_passes_bit_for_bit() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut unit = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    for trial in 0..2_000 {
        // Inputs in and out of `[0, 1]`, with exact zeros and ties some of the time.
        let mut at: [f32; 4] = std::array::from_fn(|_| unit() * 2.4 - 0.7);
        if trial % 7 == 0 {
            at[1] = at[0];
        }
        if trial % 11 == 0 {
            at[2] = 0.0;
        }
        let jet = every_rule(std::array::from_fn(|i| Jet::<4>::variable(at[i], i)));
        for axis in 0..4 {
            let dual = every_rule(std::array::from_fn(|i| {
                if i == axis {
                    Dual::variable(at[i])
                } else {
                    Dual::constant(at[i])
                }
            }));
            assert!(same(dual.value, jet.value), "{at:?}");
            assert!(same(dual.deriv, jet.grad[axis]), "{at:?} axis {axis}");
        }
    }

    // The auto-grade's shape: ten parameters, three channels, one pass.
    let theta = [1.2f32, 0.9, 1.1, 0.03, -0.02, 0.01, 1.3, 0.8, 1.05, 1.2];
    for e in [[0.28f32, 0.42, 0.19], [0.0, 1.0, 0.5], [0.9, 0.05, 0.6]] {
        let grade = |p: [Jet<10>; 10]| {
            let lit = |x: f32| Jet::<10>::constant(x);
            asc_cdl_srgb(
                e.map(lit),
                [p[0], p[1], p[2]],
                [p[3], p[4], p[5]],
                [p[6], p[7], p[8]],
                p[9],
            )
        };
        let jets = grade(std::array::from_fn(|j| Jet::variable(theta[j], j)));
        let duals = |col: usize| {
            asc_cdl_srgb(
                e.map(Dual::constant),
                [0, 1, 2].map(|j| {
                    if j == col {
                        Dual::variable(theta[j])
                    } else {
                        Dual::constant(theta[j])
                    }
                }),
                [3, 4, 5].map(|j| {
                    if j == col {
                        Dual::variable(theta[j])
                    } else {
                        Dual::constant(theta[j])
                    }
                }),
                [6, 7, 8].map(|j| {
                    if j == col {
                        Dual::variable(theta[j])
                    } else {
                        Dual::constant(theta[j])
                    }
                }),
                if col == 9 {
                    Dual::variable(theta[9])
                } else {
                    Dual::constant(theta[9])
                },
            )
        };
        for col in 0..10 {
            let out = duals(col);
            for ch in 0..3 {
                assert!(same(out[ch].value, jets[ch].value));
                assert!(same(out[ch].deriv, jets[ch].grad[col]), "{e:?} col {col}");
            }
        }
    }
}

#[test]
fn ssa_graph_simplifies_algebra_and_cancels_color_gauge_round_trips() {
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

    // Jacobian of the ASC CDL w.r.t. its sRGB input channels.
    let (slope, offset, power, sat) = (
        [1.05f32, 0.98, 1.02],
        [0.01, -0.01, 0.02],
        [1.1, 0.95, 1.05],
        1.1,
    );
    let cdl_f = |c: [f32; 3]| asc_cdl_srgb(c, slope, offset, power, sat);
    let cdl_d = |c: [Dual; 3]| {
        asc_cdl_srgb(
            c,
            slope.map(Dual::constant),
            offset.map(Dual::constant),
            power.map(Dual::constant),
            Dual::constant(sat),
        )
    };
    let at = [0.28f32, 0.42, 0.19];
    let (vals, jac) = jacobian(cdl_d, at);
    let ref_out = cdl_f(at);
    for c in 0..3 {
        assert!((vals[c] - ref_out[c]).abs() < 1e-6);
    }
    for col in 0..3 {
        let mut p_plus = at;
        let mut p_minus = at;
        p_plus[col] += eps;
        p_minus[col] -= eps;
        let (o_plus, o_minus) = (cdl_f(p_plus), cdl_f(p_minus));
        for row in 0..3 {
            let fd = (o_plus[row] - o_minus[row]) / (2.0 * eps);
            assert!(
                (jac[row][col] - fd).abs() < 5e-3,
                "asc_cdl_srgb J[{row}][{col}]: dual={} fd={fd}",
                jac[row][col]
            );
        }
    }

    // Gradient of a loss through the ASC CDL.
    let loss = |c: [Dual; 3]| -> Dual {
        let out = cdl_d(c);
        let target = [Dual::lit(0.5), Dual::lit(0.4), Dual::lit(0.3)];
        (out[0] - target[0]).pow(2.0)
            + (out[1] - target[1]).pow(2.0)
            + (out[2] - target[2]).pow(2.0)
    };
    let loss_f = |c: [f32; 3]| -> f32 {
        let out = cdl_f(c);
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
            "cdl loss grad[{k}]: dual={} fd={fd}",
            grad[k]
        );
    }
}

#[test]
fn sliced_ot_autograde_recovers_chromatic_cdl_on_unpaired_clouds() {
    use kerf_kernel::autograde::{extract_srgb_samples, solve_cdl_match_sliced_ot, CdlGrade};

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

    // Measure actual per-pixel 3D sRGB RMS against ground-truth graded pixels.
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
    assert!(
        ot_err < 0.015,
        "expected Sliced OT per-pixel sRGB RMS < 0.015, got {ot_err:.4}"
    );

    // Sample extractor skips transparent pixels and caps sample count cleanly.
    let mut mixed = src_rgba.clone();
    mixed.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 10]);
    let samples = extract_srgb_samples(&mixed, 64);
    assert_eq!(samples.len(), 64);
}

#[test]
fn pullback_metric_is_the_eigensystem_of_jt_j_and_stays_finite_when_prescaled() {
    use kerf_kernel::spatial::PullbackMetric;

    // 1. The metric of a projective map's `Dual` forward-mode Jacobian is `G = J^T J`, and
    //    `v_max` is its eigenvector for `lambda_max`.
    let m = [[3.2f32, 0.7, 4.0], [-0.4, 1.4, 2.5], [0.004, -0.002, 1.0]];
    let map = |[dx, dy]: [Dual; 2]| {
        let c = Dual::constant;
        let w = c(m[2][0]) * dx + c(m[2][1]) * dy + c(m[2][2]);
        let u = (c(m[0][0]) * dx + c(m[0][1]) * dy + c(m[0][2])) / w;
        let v = (c(m[1][0]) * dx + c(m[1][1]) * dy + c(m[1][2])) / w;
        [u, v]
    };
    for (x, y) in [(5.5f32, 7.5f32), (24.5, 19.5), (41.5, 33.5)] {
        let dx = map([Dual::variable(x), Dual::constant(y)]);
        let dy = map([Dual::constant(x), Dual::variable(y)]);
        let j = [[dx[0].deriv, dy[0].deriv], [dx[1].deriv, dy[1].deriv]];
        let metric = PullbackMetric::from_jacobian(j);
        let [[ux, uy], [vx, vy]] = j;
        assert!((metric.a - (ux * ux + vx * vx)).abs() < 1e-4);
        assert!((metric.b - (ux * uy + vx * vy)).abs() < 1e-4);
        assert!((metric.c - (uy * uy + vy * vy)).abs() < 1e-4);
        let gx = metric.a * metric.v_max[0] + metric.b * metric.v_max[1];
        let gy = metric.b * metric.v_max[0] + metric.c * metric.v_max[1];
        assert!((gx - metric.lambda_max * metric.v_max[0]).abs() < 1e-3);
        assert!((gy - metric.lambda_max * metric.v_max[1]).abs() < 1e-3);
    }

    // 2. Prescaling keeps PullbackMetric finite, unit-length v_max, and scale-invariant across
    //    extreme Jacobians (`1e-5` up to `1e20`) where naive `j^4` overflows `f32::MAX`.
    for j in [
        [[4e9f32, 4e9], [0.0, 0.0]],
        [[1e10, 1e10], [0.0, 0.0]],
        [[1e20, 0.0], [0.0, 1e20]],
        [[1e-5, 1e-5], [0.0, 0.0]],
    ] {
        let m = PullbackMetric::from_jacobian(j);
        let vn = m.v_max[0].hypot(m.v_max[1]);
        assert!((vn - 1.0).abs() < 1e-5, "j={j:?} v_max={:?}", m.v_max);
        assert!(m.major_uv[0].is_finite() && m.major_uv[1].is_finite());
        assert!(m.minor_uv[0].is_finite() && m.minor_uv[1].is_finite());
        assert!(m.anisotropy.is_finite());
    }
    let tiny = PullbackMetric::from_jacobian([[1e-5, 1e-5], [0.0, 0.0]]);
    assert!(
        (tiny.v_max[0].abs() - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4,
        "expected diagonal eigenvector at 1e-5, got {:?}",
        tiny.v_max
    );
    let huge = PullbackMetric::from_jacobian([[1e20, 0.0], [0.0, 1e20]]);
    assert!(!huge.is_unit_or_magnifying());
}

#[test]
fn spatial_ewa_is_kerf_raster_ewa() {
    use kerf_kernel::spatial as old;
    use kerf_raster::ewa as new;
    let same = |a: &old::PullbackMetric, b: &new::PullbackMetric| {
        [
            a.a,
            a.b,
            a.c,
            a.lambda_max,
            a.lambda_min,
            a.mip_level,
            a.anisotropy,
        ]
        .iter()
        .chain(&a.v_max)
        .chain(&a.major_uv)
        .chain(&a.minor_uv)
        .map(|v| v.to_bits())
        .eq([
            b.a,
            b.b,
            b.c,
            b.lambda_max,
            b.lambda_min,
            b.mip_level,
            b.anisotropy,
        ]
        .iter()
        .chain(&b.v_max)
        .chain(&b.major_uv)
        .chain(&b.minor_uv)
        .map(|v| v.to_bits()))
    };
    assert_eq!(old::EWA_MAX_ANISOTROPY, new::EWA_MAX_ANISOTROPY);
    for k in 0..20_000u32 {
        let n = |i: u32| kerf_raster::hash_noise(k, i, 23);
        let e = |i: u32| (n(i) - 0.5) * (n(i + 50) * 40.0 - 24.0).exp2();
        let mut j = [[e(0), e(1)], [e(2), e(3)]];
        match k % 50 {
            0 => j[1] = [0.0, 0.0],
            1 => j[0][1] = f32::NAN,
            2 => j = [[0.0; 2]; 2],
            3 => j = [[e(0), 0.0], [0.0, e(0)]],
            _ => {}
        }
        let (a, b) = (
            old::PullbackMetric::from_jacobian(j),
            new::PullbackMetric::from_jacobian(j),
        );
        assert!(same(&a, &b), "{j:?}");
        let (uu, vv) = (n(10) * 64.0, n(11) * 48.0);
        // A tap reads a hashed field and rejects some samples, as a depth test would.
        let tap = |px: f32, py: f32, ti: f32, tj: f32| {
            let h = kerf_raster::hash_noise(px.to_bits(), py.to_bits(), 3);
            (h > 0.2).then_some([f64::from(h), f64::from(ti), f64::from(tj)])
        };
        let (sa, sb) = (
            old::sample_ewa_taps(uu, vv, &a, tap),
            new::sample_ewa_taps(uu, vv, &b, tap),
        );
        assert_eq!(
            sa.map(|s| s.map(f64::to_bits)),
            sb.map(|s| s.map(f64::to_bits))
        );
    }
}
