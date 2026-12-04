//! Declarative parametric 3D asset presets for inline `Step::Synth` lines inside `project.kerf`.
//!
//! Enables single-file `.kerf` video authoring without external Python generators or standalone
//! JSON spec files:
//!
//! ```text
//! media actor path="assets/actor.glb" rate=30 dur=1f
//!   synth kind=character height=1.64 hair=ponytail hair_color=#a86c56 eyes=#34b868 outfit=blazer ...
//! ```

use std::collections::BTreeMap;
use std::f64::consts::TAU;

use crate::analysis::synth::{
    humanoid_preset_pose, humanoid_preset_root_offset, validate_humanoid_pose_expr,
    HumanoidKeyframeSpec, LoftSection, PartShape, SynthPartSpec, SynthSceneSpec,
};
use crate::error::{EngineError, Result};

/// Compile a `Step::Synth` parameter map (`kind=character|chair|humanoid`) into a [`SynthSceneSpec`].
pub fn build_preset_spec(params: &BTreeMap<String, String>) -> Result<SynthSceneSpec> {
    let kind = params
        .get("kind")
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| {
            EngineError::msg("`synth` preset requires `kind=<character|chair|humanoid>`")
        })?;
    match kind.as_str() {
        "character" | "stylized" => build_stylized_character(params),
        "chair" => Ok(build_chair_preset(params)),
        "humanoid" => build_basic_humanoid(params),
        other => Err(EngineError::msg(format!(
            "unknown synth preset `kind={other}` (expected `character`, `chair`, or `humanoid`)"
        ))),
    }
}

fn param_str<'a>(params: &'a BTreeMap<String, String>, key: &str, default: &'a str) -> &'a str {
    params.get(key).map(String::as_str).unwrap_or(default)
}

fn param_f64(params: &BTreeMap<String, String>, key: &str, default: f64) -> f64 {
    params
        .get(key)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn part(name: impl Into<String>, shape: PartShape, color: &str) -> SynthPartSpec {
    SynthPartSpec {
        name: name.into(),
        shape,
        pos: [0.0; 3],
        rot: [0.0; 3],
        scale: [1.0; 3],
        color: Some(color.to_owned()),
        roughness: None,
        metallic: None,
        emissive: None,
        parent: None,
        contact: None,
        bone: None,
        hidden: false,
    }
}

fn bone_part(
    name: impl Into<String>,
    shape: PartShape,
    bone: &str,
    pos: [f64; 3],
    rot: [f64; 3],
    color: &str,
) -> SynthPartSpec {
    let mut p = part(name, shape, color);
    p.bone = Some(bone.to_owned());
    p.pos = pos;
    p.rot = rot;
    p
}

/// Bone-attached parametric Fourier tubular garment shell:
/// $\partial\{x : d_{\text{bone}}(x) \le r(s)(1 + a(s)\cos(k\theta))\}$ over $s \in [0, 1]$
/// mapping `y0..y1` in character-height units `h`. Generates any garment (pants, hakama, shorts,
/// pleated skirt, hoodie, kimono, cape, blindfold, armor) without hardcoded outfit enums.
#[expect(
    clippy::too_many_arguments,
    reason = "parametric tubular garment coordinates are distinct physical quantities"
)]
fn tubular_garment_shell(
    name: impl Into<String>,
    bone: &str,
    h: f64,
    y0: f64,
    y1: f64,
    r0: f64,
    r1: f64,
    rz_ratio: f64,
    pleats: usize,
    pleat_amp: f64,
    z_off: f64,
    color: &str,
) -> SynthPartSpec {
    let segs = if pleats > 0 {
        (pleats * 3).clamp(18, 48)
    } else {
        18
    };
    let mut sections = Vec::with_capacity(4);
    for ring in 0..4usize {
        let s = ring as f64 / 3.0;
        let cy = (y0 + (y1 - y0) * s) * h;
        let rb = (r0 + (r1 - r0) * s).max(0.004) * h;
        let amp = pleat_amp * (0.25 + 0.75 * s) * h;
        let mut points = Vec::with_capacity(segs);
        for i in 0..segs {
            let a = TAU * (i as f64) / (segs as f64);
            let r = (rb
                + if pleats > 0 {
                    amp * (pleats as f64 * a).cos()
                } else {
                    0.0
                })
            .max(0.002 * h);
            points.push([r * a.cos(), r * rz_ratio * a.sin()]);
        }
        sections.push(LoftSection {
            pos: [0.0, cy, z_off * h],
            radius: None,
            points,
        });
    }
    bone_part(
        name,
        PartShape::Loft {
            sections,
            segments: Some(segs),
            capped: true,
        },
        bone,
        [0.0; 3],
        [0.0; 3],
        color,
    )
}

const VALID_GARMENT_BONES: &[&str] = &[
    "pelvis",
    "spine",
    "chest",
    "neck",
    "head",
    "arm_upper_l",
    "arm_lower_l",
    "hand_l",
    "arm_upper_r",
    "arm_lower_r",
    "hand_r",
    "leg_upper_l",
    "leg_lower_l",
    "foot_l",
    "leg_upper_r",
    "leg_lower_r",
    "foot_r",
];

fn parse_range_pair(s: &str, label: &str) -> Result<(f64, f64)> {
    let Some((a, b)) = s.split_once("..") else {
        let v = s
            .trim()
            .parse::<f64>()
            .map_err(|_| EngineError::msg(format!("invalid garment {label} `{s}`")))?;
        return Ok((v, v));
    };
    let va = a
        .trim()
        .parse::<f64>()
        .map_err(|_| EngineError::msg(format!("invalid garment {label} start `{a}`")))?;
    let vb = b
        .trim()
        .parse::<f64>()
        .map_err(|_| EngineError::msg(format!("invalid garment {label} end `{b}`")))?;
    Ok((va, vb))
}

/// Parse pipe-separated declarative tubular garments:
/// `bone:y0..y1:r0..r1:#rrggbb[:pleats=K,A][:rz=R][:z=Z] | ...`
fn parse_garments_dsl(dsl: &str, h: f64) -> Result<Vec<SynthPartSpec>> {
    let mut out = Vec::new();
    for (idx, raw) in dsl.split('|').enumerate() {
        let seg = raw.trim();
        if seg.is_empty() {
            continue;
        }
        let toks: Vec<&str> = seg.split(':').map(str::trim).collect();
        if toks.len() < 4 {
            return Err(EngineError::msg(format!(
                "garment `{seg}` needs `<bone>:<y0..y1>:<r0..r1>:<#color>`"
            )));
        }
        let bone = expand_joint_alias(toks[0]);
        if !VALID_GARMENT_BONES.contains(&bone) {
            let hint =
                kerf_model::catalog::suggest_param(toks[0], VALID_GARMENT_BONES.iter().copied())
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
            return Err(EngineError::msg(format!(
                "unknown garment bone `{}`{hint}",
                toks[0]
            )));
        }
        let (y0, y1) = parse_range_pair(toks[1], "y-range")?;
        let (r0, r1) = parse_range_pair(toks[2], "radius-range")?;
        let color = toks[3];
        let mut pleats = 0usize;
        let mut pleat_amp = 0.0f64;
        let mut rz_ratio = 0.90f64;
        let mut z_off = 0.0f64;
        for extra in &toks[4..] {
            if let Some(rest) = extra.strip_prefix("pleats=") {
                if let Some((ks, as_)) = rest.split_once(',') {
                    pleats = ks.trim().parse().unwrap_or(0);
                    pleat_amp = as_.trim().parse().unwrap_or(0.0);
                } else {
                    pleats = rest.trim().parse().unwrap_or(0);
                    pleat_amp = 0.012;
                }
            } else if let Some(rest) = extra.strip_prefix("rz=") {
                rz_ratio = rest.trim().parse::<f64>().unwrap_or(0.90).clamp(0.3, 2.0);
            } else if let Some(rest) = extra.strip_prefix("z=") {
                z_off = rest.trim().parse::<f64>().unwrap_or(0.0);
            }
        }
        out.push(tubular_garment_shell(
            format!("garment_{idx}_{bone}"),
            bone,
            h,
            y0,
            y1,
            r0,
            r1,
            rz_ratio,
            pleats,
            pleat_amp,
            z_off,
            color,
        ));
    }
    Ok(out)
}

fn hair_strand(
    name: impl Into<String>,
    pts: &[(f64, f64, f64, f64, f64)],
    color: &str,
    segs: usize,
) -> SynthPartSpec {
    let sections = pts
        .iter()
        .map(|&(x, y, z, rx, rz)| LoftSection {
            pos: [x, y, z],
            radius: Some([rx, rz]),
            points: Vec::new(),
        })
        .collect();
    bone_part(
        name,
        PartShape::Loft {
            sections,
            segments: Some(segs),
            capped: true,
        },
        "head",
        [0.0; 3],
        [0.0; 3],
        color,
    )
}

