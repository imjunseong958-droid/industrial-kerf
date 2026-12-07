//! The bridge's commands and events as JSON: what the editor was sent reads as events that
//! write the very same text, a command or event written reads back as itself, an event this
//! build does not know reads as one to ignore, and an edit's parameter value, whatever JSON it
//! was written as, writes back the text it was read from.

use kerf_bridge::event::{
    AgentState, AgentUpdate, CaptionsExport, Check, CheckSummary, ClipReading, CloudAccess,
    CloudAccount, CloudStatus, CollabSync, ConnectionStatus, ConversationSummary, ErrorCode,
    ErrorEvent, Export, ExportStatus, InspectedMade, InspectedSlot, Kept, ListedModel,
    LoudnessEvent, MeshHandle, MeterReading, PresetInspection, PresetLook, Preview, PreviewStatus,
    QueuedRender, RenderCodec, RenderExport, RenderQuality, RenderStatus, SlotClip, SlotFit,
    Snapshot, SyncCommit, SyncConflict, SyncReport, TakeRead, TimelineView, ToolState,
    TrackCameraEvent, TrackCameraStatus, ViewParamDef,
};
use kerf_bridge::{
    AgentSettings, Command, EditKey, EditOp, EditParam, Event, GeneratorSpec, MaskOutline, Mode,
    ShotOf, TrimSide,
};
use kerf_model::{Content, Interp, Param, Rgba, Time, Value};
use proptest::collection::{btree_map, vec};
use proptest::option;
use proptest::prelude::*;
use proptest::sample::select;
use serde_json::{json, Value as Json};
use std::collections::BTreeSet;

/// One event of each kind (and of each status the session gave) the editor was sent in a
/// recorded session, as it got them, with the recording machine's paths and names made
/// neutral. The last two are of a shot that session had none of: its `recipe` and a take
/// held to its guide (`take_read`), as the bridge wrote them when their payloads were JSON it passed on
/// unread, so that the types they now are write the same text. The four after those are
/// finished syncs (`collab_sync`, `done`) of two people sharing a project, written the same
/// way before their report was a type: one that brought a commit in, a new branch, a commit
/// with nothing to commit, and a first sync that committed and pushed with nothing to merge,
/// so no commit to go back to (`"previous": null`); the commits' ids are made up. The two
/// after those were written the same way: the person's models as `look` lists them (one with
/// what its file says under names of its own), and a signed-in Kerf account out of requests.
/// The one after those is what a preset file holds (`preset_inspect`), with a slot that a
/// made media reads and texts, written the same way before it was a type; its folder is made
/// neutral. The recorded `state`'s timeline carries the catalog's definitions as kerfd writes
/// them (`properties`, `maskProperties`, `generators`), which were JSON passed on unread too
/// and are `ViewParamDef`s now. The one before the last is a `state` with a proposal open, its
/// timeline and the proposal's (which the bridge makes itself) as the bridge wrote them while
/// those definitions were JSON. The last is the cage of a skinned mesh clip (`mesh_handles`),
/// as the bridge answered a session that asked for one.
const SAMPLES: &str = include_str!("wire_samples.jsonl");

fn canonical_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonical_json).collect())
        }
        serde_json::Value::Object(map) => {
            let sorted: std::collections::BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, canonical_json(v)))
                .collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        other => other,
    }
}

#[test]
fn what_the_editor_was_sent_reads_as_events_that_write_the_same_text() {
    for line in SAMPLES.lines() {
        let event: Event =
            serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_ne!(event, Event::Unknown, "{line}");
        let written = canonical_json(serde_json::to_value(&event).unwrap());
        assert_eq!(serde_json::to_string(&written).unwrap(), line);
    }
}

#[test]
fn an_event_this_build_does_not_know_reads_as_one_to_ignore() {
    for newer in [
        json!({"type": "from_a_newer_kerf"}),
        json!({"type": "from_a_newer_kerf", "status": "ready", "items": [1, 2]}),
    ] {
        assert_eq!(
            serde_json::from_value::<Event>(newer.clone()).unwrap(),
            Event::Unknown,
            "{newer}"
        );
    }
}

#[test]
fn a_snapshot_reads_past_what_an_older_kerfd_wrote_that_nothing_here_reads() {
    // `reviewRevision`: what a kerfd with review notes wrote, and a journal's receipt may still
    // carry. The snapshot reads as it does without it.
    let plain = json!({"type": "state", "snapshot": {"document": "kerf 1\n", "revision": 4}});
    let mut older = plain.clone();
    older["snapshot"]["reviewRevision"] = json!(7);
    let read: Event = serde_json::from_value(older).unwrap();
    assert_eq!(read, serde_json::from_value::<Event>(plain).unwrap());
    assert!(matches!(&read, Event::State { snapshot } if snapshot.revision == 4));
}

#[test]
fn a_camera_track_reads_as_older_bridges_wrote_it_and_says_its_clips_once() {
    // `cameraClip` beside `cameraClips`, their first again: as a bridge that made a clip for
    // each shot wrote it.
    let both = json!({"type": "track_camera", "status": "ready", "cameraClip": "cam1",
        "cameraClips": ["cam1", "cam2"]});
    assert_eq!(
        serde_json::from_value::<Event>(both).unwrap(),
        Event::TrackCamera(TrackCameraEvent {
            status: TrackCameraStatus::Ready,
            camera_clips: vec!["cam1".to_owned(), "cam2".to_owned()],
            ..TrackCameraEvent::default()
        })
    );
    // `cameraClip` alone, as a bridge that made one clip wrote it: read, it writes as its clips.
    let one = json!({"type": "track_camera", "status": "ready", "cameraClip": "cam1"});
    let read: Event = serde_json::from_value(one).unwrap();
    assert_eq!(
        serde_json::to_value(&read).unwrap(),
        json!({"type": "track_camera", "status": "ready", "cameraClips": ["cam1"]})
    );
}

#[test]
fn a_definition_this_build_cannot_read_is_left_out_and_the_timeline_still_reads() {
    let number =
        json!({"name": "x", "type": "number", "default": 0.0, "animatable": true, "doc": ""});
    // Choices with labels, as a newer kerfd might write them.
    let newer = json!({"name": "mode", "type": "enum", "default": "a", "animatable": false,
        "doc": "", "options": [{"value": "a", "label": "A"}]});
    let event = json!({"type": "state", "snapshot": {"timeline": {
        "tracks": [{"id": "V1", "type": "video"}],
        "properties": {"video": [number, newer]},
        "maskProperties": [newer, number],
        "generators": {"title": [newer], "solid": [number], "light": {"x": number}},
    }}});
    let Event::State { snapshot } = serde_json::from_value(event).unwrap() else {
        panic!("not a state");
    };
    let timeline = snapshot.timeline;
    let names = |defs: &[ViewParamDef]| defs.iter().map(|def| def.name.clone()).collect::<Vec<_>>();
    assert_eq!(timeline.tracks.len(), 1);
    assert_eq!(names(&timeline.properties["video"]), ["x"]);
    assert_eq!(names(&timeline.mask_properties), ["x"]);
    assert_eq!(names(&timeline.generators["solid"]), ["x"]);
    assert!(timeline.generators["title"].is_empty());
    assert!(timeline.generators["light"].is_empty());
}

