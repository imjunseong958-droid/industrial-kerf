//! World specification and state types for deterministic rigid-body, constraint, and particle
//! simulation on $SE(3)$.

use kerf_geom::lie::{Quat, Se3, Twist};
use kerf_model::time::FLICKS_PER_SECOND;
use kerf_model::Time;
use std::sync::Arc;

/// Exact 120 Hz fixed-step quantum in Kerf flicks (`705_600_000 / 120 = 5_880_000`), dividing
/// 24, 30, 60, and 120 fps cleanly with zero rounding drift.
pub const DEFAULT_STEP_FLICKS: i64 = FLICKS_PER_SECOND / 120;

/// Safety cap on concurrently alive simulated particles per field.
pub const MAX_SIM_PARTICLES: usize = 10_000;

#[derive(Clone, Debug, PartialEq)]
struct BvhNode {
    aabb_min: [f64; 3],
    aabb_max: [f64; 3],
    /// For leaves (`count > 0`): start offset into `tri_indices`.
    /// For internal nodes (`count == 0`): left child index in `nodes`.
    left_or_first: u32,
    /// Right child index in `nodes` (unused for leaves).
    right: u32,
    /// Number of triangles in this leaf (`0` marks an internal node).
    count: u32,
}

#[inline]
fn aabb_overlaps(a_min: [f64; 3], a_max: [f64; 3], b_min: [f64; 3], b_max: [f64; 3]) -> bool {
    a_min[0] <= b_max[0]
        && a_max[0] >= b_min[0]
        && a_min[1] <= b_max[1]
        && a_max[1] >= b_min[1]
        && a_min[2] <= b_max[2]
        && a_max[2] >= b_min[2]
}

#[inline]
fn aabb_surface_area(min: [f64; 3], max: [f64; 3]) -> f64 {
    let dx = (max[0] - min[0]).max(0.0);
    let dy = (max[1] - min[1]).max(0.0);
    let dz = (max[2] - min[2]).max(0.0);
    2.0 * (dx * dy + dy * dz + dz * dx)
}

#[inline]
fn aabb_union(
    a_min: [f64; 3],
    a_max: [f64; 3],
    b_min: [f64; 3],
    b_max: [f64; 3],
) -> ([f64; 3], [f64; 3]) {
    (
        [
            a_min[0].min(b_min[0]),
            a_min[1].min(b_min[1]),
            a_min[2].min(b_min[2]),
        ],
        [
            a_max[0].max(b_max[0]),
            a_max[1].max(b_max[1]),
            a_max[2].max(b_max[2]),
        ],
    )
}

struct BvhBuildCtx<'a> {
    tri_aabbs: &'a [([f64; 3], [f64; 3])],
    centroids: &'a [[f64; 3]],
}

