//! 4D proxy-scene verification, Bilevel continuous pose/scale fitting, submodular multi-view
//! reference selection, and epistemic conditioning trust estimation.
//!
//! Together these close the "original video -> verified 4D proxy scene -> multi-reference render"
//! loop:
//! - [`silhouette_iou`]: compares rendered proxy clip silhouettes (`Pass::Ids`) against a source
//!   footage matte across frames (IoU, precision, recall, symmetric Chamfer edge distance, centroid
//!   drift).
//! - [`novel_coverage`]: measures how much of the frame remains covered by 3D set geometry under
//!   perturbed novel camera viewpoints (orbit ±45°, +90°, crane up).
//! - [`fit_proxy`]: Bilevel inner numerical solver that refines a coarse VLM-placed 3D clip's
//!   `(x, y, z, scale, rotate_y)` against target silhouette masks via Chamfer EDT + IoU in
//!   milliseconds instead of burning LLM turns.
//! - [`select_refs`]: greedy submodular maximization over world-space surface-normal visibility
//!   bins (anchored at Frame 0) to pick the $K$ source frames covering the maximum 3D surface area.
//! - [`epistemic_trust`]: computes a per-pixel conditioning precision weight map (`0..=255`) from
//!   proxy/source silhouette agreement for spatial precision-weighted diffusion conditioning.

use std::path::Path;
use std::time::Instant;

use crate::error::{EngineError, Result};
use kerf_compose::{ComposeOptions, Compositor, Frame, Pass};
use kerf_model::{
    Catalog, Clip, Content, Id, Param, Project, Rate, Sequence, Time, Track, TrackKind, Value,
};

/// Small-frame height used for fast silhouette & coverage analysis.
const ANALYSIS_HEIGHT: f64 = 180.0;
/// Smaller height for rapid Bilevel optimization inner evaluations.
const FIT_HEIGHT: f64 = 120.0;
/// Tolerance for matching an ID-pass pixel to a clip color.
const ID_NEAR: u8 = 6;
/// Maximum frames sampled across a sequence during proxy analysis.
pub const MOST_FRAMES: usize = 64;

/// A binary silhouette mask on a `(width, height)` grid (`true` = foreground).
#[derive(Clone, Debug)]
pub struct BinaryMask {
    pub width: usize,
    pub height: usize,
    pub fg: Vec<bool>,
}

impl BinaryMask {
    /// Threshold an 8-bit greyscale frame (`value >= threshold`).
    pub fn from_grey(width: usize, height: usize, grey: &[u8], threshold: u8) -> Self {
        Self {
            width,
            height,
            fg: grey.iter().map(|&v| v >= threshold).collect(),
        }
    }

    /// Extract foreground pixels matching any of `colors` from an RGBA IDs pass frame.
    /// When `colors` is empty, every non-black pixel counts as foreground.
    pub fn from_ids(frame: &Frame, colors: &[[u8; 3]]) -> Self {
        let fg = frame
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| {
                if colors.is_empty() {
                    px[0] > ID_NEAR || px[1] > ID_NEAR || px[2] > ID_NEAR
                } else {
                    colors.iter().any(|c| {
                        c[0].abs_diff(px[0]) <= ID_NEAR
                            && c[1].abs_diff(px[1]) <= ID_NEAR
                            && c[2].abs_diff(px[2]) <= ID_NEAR
                    })
                }
            })
            .collect();
        Self {
            width: frame.width as usize,
            height: frame.height as usize,
            fg,
        }
    }

    /// Fraction of pixels in foreground.
    pub fn coverage(&self) -> f64 {
        let total = (self.width * self.height).max(1);
        self.fg.iter().filter(|&&b| b).count() as f64 / total as f64
    }

    /// Foreground centroid normalized by frame height (`(cx / h, cy / h)`), or `None` if empty.
    pub fn centroid(&self) -> Option<[f64; 2]> {
        let (mut sx, mut sy, mut n) = (0.0, 0.0, 0usize);
        for y in 0..self.height {
            let row = y * self.width;
            for x in 0..self.width {
                if self.fg[row + x] {
                    sx += x as f64 + 0.5;
                    sy += y as f64 + 0.5;
                    n += 1;
                }
            }
        }
        let h = self.height.max(1) as f64;
        (n > 0).then(|| [sx / (n as f64 * h), sy / (n as f64 * h)])
    }

    /// 4-connected boundary edge pixels of the foreground mask.
    pub fn boundary(&self) -> Vec<bool> {
        let (w, h) = (self.width, self.height);
        let mut edges = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                if !self.fg[idx] {
                    continue;
                }
                let on_border = x == 0
                    || y == 0
                    || x + 1 == w
                    || y + 1 == h
                    || !self.fg[idx - 1]
                    || !self.fg[idx + 1]
                    || !self.fg[idx - w]
                    || !self.fg[idx + w];
                edges[idx] = on_border;
            }
        }
        edges
    }
}

/// Exact 1D squared Euclidean Distance Transform via the Felzenszwalb-Huttenlocher lower envelope
/// algorithm in $O(n)$ time.
fn edt_1d(f: &[f64], out: &mut [f64], v: &mut [usize], z: &mut [f64]) {
    let n = f.len();
    if n == 0 {
        return;
    }
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    for q in 1..n {
        let fq = f[q];
        if !fq.is_finite() {
            continue;
        }
        loop {
            let vk = v[k];
            let s = ((fq + (q * q) as f64) - (f[vk] + (vk * vk) as f64))
                / (2.0 * (q as f64 - vk as f64));
            if s <= z[k] {
                if k == 0 {
                    v[0] = q;
                    break;
                }
                k -= 1;
            } else {
                k += 1;
                v[k] = q;
                z[k] = s;
                z[k + 1] = f64::INFINITY;
                break;
            }
        }
    }
    k = 0;
    for (q, slot) in out.iter_mut().enumerate().take(n) {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let d = q as f64 - v[k] as f64;
        *slot = d * d + f[v[k]];
    }
}

/// Exact 2D Euclidean Distance Transform of a binary feature grid (`true` = distance 0) in $O(W H)$.
pub fn euclidean_dt(width: usize, height: usize, features: &[bool]) -> Vec<f64> {
    let inf = 1e18;
    let mut tmp = vec![inf; width * height];
    let max_dim = width.max(height).max(1);
    let mut col_in = vec![0.0; height];
    let mut col_out = vec![0.0; height];
    let mut v = vec![0usize; max_dim];
    let mut z = vec![0.0; max_dim + 1];

    // Pass 1: columns.
    for x in 0..width {
        let mut any = false;
        for y in 0..height {
            if features[y * width + x] {
                col_in[y] = 0.0;
                any = true;
            } else {
                col_in[y] = inf;
            }
        }
        if any {
            edt_1d(&col_in, &mut col_out, &mut v, &mut z);
            for y in 0..height {
                tmp[y * width + x] = col_out[y];
            }
        }
    }

    // Pass 2: rows.
    let mut row_out = vec![0.0; width];
    let mut dist = vec![inf; width * height];
    for y in 0..height {
        let row = &tmp[y * width..(y + 1) * width];
        if row.iter().any(|&val| val < inf * 0.5) {
            edt_1d(row, &mut row_out, &mut v, &mut z);
            for x in 0..width {
                dist[y * width + x] = row_out[x].max(0.0).sqrt();
            }
        }
    }
    dist
}

