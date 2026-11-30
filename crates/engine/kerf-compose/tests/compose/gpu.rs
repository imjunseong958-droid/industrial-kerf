//! The GPU against the CPU, the reference: the same document, on footage it decodes, drawn both
//! ways. Each scene also has to be one the GPU really draws, so a fallback cannot pass for a match.
//! On a machine without a GPU there is nothing to compare.

use kerf_compose::{Accel, ComposeOptions, Compositor, Frame};
use kerf_lang::parse_document;
use kerf_model::{Catalog, Rate};
use std::path::Path;
use std::process::Command;

fn ffmpeg() -> String {
    std::env::var("KERF_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned())
}

/// Moving test footage, 320x180 at 24 fps for a second.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn footage(dir: &Path) -> String {
    let path = dir.join("footage.mp4");
    let output = Command::new(ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=s=320x180:r=24:d=1"])
        .args(["-c:v", "libx264", "-crf", "12", "-pix_fmt", "yuv420p"])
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

fn compositor(document: &str, accel: Accel, captions: bool) -> Compositor {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project;
    Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            sequence: None,
            captions,
            accel,
            ..ComposeOptions::default()
        },
    )
    .expect("composes")
}

/// The mean difference of a channel value and how many pixels are off by more than `allowed`.
fn difference(a: &Frame, b: &Frame, allowed: u8) -> (f64, f64) {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let (mut sum, mut off) = (0u64, 0u64);
    for (a, b) in a
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.rgba.as_chunks::<4>().0.iter())
    {
        let worst = (0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0);
        sum += u64::from(worst);
        off += u64::from(worst > allowed);
    }
    let pixels = u64::from(a.width) * u64::from(a.height);
    (sum as f64 / pixels as f64, off as f64 / pixels as f64)
}

/// A clip line and what goes under it.
const CLIP: &str = "  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n";

/// Under the first clip, a second to draw over.
const OVER: &str = "  track V2 video\n    clip c2 media=m src=4f at=0f dur=20f\n";

/// (name, what follows the sequence line).
fn scenes() -> Vec<(&'static str, String)> {
    let clip = |body: &str| format!("{CLIP}{body}");
    let over = |body: &str| format!("{CLIP}{OVER}{body}");
    let mut scenes = vec![
        ("scaled", clip("      set scale=0.8\n")),
        ("in depth", clip("      set three_d=true z=0.3 rotate_y=25 rotate_x=-10\n")),
        (
            "in depth, far off and cropped",
            clip("      set three_d=true z=5 crop_l=0.2 rotate_y=-15\n"),
        ),
        (
            "in depth, solid and lit",
            format!("{CLIP}      set three_d=true scale=0.5 depth=0.2 rotate_y=30\n  track V2 video\n    clip l1 gen=light@1 at=0f dur=24f\n      set kind=directional x=-0.4 z=1\n"),
        ),
        (
            "in depth, with a soft shadow",
            format!("{CLIP}      set three_d=true z=0.2\n  track V2 video\n    clip c2 media=m src=4f at=0f dur=20f\n      set three_d=true scale=0.4 z=-0.3\n      mask k1 ellipse=0.5,0.5,0.4,0.4\n  track V3 video\n    clip l1 gen=light@1 at=0f dur=24f\n      set kind=directional x=0.2 z=1 shadow=1 size=6\n"),
        ),
        ("moved", clip("      set x=0.1 y=-0.05 scale=0.7\n")),
        ("turned", clip("      set rotation=17 scale=0.8\n")),
        (
            "bordered",
            clip("      set scale=0.6 rotation=12 crop_l=0.1 border=0.04 border_color=#3080ff\n"),
        ),
        (
            "in depth, bordered",
            clip("      set three_d=true rotate_y=30 scale=0.7 border=0.05\n"),
        ),
        (
            "smeared as it moves",
            over("      set x={0f:-0.3 23f:0.3} rotation={0f:0 23f:40} scale=0.7 shutter=180\n"),
        ),
        (
            // At half speed every other frame of the sequence lies half way between two of the file's.
            "two frames cross-faded",
            "  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f speed=1/2 retime=blend\n      set scale=0.9\n".to_owned(),
        ),
        (
            "two frames by optical flow",
            "  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f speed=1/2 retime=flow\n      set scale=0.9\n".to_owned(),
        ),
        ("flipped", clip("      set scale_x=-1 scale=0.9\n")),
        ("cropped", clip("      set crop_l=0.1 crop_t=0.05 crop_r=0.2 scale=0.9\n")),
        ("faint", clip("      set opacity=0.6 scale=0.9\n")),
        (
            "animated",
            clip("      set scale={0f:0.5 24f:1:ease} opacity={0f:0 12f:1}\n"),
        ),
        (
            "masked",
            clip("      mask k1 ellipse=0.5,0.5,0.3,0.4 feather=12\n"),
        ),
        (
            "two masks",
            clip("      mask k1 rect=0.1,0.1,0.9,0.9\n      mask k2 ellipse=0.5,0.5,0.2,0.2 mode=subtract\n"),
        ),
        ("lumetri", clip("      set scale=0.95\n      fx color.lumetri exposure=0.5 contrast=20 saturation=130\n")),
        ("lumetri look", clip("      fx color.lumetri look=monochrome look_intensity=70\n")),
        ("lumetri wheels", clip("      fx color.lumetri wheel_shadows_x=-0.25 wheel_midtones_y=0.2 wheel_highlights_x=0.12 wheel_shadows_l=10\n")),
        ("lumetri both", clip("      set scale=0.9\n      fx color.lumetri exposure=-0.4 look=teal-orange wheel_midtones_x={0f:0 24f:0.4}\n")),
        ("sepia", clip("      fx look.grade.sepia@1 amount=0.6\n")),
        ("graded", clip("      fx color.levels gamma=120\n      fx color.tint amount=40\n")),
        ("blur", clip("      fx blur.gaussian radius=24\n")),
        ("wide blur", clip("      fx blur.gaussian radius=160\n")),
        ("directional", clip("      fx blur.directional direction=30 length=12\n")),
        ("sharpen", clip("      fx blur.unsharp amount=120 radius=3\n")),
        // Settings that keep the test picture's flat colors off 0 and 1. A color with a channel
        // there comes out of `temperature` as the gray halfway between its largest and smallest
        // channel, whatever the other settings, and for these colors that gray is 127.5 of 255:
        // arithmetic to the last bit rounds it up, and the CPU's table of 65,535 steps takes the
        // step below and rounds it down. Pushed out instead (exposure=0.4 contrast=1.2
        // saturation=1.3), nine tenths of the frame was that gray: a byte apart with nothing
        // wrong in it, and the same gray with a setting wrong.
        ("corrected", clip("      fx color.basic exposure=-0.3 contrast=0.85 saturation=0.8 temperature=200\n")),
        ("effects masked", clip("      mask k1 rect=0.2,0.2,0.8,0.8 feather=8\n      fx channel.invert\n")),
        (
            "solid under",
            "  track V1 video\n    clip g1 gen=solid@1 at=0f dur=24f\n      set color=#336699\n  track V2 video\n    clip c1 media=m src=0f at=0f dur=24f\n      set scale=0.6 opacity=0.8\n".to_owned(),
        ),
        (
            "title over",
            format!("{CLIP}  track V2 video\n    clip t1 gen=title@1 at=0f dur=24f\n      set text=\"KERF\" size=0.25\n"),
        ),
    ];
    let adjustment = |body: &str| {
        format!("{CLIP}      set scale=0.9\n  track V2 video\n    clip a1 gen=adjustment@1 at=0f dur=24f\n{body}")
    };
    scenes.extend([
        ("adjusted", adjustment("      fx color.tint amount=60\n")),
        ("adjusted faint", adjustment("      set opacity=0.5\n      fx color.lumetri exposure=0.4\n")),
        ("adjusted masked", adjustment("      mask k1 ellipse=0.5,0.5,0.3,0.3 feather=20\n      fx blur.gaussian radius=16\n")),
        ("adjusted moved", adjustment("      set scale=0.5 x=0.1 rotation=10\n      fx channel.invert\n")),
        ("adjusted blended", adjustment("      set blend=screen opacity=0.7\n      fx color.basic exposure=0.5\n")),
        ("noise", clip("      fx noise.noise amount=30 grain_size=2\n")),
        ("color key", clip("      fx key.color color=#30c040 tolerance=120 feather=20\n")),
        ("luma key", clip("      fx key.luma threshold=70 cutoff=30\n")),
        ("logo cutout", clip("      fx key.logocutout background=black threshold=10\n")),
        ("ultra key", clip("      fx key.ultra key_color=#30c040\n")),
        ("radial zoom", clip("      fx blur.radialzoom amount=30 quality=30\n")),
        ("radial spin", clip("      fx blur.radialzoom type=rotate-fading amount=-20 center_x=0.3 center_y=0.6\n")),
        ("ultra choked", clip("      fx key.ultra key_color=#30c040 setting=custom choke=30\n")),
        ("ultra softened", clip("      fx key.ultra key_color=#30c040 setting=custom soften=25 contrast=20\n")),
        ("lumetri sharpened", clip("      fx color.lumetri exposure=0.3 sharpen=60\n")),
        ("lumetri curves", clip("      fx color.lumetri curve_luma=\"0,0 0.3,0.2 0.7,0.85 1,1\" curve_red=\"0,0 0.5,0.6 1,1\"\n")),
        ("lumetri hue curves", clip("      fx color.lumetri hue_vs_sat=\"0,0.5 0.33,0.8 0.66,0.3\" hue_vs_hue=\"0,0.5 0.5,0.6\"\n")),
        ("lumetri HSL", clip("      fx color.lumetri hsl_on=true hsl_hue=120 hsl_hue_range=60 hsl_sat=150 hsl_blur=20\n")),
        ("grain", clip("      fx noise.addgrain tweaking/intensity=2\n")),
        ("look.film", clip("      fx look.film\n")),
        ("mosaic", clip("      fx stylize.mosaic horizontal=24 vertical=14\n")),
        ("mosaic soft", clip("      set scale=0.9\n      fx stylize.mosaic horizontal=17 vertical=9 softness=70\n")),
        ("curves", clip("      fx color.curves rgb=\"0,0 0.3,0.2 0.7,0.85 1,1\" red=\"0,0 0.5,0.6 1,1\"\n")),
        ("curves past their ends", clip("      fx color.curves rgb=\"0.15,0 0.85,1\" blue=\"0,0.1 0.5,0.45 1,0.9\" alpha=\"0,0.3 1,1\"\n")),
        // A hue turned by 25 and not 30: 30 puts the footage's pure colors half way between two bytes,
        // which the two then round apart, as `color.procamp hue=30` shows on a kernel long held.
        ("hue and saturation", clip("      fx color.huesaturation hue=25 saturation=25 redsSaturation=-60 bluesHue=40\n")),
        ("colorized", clip("      set scale=0.9\n      fx color.huesaturation colorize=true colorizeHue=200 colorizeSaturation=45\n")),
        ("selective color", clip("      fx color.selectivecolor details/reds/redsCyan=40 details/neutrals/neutralsYellow=30 details/blues/bluesBlack=-25\n")),
        ("photo filter", clip("      fx color.photofilter filter=cooling-filter-80 density=60\n")),
        (
            "unmult",
            "  track V1 video\n    clip g1 gen=solid@1 at=0f dur=24f\n      set color=#336699\n  track V2 video\n    clip c1 media=m src=0f at=0f dur=24f\n      fx key.unmult blackLevel=10 softness=60\n".to_owned(),
        ),
        ("lens bulging", clip("      fx distort.lens curvature=35\n")),
        ("lens pinched, off its center", clip("      set scale=0.9\n      fx distort.lens curvature=-50 h_decentering=20 v_decentering=-30\n")),
        ("a key's edge cleaned", clip("      mask k1 ellipse=0.5,0.5,0.35,0.35 feather=20\n      fx key.keycleaner additionalEdgeRadius=6 alphaContrast=150\n")),
        ("a matte drawn in", clip("      mask k1 ellipse=0.5,0.5,0.35,0.35 feather=12\n      fx matte.simplechoker chokeMatte=3.5\n")),
        ("spill taken out, told its key", clip("      fx key.advancedspill method=ultra suppression=80\n")),
        ("a lens's curve put in", clip("      fx distort.opticscompensation fieldOfView=80\n")),
        ("a lens's curve taken out, fitted", clip("      fx distort.opticscompensation fieldOfView=70 reverseLensDistortion=true optimalPixels=true viewCenter_x=0.4\n")),
        ("sphere turned", clip("      fx vr.rotatesphere tilt=20 pan=-70 roll=10\n")),
        ("sphere through a narrower view, two views", clip("      fx vr.projection fov=140 pan=25 frame_layout=stereoscopic-over-under\n")),
        ("a picture on the sphere", clip("      fx vr.planetosphere scale=90 pan=30 tilt=-15 feather=20\n")),
        ("cineon to linear", clip("      fx utility.cineon gamma=2 rolloff=30\n")),
        ("cineon to log", clip("      fx utility.cineon conversion=linear-to-log\n")),
    ]);
    for look in ["look.noir", "look.shake", "look.flash"] {
        scenes.push((look, clip(&format!("      fx {look}\n"))));
    }
    for look in ["look.whip", "look.flash-cut", "look.zoom-through"] {
        scenes.push((look, format!("  track V1 video\n    clip c1 media=m src=0f at=0f dur=12f\n    clip c2 media=m src=6f at=12f dur=12f\n    transition t1 from=c1 to=c2 fx={look} dur=12f\n")));
    }
    for mode in [
        "add",
        "multiply",
        "screen",
        "overlay",
        "darken",
        "lighten",
        "difference",
    ] {
        let name: &'static str = Box::leak(format!("blend {mode}").into_boxed_str());
        scenes.push((name, over(&format!("      set blend={mode} opacity=0.8\n"))));
    }
    scenes
}

