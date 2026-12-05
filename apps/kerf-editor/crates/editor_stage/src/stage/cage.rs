//! The cage of a skinned `gen=mesh` clip over the picture: a dot at each joint the clip's
//! `handles` move, which a drag takes where the pointer goes.
//!
//! The bridge says where the joints are (`mesh_handles`): each one's place in the world the
//! camera sees, posed as the document has it at one revision and one moment, and how far one
//! more of its entry's `dx`, `dy`, and `dz` takes it. Here they are put on the picture through
//! the camera the other overlays see by ([`cage_for_clip`]), a press finds the dot under it
//! ([`hit_cage`]), and a drag moves that joint in the plane through it that faces the camera,
//! to under the pointer ([`apply_cage_drag`]): what its entry must say more is solved for, a
//! joint's place being linear in its entry. Let go, the drag is one edit
//! ([`cage_edit_op_for_clip`]): the clip's `handles` with that one entry changed or added and
//! every other as it was written; keyframed, the key at the playhead changed or one put
//! there, and every other key as it was.
//!
//! Nothing is asked while the program plays, and no cage shows then: an answer is of one
//! moment, and by the time it came the picture would be of another.

use super::overlay::{self, Pt};
use super::picture::apart;
use super::shown::share_to_window;
use editor_state::model::{Clip, EditKey, EditParam, Interp, Timeline, ViewParam};
use editor_state::store::CageState;
use gpui::{Bounds, Pixels};
use kerf_bridge::event::MeshHandle;
use kerf_geom::place::Camera;
use kerf_model::handles::{self, Handle};
use serde_json::{json, Value};

/// How near the pointer must be to a cage's dot to take it, in points.
pub const CAGE_REACH: f64 = 8.0;

/// Two moments this near are one: seconds in doubles, a hair off the frames they name.
const SAME_MOMENT: f64 = 1e-9;

/// A cage the stage wants of the bridge: the clip, the document's revision, and the moment,
/// in seconds into the program.
#[derive(Clone, Debug, PartialEq)]
pub struct CageAsk {
    pub clip: String,
    pub revision: u64,
    pub at: f64,
}

/// One joint of a cage as the picture shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct CageDot {
    /// Its number among its skin's joints, which an entry may name it by, and its node's name.
    pub index: usize,
    pub name: String,
    /// Where the document has it in the world the camera sees, in canvas pixels.
    pub world: [f64; 3],
    /// How far there one more of its entry's `dx`, of its `dy`, and of its `dz` takes it.
    pub axes: [[f64; 3]; 3],
    /// What a drag has its entry say more than the document does.
    pub by: [f64; 3],
    /// Where it shows, in shares of the canvas: none out of the camera's sight.
    pub at: Option<Pt>,
}

/// A clip's cage at one moment, as the picture shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Cage {
    pub clip: String,
    /// The moment it is of, in seconds into the program.
    pub position: f64,
    pub canvas: Pt,
    pub camera: Camera,
    pub dots: Vec<CageDot>,
}

/// Whether `clip` may have a cage: a mesh of a file that is on. Whether the file has a skin
/// is the bridge's to say.
fn caged(clip: &Clip) -> bool {
    let file = clip
        .props
        .get("file")
        .and_then(ViewParam::value)
        .and_then(Value::as_str);
    clip.fx.as_deref() == Some("mesh") && clip.enabled && file.is_some_and(|file| !file.is_empty())
}

/// The cage to ask the bridge for: the chosen clip's, at the playhead, of the revision shown.
/// None where none is drawn: the picture does not show the program (`shows`,
/// [`super::shows_program`]), the program plays, or the chosen clip is no mesh of a file
/// showing at the playhead.
pub fn cage_ask(
    timeline: &Timeline,
    chosen: Option<&str>,
    position: f64,
    revision: u64,
    shows: bool,
    playing: bool,
) -> Option<CageAsk> {
    if !shows || playing || !position.is_finite() || position < 0.0 {
        return None;
    }
    let (clip, _) = overlay::clip_in(timeline, chosen?)?;
    let into = position - clip.timeline_start;
    if !caged(clip) || into < -SAME_MOMENT || into >= clip.duration - SAME_MOMENT {
        return None;
    }
    Some(CageAsk {
        clip: clip.id.clone(),
        revision,
        at: position,
    })
}

