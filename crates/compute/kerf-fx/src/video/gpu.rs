//! The GPU's side of [`FxOp`]: each op as compute passes in `fx.wgsl`, with the arithmetic of
//! [`FxOp::apply`], the reference. Carried from FilmCraft's GPU compositor (`fx.rs`).
//!
//! Box blurs run per pixel for radii up to [`BOX_PER_PIXEL_MAX`] and as a running sum per row or
//! column above, so a huge radius costs the same per pixel as a small one.

use super::gpufx::FxOp;
use kerf_gpu::{wgpu, Frame, Gpu, Picture};
use kerf_kernel::egraph::{self, EGraphLimits, Homography3, PipelineStage};
use kerf_kernel::fusion::{self, OpKind, PixelOp};
use kerf_kernel::spatial::{self, SpatialOp, SpatialSignature};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Box radii up to this many pixels are summed per output pixel; larger ones as a running sum,
/// which measured faster from here up (FilmCraft kept this at 32, which made a blur no faster than
/// the CPU's).
pub const BOX_PER_PIXEL_MAX: u32 = 3;

const OP_BRIGHTNESS_CONTRAST: u32 = 1;
const OP_PROC_AMP: u32 = 2;
const OP_TINT: u32 = 3;
const OP_BLACK_WHITE: u32 = 4;
const OP_COLOR_BALANCE: u32 = 5;
const OP_LEAVE_COLOR: u32 = 6;
const OP_CHANGE_TO_COLOR: u32 = 7;
const OP_COLOR_PASS: u32 = 8;
const OP_GAMMA: u32 = 9;
const OP_LEVELS: u32 = 10;
const OP_EXTRACT: u32 = 11;
const OP_INVERT: u32 = 12;
const OP_INVERT_ALPHA: u32 = 13;
const OP_ASC_CDL: u32 = 15;
const OP_CHANNEL_MIX: u32 = 16;
const OP_COLOR_REPLACE: u32 = 17;
const OP_ALPHA_ADJUST: u32 = 18;
const OP_VIGNETTE: u32 = 19;
const OP_BOX: u32 = 20;
const OP_DIRECTIONAL: u32 = 22;
const OP_UNSHARP: u32 = 23;
const OP_CROP: u32 = 24;
const OP_RESAMPLE: u32 = 25;
const OP_VIDEO_LIMITER: u32 = 30;
const OP_LUMETRI: u32 = 31;
const OP_LUMETRI_LOOK: u32 = 32;

/// One pass before texture routing: entry point, op code, integer and float parameters.
struct Step {
    run: bool,
    code: u32,
    i1: [u32; 4],
    p: [f32; 24],
    /// Unsharp combine: reads the blurred image and the original.
    combine: bool,
    /// A blur pass of Unsharp Mask (the original stays untouched until the combine).
    unsharp_blur: bool,
}

fn step(code: u32, i1: [u32; 4], p: &[f32]) -> Step {
    let mut q = [0.0; 24];
    for (d, s) in q.iter_mut().zip(p) {
        *d = *s;
    }
    Step {
        run: false,
        code,
        i1,
        p: q,
        combine: false,
        unsharp_blur: false,
    }
}

/// Box passes along x (vertical = false) or y for the radii (radius 0 is a no-op on the CPU).
fn boxes(radii: &[u32], vertical: bool, repeat: bool, out: &mut Vec<Step>) {
    // When any horizontal pass uses the transposed strip-parallel path, keep the whole horizontal
    // pass group in transposed space so we pay at most one transpose pair per axis.
    let force_strip_axis = !vertical && radii.iter().any(|&r| r > BOX_PER_PIXEL_MAX);
    for &r in radii.iter().filter(|r| **r > 0) {
        let mut s = step(OP_BOX, [r, repeat as u32, vertical as u32, 0], &[]);
        s.run = force_strip_axis || r > BOX_PER_PIXEL_MAX;
        out.push(s);
    }
}

/// Strip length along the blur axis for `fx_box_strip`: `max(64, 2*r)` keeps amortized reads per
/// pixel at <= 3.0 while exposing tens of thousands of coalesced threads across the GPU.
fn box_strip_len(radius: u32, axis_len: u32) -> u32 {
    radius.saturating_mul(2).max(64).min(axis_len.max(1)).max(1)
}

