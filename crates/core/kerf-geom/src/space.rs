//! Zero-cost phantom-typed 3D coordinate spaces and the canonical glTF ↔ Kerf World involution.
//!
//! Kerf's world frame is right-handed with `+X` right, `+Y` down, `+Z` away from the viewer.
//! glTF 2.0 is right-handed with `+X` right, `+Y` up, `+Z` toward the viewer.
//! The change-of-basis between the two is the proper 180° rotation about `+X`:
//!
//! $$C = \operatorname{diag}(1, -1, -1) \in SO(3), \qquad C^2 = I.$$
//!
//! Because $C \in SO(3)$ is an involution, points/vectors flip $(x, y, z) \mapsto (x, -y, -z)$
//! and unit quaternions conjugate by $C$: $(w, x, y, z) \mapsto (w, x, -y, -z)$.

use crate::lie::{Quat, Se3};
use serde::{Deserialize, Serialize};
use std::marker::PhantomData;

/// Kerf world coordinates: `+X` right, `+Y` down, `+Z` away from viewer (in world pixels/units).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct World;

/// Document-normalized coordinates (fractions of canvas width/height, `+Y` down, `+Z` away).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Doc;

/// glTF 2.0 coordinates: `+X` right, `+Y` up, `+Z` toward viewer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Gltf;

/// Screen pixel coordinates: `(u, v, depth)` with origin at top-left, `+u` right, `+v` down.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pixel;

/// A 3D point tagged with its coordinate frame `Space`. Zero runtime overhead.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Point3<Space> {
    raw: [f64; 3],
    #[serde(skip)]
    _space: PhantomData<Space>,
}

impl<Space> Default for Point3<Space> {
    fn default() -> Self {
        Self::ORIGIN
    }
}

impl<Space> Point3<Space> {
    pub const ORIGIN: Self = Self::new(0.0, 0.0, 0.0);

    #[inline]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self {
            raw: [x, y, z],
            _space: PhantomData,
        }
    }

    #[inline]
    pub const fn from_array(raw: [f64; 3]) -> Self {
        Self {
            raw,
            _space: PhantomData,
        }
    }

    #[inline]
    pub const fn to_array(self) -> [f64; 3] {
        self.raw
    }

    #[inline]
    pub const fn x(self) -> f64 {
        self.raw[0]
    }

    #[inline]
    pub const fn y(self) -> f64 {
        self.raw[1]
    }

    #[inline]
    pub const fn z(self) -> f64 {
        self.raw[2]
    }
}

/// A 3D direction/displacement vector tagged with its coordinate frame `Space`. Zero runtime overhead.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Vec3<Space> {
    raw: [f64; 3],
    #[serde(skip)]
    _space: PhantomData<Space>,
}

impl<Space> Default for Vec3<Space> {
    fn default() -> Self {
        Self::ZERO
    }
}

impl<Space> Vec3<Space> {
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0);

    #[inline]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self {
            raw: [x, y, z],
            _space: PhantomData,
        }
    }

    #[inline]
    pub const fn from_array(raw: [f64; 3]) -> Self {
        Self {
            raw,
            _space: PhantomData,
        }
    }

    #[inline]
    pub const fn to_array(self) -> [f64; 3] {
        self.raw
    }
}

pub type WorldPt = Point3<World>;
pub type DocPt = Point3<Doc>;
pub type GltfPt = Point3<Gltf>;
pub type PixelPt = Point3<Pixel>;
pub type WorldVec = Vec3<World>;
pub type GltfVec = Vec3<Gltf>;

/// A rigid transform in $SE(3)$ mapping coordinates from frame `From` into frame `To`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TypedSe3<From, To> {
    raw: Se3,
    #[serde(skip)]
    _frames: PhantomData<fn(From) -> To>,
}

impl<From, To> TypedSe3<From, To> {
    #[inline]
    pub const fn new(raw: Se3) -> Self {
        Self {
            raw,
            _frames: PhantomData,
        }
    }

    #[inline]
    pub const fn raw(self) -> Se3 {
        self.raw
    }

    #[inline]
    pub fn transform_point(self, p: Point3<From>) -> Point3<To> {
        Point3::from_array(self.raw.apply_point(p.to_array()))
    }

