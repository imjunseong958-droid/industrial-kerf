//! How well an authored scene reproduces a reference video, with no matte: the measure an author
//! refines a scene against, which of the scene's numbers the picture does not fix, and a fit of
//! the numbers the author leaves to it.
//!
//! The scene splits each frame into regions, one a clip it draws. A scene that matches the
//! reference puts each region over pixels of one look, so the reference's colours cost the fewest
//! bits to say region by region: the code length of the reference under the scene's partition is
//! the loss ([`SceneMatch::bits_per_px`]). That is region competition (Zhu and Yuille 1996) with
//! the regions drawn by a renderer, as region-based pose tracking does it (PWP3D, Prisacariu and
//! Reid 2012); as a code length it needs no weight between a region's fit and its size. Each
//! region's colours are an adaptive code whose Dirichlet prior is the reference's own colours, a
//! region's pseudo-counts [`SHRINK`] of them: a small region is not let off the colours that are
//! rare everywhere (the soft colours of anti-aliased edges), which a flat prior would let it take
//! for less than the region around it pays, and so grow over them. Where the reference's edges
//! are, against where the scene's regions meet, is said beside it in pixels
//! ([`SceneMatch::edge_px`]).
//!
//! What the picture fixes is read off the scene alone ([`unconstrained`]): how far each of a
//! clip's numbers moves what the scene shows (each region's place, extent and size, frame by
//! frame) is a Jacobian, its Gram matrix the Fisher information of those measurements under even
//! pixel noise, and a direction of the clip's numbers it barely sees is one no reference can
//! decide. Distance against size of a thing that fills the frame is the usual one.
//!
//! [`fit_scene`] moves the numbers an author names coarse to fine: the code length leads a draft far
//! off back near, kept only where the edge distance ([`edge_cost`], to the reference's colour
//! edges) and the code length together agree, and their sum then settles it: the edge distance
//! where it can tell scenes apart, the code length within the pixel where it cannot. On
//! authored scenes with known depth both measures tell a scene far off from one near by a wide
//! margin, and neither tells apart versions a pixel or so apart. Each number is held near where
//! the author put it by a Gaussian prior, so a direction the picture does not decide stays as the
//! author placed it rather than drifting along it. A clip the author says stands keeps its bottom
//! where it is as its scale moves, so floor contact, not the loss, holds its height.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use kerf_compose::{ComposeOptions, Compositor, Frame, Pass};
use kerf_media::error::{EngineError, Result};
use kerf_model::{Catalog, Clip, Content, Param, Project, Sequence, Time, Value};

use crate::proxy::euclidean_dt;

/// The height a scene and its reference are compared at, in pixels.
const MATCH_HEIGHT: f64 = 108.0;
/// The levels each colour channel is put in, eight a channel.
const LEVELS: usize = 8;
/// The colours a region's code tells apart.
const BINS: usize = LEVELS * LEVELS * LEVELS;
/// The pseudo-counts of a region's colour prior, spread as the reference's colours are.
pub const SHRINK: f64 = 32.0;
/// How far an ids-pass colour may be from a clip's and still be that clip's.
const ID_NEAR: i32 = 6;
/// How steep the reference's grey must be (Sobel) for an edge.
const EDGE_STEEP: f64 = 60.0;
/// A direction that moves what the picture shows by less than this, in compared pixels a frame
/// for a step, is one the picture does not fix.
const FLAT_PX: f64 = 0.1;

/// The numbers of a clip a fit may move: where it is, how it turns and how big, by its scale or by
/// the sizes of what its generator makes (a box's `width`, `height` and `length`, a person's
/// `height`, a shape's `width` and `height`).
pub const FITTABLE: [&str; 8] = [
    "x", "y", "z", "scale", "rotate_y", "width", "height", "length",
];

/// The numbers [`unconstrained`] weighs for a clip named to it: where it is, how it turns, and its
/// scale.
pub const WEIGHED: [&str; 5] = ["x", "y", "z", "scale", "rotate_y"];

/// Whether `param` is a size of what a clip's generator makes, which only a clip that says it has.
fn is_size(param: &str) -> bool {
    matches!(param, "width" | "height" | "length")
}

/// A step of `param`: about what moves a thing in front of the camera by a pixel at the size the
/// scene is compared at.
fn step_of(param: &str) -> f64 {
    match param {
        "z" => 0.05,
        "scale" | "width" | "height" | "length" => 0.02,
        "rotate_y" => 1.0,
        _ => 0.01,
    }
}

/// How far the prior lets `param` go from where the author put it, as one standard deviation.
fn prior_width(param: &str) -> f64 {
    match param {
        "z" => 0.5,
        "scale" => 0.1,
        "width" | "height" | "length" => 0.2,
        "rotate_y" => 10.0,
        _ => 0.1,
    }
}

/// What `param` is when a clip does not say it.
fn unset(param: &str) -> f64 {
    if param == "scale" {
        1.0
    } else {
        0.0
    }
}

/// `ln Γ(x)` for `x > 0` (Lanczos, g = 7, nine terms: about fifteen digits).
fn ln_gamma(x: f64) -> f64 {
    const G: f64 = 7.0;
    const C: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let t = x + G + 0.5;
    let sum = C
        .iter()
        .enumerate()
        .skip(1)
        .fold(C[0], |sum, (i, c)| sum + c / (x + i as f64));
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + sum.ln()
}

