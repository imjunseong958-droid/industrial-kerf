//! The picture: the viewer and what is drawn over it, the transport, the picture tools, and where the compositor puts things.

use crate::support::event;
use gpui::{
    div, point, px, size, AppContext, Bounds, Context, Entity, IntoElement, Modifiers, MouseButton,
    ParentElement, Render, Styled, TestAppContext, VisualTestContext, Window,
};
use kerf_bridge::event::{Check, Finding, MeshHandle, PreviewSide};
use kerf_bridge::Event;
use kerf_editor::artwork::ffmpeg_bin;
use kerf_editor::changes::ClipChange;
use kerf_editor::chip;
use kerf_editor::focus::{
    crop_box, crop_props, first_cut, focus_ops, readable_frame, shown_time, track_region,
    typed_time, Region, NO_FRAME, TRACK_SIZE,
};
use kerf_editor::model::{Clip, Snapshot, SnapshotShow, Timeline};
use kerf_editor::prefs::Prefs;
use kerf_editor::session::{fitted_size, resample_bgra, Session};
use kerf_editor::stage::overlay::{
    camera_at, canvas_of, dragged, drawn, follow_point, mask_add, mask_names, mask_set, masks_of,
    new_mask_name, overlap_at, parse_path, path_holds, path_of, path_text, placement, property_at,
    sampled, sampled_point_for, start_path, with_point_on, Affine, MotionPath, Outline, Overlap,
    Projective, Props, Pt, DRAW_LEAST, SAMPLED_STEPS,
};
use kerf_editor::stage::{
    apply_cage_drag, apply_gizmo_drag, base64_decode, cage_answers, cage_ask, cage_asks,
    cage_edit_op_for_clip, cage_for_clip, fit_3d_button_label, fit_3d_shape_label, gizmo_edit_op,
    gizmo_edit_op_for_clip, gizmo_for_clip, gizmo_readout, hit_cage, hit_gizmo, hud, kerf_cutting,
    neural_button_label, neural_button_tip, neural_decode_label, neural_frame_mode_label,
    neural_lookdev_button_label, placed_clips, poster_source, preview_chip_words, preview_offer,
    previewed_version, releases_cover, shows_program, snap_bounds, track_camera_button_label,
    transport_reasons, transport_tip, viewer_pass_button_label, viewer_pass_label, wide,
    zoom_words, zoomed, CageAsk, GizmoHandle, Heard, Kept, PreviewOffer, StageView, CAGE_REACH,
    FIT_3D_SHAPES, TRANSPORT, WIDE_FROM, ZOOMS,
};
use kerf_editor::store::{CageState, Change, EditorState, Making, Preview};
use kerf_editor::workspace::render_stop_holds;
use proptest::prelude::*;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[test]
fn the_render_preview_button_says_why_a_render_is_needed() {
    let preview = |status: &str, message: Option<&str>| Preview {
        status: status.to_owned(),
        message: message.map(str::to_owned),
        ..Preview::default()
    };
    assert_eq!(
        preview("required", Some("Effects need a render"))
            .reason()
            .as_deref(),
        Some("Effects need a render")
    );
    assert_eq!(
        preview("required", Some("  ")).reason().as_deref(),
        Some("Rendered preview required")
    );
    assert_eq!(
        preview("unavailable", None).reason().as_deref(),
        Some("Rendered preview required")
    );
    for status in ["ready", "live", "running", "stopped", ""] {
        assert_eq!(preview(status, Some("x")).reason(), None, "{status}");
    }
    // As the store keeps it from the bridge's event.
    let mut state = EditorState::default();
    state.apply(&event(
        json!({"type": "preview", "status": "required", "message": "Effects need a render"}),
    ));
    assert_eq!(
        state.preview.reason().as_deref(),
        Some("Effects need a render")
    );
}

proptest! {
    /// A render stopped here keeps its card done with while that render
    /// runs on, and no longer: any other status ends it, another
    /// proposal's render takes over, and other events leave it be.
    #[test]
    fn a_stopped_render_stays_stopped_until_its_run_ends(
        stopped in "[a-c]{0,2}",
        proposal in "[a-c]{0,2}",
        status in prop::sample::select(vec!["running", "done", "stopped", "failed", "required", ""]),
        kind in prop::sample::select(vec!["preview", "state", "agent", "progress"]),
    ) {
        let event = event(json!({"type": kind, "status": status, "proposalId": proposal}));
        let holds = render_stop_holds(Some(&stopped), &event);
        if kind != "preview" {
            prop_assert!(holds);
        } else {
            prop_assert_eq!(holds, status == "running" && proposal == stopped);
        }
        // Nothing stopped, nothing held.
        prop_assert!(!render_stop_holds(None, &event));
    }
}

fn close(actual: f64, expected: f64, tolerance: f64, what: &str) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{what}: {actual} against {expected}"
    );
}

/// A timeline as kerfd sends one, from the JSON a test writes it in. kerfd says of every
/// track and clip whether it is on; one a test leaves unsaid is on.
fn program(mut timeline: Value) -> Timeline {
    fn on(entry: &mut Value) {
        if entry.get("enabled").is_none() {
            entry["enabled"] = json!(true);
        }
    }
    for track in timeline["tracks"].as_array_mut().into_iter().flatten() {
        on(track);
        for clip in track["clips"].as_array_mut().into_iter().flatten() {
            on(clip);
        }
    }
    serde_json::from_value(timeline).expect("a timeline that reads")
}

/// A clip's props as a timeline holds them, from the JSON a test writes them in.
fn props_of(props: &Value) -> Props {
    serde_json::from_value(props.clone()).expect("props by name")
}

/// kerf-compose's `a_parents_motion_is_where_the_table_says`: each row is a
/// parent's numbers, its picture's size, whether it is fitted, the canvas, and
/// a point that its motion takes somewhere: a point of a clip that fills the
/// canvas and moves with that parent.
#[test]
fn a_parents_motion_is_where_the_compositor_puts_it() {
    let hd = (1920.0, 1080.0);
    let table = [
        (
            json!({"x": -0.25, "y": 0.1}),
            hd,
            false,
            hd,
            (1200.0, 540.0),
            (720.0, 648.0),
        ),
        (
            json!({"rotation": 90}),
            hd,
            false,
            hd,
            (1200.0, 540.0),
            (960.0, 780.0),
        ),
        (
            json!({"scale": 0.5}),
            hd,
            false,
            hd,
            (1200.0, 300.0),
            (1080.0, 420.0),
        ),
        (
            json!({"scale_x": 2, "rotation": 30, "anchor_x": 0.25, "anchor_y": -0.5, "x": 0.1}),
            hd,
            false,
            hd,
            (100.0, 900.0),
            (-1138.948082142, -560.577136594),
        ),
        (
            json!({"crop_l": 0.2, "crop_t": 0.1, "scale": 1.5, "y": -0.2}),
            (1280.0, 720.0),
            true,
            hd,
            (640.0, 200.0),
            (480.0, -186.0),
        ),
        (
            json!({"rotation": 45, "anchor_x": 0.5, "scale": 0.75}),
            (1000.0, 500.0),
            true,
            (1080.0, 1920.0),
            (540.0, 960.0),
            (793.621753619, 673.621753619),
        ),
        (
            json!({"path": "0,0 0.2,0.3 0.5,-0.1", "along": 0.5, "orient": true, "scale": 0.8}),
            hd,
            false,
            hd,
            (1000.0, 500.0),
            (1462.428694397, 793.07977502),
        ),
    ];
    for (props, picture, fit, canvas, from, to) in table {
        let name = props.to_string();
        let parent = if fit {
            json!({"id": "p", "kind": "media", "sourceId": "m", "timelineStart": 0.0, "duration": 2.0, "props": props})
        } else {
            assert_eq!(picture, canvas, "a generator is the canvas's size");
            json!({"id": "p", "kind": "generator", "fx": "solid", "timelineStart": 0.0, "duration": 2.0, "props": props})
        };
        let timeline = program(json!({
            "width": canvas.0 as u32, "height": canvas.1 as u32,
            "sources": [{"id": "m", "width": picture.0 as u32, "height": picture.1 as u32}],
            "tracks": [{"id": "V1", "type": "video", "clips": [
                parent,
                {"id": "c", "kind": "generator", "fx": "solid", "timelineStart": 0.0, "duration": 2.0, "parent": "p"}
            ]}]
        }));
        let moved = placement(&timeline, "c", 0.0).expect("placed").picture;
        let at = moved.apply((from.0 / canvas.0, from.1 / canvas.1));
        close(at.0, to.0, 1e-6, &name);
        close(at.1, to.1, 1e-6, &name);
    }
}

/// kerf_model's `paths_read_the_table_the_picture_is_held_to`.
#[test]
fn a_motion_path_is_where_kerf_model_says() {
    const WIDE: f64 = 16.0 / 9.0;
    const TALL: f64 = 9.0 / 16.0;
    const CURVED: &str = "0,0 0.2,0.3 0.5,-0.1 0.8,0.2";
    const LONG: &str = "-0.4,0.1 0.1,-0.3 0.2,0.25 0.45,0.05 0.3,-0.2";
    let table: &[(&str, f64, f64, f64, f64, f64)] = &[
        ("0,0 1,0", 1.0, 0.25, 0.25, 0.0, 0.0),
        (CURVED, WIDE, 0.0, 0.0, 0.0, 40.186380),
        (CURVED, WIDE, 0.2, 0.138852744, 0.255491011, 37.182011),
        (CURVED, WIDE, 0.5, 0.377158462, 0.044861162, -46.192624),
        (CURVED, WIDE, 0.8, 0.637278976, -0.006712763, 34.546793),
        (CURVED, WIDE, 1.0, 0.8, 0.2, 29.384498),
        ("0,0 0.01,0 0.02,0 1,0", 1.0, 0.5, 0.499950046, 0.0, 0.0),
        (
            "0,0 0.5,0 0.5,0.5",
            2.0,
            0.5,
            0.381055017,
            -0.061333311,
            0.422966,
        ),
        (
            "0,0 0.5,0 0.5,0.5",
            2.0,
            0.9,
            0.508284207,
            0.348099501,
            99.522964,
        ),
        (LONG, TALL, 0.1, -0.251897404, -0.034195522, -59.751285),
        (LONG, TALL, 0.37, 0.146873937, -0.219570365, 84.473801),
        (LONG, TALL, 0.66, 0.182237509, 0.237851333, 68.262319),
        (LONG, TALL, 0.95, 0.354996038, -0.127356395, -115.521511),
        ("0.3,0.3 0.3,0.3", 1.0, 0.5, 0.3, 0.3, 0.0),
    ];
    for (text, aspect, along, x, y, heading) in table {
        let points = parse_path(text).expect(text);
        let on = MotionPath::new(points, *aspect).at(*along);
        close(on.x, *x, 1e-6, text);
        close(on.y, *y, 1e-6, text);
        close(on.heading, *heading, 1e-3, text);
    }
    for refused in ["", "0,0", "0 0", "0,0 x,1", "0,0 11,0", "0,0 NaN,0"] {
        assert!(parse_path(refused).is_none(), "{refused}");
    }
}

#[test]
fn a_point_added_on_the_curve_lands_between_its_neighbours() {
    let points = parse_path("0,0 0.5,0 0.5,0.5").unwrap();
    let more = with_point_on(&points, 16.0 / 9.0, 1.5);
    assert_eq!(more.len(), 4);
    assert_eq!(
        (more[0], more[1], more[3]),
        (points[0], points[1], points[2])
    );
    let on = MotionPath::new(points, 16.0 / 9.0).curve(1.5);
    assert_eq!(more[2], on);
}

#[test]
fn keyframes_ease_between_their_values() {
    let props = props_of(&json!({
        "scale": 2,
        "x": [
            {"at": 1.0, "value": 0.0, "interp": "linear"},
            {"at": 3.0, "value": 1.0, "interp": "hold"},
            {"at": 4.0, "value": 0.5}
        ]
    }));
    assert_eq!(property_at(&props, "scale", 5.0, 1.0), 2.0);
    assert_eq!(property_at(&props, "missing", 5.0, 0.25), 0.25);
    assert_eq!(property_at(&props, "x", 0.0, 9.0), 0.0);
    assert_eq!(property_at(&props, "x", 2.0, 9.0), 0.5);
    // Held until the next key, then that key's value after it.
    assert_eq!(property_at(&props, "x", 3.5, 9.0), 1.0);
    assert_eq!(property_at(&props, "x", 9.0, 9.0), 0.5);
}

fn timeline() -> Timeline {
    program(json!({
        "width": 1920, "height": 1080,
        "sources": [{"id": "m", "width": 1280, "height": 720}],
        "tracks": [
            {"id": "V1", "type": "video", "clips": [
                {"id": "a", "kind": "media", "sourceId": "m", "timelineStart": 0.0, "duration": 4.0,
                 "durationFrames": 96,
                 "masks": [
                    {"name": "k1", "mode": "add", "rect": [0.1, 0.2, 0.6, 0.8]},
                    {"name": "ring", "mode": "none", "ellipse": [0.5, 0.5, 0.25, 0.3]},
                    {"name": "cut", "mode": "subtract", "points": [[0, 0], [0.5, 1], [1, 0]], "closed": false}
                 ]},
                {"id": "b", "kind": "media", "sourceId": "m", "timelineStart": 4.0, "duration": 2.0,
                 "props": {"scale": 0.5, "x": 0.25, "path": "0,0 0.1,0.1", "along": 1.0}},
                {"id": "deep", "kind": "media", "sourceId": "m", "timelineStart": 6.0, "duration": 2.0,
                 "props": {"three_d": true}},
                {"id": "right", "kind": "media", "sourceId": "m", "timelineStart": 8.0, "duration": 2.0,
                 "durationFrames": 48, "props": {"x": 0.25, "along": 0.5}}
            ]},
            {"id": "A1", "type": "audio", "clips": [
                {"id": "s", "kind": "media", "sourceId": "m", "timelineStart": 0.0, "duration": 4.0}
            ]},
            {"id": "S1", "type": "subtitle", "clips": [
                {"id": "c", "kind": "caption", "timelineStart": 0.0, "duration": 4.0}
            ]}
        ]
    }))
}

#[test]
fn a_fitted_picture_fills_the_canvas_and_a_moved_one_goes_where_it_is_moved() {
    let timeline = timeline();
    assert_eq!(canvas_of(&timeline), (1920.0, 1080.0));
    let fitted = placement(&timeline, "a", 1.0).expect("a picture");
    assert_eq!(fitted.picture.apply((0.0, 0.0)), (0.0, 0.0));
    let corner = fitted.picture.apply((1.0, 1.0));
    close(corner.0, 1920.0, 1e-9, "right");
    close(corner.1, 1080.0, 1e-9, "bottom");
    // Its path's 0, 0 is the middle of the canvas.
    assert_eq!(fitted.path.apply((0.0, 0.0)), (0.5, 0.5));

    // Half the size, a quarter of the width to the right, and at the end of
    // its path a tenth on again either way.
    let moved = placement(&timeline, "b", 5.0).expect("a picture");
    let middle = moved.picture.apply((0.5, 0.5));
    close(middle.0, 1920.0 * (0.5 + 0.25 + 0.1), 1e-6, "across");
    close(middle.1, 1080.0 * (0.5 + 0.1), 1e-6, "down");
    let left = moved.picture.apply((0.0, 0.5));
    close(middle.0 - left.0, 1920.0 / 4.0, 1e-6, "half the width");
    // The path is drawn from where the clip would be without it.
    let start = moved.path.apply((0.0, 0.0));
    close(start.0, 0.75, 1e-9, "path across");
    close(start.1, 0.5, 1e-9, "path down");
    assert_eq!(moved.clip_time, 1.0);

    // What draws no picture has nothing to place.
    for id in ["s", "c", "nowhere"] {
        assert!(placement(&timeline, id, 1.0).is_none(), "{id}");
    }
    // In depth and at rest, the camera sees it as it is flat.
    let deep = placement(&timeline, "deep", 1.0).expect("in depth, at rest");
    let corner = deep.picture.apply((1.0, 1.0));
    close(corner.0, 1920.0, 1e-6, "in depth, right");
    close(corner.1, 1080.0, 1e-6, "in depth, bottom");
}

#[test]
fn a_motion_path_starts_from_the_clip_towards_the_middle_of_the_canvas() {
    let timeline = timeline();
    // In the middle, it goes right, along it over the clip's frames.
    assert_eq!(
        start_path(&timeline, "a", 1.0),
        Some(json!({"op": "set", "clip": "a", "props": {
            "path": "0,0 0.25,0",
            "along": {"keys": [
                {"at": 0, "value": 0.0, "interp": "linear"},
                {"at": 95, "value": 1.0, "interp": "linear"}
            ]}
        }}))
    );
    // Right of the middle it goes left, and keeps how far along it says it is.
    assert_eq!(
        start_path(&timeline, "right", 9.0),
        Some(json!({"op": "set", "clip": "right", "props": {"path": "0,0 -0.25,0"}}))
    );
    // One with a path has its path; what draws no picture has none to start.
    for id in ["b", "s", "c"] {
        assert_eq!(start_path(&timeline, id, 1.0), None, "{id}");
    }
    // One in depth starts its path on the plane it is on.
    let deep = start_path(&timeline, "deep", 7.0).expect("a path in depth");
    assert_eq!(deep["props"]["path"], "0,0 0.25,0");
}

#[test]
fn masks_read_with_their_outlines_and_edit_by_their_handles() {
    let timeline = timeline();
    let clip = &timeline.tracks[0].clips[0];
    let masks = masks_of(clip);
    let names: Vec<_> = masks.iter().map(|mask| mask.name.as_str()).collect();
    assert_eq!(names, ["k1", "ring", "cut"]);
    assert!(!masks[0].path_only() && masks[1].path_only() && !masks[2].path_only());
    assert_eq!(
        masks[2].outline,
        Outline::Points {
            points: vec![(0.0, 0.0), (0.5, 1.0), (1.0, 0.0)],
            closed: false
        }
    );

    // A rectangle's corner dragged past the opposite one keeps that corner.
    let rect = &masks[0].outline;
    assert_eq!(
        rect.with_handle(0, (0.7, 0.9)),
        Outline::Rect([0.6, 0.8, 0.7, 0.9])
    );
    // An ellipse's side changes its radius that way only.
    assert_eq!(
        masks[1].outline.with_handle(1, (0.9, 0.0)),
        Outline::Ellipse([0.5, 0.5, 0.4, 0.3])
    );
    let op = mask_set("a", "k1", &rect.moved_by((0.123456, -0.1)));
    assert_eq!(
        op,
        json!({"op": "mask-set", "clip": "a", "name": "k1", "rect": [0.2235, 0.1, 0.7235, 0.7]})
    );
    let op = mask_set("a", "cut", &masks[2].outline);
    assert_eq!(op["points"], json!([[0.0, 0.0], [0.5, 1.0], [1.0, 0.0]]));
    assert_eq!(op["closed"], json!(false));
}

proptest! {
    #[test]
    fn a_path_written_reads_back_to_four_places(
        points in prop::collection::vec((-12.0f64..12.0, -12.0f64..12.0), 2..8)
    ) {
        let text = path_text(&points);
        let read = parse_path(&text).expect("what path_text writes reads");
        prop_assert_eq!(read.len(), points.len());
        for ((x, y), (rx, ry)) in points.iter().zip(&read) {
            prop_assert!((x.clamp(-10.0, 10.0) - rx).abs() <= 5e-5);
            prop_assert!((y.clamp(-10.0, 10.0) - ry).abs() <= 5e-5);
            prop_assert!(path_holds((*rx, *ry)));
        }
        // Written again, it is the same text.
        prop_assert_eq!(path_text(&read), text);
    }

    #[test]
    fn a_path_goes_from_its_first_point_to_its_last(
        points in prop::collection::vec((-1.0f64..1.0, -1.0f64..1.0), 2..6),
        aspect in 0.4f64..2.5,
    ) {
        let path = MotionPath::new(points.clone(), aspect);
        let first = path.at(0.0);
        let last = path.at(1.0);
        let end = points[points.len() - 1];
        prop_assert!((first.x - points[0].0).abs() < 1e-9 && (first.y - points[0].1).abs() < 1e-9);
        prop_assert!((last.x - end.0).abs() < 1e-6 && (last.y - end.1).abs() < 1e-6);
        prop_assert_eq!(path.samples().len(), (points.len() - 1) * 32 + 1);
        prop_assert_eq!(path.along_of(0), 0.0);
    }
}

#[test]
fn clocks_that_answer_the_skim_leave_the_playhead() {
    let mut kept = Kept::new(0.0);
    kept.show(4.75);
    kept.show(5.25);
    assert_eq!(kept.hear(4.75), Heard::Shown);
    assert_eq!(kept.hear(5.25), Heard::Shown);
    assert_eq!(kept.hear(0.0), Heard::Playhead);
    assert_eq!(kept.playhead(), 0.0);
}

#[test]
fn kerfd_answers_in_order_so_older_times_are_let_go() {
    let mut kept = Kept::new(0.0);
    for time in [1.0, 2.0, 3.0] {
        kept.show(time);
    }
    assert_eq!(kept.hear(2.0), Heard::Shown);
    // Sent before the one answered: never answered after it.
    assert_eq!(kept.hear(1.0), Heard::Elsewhere);
    assert_eq!(kept.hear(3.0), Heard::Shown);
}

#[test]
fn a_key_that_moves_the_playhead_is_kept_from_there() {
    let mut kept = Kept::new(0.0);
    kept.show(4.75);
    let frame = 1.0 / 24.0;
    assert!(kept.holds(0.0));
    assert!(!kept.holds(frame));
    kept.moved_to(frame);
    assert!(kept.holds(frame));
    // A late answer to the skim still does not move it.
    assert_eq!(kept.hear(4.75), Heard::Shown);
    assert_eq!(kept.hear(frame), Heard::Playhead);
}

proptest! {
    #[test]
    fn every_time_shown_is_heard_as_shown_in_order(
        playhead in 0.0f64..60.0,
        times in prop::collection::vec(0.0f64..60.0, 1..40),
    ) {
        let times: Vec<f64> = times
            .into_iter()
            .filter(|time| (time - playhead).abs() > 0.01)
            .collect();
        let mut kept = Kept::new(playhead);
        for time in &times {
            kept.show(*time);
        }
        // kerfd answers the newest of a run of seeks at least.
        if let Some(last) = times.last() {
            prop_assert_eq!(kept.hear(*last), Heard::Shown);
        }
        prop_assert_eq!(kept.hear(playhead), Heard::Playhead);
        prop_assert!(kept.holds(playhead));
        prop_assert_eq!(kept.playhead(), playhead);
    }
}