fn build_bvh_node(
    ctx: &BvhBuildCtx<'_>,
    nodes: &mut Vec<BvhNode>,
    tri_indices: &mut [u32],
    start: usize,
    end: usize,
    depth: u32,
) -> u32 {
    const LEAF_MAX: usize = 4;
    const MAX_DEPTH: u32 = 56;
    const NUM_BINS: usize = 8;

    let mut b_min = [f64::INFINITY; 3];
    let mut b_max = [f64::NEG_INFINITY; 3];
    let mut c_min = [f64::INFINITY; 3];
    let mut c_max = [f64::NEG_INFINITY; 3];
    for &ti in &tri_indices[start..end] {
        let (tmin, tmax) = ctx.tri_aabbs[ti as usize];
        let c = ctx.centroids[ti as usize];
        for k in 0..3 {
            b_min[k] = b_min[k].min(tmin[k]);
            b_max[k] = b_max[k].max(tmax[k]);
            c_min[k] = c_min[k].min(c[k]);
            c_max[k] = c_max[k].max(c[k]);
        }
    }

    let node_idx = nodes.len() as u32;
    let count = end - start;
    if count <= LEAF_MAX || depth >= MAX_DEPTH {
        nodes.push(BvhNode {
            aabb_min: b_min,
            aabb_max: b_max,
            left_or_first: start as u32,
            right: 0,
            count: count as u32,
        });
        return node_idx;
    }

    // Reserve placeholder slot so parent precedes its children in flat pre-order.
    nodes.push(BvhNode {
        aabb_min: b_min,
        aabb_max: b_max,
        left_or_first: 0,
        right: 0,
        count: 0,
    });

    let ext = [
        c_max[0] - c_min[0],
        c_max[1] - c_min[1],
        c_max[2] - c_min[2],
    ];
    let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
        0
    } else if ext[1] >= ext[2] {
        1
    } else {
        2
    };
    let span = ext[axis];

    let mut mid = start + count / 2;
    let mut partitioned = false;
    if span > 1e-12 {
        let inv_span = NUM_BINS as f64 / span;
        let mut bin_min = [[f64::INFINITY; 3]; NUM_BINS];
        let mut bin_max = [[f64::NEG_INFINITY; 3]; NUM_BINS];
        let mut bin_count = [0usize; NUM_BINS];
        for &ti in &tri_indices[start..end] {
            let raw = ((ctx.centroids[ti as usize][axis] - c_min[axis]) * inv_span).floor();
            let b = (raw.clamp(0.0, (NUM_BINS - 1) as f64)) as usize;
            let (tmin, tmax) = ctx.tri_aabbs[ti as usize];
            let (umin, umax) = aabb_union(bin_min[b], bin_max[b], tmin, tmax);
            bin_min[b] = umin;
            bin_max[b] = umax;
            bin_count[b] += 1;
        }

        // Evaluate the 7 SAH split planes between adjacent bins.
        let mut left_area = [0.0f64; NUM_BINS - 1];
        let mut left_cnt = [0usize; NUM_BINS - 1];
        let mut cur_min = [f64::INFINITY; 3];
        let mut cur_max = [f64::NEG_INFINITY; 3];
        let mut cur_cnt = 0usize;
        for s in 0..(NUM_BINS - 1) {
            if bin_count[s] > 0 {
                let (umin, umax) = aabb_union(cur_min, cur_max, bin_min[s], bin_max[s]);
                cur_min = umin;
                cur_max = umax;
                cur_cnt += bin_count[s];
            }
            left_cnt[s] = cur_cnt;
            left_area[s] = if cur_cnt > 0 {
                aabb_surface_area(cur_min, cur_max)
            } else {
                0.0
            };
        }

        let mut best_cost = f64::INFINITY;
        let mut best_split = 0usize;
        cur_min = [f64::INFINITY; 3];
        cur_max = [f64::NEG_INFINITY; 3];
        cur_cnt = 0;
        for s in (0..(NUM_BINS - 1)).rev() {
            let b = s + 1;
            if bin_count[b] > 0 {
                let (umin, umax) = aabb_union(cur_min, cur_max, bin_min[b], bin_max[b]);
                cur_min = umin;
                cur_max = umax;
                cur_cnt += bin_count[b];
            }
            if left_cnt[s] > 0 && cur_cnt > 0 {
                let right_area = aabb_surface_area(cur_min, cur_max);
                let cost = left_area[s] * left_cnt[s] as f64 + right_area * cur_cnt as f64;
                if cost < best_cost {
                    best_cost = cost;
                    best_split = b;
                }
            }
        }

        if best_split > 0 {
            let mut i = start;
            for j in start..end {
                let ti = tri_indices[j];
                let raw = ((ctx.centroids[ti as usize][axis] - c_min[axis]) * inv_span).floor();
                let b = (raw.clamp(0.0, (NUM_BINS - 1) as f64)) as usize;
                if b < best_split {
                    tri_indices.swap(i, j);
                    i += 1;
                }
            }
            if i > start && i < end {
                mid = i;
                partitioned = true;
            }
        }
    }

    if !partitioned {
        let local_mid = count / 2;
        tri_indices[start..end].select_nth_unstable_by(local_mid, |&a, &b| {
            ctx.centroids[a as usize][axis]
                .total_cmp(&ctx.centroids[b as usize][axis])
                .then_with(|| a.cmp(&b))
        });
        mid = start + local_mid;
    }

    let left = build_bvh_node(ctx, nodes, tri_indices, start, mid, depth + 1);
    let right = build_bvh_node(ctx, nodes, tri_indices, mid, end, depth + 1);
    nodes[node_idx as usize].left_or_first = left;
    nodes[node_idx as usize].right = right;
    node_idx
}

/// Immutable static triangle-mesh collider accelerated by a flat SAH/median AABB BVH for
/// $O(\log T)$ broadphase triangle culling.
#[derive(Clone, Debug, PartialEq)]
pub struct TriangleMeshCollider {
    triangles: Vec<[[f64; 3]; 3]>,
    normals: Vec<[f64; 3]>,
    aabb: ([f64; 3], [f64; 3]),
    nodes: Vec<BvhNode>,
    tri_indices: Vec<u32>,
}

