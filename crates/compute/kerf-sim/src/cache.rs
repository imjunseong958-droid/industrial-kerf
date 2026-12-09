//! Temporal checkpoint caches ([`WorldTimeline`], [`SurfaceTimeline`]) enabling bit-identical
//! random-access scrubbing and causal edit invalidation over stateful physics simulations.

use crate::solver::{interpolate_state, step_world};
use crate::surface::{solve_surface_step_pcg, SurfaceMeshSpec, SurfaceState};
use crate::world::{WorldSpec, WorldState};
use kerf_model::Time;
use kerf_oracle::{OracleError, OracleResult};
use std::collections::{BTreeMap, VecDeque};

/// Deterministic random-access timeline over a [`WorldSpec`] backed by periodic state checkpoints.
///
/// Seeking to any [`Time`] finds the nearest cached checkpoint at or before the quantized tick,
/// replays deterministically from there, and performs exact $SE(3)$ geodesic interpolation when
/// `time` lies strictly between ticks.
pub struct WorldTimeline {
    spec: WorldSpec,
    checkpoint_stride: u64,
    max_checkpoints: usize,
    checkpoints: BTreeMap<u64, WorldState>,
    order: VecDeque<u64>,
    replay_steps: u64,
}

impl WorldTimeline {
    /// Create a timeline with the given checkpoint stride (in ticks) and maximum retained
    /// checkpoints (step 0 is always retained).
    pub fn new(spec: WorldSpec, checkpoint_stride: u64, max_checkpoints: usize) -> Self {
        let mut checkpoints = BTreeMap::new();
        checkpoints.insert(0, spec.initial_state());
        Self {
            spec,
            checkpoint_stride: checkpoint_stride.max(1),
            max_checkpoints: max_checkpoints.max(2),
            checkpoints,
            order: VecDeque::new(),
            replay_steps: 0,
        }
    }

    pub fn spec(&self) -> &WorldSpec {
        &self.spec
    }

    pub fn cached_checkpoints(&self) -> usize {
        self.checkpoints.len()
    }

    /// Total fixed simulation ticks stepped so far (for diagnostics and cache-hit assertions).
    pub fn replay_steps(&self) -> u64 {
        self.replay_steps
    }

    /// Discard all checkpoints causally affected by an edit at `edit_time`, keeping everything
    /// strictly before `edit_time` intact.
    pub fn invalidate_from(&mut self, edit_time: Time) {
        let step_flicks = self.spec.step_flicks.max(1);
        let from_step = (edit_time.flicks().max(0) / step_flicks) as u64;
        if from_step == 0 {
            self.checkpoints.clear();
            self.order.clear();
            self.checkpoints.insert(0, self.spec.initial_state());
            return;
        }
        let stale: Vec<u64> = self
            .checkpoints
            .range(from_step..)
            .map(|(step, _)| *step)
            .collect();
        for step in stale {
            self.checkpoints.remove(&step);
        }
        self.order.retain(|&step| step < from_step);
    }

    /// Replace the world specification starting at `edit_time` and causally invalidate future
    /// checkpoints.
    pub fn update_spec(&mut self, spec: WorldSpec, edit_time: Time) {
        self.spec = spec;
        self.invalidate_from(edit_time);
    }

    /// Deterministic world state at exact tick `target_step`.
    pub fn state_at_step(&mut self, target_step: u64) -> WorldState {
        if let Some(hit) = self.checkpoints.get(&target_step) {
            return hit.clone();
        }
        let mut state = self
            .checkpoints
            .range(..=target_step)
            .next_back()
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| self.spec.initial_state());

