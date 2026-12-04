//! VLM Procedural 3D, Smooth-CSG SDF, and Parametric Articulated Rig compiler to glTF 2.0 (`.glb`).
//!
//! Bridges the expressivity gap between a VLM's symbolic scene understanding and Kerf's GPU
//! multi-pass 3D rasterizer (`Pass::Clay`, `Pass::Depth`, `Pass::Normals`, `Pass::Ids`,
//! `Pass::Motion`, `Pass::Picture`). Instead of being limited to six fixed proxy solids, a VLM can
//! author compact declarative 3D scenes—arbitrary polygonal extrusions, lathes, lofts, non-flat
//! heightfields/stairs, smooth-CSG signed distance fields (extracted via watertight Marching
//! Tetrahedra with analytical gradient normals), raw indexed meshes, and full 17-joint skinned
//! articulated humanoid rigs with per-joint poses and keyframed animations—plus declarative
//! gauge-invariant contact constraints (`on`, `against`) that eliminate manual Euclidean guesswork.
//!
//! All coordinates in `SynthSceneSpec` follow standard right-handed glTF 2.0 Y-up convention
//! (`+X` right, `+Y` up, `+Z` front/toward viewer), so emitted `.glb` files work natively in
//! Kerf's `gen=mesh@1 file="..."` loader as well as Blender and Three.js.

use std::collections::{BTreeMap, HashMap};
use std::f64::consts::{PI, TAU};
use std::path::Path;

use crate::error::{EngineError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Maximum triangle budget for a single synthesized `.glb` asset (guards against OOM/runaway grids).
pub const MAX_SYNTH_TRIANGLES: usize = 200_000;
/// Maximum SDF Marching Tetrahedra resolution per axis.
pub const MAX_SDF_RES: usize = 64;

/// A 3D vector in glTF Y-up space.
pub type Vec3 = [f64; 3];

/// Raw triangle mesh data for one material part in glTF Y-up space.
#[derive(Clone, Debug)]
pub struct TriPart {
    pub name: String,
    pub color: [f32; 3],
    pub roughness: f32,
    pub metallic: f32,
    pub emissive: [f32; 3],
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub indices: Vec<[u32; 3]>,
    /// Optional skinning attributes (`joints`, `weights`) matching `positions.len()`.
    pub joints: Option<Vec<[u16; 4]>>,
    pub weights: Option<Vec<[f32; 4]>>,
    /// Optional skeleton joint index this rigid part is attached under as a child node.
    pub attached_joint: Option<usize>,
    /// Whether this part starts hidden (`scale = [0, 0, 0]`) until revealed by animation `visible`.
    pub hidden: bool,
}

/// One node in an exported glTF skeleton hierarchy.
#[derive(Clone, Debug)]
pub struct RigJoint {
    pub name: String,
    pub parent: Option<usize>,
    /// Rest translation relative to parent in glTF Y-up coordinates.
    pub translation: [f32; 3],
    /// Rest local rotation quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Rest world position used to construct exact `inverseBindMatrices`.
    pub world_bind_pos: [f32; 3],
    /// Rest world rotation quaternion `[x, y, z, w]` baked into bind-pose vertices.
    pub world_bind_rot: [f32; 4],
}

/// One keyframe of an articulated rig animation.
#[derive(Clone, Debug)]
pub struct RigKeyframe {
    pub time: f32,
    pub root_translation: Option<[f32; 3]>,
    /// Map from joint index to local quaternion `[x, y, z, w]`.
    pub rotations: BTreeMap<usize, [f32; 4]>,
    /// Optional per-part visibility toggles (`true` => scale `[1,1,1]`, `false` => `[0,0,0]`).
    pub visible: BTreeMap<String, bool>,
    /// Use `STEP` interpolation instead of `LINEAR` for crisp beat-locked pose snaps.
    pub step: bool,
}

/// Complete compiled procedural scene ready for GLB serialization or in-memory adjoint fitting.
#[derive(Clone, Debug)]
pub struct CompiledScene {
    pub parts: Vec<TriPart>,
    pub joints: Vec<RigJoint>,
    pub keyframes: Vec<RigKeyframe>,
    /// Additional named glTF animations (`"Solo"`, `"Finale"`, ...) beyond `"Action"`.
    pub animations: BTreeMap<String, Vec<RigKeyframe>>,
    pub bounds_min: Vec3,
    pub bounds_max: Vec3,
}

impl CompiledScene {
    pub fn triangle_count(&self) -> usize {
        self.parts.iter().map(|p| p.indices.len()).sum()
    }

    pub fn vertex_count(&self) -> usize {
        self.parts.iter().map(|p| p.positions.len()).sum()
    }

    pub fn size(&self) -> Vec3 {
        [
            (self.bounds_max[0] - self.bounds_min[0]).max(0.0),
            (self.bounds_max[1] - self.bounds_min[1]).max(0.0),
            (self.bounds_max[2] - self.bounds_min[2]).max(0.0),
        ]
    }

    pub fn animation_seconds(&self) -> f64 {
        let main = self.keyframes.last().map_or(0.0, |k| f64::from(k.time));
        let extra = self
            .animations
            .values()
            .filter_map(|kfs| kfs.last().map(|k| f64::from(k.time)))
            .fold(0.0_f64, f64::max);
        main.max(extra)
    }

    pub fn animation_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.keyframes.len() >= 2 {
            names.push("Action".to_owned());
        }
        for (name, kfs) in &self.animations {
            if kfs.len() >= 2 {
                names.push(name.clone());
            }
        }
        names
    }

    /// Check whether every mesh edge is shared by exactly two triangles (watertight closed surface).
    pub fn is_closed(&self) -> bool {
        if self.parts.is_empty() {
            return false;
        }
        // Check manifold closure per part independently using each part's own scale so a small
        // detailed SDF resting on a large terrain/courtyard does not suffer quantization collapse,
        // and two watertight parts touching flush via `contact` do not appear as 4-incident edges.
        self.parts.iter().all(|part| {
            let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
            for p in &part.positions {
                for ax in 0..3 {
                    let v = f64::from(p[ax]);
                    lo[ax] = lo[ax].min(v);
                    hi[ax] = hi[ax].max(v);
                }
            }
            let scale = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(hi[2] - lo[2]);
            if !(scale > 1e-12 && scale.is_finite()) {
                return false;
            }
            let q = |p: [f32; 3]| -> [i64; 3] {
                [
                    ((f64::from(p[0]) - lo[0]) / scale * 1e5).round() as i64,
                    ((f64::from(p[1]) - lo[1]) / scale * 1e5).round() as i64,
                    ((f64::from(p[2]) - lo[2]) / scale * 1e5).round() as i64,
                ]
            };
            let mut edges: Vec<([i64; 3], [i64; 3])> = Vec::with_capacity(part.indices.len() * 3);
            for tri in &part.indices {
                for s in 0..3 {
                    let a = q(part.positions[tri[s] as usize]);
                    let b = q(part.positions[tri[(s + 1) % 3] as usize]);
                    if a != b {
                        edges.push((a.min(b), a.max(b)));
                    }
                }
            }
            edges.sort_unstable();
            !edges.is_empty() && edges.chunk_by(|a, b| a == b).all(|g| g.len() == 2)
        })
    }
}

/// Declarative contact constraint placing one procedural part relative to another (gauge-fixed).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactConstraint {
    /// Place this part's bottom (`min_y`) flush onto `on`'s top (`max_y`).
    pub on: Option<String>,
    /// Place this part flush against `against` along `side` (`+x`, `-x`, `+y`, `-y`, `+z`, `-z`).
    pub against: Option<String>,
    pub side: Option<String>,
    /// Center X/Z (for `on`) or tangential axes (for `against`) on the target part before adding `pos`.
    #[serde(default = "default_true")]
    pub align_center: bool,
}

fn default_true() -> bool {
    true
}

/// Smooth-CSG Signed Distance Field expression tree evaluated on 3D space.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SdfNode {
    Box {
        size: [f64; 3],
        #[serde(default)]
        radius: f64,
        #[serde(default)]
        pos: [f64; 3],
        #[serde(default)]
        rot: [f64; 3],
    },
    Sphere {
        radius: f64,
        #[serde(default)]
        pos: [f64; 3],
    },
    Cylinder {
        radius: f64,
        height: f64,
        #[serde(default)]
        pos: [f64; 3],
        #[serde(default)]
        rot: [f64; 3],
    },
    Capsule {
        a: [f64; 3],
        b: [f64; 3],
        radius: f64,
    },
    Torus {
        #[serde(rename = "majorRadius")]
        major_radius: f64,
        #[serde(rename = "minorRadius")]
        minor_radius: f64,
        #[serde(default)]
        pos: [f64; 3],
        #[serde(default)]
        rot: [f64; 3],
    },
    Cone {
        radius: f64,
        height: f64,
        #[serde(default)]
        pos: [f64; 3],
        #[serde(default)]
        rot: [f64; 3],
    },
    Union {
        children: Vec<SdfNode>,
    },
    SmoothUnion {
        k: f64,
        children: Vec<SdfNode>,
    },
    Subtract {
        base: Box<SdfNode>,
        cut: Box<SdfNode>,
    },
    SmoothSubtract {
        k: f64,
        base: Box<SdfNode>,
        cut: Box<SdfNode>,
    },
    Intersect {
        a: Box<SdfNode>,
        b: Box<SdfNode>,
    },
    SmoothIntersect {
        k: f64,
        a: Box<SdfNode>,
        b: Box<SdfNode>,
    },
}

/// One cross-section ring for a lofted surface.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoftSection {
    /// Center position `[x, y, z]` of this ring.
    pub pos: [f64; 3],
    /// Circular/elliptical radii `[rx, rz]` (used when `points` is absent).
    pub radius: Option<[f64; 2]>,
    /// Optional explicit 2D ring outline `[[x, z], ...]` in the section's local XZ plane.
    #[serde(default)]
    pub points: Vec<[f64; 2]>,
}

/// One keyframe for a synthesized articulated humanoid or universal skeleton rig.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanoidKeyframeSpec {
    pub time: f64,
    /// Optional root translation offset `[x, y, z]`.
    #[serde(default)]
    pub root_pos: Option<[f64; 3]>,
    /// Optional named pose preset (`stand`, `sit`, `crouch`, `walk`, `run`, `trot`, `gallop`, `wave`, `reach`, `fold`, ...).
    #[serde(default)]
    pub preset: Option<String>,
    /// Per-joint Euler XYZ rotation overrides in degrees.
    #[serde(default)]
    pub pose: BTreeMap<String, [f64; 3]>,
    /// Optional glTF sampler interpolation: `"linear"` (default) or `"step"` (instant beat snaps).
    #[serde(default)]
    pub interpolation: Option<String>,
    /// Optional per-part visibility toggles (`{"face_shocked": true, "face_smile": false}`)
    /// compiled as `STEP` `scale` channels on each named part's mesh node.
    #[serde(default)]
    pub visible: BTreeMap<String, bool>,
}

fn default_dof_min() -> f64 {
    -90.0
}

fn default_dof_max() -> f64 {
    90.0
}

/// One rotation degree-of-freedom on a skeleton joint (for N-DoF Reynolds adjoint fitting).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoneDofSpec {
    /// Rotation axis: `"x"`, `"y"`, or `"z"`.
    pub axis: String,
    #[serde(default = "default_dof_min")]
    pub min: f64,
    #[serde(default = "default_dof_max")]
    pub max: f64,
}

/// Extra anatomical/mechanical sub-volume rigidly skinned to its owning bone.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoneExtraSpec {
    /// `"capsule"` (from `a` to `b`) or `"ellipsoid"` (centered at `a` with `radii`).
    pub kind: String,
    pub a: [f64; 3],
    #[serde(default)]
    pub b: Option<[f64; 3]>,
    #[serde(default)]
    pub radius: Option<f64>,
    #[serde(rename = "radiusEnd", default)]
    pub radius_end: Option<f64>,
    #[serde(default)]
    pub radii: Option<[f64; 3]>,
}

/// One bone/joint in a universal hierarchical articulated skeleton (`PartShape::Skeleton`).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkeletonBoneSpec {
    pub name: String,
    /// Optional parent bone name (`None` for the single root joint).
    #[serde(default)]
    pub parent: Option<String>,
    /// Rest offset `[x, y, z]` relative to parent joint (glTF Y-up).
    #[serde(default)]
    pub offset: [f64; 3],
    /// Local bone segment end vector `[dx, dy, dz]` from this joint's origin to its distal tip.
    #[serde(default)]
    pub tip: Option<[f64; 3]>,
    /// Start radius for a tapered capsule limb (used with `tip`).
    #[serde(default)]
    pub radius: Option<f64>,
    /// Distal radius for a tapered capsule limb (defaults to `0.8 * radius`).
    #[serde(rename = "radiusEnd", default)]
    pub radius_end: Option<f64>,
    /// Ellipsoid half-extents `[rx, ry, rz]` centered at the joint origin (e.g. head, chest, pelvis).
    #[serde(default)]
    pub radii: Option<[f64; 3]>,
    /// Optional secondary sub-volumes skinned rigidly to this joint (snout, ears, paws, grippers).
    #[serde(default)]
    pub extras: Vec<BoneExtraSpec>,
    /// Optimizable rotation degrees of freedom on this joint for universal N-DoF adjoint fitting.
    #[serde(default)]
    pub dof: Vec<BoneDofSpec>,
}

/// Geometry definition for one procedural part.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "shape", rename_all = "snake_case")]
pub enum PartShape {
    Box {
        size: [f64; 3],
        #[serde(default)]
        bevel: f64,
    },
    Sphere {
        #[serde(default)]
        radius: Option<f64>,
        #[serde(default)]
        size: Option<[f64; 3]>,
        #[serde(default)]
        segments: Option<usize>,
    },
    Cylinder {
        #[serde(default)]
        radius: Option<f64>,
        #[serde(rename = "radiusTop", default)]
        radius_top: Option<f64>,
        #[serde(rename = "radiusBottom", default)]
        radius_bottom: Option<f64>,
        height: f64,
        #[serde(default)]
        segments: Option<usize>,
    },
    Capsule {
        radius: f64,
        height: f64,
        #[serde(default)]
        segments: Option<usize>,
    },
    Torus {
        #[serde(rename = "majorRadius")]
        major_radius: f64,
        #[serde(rename = "minorRadius")]
        minor_radius: f64,
        #[serde(rename = "majorSegs", default)]
        major_segs: Option<usize>,
        #[serde(rename = "minorSegs", default)]
        minor_segs: Option<usize>,
    },
    Extrude {
        /// 2D polygon vertices `[[x, y], ...]` in the XY plane extruded symmetrically along Z.
        points: Vec<[f64; 2]>,
        depth: f64,
    },
    Lathe {
        /// 2D profile `[[radius, y], ...]` revolved around the +Y axis.
        profile: Vec<[f64; 2]>,
        #[serde(default)]
        segments: Option<usize>,
    },
    Loft {
        sections: Vec<LoftSection>,
        #[serde(default)]
        segments: Option<usize>,
        #[serde(default = "default_true")]
        capped: bool,
    },
    Heightfield {
        width: f64,
        length: f64,
        #[serde(default)]
        rows: Option<usize>,
        #[serde(default)]
        cols: Option<usize>,
        /// Optional explicit row-major heights (`rows * cols` values).
        #[serde(default)]
        heights: Vec<f64>,
        /// Analytic generator when `heights` is empty: `hills`, `ramp`, `stairs`, `valley`.
        #[serde(default)]
        terrain: Option<String>,
        #[serde(default)]
        amplitude: Option<f64>,
        #[serde(default)]
        steps: Option<usize>,
        #[serde(default)]
        thickness: Option<f64>,
    },
    Sdf {
        tree: SdfNode,
        bounds: [[f64; 3]; 2],
        #[serde(default)]
        resolution: Option<usize>,
    },
    Mesh {
        vertices: Vec<[f64; 3]>,
        indices: Vec<[u32; 3]>,
    },
    Humanoid {
        /// Total standing height in local units (default 1.75).
        #[serde(default)]
        height: Option<f64>,
        /// Build proportion factor (default 1.0; >1 stockier, <1 leaner).
        #[serde(default)]
        build: Option<f64>,
        /// Pose preset (`stand`, `sit`, `crouch`, `walk`, `run`, `wave`, `reach`, `point`, `tpose`).
        #[serde(default)]
        preset: Option<String>,
        /// Per-joint Euler XYZ rotation overrides in degrees.
        #[serde(default)]
        pose: BTreeMap<String, [f64; 3]>,
        /// Optional keyframed animation exported as glTF `animations[0]` (`"Action"`).
        #[serde(default)]
        keyframes: Vec<HumanoidKeyframeSpec>,
        /// Optional per-region or per-joint hex colors (`head`, `skin`, `torso`, `arms`, `legs`,
        /// `hands`, `feet`, or any joint name) splitting the rig into multi-material skinned parts.
        #[serde(default)]
        colors: BTreeMap<String, String>,
        /// Optional additional named animations (`"Solo"`, `"Finale"`, ...).
        #[serde(default)]
        animations: BTreeMap<String, Vec<HumanoidKeyframeSpec>>,
    },
    /// Universal hierarchical articulated skeleton (`quadruped`, `arm`, or custom `bones` tree).
    Skeleton {
        /// Built-in rig template (`"quadruped"`, `"arm"`). Ignored when `bones` is non-empty.
        #[serde(default)]
        template: Option<String>,
        /// Overall scale factor (default `1.0`).
        #[serde(default)]
        size: Option<f64>,
        /// Build proportion/thickness factor (default `1.0`).
        #[serde(default)]
        build: Option<f64>,
        /// Optional named pose preset (`stand`, `trot`, `gallop`, `sit`, `ready`, `reach`, `fold`).
        #[serde(default)]
        preset: Option<String>,
        /// Custom hierarchical bone tree (overrides `template` when non-empty).
        #[serde(default)]
        bones: Vec<SkeletonBoneSpec>,
        /// Per-bone Euler XYZ rotation overrides in degrees.
        #[serde(default)]
        pose: BTreeMap<String, [f64; 3]>,
        /// Optional keyframed animation exported as glTF `animations[0]` (`"Action"`).
        #[serde(default)]
        keyframes: Vec<HumanoidKeyframeSpec>,
        /// Optional additional named animations (`"Solo"`, `"Finale"`, ...).
        #[serde(default)]
        animations: BTreeMap<String, Vec<HumanoidKeyframeSpec>>,
    },
}

/// One part in a procedural 3D assembly.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthPartSpec {
    pub name: String,
    #[serde(flatten)]
    pub shape: PartShape,
    #[serde(default)]
    pub pos: [f64; 3],
    /// Local Euler XYZ rotation in degrees.
    #[serde(default)]
    pub rot: [f64; 3],
    #[serde(default = "default_one3")]
    pub scale: [f64; 3],
    /// Optional hex color (`"#c0c4cc"`) or linear RGB array.
    #[serde(default)]
    pub color: Option<String>,
    /// Optional per-part microfacet roughness (`0..1`, default `0.85`).
    #[serde(default)]
    pub roughness: Option<f32>,
    /// Optional per-part conductor metallic factor (`0..1`, default `0.0`).
    #[serde(default)]
    pub metallic: Option<f32>,
    /// Optional per-part emissive factor (`[r, g, b]` in linear light, default `[0, 0, 0]`).
    #[serde(default)]
    pub emissive: Option<[f32; 3]>,
    /// Optional parent part name for hierarchical placement.
    #[serde(default)]
    pub parent: Option<String>,
    /// Optional gauge-invariant contact placement (`on` / `against`).
    #[serde(default)]
    pub contact: Option<ContactConstraint>,
    /// Optional skeleton joint name (`"head"`, `"pelvis"`, `"hand_r"`, ...) attaching this rigid
    /// part as a child node of that animated bone so hair, clothing, and props move with the rig.
    /// When `parent` and `contact` are absent, `pos` is interpreted relative to the bone's origin.
    #[serde(default)]
    pub bone: Option<String>,
    /// Whether this part starts hidden (`scale = [0, 0, 0]`) for expression/prop `visible` swaps.
    #[serde(default)]
    pub hidden: bool,
}

fn default_one3() -> [f64; 3] {
    [1.0, 1.0, 1.0]
}

/// Complete procedural 3D synthesis specification authored by a VLM or user.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthSceneSpec {
    pub parts: Vec<SynthPartSpec>,
    /// Shift the finished assembly so its lowest vertex rests at `y = 0` (glTF floor). Default true.
    #[serde(default = "default_true")]
    pub ground_base: bool,
    /// Center X and Z around 0 before writing. Default false (preserves authored scene coordinates).
    #[serde(default)]
    pub center_xz: bool,
}

/// Report returned after compiling and writing a procedural `.glb` file.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthReport {
    pub path: String,
    pub parts: usize,
    pub vertices: usize,
    pub triangles: usize,
    pub joints: usize,
    pub closed: bool,
    pub size: [f64; 3],
    pub animation_seconds: f64,
    pub animations: Vec<String>,
    pub bytes: usize,
}

// ---------------------------------------------------------------------------
// Linear algebra & quaternion helpers
// ---------------------------------------------------------------------------

fn v_add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn v_sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn v_mul(a: Vec3, s: f64) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn v_dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn v_cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn v_len(a: Vec3) -> f64 {
    v_dot(a, a).sqrt()
}

