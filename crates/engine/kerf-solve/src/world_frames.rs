//! The frames of a video a world is made from: which of them are read, when the video shows
//! each, and where a solved camera is at those times — what `kerf world frames` does, and
//! what `kerf world track --sample-at` adds to a track.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::camera_track::{CameraKeyframe, CameraTrackResult};
use kerf_media::error::{EngineError, Result};
use kerf_media::process::ffmpeg::{resolve_ffmpeg_bin, resolve_ffprobe_bin, run};

/// The most frames `kerf world segment` reads at once.
pub const MOST_LAYER_FRAMES: usize = crate::world_segment::MOST_FRAMES;

/// The fewest frames motion layers are found on.
const FEWEST_LAYER_FRAMES: usize = crate::world_segment::FEWEST_FRAMES;

/// The vertical field of view at which a clip at z = 0 is its flat self, in degrees.
const RESTING_FOV_DEG: f64 = kerf_geom::place::Camera::RESTING_FOV;

/// `count` frames of a video of `in_video`, by number, from its first to its last and as
/// evenly between as whole frames allow: the frames `kerf world segment` reads for the same
/// count over the same span.
pub fn even_frames(in_video: usize, count: usize) -> Vec<usize> {
    if count <= 1 || in_video <= 1 {
        return vec![0];
    }
    let last = in_video - 1;
    (0..count)
        .map(|k| (last * k + (count - 1) / 2) / (count - 1))
        .collect()
}

/// `count` frames of a video of `in_video`, by number, from its first to its last: taken
/// evenly from among the frames the motion layers are found on ([`even_frames`] of up to
/// [`MOST_LAYER_FRAMES`]), so that every frame read has its layers, found with the frames
/// between to go by.
pub fn frames_to_read(in_video: usize, count: usize) -> Vec<usize> {
    let dense = even_frames(in_video, MOST_LAYER_FRAMES.min(in_video));
    if count > dense.len() {
        // More than the layers are found on: these have none, and are spread as they are.
        return even_frames(in_video, count.min(in_video));
    }
    even_frames(dense.len(), count)
        .into_iter()
        .map(|at| dense[at])
        .collect()
}

/// When the frames that were read are shown, and which of them a player shows at all.
#[derive(Clone, Debug, PartialEq)]
pub struct Timed {
    /// Which of the frames read are kept, by their place among those read.
    pub kept: Vec<usize>,
    /// Each kept frame's number in the video.
    pub numbers: Vec<usize>,
    /// When each kept frame is shown, in seconds from the first.
    pub times: Vec<f64>,
    /// Whether each is shown when its number says, as the engine counts a video's frames.
    pub on_the_beat: bool,
    /// How long the world made from them lasts.
    pub duration: f64,
}

/// What the frames read of a video are to a world: `asked` are the numbers asked for, of
/// which the first `read` came; `shown` is when the video says it shows each, where it said
/// so for every one; the video has `in_video` frames at `fps` and lasts `duration` seconds.
pub fn timed(
    asked: &[usize],
    read: usize,
    shown: &[f64],
    fps: f64,
    in_video: usize,
    duration: f64,
) -> Timed {
    // Fewer frames than were asked for: the video holds fewer than were counted, and the
    // ones read are the first of those asked for.
    let mut whole = read == asked.len();
    let mut numbers: Vec<usize> = asked.iter().copied().take(read).collect();
    let read = numbers.len();
    let mut kept: Vec<usize> = (0..read).collect();
    let mut shown: Vec<f64> = shown.to_vec();
    if shown.len() == read {
        // A video cut without re-encoding can open on frames from before its start, whose
        // times run up to and past those of the frames that follow. A player shows none of
        // them: a frame stays only if every frame after it is later than it is.
        let mut later = Vec::new();
        let mut soonest = f64::INFINITY;
        for at in (0..read).rev() {
            if shown[at] < soonest {
                later.push(at);
                soonest = shown[at];
            }
        }
        later.reverse();
        if later.len() < read {
            whole = false;
            numbers = later.iter().map(|at| numbers[*at]).collect();
            shown = later.iter().map(|at| shown[*at]).collect();
            kept = later;
        }
    }
    let times: Vec<f64> = if shown.len() == kept.len() && !kept.is_empty() {
        shown.iter().map(|t| t - shown[0]).collect()
    } else {
        numbers.iter().map(|index| *index as f64 / fps).collect()
    };
    let on_the_beat = whole
        && times
            .iter()
            .zip(&numbers)
            .all(|(t, index)| (t - *index as f64 / fps).abs() < 0.5 / fps);
    let mut lasts = duration;
    if let (Some(last_time), Some(last_number)) = (times.last(), numbers.last()) {
        // The world ends on the video's last frame: at that frame's own time where it was
        // read, and a frame short of the video's length where it was not.
        let to_the_end = whole && *last_number + 1 == in_video;
        lasts = if to_the_end {
            *last_time
        } else {
            let short = duration - 1.0 / fps;
            if short > *last_time {
                short
            } else {
                *last_time
            }
        };
    }
    Timed {
        kept,
        numbers,
        times,
        on_the_beat,
        duration: lasts,
    }
}

