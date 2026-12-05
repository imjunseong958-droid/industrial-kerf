//! Shots whose camera is known: points projected straight into paths, with a known noise, and pictures
//! of a scene filmed by that camera, through the real tracker.

use super::follow::Path;
use super::math::*;
use super::scene::{self, Shot};
use super::views::Draws;
use super::*;

const W: f64 = 1280.0;
const H: f64 = 720.0;

/// What points look like through `shots`: a path ends when its point leaves the frame.
fn paths_of(points: &[Vector], shots: &[Shot], noise: f64, seed: u64) -> Followed {
    let mut draws = Draws::new(seed);
    let mut paths = Vec::new();
    for point in points {
        let mut current: Option<Path> = None;
        for (frame, shot) in shots.iter().enumerate() {
            let shown = shot
                .shows(*point)
                .map(|at| [at[0] + W / 2.0, at[1] + H / 2.0])
                .filter(|at| at[0] >= 2.0 && at[1] >= 2.0 && at[0] < W - 2.0 && at[1] < H - 2.0);
            match shown {
                Some(at) => {
                    // A sum of uniforms is near enough to Gaussian, of deviation `noise`.
                    let mut wander = |_: f64| (0..12).map(|_| draws.part()).sum::<f64>() * noise;
                    let at = [at[0] + wander(0.0), at[1] + wander(0.0)];
                    match &mut current {
                        Some(path) => path.at.push(at),
                        None => {
                            current = Some(Path {
                                start: frame,
                                at: vec![at],
                            })
                        }
                    }
                }
                None => {
                    if let Some(path) = current.take() {
                        paths.push(path);
                    }
                }
            }
        }
        if let Some(path) = current.take() {
            paths.push(path);
        }
    }
    paths.retain(|path| path.at.len() >= 3);
    Followed {
        width: W,
        height: H,
        frames: shots.len(),
        paths,
        ended_at: None,
    }
}

fn scattered(count: usize, seed: u64, middle: Vector, span: Vector) -> Vec<Vector> {
    let mut draws = Draws::new(seed);
    (0..count)
        .map(|_| {
            [
                middle[0] + draws.part() * span[0],
                middle[1] + draws.part() * span[1],
                middle[2] + draws.part() * span[2],
            ]
        })
        .collect()
}

/// A camera going sideways and forward, turning to keep the scene in view, with a little roll.
fn moving(frames: usize, focal: f64) -> Vec<Shot> {
    (0..frames)
        .map(|frame| {
            let t = frame as f64 / (frames - 1) as f64;
            let place = [
                -3.0 + 6.0 * t,
                -0.6 + 0.8 * t + 0.5 * (std::f64::consts::PI * t).sin(),
                -1.0 + 2.0 * t - 1.5 * (t - 0.5) * (t - 0.5),
            ];
            let target = [0.3 * t, 0.2, 10.0];
            Shot::looking(place, target, 0.05 * (t * 6.0).sin(), focal)
        })
        .collect()
}

/// How far the solved way is from the true one, as a share of how far the camera went, once scaled:
/// the solve cannot know how big the world is. And the worst it is turned off, in degrees.
fn way_off(shot: &SolvedShot, truth: &[Shot]) -> (f64, f64) {
    let first = &truth[shot.cameras[0].frame];
    let (mut solved, mut known) = (Vec::new(), Vec::new());
    let start = &shot.cameras[0];
    for camera in &shot.cameras {
        solved.push([
            (camera.x - start.x) * shot.width,
            (camera.y - start.y) * shot.height,
            (camera.z - start.z) * shot.height,
        ]);
        known.push(apply(
            &first.turn,
            minus(truth[camera.frame].place, first.place),
        ));
    }
    let across: f64 = solved.iter().zip(&known).map(|(s, k)| dot(*s, *k)).sum();
    let along: f64 = known.iter().map(|k| dot(*k, *k)).sum();
    let scale = across / along.max(1e-12);
    let squares: f64 = solved
        .iter()
        .zip(&known)
        .map(|(s, k)| {
            let off = minus(*s, times(*k, scale));
            dot(off, off)
        })
        .sum();
    let rms = (squares / solved.len() as f64).sqrt();
    let went = known
        .iter()
        .map(|k| length(*k) * scale.abs())
        .fold(0.0, f64::max);
    let mut worst = 0.0f64;
    for camera in &shot.cameras {
        let found = turn_of(camera);
        let true_turn = product(&truth[camera.frame].turn, &transposed(&first.turn));
        let off = length(axis_of(&product(&found, &transposed(&true_turn))));
        worst = worst.max(off.to_degrees());
    }
    (rms / went.max(1e-12), worst)
}