/// Metrics comparing one proxy silhouette mask against one target source mask.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaskScore {
    pub iou: f64,
    pub precision: f64,
    pub recall: f64,
    /// Normalized symmetric Chamfer boundary distance (in shares of frame diagonal, 0 = exact).
    pub chamfer: f64,
    /// Centroid Euclidean offset in frame heights (`0` = exact; `1.0` if one mask is empty).
    pub centroid_off: f64,
}

/// Score two same-sized binary masks using IoU, precision/recall, exact EDT symmetric Chamfer
/// boundary distance, and centroid offset.
pub fn score_masks(proxy: &BinaryMask, target: &BinaryMask) -> MaskScore {
    let (w, h) = (proxy.width, proxy.height);
    if w != target.width || h != target.height || w == 0 || h == 0 {
        return MaskScore {
            iou: 0.0,
            precision: 0.0,
            recall: 0.0,
            chamfer: 1.0,
            centroid_off: 1.0,
        };
    }
    let (mut inter, mut p_cnt, mut t_cnt) = (0usize, 0usize, 0usize);
    for (&p, &t) in proxy.fg.iter().zip(&target.fg) {
        if p {
            p_cnt += 1;
        }
        if t {
            t_cnt += 1;
        }
        if p && t {
            inter += 1;
        }
    }
    let union = p_cnt + t_cnt - inter;
    let iou = if union == 0 {
        1.0
    } else {
        inter as f64 / union as f64
    };
    let precision = if p_cnt == 0 {
        if t_cnt == 0 {
            1.0
        } else {
            0.0
        }
    } else {
        inter as f64 / p_cnt as f64
    };
    let recall = if t_cnt == 0 {
        if p_cnt == 0 {
            1.0
        } else {
            0.0
        }
    } else {
        inter as f64 / t_cnt as f64
    };

    let centroid_off = match (proxy.centroid(), target.centroid()) {
        (Some(a), Some(b)) => (a[0] - b[0]).hypot(a[1] - b[1]),
        (None, None) => 0.0,
        _ => 1.0,
    };

    let diag = (w as f64).hypot(h as f64).max(1.0);
    let chamfer = if p_cnt == 0 && t_cnt == 0 {
        0.0
    } else if p_cnt == 0 || t_cnt == 0 {
        1.0
    } else {
        let pe = proxy.boundary();
        let te = target.boundary();
        let dt_t = euclidean_dt(w, h, &te);
        let dt_p = euclidean_dt(w, h, &pe);
        let dir = |edges: &[bool], dt: &[f64]| -> f64 {
            let (mut s, mut n) = (0.0, 0usize);
            for (&is_e, &d) in edges.iter().zip(dt) {
                if is_e {
                    s += d.min(diag);
                    n += 1;
                }
            }
            if n == 0 {
                0.0
            } else {
                s / (n as f64 * diag)
            }
        };
        0.5 * (dir(&pe, &dt_t) + dir(&te, &dt_p))
    };

    MaskScore {
        iou,
        precision,
        recall,
        chamfer,
        centroid_off,
    }
}

/// Multi-frame proxy-vs-source silhouette evaluation summary.
#[derive(Clone, Debug, PartialEq)]
pub struct SilhouetteReport {
    pub frames: usize,
    pub mean_iou: f64,
    pub min_iou: f64,
    pub worst_frame: usize,
    pub mean_precision: f64,
    pub mean_recall: f64,
    pub mean_chamfer: f64,
    pub mean_centroid_off: f64,
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0 + 0.0
}

fn clip_colors(compositor: &Compositor, clips: &[String]) -> Vec<[u8; 3]> {
    if clips.is_empty() {
        return Vec::new();
    }
    let ids = compositor.ids();
    clips
        .iter()
        .filter_map(|name| ids.iter().find(|(id, _)| id == name).map(|(_, c)| *c))
        .collect()
}

/// Evaluate rendered proxy silhouettes of `clips` (or all clips when empty) in `sequence` against
/// a source matte video file (`matte_path`, white foreground on black).
pub fn silhouette_iou(
    project: &Project,
    sequence: Option<&str>,
    clips: &[String],
    matte_path: &Path,
    rate: u32,
) -> Result<SilhouetteReport> {
    let target_seq = crate::program::program_sequence(project, sequence)?;
    let compositor = Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: Some(target_seq.id.to_string()),
            pass: Pass::Ids,
            hard_edges: true,
            ..ComposeOptions::default()
        },
    )?;
    let colors = clip_colors(&compositor, clips);
    if !clips.is_empty() && colors.is_empty() {
        return Err(EngineError::msg(format!(
            "none of the named clips ({}) draw in sequence `{}`",
            clips.join(", "),
            target_seq.id
        )));
    }
    let scale = (ANALYSIS_HEIGHT / f64::from(target_seq.height.max(1))).min(1.0);
    let first = compositor.frame(Time::ZERO, scale);
    let size = (first.width, first.height);
    let ends = target_seq.duration();

    let mut target_masks: Vec<(Time, BinaryMask)> = Vec::new();
    crate::media::index::small_grey_frames(matte_path, rate.max(1), size, |seconds, grey| {
        if target_masks.len() < MOST_FRAMES
            && let Some(at) = Time::from_seconds(seconds).filter(|at| *at < ends)
        {
            target_masks.push((
                at,
                BinaryMask::from_grey(size.0 as usize, size.1 as usize, grey, 128),
            ));
        }
    })?;
    if target_masks.is_empty() {
        return Err(EngineError::msg(format!(
            "`{}` has no frames within sequence `{}`",
            matte_path.display(),
            target_seq.id
        )));
    }
    Ok(score_silhouette_masks(
        &compositor,
        &colors,
        scale,
        &target_masks,
    ))
}

/// Evaluate proxy silhouettes against pre-extracted `(time, BinaryMask)` target frames.
pub fn score_silhouette_masks(
    compositor: &Compositor,
    colors: &[[u8; 3]],
    scale: f64,
    targets: &[(Time, BinaryMask)],
) -> SilhouetteReport {
    let mut sum_iou = 0.0;
    let mut sum_prec = 0.0;
    let mut sum_rec = 0.0;
    let mut sum_chamfer = 0.0;
    let mut sum_cent = 0.0;
    let mut min_iou = f64::INFINITY;
    let mut worst_frame = 0usize;

    for (idx, (at, target)) in targets.iter().enumerate() {
        let ids = compositor.frame(*at, scale);
        let proxy = BinaryMask::from_ids(&ids, colors);
        let sc = score_masks(&proxy, target);
        sum_iou += sc.iou;
        sum_prec += sc.precision;
        sum_rec += sc.recall;
        sum_chamfer += sc.chamfer;
        sum_cent += sc.centroid_off;
        if sc.iou < min_iou {
            min_iou = sc.iou;
            worst_frame = idx;
        }
    }
    let n = targets.len().max(1) as f64;
    SilhouetteReport {
        frames: targets.len(),
        mean_iou: round4(sum_iou / n),
        min_iou: round4(if min_iou.is_finite() { min_iou } else { 0.0 }),
        worst_frame,
        mean_precision: round4(sum_prec / n),
        mean_recall: round4(sum_rec / n),
        mean_chamfer: round4(sum_chamfer / n),
        mean_centroid_off: round4(sum_cent / n),
    }
}

