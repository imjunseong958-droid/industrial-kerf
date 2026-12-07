//! Foreground segmentation / alpha matting oracle contract and zero-model fallback.

use crate::{OracleBackendKind, OracleContext, OracleDescriptor, OracleError, OracleResult};
use serde::{Deserialize, Serialize};

/// Borrowed matting query handed to a [`MatteOracle`].
#[derive(Clone, Copy, Debug)]
pub struct MatteRequest<'a> {
    pub width: u32,
    pub height: u32,
    /// Tightly packed row-major RGBA8 (`4 * width * height` bytes).
    pub rgba_u8: &'a [u8],
    /// Optional natural-language subject prompt for open-vocabulary neural mattes.
    pub prompt: Option<&'a str>,
    /// Optional normalized `[x0, y0, x1, y1]` seed box in `[0, 1]`.
    pub seed_box_norm: Option<[f32; 4]>,
}

/// Estimated foreground alpha matte in `[0, 1]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MatteMask {
    pub width: u32,
    pub height: u32,
    /// Row-major alpha values in `[0.0, 1.0]` (`width * height`).
    pub alpha: Vec<f32>,
    pub source: OracleDescriptor,
}

/// Pluggable foreground matting / subject segmentation oracle.
pub trait MatteOracle: Send + Sync {
    fn descriptor(&self) -> OracleDescriptor;

    fn estimate_matte(&self, req: MatteRequest<'_>, ctx: &OracleContext)
        -> OracleResult<MatteMask>;
}

/// Zero-model fallback matte oracle that extracts the source image's existing alpha channel
/// (yielding `1.0` everywhere for opaque video frames).
#[derive(Clone, Copy, Debug, Default)]
pub struct AlphaChannelMatteOracle;

impl MatteOracle for AlphaChannelMatteOracle {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: "kerf.zero_model.alpha_channel_matte".to_owned(),
            name: "Alpha Channel Zero-Model Matte".to_owned(),
            kind: OracleBackendKind::ZeroModel,
            deterministic: true,
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn estimate_matte(
        &self,
        req: MatteRequest<'_>,
        ctx: &OracleContext,
    ) -> OracleResult<MatteMask> {
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        let expected = (req.width as usize)
            .checked_mul(req.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| OracleError::InvalidInput("matte dimensions overflow".to_owned()))?;
        if req.rgba_u8.len() != expected {
            return Err(OracleError::InvalidInput(format!(
                "expected {} RGBA bytes for {}x{}, got {}",
                expected,
                req.width,
                req.height,
                req.rgba_u8.len()
            )));
        }
        let alpha = req
            .rgba_u8
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| f32::from(px[3]) / 255.0)
            .collect();
        Ok(MatteMask {
            width: req.width,
            height: req.height,
            alpha,
            source: self.descriptor(),
        })
    }
}
