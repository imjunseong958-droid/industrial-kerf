//! End-to-end integration and CPU/GPU parity tests for programmable kernels (`kernel.fx`),
//! 3D camera-attached 4-AOV optical pipelines (`depth`, `normal`, `velocity`, `ids`), unified
//! non-`map` operators (`blur`, `unsharp`, `bloom`, `bokeh`, `sdf_outline`), operator-monoid
//! multi-stage fusion, and programmable binary transitions (`kernel.transition`).

use kerf_compose::{Accel, ComposeOptions, Compositor, Frame, Pass};
use kerf_lang::parse_document;
use kerf_model::{Catalog, Rate};

fn render(document: &str, accel: Accel, frame_idx: i64) -> Frame {
    render_pass(document, accel, Pass::Picture, frame_idx)
}

fn render_pass(document: &str, accel: Accel, pass: Pass, frame_idx: i64) -> Frame {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("parse failed: {errors:?}"))
        .project;
    let comp = Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel,
            pass,
            ..ComposeOptions::default()
        },
    )
    .expect("compositor builds");
    let at = Rate::FPS_24.time_of(frame_idx);
    comp.frame(at, 1.0)
}

fn max_channel_diff(a: &Frame, b: &Frame) -> u8 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    a.rgba
        .iter()
        .zip(b.rgba.iter())
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

fn mean_channel_diff(a: &Frame, b: &Frame) -> f64 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mut sum_diff = 0u64;
    let pixels = (a.width as usize * a.height as usize).max(1) as f64;
    for (pa, pb) in a
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.rgba.as_chunks::<4>().0.iter())
    {
        let d = (0..3).map(|c| pa[c].abs_diff(pb[c])).max().unwrap_or(0);
        sum_diff += u64::from(d);
    }
    sum_diff as f64 / pixels
}

fn mean_rgb(f: &Frame) -> [f64; 3] {
    let mut sums = [0.0f64; 3];
    let n = (f.width as usize * f.height as usize).max(1) as f64;
    for px in f.rgba.as_chunks::<4>().0 {
        sums[0] += f64::from(px[0]);
        sums[1] += f64::from(px[1]);
        sums[2] += f64::from(px[2]);
    }
    [sums[0] / n, sums[1] / n, sums[2] / n]
}

fn pixel(f: &Frame, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * f.width + x) * 4) as usize;
    [f.rgba[i], f.rgba[i + 1], f.rgba[i + 2], f.rgba[i + 3]]
}

#[test]
fn programmable_kernel_fx_fuses_chain_and_matches_cpu_gpu_parity() {
    let doc = r#"kerf 1
project name="KernelFxFusion"
sequence main rate=24 size=160x90
  track V1 video
    clip bg gen=solid@1 at=0f dur=24f
      set color=#cc6633
      fx kernel.fx@1 code="let s = lin_to_srgb(color.xyz); vec4(srgb_to_lin(clamp(s * vec3(1.1, 0.9, 1.2) + vec3(p0), vec3(0.0), vec3(1.0))), color.w)" p0=0.04
      fx kernel.fx@1 stdlib="grade.teal_orange" p0=0.6
      fx kernel.fx@1 stdlib="grade.vignette" p0=0.55 p1=0.4
"#;
    let cpu = render(doc, Accel::Never, 6);
    let center = ((45 * 160 + 80) * 4) as usize;
    let corner = ((4 * 160 + 4) * 4) as usize;
    assert!(
        cpu.rgba[center] > cpu.rgba[corner] + 15,
        "vignette + fused chain should keep center brighter than corner: center={:?} corner={:?}",
        &cpu.rgba[center..center + 3],
        &cpu.rgba[corner..corner + 3]
    );

    if kerf_gpu::shared().is_some() {
        let gpu = render(doc, Accel::Always, 6);
        let diff = max_channel_diff(&cpu, &gpu);
        assert!(
            diff <= 2,
            "CPU vs GPU parity exceeded tolerance on fused kernel.fx chain: max_diff={diff}"
        );
    }
}

