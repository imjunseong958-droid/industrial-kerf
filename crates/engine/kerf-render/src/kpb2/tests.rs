use super::*;
use kerf_generate_api::kpb2::{split, verify_cross_time_holdout, Container, FrameEncoder};
use kerf_generate_api::posterior::f16_from_f32;
use kerf_model::Rate;

/// A room around a box and a ball that moves, lit, seen by a camera that moves and then by
/// another: a cut at frame 3. `more` adds tracks.
fn scene(more: &str) -> Project {
    let text = format!(
        concat!(
            "kerf 1\nproject name=\"t\"\nsequence s1 rate=24 size=64x36 audio=48000\n",
            "  track V1 video\n    clip room gen=mesh@1 at=0f dur=6f role=shell\n",
            "      set kind=room width=4 length=4 height=2.5 z=1.0 color=#8899aa\n",
            "  track V2 video\n    clip crate gen=mesh@1 at=0f dur=6f\n",
            "      set kind=box width=0.4 length=0.4 height=0.4 z=0.4 x=-0.1 color=#cc7733 rotate_y=30\n",
            "  track V3 video\n    clip orb gen=mesh@1 at=0f dur=6f\n",
            "      set kind=ball width=0.3 length=0.3 height=0.3 y=0.1 color=#44aa66 x={{0f:0.15 5f:0.25}} z={{0f:0.2 5f:0.4}}\n",
            "  track V4 video\n    clip key gen=light@1 at=0f dur=6f\n",
            "      set kind=directional x=1 y=-1 z=0.5 intensity=1.5\n",
            "  track V5 video\n    clip cam1 gen=camera@1 at=0f dur=3f\n",
            "      set x={{0f:-0.05 2f:0.0}} pan={{0f:-4 2f:0}} fov=50\n",
            "    clip cam2 gen=camera@1 at=3f dur=3f\n",
            "      set x={{3f:0.02 5f:0.06}} pan={{3f:2 5f:6}} tilt=-4 fov=50\n",
            "{}"
        ),
        more
    );
    kerf_lang::parse_document(&text, Catalog::builtin())
        .unwrap_or_else(|errors| panic!("{errors:?}"))
        .project
}

fn options(holdout: Option<HoldoutOptions>) -> PackOptions {
    PackOptions {
        packets: PacketOptions {
            accel: Accel::Never,
            ..PacketOptions::default()
        },
        frames: Some(0..6),
        holdout,
    }
}

fn packed(project: &Project, options: &PackOptions) -> (Vec<u8>, PackReport) {
    let folder = tempfile::tempdir().expect("a folder");
    let out = folder.path().join("shot.kpb2");
    let report = pack(project, Catalog::builtin(), options, &out).expect("packs");
    (std::fs::read(&out).expect("the file"), report)
}

/// Frame `k`'s bytes of tensor `name` of `file`.
fn slice<'a>(file: &'a Container<'_>, name: &str, k: usize) -> &'a [u8] {
    let view = file.tensor(name).unwrap_or_else(|| panic!("no `{name}`"));
    let bytes = view.data.expect("bytes");
    let frame = bytes.len() / view.entry.shape[0] as usize;
    &bytes[k * frame..(k + 1) * frame]
}

fn words(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .collect()
}

fn halves(bytes: &[u8]) -> Vec<u16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|half| u16::from_le_bytes(*half))
        .collect()
}

fn is_nan_half(half: u16) -> bool {
    half & 0x7c00 == 0x7c00 && half & 0x03ff != 0
}

