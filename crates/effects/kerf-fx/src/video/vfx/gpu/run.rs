//! [`Kernel::run`]: the passes each kernel takes on the GPU, and [`Kernel::held`] and
//! [`Kernel::in_gamut`], which bring a picture to where an effect written for less works on it and
//! put it back.

use super::stage::{hist_u_bytes, stage, Stage, U};
use super::*;
use crate::video::effects::gaussian_boxes;
use crate::video::gpu::run as run_ops;
use kerf_gpu::{wgpu, Frame, Picture};

impl Kernel {
    /// `effect` on a picture brought under 1 and put back, as a picture holding values over 1
    /// needs for an effect written for 0 to 1: `src` is the picture, and `effect` runs on it with
    /// its pixels each under 1.
    pub fn held(
        frame: &mut Frame<'static>,
        picture: Picture,
        effect: impl FnOnce(&mut Frame<'static>, Picture) -> Option<Picture>,
    ) -> Option<Picture> {
        let stage = stage(frame.gpu())?;
        let unit = stage.pass(frame, &stage.to_unit, &picture, None, &U::default());
        let done = effect(frame, unit)?;
        let out = stage.pass(
            frame,
            &stage.from_unit,
            &done,
            Some(&picture),
            &U::default(),
        );
        frame.release(done);
        frame.release(picture);
        Some(out)
    }

    /// `effect` on a picture brought inside BT.709 and put back: `Image::to_gamut` and its way back.
    pub fn in_gamut(
        frame: &mut Frame<'static>,
        picture: Picture,
        effect: impl FnOnce(&mut Frame<'static>, Picture) -> Option<Picture>,
    ) -> Option<Picture> {
        let stage = stage(frame.gpu())?;
        let inside = stage.pass(frame, &stage.to_gamut, &picture, None, &U::default());
        let done = effect(frame, inside)?;
        let out = stage.pass(
            frame,
            &stage.from_gamut,
            &done,
            Some(&picture),
            &U::default(),
        );
        frame.release(done);
        frame.release(picture);
        Some(out)
    }

    /// The kernel on `picture`, or `None` when the kernels did not build.
    pub fn run(&self, frame: &mut Frame<'static>, picture: Picture) -> Option<Picture> {
        let stage = stage(frame.gpu())?;
        Some(match self {
            Kernel::Nothing => picture,
            Kernel::Noise {
                amount,
                grain,
                colored,
                clip,
                hashes,
            } => {
                let numbers = U::noise(*amount, *grain, *colored, *clip, *hashes);
                one_pass(stage, frame, picture, &stage.noise, &numbers)
            }
            Kernel::ColorKey {
                key,
                tolerance,
                softness,
            } => {
                let numbers = U::color_key(*key, *tolerance, *softness);
                one_pass(stage, frame, picture, &stage.color_key, &numbers)
            }
            Kernel::LumaKey { threshold, cutoff } => {
                let numbers = U::floats([*threshold, *cutoff, 0.0, 0.0]);
                one_pass(stage, frame, picture, &stage.luma_key, &numbers)
            }
            Kernel::LogoCutout {
                background,
                threshold,
                softness,
                unmultiply,
                invert,
            } => {
                let numbers =
                    U::logo_cutout(*background, *threshold, *softness, *unmultiply, *invert);
                one_pass(stage, frame, picture, &stage.logo_cutout, &numbers)
            }
            Kernel::UltraKey(key) => ultra_key(stage, frame, picture, key)?,
            Kernel::RadialZoom {
                kind,
                center,
                zoom,
                arc,
                quality,
            } => {
                let numbers = U::radial_zoom(*kind, *center, *zoom, *arc, *quality);
                encoded_pass(stage, frame, picture, &stage.radial_zoom, &numbers)
            }
            Kernel::Lumetri(lumetri) => return lumetri.run(frame, picture),
            Kernel::Grain(grain) => {
                let numbers = U::grain(grain);
                encoded_pass(stage, frame, picture, &stage.add_grain, &numbers)
            }
            Kernel::Mosaic {
                block,
                blocks,
                soft,
            } => mosaic(stage, frame, picture, *block, *blocks, *soft),
            Kernel::Kept(kept) => kept_color(stage, frame, picture, kept),
            Kernel::KeyCleaner {
                around,
                strength,
                contrast,
                reduce_chatter,
            } => key_cleaner(
                stage,
                frame,
                picture,
                around,
                (*strength, *contrast),
                *reduce_chatter,
            )?,
            Kernel::Choke {
                radius,
                between,
                choked,
                dilate,
                matte,
            } => choke(
                stage,
                frame,
                picture,
                (*radius, *between),
                (*choked, *dilate, *matte),
            )?,
            Kernel::Optics {
                center,
                fit,
                focal,
                reach,
                half,
                reverse,
            } => {
                let numbers = U::optics(*center, *fit, *focal, *reach, *half, *reverse);
                encoded_pass(stage, frame, picture, &stage.optics, &numbers)
            }
            Kernel::Sphere {
                turn,
                share,
                layout,
            } => {
                let numbers = U::sphere(*turn, *share, *layout);
                one_pass(stage, frame, picture, &stage.sphere, &numbers)
            }
            Kernel::PlaneToSphere {
                turn,
                half,
                feather,
                layout,
            } => {
                let numbers = U::plane_to_sphere(*turn, *half, *feather, *layout);
                one_pass(stage, frame, picture, &stage.plane_to_sphere, &numbers)
            }
            Kernel::Lens {
                center,
                reach,
                curvature,
            } => {
                let numbers = U::floats([center[0], center[1], *reach, *curvature]);
                one_pass(stage, frame, picture, &stage.lens, &numbers)
            }
            Kernel::Cineon { way, told } => {
                let numbers = U::cineon(*way, told);
                one_pass(stage, frame, picture, &stage.cineon, &numbers)
            }
            Kernel::Bilateral {
                ri,
                stride,
                r2_lim,
                sig_s2,
                sig_r2,
                colorize,
            } => {
                let numbers = U {
                    a: [*ri, *stride, u32::from(*colorize), 0],
                    p0: [*r2_lim, *sig_s2, *sig_r2, 0.0],
                    ..U::default()
                };
                encoded_pass(stage, frame, picture, &stage.bilateral, &numbers)
            }
            Kernel::Median { radius } => {
                let numbers = U {
                    a: [*radius, 0, 0, 0],
                    ..U::default()
                };
                one_pass(stage, frame, picture, &stage.median_rgba, &numbers)
            }
            Kernel::DustScratches {
                radius,
                threshold,
                on_alpha,
            } => {
                let numbers = U {
                    a: [*radius, u32::from(*on_alpha), 0, 0],
                    p0: [*threshold, 0.0, 0.0, 0.0],
                    ..U::default()
                };
                encoded_pass(stage, frame, picture, &stage.dust_scratches, &numbers)
            }
            Kernel::AutoCorrect {
                kind,
                black_clip,
                white_clip,
                snap_midtones,
                blend,
            } => auto_correct(
                stage,
                frame,
                picture,
                (*kind, *snap_midtones),
                [*black_clip, *white_clip, *blend],
            ),
            Kernel::ShadowHighlight(sh) => shadow_highlight(stage, frame, picture, sh)?,
            Kernel::AutoSpill {
                amount,
                range,
                luma,
            } => auto_spill(stage, frame, picture, *amount, *range, *luma),
            Kernel::Upscale(up) => upscale(stage, frame, picture, up)?,
            Kernel::VrFilter {
                mode,
                layout,
                sigma,
                param,
                show_noise,
            } => vr_filter(
                stage,
                frame,
                picture,
                (*mode, *layout, *show_noise),
                (*sigma, *param),
            )?,
        })
    }
}

/// One pass of `pipeline` on `picture`, which it releases.
fn one_pass(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    pipeline: &wgpu::ComputePipeline,
    numbers: &U,
) -> Picture {
    let out = stage.pass(frame, pipeline, &picture, None, numbers);
    frame.release(picture);
    out
}

/// One pass of `pipeline` on `picture` encoded as a kept effect's picture is, decoded after it.
fn encoded_pass(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    pipeline: &wgpu::ComputePipeline,
    numbers: &U,
) -> Picture {
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    frame.release(picture);
    let done = stage.pass(frame, pipeline, &encoded, None, numbers);
    frame.release(encoded);
    let out = stage.pass(frame, &stage.decode_kept, &done, None, &U::default());
    frame.release(done);
    out
}

/// Ultra Key, its matte choked and softened first when it is told to be.
fn ultra_key(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    key: &UltraKey,
) -> Option<Picture> {
    let numbers = U {
        a: [key.output, key.dominant, u32::from(key.corrects), 0],
        p0: [key.key[0], key.key[1], key.key[2], key.key_size],
        p1: [key.gain, key.highlight, key.shadow, key.tolerance],
        p2: [key.pedestal, key.contrast, key.mid, key.spill],
        p3: [key.desaturate, key.range, key.spill_luma, 0.0],
        p4: [key.correction[0], key.correction[1], key.correction[2], 0.0],
        ..U::default()
    };
    let out = if key.choke > 0.0 || key.soften > 0.0 {
        let mut matte = stage.pass(frame, &stage.ultra_matte, &picture, None, &numbers);
        if key.choke > 0.0 {
            let copy = frame.copy(&matte);
            let sigma = (key.choke * 4.0 * key.px_scale).max(0.5);
            let blurred = blur_plane(frame, copy, sigma)?;
            let choked = stage.pass(
                frame,
                &stage.ultra_choke,
                &matte,
                Some(&blurred),
                &U::floats([key.choke * 0.5, 0.0, 0.0, 0.0]),
            );
            frame.release(blurred);
            frame.release(matte);
            matte = choked;
        }
        if key.soften > 0.0 {
            matte = blur_plane(frame, matte, key.soften * 10.0 * key.px_scale)?;
        }
        let out = stage.pass(frame, &stage.ultra_keyed, &picture, Some(&matte), &numbers);
        frame.release(matte);
        out
    } else {
        stage.pass(frame, &stage.ultra_key, &picture, None, &numbers)
    };
    frame.release(picture);
    Some(out)
}

/// Mosaic, of `blocks` blocks each `block` in size.
fn mosaic(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    block: [f32; 2],
    blocks: [u32; 2],
    soft: f32,
) -> Picture {
    let numbers = U::floats([block[0], block[1], soft, 0.0]);
    // A picture with a pixel to each block, which every pixel of the block then reads.
    let small = frame.take(blocks[0], blocks[1]);
    frame.dispatch(
        &stage.mosaic_blocks,
        &stage.layout,
        &numbers.bytes(),
        (&picture.view, &small.view, None),
        (blocks[0].div_ceil(16), blocks[1].div_ceil(16)),
    );
    let out = stage.pass(frame, &stage.mosaic, &picture, Some(&small), &numbers);
    frame.release(small);
    frame.release(picture);
    out
}

/// A color effect kept from EffectCraft, in its one pass, with its table when it reads one.
fn kept_color(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    kept: &KeptColor,
) -> Picture {
    let (pipeline, table, numbers) = kept_numbers(stage, kept);
    let table = table.map(|table| frame.image(&table));
    let out = stage.pass(frame, pipeline, &picture, table.as_ref(), &numbers);
    if let Some(table) = table {
        frame.release(table);
    }
    frame.release(picture);
    out
}

/// The pass a kept color effect takes, the table it reads if it reads one, and its numbers.
fn kept_numbers<'s>(
    stage: &'s Stage,
    kept: &KeptColor,
) -> (&'s wgpu::ComputePipeline, Option<Image>, U) {
    match kept {
        KeptColor::Through => (&stage.kept_through, None, U::default()),
        KeptColor::PhotoFilter(told) => {
            let [r, g, b] = told.color;
            let numbers = U {
                p0: [r, g, b, told.density],
                p1: [told.keep, 0.0, 0.0, 0.0],
                ..U::default()
            };
            (&stage.photo_filter, None, numbers)
        }
        KeptColor::Unmult(told) => {
            let numbers = U {
                p0: [told.white, told.start, told.width, told.decontaminate],
                p1: [told.clip, 0.0, 0.0, 0.0],
                ..U::default()
            };
            (&stage.unmult, None, numbers)
        }
        KeptColor::Curves { curved, table } => {
            let table = Image {
                w: KEPT_CURVE_STEPS + 1,
                h: 4,
                px: table.clone(),
            };
            let numbers = U {
                a: [*curved, 0, 0, 0],
                ..U::default()
            };
            (&stage.curves, Some(table), numbers)
        }
        KeptColor::HueSaturation {
            master,
            colorize,
            ranges,
        } => {
            // A row to a range: where it is, then what it does.
            let mut table = Image::new(2, ranges.len().max(1));
            for (range, row) in ranges.iter().zip(table.px.as_chunks_mut::<8>().0) {
                *row = [
                    range.start,
                    range.end,
                    range.fall_start,
                    range.fall_end,
                    range.hue,
                    range.sat,
                    range.light,
                    0.0,
                ];
            }
            let [h, s, l] = colorize.unwrap_or_default();
            let numbers = U {
                a: [u32::from(colorize.is_some()), ranges.len() as u32, 0, 0],
                p0: [master[0], master[1], master[2], 0.0],
                p1: [h, s, l, 0.0],
                ..U::default()
            };
            (&stage.hue_saturation, Some(table), numbers)
        }
        KeptColor::SelectiveColor { take, relative } => {
            let table = Image {
                w: 9,
                h: 1,
                px: take.iter().flatten().copied().collect(),
            };
            let numbers = U {
                a: [u32::from(*relative), 0, 0, 0],
                ..U::default()
            };
            (&stage.selective_color, Some(table), numbers)
        }
        KeptColor::Spill {
            primary,
            amount,
            range,
            luma,
            key_hue,
            tolerance,
            desaturate,
            neutral,
        } => {
            let numbers = U {
                a: [*primary, 0, 0, 0],
                p0: [*amount, *range, *luma, *key_hue],
                p1: [*tolerance, *desaturate, *neutral, 0.0],
                ..U::default()
            };
            (&stage.spill, None, numbers)
        }
    }
}

/// The Key Cleaner: the colors around each pixel, where it looks for any, and the key's edge
/// cleaned up with them (including optional `reduce_chatter` matte smoothing).
fn key_cleaner(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    around: &Option<Vec<u32>>,
    (strength, contrast): (f32, f32),
    reduce_chatter: bool,
) -> Option<Picture> {
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    let around = match around {
        Some(radii) => {
            let again = frame.copy(&encoded);
            if radii.iter().all(|radius| *radius == 0) {
                Some(again)
            } else {
                Some(run_ops(
                    frame,
                    again,
                    &[FxOp::Gaussian {
                        rx: radii.clone(),
                        ry: radii.clone(),
                        repeat: true,
                    }],
                )?)
            }
        }
        None => None,
    };
    let chatter_blurred = if reduce_chatter {
        let radii: Vec<u32> = kerf_raster_fx::box_radii(1.0, 3)
            .into_iter()
            .map(|r| r as u32)
            .collect();
        let copy = frame.copy(&encoded);
        Some(blur_plane_repeat(frame, copy, &radii)?)
    } else {
        None
    };
    frame.release(picture);
    let cleaned = stage.pass(
        frame,
        &stage.key_clean,
        &encoded,
        around.as_ref(),
        &U {
            a: [u32::from(around.is_some()), u32::from(reduce_chatter), 0, 0],
            p0: [strength, contrast, 0.0, 0.0],
            ..U::default()
        },
    );
    if let Some(around) = around {
        frame.release(around);
    }
    frame.release(encoded);
    let final_encoded = if let Some(chatter) = chatter_blurred {
        let out = stage.pass(
            frame,
            &stage.key_clean_chatter,
            &cleaned,
            Some(&chatter),
            &U {
                p0: [0.0, contrast, 0.0, 0.0],
                ..U::default()
            },
        );
        frame.release(chatter);
        frame.release(cleaned);
        out
    } else {
        cleaned
    };
    let out = stage.pass(
        frame,
        &stage.decode_kept,
        &final_encoded,
        None,
        &U::default(),
    );
    frame.release(final_encoded);
    Some(out)
}

/// The Simple Choker: its matte eroded (`dilate = false`) or spread (`dilate = true`) across,
/// then down, then put on the picture (filling transparent RGB via σ=3 blur on spread).
fn choke(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    (radius, between): (u32, f32),
    (choked, dilate, matte): (bool, bool, bool),
) -> Option<Picture> {
    let numbers_morph = U {
        a: [radius, u32::from(dilate), 0, 0],
        ..U::default()
    };
    let across = stage.pass(frame, &stage.choke_rows, &picture, None, &numbers_morph);
    let down = stage.pass(frame, &stage.choke_columns, &across, None, &numbers_morph);
    frame.release(across);
    let out = if dilate && choked && !matte {
        let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
        frame.release(picture);
        let radii: Vec<u32> = kerf_raster_fx::box_radii(3.0, 3)
            .into_iter()
            .map(|r| r as u32)
            .collect();
        let blur_in = frame.copy(&encoded);
        let blurred = run_ops(
            frame,
            blur_in,
            &[FxOp::Gaussian {
                rx: radii.clone(),
                ry: radii,
                repeat: false,
            }],
        )?;
        let filled = stage.pass(
            frame,
            &stage.choke_fill,
            &encoded,
            Some(&blurred),
            &U::default(),
        );
        frame.release(encoded);
        frame.release(blurred);
        let numbers_put = U {
            a: [radius, u32::from(choked), u32::from(matte), 1],
            p0: [between, 0.0, 0.0, 0.0],
            ..U::default()
        };
        let out = stage.pass(frame, &stage.choke_put, &filled, Some(&down), &numbers_put);
        frame.release(filled);
        out
    } else {
        let numbers_put = U {
            a: [radius, u32::from(choked), u32::from(matte), 0],
            p0: [between, 0.0, 0.0, 0.0],
            ..U::default()
        };
        let out = stage.pass(frame, &stage.choke_put, &picture, Some(&down), &numbers_put);
        frame.release(picture);
        out
    };
    frame.release(down);
    Some(out)
}

/// `blur_plane` of `vfx`, with its plane in the red of a picture.
fn blur_plane(frame: &mut Frame<'static>, plane: Picture, sigma: f32) -> Option<Picture> {
    if sigma <= 0.3 {
        return Some(plane);
    }
    let (rx, ry) = gaussian_boxes(plane.w as usize, plane.h as usize, sigma, sigma);
    run_ops(
        frame,
        plane,
        &[FxOp::Gaussian {
            rx,
            ry,
            repeat: false,
        }],
    )
}

/// Blur a single-channel plane using repeated-edge box passes (matching `kerf_raster_fx::gauss_plane`).
fn blur_plane_repeat(
    frame: &mut Frame<'static>,
    picture: Picture,
    radii: &[u32],
) -> Option<Picture> {
    if radii.is_empty() || radii.iter().all(|&r| r == 0) {
        return Some(picture);
    }
    let rx = radii.to_vec();
    let ry = radii.to_vec();
    run_ops(
        frame,
        picture,
        &[FxOp::Gaussian {
            rx,
            ry,
            repeat: true,
        }],
    )
}

/// GPU-resident Auto Levels (`kind = 0`), Auto Contrast (`kind = 1`), and Auto Color (`kind = 2`).
fn auto_correct(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    (kind, snap_midtones): (u32, bool),
    [black_clip, white_clip, blend]: [f32; 3],
) -> Picture {
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    frame.release(picture);
    let (w, h) = (encoded.w, encoded.h);
    let np = &stage.no_picture;
    let hist_buf = frame.storage_buffer(3 * 1024 * 4);
    let params_buf = frame.storage_buffer(16 * 4);

    // 1. Clear 3x1024 histogram bins.
    let g0_clear = stage.hist_g0(
        frame,
        &hist_u_bytes([3 * 1024, 0, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
        [np, np, np],
    );
    let g1_hist = stage.hist_g1(frame, &hist_buf, &stage.dummy_dst);
    frame.dispatch_groups(
        &stage.hist_clear,
        &[&g0_clear, &g1_hist],
        ((3 * 1024u32).div_ceil(64), 1, 1),
    );

    // 2. Accumulate 3x1024 alpha-weighted R/G/B histograms.
    let g0_accum = stage.hist_g0(
        frame,
        &hist_u_bytes([w, h, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
        [&encoded.view, np, np],
    );
    frame.dispatch_groups(
        &stage.hist_accum,
        &[&g0_accum, &g1_hist],
        (w.div_ceil(16), h.div_ceil(16), 1),
    );

    // 3. Wave64-parallel CDF percentile clip into `params_buf[0..9]`.
    let g0_solve = stage.hist_g0(
        frame,
        &hist_u_bytes(
            [w, h, kind, 0],
            [black_clip, white_clip, 0.0, 0.0],
            [0.0; 4],
            [0.0; 4],
        ),
        [np, np, np],
    );
    let g1_params = stage.hist_g1(frame, &params_buf, &stage.dummy_dst);
    let g2_hist_ro = stage.hist_g2(frame, &hist_buf);
    frame.dispatch_groups(
        &stage.hist_solve_auto,
        &[&g0_solve, &g1_params, &g2_hist_ro],
        (1, 1, 1),
    );

    // 4. Optional Auto Color neutral-midtone gamma solve (reuses `hist_buf[0..4]`).
    let g2_params_ro = stage.hist_g2(frame, &params_buf);
    if kind == 2 && snap_midtones {
        let g0_clear4 = stage.hist_g0(
            frame,
            &hist_u_bytes([4, 0, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [np, np, np],
        );
        frame.dispatch_groups(&stage.hist_clear, &[&g0_clear4, &g1_hist], (1, 1, 1));

        let g0_mid = stage.hist_g0(
            frame,
            &hist_u_bytes([w, h, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [&encoded.view, np, np],
        );
        frame.dispatch_groups(
            &stage.auto_midtone_accum,
            &[&g0_mid, &g1_hist, &g2_params_ro],
            (w.div_ceil(16), h.div_ceil(16), 1),
        );
        frame.dispatch_groups(
            &stage.hist_solve_midtones,
            &[&g0_clear4, &g1_params, &g2_hist_ro],
            (1, 1, 1),
        );
    }

    // 5. Apply stretch + gamma + blend into `done`, then decode to linear light.
    let done = frame.take(w, h);
    let g0_apply = stage.hist_g0(
        frame,
        &hist_u_bytes([w, h, 0, 0], [blend, 0.0, 0.0, 0.0], [0.0; 4], [0.0; 4]),
        [&encoded.view, np, np],
    );
    let g1_done = stage.hist_g1(frame, &stage.dummy_rw, &done.view);
    frame.dispatch_groups(
        &stage.auto_apply,
        &[&g0_apply, &g1_done, &g2_params_ro],
        (w.div_ceil(16), h.div_ceil(16), 1),
    );
    frame.release(encoded);
    let out = stage.pass(frame, &stage.decode_kept, &done, None, &U::default());
    frame.release(done);
    out
}

/// GPU-resident Shadow/Highlight tonal recovery using strip-parallel box blur + atomic luma CDF.
fn shadow_highlight(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    sh: &ShadowHighlight,
) -> Option<Picture> {
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    frame.release(picture);
    let (w, h) = (encoded.w, encoded.h);
    let np = &stage.no_picture;
    let needs_clip = sh.black_clip > 0.0 || sh.white_clip > 0.0;
    let hist_buf = frame.storage_buffer(1024 * 4);
    let params_buf = frame.storage_buffer(16 * 4);
    let g1_hist = stage.hist_g1(frame, &hist_buf, &stage.dummy_dst);
    let g1_params = stage.hist_g1(frame, &params_buf, &stage.dummy_dst);
    let g2_hist_ro = stage.hist_g2(frame, &hist_buf);
    let g2_params_ro = stage.hist_g2(frame, &params_buf);

    // 1. Pre-adjust luma histogram (when auto_amounts or black/white clip needs it).
    if sh.auto_amounts || needs_clip {
        let g0_clear = stage.hist_g0(
            frame,
            &hist_u_bytes([1024, 0, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [np, np, np],
        );
        frame.dispatch_groups(
            &stage.hist_clear,
            &[&g0_clear, &g1_hist],
            (1024u32.div_ceil(64), 1, 1),
        );
        let g0_accum = stage.hist_g0(
            frame,
            &hist_u_bytes([w, h, 1, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [&encoded.view, np, np],
        );
        frame.dispatch_groups(
            &stage.hist_accum,
            &[&g0_accum, &g1_hist],
            (w.div_ceil(16), h.div_ceil(16), 1),
        );
    }
    let g0_solve0 = stage.hist_g0(
        frame,
        &hist_u_bytes(
            [w, h, 0, u32::from(sh.auto_amounts)],
            [
                sh.shadow_amount,
                sh.highlight_amount,
                sh.black_clip,
                sh.white_clip,
            ],
            [0.0; 4],
            [0.0; 4],
        ),
        [np, np, np],
    );
    frame.dispatch_groups(
        &stage.hist_solve_sh,
        &[&g0_solve0, &g1_params, &g2_hist_ro],
        (1, 1, 1),
    );

    // 2. Local luminance planes blurred via O(1) strip-parallel box blur.
    let luma = stage.pass(frame, &stage.sh_luma, &encoded, None, &U::default());
    let same_radii = sh.shadow_radii == sh.highlight_radii;
    let luma_h_src = (!same_radii).then(|| frame.copy(&luma));
    let base_s = blur_plane_repeat(frame, luma, &sh.shadow_radii)?;
    let base_h = match luma_h_src {
        Some(src) => Some(blur_plane_repeat(frame, src, &sh.highlight_radii)?),
        None => None,
    };

    // 3. Apply Shadow/Highlight curve.
    let mut done = frame.take(w, h);
    let g0_apply = stage.hist_g0(
        frame,
        &hist_u_bytes(
            [w, h, 0, 0],
            [
                sh.shadow_tonal_width,
                sh.highlight_tonal_width,
                sh.color_correction,
                sh.midtone_contrast,
            ],
            [sh.blend, 0.0, 0.0, 0.0],
            [0.0; 4],
        ),
        [
            &encoded.view,
            &base_s.view,
            base_h.as_ref().map_or(&base_s.view, |p| &p.view),
        ],
    );
    let g1_done = stage.hist_g1(frame, &stage.dummy_rw, &done.view);
    frame.dispatch_groups(
        &stage.sh_apply,
        &[&g0_apply, &g1_done, &g2_params_ro],
        (w.div_ceil(16), h.div_ceil(16), 1),
    );
    frame.release(encoded);
    frame.release(base_s);
    if let Some(bh) = base_h {
        frame.release(bh);
    }

    // 4. Optional post-adjust Black / White Clip range restoration.
    if needs_clip {
        let g0_clear = stage.hist_g0(
            frame,
            &hist_u_bytes([1024, 0, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [np, np, np],
        );
        frame.dispatch_groups(
            &stage.hist_clear,
            &[&g0_clear, &g1_hist],
            (1024u32.div_ceil(64), 1, 1),
        );
        let g0_accum = stage.hist_g0(
            frame,
            &hist_u_bytes([w, h, 1, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [&done.view, np, np],
        );
        frame.dispatch_groups(
            &stage.hist_accum,
            &[&g0_accum, &g1_hist],
            (w.div_ceil(16), h.div_ceil(16), 1),
        );
        let g0_solve1 = stage.hist_g0(
            frame,
            &hist_u_bytes(
                [w, h, 1, 0],
                [0.0, 0.0, sh.black_clip, sh.white_clip],
                [0.0; 4],
                [0.0; 4],
            ),
            [np, np, np],
        );
        frame.dispatch_groups(
            &stage.hist_solve_sh,
            &[&g0_solve1, &g1_params, &g2_hist_ro],
            (1, 1, 1),
        );
        let clipped = frame.take(w, h);
        let g0_clip = stage.hist_g0(
            frame,
            &hist_u_bytes([w, h, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
            [&done.view, np, np],
        );
        let g1_clipped = stage.hist_g1(frame, &stage.dummy_rw, &clipped.view);
        frame.dispatch_groups(
            &stage.sh_clip_apply,
            &[&g0_clip, &g1_clipped, &g2_params_ro],
            (w.div_ceil(16), h.div_ceil(16), 1),
        );
        frame.release(done);
        done = clipped;
    }

    let out = stage.pass(frame, &stage.decode_kept, &done, None, &U::default());
    frame.release(done);
    Some(out)
}

/// GPU-resident Advanced Spill Suppressor Standard (`method = 0`): atomic excess reduction + suppress.
fn auto_spill(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    amount: f32,
    range: f32,
    luma: f32,
) -> Picture {
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    frame.release(picture);
    let (w, h) = (encoded.w, encoded.h);
    let np = &stage.no_picture;
    let ex_buf = frame.storage_buffer(16);

    let g0_clear = stage.hist_g0(
        frame,
        &hist_u_bytes([4, 0, 0, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
        [np, np, np],
    );
    let g1_ex = stage.hist_g1(frame, &ex_buf, &stage.dummy_dst);
    frame.dispatch_groups(&stage.hist_clear, &[&g0_clear, &g1_ex], (1, 1, 1));

    let g0_accum = stage.hist_g0(
        frame,
        &hist_u_bytes([w, h, 2, 0], [0.0; 4], [0.0; 4], [0.0; 4]),
        [&encoded.view, np, np],
    );
    frame.dispatch_groups(
        &stage.hist_accum,
        &[&g0_accum, &g1_ex],
        (w.div_ceil(16), h.div_ceil(16), 1),
    );

    let done = frame.take(w, h);
    let g0_apply = stage.hist_g0(
        frame,
        &hist_u_bytes([w, h, 0, 0], [amount, range, luma, 0.0], [0.0; 4], [0.0; 4]),
        [&encoded.view, np, np],
    );
    let g1_done = stage.hist_g1(frame, &stage.dummy_rw, &done.view);
    let g2_ex_ro = stage.hist_g2(frame, &ex_buf);
    frame.dispatch_groups(
        &stage.spill_auto_apply,
        &[&g0_apply, &g1_done, &g2_ex_ro],
        (w.div_ceil(16), h.div_ceil(16), 1),
    );
    frame.release(encoded);
    let out = stage.pass(frame, &stage.decode_kept, &done, None, &U::default());
    frame.release(done);
    out
}

/// GPU-resident Detail-preserving Upscale (`distort.upscale`): optional pre-denoise, exact 4×4
/// Catmull-Rom bicubic resample into a tight padded crop, and optional detail unsharp enhancement.
fn upscale(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    up: &Upscale,
) -> Option<Picture> {
    let (w, h) = (picture.w, picture.h);
    let encoded = stage.pass(frame, &stage.encode_kept, &picture, None, &U::default());
    frame.release(picture);
    let src = blur_plane_repeat(frame, encoded, &up.noise_radii)?;
    let has_detail = up.detail > 0.0;
    let pad = if has_detail {
        let wanted: u32 = up.detail_radii.iter().copied().sum();
        if frame
            .gpu()
            .fits((w + 2 * wanted) as usize, (h + 2 * wanted) as usize)
        {
            wanted
        } else {
            0
        }
    } else {
        0
    };
    let (pw, ph) = (w + 2 * pad, h + 2 * pad);
    let upscaled = frame.take(pw, ph);
    let u_bicubic = U {
        a: [up.w_up, up.h_up, pad, u32::from(up.bilinear_alpha)],
        p0: [up.kx, up.ky, up.off_x, up.off_y],
        ..U::default()
    };
    frame.dispatch(
        &stage.upscale_bicubic,
        &stage.layout,
        &u_bicubic.bytes(),
        (&src.view, &upscaled.view, None),
        (pw.div_ceil(16), ph.div_ceil(16)),
    );
    frame.release(src);
    let done = if has_detail {
        let blur_in = frame.copy(&upscaled);
        let blurred = blur_plane_repeat(frame, blur_in, &up.detail_radii)?;
        let out = frame.take(w, h);
        let u_det = U {
            a: [pad, 0, 0, 0],
            p0: [up.detail * 1.5, 0.0, 0.0, 0.0],
            ..U::default()
        };
        frame.dispatch(
            &stage.upscale_detail,
            &stage.layout,
            &u_det.bytes(),
            (&upscaled.view, &out.view, Some(&blurred.view)),
            (w.div_ceil(16), h.div_ceil(16)),
        );
        frame.release(upscaled);
        frame.release(blurred);
        out
    } else {
        upscaled
    };
    let out = stage.pass(frame, &stage.decode_kept, &done, None, &U::default());
    frame.release(done);
    Some(out)
}

/// GPU-resident 360° VR Blur (`mode = 0`), VR Sharpen (`mode = 1`), and VR De-Noise (`mode = 2`).
fn vr_filter(
    stage: &Stage,
    frame: &mut Frame<'static>,
    picture: Picture,
    (mode, layout, show_noise): (u32, u32, bool),
    (sigma, param): (f32, f32),
) -> Option<Picture> {
    let (w, h) = (picture.w, picture.h);
    let orig = (mode != 0).then(|| frame.copy(&picture));
    let mut cur = picture;
    if sigma > 0.3 {
        // 3-pass latitude-compensated horizontal wrap-around box blur per view.
        let strip_h: u32 = 64;
        let u_h = U {
            a: [layout, strip_h, 0, 0],
            p0: [sigma, 0.0, 0.0, 0.0],
            ..U::default()
        };
        let u_h_bytes = u_h.bytes();
        for _ in 0..3 {
            let next = frame.take(w, h);
            frame.dispatch(
                &stage.vr_box_wrap_h,
                &stage.layout,
                &u_h_bytes,
                (&cur.view, &next.view, None),
                (w.div_ceil(strip_h), h.div_ceil(64)),
            );
            frame.release(cur);
            cur = next;
        }
        // Vertical per-view clamped Gaussian (3 box passes).
        let view_h = if layout == 1 && h >= 2 { h / 2 } else { h };
        let (_, ry) = gaussian_boxes(w as usize, view_h as usize, 0.0, sigma);
        if layout != 1 {
            cur = run_ops(
                frame,
                cur,
                &[FxOp::Gaussian {
                    rx: Vec::new(),
                    ry,
                    repeat: true,
                }],
            )?;
        } else {
            for r in ry.into_iter().filter(|&r| r > 0) {
                let strip_v = (r * 2).max(64).min(h.max(1)).max(1);
                let u_v = U {
                    a: [r, layout, strip_v, 0],
                    ..U::default()
                };
                let next = frame.take(w, h);
                frame.dispatch(
                    &stage.vr_box_clamp_v,
                    &stage.layout,
                    &u_v.bytes(),
                    (&cur.view, &next.view, None),
                    (w.div_ceil(64), h.div_ceil(strip_v)),
                );
                frame.release(cur);
                cur = next;
            }
        }
    }
    if let Some(orig) = orig {
        let out = stage.pass(
            frame,
            &stage.vr_finish,
            &orig,
            Some(&cur),
            &U {
                a: [mode, u32::from(show_noise), 0, 0],
                p0: [param, 0.0, 0.0, 0.0],
                ..U::default()
            },
        );
        frame.release(orig);
        frame.release(cur);
        Some(out)
    } else {
        Some(cur)
    }
}

/// The numbers of the kernels drawn in one pass, as each one's entry point in `kernels.wgsl` reads
/// them.
impl U {
    fn noise(amount: f32, grain: f32, colored: bool, clip: bool, hashes: [u64; 3]) -> Self {
        let words = |hash: u64| [hash as u32, (hash >> 32) as u32];
        let [z0, z1, z2] = hashes.map(words);
        U {
            a: [u32::from(colored), u32::from(clip), z0[0], z0[1]],
            b: [z1[0], z1[1], z2[0], z2[1]],
            p0: [amount, grain, 0.0, 0.0],
            ..U::default()
        }
    }

    fn color_key(key: [f32; 3], tolerance: f32, softness: f32) -> Self {
        U {
            p0: [key[0], key[1], key[2], tolerance],
            p1: [softness, 0.0, 0.0, 0.0],
            ..U::default()
        }
    }

    fn logo_cutout(
        background: [f32; 3],
        threshold: f32,
        softness: f32,
        unmultiply: bool,
        invert: bool,
    ) -> Self {
        U {
            a: [u32::from(unmultiply), u32::from(invert), 0, 0],
            p0: [background[0], background[1], background[2], 0.0],
            p1: [threshold, softness, 0.0, 0.0],
            ..U::default()
        }
    }

    fn radial_zoom(kind: u32, center: [f32; 2], zoom: f32, arc: f32, quality: f32) -> Self {
        U {
            a: [kind, 0, 0, 0],
            p0: [center[0], center[1], zoom, arc],
            p1: [quality, 0.0, 0.0, 0.0],
            ..U::default()
        }
    }

    fn grain(grain: &Grain) -> Self {
        U {
            a: [grain.mode, u32::from(grain.mono), 0, 0],
            b: [grain.seeds[0], grain.seeds[1], grain.seeds[2], 0],
            p0: [grain.gains[0], grain.gains[1], grain.gains[2], grain.aspect],
            p1: [grain.sizes[0], grain.sizes[1], grain.sizes[2], grain.frame],
            p2: [
                grain.tones[0],
                grain.tones[1],
                grain.tones[2],
                grain.midpoint,
            ],
            p3: [grain.saturation, 0.0, 0.0, 0.0],
            ..U::default()
        }
    }

    fn optics(
        center: [f32; 2],
        fit: f32,
        focal: f32,
        reach: f32,
        half: f32,
        reverse: bool,
    ) -> Self {
        U {
            a: [u32::from(reverse), 0, 0, 0],
            p0: [center[0], center[1], fit, focal],
            p1: [reach, half, 0.0, 0.0],
            ..U::default()
        }
    }

    fn sphere(turn: [[f32; 3]; 3], share: [f32; 2], layout: u32) -> Self {
        U {
            a: [layout, 0, 0, 0],
            p0: [turn[0][0], turn[0][1], turn[0][2], share[0]],
            p1: [turn[1][0], turn[1][1], turn[1][2], share[1]],
            p2: [turn[2][0], turn[2][1], turn[2][2], 0.0],
            ..U::default()
        }
    }

    fn plane_to_sphere(turn: [[f32; 3]; 3], half: f32, feather: f32, layout: u32) -> Self {
        U {
            a: [layout, 0, 0, 0],
            p0: [turn[0][0], turn[0][1], turn[0][2], half],
            p1: [turn[1][0], turn[1][1], turn[1][2], feather],
            p2: [turn[2][0], turn[2][1], turn[2][2], 0.0],
            ..U::default()
        }
    }

    fn cineon(way: u32, told: &kerf_kernel::Cineon<f32>) -> Self {
        U {
            a: [way, 0, 0, 0],
            p0: [told.black, told.white, told.black_inside, told.white_inside],
            p1: [told.gamma, told.rolloff, told.offset, 0.0],
            ..U::default()
        }
    }
}
