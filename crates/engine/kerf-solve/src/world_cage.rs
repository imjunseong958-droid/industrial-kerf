//! What a world object's `.glb` holds in numbers: its vertices in the file's frame, where
//! its cage's joints rest, the matrices that bind its skin to them, and the keys its
//! handles move by — what `kerf world cage` does.
//!
//! A world is `y` down and `z` away; a `.glb` is `y` up and `z` towards the viewer, about
//! the object's middle. A point goes over as `[x - mid_x, -(y - mid_y), -(z - mid_z)]`, a
//! turn `R` as `C R C` with `C = diag(1, -1, -1)`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::world_frames::quaternion_of;
use kerf_media::error::{EngineError, Result};

/// A cage animation is at least this long, in seconds.
const SHORTEST_PLAY: f64 = 0.05;
/// A key no later than this is at the start.
const AT_START: f64 = 1e-6;
/// How far after the key before it a key that would not be after it is put.
const KEY_STEP: f64 = 1e-4;

/// One key of a handle: how far it is moved from rest, in the world's frame.
#[derive(Clone, Debug, Deserialize)]
pub struct HandleKey {
    /// When, in the object's own seconds.
    pub at: f64,
    /// The turn, a row after a row.
    pub r: [[f64; 3]; 3],
    /// The shift.
    pub t: [f64; 3],
}

/// The keys of one handle.
#[derive(Clone, Debug, Deserialize)]
pub struct HandleTrack {
    /// Which handle, by its place among `anchors_world`.
    pub handle: usize,
    pub keys: Vec<HandleKey>,
}

/// What `kerf world cage` reads.
#[derive(Clone, Debug, Deserialize)]
pub struct WorldCageSpec {
    /// The object's middle in the world.
    pub mid_world: [f64; 3],
    /// The vertices in the world: three little-endian 64-bit floats each. Left out when
    /// only the cage is asked for.
    #[serde(default)]
    pub positions_f64_path: Option<PathBuf>,
    /// Where each handle rests in the world.
    #[serde(default)]
    pub anchors_world: Vec<[f64; 3]>,
    /// The handles that move, in the order of their places.
    #[serde(default)]
    pub tracks: Vec<HandleTrack>,
    /// When the object's own time starts in the clip, in seconds.
    #[serde(default)]
    pub time_offset: f64,
    /// How many of the object's seconds pass in one of the clip's.
    #[serde(default = "one")]
    pub time_scale: f64,
    /// How long the clip plays, in seconds.
    #[serde(default)]
    pub duration: f64,
    /// Folder for the files this writes.
    pub out_dir: PathBuf,
}

fn one() -> f64 {
    1.0
}

/// The keys of one joint as a `.glb` animates it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CageChannel {
    pub handle: usize,
    /// Seconds from the clip's start, each after the one before.
    pub times: Vec<f64>,
    /// Where the joint is at each.
    pub translations: Vec<[f64; 3]>,
    /// How it is turned at each, as `(x, y, z, w)`.
    pub rotations: Vec<[f64; 4]>,
}

/// What `kerf world cage` answers.
#[derive(Clone, Debug, Serialize)]
pub struct WorldCageReport {
    /// The vertices in the `.glb`'s frame: three little-endian 32-bit floats each.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub positions_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vertex_count: Option<usize>,
    /// Where each joint rests in the `.glb`'s frame.
    pub anchors: Vec<[f64; 3]>,
    /// One column-major 4x4 matrix of little-endian 32-bit floats for each joint, taking a
    /// vertex to the joint's own frame at rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inverse_bind_path: Option<PathBuf>,
    pub channels: Vec<CageChannel>,
}

/// A world's point in the `.glb`'s frame about `mid`.
pub fn in_file_frame(p: [f64; 3], mid: [f64; 3]) -> [f64; 3] {
    kerf_geom::space::flip_yz([p[0] - mid[0], p[1] - mid[1], p[2] - mid[2]])
}

/// The matrix that takes a vertex to the frame of a joint resting at `anchor`: the shift
/// by `-anchor`, column-major.
pub fn inverse_bind(anchor: [f64; 3]) -> [f32; 16] {
    let mut m = [0.0f32; 16];
    m[0] = 1.0;
    m[5] = 1.0;
    m[10] = 1.0;
    m[12] = -anchor[0] as f32;
    m[13] = -anchor[1] as f32;
    m[14] = -anchor[2] as f32;
    m[15] = 1.0;
    m
}

