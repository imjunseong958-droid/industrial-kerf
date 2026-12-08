//! What a video's frames say before a world is built from them: what moves in front of the
//! background, and how far things are — what `kerf world observe` does.
//!
//! Under cameras that are known and travel, each frame's depth is measured from the other
//! frames (a plane sweep), and what the frames agree on at no depth is what moves. Under a
//! camera that stands still or only turns, what moves is what is far from the median of the
//! frames, and a depth can only be guessed from each picture.

use std::path::{Path, PathBuf};

use kerf_geom::place::Camera;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::world_atlas::WorldCameraKey;
use crate::world_build::{distance_inside, linspace};
use crate::world_depth::fill_depth;
use kerf_media::error::{EngineError, Result};

/// The longer side of the pictures a plane sweep compares, in pixels.
const SWEEP_SIDE: f64 = 160.0;

/// How many depths a plane sweep tries.
const SWEEP_STEPS: usize = 48;

/// The most other frames a frame is compared with: more add little that these do not show.
const MOST_COMPARED: usize = 7;

/// How far a camera must travel for its frames to tell depths apart, in resting distances.
const TRAVEL_FOR_DEPTH: f64 = 0.01;

/// A share of a frame under this is no mover, and one over [`MOST_OF_A_FRAME`] is no layer.
const LEAST_OF_A_FRAME: f64 = 0.005;
const MOST_OF_A_FRAME: f64 = 0.75;

/// How far a pixel is from the median of the frames, in levels of 0..255 over its three
/// colours, before it is something that moved.
const FAR_FROM_THE_MEDIAN: f32 = 28.0;

/// Sweeps of the depth fill where a plane sweep found no detail to match.
const FILL_SWEEPS: usize = 40;

/// One frame of a video.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObservedFrame {
    /// Raw `u8` RGB bytes, `width * height * 3`.
    pub rgb_path: PathBuf,
    /// Its camera, where that was solved: every frame has one or none has.
    #[serde(default)]
    pub camera: Option<WorldCameraKey>,
}

/// What `kerf world observe <spec.json>` reads.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldObserveSpec {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<ObservedFrame>,
    /// What is not the background in each frame, where motion layers were found for them
    /// (`kerf world segment`): `width * height` bytes a frame, 0 for the background.
    #[serde(default)]
    pub layer_mask_paths: Option<Vec<PathBuf>>,
    /// The same as the label maps `kerf world segment` wrote, at the size it wrote them:
    /// what is not label 0 is not the background, and each is read at the frames' size here.
    /// Instead of `layer_mask_paths`.
    #[serde(default)]
    pub layer_labels: Option<LayerLabels>,
    /// Whether to look for what moves.
    #[serde(default)]
    pub find_movers: bool,
    /// Whether to give each frame a depth.
    #[serde(default)]
    pub estimate_depth: bool,
    /// The folder the masks and depths are written into.
    pub out_dir: PathBuf,
}

/// A label map for each frame, at a size of their own.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerLabels {
    pub width: u32,
    pub height: u32,
    /// `width * height` bytes a frame, a layer's index a pixel.
    pub paths: Vec<PathBuf>,
}

/// Which pixels of a frame `(w, h)` are not the background's by a label map `(lw, lh)`: each
/// pixel reads the label at its own share of the way across and down.
fn not_background(labels: &[u8], (lw, lh): (usize, usize), (w, h): (usize, usize)) -> Vec<bool> {
    let mut mask = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = &labels[(y * lh / h) * lw..][..lw];
        mask.extend((0..w).map(|x| row[x * lw / w] != 0));
    }
    mask
}

/// Where a world's depths came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepthSource {
    /// None was asked for.
    None,
    /// Measured from the frames: the camera travels and nothing moves on its own.
    Measured,
    /// Guessed from each picture alone.
    Guessed,
    /// Left out: the camera travels and something moves on its own, which the frames give
    /// no depth for.
    FlatUnderMotion,
}

/// What `kerf world observe` answers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldObserveReport {
    /// What moves in each frame, `width * height` bytes of 0 or 255, if anything does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_paths: Option<Vec<PathBuf>>,
    /// Each frame's depth ahead of its camera in frame heights, `width * height`
    /// little-endian `f32`, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_paths: Option<Vec<PathBuf>>,
    pub depth: DepthSource,
}

/// The distance at which a clip at z = 0 is its flat self, in frame heights.
fn resting_distance() -> f64 {
    Camera::resting_distance_norm()
}

// -- Pictures resized as Pillow resizes them --------------------------------------------------

/// What a pixel counts for by how far it is from the place being made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Between {
    /// In proportion to how near it is, of the two pixels around the place (Pillow's
    /// `BILINEAR`).
    Triangle,
    /// By a windowed sinc over the three pixels each side, which keeps edges sharp (Pillow's
    /// `LANCZOS`).
    Lanczos,
}

