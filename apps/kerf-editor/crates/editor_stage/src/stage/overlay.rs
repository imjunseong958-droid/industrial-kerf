//! What the picture's overlays are drawn from: where a clip's picture lands on
//! the canvas, its masks' outlines, and the curve of its motion path. Where it
//! lands is the compositor's own answer: a clip's numbers are read here, from
//! the snapshot's timeline as the bridge sends it, and placed by the sums the
//! compositor draws by (kerf-geom's `place`), on the curve it follows
//! (kerf-model's `MotionPath`). Pure functions of that timeline, so that they
//! can be held to the compositor's own numbers.

use editor_state::model::{
    Clip, EditKey, EditParam, Interp, Timeline, TimelineShow, TrackKind, ViewParam,
};
use kerf_bridge::event::{Finding, ViewMask};
use kerf_geom::place::{lifted, Camera, Geometry, Lens, Parent, Rigid, Taken};
use kerf_geom::{Affine3, Mat3, Vec2};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// A map of the plane that keeps lines straight, as the compositor has one.
pub use kerf_geom::Affine;

/// A clip's properties by name, as the timeline says them: each a value, or its
/// keyframes.
pub type Props = BTreeMap<String, ViewParam>;

/// The text `name` of a clip's `props` says, when it says one.
fn text_of<'a>(props: &'a Props, name: &str) -> Option<&'a str> {
    props
        .get(name)
        .and_then(ViewParam::value)
        .and_then(Value::as_str)
}

/// Whether `name` of a clip's `props` is on.
fn is_on(props: &Props, name: &str) -> bool {
    props
        .get(name)
        .and_then(ViewParam::value)
        .and_then(Value::as_bool)
        == Some(true)
}

/// Whether `name` of a clip's `props` is on at `clip_time` (static or keyframed).
fn bool_at(props: &Props, name: &str, clip_time: f64) -> bool {
    props
        .get(name)
        .and_then(|param| param.value_at(clip_time).as_bool())
        == Some(true)
}