#[test]
fn camera_attached_3d_aov_optical_pipeline_reads_depth_normal_and_velocity() {
    let base_scene = r#"kerf 1
project name="CameraAovOptics"
sequence main rate=24 size=160x90
  track V1 video
    clip near_box gen=mesh@1 at=0f dur=24f
      set kind=box width=0.55 height=0.55 length=0.55 color=#e05030 z=0.3 x={0f:-0.25 23f:0.25} rotate_y={0f:-25 23f:25} rotate_x=15
  track V2 video
    clip far_ball gen=mesh@1 at=0f dur=24f
      set kind=ball width=0.75 height=0.75 length=0.75 color=#3080e0 z=1.4 x=0.30
  track V3 video
    clip key_light gen=light@1 at=0f dur=24f
      set kind=directional x=0.5 y=-0.6 z=0.8 intensity=1.4
  track V4 video
    clip cam gen=camera@1 at=0f dur=24f
      set fov=40
"#;
    let with_camera_optics = format!(
        "{base_scene}      fx kernel.fx@1 stdlib=\"optics.depth_fog\" p0=0.75 p1=0.15 c0=#a8c8f0\n      fx kernel.fx@1 stdlib=\"optics.normal_relight\" p0=0.7 p1=-0.4 p2=0.8 p3=0.6 c0=#ffe0b0\n      fx kernel.fx@1 stdlib=\"optics.velocity_blur\" p0=1.2\n"
    );

    let plain_cpu = render(base_scene, Accel::Never, 10);
    let optics_cpu = render(&with_camera_optics, Accel::Never, 10);

    // Depth fog adds cool blue-white atmosphere to the far background while preserving rich 3D
    // tonal variation across the moving foreground box and background sphere.
    let m_plain = mean_rgb(&plain_cpu);
    let m_optics = mean_rgb(&optics_cpu);
    assert!(
        m_optics[2] > m_plain[2] + 30.0 && m_optics[0] < 210.0 && m_optics[2] < 245.0,
        "camera Depth+Normal+Velocity AOV pipeline must modulate 3D scene without clipping: plain={m_plain:?} optics={m_optics:?}"
    );
    let unique_r: std::collections::BTreeSet<u8> = optics_cpu
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[0])
        .collect();
    assert!(
        unique_r.len() > 20,
        "camera AOV render should preserve rich 3D tonal variation, got only {} unique R values",
        unique_r.len()
    );

    if kerf_gpu::shared().is_some() {
        let optics_gpu = render(&with_camera_optics, Accel::Always, 10);
        let mean_diff = mean_channel_diff(&optics_cpu, &optics_gpu);
        assert!(
            mean_diff < 2.5,
            "CPU vs GPU parity on 3D Camera AOV Optical Pipeline diverged: mean_diff={mean_diff}"
        );
    }
}