// ------------------------------------------------------------------ Novel-Viewpoint Set Coverage

/// Coverage measurement from one perturbed novel camera viewpoint.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewCoverage {
    pub name: String,
    pub covered: f64,
    pub empty: f64,
}

/// Summary of how well a reconstructed 3D set covers the frame from nearby novel viewpoints.
#[derive(Clone, Debug, PartialEq)]
pub struct CoverageReport {
    pub at_frame: i64,
    pub focus_depth: f64,
    pub views: Vec<ViewCoverage>,
    pub min_covered: f64,
    pub worst_view: String,
}

fn static_num(clip: &Clip, key: &str, at: Time, default: f64) -> f64 {
    if let Some(p) = clip.props.get(key)
        && let Some(v) = p.value_at(at).as_number()
    {
        return v;
    }
    if let Content::Generator { params, .. } = &clip.content
        && let Some(p) = params.get(key)
        && let Some(v) = p.value_at(at).as_number()
    {
        return v;
    }
    default
}

/// Build a cloned project whose active camera at `at` is replaced by a perturbed novel camera
/// orbiting `(yaw_deg, rise_y)` around the focus point `focus_z` ahead of the original camera.
fn project_with_perturbed_camera(
    project: &Project,
    seq_id: &str,
    at: Time,
    focus_z: f64,
    yaw_deg: f64,
    rise_y: f64,
) -> Option<Project> {
    let mut cloned = project.clone();
    let seq = cloned.sequences.iter_mut().find(|s| s.id == seq_id)?;
    let aspect = f64::from(seq.width.max(1)) / f64::from(seq.height.max(1));

    // Read base camera pose at `at`, or default resting camera at origin.
    let existing_cam = seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| matches!(&c.content, Content::Generator { fx, .. } if fx == "camera"))
        .cloned();
    let (bx, by, bz, bpan, btilt, broll, bfov) = match &existing_cam {
        Some(cam) => {
            let ct = cam.time_at(at);
            (
                static_num(cam, "x", ct, 0.0),
                static_num(cam, "y", ct, 0.0),
                static_num(cam, "z", ct, 0.0),
                static_num(cam, "pan", ct, 0.0),
                static_num(cam, "tilt", ct, 0.0),
                static_num(cam, "roll", ct, 0.0),
                static_num(cam, "fov", ct, 39.597_75),
            )
        }
        None => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 39.597_75),
    };

    // In Kerf world coordinates (frame heights), a camera at `z = 0` sits at `z_world = -z_rest`
    // where `z_rest = 0.5 / tan(fov / 2)` (~1.3737 at default FOV), so a subject at clip depth
    // `focus_z` is `radius = z_rest + (focus_z - bz)` ahead of the eye along the view axis.
    let z_rest = 0.5 / (bfov.clamp(5.0, 170.0).to_radians() / 2.0).tan();
    let rad_pan = bpan.to_radians();
    let rad_tilt = btilt.to_radians();
    let fwd = [
        rad_pan.sin() * rad_tilt.cos(),
        -rad_tilt.sin(),
        rad_pan.cos() * rad_tilt.cos(),
    ];
    let eye_h = [bx * aspect, by, bz - z_rest];
    let radius = (focus_z - eye_h[2]).max(0.3);
    let target = [
        eye_h[0] + fwd[0] * radius,
        eye_h[1] + fwd[1] * radius,
        eye_h[2] + fwd[2] * radius,
    ];
    let rel = [
        eye_h[0] - target[0],
        eye_h[1] - target[1],
        eye_h[2] - target[2],
    ];
    let (s, c) = yaw_deg.to_radians().sin_cos();
    let new_eye_h = [
        target[0] + rel[0] * c + rel[2] * s,
        target[1] + rel[1] - rise_y,
        target[2] - rel[0] * s + rel[2] * c,
    ];
    let look = [
        target[0] - new_eye_h[0],
        target[1] - new_eye_h[1],
        target[2] - new_eye_h[2],
    ];
    let horiz = look[0].hypot(look[2]).max(1e-9);
    let new_pan = look[0].atan2(look[2]).to_degrees();
    let new_tilt = (-look[1]).atan2(horiz).to_degrees();

    // Remove existing camera clips and drop non-3D flat sky backdrops (which otherwise trivially
    // cover 100% of every angle and mask missing 3D set geometry!).
    for track in &mut seq.tracks {
        track.clips.retain(|c| {
            let is_cam = matches!(&c.content, Content::Generator { fx, .. } if fx == "camera");
            !is_cam && c.in_depth()
        });
    }
    let dur = seq.duration().max(seq.rate.time_of(1));
    let mut cam = Clip::new(
        Id::new("__probe_cam").expect("valid id"),
        Content::Generator {
            fx: Id::new("camera").expect("valid id"),
            version: 1,
            params: Default::default(),
        },
        Time::ZERO,
        dur,
    );
    for (k, v) in [
        ("x", new_eye_h[0] / aspect),
        ("y", new_eye_h[1]),
        ("z", new_eye_h[2] + z_rest),
    ] {
        cam.props
            .insert(k.to_owned(), Param::Static(Value::Number(v)));
    }
    if let Content::Generator { params, .. } = &mut cam.content {
        for (k, v) in [
            ("pan", new_pan),
            ("tilt", new_tilt),
            ("roll", broll),
            ("fov", bfov),
        ] {
            params.insert(k.to_owned(), Param::Static(Value::Number(v)));
        }
    }
    let track_id = Id::new("__V_probe").expect("valid id");
    let mut track = Track::new(track_id, TrackKind::Video);
    track.clips.push(cam);
    seq.tracks.push(track);
    Some(cloned)
}