/// The keys of a joint resting at `anchor` whose handle moves by `keys`, for a clip that
/// plays `duration` seconds and starts the object's time at `offset`, `scale` of its
/// seconds to one of the clip's.
pub fn channel_of(
    handle: usize,
    anchor: [f64; 3],
    keys: &[HandleKey],
    offset: f64,
    scale: f64,
    duration: f64,
) -> CageChannel {
    const REST: ([[f64; 3]; 3], [f64; 3]) = (
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        [0.0, 0.0, 0.0],
    );
    let end = if duration > SHORTEST_PLAY {
        duration
    } else {
        SHORTEST_PLAY
    };
    let in_clip = |at: f64| {
        let t = (at - offset) / scale;
        if t > 0.0 {
            t
        } else {
            0.0
        }
    };
    let moved = |k: &HandleKey| (k.r, k.t);
    let (times, moves): (Vec<f64>, Vec<_>) = if let [only] = keys {
        let at = in_clip(only.at);
        let held = moved(only);
        if at > AT_START {
            // From rest to the key, and held there for as long as the clip goes on.
            if at >= end {
                (vec![0.0, at], vec![REST, held])
            } else {
                (vec![0.0, at, end], vec![REST, held, held])
            }
        } else {
            (vec![0.0, end], vec![held, held])
        }
    } else {
        let mut times: Vec<f64> = keys.iter().map(|k| in_clip(k.at)).collect();
        let mut moves: Vec<_> = keys.iter().map(moved).collect();
        for i in 1..times.len() {
            if times[i] <= times[i - 1] {
                times[i] = times[i - 1] + KEY_STEP;
            }
        }
        if times.first().is_some_and(|first| *first > AT_START) {
            times.insert(0, 0.0);
            moves.insert(0, REST);
        }
        (times, moves)
    };
    CageChannel {
        handle,
        times,
        translations: moves
            .iter()
            .map(|(_, t)| [anchor[0] + t[0], anchor[1] - t[1], anchor[2] - t[2]])
            .collect(),
        rotations: moves
            .iter()
            .map(|(r, _)| {
                let q = quaternion_of(r);
                [q[0], -q[1], -q[2], q[3]]
            })
            .collect(),
    }
}