#[test]
fn camera_4th_aov_ids_isolates_3d_mesh_with_cpu_gpu_parity() {
    let base_scene = r#"kerf 1
project name="CameraIdsAov"
sequence main rate=24 size=160x90
  track V1 video
    clip left_box gen=mesh@1 at=0f dur=24f
      set kind=box width=0.55 height=0.55 length=0.55 color=#e03020 z=0.4 x=-0.32 rotate_y=-20 rotate_x=10
  track V2 video
    clip right_ball gen=mesh@1 at=0f dur=24f
      set kind=ball width=0.55 height=0.55 length=0.55 color=#2060e0 z=0.4 x=0.32
  track V3 video
    clip key_light gen=light@1 at=0f dur=24f
      set kind=directional x=0.0 y=-0.4 z=0.9 intensity=1.5
  track V4 video
    clip cam gen=camera@1 at=0f dur=24f
      set fov=40
"#;
    let plain = render(base_scene, Accel::Never, 6);
    let ids_frame = render_pass(base_scene, Accel::Never, Pass::Ids, 6);

    // Find a solid interior pixel on the left box and on the right ball.
    let (lx, ly) = (44, 45);
    let (rx, ry) = (116, 45);
    let left_id = pixel(&ids_frame, lx, ly);
    let right_id = pixel(&ids_frame, rx, ry);
    assert!(
        left_id[3] > 200 && right_id[3] > 200 && left_id[..3] != right_id[..3],
        "expected distinct Pass::Ids colors for left_box and right_ball: left={left_id:?} right={right_id:?}"
    );
    let left_plain = pixel(&plain, lx, ly);
    let right_plain = pixel(&plain, rx, ry);
    assert!(
        left_plain[0] > left_plain[2] + 40 && right_plain[2] > right_plain[0] + 40,
        "base scene should have red left box and blue right ball: left={left_plain:?} right={right_plain:?}"
    );

    let target_hex = format!("#{:02x}{:02x}{:02x}", left_id[0], left_id[1], left_id[2]);
    let isolated_doc = format!(
        "{base_scene}      fx kernel.fx@1 stdlib=\"optics.id_isolate\" c0={target_hex} p0=0.12 p1=1.0 p2=0.75\n"
    );
    let iso_cpu = render(&isolated_doc, Accel::Never, 6);
    let left_iso = pixel(&iso_cpu, lx, ly);
    let right_iso = pixel(&iso_cpu, rx, ry);

    // Target mesh (`left_box`) stays vivid red (matches plain picture).
    assert!(
        left_iso[0].abs_diff(left_plain[0]) <= 3 && left_iso[0] > left_iso[2] + 40,
        "isolated left_box should preserve vivid color: plain={left_plain:?} isolated={left_iso:?}"
    );
    // Non-target mesh (`right_ball`) is desaturated and dimmed sharply.
    let right_chroma = right_iso[2].abs_diff(right_iso[0]);
    assert!(
        right_chroma <= 3 && right_iso[2] + 35 < right_plain[2],
        "non-target right_ball should be desaturated and dimmed: plain={right_plain:?} isolated={right_iso:?}"
    );

    if kerf_gpu::shared().is_some() {
        let iso_gpu = render(&isolated_doc, Accel::Always, 6);
        let mean_diff = mean_channel_diff(&iso_cpu, &iso_gpu);
        assert!(
            mean_diff < 2.5,
            "CPU vs GPU parity on Pass::Ids 4th AOV (`optics.id_isolate`) diverged: mean_diff={mean_diff}"
        );
    }
}