fn v_norm(a: Vec3) -> Vec3 {
    let l = v_len(a);
    if l > 1e-12 {
        v_mul(a, 1.0 / l)
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Euler XYZ (intrinsic/extrinsic X then Y then Z, degrees) to unit quaternion `[x, y, z, w]`.
pub fn euler_deg_to_quat(deg: [f64; 3]) -> [f64; 4] {
    let (sx, cx) = (deg[0].to_radians() * 0.5).sin_cos();
    let (sy, cy) = (deg[1].to_radians() * 0.5).sin_cos();
    let (sz, cz) = (deg[2].to_radians() * 0.5).sin_cos();
    // q = qz * qy * qx
    let q = [
        sx * cy * cz - cx * sy * sz,
        cx * sy * cz + sx * cy * sz,
        cx * cy * sz - sx * sy * cz,
        cx * cy * cz + sx * sy * sz,
    ];
    let l = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if l > 1e-12 {
        [q[0] / l, q[1] / l, q[2] / l, q[3] / l]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Exact inverse of [`euler_deg_to_quat`] (extrinsic XYZ / intrinsic ZYX) in degrees.
pub(crate) fn quat_to_euler_deg(q: [f64; 4]) -> [f64; 3] {
    let [x, y, z, w] = q;
    let rx = (2.0 * (w * x + y * z)).atan2(1.0 - 2.0 * (x * x + y * y));
    let ry = (2.0 * (w * y - z * x)).clamp(-1.0, 1.0).asin();
    let rz = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (y * y + z * z));
    [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]
}

/// Principal Lie-algebra logarithm $\log: SO(3) \to \mathfrak{so}(3)$ (axis-angle vector in radians).
fn quat_log_so3(q: [f64; 4]) -> [f64; 3] {
    let sign = if q[3] < 0.0 { -1.0 } else { 1.0 };
    let (x, y, z, w) = (
        q[0] * sign,
        q[1] * sign,
        q[2] * sign,
        (q[3] * sign).clamp(0.0, 1.0),
    );
    let v_norm = (x * x + y * y + z * z).sqrt();
    if v_norm < 1e-9 {
        return [2.0 * x, 2.0 * y, 2.0 * z];
    }
    let scale = 2.0 * v_norm.atan2(w) / v_norm;
    [x * scale, y * scale, z * scale]
}

/// Lie-algebra exponential map $\exp: \mathfrak{so}(3) \to SO(3)$ returning a unit quaternion.
fn quat_exp_so3(omega: [f64; 3]) -> [f64; 4] {
    let theta = (omega[0] * omega[0] + omega[1] * omega[1] + omega[2] * omega[2]).sqrt();
    let half = 0.5 * theta;
    let (s, c) = half.sin_cos();
    let k = if theta > 1e-9 { s / theta } else { 0.5 };
    [omega[0] * k, omega[1] * k, omega[2] * k, c]
}

fn quat_rot(q: [f64; 4], v: Vec3) -> Vec3 {
    let [qx, qy, qz, qw] = q;
    let tx = 2.0 * (qy * v[2] - qz * v[1]);
    let ty = 2.0 * (qz * v[0] - qx * v[2]);
    let tz = 2.0 * (qx * v[1] - qy * v[0]);
    [
        v[0] + qw * tx + (qy * tz - qz * ty),
        v[1] + qw * ty + (qz * tx - qx * tz),
        v[2] + qw * tz + (qx * ty - qy * tx),
    ]
}

fn quat_inv_rot(q: [f64; 4], v: Vec3) -> Vec3 {
    quat_rot([-q[0], -q[1], -q[2], q[3]], v)
}

fn quat_mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

/// 3D similarity/affine TRS transform (scale -> rotate -> translate).
#[derive(Clone, Copy, Debug)]
struct Trs {
    t: Vec3,
    q: [f64; 4],
    s: Vec3,
}

impl Trs {
    fn from_spec(pos: [f64; 3], rot_deg: [f64; 3], scale: [f64; 3]) -> Self {
        Self {
            t: pos,
            q: euler_deg_to_quat(rot_deg),
            s: scale,
        }
    }

    fn point(&self, p: Vec3) -> Vec3 {
        let scaled = [p[0] * self.s[0], p[1] * self.s[1], p[2] * self.s[2]];
        v_add(quat_rot(self.q, scaled), self.t)
    }

    fn normal(&self, n: Vec3) -> Vec3 {
        let inv_s = [
            if self.s[0].abs() > 1e-9 {
                1.0 / self.s[0]
            } else {
                1.0
            },
            if self.s[1].abs() > 1e-9 {
                1.0 / self.s[1]
            } else {
                1.0
            },
            if self.s[2].abs() > 1e-9 {
                1.0 / self.s[2]
            } else {
                1.0
            },
        ];
        v_norm(quat_rot(
            self.q,
            [n[0] * inv_s[0], n[1] * inv_s[1], n[2] * inv_s[2]],
        ))
    }

    fn compose(&self, child: &Self) -> Self {
        Self {
            t: self.point(child.t),
            q: quat_mul(self.q, child.q),
            s: [
                self.s[0] * child.s[0],
                self.s[1] * child.s[1],
                self.s[2] * child.s[2],
            ],
        }
    }
}

fn parse_hex_color(hex: Option<&str>) -> [f32; 3] {
    let Some(raw) = hex else {
        return [0.72, 0.74, 0.78];
    };
    let s = raw.trim().trim_start_matches('#');
    let parse_byte = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).ok();
    let srgb_to_lin = |b: u8| -> f32 {
        let c = f32::from(b) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    if s.len() >= 6
        && let (Some(r), Some(g), Some(b)) = (parse_byte(0), parse_byte(2), parse_byte(4))
    {
        return [srgb_to_lin(r), srgb_to_lin(g), srgb_to_lin(b)];
    }
    [0.72, 0.74, 0.78]
}

// ---------------------------------------------------------------------------
// Mesh builder (glTF Y-up, counter-clockwise outward winding)
// ---------------------------------------------------------------------------

struct MeshBuf {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<[u32; 3]>,
    joints: Vec<[u16; 4]>,
    weights: Vec<[f32; 4]>,
    skinned: bool,
}

impl MeshBuf {
    fn new(skinned: bool) -> Self {
        Self {
            positions: Vec::new(),
            normals: Vec::new(),
            indices: Vec::new(),
            joints: Vec::new(),
            weights: Vec::new(),
            skinned,
        }
    }

    fn push_v(&mut self, p: Vec3, n: Vec3) -> u32 {
        self.push_v_skin(p, n, [0; 4], [1.0, 0.0, 0.0, 0.0])
    }

    fn push_v_skin(&mut self, p: Vec3, n: Vec3, j: [u16; 4], w: [f32; 4]) -> u32 {
        let idx = self.positions.len() as u32;
        self.positions.push([p[0] as f32, p[1] as f32, p[2] as f32]);
        let nu = v_norm(n);
        self.normals
            .push([nu[0] as f32, nu[1] as f32, nu[2] as f32]);
        if self.skinned {
            self.joints.push(j);
            self.weights.push(w);
        }
        idx
    }

    fn push_tri(&mut self, a: u32, b: u32, c: u32) {
        self.indices.push([a, b, c]);
    }

    fn push_quad(&mut self, corners: [Vec3; 4], normal: Vec3) {
        let a = self.push_v(corners[0], normal);
        let b = self.push_v(corners[1], normal);
        let c = self.push_v(corners[2], normal);
        let d = self.push_v(corners[3], normal);
        self.push_tri(a, b, c);
        self.push_tri(a, c, d);
    }

    fn into_part(self, name: String, color: [f32; 3]) -> TriPart {
        let skinned = self.skinned && self.joints.len() == self.positions.len();
        TriPart {
            name,
            color,
            roughness: 0.85,
            metallic: 0.0,
            emissive: [0.0; 3],
            positions: self.positions,
            normals: self.normals,
            indices: self.indices,
            joints: skinned.then_some(self.joints),
            weights: skinned.then_some(self.weights),
            attached_joint: None,
            hidden: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Primitive generators (all watertight, glTF Y-up, CCW outward normals)
// ---------------------------------------------------------------------------

/// Analytical Minkowski-sum beveled cuboid `[-ex, ex] x [-ey, ey] x [-ez, ez] + b * S^2`.
///
/// Decomposes the surface by Gaussian curvature: 6 single-quad flat faces (`K = 0`), 12 smooth
/// cylindrical edge fillets (`H = 1/(2b)`), and 8 spherical corner octants (`K = 1/b^2`), yielding
/// a watertight 300-triangle manifold with exact `C^1` analytical normals (~40x fewer triangles
/// and ~100x faster than uniform Marching Tetrahedra SDF extraction).
fn gen_beveled_box(w: f64, h: f64, l: f64, b: f64) -> MeshBuf {
    let inner = [w * 0.5 - b, h * 0.5 - b, l * 0.5 - b];
    // n = 2 half-fillet steps per side (4 segments across each 90-degree rounded edge, 5x5 grid/face -> 300 tris).
    const N: usize = 2;
    const M: usize = 2 * N + 1;
    let axis_coord = |g: usize, extent: f64| -> (f64, f64) {
        if g <= N {
            let alpha = (PI * 0.5) * ((N - g) as f64) / (N as f64);
            (-extent, -alpha.sin())
        } else {
            let alpha = (PI * 0.5) * ((g - (N + 1)) as f64) / (N as f64);
            (extent, alpha.sin())
        }
    };
    let mut m = MeshBuf::new(false);
    // 6 cube faces: (normal_axis, normal_sign, u_axis, u_sign, v_axis, v_sign) chosen for CCW outward winding.
    let faces: [(usize, f64, usize, f64, usize, f64); 6] = [
        (2, 1.0, 0, 1.0, 1, 1.0),   // +Z
        (2, -1.0, 0, -1.0, 1, 1.0), // -Z
        (0, 1.0, 2, -1.0, 1, 1.0),  // +X
        (0, -1.0, 2, 1.0, 1, 1.0),  // -X
        (1, 1.0, 0, 1.0, 2, -1.0),  // +Y
        (1, -1.0, 0, 1.0, 2, 1.0),  // -Y
    ];
    for (na, ns, ua, us, va, vs) in faces {
        let mut grid = [[0u32; M + 1]; M + 1];
        for (iv, row) in grid.iter_mut().enumerate() {
            let gv = if vs > 0.0 { iv } else { M - iv };
            let (cv, dv) = axis_coord(gv, inner[va]);
            for (iu, slot) in row.iter_mut().enumerate() {
                let gu = if us > 0.0 { iu } else { M - iu };
                let (cu, du) = axis_coord(gu, inner[ua]);
                let mut core = [0.0; 3];
                let mut dir = [0.0; 3];
                core[na] = ns * inner[na];
                dir[na] = ns;
                core[ua] = cu;
                dir[ua] = du;
                core[va] = cv;
                dir[va] = dv;
                let nrm = v_norm(dir);
                let pos = v_add(core, v_mul(nrm, b));
                *slot = m.push_v(pos, nrm);
            }
        }
        for iv in 0..M {
            for iu in 0..M {
                let a = grid[iv][iu];
                let b_v = grid[iv][iu + 1];
                let c = grid[iv + 1][iu + 1];
                let d = grid[iv + 1][iu];
                m.push_tri(a, b_v, c);
                m.push_tri(a, c, d);
            }
        }
    }
    m
}

fn gen_box(size: [f64; 3], bevel: f64) -> Result<MeshBuf> {
    let [w, h, l] = size;
    if !(w > 0.0 && h > 0.0 && l > 0.0 && w.is_finite() && h.is_finite() && l.is_finite()) {
        return Err(EngineError::msg(
            "box requires positive finite size [w, h, l]",
        ));
    }
    let b = bevel.clamp(0.0, w.min(h).min(l) * 0.45);
    if b > 1e-5 {
        return Ok(gen_beveled_box(w, h, l, b));
    }
    let (hx, hy, hz) = (w * 0.5, h * 0.5, l * 0.5);
    let mut m = MeshBuf::new(false);
    // +Z front
    m.push_quad(
        [[-hx, -hy, hz], [hx, -hy, hz], [hx, hy, hz], [-hx, hy, hz]],
        [0.0, 0.0, 1.0],
    );
    // -Z back
    m.push_quad(
        [
            [hx, -hy, -hz],
            [-hx, -hy, -hz],
            [-hx, hy, -hz],
            [hx, hy, -hz],
        ],
        [0.0, 0.0, -1.0],
    );
    // +X right
    m.push_quad(
        [[hx, -hy, hz], [hx, -hy, -hz], [hx, hy, -hz], [hx, hy, hz]],
        [1.0, 0.0, 0.0],
    );
    // -X left
    m.push_quad(
        [
            [-hx, -hy, -hz],
            [-hx, -hy, hz],
            [-hx, hy, hz],
            [-hx, hy, -hz],
        ],
        [-1.0, 0.0, 0.0],
    );
    // +Y top
    m.push_quad(
        [[-hx, hy, hz], [hx, hy, hz], [hx, hy, -hz], [-hx, hy, -hz]],
        [0.0, 1.0, 0.0],
    );
    // -Y bottom
    m.push_quad(
        [
            [-hx, -hy, -hz],
            [hx, -hy, -hz],
            [hx, -hy, hz],
            [-hx, -hy, hz],
        ],
        [0.0, -1.0, 0.0],
    );
    Ok(m)
}

fn gen_sphere(size: [f64; 3], segs: usize) -> Result<MeshBuf> {
    let [rx, ry, rz] = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    if !(rx > 0.0 && ry > 0.0 && rz > 0.0 && rx.is_finite() && ry.is_finite() && rz.is_finite()) {
        return Err(EngineError::msg(
            "sphere requires positive finite dimensions",
        ));
    }
    let around = segs.clamp(8, 64);
    let bands = (around / 2).clamp(6, 32);
    let mut m = MeshBuf::new(false);

    let top = m.push_v([0.0, ry, 0.0], [0.0, 1.0, 0.0]);
    let bot = m.push_v([0.0, -ry, 0.0], [0.0, -1.0, 0.0]);

    let mut rings: Vec<Vec<u32>> = Vec::with_capacity(bands - 1);
    for b in 1..bands {
        let phi = PI * (b as f64) / (bands as f64); // 0 (+Y) to PI (-Y)
        let (sp, cp) = phi.sin_cos();
        let mut ring = Vec::with_capacity(around);
        for a in 0..around {
            let theta = TAU * (a as f64) / (around as f64);
            let (st, ct) = theta.sin_cos();
            let dir = [sp * st, cp, sp * ct];
            let p = [dir[0] * rx, dir[1] * ry, dir[2] * rz];
            let n = [dir[0] / rx, dir[1] / ry, dir[2] / rz];
            ring.push(m.push_v(p, n));
        }
        rings.push(ring);
    }
    // Top cap
    for a in 0..around {
        let next = (a + 1) % around;
        m.push_tri(top, rings[0][a], rings[0][next]);
    }
    // Middle bands
    for b in 0..rings.len().saturating_sub(1) {
        for a in 0..around {
            let next = (a + 1) % around;
            let a0 = rings[b][a];
            let a1 = rings[b][next];
            let b0 = rings[b + 1][a];
            let b1 = rings[b + 1][next];
            m.push_tri(a0, b0, b1);
            m.push_tri(a0, b1, a1);
        }
    }
    // Bottom cap
    if let Some(last) = rings.last() {
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(bot, last[next], last[a]);
        }
    }
    Ok(m)
}

fn gen_cylinder(r_top: f64, r_bot: f64, height: f64, segs: usize) -> Result<MeshBuf> {
    if !(height > 0.0
        && r_top >= 0.0
        && r_bot >= 0.0
        && (r_top > 0.0 || r_bot > 0.0)
        && height.is_finite()
        && r_top.is_finite()
        && r_bot.is_finite())
    {
        return Err(EngineError::msg(
            "cylinder requires positive height and non-negative radii",
        ));
    }
    let around = segs.clamp(6, 64);
    let hy = height * 0.5;
    let slope_y = (r_bot - r_top) / height;
    let mut m = MeshBuf::new(false);

    let mut top_ring = Vec::with_capacity(around);
    let mut bot_ring = Vec::with_capacity(around);
    for a in 0..around {
        let th = TAU * (a as f64) / (around as f64);
        let (st, ct) = th.sin_cos();
        let n = v_norm([st, slope_y, ct]);
        top_ring.push(m.push_v([st * r_top, hy, ct * r_top], n));
        bot_ring.push(m.push_v([st * r_bot, -hy, ct * r_bot], n));
    }
    for a in 0..around {
        let next = (a + 1) % around;
        if r_top > 1e-9 && r_bot > 1e-9 {
            m.push_tri(top_ring[a], bot_ring[a], bot_ring[next]);
            m.push_tri(top_ring[a], bot_ring[next], top_ring[next]);
        } else if r_bot > 1e-9 {
            m.push_tri(top_ring[a], bot_ring[a], bot_ring[next]);
        } else {
            m.push_tri(top_ring[a], bot_ring[a], top_ring[next]);
        }
    }
    if r_top > 1e-9 {
        let center = m.push_v([0.0, hy, 0.0], [0.0, 1.0, 0.0]);
        let mut cap = Vec::with_capacity(around);
        for a in 0..around {
            let th = TAU * (a as f64) / (around as f64);
            let (st, ct) = th.sin_cos();
            cap.push(m.push_v([st * r_top, hy, ct * r_top], [0.0, 1.0, 0.0]));
        }
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(center, cap[a], cap[next]);
        }
    }
    if r_bot > 1e-9 {
        let center = m.push_v([0.0, -hy, 0.0], [0.0, -1.0, 0.0]);
        let mut cap = Vec::with_capacity(around);
        for a in 0..around {
            let th = TAU * (a as f64) / (around as f64);
            let (st, ct) = th.sin_cos();
            cap.push(m.push_v([st * r_bot, -hy, ct * r_bot], [0.0, -1.0, 0.0]));
        }
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(center, cap[next], cap[a]);
        }
    }
    Ok(m)
}

fn gen_capsule(radius: f64, total_height: f64, segs: usize) -> Result<MeshBuf> {
    if !(radius > 0.0 && total_height > 0.0 && radius.is_finite() && total_height.is_finite()) {
        return Err(EngineError::msg(
            "capsule requires positive finite radius and height",
        ));
    }
    let cyl_h = (total_height - 2.0 * radius).max(0.0);
    let half_c = cyl_h * 0.5;
    let around = segs.clamp(8, 48);
    let hemi_rings = (around / 4).clamp(3, 12);
    let mut profile: Vec<[f64; 2]> = Vec::new();
    // Bottom hemisphere from bottom pole to equator
    for i in 0..=hemi_rings {
        let phi = -PI * 0.5 + (PI * 0.5) * (i as f64) / (hemi_rings as f64);
        profile.push([radius * phi.cos(), -half_c + radius * phi.sin()]);
    }
    // Top hemisphere from equator to top pole
    for i in 0..=hemi_rings {
        let phi = (PI * 0.5) * (i as f64) / (hemi_rings as f64);
        profile.push([radius * phi.cos(), half_c + radius * phi.sin()]);
    }
    gen_lathe(&profile, around)
}

fn gen_torus(major_r: f64, minor_r: f64, major_segs: usize, minor_segs: usize) -> Result<MeshBuf> {
    if !(major_r > 0.0 && minor_r > 0.0 && major_r.is_finite() && minor_r.is_finite()) {
        return Err(EngineError::msg(
            "torus requires positive finite majorRadius and minorRadius",
        ));
    }
    let u_n = major_segs.clamp(8, 64);
    let v_n = minor_segs.clamp(6, 48);
    let mut m = MeshBuf::new(false);
    let mut grid = vec![vec![0u32; v_n]; u_n];
    for (iu, row) in grid.iter_mut().enumerate() {
        let u = TAU * (iu as f64) / (u_n as f64);
        let (su, cu) = u.sin_cos();
        for (iv, slot) in row.iter_mut().enumerate() {
            let v = TAU * (iv as f64) / (v_n as f64);
            let (sv, cv) = v.sin_cos();
            let ring_r = major_r + minor_r * cv;
            let p = [ring_r * su, minor_r * sv, ring_r * cu];
            let n = [cv * su, sv, cv * cu];
            *slot = m.push_v(p, n);
        }
    }
    for iu in 0..u_n {
        let iu1 = (iu + 1) % u_n;
        for iv in 0..v_n {
            let iv1 = (iv + 1) % v_n;
            let a = grid[iu][iv];
            let b = grid[iu1][iv];
            let c = grid[iu1][iv1];
            let d = grid[iu][iv1];
            m.push_tri(a, b, c);
            m.push_tri(a, c, d);
        }
    }
    Ok(m)
}

/// 2D signed polygon area (positive for CCW).
fn poly_signed_area(pts: &[[f64; 2]]) -> f64 {
    let mut area = 0.0;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        area += a[0] * b[1] - b[0] * a[1];
    }
    area * 0.5
}

fn point_in_tri_2d(p: [f64; 2], a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> bool {
    let cross = |u: [f64; 2], v: [f64; 2], w: [f64; 2]| {
        (v[0] - u[0]) * (w[1] - u[1]) - (v[1] - u[1]) * (w[0] - u[0])
    };
    let d1 = cross(a, b, p);
    let d2 = cross(b, c, p);
    let d3 = cross(c, a, p);
    d1 >= -1e-10 && d2 >= -1e-10 && d3 >= -1e-10
}

/// Ear-clipping triangulation of a simple CCW 2D polygon into vertex index triples.
fn triangulate_ccw(pts: &[[f64; 2]]) -> Vec<[usize; 3]> {
    let n = pts.len();
    if n < 3 {
        return Vec::new();
    }
    let mut rem: Vec<usize> = (0..n).collect();
    let mut tris = Vec::with_capacity(n - 2);
    let mut guard = n * n + 16;
    while rem.len() > 3 && guard > 0 {
        guard -= 1;
        let len = rem.len();
        let mut clipped = false;
        for i in 0..len {
            let prev = rem[(i + len - 1) % len];
            let curr = rem[i];
            let next = rem[(i + 1) % len];
            let a = pts[prev];
            let b = pts[curr];
            let c = pts[next];
            let cross = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if cross <= 1e-10 {
                continue;
            }
            let has_inside = rem.iter().any(|&other| {
                other != prev
                    && other != curr
                    && other != next
                    && point_in_tri_2d(pts[other], a, b, c)
            });
            if !has_inside {
                tris.push([prev, curr, next]);
                rem.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            // Degenerate/collinear fallback: fan from first vertex.
            break;
        }
    }
    if rem.len() == 3 {
        tris.push([rem[0], rem[1], rem[2]]);
    } else if rem.len() > 3 {
        for i in 1..rem.len() - 1 {
            tris.push([rem[0], rem[i], rem[i + 1]]);
        }
    }
    tris
}

fn gen_extrude(points: &[[f64; 2]], depth: f64) -> Result<MeshBuf> {
    if points.len() < 3 {
        return Err(EngineError::msg("extrude requires at least 3 2D points"));
    }
    if !(depth > 0.0 && depth.is_finite()) {
        return Err(EngineError::msg("extrude requires positive finite depth"));
    }
    if !points.iter().all(|p| p[0].is_finite() && p[1].is_finite()) {
        return Err(EngineError::msg("extrude points must be finite"));
    }
    let mut poly: Vec<[f64; 2]> = points.to_vec();
    if poly_signed_area(&poly) < 0.0 {
        poly.reverse();
    }
    let tris = triangulate_ccw(&poly);
    let hz = depth * 0.5;
    let mut m = MeshBuf::new(false);

    // Front cap (+Z, CCW)
    let front: Vec<u32> = poly
        .iter()
        .map(|p| m.push_v([p[0], p[1], hz], [0.0, 0.0, 1.0]))
        .collect();
    for &[a, b, c] in &tris {
        m.push_tri(front[a], front[b], front[c]);
    }
    // Back cap (-Z, reversed winding)
    let back: Vec<u32> = poly
        .iter()
        .map(|p| m.push_v([p[0], p[1], -hz], [0.0, 0.0, -1.0]))
        .collect();
    for &[a, b, c] in &tris {
        m.push_tri(back[a], back[c], back[b]);
    }
    // Side walls
    let n = poly.len();
    for i in 0..n {
        let j = (i + 1) % n;
        let a = poly[i];
        let b = poly[j];
        let edge = [b[0] - a[0], b[1] - a[1]];
        let normal = v_norm([edge[1], -edge[0], 0.0]);
        m.push_quad(
            [
                [a[0], a[1], hz],
                [a[0], a[1], -hz],
                [b[0], b[1], -hz],
                [b[0], b[1], hz],
            ],
            normal,
        );
    }
    Ok(m)
}

fn gen_lathe(profile: &[[f64; 2]], segs: usize) -> Result<MeshBuf> {
    if profile.len() < 2 {
        return Err(EngineError::msg(
            "lathe requires at least 2 [radius, y] profile points",
        ));
    }
    if !profile
        .iter()
        .all(|p| p[0].is_finite() && p[1].is_finite() && p[0] >= 0.0)
    {
        return Err(EngineError::msg(
            "lathe profile requires finite non-negative radii",
        ));
    }
    let around = segs.clamp(8, 64);
    let mut prof: Vec<[f64; 2]> = profile.to_vec();
    // Ensure bottom-to-top ordering along Y so outward normals point away from the Y axis.
    if prof.last().unwrap()[1] < prof.first().unwrap()[1] {
        prof.reverse();
    }
    // Close open ends cleanly at the axis if needed so lathe meshes are watertight.
    if prof[0][0] > 1e-6 {
        prof.insert(0, [0.0, prof[0][1]]);
    }
    if prof.last().unwrap()[0] > 1e-6 {
        let last_y = prof.last().unwrap()[1];
        prof.push([0.0, last_y]);
    }
    // Compute smooth profile normals in the (r, y) plane.
    let pn = prof.len();
    let mut pnorm = vec![[1.0f64, 0.0f64]; pn];
    for i in 0..pn {
        let mut acc = [0.0, 0.0];
        if i > 0 {
            let dr = prof[i][0] - prof[i - 1][0];
            let dy = prof[i][1] - prof[i - 1][1];
            let len = dr.hypot(dy);
            if len > 1e-9 {
                acc[0] += dy / len;
                acc[1] += -dr / len;
            }
        }
        if i + 1 < pn {
            let dr = prof[i + 1][0] - prof[i][0];
            let dy = prof[i + 1][1] - prof[i][1];
            let len = dr.hypot(dy);
            if len > 1e-9 {
                acc[0] += dy / len;
                acc[1] += -dr / len;
            }
        }
        let l = acc[0].hypot(acc[1]);
        if l > 1e-9 {
            pnorm[i] = [acc[0] / l, acc[1] / l];
        } else if i == 0 {
            pnorm[i] = [0.0, -1.0];
        } else {
            pnorm[i] = [0.0, 1.0];
        }
    }

    let mut m = MeshBuf::new(false);
    let mut rings: Vec<Option<Vec<u32>>> = Vec::with_capacity(pn);
    let mut poles: Vec<Option<u32>> = vec![None; pn];
    for i in 0..pn {
        if prof[i][0] <= 1e-6 {
            let ny = if i == 0 { -1.0 } else { 1.0 };
            poles[i] = Some(m.push_v([0.0, prof[i][1], 0.0], [0.0, ny, 0.0]));
            rings.push(None);
        } else {
            let mut ring = Vec::with_capacity(around);
            for a in 0..around {
                let th = TAU * (a as f64) / (around as f64);
                let (st, ct) = th.sin_cos();
                let p = [prof[i][0] * st, prof[i][1], prof[i][0] * ct];
                let n = [pnorm[i][0] * st, pnorm[i][1], pnorm[i][0] * ct];
                ring.push(m.push_v(p, n));
            }
            rings.push(Some(ring));
        }
    }
    for i in 0..pn - 1 {
        match (&rings[i], &rings[i + 1]) {
            (Some(r0), Some(r1)) => {
                for a in 0..around {
                    let next = (a + 1) % around;
                    m.push_tri(r0[a], r0[next], r1[next]);
                    m.push_tri(r0[a], r1[next], r1[a]);
                }
            }
            (None, Some(r1)) => {
                if let Some(p0) = poles[i] {
                    for a in 0..around {
                        let next = (a + 1) % around;
                        m.push_tri(p0, r1[next], r1[a]);
                    }
                }
            }
            (Some(r0), None) => {
                if let Some(p1) = poles[i + 1] {
                    for a in 0..around {
                        let next = (a + 1) % around;
                        m.push_tri(p1, r0[a], r0[next]);
                    }
                }
            }
            (None, None) => {}
        }
    }
    Ok(m)
}

fn gen_loft(sections: &[LoftSection], segs: usize, capped: bool) -> Result<MeshBuf> {
    if sections.len() < 2 {
        return Err(EngineError::msg("loft requires at least 2 sections"));
    }
    let around = sections
        .first()
        .and_then(|s| (!s.points.is_empty()).then_some(s.points.len()))
        .unwrap_or_else(|| segs.clamp(6, 64));
    let mut ring_pts: Vec<Vec<Vec3>> = Vec::with_capacity(sections.len());
    for sec in sections {
        let mut pts = Vec::with_capacity(around);
        if !sec.points.is_empty() {
            if sec.points.len() != around {
                return Err(EngineError::msg(
                    "loft sections with explicit `points` must all have the same point count",
                ));
            }
            for p in &sec.points {
                pts.push([sec.pos[0] + p[0], sec.pos[1], sec.pos[2] + p[1]]);
            }
        } else {
            let [rx, rz] = sec.radius.unwrap_or([0.25, 0.25]);
            for a in 0..around {
                let th = TAU * (a as f64) / (around as f64);
                let (st, ct) = th.sin_cos();
                pts.push([sec.pos[0] + rx * st, sec.pos[1], sec.pos[2] + rz * ct]);
            }
        }
        ring_pts.push(pts);
    }

    let mut m = MeshBuf::new(false);
    let mut rings: Vec<Vec<u32>> = Vec::with_capacity(ring_pts.len());
    for (si, r) in ring_pts.iter().enumerate() {
        let mut verts = Vec::with_capacity(around);
        for a in 0..around {
            let prev = r[(a + around - 1) % around];
            let next = r[(a + 1) % around];
            let tang_u = v_sub(next, prev);
            let tang_v = if si + 1 < ring_pts.len() && si > 0 {
                v_sub(ring_pts[si + 1][a], ring_pts[si - 1][a])
            } else if si + 1 < ring_pts.len() {
                v_sub(ring_pts[si + 1][a], r[a])
            } else {
                v_sub(r[a], ring_pts[si - 1][a])
            };
            let n = v_norm(v_cross(tang_u, tang_v));
            verts.push(m.push_v(r[a], n));
        }
        rings.push(verts);
    }
    for si in 0..rings.len() - 1 {
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(rings[si][a], rings[si][next], rings[si + 1][next]);
            m.push_tri(rings[si][a], rings[si + 1][next], rings[si + 1][a]);
        }
    }
    if capped {
        // Bottom cap (first section)
        let first = &ring_pts[0];
        let mut c0 = [0.0; 3];
        for p in first {
            c0 = v_add(c0, *p);
        }
        c0 = v_mul(c0, 1.0 / around as f64);
        let n0 = [0.0, -1.0, 0.0];
        let center0 = m.push_v(c0, n0);
        let cap0: Vec<u32> = first.iter().map(|p| m.push_v(*p, n0)).collect();
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(center0, cap0[next], cap0[a]);
        }
        // Top cap (last section)
        let last = ring_pts.last().unwrap();
        let mut c1 = [0.0; 3];
        for p in last {
            c1 = v_add(c1, *p);
        }
        c1 = v_mul(c1, 1.0 / around as f64);
        let n1 = [0.0, 1.0, 0.0];
        let center1 = m.push_v(c1, n1);
        let cap1: Vec<u32> = last.iter().map(|p| m.push_v(*p, n1)).collect();
        for a in 0..around {
            let next = (a + 1) % around;
            m.push_tri(center1, cap1[a], cap1[next]);
        }
    }
    Ok(m)
}

struct HeightfieldArgs<'a> {
    width: f64,
    length: f64,
    rows: usize,
    cols: usize,
    heights: &'a [f64],
    terrain: Option<&'a str>,
    amplitude: f64,
    steps: usize,
    thickness: f64,
}

fn gen_heightfield(args: HeightfieldArgs<'_>) -> Result<MeshBuf> {
    let HeightfieldArgs {
        width,
        length,
        rows,
        cols,
        heights,
        terrain,
        amplitude,
        steps,
        thickness,
    } = args;
    if !(width > 0.0 && length > 0.0 && width.is_finite() && length.is_finite()) {
        return Err(EngineError::msg(
            "heightfield requires positive finite width and length",
        ));
    }
    let r = rows.clamp(2, 64);
    let c = cols.clamp(2, 64);
    let mut grid = vec![0.0f64; r * c];
    if !heights.is_empty() {
        if heights.len() != r * c {
            return Err(EngineError::msg(format!(
                "heightfield heights len {} does not match rows*cols ({}*{}={})",
                heights.len(),
                r,
                c,
                r * c
            )));
        }
        grid.copy_from_slice(heights);
    } else {
        let kind = terrain.unwrap_or("hills").to_ascii_lowercase();
        let st = steps.max(2) as f64;
        for iz in 0..r {
            let v = iz as f64 / (r - 1) as f64; // 0 (front +Z) to 1 (back -Z)
            for ix in 0..c {
                let u = ix as f64 / (c - 1) as f64;
                let h = match kind.as_str() {
                    "ramp" => amplitude * v,
                    "stairs" => amplitude * (v * st).floor().min(st - 1.0) / (st - 1.0),
                    "valley" => amplitude * (2.0 * (u - 0.5)).powi(2),
                    _ => {
                        // Smooth rolling terrain
                        amplitude
                            * (0.55 * (u * PI * 2.0).sin() * (v * PI * 1.5).cos()
                                + 0.45 * (v * PI).sin())
                    }
                };
                grid[iz * c + ix] = h;
            }
        }
    }

    let min_h = grid.iter().copied().fold(f64::INFINITY, f64::min);
    let base_y = min_h - thickness.max(0.05);
    let mut m = MeshBuf::new(false);
    let pos_at = |iz: usize, ix: usize| -> Vec3 {
        let x = (ix as f64 / (c - 1) as f64 - 0.5) * width;
        let z = (0.5 - iz as f64 / (r - 1) as f64) * length;
        [x, grid[iz * c + ix], z]
    };

    // Top surface vertices with smooth finite-difference normals
    let mut top = vec![0u32; r * c];
    for iz in 0..r {
        for ix in 0..c {
            let p = pos_at(iz, ix);
            let pl = pos_at(iz, ix.saturating_sub(1));
            let pr = pos_at(iz, (ix + 1).min(c - 1));
            let pf = pos_at(iz.saturating_sub(1), ix);
            let pb = pos_at((iz + 1).min(r - 1), ix);
            let dx = v_sub(pr, pl);
            let dz = v_sub(pb, pf);
            let n = v_norm(v_cross(dx, dz));
            top[iz * c + ix] = m.push_v(p, n);
        }
    }
    for iz in 0..r - 1 {
        for ix in 0..c - 1 {
            let a = top[iz * c + ix];
            let b = top[iz * c + ix + 1];
            let d = top[(iz + 1) * c + ix];
            let e = top[(iz + 1) * c + ix + 1];
            m.push_tri(a, b, e);
            m.push_tri(a, e, d);
        }
    }
    // Solid skirt walls & flat bottom so the heightfield is watertight & casts shadows cleanly.
    let mut bot = vec![0u32; r * c];
    for iz in 0..r {
        for ix in 0..c {
            let p = pos_at(iz, ix);
            bot[iz * c + ix] = m.push_v([p[0], base_y, p[2]], [0.0, -1.0, 0.0]);
        }
    }
    for iz in 0..r - 1 {
        for ix in 0..c - 1 {
            let a = bot[iz * c + ix];
            let b = bot[iz * c + ix + 1];
            let d = bot[(iz + 1) * c + ix];
            let e = bot[(iz + 1) * c + ix + 1];
            m.push_tri(a, e, b);
            m.push_tri(a, d, e);
        }
    }
    // Front (+Z, iz = 0)
    for ix in 0..c - 1 {
        let p0 = pos_at(0, ix);
        let p1 = pos_at(0, ix + 1);
        m.push_quad(
            [[p0[0], base_y, p0[2]], [p1[0], base_y, p1[2]], p1, p0],
            [0.0, 0.0, 1.0],
        );
    }
    // Back (-Z, iz = r - 1)
    for ix in 0..c - 1 {
        let p0 = pos_at(r - 1, ix);
        let p1 = pos_at(r - 1, ix + 1);
        m.push_quad(
            [[p1[0], base_y, p1[2]], [p0[0], base_y, p0[2]], p0, p1],
            [0.0, 0.0, -1.0],
        );
    }
    // Left (-X, ix = 0)
    for iz in 0..r - 1 {
        let p0 = pos_at(iz, 0);
        let p1 = pos_at(iz + 1, 0);
        m.push_quad(
            [[p1[0], base_y, p1[2]], [p0[0], base_y, p0[2]], p0, p1],
            [-1.0, 0.0, 0.0],
        );
    }
    // Right (+X, ix = c - 1)
    for iz in 0..r - 1 {
        let p0 = pos_at(iz, c - 1);
        let p1 = pos_at(iz + 1, c - 1);
        m.push_quad(
            [[p0[0], base_y, p0[2]], [p1[0], base_y, p1[2]], p1, p0],
            [1.0, 0.0, 0.0],
        );
    }
    Ok(m)
}

fn gen_raw_mesh(vertices: &[[f64; 3]], indices: &[[u32; 3]]) -> Result<MeshBuf> {
    if vertices.is_empty() || indices.is_empty() {
        return Err(EngineError::msg(
            "raw mesh requires non-empty vertices and indices",
        ));
    }
    if indices.len() > MAX_SYNTH_TRIANGLES {
        return Err(EngineError::msg("raw mesh exceeds triangle limit"));
    }
    let n = vertices.len();
    let mut acc_n = vec![[0.0f64; 3]; n];
    for tri in indices {
        if tri.iter().any(|&i| (i as usize) >= n) {
            return Err(EngineError::msg("raw mesh triangle index out of bounds"));
        }
        let a = vertices[tri[0] as usize];
        let b = vertices[tri[1] as usize];
        let c = vertices[tri[2] as usize];
        let fnrm = v_cross(v_sub(b, a), v_sub(c, a));
        for &idx in tri {
            acc_n[idx as usize] = v_add(acc_n[idx as usize], fnrm);
        }
    }
    let mut m = MeshBuf::new(false);
    for (v, nrm) in vertices.iter().zip(&acc_n) {
        m.push_v(*v, *nrm);
    }
    for tri in indices {
        m.push_tri(tri[0], tri[1], tri[2]);
    }
    Ok(m)
}

// ---------------------------------------------------------------------------
// Smooth-CSG SDF evaluation + watertight Marching Tetrahedra iso-surface
// ---------------------------------------------------------------------------

fn smin(a: f64, b: f64, k: f64) -> f64 {
    if k <= 1e-9 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

fn smax(a: f64, b: f64, k: f64) -> f64 {
    -smin(-a, -b, k)
}

enum CompiledSdf {
    Box {
        half_inner: Vec3,
        radius: f64,
        pos: Vec3,
        q: [f64; 4],
    },
    Sphere {
        radius: f64,
        pos: Vec3,
    },
    Cylinder {
        radius: f64,
        half_h: f64,
        pos: Vec3,
        q: [f64; 4],
    },
    Capsule {
        a: Vec3,
        ba: Vec3,
        inv_ba2: f64,
        radius: f64,
    },
    Torus {
        major_radius: f64,
        minor_radius: f64,
        pos: Vec3,
        q: [f64; 4],
    },
    Cone {
        radius: f64,
        height: f64,
        pos: Vec3,
        q: [f64; 4],
    },
    Union(Vec<CompiledSdf>),
    SmoothUnion {
        k: f64,
        children: Vec<CompiledSdf>,
    },
    Subtract {
        base: Box<CompiledSdf>,
        cut: Box<CompiledSdf>,
    },
    SmoothSubtract {
        k: f64,
        base: Box<CompiledSdf>,
        cut: Box<CompiledSdf>,
    },
    Intersect {
        a: Box<CompiledSdf>,
        b: Box<CompiledSdf>,
    },
    SmoothIntersect {
        k: f64,
        a: Box<CompiledSdf>,
        b: Box<CompiledSdf>,
    },
}

impl CompiledSdf {
    fn compile(node: &SdfNode) -> Self {
        match node {
            SdfNode::Box {
                size,
                radius,
                pos,
                rot,
            } => {
                // Clamp rounding radius to the thinnest half-extent so `size` stays the exact outer extent.
                let min_half = 0.5 * size[0].min(size[1]).min(size[2]).max(0.0);
                let r = (*radius).clamp(0.0, min_half);
                let half_inner = [
                    (size[0] * 0.5 - r).max(0.0),
                    (size[1] * 0.5 - r).max(0.0),
                    (size[2] * 0.5 - r).max(0.0),
                ];
                Self::Box {
                    half_inner,
                    radius: r,
                    pos: *pos,
                    q: euler_deg_to_quat(*rot),
                }
            }
            SdfNode::Sphere { radius, pos } => Self::Sphere {
                radius: *radius,
                pos: *pos,
            },
            SdfNode::Cylinder {
                radius,
                height,
                pos,
                rot,
            } => Self::Cylinder {
                radius: *radius,
                half_h: height * 0.5,
                pos: *pos,
                q: euler_deg_to_quat(*rot),
            },
            SdfNode::Capsule { a, b, radius } => {
                let ba = v_sub(*b, *a);
                Self::Capsule {
                    a: *a,
                    ba,
                    inv_ba2: 1.0 / v_dot(ba, ba).max(1e-12),
                    radius: *radius,
                }
            }
            SdfNode::Torus {
                major_radius,
                minor_radius,
                pos,
                rot,
            } => Self::Torus {
                major_radius: *major_radius,
                minor_radius: *minor_radius,
                pos: *pos,
                q: euler_deg_to_quat(*rot),
            },
            SdfNode::Cone {
                radius,
                height,
                pos,
                rot,
            } => Self::Cone {
                radius: *radius,
                height: *height,
                pos: *pos,
                q: euler_deg_to_quat(*rot),
            },
            SdfNode::Union { children } => {
                Self::Union(children.iter().map(Self::compile).collect())
            }
            SdfNode::SmoothUnion { k, children } => Self::SmoothUnion {
                k: *k,
                children: children.iter().map(Self::compile).collect(),
            },
            SdfNode::Subtract { base, cut } => Self::Subtract {
                base: Box::new(Self::compile(base)),
                cut: Box::new(Self::compile(cut)),
            },
            SdfNode::SmoothSubtract { k, base, cut } => Self::SmoothSubtract {
                k: *k,
                base: Box::new(Self::compile(base)),
                cut: Box::new(Self::compile(cut)),
            },
            SdfNode::Intersect { a, b } => Self::Intersect {
                a: Box::new(Self::compile(a)),
                b: Box::new(Self::compile(b)),
            },
            SdfNode::SmoothIntersect { k, a, b } => Self::SmoothIntersect {
                k: *k,
                a: Box::new(Self::compile(a)),
                b: Box::new(Self::compile(b)),
            },
        }
    }

    fn eval(&self, p: Vec3) -> f64 {
        match self {
            Self::Box {
                half_inner,
                radius,
                pos,
                q,
            } => {
                let local = quat_inv_rot(*q, v_sub(p, *pos));
                let qq = [
                    local[0].abs() - half_inner[0],
                    local[1].abs() - half_inner[1],
                    local[2].abs() - half_inner[2],
                ];
                let outside = v_len([qq[0].max(0.0), qq[1].max(0.0), qq[2].max(0.0)]);
                let inside = qq[0].max(qq[1].max(qq[2])).min(0.0);
                outside + inside - *radius
            }
            Self::Sphere { radius, pos } => v_len(v_sub(p, *pos)) - *radius,
            Self::Cylinder {
                radius,
                half_h,
                pos,
                q,
            } => {
                let local = quat_inv_rot(*q, v_sub(p, *pos));
                let d = [local[0].hypot(local[2]) - *radius, local[1].abs() - *half_h];
                d[0].max(d[1]).min(0.0) + d[0].max(0.0).hypot(d[1].max(0.0))
            }
            Self::Capsule {
                a,
                ba,
                inv_ba2,
                radius,
            } => {
                let pa = v_sub(p, *a);
                let h = (v_dot(pa, *ba) * *inv_ba2).clamp(0.0, 1.0);
                v_len(v_sub(pa, v_mul(*ba, h))) - *radius
            }
            Self::Torus {
                major_radius,
                minor_radius,
                pos,
                q,
            } => {
                let local = quat_inv_rot(*q, v_sub(p, *pos));
                let qq = [local[0].hypot(local[2]) - *major_radius, local[1]];
                qq[0].hypot(qq[1]) - *minor_radius
            }
            Self::Cone {
                radius,
                height,
                pos,
                q,
            } => {
                let local = quat_inv_rot(*q, v_sub(p, *pos));
                let hy = height * 0.5;
                let qq = [local[0].hypot(local[2]), local[1] - hy];
                let tip = [*radius, -*height];
                let t = (qq[0] * tip[0] + qq[1] * tip[1])
                    / (tip[0] * tip[0] + tip[1] * tip[1]).max(1e-12);
                let tc = t.clamp(0.0, 1.0);
                let a = [qq[0] - tip[0] * tc, qq[1] - tip[1] * tc];
                let b = [
                    qq[0] - tip[0] * (qq[0] / tip[0].max(1e-12)).clamp(0.0, 1.0),
                    qq[1] - tip[1],
                ];
                let k = tip[1].signum();
                let d = (a[0] * a[0] + a[1] * a[1]).min(b[0] * b[0] + b[1] * b[1]);
                let s = (k * (qq[0] * tip[1] - qq[1] * tip[0])).max(k * (qq[1] - tip[1]));
                d.sqrt() * s.signum()
            }
            Self::Union(children) => children
                .iter()
                .map(|c| c.eval(p))
                .fold(f64::INFINITY, f64::min),
            Self::SmoothUnion { k, children } => {
                if children.is_empty() {
                    return f64::INFINITY;
                }
                if *k <= 1e-9 || children.len() == 1 {
                    return children
                        .iter()
                        .map(|c| c.eval(p))
                        .fold(f64::INFINITY, f64::min);
                }
                if children.len() == 2 {
                    return smin(children[0].eval(p), children[1].eval(p), *k);
                }
                // Strictly associative, order-independent C^inf Log-Sum-Exp smooth min with
                // alpha = 4*ln(2)/k matching binary quadratic `smin` blend depth `k/4`.
                let alpha = (4.0 * std::f64::consts::LN_2) / *k;
                let mut vals = Vec::with_capacity(children.len());
                let mut m = f64::INFINITY;
                for c in children {
                    let v = c.eval(p);
                    if v < m {
                        m = v;
                    }
                    vals.push(v);
                }
                if !m.is_finite() {
                    return m;
                }
                let mut sum = 0.0;
                for v in vals {
                    sum += (-alpha * (v - m)).exp();
                }
                m - sum.ln() / alpha
            }
            Self::Subtract { base, cut } => base.eval(p).max(-cut.eval(p)),
            Self::SmoothSubtract { k, base, cut } => smax(base.eval(p), -cut.eval(p), *k),
            Self::Intersect { a, b } => a.eval(p).max(b.eval(p)),
            Self::SmoothIntersect { k, a, b } => smax(a.eval(p), b.eval(p), *k),
        }
    }

    fn normal(&self, p: Vec3, eps: f64) -> Vec3 {
        let gx = self.eval([p[0] + eps, p[1], p[2]]) - self.eval([p[0] - eps, p[1], p[2]]);
        let gy = self.eval([p[0], p[1] + eps, p[2]]) - self.eval([p[0], p[1] - eps, p[2]]);
        let gz = self.eval([p[0], p[1], p[2] + eps]) - self.eval([p[0], p[1], p[2] - eps]);
        v_norm([gx, gy, gz])
    }
}

/// Kuhn 6-tetrahedra decomposition of the unit cube (consistent across shared cube faces,
/// guaranteeing a topologically watertight manifold surface with zero ambiguous cases).
const KUHN_TETS: [[usize; 4]; 6] = [
    [0, 1, 3, 7],
    [0, 1, 5, 7],
    [0, 2, 3, 7],
    [0, 2, 6, 7],
    [0, 4, 5, 7],
    [0, 4, 6, 7],
];

/// Extract the zero iso-surface of an arbitrary Smooth-CSG SDF tree via Marching Tetrahedra.
fn gen_sdf(node: &SdfNode, bounds: [[f64; 3]; 2], resolution: usize) -> Result<MeshBuf> {
    let bmin = bounds[0];
    let bmax = bounds[1];
    for ax in 0..3 {
        if !(bmax[ax] > bmin[ax] && bmin[ax].is_finite() && bmax[ax].is_finite()) {
            return Err(EngineError::msg(
                "sdf bounds require finite min < max on all 3 axes",
            ));
        }
    }
    let compiled = CompiledSdf::compile(node);
    let res = resolution.clamp(8, MAX_SDF_RES);
    let n = res + 1;
    let dx = (bmax[0] - bmin[0]) / res as f64;
    let dy = (bmax[1] - bmin[1]) / res as f64;
    let dz = (bmax[2] - bmin[2]) / res as f64;
    let eps = dx.min(dy).min(dz) * 0.25;

    let mut field = vec![0.0f64; n * n * n];
    let idx3 = |ix: usize, iy: usize, iz: usize| (iz * n + iy) * n + ix;
    {
        use rayon::prelude::*;
        field
            .par_chunks_mut(n * n)
            .enumerate()
            .for_each(|(iz, slice)| {
                let z = bmin[2] + iz as f64 * dz;
                for iy in 0..n {
                    let y = bmin[1] + iy as f64 * dy;
                    let row = iy * n;
                    for ix in 0..n {
                        let x = bmin[0] + ix as f64 * dx;
                        // Slightly perturb exact zero so vertices never sit identically on the iso-level.
                        let v = compiled.eval([x, y, z]);
                        slice[row + ix] = if v.abs() < 1e-11 { 1e-11 } else { v };
                    }
                }
            });
    }

    let mut m = MeshBuf::new(false);
    let mut edge_cache: HashMap<(usize, usize), u32> = HashMap::new();

    let pos_of = |g: usize| -> Vec3 {
        let iz = g / (n * n);
        let rem = g % (n * n);
        let iy = rem / n;
        let ix = rem % n;
        [
            bmin[0] + ix as f64 * dx,
            bmin[1] + iy as f64 * dy,
            bmin[2] + iz as f64 * dz,
        ]
    };

    let mut interp_vert = |ga: usize, gb: usize, m: &mut MeshBuf| -> u32 {
        let key = if ga < gb { (ga, gb) } else { (gb, ga) };
        if let Some(&v) = edge_cache.get(&key) {
            return v;
        }
        let va = field[ga];
        let vb = field[gb];
        let mut t = (va / (va - vb)).clamp(0.0, 1.0);
        let pa = pos_of(ga);
        let pb = pos_of(gb);
        // 2-step secant/bisection root polish along the grid edge for sub-voxel iso-surface accuracy.
        let mut t_lo = 0.0;
        let mut t_hi = 1.0;
        let mut f_lo = va;
        let mut f_hi = vb;
        for _ in 0..2 {
            let p_mid = [
                pa[0] + t * (pb[0] - pa[0]),
                pa[1] + t * (pb[1] - pa[1]),
                pa[2] + t * (pb[2] - pa[2]),
            ];
            let fm = compiled.eval(p_mid);
            if fm.abs() < 1e-9 {
                break;
            }
            if (fm > 0.0) == (f_lo > 0.0) {
                t_lo = t;
                f_lo = fm;
            } else {
                t_hi = t;
                f_hi = fm;
            }
            let denom = f_lo - f_hi;
            t = if denom.abs() > 1e-12 {
                (t_lo + (t_hi - t_lo) * (f_lo / denom)).clamp(t_lo, t_hi)
            } else {
                0.5 * (t_lo + t_hi)
            };
        }
        let p = [
            pa[0] + t * (pb[0] - pa[0]),
            pa[1] + t * (pb[1] - pa[1]),
            pa[2] + t * (pb[2] - pa[2]),
        ];
        let nrm = compiled.normal(p, eps);
        let id = m.push_v(p, nrm);
        edge_cache.insert(key, id);
        id
    };

    // Emit triangle oriented outward along the SDF gradient.
    let emit_oriented = |m: &mut MeshBuf, a: u32, b: u32, c: u32| {
        let pa = m.positions[a as usize];
        let pb = m.positions[b as usize];
        let pc = m.positions[c as usize];
        let pa = [f64::from(pa[0]), f64::from(pa[1]), f64::from(pa[2])];
        let pb = [f64::from(pb[0]), f64::from(pb[1]), f64::from(pb[2])];
        let pc = [f64::from(pc[0]), f64::from(pc[1]), f64::from(pc[2])];
        let tri_n = v_cross(v_sub(pb, pa), v_sub(pc, pa));
        let na = m.normals[a as usize];
        let nb = m.normals[b as usize];
        let nc = m.normals[c as usize];
        let avg_n = [
            f64::from(na[0] + nb[0] + nc[0]),
            f64::from(na[1] + nb[1] + nc[1]),
            f64::from(na[2] + nb[2] + nc[2]),
        ];
        if v_dot(tri_n, avg_n) >= 0.0 {
            m.push_tri(a, b, c);
        } else {
            m.push_tri(a, c, b);
        }
    };

    for iz in 0..res {
        for iy in 0..res {
            for ix in 0..res {
                let c = [
                    idx3(ix, iy, iz),
                    idx3(ix + 1, iy, iz),
                    idx3(ix, iy + 1, iz),
                    idx3(ix + 1, iy + 1, iz),
                    idx3(ix, iy, iz + 1),
                    idx3(ix + 1, iy, iz + 1),
                    idx3(ix, iy + 1, iz + 1),
                    idx3(ix + 1, iy + 1, iz + 1),
                ];
                // Quick reject when all 8 corners have the same sign.
                let first_neg = field[c[0]] < 0.0;
                if c[1..].iter().all(|&g| (field[g] < 0.0) == first_neg) {
                    continue;
                }
                for tet in &KUHN_TETS {
                    let g = [c[tet[0]], c[tet[1]], c[tet[2]], c[tet[3]]];
                    let mut inside = [0usize; 4];
                    let mut outside = [0usize; 4];
                    let (mut ni, mut no) = (0usize, 0usize);
                    for &gv in &g {
                        if field[gv] < 0.0 {
                            inside[ni] = gv;
                            ni += 1;
                        } else {
                            outside[no] = gv;
                            no += 1;
                        }
                    }
                    match (ni, no) {
                        (1, 3) => {
                            let v0 = interp_vert(inside[0], outside[0], &mut m);
                            let v1 = interp_vert(inside[0], outside[1], &mut m);
                            let v2 = interp_vert(inside[0], outside[2], &mut m);
                            emit_oriented(&mut m, v0, v1, v2);
                        }
                        (3, 1) => {
                            let v0 = interp_vert(outside[0], inside[0], &mut m);
                            let v1 = interp_vert(outside[0], inside[1], &mut m);
                            let v2 = interp_vert(outside[0], inside[2], &mut m);
                            emit_oriented(&mut m, v0, v1, v2);
                        }
                        (2, 2) => {
                            let v00 = interp_vert(inside[0], outside[0], &mut m);
                            let v01 = interp_vert(inside[0], outside[1], &mut m);
                            let v10 = interp_vert(inside[1], outside[0], &mut m);
                            let v11 = interp_vert(inside[1], outside[1], &mut m);
                            emit_oriented(&mut m, v00, v01, v11);
                            emit_oriented(&mut m, v00, v11, v10);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if m.indices.is_empty() {
        return Err(EngineError::msg(
            "sdf produced no triangles inside `bounds`; expand `bounds` or check primitive positions",
        ));
    }
    Ok(m)
}

// ---------------------------------------------------------------------------
// Parametric 17-joint Articulated Skinned Humanoid Rig
// ---------------------------------------------------------------------------

/// Canonical 17-joint humanoid skeleton names recognized by Kerf's `gltf::bone_groups`.
pub const HUMANOID_JOINTS: [&str; 17] = [
    "pelvis",
    "spine",
    "chest",
    "neck",
    "head",
    "arm_upper_l",
    "arm_lower_l",
    "hand_l",
    "arm_upper_r",
    "arm_lower_r",
    "hand_r",
    "leg_upper_l",
    "leg_lower_l",
    "foot_l",
    "leg_upper_r",
    "leg_lower_r",
    "foot_r",
];

/// Every semantic humanoid pose supported by `pose=` / `preset=` in `Step::Synth`.
pub const KNOWN_HUMANOID_POSES: &[&str] = &[
    "stand",
    "relaxed",
    "peace",
    "hands_on_hips",
    "sit_chair",
    "cheer",
    "arms_crossed",
    "shy",
    "fidget",
    "think",
    "present",
    "welcome",
    "bow",
    "salute",
    "victory",
    "jump",
    "sit",
    "sitting",
    "crouch",
    "squat",
    "wave",
    "reach",
    "point",
    "walk",
    "run",
    "tpose",
];

/// Validate a semantic pose name or Lie-algebra blend expression (`peace+bow:0.3`),
/// returning a `did you mean` suggestion on unknown pose identifiers.
pub(crate) fn validate_humanoid_pose_expr(expr: &str) -> std::result::Result<(), String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("empty pose name".to_owned());
    }
    for term in trimmed.split('+') {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let (name, weight_opt) = match term.split_once(':') {
            Some((n, w)) => (n.trim(), Some(w.trim())),
            None => (term, None),
        };
        if let Some(w_str) = weight_opt {
            let w: f64 = w_str
                .parse()
                .map_err(|_| format!("invalid pose blend weight `{w_str}` in `{expr}`"))?;
            if !w.is_finite() || !(0.0..=2.0).contains(&w) {
                return Err(format!(
                    "pose blend weight `{w}` out of range 0..2 in `{expr}`"
                ));
            }
        }
        let low = name.to_ascii_lowercase();
        if !KNOWN_HUMANOID_POSES.contains(&low.as_str()) {
            let hint =
                kerf_model::catalog::suggest_param(&low, KNOWN_HUMANOID_POSES.iter().copied())
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
            return Err(format!(
                "unknown humanoid pose `{name}`{hint} (known: {})",
                KNOWN_HUMANOID_POSES.join(", ")
            ));
        }
    }
    Ok(())
}

/// Optional default root offset for grounded semantic poses such as `sit_chair`.
/// Accumulates weighted offsets across additive blends (`peace+sit_chair:0.5`).
pub(crate) fn humanoid_preset_root_offset(expr: &str) -> Option<[f64; 3]> {
    let mut sum = [0.0f64; 3];
    let mut any = false;
    for term in expr.split('+') {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let (name_raw, weight) = match term.split_once(':') {
            Some((n, w)) => (n.trim(), w.trim().parse::<f64>().unwrap_or(1.0)),
            None => (term, 1.0),
        };
        let off = match name_raw.to_ascii_lowercase().as_str() {
            "sit_chair" => Some([0.0, -0.22, 0.0]),
            "crouch" | "squat" => Some([0.0, -0.28, 0.0]),
            "jump" => Some([0.0, 0.24, 0.0]),
            _ => None,
        };
        if let Some(o) = off {
            sum[0] += o[0] * weight;
            sum[1] += o[1] * weight;
            sum[2] += o[2] * weight;
            any = true;
        }
    }
    any.then_some(sum)
}

fn single_humanoid_preset_pose(name: &str) -> BTreeMap<String, [f64; 3]> {
    let mut p = BTreeMap::new();
    match name.trim().to_ascii_lowercase().as_str() {
        "sit" | "sitting" => {
            p.insert("leg_upper_l".into(), [-88.0, 0.0, 4.0]);
            p.insert("leg_upper_r".into(), [-88.0, 0.0, -4.0]);
            p.insert("leg_lower_l".into(), [88.0, 0.0, 0.0]);
            p.insert("leg_lower_r".into(), [88.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [-25.0, 0.0, 12.0]);
            p.insert("arm_upper_r".into(), [-25.0, 0.0, -12.0]);
            p.insert("arm_lower_l".into(), [-55.0, 0.0, 0.0]);
            p.insert("arm_lower_r".into(), [-55.0, 0.0, 0.0]);
        }
        "sit_chair" => {
            p.insert("spine".into(), [4.0, 0.0, 0.0]);
            p.insert("leg_upper_l".into(), [-86.0, 0.0, 3.0]);
            p.insert("leg_upper_r".into(), [-86.0, 0.0, -3.0]);
            p.insert("leg_lower_l".into(), [86.0, 0.0, 0.0]);
            p.insert("leg_lower_r".into(), [86.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [-22.0, 0.0, 10.0]);
            p.insert("arm_upper_r".into(), [-22.0, 0.0, -10.0]);
            p.insert("arm_lower_l".into(), [-48.0, 0.0, -10.0]);
            p.insert("arm_lower_r".into(), [-48.0, 0.0, 10.0]);
        }
        "peace" => {
            p.insert("spine".into(), [0.0, -6.0, 3.0]);
            p.insert("head".into(), [-4.0, 8.0, -8.0]);
            // Right arm raised up & slightly out (`rx < -90` flips Z sign), forearm angled gracefully.
            p.insert("arm_upper_r".into(), [-122.0, 0.0, -24.0]);
            p.insert("arm_lower_r".into(), [-46.0, 0.0, 18.0]);
            // Left arm relaxed slightly out to hip (`-Z` abducts hanging left arm outward).
            p.insert("arm_upper_l".into(), [6.0, 0.0, -22.0]);
            p.insert("arm_lower_l".into(), [-30.0, 0.0, 26.0]);
        }
        "hands_on_hips" => {
            p.insert("chest".into(), [-4.0, 0.0, 0.0]);
            p.insert("head".into(), [-3.0, 0.0, 4.0]);
            // Hanging arms: `-Z` abducts left upper arm outward, `+Z` bends left forearm back to hip;
            // mirrored symmetrically (`+Z` out, `-Z` in) on the right arm.
            p.insert("arm_upper_l".into(), [8.0, 0.0, -44.0]);
            p.insert("arm_lower_l".into(), [-24.0, 0.0, 68.0]);
            p.insert("arm_upper_r".into(), [8.0, 0.0, 44.0]);
            p.insert("arm_lower_r".into(), [-24.0, 0.0, -68.0]);
            p.insert("leg_upper_l".into(), [0.0, 0.0, -5.0]);
            p.insert("leg_upper_r".into(), [0.0, 0.0, 5.0]);
        }
        "cheer" => {
            p.insert("spine".into(), [-8.0, 0.0, 0.0]);
            p.insert("head".into(), [-8.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [-148.0, 0.0, 28.0]);
            p.insert("arm_lower_l".into(), [-24.0, 0.0, -10.0]);
            p.insert("arm_upper_r".into(), [-148.0, 0.0, -28.0]);
            p.insert("arm_lower_r".into(), [-24.0, 0.0, 10.0]);
        }
        "arms_crossed" => {
            p.insert("spine".into(), [2.0, 6.0, 0.0]);
            p.insert("head".into(), [0.0, -6.0, 3.0]);
            p.insert("arm_upper_l".into(), [-36.0, 0.0, -14.0]);
            p.insert("arm_lower_l".into(), [-64.0, 0.0, 62.0]);
            p.insert("arm_upper_r".into(), [-32.0, 0.0, 14.0]);
            p.insert("arm_lower_r".into(), [-68.0, 0.0, -62.0]);
        }
        "shy" | "fidget" => {
            p.insert("spine".into(), [6.0, 0.0, -3.0]);
            p.insert("head".into(), [8.0, -10.0, 10.0]);
            p.insert("arm_upper_l".into(), [-32.0, 0.0, -8.0]);
            p.insert("arm_lower_l".into(), [-64.0, 0.0, 38.0]);
            p.insert("arm_upper_r".into(), [-32.0, 0.0, 8.0]);
            p.insert("arm_lower_r".into(), [-64.0, 0.0, -38.0]);
            p.insert("leg_upper_l".into(), [0.0, 6.0, 2.0]);
            p.insert("leg_upper_r".into(), [0.0, -6.0, -2.0]);
        }
        "think" => {
            p.insert("head".into(), [6.0, -8.0, 8.0]);
            p.insert("arm_upper_l".into(), [-30.0, 0.0, -12.0]);
            p.insert("arm_lower_l".into(), [-60.0, 0.0, 56.0]);
            p.insert("arm_upper_r".into(), [-58.0, 0.0, 12.0]);
            p.insert("arm_lower_r".into(), [-96.0, 0.0, -28.0]);
        }
        "present" | "welcome" => {
            p.insert("spine".into(), [-4.0, 0.0, 0.0]);
            p.insert("head".into(), [-3.0, 0.0, 3.0]);
            p.insert("arm_upper_l".into(), [-42.0, 0.0, -36.0]);
            p.insert("arm_lower_l".into(), [-28.0, 0.0, -10.0]);
            p.insert("arm_upper_r".into(), [-42.0, 0.0, 36.0]);
            p.insert("arm_lower_r".into(), [-28.0, 0.0, 10.0]);
        }
        "bow" => {
            p.insert("spine".into(), [32.0, 0.0, 0.0]);
            p.insert("chest".into(), [16.0, 0.0, 0.0]);
            p.insert("head".into(), [14.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [16.0, 0.0, 6.0]);
            p.insert("arm_upper_r".into(), [16.0, 0.0, -6.0]);
            p.insert("arm_lower_l".into(), [-10.0, 0.0, 0.0]);
            p.insert("arm_lower_r".into(), [-10.0, 0.0, 0.0]);
        }
        "salute" => {
            p.insert("chest".into(), [-4.0, 0.0, 0.0]);
            p.insert("arm_upper_r".into(), [-92.0, 0.0, -48.0]);
            p.insert("arm_lower_r".into(), [-108.0, 0.0, 34.0]);
            p.insert("arm_upper_l".into(), [4.0, 0.0, 6.0]);
            p.insert("arm_lower_l".into(), [-10.0, 0.0, 0.0]);
        }
        "victory" => {
            p.insert("spine".into(), [-6.0, -8.0, 4.0]);
            p.insert("head".into(), [-6.0, 6.0, -6.0]);
            p.insert("arm_upper_r".into(), [-156.0, 0.0, -18.0]);
            p.insert("arm_lower_r".into(), [-16.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [12.0, 0.0, 44.0]);
            p.insert("arm_lower_l".into(), [-52.0, 0.0, -54.0]);
        }
        "jump" => {
            p.insert("spine".into(), [-8.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [-128.0, 0.0, 42.0]);
            p.insert("arm_lower_l".into(), [-32.0, 0.0, 0.0]);
            p.insert("arm_upper_r".into(), [-128.0, 0.0, -42.0]);
            p.insert("arm_lower_r".into(), [-32.0, 0.0, 0.0]);
            p.insert("leg_upper_l".into(), [-54.0, 0.0, 10.0]);
            p.insert("leg_lower_l".into(), [76.0, 0.0, 0.0]);
            p.insert("leg_upper_r".into(), [-34.0, 0.0, -10.0]);
            p.insert("leg_lower_r".into(), [58.0, 0.0, 0.0]);
        }
        "crouch" | "squat" => {
            p.insert("spine".into(), [20.0, 0.0, 0.0]);
            p.insert("leg_upper_l".into(), [-65.0, 0.0, 8.0]);
            p.insert("leg_upper_r".into(), [-65.0, 0.0, -8.0]);
            p.insert("leg_lower_l".into(), [110.0, 0.0, 0.0]);
            p.insert("leg_lower_r".into(), [110.0, 0.0, 0.0]);
            p.insert("foot_l".into(), [-45.0, 0.0, 0.0]);
            p.insert("foot_r".into(), [-45.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [-35.0, 0.0, 15.0]);
            p.insert("arm_upper_r".into(), [-35.0, 0.0, -15.0]);
            p.insert("arm_lower_l".into(), [-60.0, 0.0, 0.0]);
            p.insert("arm_lower_r".into(), [-60.0, 0.0, 0.0]);
        }
        "wave" => {
            p.insert("arm_upper_r".into(), [-145.0, 0.0, -25.0]);
            p.insert("arm_lower_r".into(), [-35.0, 0.0, -20.0]);
            p.insert("arm_upper_l".into(), [5.0, 0.0, 10.0]);
            p.insert("head".into(), [0.0, -10.0, 5.0]);
        }
        "reach" | "point" => {
            p.insert("spine".into(), [8.0, -10.0, 0.0]);
            p.insert("arm_upper_r".into(), [-88.0, 0.0, -6.0]);
            p.insert("arm_lower_r".into(), [-8.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [10.0, 0.0, 10.0]);
        }
        "walk" => {
            p.insert("leg_upper_l".into(), [-26.0, 0.0, 0.0]);
            p.insert("leg_lower_l".into(), [14.0, 0.0, 0.0]);
            p.insert("leg_upper_r".into(), [22.0, 0.0, 0.0]);
            p.insert("leg_lower_r".into(), [28.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [20.0, 0.0, 8.0]);
            p.insert("arm_lower_l".into(), [-22.0, 0.0, 0.0]);
            p.insert("arm_upper_r".into(), [-24.0, 0.0, -8.0]);
            p.insert("arm_lower_r".into(), [-30.0, 0.0, 0.0]);
        }
        "run" => {
            p.insert("spine".into(), [14.0, 0.0, 0.0]);
            p.insert("leg_upper_l".into(), [-48.0, 0.0, 0.0]);
            p.insert("leg_lower_l".into(), [38.0, 0.0, 0.0]);
            p.insert("leg_upper_r".into(), [35.0, 0.0, 0.0]);
            p.insert("leg_lower_r".into(), [68.0, 0.0, 0.0]);
            p.insert("arm_upper_l".into(), [38.0, 0.0, 10.0]);
            p.insert("arm_lower_l".into(), [-78.0, 0.0, 0.0]);
            p.insert("arm_upper_r".into(), [-45.0, 0.0, -10.0]);
            p.insert("arm_lower_r".into(), [-85.0, 0.0, 0.0]);
        }
        "tpose" => {
            p.insert("arm_upper_l".into(), [0.0, 0.0, 88.0]);
            p.insert("arm_upper_r".into(), [0.0, 0.0, -88.0]);
        }
        _ => {
            // Natural relaxed stand
            p.insert("arm_upper_l".into(), [4.0, 0.0, 8.0]);
            p.insert("arm_upper_r".into(), [4.0, 0.0, -8.0]);
            p.insert("arm_lower_l".into(), [-12.0, 0.0, 0.0]);
            p.insert("arm_lower_r".into(), [-12.0, 0.0, 0.0]);
        }
    }
    p
}

/// Resolve a semantic pose name or Lie-algebra tangent blend expression (`peace+bow:0.3`,
/// `cheer:0.6+hands_on_hips:0.4`) into per-joint Euler angles in degrees.
pub(crate) fn humanoid_preset_pose(spec: &str) -> BTreeMap<String, [f64; 3]> {
    if !spec.contains('+') && !spec.contains(':') {
        return single_humanoid_preset_pose(spec);
    }
    let mut terms: Vec<(BTreeMap<String, [f64; 3]>, f64)> = Vec::new();
    for raw in spec.split('+') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (name, weight) = match raw.split_once(':') {
            Some((n, w)) => (
                n.trim(),
                w.trim().parse::<f64>().unwrap_or(1.0).clamp(0.0, 2.0),
            ),
            None => (raw, 1.0),
        };
        terms.push((single_humanoid_preset_pose(name), weight));
    }
    if terms.is_empty() {
        return single_humanoid_preset_pose("stand");
    }
    // Blend in the Lie algebra $\mathfrak{so}(3)$ so arbitrary pose combinations stay gimbal-free.
    let mut out = BTreeMap::new();
    for joint in HUMANOID_JOINTS {
        let mut omega = [0.0_f64; 3];
        let mut touched = false;
        let mut w_sum = 0.0_f64;
        for (pose, w) in &terms {
            if let Some(&deg) = pose.get(joint) {
                let log_q = quat_log_so3(euler_deg_to_quat(deg));
                omega[0] += w * log_q[0];
                omega[1] += w * log_q[1];
                omega[2] += w * log_q[2];
                w_sum += *w;
                touched = true;
            }
        }
        if touched {
            let norm = if w_sum > 1.0 { 1.0 / w_sum } else { 1.0 };
            let q = quat_exp_so3([omega[0] * norm, omega[1] * norm, omega[2] * norm]);
            out.insert(joint.to_owned(), quat_to_euler_deg(q));
        }
    }
    out
}

/// Append a smooth tapered capsule segment between `p0` and `p1` skinned rigidly to `joint_idx`.
fn append_skinned_limb(
    m: &mut MeshBuf,
    p0: Vec3,
    p1: Vec3,
    r0: f64,
    r1: f64,
    joint_idx: u16,
    segs: usize,
) {
    let axis = v_sub(p1, p0);
    let len = v_len(axis);
    if len < 1e-6 {
        return;
    }
    let dir = v_mul(axis, 1.0 / len);
    let ref_v = if dir[0].abs() < 0.85 {
        [1.0, 0.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let u = v_norm(v_cross(ref_v, dir));
    let v = v_norm(v_cross(dir, u));
    let j = [joint_idx, 0, 0, 0];
    let w = [1.0f32, 0.0, 0.0, 0.0];

    // 5 axial rings: bottom cap pole, bottom shoulder, mid, top shoulder, top cap pole.
    let rings_spec: [(f64, f64, f64); 5] = [
        (-r0 * 0.75, 0.0, -1.0),
        (0.0, r0, -0.25),
        (len * 0.5, (r0 + r1) * 0.52, 0.0),
        (len, r1, 0.25),
        (len + r1 * 0.75, 0.0, 1.0),
    ];

    let bot_pole = m.push_v_skin(
        v_add(p0, v_mul(dir, rings_spec[0].0)),
        v_mul(dir, -1.0),
        j,
        w,
    );
    let top_pole = m.push_v_skin(v_add(p0, v_mul(dir, rings_spec[4].0)), dir, j, w);
    let mut rings: Vec<Vec<u32>> = Vec::with_capacity(3);
    for &(along, rad, tilt) in &rings_spec[1..4] {
        let center = v_add(p0, v_mul(dir, along));
        let mut ring = Vec::with_capacity(segs);
        for a in 0..segs {
            let th = TAU * (a as f64) / (segs as f64);
            let (st, ct) = th.sin_cos();
            let radial = v_add(v_mul(u, ct), v_mul(v, st));
            let pos = v_add(center, v_mul(radial, rad));
            let nrm = v_norm(v_add(radial, v_mul(dir, tilt)));
            ring.push(m.push_v_skin(pos, nrm, j, w));
        }
        rings.push(ring);
    }
    for a in 0..segs {
        let next = (a + 1) % segs;
        m.push_tri(bot_pole, rings[0][next], rings[0][a]);
    }
    for ri in 0..2 {
        for a in 0..segs {
            let next = (a + 1) % segs;
            m.push_tri(rings[ri][a], rings[ri][next], rings[ri + 1][next]);
            m.push_tri(rings[ri][a], rings[ri + 1][next], rings[ri + 1][a]);
        }
    }
    for a in 0..segs {
        let next = (a + 1) % segs;
        m.push_tri(top_pole, rings[2][a], rings[2][next]);
    }
}

/// Append a smooth ellipsoid centered at `center` with half-extents `radii` skinned to `joint_idx`.
fn append_skinned_ellipsoid(
    m: &mut MeshBuf,
    center: Vec3,
    radii: Vec3,
    joint_idx: u16,
    segs: usize,
) {
    let bands = (segs / 2).clamp(6, 16);
    let j = [joint_idx, 0, 0, 0];
    let w = [1.0f32, 0.0, 0.0, 0.0];
    let top = m.push_v_skin(v_add(center, [0.0, radii[1], 0.0]), [0.0, 1.0, 0.0], j, w);
    let bot = m.push_v_skin(v_add(center, [0.0, -radii[1], 0.0]), [0.0, -1.0, 0.0], j, w);
    let mut rings = Vec::with_capacity(bands - 1);
    for b in 1..bands {
        let phi = PI * (b as f64) / (bands as f64);
        let (sp, cp) = phi.sin_cos();
        let mut ring = Vec::with_capacity(segs);
        for a in 0..segs {
            let th = TAU * (a as f64) / (segs as f64);
            let (st, ct) = th.sin_cos();
            let d = [sp * st, cp, sp * ct];
            let p = [
                center[0] + d[0] * radii[0],
                center[1] + d[1] * radii[1],
                center[2] + d[2] * radii[2],
            ];
            let n = [d[0] / radii[0], d[1] / radii[1], d[2] / radii[2]];
            ring.push(m.push_v_skin(p, n, j, w));
        }
        rings.push(ring);
    }
    for a in 0..segs {
        let next = (a + 1) % segs;
        m.push_tri(top, rings[0][a], rings[0][next]);
    }
    for b in 0..rings.len().saturating_sub(1) {
        for a in 0..segs {
            let next = (a + 1) % segs;
            m.push_tri(rings[b][a], rings[b + 1][a], rings[b + 1][next]);
            m.push_tri(rings[b][a], rings[b + 1][next], rings[b][next]);
        }
    }
    if let Some(last) = rings.last() {
        for a in 0..segs {
            let next = (a + 1) % segs;
            m.push_tri(bot, last[next], last[a]);
        }
    }
}

fn compile_humanoid_keyframes(
    keyframes_spec: &[HumanoidKeyframeSpec],
    rest_pose: &BTreeMap<String, [f64; 3]>,
    base_root_t: [f32; 3],
    transform: &Trs,
) -> Vec<RigKeyframe> {
    let mut keyframes = Vec::new();
    if keyframes_spec.is_empty() {
        return keyframes;
    }
    let mut sorted: Vec<&HumanoidKeyframeSpec> = keyframes_spec.iter().collect();
    sorted.sort_by(|a, b| a.time.total_cmp(&b.time));
    for kf in sorted {
        let mut kpose = kf
            .preset
            .as_deref()
            .map(humanoid_preset_pose)
            .unwrap_or_default();
        for (k, v) in &kf.pose {
            kpose.insert(k.to_ascii_lowercase(), *v);
        }
        let mut rotations = BTreeMap::new();
        for (idx, &name) in HUMANOID_JOINTS.iter().enumerate() {
            let q = kpose
                .get(name)
                .or_else(|| rest_pose.get(name))
                .map_or([0.0, 0.0, 0.0, 1.0], |&deg| euler_deg_to_quat(deg));
            let fq = if idx == 0 {
                quat_mul(transform.q, q)
            } else {
                q
            };
            rotations.insert(
                idx,
                [fq[0] as f32, fq[1] as f32, fq[2] as f32, fq[3] as f32],
            );
        }
        let root_translation = kf.root_pos.map(|rp| {
            [
                base_root_t[0] + rp[0] as f32,
                base_root_t[1] + rp[1] as f32,
                base_root_t[2] + rp[2] as f32,
            ]
        });
        let step = kf
            .interpolation
            .as_deref()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("step"));
        keyframes.push(RigKeyframe {
            time: kf.time.max(0.0) as f32,
            root_translation,
            rotations,
            visible: kf.visible.clone(),
            step,
        });
    }
    keyframes
}

/// Resolve a humanoid joint's semantic color from `colors` (checking joint name, then region
/// aliases `"head"`/`"skin"`, `"torso"`, `"arms"`, `"hands"`, `"legs"`, `"feet"`, then fallback).
fn humanoid_joint_color(
    joint_idx: u16,
    colors: &BTreeMap<String, String>,
    fallback: [f32; 3],
) -> (&'static str, [f32; 3]) {
    let name = HUMANOID_JOINTS
        .get(joint_idx as usize)
        .copied()
        .unwrap_or("body");
    let region: &[&str] = match joint_idx {
        0..=2 => &["torso", "body"],
        3 | 4 => &["head", "skin"],
        5 | 6 | 8 | 9 => &["arms", "sleeves", "torso"],
        7 | 10 => &["hands", "skin"],
        11 | 12 | 14 | 15 => &["legs"],
        13 | 16 => &["feet", "shoes"],
        _ => &["body"],
    };
    let lookup = |key: &str| {
        colors
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .map(|(_, v)| parse_hex_color(Some(v.as_str())))
    };
    if let Some(c) = lookup(name) {
        return (name, c);
    }
    for &alias in region {
        if let Some(c) = lookup(alias) {
            return (alias, c);
        }
    }
    ("body", fallback)
}

/// Split a skinned humanoid [`MeshBuf`] into multi-material skinned [`TriPart`]s by region color.
fn split_humanoid_by_region_colors(
    base_name: &str,
    buf: MeshBuf,
    colors: &BTreeMap<String, String>,
    fallback: [f32; 3],
) -> Vec<TriPart> {
    if colors.is_empty() || !buf.skinned || buf.joints.len() != buf.positions.len() {
        return vec![buf.into_part(base_name.to_owned(), fallback)];
    }
    let mut groups: BTreeMap<&'static str, ([f32; 3], Vec<[u32; 3]>)> = BTreeMap::new();
    for &tri in &buf.indices {
        let j0 = buf.joints[tri[0] as usize][0];
        let (tag, col) = humanoid_joint_color(j0, colors, fallback);
        groups
            .entry(tag)
            .or_insert_with(|| (col, Vec::new()))
            .1
            .push(tri);
    }
    let mut parts = Vec::with_capacity(groups.len());
    for (tag, (col, tris)) in groups {
        let mut remap: HashMap<u32, u32> = HashMap::new();
        let mut sub = MeshBuf::new(true);
        for tri in tris {
            let mut mapped = [0u32; 3];
            for (k, v_idx) in tri.into_iter().enumerate() {
                let new_i = *remap.entry(v_idx).or_insert_with(|| {
                    let i = sub.positions.len() as u32;
                    sub.positions.push(buf.positions[v_idx as usize]);
                    sub.normals.push(buf.normals[v_idx as usize]);
                    sub.joints.push(buf.joints[v_idx as usize]);
                    sub.weights.push(buf.weights[v_idx as usize]);
                    i
                });
                mapped[k] = new_i;
            }
            sub.indices.push(mapped);
        }
        parts.push(sub.into_part(format!("{base_name}_{tag}"), col));
    }
    parts
}

type RigBuildOutput = (
    MeshBuf,
    Vec<RigJoint>,
    Vec<RigKeyframe>,
    BTreeMap<String, Vec<RigKeyframe>>,
);

/// Build a full 17-joint skinned articulated humanoid rig with rest pose + optional keyframed animation.
fn build_humanoid_rig(
    height: f64,
    build: f64,
    preset: Option<&str>,
    pose_overrides: &BTreeMap<String, [f64; 3]>,
    keyframes_spec: &[HumanoidKeyframeSpec],
    animations_spec: &BTreeMap<String, Vec<HumanoidKeyframeSpec>>,
    transform: &Trs,
) -> RigBuildOutput {
    let h = height.clamp(0.2, 10.0);
    let b = build.clamp(0.6, 1.8);

    // Anthropometric joint world bind positions (glTF Y-up, feet at y = 0, facing +Z).
    let hip_y = 0.52 * h;
    let hip_x = 0.056 * h * b;
    let knee_y = 0.275 * h;
    let ankle_y = 0.045 * h;
    let spine_y = 0.61 * h;
    let chest_y = 0.74 * h;
    let neck_y = 0.835 * h;
    let head_y = 0.885 * h;
    let sh_x = 0.115 * h * b;
    let sh_y = 0.805 * h;
    let elbow_y = 0.635 * h;
    let wrist_y = 0.485 * h;

    let bind_world: [(Option<usize>, Vec3); 17] = [
        (None, [0.0, hip_y, 0.0]),          // 0 pelvis
        (Some(0), [0.0, spine_y, 0.0]),     // 1 spine
        (Some(1), [0.0, chest_y, 0.0]),     // 2 chest
        (Some(2), [0.0, neck_y, 0.0]),      // 3 neck
        (Some(3), [0.0, head_y, 0.0]),      // 4 head
        (Some(2), [-sh_x, sh_y, 0.0]),      // 5 arm_upper_l
        (Some(5), [-sh_x, elbow_y, 0.0]),   // 6 arm_lower_l
        (Some(6), [-sh_x, wrist_y, 0.0]),   // 7 hand_l
        (Some(2), [sh_x, sh_y, 0.0]),       // 8 arm_upper_r
        (Some(8), [sh_x, elbow_y, 0.0]),    // 9 arm_lower_r
        (Some(9), [sh_x, wrist_y, 0.0]),    // 10 hand_r
        (Some(0), [-hip_x, hip_y, 0.0]),    // 11 leg_upper_l
        (Some(11), [-hip_x, knee_y, 0.0]),  // 12 leg_lower_l
        (Some(12), [-hip_x, ankle_y, 0.0]), // 13 foot_l
        (Some(0), [hip_x, hip_y, 0.0]),     // 14 leg_upper_r
        (Some(14), [hip_x, knee_y, 0.0]),   // 15 leg_lower_r
        (Some(15), [hip_x, ankle_y, 0.0]),  // 16 foot_r
    ];

    let mut rest_pose = preset.map(humanoid_preset_pose).unwrap_or_default();
    for (k, v) in pose_overrides {
        rest_pose.insert(k.to_ascii_lowercase(), *v);
    }

    let mut joints: Vec<RigJoint> = Vec::with_capacity(17);
    for (idx, (&name, &(parent, wpos))) in HUMANOID_JOINTS.iter().zip(&bind_world).enumerate() {
        let local_t = match parent {
            None => transform.point(wpos),
            Some(p) => {
                let rel = v_sub(wpos, bind_world[p].1);
                [
                    rel[0] * transform.s[0],
                    rel[1] * transform.s[1],
                    rel[2] * transform.s[2],
                ]
            }
        };
        let pose_q = rest_pose
            .get(name)
            .map_or([0.0, 0.0, 0.0, 1.0], |&deg| euler_deg_to_quat(deg));
        let final_q = if idx == 0 {
            quat_mul(transform.q, pose_q)
        } else {
            pose_q
        };
        let world_bind = transform.point(wpos);
        joints.push(RigJoint {
            name: name.to_owned(),
            parent,
            translation: [local_t[0] as f32, local_t[1] as f32, local_t[2] as f32],
            rotation: [
                final_q[0] as f32,
                final_q[1] as f32,
                final_q[2] as f32,
                final_q[3] as f32,
            ],
            world_bind_pos: [
                world_bind[0] as f32,
                world_bind[1] as f32,
                world_bind[2] as f32,
            ],
            world_bind_rot: [
                transform.q[0] as f32,
                transform.q[1] as f32,
                transform.q[2] as f32,
                transform.q[3] as f32,
            ],
        });
    }

    // Build smooth sculptural body segments in bind space, transformed by `transform`.
    let mut m = MeshBuf::new(true);
    let segs = 12usize;
    let wp = |i: usize| transform.point(bind_world[i].1);
    let s_avg = (transform.s[0].abs() + transform.s[1].abs() + transform.s[2].abs()) / 3.0;
    let r = |frac: f64| frac * h * b * s_avg;

    // Pelvis, torso, chest, neck, head
    append_skinned_ellipsoid(&mut m, wp(0), [r(0.088), r(0.055), r(0.062)], 0, segs);
    append_skinned_limb(&mut m, wp(0), wp(1), r(0.072), r(0.076), 1, segs);
    append_skinned_limb(&mut m, wp(1), wp(2), r(0.076), r(0.098), 2, segs);
    append_skinned_ellipsoid(
        &mut m,
        v_add(wp(2), [0.0, 0.03 * h * s_avg, 0.0]),
        [r(0.115), r(0.068), r(0.068)],
        2,
        segs,
    );
    append_skinned_limb(&mut m, wp(2), wp(3), r(0.036), r(0.032), 3, segs);
    append_skinned_ellipsoid(
        &mut m,
        v_add(wp(4), [0.0, 0.045 * h * s_avg, 0.008 * h * s_avg]),
        [r(0.056), r(0.070), r(0.064)],
        4,
        segs,
    );

    // Arms (L: 5,6,7; R: 8,9,10)
    for (u_j, l_j, h_j) in [(5usize, 6usize, 7usize), (8, 9, 10)] {
        append_skinned_limb(
            &mut m,
            wp(u_j),
            wp(l_j),
            r(0.036),
            r(0.029),
            u_j as u16,
            segs,
        );
        append_skinned_limb(
            &mut m,
            wp(l_j),
            wp(h_j),
            r(0.028),
            r(0.022),
            l_j as u16,
            segs,
        );
        let hand_tip = transform.point(v_add(bind_world[h_j].1, [0.0, -0.07 * h, 0.0]));
        append_skinned_limb(
            &mut m,
            wp(h_j),
            hand_tip,
            r(0.022),
            r(0.017),
            h_j as u16,
            segs,
        );
    }

    // Legs (L: 11,12,13; R: 14,15,16)
    for (u_j, l_j, f_j) in [(11usize, 12usize, 13usize), (14, 15, 16)] {
        append_skinned_limb(
            &mut m,
            wp(u_j),
            wp(l_j),
            r(0.052),
            r(0.038),
            u_j as u16,
            segs,
        );
        append_skinned_limb(
            &mut m,
            wp(l_j),
            wp(f_j),
            r(0.036),
            r(0.026),
            l_j as u16,
            segs,
        );
        let heel = transform.point(v_add(bind_world[f_j].1, [0.0, -0.02 * h, -0.025 * h]));
        let toe = transform.point(v_add(bind_world[f_j].1, [0.0, -0.02 * h, 0.095 * h]));
        append_skinned_limb(&mut m, heel, toe, r(0.026), r(0.022), f_j as u16, segs);
    }

    // Compile keyframed animations if provided.
    let base_root_t = joints[0].translation;
    let keyframes = compile_humanoid_keyframes(keyframes_spec, &rest_pose, base_root_t, transform);
    let mut animations = BTreeMap::new();
    for (anim_name, kfs) in animations_spec {
        let compiled = compile_humanoid_keyframes(kfs, &rest_pose, base_root_t, transform);
        if compiled.len() >= 2 {
            animations.insert(anim_name.clone(), compiled);
        }
    }

    (m, joints, keyframes, animations)
}

// ---------------------------------------------------------------------------
// Universal Hierarchical Articulated Skeletons (`quadruped`, `arm`, custom)
// ---------------------------------------------------------------------------

fn bone_dof(axis: &str, min: f64, max: f64) -> BoneDofSpec {
    BoneDofSpec {
        axis: axis.to_owned(),
        min,
        max,
    }
}

/// Built-in 15-joint articulated quadruped skeleton (fox/wolf/dog/cat/horse/deer) facing `+Z`,
/// paws resting on `y = 0` in glTF Y-up space, with 20 optimizable joint DoFs.
pub fn quadruped_template_bones(size: f64, build: f64) -> Vec<SkeletonBoneSpec> {
    let s = size.clamp(0.2, 10.0);
    let b = build.clamp(0.6, 1.8);
    let sc = |v: [f64; 3]| [v[0] * s, v[1] * s, v[2] * s];
    let sb = |v: [f64; 3]| [v[0] * s * b, v[1] * s * b, v[2] * s * b];
    let r = |x: f64| x * s * b;

    let mut bones = vec![
        SkeletonBoneSpec {
            name: "pelvis".into(),
            parent: None,
            offset: sc([0.0, 0.42, -0.22]),
            tip: None,
            radius: None,
            radius_end: None,
            radii: Some(sb([0.105, 0.098, 0.125])),
            extras: Vec::new(),
            dof: Vec::new(),
        },
        SkeletonBoneSpec {
            name: "spine".into(),
            parent: Some("pelvis".into()),
            offset: sc([0.0, 0.01, 0.14]),
            tip: Some(sc([0.0, 0.01, 0.22])),
            radius: Some(r(0.102)),
            radius_end: Some(r(0.112)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -32.0, 32.0), bone_dof("y", -35.0, 35.0)],
        },
        SkeletonBoneSpec {
            name: "chest".into(),
            parent: Some("spine".into()),
            offset: sc([0.0, 0.01, 0.22]),
            tip: None,
            radius: None,
            radius_end: None,
            radii: Some(sb([0.112, 0.112, 0.135])),
            extras: Vec::new(),
            dof: vec![bone_dof("x", -25.0, 25.0), bone_dof("y", -30.0, 30.0)],
        },
        SkeletonBoneSpec {
            name: "neck".into(),
            parent: Some("chest".into()),
            offset: sc([0.0, 0.05, 0.11]),
            tip: Some(sc([0.0, 0.09, 0.12])),
            radius: Some(r(0.072)),
            radius_end: Some(r(0.056)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -45.0, 45.0), bone_dof("y", -50.0, 50.0)],
        },
        SkeletonBoneSpec {
            name: "head".into(),
            parent: Some("neck".into()),
            offset: sc([0.0, 0.09, 0.12]),
            tip: None,
            radius: None,
            radius_end: None,
            radii: Some(sb([0.074, 0.068, 0.088])),
            extras: vec![
                // Tapered canid/fox snout pointing +Z
                BoneExtraSpec {
                    kind: "capsule".into(),
                    a: sc([0.0, -0.012, 0.045]),
                    b: Some(sc([0.0, -0.028, 0.195])),
                    radius: Some(r(0.044)),
                    radius_end: Some(r(0.020)),
                    radii: None,
                },
                // Left pointed ear
                BoneExtraSpec {
                    kind: "capsule".into(),
                    a: sc([-0.046, 0.044, -0.010]),
                    b: Some(sc([-0.058, 0.138, -0.018])),
                    radius: Some(r(0.026)),
                    radius_end: Some(r(0.008)),
                    radii: None,
                },
                // Right pointed ear
                BoneExtraSpec {
                    kind: "capsule".into(),
                    a: sc([0.046, 0.044, -0.010]),
                    b: Some(sc([0.058, 0.138, -0.018])),
                    radius: Some(r(0.026)),
                    radius_end: Some(r(0.008)),
                    radii: None,
                },
            ],
            dof: vec![bone_dof("x", -40.0, 40.0), bone_dof("y", -55.0, 55.0)],
        },
        SkeletonBoneSpec {
            name: "tail_1".into(),
            parent: Some("pelvis".into()),
            offset: sc([0.0, 0.02, -0.10]),
            tip: Some(sc([0.0, 0.03, -0.25])),
            radius: Some(r(0.042)),
            radius_end: Some(r(0.074)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -55.0, 55.0), bone_dof("y", -55.0, 55.0)],
        },
        SkeletonBoneSpec {
            name: "tail_2".into(),
            parent: Some("tail_1".into()),
            offset: sc([0.0, 0.03, -0.25]),
            tip: Some(sc([0.0, 0.01, -0.24])),
            radius: Some(r(0.074)),
            radius_end: Some(r(0.026)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -50.0, 50.0), bone_dof("y", -50.0, 50.0)],
        },
    ];

    // Front legs (left / right)
    for (tag, sx) in [("fl", -1.0f64), ("fr", 1.0f64)] {
        let upper = format!("leg_{tag}_upper");
        let lower = format!("leg_{tag}_lower");
        bones.push(SkeletonBoneSpec {
            name: upper.clone(),
            parent: Some("chest".into()),
            offset: sc([sx * 0.075 * b, -0.04, 0.04]),
            tip: Some(sc([0.0, -0.20, -0.02])),
            radius: Some(r(0.044)),
            radius_end: Some(r(0.031)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -78.0, 78.0)],
        });
        bones.push(SkeletonBoneSpec {
            name: lower,
            parent: Some(upper),
            offset: sc([0.0, -0.20, -0.02]),
            tip: Some(sc([0.0, -0.19, 0.03])),
            radius: Some(r(0.030)),
            radius_end: Some(r(0.023)),
            radii: None,
            extras: vec![BoneExtraSpec {
                kind: "ellipsoid".into(),
                a: sc([0.0, -0.19, 0.052]),
                b: None,
                radius: None,
                radius_end: None,
                radii: Some(sb([0.028, 0.018, 0.042])),
            }],
            dof: vec![bone_dof("x", -85.0, 75.0)],
        });
    }

    // Hind legs (left / right)
    for (tag, sx) in [("bl", -1.0f64), ("br", 1.0f64)] {
        let upper = format!("leg_{tag}_upper");
        let lower = format!("leg_{tag}_lower");
        bones.push(SkeletonBoneSpec {
            name: upper.clone(),
            parent: Some("pelvis".into()),
            offset: sc([sx * 0.078 * b, -0.03, -0.02]),
            tip: Some(sc([0.0, -0.20, -0.05])),
            radius: Some(r(0.054)),
            radius_end: Some(r(0.034)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -78.0, 78.0)],
        });
        bones.push(SkeletonBoneSpec {
            name: lower,
            parent: Some(upper),
            offset: sc([0.0, -0.20, -0.05]),
            tip: Some(sc([0.0, -0.19, 0.05])),
            radius: Some(r(0.032)),
            radius_end: Some(r(0.023)),
            radii: None,
            extras: vec![BoneExtraSpec {
                kind: "ellipsoid".into(),
                a: sc([0.0, -0.19, 0.072]),
                b: None,
                radius: None,
                radius_end: None,
                radii: Some(sb([0.028, 0.018, 0.042])),
            }],
            dof: vec![bone_dof("x", -80.0, 85.0)],
        });
    }

    bones
}

/// Built-in 6-joint articulated robotic arm skeleton (base -> turret -> upper_arm -> forearm -> wrist -> gripper).
pub fn robot_arm_template_bones(size: f64, build: f64) -> Vec<SkeletonBoneSpec> {
    let s = size.clamp(0.2, 10.0);
    let b = build.clamp(0.6, 1.8);
    let sc = |v: [f64; 3]| [v[0] * s, v[1] * s, v[2] * s];
    let sb = |v: [f64; 3]| [v[0] * s * b, v[1] * s * b, v[2] * s * b];
    let r = |x: f64| x * s * b;

    vec![
        SkeletonBoneSpec {
            name: "base".into(),
            parent: None,
            offset: sc([0.0, 0.08, 0.0]),
            tip: None,
            radius: None,
            radius_end: None,
            radii: Some(sb([0.22, 0.08, 0.22])),
            extras: Vec::new(),
            dof: Vec::new(),
        },
        SkeletonBoneSpec {
            name: "turret".into(),
            parent: Some("base".into()),
            offset: sc([0.0, 0.08, 0.0]),
            tip: Some(sc([0.0, 0.22, 0.0])),
            radius: Some(r(0.14)),
            radius_end: Some(r(0.11)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("y", -160.0, 160.0)],
        },
        SkeletonBoneSpec {
            name: "upper_arm".into(),
            parent: Some("turret".into()),
            offset: sc([0.0, 0.22, 0.0]),
            tip: Some(sc([0.0, 0.48, 0.04])),
            radius: Some(r(0.082)),
            radius_end: Some(r(0.068)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -110.0, 110.0)],
        },
        SkeletonBoneSpec {
            name: "forearm".into(),
            parent: Some("upper_arm".into()),
            offset: sc([0.0, 0.48, 0.04]),
            tip: Some(sc([0.0, 0.14, 0.42])),
            radius: Some(r(0.066)),
            radius_end: Some(r(0.050)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -130.0, 130.0)],
        },
        SkeletonBoneSpec {
            name: "wrist".into(),
            parent: Some("forearm".into()),
            offset: sc([0.0, 0.14, 0.42]),
            tip: Some(sc([0.0, 0.0, 0.12])),
            radius: Some(r(0.048)),
            radius_end: Some(r(0.042)),
            radii: None,
            extras: Vec::new(),
            dof: vec![bone_dof("x", -90.0, 90.0), bone_dof("z", -120.0, 120.0)],
        },
        SkeletonBoneSpec {
            name: "gripper".into(),
            parent: Some("wrist".into()),
            offset: sc([0.0, 0.0, 0.12]),
            tip: None,
            radius: None,
            radius_end: None,
            radii: Some(sb([0.055, 0.036, 0.040])),
            extras: vec![
                BoneExtraSpec {
                    kind: "capsule".into(),
                    a: sc([-0.045, 0.0, 0.02]),
                    b: Some(sc([-0.035, 0.0, 0.14])),
                    radius: Some(r(0.016)),
                    radius_end: Some(r(0.011)),
                    radii: None,
                },
                BoneExtraSpec {
                    kind: "capsule".into(),
                    a: sc([0.045, 0.0, 0.02]),
                    b: Some(sc([0.035, 0.0, 0.14])),
                    radius: Some(r(0.016)),
                    radius_end: Some(r(0.011)),
                    radii: None,
                },
            ],
            dof: vec![bone_dof("y", -60.0, 60.0)],
        },
    ]
}

/// Named pose presets for built-in universal skeleton templates (`quadruped`, `arm`).
pub fn skeleton_preset_pose(template: Option<&str>, preset: &str) -> BTreeMap<String, [f64; 3]> {
    let mut p = BTreeMap::new();
    let tpl = template.unwrap_or("quadruped").trim().to_ascii_lowercase();
    let name = preset.trim().to_ascii_lowercase();
    if tpl == "arm" {
        match name.as_str() {
            "reach" => {
                p.insert("upper_arm".into(), [35.0, 0.0, 0.0]);
                p.insert("forearm".into(), [25.0, 0.0, 0.0]);
                p.insert("wrist".into(), [-15.0, 0.0, 0.0]);
            }
            "fold" => {
                p.insert("upper_arm".into(), [-40.0, 0.0, 0.0]);
                p.insert("forearm".into(), [105.0, 0.0, 0.0]);
                p.insert("wrist".into(), [-60.0, 0.0, 0.0]);
            }
            _ => {
                p.insert("upper_arm".into(), [12.0, 0.0, 0.0]);
                p.insert("forearm".into(), [18.0, 0.0, 0.0]);
            }
        }
        return p;
    }
    match name.as_str() {
        "trot" | "walk" => {
            p.insert("leg_fl_upper".into(), [-28.0, 0.0, 0.0]);
            p.insert("leg_fl_lower".into(), [22.0, 0.0, 0.0]);
            p.insert("leg_fr_upper".into(), [24.0, 0.0, 0.0]);
            p.insert("leg_fr_lower".into(), [16.0, 0.0, 0.0]);
            p.insert("leg_bl_upper".into(), [24.0, 0.0, 0.0]);
            p.insert("leg_bl_lower".into(), [-18.0, 0.0, 0.0]);
            p.insert("leg_br_upper".into(), [-26.0, 0.0, 0.0]);
            p.insert("leg_br_lower".into(), [22.0, 0.0, 0.0]);
            p.insert("tail_1".into(), [-12.0, 0.0, 0.0]);
        }
        "gallop" | "run" => {
            p.insert("spine".into(), [10.0, 0.0, 0.0]);
            p.insert("neck".into(), [14.0, 0.0, 0.0]);
            p.insert("leg_fl_upper".into(), [-52.0, 0.0, 0.0]);
            p.insert("leg_fl_lower".into(), [32.0, 0.0, 0.0]);
            p.insert("leg_fr_upper".into(), [-36.0, 0.0, 0.0]);
            p.insert("leg_fr_lower".into(), [48.0, 0.0, 0.0]);
            p.insert("leg_bl_upper".into(), [46.0, 0.0, 0.0]);
            p.insert("leg_bl_lower".into(), [-30.0, 0.0, 0.0]);
            p.insert("leg_br_upper".into(), [32.0, 0.0, 0.0]);
            p.insert("leg_br_lower".into(), [-24.0, 0.0, 0.0]);
            p.insert("tail_1".into(), [-18.0, 0.0, 0.0]);
            p.insert("tail_2".into(), [-8.0, 0.0, 0.0]);
        }
        "sit" => {
            p.insert("spine".into(), [-26.0, 0.0, 0.0]);
            p.insert("neck".into(), [18.0, 0.0, 0.0]);
            p.insert("leg_bl_upper".into(), [-68.0, 0.0, 0.0]);
            p.insert("leg_bl_lower".into(), [78.0, 0.0, 0.0]);
            p.insert("leg_br_upper".into(), [-68.0, 0.0, 0.0]);
            p.insert("leg_br_lower".into(), [78.0, 0.0, 0.0]);
            p.insert("tail_1".into(), [28.0, 0.0, 0.0]);
        }
        _ => {}
    }
    p
}

/// Resolve either explicit custom `bones` or a built-in template (`quadruped`, `arm`) into a
/// validated, topologically sorted bone list with `bones[0]` as the unique root (`parent == None`).
pub fn resolve_skeleton_bones(
    template: Option<&str>,
    size: f64,
    build: f64,
    custom_bones: &[SkeletonBoneSpec],
) -> Result<Vec<SkeletonBoneSpec>> {
    let raw = if !custom_bones.is_empty() {
        custom_bones.to_vec()
    } else {
        match template
            .unwrap_or("quadruped")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "quadruped" | "animal" | "fox" | "dog" | "wolf" | "cat" | "horse" => {
                quadruped_template_bones(size, build)
            }
            "arm" | "robot_arm" | "manipulator" => robot_arm_template_bones(size, build),
            other => {
                return Err(EngineError::msg(format!(
                    "unknown skeleton template `{other}`; expected `quadruped`, `arm`, or explicit `bones`"
                )));
            }
        }
    };
    if raw.is_empty() || raw.len() > 64 {
        return Err(EngineError::msg("skeleton requires between 1 and 64 bones"));
    }

    let mut name_to_raw: HashMap<String, usize> = HashMap::with_capacity(raw.len());
    let mut root_count = 0usize;
    for (i, b) in raw.iter().enumerate() {
        let key = b.name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(EngineError::msg(
                "every skeleton bone requires a non-empty `name`",
            ));
        }
        if name_to_raw.insert(key, i).is_some() {
            return Err(EngineError::msg(format!(
                "duplicate skeleton bone name `{}`",
                b.name
            )));
        }
        if b.parent.is_none() {
            root_count += 1;
        }
    }
    if root_count != 1 {
        return Err(EngineError::msg(format!(
            "skeleton must have exactly one root bone (`parent: null`), found {root_count}"
        )));
    }

    // Topological sort so root is index 0 and every child appears after its parent.
    let n = raw.len();
    let mut parent_raw: Vec<Option<usize>> = Vec::with_capacity(n);
    for b in &raw {
        match &b.parent {
            None => parent_raw.push(None),
            Some(pname) => {
                let key = pname.trim().to_ascii_lowercase();
                let &pi = name_to_raw.get(&key).ok_or_else(|| {
                    EngineError::msg(format!("unknown parent bone `{pname}` on `{}`", b.name))
                })?;
                parent_raw.push(Some(pi));
            }
        }
    }
    let mut state = vec![0u8; n];
    let mut order = Vec::with_capacity(n);
    fn visit(
        i: usize,
        parent_raw: &[Option<usize>],
        state: &mut [u8],
        order: &mut Vec<usize>,
    ) -> Result<()> {
        if state[i] == 2 {
            return Ok(());
        }
        if state[i] == 1 {
            return Err(EngineError::msg(
                "cyclic parent dependency in skeleton bones",
            ));
        }
        state[i] = 1;
        if let Some(p) = parent_raw[i] {
            visit(p, parent_raw, state, order)?;
        }
        state[i] = 2;
        order.push(i);
        Ok(())
    }
    for i in 0..n {
        visit(i, &parent_raw, &mut state, &mut order)?;
    }
    Ok(order.into_iter().map(|i| raw[i].clone()).collect())
}

struct SkeletonRigArgs<'a> {
    template: Option<&'a str>,
    size: f64,
    build: f64,
    preset: Option<&'a str>,
    custom_bones: &'a [SkeletonBoneSpec],
    pose_overrides: &'a BTreeMap<String, [f64; 3]>,
    keyframes_spec: &'a [HumanoidKeyframeSpec],
    animations_spec: &'a BTreeMap<String, Vec<HumanoidKeyframeSpec>>,
    transform: &'a Trs,
}

fn compile_skeleton_keyframes(
    keyframes_spec: &[HumanoidKeyframeSpec],
    template: Option<&str>,
    bones: &[SkeletonBoneSpec],
    rest_pose: &BTreeMap<String, [f64; 3]>,
    base_root_t: [f32; 3],
    transform: &Trs,
) -> Vec<RigKeyframe> {
    let mut keyframes = Vec::new();
    if keyframes_spec.is_empty() {
        return keyframes;
    }
    let mut sorted: Vec<&HumanoidKeyframeSpec> = keyframes_spec.iter().collect();
    sorted.sort_by(|a, b| a.time.total_cmp(&b.time));
    for kf in sorted {
        let mut kpose = kf
            .preset
            .as_deref()
            .map(|pr| skeleton_preset_pose(template, pr))
            .unwrap_or_default();
        for (k, v) in &kf.pose {
            kpose.insert(k.trim().to_ascii_lowercase(), *v);
        }
        let mut rotations = BTreeMap::new();
        for (idx, b) in bones.iter().enumerate() {
            let key = b.name.trim().to_ascii_lowercase();
            let q = kpose
                .get(&key)
                .or_else(|| rest_pose.get(&key))
                .map_or([0.0, 0.0, 0.0, 1.0], |&deg| euler_deg_to_quat(deg));
            let fq = if idx == 0 {
                quat_mul(transform.q, q)
            } else {
                q
            };
            rotations.insert(
                idx,
                [fq[0] as f32, fq[1] as f32, fq[2] as f32, fq[3] as f32],
            );
        }
        let root_translation = kf.root_pos.map(|rp| {
            [
                base_root_t[0] + rp[0] as f32,
                base_root_t[1] + rp[1] as f32,
                base_root_t[2] + rp[2] as f32,
            ]
        });
        let step = kf
            .interpolation
            .as_deref()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("step"));
        keyframes.push(RigKeyframe {
            time: kf.time.max(0.0) as f32,
            root_translation,
            rotations,
            visible: kf.visible.clone(),
            step,
        });
    }
    keyframes
}

/// Build an arbitrary hierarchical skinned articulated skeleton (`PartShape::Skeleton`) with rest
/// pose + optional keyframed `"Action"` animation for glTF 2.0 export.
fn build_skeleton_rig(args: &SkeletonRigArgs<'_>) -> Result<RigBuildOutput> {
    let SkeletonRigArgs {
        template,
        size,
        build,
        preset,
        custom_bones,
        pose_overrides,
        keyframes_spec,
        animations_spec: _,
        transform,
    } = *args;
    let bones = resolve_skeleton_bones(template, size, build, custom_bones)?;
    let n = bones.len();
    let mut name_to_idx: HashMap<String, usize> = HashMap::with_capacity(n);
    for (i, b) in bones.iter().enumerate() {
        name_to_idx.insert(b.name.trim().to_ascii_lowercase(), i);
    }

    let mut parent_idx: Vec<Option<usize>> = Vec::with_capacity(n);
    let mut bind_world: Vec<Vec3> = Vec::with_capacity(n);
    for (i, b) in bones.iter().enumerate() {
        let pi = b
            .parent
            .as_deref()
            .and_then(|p| name_to_idx.get(&p.trim().to_ascii_lowercase()).copied());
        let wp = match pi {
            None => b.offset,
            Some(p) => v_add(bind_world[p], b.offset),
        };
        parent_idx.push(pi);
        bind_world.push(wp);
        let _ = i;
    }

    let mut rest_pose = preset
        .map(|pr| skeleton_preset_pose(template, pr))
        .unwrap_or_default();
    for (k, v) in pose_overrides {
        rest_pose.insert(k.trim().to_ascii_lowercase(), *v);
    }

    let mut joints: Vec<RigJoint> = Vec::with_capacity(n);
    for (idx, b) in bones.iter().enumerate() {
        let pi = parent_idx[idx];
        let local_t = match pi {
            None => transform.point(bind_world[idx]),
            Some(_) => [
                b.offset[0] * transform.s[0],
                b.offset[1] * transform.s[1],
                b.offset[2] * transform.s[2],
            ],
        };
        let key = b.name.trim().to_ascii_lowercase();
        let pose_q = rest_pose
            .get(&key)
            .map_or([0.0, 0.0, 0.0, 1.0], |&deg| euler_deg_to_quat(deg));
        let final_q = if idx == 0 {
            quat_mul(transform.q, pose_q)
        } else {
            pose_q
        };
        let wb = transform.point(bind_world[idx]);
        joints.push(RigJoint {
            name: b.name.clone(),
            parent: pi,
            translation: [local_t[0] as f32, local_t[1] as f32, local_t[2] as f32],
            rotation: [
                final_q[0] as f32,
                final_q[1] as f32,
                final_q[2] as f32,
                final_q[3] as f32,
            ],
            world_bind_pos: [wb[0] as f32, wb[1] as f32, wb[2] as f32],
            world_bind_rot: [
                transform.q[0] as f32,
                transform.q[1] as f32,
                transform.q[2] as f32,
                transform.q[3] as f32,
            ],
        });
    }

    // Build watertight skinned limb/body geometry in bind space.
    let mut m = MeshBuf::new(true);
    let segs = 12usize;
    let s_avg = (transform.s[0].abs() + transform.s[1].abs() + transform.s[2].abs()) / 3.0;
    for (idx, b) in bones.iter().enumerate() {
        let j_u16 = idx as u16;
        let origin = bind_world[idx];
        let mut drew = false;
        if let Some(rad3) = b.radii {
            append_skinned_ellipsoid(
                &mut m,
                transform.point(origin),
                [
                    (rad3[0].abs() * transform.s[0].abs()).max(1e-4),
                    (rad3[1].abs() * transform.s[1].abs()).max(1e-4),
                    (rad3[2].abs() * transform.s[2].abs()).max(1e-4),
                ],
                j_u16,
                segs,
            );
            drew = true;
        }
        if let Some(tip) = b.tip {
            let r0 = (b.radius.unwrap_or(0.045) * s_avg).max(1e-4);
            let r1 = (b.radius_end.unwrap_or(b.radius.unwrap_or(0.045) * 0.8) * s_avg).max(1e-4);
            append_skinned_limb(
                &mut m,
                transform.point(origin),
                transform.point(v_add(origin, tip)),
                r0,
                r1,
                j_u16,
                segs,
            );
            drew = true;
        }
        for ex in &b.extras {
            match ex.kind.trim().to_ascii_lowercase().as_str() {
                "ellipsoid" | "sphere" => {
                    let rad3 = ex.radii.unwrap_or_else(|| {
                        let rr = ex.radius.unwrap_or(0.03);
                        [rr, rr, rr]
                    });
                    append_skinned_ellipsoid(
                        &mut m,
                        transform.point(v_add(origin, ex.a)),
                        [
                            (rad3[0].abs() * transform.s[0].abs()).max(1e-4),
                            (rad3[1].abs() * transform.s[1].abs()).max(1e-4),
                            (rad3[2].abs() * transform.s[2].abs()).max(1e-4),
                        ],
                        j_u16,
                        segs,
                    );
                    drew = true;
                }
                _ => {
                    if let Some(eb) = ex.b {
                        let r0 = (ex.radius.unwrap_or(0.03) * s_avg).max(1e-4);
                        let r1 = (ex.radius_end.unwrap_or(ex.radius.unwrap_or(0.03) * 0.7) * s_avg)
                            .max(1e-4);
                        append_skinned_limb(
                            &mut m,
                            transform.point(v_add(origin, ex.a)),
                            transform.point(v_add(origin, eb)),
                            r0,
                            r1,
                            j_u16,
                            segs,
                        );
                        drew = true;
                    }
                }
            }
        }
        if !drew {
            // Minimal custom bone without `tip`/`radii`: connect to first child or place joint sphere.
            let first_child = parent_idx
                .iter()
                .enumerate()
                .find_map(|(ci, &p)| (p == Some(idx)).then_some(ci));
            let r0 = (b.radius.unwrap_or(0.045) * s_avg).max(1e-4);
            if let Some(ci) = first_child
                && v_len(v_sub(bind_world[ci], origin)) > 1e-4
            {
                let r1 =
                    (b.radius_end.unwrap_or(b.radius.unwrap_or(0.045) * 0.85) * s_avg).max(1e-4);
                append_skinned_limb(
                    &mut m,
                    transform.point(origin),
                    transform.point(bind_world[ci]),
                    r0,
                    r1,
                    j_u16,
                    segs,
                );
            } else {
                append_skinned_ellipsoid(
                    &mut m,
                    transform.point(origin),
                    [r0, r0, r0],
                    j_u16,
                    segs,
                );
            }
        }
    }

    let base_root_t = joints[0].translation;
    let keyframes = compile_skeleton_keyframes(
        keyframes_spec,
        template,
        &bones,
        &rest_pose,
        base_root_t,
        transform,
    );
    let mut animations = BTreeMap::new();
    for (anim_name, kfs) in args.animations_spec {
        let compiled =
            compile_skeleton_keyframes(kfs, template, &bones, &rest_pose, base_root_t, transform);
        if compiled.len() >= 2 {
            animations.insert(anim_name.clone(), compiled);
        }
    }

    Ok((m, joints, keyframes, animations))
}

// ---------------------------------------------------------------------------
// Scene compilation with topological Gauge-Invariant Contact-Graph placement
// ---------------------------------------------------------------------------

fn part_bounds(positions: &[[f32; 3]]) -> (Vec3, Vec3) {
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in positions {
        for ax in 0..3 {
            let v = f64::from(p[ax]);
            lo[ax] = lo[ax].min(v);
            hi[ax] = hi[ax].max(v);
        }
    }
    (lo, hi)
}

fn transform_mesh_in_place(m: &mut MeshBuf, trs: &Trs) {
    for p in &mut m.positions {
        let q = trs.point([f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]);
        *p = [q[0] as f32, q[1] as f32, q[2] as f32];
    }
    for n in &mut m.normals {
        let q = trs.normal([f64::from(n[0]), f64::from(n[1]), f64::from(n[2])]);
        *n = [q[0] as f32, q[1] as f32, q[2] as f32];
    }
    // Flip winding if negative determinant scale was passed.
    if trs.s[0] * trs.s[1] * trs.s[2] < 0.0 {
        for tri in &mut m.indices {
            tri.swap(1, 2);
        }
    }
}

/// Compile a `SynthSceneSpec` into a world-space [`CompiledScene`] resolving parent hierarchies
/// and declarative `on`/`against` contact constraints in topological order.
pub fn compile_scene(spec: &SynthSceneSpec) -> Result<CompiledScene> {
    if spec.parts.is_empty() {
        return Err(EngineError::msg("synth scene requires at least one part"));
    }
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for (i, part) in spec.parts.iter().enumerate() {
        if part.name.trim().is_empty() {
            return Err(EngineError::msg(
                "every synth part must have a non-empty `name`",
            ));
        }
        if by_name.insert(part.name.as_str(), i).is_some() {
            return Err(EngineError::msg(format!(
                "duplicate synth part name `{}`",
                part.name
            )));
        }
    }

    // Topological sort respecting `parent`, `contact.on` / `contact.against`, and `bone` (rig first).
    let rig_part_idx = spec.parts.iter().position(|p| {
        matches!(
            p.shape,
            PartShape::Humanoid { .. } | PartShape::Skeleton { .. }
        )
    });
    let n = spec.parts.len();
    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, part) in spec.parts.iter().enumerate() {
        if part.bone.is_some() {
            let Some(ri) = rig_part_idx else {
                return Err(EngineError::msg(format!(
                    "part `{}` specifies `bone`, but the scene has no `humanoid` or `skeleton` rig",
                    part.name
                )));
            };
            if ri != i {
                deps[i].push(ri);
            }
        }
        if let Some(ref p) = part.parent {
            let &pi = by_name
                .get(p.as_str())
                .ok_or_else(|| EngineError::msg(format!("unknown parent part `{p}`")))?;
            deps[i].push(pi);
        }
        if let Some(ref c) = part.contact {
            if let Some(ref target) = c.on {
                let &ti = by_name.get(target.as_str()).ok_or_else(|| {
                    EngineError::msg(format!("unknown `contact.on` target `{target}`"))
                })?;
                deps[i].push(ti);
            }
            if let Some(ref target) = c.against {
                let &ti = by_name.get(target.as_str()).ok_or_else(|| {
                    EngineError::msg(format!("unknown `contact.against` target `{target}`"))
                })?;
                deps[i].push(ti);
            }
        }
    }
    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = done
    let mut order = Vec::with_capacity(n);
    fn dfs(i: usize, deps: &[Vec<usize>], state: &mut [u8], order: &mut Vec<usize>) -> Result<()> {
        if state[i] == 2 {
            return Ok(());
        }
        if state[i] == 1 {
            return Err(EngineError::msg(
                "cyclic parent/contact dependency among synth parts",
            ));
        }
        state[i] = 1;
        for &d in &deps[i] {
            dfs(d, deps, state, order)?;
        }
        state[i] = 2;
        order.push(i);
        Ok(())
    }
    for i in 0..n {
        dfs(i, &deps, &mut state, &mut order)?;
    }

    let mut world_trs: Vec<Option<Trs>> = vec![None; n];
    let mut world_bounds: Vec<Option<(Vec3, Vec3)>> = vec![None; n];
    let mut compiled_parts: Vec<TriPart> = Vec::with_capacity(n);
    let mut rig_joints: Vec<RigJoint> = Vec::new();
    let mut rig_keyframes: Vec<RigKeyframe> = Vec::new();
    let mut rig_animations: BTreeMap<String, Vec<RigKeyframe>> = BTreeMap::new();
    let mut total_tris = 0usize;

    for idx in order {
        let pspec = &spec.parts[idx];
        let attached_joint = match pspec.bone.as_deref() {
            Some(bone_name) => {
                let needle = bone_name.trim().to_ascii_lowercase();
                let found = rig_joints
                    .iter()
                    .position(|j| j.name.trim().to_ascii_lowercase() == needle);
                let Some(j_idx) = found else {
                    let valid: Vec<&str> = rig_joints.iter().map(|j| j.name.as_str()).collect();
                    return Err(EngineError::msg(format!(
                        "part `{}` references unknown bone `{bone_name}` (valid bones: {})",
                        pspec.name,
                        valid.join(", ")
                    )));
                };
                Some(j_idx)
            }
            None => None,
        };
        let local_trs = Trs::from_spec(pspec.pos, pspec.rot, pspec.scale);
        let mut trs = match pspec.parent.as_deref().and_then(|p| by_name.get(p)) {
            Some(&pi) => world_trs[pi].unwrap().compose(&local_trs),
            None => {
                if let Some(j_idx) = attached_joint
                    && pspec.contact.is_none()
                {
                    let bp = rig_joints[j_idx].world_bind_pos;
                    Trs {
                        t: v_add(
                            [f64::from(bp[0]), f64::from(bp[1]), f64::from(bp[2])],
                            local_trs.t,
                        ),
                        q: local_trs.q,
                        s: local_trs.s,
                    }
                } else {
                    local_trs
                }
            }
        };
        let color = parse_hex_color(pspec.color.as_deref());
        let mut humanoid_colors: Option<&BTreeMap<String, String>> = None;

        let mut buf = match &pspec.shape {
            PartShape::Box { size, bevel } => gen_box(*size, *bevel)?,
            PartShape::Sphere {
                radius,
                size,
                segments,
            } => {
                let dims = size.unwrap_or_else(|| {
                    let d = radius.unwrap_or(0.5) * 2.0;
                    [d, d, d]
                });
                gen_sphere(dims, segments.unwrap_or(24))?
            }
            PartShape::Cylinder {
                radius,
                radius_top,
                radius_bottom,
                height,
                segments,
            } => {
                let r = radius.unwrap_or(0.25);
                gen_cylinder(
                    radius_top.unwrap_or(r),
                    radius_bottom.unwrap_or(r),
                    *height,
                    segments.unwrap_or(24),
                )?
            }
            PartShape::Capsule {
                radius,
                height,
                segments,
            } => gen_capsule(*radius, *height, segments.unwrap_or(20))?,
            PartShape::Torus {
                major_radius,
                minor_radius,
                major_segs,
                minor_segs,
            } => gen_torus(
                *major_radius,
                *minor_radius,
                major_segs.unwrap_or(28),
                minor_segs.unwrap_or(16),
            )?,
            PartShape::Extrude { points, depth } => gen_extrude(points, *depth)?,
            PartShape::Lathe { profile, segments } => gen_lathe(profile, segments.unwrap_or(24))?,
            PartShape::Loft {
                sections,
                segments,
                capped,
            } => gen_loft(sections, segments.unwrap_or(20), *capped)?,
            PartShape::Heightfield {
                width,
                length,
                rows,
                cols,
                heights,
                terrain,
                amplitude,
                steps,
                thickness,
            } => gen_heightfield(HeightfieldArgs {
                width: *width,
                length: *length,
                rows: rows.unwrap_or(16),
                cols: cols.unwrap_or(16),
                heights,
                terrain: terrain.as_deref(),
                amplitude: amplitude.unwrap_or(0.4),
                steps: steps.unwrap_or(6),
                thickness: thickness.unwrap_or(0.2),
            })?,
            PartShape::Sdf {
                tree,
                bounds,
                resolution,
            } => gen_sdf(tree, *bounds, resolution.unwrap_or(24))?,
            PartShape::Mesh { vertices, indices } => gen_raw_mesh(vertices, indices)?,
            PartShape::Humanoid {
                height,
                build,
                preset,
                pose,
                keyframes,
                colors,
                animations,
            } => {
                if !rig_joints.is_empty() {
                    return Err(EngineError::msg(
                        "a single synth `.glb` supports at most one articulated rig; synthesize multiple actors as separate `.glb` files",
                    ));
                }
                let (hbuf, joints, kfs, anims) = build_humanoid_rig(
                    height.unwrap_or(1.75),
                    build.unwrap_or(1.0),
                    preset.as_deref(),
                    pose,
                    keyframes,
                    animations,
                    &trs,
                );
                rig_joints = joints;
                rig_keyframes = kfs;
                rig_animations = anims;
                if !colors.is_empty() {
                    humanoid_colors = Some(colors);
                }
                hbuf
            }
            PartShape::Skeleton {
                template,
                size,
                build,
                preset,
                bones,
                pose,
                keyframes,
                animations,
            } => {
                if !rig_joints.is_empty() {
                    return Err(EngineError::msg(
                        "a single synth `.glb` supports at most one articulated rig; synthesize multiple actors as separate `.glb` files",
                    ));
                }
                let (sbuf, joints, kfs, anims) = build_skeleton_rig(&SkeletonRigArgs {
                    template: template.as_deref(),
                    size: size.unwrap_or(1.0),
                    build: build.unwrap_or(1.0),
                    preset: preset.as_deref(),
                    custom_bones: bones,
                    pose_overrides: pose,
                    keyframes_spec: keyframes,
                    animations_spec: animations,
                    transform: &trs,
                })?;
                rig_joints = joints;
                rig_keyframes = kfs;
                rig_animations = anims;
                sbuf
            }
        };

        let is_rigged = matches!(
            pspec.shape,
            PartShape::Humanoid { .. } | PartShape::Skeleton { .. }
        );
        if !is_rigged {
            transform_mesh_in_place(&mut buf, &trs);
        }

        // Apply gauge-invariant contact snapping (`on` / `against`) using exact post-rotation AABBs.
        if let Some(ref c) = pspec.contact {
            let (cur_lo, cur_hi) = part_bounds(&buf.positions);
            let mut shift = [0.0; 3];
            if let Some(ref target) = c.on {
                let ti = by_name[target.as_str()];
                let (t_lo, t_hi) = world_bounds[ti].unwrap();
                shift[1] += t_hi[1] - cur_lo[1];
                if c.align_center {
                    let tcx = 0.5 * (t_lo[0] + t_hi[0]);
                    let tcz = 0.5 * (t_lo[2] + t_hi[2]);
                    let ccx = 0.5 * (cur_lo[0] + cur_hi[0]);
                    let ccz = 0.5 * (cur_lo[2] + cur_hi[2]);
                    // Keep `pspec.pos[0, 2]` as a local offset relative to the target's XZ center.
                    shift[0] += tcx - ccx + pspec.pos[0];
                    shift[2] += tcz - ccz + pspec.pos[2];
                }
            }
            if let Some(ref target) = c.against {
                let ti = by_name[target.as_str()];
                let (t_lo, t_hi) = world_bounds[ti].unwrap();
                let side = c
                    .side
                    .as_deref()
                    .unwrap_or("+x")
                    .trim()
                    .to_ascii_lowercase();
                let (cur_lo_s, cur_hi_s) = (v_add(cur_lo, shift), v_add(cur_hi, shift));
                match side.as_str() {
                    "+x" => shift[0] += t_hi[0] - cur_lo_s[0],
                    "-x" => shift[0] += t_lo[0] - cur_hi_s[0],
                    "+y" => shift[1] += t_hi[1] - cur_lo_s[1],
                    "-y" => shift[1] += t_lo[1] - cur_hi_s[1],
                    "+z" => shift[2] += t_hi[2] - cur_lo_s[2],
                    "-z" => shift[2] += t_lo[2] - cur_hi_s[2],
                    other => {
                        return Err(EngineError::msg(format!(
                            "invalid `contact.side` `{other}`; expected +x, -x, +y, -y, +z, or -z"
                        )));
                    }
                }
                if c.align_center {
                    let (cur_lo_a, cur_hi_a) = (v_add(cur_lo, shift), v_add(cur_hi, shift));
                    let axis = match side.as_str() {
                        "+x" | "-x" => 0,
                        "+y" | "-y" => 1,
                        _ => 2,
                    };
                    for ax in 0..3 {
                        if ax == axis || (ax == 1 && c.on.is_some()) {
                            continue;
                        }
                        let tc = 0.5 * (t_lo[ax] + t_hi[ax]);
                        let cc = 0.5 * (cur_lo_a[ax] + cur_hi_a[ax]);
                        shift[ax] += tc - cc + pspec.pos[ax];
                    }
                }
            }
            if shift.iter().any(|&v| v.abs() > 1e-12) {
                for p in &mut buf.positions {
                    p[0] += shift[0] as f32;
                    p[1] += shift[1] as f32;
                    p[2] += shift[2] as f32;
                }
                if is_rigged {
                    if let Some(root) = rig_joints.first_mut() {
                        root.translation[0] += shift[0] as f32;
                        root.translation[1] += shift[1] as f32;
                        root.translation[2] += shift[2] as f32;
                    }
                    for j in &mut rig_joints {
                        j.world_bind_pos[0] += shift[0] as f32;
                        j.world_bind_pos[1] += shift[1] as f32;
                        j.world_bind_pos[2] += shift[2] as f32;
                    }
                    for kf in rig_keyframes
                        .iter_mut()
                        .chain(rig_animations.values_mut().flatten())
                    {
                        if let Some(rt) = &mut kf.root_translation {
                            rt[0] += shift[0] as f32;
                            rt[1] += shift[1] as f32;
                            rt[2] += shift[2] as f32;
                        }
                    }
                }
                trs.t = v_add(trs.t, shift);
            }
        }

        total_tris += buf.indices.len();
        if total_tris > MAX_SYNTH_TRIANGLES {
            return Err(EngineError::msg(format!(
                "synthesized scene exceeds {MAX_SYNTH_TRIANGLES} triangle budget"
            )));
        }

        let bnd = part_bounds(&buf.positions);
        world_trs[idx] = Some(trs);
        world_bounds[idx] = Some(bnd);
        let pbr_rough = pspec.roughness.unwrap_or(0.85).clamp(0.0, 1.0);
        let pbr_metal = pspec.metallic.unwrap_or(0.0).clamp(0.0, 1.0);
        let pbr_emissive = pspec.emissive.unwrap_or([0.0; 3]);
        if let Some(colors) = humanoid_colors {
            for mut sub in split_humanoid_by_region_colors(&pspec.name, buf, colors, color) {
                sub.roughness = pbr_rough;
                sub.metallic = pbr_metal;
                sub.emissive = pbr_emissive;
                sub.hidden = pspec.hidden;
                compiled_parts.push(sub);
            }
        } else {
            let mut part = buf.into_part(pspec.name.clone(), color);
            part.roughness = pbr_rough;
            part.metallic = pbr_metal;
            part.emissive = pbr_emissive;
            part.attached_joint = attached_joint;
            part.hidden = pspec.hidden;
            compiled_parts.push(part);
        }
    }

    // Compute overall bounds and optionally ground base to y = 0 / center XZ.
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for part in &compiled_parts {
        let (pl, ph) = part_bounds(&part.positions);
        for ax in 0..3 {
            lo[ax] = lo[ax].min(pl[ax]);
            hi[ax] = hi[ax].max(ph[ax]);
        }
    }
    let mut global_shift = [0.0; 3];
    if spec.ground_base && lo[1].is_finite() {
        global_shift[1] = -lo[1];
    }
    if spec.center_xz && lo[0].is_finite() && lo[2].is_finite() {
        global_shift[0] = -0.5 * (lo[0] + hi[0]);
        global_shift[2] = -0.5 * (lo[2] + hi[2]);
    }
    if global_shift.iter().any(|&v| v.abs() > 1e-12) {
        for part in &mut compiled_parts {
            for p in &mut part.positions {
                p[0] += global_shift[0] as f32;
                p[1] += global_shift[1] as f32;
                p[2] += global_shift[2] as f32;
            }
        }
        if let Some(root) = rig_joints.first_mut() {
            root.translation[0] += global_shift[0] as f32;
            root.translation[1] += global_shift[1] as f32;
            root.translation[2] += global_shift[2] as f32;
        }
        for j in &mut rig_joints {
            j.world_bind_pos[0] += global_shift[0] as f32;
            j.world_bind_pos[1] += global_shift[1] as f32;
            j.world_bind_pos[2] += global_shift[2] as f32;
        }
        for kf in rig_keyframes
            .iter_mut()
            .chain(rig_animations.values_mut().flatten())
        {
            if let Some(rt) = &mut kf.root_translation {
                rt[0] += global_shift[0] as f32;
                rt[1] += global_shift[1] as f32;
                rt[2] += global_shift[2] as f32;
            }
        }
        lo = v_add(lo, global_shift);
        hi = v_add(hi, global_shift);
    }

    Ok(CompiledScene {
        parts: compiled_parts,
        joints: rig_joints,
        keyframes: rig_keyframes,
        animations: rig_animations,
        bounds_min: lo,
        bounds_max: hi,
    })
}

// ---------------------------------------------------------------------------
// glTF 2.0 Binary (`.glb`) Encoder
// ---------------------------------------------------------------------------

struct BinWriter {
    buf: Vec<u8>,
    views: Vec<Value>,
    accessors: Vec<Value>,
}

impl BinWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            views: Vec::new(),
            accessors: Vec::new(),
        }
    }

    fn pad4(&mut self) {
        while !self.buf.len().is_multiple_of(4) {
            self.buf.push(0);
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> (usize, usize) {
        self.pad4();
        let offset = self.buf.len();
        self.buf.extend_from_slice(bytes);
        let len = bytes.len();
        self.pad4();
        let view_idx = self.views.len();
        self.views.push(json!({
            "buffer": 0,
            "byteOffset": offset,
            "byteLength": len,
        }));
        (view_idx, len)
    }

    fn push_vec3_f32(&mut self, data: &[[f32; 3]], with_minmax: bool) -> usize {
        let mut raw = Vec::with_capacity(data.len() * 12);
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for v in data {
            for ax in 0..3 {
                raw.extend_from_slice(&v[ax].to_le_bytes());
                lo[ax] = lo[ax].min(v[ax]);
                hi[ax] = hi[ax].max(v[ax]);
            }
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        let mut obj = json!({
            "bufferView": view,
            "componentType": 5126,
            "count": data.len(),
            "type": "VEC3",
        });
        if with_minmax && !data.is_empty() {
            obj["min"] = json!(lo);
            obj["max"] = json!(hi);
        }
        self.accessors.push(obj);
        acc
    }

    fn push_vec4_f32(&mut self, data: &[[f32; 4]]) -> usize {
        let mut raw = Vec::with_capacity(data.len() * 16);
        for v in data {
            for &c in v {
                raw.extend_from_slice(&c.to_le_bytes());
            }
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": 5126,
            "count": data.len(),
            "type": "VEC4",
        }));
        acc
    }

    fn push_vec4_u16(&mut self, data: &[[u16; 4]]) -> usize {
        let mut raw = Vec::with_capacity(data.len() * 8);
        for v in data {
            for &c in v {
                raw.extend_from_slice(&c.to_le_bytes());
            }
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": 5123,
            "count": data.len(),
            "type": "VEC4",
        }));
        acc
    }

    fn push_scalar_f32(&mut self, data: &[f32], with_minmax: bool) -> usize {
        let mut raw = Vec::with_capacity(data.len() * 4);
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for &v in data {
            raw.extend_from_slice(&v.to_le_bytes());
            lo = lo.min(v);
            hi = hi.max(v);
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        let mut obj = json!({
            "bufferView": view,
            "componentType": 5126,
            "count": data.len(),
            "type": "SCALAR",
        });
        if with_minmax && !data.is_empty() {
            obj["min"] = json!([lo]);
            obj["max"] = json!([hi]);
        }
        self.accessors.push(obj);
        acc
    }

    fn push_indices_u32(&mut self, tris: &[[u32; 3]]) -> usize {
        let mut raw = Vec::with_capacity(tris.len() * 12);
        for t in tris {
            for &i in t {
                raw.extend_from_slice(&i.to_le_bytes());
            }
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": 5125,
            "count": tris.len() * 3,
            "type": "SCALAR",
        }));
        acc
    }

    fn push_mat4_f32(&mut self, mats: &[[f32; 16]]) -> usize {
        let mut raw = Vec::with_capacity(mats.len() * 64);
        for mat in mats {
            for &c in mat {
                raw.extend_from_slice(&c.to_le_bytes());
            }
        }
        let (view, _) = self.push_bytes(&raw);
        let acc = self.accessors.len();
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": 5126,
            "count": mats.len(),
            "type": "MAT4",
        }));
        acc
    }
}