impl Between {
    /// How many pixels each side count.
    fn reach(self) -> f64 {
        match self {
            Self::Triangle => 1.0,
            Self::Lanczos => 3.0,
        }
    }

    fn weight(self, away: f64) -> f64 {
        let sinc = |x: f64| {
            if x == 0.0 {
                1.0
            } else {
                (x * std::f64::consts::PI).sin() / (x * std::f64::consts::PI)
            }
        };
        match self {
            Self::Triangle if away.abs() < 1.0 => 1.0 - away.abs(),
            Self::Lanczos if (-3.0..3.0).contains(&away) => sinc(away) * sinc(away / 3.0),
            _ => 0.0,
        }
    }
}

/// For each place of the smaller or larger line, the first source pixel it reads and what
/// each one it reads counts for: `between`'s shape over the pixels around the place, as wide
/// again as the pixels the place covers when the line shrinks.
fn weights_between(from: usize, to: usize, between: Between) -> Vec<(usize, Vec<f64>)> {
    let scale = from as f64 / to as f64;
    let narrow = 1.0 / scale.max(1.0);
    let spread = between.reach() * scale.max(1.0);
    (0..to)
        .map(|at| {
            let centre = (at as f64 + 0.5) * scale;
            let first = ((centre - spread + 0.5) as i64).max(0) as usize;
            let past = ((centre + spread + 0.5) as i64).clamp(0, from as i64) as usize;
            let mut weights: Vec<f64> = (first..past)
                .map(|x| between.weight((x as f64 - centre + 0.5) * narrow))
                .collect();
            let all: f64 = weights.iter().sum();
            if all != 0.0 {
                for weight in &mut weights {
                    *weight /= all;
                }
            }
            (first, weights)
        })
        .collect()
}

/// A picture of bytes, `channels` to a pixel, resized between its pixels in proportion, in
/// the whole numbers Pillow counts in.
pub(super) fn resized_bytes(
    src: &[u8],
    size: (usize, usize),
    to: (usize, usize),
    channels: usize,
) -> Vec<u8> {
    resized_bytes_by(src, size, to, channels, Between::Triangle)
}

/// Whether a picture is resized down before across, as Pillow does one more than a hundred
/// times taller than wide that is getting shorter: the thin way last is the less work.
fn down_first((w, h): (usize, usize), oh: usize) -> bool {
    h > w.saturating_mul(100) && oh < h
}

/// A picture of bytes, `channels` to a pixel, resized by `between` one way and then the
/// other, in the whole numbers Pillow counts in.
pub(super) fn resized_bytes_by(
    src: &[u8],
    (w, h): (usize, usize),
    (ow, oh): (usize, usize),
    channels: usize,
    between: Between,
) -> Vec<u8> {
    const BITS: u32 = 22;
    let whole = |from: usize, to: usize| -> Vec<(usize, Vec<i32>)> {
        weights_between(from, to, between)
            .into_iter()
            .map(|(first, each)| {
                let each = each
                    .iter()
                    .map(|k| {
                        let scaled = k * f64::from(1u32 << BITS);
                        (if *k < 0.0 { scaled - 0.5 } else { scaled + 0.5 }) as i32
                    })
                    .collect();
                (first, each)
            })
            .collect()
    };
    let settle = |sum: i32| (sum >> BITS).clamp(0, 255) as u8;
    // `now` is `nw` wide and `nh` high.
    let across = |now: Vec<u8>, nw: usize, nh: usize| -> Vec<u8> {
        if ow == nw {
            return now;
        }
        let weights = whole(nw, ow);
        let mut next = vec![0u8; ow * nh * channels];
        for y in 0..nh {
            for (x, (first, each)) in weights.iter().enumerate() {
                for c in 0..channels {
                    let mut sum = 1i32 << (BITS - 1);
                    for (k, weight) in each.iter().enumerate() {
                        sum += i32::from(now[(y * nw + first + k) * channels + c]) * weight;
                    }
                    next[(y * ow + x) * channels + c] = settle(sum);
                }
            }
        }
        next
    };
    let down = |now: Vec<u8>, nw: usize, nh: usize| -> Vec<u8> {
        if oh == nh {
            return now;
        }
        let weights = whole(nh, oh);
        let mut next = vec![0u8; nw * oh * channels];
        for (y, (first, each)) in weights.iter().enumerate() {
            for x in 0..nw {
                for c in 0..channels {
                    let mut sum = 1i32 << (BITS - 1);
                    for (k, weight) in each.iter().enumerate() {
                        sum += i32::from(now[((first + k) * nw + x) * channels + c]) * weight;
                    }
                    next[(y * nw + x) * channels + c] = settle(sum);
                }
            }
        }
        next
    };
    if down_first((w, h), oh) {
        across(down(src.to_vec(), w, h), w, oh)
    } else {
        down(across(src.to_vec(), w, h), ow, h)
    }
}