fn fov_of(focal: f64, height: f64) -> f64 {
    (2.0 * (height / 2.0 / focal).atan()).to_degrees()
}

#[test]
fn paths_without_noise_give_the_camera_and_nothing_off() {
    let shots = moving(40, 1100.0);
    let points = scattered(400, 1, [0.0, 0.0, 10.0], [14.0, 8.0, 8.0]);
    let shot = solve_followed(&paths_of(&points, &shots, 0.0, 2), None).expect("solves");
    assert_eq!(shot.cameras.len(), 40);
    assert!(shot.lens_known);
    assert!(shot.error < 0.01, "{}", shot.error);
    assert!(
        (shot.fov - fov_of(1100.0, H)).abs() < 0.05,
        "{} not {}",
        shot.fov,
        fov_of(1100.0, H)
    );
    let (way, turned) = way_off(&shot, &shots);
    assert!(way < 0.001, "{way}");
    assert!(turned < 0.01, "{turned}");
    // Its first frame is the 2D picture.
    let first = shot.cameras[0];
    assert!(first.x.abs() < 1e-9 && first.y.abs() < 1e-9);
    assert!(first.pan.abs() < 1e-9 && first.tilt.abs() < 1e-9 && first.roll.abs() < 1e-9);
    let rest = focal_of_fov(H, REST_FOV);
    let focal = focal_of_fov(H, shot.fov);
    assert!((first.z - (rest - focal) / H).abs() < 1e-9, "{}", first.z);
}

#[test]
fn known_noise_comes_back_as_the_error_it_should_be() {
    let shots = moving(40, 1100.0);
    let points = scattered(400, 3, [0.0, 0.0, 10.0], [14.0, 8.0, 8.0]);
    // The mean distance of 2D Gaussian noise of deviation s is 1.2533 s, less what the fit takes up.
    let deviation = 0.2;
    let shot = solve_followed(&paths_of(&points, &shots, deviation, 4), None).expect("solves");
    let expected = 1.2533 * deviation;
    assert!(
        (shot.error - expected).abs() < 0.03,
        "{} not {expected}",
        shot.error
    );
    assert!((shot.fov - fov_of(1100.0, H)).abs() < 0.4, "{}", shot.fov);
    let (way, turned) = way_off(&shot, &shots);
    assert!(way < 0.01, "{way}");
    assert!(turned < 0.2, "{turned}");
}

#[test]
fn a_flat_scene_solves_from_its_homography() {
    let focal = 1000.0;
    let shots: Vec<Shot> = (0..40)
        .map(|frame| {
            let t = frame as f64 / 39.0;
            let place = [
                -2.0 + 4.0 * t,
                -0.3 * (std::f64::consts::PI * t).sin(),
                2.0 * t,
            ];
            let way = unit([0.1 - 0.2 * t, 0.45, 1.0]);
            Shot::looking(place, add(place, way), 0.0, focal)
        })
        .collect();
    let mut draws = Draws::new(11);
    let floor: Vec<Vector> = (0..500)
        .map(|_| [draws.part() * 20.0, 2.0, 12.0 + draws.part() * 20.0])
        .collect();
    let shot = solve_followed(&paths_of(&floor, &shots, 0.1, 12), None).expect("solves");
    assert!(shot.error < 0.5, "{}", shot.error);
    let (way, _) = way_off(&shot, &shots);
    assert!(way < 0.02, "{way}");
}