/// Encode a [`CompiledScene`] into a spec-compliant glTF 2.0 binary (`.glb`) byte vector.
pub fn encode_glb(scene: &CompiledScene) -> Result<Vec<u8>> {
    encode_glb_with_hash(scene, None)
}

/// Encode a [`CompiledScene`] into `.glb`, optionally stamping `asset.extras.kerfSynthHash` so
/// declarative `Step::Synth` recipes skip recompiling unchanged assets.
pub fn encode_glb_with_hash(scene: &CompiledScene, synth_hash: Option<&str>) -> Result<Vec<u8>> {
    if scene.parts.is_empty() {
        return Err(EngineError::msg("cannot encode empty scene to GLB"));
    }
    let mut bin = BinWriter::new();
    let mut materials: Vec<Value> = Vec::new();
    let mut meshes: Vec<Value> = Vec::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut scene_roots: Vec<usize> = Vec::new();
    let mut skins: Vec<Value> = Vec::new();
    let mut animations: Vec<Value> = Vec::new();

    // Optional skeleton joint nodes come first so joint node indices are stable `0..joints.len()`.
    let has_skin = !scene.joints.is_empty();
    let mut joint_children: Vec<Vec<usize>> = vec![Vec::new(); scene.joints.len()];
    for (idx, j) in scene.joints.iter().enumerate() {
        if let Some(p) = j.parent {
            joint_children[p].push(idx);
        }
    }
    for (idx, j) in scene.joints.iter().enumerate() {
        let mut node = json!({
            "name": j.name,
            "translation": j.translation,
            "rotation": j.rotation,
        });
        if !joint_children[idx].is_empty() {
            node["children"] = json!(joint_children[idx]);
        }
        nodes.push(node);
        if j.parent.is_none() {
            scene_roots.push(idx);
        }
    }

    if has_skin {
        let joint_indices: Vec<usize> = (0..scene.joints.len()).collect();
        // Column-major inverse bind matrices `IBM = R(world_bind_rot)^(-1) * T(-world_bind_pos)`
        // so `M_joint * IBM == I` at bind pose even when the rig has non-identity `rot` (eliminates
        // double-rotation of pre-transformed bind vertices).
        let ibm: Vec<[f32; 16]> = scene
            .joints
            .iter()
            .map(|j| {
                let [x, y, z] = j.world_bind_pos;
                let q = [
                    f64::from(j.world_bind_rot[0]),
                    f64::from(j.world_bind_rot[1]),
                    f64::from(j.world_bind_rot[2]),
                    f64::from(j.world_bind_rot[3]),
                ];
                // Columns of R_inv = R^T are the images of the canonical basis under `quat_inv_rot(q, ·)`.
                let c0 = quat_inv_rot(q, [1.0, 0.0, 0.0]);
                let c1 = quat_inv_rot(q, [0.0, 1.0, 0.0]);
                let c2 = quat_inv_rot(q, [0.0, 0.0, 1.0]);
                let t = quat_inv_rot(q, [-f64::from(x), -f64::from(y), -f64::from(z)]);
                [
                    c0[0] as f32,
                    c0[1] as f32,
                    c0[2] as f32,
                    0.0, // col 0
                    c1[0] as f32,
                    c1[1] as f32,
                    c1[2] as f32,
                    0.0, // col 1
                    c2[0] as f32,
                    c2[1] as f32,
                    c2[2] as f32,
                    0.0, // col 2
                    t[0] as f32,
                    t[1] as f32,
                    t[2] as f32,
                    1.0, // col 3
                ]
            })
            .collect();
        let ibm_acc = bin.push_mat4_f32(&ibm);
        skins.push(json!({
            "inverseBindMatrices": ibm_acc,
            "joints": joint_indices,
        }));
    }

    // Collect any part names toggled by animation `visible` channels so we never merge them away.
    let mut ever_toggled: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for kf in scene
        .keyframes
        .iter()
        .chain(scene.animations.values().flatten())
    {
        for name in kf.visible.keys() {
            ever_toggled.insert(name.as_str());
        }
    }

    // Consolidate multiple static non-toggled rigid bone-attached parts that share the exact same
    // `(attached_joint, color, roughness, metallic, emissive)` into one mesh node under that bone,
    // cutting glTF node count ~4-5x on multi-strand hair/clothing rigs while preserving single
    // named bone attachments and every `visible`-toggled expression/prop part verbatim.
    type MergeKey = (usize, [u32; 3], u32, u32, [u32; 3]);
    let mut group_counts: HashMap<MergeKey, usize> = HashMap::new();
    let merge_key = |part: &TriPart| -> Option<MergeKey> {
        let j_idx = part.attached_joint?;
        if part.hidden || ever_toggled.contains(part.name.as_str()) {
            return None;
        }
        Some((
            j_idx,
            part.color.map(f32::to_bits),
            part.roughness.to_bits(),
            part.metallic.to_bits(),
            part.emissive.map(f32::to_bits),
        ))
    };
    for part in &scene.parts {
        if !part.positions.is_empty()
            && !part.indices.is_empty()
            && let Some(key) = merge_key(part)
        {
            *group_counts.entry(key).or_default() += 1;
        }
    }
    let mut merged_parts: Vec<TriPart> = Vec::with_capacity(scene.parts.len());
    let mut merged_idx: HashMap<MergeKey, usize> = HashMap::new();
    for part in &scene.parts {
        if part.positions.is_empty() || part.indices.is_empty() {
            continue;
        }
        if let Some(key) = merge_key(part)
            && group_counts.get(&key).copied().unwrap_or(0) >= 2
        {
            if let Some(&dst_i) = merged_idx.get(&key) {
                let dst = &mut merged_parts[dst_i];
                let base = dst.positions.len() as u32;
                dst.positions.extend_from_slice(&part.positions);
                dst.normals.extend_from_slice(&part.normals);
                dst.indices.extend(
                    part.indices
                        .iter()
                        .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
                );
                continue;
            }
            let dst_i = merged_parts.len();
            merged_idx.insert(key, dst_i);
            merged_parts.push(part.clone());
            continue;
        }
        merged_parts.push(part.clone());
    }

    // Mesh nodes (one mesh per part for clean per-part material coloring and structure).
    // Track part name -> node index so keyframed `visible` toggles can target any part node.
    let mut part_nodes: HashMap<String, (usize, bool)> = HashMap::new();
    let mut uses_emissive_strength = false;
    for part in &merged_parts {
        if part.positions.is_empty() || part.indices.is_empty() {
            continue;
        }
        let mat_idx = materials.len();
        let mut mat = json!({
            "name": part.name,
            "pbrMetallicRoughness": {
                "baseColorFactor": [part.color[0], part.color[1], part.color[2], 1.0],
                "metallicFactor": part.metallic,
                "roughnessFactor": part.roughness,
            }
        });
        if part.emissive.iter().any(|&v| v > 0.0) {
            let max_e = part.emissive.iter().copied().fold(0.0f32, f32::max);
            if max_e > 1.0 {
                uses_emissive_strength = true;
                mat["emissiveFactor"] = json!([
                    part.emissive[0] / max_e,
                    part.emissive[1] / max_e,
                    part.emissive[2] / max_e,
                ]);
                mat["extensions"] = json!({
                    "KHR_materials_emissive_strength": {
                        "emissiveStrength": max_e,
                    }
                });
            } else {
                mat["emissiveFactor"] = json!(part.emissive);
            }
        }
        materials.push(mat);
        let local_positions: Vec<[f32; 3]>;
        let pos_slice: &[[f32; 3]] = if let Some(j_idx) = part.attached_joint
            && let Some(j) = scene.joints.get(j_idx)
        {
            let bp = j.world_bind_pos;
            local_positions = part
                .positions
                .iter()
                .map(|p| [p[0] - bp[0], p[1] - bp[1], p[2] - bp[2]])
                .collect();
            &local_positions
        } else {
            &part.positions
        };
        let pos_acc = bin.push_vec3_f32(pos_slice, true);
        let nrm_acc = bin.push_vec3_f32(&part.normals, false);
        let idx_acc = bin.push_indices_u32(&part.indices);
        let mut attrs = json!({
            "POSITION": pos_acc,
            "NORMAL": nrm_acc,
        });
        let part_skinned = has_skin
            && part.attached_joint.is_none()
            && part.joints.is_some()
            && part.weights.is_some();
        if let (Some(j), Some(w)) = (&part.joints, &part.weights)
            && part_skinned
        {
            attrs["JOINTS_0"] = json!(bin.push_vec4_u16(j));
            attrs["WEIGHTS_0"] = json!(bin.push_vec4_f32(w));
        }
        let mesh_idx = meshes.len();
        meshes.push(json!({
            "name": part.name,
            "primitives": [{
                "attributes": attrs,
                "indices": idx_acc,
                "material": mat_idx,
                "mode": 4,
            }]
        }));
        let node_idx = nodes.len();
        let mut node = json!({
            "name": part.name,
            "mesh": mesh_idx,
        });
        if part_skinned {
            node["skin"] = json!(0);
        }
        if part.hidden {
            node["scale"] = json!([0.0f32, 0.0f32, 0.0f32]);
        }
        nodes.push(node);
        part_nodes.insert(part.name.clone(), (node_idx, !part.hidden));
        if let Some(j_idx) = part.attached_joint
            && j_idx < scene.joints.len()
        {
            joint_children[j_idx].push(node_idx);
            nodes[j_idx]["children"] = json!(joint_children[j_idx]);
        } else {
            scene_roots.push(node_idx);
        }
    }

    // Keyframed rig animations: primary `"Action"` (from `scene.keyframes`) plus any named clips.
    let mut anim_list: Vec<(&str, &[RigKeyframe])> = Vec::new();
    if scene.keyframes.len() >= 2 {
        anim_list.push(("Action", &scene.keyframes));
    }
    for (name, kfs) in &scene.animations {
        if kfs.len() >= 2 {
            anim_list.push((name.as_str(), kfs.as_slice()));
        }
    }
    if has_skin {
        for (anim_name, kfs_raw) in anim_list {
            let all_step = kfs_raw.iter().all(|k| k.step);
            let any_step = kfs_raw.iter().any(|k| k.step);
            // Expand mixed linear+step animations by inserting a pre-step hold keyframe `(t - 1e-4)`
            // carrying the previous pose so smooth segments stay `LINEAR` while step frames snap cleanly.
            let expanded: Vec<RigKeyframe>;
            let (kfs, interp): (&[RigKeyframe], &str) = if all_step {
                (kfs_raw, "STEP")
            } else if any_step {
                let mut out = Vec::with_capacity(kfs_raw.len() * 2);
                for (i, kf) in kfs_raw.iter().enumerate() {
                    if i > 0 && kf.step {
                        let prev = &kfs_raw[i - 1];
                        let t_hold = (kf.time - 1e-4).max(prev.time + 1e-5);
                        if t_hold < kf.time {
                            let mut hold = prev.clone();
                            hold.time = t_hold;
                            hold.visible.clear();
                            hold.step = false;
                            out.push(hold);
                        }
                    }
                    out.push(kf.clone());
                }
                expanded = out;
                (&expanded, "LINEAR")
            } else {
                (kfs_raw, "LINEAR")
            };
            let times: Vec<f32> = kfs.iter().map(|k| k.time).collect();
            let time_acc = bin.push_scalar_f32(&times, true);
            let mut samplers: Vec<Value> = Vec::new();
            let mut channels: Vec<Value> = Vec::new();

            // Root translation channel if any keyframe moves root.
            if kfs.iter().any(|k| k.root_translation.is_some()) {
                let base_t = scene.joints[0].translation;
                let vals: Vec<[f32; 3]> = kfs
                    .iter()
                    .map(|k| k.root_translation.unwrap_or(base_t))
                    .collect();
                let out_acc = bin.push_vec3_f32(&vals, false);
                let s_idx = samplers.len();
                samplers.push(json!({
                    "input": time_acc,
                    "output": out_acc,
                    "interpolation": interp,
                }));
                channels.push(json!({
                    "sampler": s_idx,
                    "target": { "node": 0, "path": "translation" },
                }));
            }

            // Joint rotation channels (with shortest-path quaternion hemisphere continuity).
            for (j_idx, joint) in scene.joints.iter().enumerate() {
                let base_q = joint.rotation;
                let mut vals: Vec<[f32; 4]> = kfs
                    .iter()
                    .map(|k| k.rotations.get(&j_idx).copied().unwrap_or(base_q))
                    .collect();
                for qi in 1..vals.len() {
                    let prev = vals[qi - 1];
                    let cur = vals[qi];
                    let dot =
                        prev[0] * cur[0] + prev[1] * cur[1] + prev[2] * cur[2] + prev[3] * cur[3];
                    if dot < 0.0 {
                        vals[qi] = [-cur[0], -cur[1], -cur[2], -cur[3]];
                    }
                }
                let out_acc = bin.push_vec4_f32(&vals);
                let s_idx = samplers.len();
                samplers.push(json!({
                    "input": time_acc,
                    "output": out_acc,
                    "interpolation": interp,
                }));
                channels.push(json!({
                    "sampler": s_idx,
                    "target": { "node": j_idx, "path": "rotation" },
                }));
            }

            // STEP `scale` visibility channels for any part toggled in `visible`.
            let mut toggled_parts: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for kf in kfs {
                for name in kf.visible.keys() {
                    toggled_parts.insert(name.as_str());
                }
            }
            for part_name in toggled_parts {
                let Some(&(node_idx, default_vis)) = part_nodes.get(part_name) else {
                    continue;
                };
                let mut cur_vis = default_vis;
                let vals: Vec<[f32; 3]> = kfs
                    .iter()
                    .map(|kf| {
                        if let Some(&v) = kf.visible.get(part_name) {
                            cur_vis = v;
                        }
                        if cur_vis {
                            [1.0, 1.0, 1.0]
                        } else {
                            [0.0, 0.0, 0.0]
                        }
                    })
                    .collect();
                let out_acc = bin.push_vec3_f32(&vals, false);
                let s_idx = samplers.len();
                samplers.push(json!({
                    "input": time_acc,
                    "output": out_acc,
                    "interpolation": "STEP",
                }));
                channels.push(json!({
                    "sampler": s_idx,
                    "target": { "node": node_idx, "path": "scale" },
                }));
            }

            animations.push(json!({
                "name": anim_name,
                "samplers": samplers,
                "channels": channels,
            }));
        }
    }

    let mut asset = json!({ "version": "2.0", "generator": "industrial-kerf-synth" });
    if let Some(hash) = synth_hash {
        asset["extras"] = json!({ "kerfSynthHash": hash });
    }
    let mut gltf = json!({
        "asset": asset,
        "scene": 0,
        "scenes": [{ "nodes": scene_roots }],
        "nodes": nodes,
        "meshes": meshes,
        "materials": materials,
        "accessors": bin.accessors,
        "bufferViews": bin.views,
        "buffers": [{ "byteLength": bin.buf.len() }],
    });
    if !skins.is_empty() {
        gltf["skins"] = json!(skins);
    }
    if !animations.is_empty() {
        gltf["animations"] = json!(animations);
    }
    if uses_emissive_strength {
        gltf["extensionsUsed"] = json!(["KHR_materials_emissive_strength"]);
    }

    let mut json_bytes = serde_json::to_vec(&gltf)
        .map_err(|e| EngineError::msg(format!("failed to serialize glTF JSON: {e}")))?;
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    let bin_bytes = bin.buf;
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin_bytes.len();
    let mut out = Vec::with_capacity(total_len);
    // GLB header
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total_len as u32).to_le_bytes());
    // JSON chunk
    out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    out.extend_from_slice(&json_bytes);
    // BIN chunk
    out.extend_from_slice(&(bin_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
    out.extend_from_slice(&bin_bytes);
    Ok(out)
}

/// Fast header-only read of the embedded `asset.extras.kerfSynthHash` stamp from an existing `.glb`.
pub fn read_glb_synth_hash(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 20];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"glTF" || u32::from_le_bytes(hdr[16..20].try_into().ok()?) != 0x4E4F_534A {
        return None;
    }
    let json_len = u32::from_le_bytes(hdr[12..16].try_into().ok()?) as usize;
    if json_len == 0 || json_len > 32 * 1024 * 1024 {
        return None;
    }
    let mut json_buf = vec![0u8; json_len];
    f.read_exact(&mut json_buf).ok()?;
    let root: Value = serde_json::from_slice(&json_buf).ok()?;
    root.get("asset")?
        .get("extras")?
        .get("kerfSynthHash")?
        .as_str()
        .map(str::to_owned)
}