#[test]
fn the_chosen_point_goes_with_its_place() {
    let before: Vec<Pt> = vec![(0.1, 0.1), (0.5, 0.2), (0.9, 0.8)];
    // A point added ahead of it.
    let after: Vec<Pt> = vec![(0.1, 0.1), (0.3, 0.4), (0.5, 0.2), (0.9, 0.8)];
    assert_eq!(follow_point(&before, 1, &after), Some(2));
    // The point itself gone: another one at its index is not it.
    let fewer: Vec<Pt> = vec![(0.1, 0.1), (0.9, 0.8)];
    assert_eq!(follow_point(&before, 1, &fewer), None);
    assert_eq!(follow_point(&before, 2, &fewer), Some(1));
    // An index the path never had.
    assert_eq!(follow_point(&before, 7, &after), None);
}

#[test]
fn a_clips_path_is_read_from_the_program() {
    let timeline = program(json!({"tracks": [{"type": "video", "clips": [
        {"id": "one", "props": {"path": "0.1,0.2 0.3,0.4"}},
        {"id": "two", "props": {}},
    ]}]}));
    assert_eq!(
        path_of(&timeline, "one"),
        Some(vec![(0.1, 0.2), (0.3, 0.4)])
    );
    assert_eq!(path_of(&timeline, "two"), None);
    assert_eq!(path_of(&timeline, "three"), None);
}

proptest! {
    /// kerfd says a path back as `path=` writes it: each point is still
    /// found where it was.
    #[test]
    fn a_point_is_found_again_in_the_path_as_written(
        points in prop::collection::vec((-2.0f64..2.0, -2.0f64..2.0), 2..12),
        pick in 0usize..12,
    ) {
        let index = pick % points.len();
        let distinct = points.iter().enumerate().all(|(i, a)| {
            points
                .iter()
                .skip(i + 1)
                .all(|b| (a.0 - b.0).hypot(a.1 - b.1) > 0.001)
        });
        prop_assume!(distinct);
        let written = parse_path(&path_text(&points)).expect("a path reads back");
        prop_assert_eq!(follow_point(&points, index, &written), Some(index));
    }
}

/// A 1920 × 1080 picture drawn 960 points wide: half a point a pixel.
fn half() -> Affine {
    Affine::scale(960.0, 540.0)
}

#[test]
fn a_drag_draws_a_rectangle_or_an_ellipse_corner_to_corner() {
    let rect = drawn(false, (0.6, 0.5), (0.2, 0.1), half()).expect("a rectangle");
    assert_eq!(rect, Outline::Rect([0.2, 0.1, 0.6, 0.5]));
    let ellipse = drawn(true, (0.2, 0.1), (0.6, 0.5), half()).expect("an ellipse");
    match ellipse {
        Outline::Ellipse([x, y, rx, ry]) => {
            assert!((x - 0.4).abs() < 1e-12 && (y - 0.3).abs() < 1e-12);
            assert!((rx - 0.2).abs() < 1e-12 && (ry - 0.2).abs() < 1e-12);
        }
        other => panic!("not an ellipse: {other:?}"),
    }
}

#[test]
fn a_click_or_a_line_draws_nothing() {
    // Under four points both across and down: a click, so a hand that
    // shakes as it clicks draws no mask.
    let step = (DRAW_LEAST - 0.5) / 960.0;
    assert_eq!(
        drawn(false, (0.5, 0.5), (0.5 + step, 0.5 + step), half()),
        None
    );
    // Far across but not down at all: no area to hold, which kerfd refuses.
    assert_eq!(drawn(false, (0.1, 0.5), (0.8, 0.5), half()), None);
    assert_eq!(drawn(true, (0.1, 0.5), (0.8, 0.5), half()), None);
    // Far across and a little down: a thin rectangle is still one.
    assert!(drawn(false, (0.1, 0.5), (0.8, 0.502), half()).is_some());
}