/// Measure 3D set coverage from 5 viewpoints (original, orbit ±45°, orbit +90°, crane up) at
/// `at` (defaults to Frame 0). Flat out-of-depth backdrops are excluded so only real 3D geometry
/// counts as coverage.
pub fn novel_coverage(
    project: &Project,
    sequence: Option<&str>,
    at: Time,
    focus_depth: f64,
) -> Result<CoverageReport> {
    let target_seq = crate::program::program_sequence(project, sequence)?;
    let seq_id = target_seq.id.as_str();
    let focus_z = focus_depth.clamp(0.3, 50.0);
    let scale = (144.0 / f64::from(target_seq.height.max(1))).min(1.0);
    let probes = [
        ("original", 0.0, 0.0),
        ("orbit_r45", 45.0, 0.0),
        ("orbit_l45", -45.0, 0.0),
        ("orbit_r90", 90.0, 0.0),
        ("crane_up", 0.0, 0.6),
    ];
    let mut views = Vec::with_capacity(probes.len());
    let mut min_covered = f64::INFINITY;
    let mut worst_view = String::new();
    for (name, yaw, rise) in probes {
        let Some(perturbed) =
            project_with_perturbed_camera(project, seq_id, at, focus_z, yaw, rise)
        else {
            continue;
        };
        let comp = Compositor::new(
            &perturbed,
            Catalog::builtin(),
            &ComposeOptions {
                sequence: Some(seq_id.to_owned()),
                pass: Pass::Ids,
                hard_edges: true,
                ..ComposeOptions::default()
            },
        )?;
        let frame = comp.frame(at, scale);
        let mask = BinaryMask::from_ids(&frame, &[]);
        let covered = mask.coverage();
        let empty = (1.0 - covered).max(0.0);
        if covered < min_covered {
            min_covered = covered;
            worst_view = name.to_owned();
        }
        views.push(ViewCoverage {
            name: name.to_owned(),
            covered: round4(covered),
            empty: round4(empty),
        });
    }
    Ok(CoverageReport {
        at_frame: target_seq.rate.frames_round(at),
        focus_depth: focus_z,
        views,
        min_covered: round4(if min_covered.is_finite() {
            min_covered
        } else {
            0.0
        }),
        worst_view,
    })
}

// ------------------------------------------------------------------ Bilevel Continuous Proxy Fit

/// Result of Bilevel continuous 3D pose & scale optimization (`fit_proxy`).
#[derive(Clone, Debug, PartialEq)]
pub struct FitProxyResult {
    pub clip: String,
    pub before: SilhouetteReport,
    pub after: SilhouetteReport,
    /// Fitted clip properties `(x, y, z, scale, rotate_y)`.
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub scale: f64,
    pub rotate_y: f64,
    /// Ready-to-run Kerf edit line applying the fitted pose.
    pub script: String,
    pub evaluations: usize,
    pub elapsed_ms: u64,
}

fn set_clip_pose(project: &mut Project, seq_id: &str, clip_id: &str, p: [f64; 5]) -> bool {
    let Some(seq) = project.sequences.iter_mut().find(|s| s.id == seq_id) else {
        return false;
    };
    for track in &mut seq.tracks {
        for clip in &mut track.clips {
            if clip.id.as_str() == clip_id {
                clip.props
                    .insert("x".to_owned(), Param::Static(Value::Number(p[0])));
                clip.props
                    .insert("y".to_owned(), Param::Static(Value::Number(p[1])));
                clip.props
                    .insert("z".to_owned(), Param::Static(Value::Number(p[2])));
                clip.props
                    .insert("scale".to_owned(), Param::Static(Value::Number(p[3])));
                clip.props
                    .insert("rotate_y".to_owned(), Param::Static(Value::Number(p[4])));
                return true;
            }
        }
    }
    false
}

