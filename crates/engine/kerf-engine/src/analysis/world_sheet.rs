//! The Matrix Sheet of a 4D World (`kerf.world.sheet.v1`): where its camera, its lights and its
//! objects are at the world's first moment, in a few kilobytes an agent reads before it edits.
//! `kerf world sheet` prints it and an agent's `look` with `world` returns it, both from here.
//!
//! A world is the clips of the first sequence of its `project.kerf` and the `.glb` files they
//! name. The document says what shows: the camera's keys, the lights, each object's place,
//! material and physics. A `.glb` says, in the `extras` of its JSON, what the document cannot:
//! an object's file its kind, the track it was solved on and its cage's handles
//! (`kerf.world.object.v1`), and the anchor that the disabled clip `world_meta` names the
//! camera's keys before its delta, the light probe, and what else a world keeps that no clip
//! holds (`kerf.world.v2`). Only the header and the JSON chunk of a `.glb` are read: its
//! geometry may be tens of megabytes, and none of it is in the sheet.
//!
//! The numbers are those `World.matrix_sheet()` of `sdk/python/kerf/world.py` gives for the same
//! world, rounded as Python rounds them. Places are in frame heights, x right, y down and z
//! away; a document's `x` is in frame widths, so a light's and an object's is multiplied by the
//! frame's aspect, and a camera's is not. An object is where its showing parents carry it, as
//! the compositor carries it: a parent that does not show carries nothing.
//!
//! A folder saved before the document held the world has a `world.json` manifest instead. Its
//! sheet is read from that, as it always was, wherever the document has no camera, light, mesh
//! or 3D title, and wherever the document beside it is one that SDK of before wrote from the
//! manifest: it names no anchor and no object file of a world, and holds less than the
//! manifest does (no hidden object, no kind, no solved track). `World.load` reads the same of
//! the two, and a `World.save()` leaves a document that is read from then on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

use kerf_geom::lie::{Quat, Se3};
use kerf_geom::place::Lens;
use kerf_model::{Catalog, Clip, Content, Domain, Param, Project, Sequence, Time};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::{EngineError, Result};

/// The schema a world's matrix sheet names itself by.
pub const SCHEMA: &str = "kerf.world.sheet.v1";
/// The document of a world's folder.
const DOCUMENT: &str = "project.kerf";
/// The manifest a world was saved as before its document held it.
const LEGACY_MANIFEST: &str = "world.json";
/// The clip that names the world's anchor file, which is no object of the world.
const ANCHOR_CLIP: &str = "world_meta";

/// Whether a clip id is the anchor's: `world_meta`, or `world_meta_<n>`, which the SDK takes
/// where a document has deleted that id (an undone proposal's clip) and never gives it again.
fn is_anchor(id: &str) -> bool {
    id == ANCHOR_CLIP
        || id
            .strip_prefix(ANCHOR_CLIP)
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
}
/// The schema of the anchor's `asset.extras.kerf`, and of an object file's.
pub const ANCHOR_SCHEMA: &str = "kerf.world.v2";
/// The schema of an object file's `asset.extras.kerf`.
pub const OBJECT_SCHEMA: &str = "kerf.world.object.v1";

/// A camera's numbers, as its clip and the anchor's keys name them.
const LENS: [&str; 7] = ["x", "y", "z", "pan", "tilt", "roll", "fov"];
/// The numbers that place an object.
const POSE: [&str; 6] = ["x", "y", "z", "rotate_x", "rotate_y", "rotation"];

/// How far an object may be from its base track, and how far turned from it (as the entries
/// of the turn's matrix differ from no turn's), and still be on it. The document writes five
/// decimals, a parent's among them, which puts an unedited object up to a few 1e-5 from the
/// track its file holds to six.
const SAME_PLACE: f64 = 1e-4;
const SAME_TURN: f64 = 1e-5;
/// How near to nothing a handle's move is nothing, as Python's `SE3.is_identity` has it.
const NO_MOVE: f64 = 1e-7;

type Vector = [f64; 3];
/// A camera key: its time in seconds, and its numbers in the order of [`LENS`].
type LensKey = (f64, [f64; 7]);
/// A track of poses, each with its time in seconds, in order.
type Track = Vec<(f64, Se3)>;

/// The sheet of the world `path` names: a world's folder, its `.kerf` document, or the
/// `world.json` manifest of a world saved before its document held it.
pub fn sheet_at(path: &Path) -> Result<Value> {
    let (folder, document) = if path.is_dir() {
        let document = path.join(DOCUMENT);
        (path, document.is_file().then_some(document))
    } else if path.is_file()
        && path
            .extension()
            .is_some_and(|extension| extension == "kerf")
    {
        let folder = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        (folder, Some(path.to_path_buf()))
    } else if path.is_file() {
        return manifest_sheet(path);
    } else {
        return Err(EngineError::msg(format!(
            "no 4D world at {}: it is not a world's folder, a `.kerf` document, or a legacy `{LEGACY_MANIFEST}`",
            path.display()
        )));
    };
    let project = match &document {
        Some(document) => Some(crate::render::still::load_project_document(document)?.0),
        None => None,
    };
    sheet_in(project.as_ref(), folder)?.ok_or_else(|| {
        EngineError::msg(format!(
            "no 4D world in {}: looked for a `{DOCUMENT}` with a camera, light, mesh or 3D title clip, then for a legacy `{LEGACY_MANIFEST}`",
            folder.display()
        ))
    })
}

/// The sheet of the world in `folder`, whose document is `project`. None where the folder
/// holds no world: neither a camera, light, mesh or 3D title in the document's first
/// sequence, nor a legacy `world.json`.
pub fn sheet_of(project: &Project, folder: &Path) -> Result<Option<Value>> {
    sheet_in(Some(project), folder)
}

