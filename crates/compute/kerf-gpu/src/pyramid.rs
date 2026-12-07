//! Multi-resolution Dual Kawase blur/glow pyramid (`O(N)` bandwidth independent of blur radius)
//! and SVD low-rank 2D PSF decomposition (`K ≈ Σ_{i=1}^k σ_i u_i v_i^T`, `k ∈ {1, 2, 3}`, reducing
//! non-separable 2D optical bokeh convolution from `O(r^2)` to `O(k r)`).
//!
//! All passes preserve DC energy (`Σ w_i = 1.0`) and premultiplied linear RGBA invariance.

use super::*;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct PyramidUniforms {
    a: [u32; 4],
    p: [f32; 4],
    q: [f32; 4],
}

/// Parameters for physically-based multiscale anamorphic HDR optical bloom (`stylize.bloom@1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BloomSpec {
    /// Linear Rec.709 luminance threshold above which highlights emit bloom.
    pub threshold: f32,
    /// Soft-knee transition half-width around `threshold`.
    pub knee: f32,
    /// Additive bloom gain.
    pub intensity: f32,
    /// Base optical spread in working pixels.
    pub radius: f32,
    /// Multi-octave fractional-diffusion veiling-glare decay (`0..0.95`).
    pub scatter: f32,
    /// Horizontal anamorphic cinema lens streak factor (`0..1`).
    pub anamorphic: f32,
    /// Linear RGB chromatic bloom tint.
    pub tint: [f32; 3],
}

/// Shared octave count and anisotropic `(dx, dy)` Dual-Kawase offsets for [`BloomSpec`] on `w × h`.
/// Keeps per-level tap spacing near the Nyquist overlap limit (`delta <= 1.1`) so isolated HDR
/// specular glints bloom into smooth continuous halos without separated diamond-lattice artifacts.
pub fn bloom_schedule(radius: f32, anamorphic: f32, w: u32, h: u32) -> (usize, f32, f32) {
    if !radius.is_finite() || radius <= 0.25 || w < 2 || h < 2 {
        return (0, 0.0, 0.0);
    }
    let min_dim = w.min(h);
    let max_levels = (31 - min_dim.leading_zeros()).clamp(1, 7) as usize;
    let ideal = (radius.max(1.0).log2() + 0.5).round().max(1.0) as usize;
    let levels = ideal.clamp(2.min(max_levels), max_levels);
    let base_span = (1u32 << levels) as f32;
    let delta = (radius / base_span * 1.1).clamp(0.5, 1.1);
    let anam = anamorphic.clamp(0.0, 1.0);
    let dx = delta * (1.0 + 1.4 * anam);
    let dy = (delta * (1.0 - 0.55 * anam)).max(0.35);
    (levels, dx, dy)
}

/// Lazy-compiled GPU pipelines for `pyramid.wgsl`.
pub(crate) struct Kernels {
    layout: wgpu::BindGroupLayout,
    kawase_bilinear: wgpu::ComputePipeline,
    kawase_down: wgpu::ComputePipeline,
    kawase_up: wgpu::ComputePipeline,
    glow_extract: wgpu::ComputePipeline,
    glow_combine: wgpu::ComputePipeline,
    psf_conv_h: wgpu::ComputePipeline,
    psf_conv_v_accum: wgpu::ComputePipeline,
    dummy_weights: wgpu::Buffer,
}

impl Kernels {
    fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("kerf-pyramid"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1),
                storage_entry(2, WORKING_FORMAT),
                texture_entry(3),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("kerf-pyramid"),
            source: wgpu::ShaderSource::Wgsl(include_str!("pyramid.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("kerf-pyramid"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let make = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let dummy_weights = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("kerf-pyramid-dummy-weights"),
            contents: bytemuck::cast_slice(&[1.0f32]),
            usage: wgpu::BufferUsages::STORAGE,
        });
        Self {
            layout,
            kawase_bilinear: make("kawase_bilinear"),
            kawase_down: make("kawase_down"),
            kawase_up: make("kawase_up"),
            glow_extract: make("kawase_glow_extract"),
            glow_combine: make("kawase_glow_combine"),
            psf_conv_h: make("psf_conv_h"),
            psf_conv_v_accum: make("psf_conv_v_accum"),
            dummy_weights,
        }
    }
}

impl Gpu {
    pub(crate) fn pyramid_kernels(&self) -> Option<&Kernels> {
        self.pyramid
            .get_or_init(|| match self.build(Kernels::new) {
                Ok(built) => Some(built),
                Err(error) => {
                    eprintln!("kerf-gpu: pyramid kernels did not build: {error}");
                    None
                }
            })
            .as_ref()
    }
}

/// Variance-matched Dual Kawase pyramid schedule `(levels, offset_delta)` targeting Gaussian
/// standard deviation `sigma` (in full-resolution pixels) on a `w × h` picture.
///
/// Matches `\sigma_{\text{eff}}^2 = \sum_{i=0}^{L-1} 4^i \cdot \frac{35}{6}\,\delta^2 = \sigma^2`,
/// yielding continuous offset `delta` without level-popping across animated blur radii.
pub fn kawase_schedule(sigma: f32, w: u32, h: u32) -> (usize, f32) {
    if !sigma.is_finite() || sigma <= 0.25 || w < 2 || h < 2 {
        return (0, 0.0);
    }
    let min_dim = w.min(h);
    let max_levels = (31 - min_dim.leading_zeros()).clamp(1, 7) as usize;
    let ideal = (0.5 * (1.0 + (18.0 / 35.0) * sigma * sigma).log2())
        .round()
        .clamp(1.0, max_levels as f32) as usize;
    let s2 = f64::from(sigma) * f64::from(sigma);
    let delta = if ideal == 1 {
        (s2 * 6.0 / 35.0).sqrt()
    } else {
        // Level 0 uses exact 1-tap bilinear down + up (`var = 0.5`), and inner levels `1..ideal`
        // run 5-tap down + 8-tap tent up (`var = (35/6) * delta^2 * (4^L - 4) / 3`).
        let pow4 = (1u64 << (2 * ideal)) as f64;
        ((s2 - 0.5).max(0.25) * 18.0 / (35.0 * (pow4 - 4.0))).sqrt()
    };
    (ideal, (delta as f32).clamp(0.35, 3.0))
}