/// Compile a declarative `Step::Synth` recipe (from `spec=<file.json>`, `json="..."`, or a
/// parametric `kind=character|chair|...` preset) and write its `.glb` to `out_path`.
pub fn run_synth_step(
    spec_file: Option<&str>,
    params: &BTreeMap<String, String>,
    project_dir: &Path,
    out_path: &Path,
    synth_hash: Option<&str>,
) -> Result<SynthReport> {
    let spec: SynthSceneSpec = if let Some(file) = spec_file {
        let p = Path::new(file);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            project_dir.join(p)
        };
        let raw = std::fs::read_to_string(&resolved).map_err(|e| {
            EngineError::msg(format!("reading synth spec {}: {e}", resolved.display()))
        })?;
        serde_json::from_str(&raw).map_err(|e| {
            EngineError::msg(format!("parsing synth spec {}: {e}", resolved.display()))
        })?
    } else if let Some(inline_json) = params.get("json") {
        serde_json::from_str(inline_json)
            .map_err(|e| EngineError::msg(format!("parsing inline synth json: {e}")))?
    } else {
        super::synth_presets::build_preset_spec(params)?
    };
    let scene = compile_scene(&spec)?;
    let bytes = encode_glb_with_hash(&scene, synth_hash)?;
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, &bytes)?;
    Ok(SynthReport {
        path: out_path.display().to_string(),
        parts: scene.parts.len(),
        vertices: scene.vertex_count(),
        triangles: scene.triangle_count(),
        joints: scene.joints.len(),
        closed: scene.is_closed(),
        size: scene.size(),
        animation_seconds: scene.animation_seconds(),
        animations: scene.animation_names(),
        bytes: bytes.len(),
    })
}