#[test]
fn a_packed_frame_holds_the_numbers_the_engine_computed() {
    let project = scene("");
    let (bytes, report) = packed(&project, &options(None));
    let file = Container::parse(&bytes, Kind::File).expect("a .kpb2 file");
    file.verify_hashes()
        .expect("every tensor is the bytes its hash names");
    let manifest: Kpb2Manifest = file.manifest_as().expect("a manifest");
    assert_eq!((manifest.frames, manifest.size), (6, [64, 36]));
    assert_eq!(report.tensors, PLAIN);
    for entry in &file.entries {
        let spec = tensor_spec(&entry.name).expect("a tensor of the catalog");
        assert_eq!(
            (entry.dtype, entry.shape),
            (spec.dtype, [6, 36, 64, spec.channels])
        );
    }
    use Continuity::{Continuous, Cut, Seek};
    let continuity: Vec<Continuity> = manifest
        .stream_c
        .iter()
        .map(|c| c.clock.continuity)
        .collect();
    assert_eq!(
        continuity,
        [Seek, Continuous, Continuous, Cut, Continuous, Continuous]
    );
    assert_eq!(manifest.stream_c[0].clock.shot_id, "cam1");
    assert_eq!(manifest.stream_c[5].clock.shot_id, "cam2");
    let entities = manifest.extra["kerf"]["entities"]
        .as_array()
        .expect("entities")
        .clone();
    let inst_of = |clip: &str| {
        entities
            .iter()
            .find(|entity| entity["clip"] == clip)
            .and_then(|entity| entity["inst_id"].as_u64())
            .unwrap_or_else(|| panic!("`{clip}` is an entity"))
    };
    let room = entities.iter().find(|entity| entity["clip"] == "room");
    assert_eq!(room.expect("the room")["role"], "shell");
    // What the engine computes, asked of it directly.
    let compositor = Compositor::new(
        &project,
        Catalog::builtin(),
        &ComposeOptions {
            accel: Accel::Never,
            ..ComposeOptions::default()
        },
    )
    .expect("composes");
    let half = |value: f32| f16_from_f32(value);
    let mut covered = 0;
    for k in 0..6 {
        let at = Rate::FPS_24.time_of(k as i64);
        let aovs = compositor.mesh_aovs(at, 1.0);
        let light = compositor.linear_frame(at, 1.0);
        let radiance: Vec<u16> = light.rgb.iter().map(|v| half(*v)).collect();
        assert_eq!(halves(slice(&file, "direct_radiance", k)), radiance);
        let depth = words(slice(&file, "depth", k));
        let world = words(slice(&file, "world_xyz", k));
        let rest = words(slice(&file, "canonical_xyz", k));
        let ids = words(slice(&file, "entity_id", k));
        let normals = halves(slice(&file, "normals_cam", k));
        let motion = halves(slice(&file, "motion_fwd", k));
        for y in 0..36 {
            for x in 0..64 {
                let (p, at) = (aovs.pixels.at(x, y), y * 64 + x);
                if p.triangle.is_none() {
                    assert_eq!(f32::from_bits(depth[at]), f32::INFINITY);
                    assert!(f32::from_bits(world[at * 3]).is_nan());
                    assert!(f32::from_bits(rest[at * 3]).is_nan());
                    assert_eq!(ids[at], 0);
                    continue;
                }
                covered += 1;
                assert_eq!(depth[at], p.depth.to_bits(), "depth at {x} {y} of {k}");
                assert_eq!(world[at * 3..at * 3 + 3], p.world.map(f32::to_bits));
                let place = p.canonical.expect("a shape has a rest pose");
                assert_eq!(rest[at * 3..at * 3 + 3], place.map(f32::to_bits));
                assert_eq!(normals[at * 3..at * 3 + 3], p.normal.map(half));
                match p.motion {
                    Some(moved) => assert_eq!(motion[at * 2..at * 2 + 2], moved.map(half)),
                    None => assert!(motion[at * 2..at * 2 + 2].iter().all(|v| is_nan_half(*v))),
                }
                let clip = &aovs.clips[p.entity.expect("a mesh's") as usize];
                assert_eq!(u64::from(ids[at]), inst_of(clip));
            }
        }
    }
    assert!(covered > 6 * 1000, "{covered}");
}

