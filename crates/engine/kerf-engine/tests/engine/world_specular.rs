//! A world bake's specular picture, from the bake to the picture a compositor draws of it: what
//! is drawn from a view the bake never saw is what the bake's own forward model
//! (`evaluate_rank2_atlas`) says of that view, and nearer the truth than the albedo alone.

use std::f64::consts::TAU;

use kerf_compose::{Accel, ComposeOptions, Compositor, Frame};
use kerf_engine::analysis::world_atlas::{
    bake_multiframe_uv_atlas, evaluate_rank2_atlas, unproject_with_camera, world_to_gltf_centered,
    AtlasBakeConfig, AtlasBakeResult, AtlasMeshRef, FrameObservation, WorldCameraKey,
};
use kerf_lang::parse_document;
use kerf_model::{Catalog, Rate};

type Vector = [f64; 3];

fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn along(from: Vector, way: Vector, by: f64) -> Vector {
    [0, 1, 2].map(|axis| from[axis] + way[axis] * by)
}

fn unit(a: Vector) -> Vector {
    along([0.0; 3], a, 1.0 / dot(a, a).sqrt())
}

fn to_srgb(light: f64) -> u8 {
    let light = light.clamp(0.0, 1.0);
    let share = if light <= 0.003_130_8 {
        12.92 * light
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    };
    (share * 255.0).round() as u8
}

/// The frame's shape, and the glossy sheet the bake looks at: 1.4 frame heights across and 0.9
/// down about `MIDDLE`, its top tipped 20 degrees away, lit from where the camera at rest sees
/// the light thrown back a little to one side of its middle.
const ASPECT: f64 = 1.6;
const MIDDLE: Vector = [0.0, 0.0, 0.15];
const ACROSS: Vector = [1.0, 0.0, 0.0];
const SIZE: (f64, f64) = (1.4, 0.9);
const TOWARD_LIGHT: Vector = [0.10, -0.643, -0.766];
const SHINE: f64 = 40.0;

/// The way down the sheet, and the way it faces: toward the camera.
fn down_and_facing() -> (Vector, Vector) {
    let (sin, cos) = 20f64.to_radians().sin_cos();
    ([0.0, cos, -sin], [0.0, -sin, -cos])
}

/// Where the ray from `eye` along `way` meets the sheet's plane, as shares of the sheet across
/// and down (0 to 1 on the sheet itself), with the way from there back to the eye.
fn met(eye: Vector, way: Vector) -> Option<((f64, f64), Vector)> {
    let (down, facing) = down_and_facing();
    let toward = dot(way, facing);
    if toward.abs() < 1e-12 {
        return None;
    }
    let by = dot(along(MIDDLE, eye, -1.0), facing) / toward;
    if by <= 0.0 {
        return None;
    }
    let from_middle = along(along(eye, way, by), MIDDLE, -1.0);
    Some((
        (
            dot(from_middle, ACROSS) / SIZE.0 + 0.5,
            dot(from_middle, down) / SIZE.1 + 0.5,
        ),
        unit(along([0.0; 3], way, -1.0)),
    ))
}

/// Where a share of the sheet is on its pictures: clear of their edges, where a picture read
/// round its edge and one held at it are not the same.
fn place((across, down): (f64, f64)) -> (f64, f64) {
    (0.04 + 0.92 * across, 0.04 + 0.92 * down)
}

/// The light that truly leaves the sheet at a share of it toward an eye, and how much of the
/// lobe that is: a soft pattern that is the same from everywhere, and one lobe that is not.
fn truth((across, down): (f64, f64), toward_eye: Vector) -> ([f64; 3], f64) {
    let (_, facing) = down_and_facing();
    let wave = (TAU * across).sin() * (TAU * down).cos();
    let halfway = unit(along(toward_eye, unit(TOWARD_LIGHT), 1.0));
    let lobe = dot(facing, halfway).max(0.0).powf(SHINE);
    (
        [
            (0.10 + 0.04 * wave + 0.62 * lobe).min(1.0),
            (0.14 - 0.05 * wave + 0.60 * lobe).min(1.0),
            (0.20 + 0.06 * wave + 0.58 * lobe).min(1.0),
        ],
        lobe,
    )
}