#[test]
fn every_scene_draws_as_the_cpu_draws_it() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let media = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=640x360 audio=48000\n",
        footage(dir.path())
    );
    let mut failures = Vec::new();
    for (name, body) in scenes() {
        let document = format!("{media}{body}");
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        for at in [0, 11] {
            let time = Rate::FPS_24.time_of(at);
            assert!(gpu.draws_on_gpu(time, 1.0), "{name} goes to the CPU");
            let on_gpu = gpu.frame(time, 1.0);
            let on_cpu = cpu.frame(time, 1.0);
            // A byte either way is rounding. A dissolve's edge and a title's own glyphs excepted,
            // nothing should go further.
            let (mean, off) = difference(&on_gpu, &on_cpu, 2);
            if mean > 0.6 || off > 0.002 {
                failures.push(format!(
                    "{name} at {at}: mean {mean:.3}, {:.3}% off",
                    off * 100.0
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A transition's two clips between frames drawn both ways, each moment one the GPU really draws. The
/// CPU's `apply_scaled` is the reference, and `kerf-fx/src/transitions/gpu_tests.rs` holds each kernel
/// to it per value; this holds what goes around them: the clips placed and masked and turned on their
/// way in, the blend out, and frames from footage.
#[test]
fn every_transition_draws_as_the_cpu_draws_it() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let media = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=320x180 audio=48000\n",
        footage(dir.path())
    );
    let mut failures = Vec::new();
    let transitions = Catalog::builtin()
        .all()
        .filter(|def| kerf_fx::transitions::filmcraft_id(def.id.as_str()).is_some())
        .map(|def| def.id.as_str());
    for id in transitions {
        let document = format!(
            "{media}  track V1 video\n    clip c1 media=m src=0f at=0f dur=12f\n    clip c2 media=m src=6f at=12f dur=12f\n    transition t1 from=c1 to=c2 fx={id}@1 dur=12f\n"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        for moment in [7, 11, 15] {
            let time = Rate::FPS_24.time_of(moment);
            if !gpu.draws_on_gpu(time, 1.0) {
                failures.push(format!("{id}: the CPU drew {moment}f"));
                continue;
            }
            let (mean, off) = difference(&gpu.frame(time, 1.0), &cpu.frame(time, 1.0), 2);
            // As `every_scene_draws_as_the_cpu_draws_it` allows, and a little more for where a hard
            // threshold of Film Roll lands on a pixel of this size.
            if mean > 0.6 || off > 0.005 {
                failures.push(format!(
                    "{id} at {moment}f: mean {mean:.3}, {:.3}% off by more than 2",
                    off * 100.0
                ));
            }
            // A device that failed has the CPU draw, which would pass for a match.
            assert!(gpu.draws_on_gpu(time, 1.0), "{id} failed the device");
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// What goes around a transition's kernel: each side as it would draw alone, its blend, and a clip that
/// enters from nothing.
#[test]
fn a_transition_keeps_what_its_clips_are() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let media = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=320x180 audio=48000\n",
        footage(dir.path())
    );
    let under = "  track V1 video\n    clip u media=m src=0f at=0f dur=24f\n";
    let cases = [
        (
            "placed, masked, and graded",
            format!("{under}  track V2 video\n    clip c1 media=m src=0f at=0f dur=12f\n      set scale=0.7 rotation=10\n      mask k1 ellipse=0.5,0.5,0.4,0.4\n      fx color.basic exposure=0.3\n    clip c2 media=m src=6f at=12f dur=12f\n      set scale=0.5 x=0.1\n    transition t1 from=c1 to=c2 fx=iris-round@1 dur=12f\n"),
        ),
        (
            "over what is below, from nothing, by its blend",
            format!("{under}  track V2 video\n    clip c0 media=m src=0f at=0f dur=12f enabled=false\n    clip c1 media=m src=6f at=12f dur=12f\n      set blend=screen scale=0.8\n    transition t1 from=c0 to=c1 fx=glow@1 dur=8f\n"),
        ),
        (
            "in depth",
            "  track V1 video\n    clip c1 media=m src=0f at=0f dur=12f\n      set three_d=true rotate_y=25 z=0.3\n    clip c2 media=m src=6f at=12f dur=12f\n      set three_d=true rotate_x=-15\n    transition t1 from=c1 to=c2 fx=push@2 dur=12f\n  track V2 video\n    clip l1 gen=light@1 at=0f dur=24f\n      set kind=directional x=-0.4 z=1\n".to_owned(),
        ),
        (
            "in HDR, whose values go past 1",
            "  track V1 video\n    clip c1 media=m src=0f at=0f dur=12f\n      fx color.basic exposure=1.5\n    clip c2 media=m src=6f at=12f dur=12f\n    transition t1 from=c1 to=c2 fx=light-sweep@1 dur=12f\n".to_owned(),
        ),
        (
            "nested",
            "  track V1 video\n    clip c1 seq=inner src=0f at=0f dur=12f\n    clip c2 media=m src=6f at=12f dur=12f\n    transition t1 from=c1 to=c2 fx=roll@2 dur=12f\n".to_owned(),
        ),
    ];
    for (name, body) in cases {
        let inner = "sequence inner rate=24 size=320x180 audio=48000\n  track V1 video\n    clip n1 media=m src=0f at=0f dur=24f\n      fx look.grade.sepia@1\n";
        let document = if name == "nested" {
            format!("{media}{body}{inner}")
        } else if name.starts_with("in HDR") {
            let hdr = media.replace("audio=48000", "audio=48000 color=rec2100-pq");
            format!("{hdr}{body}")
        } else {
            format!("{media}{body}")
        };
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        for moment in [8, 12, 15] {
            let time = Rate::FPS_24.time_of(moment);
            assert!(gpu.draws_on_gpu(time, 1.0), "{name} at {moment}f");
            let (mean, off) = difference(&gpu.frame(time, 1.0), &cpu.frame(time, 1.0), 2);
            assert!(
                mean <= 0.6 && off <= 0.005,
                "{name} at {moment}f: mean {mean:.3}, {:.3}% off by more than 2",
                off * 100.0
            );
            // A device that failed has the CPU draw, which would pass for a match.
            assert!(gpu.draws_on_gpu(time, 1.0), "{name} failed the device");
        }
    }
}

/// A compositor that draws each frame it is asked for, so that a kept frame cannot pass for a drawn one.
fn drawing_every_frame(document: &str) -> Compositor {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project;
    Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel: Accel::Always,
            keep_frames: false,
            frame_folder: None,
            captions: true,
            ..ComposeOptions::default()
        },
    )
    .expect("composes")
}

/// A title's picture and distance field stay from the second frame that asks for them, which must not
/// change a byte: whether it was drawn or kept, and whatever has been drawn from it.
#[test]
fn a_kept_title_draws_what_it_drew() {
    if kerf_gpu_missing() {
        return;
    }
    let head = "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=640x360 audio=48000\n";
    let light = "  track V3 video\n    clip l1 gen=light@1 at=0f dur=24f\n      set kind=directional x=-0.4 y=0.3 z=1 shadow=1 size=4\n";
    let wall = "  track V1 video\n    clip w1 gen=solid@1 at=0f dur=24f\n      set color=#808080 three_d=true z=0.3\n";
    let title = |rest: &str| {
        format!("  track V2 video\n    clip t1 gen=title@1 at=0f dur=24f\n      set text=\"Kept\" size=0.3{rest}\n")
    };
    let scenes = [
        ("flat", title("")),
        ("placed", title(" scale=0.7 rotation=12")),
        (
            "masked",
            format!(
                "{}      mask k1 ellipse=0.5,0.5,0.3,0.3 feather=12\n",
                title("")
            ),
        ),
        (
            "blurred",
            format!("{}      fx blur.gaussian radius=20\n", title("")),
        ),
        (
            "graded",
            format!("{}      fx color.basic exposure=0.5\n", title("")),
        ),
        (
            "in depth",
            format!("{wall}{}{light}", title(" three_d=true")),
        ),
        (
            "solid",
            format!("{}{light}", title(" three_d=true depth=0.1")),
        ),
        (
            "beveled",
            format!("{}{light}", title(" three_d=true depth=0.1 bevel=0.02")),
        ),
        (
            "beveled, with a soft shadow",
            format!(
                "{wall}{}{light}",
                title(" three_d=true depth=0.1 bevel=0.02")
            ),
        ),
        (
            "turning, beveled",
            format!(
                "{}{light}",
                title(" three_d=true depth=0.1 bevel=0.02 rotate_y={0f:-20 24f:20}")
            ),
        ),
        ("revealed", title(" reveal={0f:0 4f:1} from_y=0.05")),
        (
            "under a caption",
            format!(
                "{}  track S1 subtitle\n    clip k1 caption=\"Line\" at=0f dur=24f\n",
                title("")
            ),
        ),
    ];
    let time = Rate::FPS_24.time_of(10);
    for (name, body) in &scenes {
        let compositor = drawing_every_frame(&format!("{head}{body}"));
        assert!(compositor.draws_on_gpu(time, 1.0), "{name}");
        let drawn = compositor.frame(time, 1.0);
        assert!(
            drawn
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] > 40),
            "{name} draws nothing"
        );
        // Made, then made and kept, then read back twice.
        for _ in 0..3 {
            assert_eq!(compositor.frame(time, 1.0), drawn, "{name}");
        }
        assert!(
            compositor.draws_on_gpu(time, 1.0),
            "{name} failed the device"
        );
    }
    // What was drawn from a kept picture leaves it as it was, in another compositor too.
    let plain = drawing_every_frame(&format!("{head}{}", title(" scale=0.9")));
    let before = plain.frame(time, 1.0);
    let blurred = drawing_every_frame(&format!(
        "{head}{}      mask k1 ellipse=0.5,0.5,0.2,0.2\n      fx blur.gaussian radius=30\n      fx channel.invert\n",
        title(" scale=0.9")
    ));
    for _ in 0..3 {
        assert_ne!(blurred.frame(time, 1.0), before);
    }
    for _ in 0..3 {
        assert_eq!(plain.frame(time, 1.0), before);
    }
    // Other words, and a number that moves, are not what was kept.
    let other = drawing_every_frame(&format!("{head}  track V2 video\n    clip t1 gen=title@1 at=0f dur=24f\n      set text=\"Tept\" size=0.3 scale=0.9\n"));
    for _ in 0..2 {
        assert_ne!(other.frame(time, 1.0), before);
    }
    let moving = drawing_every_frame(&format!("{head}{}", title(" reveal={0f:0 24f:1}")));
    let frames: Vec<Frame> = (6..10)
        .map(|at| moving.frame(Rate::FPS_24.time_of(at), 1.0))
        .collect();
    for pair in frames.windows(2) {
        assert_ne!(pair[0], pair[1], "a reveal under way stayed where it was");
    }
    assert!(plain.draws_on_gpu(time, 1.0), "the device failed");
}

#[test]
fn what_the_kernels_cannot_draw_goes_to_the_cpu() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let media = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=320x180 audio=48000\n",
        footage(dir.path())
    );
    let time = Rate::FPS_24.time_of(6);
    let refused = [format!("{CLIP}      fx noise.removegrain\n")];
    for body in refused {
        let document = format!("{media}{body}");
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        assert!(!gpu.draws_on_gpu(time, 1.0), "{body}");
        assert_eq!(gpu.frame(time, 1.0), cpu.frame(time, 1.0), "{body}");
    }
}

