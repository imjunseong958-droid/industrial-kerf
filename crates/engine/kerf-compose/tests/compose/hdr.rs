//! A sequence finished in HDR: what its frames hold for a master, and what a monitor gets.

use kerf_compose::{Accel, ComposeOptions, Compositor, Frame};
use kerf_lang::parse_document;
use kerf_model::{Catalog, Rate};
use std::path::Path;
use std::process::Command;

fn compositor(document: &str, accel: Accel) -> Compositor {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project;
    Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel,
            ..ComposeOptions::default()
        },
    )
    .expect("composes")
}

fn white(color: &str) -> String {
    format!(
        "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=64x36 audio=48000{color}\n  track V1 video\n    clip g1 gen=solid@1 at=0f dur=24f\n      set color=#ffffff\n"
    )
}

fn code16(frame: &Frame, x: u32, y: u32) -> u16 {
    let at = ((y * frame.width + x) * 8) as usize;
    u16::from_le_bytes([frame.rgba[at], frame.rgba[at + 1]])
}

fn signal(document: &str, accel: Accel) -> f64 {
    let frame = compositor(document, accel).frame16(Rate::FPS_24.time_of(1), 1.0);
    f64::from(code16(&frame, frame.width / 2, frame.height / 2)) / 65535.0
}

#[test]
fn sdr_white_sits_at_reference_white_in_an_hdr_master() {
    for accel in [Accel::Never, Accel::Always] {
        assert_eq!(signal(&white(""), accel), 1.0);
        let pq = signal(&white(" color=rec2100-pq"), accel);
        assert!((pq - 0.58).abs() < 0.005, "{pq}");
        let hlg = signal(&white(" color=rec2100-hlg"), accel);
        assert!((hlg - 0.75).abs() < 0.01, "{hlg}");
    }
}

/// A flat 10-bit PQ signal, as a camera or a grade would leave it.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn pq_footage(dir: &Path, gray: u8) -> String {
    let path = dir.join(format!("pq{gray}.mov"));
    let program = std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let source = format!("color=c=0x{gray:02x}{gray:02x}{gray:02x}:s=320x180:r=24:d=1");
    let output = Command::new(program)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(source)
        .args([
            "-vf",
            "scale=in_range=pc:out_range=tv,format=yuv422p10le,setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084",
            "-c:v",
            "prores_ks",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path.display().to_string()
}

/// The first channel of the file's first pixel, as FFmpeg itself decodes it.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn decoded_signal(path: &str) -> f64 {
    let program = std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let output = Command::new(program)
        .args(["-hide_banner", "-loglevel", "error", "-i", path])
        .args([
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb48le",
            "-",
        ])
        .output()
        .expect("ffmpeg runs");
    f64::from(u16::from_le_bytes([output.stdout[0], output.stdout[1]])) / 65535.0
}

fn over_footage(path: &str, color: &str) -> String {
    format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{path}\" rate=24 dur=24f video=320x180 bits=10 color=rec2100-pq\nsequence s1 rate=24 size=320x180 audio=48000{color}\n  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n"
    )
}

#[test]
fn hdr_footage_keeps_its_highlights_in_an_hdr_sequence_and_comes_down_for_a_monitor() {
    let dir = tempfile::tempdir().expect("a folder");
    // About 1100 cd/m² on the PQ curve, far above SDR white.
    let path = pq_footage(dir.path(), 0xD0);
    let shown = decoded_signal(&path);
    assert!(shown > 0.75, "{shown}");
    for accel in [Accel::Never, Accel::Always] {
        let hdr = over_footage(&path, " color=rec2100-pq");
        let held = signal(&hdr, accel);
        assert!((held - shown).abs() < 0.01, "{held} against {shown}");
        let sdr = signal(&over_footage(&path, ""), accel);
        assert!((sdr - 1.0).abs() < 0.02, "{sdr}");
        // What a monitor gets: no brighter than white, however bright the master.
        let monitor = compositor(&hdr, accel).frame(Rate::FPS_24.time_of(1), 1.0);
        let at = ((90 * monitor.width + 160) * 4) as usize;
        assert!(monitor.rgba[at] > 240, "{}", monitor.rgba[at]);
    }
}