#[test]
fn points_going_their_own_ways_do_not_fit() {
    let mut draws = Draws::new(51);
    let paths = (0..300)
        .map(|_| {
            let (x, y) = (640.0 + draws.part() * 1200.0, 360.0 + draws.part() * 660.0);
            let (dx, dy) = (draws.part() * 16.0, draws.part() * 16.0);
            let (bend, phase) = (draws.part() * 40.0, draws.part() * 6.0);
            Path {
                start: 0,
                at: (0..40)
                    .map(|frame| {
                        let t = frame as f64;
                        [x + dx * t, y + dy * t + bend * (t * 0.3 + phase).sin()]
                    })
                    .collect(),
            }
        })
        .collect();
    let followed = Followed {
        width: W,
        height: H,
        frames: 40,
        paths,
        ended_at: None,
    };
    assert_eq!(solve_followed(&followed, None), Err(Unsolved::DoesNotFit));
}

#[test]
fn pictures_of_a_room_give_the_camera_that_filmed_them() {
    let (width, height) = (480usize, 270usize);
    let focal = 380.0;
    let shots = scene::across_the_room(36, focal);
    let room = scene::room();
    let shot = solve(shots.len(), None, |frame| {
        let picture = scene::picture(&room, &shots[frame], width, height);
        Some((width, height, picture))
    })
    .expect("solves");
    assert_eq!(shot.cameras.len(), 36);
    assert_eq!(shot.ended_at, None);
    assert!(shot.lens_known);
    assert!(shot.error < 0.3, "{}", shot.error);
    assert!(shot.worst < 0.8, "{}", shot.worst);
    let true_fov = fov_of(focal, height as f64);
    assert!(
        (shot.fov - true_fov).abs() < 1.0,
        "{} not {true_fov}",
        shot.fov
    );
    let (way, turned) = way_off(&shot, &shots);
    assert!(way < 0.02, "{way}");
    assert!(turned < 0.4, "{turned}");
    // What it found stands where the scene does: how far from the first camera, against what the true
    // camera sees there, all but the world's one scale.
    let focal_found = focal_of_fov(height as f64, shot.fov);
    let mut ratios: Vec<(f64, f64)> = Vec::new();
    for point in shot.points.iter().filter(|point| point.frame == 0) {
        let at = [
            (point.seen_at[0] - 0.5) * width as f64,
            (point.seen_at[1] - 0.5) * height as f64,
        ];
        let Some(there) = scene::point_at(&room, &shots[0], at) else {
            continue;
        };
        let known = apply(&shots[0].turn, minus(there, shots[0].place))[2];
        ratios.push((point.z * height as f64 + focal_found, known));
    }
    assert!(ratios.len() > 50, "{}", ratios.len());
    let mut scales: Vec<f64> = ratios.iter().map(|(found, known)| found / known).collect();
    scales.sort_by(f64::total_cmp);
    let scale = scales[scales.len() / 2];
    let mut offs: Vec<f64> = ratios
        .iter()
        .map(|(found, known)| (found / (known * scale) - 1.0).abs())
        .collect();
    offs.sort_by(f64::total_cmp);
    let off = offs[offs.len() * 9 / 10];
    assert!(off < 0.05, "nine in ten within {off} of their depth");
}

#[test]
fn a_cut_ends_the_shot_where_it_falls() {
    let (width, height) = (480usize, 270usize);
    let shots = scene::across_the_room(30, 380.0);
    let (room, wall) = (scene::room(), scene::wall());
    let other = Shot::looking([40.0, 0.0, 0.0], [40.0, 0.0, 10.0], 0.0, 200.0);
    let shot = solve(shots.len(), None, |frame| {
        Some(if frame < 24 {
            (
                width,
                height,
                scene::picture(&room, &shots[frame], width, height),
            )
        } else {
            (width, height, scene::picture(&wall, &other, width, height))
        })
    })
    .expect("solves");
    assert_eq!(shot.ended_at, Some(24));
    assert_eq!(shot.cameras.len(), 24);
}

fn pan_shot(yaw_deg: f64, focal: f64) -> Shot {
    let rad = yaw_deg.to_radians();
    let target = [rad.sin() * 10.0, 0.0, rad.cos() * 10.0];
    Shot::looking([0.0, 0.0, 0.0], target, 0.0, focal)
}