/// The one place that says which of a folder's two forms is its world: the document where it
/// has world clips, and only otherwise the manifest of before. Beside a manifest, a document
/// is the world only where it is saved as worlds are now (see [`World::is_saved_as_now`]).
fn sheet_in(project: Option<&Project>, folder: &Path) -> Result<Option<Value>> {
    let manifest = Some(folder.join(LEGACY_MANIFEST)).filter(|manifest| manifest.is_file());
    let world = project
        .and_then(|project| project.sequences.first())
        .filter(|sequence| clips_of(sequence).any(|(clip, _)| is_world_clip(clip)))
        .map(|sequence| World::of(sequence, folder))
        .filter(|world| manifest.is_none() || world.is_saved_as_now());
    match (world, manifest) {
        (Some(world), _) => world.sheet().map(Some),
        (None, Some(manifest)) => manifest_sheet(&manifest).map(Some),
        (None, None) => Ok(None),
    }
}

/// Every clip of `sequence` in the document's order, with whether it shows: enabled, on an
/// enabled track.
fn clips_of(sequence: &Sequence) -> impl Iterator<Item = (&Clip, bool)> {
    sequence.tracks.iter().flat_map(|track| {
        track
            .clips
            .iter()
            .map(move |clip| (clip, track.enabled && clip.enabled))
    })
}

fn generator(clip: &Clip) -> Option<&str> {
    match &clip.content {
        Content::Generator { fx, .. } => Some(fx.as_str()),
        _ => None,
    }
}

/// Whether a clip is a thing of the world: a mesh, or a title in depth.
fn is_object(clip: &Clip) -> bool {
    match generator(clip) {
        Some("mesh") => true,
        Some("title") => clip.in_depth(),
        _ => false,
    }
}

fn is_world_clip(clip: &Clip) -> bool {
    matches!(generator(clip), Some("camera" | "light")) || is_object(clip)
}

/// What a clip sets for `name`: its generator's parameter, or its own property.
fn param<'a>(clip: &'a Clip, name: &str) -> Option<&'a Param> {
    match &clip.content {
        Content::Generator { params, .. } => params.get(name).or_else(|| clip.props.get(name)),
        _ => clip.props.get(name),
    }
}

/// What a clip says for `name` at its own time `time`, by the model's own keyframes, or the
/// catalog's default where it sets none.
fn said(clip: &Clip, name: &str, time: Time) -> Option<kerf_model::Value> {
    if let Some(param) = param(clip, name) {
        return Some(param.value_at(time));
    }
    let catalog = Catalog::builtin();
    generator(clip)
        .and_then(|fx| catalog.fx(fx))
        .and_then(|fx| fx.find(name))
        .or_else(|| catalog.prop(Domain::Video, name))
        .map(|def| def.default.clone())
}

fn number(clip: &Clip, name: &str, time: Time) -> f64 {
    said(clip, name, time)
        .and_then(|value| value.as_number())
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

fn words(clip: &Clip, name: &str, time: Time) -> String {
    match said(clip, name, time) {
        Some(kerf_model::Value::Text(words) | kerf_model::Value::Enum(words)) => words,
        Some(kerf_model::Value::Color(color)) => color.to_string(),
        Some(kerf_model::Value::Bool(flag)) => flag.to_string(),
        Some(kerf_model::Value::Number(number)) => number.to_string(),
        None => String::new(),
    }
}

/// The clip's own times at which any of `names` has a keyframe, in order.
fn key_times(clip: &Clip, names: &[&str]) -> Vec<Time> {
    let mut times: Vec<Time> = names
        .iter()
        .filter_map(|name| match param(clip, name) {
            Some(Param::Animated(keys)) => Some(keys),
            _ => None,
        })
        .flatten()
        .map(|key| key.at)
        .collect();
    times.sort_unstable();
    times.dedup();
    times
}

/// A sequence read as a world.
struct World<'a> {
    sequence: &'a Sequence,
    /// Where the files its clips name are named from.
    folder: &'a Path,
    /// How many frame heights a frame width is.
    aspect: f64,
    /// Every clip by its id, with whether it shows.
    clips: HashMap<&'a str, (&'a Clip, bool)>,
}

impl<'a> World<'a> {
    fn of(sequence: &'a Sequence, folder: &'a Path) -> Self {
        Self {
            sequence,
            folder,
            aspect: f64::from(sequence.width) / f64::from(sequence.height.max(1)),
            clips: clips_of(sequence)
                .map(|(clip, shows)| (clip.id.as_str(), (clip, shows)))
                .collect(),
        }
    }

    /// Whether the document holds the world as `World.save()` writes one now: it names the
    /// anchor, or a mesh of it names a file that says it is a world's object. The document
    /// that an SDK of before wrote beside its `world.json` does neither. A file that cannot be
    /// read says nothing here, as `World.load` has it.
    fn is_saved_as_now(&self) -> bool {
        let is_mesh = |clip: &Clip| generator(clip) == Some("mesh");
        self.anchor_clip().is_some_and(is_mesh)
            || clips_of(self.sequence).any(|(clip, _)| {
                is_mesh(clip)
                    && self
                        .file_of(clip)
                        .and_then(|file| read_glb(&file).ok().flatten())
                        .is_some_and(|gltf| gltf.kerf(OBJECT_SCHEMA).is_some())
            })
    }