/// The passes of an op (empty: no-op). Unsharp's blur passes come first, then the combine.
fn steps(op: &FxOp) -> Vec<Step> {
    let mut out = Vec::new();
    match op {
        FxOp::BrightnessContrast { br, co } => {
            out.push(step(OP_BRIGHTNESS_CONTRAST, [0; 4], &[*br, *co]))
        }
        FxOp::ProcAmp { br, co, hue, sat } => {
            out.push(step(OP_PROC_AMP, [0; 4], &[*br, *co, *hue, *sat]))
        }
        FxOp::Tint {
            black,
            white,
            amount,
        } => {
            out.push(step(
                OP_TINT,
                [0; 4],
                &[
                    black[0], black[1], black[2], *amount, white[0], white[1], white[2],
                ],
            ));
        }
        FxOp::BlackWhite => out.push(step(OP_BLACK_WHITE, [0; 4], &[])),
        FxOp::ColorBalance {
            sh,
            md,
            hi,
            preserve,
        } => out.push(step(
            OP_COLOR_BALANCE,
            [*preserve as u32, 0, 0, 0],
            &[
                sh[0], sh[1], sh[2], 0.0, md[0], md[1], md[2], 0.0, hi[0], hi[1], hi[2],
            ],
        )),
        FxOp::LeaveColor {
            amount,
            key_hue,
            tol,
            soft,
        } => out.push(step(
            OP_LEAVE_COLOR,
            [0; 4],
            &[*amount, *key_hue, *tol, *soft],
        )),
        FxOp::ChangeToColor {
            from_hue,
            to_hue,
            tol,
            soft,
        } => out.push(step(
            OP_CHANGE_TO_COLOR,
            [0; 4],
            &[*from_hue, *to_hue, *tol, *soft],
        )),
        FxOp::ColorPass { key, sim, reverse } => out.push(step(
            OP_COLOR_PASS,
            [*reverse as u32, 0, 0, 0],
            &[key[0], key[1], key[2], *sim],
        )),
        FxOp::Gamma { g } => out.push(step(OP_GAMMA, [0; 4], &[*g])),
        FxOp::Levels { ib, iw, ob, ow, g } => {
            out.push(step(OP_LEVELS, [0; 4], &[*ib, *iw, *ob, *ow, *g]))
        }
        FxOp::Extract {
            lo,
            hi,
            soft,
            invert,
        } => out.push(step(
            OP_EXTRACT,
            [*invert as u32, 0, 0, 0],
            &[*lo, *hi, *soft],
        )),
        FxOp::Invert { channel: 4, blend } => out.push(step(OP_INVERT_ALPHA, [0; 4], &[*blend])),
        FxOp::Invert { channel, blend } => {
            out.push(step(OP_INVERT, [*channel, 0, 0, 0], &[*blend]))
        }
        FxOp::Gaussian { rx, ry, repeat } => {
            boxes(rx, false, *repeat, &mut out);
            boxes(ry, true, *repeat, &mut out);
        }
        FxOp::DirectionalBlur { dx, dy, steps } => {
            if *steps >= 2 {
                out.push(step(OP_DIRECTIONAL, [*steps, 0, 0, 0], &[*dx, *dy]));
            }
        }
        FxOp::Unsharp {
            rx,
            ry,
            amount,
            threshold,
        } => {
            boxes(rx, false, true, &mut out);
            boxes(ry, true, true, &mut out);
            for s in &mut out {
                s.unsharp_blur = true;
            }
            let mut s = step(OP_UNSHARP, [0; 4], &[*amount, *threshold]);
            s.combine = true;
            out.push(s);
        }
        FxOp::Crop {
            x0,
            x1,
            y0,
            y1,
            feather,
        } => out.push(step(OP_CROP, [0; 4], &[*x0, *x1, *y0, *y1, *feather])),
        FxOp::Resample(r) => {
            let op = if (r.opacity - 1.0).abs() < 1e-6 {
                1.0
            } else {
                r.opacity
            };
            match &r.inv {
                Some(m) => out.push(step(
                    OP_RESAMPLE,
                    r.rect,
                    &[
                        m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32, op,
                        1.0,
                    ],
                )),
                None => out.push(step(OP_RESAMPLE, [0; 4], &[0.0; 8])),
            }
        }
        FxOp::AscCdl {
            slope: s,
            offset: o,
            power: p,
            sat,
        } => {
            out.push(step(
                OP_ASC_CDL,
                [0; 4],
                &[
                    s[0], s[1], s[2], *sat, o[0], o[1], o[2], 0.0, p[0], p[1], p[2],
                ],
            ));
        }
        FxOp::ChannelMix { m } => {
            let p: Vec<f32> = m.iter().flatten().copied().collect();
            out.push(step(OP_CHANNEL_MIX, [0; 4], &p));
        }
        FxOp::ColorReplace {
            sim,
            solid,
            target: t,
            replace: r,
            replace_hsl: h,
        } => out.push(step(
            OP_COLOR_REPLACE,
            [*solid as u32, 0, 0, 0],
            &[
                t[0], t[1], t[2], *sim, r[0], r[1], r[2], 0.0, h[0], h[1], h[2],
            ],
        )),
        FxOp::AlphaAdjust {
            opacity,
            ignore,
            invert,
            mask_only,
        } => {
            out.push(step(
                OP_ALPHA_ADJUST,
                [*ignore as u32, *invert as u32, *mask_only as u32, 0],
                &[*opacity],
            ));
        }
        FxOp::Vignette {
            amount,
            midpoint,
            roundness,
            feather,
            target,
        } => {
            if amount.abs() >= 1e-5 {
                out.push(step(
                    OP_VIGNETTE,
                    [0; 4],
                    &[
                        *amount, *midpoint, *roundness, *feather, target[0], target[1], target[2],
                    ],
                ));
            }
        }
        FxOp::VideoLimiter {
            max,
            comp,
            axis,
            warn,
            warning_color,
        } => {
            out.push(step(
                OP_VIDEO_LIMITER,
                [*axis, *warn as u32, 0, 0],
                &[
                    *max,
                    *comp,
                    warning_color[0],
                    warning_color[1],
                    warning_color[2],
                ],
            ));
        }
        FxOp::Lumetri {
            gains,
            exposure,
            contrast,
            hl,
            sh,
            wh,
            bl,
            sat,
            creative_on,
            faded,
            vib,
            st,
            ht,
            vignette_on,
            va,
            vmid,
            vround,
            vfeather,
            aspect,
            look,
            look_k,
            wheels,
            ..
        } => {
            let ge = [
                gains[0] * exposure,
                gains[1] * exposure,
                gains[2] * exposure,
            ];
            let b0 = -bl * 0.15;
            let w0 = 1.0 - wh * 0.15;
            let sh_k = sh * 0.35;
            let hl_k = hl * 0.35;
            let vround_aspect = super::gpufx::lumetri_vignette_aspect(*aspect, *vround);
            let st_k = [
                (st[0] - 0.5) * 0.3,
                (st[1] - 0.5) * 0.3,
                (st[2] - 0.5) * 0.3,
            ];
            let ht_k = [
                (ht[0] - 0.5) * 0.3,
                (ht[1] - 0.5) * 0.3,
                (ht[2] - 0.5) * 0.3,
            ];

            let p = [
                ge[0],
                ge[1],
                ge[2],
                b0,
                w0,
                sh_k,
                hl_k,
                *contrast,
                *faded,
                *sat,
                *vib,
                *va,
                *vmid,
                *vfeather,
                vround_aspect,
                0.0,
                st_k[0],
                st_k[1],
                st_k[2],
                0.0,
                ht_k[0],
                ht_k[1],
                ht_k[2],
                0.0,
            ];
            out.push(step(
                OP_LUMETRI,
                [*creative_on as u32, *vignette_on as u32, 0, 0],
                &p,
            ));
            if *look > 0 || wheels.is_some() {
                let [lift, mid, gain] = wheels.map_or([[0.0; 3]; 3], |w| [w.lift, w.mid, w.gain]);
                out.push(step(
                    OP_LUMETRI_LOOK,
                    [*look, wheels.is_some() as u32, 0, 0],
                    &[
                        *look_k, 0.0, 0.0, 0.0, lift[0], lift[1], lift[2], 0.0, mid[0], mid[1],
                        mid[2], 0.0, gain[0], gain[1], gain[2],
                    ],
                ));
            }
        }
    }
    out
}