#[test]
fn kernel_fx_unified_ops_blur_unsharp_bloom_bokeh_sdf_outline_match_cpu_gpu_parity() {
    // High-contrast scene: bright center square over dark navy background, nested so clip effects
    // see the full composite picture. (`sequence main` must come first as the program sequence.)
    let base_nested = |fx_lines: &str| -> String {
        format!(
            r#"kerf 1
project name="UnifiedOps"
sequence main rate=24 size=160x90
  track V1 video
    clip c1 seq=inner src=0f at=0f dur=24f
{fx_lines}sequence inner rate=24 size=160x90
  track V1 video
    clip bg gen=solid@1 at=0f dur=24f
      set color=#182030
  track V2 video
    clip sq gen=solid@1 at=0f dur=24f
      set color=#ffffff scale=0.25
"#
        )
    };

    let plain = render(&base_nested(""), Accel::Never, 4);

    // 1. op=blur (Dual Kawase multiscale pyramid blur)
    let blur_doc = base_nested("      fx kernel.fx@1 op=blur p0=6\n");
    let blur_cpu = render(&blur_doc, Accel::Never, 4);
    // Just outside the sharp square border, blur spreads light from the white square into dark bg.
    let border_plain = pixel(&plain, 56, 45);
    let border_blur = pixel(&blur_cpu, 56, 45);
    assert!(
        border_blur[0] > border_plain[0] + 15,
        "op=blur should soften edges outward: plain={border_plain:?} blur={border_blur:?}"
    );
    if kerf_gpu::shared().is_some() {
        let blur_gpu = render(&blur_doc, Accel::Always, 4);
        let diff = max_channel_diff(&blur_cpu, &blur_gpu);
        assert!(diff <= 2, "op=blur CPU/GPU parity failed: max_diff={diff}");
    }

    // 2. op=unsharp (pyramid unsharp mask with threshold)
    let unsharp_doc = base_nested(
        "      fx kernel.fx@1 op=blur p0=2\n      fx kernel.fx@1 op=unsharp p0=1.5 p1=2.0 p2=0.01\n",
    );
    let soft_only = render(
        &base_nested("      fx kernel.fx@1 op=blur p0=2\n"),
        Accel::Never,
        4,
    );
    let unsharp_cpu = render(&unsharp_doc, Accel::Never, 4);
    assert!(
        max_channel_diff(&soft_only, &unsharp_cpu) > 10,
        "op=unsharp should visibly sharpen blurred edges"
    );
    if kerf_gpu::shared().is_some() {
        let unsharp_gpu = render(&unsharp_doc, Accel::Always, 4);
        let diff = max_channel_diff(&unsharp_cpu, &unsharp_gpu);
        assert!(
            diff <= 2,
            "op=unsharp CPU/GPU parity failed: max_diff={diff}"
        );
    }

    // 3. op=bloom (multiscale HDR anamorphic optical bloom)
    let bloom_doc =
        base_nested("      fx kernel.fx@1 op=bloom p0=0.4 p1=0.3 p2=1.4 p3=18 p4=0.5 c0=#88ddff\n");
    let bloom_cpu = render(&bloom_doc, Accel::Never, 4);
    let halo_plain = pixel(&plain, 48, 45);
    let halo_bloom = pixel(&bloom_cpu, 48, 45);
    assert!(
        halo_bloom[2] > halo_plain[2] + 15,
        "op=bloom should emit cyan-tinted optical halo into surround: plain={halo_plain:?} bloom={halo_bloom:?}"
    );
    if kerf_gpu::shared().is_some() {
        let bloom_gpu = render(&bloom_doc, Accel::Always, 4);
        let diff = max_channel_diff(&bloom_cpu, &bloom_gpu);
        assert!(diff <= 3, "op=bloom CPU/GPU parity failed: max_diff={diff}");
    }

    // 4. op=bokeh (SVD low-rank polygonal aperture bokeh)
    let bokeh_doc = base_nested("      fx kernel.fx@1 op=bokeh p0=5 p1=6 p2=15\n");
    let bokeh_cpu = render(&bokeh_doc, Accel::Never, 4);
    let bokeh_edge = pixel(&bokeh_cpu, 57, 45);
    assert!(
        bokeh_edge[0] > border_plain[0] + 10,
        "op=bokeh should convolve bright square with polygonal PSF: plain={border_plain:?} bokeh={bokeh_edge:?}"
    );
    if kerf_gpu::shared().is_some() {
        let bokeh_gpu = render(&bokeh_doc, Accel::Always, 4);
        let diff = max_channel_diff(&bokeh_cpu, &bokeh_gpu);
        assert!(diff <= 2, "op=bokeh CPU/GPU parity failed: max_diff={diff}");
    }

    // 5. op=sdf_outline (JFA alpha distance outline)
    let outline_doc = r#"kerf 1
project name="SdfOutlineOp"
sequence main rate=24 size=160x90
  track V1 video
    clip fg gen=solid@1 at=0f dur=24f
      set color=#2266dd
      mask m rect=0.35,0.3,0.65,0.7
      fx kernel.fx@1 op=sdf_outline p0=4 c0=#ffdd22
"#;
    let outline_cpu = render(outline_doc, Accel::Never, 4);
    // Inside mask stays blue; 2px outside mask border (x=54, y=45) is yellow outline; far corner is black.
    let inside = pixel(&outline_cpu, 80, 45);
    let rim = pixel(&outline_cpu, 54, 45);
    let far = pixel(&outline_cpu, 8, 8);
    assert!(
        inside[2] > 180 && inside[0] < 80,
        "sdf_outline must preserve interior fill: {inside:?}"
    );
    assert!(
        rim[0] > 200 && rim[1] > 180 && rim[2] < 80,
        "sdf_outline must draw yellow outline outside alpha contour: {rim:?}"
    );
    assert_eq!(far, [0, 0, 0, 255], "far outside should remain dark");
    if kerf_gpu::shared().is_some() {
        let outline_gpu = render(outline_doc, Accel::Always, 4);
        let diff = max_channel_diff(&outline_cpu, &outline_gpu);
        assert!(
            diff <= 2,
            "op=sdf_outline CPU/GPU parity failed: max_diff={diff}"
        );
    }
}