    fn sheet(&self) -> Result<Value> {
        let anchor = self.anchor()?;
        let mut objects = Vec::new();
        let mut lights = Vec::new();
        for (clip, shows) in clips_of(self.sequence) {
            if is_anchor(clip.id.as_str()) {
                continue;
            }
            if is_object(clip) {
                objects.push(self.object(clip, shows, &anchor)?);
            } else if generator(clip) == Some("light") && shows {
                // A light that does not show is not one of the world's, as `World.load` has it.
                lights.push((self.light(clip), self.light_in_full(clip)));
            }
        }
        let in_full: Vec<&Value> = lights.iter().map(|(_, in_full)| in_full).collect();
        let lights = if anchor.lit_it_itself(&in_full) {
            Vec::new()
        } else {
            lights.into_iter().map(|(light, _)| light).collect()
        };
        let mut sheet = Map::new();
        sheet.insert("schema".into(), json!(SCHEMA));
        sheet.insert(
            "size".into(),
            json!([self.sequence.width, self.sequence.height]),
        );
        sheet.insert("fps".into(), json!(rounded(self.sequence.rate.fps(), 3)));
        sheet.insert(
            "duration_s".into(),
            json!(rounded(self.duration(&anchor), 3)),
        );
        sheet.insert("camera".into(), self.camera(&anchor));
        sheet.insert("objects".into(), Value::Array(objects));
        sheet.insert("lights".into(), Value::Array(lights));
        if let Some(probe) = anchor.probe() {
            sheet.insert("sh_probe".into(), probe);
        }
        if anchor.missing {
            sheet.insert("anchor_missing".into(), json!(true));
        }
        Ok(Value::Object(sheet))
    }

    /// The file a mesh clip names, from the world's folder where it names it from there.
    fn file_of(&self, clip: &Clip) -> Option<PathBuf> {
        let Content::Generator { params, .. } = &clip.content else {
            return None;
        };
        match params.get("file") {
            Some(Param::Static(kerf_model::Value::Text(file))) if !file.trim().is_empty() => {
                Some(self.folder.join(file))
            }
            _ => None,
        }
    }

    /// The clip that names the anchor file.
    fn anchor_clip(&self) -> Option<&Clip> {
        clips_of(self.sequence)
            .map(|(clip, _)| clip)
            .find(|clip| is_anchor(clip.id.as_str()))
    }

    fn anchor(&self) -> Result<Anchor> {
        let Some(file) = self.anchor_clip().and_then(|clip| self.file_of(clip)) else {
            return Ok(Anchor::default());
        };
        Ok(match read_glb(&file)? {
            Some(gltf) => Anchor {
                says: gltf.kerf(ANCHOR_SCHEMA).cloned().unwrap_or_default(),
                missing: false,
            },
            None => Anchor {
                says: Map::new(),
                missing: true,
            },
        })
    }

    /// How long the world is: what the anchor says where a clip's length cannot, and
    /// otherwise its clips' length less the frame they are padded by to show their last moment.
    fn duration(&self, anchor: &Anchor) -> f64 {
        let told = anchor.says.get("duration_s").and_then(Value::as_f64);
        if let Some(told) = told.filter(|told| told.is_finite() && *told > 0.0) {
            return told;
        }
        let rate = self.sequence.rate;
        let end = clips_of(self.sequence)
            .filter(|(clip, _)| is_world_clip(clip))
            .map(|(clip, _)| clip.end())
            .max()
            .unwrap_or(Time::ZERO);
        (rate.frames_round(end) - 1).max(1) as f64 / rate.fps()
    }

    /// The world's camera: the clip `cam`, or the first camera, or one at rest.
    fn camera(&self, anchor: &Anchor) -> Value {
        let is_camera = |clip: &&Clip| generator(clip) == Some("camera");
        let clip = self
            .clips
            .get("cam")
            .map(|(clip, _)| *clip)
            .filter(is_camera)
            .or_else(|| {
                clips_of(self.sequence)
                    .map(|(clip, _)| clip)
                    .find(is_camera)
            });
        let lens_at = |clip: &Clip, time: Time| LENS.map(|name| number(clip, name, time));
        let resting = {
            let Lens {
                at,
                tilt,
                pan,
                roll,
                fov,
            } = Lens::RESTING;
            [at[0], at[1], at[2], pan, tilt, roll, fov]
        };
        let (keys, first): (Vec<LensKey>, [f64; 7]) = match clip {
            None => (vec![(0.0, resting)], resting),
            Some(clip) => {
                let first = lens_at(clip, clip.time_at(Time::ZERO));
                let times = key_times(clip, &LENS);
                let keys = if times.is_empty() {
                    vec![(0.0, first)]
                } else {
                    times
                        .into_iter()
                        .map(|time| (clip.sequence_time(time).seconds(), lens_at(clip, time)))
                        .collect()
                };
                (keys, first)
            }
        };
        // A delta is applied where the anchor keeps the keys from before it and the document's
        // are no longer those.
        let delta_applied = anchor
            .says
            .get("camera_base_keys")
            .and_then(Value::as_array)
            .is_some_and(|base| {
                let base: Vec<LensKey> = base.iter().map(lens_key_of).collect();
                !same_keys(&base, &keys)
            });
        let [x, y, z, pan, tilt, roll, fov] = first;
        json!({
            "keys": keys.len(),
            "delta_applied": delta_applied,
            "t0": {
                "x": rounded(x, 3),
                "y": rounded(y, 3),
                "z": rounded(z, 3),
                "pan": rounded(pan, 2),
                "tilt": rounded(tilt, 2),
                "roll": rounded(roll, 2),
                "fov": rounded(fov, 2),
            },
        })
    }

    fn light(&self, clip: &Clip) -> Value {
        let time = clip.time_at(Time::ZERO);
        let kind = words(clip, "kind", time);
        let at = [
            number(clip, "x", time) * self.aspect,
            number(clip, "y", time),
            number(clip, "z", time),
        ];
        let mut light = Map::new();
        light.insert("id".into(), json!(clip.id.as_str()));
        light.insert("pos".into(), places(at));
        light.insert("color".into(), json!(words(clip, "color", time)));
        light.insert(
            "intensity".into(),
            json!(rounded(number(clip, "intensity", time), 3)),
        );
        light.insert(
            "shadow".into(),
            json!(rounded(number(clip, "shadow", time), 2)),
        );
        if kind == "sh" && is_sh9(&words(clip, "sh_coeffs", time)) {
            light.insert("sh_order".into(), json!(2));
        }
        light.insert("kind".into(), Value::String(kind));
        Value::Object(light)
    }