/// Whether `answer` is the answer to `ask`.
pub fn cage_answers(answer: &CageState, ask: &CageAsk) -> bool {
    answer.clip == ask.clip
        && answer.revision == Some(ask.revision)
        && (answer.at - ask.at).abs() <= SAME_MOMENT
}

/// Whether to ask the bridge for `wanted` now. Not once it is answered (`answer`, the last
/// that came), and one question at a time: while the last one sent (`asked`) is out, a newer
/// one waits for its answer, so that a playhead dragged along asks no faster than the bridge
/// answers.
pub fn cage_asks(wanted: &CageAsk, asked: Option<&CageAsk>, answer: Option<&CageState>) -> bool {
    let answered = |ask: &CageAsk| answer.is_some_and(|answer| cage_answers(answer, ask));
    !answered(wanted) && asked.is_none_or(|asked| asked != wanted && answered(asked))
}

fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl CageDot {
    /// Where it is in the world, with what a drag has its entry say more.
    fn placed(&self) -> [f64; 3] {
        let mut at = self.world;
        for (axis, more) in self.axes.iter().zip(self.by) {
            at = add(at, axis.map(|along| along * more));
        }
        at
    }
}

impl Cage {
    /// With joint `which` where `by` more of its entry's `dx`, `dy`, `dz` takes it.
    pub fn moved(&self, which: usize, by: [f64; 3]) -> Self {
        let mut cage = self.clone();
        if let Some(dot) = cage.dots.get_mut(which) {
            dot.by = by;
            dot.at = seen(&cage.camera, cage.canvas, dot.placed());
        }
        cage
    }

    /// Whether any of it can be seen, and so pressed.
    pub fn shows(&self) -> bool {
        self.dots.iter().any(|dot| dot.at.is_some())
    }
}

/// Where `camera` sees the place `at` of the world, in shares of `canvas`.
fn seen(camera: &Camera, canvas: Pt, at: [f64; 3]) -> Option<Pt> {
    let (x, y) = camera.on_screen(at)?;
    Some((x / canvas.0.max(1.0), y / canvas.1.max(1.0)))
}

/// The cage of the mesh clip `clip_id` at `position` seconds into the program, its joints
/// where `handles` (the bridge's answer for that moment) has them, as the program's camera
/// sees them then. None for a clip that is no mesh of a file, and for a file with no skin.
pub fn cage_for_clip(
    timeline: &Timeline,
    clip_id: &str,
    position: f64,
    handles: &[MeshHandle],
) -> Option<Cage> {
    let (clip, _) = overlay::clip_in(timeline, clip_id)?;
    if !caged(clip) || handles.is_empty() {
        return None;
    }
    let canvas = overlay::canvas_of(timeline);
    let camera = overlay::camera_at(timeline, canvas, position);
    // The bridge answers in frame heights; the camera sees a world of the canvas's pixels.
    let tall = canvas.1;
    let dots = handles
        .iter()
        .map(|handle| {
            let world = handle.world.map(|along| along * tall);
            CageDot {
                index: handle.index,
                name: handle.name.clone(),
                world,
                axes: handle.axes.map(|axis| axis.map(|along| along * tall)),
                by: [0.0; 3],
                at: seen(&camera, canvas, world),
            }
        })
        .collect();
    Some(Cage {
        clip: clip_id.to_owned(),
        position,
        canvas,
        camera,
        dots,
    })
}

