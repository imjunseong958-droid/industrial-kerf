//! Inverse Director Solver: solves agent-declared spatiotemporal goals over the real XPBD
//! simulator and plans smooth $SE(3)$ camera trajectories tracking simulated entities.

use crate::cache::WorldTimeline;
use crate::solver::step_world;
use crate::world::{Collider, Constraint, WorldSpec};
use kerf_geom::lie::{Quat, Se3};
use kerf_model::Time;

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

// ------------------------------------------------------------------ Reverse-Mode Adjoint AD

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

/// Terminal 6-DOF pose + velocity arrival objective for reverse-mode adjoint sensitivity:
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

/// Exact reverse-mode adjoint gradient `∂L / ∂θ` across all `M = 11` control variables computed in
/// `O(1)` backward sweep (independent of `M`).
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

#[inline]
fn v_add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn v_sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn v_scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn v_dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn q_arr(q: Quat) -> [f64; 4] {
    [q.w, q.x, q.y, q.z]
}

#[inline]
fn q_from(a: [f64; 4]) -> Quat {
    Quat::new(a[0], a[1], a[2], a[3])
}

#[inline]
fn q_dot(a: [f64; 4], b: [f64; 4]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

/// Hamilton product `a * b` in `[w, x, y, z]` order.
#[inline]
fn q_mul_raw(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

/// Exact VJP of Hamilton product `u = a * b`: returns `(g_a, g_b)` from `g_u`.
#[inline]
fn q_mul_vjp(a: [f64; 4], b: [f64; 4], g_u: [f64; 4]) -> ([f64; 4], [f64; 4]) {
    let g_a = [
        g_u[0] * b[0] + g_u[1] * b[1] + g_u[2] * b[2] + g_u[3] * b[3],
        -g_u[0] * b[1] + g_u[1] * b[0] - g_u[2] * b[3] + g_u[3] * b[2],
        -g_u[0] * b[2] + g_u[1] * b[3] + g_u[2] * b[0] - g_u[3] * b[1],
        -g_u[0] * b[3] - g_u[1] * b[2] + g_u[2] * b[1] + g_u[3] * b[0],
    ];
    let g_b = [
        g_u[0] * a[0] + g_u[1] * a[1] + g_u[2] * a[2] + g_u[3] * a[3],
        -g_u[0] * a[1] + g_u[1] * a[0] + g_u[2] * a[3] - g_u[3] * a[2],
        -g_u[0] * a[2] - g_u[1] * a[3] + g_u[2] * a[0] + g_u[3] * a[1],
        -g_u[0] * a[3] + g_u[1] * a[2] - g_u[2] * a[1] + g_u[3] * a[0],
    ];
    (g_a, g_b)
}

/// Exact VJP of unit normalization `y = u / ||u||`.
#[inline]
fn q_norm_vjp(u: [f64; 4], g_y: [f64; 4]) -> [f64; 4] {
    let len = q_dot(u, u).sqrt();
    if len <= 1e-15 {
        return [0.0; 4];
    }
    let inv = 1.0 / len;
    let y = [u[0] * inv, u[1] * inv, u[2] * inv, u[3] * inv];
    let proj = q_dot(g_y, y);
    [
        (g_y[0] - proj * y[0]) * inv,
        (g_y[1] - proj * y[1]) * inv,
        (g_y[2] - proj * y[2]) * inv,
        (g_y[3] - proj * y[3]) * inv,
    ]
}

/// Exact VJP of `q = Quat::exp(theta)` (matching `kerf_geom::lie::Quat::exp`).
fn q_exp_vjp(theta: [f64; 3], g_q: [f64; 4]) -> [f64; 3] {
    let t2 = v_dot(theta, theta);
    let (c, s_half, dc_dt2, ds_dt2) = if t2 < 1e-10 {
        (
            1.0 - t2 / 8.0 + t2 * t2 / 384.0,
            0.5 - t2 / 48.0 + t2 * t2 / 3840.0,
            -1.0 / 8.0 + t2 / 192.0,
            -1.0 / 48.0 + t2 / 1920.0,
        )
    } else {
        let th = t2.sqrt();
        let half = 0.5 * th;
        let (sn, cs) = half.sin_cos();
        let s_h = sn / th;
        (
            cs,
            s_h,
            -0.25 * sn / th,
            (0.5 * cs * th - sn) / (2.0 * t2 * th),
        )
    };
    let u = [c, theta[0] * s_half, theta[1] * s_half, theta[2] * s_half];
    let g_u = q_norm_vjp(u, g_q);
    let g_t2 =
        g_u[0] * dc_dt2 + (g_u[1] * theta[0] + g_u[2] * theta[1] + g_u[3] * theta[2]) * ds_dt2;
    [
        g_u[1] * s_half + 2.0 * theta[0] * g_t2,
        g_u[2] * s_half + 2.0 * theta[1] * g_t2,
        g_u[3] * s_half + 2.0 * theta[2] * g_t2,
    ]
}

/// Exact VJP of `omega = Quat::log(q)` (matching `kerf_geom::lie::Quat::log`).
fn q_log_vjp(q_in: [f64; 4], g_out: [f64; 3]) -> [f64; 4] {
    let len = q_dot(q_in, q_in).sqrt().max(1e-15);
    let q = [q_in[0] / len, q_in[1] / len, q_in[2] / len, q_in[3] / len];
    let sign = if q[0] < 0.0 { -1.0 } else { 1.0 };
    let w = q[0] * sign;
    let v = [q[1] * sign, q[2] * sign, q[3] * sign];
    let vn2 = v_dot(v, v);
    let vn = vn2.sqrt();
    let (g_w, g_v) = if vn < 1e-10 {
        let inv_w = 1.0 / w.max(1e-15);
        let r2 = vn2 * inv_w * inv_w;
        let factor = 2.0 * inv_w * (1.0 - r2 / 3.0);
        let gv_dot_v = v_dot(g_out, v);
        let df_dw = -2.0 * inv_w * inv_w + 2.0 * vn2 * inv_w.powi(4);
        let df_dvn2 = -(2.0 / 3.0) * inv_w.powi(3);
        let gw = gv_dot_v * df_dw;
        let gv = v_add(v_scale(g_out, factor), v_scale(v, 2.0 * gv_dot_v * df_dvn2));
        (gw, gv)
    } else {
        let theta = 2.0 * vn.atan2(w);
        let factor = theta / vn;
        let gv_dot_v = v_dot(g_out, v);
        let denom = w * w + vn2;
        let dtheta_dw = -2.0 * vn / denom;
        let dtheta_dvn = 2.0 * w / denom;
        let gw = gv_dot_v * (dtheta_dw / vn);
        let df_dvn = (dtheta_dvn * vn - theta) / vn2;
        let gv = v_add(v_scale(g_out, factor), v_scale(v, gv_dot_v * df_dvn / vn));
        (gw, gv)
    };
    let g_q = [g_w * sign, g_v[0] * sign, g_v[1] * sign, g_v[2] * sign];
    q_norm_vjp(q_in, g_q)
}

#[derive(Clone)]
enum ProjEvent {
    Distance {
        ci: usize,
        a: usize,
        b: usize,
        compliance: f64,
        dlambda: f64,
        delta_before: [f64; 3],
    },
    Pin {
        ci: usize,
        body: usize,
        compliance: f64,
        dlambda: f64,
        delta_before: [f64; 3],
    },
    PlaneContact {
        body: usize,
        normal: [f64; 3],
    },
}

#[derive(Clone)]
struct BounceEvent {
    body: usize,
    normal: [f64; 3],
    restitution: f64,
    active_bounce: bool,
}

#[derive(Clone)]
struct SubstepTape {
    prev_q: Vec<[f64; 4]>,
    pred_v: Vec<[f64; 3]>,
    pred_w: Vec<[f64; 3]>,
    pred_dq: Vec<[f64; 4]>,
    pred_q_raw: Vec<[f64; 4]>,
    proj_q: Vec<[f64; 4]>,
    events: Vec<ProjEvent>,
    bounces: Vec<BounceEvent>,
}

/// Evaluate exact terminal loss and reverse-mode adjoint gradient `∂L / ∂θ` across all `M = 11`
/// continuous control variables in a single forward + single backward sweep (`O(1)` in `M`).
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
    let mut state = local_spec.initial_state();
    let step_flicks = local_spec.step_flicks.max(1);
    let target_step = (goal.arrive_at.flicks().max(0) / step_flicks) as u64;
    let substeps = local_spec.substeps.max(1);
    let h = local_spec.dt_seconds() / f64::from(substeps);
    let inv_h = 1.0 / h;
    let inv_h2 = inv_h * inv_h;
    let nb = state.bodies.len();
    let total_subs = target_step as usize * substeps as usize;
    let mut tape: Vec<SubstepTape> = Vec::with_capacity(total_subs);

    // 1. Forward trajectory pass recording substep tape (identical physics to `step_world`).
    for _ in 0..total_subs {
        let prev_p: Vec<[f64; 3]> = state.bodies.iter().map(|b| b.pose.trans).collect();
        let prev_q: Vec<[f64; 4]> = state.bodies.iter().map(|b| q_arr(b.pose.rot)).collect();
        let prev_v: Vec<[f64; 3]> = state.bodies.iter().map(|b| b.twist.v).collect();
        let prev_w: Vec<[f64; 3]> = state.bodies.iter().map(|b| b.twist.omega).collect();

        let mut pred_v = prev_v.clone();
        let mut pred_w = prev_w.clone();
        let mut pred_dq = vec![[1.0, 0.0, 0.0, 0.0]; nb];
        let mut pred_q_raw = prev_q.clone();

        for (idx, body) in state.bodies.iter_mut().enumerate() {
            if !body.is_dynamic() {
                continue;
            }
            let lin_damp = (-body.linear_damping.max(0.0) * h).exp();
            let ang_damp = (-body.angular_damping.max(0.0) * h).exp();
            body.twist.v = v_scale(
                v_add(body.twist.v, v_scale(local_spec.gravity, h)),
                lin_damp,
            );
            body.twist.omega = v_scale(body.twist.omega, ang_damp);
            body.pose.trans = v_add(body.pose.trans, v_scale(body.twist.v, h));
            let dq = Quat::exp(v_scale(body.twist.omega, h));
            let q_raw = q_mul_raw(q_arr(dq), prev_q[idx]);
            body.pose.rot = q_from(q_raw).normalized();
            pred_v[idx] = body.twist.v;
            pred_w[idx] = body.twist.omega;
            pred_dq[idx] = q_arr(dq);
            pred_q_raw[idx] = q_raw;
        }

        // XPBD constraint + static sphere-plane contact projections (2 passes matching `step_world`).
        let mut constraint_lambdas = vec![0.0f64; local_spec.constraints.len()];
        let mut events = Vec::new();
        let mut first_plane_contacts: Vec<(usize, [f64; 3], f64)> = Vec::new();
        for pass in 0..2 {
            for (ci, constraint) in local_spec.constraints.iter().enumerate() {
                match *constraint {
                    Constraint::Distance {
                        a,
                        b,
                        rest_length,
                        compliance,
                    } => {
                        if a >= nb || b >= nb || a == b {
                            continue;
                        }
                        let wa = state.bodies[a].inv_mass;
                        let wb = state.bodies[b].inv_mass;
                        let w_sum = wa + wb;
                        if w_sum <= 0.0 {
                            continue;
                        }
                        let delta = v_sub(state.bodies[b].pose.trans, state.bodies[a].pose.trans);
                        let dist = v_dot(delta, delta).sqrt();
                        if dist <= 1e-12 {
                            continue;
                        }
                        let c = dist - rest_length;
                        let alpha_tilde = compliance.max(0.0) * inv_h2;
                        let dlambda =
                            (-c - alpha_tilde * constraint_lambdas[ci]) / (w_sum + alpha_tilde);
                        constraint_lambdas[ci] += dlambda;
                        events.push(ProjEvent::Distance {
                            ci,
                            a,
                            b,
                            compliance,
                            dlambda,
                            delta_before: delta,
                        });
                        let corr = v_scale(delta, dlambda / dist);
                        state.bodies[a].pose.trans =
                            v_sub(state.bodies[a].pose.trans, v_scale(corr, wa));
                        state.bodies[b].pose.trans =
                            v_add(state.bodies[b].pose.trans, v_scale(corr, wb));
                    }
                    Constraint::Pin {
                        body,
                        anchor,
                        distance,
                        bilateral,
                        compliance,
                    } => {
                        if body >= nb {
                            continue;
                        }
                        let w = state.bodies[body].inv_mass;
                        if w <= 0.0 {
                            continue;
                        }
                        let delta = v_sub(state.bodies[body].pose.trans, anchor);
                        let dist = v_dot(delta, delta).sqrt();
                        if (!bilateral && dist <= distance) || dist <= 1e-12 {
                            continue;
                        }
                        let c = dist - distance;
                        let alpha_tilde = compliance.max(0.0) * inv_h2;
                        let dlambda =
                            (-c - alpha_tilde * constraint_lambdas[ci]) / (w + alpha_tilde);
                        constraint_lambdas[ci] += dlambda;
                        events.push(ProjEvent::Pin {
                            ci,
                            body,
                            compliance,
                            dlambda,
                            delta_before: delta,
                        });
                        let corr = v_scale(delta, dlambda * w / dist);
                        state.bodies[body].pose.trans = v_add(state.bodies[body].pose.trans, corr);
                    }
                }
            }
            // Static sphere-plane contacts (exact match to `step_world` single-body bounce).
            for i in 0..nb {
                if !state.bodies[i].is_dynamic() {
                    continue;
                }
                let Collider::Sphere { radius } = state.bodies[i].collider else {
                    continue;
                };
                for j in 0..nb {
                    if i == j || state.bodies[j].is_dynamic() {
                        continue;
                    }
                    let Collider::Plane { normal, offset } = state.bodies[j].collider else {
                        continue;
                    };
                    let dist = v_dot(state.bodies[i].pose.trans, normal) - offset;
                    if dist < radius {
                        let pen = radius - dist;
                        state.bodies[i].pose.trans =
                            v_add(state.bodies[i].pose.trans, v_scale(normal, pen));
                        events.push(ProjEvent::PlaneContact { body: i, normal });
                        if pass == 0 {
                            let e = state.bodies[i]
                                .restitution
                                .max(state.bodies[j].restitution)
                                .clamp(0.0, 1.0);
                            first_plane_contacts.push((i, normal, e));
                        }
                    }
                }
            }
        }

        let proj_q: Vec<[f64; 4]> = state.bodies.iter().map(|b| q_arr(b.pose.rot)).collect();
        for (idx, body) in state.bodies.iter_mut().enumerate() {
            if !body.is_dynamic() {
                continue;
            }
            body.twist.v = v_scale(v_sub(body.pose.trans, prev_p[idx]), inv_h);
            let dq = body.pose.rot * q_from(prev_q[idx]).inverse();
            body.twist.omega = v_scale(dq.log(), inv_h);
        }

        let mut bounces = Vec::new();
        for &(i, normal, e) in &first_plane_contacts {
            let vn_pre = v_dot(prev_v[i], normal);
            let vn = v_dot(state.bodies[i].twist.v, normal);
            let active_bounce = vn_pre < -0.15;
            let target_vn = if active_bounce { -e * vn_pre } else { 0.0 };
            let dv_n = target_vn - vn;
            if dv_n > 0.0 {
                state.bodies[i].twist.v = v_add(state.bodies[i].twist.v, v_scale(normal, dv_n));
                bounces.push(BounceEvent {
                    body: i,
                    normal,
                    restitution: e,
                    active_bounce,
                });
            }
        }

        tape.push(SubstepTape {
            prev_q,
            pred_v,
            pred_w,
            pred_dq,
            pred_q_raw,
            proj_q,
            events,
            bounces,
        });
    }

    // 2. Terminal objective & seed adjoint `λ_N = ∂L / ∂x_N`.
    let fb = &state.bodies[goal.body];
    let final_pos = fb.pose.trans;
    let final_rot = fb.pose.rot;
    let final_vel = fb.twist.v;
    let dp = v_sub(final_pos, goal.target_pos);
    let dv = v_sub(final_vel, goal.target_vel);
    let q_f = q_arr(final_rot);
    let q_t = q_arr(goal.target_rot.normalized());
    let qd = q_dot(q_f, q_t);
    let loss = 0.5 * goal.w_pos * v_dot(dp, dp)
        + 0.5 * goal.w_rot * (1.0 - qd * qd)
        + 0.5 * goal.w_vel * v_dot(dv, dv);

    let mut lam_p = vec![[0.0; 3]; nb];
    let mut lam_q = vec![[0.0; 4]; nb];
    let mut lam_v = vec![[0.0; 3]; nb];
    let mut lam_w = vec![[0.0; 3]; nb];
    lam_p[goal.body] = v_scale(dp, goal.w_pos);
    let rot_scale = -goal.w_rot * qd;
    lam_q[goal.body] = [
        rot_scale * q_t[0],
        rot_scale * q_t[1],
        rot_scale * q_t[2],
        rot_scale * q_t[3],
    ];
    lam_v[goal.body] = v_scale(dv, goal.w_vel);

    let mut d_gravity = [0.0; 3];
    let mut d_lin_damp = 0.0;
    let mut d_ang_damp = 0.0;

    // 3. Single reverse-mode adjoint sweep `k = N-1 ..= 0`.
    for step in tape.iter().rev() {
        let mut lam_prev_p = vec![[0.0; 3]; nb];
        let mut lam_prev_q = vec![[0.0; 4]; nb];
        let mut lam_prev_v = vec![[0.0; 3]; nb];
        let mut lam_prev_w = vec![[0.0; 3]; nb];

        // Reverse Step 5: normal bounce impulses.
        for b in step.bounces.iter().rev() {
            let g_vn = v_dot(lam_v[b.body], b.normal);
            lam_v[b.body] = v_sub(lam_v[b.body], v_scale(b.normal, g_vn));
            if b.active_bounce {
                lam_prev_v[b.body] =
                    v_add(lam_prev_v[b.body], v_scale(b.normal, -b.restitution * g_vn));
            }
        }

        // Reverse Step 4: XPBD velocity recovery `v = (p - prev_p)/h`, `w = log(q * prev_q^{-1})/h`.
        for i in 0..nb {
            if !local_spec.bodies[i].is_dynamic() {
                continue;
            }
            let gv = v_scale(lam_v[i], inv_h);
            lam_p[i] = v_add(lam_p[i], gv);
            lam_prev_p[i] = v_sub(lam_prev_p[i], gv);

            let gw = v_scale(lam_w[i], inv_h);
            let q_inv = q_arr(q_from(step.prev_q[i]).inverse());
            let dq_rec = q_mul_raw(step.proj_q[i], q_inv);
            let g_dq = q_log_vjp(dq_rec, gw);
            let (g_q_proj, g_q_inv) = q_mul_vjp(step.proj_q[i], q_inv, g_dq);
            for c in 0..4 {
                lam_q[i][c] += g_q_proj[c];
            }
            // `q_inv = conjugate(normalized(prev_q))`
            let g_q_conj = [g_q_inv[0], -g_q_inv[1], -g_q_inv[2], -g_q_inv[3]];
            let g_prev_qi = q_norm_vjp(step.prev_q[i], g_q_conj);
            for c in 0..4 {
                lam_prev_q[i][c] += g_prev_qi[c];
            }
        }

        // Reverse Steps 2 & 3: XPBD constraints & contact projections in exact reverse order.
        let mut lam_c = vec![0.0f64; local_spec.constraints.len()];
        for ev in step.events.iter().rev() {
            match *ev {
                ProjEvent::PlaneContact { body, normal } => {
                    let gn = v_dot(lam_p[body], normal);
                    lam_p[body] = v_sub(lam_p[body], v_scale(normal, gn));
                }
                ProjEvent::Pin {
                    ci,
                    body,
                    compliance,
                    dlambda,
                    delta_before,
                } => {
                    let w = local_spec.bodies[body].inv_mass;
                    let s = compliance.max(0.0) * inv_h2;
                    let k = 1.0 / (w + s);
                    let dist2 = v_dot(delta_before, delta_before);
                    let dist = dist2.sqrt();
                    let u = v_scale(lam_p[body], w);
                    let phi = dlambda / dist;
                    let g_phi = v_dot(u, delta_before);
                    let g_dlambda = lam_c[ci] + g_phi / dist;
                    let g_r = -g_phi * dlambda / dist2 - k * g_dlambda;
                    let g_delta = v_add(v_scale(u, phi), v_scale(delta_before, g_r / dist));
                    lam_p[body] = v_add(lam_p[body], g_delta);
                    lam_c[ci] -= k * s * g_dlambda;
                }
                ProjEvent::Distance {
                    ci,
                    a,
                    b,
                    compliance,
                    dlambda,
                    delta_before,
                } => {
                    let wa = local_spec.bodies[a].inv_mass;
                    let wb = local_spec.bodies[b].inv_mass;
                    let s = compliance.max(0.0) * inv_h2;
                    let k = 1.0 / (wa + wb + s);
                    let dist2 = v_dot(delta_before, delta_before);
                    let dist = dist2.sqrt();
                    let u = v_sub(v_scale(lam_p[b], wb), v_scale(lam_p[a], wa));
                    let phi = dlambda / dist;
                    let g_phi = v_dot(u, delta_before);
                    let g_dlambda = lam_c[ci] + g_phi / dist;
                    let g_r = -g_phi * dlambda / dist2 - k * g_dlambda;
                    let g_delta = v_add(v_scale(u, phi), v_scale(delta_before, g_r / dist));
                    lam_p[a] = v_sub(lam_p[a], g_delta);
                    lam_p[b] = v_add(lam_p[b], g_delta);
                    lam_c[ci] -= k * s * g_dlambda;
                }
            }
        }

        // Reverse Step 1: semi-implicit symplectic prediction on SE(3).
        for i in 0..nb {
            let body = &local_spec.bodies[i];
            if !body.is_dynamic() {
                continue;
            }
            let lin_damp = (-body.linear_damping.max(0.0) * h).exp();
            let ang_damp = (-body.angular_damping.max(0.0) * h).exp();

            // `q_pred = normalize(pred_dq * prev_q)`
            let g_q_raw = q_norm_vjp(step.pred_q_raw[i], lam_q[i]);
            let (g_dq, g_prev_q_mul) = q_mul_vjp(step.pred_dq[i], step.prev_q[i], g_q_raw);
            for c in 0..4 {
                lam_prev_q[i][c] += g_prev_q_mul[c];
            }
            let g_theta = q_exp_vjp(v_scale(step.pred_w[i], h), g_dq);
            let g_pred_w = v_scale(g_theta, h);

            // `p_pred = prev_p + pred_v * h`
            lam_prev_p[i] = v_add(lam_prev_p[i], lam_p[i]);
            let g_pred_v = v_scale(lam_p[i], h);

            // `pred_w = prev_w * ang_damp`
            lam_prev_w[i] = v_add(lam_prev_w[i], v_scale(g_pred_w, ang_damp));
            if i == goal.body && body.angular_damping >= 0.0 {
                d_ang_damp -= h * v_dot(step.pred_w[i], g_pred_w);
            }

            // `pred_v = (prev_v + gravity * h) * lin_damp`
            lam_prev_v[i] = v_add(lam_prev_v[i], v_scale(g_pred_v, lin_damp));
            d_gravity = v_add(d_gravity, v_scale(g_pred_v, h * lin_damp));
            if i == goal.body && body.linear_damping >= 0.0 {
                d_lin_damp -= h * v_dot(step.pred_v[i], g_pred_v);
            }
        }

        lam_p = lam_prev_p;
        lam_q = lam_prev_q;
        lam_v = lam_prev_v;
        lam_w = lam_prev_w;
    }

    Some(AdjointGradients {
        loss,
        final_pos,
        final_rot,
        final_vel,
        d_v0: lam_v[goal.body],
        d_omega0: lam_w[goal.body],
        d_gravity,
        d_linear_damping: d_lin_damp,
        d_angular_damping: d_ang_damp,
    })
}

/// Optimize multi-variable XPBD controls (`v0` + `omega0`, optionally with gravity/drag) using
/// Barzilai–Borwein / backtracking gradient descent driven by `O(1)` reverse-mode [`adjoint_gradients`].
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

        // Solve simultaneous 6-DOF position + rotation goal via O(1) reverse-mode adjoint optimizer.
        let sol = solve_adjoint_control(&spec, &goal, false, false, 60, 1e-6).unwrap();
        assert!(
            sol.loss < 1e-4,
            "adjoint 6-DOF controller did not converge: loss={:.3e}",
            sol.loss
        );
    }
}