    /// Everything a light clip says, as the anchor says it of a light the SDK wrote on its own
    /// (`auto_lights_said`): what the sheet leaves out or rounds is here as it is.
    fn light_in_full(&self, clip: &Clip) -> Value {
        let time = clip.time_at(Time::ZERO);
        let coeffs = words(clip, "sh_coeffs", time);
        let sh: Option<Vec<f64>> = is_sh9(&coeffs).then(|| {
            coeffs
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter_map(|number| number.parse().ok())
                .collect()
        });
        let image = words(clip, "image", time);
        json!({
            "id": clip.id.as_str(),
            "kind": words(clip, "kind", time),
            "pos": [
                number(clip, "x", time) * self.aspect,
                number(clip, "y", time),
                number(clip, "z", time),
            ],
            "color": words(clip, "color", time),
            "intensity": number(clip, "intensity", time),
            "shadow": number(clip, "shadow", time),
            "size": param(clip, "size").map(|_| number(clip, "size", time)),
            "image": (!image.is_empty()).then_some(image),
            "sh_coeffs": sh,
        })
    }

    /// Where a clip's own numbers put it at sequence time `at`: in the world, or in its
    /// parent where one carries it.
    fn own_pose(&self, clip: &Clip, at: Time) -> Se3 {
        let time = clip.time_at(at);
        let [x, y, z, rotate_x, rotate_y, rotation] = POSE.map(|name| number(clip, name, time));
        Se3::new(
            Quat::from_euler_yxz_deg(rotate_x, rotate_y, rotation),
            [x * self.aspect, y, z],
        )
    }

    /// Where a clip is in the world at sequence time `at`, each parent that shows having
    /// carried it, as the compositor has them carry it: the first that does not show ends them.
    fn pose(&self, clip: &Clip, at: Time) -> Se3 {
        let mut pose = self.own_pose(clip, at);
        let mut parent = clip.parent.as_ref();
        // A ring of parents, which a checked document has none of, ends here.
        for _ in 0..self.clips.len() {
            let Some((carrier, true)) = parent.and_then(|id| self.clips.get(id.as_str())) else {
                break;
            };
            pose = self.own_pose(carrier, at).compose(&pose);
            parent = carrier.parent.as_ref();
        }
        pose
    }

    fn object(&self, clip: &Clip, shows: bool, anchor: &Anchor) -> Result<Value> {
        let title = generator(clip) == Some("title");
        let (file, missing) = match self.file_of(clip).filter(|_| !title) {
            None => (None, false),
            // A `.gltf` is all JSON, with no extras of Kerf's, which only writes `.glb`.
            Some(path) if has_extension(&path, "gltf") => (None, !path.is_file()),
            Some(path) => {
                let read = read_glb(&path)?;
                let missing = read.is_none();
                (read.as_ref().map(ObjectFile::of), missing)
            }
        };
        let file = file.unwrap_or_default();
        let record = anchor.object(clip.id.as_str());
        let time = clip.time_at(Time::ZERO);
        let pose = self.pose(clip, Time::ZERO);
        let (rotate_x, rotate_y, rotation) = pose.rot.to_euler_yxz_deg();
        let height = if title {
            number(clip, "size", time)
        } else {
            match (param(clip, "height"), file.tall) {
                (None, Some(tall)) => tall,
                _ => number(clip, "height", time),
            }
        };
        let kind = match &file.kind {
            _ if title => "title_3d",
            Some(kind) => kind.as_str(),
            None => "python_3d",
        };
        let unlit = title || words(clip, "unlit", time) == "true";

        let mut object = Map::new();
        object.insert("id".into(), json!(clip.id.as_str()));
        object.insert("kind".into(), json!(kind));
        object.insert("visible".into(), json!(shows));
        object.insert("origin".into(), places(pose.trans));
        object.insert(
            "rot_deg".into(),
            json!([
                rounded(rotate_x, 2),
                rounded(rotate_y, 2),
                rounded(rotation, 2)
            ]),
        );
        object.insert("height".into(), json!(rounded(height, 3)));
        object.insert(
            "material".into(),
            json!(if unlit {
                "unlit_footage"
            } else {
                "relightable_pbr"
            }),
        );
        object.insert("physics".into(), json!(words(clip, "physics", time)));
        // The track it is held to: its own file's, or the anchor's for a file Kerf did not write.
        let base = if file.base.is_empty() {
            track_of(record.and_then(|record| record.get("base_track")))
        } else {
            file.base
        };
        let retime = record
            .and_then(|record| record.get("retime"))
            .and_then(numbers::<2>)
            .unwrap_or([1.0, 0.0]);
        if let Some(delta) = self.edit(clip, &base, retime) {
            object.insert("se3_delta".into(), places(delta));
        }
        // A parent that does not show is not named by the clip, which is then where it is in
        // the world; the anchor keeps its name.
        let parent = clip.parent.as_ref().map(|id| id.as_str()).or_else(|| {
            record
                .and_then(|record| record.get("parent_id"))
                .and_then(Value::as_str)
                .filter(|parent| !parent.is_empty())
        });
        if let Some(parent) = parent {
            object.insert("parent".into(), json!(parent));
        }
        if !file.handles.is_empty() {
            let mut moved = file.moved;
            moved.extend(handles_moved(&words(clip, "handles", time), &file.handles));
            let handles: Vec<Value> = file
                .handles
                .iter()
                .map(|handle| {
                    let mut entry = Map::new();
                    entry.insert("i".into(), json!(handle.index));
                    entry.insert("name".into(), json!(handle.name));
                    entry.insert("at".into(), places(handle.at));
                    if moved.contains(&handle.index) {
                        entry.insert("edited".into(), json!(true));
                    }
                    Value::Object(entry)
                })
                .collect();
            object.insert("handles".into(), Value::Array(handles));
        }
        if missing {
            object.insert("missing".into(), json!(true));
        }
        Ok(Value::Object(object))
    }