/// Low-rank separable SVD approximation of a 2D optical PSF kernel:
/// `K ≈ Σ_{i=1}^k σ_i u_i v_i^T` (`k ∈ {1, 2, 3}`), normalized so the reconstructed 2D PSF sums
/// strictly to `1.0` (exact DC energy preservation and premultiplied alpha invariance).
#[derive(Clone, Debug)]
pub struct LowRankPsf {
    pub width: usize,
    pub height: usize,
    /// `(sigma_i, u_i (len height), v_i (len width))`
    pub components: Vec<(f32, Vec<f32>, Vec<f32>)>,
    /// Fraction of squared Frobenius norm captured by the rank-`k` truncation (`∈ [0, 1]`).
    pub energy_captured: f32,
}

impl LowRankPsf {
    /// Decompose a row-major `width × height` 2D PSF kernel into its optimal rank-`k` (`1..=3`)
    /// separable SVD representation using exact symmetric Jacobi eigendecomposition of `K^T K`
    /// (or `K K^T` when `height < width`), followed by exact DC energy normalization.
    #[cfg(test)]
    pub fn decompose(kernel: &[f32], width: usize, height: usize, rank: usize) -> Option<Self> {
        if width == 0 || height == 0 || kernel.len() != width * height {
            return None;
        }
        let k = rank.clamp(1, 3).min(width).min(height);
        let total_energy: f64 = kernel.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
        if total_energy <= 1e-18 {
            return None;
        }

        // Compute eigendecomposition of the smaller Gram matrix (`W×W` or `H×H`).
        let mut raw_components: Vec<(f64, Vec<f64>, Vec<f64>)> = Vec::with_capacity(k);
        let mut captured = 0.0f64;

        if width <= height {
            let mut gram = vec![0.0f64; width * width];
            for r in 0..height {
                let row = &kernel[r * width..(r + 1) * width];
                for i in 0..width {
                    let ri = f64::from(row[i]);
                    if ri == 0.0 {
                        continue;
                    }
                    for j in i..width {
                        gram[i * width + j] += ri * f64::from(row[j]);
                    }
                }
            }
            for i in 0..width {
                for j in 0..i {
                    gram[i * width + j] = gram[j * width + i];
                }
            }
            let (evals, evecs) = jacobi_symmetric_eigen(&mut gram, width);
            let mut order: Vec<usize> = (0..width).collect();
            order.sort_by(|&a, &b| evals[b].total_cmp(&evals[a]));
            for &idx in order.iter().take(k) {
                let lam = evals[idx];
                if lam <= 1e-16 * total_energy {
                    break;
                }
                let sigma = lam.sqrt();
                let v: Vec<f64> = (0..width).map(|r| evecs[r * width + idx]).collect();
                let mut u = vec![0.0f64; height];
                for y in 0..height {
                    let mut sum = 0.0f64;
                    let row = &kernel[y * width..(y + 1) * width];
                    for x in 0..width {
                        sum += f64::from(row[x]) * v[x];
                    }
                    u[y] = sum / sigma;
                }
                captured += lam;
                raw_components.push((sigma, u, v));
            }
        } else {
            let mut gram = vec![0.0f64; height * height];
            for i in 0..height {
                let row_i = &kernel[i * width..(i + 1) * width];
                for j in i..height {
                    let row_j = &kernel[j * width..(j + 1) * width];
                    let mut dot = 0.0f64;
                    for x in 0..width {
                        dot += f64::from(row_i[x]) * f64::from(row_j[x]);
                    }
                    gram[i * height + j] = dot;
                    gram[j * height + i] = dot;
                }
            }
            let (evals, evecs) = jacobi_symmetric_eigen(&mut gram, height);
            let mut order: Vec<usize> = (0..height).collect();
            order.sort_by(|&a, &b| evals[b].total_cmp(&evals[a]));
            for &idx in order.iter().take(k) {
                let lam = evals[idx];
                if lam <= 1e-16 * total_energy {
                    break;
                }
                let sigma = lam.sqrt();
                let u: Vec<f64> = (0..height).map(|r| evecs[r * height + idx]).collect();
                let mut v = vec![0.0f64; width];
                for x in 0..width {
                    let mut sum = 0.0f64;
                    for y in 0..height {
                        sum += f64::from(kernel[y * width + x]) * u[y];
                    }
                    v[x] = sum / sigma;
                }
                captured += lam;
                raw_components.push((sigma, u, v));
            }
        }

        if raw_components.is_empty() {
            return None;
        }

        // Normalize exact DC gain `Σ_i σ_i (Σ u_i)(Σ v_i) = 1.0` so constant images & premultiplied
        // alpha are invariant under low-rank convolution.
        let dc_gain: f64 = raw_components
            .iter()
            .map(|(s, u, v)| {
                let su: f64 = u.iter().sum();
                let sv: f64 = v.iter().sum();
                s * su * sv
            })
            .sum();
        let norm = if dc_gain.abs() > 1e-9 {
            1.0 / dc_gain
        } else {
            1.0
        };

        let components = raw_components
            .into_iter()
            .map(|(s, u, v)| {
                (
                    (s * norm) as f32,
                    u.into_iter().map(|x| x as f32).collect(),
                    v.into_iter().map(|x| x as f32).collect(),
                )
            })
            .collect();

        Some(Self {
            width,
            height,
            components,
            energy_captured: (captured / total_energy).clamp(0.0, 1.0) as f32,
        })
    }

    /// Reconstruct the dense `width × height` 2D kernel represented by this rank-`k` SVD.
    pub fn reconstruct(&self) -> Vec<f32> {
        let mut out = vec![0.0f32; self.width * self.height];
        for (sigma, u, v) in &self.components {
            for y in 0..self.height {
                let su = sigma * u[y];
                for x in 0..self.width {
                    out[y * self.width + x] += su * v[x];
                }
            }
        }
        out
    }