/// The effect kernels on a device.
/// The kernels' WGSL: what is written by hand, and on the end of it what `kerf_kernel` writes out.
fn source() -> String {
    format!(
        "{}{}{}",
        include_str!("fx.wgsl"),
        kerf_kernel::color_balance_wgsl(),
        kerf_kernel::box_line_wgsl()
    )
}

struct LruCache<K, V> {
    tick: u64,
    cap: usize,
    entries: HashMap<K, (u64, Arc<V>)>,
}

impl<K: Clone + Eq + std::hash::Hash, V> LruCache<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            tick: 0,
            cap,
            entries: HashMap::new(),
        }
    }

    fn get<Q>(&mut self, key: &Q) -> Option<Arc<V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + std::hash::Hash + ?Sized,
    {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.0 = now;
        Some(Arc::clone(&entry.1))
    }

    fn insert(&mut self, key: K, value: Arc<V>) {
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if !self.entries.contains_key(&key)
            && self.entries.len() >= self.cap
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (stamp, _))| *stamp)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (now, value));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

type LruPipelines<K> = LruCache<K, wgpu::ComputePipeline>;

struct Stage {
    px: OnceLock<Option<wgpu::ComputePipeline>>,
    box_strip: OnceLock<Option<wgpu::ComputePipeline>>,
    transpose: OnceLock<Option<wgpu::ComputePipeline>>,
    layout: wgpu::BindGroupLayout,
    fused_cache: Mutex<LruPipelines<Vec<OpKind>>>,
    spatial_cache: Mutex<LruPipelines<SpatialSignature>>,
    schedule_cache: Mutex<LruCache<Vec<u32>, Vec<PipelineStage>>>,
}

/// Cap cached fused pipelines so dynamic AI-agent op permutations evict only the least-recently-used
/// entry instead of flushing the entire cache.
const MAX_CACHED_FUSED: usize = 256;