/// What `kerf world frames` is asked.
#[derive(Clone, Debug)]
pub struct WorldFramesSpec {
    pub video_path: PathBuf,
    /// The most frames to read, from the video's first to its last.
    pub max_frames: usize,
    /// The folder the frames are written into.
    pub out_dir: PathBuf,
}

/// The frames motion layers are to be found on for the frames read (`kerf world segment`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayerFrames {
    /// Their numbers in the video.
    pub frame_numbers: Vec<usize>,
    /// Where in the video the first and the last of them are, in seconds.
    pub from_secs: f64,
    pub to_secs: f64,
    /// Which of them each frame read is.
    pub at: Vec<usize>,
}

/// What `kerf world frames` answers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorldFramesReport {
    /// The size of every frame, in pixels.
    pub width: u32,
    pub height: u32,
    /// The video's frame rate, and how many frames it holds.
    pub fps: f64,
    pub frames_in_video: usize,
    /// Each frame's number in the video.
    pub frame_numbers: Vec<usize>,
    /// When the video shows each, in seconds from the first of them.
    pub times_secs: Vec<f64>,
    /// How long a world made from them lasts, in seconds.
    pub duration_secs: f64,
    /// Whether each frame is shown when its number says.
    pub on_the_beat: bool,
    /// The frames to find motion layers on; none where the frames read are not all among
    /// them, or are not shown when their numbers say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layers: Option<LayerFrames>,
    /// One file a frame: raw `u8` RGB, `width * height * 3` bytes.
    pub frame_paths: Vec<PathBuf>,
}

/// A number ffprobe wrote, as text or as a number, if it is one above zero.
fn above_zero(value: Option<&serde_json::Value>) -> Option<f64> {
    let number = match value? {
        serde_json::Value::String(text) => text.trim().parse::<f64>().ok()?,
        other => other.as_f64()?,
    };
    (number.is_finite() && number > 0.0).then_some(number)
}

/// A frame rate as ffprobe writes it, `30000/1001`; 30 where it is none.
fn rate_of(raw: &str) -> f64 {
    let (above, below) = raw.split_once('/').unwrap_or((raw, ""));
    let below = if below.is_empty() { "1" } else { below };
    let fps = match (above.trim().parse::<f64>(), below.trim().parse::<f64>()) {
        (Ok(above), Ok(below)) if below > 0.0 && above > 0.0 => above / below,
        _ => 30.0,
    };
    if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        30.0
    }
}

/// When `showinfo` said each frame that passed it is shown, and the size it gave the first.
fn shown_in(stderr: &str) -> (Vec<f64>, Option<(u32, u32)>) {
    let mut times = Vec::new();
    let mut size = None;
    for line in stderr.lines() {
        let Some((_, said)) = line.split_once("Parsed_showinfo") else {
            continue;
        };
        let Some((_, after)) = said.split_once("pts_time:") else {
            continue;
        };
        let after = after.trim_start();
        let digits = after
            .char_indices()
            .find(|(at, c)| !(c.is_ascii_digit() || *c == '.' || (*at == 0 && *c == '-')))
            .map_or(after.len(), |(at, _)| at);
        if let Ok(time) = after[..digits].parse::<f64>() {
            times.push(time);
        }
        if size.is_none() {
            size = said.split_whitespace().find_map(|word| {
                let (w, h) = word.strip_prefix("s:")?.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            });
        }
    }
    (times, size)
}