impl TriangleMeshCollider {
    /// Build a static triangle-mesh collider with precomputed unit face normals and a flat BVH.
    pub fn new(triangles: Vec<[[f64; 3]; 3]>) -> Self {
        if triangles.is_empty() {
            return Self {
                triangles,
                normals: Vec::new(),
                aabb: ([0.0; 3], [0.0; 3]),
                nodes: Vec::new(),
                tri_indices: Vec::new(),
            };
        }

        let n = triangles.len();
        let mut normals = Vec::with_capacity(n);
        let mut tri_aabbs = Vec::with_capacity(n);
        let mut centroids = Vec::with_capacity(n);
        let mut global_min = [f64::INFINITY; 3];
        let mut global_max = [f64::NEG_INFINITY; 3];

        for tri in &triangles {
            let [v0, v1, v2] = *tri;
            let e1 = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
            let e2 = [v2[0] - v0[0], v2[1] - v0[1], v2[2] - v0[2]];
            let cr = [
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ];
            let len = (cr[0] * cr[0] + cr[1] * cr[1] + cr[2] * cr[2]).sqrt();
            let unit = if len > 1e-15 {
                [cr[0] / len, cr[1] / len, cr[2] / len]
            } else {
                [0.0, -1.0, 0.0]
            };
            normals.push(unit);

            let tmin = [
                v0[0].min(v1[0]).min(v2[0]),
                v0[1].min(v1[1]).min(v2[1]),
                v0[2].min(v1[2]).min(v2[2]),
            ];
            let tmax = [
                v0[0].max(v1[0]).max(v2[0]),
                v0[1].max(v1[1]).max(v2[1]),
                v0[2].max(v1[2]).max(v2[2]),
            ];
            for k in 0..3 {
                global_min[k] = global_min[k].min(tmin[k]);
                global_max[k] = global_max[k].max(tmax[k]);
            }
            tri_aabbs.push((tmin, tmax));
            centroids.push([
                (v0[0] + v1[0] + v2[0]) / 3.0,
                (v0[1] + v1[1] + v2[1]) / 3.0,
                (v0[2] + v1[2] + v2[2]) / 3.0,
            ]);
        }

        let mut tri_indices: Vec<u32> = (0..n as u32).collect();
        let mut nodes = Vec::with_capacity(n.saturating_mul(2));
        let ctx = BvhBuildCtx {
            tri_aabbs: &tri_aabbs,
            centroids: &centroids,
        };
        build_bvh_node(&ctx, &mut nodes, &mut tri_indices, 0, n, 0);

        Self {
            triangles,
            normals,
            aabb: (global_min, global_max),
            nodes,
            tri_indices,
        }
    }

    #[inline]
    pub fn triangles(&self) -> &[[[f64; 3]; 3]] {
        &self.triangles
    }

    #[inline]
    pub fn normals(&self) -> &[[f64; 3]] {
        &self.normals
    }

    #[inline]
    pub fn aabb(&self) -> ([f64; 3], [f64; 3]) {
        self.aabb
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.triangles.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty()
    }

    /// Visit every triangle index whose BVH leaf AABB overlaps `[min, max]` in $O(\log T + k)$
    /// time with zero heap allocation.
    pub fn query_aabb(&self, min: [f64; 3], max: [f64; 3], mut visit: impl FnMut(usize)) {
        if self.nodes.is_empty() || !aabb_overlaps(min, max, self.aabb.0, self.aabb.1) {
            return;
        }
        let mut stack = [0u32; 64];
        let mut sp = 1usize;
        stack[0] = 0;
        while sp > 0 {
            sp -= 1;
            let node = &self.nodes[stack[sp] as usize];
            if !aabb_overlaps(min, max, node.aabb_min, node.aabb_max) {
                continue;
            }
            if node.count > 0 {
                let start = node.left_or_first as usize;
                let end = start + node.count as usize;
                for &ti in &self.tri_indices[start..end] {
                    visit(ti as usize);
                }
            } else {
                stack[sp] = node.right;
                sp += 1;
                stack[sp] = node.left_or_first;
                sp += 1;
            }
        }
    }
}

/// Collision shape of a [`RigidBody`].
#[derive(Clone, Debug, PartialEq)]
pub enum Collider {
    Sphere {
        radius: f64,
    },
    /// Static half-space `{ p : dot(p, normal) >= offset }` (normal should be unit length).
    Plane {
        normal: [f64; 3],
        offset: f64,
    },
    /// Oriented box centered at `pose.trans` with local half-extents.
    Box {
        half_extents: [f64; 3],
    },
    /// Static triangle mesh collider shared cheaply via `Arc` (local coordinates transformed by
    /// `pose`; identity pose treats vertices directly as world coordinates).
    TriangleMesh(Arc<TriangleMeshCollider>),
}