#[test]
fn the_gpu_and_the_cpu_finish_an_hdr_frame_alike() {
    for color in [" color=rec2100-pq", " color=rec2100-hlg"] {
        // Cross-fading colors, some of them mixed, with sizes and opacity on top.
        let document = format!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=160x90 audio=48000{color}\n  track V1 video\n    clip g1 gen=solid@1 at=0f dur=24f\n      set color=#3070c0\n  track V2 video\n    clip g2 gen=solid@1 at=0f dur=24f\n      set color=#e0a040 opacity=0.6 scale=0.5\n"
        );
        let gpu = compositor(&document, Accel::Always);
        let cpu = compositor(&document, Accel::Never);
        let at = Rate::FPS_24.time_of(1);
        let (g, c) = (gpu.frame16(at, 1.0), cpu.frame16(at, 1.0));
        assert_eq!(g.rgba.len(), c.rgba.len());
        for (g, c) in g
            .rgba
            .as_chunks::<2>()
            .0
            .iter()
            .zip(c.rgba.as_chunks::<2>().0.iter())
        {
            let g = u16::from_le_bytes([g[0], g[1]]);
            let c = u16::from_le_bytes([c[0], c[1]]);
            assert!(g.abs_diff(c) <= 64, "{g} against {c} in{color}");
        }
        let (g, c) = (gpu.frame(at, 1.0), cpu.frame(at, 1.0));
        for (g, c) in g.rgba.iter().zip(&c.rgba) {
            assert!(g.abs_diff(*c) <= 2, "{g} against {c} in{color}");
        }
    }
}

#[test]
fn a_frame_kept_for_one_color_is_not_used_for_another() {
    let at = Rate::FPS_24.time_of(1);
    let key = |color: &str| {
        compositor(&white(color), Accel::Never)
            .frame_key(at, 1.0)
            .expect("a key")
    };
    assert_ne!(key(""), key(" color=rec2100-pq"));
    assert_ne!(key(" color=rec2100-hlg"), key(" color=rec2100-pq"));
}

/// A flat 10-bit PQ picture in the color `rgb` of BT.2020, with what its signal is as code values.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn flat_footage(dir: &Path, name: &str, rgb: &str) -> String {
    let path = dir.join(format!("{name}.mov"));
    let program = std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let output = Command::new(program)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("color=c=0x{rgb}:s=128x72:r=24:d=1"))
        .args([
            "-vf",
            "scale=in_range=pc:out_range=tv:out_color_matrix=bt2020nc,format=yuv422p10le,setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084",
            "-c:v",
            "prores_ks",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg runs");
    assert!(output.status.success());
    path.display().to_string()
}

/// The signal of each channel in the middle of a frame.
fn signals(document: &str, accel: Accel) -> [f64; 3] {
    let frame = compositor(document, accel).frame16(Rate::FPS_24.time_of(1), 1.0);
    let at = ((frame.height / 2 * frame.width + frame.width / 2) * 8) as usize;
    [0, 2, 4].map(|channel| {
        f64::from(u16::from_le_bytes([
            frame.rgba[at + channel],
            frame.rgba[at + channel + 1],
        ])) / 65535.0
    })
}

fn pq_document(path: &str, fx: &str) -> String {
    let line = if fx.is_empty() {
        String::new()
    } else {
        format!("      fx {fx}\n")
    };
    format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{path}\" rate=24 dur=24f video=128x72 bits=10 color=rec2100-pq\nsequence s1 rate=24 size=128x72 audio=48000 color=rec2100-pq\n  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n{line}"
    )
}

/// Whether frames with `fx` on it would run on the GPU at all.
fn has_gpu_path(document: &str) -> bool {
    compositor(document, Accel::Always).draws_on_gpu(Rate::FPS_24.time_of(1), 1.0)
}