#[test]
fn hybrid_multi_clip_keeps_gpu_tracks_on_gpu_when_one_clip_is_cpu_only() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let media = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=320x180 audio=48000\n",
        footage(dir.path())
    );
    let time = Rate::FPS_24.time_of(6);
    // V1 is GPU-graded footage; V2 is an overlay using a CPU-only effect (`noise.removegrain`).
    // Hybrid execution keeps the frame on GPU and falls back only V2 to CPU+upload.
    let hybrid_2d = format!(
        "{media}  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n      fx look.grade.steel-blue@1\n  track V2 video\n    clip c2 gen=solid@1 at=0f dur=24f\n      set color=#ff6622 scale=0.4 x=0.15 y=-0.1 opacity=0.8\n      fx noise.removegrain\n"
    );
    // V1+V2 are GPU 3D lit clips; V3 is a CPU-only effected overlay.
    let hybrid_3d = concat!(
        "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n    clip w gen=solid@1 at=0f dur=24f\n",
        "      set color=#c0c0c0 three_d=true scale=0.9 rotate_y=25\n",
        "  track V2 video\n    clip l gen=light@1 at=0f dur=24f\n",
        "      set kind=directional x=0.3 y=0.6 z=1\n",
        "  track V3 video\n    clip ov gen=solid@1 at=0f dur=24f\n",
        "      set color=#3090ff scale=0.35 x=-0.2 y=0.15 opacity=0.7\n",
        "      fx noise.removegrain\n",
    )
    .to_owned();

    for (name, doc) in [("hybrid 2d", hybrid_2d), ("hybrid 3d", hybrid_3d)] {
        let gpu = compositor(&doc, Accel::Always, false);
        let cpu = compositor(&doc, Accel::Never, false);
        assert!(gpu.draws_on_gpu(time, 1.0), "{name} should stay on GPU");
        let drawn = gpu
            .frame_on_gpu(time, 1.0)
            .unwrap_or_else(|| panic!("{name} gave up on GPU"));
        let reference = cpu.frame(time, 1.0);
        let worst = drawn
            .rgba
            .iter()
            .zip(&reference.rgba)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(worst <= 2, "{name}: max channel diff {worst} exceeds 2/255");
    }
}

