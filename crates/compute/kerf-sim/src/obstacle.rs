//! One-way contact of a soft surface with rigid shapes.
//!
//! After a tick's elastic solve, every free vertex found inside an obstacle (or nearer to it
//! than the obstacle's `margin`) is moved to the nearest point of the obstacle's offset surface,
//! and its velocity is taken from where it ended, without the outward speed the correction of
//! its depth alone would give it ([`project_obstacles`]). This is the position projection of a
//! unilateral contact constraint (Müller et al. 2007, *Position Based Dynamics*; the collision
//! constraint of Bouaziz et al. 2014, *Projective Dynamics*, applied after the global step in
//! place of inside it). Friction is the position-level Coulomb rule of Macklin et al. 2014
//! (*Unified Particle Physics for Real-Time Applications*, eq. 24): the tangential slide of the
//! vertex against the obstacle over the tick is removed whole when it is shorter than
//! `friction * depth`, and shortened by that much otherwise.
//!
//! The surface never pushes back: an obstacle's motion is given, not solved for.

use crate::surface::{SurfaceMeshSpec, SurfaceState};
use crate::world::{Collider, TriangleMeshCollider};

type V3 = [f64; 3];

/// Rounds of projection over all obstacles a tick runs at most. A vertex one obstacle moves
/// into another is taken out again by the next round.
const MAX_SWEEPS: usize = 4;

/// A vertex nearer than this to where it would be put is left alone, so one that already rests
/// on an obstacle is not a contact again in every round.
const SKIN: f64 = 1e-12;

#[inline]
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn scaled(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// A rigid shape a soft surface cannot enter, placed in the surface's own space for one tick.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceObstacle {
    /// The shape, in its own space: a sphere or a box about the origin, a half-space, or a
    /// triangle mesh.
    pub collider: Collider,
    /// The rotation (rows) that takes the shape's space to the surface's.
    pub rot: [[f64; 3]; 3],
    /// The translation that follows `rot`.
    pub trans: [f64; 3],
    /// Coulomb friction coefficient of the contact, `>= 0`.
    pub friction: f64,
    /// How far outside the shape a vertex is kept, `>= 0`.
    pub margin: f64,
    /// `false` leaves the obstacle out of the tick (a body that has not spawned yet).
    pub active: bool,
}

/// Where a vertex goes to leave a shape: the point, the unit normal there, and how far the
/// vertex was inside the offset surface, all in the shape's space.
struct Exit {
    point: V3,
    normal: V3,
    depth: f64,
}

/// A vertex taken out of an obstacle, in the surface's space: where it was put, the unit
/// normal of the obstacle there, and how far along that normal the obstacle's own motion over
/// the tick carried the point of it the vertex met.
struct Contact {
    point: V3,
    normal: V3,
    carried: f64,
}

impl SurfaceObstacle {
    pub(crate) fn is_valid(&self) -> bool {
        let shape = match &self.collider {
            Collider::Sphere { radius } => radius.is_finite() && *radius >= 0.0,
            Collider::Plane { normal, offset } => {
                normal.iter().all(|v| v.is_finite()) && offset.is_finite()
            }
            Collider::Box { half_extents } => half_extents.iter().all(|v| v.is_finite()),
            Collider::TriangleMesh(_) => true,
        };
        shape
            && self
                .rot
                .iter()
                .flatten()
                .chain(&self.trans)
                .all(|v| v.is_finite())
            && self.friction.is_finite()
            && self.friction >= 0.0
            && self.margin.is_finite()
            && self.margin >= 0.0
    }

    #[inline]
    fn to_shape(&self, p: V3) -> V3 {
        let d = sub(p, self.trans);
        [0, 1, 2]
            .map(|col| self.rot[0][col] * d[0] + self.rot[1][col] * d[1] + self.rot[2][col] * d[2])
    }

    #[inline]
    fn turned(&self, v: V3) -> V3 {
        [0, 1, 2].map(|row| dot(self.rot[row], v))
    }

    #[inline]
    fn to_surface(&self, p: V3) -> V3 {
        add(self.turned(p), self.trans)
    }