    /// Exact DC sum of the reconstructed 2D PSF (`Σ_{x,y} K_hat(x, y)`).
    #[cfg(test)]
    pub fn dc_sum(&self) -> f32 {
        self.components
            .iter()
            .map(|(s, u, v)| s * u.iter().sum::<f32>() * v.iter().sum::<f32>())
            .sum()
    }
}

/// Classical cyclic Jacobi eigendecomposition for a symmetric `n × n` matrix `a` (row-major).
/// Returns `(eigenvalues, eigenvectors)` where column `j` of `eigenvectors` is eigenvector `j`.
#[cfg(test)]
fn jacobi_symmetric_eigen(a: &mut [f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut v = vec![0.0f64; n * n];
    for i in 0..n {
        v[i * n + i] = 1.0;
    }
    let max_sweeps = 64;
    for _ in 0..max_sweeps {
        let mut max_off = 0.0f64;
        for p in 0..n {
            for q in (p + 1)..n {
                let apq = a[p * n + q];
                let abs_apq = apq.abs();
                if abs_apq > max_off {
                    max_off = abs_apq;
                }
                if abs_apq <= 1e-15 {
                    continue;
                }
                let app = a[p * n + p];
                let aqq = a[q * n + q];
                let tau = (aqq - app) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;
                a[p * n + p] = app - t * apq;
                a[q * n + q] = aqq + t * apq;
                a[p * n + q] = 0.0;
                a[q * n + p] = 0.0;
                for r in 0..n {
                    if r == p || r == q {
                        continue;
                    }
                    let arp = a[r * n + p];
                    let arq = a[r * n + q];
                    let nrp = c * arp - s * arq;
                    let nrq = s * arp + c * arq;
                    a[r * n + p] = nrp;
                    a[p * n + r] = nrp;
                    a[r * n + q] = nrq;
                    a[q * n + r] = nrq;
                }
                for r in 0..n {
                    let vrp = v[r * n + p];
                    let vrq = v[r * n + q];
                    v[r * n + p] = c * vrp - s * vrq;
                    v[r * n + q] = s * vrp + c * vrq;
                }
            }
        }
        if max_off <= 1e-13 {
            break;
        }
    }
    let evals = (0..n).map(|i| a[i * n + i]).collect();
    (evals, v)
}

/// Generate a normalized 2D rotated anamorphic elliptical bokeh PSF with optional bright aperture
/// ring (`edge_ring ∈ [0, 1]`). Returns `(row_major_weights, width, height)`.
#[cfg(test)]
pub fn anamorphic_bokeh_psf(
    radius_x: f32,
    radius_y: f32,
    angle_rad: f32,
    edge_ring: f32,
) -> (Vec<f32>, usize, usize) {
    let rx = radius_x.max(1.0);
    let ry = radius_y.max(1.0);
    let (ca, sa) = (angle_rad.cos(), angle_rad.sin());
    let bound_x = ((rx * ca).hypot(ry * sa)).ceil() as usize + 1;
    let bound_y = ((rx * sa).hypot(ry * ca)).ceil() as usize + 1;
    let w = 2 * bound_x + 1;
    let h = 2 * bound_y + 1;
    let mut k = vec![0.0f32; w * h];
    let mut sum = 0.0f64;
    let ring = edge_ring.clamp(0.0, 1.0);
    for y in 0..h {
        let dy = y as f32 - bound_y as f32;
        for x in 0..w {
            let dx = x as f32 - bound_x as f32;
            let lx = (dx * ca + dy * sa) / rx;
            let ly = (-dx * sa + dy * ca) / ry;
            let r = lx.hypot(ly);
            let cov = (1.0 - r).mul_add(rx.min(ry), 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                // Smooth radial ring emphasis typical of cinema anamorphic spherical aberration.
                let profile = 1.0 + ring * (r * r * 1.5);
                let val = cov * profile;
                k[y * w + x] = val;
                sum += f64::from(val);
            }
        }
    }
    if sum > 0.0 {
        let inv = (1.0 / sum) as f32;
        for v in &mut k {
            *v *= inv;
        }
    }
    (k, w, h)
}

/// Generate a normalized 2D regular polygonal aperture bokeh PSF (e.g. `blades = 6` hexagonal or
/// `blades = 8` octagonal cinema iris).
#[cfg(test)]
pub fn polygonal_bokeh_psf(radius: f32, blades: usize, angle_rad: f32) -> (Vec<f32>, usize, usize) {
    let r = radius.max(1.0);
    let n = blades.max(3) as f32;
    let bound = r.ceil() as usize + 1;
    let size = 2 * bound + 1;
    let mut k = vec![0.0f32; size * size];
    let mut sum = 0.0f64;
    let sector = std::f32::consts::TAU / n;
    let apothem = r * (sector * 0.5).cos();
    for y in 0..size {
        let dy = y as f32 - bound as f32;
        for x in 0..size {
            let dx = x as f32 - bound as f32;
            let mut max_proj = f32::NEG_INFINITY;
            for b in 0..blades.max(3) {
                let theta = angle_rad + b as f32 * sector;
                let proj = dx * theta.cos() + dy * theta.sin();
                max_proj = max_proj.max(proj);
            }
            let cov = (apothem - max_proj + 0.5).clamp(0.0, 1.0);
            if cov > 0.0 {
                k[y * size + x] = cov;
                sum += f64::from(cov);
            }
        }
    }
    if sum > 0.0 {
        let inv = (1.0 / sum) as f32;
        for v in &mut k {
            *v *= inv;
        }
    }
    (k, size, size)
}

impl Frame<'_> {
    fn dispatch_pyramid(
        &mut self,
        pipeline: &wgpu::ComputePipeline,
        uniforms: &PyramidUniforms,
        src: &wgpu::TextureView,
        dst: &Picture,
        aux: Option<&wgpu::TextureView>,
        weights: Option<&wgpu::Buffer>,
    ) -> Option<()> {
        let kernels = self.gpu.pyramid_kernels()?;
        let uniform_buf = self
            .gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("kerf-pyramid-u"),
                contents: bytemuck::bytes_of(uniforms),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let aux_view = aux.unwrap_or(&self.gpu.dummy);
        let weight_buf = weights.unwrap_or(&kernels.dummy_weights);
        let group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kerf-pyramid"),
                layout: &kernels.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(src),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&dst.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(aux_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: weight_buf.as_entire_binding(),
                    },
                ],
            });
        let mut pass = self
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(dst.w.div_ceil(16), dst.h.div_ceil(16), 1);
        Some(())
    }

    /// Multi-resolution Dual Kawase blur targeting Gaussian standard deviation `sigma` (in pixels)
    /// with variance-matched level schedule (`\sigma_{\text{eff}}^2 = \sum \sigma_i^2`).
    ///
    /// Executes in `O(N)` total bandwidth independent of blur radius while preserving exact DC
    /// energy (`Σ w_i = 1.0`) and premultiplied linear alpha invariance.
    pub fn dual_kawase_blur(
        &mut self,
        picture: Picture,
        sigma: f32,
        repeat_edge: bool,
    ) -> Option<Picture> {
        let (levels, delta) = kawase_schedule(sigma, picture.w, picture.h);
        if levels == 0 {
            return Some(picture);
        }
        let kernels = self.gpu.pyramid_kernels()?;
        let bilinear_pipe = kernels.kawase_bilinear.clone();
        let down_pipe = kernels.kawase_down.clone();
        let up_pipe = kernels.kawase_up.clone();
        let mut sizes: Vec<(u32, u32)> = Vec::with_capacity(levels + 1);
        sizes.push((picture.w, picture.h));
        let mut cur = picture;
        for level in 0..levels {
            let (sw, sh) = (cur.w, cur.h);
            let (dw, dh) = ((sw / 2).max(1), (sh / 2).max(1));
            sizes.push((dw, dh));
            let next = self.take(dw, dh);
            let uniforms = PyramidUniforms {
                a: [u32::from(repeat_edge), 0, 0, 0],
                p: [delta, 0.0, sw as f32 / dw as f32, sh as f32 / dh as f32],
                q: [0.0; 4],
            };
            // For multi-level pyramids (`levels >= 2`), level 0 uses the 4-fetch bilinear pass to
            // avoid 20–32 fetches/px at full 4K while inner levels perform full 5/8-tap Kawase.
            let pipe = if levels >= 2 && level == 0 {
                &bilinear_pipe
            } else {
                &down_pipe
            };
            self.dispatch_pyramid(pipe, &uniforms, &cur.view, &next, None, None)?;
            self.release(cur);
            cur = next;
        }
        for level in (0..levels).rev() {
            let (sw, sh) = (cur.w, cur.h);
            let (dw, dh) = sizes[level];
            let next = self.take(dw, dh);
            let uniforms = PyramidUniforms {
                a: [u32::from(repeat_edge), 0, 0, 0],
                p: [delta, 0.0, sw as f32 / dw as f32, sh as f32 / dh as f32],
                q: [0.0; 4],
            };
            let pipe = if levels >= 2 && level == 0 {
                &bilinear_pipe
            } else {
                &up_pipe
            };
            self.dispatch_pyramid(pipe, &uniforms, &cur.view, &next, None, None)?;
            self.release(cur);
            cur = next;
        }
        Some(cur)
    }

    /// Multi-resolution Dual Kawase glow/bloom: soft-knee linear luminance extract ->
    /// `dual_kawase_blur(sigma)` -> linear additive combine (`src + glow * intensity`).
    pub fn dual_kawase_glow(
        &mut self,
        picture: Picture,
        sigma: f32,
        threshold: f32,
        knee: f32,
        intensity: f32,
    ) -> Option<Picture> {
        if intensity <= 0.0 || sigma <= 0.25 {
            return Some(picture);
        }
        let kernels = self.gpu.pyramid_kernels()?;
        let extract_pipe = kernels.glow_extract.clone();
        let combine_pipe = kernels.glow_combine.clone();
        let size = (picture.w, picture.h);
        let extracted = self.take(size.0, size.1);
        let u_ext = PyramidUniforms {
            a: [0; 4],
            p: [threshold, knee.max(1e-4), 0.0, 0.0],
            q: [0.0; 4],
        };
        self.dispatch_pyramid(&extract_pipe, &u_ext, &picture.view, &extracted, None, None)?;
        let blurred = self.dual_kawase_blur(extracted, sigma, false)?;
        let out = self.take(size.0, size.1);
        let u_comb = PyramidUniforms {
            a: [0; 4],
            p: [intensity, 0.0, 0.0, 0.0],
            q: [0.0; 4],
        };
        self.dispatch_pyramid(
            &combine_pipe,
            &u_comb,
            &picture.view,
            &out,
            Some(&blurred.view),
            None,
        )?;
        self.release(blurred);
        self.release(picture);
        Some(out)
    }

    /// Physically-based multiscale anamorphic HDR optical bloom (`stylize.bloom@1`):
    /// soft-knee linear HDR extraction -> Karis (2014) firefly-suppressed mip-0 downsample ->
    /// anisotropic 5-tap Dual-Kawase mip pyramid -> progressive `scatter`-weighted veiling-glare
    /// upsample (dyadic power-law PSF approximation with exact DC preservation) -> tinted additive
    /// combine in premultiplied linear RGBA32F.
    pub fn anamorphic_bloom(&mut self, picture: Picture, spec: BloomSpec) -> Option<Picture> {
        let (levels, dx, dy) = bloom_schedule(spec.radius, spec.anamorphic, picture.w, picture.h);
        if spec.intensity <= 0.0 || levels == 0 {
            return Some(picture);
        }
        let kernels = self.gpu.pyramid_kernels()?;
        let extract_pipe = kernels.glow_extract.clone();
        let down_pipe = kernels.kawase_down.clone();
        let up_pipe = kernels.kawase_up.clone();
        let combine_pipe = kernels.glow_combine.clone();
        let full = (picture.w, picture.h);

        let extracted = self.take(full.0, full.1);
        let u_ext = PyramidUniforms {
            a: [0; 4],
            p: [spec.threshold.max(0.0), spec.knee.max(1e-4), 0.0, 0.0],
            q: [0.0; 4],
        };
        self.dispatch_pyramid(&extract_pipe, &u_ext, &picture.view, &extracted, None, None)?;

        let mut mips: Vec<Picture> = Vec::with_capacity(levels);
        let mut prev_w = full.0;
        let mut prev_h = full.1;
        for level in 0..levels {
            let (dw, dh) = ((prev_w / 2).max(1), (prev_h / 2).max(1));
            let next = self.take(dw, dh);
            let src_view = if level == 0 {
                &extracted.view
            } else {
                &mips[level - 1].view
            };
            let uniforms = PyramidUniforms {
                // Karis inverse-luminance firefly weighting on mip 0.
                a: [0, u32::from(level == 0), 0, 0],
                p: [dx, dy, prev_w as f32 / dw as f32, prev_h as f32 / dh as f32],
                q: [0.0; 4],
            };
            self.dispatch_pyramid(&down_pipe, &uniforms, src_view, &next, None, None)?;
            mips.push(next);
            prev_w = dw;
            prev_h = dh;
        }
        self.release(extracted);

        let scatter = spec.scatter.clamp(0.0, 0.95);
        let mut cur = mips.pop().expect("levels >= 1");
        while let Some(down_lvl) = mips.pop() {
            let (sw, sh) = (cur.w, cur.h);
            let (dw, dh) = (down_lvl.w, down_lvl.h);
            let blended = self.take(dw, dh);
            let uniforms = PyramidUniforms {
                a: [0, 0, 0, 1],
                p: [dx, dy, sw as f32 / dw as f32, sh as f32 / dh as f32],
                q: [scatter, 0.0, 0.0, 0.0],
            };
            self.dispatch_pyramid(
                &up_pipe,
                &uniforms,
                &cur.view,
                &blended,
                Some(&down_lvl.view),
                None,
            )?;
            self.release(cur);
            self.release(down_lvl);
            cur = blended;
        }

        // Upsample mip 0 back to full resolution.
        let glow_full = self.take(full.0, full.1);
        let u_final_up = PyramidUniforms {
            a: [0, 0, 0, 0],
            p: [
                dx,
                dy,
                cur.w as f32 / full.0 as f32,
                cur.h as f32 / full.1 as f32,
            ],
            q: [0.0; 4],
        };
        self.dispatch_pyramid(&up_pipe, &u_final_up, &cur.view, &glow_full, None, None)?;
        self.release(cur);

        let out = self.take(full.0, full.1);
        let u_comb = PyramidUniforms {
            a: [1, 0, 0, 0],
            p: [spec.intensity, 0.0, 0.0, 0.0],
            q: [spec.tint[0], spec.tint[1], spec.tint[2], 1.0],
        };
        self.dispatch_pyramid(
            &combine_pipe,
            &u_comb,
            &picture.view,
            &out,
            Some(&glow_full.view),
            None,
        )?;
        self.release(glow_full);
        self.release(picture);
        Some(out)
    }

    /// Convolve `picture` with an SVD low-rank 2D PSF (`K ≈ Σ_{i=1}^k σ_i u_i v_i^T`, `k ∈ 1..=3`)
    /// using `k` separable 1D horizontal + vertical-accumulate GPU passes (`O(k r)` bandwidth).
    pub fn convolve_low_rank_psf(
        &mut self,
        picture: Picture,
        psf: &LowRankPsf,
        repeat_edge: bool,
    ) -> Option<Picture> {
        if psf.components.is_empty() {
            return Some(picture);
        }
        let kernels = self.gpu.pyramid_kernels()?;
        let h_pipe = kernels.psf_conv_h.clone();
        let v_pipe = kernels.psf_conv_v_accum.clone();
        let size = (picture.w, picture.h);
        let rx = (psf.width / 2) as u32;
        let ry = (psf.height / 2) as u32;
        let mut accum: Option<Picture> = None;

        for (idx, (sigma, u_vec, v_vec)) in psf.components.iter().enumerate() {
            let v_buf = self
                .gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("kerf-psf-v"),
                    contents: bytemuck::cast_slice(v_vec),
                    usage: wgpu::BufferUsages::STORAGE,
                });
            let u_buf = self
                .gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("kerf-psf-u"),
                    contents: bytemuck::cast_slice(u_vec),
                    usage: wgpu::BufferUsages::STORAGE,
                });
            let horiz = self.take(size.0, size.1);
            let uh = PyramidUniforms {
                a: [u32::from(repeat_edge), v_vec.len() as u32, rx, 0],
                p: [1.0, 0.0, 0.0, 0.0],
                q: [0.0; 4],
            };
            self.dispatch_pyramid(&h_pipe, &uh, &picture.view, &horiz, None, Some(&v_buf))?;

            let next_acc = self.take(size.0, size.1);
            let uv = PyramidUniforms {
                a: [
                    u32::from(repeat_edge),
                    u_vec.len() as u32,
                    ry,
                    u32::from(idx > 0),
                ],
                p: [*sigma, 0.0, 0.0, 0.0],
                q: [0.0; 4],
            };
            let prev_view = accum.as_ref().map(|p| p.view.clone());
            self.dispatch_pyramid(
                &v_pipe,
                &uv,
                &horiz.view,
                &next_acc,
                prev_view.as_ref(),
                Some(&u_buf),
            )?;
            self.release(horiz);
            if let Some(old) = accum.replace(next_acc) {
                self.release(old);
            }
        }
        self.release(picture);
        accum
    }
}