fn expr_visible(expr: &str, mouth: &str, blush: bool) -> BTreeMap<String, bool> {
    let mut vis = BTreeMap::new();
    for p in ["eye_open", "eye_smirk"] {
        let on = expr == p.trim_start_matches("eye_");
        for side in ["l", "r"] {
            for sub in ["sclera", "iris", "pupil", "shine", "lash", "brow"] {
                vis.insert(format!("{p}_{sub}_{side}"), on);
            }
        }
    }
    for p in ["eye_happy", "eye_calm"] {
        let on = expr == p.trim_start_matches("eye_");
        for side in ["l", "r"] {
            vis.insert(format!("{p}_a_{side}"), on);
            vis.insert(format!("{p}_b_{side}"), on);
        }
    }
    let on_w = expr == "wink";
    for sub in ["sclera", "iris", "pupil", "shine", "lash", "brow"] {
        vis.insert(format!("eye_wink_{sub}_l"), on_w);
    }
    vis.insert("eye_wink_arc_a".to_owned(), on_w);
    vis.insert("eye_wink_arc_b".to_owned(), on_w);

    let on_s = expr == "scrunch";
    for side in ["l", "r"] {
        vis.insert(format!("eye_scrunch_t_{side}"), on_s);
        vis.insert(format!("eye_scrunch_b_{side}"), on_s);
    }
    vis.insert("blush_l".to_owned(), blush);
    vis.insert("blush_r".to_owned(), blush);
    vis.insert("mouth_smile".to_owned(), mouth == "smile");
    vis.insert("mouth_open".to_owned(), mouth == "open");
    vis.insert("mouth_pout".to_owned(), mouth == "pout");
    vis
}

/// Egocentric anatomical pose modifier applied additively on top of a semantic base pose,
/// using the L/R reflection involution $\sigma_x: (r_x, r_y, r_z) \mapsto (r_x, -r_y, -r_z)$
/// so `+` always means the same anatomical direction on both left and right limbs.
fn apply_egocentric_modifier(pose: &mut BTreeMap<String, [f64; 3]>, key: &str, deg: f64) -> bool {
    let add = |pose: &mut BTreeMap<String, [f64; 3]>,
               joint: &str,
               axis: usize,
               delta: f64,
               lo: f64,
               hi: f64| {
        let entry = pose.entry(joint.to_owned()).or_insert([0.0; 3]);
        entry[axis] = (entry[axis] + delta).clamp(lo, hi);
    };
    // Because `q = qz * qy * qx` applies X first and Z last on a downward-hanging (-Y) limb,
    // outward abduction is `-Z` on left / `+Z` on right when below shoulder height (`rx > -90°`),
    // and flips sign when raised overhead (`rx <= -90°`).
    let arm_out_sign = |pose: &BTreeMap<String, [f64; 3]>, joint: &str, is_left: bool| -> f64 {
        let rx = pose.get(joint).map_or(0.0, |v| v[0]);
        let base = if is_left { -1.0 } else { 1.0 };
        if rx <= -90.0 {
            -base
        } else {
            base
        }
    };
    match key {
        "arm_l_raise" => add(pose, "arm_upper_l", 0, -deg, -175.0, 75.0),
        "arm_r_raise" => add(pose, "arm_upper_r", 0, -deg, -175.0, 75.0),
        "arm_l_out" => {
            let s = arm_out_sign(pose, "arm_upper_l", true);
            add(pose, "arm_upper_l", 2, s * deg, -140.0, 140.0);
        }
        "arm_r_out" => {
            let s = arm_out_sign(pose, "arm_upper_r", false);
            add(pose, "arm_upper_r", 2, s * deg, -140.0, 140.0);
        }
        "arm_l_in" => {
            let s = arm_out_sign(pose, "arm_upper_l", true);
            add(pose, "arm_upper_l", 2, -s * deg, -140.0, 140.0);
        }
        "arm_r_in" => {
            let s = arm_out_sign(pose, "arm_upper_r", false);
            add(pose, "arm_upper_r", 2, -s * deg, -140.0, 140.0);
        }
        "elbow_l_bend" => add(pose, "arm_lower_l", 0, -deg, -145.0, 5.0),
        "elbow_r_bend" => add(pose, "arm_lower_r", 0, -deg, -145.0, 5.0),
        "leg_l_raise" => add(pose, "leg_upper_l", 0, -deg, -125.0, 60.0),
        "leg_r_raise" => add(pose, "leg_upper_r", 0, -deg, -125.0, 60.0),
        "knee_l_bend" => add(pose, "leg_lower_l", 0, deg, -5.0, 145.0),
        "knee_r_bend" => add(pose, "leg_lower_r", 0, deg, -5.0, 145.0),
        "head_turn" => add(pose, "head", 1, -deg, -75.0, 75.0),
        "head_nod" => add(pose, "head", 0, deg, -45.0, 55.0),
        "head_tilt" => add(pose, "head", 2, deg, -40.0, 40.0),
        "lean_fwd" | "lean_forward" => add(pose, "spine", 0, deg, -35.0, 75.0),
        "lean_side" => add(pose, "spine", 2, deg, -35.0, 35.0),
        "torso_twist" => add(pose, "spine", 1, -deg, -60.0, 60.0),
        _ => return false,
    }
    true
}

const KNOWN_ANIM_KEYS: &[&str] = &[
    "t",
    "time",
    "expr",
    "mouth",
    "blush",
    "interp",
    "pose",
    "preset",
    "root",
    "pelvis",
    "spine",
    "chest",
    "neck",
    "head",
    "arm_ul",
    "arm_ll",
    "arm_ur",
    "arm_lr",
    "leg_ul",
    "leg_ll",
    "leg_ur",
    "leg_lr",
    "arm_upper_l",
    "arm_lower_l",
    "hand_l",
    "arm_upper_r",
    "arm_lower_r",
    "hand_r",
    "leg_upper_l",
    "leg_lower_l",
    "foot_l",
    "leg_upper_r",
    "leg_lower_r",
    "foot_r",
    "arm_l_raise",
    "arm_r_raise",
    "arm_l_out",
    "arm_r_out",
    "arm_l_in",
    "arm_r_in",
    "elbow_l_bend",
    "elbow_r_bend",
    "leg_l_raise",
    "leg_r_raise",
    "knee_l_bend",
    "knee_r_bend",
    "head_turn",
    "head_nod",
    "head_tilt",
    "lean_fwd",
    "lean_forward",
    "lean_side",
    "torso_twist",
];

/// Extract top-level egocentric pose overrides (`arm_l_raise=...`, `head_turn=...`) from a `synth`
/// parameter map on top of the resolved `base_pose`.
fn collect_top_level_pose_overrides(
    params: &BTreeMap<String, String>,
    base_pose_name: Option<&str>,
) -> Result<BTreeMap<String, [f64; 3]>> {
    let mut egocentric: Vec<(&str, f64)> = Vec::new();
    let mut raw_joints: Vec<(String, [f64; 3])> = Vec::new();
    for (k, v) in params {
        let low = k.to_ascii_lowercase();
        let mut probe = BTreeMap::new();
        if apply_egocentric_modifier(&mut probe, &low, 0.0) {
            let deg = v.trim().parse::<f64>().map_err(|_| {
                EngineError::msg(format!("invalid angle `{v}` for pose modifier `{k}`"))
            })?;
            egocentric.push((k.as_str(), deg));
        } else if is_known_joint_name(expand_joint_alias(&low)) {
            raw_joints.push((expand_joint_alias(&low).to_owned(), parse_vec3_csv(v)?));
        }
    }
    if egocentric.is_empty() && raw_joints.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut out = base_pose_name.map(humanoid_preset_pose).unwrap_or_default();
    for (k, deg) in egocentric {
        apply_egocentric_modifier(&mut out, &k.to_ascii_lowercase(), deg);
    }
    for (joint, deg) in raw_joints {
        out.insert(joint, deg);
    }
    Ok(out)
}

fn is_known_joint_name(name: &str) -> bool {
    matches!(
        name,
        "pelvis"
            | "spine"
            | "chest"
            | "neck"
            | "head"
            | "arm_upper_l"
            | "arm_lower_l"
            | "hand_l"
            | "arm_upper_r"
            | "arm_lower_r"
            | "hand_r"
            | "leg_upper_l"
            | "leg_lower_l"
            | "foot_l"
            | "leg_upper_r"
            | "leg_lower_r"
            | "foot_r"
    )
}