/// Run a [`WorldCageSpec`] whose paths are from `base_dir`.
pub fn run_world_cage_spec(spec: &WorldCageSpec, base_dir: &Path) -> Result<WorldCageReport> {
    let mid = spec.mid_world;
    let said = |ok: bool, what: &str| {
        if ok {
            Ok(())
        } else {
            Err(EngineError::msg(what.to_owned()))
        }
    };
    said(mid.iter().all(|v| v.is_finite()), "mid_world is not finite")?;
    said(
        spec.anchors_world.iter().flatten().all(|v| v.is_finite()),
        "an anchor is not finite",
    )?;
    if !spec.tracks.is_empty() {
        // Only moving handles are timed: a cage at rest is built whatever its clip's time is.
        said(
            spec.time_scale.is_finite() && spec.time_scale != 0.0,
            "time_scale is zero or not finite",
        )?;
        said(
            spec.time_offset.is_finite() && spec.duration.is_finite(),
            "time_offset or duration is not finite",
        )?;
    }
    said(
        spec.positions_f64_path.is_some() || !spec.anchors_world.is_empty(),
        "neither vertices nor a cage's anchors are given",
    )?;
    let mut before = None;
    for track in &spec.tracks {
        if track.handle >= spec.anchors_world.len() {
            return Err(EngineError::msg(format!(
                "a track is of handle {}, and there are {} anchors",
                track.handle,
                spec.anchors_world.len()
            )));
        }
        if before.is_some_and(|b| track.handle <= b) {
            return Err(EngineError::msg(
                "tracks are not in the order of their handles, one for each".to_owned(),
            ));
        }
        before = Some(track.handle);
        said(!track.keys.is_empty(), "a track has no keys")?;
    }

    let out_dir = base_dir.join(&spec.out_dir);
    let write = |name: &str, bytes: &[u8]| -> Result<PathBuf> {
        std::fs::create_dir_all(&out_dir)
            .map_err(|e| EngineError::msg(format!("making {}: {e}", out_dir.display())))?;
        let path = out_dir.join(name);
        std::fs::write(&path, bytes)
            .map_err(|e| EngineError::msg(format!("writing {}: {e}", path.display())))?;
        Ok(path)
    };

    let mut positions_path = None;
    let mut vertex_count = None;
    if let Some(given) = &spec.positions_f64_path {
        let path = base_dir.join(given);
        let raw = std::fs::read(&path)
            .map_err(|e| EngineError::msg(format!("reading vertices {}: {e}", path.display())))?;
        if !raw.len().is_multiple_of(24) {
            return Err(EngineError::msg(format!(
                "vertices {} are {} bytes, not 24 for each",
                path.display(),
                raw.len()
            )));
        }
        let mut out = Vec::with_capacity(raw.len() / 2);
        let (numbers, _) = raw.as_chunks::<8>();
        let (vertices, _) = numbers.as_chunks::<3>();
        for vertex in vertices {
            for v in in_file_frame(vertex.map(f64::from_le_bytes), mid) {
                out.extend_from_slice(&(v as f32).to_le_bytes());
            }
        }
        vertex_count = Some(raw.len() / 24);
        positions_path = Some(write("positions.f32", &out)?);
    }

    let anchors: Vec<[f64; 3]> = spec
        .anchors_world
        .iter()
        .map(|a| in_file_frame(*a, mid))
        .collect();
    let inverse_bind_path = if anchors.is_empty() {
        None
    } else {
        let bytes: Vec<u8> = anchors
            .iter()
            .flat_map(|a| inverse_bind(*a))
            .flat_map(f32::to_le_bytes)
            .collect();
        Some(write("inverse_bind.f32", &bytes)?)
    };
    let channels: Vec<CageChannel> = spec
        .tracks
        .iter()
        .map(|track| {
            channel_of(
                track.handle,
                anchors[track.handle],
                &track.keys,
                spec.time_offset,
                spec.time_scale,
                spec.duration,
            )
        })
        .collect();
    for c in &channels {
        // What JSON has no number for would be answered as `null`.
        let finite = c.times.iter().all(|v| v.is_finite())
            && c.translations.iter().flatten().all(|v| v.is_finite())
            && c.rotations.iter().flatten().all(|v| v.is_finite());
        if !finite {
            return Err(EngineError::msg(format!(
                "the keys of handle {} are not finite numbers in the clip's time",
                c.handle
            )));
        }
    }
    Ok(WorldCageReport {
        positions_path,
        vertex_count,
        anchors,
        inverse_bind_path,
        channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STILL: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

    fn key(at: f64, t: [f64; 3]) -> HandleKey {
        HandleKey { at, r: STILL, t }
    }

    #[test]
    fn a_joint_at_its_anchor_bound_by_its_matrix_leaves_a_vertex_where_it_was() {
        let anchor = in_file_frame([0.3, -0.2, 1.5], [0.1, 0.1, 1.0]);
        let m = inverse_bind(anchor);
        let v = [0.25f32, -0.5, 0.75];
        // Column-major: the shift is the last column; the joint then shifts by its anchor.
        for axis in 0..3 {
            let bound = v[axis] + m[12 + axis];
            assert!((bound + anchor[axis] as f32 - v[axis]).abs() < 1e-6);
        }
    }

    #[test]
    fn one_key_after_the_start_goes_from_rest_and_is_held_to_the_end() {
        let c = channel_of(
            0,
            [1.0, 2.0, 3.0],
            &[key(0.5, [0.1, 0.2, 0.3])],
            0.0,
            1.0,
            2.0,
        );
        assert_eq!(c.times, [0.0, 0.5, 2.0]);
        assert_eq!(c.translations[0], [1.0, 2.0, 3.0]);
        assert_eq!(c.translations[1], [1.1, 1.8, 2.7]);
        assert_eq!(c.translations[2], c.translations[1]);
        assert!(c.rotations.iter().all(|q| *q == [0.0, -0.0, -0.0, 1.0]));
    }

    #[test]
    fn keys_are_in_the_clips_time_each_after_the_one_before() {
        let keys = [key(1.0, [0.0; 3]), key(1.5, [0.0; 3]), key(3.0, [0.0; 3])];
        // The object's time starts two seconds in and runs twice as fast.
        let c = channel_of(0, [0.0; 3], &keys, 2.0, 2.0, 4.0);
        assert_eq!(c.times, [0.0, KEY_STEP, 0.5]);
        assert!(c.times.windows(2).all(|w| w[0] < w[1]));
    }
}