/// Ensure every `media` with a declarative `Step::Synth` in `project` has an up-to-date `.glb` on
/// disk, compiling only assets that are missing or whose SHA-256 recipe fingerprint changed.
pub fn materialize_project_synth(
    project: &kerf_model::Project,
    project_dir: &Path,
) -> Result<usize> {
    use sha2::{Digest, Sha256};
    let mut compiled = 0usize;
    for media in &project.media {
        for step in &media.steps {
            let kerf_model::making::Step::Synth { to, spec, params } = step else {
                continue;
            };
            if to != kerf_model::making::OUT {
                continue;
            }
            let target = {
                let p = Path::new(&media.path);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    project_dir.join(p)
                }
            };
            let mut hasher = Sha256::new();
            hasher.update(b"kerf-synth-v2:");
            for word in step.words() {
                hasher.update(word.as_bytes());
                hasher.update(b"\0");
            }
            if let Some(spec_path) = spec {
                let sp = Path::new(spec_path);
                let resolved = if sp.is_absolute() {
                    sp.to_path_buf()
                } else {
                    project_dir.join(sp)
                };
                if let Ok(bytes) = std::fs::read(&resolved) {
                    hasher.update(&bytes);
                }
            }
            let hash = format!("{:x}", hasher.finalize());
            if target.is_file() && read_glb_synth_hash(&target).as_deref() == Some(hash.as_str()) {
                continue;
            }
            run_synth_step(spec.as_deref(), params, project_dir, &target, Some(&hash))?;
            compiled += 1;
        }
    }
    Ok(compiled)
}

