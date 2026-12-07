//! Future 4D spatial audio / acoustic wavefield oracle contract coupled to listener `Se3`.

use crate::{OracleBackendKind, OracleContext, OracleDescriptor, OracleError, OracleResult};
use kerf_geom::lie::Se3;
use serde::{Deserialize, Serialize};

/// A sound-emitting 4D scene entity positioned in Kerf world coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialAudioSource {
    pub id: String,
    pub position: [f64; 3],
    pub velocity: [f64; 3],
    pub gain: f32,
    pub directivity: f32,
}

/// Request to synthesize or spatialize one acoustic audio block at `time_secs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcousticFrameRequest {
    pub time_secs: f64,
    pub sample_rate: u32,
    pub num_samples: usize,
    pub listener_pose: Se3,
    pub sources: Vec<SpatialAudioSource>,
}

/// Rendered interleaved PCM float32 audio block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcousticFrame {
    pub sample_rate: u32,
    pub channels: u16,
    pub interleaved_f32: Vec<f32>,
    pub source: OracleDescriptor,
}

/// Pluggable 4D spatial acoustics / neural audio renderer.
pub trait AudioOracle: Send + Sync {
    fn descriptor(&self) -> OracleDescriptor;

    fn render_spatial_audio(
        &self,
        req: &AcousticFrameRequest,
        ctx: &OracleContext,
    ) -> OracleResult<AcousticFrame>;
}

/// Zero-model deterministic silent stereo audio oracle.
#[derive(Clone, Copy, Debug, Default)]
pub struct SilentAudioOracle;

impl AudioOracle for SilentAudioOracle {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: "kerf.zero_model.silent_audio".to_owned(),
            name: "Silent Zero-Model Spatial Audio".to_owned(),
            kind: OracleBackendKind::ZeroModel,
            deterministic: true,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn render_spatial_audio(
        &self,
        req: &AcousticFrameRequest,
        ctx: &OracleContext,
    ) -> OracleResult<AcousticFrame> {
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        let channels: u16 = 2;
        let len = req
            .num_samples
            .checked_mul(usize::from(channels))
            .ok_or_else(|| OracleError::InvalidInput("audio buffer length overflow".to_owned()))?;
        Ok(AcousticFrame {
            sample_rate: req.sample_rate,
            channels,
            interleaved_f32: vec![0.0; len],
            source: self.descriptor(),
        })
    }
}