/// Read up to `spec.max_frames` frames of the video `spec` names, a path under `base_dir`
/// unless it is absolute, from its first to its last and each at the time the video shows
/// it, into `spec.out_dir` as `f_0001.rgb` and on.
pub fn read_video_frames(spec: &WorldFramesSpec, base_dir: &Path) -> Result<WorldFramesReport> {
    let under = |path: &Path| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base_dir.join(path)
        }
    };
    let video = under(&spec.video_path);
    if !video.is_file() {
        return Err(EngineError::msg(format!(
            "video file not found: {}",
            video.display()
        )));
    }
    let video_arg = video.to_string_lossy().into_owned();
    let probed = run(
        resolve_ffprobe_bin(),
        &[
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "v:0".into(),
            "-count_frames".into(),
            "-show_entries".into(),
            "stream=width,height,r_frame_rate,duration,nb_read_frames:format=duration".into(),
            "-of".into(),
            "json".into(),
            video_arg.clone(),
        ],
    )?;
    let probed: serde_json::Value = serde_json::from_str(&probed.stdout)?;
    let Some(info) = probed
        .get("streams")
        .and_then(|streams| streams.as_array())
        .and_then(|streams| streams.first())
    else {
        return Err(EngineError::msg(format!(
            "no video stream found in `{}`",
            video.display()
        )));
    };
    let fps = rate_of(
        info.get("r_frame_rate")
            .and_then(|rate| rate.as_str())
            .unwrap_or("30/1"),
    );
    let duration = above_zero(info.get("duration"))
        .or_else(|| above_zero(probed.get("format").and_then(|f| f.get("duration"))))
        .unwrap_or(2.0);
    // The frames read are frames of the video, named by their number: each is the world's
    // at the very time the video shows it, and the world is as long as the video is.
    let counted = match info.get("nb_read_frames") {
        Some(serde_json::Value::String(text)) => text.trim().parse::<i64>().ok(),
        Some(other) => other.as_i64(),
        None => None,
    };
    let in_video = match counted {
        Some(count) if count >= 1 => count as usize,
        _ => ((duration * fps).round_ties_even() as usize).max(1),
    };
    let asked = frames_to_read(in_video, spec.max_frames.max(1));

    let out_dir = under(&spec.out_dir);
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| EngineError::msg(format!("creating {}: {e}", out_dir.display())))?;
    let out_dir = std::path::absolute(&out_dir).unwrap_or(out_dir);
    let frame_path = |n: usize| out_dir.join(format!("f_{n:04}.rgb"));
    for n in 1..=asked.len() {
        // What an earlier reading left is not this one's.
        let _ = std::fs::remove_file(frame_path(n));
    }
    // In groups: the filter's parser takes no more than a hundred terms in a row.
    let picked = asked
        .chunks(40)
        .map(|group| {
            let terms: Vec<String> = group.iter().map(|n| format!("eq(n\\,{n})")).collect();
            format!("({})", terms.join("+"))
        })
        .collect::<Vec<_>>()
        .join("+");
    let read = run(
        resolve_ffmpeg_bin(),
        &[
            "-hide_banner".into(),
            "-nostats".into(),
            "-loglevel".into(),
            "info".into(),
            "-y".into(),
            "-i".into(),
            video_arg,
            // Each frame's own time is said as it passes (`showinfo`); then they are retimed
            // a second apart and written one a second, so that none is written twice to fill
            // a gap, or dropped, whatever the video's own timing.
            "-vf".into(),
            format!("select={picked},showinfo,setpts=N/TB"),
            "-r".into(),
            "1".into(),
            "-frames:v".into(),
            asked.len().to_string(),
            "-c:v".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "rgb24".into(),
            "-f".into(),
            "image2".into(),
            out_dir.join("f_%04d.rgb").to_string_lossy().into_owned(),
        ],
    )?;
    let written = (1..=asked.len())
        .take_while(|n| frame_path(*n).is_file())
        .count();
    if written == 0 {
        return Err(EngineError::msg(format!(
            "ffmpeg extracted zero video frames from `{}`",
            video.display()
        )));
    }
    let (shown, said_size) = shown_in(&read.stderr);
    let size_of = |name: &str| {
        info.get(name)
            .and_then(serde_json::Value::as_u64)
            .and_then(|side| u32::try_from(side).ok())
    };
    // The size the frames pass the filter at, which is not the stream's where it is turned.
    let (width, height) = said_size
        .or_else(|| Some((size_of("width")?, size_of("height")?)))
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or_else(|| {
            EngineError::msg(format!("the frames of `{}` have no size", video.display()))
        })?;
    let bytes = u64::from(width) * u64::from(height) * 3;
    for n in 1..=written {
        let path = frame_path(n);
        let holds = std::fs::metadata(&path)?.len();
        if holds != bytes {
            return Err(EngineError::msg(format!(
                "frame {} is {holds} bytes, not the {bytes} a frame of {width}x{height} has",
                path.display()
            )));
        }
    }

    let timed = timed(&asked, written, &shown, fps, in_video, duration);
    let dense = even_frames(in_video, MOST_LAYER_FRAMES.min(in_video));
    let layers = (timed.on_the_beat && dense.len() >= FEWEST_LAYER_FRAMES)
        .then(|| {
            timed
                .numbers
                .iter()
                .map(|number| dense.iter().position(|among| among == number))
                .collect::<Option<Vec<usize>>>()
        })
        .flatten()
        .map(|at| LayerFrames {
            from_secs: dense[0] as f64 / fps,
            to_secs: dense[dense.len() - 1] as f64 / fps,
            frame_numbers: dense,
            at,
        });
    Ok(WorldFramesReport {
        width,
        height,
        fps,
        frames_in_video: in_video,
        frame_paths: timed.kept.iter().map(|at| frame_path(at + 1)).collect(),
        frame_numbers: timed.numbers,
        times_secs: timed.times,
        duration_secs: timed.duration,
        on_the_beat: timed.on_the_beat,
        layers,
    })
}