/// Bilevel inner numerical solver: refines a coarsely placed 3D proxy clip `(x, y, z, scale,
/// rotate_y)` against target silhouette masks `(time, BinaryMask)` by minimizing exact EDT
/// symmetric Chamfer boundary distance + `(1 - IoU)` + centroid offset via multi-scale adaptive
/// coordinate pattern search + conjugate steps.
pub fn fit_proxy_masks(
    project: &Project,
    sequence: Option<&str>,
    clip_id: &str,
    targets: &[(Time, BinaryMask)],
    fit_scale: f64,
    max_evals: usize,
) -> Result<FitProxyResult> {
    if targets.is_empty() {
        return Err(EngineError::msg(
            "fit_proxy requires at least one target mask",
        ));
    }
    let started = Instant::now();
    let target_seq = crate::program::program_sequence(project, sequence)?;
    let seq_id = target_seq.id.as_str();
    let clip = target_seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| c.id.as_str() == clip_id)
        .ok_or_else(|| {
            EngineError::msg(format!("clip `{clip_id}` not found in sequence `{seq_id}`"))
        })?;

    let t0 = clip.time_at(targets[0].0);
    let init = [
        static_num(clip, "x", t0, 0.0),
        static_num(clip, "y", t0, 0.0),
        static_num(clip, "z", t0, 2.0),
        static_num(clip, "scale", t0, 1.0).max(0.05),
        static_num(clip, "rotate_y", t0, 0.0),
    ];

    // Precompute target boundary EDT once for every target frame (eliminates half the EDT cost!).
    struct TargetEdt {
        boundary: Vec<bool>,
        dt: Vec<f64>,
        centroid: Option<[f64; 2]>,
        fg_count: usize,
    }
    let target_edts: Vec<TargetEdt> = targets
        .iter()
        .map(|(_, mask)| {
            let fg_count = mask.fg.iter().filter(|&&b| b).count();
            let boundary = mask.boundary();
            let dt = if fg_count > 0 {
                euclidean_dt(mask.width, mask.height, &boundary)
            } else {
                Vec::new()
            };
            TargetEdt {
                boundary,
                dt,
                centroid: mask.centroid(),
                fg_count,
            }
        })
        .collect();

    let clip_vec = vec![clip_id.to_owned()];
    let evaluations = std::cell::Cell::new(0usize);

    let eval_loss = |cand: [f64; 5]| -> (f64, SilhouetteReport) {
        evaluations.set(evaluations.get() + 1);
        let mut proj = project.clone();
        set_clip_pose(&mut proj, seq_id, clip_id, cand);
        let Ok(comp) = Compositor::new(
            &proj,
            Catalog::builtin(),
            &ComposeOptions {
                sequence: Some(seq_id.to_owned()),
                pass: Pass::Ids,
                hard_edges: true,
                accel: kerf_compose::Accel::Never,
                ..ComposeOptions::default()
            },
        ) else {
            return (
                1e6,
                SilhouetteReport {
                    frames: targets.len(),
                    mean_iou: 0.0,
                    min_iou: 0.0,
                    worst_frame: 0,
                    mean_precision: 0.0,
                    mean_recall: 0.0,
                    mean_chamfer: 1.0,
                    mean_centroid_off: 1.0,
                },
            );
        };
        let colors = clip_colors(&comp, &clip_vec);
        let mut total_loss = 0.0;
        let (mut s_iou, mut s_p, mut s_r, mut s_ch, mut s_c) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let mut min_iou = f64::INFINITY;
        let mut worst = 0usize;
        for (idx, ((at, target), tedt)) in targets.iter().zip(&target_edts).enumerate() {
            let (t_edge, t_dt, t_cent, t_cnt) =
                (&tedt.boundary, &tedt.dt, &tedt.centroid, &tedt.fg_count);
            let ids = comp.frame(*at, fit_scale);
            let proxy = BinaryMask::from_ids(&ids, &colors);
            let (w, h) = (proxy.width, proxy.height);
            let diag = (w as f64).hypot(h as f64).max(1.0);

            let (mut inter, mut p_cnt) = (0usize, 0usize);
            for (&p, &t) in proxy.fg.iter().zip(&target.fg) {
                if p {
                    p_cnt += 1;
                    if t {
                        inter += 1;
                    }
                }
            }
            let union = p_cnt + *t_cnt - inter;
            let iou = if union == 0 {
                1.0
            } else {
                inter as f64 / union as f64
            };
            let prec = if p_cnt == 0 {
                if *t_cnt == 0 {
                    1.0
                } else {
                    0.0
                }
            } else {
                inter as f64 / p_cnt as f64
            };
            let rec = if *t_cnt == 0 {
                if p_cnt == 0 {
                    1.0
                } else {
                    0.0
                }
            } else {
                inter as f64 / *t_cnt as f64
            };
            let cent_off = match (proxy.centroid(), *t_cent) {
                (Some(a), Some(b)) => (a[0] - b[0]).hypot(a[1] - b[1]),
                (None, None) => 0.0,
                _ => 1.0,
            };
            let chamfer = if p_cnt == 0 && *t_cnt == 0 {
                0.0
            } else if p_cnt == 0 || *t_cnt == 0 {
                1.0
            } else {
                let p_edge = proxy.boundary();
                let p_dt = euclidean_dt(w, h, &p_edge);
                let dir = |edges: &[bool], dt: &[f64]| -> f64 {
                    let (mut s, mut n) = (0.0, 0usize);
                    for (&e, &d) in edges.iter().zip(dt) {
                        if e {
                            s += d.min(diag);
                            n += 1;
                        }
                    }
                    if n == 0 {
                        0.0
                    } else {
                        s / (n as f64 * diag)
                    }
                };
                0.5 * (dir(&p_edge, t_dt) + dir(t_edge, &p_dt))
            };
            let loss = (1.0 - iou) + 3.0 * chamfer + 0.6 * cent_off;
            total_loss += loss;
            s_iou += iou;
            s_p += prec;
            s_r += rec;
            s_ch += chamfer;
            s_c += cent_off;
            if iou < min_iou {
                min_iou = iou;
                worst = idx;
            }
        }
        let n = targets.len().max(1) as f64;
        (
            total_loss / n,
            SilhouetteReport {
                frames: targets.len(),
                mean_iou: round4(s_iou / n),
                min_iou: round4(if min_iou.is_finite() { min_iou } else { 0.0 }),
                worst_frame: worst,
                mean_precision: round4(s_p / n),
                mean_recall: round4(s_r / n),
                mean_chamfer: round4(s_ch / n),
                mean_centroid_off: round4(s_c / n),
            },
        )
    };

    let (mut best_loss, before) = eval_loss(init);
    let mut best_p = init;
    let mut best_report = before.clone();

    // Multi-scale adaptive Hooke-Jeeves / pattern search over (x, y, z, scale, rotate_y):
    // handles discrete rasterized objective smoothly with quadratic-like momentum steps.
    let mut steps = [0.22, 0.22, 0.50, 0.30, 18.0];
    let min_steps = [0.002, 0.002, 0.01, 0.005, 0.5];
    let clamp_param = |mut p: [f64; 5]| -> [f64; 5] {
        p[0] = p[0].clamp(-4.0, 4.0);
        p[1] = p[1].clamp(-4.0, 4.0);
        p[2] = p[2].clamp(0.15, 40.0);
        p[3] = p[3].clamp(0.05, 20.0);
        p[4] = p[4].clamp(-180.0, 180.0);
        p
    };

    let budget = max_evals.max(20);
    while evaluations.get() < budget {
        let prev_p = best_p;
        let mut improved = false;
        for axis in 0..5 {
            if evaluations.get() >= budget || steps[axis] < min_steps[axis] {
                continue;
            }
            for dir in [1.0f64, -1.0f64] {
                if evaluations.get() >= budget {
                    break;
                }
                let mut cand = best_p;
                if axis == 3 {
                    // Multiplicative step for scale so shrinking and growing are symmetric.
                    cand[3] *= (1.0 + dir * steps[3]).max(0.1);
                } else {
                    cand[axis] += dir * steps[axis];
                }
                cand = clamp_param(cand);
                let (loss, rep) = eval_loss(cand);
                if loss + 1e-6 < best_loss {
                    best_loss = loss;
                    best_p = cand;
                    best_report = rep;
                    improved = true;
                    break;
                }
            }
        }
        // Hooke-Jeeves momentum step along the net improvement direction.
        if improved && evaluations.get() < budget {
            let mut extrapolated = best_p;
            for axis in 0..5 {
                extrapolated[axis] += 0.8 * (best_p[axis] - prev_p[axis]);
            }
            extrapolated = clamp_param(extrapolated);
            let (loss, rep) = eval_loss(extrapolated);
            if loss + 1e-6 < best_loss {
                best_loss = loss;
                best_p = extrapolated;
                best_report = rep;
            }
        } else {
            let mut any_active = false;
            for axis in 0..5 {
                steps[axis] *= 0.5;
                if steps[axis] >= min_steps[axis] {
                    any_active = true;
                }
            }
            if !any_active || best_loss < 0.015 {
                break;
            }
        }
    }

    let r4 = |v: f64| round4(v);
    let script = format!(
        "set {clip_id} x={} y={} z={} scale={} rotate_y={}",
        r4(best_p[0]),
        r4(best_p[1]),
        r4(best_p[2]),
        r4(best_p[3]),
        r4(best_p[4]),
    );
    Ok(FitProxyResult {
        clip: clip_id.to_owned(),
        before,
        after: best_report,
        x: r4(best_p[0]),
        y: r4(best_p[1]),
        z: r4(best_p[2]),
        scale: r4(best_p[3]),
        rotate_y: r4(best_p[4]),
        script,
        evaluations: evaluations.get(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Bilevel proxy fitting reading target matte frames directly from `matte_path`.
pub fn fit_proxy_video(
    project: &Project,
    sequence: Option<&str>,
    clip_id: &str,
    matte_path: &Path,
    rate: u32,
    sample_frames: usize,
) -> Result<FitProxyResult> {
    let target_seq = crate::program::program_sequence(project, sequence)?;
    let scale = (FIT_HEIGHT / f64::from(target_seq.height.max(1))).min(1.0);
    let comp = Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: Some(target_seq.id.to_string()),
            pass: Pass::Ids,
            hard_edges: true,
            accel: kerf_compose::Accel::Never,
            ..ComposeOptions::default()
        },
    )?;
    let probe = comp.frame(Time::ZERO, scale);
    let size = (probe.width, probe.height);
    let ends = target_seq.duration();
    let mut all: Vec<(Time, BinaryMask)> = Vec::new();
    crate::media::index::small_grey_frames(matte_path, rate.max(1), size, |seconds, grey| {
        if let Some(at) = Time::from_seconds(seconds).filter(|at| *at < ends) {
            all.push((
                at,
                BinaryMask::from_grey(size.0 as usize, size.1 as usize, grey, 128),
            ));
        }
    })?;
    if all.is_empty() {
        return Err(EngineError::msg(format!(
            "`{}` has no frames within sequence `{}`",
            matte_path.display(),
            target_seq.id
        )));
    }
    // Evenly subsample up to `sample_frames` keyframes for fast fitting.
    let take_k = sample_frames.clamp(1, all.len());
    let chosen: Vec<(Time, BinaryMask)> = if take_k >= all.len() {
        all
    } else {
        (0..take_k)
            .map(|i| {
                let idx = i * (all.len() - 1) / (take_k - 1).max(1);
                all[idx].clone()
            })
            .collect()
    };
    fit_proxy_masks(project, sequence, clip_id, &chosen, scale, 120)
}

// ------------------------------------------------------------------ Submodular View Selection

/// Result of submodular max-coverage multi-view reference frame selection.
#[derive(Clone, Debug, PartialEq)]
pub struct RefSelection {
    /// Selected frame indices (always begins with `0`).
    pub frames: Vec<i64>,
    /// Total world-normal visibility coverage achieved by Frame 0 alone (`0..=1`).
    pub frame0_coverage: f64,
    /// Coverage achieved by the `k` submodularly selected frames (`0..=1`).
    pub selected_coverage: f64,
    /// Coverage baseline achieved by `k` uniformly spaced frames (`0..=1`).
    pub uniform_coverage: f64,
    /// Ready-to-use `first=... ref=...` recipe arguments (when a media path is supplied).
    pub recipe_args: Option<String>,
}

/// Camera world basis `(right, down, forward)` for `sequence` at time `at`.
fn camera_basis_at(seq: &Sequence, at: Time) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let cam = seq
        .tracks
        .iter()
        .flat_map(|t| &t.clips)
        .find(|c| matches!(&c.content, Content::Generator { fx, .. } if fx == "camera"));
    let (pan, tilt, roll) = match cam {
        Some(c) => {
            let ct = c.time_at(at);
            (
                static_num(c, "pan", ct, 0.0).to_radians(),
                static_num(c, "tilt", ct, 0.0).to_radians(),
                static_num(c, "roll", ct, 0.0).to_radians(),
            )
        }
        None => (0.0, 0.0, 0.0),
    };
    // Kerf camera: yaw (pan right around +Y), pitch (tilt up around +X), roll (clockwise around +Z).
    let (sp, cp) = pan.sin_cos();
    let (st, ct) = tilt.sin_cos();
    let (sr, cr) = roll.sin_cos();
    let fwd = [sp * ct, -st, cp * ct];
    let r0 = [cp, 0.0, -sp];
    let d0 = [sp * st, ct, cp * st];
    let right = [
        r0[0] * cr + d0[0] * sr,
        r0[1] * cr + d0[1] * sr,
        r0[2] * cr + d0[2] * sr,
    ];
    let down = [
        d0[0] * cr - r0[0] * sr,
        d0[1] * cr - r0[1] * sr,
        d0[2] * cr - r0[2] * sr,
    ];
    (right, down, fwd)
}