/// The string `name` of a clip's `props` evaluates to at `clip_time` (static or keyframed).
fn string_at(props: &Props, name: &str, clip_time: f64) -> Option<String> {
    match props.get(name)?.value_at(clip_time) {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// A generator clip's numeric parameter at `clip_time`, falling back to its built-in catalog
/// default (matching `kerf-compose`'s `generated`), then `fallback`.
fn catalog_number(fx_name: &str, props: &Props, name: &str, clip_time: f64, fallback: f64) -> f64 {
    if let Some(value) = props.get(name).and_then(|param| param.number_at(clip_time)) {
        return value;
    }
    kerf_model::Catalog::builtin()
        .fx(fx_name)
        .and_then(|def| def.find(name))
        .and_then(|def| def.default.as_number())
        .unwrap_or(fallback)
}

type Vector = [f64; 3];

fn vec_add(a: Vector, b: Vector) -> Vector {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn vec_minus(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn vec_times(a: Vector, s: f64) -> Vector {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn vec_dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn vec_cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec_unit(a: Vector) -> Vector {
    let length = vec_dot(a, a).sqrt();
    if length > 1e-12 {
        vec_times(a, 1.0 / length)
    } else {
        a
    }
}

/// A point: across, then down.
pub type Pt = (f64, f64);

fn vec2((x, y): Pt) -> Vec2 {
    Vec2::new(x, y)
}

fn pt(at: Vec2) -> Pt {
    (at.x, at.y)
}

/// The nearest a camera sees, in frame heights: what is nearer than this
/// along its way, or behind it, is out of sight.
pub const NEAREST: f64 = Camera::NEAR;

/// What `w` is held to at least as a point is mapped: a point on or behind
/// the camera still maps somewhere.
const NEAR_CLIP: f64 = 1e-6;

/// A map of the plane as a camera may see it, in perspective (kerf-geom's
/// `Mat3`), with what of the plane is in sight: `(x, y)` goes across and
/// down over `w`. For a placement in depth `w` is how far along the camera's
/// way the point is, in frame heights; for a flat one it is 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Projective(pub Mat3);

impl From<Affine> for Projective {
    fn from(map: Affine) -> Self {
        Self(map.into())
    }
}

impl Projective {
    /// What a placement is when there is nothing to place on: no map back.
    pub const UNSEEN: Self = Self(Mat3([[0.0; 3]; 3]));

    /// This map, and then `next`.
    pub fn then(self, next: impl Into<Self>) -> Self {
        Self(next.into().0 * self.0)
    }

    /// How far along the camera's way `at` is: its `w`.
    fn depth(self, at: Pt) -> f64 {
        self.0.undivided(vec2(at))[2]
    }

    /// Where `at` goes. One on or behind the camera goes somewhere
    /// far off; [`Self::in_sight`] says which are seen.
    pub fn apply(self, at: Pt) -> Pt {
        let [across, down, w] = self.0.undivided(vec2(at));
        if w == 1.0 {
            return (across, down);
        }
        let w = w.max(NEAR_CLIP);
        (across / w, down / w)
    }

    /// Whether `(x, y)` is in front of the camera, where it can be seen.
    pub fn in_sight(self, at: Pt) -> bool {
        self.depth(at) >= NEAREST
    }

    /// The map back; none when it folds the plane onto a line, or
    /// there is nothing to place on ([`Self::UNSEEN`]).
    pub fn inverse(self) -> Option<Self> {
        let det = self.0.determinant();
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        self.0.inverse().map(Self)
    }

    /// Whether it places anything: it has a map back.
    pub fn shows(self) -> bool {
        self.inverse().is_some()
    }

    /// The point that is seen at `seen`: none past the horizon, where
    /// nothing of the plane is, and none on or behind the camera.
    pub fn point_in_sight(self, seen: Pt) -> Option<Pt> {
        let back = self.inverse()?;
        if back.depth(seen) <= NEAR_CLIP {
            return None;
        }
        let point = back.apply(seen);
        self.in_sight(point).then_some(point)
    }
}

/// The number `name` of a clip's `props` at `clip_time` seconds into
/// it: a value, or its keyframes between; `fallback` when it has none.
pub fn property_at(props: &Props, name: &str, clip_time: f64, fallback: f64) -> f64 {
    props
        .get(name)
        .and_then(|param| param.number_at(clip_time))
        .unwrap_or(fallback)
}

/// The least of a picture a crop is taken to leave, as a share of it. The
/// compositor draws no program with a clip cropped away entirely, and what
/// is drawn over that clip's picture still has to be somewhere.
const LEAST_KEPT: f64 = 1e-6;

/// A clip's geometry at `clip_time` seconds into it, as its `props` say it
/// (kerf-geom's `Geometry`): a number it does not say is the one it rests at.
fn geometry_at(props: &Props, clip_time: f64) -> Geometry {
    let mut geometry = Geometry::of(Geometry::NAMES.map(|name| {
        let unsaid = match name {
            "scale" | "scale_x" | "scale_y" => 1.0,
            _ => 0.0,
        };
        property_at(props, name, clip_time, unsaid)
    }));
    let [l, r, t, b] = geometry.crop;
    geometry.crop = [
        l,
        r.min(1.0 - l - LEAST_KEPT),
        t,
        b.min(1.0 - t - LEAST_KEPT),
    ];
    geometry
}

/// The same with the clip's motion path added in: the path adds to
/// where it would be, and `orient` to how it is turned.
fn moved_geometry_at(props: &Props, canvas: Pt, clip_time: f64) -> Geometry {
    let geometry = geometry_at(props, clip_time);
    let Some(points) = text_of(props, "path").and_then(parse_path) else {
        return geometry;
    };
    let on =
        MotionPath::new(points, aspect(canvas)).at(property_at(props, "along", clip_time, 0.0));
    geometry.along(
        Vec2::new(on.x, on.y),
        is_on(props, "orient").then_some(on.heading),
    )
}

fn aspect((width, height): Pt) -> f64 {
    width.max(1.0) / height.max(1.0)
}

/// The canvas a timeline is drawn on, in pixels ([`TimelineShow::canvas`]).
pub fn canvas_of(timeline: &Timeline) -> Pt {
    let (width, height) = timeline.canvas();
    (f64::from(width), f64::from(height))
}

/// The clip `id` of `timeline`, and the kind of track it is on.
pub fn clip_in<'a>(timeline: &'a Timeline, id: &str) -> Option<(&'a Clip, TrackKind)> {
    timeline.clip(id).map(|(track, clip)| (clip, track.kind))
}

/// The size of the picture a clip on a `track` track draws, and whether
/// it is fitted to the canvas; none for what draws no picture.
pub fn picture_of(
    timeline: &Timeline,
    clip: &Clip,
    track: TrackKind,
    canvas: Pt,
) -> Option<(Pt, bool)> {
    let kind = clip.kind.as_str();
    if track != TrackKind::Video || kind == "caption" {
        return None;
    }
    if kind != "media" {
        // Generators fill the canvas; a nested sequence is fitted to it.
        return Some((canvas, kind == "sequence"));
    }
    let source = timeline.source(clip.source_id.as_deref()?)?;
    let (width, height) = (f64::from(source.width?), f64::from(source.height?));
    (width > 0.0 && height > 0.0).then_some(((width, height), true))
}

/// Whether a clip is placed in depth (`three_d`).
fn in_depth(clip: &Clip) -> bool {
    is_on(&clip.props, "three_d")
}

/// Whether a parent's place in depth is its children's (kerf-compose's
/// `Rig::in_depth`): a null's, and that of a clip in depth, which a mesh
/// is without saying so.
fn leads_in_depth(clip: &Clip) -> bool {
    matches!(clip.fx.as_deref(), Some("null" | "mesh")) || in_depth(clip)
}

/// A clip's own numbers in depth at `clip_time`: its `z`, in frame heights,
/// and how it is turned about x and about y, in degrees.
fn depth_at(props: &Props, clip_time: f64) -> [f64; 3] {
    ["z", "rotate_x", "rotate_y"].map(|name| property_at(props, name, clip_time, 0.0))
}

/// The world a clip in depth is placed in is the canvas's own pixels: one of
/// them to each of the canvas's, across and down.
const PER_PIXEL: Pt = (1.0, 1.0);

/// The parents of `clip` at `position` seconds into the program, the one
/// it names first, as kerf-geom works out from them how they move it. Each
/// is read here, and the walk ends at one that is not there or draws no
/// picture, and at one met before.
fn parents_at(timeline: &Timeline, clip: &Clip, canvas: Pt, position: f64) -> Vec<Parent> {
    let mut met: Vec<&str> = Vec::new();
    let mut parent = clip.parent.as_deref();
    std::iter::from_fn(|| {
        let id = parent.filter(|id| !id.is_empty() && !met.contains(id))?;
        let (rig, track) = clip_in(timeline, id)?;
        let (size, fit) = picture_of(timeline, rig, track, canvas)?;
        met.push(id);
        parent = rig.parent.as_deref();
        let clip_time = position - rig.timeline_start;
        let mut geometry = moved_geometry_at(&rig.props, canvas, clip_time);
        let mut depth = depth_at(&rig.props, clip_time);
        // A mesh that holds a rigid pose is where that pose is, between its keys and off them,
        // and it takes what moves with it there (kerf-compose's `Rig::at`).
        match mesh_pose(rig, canvas, clip_time) {
            Some((pose, true)) => {
                let (tilt, pan, roll) = pose.rot.to_euler_yxz_deg();
                let [x, y, z] = pose.trans;
                geometry.at = Vec2::new(x / canvas.0, y / canvas.1);
                geometry.anchor = Vec2::ZERO;
                geometry.rotation = roll;
                depth = [z / canvas.1, tilt, pan];
            }
            Some((_, false)) => {
                let own = |name: &str| property_at(&rig.props, name, clip_time, 0.0);
                geometry.at = Vec2::new(own("x"), own("y"));
                geometry.anchor = Vec2::ZERO;
                geometry.rotation = own("rotation");
            }
            None => {}
        }
        Some(Parent {
            geometry,
            size,
            fit,
            depth: leads_in_depth(rig).then_some(depth),
        })
    })
    .collect()
}

/// How the parents of `clip` take it at `position` seconds into the
/// program, the one it names first (kerf-geom's `Taken`): across the
/// canvas, and those of them in depth then in depth.
fn taken_by_parents(timeline: &Timeline, clip: &Clip, canvas: Pt, position: f64) -> Taken {
    Taken::by(parents_at(timeline, clip, canvas, position), canvas)
}

/// Where a picture clip is on the canvas at a moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Fractions of the clip's picture to canvas pixels: where its
    /// masks are. In depth, as the camera sees it; [`Projective::UNSEEN`]
    /// when it cannot be seen (turned edge on, behind the camera).
    pub picture: Projective,
    /// A point of its motion path to fractions of the canvas;
    /// [`Projective::UNSEEN`] for a path in depth no one map shows
    /// ([`sampled`] shows that one).
    pub path: Projective,
    pub canvas: Pt,
    /// Seconds into the clip.
    pub clip_time: f64,
}

impl Placement {
    /// Whether its masks can be drawn, chosen and dragged on the
    /// picture: its picture can be seen, not turned edge on or behind
    /// the camera (an invertible placement).
    pub fn masks_seen(&self) -> bool {
        self.picture.shows()
    }

    /// Whether its motion path `points` can be seen through its map:
    /// the map shows, and some of its curve is in front of the camera.
    /// A path no one map shows is seen by [`sampled`] instead.
    pub fn path_seen(&self, points: &[Pt]) -> bool {
        self.path.shows()
            && MotionPath::new(points.to_vec(), aspect(self.canvas))
                .samples()
                .iter()
                .any(|at| self.path.in_sight(*at))
    }
}

/// What a clip is placed with at a moment: its picture's size, whether
/// it is fitted to the canvas, the canvas, seconds into it, how its
/// parents have moved it on the canvas and how those of them in depth
/// carry it there, and where it starts.
#[derive(Clone, Debug)]
struct Scene {
    picture: Pt,
    fit: bool,
    canvas: Pt,
    clip_time: f64,
    parents: Affine,
    carried: Option<Affine3>,
    /// How its parents move it if it holds a rigid pose of its own, each in turn as one rigid
    /// thing (kerf-geom's `Rigid`). None for a clip with no parent.
    rigged: Option<Rigid>,
    start: f64,
}

impl Scene {
    /// Seconds into the program.
    fn at(&self) -> f64 {
        self.start + self.clip_time
    }
}

/// The clip `id` of `timeline` and what it is placed with at `position`
/// seconds into the program; none for a clip that draws no picture.
fn scene_of<'a>(timeline: &'a Timeline, id: &str, position: f64) -> Option<(&'a Clip, Scene)> {
    let (clip, track) = clip_in(timeline, id)?;
    let canvas = canvas_of(timeline);
    let (picture, fit) = picture_of(timeline, clip, track, canvas)?;
    let start = clip.timeline_start;
    let clip_time = (position - start).clamp(0.0, clip.duration.max(0.0));
    let taken = taken_by_parents(timeline, clip, canvas, start + clip_time);
    Some((
        clip,
        Scene {
            picture,
            fit,
            canvas,
            clip_time,
            parents: taken.moved,
            carried: taken.carried(canvas, PER_PIXEL, canvas.1),
            rigged: rigid_of(timeline, clip, canvas, start + clip_time),
            start,
        },
    ))
}

/// How the parents of `clip` move it at `position` seconds into the program if it holds a rigid
/// pose of its own, each in turn as one rigid thing (kerf-geom's `Rigid`); none for a clip with no
/// parent.
fn rigid_of(timeline: &Timeline, clip: &Clip, canvas: Pt, position: f64) -> Option<Rigid> {
    clip.parent.as_deref().filter(|id| !id.is_empty()).map(|_| {
        Rigid::by(
            parents_at(timeline, clip, canvas, position),
            canvas,
            PER_PIXEL,
            canvas.1,
        )
    })
}

/// Active 3D world-space transform, world center (`[0.5, 0.5, 0.0]` on the lifted plane, matching
/// `kerf-compose`'s `mesh::space_at`), active [`Camera`], and canvas dimensions for a `gen=mesh`
/// clip (or any clip in depth) at `position` seconds. Returns `None` outside the clip or when the
/// clip draws no picture.
pub(super) fn world_frame_of(
    timeline: &Timeline,
    clip: &Clip,
    position: f64,
) -> Option<([f64; 3], Affine3, Camera, Pt)> {
    const EPS: f64 = 1e-6;
    if position + EPS < clip.timeline_start
        || position - EPS > clip.timeline_start + clip.duration.max(0.0)
    {
        return None;
    }
    let (_, track) = clip_in(timeline, &clip.id)?;
    let canvas = canvas_of(timeline);
    let (picture, fit) = picture_of(timeline, clip, track, canvas)?;
    let start = clip.timeline_start;
    let clip_time = (position - start).clamp(0.0, clip.duration.max(0.0));
    let taken = taken_by_parents(timeline, clip, canvas, start + clip_time);
    let scene = Scene {
        picture,
        fit,
        canvas,
        clip_time,
        parents: taken.moved,
        carried: taken.carried(canvas, PER_PIXEL, canvas.1),
        rigged: rigid_of(timeline, clip, canvas, start + clip_time),
        start,
    };
    let flat = flat_placement(clip, &scene);
    let world = in_the_world(
        clip,
        &scene,
        &flat,
        scene.carried.as_ref(),
        scene.rigged.as_ref(),
    );
    let center = world.apply([0.5, 0.5, 0.0]);
    let camera = camera_at(timeline, canvas, scene.at());
    Some((center, world, camera, canvas))
}

/// Where the clip `id` of `timeline` is at `position` seconds into the
/// program, flat or in depth as the camera sees it; none for a clip
/// that draws no picture, and one of which nothing can be seen.
pub fn placement(timeline: &Timeline, id: &str, position: f64) -> Option<Placement> {
    let (clip, scene) = scene_of(timeline, id, position)?;
    let picture = picture_placement(timeline, clip, &scene);
    let path = path_placement(timeline, clip, &scene);
    if !picture.shows() && !path.shows() && sampled(timeline, id, position, None).is_none() {
        return None;
    }
    Some(Placement {
        picture,
        path,
        canvas: scene.canvas,
        clip_time: scene.clip_time,
    })
}

// ------------------------------------------------------------- depth

/// Fractions of a clip's picture to canvas pixels, flat: where its numbers
/// put it and then where its parents move it, as the compositor places it.
/// As the document says it, and not on the whole pixels the compositor
/// draws a clip that holds still on, which are under a pixel from here.
fn flat_placement(clip: &Clip, scene: &Scene) -> Affine {
    let geometry = moved_geometry_at(&clip.props, scene.canvas, scene.clip_time);
    let (own, _) = geometry.placed(scene.picture, scene.fit, false, scene.canvas);
    scene
        .parents
        .then_apply(&own)
        .then_apply(&Affine::scale(scene.picture.0, scene.picture.1))
}

/// Transform a clip-local world-space displacement vector `delta` by how `clip`'s parents carry
/// it, each in turn as one rigid thing (kerf-geom's `Rigid`), matching `kerf-compose`'s
/// `geodesic_mesh_plane`.
pub(super) fn carried_vec_of(
    timeline: &Timeline,
    clip: &Clip,
    position: f64,
    delta: [f64; 3],
) -> [f64; 3] {
    let canvas = canvas_of(timeline);
    let start = clip.timeline_start;
    let clip_time = (position - start).clamp(0.0, clip.duration.max(0.0));
    match rigid_of(timeline, clip, canvas, start + clip_time) {
        Some(rig) => vec_minus(rig.point(delta), rig.point([0.0; 3])),
        None => delta,
    }
}

/// Evaluate a shortest $SE(3)$ geodesic (or $C^1$ cubic cumulative Hermite spline when `cubic=true`
/// and at least 3 distinct keyframe times exist) over the pose channels in `names` (ordered by
/// easing-curve lookup priority at the left bracket keyframe `t0`).
fn eval_geodesic_pose(
    props: &Props,
    names: &[&str],
    clip_time: f64,
    pose_at: impl Fn(f64) -> kerf_geom::lie::Se3,
) -> Option<(kerf_geom::lie::Se3, bool)> {
    if !bool_at(props, "geodesic", clip_time) {
        return None;
    }
    let mut key_times: Vec<f64> = Vec::new();
    for name in names {
        if let Some(p) = props.get(*name) {
            for k in p.keys() {
                key_times.push(k.at);
            }
        }
    }
    key_times.sort_by(|a, b| a.total_cmp(b));
    key_times.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    if key_times.len() < 2 {
        return None;
    }
    let next_idx = key_times.partition_point(|&t| t <= clip_time);
    let (Some(left_idx), Some(&t1)) = (next_idx.checked_sub(1), key_times.get(next_idx)) else {
        return None;
    };
    let t0 = key_times[left_idx];
    let span = t1 - t0;
    if span <= 1e-9 {
        return None;
    }
    let raw_t = ((clip_time - t0) / span).clamp(0.0, 1.0);
    let mut interp = Interp::Linear;
    for name in names {
        if let Some(k) = props
            .get(*name)
            .and_then(|p| p.keys().iter().find(|k| (k.at - t0).abs() < 1e-9))
        {
            interp = k.interp;
            break;
        }
    }
    let alpha = interp.curve(raw_t);
    let cubic = bool_at(props, "cubic", clip_time);
    let pose = if cubic && key_times.len() >= 3 {
        let keys: Vec<(f64, kerf_geom::lie::Se3)> =
            key_times.iter().map(|&kt| (kt, pose_at(kt))).collect();
        let eval_t = if interp == Interp::Linear {
            clip_time
        } else {
            t0 + alpha * span
        };
        kerf_geom::lie::Se3::eval_cubic_spline(&keys, eval_t)
    } else {
        pose_at(t0).interpolate(&pose_at(t1), alpha)
    };
    Some((pose, clip_time > t0))
}

/// The rigid 6-DOF pose a `gen=mesh@1` clip holds of its own (`geodesic=true`): along shortest
/// $SE(3)$ geodesics between its keys (or a cumulative cubic Hermite spline when `cubic=true` and
/// `>= 3` keyframes), and as its numbers say anywhere else, matching `kerf-compose`'s
/// `geodesic_mesh_plane`.
pub(super) fn geodesic_mesh_pose(
    clip: &Clip,
    canvas: Pt,
    clip_time: f64,
) -> Option<kerf_geom::lie::Se3> {
    mesh_pose(clip, canvas, clip_time).map(|(pose, _)| pose)
}

/// [`geodesic_mesh_pose`], and whether `clip_time` is strictly between two of its keys: only there
/// is it other than what its numbers say (kerf-compose's `mesh_pose`).
fn mesh_pose(clip: &Clip, canvas: Pt, clip_time: f64) -> Option<(kerf_geom::lie::Se3, bool)> {
    if clip.fx.as_deref() != Some("mesh") || !bool_at(&clip.props, "geodesic", clip_time) {
        return None;
    }
    let (cw, ch) = canvas;
    let pose_at = |t_clip: f64| {
        let own = |name: &str| property_at(&clip.props, name, t_clip, 0.0);
        let rot = kerf_geom::lie::Quat::from_euler_yxz_deg(
            own("rotate_x"),
            own("rotate_y"),
            own("rotation"),
        );
        let trans = [own("x") * cw, own("y") * ch, own("z") * ch];
        kerf_geom::lie::Se3::new(rot, trans)
    };
    eval_geodesic_pose(
        &clip.props,
        &["rotate_x", "rotate_y", "rotation", "x", "y", "z"],
        clip_time,
        pose_at,
    )
    .or_else(|| Some((pose_at(clip_time), false)))
}

/// Where a clip in depth is in the world, by fractions of its picture,
/// which `flat` places on the canvas: taken into depth as the compositor
/// takes it (kerf-geom's `lifted`), held there by its own numbers about
/// its middle, and then as `carried` has its parents in depth take it.
/// For `gen=mesh@1` clips with `geodesic=true` (and optional `cubic=true`),
/// mirrors `kerf-compose`'s `geodesic_mesh_plane`.
fn in_the_world(
    clip: &Clip,
    scene: &Scene,
    flat: &Affine,
    carried: Option<&Affine3>,
    rigged: Option<&Rigid>,
) -> Affine3 {
    let canvas = scene.canvas;
    let center = (canvas.0 / 2.0, canvas.1 / 2.0);
    if let Some(pose) = geodesic_mesh_pose(clip, canvas, scene.clip_time) {
        let (base, _) = lifted(flat, (1.0, 1.0), center, [0.0; 3], None);
        let len_x = vec_dot(base.x, base.x).sqrt().max(1e-9);
        let len_y = vec_dot(base.y, base.y).sqrt().max(1e-9);
        let sx_sign = if property_at(&clip.props, "scale_x", scene.clip_time, 1.0) < 0.0 {
            -1.0
        } else {
            1.0
        };
        let sy_sign = if property_at(&clip.props, "scale_y", scene.clip_time, 1.0) < 0.0 {
            -1.0
        } else {
            1.0
        };
        let [rx, ry, _] = pose.rot.to_basis();
        let mut across = vec_times(rx, len_x * sx_sign);
        let mut down = vec_times(ry, len_y * sy_sign);
        let mut middle = pose.trans;
        if let Some(rig) = rigged {
            across = rig.side(across);
            down = rig.side(down);
            middle = rig.point(middle);
        }
        let origin = vec_minus(
            vec_minus(middle, vec_times(across, 0.5)),
            vec_times(down, 0.5),
        );
        let normal = vec_unit(vec_cross(across, down));
        return Affine3 {
            x: across,
            y: down,
            z: normal,
            t: origin,
        };
    }
    let [z, pitch, yaw] = depth_at(&clip.props, scene.clip_time);
    let numbers = [z * canvas.1, pitch, yaw];
    lifted(flat, (1.0, 1.0), center, numbers, carried).0
}

/// Find an enabled non-caption video clip by `id`, preferring one showing at `at` seconds so
/// `look_at` and `avoid` keep tracking across clip boundaries identically to `kerf-compose`.
fn find_clip_for_camera<'a>(timeline: &'a Timeline, id: &str, at: f64) -> Option<&'a Clip> {
    const SAME_MOMENT: f64 = 1e-9;
    let eligible = |clip: &&Clip| clip.enabled && clip.kind != "caption" && clip.id == id;
    let showing = |clip: &&Clip| {
        clip.timeline_start - SAME_MOMENT <= at
            && at < clip.timeline_start + clip.duration - SAME_MOMENT
    };
    timeline
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video)
        .flat_map(|track| &track.clips)
        .find(|clip| eligible(clip) && showing(clip))
        .or_else(|| {
            timeline
                .tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Video)
                .flat_map(|track| &track.clips)
                .find(eligible)
        })
}