    /// Signed distance of the point `p` (surface space) from the shape: negative inside.
    /// `None` for a triangle mesh, which has no inside.
    pub fn clearance(&self, p: [f64; 3]) -> Option<f64> {
        let l = self.to_shape(p);
        match &self.collider {
            Collider::Sphere { radius } => Some(dot(l, l).sqrt() - radius),
            Collider::Plane { normal, offset } => Some(dot(l, *normal) - offset),
            Collider::Box { half_extents } => {
                let q = [0, 1, 2].map(|k| l[k].abs() - half_extents[k]);
                let outside = q.map(|v| v.max(0.0));
                let far = dot(outside, outside).sqrt();
                Some(if far > 0.0 {
                    far
                } else {
                    q[0].max(q[1]).max(q[2])
                })
            }
            Collider::TriangleMesh(_) => None,
        }
    }

    /// Where the vertex at `l` (shape space), which the tick found at `from`, leaves the shape.
    fn exit(&self, from: V3, l: V3) -> Option<Exit> {
        let margin = self.margin;
        match &self.collider {
            Collider::Sphere { radius } => {
                let dist = dot(l, l).sqrt();
                let depth = radius + margin - dist;
                if depth <= SKIN {
                    return None;
                }
                // A vertex at the centre leaves upward (`-y`).
                let normal = if dist > 1e-12 {
                    scaled(l, 1.0 / dist)
                } else {
                    [0.0, -1.0, 0.0]
                };
                Some(Exit {
                    point: scaled(normal, radius + margin),
                    normal,
                    depth,
                })
            }
            Collider::Plane { normal, offset } => {
                let depth = margin - (dot(l, *normal) - offset);
                (depth > SKIN).then(|| Exit {
                    point: add(l, scaled(*normal, depth)),
                    normal: *normal,
                    depth,
                })
            }
            Collider::Box { half_extents } => {
                let side = l.map(|v| if v >= 0.0 { 1.0 } else { -1.0 });
                let q = [0, 1, 2].map(|k| l[k].abs() - half_extents[k]);
                let outside = q.map(|v| v.max(0.0));
                let far = dot(outside, outside).sqrt();
                if far > 0.0 {
                    // Outside the box: the offset surface is the box rounded by `margin`.
                    let depth = margin - far;
                    if depth <= SKIN {
                        return None;
                    }
                    let normal = [0, 1, 2].map(|k| side[k] * outside[k] / far);
                    return Some(Exit {
                        point: add(l, scaled(normal, depth)),
                        normal,
                        depth,
                    });
                }
                // Inside: out through the nearest face.
                let axis = if q[0] >= q[1] && q[0] >= q[2] {
                    0
                } else if q[1] >= q[2] {
                    1
                } else {
                    2
                };
                let mut normal = [0.0; 3];
                normal[axis] = side[axis];
                let mut point = l;
                point[axis] = side[axis] * (half_extents[axis] + margin);
                let depth = margin - q[axis];
                (depth > SKIN).then_some(Exit {
                    point,
                    normal,
                    depth,
                })
            }
            Collider::TriangleMesh(mesh) => mesh_exit(mesh, margin, from, l),
        }
    }

    /// The vertex the tick found at `old` and the solve left at `x`, moved out of the obstacle
    /// and held by friction against it. `before` is the obstacle one tick earlier. `None` when
    /// the vertex is clear.
    fn resolve(&self, before: &Self, old: V3, x: V3) -> Option<Contact> {
        let from = before.to_shape(old);
        let exit = self.exit(from, self.to_shape(x))?;
        let mut out = self.to_surface(exit.point);
        // Where the obstacle would have carried the vertex had it been stuck to it.
        let carried = self.to_surface(from);
        let normal = self.turned(exit.normal);
        if self.friction > 0.0 {
            let slide = sub(out, carried);
            let along = sub(slide, scaled(normal, dot(slide, normal)));
            let length = dot(along, along).sqrt();
            let held = self.friction * exit.depth;
            if length <= held {
                out = sub(out, along);
            } else {
                out = sub(out, scaled(along, held / length));
            }
        }
        out.iter().all(|v| v.is_finite()).then_some(Contact {
            point: out,
            normal,
            carried: dot(sub(carried, old), normal),
        })
    }
}

/// Whether `p`, a point of the plane of the triangle, lies in it (edges included).
fn in_triangle(p: V3, [a, b, c]: [V3; 3], normal: V3) -> bool {
    let s0 = dot(cross(sub(b, a), sub(p, a)), normal);
    let s1 = dot(cross(sub(c, b), sub(p, b)), normal);
    let s2 = dot(cross(sub(a, c), sub(p, c)), normal);
    let eps = 1e-9;
    (s0 >= -eps && s1 >= -eps && s2 >= -eps) || (s0 <= eps && s1 <= eps && s2 <= eps)
}