/// The reference, as it is compared: each frame's colour bin and distance to its nearest edge,
/// and the colour prior every region's code starts from.
pub struct Reference {
    pub width: usize,
    pub height: usize,
    frames: Vec<ReferenceFrame>,
    /// Each colour's pseudo-count, [`SHRINK`] in all, as the reference's frames have it.
    prior: Vec<f64>,
    /// `ln Γ` of each of `prior`.
    ln_gamma_prior: Vec<f64>,
}

struct ReferenceFrame {
    at: Time,
    bins: Vec<u16>,
    edge_dt: Vec<f64>,
}

impl Reference {
    /// The frames of `video` at `times` (sequence times, the video's first frame at 0), read at
    /// `width` by `height`: each the video's frame nearest it, for a sequence whose frames are
    /// `frame_seconds` long.
    pub fn read(
        video: &Path,
        times: &[Time],
        width: usize,
        height: usize,
        frame_seconds: f64,
    ) -> Result<Self> {
        let frames = times
            .iter()
            .map(|at| {
                let from = (at.seconds() - frame_seconds / 2.0).max(0.0);
                let rgba = kerf_media::media::index::small_color_frame(
                    video,
                    from,
                    (width as u32, height as u32),
                )
                .map_err(|error| {
                    EngineError::msg(format!(
                        "the reference has no frame at {:.3} s: is it shorter than the sequence? ({error})",
                        at.seconds()
                    ))
                })?;
                Ok(ReferenceFrame::of(*at, width, height, &rgba))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::of(width, height, frames))
    }

    fn of(width: usize, height: usize, frames: Vec<ReferenceFrame>) -> Self {
        let mut counts = vec![0.0f64; BINS];
        for frame in &frames {
            for bin in &frame.bins {
                counts[usize::from(*bin)] += 1.0;
            }
        }
        let total: f64 = counts.iter().sum();
        let prior: Vec<f64> = counts
            .iter()
            .map(|count| SHRINK * (count + 1.0) / (total + BINS as f64))
            .collect();
        let ln_gamma_prior = prior.iter().map(|alpha| ln_gamma(*alpha)).collect();
        Self {
            width,
            height,
            frames,
            prior,
            ln_gamma_prior,
        }
    }
}

impl ReferenceFrame {
    fn of(at: Time, width: usize, height: usize, rgba: &[u8]) -> Self {
        let rgb: Vec<[u8; 3]> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .take(width * height)
            .map(|px| [px[0], px[1], px[2]])
            .collect();
        let bins = rgb
            .iter()
            .map(|[r, g, b]| {
                let level = |v: u8| usize::from(v) * LEVELS / 256;
                ((level(*r) * LEVELS + level(*g)) * LEVELS + level(*b)) as u16
            })
            .collect();
        // An edge is where any one colour channel steps (Sobel), so a boundary of two colours of
        // one brightness is an edge too.
        let mut edges = vec![false; width * height];
        for y in 1..height.saturating_sub(1) {
            for x in 1..width.saturating_sub(1) {
                edges[y * width + x] = (0..3).any(|channel| {
                    let at = |dx: isize, dy: isize| {
                        f64::from(
                            rgb[((y as isize + dy) as usize) * width + (x as isize + dx) as usize]
                                [channel],
                        )
                    };
                    let gx = at(1, -1) + 2.0 * at(1, 0) + at(1, 1)
                        - at(-1, -1)
                        - 2.0 * at(-1, 0)
                        - at(-1, 1);
                    let gy = at(-1, 1) + 2.0 * at(0, 1) + at(1, 1)
                        - at(-1, -1)
                        - 2.0 * at(0, -1)
                        - at(1, -1);
                    gx.hypot(gy) >= EDGE_STEEP
                });
            }
        }
        let edge_dt = if edges.iter().any(|edge| *edge) {
            euclidean_dt(width, height, &edges)
        } else {
            vec![f64::INFINITY; width * height]
        };
        Self { at, bins, edge_dt }
    }
}

/// How one frame of the scene matches its reference frame.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameMatch {
    pub at: Time,
    /// This frame's share of the loss, in bits a pixel of it: what the reference costs with it
    /// against without it.
    pub bits_per_px: f64,
    /// How far, in pixels of the sequence, the places where the scene's regions meet are from
    /// the reference's nearest edge, on average; none where the scene draws no boundary.
    pub edge_px: Option<f64>,
}

/// How a scene matches its reference over the frames compared.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneMatch {
    pub frames: Vec<FrameMatch>,
    /// The reference's code length under the scene's regions, in bits a pixel: the loss.
    pub bits_per_px: f64,
    /// The mean of the frames' [`FrameMatch::edge_px`].
    pub edge_px: Option<f64>,
    /// The frame that matches least, by its index in `frames`.
    pub worst_frame: usize,
}

/// A scene drawn at the size its reference is compared at.
struct Drawn<'a> {
    project: &'a Project,
    catalog: &'a Catalog,
    sequence: String,
    scale: f64,
    /// Sequence pixels to a compared pixel.
    sequence_px: f64,
}

impl<'a> Drawn<'a> {
    fn new(project: &'a Project, catalog: &'a Catalog, sequence: Option<&str>) -> Result<Self> {
        let seq = kerf_core::program::program_sequence(project, sequence)?;
        let scale = (MATCH_HEIGHT / f64::from(seq.height.max(1))).min(1.0);
        Ok(Self {
            project,
            catalog,
            sequence: seq.id.to_string(),
            scale,
            sequence_px: 1.0 / scale,
        })
    }

    fn compositor(&self, project: &Project) -> Result<Compositor> {
        Ok(Compositor::new(
            project,
            self.catalog,
            &ComposeOptions {
                sequence: Some(self.sequence.clone()),
                pass: Pass::Ids,
                hard_edges: true,
                captions: false,
                ..ComposeOptions::default()
            },
        )?)
    }