#[test]
fn pure_rotation_non_resting_fov_aligns_kerf_camera_origin() {
    let (width, height) = (320usize, 180usize);
    let (wf, hf) = (width as f64, height as f64);
    let true_fov = 65.0;
    let focal = focal_of_fov(hf, true_fov);
    let room = scene::room();
    let frames = 14usize;
    let shots: Vec<Shot> = (0..frames)
        .map(|i| pan_shot(18.0 * i as f64 / (frames - 1) as f64, focal))
        .collect();

    let solved = solve_with(
        frames,
        SolveOptions {
            fov: Some(true_fov),
            exclude_bbox: None,
            allow_degenerate: true,
        },
        |f| {
            Some((
                width,
                height,
                scene::picture(&room, &shots[f], width, height),
            ))
        },
    )
    .expect("pure rotation solves");

    assert_eq!(solved.regime, CameraRegime::PureRotation);
    assert_eq!(solved.shot.cameras.len(), frames);
    assert!(
        solved.shot.error < 0.8,
        "reproj error={}",
        solved.shot.error
    );

    let first = solved.shot.cameras[0];
    let rest = focal_of_fov(hf, REST_FOV);
    let expected_z = (rest - focal) / hf;
    assert!(
        expected_z.abs() > 0.5,
        "65 deg must differ from 40 deg rest"
    );
    assert!(
        (first.z - expected_z).abs() < 1e-9,
        "z={} expected {expected_z}",
        first.z
    );
    let cam = kerf_geom::place::Camera::of(
        &kerf_geom::place::Lens {
            at: [first.x, first.y, first.z],
            tilt: first.tilt,
            pan: first.pan,
            roll: first.roll,
            fov: first.fov,
        },
        (wf, hf),
        None,
    );
    assert!(
        (cam.eye[2] + cam.focal).abs() < 1e-6,
        "eye[2]={} must equal -focal={}",
        cam.eye[2],
        -cam.focal
    );
    let last_pan = solved.shot.cameras.last().unwrap().pan.abs();
    assert!(
        (last_pan - 18.0).abs() < 1.5,
        "recovered pan={last_pan} expected ~18 deg"
    );
}

#[test]
fn pure_rotation_unwraps_pan_smoothly_across_180_degrees() {
    let (width, height) = (320usize, 180usize);
    let hf = height as f64;
    let true_fov = 55.0;
    let focal = focal_of_fov(hf, true_fov);
    let mut room = scene::room();
    // Enclose the back wall so a full 215-degree nodal pan sees textured geometry all around.
    room.push(scene::Surface {
        origin: [0.0, 0.0, -14.0],
        axis_u: [1.0, 0.0, 0.0],
        axis_v: [0.0, 1.0, 0.0],
        reach: [100.0, 100.0],
        seed: 9.0,
    });
    let frames = 44usize;
    let shots: Vec<Shot> = (0..frames)
        .map(|i| pan_shot(215.0 * i as f64 / (frames - 1) as f64, focal))
        .collect();

    let solved = solve_with(
        frames,
        SolveOptions {
            fov: Some(true_fov),
            exclude_bbox: None,
            allow_degenerate: true,
        },
        |f| {
            Some((
                width,
                height,
                scene::picture(&room, &shots[f], width, height),
            ))
        },
    )
    .expect("215-deg pure rotation solves");

    assert_eq!(solved.regime, CameraRegime::PureRotation);
    assert_eq!(solved.shot.cameras.len(), frames);
    for pair in solved.shot.cameras.windows(2) {
        let step = (pair[1].pan - pair[0].pan).abs();
        assert!(
            step < 12.0,
            "pan jumped across +/-180 wrap: {} -> {} (delta={step})",
            pair[0].pan,
            pair[1].pan
        );
    }
    let end_pan = solved.shot.cameras.last().unwrap().pan.abs();
    assert!(
        end_pan > 195.0 && end_pan < 235.0,
        "unwrapped end pan={end_pan} expected ~215 deg"
    );
}