impl Stage {
    fn new(gpu: &Gpu) -> Option<Self> {
        let built = gpu.build(|device| {
            let layout = kerf_gpu::kernel_layout(device);
            Self {
                px: OnceLock::new(),
                box_strip: OnceLock::new(),
                transpose: OnceLock::new(),
                layout,
                fused_cache: Mutex::new(LruPipelines::new(MAX_CACHED_FUSED)),
                spatial_cache: Mutex::new(LruPipelines::new(MAX_CACHED_FUSED)),
                schedule_cache: Mutex::new(LruCache::new(MAX_CACHED_FUSED)),
            }
        });
        built
            .map_err(|error| eprintln!("kerf-fx: effect layout did not build: {error}"))
            .ok()
    }

    fn build_static_kernel(&self, gpu: &Gpu, entry: &'static str) -> Option<wgpu::ComputePipeline> {
        gpu.build(|device| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-fx"),
                source: wgpu::ShaderSource::Wgsl(source().into()),
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-fx"),
                bind_group_layouts: &[Some(&self.layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        })
        .map_err(|error| eprintln!("kerf-fx: `{entry}` kernel did not build: {error}"))
        .ok()
    }

    fn px(&self, gpu: &Gpu) -> Option<&wgpu::ComputePipeline> {
        self.px
            .get_or_init(|| self.build_static_kernel(gpu, "fx_px"))
            .as_ref()
    }

    fn box_strip(&self, gpu: &Gpu) -> Option<&wgpu::ComputePipeline> {
        self.box_strip
            .get_or_init(|| self.build_static_kernel(gpu, "fx_box_strip"))
            .as_ref()
    }

    fn transpose(&self, gpu: &Gpu) -> Option<&wgpu::ComputePipeline> {
        self.transpose
            .get_or_init(|| self.build_static_kernel(gpu, "fx_transpose"))
            .as_ref()
    }

    fn optimize_cached(&self, stages: &[PipelineStage]) -> Arc<Vec<PipelineStage>> {
        let key = stages_fingerprint(stages);
        {
            let mut cache = self
                .schedule_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(opt) = cache.get(&key) {
                return opt;
            }
        }
        let (opt, _) = egraph::optimize_pipeline(stages, EGraphLimits::default());
        let opt = Arc::new(opt);
        let mut cache = self
            .schedule_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.insert(key, Arc::clone(&opt));
        opt
    }

    fn fused_pipeline(&self, gpu: &Gpu, kinds: &[OpKind]) -> Option<Arc<wgpu::ComputePipeline>> {
        {
            let mut cache = self
                .fused_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(pipeline) = cache.get(kinds) {
                return Some(pipeline);
            }
        }
        let compiled = fusion::compile_fused(kinds);
        let pipeline = gpu
            .build(|device| {
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("kerf-fx-fused"),
                    source: wgpu::ShaderSource::Wgsl(compiled.wgsl.into()),
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("kerf-fx-fused"),
                        bind_group_layouts: &[Some(&self.layout)],
                        immediate_size: 0,
                    });
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("fused"),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some("fused"),
                    compilation_options: Default::default(),
                    cache: None,
                })
            })
            .map_err(|error| eprintln!("kerf-fx: fused kernel did not build: {error}"))
            .ok()?;
        let pipeline = Arc::new(pipeline);
        let mut cache = self
            .fused_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.insert(kinds.to_vec(), Arc::clone(&pipeline));
        Some(pipeline)
    }

    fn spatial_pipeline(
        &self,
        gpu: &Gpu,
        sig: &SpatialSignature,
    ) -> Option<Arc<wgpu::ComputePipeline>> {
        {
            let mut cache = self
                .spatial_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(pipeline) = cache.get(sig) {
                return Some(pipeline);
            }
        }
        let compiled = spatial::compile_spatial(sig);
        let pipeline = gpu
            .build(|device| {
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("kerf-fx-spatial-fused"),
                    source: wgpu::ShaderSource::Wgsl(compiled.wgsl.into()),
                });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("kerf-fx-spatial-fused"),
                        bind_group_layouts: &[Some(&self.layout)],
                        immediate_size: 0,
                    });
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("fused"),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some("fused"),
                    compilation_options: Default::default(),
                    cache: None,
                })
            })
            .map_err(|error| eprintln!("kerf-fx: spatial fused kernel did not build: {error}"))
            .ok()?;
        let pipeline = Arc::new(pipeline);
        let mut cache = self
            .spatial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.insert(sig.clone(), Arc::clone(&pipeline));
        Some(pipeline)
    }
}