#[test]
fn a_new_mask_takes_the_first_name_the_clip_does_not_use() {
    let taken = |names: &[&str]| {
        names
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(new_mask_name(&[]), "k1");
    assert_eq!(new_mask_name(&taken(&["k1", "k2"])), "k3");
    assert_eq!(new_mask_name(&taken(&["k2", "ring"])), "k1");
    assert_eq!(new_mask_name(&taken(&["k1", "k3"])), "k2");
    // Names come from every mask, whatever its outline.
    let clip = clip(json!({"masks": [
        {"name": "k1", "rect": [0, 0, 1, 1]},
        {"name": "moving", "keys": []},
        {"rect": [0, 0, 1, 1]},
    ]}));
    assert_eq!(mask_names(&clip), ["k1", "moving"]);
}

#[test]
fn the_pen_adds_a_closed_or_an_open_outline() {
    let corners = vec![(0.1, 0.2), (0.4, 0.25), (0.3, 0.6)];
    let closed = mask_add(
        "one",
        "k3",
        &Outline::Points {
            points: corners.clone(),
            closed: true,
        },
    );
    assert_eq!(
        closed,
        json!({"op": "mask-add", "clip": "one", "name": "k3",
            "points": [[0.1, 0.2], [0.4, 0.25], [0.3, 0.6]], "closed": true})
    );
    let open = mask_add(
        "one",
        "k4",
        &Outline::Points {
            points: corners[..2].to_vec(),
            closed: false,
        },
    );
    assert_eq!(open["closed"], json!(false));
    assert_eq!(open["points"].as_array().map(Vec::len), Some(2));
}

fn outline() -> impl Strategy<Value = Outline> {
    let unit = -0.5f64..1.5;
    prop_oneof![
        (unit.clone(), unit.clone(), 0.001f64..1.0, 0.001f64..1.0)
            .prop_map(|(l, t, w, h)| Outline::Rect([l, t, l + w, t + h])),
        (unit.clone(), unit.clone(), 0.001f64..1.0, 0.001f64..1.0)
            .prop_map(|(x, y, rx, ry)| Outline::Ellipse([x, y, rx, ry])),
        (
            prop::collection::vec((unit.clone(), unit), 2..8),
            any::<bool>()
        )
            .prop_map(|(points, closed)| Outline::Points { points, closed }),
    ]
}

fn rounded(value: f64) -> f64 {
    (value * 10000.0).round() / 10000.0
}

proptest! {
    /// What is dragged out does not depend on which corner the drag began
    /// at, and lies within the two.
    #[test]
    fn a_drag_is_the_same_from_either_corner(
        a in (-0.5f64..1.5, -0.5f64..1.5),
        b in (-0.5f64..1.5, -0.5f64..1.5),
        ellipse in any::<bool>(),
    ) {
        prop_assert_eq!(dragged(ellipse, a, b), dragged(ellipse, b, a));
        prop_assert_eq!(drawn(ellipse, a, b, half()), drawn(ellipse, b, a, half()));
        let (low_x, high_x) = (a.0.min(b.0), a.0.max(b.0));
        let (low_y, high_y) = (a.1.min(b.1), a.1.max(b.1));
        match dragged(ellipse, a, b) {
            Outline::Rect([l, t, r, b]) => {
                prop_assert!(l == low_x && r == high_x && t == low_y && b == high_y);
            }
            Outline::Ellipse([x, y, rx, ry]) => {
                prop_assert!((x - rx - low_x).abs() < 1e-9 && (x + rx - high_x).abs() < 1e-9);
                prop_assert!((y - ry - low_y).abs() < 1e-9 && (y + ry - high_y).abs() < 1e-9);
            }
            other => prop_assert!(false, "{other:?}"),
        }
    }

    /// A drawn rectangle or ellipse holds an area as the document keeps it
    /// (four places), which is what kerfd asks of a mask.
    #[test]
    fn what_is_drawn_holds_an_area(
        a in (-0.5f64..1.5, -0.5f64..1.5),
        b in (-0.5f64..1.5, -0.5f64..1.5),
        ellipse in any::<bool>(),
    ) {
        if let Some(outline) = drawn(ellipse, a, b, half()) {
            let op = mask_add("one", "k1", &outline);
            match outline {
                Outline::Rect(_) => {
                    let rect: Vec<f64> = op["rect"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
                    prop_assert!(rect[2] > rect[0] && rect[3] > rect[1], "{rect:?}");
                }
                Outline::Ellipse(_) => {
                    let ellipse: Vec<f64> = op["ellipse"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
                    prop_assert!(ellipse[2] > 0.0 && ellipse[3] > 0.0, "{ellipse:?}");
                }
                Outline::Points { .. } => prop_assert!(false),
            }
        }
    }

    /// The edit that adds a mask reads back, as the snapshot carries it, as
    /// the outline drawn to four places, under the name given.
    #[test]
    fn an_added_mask_reads_back_as_drawn(outline in outline(), number in 1u32..50) {
        let name = format!("k{number}");
        let op = mask_add("one", &name, &outline);
        prop_assert_eq!(&op["op"], &json!("mask-add"));
        prop_assert_eq!(&op["clip"], &json!("one"));
        let shown = masks_of(&clip(json!({"masks": [op]})));
        prop_assert_eq!(shown.len(), 1);
        prop_assert_eq!(&shown[0].name, &name);
        let expected = match outline {
            Outline::Rect(rect) => Outline::Rect(rect.map(rounded)),
            Outline::Ellipse(ellipse) => Outline::Ellipse(ellipse.map(rounded)),
            Outline::Points { points, closed } => Outline::Points {
                points: points.iter().map(|(x, y)| (rounded(*x), rounded(*y))).collect(),
                closed,
            },
        };
        prop_assert_eq!(&shown[0].outline, &expected);
    }

    /// A new mask's name is never one the clip has, and is the first free.
    #[test]
    fn a_new_name_is_free_and_the_first(taken in prop::collection::vec(1u32..12, 0..10)) {
        let taken: Vec<String> = taken.iter().map(|n| format!("k{n}")).collect();
        let name = new_mask_name(&taken);
        prop_assert!(!taken.contains(&name));
        let number: u32 = name[1..].parse().unwrap();
        for lower in 1..number {
            let lower_name = format!("k{lower}");
            prop_assert!(taken.contains(&lower_name));
        }
    }

    /// The making's line reads the same whatever its case or the words after
    /// its first.
    #[test]
    fn a_making_line_reads_by_its_first_word(ahead in 0u32..20, seconds in 0u64..100_000) {
        prop_assert_eq!(
            chip::phase(&format!("WAITING for a slot, {ahead} ahead, {seconds}s")),
            chip::Phase::Waiting { ahead: Some(ahead) }
        );
        prop_assert_eq!(chip::phase(&format!("running {seconds}s")), chip::Phase::Running);
        let clock = chip::elapsed(seconds);
        let parts: Vec<u64> = clock.split(':').map(|part| part.parse().unwrap()).collect();
        let back = parts.iter().fold(0, |sum, part| sum * 60 + part);
        prop_assert_eq!(back, seconds);
    }

    /// The making's line is whatever its program printed, in any script:
    /// the chip reads it without cutting a character, and the words after
    /// its first do not change how it stands.
    #[test]
    fn a_making_line_in_any_words_is_read_whole(line in any::<String>(), seconds in 0u64..100_000) {
        let phase = chip::phase(&line);
        let shown = chip::makings(&[("a".to_owned(), line.clone(), seconds)]);
        let shown = shown.unwrap_or_default();
        prop_assert!(shown.starts_with("Making a · "), "{shown}");
        if !phase.queued() {
            prop_assert_eq!(shown, format!("Making a · {}", chip::elapsed(seconds)));
        }
        prop_assert_eq!(chip::phase(&format!("running {line}")), chip::Phase::Running);
        prop_assert_eq!(chip::phase(&format!("Asked {line}")), chip::Phase::Asked);
    }
}

#[test]
fn a_making_line_in_another_script_says_its_clock() {
    // Each would cut a character at the end of "asked" or "waiting".
    for line in [
        "Génération de la vidéo 40%",
        "Генерация видео",
        "動画を生成中 40%",
        "aské",
        "é",
        "madeé",
    ] {
        assert_eq!(chip::phase(line), chip::Phase::Other, "{line}");
        assert_eq!(
            chip::makings(&[("a".to_owned(), line.to_owned(), 4)]).as_deref(),
            Some("Making a · 0:04"),
            "{line}"
        );
    }
    assert_eq!(chip::phase("asked…"), chip::Phase::Asked);
    assert_eq!(chip::phase("rendering 40% — vidéo"), chip::Phase::Rendering);
}

#[test]
fn the_chip_names_the_making_and_says_how_it_stands() {
    let making = |name: &str, line: &str, seconds: u64| (name.to_owned(), line.to_owned(), seconds);
    assert_eq!(chip::makings(&[]), None);
    assert_eq!(
        chip::makings(&[making("Harbour", "running 12s", 65)]).as_deref(),
        Some("Making Harbour · 1:05")
    );
    // The one making, ahead of one waiting its turn; the other counted.
    assert_eq!(
        chip::makings(&[
            making("Boat", "waiting, 2 ahead", 3),
            making("Harbour", "rendering 40%", 3700),
        ])
        .as_deref(),
        Some("Making Harbour · 1:01:40 +1")
    );
    // All waiting: the first, queued, with how many are ahead.
    assert_eq!(
        chip::makings(&[
            making("Boat", "waiting, 2 ahead", 3),
            making("Dock", "asked", 1)
        ])
        .as_deref(),
        Some("Making Boat · queued, 2 ahead +1")
    );
    assert_eq!(
        chip::makings(&[making("Dock", "asked", 1)]).as_deref(),
        Some("Making Dock · queued")
    );
    assert_eq!(chip::phase("asked to make it"), chip::Phase::Asked);
    assert_eq!(chip::phase("made 31s"), chip::Phase::Made);
    assert_eq!(chip::phase("askedx"), chip::Phase::Other);
    assert_eq!(chip::stem("harbour.take2.mp4"), "harbour.take2");
    assert_eq!(chip::stem(".hidden"), ".hidden");
}

#[test]
fn the_preview_card_says_what_renders() {
    assert_eq!(hud::title(2), "Rendering preview · v2");
    assert_eq!(hud::title(0), "Rendering preview");
    let moved = ClipChange {
        clip: "c1".into(),
        name: "Logo reveal".into(),
        moved: true,
        old_start: 20.0,
        new_start: 26.5,
        ..ClipChange::default()
    };
    let removed = ClipChange {
        clip: "c2".into(),
        removed: true,
        ..ClipChange::default()
    };
    assert_eq!(
        hud::detail(&[moved.clone(), removed.clone()], "", "", 24.0),
        "Logo reveal → 00:00:26:12 · 2 changes"
    );
    assert_eq!(
        hud::detail(&[removed], "", "", 24.0),
        "c2 removed · 1 change"
    );
    assert_eq!(
        hud::detail(&[], "\n  Tighten the open\nmore", "Rendering", 24.0),
        "Tighten the open"
    );
    assert_eq!(
        hud::detail(&[], "", "  Rendering   frames ", 24.0),
        "Rendering frames"
    );
    assert_eq!(hud::percent(0.416), "42%");
    assert_eq!(hud::percent(1.7), "100%");
}

fn check(findings: Value) -> Vec<Finding> {
    match event(json!({"type": "check", "status": "done", "findings": findings})) {
        Event::Check(Check::Done { findings, .. }) => findings,
        other => panic!("{other:?} is not a finished check"),
    }
}

#[test]
fn the_overlap_box_is_the_finding_the_playhead_is_on() {
    let overlap = json!({"code": "text.overlap", "severity": "warning", "message": "",
        "at": 1.0, "duration": 2.0, "rect": {"x": 0.3, "y": 0.8, "w": 0.4, "h": 0.1},
        "value": 59.0, "unit": "px"});
    let other = json!({"code": "text.title_safe", "at": 0.0, "duration": 10.0,
        "rect": {"x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0}});
    let flat = json!({"code": "text.overlap", "at": 0.0, "duration": 10.0,
        "rect": {"x": 0.1, "y": 0.1, "w": 0.0, "h": 0.2}});
    let event = check(json!([other, flat, overlap]));
    let found = Overlap {
        rect: [0.3, 0.8, 0.4, 0.1],
        tag: "59 px".into(),
    };
    assert_eq!(overlap_at(&event, 1.5, 24.0), Some(found.clone()));
    // Half a frame either side is still on it; a frame past is not.
    assert_eq!(
        overlap_at(&event, 1.0 - 0.4 / 24.0, 24.0),
        Some(found.clone())
    );
    assert_eq!(overlap_at(&event, 3.0 + 0.4 / 24.0, 24.0), Some(found));
    assert_eq!(overlap_at(&event, 3.0 + 1.0 / 24.0, 24.0), None);
    assert_eq!(overlap_at(&event, 0.5, 24.0), None);
    // A finding with no time is about every frame; one with no value has no tag.
    let timeless = check(json!([{"code": "text.overlap",
        "rect": {"x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4}, "value": 12.5}]));
    assert_eq!(
        overlap_at(&timeless, 99.0, 25.0),
        Some(Overlap {
            rect: [0.1, 0.2, 0.3, 0.4],
            tag: "12.5".into()
        })
    );
    let bare =
        check(json!([{"code": "text.overlap", "rect": {"x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4}}]));
    assert_eq!(
        overlap_at(&bare, 0.0, 25.0).map(|found| found.tag),
        Some(String::new())
    );
    assert_eq!(overlap_at(&check(json!([])), 0.0, 25.0), None);
}

#[test]
fn the_zoom_draws_the_frame_at_its_own_pixels_centred() {
    assert_eq!(ZOOMS.map(zoom_words), ["Fit", "50%", "100%", "200%"]);
    let card = Bounds::new(point(px(100.0), px(50.0)), size(px(800.0), px(450.0)));
    // Fit, or no frame size: the picture itself.
    assert_eq!(zoomed(card, (1920, 1080), 0.0, 2.0), card);
    assert_eq!(zoomed(card, (0, 0), 1.0, 2.0), card);
    // 100% on a display of two device pixels a point: 960 × 540 points.
    let shown = zoomed(card, (1920, 1080), 1.0, 2.0);
    assert_eq!(shown.size, size(px(960.0), px(540.0)));
    assert_eq!(shown.center(), card.center());
    // 50% on one device pixel a point.
    let shown = zoomed(card, (1920, 1080), 0.5, 1.0);
    assert_eq!(shown.size, size(px(960.0), px(540.0)));
    assert_eq!(shown.center(), card.center());
}

#[test]
fn area_downsampling_keeps_thin_strokes_even_and_preserves_uniform_colors() {
    // Thin 1-pixel horizontal white strokes every 3 rows (like fine text
    // strokes in a 1080p video) downscaled 3:1: linear-light area averaging
    // keeps every row evenly lit instead of dropping/doubling strokes.
    let (sw, sh) = (90u32, 99u32);
    let mut rgba = vec![0u8; (sw * sh * 4) as usize];
    for y in 0..sh {
        let level = if y % 3 == 0 { 255u8 } else { 0u8 };
        for x in 0..sw {
            let at = ((y * sw + x) * 4) as usize;
            rgba[at] = level;
            rgba[at + 1] = level;
            rgba[at + 2] = level;
            rgba[at + 3] = 255;
        }
    }
    let bgra = resample_bgra(&rgba, sw, sh, 30, 33).expect("downsampled");
    let rows: Vec<u8> = (0..33usize).map(|y| bgra[(y * 30 + 15) * 4]).collect();
    let min = *rows.iter().min().unwrap();
    let max = *rows.iter().max().unwrap();
    assert_eq!(
        min, max,
        "even 3:1 strokes must not beat across rows: {rows:?}"
    );
    // 1/3 luminance in linear light encodes to ~156 sRGB (not 85 in sRGB).
    assert!(
        (150..=162).contains(&min),
        "expected linear-light 1/3 brightness (~156), got {min}"
    );

    // Every sRGB code value 0..=255 round-trips bit-exact through downscaling,
    // and RGBA channels land in BGRA order.
    for value in 0..=255u8 {
        let mut solid = Vec::with_capacity(6 * 6 * 4);
        for _ in 0..36 {
            solid.extend_from_slice(&[value, 255 - value, value / 2, 255]);
        }
        let out = resample_bgra(&solid, 6, 6, 3, 3).expect("solid");
        assert_eq!(
            &out[0..4],
            &[value / 2, 255 - value, value, 255],
            "value {value}"
        );
    }
}

proptest! {
    #[test]
    fn fitted_size_preserves_aspect_without_upscaling(
        sw in 16u32..3840,
        sh in 16u32..2160,
        mw in 16u32..3840,
        mh in 16u32..2160,
    ) {
        let (w, h) = fitted_size((sw, sh), (mw, mh));
        prop_assert!(w >= 1 && h >= 1);
        prop_assert!(w <= sw && h <= sh, "never upscales: ({w},{h}) > ({sw},{sh})");
        prop_assert!(w <= mw && h <= mh, "fits max: ({w},{h}) > ({mw},{mh})");
        if sw <= mw && sh <= mh {
            prop_assert_eq!((w, h), (sw, sh));
        }
    }

    #[test]
    fn snap_bounds_aligns_origin_and_size_to_device_pixels(
        x in -100.0f32..1600.0,
        y in -100.0f32..1000.0,
        w in 0.1f32..1600.0,
        h in 0.1f32..1000.0,
        scale in prop::sample::select(vec![1.0f32, 1.5, 2.0, 3.0]),
    ) {
        let snapped = snap_bounds(Bounds::new(point(px(x), px(y)), size(px(w), px(h))), scale);
        for coord in [
            f32::from(snapped.origin.x),
            f32::from(snapped.origin.y),
            f32::from(snapped.size.width),
            f32::from(snapped.size.height),
        ] {
            let dev = coord * scale;
            prop_assert!((dev - dev.round()).abs() < 1e-3, "{coord} * {scale} = {dev}");
        }
        prop_assert!(f32::from(snapped.size.width) * scale >= 1.0 - 1e-3);
        prop_assert!(f32::from(snapped.size.height) * scale >= 1.0 - 1e-3);
    }
}

#[test]
fn a_square_or_near_square_picture_is_framed_and_captioned_as_a_phone() {
    assert!(!wide(9.0 / 16.0));
    assert!(!wide(1.0));
    assert!(!wide(1.19));
    assert!(wide(WIDE_FROM));
    assert!(wide(16.0 / 9.0));
    assert_eq!(WIDE_FROM, 1.2);
}

fn apart(a: Pt, b: Pt) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// A timeline of `canvas`, its clips `c1` (with `props`, `size` its
/// picture: a media fitted to the canvas when `fit`, else a generator the
/// canvas's size), a camera with `camera` and a null `n1` with `rig`, which
/// `c1` names as its parent when it has numbers.
fn scene(camera: Value, rig: Value, props: Value, size: Pt, fit: bool, canvas: Pt) -> Timeline {
    let mut clip = if fit {
        json!({"id": "c1", "kind": "media", "sourceId": "m"})
    } else {
        assert_eq!(size, canvas, "a generator is the canvas's size");
        json!({"id": "c1", "kind": "generator", "fx": "solid"})
    };
    clip["timelineStart"] = json!(0.0);
    clip["duration"] = json!(2.0);
    clip["props"] = props;
    if rig.as_object().is_some_and(|rig| !rig.is_empty()) {
        clip["parent"] = json!("n1");
    }
    // A view says sizes in whole pixels, which the table's are.
    let pixels = |size: f64| {
        assert_eq!(size.fract(), 0.0, "a size in whole pixels");
        size as u32
    };
    program(json!({
        "width": pixels(canvas.0), "height": pixels(canvas.1),
        "sources": [{"id": "m", "width": pixels(size.0), "height": pixels(size.1)}],
        "tracks": [{"id": "V1", "type": "video", "clips": [
            {"id": "cam", "kind": "generator", "fx": "camera", "timelineStart": 0.0, "duration": 2.0, "props": camera},
            {"id": "n1", "kind": "generator", "fx": "null", "timelineStart": 0.0, "duration": 2.0, "props": rig},
            clip
        ]}]
    }))
}

/// One row of [`table`]: a camera, a parent, a clip, its picture's size and
/// whether it is fitted, the canvas; a point of the picture and where on the
/// canvas it lands, or none.
type TableRow = (Value, Value, Value, Pt, bool, Pt, Pt, Option<Pt>);

/// The table the compositor is held to as well, so the editor's overlays
/// land on what they are drawn over.
fn table() -> Vec<TableRow> {
    let wide = (1920.0, 1080.0);
    let path = "0,0 0.2,0.3 0.5,-0.1";
    vec![
        (
            json!({}),
            json!({}),
            json!({"three_d": true}),
            wide,
            false,
            wide,
            (0.25, 0.75),
            Some((480.0, 810.0)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": 1.0}),
            wide,
            false,
            wide,
            (0.0, 0.0),
            Some((404.425304296, 227.489233666)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": -0.5, "x": 0.25, "y": -0.25, "scale": 0.5}),
            wide,
            false,
            wide,
            (1.0, 1.0),
            Some((2469.363321845, 540.0)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "rotate_y": 60.0}),
            wide,
            false,
            wide,
            (0.0, 0.0),
            Some((652.380423425, 193.927976353)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "rotate_y": 60.0}),
            wide,
            false,
            wide,
            (1.0, 1.0),
            Some((2051.824322445, 1768.30236275)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": 0.4, "rotate_x": -35.0, "rotate_y": 20.0, "scale": 0.6, "rotation": 30.0, "x": 0.15}),
            wide,
            false,
            wide,
            (0.1, 0.9),
            Some((813.293244888, 536.56976567)),
        ),
        (
            json!({"x": 0.1, "y": -0.1, "z": -0.2}),
            json!({}),
            json!({"three_d": true, "z": 0.5}),
            wide,
            false,
            wide,
            (0.75, 0.25),
            Some((1150.784280848, 432.683842023)),
        ),
        (
            json!({"pan": 15.0, "tilt": -10.0, "roll": 20.0, "fov": 60.0}),
            json!({}),
            json!({"three_d": true, "rotate_y": -25.0}),
            wide,
            false,
            wide,
            (0.9, 0.1),
            Some((925.135566674, 137.609390156)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "crop_l": 0.2, "crop_t": 0.1, "anchor_x": 0.25, "rotate_y": 30.0}),
            wide,
            false,
            wide,
            (0.6, 0.6),
            Some((932.497292288, 597.735845172)),
        ),
        (
            json!({"tilt": 5.0}),
            json!({}),
            json!({"three_d": true, "rotate_x": 25.0, "scale": 0.75}),
            (1280.0, 720.0),
            true,
            (1080.0, 1920.0),
            (0.2, 0.8),
            Some((300.339390717, 1313.504377609)),
        ),
        (
            json!({}),
            json!({"x": -0.1, "rotation": 20.0}),
            json!({"three_d": true, "z": 0.5, "rotate_y": 30.0, "x": 0.2}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((1083.787134162, 636.289297037)),
        ),
        (
            json!({"pan": 10.0}),
            json!({}),
            json!({"three_d": true, "z": 1.0, "rotate_y": 40.0, "path": path, "along": 0.0}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((698.394625114, 540.0)),
        ),
        (
            json!({"pan": 10.0}),
            json!({}),
            json!({"three_d": true, "z": 1.0, "rotate_y": 40.0, "path": path, "along": 0.5}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((980.39775465, 708.363349572)),
        ),
        (
            json!({"pan": 10.0}),
            json!({}),
            json!({"three_d": true, "z": 1.0, "rotate_y": 40.0, "path": path, "along": 1.0}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((1235.761146107, 480.464694441)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": 0.5, "rotate_y": 40.0, "anchor_x": 0.25, "path": path, "along": 0.25}),
            wide,
            false,
            wide,
            (0.75, 0.5),
            Some((1461.484615779, 736.839478992)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": 0.5, "rotate_y": 40.0, "anchor_x": 0.25, "path": path, "along": 1.0}),
            wide,
            false,
            wide,
            (0.75, 0.5),
            Some((2108.520888367, 446.575181565)),
        ),
        (
            json!({}),
            json!({"x": -0.1, "scale": 0.8}),
            json!({"three_d": true, "z": 0.5, "path": "0,0 0.2,0.3", "along": 1.0}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((1044.45932111, 730.033472497)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "rotate_y": 30.0, "orient": true, "path": path, "along": 0.5}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((1448.468778868, 836.127664149)),
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "z": -5.0}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            None,
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "rotate_y": 90.0}),
            wide,
            false,
            wide,
            (0.75, 0.5),
            None,
        ),
        (
            json!({}),
            json!({}),
            json!({"three_d": true, "x": 0.1, "rotate_y": 90.0}),
            wide,
            false,
            wide,
            (0.75, 0.5),
            Some((1243.825954944, 540.0)),
        ),
        (
            json!({"pan": 80.0}),
            json!({}),
            json!({"three_d": true}),
            wide,
            false,
            wide,
            (0.0, 0.5),
            None,
        ),
        (
            json!({"pan": 80.0}),
            json!({}),
            json!({"three_d": true}),
            wide,
            false,
            wide,
            (1.0, 0.5),
            Some((-636.292895473, 540.0)),
        ),
        (
            json!({}),
            json!({"z": 1.0}),
            json!({"three_d": true}),
            wide,
            false,
            wide,
            (0.0, 0.0),
            Some((404.425304296, 227.489233666)),
        ),
        (
            json!({}),
            json!({"rotate_y": 60.0}),
            json!({"three_d": true}),
            wide,
            false,
            wide,
            (1.0, 1.0),
            Some((2051.824322445, 1768.30236275)),
        ),
        (
            json!({}),
            json!({"x": 0.1, "y": -0.05, "z": 0.3, "rotate_x": -20.0, "rotate_y": 35.0}),
            json!({"three_d": true, "z": 0.2, "rotate_y": 15.0, "x": 0.2, "scale": 0.5}),
            wide,
            false,
            wide,
            (0.25, 0.75),
            Some((1304.251220744, 671.403611257)),
        ),
        (
            json!({"pan": 10.0, "tilt": -5.0}),
            json!({"x": -0.1, "rotation": 20.0, "scale": 0.8, "z": 0.5, "rotate_y": -40.0}),
            json!({"three_d": true, "z": -0.1, "rotate_x": 25.0, "y": 0.15, "scale": 0.6}),
            wide,
            false,
            wide,
            (0.9, 0.2),
            Some((806.73633729, 481.710745385)),
        ),
        (
            json!({}),
            json!({"anchor_x": 0.25, "rotation": 15.0, "rotate_y": 50.0, "z": 0.2}),
            json!({"three_d": true, "x": 0.3}),
            wide,
            false,
            wide,
            (0.5, 0.5),
            Some((1395.719634219, 568.948088124)),
        ),
    ]
}

#[test]
fn clips_in_depth_land_as_the_compositor_draws_them() {
    for (camera, rig, props, size, fit, canvas, from, to) in table() {
        let name = props.to_string();
        let timeline = scene(
            camera.clone(),
            rig.clone(),
            props.clone(),
            size,
            fit,
            canvas,
        );
        let placed = placement(&timeline, "c1", 0.0);
        let picture = placed.map_or(Projective::UNSEEN, |placed| placed.picture);
        let Some(to) = to else {
            assert!(!picture.shows() || !picture.in_sight(from), "{name}");
            continue;
        };
        assert!(picture.in_sight(from), "{name}");
        let at = picture.apply(from);
        assert!(apart(at, to) < 1e-6, "{name}: {at:?} against {to:?}");
        // And back, as a drag reads it.
        let back = picture.point_in_sight(to).expect("seen back");
        assert!(apart(back, from) < 1e-6, "{name}: back at {back:?}");
        let Some(path) = props["path"].as_str().and_then(parse_path) else {
            continue;
        };
        // The clip's anchor is where its path says, wherever along it the
        // clip is now: the path's map takes the point there to the same place.
        let along = props["along"].as_f64().unwrap_or(0.0);
        let on = MotionPath::new(path, canvas.0 / canvas.1).at(along);
        for elsewhere in [0.0, 0.3, 1.0] {
            if props["orient"] == true && elsewhere != along {
                continue;
            }
            let mut moved = props.clone();
            moved["along"] = json!(elsewhere);
            let timeline = scene(camera.clone(), rig.clone(), moved, size, fit, canvas);
            let map = placement(&timeline, "c1", 0.0).expect("placed").path;
            assert!(map.in_sight((on.x, on.y)), "{name} along {elsewhere}");
            let shares = map.apply((on.x, on.y));
            let landed = (shares.0 * canvas.0, shares.1 * canvas.1);
            assert!(
                apart(landed, to) < 1e-6,
                "{name} along {elsewhere}: {landed:?}"
            );
        }
    }
}

#[test]
fn a_plane_that_cannot_be_seen_places_nothing_and_a_flat_clip_stays_flat() {
    let wide = (1920.0, 1080.0);
    let picture_of = |props: Value| {
        placement(
            &scene(json!({}), json!({}), props, wide, false, wide),
            "c1",
            0.0,
        )
        .map_or(Projective::UNSEEN, |placed| placed.picture)
    };
    // Edge on through the camera, and wholly behind it.
    assert!(!picture_of(json!({"three_d": true, "rotate_y": 90.0})).shows());
    assert!(!picture_of(json!({"three_d": true, "rotate_x": 90.0})).shows());
    assert!(!picture_of(json!({"three_d": true, "z": -5.0})).shows());
    // Facing the other way, a clip in depth is mirrored, not gone.
    assert!(picture_of(json!({"three_d": true, "rotate_y": 180.0})).shows());
    // A flat clip keeps its flat map: everything is in sight of it.
    let flat = picture_of(json!({"x": 0.1, "three_d": false}));
    assert!(flat.0.is_affine());
    assert!(flat.in_sight((-100.0, 100.0)));
    // Turned edge on, its path is still on the plane at its depth.
    let turned = scene(
        json!({}),
        json!({}),
        json!({"three_d": true, "rotate_y": 90.0, "path": "0,0 0.5,0"}),
        wide,
        false,
        wide,
    );
    let placed = placement(&turned, "c1", 0.0).expect("its path shows");
    assert!(!placed.picture.shows());
    assert!(placed.path.shows());
    // A path's plane behind the camera has no point in sight.
    let behind = scene(
        json!({}),
        json!({}),
        json!({"three_d": true, "z": -5.0, "path": "0,0 0.5,0"}),
        wide,
        false,
        wide,
    );
    let path = placement(&behind, "c1", 0.0).map_or(Projective::UNSEEN, |placed| placed.path);
    assert!(!path.in_sight((0.0, 0.0)));
    assert!(path.point_in_sight((0.5, 0.5)).is_none());
    // An anchor off the middle leaves the plane by a different amount at
    // each point of a path it faces along: no one map shows that.
    let path_of = |props: Value| {
        placement(
            &scene(json!({}), json!({}), props, wide, false, wide),
            "c1",
            0.0,
        )
        .expect("placed")
        .path
    };
    assert!(!path_of(json!({"three_d": true, "orient": true, "anchor_x": 0.25, "rotate_y": 30.0, "path": "0,0 0.5,0"})).shows());
    assert!(path_of(
        json!({"three_d": true, "orient": true, "anchor_x": 0.25, "path": "0,0 0.5,0"})
    )
    .shows());
    assert!(path_of(
        json!({"three_d": true, "orient": true, "rotate_y": 30.0, "path": "0,0 0.5,0"})
    )
    .shows());
    assert!(path_of(
        json!({"three_d": true, "anchor_x": 0.25, "rotate_y": 30.0, "path": "0,0 0.5,0"})
    )
    .shows());
}

#[test]
fn a_camera_is_the_topmost_showing() {
    let wide = (1920.0, 1080.0);
    let camera = |id: &str, start: f64, fov: f64, enabled: bool| json!({"id": id, "fx": "camera", "timelineStart": start, "duration": 1.0, "enabled": enabled, "props": {"fov": fov}});
    let clip = json!({"id": "c1", "kind": "generator", "fx": "solid", "timelineStart": 0.0, "duration": 4.0, "props": {"three_d": true}});
    let width = |cameras: Value, at: f64| {
        let mut tracks = cameras.as_array().cloned().unwrap_or_default();
        tracks.push(json!({"id": "V9", "type": "video", "clips": [clip.clone()]}));
        let timeline = program(json!({"width": 1920, "height": 1080, "tracks": tracks}));
        let map = placement(&timeline, "c1", at).expect("placed").picture;
        map.apply((1.0, 0.5)).0 - map.apply((0.0, 0.5)).0
    };
    let tracks = json!([
        {"clips": [camera("a", 0.0, 20.0, true), camera("b", 2.0, 80.0, false)]},
        {"clips": [camera("c", 0.0, 40.0, true)]},
        {"enabled": false, "clips": [camera("d", 0.0, 80.0, true)]}
    ]);
    // The upper of the two, not the one on a track turned off: at the
    // resting 40 degrees, the picture is its own size.
    assert!((width(tracks.clone(), 0.5) - wide.0).abs() < 1e-6);
    // Past the end of both, the resting one; one turned off does not show.
    assert!((width(tracks, 2.5) - wide.0).abs() < 1e-6);
    // Alone, a narrower one sees it wider, by the tangents of half of each.
    let narrow = json!([{"clips": [camera("a", 0.0, 20.0, true)]}]);
    let wider = wide.0 * 20f64.to_radians().tan() / 10f64.to_radians().tan();
    assert!((width(narrow.clone(), 0.5) - wider).abs() < 1e-6);
    assert!((width(narrow, 1.5) - wide.0).abs() < 1e-6);
}

#[test]
fn a_camera_goes_with_its_parent_as_a_clip_does() {
    let at = |rig: Value, props: Value, follows: bool| {
        let mut camera = json!({"id": "cam", "kind": "generator", "fx": "camera", "timelineStart": 0.0, "duration": 2.0,
            "props": {"x": 0.15, "y": -0.2, "z": -0.3, "pan": -8.0, "tilt": -10.0, "roll": 4.0, "fov": 50.0}});
        if follows {
            camera["parent"] = json!("rig");
        }
        let timeline = program(
            json!({"width": 1920, "height": 1080, "tracks": [{"id": "V1", "type": "video", "clips": [
                camera,
                // The null is itself on a null that does nothing, so the chain is walked.
                {"id": "rig", "kind": "generator", "fx": "null", "timelineStart": 0.0, "duration": 2.0, "parent": "still", "props": rig},
                {"id": "still", "kind": "generator", "fx": "null", "timelineStart": 0.0, "duration": 2.0, "props": {}},
                {"id": "c1", "kind": "generator", "fx": "solid", "timelineStart": 0.0, "duration": 2.0, "parent": "rig", "props": props}
            ]}]}),
        );
        placement(&timeline, "c1", 0.0).map_or(Projective::UNSEEN, |placed| placed.picture)
    };
    let rows = [
        (
            json!({"x": 0.3, "y": -0.2, "z": 1.5}),
            json!({"three_d": true, "z": 0.8, "rotate_x": -75.0, "rotate_y": 35.0, "scale": 0.5, "x": 0.1}),
        ),
        (
            json!({"rotate_y": 70.0, "z": 0.4}),
            json!({"three_d": true, "z": 0.8, "rotate_y": 35.0, "scale": 0.5, "x": -0.2}),
        ),
        (
            json!({"x": -0.1, "rotate_x": -40.0, "rotate_y": 25.0, "z": -0.3}),
            json!({"three_d": true, "z": 0.5, "rotate_x": 20.0, "scale": 0.5}),
        ),
        (
            json!({"x": 0.2, "rotation": 30.0, "z": 0.5, "rotate_y": -50.0}),
            json!({"three_d": true, "z": 0.8, "scale": 0.5, "y": 0.1}),
        ),
    ];
    for (rig, props) in rows {
        let name = rig.to_string();
        let still = at(json!({}), props.clone(), true);
        let moved = at(rig.clone(), props.clone(), true);
        assert!(still.shows() && moved.shows(), "{name}");
        for corner in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.25, 0.75)] {
            assert!(still.in_sight(corner) && moved.in_sight(corner), "{name}");
            assert!(
                apart(still.apply(corner), moved.apply(corner)) < 1e-6,
                "{name} at {corner:?}"
            );
        }
        // Let go, the camera stays where it was, and the clip has gone.
        let alone = at(rig, props, false);
        assert!(
            !alone.shows() || apart(alone.apply((0.25, 0.75)), still.apply((0.25, 0.75))) > 1.0,
            "{name}"
        );
    }
}

const FACING: &str = "0,0 0.2,0.3 0.5,-0.1";

fn facing(props: Value) -> Timeline {
    scene(
        json!({}),
        json!({}),
        props,
        (1920.0, 1080.0),
        false,
        (1920.0, 1080.0),
    )
}

#[test]
fn a_path_facing_along_itself_is_drawn_place_by_place() {
    let props = json!({"three_d": true, "orient": true, "anchor_x": 0.25, "rotate_y": 30.0, "z": 0.2, "path": FACING});
    let timeline = facing(props.clone());
    let placed = placement(&timeline, "c1", 0.0).expect("placed");
    assert!(!placed.path.shows(), "no one map shows it");
    let curve = sampled(&timeline, "c1", 0.0, None).expect("sampled");
    assert_eq!(curve.places.len(), SAMPLED_STEPS + 1);
    assert!(curve.places.iter().all(Option::is_some));
    let landed = |step: usize| {
        let (x, y) = curve.places[step].expect("in sight");
        (x * 1920.0, y * 1080.0)
    };
    // Where the compositor puts the anchor half way along, and at the end.
    assert!(apart(landed(SAMPLED_STEPS / 2), (1869.824956407, 835.685078047)) < 1e-6);
    assert!(apart(landed(SAMPLED_STEPS), (2326.408450295, 433.723742822)) < 1e-6);
    // Its points are where the anchor is at each: the ends are the curve's.
    assert_eq!(curve.handles.len(), 3);
    assert!(apart(curve.handles[0].unwrap(), curve.places[0].unwrap()) < 1e-9);
    assert!(
        apart(
            curve.handles[2].unwrap(),
            curve.places[SAMPLED_STEPS].unwrap()
        ) < 1e-9
    );
    // Where the clip is now: its `along`, 0 when it says none.
    assert_eq!(curve.now, curve.places[0]);
    // A flat path, or one a map shows, is not sampled.
    let shown = facing(json!({"three_d": true, "orient": true, "rotate_y": 30.0, "path": FACING}));
    assert!(sampled(&shown, "c1", 0.0, None).is_none());
    // All of it behind the camera shows none.
    let mut behind = props;
    behind["z"] = json!(-5.0);
    let behind = facing(behind);
    assert!(sampled(&behind, "c1", 0.0, None).is_none());
    assert!(placement(&behind, "c1", 0.0).is_none());
}

#[test]
fn a_path_facing_along_itself_is_dragged_by_solving_for_its_point() {
    let points: Vec<Pt> = vec![(0.0, 0.0), (0.2, 0.3), (0.5, -0.1)];
    for props in [
        json!({"three_d": true, "orient": true, "anchor_x": 0.25, "rotate_y": 30.0, "z": 0.2, "path": FACING}),
        json!({"three_d": true, "orient": true, "anchor_x": -0.3, "anchor_y": 0.2, "rotate_x": -25.0, "rotate_y": 40.0, "scale": 0.6, "path": FACING}),
    ] {
        let timeline = facing(props.clone());
        let from = sampled(&timeline, "c1", 0.0, Some(&points))
            .expect("sampled")
            .handles;
        for (index, start) in from.iter().enumerate() {
            let start = start.expect("in sight");
            for by in [(0.03, 0.05), (-0.1, 0.02), (0.2, -0.15)] {
                let wanted = (start.0 + by.0, start.1 + by.1);
                let point = sampled_point_for(&timeline, "c1", 0.0, &points, index, wanted)
                    .unwrap_or_else(|| panic!("{props} point {index} to {wanted:?}"));
                let mut moved = points.clone();
                moved[index] = point;
                // Exactly, as far as a double says it.
                let exact = sampled(&timeline, "c1", 0.0, Some(&moved)).expect("sampled");
                assert!(apart(exact.handles[index].unwrap(), wanted) < 1e-6);
                // Through what the document says of it: under a third of a pixel off.
                let written = parse_path(&path_text(&moved)).expect("written");
                let landed = sampled(&timeline, "c1", 0.0, Some(&written))
                    .expect("sampled")
                    .handles[index]
                    .unwrap();
                let off = ((landed.0 - wanted.0) * 1920.0).hypot((landed.1 - wanted.1) * 1080.0);
                assert!(off < 0.3, "point {index} off by {off} pixels");
                // What it lands on is the curve the clip goes along.
                let nearest = exact
                    .places
                    .iter()
                    .flatten()
                    .map(|place| apart(*place, wanted))
                    .fold(f64::MAX, f64::min);
                assert!(nearest < 0.02);
            }
        }
    }
    // Behind the camera there is no such point to find.
    let held = facing(
        json!({"three_d": true, "orient": true, "anchor_x": 0.25, "rotate_y": 30.0, "z": -5.0, "path": FACING}),
    );
    assert!(sampled_point_for(&held, "c1", 0.0, &points, 1, (0.5, 0.5)).is_none());
}

proptest! {
    /// Whatever a clip in depth turns or how far back it is, a point of it
    /// in sight is seen back where it is (as a drag reads the picture).
    #[test]
    fn a_point_in_depth_is_read_back_where_it_is(
        pitch in -70.0f64..70.0,
        yaw in -70.0f64..70.0,
        z in -0.4f64..2.0,
        scale in 0.2f64..1.5,
        x in -0.4f64..0.4,
        point in (0.0f64..1.0, 0.0f64..1.0),
    ) {
        let props = json!({"three_d": true, "rotate_x": pitch, "rotate_y": yaw, "z": z, "scale": scale, "x": x});
        let timeline = facing(props);
        let Some(placed) = placement(&timeline, "c1", 0.0) else {
            return Ok(());
        };
        let map = placed.picture;
        prop_assume!(map.shows() && map.in_sight(point));
        let seen = map.apply(point);
        let back = map.point_in_sight(seen).expect("seen back");
        prop_assert!(apart(back, point) < 1e-6, "{point:?} came back at {back:?}");
    }

    /// A flat clip's map is the flat one, whatever it is: nothing is out of
    /// sight of it and a point comes back exactly where it was.
    #[test]
    fn a_flat_clip_is_seen_flat(
        scale in 0.2f64..2.0,
        rotation in -180.0f64..180.0,
        x in -0.5f64..0.5,
        point in (-1.0f64..2.0, -1.0f64..2.0),
    ) {
        let timeline = facing(json!({"scale": scale, "rotation": rotation, "x": x}));
        let map = placement(&timeline, "c1", 0.0).expect("placed").picture;
        prop_assert!(map.in_sight(point));
        let back = map.point_in_sight(map.apply(point)).expect("back");
        prop_assert!(apart(back, point) < 1e-6);
    }
}

// ------------------------------------------- what the picture's clicks take

/// The path of `text`, which the tests write well.
fn path(text: &str) -> Vec<Pt> {
    parse_path(text).expect("a path")
}

#[test]
fn a_picture_out_of_sight_takes_no_mask_and_a_path_out_of_sight_is_none() {
    let placed = |props: Value| placement(&facing(props), "c1", 0.0);
    let two = path("0,0 0.5,0");
    // Behind the camera: its path's map still folds nothing, so the clip is
    // placed, but neither its masks nor any of its path can be seen, so a
    // click on the picture plays rather than take hold of what is not seen.
    let behind = placed(json!({"three_d": true, "z": -2.0, "path": "0,0 0.5,0"}))
        .expect("placed by its path's map");
    assert!(behind.path.shows());
    assert!(!behind.masks_seen());
    assert!(!behind.path_seen(&two));
    // Edge on: its masks cannot be seen, its path on the plane can.
    let edge_on =
        placed(json!({"three_d": true, "rotate_y": 90.0, "path": "0,0 0.5,0"})).expect("placed");
    assert!(!edge_on.masks_seen());
    assert!(edge_on.path_seen(&two));
    // Facing the camera, flat or in depth, both are seen.
    for props in [
        json!({}),
        json!({"three_d": true, "z": 0.5, "rotate_y": 30.0}),
    ] {
        let seen = placed(props).expect("placed");
        assert!(seen.masks_seen());
        assert!(seen.path_seen(&two));
    }
    // A path no one map shows is not seen through it: it is sampled.
    let facing_along = placed(
        json!({"three_d": true, "orient": true, "anchor_x": 0.25, "rotate_y": 30.0, "path": FACING}),
    )
    .expect("placed");
    assert!(!facing_along.path_seen(&path(FACING)));
}

proptest! {
    /// However far behind the camera a clip in depth is, and however a
    /// path on it runs, nothing of it takes a click; turned a little, its
    /// picture is still all behind.
    #[test]
    fn nothing_behind_the_camera_is_seen(
        z in -50.0f64..-3.0,
        yaw in -60.0f64..60.0,
        points in proptest::collection::vec((-1.0f64..2.0, -1.0f64..2.0), 2..6),
    ) {
        let timeline = facing(json!({"three_d": true, "z": z, "rotate_y": yaw}));
        if let Some(placed) = placement(&timeline, "c1", 0.0) {
            prop_assert!(!placed.masks_seen());
            prop_assert!(!placed.path_seen(&points));
        }
    }

    /// A flat clip's masks and any path on it are always seen.
    #[test]
    fn a_flat_clip_is_always_seen(
        scale in 0.2f64..2.0,
        rotation in -180.0f64..180.0,
        x in -0.5f64..0.5,
        points in proptest::collection::vec((-1.0f64..2.0, -1.0f64..2.0), 2..6),
    ) {
        let timeline = facing(json!({"scale": scale, "rotation": rotation, "x": x}));
        let placed = placement(&timeline, "c1", 0.0).expect("placed");
        prop_assert!(placed.masks_seen());
        prop_assert!(placed.path_seen(&points));
    }
}

// ------------------------------------------------------------ the chip

/// A making begun at `begun()` with `line`. The chip is read some seconds
/// later (`at`), counted forward from when it began, so that no clock has
/// to go back before the machine's own clock began (Windows counts from boot).
fn making(take: u32, line: &str) -> Making {
    Making {
        take,
        line: line.to_owned(),
        since: begun(),
    }
}

fn begun() -> Instant {
    static BEGUN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BEGUN.get_or_init(Instant::now)
}

fn at(seconds: u64) -> Instant {
    begun() + Duration::from_secs(seconds)
}

#[test]
fn the_chip_follows_a_making_in_its_own_words() {
    assert_eq!(chip::following(&[]), None);
    // Before its steps have said anything.
    let begun =
        chip::following_at(&[("Harbour".to_owned(), making(2, ""))], at(3)).expect("a chip");
    assert_eq!(begun.said, "Making take 2 of Harbour from its steps…");
    assert_eq!(begun.stands, "0:03");
    assert_eq!(begun.tip, "Making take 2 of Harbour from its steps… · 0:03");
    // Then what the step last said, and its clock.
    let going = chip::following_at(
        &[("Harbour".to_owned(), making(2, "  rendering 40%  "))],
        at(65),
    )
    .expect("a chip");
    assert_eq!(going.said, "Making Harbour: rendering 40%");
    assert_eq!(going.stands, "1:05");
    // The one making goes ahead of one waiting its turn, whose words are in
    // the tip under it; the others are counted after the clock.
    let both = chip::following_at(
        &[
            ("Boat".to_owned(), making(1, "waiting, 2 ahead")),
            ("Harbour".to_owned(), making(3, "running 12s")),
        ],
        at(3700),
    )
    .expect("a chip");
    assert_eq!(both.said, "Making Harbour: running 12s");
    assert_eq!(both.stands, "1:01:40 +1");
    assert_eq!(
        both.tip,
        "Making Harbour: running 12s · 1:01:40\nMaking Boat: waiting, 2 ahead · queued, 2 ahead"
    );
    // All waiting: the first, queued.
    let waiting =
        chip::following_at(&[("Dock".to_owned(), making(1, "asked"))], at(1)).expect("a chip");
    assert_eq!(waiting.said, "Making Dock: asked");
    assert_eq!(waiting.stands, "queued");
}

#[test]
fn a_making_read_before_it_began_says_no_time() {
    // As the window can read a clock a hair before the making's own.
    let later = Making {
        take: 1,
        line: "running".to_owned(),
        since: at(10),
    };
    let chip = chip::following_at(&[("Dock".to_owned(), later)], at(0)).expect("a chip");
    assert_eq!(chip.stands, "0:00");
}

proptest! {
    /// Whatever a making's program prints, the chip says it whole (its
    /// tip too), and its clock or how it waits is said after it, never cut.
    #[test]
    fn the_chip_says_any_line_whole(line in any::<String>(), take in 1u32..20, seconds in 0u64..100_000) {
        let said = chip::following_at(&[("m4".to_owned(), making(take, &line))], at(seconds)).expect("a chip");
        let status = kerf_editor::store::making_status("m4", &making(take, &line));
        prop_assert_eq!(&said.said, &status);
        prop_assert!(said.tip.starts_with(&status));
        prop_assert!(said.tip.ends_with(&said.stands));
    }
}

fn clip_value(id: &str, start: f64) -> Value {
    json!({"id": id, "mediaId": "m", "timelineStart": start, "duration": 2.0,
        "sourceIn": 0.0, "sourceOut": 2.0})
}

/// A state whose program has clips (or none), with a proposal waiting
/// (or not).
fn state(program_has_clips: bool, proposal_waits: bool) -> EditorState {
    let program = if program_has_clips {
        json!({"fps": 24.0, "tracks": [{"id": "V1", "type": "video", "clips": [clip_value("a", 0.0)]}]})
    } else {
        json!({"fps": 24.0, "tracks": [{"id": "V1", "type": "video", "clips": []}]})
    };
    let proposed = json!({"fps": 24.0, "tracks": [{"id": "V1", "type": "video", "clips": [clip_value("b", 0.0)]}]});
    let mut snapshot = json!({"timeline": program, "revision": 3});
    if proposal_waits {
        snapshot["proposalTimeline"] = proposed;
        snapshot["proposals"] = json!([{"proposalId": "p1", "status": "pending", "version": 1}]);
    }
    let mut state = EditorState::default();
    state.apply(&event(json!({"type": "state", "snapshot": snapshot})));
    state
}

#[test]
fn a_proposal_waiting_over_a_program_leaves_the_picture_the_program_s() {
    // Nothing waits: the program shows.
    assert!(shows_program(&state(true, false), true));
    // A proposal waits over a program with clips: kerfd still plays the
    // document, so its clips can still be drawn on.
    assert!(shows_program(&state(true, true), true));
    // A first cut proposed on an empty program stands in for it.
    assert!(!shows_program(&state(false, true), false));
}

#[test]
fn a_proposal_s_preview_stands_in_while_it_renders_or_shows() {
    for status in ["running", "ready", "live"] {
        let mut shown = state(true, true);
        shown.apply(&event(
            json!({"type": "preview", "status": status, "proposalId": "p1"}),
        ));
        assert!(!shows_program(&shown, true), "{status}");
        // The program's own preview is the program.
        let mut own = state(true, false);
        own.apply(&event(json!({"type": "preview", "status": status})));
        assert!(shows_program(&own, true), "{status}, the program's");
    }
    // A render that ended unshown leaves the program.
    for status in ["stopped", "exited", "failed", "required"] {
        let mut ended = state(true, true);
        ended.apply(&event(
            json!({"type": "preview", "status": status, "proposalId": "p1"}),
        ));
        assert!(shows_program(&ended, true), "{status}");
    }
}

proptest! {
    #[test]
    fn the_program_shows_unless_a_first_cut_or_a_proposal_s_preview_stands_in(
        has_clips in any::<bool>(),
        waits in any::<bool>(),
        status in prop::sample::select(vec![
            "", "running", "ready", "live", "required", "unavailable", "stopped", "exited", "failed",
        ]),
        of_proposal in any::<bool>(),
    ) {
        let mut state = state(has_clips, waits);
        if !status.is_empty() {
            let mut event = json!({"type": "preview", "status": status});
            if of_proposal {
                event["proposalId"] = json!("p1");
            }
            state.apply(&crate::support::event(event.clone()));
        }
        let cut = waits && !has_clips;
        let preview = !status.is_empty()
            && of_proposal
            && matches!(status, "running" | "ready" | "live");
        prop_assert_eq!(shows_program(&state, has_clips), !cut && !preview);
    }
}

// ------------------------------------------------------------ Focus Region

fn clip(json: Value) -> Clip {
    serde_json::from_value(json).unwrap()
}

proptest! {
    #[test]
    fn a_box_dragged_is_inside_the_frame_either_way_round(
        a in (-0.5f64..1.5, -0.5f64..1.5),
        b in (-0.5f64..1.5, -0.5f64..1.5),
    ) {
        let region = Region::between(a, b);
        prop_assert_eq!(region, Region::between(b, a));
        prop_assert!(region.x >= 0.0 && region.y >= 0.0);
        prop_assert!(region.x + region.width <= 1.0 + 1e-12);
        prop_assert!(region.y + region.height <= 1.0 + 1e-12);
    }

    #[test]
    fn a_crop_reads_back_as_its_box(
        x in 0.0f64..0.9, y in 0.0f64..0.9, w in 0.05f64..1.0, h in 0.05f64..1.0,
    ) {
        let region = Region { x, y, width: w.min(1.0 - x), height: h.min(1.0 - y) };
        let back = crop_box(&crop_props(Some(region))).unwrap();
        prop_assert!((back.x - region.x).abs() < 1e-9 && (back.y - region.y).abs() < 1e-9);
        prop_assert!((back.width - region.width).abs() < 1e-9);
        prop_assert!((back.height - region.height).abs() < 1e-9);
    }
}

#[test]
fn focusing_splits_the_clip_round_the_range_and_crops_the_middle() {
    let region = Region {
        x: 0.25,
        y: 0.25,
        width: 0.5,
        height: 0.5,
    };
    let old = Some(Region {
        x: 0.1,
        y: 0.0,
        width: 0.8,
        height: 1.0,
    });
    let (ops, focused) = focus_ops("one", (0, 96), (24, 72), region, &[], old, "7");
    assert_eq!(focused, "one-focus-7");
    assert_eq!(
        ops[0],
        json!({"op": "split", "clip": "one", "at": 24, "tail": "one-focus-7"})
    );
    assert_eq!(ops[1]["op"], "set");
    assert_eq!(ops[1]["clip"], "one-focus-7");
    assert_eq!(ops[1]["props"]["crop_l"], 0.25);
    assert_eq!(
        ops[2],
        json!({"op": "split", "clip": "one-focus-7", "at": 72, "tail": "one-after-7"})
    );
    // After the range, the crop it had.
    assert_eq!(ops[3]["clip"], "one-after-7");
    assert_eq!(ops[3]["props"]["crop_l"], 0.1);
    // The whole clip: no split, the clip itself cropped.
    let (ops, focused) = focus_ops("one", (0, 96), (0, 96), region, &[], None, "7");
    assert_eq!(focused, "one");
    assert_eq!(ops.len(), 1);
}

#[test]
fn a_followed_subject_is_a_part_a_step() {
    let region = Region {
        x: 0.2,
        y: 0.2,
        width: 0.3,
        height: 0.3,
    };
    let moved = Region { x: 0.3, ..region };
    let tracked = [(0, region), (24, moved), (200, moved)];
    let (ops, focused) = focus_ops("one", (0, 96), (0, 96), region, &tracked, None, "s");
    // The step past the range is not split off.
    assert_eq!(focused, "one-track-1-s");
    assert_eq!(ops.len(), 3);
    assert_eq!(
        ops[1],
        json!({"op": "split", "clip": "one", "at": 24, "tail": "one-track-1-s"})
    );
    assert_eq!(ops[2]["props"]["crop_l"], 0.3);
}

#[test]
fn a_scene_cut_inside_the_range_is_where_the_box_ends() {
    // Media seconds 0..4 play at 2..6 of the program.
    let clip =
        clip(json!({"id": "one", "timelineStart": 2.0, "duration": 4.0, "in": 0.0, "out": 4.0}));
    assert_eq!(first_cut(&[1.5, 3.0], &clip, 2.0, 6.0, 24.0), Some(3.5));
    // Outside the range, or on its ends, none.
    assert_eq!(first_cut(&[0.0, 3.99], &clip, 2.0, 6.0, 24.0), None);
    assert_eq!(first_cut(&[], &clip, 2.0, 6.0, 24.0), None);
    // A clip played twice as fast reaches its cuts sooner.
    let fast = clip_twice();
    assert_eq!(first_cut(&[4.0], &fast, 0.0, 4.0, 24.0), Some(2.0));
}

fn clip_twice() -> Clip {
    clip(
        json!({"id": "fast", "timelineStart": 0.0, "duration": 4.0, "in": 0.0, "out": 8.0, "speed": 2.0, "speedRatio": "2"}),
    )
}

#[test]
fn times_are_typed_as_seconds_frames_or_timecode() {
    assert_eq!(typed_time("1.500 s", 24.0), Some(1.5));
    assert_eq!(typed_time("2", 24.0), Some(2.0));
    assert_eq!(typed_time("48f", 24.0), Some(2.0));
    assert_eq!(typed_time("00:00:01:12", 24.0), Some(1.5));
    assert_eq!(typed_time("soon", 24.0), None);
    assert_eq!(typed_time(&shown_time(3.25), 24.0), Some(3.25));
}

/// Grey frames of a bright square on a dark ground, at `(x, y)` in each.
fn frames_of(places: &[(usize, usize)]) -> Vec<u8> {
    let (width, height) = TRACK_SIZE;
    let mut frames = Vec::new();
    for (x, y) in places {
        let mut frame = vec![20u8; width * height];
        for row in 0..20 {
            for column in 0..20 {
                // A pattern inside, so the square is not flat.
                frame[(y + row) * width + x + column] = if (row / 4 + column / 4) % 2 == 0 {
                    230
                } else {
                    120
                };
            }
        }
        frames.extend(frame);
    }
    frames
}

#[test]
fn a_subject_that_moves_is_followed_and_a_flat_box_is_not() {
    let (width, height) = TRACK_SIZE;
    let seed = Region {
        x: 40.0 / width as f64,
        y: 30.0 / height as f64,
        width: 20.0 / width as f64,
        height: 20.0 / height as f64,
    };
    let frames = frames_of(&[(40, 30), (44, 31), (49, 33), (55, 34)]);
    let tracked = track_region(&frames, TRACK_SIZE, seed, (0.0, 10.0), 24.0).unwrap();
    assert_eq!(tracked.reliable_end, 10.0);
    // The start, then each frame it moved in (two a second: 12 frames apart).
    let frames_at: Vec<i64> = tracked.boxes.iter().map(|(frame, _)| *frame).collect();
    assert_eq!(frames_at, [0, 12, 24, 36]);
    let last = tracked.boxes.last().unwrap().1;
    assert!((last.x * width as f64 - 55.0).abs() < 1.0, "{last:?}");
    assert!((last.y * height as f64 - 34.0).abs() < 1.0, "{last:?}");
    // A box with nothing in it cannot be followed; nor one frame.
    let flat = Region {
        x: 0.7,
        y: 0.7,
        width: 0.2,
        height: 0.2,
    };
    assert_eq!(
        track_region(&frames, TRACK_SIZE, flat, (0.0, 10.0), 24.0),
        None
    );
    assert_eq!(
        track_region(&frames_of(&[(40, 30)]), TRACK_SIZE, seed, (0.0, 10.0), 24.0),
        None
    );
    // Gone, it is lost where it went.
    let mut gone = frames_of(&[(40, 30), (42, 30)]);
    gone.extend(vec![20u8; width * height]);
    let lost = track_region(&gone, TRACK_SIZE, seed, (0.0, 10.0), 24.0).unwrap();
    assert_eq!(lost.reliable_end, 1.0);
}

// ------------------------------------------------------------ the picture

#[test]
fn the_transport_runs_from_start_to_end_and_says_why_it_cannot() {
    let ids: Vec<&str> = TRANSPORT.iter().map(|(id, _, _)| *id).collect();
    assert_eq!(
        ids,
        [
            "playback.goToStart",
            "playback.previousFrame",
            "playback.toggle",
            "playback.nextFrame",
            "playback.goToEnd"
        ]
    );
    assert_eq!(transport_tip("Go to start", None), "Go to start");
    assert_eq!(
        transport_tip("Go to end", Some("Not connected")),
        "Go to end · Not connected"
    );
}

#[test]
fn the_chip_says_cutting_only_while_kerf_builds_a_first_cut() {
    assert!(kerf_cutting(true, false, true));
    // Looking at clips there already, or with nothing proposed: looking.
    assert!(!kerf_cutting(true, true, true));
    assert!(!kerf_cutting(true, false, false));
    assert!(!kerf_cutting(false, false, true));
}

fn raw_timeline(value: Value) -> Timeline {
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_poster_stands_in_for_the_topmost_footage_at_the_playhead() {
    let cut = raw_timeline(json!({"tracks": [
        {"id": "V1", "type": "video", "clips": [
            {"id": "one", "timelineStart": 0.0, "duration": 4.0, "sourceId": "a"},
            {"id": "two", "timelineStart": 4.0, "duration": 3.0, "sourceId": "b"}]},
        {"id": "V2", "type": "video", "clips": [
            {"id": "title", "timelineStart": 1.0, "duration": 2.0},
            {"id": "over", "timelineStart": 5.0, "duration": 1.0, "sourceId": "c"}]},
        {"id": "A1", "type": "audio", "clips": [
            {"id": "sound", "timelineStart": 0.0, "duration": 7.0, "sourceId": "s"}]}
    ]}));
    // A title has no media of its own: the footage under it.
    assert_eq!(poster_source(&cut, 1.5).as_deref(), Some("a"));
    assert_eq!(poster_source(&cut, 5.5).as_deref(), Some("c"));
    assert_eq!(poster_source(&cut, 4.5).as_deref(), Some("b"));
    // Past the end, the first footage.
    assert_eq!(poster_source(&cut, 30.0).as_deref(), Some("a"));
    assert_eq!(
        poster_source(&raw_timeline(json!({"tracks": []})), 0.0),
        None
    );
}

#[test]
fn a_cut_built_shows_each_clip_as_it_is_placed() {
    let cut = raw_timeline(json!({"tracks": [
        {"id": "V1", "type": "video", "clips": [
            {"id": "late", "timelineStart": 3.0, "duration": 1.0, "sourceId": "b"},
            {"id": "early", "timelineStart": 0.0, "duration": 3.0, "sourceId": "a"}]}
    ]}));
    let mut seen = HashSet::new();
    assert_eq!(
        placed_clips(&seen, &cut),
        [
            ("early".to_owned(), "a".to_owned()),
            ("late".to_owned(), "b".to_owned())
        ]
    );
    seen.insert("early".to_owned());
    assert_eq!(
        placed_clips(&seen, &cut),
        [("late".to_owned(), "b".to_owned())]
    );
}

proptest! {
    #[test]
    fn base64_reads_back_what_was_written(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |n, (at, byte)| n | u32::from(*byte) << (16 - 8 * at));
            for at in 0..4 {
                if at <= chunk.len() {
                    text.push(TABLE[(n >> (18 - 6 * at) & 63) as usize] as char);
                } else {
                    text.push('=');
                }
            }
        }
        prop_assert_eq!(base64_decode(&text), Some(bytes));
    }
}

// ------------------------------------------------------------ Focus Region's frame

#[test]
fn focus_region_needs_a_frame_of_the_clips_media() {
    let footage = clip(
        json!({"id": "a", "timelineStart": 10.0, "duration": 4.0, "in": 2.0, "out": 6.0, "sourceRate": "24"}),
    );
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("a.mov");
    std::fs::write(&file, b"not much").unwrap();
    // The frame at program second 11 is the media's at its second 3, its 72nd, which FFmpeg
    // gives when asked for half a frame before it.
    let (read, seconds) = readable_frame(Some(file.clone()), &footage, 11.0).unwrap();
    assert_eq!(read, file);
    assert!((seconds - 71.5 / 24.0).abs() < 1e-9);
    // A thirtieth of a second on, part of the way through that frame of the media, it is
    // still that frame: FFmpeg asked for the very moment would give the frame after.
    let (_, later) = readable_frame(Some(file.clone()), &footage, 11.0 + 1.0 / 30.0).unwrap();
    assert!((later - 71.5 / 24.0).abs() < 1e-9);
    // A title or a solid has no media; a file gone cannot be read.
    assert_eq!(readable_frame(None, &footage, 11.0), Err(NO_FRAME));
    assert_eq!(
        readable_frame(Some(folder.path().join("gone.mov")), &footage, 11.0),
        Err(NO_FRAME)
    );
    let title = clip(json!({"id": "t", "timelineStart": 0.0, "duration": 2.0}));
    assert_eq!(readable_frame(Some(file), &title, 1.0), Err(NO_FRAME));
}

#[test]
fn ffmpeg_is_looked_for_where_kerfd_looks() {
    // The order it is looked for in is kerf_engine's (its own tests hold
    // it); the editor runs the very one kerfd finds.
    assert_eq!(
        ffmpeg_bin(),
        std::path::Path::new(kerf_bridge::ffmpeg_bin())
    );
}

// ------------------------------------------------------------ the picture standing in, the transport

#[test]
fn the_cuts_render_coming_releases_the_poster_standing_in() {
    let preview = |status: &str, proposal: &str| {
        event(json!({"type": "preview", "status": status, "proposalId": proposal}))
    };
    assert!(!releases_cover(&preview("running", "p2"), Some("p2")));
    assert!(releases_cover(&preview("ready", "p2"), Some("p2")));
    assert!(releases_cover(&preview("failed", "p2"), Some("p2")));
    // A render of a version before it, or with no cut being built: not yet.
    assert!(!releases_cover(&preview("ready", "p1"), Some("p2")));
    assert!(!releases_cover(&preview("ready", "p2"), None));
    assert!(!releases_cover(
        &event(json!({"type": "render", "status": "complete", "proposalId": "p2"})),
        Some("p2")
    ));
}

#[test]
fn the_transport_says_play_waits_for_a_preview() {
    let gone = transport_reasons(&json!({"connected": false}));
    assert_eq!(gone.len(), TRANSPORT.len());
    let connected = transport_reasons(&json!({"connected": true}));
    assert!(connected.is_empty(), "{connected:?}");
    let required = transport_reasons(&json!({"connected": true, "previewRequired": true}));
    assert_eq!(required.len(), 1);
    assert_eq!(
        required.get("playback.toggle").map(String::as_str),
        Some("Render a preview to play this timeline")
    );
}

// --------------------------------------------------------------- the preview

fn proposals() -> Snapshot {
    Snapshot::from_value(&json!({
        "timeline": {"fps": 24.0, "tracks": []},
        "proposals": [
            {"proposalId": "p3", "status": "pending", "version": 3,
             "versions": [{"version": 1, "proposalId": "p1"}, {"version": 2, "proposalId": "p2"},
                          {"version": 3, "proposalId": "p3"}]},
            {"proposalId": "q", "status": "pending", "version": 1}
        ]
    }))
}

#[test]
fn the_preview_chip_names_the_version_that_plays() {
    let snapshot = proposals();
    let proposals = &snapshot.proposals;
    assert_eq!(previewed_version(proposals, "p2"), Some(2));
    assert_eq!(previewed_version(proposals, "p3"), Some(3));
    // A proposal with no versions listed: its own.
    assert_eq!(previewed_version(proposals, "q"), Some(1));
    assert_eq!(previewed_version(proposals, "gone"), None);
    assert_eq!(preview_chip_words(Some(2)), "Previewing proposal v2");
    assert_eq!(preview_chip_words(None), "Previewing proposal");
}

#[test]
fn a_preview_to_render_says_why() {
    let required = |message: Option<&str>| Preview {
        status: "required".into(),
        message: message.map(str::to_owned),
        ..Preview::default()
    };
    assert_eq!(
        required(Some("Blur needs a render")).reason().as_deref(),
        Some("Blur needs a render")
    );
    // With no reason given, it still says a render is needed.
    assert_eq!(
        required(None).reason().as_deref(),
        Some("Rendered preview required")
    );
    assert_eq!(
        required(Some("  ")).reason().as_deref(),
        Some("Rendered preview required")
    );
    let ready = Preview {
        status: "ready".into(),
        ..Preview::default()
    };
    assert_eq!(ready.reason(), None);
}

/// A proposal previewed live whose shown side needs a render keeps Before|After and Exit
/// preview, and Render preview renders the side shown: the program for Before, the proposal
/// for After.
#[test]
fn a_live_preview_that_needs_a_render_keeps_its_sides_and_renders_the_side_shown() {
    let mut state = EditorState::default();
    state.apply(&event(
        json!({"type": "preview", "status": "live", "proposalId": "p1", "side": "proposed"}),
    ));
    state.apply(&event(
        json!({"type": "preview", "status": "required", "proposalId": "p1",
        "side": "committed", "message": "Blur needs a render"}),
    ));
    let before = preview_offer(&state.preview, false);
    assert_eq!(before.render.as_deref(), Some("Blur needs a render"));
    assert_eq!(before.renders, None, "Before renders the program");
    assert_eq!(before.sides, Some(PreviewSide::Committed));
    assert!(before.exit);

    state.apply(&event(
        json!({"type": "preview", "status": "unavailable", "proposalId": "p1",
        "side": "proposed", "message": "Nothing to show"}),
    ));
    let after = preview_offer(&state.preview, false);
    assert_eq!(after.unavailable.as_deref(), Some("Nothing to show"));
    assert_eq!(after.sides, Some(PreviewSide::Proposed));
    assert!(after.exit);

    state.apply(&event(
        json!({"type": "preview", "status": "required", "proposalId": "p1",
        "side": "proposed"}),
    ));
    let after = preview_offer(&state.preview, false);
    assert_eq!(
        after.renders.as_deref(),
        Some("p1"),
        "After renders the proposal"
    );
    assert_eq!(after.sides, Some(PreviewSide::Proposed));

    // The program needing a render, no proposal previewed: Render preview alone, of the program.
    state.apply(&event(
        json!({"type": "preview", "status": "exited", "proposalId": "p1"}),
    ));
    state.apply(&event(json!({"type": "preview", "status": "required"})));
    assert_eq!(
        preview_offer(&state.preview, false),
        PreviewOffer {
            render: Some("Rendered preview required".to_owned()),
            ..PreviewOffer::default()
        }
    );
}

#[test]
fn neural_preview_state_transitions_and_transport_labels() {
    let mut state = EditorState::default();
    assert!(!state.neural.active);
    assert!(!state.neural.still);
    assert_eq!(neural_button_label(&state.neural), "Neural");
    assert_eq!(neural_decode_label(state.neural.fast()), "Crisp");
    assert_eq!(neural_frame_mode_label(state.neural.still), "Clip");
    assert_eq!(neural_lookdev_button_label(&state.neural), "Look");
    assert!(neural_button_tip(&state.neural).contains("click to enable"));

    // Rendering in Still + Fast (surrogate) mode with custom lookdev prompt & reference.
    let change = state.apply(&event(json!({
        "type": "neural_preview",
        "active": true,
        "status": "rendering",
        "still": true,
        "prompt": "cyberpunk neon Tokyo rain street",
        "reference": "refs/mood.png",
        "decodeMode": "surrogate",
        "model": "wan-vace"
    })));
    assert_eq!(change, Change::Preview);
    assert!(state.neural.active);
    assert!(state.neural.still);
    assert!(state.neural.rendering());
    assert!(state.neural.fast());
    assert!(state.neural.has_custom_look());
    assert_eq!(neural_button_label(&state.neural), "Neural…");
    assert_eq!(neural_decode_label(state.neural.fast()), "Fast");
    assert_eq!(neural_frame_mode_label(state.neural.still), "Still");
    assert_eq!(neural_lookdev_button_label(&state.neural), "Still •");
    assert!(neural_button_tip(&state.neural).contains("Still, Fast"));

    // Ready after warm sub-second MI250 still render.
    let change = state.apply(&event(json!({
        "type": "neural_preview",
        "active": true,
        "status": "ready",
        "still": true,
        "prompt": "cyberpunk neon Tokyo rain street",
        "reference": "refs/mood.png",
        "elapsedMs": 285.4,
        "warmStarted": true,
        "decodeMode": "surrogate",
        "model": "wan-vace"
    })));
    assert_eq!(change, Change::Preview);
    assert!(state.neural.active);
    assert!(state.neural.still);
    assert!(!state.neural.rendering());
    assert_eq!(neural_button_label(&state.neural), "Neural · 0.3s");
    let ready_tip = neural_button_tip(&state.neural);
    assert!(ready_tip.contains("wan-vace"), "{ready_tip}");
    assert!(ready_tip.contains("Still, warm, Fast"), "{ready_tip}");
    assert!(
        ready_tip.contains("cyberpunk neon Tokyo rain street"),
        "{ready_tip}"
    );

    // Disconnecting kerfd resets active neural preview cleanly.
    state.apply(&event(json!({
        "type": "connection",
        "status": "disconnected",
        "message": "lost"
    })));
    assert!(!state.neural.active);
    assert_eq!(state.neural.status, "off");

    // Error event surfaces message in tooltip and in-place preview notice.
    state.apply(&event(json!({
        "type": "neural_preview",
        "active": false,
        "status": "error",
        "message": "no generation endpoint"
    })));
    assert!(!state.neural.active);
    assert!(neural_button_tip(&state.neural).contains("no generation endpoint"));
    assert!(state
        .notices
        .iter()
        .any(|notice| notice.error && notice.text.contains("no generation endpoint")));
}

#[test]
fn viewer_pass_selector_state_and_labels() {
    let mut state = EditorState::default();
    assert!(state.neural.bg_preserve);
    assert_eq!(viewer_pass_button_label(&state.viewer_pass), "Pass");
    assert_eq!(viewer_pass_label(&state.viewer_pass), "Picture");

    for (wire, expected_label) in [
        ("clay", "Clay"),
        ("depth", "Depth"),
        ("normals", "Normals"),
        ("ids", "IDs"),
        ("motion", "Motion"),
    ] {
        let change = state.apply(&event(json!({
            "type": "viewer_pass",
            "pass": wire
        })));
        assert_eq!(change, Change::Preview);
        assert_eq!(state.viewer_pass, wire);
        assert_eq!(viewer_pass_label(&state.viewer_pass), expected_label);
        assert_eq!(viewer_pass_button_label(&state.viewer_pass), expected_label);
    }

    // Returning to `picture` collapses the transport chip back to compact "Pass".
    state.apply(&event(json!({
        "type": "viewer_pass",
        "pass": "picture"
    })));
    assert_eq!(viewer_pass_button_label(&state.viewer_pass), "Pass");

    // `bgPreserve: false` propagates from wire event into `state.neural.bg_preserve`.
    state.apply(&event(json!({
        "type": "neural_preview",
        "active": true,
        "status": "ready",
        "still": true,
        "bgPreserve": false
    })));
    assert!(!state.neural.bg_preserve);
}

#[test]
fn three_d_gizmo_projection_jacobian_drag_and_fit_3d_state() {
    use kerf_editor::model::TimelineShow;

    // 1. Build a timeline with a 3D `gen=mesh` clip seen through a panned & tilted 3D camera.
    let timeline = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [
            {
                "id": "V1",
                "kind": "video",
                "enabled": true,
                "clips": [
                    {
                        "id": "cam1",
                        "kind": "generator",
                        "fx": "camera",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 5.0,
                        "props": {
                            "pan": 18.0,
                            "tilt": -12.0,
                            "fov": 42.0
                        }
                    },
                    {
                        "id": "m1",
                        "kind": "generator",
                        "fx": "mesh",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 5.0,
                        "props": {
                            "x": 0.12,
                            "y": -0.05,
                            "z": 2.4,
                            "rotate_y": 15.0,
                            "scale": 1.0
                        }
                    },
                    {
                        "id": "flat1",
                        "kind": "generator",
                        "fx": "solid",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 5.0,
                        "props": {}
                    }
                ]
            }
        ]
    }));

    // Non-mesh clip produces no 3D gizmo; active `gen=mesh` clip projects cleanly.
    assert!(gizmo_for_clip(&timeline, "flat1", 0.5, None).is_none());
    let gizmo = gizmo_for_clip(&timeline, "m1", 0.5, None).expect("3D gizmo for mesh clip");
    assert!(gizmo.yaw_ring.len() >= 16);

    let picture = Bounds::new(point(px(100.0), px(50.0)), size(px(800.0), px(450.0)));
    let to_win = |p: Pt| (100.0 + p.0 * 800.0, 50.0 + p.1 * 450.0);
    let o = to_win(gizmo.origin);
    let tx = to_win(gizmo.tip_x);
    let ty = to_win(gizmo.tip_y);
    let tz = to_win(gizmo.tip_z);

    // Hit testing resolves every handle distinctly and ignores empty corner space.
    assert_eq!(hit_gizmo(&gizmo, picture, o), Some(GizmoHandle::Center));
    assert_eq!(hit_gizmo(&gizmo, picture, tx), Some(GizmoHandle::AxisX));
    assert_eq!(hit_gizmo(&gizmo, picture, ty), Some(GizmoHandle::AxisY));
    assert_eq!(hit_gizmo(&gizmo, picture, tz), Some(GizmoHandle::AxisZ));
    assert_eq!(hit_gizmo(&gizmo, picture, (105.0, 55.0)), None);

    // Exact Moore-Penrose perspective Jacobian invariant: dragging each axis handle from `origin`
    // directly to its projected tip recovers the exact world parameter step (`step_x`, `-step_y`,
    // `step_z`) even under a panned & tilted 3D camera!
    let moved_x = apply_gizmo_drag(&gizmo, picture, GizmoHandle::AxisX, gizmo.pose, o, tx);
    assert!(
        (moved_x.x - (gizmo.pose.x + gizmo.step_x)).abs() < 1e-4,
        "AxisX Jacobian mismatch: got {}, expected {}",
        moved_x.x,
        gizmo.pose.x + gizmo.step_x
    );
    let moved_y = apply_gizmo_drag(&gizmo, picture, GizmoHandle::AxisY, gizmo.pose, o, ty);
    assert!(
        (moved_y.y - (gizmo.pose.y - gizmo.step_y)).abs() < 1e-4,
        "AxisY Jacobian mismatch: got {}, expected {}",
        moved_y.y,
        gizmo.pose.y - gizmo.step_y
    );
    let moved_z = apply_gizmo_drag(&gizmo, picture, GizmoHandle::AxisZ, gizmo.pose, o, tz);
    assert!(
        (moved_z.z - (gizmo.pose.z + gizmo.step_z)).abs() < 1e-4,
        "AxisZ Jacobian mismatch: got {}, expected {}",
        moved_z.z,
        gizmo.pose.z + gizmo.step_z
    );

    // Minimal atomic edit op contains ONLY the dragged property, and HUD readout formats cleanly.
    let op_x = gizmo_edit_op("m1", GizmoHandle::AxisX, gizmo.pose, moved_x).expect("edit op");
    assert_eq!(op_x["op"], "set");
    assert_eq!(op_x["clip"], "m1");
    assert!(op_x["props"].get("x").is_some());
    assert!(op_x["props"].get("y").is_none());
    assert!(gizmo_readout(GizmoHandle::AxisX, moved_x).starts_with("X "));

    // 2. Fit 3D button labels & EditorState transitions (`running` -> `ready` -> `error`).
    let mut state = EditorState::default();
    assert_eq!(fit_3d_button_label(state.fit_3d.running), "Fit 3D");
    state.apply(&event(json!({
        "type": "fit_3d",
        "status": "running",
        "clip": "v1"
    })));
    assert!(state.fit_3d.running);
    assert_eq!(fit_3d_button_label(state.fit_3d.running), "Fit 3D…");

    state.apply(&event(json!({
        "type": "fit_3d",
        "status": "ready",
        "clip": "v1",
        "meshClip": "m3d1",
        "meanIou": 0.86
    })));
    assert!(!state.fit_3d.running);
    assert_eq!(state.fit_3d.mesh_clip.as_deref(), Some("m3d1"));
    assert!(state
        .notices
        .iter()
        .any(|n| !n.error && n.text.contains("m3d1") && n.text.contains("0.86")));

    // 3. Fit 3D shape picker options & Track Cam state transitions (`running` -> `ready` -> `error`).
    assert_eq!(FIT_3D_SHAPES.len(), 5);
    assert_eq!(fit_3d_shape_label("box"), "Box");
    assert_eq!(fit_3d_shape_label("human"), "Human");
    assert_eq!(fit_3d_shape_label("car"), "Car");
    assert_eq!(fit_3d_shape_label("unknown"), "Box");
    assert_eq!(track_camera_button_label(false), "Track Cam");
    assert_eq!(track_camera_button_label(true), "Track Cam…");

    state.apply(&event(json!({
        "type": "track_camera",
        "status": "running"
    })));
    assert!(state.track_camera.running);
    assert_eq!(
        track_camera_button_label(state.track_camera.running),
        "Track Cam…"
    );

    state.apply(&event(json!({
        "type": "track_camera",
        "status": "ready",
        "cameraClip": "cam1",
        "regime": "pure_rotation",
        "fovDeg": 40.0,
        "keyframes": 12,
        "meanReprojPx": 0.24
    })));
    assert!(!state.track_camera.running);
    assert_eq!(
        state.track_camera.camera_clips.first().map(String::as_str),
        Some("cam1")
    );
    assert_eq!(state.track_camera.regime.as_deref(), Some("pure_rotation"));
    assert_eq!(state.track_camera.mean_reproj_px, Some(0.24));
    assert!(state
        .notices
        .iter()
        .any(|n| !n.error && n.text.contains("cam1") && n.text.contains("0.24 px")));

    state.apply(&event(json!({
        "type": "track_camera",
        "status": "error",
        "message": "no corners"
    })));
    assert!(!state.track_camera.running);
    assert!(state
        .notices
        .iter()
        .any(|n| n.error && n.text.contains("no corners")));
}

#[test]
fn three_d_gizmo_edit_op_preserves_existing_keyframes_on_drag() {
    use kerf_editor::model::TimelineShow;

    let timeline = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [
            {
                "id": "V1",
                "kind": "video",
                "enabled": true,
                "clips": [
                    {
                        "id": "m1",
                        "kind": "generator",
                        "fx": "mesh",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 2.0,
                        "props": {
                            "x": [
                                {"frame": 0, "at": 0.0, "value": -0.2, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": 0.4, "interp": "ease"}
                            ],
                            "y": 0.1,
                            "z": 2.0
                        }
                    }
                ]
            }
        ]
    }));
    let clip = &timeline.tracks[0].clips[0];
    let gizmo = gizmo_for_clip(&timeline, "m1", 0.5, None).expect("gizmo");
    let moved = kerf_editor::stage::GizmoPose {
        x: 0.25,
        ..gizmo.pose
    };
    let op = gizmo_edit_op_for_clip(clip, 12, GizmoHandle::AxisX, gizmo.pose, moved)
        .expect("keyed edit op");
    let keys = op["props"]["x"]["keys"]
        .as_array()
        .expect("drag on animated x preserves keyframes array");
    assert_eq!(keys.len(), 3);
    assert_eq!(keys[0]["at"], 0);
    assert_eq!(keys[1]["at"], 12);
    assert_eq!(keys[1]["value"], 0.25);
    assert_eq!(keys[2]["at"], 48);

    // Dragging an unkeyed property (`y`) still emits a compact scalar.
    let moved_y = kerf_editor::stage::GizmoPose {
        y: -0.15,
        ..gizmo.pose
    };
    let op_y = gizmo_edit_op_for_clip(clip, 12, GizmoHandle::AxisY, gizmo.pose, moved_y)
        .expect("scalar edit op");
    assert_eq!(op_y["props"]["y"], -0.15);
}

#[test]
fn transport_vu_meter_and_volume_step_helpers_behave_accurately() {
    use kerf_editor::stage::{meter_bar_fill, next_volume_step, volume_button_label};

    assert_eq!(meter_bar_fill(-60.0), 0.0);
    assert_eq!(meter_bar_fill(-90.0), 0.0);
    assert_eq!(meter_bar_fill(f64::NEG_INFINITY), 0.0);
    assert!((meter_bar_fill(-30.0) - 0.5).abs() < 1e-4);
    assert_eq!(meter_bar_fill(0.0), 1.0);
    assert_eq!(meter_bar_fill(3.0), 1.0);

    assert_eq!(volume_button_label(1.0, false), "100%");
    assert_eq!(volume_button_label(0.5, false), "50%");
    assert_eq!(volume_button_label(0.75, true), "Muted");
    assert_eq!(volume_button_label(0.0, false), "Muted");

    assert_eq!(next_volume_step(1.0), 0.75);
    assert_eq!(next_volume_step(0.75), 0.5);
    assert_eq!(next_volume_step(0.5), 0.25);
    assert_eq!(next_volume_step(0.25), 1.0);
}

#[test]
fn finish_scopes_bin_sdr_and_16bit_hdr_pq_signals() {
    use editor_finish::finish::{compute_scope_traces, SCOPE_BINS, SCOPE_COLS, VECTORSCOPE_DIM};

    // 8-bit SDR solid pure red (255, 0, 0, 255) -> BT.709 Y = 0.2126, positive Cr, negative Cb.
    let mut sdr = Vec::with_capacity(8 * 4 * 4);
    for _ in 0..(8 * 4) {
        sdr.extend_from_slice(&[255, 0, 0, 255]);
    }
    let sdr_traces = compute_scope_traces(&sdr, 8, 4, false, None);
    assert_eq!(sdr_traces.samples, 32);
    assert!((sdr_traces.mean_luma - 0.2126).abs() < 0.01);
    assert_eq!(sdr_traces.peak_nits, None);
    assert_eq!(sdr_traces.luma.len(), SCOPE_COLS * SCOPE_BINS);
    assert_eq!(
        sdr_traces.vectorscope.len(),
        VECTORSCOPE_DIM * VECTORSCOPE_DIM
    );
    // Red parade hits top bin (SCOPE_BINS - 1) while green & blue sit at bin 0.
    assert!(sdr_traces.parade[0][(SCOPE_BINS - 1) * SCOPE_COLS] > 0.9);
    assert!(sdr_traces.parade[1][0] > 0.9);
    assert!(sdr_traces.parade[2][0] > 0.9);

    // 16-bit LE HDR PQ signal at ~0.7518 code value (~1000 nits greyscale).
    let code = (0.7518_f32 * 65535.0).round() as u16;
    let le = code.to_le_bytes();
    let mut hdr = Vec::with_capacity(4 * 4 * 8);
    for _ in 0..(4 * 4) {
        hdr.extend_from_slice(&[le[0], le[1], le[0], le[1], le[0], le[1], 0xFF, 0xFF]);
    }
    let hdr_traces = compute_scope_traces(&hdr, 4, 4, true, Some(1));
    let nits = hdr_traces.peak_nits.expect("PQ curve computes peak nits");
    assert!(
        (nits - 1000.0).abs() < 25.0,
        "expected ~1000 nit peak for PQ 0.7518, got {nits}"
    );
}

#[test]
fn track_camera_multishot_state_and_notice_summary() {
    let mut state = EditorState::default();
    state.apply(&event(json!({
        "type": "track_camera",
        "status": "ready",
        "cameraClip": "cam1",
        "cameraClips": ["cam1", "cam2", "cam3"],
        "regime": "parallax_se3",
        "fovDeg": 38.5,
        "keyframes": 18,
        "meanReprojPx": 0.31,
        "shots": 3,
        "shotGroups": 2,
        "cutsDetected": 2
    })));
    assert!(!state.track_camera.running);
    assert_eq!(
        state.track_camera.camera_clips.first().map(String::as_str),
        Some("cam1")
    );
    assert_eq!(
        state.track_camera.camera_clips,
        vec!["cam1", "cam2", "cam3"]
    );
    assert_eq!(state.track_camera.shots, Some(3));
    assert_eq!(state.track_camera.shot_groups, Some(2));
    assert_eq!(
        state.notices.last().map(|n| n.text.as_str()),
        Some("Tracked 3 camera shots · 2 groups (parallax_se3 · 0.31 px)")
    );

    // Running event retains last telemetry until the next Ready result arrives.
    state.apply(&event(json!({
        "type": "track_camera",
        "status": "running"
    })));
    assert!(state.track_camera.running);
    assert_eq!(
        state.track_camera.camera_clips,
        vec!["cam1", "cam2", "cam3"]
    );
    assert_eq!(state.track_camera.shot_groups, Some(2));

    // Two shots relocalized into one unified visual-location group use singular "1 group".
    state.apply(&event(json!({
        "type": "track_camera",
        "status": "ready",
        "cameraClips": ["cam4", "cam5"],
        "regime": "pure_rotation",
        "shots": 2,
        "shotGroups": 1
    })));
    assert_eq!(
        state.track_camera.camera_clips.first().map(String::as_str),
        Some("cam4")
    );
    assert_eq!(state.track_camera.camera_clips, vec!["cam4", "cam5"]);
    assert_eq!(state.track_camera.shot_groups, Some(1));
    assert_eq!(
        state.notices.last().map(|n| n.text.as_str()),
        Some("Tracked 2 camera shots · 1 group (pure_rotation)")
    );

    // Legacy single-shot payload without `cameraClips`/`shots`/`shotGroups` clears stale counts.
    state.apply(&event(json!({
        "type": "track_camera",
        "status": "ready",
        "cameraClip": "cam6",
        "regime": "static",
        "meanReprojPx": 0.05
    })));
    assert_eq!(
        state.track_camera.camera_clips.first().map(String::as_str),
        Some("cam6")
    );
    assert_eq!(state.track_camera.camera_clips, vec!["cam6"]);
    assert_eq!(state.track_camera.shots, None);
    assert_eq!(state.track_camera.shot_groups, None);
    assert_eq!(
        state.notices.last().map(|n| n.text.as_str()),
        Some("Tracked camera cam6 (static · 0.05 px)")
    );
}

#[test]
fn three_d_camera_overlay_lossless_geodesic_cubic_and_look_at_framing() {
    use kerf_editor::model::TimelineShow;

    let canvas = (1280.0_f64, 720.0_f64);
    let dot3 = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let norm3 = |a: [f64; 3]| dot3(a, a).sqrt();
    let sub3 = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let assert_orthonormal = |r: [f64; 3], d: [f64; 3], f: [f64; 3], label: &str| {
        assert!((norm3(r) - 1.0).abs() < 1e-12, "{label}: |right|");
        assert!((norm3(d) - 1.0).abs() < 1e-12, "{label}: |down|");
        assert!((norm3(f) - 1.0).abs() < 1e-12, "{label}: |forward|");
        assert!(dot3(r, d).abs() < 1e-12, "{label}: right.down");
        assert!(dot3(r, f).abs() < 1e-12, "{label}: right.forward");
        assert!(dot3(d, f).abs() < 1e-12, "{label}: down.forward");
    };

    // 1. Lossless `pose.to_camera` near gimbal lock (tilt = 89.999998 deg, cos_tilt < 1e-7, roll = 90 deg)
    //    plus FOV clamping to [1, 170] and parent `null` rig transform.
    //    A lossy `to_lens` -> `Camera::of` round-trip drops azimuth into `roll` and mis-aims
    //    `forward` by ~4.9e-8 here.
    let tilt_deg = 89.999998_f64;
    let gimbal_tl = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [{
            "id": "V1",
            "kind": "video",
            "enabled": true,
            "clips": [
                {
                    "id": "rig",
                    "kind": "generator",
                    "fx": "null",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {"x": 0.1, "y": -0.05, "z": 0.4, "rotate_y": 25.0, "rotation": 15.0}
                },
                {
                    "id": "cam_free",
                    "kind": "generator",
                    "fx": "camera",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {
                        "geodesic": true,
                        "tilt": [
                            {"frame": 0, "at": 0.0, "value": tilt_deg, "interp": "linear"},
                            {"frame": 24, "at": 1.0, "value": tilt_deg, "interp": "linear"}
                        ],
                        "pan": 0.0,
                        "roll": 90.0,
                        "fov": [
                            {"frame": 0, "at": 0.0, "value": 0.2, "interp": "linear"},
                            {"frame": 24, "at": 1.0, "value": 210.0, "interp": "linear"}
                        ]
                    }
                }
            ]
        }]
    }));
    let cam_lo = camera_at(&gimbal_tl, canvas, 0.0);
    let expected_fwd = [
        0.0,
        -tilt_deg.to_radians().sin(),
        tilt_deg.to_radians().cos(),
    ];
    assert!(
        norm3(sub3(cam_lo.forward, expected_fwd)) < 1e-12,
        "lossless to_camera must preserve forward at gimbal lock: got {:?}, expected {:?}",
        cam_lo.forward,
        expected_fwd
    );
    assert_orthonormal(cam_lo.right, cam_lo.down, cam_lo.forward, "gimbal");
    let expected_focal_min = canvas.1 / 2.0 / (1.0_f64.to_radians() / 2.0).tan();
    assert!((cam_lo.focal - expected_focal_min).abs() < 1e-6);
    let cam_hi = camera_at(&gimbal_tl, canvas, 0.99);
    let expected_focal_max = canvas.1 / 2.0 / (170.0_f64.to_radians() / 2.0).tan();
    assert!((cam_hi.focal - expected_focal_max).abs() < 1e-6);

    let rigged_tl = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [{
            "id": "V1",
            "kind": "video",
            "enabled": true,
            "clips": [
                {
                    "id": "rig",
                    "kind": "generator",
                    "fx": "null",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {"x": 0.1, "y": -0.05, "z": 0.4, "rotate_y": 25.0, "rotation": 15.0}
                },
                {
                    "id": "cam_rigged",
                    "kind": "generator",
                    "fx": "camera",
                    "parent": "rig",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {
                        "geodesic": true,
                        "pan": [
                            {"frame": 0, "at": 0.0, "value": -10.0, "interp": "linear"},
                            {"frame": 24, "at": 1.0, "value": 20.0, "interp": "linear"}
                        ]
                    }
                }
            ]
        }]
    }));
    let cam_rig = camera_at(&rigged_tl, canvas, 0.5);
    assert_orthonormal(cam_rig.right, cam_rig.down, cam_rig.forward, "rigged");
    assert!(norm3(sub3(cam_rig.eye, cam_lo.eye)) > 10.0);

    // 2. `cubic=true` cumulative cubic Hermite spline on SE(3): exact keyframe interpolation,
    //    distinct interior path vs piecewise geodesic, C^1 twist continuity across interior key,
    //    and eased time reparameterization parity.
    let mk_cam_spline = |cubic: bool, interp0: &str| {
        Timeline::from_value(&json!({
            "id": "s1",
            "width": 1280,
            "height": 720,
            "fps": 24,
            "tracks": [{
                "id": "V1",
                "kind": "video",
                "enabled": true,
                "clips": [{
                    "id": "cam1",
                    "kind": "generator",
                    "fx": "camera",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 3.0,
                    "props": {
                        "geodesic": true,
                        "cubic": cubic,
                        "fov": 45.0,
                        "x": [
                            {"frame": 0, "at": 0.0, "value": -0.3, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": 0.0, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": 0.4, "interp": "linear"}
                        ],
                        "y": [
                            {"frame": 0, "at": 0.0, "value": 0.0, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": -0.25, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": 0.15, "interp": "linear"}
                        ],
                        "z": [
                            {"frame": 0, "at": 0.0, "value": 0.0, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": 0.6, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": -0.2, "interp": "linear"}
                        ],
                        "pan": [
                            {"frame": 0, "at": 0.0, "value": -35.0, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": 5.0, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": 45.0, "interp": "linear"}
                        ],
                        "tilt": [
                            {"frame": 0, "at": 0.0, "value": 15.0, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": -22.0, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": 18.0, "interp": "linear"}
                        ],
                        "roll": [
                            {"frame": 0, "at": 0.0, "value": -15.0, "interp": interp0},
                            {"frame": 24, "at": 1.0, "value": 12.0, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": -10.0, "interp": "linear"}
                        ]
                    }
                }]
            }]
        }))
    };
    let tl_geo = mk_cam_spline(false, "linear");
    let tl_cub = mk_cam_spline(true, "linear");
    let tl_cub_ease = mk_cam_spline(true, "ease");

    for kt in [0.0, 1.0, 2.0] {
        let g = camera_at(&tl_geo, canvas, kt);
        let c = camera_at(&tl_cub, canvas, kt);
        assert!(norm3(sub3(g.eye, c.eye)) < 1e-10, "keyframe t={kt} eye");
        assert!(
            norm3(sub3(g.forward, c.forward)) < 1e-12,
            "keyframe t={kt} fwd"
        );
        assert_orthonormal(c.right, c.down, c.forward, "cubic keyframe");
    }
    let mid_geo = camera_at(&tl_geo, canvas, 0.5);
    let mid_cub = camera_at(&tl_cub, canvas, 0.5);
    assert!(
        norm3(sub3(mid_geo.eye, mid_cub.eye)) > 5.0,
        "cubic=true must depart from piecewise geodesic on curved 3-key path"
    );
    assert!(norm3(sub3(mid_geo.forward, mid_cub.forward)) > 0.01);

    // Check C^1 continuity of eye velocity and forward angular rate across interior keyframe t=1.0.
    let h = 1e-4_f64;
    let vel_jump = |tl: &Timeline| -> (f64, f64) {
        let cm = camera_at(tl, canvas, 1.0 - h);
        let c0 = camera_at(tl, canvas, 1.0);
        let cp = camera_at(tl, canvas, 1.0 + h);
        let vl = sub3(c0.eye, cm.eye).map(|v| v / h);
        let vr = sub3(cp.eye, c0.eye).map(|v| v / h);
        let fl = sub3(c0.forward, cm.forward).map(|v| v / h);
        let fr = sub3(cp.forward, c0.forward).map(|v| v / h);
        (norm3(sub3(vr, vl)), norm3(sub3(fr, fl)))
    };
    let (geo_dv, geo_df) = vel_jump(&tl_geo);
    let (cub_dv, cub_df) = vel_jump(&tl_cub);
    assert!(
        geo_dv > 50.0 && geo_df > 0.2,
        "expected corner on piecewise geodesic"
    );
    assert!(
        cub_dv < 0.25 && cub_df < 2e-3,
        "cubic=true must be C^1 continuous across interior keyframe: dv={cub_dv}, df={cub_df}"
    );

    // Eased reparameterization matches linear spline sampled at `t0 + Interp::Ease.curve(raw_t) * span`.
    let raw_t = 0.35;
    let eased_t = kerf_editor::model::Interp::Ease.curve(raw_t);
    let c_eased = camera_at(&tl_cub_ease, canvas, raw_t);
    let c_ref = camera_at(&tl_cub, canvas, eased_t);
    assert!(norm3(sub3(c_eased.eye, c_ref.eye)) < 1e-10);
    assert!(norm3(sub3(c_eased.forward, c_ref.forward)) < 1e-12);

    // 3. `look_at` aiming (plain, rigged target, pan/tilt/roll offset, geodesic eye, past target end).
    let look_tl = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [{
            "id": "V1",
            "kind": "video",
            "enabled": true,
            "clips": [
                {
                    "id": "n1",
                    "kind": "generator",
                    "fx": "null",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 4.0,
                    "props": {"x": 0.08, "y": 0.04, "z": 0.5, "rotate_y": 20.0}
                },
                {
                    "id": "m1",
                    "kind": "generator",
                    "fx": "mesh",
                    "parent": "n1",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {"x": 0.25, "y": -0.18, "z": 2.2, "height": 1.6, "scale": 1.0}
                },
                {
                    "id": "cam1",
                    "kind": "generator",
                    "fx": "camera",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 4.0,
                    "props": {
                        "geodesic": true,
                        "look_at": "m1",
                        "x": [
                            {"frame": 0, "at": 0.0, "value": -0.35, "interp": "linear"},
                            {"frame": 48, "at": 2.0, "value": 0.30, "interp": "linear"}
                        ],
                        "y": 0.12,
                        "z": -0.4,
                        "fov": 42.0
                    }
                }
            ]
        }]
    }));
    let g_aim = gizmo_for_clip(&look_tl, "m1", 0.75, None).expect("aimed gizmo");
    assert!(
        (g_aim.origin.0 - 0.5).abs() < 1e-9 && (g_aim.origin.1 - 0.5).abs() < 1e-9,
        "look_at must center rigged target on canvas: got {:?}",
        g_aim.origin
    );
    // Past target's clip end (t = 3.0 > 2.0), camera still aims at `m1`'s clamped pose.
    let cam_after = camera_at(&look_tl, canvas, 3.0);
    assert!(cam_after.forward[0].abs() > 0.01);

    // 4. Toric projective `framing` across all 6 shot scales + headroom + frame_x + `avoid`.
    let presets = [
        ("ecu", 0.22_f64, 0.72_f64),
        ("closeup", 0.34, 0.68),
        ("mcu", 0.50, 0.76),
        ("medium", 0.65, 0.80),
        ("full", 1.00, 0.80),
        ("wide", 1.00, 0.55),
    ];
    let (mh, mscale, msy) = (1.6_f64, 1.25_f64, 0.9_f64);
    let world_h = mh * mscale * msy * canvas.1;
    let target_world = [0.2 * canvas.0, 0.1 * canvas.1, 3.0 * canvas.1];
    let headroom = 0.12_f64;
    let frame_x = 0.15_f64;
    for (preset, sub_frac, desired_fill) in presets {
        let tl = Timeline::from_value(&json!({
            "id": "s1",
            "width": 1280,
            "height": 720,
            "fps": 24,
            "tracks": [{
                "id": "V1",
                "kind": "video",
                "enabled": true,
                "clips": [
                    {
                        "id": "m1",
                        "kind": "generator",
                        "fx": "mesh",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 2.0,
                        "props": {"x": 0.2, "y": 0.1, "z": 3.0, "height": mh, "scale": mscale, "scale_y": msy}
                    },
                    {
                        "id": "cam1",
                        "kind": "generator",
                        "fx": "camera",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 2.0,
                        "props": {
                            "x": -0.4,
                            "z": 0.0,
                            "fov": 38.0,
                            "look_at": "m1",
                            "framing": preset,
                            "headroom": headroom,
                            "frame_x": frame_x
                        }
                    }
                ]
            }]
        }));
        let cam = camera_at(&tl, canvas, 0.5);
        let y_top = target_world[1] - 0.5 * world_h;
        let crown_px = cam
            .on_screen([target_world[0], y_top, target_world[2]])
            .expect("crown visible");
        let sub_bot_px = cam
            .on_screen([target_world[0], y_top + sub_frac * world_h, target_world[2]])
            .expect("sub-region bottom visible");
        let avail_h = (1.0 - headroom - 0.04).max(0.22);
        let f_fill = if sub_frac >= 0.99 {
            desired_fill.min(avail_h)
        } else {
            desired_fill
        };
        assert!(
            (crown_px.0 - (0.5 + frame_x) * canvas.0).abs() < 1e-6,
            "{preset}: crown x got {}, expected {}",
            crown_px.0,
            (0.5 + frame_x) * canvas.0
        );
        assert!(
            (crown_px.1 - headroom * canvas.1).abs() < 1e-6,
            "{preset}: crown y got {}, expected {}",
            crown_px.1,
            headroom * canvas.1
        );
        assert!(
            (sub_bot_px.1 - (headroom + f_fill) * canvas.1).abs() < 1e-6,
            "{preset}: bottom y got {}, expected {}",
            sub_bot_px.1,
            (headroom + f_fill) * canvas.1
        );
        let gz = gizmo_for_clip(&tl, "m1", 0.5, None).expect("framed gizmo");
        assert!(
            (gz.origin.0 - (0.5 + frame_x)).abs() < 1e-6,
            "{preset}: gizmo x"
        );
    }

    // Catalog default mesh height (0.25) + `avoid` safe-zone ("bottom", "left", and a `title` clip).
    let avoid_tl = Timeline::from_value(&json!({
        "id": "s1",
        "width": 1280,
        "height": 720,
        "fps": 24,
        "tracks": [{
            "id": "V1",
            "kind": "video",
            "enabled": true,
            "clips": [
                {
                    "id": "m1",
                    "kind": "generator",
                    "fx": "mesh",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {"z": 2.0}
                },
                {
                    "id": "lower",
                    "kind": "generator",
                    "fx": "title",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {"y": 0.32}
                },
                {
                    "id": "cam1",
                    "kind": "generator",
                    "fx": "camera",
                    "enabled": true,
                    "timelineStart": 0.0,
                    "duration": 2.0,
                    "props": {
                        "look_at": "m1",
                        "framing": "full",
                        "avoid": "left, lower"
                    }
                }
            ]
        }]
    }));
    let cam_avoid = camera_at(&avoid_tl, canvas, 0.5);
    // Title default size is 0.08 -> ov_h = 0.128, cy = 0.82, ov_top = 0.756 -> bottom_safe = 0.274.
    // Default headroom = 0.10 -> avail_h = 0.626 -> f_fill = 0.626; avoid="left" -> frame_x = 0.16.
    // Default mesh height = 0.25 -> world_h = 0.25 * 720 = 180 px.
    let def_world_h = 0.25 * canvas.1;
    let crown_avoid = cam_avoid
        .on_screen([0.0, -0.5 * def_world_h, 2.0 * canvas.1])
        .unwrap();
    let feet_avoid = cam_avoid
        .on_screen([0.0, 0.5 * def_world_h, 2.0 * canvas.1])
        .unwrap();
    assert!((crown_avoid.0 - 0.66 * canvas.0).abs() < 1e-6);
    assert!((crown_avoid.1 - 0.10 * canvas.1).abs() < 1e-6);
    let expected_bottom_safe = 1.0 - (0.82 - 0.08 * 1.6 * 0.5) + 0.03;
    let expected_fill = 1.0 - 0.10 - expected_bottom_safe;
    assert!((feet_avoid.1 - (0.10 + expected_fill) * canvas.1).abs() < 1e-6);

    // 5. `gen=mesh@1` `geodesic=true` + `cubic=true` gizmo pose & Jacobian drag (with depth parent).
    let mk_mesh_tl = |geodesic: bool, cubic: bool| {
        Timeline::from_value(&json!({
            "id": "s1",
            "width": 1280,
            "height": 720,
            "fps": 24,
            "tracks": [{
                "id": "V1",
                "kind": "video",
                "enabled": true,
                "clips": [
                    {
                        "id": "rig",
                        "kind": "generator",
                        "fx": "null",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 3.0,
                        "props": {"z": 0.5, "rotate_y": 20.0}
                    },
                    {
                        "id": "m1",
                        "kind": "generator",
                        "fx": "mesh",
                        "parent": "rig",
                        "enabled": true,
                        "timelineStart": 0.0,
                        "duration": 3.0,
                        "props": {
                            "geodesic": geodesic,
                            "cubic": cubic,
                            "x": [
                                {"frame": 0, "at": 0.0, "value": -0.35, "interp": "linear"},
                                {"frame": 24, "at": 1.0, "value": 0.05, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": 0.40, "interp": "linear"}
                            ],
                            "y": [
                                {"frame": 0, "at": 0.0, "value": 0.10, "interp": "linear"},
                                {"frame": 24, "at": 1.0, "value": -0.20, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": 0.15, "interp": "linear"}
                            ],
                            "z": [
                                {"frame": 0, "at": 0.0, "value": 1.8, "interp": "linear"},
                                {"frame": 24, "at": 1.0, "value": 2.6, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": 2.0, "interp": "linear"}
                            ],
                            "rotate_y": [
                                {"frame": 0, "at": 0.0, "value": -60.0, "interp": "linear"},
                                {"frame": 24, "at": 1.0, "value": 30.0, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": 115.0, "interp": "linear"}
                            ],
                            "rotate_x": [
                                {"frame": 0, "at": 0.0, "value": 0.0, "interp": "linear"},
                                {"frame": 24, "at": 1.0, "value": 28.0, "interp": "linear"},
                                {"frame": 48, "at": 2.0, "value": -18.0, "interp": "linear"}
                            ]
                        }
                    }
                ]
            }]
        }))
    };
    let m_euler_tl = mk_mesh_tl(false, false);
    let m_euler = gizmo_for_clip(&m_euler_tl, "m1", 0.5, None).unwrap();
    let m_geo_tl = mk_mesh_tl(true, false);
    let m_cub_tl = mk_mesh_tl(true, true);
    let m_geo = gizmo_for_clip(&m_geo_tl, "m1", 0.5, None).unwrap();
    let m_cub = gizmo_for_clip(&m_cub_tl, "m1", 0.5, None).unwrap();
    let px_dist = |a: Pt, b: Pt| ((a.0 - b.0) * canvas.0).hypot((a.1 - b.1) * canvas.1);
    assert!(
        px_dist(m_euler.origin, m_geo.origin) > 10.0,
        "geodesic=true mesh gizmo must reflect SE(3) screw coupling: euler={:?}, geo={:?}",
        m_euler.origin,
        m_geo.origin
    );
    assert!(
        px_dist(m_geo.origin, m_cub.origin) > 2.5,
        "cubic=true mesh gizmo must differ from piecewise geodesic in interior: geo={:?}, cub={:?}, px={}",
        m_geo.origin,
        m_cub.origin,
        px_dist(m_geo.origin, m_cub.origin)
    );
    // Exact keyframe interpolation across Euler, geodesic, and cubic at t=0.0, 1.0, 2.0.
    for kt in [0.0, 1.0, 2.0] {
        let ke = gizmo_for_clip(&m_euler_tl, "m1", kt, None).unwrap();
        let kg = gizmo_for_clip(&m_geo_tl, "m1", kt, None).unwrap();
        let kc = gizmo_for_clip(&m_cub_tl, "m1", kt, None).unwrap();
        assert!(px_dist(ke.origin, kg.origin) < 1e-8, "mesh key t={kt} geo");
        assert!(px_dist(kg.origin, kc.origin) < 1e-8, "mesh key t={kt} cub");
    }
    // C^1 screen-space velocity continuity across t=1.0 on cubic=true mesh vs sharp corner on geodesic.
    let mh_step = 1e-4;
    let mesh_kink = |tl: &Timeline| -> f64 {
        let ml = gizmo_for_clip(tl, "m1", 1.0 - mh_step, None)
            .unwrap()
            .origin;
        let m0 = gizmo_for_clip(tl, "m1", 1.0, None).unwrap().origin;
        let mr = gizmo_for_clip(tl, "m1", 1.0 + mh_step, None)
            .unwrap()
            .origin;
        let dvx = (mr.0 - m0.0) / mh_step - (m0.0 - ml.0) / mh_step;
        let dvy = (mr.1 - m0.1) / mh_step - (m0.1 - ml.1) / mh_step;
        dvx.hypot(dvy)
    };
    let geo_kink = mesh_kink(&m_geo_tl);
    let cub_kink = mesh_kink(&m_cub_tl);
    assert!(
        geo_kink > 0.05,
        "expected corner on piecewise geodesic mesh: {geo_kink}"
    );
    assert!(cub_kink < 1e-3, "mesh cubic gizmo not C^1: {cub_kink}");
    // Exact Moore-Penrose Jacobian drag invariant on active cubic geodesic mesh with parent rig.
    let picture = Bounds::new(point(px(0.0), px(0.0)), size(px(1280.0), px(720.0)));
    let to_win = |p: Pt| (p.0 * 1280.0, p.1 * 720.0);
    let mo = to_win(m_cub.origin);
    let dragged_x = apply_gizmo_drag(
        &m_cub,
        picture,
        GizmoHandle::AxisX,
        m_cub.pose,
        mo,
        to_win(m_cub.tip_x),
    );
    assert!((dragged_x.x - (m_cub.pose.x + m_cub.step_x)).abs() < 1e-4);
    let dragged_y = apply_gizmo_drag(
        &m_cub,
        picture,
        GizmoHandle::AxisY,
        m_cub.pose,
        mo,
        to_win(m_cub.tip_y),
    );
    assert!((dragged_y.y - (m_cub.pose.y - m_cub.step_y)).abs() < 1e-4);
    let dragged_z = apply_gizmo_drag(
        &m_cub,
        picture,
        GizmoHandle::AxisZ,
        m_cub.pose,
        mo,
        to_win(m_cub.tip_z),
    );
    assert!((dragged_z.z - (m_cub.pose.z + m_cub.step_z)).abs() < 1e-4);
}

// ------------------------------------------------------------ The cage of a skinned mesh

/// A joint as the bridge answers one (`mesh_handles`): its place in frame heights, and its
/// entry's `dx`, `dy`, `dz` taking it along the frame's own ways.
fn joint(index: usize, name: &str, world: [f64; 3]) -> MeshHandle {
    MeshHandle {
        index,
        name: name.to_owned(),
        world,
        axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    }
}

/// The joints of the cage the tests below drag: `bottom`, `top` and `left`.
fn joints() -> Vec<MeshHandle> {
    vec![
        joint(0, "bottom", [0.1, 0.3, 2.2]),
        joint(1, "top", [0.15, -0.25, 2.5]),
        joint(2, "left", [-0.2, 0.0, 2.6]),
    ]
}

/// A program 1280 by 720 at 24 frames a second under a camera panned and tilted. `m1` is a mesh
/// of a file from one second to five, its `handles` as given (null: none written). `bare` is a
/// mesh of no file, `off` one switched off, and `flat1` no mesh.
fn caged(handles: Value) -> Timeline {
    use kerf_editor::model::TimelineShow;

    let mut mesh = json!({
        "id": "m1", "kind": "generator", "fx": "mesh", "enabled": true,
        "timelineStart": 1.0, "duration": 4.0,
        "props": {"file": "assets/cage.glb", "x": 0.12, "y": -0.05, "z": 2.4, "rotate_y": 15.0}
    });
    if !handles.is_null() {
        mesh["props"]["handles"] = handles;
    }
    Timeline::from_value(&json!({
        "id": "s1", "width": 1280, "height": 720, "fps": 24,
        "tracks": [{"id": "V1", "kind": "video", "enabled": true, "clips": [
            {"id": "cam1", "kind": "generator", "fx": "camera", "enabled": true,
             "timelineStart": 0.0, "duration": 5.0,
             "props": {"pan": 18.0, "tilt": -12.0, "fov": 42.0}},
            mesh,
            {"id": "bare", "kind": "generator", "fx": "mesh", "enabled": true,
             "timelineStart": 0.0, "duration": 5.0, "props": {"kind": "box"}},
            {"id": "off", "kind": "generator", "fx": "mesh", "enabled": false,
             "timelineStart": 0.0, "duration": 5.0, "props": {"file": "assets/cage.glb"}},
            {"id": "flat1", "kind": "generator", "fx": "solid", "enabled": true,
             "timelineStart": 0.0, "duration": 5.0, "props": {}}
        ]}]
    }))
}

#[test]
fn a_cage_s_dots_are_where_the_camera_sees_its_joints_and_a_press_takes_the_nearest() {
    let timeline = caged(Value::Null);
    // The mesh's own place in frame heights, where its gizmo's middle is, has a joint too.
    let own = [0.12 * 1280.0 / 720.0, -0.05, 2.4];
    let mut joints = joints();
    joints[1].world = own;
    let cage = cage_for_clip(&timeline, "m1", 1.5, &joints).expect("a cage");
    let camera = camera_at(&timeline, canvas_of(&timeline), 1.5);
    for (dot, joint) in cage.dots.iter().zip(&joints) {
        assert_eq!(
            (dot.index, dot.name.as_str()),
            (joint.index, joint.name.as_str())
        );
        // The world the camera sees is the canvas's pixels; the bridge answers in frame heights.
        let (x, y) = camera
            .on_screen(joint.world.map(|along| along * 720.0))
            .expect("in sight");
        let at = dot.at.expect("shown");
        close(at.0, x / 1280.0, 1e-12, &joint.name);
        close(at.1, y / 720.0, 1e-12, &joint.name);
    }
    let gizmo = gizmo_for_clip(&timeline, "m1", 1.5, None).expect("a gizmo");
    let top = cage.dots[1].at.unwrap();
    close(top.0, gizmo.origin.0, 1e-9, "the mesh's own place, across");
    close(top.1, gizmo.origin.1, 1e-9, "the mesh's own place, down");

    // No cage for a clip that is no mesh of a file that is on, nor of a file with no skin.
    for clip in ["bare", "off", "flat1", "nothing"] {
        assert!(
            cage_for_clip(&timeline, clip, 1.5, &joints).is_none(),
            "{clip}"
        );
    }
    assert!(cage_for_clip(&timeline, "m1", 1.5, &[]).is_none());
    // A joint behind the camera has no dot, and a cage of none is not there to press.
    let behind = [joint(0, "bottom", [0.0, 0.0, -50.0])];
    let behind = cage_for_clip(&timeline, "m1", 1.5, &behind).expect("a cage out of sight");
    assert_eq!(behind.dots[0].at, None);
    assert!(cage.shows() && !behind.shows());

    let picture = Bounds::new(point(px(100.0), px(50.0)), size(px(800.0), px(450.0)));
    let in_window = |at: Pt| (100.0 + at.0 * 800.0, 50.0 + at.1 * 450.0);
    let on_canvas = |at: Pt| ((at.0 - 100.0) / 800.0, (at.1 - 50.0) / 450.0);
    for (which, dot) in cage.dots.iter().enumerate() {
        let (x, y) = in_window(dot.at.unwrap());
        assert_eq!(hit_cage(&cage, picture, (x, y)), Some(which));
        assert_eq!(
            hit_cage(&cage, picture, (x + CAGE_REACH - 0.01, y)),
            Some(which)
        );
        assert_eq!(hit_cage(&cage, picture, (x, y - CAGE_REACH - 0.01)), None);
        assert_eq!(hit_cage(&behind, picture, (x, y)), None);
    }
    // Of two dots as near, the one drawn last, which is on top; else the nearer.
    let twice = [joints[0].clone(), joints[0].clone()];
    let pair = cage_for_clip(&timeline, "m1", 1.5, &twice).unwrap();
    let (x, y) = in_window(pair.dots[0].at.unwrap());
    assert_eq!(hit_cage(&pair, picture, (x + 2.0, y)), Some(1));
    let aside = apply_cage_drag(&pair, 1, on_canvas((x + 6.0, y))).expect("a place");
    let pair = pair.moved(1, aside);
    assert_eq!(hit_cage(&pair, picture, (x + 2.0, y)), Some(0));
    assert_eq!(hit_cage(&pair, picture, (x + 4.0, y)), Some(1));
    // The gizmo's middle is under the joint at the mesh's own place: a press there is both's to
    // take, and the stage gives it to the cage
    // (`a_cage_s_joint_dragged_on_the_stage_is_one_edit_that_puts_it_under_the_pointer`).
    assert_eq!(
        hit_gizmo(&gizmo, picture, in_window(top)),
        Some(GizmoHandle::Center)
    );
    assert_eq!(hit_cage(&cage, picture, in_window(top)), Some(1));
}

proptest! {
    /// A joint dragged shows under the pointer, moved across the camera's sight and no nearer
    /// to it or farther, whichever ways its entry's `dx`, `dy` and `dz` take it.
    #[test]
    fn a_cage_s_joint_dragged_shows_under_the_pointer(
        to in (0.05f64..0.95, 0.05f64..0.95),
        turn in 0.0f64..360.0,
        long in 0.25f64..4.0,
        lean in -0.5f64..0.5,
    ) {
        let timeline = caged(Value::Null);
        let (sin, cos) = turn.to_radians().sin_cos();
        let mut top = joint(1, "top", [0.15, -0.25, 2.5]);
        top.axes = [[cos * long, sin * long, 0.0], [-sin, cos, lean], [lean, 0.0, 1.0]];
        let cage = cage_for_clip(&timeline, "m1", 1.5, &[top]).expect("a cage");
        let by = apply_cage_drag(&cage, 0, to).expect("a place under the pointer");
        let at = cage.moved(0, by).dots[0].at.expect("shown");
        prop_assert!(
            (at.0 - to.0).abs() < 1e-9 && (at.1 - to.1).abs() < 1e-9,
            "dragged to {to:?}, it shows at {at:?}"
        );
        let dot = &cage.dots[0];
        let away: f64 = (0..3)
            .map(|way| {
                let gone: f64 = (0..3).map(|axis| dot.axes[axis][way] * by[axis]).sum();
                gone * cage.camera.forward[way]
            })
            .sum();
        prop_assert!(away.abs() < 1e-6, "it went {away} pixels away from the camera");
    }
}

#[test]
fn a_joint_its_entry_cannot_take_anywhere_is_not_dragged() {
    let timeline = caged(Value::Null);
    let dragged = |axes: [[f64; 3]; 3]| {
        let mut top = joint(1, "top", [0.15, -0.25, 2.5]);
        top.axes = axes;
        let cage = cage_for_clip(&timeline, "m1", 1.5, &[top]).expect("a cage");
        apply_cage_drag(&cage, 0, (0.4, 0.6))
    };
    assert!(dragged([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]).is_some());
    // Two of its ways are one: it has no third to go.
    assert_eq!(
        dragged([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [2.0, 0.0, 0.0]]),
        None
    );
    // A mesh of no size: its entry moves it nowhere.
    assert_eq!(dragged([[0.0; 3]; 3]), None);
}

/// The edit a drag of joint `which` of `m1` by `by` is with the playhead `frame` frames into
/// the clip, as it is sent.
fn cage_drag_op(timeline: &Timeline, frame: i64, which: usize, by: [f64; 3]) -> Option<Value> {
    let clip = timeline.tracks[0]
        .clips
        .iter()
        .find(|clip| clip.id == "m1")
        .expect("m1");
    let into = frame as f64 / 24.0;
    let cage = cage_for_clip(timeline, "m1", 1.0 + into, &joints()).expect("a cage");
    cage_edit_op_for_clip(clip, frame, into, &cage, which, by)
        .map(|op| serde_json::to_value(op).expect("an op"))
}

#[test]
fn a_cage_drag_on_handles_held_still_changes_or_adds_one_entry() {
    // What is written, what `top` (joint 1) is dragged by, and what is written after.
    let cases: [(Value, [f64; 3], &str); 11] = [
        // None written, or nothing: the one entry, by the joint's number.
        (Value::Null, [0.1, -0.05, 0.0], "1:0.1,-0.05,0"),
        (json!(""), [0.1, -0.05, 0.0], "1:0.1,-0.05,0"),
        // Its own entry, by number or by name in any case: more of the same.
        (
            json!("1:0.1,-0.05,0"),
            [0.1, 0.02, -0.3],
            "1:0.2,-0.03,-0.3",
        ),
        (json!("TOP:1,2,3"), [1.0, 1.0, 1.0], "TOP:2,3,4"),
        // Its turn stays.
        (
            json!("top:0.1,0,0,0,0,45"),
            [0.1, 0.05, 0.0],
            "top:0.2,0.05,0,0,0,45",
        ),
        // Another's entry: left, and one added after it.
        (
            json!("bottom:0,0,0.2"),
            [0.1, -0.05, 0.0],
            "bottom:0,0,0.2 1:0.1,-0.05,0",
        ),
        // Three others, one unreadable, spaced and parted as they were.
        (
            json!("  0:0.5,0,0 ;junk  top:0.1,0,0,0,0,45;2:1,1,1 "),
            [0.1, 0.05, 0.0],
            "  0:0.5,0,0 ;junk  top:0.2,0.05,0,0,0,45;2:1,1,1 ",
        ),
        (
            json!("0:0.5,0,0;junk\n2:1,1,1; "),
            [0.1, 0.0, 0.0],
            "0:0.5,0,0;junk\n2:1,1,1 1:0.1,0,0",
        ),
        // An entry that names two joints (`bottom` and `top` both hold `to`) is not its own.
        (json!("to:0,0.1,0"), [0.1, 0.0, 0.0], "to:0,0.1,0 1:0.1,0,0"),
        // Of two that are its own, the first.
        (
            json!("0:1,1,1 1:0.1,0,0 1:9,9,9"),
            [0.1, 0.0, 0.0],
            "0:1,1,1 1:0.2,0,0 1:9,9,9",
        ),
        // To a hundred-thousandth of a frame height.
        (json!("1:0.123456789,0,0"), [0.1, 0.0, 0.0], "1:0.22346,0,0"),
    ];
    for (before, by, after) in cases {
        let timeline = caged(before.clone());
        assert_eq!(
            cage_drag_op(&timeline, 12, 1, by),
            Some(json!({"op": "set", "clip": "m1", "props": {"handles": after}})),
            "{before} dragged by {by:?}"
        );
    }
    // A drag that ends where it began, or within what is written of it, is no edit.
    for before in [Value::Null, json!("1:0.1,-0.05,0"), json!("bottom:0,0,0.2")] {
        let timeline = caged(before.clone());
        for by in [[0.0; 3], [4e-6, -4e-6, 0.0]] {
            assert_eq!(
                cage_drag_op(&timeline, 12, 1, by),
                None,
                "{before} by {by:?}"
            );
        }
    }
}

proptest! {
    /// However many other entries there are and however they are parted, a drag leaves each as
    /// it was written, where it was.
    #[test]
    fn a_cage_drag_leaves_every_other_entry_as_it_was_written(
        others in prop::collection::vec(
            (
                prop::sample::select(vec![
                    "0:0.5,0,0", "bottom:0,0.25,0,10,0,0", "2:1,1,1", "left:0,0,-0.5", "junk",
                    "to:0.1,0.1,0.1",
                ]),
                prop::sample::select(vec![" ", ";", "  ", " ; ", "\n"]),
            ),
            0..=3,
        ),
        own in prop::option::of((
            0usize..=3,
            prop::sample::select(vec!["1:0.1,0,0", "top:0,0.2,0,0,0,45"]),
            prop::sample::select(vec![" ", ";", " ;"]),
        )),
        by in (0.01f64..0.5, -0.5f64..0.5, -0.5f64..0.5),
    ) {
        let mut entries = others.clone();
        let place = own.map(|(place, entry, parted)| {
            let place = place.min(entries.len());
            entries.insert(place, (entry, parted));
            place
        });
        let mut text = String::new();
        let mut span = None;
        for (index, (entry, parted)) in entries.iter().enumerate() {
            if Some(index) == place {
                span = Some((text.len(), text.len() + entry.len()));
            }
            text.push_str(entry);
            text.push_str(parted);
        }
        let op = cage_drag_op(&caged(json!(text)), 12, 1, [by.0, by.1, by.2]).expect("an edit");
        let after = op["props"]["handles"].as_str().expect("a text").to_owned();
        let parts = |c: char| c.is_whitespace() || c == ';';
        match span {
            Some((start, end)) => {
                // Its own entry, where it was: all before it and all after it as they were.
                prop_assert!(after.starts_with(&text[..start]), "{text:?} came to {after:?}");
                prop_assert!(after.ends_with(&text[end..]), "{text:?} came to {after:?}");
                let own = &after[start..after.len() - (text.len() - end)];
                let named = text[start..end].split(':').next().unwrap();
                prop_assert!(own.starts_with(&format!("{named}:")), "{text:?} came to {after:?}");
                prop_assert!(!own.contains(parts), "{text:?} came to {after:?}");
                prop_assert_eq!(own.ends_with(",0,0,45"), text[start..end].ends_with(",0,0,45"));
            }
            None => {
                // One more entry, after all there were.
                let were = text.trim_end_matches(parts);
                let added = after.strip_prefix(were);
                prop_assert!(added.is_some(), "{text:?} came to {after:?}");
                let added = added.unwrap().strip_prefix(' ').unwrap_or(added.unwrap());
                prop_assert!(
                    added.starts_with("1:") && !added.contains(parts),
                    "{text:?} came to {after:?}"
                );
            }
        }
    }
}

#[test]
fn a_cage_drag_on_keyed_handles_changes_the_key_at_the_playhead_or_puts_one_there() {
    let key = |frame: i64, value: &str, interp: &str| json!({"frame": frame, "at": frame as f64 / 24.0, "value": value, "interp": interp});
    let timeline = caged(json!([
        key(12, "1:0,0,0;bottom:0,0.25,0", "linear"),
        key(24, "1:0.5,0,0;bottom:0,0.75,0", "hold"),
        key(48, "bottom:0,0.75,0", "ease"),
    ]));
    let sent =
        |at: i64, value: &str, interp: &str| json!({"at": at, "value": value, "interp": interp});
    let first = sent(12, "1:0,0,0;bottom:0,0.25,0", "linear");
    let second = sent(24, "1:0.5,0,0;bottom:0,0.75,0", "hold");
    let third = sent(48, "bottom:0,0.75,0", "ease");
    let by = [0.125, 0.0, -0.5];
    // Where the playhead is, in frames into the clip, and the keys after a drag there.
    let cases = [
        // Before the first key: a key of what the first says, curved straight.
        (
            6,
            vec![
                sent(6, "1:0.125,0,-0.5;bottom:0,0.25,0", "linear"),
                first.clone(),
                second.clone(),
                third.clone(),
            ],
        ),
        // On a key: that key.
        (
            24,
            vec![
                first.clone(),
                sent(24, "1:0.625,0,-0.5;bottom:0,0.75,0", "hold"),
                third.clone(),
            ],
        ),
        // On a key with no entry of the joint's: one added to it, parted as a key's are.
        (
            48,
            vec![
                first.clone(),
                second.clone(),
                sent(48, "bottom:0,0.75,0;1:0.125,0,-0.5", "ease"),
            ],
        ),
        // Between two: a key of what the handles come to there, curved as the one before.
        (
            18,
            vec![
                first.clone(),
                sent(18, "1:0.375,0,-0.5;bottom:0,0.5,0", "linear"),
                second.clone(),
                third.clone(),
            ],
        ),
        (
            36,
            vec![
                first.clone(),
                second.clone(),
                sent(36, "1:0.625,0,-0.5;bottom:0,0.75,0", "hold"),
                third.clone(),
            ],
        ),
        // After the last: a key of what the last says, curved as it is.
        (
            60,
            vec![
                first.clone(),
                second.clone(),
                third.clone(),
                sent(60, "bottom:0,0.75,0;1:0.125,0,-0.5", "ease"),
            ],
        ),
    ];
    for (frame, keys) in cases {
        assert_eq!(
            cage_drag_op(&timeline, frame, 1, by),
            Some(json!({"op": "set", "clip": "m1", "props": {"handles": {"keys": keys}}})),
            "the playhead {frame} frames into the clip"
        );
    }
    for frame in [6, 24, 48, 18, 60] {
        assert_eq!(cage_drag_op(&timeline, frame, 1, [0.0; 3]), None, "{frame}");
    }
}

#[test]
fn a_cage_is_asked_for_where_the_picture_is_the_program_s_and_once_for_a_moment() {
    let timeline = caged(Value::Null);
    let ask = |clip: &str, revision: u64, at: f64| CageAsk {
        clip: clip.to_owned(),
        revision,
        at,
    };
    // The chosen mesh of a file, at the playhead, of the revision shown.
    assert_eq!(
        cage_ask(&timeline, Some("m1"), 1.5, 7, true, false),
        Some(ask("m1", 7, 1.5))
    );
    // A proposal waiting over a program with clips leaves the picture the program's, and the
    // cage with it; a first cut or a proposal's preview standing in takes both.
    let mut previewing = state(true, true);
    previewing.apply(&event(
        json!({"type": "preview", "status": "running", "proposalId": "p1"}),
    ));
    for (state, has_clips, shows) in [
        (state(true, false), true, true),
        (state(true, true), true, true),
        (state(false, true), false, false),
        (previewing, true, false),
    ] {
        let program = shows_program(&state, has_clips);
        assert_eq!(program, shows);
        assert_eq!(
            cage_ask(&timeline, Some("m1"), 1.5, 7, program, false).is_some(),
            shows
        );
    }
    // None while the program plays, with nothing chosen, for a clip that is no mesh of a file
    // that is on, and where the playhead is off the clip.
    assert_eq!(cage_ask(&timeline, Some("m1"), 1.5, 7, true, true), None);
    assert_eq!(cage_ask(&timeline, None, 1.5, 7, true, false), None);
    for clip in ["bare", "off", "flat1", "nothing"] {
        assert_eq!(
            cage_ask(&timeline, Some(clip), 1.5, 7, true, false),
            None,
            "{clip}"
        );
    }
    for (at, on) in [
        (0.5, false),
        (1.0, true),
        (4.99, true),
        (5.0, false),
        (9.0, false),
    ] {
        assert_eq!(
            cage_ask(&timeline, Some("m1"), at, 7, true, false).is_some(),
            on,
            "the playhead at {at}"
        );
    }

    // The bridge's answer is kept as it came, and goes with the connection.
    let mut state = EditorState::default();
    assert_eq!(state.cage, None);
    let change = state.apply(&event(json!({
        "type": "mesh_handles", "clip": "m1", "at": 1.5, "revision": 7,
        "handles": [{"index": 1, "name": "top", "world": [0.15, -0.25, 2.5],
                     "axes": [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]}]
    })));
    assert_eq!(change, Change::Other);
    let answer = CageState {
        clip: "m1".to_owned(),
        revision: Some(7),
        at: 1.5,
        handles: vec![joint(1, "top", [0.15, -0.25, 2.5])],
    };
    assert_eq!(state.cage.as_ref(), Some(&answer));
    state.apply(&event(
        json!({"type": "connection", "status": "disconnected"}),
    ));
    assert_eq!(state.cage, None);

    // An answer is of one clip, one revision and one moment.
    let wanted = ask("m1", 7, 1.5);
    assert!(cage_answers(&answer, &wanted));
    let others = [
        ask("m2", 7, 1.5),
        ask("m1", 8, 1.5),
        ask("m1", 7, 1.5 + 1.0 / 24.0),
    ];
    for other in &others {
        assert!(!cage_answers(&answer, other), "{other:?}");
    }
    // Asked once: not again while the question is out, and not once it is answered.
    assert!(cage_asks(&wanted, None, None));
    assert!(!cage_asks(&wanted, Some(&wanted), None));
    assert!(!cage_asks(&wanted, Some(&wanted), Some(&answer)));
    assert!(!cage_asks(&wanted, None, Some(&answer)));
    // Another clip chosen, the document changed, the playhead moved: each is asked for, one
    // question at a time, the next when the last one out is answered.
    for other in &others {
        assert!(cage_asks(other, None, Some(&answer)), "{other:?}");
        assert!(cage_asks(other, Some(&wanted), Some(&answer)), "{other:?}");
        assert!(!cage_asks(other, Some(&wanted), None), "{other:?}");
        assert!(!cage_asks(other, Some(other), Some(&answer)), "{other:?}");
    }
}

// ------------------------------------------------------------ The cage, dragged on the stage

/// kerfd as it is built beside the editor: `cargo build -p kerfd --bin kerfd`.
fn kerfd() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("kerfd{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.is_file(),
        "build kerfd first: cargo build -p kerfd --bin kerfd"
    );
    path
}

/// Writes `cage.gltf` in `folder`: a sheet half as wide as it is tall, hung on three joints
/// under no node. `bottom` and `top` are at its left corners, and `middle` is at its middle,
/// where the gizmo of a clip of it has its own.
fn skinned_sheet(folder: &Path) {
    fn floats(values: &[f32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }
    // Where the corners are, the joint each hangs on, how much of it, each joint's way back
    // from where it is at rest, and the triangles.
    let mut bytes = floats(&[0.0, -0.5, 0.0, 0.5, -0.5, 0.0, 0.0, 0.5, 0.0, 0.5, 0.5, 0.0]);
    bytes.extend([0u8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);
    bytes.extend(floats(&[1.0, 0.0, 0.0, 0.0].repeat(4)));
    for [x, y, z] in [[0.0, 0.5, 0.0], [0.0, -0.5, 0.0], [-0.25, 0.0, 0.0]] {
        bytes.extend(floats(&[
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, x, y, z, 1.0,
        ]));
    }
    bytes.extend(
        [0u16, 1, 3, 0, 3, 2]
            .iter()
            .flat_map(|index| index.to_le_bytes()),
    );
    std::fs::create_dir_all(folder).unwrap();
    std::fs::write(folder.join("cage.bin"), &bytes).unwrap();
    let gltf = json!({
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0, 1, 2, 3]}],
        "nodes": [
            {"mesh": 0, "skin": 0},
            {"name": "bottom", "translation": [0.0, -0.5, 0.0]},
            {"name": "top", "translation": [0.0, 0.5, 0.0]},
            {"name": "middle", "translation": [0.25, 0.0, 0.0]},
        ],
        "skins": [{"joints": [1, 2, 3], "inverseBindMatrices": 3}],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": 0, "JOINTS_0": 1, "WEIGHTS_0": 2},
            "indices": 4,
        }]}],
        "buffers": [{"uri": "cage.bin", "byteLength": bytes.len()}],
        "bufferViews": [
            {"buffer": 0, "byteOffset": 0, "byteLength": 48},
            {"buffer": 0, "byteOffset": 48, "byteLength": 16},
            {"buffer": 0, "byteOffset": 64, "byteLength": 64},
            {"buffer": 0, "byteOffset": 128, "byteLength": 192},
            {"buffer": 0, "byteOffset": 320, "byteLength": 12},
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 4, "type": "VEC3"},
            {"bufferView": 1, "componentType": 5121, "count": 4, "type": "VEC4"},
            {"bufferView": 2, "componentType": 5126, "count": 4, "type": "VEC4"},
            {"bufferView": 3, "componentType": 5126, "count": 3, "type": "MAT4"},
            {"bufferView": 4, "componentType": 5123, "count": 6, "type": "SCALAR"},
        ],
    });
    std::fs::write(folder.join("cage.gltf"), gltf.to_string()).unwrap();
}

/// The stage in a window, with the session it shows.
struct Staged {
    session: Entity<Session>,
    stage: Entity<StageView>,
}

impl Render for Staged {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.stage.clone())
    }
}