    /// The size frames are compared at.
    fn size(&self) -> Result<(usize, usize)> {
        let frame = self.compositor(self.project)?.frame(Time::ZERO, self.scale);
        Ok((frame.width as usize, frame.height as usize))
    }

    /// Each pixel's region at each of `times` in `project`: 0 where nothing is drawn, else 1 and
    /// up, a clip's by the order of the ids the compositor gives, which is the plan's and so the
    /// same however the clips are placed.
    fn regions(&self, project: &Project, times: &[Time]) -> Result<(usize, Vec<Vec<u8>>)> {
        let compositor = self.compositor(project)?;
        let colors: Vec<[u8; 3]> = compositor.ids().into_iter().map(|(_, c)| c).collect();
        if colors.len() > 254 {
            return Err(EngineError::msg(
                "a scene of more than 254 clips is more than a match tells apart",
            ));
        }
        let labels = times
            .iter()
            .map(|at| region_labels(&compositor.frame(*at, self.scale), &colors))
            .collect();
        Ok((colors.len() + 1, labels))
    }
}

fn region_labels(frame: &Frame, colors: &[[u8; 3]]) -> Vec<u8> {
    frame
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| {
            colors
                .iter()
                .position(|c| (0..3).all(|i| (i32::from(px[i]) - i32::from(c[i])).abs() <= ID_NEAR))
                .map_or(0, |at| (at + 1) as u8)
        })
        .collect()
}

/// How many pixels of each colour each region holds over `frames` of `labels`: a pixel within one
/// of where its region meets another is half each of the two (the smoothed boundary of PWP3D, as
/// expected counts). A camera, a lens and a codec all spread a colour a pixel or so past its
/// edge; counted whole in either region, those pixels would pay a region to grow over them, and
/// left out of both they would make the right boundary the dearest.
fn partition(
    reference: &Reference,
    regions: usize,
    labels: &[Vec<u8>],
    frames: impl Iterator<Item = usize>,
) -> Vec<f64> {
    let (w, h) = (reference.width, reference.height);
    let mut counts = vec![0.0f64; regions * BINS];
    for f in frames {
        let labels = &labels[f];
        for (i, bin) in reference.frames[f].bins.iter().enumerate() {
            let own = labels[i];
            let (x, y) = (i % w, i / w);
            let mut other = None;
            'near: for dy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for dx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    let next = labels[dy * w + dx];
                    if next != own {
                        other = Some(next);
                        break 'near;
                    }
                }
            }
            let bin = usize::from(*bin);
            match other {
                Some(other) => {
                    counts[usize::from(own) * BINS + bin] += 0.5;
                    counts[usize::from(other) * BINS + bin] += 0.5;
                }
                None => counts[usize::from(own) * BINS + bin] += 1.0,
            }
        }
    }
    counts
}

/// The code length of the pixels `counts` holds, in bits: each region's colours an adaptive code
/// with the reference's Dirichlet prior, `ln Γ(n + A) - ln Γ(A) - Σ [ln Γ(c + α) - ln Γ(α)]` nats.
fn code_bits_of(reference: &Reference, counts: &[f64]) -> f64 {
    let mut nats = 0.0;
    for region in counts.as_chunks::<BINS>().0 {
        let size: f64 = region.iter().sum();
        if size == 0.0 {
            continue;
        }
        nats += ln_gamma(size + SHRINK) - ln_gamma(SHRINK);
        for (bin, count) in region.iter().enumerate() {
            if *count > 0.0 {
                nats -= ln_gamma(count + reference.prior[bin]) - reference.ln_gamma_prior[bin];
            }
        }
    }
    nats / std::f64::consts::LN_2
}

/// Past this far from the reference's nearest edge, in compared pixels, a boundary is as wrong as
/// it gets: a stray edge in the reference cannot pull a fit from across the frame.
const EDGE_CAP: f64 = 6.0;

/// How far, on average over every frame, the places where `labels`' regions meet are from the
/// reference's nearest edge, in compared pixels, each capped at [`EDGE_CAP`]: what a fit lowers.
/// Colour edges, a capped distance, and a boundary shared by two regions make it about 0 once the
/// scene sits within a compared pixel of the reference, and no lower for shrinking a clip.
fn edge_cost(reference: &Reference, labels: &[Vec<u8>]) -> f64 {
    let (w, h) = (reference.width, reference.height);
    let mut far = 0.0;
    let mut boundary = 0usize;
    for (frame, labels) in reference.frames.iter().zip(labels) {
        for y in 1..h.saturating_sub(1) {
            for x in 1..w.saturating_sub(1) {
                let at = y * w + x;
                if [at - 1, at + 1, at - w, at + w]
                    .iter()
                    .any(|&next| labels[next] != labels[at])
                {
                    far += frame.edge_dt[at].min(EDGE_CAP);
                    boundary += 1;
                }
            }
        }
    }
    if boundary == 0 {
        EDGE_CAP
    } else {
        far / boundary as f64
    }
}

/// The reference's code length under `labels`, in bits.
fn code_bits(reference: &Reference, regions: usize, labels: &[Vec<u8>]) -> f64 {
    code_bits_of(
        reference,
        &partition(reference, regions, labels, 0..labels.len()),
    )
}