// ------------------------------------------------------------------------- CPU references

#[inline(always)]
fn load_cpu(img: &Image, x: i32, y: i32, repeat_edge: bool) -> [f32; 4] {
    let (w, h) = (img.w as i32, img.h as i32);
    let (ix, iy) = if repeat_edge {
        (x.clamp(0, w - 1), y.clamp(0, h - 1))
    } else if x < 0 || y < 0 || x >= w || y >= h {
        return [0.0; 4];
    } else {
        (x, y)
    };
    let at = (iy as usize * img.w + ix as usize) * 4;
    [img.px[at], img.px[at + 1], img.px[at + 2], img.px[at + 3]]
}

#[inline(always)]
fn sample_cpu(img: &Image, x: f32, y: f32, repeat_edge: bool) -> [f32; 4] {
    let mut fx = x - 0.5;
    let mut fy = y - 0.5;
    if repeat_edge {
        fx = fx.clamp(0.0, (img.w - 1) as f32);
        fy = fy.clamp(0.0, (img.h - 1) as f32);
    }
    let x0 = fx.floor();
    let y0 = fy.floor();
    let tx = fx - x0;
    let ty = fy - y0;
    let (ix, iy) = (x0 as i32, y0 as i32);
    let (w, h) = (img.w as i32, img.h as i32);
    if ix >= 0 && iy >= 0 && ix + 1 < w && iy + 1 < h {
        let px = &img.px;
        let stride = img.w * 4;
        let i00 = iy as usize * stride + ix as usize * 4;
        let i01 = i00 + 4;
        let i10 = i00 + stride;
        let i11 = i10 + 4;
        return std::array::from_fn(|k| {
            let a = px[i00 + k];
            let b = px[i01 + k];
            let c = px[i10 + k];
            let d = px[i11 + k];
            let top = a + (b - a) * tx;
            let bot = c + (d - c) * tx;
            top + (bot - top) * ty
        });
    }
    let a = load_cpu(img, ix, iy, repeat_edge);
    let b = load_cpu(img, ix + 1, iy, repeat_edge);
    let c = load_cpu(img, ix, iy + 1, repeat_edge);
    let d = load_cpu(img, ix + 1, iy + 1, repeat_edge);
    std::array::from_fn(|k| {
        let top = a[k] + (b[k] - a[k]) * tx;
        let bot = c[k] + (d[k] - c[k]) * tx;
        top + (bot - top) * ty
    })
}