        while state.step < target_step {
            step_world(&self.spec, &mut state);
            self.replay_steps += 1;
            if state.step.is_multiple_of(self.checkpoint_stride) {
                self.insert_checkpoint(state.step, state.clone());
            }
        }
        state
    }

    /// Deterministic world state at any [`Time`], quantized to `spec.step_flicks` with geodesic
    /// $SE(3)$ interpolation for sub-tick times.
    pub fn state_at(&mut self, time: Time) -> WorldState {
        let flicks = time.flicks();
        if flicks <= 0 {
            return self.state_at_step(0);
        }
        let step_flicks = self.spec.step_flicks.max(1);
        let step_lo = (flicks / step_flicks) as u64;
        let rem = flicks % step_flicks;
        let lo = self.state_at_step(step_lo);
        if rem == 0 {
            return lo;
        }
        let hi = if let Some(hit) = self.checkpoints.get(&(step_lo + 1)) {
            hit.clone()
        } else {
            let mut next = lo.clone();
            step_world(&self.spec, &mut next);
            self.replay_steps += 1;
            if next.step.is_multiple_of(self.checkpoint_stride) {
                self.insert_checkpoint(next.step, next.clone());
            }
            next
        };
        let alpha = rem as f64 / step_flicks as f64;
        interpolate_state(&lo, &hi, alpha)
    }

    fn insert_checkpoint(&mut self, step: u64, state: WorldState) {
        if step == 0 || self.checkpoints.contains_key(&step) {
            return;
        }
        self.checkpoints.insert(step, state);
        self.order.push_back(step);
        while self.checkpoints.len() > self.max_checkpoints {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest != 0 {
                self.checkpoints.remove(&oldest);
            }
        }
    }
}

/// Deterministic random-access timeline over a DEC variational [`SurfaceMeshSpec`] backed by
/// periodic state checkpoints and exact [`solve_surface_step_pcg`] integration.
///
/// Seeking to any [`Time`] finds the nearest cached checkpoint at or before the clip-local tick
/// (`time - spawn_flicks`), replays deterministically from there, and linearly interpolates free
/// vertex positions and velocities for sub-tick times while holding pinned/isolated vertices
/// bitwise invariant.
pub struct SurfaceTimeline {
    spec: SurfaceMeshSpec,
    initial_state: SurfaceState,
    spawn_flicks: i64,
    max_iters: usize,
    grad_tol: f64,
    checkpoint_stride: u64,
    max_checkpoints: usize,
    checkpoints: BTreeMap<u64, SurfaceState>,
    order: VecDeque<u64>,
    replay_steps: u64,
}

impl SurfaceTimeline {
    /// Default PCG iteration cap per tick for interactive / compositor cloth stepping.
    pub const DEFAULT_MAX_ITERS: usize = 128;
    /// Default 3D gradient norm convergence tolerance per tick.
    pub const DEFAULT_GRAD_TOL: f64 = 1e-6;

    /// Build a validated deterministic timeline for `spec` starting from `initial_state` at
    /// `spawn_flicks`. Velocities on pinned or isolated (`M_i == 0`) vertices are zeroed.
    pub fn try_new(
        spec: SurfaceMeshSpec,
        mut initial_state: SurfaceState,
        spawn_flicks: i64,
        checkpoint_stride: u64,
        max_checkpoints: usize,
    ) -> OracleResult<Self> {
        spec.validate()?;
        let n = spec.rest_positions().len();
        if initial_state.positions.len() != n || initial_state.velocities.len() != n {
            return Err(OracleError::InvalidInput(format!(
                "surface initial state lengths ({}, {}) != vertex count {n}",
                initial_state.positions.len(),
                initial_state.velocities.len()
            )));
        }
        if !initial_state
            .positions
            .iter()
            .chain(&initial_state.velocities)
            .flatten()
            .all(|v| v.is_finite())
        {
            return Err(OracleError::InvalidInput(
                "surface initial state contains non-finite coordinates or velocities".to_owned(),
            ));
        }
        let mass = spec.operator().mass();
        for i in 0..n {
            if spec.pinned[i] || mass[i] <= 0.0 {
                initial_state.velocities[i] = [0.0; 3];
            }
        }
        initial_state.step = 0;
        initial_state.time = Time::ZERO;

        let mut checkpoints = BTreeMap::new();
        checkpoints.insert(0, initial_state.clone());
        Ok(Self {
            spec,
            initial_state,
            spawn_flicks: spawn_flicks.max(0),
            max_iters: Self::DEFAULT_MAX_ITERS,
            grad_tol: Self::DEFAULT_GRAD_TOL,
            checkpoint_stride: checkpoint_stride.max(1),
            max_checkpoints: max_checkpoints.max(2),
            checkpoints,
            order: VecDeque::new(),
            replay_steps: 0,
        })
    }

    /// Override the per-tick PCG iteration cap and gradient tolerance.
    pub fn with_solver_limits(mut self, max_iters: usize, grad_tol: f64) -> Self {
        self.max_iters = max_iters.max(1);
        if grad_tol.is_finite() && grad_tol >= 0.0 {
            self.grad_tol = grad_tol;
        }
        self
    }