/// Each frame's share of the code length, and how far the regions' boundaries are from the
/// reference's edges.
fn frame_matches(
    reference: &Reference,
    regions: usize,
    labels: &[Vec<u8>],
    sequence_px: f64,
) -> Vec<FrameMatch> {
    let all = code_bits(reference, regions, labels);
    let (w, h) = (reference.width, reference.height);
    (0..labels.len())
        .map(|f| {
            let without = code_bits_of(
                reference,
                &partition(
                    reference,
                    regions,
                    labels,
                    (0..labels.len()).filter(|g| *g != f),
                ),
            );
            let frame = &reference.frames[f];
            let labels = &labels[f];
            let mut far = 0.0;
            let mut boundary = 0usize;
            for y in 1..h.saturating_sub(1) {
                for x in 1..w.saturating_sub(1) {
                    let at = y * w + x;
                    let here = labels[at];
                    if [at - 1, at + 1, at - w, at + w]
                        .iter()
                        .any(|&next| labels[next] != here)
                        && frame.edge_dt[at].is_finite()
                    {
                        far += frame.edge_dt[at];
                        boundary += 1;
                    }
                }
            }
            FrameMatch {
                at: frame.at,
                bits_per_px: (all - without) / labels.len().max(1) as f64,
                edge_px: (boundary > 0).then(|| far / boundary as f64 * sequence_px),
            }
        })
        .collect()
}

fn scene_match(
    reference: &Reference,
    regions: usize,
    labels: &[Vec<u8>],
    sequence_px: f64,
) -> SceneMatch {
    let frames = frame_matches(reference, regions, labels, sequence_px);
    let pixels: usize = labels.iter().map(Vec::len).sum();
    let edges: Vec<f64> = frames.iter().filter_map(|f| f.edge_px).collect();
    let worst_frame = frames
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.bits_per_px.total_cmp(&b.1.bits_per_px))
        .map_or(0, |(at, _)| at);
    SceneMatch {
        bits_per_px: code_bits(reference, regions, labels) / pixels.max(1) as f64,
        edge_px: (!edges.is_empty()).then(|| edges.iter().sum::<f64>() / edges.len() as f64),
        worst_frame,
        frames,
    }
}

/// The size the scene of `sequence` is compared at, for reading its reference.
pub fn match_size(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
) -> Result<(usize, usize)> {
    Drawn::new(project, catalog, sequence)?.size()
}

/// How the scene of `sequence` matches `reference` (read at [`match_size`]).
pub fn compare_scene(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    reference: &Reference,
) -> Result<SceneMatch> {
    let drawn = Drawn::new(project, catalog, sequence)?;
    let times: Vec<Time> = reference.frames.iter().map(|f| f.at).collect();
    let (regions, labels) = drawn.regions(project, &times)?;
    check_size(reference, &labels)?;
    Ok(scene_match(reference, regions, &labels, drawn.sequence_px))
}

fn check_size(reference: &Reference, labels: &[Vec<u8>]) -> Result<()> {
    if labels
        .iter()
        .any(|l| l.len() != reference.width * reference.height)
    {
        return Err(EngineError::msg(
            "the reference was read at another size than the scene is drawn at",
        ));
    }
    Ok(())
}

/// The reference frame at `at` with where the scene's regions meet drawn over it in red, at
/// the sequence's own size or 540 pixels high, whichever is smaller.
pub fn overlay(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    video: &Path,
    at: Time,
) -> Result<Frame> {
    let seq = kerf_core::program::program_sequence(project, sequence)?;
    let scale = (540.0 / f64::from(seq.height.max(1))).min(1.0);
    let compositor = Compositor::new(
        project,
        catalog,
        &ComposeOptions {
            sequence: Some(seq.id.to_string()),
            pass: Pass::Ids,
            hard_edges: true,
            captions: false,
            ..ComposeOptions::default()
        },
    )?;
    let ids = compositor.frame(at, scale);
    let (w, h) = (ids.width as usize, ids.height as usize);
    let colors: Vec<[u8; 3]> = compositor.ids().into_iter().map(|(_, c)| c).collect();
    let labels = region_labels(&ids, &colors);
    let from = (at.seconds() - 0.5 / seq.rate.fps()).max(0.0);
    let mut rgba =
        kerf_media::media::index::small_color_frame(video, from, (ids.width, ids.height))?;
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let i = y * w + x;
            if [i - 1, i + 1, i - w, i + w]
                .iter()
                .any(|&next| labels[next] != labels[i])
            {
                rgba[i * 4..i * 4 + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
    }
    Ok(Frame {
        width: ids.width,
        height: ids.height,
        rgba,
    })
}

/// A number of a clip, by the clip's id and the number's name ([`FITTABLE`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClipNumber {
    pub clip: String,
    pub param: String,
}

/// How much one step of a number ([`FITTABLE`]) moves what the picture shows: pixels of the
/// sequence a frame, summed over every region's place, extent and size (root of the sum of
/// squares).
#[derive(Clone, Debug, PartialEq)]
pub struct Sensitivity {
    pub number: ClipNumber,
    pub step: f64,
    pub px_per_step: f64,
}

/// A combination of one clip's numbers the picture barely sees: moving them together by one
/// step changes what it shows by `px_per_step` (pixels of the sequence a frame), so no reference
/// decides it.
#[derive(Clone, Debug, PartialEq)]
pub struct FlatDirection {
    pub clip: String,
    pub px_per_step: f64,
    /// Each number in it, with its weight in steps (the direction is a unit vector).
    pub parts: Vec<(ClipNumber, f64)>,
}

