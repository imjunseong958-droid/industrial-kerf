//! Rest data and local projections of the co-rotational surface energy.
//!
//! The linearised membrane term $\frac{k_s}{2} \Delta x^\top L_+ \Delta x$ is the sum over edges
//! of $\frac{k_s}{2} w_{ij}^+ \|(x_i - x_j) - (X_i - X_j)\|^2$. The co-rotational energy keeps
//! every weight and replaces each rest edge by its image under the rotation that fits the
//! triangle best, so the quadratic part, and with it the system matrix, stays the same:
//! $$E_s(x) = \frac{k_s}{2} \sum_t \min_{Q_t} \sum_{k \in t} c_{tk} \|e_k - Q_t \bar e_k\|^2,
//! \qquad \sum_{t \ni ij} c_{t,ij} = w_{ij}^+ .$$
//! $\bar e_k$ are the rest edges in the triangle's own plane and $Q_t$ is a $3 \times 2$ matrix
//! with orthonormal columns, the image of the rest tangent frame under a rotation. An edge splits
//! its weight evenly between the triangles that share it.
//!
//! The bending term $\frac{k_b}{2} \|M^{-1/2} L_+ \Delta x\|^2$ becomes
//! $\frac{k_b}{2} \sum_i M_i^{-1} (\|(L_+ x)_i\| - \|(L_+ X)_i\|)^2$: each vertex's Laplacian
//! vector is compared with the nearest vector of its rest length, as the bending constraint of
//! Projective Dynamics does (Bouaziz et al. 2014).

use kerf_geom::dec::{CotangentOperator, DecError};

type V3 = [f64; 3];

#[inline]
fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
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

#[inline]
fn scaled(a: V3, s: f64) -> V3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

/// `a * s + b * t`.
#[inline]
fn mix(a: V3, s: f64, b: V3, t: f64) -> V3 {
    [
        a[0] * s + b[0] * t,
        a[1] * s + b[1] * t,
        a[2] * s + b[2] * t,
    ]
}

/// The unit vector along `a`, or `None` when `a` is too short or not finite.
#[inline]
fn unit(a: V3, floor: f64) -> Option<V3> {
    let len = dot(a, a).sqrt();
    (len.is_finite() && len > floor).then(|| scaled(a, 1.0 / len))
}

/// One triangle's rest edges, `v[k] -> v[k + 1]`, in its own plane.
#[derive(Clone, Debug)]
struct TriRest {
    v: [usize; 3],
    /// The share of each edge's positive weight this triangle carries.
    c: [f64; 3],
    /// Rest edges in the coordinates of `basis`.
    e2: [[f64; 2]; 3],
    /// Orthonormal rest tangent frame.
    basis: [V3; 2],
    /// $\sum_k c_k \|\bar e_k\|^2$, the size a singular value is judged against.
    scale: f64,
}

/// An edge of the operator no usable triangle carries. It keeps the linearised term.
#[derive(Clone, Debug)]
struct OrphanEdge {
    lo: usize,
    hi: usize,
    w: f64,
    /// `X_hi - X_lo`.
    rest: V3,
}

/// Everything the co-rotational energy needs from the rest mesh.
#[derive(Clone, Debug)]
pub(crate) struct CorotRest {
    tris: Vec<TriRest>,
    orphans: Vec<OrphanEdge>,
    /// $(L_+ X)_i$.
    rest_lap: Vec<V3>,
    /// $\|(L_+ X)_i\|$.
    rest_lap_len: Vec<f64>,
}

/// Elastic energy and its unmasked gradient at one configuration.
pub(crate) struct CorotElastic {
    pub energy: f64,
    /// `3 * n` entries. The caller zeroes the rows of fixed vertices.
    pub grad: Vec<f64>,
}