/// The ray through the middle of the pixel `(x, y)` of a picture `width` by `height` that `key`
/// sees: where it starts, and its way.
fn ray(key: WorldCameraKey, (x, y): (u32, u32), (width, height): (u32, u32)) -> (Vector, Vector) {
    let camera = key.to_kerf_camera(ASPECT);
    let through = unproject_with_camera(
        &camera,
        (f64::from(x) + 0.5) / f64::from(width),
        (f64::from(y) + 0.5) / f64::from(height),
        1.0,
        ASPECT,
    );
    (camera.eye, along(through, camera.eye, -1.0))
}

/// A camera a little off the one at rest, turned so the sheet stays before it: `turn` degrees
/// round the sheet, and `up` and `near` frame heights above and nearer.
fn seeing(turn: f64, up: f64, near: f64) -> WorldCameraKey {
    let rest = WorldCameraKey::default().to_kerf_camera(ASPECT).eye;
    let far = MIDDLE[2] - rest[2];
    let (sin, cos) = turn.to_radians().sin_cos();
    WorldCameraKey {
        x: -far * sin / ASPECT,
        y: -up,
        z: far * (1.0 - cos) + near,
        pan: turn,
        tilt: -(up / far).atan().to_degrees(),
        ..WorldCameraKey::default()
    }
}

/// A PNG of `width` by `height` from its RGB bytes, written with no packing.
fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (!(crc & 1)).wrapping_add(1));
            }
        }
        !crc
    }
    let mut raw = Vec::new();
    for row in rgb.chunks_exact(width as usize * 3) {
        raw.push(0);
        raw.extend(row);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for byte in &raw {
        a = (a + u32::from(*byte)) % 65521;
        b = (b + a) % 65521;
    }
    let mut packed = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (index, block) in blocks.iter().enumerate() {
        packed.push(u8::from(index + 1 == blocks.len()));
        packed.extend((block.len() as u16).to_le_bytes());
        packed.extend((!(block.len() as u16)).to_le_bytes());
        packed.extend(*block);
    }
    packed.extend(((b << 16) | a).to_be_bytes());
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        file.extend((data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend(data);
        file.extend(&body);
        file.extend(crc(&body).to_be_bytes());
    };
    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &packed);
    chunk(b"IEND", &[]);
    file
}

