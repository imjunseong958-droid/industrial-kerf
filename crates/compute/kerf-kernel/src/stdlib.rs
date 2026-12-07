//! Programmable Kernel Standard Library.
//!
//! Canonical camera optics, 3D AOV effects, color grades, stylizers, and binary transitions
//! written purely in the Kerf Kernel DSL ([`crate::program`]). Each entry compiles through the
//! same E-Graph SSA pipeline to CPU (`f32`), Forward-Mode AD (`Dual`), and OpenCL-safe WGSL.

/// What a standard-library kernel is intended for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StdlibKind {
    /// Camera-attached 3D AOV optical filter (`depth`, `normal`, `velocity`, lens optics).
    Optics,
    /// Pointwise or spatial clip/camera grade or stylizer.
    Effect,
    /// Binary transition mixing outgoing `a` and incoming `b` by progress `u`.
    Transition,
}

/// One standard-library kernel written in Kerf Kernel DSL.
#[derive(Clone, Copy, Debug)]
pub struct StdlibKernel {
    pub id: &'static str,
    pub kind: StdlibKind,
    pub summary: &'static str,
    /// Default parameter values `[p0..p7]` when used with `kernel.fx` / `kernel.transition`.
    pub defaults: [f32; 8],
    pub code: &'static str,
}

/// Look up a standard-library kernel by id (e.g. `"optics.depth_fog"` or `"transition.radial_wave"`).
pub fn get(id: &str) -> Option<&'static StdlibKernel> {
    ALL.iter().find(|k| k.id == id)
}