/// Parse compact keyframe DSL written directly on a `synth` line:
/// `time[!];pose=peace;arm_l_raise=20;expr=open;mouth=smile[;root=x,y,z][;arm_ul=rx,ry,rz] | ...`
fn parse_anim_dsl(
    dsl: &str,
    with_expressions: bool,
    default_pose: Option<&str>,
) -> Result<Vec<HumanoidKeyframeSpec>> {
    let mut kfs = Vec::new();
    for raw_kf in dsl.split('|') {
        let seg = raw_kf.trim();
        if seg.is_empty() {
            continue;
        }
        let mut kf = HumanoidKeyframeSpec::default();
        let mut expr = "open";
        let mut mouth = "smile";
        let mut blush = false;
        let mut ego_mods: Vec<(String, f64)> = Vec::new();
        let mut raw_joints: Vec<(String, [f64; 3])> = Vec::new();
        for (idx, tok) in seg
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            if idx == 0 && !tok.contains('=') {
                let (t_str, step) = match tok.strip_suffix('!') {
                    Some(s) => (s, true),
                    None => (tok, false),
                };
                kf.time = t_str
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| EngineError::msg(format!("invalid synth anim time `{tok}`")))?;
                if step {
                    kf.interpolation = Some("step".to_owned());
                }
                continue;
            }
            if let Some((k, v)) = tok.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "t" | "time" => {
                        kf.time = val.parse::<f64>().map_err(|_| {
                            EngineError::msg(format!("invalid synth anim time `{val}`"))
                        })?;
                    }
                    "expr" => expr = val,
                    "mouth" => mouth = val,
                    "blush" => blush = matches!(val, "1" | "true" | "yes"),
                    "interp" => kf.interpolation = Some(val.to_owned()),
                    "preset" | "pose" => {
                        validate_humanoid_pose_expr(val).map_err(EngineError::msg)?;
                        kf.preset = Some(val.to_owned());
                    }
                    "root" => {
                        kf.root_pos = Some(parse_vec3_csv(val)?);
                    }
                    other => {
                        let mut probe = BTreeMap::new();
                        if apply_egocentric_modifier(&mut probe, other, 0.0) {
                            let deg = val.parse::<f64>().map_err(|_| {
                                EngineError::msg(format!(
                                    "invalid angle `{val}` for pose modifier `{other}`"
                                ))
                            })?;
                            ego_mods.push((other.to_owned(), deg));
                        } else {
                            let joint = expand_joint_alias(other);
                            if !is_known_joint_name(joint) {
                                let hint = kerf_model::catalog::suggest_param(
                                    other,
                                    KNOWN_ANIM_KEYS.iter().copied(),
                                )
                                .map(|s| format!("; did you mean `{s}`?"))
                                .unwrap_or_default();
                                return Err(EngineError::msg(format!(
                                    "unknown synth anim key `{other}`{hint}"
                                )));
                            }
                            raw_joints.push((joint.to_owned(), parse_vec3_csv(val)?));
                        }
                    }
                }
            } else {
                match tok.to_ascii_lowercase().as_str() {
                    "open" | "smirk" | "happy" | "calm" | "wink" | "scrunch" => expr = tok,
                    "smile" | "pout" => mouth = tok,
                    "mouth_open" | "grin" => mouth = "open",
                    "blush" => blush = true,
                    "step" => kf.interpolation = Some("step".to_owned()),
                    other => {
                        // Allow bare semantic pose names in anim keyframes (e.g. `0;peace;happy;smile`).
                        if validate_humanoid_pose_expr(other).is_ok() {
                            kf.preset = Some(other.to_owned());
                        }
                    }
                }
            }
        }
        // Apply egocentric deltas additively on top of the active semantic pose, then raw overrides.
        if !ego_mods.is_empty() {
            let base_name = kf.preset.as_deref().or(default_pose);
            let mut merged = base_name.map(humanoid_preset_pose).unwrap_or_default();
            for (k, deg) in ego_mods {
                apply_egocentric_modifier(&mut merged, &k, deg);
            }
            kf.pose.extend(merged);
        }
        for (joint, deg) in raw_joints {
            kf.pose.insert(joint, deg);
        }
        if kf.root_pos.is_none()
            && let Some(preset_name) = kf.preset.as_deref()
        {
            kf.root_pos = humanoid_preset_root_offset(preset_name);
        }
        if with_expressions {
            kf.visible = expr_visible(expr, mouth, blush);
        }
        kfs.push(kf);
    }
    Ok(kfs)
}

fn expand_joint_alias(alias: &str) -> &str {
    match alias {
        "arm_ul" => "arm_upper_l",
        "arm_ll" => "arm_lower_l",
        "arm_ur" => "arm_upper_r",
        "arm_lr" => "arm_lower_r",
        "leg_ul" => "leg_upper_l",
        "leg_ll" => "leg_lower_l",
        "leg_ur" => "leg_upper_r",
        "leg_lr" => "leg_lower_r",
        other => other,
    }
}

fn parse_vec3_csv(s: &str) -> Result<[f64; 3]> {
    let mut vals = [0.0; 3];
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 3 {
        return Err(EngineError::msg(format!(
            "expected 3 comma-separated numbers `x,y,z`, got `{s}`"
        )));
    }
    for (i, p) in parts.iter().enumerate() {
        vals[i] = p
            .trim()
            .parse::<f64>()
            .map_err(|_| EngineError::msg(format!("invalid number `{p}` in `{s}`")))?;
    }
    Ok(vals)
}

fn build_chair_preset(params: &BTreeMap<String, String>) -> SynthSceneSpec {
    let seat_col = param_str(params, "color", "#181a22");
    let leg_col = param_str(params, "leg_color", "#262a36");
    let mut parts = vec![
        {
            let mut p = part(
                "seat",
                PartShape::Box {
                    size: [0.48, 0.045, 0.46],
                    bevel: 0.012,
                },
                seat_col,
            );
            p.pos = [0.0, 0.48, 0.0];
            p.rot = [-12.0, 0.0, 0.0];
            p.roughness = Some(0.35);
            p.metallic = Some(0.2);
            p
        },
        {
            let mut p = part(
                "backrest",
                PartShape::Box {
                    size: [0.46, 0.44, 0.04],
                    bevel: 0.012,
                },
                seat_col,
            );
            p.pos = [0.0, 0.72, -0.24];
            p.rot = [-22.0, 0.0, 0.0];
            p.roughness = Some(0.35);
            p.metallic = Some(0.2);
            p
        },
    ];
    for (idx, (sx, sz, rx, rz)) in [
        (-0.20, 0.18, 10.0, 8.0),
        (0.20, 0.18, 10.0, -8.0),
        (-0.20, -0.18, -12.0, 8.0),
        (0.20, -0.18, -12.0, -8.0),
    ]
    .into_iter()
    .enumerate()
    {
        let mut p = part(
            format!("leg_{idx}"),
            PartShape::Cylinder {
                radius: Some(0.016),
                radius_top: None,
                radius_bottom: None,
                height: 0.52,
                segments: Some(10),
            },
            leg_col,
        );
        p.pos = [sx, 0.24, sz];
        p.rot = [rx, 0.0, rz];
        p.roughness = Some(0.22);
        p.metallic = Some(0.85);
        parts.push(p);
    }
    SynthSceneSpec {
        parts,
        ground_base: true,
        center_xz: true,
    }
}

fn build_basic_humanoid(params: &BTreeMap<String, String>) -> Result<SynthSceneSpec> {
    let h = param_f64(params, "height", 1.72);
    let b = param_f64(params, "build", 1.0);
    let color = param_str(params, "color", "#c0c4cc");
    let base_pose = params.get("pose").or_else(|| params.get("preset")).cloned();
    if let Some(p) = base_pose.as_deref() {
        validate_humanoid_pose_expr(p).map_err(EngineError::msg)?;
    }
    let pose_overrides = collect_top_level_pose_overrides(params, base_pose.as_deref())?;
    let keyframes = match params.get("anim") {
        Some(dsl) => parse_anim_dsl(dsl, false, base_pose.as_deref())?,
        None => Vec::new(),
    };
    let mut animations = BTreeMap::new();
    for (k, v) in params {
        if let Some(name) = k.strip_prefix("anim_")
            && !name.is_empty()
        {
            animations.insert(
                name.to_owned(),
                parse_anim_dsl(v, false, base_pose.as_deref())?,
            );
        }
    }
    let mut parts = vec![part(
        "body",
        PartShape::Humanoid {
            height: Some(h),
            build: Some(b),
            preset: base_pose,
            pose: pose_overrides,
            keyframes,
            colors: BTreeMap::new(),
            animations,
        },
        color,
    )];
    if let Some(garments_dsl) = params.get("garments") {
        parts.extend(parse_garments_dsl(garments_dsl, h)?);
    }
    Ok(SynthSceneSpec {
        parts,
        ground_base: true,
        center_xz: true,
    })
}