/// Evaluate a `gen=camera@1` clip along shortest $SE(3)$ geodesics (or cumulative cubic Hermite
/// spline when `cubic=true` and `>= 3` keyframes), converting losslessly via `Se3::to_camera`
/// (avoiding YXZ Euler gimbal-lock round-trips) and applying any parent rig identically to
/// `kerf-compose`.
fn geodesic_camera(
    clip: &Clip,
    clip_time: f64,
    canvas: Pt,
    fov: f64,
    rig: Option<&kerf_geom::place::Rigged>,
) -> Option<Camera> {
    let lens_at = |t_clip: f64| -> Lens {
        let own = |name: &str| property_at(&clip.props, name, t_clip, 0.0);
        let gen_num = |name: &str| catalog_number("camera", &clip.props, name, t_clip, 0.0);
        let raw_fov = catalog_number("camera", &clip.props, "fov", t_clip, Camera::RESTING_FOV);
        let fov_at = if raw_fov > 0.0 {
            raw_fov.clamp(1.0, 170.0)
        } else {
            Camera::RESTING_FOV
        };
        Lens {
            at: [own("x"), own("y"), own("z")],
            tilt: gen_num("tilt"),
            pan: gen_num("pan"),
            roll: gen_num("roll"),
            fov: fov_at,
        }
    };
    let pose = eval_geodesic_pose(
        &clip.props,
        &["pan", "tilt", "roll", "x", "y", "z"],
        clip_time,
        |kt| kerf_geom::lie::Se3::from_lens(&lens_at(kt), canvas),
    )
    .map(|(pose, _)| pose)?;
    let (width, height) = canvas;
    let focal = height / 2.0 / (fov.clamp(1.0, 170.0).to_radians() / 2.0).tan();
    let mut cam = pose.to_camera(focal, (width / 2.0, height / 2.0), height);
    if let Some(rig) = rig {
        cam.eye = rig.point(cam.eye);
        cam.right = vec_unit(rig.way(cam.right));
        cam.down = vec_unit(rig.way(cam.down));
        cam.forward = vec_unit(rig.way(cam.forward));
    }
    Some(cam)
}