#[test]
fn programmable_kernel_transition_mixes_and_matches_cpu_gpu_parity() {
    let doc = r#"kerf 1
project name="KernelTransition"
sequence main rate=24 size=160x90
  track V1 video
    clip a gen=solid@1 at=0f dur=24f
      set color=#dd3322
    clip b gen=solid@1 at=24f dur=24f
      set color=#2266dd
    transition t1 from=a to=b fx=kernel.transition@1 dur=12f stdlib="transition.radial_wave" p0=20 p1=0.9
"#;
    let before = render(doc, Accel::Never, 6);
    let mid_cpu = render(doc, Accel::Never, 24);
    let after = render(doc, Accel::Never, 40);

    let m_before = mean_rgb(&before);
    let m_mid = mean_rgb(&mid_cpu);
    let m_after = mean_rgb(&after);

    assert!(
        m_before[0] > 180.0 && m_before[2] < 80.0,
        "before cut should be clip A red: {m_before:?}"
    );
    assert!(
        m_after[2] > 180.0 && m_after[0] < 80.0,
        "after cut should be clip B blue: {m_after:?}"
    );
    assert!(
        m_mid[0] > 40.0 && m_mid[2] > 40.0,
        "midpoint of kernel.transition should blend both A and B: {m_mid:?}"
    );

    if kerf_gpu::shared().is_some() {
        let mid_gpu = render(doc, Accel::Always, 24);
        let diff = max_channel_diff(&mid_cpu, &mid_gpu);
        assert!(
            diff <= 2,
            "CPU vs GPU parity failed on kernel.transition: max_diff={diff}"
        );
    }
}

#[test]
fn all_stdlib_kernels_compile_valid_gpu_compute_pipelines() {
    assert_eq!(
        kerf_kernel::stdlib::ALL.len(),
        32,
        "expected all 32 stdlib kernels"
    );
    assert_eq!(
        kerf_model::kernel_stdlib::ALL.len(),
        kerf_kernel::stdlib::ALL.len(),
        "kerf_model::kernel_stdlib::ALL drifted from kerf_kernel::stdlib::ALL"
    );
    for (meta, k) in kerf_model::kernel_stdlib::ALL
        .iter()
        .zip(kerf_kernel::stdlib::ALL.iter())
    {
        assert_eq!(meta.id, k.id, "stdlib id mismatch");
        assert_eq!(
            meta.summary, k.summary,
            "stdlib summary mismatch for {}",
            k.id
        );
        assert_eq!(
            meta.defaults, k.defaults,
            "stdlib defaults mismatch for {}",
            k.id
        );
        let expected_kind = match k.kind {
            kerf_kernel::stdlib::StdlibKind::Optics => {
                kerf_model::kernel_stdlib::KernelStdlibKind::Optics
            }
            kerf_kernel::stdlib::StdlibKind::Effect => {
                kerf_model::kernel_stdlib::KernelStdlibKind::Effect
            }
            kerf_kernel::stdlib::StdlibKind::Transition => {
                kerf_model::kernel_stdlib::KernelStdlibKind::Transition
            }
        };
        assert_eq!(
            meta.kind, expected_kind,
            "stdlib kind mismatch for {}",
            k.id
        );
    }
    let Some(gpu) = kerf_gpu::shared() else {
        return;
    };
    for entry in kerf_kernel::stdlib::ALL {
        let prog = kerf_kernel::program::CompiledProgram::compile(entry.code)
            .unwrap_or_else(|e| panic!("stdlib `{}` failed to compile: {e}", entry.id));
        let shader = prog.emit_wgsl();
        let aov = shader.inputs.needs_aov_layout();
        gpu.build(|device| {
            let layout = if aov {
                kerf_gpu::aov_kernel_layout(device)
            } else {
                kerf_gpu::kernel_layout(device)
            };
            let module = device.create_shader_module(kerf_gpu::wgpu::ShaderModuleDescriptor {
                label: Some(entry.id),
                source: kerf_gpu::wgpu::ShaderSource::Wgsl(shader.wgsl.into()),
            });
            let pl = device.create_pipeline_layout(&kerf_gpu::wgpu::PipelineLayoutDescriptor {
                label: Some(entry.id),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let _pipe =
                device.create_compute_pipeline(&kerf_gpu::wgpu::ComputePipelineDescriptor {
                    label: Some(entry.id),
                    layout: Some(&pl),
                    module: &module,
                    entry_point: Some("fused"),
                    compilation_options: Default::default(),
                    cache: None,
                });
        })
        .unwrap_or_else(|e| {
            panic!(
                "stdlib `{}` WGSL failed Vulkan compilation: {e:?}",
                entry.id
            )
        });
    }
}