/// What [`unconstrained`] found.
#[derive(Clone, Debug, PartialEq)]
pub struct Weighing {
    pub sensitivities: Vec<Sensitivity>,
    pub flat: Vec<FlatDirection>,
    /// Numbers not weighed: worked out from time, or not numbers.
    pub skipped: Vec<ClipNumber>,
}

fn clip_mut<'a>(project: &'a mut Project, seq_id: &str, id: &str) -> Result<&'a mut Clip> {
    project
        .sequences
        .iter_mut()
        .filter(|s| s.id.as_str() == seq_id)
        .flat_map(|s| s.tracks.iter_mut())
        .flat_map(|t| t.clips.iter_mut())
        .find(|c| c.id.as_str() == id)
        .ok_or_else(|| EngineError::msg(format!("no clip `{id}` in sequence `{seq_id}`")))
}

/// The param that holds `key` of `clip`: its own, else its generator's.
fn param_of<'a>(clip: &'a Clip, key: &str) -> Option<&'a Param> {
    clip.props.get(key).or_else(|| match &clip.content {
        Content::Generator { params, .. } => params.get(key),
        _ => None,
    })
}

/// Whether `number` can be moved: a number, or keys of one, or a place the clip does not say (a
/// size it does not say is not one it has).
fn movable(seq: &Sequence, number: &ClipNumber) -> bool {
    match clip_of(seq, &number.clip).and_then(|clip| param_of(clip, &number.param)) {
        None => !is_size(&number.param),
        Some(Param::Static(Value::Number(_))) => true,
        Some(Param::Animated(keys)) => keys.iter().all(|k| matches!(k.value, Value::Number(_))),
        Some(_) => false,
    }
}

/// Move `number` of the sequence `seq_id` of `project` by `delta`: every key of a keyed one, the
/// value of a still one, the default of one the clip does not say.
fn shift(project: &mut Project, seq_id: &str, number: &ClipNumber, delta: f64) -> Result<()> {
    let clip = clip_mut(project, seq_id, &number.clip)?;
    let key = number.param.as_str();
    let param = if clip.props.contains_key(key) {
        clip.props.get_mut(key)
    } else if let Content::Generator { params, .. } = &mut clip.content
        && params.contains_key(key)
    {
        params.get_mut(key)
    } else {
        clip.props
            .insert(key.to_owned(), Param::Static(Value::Number(unset(key))));
        clip.props.get_mut(key)
    }
    .expect("the number was found or put there");
    match param {
        Param::Static(Value::Number(value)) => *value += delta,
        Param::Animated(keys) => {
            for keyframe in keys.iter_mut() {
                if let Value::Number(value) = &mut keyframe.value {
                    *value += delta;
                }
            }
        }
        _ => {
            return Err(EngineError::msg(format!(
                "`{key}` of `{}` is not a number or keys of one, so it cannot be moved",
                number.clip
            )));
        }
    }
    Ok(())
}

/// A clip that stands: what holds its bottom where it is as its size moves.
#[derive(Clone, Debug)]
struct Stance {
    clip: String,
    /// Its `height` and `scale` at rest.
    height: f64,
    scale: f64,
    /// How far its pivot (`anchor_y`, clip heights from its middle) is above its bottom, in its
    /// heights.
    lift: f64,
}

/// How `clip` stands: its `height` (which it must have), `scale` and `anchor_y` at rest.
fn stance_of(seq: &Sequence, clip: &str) -> Result<Stance> {
    let found = clip_of(seq, clip);
    let number = |key: &str| {
        found
            .and_then(|c| param_of(c, key))
            .and_then(|p| p.value_at(Time::ZERO).as_number())
    };
    let height = number("height").ok_or_else(|| {
        EngineError::msg(format!(
            "`{clip}` is said to stand but has no `height` to keep its bottom by"
        ))
    })?;
    Ok(Stance {
        clip: clip.to_owned(),
        height,
        scale: number("scale").unwrap_or(1.0),
        lift: 0.5 - number("anchor_y").unwrap_or(0.0),
    })
}

/// The sequence `seq_id` of `project` with each of `numbers` moved by its `deltas`, and each of
/// `standing` whose scale or height moved moved up or down so its bottom stays.
fn moved(
    project: &Project,
    seq_id: &str,
    numbers: &[ClipNumber],
    deltas: &[f64],
    standing: &[Stance],
) -> Result<Project> {
    let mut project = project.clone();
    for (number, delta) in numbers.iter().zip(deltas) {
        if *delta != 0.0 {
            shift(&mut project, seq_id, number, *delta)?;
        }
    }
    for stance in standing {
        let grew = |param: &str| -> f64 {
            numbers
                .iter()
                .zip(deltas)
                .filter(|(n, _)| n.clip == stance.clip && n.param == param)
                .map(|(_, d)| d)
                .sum()
        };
        let (taller, bigger) = (grew("height"), grew("scale"));
        if taller != 0.0 || bigger != 0.0 {
            let reach =
                (stance.height + taller) * (stance.scale + bigger) - stance.height * stance.scale;
            let y = ClipNumber {
                clip: stance.clip.clone(),
                param: "y".to_owned(),
            };
            shift(&mut project, seq_id, &y, -reach * stance.lift)?;
        }
    }
    Ok(project)
}

fn clip_of<'a>(seq: &'a Sequence, id: &str) -> Option<&'a Clip> {
    seq.tracks.iter().find_map(|track| track.clip(id))
}