/// The baked sheet as the `.glb` the Python SDK's `World.save()` writes of an object: its corners
/// about their middle in glTF's axes, one unlit two-sided material with the albedo laid over it
/// from a sampler that repeats, the specular picture as the file's second texture, and, with
/// `specular`, the material's `extras.specularImage` naming it with the bake's three numbers.
fn glb(
    corners: &[[f32; 3]],
    places: &[[f32; 2]],
    triangles: &[[u32; 3]],
    baked: &AtlasBakeResult,
    specular: bool,
) -> Vec<u8> {
    let (_, facing) = down_and_facing();
    let mut bytes = Vec::new();
    let mut views = Vec::new();
    let mut view = |part: Vec<u8>| {
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
        views.push(format!(
            "{{\"buffer\":0,\"byteOffset\":{},\"byteLength\":{}}}",
            bytes.len(),
            part.len()
        ));
        bytes.extend(part);
        views.len() - 1
    };
    let floats = |values: &mut dyn Iterator<Item = f32>| -> Vec<u8> {
        values.flat_map(f32::to_le_bytes).collect()
    };
    let points = view(floats(&mut corners.iter().flatten().copied()));
    // A way in Kerf's axes is the same way in glTF's with its `y` and `z` turned over.
    let normal = [facing[0] as f32, -facing[1] as f32, -facing[2] as f32];
    let normals = view(floats(&mut corners.iter().flat_map(|_| normal)));
    let laid = view(floats(&mut places.iter().flatten().copied()));
    let indices = view(
        triangles
            .iter()
            .flatten()
            .flat_map(|index| index.to_le_bytes())
            .collect(),
    );
    let albedo = view(png(baked.width, baked.height, &baked.rgb_u8));
    let shine = view(png(
        baked.width,
        baked.height,
        baked
            .specular_rgb_u8
            .as_deref()
            .expect("a specular picture"),
    ));
    let extras = if specular {
        let [x, y, z] = baked.specular_dir_world;
        format!(
            ",\"extras\":{{\"specularImage\":{{\"index\":1,\"gain\":{},\"exponent\":{},\"direction_world\":[{x},{y},{z}]}}}}",
            baked.specular_gain, baked.specular_exponent
        )
    } else {
        String::new()
    };
    let count = corners.len();
    let mut json = format!(
        concat!(
            "{{\"asset\":{{\"version\":\"2.0\"}},\"scene\":0,\"scenes\":[{{\"nodes\":[0]}}],\"nodes\":[{{\"mesh\":0}}],",
            "\"meshes\":[{{\"primitives\":[{{\"attributes\":{{\"POSITION\":0,\"NORMAL\":1,\"TEXCOORD_0\":2}},\"indices\":3,\"material\":0}}]}}],",
            "\"materials\":[{{\"pbrMetallicRoughness\":{{\"baseColorFactor\":[1,1,1,1],\"metallicFactor\":0,\"roughnessFactor\":1,",
            "\"baseColorTexture\":{{\"index\":0}}}},\"doubleSided\":true,\"extensions\":{{\"KHR_materials_unlit\":{{}}}}{extras}}}],",
            "\"textures\":[{{\"source\":0,\"sampler\":0}},{{\"source\":1,\"sampler\":0}}],",
            "\"samplers\":[{{\"magFilter\":9729,\"minFilter\":9987,\"wrapS\":10497,\"wrapT\":10497}}],",
            "\"images\":[{{\"bufferView\":{albedo},\"mimeType\":\"image/png\"}},{{\"bufferView\":{shine},\"mimeType\":\"image/png\"}}],",
            "\"extensionsUsed\":[\"KHR_materials_unlit\"],",
            "\"accessors\":[{{\"bufferView\":{points},\"componentType\":5126,\"count\":{count},\"type\":\"VEC3\"}},",
            "{{\"bufferView\":{normals},\"componentType\":5126,\"count\":{count},\"type\":\"VEC3\"}},",
            "{{\"bufferView\":{laid},\"componentType\":5126,\"count\":{count},\"type\":\"VEC2\"}},",
            "{{\"bufferView\":{indices},\"componentType\":5125,\"count\":{},\"type\":\"SCALAR\"}}],",
            "\"buffers\":[{{\"byteLength\":{}}}],\"bufferViews\":[{}]}}",
        ),
        triangles.len() * 3,
        bytes.len(),
        views.join(","),
        extras = extras,
        albedo = albedo,
        shine = shine,
        points = points,
        normals = normals,
        laid = laid,
        indices = indices,
        count = count,
    )
    .into_bytes();
    while !json.len().is_multiple_of(4) {
        json.push(b' ');
    }
    while !bytes.len().is_multiple_of(4) {
        bytes.push(0);
    }
    let mut file = Vec::new();
    file.extend(b"glTF");
    file.extend(2u32.to_le_bytes());
    file.extend((12 + 8 + json.len() as u32 + 8 + bytes.len() as u32).to_le_bytes());
    file.extend((json.len() as u32).to_le_bytes());
    file.extend(b"JSON");
    file.extend(&json);
    file.extend((bytes.len() as u32).to_le_bytes());
    file.extend(b"BIN\0");
    file.extend(&bytes);
    file
}