proptest! {
    #[test]
    fn an_event_written_reads_back_as_itself_and_writes_the_same_json(event in event()) {
        let written = serde_json::to_string(&event).unwrap();
        let read: Event = serde_json::from_str(&written).unwrap();
        prop_assert_eq!(&read, &event);
        prop_assert_eq!(serde_json::to_string(&read).unwrap(), written);
    }

    #[test]
    fn a_command_written_reads_back_as_itself_and_writes_the_same_json(command in command()) {
        let written = serde_json::to_string(&command).unwrap();
        let read: Command = serde_json::from_str(&written).unwrap();
        let value: serde_json::Value = serde_json::from_str(&written).unwrap();
        prop_assert_eq!(value["type"].as_str(), Some(command.kind()));
        prop_assert_eq!(&read, &command);
        prop_assert_eq!(serde_json::to_string(&read).unwrap(), written);
    }

    /// The editor asks for a chat's mode by the name the person's own file gives it: each of
    /// the three is written as that name and read back as itself, a turn that names none
    /// leaves it to the file, and a name that is none of them asks, never lets more through.
    #[test]
    fn a_chat_turn_names_its_mode_as_the_file_does_and_any_other_name_asks(name in "[a-z-]{0,14}") {
        let read = |turn: Json| match serde_json::from_value(turn) {
            Ok(Command::Agent { permissions, .. }) => permissions,
            other => panic!("not a chat turn: {other:?}"),
        };
        let turn =
            |permissions: Json| read(json!({"type": "agent", "text": "cut it", "permissions": permissions}));
        for mode in [Mode::Ask, Mode::AcceptEdits, Mode::Auto] {
            prop_assert_eq!(turn(json!(mode.name())), Some(mode));
            let written = serde_json::to_value(Command::Agent {
                text: "cut it".into(),
                focus: None,
                conversation: None,
                at: None,
                permissions: Some(mode),
                settings: AgentSettings::default(),
            })
            .unwrap();
            prop_assert_eq!(&written["permissions"], &json!(mode.name()));
        }
        prop_assert_eq!(turn(Json::Null), None);
        prop_assert_eq!(read(json!({"type": "agent", "text": "cut it"})), None);
        prop_assume!(!["ask", "accept-edits", "auto"].contains(&name.as_str()));
        prop_assert_eq!(turn(json!(name)), Some(Mode::Ask));
    }

    /// `track_camera` names its fields as the other commands name theirs (`maxFrames`,
    /// `excludeBox`), and one that says `max_frames`, as it was written before, reads as the
    /// same command.
    #[test]
    fn a_camera_track_reads_under_its_older_name_and_writes_the_one(command in track_camera()) {
        let written = serde_json::to_value(&command).unwrap();
        let Command::TrackCamera { max_frames, exclude_bbox, .. } = &command else {
            unreachable!("not a camera track");
        };
        prop_assert_eq!(written.get("maxFrames").is_some(), max_frames.is_some());
        prop_assert_eq!(written.get("excludeBox").is_some(), exclude_bbox.is_some());
        let names = written.as_object().unwrap().keys();
        prop_assert!(names.clone().all(|name| !name.contains('_')), "{:?}", names);
        let mut older = written.clone();
        if let Some(frames) = older.as_object_mut().unwrap().remove("maxFrames") {
            older["max_frames"] = frames;
        }
        prop_assert_eq!(&serde_json::from_value::<Command>(older).unwrap(), &command);
        prop_assert_eq!(&serde_json::from_value::<Command>(written).unwrap(), &command);
    }

    /// kerfd journals a typed edit by its text and checks a retried request against it, so a
    /// parameter's value reads into an `EditParam` that writes the very text it came as: one
    /// value, `null`, keys as they write themselves, keys written as kerfd has also always read
    /// them (`at` as `24.0`, no `interp`, fields beside), and what kerfd refuses.
    #[test]
    fn a_parameter_value_reads_as_a_type_that_writes_the_text_it_came_as(json in param_json()) {
        let written = serde_json::to_string(&json).unwrap();
        let read: EditParam = serde_json::from_str(&written).unwrap();
        prop_assert_eq!(serde_json::to_string(&read).unwrap(), written);
    }

    /// The editor draws and inspects a keyed parameter at the playhead from the timeline view
    /// alone, so what it reads there is what kerfd's model renders: on each key, and between.
    #[test]
    fn a_keyed_parameter_reads_at_any_moment_as_the_model_works_it_out(
        opacity in vec((1i64..20, 0u8..=100, interp()), 1..6),
        fill in vec((1i64..20, any::<[u8; 3]>(), interp()), 1..6),
        between in vec(-0.5f64..8.0, 0..12),
    ) {
        let spaced = |keys: Vec<(i64, String)>| {
            let mut frame = 0;
            keys.into_iter()
                .map(|(gap, key)| {
                    let at = format!("{frame}f:{key}");
                    frame += gap;
                    at
                })
                .collect::<Vec<_>>()
        };
        let opacity = spaced(
            opacity
                .into_iter()
                .map(|(gap, level, interp)| (gap, format!("{}:{interp}", f64::from(level) / 100.0)))
                .collect(),
        );
        let fill = spaced(
            fill.into_iter()
                .map(|(gap, [r, g, b], interp)| (gap, format!("#{r:02x}{g:02x}{b:02x}:{interp}")))
                .collect(),
        );
        let document = format!(
            "kerf 1\nproject name=\"Keys\"\nsequence s1 rate=30 size=64x36\n  track V1 video\n    \
             clip g1 gen=shape@1 at=0f dur=240f\n      set opacity={{{}}} fill={{{}}}\n",
            opacity.join(" "),
            fill.join(" "),
        );
        let project = kerf_runtime::parse_document(&document).expect("a document");
        let model = project.clip("g1").expect("its clip");
        let Content::Generator { params, .. } = &model.content else {
            panic!("not a generator");
        };
        let view = kerf_runtime::proposal_timeline_view(&document, "").expect("its view");
        let shown = &view.tracks[0].clips[0];
        for (name, param) in [("opacity", &model.props["opacity"]), ("fill", &params["fill"])] {
            let Param::Animated(keys) = param else {
                panic!("{name} is not keyed");
            };
            let times = keys
                .iter()
                .map(|key| key.at)
                .chain(between.iter().filter_map(|seconds| Time::from_seconds(*seconds)));
            for at in times {
                let read = shown.props[name].value_at(at.seconds());
                match param.value_at(at) {
                    Value::Number(number) => {
                        let read = read.as_f64().expect("a number");
                        prop_assert!((read - number).abs() < 1e-9, "{name} at {at:?}: {read} for {number}");
                    }
                    Value::Color(color) => {
                        let read = read.as_str().and_then(Rgba::parse).expect("a color");
                        let apart = [read.r.abs_diff(color.r), read.g.abs_diff(color.g),
                            read.b.abs_diff(color.b), read.a.abs_diff(color.a)];
                        // A channel halfway between two may round either way.
                        prop_assert!(apart.iter().all(|apart| *apart <= 1), "{name} at {at:?}: {read} for {color}");
                    }
                    other => panic!("{name} came to {other:?}"),
                }
            }
        }
    }
}

/// How a keyframe eases to the next, as a document writes it: by name, or a curve's handles.
fn interp() -> impl Strategy<Value = String> {
    prop_oneof![
        select(vec!["linear", "hold", "ease-in", "ease-out", "ease"]).prop_map(str::to_owned),
        (0u8..=100, -100i16..=200, 0u8..=100, -100i16..=200).prop_map(|(x1, y1, x2, y2)| {
            let unit = |value: f64| value / 100.0;
            format!(
                "{},{},{},{}",
                unit(f64::from(x1)),
                unit(f64::from(y1)),
                unit(f64::from(x2)),
                unit(f64::from(y2))
            )
        }),
    ]
}

/// Seconds, levels and progress: whole ones, which stay floats, and any other finite one.
fn number() -> impl Strategy<Value = f64> {
    prop_oneof![
        (-100_000_i32..100_000).prop_map(f64::from),
        proptest::num::f64::NORMAL | proptest::num::f64::ZERO,
    ]
}

fn text() -> impl Strategy<Value = String> {
    any::<String>()
}

fn some_text() -> impl Strategy<Value = Option<String>> {
    option::of(text())
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        (number(), number(), any::<u64>()).prop_map(|(position, duration, dropped)| {
            Event::Clock {
                position,
                duration,
                dropped,
            }
        }),
        any::<bool>().prop_map(|playing| Event::Playback { playing }),
        text().prop_map(|text| Event::Caption { text }),
        Just(Event::ViewerReset),
        meter(),
        error(),
        (
            select(vec![
                ConnectionStatus::Connecting,
                ConnectionStatus::Ready,
                ConnectionStatus::Disconnected,
            ]),
            some_text(),
        )
            .prop_map(|(status, message)| Event::Connection { status, message }),
        preview(),
        export(),
        check(),
        vec(conversation(), 0..4).prop_map(|items| Event::Conversations { items }),
        agent(),
        loudness(),
        vec(queued_render(), 0..4).prop_map(|jobs| Event::RenderQueue { jobs }),
        (text(), any::<u32>(), text()).prop_map(|(media, take, line)| Event::MediaMaking {
            media,
            take,
            line,
        }),
        collab_sync(),
        take_read(),
        preset_inspect(),
        state(),
        cloud(),
        models(),
        mesh_handles(),
    ]
}

/// A mesh clip's cage: the question given back, a revision said or not, and any joints.
fn mesh_handles() -> impl Strategy<Value = Event> {
    let handle = (
        any::<usize>(),
        text(),
        [number(), number(), number()],
        [
            [number(), number(), number()],
            [number(), number(), number()],
            [number(), number(), number()],
        ],
    )
        .prop_map(|(index, name, world, axes)| MeshHandle {
            index,
            name,
            world,
            axes,
        });
    (
        text(),
        number(),
        option::of(any::<u64>()),
        vec(handle, 0..4),
    )
        .prop_map(|(clip, at, revision, handles)| Event::MeshHandles {
            clip,
            at,
            revision,
            handles,
        })
}

/// A parameter's definition: a type this build may not know, a default of each kind a
/// parameter value is, and each limit, the unit, the choices and the extensions there or
/// left out (a list of none being there).
fn param_def() -> impl Strategy<Value = ViewParamDef> {
    let default = prop_oneof![
        number().prop_map(serde_json::Value::from),
        any::<bool>().prop_map(serde_json::Value::from),
        text().prop_map(serde_json::Value::from),
    ];
    let names = || option::of(vec(text(), 0..3));
    (
        (text(), text(), default, any::<bool>(), text()),
        (
            option::of(number()),
            option::of(number()),
            some_text(),
            names(),
            names(),
        ),
    )
        .prop_map(
            |((name, kind, default, animatable, doc), (min, max, unit, options, extensions))| {
                ViewParamDef {
                    name,
                    kind,
                    default,
                    animatable,
                    doc,
                    min,
                    max,
                    unit,
                    options,
                    extensions,
                }
            },
        )
}

/// A clip of a preset's pattern that plays a slot.
fn slot_clip() -> impl Strategy<Value = SlotClip> {
    (text(), some_text(), text(), text(), text()).prop_map(|(id, name, sequence, track, at)| {
        SlotClip {
            id,
            name,
            sequence,
            track,
            at,
        }
    })
}

/// What a preset file holds, as kerf-mcp's `look` says it: its slots with the clips that
/// play them, the media it makes, its texts and its looks.
fn preset_inspect() -> impl Strategy<Value = Event> {
    let fit = (text(), any::<i64>()).prop_map(|(media, latest_frame)| SlotFit {
        media,
        latest_frame,
    });
    let slot = (
        (text(), any::<bool>(), any::<bool>(), text(), number()),
        (vec(slot_clip(), 0..3), vec(text(), 0..3), vec(fit, 0..3)),
    )
        .prop_map(
            |((id, video, audio, minimum_duration, seconds), (clips, read_by, fits))| {
                InspectedSlot {
                    id,
                    video,
                    audio,
                    minimum_duration,
                    seconds,
                    clips,
                    read_by,
                    fits,
                }
            },
        );
    let made = (
        text(),
        text(),
        some_text(),
        vec(text(), 0..3),
        vec(slot_clip(), 0..3),
    )
        .prop_map(|(id, path, of, steps, clips)| InspectedMade {
            id,
            path,
            of,
            steps,
            clips,
        });
    let look = (text(), any::<u32>(), text()).prop_map(|(id, version, name)| PresetLook {
        id,
        version,
        name,
    });
    (
        text(),
        (text(), text(), text(), text()),
        (vec(slot, 0..3), vec(made, 0..3)),
        (btree_map(text(), text(), 0..3), vec(look, 0..3)),
    )
        .prop_map(
            |(path, (preset, name, document, sequence), (slots, made), (text_slots, looks))| {
                Event::PresetInspect {
                    path,
                    preset: PresetInspection {
                        preset,
                        name,
                        document,
                        sequence,
                        slots,
                        made,
                        text_slots,
                        looks,
                    },
                }
            },
        )
}

/// A snapshot whose timeline carries the catalog's definitions: the clip properties and the
/// generators' parameters by name, and the mask properties.
fn state() -> impl Strategy<Value = Event> {
    let defs = || vec(param_def(), 0..3);
    (
        btree_map(text(), defs(), 0..3),
        defs(),
        btree_map(text(), defs(), 0..3),
    )
        .prop_map(|(properties, mask_properties, generators)| Event::State {
            snapshot: Box::new(Snapshot {
                timeline: TimelineView {
                    properties,
                    mask_properties,
                    generators,
                    ..TimelineView::default()
                },
                ..Snapshot::default()
            }),
        })
}

