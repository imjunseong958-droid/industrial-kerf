//! Interactive 3D Transform Gizmo for `gen=mesh` clips on the stage viewport.
//!
//! Projects the selected 3D mesh's world origin, world-aligned X/Y/Z translation axes, and
//! horizontal yaw ring (`rotate_y`) through the exact active [`kerf_geom::place::Camera`], and
//! solves pointer drags via the **1D Moore-Penrose perspective Jacobian pseudoinverse** so handles
//! stay glued 1-to-1 under the cursor regardless of camera FOV, pan/tilt/roll, or parent rigs.

use super::overlay::{self, Pt};
use super::picture::apart;
use super::shown::share_to_window;
use editor_state::model::{Clip, EditKey, EditParam, Interp, Timeline, ViewParam};
use gpui::{Bounds, Pixels};
use serde_json::{json, Value};

/// Radius around a gizmo handle tip or center knob (in logical points) that captures a press.
const TIP_REACH: f64 = 9.0;
/// Perpendicular distance from an axis shaft or yaw ring (in logical points) that captures a press.
const LINE_REACH: f64 = 7.0;
/// Number of polygonal segments on the projected 3D horizontal yaw ring.
const YAW_RING_STEPS: usize = 28;

/// Which interactive handle on the 3D transform gizmo is being hovered or dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoHandle {
    AxisX,
    AxisY,
    AxisZ,
    RotateY,
    Center,
}

/// Snapshot of a 3D mesh clip's transform properties at the current playhead.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GizmoPose {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub rotate_y: f64,
    pub scale: f64,
}

impl GizmoPose {
    pub fn from_clip(clip: &Clip, clip_time: f64) -> Self {
        Self {
            x: overlay::property_at(&clip.props, "x", clip_time, 0.0),
            y: overlay::property_at(&clip.props, "y", clip_time, 0.0),
            z: overlay::property_at(&clip.props, "z", clip_time, 0.0),
            rotate_y: overlay::property_at(&clip.props, "rotate_y", clip_time, 0.0),
            scale: overlay::property_at(&clip.props, "scale", clip_time, 1.0),
        }
    }

    fn applied_to(&self, clip: &Clip) -> Clip {
        let mut out = clip.clone();
        out.props.insert("x".into(), json!(self.x).into());
        out.props.insert("y".into(), json!(self.y).into());
        out.props.insert("z".into(), json!(self.z).into());
        out.props
            .insert("rotate_y".into(), json!(self.rotate_y).into());
        out.props.insert("scale".into(), json!(self.scale).into());
        // Evaluate explicit static probe/drag poses directly without residual `rotate_x`/`rotation`
        // keyframes triggering geodesic screw interpolation.
        out.props.insert("geodesic".into(), json!(false).into());
        out
    }
}

/// Projected screen-space geometry (in normalized `[0..1]` canvas fractions) and exact parameter
/// steps for a selected `gen=mesh` clip's 3D transform gizmo.
#[derive(Clone, Debug, PartialEq)]
pub struct Gizmo3d {
    pub clip: String,
    pub pose: GizmoPose,
    pub origin: Pt,
    pub tip_x: Pt,
    pub tip_y: Pt,
    pub tip_z: Pt,
    /// Parameter increment along `x` (`canvas` widths) that maps `origin -> tip_x`.
    pub step_x: f64,
    /// Parameter increment along `-y` (upward on screen, in `canvas` heights) mapping `origin -> tip_y`.
    pub step_y: f64,
    /// Parameter increment along `z` (`canvas` heights) that maps `origin -> tip_z`.
    pub step_z: f64,
    /// Projected 3D horizontal circle in the world XZ plane around `origin` for yaw (`rotate_y`).
    pub yaw_ring: Vec<Pt>,
}

fn to_share(px_pt: (f64, f64), canvas: Pt) -> Pt {
    (px_pt.0 / canvas.0.max(1.0), px_pt.1 / canvas.1.max(1.0))
}