    pub fn spec(&self) -> &SurfaceMeshSpec {
        &self.spec
    }

    pub fn spawn_flicks(&self) -> i64 {
        self.spawn_flicks
    }

    pub fn cached_checkpoints(&self) -> usize {
        self.checkpoints.len()
    }

    /// Total fixed DEC simulation ticks stepped so far.
    pub fn replay_steps(&self) -> u64 {
        self.replay_steps
    }

    /// Discard all checkpoints causally affected by an edit at sequence time `edit_time`.
    pub fn invalidate_from(&mut self, edit_time: Time) {
        let rel = edit_time.flicks().saturating_sub(self.spawn_flicks).max(0);
        let step_flicks = self.spec.step_flicks.max(1);
        let from_step = (rel / step_flicks) as u64;
        if from_step == 0 {
            self.checkpoints.clear();
            self.order.clear();
            self.checkpoints.insert(0, self.initial_state.clone());
            return;
        }
        let stale: Vec<u64> = self
            .checkpoints
            .range(from_step..)
            .map(|(step, _)| *step)
            .collect();
        for step in stale {
            self.checkpoints.remove(&step);
        }
        self.order.retain(|&step| step < from_step);
    }

    /// Deterministic surface state at exact clip-local tick `target_step`.
    pub fn state_at_step(&mut self, target_step: u64) -> SurfaceState {
        if let Some(hit) = self.checkpoints.get(&target_step) {
            return hit.clone();
        }
        let mut state = self
            .checkpoints
            .range(..=target_step)
            .next_back()
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| self.initial_state.clone());

        while state.step < target_step {
            if solve_surface_step_pcg(&self.spec, &mut state, self.max_iters, self.grad_tol)
                .is_err()
            {
                break;
            }
            self.replay_steps += 1;
            if state.step.is_multiple_of(self.checkpoint_stride) {
                self.insert_checkpoint(state.step, state.clone());
            }
        }
        state
    }

    /// Deterministic surface state at sequence time `time`. Returns the rest `initial_state`
    /// unchanged for `time <= spawn_flicks`, and linearly interpolates free vertices between
    /// adjacent ticks when `time` falls strictly between quantized steps.
    pub fn state_at(&mut self, time: Time) -> SurfaceState {
        let rel_flicks = time.flicks().saturating_sub(self.spawn_flicks);
        if rel_flicks <= 0 {
            return self.initial_state.clone();
        }
        let step_flicks = self.spec.step_flicks.max(1);
        let step_lo = (rel_flicks / step_flicks) as u64;
        let rem = rel_flicks % step_flicks;
        let lo = self.state_at_step(step_lo);
        if rem == 0 {
            return lo;
        }
        let hi = if let Some(hit) = self.checkpoints.get(&(step_lo + 1)) {
            hit.clone()
        } else {
            let mut next = lo.clone();
            if solve_surface_step_pcg(&self.spec, &mut next, self.max_iters, self.grad_tol).is_ok()
            {
                self.replay_steps += 1;
                if next.step.is_multiple_of(self.checkpoint_stride) {
                    self.insert_checkpoint(next.step, next.clone());
                }
            }
            next
        };
        let alpha = rem as f64 / step_flicks as f64;
        interpolate_surface_state(&self.spec, &lo, &hi, alpha, Time::from_flicks(rel_flicks))
    }

    fn insert_checkpoint(&mut self, step: u64, state: SurfaceState) {
        if step == 0 || self.checkpoints.contains_key(&step) {
            return;
        }
        self.checkpoints.insert(step, state);
        self.order.push_back(step);
        while self.checkpoints.len() > self.max_checkpoints {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest != 0 {
                self.checkpoints.remove(&oldest);
            }
        }
    }
}

