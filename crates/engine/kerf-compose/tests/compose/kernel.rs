//! End-to-end integration and CPU/GPU parity tests for programmable kernels (`kernel.fx`),
//! 3D camera-attached AOV optical pipelines (`depth`, `normal`, `velocity`), operator-monoid
//! multi-stage fusion, and programmable binary transitions (`kernel.transition`).

use kerf_compose::{Accel, ComposeOptions, Compositor, Frame};
use kerf_lang::parse_document;
use kerf_model::{Catalog, Rate};

fn render(document: &str, accel: Accel, frame_idx: i64) -> Frame {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("parse failed: {errors:?}"))
        .project;
    let comp = Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel,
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
        let mut sum_diff = 0u64;
        let pixels = (optics_cpu.width as usize * optics_cpu.height as usize) as f64;
        for (a, b) in optics_cpu
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(optics_gpu.rgba.as_chunks::<4>().0.iter())
        {
            let d = (0..3).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0);
            sum_diff += u64::from(d);
        }
        let mean_diff = sum_diff as f64 / pixels;
        assert!(
            mean_diff < 2.5,
            "CPU vs GPU parity on 3D Camera AOV Optical Pipeline diverged: mean_diff={mean_diff}"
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