/// Convert a pointwise [`FxOp`] into a fusible [`PixelOp`], when covered by `kerf-kernel`'s
/// fusion compiler.
pub fn as_pixel_op(op: &FxOp) -> Option<PixelOp> {
    Some(match *op {
        FxOp::BrightnessContrast { br, co } => PixelOp::BrightnessContrast { br, co },
        FxOp::Tint {
            black,
            white,
            amount,
        } => PixelOp::Tint {
            black,
            white,
            amount,
        },
        FxOp::BlackWhite => PixelOp::BlackWhite,
        FxOp::ColorBalance {
            sh,
            md,
            hi,
            preserve,
        } => PixelOp::ColorBalance {
            shadows: sh,
            middles: md,
            highlights: hi,
            preserve,
        },
        FxOp::Gamma { g } => PixelOp::Gamma { g },
        FxOp::Levels { ib, iw, ob, ow, g } => PixelOp::Levels { ib, iw, ob, ow, g },
        FxOp::Extract {
            lo,
            hi,
            soft,
            invert,
        } => PixelOp::Extract {
            lo,
            hi,
            soft,
            invert,
        },
        FxOp::Invert { channel, blend } => PixelOp::Invert { channel, blend },
        FxOp::AscCdl {
            slope,
            offset,
            power,
            sat,
        } => PixelOp::AscCdl {
            slope,
            offset,
            power,
            sat,
        },
        FxOp::ChannelMix { m } => PixelOp::ChannelMix { m },
        FxOp::AlphaAdjust {
            opacity,
            ignore,
            invert,
            mask_only,
        } => PixelOp::AlphaAdjust {
            opacity,
            ignore,
            invert,
            mask_only,
        },
        FxOp::Vignette {
            amount,
            midpoint,
            roundness,
            feather,
            target,
        } if amount.abs() >= 1e-5 => PixelOp::Vignette {
            amount,
            midpoint,
            roundness,
            feather,
            target,
        },
        FxOp::Lumetri {
            gains,
            exposure,
            contrast,
            hl,
            sh,
            wh,
            bl,
            sat,
            creative_on,
            faded,
            vib,
            st,
            ht,
            vignette_on,
            va,
            vmid,
            vround,
            vfeather,
            aspect,
            look,
            look_k,
            wheels,
            ..
        } => PixelOp::Lumetri {
            ge: [
                gains[0] * exposure,
                gains[1] * exposure,
                gains[2] * exposure,
            ],
            b0: -bl * 0.15,
            w0: 1.0 - wh * 0.15,
            sh_k: sh * 0.35,
            hl_k: hl * 0.35,
            contrast,
            faded,
            sat,
            vib,
            creative_on,
            st_k: [
                (st[0] - 0.5) * 0.3,
                (st[1] - 0.5) * 0.3,
                (st[2] - 0.5) * 0.3,
            ],
            ht_k: [
                (ht[0] - 0.5) * 0.3,
                (ht[1] - 0.5) * 0.3,
                (ht[2] - 0.5) * 0.3,
            ],
            vignette_on,
            va,
            vmid,
            vfeather,
            vround_aspect: super::gpufx::lumetri_vignette_aspect(aspect, vround),
            look: look as u8,
            look_k,
            wheels: wheels.map(|w| [w.lift, w.mid, w.gain]),
        },
        _ => return None,
    })
}

/// Convert a spatial [`FxOp`] (`Resample` or `Crop`) into a fusible [`SpatialOp`].
pub fn as_spatial_op(op: &FxOp) -> Option<SpatialOp> {
    as_spatial_op_sized(op, (0, 0))
}

/// Convert a spatial [`FxOp`] (`Resample` or `Crop`) into a fusible [`SpatialOp`], promoting
/// full-frame `Resample`s (`rect == [0, w, 0, h]`) to [`SpatialOp::Homography`] with
/// `full_rect = true` so adjacent projective/affine pullbacks fold via `PGL(3)` composition.
pub fn as_spatial_op_sized(op: &FxOp, size: (u32, u32)) -> Option<SpatialOp> {
    Some(match op {
        FxOp::Resample(r) => {
            let opacity = if (r.opacity - 1.0).abs() < 1e-6 {
                1.0
            } else {
                r.opacity
            };
            let full_rect = size.0 > 0 && size.1 > 0 && r.rect == [0, size.0, 0, size.1];
            match &r.inv {
                Some(m) => {
                    let inv = [
                        m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32,
                    ];
                    if r.ewa {
                        SpatialOp::HomographyEwa {
                            h: Homography3::from_affine(inv),
                            rect: r.rect,
                            opacity,
                            valid: true,
                            full_rect,
                        }
                    } else if full_rect {
                        SpatialOp::Homography {
                            h: Homography3::from_affine(inv),
                            rect: r.rect,
                            opacity,
                            valid: true,
                            full_rect: true,
                        }
                    } else {
                        SpatialOp::Pullback {
                            inv,
                            rect: r.rect,
                            opacity,
                            valid: true,
                        }
                    }
                }
                None => SpatialOp::Pullback {
                    inv: [0.0; 6],
                    rect: [0; 4],
                    opacity: 0.0,
                    valid: false,
                },
            }
        }
        FxOp::Crop {
            x0,
            x1,
            y0,
            y1,
            feather,
        } => SpatialOp::Crop {
            x0: *x0,
            x1: *x1,
            y0: *y0,
            y1: *y1,
            feather: *feather,
        },
        _ => return None,
    })
}