/// Why `numbers` cannot be weighed or fitted in `seq`, if they cannot.
pub fn check_numbers(numbers: &[ClipNumber], seq: &Sequence) -> std::result::Result<(), String> {
    if numbers.is_empty() {
        return Err("no numbers to weigh or fit".to_owned());
    }
    for number in numbers {
        if !FITTABLE.contains(&number.param.as_str()) {
            return Err(format!(
                "`{}` is not a number a fit moves: it moves {}",
                number.param,
                FITTABLE.join(", ")
            ));
        }
        if clip_of(seq, &number.clip).is_none() {
            return Err(format!(
                "no clip `{}` in sequence `{}`",
                number.clip, seq.id
            ));
        }
        if !movable(seq, number) {
            return Err(format!(
                "`{}` of `{}` is worked out from time or is not a number, so it cannot be moved",
                number.param, number.clip
            ));
        }
    }
    Ok(())
}

/// What the picture shows of each region at each frame, the measurements the numbers are weighed
/// against: its centre, its top, bottom, left and right, and the square root of its area, in
/// compared pixels; none where it does not show.
fn shows(regions: usize, labels: &[Vec<u8>], width: usize) -> Vec<Option<[f64; 7]>> {
    let mut out = Vec::new();
    for labels in labels {
        let mut sums = vec![[0.0f64; 3]; regions];
        let mut boxes = vec![
            [
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY
            ];
            regions
        ];
        for (i, region) in labels.iter().enumerate() {
            let r = usize::from(*region);
            if r == 0 {
                continue;
            }
            let (x, y) = ((i % width) as f64, (i / width) as f64);
            sums[r][0] += 1.0;
            sums[r][1] += x;
            sums[r][2] += y;
            let b = &mut boxes[r];
            b[0] = b[0].min(y);
            b[1] = b[1].max(y);
            b[2] = b[2].min(x);
            b[3] = b[3].max(x);
        }
        for r in 1..regions {
            let [n, sx, sy] = sums[r];
            out.push((n > 0.0).then(|| {
                let b = boxes[r];
                [sx / n, sy / n, b[0], b[1], b[2], b[3], n.sqrt()]
            }));
        }
    }
    out
}

/// How much each of `numbers` moves what the scene shows at `times`, and the combinations of each
/// clip's numbers the picture does not fix (see the module). A number worked out from time is
/// skipped and said.
pub fn unconstrained(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    numbers: &[ClipNumber],
    times: &[Time],
) -> Result<Weighing> {
    let drawn = Drawn::new(project, catalog, sequence)?;
    let seq = kerf_core::program::program_sequence(project, sequence)?;
    let (skipped, numbers): (Vec<ClipNumber>, Vec<ClipNumber>) = numbers
        .iter()
        .cloned()
        .partition(|number| clip_of(seq, &number.clip).is_some() && !movable(seq, number));
    check_numbers(&numbers, seq).map_err(EngineError::msg)?;
    let (width, _) = drawn.size()?;
    let frames = times.len().max(1) as f64;
    let n = numbers.len();
    let mut columns: Vec<Vec<f64>> = Vec::with_capacity(n);
    for (k, number) in numbers.iter().enumerate() {
        // Four steps either way, said back as one: a step moves an edge by about a pixel, which a
        // picture drawn in whole pixels may not show at all.
        let reach = 4.0 * step_of(&number.param);
        let mut deltas = vec![0.0; n];
        deltas[k] = reach;
        let ahead = moved(project, &drawn.sequence, &numbers, &deltas, &[])?;
        deltas[k] = -reach;
        let behind = moved(project, &drawn.sequence, &numbers, &deltas, &[])?;
        let (regions_a, labels_a) = drawn.regions(&ahead, times)?;
        let (regions_b, labels_b) = drawn.regions(&behind, times)?;
        let regions = regions_a.max(regions_b);
        let a = shows(regions, &labels_a, width);
        let b = shows(regions, &labels_b, width);
        // A region that shows in one and not the other has no difference to take.
        columns.push(
            a.iter()
                .zip(&b)
                .flat_map(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => a.iter().zip(b).map(|(a, b)| (a - b) / 8.0).collect(),
                    _ => vec![0.0; 7],
                })
                .collect(),
        );
    }
    let dot = |i: usize, j: usize| -> f64 {
        columns[i]
            .iter()
            .zip(&columns[j])
            .map(|(a, b)| a * b)
            .sum::<f64>()
            / frames
    };
    let sensitivities = numbers
        .iter()
        .enumerate()
        .map(|(k, number)| Sensitivity {
            number: number.clone(),
            step: step_of(&number.param),
            px_per_step: dot(k, k).max(0.0).sqrt() * drawn.sequence_px,
        })
        .collect();
    let clips: BTreeSet<&str> = numbers.iter().map(|n| n.clip.as_str()).collect();
    let mut flat = Vec::new();
    for clip in clips {
        let own: Vec<usize> = (0..n).filter(|k| numbers[*k].clip == clip).collect();
        let m = own.len();
        let mut gram = vec![0.0; m * m];
        for (i, a) in own.iter().enumerate() {
            for (j, b) in own.iter().enumerate() {
                gram[i * m + j] = dot(*a, *b);
            }
        }
        let (values, vectors) = kerf_track::camera::symmetric_eigen(&gram, m);
        for (col, value) in values.iter().enumerate() {
            let px = value.max(0.0).sqrt();
            if px >= FLAT_PX {
                continue;
            }
            let mut parts: Vec<(ClipNumber, f64)> = (0..m)
                .map(|row| (numbers[own[row]].clone(), vectors[row * m + col]))
                .filter(|(_, weight)| weight.abs() >= 0.2)
                .collect();
            parts.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
            flat.push(FlatDirection {
                clip: clip.to_owned(),
                px_per_step: px * drawn.sequence_px,
                parts,
            });
        }
    }
    Ok(Weighing {
        sensitivities,
        flat,
        skipped,
    })
}