#[test]
fn kernel_fx_keeps_hdr_highlights_and_wide_gamut_colors() {
    let dir = tempfile::tempdir().expect("a folder");
    let low = flat_footage(dir.path(), "low", "C0C0C0");
    let high = flat_footage(dir.path(), "high", "E0E0E0");
    let wide = flat_footage(dir.path(), "wide", "00C000");

    let plain_low = signals(&pq_document(&low, ""), Accel::Never)[1];
    let plain_high = signals(&pq_document(&high, ""), Accel::Never)[1];
    // SDR white is at 0.58; both values are far above SDR white and remain distinct.
    assert!(
        plain_low > 0.68 && plain_high > 0.78,
        "{plain_low} {plain_high}"
    );

    for fx in [
        "kernel.fx@1 stdlib=\"grade.basic\" p0=0.0 p1=1.0 p2=1.0",
        "kernel.fx@1 stdlib=\"grade.exposure\" p0=0.0 p1=1.0",
        "kernel.fx@1 stdlib=\"grade.cdl\"",
        "kernel.fx@1 op=blur p0=2",
        "kernel.fx@1 op=unsharp p0=0.8 p1=2",
    ] {
        for accel in [Accel::Never, Accel::Always] {
            let a = signals(&pq_document(&low, fx), accel)[1];
            let b = signals(&pq_document(&high, fx), accel)[1];
            assert!(a > 0.65 && b > 0.75, "{fx} on {accel:?}: {a} {b}");
            assert!(b - a > 0.07, "{fx} on {accel:?}: {a} {b}");
        }
    }

    // Exposure grading lowers HDR highlights identically on CPU and GPU.
    let graded_doc = pq_document(&high, "kernel.fx@1 stdlib=\"grade.basic\" p0=-1.0");
    let cpu = signals(&graded_doc, Accel::Never)[1];
    let gpu = signals(&graded_doc, Accel::Always)[1];
    assert!(cpu < plain_high - 0.02, "{cpu} of {plain_high}");
    assert!((cpu - gpu).abs() < 0.005, "{cpu} on CPU, {gpu} on GPU");

    // Wide-gamut BT.2020 green passes through linear-light kernel.fx without BT.709 clipping.
    let plain_green = signals(&pq_document(&wide, ""), Accel::Never);
    assert!(
        plain_green[0] < 0.1 && plain_green[2] < 0.1 && plain_green[1] > 0.7,
        "{plain_green:?}"
    );
    for fx in [
        "kernel.fx@1 stdlib=\"grade.exposure\" p0=0.0 p1=1.0",
        "kernel.fx@1 stdlib=\"grade.cdl\"",
        "kernel.fx@1 op=blur p0=2",
    ] {
        for accel in [Accel::Never, Accel::Always] {
            let held = signals(&pq_document(&wide, fx), accel);
            for (ch, (h, p)) in held.iter().zip(&plain_green).enumerate() {
                assert!(
                    (h - p).abs() < 0.02,
                    "{fx} on {accel:?}: channel {ch} is {h} of {p}"
                );
            }
        }
    }
}

/// A flat HLG picture of those code values, in BT.2020.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn flat_hlg_footage(dir: &Path, name: &str, rgb: &str) -> String {
    let path = dir.join(format!("{name}.mov"));
    let program = std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let output = Command::new(program)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("color=c=0x{rgb}:s=128x72:r=24:d=1"))
        .args([
            "-vf",
            "scale=in_range=pc:out_range=tv:out_color_matrix=bt2020nc,format=yuv422p10le,setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=arib-std-b67",
            "-c:v",
            "prores_ks",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg runs");
    assert!(output.status.success());
    path.display().to_string()
}

fn hlg_document(path: &str, fx: &str) -> String {
    let line = if fx.is_empty() {
        String::new()
    } else {
        format!("      fx {fx}\n")
    };
    format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{path}\" rate=24 dur=24f video=128x72 bits=10 color=rec2100-hlg\nsequence s1 rate=24 size=128x72 audio=48000 color=rec2100-hlg\n  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n{line}"
    )
}

#[test]
fn the_gpu_draws_hlg_footage_through_kernel_fx_as_the_cpu_does() {
    let dir = tempfile::tempdir().expect("a folder");
    let bright = flat_hlg_footage(dir.path(), "bright", "E8E8E8");
    let at = Rate::FPS_24.time_of(1);
    for fx in [
        "kernel.fx@1 stdlib=\"grade.basic\" p0=-0.3 p1=1.1 p2=0.9",
        "kernel.fx@1 stdlib=\"grade.exposure\" p0=0.2 p1=1.1",
        "kernel.fx@1 stdlib=\"grade.cdl\" p0=1.05 p1=0.98 p2=1.02",
        "kernel.fx@1 op=blur p0=2",
        "kernel.fx@1 op=unsharp p0=1.0 p1=2",
    ] {
        let document = hlg_document(&bright, fx);
        let (gpu, cpu) = (
            compositor(&document, Accel::Always),
            compositor(&document, Accel::Never),
        );
        if !gpu.draws_on_gpu(at, 1.0) {
            assert!(
                !has_gpu_path(&hlg_document(&bright, "kernel.fx@1 op=blur p0=2")),
                "{fx}"
            );
            return;
        }
        let (on_gpu, on_cpu) = (gpu.frame16(at, 1.0), cpu.frame16(at, 1.0));
        let (x, y) = (on_gpu.width / 2, on_gpu.height / 2);
        let (a, b) = (code16(&on_gpu, x, y), code16(&on_cpu, x, y));
        assert!(a.abs_diff(b) < 300, "{fx}: {a} on the GPU, {b} on the CPU");
    }
}

