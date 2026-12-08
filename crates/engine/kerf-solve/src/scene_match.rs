//! How well an authored scene reproduces a reference video, with no matte: the measure an author
//! refines a scene against, which of the scene's numbers the picture does not fix, and a fit of
//! the numbers the author leaves to it.
//!
//! The scene splits each frame into regions, one a clip it draws. A scene that matches the
//! reference puts each region over pixels of one look, so the reference's colours cost the fewest
//! bits to say region by region: the code length of the reference under the scene's partition,
//! each region's colours an adaptive (Laplace) code, is the loss ([`SceneMatch::bits_per_px`]).
//! That is region competition (Zhu and Yuille 1996) with the regions drawn by a renderer, as
//! region-based pose tracking does it (PWP3D, Prisacariu and Reid 2012); as a code length it needs
//! no weight between a region's fit and its size. Where the reference's edges are, against where
//! the scene's regions meet, is said beside it in pixels ([`SceneMatch::edge_px`]).
//!
//! What the picture fixes is read off the scene alone ([`unconstrained`]): how far each of the
//! numbers moves what the scene shows (each region's place, extent and size, frame by frame) is
//! a Jacobian, its Gram matrix the Fisher information of those measurements under even pixel
//! noise, and a direction of the numbers it barely sees is one no reference can decide. Distance
//! against size of a thing that fills the frame is the usual one.
//!
//! [`fit_scene`] moves the numbers an author names to lower the loss, each held near where the
//! author put it by a Gaussian prior, so a direction the picture does not decide stays as the
//! author placed it rather than drifting along it.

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
/// How far an ids-pass colour may be from a clip's and still be that clip's.
const ID_NEAR: i32 = 6;
/// How steep the reference's grey must be (Sobel) for an edge.
const EDGE_STEEP: f64 = 60.0;
/// A direction that moves what the picture shows by less than this, in pixels for a step, is one
/// the picture does not fix.
const FLAT_PX: f64 = 0.1;

/// The numbers of a clip a fit may move and [`unconstrained`] weighs: where it is and how big.
pub const FITTABLE: [&str; 5] = ["x", "y", "z", "scale", "rotate_y"];

/// A step of `param`: about what moves a thing in front of the camera by a pixel at the size the
/// scene is compared at.
fn step_of(param: &str) -> f64 {
    match param {
        "z" => 0.05,
        "scale" => 0.02,
        "rotate_y" => 1.0,
        _ => 0.01,
    }
}