/// What [`fit_scene`] did: the match before and after, each number's move, and an edit script
/// that makes the moves.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneFit {
    pub before: SceneMatch,
    pub after: SceneMatch,
    /// The project with the moves made.
    pub fitted: Project,
    /// Each number, with how far the fit moved it.
    pub moves: Vec<(ClipNumber, f64)>,
    pub script: String,
    pub evaluations: usize,
    pub elapsed_ms: u64,
}

/// A pattern search over moves of `numbers` from `start`, lowering `cost`, until each number's step
/// is below an eighth of its [`step_of`] or `evaluations` reaches `budget`: each number's own step,
/// from four [`step_of`], doubled after a move that lowers the cost and halved after one that does
/// not either way (Rosenbrock's rule), so a number far from where it should be gets there in a few
/// moves and one that is close settles.
fn pattern_search(
    numbers: &[ClipNumber],
    start: &[f64],
    cost: impl Fn(&[f64]) -> Result<f64>,
    evaluations: &std::cell::Cell<usize>,
    budget: usize,
) -> Result<Vec<f64>> {
    let n = numbers.len();
    let mut deltas = start.to_vec();
    let mut best = cost(&deltas)?;
    let mut steps: Vec<f64> = numbers.iter().map(|n| 4.0 * step_of(&n.param)).collect();
    let floor: Vec<f64> = numbers.iter().map(|n| step_of(&n.param) / 8.0).collect();
    let ceiling: Vec<f64> = numbers.iter().map(|n| 64.0 * step_of(&n.param)).collect();
    let mut signs = vec![1.0; n];
    'search: while steps.iter().zip(&floor).any(|(s, f)| s >= f) {
        for k in 0..n {
            if steps[k] < floor[k] {
                continue;
            }
            let mut moved_k = false;
            for sign in [signs[k], -signs[k]] {
                if evaluations.get() >= budget {
                    break 'search;
                }
                let mut trial = deltas.clone();
                trial[k] += sign * steps[k];
                let value = cost(&trial)?;
                if value < best {
                    best = value;
                    deltas = trial;
                    signs[k] = sign;
                    moved_k = true;
                    break;
                }
            }
            steps[k] = if moved_k {
                (steps[k] * 2.0).min(ceiling[k])
            } else {
                steps[k] / 2.0
            };
        }
    }
    Ok(deltas)
}