/// The dot of `cage`, drawn over `picture`, under the pointer at `at` in the window: the
/// nearest within [`CAGE_REACH`], and of two as near the one drawn last, which is on top.
pub fn hit_cage(cage: &Cage, picture: Bounds<Pixels>, at: Pt) -> Option<usize> {
    cage.dots
        .iter()
        .enumerate()
        .filter_map(|(which, dot)| {
            let off = apart(share_to_window(picture, dot.at?), at);
            (off <= CAGE_REACH).then_some((which, off))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(which, _)| which)
}

/// What the entry of joint `which` of `cage` must say more than the document does for the
/// joint to show at `to`, a share of the canvas: its `dx`, `dy`, `dz`. The joint moves in the
/// plane through where the document has it that faces the camera, to where the ray through
/// `to` meets that plane. None where there is no such place (behind the camera), or its entry
/// cannot take it there (a mesh of no size).
pub fn apply_cage_drag(cage: &Cage, which: usize, to: Pt) -> Option<[f64; 3]> {
    let joint = cage.dots.get(which)?;
    let on_picture = (to.0 * cage.canvas.0, to.1 * cage.canvas.1);
    let (there, _) = cage
        .camera
        .meets(joint.world, cage.camera.forward, on_picture)?;
    let moved = [0, 1, 2].map(|axis| there[axis] - joint.world[axis]);
    // `moved` as so much of each way its entry takes it: Cramer's rule on the three ways.
    let [dx, dy, dz] = joint.axes;
    let all = dot(dx, cross(dy, dz));
    let size = [dx, dy, dz].map(|way| dot(way, way).sqrt());
    if all.abs() <= 1e-9 * size[0] * size[1] * size[2] || !all.is_finite() {
        return None;
    }
    let by = [
        dot(moved, cross(dy, dz)) / all,
        dot(dx, cross(moved, dz)) / all,
        dot(dx, cross(dy, moved)) / all,
    ];
    by.iter().all(|more| more.is_finite()).then_some(by)
}

/// A number as an entry is written: to a hundred-thousandth of a frame height at `scale=1`,
/// so no more than a ninetieth of a pixel off on a frame 2160 tall, and never -0.
fn written(number: f64) -> f64 {
    (number * 1e5).round() / 1e5 + 0.0
}

/// The joints of `dots` an entry's `target` names, as the renderer finds them: a number is
/// a joint's number in its skin; else the joints whose node is called that, whatever the
/// case; else those whose node's name holds it.
fn named(target: &str, dots: &[CageDot]) -> Vec<usize> {
    let those = |is: &dyn Fn(&CageDot) -> bool| -> Vec<usize> {
        (0..dots.len()).filter(|which| is(&dots[*which])).collect()
    };
    if let Ok(index) = target.parse::<usize>() {
        return those(&|dot| dot.index == index);
    }
    let needle = target.to_ascii_lowercase();
    let called = those(&|dot| dot.name.eq_ignore_ascii_case(&needle));
    if !called.is_empty() || needle.is_empty() {
        return called;
    }
    those(&|dot| dot.name.to_ascii_lowercase().contains(&needle))
}

/// What a new entry names joint `which` of `dots` by: its number, or where two skins give
/// two joints one number, its node's name when that names it alone and can stand in a key.
fn target_of(which: usize, dots: &[CageDot]) -> Option<String> {
    let dot = dots.get(which)?;
    let alone = |target: &str| named(target, dots) == [which];
    let index = dot.index.to_string();
    if alone(&index) {
        return Some(index);
    }
    let plain = !dot.name.is_empty()
        && dot.name.parse::<usize>().is_err()
        && !dot
            .name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '{' | '}' | '"' | '=' | ';' | ':'));
    (plain && alone(&dot.name)).then(|| dot.name.clone())
}