    #[inline]
    pub fn transform_vec(self, v: Vec3<From>) -> Vec3<To> {
        Vec3::from_array(self.raw.rot.rotate_vec(v.to_array()))
    }

    #[inline]
    pub fn inverse(self) -> TypedSe3<To, From> {
        TypedSe3::new(self.raw.inverse())
    }

    /// Compose `self` (From -> To) followed by `next` (To -> Next), producing `From -> Next`.
    #[inline]
    pub fn then<Next>(self, next: TypedSe3<To, Next>) -> TypedSe3<From, Next> {
        TypedSe3::new(next.raw.compose(&self.raw))
    }
}

/// Apply the $C = \operatorname{diag}(1, -1, -1)$ involution to a raw 3-vector.
#[inline]
pub const fn flip_yz(v: [f64; 3]) -> [f64; 3] {
    [v[0], -v[1], -v[2]]
}

/// Convert a glTF point (`+Y` up, `+Z` toward viewer) into Kerf World (`+Y` down, `+Z` away).
#[inline]
pub const fn gltf_to_world_pt(p: GltfPt) -> WorldPt {
    WorldPt::from_array(flip_yz(p.to_array()))
}

/// Convert a Kerf World point (`+Y` down, `+Z` away) into glTF (`+Y` up, `+Z` toward viewer).
#[inline]
pub const fn world_to_gltf_pt(p: WorldPt) -> GltfPt {
    GltfPt::from_array(flip_yz(p.to_array()))
}

/// Convert a glTF direction vector into Kerf World.
#[inline]
pub const fn gltf_to_world_vec(v: GltfVec) -> WorldVec {
    WorldVec::from_array(flip_yz(v.to_array()))
}

/// Convert a Kerf World direction vector into glTF.
#[inline]
pub const fn world_to_gltf_vec(v: WorldVec) -> GltfVec {
    GltfVec::from_array(flip_yz(v.to_array()))
}

/// Conjugate a unit quaternion by $C = \operatorname{diag}(1, -1, -1)$ (glTF ↔ Kerf World).
///
/// Since $C$ is a 180° rotation about `+X` (quaternion $q_C = (0, 1, 0, 0)$),
/// $q_C q q_C^{-1} = (w, x, -y, -z)$. This map is its own inverse.
#[inline]
pub const fn conjugate_gltf_world_quat(q: Quat) -> Quat {
    Quat::new(q.w, q.x, -q.y, -q.z)
}

/// Conjugate an $SE(3)$ rigid transform by $C = \operatorname{diag}(1, -1, -1)$ (glTF ↔ Kerf World).
#[inline]
pub const fn conjugate_gltf_world_se3(t: Se3) -> Se3 {
    Se3::new(conjugate_gltf_world_quat(t.rot), flip_yz(t.trans))
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn gltf_world_conjugation_is_an_exact_group_homomorphism_and_involution(
            rx in -3.0f64..3.0,
            ry in -3.0f64..3.0,
            rz in -3.0f64..3.0,
            tx in -10.0f64..10.0,
            ty in -10.0f64..10.0,
            tz in -10.0f64..10.0,
            px in -10.0f64..10.0,
            py in -10.0f64..10.0,
            pz in -10.0f64..10.0,
        ) {
            let t_gltf = Se3::new(Quat::exp([rx, ry, rz]), [tx, ty, tz]);
            let t_world = conjugate_gltf_world_se3(t_gltf);
            // Involution: C(C(T)) == T
            let back = conjugate_gltf_world_se3(t_world);
            proptest::prop_assert_eq!(back, t_gltf);

            // Equivariance: C(T_gltf(p)) == T_world(C(p))
            let p_gltf = GltfPt::new(px, py, pz);
            let lhs = gltf_to_world_pt(GltfPt::from_array(t_gltf.apply_point(p_gltf.to_array())));
            let rhs = WorldPt::from_array(t_world.apply_point(gltf_to_world_pt(p_gltf).to_array()));
            for k in 0..3 {
                proptest::prop_assert!(
                    (lhs.to_array()[k] - rhs.to_array()[k]).abs() < 1e-11,
                    "k={k}: lhs={lhs:?} rhs={rhs:?}"
                );
            }
        }
    }
}