/// Where the Kerf Cloud account stands, with an account and a message or without.
fn cloud() -> impl Strategy<Value = Event> {
    let account = (text(), text(), any::<bool>(), option::of(any::<u64>())).prop_map(
        |(email, plan, ai, credits)| CloudAccount {
            email,
            plan,
            ai,
            credits,
        },
    );
    (
        select(vec![
            CloudAccess::Ready,
            CloudAccess::Unavailable,
            CloudAccess::SignedOut,
            CloudAccess::Unreachable,
            CloudAccess::NotIncluded,
            CloudAccess::OutOfCredits,
        ]),
        option::of(account),
        some_text(),
    )
        .prop_map(|(access, account, message)| {
            Event::Cloud(CloudStatus {
                access,
                account,
                message,
            })
        })
}

/// Values under names of `names`, as what a model takes says them.
fn said(
    names: Vec<&'static str>,
) -> impl Strategy<Value = serde_json::Map<String, serde_json::Value>> {
    btree_map(
        select(names),
        text().prop_map(serde_json::Value::from),
        0..3,
    )
    .prop_map(|said| {
        said.into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    })
}

/// The person's models as `look` lists them, with what their file says of each under names
/// of its own (none of them one the listing names itself).
fn models() -> impl Strategy<Value = Event> {
    let model = (
        (text(), some_text(), some_text()),
        (option::of(number()), option::of(number())),
        (option::of(vec(text(), 0..3)), said(vec!["steps", "cfg"])),
        (said(vec!["style", "seed", "license"]), some_text()),
    )
        .prop_map(
            |((name, about, size), (rate, seconds), (reads, more), (other, guide))| ListedModel {
                name,
                about,
                size,
                rate,
                seconds,
                reads,
                more,
                other,
                guide,
            },
        );
    (text(), any::<bool>(), vec(model, 0..3), some_text()).prop_map(
        |(file, exists, models, error)| Event::Models {
            file,
            exists,
            models,
            error,
        },
    )
}

/// One subject of a take's reading: followed, with where and on how many frames, or not,
/// with why.
fn clip_reading() -> impl Strategy<Value = ClipReading> {
    prop_oneof![
        (
            text(),
            number(),
            number(),
            number(),
            any::<usize>(),
            any::<usize>()
        )
            .prop_map(|(clip, overlap, off, size, frames, shown)| ClipReading {
                clip,
                overlap,
                off: Some(off),
                size: Some(size),
                frames: Some(frames),
                shown: Some(shown),
                note: None,
            }),
        (text(), text()).prop_map(|(clip, note)| ClipReading {
            clip,
            note: Some(note),
            ..ClipReading::default()
        }),
    ]
}

fn take_read() -> impl Strategy<Value = Event> {
    (
        any::<u32>(),
        text(),
        any::<bool>(),
        number(),
        vec(clip_reading(), 0..3),
        text(),
        any::<u64>(),
    )
        .prop_map(|(take, path, chosen, overlap, clips, media, revision)| {
            Event::TakeRead(TakeRead {
                take,
                path,
                chosen,
                overlap,
                clips,
                media,
                revision,
            })
        })
}

fn meter() -> impl Strategy<Value = Event> {
    (
        option::of([number(), number()]),
        option::of([number(), number()]),
        option::of(number()),
        option::of(number()),
        option::of(number()),
    )
        .prop_map(|(peak, rms, momentary, short_term, at)| {
            Event::Meter(MeterReading {
                peak,
                rms,
                momentary,
                short_term,
                at,
            })
        })
}

/// A refusal's code: one of the names this build has, or any other (a newer kerfd's).
fn code() -> impl Strategy<Value = ErrorCode> {
    prop_oneof![
        select(vec![
            "REVISION_CONFLICT",
            "CANCELLED",
            "INVALID_RENDER_OUTPUT"
        ])
        .prop_map(ErrorCode::from_name),
        text().prop_map(|name| ErrorCode::from_name(&name)),
    ]
}

fn error() -> impl Strategy<Value = Event> {
    (
        text(),
        option::of(code()),
        some_text(),
        some_text(),
        some_text(),
        some_text(),
        option::of(select(vec![ShotOf::Moves, ShotOf::Matte])),
        some_text(),
        some_text(),
    )
        .prop_map(
            |(message, code, command, job_id, media, clip, of, format, why)| {
                Event::Error(ErrorEvent {
                    message,
                    why,
                    code,
                    command: command.map(|name| kerf_bridge::CommandName::from_name(&name)),
                    job_id,
                    media,
                    clip,
                    of,
                    format,
                })
            },
        )
}

fn preview() -> impl Strategy<Value = Event> {
    (
        select(vec![
            PreviewStatus::Ready,
            PreviewStatus::Live,
            PreviewStatus::Required,
            PreviewStatus::Unavailable,
            PreviewStatus::Running,
            PreviewStatus::Completed,
            PreviewStatus::Failed,
            PreviewStatus::Stopped,
            PreviewStatus::Exited,
        ]),
        some_text(),
        some_text(),
        option::of(number()),
        some_text(),
    )
        .prop_map(|(status, proposal_id, path, progress, message)| {
            Event::Preview(Preview {
                status,
                proposal_id,
                path,
                progress,
                message,
            })
        })
}

fn export_status() -> impl Strategy<Value = ExportStatus> {
    select(vec![
        ExportStatus::Queued,
        ExportStatus::Running,
        ExportStatus::Completed,
        ExportStatus::Failed,
        ExportStatus::Cancelled,
    ])
}

/// What a render is made for: as kerfd names it, or any other name (a newer kerfd's), or
/// none.
fn quality() -> impl Strategy<Value = Option<RenderQuality>> {
    option::of(prop_oneof![
        select(vec!["preview", "full", "review", "master"]).prop_map(RenderQuality::from_name),
        text().prop_map(|name| RenderQuality::from_name(&name)),
    ])
}

/// A render's codec: as kerfd names it, or any other name, or none.
fn codec() -> impl Strategy<Value = Option<RenderCodec>> {
    option::of(prop_oneof![
        select(vec!["h264", "hevc", "hevc_hdr", "prores_hq"]).prop_map(RenderCodec::from_name),
        text().prop_map(|name| RenderCodec::from_name(&name)),
    ])
}

fn export() -> impl Strategy<Value = Event> {
    let render = (
        export_status(),
        text(),
        text(),
        some_text(),
        number(),
        quality(),
        codec(),
        some_text(),
        some_text(),
    )
        .prop_map(
            |(status, job_id, name, path, progress, quality, codec, sequence, message)| {
                Export::Render(RenderExport {
                    status,
                    job_id,
                    name,
                    path,
                    progress,
                    quality,
                    codec,
                    sequence,
                    message,
                })
            },
        );
    let captions = (
        export_status(),
        text(),
        text(),
        some_text(),
        option::of(number()),
        some_text(),
    )
        .prop_map(|(status, kind, format, path, progress, message)| {
            Export::Captions(CaptionsExport {
                status,
                kind,
                format,
                path,
                progress,
                message,
            })
        });
    prop_oneof![render, captions].prop_map(Event::Export)
}

fn check() -> impl Strategy<Value = Event> {
    prop_oneof![
        (number(), some_text())
            .prop_map(|(progress, sequence)| Check::Running { progress, sequence }),
        (any::<bool>(), some_text()).prop_map(|(valid, sequence)| Check::Done {
            valid,
            findings: Vec::new(),
            summary: CheckSummary::default(),
            sequence,
        }),
        (text(), some_text()).prop_map(|(message, sequence)| Check::Failed { message, sequence }),
    ]
    .prop_map(Event::Check)
}

fn conversation() -> impl Strategy<Value = ConversationSummary> {
    (
        text(),
        text(),
        text(),
        text(),
        any::<bool>(),
        any::<usize>(),
    )
        .prop_map(
            |(id, title, created, updated, archived, count)| ConversationSummary {
                id,
                title,
                created,
                updated,
                archived,
                count,
            },
        )
}

fn agent() -> impl Strategy<Value = Event> {
    let tool_state = select(vec![ToolState::Running, ToolState::Done, ToolState::Failed]);
    let update = prop_oneof![
        text().prop_map(|text| AgentUpdate::Delta { text }),
        text().prop_map(|text| AgentUpdate::Thinking { text }),
        (text(), option::of(number())).prop_map(|(text, at)| AgentUpdate::Steered { text, at }),
        text().prop_map(|text| AgentUpdate::Status { text }),
        (text(), tool_state, text(), option::of(any::<bool>())).prop_map(
            |(id, state, text, rendered)| AgentUpdate::Tool {
                id,
                state,
                text,
                rendered,
            }
        ),
        text().prop_map(|text| AgentUpdate::Done { text }),
    ];
    let state = select(vec![
        AgentState::Running,
        AgentState::AwaitingReview,
        AgentState::Aborted,
        AgentState::Completed,
        AgentState::Failed,
    ]);
    prop_oneof![
        update.prop_map(Event::Agent),
        (state, some_text()).prop_map(|(state, message)| Event::AgentState { state, message }),
        any::<bool>().prop_map(|busy| Event::AgentBusy { busy }),
    ]
}

fn loudness() -> impl Strategy<Value = Event> {
    prop_oneof![
        (number(), any::<u64>(), some_text()).prop_map(|(progress, revision, sequence)| {
            LoudnessEvent::Running {
                progress,
                revision,
                sequence,
            }
        }),
        (text(), option::of(any::<u64>()), some_text()).prop_map(
            |(message, revision, sequence)| LoudnessEvent::Failed {
                message,
                revision,
                sequence,
            }
        ),
    ]
    .prop_map(Event::Loudness)
}

/// Where a render job stands: as kerfd names it, or any other name (a newer kerfd's).
fn render_status() -> impl Strategy<Value = RenderStatus> {
    prop_oneof![
        select(vec![
            "queued",
            "running",
            "completed",
            "failed",
            "cancelled"
        ])
        .prop_map(RenderStatus::from_name),
        text().prop_map(|name| RenderStatus::from_name(&name)),
    ]
}

fn queued_render() -> impl Strategy<Value = QueuedRender> {
    (
        text(),
        text(),
        quality(),
        codec(),
        some_text(),
        render_status(),
        number(),
        some_text(),
        some_text(),
    )
        .prop_map(
            |(job_id, name, quality, codec, sequence, status, progress, output_path, error)| {
                QueuedRender {
                    job_id,
                    name,
                    quality,
                    codec,
                    sequence,
                    status,
                    progress,
                    output_path,
                    error,
                }
            },
        )
}