/// Apply `look_at`, Toric projective `framing` (`ecu|closeup|mcu|medium|full|wide`), `headroom`,
/// `frame_x`, and `avoid` safe-zone shifts identically to `kerf-compose`'s `Scene::of_those_showing`.
fn apply_look_at_and_framing(
    timeline: &Timeline,
    clip: &Clip,
    clip_time: f64,
    (width, height): Pt,
    at: f64,
    lens: &Lens,
    mut seen_by: Camera,
) -> Camera {
    let Some(target_id) = string_at(&clip.props, "look_at", clip_time).and_then(|id| {
        let trimmed = id.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }) else {
        return seen_by;
    };
    let Some(target_clip) = find_clip_for_camera(timeline, &target_id, at) else {
        return seen_by;
    };
    let t_clip = at - target_clip.timeline_start;
    let target_own = |name: &str| property_at(&target_clip.props, name, t_clip, 0.0);
    let local = [
        target_own("x") * width,
        target_own("y") * height,
        target_own("z") * height,
    ];
    let target_world = target_clip
        .parent
        .as_deref()
        .is_some_and(|id| !id.is_empty())
        .then(|| {
            taken_by_parents(timeline, target_clip, (width, height), at).rigged(
                (width, height),
                PER_PIXEL,
                height,
            )
        })
        .map_or(local, |rig| rig.point(local));

    let framing = string_at(&clip.props, "framing", clip_time);
    if let Some((sub_frac, desired_fill)) = framing.as_deref().and_then(|f| match f {
        "ecu" => Some((0.22_f64, 0.72_f64)),
        "closeup" => Some((0.34_f64, 0.68_f64)),
        "mcu" => Some((0.50_f64, 0.76_f64)),
        "medium" => Some((0.65_f64, 0.80_f64)),
        "full" => Some((1.00_f64, 0.80_f64)),
        "wide" => Some((1.00_f64, 0.55_f64)),
        _ => None,
    }) {
        let raw_h = if target_clip.fx.as_deref() == Some("mesh") {
            catalog_number("mesh", &target_clip.props, "height", t_clip, 1.0)
        } else {
            1.0
        };
        let sc = property_at(&target_clip.props, "scale", t_clip, 1.0).abs();
        let sc_y = property_at(&target_clip.props, "scale_y", t_clip, 1.0).abs();
        let world_h = (raw_h * sc * sc_y * height).max(1.0);
        let mut headroom =
            catalog_number("camera", &clip.props, "headroom", clip_time, 0.10).clamp(0.0, 0.45);
        let mut frame_x =
            catalog_number("camera", &clip.props, "frame_x", clip_time, 0.0).clamp(-0.45, 0.45);
        let mut bottom_safe = 0.04_f64;

        if let Some(avoid_raw) = string_at(&clip.props, "avoid", clip_time) {
            for tok in avoid_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match tok.to_ascii_lowercase().as_str() {
                    "bottom" => bottom_safe = bottom_safe.max(0.24),
                    "top" => headroom = headroom.max(0.22),
                    "left" if frame_x.abs() < 1e-4 => frame_x = 0.16,
                    "right" if frame_x.abs() < 1e-4 => frame_x = -0.16,
                    clip_id => {
                        if let Some(ov_clip) = find_clip_for_camera(timeline, clip_id, at) {
                            let ov_t = at - ov_clip.timeline_start;
                            let ov_y = property_at(&ov_clip.props, "y", ov_t, 0.0);
                            let ov_x = property_at(&ov_clip.props, "x", ov_t, 0.0);
                            let ov_h = if ov_clip.fx.as_deref() == Some("shape") {
                                catalog_number("shape", &ov_clip.props, "height", ov_t, 0.14)
                            } else if ov_clip.fx.as_deref() == Some("title") {
                                catalog_number("title", &ov_clip.props, "size", ov_t, 0.06) * 1.6
                            } else {
                                0.16
                            };
                            let cy = (0.5 + ov_y).clamp(0.0, 1.0);
                            let ov_top = (cy - ov_h * 0.5).clamp(0.0, 1.0);
                            let ov_bot = (cy + ov_h * 0.5).clamp(0.0, 1.0);
                            if cy >= 0.55 {
                                bottom_safe =
                                    bottom_safe.max((1.0 - ov_top + 0.03).clamp(0.04, 0.45));
                            } else if cy <= 0.45 {
                                headroom = headroom.max((ov_bot + 0.03).clamp(0.04, 0.45));
                            } else if frame_x.abs() < 1e-4 {
                                frame_x = if ov_x <= 0.0 { 0.20 } else { -0.20 };
                            }
                        }
                    }
                }
            }
        }

        let avail_h = (1.0 - headroom - bottom_safe).max(0.22);
        let f_fill = if sub_frac >= 0.99 || bottom_safe > 0.05 {
            desired_fill.min(avail_h)
        } else {
            desired_fill
        };
        let h_sub = sub_frac * world_h;
        let dist = (seen_by.focal * h_sub / (height.max(1.0) * f_fill)).max(height * 0.08);
        // World +Y is down: top of subject (head crown) sits at `target_world[1] - 0.5 * world_h`.
        let y_top = target_world[1] - 0.5 * world_h;
        let world_frame_h = h_sub / f_fill;
        let y_aim = y_top + (0.5 - headroom) * world_frame_h;
        let aim_center = [target_world[0], y_aim, target_world[2]];
        let dx = seen_by.eye[0] - target_world[0];
        let dz = seen_by.eye[2] - target_world[2];
        let horiz_len = (dx * dx + dz * dz).sqrt();
        let to_eye = if horiz_len > 1e-6 {
            [dx / horiz_len, 0.0, dz / horiz_len]
        } else {
            [0.0, 0.0, -1.0]
        };
        let base_forward = vec_times(to_eye, -1.0);
        let right_raw = vec_cross([0.0, 1.0, 0.0], base_forward);
        let right_len = vec_dot(right_raw, right_raw).sqrt().max(1e-9);
        let cam_right = vec_times(right_raw, 1.0 / right_len);
        let world_frame_w = world_frame_h * (width / height.max(1.0));
        let shifted_aim = vec_minus(aim_center, vec_times(cam_right, frame_x * world_frame_w));
        seen_by.eye = vec_add(shifted_aim, vec_times(to_eye, dist));
        seen_by = seen_by.aimed(shifted_aim, lens.pan, lens.tilt, lens.roll);
    } else {
        seen_by = seen_by.aimed(target_world, lens.pan, lens.tilt, lens.roll);
    }
    seen_by
}

