//! Inverse Director Solver: solves agent-declared spatiotemporal goals over the real XPBD
//! simulator and plans smooth $SE(3)$ camera trajectories tracking simulated entities.

use crate::cache::WorldTimeline;
use crate::solver::{step_substep, step_world, DynBody, SimScalar, SubstepScratch};
use crate::world::WorldSpec;
use kerf_geom::lie::{Quat, Se3};
use kerf_model::Time;
use std::ops::{Add, Div, Mul, Neg, Sub};

/// A spatiotemporal arrival goal: body `body` should reach `target_pos` at `arrive_at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrajectoryGoal {
    pub body: usize,
    pub target_pos: [f64; 3],
    pub arrive_at: Time,
}

/// Solution returned by [`solve_launch_velocity`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaunchSolution {
    pub initial_velocity: [f64; 3],
    pub final_pos: [f64; 3],
    pub error: f64,
    pub iterations: usize,
}

fn simulate_body_at(spec: &WorldSpec, body_idx: usize, v0: [f64; 3], arrive_at: Time) -> [f64; 3] {
    let mut local_spec = spec.clone();
    local_spec.bodies[body_idx].twist.v = v0;
    let mut state = local_spec.initial_state();
    let step_flicks = local_spec.step_flicks.max(1);
    let target_step = (arrive_at.flicks().max(0) / step_flicks) as u64;
    while state.step < target_step {
        step_world(&local_spec, &mut state);
    }
    state.bodies[body_idx].pose.trans
}