/// Runs the window until `done` holds of the session, as kerfd answers from its own process.
fn staged_until(
    cx: &mut VisualTestContext,
    session: &Entity<Session>,
    what: &str,
    done: impl Fn(&Session) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cx.run_until_parked();
        if session.read_with(cx, |session, _| done(session)) {
            return;
        }
        assert!(Instant::now() < deadline, "kerfd never showed {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn staged_clip<'a>(session: &'a Session, id: &str) -> &'a Clip {
    session
        .timeline()
        .tracks
        .iter()
        .flat_map(|track| &track.clips)
        .find(|clip| clip.id == id)
        .expect("the clip")
}

/// What `clip` says of its `handles`, and of everything else.
fn staged_props(session: &Session, clip: &str) -> (Value, Value) {
    let mut rest = serde_json::to_value(&staged_clip(session, clip).props).expect("its props");
    let handles = rest
        .as_object_mut()
        .and_then(|props| props.remove("handles"))
        .unwrap_or(Value::Null);
    (handles, rest)
}

/// Where the dots of `clip`'s cage are in the window, once the stage has asked the bridge for
/// the cage of the document and the playhead as they are and has its answer; and how many of
/// the frame's pixels one of the window's points is.
fn staged_dots(
    cx: &mut VisualTestContext,
    session: &Entity<Session>,
    stage: &Entity<StageView>,
    clip: &str,
) -> (Vec<Pt>, f64) {
    staged_until(cx, session, &format!("the cage of {clip}"), |session| {
        session.state.cage.as_ref().is_some_and(|cage| {
            cage.clip == clip
                && cage.revision == Some(session.revision())
                && (cage.at - session.state.position).abs() < 1e-9
        })
    });
    let picture = stage
        .read_with(cx, |stage, _| stage.picture_bounds())
        .expect("a picture");
    let (left, top) = (
        f64::from(f32::from(picture.origin.x)),
        f64::from(f32::from(picture.origin.y)),
    );
    let (wide, tall) = (
        f64::from(f32::from(picture.size.width)),
        f64::from(f32::from(picture.size.height)),
    );
    session.read_with(cx, |session, _| {
        let answer = session.state.cage.as_ref().expect("an answer");
        let cage =
            cage_for_clip(session.timeline(), clip, answer.at, &answer.handles).expect("a cage");
        let dots = cage
            .dots
            .iter()
            .map(|dot| {
                let at = dot.at.expect("in sight");
                (left + at.0 * wide, top + at.1 * tall)
            })
            .collect();
        (dots, cage.canvas.0 / wide)
    })
}

/// The pointer pressed at `from` in the window, taken to `to` and let go there.
fn staged_drag(cx: &mut VisualTestContext, from: Pt, to: Pt) {
    let at = |(x, y): Pt| point(px(x as f32), px(y as f32));
    cx.simulate_mouse_down(at(from), MouseButton::Left, Modifiers::none());
    if from != to {
        let half = ((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
        for place in [half, to] {
            cx.simulate_mouse_move(at(place), Some(MouseButton::Left), Modifiers::none());
        }
    }
    cx.simulate_mouse_up(at(to), MouseButton::Left, Modifiers::none());
}

/// A joint of a skinned mesh dragged on the stage, as the pointer does it, with kerfd behind:
/// one drag is one edit, of the clip's `handles` alone, that puts the joint under the pointer
/// where it was let go to half a pixel, and one Undo takes back; a press that does not move is
/// none. For a clip as it is, one placed, turned and scaled, one under a parent, and one whose
/// handles are keyframed, with the playhead between two keys.
#[gpui::test]
fn a_cage_s_joint_dragged_on_the_stage_is_one_edit_that_puts_it_under_the_pointer(
    cx: &mut TestAppContext,
) {
    let project = tempfile::Builder::new()
        .prefix("kq-cage")
        .tempdir()
        .unwrap();
    let folder = project.path().to_owned();
    skinned_sheet(&folder.join("assets"));
    std::fs::write(
        folder.join("project.kerf"),
        "kerf 1\nproject name=\"Cage\"\n\
         sequence s1 rate=24 size=640x360 audio=48000\n\
         \x20 track V1 video\n\
         \x20   clip plain gen=mesh@1 at=0f dur=48f\n\
         \x20     set file=\"assets/cage.gltf\" height=0.5\n\
         \x20 track V2 video\n\
         \x20   clip turned gen=mesh@1 at=0f dur=48f\n\
         \x20     set file=\"assets/cage.gltf\" height=0.4 x=0.2 y=-0.1 z=0.4 rotate_x=20 rotate_y=30 scale=1.5 handles=\"bottom:0.05,0,0 1:0,0,0.1\"\n\
         \x20 track V3 video\n\
         \x20   clip rig gen=null@1 at=0f dur=48f\n\
         \x20     set x=-0.25 y=0.1 z=0.5 rotate_y=-25\n\
         \x20 track V4 video\n\
         \x20   clip led gen=mesh@1 at=0f dur=48f parent=rig\n\
         \x20     set file=\"assets/cage.gltf\" height=0.4 rotate_x=10 scale=0.8\n\
         \x20 track V5 video\n\
         \x20   clip keyed gen=mesh@1 at=0f dur=48f\n\
         \x20     set file=\"assets/cage.gltf\" height=0.3 x=-0.3 y=-0.25 handles={0f:top:0,0,0 24f:top:0.2,0,0:ease}\n",
    )
    .unwrap();
    let (window, cx) = cx.add_window_view(|window, cx| {
        let session = Session::open(Some(folder), Some(kerfd()), Prefs::default(), window, cx);
        let stage = cx.new(|cx| StageView::new(session.clone(), window, cx));
        Staged { session, stage }
    });
    let (session, stage) = window.read_with(cx, |staged, _| {
        (staged.session.clone(), staged.stage.clone())
    });
    staged_until(cx, &session, "the project", |session| {
        session.connected() && session.timeline().has_clips()
    });
    let far = |a: Pt, b: Pt| (a.0 - b.0).hypot(a.1 - b.1);
    let entries = |text: &Value| -> Vec<String> {
        let text = text.as_str().expect("a text");
        text.split([' ', ';']).map(str::to_owned).collect()
    };

    // The clip, the joint dragged, how far in the window's points, and what the clip's
    // handles are to say after: each entry as it was, or `*` for the joint's own.
    let drags: [(&str, usize, Pt, &[&str]); 3] = [
        // `middle` is under the gizmo's middle: the press is the cage's.
        ("plain", 2, (60.0, -35.0), &["2:*"]),
        ("turned", 0, (-48.0, 22.0), &["bottom:*", "1:0,0,0.1"]),
        ("led", 1, (37.0, 41.0), &["1:*"]),
    ];
    for (clip, which, by, said) in drags {
        session.update(cx, |session, cx| {
            session.selection = vec![clip.to_owned()];
            cx.notify();
        });
        let (before, per_point) = staged_dots(cx, &session, &stage, clip);
        let (revision, (handles, rest)) = session.read_with(cx, |session, _| {
            (session.revision(), staged_props(session, clip))
        });
        if clip == "plain" {
            let gizmo = session.read_with(cx, |session, _| {
                gizmo_for_clip(session.timeline(), clip, 0.0, None).expect("a gizmo")
            });
            let picture = stage.read_with(cx, |stage, _| stage.picture_bounds().unwrap());
            let middle = (
                f64::from(f32::from(picture.origin.x))
                    + gizmo.origin.0 * f64::from(f32::from(picture.size.width)),
                f64::from(f32::from(picture.origin.y))
                    + gizmo.origin.1 * f64::from(f32::from(picture.size.height)),
            );
            assert!(far(before[2], middle) < 1e-3, "{:?} {middle:?}", before[2]);
        }
        let from = before[which];
        // A press let go where it was, and one let go nearer than a drag starts: no edit.
        staged_drag(cx, from, from);
        staged_drag(cx, from, (from.0 + 2.0, from.1));
        let to = (from.0 + by.0, from.1 + by.1);
        staged_drag(cx, from, to);
        staged_until(cx, &session, "the drag's edit", |session| {
            session.revision() != revision
        });
        let (after, _) = staged_dots(cx, &session, &stage, clip);
        session.read_with(cx, |session, _| {
            assert_eq!(
                session.revision(),
                revision + 1,
                "{clip}: one drag, one edit"
            );
            assert!(!session.state.playing, "{clip}: the press was the cage's");
            let (now, rest_now) = staged_props(session, clip);
            assert_eq!(rest_now, rest, "{clip}: only its handles");
            let now = entries(&now);
            assert_eq!(now.len(), said.len(), "{clip}: {now:?}");
            for (entry, said) in now.iter().zip(said) {
                match said.strip_suffix('*') {
                    Some(named) => assert!(entry.starts_with(named), "{clip}: {now:?}"),
                    None => assert_eq!(entry, said, "{clip}: {now:?}"),
                }
            }
        });
        // Under the pointer where it was let go, and every other joint where it was.
        let off = far(after[which], to);
        assert!(
            off < 0.5 && off * per_point < 0.5,
            "{clip}: let go at {to:?}, it is at {:?}",
            after[which]
        );
        for (joint, (was, is)) in before.iter().zip(&after).enumerate() {
            assert!(
                joint == which || far(*was, *is) < 1e-6,
                "{clip}: joint {joint}"
            );
        }
        // One Undo takes the drag back.
        session.update(cx, |session, _| session.undo());
        staged_until(cx, &session, "the drag undone", |session| {
            staged_props(session, clip).0 == handles
        });
        let (back, _) = staged_dots(cx, &session, &stage, clip);
        assert!(far(back[which], from) < 1e-6, "{clip}: undone");
        // kerfd answers in order: whatever else the drag sent has been refused by now.
        let refused = session.read_with(cx, |session, _| {
            let said = session.state.notices.iter();
            said.filter(|notice| notice.error)
                .map(|notice| notice.text.clone())
                .collect::<Vec<_>>()
        });
        assert!(
            refused.is_empty(),
            "{clip}: one drag sent more: {refused:?}"
        );
    }

    // Keyframed, the playhead half a second in, between the keys at 0 and at 24 frames: a key
    // is put at 12, and the two there were stay as they were.
    session.update(cx, |session, cx| {
        session.selection = vec!["keyed".to_owned()];
        session.seek(0.5, false);
        cx.notify();
    });
    let (before, per_point) = staged_dots(cx, &session, &stage, "keyed");
    let (revision, (handles, rest)) = session.read_with(cx, |session, _| {
        (session.revision(), staged_props(session, "keyed"))
    });
    let keys = |handles: &Value| -> Vec<(i64, String, String)> {
        let keys = handles.as_array().expect("keys");
        keys.iter()
            .map(|key| {
                (
                    key["frame"].as_i64().expect("a frame"),
                    key["value"].as_str().expect("a text").to_owned(),
                    key["interp"].as_str().expect("a curve").to_owned(),
                )
            })
            .collect()
    };
    let were = keys(&handles);
    assert_eq!(
        were,
        [
            (0, "top:0,0,0".to_owned(), "linear".to_owned()),
            (24, "top:0.2,0,0".to_owned(), "ease".to_owned())
        ]
    );
    let from = before[1];
    let to = (from.0 - 30.0, from.1 + 26.0);
    staged_drag(cx, from, to);
    staged_until(cx, &session, "the drag's edit", |session| {
        session.revision() != revision
    });
    let (after, _) = staged_dots(cx, &session, &stage, "keyed");
    session.read_with(cx, |session, _| {
        assert_eq!(session.revision(), revision + 1);
        let (now, rest_now) = staged_props(session, "keyed");
        assert_eq!(rest_now, rest);
        let now = keys(&now);
        assert_eq!(now.len(), 3, "{now:?}");
        assert_eq!((&now[0], &now[2]), (&were[0], &were[1]));
        assert_eq!((now[1].0, now[1].2.as_str()), (12, "linear"), "{now:?}");
        assert!(
            now[1].1.starts_with("top:") && !now[1].1.contains(';'),
            "{now:?}"
        );
        assert!(session.state.notices.iter().all(|notice| !notice.error));
    });
    let off = far(after[1], to);
    assert!(
        off < 0.5 && off * per_point < 0.5,
        "keyed: let go at {to:?}, it is at {:?}",
        after[1]
    );
    session.update(cx, |session, _| session.undo());
    staged_until(cx, &session, "the key undone", |session| {
        staged_props(session, "keyed").0 == handles
    });
}

#[test]
fn typed_transport_reasons_match_json_and_scale_cache_is_deterministic() {
    assert_eq!(
        kerf_editor::stage::WIDE_FROM,
        kerf_editor::theme::layout::WIDE
    );

    // Typed transport_reasons_typed must match JSON transport_reasons across states.
    for (connected, preview_required, preview_renderable) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let json_ctx = json!({
            "connected": connected,
            "previewRequired": preview_required,
            "previewRenderable": preview_renderable,
        });
        let typed_ctx = kerf_bridge::CommandContext {
            connected,
            preview_required,
            preview_renderable,
            ..Default::default()
        };
        assert_eq!(
            kerf_editor::stage::transport_reasons_typed(&typed_ctx),
            kerf_editor::stage::transport_reasons(&json_ctx),
            "connected={connected} preview_required={preview_required} preview_renderable={preview_renderable}"
        );
    }

    // Exercise AxisWeights LRU cache across >32 distinct target sizes and verify
    // cache hits and post-eviction rebuilds return bit-exact identical pixels.
    let (sw, sh) = (96u32, 64u32);
    let mut rgba = vec![0u8; (sw * sh * 4) as usize];
    for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        px[0] = ((i * 13) % 256) as u8;
        px[1] = ((i * 29) % 256) as u8;
        px[2] = ((i * 47) % 256) as u8;
        px[3] = 255;
    }
    let baseline = resample_bgra(&rgba, sw, sh, 48, 32).expect("baseline");
    for d in 10u32..48 {
        let _ = resample_bgra(&rgba, sw, sh, d, d).expect("evict");
    }
    let after_eviction = resample_bgra(&rgba, sw, sh, 48, 32).expect("after eviction");
    let cache_hit = resample_bgra(&rgba, sw, sh, 48, 32).expect("cache hit");
    assert_eq!(baseline, after_eviction);
    assert_eq!(baseline, cache_hit);
}