/// All standard-library kernels written in Kerf Kernel DSL.
pub const ALL: &[StdlibKernel] = &[
    // ----------------------------------------------------------------- Camera Optics & 3D AOVs
    StdlibKernel {
        id: "optics.chromatic",
        kind: StdlibKind::Optics,
        summary: "Radial lens chromatic aberration (p0=strength, p1=edge_power).",
        defaults: [1.0, 1.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let d = uv - vec2(0.5, 0.5);
let r = length(d);
let shift = d * pow(max(r, 1e-5), max(p1, 0.25)) * (p0 * 0.015);
let rr = sample(color, uv + shift).x;
let gg = sample(color, uv).y;
let bb = sample(color, uv - shift).z;
let aa = sample(color, uv).w;
vec4(rr, gg, bb, aa)
"#,
    },
    StdlibKernel {
        id: "optics.depth_fog",
        kind: StdlibKind::Optics,
        summary: "Atmospheric 3D depth fog using the camera Depth AOV (p0=density, p1=near_cut, c0=fog_color).",
        defaults: [0.85, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let z = depth(uv);
let far = clamp(1.0 - z - p1, 0.0, 1.0);
let fog = 1.0 - exp(-far * max(p0, 0.0) * 3.0);
let col = mix(color.xyz, c0.xyz, fog);
vec4(col, color.w)
"#,
    },
    StdlibKernel {
        id: "optics.depth_dof",
        kind: StdlibKind::Optics,
        summary: "Depth-aware circular bokeh DOF reading the camera Depth AOV (p0=focus_nearness, p1=aperture_blur).",
        defaults: [0.5, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let z = depth(uv);
let coc = abs(z - p0) * p1 * 0.025;
let acc = for i in 0..8 (sum = sample(color, uv)) {
    let ang = float(i) * (tau / 8.0);
    let off = vec2(cos(ang), sin(ang)) * coc;
    sum + sample(color, uv + off)
};
acc / 9.0
"#,
    },
    StdlibKernel {
        id: "optics.velocity_blur",
        kind: StdlibKind::Optics,
        summary: "Camera/object motion blur driven by the 3D Velocity AOV (p0=shutter_scale).",
        defaults: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let v = velocity(uv) * p0;
let acc = for i in -3..4 (sum = vec4(0.0, 0.0, 0.0, 0.0)) {
    sum + sample(color, uv + v * (float(i) / 6.0))
};
acc / 7.0
"#,
    },
    StdlibKernel {
        id: "optics.normal_relight",
        kind: StdlibKind::Optics,
        summary: "Screen-space 3D key relighting using the Normals AOV (p0=lx, p1=ly, p2=lz, p3=intensity, c0=light_color).",
        defaults: [0.6, -0.5, 0.8, 0.65, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let n = normalize(normal(uv));
let ldir = normalize(vec3(p0, p1, max(p2, 0.1)));
let ndl = max(dot(n, ldir), 0.0);
let rim = pow(clamp(1.0 - max(n.z, 0.0), 0.0, 1.0), 2.0) * 0.35;
let lit = color.xyz * (vec3(1.0) + c0.xyz * ((ndl + rim) * p3));
vec4(lit, color.w)
"#,
    },
    StdlibKernel {
        id: "optics.depth_edge",
        kind: StdlibKind::Optics,
        summary: "3D geometric ink contour from Depth + Normal discontinuities (p0=threshold, p1=width_px, c0=ink_color).",
        defaults: [0.06, 1.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let step_uv = vec2(max(p1, 0.5), max(p1, 0.5)) / size;
let zc = depth(uv);
let zx = abs(depth(uv + vec2(step_uv.x, 0.0)) - zc);
let zy = abs(depth(uv + vec2(0.0, step_uv.y)) - zc);
let nc = normal(uv);
let nx = length(normal(uv + vec2(step_uv.x, 0.0)) - nc);
let ny = length(normal(uv + vec2(0.0, step_uv.y)) - nc);
let edge = smoothstep(p0 * 0.5, p0 * 1.5, zx + zy + (nx + ny) * 0.18);
vec4(mix(color.xyz, c0.xyz, edge), color.w)
"#,
    },
    StdlibKernel {
        id: "optics.lens_distort",
        kind: StdlibKind::Optics,
        summary: "Brown-Conrady radial barrel/pincushion lens distortion (p0=k1, p1=k2).",
        defaults: [0.18, 0.04, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let d = uv - vec2(0.5, 0.5);
let r2 = dot(d, d);
let scale = 1.0 + p0 * r2 + p1 * r2 * r2;
sample(color, vec2(0.5, 0.5) + d * scale)
"#,
    },
    StdlibKernel {
        id: "optics.film_halation",
        kind: StdlibKind::Optics,
        summary: "Warm red-orange cinema film halation bloom around bright highlights (p0=threshold, p1=strength, p2=radius).",
        defaults: [0.8, 0.45, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let rad = max(p2, 0.1) * 0.012;
let glow = for i in 0..8 (acc = vec3(0.0)) {
    let ang = float(i) * (tau / 8.0);
    let s = sample(color, uv + vec2(cos(ang), sin(ang)) * rad).xyz;
    let hi = max(s - vec3(p0), vec3(0.0));
    acc + hi
};
let halo = (glow / 8.0) * vec3(1.0, 0.38, 0.12) * p1;
vec4(color.xyz + halo, color.w)
"#,
    },
    StdlibKernel {
        id: "optics.anamorphic_flare",
        kind: StdlibKind::Optics,
        summary: "Horizontal anamorphic cinema lens streak (p0=threshold, p1=intensity, p2=spread, c0=streak_tint).",
        defaults: [0.85, 0.5, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let spread = max(p2, 0.1) * 0.04;
let streak = for i in -4..5 (acc = vec3(0.0)) {
    let w = 1.0 - abs(float(i)) / 5.0;
    let s = sample(color, uv + vec2(float(i) * spread * 0.25, 0.0)).xyz;
    acc + max(s - vec3(p0), vec3(0.0)) * w
};
vec4(color.xyz + (streak / 5.0) * c0.xyz * p1, color.w)
"#,
    },
    // ----------------------------------------------------------------- Pointwise Grades & Stylize
    StdlibKernel {
        id: "grade.exposure",
        kind: StdlibKind::Effect,
        summary: "Linear-light exposure & saturation grade (p0=stops, p1=saturation).",
        defaults: [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let gain = pow(2.0, p0);
let c = color.xyz * gain;
let y = luma(c);
vec4(mix(vec3(y), c, max(p1, 0.0)), color.w)
"#,
    },
    StdlibKernel {
        id: "grade.filmic",
        kind: StdlibKind::Effect,
        summary: "ACES-inspired filmic shoulder tone curve with shadow lift and contrast (p0=exposure, p1=contrast, p2=saturation).",
        defaults: [0.0, 1.1, 1.05, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let x = max(color.xyz * pow(2.0, p0), vec3(0.0));
let aces = (x * (x * 2.51 + vec3(0.03))) / (x * (x * 2.43 + vec3(0.59)) + vec3(0.14));
let s = lin_to_srgb(clamp(aces, vec3(0.0), vec3(1.0)));
let ctr = clamp((s - vec3(0.5)) * max(p1, 0.1) + vec3(0.5), vec3(0.0), vec3(1.0));
let lin = srgb_to_lin(ctr);
let y = luma(lin);
vec4(mix(vec3(y), lin, max(p2, 0.0)), color.w)
"#,
    },
    StdlibKernel {
        id: "grade.teal_orange",
        kind: StdlibKind::Effect,
        summary: "Split-tone cinema teal shadows / warm amber highlights (p0=strength).",
        defaults: [0.55, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let y = clamp(luma(color.xyz), 0.0, 1.0);
let shadow_tint = vec3(0.75, 0.96, 1.08);
let hi_tint = vec3(1.12, 1.0, 0.84);
let split = mix(shadow_tint, hi_tint, smoothstep(0.15, 0.85, y));
vec4(mix(color.xyz, color.xyz * split, clamp(p0, 0.0, 1.0)), color.w)
"#,
    },
    StdlibKernel {
        id: "grade.vignette",
        kind: StdlibKind::Effect,
        summary: "Smooth physical cos^4 optical lens vignetting (p0=strength, p1=softness).",
        defaults: [0.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let d = uv - vec2(0.5, 0.5);
let r2 = dot(d, d) * 2.2;
let falloff = pow(clamp(1.0 - r2 * max(p0, 0.0), 0.0, 1.0), 1.0 + max(p1, 0.0) * 2.0);
vec4(color.xyz * falloff, color.w)
"#,
    },
    StdlibKernel {
        id: "grade.mono_silver",
        kind: StdlibKind::Effect,
        summary: "High-contrast silver-gelatin monochrome with subtle film grain (p0=contrast, p1=grain).",
        defaults: [1.25, 0.03, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let y = lin_to_srgb(clamp(luma(color.xyz), 0.0, 1.0));
let g = (hash21(uv * 512.0 + vec2(time * 13.7, time * 7.3)) - 0.5) * p1;
let c = clamp((y - 0.5) * max(p0, 0.1) + 0.5 + g, 0.0, 1.0);
let lin = srgb_to_lin(c);
vec4(vec3(lin), color.w)
"#,
    },
    StdlibKernel {
        id: "stylize.duotone",
        kind: StdlibKind::Effect,
        summary: "Luminance duotone mapping between c1 (shadows) and c0 (highlights) (p0=contrast).",
        defaults: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let y = clamp(pow(max(luma(color.xyz), 0.0), max(p0, 0.1)), 0.0, 1.0);
vec4(mix(c1.xyz, c0.xyz, y), color.w)
"#,
    },
    StdlibKernel {
        id: "stylize.scanlines",
        kind: StdlibKind::Effect,
        summary: "CRT horizontal scanlines with subtle RGB phosphor shimmer (p0=density, p1=strength).",
        defaults: [180.0, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let line = 0.5 + 0.5 * sin(uv.y * max(p0, 10.0) * tau);
let mask = 1.0 - p1 * (1.0 - line);
vec4(color.xyz * mask, color.w)
"#,
    },
    StdlibKernel {
        id: "stylize.glitch",
        kind: StdlibKind::Effect,
        summary: "Deterministic time/audio-reactive horizontal RGB slice glitch (p0=strength, p1=bands).",
        defaults: [0.35, 18.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let band = floor(uv.y * max(p1, 2.0));
let n = hash21(vec2(band, floor(time * 12.0)));
let trigger = step(0.65, n);
let shift = (n - 0.5) * 0.08 * p0 * trigger * (1.0 + onset);
let r = sample(color, vec2(uv.x + shift, uv.y)).x;
let g = sample(color, uv).y;
let b = sample(color, vec2(uv.x - shift, uv.y)).z;
vec4(r, g, b, color.w)
"#,
    },
    // ----------------------------------------------------------------- Binary Transitions
    StdlibKernel {
        id: "transition.dissolve",
        kind: StdlibKind::Transition,
        summary: "Smooth linear-light cross dissolve between a and b.",
        defaults: [0.0; 8],
        code: r#"
mix(sample(a, uv), sample(b, uv), smoothstep(0.0, 1.0, u))
"#,
    },
    StdlibKernel {
        id: "transition.luma_wipe",
        kind: StdlibKind::Transition,
        summary: "Luminance-keyed reveal of b through a's brightness map (p0=softness).",
        defaults: [0.18, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let ca = sample(a, uv);
let cb = sample(b, uv);
let lum = clamp(lin_to_srgb(clamp(luma(ca.xyz), 0.0, 1.0)), 0.0, 1.0);
let s = max(p0, 0.01);
let m = smoothstep(u * (1.0 + s) - s, u * (1.0 + s), lum);
mix(cb, ca, m)
"#,
    },
    StdlibKernel {
        id: "transition.radial_wave",
        kind: StdlibKind::Transition,
        summary: "Refractive concentric ripple transition from frame center (p0=frequency, p1=amplitude).",
        defaults: [22.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let d = uv - vec2(0.5, 0.5);
let r = length(d);
let env = sin(u * pi);
let wave = sin(r * max(p0, 1.0) - u * 10.0) * 0.025 * p1 * env;
let dir = d / max(r, 1e-4);
let ca = sample(a, uv + dir * wave);
let cb = sample(b, uv - dir * wave);
let m = smoothstep(u - 0.12, u + 0.12, r / 0.72);
mix(cb, ca, m)
"#,
    },
    StdlibKernel {
        id: "transition.chromatic_dissolve",
        kind: StdlibKind::Transition,
        summary: "Prism RGB split zoom dissolve peaking at the cut midpoint (p0=spread).",
        defaults: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let env = sin(u * pi);
let d = (uv - vec2(0.5, 0.5)) * (0.03 * p0 * env);
let ca = vec4(
    sample(a, uv + d).x,
    sample(a, uv).y,
    sample(a, uv - d).z,
    sample(a, uv).w
);
let cb = vec4(
    sample(b, uv - d).x,
    sample(b, uv).y,
    sample(b, uv + d).z,
    sample(b, uv).w
);
mix(ca, cb, smoothstep(0.0, 1.0, u))
"#,
    },
    StdlibKernel {
        id: "transition.whip_blur",
        kind: StdlibKind::Transition,
        summary: "Directional whip-pan slide with integrated motion blur (p0=blur_strength).",
        defaults: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let t = smoothstep(0.0, 1.0, u);
let speed = sin(u * pi) * 0.04 * max(p0, 0.0);
let acc = for i in -2..3 (sum = vec4(0.0)) {
    let shift = float(i) * speed * 0.25;
    let x = uv.x + t + shift;
    let sample_px = if x < 1.0 {
        sample(a, vec2(x, uv.y))
    } else {
        sample(b, vec2(x - 1.0, uv.y))
    };
    sum + sample_px
};
acc / 5.0
"#,
    },
    StdlibKernel {
        id: "transition.glitch_cut",
        kind: StdlibKind::Transition,
        summary: "Digital horizontal RGB block-tear transition (p0=bands, p1=displacement).",
        defaults: [20.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let env = sin(u * pi);
let row = floor(uv.y * max(p0, 2.0));
let h = hash21(vec2(row, floor(u * 16.0)));
let dx = (h - 0.5) * 0.14 * p1 * env;
let ca = vec4(
    sample(a, vec2(uv.x + dx, uv.y)).x,
    sample(a, uv).y,
    sample(a, vec2(uv.x - dx, uv.y)).z,
    sample(a, uv).w
);
let cb = vec4(
    sample(b, vec2(uv.x - dx, uv.y)).x,
    sample(b, uv).y,
    sample(b, vec2(uv.x + dx, uv.y)).z,
    sample(b, uv).w
);
let pick = step(h, u);
mix(ca, cb, pick)
"#,
    },
    StdlibKernel {
        id: "transition.iris_reveal",
        kind: StdlibKind::Transition,
        summary: "Soft circular iris reveal from center (p0=softness).",
        defaults: [0.08, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let r = length((uv - vec2(0.5, 0.5)) * vec2(size.x / max(size.y, 1.0), 1.0));
let edge = u * 1.1;
let s = max(p0, 0.005);
let m = smoothstep(edge - s, edge + s, r);
mix(sample(b, uv), sample(a, uv), m)
"#,
    },
    StdlibKernel {
        id: "transition.burn_edge",
        kind: StdlibKind::Transition,
        summary: "Glowing ember burn-through transition (p0=softness, c0=ember_color).",
        defaults: [0.16, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        code: r#"
let ca = sample(a, uv);
let cb = sample(b, uv);
let n = 0.5 * luma(ca.xyz) + 0.5 * hash21(floor(uv * 24.0));
let s = max(p0, 0.02);
let m = smoothstep(u - s, u + s, n);
let rim = exp(-pow((n - u) / (s * 0.6), 2.0)) * sin(u * pi);
let base = mix(cb, ca, m);
vec4(base.xyz + c0.xyz * (rim * 1.8), base.w)
"#,
    },
];