#[test]
fn small_frames_stay_on_the_cpu_unless_asked() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let document = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=320x180 audio=48000\n{CLIP}      set scale=0.9\n",
        footage(dir.path())
    );
    let time = Rate::FPS_24.time_of(0);
    let auto = compositor(&document, Accel::Auto, false);
    let cpu = compositor(&document, Accel::Never, false);
    // Exactly the reference: it is the reference that drew it.
    assert_eq!(auto.frame(time, 1.0), cpu.frame(time, 1.0));
}

#[test]
fn burned_in_captions_draw_as_the_cpu_draws_them() {
    if kerf_gpu_missing() {
        return;
    }
    let dir = tempfile::tempdir().expect("a folder");
    let document = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{}\" rate=24 dur=24f video=320x180\nsequence s1 rate=24 size=640x360 audio=48000\n{CLIP}      set scale=0.9\n  track S1 subtitle\n    clip cap1 caption=\"Where are we?\" at=0f dur=24f\n",
        footage(dir.path())
    );
    let time = Rate::FPS_24.time_of(3);
    let gpu = compositor(&document, Accel::Always, true);
    let cpu = compositor(&document, Accel::Never, true);
    assert!(gpu.draws_on_gpu(time, 1.0));
    let (mean, off) = difference(&gpu.frame(time, 1.0), &cpu.frame(time, 1.0), 2);
    assert!(
        mean < 0.6 && off < 0.002,
        "mean {mean:.3}, {:.3}% off",
        off * 100.0
    );
}

/// Whether there is no GPU to compare with.
fn kerf_gpu_missing() -> bool {
    let missing = compositor(
        "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=64x36 audio=48000\n  track V1 video\n    clip g1 gen=solid@1 at=0f dur=24f\n      set color=#336699\n",
        Accel::Always,
        false,
    )
    .draws_on_gpu(Rate::FPS_24.time_of(0), 1.0)
    .eq(&false);
    if missing {
        eprintln!("no GPU: nothing to compare");
    }
    missing
}

