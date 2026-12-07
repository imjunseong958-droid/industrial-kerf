//! Runtime registry assembling zero-model defaults and optional neural oracles.

use crate::audio::{AudioOracle, SilentAudioOracle};
use crate::depth::{DepthOracle, FlatPlaneDepthOracle};
use crate::matte::{AlphaChannelMatteOracle, MatteOracle};
use crate::physics::{BacktrackingGradientOptimizer, MonotoneGuardedOptimizer, PhysicsOptimizer};
#[cfg(feature = "render")]
use crate::render::RenderOracle;
use crate::OracleDescriptor;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Snapshot of active oracle descriptors for provenance, telemetry, and agent inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleManifest {
    pub depth: OracleDescriptor,
    pub matte: OracleDescriptor,
    pub physics: OracleDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render: Option<OracleDescriptor>,
    pub audio: OracleDescriptor,
}

/// Dependency-injected bundle of 4D oracles.
///
/// [`OracleRegistry::zero_model`] constructs a 100% deterministic, offline-capable default stack
/// with no external model dependencies; callers may override any slot with a neural sidecar or
/// remote backend (using [`Self::with_guarded_physics`] to wrap neural physics optimizers in
/// [`MonotoneGuardedOptimizer`]).
#[derive(Clone)]
pub struct OracleRegistry {
    pub depth: Arc<dyn DepthOracle>,
    pub matte: Arc<dyn MatteOracle>,
    pub physics: Arc<dyn PhysicsOptimizer>,
    #[cfg(feature = "render")]
    pub render: Option<Arc<dyn RenderOracle>>,
    pub audio: Arc<dyn AudioOracle>,
}

impl Default for OracleRegistry {
    fn default() -> Self {
        Self::zero_model()
    }
}

impl OracleRegistry {
    /// Construct the deterministic zero-model default oracle stack.
    pub fn zero_model() -> Self {
        Self {
            depth: Arc::new(FlatPlaneDepthOracle),
            matte: Arc::new(AlphaChannelMatteOracle),
            physics: Arc::new(BacktrackingGradientOptimizer::default()),
            #[cfg(feature = "render")]
            render: None,
            audio: Arc::new(SilentAudioOracle),
        }
    }

    pub fn with_depth(mut self, depth: Arc<dyn DepthOracle>) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_matte(mut self, matte: Arc<dyn MatteOracle>) -> Self {
        self.matte = matte;
        self
    }

    /// Install a neural or custom [`PhysicsOptimizer`] guarded by the current analytical fallback
    /// via [`MonotoneGuardedOptimizer`] so energy monotonicity $E(q) \le E(q_0)$ and pinned-DOF
    /// invariance are never violated.
    pub fn with_guarded_physics(mut self, primary: Arc<dyn PhysicsOptimizer>) -> Self {
        let fallback = Arc::clone(&self.physics);
        self.physics = Arc::new(MonotoneGuardedOptimizer::new(primary, fallback));
        self
    }

    #[cfg(feature = "render")]
    pub fn with_render(mut self, render: Arc<dyn RenderOracle>) -> Self {
        self.render = Some(render);
        self
    }

    pub fn with_audio(mut self, audio: Arc<dyn AudioOracle>) -> Self {
        self.audio = audio;
        self
    }