/// Compile `spec` and write it as a `.glb` file to `out_path`, returning geometry telemetry.
pub fn write_synth_glb(
    spec: &SynthSceneSpec,
    out_path: &Path,
    rel_label: &str,
) -> Result<(CompiledScene, SynthReport)> {
    let scene = compile_scene(spec)?;
    let bytes = encode_glb(&scene)?;
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, &bytes)?;
    let report = SynthReport {
        path: rel_label.to_owned(),
        parts: scene.parts.len(),
        vertices: scene.vertex_count(),
        triangles: scene.triangle_count(),
        joints: scene.joints.len(),
        closed: scene.is_closed(),
        size: scene.size(),
        animation_seconds: scene.animation_seconds(),
        animations: scene.animation_names(),
        bytes: bytes.len(),
    };
    Ok((scene, report))
}

/// Compute gauge-fixed Kerf clip placement `(x, y, z, scale)` from a monocular 2D screen box
/// `[x0, y0, x1, y1]` (normalized `0..=1`) intersected against a horizontal support plane
/// `ground_y` (in Kerf frame-height coordinates, `0 = frame center`, `+0.5 = bottom of frame`).
///
/// Quotients out the monocular $Sim(3)$ scale-depth gauge by fixing the bottom-center contact ray
/// onto the gauge section `y_world = ground_y`, then deriving exact metric height and scale from
/// the top-to-bottom angular span of `bbox`.
pub fn gauge_place_from_bbox(
    bbox: [f64; 4],
    aspect: f64,
    fov_deg: f64,
    ground_y: f64,
    clip_height: f64,
) -> Result<(f64, f64, f64, f64)> {
    let w = (aspect.max(1e-3) * 10_000.0).round().max(1.0) as usize;
    super::adjoint_fit::AdjointCamera::resting(w, 10_000, fov_deg).gauge_place_from_bbox(
        bbox,
        ground_y,
        clip_height,
    )
}