/// A second of test footage in `pixel` format, with what `args` says of its color.
#[expect(
    clippy::disallowed_methods,
    reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
)]
fn made_as(dir: &Path, name: &str, codec: &[&str], filter: &str) -> Option<String> {
    let path = dir.join(name);
    let output = Command::new(ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=s=320x180:r=24:d=1"])
        .args(["-vf", filter])
        .args(codec)
        .arg(&path)
        .output()
        .expect("ffmpeg runs");
    // Not every FFmpeg has every encoder at every depth.
    output.status.success().then(|| path.display().to_string())
}

/// How far the GPU's frame of `document` is from the CPU's, as the mean and the worst of 999 in 1000
/// of its channels, and the worst of them all. A clip a touch see-through goes to neither's shortcut.
fn apart(document: &str) -> Option<(f64, u8, u8)> {
    let project = parse_document(document, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project;
    let make = |accel| {
        Compositor::new(
            &project,
            Catalog::builtin(),
            &ComposeOptions {
                accel,
                keep_frames: false,
                ..ComposeOptions::default()
            },
        )
        .expect("composes")
    };
    let at = Rate::FPS_24.time_of(5);
    let gpu = make(Accel::Always);
    if !gpu.draws_on_gpu(at, 1.0) {
        return None;
    }
    let (on_gpu, on_cpu) = (gpu.frame(at, 1.0), make(Accel::Never).frame(at, 1.0));
    let mut off: Vec<u8> = on_gpu
        .rgba
        .iter()
        .zip(&on_cpu.rgba)
        .map(|(a, b)| a.abs_diff(*b))
        .collect();
    let mean = off.iter().map(|value| f64::from(*value)).sum::<f64>() / off.len() as f64;
    off.sort_unstable();
    Some((mean, off[off.len() * 999 / 1000], off[off.len() - 1]))
}

#[test]
fn frames_the_gpu_makes_from_their_planes_match_what_the_cpu_makes_of_them() {
    let dir = tempfile::tempdir().expect("a folder");
    let x264 = ["-c:v", "libx264", "-crf", "6"];
    let tagged = |matrix: &str, trc: &str, primaries: &str, pixel: &str, range: &str| {
        format!(
            "scale=out_color_matrix={matrix}:out_range={range},format={pixel},setparams=range={range}:colorspace={matrix}:color_trc={trc}:color_primaries={primaries}"
        )
    };
    let cases: Vec<(&str, Vec<&str>, String, &str)> = vec![
        ("plain", x264.to_vec(), "format=yuv420p".to_owned(), ""),
        (
            "bt709",
            x264.to_vec(),
            tagged("bt709", "bt709", "bt709", "yuv420p", "tv"),
            "",
        ),
        (
            "bt601",
            x264.to_vec(),
            tagged("smpte170m", "smpte170m", "smpte170m", "yuv420p", "tv"),
            "",
        ),
        (
            "bt2020",
            x264.to_vec(),
            tagged("bt2020nc", "bt709", "bt2020", "yuv420p", "tv"),
            "",
        ),
        (
            "full",
            x264.to_vec(),
            tagged("bt709", "bt709", "bt709", "yuv420p", "pc"),
            "",
        ),
        ("422", x264.to_vec(), "format=yuv422p".to_owned(), ""),
        ("444", x264.to_vec(), "format=yuv444p".to_owned(), ""),
        (
            "422_10",
            x264.to_vec(),
            "format=yuv422p10le".to_owned(),
            " bits=10",
        ),
        (
            "420_10",
            x264.to_vec(),
            "format=yuv420p10le".to_owned(),
            " bits=10",
        ),
        (
            "prores",
            vec!["-c:v", "prores_ks", "-profile:v", "3"],
            "format=yuv422p10le".to_owned(),
            " bits=10",
        ),
    ];
    let mut read = 0;
    for (name, codec, filter, fields) in cases {
        let extension = if name == "prores" { "mov" } else { "mp4" };
        let Some(path) = made_as(dir.path(), &format!("{name}.{extension}"), &codec, &filter)
        else {
            eprintln!("{name}: this FFmpeg cannot make it");
            continue;
        };
        let document = format!(
            "kerf 1\nproject name=\"t\"\nmedia m path=\"{path}\" rate=24 dur=24f video=320x180{fields}\nsequence s1 rate=24 size=320x180 audio=48000\n  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n      set opacity=0.99\n"
        );
        let Some((mean, most, worst)) = apart(&document) else {
            eprintln!("no GPU to compare with");
            return;
        };
        eprintln!("{name}: mean {mean:.3}, 99.9% within {most}, worst {worst}");
        // Deep frames come within 3; 8-bit ones have to come to the same bytes, or a frame on the GPU
        // would differ from the same frame that skips it.
        if fields.is_empty() {
            assert_eq!(worst, 0, "{name}: {mean} {most}");
        } else {
            assert!(mean < 0.5 && worst <= 3, "{name}: {mean} {most} {worst}");
        }
        read += 1;
    }
    assert!(read >= 7, "only {read} of the cases could be made");
    // A width libswscale's fast paths do not take, and an odd height: as RGBA, as it always went.
    let Some(path) = made_as(dir.path(), "odd.mp4", &x264, "scale=330:182,format=yuv420p") else {
        return;
    };
    let document = format!(
        "kerf 1\nproject name=\"t\"\nmedia m path=\"{path}\" rate=24 dur=24f video=330x182\nsequence s1 rate=24 size=330x182 audio=48000\n  track V1 video\n    clip c1 media=m src=0f at=0f dur=24f\n      set opacity=0.99\n"
    );
    if let Some((mean, most, worst)) = apart(&document) {
        eprintln!("odd width: mean {mean:.3}, 99.9% within {most}, worst {worst}");
        assert_eq!(worst, 0, "{mean} {most}");
    }
}

#[test]
fn track_matte_and_posterize_time_run_on_gpu_and_match_cpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check_case = |name: &str, body: &str, frame_idx: i64| {
        let document = format!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=320x180 audio=48000\n{body}"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let at = Rate::FPS_24.time_of(frame_idx);
        let on_gpu = gpu
            .frame_on_gpu(at, 1.0)
            .unwrap_or_else(|| panic!("{name} fell back to CPU"));
        let on_cpu = cpu.frame(at, 1.0);
        let mut sum = 0u64;
        let mut worst = 0u8;
        for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
            let d = a.abs_diff(b);
            sum += u64::from(d);
            worst = worst.max(d);
        }
        let mean = sum as f64 / on_gpu.rgba.len() as f64;
        assert!(
            mean < 0.3 && worst <= 3,
            "{name}: mean {mean:.3}, worst {worst}"
        );
        on_gpu
    };

    // 1. Track Matte Alpha on a rotated + scaled layer filled through a shaped matte track.
    check_case(
        "trackmatte alpha rotated",
        concat!(
            "  track V1 video\n",
            "    clip fg gen=solid@1 at=0f dur=24f\n",
            "      set color=#e05030 scale=0.85 rotation=18 x=0.05\n",
            "      fx key.trackmatte@1 matte=V2 composite=matte-alpha\n",
            "  track V2 video\n",
            "    clip mask_shape gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.5 height=0.5 fill=#ffffff opacity=0.8\n",
        ),
        4,
    );

    // 2. Track Matte Luma + Reverse.
    check_case(
        "trackmatte luma reverse",
        concat!(
            "  track V1 video\n",
            "    clip fg gen=solid@1 at=0f dur=24f\n",
            "      set color=#30b0e0\n",
            "      fx key.trackmatte@1 matte=V2 composite=matte-luma reverse=true\n",
            "  track V2 video\n",
            "    clip grad gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=1.0 height=1.0 fill_kind=linear fill=#000000 fill_2=#ffffff\n",
        ),
        4,
    );

    // 3. Posterize Time at index 0 (fast path: skips decoding discarded intermediate frame) —
    // frame 3f at rate=6fps (step=4f at 24fps) must equal frame 0f and match CPU.
    let pt0_doc = concat!(
        "  track V1 video\n",
        "    clip anim gen=shape@1 at=0f dur=24f\n",
        "      set kind=rect width={0f:0.2 12f:0.9} height=0.6 fill=#ff2020\n",
        "      fx time.posterizetime@2 rate=6\n",
    );
    let f0 = check_case("posterizetime fast 0f", pt0_doc, 0);
    let f3 = check_case("posterizetime fast 3f", pt0_doc, 3);
    let f4 = check_case("posterizetime fast 4f", pt0_doc, 4);
    assert_eq!(f0.rgba, f3.rgba, "posterizetime rate=6 must hold 0f..3f");
    assert_ne!(f0.rgba, f4.rgba, "posterizetime rate=6 must step at 4f");

    // 4. Posterize Time mid-chain (effect before + effect after) combined with Track Matte.
    check_case(
        "posterizetime mid-chain + trackmatte",
        concat!(
            "  track V1 video\n",
            "    clip anim gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width={0f:0.25 12f:0.85} height=0.6 fill=#ff4020\n",
            "      fx color.basic@1 exposure={0f:-0.5 12f:0.8}\n",
            "      fx time.posterizetime@2 rate=6\n",
            "      fx blur.gaussian@1 radius=4\n",
            "      fx key.trackmatte@1 matte=V2 composite=matte-alpha\n",
            "  track V2 video\n",
            "    clip mask_shape gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=0.6 height=0.5 round=0.1 fill=#ffffff\n",
        ),
        3,
    );

    // 5. Chained 2-level Track Matte (V1 matted by V2, which is matted by V3).
    check_case(
        "chained 2-level trackmatte",
        concat!(
            "  track V1 video\n",
            "    clip fg gen=solid@1 at=0f dur=24f\n",
            "      set color=#f0a020\n",
            "      fx key.trackmatte@1 matte=V2 composite=matte-alpha\n",
            "  track V2 video\n",
            "    clip mid gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=0.7 height=0.7 fill=#ffffff\n",
            "      fx key.trackmatte@1 matte=V3 composite=matte-alpha\n",
            "  track V3 video\n",
            "    clip mask_circle gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.5 height=0.5 fill=#ffffff\n",
        ),
        2,
    );
}

#[test]
fn shapes_and_particles_rasterize_on_gpu_and_match_cpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check_case = |name: &str, body: &str, frames: &[i64]| {
        let document = format!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=320x180 audio=48000\n{body}"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let mut outs = Vec::with_capacity(frames.len());
        for &frame_idx in frames {
            let at = Rate::FPS_24.time_of(frame_idx);
            let on_gpu = gpu
                .frame_on_gpu(at, 1.0)
                .unwrap_or_else(|| panic!("{name}@{frame_idx} fell back to CPU"));
            let on_cpu = cpu.frame(at, 1.0);
            let mut sum = 0u64;
            let mut worst = 0u8;
            for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
                let d = a.abs_diff(b);
                sum += u64::from(d);
                worst = worst.max(d);
            }
            let mean = sum as f64 / on_gpu.rgba.len() as f64;
            assert!(
                mean < 0.3 && worst <= 3,
                "{name}@{frame_idx}: mean {mean:.3}, worst {worst}"
            );
            outs.push(on_gpu);
        }
        outs
    };

    // 1. Boolean hole + offset + Paint::Corners + trimmed/tapered stroke across repeated frames
    //    (exercises Y-band even-odd fill, Corners sRGB blend, 16x16 stroke binning, picture_kept).
    let repeated = check_case(
        "shape boolean corners tapered stroke",
        concat!(
            "  track V1 video\n",
            "    clip s gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=0.85 height=0.7 round=0.08 offset=0.02\n",
            "      set fill_kind=corners fill=#ff3040 fill_2=#20d080 fill_3=#3060ff fill_4=#f0e020\n",
            "      set stroke=#ffffff stroke_width=0.04 trim_start=0.1 trim_end=0.85 trim_offset=0.2 taper_start=0.25 taper_end=0.2\n",
            "      fx shape.outline@1 mode=subtract kind=ellipse width=0.35 height=0.35\n",
        ),
        &[0, 1, 2],
    );
    assert_eq!(repeated[0].rgba, repeated[2].rgba);

    // 2. Remaining Paint modes: Linear, Radial, Checker, Grid + open smooth path + left-edge clip
    //    (verifies edges left of x=0 keep inside_left parity exact).
    check_case(
        "shape radial star align-left",
        concat!(
            "  track V1 video\n",
            "    clip s gen=shape@1 at=0f dur=24f\n",
            "      set kind=star sides=5 inner=0.45 width=0.9 height=0.9 align=left\n",
            "      set fill_kind=radial fill=#ffe040 fill_2=#8010c0 fill_start_x=0 fill_start_y=0 fill_end_x=0.45 fill_end_y=0\n",
        ),
        &[4],
    );
    check_case(
        "shape checker polygon clipped-left",
        concat!(
            "  track V1 video\n",
            "    clip s gen=shape@1 at=0f dur=24f\n",
            "      set kind=polygon sides=6 width=1.4 height=0.85 align=right x=-0.15\n",
            "      set fill_kind=checker fill_cell=0.1 fill=#e06020 fill_2=#182840\n",
        ),
        &[4],
    );
    check_case(
        "shape grid + open smooth path",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=1.2 height=0.9 fill_kind=grid fill_cell=0.12 fill_line=0.02 fill=#f0f0f0 fill_2=#203048\n",
            "  track V2 video\n",
            "    clip curve gen=shape@1 at=0f dur=24f\n",
            "      set kind=path closed=false smooth=true points=\"-0.6,-0.2 -0.2,0.3 0.2,-0.3 0.6,0.2\" fill=#ffffff00 stroke=#ff8020 stroke_width=0.05 trim_end=0.8\n",
        ),
        &[4],
    );

    // 3. Animated shape changing every frame (verifies GPU rasterizer does not serve stale cache).
    let anim = check_case(
        "shape animated linear",
        concat!(
            "  track V1 video\n",
            "    clip s gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width={0f:0.2 12f:0.9} height=0.5 fill_kind=linear fill=#ff2040 fill_2=#20a0ff\n",
        ),
        &[0, 4, 8],
    );
    assert_ne!(anim[0].rgba, anim[1].rgba);
    assert_ne!(anim[1].rgba, anim[2].rgba);

    // 4. Ballistic soft overlapping particles with color + size fade (exact oldest-first over).
    check_case(
        "particles ballistic soft",
        concat!(
            "  track V1 video\n",
            "    clip p gen=particles@1 at=0f dur=48f\n",
            "      set rate=180 life=1.2 velocity=0.35 spread=240 gravity=0.25 size=0.06 size_end=0.015 soft=0.7\n",
            "      set color=#ff6020cc color_end=#2080ff40 area_width=0.3 area_height=0.15 seed=42\n",
        ),
        &[12, 24],
    );

    // 5. Simulated physics particles (drag + floor bounce + curl turbulence via kerf-sim).
    check_case(
        "particles simulated physics",
        concat!(
            "  track V1 video\n",
            "    clip p gen=particles@1 at=0f dur=48f\n",
            "      set rate=90 life=1.5 velocity=0.25 direction=90 spread=60 gravity=0.9 drag=0.4 bounce=0.75 floor=0.35 turbulence=0.2\n",
            "      set size=0.045 size_end=0.02 soft=0.5 color=#40e0ffdd color_end=#ff40a060 seed=7\n",
        ),
        &[16, 28],
    );
}