/// Solve a 3×3 linear system `A x = b` via Gaussian elimination with partial pivoting.
fn solve_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for col in 0..3 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (row, r_vals) in a.iter().enumerate().skip(col + 1) {
            if r_vals[col].abs() > best {
                best = r_vals[col].abs();
                pivot = row;
            }
        }
        if best < 1e-12 {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            b.swap(col, pivot);
        }
        let diag = a[col][col];
        for row in (col + 1)..3 {
            let factor = a[row][col] / diag;
            for k in col..3 {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = [0.0; 3];
    for i in (0..3).rev() {
        let mut sum = b[i];
        for k in (i + 1)..3 {
            sum -= a[i][k] * x[k];
        }
        x[i] = sum / a[i][i];
    }
    Some(x)
}

/// Solve for the initial linear velocity `v0` of `goal.body` so that under the full XPBD world
/// dynamics (gravity, drag, constraints, and collisions) it arrives at `goal.target_pos` at
/// `goal.arrive_at`. Uses Levenberg-Marquardt damped shooting over the exact simulator.
pub fn solve_launch_velocity(
    spec: &WorldSpec,
    goal: &TrajectoryGoal,
    max_iters: usize,
    tol: f64,
) -> Option<LaunchSolution> {
    if goal.body >= spec.bodies.len() || !spec.bodies[goal.body].is_dynamic() {
        return None;
    }
    let dt = goal.arrive_at.seconds().max(spec.dt_seconds());
    let p0 = spec.bodies[goal.body].pose.trans;
    // Closed-form ballistic guess under constant gravity as warm start.
    let mut v = [
        (goal.target_pos[0] - p0[0]) / dt - 0.5 * spec.gravity[0] * dt,
        (goal.target_pos[1] - p0[1]) / dt - 0.5 * spec.gravity[1] * dt,
        (goal.target_pos[2] - p0[2]) / dt - 0.5 * spec.gravity[2] * dt,
    ];
    let mut damping = 1e-3;
    let eps = 1e-4;
    let mut best_pos = simulate_body_at(spec, goal.body, v, goal.arrive_at);
    let residual = |pos: [f64; 3]| {
        [
            pos[0] - goal.target_pos[0],
            pos[1] - goal.target_pos[1],
            pos[2] - goal.target_pos[2],
        ]
    };
    let err_norm = |r: [f64; 3]| (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
    let mut r = residual(best_pos);
    let mut best_err = err_norm(r);

    for iter in 0..max_iters {
        if best_err <= tol {
            return Some(LaunchSolution {
                initial_velocity: v,
                final_pos: best_pos,
                error: best_err,
                iterations: iter,
            });
        }
        // Central-difference 3×3 Jacobian of terminal position w.r.t. initial velocity.
        let mut jac = [[0.0; 3]; 3];
        for col in 0..3 {
            let mut vp = v;
            let mut vm = v;
            vp[col] += eps;
            vm[col] -= eps;
            let pp = simulate_body_at(spec, goal.body, vp, goal.arrive_at);
            let pm = simulate_body_at(spec, goal.body, vm, goal.arrive_at);
            for row in 0..3 {
                jac[row][col] = (pp[row] - pm[row]) / (2.0 * eps);
            }
        }
        // Normal equations: (J^T J + λ I) Δv = -J^T r.
        let mut jtj = [[0.0; 3]; 3];
        let mut neg_jtr = [0.0; 3];
        for i in 0..3 {
            for j in 0..3 {
                let mut s = 0.0;
                for row in &jac {
                    s += row[i] * row[j];
                }
                jtj[i][j] = s;
            }
            jtj[i][i] += damping;
            let mut g = 0.0;
            for (row, rk) in jac.iter().zip(r) {
                g += row[i] * rk;
            }
            neg_jtr[i] = -g;
        }
        let Some(dv) = solve_3x3(jtj, neg_jtr) else {
            damping *= 10.0;
            continue;
        };
        let cand_v = [v[0] + dv[0], v[1] + dv[1], v[2] + dv[2]];
        let cand_pos = simulate_body_at(spec, goal.body, cand_v, goal.arrive_at);
        let cand_r = residual(cand_pos);
        let cand_err = err_norm(cand_r);
        if cand_err < best_err {
            v = cand_v;
            best_pos = cand_pos;
            r = cand_r;
            best_err = cand_err;
            damping = (damping * 0.3).max(1e-9);
        } else {
            damping *= 5.0;
        }
    }

    Some(LaunchSolution {
        initial_velocity: v,
        final_pos: best_pos,
        error: best_err,
        iterations: max_iters,
    })
}

/// Build an orthonormal right-handed Kerf camera pose (`x` right, `y` down, `z` forward) at `eye`
/// looking directly at `target`.
fn look_at_se3(eye: [f64; 3], target: [f64; 3]) -> Se3 {
    let f = [target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]];
    let f_len = (f[0] * f[0] + f[1] * f[1] + f[2] * f[2]).sqrt();
    if f_len <= 1e-12 {
        return Se3::from_translation(eye);
    }
    let forward = [f[0] / f_len, f[1] / f_len, f[2] / f_len];
    // World down is +y in Kerf coordinates; right = down × forward (since x × y = z => y × z = x).
    let world_down = [0.0, 1.0, 0.0];
    let mut right = [
        world_down[1] * forward[2] - world_down[2] * forward[1],
        world_down[2] * forward[0] - world_down[0] * forward[2],
        world_down[0] * forward[1] - world_down[1] * forward[0],
    ];
    let r_len = (right[0] * right[0] + right[1] * right[1] + right[2] * right[2]).sqrt();
    if r_len <= 1e-9 {
        right = [1.0, 0.0, 0.0];
    } else {
        right = [right[0] / r_len, right[1] / r_len, right[2] / r_len];
    }
    // down = forward × right (since z × x = y).
    let down = [
        forward[1] * right[2] - forward[2] * right[1],
        forward[2] * right[0] - forward[0] * right[2],
        forward[0] * right[1] - forward[1] * right[0],
    ];
    Se3::new(Quat::from_basis(right, down, forward), eye)
}

/// Plan a smooth gimbal-lock-free $SE(3)$ camera trajectory tracking `target_body` across `times`,
/// positioned at `target + offset_world` and smoothed via geodesic [`Se3::interpolate`] with factor
/// `smoothing ∈ (0, 1]` (`1.0` = instant lock, smaller = smoother damped tracking).
pub fn plan_tracking_camera(
    timeline: &mut WorldTimeline,
    target_body: usize,
    offset_world: [f64; 3],
    times: &[Time],
    smoothing: f64,
) -> Vec<Se3> {
    let alpha = smoothing.clamp(1e-3, 1.0);
    let mut poses = Vec::with_capacity(times.len());
    for &t in times {
        let state = timeline.state_at(t);
        let Some(body) = state.bodies.get(target_body) else {
            poses.push(Se3::IDENTITY);
            continue;
        };
        let target = body.pose.trans;
        let eye = [
            target[0] + offset_world[0],
            target[1] + offset_world[1],
            target[2] + offset_world[2],
        ];
        let desired = look_at_se3(eye, target);
        let pose = match poses.last() {
            Some(prev) => prev.interpolate(&desired, alpha),
            None => desired,
        };
        poses.push(pose);
    }
    poses
}

// ------------------------------------------------------------------ Exact Tangent-Mode Jet AD

/// Multi-variable continuous control parameters for a dynamic XPBD body (`M = 11` scalar variables):
/// initial linear velocity `v0`, initial angular velocity `omega0`, world gravity `gravity`,
/// linear drag `linear_damping`, and angular drag `angular_damping`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjointControl {
    pub v0: [f64; 3],
    pub omega0: [f64; 3],
    pub gravity: [f64; 3],
    pub linear_damping: f64,
    pub angular_damping: f64,
}