/// A picture of one `f32` a pixel, resized between its pixels in proportion.
fn resized_f32(src: &[f32], (w, h): (usize, usize), (ow, oh): (usize, usize)) -> Vec<f32> {
    let across = |now: Vec<f32>, nw: usize, nh: usize| -> Vec<f32> {
        if ow == nw {
            return now;
        }
        let weights = weights_between(nw, ow, Between::Triangle);
        let mut next = vec![0f32; ow * nh];
        for y in 0..nh {
            for (x, (first, each)) in weights.iter().enumerate() {
                let sum: f64 = each
                    .iter()
                    .enumerate()
                    .map(|(k, weight)| f64::from(now[y * nw + first + k]) * weight)
                    .sum();
                next[y * ow + x] = sum as f32;
            }
        }
        next
    };
    let down = |now: Vec<f32>, nw: usize, nh: usize| -> Vec<f32> {
        if oh == nh {
            return now;
        }
        let weights = weights_between(nh, oh, Between::Triangle);
        let mut next = vec![0f32; nw * oh];
        for (y, (first, each)) in weights.iter().enumerate() {
            for x in 0..nw {
                let sum: f64 = each
                    .iter()
                    .enumerate()
                    .map(|(k, weight)| f64::from(now[(first + k) * nw + x]) * weight)
                    .sum();
                next[y * nw + x] = sum as f32;
            }
        }
        next
    };
    if down_first((w, h), oh) {
        across(down(src.to_vec(), w, h), w, oh)
    } else {
        down(across(src.to_vec(), w, h), ow, h)
    }
}

/// A picture of one byte a pixel, resized by taking the pixel each place falls in.
pub(super) fn resized_nearest(
    src: &[u8],
    (w, h): (usize, usize),
    (ow, oh): (usize, usize),
) -> Vec<u8> {
    if (w, h) == (ow, oh) {
        return src.to_vec();
    }
    // Stepped as Pillow steps it, a pixel's width at a time from half a pixel in.
    let taken = |from: usize, to: usize| -> Vec<usize> {
        let step = from as f64 / to as f64;
        let mut at = step * 0.5;
        (0..to)
            .map(|_| {
                let pixel = (at as usize).min(from - 1);
                at += step;
                pixel
            })
            .collect()
    };
    let (xs, ys) = (taken(w, ow), taken(h, oh));
    ys.iter()
        .flat_map(|y| xs.iter().map(move |x| src[y * w + x]))
        .collect()
}

// -- One frame carried into another's view ----------------------------------------------------

/// Where a pixel is in another picture, across and down in pixels, and whether it is in it.
type Place = (f64, f64, bool);

/// Where each pixel of `to`'s picture, taken to lie `ahead` of it, is in `from`'s picture
/// (in pixels, from the first pixel's middle), and whether `from` sees it.
fn carried_places(
    to: &Camera,
    from: &Camera,
    (w, h): (usize, usize),
    aspect: f64,
    ahead: f64,
) -> Vec<Place> {
    let (focal_to, focal_from) = (to.focal.max(1e-9), from.focal);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let v = (y as f64 + 0.5) / h as f64;
        let ry = (v - 0.5) / focal_to;
        for x in 0..w {
            let u = (x as f64 + 0.5) / w as f64;
            let rx = ((u - 0.5) * aspect) / focal_to;
            let d: [f64; 3] = std::array::from_fn(|k| {
                to.eye[k] + ahead * (to.forward[k] + rx * to.right[k] + ry * to.down[k])
                    - from.eye[k]
            });
            let dot = |way: [f64; 3]| d[0] * way[0] + d[1] * way[1] + d[2] * way[2];
            let before = dot(from.forward);
            let in_front = before > 1e-6;
            let over = 1.0 / if in_front { before } else { 1.0 };
            let u1 = 0.5 + (focal_from / aspect.max(1e-9)) * dot(from.right) * over;
            let v1 = 0.5 + focal_from * dot(from.down) * over;
            let seen = in_front && (0.0..=1.0).contains(&u1) && (0.0..=1.0).contains(&v1);
            out.push(if in_front {
                (u1 * w as f64 - 0.5, v1 * h as f64 - 0.5, seen)
            } else {
                (0.0, 0.0, seen)
            });
        }
    }
    out
}