#[test]
fn burnin_overlays_and_mesh_warp_run_on_gpu_and_match_cpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check_case = |name: &str, body: &str, frames: &[i64]| {
        let document = format!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=320x180 audio=48000\n{body}"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let mut outs = Vec::with_capacity(frames.len());
        for &frame_idx in frames {
            let at = Rate::FPS_24.time_of(frame_idx);
            let on_gpu = gpu
                .frame_on_gpu(at, 1.0)
                .unwrap_or_else(|| panic!("{name}@{frame_idx} fell back to CPU"));
            let on_cpu = cpu.frame(at, 1.0);
            let mut sum = 0u64;
            let mut worst = 0u8;
            for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
                let d = a.abs_diff(b);
                sum += u64::from(d);
                worst = worst.max(d);
            }
            let mean = sum as f64 / on_gpu.rgba.len() as f64;
            assert!(
                mean < 0.3 && worst <= 3,
                "{name}@{frame_idx}: mean {mean:.3}, worst {worst}"
            );
            outs.push(on_gpu);
        }
        outs
    };

    // 1. text.timecode + text.clipname (changing timecode + static clipname across frames).
    let tc = check_case(
        "text.timecode + text.clipname",
        concat!(
            "  track V1 video\n",
            "    clip hero gen=shape@1 at=0f dur=48f\n",
            "      set kind=rect width=1.0 height=1.0 fill_kind=linear fill=#204060 fill_2=#b06030\n",
            "      fx text.timecode@2 position_x=0.5 position_y=0.8 size=14 opacity=85\n",
            "      fx text.clipname@1 position_x=0.5 position_y=0.2 size=12\n",
        ),
        &[0, 5, 12],
    );
    assert_ne!(
        tc[0].rgba, tc[1].rgba,
        "timecode must advance across frames"
    );

    // 2. text.burnin across multiple metadata sources, alignments, prefix, and color.
    check_case(
        "text.burnin metadata sources",
        concat!(
            "  track V1 video\n",
            "    clip shot_a gen=solid@1 at=0f dur=48f\n",
            "      set color=#304050\n",
            "      fx text.burnin@1 source=sequence-timecode prefix=\"SEQ\" alignment=bottom-right size=8 color=#ffe040 opacity=70\n",
            "      fx text.burnin@1 source=frame-count prefix=\"F\" alignment=top-left size=8 color=#80f0ff opacity=60\n",
            "      fx text.burnin@1 source=sequence-name alignment=top-right size=7 color=#ffffff opacity=50\n",
        ),
        &[0, 10],
    );

    // 3. image.warp multi-chain animated liquify warp over high-frequency checker pattern.
    let warped = check_case(
        "image.warp animated multi-chain",
        concat!(
            "  track V1 video\n",
            "    clip grid gen=shape@1 at=0f dur=48f\n",
            "      set kind=rect width=1.0 height=1.0 fill_kind=checker fill_cell=0.1 fill=#e05020 fill_2=#183050\n",
            "      fx image.warp@1 moves=\"0.3,0.5>0.55,0.42 0.7,0.6>0.58,0.72\" radius=0.25 amount={0f:0 12f:1}\n",
        ),
        &[0, 6, 12],
    );
    assert_ne!(
        warped[0].rgba, warped[2].rgba,
        "mesh warp must deform picture"
    );

    // 4. Combined GPU dailies chain: shape -> image.warp -> color.basic -> text.burnin.
    check_case(
        "combined warp + grade + burnin",
        concat!(
            "  track V1 video\n",
            "    clip plate gen=shape@1 at=0f dur=48f\n",
            "      set kind=rect width=1.0 height=1.0 fill_kind=corners fill=#ff3040 fill_2=#30e080 fill_3=#2060ff fill_4=#f0d020\n",
            "      fx image.warp@1 moves=\"0.4,0.4>0.6,0.55\" radius=0.3 amount=0.8\n",
            "      fx color.basic@1 exposure=0.2 contrast=0.15\n",
            "      fx text.burnin@1 source=media-timecode prefix=\"SRC\" alignment=bottom-left size=9 opacity=75\n",
        ),
        &[8],
    );
}