// -- A solved camera at the times of the frames -------------------------------------------------

/// A camera at one time, in `gen=camera@1` parameters.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SampledCameraKey {
    pub t: f64,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub pan: f64,
    pub tilt: f64,
    pub roll: f64,
    pub fov: f64,
}

type Mat3 = [[f64; 3]; 3];

/// A rigid pose: a turn and a place.
#[derive(Clone, Copy, Debug)]
struct Pose {
    r: Mat3,
    t: [f64; 3],
}

/// The distance at which a clip at z = 0 is its flat self, in frame heights.
fn resting_distance() -> f64 {
    kerf_geom::place::Camera::resting_distance_norm()
}

fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    // Each sum from zero and left to right, as the SDK's poses were multiplied: the same
    // cameras to the last bit.
    std::array::from_fn(|r| {
        std::array::from_fn(|c| 0.0 + a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c])
    })
}

fn apply(a: &Mat3, v: [f64; 3]) -> [f64; 3] {
    [
        a[0][0] * v[0] + a[0][1] * v[1] + a[0][2] * v[2],
        a[1][0] * v[0] + a[1][1] * v[1] + a[1][2] * v[2],
        a[2][0] * v[0] + a[2][1] * v[1] + a[2][2] * v[2],
    ]
}

fn skew(w: [f64; 3]) -> Mat3 {
    [[0.0, -w[2], w[1]], [w[2], 0.0, -w[0]], [-w[1], w[0], 0.0]]
}

/// `identity + a * k + b * k2`, cell by cell.
fn about(k: &Mat3, k2: &Mat3, a: f64, b: f64) -> Mat3 {
    std::array::from_fn(|r| {
        std::array::from_fn(|c| (if r == c { 1.0 } else { 0.0 }) + a * k[r][c] + b * k2[r][c])
    })
}

/// Shepperd's rotation matrix to unit quaternion `(x, y, z, w)`.
pub(crate) fn quaternion_of(r: &Mat3) -> [f64; 4] {
    let trace = r[0][0] + r[1][1] + r[2][2];
    let root = |under: f64| (if under > 1e-18 { under } else { 1e-18 }).sqrt() * 2.0;
    let q = if trace > 0.0 {
        let s = root(trace + 1.0);
        [
            (r[2][1] - r[1][2]) / s,
            (r[0][2] - r[2][0]) / s,
            (r[1][0] - r[0][1]) / s,
            0.25 * s,
        ]
    } else if r[0][0] > r[1][1] && r[0][0] > r[2][2] {
        let s = root(1.0 + r[0][0] - r[1][1] - r[2][2]);
        [
            0.25 * s,
            (r[0][1] + r[1][0]) / s,
            (r[0][2] + r[2][0]) / s,
            (r[2][1] - r[1][2]) / s,
        ]
    } else if r[1][1] > r[2][2] {
        let s = root(1.0 + r[1][1] - r[0][0] - r[2][2]);
        [
            (r[0][1] + r[1][0]) / s,
            0.25 * s,
            (r[1][2] + r[2][1]) / s,
            (r[0][2] - r[2][0]) / s,
        ]
    } else {
        let s = root(1.0 + r[2][2] - r[0][0] - r[1][1]);
        [
            (r[0][2] + r[2][0]) / s,
            (r[1][2] + r[2][1]) / s,
            0.25 * s,
            (r[1][0] - r[0][1]) / s,
        ]
    };
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if n <= 1e-15 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
}

