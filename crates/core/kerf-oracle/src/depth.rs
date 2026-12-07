//! Depth oracle contract and deterministic zero-model fallback.

use crate::{OracleBackendKind, OracleContext, OracleDescriptor, OracleError, OracleResult};
use kerf_geom::place::Camera;
use serde::{Deserialize, Serialize};

/// Borrowed RGBA8 image frame handed to a [`DepthOracle`].
#[derive(Clone, Copy, Debug)]
pub struct DepthFrameRef<'a> {
    pub width: u32,
    pub height: u32,
    /// Tightly packed row-major RGBA8 (`4 * width * height` bytes).
    pub rgba_u8: &'a [u8],
    /// Vertical field of view in degrees (`Camera::RESTING_FOV` when unknown).
    pub fov_deg: f64,
}

/// Estimated per-pixel camera-space depth map (`+Z` forward in frame heights or meters).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DepthMap {
    pub width: u32,
    pub height: u32,
    /// Tightly packed row-major positive depth values (`width * height`).
    pub depth: Vec<f32>,
    /// Optional per-pixel confidence in `[0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Vec<f32>>,
    /// True when depths are calibrated metric distances rather than relative/normalized frame heights.
    pub metric: bool,
    pub source: OracleDescriptor,
}

/// Pluggable monocular or multi-view depth estimator.
pub trait DepthOracle: Send + Sync {
    fn descriptor(&self) -> OracleDescriptor;

    fn estimate_depth(
        &self,
        frame: DepthFrameRef<'_>,
        ctx: &OracleContext,
    ) -> OracleResult<DepthMap>;
}

/// Zero-model fallback depth oracle placing the frame on the canonical `z = 0` plane
/// (`depth = Camera::resting_distance_norm()`).
#[derive(Clone, Copy, Debug, Default)]
pub struct FlatPlaneDepthOracle;

impl DepthOracle for FlatPlaneDepthOracle {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: "kerf.zero_model.flat_plane_depth".to_owned(),
            name: "Flat Plane Zero-Model Depth".to_owned(),
            kind: OracleBackendKind::ZeroModel,
            deterministic: true,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn estimate_depth(
        &self,
        frame: DepthFrameRef<'_>,
        ctx: &OracleContext,
    ) -> OracleResult<DepthMap> {
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| OracleError::InvalidInput("frame dimensions overflow".to_owned()))?;
        if frame.rgba_u8.len() != expected {
            return Err(OracleError::InvalidInput(format!(
                "expected {} RGBA bytes for {}x{}, got {}",
                expected,
                frame.width,
                frame.height,
                frame.rgba_u8.len()
            )));
        }
        let px_count = (frame.width as usize) * (frame.height as usize);
        let z_rest = Camera::resting_distance_norm() as f32;
        Ok(DepthMap {
            width: frame.width,
            height: frame.height,
            depth: vec![z_rest; px_count],
            confidence: None,
            metric: false,
            source: self.descriptor(),
        })
    }
}