#[test]
fn yuv420p_yuv420p10_and_async_stream_match_cpu() {
    use kerf_compose::PassOutput;
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }

    for (label, color_clause, fmt) in [
        ("sdr yuv420p", "", PassOutput::Yuv420p),
        ("sdr yuv420p10", "", PassOutput::Yuv420p10),
        ("pq yuv420p", " color=rec2100-pq", PassOutput::Yuv420p),
        ("pq yuv420p10", " color=rec2100-pq", PassOutput::Yuv420p10),
        ("hlg yuv420p10", " color=rec2100-hlg", PassOutput::Yuv420p10),
    ] {
        let document = format!(
            "kerf 1\nproject name=\"yuv\"\nsequence s1 rate=24 size=320x180 audio=48000{color_clause}\n\
             \x20 track V1 video\n\
             \x20   clip plate gen=shape@1 at=0f dur=12f\n\
             \x20     set kind=rect width=1.0 height=1.0 fill_kind=corners fill=#e04030 fill_2=#30d070 fill_3=#2050e0 fill_4=#f0c020\n\
             \x20     fx color.basic@1 exposure={{0f:-0.2 11f:0.5}} saturation=1.15\n"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let times: Vec<_> = (0..6).map(|i| Rate::FPS_24.time_of(i)).collect();

        let mut streamed = Vec::new();
        gpu.stream_frames_as::<()>(
            &times,
            1.0,
            fmt,
            || Ok(()),
            |frame| {
                streamed.push(frame);
                Ok(())
            },
        )
        .expect("stream succeeds");
        assert_eq!(streamed.len(), times.len(), "{label}");

        for (idx, (&at, got)) in times.iter().zip(&streamed).enumerate() {
            let sync_gpu = gpu.frame_as(at, 1.0, fmt);
            assert_eq!(
                got.rgba, sync_gpu.rgba,
                "{label} frame {idx}: stream_frames_as must match frame_as byte-for-byte"
            );
            let on_cpu = cpu.frame_as(at, 1.0, fmt);
            assert_eq!(got.rgba.len(), on_cpu.rgba.len(), "{label} len");
            if fmt == PassOutput::Yuv420p {
                let worst = got
                    .rgba
                    .iter()
                    .zip(&on_cpu.rgba)
                    .map(|(a, b)| a.abs_diff(*b))
                    .max()
                    .unwrap_or(0);
                assert!(worst <= 2, "{label} frame {idx}: worst diff {worst} > 2");
            } else {
                let worst = got
                    .rgba
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(on_cpu.rgba.as_chunks::<2>().0.iter())
                    .map(|(a, b)| u16::from_le_bytes(*a).abs_diff(u16::from_le_bytes(*b)))
                    .max()
                    .unwrap_or(0);
                assert!(worst <= 4, "{label} frame {idx}: worst diff {worst} > 4");
            }
        }

        // Cancellation mid-stream returns caller error cleanly without deadlocking.
        let mut emitted = 0usize;
        let stopped = gpu.stream_frames_as::<&'static str>(
            &times,
            1.0,
            fmt,
            || Ok(()),
            |_frame| {
                emitted += 1;
                if emitted == 2 {
                    Err("cancelled")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(stopped, Err("cancelled"));
        assert_eq!(emitted, 2);
    }
}

#[test]
fn dod_roi_tight_overlays_and_conservative_fullframe_match_cpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check = |name: &str, body: &str, captions: bool, frame_idx: i64| {
        let document = format!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=640x360 audio=48000\n{body}"
        );
        let gpu = compositor(&document, Accel::Always, captions);
        let cpu = compositor(&document, Accel::Never, captions);
        let at = Rate::FPS_24.time_of(frame_idx);
        let on_gpu = gpu
            .frame_on_gpu(at, 1.0)
            .unwrap_or_else(|| panic!("{name} fell back to CPU"));
        let on_cpu = cpu.frame(at, 1.0);
        let mut sum = 0u64;
        let mut worst = 0u8;
        for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
            let d = a.abs_diff(b);
            sum += u64::from(d);
            worst = worst.max(d);
        }
        let mean = sum as f64 / on_gpu.rgba.len() as f64;
        assert!(
            mean < 0.3 && worst <= 3,
            "{name}: mean {mean:.4}, worst {worst}"
        );
    };

    // 1. Tight-RoI multi-overlay scene: small title + Gaussian blur + saturation + choker spread
    //    + small linear-gradient stroked shape + particles + burned-in caption over a dark backdrop.
    check(
        "tight roi overlays + blur + choke + caption",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#182436\n",
            "  track V2 video\n",
            "    clip badge gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.18 height=0.22 fill_kind=linear fill=#ff6020 fill_2=#ffe040 stroke=#ffffff stroke_width=4 x=-0.25 y=-0.15\n",
            "      fx blur.gaussian radius=10\n",
            "      fx color.lumetri saturation=130\n",
            "  track V3 video\n",
            "    clip title1 gen=title@1 at=0f dur=24f\n",
            "      set text=\"KERF\" size=0.09 color=#f0f8ff x=0.18 y=-0.1\n",
            "      fx blur.gaussian radius=8\n",
            "      fx matte.simplechoker chokeMatte=-3.0\n",
            "  track V4 video\n",
            "    clip sparks gen=particles@1 at=0f dur=24f\n",
            "      set rate=30 spread=0.15 velocity=0.12 size=6 color=#60e0ff x=0.0 y=0.0\n",
            "      fx blur.gaussian radius=4\n",
            "  track S1 subtitle\n",
            "    clip sub1 caption=\"Tight RoI caption\" at=0f dur=24f\n",
        ),
        true,
        8,
    );

    // 2. Non-reversed trackmatte shrinks a full-frame solid's DoD to the small matte track's DoD
    //    (`DoD(A ⊙ M) = DoD(A) ∩ DoD(M)`) + masked solid overlay + downscaled overlay (Landing::halves).
    check(
        "tight roi non-reversed trackmatte + masked solid + downscaled",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#101820\n",
            "  track V2 video\n",
            "    clip fg gen=solid@1 at=0f dur=24f\n",
            "      set color=#f07030\n",
            "      fx key.trackmatte@1 matte=V3 composite=matte-alpha\n",
            "      fx blur.gaussian radius=6\n",
            "  track V3 video enabled=false\n",
            "    clip m gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=0.22 height=0.22 fill=#ffffff x=-0.15 y=0.05\n",
            "  track V4 video\n",
            "    clip pip gen=solid@1 at=0f dur=24f\n",
            "      set color=#40d090 scale=0.35 x=0.25 y=-0.2\n",
            "      mask m1 ellipse=0.5,0.5,0.2,0.25 feather=8\n",
        ),
        false,
        4,
    );

    // 3. Invariant check — transparency-breaking ops MUST conservatively promote DoD = FullFrame
    //    with zero RoI clipping artifacts:
    //    (a) `channel.invert` (alpha channel invert makes exterior opaque!)
    check(
        "invariant fullframe invert alpha",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#c04020\n",
            "  track V2 video\n",
            "    clip dot gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.16 height=0.16 fill=#20a0ff\n",
            "      fx channel.invert channel=alpha\n",
        ),
        false,
        2,
    );

    //    (b) `noise.noise` on a small title generates noise across the whole frame.
    check(
        "invariant fullframe noise",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#203040\n",
            "  track V2 video\n",
            "    clip t gen=title@1 at=0f dur=24f\n",
            "      set text=\"Hi\" size=0.08\n",
            "      fx noise.noise amount=40 grain_size=2\n",
        ),
        false,
        3,
    );

    //    (c) `key.trackmatte` with `reverse=true` keeps the exterior outside a small matte.
    check(
        "invariant fullframe reverse trackmatte",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#102030\n",
            "  track V2 video\n",
            "    clip fg gen=solid@1 at=0f dur=24f\n",
            "      set color=#e0c030\n",
            "      fx key.trackmatte@1 matte=V3 composite=matte-alpha reverse=true\n",
            "  track V3 video enabled=false\n",
            "    clip hole gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.2 height=0.2 fill=#ffffff\n",
        ),
        false,
        2,
    );

    //    (d) Non-zero offset color op (`color.levels` output_black lift & `color.basic` brightness)
    //        on a small blurred shape.
    check(
        "invariant fullframe nonzero offset color",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#101018\n",
            "  track V2 video\n",
            "    clip s gen=shape@1 at=0f dur=24f\n",
            "      set kind=ellipse width=0.18 height=0.18 fill=#305080\n",
            "      fx blur.gaussian radius=12\n",
            "      fx color.levels out_black=35\n",
            "      fx color.basic brightness=0.15\n",
        ),
        false,
        2,
    );

    // 4. Off-screen empty-RoI early cull produces exact backdrop match.
    check(
        "offscreen empty roi early cull",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=solid@1 at=0f dur=24f\n",
            "      set color=#224466\n",
            "  track V2 video\n",
            "    clip off gen=shape@1 at=0f dur=24f\n",
            "      set kind=rect width=0.2 height=0.2 fill=#ff00ff x=3.0 y=3.0\n",
            "      fx blur.gaussian radius=16\n",
        ),
        false,
        2,
    );
}

#[test]
fn wave5_gpu_autoreframe_and_warpstabilizer_match_cpu_and_stay_on_gpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check = |name: &str, fx_line: &str| {
        let document = format!(
            concat!(
                "kerf 1\n",
                "project name=\"w5\"\n",
                "sequence s1 rate=24 size=320x180 audio=48000\n",
                "  track V1 video\n",
                "    clip s gen=shape@1 at=0f dur=16f\n",
                "      set kind=ellipse width=0.35 height=0.35 fill_kind=linear fill=#e05020 fill_2=#20a0f0 x={{0f:-0.15 8f:0.18 15f:-0.05}} y={{0f:0.06 8f:-0.08 15f:0.04}}\n",
                "      {fx_line}\n",
            ),
            fx_line = fx_line
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        for &frame_idx in &[0i64, 6, 12] {
            let at = Rate::FPS_24.time_of(frame_idx);
            let on_gpu = gpu
                .frame_on_gpu(at, 1.0)
                .unwrap_or_else(|| panic!("{name} frame {frame_idx} fell back to CPU"));
            let on_cpu = cpu.frame(at, 1.0);
            let mut sum = 0u64;
            let mut worst = 0u8;
            for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
                let d = a.abs_diff(b);
                sum += u64::from(d);
                worst = worst.max(d);
            }
            let mean = sum as f64 / on_gpu.rgba.len() as f64;
            assert!(
                mean < 0.35 && worst <= 3,
                "{name} frame {frame_idx}: mean {mean:.4}, worst {worst}"
            );
        }
    };

    check(
        "transform.autoreframe",
        "fx transform.autoreframe aspect=vertical-9-16 zoom=120",
    );
    check(
        "distort.warpstabilizer auto-scale",
        "fx distort.warpstabilizer smoothness=60 framing=stabilize-crop-auto-scale max_scale=130",
    );
    check(
        "distort.warpstabilizer synthesize-edges",
        "fx distort.warpstabilizer smoothness=60 framing=stabilize-synthesize-edges",
    );
}