impl CorotRest {
    pub(crate) fn build(
        rest: &[V3],
        triangles: &[[u32; 3]],
        op: &CotangentOperator,
    ) -> Result<Self, DecError> {
        let n = rest.len();
        let cols = op.col_idx();
        let weights = op.positive_weights();
        // The slot of the directed entry `a -> b` in the operator's rows.
        let slot = |a: usize, b: usize| -> Option<usize> {
            let range = op.row_range(a);
            let start = range.start;
            cols[range].binary_search(&b).ok().map(|at| start + at)
        };

        let mut share = vec![0u32; cols.len()];
        let mut framed: Vec<([usize; 3], [usize; 3], [V3; 2])> = Vec::new();
        for tri in triangles {
            let v = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
            if v.iter().any(|&i| i >= n) || v[0] == v[1] || v[1] == v[2] || v[2] == v[0] {
                continue;
            }
            let e01 = sub(rest[v[1]], rest[v[0]]);
            let e02 = sub(rest[v[2]], rest[v[0]]);
            let normal = cross(e01, e02);
            let (Some(b1), Some(nrm)) = (unit(e01, 0.0), unit(normal, 0.0)) else {
                continue;
            };
            let Some(b2) = unit(cross(nrm, b1), 0.0) else {
                continue;
            };
            let mut slots = [0usize; 3];
            let mut found = true;
            for k in 0..3 {
                let (a, b) = (v[k], v[(k + 1) % 3]);
                match slot(a.min(b), a.max(b)) {
                    Some(s) => slots[k] = s,
                    None => found = false,
                }
            }
            if !found {
                continue;
            }
            for s in slots {
                share[s] += 1;
            }
            framed.push((v, slots, [b1, b2]));
        }

        let mut tris = Vec::with_capacity(framed.len());
        for (v, slots, basis) in framed {
            let mut c = [0.0f64; 3];
            let mut e2 = [[0.0f64; 2]; 3];
            let mut scale = 0.0f64;
            for k in 0..3 {
                let e = sub(rest[v[(k + 1) % 3]], rest[v[k]]);
                e2[k] = [dot(e, basis[0]), dot(e, basis[1])];
                c[k] = weights[slots[k]] / f64::from(share[slots[k]]);
                scale += c[k] * (e2[k][0] * e2[k][0] + e2[k][1] * e2[k][1]);
            }
            if !(scale.is_finite() && scale > 0.0) {
                // Every edge has zero weight, so the triangle carries no energy.
                continue;
            }
            tris.push(TriRest {
                v,
                c,
                e2,
                basis,
                scale,
            });
        }

        let mut orphans = Vec::new();
        for lo in 0..n {
            for k in op.row_range(lo) {
                let hi = cols[k];
                if hi > lo && share[k] == 0 && weights[k] > 0.0 {
                    orphans.push(OrphanEdge {
                        lo,
                        hi,
                        w: weights[k],
                        rest: sub(rest[hi], rest[lo]),
                    });
                }
            }
        }

        let mut rest_lap = vec![[0.0f64; 3]; n];
        let mut axis_in = vec![0.0f64; n];
        let mut axis_out = vec![0.0f64; n];
        for axis in 0..3 {
            for i in 0..n {
                axis_in[i] = rest[i][axis];
            }
            op.apply_positive(&axis_in, &mut axis_out)?;
            for i in 0..n {
                rest_lap[i][axis] = axis_out[i];
            }
        }
        let rest_lap_len = rest_lap.iter().map(|l| dot(*l, *l).sqrt()).collect();

        Ok(Self {
            tris,
            orphans,
            rest_lap,
            rest_lap_len,
        })
    }

    /// The elastic energy at `q` (`3 * n` coordinates) with every projection at its optimum, and
    /// its gradient. The gradient of the energy with the projections held fixed is the same
    /// vector, since each projection minimises the energy.
    pub(crate) fn elastic(
        &self,
        op: &CotangentOperator,
        stretch: f64,
        bending: f64,
        q: &[f64],
    ) -> Result<CorotElastic, DecError> {
        let n = self.rest_lap.len();
        let at = |i: usize| -> V3 { [q[i * 3], q[i * 3 + 1], q[i * 3 + 2]] };
        let mut grad = vec![0.0f64; n * 3];
        let mut energy = 0.0f64;

        if stretch > 0.0 {
            let mut sum = 0.0f64;
            for tri in &self.tris {
                let x = [at(tri.v[0]), at(tri.v[1]), at(tri.v[2])];
                let e = [sub(x[1], x[0]), sub(x[2], x[1]), sub(x[0], x[2])];
                let frame = project_triangle(tri, &e);
                for k in 0..3 {
                    let target = mix(frame[0], tri.e2[k][0], frame[1], tri.e2[k][1]);
                    let r = sub(e[k], target);
                    sum += tri.c[k] * dot(r, r);
                    let (a, b) = (tri.v[k] * 3, tri.v[(k + 1) % 3] * 3);
                    let f = stretch * tri.c[k];
                    for axis in 0..3 {
                        grad[b + axis] += f * r[axis];
                        grad[a + axis] -= f * r[axis];
                    }
                }
            }
            for edge in &self.orphans {
                let r = sub(sub(at(edge.hi), at(edge.lo)), edge.rest);
                sum += edge.w * dot(r, r);
                let f = stretch * edge.w;
                for axis in 0..3 {
                    grad[edge.hi * 3 + axis] += f * r[axis];
                    grad[edge.lo * 3 + axis] -= f * r[axis];
                }
            }
            energy += 0.5 * stretch * sum;
        }

        if bending > 0.0 {
            let inv_m = op.inv_mass();
            let mut lap = vec![[0.0f64; 3]; n];
            let mut axis_in = vec![0.0f64; n];
            let mut axis_out = vec![0.0f64; n];
            for axis in 0..3 {
                for i in 0..n {
                    axis_in[i] = q[i * 3 + axis];
                }
                op.apply_positive(&axis_in, &mut axis_out)?;
                for i in 0..n {
                    lap[i][axis] = axis_out[i];
                }
            }
            // `lap` becomes the residual `M^-1 (L x - p)`.
            let mut sum = 0.0f64;
            for i in 0..n {
                let r = sub(lap[i], self.bend_target(i, lap[i]));
                sum += inv_m[i] * dot(r, r);
                lap[i] = scaled(r, inv_m[i]);
            }
            energy += 0.5 * bending * sum;
            for axis in 0..3 {
                for i in 0..n {
                    axis_in[i] = lap[i][axis];
                }
                op.apply_positive(&axis_in, &mut axis_out)?;
                for i in 0..n {
                    grad[i * 3 + axis] += bending * axis_out[i];
                }
            }
        }

        Ok(CorotElastic { energy, grad })
    }