/// A rigid body evolving on $SE(3)$.
#[derive(Clone, Debug, PartialEq)]
pub struct RigidBody {
    pub pose: Se3,
    /// Center-of-mass angular (`omega`, rad/s) and linear (`v`, world units/s) velocity.
    pub twist: Twist,
    /// Inverse mass (`0.0` for static/immovable bodies).
    pub inv_mass: f64,
    /// Body-frame diagonal principal inverse inertia (`[0.0; 3]` for static bodies).
    pub inv_inertia: [f64; 3],
    pub collider: Collider,
    pub restitution: f64,
    pub friction: f64,
    pub linear_damping: f64,
    pub angular_damping: f64,
    /// Earliest sequence time (in flicks) when this body becomes active in the simulation.
    /// Before `spawn_flicks`, dynamic bodies stay frozen at their initial pose and participate
    /// in neither integration nor collisions.
    pub spawn_flicks: i64,
}

impl RigidBody {
    /// Dynamic solid sphere of uniform density (`I = 2/5 m r^2`).
    pub fn dynamic_sphere(pos: [f64; 3], vel: [f64; 3], radius: f64, mass: f64) -> Self {
        let r = radius.max(1e-6);
        let m = mass.max(1e-6);
        let inv_i = 1.0 / (0.4 * m * r * r);
        Self {
            pose: Se3::from_translation(pos),
            twist: Twist::linear(vel),
            inv_mass: 1.0 / m,
            inv_inertia: [inv_i; 3],
            collider: Collider::Sphere { radius: r },
            restitution: 0.4,
            friction: 0.3,
            linear_damping: 0.0,
            angular_damping: 0.0,
            spawn_flicks: 0,
        }
    }

    /// Dynamic solid box of uniform density (`I_x = m (h_y^2 + h_z^2) / 3` for half-extents `h`).
    pub fn dynamic_box(pos: [f64; 3], vel: [f64; 3], half_extents: [f64; 3], mass: f64) -> Self {
        let h = half_extents.map(|e| e.max(1e-6));
        let m = mass.max(1e-6);
        let ix = m * (h[1] * h[1] + h[2] * h[2]) / 3.0;
        let iy = m * (h[0] * h[0] + h[2] * h[2]) / 3.0;
        let iz = m * (h[0] * h[0] + h[1] * h[1]) / 3.0;
        Self {
            pose: Se3::from_translation(pos),
            twist: Twist::linear(vel),
            inv_mass: 1.0 / m,
            inv_inertia: [1.0 / ix, 1.0 / iy, 1.0 / iz],
            collider: Collider::Box { half_extents: h },
            restitution: 0.35,
            friction: 0.4,
            linear_damping: 0.0,
            angular_damping: 0.0,
            spawn_flicks: 0,
        }
    }

    /// Immovable half-space plane `{ p : dot(p, normal) >= offset }`.
    pub fn static_plane(normal: [f64; 3], offset: f64) -> Self {
        let len = (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2])
            .sqrt()
            .max(1e-12);
        let unit = [normal[0] / len, normal[1] / len, normal[2] / len];
        Self {
            pose: Se3::new(
                Quat::IDENTITY,
                [unit[0] * offset, unit[1] * offset, unit[2] * offset],
            ),
            twist: Twist::ZERO,
            inv_mass: 0.0,
            inv_inertia: [0.0; 3],
            collider: Collider::Plane {
                normal: unit,
                offset,
            },
            restitution: 0.5,
            friction: 0.35,
            linear_damping: 0.0,
            angular_damping: 0.0,
            spawn_flicks: 0,
        }
    }

    /// Immovable static triangle-mesh collider accelerated by a spatial BVH.
    pub fn static_mesh(triangles: Vec<[[f64; 3]; 3]>, restitution: f64, friction: f64) -> Self {
        Self {
            pose: Se3::IDENTITY,
            twist: Twist::ZERO,
            inv_mass: 0.0,
            inv_inertia: [0.0; 3],
            collider: Collider::TriangleMesh(Arc::new(TriangleMeshCollider::new(triangles))),
            restitution,
            friction,
            linear_damping: 0.0,
            angular_damping: 0.0,
            spawn_flicks: 0,
        }
    }

    #[inline]
    pub fn is_dynamic(&self) -> bool {
        self.inv_mass > 0.0
    }

    #[inline]
    pub fn is_active_at(&self, time_flicks: i64) -> bool {
        time_flicks >= self.spawn_flicks
    }
}