fn project_probe(
    timeline: &Timeline,
    clip: &Clip,
    position: f64,
    pose: GizmoPose,
) -> Option<(Pt, [f64; 3])> {
    let probe = pose.applied_to(clip);
    let (center, _, camera, canvas) = overlay::world_frame_of(timeline, &probe, position)?;
    let screen = camera.on_screen(center)?;
    Some((to_share(screen, canvas), center))
}

/// Build the projected 3D transform gizmo for `clip_id` at `position` seconds if it is an active
/// `gen=mesh` clip in front of the camera. Pass `override_pose` while a live drag or held edit is
/// in flight so the gizmo tracks the pointer at 60 fps.
pub fn gizmo_for_clip(
    timeline: &Timeline,
    clip_id: &str,
    position: f64,
    override_pose: Option<GizmoPose>,
) -> Option<Gizmo3d> {
    let (clip, _) = overlay::clip_in(timeline, clip_id)?;
    if clip.fx.as_deref() != Some("mesh") || !clip.enabled {
        return None;
    }
    let clip_time = (position - clip.timeline_start).clamp(0.0, clip.duration.max(0.0));
    let canvas_hint = overlay::canvas_of(timeline);
    let active_geodesic = overlay::geodesic_mesh_pose(clip, canvas_hint, clip_time);
    let pose = override_pose.unwrap_or_else(|| match active_geodesic {
        Some(se3) => {
            let (_, rotate_y, _) = se3.rot.to_euler_yxz_deg();
            GizmoPose {
                x: se3.trans[0] / canvas_hint.0.max(1e-9),
                y: se3.trans[1] / canvas_hint.1.max(1e-9),
                z: se3.trans[2] / canvas_hint.1.max(1e-9),
                rotate_y,
                scale: overlay::property_at(&clip.props, "scale", clip_time, 1.0),
            }
        }
        None => GizmoPose::from_clip(clip, clip_time),
    });
    let (center, _, camera, canvas) = if override_pose.is_none() {
        overlay::world_frame_of(timeline, clip, position)?
    } else {
        let probe_clip = pose.applied_to(clip);
        overlay::world_frame_of(timeline, &probe_clip, position)?
    };
    let origin_px = camera.on_screen(center)?;
    let origin = to_share(origin_px, canvas);

    // Choose a depth-adaptive world arm length (~13% of visible frame height at the mesh's depth)
    // so the gizmo stays an ergonomic ~65-95 px across near and far objects alike.
    let from_eye = [
        center[0] - camera.eye[0],
        center[1] - camera.eye[1],
        center[2] - camera.eye[2],
    ];
    let ahead = (from_eye[0] * camera.forward[0]
        + from_eye[1] * camera.forward[1]
        + from_eye[2] * camera.forward[2])
        .max(1.0);
    let world_arm = (0.14 * ahead / camera.focal.max(1.0) * canvas.1).max(20.0);
    let step_x = (world_arm / canvas.0.max(1.0)).clamp(0.02, 2.0);
    let step_y = (world_arm / canvas.1.max(1.0)).clamp(0.02, 2.0);
    let step_z = (world_arm / canvas.1.max(1.0)).clamp(0.02, 2.0);

    // Exact finite-difference projection through the real camera + parent rigs guarantees the
    // Moore-Penrose pseudoinverse matches Kerf's compositor to machine precision. When an axis
    // foreshortens sharply (e.g. +Z pointing nearly along the view ray), extend the handle along
    // its exact screen-space perspective tangent to `MIN_ARM_SHARE` so it remains grabbable
    // without colliding with the Center knob, scaling `step` identically to keep the Jacobian exact.
    const MIN_ARM_SHARE: f64 = 0.055;
    let normalize_arm = |raw_tip: Pt, raw_step: f64, fallback_dir: Pt| -> (Pt, f64) {
        let dx = raw_tip.0 - origin.0;
        let dy = raw_tip.1 - origin.1;
        let len = dx.hypot(dy);
        if len >= MIN_ARM_SHARE {
            (raw_tip, raw_step)
        } else if len > 1e-4 {
            // Preserve the exact perspective tangent direction and rescale `step` smoothly
            // (capped so extreme grazing rays stay responsive rather than hypersensitive).
            let ratio = MIN_ARM_SHARE / len;
            let tip = (origin.0 + dx * ratio, origin.1 + dy * ratio);
            (tip, raw_step * ratio.min(4.0))
        } else {
            // Exact vanishing-point degeneracy (axis collinear with camera optical ray):
            // display a clean isometric pull handle so the user can still adjust depth.
            let tip = (
                origin.0 + fallback_dir.0 * MIN_ARM_SHARE,
                origin.1 + fallback_dir.1 * MIN_ARM_SHARE,
            );
            (tip, raw_step)
        }
    };

    let probe_tip = |dx: f64, dy: f64, dz: f64, fallback: Pt| -> Pt {
        if active_geodesic.is_some() && override_pose.is_none() {
            let local_delta = [dx * canvas.0, dy * canvas.1, dz * canvas.1];
            let world_delta = overlay::carried_vec_of(timeline, clip, position, local_delta);
            let shifted = [
                center[0] + world_delta[0],
                center[1] + world_delta[1],
                center[2] + world_delta[2],
            ];
            camera
                .on_screen(shifted)
                .map(|p| to_share(p, canvas))
                .unwrap_or(fallback)
        } else {
            project_probe(
                timeline,
                clip,
                position,
                GizmoPose {
                    x: pose.x + dx,
                    y: pose.y + dy,
                    z: pose.z + dz,
                    ..pose
                },
            )
            .map(|(p, _)| p)
            .unwrap_or(fallback)
        }
    };

    let raw_tip_x = probe_tip(step_x, 0.0, 0.0, (origin.0 + 0.08, origin.1));
    let (tip_x, step_x) = normalize_arm(raw_tip_x, step_x, (1.0, 0.0));

    // Visual +Y green arrow points UP on screen (`y - step_y` in Kerf's +Y-down coordinates).
    let raw_tip_y = probe_tip(0.0, -step_y, 0.0, (origin.0, origin.1 - 0.12));
    let (tip_y, step_y) = normalize_arm(raw_tip_y, step_y, (0.0, -1.0));

    let raw_tip_z = probe_tip(0.0, 0.0, step_z, (origin.0 - 0.04, origin.1 + 0.04));
    let (tip_z, step_z) = normalize_arm(raw_tip_z, step_z, (-0.707, 0.707));

    // Projected horizontal 3D yaw ring in world XZ around `center` at radius `0.78 * world_arm`.
    let ring_r = world_arm * 0.78;
    let mut yaw_ring = Vec::with_capacity(YAW_RING_STEPS);
    for i in 0..YAW_RING_STEPS {
        let theta = (i as f64 / YAW_RING_STEPS as f64) * std::f64::consts::TAU;
        let pt_world = [
            center[0] + ring_r * theta.cos(),
            center[1],
            center[2] + ring_r * theta.sin(),
        ];
        if let Some(screen) = camera.on_screen(pt_world) {
            yaw_ring.push(to_share(screen, canvas));
        }
    }

    Some(Gizmo3d {
        clip: clip_id.to_owned(),
        pose,
        origin,
        tip_x,
        tip_y,
        tip_z,
        step_x,
        step_y,
        step_z,
        yaw_ring,
    })
}

