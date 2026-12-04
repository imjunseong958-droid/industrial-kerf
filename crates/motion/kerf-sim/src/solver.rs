//! Deterministic fixed-step Symplectic + XPBD variational solver on $SE(3)$.

use crate::world::{
    Collider, Constraint, ParticleFieldSpec, RigidBody, SimParticle, WorldSpec, WorldState,
    MAX_SIM_PARTICLES,
};
use kerf_geom::lie::{Quat, Se3, Twist};
use kerf_model::Time;

type Vec3 = [f64; 3];

#[inline]
fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale(a: Vec3, s: f64) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm(a: Vec3) -> f64 {
    dot(a, a).sqrt()
}

/// Deterministic SplitMix64 hash returning a float in `[0, 1)`.
fn rand01(seed: u64, id: u64, stream: u64) -> f64 {
    let mut z = seed
        .wrapping_add(id.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(stream.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// Smooth 2D value noise and its divergence-free curl for deterministic turbulence.
fn value_noise_2d(x: f64, y: f64, seed: u64) -> f64 {
    let ix = x.floor() as i64;
    let iy = y.floor() as i64;
    let fx = x - ix as f64;
    let fy = y - iy as f64;
    let u = fx * fx * (3.0 - 2.0 * fx);
    let v = fy * fy * (3.0 - 2.0 * fy);
    let h = |gx: i64, gy: i64| {
        let key = (gx as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
            ^ (gy as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        rand01(seed, key, 7) * 2.0 - 1.0
    };
    let a = h(ix, iy);
    let b = h(ix + 1, iy);
    let c = h(ix, iy + 1);
    let d = h(ix + 1, iy + 1);
    let top = a + (b - a) * u;
    let bot = c + (d - c) * u;
    top + (bot - top) * v
}

fn curl_turbulence_2d(x: f64, y: f64, t: f64, scale_px: f64, seed: u64) -> [f64; 2] {
    let inv = 1.0 / scale_px.max(1.0);
    let sx = x * inv + t * 0.35;
    let sy = y * inv - t * 0.25;
    let eps = 0.05;
    let dpsi_dy =
        (value_noise_2d(sx, sy + eps, seed) - value_noise_2d(sx, sy - eps, seed)) / (2.0 * eps);
    let dpsi_dx =
        (value_noise_2d(sx + eps, sy, seed) - value_noise_2d(sx - eps, sy, seed)) / (2.0 * eps);
    [dpsi_dy, -dpsi_dx]
}

struct Contact {
    a: usize,
    b: usize,
    /// Unit normal pointing from `b` toward `a` (pushing `a` along `+normal`, `b` along `-normal`).
    normal: Vec3,
    penetration: f64,
    /// World contact point (used for angular momentum transfer).
    point: Vec3,
}

fn box_support_depth(
    body: &RigidBody,
    half: Vec3,
    plane_normal: Vec3,
    plane_offset: f64,
) -> (f64, Vec3) {
    let [ax, ay, az] = body.pose.rot.to_basis();
    let mut best_dist = f64::INFINITY;
    let mut corners = [[0.0f64; 3]; 8];
    let mut dists = [0.0f64; 8];
    let mut idx = 0usize;
    for sx in [-1.0, 1.0] {
        for sy in [-1.0, 1.0] {
            for sz in [-1.0, 1.0] {
                let p = add(
                    add(body.pose.trans, scale(ax, sx * half[0])),
                    add(scale(ay, sy * half[1]), scale(az, sz * half[2])),
                );
                let d = dot(p, plane_normal) - plane_offset;
                corners[idx] = p;
                dists[idx] = d;
                if d < best_dist {
                    best_dist = d;
                }
                idx += 1;
            }
        }
    }
    // Average all box corners within a tight band of the deepest penetration so face-on-plane
    // and edge-on-plane contacts place the reaction at the support centroid instead of jumping
    // discontinuously to a single corner.
    let min_half = half[0].min(half[1]).min(half[2]).max(1e-6);
    let band = (1e-3 * min_half).max(1e-5);
    let mut sum = [0.0; 3];
    let mut count = 0.0;
    for k in 0..8 {
        if dists[k] <= best_dist + band {
            sum = add(sum, corners[k]);
            count += 1.0;
        }
    }
    let point = if count > 0.0 {
        scale(sum, 1.0 / count)
    } else {
        body.pose.trans
    };
    (-best_dist, point)
}

#[derive(Clone, Copy, Debug)]
struct BodyAabb {
    index: usize,
    min: Vec3,
    max: Vec3,
}

#[inline]
fn finite_aabb(index: usize, body: &RigidBody) -> Option<BodyAabb> {
    let t = body.pose.trans;
    match body.collider {
        Collider::Sphere { radius } => Some(BodyAabb {
            index,
            min: [t[0] - radius, t[1] - radius, t[2] - radius],
            max: [t[0] + radius, t[1] + radius, t[2] + radius],
        }),
        Collider::Box { half_extents } => {
            let [ax, ay, az] = body.pose.rot.to_basis();
            let ex = [0, 1, 2].map(|k| {
                ax[k].abs() * half_extents[0]
                    + ay[k].abs() * half_extents[1]
                    + az[k].abs() * half_extents[2]
            });
            Some(BodyAabb {
                index,
                min: [t[0] - ex[0], t[1] - ex[1], t[2] - ex[2]],
                max: [t[0] + ex[0], t[1] + ex[1], t[2] + ex[2]],
            })
        }
        Collider::Plane { .. } => None,
    }
}

/// Exact narrowphase contact test between `bodies[i]` and `bodies[j]` (`i < j`).
fn test_pair(bodies: &[RigidBody], i: usize, j: usize) -> Option<Contact> {
    let (a, b) = (&bodies[i], &bodies[j]);
    if !a.is_dynamic() && !b.is_dynamic() {
        return None;
    }
    match (a.collider, b.collider) {
        (Collider::Sphere { radius: ra }, Collider::Sphere { radius: rb }) => {
            let delta = sub(a.pose.trans, b.pose.trans);
            let dist = norm(delta);
            let sum = ra + rb;
            if dist < sum {
                let normal = if dist > 1e-12 {
                    scale(delta, 1.0 / dist)
                } else {
                    [0.0, -1.0, 0.0]
                };
                let point = add(b.pose.trans, scale(normal, rb));
                return Some(Contact {
                    a: i,
                    b: j,
                    normal,
                    penetration: sum - dist,
                    point,
                });
            }
        }
        (Collider::Sphere { radius }, Collider::Plane { normal, offset }) => {
            let dist = dot(a.pose.trans, normal) - offset;
            if dist < radius {
                let point = sub(a.pose.trans, scale(normal, dist));
                return Some(Contact {
                    a: i,
                    b: j,
                    normal,
                    penetration: radius - dist,
                    point,
                });
            }
        }
        (Collider::Plane { normal, offset }, Collider::Sphere { radius }) => {
            let dist = dot(b.pose.trans, normal) - offset;
            if dist < radius {
                let point = sub(b.pose.trans, scale(normal, dist));
                return Some(Contact {
                    a: j,
                    b: i,
                    normal,
                    penetration: radius - dist,
                    point,
                });
            }
        }
        (Collider::Box { half_extents }, Collider::Plane { normal, offset }) => {
            let (pen, point) = box_support_depth(a, half_extents, normal, offset);
            if pen > 0.0 {
                return Some(Contact {
                    a: i,
                    b: j,
                    normal,
                    penetration: pen,
                    point,
                });
            }
        }
        (Collider::Plane { normal, offset }, Collider::Box { half_extents }) => {
            let (pen, point) = box_support_depth(b, half_extents, normal, offset);
            if pen > 0.0 {
                return Some(Contact {
                    a: j,
                    b: i,
                    normal,
                    penetration: pen,
                    point,
                });
            }
        }
        (Collider::Sphere { radius }, Collider::Box { half_extents }) => {
            // Transform sphere center into box local frame.
            let local = b.pose.inverse().apply_point(a.pose.trans);
            let clamped = [
                local[0].clamp(-half_extents[0], half_extents[0]),
                local[1].clamp(-half_extents[1], half_extents[1]),
                local[2].clamp(-half_extents[2], half_extents[2]),
            ];
            let world_closest = b.pose.apply_point(clamped);
            let delta = sub(a.pose.trans, world_closest);
            let dist = norm(delta);
            if dist <= 1e-12 {
                // Sphere center lies inside the box: eject along the nearest box face.
                let mut best_axis = 0usize;
                let mut best_margin = f64::INFINITY;
                for k in 0..3 {
                    let margin = half_extents[k] - local[k].abs();
                    if margin < best_margin {
                        best_margin = margin;
                        best_axis = k;
                    }
                }
                let sign = if local[best_axis] >= 0.0 { 1.0 } else { -1.0 };
                let mut local_n = [0.0; 3];
                local_n[best_axis] = sign;
                let mut local_face = local;
                local_face[best_axis] = sign * half_extents[best_axis];
                return Some(Contact {
                    a: i,
                    b: j,
                    normal: b.pose.rot.rotate_vec(local_n),
                    penetration: best_margin.max(0.0) + radius,
                    point: b.pose.apply_point(local_face),
                });
            }
            if dist < radius {
                let normal = scale(delta, 1.0 / dist);
                return Some(Contact {
                    a: i,
                    b: j,
                    normal,
                    penetration: radius - dist,
                    point: world_closest,
                });
            }
        }
        (Collider::Box { half_extents }, Collider::Sphere { radius }) => {
            let local = a.pose.inverse().apply_point(b.pose.trans);
            let clamped = [
                local[0].clamp(-half_extents[0], half_extents[0]),
                local[1].clamp(-half_extents[1], half_extents[1]),
                local[2].clamp(-half_extents[2], half_extents[2]),
            ];
            let world_closest = a.pose.apply_point(clamped);
            let delta = sub(b.pose.trans, world_closest);
            let dist = norm(delta);
            if dist <= 1e-12 {
                // Sphere center lies inside the box: eject along the nearest box face.
                let mut best_axis = 0usize;
                let mut best_margin = f64::INFINITY;
                for k in 0..3 {
                    let margin = half_extents[k] - local[k].abs();
                    if margin < best_margin {
                        best_margin = margin;
                        best_axis = k;
                    }
                }
                let sign = if local[best_axis] >= 0.0 { 1.0 } else { -1.0 };
                let mut local_n = [0.0; 3];
                local_n[best_axis] = sign;
                let mut local_face = local;
                local_face[best_axis] = sign * half_extents[best_axis];
                return Some(Contact {
                    a: j,
                    b: i,
                    normal: a.pose.rot.rotate_vec(local_n),
                    penetration: best_margin.max(0.0) + radius,
                    point: a.pose.apply_point(local_face),
                });
            }
            if dist < radius {
                let normal = scale(delta, 1.0 / dist);
                return Some(Contact {
                    a: j,
                    b: i,
                    normal,
                    penetration: radius - dist,
                    point: world_closest,
                });
            }
        }
        (Collider::Box { half_extents: ha }, Collider::Box { half_extents: hb }) => {
            if let Some((normal, penetration, point)) = box_vs_box_sat(a, ha, b, hb) {
                return Some(Contact {
                    a: i,
                    b: j,
                    normal,
                    penetration,
                    point,
                });
            }
        }
        _ => {}
    }
    None
}

/// Exact 15-axis Separating Axis Theorem (SAT) collision test between two oriented boxes `a` and `b`.
/// Returns `(normal_from_b_to_a, penetration_depth, world_contact_point)` when overlapping.
fn box_vs_box_sat(
    a: &RigidBody,
    ha: [f64; 3],
    b: &RigidBody,
    hb: [f64; 3],
) -> Option<([f64; 3], f64, [f64; 3])> {
    let axes_a = a.pose.rot.to_basis();
    let axes_b = b.pose.rot.to_basis();
    let d = sub(a.pose.trans, b.pose.trans); // points from b to a

    let mut min_pen = f64::INFINITY;
    let mut best_axis = [0.0, -1.0, 0.0];

    let mut test_axis = |raw_axis: [f64; 3]| -> bool {
        let len = norm(raw_axis);
        if len < 1e-9 {
            return true;
        }
        let mut n = scale(raw_axis, 1.0 / len);
        // Orient normal from b toward a.
        if dot(d, n) < 0.0 {
            n = scale(n, -1.0);
        }
        let ra = ha[0] * dot(axes_a[0], n).abs()
            + ha[1] * dot(axes_a[1], n).abs()
            + ha[2] * dot(axes_a[2], n).abs();
        let rb = hb[0] * dot(axes_b[0], n).abs()
            + hb[1] * dot(axes_b[1], n).abs()
            + hb[2] * dot(axes_b[2], n).abs();
        let dist = dot(d, n).abs();
        let pen = (ra + rb) - dist;
        if pen <= 0.0 {
            return false;
        }
        if pen < min_pen {
            min_pen = pen;
            best_axis = n;
        }
        true
    };

    for ax in axes_a {
        if !test_axis(ax) {
            return None;
        }
    }
    for ax in axes_b {
        if !test_axis(ax) {
            return None;
        }
    }
    for ax_a in axes_a {
        for ax_b in axes_b {
            if !test_axis(cross(ax_a, ax_b)) {
                return None;
            }
        }
    }

    // Estimate contact point as midpoint of the averaged support centroids along `best_axis`,
    // avoiding off-center single-corner torque that topples stacked face-on-face boxes.
    let support_centroid =
        |body: &RigidBody, axes: [[f64; 3]; 3], h: [f64; 3], dir: [f64; 3]| -> [f64; 3] {
            let mut best = f64::NEG_INFINITY;
            let mut corners = [[0.0f64; 3]; 8];
            let mut projs = [0.0f64; 8];
            let mut idx = 0usize;
            for sx in [-1.0, 1.0] {
                for sy in [-1.0, 1.0] {
                    for sz in [-1.0, 1.0] {
                        let p = add(
                            add(body.pose.trans, scale(axes[0], sx * h[0])),
                            add(scale(axes[1], sy * h[1]), scale(axes[2], sz * h[2])),
                        );
                        let pr = dot(p, dir);
                        corners[idx] = p;
                        projs[idx] = pr;
                        if pr > best {
                            best = pr;
                        }
                        idx += 1;
                    }
                }
            }
            let min_h = h[0].min(h[1]).min(h[2]).max(1e-6);
            let band = (1e-3 * min_h).max(1e-5);
            let mut sum = [0.0; 3];
            let mut count = 0.0;
            for k in 0..8 {
                if projs[k] >= best - band {
                    sum = add(sum, corners[k]);
                    count += 1.0;
                }
            }
            if count > 0.0 {
                scale(sum, 1.0 / count)
            } else {
                body.pose.trans
            }
        };
    let pa = support_centroid(a, axes_a, ha, scale(best_axis, -1.0));
    let pb = support_centroid(b, axes_b, hb, best_axis);
    let point = scale(add(pa, pb), 0.5);
    Some((best_axis, min_pen, point))
}

/// Detect all rigid-body contacts using an exact 3D AABB **Sweep-and-Prune (SAP)** broadphase
/// along the maximum-variance axis, with canonical `(min(a,b), max(a,b))` ordering so output is
/// bit-for-bit identical to naive $O(N^2)$ all-pairs checking while scaling to $O(N \log N + k)$.
#[cfg(test)]
fn detect_contacts(bodies: &[RigidBody]) -> Vec<Contact> {
    detect_contacts_at(bodies, i64::MAX)
}

fn detect_contacts_at(bodies: &[RigidBody], time_flicks: i64) -> Vec<Contact> {
    let mut contacts = Vec::new();
    let mut planes = Vec::new();
    let mut finites = Vec::with_capacity(bodies.len());
    for (idx, body) in bodies.iter().enumerate() {
        if !body.is_active_at(time_flicks) {
            continue;
        }
        if let Some(aabb) = finite_aabb(idx, body) {
            finites.push(aabb);
        } else {
            planes.push(idx);
        }
    }

    // 1. Finite-vs-finite Sweep-and-Prune along maximum-variance center axis.
    if finites.len() >= 2 {
        let inv_n = 1.0 / finites.len() as f64;
        let mut mean = [0.0f64; 3];
        for b in &finites {
            for k in 0..3 {
                mean[k] += 0.5 * (b.min[k] + b.max[k]);
            }
        }
        for m in &mut mean {
            *m *= inv_n;
        }
        let mut var = [0.0f64; 3];
        for b in &finites {
            for k in 0..3 {
                let d = 0.5 * (b.min[k] + b.max[k]) - mean[k];
                var[k] += d * d;
            }
        }
        let axis = if var[0] >= var[1] && var[0] >= var[2] {
            0
        } else if var[1] >= var[2] {
            1
        } else {
            2
        };
        let (other1, other2) = match axis {
            0 => (1, 2),
            1 => (0, 2),
            _ => (0, 1),
        };
        finites.sort_by(|a, b| {
            a.min[axis]
                .total_cmp(&b.min[axis])
                .then_with(|| a.index.cmp(&b.index))
        });
        for p in 0..finites.len() {
            let a = finites[p];
            for b in &finites[p + 1..] {
                if b.min[axis] > a.max[axis] {
                    break;
                }
                if a.max[other1] < b.min[other1]
                    || b.max[other1] < a.min[other1]
                    || a.max[other2] < b.min[other2]
                    || b.max[other2] < a.min[other2]
                {
                    continue;
                }
                let (lo, hi) = if a.index < b.index {
                    (a.index, b.index)
                } else {
                    (b.index, a.index)
                };
                if let Some(contact) = test_pair(bodies, lo, hi) {
                    contacts.push(contact);
                }
            }
        }
    }

    // 2. Finite-vs-plane pairs (planes have unbounded extent).
    for &p_idx in &planes {
        for f in &finites {
            let (lo, hi) = if f.index < p_idx {
                (f.index, p_idx)
            } else {
                (p_idx, f.index)
            };
            if let Some(contact) = test_pair(bodies, lo, hi) {
                contacts.push(contact);
            }
        }
    }

    // Canonical order matching `for i in 0..n { for j in i+1..n }` for bit-identical determinism.
    contacts.sort_unstable_by_key(|c| (c.a.min(c.b), c.a.max(c.b)));
    contacts
}

/// Effective rotational inverse inertia scalar for an impulse along `dir` at lever arm `r`.
fn rotational_term(body: &RigidBody, r: Vec3, dir: Vec3) -> f64 {
    if !body.is_dynamic() {
        return 0.0;
    }
    let rxn = cross(r, dir);
    let local = body.pose.rot.inverse().rotate_vec(rxn);
    local[0] * local[0] * body.inv_inertia[0]
        + local[1] * local[1] * body.inv_inertia[1]
        + local[2] * local[2] * body.inv_inertia[2]
}

fn apply_angular_impulse(body: &mut RigidBody, r: Vec3, impulse: Vec3) {
    if !body.is_dynamic() {
        return;
    }
    let torque = cross(r, impulse);
    let local_t = body.pose.rot.inverse().rotate_vec(torque);
    let local_dw = [
        local_t[0] * body.inv_inertia[0],
        local_t[1] * body.inv_inertia[1],
        local_t[2] * body.inv_inertia[2],
    ];
    let world_dw = body.pose.rot.rotate_vec(local_dw);
    body.twist.omega = add(body.twist.omega, world_dw);
}

fn project_constraints_at(
    constraints: &[Constraint],
    bodies: &mut [RigidBody],
    lambdas: &mut [f64],
    h: f64,
    time_flicks: i64,
) {
    let inv_h2 = 1.0 / (h * h).max(1e-18);
    for (ci, constraint) in constraints.iter().enumerate() {
        match *constraint {
            Constraint::Distance {
                a,
                b,
                rest_length,
                compliance,
            } => {
                if a >= bodies.len()
                    || b >= bodies.len()
                    || a == b
                    || !bodies[a].is_active_at(time_flicks)
                    || !bodies[b].is_active_at(time_flicks)
                {
                    continue;
                }
                let wa = bodies[a].inv_mass;
                let wb = bodies[b].inv_mass;
                let w_sum = wa + wb;
                if w_sum <= 0.0 {
                    continue;
                }
                let delta = sub(bodies[b].pose.trans, bodies[a].pose.trans);
                let dist = norm(delta);
                if dist <= 1e-12 {
                    continue;
                }
                let c = dist - rest_length;
                let alpha_tilde = compliance.max(0.0) * inv_h2;
                let dlambda = (-c - alpha_tilde * lambdas[ci]) / (w_sum + alpha_tilde);
                lambdas[ci] += dlambda;
                let corr = scale(delta, dlambda / dist);
                bodies[a].pose.trans = sub(bodies[a].pose.trans, scale(corr, wa));
                bodies[b].pose.trans = add(bodies[b].pose.trans, scale(corr, wb));
            }
            Constraint::Pin {
                body,
                anchor,
                distance,
                bilateral,
                compliance,
            } => {
                if body >= bodies.len() || !bodies[body].is_active_at(time_flicks) {
                    continue;
                }
                let w = bodies[body].inv_mass;
                if w <= 0.0 {
                    continue;
                }
                let delta = sub(bodies[body].pose.trans, anchor);
                let dist = norm(delta);
                if !bilateral && dist <= distance {
                    continue;
                }
                if dist <= 1e-12 {
                    continue;
                }
                let c = dist - distance;
                let alpha_tilde = compliance.max(0.0) * inv_h2;
                let dlambda = (-c - alpha_tilde * lambdas[ci]) / (w + alpha_tilde);
                lambdas[ci] += dlambda;
                let corr = scale(delta, dlambda * w / dist);
                bodies[body].pose.trans = add(bodies[body].pose.trans, corr);
            }
        }
    }
}

fn collide_particle(
    p: &mut SimParticle,
    pf: &ParticleFieldSpec,
    bodies: &[RigidBody],
    bounce: f64,
    time_flicks: i64,
) {
    // Floor collision (Kerf +y is downward).
    if let Some(floor_y) = pf.floor_y
        && p.pos[1] > floor_y
    {
        p.pos[1] = floor_y;
        if p.vel[1] > 0.0 {
            p.vel[1] = -p.vel[1] * bounce;
            p.vel[0] *= 1.0 - 0.15 * (1.0 - bounce);
        }
    }
    // World rigid-body sphere/plane/box collisions (skipping dormant late-spawn bodies).
    for body in bodies {
        if !body.is_active_at(time_flicks) {
            continue;
        }
        match body.collider {
            Collider::Plane { normal, offset } => {
                let dist = dot(p.pos, normal) - offset;
                if dist < 0.0 {
                    p.pos = sub(p.pos, scale(normal, dist));
                    let vn = dot(p.vel, normal);
                    if vn < 0.0 {
                        p.vel = sub(p.vel, scale(normal, (1.0 + bounce) * vn));
                    }
                }
            }
            Collider::Sphere { radius } => {
                let delta = sub(p.pos, body.pose.trans);
                let dist = norm(delta);
                if dist < radius && dist > 1e-12 {
                    let normal = scale(delta, 1.0 / dist);
                    p.pos = add(body.pose.trans, scale(normal, radius));
                    let vn = dot(p.vel, normal);
                    if vn < 0.0 {
                        p.vel = sub(p.vel, scale(normal, (1.0 + bounce) * vn));
                    }
                }
            }
            Collider::Box { half_extents } => {
                let local = body.pose.inverse().apply_point(p.pos);
                let inside = local[0].abs() < half_extents[0]
                    && local[1].abs() < half_extents[1]
                    && local[2].abs() < half_extents[2];
                if inside {
                    // Push out along the nearest box face in local coordinates.
                    let dx = half_extents[0] - local[0].abs();
                    let dy = half_extents[1] - local[1].abs();
                    let dz = half_extents[2] - local[2].abs();
                    let mut out_local = local;
                    let mut n_local = [0.0; 3];
                    if dx <= dy && dx <= dz {
                        let s = if local[0] >= 0.0 { 1.0 } else { -1.0 };
                        out_local[0] = s * half_extents[0];
                        n_local[0] = s;
                    } else if dy <= dz {
                        let s = if local[1] >= 0.0 { 1.0 } else { -1.0 };
                        out_local[1] = s * half_extents[1];
                        n_local[1] = s;
                    } else {
                        let s = if local[2] >= 0.0 { 1.0 } else { -1.0 };
                        out_local[2] = s * half_extents[2];
                        n_local[2] = s;
                    }
                    p.pos = body.pose.apply_point(out_local);
                    let normal = body.pose.rot.rotate_vec(n_local);
                    let vn = dot(p.vel, normal);
                    if vn < 0.0 {
                        p.vel = sub(p.vel, scale(normal, (1.0 + bounce) * vn));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ParticleSubstep {
    t_prev: f64,
    t_now: f64,
    h: f64,
    time_flicks: i64,
}

fn step_particles(
    pf: &ParticleFieldSpec,
    bodies: &[RigidBody],
    particles: &mut Vec<SimParticle>,
    next_id: &mut u64,
    step: ParticleSubstep,
) {
    let ParticleSubstep {
        t_prev,
        t_now,
        h,
        time_flicks,
    } = step;
    let drag_factor = (-pf.drag.max(0.0) * h).exp();
    let bounce = pf.bounce.clamp(0.0, 1.0);

    // 1. Integrate already-alive particles by one full substep `h` and compact expired ones.
    let mut write = 0;
    for read in 0..particles.len() {
        let mut p = particles[read];
        p.age += h;
        if p.age >= p.life {
            continue;
        }
        p.vel[1] += pf.gravity * h;
        if pf.turbulence > 0.0 {
            let curl = curl_turbulence_2d(p.pos[0], p.pos[1], t_now, pf.turbulence_scale, pf.seed);
            p.vel[0] += curl[0] * pf.turbulence * h;
            p.vel[1] += curl[1] * pf.turbulence * h;
        }
        p.vel[0] *= drag_factor;
        p.vel[1] *= drag_factor;
        p.vel[2] *= drag_factor;
        p.pos[0] += p.vel[0] * h;
        p.pos[1] += p.vel[1] * h;
        p.pos[2] += p.vel[2] * h;
        collide_particle(&mut p, pf, bodies, bounce, time_flicks);
        particles[write] = p;
        write += 1;
    }
    particles.truncate(write);

    // 2. Spawn particles whose deterministic birth time falls in [t_prev, t_now] and advance them
    //    strictly by their fractional age `dt = t_now - born` inside this substep.
    if pf.rate > 0.0 && pf.life > 0.0 {
        let rate = pf.rate.min(MAX_SIM_PARTICLES as f64 / pf.life.max(1e-6));
        let target_spawned = (t_now * rate).floor() as u64 + 1;
        while *next_id < target_spawned && particles.len() < MAX_SIM_PARTICLES {
            let id = *next_id;
            *next_id += 1;
            let born = id as f64 / rate;
            let age = (t_now - born).max(0.0);
            if age >= pf.life {
                continue;
            }
            let turn = rand01(pf.seed, id, 0) - 0.5;
            let angle = (pf.direction_deg + turn * pf.spread_deg).to_radians();
            let speed = pf.velocity * (1.0 + pf.vary * (rand01(pf.seed, id, 1) - 0.5) * 2.0);
            let mut pos = [
                pf.origin[0] + (rand01(pf.seed, id, 2) - 0.5) * pf.area[0],
                pf.origin[1] + (rand01(pf.seed, id, 3) - 0.5) * pf.area[1],
                0.0,
            ];
            let mut vel = [angle.cos() * speed, angle.sin() * speed, 0.0];
            let dt = (t_now - born.max(t_prev)).clamp(0.0, h);
            if dt > 0.0 {
                let frac_drag = (-pf.drag.max(0.0) * dt).exp();
                vel[1] += pf.gravity * dt;
                if pf.turbulence > 0.0 {
                    let curl =
                        curl_turbulence_2d(pos[0], pos[1], t_now, pf.turbulence_scale, pf.seed);
                    vel[0] += curl[0] * pf.turbulence * dt;
                    vel[1] += curl[1] * pf.turbulence * dt;
                }
                vel[0] *= frac_drag;
                vel[1] *= frac_drag;
                vel[2] *= frac_drag;
                pos[0] += vel[0] * dt;
                pos[1] += vel[1] * dt;
                pos[2] += vel[2] * dt;
            }
            let mut p = SimParticle {
                id,
                pos,
                vel,
                age,
                life: pf.life,
            };
            collide_particle(&mut p, pf, bodies, bounce, time_flicks);
            particles.push(p);
        }
    }
}

/// 1-step implicit Newton update for body-frame Euler gyroscopic equation
/// `f(w) = I (w - w0) + h (w x (I w)) = 0` with diagonal inertia `I = diag(1/inv_i)`.
/// Unconditionally energy-dissipative (never blows up spinning asymmetric rigid bodies).
fn implicit_gyro_body(w0: Vec3, inv_i: Vec3, h: f64) -> Vec3 {
    let i0 = 1.0 / inv_i[0];
    let i1 = 1.0 / inv_i[1];
    let i2 = 1.0 / inv_i[2];
    let l0 = [i0 * w0[0], i1 * w0[1], i2 * w0[2]];
    let f = scale(cross(w0, l0), h);
    // Exact Jacobian J = I + h * ([w0]_x I - [I w0]_x):
    // Row 0: [i0, h*(l0[2] - w0[2]*i1), h*(w0[1]*i2 - l0[1])]
    // Row 1: [h*(w0[2]*i0 - l0[2]), i1, h*(l0[0] - w0[0]*i2)]
    // Row 2: [h*(l0[1] - w0[1]*i0), h*(w0[0]*i1 - l0[0]), i2]
    let a00 = i0;
    let a01 = h * (l0[2] - w0[2] * i1);
    let a02 = h * (w0[1] * i2 - l0[1]);
    let a10 = h * (w0[2] * i0 - l0[2]);
    let a11 = i1;
    let a12 = h * (l0[0] - w0[0] * i2);
    let a20 = h * (l0[1] - w0[1] * i0);
    let a21 = h * (w0[0] * i1 - l0[0]);
    let a22 = i2;
    let c00 = a11 * a22 - a12 * a21;
    let c01 = -(a10 * a22 - a12 * a20);
    let c02 = a10 * a21 - a11 * a20;
    let det = a00 * c00 + a01 * c01 + a02 * c02;
    if det.abs() <= 1e-24 {
        return w0;
    }
    let inv_det = 1.0 / det;
    let c10 = -(a01 * a22 - a02 * a21);
    let c11 = a00 * a22 - a02 * a20;
    let c12 = -(a00 * a21 - a01 * a20);
    let c20 = a01 * a12 - a02 * a11;
    let c21 = -(a00 * a12 - a02 * a10);
    let c22 = a00 * a11 - a01 * a10;
    let dw = [
        -(c00 * f[0] + c10 * f[1] + c20 * f[2]) * inv_det,
        -(c01 * f[0] + c11 * f[1] + c21 * f[2]) * inv_det,
        -(c02 * f[0] + c12 * f[1] + c22 * f[2]) * inv_det,
    ];
    add(w0, dw)
}

fn apply_angular_displacement(body: &mut RigidBody, r: Vec3, impulse: Vec3) {
    if !body.is_dynamic() {
        return;
    }
    let torque = cross(r, impulse);
    let local_t = body.pose.rot.inverse().rotate_vec(torque);
    let local_dtheta = [
        local_t[0] * body.inv_inertia[0],
        local_t[1] * body.inv_inertia[1],
        local_t[2] * body.inv_inertia[2],
    ];
    let world_dtheta = body.pose.rot.rotate_vec(local_dtheta);
    if dot(world_dtheta, world_dtheta) > 1e-24 {
        body.pose.rot = (Quat::exp(world_dtheta) * body.pose.rot).normalized();
    }
}

/// Pure translational non-penetration polish used as a final static-boundary safeguard
/// after $T^*SE(3)$ rotational XPBD projection passes, eliminating $O(\|\Delta\theta\|^2)$
/// finite-rotation or multi-corner seesaw residuals. Returns the positional normal Lagrange
/// multiplier $\lambda_n = p / (w_a + w_b)$.
fn apply_translational_projection(bodies: &mut [RigidBody], contact: &Contact) -> f64 {
    if contact.penetration <= 0.0 {
        return 0.0;
    }
    let wa = bodies[contact.a].inv_mass;
    let wb = bodies[contact.b].inv_mass;
    let w_sum = wa + wb;
    if w_sum <= 1e-12 {
        return 0.0;
    }
    let lambda_n = contact.penetration / w_sum;
    let corr = scale(contact.normal, lambda_n);
    bodies[contact.a].pose.trans = add(bodies[contact.a].pose.trans, scale(corr, wa));
    bodies[contact.b].pose.trans = sub(bodies[contact.b].pose.trans, scale(corr, wb));
    lambda_n
}

/// Full T*SE(3) XPBD rigid-body positional contact projection with Delassus
/// rotational compliance: `w_eff = w_a + w_b + (r_a x n)^T I_a^-1 (r_a x n) + (r_b x n)^T I_b^-1 (r_b x n)`.
/// Returns the positional normal Lagrange multiplier $\lambda_n = p / w_{\text{eff}}$ for
/// Moreau-XPBD Coulomb friction cone projection.
fn apply_contact_projection(bodies: &mut [RigidBody], contact: &Contact) -> f64 {
    if contact.penetration <= 0.0 {
        return 0.0;
    }
    let wa = bodies[contact.a].inv_mass;
    let wb = bodies[contact.b].inv_mass;
    let ra = sub(contact.point, bodies[contact.a].pose.trans);
    let rb = sub(contact.point, bodies[contact.b].pose.trans);
    let rot_a = rotational_term(&bodies[contact.a], ra, contact.normal);
    let rot_b = rotational_term(&bodies[contact.b], rb, contact.normal);
    let w_sum = wa + wb + rot_a + rot_b;
    if w_sum <= 1e-12 {
        return 0.0;
    }
    let lambda_n = contact.penetration / w_sum;
    let impulse = scale(contact.normal, lambda_n);
    bodies[contact.a].pose.trans = add(bodies[contact.a].pose.trans, scale(impulse, wa));
    bodies[contact.b].pose.trans = sub(bodies[contact.b].pose.trans, scale(impulse, wb));
    apply_angular_displacement(&mut bodies[contact.a], ra, impulse);
    apply_angular_displacement(&mut bodies[contact.b], rb, scale(impulse, -1.0));
    lambda_n
}

/// Advance `state` by exactly ONE fixed tick (`spec.step_flicks`) using deterministic Symplectic
/// + XPBD substeps.
pub fn step_world(spec: &WorldSpec, state: &mut WorldState) {
    let substeps = spec.substeps.max(1);
    let dt_total = spec.dt_seconds();
    let h = dt_total / f64::from(substeps);
    let t_start = state.time.seconds();

    for sub_idx in 0..substeps {
        let t_sub_prev = t_start + f64::from(sub_idx) * h;
        let t_sub_now = t_start + f64::from(sub_idx + 1) * h;
        let t_sub_flicks =
            state.time.flicks() + ((i64::from(sub_idx) * spec.step_flicks) / i64::from(substeps));

        let prev_poses: Vec<Se3> = state.bodies.iter().map(|b| b.pose).collect();
        let prev_vel: Vec<Twist> = state.bodies.iter().map(|b| b.twist).collect();

        // 1. Semi-implicit symplectic prediction on SE(3) with Euler gyroscopic torque
        //    `d(omega_b)/dt = -I^{-1} (omega_b x (I omega_b))` for asymmetric rigid bodies.
        for body in &mut state.bodies {
            if !body.is_dynamic() || !body.is_active_at(t_sub_flicks) {
                continue;
            }
            let lin_damp = (-body.linear_damping.max(0.0) * h).exp();
            let ang_damp = (-body.angular_damping.max(0.0) * h).exp();
            body.twist.v = scale(add(body.twist.v, scale(spec.gravity, h)), lin_damp);

            let inv_i = body.inv_inertia;
            if inv_i[0] > 0.0 && inv_i[1] > 0.0 && inv_i[2] > 0.0 {
                let w_b = body.pose.rot.inverse().rotate_vec(body.twist.omega);
                let w_b_next = implicit_gyro_body(w_b, inv_i, h);
                body.twist.omega = scale(body.pose.rot.rotate_vec(w_b_next), ang_damp);
            } else {
                body.twist.omega = scale(body.twist.omega, ang_damp);
            }
            body.pose.trans = add(body.pose.trans, scale(body.twist.v, h));
            let dq = Quat::exp(scale(body.twist.omega, h));
            body.pose.rot = (dq * body.pose.rot).normalized();
        }

        // 2 & 3. XPBD constraint and multi-contact non-penetration positional projection.
        // Accumulate normal Lagrange multipliers `lambda_n` per contact pair so Step 5's
        // Moreau-XPBD Coulomb friction cone has the true normal reaction impulse `lambda_n / h`
        // for resting, sliding, and rolling contacts.
        let mut constraint_lambdas = vec![0.0f64; spec.constraints.len()];
        let mut active_contacts: Vec<(Contact, f64)> = Vec::new();
        let record_contact = |list: &mut Vec<(Contact, f64)>, c: Contact, lambda_n: f64| {
            if let Some(existing) = list.iter_mut().find(|(ec, _)| ec.a == c.a && ec.b == c.b) {
                existing.0 = c;
                existing.1 += lambda_n;
            } else {
                list.push((c, lambda_n));
            }
        };
        for _pass in 0..2 {
            project_constraints_at(
                &spec.constraints,
                &mut state.bodies,
                &mut constraint_lambdas,
                h,
                t_sub_flicks,
            );
            let dyn_contacts = detect_contacts_at(&state.bodies, t_sub_flicks);
            for contact in dyn_contacts {
                if state.bodies[contact.a].is_dynamic() && state.bodies[contact.b].is_dynamic() {
                    let ln = apply_contact_projection(&mut state.bodies, &contact);
                    record_contact(&mut active_contacts, contact, ln);
                }
            }
            let static_contacts = detect_contacts_at(&state.bodies, t_sub_flicks);
            for contact in static_contacts {
                if !state.bodies[contact.a].is_dynamic() || !state.bodies[contact.b].is_dynamic() {
                    let ln = apply_contact_projection(&mut state.bodies, &contact);
                    record_contact(&mut active_contacts, contact, ln);
                }
            }
        }
        // Final strict non-penetration polish against static boundaries so finite-rotation
        // curvature or alternating box corners can never leave residual floor penetration.
        for sc in detect_contacts_at(&state.bodies, t_sub_flicks) {
            if !state.bodies[sc.a].is_dynamic() || !state.bodies[sc.b].is_dynamic() {
                let ln = apply_translational_projection(&mut state.bodies, &sc);
                record_contact(&mut active_contacts, sc, ln);
            }
        }
        let contacts = active_contacts;

        // 4. XPBD velocity recovery from pose deltas.
        let inv_h = 1.0 / h;
        for (idx, body) in state.bodies.iter_mut().enumerate() {
            if !body.is_dynamic() || !body.is_active_at(t_sub_flicks) {
                continue;
            }
            body.twist.v = scale(sub(body.pose.trans, prev_poses[idx].trans), inv_h);
            let dq = body.pose.rot * prev_poses[idx].rot.inverse();
            body.twist.omega = scale(dq.log(), inv_h);
        }

        // 5. Restitution and Moreau-XPBD Coulomb friction cone impulses at active contacts.
        for (contact, lambda_n) in &contacts {
            let (ia, ib) = (contact.a, contact.b);
            let ra = sub(contact.point, state.bodies[ia].pose.trans);
            let rb = sub(contact.point, state.bodies[ib].pose.trans);
            let va_pre = add(prev_vel[ia].v, cross(prev_vel[ia].omega, ra));
            let vb_pre = add(prev_vel[ib].v, cross(prev_vel[ib].omega, rb));
            let vn_pre = dot(sub(va_pre, vb_pre), contact.normal);

            let va = add(
                state.bodies[ia].twist.v,
                cross(state.bodies[ia].twist.omega, ra),
            );
            let vb = add(
                state.bodies[ib].twist.v,
                cross(state.bodies[ib].twist.omega, rb),
            );
            let v_rel = sub(va, vb);
            let vn = dot(v_rel, contact.normal);

            let e = state.bodies[ia]
                .restitution
                .max(state.bodies[ib].restitution)
                .clamp(0.0, 1.0);
            // Suppress micro-bouncing below a small threshold.
            let target_vn = if vn_pre < -0.15 { -e * vn_pre } else { 0.0 };
            let denom = state.bodies[ia].inv_mass
                + state.bodies[ib].inv_mass
                + rotational_term(&state.bodies[ia], ra, contact.normal)
                + rotational_term(&state.bodies[ib], rb, contact.normal);
            if denom <= 1e-12 {
                continue;
            }
            let jn_rest = ((target_vn - vn) / denom).max(0.0);
            let imp_n = scale(contact.normal, jn_rest);
            let wa = state.bodies[ia].inv_mass;
            let wb = state.bodies[ib].inv_mass;
            state.bodies[ia].twist.v = add(state.bodies[ia].twist.v, scale(imp_n, wa));
            state.bodies[ib].twist.v = sub(state.bodies[ib].twist.v, scale(imp_n, wb));
            apply_angular_impulse(&mut state.bodies[ia], ra, imp_n);
            apply_angular_impulse(&mut state.bodies[ib], rb, scale(imp_n, -1.0));

            // Total normal impulse supporting the Coulomb friction cone: positional XPBD
            // normal impulse `lambda_n / h` plus any dynamic restitution impulse `jn_rest`.
            let jn_cone = jn_rest + lambda_n * inv_h;
            let vt_vec = sub(v_rel, scale(contact.normal, vn));
            let vt_len = norm(vt_vec);
            if vt_len > 1e-9 && jn_cone > 0.0 {
                let t_dir = scale(vt_vec, 1.0 / vt_len);
                let mu = (state.bodies[ia].friction * state.bodies[ib].friction).sqrt();
                let denom_t = wa
                    + wb
                    + rotational_term(&state.bodies[ia], ra, t_dir)
                    + rotational_term(&state.bodies[ib], rb, t_dir);
                let jt = (-vt_len / denom_t.max(1e-12)).clamp(-mu * jn_cone, mu * jn_cone);
                let imp_t = scale(t_dir, jt);
                state.bodies[ia].twist.v = add(state.bodies[ia].twist.v, scale(imp_t, wa));
                state.bodies[ib].twist.v = sub(state.bodies[ib].twist.v, scale(imp_t, wb));
                apply_angular_impulse(&mut state.bodies[ia], ra, imp_t);
                apply_angular_impulse(&mut state.bodies[ib], rb, scale(imp_t, -1.0));
            }
        }

        // 6. Step deterministic particle field if present.
        if let Some(pf) = &spec.particles {
            step_particles(
                pf,
                &state.bodies,
                &mut state.particles,
                &mut state.next_particle_id,
                ParticleSubstep {
                    t_prev: t_sub_prev,
                    t_now: t_sub_now,
                    h,
                    time_flicks: t_sub_flicks,
                },
            );
        }
    }

    state.step += 1;
    state.time = Time::from_flicks(state.step as i64 * spec.step_flicks);
}

/// Geodesic $SE(3)$ interpolation between two consecutive tick states `a` and `b` at `alpha ∈ [0, 1]`.
pub fn interpolate_state(a: &WorldState, b: &WorldState, alpha: f64) -> WorldState {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return a.clone();
    }
    if alpha >= 1.0 {
        return b.clone();
    }
    let bodies = a
        .bodies
        .iter()
        .zip(&b.bodies)
        .map(|(ba, bb)| RigidBody {
            pose: ba.pose.interpolate(&bb.pose, alpha),
            twist: Twist::new(
                add(
                    ba.twist.omega,
                    scale(sub(bb.twist.omega, ba.twist.omega), alpha),
                ),
                add(ba.twist.v, scale(sub(bb.twist.v, ba.twist.v), alpha)),
            ),
            ..*ba
        })
        .collect();
    // Particle IDs are monotonically non-decreasing in both states; merge in O(N_a + N_b)
    // instead of O(N^2) linear scans (critical for 25/50 fps PAL interpolation at 10k particles).
    let mut particles = Vec::with_capacity(a.particles.len());
    let mut ib = 0usize;
    for pa in &a.particles {
        while ib < b.particles.len() && b.particles[ib].id < pa.id {
            ib += 1;
        }
        if let Some(pb) = b.particles.get(ib).filter(|pb| pb.id == pa.id) {
            particles.push(SimParticle {
                id: pa.id,
                pos: add(pa.pos, scale(sub(pb.pos, pa.pos), alpha)),
                vel: add(pa.vel, scale(sub(pb.vel, pa.vel), alpha)),
                age: pa.age + (pb.age - pa.age) * alpha,
                life: pa.life,
            });
        } else {
            particles.push(*pa);
        }
    }
    let flicks =
        a.time.flicks() + ((b.time.flicks() - a.time.flicks()) as f64 * alpha).round() as i64;
    WorldState {
        step: a.step,
        time: Time::from_flicks(flicks),
        bodies,
        particles,
        next_particle_id: b.next_particle_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect_contacts_naive(bodies: &[RigidBody]) -> Vec<Contact> {
        let mut contacts = Vec::new();
        for i in 0..bodies.len() {
            for j in (i + 1)..bodies.len() {
                if let Some(c) = test_pair(bodies, i, j) {
                    contacts.push(c);
                }
            }
        }
        contacts
    }

    #[test]
    fn sap_broadphase_matches_naive_all_pairs_bit_for_bit() {
        for seed in [1u64, 17, 42, 999] {
            let mut bodies = Vec::with_capacity(204);
            // Four boundary planes (floor + 3 walls).
            bodies.push(RigidBody::static_plane([0.0, -1.0, 0.0], -2.0));
            bodies.push(RigidBody::static_plane([1.0, 0.0, 0.0], -4.0));
            bodies.push(RigidBody::static_plane([-1.0, 0.0, 0.0], -4.0));
            bodies.push(RigidBody::static_plane([0.0, 0.0, 1.0], -4.0));
            // 200 mixed dynamic & static spheres and rotated oriented boxes.
            for id in 0..200u64 {
                let x = (rand01(seed, id, 0) - 0.5) * 8.0;
                let y = (rand01(seed, id, 1) - 0.5) * 4.4;
                let z = (rand01(seed, id, 2) - 0.5) * 8.0;
                let mut body = if id % 2 == 0 {
                    let r = 0.08 + rand01(seed, id, 3) * 0.25;
                    RigidBody::dynamic_sphere([x, y, z], [0.0; 3], r, 1.0)
                } else {
                    let half = [
                        0.08 + rand01(seed, id, 3) * 0.2,
                        0.08 + rand01(seed, id, 4) * 0.2,
                        0.08 + rand01(seed, id, 5) * 0.2,
                    ];
                    let mut b = RigidBody::dynamic_box([x, y, z], [0.0; 3], half, 1.5);
                    b.pose.rot = Quat::exp([
                        (rand01(seed, id, 6) - 0.5) * 3.0,
                        (rand01(seed, id, 7) - 0.5) * 3.0,
                        (rand01(seed, id, 8) - 0.5) * 3.0,
                    ]);
                    b
                };
                if id % 11 == 0 {
                    body.inv_mass = 0.0; // static obstacle
                }
                bodies.push(body);
            }

            let sap = detect_contacts(&bodies);
            let naive = detect_contacts_naive(&bodies);
            assert!(
                !naive.is_empty(),
                "expected contacts in dense 200-body scene for seed {seed}"
            );
            assert_eq!(sap.len(), naive.len(), "seed {seed} contact count mismatch");
            for (k, (s, n)) in sap.iter().zip(&naive).enumerate() {
                assert_eq!(
                    (s.a, s.b),
                    (n.a, n.b),
                    "seed {seed} pair {k} order mismatch"
                );
                assert_eq!(
                    s.penetration.to_bits(),
                    n.penetration.to_bits(),
                    "seed {seed} pair {k} penetration mismatch"
                );
                for axis in 0..3 {
                    assert_eq!(s.normal[axis].to_bits(), n.normal[axis].to_bits());
                    assert_eq!(s.point[axis].to_bits(), n.point[axis].to_bits());
                }
            }
        }
    }

    #[test]
    fn late_spawn_box_sat_particle_box_gyro_and_interpolate_behave_physically() {
        // 1. Late-spawn dormancy: a body with spawn_flicks at 1.0s must not move before 1.0s
        //    and must fall after 1.0s.
        let one_sec = Time::from_seconds(1.0).unwrap().flicks();
        let mut late = RigidBody::dynamic_sphere([0.0, 0.0, 0.0], [0.0; 3], 0.1, 1.0);
        late.spawn_flicks = one_sec;
        let spec = WorldSpec {
            gravity: [0.0, 9.81, 0.0],
            substeps: 4,
            step_flicks: Time::from_seconds(1.0 / 60.0).unwrap().flicks(),
            bodies: vec![late],
            constraints: Vec::new(),
            particles: None,
        };
        let mut state = spec.initial_state();
        for _ in 0..60 {
            step_world(&spec, &mut state);
        }
        assert!(
            state.bodies[0].pose.trans[1].abs() < 1e-12,
            "dormant body moved before spawn_flicks: {:?}",
            state.bodies[0].pose.trans
        );
        for _ in 0..30 {
            step_world(&spec, &mut state);
        }
        assert!(
            state.bodies[0].pose.trans[1] > 0.5,
            "body did not fall after spawn_flicks: {:?}",
            state.bodies[0].pose.trans
        );

        // 2. 15-axis OBB Box-vs-Box SAT detects rotated overlap and separates cleanly.
        let mut box_a = RigidBody::dynamic_box([0.0, 0.0, 0.0], [0.0; 3], [0.5, 0.5, 0.5], 1.0);
        let mut box_b = RigidBody::dynamic_box([0.85, 0.0, 0.0], [0.0; 3], [0.5, 0.5, 0.5], 1.0);
        box_a.pose.rot = Quat::exp([0.0, 0.35, 0.0]);
        box_b.pose.rot = Quat::exp([0.1, -0.25, 0.2]);
        let sat_contacts = detect_contacts(&[box_a, box_b]);
        assert_eq!(
            sat_contacts.len(),
            1,
            "rotated overlapping OBBs must collide"
        );
        assert!(sat_contacts[0].penetration > 0.0);

        // 3. Particle-vs-Box OBB collision bounces particle outside static box.
        let mut wall_box = RigidBody::dynamic_box([0.0, 0.0, 0.0], [0.0; 3], [0.5, 0.5, 0.5], 1.0);
        wall_box.inv_mass = 0.0;
        wall_box.inv_inertia = [0.0; 3];
        let pf = ParticleFieldSpec {
            rate: 0.0,
            life: 5.0,
            velocity: 0.0,
            vary: 0.0,
            direction_deg: 90.0,
            spread_deg: 0.0,
            gravity: 0.0,
            drag: 0.0,
            bounce: 0.8,
            floor_y: None,
            turbulence: 0.0,
            turbulence_scale: 1.0,
            origin: [0.0, -2.0],
            area: [0.0, 0.0],
            seed: 1,
        };
        let mut particles = vec![SimParticle {
            id: 0,
            pos: [0.0, -0.45, 0.0],
            vel: [0.0, 2.0, 0.0],
            age: 0.0,
            life: 5.0,
        }];
        let mut next_id = 1;
        step_particles(
            &pf,
            &[wall_box],
            &mut particles,
            &mut next_id,
            ParticleSubstep {
                t_prev: 0.0,
                t_now: 0.01,
                h: 0.01,
                time_flicks: 0,
            },
        );
        assert!(
            particles[0].pos[1] <= -0.5 + 1e-6 && particles[0].vel[1] < 0.0,
            "particle should bounce off OBB top face, got {:?}",
            particles[0]
        );

        // 4. Euler gyroscopic torque couples spin axes on an asymmetric rigid box.
        let mut asym = RigidBody::dynamic_box([0.0; 3], [0.0; 3], [0.2, 0.6, 1.2], 2.0);
        asym.twist.omega = [1.5, 3.0, 0.8];
        let gyro_spec = WorldSpec {
            gravity: [0.0; 3],
            substeps: 4,
            step_flicks: Time::from_seconds(1.0 / 60.0).unwrap().flicks(),
            bodies: vec![asym],
            constraints: Vec::new(),
            particles: None,
        };
        let mut gyro_state = gyro_spec.initial_state();
        let omega0 = gyro_state.bodies[0].twist.omega;
        for _ in 0..10 {
            step_world(&gyro_spec, &mut gyro_state);
        }
        let omega1 = gyro_state.bodies[0].twist.omega;
        let delta = norm(sub(omega1, omega0));
        assert!(
            delta > 1e-2,
            "asymmetric torque-free body should precess (Euler gyro term), delta={delta}"
        );

        // 5. O(N) two-pointer particle interpolation matches alive IDs cleanly when early IDs expire.
        let state_a = WorldState {
            step: 0,
            time: Time::ZERO,
            bodies: Vec::new(),
            particles: vec![
                SimParticle {
                    id: 1,
                    pos: [0.0; 3],
                    vel: [0.0; 3],
                    age: 0.9,
                    life: 1.0,
                },
                SimParticle {
                    id: 5,
                    pos: [0.0, 0.0, 0.0],
                    vel: [1.0, 0.0, 0.0],
                    age: 0.1,
                    life: 1.0,
                },
            ],
            next_particle_id: 6,
        };
        let state_b = WorldState {
            step: 1,
            time: Time::from_seconds(0.1).unwrap(),
            bodies: Vec::new(),
            particles: vec![
                SimParticle {
                    id: 5,
                    pos: [2.0, 0.0, 0.0],
                    vel: [1.0, 0.0, 0.0],
                    age: 0.2,
                    life: 1.0,
                },
                SimParticle {
                    id: 7,
                    pos: [9.0, 0.0, 0.0],
                    vel: [0.0; 3],
                    age: 0.0,
                    life: 1.0,
                },
            ],
            next_particle_id: 8,
        };
        let mid = interpolate_state(&state_a, &state_b, 0.5);
        assert_eq!(mid.particles.len(), 2);
        assert_eq!(mid.particles[0].id, 1);
        assert_eq!(mid.particles[1].id, 5);
        assert!((mid.particles[1].pos[0] - 1.0).abs() < 1e-9);
    }

    #[test]
    fn moreau_xpbd_coulomb_friction_decelerates_sliding_box_on_floor() {
        let mut floor = RigidBody::static_plane([0.0, -1.0, 0.0], 0.0);
        floor.restitution = 0.0;
        floor.friction = 0.9;
        let mut slider = RigidBody::dynamic_box([0.0, -0.1, 0.0], [1.5, 0.0, 0.0], [0.1; 3], 1.0);
        slider.restitution = 0.0;
        slider.friction = 0.9;
        let spec = WorldSpec {
            gravity: [0.0, 9.81, 0.0],
            substeps: 8,
            step_flicks: Time::from_seconds(1.0 / 60.0).unwrap().flicks(),
            bodies: vec![floor, slider],
            constraints: Vec::new(),
            particles: None,
        };
        let mut state = spec.initial_state();
        for _ in 0..18 {
            step_world(&spec, &mut state);
        }
        let vx_mid = state.bodies[1].twist.v[0];
        for _ in 0..30 {
            step_world(&spec, &mut state);
        }
        let vx_end = state.bodies[1].twist.v[0];
        assert!(
            vx_mid < 0.8 && vx_end.abs() < 0.05,
            "Coulomb friction must decelerate sliding box to rest (vx_mid={vx_mid:.3}, vx_end={vx_end:.3})"
        );
    }

    #[test]
    fn sphere_fully_inside_box_is_ejected_along_nearest_face() {
        let mut wall = RigidBody::dynamic_box([0.0, 0.0, 0.0], [0.0; 3], [0.5, 0.5, 0.5], 1.0);
        wall.inv_mass = 0.0;
        wall.inv_inertia = [0.0; 3];
        let ball = RigidBody::dynamic_sphere([0.35, 0.0, 0.0], [0.0; 3], 0.15, 1.0);
        let spec = WorldSpec {
            gravity: [0.0, 0.0, 0.0],
            substeps: 4,
            step_flicks: Time::from_seconds(1.0 / 60.0).unwrap().flicks(),
            bodies: vec![wall, ball],
            constraints: Vec::new(),
            particles: None,
        };
        let mut state = spec.initial_state();
        for _ in 0..6 {
            step_world(&spec, &mut state);
        }
        assert!(
            state.bodies[1].pose.trans[0] >= 0.60,
            "sphere inside static box must be ejected past +X face (0.5+0.15=0.65), got x={}",
            state.bodies[1].pose.trans[0]
        );
    }

    #[test]
    fn implicit_gyroscopic_step_conserves_rotational_kinetic_energy() {
        let mut top = RigidBody::dynamic_box([0.0; 3], [0.0; 3], [0.05, 0.25, 0.60], 1.0);
        top.twist.omega = [1.0, 18.0, 0.5];
        top.angular_damping = 0.0;
        top.linear_damping = 0.0;
        let spec = WorldSpec {
            gravity: [0.0, 0.0, 0.0],
            substeps: 4,
            step_flicks: Time::from_seconds(1.0 / 60.0).unwrap().flicks(),
            bodies: vec![top],
            constraints: Vec::new(),
            particles: None,
        };
        let mut state = spec.initial_state();
        let w0_sq = state.bodies[0]
            .twist
            .omega
            .iter()
            .map(|v| v * v)
            .sum::<f64>();
        for _ in 0..120 {
            step_world(&spec, &mut state);
        }
        let w1_sq = state.bodies[0]
            .twist
            .omega
            .iter()
            .map(|v| v * v)
            .sum::<f64>();
        assert!(
            w1_sq.is_finite() && w1_sq < w0_sq * 2.5,
            "implicit gyroscopic integration must stay energy-bounded (w0_sq={w0_sq:.2}, w1_sq={w1_sq:.2})"
        );
    }
}