    /// How far an object is from where its `base` track has it, at the first of its keys
    /// where it is not on it. None where it is on its track at each of them, or has no track.
    /// A track is read at the object's own time, which `retime` gives from the world's as a
    /// scale and an offset.
    fn edit(&self, clip: &Clip, base: &Track, [scale, offset]: [f64; 2]) -> Option<Vector> {
        let mut times = key_times(clip, &POSE);
        if times.is_empty() {
            times.push(clip.time_at(Time::ZERO));
        }
        times.into_iter().find_map(|time| {
            let at = clip.sequence_time(time);
            let on_track = track_at(base, at.seconds() * scale + offset)?;
            let pose = self.pose(clip, at);
            // About the object's own middle, as an edit turns it: the turn, and the move apart.
            let turned = pose.rot * on_track.rot.inverse();
            let moved = minus(pose.trans, on_track.trans);
            (!is_nothing(turned, moved, SAME_PLACE, SAME_TURN)).then_some(moved)
        })
    }
}

/// Whether a light as its clip says it now is the light the anchor says was written: numbers
/// to within `near`, which is what a document's text keeps of one (`World.load` compares the
/// same way), and the light probe's coefficients to the six places they are written with.
fn says_the_same(now: &Value, was: &Value, near: f64) -> bool {
    match (now, was) {
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => (a - b).abs() <= near,
            _ => false,
        },
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| says_the_same(a, b, near))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, a)| {
                    let near = if key == "sh_coeffs" { 2e-6 } else { near };
                    b.get(key).is_some_and(|b| says_the_same(a, b, near))
                })
        }
        _ => now == was,
    }
}

/// What the world's anchor file says in its `asset.extras.kerf`.
#[derive(Default)]
struct Anchor {
    says: Map<String, Value>,
    /// The clip names a file that is not there.
    missing: bool,
}

impl Anchor {
    /// What it keeps of the object `id`: only what a clip and the object's own file do not say.
    fn object(&self, id: &str) -> Option<&Value> {
        self.says.get("objects")?.get(id)
    }

    /// Whether `lights`, the document's, are the ones `World.to_project` wrote on its own for a
    /// world that has an object to light and no light: those are not the world's. The anchor
    /// names them and says each in full as it was written, so a light the document has changed
    /// since is the world's again, as `World.load` has it.
    fn lit_it_itself(&self, lights: &[&Value]) -> bool {
        let list = |name: &str| self.says.get(name).and_then(Value::as_array);
        let Some(ids) = list("auto_lights").filter(|ids| !ids.is_empty()) else {
            return false;
        };
        let named = lights.len() == ids.len()
            && lights
                .iter()
                .zip(ids)
                .all(|(light, id)| light.get("id") == Some(id));
        named
            && match list("auto_lights_said") {
                Some(said) => {
                    said.len() == lights.len()
                        && lights
                            .iter()
                            .zip(said)
                            .all(|(now, was)| says_the_same(now, was, 5e-5))
                }
                None => true,
            }
    }

    /// The light probe, as the sheet says it.
    fn probe(&self) -> Option<Value> {
        let probe = self
            .says
            .get("sh_probe")?
            .as_object()
            .filter(|probe| !probe.is_empty())?;
        let list = |name: &str, default: Vector| -> Value {
            let told: Option<Vec<f64>> = probe
                .get(name)
                .and_then(Value::as_array)
                .and_then(|list| list.iter().map(Value::as_f64).collect());
            told.unwrap_or_else(|| default.to_vec())
                .into_iter()
                .map(|number| json!(rounded(number, 3)))
                .collect()
        };
        let intensity = probe
            .get("key_intensity")
            .and_then(Value::as_f64)
            .unwrap_or(1.0);
        Some(json!({
            "ambient_rgb": list("ambient_rgb", [0.4, 0.4, 0.4]),
            "key_shine_dir": list("key_shine_dir", [0.0, 0.7, 0.7]),
            "key_intensity": rounded(intensity, 3),
        }))
    }
}

/// What an object's `.glb` says of it beside its geometry.
#[derive(Default)]
struct ObjectFile {
    kind: Option<String>,
    /// How tall it is in the world.
    tall: Option<f64>,
    /// The track it was solved on, before any edit.
    base: Track,
    handles: Vec<Handle>,
    /// The handles its own animation moves, by index.
    moved: BTreeSet<u64>,
}

/// A handle of an object's cage, as its joint's node says it.
struct Handle {
    index: u64,
    name: String,
    at: Vector,
}

impl ObjectFile {
    fn of(gltf: &Gltf) -> Self {
        let says = gltf.kerf(OBJECT_SCHEMA);
        let get = |name: &str| says.and_then(|says| says.get(name));
        let mut handles: Vec<Handle> = gltf
            .nodes
            .iter()
            .filter_map(|node| node.extras.as_ref()?.get("kerf")?.get("handle"))
            .filter_map(|handle| {
                Some(Handle {
                    index: handle.get("index")?.as_u64()?,
                    name: handle.get("name")?.as_str()?.to_owned(),
                    at: handle
                        .get("anchor_world")
                        .and_then(numbers::<3>)
                        .unwrap_or_default(),
                })
            })
            .collect();
        handles.sort_by_key(|handle| handle.index);
        let moved = get("handle_tracks")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, track)| {
                track_of(Some(track))
                    .iter()
                    .any(|(_, by)| !is_nothing(by.rot, by.trans, NO_MOVE, NO_MOVE))
            })
            .filter_map(|(index, _)| index.parse().ok())
            .collect();
        Self {
            kind: get("kind").and_then(Value::as_str).map(str::to_owned),
            tall: get("tall_world")
                .and_then(Value::as_f64)
                .filter(|tall| tall.is_finite()),
            base: track_of(get("base_track")),
            handles,
            moved,
        }
    }
}