fn turn_log(r: &Mat3) -> [f64; 3] {
    let trace = r[0][0] + r[1][1] + r[2][2];
    let cos = (0.5 * (trace - 1.0)).clamp(-1.0, 1.0);
    let angle = cos.acos();
    if angle < 1e-7 {
        return [
            0.5 * (r[2][1] - r[1][2]),
            0.5 * (r[0][2] - r[2][0]),
            0.5 * (r[1][0] - r[0][1]),
        ];
    }
    if std::f64::consts::PI - angle < 1e-4 {
        // Near a half turn the axis is read from the quaternion.
        let [qx, qy, qz, qw] = quaternion_of(r);
        let length = (qx * qx + qy * qy + qz * qz).sqrt();
        if length < 1e-12 {
            return [0.0, 0.0, 0.0];
        }
        let sign = if qw < 0.0 { -1.0 } else { 1.0 };
        let around = 2.0 * length.atan2(qw.abs());
        let s = sign * around / length;
        return [qx * s, qy * s, qz * s];
    }
    let s = angle / (2.0 * angle.sin());
    [
        (r[2][1] - r[1][2]) * s,
        (r[0][2] - r[2][0]) * s,
        (r[1][0] - r[0][1]) * s,
    ]
}

impl Pose {
    /// `Ry(ry) * Rx(rx) * Rz(rz)` in degrees, at `t`.
    fn turned(rx: f64, ry: f64, rz: f64, t: [f64; 3]) -> Self {
        let (cx, sx) = (rx.to_radians().cos(), rx.to_radians().sin());
        let (cy, sy) = (ry.to_radians().cos(), ry.to_radians().sin());
        let (cz, sz) = (rz.to_radians().cos(), rz.to_radians().sin());
        let about_x = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
        let about_y = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
        let about_z = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
        Self {
            r: mul(&mul(&about_y, &about_x), &about_z),
            t,
        }
    }

    /// `(rx, ry, rz)` in degrees of `Ry(ry) * Rx(rx) * Rz(rz)`.
    fn turns(&self) -> [f64; 3] {
        let rx = (-self.r[1][2]).clamp(-1.0, 1.0).asin();
        let (ry, rz) = if rx.cos().abs() > 1e-7 {
            (
                self.r[0][2].atan2(self.r[2][2]),
                self.r[1][0].atan2(self.r[1][1]),
            )
        } else {
            ((-self.r[2][0]).atan2(self.r[0][0]), 0.0)
        };
        [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]
    }

    fn then(&self, other: &Self) -> Self {
        let moved = apply(&self.r, other.t);
        Self {
            r: mul(&self.r, &other.r),
            t: [
                self.t[0] + moved[0],
                self.t[1] + moved[1],
                self.t[2] + moved[2],
            ],
        }
    }

    fn inverse(&self) -> Self {
        let back: Mat3 = std::array::from_fn(|r| std::array::from_fn(|c| self.r[c][r]));
        Self {
            t: apply(&back, [-self.t[0], -self.t[1], -self.t[2]]),
            r: back,
        }
    }

    /// The Lie exponential of a twist: a turn `w` and a travel `v`.
    fn exp(w: [f64; 3], v: [f64; 3]) -> Self {
        let th2 = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
        let k = skew(w);
        let k2 = mul(&k, &k);
        let (a, b, c) = if th2 < 1e-10 {
            (
                1.0 - th2 / 6.0 + (th2 * th2) / 120.0,
                0.5 - th2 / 24.0 + (th2 * th2) / 720.0,
                1.0 / 6.0 - th2 / 120.0 + (th2 * th2) / 5040.0,
            )
        } else {
            let th = th2.sqrt();
            (
                th.sin() / th,
                (1.0 - th.cos()) / th2,
                (th - th.sin()) / (th2 * th),
            )
        };
        Self {
            r: about(&k, &k2, a, b),
            t: apply(&about(&k, &k2, b, c), v),
        }
    }