/// Move `numbers` of the scene of `sequence` to match `reference`, coarse to fine: a search on the
/// code length a pixel first, of where things are and how they turn alone, kept only where it lowers the edge distance ([`edge_cost`]) too, then
/// a search on the edge distance, in pixels. Each number is held to where it is by a Gaussian
/// prior of weight `prior` (pixels of edge distance for a move of one [`prior_width`]; the coarse
/// search, in bits a pixel, holds it a hundredth as hard, so a draft far off can travel); each
/// search is a [`pattern_search`], the coarse one of at most `max_evals` scenes and the fine one of
/// half as many again. A keyed number moves
/// as a whole, every key alike; each clip of `standing` keeps its bottom where it is as its scale
/// moves.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a part of what a fit is asked"
)]
pub fn fit_scene(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    numbers: &[ClipNumber],
    standing: &[String],
    reference: &Reference,
    prior: f64,
    max_evals: usize,
) -> Result<SceneFit> {
    let started = Instant::now();
    let drawn = Drawn::new(project, catalog, sequence)?;
    let seq = kerf_core::program::program_sequence(project, sequence)?;
    check_numbers(numbers, seq).map_err(EngineError::msg)?;
    let standing: Vec<Stance> = standing
        .iter()
        .map(|clip| stance_of(seq, clip))
        .collect::<Result<_>>()?;
    let times: Vec<Time> = reference.frames.iter().map(|f| f.at).collect();
    let evaluations = std::cell::Cell::new(0usize);
    let held = |deltas: &[f64]| -> f64 {
        numbers
            .iter()
            .zip(deltas)
            .map(|(number, delta)| (delta / prior_width(&number.param)).powi(2))
            .sum()
    };
    // Each scene drawn once a search asks for it: the code length a pixel and the edge distance.
    let measure = |deltas: &[f64]| -> Result<(f64, f64)> {
        evaluations.set(evaluations.get() + 1);
        let scene = moved(project, &drawn.sequence, numbers, deltas, &standing)?;
        let (regions, labels) = drawn.regions(&scene, &times)?;
        check_size(reference, &labels)?;
        let pixels: usize = labels.iter().map(Vec::len).sum();
        Ok((
            code_bits(reference, regions, &labels) / pixels.max(1) as f64,
            edge_cost(reference, &labels),
        ))
    };
    let n = numbers.len();
    // What the fine search lowers: the edge distance, and within the pixel where it cannot tell
    // two scenes apart (it is 0 there), the code length.
    let settled = |(bits, edges): (f64, f64)| edges + bits;
    let still = vec![0.0; n];
    // Coarse: the code length leads a scene far off back near; what it reaches is kept only if
    // the edge distance, the measure that ranks a scene's versions as their depth does, agrees.
    // The coarse search moves where things are and how they turn, never how big: held this loosely,
    // a size would slide along the distance against size that the picture does not decide (a
    // person grown and moved back looks the same), so sizes wait for the fine search's prior.
    let placing: Vec<usize> = (0..n)
        .filter(|k| {
            !matches!(
                numbers[*k].param.as_str(),
                "scale" | "width" | "height" | "length"
            )
        })
        .collect();
    let spread = |placed: &[f64]| -> Vec<f64> {
        let mut deltas = vec![0.0; n];
        for (k, delta) in placing.iter().zip(placed) {
            deltas[*k] = *delta;
        }
        deltas
    };
    let placed: Vec<ClipNumber> = placing.iter().map(|k| numbers[*k].clone()).collect();
    let coarse = if placed.is_empty() {
        still.clone()
    } else {
        spread(&pattern_search(
            &placed,
            &vec![0.0; placed.len()],
            |placed| {
                let deltas = spread(placed);
                Ok(measure(&deltas)?.0 + prior / 100.0 * held(&deltas))
            },
            &evaluations,
            max_evals,
        )?)
    };
    let start = if coarse != still && settled(measure(&coarse)?) < settled(measure(&still)?) {
        coarse
    } else {
        still
    };
    // Fine: the edge distance, from wherever the coarse search was let take it, held near there
    // (a coarse move kept is where the scene is now), with half as many scenes again.
    let deltas = pattern_search(
        numbers,
        &start,
        |deltas| {
            let from_start: Vec<f64> = deltas.iter().zip(&start).map(|(d, s)| d - s).collect();
            Ok(settled(measure(deltas)?) + prior * held(&from_start))
        },
        &evaluations,
        max_evals + max_evals / 2,
    )?;
    let before = compare_scene(project, catalog, sequence, reference)?;
    let fitted = moved(project, &drawn.sequence, numbers, &deltas, &standing)?;
    let after = compare_scene(&fitted, catalog, sequence, reference)?;
    let mut said = numbers.to_vec();
    for stance in &standing {
        let y = ClipNumber {
            clip: stance.clip.clone(),
            param: "y".to_owned(),
        };
        if !said.contains(&y) {
            said.push(y);
        }
    }
    let script = edit_script(&fitted, &drawn.sequence, &said)?;
    Ok(SceneFit {
        before,
        after,
        fitted,
        moves: numbers.iter().cloned().zip(deltas).collect(),
        script,
        evaluations: evaluations.get(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// `param` with each number it holds to four places, as a script writes it.
fn rounded(param: &Param) -> Param {
    let round = |value: &Value| match value {
        Value::Number(v) => Value::Number((v * 10_000.0).round() / 10_000.0 + 0.0),
        other => other.clone(),
    };
    match param {
        Param::Static(value) => Param::Static(round(value)),
        Param::Animated(keys) => Param::Animated(
            keys.iter()
                .map(|key| {
                    let mut key = key.clone();
                    key.value = round(&key.value);
                    key
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `set` lines, one a clip, that give each clip of `numbers` its numbers as `project` has them.
fn edit_script(project: &Project, seq_id: &str, numbers: &[ClipNumber]) -> Result<String> {
    let seq = project
        .sequences
        .iter()
        .find(|s| s.id.as_str() == seq_id)
        .ok_or_else(|| EngineError::msg(format!("no sequence `{seq_id}`")))?;
    let mut lines: Vec<String> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for clip_id in numbers.iter().map(|n| n.clip.as_str()) {
        if !seen.insert(clip_id) {
            continue;
        }
        let Some(clip) = clip_of(seq, clip_id) else {
            continue;
        };
        let mut said: BTreeSet<&str> = BTreeSet::new();
        let words: Vec<String> = numbers
            .iter()
            .filter(|n| n.clip == clip_id && said.insert(n.param.as_str()))
            .filter_map(|n| {
                let param = param_of(clip, &n.param)?;
                Some(format!(
                    "{}={}",
                    n.param,
                    kerf_lang::print_param(&rounded(param), seq.rate)
                ))
            })
            .collect();
        if !words.is_empty() {
            lines.push(format!("set {clip_id} {}", words.join(" ")));
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_colours(w: usize, h: usize, at: usize) -> Vec<u8> {
        let mut rgba = Vec::new();
        for _y in 0..h {
            for x in 0..w {
                rgba.extend(if x < at {
                    [200, 30, 30, 255]
                } else {
                    [30, 30, 200, 255]
                });
            }
        }
        rgba
    }

    /// A region that keeps to pixels of one colour costs fewer bits than one that straddles two:
    /// the loss prefers the partition that follows the picture, from either side, beyond the
    /// pixel either side of a boundary that is shared between its two regions.
    #[test]
    fn a_partition_along_the_colours_costs_less_than_one_across_them() {
        let (w, h) = (16, 8);
        let reference = Reference::of(
            w,
            h,
            vec![ReferenceFrame::of(Time::ZERO, w, h, &two_colours(w, h, 8))],
        );
        let split = |at: usize| -> Vec<Vec<u8>> {
            vec![(0..w * h).map(|i| u8::from(i % w >= at)).collect()]
        };
        let along = code_bits(&reference, 2, &split(8));
        for across in [3, 4, 6, 10, 12, 13] {
            assert!(along < code_bits(&reference, 2, &split(across)), "{across}");
        }
    }

    #[test]
    fn ln_gamma_is_the_log_of_the_factorial_one_below() {
        let mut factorial = 1.0f64;
        for n in 1..20u32 {
            assert!(
                (ln_gamma(f64::from(n)) - factorial.ln()).abs() < 1e-9,
                "{n}"
            );
            factorial *= f64::from(n);
        }
        assert!((ln_gamma(0.5) - std::f64::consts::PI.sqrt().ln()).abs() < 1e-9);
    }
}