/// Minimum pixel count before fanning a pyramid pass out across Rayon threads, avoiding
/// cross-core synchronization overhead on small mip levels.
const PYRAMID_PAR_MIN_PIXELS: usize = 32_768;

/// Process `px` (`dw × dh` RGBA f32) row-by-row, parallelizing coarse row bands only when the
/// buffer is large enough to amortize Rayon synchronization.
fn for_each_row_band<F>(px: &mut [f32], dw: usize, dh: usize, f: F)
where
    F: Fn(usize, &mut [f32]) + Sync + Send,
{
    use rayon::prelude::*;

    let row_stride = dw * 4;
    if dw * dh < PYRAMID_PAR_MIN_PIXELS {
        for (y, row) in px.chunks_exact_mut(row_stride).enumerate() {
            f(y, row);
        }
    } else {
        let rows_per_band = (dh / 64).clamp(4, 32);
        let band_stride = row_stride * rows_per_band;
        px.par_chunks_mut(band_stride)
            .enumerate()
            .for_each(|(band_idx, band)| {
                let y0 = band_idx * rows_per_band;
                for (dy, row) in band.chunks_exact_mut(row_stride).enumerate() {
                    f(y0 + dy, row);
                }
            });
    }
}

/// CPU reference matching [`Frame::dual_kawase_blur`] tap-for-tap.
#[cfg(test)]
pub fn dual_kawase_blur_cpu(img: &Image, sigma: f32, repeat_edge: bool) -> Image {
    let (levels, delta) = kawase_schedule(sigma, img.w as u32, img.h as u32);
    if levels == 0 {
        return img.clone();
    }
    let mut sizes = Vec::with_capacity(levels + 1);
    sizes.push((img.w, img.h));
    let mut cur = img.clone();
    for level in 0..levels {
        let (sw, sh) = (cur.w, cur.h);
        let (dw, dh) = ((sw / 2).max(1), (sh / 2).max(1));
        sizes.push((dw, dh));
        let (sx, sy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
        let mut next = Image::new(dw, dh);
        let fast_bilinear = levels >= 2 && level == 0;
        for_each_row_band(&mut next.px, dw, dh, |y, row| {
            let v = (y as f32 + 0.5) * sy;
            for x in 0..dw {
                let u = (x as f32 + 0.5) * sx;
                let at = x * 4;
                if fast_bilinear {
                    let s = sample_cpu(&cur, u, v, repeat_edge);
                    row[at..at + 4].copy_from_slice(&s);
                } else {
                    let c = sample_cpu(&cur, u, v, repeat_edge);
                    let d0 = sample_cpu(&cur, u - delta, v - delta, repeat_edge);
                    let d1 = sample_cpu(&cur, u + delta, v - delta, repeat_edge);
                    let d2 = sample_cpu(&cur, u - delta, v + delta, repeat_edge);
                    let d3 = sample_cpu(&cur, u + delta, v + delta, repeat_edge);
                    for k in 0..4 {
                        row[at + k] = c[k] * 0.5 + (d0[k] + d1[k] + d2[k] + d3[k]) * 0.125;
                    }
                }
            }
        });
        cur = next;
    }
    for level in (0..levels).rev() {
        let (sw, sh) = (cur.w, cur.h);
        let (dw, dh) = sizes[level];
        let (sx, sy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
        let mut next = Image::new(dw, dh);
        let fast_bilinear = levels >= 2 && level == 0;
        for_each_row_band(&mut next.px, dw, dh, |y, row| {
            let v = (y as f32 + 0.5) * sy;
            for x in 0..dw {
                let u = (x as f32 + 0.5) * sx;
                let at = x * 4;
                if fast_bilinear {
                    let s = sample_cpu(&cur, u, v, repeat_edge);
                    row[at..at + 4].copy_from_slice(&s);
                } else {
                    let a0 = sample_cpu(&cur, u - 2.0 * delta, v, repeat_edge);
                    let a1 = sample_cpu(&cur, u + 2.0 * delta, v, repeat_edge);
                    let a2 = sample_cpu(&cur, u, v - 2.0 * delta, repeat_edge);
                    let a3 = sample_cpu(&cur, u, v + 2.0 * delta, repeat_edge);
                    let d0 = sample_cpu(&cur, u - delta, v - delta, repeat_edge);
                    let d1 = sample_cpu(&cur, u + delta, v - delta, repeat_edge);
                    let d2 = sample_cpu(&cur, u - delta, v + delta, repeat_edge);
                    let d3 = sample_cpu(&cur, u + delta, v + delta, repeat_edge);
                    for k in 0..4 {
                        row[at + k] = (a0[k] + a1[k] + a2[k] + a3[k]) * (1.0 / 12.0)
                            + (d0[k] + d1[k] + d2[k] + d3[k]) * (1.0 / 6.0);
                    }
                }
            }
        });
        cur = next;
    }
    cur
}

/// CPU reference matching [`Frame::convolve_low_rank_psf`].
#[cfg(test)]
pub fn convolve_low_rank_psf_cpu(img: &Image, psf: &LowRankPsf, repeat_edge: bool) -> Image {
    let (w, h) = (img.w, img.h);
    let mut out = Image::new(w, h);
    let rx = (psf.width / 2) as i32;
    let ry = (psf.height / 2) as i32;
    let mut horiz = Image::new(w, h);
    for (sigma, u_vec, v_vec) in &psf.components {
        for_each_row_band(&mut horiz.px, w, h, |y, row| {
            for x in 0..w {
                let mut acc = [0.0f32; 4];
                for (k, &wt) in v_vec.iter().enumerate() {
                    if wt != 0.0 {
                        let p = load_cpu(img, x as i32 + k as i32 - rx, y as i32, repeat_edge);
                        for c in 0..4 {
                            acc[c] += p[c] * wt;
                        }
                    }
                }
                let at = x * 4;
                row[at..at + 4].copy_from_slice(&acc);
            }
        });
        for_each_row_band(&mut out.px, w, h, |y, row| {
            for x in 0..w {
                let mut acc = [0.0f32; 4];
                for (k, &wt) in u_vec.iter().enumerate() {
                    if wt != 0.0 {
                        let p = load_cpu(&horiz, x as i32, y as i32 + k as i32 - ry, repeat_edge);
                        for c in 0..4 {
                            acc[c] += p[c] * wt;
                        }
                    }
                }
                let at = x * 4;
                for c in 0..4 {
                    row[at + c] += acc[c] * sigma;
                }
            }
        });
    }
    out
}

/// Direct dense 2D PSF convolution on CPU (ground truth for validating SVD low-rank fidelity).
#[cfg(test)]
pub fn convolve_2d_psf_cpu(
    img: &Image,
    kernel: &[f32],
    kw: usize,
    kh: usize,
    repeat_edge: bool,
) -> Image {
    let (w, h) = (img.w, img.h);
    let mut out = Image::new(w, h);
    let rx = (kw / 2) as i32;
    let ry = (kh / 2) as i32;
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0.0f32; 4];
            for ky in 0..kh {
                for kx in 0..kw {
                    let wt = kernel[ky * kw + kx];
                    if wt != 0.0 {
                        let p = load_cpu(
                            img,
                            x as i32 + kx as i32 - rx,
                            y as i32 + ky as i32 - ry,
                            repeat_edge,
                        );
                        for c in 0..4 {
                            acc[c] += p[c] * wt;
                        }
                    }
                }
            }
            let at = (y * w + x) * 4;
            out.px[at..at + 4].copy_from_slice(&acc);
        }
    }
    out
}