/// `timeline`'s topmost camera showing at `at` seconds, or the resting
/// one, which sees the plane z = 0 as the flat picture: kerf-geom's
/// `Camera`, of its numbers as they are read here.
pub fn camera_at(timeline: &Timeline, canvas: Pt, at: f64) -> Camera {
    // Times come as seconds in doubles, a hair off the frames they name.
    const SAME_MOMENT: f64 = 1e-9;
    let mut shown: Option<&Clip> = None;
    for track in timeline.tracks.iter().filter(|track| track.enabled) {
        for clip in &track.clips {
            if clip.fx.as_deref() != Some("camera") || !clip.enabled {
                continue;
            }
            let (start, duration) = (clip.timeline_start, clip.duration);
            if start - SAME_MOMENT <= at && at < start + duration - SAME_MOMENT {
                shown = Some(clip);
            }
        }
    }
    let Some(clip) = shown else {
        return Camera::of(&Lens::RESTING, canvas, None);
    };
    let clip_time = at - clip.timeline_start;
    let own = |name: &str| property_at(&clip.props, name, clip_time, 0.0);
    let read =
        |name: &str, unsaid: f64| catalog_number("camera", &clip.props, name, clip_time, unsaid);
    let lens = Lens {
        at: [own("x"), own("y"), own("z")],
        tilt: read("tilt", 0.0),
        pan: read("pan", 0.0),
        roll: read("roll", 0.0),
        fov: read("fov", Camera::RESTING_FOV),
    };
    // A camera with a parent is where the parent takes it, looking as
    // the parent turns it.
    let rigged = clip
        .parent
        .as_deref()
        .is_some_and(|id| !id.is_empty())
        .then(|| taken_by_parents(timeline, clip, canvas, at).rigged(canvas, PER_PIXEL, canvas.1));
    let seen_by = geodesic_camera(clip, clip_time, canvas, lens.fov, rigged.as_ref())
        .unwrap_or_else(|| Camera::of(&lens, canvas, rigged.as_ref()));
    apply_look_at_and_framing(timeline, clip, clip_time, canvas, at, &lens, seen_by)
}

/// How `timeline`'s camera sees the plane `place` puts in the world at the
/// scene's moment, by the plane's own terms; [`Projective::UNSEEN`] for one
/// seen edge on.
fn seen(timeline: &Timeline, scene: &Scene, place: &Affine3) -> Projective {
    camera_at(timeline, scene.canvas, scene.at())
        .sees(place)
        .map_or(Projective::UNSEEN, Projective)
}

/// Fractions of `clip`'s picture to canvas pixels: flat, or in depth
/// as the camera sees it. [`Projective::UNSEEN`] when none of its corners
/// is in sight.
fn picture_placement(timeline: &Timeline, clip: &Clip, scene: &Scene) -> Projective {
    let flat = flat_placement(clip, scene);
    if !in_depth(clip) {
        return flat.into();
    }
    let place = in_the_world(
        clip,
        scene,
        &flat,
        scene.carried.as_ref(),
        scene.rigged.as_ref(),
    );
    let seen = seen(timeline, scene, &place);
    let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    if corners.iter().any(|corner| seen.in_sight(*corner)) {
        seen
    } else {
        Projective::UNSEEN
    }
}

/// A point of `clip`'s motion path to fractions of the canvas. In depth
/// the path is on the plane at the clip's `z`, where the camera sees it;
/// [`Projective::UNSEEN`] for a clip that faces along its path
/// (`orient`) from an anchor off its middle, which no one map shows.
fn path_placement(timeline: &Timeline, clip: &Clip, scene: &Scene) -> Projective {
    let (canvas, picture) = (scene.canvas, scene.picture);
    // The path says where the clip's anchor goes: from where it lands with
    // no path, as far as a point of the path says, in canvas widths and
    // heights, and then as the clip's parents move it.
    let geometry = geometry_at(&clip.props, scene.clip_time);
    let (own, _) = geometry.placed(picture, scene.fit, false, canvas);
    let from = own.apply(geometry.anchor_in(picture));
    let on_canvas = scene
        .parents
        .then_apply(&Affine::translate(from.x, from.y))
        .then_apply(&Affine::scale(canvas.0, canvas.1));
    let to_shares = Affine::scale(1.0 / canvas.0, 1.0 / canvas.1);
    if !in_depth(clip) {
        return to_shares.then_apply(&on_canvas).into();
    }
    // In depth the clip turns about its middle, and its anchor goes round
    // with it: as far from where it is on the canvas as being held in
    // depth takes it.
    let flat = flat_placement(clip, scene);
    let anchor = geometry.anchor_in((1.0, 1.0));
    let held = in_the_world(clip, scene, &flat, None, None).apply([anchor.x, anchor.y, 0.0]);
    let on = flat.apply(anchor);
    let center = (canvas.0 / 2.0, canvas.1 / 2.0);
    let moved = [
        held[0] - (on.x - center.0),
        held[1] - (on.y - center.1),
        held[2],
    ];
    // Past being moved back by its `z`, that is another way at each point
    // of a path the clip faces along.
    let [z, ..] = depth_at(&clip.props, scene.clip_time);
    let swung = [moved[0], moved[1], moved[2] - z * canvas.1];
    let off: f64 = swung.iter().map(|part| part * part).sum();
    if off > 1e-12 && is_on(&clip.props, "orient") {
        return Projective::UNSEEN;
    }
    // The canvas's plane moved by as much, and where the clip's parents in
    // depth take it, the path's plane with it.
    let plane = Affine3::IDENTITY.moved([moved[0] - center.0, moved[1] - center.1, moved[2]]);
    let plane = match &scene.carried {
        Some(carried) => carried.then_apply(&plane),
        None => plane,
    };
    Projective::from(on_canvas)
        .then(seen(timeline, scene, &plane))
        .then(to_shares)
}

/// Where a clip's anchor is in its picture, in fractions of it: what
/// its motion path takes along.
fn anchor_of(geometry: &Geometry) -> Pt {
    pt(geometry.anchor_in((1.0, 1.0)))
}

// ------------------------------------------------------- sampled paths

/// How many steps a path in depth that no one map shows is sampled in.
pub const SAMPLED_STEPS: usize = 96;

/// A path in depth that no one map shows (a clip facing along it from
/// an anchor off its middle), sampled where the clip's anchor goes, in
/// fractions of the canvas: none where that is out of sight.
#[derive(Clone, Debug, PartialEq)]
pub struct Sampled {
    /// The curve, [`SAMPLED_STEPS`] steps along it.
    pub places: Vec<Option<Pt>>,
    /// Where the clip is on it now.
    pub now: Option<Pt>,
    /// Where its anchor is at each of the path's points.
    pub handles: Vec<Option<Pt>>,
}