#[test]
fn exclude_bbox_ignores_moving_foreground_distractor() {
    let (width, height) = (320usize, 180usize);
    let focal = focal_of_fov(height as f64, REST_FOV);
    let room = scene::room();
    let base = scene::picture(&room, &pan_shot(0.0, focal), width, height);
    let frames = 10usize;
    let make_frame = |f: usize| {
        let mut img = base.clone();
        // Smooth, high-contrast moving plaid covering the central ~70% of the frame so KLT tracks
        // it cleanly unless excluded by `exclude_bbox`.
        let shift = (f as f64) * 2.5;
        let x0 = (width * 10) / 100;
        let x1 = (width * 90) / 100;
        let y0 = (height * 10) / 100;
        let y1 = (height * 90) / 100;
        for y in y0..y1 {
            for x in x0..x1 {
                let u = (x as f64 - shift) * 0.45;
                let v = (y as f64 - shift * 0.4) * 0.45;
                let lum = (128.0 + 115.0 * (u.sin() * v.sin())).clamp(0.0, 255.0) as u8;
                let idx = (y * width + x) * 4;
                img[idx] = lum;
                img[idx + 1] = lum;
                img[idx + 2] = lum;
                img[idx + 3] = 255;
            }
        }
        Some((width, height, img))
    };

    let solved = solve_with(
        frames,
        SolveOptions {
            fov: Some(REST_FOV),
            exclude_bbox: Some([0.08, 0.08, 0.92, 0.92]),
            allow_degenerate: true,
        },
        make_frame,
    )
    .expect("static background solves with exclude_bbox");

    assert_eq!(solved.regime, CameraRegime::Static);
    assert!(solved.shot.error < 0.2, "error={}", solved.shot.error);
}