impl AdjointControl {
    pub fn from_world(spec: &WorldSpec, body: usize) -> Option<Self> {
        let b = spec.bodies.get(body)?;
        Some(Self {
            v0: b.twist.v,
            omega0: b.twist.omega,
            gravity: spec.gravity,
            linear_damping: b.linear_damping,
            angular_damping: b.angular_damping,
        })
    }

    pub fn apply_to(&self, spec: &mut WorldSpec, body: usize) {
        spec.gravity = self.gravity;
        if let Some(b) = spec.bodies.get_mut(body) {
            b.twist.v = self.v0;
            b.twist.omega = self.omega0;
            b.linear_damping = self.linear_damping.max(0.0);
            b.angular_damping = self.angular_damping.max(0.0);
        }
    }
}

/// Terminal 6-DOF pose + velocity arrival objective for differentiable trajectory sensitivity:
/// `L = 0.5 * w_pos * ||p_N - target_pos||^2 + 0.5 * w_rot * (1 - (q_N · target_rot)^2) + 0.5 * w_vel * ||v_N - target_vel||^2`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjointGoal {
    pub body: usize,
    pub arrive_at: Time,
    pub target_pos: [f64; 3],
    pub target_rot: Quat,
    pub target_vel: [f64; 3],
    pub w_pos: f64,
    pub w_rot: f64,
    pub w_vel: f64,
}

/// Exact analytical gradient `∂L / ∂θ` across all `M = 11` control variables computed by
/// propagating a first-order multivariate jet (`Dual11`) directly through `solver::step_substep`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjointGradients {
    pub loss: f64,
    pub final_pos: [f64; 3],
    pub final_rot: Quat,
    pub final_vel: [f64; 3],
    pub d_v0: [f64; 3],
    pub d_omega0: [f64; 3],
    pub d_gravity: [f64; 3],
    pub d_linear_damping: f64,
    pub d_angular_damping: f64,
}

/// Result returned by [`solve_adjoint_control`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdjointSolution {
    pub control: AdjointControl,
    pub loss: f64,
    pub final_pos: [f64; 3],
    pub final_rot: Quat,
    pub iterations: usize,
}

const AD_DIM: usize = 11;

/// First-order truncated multivariate jet in `R[e_0, ..., e_10] / <e_i e_j = 0>`, computing primal
/// `step_world` trajectory and exact sensitivities across all `M = 11` parameters in a single
/// forward sweep with `O(1)` memory (no tape allocation).
#[derive(Clone, Copy, Debug)]
struct Dual11 {
    val: f64,
    dot: [f64; AD_DIM],
}

impl Dual11 {
    #[inline]
    fn var(val: f64, idx: usize) -> Self {
        let mut dot = [0.0; AD_DIM];
        dot[idx] = 1.0;
        Self { val, dot }
    }
}

impl Add for Dual11 {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Self) -> Self {
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = self.dot[k] + rhs.dot[k];
        }
        Self {
            val: self.val + rhs.val,
            dot,
        }
    }
}

impl Sub for Dual11 {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = self.dot[k] - rhs.dot[k];
        }
        Self {
            val: self.val - rhs.val,
            dot,
        }
    }
}

impl Mul for Dual11 {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = self.val * rhs.dot[k] + self.dot[k] * rhs.val;
        }
        Self {
            val: self.val * rhs.val,
            dot,
        }
    }
}

impl Div for Dual11 {
    type Output = Self;
    #[inline]
    fn div(self, rhs: Self) -> Self {
        let q = self.val / rhs.val;
        let inv_b = 1.0 / rhs.val;
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = (self.dot[k] - q * rhs.dot[k]) * inv_b;
        }
        Self { val: q, dot }
    }
}

impl Neg for Dual11 {
    type Output = Self;
    #[inline]
    fn neg(self) -> Self {
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = -self.dot[k];
        }
        Self {
            val: -self.val,
            dot,
        }
    }
}

impl SimScalar for Dual11 {
    const ZERO: Self = Self {
        val: 0.0,
        dot: [0.0; AD_DIM],
    };
    const ONE: Self = Self {
        val: 1.0,
        dot: [0.0; AD_DIM],
    };

    #[inline]
    fn from_f64(v: f64) -> Self {
        Self {
            val: v,
            dot: [0.0; AD_DIM],
        }
    }

    #[inline]
    fn val(self) -> f64 {
        self.val
    }