/// Discretize a world-space unit normal into `AZ_BINS * EL_BINS` spherical bins.
const AZ_BINS: usize = 16;
const EL_BINS: usize = 8;
const TOTAL_NORMAL_BINS: usize = AZ_BINS * EL_BINS;

fn normal_bin(nw: [f64; 3]) -> usize {
    let az = nw[0].atan2(nw[2]) + std::f64::consts::PI; // [0, 2pi]
    let el = nw[1].clamp(-1.0, 1.0).acos(); // [0, pi]
    let ia = ((az / std::f64::consts::TAU) * AZ_BINS as f64).floor() as usize % AZ_BINS;
    let ie = ((el / std::f64::consts::PI) * EL_BINS as f64)
        .floor()
        .clamp(0.0, (EL_BINS - 1) as f64) as usize;
    ie * AZ_BINS + ia
}

/// Select `k` source frames (anchored at Frame 0) maximizing submodular world-space surface
/// orientation visibility coverage across the 3D scene or specified `clips`.
pub fn select_refs(
    project: &Project,
    sequence: Option<&str>,
    clips: &[String],
    k: usize,
    media_path: Option<&str>,
) -> Result<RefSelection> {
    let seq = crate::program::program_sequence(project, sequence)?;
    let total_frames = seq.rate.frames_round(seq.duration()).max(1);
    let k = k.clamp(1, total_frames as usize);
    let sample_count = (total_frames as usize).min(24).max(k);
    let candidates: Vec<i64> = if sample_count == 1 {
        vec![0]
    } else {
        let mut out: Vec<i64> = (0..sample_count)
            .map(|i| {
                ((i as f64) * ((total_frames - 1) as f64) / ((sample_count - 1) as f64)).round()
                    as i64
            })
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    };

    let scale = (144.0 / f64::from(seq.height.max(1))).min(1.0);
    let comps = Compositor::passes(
        project,
        Catalog::builtin(),
        &[
            ComposeOptions {
                sequence: Some(seq.id.to_string()),
                pass: Pass::Normals,
                ..ComposeOptions::default()
            },
            ComposeOptions {
                sequence: Some(seq.id.to_string()),
                pass: Pass::Ids,
                hard_edges: true,
                ..ComposeOptions::default()
            },
        ],
    )?;
    let (norm_comp, ids_comp) = (&comps[0], &comps[1]);
    let colors = clip_colors(ids_comp, clips);

    // Build per-candidate world-normal visibility histograms weighted by frontal cosine `n_c.z`.
    let mut histograms: Vec<[f64; TOTAL_NORMAL_BINS]> = Vec::with_capacity(candidates.len());
    let mut bin_max = [0.0f64; TOTAL_NORMAL_BINS];

    for &frame_idx in &candidates {
        let at = seq.rate.time_of(frame_idx);
        let mut drawn = Compositor::draw_passes(&[norm_comp, ids_comp], at, scale);
        let ids_frame = drawn.pop().expect("ids");
        let norm_frame = drawn.pop().expect("normals");
        let mask = BinaryMask::from_ids(&ids_frame, &colors);
        let (cam_r, cam_d, cam_f) = camera_basis_at(seq, at);
        let mut hist = [0.0f64; TOTAL_NORMAL_BINS];
        for (px, &is_fg) in norm_frame.rgba.as_chunks::<4>().0.iter().zip(&mask.fg) {
            if !is_fg || (px[0] == 0 && px[1] == 0 && px[2] == 0) {
                continue;
            }
            // Decode camera-space normal: nx right, ny up (-down), nz toward camera (-forward).
            let nx = (f64::from(px[0]) / 255.0) * 2.0 - 1.0;
            let ny = (f64::from(px[1]) / 255.0) * 2.0 - 1.0;
            let nz = (f64::from(px[2]) / 255.0) * 2.0 - 1.0;
            let frontal = nz.max(0.0);
            if frontal <= 0.05 {
                continue;
            }
            let nw = [
                cam_r[0] * nx - cam_d[0] * ny - cam_f[0] * nz,
                cam_r[1] * nx - cam_d[1] * ny - cam_f[1] * nz,
                cam_r[2] * nx - cam_d[2] * ny - cam_f[2] * nz,
            ];
            let len = (nw[0] * nw[0] + nw[1] * nw[1] + nw[2] * nw[2])
                .sqrt()
                .max(1e-9);
            let bin = normal_bin([nw[0] / len, nw[1] / len, nw[2] / len]);
            hist[bin] += frontal;
        }
        for b in 0..TOTAL_NORMAL_BINS {
            if hist[b] > bin_max[b] {
                bin_max[b] = hist[b];
            }
        }
        histograms.push(hist);
    }

    let active_bins: Vec<usize> = (0..TOTAL_NORMAL_BINS)
        .filter(|&b| bin_max[b] > 1e-6)
        .collect();
    let score_subset = |indices: &[usize]| -> f64 {
        if active_bins.is_empty() {
            return 1.0;
        }
        let mut sum = 0.0;
        for &b in &active_bins {
            let best = indices
                .iter()
                .map(|&i| histograms[i][b])
                .fold(0.0f64, f64::max);
            sum += best / bin_max[b];
        }
        sum / active_bins.len() as f64
    };

    // Frame 0 is mandatory anchor; greedily add k-1 frames maximizing marginal submodular gain.
    let mut selected_idx = vec![0usize];
    let mut current_best = [0.0f64; TOTAL_NORMAL_BINS];
    for &b in &active_bins {
        current_best[b] = histograms[0][b];
    }
    let frame0_coverage = score_subset(&selected_idx);

    while selected_idx.len() < k && selected_idx.len() < candidates.len() {
        let mut best_cand = None;
        let mut best_gain = -1.0f64;
        for (ci, hist) in histograms.iter().enumerate().take(candidates.len()) {
            if selected_idx.contains(&ci) {
                continue;
            }
            let mut gain = 0.0;
            for &b in &active_bins {
                let inc = (hist[b] - current_best[b]).max(0.0);
                gain += inc / bin_max[b];
            }
            if gain > best_gain {
                best_gain = gain;
                best_cand = Some(ci);
            }
        }
        let Some(chosen) = best_cand else { break };
        selected_idx.push(chosen);
        for &b in &active_bins {
            current_best[b] = current_best[b].max(histograms[chosen][b]);
        }
    }

    let selected_coverage = score_subset(&selected_idx);

    // Uniform baseline for empirical comparison.
    let uniform_idx: Vec<usize> = if k <= 1 || candidates.len() <= 1 {
        vec![0]
    } else {
        let mut u: Vec<usize> = (0..k)
            .map(|i| (i * (candidates.len() - 1)) / (k - 1))
            .collect();
        u.sort_unstable();
        u.dedup();
        u
    };
    let uniform_coverage = score_subset(&uniform_idx);

    selected_idx.sort_unstable();
    let frames: Vec<i64> = selected_idx.iter().map(|&i| candidates[i]).collect();

    let recipe_args = media_path.map(|path| {
        let mut parts = vec![format!("first={path}@{}f", frames[0])];
        for &f in frames.iter().skip(1) {
            parts.push(format!("ref={path}@{f}f"));
        }
        parts.join(" ")
    });

    Ok(RefSelection {
        frames,
        frame0_coverage: round4(frame0_coverage),
        selected_coverage: round4(selected_coverage),
        uniform_coverage: round4(uniform_coverage),
        recipe_args,
    })
}