fn collab_sync() -> impl Strategy<Value = Event> {
    prop_oneof![
        select(vec![
            CollabSync::Committing,
            CollabSync::Fetching,
            CollabSync::Merging,
            CollabSync::Pushing,
            CollabSync::Downloading,
        ]),
        text().prop_map(|message| CollabSync::Failed { message }),
        sync_report().prop_map(|report| CollabSync::Done { report }),
    ]
    .prop_map(Event::CollabSync)
}

fn sync_report() -> impl Strategy<Value = SyncReport> {
    let commits = vec(
        (text(), text(), text()).prop_map(|(commit, author, subject)| SyncCommit {
            commit,
            author,
            subject,
        }),
        0..3,
    );
    let conflicts = vec(
        (text(), text(), select(vec![Kept::Ours, Kept::Theirs]))
            .prop_map(|(path, what, kept)| SyncConflict { path, what, kept }),
        0..3,
    );
    // What the command adds under names of its own, each said or not, and when said a
    // text or `null`: kerfd's `projectChanged` and `previous`, and the `remote` a publish
    // pushed to.
    let said = || option::of(option::of(text()));
    let rest =
        (option::of(any::<bool>()), said(), said()).prop_map(|(changed, previous, remote)| {
            let mut rest = serde_json::Map::new();
            if let Some(changed) = changed {
                rest.insert("projectChanged".to_owned(), json!(changed));
            }
            if let Some(previous) = previous {
                rest.insert("previous".to_owned(), json!(previous));
            }
            if let Some(remote) = remote {
                rest.insert("remote".to_owned(), json!(remote));
            }
            rest
        });
    (
        (option::of(text()), commits, any::<bool>(), any::<bool>()),
        (conflicts, vec((text(), text()), 0..3), vec(text(), 0..3)),
        (option::of(text()), rest),
    )
        .prop_map(
            |(
                (committed, incoming, fast_forward, pushed),
                (conflicts, renamed, summary),
                (branch, rest),
            )| SyncReport {
                committed,
                incoming,
                fast_forward,
                pushed,
                conflicts,
                renamed,
                summary,
                branch,
                rest,
            },
        )
}

fn command() -> impl Strategy<Value = Command> {
    prop_oneof![
        (number(), any::<bool>()).prop_map(|(position, scrub)| Command::Seek { position, scrub }),
        Just(Command::Play),
        Just(Command::Pause),
        (proptest::num::f32::NORMAL | proptest::num::f32::ZERO)
            .prop_map(|value| Command::Volume { value }),
        vec(text(), 0..4).prop_map(|tracks| Command::Solo { tracks }),
        (vec(edit_op(), 0..4), any::<u64>())
            .prop_map(|(ops, revision)| Command::Edit { ops, revision }),
        any::<u64>().prop_map(|revision| Command::Undo { revision }),
        any::<u64>().prop_map(|revision| Command::Redo { revision }),
        (text(), any::<u64>()).prop_map(|(proposal_id, revision)| Command::Accept {
            proposal_id,
            revision,
        }),
        (text(), any::<u64>()).prop_map(|(proposal_id, revision)| Command::Reject {
            proposal_id,
            revision,
        }),
        (text(), number(), option::of(any::<u64>()))
            .prop_map(|(clip, at, revision)| { Command::MeshHandles { clip, at, revision } }),
    ]
}

/// A camera track, each of its fields said or not.
fn track_camera() -> impl Strategy<Value = Command> {
    (
        option::of(number()),
        option::of(number()),
        option::of(any::<usize>()),
        option::of(number()),
        option::of([number(), number(), number(), number()]),
        any::<u64>(),
    )
        .prop_map(
            |(from, to, max_frames, fov, exclude_bbox, revision)| Command::TrackCamera {
                from,
                to,
                max_frames,
                fov,
                exclude_bbox,
                revision,
            },
        )
}

fn edit_op() -> impl Strategy<Value = EditOp> {
    prop_oneof![
        (
            text(),
            select(vec![TrimSide::In, TrimSide::Out]),
            any::<i64>(),
            any::<bool>(),
        )
            .prop_map(|(clip, edge, frames, ripple)| EditOp::Trim {
                clip,
                edge,
                frames,
                ripple,
            }),
        (text(), any::<i64>(), any::<bool>()).prop_map(|(clip, frames, alone)| EditOp::Roll {
            clip,
            frames,
            alone,
        }),
        (text(), any::<i64>()).prop_map(|(clip, frames)| EditOp::Slip { clip, frames }),
        (text(), any::<i64>()).prop_map(|(clip, frames)| EditOp::Slide { clip, frames }),
        (text(), any::<i64>(), some_text()).prop_map(|(clip, frames, track)| EditOp::Move {
            clip,
            frames,
            track
        }),
        (text(), any::<i64>(), some_text()).prop_map(|(clip, at, tail)| EditOp::Split {
            clip,
            at,
            tail
        }),
        vec(text(), 0..4).prop_map(|clips| EditOp::Delete { clips }),
        vec(text(), 0..4).prop_map(|clips| EditOp::RippleDelete { clips }),
        (vec(text(), 0..4), text()).prop_map(|(clips, to)| EditOp::Attach { clips, to }),
        vec(text(), 0..4).prop_map(|clips| EditOp::Detach { clips }),
        (text(), edit_params(), some_text()).prop_map(|(clip, props, name)| EditOp::Set {
            clip,
            props,
            name,
            enabled: None,
            parent: None,
            retime: None,
            angle: None,
            caption: None,
        }),
        (
            text(),
            any::<usize>(),
            option::of(any::<bool>()),
            edit_params()
        )
            .prop_map(|(clip, index, enabled, params)| EditOp::FxSet {
                clip,
                index,
                enabled,
                params
            }),
        (text(), text(), edit_params()).prop_map(|(clip, name, params)| EditOp::MaskSet {
            clip,
            name,
            outline: MaskOutline::default(),
            mode: None,
            inverted: None,
            params,
        }),
        (text(), edit_params(), any::<i64>(), any::<i64>()).prop_map(|(fx, params, frames, at)| {
            EditOp::Insert {
                media: None,
                source_in: 0,
                generator: Some(GeneratorSpec { fx, params }),
                frames,
                at,
                tracks: Vec::new(),
                ids: Vec::new(),
                sequence: None,
                mode: None,
            }
        }),
    ]
}

/// Parameter values by name, as a typed op sets them.
fn edit_params() -> impl Strategy<Value = std::collections::BTreeMap<String, EditParam>> {
    btree_map(text(), edit_param(), 0..4)
}

/// A parameter's value as a client gives one: back to its default, one value, or keys.
fn edit_param() -> impl Strategy<Value = EditParam> {
    prop_oneof![
        Just(EditParam::Default),
        one_value().prop_map(EditParam::Value),
        vec(edit_key(), 0..5).prop_map(EditParam::Keyed),
    ]
}

fn edit_key() -> impl Strategy<Value = EditKey> {
    (
        any::<i64>(),
        one_value(),
        interp().prop_filter_map("a curve", |name| Interp::parse(&name)),
    )
        .prop_map(|(at, value, interp)| EditKey { at, value, interp })
}

/// A number (whole, or a float), a bool, or a text.
fn one_value() -> impl Strategy<Value = Json> {
    prop_oneof![
        any::<i64>().prop_map(Json::from),
        number().prop_map(Json::from),
        any::<bool>().prop_map(Json::from),
        text().prop_map(Json::from),
    ]
}

/// What a parameter's value may come as: anything a typed op's value could hold, and keys
/// written each of the ways a client has written them, or kerfd refuses them.
fn param_json() -> impl Strategy<Value = Json> {
    let at = prop_oneof![
        any::<i64>().prop_map(Json::from),
        any::<u64>().prop_map(Json::from),
        (-1000i32..1000).prop_map(|frames| Json::from(f64::from(frames))),
        number().prop_map(Json::from),
        Just(json!("1s")),
        Just(Json::Null),
    ];
    let interp = prop_oneof![
        interp().prop_map(Json::from),
        Just(json!("0.250,0.1,0.75,0.90")),
        Just(json!("wobble")),
        Just(json!(3)),
        Just(Json::Null),
    ];
    let key = (
        option::of(at),
        option::of(one_value()),
        option::of(interp),
        option::of(one_value()),
        any::<bool>(),
    )
        .prop_map(|(at, value, interp, beside, backwards)| {
            let mut fields = vec![
                ("at", at),
                ("value", value),
                ("interp", interp),
                ("frame", beside),
            ];
            if backwards {
                fields.reverse();
            }
            let key: serde_json::Map<String, Json> = fields
                .into_iter()
                .filter_map(|(name, field)| field.map(|field| (name.to_owned(), field)))
                .collect();
            Json::Object(key)
        });
    let keys = vec(prop_oneof![9 => key, 1 => one_value()], 0..4);
    let leaf = prop_oneof![Just(Json::Null), one_value()];
    let any_json = leaf.clone().prop_recursive(3, 16, 4, |inner| {
        prop_oneof![
            vec(inner.clone(), 0..4).prop_map(Json::Array),
            btree_map(text(), inner, 0..4)
                .prop_map(|fields| Json::Object(fields.into_iter().collect())),
        ]
    });
    prop_oneof![
        leaf,
        keys.clone().prop_map(|keys| json!({ "keys": keys })),
        (keys, any_json.clone()).prop_map(|(keys, beside)| json!({ "keys": keys, "loop": beside })),
        any_json,
    ]
}

#[test]
fn select_sequence_and_media_index_drum_fields_round_trip() {
    let cmd = Command::SelectSequence {
        sequence: Some("s2".into()),
    };
    let wire = serde_json::to_value(&cmd).unwrap();
    assert_eq!(wire["type"], "select_sequence");
    assert_eq!(wire["sequence"], "s2");
    assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), cmd);

    let event = Event::MediaIndex(kerf_bridge::event::MediaIndexEvent {
        media: "m1".into(),
        duration: 8.0,
        beats: vec![0.5, 1.0, 1.5],
        kicks: vec![0.5, 1.5],
        snares: vec![1.0],
        ..kerf_bridge::event::MediaIndexEvent::default()
    });
    let encoded = serde_json::to_value(&event).unwrap();
    assert_eq!(encoded["beats"], json!([0.5, 1.0, 1.5]));
    assert_eq!(encoded["kicks"], json!([0.5, 1.5]));
    assert_eq!(encoded["snares"], json!([1.0]));
    assert_eq!(serde_json::from_value::<Event>(encoded).unwrap(), event);

    // Backward compatibility: older index JSON without beats/kicks/snares still deserializes cleanly.
    let legacy: Event = serde_json::from_value(json!({
        "type": "media_index",
        "media": "m1",
        "duration": 4.0,
        "onsets": [0.25, 0.75]
    }))
    .unwrap();
    match legacy {
        Event::MediaIndex(idx) => {
            assert!(idx.beats.is_empty() && idx.kicks.is_empty() && idx.snares.is_empty());
            assert_eq!(idx.onsets, vec![0.25, 0.75]);
        }
        other => panic!("expected MediaIndex, got {other:?}"),
    }
}