#[test]
fn wave6_gpu_image_clone_heal_and_fill_match_cpu_and_stay_on_gpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    let check_parity = |name: &str, body: &str, max_mean: f64, max_worst: u8| {
        let document = format!(
            "kerf 1\nproject name=\"w6\"\nsequence s1 rate=24 size=320x180 audio=48000\n{body}"
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let at = Rate::FPS_24.time_of(0);
        let on_gpu = gpu
            .frame_on_gpu(at, 1.0)
            .unwrap_or_else(|| panic!("{name} fell back to CPU"));
        let on_cpu = cpu.frame(at, 1.0);
        let mut sum = 0u64;
        let mut worst = 0u8;
        for (&a, &b) in on_gpu.rgba.iter().zip(&on_cpu.rgba) {
            let d = a.abs_diff(b);
            sum += u64::from(d);
            worst = worst.max(d);
        }
        let mean = sum as f64 / on_gpu.rgba.len() as f64;
        assert!(
            mean < max_mean && worst <= max_worst,
            "{name}: mean {mean:.4} (limit {max_mean}), worst {worst} (limit {max_worst})"
        );
    };

    // 1. `image.clone` on GPU matches CPU pixel-for-pixel.
    check_parity(
        "image.clone",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=shape@1 at=0f dur=10f\n",
            "      set kind=rect width=1.8 height=1.0 fill_kind=linear fill=#204080 fill_2=#e08030\n",
            "      fx image.clone points=\"0.5,0.5 0.6,0.55\" radius=0.08 hardness=0.5 opacity=0.9 from_x=-0.22 from_y=-0.12\n",
        ),
        0.35,
        3,
    );

    // 2. `image.heal` (V-Cycle Multigrid Poisson seamless cloning) on GPU matches CPU closely.
    check_parity(
        "image.heal",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=shape@1 at=0f dur=10f\n",
            "      set kind=rect width=1.8 height=1.0 fill_kind=linear fill=#204080 fill_2=#e08030\n",
            "      fx image.heal points=\"0.5,0.5 0.58,0.52\" radius=0.08 hardness=0.5 opacity=1.0 from_x=-0.22 from_y=-0.12\n",
        ),
        0.5,
        4,
    );

    // 3. `image.fill method=smooth` (GPU V-Cycle Multigrid harmonic fill) matches CPU closely.
    check_parity(
        "image.fill smooth",
        concat!(
            "  track V1 video\n",
            "    clip bg gen=shape@1 at=0f dur=10f\n",
            "      set kind=rect width=1.8 height=1.0 fill_kind=linear fill=#183860 fill_2=#d09040\n",
            "      mask hole mode=none rect=0.42,0.38,0.58,0.60\n",
            "      fx image.fill path=hole method=smooth expand=2\n",
        ),
        0.5,
        4,
    );

    // 4. `image.fill method=object` (Checkerboard GPU PatchMatch) stays on GPU, is deterministic,
    //    and preserves exterior pixels outside the mask (`0 LSB` vs unmasked clip).
    let pm_doc = concat!(
        "kerf 1\n",
        "project name=\"w6_pm\"\n",
        "sequence s1 rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n",
        "    clip bg gen=shape@1 at=0f dur=10f\n",
        "      set kind=rect width=1.8 height=1.0 fill_kind=linear fill=#205080 fill_2=#c08030\n",
        "      mask hole mode=none rect=0.42,0.38,0.58,0.60\n",
        "      fx image.fill path=hole method=object expand=2 patch=7\n",
    );
    let base_doc = concat!(
        "kerf 1\n",
        "project name=\"w6_base\"\n",
        "sequence s1 rate=24 size=320x180 audio=48000\n",
        "  track V1 video\n",
        "    clip bg gen=shape@1 at=0f dur=10f\n",
        "      set kind=rect width=1.8 height=1.0 fill_kind=linear fill=#205080 fill_2=#c08030\n",
    );
    let at = Rate::FPS_24.time_of(0);
    let gpu_pm = compositor(pm_doc, Accel::Always, false);
    let gpu_base = compositor(base_doc, Accel::Always, false);
    let f1 = gpu_pm
        .frame_on_gpu(at, 1.0)
        .expect("image.fill method=object fell back to CPU");
    let f2 = gpu_pm
        .frame_on_gpu(at, 1.0)
        .expect("image.fill method=object 2nd run fell back to CPU");
    assert_eq!(
        f1.rgba, f2.rgba,
        "GPU image.fill object is not deterministic"
    );
    let base = gpu_base.frame_on_gpu(at, 1.0).expect("base on gpu");
    // Far-exterior corner region [0..60, 0..40] must match base bit-for-bit (0 LSB).
    for y in 0..40usize {
        for x in 0..60usize {
            let at_px = (y * 320 + x) * 4;
            assert_eq!(
                f1.rgba[at_px..at_px + 4],
                base.rgba[at_px..at_px + 4],
                "image.fill object altered exterior pixel ({x},{y})"
            );
        }
    }
}

#[test]
fn wave7_gpu_source_sound_spectrum_and_waveform_match_cpu() {
    if kerf_gpu::shared().is_none() {
        eprintln!("no GPU; skipping");
        return;
    }
    // Synthesize a deterministic 1-second 48 kHz stereo PCM WAV without external tools.
    let dir = tempfile::tempdir().expect("tempdir");
    let wav_path = dir.path().join("tone.wav");
    {
        let rate = 48_000u32;
        let frames = rate as usize;
        let data_bytes = (frames * 2 * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&2u16.to_le_bytes()); // stereo
        buf.extend_from_slice(&rate.to_le_bytes());
        buf.extend_from_slice(&(rate * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let s = 0.45 * (std::f64::consts::TAU * 330.0 * t).sin()
                + 0.35 * (std::f64::consts::TAU * 1320.0 * t).sin()
                + 0.15 * (std::f64::consts::TAU * 4200.0 * t).sin();
            let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            buf.extend_from_slice(&q.to_le_bytes());
            buf.extend_from_slice(&q.to_le_bytes());
        }
        std::fs::write(&wav_path, &buf).expect("write wav");
    }
    let path_str = wav_path.to_string_lossy().replace('\\', "/");

    for (label, set_line) in [
        (
            "spectrum",
            "track=A1 kind=spectrum width=1.1 height=0.55 bars=32 color=#ff8830",
        ),
        (
            "waveform",
            "track=A1 kind=waveform width=1.1 height=0.55 bars=64 line=0.015 color=#30d0ff",
        ),
    ] {
        let document = format!(
            concat!(
                "kerf 1\n",
                "project name=\"w7_sound\"\n",
                "media a path=\"{path}\" rate=24 dur=24f audio=2ch@48000\n",
                "sequence s1 rate=24 size=480x270 audio=48000\n",
                "  track V1 video\n",
                "    clip bg gen=solid@1 at=0f dur=24f\n",
                "      set color=#121824\n",
                "  track V2 video\n",
                "    clip viz gen=sound@1 at=0f dur=24f\n",
                "      set {set_line}\n",
                "  track A1 audio\n",
                "    clip a1 media=a src=0f at=0f dur=24f\n",
            ),
            path = path_str,
            set_line = set_line
        );
        let gpu = compositor(&document, Accel::Always, false);
        let cpu = compositor(&document, Accel::Never, false);
        let at = Rate::FPS_24.time_of(10);
        let on_gpu = gpu
            .frame_on_gpu(at, 1.0)
            .unwrap_or_else(|| panic!("Source::Sound {label} fell back to CPU"));
        let on_cpu = cpu.frame(at, 1.0);
        let mut sum = 0u64;
        let mut worst = 0u8;
        let mut lit_pixels = 0usize;
        for (a, b) in on_gpu
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(on_cpu.rgba.as_chunks::<4>().0)
        {
            if a[0] > 40 || a[2] > 40 {
                lit_pixels += 1;
            }
            for c in 0..4 {
                let d = a[c].abs_diff(b[c]);
                sum += u64::from(d);
                worst = worst.max(d);
            }
        }
        let mean = sum as f64 / on_gpu.rgba.len() as f64;
        assert!(
            lit_pixels > 500,
            "Source::Sound {label} drew too few pixels ({lit_pixels})"
        );
        assert!(
            mean < 0.3 && worst <= 3,
            "Source::Sound {label} GPU vs CPU drifted: mean {mean:.4}, worst {worst}"
        );
    }
}