// ------------------------------------------------------------------ Epistemic Precision Trust Map

/// Compute a per-pixel conditioning precision weight (`0..=255`) for spatial precision-weighted
/// diffusion (`guide_trust=`):
/// - `255`: interior of confirmed subject geometry (both proxy & source agree, or intentional VFX
///   subject core).
/// - `150`: mismatch boundary band (proxy XOR source) — relaxed conditioning so the renderer fixes
///   rough proxy silhouettes using the first frame instead of copying proxy errors.
/// - `96`: background set — softer guidance so foliage/fur/sky stay photorealistic rather than CG.
pub fn epistemic_trust(proxy_subject: &BinaryMask, source_subject: &BinaryMask) -> Vec<u8> {
    let n = proxy_subject.width * proxy_subject.height;
    let mut out = vec![96u8; n];
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        let p = proxy_subject.fg.get(i).copied().unwrap_or(false);
        let s = source_subject.fg.get(i).copied().unwrap_or(false);
        *slot = match (p, s) {
            (true, true) => 255,
            (true, false) | (false, true) => 150,
            (false, false) => 96,
        };
    }
    out
}

/// Summary of a written epistemic conditioning trust video (`guide_trust`).
#[derive(Clone, Debug, PartialEq)]
pub struct TrustReport {
    pub frames: usize,
    pub confirmed_share: f64,
    pub boundary_share: f64,
    pub bg_share: f64,
}

/// Write a greyscale epistemic precision trust video (`guide_trust`) comparing proxy silhouettes
/// (`Pass::Ids`) of `clips` against a source matte video (`matte_path`) at the sequence's own size
/// and rate.
pub fn write_epistemic_trust_video(
    project: &Project,
    sequence: Option<&str>,
    clips: &[String],
    matte_path: &Path,
    out_path: &Path,
) -> Result<TrustReport> {
    use std::io::Write as _;
    use std::process::Stdio;

    let seq = crate::program::program_sequence(project, sequence)?;
    let fps = sequence_fps(seq.rate);
    let comp = Compositor::new(
        project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: Some(seq.id.to_string()),
            pass: Pass::Ids,
            hard_edges: true,
            ..ComposeOptions::default()
        },
    )?;
    let colors = clip_colors(&comp, clips);
    if !clips.is_empty() && colors.is_empty() {
        return Err(EngineError::msg(format!(
            "none of the named clips ({}) draw in sequence `{}`",
            clips.join(", "),
            seq.id
        )));
    }
    let size = (seq.width.max(2) & !1, seq.height.max(2) & !1);
    let ends = seq.duration();

    let mut source_frames: Vec<(Time, BinaryMask)> = Vec::new();
    crate::media::index::small_grey_frames(matte_path, fps, size, |seconds, grey| {
        if let Some(at) = Time::from_seconds(seconds).filter(|at| *at < ends) {
            source_frames.push((
                at,
                BinaryMask::from_grey(size.0 as usize, size.1 as usize, grey, 128),
            ));
        }
    })?;
    if source_frames.is_empty() {
        return Err(EngineError::msg(format!(
            "`{}` has no frames within sequence `{}`",
            matte_path.display(),
            seq.id
        )));
    }
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd =
        crate::process::ffmpeg::hidden_command(crate::process::ffmpeg::resolve_ffmpeg_bin());
    cmd.args([
        "-y",
        "-v",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "-s",
        &format!("{}x{}", size.0, size.1),
        "-r",
        &fps.to_string(),
        "-i",
        "-",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "18",
    ])
    .arg(out_path)
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    let mut child = kerf_sidecar::Sidecar::start_uncancellable(&mut cmd)?;
    let stderr_handle = crate::process::sidecar::drain_stderr(child.stderr.take());

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| EngineError::msg("ffmpeg stdin unavailable for epistemic trust video"))?;

    let mut confirmed = 0u64;
    let mut boundary = 0u64;
    let mut bg = 0u64;
    let scale = f64::from(size.1) / f64::from(seq.height.max(1));

    for (at, src_mask) in &source_frames {
        let ids = comp.frame(*at, scale);
        let mut proxy_mask = BinaryMask::from_ids(&ids, &colors);
        // Guard against 1px rounding differences when height was odd.
        if proxy_mask.width != src_mask.width || proxy_mask.height != src_mask.height {
            let mut resized = vec![false; src_mask.width * src_mask.height];
            for y in 0..src_mask.height {
                let sy = (y * proxy_mask.height / src_mask.height.max(1))
                    .min(proxy_mask.height.saturating_sub(1));
                for x in 0..src_mask.width {
                    let sx = (x * proxy_mask.width / src_mask.width.max(1))
                        .min(proxy_mask.width.saturating_sub(1));
                    resized[y * src_mask.width + x] = proxy_mask.fg[sy * proxy_mask.width + sx];
                }
            }
            proxy_mask = BinaryMask {
                width: src_mask.width,
                height: src_mask.height,
                fg: resized,
            };
        }
        let trust = epistemic_trust(&proxy_mask, src_mask);
        for &v in &trust {
            match v {
                255 => confirmed += 1,
                150 => boundary += 1,
                _ => bg += 1,
            }
        }
        stdin.write_all(&trust)?;
    }
    drop(stdin);
    let status = child.wait()?;
    let msg = stderr_handle.join().unwrap_or_default();
    if !status.success() {
        return Err(EngineError::msg(format!(
            "ffmpeg failed writing epistemic trust video `{}`: {}",
            out_path.display(),
            msg.trim()
        )));
    }
    let total = (confirmed + boundary + bg).max(1) as f64;
    Ok(TrustReport {
        frames: source_frames.len(),
        confirmed_share: round4(confirmed as f64 / total),
        boundary_share: round4(boundary as f64 / total),
        bg_share: round4(bg as f64 / total),
    })
}