    /// The twist whose exponential this is.
    fn log(&self) -> ([f64; 3], [f64; 3]) {
        let w = turn_log(&self.r);
        let th2 = w[0] * w[0] + w[1] * w[1] + w[2] * w[2];
        let c = if th2 < 1e-10 {
            1.0 / 12.0 + th2 / 720.0
        } else {
            let th = th2.sqrt();
            let half = 0.5 * th;
            (1.0 - th * half.cos() / (2.0 * half.sin())) / th2
        };
        let k = skew(w);
        let k2 = mul(&k, &k);
        (w, apply(&about(&k, &k2, -0.5, c), self.t))
    }

    /// The shortest way from this pose to `other`, `alpha` of the way along.
    fn toward(&self, other: &Self, alpha: f64) -> Self {
        let a = alpha.clamp(0.0, 1.0);
        if a <= 0.0 {
            return *self;
        }
        if a >= 1.0 {
            return *other;
        }
        let (w, v) = self.inverse().then(other).log();
        self.then(&Self::exp(
            [w[0] * a, w[1] * a, w[2] * a],
            [v[0] * a, v[1] * a, v[2] * a],
        ))
    }
}

fn pose_of(key: &SampledCameraKey, aspect: f64) -> Pose {
    Pose::turned(
        key.tilt,
        key.pan,
        key.roll,
        [key.x * aspect, key.y, key.z - resting_distance()],
    )
}

/// A camera's keys in the order of their times, and the camera they give at any time.
struct Keyed {
    keys: Vec<SampledCameraKey>,
    aspect: f64,
}

impl Keyed {
    fn of(keyframes: &[CameraKeyframe], fov: f64, aspect: f64) -> Self {
        let mut keys: Vec<SampledCameraKey> = keyframes
            .iter()
            .map(|key| SampledCameraKey {
                t: key.at_secs,
                x: key.x,
                y: key.y,
                z: key.z,
                pan: key.pan,
                tilt: key.tilt,
                roll: key.roll,
                fov: key.fov,
            })
            .collect();
        if keys.is_empty() {
            keys.push(SampledCameraKey {
                t: 0.0,
                x: 0.0,
                y: 0.0,
                z: 0.0,
                pan: 0.0,
                tilt: 0.0,
                roll: 0.0,
                fov,
            });
        }
        keys.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        Self { keys, aspect }
    }

    fn at(&self, t: f64) -> SampledCameraKey {
        let (first, last) = (self.keys[0], self.keys[self.keys.len() - 1]);
        if self.keys.len() == 1 || t <= first.t {
            return first;
        }
        if t >= last.t {
            return last;
        }
        for pair in self.keys.windows(2) {
            let (k0, k1) = (pair[0], pair[1]);
            if k0.t <= t && t <= k1.t {
                let span = k1.t - k0.t;
                let alpha = (t - k0.t) / (if span > 1e-9 { span } else { 1e-9 });
                let pose = pose_of(&k0, self.aspect).toward(&pose_of(&k1, self.aspect), alpha);
                let [tilt, pan, roll] = pose.turns();
                return SampledCameraKey {
                    t,
                    x: pose.t[0]
                        / (if self.aspect > 1e-9 {
                            self.aspect
                        } else {
                            1e-9
                        }),
                    y: pose.t[1],
                    z: pose.t[2] + resting_distance(),
                    pan,
                    tilt,
                    roll,
                    fov: k0.fov + (k1.fov - k0.fov) * alpha,
                };
            }
        }
        last
    }
}

/// A lens a report gives, if it is one.
fn lens(fov: f64) -> Option<f64> {
    (fov.is_finite() && fov > 0.0).then_some(fov)
}