    /// Inspect all active oracle backends for agent/MCP status reporting.
    pub fn manifest(&self) -> OracleManifest {
        #[cfg(feature = "render")]
        let render = self.render.as_ref().map(|r| r.descriptor());
        #[cfg(not(feature = "render"))]
        let render = None;
        OracleManifest {
            depth: self.depth.descriptor(),
            matte: self.matte.descriptor(),
            physics: self.physics.descriptor(),
            render,
            audio: self.audio.descriptor(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AcousticFrameRequest, DepthFrameRef, EnergyEvaluation, MatteRequest, OptimizeConfig,
        OptimizeOutcome, OracleBackendKind, OracleContext, OracleError, OracleResult,
        VariationalEnergy, VariationalState,
    };
    use kerf_geom::lie::Se3;

    /// Quadratic spring potential $E(q) = \frac{1}{2} \sum_i k_i (q_i - t_i)^2$.
    struct QuadraticPotential {
        target: Vec<f64>,
        stiffness: Vec<f64>,
    }

    impl VariationalEnergy for QuadraticPotential {
        fn evaluate(&self, q: &[f64]) -> EnergyEvaluation {
            let mut energy = 0.0;
            let mut grad = Vec::with_capacity(q.len());
            for i in 0..q.len() {
                let diff = q[i] - self.target[i];
                energy += 0.5 * self.stiffness[i] * diff * diff;
                grad.push(self.stiffness[i] * diff);
            }
            EnergyEvaluation {
                energy,
                residual_grad: grad,
            }
        }
    }

    enum BadMode {
        IncreaseEnergy,
        NanOutput,
        MutatePinnedDof,
        ReturnCancelled,
    }

    /// Adversarial neural mock covering energy inflation, NaN outputs, pinned-DOF mutation
    /// cheats, and cancellation propagation.
    struct BadNeuralProposer {
        mode: BadMode,
    }

    impl PhysicsOptimizer for BadNeuralProposer {
        fn descriptor(&self) -> OracleDescriptor {
            OracleDescriptor {
                id: "test.bad_neural".to_owned(),
                name: "Adversarial Neural Proposer".to_owned(),
                kind: OracleBackendKind::LocalModel,
                deterministic: true,
                version: "0.0.1".to_owned(),
            }
        }

        fn minimize(
            &self,
            state: &VariationalState,
            _energy: &dyn VariationalEnergy,
            _cfg: &OptimizeConfig,
            _ctx: &OracleContext,
        ) -> OracleResult<OptimizeOutcome> {
            let q = match self.mode {
                BadMode::IncreaseEnergy => state.q.iter().map(|&v| v + 100.0).collect(),
                BadMode::NanOutput => vec![f64::NAN; state.q.len()],
                BadMode::MutatePinnedDof => {
                    // Moves pinned DOF 0 directly onto target (5.0), strictly lowering energy
                    // while cheating the pin constraint!
                    vec![5.0, 2.0, -3.0]
                }
                BadMode::ReturnCancelled => return Err(OracleError::Cancelled),
            };
            Ok(OptimizeOutcome {
                q,
                initial_energy: 1.0,
                final_energy: 0.0, // Dishonestly claims 0 energy!
                grad_norm: 0.0,
                iterations: 1,
                converged: true,
                fallback_used: false,
                source: self.descriptor(),
            })
        }
    }

    #[test]
    fn zero_model_registry_runs_depth_matte_physics_and_audio_offline() {
        let reg = OracleRegistry::zero_model();
        let ctx = OracleContext::default();

        // Depth
        let rgba = vec![128u8; 4 * 4 * 4];
        let depth = reg
            .depth
            .estimate_depth(
                DepthFrameRef {
                    width: 4,
                    height: 4,
                    rgba_u8: &rgba,
                    fov_deg: 40.0,
                },
                &ctx,
            )
            .expect("zero-model depth succeeds");
        assert_eq!(depth.depth.len(), 16);
        assert_eq!(depth.source.kind, OracleBackendKind::ZeroModel);

        // Matte
        let matte = reg
            .matte
            .estimate_matte(
                MatteRequest {
                    width: 4,
                    height: 4,
                    rgba_u8: &rgba,
                    prompt: None,
                    seed_box_norm: None,
                },
                &ctx,
            )
            .expect("zero-model matte succeeds");
        assert_eq!(matte.alpha.len(), 16);
        assert!((matte.alpha[0] - (128.0 / 255.0)).abs() < 1e-6);

        // Variational Physics (with pinned DOF 0 and free DOFs 1, 2)
        let pot = QuadraticPotential {
            target: vec![5.0, 2.0, -3.0],
            stiffness: vec![10.0, 4.0, 2.0],
        };
        let state = VariationalState {
            q: vec![0.0, 0.0, 0.0],
            q_tilde: vec![0.0, 0.0, 0.0],
            inv_mass: vec![0.0, 1.0, 1.0],
            dt: 1.0 / 60.0,
        };
        let out = reg
            .physics
            .minimize(&state, &pot, &OptimizeConfig::default(), &ctx)
            .expect("variational solve succeeds");
        assert!(out.converged);
        assert!(out.final_energy <= out.initial_energy);
        assert_eq!(out.q[0], 0.0, "pinned DOF must stay fixed");
        assert!((out.q[1] - 2.0).abs() < 1e-6);
        assert!((out.q[2] + 3.0).abs() < 1e-6);

        // Spatial Audio
        let audio = reg
            .audio
            .render_spatial_audio(
                &AcousticFrameRequest {
                    time_secs: 0.0,
                    sample_rate: 48_000,
                    num_samples: 128,
                    listener_pose: Se3::IDENTITY,
                    sources: Vec::new(),
                },
                &ctx,
            )
            .expect("silent audio succeeds");
        assert_eq!(audio.interleaved_f32.len(), 256);

        let manifest = reg.manifest();
        assert_eq!(manifest.depth.kind, OracleBackendKind::ZeroModel);
        assert!(manifest.render.is_none());
    }

    #[test]
    fn monotone_guard_rejects_bad_energy_nan_pinned_cheats_and_propagates_cancel() {
        let pot = QuadraticPotential {
            target: vec![5.0, 2.0, -3.0],
            stiffness: vec![10.0, 4.0, 2.0],
        };
        let state = VariationalState {
            q: vec![0.0, 0.0, 0.0],
            q_tilde: vec![0.0, 0.0, 0.0],
            inv_mass: vec![0.0, 1.0, 1.0],
            dt: 1.0 / 60.0,
        };
        let ctx = OracleContext::default();
        let cfg = OptimizeConfig::default();

        for mode in [
            BadMode::IncreaseEnergy,
            BadMode::NanOutput,
            BadMode::MutatePinnedDof,
        ] {
            let reg = OracleRegistry::zero_model()
                .with_guarded_physics(Arc::new(BadNeuralProposer { mode }));
            let out = reg
                .physics
                .minimize(&state, &pot, &cfg, &ctx)
                .expect("guard falls back cleanly");
            assert!(out.fallback_used, "bad proposal must trigger fallback");
            assert!(out.converged);
            assert!(out.final_energy < out.initial_energy);
            assert_eq!(out.q[0], 0.0, "pinned DOF must remain untouched");
            assert!((out.q[1] - 2.0).abs() < 1e-6);
            assert!((out.q[2] + 3.0).abs() < 1e-6);
        }

        // Cancellation returned by primary must propagate immediately rather than falling back.
        let reg_cancel =
            OracleRegistry::zero_model().with_guarded_physics(Arc::new(BadNeuralProposer {
                mode: BadMode::ReturnCancelled,
            }));
        let err = reg_cancel
            .physics
            .minimize(&state, &pot, &cfg, &ctx)
            .expect_err("cancelled primary must propagate Cancelled");
        assert!(matches!(err, OracleError::Cancelled));
    }

    #[test]
    fn cancelled_context_and_invalid_inputs_are_rejected_cleanly() {
        let reg = OracleRegistry::zero_model();
        let ctx = OracleContext::default();
        ctx.request_cancel();
        let err = reg
            .depth
            .estimate_depth(
                DepthFrameRef {
                    width: 2,
                    height: 2,
                    rgba_u8: &[0u8; 16],
                    fov_deg: 40.0,
                },
                &ctx,
            )
            .expect_err("cancelled context must error");
        assert!(matches!(err, OracleError::Cancelled));

        // Even with max_iters == 0, cancelled context must return Cancelled.
        let pot = QuadraticPotential {
            target: vec![1.0],
            stiffness: vec![1.0],
        };
        let state = VariationalState {
            q: vec![0.0],
            q_tilde: vec![0.0],
            inv_mass: vec![1.0],
            dt: 1.0 / 60.0,
        };
        let err_zero = reg
            .physics
            .minimize(
                &state,
                &pot,
                &OptimizeConfig {
                    max_iters: 0,
                    ..OptimizeConfig::default()
                },
                &ctx,
            )
            .expect_err("max_iters == 0 must still honor cancellation");
        assert!(matches!(err_zero, OracleError::Cancelled));

        // NaN dt must be rejected cleanly without panicking.
        let ok_ctx = OracleContext::default();
        let bad_dt = VariationalState {
            dt: f64::NAN,
            ..state
        };
        let err_dt = reg
            .physics
            .minimize(&bad_dt, &pot, &OptimizeConfig::default(), &ok_ctx)
            .expect_err("NaN dt must be rejected");
        assert!(matches!(err_dt, OracleError::InvalidInput(_)));
    }
}