/// The file `name` of `folder` as a world places its object, seen by `key`, drawn by the CPU.
fn drawn(
    folder: &std::path::Path,
    name: &str,
    (middle, tall): (Vector, f64),
    key: WorldCameraKey,
    (width, height): (u32, u32),
) -> Frame {
    let text = format!(
        concat!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size={}x{} audio=48000\n",
            "  track V1 video\n    clip cam gen=camera@1 at=0f dur=24f\n",
            "      set x={} y={} z={} pan={} tilt={} roll={} fov={}\n",
            "  track V2 video\n    clip thing gen=mesh@1 at=0f dur=24f\n",
            "      set file=\"{}\" height={} x={} y={} z={} unlit=true\n",
        ),
        width,
        height,
        key.x,
        key.y,
        key.z,
        key.pan,
        key.tilt,
        key.roll,
        key.fov,
        name,
        tall,
        middle[0] / ASPECT,
        middle[1],
        middle[2],
    );
    let mut project = parse_document(&text, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project;
    project.resolve_paths(Catalog::builtin(), folder);
    Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel: Accel::Never,
            ..ComposeOptions::default()
        },
    )
    .expect("composes")
    .frame(Rate::FPS_24.time_of(0), 1.0)
}

#[test]
fn a_baked_specular_picture_is_drawn_as_its_bake_says_of_a_view_it_never_saw() {
    // The sheet as a mesh of 8 by 6, and seven views of it from a quarter turn round it.
    let (down, facing) = down_and_facing();
    let (mut corners, mut places, mut triangles) = (Vec::new(), Vec::new(), Vec::new());
    for row in 0..=6u32 {
        for column in 0..=8u32 {
            let share = (f64::from(column) / 8.0, f64::from(row) / 6.0);
            let across = along(MIDDLE, ACROSS, (share.0 - 0.5) * SIZE.0);
            corners.push(along(across, down, (share.1 - 0.5) * SIZE.1));
            let (u, v) = place(share);
            places.push([u as f32, v as f32]);
            if row < 6 && column < 8 {
                let first = row * 9 + column;
                triangles.push([first, first + 10, first + 1]);
                triangles.push([first, first + 9, first + 10]);
            }
        }
    }
    let normals = vec![facing; corners.len()];
    let mesh = AtlasMeshRef {
        positions: &corners,
        normals: Some(&normals),
        uvs: &places,
        triangles: &triangles,
    };
    let seen = (192u32, 120u32);
    let observations: Vec<FrameObservation> = [-18.0, -12.0, -6.0, 0.0, 6.0, 12.0, 18.0]
        .into_iter()
        .map(|turn| {
            let camera = seeing(turn, 0.0, 0.0);
            let mut rgb = Vec::with_capacity((seen.0 * seen.1 * 3) as usize);
            for y in 0..seen.1 {
                for x in 0..seen.0 {
                    let (eye, way) = ray(camera, (x, y), seen);
                    // The sheet's plane goes on past the sheet, so nothing else is at its edge.
                    let light = met(eye, way)
                        .map_or([0.0; 3], |(share, toward_eye)| truth(share, toward_eye).0);
                    rgb.extend(light.map(to_srgb));
                }
            }
            FrameObservation {
                width: seen.0,
                height: seen.1,
                rgb_u8: rgb,
                camera,
                object_pose: None,
                valid_mask: None,
                deformed_positions: None,
            }
        })
        .collect();
    let baked = bake_multiframe_uv_atlas(mesh, &observations, 128, 128, AtlasBakeConfig::default())
        .expect("a bake");
    assert!(
        baked.specular_rgb_u8.is_some() && baked.specular_gain > 0.0,
        "the bake found no specular picture"
    );

    // The object as a world saves it, with what the bake says of its specular picture and
    // without, placed as a world places it.
    let folder = tempfile::tempdir().expect("a folder");
    let placed = world_to_gltf_centered(&corners);
    for (name, specular) in [("shiny.glb", true), ("matte.glb", false)] {
        let file = glb(
            &placed.gltf_positions,
            &places,
            &triangles,
            &baked,
            specular,
        );
        std::fs::write(folder.path().join(name), file).expect("written");
    }
    let at = (placed.mid_world, placed.tall_world);

    // Two views the bake never saw: one between two it did, one off their line, above and
    // nearer. The picture is larger than the sheet's pictures are, so each is read at its
    // finest, as the bake's own model reads them.
    let size = (320u32, 200u32);
    for (what, key) in [
        ("between two views", seeing(9.0, 0.0, 0.0)),
        ("off their line", seeing(-10.0, 0.15, 0.12)),
    ] {
        let shiny = drawn(folder.path(), "shiny.glb", at, key, size);
        let matte = drawn(folder.path(), "matte.glb", at, key, size);
        let (mut most, mut sum, mut count) = (0u8, 0u64, 0u64);
        // Squared errors against the truth: drawn with the specular picture, drawn without,
        // and the bake's model; then the first two again where the lobe is.
        let mut errors = [0.0f64; 5];
        let mut in_lobe = 0u64;
        for y in 0..size.1 {
            for x in 0..size.0 {
                let (eye, way) = ray(key, (x, y), size);
                let Some((share, toward_eye)) = met(eye, way) else {
                    continue;
                };
                // Well inside the sheet, where every place a pixel is read at is on it.
                if !(0.04..=0.96).contains(&share.0) || !(0.04..=0.96).contains(&share.1) {
                    continue;
                }
                let (u, v) = place(share);
                let model = evaluate_rank2_atlas(&baked, u, v, facing, toward_eye);
                let (truly, lobe) = truth(share, toward_eye);
                let pixel = ((y * size.0 + x) * 4) as usize;
                assert_eq!(
                    shiny.rgba[pixel + 3],
                    255,
                    "{what}: {x},{y} is off the sheet"
                );
                count += 1;
                in_lobe += u64::from(lobe > 0.05);
                for channel in 0..3 {
                    let modelled = to_srgb(f64::from(model[channel]));
                    let (with, without) =
                        (shiny.rgba[pixel + channel], matte.rgba[pixel + channel]);
                    let apart = with.abs_diff(modelled);
                    most = most.max(apart);
                    sum += u64::from(apart);
                    let wanted = f64::from(to_srgb(truly[channel]));
                    let squared = |byte: u8| (f64::from(byte) - wanted).powi(2);
                    errors[0] += squared(with);
                    errors[1] += squared(without);
                    errors[2] += squared(modelled);
                    if lobe > 0.05 {
                        errors[3] += squared(with);
                        errors[4] += squared(without);
                    }
                }
            }
        }
        assert!(
            count > 20_000 && in_lobe > 2_000,
            "{what}: {count} pixels, {in_lobe} in the lobe"
        );
        let mean = sum as f64 / (count * 3) as f64;
        let psnr = |squared: f64, pixels: u64| {
            10.0 * (255.0 * 255.0 / (squared / (pixels * 3) as f64).max(1e-9)).log10()
        };
        let (with, without, model) = (
            psnr(errors[0], count),
            psnr(errors[1], count),
            psnr(errors[2], count),
        );
        let (lobe_with, lobe_without) = (psnr(errors[3], in_lobe), psnr(errors[4], in_lobe));
        println!(
            "baked specular, {what}: drawn against the bake's model mean {mean:.3} most {most}; against the truth {with:.2} dB with it, {without:.2} dB without, {model:.2} dB the model; in the lobe {lobe_with:.2} dB with, {lobe_without:.2} dB without"
        );
        // A pixel is the mean of four places and the model one, the albedo is read from bytes
        // and by the model from what the bytes were rounded from: a level or two, never more.
        assert!(
            mean <= 0.25 && most <= 2,
            "{what}: drawn is not what the bake's model says: mean {mean:.3}, most {most}"
        );
        assert!(
            with >= without + 6.0 && lobe_with >= lobe_without + 6.0,
            "{what}: {with:.2} dB with the specular picture, {without:.2} dB without; in the lobe {lobe_with:.2} and {lobe_without:.2}"
        );
    }
}
