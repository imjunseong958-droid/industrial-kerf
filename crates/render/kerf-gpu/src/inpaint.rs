//! GPU V-Cycle Geometric Multigrid Poisson PDE solver (`poisson_mg.wgsl`) and Checkerboard
//! `(x + y) mod 2` parallel GPU PatchMatch inpainting (`patchmatch.wgsl`) powering GPU-resident
//! `image.fill` (`smooth` & `patches`), `image.heal`, and `image.clone`.
//!
//! Invariants:
//! 1. Boundary `∂Ω` and exterior `Ω^c` pixels (`mask <= 0.5`) are never modified (`0 LSB` change).
//! 2. Poisson residual norm `||r_k||_2 / ||r_0||_2` decreases monotonically across V-cycles.
//! 3. Deterministic PatchMatch hash PRNG keyed by `seed` yields bit-identical output on identical inputs.

use super::*;

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct MgUniforms {
    a: [u32; 4],
    p: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct PmUniforms {
    a: [u32; 4],
    p: [f32; 4],
}

/// Tight bounding-box stroke description for GPU `image.clone` and `image.heal`.
#[derive(Clone, Debug)]
pub struct GpuStrokeSpec {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
    /// Row-major `width × height` stroke coverage in `[0, 1]`.
    pub coverage: Vec<f32>,
    /// Source sample offset `[dx, dy]` in pixels.
    pub from: [f32; 2],
    /// Stroke opacity in `[0, 1]`.
    pub opacity: f32,
}

/// Lazy-compiled GPU compute pipelines for `poisson_mg.wgsl` and `patchmatch.wgsl`.
pub(crate) struct Kernels {
    layout: wgpu::BindGroupLayout,
    mg_rb_gs: wgpu::ComputePipeline,
    mg_residual: wgpu::ComputePipeline,
    mg_restrict_mask: wgpu::ComputePipeline,
    mg_restrict_rhs: wgpu::ComputePipeline,
    mg_prolong_add: wgpu::ComputePipeline,
    mg_init_known_down: wgpu::ComputePipeline,
    mg_init_known_up: wgpu::ComputePipeline,
    clone_apply: wgpu::ComputePipeline,
    heal_init_diff: wgpu::ComputePipeline,
    heal_bake_rect: wgpu::ComputePipeline,
    heal_composite: wgpu::ComputePipeline,
    mg_paste_rect: wgpu::ComputePipeline,
    pm_encode_srgb: wgpu::ComputePipeline,
    pm_decode_masked: wgpu::ComputePipeline,
    pm_dilate_h: wgpu::ComputePipeline,
    pm_dilate_v: wgpu::ComputePipeline,
    pm_downsample: wgpu::ComputePipeline,
    pm_init_nnf: wgpu::ComputePipeline,
    pm_step: wgpu::ComputePipeline,
    pm_vote: wgpu::ComputePipeline,
}

impl Kernels {
    fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("kerf-inpaint"),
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
                texture_entry(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("kerf-inpaint"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let mg_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("kerf-poisson-mg"),
            source: wgpu::ShaderSource::Wgsl(include_str!("poisson_mg.wgsl").into()),
        });
        let pm_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("kerf-patchmatch"),
            source: wgpu::ShaderSource::Wgsl(include_str!("patchmatch.wgsl").into()),
        });
        let make = |module: &wgpu::ShaderModule, entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        Self {
            layout,
            mg_rb_gs: make(&mg_module, "mg_rb_gs"),
            mg_residual: make(&mg_module, "mg_residual"),
            mg_restrict_mask: make(&mg_module, "mg_restrict_mask"),
            mg_restrict_rhs: make(&mg_module, "mg_restrict_rhs"),
            mg_prolong_add: make(&mg_module, "mg_prolong_add"),
            mg_init_known_down: make(&mg_module, "mg_init_known_down"),
            mg_init_known_up: make(&mg_module, "mg_init_known_up"),
            clone_apply: make(&mg_module, "clone_apply"),
            heal_init_diff: make(&mg_module, "heal_init_diff"),
            heal_bake_rect: make(&mg_module, "heal_bake_rect"),
            heal_composite: make(&mg_module, "heal_composite"),
            mg_paste_rect: make(&mg_module, "mg_paste_rect"),
            pm_encode_srgb: make(&pm_module, "pm_encode_srgb"),
            pm_decode_masked: make(&pm_module, "pm_decode_masked"),
            pm_dilate_h: make(&pm_module, "pm_dilate_h"),
            pm_dilate_v: make(&pm_module, "pm_dilate_v"),
            pm_downsample: make(&pm_module, "pm_downsample"),
            pm_init_nnf: make(&pm_module, "pm_init_nnf"),
            pm_step: make(&pm_module, "pm_step"),
            pm_vote: make(&pm_module, "pm_vote"),
        }
    }
}