/// Decoded raw vertices and triangle indices from a binary glTF 2.0 (`.glb`) file.
pub type GlbGeometry = (Vec<[f32; 3]>, Vec<[u32; 3]>);

/// Read vertices and triangle indices (in glTF Y-up space) from a `.glb` binary file for
/// round-trip verification and in-memory Reynolds-Transport adjoint fitting.
pub fn read_glb_geometry(path: &Path) -> Result<GlbGeometry> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 20 || &bytes[0..4] != b"glTF" {
        return Err(EngineError::msg(format!(
            "`{}` is not a binary glTF 2.0 (.glb) file",
            path.display()
        )));
    }
    let read_u32 = |at: usize| -> Result<usize> {
        let slice = bytes
            .get(at..at + 4)
            .ok_or_else(|| EngineError::msg("truncated GLB header"))?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize)
    };
    let json_len = read_u32(12)?;
    let json_end = 20 + json_len;
    let json_bytes = bytes
        .get(20..json_end)
        .ok_or_else(|| EngineError::msg("truncated GLB JSON chunk"))?;
    let root: Value = serde_json::from_slice(json_bytes)
        .map_err(|e| EngineError::msg(format!("invalid GLB JSON: {e}")))?;
    let bin_start = json_end + 8;
    let bin_len = if bytes.len() >= bin_start {
        read_u32(json_end)?
    } else {
        0
    };
    let bin = bytes.get(bin_start..bin_start + bin_len).unwrap_or(&[]);

    let accessors = root["accessors"]
        .as_array()
        .ok_or_else(|| EngineError::msg("GLB missing accessors"))?;
    let views = root["bufferViews"]
        .as_array()
        .ok_or_else(|| EngineError::msg("GLB missing bufferViews"))?;
    let meshes = root["meshes"]
        .as_array()
        .ok_or_else(|| EngineError::msg("GLB missing meshes"))?;

    let slice_of = |acc_idx: usize| -> Result<(&[u8], usize, u64, usize)> {
        let acc = accessors
            .get(acc_idx)
            .ok_or_else(|| EngineError::msg("GLB accessor index out of bounds"))?;
        let bv_idx = acc["bufferView"]
            .as_u64()
            .ok_or_else(|| EngineError::msg("GLB accessor missing bufferView"))?
            as usize;
        let bv = views
            .get(bv_idx)
            .ok_or_else(|| EngineError::msg("GLB bufferView index out of bounds"))?;
        let bv_off = bv["byteOffset"].as_u64().unwrap_or(0) as usize;
        let bv_len = bv["byteLength"].as_u64().unwrap_or(0) as usize;
        let acc_off = acc["byteOffset"].as_u64().unwrap_or(0) as usize;
        let start = bv_off
            .checked_add(acc_off)
            .ok_or_else(|| EngineError::msg("GLB accessor offset overflow"))?;
        let bv_end = bv_off
            .checked_add(bv_len)
            .ok_or_else(|| EngineError::msg("GLB bufferView length overflow"))?;
        if start > bv_end {
            return Err(EngineError::msg("GLB accessor offset past bufferView end"));
        }
        let count = acc["count"].as_u64().unwrap_or(0) as usize;
        let comp = acc["componentType"].as_u64().unwrap_or(0);
        let stride = bv["byteStride"].as_u64().unwrap_or(0) as usize;
        let data = bin
            .get(start..bv_end)
            .ok_or_else(|| EngineError::msg("GLB bufferView out of bounds"))?;
        Ok((data, count, comp, stride))
    };

    // Compute world 4x4 column-major transforms for every glTF node (supporting TRS and matrix
    // hierarchies) so external Blender/Mixamo `.glb` files preserve cm-to-m scale & orientation.
    let nodes = root["nodes"].as_array();
    let mut node_worlds: Vec<[f64; 16]> = Vec::new();
    let mut mesh_instances: Vec<(usize, [f64; 16])> = Vec::new();
    let mul_mat4 = |a: [f64; 16], b: [f64; 16]| -> [f64; 16] {
        let mut out = [0.0f64; 16];
        for col in 0..4 {
            for row in 0..4 {
                out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum::<f64>();
            }
        }
        out
    };
    let ident4 = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    let local_mat4 = |node: &Value| -> [f64; 16] {
        if let Some(m) = node["matrix"].as_array()
            && m.len() == 16
        {
            let mut out = ident4;
            for (i, v) in m.iter().enumerate() {
                out[i] = v.as_f64().unwrap_or(ident4[i]);
            }
            return out;
        }
        let t = node["translation"].as_array().map_or([0.0; 3], |a| {
            [
                a.first().and_then(Value::as_f64).unwrap_or(0.0),
                a.get(1).and_then(Value::as_f64).unwrap_or(0.0),
                a.get(2).and_then(Value::as_f64).unwrap_or(0.0),
            ]
        });
        let r = node["rotation"]
            .as_array()
            .map_or([0.0, 0.0, 0.0, 1.0], |a| {
                [
                    a.first().and_then(Value::as_f64).unwrap_or(0.0),
                    a.get(1).and_then(Value::as_f64).unwrap_or(0.0),
                    a.get(2).and_then(Value::as_f64).unwrap_or(0.0),
                    a.get(3).and_then(Value::as_f64).unwrap_or(1.0),
                ]
            });
        let s = node["scale"].as_array().map_or([1.0; 3], |a| {
            [
                a.first().and_then(Value::as_f64).unwrap_or(1.0),
                a.get(1).and_then(Value::as_f64).unwrap_or(1.0),
                a.get(2).and_then(Value::as_f64).unwrap_or(1.0),
            ]
        });
        let (x, y, z, w) = (r[0], r[1], r[2], r[3]);
        let r00 = 1.0 - 2.0 * (y * y + z * z);
        let r01 = 2.0 * (x * y - z * w);
        let r02 = 2.0 * (x * z + y * w);
        let r10 = 2.0 * (x * y + z * w);
        let r11 = 1.0 - 2.0 * (x * x + z * z);
        let r12 = 2.0 * (y * z - x * w);
        let r20 = 2.0 * (x * z - y * w);
        let r21 = 2.0 * (y * z + x * w);
        let r22 = 1.0 - 2.0 * (x * x + y * y);
        [
            r00 * s[0],
            r10 * s[0],
            r20 * s[0],
            0.0,
            r01 * s[1],
            r11 * s[1],
            r21 * s[1],
            0.0,
            r02 * s[2],
            r12 * s[2],
            r22 * s[2],
            0.0,
            t[0],
            t[1],
            t[2],
            1.0,
        ]
    };
    if let Some(nodes) = nodes
        && !nodes.is_empty()
    {
        let mut parent_of = vec![None::<usize>; nodes.len()];
        for (pi, node) in nodes.iter().enumerate() {
            if let Some(children) = node["children"].as_array() {
                for ch in children {
                    if let Some(ci) = ch.as_u64().map(|v| v as usize)
                        && ci < nodes.len()
                    {
                        parent_of[ci] = Some(pi);
                    }
                }
            }
        }
        node_worlds.resize(nodes.len(), ident4);
        let mut computed = vec![false; nodes.len()];
        for ni in 0..nodes.len() {
            // Walk parent chain iteratively (guarded against cycles).
            let mut chain = Vec::new();
            let mut cur = Some(ni);
            let mut steps = 0;
            while let Some(k) = cur {
                if computed[k] || steps > nodes.len() {
                    break;
                }
                chain.push(k);
                cur = parent_of[k];
                steps += 1;
            }
            for &k in chain.iter().rev() {
                let loc = local_mat4(&nodes[k]);
                node_worlds[k] = match parent_of[k] {
                    Some(p) => mul_mat4(node_worlds[p], loc),
                    None => loc,
                };
                computed[k] = true;
            }
            if let Some(mi) = nodes[ni]["mesh"].as_u64().map(|v| v as usize)
                && mi < meshes.len()
            {
                mesh_instances.push((mi, node_worlds[ni]));
            }
        }
    }
    if mesh_instances.is_empty() {
        for mi in 0..meshes.len() {
            mesh_instances.push((mi, ident4));
        }
    }

    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut indices: Vec<[u32; 3]> = Vec::new();
    for (mesh_idx, world_m) in mesh_instances {
        let Some(prims) = meshes[mesh_idx]["primitives"].as_array() else {
            continue;
        };
        for prim in prims {
            let Some(pos_idx) = prim["attributes"]["POSITION"].as_u64() else {
                continue;
            };
            let (pdata, pcount, pcomp, pstride_raw) = slice_of(pos_idx as usize)?;
            let pstride = pstride_raw.max(12);
            if pcomp != 5126 || (pcount > 0 && (pcount - 1) * pstride + 12 > pdata.len()) {
                continue;
            }
            let base = positions.len() as u32;
            for i in 0..pcount {
                let o = i * pstride;
                let x = f64::from(f32::from_le_bytes([
                    pdata[o],
                    pdata[o + 1],
                    pdata[o + 2],
                    pdata[o + 3],
                ]));
                let y = f64::from(f32::from_le_bytes([
                    pdata[o + 4],
                    pdata[o + 5],
                    pdata[o + 6],
                    pdata[o + 7],
                ]));
                let z = f64::from(f32::from_le_bytes([
                    pdata[o + 8],
                    pdata[o + 9],
                    pdata[o + 10],
                    pdata[o + 11],
                ]));
                let wx = world_m[0] * x + world_m[4] * y + world_m[8] * z + world_m[12];
                let wy = world_m[1] * x + world_m[5] * y + world_m[9] * z + world_m[13];
                let wz = world_m[2] * x + world_m[6] * y + world_m[10] * z + world_m[14];
                positions.push([wx as f32, wy as f32, wz as f32]);
            }
            if let Some(ind_idx) = prim["indices"].as_u64() {
                let (idata, icount, icomp, istride_raw) = slice_of(ind_idx as usize)?;
                let mut flat: Vec<u32> = Vec::with_capacity(icount);
                match icomp {
                    5125 => {
                        let s = istride_raw.max(4);
                        for i in 0..icount {
                            let o = i * s;
                            if o + 4 <= idata.len() {
                                flat.push(u32::from_le_bytes([
                                    idata[o],
                                    idata[o + 1],
                                    idata[o + 2],
                                    idata[o + 3],
                                ]));
                            }
                        }
                    }
                    5123 => {
                        let s = istride_raw.max(2);
                        for i in 0..icount {
                            let o = i * s;
                            if o + 2 <= idata.len() {
                                flat.push(u32::from(u16::from_le_bytes([idata[o], idata[o + 1]])));
                            }
                        }
                    }
                    5121 => {
                        let s = istride_raw.max(1);
                        for i in 0..icount {
                            let o = i * s;
                            if o < idata.len() {
                                flat.push(u32::from(idata[o]));
                            }
                        }
                    }
                    _ => {}
                }
                for tri in flat.as_chunks::<3>().0 {
                    indices.push([base + tri[0], base + tri[1], base + tri[2]]);
                }
            } else {
                for i in (0..pcount).step_by(3) {
                    if i + 2 < pcount {
                        indices.push([base + i as u32, base + i as u32 + 1, base + i as u32 + 2]);
                    }
                }
            }
        }
    }
    if positions.is_empty() || indices.is_empty() {
        return Err(EngineError::msg(
            "GLB contained no readable triangle primitives",
        ));
    }
    Ok((positions, indices))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_glb_json(glb: &[u8]) -> Value {
        let json_len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
        serde_json::from_slice(&glb[20..20 + json_len]).unwrap()
    }

    #[test]
    fn bone_attached_part_follows_joint_rotation_in_compositor() {
        let spec: SynthSceneSpec = serde_json::from_value(json!({
            "parts": [
                {
                    "name": "actor",
                    "shape": "humanoid",
                    "height": 1.6,
                    "color": "#556677",
                    "keyframes": [
                        { "time": 0.0, "pose": { "head": [0.0, 0.0, 0.0] } },
                        { "time": 1.0, "pose": { "head": [0.0, 85.0, 0.0] } }
                    ]
                },
                {
                    "name": "beak",
                    "shape": "box",
                    "size": [0.16, 0.16, 0.45],
                    "bone": "head",
                    "pos": [0.0, 0.04, 0.36],
                    "color": "#ff1010"
                }
            ]
        }))
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let glb_path = dir.path().join("actor.glb");
        let (scene, report) = write_synth_glb(&spec, &glb_path, "actor.glb").unwrap();
        assert_eq!(report.animations, vec!["Action"]);
        let beak_part = scene.parts.iter().find(|p| p.name == "beak").unwrap();
        assert_eq!(beak_part.attached_joint, Some(4)); // `head`

        // Check GLB node hierarchy: `beak` node must be a child of joint 4 (`head`), not a scene root.
        let glb = std::fs::read(&glb_path).unwrap();
        let root = decode_glb_json(&glb);
        let nodes = root["nodes"].as_array().unwrap();
        let beak_idx = nodes
            .iter()
            .position(|n| n["name"].as_str() == Some("beak"))
            .unwrap();
        let head_children: Vec<usize> = nodes[4]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as usize)
            .collect();
        assert!(head_children.contains(&beak_idx));
        let scene_roots: Vec<usize> = root["scenes"][0]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as usize)
            .collect();
        assert!(!scene_roots.contains(&beak_idx));

        // Render via real Compositor at t=0s and t=1s and verify the red `beak` swings horizontally.
        let doc = format!(
            "kerf 1\nproject name=\"bone_attach\"\nsequence s1 rate=30 size=160x160 audio=48000\n  track V1 video\n    clip m1 gen=mesh@1 at=0f dur=60f\n      set file=\"{}\" height=0.7 z=1.6 animation=\"Action\"\n",
            glb_path.display()
        );
        let project = kerf_lang::parse_document(&doc, kerf_model::Catalog::builtin())
            .unwrap()
            .project;
        let comp = kerf_compose::Compositor::new(
            &project,
            kerf_model::Catalog::builtin(),
            &kerf_compose::ComposeOptions::default(),
        )
        .unwrap();

        let red_centroid_x = |at: kerf_model::Time| -> f64 {
            let fr = comp.frame(at, 1.0);
            let (mut sum_x, mut count) = (0.0, 0usize);
            for y in 0..fr.height as usize {
                for x in 0..fr.width as usize {
                    let i = (y * fr.width as usize + x) * 4;
                    let (r, g, b) = (fr.rgba[i], fr.rgba[i + 1], fr.rgba[i + 2]);
                    if r > 140 && r > g.saturating_add(60) && r > b.saturating_add(60) {
                        sum_x += x as f64;
                        count += 1;
                    }
                }
            }
            assert!(count > 10, "expected visible red bone-attached part");
            sum_x / count as f64
        };

        let x0 = red_centroid_x(kerf_model::Time::ZERO);
        let x1 = red_centroid_x(kerf_model::Time::from_seconds(1.0).unwrap());
        assert!(
            (x1 - x0).abs() > 8.0,
            "bone-attached part must move with rotated head joint (x0={x0:.1}, x1={x1:.1})"
        );
    }

    #[test]
    fn humanoid_colors_visibility_step_and_named_animations() {
        let spec: SynthSceneSpec = serde_json::from_value(json!({
            "parts": [
                {
                    "name": "hero",
                    "shape": "humanoid",
                    "height": 1.65,
                    "color": "#cccccc",
                    "colors": {
                        "head": "#ffe0c8",
                        "torso": "#4455aa",
                        "legs": "#222233",
                        "hands": "#ffe0c8",
                        "feet": "#331111"
                    },
                    "keyframes": [
                        {
                            "time": 0.0,
                            "pose": { "pelvis": [0.0, 170.0, 0.0] },
                            "visible": { "prop_sword": false }
                        },
                        {
                            "time": 0.5,
                            "pose": { "pelvis": [0.0, -170.0, 0.0] },
                            "visible": { "prop_sword": true }
                        }
                    ],
                    "animations": {
                        "snap_pose": [
                            { "time": 0.0, "interpolation": "STEP", "preset": "stand" },
                            { "time": 0.4, "interpolation": "STEP", "preset": "wave" }
                        ]
                    }
                },
                {
                    "name": "prop_sword",
                    "shape": "box",
                    "size": [0.05, 0.6, 0.05],
                    "bone": "hand_r",
                    "hidden": true,
                    "color": "#ffd700"
                }
            ]
        }))
        .unwrap();

        let scene = compile_scene(&spec).unwrap();
        assert!(
            scene.parts.len() >= 5,
            "expected humanoid split into colored regions + bone prop, got {}",
            scene.parts.len()
        );
        let glb = encode_glb(&scene).unwrap();
        let root = decode_glb_json(&glb);

        // Named animations exported alongside primary "Action".
        let anims = root["animations"].as_array().unwrap();
        let anim_names: Vec<&str> = anims.iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert_eq!(anim_names, vec!["Action", "snap_pose"]);

        // `prop_sword` node starts hidden (`scale: [0,0,0]`) and gets a STEP `scale` channel.
        let nodes = root["nodes"].as_array().unwrap();
        let sword_idx = nodes
            .iter()
            .position(|n| n["name"].as_str() == Some("prop_sword"))
            .unwrap();
        assert_eq!(nodes[sword_idx]["scale"], json!([0.0, 0.0, 0.0]));

        let action = &anims[0];
        let scale_ch = action["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| {
                c["target"]["node"].as_u64() == Some(sword_idx as u64)
                    && c["target"]["path"].as_str() == Some("scale")
            })
            .expect("expected scale visibility channel for prop_sword");
        let sampler = &action["samplers"][scale_ch["sampler"].as_u64().unwrap() as usize];
        assert_eq!(sampler["interpolation"].as_str(), Some("STEP"));

        // `snap_pose` animation uses STEP interpolation for joints.
        let snap_samplers = anims[1]["samplers"].as_array().unwrap();
        assert!(snap_samplers
            .iter()
            .all(|s| s["interpolation"].as_str() == Some("STEP")));
    }

    #[test]
    fn minkowski_bevel_consolidation_mixed_step_and_preset_materialization() {
        // 1. Analytical Minkowski-sum beveled box: exact 300 tris (not ~8k MT) & closed manifold.
        let beveled_spec: SynthSceneSpec = serde_json::from_value(json!({
            "parts": [{
                "name": "cube",
                "shape": "box",
                "size": [1.0, 0.8, 0.6],
                "bevel": 0.12,
                "color": "#e07080",
                "roughness": 0.4,
                "metallic": 0.15,
                "emissive": [0.2, 0.05, 0.05]
            }]
        }))
        .unwrap();
        let beveled_scene = compile_scene(&beveled_spec).unwrap();
        let part0 = &beveled_scene.parts[0];
        assert_eq!(part0.indices.len(), 300);
        // Verify watertight closed manifold: every quantized undirected edge is shared by >= 2 tris
        // with balanced opposite orientations (zero boundary edges).
        let quant = |p: [f32; 3]| -> [i32; 3] {
            [
                (p[0] * 10_000.0).round() as i32,
                (p[1] * 10_000.0).round() as i32,
                (p[2] * 10_000.0).round() as i32,
            ]
        };
        let mut edge_balance: std::collections::HashMap<([i32; 3], [i32; 3]), i32> =
            std::collections::HashMap::new();
        for &[i0, i1, i2] in &part0.indices {
            let pts = [
                quant(part0.positions[i0 as usize]),
                quant(part0.positions[i1 as usize]),
                quant(part0.positions[i2 as usize]),
            ];
            for (a, b) in [(pts[0], pts[1]), (pts[1], pts[2]), (pts[2], pts[0])] {
                if a < b {
                    *edge_balance.entry((a, b)).or_insert(0) += 1;
                } else if b < a {
                    *edge_balance.entry((b, a)).or_insert(0) -= 1;
                }
            }
        }
        assert!(
            edge_balance.values().all(|&bal| bal == 0),
            "analytical Minkowski beveled box must be a closed orientable manifold"
        );
        let beveled_glb = encode_glb(&beveled_scene).unwrap();
        let beveled_json = decode_glb_json(&beveled_glb);
        let mat0 = &beveled_json["materials"][0];
        assert!(
            (mat0["pbrMetallicRoughness"]["roughnessFactor"]
                .as_f64()
                .unwrap()
                - 0.4)
                .abs()
                < 1e-4
        );
        assert!(
            (mat0["pbrMetallicRoughness"]["metallicFactor"]
                .as_f64()
                .unwrap()
                - 0.15)
                .abs()
                < 1e-4
        );
        assert!((mat0["emissiveFactor"][0].as_f64().unwrap() - 0.2).abs() < 1e-4);

        // 2. Static rigid bone-part consolidation merges >=2 static parts sharing (bone, material),
        //    while keeping visibility-toggled parts separate; mixed STEP+LINEAR keyframes expand cleanly.
        let rig_spec: SynthSceneSpec = serde_json::from_value(json!({
            "parts": [
                {
                    "name": "actor",
                    "shape": "humanoid",
                    "height": 1.6,
                    "keyframes": [
                        { "time": 0.0, "pose": { "head": [0.0, 0.0, 0.0] }, "visible": { "blink": false } },
                        { "time": 0.5, "interpolation": "STEP", "pose": { "head": [0.0, 45.0, 0.0] }, "visible": { "blink": true } },
                        { "time": 1.0, "pose": { "head": [0.0, -20.0, 0.0] }, "visible": { "blink": false } }
                    ]
                },
                { "name": "strand_a", "shape": "box", "size": [0.05, 0.2, 0.05], "bone": "head", "pos": [-0.06, 0.1, 0.0], "color": "#aa5533" },
                { "name": "strand_b", "shape": "box", "size": [0.05, 0.2, 0.05], "bone": "head", "pos": [0.0, 0.1, 0.0], "color": "#aa5533" },
                { "name": "strand_c", "shape": "box", "size": [0.05, 0.2, 0.05], "bone": "head", "pos": [0.06, 0.1, 0.0], "color": "#aa5533" },
                { "name": "blink", "shape": "box", "size": [0.08, 0.02, 0.02], "bone": "head", "pos": [0.0, 0.0, 0.1], "color": "#aa5533", "hidden": true }
            ]
        }))
        .unwrap();
        let rig_scene = compile_scene(&rig_spec).unwrap();
        let rig_glb = encode_glb(&rig_scene).unwrap();
        let rig_json = decode_glb_json(&rig_glb);
        let node_names: Vec<&str> = rig_json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["name"].as_str())
            .collect();
        // 3 static hair strands consolidated into 1 merged node (named after the first), while `blink` remains separate.
        assert!(
            node_names.contains(&"blink"),
            "dynamic part must remain separate: {node_names:?}"
        );
        assert!(
            node_names.contains(&"strand_a")
                && !node_names.contains(&"strand_b")
                && !node_names.contains(&"strand_c"),
            "identical static bone-attached parts must consolidate into 1 node: {node_names:?}"
        );
        // Mixed STEP+LINEAR expands to LINEAR samplers with an inserted hold frame (`t - 1e-4`).
        let action_samplers = rig_json["animations"][0]["samplers"].as_array().unwrap();
        assert!(
            action_samplers
                .iter()
                .any(|s| s["interpolation"].as_str() == Some("LINEAR")),
            "mixed STEP/LINEAR must emit LINEAR samplers with expanded hold frames"
        );

        // 3. Declarative `Step::Synth` auto-materialization + SHA-256 hash skip.
        let dir = tempfile::tempdir().unwrap();
        let doc = concat!(
            "kerf 1\nproject name=\"inline_synth\"\n",
            "media char1 path=\"media/hero.glb\" rate=30 dur=60f\n",
            "  synth {out} kind=character hair=#9a6b52 hair_style=ponytail eyes=#3ec46e anim=\"0;happy;open;0;head=0,10,0|0.5!;smug;smirk;1;head=0,-15,0\"\n",
            "media chair1 path=\"media/chair.glb\" rate=30 dur=60f\n",
            "  synth {out} kind=chair color=#f4d0e0\n",
            "sequence s1 rate=30 size=160x160 audio=48000\n",
            "  track V1 video\n",
            "    clip c1 gen=mesh@1 at=0f dur=60f\n",
            "      set file=\"media/hero.glb\" height=0.7 z=1.5\n",
        );
        let doc_path = dir.path().join("project.kerf");
        std::fs::write(&doc_path, doc).unwrap();
        let (p1, _) = crate::render::still::load_project_document(&doc_path).unwrap();
        let hero_glb = dir.path().join("media/hero.glb");
        let chair_glb = dir.path().join("media/chair.glb");
        assert!(hero_glb.is_file() && chair_glb.is_file());
        let h1 =
            read_glb_synth_hash(&hero_glb).expect("expected kerfSynthHash in materialized GLB");
        let mtime1 = std::fs::metadata(&hero_glb).unwrap().modified().unwrap();
        // Second load must hit content-hash cache and skip rewriting the GLB.
        let synthesized = materialize_project_synth(&p1, dir.path()).unwrap();
        assert_eq!(
            synthesized, 0,
            "unchanged Step::Synth must skip re-synthesis"
        );
        assert_eq!(
            std::fs::metadata(&hero_glb).unwrap().modified().unwrap(),
            mtime1
        );
        // Changing a parameter invalidates the hash and triggers re-synthesis.
        std::fs::write(&doc_path, doc.replace("#9a6b52", "#ff7eb8")).unwrap();
        let _ = crate::render::still::load_project_document(&doc_path).unwrap();
        let h2 = read_glb_synth_hash(&hero_glb).unwrap();
        assert_ne!(
            h1, h2,
            "changing synth parameter must produce a new content hash"
        );
    }

    #[test]
    fn rotated_humanoid_ibm_and_associative_smooth_union() {
        // 1. 3-child SmoothUnion must be strictly permutation-invariant (associative Log-Sum-Exp).
        let s_a = SdfNode::Sphere {
            radius: 0.35,
            pos: [-0.25, 0.0, 0.0],
        };
        let s_b = SdfNode::Sphere {
            radius: 0.30,
            pos: [0.22, 0.12, 0.0],
        };
        let s_c = SdfNode::Sphere {
            radius: 0.28,
            pos: [0.0, -0.22, 0.10],
        };
        let u1 = CompiledSdf::compile(&SdfNode::SmoothUnion {
            k: 0.18,
            children: vec![s_a.clone(), s_b.clone(), s_c.clone()],
        });
        let u2 = CompiledSdf::compile(&SdfNode::SmoothUnion {
            k: 0.18,
            children: vec![s_c, s_a, s_b],
        });
        for p in [
            [0.0, 0.0, 0.0],
            [0.15, -0.1, 0.05],
            [-0.4, 0.3, -0.2],
            [0.35, 0.25, 0.15],
        ] {
            let d1 = u1.eval(p);
            let d2 = u2.eval(p);
            assert!(
                (d1 - d2).abs() < 1e-12,
                "SmoothUnion must be associative at {p:?}: {d1} vs {d2}"
            );
        }

        // 2. Rotated humanoid rig must produce exact inverseBindMatrices = (R_bind)^-1 * T(-p_bind)
        //    so M_world_bind * IBM == I (no double-rotation distortion of limbs).
        let spec: SynthSceneSpec = serde_json::from_value(json!({
            "parts": [{
                "name": "hero",
                "shape": "humanoid",
                "height": 1.75,
                "pos": [1.2, 0.0, -0.5],
                "rot": [0.0, 90.0, 0.0]
            }]
        }))
        .expect("parse rotated humanoid spec");
        let compiled = compile_scene(&spec).expect("compile rotated humanoid");
        let bytes = encode_glb(&compiled).expect("encode glb");
        let json_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
        let gltf: Value = serde_json::from_slice(&bytes[20..20 + json_len]).unwrap();
        let bin_off = 20 + json_len + 8;
        let bin = &bytes[bin_off..];
        let skin = &gltf["skins"][0];
        let ibm_acc = &gltf["accessors"][skin["inverseBindMatrices"].as_u64().unwrap() as usize];
        let bv = &gltf["bufferViews"][ibm_acc["bufferView"].as_u64().unwrap() as usize];
        let start = bv["byteOffset"].as_u64().unwrap_or(0) as usize
            + ibm_acc["byteOffset"].as_u64().unwrap_or(0) as usize;
        // Read first joint (pelvis) 4x4 column-major IBM.
        let mut m = [0.0f32; 16];
        for (i, slot) in m.iter_mut().enumerate() {
            let off = start + i * 4;
            *slot = f32::from_le_bytes(bin[off..off + 4].try_into().unwrap());
        }
        // Pelvis world bind rotation is Ry(+90 deg) => IBM upper-left 3x3 must be Ry(-90 deg):
        // col 0 = (0, 0, 1), col 1 = (0, 1, 0), col 2 = (-1, 0, 0) (not identity!).
        assert!(
            m[0].abs() < 1e-4 && (m[2] - 1.0).abs() < 1e-4 && (m[8] + 1.0).abs() < 1e-4,
            "rotated humanoid IBM upper-3x3 must equal R_bind^-1 = Ry(-90), got col0=({},{},{}), col2=({},{},{})",
            m[0], m[1], m[2], m[8], m[9], m[10]
        );
    }
}