/// The handles a clip's `handles` moves, by index: those it names by number or by name
/// (as [`kerf_model::handles::read`] reads them, which is how the compositor does) whose moves
/// do not come to nothing.
fn handles_moved(text: &str, handles: &[Handle]) -> BTreeSet<u64> {
    let mut moves: BTreeMap<u64, Se3> = BTreeMap::new();
    for said in kerf_model::handles::read(text) {
        let target = said.target.trim().to_lowercase();
        let by = said.by;
        let turn = said.turn.map_or(Quat::IDENTITY, |[rx, ry, rz]| {
            Quat::from_euler_yxz_deg(rx, ry, rz)
        });
        let named = |fits: &dyn Fn(&str) -> bool| -> Vec<u64> {
            handles
                .iter()
                .filter(|handle| fits(&handle.name.to_lowercase()))
                .map(|handle| handle.index)
                .collect()
        };
        let targets = if !target.is_empty() && target.bytes().all(|b| b.is_ascii_digit()) {
            target.parse().map(|index| vec![index]).unwrap_or_default()
        } else if target.is_empty() {
            Vec::new()
        } else {
            let exact = named(&|name| name == target);
            if exact.is_empty() {
                named(&|name| name.contains(&target))
            } else {
                exact
            }
        };
        for index in targets {
            let so_far = moves.entry(index).or_insert(Se3::IDENTITY);
            *so_far = Se3::new(
                (turn * so_far.rot).normalized(),
                [
                    so_far.trans[0] + by[0],
                    so_far.trans[1] + by[1],
                    so_far.trans[2] + by[2],
                ],
            );
        }
    }
    moves
        .into_iter()
        .filter(|(_, by)| !is_nothing(by.rot, by.trans, NO_MOVE, NO_MOVE))
        .map(|(index, _)| index)
        .collect()
}

/// Whether a turn and a move are none: the move within `place` each way, and the turn's
/// matrix within `turn` of no turn's, entry by entry.
fn is_nothing(turned: Quat, moved: Vector, place: f64, turn: f64) -> bool {
    let basis = turned.to_basis();
    moved.iter().all(|by| by.abs() <= place)
        && (0..3).all(|column| {
            (0..3).all(|row| {
                let none = if row == column { 1.0 } else { 0.0 };
                (basis[column][row] - none).abs() <= turn
            })
        })
}

fn minus(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|has| has.eq_ignore_ascii_case(extension))
}

/// Whether a light's `sh_coeffs` is the 27 numbers of an order-2 probe.
fn is_sh9(text: &str) -> bool {
    let numbers: Vec<&str> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|number| !number.is_empty())
        .collect();
    numbers.len() == 27
        && numbers
            .iter()
            .all(|number| number.parse::<f64>().is_ok_and(f64::is_finite))
}

/// The first `N` numbers of a JSON list.
fn numbers<const N: usize>(value: &Value) -> Option<[f64; N]> {
    let list = value.as_array().filter(|list| list.len() >= N)?;
    let mut numbers = [0.0; N];
    for (number, value) in numbers.iter_mut().zip(list) {
        *number = value.as_f64().filter(|number| number.is_finite())?;
    }
    Some(numbers)
}

/// A pose as `SE3.to_dict()` writes one: its move `t`, and its turn as the quaternion `q`
/// (x, y, z, w) or else as `euler_deg`.
fn pose_of(value: &Value) -> Option<Se3> {
    let said = value.as_object()?;
    let rot = if let Some([x, y, z, w]) = said.get("q").and_then(numbers::<4>) {
        Quat::new(w, x, y, z).normalized()
    } else if let Some([x, y, z]) = said.get("euler_deg").and_then(numbers::<3>) {
        Quat::from_euler_yxz_deg(x, y, z)
    } else {
        Quat::IDENTITY
    };
    let trans = said.get("t").and_then(numbers::<3>).unwrap_or_default();
    Some(Se3::new(rot, trans))
}

/// A track as a file writes one: `[[seconds, pose], …]`, in order.
fn track_of(value: Option<&Value>) -> Track {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|key| {
            let [at, pose] = key.as_array()?.as_slice() else {
                return None;
            };
            Some((at.as_f64().filter(|at| at.is_finite())?, pose_of(pose)?))
        })
        .collect()
}

/// Where a track is at `seconds`: held before its first key and after its last, and between
/// two along the shortest way from one to the other, as Python's `World` reads its tracks.
fn track_at(track: &Track, seconds: f64) -> Option<Se3> {
    let (first, last) = (track.first()?, track.last()?);
    if seconds <= first.0 {
        return Some(first.1);
    }
    if seconds >= last.0 {
        return Some(last.1);
    }
    let between = track
        .windows(2)
        .find(|pair| pair[0].0 <= seconds && seconds <= pair[1].0)
        .map(|pair| {
            let along = (seconds - pair[0].0) / (pair[1].0 - pair[0].0).max(1e-9);
            pair[0].1.interpolate(&pair[1].1, along)
        });
    Some(between.unwrap_or(last.1))
}

/// A camera key as `CameraKey.to_dict()` writes one.
fn lens_key_of(value: &Value) -> LensKey {
    let number =
        |name: &str, default: f64| value.get(name).and_then(Value::as_f64).unwrap_or(default);
    let lens = LENS.map(|name| {
        number(
            name,
            if name == "fov" {
                Lens::RESTING.fov
            } else {
                0.0
            },
        )
    });
    (number("t", 0.0), lens)
}