    /// The vector of the rest Laplacian's length nearest to `lap`.
    fn bend_target(&self, i: usize, lap: V3) -> V3 {
        let rest_len = self.rest_lap_len[i];
        if !rest_len.is_finite() || rest_len <= 0.0 {
            return [0.0; 3];
        }
        let len = dot(lap, lap).sqrt();
        if len.is_finite() && len > 1e-12 * rest_len {
            scaled(lap, rest_len / len)
        } else {
            // Every direction is equally near a zero vector. The rest direction is a fixed choice.
            self.rest_lap[i]
        }
    }
}

/// The image of the rest tangent frame under the rotation that fits the triangle's edges `e`
/// best: the $3 \times 2$ matrix $Q$ with orthonormal columns that maximises
/// $\operatorname{tr}(Q^\top G)$ for $G = \sum_k c_k e_k \bar e_k^\top$. It is the orthogonal
/// polar factor $U V^\top$ of $G = U \Sigma V^\top$. A flipped triangle needs no special case,
/// since any two orthonormal vectors in space are a rotation of the rest frame. A collapsed
/// triangle leaves one or both columns free, and they fall back to the rest frame.
fn project_triangle(tri: &TriRest, e: &[V3; 3]) -> [V3; 2] {
    let mut g1 = [0.0f64; 3];
    let mut g2 = [0.0f64; 3];
    for k in 0..3 {
        g1 = mix(g1, 1.0, e[k], tri.c[k] * tri.e2[k][0]);
        g2 = mix(g2, 1.0, e[k], tri.c[k] * tri.e2[k][1]);
    }
    let (a, b, d) = (dot(g1, g1), dot(g1, g2), dot(g2, g2));
    if !(a.is_finite() && b.is_finite() && d.is_finite()) {
        return tri.basis;
    }
    // Leading eigenvector of the symmetric `[[a, b], [b, d]]`, by square roots alone so the
    // result is the same on every machine.
    let v1 = if b == 0.0 {
        if a >= d {
            [1.0, 0.0]
        } else {
            [0.0, 1.0]
        }
    } else {
        let half = 0.5 * (a - d);
        let radius = (half * half + b * b).sqrt();
        let raw = if half >= 0.0 {
            [half + radius, b]
        } else {
            [b, radius - half]
        };
        let len = (raw[0] * raw[0] + raw[1] * raw[1]).sqrt();
        if !(len.is_finite() && len > 0.0) {
            return tri.basis;
        }
        [raw[0] / len, raw[1] / len]
    };
    let v2 = [-v1[1], v1[0]];

    let along = mix(g1, v1[0], g2, v1[1]);
    let s1 = dot(along, along).sqrt();
    if !(s1.is_finite() && s1 > 1e-12 * tri.scale) {
        return tri.basis;
    }
    let u1 = scaled(along, 1.0 / s1);
    let across = mix(g1, v2[0], g2, v2[1]);
    let across = mix(across, 1.0, u1, -dot(across, u1));
    let u2 = unit(across, 1e-9 * s1)
        .or_else(|| {
            // The triangle collapsed onto a line. Keep the rest frame's second direction.
            let rest = mix(tri.basis[0], v2[0], tri.basis[1], v2[1]);
            unit(mix(rest, 1.0, u1, -dot(rest, u1)), 1e-6)
        })
        .unwrap_or_else(|| {
            // That direction lies along the line too. Take the coordinate axis furthest from it.
            let mut axis = 0;
            for k in 1..3 {
                if u1[k].abs() < u1[axis].abs() {
                    axis = k;
                }
            }
            let mut pick = [0.0f64; 3];
            pick[axis] = 1.0;
            unit(mix(pick, 1.0, u1, -u1[axis]), 0.0).unwrap_or(tri.basis[1])
        });

    [mix(u1, v1[0], u2, v2[0]), mix(u1, v1[1], u2, v2[1])]
}