/// `text`, a clip's `handles` held still or one key of them (`key`), with joint `which` of
/// `dots` saying `by` more of `dx`, `dy`, `dz`. The first entry that names that joint and no
/// other says so, its turn as it was; with none, a new entry is added at the end. Every other
/// entry is left as it was written, byte for byte, one that does not read among them. None
/// where nothing changes, or nothing can name the joint alone.
///
/// The entries are read and written by kerf-model's `handles`. Only where one entry ends and
/// the next begins is found here (a space or `;`), so that the others can be left untouched.
fn moved_text(
    text: &str,
    dots: &[CageDot],
    which: usize,
    by: [f64; 3],
    key: bool,
) -> Option<String> {
    let apart = |c: char| c.is_whitespace() || c == ';';
    let mut from = 0;
    for entry in text.split(apart) {
        let start = from;
        // Every separator is one character of its own length.
        from += entry.len()
            + text[start + entry.len()..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        let read = handles::read(entry);
        let [handle] = &read[..] else {
            continue;
        };
        if named(&handle.target, dots) != [which] {
            continue;
        }
        let moved = Handle {
            by: [0, 1, 2].map(|axis| written(handle.by[axis] + by[axis])),
            ..handle.clone()
        };
        if moved.by == handle.by {
            return None;
        }
        let end = start + entry.len();
        return Some(format!(
            "{}{}{}",
            &text[..start],
            handles::print(&[moved]),
            &text[end..]
        ));
    }
    let added = Handle {
        target: target_of(which, dots)?,
        by: by.map(written),
        turn: None,
    };
    if added.by == [0.0; 3] {
        return None;
    }
    let before = text.trim_end_matches(apart);
    let between = match (before.is_empty(), key) {
        (true, _) => "",
        (false, true) => ";",
        (false, false) => " ",
    };
    Some(format!("{before}{between}{}", handles::print(&[added])))
}

/// The one edit a finished drag of joint `which` of `cage` is, on `clip` (the cage's clip as
/// the program has it): its `handles` with that joint's entry saying `by` more
/// ([`apply_cage_drag`]). Held still, the text with that entry changed or added and every
/// other as it was. Keyframed, the key at `clip_frame` (the cage's moment, in frames from the
/// clip's first) changed the same way, or with none there a new key of what the handles come
/// to at `clip_time` seconds into the clip with that entry changed, curved as the key before
/// it is; every other key as it was. None when nothing changes.
pub fn cage_edit_op_for_clip(
    clip: &Clip,
    clip_frame: i64,
    clip_time: f64,
    cage: &Cage,
    which: usize,
    by: [f64; 3],
) -> Option<kerf_bridge::EditOp> {
    let param = clip.props.get("handles");
    let existing = param.map(ViewParam::keys).unwrap_or(&[]);
    let said = if existing.is_empty() {
        let text = param
            .and_then(ViewParam::value)
            .and_then(Value::as_str)
            .unwrap_or("");
        EditParam::Value(json!(moved_text(text, &cage.dots, which, by, false)?))
    } else {
        let frame = clip_frame.max(0);
        let mut keys: Vec<EditKey> = existing
            .iter()
            .map(|key| EditKey {
                at: key.frame,
                value: key.value.clone(),
                interp: key.interp,
            })
            .collect();
        keys.sort_by_key(|key| key.at);
        let moved = |text: &Value| {
            let text = text.as_str().unwrap_or("");
            moved_text(text, &cage.dots, which, by, true).map(|text| json!(text))
        };
        if let Some(key) = keys.iter_mut().find(|key| key.at == frame) {
            key.value = moved(&key.value)?;
        } else {
            let now = param.map_or(Value::Null, |param| param.value_at(clip_time));
            let after = keys.partition_point(|key| key.at < frame);
            let interp = after
                .checked_sub(1)
                .and_then(|before| keys.get(before))
                .map_or(Interp::Linear, |key| key.interp);
            keys.insert(
                after,
                EditKey {
                    at: frame,
                    value: moved(&now)?,
                    interp,
                },
            );
        }
        EditParam::Keyed(keys)
    };
    Some(kerf_bridge::EditOp::Set {
        clip: clip.id.clone(),
        props: std::collections::BTreeMap::from([("handles".into(), said)]),
        name: None,
        enabled: None,
        parent: None,
        retime: None,
        angle: None,
        caption: None,
    })
}