/// Variational XPBD constraint with inverse stiffness (`compliance >= 0`; `0` = infinitely stiff).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Constraint {
    /// Maintains distance `rest_length` between body `a` and body `b`.
    Distance {
        a: usize,
        b: usize,
        rest_length: f64,
        compliance: f64,
    },
    /// Keeps `body` within `max_distance` of a world-space `anchor` (exact rod when
    /// `bilateral == true`, tether when `false`).
    Pin {
        body: usize,
        anchor: [f64; 3],
        distance: f64,
        bilateral: bool,
        compliance: f64,
    },
}

/// A simulated particle with deterministic birth ID and state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimParticle {
    pub id: u64,
    pub pos: [f64; 3],
    pub vel: [f64; 3],
    pub age: f64,
    pub life: f64,
}

/// Specification for a deterministic physics-driven particle field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParticleFieldSpec {
    pub rate: f64,
    pub life: f64,
    pub velocity: f64,
    pub vary: f64,
    pub direction_deg: f64,
    pub spread_deg: f64,
    pub gravity: f64,
    pub drag: f64,
    pub bounce: f64,
    /// Optional 2D horizontal floor plane in pixel y-coordinates (Kerf y grows downward: particles
    /// with `pos[1] > floor_y` reflect upward with restitution `bounce`).
    pub floor_y: Option<f64>,
    pub turbulence: f64,
    pub turbulence_scale: f64,
    pub origin: [f64; 2],
    pub area: [f64; 2],
    pub seed: u64,
}

/// Immutable declarative specification of a simulated world at `t = 0`.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldSpec {
    /// World gravity acceleration vector (in Kerf coordinates, `+y` is downward).
    pub gravity: [f64; 3],
    /// XPBD substeps per tick (higher improves stiff-constraint convergence).
    pub substeps: u32,
    /// Exact fixed-step quantum in flicks.
    pub step_flicks: i64,
    /// Initial rigid bodies at `t = 0`.
    pub bodies: Vec<RigidBody>,
    /// Variational constraints acting on `bodies`.
    pub constraints: Vec<Constraint>,
    /// Optional physics-driven particle emitter coupled to the world's colliders.
    pub particles: Option<ParticleFieldSpec>,
}

impl Default for WorldSpec {
    fn default() -> Self {
        Self {
            gravity: [0.0, 9.81, 0.0],
            substeps: 4,
            step_flicks: DEFAULT_STEP_FLICKS,
            bodies: Vec::new(),
            constraints: Vec::new(),
            particles: None,
        }
    }
}

impl WorldSpec {
    /// Construct the initial [`WorldState`] at `step = 0` (`Time::ZERO`).
    pub fn initial_state(&self) -> WorldState {
        WorldState {
            step: 0,
            time: Time::ZERO,
            bodies: self.bodies.clone(),
            particles: Vec::new(),
            next_particle_id: 0,
        }
    }

    /// Exact step duration in seconds.
    #[inline]
    pub fn dt_seconds(&self) -> f64 {
        self.step_flicks.max(1) as f64 / FLICKS_PER_SECOND as f64
    }
}

/// Complete deterministic snapshot of a simulated world at a discrete tick.
#[derive(Clone, Debug, PartialEq)]
pub struct WorldState {
    pub step: u64,
    pub time: Time,
    pub bodies: Vec<RigidBody>,
    pub particles: Vec<SimParticle>,
    pub next_particle_id: u64,
}

impl WorldState {
    /// Total translational + rotational kinetic energy of all dynamic bodies.
    pub fn kinetic_energy(&self) -> f64 {
        self.bodies
            .iter()
            .filter(|b| b.is_dynamic())
            .map(|b| {
                let m = 1.0 / b.inv_mass;
                let v = b.twist.v;
                let v2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
                let w_local = b.pose.rot.inverse().rotate_vec(b.twist.omega);
                let rot_e = (0..3)
                    .map(|k| {
                        if b.inv_inertia[k] > 0.0 {
                            0.5 * (1.0 / b.inv_inertia[k]) * w_local[k] * w_local[k]
                        } else {
                            0.0
                        }
                    })
                    .sum::<f64>();
                0.5 * m * v2 + rot_e
            })
            .sum()
    }

    /// Total linear momentum of all dynamic bodies.
    pub fn total_momentum(&self) -> [f64; 3] {
        let mut p = [0.0; 3];
        for b in self.bodies.iter().filter(|b| b.is_dynamic()) {
            let m = 1.0 / b.inv_mass;
            for (slot, v) in p.iter_mut().zip(b.twist.v) {
                *slot += m * v;
            }
        }
        p
    }
}
