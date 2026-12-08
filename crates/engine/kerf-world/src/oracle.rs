//! Zero-model analytical oracle implementations wired to [`kerf_oracle`].
//!
//! - [`AnalyticalDepthOracle`]: wraps [`crate::world_observe::nearness_guessed`] and maps
//!   normalized nearness `[0, 1]` to positive camera-space depth in frame heights around
//!   [`kerf_geom::place::Camera::resting_distance_norm()`].
//! - [`AnalyticalMatteOracle`]: wraps [`crate::picture::not_the_border`] foreground extraction
//!   with border-distance segmentation and 3×3 median denoising.
//! - [`default_world_registry`]: builds an [`OracleRegistry`] populated with Kerf's deterministic
//!   analytical zero-model oracles.

use crate::picture::not_the_border;
use crate::world_observe::nearness_guessed;
use kerf_geom::place::Camera;
use kerf_oracle::{
    DepthFrameRef, DepthMap, DepthOracle, MatteMask, MatteOracle, MatteRequest, OracleBackendKind,
    OracleContext, OracleDescriptor, OracleError, OracleRegistry, OracleResult,
};
use std::sync::Arc;

fn rgba_to_rgb(rgba: &[u8], width: u32, height: u32) -> OracleResult<(usize, usize, Vec<u8>)> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Err(OracleError::InvalidInput(
            "frame dimensions must be non-zero".to_owned(),
        ));
    }
    let expected = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| OracleError::InvalidInput("frame dimensions overflow".to_owned()))?;
    if rgba.len() != expected {
        return Err(OracleError::InvalidInput(format!(
            "expected {expected} RGBA bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    Ok((w, h, rgb))
}

/// Deterministic zero-model monocular depth oracle powered by [`crate::world_observe::nearness_guessed`].
#[derive(Clone, Copy, Debug)]
pub struct AnalyticalDepthOracle {
    /// Depth ratio span around `Camera::resting_distance_norm()` (near = `rest / span`, far = `rest * span`).
    pub depth_span: f32,
}

impl Default for AnalyticalDepthOracle {
    fn default() -> Self {
        Self { depth_span: 1.5 }
    }
}

impl DepthOracle for AnalyticalDepthOracle {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: "kerf.zero_model.analytical_depth".to_owned(),
            name: "Analytical Monocular Nearness Depth".to_owned(),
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
        let (w, h, rgb) = rgba_to_rgb(frame.rgba_u8, frame.width, frame.height)?;
        let nearness = nearness_guessed(&rgb, (w, h), None);
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        let (z_near, z_far) = if (self.depth_span - 1.5).abs() <= 1e-6 {
            (1.1_f32, 3.2_f32)
        } else {
            let rest = Camera::resting_distance_norm() as f32;
            let span = if self.depth_span.is_finite() {
                self.depth_span.clamp(1.05, 4.0)
            } else {
                1.5
            };
            (rest / span, rest * span)
        };
        let depth = nearness
            .into_iter()
            .map(|n| {
                let t = n.clamp(0.0, 1.0);
                z_far * (1.0 - t) + z_near * t
            })
            .collect();
        Ok(DepthMap {
            width: frame.width,
            height: frame.height,
            depth,
            confidence: None,
            metric: false,
            source: self.descriptor(),
        })
    }
}

/// Deterministic zero-model foreground matte oracle powered by [`crate::picture::not_the_border`].
#[derive(Clone, Copy, Debug)]
pub struct AnalyticalMatteOracle {
    pub border_frac: f64,
    pub threshold: f64,
    pub keep_largest: bool,
}

impl Default for AnalyticalMatteOracle {
    fn default() -> Self {
        Self {
            border_frac: 0.08,
            threshold: 28.0,
            keep_largest: true,
        }
    }
}

impl MatteOracle for AnalyticalMatteOracle {
    fn descriptor(&self) -> OracleDescriptor {
        OracleDescriptor {
            id: "kerf.zero_model.analytical_border_matte".to_owned(),
            name: "Analytical Border-Distance Matte".to_owned(),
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
        let (w, h, rgb) = rgba_to_rgb(req.rgba_u8, req.width, req.height)?;
        let mask = not_the_border(
            &rgb,
            (w, h),
            self.border_frac,
            self.threshold,
            self.keep_largest,
        );
        if ctx.is_cancelled() {
            return Err(OracleError::Cancelled);
        }
        let alpha = mask
            .into_iter()
            .map(|on| if on { 1.0 } else { 0.0 })
            .collect();
        Ok(MatteMask {
            width: req.width,
            height: req.height,
            alpha,
            source: self.descriptor(),
        })
    }
}

/// Build an [`OracleRegistry`] populated with Kerf's deterministic analytical world oracles.
pub fn default_world_registry() -> OracleRegistry {
    OracleRegistry::zero_model()
        .with_depth(Arc::new(AnalyticalDepthOracle::default()))
        .with_matte(Arc::new(AnalyticalMatteOracle::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analytical_oracles_run_deterministically_through_registry() {
        let reg = default_world_registry();
        let (w, h) = (32u32, 32u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let inside = (10..22).contains(&x) && (10..22).contains(&y);
                if inside {
                    rgba[i..i + 4].copy_from_slice(&[240, 40, 40, 255]);
                } else {
                    rgba[i..i + 4].copy_from_slice(&[20, 20, 30, 255]);
                }
            }
        }
        let ctx = OracleContext::default();
        let matte = reg
            .matte
            .estimate_matte(
                MatteRequest {
                    width: w,
                    height: h,
                    rgba_u8: &rgba,
                    prompt: None,
                    seed_box_norm: None,
                },
                &ctx,
            )
            .expect("analytical matte succeeds");
        assert_eq!(matte.alpha[(16 * w + 16) as usize], 1.0);
        assert_eq!(matte.alpha[0], 0.0);

        let depth = reg
            .depth
            .estimate_depth(
                DepthFrameRef {
                    width: w,
                    height: h,
                    rgba_u8: &rgba,
                    fov_deg: Camera::RESTING_FOV,
                },
                &ctx,
            )
            .expect("analytical depth succeeds");
        assert_eq!(depth.depth.len(), (w * h) as usize);
        assert!(depth.depth.iter().all(|z| z.is_finite() && *z > 0.0));
        assert_eq!(depth.source.kind, OracleBackendKind::ZeroModel);
    }

    #[test]
    fn world_observe_routes_guessed_depth_through_oracle_registry() {
        struct ConstantDepthOracle(f32);
        impl DepthOracle for ConstantDepthOracle {
            fn descriptor(&self) -> OracleDescriptor {
                OracleDescriptor {
                    id: "test.constant_depth".to_owned(),
                    name: "Constant Depth".to_owned(),
                    kind: OracleBackendKind::LocalModel,
                    deterministic: true,
                    version: "0.0.1".to_owned(),
                }
            }

            fn estimate_depth(
                &self,
                frame: DepthFrameRef<'_>,
                _ctx: &OracleContext,
            ) -> OracleResult<DepthMap> {
                Ok(DepthMap {
                    width: frame.width,
                    height: frame.height,
                    depth: vec![self.0; (frame.width * frame.height) as usize],
                    confidence: None,
                    metric: true,
                    source: self.descriptor(),
                })
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "kerf_world_oracle_observe_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (16u32, 16u32);
        let rgb_path = dir.join("frame0.rgb");
        std::fs::write(&rgb_path, vec![128u8; (w * h * 3) as usize]).unwrap();

        let spec = crate::world_observe::WorldObserveSpec {
            width: w,
            height: h,
            frames: vec![crate::world_observe::ObservedFrame {
                rgb_path: rgb_path.clone(),
                camera: None,
            }],
            layer_mask_paths: None,
            layer_labels: None,
            find_movers: false,
            estimate_depth: true,
            out_dir: dir.join("out"),
        };
        let reg = default_world_registry().with_depth(Arc::new(ConstantDepthOracle(2.75)));
        let report = crate::world_observe::run_world_observe_spec_with_oracles(&spec, &dir, &reg)
            .expect("observe succeeds");
        let depth_paths = report.depth_paths.expect("depth map written");
        assert_eq!(depth_paths.len(), 1);
        let bytes = std::fs::read(&depth_paths[0]).unwrap();
        assert_eq!(bytes.len(), (w * h * 4) as usize);
        let first = f32::from_le_bytes(bytes[0..4].try_into().unwrap());
        assert!(
            (first - 2.75).abs() < 1e-6,
            "expected oracle depth 2.75, got {first}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