    #[inline]
    fn scale_f64(self, s: f64) -> Self {
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = self.dot[k] * s;
        }
        Self {
            val: self.val * s,
            dot,
        }
    }

    #[inline]
    fn sqrt(self) -> Self {
        let r = self.val.sqrt();
        let factor = if r > 0.0 { 0.5 / r } else { 0.0 };
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = self.dot[k] * factor;
        }
        Self { val: r, dot }
    }

    #[inline]
    fn sin_cos(self) -> (Self, Self) {
        let (s, c) = self.val.sin_cos();
        let mut ds = [0.0; AD_DIM];
        let mut dc = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            ds[k] = c * self.dot[k];
            dc[k] = -s * self.dot[k];
        }
        (Self { val: s, dot: ds }, Self { val: c, dot: dc })
    }

    #[inline]
    fn atan2(self, x: Self) -> Self {
        let val = self.val.atan2(x.val);
        let r2 = self.val * self.val + x.val * x.val;
        let inv_r2 = if r2 > 1e-30 { 1.0 / r2 } else { 0.0 };
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = (x.val * self.dot[k] - self.val * x.dot[k]) * inv_r2;
        }
        Self { val, dot }
    }

    #[inline]
    fn exp(self) -> Self {
        let e = self.val.exp();
        let mut dot = [0.0; AD_DIM];
        for k in 0..AD_DIM {
            dot[k] = e * self.dot[k];
        }
        Self { val: e, dot }
    }

    #[inline]
    fn abs(self) -> Self {
        if self.val > 0.0 {
            self
        } else if self.val < 0.0 {
            -self
        } else {
            Self::ZERO
        }
    }

    #[inline]
    fn clamp_scalar(self, lo: Self, hi: Self) -> Self {
        if self.val <= lo.val {
            lo
        } else if self.val >= hi.val {
            hi
        } else {
            self
        }
    }

    #[inline]
    fn max_f64(self, other: f64) -> Self {
        if self.val > other {
            self
        } else {
            Self::from_f64(other)
        }
    }

    #[inline]
    fn max_nonneg(self) -> Self {
        if self.val < 0.0 {
            Self::ZERO
        } else {
            self
        }
    }
}

/// Evaluate exact terminal loss and analytical gradient `∂L / ∂θ` across all `M = 11` continuous
/// control variables by executing the exact [`crate::solver::step_world`] substep dynamics in
/// vectorized forward-mode jet arithmetic (`Dual11`) — including `spawn_flicks` dormancy,
/// `implicit_gyro_body`, all rigid-body/triangle-mesh contacts, restitution, and Coulomb friction.
pub fn adjoint_gradients(
    spec: &WorldSpec,
    control: &AdjointControl,
    goal: &AdjointGoal,
) -> Option<AdjointGradients> {
    if goal.body >= spec.bodies.len() || !spec.bodies[goal.body].is_dynamic() {
        return None;
    }
    let mut local_spec = spec.clone();
    control.apply_to(&mut local_spec, goal.body);
    let step_flicks = local_spec.step_flicks.max(1);
    let target_step = (goal.arrive_at.flicks().max(0) / step_flicks) as u64;
    let substeps = local_spec.substeps.max(1);
    let h = local_spec.dt_seconds() / f64::from(substeps);

    let mut bodies: Vec<DynBody<'_, Dual11>> = local_spec
        .bodies
        .iter()
        .map(DynBody::from_rigid_body)
        .collect();

    // Seed all M = 11 control tangents on `goal.body` and world gravity.
    {
        let tb = &mut bodies[goal.body];
        tb.v = [
            Dual11::var(control.v0[0], 0),
            Dual11::var(control.v0[1], 1),
            Dual11::var(control.v0[2], 2),
        ];
        tb.omega = [
            Dual11::var(control.omega0[0], 3),
            Dual11::var(control.omega0[1], 4),
            Dual11::var(control.omega0[2], 5),
        ];
        tb.linear_damping = if control.linear_damping < 0.0 {
            Dual11::ZERO
        } else {
            Dual11::var(control.linear_damping, 9)
        };
        tb.angular_damping = if control.angular_damping < 0.0 {
            Dual11::ZERO
        } else {
            Dual11::var(control.angular_damping, 10)
        };
    }
    let gravity = [
        Dual11::var(control.gravity[0], 6),
        Dual11::var(control.gravity[1], 7),
        Dual11::var(control.gravity[2], 8),
    ];

    let mut scratch = SubstepScratch::default();
    for step in 0..target_step {
        let step_time_flicks = step as i64 * local_spec.step_flicks;
        for sub_idx in 0..substeps {
            let t_sub_flicks = step_time_flicks
                + ((i64::from(sub_idx) * local_spec.step_flicks) / i64::from(substeps));
            step_substep(
                gravity,
                &local_spec.constraints,
                &mut bodies,
                h,
                t_sub_flicks,
                &mut scratch,
            );
        }
    }

    let fb = &bodies[goal.body];
    let dp = [
        fb.trans[0] - Dual11::from_f64(goal.target_pos[0]),
        fb.trans[1] - Dual11::from_f64(goal.target_pos[1]),
        fb.trans[2] - Dual11::from_f64(goal.target_pos[2]),
    ];
    let dv = [
        fb.v[0] - Dual11::from_f64(goal.target_vel[0]),
        fb.v[1] - Dual11::from_f64(goal.target_vel[1]),
        fb.v[2] - Dual11::from_f64(goal.target_vel[2]),
    ];
    let qt = goal.target_rot.normalized();
    let qd = fb.rot.w.scale_f64(qt.w)
        + fb.rot.x.scale_f64(qt.x)
        + fb.rot.y.scale_f64(qt.y)
        + fb.rot.z.scale_f64(qt.z);
    let dp2 = dp[0] * dp[0] + dp[1] * dp[1] + dp[2] * dp[2];
    let dv2 = dv[0] * dv[0] + dv[1] * dv[1] + dv[2] * dv[2];
    let loss = dp2.scale_f64(0.5 * goal.w_pos)
        + (Dual11::ONE - qd * qd).scale_f64(0.5 * goal.w_rot)
        + dv2.scale_f64(0.5 * goal.w_vel);

    Some(AdjointGradients {
        loss: loss.val,
        final_pos: [fb.trans[0].val, fb.trans[1].val, fb.trans[2].val],
        final_rot: fb.rot.to_quat(),
        final_vel: [fb.v[0].val, fb.v[1].val, fb.v[2].val],
        d_v0: [loss.dot[0], loss.dot[1], loss.dot[2]],
        d_omega0: [loss.dot[3], loss.dot[4], loss.dot[5]],
        d_gravity: [loss.dot[6], loss.dot[7], loss.dot[8]],
        d_linear_damping: loss.dot[9],
        d_angular_damping: loss.dot[10],
    })
}