/// The wire as files, for an editor written in any language to be built against: one command
/// of each kind as the bridge reads it, every field said and none at its default, and then
/// more of a kind that holds something said in more ways than one (an edit's `op`, a
/// conversation's `action`, who answers a request), so that each way is in a line. A wire that
/// is no longer read as these files say is another version, whose files go in a `bridge-vN`
/// folder of their own beside this one.
const COMMANDS: &str = include_str!("../../../../../fixtures/protocol/bridge-v1/commands.jsonl");

/// One event of each kind as the bridge writes it, and then more of a kind for each status,
/// stage or shape it comes in, beside [`COMMANDS`] and kept as they are.
const EVENTS: &str = include_str!("../../../../../fixtures/protocol/bridge-v1/events.jsonl");

/// What an `error` may say it is about that is no command: nothing sends one.
const NOT_COMMANDS: [&str; 3] = ["conversation", "recipe", "cast"];

/// Commands the files have no line for, each with why.
const NEVER_ON_THE_WIRE: [(&str, &str); 1] = [(
    "reload",
    "the bridge's own workers send it, and it is never read from or written as JSON",
)];

/// The `type` a line of the files names.
fn kind_of(line: &str) -> String {
    let value: Json = serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"));
    value["type"]
        .as_str()
        .unwrap_or_else(|| panic!("no type: {line}"))
        .to_owned()
}

/// The lines that are in a file more than once: a kind may have several, each saying something
/// the others do not.
fn repeated(lines: &str) -> Vec<&str> {
    let mut seen = BTreeSet::new();
    lines.lines().filter(|line| !seen.insert(*line)).collect()
}

/// A field renamed, retyped, added or taken out of a command changes what one of these lines
/// reads as or writes back, and a command added or renamed is one the file has no line for.
#[test]
fn each_command_of_the_wire_as_filed_reads_as_its_kind_and_writes_the_same_text() {
    // A bump means a new `bridge-vN` folder: these files stay as version 1 was.
    assert_eq!(kerf_bridge::WIRE_VERSION, 1);
    let mut kinds = Vec::new();
    let mut differ = Vec::new();
    for line in COMMANDS.lines() {
        let kind = kind_of(line);
        let command: Command =
            serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_eq!(command.kind(), kind, "{line}");
        let written =
            serde_json::to_string(&canonical_json(serde_json::to_value(&command).unwrap()))
                .unwrap();
        if written != line {
            differ.push(format!("filed:   {line}\nwritten: {written}"));
        }
        kinds.push(kind);
    }
    assert!(differ.is_empty(), "{}", differ.join("\n\n"));
    assert!(repeated(COMMANDS).is_empty(), "{:?}", repeated(COMMANDS));

    let mut filed = kinds;
    filed.sort();
    filed.dedup();
    let mut named: Vec<String> = kerf_bridge::CommandName::NAMES
        .iter()
        .filter(|name| !NOT_COMMANDS.contains(name))
        .filter(|name| NEVER_ON_THE_WIRE.iter().all(|(never, _)| never != *name))
        .map(|name| (*name).to_owned())
        .collect();
    named.sort();
    assert_eq!(filed, named);

    for (name, why) in NEVER_ON_THE_WIRE {
        assert!(
            serde_json::from_value::<Command>(json!({"type": name})).is_err(),
            "`{name}` reads, though {why}"
        );
    }
}

/// A field renamed, retyped, added or taken out of an event changes what one of these lines
/// reads as or writes back, and an event added or renamed is one the file has no line for.
#[test]
fn each_event_of_the_wire_as_filed_reads_as_its_kind_and_writes_the_same_text() {
    // A bump means a new `bridge-vN` folder: these files stay as version 1 was.
    assert_eq!(kerf_bridge::WIRE_VERSION, 1);
    let mut kinds = Vec::new();
    let mut differ = Vec::new();
    for line in EVENTS.lines() {
        let event: Event =
            serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_ne!(event, Event::Unknown, "{line}");
        let written =
            serde_json::to_string(&canonical_json(serde_json::to_value(&event).unwrap())).unwrap();
        if written != line {
            differ.push(format!("filed:   {line}\nwritten: {written}"));
        }
        kinds.push(kind_of(line));
    }
    assert!(differ.is_empty(), "{}", differ.join("\n\n"));
    assert!(repeated(EVENTS).is_empty(), "{:?}", repeated(EVENTS));

    // Every kind there is has a line, and each line is of the kind it says.
    for line in EVENTS.lines() {
        let event: Event = serde_json::from_str(line).unwrap();
        assert_eq!(event_kind(&event), Some(kind_of(line).as_str()), "{line}");
    }
    let mut filed = kinds;
    filed.sort();
    filed.dedup();
    let mut every: Vec<String> = EVENT_KINDS.iter().map(|kind| (*kind).to_owned()).collect();
    every.sort();
    assert_eq!(filed, every);
}

/// An event's kind as the wire names it, each written out: an event added to the bridge
/// does not compile here until it is given its name, and then has no line in the file until
/// it is given one.
fn event_kind(event: &Event) -> Option<&'static str> {
    Some(match event {
        Event::State { .. } => "state",
        Event::Connection { .. } => "connection",
        Event::Error(_) => "error",
        Event::Agent(_) => "agent",
        Event::AgentBusy { .. } => "agent_busy",
        Event::AgentState { .. } => "agent_state",
        Event::AgentNext { .. } => "agent_next",
        Event::AgentFocus { .. } => "agent_focus",
        Event::AgentContext { .. } => "agent_context",
        Event::AgentAsk { .. } => "agent_ask",
        Event::AgentVersion(_) => "agent_version",
        Event::Models { .. } => "models",
        Event::Conversations { .. } => "conversations",
        Event::Conversation(_) => "conversation",
        Event::Clock { .. } => "clock",
        Event::Playback { .. } => "playback",
        Event::Caption { .. } => "caption",
        Event::Meter(_) => "meter",
        Event::ViewerReset => "viewer_reset",
        Event::ViewerPass { .. } => "viewer_pass",
        Event::PickedClip { .. } => "picked_clip",
        Event::MeshHandles { .. } => "mesh_handles",
        Event::Fit3d(_) => "fit_3d",
        Event::TrackCamera(_) => "track_camera",
        Event::Preview(_) => "preview",
        Event::NeuralPreview(_) => "neural_preview",
        Event::EffectPreview(_) => "effect_preview",
        Event::Check(_) => "check",
        Event::Export(_) => "export",
        Event::RenderQueue { .. } => "render_queue",
        Event::Loudness(_) => "loudness",
        Event::MediaInfo { .. } => "media_info",
        Event::MediaIndex(_) => "media_index",
        Event::ScopeSignal { .. } => "scope_signal",
        Event::LookSaved { .. } => "look_saved",
        Event::LookApplied { .. } => "look_applied",
        Event::Cloud(_) => "cloud",
        Event::PresetExport { .. } => "preset_export",
        Event::PresetInspect { .. } => "preset_inspect",
        Event::PresetApplied { .. } => "preset_applied",
        Event::PresetLibrary(_) => "preset_library",
        Event::PresetSaved { .. } => "preset_saved",
        Event::MediaStatus(_) => "media_status",
        Event::MediaMakePlan(_) => "media_make_plan",
        Event::MediaMaking { .. } => "media_making",
        Event::MediaMade { .. } => "media_made",
        Event::MediaMakeCancelled { .. } => "media_make_cancelled",
        Event::MediaCarryPlan { .. } => "media_carry_plan",
        Event::MediaCarried { .. } => "media_carried",
        Event::Recipe(_) => "recipe",
        Event::ShotPicture { .. } => "shot_picture",
        Event::ShotFollowed { .. } => "shot_followed",
        Event::TakeRead(_) => "take_read",
        Event::TakesRead(_) => "takes_read",
        Event::Cast(_) => "cast",
        Event::Collab { .. } => "collab",
        Event::CollabSync(_) => "collab_sync",
        Event::CollabPullRequest { .. } => "collab_pull_request",
        Event::Unknown => return None,
    })
}

/// Every kind of event there is: [`event_kind`] is held to it by the test below.
const EVENT_KINDS: &[&str] = &[
    "state",
    "connection",
    "error",
    "agent",
    "agent_busy",
    "agent_state",
    "agent_next",
    "agent_focus",
    "agent_context",
    "agent_ask",
    "agent_version",
    "models",
    "conversations",
    "conversation",
    "clock",
    "playback",
    "caption",
    "meter",
    "viewer_reset",
    "viewer_pass",
    "picked_clip",
    "mesh_handles",
    "fit_3d",
    "track_camera",
    "preview",
    "neural_preview",
    "effect_preview",
    "check",
    "export",
    "render_queue",
    "loudness",
    "media_info",
    "media_index",
    "scope_signal",
    "look_saved",
    "look_applied",
    "cloud",
    "preset_export",
    "preset_inspect",
    "preset_applied",
    "preset_library",
    "preset_saved",
    "media_status",
    "media_make_plan",
    "media_making",
    "media_made",
    "media_make_cancelled",
    "media_carry_plan",
    "media_carried",
    "recipe",
    "shot_picture",
    "shot_followed",
    "take_read",
    "takes_read",
    "cast",
    "collab",
    "collab_sync",
    "collab_pull_request",
];

// ------------------------------------------------- what a command or an event holds