/// `rgb` read at `places`, between its pixels in proportion; a place off the picture reads
/// the pixel at its edge, never the far side.
fn read_at(rgb: &[u8], (w, h): (usize, usize), places: &[Place]) -> Vec<u8> {
    let mut out = Vec::with_capacity(places.len() * 3);
    for &(sx, sy, _) in places {
        let cx = sx.clamp(0.0, w.saturating_sub(1) as f64);
        let cy = sy.clamp(0.0, h.saturating_sub(1) as f64);
        let (x0, y0) = (cx.floor() as usize, cy.floor() as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (wx, wy) = ((cx - x0 as f64) as f32, (cy - y0 as f64) as f32);
        for c in 0..3 {
            let at = |y: usize, x: usize| f32::from(rgb[(y * w + x) * 3 + c]);
            let top = at(y0, x0) * (1.0 - wx) + at(y0, x1) * wx;
            let bot = at(y1, x0) * (1.0 - wx) + at(y1, x1) * wx;
            out.push(
                (top * (1.0 - wy) + bot * wy)
                    .round_ties_even()
                    .clamp(0.0, 255.0) as u8,
            );
        }
    }
    out
}

fn same_camera(a: &WorldCameraKey, b: &WorldCameraKey) -> bool {
    (a.x - b.x).abs() < 1e-7
        && (a.y - b.y).abs() < 1e-7
        && (a.z - b.z).abs() < 1e-7
        && (a.pan - b.pan).abs() < 1e-6
        && (a.tilt - b.tilt).abs() < 1e-6
        && (a.roll - b.roll).abs() < 1e-6
        && (a.fov - b.fov).abs() < 1e-6
}

// -- Depth from the frames --------------------------------------------------------------------

/// `count` of `among` things, by number, from the first to the last and as evenly between
/// as whole numbers allow.
fn evenly(among: usize, count: usize) -> Vec<usize> {
    if count <= 1 || among <= 1 {
        return vec![0];
    }
    let last = among - 1;
    (0..count)
        .map(|k| (last * k + (count - 1) / 2) / (count - 1))
        .collect()
}

/// What a plane sweep says of one frame, at the frame's size.
struct Swept {
    /// Ahead of its camera, in frame heights.
    depth: Vec<f32>,
    /// Where the picture has detail enough for the frames to tell one depth from another.
    known: Vec<bool>,
    /// Where the frames agree at no depth: what moves on its own, or is hidden in the others.
    moved: Vec<bool>,
}

/// Each frame's depth as the other frames bear it out, for cameras that are known and
/// travel: a plane sweep (Collins 1996).
///
/// A plane facing the frame's camera is tried at [`SWEEP_STEPS`] depths, even in `1/depth`
/// from far (6 resting distances) to near (0.3). At each the other frames are carried onto
/// it and compared; the nearer half of them is what counts (Kang and Szeliski 2001), so that
/// a pixel hidden in some frames is still matched in the others, over a 5 by 5 window. The
/// frames are compared with their longer side [`SWEEP_SIDE`] pixels: the depth sheet they
/// become is coarser than that.
fn swept_depths(frames: &[Vec<u8>], cams: &[Camera], (w, h): (usize, usize)) -> Vec<Swept> {
    let aspect = w as f64 / h as f64;
    let shrink = (SWEEP_SIDE / w.max(h) as f64).min(1.0);
    let ww = ((w as f64 * shrink).round_ties_even() as usize).max(16);
    let wh = ((h as f64 * shrink).round_ties_even() as usize).max(9);
    let small: Vec<Vec<u8>> = frames
        .par_iter()
        .map(|frame| resized_bytes(frame, (w, h), (ww, wh), 3))
        .collect();
    let rest = resting_distance();
    let inverse = linspace(1.0 / (6.0 * rest), 1.0 / (0.3 * rest), SWEEP_STEPS);
    let count = frames.len();
    (0..count)
        .into_par_iter()
        .map(|i| {
            let others: Vec<usize> = (0..count).filter(|j| *j != i).collect();
            let others: Vec<usize> = evenly(others.len(), MOST_COMPARED.min(others.len()))
                .into_iter()
                .map(|at| others[at])
                .collect();
            let half = others.len().div_ceil(2).max(1);
            let (pw, ph) = (ww + 4, wh + 4);
            let mut best = vec![f32::INFINITY; ww * wh];
            let mut worst = vec![f32::NEG_INFINITY; ww * wh];
            let mut best_at = vec![0usize; ww * wh];
            let mut errors = vec![0f32; others.len()];
            for (step, per_depth) in inverse.iter().enumerate() {
                let carried: Vec<(Vec<u8>, Vec<Place>)> = others
                    .iter()
                    .map(|j| {
                        let places =
                            carried_places(&cams[i], &cams[*j], (ww, wh), aspect, 1.0 / per_depth);
                        (read_at(&small[*j], (ww, wh), &places), places)
                    })
                    .collect();
                let mut cost = vec![0f32; ww * wh];
                for (p, slot) in cost.iter_mut().enumerate() {
                    for (error, (picture, places)) in errors.iter_mut().zip(&carried) {
                        *error = if places[p].2 {
                            let apart = |c: usize| {
                                (f32::from(picture[p * 3 + c]) - f32::from(small[i][p * 3 + c]))
                                    .abs()
                            };
                            (apart(0) + apart(1) + apart(2)) / 3.0
                        } else {
                            f32::INFINITY
                        };
                    }
                    errors.sort_by(f32::total_cmp);
                    let agreed = errors[..half].iter().filter(|e| e.is_finite()).count();
                    let total: f32 = errors[..half].iter().filter(|e| e.is_finite()).sum();
                    *slot = if agreed > 0 {
                        (f64::from(total) / agreed as f64) as f32
                    } else {
                        255.0
                    };
                }
                // The mean over 5 by 5, the picture's edge repeated past it: sums from the
                // corner, down each column and then along each row.
                let mut summed = vec![0f32; (pw + 1) * (ph + 1)];
                for y in 0..ph {
                    for x in 0..pw {
                        let from = cost[(y.saturating_sub(2)).min(wh - 1) * ww
                            + (x.saturating_sub(2)).min(ww - 1)];
                        summed[(y + 1) * (pw + 1) + x + 1] = from;
                    }
                }
                for x in 1..=pw {
                    for y in 2..=ph {
                        summed[y * (pw + 1) + x] += summed[(y - 1) * (pw + 1) + x];
                    }
                }
                for y in 1..=ph {
                    for x in 2..=pw {
                        summed[y * (pw + 1) + x] += summed[y * (pw + 1) + x - 1];
                    }
                }
                for y in 0..wh {
                    for x in 0..ww {
                        let at = |dy: usize, dx: usize| summed[(y + dy) * (pw + 1) + x + dx];
                        let mean = (at(5, 5) - at(0, 5) - at(5, 0) + at(0, 0)) / 25.0;
                        let p = y * ww + x;
                        if mean < best[p] {
                            (best[p], best_at[p]) = (mean, step);
                        }
                        worst[p] = worst[p].max(mean);
                    }
                }
            }
            let depth: Vec<f32> = best_at
                .iter()
                .map(|at| (1.0 / inverse[*at]) as f32)
                .collect();
            // Levels of 0..255: detail enough that the depths differ by more than the
            // picture's noise, and a best match still worse than a moving edge blurs to.
            let known: Vec<u8> = (0..ww * wh)
                .map(|p| u8::from(worst[p] - best[p] > 4.0) * 255)
                .collect();
            // A pixel no other frame shows at any depth (254 and up) is unseen, not moving.
            let moved: Vec<u8> = best
                .iter()
                .map(|b| u8::from(*b > 24.0 && *b < 254.0) * 255)
                .collect();
            Swept {
                depth: resized_f32(&depth, (ww, wh), (w, h)),
                known: resized_nearest(&known, (ww, wh), (w, h))
                    .iter()
                    .map(|k| *k > 0)
                    .collect(),
                // Spread a little past where it was found: a mover's own edge is part of it.
                moved: resized_bytes(&moved, (ww, wh), (w, h), 1)
                    .iter()
                    .map(|m| *m > 48)
                    .collect(),
            }
        })
        .collect()
}

/// Whether what a plane sweep could match at no depth, as a share of each frame, is
/// something moving. The first and last frames have every other frame to one side of them,
/// so what a near thing hides there is matched in none and reads as moved; what moves on its
/// own does so in most frames. Fewer than half is the camera's travel, not a mover.
fn moves_on_its_own(masks: &[Vec<bool>]) -> bool {
    2 * masks.iter().filter(|m| share(m) > LEAST_OF_A_FRAME).count() > masks.len()
}

fn share(mask: &[bool]) -> f64 {
    mask.iter().filter(|m| **m).count() as f64 / mask.len().max(1) as f64
}

/// Whether any frame's mask is a layer: more than a speck and less than the picture.
fn shows_a_layer(masks: &[Vec<bool>]) -> bool {
    masks
        .iter()
        .map(|m| share(m))
        .any(|s| s > LEAST_OF_A_FRAME && s < MOST_OF_A_FRAME)
}

// -- What moves, by the median of the frames ---------------------------------------------------

/// The middle of some values; the mean of the two middle ones of an even number.
fn middle(values: &mut [f32]) -> f32 {
    values.sort_by(f32::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// What in each frame is far from the median of the frames. With cameras, the frames are
/// first carried into the first camera's view, as flat pictures at the resting distance, so
/// that a camera that turns does not make every pixel a mover; a pixel counts in the median
/// only for the frames that see it, and each mask is carried back to its own frame.
fn far_from_the_median(
    frames: &[Vec<u8>],
    keys: Option<&[WorldCameraKey]>,
    cams: Option<&[Camera]>,
    (w, h): (usize, usize),
) -> Vec<Vec<bool>> {
    let aspect = w as f64 / h as f64;
    let rest = resting_distance();
    let pixels = w * h;
    // Each frame as the first camera would see it, and where it sees it at all.
    let aligned: Vec<(Vec<u8>, Option<Vec<bool>>)> = match (keys, cams) {
        (Some(keys), Some(cams)) => frames
            .par_iter()
            .enumerate()
            .map(|(at, frame)| {
                if at == 0 || same_camera(&keys[at], &keys[0]) {
                    return (frame.clone(), Some(vec![true; pixels]));
                }
                let places = carried_places(&cams[0], &cams[at], (w, h), aspect, rest);
                let seen = places.iter().map(|p| p.2).collect();
                (read_at(frame, (w, h), &places), Some(seen))
            })
            .collect(),
        _ => frames.iter().map(|frame| (frame.clone(), None)).collect(),
    };
    let mut median = vec![0f32; pixels * 3];
    median.par_chunks_mut(3).enumerate().for_each(|(p, out)| {
        let mut seen = Vec::with_capacity(frames.len());
        for (c, slot) in out.iter_mut().enumerate() {
            seen.clear();
            seen.extend(
                aligned
                    .iter()
                    .filter(|(_, fov)| fov.as_ref().is_none_or(|fov| fov[p]))
                    .map(|(picture, _)| f32::from(picture[p * 3 + c])),
            );
            if seen.is_empty() {
                seen.extend(
                    aligned
                        .iter()
                        .map(|(picture, _)| f32::from(picture[p * 3 + c])),
                );
            }
            *slot = middle(&mut seen);
        }
    });
    let apart: Vec<Vec<bool>> = aligned
        .par_iter()
        .map(|(picture, fov)| {
            (0..pixels)
                .map(|p| {
                    let sq = |c: usize| {
                        let d = f32::from(picture[p * 3 + c]) - median[p * 3 + c];
                        d * d
                    };
                    (sq(0) + sq(1) + sq(2)).sqrt() > FAR_FROM_THE_MEDIAN
                        && fov.as_ref().is_none_or(|fov| fov[p])
                })
                .collect()
        })
        .collect();
    let (Some(keys), Some(cams)) = (keys, cams) else {
        return apart;
    };
    apart
        .into_par_iter()
        .enumerate()
        .map(|(at, mask)| {
            if at == 0 || same_camera(&keys[at], &keys[0]) {
                return mask;
            }
            carried_places(&cams[at], &cams[0], (w, h), aspect, rest)
                .iter()
                .map(|&(sx, sy, seen)| {
                    let x = (sx.round_ties_even() as i64).clamp(0, w as i64 - 1) as usize;
                    let y = (sy.round_ties_even() as i64).clamp(0, h as i64 - 1) as usize;
                    mask[y * w + x] && seen
                })
                .collect()
        })
        .collect()
}

// -- A depth guessed from one picture ----------------------------------------------------------

/// How near each pixel of a picture looks, 0 (far) to 1 (near), with nothing to measure it
/// by: lower in the picture is nearer, sharper is nearer, and what `mask` covers is in front
/// of what it does not, rounded toward its middle.
pub(super) fn nearness_guessed(
    rgb: &[u8],
    (w, h): (usize, usize),
    mask: Option<&[bool]>,
) -> Vec<f32> {
    let luma: Vec<f32> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .map(|c| {
            let of = |v: u8| f32::from(v) / 255.0;
            0.2126 * of(c[0]) + 0.7152 * of(c[1]) + 0.0722 * of(c[2])
        })
        .collect();
    let down: Vec<f32> = linspace(0.0, 1.0, h).iter().map(|v| *v as f32).collect();
    let at = |y: usize, x: usize| luma[y * w + x];
    let edges: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (y, x)))
        .map(|(y, x)| {
            let lap = (4.0 * at(y, x)
                - at(y.saturating_sub(1), x)
                - at((y + 1).min(h - 1), x)
                - at(y, x.saturating_sub(1))
                - at(y, (x + 1).min(w - 1)))
            .abs();
            (lap * 4.0 * 255.0).clamp(0.0, 255.0) as u8
        })
        .collect();
    let coarse = ((w / 12).max(4), (h / 12).max(4));
    let sharp = resized_bytes(&resized_bytes(&edges, (w, h), coarse, 1), coarse, (w, h), 1);
    let mut near: Vec<f32> = (0..w * h)
        .map(|p| (0.70 * down[p / w] + 0.30 * (f32::from(sharp[p]) / 255.0)).clamp(0.0, 1.0))
        .collect();
    if let Some(mask) = mask.filter(|mask| mask.iter().any(|m| *m)) {
        let inside: Vec<f32> = distance_inside(mask, w, h)
            .iter()
            .map(|d| *d as f32)
            .collect();
        let most = inside.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for (p, slot) in near.iter_mut().enumerate() {
            *slot = if mask[p] {
                let round = if f64::from(most) > 1e-6 {
                    (inside[p].max(0.0) / (f64::from(most).max(1e-6) as f32)).sqrt()
                } else {
                    1.0
                };
                0.55 + 0.45 * round
            } else {
                0.48 * *slot
            };
        }
    }
    near.iter().map(|v| v.clamp(0.0, 1.0)).collect()
}

fn read_exact(path: &Path, bytes: usize, what: &str) -> Result<Vec<u8>> {
    let raw = std::fs::read(path)
        .map_err(|e| EngineError::msg(format!("reading {what} {}: {e}", path.display())))?;
    if raw.len() != bytes {
        return Err(EngineError::msg(format!(
            "{what} {} is {} bytes, not the {bytes} its frame has",
            path.display(),
            raw.len()
        )));
    }
    Ok(raw)
}

/// Say what `spec`'s frames show: what moves in each, and how far things are, as files in
/// its `out_dir`. Paths in `spec` are from `base_dir`.
pub fn run_world_observe_spec(
    spec: &WorldObserveSpec,
    base_dir: &Path,
) -> Result<WorldObserveReport> {
    let registry = crate::oracle::default_world_registry();
    run_world_observe_spec_with_oracles(spec, base_dir, &registry)
}

/// Same as [`run_world_observe_spec`], routing monocular depth estimation through `registry` so
/// pluggable [`kerf_oracle::DepthOracle`] backends (zero-model or neural) participate directly in
/// production world observation.
pub fn run_world_observe_spec_with_oracles(
    spec: &WorldObserveSpec,
    base_dir: &Path,
    registry: &kerf_oracle::OracleRegistry,
) -> Result<WorldObserveReport> {
    let base_dir = &std::path::absolute(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    let from = |p: &Path| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    let (w, h) = (spec.width as usize, spec.height as usize);
    let pixels = w
        .checked_mul(h)
        .filter(|n| *n > 0 && n.checked_mul(12).is_some())
        .ok_or_else(|| EngineError::msg("a frame has no pixels, or too many"))?;
    let count = spec.frames.len();
    if count == 0 {
        return Err(EngineError::msg("there are no frames to look at"));
    }
    let with_camera = spec.frames.iter().filter(|f| f.camera.is_some()).count();
    if with_camera != 0 && with_camera != count {
        return Err(EngineError::msg(
            "either every frame has a camera or none has",
        ));
    }
    let frames: Vec<Vec<u8>> = spec
        .frames
        .iter()
        .map(|f| read_exact(&from(&f.rgb_path), pixels * 3, "frame"))
        .collect::<Result<_>>()?;
    let aspect = w as f64 / h as f64;
    let keys: Option<Vec<WorldCameraKey>> = spec.frames.iter().map(|f| f.camera).collect();
    let cams: Option<Vec<Camera>> = keys
        .as_ref()
        .map(|keys| keys.iter().map(|k| k.to_kerf_camera(aspect)).collect());
    let layers: Option<Vec<Vec<bool>>> = match (&spec.layer_mask_paths, &spec.layer_labels) {
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(EngineError::msg(
                "the layers are given as masks or as label maps, not as both",
            ));
        }
        (Some(paths), None) if paths.len() != count => {
            return Err(EngineError::msg(format!(
                "{} layer masks for {count} frames",
                paths.len()
            )));
        }
        (None, Some(labels)) if labels.paths.len() != count => {
            return Err(EngineError::msg(format!(
                "{} label maps for {count} frames",
                labels.paths.len()
            )));
        }
        (Some(paths), None) => Some(
            paths
                .iter()
                .map(|p| {
                    Ok(read_exact(&from(p), pixels, "mask")?
                        .iter()
                        .map(|b| *b != 0)
                        .collect())
                })
                .collect::<Result<_>>()?,
        ),
        (None, Some(labels)) => {
            let size = (labels.width as usize, labels.height as usize);
            let cells = size
                .0
                .checked_mul(size.1)
                .filter(|cells| *cells > 0)
                .ok_or_else(|| EngineError::msg("a label map has no pixels, or too many"))?;
            Some(
                labels
                    .paths
                    .iter()
                    .map(|p| {
                        let map = read_exact(&from(p), cells, "label map")?;
                        Ok(not_background(&map, size, (w, h)))
                    })
                    .collect::<Result<_>>()?,
            )
        }
    };

    // A camera that travels shows near things sliding past far ones, which is no motion of
    // theirs: what the frames say of depth is read first, and with it which pixels no depth
    // accounts for.
    let swept: Option<Vec<Swept>> = cams
        .as_ref()
        .filter(|cams| {
            let travel = cams
                .iter()
                .map(|cam| {
                    (0..3)
                        .map(|k| (cam.eye[k] - cams[0].eye[k]).powi(2))
                        .sum::<f64>()
                        .sqrt()
                })
                .fold(0.0, f64::max);
            (spec.find_movers || spec.estimate_depth)
                && count >= 3
                && travel > TRAVEL_FOR_DEPTH * resting_distance()
        })
        .map(|cams| swept_depths(&frames, cams, (w, h)));
    // Only what no depth accounts for moves; and if that is the camera's travel, nothing does.
    let unexplained = |found: Vec<Vec<bool>>| -> Vec<Vec<bool>> {
        let Some(swept) = &swept else {
            return found;
        };
        let kept: Vec<Vec<bool>> = found
            .iter()
            .zip(swept)
            .map(|(mask, s)| mask.iter().zip(&s.moved).map(|(m, v)| *m && *v).collect())
            .collect();
        if moves_on_its_own(&kept) {
            kept
        } else {
            vec![vec![false; pixels]; count]
        }
    };
    let masks: Option<Vec<Vec<bool>>> = if let Some(layers) = layers {
        Some(unexplained(layers)).filter(|masks| shows_a_layer(masks))
    } else if spec.find_movers && count >= 2 {
        let found = far_from_the_median(&frames, keys.as_deref(), cams.as_deref(), (w, h));
        Some(unexplained(found)).filter(|masks| shows_a_layer(masks))
    } else {
        None
    };
    // Where no layers were looked for, the sweep still says whether something moves.
    let still = masks.is_none()
        && swept.as_ref().is_none_or(|swept| {
            !moves_on_its_own(&swept.iter().map(|s| s.moved.clone()).collect::<Vec<_>>())
        });
    let (depth, depths): (DepthSource, Option<Vec<Vec<f32>>>) = match (&swept, spec.estimate_depth)
    {
        (_, false) => (DepthSource::None, None),
        // Measured, where the camera's travel lets it be: each frame's depth as the other
        // frames bear it out, and a smooth fill where the picture has nothing to match.
        (Some(swept), true) if still => (
            DepthSource::Measured,
            Some(
                swept
                    .par_iter()
                    .map(|s| fill_depth(&s.depth, &s.known, w, h, FILL_SWEEPS))
                    .collect(),
            ),
        ),
        // Something moves on its own under a camera that travels. The frames agree on no
        // depth for it, and a depth guessed from one picture cannot stand beside a camera
        // that was solved: the world is left flat, each layer in front of the background.
        (Some(_), true) => (DepthSource::FlatUnderMotion, None),
        (None, true) => {
            let depth_oracle = &registry.depth;
            let is_default_zero_model =
                depth_oracle.descriptor().id == "kerf.zero_model.analytical_depth";
            let oracle_ctx = kerf_oracle::OracleContext::default();
            (
                DepthSource::Guessed,
                Some(
                    frames
                        .par_iter()
                        .enumerate()
                        .map(|(at, frame)| {
                            let mask = masks.as_ref().map(|masks| masks[at].as_slice());
                            if mask.is_none() || !is_default_zero_model {
                                let mut rgba = Vec::with_capacity(pixels * 4);
                                for px in frame.as_chunks::<3>().0 {
                                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                                }
                                let raw_fov =
                                    keys.as_ref().map_or(Camera::RESTING_FOV, |ks| ks[at].fov);
                                let fov_deg = if raw_fov.is_finite() {
                                    raw_fov.clamp(1.0, 170.0)
                                } else {
                                    Camera::RESTING_FOV
                                };
                                let frame_ref = kerf_oracle::DepthFrameRef {
                                    width: w as u32,
                                    height: h as u32,
                                    rgba_u8: &rgba,
                                    fov_deg,
                                };
                                if let Ok(map) = depth_oracle.estimate_depth(frame_ref, &oracle_ctx)
                                    && map.width == w as u32
                                    && map.height == h as u32
                                    && map.depth.len() == pixels
                                    && map.depth.iter().all(|z| z.is_finite() && *z > 0.0)
                                {
                                    return map.depth;
                                }
                            }
                            // Mover-aware analytical fallback: 1.1 (nearest) to 3.2 (farthest).
                            nearness_guessed(frame, (w, h), mask)
                                .iter()
                                .map(|near| 1.1 + 2.1 * (1.0 - near.clamp(0.0, 1.0)))
                                .collect()
                        })
                        .collect(),
                ),
            )
        }
    };

    let out_dir = from(&spec.out_dir);
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| EngineError::msg(format!("creating {}: {e}", out_dir.display())))?;
    let written = |name: String, bytes: Vec<u8>| -> Result<PathBuf> {
        let path = out_dir.join(name);
        std::fs::write(&path, bytes)
            .map_err(|e| EngineError::msg(format!("writing {}: {e}", path.display())))?;
        Ok(path)
    };
    Ok(WorldObserveReport {
        mask_paths: masks
            .map(|masks| {
                masks
                    .iter()
                    .enumerate()
                    .map(|(at, mask)| {
                        let bytes = mask.iter().map(|m| u8::from(*m) * 255).collect();
                        written(format!("mask_{at}.u8"), bytes)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?,
        depth_paths: depths
            .map(|depths| {
                depths
                    .iter()
                    .enumerate()
                    .map(|(at, depth)| {
                        let bytes = depth.iter().flat_map(|d| d.to_le_bytes()).collect();
                        written(format!("depth_{at}.f32"), bytes)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?,
        depth,
    })
}