/// `clip` with its path's points `points` (as `path=` would say them
/// exactly) and, if given, `along`.
fn with_path(clip: &Clip, points: &[Pt], along: Option<f64>) -> Clip {
    let mut moved = clip.clone();
    let text = points
        .iter()
        .map(|(x, y)| format!("{x},{y}"))
        .collect::<Vec<_>>()
        .join(" ");
    moved.props.insert("path".into(), json!(text).into());
    if let Some(along) = along {
        moved.props.insert("along".into(), json!(along).into());
    }
    moved
}

/// Where `placement` puts the clip's `anchor`, in fractions of the canvas;
/// none when that cannot be seen.
fn share_of(placement: Projective, anchor: Pt, canvas: Pt) -> Option<Pt> {
    if !placement.shows() || !placement.in_sight(anchor) {
        return None;
    }
    let on = placement.apply(anchor);
    Some((on.0 / canvas.0.max(1.0), on.1 / canvas.1.max(1.0)))
}

/// Where the anchor of `clip`, with its path's points `points`, is when
/// at its point `index`.
fn anchor_at_point(
    timeline: &Timeline,
    clip: &Clip,
    scene: &Scene,
    points: &[Pt],
    index: usize,
) -> Option<Pt> {
    let along = MotionPath::new(points.to_vec(), aspect(scene.canvas)).along_of(index);
    let moved = with_path(clip, points, Some(along));
    let anchor = anchor_of(&geometry_at(&clip.props, scene.clip_time));
    share_of(
        picture_placement(timeline, &moved, scene),
        anchor,
        scene.canvas,
    )
}

/// The clip `id` and what it is placed with, when its path is one no
/// one map shows: in depth, facing along a path it has, from an anchor
/// off its middle.
fn sampled_scene<'a>(
    timeline: &'a Timeline,
    id: &str,
    position: f64,
) -> Option<(&'a Clip, Scene, Vec<Pt>)> {
    let (clip, scene) = scene_of(timeline, id, position)?;
    let props = &clip.props;
    let points = text_of(props, "path").and_then(parse_path)?;
    let facing = in_depth(clip) && is_on(props, "orient");
    (facing && !path_placement(timeline, clip, &scene).shows()).then_some((clip, scene, points))
}

/// The path of the clip `id` at `position` seconds into the program,
/// sampled, when it is one no one map shows; with its points as
/// `points` say in place of the document's (a point being dragged).
/// None for any other clip, and for one whose path is all out of sight.
pub fn sampled(
    timeline: &Timeline,
    id: &str,
    position: f64,
    points: Option<&[Pt]>,
) -> Option<Sampled> {
    let (clip, scene, written) = sampled_scene(timeline, id, position)?;
    let points = points.map_or(written, <[Pt]>::to_vec);
    let moved = with_path(clip, &points, None);
    let anchor = anchor_of(&geometry_at(&clip.props, scene.clip_time));
    let places: Vec<Option<Pt>> = (0..=SAMPLED_STEPS)
        .map(|step| {
            let there = with_path(clip, &points, Some(step as f64 / SAMPLED_STEPS as f64));
            share_of(
                picture_placement(timeline, &there, &scene),
                anchor,
                scene.canvas,
            )
        })
        .collect();
    if places.iter().all(Option::is_none) {
        return None;
    }
    let along = property_at(&moved.props, "along", scene.clip_time, 0.0);
    let now = places[(along.clamp(0.0, 1.0) * SAMPLED_STEPS as f64).round() as usize];
    let handles = (0..points.len())
        .map(|index| anchor_at_point(timeline, clip, &scene, &points, index))
        .collect();
    Some(Sampled {
        places,
        now,
        handles,
    })
}

/// Where point `index` of the path `points` of the clip `id` must be for
/// its anchor to be seen at `seen` (fractions of the canvas), found by
/// solving from the clip's own placement there; none when no point
/// puts it there, as past a horizon.
pub fn sampled_point_for(
    timeline: &Timeline,
    id: &str,
    position: f64,
    points: &[Pt],
    index: usize,
    seen: Pt,
) -> Option<Pt> {
    // Far closer than the document can say a point, a ten-thousandth of the frame.
    const CLOSE: f64 = 1e-7;
    // How far a point is moved to see what that does, and the most a step may take it.
    const NUDGE: f64 = 1e-4;
    const MOST_STEP: f64 = 0.5;
    const MOST_STEPS: usize = 12;
    let (clip, scene, _) = sampled_scene(timeline, id, position)?;
    if index >= points.len() {
        return None;
    }
    let mut trying = points.to_vec();
    let mut landing = |point: Pt| {
        trying[index] = point;
        anchor_at_point(timeline, clip, &scene, &trying, index)
    };
    let mut point = points[index];
    for _ in 0..MOST_STEPS {
        let on = landing(point)?;
        let across = landing((point.0 + NUDGE, point.1))?;
        let down = landing((point.0, point.1 + NUDGE))?;
        let off = (on.0 - seen.0, on.1 - seen.1);
        if off.0.hypot(off.1) < CLOSE {
            return Some(point);
        }
        let (a, b) = ((across.0 - on.0) / NUDGE, (down.0 - on.0) / NUDGE);
        let (c, d) = ((across.1 - on.1) / NUDGE, (down.1 - on.1) / NUDGE);
        let det = a * d - b * c;
        if det.abs() < 1e-12 {
            return None;
        }
        let mut by = ((d * off.0 - b * off.1) / det, (a * off.1 - c * off.0) / det);
        let length = by.0.hypot(by.1);
        if length > MOST_STEP {
            by = (by.0 * MOST_STEP / length, by.1 * MOST_STEP / length);
        }
        point = (point.0 - by.0, point.1 - by.1);
    }
    let on = landing(point)?;
    ((on.0 - seen.0).hypot(on.1 - seen.1) < CLOSE).then_some(point)
}

// ------------------------------------------------------------- masks

/// A mask's outline, in fractions of its clip's picture.
#[derive(Clone, Debug, PartialEq)]
pub enum Outline {
    /// Left, top, right, bottom.
    Rect([f64; 4]),
    /// Centre across and down, then the radius across and down.
    Ellipse([f64; 4]),
    Points {
        points: Vec<Pt>,
        closed: bool,
    },
}

/// Points an ellipse is drawn and hit with.
const ELLIPSE_STEPS: usize = 72;