/// The names the wire has for what a type holds, written once: as the list the files are held
/// to, and as a `match` with an arm for each, which gives a value its name. What is added to
/// the type does not compile here until it has an arm, and its arm is a name the files have no
/// line for until one is filed. `never` holds what only a reader makes and nothing sends, which
/// needs no line.
macro_rules! wire_names {
    (
        $(#[$about:meta])*
        fn $name:ident($Held:ty) in $NAMES:ident {
            $($value:pat => $said:literal,)+
        }
        $(never { $($unsent:pat => $unsaid:literal,)+ })?
    ) => {
        $(#[$about])*
        const $NAMES: &[&str] = &[$($said),+];

        #[deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)]
        fn $name(value: &$Held) -> &'static str {
            match value {
                $($value => $said,)+
                $($($unsent => $unsaid,)+)?
            }
        }
    };
}

/// How a value's name is said where it is filed.
#[derive(Clone, Copy)]
enum Said {
    /// The value is its name, as text.
    Itself,
    /// The value is an object, and its name is under this key.
    Under(&'static str),
    /// Nothing names it: what it reads as is told by its shape alone.
    Shape,
}

/// What a line of the files has at `path`: keys from the top with a dot between them, where
/// `*` is each item of a list or each value of an object, and `**` is what is there and all
/// that is under it. An empty path is the line itself.
fn at<'a>(line: &'a Json, path: &str) -> Vec<&'a Json> {
    fn each(value: &Json) -> Vec<&Json> {
        match value {
            Json::Array(items) => items.iter().collect(),
            Json::Object(fields) => fields.values().collect(),
            _ => Vec::new(),
        }
    }
    fn under(value: &Json) -> Vec<&Json> {
        let mut all = vec![value];
        for inner in each(value) {
            all.extend(under(inner));
        }
        all
    }
    let mut found = vec![line];
    for key in path.split('.').filter(|key| !key.is_empty()) {
        found = found
            .into_iter()
            .flat_map(|value| match key {
                "*" => each(value),
                "**" => under(value),
                key => value.get(key).into_iter().collect(),
            })
            .collect();
    }
    found
}

/// What the lines of `lines` have at `places`, each the kind of line and the path in it.
fn filed_at(lines: &str, places: &[(&str, &str)]) -> Vec<Json> {
    let mut found = Vec::new();
    for line in lines.lines() {
        let line: Json = serde_json::from_str(line).unwrap();
        for (kind, path) in places {
            if line["type"] == *kind {
                found.extend(at(&line, path).into_iter().cloned());
            }
        }
    }
    found
}

/// The texts the lines of `lines` have at `places`; a `null` there is nothing said.
fn texts_at(lines: &str, places: &[(&str, &str)]) -> BTreeSet<String> {
    filed_at(lines, places)
        .iter()
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_str()
                .unwrap_or_else(|| panic!("{places:?} holds {value}, which is no text"))
                .to_owned()
        })
        .collect()
}

/// Hold the files to `names`: each is filed at one of `places`. Text kept as text, with no
/// type whose values the compiler could count, is held to its list this way too.
fn every_name_is_filed(what: &str, lines: &str, places: &[(&str, &str)], names: &[&str]) {
    let filed = texts_at(lines, places);
    let missing: Vec<&&str> = names
        .iter()
        .filter(|name| !filed.contains(**name))
        .collect();
    assert!(
        missing.is_empty(),
        "no line has {what} {missing:?} at {places:?}: file one for each"
    );
}

/// Hold the files to a type: each value filed at `places` reads as one, by the name it is
/// said by, and every name of `names` is filed there. Where a value has a name, a `null` in
/// its place is nothing said; where its shape alone tells it, `null` is a shape too.
fn every_value_is_filed<T>(
    what: &str,
    lines: &str,
    places: &[(&str, &str)],
    said: Said,
    read: impl Fn(&Json) -> Option<T>,
    name: impl Fn(&T) -> &'static str,
    names: &[&str],
) {
    let mut filed = BTreeSet::new();
    for value in filed_at(lines, places) {
        if value.is_null() && !matches!(said, Said::Shape) {
            continue;
        }
        let read = read(&value).unwrap_or_else(|| panic!("{value} does not read as {what}"));
        let name = name(&read);
        match said {
            Said::Itself => assert_eq!(value, name, "{what} is read as another than it says"),
            Said::Under(key) => assert_eq!(value[key], name, "{what} of {value}"),
            Said::Shape => {}
        }
        filed.insert(name);
    }
    let missing: Vec<&&str> = names
        .iter()
        .filter(|name| !filed.contains(**name))
        .collect();
    assert!(
        missing.is_empty(),
        "no line has {what} {missing:?} at {places:?}: file one for each"
    );
}

/// A value read as serde reads it.
fn as_read<T: serde::de::DeserializeOwned>(value: &Json) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

/// How a key moves toward the next, by the name a key says, or as a curve's four numbers.
fn interp_read(value: &Json) -> Option<Interp> {
    Interp::parse(value.as_str()?)
}

wire_names! {
    fn conversations_action_name(kerf_bridge::ConversationsRequest) in CONVERSATIONS_ACTIONS {
        kerf_bridge::ConversationsRequest::List => "list",
        kerf_bridge::ConversationsRequest::Open { .. } => "open",
        kerf_bridge::ConversationsRequest::Archive { .. } => "archive",
        kerf_bridge::ConversationsRequest::Rename { .. } => "rename",
        kerf_bridge::ConversationsRequest::Delete { .. } => "delete",
    }
}

wire_names! {
    fn shot_of_name(ShotOf) in SHOT_OFS {
        ShotOf::Moves => "moves",
        ShotOf::Matte => "matte",
    }
}

wire_names! {
    fn edit_op_name(EditOp) in EDIT_OPS {
        EditOp::Trim { .. } => "trim",
        EditOp::Roll { .. } => "roll",
        EditOp::Slip { .. } => "slip",
        EditOp::Slide { .. } => "slide",
        EditOp::Move { .. } => "move",
        EditOp::Split { .. } => "split",
        EditOp::Blade { .. } => "blade",
        EditOp::Delete { .. } => "delete",
        EditOp::RippleDelete { .. } => "ripple-delete",
        EditOp::Extract { .. } => "extract",
        EditOp::Lift { .. } => "lift",
        EditOp::Set { .. } => "set",
        EditOp::Speed { .. } => "speed",
        EditOp::FxAdd { .. } => "fx-add",
        EditOp::FxSet { .. } => "fx-set",
        EditOp::FxRemove { .. } => "fx-remove",
        EditOp::FxMove { .. } => "fx-move",
        EditOp::FxFlatten { .. } => "fx-flatten",
        EditOp::TransitionAdd { .. } => "transition-add",
        EditOp::TransitionSet { .. } => "transition-set",
        EditOp::TransitionRemove { .. } => "transition-remove",
        EditOp::BusAdd { .. } => "bus-add",
        EditOp::BusSet { .. } => "bus-set",
        EditOp::BusRemove { .. } => "bus-remove",
        EditOp::BusFxAdd { .. } => "bus-fx-add",
        EditOp::BusFxSet { .. } => "bus-fx-set",
        EditOp::BusFxRemove { .. } => "bus-fx-remove",
        EditOp::MaskAdd { .. } => "mask-add",
        EditOp::MaskSet { .. } => "mask-set",
        EditOp::MaskRemove { .. } => "mask-remove",
        EditOp::Insert { .. } => "insert",
        EditOp::Overwrite { .. } => "overwrite",
        EditOp::AddMarker { .. } => "add-marker",
        EditOp::SetMarker { .. } => "set-marker",
        EditOp::RemoveMarker { .. } => "remove-marker",
        EditOp::Link { .. } => "link",
        EditOp::Unlink { .. } => "unlink",
        EditOp::Attach { .. } => "attach",
        EditOp::Detach { .. } => "detach",
        EditOp::SetTrack { .. } => "set-track",
        EditOp::AddTrack { .. } => "add-track",
        EditOp::RemoveTrack { .. } => "remove-track",
        EditOp::AddSequence { .. } => "add-sequence",
        EditOp::SetSequence { .. } => "set-sequence",
        EditOp::RemoveSequence { .. } => "remove-sequence",
    }
}

wire_names! {
    fn trim_side_name(TrimSide) in TRIM_SIDES {
        TrimSide::In => "in",
        TrimSide::Out => "out",
    }
}

wire_names! {
    /// What an edit sets a parameter to, which nothing names: `null`, `{"keys": [...]}`, or
    /// the value itself.
    fn edit_param_name(EditParam) in EDIT_PARAMS {
        EditParam::Default => "default",
        EditParam::Keyed(_) => "keyed",
        EditParam::Value(_) => "value",
    }
}

wire_names! {
    /// A frame rate, which nothing names: `{"num", "den"}`, text, or a number.
    fn rate_spec_name(kerf_bridge::RateSpec) in RATE_SPECS {
        kerf_bridge::RateSpec::Fraction { .. } => "fraction",
        kerf_bridge::RateSpec::Text(_) => "text",
        kerf_bridge::RateSpec::Fps(_) => "fps",
    }
}

wire_names! {
    /// A curve has no name: it is said as its four numbers.
    fn interp_name(Interp) in INTERPS {
        Interp::Linear => "linear",
        Interp::Hold => "hold",
        Interp::EaseIn => "ease-in",
        Interp::EaseOut => "ease-out",
        Interp::Ease => "ease",
        Interp::Bezier(_) => "a curve",
    }
}

wire_names! {
    fn chat_provider_name(kerf_bridge::ChatProvider) in CHAT_PROVIDERS {
        kerf_bridge::ChatProvider::Anthropic => "anthropic",
        kerf_bridge::ChatProvider::Openai => "openai",
        kerf_bridge::ChatProvider::ClaudeCode => "claude-code",
        kerf_bridge::ChatProvider::Codex => "codex",
    }
}

wire_names! {
    fn api_mode_name(kerf_bridge::OpenAiApiMode) in API_MODES {
        kerf_bridge::OpenAiApiMode::Chat => "chat",
        kerf_bridge::OpenAiApiMode::Responses => "responses",
    }
}

wire_names! {
    fn chat_mode_name(Mode) in CHAT_MODES {
        Mode::Ask => "ask",
        Mode::AcceptEdits => "accept-edits",
        Mode::Auto => "auto",
    }
}

wire_names! {
    fn focus_scope_name(kerf_bridge::FocusScope) in FOCUS_SCOPES {
        kerf_bridge::FocusScope::Clip => "clip",
        kerf_bridge::FocusScope::Range => "range",
        kerf_bridge::FocusScope::Sequence => "sequence",
    }
}

wire_names! {
    /// An entry of `effects`, which nothing names: an id, or an object with it.
    fn preview_effect_name(kerf_bridge::PreviewEffect) in PREVIEW_EFFECTS {
        kerf_bridge::PreviewEffect::Id(_) => "id",
        kerf_bridge::PreviewEffect::Params { .. } => "params",
    }
}

/// The passes the viewer draws, which the wire keeps as text: each is filed, and is the name
/// the bridge has for it.
const VIEWER_PASSES: &[&str] = &["picture", "clay", "depth", "normals", "ids", "motion"];