/// Whether two cameras' keys are the same to what a document's five decimals keep: Python's
/// own test of a camera against its base, with an angle a whole turn on being the same angle,
/// since a document's angles run on past a half turn and a key's do not.
fn same_keys(a: &[LensKey], b: &[LensKey]) -> bool {
    let apart = |a: f64, b: f64| ((a - b + 180.0).rem_euclid(360.0) - 180.0).abs();
    a.len() == b.len()
        && a.iter().zip(b).all(|((at_a, a), (at_b, b))| {
            (at_a - at_b).abs() < 1e-4
                && (0..3).all(|place| (a[place] - b[place]).abs() < 1e-5)
                && (3..6).all(|angle| apart(a[angle], b[angle]) < 1e-4)
                && (a[6] - b[6]).abs() < 1e-4
        })
}

/// `value` to `places` decimals as Python's `round` gives it, which is the nearest decimal
/// to the number as it is held, an exact half going to the even digit; and never `-0`.
fn rounded(value: f64, places: usize) -> f64 {
    let rounded: f64 = format!("{value:.places$}").parse().unwrap_or(0.0);
    if rounded == 0.0 || !rounded.is_finite() {
        0.0
    } else {
        rounded
    }
}

/// A place, each of its numbers to three decimals.
fn places(at: Vector) -> Value {
    json!(at.map(|number| rounded(number, 3)))
}

/// What of a `.glb`'s JSON is read: the `extras` of its `asset` and of its nodes.
#[derive(Deserialize)]
struct Gltf {
    #[serde(default)]
    asset: Option<Extended>,
    #[serde(default)]
    nodes: Vec<Extended>,
}

/// A thing of a glTF file that may carry `extras`, which are any JSON its writer likes.
#[derive(Deserialize)]
struct Extended {
    #[serde(default)]
    extras: Option<Value>,
}

impl Gltf {
    /// Its `asset.extras.kerf`, where that is of `schema`.
    fn kerf(&self, schema: &str) -> Option<&Map<String, Value>> {
        self.asset
            .as_ref()?
            .extras
            .as_ref()?
            .get("kerf")?
            .as_object()
            .filter(|says| says.get("schema").and_then(Value::as_str) == Some(schema))
    }
}

/// The JSON of the `.glb` at `path`, of which only the header and the JSON chunk are read.
/// None where there is no such file; a file that is not a `.glb` is refused by name.
fn read_glb(path: &Path) -> Result<Option<Gltf>> {
    let unread = |why: String| EngineError::msg(format!("reading {}: {why}", path.display()));
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unread(error.to_string())),
    };
    let length = file
        .metadata()
        .map_err(|error| unread(error.to_string()))?
        .len();
    let json = json_chunk(&mut file, length).map_err(unread)?;
    serde_json::from_slice(&json)
        .map(Some)
        .map_err(|error| unread(format!("its JSON chunk is not glTF: {error}")))
}

/// The JSON chunk of a binary glTF of `length` bytes, which a `.glb` starts with: 12 bytes of
/// header (`glTF`, version 2, the file's length), then the chunk's own length and kind, then
/// the chunk. Nothing past it is read.
fn json_chunk(file: &mut impl Read, length: u64) -> std::result::Result<Vec<u8>, String> {
    const HEADER: usize = 20;
    const JSON: u32 = 0x4E4F_534A;
    if length < HEADER as u64 {
        return Err(format!(
            "its {length} bytes are too few for a `.glb`'s header and JSON chunk"
        ));
    }
    let mut header = [0u8; HEADER];
    file.read_exact(&mut header)
        .map_err(|error| format!("its header: {error}"))?;
    let word = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    if &header[..4] != b"glTF" {
        return Err("it is not a `.glb`: it does not start with `glTF`".to_owned());
    }
    let (version, total, chunk, kind) = (word(4), u64::from(word(8)), word(12), word(16));
    if version != 2 {
        return Err(format!("it is glTF version {version}, and only 2 is read"));
    }
    if total > length {
        return Err(format!(
            "it is cut short: its header says {total} bytes and it has {length}"
        ));
    }
    if kind != JSON {
        return Err("its first chunk is not JSON".to_owned());
    }
    if HEADER as u64 + u64::from(chunk) > total {
        return Err(format!(
            "its JSON chunk of {chunk} bytes runs past its end at {total}"
        ));
    }
    let mut json = vec![0u8; chunk as usize];
    file.read_exact(&mut json)
        .map_err(|error| format!("its JSON chunk: {error}"))?;
    Ok(json)
}

/// The sheet of a legacy `world.json` manifest at `path`.
fn manifest_sheet(path: &Path) -> Result<Value> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| EngineError::msg(format!("reading {}: {error}", path.display())))?;
    let manifest: Value = serde_json::from_str(&raw)
        .map_err(|error| EngineError::msg(format!("parsing {}: {error}", path.display())))?;
    Ok(build_compact_world_sheet(&manifest))
}

/// A legacy manifest's numbers, rounded as its sheet always rounded them: a half away from
/// nothing, where [`rounded`] has it as Python does.
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn compact_vec3(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_array) {
        Some(arr) if arr.len() >= 3 => json!([
            round3(arr[0].as_f64().unwrap_or(0.0)),
            round3(arr[1].as_f64().unwrap_or(0.0)),
            round3(arr[2].as_f64().unwrap_or(0.0)),
        ]),
        _ => json!([0.0, 0.0, 0.0]),
    }
}