fn build_stylized_character(params: &BTreeMap<String, String>) -> Result<SynthSceneSpec> {
    let h = param_f64(params, "height", 1.62);
    let b = param_f64(params, "build", 0.78);
    let skin = param_str(params, "skin", "#f7d4c0");
    let eyes = param_str(params, "eyes", "#34b868");
    let hair_style = param_str(params, "hair", "ponytail");
    let hair_col = param_str(params, "hair_color", "#a86c56");
    let brow_col = param_str(params, "brow_color", hair_col);
    let outfit = param_str(params, "outfit", "blazer");
    let outfit_col = param_str(params, "outfit_color", "#9e8782");
    let vest_col = param_str(params, "vest", "#c87d55");
    let accent_col = param_str(params, "accent", "#d92b3c");
    let skirt_col = param_str(params, "skirt", "#263b6b");
    let socks_col = param_str(params, "socks", "#f4f0f7");
    let stockings = params.get("stockings").map(String::as_str);
    let sleeves_col = param_str(params, "sleeves", outfit_col);
    let shoes_col = param_str(params, "shoes", "#efebf4");
    let accessory = param_str(params, "accessory", "none");
    let acc_col = param_str(params, "accessory_color", "#faf8fd");
    let prop = param_str(params, "prop", "none");
    let prop_col = param_str(params, "prop_color", "#2a2438");
    let default_expr = param_str(params, "expr", "open");
    let base_pose = params
        .get("pose")
        .or_else(|| params.get("preset"))
        .map(String::as_str)
        .unwrap_or("stand");
    validate_humanoid_pose_expr(base_pose).map_err(EngineError::msg)?;
    let pose_overrides = collect_top_level_pose_overrides(params, Some(base_pose))?;

    let mut keyframes = match params.get("anim") {
        Some(dsl) => parse_anim_dsl(dsl, true, Some(base_pose))?,
        None => Vec::new(),
    };
    let mut animations = BTreeMap::new();
    for (k, v) in params {
        if let Some(name) = k.strip_prefix("anim_")
            && !name.is_empty()
        {
            animations.insert(name.to_owned(), parse_anim_dsl(v, true, Some(base_pose))?);
        }
    }
    if keyframes.is_empty() && !animations.is_empty() {
        keyframes = vec![
            HumanoidKeyframeSpec {
                time: 0.0,
                visible: expr_visible(default_expr, "smile", false),
                ..Default::default()
            },
            HumanoidKeyframeSpec {
                time: 1.0,
                visible: expr_visible(default_expr, "smile", false),
                ..Default::default()
            },
        ];
    }

    let leg_lower_col = stockings.unwrap_or(socks_col);
    let mut colors = BTreeMap::new();
    colors.insert("head".into(), skin.into());
    colors.insert("neck".into(), skin.into());
    colors.insert("hands".into(), skin.into());
    colors.insert(
        "torso".into(),
        if outfit == "open_blazer" {
            vest_col.into()
        } else {
            outfit_col.into()
        },
    );
    colors.insert("arms".into(), sleeves_col.into());
    colors.insert("leg_upper_l".into(), skin.into());
    colors.insert("leg_upper_r".into(), skin.into());
    colors.insert("leg_lower_l".into(), leg_lower_col.into());
    colors.insert("leg_lower_r".into(), leg_lower_col.into());
    colors.insert("feet".into(), shoes_col.into());

    let mut parts: Vec<SynthPartSpec> = vec![part(
        "body",
        PartShape::Humanoid {
            height: Some(h),
            build: Some(b),
            preset: Some(base_pose.to_owned()),
            pose: pose_overrides,
            keyframes,
            colors,
            animations,
        },
        outfit_col,
    )];

    // 1. Sculpted stylized anime head & expression kit
    parts.push(bone_part(
        "anime_head",
        PartShape::Loft {
            sections: vec![
                LoftSection {
                    pos: [0.0, -0.028 * h, 0.016 * h],
                    radius: Some([0.018 * h, 0.016 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, -0.008 * h, 0.015 * h],
                    radius: Some([0.056 * h, 0.054 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.025 * h, 0.012 * h],
                    radius: Some([0.078 * h, 0.074 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.062 * h, 0.009 * h],
                    radius: Some([0.083 * h, 0.078 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.102 * h, 0.006 * h],
                    radius: Some([0.076 * h, 0.073 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.132 * h, 0.002 * h],
                    radius: Some([0.044 * h, 0.044 * h]),
                    points: vec![],
                },
            ],
            segments: Some(20),
            capped: true,
        },
        "head",
        [0.0; 3],
        [0.0; 3],
        skin,
    ));
    parts.push(bone_part(
        "anime_nose",
        PartShape::Sphere {
            radius: None,
            size: Some([0.009 * h, 0.011 * h, 0.010 * h]),
            segments: Some(10),
        },
        "head",
        [0.0, 0.024 * h, 0.082 * h],
        [0.0; 3],
        "#e6b49e",
    ));

    let add_open_eyes = |parts: &mut Vec<SynthPartSpec>,
                         prefix: &str,
                         hidden: bool,
                         half_lid: bool,
                         left_open: bool,
                         right_open: bool| {
        let ey = 0.044 * h;
        let ez = 0.076 * h;
        for (side, sx, enabled) in [("l", -0.033 * h, left_open), ("r", 0.033 * h, right_open)] {
            if !enabled {
                continue;
            }
            let yaw = if side == "r" { 14.0 } else { -14.0 };
            let mut sclera = bone_part(
                format!("{prefix}_sclera_{side}"),
                PartShape::Sphere {
                    radius: None,
                    size: Some([
                        0.035 * h,
                        (if half_lid { 0.028 } else { 0.038 }) * h,
                        0.014 * h,
                    ]),
                    segments: Some(12),
                },
                "head",
                [sx, ey, ez],
                [0.0, yaw, 0.0],
                "#ffffff",
            );
            sclera.hidden = hidden;
            parts.push(sclera);

            let mut iris = bone_part(
                format!("{prefix}_iris_{side}"),
                PartShape::Sphere {
                    radius: None,
                    size: Some([
                        0.026 * h,
                        (if half_lid { 0.024 } else { 0.033 }) * h,
                        0.012 * h,
                    ]),
                    segments: Some(12),
                },
                "head",
                [sx * 0.99, ey - 0.001 * h, ez + 0.004 * h],
                [0.0, yaw, 0.0],
                eyes,
            );
            iris.roughness = Some(0.18);
            iris.hidden = hidden;
            parts.push(iris);

            let mut pupil = bone_part(
                format!("{prefix}_pupil_{side}"),
                PartShape::Sphere {
                    radius: None,
                    size: Some([0.013 * h, 0.016 * h, 0.009 * h]),
                    segments: Some(10),
                },
                "head",
                [sx * 0.99, ey - 0.001 * h, ez + 0.008 * h],
                [0.0; 3],
                "#1e1626",
            );
            pupil.hidden = hidden;
            parts.push(pupil);

            let mut shine = bone_part(
                format!("{prefix}_shine_{side}"),
                PartShape::Sphere {
                    radius: None,
                    size: Some([0.009 * h, 0.009 * h, 0.007 * h]),
                    segments: Some(8),
                },
                "head",
                [sx - 0.006 * h, ey + 0.008 * h, ez + 0.011 * h],
                [0.0; 3],
                "#ffffff",
            );
            shine.emissive = Some([0.35, 0.35, 0.35]);
            shine.hidden = hidden;
            parts.push(shine);

            let lash_y = ey + (if half_lid { 0.010 } else { 0.017 }) * h;
            let mut lash = bone_part(
                format!("{prefix}_lash_{side}"),
                PartShape::Box {
                    size: [
                        0.039 * h,
                        (if half_lid { 0.010 } else { 0.0065 }) * h,
                        0.009 * h,
                    ],
                    bevel: 0.0,
                },
                "head",
                [sx, lash_y, ez + 0.006 * h],
                [
                    0.0,
                    if side == "r" { 16.0 } else { -16.0 },
                    if side == "r" { -6.0 } else { 6.0 },
                ],
                "#261a26",
            );
            lash.hidden = hidden;
            parts.push(lash);

            let mut brow = bone_part(
                format!("{prefix}_brow_{side}"),
                PartShape::Box {
                    size: [0.030 * h, 0.0045 * h, 0.006 * h],
                    bevel: 0.0,
                },
                "head",
                [sx, ey + 0.028 * h, ez + 0.002 * h],
                [
                    0.0,
                    if side == "r" { 16.0 } else { -16.0 },
                    (if half_lid { 8.0 } else { 4.0 }) * if side == "r" { -1.0 } else { 1.0 },
                ],
                brow_col,
            );
            brow.hidden = hidden;
            parts.push(brow);
        }
    };

    add_open_eyes(
        &mut parts,
        "eye_open",
        default_expr != "open",
        false,
        true,
        true,
    );
    add_open_eyes(
        &mut parts,
        "eye_smirk",
        default_expr != "smirk",
        true,
        true,
        true,
    );
    let ey = 0.044 * h;
    let ez = 0.082 * h;
    for (prefix, tilt) in [("eye_happy", 18.0), ("eye_calm", -14.0)] {
        let hide = default_expr != prefix.trim_start_matches("eye_");
        for (side, sx) in [("l", -0.033 * h), ("r", 0.033 * h)] {
            let yaw = if side == "r" { 14.0 } else { -14.0 };
            for (tag, dx, rz) in [("a", -0.007 * h, tilt), ("b", 0.007 * h, -tilt)] {
                let mut p = bone_part(
                    format!("{prefix}_{tag}_{side}"),
                    PartShape::Box {
                        size: [0.019 * h, 0.005 * h, 0.006 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sx + dx, ey, ez],
                    [0.0, yaw, rz],
                    "#261a26",
                );
                p.hidden = hide;
                parts.push(p);
            }
        }
    }
    add_open_eyes(
        &mut parts,
        "eye_wink",
        default_expr != "wink",
        false,
        true,
        false,
    );
    for (tag, dy, rz) in [("a", 0.004 * h, -20.0), ("b", -0.004 * h, 20.0)] {
        let mut p = bone_part(
            format!("eye_wink_arc_{tag}"),
            PartShape::Box {
                size: [0.021 * h, 0.0055 * h, 0.006 * h],
                bevel: 0.0,
            },
            "head",
            [0.033 * h, ey + dy, ez],
            [0.0, 14.0, rz],
            "#261a26",
        );
        p.hidden = default_expr != "wink";
        parts.push(p);
    }
    for (side, sx, sgn) in [("l", -0.033 * h, 1.0), ("r", 0.033 * h, -1.0)] {
        let yaw = if side == "r" { 14.0 } else { -14.0 };
        for (tag, dy, rz) in [("t", 0.005 * h, -24.0 * sgn), ("b", -0.005 * h, 24.0 * sgn)] {
            let mut p = bone_part(
                format!("eye_scrunch_{tag}_{side}"),
                PartShape::Box {
                    size: [0.022 * h, 0.0055 * h, 0.006 * h],
                    bevel: 0.0,
                },
                "head",
                [sx, ey + dy, ez],
                [0.0, yaw, rz],
                "#261a26",
            );
            p.hidden = default_expr != "scrunch";
            parts.push(p);
        }
    }
    for (side, sx) in [("l", -0.044 * h), ("r", 0.044 * h)] {
        let mut p = bone_part(
            format!("blush_{side}"),
            PartShape::Sphere {
                radius: None,
                size: Some([0.026 * h, 0.013 * h, 0.008 * h]),
                segments: Some(10),
            },
            "head",
            [sx, 0.022 * h, 0.072 * h],
            [0.0, if side == "r" { 22.0 } else { -22.0 }, 0.0],
            "#f493a4",
        );
        p.hidden = true;
        parts.push(p);
    }
    let my = 0.003 * h;
    let mz = 0.078 * h;
    parts.push(bone_part(
        "mouth_smile",
        PartShape::Box {
            size: [0.022 * h, 0.0045 * h, 0.006 * h],
            bevel: 0.0,
        },
        "head",
        [0.0, my, mz],
        [0.0; 3],
        "#b85266",
    ));
    let mut m_open = bone_part(
        "mouth_open",
        PartShape::Sphere {
            radius: None,
            size: Some([0.024 * h, 0.022 * h, 0.010 * h]),
            segments: Some(10),
        },
        "head",
        [0.0, my - 0.002 * h, mz],
        [0.0; 3],
        "#d4526e",
    );
    m_open.hidden = true;
    parts.push(m_open);
    let mut m_pout = bone_part(
        "mouth_pout",
        PartShape::Box {
            size: [0.015 * h, 0.005 * h, 0.006 * h],
            bevel: 0.0,
        },
        "head",
        [0.003 * h, my, mz],
        [0.0, 0.0, -10.0],
        "#9e465a",
    );
    m_pout.hidden = true;
    parts.push(m_pout);

    // 2. Hair crown, bangs, side locks & signature style
    parts.push(bone_part(
        "hair_crown",
        PartShape::Loft {
            sections: vec![
                LoftSection {
                    pos: [0.0, 0.005 * h, -0.022 * h],
                    radius: Some([0.086 * h, 0.072 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.062 * h, -0.012 * h],
                    radius: Some([0.095 * h, 0.086 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.115 * h, -0.004 * h],
                    radius: Some([0.090 * h, 0.085 * h]),
                    points: vec![],
                },
                LoftSection {
                    pos: [0.0, 0.148 * h, 0.000 * h],
                    radius: Some([0.052 * h, 0.052 * h]),
                    points: vec![],
                },
            ],
            segments: Some(20),
            capped: true,
        },
        "head",
        [0.0; 3],
        [0.0; 3],
        hair_col,
    ));
    let bang_xs: [f64; 6] = [-0.058, -0.034, -0.010, 0.014, 0.038, 0.060];
    for (i, &bx) in bang_xs.iter().enumerate() {
        let mut tip_y = if hair_style == "long" { 0.066 } else { 0.072 };
        if i == 0 || i == 5 {
            tip_y -= 0.022;
        }
        let zf = 0.088 - bx.abs() * 0.22;
        parts.push(hair_strand(
            format!("bang_{i}"),
            &[
                (bx * 0.7 * h, 0.134 * h, 0.038 * h, 0.023 * h, 0.018 * h),
                (bx * 0.95 * h, 0.104 * h, zf * h, 0.022 * h, 0.015 * h),
                (bx * h, tip_y * h, (zf + 0.003) * h, 0.008 * h, 0.007 * h),
            ],
            hair_col,
            8,
        ));
    }
    let side_len = match hair_style {
        "long" => -0.26,
        "twintails" => -0.16,
        "ponytail" => -0.14,
        _ => -0.07,
    };
    if !matches!(hair_style, "spiky" | "short") {
        for (side, sgn) in [("l", -1.0), ("r", 1.0)] {
            parts.push(hair_strand(
                format!("sidelock_{side}"),
                &[
                    (sgn * 0.072 * h, 0.105 * h, 0.026 * h, 0.024 * h, 0.024 * h),
                    (sgn * 0.084 * h, 0.042 * h, 0.042 * h, 0.024 * h, 0.022 * h),
                    (
                        sgn * 0.078 * h,
                        side_len * 0.55 * h,
                        0.048 * h,
                        0.019 * h,
                        0.017 * h,
                    ),
                    (
                        sgn * 0.066 * h,
                        side_len * h,
                        0.044 * h,
                        0.008 * h,
                        0.008 * h,
                    ),
                ],
                hair_col,
                8,
            ));
        }
    }
    match hair_style {
        "spiky" => {
            // Parametric anime crown spikes radiating upward & outward from skull cap.
            for (i, deg) in [
                -150.0_f64, -110.0, -70.0, -30.0, 0.0, 30.0, 70.0, 110.0, 150.0,
            ]
            .into_iter()
            .enumerate()
            {
                let rad = deg.to_radians();
                let bx = rad.sin() * 0.062 * h;
                let bz = -rad.cos() * 0.056 * h;
                let lift = if i % 2 == 0 { 0.215 } else { 0.185 };
                parts.push(hair_strand(
                    format!("spike_{i}"),
                    &[
                        (bx * 0.65, 0.112 * h, bz * 0.65, 0.028 * h, 0.026 * h),
                        (
                            bx * 1.15,
                            (lift - 0.035) * h,
                            bz * 1.15,
                            0.020 * h,
                            0.018 * h,
                        ),
                        (bx * 1.55, lift * h, bz * 1.45, 0.005 * h, 0.005 * h),
                    ],
                    hair_col,
                    7,
                ));
            }
        }
        "short" => {
            for (i, deg) in [-125.0_f64, -85.0, -45.0, 45.0, 85.0, 125.0]
                .into_iter()
                .enumerate()
            {
                let rad = deg.to_radians();
                let sx = rad.sin() * 0.078 * h;
                let sz = -rad.cos() * 0.074 * h - 0.006 * h;
                parts.push(hair_strand(
                    format!("short_back_{i}"),
                    &[
                        (sx * 0.80, 0.095 * h, sz * 0.80, 0.030 * h, 0.028 * h),
                        (sx * 0.96, 0.045 * h, sz * 0.96, 0.026 * h, 0.024 * h),
                        (sx * 0.82, 0.002 * h, sz * 0.82, 0.012 * h, 0.012 * h),
                    ],
                    hair_col,
                    8,
                ));
            }
        }
        "ponytail" => {
            parts.push(hair_strand(
                "hair_ponytail",
                &[
                    (0.00 * h, 0.118 * h, -0.072 * h, 0.036 * h, 0.034 * h),
                    (0.038 * h, 0.092 * h, -0.132 * h, 0.056 * h, 0.048 * h),
                    (0.082 * h, -0.025 * h, -0.155 * h, 0.068 * h, 0.054 * h),
                    (0.115 * h, -0.185 * h, -0.132 * h, 0.058 * h, 0.044 * h),
                    (0.132 * h, -0.340 * h, -0.095 * h, 0.032 * h, 0.024 * h),
                    (0.145 * h, -0.435 * h, -0.065 * h, 0.010 * h, 0.009 * h),
                ],
                hair_col,
                12,
            ));
        }
        "bob" => {
            for (i, deg) in [-135.0_f64, -105.0, -75.0, -45.0, 45.0, 75.0, 105.0, 135.0]
                .into_iter()
                .enumerate()
            {
                let rad = deg.to_radians();
                let sx = rad.sin() * 0.088 * h;
                let sz = -rad.cos() * 0.080 * h - 0.010 * h;
                parts.push(hair_strand(
                    format!("bob_{i}"),
                    &[
                        (sx * 0.85, 0.075 * h, sz * 0.85, 0.032 * h, 0.030 * h),
                        (sx * 1.08, 0.012 * h, sz * 1.05, 0.034 * h, 0.030 * h),
                        (sx * 0.90, -0.048 * h, sz * 0.90, 0.016 * h, 0.015 * h),
                    ],
                    hair_col,
                    8,
                ));
            }
        }
        "long" => {
            for (i, hx) in [-0.088_f64, -0.046, 0.0, 0.046, 0.088]
                .into_iter()
                .enumerate()
            {
                let zc = -0.082 - if hx.abs() < 0.05 { 0.018 } else { 0.0 };
                parts.push(hair_strand(
                    format!("long_back_{i}"),
                    &[
                        (
                            hx * 0.85 * h,
                            0.085 * h,
                            (zc + 0.015) * h,
                            0.036 * h,
                            0.026 * h,
                        ),
                        (hx * 1.08 * h, -0.080 * h, zc * h, 0.042 * h, 0.026 * h),
                        (
                            hx * 1.25 * h,
                            -0.275 * h,
                            (zc - 0.015) * h,
                            0.046 * h,
                            0.024 * h,
                        ),
                        (
                            hx * 1.38 * h,
                            -0.450 * h,
                            (zc - 0.008) * h,
                            0.036 * h,
                            0.018 * h,
                        ),
                        (hx * 1.44 * h, -0.560 * h, zc * h, 0.014 * h, 0.010 * h),
                    ],
                    hair_col,
                    8,
                ));
            }
        }
        "side_puffs" => {
            for (side, sgn) in [("l", -1.0), ("r", 1.0)] {
                parts.push(hair_strand(
                    format!("puff_{side}"),
                    &[
                        (sgn * 0.088 * h, 0.112 * h, -0.008 * h, 0.024 * h, 0.024 * h),
                        (sgn * 0.132 * h, 0.088 * h, -0.015 * h, 0.044 * h, 0.040 * h),
                        (sgn * 0.148 * h, 0.025 * h, -0.022 * h, 0.036 * h, 0.032 * h),
                        (
                            sgn * 0.136 * h,
                            -0.030 * h,
                            -0.024 * h,
                            0.012 * h,
                            0.012 * h,
                        ),
                    ],
                    hair_col,
                    10,
                ));
                parts.push(bone_part(
                    format!("puff_ribbon_{side}"),
                    PartShape::Box {
                        size: [0.042 * h, 0.028 * h, 0.024 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sgn * 0.104 * h, 0.122 * h, 0.004 * h],
                    [0.0, 0.0, -24.0 * sgn],
                    acc_col,
                ));
            }
        }
        "drills" => {
            let mut profile = Vec::with_capacity(26);
            for i in 0..=25 {
                let u = i as f64 / 25.0;
                let yl = (u - 0.5) * 0.34 * h;
                let r = (u.powf(0.72) * 0.072 * h * (1.0 + 0.24 * (u * TAU * 5.0).sin()))
                    .max(0.004 * h);
                profile.push([r, yl]);
            }
            for (side, sgn) in [("l", -1.0), ("r", 1.0)] {
                parts.push(bone_part(
                    format!("drill_{side}"),
                    PartShape::Lathe {
                        profile: profile.clone(),
                        segments: Some(18),
                    },
                    "head",
                    [sgn * 0.140 * h, 0.015 * h, -0.018 * h],
                    [8.0, 0.0, 22.0 * sgn],
                    hair_col,
                ));
                parts.push(bone_part(
                    format!("drill_tie_{side}"),
                    PartShape::Torus {
                        major_radius: 0.032 * h,
                        minor_radius: 0.012 * h,
                        major_segs: None,
                        minor_segs: None,
                    },
                    "head",
                    [sgn * 0.100 * h, 0.125 * h, -0.012 * h],
                    [0.0, 90.0, 0.0],
                    "#383444",
                ));
            }
        }
        "twintails" => {
            for (side, sgn) in [("l", -1.0), ("r", 1.0)] {
                parts.push(hair_strand(
                    format!("twintail_{side}"),
                    &[
                        (sgn * 0.095 * h, 0.118 * h, -0.015 * h, 0.028 * h, 0.026 * h),
                        (sgn * 0.165 * h, 0.075 * h, -0.045 * h, 0.046 * h, 0.040 * h),
                        (
                            sgn * 0.210 * h,
                            -0.110 * h,
                            -0.070 * h,
                            0.052 * h,
                            0.042 * h,
                        ),
                        (
                            sgn * 0.240 * h,
                            -0.340 * h,
                            -0.065 * h,
                            0.046 * h,
                            0.036 * h,
                        ),
                        (
                            sgn * 0.275 * h,
                            -0.560 * h,
                            -0.050 * h,
                            0.032 * h,
                            0.024 * h,
                        ),
                        (
                            sgn * 0.300 * h,
                            -0.710 * h,
                            -0.035 * h,
                            0.010 * h,
                            0.010 * h,
                        ),
                    ],
                    hair_col,
                    10,
                ));
            }
        }
        _ => {}
    }

    // 3. Hair accessories
    match accessory {
        "back_bow" => {
            parts.push(bone_part(
                "bow_knot",
                PartShape::Sphere {
                    radius: None,
                    size: Some([0.042 * h, 0.036 * h, 0.034 * h]),
                    segments: Some(10),
                },
                "head",
                [0.0, 0.125 * h, -0.072 * h],
                [0.0; 3],
                acc_col,
            ));
            for (side, sx, rz) in [("l", -0.068 * h, 18.0), ("r", 0.068 * h, -18.0)] {
                parts.push(bone_part(
                    format!("bow_wing_{side}"),
                    PartShape::Box {
                        size: [0.098 * h, 0.062 * h, 0.026 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sx, 0.132 * h, -0.066 * h],
                    [-10.0, if side == "r" { -24.0 } else { 24.0 }, rz],
                    acc_col,
                ));
                parts.push(bone_part(
                    format!("bow_tail_{side}"),
                    PartShape::Box {
                        size: [0.036 * h, 0.145 * h, 0.014 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sx * 0.72, 0.052 * h, -0.085 * h],
                    [12.0, 0.0, if side == "r" { -18.0 } else { 18.0 }],
                    acc_col,
                ));
            }
        }
        "side_bow" => {
            parts.push(bone_part(
                "sbow_knot",
                PartShape::Sphere {
                    radius: None,
                    size: Some([0.028 * h, 0.026 * h, 0.026 * h]),
                    segments: Some(10),
                },
                "head",
                [-0.078 * h, 0.118 * h, 0.024 * h],
                [0.0; 3],
                acc_col,
            ));
            parts.push(bone_part(
                "sbow_w1",
                PartShape::Box {
                    size: [0.068 * h, 0.044 * h, 0.022 * h],
                    bevel: 0.0,
                },
                "head",
                [-0.105 * h, 0.132 * h, 0.018 * h],
                [12.0, 28.0, 34.0],
                acc_col,
            ));
            parts.push(bone_part(
                "sbow_w2",
                PartShape::Box {
                    size: [0.064 * h, 0.042 * h, 0.022 * h],
                    bevel: 0.0,
                },
                "head",
                [-0.056 * h, 0.142 * h, 0.028 * h],
                [10.0, 22.0, -26.0],
                acc_col,
            ));
        }
        "hairclip" => {
            parts.push(bone_part(
                "hairclip",
                PartShape::Box {
                    size: [0.034 * h, 0.010 * h, 0.010 * h],
                    bevel: 0.0,
                },
                "head",
                [0.068 * h, 0.084 * h, 0.058 * h],
                [0.0, 32.0, -16.0],
                acc_col,
            ));
        }
        "x_clip" => {
            for (idx, rz) in [(1, 42.0), (2, -42.0)] {
                parts.push(bone_part(
                    format!("xclip_{idx}"),
                    PartShape::Box {
                        size: [0.030 * h, 0.007 * h, 0.008 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [-0.046 * h, 0.094 * h, 0.072 * h],
                    [0.0, -24.0, rz],
                    acc_col,
                ));
            }
        }
        "ties" => {
            for (side, sgn) in [("l", -1.0), ("r", 1.0)] {
                parts.push(bone_part(
                    format!("tie_blk_{side}"),
                    PartShape::Box {
                        size: [0.032 * h, 0.046 * h, 0.046 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sgn * 0.105 * h, 0.125 * h, -0.012 * h],
                    [0.0, 0.0, -18.0 * sgn],
                    "#1e1e28",
                ));
                parts.push(bone_part(
                    format!("tie_neon_{side}"),
                    PartShape::Box {
                        size: [0.035 * h, 0.034 * h, 0.034 * h],
                        bevel: 0.0,
                    },
                    "head",
                    [sgn * 0.105 * h, 0.125 * h, -0.012 * h],
                    [0.0, 0.0, -18.0 * sgn],
                    acc_col,
                ));
            }
        }
        _ => {}
    }

    // 4. Tailored outfit + pleated skirt + stockings
    match outfit {
        "blazer" | "open_blazer" => {
            if outfit == "blazer" {
                parts.push(bone_part(
                    "blazer_body",
                    PartShape::Loft {
                        sections: vec![
                            LoftSection {
                                pos: [0.0, -0.19 * h, 0.002 * h],
                                radius: Some([0.088 * h, 0.068 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, -0.10 * h, 0.004 * h],
                                radius: Some([0.072 * h, 0.058 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, -0.01 * h, 0.012 * h],
                                radius: Some([0.095 * h, 0.078 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, 0.075 * h, 0.002 * h],
                                radius: Some([0.102 * h, 0.062 * h]),
                                points: vec![],
                            },
                        ],
                        segments: Some(18),
                        capped: true,
                    },
                    "chest",
                    [0.0; 3],
                    [0.0; 3],
                    outfit_col,
                ));
                parts.push(bone_part(
                    "vest_peek",
                    PartShape::Loft {
                        sections: vec![
                            LoftSection {
                                pos: [0.0, -0.02 * h, 0.058 * h],
                                radius: Some([0.016 * h, 0.014 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, 0.035 * h, 0.064 * h],
                                radius: Some([0.038 * h, 0.018 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, 0.075 * h, 0.052 * h],
                                radius: Some([0.044 * h, 0.016 * h]),
                                points: vec![],
                            },
                        ],
                        segments: Some(12),
                        capped: true,
                    },
                    "chest",
                    [0.0; 3],
                    [0.0; 3],
                    vest_col,
                ));
            } else {
                parts.push(bone_part(
                    "vest_full",
                    PartShape::Loft {
                        sections: vec![
                            LoftSection {
                                pos: [0.0, -0.18 * h, 0.006 * h],
                                radius: Some([0.080 * h, 0.064 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, -0.09 * h, 0.008 * h],
                                radius: Some([0.068 * h, 0.058 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, 0.00 * h, 0.014 * h],
                                radius: Some([0.088 * h, 0.072 * h]),
                                points: vec![],
                            },
                            LoftSection {
                                pos: [0.0, 0.075 * h, 0.006 * h],
                                radius: Some([0.090 * h, 0.058 * h]),
                                points: vec![],
                            },
                        ],
                        segments: Some(16),
                        capped: true,
                    },
                    "chest",
                    [0.0; 3],
                    [0.0; 3],
                    vest_col,
                ));
                for (side, sx) in [("l", -0.062 * h), ("r", 0.062 * h)] {
                    parts.push(bone_part(
                        format!("blazer_panel_{side}"),
                        PartShape::Loft {
                            sections: vec![
                                LoftSection {
                                    pos: [sx * 1.12, -0.185 * h, -0.008 * h],
                                    radius: Some([0.034 * h, 0.068 * h]),
                                    points: vec![],
                                },
                                LoftSection {
                                    pos: [sx * 0.96, -0.085 * h, -0.005 * h],
                                    radius: Some([0.032 * h, 0.064 * h]),
                                    points: vec![],
                                },
                                LoftSection {
                                    pos: [sx * 1.04, 0.015 * h, -0.002 * h],
                                    radius: Some([0.042 * h, 0.072 * h]),
                                    points: vec![],
                                },
                                LoftSection {
                                    pos: [sx * 1.00, 0.076 * h, -0.004 * h],
                                    radius: Some([0.046 * h, 0.060 * h]),
                                    points: vec![],
                                },
                            ],
                            segments: Some(12),
                            capped: true,
                        },
                        "chest",
                        [0.0; 3],
                        [0.0; 3],
                        outfit_col,
                    ));
                }
            }
            for (side, sx) in [("l", -0.036 * h), ("r", 0.036 * h)] {
                parts.push(bone_part(
                    format!("collar_{side}"),
                    PartShape::Box {
                        size: [0.044 * h, 0.028 * h, 0.038 * h],
                        bevel: 0.0,
                    },
                    "chest",
                    [sx, 0.086 * h, 0.036 * h],
                    [
                        18.0,
                        if side == "r" { 22.0 } else { -22.0 },
                        if side == "r" { -24.0 } else { 24.0 },
                    ],
                    "#f7f4f8",
                ));
            }
            parts.push(bone_part(
                "chest_bow_knot",
                PartShape::Sphere {
                    radius: None,
                    size: Some([0.024 * h, 0.022 * h, 0.020 * h]),
                    segments: Some(10),
                },
                "chest",
                [0.0, 0.068 * h, 0.076 * h],
                [0.0; 3],
                accent_col,
            ));
            for (side, sx, rz) in [("l", -0.026 * h, 14.0), ("r", 0.026 * h, -14.0)] {
                parts.push(bone_part(
                    format!("chest_bow_w_{side}"),
                    PartShape::Box {
                        size: [0.036 * h, 0.022 * h, 0.014 * h],
                        bevel: 0.0,
                    },
                    "chest",
                    [sx, 0.070 * h, 0.075 * h],
                    [0.0, if side == "r" { -14.0 } else { 14.0 }, rz],
                    accent_col,
                ));
                parts.push(bone_part(
                    format!("chest_bow_t_{side}"),
                    PartShape::Box {
                        size: [0.016 * h, 0.056 * h, 0.009 * h],
                        bevel: 0.0,
                    },
                    "chest",
                    [sx * 0.65, 0.035 * h, 0.080 * h],
                    [-8.0, 0.0, if side == "r" { -18.0 } else { 18.0 }],
                    accent_col,
                ));
            }
            for side in ["l", "r"] {
                parts.push(bone_part(
                    format!("shoulder_{side}"),
                    PartShape::Sphere {
                        radius: None,
                        size: Some([0.076 * h, 0.072 * h, 0.076 * h]),
                        segments: Some(12),
                    },
                    &format!("arm_upper_{side}"),
                    [0.0, -0.008 * h, 0.0],
                    [0.0; 3],
                    outfit_col,
                ));
                parts.push(bone_part(
                    format!("cuff_{side}"),
                    PartShape::Cylinder {
                        radius: None,
                        radius_top: Some(0.026 * h),
                        radius_bottom: Some(0.030 * h),
                        height: 0.024 * h,
                        segments: Some(12),
                    },
                    &format!("arm_lower_{side}"),
                    [0.0, -0.140 * h, 0.0],
                    [0.0; 3],
                    "#87716d",
                ));
            }
        }
        "coat" => {
            parts.push(bone_part(
                "coat_body",
                PartShape::Loft {
                    sections: vec![
                        LoftSection {
                            pos: [0.0, -0.18 * h, 0.002 * h],
                            radius: Some([0.088 * h, 0.068 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, -0.09 * h, 0.004 * h],
                            radius: Some([0.072 * h, 0.058 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, 0.00 * h, 0.012 * h],
                            radius: Some([0.095 * h, 0.076 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, 0.078 * h, 0.002 * h],
                            radius: Some([0.102 * h, 0.062 * h]),
                            points: vec![],
                        },
                    ],
                    segments: Some(18),
                    capped: true,
                },
                "chest",
                [0.0; 3],
                [0.0; 3],
                outfit_col,
            ));
            parts.push(bone_part(
                "coat_placket",
                PartShape::Box {
                    size: [0.026 * h, 0.25 * h, 0.020 * h],
                    bevel: 0.0,
                },
                "chest",
                [0.0, -0.048 * h, 0.072 * h],
                [0.0; 3],
                accent_col,
            ));
            for (bi, by) in [0.045, -0.015, -0.075, -0.135].into_iter().enumerate() {
                parts.push(bone_part(
                    format!("coat_btn_{bi}"),
                    PartShape::Sphere {
                        radius: Some(0.010 * h),
                        size: None,
                        segments: Some(8),
                    },
                    "chest",
                    [0.0, by * h, 0.082 * h],
                    [0.0; 3],
                    "#f586a8",
                ));
            }
            for side in ["l", "r"] {
                parts.push(bone_part(
                    format!("coat_sh_{side}"),
                    PartShape::Sphere {
                        radius: None,
                        size: Some([0.074 * h, 0.070 * h, 0.074 * h]),
                        segments: Some(12),
                    },
                    &format!("arm_upper_{side}"),
                    [0.0, -0.008 * h, 0.0],
                    [0.0; 3],
                    outfit_col,
                ));
            }
        }
        "sleeveless" => {
            parts.push(bone_part(
                "top_body",
                PartShape::Loft {
                    sections: vec![
                        LoftSection {
                            pos: [0.0, -0.16 * h, 0.004 * h],
                            radius: Some([0.080 * h, 0.062 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, -0.07 * h, 0.006 * h],
                            radius: Some([0.068 * h, 0.056 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, 0.02 * h, 0.012 * h],
                            radius: Some([0.090 * h, 0.072 * h]),
                            points: vec![],
                        },
                        LoftSection {
                            pos: [0.0, 0.076 * h, 0.002 * h],
                            radius: Some([0.092 * h, 0.058 * h]),
                            points: vec![],
                        },
                    ],
                    segments: Some(16),
                    capped: true,
                },
                "chest",
                [0.0; 3],
                [0.0; 3],
                outfit_col,
            ));
            parts.push(bone_part(
                "necktie",
                PartShape::Box {
                    size: [0.030 * h, 0.20 * h, 0.012 * h],
                    bevel: 0.0,
                },
                "chest",
                [0.0, -0.022 * h, 0.076 * h],
                [0.0; 3],
                accent_col,
            ));
            parts.push(bone_part(
                "skirt_hem_trim",
                PartShape::Torus {
                    major_radius: 0.158 * h,
                    minor_radius: 0.008 * h,
                    major_segs: None,
                    minor_segs: None,
                },
                "pelvis",
                [0.0, -0.155 * h, 0.0],
                [0.0; 3],
                accent_col,
            ));
        }
        _ => {}
    }

    // Lower garment generated by the unified tubular garment field (`bottom=skirt|pants|hakama|shorts|none`).
    // Default keeps `"skirt"` for legacy outfits (`blazer`/`open_blazer`/`coat`/`sleeveless`), while
    // `outfit=none` or explicit `garments=` omits the forced skirt unless `bottom=skirt` is requested.
    let default_bottom = if outfit == "none" || params.contains_key("garments") {
        "none"
    } else {
        "skirt"
    };
    let bottom = params
        .get("bottom")
        .map(String::as_str)
        .unwrap_or(default_bottom);
    match bottom {
        "skirt" => {
            parts.push(tubular_garment_shell(
                "pleated_skirt",
                "pelvis",
                h,
                0.044,
                -0.162,
                0.082,
                0.164,
                0.92,
                14,
                0.016,
                0.0,
                skirt_col,
            ));
        }
        "pants" => {
            parts.push(tubular_garment_shell(
                "pants_pelvis",
                "pelvis",
                h,
                0.045,
                -0.045,
                0.092,
                0.096,
                0.88,
                0,
                0.0,
                0.0,
                skirt_col,
            ));
            for side in ["l", "r"] {
                parts.push(tubular_garment_shell(
                    format!("pants_u_{side}"),
                    &format!("leg_upper_{side}"),
                    h,
                    0.02,
                    -0.23,
                    0.064,
                    0.056,
                    0.94,
                    0,
                    0.0,
                    0.0,
                    skirt_col,
                ));
                parts.push(tubular_garment_shell(
                    format!("pants_l_{side}"),
                    &format!("leg_lower_{side}"),
                    h,
                    0.02,
                    -0.22,
                    0.054,
                    0.046,
                    0.94,
                    0,
                    0.0,
                    0.0,
                    skirt_col,
                ));
            }
        }
        "hakama" => {
            parts.push(tubular_garment_shell(
                "hakama_pelvis",
                "pelvis",
                h,
                0.050,
                -0.055,
                0.098,
                0.112,
                0.90,
                6,
                0.008,
                0.0,
                skirt_col,
            ));
            for side in ["l", "r"] {
                parts.push(tubular_garment_shell(
                    format!("hakama_u_{side}"),
                    &format!("leg_upper_{side}"),
                    h,
                    0.02,
                    -0.24,
                    0.072,
                    0.098,
                    0.95,
                    4,
                    0.007,
                    0.0,
                    skirt_col,
                ));
                parts.push(tubular_garment_shell(
                    format!("hakama_l_{side}"),
                    &format!("leg_lower_{side}"),
                    h,
                    0.02,
                    -0.22,
                    0.095,
                    0.072,
                    0.95,
                    4,
                    0.006,
                    0.0,
                    skirt_col,
                ));
            }
        }
        "shorts" => {
            parts.push(tubular_garment_shell(
                "shorts_pelvis",
                "pelvis",
                h,
                0.045,
                -0.045,
                0.092,
                0.098,
                0.90,
                0,
                0.0,
                0.0,
                skirt_col,
            ));
            for side in ["l", "r"] {
                parts.push(tubular_garment_shell(
                    format!("shorts_u_{side}"),
                    &format!("leg_upper_{side}"),
                    h,
                    0.02,
                    -0.155,
                    0.068,
                    0.074,
                    0.95,
                    0,
                    0.0,
                    0.0,
                    skirt_col,
                ));
            }
        }
        _ => {}
    }

    // Freeform declarative tubular garment shells (`garments="bone:y0..y1:r0..r1:#color | ..."`).
    if let Some(garments_dsl) = params.get("garments") {
        parts.extend(parse_garments_dsl(garments_dsl, h)?);
    }

    if let Some(st_col) = stockings {
        for side in ["l", "r"] {
            parts.push(bone_part(
                format!("thighhigh_{side}"),
                PartShape::Cylinder {
                    radius: None,
                    radius_top: Some(0.043 * h),
                    radius_bottom: Some(0.037 * h),
                    height: 0.115 * h,
                    segments: Some(12),
                },
                &format!("leg_upper_{side}"),
                [0.0, -0.195 * h, 0.0],
                [0.0; 3],
                st_col,
            ));
        }
    }

    // 5. Hand prop
    match prop {
        "pen" => {
            parts.push(bone_part(
                "prop_pen",
                PartShape::Lathe {
                    profile: vec![
                        [0.001 * h, -0.090 * h],
                        [0.006 * h, -0.068 * h],
                        [0.007 * h, 0.068 * h],
                        [0.004 * h, 0.080 * h],
                    ],
                    segments: Some(10),
                },
                "hand_r",
                [0.006 * h, -0.042 * h, 0.025 * h],
                [25.0, 0.0, -20.0],
                prop_col,
            ));
        }
        "book" => {
            parts.push(bone_part(
                "prop_book",
                PartShape::Box {
                    size: [0.095 * h, 0.135 * h, 0.026 * h],
                    bevel: 0.0,
                },
                "hand_l",
                [0.025 * h, -0.025 * h, 0.030 * h],
                [18.0, 22.0, -12.0],
                prop_col,
            ));
            parts.push(bone_part(
                "prop_book_pages",
                PartShape::Box {
                    size: [0.086 * h, 0.126 * h, 0.020 * h],
                    bevel: 0.0,
                },
                "hand_l",
                [0.030 * h, -0.025 * h, 0.030 * h],
                [18.0, 22.0, -12.0],
                "#f5ecd8",
            ));
        }
        _ => {}
    }

    Ok(SynthSceneSpec {
        parts,
        ground_base: true,
        center_xz: true,
    })
}