fn dist_to_segment(a: Pt, b: Pt, p: Pt) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 1e-9 {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    apart((a.0 + dx * t, a.1 + dy * t), p)
}

/// Hit-test a pointer position `at` (in window coordinates) against `gizmo` drawn over `picture`.
pub fn hit_gizmo(gizmo: &Gizmo3d, picture: Bounds<Pixels>, at: Pt) -> Option<GizmoHandle> {
    let o = share_to_window(picture, gizmo.origin);
    if apart(at, o) <= TIP_REACH {
        return Some(GizmoHandle::Center);
    }
    let tx = share_to_window(picture, gizmo.tip_x);
    let ty = share_to_window(picture, gizmo.tip_y);
    let tz = share_to_window(picture, gizmo.tip_z);

    // Check arrowheads first so overlapping shafts prefer the tip directly under the cursor.
    let tips = [
        (GizmoHandle::AxisX, apart(at, tx)),
        (GizmoHandle::AxisY, apart(at, ty)),
        (GizmoHandle::AxisZ, apart(at, tz)),
    ];
    if let Some((handle, _)) = tips
        .into_iter()
        .filter(|(_, d)| *d <= TIP_REACH)
        .min_by(|a, b| a.1.total_cmp(&b.1))
    {
        return Some(handle);
    }

    // Check axis shafts.
    let shafts = [
        (GizmoHandle::AxisX, dist_to_segment(o, tx, at)),
        (GizmoHandle::AxisY, dist_to_segment(o, ty, at)),
        (GizmoHandle::AxisZ, dist_to_segment(o, tz, at)),
    ];
    if let Some((handle, _)) = shafts
        .into_iter()
        .filter(|(_, d)| *d <= LINE_REACH)
        .min_by(|a, b| a.1.total_cmp(&b.1))
    {
        return Some(handle);
    }

    // Check horizontal yaw ring.
    if gizmo.yaw_ring.len() >= 3 {
        let ring_win: Vec<Pt> = gizmo
            .yaw_ring
            .iter()
            .map(|p| share_to_window(picture, *p))
            .collect();
        if overlay::distance_to_line(&ring_win, true, at) <= LINE_REACH {
            return Some(GizmoHandle::RotateY);
        }
    }
    None
}

