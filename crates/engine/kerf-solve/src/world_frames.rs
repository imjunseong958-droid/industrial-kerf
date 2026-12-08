//! Where a solved camera is at given times of its video: what `kerf world track --sample-at`
//! adds to a track.

use serde::{Deserialize, Serialize};

use crate::camera_track::{CameraKeyframe, CameraTrackResult};

/// The vertical field of view at which a clip at z = 0 is its flat self, in degrees.
const RESTING_FOV_DEG: f64 = kerf_geom::place::Camera::RESTING_FOV;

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

/// Shepperd's rotation matrix to unit quaternion `(x, y, z, w)`, delegated to `kerf_geom::lie::Quat`.
pub(crate) fn quaternion_of(r: &Mat3) -> [f64; 4] {
    let q = kerf_geom::lie::Quat::from_basis(
        [r[0][0], r[1][0], r[2][0]],
        [r[0][1], r[1][1], r[2][1]],
        [r[0][2], r[1][2], r[2][2]],
    );
    [q.x, q.y, q.z, q.w]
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