impl Gpu {
    pub(crate) fn inpaint_kernels(&self) -> Option<&Kernels> {
        self.inpaint
            .get_or_init(|| match self.build(Kernels::new) {
                Ok(built) => Some(built),
                Err(error) => {
                    eprintln!("kerf-gpu: inpaint kernels did not build: {error}");
                    None
                }
            })
            .as_ref()
    }
}

impl Frame<'_> {
    fn dispatch_inpaint(
        &mut self,
        pipeline: &wgpu::ComputePipeline,
        uniforms: &[u8],
        src: &wgpu::TextureView,
        dst: &Picture,
        aux: Option<&wgpu::TextureView>,
        mask: Option<&wgpu::TextureView>,
    ) -> Option<()> {
        let kernels = self.gpu.inpaint_kernels()?;
        let uniform_buf = self
            .gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("kerf-inpaint-u"),
                contents: uniforms,
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let aux_view = aux.unwrap_or(&self.gpu.dummy);
        let mask_view = mask.unwrap_or(&self.gpu.dummy);
        let group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kerf-inpaint"),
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
                        resource: wgpu::BindingResource::TextureView(mask_view),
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

    /// Upload a boolean mask (`true` = unknown / inside `Ω`, `false` = known / Dirichlet boundary)
    /// into an RGBA32F GPU texture (`.r = 1.0` inside `Ω`, `0.0` outside).
    #[cfg(test)]
    pub fn upload_bool_mask(&mut self, w: u32, h: u32, hole: &[bool]) -> Picture {
        let mut img = Image::new(w as usize, h as usize);
        for (px, &is_hole) in img.px.as_chunks_mut::<4>().0.iter_mut().zip(hole) {
            px[0] = if is_hole { 1.0 } else { 0.0 };
            px[3] = 1.0;
        }
        self.image(&img)
    }

    fn rb_gs_smooth(
        &mut self,
        mut u: Picture,
        rhs: Option<&Picture>,
        mask: &Picture,
        sweeps: usize,
    ) -> Option<Picture> {
        let pipe = self.gpu.inpaint_kernels()?.mg_rb_gs.clone();
        let has_rhs = u32::from(rhs.is_some());
        let rhs_view = rhs.map(|p| p.view.clone());
        for _ in 0..sweeps {
            for parity in 0..2u32 {
                let dst = self.take(u.w, u.h);
                let uniforms = MgUniforms {
                    a: [parity, 0, has_rhs, 0],
                    p: [1.0, 0.0, 0.0, 0.0],
                };
                self.dispatch_inpaint(
                    &pipe,
                    bytemuck::bytes_of(&uniforms),
                    &u.view,
                    &dst,
                    rhs_view.as_ref(),
                    Some(&mask.view),
                )?;
                self.release(u);
                u = dst;
            }
        }
        Some(u)
    }

    /// Compute the discrete Poisson residual `r = f - Δ_h u` inside `Ω` (`mask.r > 0.5`) and `0`
    /// outside. Used both internally by Multigrid V-cycles and for monotone convergence checks.
    pub fn poisson_residual_picture(
        &mut self,
        u: &Picture,
        rhs: Option<&Picture>,
        mask: &Picture,
    ) -> Option<Picture> {
        let pipe = self.gpu.inpaint_kernels()?.mg_residual.clone();
        let dst = self.take(u.w, u.h);
        let uniforms = MgUniforms {
            a: [0, 0, u32::from(rhs.is_some()), 0],
            p: [0.0; 4],
        };
        self.dispatch_inpaint(
            &pipe,
            bytemuck::bytes_of(&uniforms),
            &u.view,
            &dst,
            rhs.map(|p| &p.view),
            Some(&mask.view),
        )?;
        Some(dst)
    }

    /// Execute one recursive geometric Multigrid V-Cycle on `Δ_h u = rhs` in `Ω`, leaving
    /// boundary/exterior pixels (`mask <= 0.5`) strictly unchanged (`0 LSB`).
    fn v_cycle_level(
        &mut self,
        mut u: Picture,
        rhs: Option<&Picture>,
        masks: &[Picture],
        level: usize,
    ) -> Option<Picture> {
        let mask = &masks[level];
        if level + 1 >= masks.len() {
            // Coarsest grid: solve to tight tolerance with Red-Black Gauss-Seidel.
            return self.rb_gs_smooth(u, rhs, mask, 24);
        }
        // 1. Pre-smoothing (3 full Red-Black sweeps).
        u = self.rb_gs_smooth(u, rhs, mask, 3)?;
        // 2. Fine-grid residual `r_h = f_h - Δ_h u_h` (zero outside `Ω`).
        let res = self.poisson_residual_picture(&u, rhs, mask)?;
        // 3. Variational 4×4 full-weighting restriction `f_{2h} = 4 I_h^{2h} r_h`.
        let coarse_mask = &masks[level + 1];
        let (cw, ch) = (coarse_mask.w, coarse_mask.h);
        let coarse_rhs = self.take(cw, ch);
        let restrict_pipe = self.gpu.inpaint_kernels()?.mg_restrict_rhs.clone();
        let u_zero = MgUniforms::default();
        self.dispatch_inpaint(
            &restrict_pipe,
            bytemuck::bytes_of(&u_zero),
            &res.view,
            &coarse_rhs,
            None,
            Some(&coarse_mask.view),
        )?;
        self.release(res);
        // 4. Recursive coarse-grid error solve `Δ_{2h} e_{2h} = f_{2h}` with `e_{2h} = 0` initial guess.
        let coarse_e0 = self.clear(cw, ch);
        let coarse_e = self.v_cycle_level(coarse_e0, Some(&coarse_rhs), masks, level + 1)?;
        self.release(coarse_rhs);
        // 5. Cell-centered bilinear prolongation & correction `u_h += I_{2h}^h e_{2h}` inside `Ω` only.
        let prolong_pipe = self.gpu.inpaint_kernels()?.mg_prolong_add.clone();
        let corrected = self.take(u.w, u.h);
        self.dispatch_inpaint(
            &prolong_pipe,
            bytemuck::bytes_of(&u_zero),
            &u.view,
            &corrected,
            Some(&coarse_e.view),
            Some(&mask.view),
        )?;
        self.release(coarse_e);
        self.release(u);
        // 6. Post-smoothing (3 full Red-Black sweeps).
        self.rb_gs_smooth(corrected, rhs, mask, 3)
    }

    fn build_mg_mask_pyramid(&mut self, fine_mask: &Picture) -> Option<Vec<Picture>> {
        let restrict_mask_pipe = self.gpu.inpaint_kernels()?.mg_restrict_mask.clone();
        let u_zero = MgUniforms::default();
        let mut masks = Vec::new();
        masks.push(self.copy(fine_mask));
        while let Some(prev) = masks.last() {
            if prev.w <= 8 || prev.h <= 8 || masks.len() >= 8 {
                break;
            }
            let (cw, ch) = (prev.w.div_ceil(2), prev.h.div_ceil(2));
            let next = self.take(cw, ch);
            self.dispatch_inpaint(
                &restrict_mask_pipe,
                bytemuck::bytes_of(&u_zero),
                &prev.view,
                &next,
                None,
                Some(&prev.view),
            )?;
            masks.push(next);
        }
        Some(masks)
    }

    /// Solve the 2-D discrete Poisson PDE `∇²u = rhs` inside `Ω` (`mask.r > 0.5`) with Dirichlet
    /// boundary `u|_{∂Ω ∪ Ω^c}` held strictly fixed (`0 LSB`) using `v_cycles` geometric
    /// Multigrid V-Cycles (`O(N)` work).
    #[cfg(test)]
    pub fn solve_poisson_multigrid(
        &mut self,
        mut u: Picture,
        rhs: Option<&Picture>,
        mask: &Picture,
        v_cycles: usize,
    ) -> Option<Picture> {
        let masks = self.build_mg_mask_pyramid(mask)?;
        for _ in 0..v_cycles {
            u = self.v_cycle_level(u, rhs, &masks, 0)?;
        }
        for m in masks {
            self.release(m);
        }
        Some(u)
    }

    /// Fast coarse-to-fine known-weighted harmonic warm-start (FMG) followed by `v_cycles`
    /// geometric Multigrid V-Cycles solving Laplace's equation `∇²u = 0` inside `mask`.
    fn harmonic_multigrid_on_mask(
        &mut self,
        u: Picture,
        mask: &Picture,
        v_cycles: usize,
    ) -> Option<Picture> {
        let kernels = self.gpu.inpaint_kernels()?;
        let init_down = kernels.mg_init_known_down.clone();
        let init_up = kernels.mg_init_known_up.clone();
        let u_zero = MgUniforms::default();
        let masks = self.build_mg_mask_pyramid(mask)?;

        // Coarse-to-fine known-weighted warm start for large holes so V-cycles start close to harmonic.
        let mut init_levels: Vec<Picture> = Vec::with_capacity(masks.len());
        init_levels.push(u);
        for level in 0..(masks.len() - 1) {
            let (cw, ch) = (masks[level + 1].w, masks[level + 1].h);
            let coarse = self.take(cw, ch);
            self.dispatch_inpaint(
                &init_down,
                bytemuck::bytes_of(&u_zero),
                &init_levels[level].view,
                &coarse,
                None,
                Some(&masks[level].view),
            )?;
            init_levels.push(coarse);
        }
        let mut cur = init_levels.pop().expect("non-empty");
        cur = self.rb_gs_smooth(cur, None, masks.last().expect("non-empty"), 20)?;
        for level in (0..(masks.len() - 1)).rev() {
            let fine_orig = init_levels.pop().expect("level");
            let seeded = self.take(fine_orig.w, fine_orig.h);
            self.dispatch_inpaint(
                &init_up,
                bytemuck::bytes_of(&u_zero),
                &fine_orig.view,
                &seeded,
                Some(&cur.view),
                Some(&masks[level].view),
            )?;
            self.release(cur);
            self.release(fine_orig);
            cur = self.rb_gs_smooth(seeded, None, &masks[level], 2)?;
        }

        for _ in 0..v_cycles {
            cur = self.v_cycle_level(cur, None, &masks, 0)?;
        }
        for m in masks {
            self.release(m);
        }
        Some(cur)
    }

    /// Compute the padded tight bounding box `(x0, y0, bw, bh)` of `hole` inside `(w, h)`.
    fn hole_bbox(w: u32, h: u32, hole: &[bool], pad: u32) -> Option<(u32, u32, u32, u32)> {
        let (wu, hu) = (w as usize, h as usize);
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (wu, hu, 0usize, 0usize);
        for y in 0..hu {
            let row = &hole[y * wu..(y + 1) * wu];
            for (x, &is_h) in row.iter().enumerate() {
                if is_h {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if min_x > max_x || min_y > max_y {
            return None;
        }
        let x0 = (min_x as u32).saturating_sub(pad);
        let y0 = (min_y as u32).saturating_sub(pad);
        let x1 = (max_x as u32 + 1 + pad).min(w);
        let y1 = (max_y as u32 + 1 + pad).min(h);
        Some((x0, y0, x1 - x0, y1 - y0))
    }

    fn upload_sub_bool_mask(
        &mut self,
        full_w: u32,
        rect: (u32, u32, u32, u32),
        hole: &[bool],
    ) -> Picture {
        let (x0, y0, bw, bh) = rect;
        let mut img = Image::new(bw as usize, bh as usize);
        let fw = full_w as usize;
        for ly in 0..bh as usize {
            let src_row = (y0 as usize + ly) * fw + x0 as usize;
            let dst_row = ly * bw as usize * 4;
            for lx in 0..bw as usize {
                let at = dst_row + lx * 4;
                img.px[at] = if hole[src_row + lx] { 1.0 } else { 0.0 };
                img.px[at + 3] = 1.0;
            }
        }
        self.image(&img)
    }

    /// GPU harmonic (membrane) fill (`∇²u = 0` in `Ω`, `u = orig` on `∂Ω ∪ Ω^c`) in sRGB
    /// premultiplied space (matching `image.fill method=smooth`), solved strictly over the tight
    /// padded hole RoI so 4K frames with local holes avoid full-frame PDE work while leaving all
    /// exterior pixels untouched (`0 LSB`).
    pub fn smooth_fill_gpu(
        &mut self,
        picture: Picture,
        hole: &[bool],
        v_cycles: usize,
    ) -> Option<Picture> {
        if !hole.contains(&false) {
            return Some(picture);
        }
        let Some((x0, y0, bw, bh)) = Self::hole_bbox(picture.w, picture.h, hole, 2) else {
            return Some(picture);
        };
        let kernels = self.gpu.inpaint_kernels()?;
        let encode_pipe = kernels.pm_encode_srgb.clone();
        let decode_pipe = kernels.pm_decode_masked.clone();
        let paste_pipe = kernels.mg_paste_rect.clone();

        let sub_pic = self.crop_subrect(&picture, x0, y0, bw, bh);
        let mask = self.upload_sub_bool_mask(picture.w, (x0, y0, bw, bh), hole);
        let u_pm = PmUniforms::default();

        let encoded = self.take(bw, bh);
        self.dispatch_inpaint(
            &encode_pipe,
            bytemuck::bytes_of(&u_pm),
            &sub_pic.view,
            &encoded,
            None,
            None,
        )?;
        let filled_srgb = self.harmonic_multigrid_on_mask(encoded, &mask, v_cycles.max(3))?;
        let filled_sub = self.take(bw, bh);
        self.dispatch_inpaint(
            &decode_pipe,
            bytemuck::bytes_of(&u_pm),
            &sub_pic.view,
            &filled_sub,
            Some(&filled_srgb.view),
            Some(&mask.view),
        )?;
        self.release(filled_srgb);
        self.release(sub_pic);

        let out = self.take(picture.w, picture.h);
        let u_paste = MgUniforms {
            a: [x0, y0, bw, bh],
            p: [0.0; 4],
        };
        self.dispatch_inpaint(
            &paste_pipe,
            bytemuck::bytes_of(&u_paste),
            &picture.view,
            &out,
            Some(&filled_sub.view),
            Some(&mask.view),
        )?;
        self.release(filled_sub);
        self.release(mask);
        self.release(picture);
        Some(out)
    }

    /// GPU `image.clone`: paints tight stroke rect from `source` (or `picture` itself when `None`)
    /// shifted by `spec.from` with `spec.coverage * spec.opacity`, keeping exterior pixels `0 LSB`.
    pub fn clone_stroke(
        &mut self,
        picture: Picture,
        source: Option<&Picture>,
        spec: &GpuStrokeSpec,
    ) -> Option<Picture> {
        if spec.width == 0 || spec.height == 0 || spec.opacity <= 0.0 {
            return Some(picture);
        }
        let pipe = self.gpu.inpaint_kernels()?.clone_apply.clone();
        let mut cov_img = Image::new(spec.width as usize, spec.height as usize);
        for (px, &c) in cov_img
            .px
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&spec.coverage)
        {
            px[0] = c;
            px[3] = 1.0;
        }
        let cov_tex = self.image(&cov_img);
        let out = self.take(picture.w, picture.h);
        let src_view = source.unwrap_or(&picture).view.clone();
        let uniforms = MgUniforms {
            a: [spec.left, spec.top, spec.width, spec.height],
            p: [spec.from[0], spec.from[1], spec.opacity, 0.0],
        };
        self.dispatch_inpaint(
            &pipe,
            bytemuck::bytes_of(&uniforms),
            &picture.view,
            &out,
            Some(&src_view),
            Some(&cov_tex.view),
        )?;
        self.release(cov_tex);
        self.release(picture);
        Some(out)
    }

    /// GPU `image.heal`: seamless Poisson cloning solving `∇²d = 0` for the boundary difference
    /// field `d = dst - src(x + from)` over the tight stroke bounding box via V-Cycle Geometric
    /// Multigrid, keeping exterior pixels strictly unchanged (`0 LSB`).
    pub fn heal_stroke(
        &mut self,
        picture: Picture,
        source: Option<&Picture>,
        spec: &GpuStrokeSpec,
    ) -> Option<Picture> {
        if spec.width == 0 || spec.height == 0 || spec.opacity <= 0.0 {
            return Some(picture);
        }
        let kernels = self.gpu.inpaint_kernels()?;
        let init_diff_pipe = kernels.heal_init_diff.clone();
        let bake_pipe = kernels.heal_bake_rect.clone();
        let comp_pipe = kernels.heal_composite.clone();

        let (rw, rh) = (spec.width, spec.height);
        let src_pic = source.unwrap_or(&picture);
        let (sw, sh) = (src_pic.w as f32, src_pic.h as f32);
        let mut mask_img = Image::new(rw as usize, rh as usize);
        let mut any_unknown = false;
        let mut any_known = false;
        for ly in 0..rh {
            for lx in 0..rw {
                let idx = (ly * rw + lx) as usize;
                let cov = spec.coverage[idx];
                let sx = (spec.left + lx) as f32 + 0.5 + spec.from[0];
                let sy = (spec.top + ly) as f32 + 0.5 + spec.from[1];
                let inside = sx >= 0.0 && sy >= 0.0 && sx <= sw && sy <= sh;
                let unknown = inside && cov > 0.0;
                any_unknown |= unknown;
                any_known |= !unknown;
                let at = idx * 4;
                mask_img.px[at] = if unknown { 1.0 } else { 0.0 };
                mask_img.px[at + 1] = cov;
                mask_img.px[at + 3] = 1.0;
            }
        }
        if !any_unknown {
            return Some(picture);
        }
        let mask_tex = self.image(&mask_img);
        let src_view = src_pic.view.clone();
        let u_rect = MgUniforms {
            a: [spec.left, spec.top, rw, rh],
            p: [spec.from[0], spec.from[1], spec.opacity, 0.0],
        };

        // 1. Initialize difference field `d = dst - src` on known border pixels, `0` inside stroke.
        let diff0 = self.take(rw, rh);
        self.dispatch_inpaint(
            &init_diff_pipe,
            bytemuck::bytes_of(&u_rect),
            &picture.view,
            &diff0,
            Some(&src_view),
            Some(&mask_tex.view),
        )?;

        // 2. Solve `∇²d = 0` in stroke interior via V-Cycle Multigrid.
        let diff_solved = if any_known {
            self.harmonic_multigrid_on_mask(diff0, &mask_tex, 4)?
        } else {
            diff0
        };

        // 3. Bake `healed_rect = max(src + d, 0)` (alpha clamped `<= 1.0`).
        let healed_rect = self.take(rw, rh);
        self.dispatch_inpaint(
            &bake_pipe,
            bytemuck::bytes_of(&u_rect),
            &diff_solved.view,
            &healed_rect,
            Some(&src_view),
            None,
        )?;
        self.release(diff_solved);

        // 4. Composite healed rect onto full picture (exterior pixels 0 LSB untouched).
        let out = self.take(picture.w, picture.h);
        self.dispatch_inpaint(
            &comp_pipe,
            bytemuck::bytes_of(&u_rect),
            &picture.view,
            &out,
            Some(&healed_rect.view),
            Some(&mask_tex.view),
        )?;
        self.release(healed_rect);
        self.release(mask_tex);
        self.release(picture);
        Some(out)
    }

    fn pack_patchmatch_mask(&mut self, hole_mask: &Picture, radius: u32) -> Option<Picture> {
        let kernels = self.gpu.inpaint_kernels()?;
        let dilate_h = kernels.pm_dilate_h.clone();
        let dilate_v = kernels.pm_dilate_v.clone();
        let u_dil = PmUniforms {
            a: [radius, 0, 0, 0],
            p: [0.0; 4],
        };
        let tmp = self.take(hole_mask.w, hole_mask.h);
        self.dispatch_inpaint(
            &dilate_h,
            bytemuck::bytes_of(&u_dil),
            &hole_mask.view,
            &tmp,
            None,
            Some(&hole_mask.view),
        )?;
        let packed = self.take(hole_mask.w, hole_mask.h);
        self.dispatch_inpaint(
            &dilate_v,
            bytemuck::bytes_of(&u_dil),
            &tmp.view,
            &packed,
            None,
            Some(&tmp.view),
        )?;
        self.release(tmp);
        Some(packed)
    }

    /// Coarse-to-fine Checkerboard `(x + y) mod 2` 2-pass parallel GPU PatchMatch inpainting
    /// (`image.fill method=patches`), deterministic for a given `seed`, leaving exterior and
    /// boundary pixels untouched (`0 LSB`).
    pub fn patchmatch_fill(
        &mut self,
        picture: Picture,
        hole: &[bool],
        patch_size: u32,
        seed: u32,
    ) -> Option<Picture> {
        if !hole.contains(&false) {
            return Some(picture);
        }
        let Some((hx0, hy0, hbw, hbh)) = Self::hole_bbox(picture.w, picture.h, hole, 0) else {
            return Some(picture);
        };
        // Crop to a generous donor context window around the hole (`>= 3x` hole extent, min 256 px
        // margin on each side) so 4K frames with localized holes avoid 133 MB mask upload and
        // full-frame dispatches while keeping abundant donor patches.
        let pad = hbw.max(hbh).max(256);
        let rx0 = hx0.saturating_sub(pad);
        let ry0 = hy0.saturating_sub(pad);
        let rx1 = (hx0 + hbw + pad).min(picture.w);
        let ry1 = (hy0 + hbh + pad).min(picture.h);
        let (rw, rh) = (rx1 - rx0, ry1 - ry0);
        let cropped = rx0 > 0 || ry0 > 0 || rw < picture.w || rh < picture.h;

        let kernels = self.gpu.inpaint_kernels()?;
        let encode_pipe = kernels.pm_encode_srgb.clone();
        let decode_pipe = kernels.pm_decode_masked.clone();
        let down_pipe = kernels.pm_downsample.clone();
        let init_pipe = kernels.pm_init_nnf.clone();
        let step_pipe = kernels.pm_step.clone();
        let vote_pipe = kernels.pm_vote.clone();
        let paste_pipe = kernels.mg_paste_rect.clone();

        let radius = (patch_size / 2).clamp(1, 5);
        let work_orig = if cropped {
            self.crop_subrect(&picture, rx0, ry0, rw, rh)
        } else {
            self.copy(&picture)
        };
        let fine_mask = self.upload_sub_bool_mask(picture.w, (rx0, ry0, rw, rh), hole);
        let u_zero = PmUniforms::default();

        // 1. Encode linear -> sRGB premultiplied and build coarse-to-fine pyramid.
        let srgb0 = self.take(rw, rh);
        self.dispatch_inpaint(
            &encode_pipe,
            bytemuck::bytes_of(&u_zero),
            &work_orig.view,
            &srgb0,
            None,
            None,
        )?;

        let mut imgs: Vec<Picture> = vec![srgb0];
        let mut masks: Vec<Picture> = vec![fine_mask];
        while imgs.len() < 5 {
            let prev = imgs.last().expect("non-empty");
            if prev.w.min(prev.h) <= (radius * 4 + 16).max(32) {
                break;
            }
            let (cw, ch) = (prev.w.div_ceil(2), prev.h.div_ceil(2));
            let pm_prev = masks.last().expect("non-empty");
            let c_img = self.take(cw, ch);
            let u_img = PmUniforms {
                a: [radius, 0, seed, 0],
                p: [0.0; 4],
            };
            self.dispatch_inpaint(
                &down_pipe,
                bytemuck::bytes_of(&u_img),
                &prev.view,
                &c_img,
                None,
                Some(&pm_prev.view),
            )?;
            let c_mask = self.take(cw, ch);
            let u_mask = PmUniforms {
                a: [radius, 1, seed, 0],
                p: [0.0; 4],
            };
            self.dispatch_inpaint(
                &down_pipe,
                bytemuck::bytes_of(&u_mask),
                &prev.view,
                &c_mask,
                None,
                Some(&pm_prev.view),
            )?;
            imgs.push(c_img);
            masks.push(c_mask);
        }

        // 2. Coarse-to-fine EM loop: Multigrid harmonic warm-start -> Checkerboard PatchMatch -> Vote.
        let num_levels = imgs.len();
        let mut prev_nnf: Option<Picture> = None;
        let mut cur_filled: Option<Picture> = None;
        let up_init_pipe = self.gpu.inpaint_kernels()?.mg_init_known_up.clone();

        for level in (0..num_levels).rev() {
            let lvl_img = imgs.pop().expect("level");
            let lvl_mask = masks.pop().expect("level");
            let (lw, lh) = (lvl_img.w, lvl_img.h);

            // Seed hole interior from previous coarse level (or Multigrid harmonic at coarsest).
            let mut work_img = match cur_filled.take() {
                None => self.harmonic_multigrid_on_mask(lvl_img, &lvl_mask, 3)?,
                Some(coarse_img) => {
                    let seeded = self.take(lw, lh);
                    let u_mg = MgUniforms::default();
                    self.dispatch_inpaint(
                        &up_init_pipe,
                        bytemuck::bytes_of(&u_mg),
                        &lvl_img.view,
                        &seeded,
                        Some(&coarse_img.view),
                        Some(&lvl_mask.view),
                    )?;
                    self.release(coarse_img);
                    self.release(lvl_img);
                    seeded
                }
            };

            let lvl_r = radius.min(lw.min(lh).saturating_sub(2) / 4).max(1);
            let packed_mask = self.pack_patchmatch_mask(&lvl_mask, lvl_r)?;

            // Initialize / upsample NNF deterministically.
            let mut nnf = self.take(lw, lh);
            let u_init = PmUniforms {
                a: [lvl_r, 0, seed, level as u32],
                p: [
                    0.04,
                    if prev_nnf.is_some() { 1.0 } else { 0.0 },
                    lw.max(lh) as f32 * 0.5,
                    0.0,
                ],
            };
            self.dispatch_inpaint(
                &init_pipe,
                bytemuck::bytes_of(&u_init),
                &work_img.view,
                &nnf,
                prev_nnf.as_ref().map(|p| &p.view),
                Some(&packed_mask.view),
            )?;
            if let Some(old) = prev_nnf.take() {
                self.release(old);
            }

            // Coarse levels run 3 EM cycles; full-res runs 2 cycles of 3 checkerboard passes.
            let em_cycles = if level == 0 { 2 } else { 3 };
            let pm_iters = if level == 0 { 3 } else { 4 };
            let search_max = (lw.max(lh) as f32 * 0.5).max(4.0);

            for em in 0..em_cycles {
                for it in 0..pm_iters {
                    for parity in 0..2u32 {
                        let next_nnf = self.take(lw, lh);
                        let salt = ((level as u32) << 12) | ((em as u32) << 6) | (it as u32);
                        let u_step = PmUniforms {
                            a: [lvl_r, parity, seed, salt],
                            p: [0.04, 0.0, search_max, 0.0],
                        };
                        self.dispatch_inpaint(
                            &step_pipe,
                            bytemuck::bytes_of(&u_step),
                            &work_img.view,
                            &next_nnf,
                            Some(&nnf.view),
                            Some(&packed_mask.view),
                        )?;
                        self.release(nnf);
                        nnf = next_nnf;
                    }
                }
                let voted = self.take(lw, lh);
                let u_vote = PmUniforms {
                    a: [lvl_r, 0, seed, em as u32],
                    p: [0.04, 0.0, 0.0, 0.0],
                };
                self.dispatch_inpaint(
                    &vote_pipe,
                    bytemuck::bytes_of(&u_vote),
                    &work_img.view,
                    &voted,
                    Some(&nnf.view),
                    Some(&packed_mask.view),
                )?;
                self.release(work_img);
                work_img = voted;
            }

            if level == 0 {
                // Decode filled sRGB hole back to linear; paste strictly inside hole (0 LSB outside).
                let decoded_roi = self.take(rw, rh);
                self.dispatch_inpaint(
                    &decode_pipe,
                    bytemuck::bytes_of(&u_zero),
                    &work_orig.view,
                    &decoded_roi,
                    Some(&work_img.view),
                    Some(&lvl_mask.view),
                )?;
                self.release(work_img);
                self.release(nnf);
                self.release(packed_mask);
                self.release(work_orig);
                if cropped {
                    let out = self.take(picture.w, picture.h);
                    let u_paste = MgUniforms {
                        a: [rx0, ry0, rw, rh],
                        p: [0.0; 4],
                    };
                    self.dispatch_inpaint(
                        &paste_pipe,
                        bytemuck::bytes_of(&u_paste),
                        &picture.view,
                        &out,
                        Some(&decoded_roi.view),
                        Some(&lvl_mask.view),
                    )?;
                    self.release(decoded_roi);
                    self.release(lvl_mask);
                    self.release(picture);
                    return Some(out);
                }
                self.release(lvl_mask);
                self.release(picture);
                return Some(decoded_roi);
            }

            self.release(packed_mask);
            self.release(lvl_mask);
            prev_nnf = Some(nnf);
            cur_filled = Some(work_img);
        }

        if let Some(old) = prev_nnf {
            self.release(old);
        }
        if let Some(old) = cur_filled {
            self.release(old);
        }
        Some(picture)
    }
}