/// Run a [`SpatialOp`] fused with a trailing chain of pointwise [`PixelOp`]s in a single compute
/// dispatch (spilling any extra trailing ops past [`fusion::MAX_FUSED_VEC4S`] into [`run_fused`]).
pub fn run_spatial_fused(
    frame: &mut Frame<'static>,
    picture: Picture,
    spatial_op: SpatialOp,
    tail: &[PixelOp],
) -> Option<Picture> {
    let stage = stage(frame.gpu())?;
    let entry = spatial_op.entry();
    let mut vec4s = entry.vec4s();
    let mut split = 0usize;
    while split < tail.len() {
        let need = tail[split].kind().vec4s();
        if vec4s + need > fusion::MAX_FUSED_VEC4S {
            break;
        }
        vec4s += need;
        split += 1;
    }
    let fused_tail = &tail[..split];
    let sig = SpatialSignature {
        entry,
        tail: fusion::op_kinds(fused_tail),
    };
    let pipeline = stage.spatial_pipeline(frame.gpu(), &sig)?;
    let packed = spatial::pack_spatial_params(&spatial_op, fused_tail);
    let mut bytes = Vec::with_capacity(packed.len() * 16);
    for row in &packed {
        for value in row {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    let lut_pic = kept_lut_picture(frame, fused_tail);
    let (w, h) = (picture.w, picture.h);
    let out = frame.take(w, h);
    frame.dispatch(
        &pipeline,
        &stage.layout,
        &bytes,
        (&picture.view, &out.view, lut_pic.as_ref().map(|p| &p.view)),
        (w.div_ceil(16), h.div_ceil(16)),
    );
    if let Some(lut_pic) = lut_pic {
        frame.release(lut_pic);
    }
    frame.release(picture);
    if split < tail.len() {
        run_fused(frame, out, &tail[split..])
    } else {
        Some(out)
    }
}

/// Run a chain of pointwise [`PixelOp`]s in a single fused compute dispatch (splitting only if
/// uniform parameters exceed [`fusion::MAX_FUSED_VEC4S`]).
pub fn run_fused(
    frame: &mut Frame<'static>,
    mut picture: Picture,
    ops: &[PixelOp],
) -> Option<Picture> {
    if ops.is_empty() {
        return Some(picture);
    }
    let stage = stage(frame.gpu())?;
    let mut start = 0;
    while start < ops.len() {
        let mut end = start;
        let mut vec4s = 0usize;
        while end < ops.len() {
            let need = ops[end].kind().vec4s();
            if end > start && vec4s + need > fusion::MAX_FUSED_VEC4S {
                break;
            }
            vec4s += need;
            end += 1;
        }
        let chunk = &ops[start..end];
        let kinds = fusion::op_kinds(chunk);
        let pipeline = stage.fused_pipeline(frame.gpu(), &kinds)?;
        let packed = fusion::pack_params(chunk);
        let mut bytes = Vec::with_capacity(packed.len() * 16);
        for row in &packed {
            for value in row {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        let lut_pic = kept_lut_picture(frame, chunk);
        let (w, h) = (picture.w, picture.h);
        let out = frame.take(w, h);
        frame.dispatch(
            &pipeline,
            &stage.layout,
            &bytes,
            (&picture.view, &out.view, lut_pic.as_ref().map(|p| &p.view)),
            (w.div_ceil(16), h.div_ceil(16)),
        );
        if let Some(lut_pic) = lut_pic {
            frame.release(lut_pic);
        }
        frame.release(picture);
        picture = out;
        start = end;
    }
    Some(picture)
}

/// Optimize a sequence of spatial and pointwise [`PipelineStage`]s via bounded Fiber-Bundle
/// E-Graph equality saturation (`PGL(3)` homography composition, fiber commutation, `GL(3)`
/// linear color matrix folding, 1D tone LUT folding, and color-gauge cancellation) and execute
/// the minimized schedule on GPU.
pub fn run_pipeline(
    frame: &mut Frame<'static>,
    mut picture: Picture,
    stages: &[PipelineStage],
) -> Option<Picture> {
    if stages.is_empty() {
        return Some(picture);
    }
    let st = stage(frame.gpu())?;
    let opt = st.optimize_cached(stages);
    let mut k = 0;
    while k < opt.len() {
        match &opt[k] {
            PipelineStage::Spatial(sp) => {
                let mut tail = Vec::new();
                let mut m = k + 1;
                while m < opt.len() {
                    if let PipelineStage::Pixel(op) = &opt[m] {
                        tail.push(op.clone());
                        m += 1;
                    } else {
                        break;
                    }
                }
                picture = run_spatial_fused(frame, picture, *sp, &tail)?;
                k = m;
            }
            PipelineStage::Pixel(_) => {
                let mut run = Vec::new();
                let mut m = k;
                while m < opt.len() {
                    if let PipelineStage::Pixel(op) = &opt[m] {
                        run.push(op.clone());
                        m += 1;
                    } else {
                        break;
                    }
                }
                picture = run_fused(frame, picture, &run)?;
                k = m;
            }
        }
    }
    Some(picture)
}

fn stage(gpu: &'static Gpu) -> Option<&'static Stage> {
    static STAGE: OnceLock<Option<Stage>> = OnceLock::new();
    STAGE.get_or_init(|| Stage::new(gpu)).as_ref()
}

/// Whether `gpu` can run effects.
pub fn available(gpu: &'static Gpu) -> bool {
    stage(gpu).is_some() && super::vfx::gpu::available(gpu)
}

/// `ops` run in order on `picture`, or `None` when the kernels did not build.
/// Maximal contiguous runs of fusible spatial (`Resample`, `Crop`) and pointwise ops execute
/// through the bounded Fiber-Bundle E-Graph compiler ([`run_pipeline`]), and the final per-pixel
/// pass of a separable `Gaussian` blur also fuses directly with any trailing pointwise chain.
pub fn run(frame: &mut Frame<'static>, picture: Picture, ops: &[FxOp]) -> Option<Picture> {
    let mut current = picture;
    let mut i = 0;
    while i < ops.len() {
        let size = (current.w, current.h);
        // 1. Fuse the final per-pixel separable box pass of `Gaussian` with any trailing fusible
        //    stages through the E-Graph pipeline optimizer.
        if let FxOp::Gaussian { rx, ry, repeat } = &ops[i] {
            let mut tail_stages = Vec::new();
            let mut j = i + 1;
            while j < ops.len() {
                if let Some(sp) = as_spatial_op_sized(&ops[j], size) {
                    tail_stages.push(PipelineStage::Spatial(sp));
                    j += 1;
                } else if let Some(px) = as_pixel_op(&ops[j]) {
                    tail_stages.push(PipelineStage::Pixel(px));
                    j += 1;
                } else {
                    break;
                }
            }
            if !tail_stages.is_empty() {
                let mut blur_steps = Vec::new();
                boxes(rx, false, *repeat, &mut blur_steps);
                boxes(ry, true, *repeat, &mut blur_steps);
                if let Some(last) = blur_steps.last()
                    && !last.run
                    && last.code == OP_BOX
                    && last.i1[0] > 0
                {
                    let last = blur_steps.pop().expect("non-empty");
                    if !blur_steps.is_empty() {
                        current = run_steps(frame, current, blur_steps)?;
                    }
                    let spatial_op = SpatialOp::BoxStencil {
                        radius: last.i1[0],
                        vertical: last.i1[2] != 0,
                        repeat: last.i1[1] != 0,
                    };
                    let mut stages = Vec::with_capacity(1 + tail_stages.len());
                    stages.push(PipelineStage::Spatial(spatial_op));
                    stages.extend(tail_stages);
                    current = run_pipeline(frame, current, &stages)?;
                    i = j;
                    continue;
                }
            }
        }
        // 2. Collect maximal contiguous run of fusible spatial + pointwise stages and optimize
        //    via bounded Fiber-Bundle E-Graph saturation.
        let mut stages = Vec::new();
        let mut j = i;
        while j < ops.len() {
            if let Some(sp) = as_spatial_op_sized(&ops[j], size) {
                stages.push(PipelineStage::Spatial(sp));
                j += 1;
            } else if let Some(px) = as_pixel_op(&ops[j]) {
                stages.push(PipelineStage::Pixel(px));
                j += 1;
            } else {
                break;
            }
        }
        let single_prefers = stages.len() == 1
            && match &stages[0] {
                PipelineStage::Pixel(op) => op.kind().prefers_fused(),
                PipelineStage::Spatial(SpatialOp::HomographyEwa { .. }) => true,
                _ => false,
            };
        if stages.len() >= 2 || single_prefers {
            current = run_pipeline(frame, current, &stages)?;
            i = j;
            continue;
        }
        current = run_unfused(frame, current, &ops[i..i + 1])?;
        i += 1;
    }
    Some(current)
}

fn run_unfused(frame: &mut Frame<'static>, picture: Picture, ops: &[FxOp]) -> Option<Picture> {
    run_steps(frame, picture, ops.iter().flat_map(steps))
}

fn pack_step_uniforms(code: u32, w: u32, h: u32, i1: [u32; 4], p: &[f32; 24]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(128);
    for value in [code, w, h, 0].iter().chain(&i1) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for value in p {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Upload packed 1D tone LUTs through `frame.image_kept` so static grading chains keep their
/// 1025-sample LUT texture resident in GPU VRAM instead of re-uploading every frame.
fn kept_lut_picture(frame: &mut Frame<'static>, ops: &[PixelOp]) -> Option<Picture> {
    let (w, h, px) = fusion::pack_luts(ops)?;
    let mut hasher = DefaultHasher::new();
    w.hash(&mut hasher);
    h.hash(&mut hasher);
    for &v in &px {
        v.to_bits().hash(&mut hasher);
    }
    let key = format!("kerf-fx:lut1d:{w}x{h}:{:016x}", hasher.finish());
    Some(frame.image_kept(&key, || kerf_draw::Image::from_px(w, h, px)))
}

/// Bit-exact structural + parameter fingerprint of a `PipelineStage` list used as a collision-free
/// LRU cache key for `egraph::optimize_pipeline`.
fn stages_fingerprint(stages: &[PipelineStage]) -> Vec<u32> {
    let mut words = Vec::with_capacity(stages.len() * 16);
    words.push(stages.len() as u32);
    for st in stages {
        match st {
            PipelineStage::Spatial(sp) => {
                words.push(1);
                let mut h = DefaultHasher::new();
                sp.entry().hash(&mut h);
                let eh = h.finish();
                words.push(eh as u32);
                words.push((eh >> 32) as u32);
                for row in spatial::pack_spatial_params(sp, &[]) {
                    for v in row {
                        words.push(v.to_bits());
                    }
                }
            }
            PipelineStage::Pixel(op) => {
                words.push(2);
                let mut h = DefaultHasher::new();
                op.kind().hash(&mut h);
                let kh = h.finish();
                words.push(kh as u32);
                words.push((kh >> 32) as u32);
                for row in fusion::pack_params(std::slice::from_ref(op)) {
                    for v in row {
                        words.push(v.to_bits());
                    }
                }
                if let PixelOp::ToneLut1D { lut } = op {
                    for rgb in lut.samples.iter() {
                        for &v in rgb {
                            words.push(v.to_bits());
                        }
                    }
                }
            }
        }
    }
    words
}

fn transpose_picture(
    frame: &mut Frame<'static>,
    stage: &Stage,
    picture: &Picture,
) -> Option<Picture> {
    let transpose = stage.transpose(frame.gpu())?;
    let (w, h) = (picture.w, picture.h);
    let out = frame.take(h, w);
    let bytes = pack_step_uniforms(0, w, h, [0; 4], &[0.0; 24]);
    frame.dispatch(
        transpose,
        &stage.layout,
        &bytes,
        (&picture.view, &out.view, None),
        (w.div_ceil(16), h.div_ceil(16)),
    );
    Some(out)
}

fn run_steps(
    frame: &mut Frame<'static>,
    picture: Picture,
    step_list: impl IntoIterator<Item = Step>,
) -> Option<Picture> {
    let stage = stage(frame.gpu())?;
    let mut current = picture;
    if current.w == 0 || current.h == 0 {
        return Some(current);
    }
    // Unsharp Mask: the picture its blur started from, kept until the combine.
    let mut original: Option<Picture> = None;
    let mut transposed = false;
    let release_if_not_original =
        |frame: &mut Frame<'static>, original: &Option<Picture>, previous: Picture| {
            if original
                .as_ref()
                .is_none_or(|kept| kept.texture != previous.texture)
            {
                frame.release(previous);
            }
        };
    for step in step_list {
        // (an Unsharp without blur passes, radius 0, combines the original with itself)
        if (step.unsharp_blur || step.combine) && original.is_none() {
            original = Some(current.clone());
        }
        let horizontal_strip = step.run && step.code == OP_BOX && step.i1[2] == 0;
        if horizontal_strip && !transposed {
            let previous = current;
            current = transpose_picture(frame, stage, &previous)?;
            release_if_not_original(frame, &original, previous);
            transposed = true;
        } else if !horizontal_strip && transposed {
            let previous = current;
            current = transpose_picture(frame, stage, &previous)?;
            release_if_not_original(frame, &original, previous);
            transposed = false;
        }
        let (cw, ch) = (current.w, current.h);
        let out = frame.take(cw, ch);
        let (pipeline, i1, groups) = if step.run && step.code == OP_BOX {
            let strip = box_strip_len(step.i1[0], ch);
            (
                stage.box_strip(frame.gpu())?,
                [step.i1[0], step.i1[1], strip, 0],
                (cw.div_ceil(64), ch.div_ceil(strip)),
            )
        } else {
            (
                stage.px(frame.gpu())?,
                step.i1,
                (cw.div_ceil(16), ch.div_ceil(16)),
            )
        };
        let bytes = pack_step_uniforms(step.code, cw, ch, i1, &step.p);
        let aux = original
            .as_ref()
            .filter(|_| step.combine)
            .map(|picture| &picture.view);
        frame.dispatch(
            pipeline,
            &stage.layout,
            &bytes,
            (&current.view, &out.view, aux),
            groups,
        );
        let previous = std::mem::replace(&mut current, out);
        // The kept original stays out of the frame's free pictures.
        release_if_not_original(frame, &original, previous);
        if step.combine
            && let Some(kept) = original.take()
        {
            frame.release(kept);
        }
    }
    if transposed {
        let previous = current;
        current = transpose_picture(frame, stage, &previous)?;
        release_if_not_original(frame, &original, previous);
    }
    Some(current)
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