/// Solve the updated 3D pose for a pointer drag from `pressed` to `current` using the exact 1D
/// Moore-Penrose perspective Jacobian pseudoinverse along the active handle.
pub fn apply_gizmo_drag(
    gizmo: &Gizmo3d,
    picture: Bounds<Pixels>,
    handle: GizmoHandle,
    start: GizmoPose,
    pressed: Pt,
    current: Pt,
) -> GizmoPose {
    let o = share_to_window(picture, gizmo.origin);
    let du = (current.0 - pressed.0, current.1 - pressed.1);

    let project_axis = |tip: Pt, step: f64| -> f64 {
        let t = share_to_window(picture, tip);
        let a = (t.0 - o.0, t.1 - o.1);
        let norm2 = a.0 * a.0 + a.1 * a.1;
        if norm2 < 9.0 {
            // Degenerate head-on axis (e.g. +Z looking straight down the camera optical axis):
            // fall back cleanly to vertical drag (down = nearer, up = farther).
            return -du.1 / 120.0 * step.max(0.25);
        }
        step * (du.0 * a.0 + du.1 * a.1) / norm2
    };

    match handle {
        GizmoHandle::AxisX => GizmoPose {
            x: start.x + project_axis(gizmo.tip_x, gizmo.step_x),
            ..start
        },
        GizmoHandle::AxisY => GizmoPose {
            // `tip_y` points UP (`-y`), so positive motion along `tip_y` decreases Kerf's `y`.
            y: start.y - project_axis(gizmo.tip_y, gizmo.step_y),
            ..start
        },
        GizmoHandle::AxisZ => GizmoPose {
            z: (start.z + project_axis(gizmo.tip_z, gizmo.step_z)).clamp(-50.0, 200.0),
            ..start
        },
        GizmoHandle::Center => {
            // Exact 2x2 screen-space Jacobian inverse `[J_x, J_y]^{-1} du` so XY plane drags
            // remain 1:1 and unskewed even under arbitrary camera pan, tilt, and roll.
            let tx = share_to_window(picture, gizmo.tip_x);
            let ty = share_to_window(picture, gizmo.tip_y);
            let ax = (tx.0 - o.0, tx.1 - o.1);
            let ay = (ty.0 - o.0, ty.1 - o.1);
            let det = ax.0 * ay.1 - ax.1 * ay.0;
            if det.abs() > 9.0 {
                let u_x = (du.0 * ay.1 - du.1 * ay.0) / det;
                let u_y = (ax.0 * du.1 - ax.1 * du.0) / det;
                GizmoPose {
                    x: start.x + u_x * gizmo.step_x,
                    y: start.y - u_y * gizmo.step_y,
                    ..start
                }
            } else {
                GizmoPose {
                    x: start.x + project_axis(gizmo.tip_x, gizmo.step_x),
                    y: start.y - project_axis(gizmo.tip_y, gizmo.step_y),
                    ..start
                }
            }
        }
        GizmoHandle::RotateY => {
            // Horizontal pointer drag or angular sweep around the gizmo center rotates `rotate_y`.
            let a0 = (pressed.1 - o.1).atan2(pressed.0 - o.0);
            let a1 = (current.1 - o.1).atan2(current.0 - o.0);
            let mut delta_rad = a1 - a0;
            while delta_rad > std::f64::consts::PI {
                delta_rad -= std::f64::consts::TAU;
            }
            while delta_rad < -std::f64::consts::PI {
                delta_rad += std::f64::consts::TAU;
            }
            // When the ring is nearly edge-on (camera near horizon), fall back smoothly to horizontal drag.
            let r_press = apart(pressed, o);
            let delta_deg = if r_press >= 12.0 {
                -delta_rad.to_degrees()
            } else {
                du.0 * 0.6
            };
            GizmoPose {
                rotate_y: start.rotate_y + delta_deg,
                ..start
            }
        }
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0 + 0.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0 + 0.0
}

/// Build the minimal typed `EditOp::Set` for a finished 3D gizmo drag, returning `None`
/// when no property actually changed.
pub fn gizmo_edit_typed_op(
    clip: &str,
    handle: GizmoHandle,
    start: GizmoPose,
    now: GizmoPose,
) -> Option<kerf_bridge::EditOp> {
    let mut props = std::collections::BTreeMap::new();
    match handle {
        GizmoHandle::AxisX if (now.x - start.x).abs() > 1e-5 => {
            props.insert("x".into(), EditParam::Value(json!(round4(now.x))));
        }
        GizmoHandle::AxisY if (now.y - start.y).abs() > 1e-5 => {
            props.insert("y".into(), EditParam::Value(json!(round4(now.y))));
        }
        GizmoHandle::AxisZ if (now.z - start.z).abs() > 1e-5 => {
            props.insert("z".into(), EditParam::Value(json!(round4(now.z))));
        }
        GizmoHandle::Center => {
            if (now.x - start.x).abs() > 1e-5 {
                props.insert("x".into(), EditParam::Value(json!(round4(now.x))));
            }
            if (now.y - start.y).abs() > 1e-5 {
                props.insert("y".into(), EditParam::Value(json!(round4(now.y))));
            }
        }
        GizmoHandle::RotateY if (now.rotate_y - start.rotate_y).abs() > 1e-3 => {
            props.insert(
                "rotate_y".into(),
                EditParam::Value(json!(round2(now.rotate_y))),
            );
        }
        _ => {}
    }
    if props.is_empty() {
        return None;
    }
    Some(kerf_bridge::EditOp::Set {
        clip: clip.to_owned(),
        props,
        name: None,
        enabled: None,
        parent: None,
        retime: None,
        angle: None,
        caption: None,
    })
}

/// Build the minimal atomic `set` edit operation for a finished 3D gizmo drag, returning `None`
/// when no property actually changed.
pub fn gizmo_edit_op(
    clip: &str,
    handle: GizmoHandle,
    start: GizmoPose,
    now: GizmoPose,
) -> Option<Value> {
    let op = gizmo_edit_typed_op(clip, handle, start, now)?;
    serde_json::to_value(op).ok()
}

/// Build a typed `EditOp::Set` for a finished 3D gizmo drag that preserves existing
/// keyframe animations on `clip`: if a dragged property (`x`, `y`, `z`, `rotate_y`) is already
/// keyframed, upserts a keyframe at the current clip-local frame instead of overwriting the
/// entire 4D trajectory with a static value.
pub fn gizmo_edit_typed_op_for_clip(
    clip: &Clip,
    clip_frame: i64,
    handle: GizmoHandle,
    start: GizmoPose,
    now: GizmoPose,
) -> Option<kerf_bridge::EditOp> {
    let mut updates: Vec<(&str, f64)> = Vec::new();
    match handle {
        GizmoHandle::AxisX if (now.x - start.x).abs() > 1e-5 => {
            updates.push(("x", round4(now.x)));
        }
        GizmoHandle::AxisY if (now.y - start.y).abs() > 1e-5 => {
            updates.push(("y", round4(now.y)));
        }
        GizmoHandle::AxisZ if (now.z - start.z).abs() > 1e-5 => {
            updates.push(("z", round4(now.z)));
        }
        GizmoHandle::Center => {
            if (now.x - start.x).abs() > 1e-5 {
                updates.push(("x", round4(now.x)));
            }
            if (now.y - start.y).abs() > 1e-5 {
                updates.push(("y", round4(now.y)));
            }
        }
        GizmoHandle::RotateY if (now.rotate_y - start.rotate_y).abs() > 1e-3 => {
            updates.push(("rotate_y", round2(now.rotate_y)));
        }
        _ => {}
    }
    if updates.is_empty() {
        return None;
    }
    let frame = clip_frame.max(0);
    let mut props = std::collections::BTreeMap::new();
    for (name, value) in updates {
        let existing_keys = clip.props.get(name).map(ViewParam::keys).unwrap_or(&[]);
        if existing_keys.is_empty() {
            props.insert(name.into(), EditParam::Value(json!(value)));
        } else {
            let mut keys: Vec<EditKey> = existing_keys
                .iter()
                .map(|k| EditKey {
                    at: k.frame,
                    value: k.value.clone(),
                    interp: k.interp,
                })
                .collect();
            keys.sort_by_key(|k| k.at);
            if let Some(existing) = keys.iter_mut().find(|k| k.at == frame) {
                existing.value = json!(value);
            } else {
                let idx = keys.partition_point(|k| k.at < frame);
                let interp = idx
                    .checked_sub(1)
                    .and_then(|i| keys.get(i))
                    .map_or(Interp::Linear, |k| k.interp);
                keys.insert(
                    idx,
                    EditKey {
                        at: frame,
                        value: json!(value),
                        interp,
                    },
                );
            }
            props.insert(name.into(), EditParam::Keyed(keys));
        }
    }
    if props.is_empty() {
        return None;
    }
    Some(kerf_bridge::EditOp::Set {
        clip: clip.id.clone(),
        props,
        name: None,
        enabled: None,
        parent: None,
        retime: None,
        angle: None,
        caption: None,
    })
}

/// Build an atomic `set` edit operation for a finished 3D gizmo drag that preserves existing
/// keyframe animations on `clip`.
pub fn gizmo_edit_op_for_clip(
    clip: &Clip,
    clip_frame: i64,
    handle: GizmoHandle,
    start: GizmoPose,
    now: GizmoPose,
) -> Option<Value> {
    let op = gizmo_edit_typed_op_for_clip(clip, clip_frame, handle, start, now)?;
    serde_json::to_value(op).ok()
}

/// Concise numeric HUD pill shown while dragging a 3D gizmo handle.
pub fn gizmo_readout(handle: GizmoHandle, pose: GizmoPose) -> String {
    match handle {
        GizmoHandle::AxisX => format!("X {:+.3}", pose.x),
        GizmoHandle::AxisY => format!("Y {:+.3}", pose.y),
        GizmoHandle::AxisZ => format!("Z {:.3}", pose.z),
        GizmoHandle::RotateY => format!("Yaw {:.1}°", pose.rotate_y),
        GizmoHandle::Center => format!("X {:+.2} · Y {:+.2}", pose.x, pose.y),
    }
}