#[test]
fn segment_frames_splits_hard_and_flash_cuts_while_preserving_fast_pan_and_strobe() {
    let (width, height) = (320usize, 180usize);
    let focal = focal_of_fov(height as f64, REST_FOV);
    let room = scene::room();
    let wall = scene::wall();
    let other = Shot::looking([40.0, 0.0, 0.0], [40.0, 0.0, 10.0], 0.0, 200.0);
    let white_flash = || (width, height, vec![250u8; width * height * 4]);

    // 1. Hard cut at frame 6 between two distinct 3D scenes -> exactly 2 segments.
    let mut hard_cut_frames: Vec<(usize, usize, Vec<u8>)> = (0..6)
        .map(|i| {
            (
                width,
                height,
                scene::picture(&room, &pan_shot(i as f64 * 1.5, focal), width, height),
            )
        })
        .collect();
    for i in 0..6 {
        let wall_shot = Shot::looking(
            [40.0 + i as f64 * 0.2, 0.0, 0.0],
            [40.0 + i as f64 * 0.2, 0.0, 10.0],
            0.0,
            200.0,
        );
        hard_cut_frames.push((
            width,
            height,
            scene::picture(&wall, &wall_shot, width, height),
        ));
    }
    let seg_hard = cuts::segment_frames(&hard_cut_frames);
    assert_eq!(seg_hard.segments.len(), 2, "{seg_hard:?}");
    assert_eq!(seg_hard.cut_indices, vec![6]);
    assert_eq!(seg_hard.segments[0].frames, vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(seg_hard.segments[1].frames, vec![6, 7, 8, 9, 10, 11]);

    // 2. Flash-cut transition (white flash at frame 5 separating room and wall) -> 2 segments,
    //    flash frame excluded from both.
    let mut flash_cut_frames: Vec<(usize, usize, Vec<u8>)> = (0..5)
        .map(|i| {
            (
                width,
                height,
                scene::picture(&room, &pan_shot(i as f64 * 1.0, focal), width, height),
            )
        })
        .collect();
    flash_cut_frames.push(white_flash());
    for _ in 0..5 {
        flash_cut_frames.push((width, height, scene::picture(&wall, &other, width, height)));
    }
    let seg_fc = cuts::segment_frames(&flash_cut_frames);
    assert_eq!(seg_fc.flash_indices, vec![5], "{seg_fc:?}");
    assert_eq!(seg_fc.segments.len(), 2, "{seg_fc:?}");
    assert_eq!(seg_fc.cut_indices, vec![6]);
    assert!(!seg_fc.segments[0].frames.contains(&5));
    assert!(!seg_fc.segments[1].frames.contains(&5));

    // 3. Intra-shot strobe flash inside one continuous pan -> flash omitted, STILL 1 shot!
    let mut strobe_frames: Vec<(usize, usize, Vec<u8>)> = (0..10)
        .map(|i| {
            if i == 5 {
                white_flash()
            } else {
                (
                    width,
                    height,
                    scene::picture(&room, &pan_shot(i as f64 * 1.2, focal), width, height),
                )
            }
        })
        .collect();
    let seg_strobe = cuts::segment_frames(&strobe_frames);
    assert_eq!(seg_strobe.flash_indices, vec![5], "{seg_strobe:?}");
    assert_eq!(
        seg_strobe.segments.len(),
        1,
        "intra-shot strobe must bridge geometrically without splitting: {seg_strobe:?}"
    );
    assert!(seg_strobe.cut_indices.is_empty());
    assert_eq!(
        seg_strobe.segments[0].frames,
        vec![0, 1, 2, 3, 4, 6, 7, 8, 9]
    );
    strobe_frames.clear();

    // 4. Fast continuous pan (4.5 deg/frame across textured room) -> KLT+homography verifies
    //    geometric continuity so it is NOT falsely split even with elevated pixel MAD.
    let fast_pan: Vec<(usize, usize, Vec<u8>)> = (0..8)
        .map(|i| {
            (
                width,
                height,
                scene::picture(&room, &pan_shot(i as f64 * 4.5, focal), width, height),
            )
        })
        .collect();
    let seg_pan = cuts::segment_frames(&fast_pan);
    assert_eq!(
        seg_pan.segments.len(),
        1,
        "fast continuous pan must not be falsely split: {seg_pan:?}"
    );
    assert!(seg_pan.cut_indices.is_empty());

    // 5. Dark-to-dark scene cut (low luma MAD < 0.08, high RGB Bhattacharyya) -> detected!
    let solid = |r: u8, g: u8, b: u8| -> (usize, usize, Vec<u8>) {
        let mut buf = vec![0u8; width * height * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        (width, height, buf)
    };
    let mut dark_cut = Vec::new();
    for _ in 0..4 {
        dark_cut.push(solid(10, 15, 65));
    }
    for _ in 0..4 {
        dark_cut.push(solid(68, 12, 10));
    }
    let m_dark = cuts::compare_frames(&dark_cut[3], &dark_cut[4]);
    assert!(
        m_dark.luma_mad < 0.12,
        "test fixture should have low luma MAD, got {}",
        m_dark.luma_mad
    );
    assert!(
        m_dark.is_cut,
        "dark-to-dark color scene cut must be detected via histogram Bhattacharyya: {m_dark:?}"
    );
    let seg_dark = cuts::segment_frames(&dark_cut);
    assert_eq!(seg_dark.segments.len(), 2, "{seg_dark:?}");
    assert_eq!(seg_dark.cut_indices, vec![4]);

    // 6. 1-frame pure-white flash right before a bright shot (mean_luma ~0.82) must still be
    //    classified as a flash (2 shots, NOT 3 shots with a bogus 1-frame static flash shot).
    let mut bright_flash_cut = Vec::new();
    for _ in 0..4 {
        bright_flash_cut.push(solid(40, 50, 75));
    }
    bright_flash_cut.push(solid(255, 255, 255));
    for _ in 0..4 {
        bright_flash_cut.push(solid(223, 210, 182));
    }
    let seg_bf = cuts::segment_frames(&bright_flash_cut);
    assert_eq!(seg_bf.flash_indices, vec![4], "{seg_bf:?}");
    assert_eq!(seg_bf.segments.len(), 2, "{seg_bf:?}");
    assert_eq!(seg_bf.cut_indices, vec![5]);
}