/// Fractions are kept to four places, under half a pixel of a 4K
/// picture, so the document stays readable.
fn fraction(value: f64) -> f64 {
    let rounded = (value * 10000.0).round() / 10000.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

impl Outline {
    /// A mask's outline as the snapshot carries it.
    pub fn of(mask: &ViewMask) -> Option<Self> {
        let outline = &mask.outline;
        if let Some(rect) = outline.rect {
            return Some(Self::Rect(rect));
        }
        if let Some(ellipse) = outline.ellipse {
            return Some(Self::Ellipse(ellipse));
        }
        Some(Self::Points {
            points: outline
                .points
                .as_ref()?
                .iter()
                .map(|[x, y]| (*x, *y))
                .collect(),
            closed: outline.closed.unwrap_or(true),
        })
    }

    /// A rectangle's corners clockwise from its top left, an ellipse's
    /// left, right, top and bottom, or a path's points.
    pub fn handles(&self) -> Vec<Pt> {
        match self {
            Self::Rect([l, t, r, b]) => vec![(*l, *t), (*r, *t), (*r, *b), (*l, *b)],
            Self::Ellipse([x, y, rx, ry]) => {
                vec![(x - rx, *y), (x + rx, *y), (*x, y - ry), (*x, y + ry)]
            }
            Self::Points { points, .. } => points.clone(),
        }
    }

    /// With its handle `index` dragged to `to`: a rectangle keeps the
    /// opposite corner, an ellipse its centre.
    pub fn with_handle(&self, index: usize, to: Pt) -> Self {
        match self {
            Self::Rect(_) => {
                let handles = self.handles();
                let (ox, oy) = handles[(index + 2) % 4];
                Self::Rect([to.0.min(ox), to.1.min(oy), to.0.max(ox), to.1.max(oy)])
            }
            Self::Ellipse([x, y, rx, ry]) => {
                if index < 2 {
                    Self::Ellipse([*x, *y, (to.0 - x).abs(), *ry])
                } else {
                    Self::Ellipse([*x, *y, *rx, (to.1 - y).abs()])
                }
            }
            Self::Points { points, closed } => {
                let mut points = points.clone();
                if let Some(point) = points.get_mut(index) {
                    *point = to;
                }
                Self::Points {
                    points,
                    closed: *closed,
                }
            }
        }
    }

    pub fn moved_by(&self, (dx, dy): Pt) -> Self {
        match self {
            Self::Rect([l, t, r, b]) => Self::Rect([l + dx, t + dy, r + dx, b + dy]),
            Self::Ellipse([x, y, rx, ry]) => Self::Ellipse([x + dx, y + dy, *rx, *ry]),
            Self::Points { points, closed } => Self::Points {
                points: points.iter().map(|(x, y)| (x + dx, y + dy)).collect(),
                closed: *closed,
            },
        }
    }

    /// The outline as a line through points, and whether it closes.
    pub fn line(&self) -> (Vec<Pt>, bool) {
        match self {
            Self::Rect(_) => (self.handles(), true),
            Self::Ellipse([x, y, rx, ry]) => (
                (0..ELLIPSE_STEPS)
                    .map(|step| {
                        let angle = step as f64 / ELLIPSE_STEPS as f64 * std::f64::consts::TAU;
                        (x + rx * angle.cos(), y + ry * angle.sin())
                    })
                    .collect(),
                true,
            ),
            Self::Points { points, closed } => (points.clone(), *closed),
        }
    }

    /// Converts this outline to the typed protocol [`kerf_bridge::MaskOutline`], rounding fractions to four places.
    pub fn to_mask_outline(&self) -> kerf_bridge::MaskOutline {
        match self {
            Self::Rect(rect) => kerf_bridge::MaskOutline {
                rect: Some(rect.map(fraction)),
                ..Default::default()
            },
            Self::Ellipse(ellipse) => kerf_bridge::MaskOutline {
                ellipse: Some(ellipse.map(fraction)),
                ..Default::default()
            },
            Self::Points { points, closed } => kerf_bridge::MaskOutline {
                points: Some(
                    points
                        .iter()
                        .map(|(x, y)| [fraction(*x), fraction(*y)])
                        .collect(),
                ),
                closed: Some(*closed),
                ..Default::default()
            },
        }
    }

    /// What an operation carries of it, each fraction to four places.
    pub fn fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        match self {
            Self::Rect(rect) => {
                fields.insert("rect".into(), json!(rect.map(fraction)));
            }
            Self::Ellipse(ellipse) => {
                fields.insert("ellipse".into(), json!(ellipse.map(fraction)));
            }
            Self::Points { points, closed } => {
                let points: Vec<[f64; 2]> = points
                    .iter()
                    .map(|(x, y)| [fraction(*x), fraction(*y)])
                    .collect();
                fields.insert("points".into(), json!(points));
                fields.insert("closed".into(), json!(closed));
            }
        }
        fields
    }
}

/// A mask on a clip's picture, as the picture shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mask {
    pub name: String,
    pub mode: String,
    pub outline: Outline,
}

impl Mask {
    /// A path only (mode none): it cuts nothing, and is drawn dashed.
    pub fn path_only(&self) -> bool {
        self.mode == "none"
    }
}

/// A clip's masks, in the order they combine.
pub fn masks_of(clip: &Clip) -> Vec<Mask> {
    named(clip)
        .filter_map(|mask| {
            Some(Mask {
                name: mask.name.clone(),
                // One that says no mode adds.
                mode: match mask.mode.as_str() {
                    "" => "add".to_owned(),
                    mode => mode.to_owned(),
                },
                outline: Outline::of(mask)?,
            })
        })
        .collect()
}

/// A clip's masks that have a name, which is what they are set and removed by.
fn named(clip: &Clip) -> impl Iterator<Item = &ViewMask> {
    clip.masks.iter().filter(|mask| !mask.name.is_empty())
}

/// Typed [`kerf_bridge::EditOp::MaskSet`] for `clip`'s mask `name`.
pub fn mask_set_op(clip: &str, name: &str, outline: &Outline) -> kerf_bridge::EditOp {
    kerf_bridge::EditOp::MaskSet {
        clip: clip.to_owned(),
        name: name.to_owned(),
        outline: outline.to_mask_outline(),
        mode: None,
        inverted: None,
        params: std::collections::BTreeMap::new(),
    }
}

/// The edit that gives the mask `name` of `clip` the outline `outline`.
pub fn mask_set(clip: &str, name: &str, outline: &Outline) -> Value {
    serde_json::to_value(mask_set_op(clip, name, outline)).unwrap_or(Value::Null)
}

/// The names of a clip's masks, whatever their outlines.
pub fn mask_names(clip: &Clip) -> Vec<String> {
    named(clip).map(|mask| mask.name.clone()).collect()
}