/// What the wire keeps as text and the bridge reads as one of a few words, with no type for
/// the compiler to count: the lines are held to these lists, and the lists to nothing.
const CAPTION_FORMATS: &[&str] = &["srt", "vtt"];
const CAST_KINDS: &[&str] = &["cast", "style"];
const RECIPE_STEPS: &[&str] = &["guide", "model", "join"];
const CONTEXT_UNITS: &[&str] = &["units", "tokens"];

/// A value renamed inside a command, or one added to what a command holds, is one the file has
/// no line for.
#[test]
fn each_value_a_command_of_the_wire_holds_is_filed() {
    every_value_is_filed(
        "a conversations action",
        COMMANDS,
        &[("conversations", "")],
        Said::Under("action"),
        as_read,
        conversations_action_name,
        CONVERSATIONS_ACTIONS,
    );
    // Both commands that read a clip from footage say what for, and each says both.
    for place in [("shot_picture", "of"), ("shot_follow", "of")] {
        every_value_is_filed(
            "of",
            COMMANDS,
            &[place],
            Said::Itself,
            as_read,
            shot_of_name,
            SHOT_OFS,
        );
    }
    every_value_is_filed(
        "an edit's op",
        COMMANDS,
        &[("edit", "ops.*")],
        Said::Under("op"),
        as_read,
        edit_op_name,
        EDIT_OPS,
    );
    every_value_is_filed(
        "a trim's edge",
        COMMANDS,
        &[("edit", "ops.*.edge")],
        Said::Itself,
        as_read,
        trim_side_name,
        TRIM_SIDES,
    );
    every_value_is_filed(
        "an edit's parameter",
        COMMANDS,
        &[
            ("edit", "ops.*.params.*"),
            ("edit", "ops.*.props.*"),
            ("edit", "ops.*.generator.params.*"),
        ],
        Said::Shape,
        as_read,
        |param: &EditParam| {
            if param.keys().is_some() {
                "keyed"
            } else {
                edit_param_name(param)
            }
        },
        EDIT_PARAMS,
    );
    every_value_is_filed(
        "a sequence's rate",
        COMMANDS,
        &[("edit", "ops.*.rate")],
        Said::Shape,
        as_read,
        rate_spec_name,
        RATE_SPECS,
    );
    every_value_is_filed(
        "a key's interp",
        COMMANDS,
        &[("edit", "ops.**.interp")],
        Said::Shape,
        interp_read,
        interp_name,
        INTERPS,
    );
    every_value_is_filed(
        "a provider",
        COMMANDS,
        &[("agent", "provider"), ("agent_versions", "provider")],
        Said::Itself,
        as_read,
        chat_provider_name,
        CHAT_PROVIDERS,
    );
    every_value_is_filed(
        "an apiMode",
        COMMANDS,
        &[("agent", "apiMode"), ("agent_versions", "apiMode")],
        Said::Itself,
        as_read,
        api_mode_name,
        API_MODES,
    );
    every_value_is_filed(
        "a chat's permissions",
        COMMANDS,
        &[("agent", "permissions")],
        Said::Itself,
        |value| Mode::named(value.as_str()?),
        chat_mode_name,
        CHAT_MODES,
    );
    every_value_is_filed(
        "a focus's scope",
        COMMANDS,
        &[("agent", "focus.scope"), ("agent_steer", "focus.scope")],
        Said::Itself,
        as_read,
        focus_scope_name,
        FOCUS_SCOPES,
    );
    every_value_is_filed(
        "an effect to preview",
        COMMANDS,
        &[("effect_previews", "effects.*")],
        Said::Shape,
        as_read,
        preview_effect_name,
        PREVIEW_EFFECTS,
    );
    every_name_is_filed(
        "the quality",
        COMMANDS,
        &[("export", "quality")],
        RenderQuality::NAMES,
    );
    every_name_is_filed(
        "the codec",
        COMMANDS,
        &[("export", "codec")],
        RenderCodec::NAMES,
    );

    let passes = [("viewer_pass", "pass")];
    every_name_is_filed("the pass", COMMANDS, &passes, VIEWER_PASSES);
    for pass in texts_at(COMMANDS, &passes) {
        assert_eq!(kerf_bridge::parse_viewer_pass(&pass).0, pass);
    }
    every_name_is_filed(
        "the captions format",
        COMMANDS,
        &[("export_captions", "format")],
        CAPTION_FORMATS,
    );
    every_name_is_filed(
        "the cast kind",
        COMMANDS,
        &[("cast_set", "entries.*.kind")],
        CAST_KINDS,
    );
    every_name_is_filed(
        "the step to add",
        COMMANDS,
        &[("recipe_edit", "add")],
        RECIPE_STEPS,
    );
}

wire_names! {
    fn connection_status_name(ConnectionStatus) in CONNECTION_STATUSES {
        ConnectionStatus::Connecting => "connecting",
        ConnectionStatus::Ready => "ready",
        ConnectionStatus::Disconnected => "disconnected",
    }
}

wire_names! {
    fn agent_update_name(AgentUpdate) in AGENT_UPDATES {
        AgentUpdate::Delta { .. } => "delta",
        AgentUpdate::Thinking { .. } => "thinking",
        AgentUpdate::Steered { .. } => "steered",
        AgentUpdate::Status { .. } => "status",
        AgentUpdate::Tool { .. } => "tool",
        AgentUpdate::Done { .. } => "done",
    }
    never {
        AgentUpdate::Other { .. } => "",
    }
}

wire_names! {
    fn tool_state_name(ToolState) in TOOL_STATES {
        ToolState::Running => "running",
        ToolState::Done => "done",
        ToolState::Failed => "failed",
    }
}

wire_names! {
    fn agent_state_name(AgentState) in AGENT_STATES {
        AgentState::Running => "running",
        AgentState::AwaitingReview => "awaiting_review",
        AgentState::Aborted => "aborted",
        AgentState::Completed => "completed",
        AgentState::Failed => "failed",
    }
}

wire_names! {
    fn version_state_name(kerf_bridge::event::VersionState) in VERSION_STATES {
        kerf_bridge::event::VersionState::Running { .. } => "running",
        kerf_bridge::event::VersionState::Done { .. } => "done",
        kerf_bridge::event::VersionState::Failed { .. } => "failed",
        kerf_bridge::event::VersionState::Stopped { .. } => "stopped",
    }
}

wire_names! {
    fn preview_status_name(PreviewStatus) in PREVIEW_STATUSES {
        PreviewStatus::Ready => "ready",
        PreviewStatus::Live => "live",
        PreviewStatus::Required => "required",
        PreviewStatus::Unavailable => "unavailable",
        PreviewStatus::Running => "running",
        PreviewStatus::Completed => "completed",
        PreviewStatus::Failed => "failed",
        PreviewStatus::Stopped => "stopped",
        PreviewStatus::Exited => "exited",
    }
    never {
        PreviewStatus::Other => "",
    }
}

wire_names! {
    fn neural_preview_status_name(kerf_bridge::event::NeuralPreviewStatus) in NEURAL_PREVIEW_STATUSES {
        kerf_bridge::event::NeuralPreviewStatus::Off => "off",
        kerf_bridge::event::NeuralPreviewStatus::Rendering => "rendering",
        kerf_bridge::event::NeuralPreviewStatus::Ready => "ready",
        kerf_bridge::event::NeuralPreviewStatus::Error => "error",
    }
    never {
        kerf_bridge::event::NeuralPreviewStatus::Other => "",
    }
}

wire_names! {
    fn fit_3d_status_name(kerf_bridge::event::Fit3dStatus) in FIT_3D_STATUSES {
        kerf_bridge::event::Fit3dStatus::Idle => "idle",
        kerf_bridge::event::Fit3dStatus::Running => "running",
        kerf_bridge::event::Fit3dStatus::Ready => "ready",
        kerf_bridge::event::Fit3dStatus::Error => "error",
    }
}

wire_names! {
    fn track_camera_status_name(TrackCameraStatus) in TRACK_CAMERA_STATUSES {
        TrackCameraStatus::Idle => "idle",
        TrackCameraStatus::Running => "running",
        TrackCameraStatus::Ready => "ready",
        TrackCameraStatus::Error => "error",
    }
}

wire_names! {
    fn check_status_name(Check) in CHECK_STATUSES {
        Check::Running { .. } => "running",
        Check::Done { .. } => "done",
        Check::Failed { .. } => "failed",
    }
}

wire_names! {
    fn severity_name(kerf_bridge::event::Severity) in SEVERITIES {
        kerf_bridge::event::Severity::Error => "error",
        kerf_bridge::event::Severity::Warning => "warning",
        kerf_bridge::event::Severity::Info => "info",
    }
}

wire_names! {
    /// An `export`, which nothing names: a captions file has `kind`, and a render has none.
    fn export_shape_name(Export) in EXPORTS {
        Export::Captions(_) => "captions",
        Export::Render(_) => "render",
    }
}

wire_names! {
    fn export_status_name(ExportStatus) in EXPORT_STATUSES {
        ExportStatus::Queued => "queued",
        ExportStatus::Running => "running",
        ExportStatus::Completed => "completed",
        ExportStatus::Failed => "failed",
        ExportStatus::Cancelled => "cancelled",
    }
}

wire_names! {
    fn loudness_status_name(LoudnessEvent) in LOUDNESS_STATUSES {
        LoudnessEvent::Running { .. } => "running",
        LoudnessEvent::Ready(_) => "ready",
        LoudnessEvent::Failed { .. } => "failed",
    }
}

wire_names! {
    fn signal_status_name(kerf_bridge::event::SignalStatus) in SIGNAL_STATUSES {
        kerf_bridge::event::SignalStatus::Hdr => "hdr",
        kerf_bridge::event::SignalStatus::Sdr => "sdr",
    }
}

wire_names! {
    fn cloud_access_name(CloudAccess) in CLOUD_ACCESSES {
        CloudAccess::Ready => "ready",
        CloudAccess::Unavailable => "unavailable",
        CloudAccess::SignedOut => "signedOut",
        CloudAccess::Unreachable => "unreachable",
        CloudAccess::NotIncluded => "notIncluded",
        CloudAccess::OutOfCredits => "outOfCredits",
    }
}

wire_names! {
    fn collab_stage_name(CollabSync) in COLLAB_STAGES {
        CollabSync::Committing => "committing",
        CollabSync::Fetching => "fetching",
        CollabSync::Merging => "merging",
        CollabSync::Pushing => "pushing",
        CollabSync::Downloading => "downloading",
        CollabSync::Done { .. } => "done",
        CollabSync::Failed { .. } => "failed",
    }
}

wire_names! {
    fn kept_name(Kept) in KEPTS {
        Kept::Ours => "ours",
        Kept::Theirs => "theirs",
    }
}