/// Where a tracked camera is at each of `times`, for a frame `aspect` times as wide as it is
/// tall: between two keys of a shot, the shortest way from one pose to the other; before a
/// shot's first key or after its last, that key; and where the track has several shots, the
/// camera of the shot each time is in, or of the nearest where it is in none.
pub fn sample_track(
    track: &CameraTrackResult,
    times: &[f64],
    aspect: f64,
) -> Vec<SampledCameraKey> {
    let resting = lens(track.fov_deg).unwrap_or(RESTING_FOV_DEG);
    let shot_camera = |index: usize| {
        let shot = &track.shots[index];
        let keyframes = if shot.keyframes.is_empty() && index == 0 {
            &track.keyframes
        } else {
            &shot.keyframes
        };
        Keyed::of(keyframes, lens(shot.fov_deg).unwrap_or(resting), aspect)
    };
    let cameras: Vec<(f64, f64, Keyed)> = match track.shots.len() {
        0 => vec![(0.0, 0.0, Keyed::of(&track.keyframes, resting, aspect))],
        1 => vec![(0.0, 0.0, shot_camera(0))],
        count => (0..count)
            .map(|index| {
                let shot = &track.shots[index];
                (shot.start_secs, shot.end_secs, shot_camera(index))
            })
            .collect(),
    };
    times
        .iter()
        .map(|t| {
            let mut chosen = &cameras[0].2;
            if cameras.len() > 1 {
                let mut nearest = f64::INFINITY;
                for (start, end, camera) in &cameras {
                    if *start - 1e-6 <= *t && *t <= *end + 1e-6 {
                        chosen = camera;
                        break;
                    }
                    let away = if *t < *start { *start - *t } else { *t - *end };
                    if away < nearest {
                        nearest = away;
                        chosen = camera;
                    }
                }
            }
            SampledCameraKey {
                t: *t,
                ..chosen.at(*t)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_read_is_one_the_layers_are_found_on() {
        for in_video in [1usize, 2, 3, 23, 24, 25, 130, 1001] {
            let dense = even_frames(in_video, MOST_LAYER_FRAMES.min(in_video));
            assert_eq!((dense[0], dense[dense.len() - 1]), (0, in_video - 1));
            assert!(dense.windows(2).all(|pair| pair[0] < pair[1]), "{dense:?}");
            for count in 1..=dense.len() {
                let read = frames_to_read(in_video, count);
                assert_eq!(read.len(), count);
                assert!(read.iter().all(|n| dense.contains(n)), "{read:?}");
                assert_eq!(read[0], 0);
                if count > 1 {
                    assert_eq!(read[count - 1], in_video - 1);
                }
            }
            // More than the layers are found on: every frame at most, each once.
            let all = frames_to_read(in_video, in_video + 7);
            assert_eq!(all, (0..in_video).collect::<Vec<_>>());
        }
    }

    #[test]
    fn frames_from_before_a_videos_start_are_not_the_worlds() {
        // Two frames whose times run past the ones that follow, as a video cut without
        // re-encoding opens: a player shows neither.
        let found = timed(
            &[0, 2, 4, 6, 8],
            5,
            &[0.3, 0.5, 0.2, 0.4, 0.6],
            10.0,
            9,
            0.9,
        );
        assert_eq!(found.kept, vec![2, 3, 4]);
        assert_eq!(found.numbers, vec![4, 6, 8]);
        assert!(!found.on_the_beat);
        assert!((found.times[2] - 0.4).abs() < 1e-12, "{:?}", found.times);
        assert!((found.duration - 0.8).abs() < 1e-12, "{}", found.duration);

        // Every frame at its number's time: the world ends on the last one's.
        let even = timed(&[0, 4, 8], 3, &[1.0, 1.4, 1.8], 10.0, 9, 0.9);
        assert!(even.on_the_beat);
        assert_eq!(even.kept, vec![0, 1, 2]);
        assert!((even.duration - 0.8).abs() < 1e-12);

        // Fewer came than were asked for, and their times were not said: by their numbers.
        let short = timed(&[0, 4, 8], 2, &[], 10.0, 9, 0.9);
        assert_eq!(
            (short.numbers.clone(), short.times.clone()),
            (vec![0, 4], vec![0.0, 0.4])
        );
        assert!(!short.on_the_beat);
        assert!((short.duration - 0.8).abs() < 1e-12);
    }

    #[test]
    fn showinfo_says_when_each_frame_is_shown_and_how_large() {
        let stderr = "[Parsed_showinfo_1 @ 0x1] config in time_base: 1/10\n\
            [Parsed_showinfo_1 @ 0x1] n:   0 pts:      0 pts_time:0       duration: 1 fmt:yuv420p sar:1/1 s:160x90 i:P\n\
            frame=1\n\
            [Parsed_showinfo_1 @ 0x1] n:   1 pts:      7 pts_time:-0.7 duration: 1 s:160x90\n";
        assert_eq!(shown_in(stderr), (vec![0.0, -0.7], Some((160, 90))));
        assert_eq!(rate_of("30000/1001"), 30000.0 / 1001.0);
        assert_eq!(rate_of("0/0"), 30.0);
        assert_eq!(rate_of("25"), 25.0);
    }

    fn key(at_secs: f64, x: f64, pan: f64, fov: f64) -> CameraKeyframe {
        CameraKeyframe {
            at_secs,
            x,
            y: 0.0,
            z: 0.0,
            pan,
            tilt: 0.0,
            roll: 0.0,
            fov,
        }
    }

    #[test]
    fn a_pose_carried_part_of_the_way_and_the_rest_arrives() {
        let from = Pose::turned(10.0, -35.0, 4.0, [0.2, -0.1, 1.0]);
        let to = Pose::turned(-20.0, 50.0, 170.0, [-0.4, 0.3, 2.0]);
        let part = from.toward(&to, 0.37);
        let rest = part.toward(&to, 1.0 - 1e-12);
        for r in 0..3 {
            assert!((rest.t[r] - to.t[r]).abs() < 1e-9);
            for c in 0..3 {
                assert!((rest.r[r][c] - to.r[r][c]).abs() < 1e-9);
            }
        }
        // And the way is one way: half of it twice is the whole of it.
        let half = from.toward(&to, 0.5);
        let (w, v) = from.inverse().then(&half).log();
        let whole = from.then(&Pose::exp(w.map(|x| x * 2.0), v.map(|x| x * 2.0)));
        for r in 0..3 {
            assert!((whole.t[r] - to.t[r]).abs() < 1e-9);
        }
        let turns = Pose::turned(12.0, -40.0, 75.0, [0.0; 3]).turns();
        for (got, asked) in turns.iter().zip([12.0, -40.0, 75.0]) {
            assert!((got - asked).abs() < 1e-9, "{turns:?}");
        }
    }

    #[test]
    fn a_time_is_given_the_camera_of_the_shot_it_is_in() {
        let shot = |index: usize, start: f64, end: f64, keys: Vec<CameraKeyframe>| {
            serde_json::json!({
                "index": index, "clip_id": format!("cam{index}"), "start_secs": start,
                "end_secs": end, "regime": "pure_rotation", "fov_deg": 50.0, "keyframes": keys,
                "tracked_points": 0, "inlier_points": 0, "mean_reproj_px": 0.0,
                "gric_homography": 0.0, "gric_essential": 0.0,
            })
        };
        let track: CameraTrackResult = serde_json::from_value(serde_json::json!({
            "regime": "pure_rotation", "fov_deg": 50.0, "keyframes": [],
            "tracked_points": 0, "inlier_points": 0, "mean_reproj_px": 0.0,
            "gric_homography": 0.0, "gric_essential": 0.0, "elapsed_ms": 0, "script": "",
            "shots": [
                shot(0, 0.0, 1.0, vec![key(0.0, 0.0, 0.0, 50.0), key(1.0, 0.0, 20.0, 60.0)]),
                shot(1, 1.5, 2.5, vec![key(1.5, 0.3, -10.0, 50.0), key(2.5, 0.5, -10.0, 50.0)]),
            ],
        }))
        .unwrap();
        let got = sample_track(&track, &[0.0, 0.5, 1.2, 1.4, 2.0, 9.0], 16.0 / 9.0);
        assert_eq!(
            got.iter().map(|k| k.t).collect::<Vec<_>>(),
            [0.0, 0.5, 1.2, 1.4, 2.0, 9.0]
        );
        assert_eq!((got[0].pan, got[0].fov), (0.0, 50.0));
        // Half of the way through a pan, with the lens half of the way too.
        assert!((got[1].pan - 10.0).abs() < 1e-9 && (got[1].fov - 55.0).abs() < 1e-12);
        // Between the shots: the nearer one's nearest key.
        assert_eq!(got[2].pan, 20.0);
        assert_eq!((got[3].pan, got[3].x), (-10.0, 0.3));
        assert!((got[4].x - 0.4).abs() < 1e-9 && (got[4].pan + 10.0).abs() < 1e-9);
        assert_eq!(got[5].x, 0.5);
    }
}
