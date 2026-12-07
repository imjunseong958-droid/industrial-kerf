//! The stage the kernels run on: the pipelines built once from `kernels.wgsl` and `hist.wgsl`
//! for a GPU, and [`U`], the numbers each of their passes reads.

use kerf_gpu::{wgpu, Frame, Gpu, Picture};
use std::sync::OnceLock;

/// `U` in `kernels.wgsl`.
#[derive(Default)]
pub(super) struct U {
    pub(super) a: [u32; 4],
    pub(super) b: [u32; 4],
    pub(super) p0: [f32; 4],
    pub(super) p1: [f32; 4],
    pub(super) p2: [f32; 4],
    pub(super) p3: [f32; 4],
    pub(super) p4: [f32; 4],
}

impl U {
    pub(super) fn floats(p0: [f32; 4]) -> Self {
        Self {
            p0,
            ..Self::default()
        }
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(112);
        for value in self.a.iter().chain(&self.b) {
            out.extend_from_slice(&value.to_le_bytes());
        }
        let floats = [&self.p0, &self.p1, &self.p2, &self.p3, &self.p4];
        for value in floats.into_iter().flatten() {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }
}

/// `HistU` in `hist.wgsl` (64 bytes).
pub(super) fn hist_u_bytes(a: [u32; 4], p0: [f32; 4], p1: [f32; 4], p2: [f32; 4]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, v) in a.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (g, arr) in [p0, p1, p2].iter().enumerate() {
        for (i, v) in arr.iter().enumerate() {
            let off = 16 + g * 16 + i * 4;
            out[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    out
}

/// The kernels' WGSL: what is written by hand, and on the end of it what `kerf_kernel` writes out.
pub(super) fn source() -> String {
    format!(
        "{}{}",
        include_str!("../kernels.wgsl"),
        kerf_kernel::color_wgsl()
    )
}

/// The atomic histogram & reduction WGSL (`hist.wgsl`).
pub(super) fn hist_source() -> &'static str {
    include_str!("../hist.wgsl")
}

/// The kernels' pipelines, each named for its entry point, and the layouts they bind.
pub(super) struct Stage {
    pub(super) layout: wgpu::BindGroupLayout,
    pub(super) noise: wgpu::ComputePipeline,
    pub(super) color_key: wgpu::ComputePipeline,
    pub(super) luma_key: wgpu::ComputePipeline,
    pub(super) logo_cutout: wgpu::ComputePipeline,
    pub(super) ultra_key: wgpu::ComputePipeline,
    pub(super) ultra_matte: wgpu::ComputePipeline,
    pub(super) ultra_choke: wgpu::ComputePipeline,
    pub(super) ultra_keyed: wgpu::ComputePipeline,
    pub(super) lumetri_input: wgpu::ComputePipeline,
    pub(super) lumetri_more: wgpu::ComputePipeline,
    pub(super) hsl_key: wgpu::ComputePipeline,
    pub(super) hsl_denoise: wgpu::ComputePipeline,
    pub(super) hsl_apply: wgpu::ComputePipeline,
    pub(super) add_grain: wgpu::ComputePipeline,
    pub(super) encode_kept: wgpu::ComputePipeline,
    pub(super) decode_kept: wgpu::ComputePipeline,
    pub(super) radial_zoom: wgpu::ComputePipeline,
    pub(super) to_unit: wgpu::ComputePipeline,
    pub(super) from_unit: wgpu::ComputePipeline,
    pub(super) to_gamut: wgpu::ComputePipeline,
    pub(super) from_gamut: wgpu::ComputePipeline,
    pub(super) mosaic_blocks: wgpu::ComputePipeline,
    pub(super) mosaic: wgpu::ComputePipeline,
    pub(super) kept_through: wgpu::ComputePipeline,
    pub(super) photo_filter: wgpu::ComputePipeline,
    pub(super) unmult: wgpu::ComputePipeline,
    pub(super) curves: wgpu::ComputePipeline,
    pub(super) hue_saturation: wgpu::ComputePipeline,
    pub(super) selective_color: wgpu::ComputePipeline,
    pub(super) spill: wgpu::ComputePipeline,
    pub(super) cineon: wgpu::ComputePipeline,
    pub(super) lens: wgpu::ComputePipeline,
    pub(super) sphere: wgpu::ComputePipeline,
    pub(super) optics: wgpu::ComputePipeline,
    pub(super) key_clean: wgpu::ComputePipeline,
    pub(super) key_clean_chatter: wgpu::ComputePipeline,
    pub(super) choke_rows: wgpu::ComputePipeline,
    pub(super) choke_columns: wgpu::ComputePipeline,
    pub(super) choke_fill: wgpu::ComputePipeline,
    pub(super) choke_put: wgpu::ComputePipeline,
    pub(super) plane_to_sphere: wgpu::ComputePipeline,
    pub(super) bilateral: wgpu::ComputePipeline,
    pub(super) median_rgba: wgpu::ComputePipeline,
    pub(super) dust_scratches: wgpu::ComputePipeline,
    pub(super) sh_luma: wgpu::ComputePipeline,
    pub(super) upscale_bicubic: wgpu::ComputePipeline,
    pub(super) upscale_detail: wgpu::ComputePipeline,
    pub(super) vr_box_wrap_h: wgpu::ComputePipeline,
    pub(super) vr_box_clamp_v: wgpu::ComputePipeline,
    pub(super) vr_finish: wgpu::ComputePipeline,
    pub(super) track_matte: wgpu::ComputePipeline,
    pub(super) ewa_homography: wgpu::ComputePipeline,
    pub(super) warp_synthesize_edges: wgpu::ComputePipeline,
    // Atomic histogram / reduction stage (`hist.wgsl`).
    pub(super) hist_g0: wgpu::BindGroupLayout,
    pub(super) hist_g1: wgpu::BindGroupLayout,
    pub(super) hist_g2: wgpu::BindGroupLayout,
    pub(super) hist_clear: wgpu::ComputePipeline,
    pub(super) hist_accum: wgpu::ComputePipeline,
    pub(super) hist_solve_auto: wgpu::ComputePipeline,
    pub(super) auto_midtone_accum: wgpu::ComputePipeline,
    pub(super) hist_solve_midtones: wgpu::ComputePipeline,
    pub(super) auto_apply: wgpu::ComputePipeline,
    pub(super) hist_solve_sh: wgpu::ComputePipeline,
    pub(super) sh_apply: wgpu::ComputePipeline,
    pub(super) sh_clip_apply: wgpu::ComputePipeline,
    pub(super) spill_auto_apply: wgpu::ComputePipeline,
    pub(super) no_picture: wgpu::TextureView,
    pub(super) dummy_dst: wgpu::TextureView,
    pub(super) dummy_rw: wgpu::Buffer,
}

fn tex_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn storage_buf_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

impl Stage {
    fn new(gpu: &Gpu) -> Option<Self> {
        let built = gpu.build(|device| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-vfx"),
                source: wgpu::ShaderSource::Wgsl(source().into()),
            });
            let layout = kerf_gpu::kernel_layout(device);
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-vfx"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let kernel = |entry: &str| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                })
            };

            let hist_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("kerf-vfx-hist"),
                source: wgpu::ShaderSource::Wgsl(hist_source().into()),
            });
            let hist_g0 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("kerf-vfx-hist-g0"),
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
                    tex_entry(1),
                    tex_entry(2),
                    tex_entry(3),
                ],
            });
            let hist_g1 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("kerf-vfx-hist-g1"),
                entries: &[
                    storage_buf_entry(0, false),
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::WriteOnly,
                            format: wgpu::TextureFormat::Rgba32Float,
                            view_dimension: wgpu::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                ],
            });
            let hist_g2 = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("kerf-vfx-hist-g2"),
                entries: &[storage_buf_entry(0, true)],
            });
            let hist_pl2 = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-vfx-hist-2"),
                bind_group_layouts: &[Some(&hist_g0), Some(&hist_g1)],
                immediate_size: 0,
            });
            let hist_pl3 = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("kerf-vfx-hist-3"),
                bind_group_layouts: &[Some(&hist_g0), Some(&hist_g1), Some(&hist_g2)],
                immediate_size: 0,
            });
            let hpipe = |pl: &wgpu::PipelineLayout, entry: &str| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry),
                    layout: Some(pl),
                    module: &hist_module,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                })
            };
            let tiny_tex = |label, usage| {
                device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some(label),
                        size: wgpu::Extent3d {
                            width: 1,
                            height: 1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba32Float,
                        usage,
                        view_formats: &[],
                    })
                    .create_view(&Default::default())
            };
            let no_picture = tiny_tex("kerf-vfx-tiny-ro", wgpu::TextureUsages::TEXTURE_BINDING);
            let dummy_dst = tiny_tex("kerf-vfx-tiny-rw", wgpu::TextureUsages::STORAGE_BINDING);
            let dummy_buf = |label| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: 16,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                })
            };

            Self {
                noise: kernel("noise"),
                color_key: kernel("color_key"),
                luma_key: kernel("luma_key"),
                logo_cutout: kernel("logo_cutout"),
                ultra_key: kernel("ultra_key"),
                ultra_matte: kernel("ultra_matte"),
                ultra_choke: kernel("ultra_choke"),
                ultra_keyed: kernel("ultra_keyed"),
                lumetri_input: kernel("lumetri_input"),
                lumetri_more: kernel("lumetri_more"),
                hsl_key: kernel("hsl_key"),
                hsl_denoise: kernel("hsl_denoise"),
                hsl_apply: kernel("hsl_apply"),
                add_grain: kernel("add_grain"),
                encode_kept: kernel("encode_kept"),
                decode_kept: kernel("decode_kept"),
                radial_zoom: kernel("radial_zoom"),
                to_unit: kernel("to_unit"),
                from_unit: kernel("from_unit"),
                to_gamut: kernel("to_gamut"),
                from_gamut: kernel("from_gamut"),
                mosaic_blocks: kernel("mosaic_blocks"),
                mosaic: kernel("mosaic"),
                kept_through: kernel("kept_through"),
                photo_filter: kernel("photo_filter"),
                unmult: kernel("unmult"),
                curves: kernel("curves"),
                hue_saturation: kernel("hue_saturation"),
                selective_color: kernel("selective_color"),
                spill: kernel("spill"),
                cineon: kernel("cineon"),
                lens: kernel("lens"),
                sphere: kernel("sphere"),
                optics: kernel("optics"),
                key_clean: kernel("key_clean"),
                key_clean_chatter: kernel("key_clean_chatter"),
                choke_rows: kernel("choke_rows"),
                choke_columns: kernel("choke_columns"),
                choke_fill: kernel("choke_fill"),
                choke_put: kernel("choke_put"),
                plane_to_sphere: kernel("plane_to_sphere"),
                bilateral: kernel("bilateral"),
                median_rgba: kernel("median_rgba"),
                dust_scratches: kernel("dust_scratches"),
                sh_luma: kernel("sh_luma"),
                upscale_bicubic: kernel("upscale_bicubic"),
                upscale_detail: kernel("upscale_detail"),
                vr_box_wrap_h: kernel("vr_box_wrap_h"),
                vr_box_clamp_v: kernel("vr_box_clamp_v"),
                vr_finish: kernel("vr_finish"),
                track_matte: kernel("track_matte"),
                ewa_homography: kernel("ewa_homography"),
                warp_synthesize_edges: kernel("warp_synthesize_edges"),
                hist_clear: hpipe(&hist_pl2, "hist_clear"),
                hist_accum: hpipe(&hist_pl2, "hist_accum"),
                hist_solve_auto: hpipe(&hist_pl3, "hist_solve_auto"),
                auto_midtone_accum: hpipe(&hist_pl3, "auto_midtone_accum"),
                hist_solve_midtones: hpipe(&hist_pl3, "hist_solve_midtones"),
                auto_apply: hpipe(&hist_pl3, "auto_apply"),
                hist_solve_sh: hpipe(&hist_pl3, "hist_solve_sh"),
                sh_apply: hpipe(&hist_pl3, "sh_apply"),
                sh_clip_apply: hpipe(&hist_pl3, "sh_clip_apply"),
                spill_auto_apply: hpipe(&hist_pl3, "spill_auto_apply"),
                hist_g0,
                hist_g1,
                hist_g2,
                no_picture,
                dummy_dst,
                dummy_rw: dummy_buf("kerf-vfx-dummy-rw"),
                layout,
            }
        });
        built
            .map_err(|error| eprintln!("kerf-fx: look kernels did not build: {error}"))
            .ok()
    }

    pub(super) fn pass(
        &self,
        frame: &mut Frame<'static>,
        pipeline: &wgpu::ComputePipeline,
        src: &Picture,
        aux: Option<&Picture>,
        uniforms: &U,
    ) -> Picture {
        let out = frame.take(src.w, src.h);
        frame.dispatch(
            pipeline,
            &self.layout,
            &uniforms.bytes(),
            (&src.view, &out.view, aux.map(|aux| &aux.view)),
            (src.w.div_ceil(16), src.h.div_ceil(16)),
        );
        out
    }

    pub(super) fn hist_g0(
        &self,
        frame: &Frame<'static>,
        u_bytes: &[u8],
        textures: [&wgpu::TextureView; 3],
    ) -> wgpu::BindGroup {
        let u_buf = frame.uniform_buffer(u_bytes);
        frame
            .gpu()
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kerf-vfx-hist-g0"),
                layout: &self.hist_g0,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: u_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(textures[0]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(textures[1]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(textures[2]),
                    },
                ],
            })
    }

    pub(super) fn hist_g1(
        &self,
        frame: &Frame<'static>,
        rw_buf: &wgpu::Buffer,
        dst: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        frame
            .gpu()
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kerf-vfx-hist-g1"),
                layout: &self.hist_g1,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: rw_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(dst),
                    },
                ],
            })
    }

    pub(super) fn hist_g2(&self, frame: &Frame<'static>, ro_buf: &wgpu::Buffer) -> wgpu::BindGroup {
        frame
            .gpu()
            .device()
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("kerf-vfx-hist-g2"),
                layout: &self.hist_g2,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ro_buf.as_entire_binding(),
                }],
            })
    }
}

pub(super) fn stage(gpu: &'static Gpu) -> Option<&'static Stage> {
    static STAGE: OnceLock<Option<Stage>> = OnceLock::new();
    STAGE.get_or_init(|| Stage::new(gpu)).as_ref()
}