/// A vertex that moved from `from` to `to` against a triangle mesh: it stays on the side of
/// each face it came from, `margin` away from it. Of the faces it would have passed or come
/// too near, the one it is deepest behind decides.
fn mesh_exit(mesh: &TriangleMeshCollider, margin: f64, from: V3, to: V3) -> Option<Exit> {
    if mesh.is_empty() {
        return None;
    }
    let pad = margin + 1e-9;
    let low = [0, 1, 2].map(|k| from[k].min(to[k]) - pad);
    let high = [0, 1, 2].map(|k| from[k].max(to[k]) + pad);
    let mut best: Option<Exit> = None;
    mesh.query_aabb(low, high, |index| {
        let triangle = mesh.triangles()[index];
        let face = mesh.normals()[index];
        let d0 = dot(sub(from, triangle[0]), face);
        let d1 = dot(sub(to, triangle[0]), face);
        let side = if d0 >= 0.0 { 1.0 } else { -1.0 };
        let depth = margin - side * d1;
        if depth <= SKIN || best.as_ref().is_some_and(|b| b.depth >= depth) {
            return;
        }
        // Where the vertex meets the face: where its path crosses the plane, or the foot of
        // where it ended when it stayed on its side.
        let foot = if side * d1 < 0.0 && (d0 - d1).abs() > 1e-300 {
            add(from, scaled(sub(to, from), d0 / (d0 - d1)))
        } else {
            sub(to, scaled(face, d1))
        };
        if in_triangle(foot, triangle, face) {
            let normal = scaled(face, side);
            best = Some(Exit {
                point: add(to, scaled(normal, depth)),
                normal,
                depth,
            });
        }
    });
    best
}

/// Move the free vertices of `state` out of `now`, the obstacles at the end of the tick that
/// took them from `old`, where `before` are the same obstacles one tick earlier. A vertex that
/// is moved takes the velocity of its whole move over the tick, less what of it along each
/// obstacle's normal is faster outward than the obstacle itself moves there: the move holds
/// the whole of how deep the vertex was, which is a correction of where it is and no speed it
/// has. So a vertex at rest put out of a body that stands still ends at rest along the normal,
/// and one a moving body pushes goes with the body; what it has along the surface is what
/// friction left it.
pub(crate) fn project_obstacles(
    spec: &SurfaceMeshSpec,
    old: &[[f64; 3]],
    state: &mut SurfaceState,
    now: &[SurfaceObstacle],
    before: &[SurfaceObstacle],
) {
    if now.iter().all(|obstacle| !obstacle.active) {
        return;
    }
    let dt = spec.dt_seconds();
    let mass = spec.operator().mass();
    // The last contact of the vertex with each obstacle that moved it, by the obstacle's place.
    let mut met: Vec<(usize, Contact)> = Vec::new();
    for i in 0..state.positions.len() {
        if spec.pinned[i] || mass[i] <= 0.0 {
            continue;
        }
        let mut x = state.positions[i];
        met.clear();
        for _ in 0..MAX_SWEEPS {
            let mut hit = false;
            for (at, obstacle) in now.iter().enumerate() {
                if !obstacle.active {
                    continue;
                }
                // An obstacle with no earlier placement is taken to have stood still.
                let earlier = before.get(at).filter(|b| b.active).unwrap_or(obstacle);
                if let Some(contact) = obstacle.resolve(earlier, old[i], x) {
                    x = contact.point;
                    hit = true;
                    match met.iter_mut().find(|(which, _)| *which == at) {
                        Some((_, last)) => *last = contact,
                        None => met.push((at, contact)),
                    }
                }
            }
            if !hit {
                break;
            }
        }
        if !met.is_empty() {
            let mut moved = sub(x, old[i]);
            for (_, contact) in &met {
                // Outward no faster than the obstacle carries its own surface.
                let along = dot(moved, contact.normal);
                if along > contact.carried {
                    moved = sub(moved, scaled(contact.normal, along - contact.carried));
                }
            }
            state.positions[i] = x;
            state.velocities[i] = scaled(moved, 1.0 / dt);
        }
    }
}