/// A picture that moves, as an HLG signal in BT.2020.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn moving_hlg_footage(dir: &Path) -> String {
    let path = dir.join("moving-hlg.mov");
    let program = std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let filter = "scale=in_range=pc:out_range=tv:out_color_matrix=bt2020nc,format=yuv422p10le,setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=arib-std-b67";
    let output = Command::new(program)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=s=128x72:r=24:d=1")
        .args(["-vf", filter, "-c:v", "prores_ks"])
        .arg(&path)
        .output()
        .expect("ffmpeg runs");
    assert!(output.status.success());
    path.display().to_string()
}

/// How far two frames of 16 bits are apart: the mean of their codes' differences, and the share of
/// them further apart than 2 of an 8-bit frame's 255.
fn codes_apart(a: &Frame, b: &Frame) -> (f64, f64) {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let codes = |frame: &Frame| -> Vec<u16> {
        let pairs = frame.rgba.as_chunks::<2>().0.iter();
        pairs.map(|code| u16::from_le_bytes(*code)).collect()
    };
    let (a, b) = (codes(a), codes(b));
    let apart = a.iter().zip(&b).map(|(a, b)| a.abs_diff(*b));
    let sum: f64 = apart.clone().map(f64::from).sum();
    let off = apart.filter(|apart| *apart > 514).count();
    (sum / a.len() as f64, off as f64 / a.len() as f64)
}

const HDR_KERNEL_EFFECTS: &[&str] = &[
    "      fx kernel.fx@1 stdlib=\"grade.basic\" p0=0.3 p1=1.2 p2=1.15\n",
    "      fx kernel.fx@1 stdlib=\"grade.cdl\" p0=1.1 p1=0.95 p2=1.05 p6=1.05 p7=1.1\n",
    "      fx kernel.fx@1 stdlib=\"grade.teal_orange\" p0=0.65\n",
    "      fx kernel.fx@1 stdlib=\"optics.lens_distort\" p0=0.2 p1=0.05\n",
    "      fx kernel.fx@1 op=blur p0=3\n",
    "      fx kernel.fx@1 op=unsharp p0=1.2 p1=2.0\n",
    "      fx kernel.fx@1 op=bloom p0=0.8 p1=0.4 p2=0.8 p3=16 p4=0.4 c0=#88ccff\n",
];

#[test]
fn the_gpu_draws_an_hdr_picture_through_an_effect_as_the_cpu_does() {
    let dir = tempfile::tempdir().expect("a folder");
    let hlg = moving_hlg_footage(dir.path());
    let at = Rate::FPS_24.time_of(11);
    if !has_gpu_path(&hlg_document(&hlg, "kernel.fx@1 op=blur p0=2")) {
        eprintln!("no GPU: nothing to compare");
        return;
    }
    let plain = compositor(&hlg_document(&hlg, ""), Accel::Never).frame16(at, 1.0);
    let over_white = plain.rgba.as_chunks::<8>().0.iter();
    let over_white = over_white.filter(|pixel| u16::from_le_bytes([pixel[2], pixel[3]]) > 52000);
    assert!(
        over_white.count() > 200,
        "the footage should go over SDR white"
    );
    let alone = compositor(&hlg_document(&hlg, ""), Accel::Always).frame16(at, 1.0);
    let (alone, alone_off) = codes_apart(&alone, &plain);
    for lines in HDR_KERNEL_EFFECTS {
        let fx = lines.lines().last().unwrap_or(lines).trim();
        let document = format!("{}{lines}", hlg_document(&hlg, ""));
        let gpu = compositor(&document, Accel::Always);
        let cpu = compositor(&document, Accel::Never);
        assert!(gpu.draws_on_gpu(at, 1.0), "{fx} goes to the CPU");
        let (on_gpu, on_cpu) = (gpu.frame16(at, 1.0), cpu.frame16(at, 1.0));
        let (mean, off) = codes_apart(&on_gpu, &on_cpu);
        assert!(
            mean < alone * 2.0 + 30.0 && off < alone_off + 0.005,
            "{fx}: mean {mean:.1} of 65535, {:.3}% off by more than 514",
            off * 100.0
        );
        let (moved, _) = codes_apart(&on_cpu, &plain);
        assert!(moved > 200.0, "{fx} does nothing to this picture: {moved}");
        assert!(gpu.draws_on_gpu(at, 1.0), "{fx} failed the device");
    }
}