/// The sheet of a legacy `world.json` manifest: the one it holds where it holds one
/// (`matrix_sheet`), and otherwise one made of what it says.
fn build_compact_world_sheet(doc: &Value) -> Value {
    if let Some(sheet) = doc.get("matrix_sheet").filter(|v| v.is_object()) {
        return sheet.clone();
    }
    let objects: Vec<Value> = doc
        .get("objects")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|o| {
                    let handles: Vec<Value> = o
                        .get("handles")
                        .and_then(Value::as_array)
                        .map(|hs| {
                            hs.iter()
                                .map(|h| {
                                    json!({
                                        "i": h.get("index").and_then(Value::as_u64).unwrap_or(0),
                                        "name": h.get("name").and_then(Value::as_str).unwrap_or(""),
                                        "at": compact_vec3(h.get("anchor_world")),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({
                        "id": o.get("id").and_then(Value::as_str).unwrap_or(""),
                        "kind": o.get("kind").and_then(Value::as_str).unwrap_or("mesh"),
                        "origin": compact_vec3(o.get("mid_world")),
                        "height": round3(o.get("tall_world").and_then(Value::as_f64).unwrap_or(1.0)),
                        "material": o.get("material_mode").and_then(Value::as_str).unwrap_or("unlit_footage"),
                        "physics": o.get("physics").and_then(Value::as_str).unwrap_or("none"),
                        "handles": handles,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let lights: Vec<Value> = doc
        .get("lights")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|l| {
                    json!({
                        "id": l.get("id").and_then(Value::as_str).unwrap_or(""),
                        "kind": l.get("kind").and_then(Value::as_str).unwrap_or("point"),
                        "color": l.get("color").and_then(Value::as_str).unwrap_or("#ffffff"),
                        "intensity": round3(l.get("intensity").and_then(Value::as_f64).unwrap_or(1.0)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "schema": SCHEMA,
        "size": doc.get("size").cloned().unwrap_or_else(|| json!([1280, 720])),
        "fps": doc.get("fps").cloned().unwrap_or_else(|| json!(30.0)),
        "duration_s": doc.get("duration_s").cloned().unwrap_or_else(|| json!(2.0)),
        "camera": {
            "keys": doc.get("camera").and_then(|c| c.get("keys")).and_then(Value::as_array).map_or(0, Vec::len),
            "delta_applied": doc.get("camera").and_then(|c| c.get("delta_applied")).and_then(Value::as_bool).unwrap_or(false),
        },
        "objects": objects,
        "lights": lights,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `.glb` of `json` and then `binary` bytes of geometry.
    fn glb(json: &[u8], binary: usize) -> Vec<u8> {
        let total = 20 + json.len() + 8 + binary;
        let mut bytes = Vec::with_capacity(total);
        bytes.extend_from_slice(b"glTF");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&(total as u32).to_le_bytes());
        bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"JSON");
        bytes.extend_from_slice(json);
        bytes.extend_from_slice(&(binary as u32).to_le_bytes());
        bytes.extend_from_slice(b"BIN\0");
        bytes.resize(total, 0xAB);
        bytes
    }

    /// A file that counts what is read of it.
    struct Counted<'a> {
        bytes: &'a [u8],
        read: usize,
    }

    impl Read for Counted<'_> {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            let read = self.bytes.read(into)?;
            self.read += read;
            Ok(read)
        }
    }

    #[test]
    fn a_glb_gives_its_json_and_none_of_its_geometry_is_read() {
        let json = br#"{"asset":{"version":"2.0"}}"#;
        let bytes = glb(json, 4096);
        let mut file = Counted {
            bytes: &bytes,
            read: 0,
        };
        let chunk = json_chunk(&mut file, bytes.len() as u64).unwrap();
        assert_eq!(chunk, json);
        assert_eq!(file.read, 20 + json.len(), "read past the JSON chunk");
    }

    #[test]
    fn what_is_not_a_whole_glb_is_refused_and_says_why() {
        let json = br#"{"asset":{"version":"2.0"}}"#;
        let whole = glb(json, 16);
        let with = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = whole.clone();
            change(&mut bytes);
            bytes
        };
        let cases: [(&str, Vec<u8>, &str); 6] = [
            ("shorter than a header", whole[..19].to_vec(), "too few"),
            (
                "another file's first bytes",
                with(&|bytes| bytes[..4].copy_from_slice(b"PK\x03\x04")),
                "does not start with `glTF`",
            ),
            (
                "version 1",
                with(&|bytes| bytes[4..8].copy_from_slice(&1u32.to_le_bytes())),
                "version 1",
            ),
            (
                "cut off in its geometry",
                with(&|bytes| bytes.truncate(bytes.len() - 8)),
                "cut short",
            ),
            (
                "geometry first",
                with(&|bytes| bytes[16..20].copy_from_slice(b"BIN\0")),
                "not JSON",
            ),
            (
                "a JSON chunk longer than the file",
                with(&|bytes| bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes())),
                "runs past its end",
            ),
        ];
        for (what, bytes, why) in cases {
            let refused = json_chunk(&mut bytes.as_slice(), bytes.len() as u64)
                .expect_err(&format!("{what} was read as a `.glb`"));
            assert!(refused.contains(why), "{what}: {refused}");
        }
    }

    /// Whatever bytes a file holds, its JSON chunk is read whole or it is refused by its
    /// header alone: none make the reader panic, read past the chunk the header marks, or read
    /// into a chunk the file does not hold. Held to every length a `.glb` can be cut to and
    /// every value of every byte of its header.
    #[test]
    fn any_bytes_give_the_chunk_their_header_marks_or_are_refused_by_the_header() {
        let whole = &glb(br#"{"asset":{"version":"2.0"}}"#, 16);
        let cut = (0..=whole.len()).map(|length| whole[..length].to_vec());
        let changed = (0..20usize).flat_map(|at| {
            (0..=u8::MAX).map(move |byte| {
                let mut bytes = whole.clone();
                bytes[at] = byte;
                bytes
            })
        });
        let mut read_whole = 0;
        for bytes in cut.chain(changed) {
            let mut file = Counted {
                bytes: &bytes,
                read: 0,
            };
            match json_chunk(&mut file, bytes.len() as u64) {
                Ok(chunk) => {
                    let marked =
                        u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
                    assert_eq!(chunk, bytes[20..20 + marked]);
                    assert_eq!(file.read, 20 + marked, "read past the JSON chunk");
                    read_whole += 1;
                }
                Err(why) => assert!(
                    file.read <= 20,
                    "refused only after {} bytes were read: {why}",
                    file.read
                ),
            }
        }
        assert!(read_whole > 0, "no file was read at all");
    }
}