/// Optimize multi-variable XPBD controls (`v0` + `omega0`, optionally with gravity/drag) using
/// backtracking gradient descent driven by [`adjoint_gradients`].
pub fn solve_adjoint_control(
    spec: &WorldSpec,
    goal: &AdjointGoal,
    optimize_gravity: bool,
    optimize_damping: bool,
    max_iters: usize,
    tol: f64,
) -> Option<AdjointSolution> {
    let mut ctrl = AdjointControl::from_world(spec, goal.body)?;
    if !spec.bodies[goal.body].is_dynamic() {
        return None;
    }
    let mut cur = adjoint_gradients(spec, &ctrl, goal)?;
    let mut lr = 0.5;
    for iter in 0..max_iters {
        if cur.loss <= tol {
            return Some(AdjointSolution {
                control: ctrl,
                loss: cur.loss,
                final_pos: cur.final_pos,
                final_rot: cur.final_rot,
                iterations: iter,
            });
        }
        let mut accepted = false;
        let mut step = lr;
        for _ in 0..16 {
            let mut cand = ctrl;
            for k in 0..3 {
                cand.v0[k] -= step * cur.d_v0[k];
                cand.omega0[k] -= step * cur.d_omega0[k];
                if optimize_gravity {
                    cand.gravity[k] -= step * 0.25 * cur.d_gravity[k];
                }
            }
            if optimize_damping {
                cand.linear_damping =
                    (cand.linear_damping - step * 0.1 * cur.d_linear_damping).clamp(0.0, 5.0);
                cand.angular_damping =
                    (cand.angular_damping - step * 0.1 * cur.d_angular_damping).clamp(0.0, 5.0);
            }
            let next = adjoint_gradients(spec, &cand, goal)?;
            if next.loss < cur.loss {
                ctrl = cand;
                cur = next;
                lr = (step * 1.4).min(8.0);
                accepted = true;
                break;
            }
            step *= 0.4;
        }
        if !accepted {
            break;
        }
    }
    Some(AdjointSolution {
        control: ctrl,
        loss: cur.loss,
        final_pos: cur.final_pos,
        final_rot: cur.final_rot,
        iterations: max_iters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{Constraint, RigidBody, WorldSpec};
    use proptest::prelude::*;

    fn v_sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }

    fn v_dot(a: [f64; 3], b: [f64; 3]) -> f64 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }

    fn q_arr(q: Quat) -> [f64; 4] {
        [q.w, q.x, q.y, q.z]
    }

    fn q_dot(a: [f64; 4], b: [f64; 4]) -> f64 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
    }

    fn eval_loss_via_step_world(
        spec: &WorldSpec,
        ctrl: &AdjointControl,
        goal: &AdjointGoal,
    ) -> f64 {
        let mut local = spec.clone();
        ctrl.apply_to(&mut local, goal.body);
        let mut state = local.initial_state();
        let step_flicks = local.step_flicks.max(1);
        let target_step = (goal.arrive_at.flicks().max(0) / step_flicks) as u64;
        while state.step < target_step {
            step_world(&local, &mut state);
        }
        let fb = &state.bodies[goal.body];
        let dp = v_sub(fb.pose.trans, goal.target_pos);
        let dv = v_sub(fb.twist.v, goal.target_vel);
        let qd = q_dot(q_arr(fb.pose.rot), q_arr(goal.target_rot.normalized()));
        0.5 * goal.w_pos * v_dot(dp, dp)
            + 0.5 * goal.w_rot * (1.0 - qd * qd)
            + 0.5 * goal.w_vel * v_dot(dv, dv)
    }

    fn assert_grad_close(label: &str, adj: f64, fd: f64) {
        let denom = adj.abs().max(fd.abs()).max(1e-5);
        let rel = (adj - fd).abs() / denom;
        assert!(
            rel < 1e-4,
            "adjoint vs central FD mismatch on {label}: adjoint={adj:.8e}, fd={fd:.8e}, rel={rel:.3e}"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn wave7_adjoint_gradients_match_central_finite_differences(
            vx in -4.0f64..4.0,
            vy in -4.0f64..4.0,
            vz in -4.0f64..4.0,
            wx in -3.0f64..3.0,
            wy in -3.0f64..3.0,
            wz in -3.0f64..3.0,
            gx in -2.0f64..2.0,
            gy in -12.0f64..-1.0,
            gz in -2.0f64..2.0,
            d_lin in 0.05f64..1.2,
            d_ang in 0.05f64..1.2,
            use_pin in any::<bool>(),
        ) {
            let mut body = RigidBody::dynamic_sphere([0.0, -2.0, 0.0], [0.0; 3], 0.3, 1.5);
            body.pose.rot = Quat::exp([0.2, -0.15, 0.3]);
            let mut spec = WorldSpec {
                gravity: [gx, gy, gz],
                substeps: 2,
                step_flicks: Time::from_seconds(1.0 / 24.0).unwrap().flicks(),
                bodies: vec![body],
                constraints: Vec::new(),
                particles: None,
            };
            if use_pin {
                spec.constraints.push(Constraint::Pin {
                    body: 0,
                    anchor: [0.0, -5.0, 0.0],
                    distance: 3.0,
                    bilateral: true,
                    compliance: 0.02,
                });
            }
            let ctrl = AdjointControl {
                v0: [vx, vy, vz],
                omega0: [wx, wy, wz],
                gravity: [gx, gy, gz],
                linear_damping: d_lin,
                angular_damping: d_ang,
            };
            let goal = AdjointGoal {
                body: 0,
                arrive_at: Time::from_seconds(0.375).unwrap(),
                target_pos: [1.5, -1.0, -0.8],
                target_rot: Quat::exp([-0.4, 0.7, -0.2]),
                target_vel: [0.5, 0.2, -0.3],
                w_pos: 1.0,
                w_rot: 2.5,
                w_vel: 0.4,
            };
            let adj = adjoint_gradients(&spec, &ctrl, &goal).expect("adjoint");
            // Optimal central-FD step for f64 (~eps_mach^(1/3)) avoids catastrophic cancellation
            // when a random proptest sample lands near a zero-crossing of a gradient component.
            let eps = 1e-5;

            // Verify forward rollout matches real `step_world` loss identically.
            let ref_loss = eval_loss_via_step_world(&spec, &ctrl, &goal);
            prop_assert!((adj.loss - ref_loss).abs() < 1e-11);

            for k in 0..3 {
                let mut cp = ctrl;
                let mut cm = ctrl;
                cp.v0[k] += eps;
                cm.v0[k] -= eps;
                let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                    - eval_loss_via_step_world(&spec, &cm, &goal))
                    / (2.0 * eps);
                assert_grad_close(&format!("v0[{k}]"), adj.d_v0[k], fd);

                let mut cp = ctrl;
                let mut cm = ctrl;
                cp.omega0[k] += eps;
                cm.omega0[k] -= eps;
                let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                    - eval_loss_via_step_world(&spec, &cm, &goal))
                    / (2.0 * eps);
                assert_grad_close(&format!("omega0[{k}]"), adj.d_omega0[k], fd);

                let mut cp = ctrl;
                let mut cm = ctrl;
                cp.gravity[k] += eps;
                cm.gravity[k] -= eps;
                let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                    - eval_loss_via_step_world(&spec, &cm, &goal))
                    / (2.0 * eps);
                assert_grad_close(&format!("gravity[{k}]"), adj.d_gravity[k], fd);
            }

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.linear_damping += eps;
            cm.linear_damping -= eps;
            let fd_lin = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close("linear_damping", adj.d_linear_damping, fd_lin);

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.angular_damping += eps;
            cm.angular_damping -= eps;
            let fd_ang = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close("angular_damping", adj.d_angular_damping, fd_ang);
        }
    }

    #[test]
    fn wave7_adjoint_multi_body_distance_and_solver_converges() {
        let mut b0 = RigidBody::dynamic_sphere([0.0, -3.0, 0.0], [0.0; 3], 0.25, 1.0);
        b0.linear_damping = 0.25;
        b0.angular_damping = 0.15;
        let b1 = RigidBody::dynamic_sphere([1.2, -3.0, 0.0], [0.0; 3], 0.25, 1.0);
        let floor = RigidBody::static_plane([0.0, -1.0, 0.0], 0.0);
        let spec = WorldSpec {
            gravity: [0.0, 9.81, 0.0],
            substeps: 2,
            step_flicks: Time::from_seconds(1.0 / 24.0).unwrap().flicks(),
            bodies: vec![b0, b1, floor],
            constraints: vec![Constraint::Distance {
                a: 0,
                b: 1,
                rest_length: 1.2,
                compliance: 0.01,
            }],
            particles: None,
        };
        let goal = AdjointGoal {
            body: 0,
            arrive_at: Time::from_seconds(0.5).unwrap(),
            target_pos: [2.2, -2.0, -1.1],
            target_rot: Quat::exp([0.6, -0.8, 0.4]),
            target_vel: [0.0; 3],
            w_pos: 1.0,
            w_rot: 2.0,
            w_vel: 0.0,
        };
        let ctrl = AdjointControl::from_world(&spec, 0).unwrap();
        let adj = adjoint_gradients(&spec, &ctrl, &goal).unwrap();
        let eps = 1e-6;
        for k in 0..3 {
            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.v0[k] += eps;
            cm.v0[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("dist_v0[{k}]"), adj.d_v0[k], fd);
        }

        // Solve simultaneous 6-DOF position + rotation goal via unified differentiable gradients.
        let sol = solve_adjoint_control(&spec, &goal, false, false, 60, 1e-6).unwrap();
        assert!(
            sol.loss < 1e-4,
            "adjoint 6-DOF controller did not converge: loss={:.3e}",
            sol.loss
        );
    }

    #[test]
    fn adjoint_gradients_match_fd_on_spinning_non_isotropic_box_with_spawn_flicks_and_floor_contact(
    ) {
        let step_flicks = Time::from_seconds(1.0 / 60.0).unwrap().flicks();
        let spawn_flicks = step_flicks * 6; // dormant for first 0.1s

        let mut bx =
            RigidBody::dynamic_box([0.0, -1.15, 0.0], [0.8, 0.5, -0.4], [0.2, 0.5, 0.9], 2.4);
        bx.pose.rot = Quat::exp([0.35, -0.5, 0.25]);
        bx.twist.omega = [4.0, -3.0, 2.5];
        bx.restitution = 0.55;
        bx.friction = 0.45;
        bx.linear_damping = 0.2;
        bx.angular_damping = 0.15;
        bx.spawn_flicks = spawn_flicks;

        let mut floor = RigidBody::static_plane([0.0, -1.0, 0.0], 0.0);
        floor.restitution = 0.5;
        floor.friction = 0.4;

        let spec = WorldSpec {
            gravity: [0.3, 9.81, -0.2],
            substeps: 4,
            step_flicks,
            bodies: vec![bx, floor],
            constraints: Vec::new(),
            particles: None,
        };
        let ctrl = AdjointControl::from_world(&spec, 0).unwrap();
        let goal = AdjointGoal {
            body: 0,
            arrive_at: Time::from_flicks(step_flicks * 30), // 0.5s: spans dormancy + gyro flight + floor bounce + friction
            target_pos: [0.4, -0.6, -0.3],
            target_rot: Quat::exp([-0.2, 0.8, -0.4]),
            target_vel: [0.2, -1.5, 0.1],
            w_pos: 1.2,
            w_rot: 2.0,
            w_vel: 0.5,
        };

        // Confirm the box genuinely remained dormant before `spawn_flicks` and genuinely collided
        // with the floor during the trajectory (so the test exercises all unified dynamics).
        let mut check_state = spec.initial_state();
        let mut hit_floor = false;
        let mut prev_vy = check_state.bodies[0].twist.v[1];
        for tick in 0..30 {
            step_world(&spec, &mut check_state);
            if tick < 6 {
                assert!(
                    (check_state.bodies[0].pose.trans[1] - (-1.15)).abs() < 1e-12,
                    "box moved before spawn_flicks at tick {tick}"
                );
            }
            let vy = check_state.bodies[0].twist.v[1];
            if tick >= 6 && prev_vy > 0.5 && vy < prev_vy - 0.5 {
                hit_floor = true;
            }
            prev_vy = vy;
        }
        assert!(
            hit_floor,
            "spinning box must impact floor during rollout to exercise contact+friction gradients"
        );

        let adj = adjoint_gradients(&spec, &ctrl, &goal).expect("adjoint");
        let ref_loss = eval_loss_via_step_world(&spec, &ctrl, &goal);
        assert!(
            (adj.loss - ref_loss).abs() < 1e-12,
            "forward rollout loss must match step_world identically: adj={} ref={}",
            adj.loss,
            ref_loss
        );

        let eps = 1e-6;
        for k in 0..3 {
            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.v0[k] += eps;
            cm.v0[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("box_v0[{k}]"), adj.d_v0[k], fd);

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.omega0[k] += eps;
            cm.omega0[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("box_omega0[{k}]"), adj.d_omega0[k], fd);

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.gravity[k] += eps;
            cm.gravity[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("box_gravity[{k}]"), adj.d_gravity[k], fd);
        }

        let mut cp = ctrl;
        let mut cm = ctrl;
        cp.linear_damping += eps;
        cm.linear_damping -= eps;
        let fd_lin = (eval_loss_via_step_world(&spec, &cp, &goal)
            - eval_loss_via_step_world(&spec, &cm, &goal))
            / (2.0 * eps);
        assert_grad_close("box_linear_damping", adj.d_linear_damping, fd_lin);

        let mut cp = ctrl;
        let mut cm = ctrl;
        cp.angular_damping += eps;
        cm.angular_damping -= eps;
        let fd_ang = (eval_loss_via_step_world(&spec, &cp, &goal)
            - eval_loss_via_step_world(&spec, &cm, &goal))
            / (2.0 * eps);
        assert_grad_close("box_angular_damping", adj.d_angular_damping, fd_ang);
    }

    #[test]
    fn adjoint_gradients_match_fd_on_sphere_triangle_mesh_bounce() {
        // Sloped V-trough mesh: sphere drops onto sloped wall, bounces with friction.
        let tris = vec![
            [[-2.0, -0.6, -2.0], [0.0, 0.4, -2.0], [0.0, 0.4, 2.0]],
            [[-2.0, -0.6, -2.0], [0.0, 0.4, 2.0], [-2.0, -0.6, 2.0]],
            [[0.0, 0.4, -2.0], [2.0, -0.6, -2.0], [2.0, -0.6, 2.0]],
            [[0.0, 0.4, -2.0], [2.0, -0.6, 2.0], [0.0, 0.4, 2.0]],
        ];
        let ramp = RigidBody::static_mesh(tris, 0.6, 0.35);
        let mut ball = RigidBody::dynamic_sphere([-0.7, -0.6, 0.1], [0.4, 0.2, -0.1], 0.15, 1.2);
        ball.restitution = 0.6;
        ball.friction = 0.35;
        ball.linear_damping = 0.1;
        ball.angular_damping = 0.1;
        ball.twist.omega = [1.0, -0.5, 2.0];

        let step_flicks = Time::from_seconds(1.0 / 60.0).unwrap().flicks();
        let spec = WorldSpec {
            gravity: [0.0, 9.81, 0.0],
            substeps: 4,
            step_flicks,
            bodies: vec![ball, ramp],
            constraints: Vec::new(),
            particles: None,
        };
        let ctrl = AdjointControl::from_world(&spec, 0).unwrap();
        let goal = AdjointGoal {
            body: 0,
            arrive_at: Time::from_flicks(step_flicks * 24),
            target_pos: [0.2, 0.0, 0.0],
            target_rot: Quat::exp([0.3, -0.2, 0.5]),
            target_vel: [0.5, -0.5, 0.0],
            w_pos: 1.0,
            w_rot: 1.5,
            w_vel: 0.4,
        };
        let adj = adjoint_gradients(&spec, &ctrl, &goal).expect("adjoint");
        let ref_loss = eval_loss_via_step_world(&spec, &ctrl, &goal);
        assert!((adj.loss - ref_loss).abs() < 1e-12);

        let eps = 1e-6;
        for k in 0..3 {
            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.v0[k] += eps;
            cm.v0[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("mesh_v0[{k}]"), adj.d_v0[k], fd);

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.omega0[k] += eps;
            cm.omega0[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("mesh_omega0[{k}]"), adj.d_omega0[k], fd);

            let mut cp = ctrl;
            let mut cm = ctrl;
            cp.gravity[k] += eps;
            cm.gravity[k] -= eps;
            let fd = (eval_loss_via_step_world(&spec, &cp, &goal)
                - eval_loss_via_step_world(&spec, &cm, &goal))
                / (2.0 * eps);
            assert_grad_close(&format!("mesh_gravity[{k}]"), adj.d_gravity[k], fd);
        }
    }
}