/// How far the prior lets `param` go from where the author put it, as one standard deviation.
fn prior_width(param: &str) -> f64 {
    match param {
        "z" => 0.5,
        "scale" => 0.1,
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

/// The reference, as it is compared: each frame's colour bin and distance to its nearest edge.
pub struct Reference {
    pub width: usize,
    pub height: usize,
    frames: Vec<ReferenceFrame>,
}

struct ReferenceFrame {
    at: Time,
    bins: Vec<u16>,
    edge_dt: Vec<f64>,
}

impl Reference {
    /// The frames of `video` at `times` (sequence times, the video's first frame at 0), read at
    /// `width` by `height`.
    pub fn read(video: &Path, times: &[Time], width: usize, height: usize) -> Result<Self> {
        let frames = times
            .iter()
            .map(|at| {
                let rgba = kerf_media::media::index::small_color_frame(
                    video,
                    at.seconds(),
                    (width as u32, height as u32),
                )?;
                Ok(ReferenceFrame::of(*at, width, height, &rgba))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            width,
            height,
            frames,
        })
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
        let grey: Vec<f64> = rgb
            .iter()
            .map(|[r, g, b]| 0.299 * f64::from(*r) + 0.587 * f64::from(*g) + 0.114 * f64::from(*b))
            .collect();
        let mut edges = vec![false; width * height];
        for y in 1..height.saturating_sub(1) {
            for x in 1..width.saturating_sub(1) {
                let at = |dx: isize, dy: isize| {
                    grey[((y as isize + dy) as usize) * width + (x as isize + dx) as usize]
                };
                let gx = at(1, -1) + 2.0 * at(1, 0) + at(1, 1)
                    - at(-1, -1)
                    - 2.0 * at(-1, 0)
                    - at(-1, 1);
                let gy = at(-1, 1) + 2.0 * at(0, 1) + at(1, 1)
                    - at(-1, -1)
                    - 2.0 * at(0, -1)
                    - at(1, -1);
                edges[y * width + x] = gx.hypot(gy) >= EDGE_STEEP;
            }
        }
        let edge_dt = if edges.iter().any(|edge| *edge) {
            euclidean_dt(width, height, &edges)
                .into_iter()
                .map(f64::sqrt)
                .collect()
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
    /// What each pixel of the reference costs to say under the scene's regions, in bits.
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

/// A scene drawn at the size its reference is compared at: its sequence, and the clips whose
/// regions it draws, each by the colour its ids pass gives it.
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
    /// up, a clip's by the order of the ids the compositor gives.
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

/// `ln k!` for every `k` up to `most`.
fn ln_factorials(most: usize) -> Vec<f64> {
    let mut table = Vec::with_capacity(most + 1);
    let mut sum = 0.0;
    table.push(0.0);
    for k in 1..=most {
        sum += (k as f64).ln();
        table.push(sum);
    }
    table
}

/// The reference's code length under `labels`, in bits: each region's colours an adaptive code
/// with a uniform Dirichlet prior over [`BINS`], so `ln (n + K - 1)! - ln (K - 1)! - sum ln c!`
/// nats a region.
fn code_bits(reference: &Reference, regions: usize, labels: &[Vec<u8>]) -> f64 {
    let mut counts = vec![0u32; regions * BINS];
    let mut sizes = vec![0usize; regions];
    for (frame, labels) in reference.frames.iter().zip(labels) {
        for (bin, region) in frame.bins.iter().zip(labels) {
            counts[usize::from(*region) * BINS + usize::from(*bin)] += 1;
            sizes[usize::from(*region)] += 1;
        }
    }
    let total: usize = sizes.iter().sum();
    let ln_fact = ln_factorials(total + BINS);
    let mut nats = 0.0;
    for (region, size) in sizes.iter().enumerate() {
        if *size == 0 {
            continue;
        }
        nats += ln_fact[size + BINS - 1] - ln_fact[BINS - 1];
        for count in &counts[region * BINS..(region + 1) * BINS] {
            nats -= ln_fact[*count as usize];
        }
    }
    nats / std::f64::consts::LN_2
}

/// Each frame's bits a pixel under the regions' colours as all the frames give them, and the
/// mean distance of the regions' boundaries to the reference's edges.
fn frame_matches(
    reference: &Reference,
    regions: usize,
    labels: &[Vec<u8>],
    sequence_px: f64,
) -> Vec<FrameMatch> {
    let mut counts = vec![0u32; regions * BINS];
    let mut sizes = vec![0u32; regions];
    for (frame, labels) in reference.frames.iter().zip(labels) {
        for (bin, region) in frame.bins.iter().zip(labels) {
            counts[usize::from(*region) * BINS + usize::from(*bin)] += 1;
            sizes[usize::from(*region)] += 1;
        }
    }
    let (w, h) = (reference.width, reference.height);
    reference
        .frames
        .iter()
        .zip(labels)
        .map(|(frame, labels)| {
            let bits: f64 = frame
                .bins
                .iter()
                .zip(labels)
                .map(|(bin, region)| {
                    let r = usize::from(*region);
                    let p = (f64::from(counts[r * BINS + usize::from(*bin)]) + 1.0)
                        / (f64::from(sizes[r]) + BINS as f64);
                    -p.log2()
                })
                .sum();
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
                bits_per_px: bits / labels.len().max(1) as f64,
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
    let mut rgba =
        kerf_media::media::index::small_color_frame(video, at.seconds(), (ids.width, ids.height))?;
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipNumber {
    pub clip: String,
    pub param: String,
}

/// How much one step of a number ([`FITTABLE`]) moves what the picture shows, in pixels of the
/// sequence (root mean square over every region and frame).
#[derive(Clone, Debug, PartialEq)]
pub struct Sensitivity {
    pub number: ClipNumber,
    pub step: f64,
    pub px_per_step: f64,
}

/// A combination of numbers the picture barely sees: moving them together by one step changes
/// what it shows by `px_per_step`, below [`FLAT_PX`], so no reference decides it.
#[derive(Clone, Debug, PartialEq)]
pub struct FlatDirection {
    pub px_per_step: f64,
    /// Each number in it, with its weight in steps (the direction is a unit vector).
    pub parts: Vec<(ClipNumber, f64)>,
}

/// Move `number` of the sequence `seq_id` of `project` by `delta`: every key of a keyed one, the
/// value of a still one, the default of one the clip does not say.
fn shift(project: &mut Project, seq_id: &str, number: &ClipNumber, delta: f64) -> Result<()> {
    let clip: &mut Clip = project
        .sequences
        .iter_mut()
        .filter(|s| s.id.as_str() == seq_id)
        .flat_map(|s| s.tracks.iter_mut())
        .flat_map(|t| t.clips.iter_mut())
        .find(|c| c.id.as_str() == number.clip)
        .ok_or_else(|| {
            EngineError::msg(format!("no clip `{}` in sequence `{seq_id}`", number.clip))
        })?;
    let key = number.param.as_str();
    let in_props = clip.props.contains_key(key);
    let param = if in_props {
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

/// The sequence `seq_id` of `project` with each of `numbers` moved by its `deltas`.
fn moved(
    project: &Project,
    seq_id: &str,
    numbers: &[ClipNumber],
    deltas: &[f64],
) -> Result<Project> {
    let mut project = project.clone();
    for (number, delta) in numbers.iter().zip(deltas) {
        if *delta != 0.0 {
            shift(&mut project, seq_id, number, *delta)?;
        }
    }
    Ok(project)
}

fn clip_of<'a>(seq: &'a Sequence, id: &str) -> Option<&'a Clip> {
    seq.tracks.iter().find_map(|track| track.clip(id))
}

fn check_numbers(numbers: &[ClipNumber], seq: &Sequence) -> Result<()> {
    if numbers.is_empty() {
        return Err(EngineError::msg("no numbers to weigh or fit"));
    }
    for number in numbers {
        if !FITTABLE.contains(&number.param.as_str()) {
            return Err(EngineError::msg(format!(
                "`{}` is not a number a fit moves: it moves {}",
                number.param,
                FITTABLE.join(", ")
            )));
        }
        if clip_of(seq, &number.clip).is_none() {
            return Err(EngineError::msg(format!(
                "no clip `{}` in sequence `{}`",
                number.clip, seq.id
            )));
        }
    }
    Ok(())
}

/// What the picture shows of each region at each frame, the measurements the numbers are weighed
/// against: its centre, its top, bottom, left and right, and the square root of its area, each
/// in compared pixels (zero where it does not show).
fn shows(regions: usize, labels: &[Vec<u8>], width: usize) -> Vec<f64> {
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
            if n == 0.0 {
                out.extend([0.0; 7]);
            } else {
                let b = boxes[r];
                out.extend([sx / n, sy / n, b[0], b[1], b[2], b[3], n.sqrt()]);
            }
        }
    }
    out
}

/// How much each of `numbers` moves what the scene shows at `times`, and the combinations of them
/// the picture does not fix (see the module).
pub fn unconstrained(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    numbers: &[ClipNumber],
    times: &[Time],
) -> Result<(Vec<Sensitivity>, Vec<FlatDirection>)> {
    let drawn = Drawn::new(project, catalog, sequence)?;
    let seq = kerf_core::program::program_sequence(project, sequence)?;
    check_numbers(numbers, seq)?;
    let (width, _) = drawn.size()?;
    let n = numbers.len();
    let mut columns: Vec<Vec<f64>> = Vec::with_capacity(n);
    for (k, number) in numbers.iter().enumerate() {
        // Four steps either way, said back as one: a step moves an edge by about a pixel, which
        // a picture drawn in whole pixels may not show at all.
        let step = 4.0 * step_of(&number.param);
        let mut deltas = vec![0.0; n];
        deltas[k] = step;
        let ahead = moved(project, &drawn.sequence, numbers, &deltas)?;
        deltas[k] = -step;
        let behind = moved(project, &drawn.sequence, numbers, &deltas)?;
        let (regions_a, labels_a) = drawn.regions(&ahead, times)?;
        let (regions_b, labels_b) = drawn.regions(&behind, times)?;
        let regions = regions_a.max(regions_b);
        let a = shows(regions, &labels_a, width);
        let b = shows(regions, &labels_b, width);
        columns.push(
            a.iter()
                .zip(&b)
                .map(|(a, b)| (a - b) / 8.0 * drawn.sequence_px)
                .collect(),
        );
    }
    let rows = columns.first().map_or(0, Vec::len).max(1) as f64;
    let mut gram = vec![0.0; n * n];
    for i in 0..n {
        for j in i..n {
            let dot: f64 = columns[i]
                .iter()
                .zip(&columns[j])
                .map(|(a, b)| a * b)
                .sum::<f64>()
                / rows;
            gram[i * n + j] = dot;
            gram[j * n + i] = dot;
        }
    }
    let sensitivities = numbers
        .iter()
        .enumerate()
        .map(|(k, number)| Sensitivity {
            number: number.clone(),
            step: step_of(&number.param),
            px_per_step: gram[k * n + k].max(0.0).sqrt(),
        })
        .collect();
    let (values, vectors) = kerf_track::camera::symmetric_eigen(&gram, n);
    let flat = values
        .iter()
        .enumerate()
        .filter(|(_, value)| value.max(0.0).sqrt() < FLAT_PX)
        .map(|(col, value)| {
            let mut parts: Vec<(ClipNumber, f64)> = (0..n)
                .map(|row| (numbers[row].clone(), vectors[row * n + col]))
                .filter(|(_, weight)| weight.abs() >= 0.2)
                .collect();
            parts.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
            FlatDirection {
                px_per_step: value.max(0.0).sqrt(),
                parts,
            }
        })
        .collect();
    Ok((sensitivities, flat))
}

/// What [`fit_scene`] did: the match before and after, each number's move, and an edit script
/// that makes the moves.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneFit {
    pub before: SceneMatch,
    pub after: SceneMatch,
    /// Each number, with how far the fit moved it.
    pub moves: Vec<(ClipNumber, f64)>,
    pub script: String,
    pub evaluations: usize,
    pub elapsed_ms: u64,
}

/// Move `numbers` of the scene of `sequence` to lower its code length against `reference`, each
/// held to where it is by a Gaussian prior of weight `prior` (bits a pixel for a move of one
/// [`prior_width`]): a pattern search of at most `max_evals` scenes, from steps of four
/// [`step_of`] down to an eighth of one. A keyed number moves as a whole, every key alike.
pub fn fit_scene(
    project: &Project,
    catalog: &Catalog,
    sequence: Option<&str>,
    numbers: &[ClipNumber],
    reference: &Reference,
    prior: f64,
    max_evals: usize,
) -> Result<SceneFit> {
    let started = Instant::now();
    let drawn = Drawn::new(project, catalog, sequence)?;
    let seq = kerf_core::program::program_sequence(project, sequence)?;
    check_numbers(numbers, seq)?;
    let times: Vec<Time> = reference.frames.iter().map(|f| f.at).collect();
    let evaluations = std::cell::Cell::new(0usize);
    let cost = |deltas: &[f64]| -> Result<(f64, f64)> {
        evaluations.set(evaluations.get() + 1);
        let scene = moved(project, &drawn.sequence, numbers, deltas)?;
        let (regions, labels) = drawn.regions(&scene, &times)?;
        check_size(reference, &labels)?;
        let pixels: usize = labels.iter().map(Vec::len).sum();
        let bits = code_bits(reference, regions, &labels) / pixels.max(1) as f64;
        let held: f64 = numbers
            .iter()
            .zip(deltas)
            .map(|(number, delta)| (delta / prior_width(&number.param)).powi(2))
            .sum();
        Ok((bits + prior * held, bits))
    };
    let n = numbers.len();
    let mut deltas = vec![0.0; n];
    let (mut best, _) = cost(&deltas)?;
    // Each number's own step, doubled after a move that lowers the cost and halved after one
    // that does not either way (Rosenbrock's rule), so a number far from where it should be gets
    // there in a few moves and one that is close settles.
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
                if evaluations.get() >= max_evals {
                    break 'search;
                }
                let mut trial = deltas.clone();
                trial[k] += sign * steps[k];
                let (value, _) = cost(&trial)?;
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
    let before = compare_scene(project, catalog, sequence, reference)?;
    let fitted = moved(project, &drawn.sequence, numbers, &deltas)?;
    let after = compare_scene(&fitted, catalog, sequence, reference)?;
    let script = edit_script(&fitted, &drawn.sequence, numbers)?;
    Ok(SceneFit {
        before,
        after,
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

/// `set` lines that give each clip of `numbers` its numbers as `project` has them.
fn edit_script(project: &Project, seq_id: &str, numbers: &[ClipNumber]) -> Result<String> {
    let seq = project
        .sequences
        .iter()
        .find(|s| s.id.as_str() == seq_id)
        .ok_or_else(|| EngineError::msg(format!("no sequence `{seq_id}`")))?;
    let mut lines: Vec<String> = Vec::new();
    let mut clips: Vec<&str> = numbers.iter().map(|n| n.clip.as_str()).collect();
    clips.dedup();
    for clip_id in clips {
        let Some(clip) = clip_of(seq, clip_id) else {
            continue;
        };
        let words: Vec<String> = numbers
            .iter()
            .filter(|n| n.clip == clip_id)
            .filter_map(|n| {
                let param = clip.props.get(&n.param).or_else(|| match &clip.content {
                    Content::Generator { params, .. } => params.get(&n.param),
                    _ => None,
                })?;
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

    /// A region that keeps to pixels of one colour costs fewer bits than one that straddles two:
    /// the loss prefers the partition that follows the picture.
    #[test]
    fn a_partition_along_the_colours_costs_less_than_one_across_them() {
        let (w, h) = (8, 4);
        let mut rgba = Vec::new();
        for _y in 0..h {
            for x in 0..w {
                let c = if x < 4 {
                    [200, 30, 30, 255]
                } else {
                    [30, 30, 200, 255]
                };
                rgba.extend(c);
            }
        }
        let reference = Reference {
            width: w,
            height: h,
            frames: vec![ReferenceFrame::of(Time::ZERO, w, h, &rgba)],
        };
        let split = |at: usize| -> Vec<Vec<u8>> {
            vec![(0..w * h).map(|i| u8::from(i % w >= at)).collect()]
        };
        assert!(code_bits(&reference, 2, &split(4)) < code_bits(&reference, 2, &split(2)));
        assert!(code_bits(&reference, 2, &split(4)) < code_bits(&reference, 2, &split(6)));
    }
}