#[test]
fn a_session_is_sent_a_frame_as_the_file_holds_it() {
    let project = scene("");
    let (bytes, _) = packed(&project, &options(None));
    let file = Container::parse(&bytes, Kind::File).expect("a .kpb2 file");
    let manifest: Kpb2Manifest = file.manifest_as().expect("a manifest");
    let mut packets =
        Packets::new(&project, Catalog::builtin(), &options(None).packets).expect("packets");
    let mut encoder = FrameEncoder::new();
    assert_eq!(manifest.stream_c.len(), 6);
    for (k, stream_c) in manifest.stream_c.iter().enumerate() {
        let request = packets.request(k as i64);
        assert_eq!(&request.stream_c, stream_c, "frame {k}'s Stream C");
        let body = encoder.encode(&[request]).expect("a request frame");
        let sent = split(&body, Kind::Request).expect("a request frame");
        let names: Vec<&str> = sent[0]
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, PLAIN);
        for tensor in sent[0].tensors() {
            let held = file.tensor(&tensor.entry.name).expect("the file holds it");
            assert_eq!(tensor.entry.dtype, held.entry.dtype);
            assert_eq!(tensor.entry.shape[1..], held.entry.shape[1..]);
            assert_eq!(tensor.entry.shape[0], 1);
            assert_eq!(
                tensor.data.expect("bytes"),
                slice(&file, &tensor.entry.name, k),
                "frame {k}'s `{}`",
                tensor.entry.name
            );
        }
    }
}

#[test]
fn a_held_out_frame_observes_nothing_of_itself() {
    let holdout = HoldoutOptions {
        anchors: Anchors::Near(2),
        seed: 7,
        keep_ratio: 0.75,
        patch: 8,
    };
    let options = options(Some(holdout));
    let (bytes, report) = packed(&scene(""), &options);
    let file = Container::parse(&bytes, Kind::File).expect("a .kpb2 file");
    file.verify_hashes().expect("hashes");
    let held = verify_cross_time_holdout(&file).expect("it holds to its holdout");
    assert_eq!(held.targets, 6);
    assert!(held.observed > 2000, "{held:?}");
    assert_eq!(Some(held.observed), report.observed);
    // The same file again, to the byte: the hidden patches are the seed's.
    assert_eq!(packed(&scene(""), &options).0, bytes);
    // Frame 2 drawn otherwise, and no other: a picture over half of all of it, and a light on
    // it alone. Its observations are what they were, bit for bit; what it truly looks like is
    // not.
    let only_two = concat!(
        "  track V8 video\n    clip over gen=solid@1 at=2f dur=1f\n      set color=#ff00ff opacity=0.5\n",
        "  track V9 video\n    clip flash gen=light@1 at=2f dur=1f\n      set intensity=4 x=0.1 y=-0.2 z=0.1\n",
    );
    let (changed, _) = packed(&scene(only_two), &options);
    let changed = Container::parse(&changed, Kind::File).expect("a .kpb2 file");
    verify_cross_time_holdout(&changed).expect("it holds to its holdout");
    let observed = [
        "direct_radiance",
        "footage_rgb",
        "footage_alpha",
        "precision",
        "residual",
        "obs_count",
        "obs_source_frame",
        "exposure_mask",
    ];
    for name in observed {
        assert_eq!(slice(&changed, name, 2), slice(&file, name, 2), "`{name}`");
    }
    assert_ne!(
        slice(&changed, "target_rgb", 2),
        slice(&file, "target_rgb", 2)
    );
    // An anchor of frame 2 drawn otherwise does reach it.
    let one =
        "  track V8 video\n    clip over gen=solid@1 at=1f dur=1f\n      set color=#ff00ff opacity=0.5\n";
    let (anchor, _) = packed(&scene(one), &options);
    let anchor = Container::parse(&anchor, Kind::File).expect("a .kpb2 file");
    assert_ne!(
        slice(&anchor, "footage_rgb", 2),
        slice(&file, "footage_rgb", 2)
    );
}