/// The name a new mask takes: the first of `k1`, `k2`, … not `taken`.
pub fn new_mask_name(taken: &[String]) -> String {
    (1..)
        .map(|n| format!("k{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or_default()
}

/// Typed [`kerf_bridge::EditOp::MaskAdd`] adding mask `name` to `clip`.
pub fn mask_add_op(clip: &str, name: &str, outline: &Outline) -> kerf_bridge::EditOp {
    kerf_bridge::EditOp::MaskAdd {
        clip: clip.to_owned(),
        name: Some(name.to_owned()),
        outline: outline.to_mask_outline(),
        mode: None,
        inverted: None,
        params: std::collections::BTreeMap::new(),
        index: None,
    }
}

/// The edit that adds the mask `name` with the outline `outline` to
/// `clip`, after its others.
pub fn mask_add(clip: &str, name: &str, outline: &Outline) -> Value {
    serde_json::to_value(mask_add_op(clip, name, outline)).unwrap_or(Value::Null)
}

/// A rectangle, or the ellipse inside it, dragged out from `from` to
/// `to` (fractions of the clip's picture), corner to corner.
pub fn dragged(ellipse: bool, from: Pt, to: Pt) -> Outline {
    let (left, right) = (from.0.min(to.0), from.0.max(to.0));
    let (top, bottom) = (from.1.min(to.1), from.1.max(to.1));
    if ellipse {
        Outline::Ellipse([
            (left + right) / 2.0,
            (top + bottom) / 2.0,
            (right - left) / 2.0,
            (bottom - top) / 2.0,
        ])
    } else {
        Outline::Rect([left, top, right, bottom])
    }
}

/// Points a drag must go, across or down on the picture, to draw a
/// rectangle or an ellipse rather than be a click.
pub const DRAW_LEAST: f64 = 4.0;

/// The mask a rectangle or ellipse tool draws when its drag from `from`
/// to `to` is let go, `map` taking the clip's picture to the window.
/// None for a click (under [`DRAW_LEAST`] points both across and down),
/// and for an outline too thin to hold an area as the document keeps it.
pub fn drawn(ellipse: bool, from: Pt, to: Pt, map: impl Into<Projective>) -> Option<Outline> {
    let map = map.into();
    let (a, b) = (map.apply(from), map.apply(to));
    if (a.0 - b.0).abs() < DRAW_LEAST && (a.1 - b.1).abs() < DRAW_LEAST {
        return None;
    }
    let outline = dragged(ellipse, from, to);
    let holds = match &outline {
        Outline::Rect([l, t, r, b]) => fraction(*r) > fraction(*l) && fraction(*b) > fraction(*t),
        Outline::Ellipse([_, _, rx, ry]) => fraction(*rx) > 0.0 && fraction(*ry) > 0.0,
        Outline::Points { .. } => true,
    };
    holds.then_some(outline)
}

/// The caption-overlap box a finished check puts over the picture: where
/// (fractions of the frame: left, top, width, height) and what it measured.
#[derive(Clone, Debug, PartialEq)]
pub struct Overlap {
    pub rect: [f64; 4],
    /// "8 px"; empty when the finding measured nothing.
    pub tag: String,
}

/// A number as a person reads it: four figures at most, no trailing zeros.
fn figures(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e9 {
        return format!("{value:.0}");
    }
    let digits = (4 - 1 - value.abs().log10().floor() as i32).clamp(0, 6) as usize;
    let text = format!("{value:.digits$}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    text.to_owned()
}

/// The `text.overlap` finding of `findings` (a `check` event's, done)
/// whose frames the playhead at `playhead` is on, give or take half a
/// frame at `fps`: the first such with an area. A number that is not
/// finite is none, as JSON's `null`.
pub fn overlap_at(findings: &[Finding], playhead: f64, fps: f64) -> Option<Overlap> {
    let slack = 0.5 / fps.max(1.0);
    let finite = |number: f64| number.is_finite().then_some(number);
    findings.iter().find_map(|finding| {
        if finding.code != "text.overlap" {
            return None;
        }
        let rect = finding.rect?;
        let (x, y) = (finite(rect.x)?, finite(rect.y)?);
        let (w, h) = (finite(rect.w)?, finite(rect.h)?);
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        if let Some(at) = finding.at.and_then(finite) {
            let end = at + finding.duration.and_then(finite).unwrap_or(0.0).max(0.0);
            if playhead < at - slack || playhead > end + slack {
                return None;
            }
        }
        let tag = match finding.value.and_then(finite) {
            Some(value) => {
                let number = figures(value);
                match finding.unit.as_deref().filter(|unit| !unit.is_empty()) {
                    Some(unit) => format!("{number} {unit}"),
                    None => number,
                }
            }
            None => String::new(),
        };
        Some(Overlap {
            rect: [x, y, w, h],
            tag,
        })
    })
}

/// The distance from `at` to the line through `points`.
pub fn distance_to_line(points: &[Pt], closed: bool, at: Pt) -> f64 {
    let segment = |from: Pt, to: Pt| {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let length = dx * dx + dy * dy;
        let t = if length > 0.0 {
            (((at.0 - from.0) * dx + (at.1 - from.1) * dy) / length).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (from.0 + dx * t - at.0).hypot(from.1 + dy * t - at.1)
    };
    let mut nearest = f64::INFINITY;
    for pair in points.windows(2) {
        nearest = nearest.min(segment(pair[0], pair[1]));
    }
    if closed && points.len() > 2 {
        nearest = nearest.min(segment(points[points.len() - 1], points[0]));
    }
    if points.len() == 1 {
        nearest = (points[0].0 - at.0).hypot(points[0].1 - at.1);
    }
    nearest
}

/// Whether `at` is inside the closed line through `points`.
pub fn inside(points: &[Pt], at: Pt) -> bool {
    let mut inside = false;
    let mut last = match points.last() {
        Some(last) => *last,
        None => return false,
    };
    for &point in points {
        if (point.1 > at.1) != (last.1 > at.1)
            && at.0 < (last.0 - point.0) * (at.1 - point.1) / (last.1 - point.1) + point.0
        {
            inside = !inside;
        }
        last = point;
    }
    inside
}

// ------------------------------------------------------- motion paths

/// How many samples each span between two points of a path has.
pub const SAMPLES_PER_SPAN: usize = kerf_model::MotionPath::SAMPLES;
/// How far out a path's point can be, either way, in frames.
const PATH_LIMIT: f64 = 10.0;

/// The points of a clip's `path=`, `x,y x,y`; none when it does not
/// read as the document requires.
pub fn parse_path(text: &str) -> Option<Vec<Pt>> {
    let points = kerf_model::parse_path_points(text).ok()?;
    Some(points.into_iter().map(|[x, y]| (x, y)).collect())
}

/// `points` as `path=` writes them, each held to what it allows.
pub fn path_text(points: &[Pt]) -> String {
    let text = |value: f64| {
        let rounded = (value.clamp(-PATH_LIMIT, PATH_LIMIT) * 10000.0).round() / 10000.0;
        format!("{}", if rounded == 0.0 { 0.0 } else { rounded })
    };
    points
        .iter()
        .map(|(x, y)| format!("{},{}", text(*x), text(*y)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `path=` can say `point` as it is.
pub fn path_holds((x, y): Pt) -> bool {
    x.abs() <= PATH_LIMIT && y.abs() <= PATH_LIMIT
}

/// How near two points of a path are to be the same one: more than
/// `path=` rounds a point by.
const PATH_SAME: f64 = 0.0002;

/// The motion path of the clip `id`, if it has one.
pub fn path_of(timeline: &Timeline, id: &str) -> Option<Vec<Pt>> {
    path_in(clip_in(timeline, id)?.0)
}

/// A clip's motion path as it is written; none for a clip without one, and for one that
/// does not read.
pub fn path_in(clip: &Clip) -> Option<Vec<Pt>> {
    text_of(&clip.props, "path").and_then(parse_path)
}

/// Where the point at `index` of `before` is in `after`: the one at its
/// place, as `path=` keeps it. None when `after` has no point there, as
/// an undo can leave another point at that index.
pub fn follow_point(before: &[Pt], index: usize, after: &[Pt]) -> Option<usize> {
    let (x, y) = *before.get(index)?;
    after
        .iter()
        .position(|(across, down)| (across - x).hypot(down - y) < PATH_SAME)
}

/// Typed [`kerf_bridge::EditOp::Set`] that starts a motion path on `id`.
pub fn start_path_op(timeline: &Timeline, id: &str, position: f64) -> Option<kerf_bridge::EditOp> {
    let placement = placement(timeline, id, position)?;
    let (clip, _) = clip_in(timeline, id)?;
    let props = &clip.props;
    if text_of(props, "path").is_some_and(|path| !path.trim().is_empty()) {
        return None;
    }
    let (from, _) = placement.path.apply((0.0, 0.0));
    let toward = if from > 0.5 { -0.25 } else { 0.25 };
    let mut set = std::collections::BTreeMap::new();
    set.insert(
        "path".into(),
        EditParam::Value(json!(path_text(&[(0.0, 0.0), (toward, 0.0)]))),
    );
    if props
        .get("along")
        .is_none_or(|along| along.value().is_some_and(Value::is_null))
    {
        let last = (clip.duration_frames - 1).max(1);
        let key = |at, value| EditKey {
            at,
            value: json!(value),
            interp: Interp::Linear,
        };
        set.insert(
            "along".into(),
            EditParam::Keyed(vec![key(0, 0.0), key(last, 1.0)]),
        );
    }
    Some(kerf_bridge::EditOp::Set {
        clip: id.to_owned(),
        props: set,
        name: None,
        enabled: None,
        parent: None,
        retime: None,
        angle: None,
        caption: None,
    })
}

/// The edit that starts a motion path on the clip `id` at `position`
/// seconds into the program: from where the clip is, a quarter of the
/// canvas towards its middle, with `along` keyed from 0 to 1 over the
/// clip unless it says already how far along it is. None for a clip
/// that draws no picture, or has a path already.
pub fn start_path(timeline: &Timeline, id: &str, position: f64) -> Option<Value> {
    let op = start_path_op(timeline, id, position)?;
    serde_json::to_value(op).ok()
}

/// `points` with one more, on their curve `u` spans along.
pub fn with_point_on(points: &[Pt], aspect: f64, u: f64) -> Vec<Pt> {
    let on = MotionPath::new(points.to_vec(), aspect).curve(u);
    let span = (u.floor().max(0.0) as usize).min(points.len().saturating_sub(2));
    let mut points = points.to_vec();
    points.insert(span + 1, on);
    points
}

/// The curve through a clip's path points on a canvas `aspect` times as
/// wide as it is high, which the compositor moves the clip along
/// (kerf-model's `MotionPath`), by points as the overlays have them.
#[derive(Clone, Debug)]
pub struct MotionPath(kerf_model::MotionPath);

impl MotionPath {
    /// From two points up.
    pub fn new(points: Vec<Pt>, aspect: f64) -> Self {
        let points = points.into_iter().map(|(x, y)| [x, y]).collect();
        Self(kerf_model::MotionPath::new(points, aspect))
    }

    /// On the curve, `u` spans along.
    pub fn curve(&self, u: f64) -> Pt {
        let [x, y] = self.0.curve(u);
        (x, y)
    }

    /// How far along it is at its point `index`, as [`Self::at`] takes it.
    pub fn along_of(&self, index: usize) -> f64 {
        self.0.along_of(index)
    }

    /// Where a clip `along` of the way along is, from 0 to 1 of the
    /// distance, and the way it heads there, in degrees clockwise from
    /// the right.
    pub fn at(&self, along: f64) -> kerf_model::PathPoint {
        self.0.at(along)
    }

    /// The curve as a line, [`SAMPLES_PER_SPAN`] samples to each span.
    pub fn samples(&self) -> Vec<Pt> {
        let samples = self.0.samples();
        samples.into_iter().map(|[x, y]| (x, y)).collect()
    }
}