fn interpolate_surface_state(
    spec: &SurfaceMeshSpec,
    lo: &SurfaceState,
    hi: &SurfaceState,
    alpha: f64,
    time: Time,
) -> SurfaceState {
    let a = alpha.clamp(0.0, 1.0);
    let mass = spec.operator().mass();
    let n = lo.positions.len();
    let mut positions = Vec::with_capacity(n);
    let mut velocities = Vec::with_capacity(n);
    for i in 0..n {
        if spec.pinned[i] || mass[i] <= 0.0 {
            positions.push(lo.positions[i]);
            velocities.push([0.0; 3]);
        } else {
            let p0 = lo.positions[i];
            let p1 = hi.positions[i];
            let v0 = lo.velocities[i];
            let v1 = hi.velocities[i];
            positions.push([
                p0[0] + (p1[0] - p0[0]) * a,
                p0[1] + (p1[1] - p0[1]) * a,
                p0[2] + (p1[2] - p0[2]) * a,
            ]);
            velocities.push([
                v0[0] + (v1[0] - v0[0]) * a,
                v0[1] + (v1[1] - v0[1]) * a,
                v0[2] + (v1[2] - v0[2]) * a,
            ]);
        }
    }
    SurfaceState {
        positions,
        velocities,
        step: lo.step,
        time,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::DEFAULT_STEP_FLICKS;

    fn mini_sheet(nx: usize, ny: usize) -> (Vec<[f64; 3]>, Vec<[u32; 3]>) {
        let mut pos = Vec::with_capacity(nx * ny);
        for j in 0..ny {
            for i in 0..nx {
                pos.push([
                    (i as f64 / (nx - 1) as f64 - 0.5) * 0.5,
                    (j as f64 / (ny - 1) as f64 - 0.5) * 0.5,
                    0.0,
                ]);
            }
        }
        let mut tris = Vec::new();
        for j in 0..(ny - 1) {
            for i in 0..(nx - 1) {
                let v00 = (j * nx + i) as u32;
                let v10 = (j * nx + i + 1) as u32;
                let v01 = ((j + 1) * nx + i) as u32;
                let v11 = ((j + 1) * nx + i + 1) as u32;
                tris.push([v00, v10, v11]);
                tris.push([v00, v11, v01]);
            }
        }
        (pos, tris)
    }

    #[test]
    fn surface_timeline_random_seek_is_bit_identical_and_respects_spawn() {
        let (pos, tris) = mini_sheet(5, 5);
        let mut spec = SurfaceMeshSpec::try_new(pos, tris, DEFAULT_STEP_FLICKS).unwrap();
        spec.gravity = [0.0, 2.0, 1.0];
        spec.stretch_stiffness = 10.0;
        spec.bending_stiffness = 0.005;
        spec.pinned[0] = true;
        spec.pinned[4] = true;

        let spawn = DEFAULT_STEP_FLICKS * 12;
        let init = spec.initial_state();
        let mut seq_tl =
            SurfaceTimeline::try_new(spec.clone(), init.clone(), spawn, 4, 16).unwrap();
        let mut rnd_tl = SurfaceTimeline::try_new(spec, init.clone(), spawn, 4, 16).unwrap();

        // At and before spawn_flicks, surface remains bitwise at rest.
        assert_eq!(seq_tl.state_at(Time::ZERO).positions, init.positions);
        assert_eq!(
            seq_tl.state_at(Time::from_flicks(spawn)).positions,
            init.positions
        );

        let probes = [
            Time::from_flicks(spawn + DEFAULT_STEP_FLICKS * 5 + DEFAULT_STEP_FLICKS / 2),
            Time::from_flicks(spawn + DEFAULT_STEP_FLICKS * 11),
            Time::from_flicks(spawn + DEFAULT_STEP_FLICKS * 23 + DEFAULT_STEP_FLICKS / 3),
        ];
        let sequential: Vec<SurfaceState> = probes.iter().map(|&t| seq_tl.state_at(t)).collect();
        // Verify real motion on free bottom-center vertex while pinned corners stay bitwise exact.
        assert!(
            sequential[2].positions[22][1] > init.positions[22][1] + 1e-3,
            "cloth bottom must sag under gravity"
        );
        assert_eq!(sequential[2].positions[0], init.positions[0]);
        assert_eq!(sequential[2].positions[4], init.positions[4]);

        // Seek backwards and forwards in scrambled order: must match sequential bit-for-bit.
        assert_eq!(rnd_tl.state_at(probes[2]), sequential[2]);
        assert_eq!(rnd_tl.state_at(probes[0]), sequential[0]);
        assert_eq!(rnd_tl.state_at(probes[1]), sequential[1]);
        assert_eq!(rnd_tl.state_at(probes[2]), sequential[2]);

        // Causal invalidation discards checkpoints at/after edit time without breaking replay.
        rnd_tl.invalidate_from(probes[1]);
        assert_eq!(rnd_tl.state_at(probes[2]), sequential[2]);
    }
}