/// CPU reference matching [`Frame::anamorphic_bloom`] tap-for-tap.
pub fn anamorphic_bloom_cpu(img: &Image, spec: BloomSpec) -> Image {
    let (levels, dx, dy) = bloom_schedule(spec.radius, spec.anamorphic, img.w as u32, img.h as u32);
    if spec.intensity <= 0.0 || levels == 0 {
        return img.clone();
    }
    let (w, h) = (img.w, img.h);
    let threshold = spec.threshold.max(0.0);
    let knee = spec.knee.max(1e-4);

    // Stage 1: soft-knee linear HDR luminance extraction.
    let mut extracted = Image::new(w, h);
    let full_row = w * 4;
    for_each_row_band(&mut extracted.px, w, h, |y, dst_row| {
        let src_row = &img.px[y * full_row..(y + 1) * full_row];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            if src_px[3] <= 1e-6 {
                continue;
            }
            let inv_a = 1.0 / src_px[3];
            let luma = (0.2126 * src_px[0] * inv_a
                + 0.7152 * src_px[1] * inv_a
                + 0.0722 * src_px[2] * inv_a)
                .max(0.0);
            let soft = (luma - threshold + knee).clamp(0.0, 2.0 * knee);
            let contrib = (luma - threshold).max(0.0) + (soft * soft) / (4.0 * knee);
            let scale = if luma > 1e-6 { contrib / luma } else { 0.0 };
            dst_px[0] = src_px[0] * scale;
            dst_px[1] = src_px[1] * scale;
            dst_px[2] = src_px[2] * scale;
            dst_px[3] = src_px[3] * scale.min(1.0);
        }
    });

    let karis_w = |c: [f32; 4]| -> f32 {
        let luma = (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]).max(0.0);
        1.0 / (1.0 + luma)
    };

    // Stage 2 & 3: anisotropic Dual-Kawase downsample chain with Karis weighting on mip 0.
    let mut mips: Vec<Image> = Vec::with_capacity(levels);
    for level in 0..levels {
        let src = if level == 0 {
            &extracted
        } else {
            &mips[level - 1]
        };
        let (sw, sh) = (src.w, src.h);
        let (dw, dh) = ((sw / 2).max(1), (sh / 2).max(1));
        let (sx, sy) = (sw as f32 / dw as f32, sh as f32 / dh as f32);
        let mut next = Image::new(dw, dh);
        let use_karis = level == 0;
        for_each_row_band(&mut next.px, dw, dh, |y, row| {
            let v = (y as f32 + 0.5) * sy;
            for x in 0..dw {
                let u = (x as f32 + 0.5) * sx;
                let s0 = sample_cpu(src, u, v, false);
                let s1 = sample_cpu(src, u - dx, v - dy, false);
                let s2 = sample_cpu(src, u + dx, v - dy, false);
                let s3 = sample_cpu(src, u - dx, v + dy, false);
                let s4 = sample_cpu(src, u + dx, v + dy, false);
                let at = x * 4;
                if use_karis {
                    let w0 = 0.5 * karis_w(s0);
                    let w1 = 0.125 * karis_w(s1);
                    let w2 = 0.125 * karis_w(s2);
                    let w3 = 0.125 * karis_w(s3);
                    let w4 = 0.125 * karis_w(s4);
                    let inv = 1.0 / (w0 + w1 + w2 + w3 + w4).max(1e-6);
                    for k in 0..4 {
                        row[at + k] =
                            (s0[k] * w0 + s1[k] * w1 + s2[k] * w2 + s3[k] * w3 + s4[k] * w4) * inv;
                    }
                } else {
                    for k in 0..4 {
                        row[at + k] = s0[k] * 0.5 + (s1[k] + s2[k] + s3[k] + s4[k]) * 0.125;
                    }
                }
            }
        });
        mips.push(next);
    }

    let kawase_up_aniso =
        |src: &Image, dw: usize, dh: usize, prev: &Image, scatter: f32| -> Image {
            let (sx, sy) = (src.w as f32 / dw as f32, src.h as f32 / dh as f32);
            let mut next = Image::new(dw, dh);
            let row_stride = dw * 4;
            let inv_scale = 1.0 / (1.0 + scatter);
            for_each_row_band(&mut next.px, dw, dh, |y, row| {
                let v = (y as f32 + 0.5) * sy;
                let prev_row = &prev.px[y * row_stride..(y + 1) * row_stride];
                for x in 0..dw {
                    let u = (x as f32 + 0.5) * sx;
                    let a0 = sample_cpu(src, u - 2.0 * dx, v, false);
                    let a1 = sample_cpu(src, u + 2.0 * dx, v, false);
                    let a2 = sample_cpu(src, u, v - 2.0 * dy, false);
                    let a3 = sample_cpu(src, u, v + 2.0 * dy, false);
                    let d0 = sample_cpu(src, u - dx, v - dy, false);
                    let d1 = sample_cpu(src, u + dx, v - dy, false);
                    let d2 = sample_cpu(src, u - dx, v + dy, false);
                    let d3 = sample_cpu(src, u + dx, v + dy, false);
                    let at = x * 4;
                    for k in 0..4 {
                        let acc = (a0[k] + a1[k] + a2[k] + a3[k]) * (1.0 / 12.0)
                            + (d0[k] + d1[k] + d2[k] + d3[k]) * (1.0 / 6.0);
                        row[at + k] = (prev_row[at + k] + acc * scatter) * inv_scale;
                    }
                }
            });
            next
        };

    // Stage 4: progressive scatter-blended fractional-diffusion upsample chain.
    let scatter = spec.scatter.clamp(0.0, 0.95);
    let mut cur = mips.pop().expect("levels >= 1");
    while let Some(down_lvl) = mips.pop() {
        cur = kawase_up_aniso(&cur, down_lvl.w, down_lvl.h, &down_lvl, scatter);
    }

    // Stage 5 (fused with final upsample to full resolution): avoids allocating a full-res
    // intermediate `glow_full` buffer and eliminates an extra full-frame memory pass.
    // Reuse `extracted`'s already-faulted full-resolution allocation for `out`!
    let mut out = extracted;
    let (sx, sy) = (cur.w as f32 / w as f32, cur.h as f32 / h as f32);
    let intensity = spec.intensity;
    let tint = spec.tint;
    let peak_tint = tint[0].max(tint[1]).max(tint[2]);
    let gain = [
        intensity * tint[0],
        intensity * tint[1],
        intensity * tint[2],
        intensity * peak_tint,
    ];
    for_each_row_band(&mut out.px, w, h, |y, dst_row| {
        let v = (y as f32 + 0.5) * sy;
        let base_row = &img.px[y * full_row..(y + 1) * full_row];
        for x in 0..w {
            let u = (x as f32 + 0.5) * sx;
            let a0 = sample_cpu(&cur, u - 2.0 * dx, v, false);
            let a1 = sample_cpu(&cur, u + 2.0 * dx, v, false);
            let a2 = sample_cpu(&cur, u, v - 2.0 * dy, false);
            let a3 = sample_cpu(&cur, u, v + 2.0 * dy, false);
            let d0 = sample_cpu(&cur, u - dx, v - dy, false);
            let d1 = sample_cpu(&cur, u + dx, v - dy, false);
            let d2 = sample_cpu(&cur, u - dx, v + dy, false);
            let d3 = sample_cpu(&cur, u + dx, v + dy, false);
            let at = x * 4;
            let g0 = (a0[0] + a1[0] + a2[0] + a3[0]) * (1.0 / 12.0)
                + (d0[0] + d1[0] + d2[0] + d3[0]) * (1.0 / 6.0);
            let g1 = (a0[1] + a1[1] + a2[1] + a3[1]) * (1.0 / 12.0)
                + (d0[1] + d1[1] + d2[1] + d3[1]) * (1.0 / 6.0);
            let g2 = (a0[2] + a1[2] + a2[2] + a3[2]) * (1.0 / 12.0)
                + (d0[2] + d1[2] + d2[2] + d3[2]) * (1.0 / 6.0);
            let g3 = (a0[3] + a1[3] + a2[3] + a3[3]) * (1.0 / 12.0)
                + (d0[3] + d1[3] + d2[3] + d3[3]) * (1.0 / 6.0);
            dst_row[at] = base_row[at] + g0 * gain[0];
            dst_row[at + 1] = base_row[at + 1] + g1 * gain[1];
            dst_row[at + 2] = base_row[at + 2] + g2 * gain[2];
            dst_row[at + 3] =
                (base_row[at + 3] + g3 * gain[3] * (1.0 - base_row[at + 3])).clamp(0.0, 1.0);
        }
    });
    out
}