wire_names! {
    fn node_kind_name(kerf_bridge::event::graph::What) in NODE_KINDS {
        kerf_bridge::event::graph::What::Sequence(_) => "sequence",
        kerf_bridge::event::graph::What::Render(_) => "render",
        kerf_bridge::event::graph::What::Model(_) => "model",
        kerf_bridge::event::graph::What::Join(_) => "join",
        kerf_bridge::event::graph::What::File(_) => "file",
        kerf_bridge::event::graph::What::Signal(_) => "signal",
        kerf_bridge::event::graph::What::Moves(_) => "moves",
        kerf_bridge::event::graph::What::Cast(_) => "cast",
        kerf_bridge::event::graph::What::Style(_) => "style",
        kerf_bridge::event::graph::What::Takes(_) => "takes",
    }
}

wire_names! {
    fn gives_name(kerf_bridge::event::graph::Gives) in GIVES {
        kerf_bridge::event::graph::Gives::Video => "video",
        kerf_bridge::event::graph::Gives::Image => "image",
        kerf_bridge::event::graph::Gives::Signal => "signal",
        kerf_bridge::event::graph::Gives::Path => "path",
        kerf_bridge::event::graph::Gives::Words => "words",
        kerf_bridge::event::graph::Gives::File => "file",
    }
}

wire_names! {
    fn pending_proposal_name(kerf_bridge::event::PendingProposal) in PENDING_PROPOSALS {
        kerf_bridge::event::PendingProposal::Pending { .. } => "pending",
        kerf_bridge::event::PendingProposal::Accepted { .. } => "accepted",
        kerf_bridge::event::PendingProposal::Rejected { .. } => "rejected",
    }
}

wire_names! {
    fn freshness_name(kerf_bridge::event::ProposalFreshness) in FRESHNESSES {
        kerf_bridge::event::ProposalFreshness::Current => "current",
        kerf_bridge::event::ProposalFreshness::Stale => "stale",
    }
}

wire_names! {
    fn track_kind_name(kerf_bridge::event::ViewTrackKind) in TRACK_KINDS {
        kerf_bridge::event::ViewTrackKind::Video => "video",
        kerf_bridge::event::ViewTrackKind::Audio => "audio",
        kerf_bridge::event::ViewTrackKind::Subtitle => "subtitle",
    }
}

wire_names! {
    /// A parameter as a timeline has it, which nothing names: its keys, or its one value.
    fn view_param_name(kerf_bridge::event::ViewParam) in VIEW_PARAMS {
        kerf_bridge::event::ViewParam::Keyed(_) => "keyed",
        kerf_bridge::event::ViewParam::Value(_) => "value",
    }
}

/// A value renamed inside an event, or one added to what an event holds (a status, a stage, a
/// kind of agent update), is one the file has no line for.
#[test]
fn each_value_an_event_of_the_wire_holds_is_filed() {
    every_value_is_filed(
        "a connection's status",
        EVENTS,
        &[("connection", "status")],
        Said::Itself,
        as_read,
        connection_status_name,
        CONNECTION_STATUSES,
    );
    every_value_is_filed(
        "an agent update",
        EVENTS,
        &[("agent", "")],
        Said::Under("kind"),
        as_read,
        agent_update_name,
        AGENT_UPDATES,
    );
    every_value_is_filed(
        "a tool's state",
        EVENTS,
        &[("agent", "state")],
        Said::Itself,
        as_read,
        tool_state_name,
        TOOL_STATES,
    );
    every_value_is_filed(
        "an agent's state",
        EVENTS,
        &[("agent_state", "state")],
        Said::Itself,
        as_read,
        agent_state_name,
        AGENT_STATES,
    );
    every_value_is_filed(
        "a version's state",
        EVENTS,
        &[("agent_version", "")],
        Said::Under("state"),
        as_read,
        version_state_name,
        VERSION_STATES,
    );
    every_value_is_filed(
        "a preview's status",
        EVENTS,
        &[("preview", "status")],
        Said::Itself,
        as_read,
        preview_status_name,
        PREVIEW_STATUSES,
    );
    every_value_is_filed(
        "a neural preview's status",
        EVENTS,
        &[("neural_preview", "status")],
        Said::Itself,
        as_read,
        neural_preview_status_name,
        NEURAL_PREVIEW_STATUSES,
    );
    every_value_is_filed(
        "a fit's status",
        EVENTS,
        &[("fit_3d", "status")],
        Said::Itself,
        as_read,
        fit_3d_status_name,
        FIT_3D_STATUSES,
    );
    every_value_is_filed(
        "a camera track's status",
        EVENTS,
        &[("track_camera", "status")],
        Said::Itself,
        as_read,
        track_camera_status_name,
        TRACK_CAMERA_STATUSES,
    );
    every_value_is_filed(
        "a check",
        EVENTS,
        &[("check", "")],
        Said::Under("status"),
        as_read,
        check_status_name,
        CHECK_STATUSES,
    );
    every_value_is_filed(
        "a finding's severity",
        EVENTS,
        &[("check", "findings.*.severity")],
        Said::Itself,
        as_read,
        severity_name,
        SEVERITIES,
    );
    every_value_is_filed(
        "an export",
        EVENTS,
        &[("export", "")],
        Said::Shape,
        as_read,
        export_shape_name,
        EXPORTS,
    );
    every_value_is_filed(
        "an export's status",
        EVENTS,
        &[("export", "status")],
        Said::Itself,
        as_read,
        export_status_name,
        EXPORT_STATUSES,
    );
    every_value_is_filed(
        "a loudness",
        EVENTS,
        &[("loudness", "")],
        Said::Under("status"),
        as_read,
        loudness_status_name,
        LOUDNESS_STATUSES,
    );
    every_value_is_filed(
        "a signal's status",
        EVENTS,
        &[("scope_signal", "status")],
        Said::Itself,
        as_read,
        signal_status_name,
        SIGNAL_STATUSES,
    );
    every_value_is_filed(
        "a cloud account's access",
        EVENTS,
        &[("cloud", "access")],
        Said::Itself,
        as_read,
        cloud_access_name,
        CLOUD_ACCESSES,
    );
    every_value_is_filed(
        "a sync's stage",
        EVENTS,
        &[("collab_sync", "")],
        Said::Under("stage"),
        as_read,
        collab_stage_name,
        COLLAB_STAGES,
    );
    every_value_is_filed(
        "whose side a conflict kept",
        EVENTS,
        &[("collab_sync", "report.conflicts.*.kept")],
        Said::Itself,
        as_read,
        kept_name,
        KEPTS,
    );
    every_value_is_filed(
        "a recipe node's kind",
        EVENTS,
        &[("recipe", "nodes.*")],
        Said::Under("kind"),
        as_read,
        node_kind_name,
        NODE_KINDS,
    );
    every_value_is_filed(
        "what a recipe's node or edge gives",
        EVENTS,
        &[("recipe", "nodes.*.gives"), ("recipe", "edges.*.gives")],
        Said::Itself,
        as_read,
        gives_name,
        GIVES,
    );
    // Each event that says what a clip was read from footage for says both.
    for place in [
        ("shot_picture", "of"),
        ("shot_followed", "of"),
        ("error", "of"),
    ] {
        every_value_is_filed(
            "of",
            EVENTS,
            &[place],
            Said::Itself,
            as_read,
            shot_of_name,
            SHOT_OFS,
        );
    }
    every_value_is_filed(
        "the pending proposal",
        EVENTS,
        &[("state", "snapshot.pendingProposal")],
        Said::Under("status"),
        as_read,
        pending_proposal_name,
        PENDING_PROPOSALS,
    );
    every_value_is_filed(
        "a proposal's freshness",
        EVENTS,
        &[("state", "snapshot.proposals.*.freshness")],
        Said::Itself,
        as_read,
        freshness_name,
        FRESHNESSES,
    );
    every_value_is_filed(
        "a track's type",
        EVENTS,
        &[("state", "snapshot.**.tracks.*.type")],
        Said::Itself,
        as_read,
        track_kind_name,
        TRACK_KINDS,
    );
    every_value_is_filed(
        "a timeline's parameter",
        EVENTS,
        &[
            ("state", "snapshot.**.clips.*.props.*"),
            ("state", "snapshot.**.effects.*.params.*"),
            ("state", "snapshot.**.masks.*.params.*"),
        ],
        Said::Shape,
        as_read,
        view_param_name,
        VIEW_PARAMS,
    );
    every_value_is_filed(
        "a key's interp",
        EVENTS,
        &[("state", "snapshot.**.interp")],
        Said::Shape,
        interp_read,
        interp_name,
        INTERPS,
    );

    // What kerfd names and a newer one may name otherwise: the names this build has.
    every_name_is_filed(
        "the projection's status",
        EVENTS,
        &[("state", "snapshot.projectionStatus")],
        kerf_bridge::event::ProjectionStatus::NAMES,
    );
    every_name_is_filed(
        "a proposal's status",
        EVENTS,
        &[("state", "snapshot.proposals.*.status")],
        kerf_bridge::event::ProposalStatus::NAMES,
    );
    every_name_is_filed(
        "an author's kind",
        EVENTS,
        &[("state", "snapshot.proposals.*.author.kind")],
        kerf_bridge::event::AuthorKind::NAMES,
    );
    every_name_is_filed(
        "a render job's status",
        EVENTS,
        &[("render_queue", "jobs.*.status")],
        RenderStatus::NAMES,
    );
    for places in [
        [("export", "quality")],
        [("render_queue", "jobs.*.quality")],
    ] {
        every_name_is_filed("the quality", EVENTS, &places, RenderQuality::NAMES);
    }
    for places in [[("export", "codec")], [("render_queue", "jobs.*.codec")]] {
        every_name_is_filed("the codec", EVENTS, &places, RenderCodec::NAMES);
    }

    let passes = [("viewer_pass", "pass")];
    every_name_is_filed("the pass", EVENTS, &passes, VIEWER_PASSES);
    for pass in texts_at(EVENTS, &passes) {
        assert_eq!(kerf_bridge::parse_viewer_pass(&pass).0, pass);
    }
    every_name_is_filed(
        "the cast kind",
        EVENTS,
        &[("cast", "entries.*.kind")],
        CAST_KINDS,
    );
    every_name_is_filed(
        "the context's unit",
        EVENTS,
        &[("agent_context", "unit")],
        CONTEXT_UNITS,
    );
    every_name_is_filed(
        "the captions format",
        EVENTS,
        &[("export", "format")],
        CAPTION_FORMATS,
    );
}