/// Helper: resolve sequence frame rate as rounded integer fps.
pub fn sequence_fps(rate: Rate) -> u32 {
    rate.fps().round().max(1.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use kerf_lang::parse_document;

    fn make_box_scene(x: f64, y: f64, z: f64, scale: f64, rot_y: f64) -> Project {
        let doc = format!(
            "kerf 1\n\
             project name=\"fit\"\n\
             sequence s1 rate=16 size=320x180 audio=48000\n  \
               track V1 video\n    \
                 clip car gen=mesh@1 at=0f dur=16f\n      \
                   set kind=box width=0.7 height=0.35 length=0.4 color=#cc3030 x={x} y={y} z={z} scale={scale} rotate_y={rot_y}\n"
        );
        parse_document(&doc, Catalog::builtin()).unwrap().project
    }

    #[test]
    fn bilevel_fit_recovers_perturbed_3d_pose_from_silhouette() {
        // Ground-truth pose vs coarsely misplaced initial VLM guess.
        let truth = make_box_scene(0.18, -0.06, 2.2, 1.15, 22.0);
        let coarse = make_box_scene(-0.08, 0.14, 3.1, 0.78, 0.0);

        let scale = (FIT_HEIGHT / 180.0_f64).min(1.0);
        let truth_comp = Compositor::new(
            &truth,
            Catalog::builtin(),
            &ComposeOptions {
                sequence: Some("s1".to_owned()),
                pass: Pass::Ids,
                hard_edges: true,
                accel: kerf_compose::Accel::Never,
                ..ComposeOptions::default()
            },
        )
        .unwrap();
        let target_frame = truth_comp.frame(Time::ZERO, scale);
        let target_mask = BinaryMask::from_ids(&target_frame, &[]);

        let res = fit_proxy_masks(
            &coarse,
            Some("s1"),
            "car",
            &[(Time::ZERO, target_mask)],
            scale,
            140,
        )
        .unwrap();

        assert!(
            res.before.mean_iou < 0.35,
            "initial coarse guess should have low IoU: {}",
            res.before.mean_iou
        );
        assert!(
            res.after.mean_iou > 0.85,
            "bilevel fit should recover high IoU (>0.85): before={} after={} script={}",
            res.before.mean_iou,
            res.after.mean_iou,
            res.script
        );
        assert!(res.after.mean_chamfer < res.before.mean_chamfer * 0.25);
    }

    #[test]
    fn submodular_ref_selection_increases_3d_surface_coverage_on_orbit() {
        let doc = "kerf 1\n\
            project name=\"orbit\"\n\
            sequence s1 rate=16 size=320x180 audio=48000\n  \
              track V1 video\n    \
                clip subject gen=mesh@1 at=0f dur=32f\n      \
                  set kind=box width=0.6 height=0.5 length=0.8 z=2.5 color=#ffffff\n  \
              track V2 video\n    \
                clip cam gen=camera@1 at=0f dur=32f\n      \
                  set x={0f:0 8f:1.4 16f:0 24f:-1.4 31f:0} z={0f:0 8f:2.5 16f:5.0 24f:2.5 31f:0} pan={0f:0 8f:-90 16f:-180 24f:-270 31f:-360}\n";
        let proj = parse_document(doc, Catalog::builtin()).unwrap().project;
        let sel = select_refs(
            &proj,
            Some("s1"),
            &["subject".to_owned()],
            4,
            Some("footage/car.mp4"),
        )
        .unwrap();
        assert_eq!(sel.frames.len(), 4);
        assert_eq!(sel.frames[0], 0);
        assert!(
            sel.selected_coverage > sel.frame0_coverage + 0.30,
            "4 submodular views must cover substantially more 3D surface than frame 0 alone: f0={} sel={}",
            sel.frame0_coverage,
            sel.selected_coverage
        );
        assert!(
            sel.selected_coverage >= sel.uniform_coverage - 1e-4,
            "submodular selection should match or beat uniform sampling: sel={} unif={}",
            sel.selected_coverage,
            sel.uniform_coverage
        );
        assert!(sel
            .recipe_args
            .as_deref()
            .unwrap()
            .starts_with("first=footage/car.mp4@0f "));
    }

    #[test]
    fn novel_coverage_flags_missing_side_geometry() {
        // A single flat card in front of camera covers the original view, but drops sharply at 90° orbit!
        let doc = "kerf 1\n\
            project name=\"cov\"\n\
            sequence s1 rate=16 size=320x180 audio=48000\n  \
              track V1 video\n    \
                clip card gen=solid@1 at=0f dur=16f\n      \
                  set color=#405060 three_d=true z=2.0 scale=2.0\n";
        let proj = parse_document(doc, Catalog::builtin()).unwrap().project;
        let cov = novel_coverage(&proj, Some("s1"), Time::ZERO, 2.0).unwrap();
        let orig = cov.views.iter().find(|v| v.name == "original").unwrap();
        let r90 = cov.views.iter().find(|v| v.name == "orbit_r90").unwrap();
        assert!(orig.covered > 0.5, "original view covered: {orig:?}");
        assert!(
            r90.covered < 0.05,
            "flat card seen edge-on at 90° orbit must expose empty void: {r90:?}"
        );
        assert_eq!(cov.worst_view, "orbit_r90");
    }
}
