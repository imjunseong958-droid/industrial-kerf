//! Pure keyframe helpers for Inspector keyframe authoring & `< ◇ >` navigation.

use editor_state::model::{EditKey, EditParam, Interp, ViewParam};
use serde_json::Value;

/// Converts clip-local time in seconds to a non-negative whole frame offset from the clip's start.
pub fn clip_frame_of(at: f64, fps: f64) -> i64 {
    if !at.is_finite() || !fps.is_finite() || fps <= 0.0 {
        return 0;
    }
    (at * fps).round().max(0.0) as i64
}

/// Whether `set` has an explicit keyframe at clip-local `frame`.
pub fn key_at_frame(set: Option<&ViewParam>, frame: i64) -> bool {
    set.is_some_and(|p| p.keys().iter().any(|k| k.frame == frame))
}

/// Greatest keyframe frame strictly before `frame`, if any.
pub fn prev_key_frame(set: Option<&ViewParam>, frame: i64) -> Option<i64> {
    set?.keys()
        .iter()
        .filter(|k| k.frame < frame)
        .map(|k| k.frame)
        .max()
}

/// Smallest keyframe frame strictly after `frame`, if any.
pub fn next_key_frame(set: Option<&ViewParam>, frame: i64) -> Option<i64> {
    set?.keys()
        .iter()
        .filter(|k| k.frame > frame)
        .map(|k| k.frame)
        .min()
}

/// Inserts or updates a keyframe at `frame` with `value`, preserving all existing keys
/// and inheriting interpolation from the preceding key (defaulting to `Interp::Linear`).
pub fn upsert_keyframe(set: Option<&ViewParam>, frame: i64, value: Value) -> EditParam {
    let frame = frame.max(0);
    let mut keys: Vec<EditKey> = set
        .map(ViewParam::keys)
        .unwrap_or(&[])
        .iter()
        .map(|k| EditKey {
            at: k.frame,
            value: k.value.clone(),
            interp: k.interp,
        })
        .collect();
    keys.sort_by_key(|k| k.at);
    if let Some(existing) = keys.iter_mut().find(|k| k.at == frame) {
        existing.value = value;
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
                value,
                interp,
            },
        );
    }
    EditParam::Keyed(keys)
}

/// Toggles a keyframe at `frame`:
/// - If a keyframe already exists at `frame`, deletes it (demoting back to static `current_value`
///   when no keys remain).
/// - Otherwise inserts a keyframe at `frame` holding `current_value`.
pub fn toggle_keyframe(set: Option<&ViewParam>, frame: i64, current_value: Value) -> EditParam {
    let frame = frame.max(0);
    if key_at_frame(set, frame) {
        let remaining: Vec<EditKey> = set
            .map(ViewParam::keys)
            .unwrap_or(&[])
            .iter()
            .filter(|k| k.frame != frame)
            .map(|k| EditKey {
                at: k.frame,
                value: k.value.clone(),
                interp: k.interp,
            })
            .collect();
        if remaining.is_empty() {
            EditParam::Value(current_value)
        } else {
            EditParam::Keyed(remaining)
        }
    } else {
        upsert_keyframe(set, frame, current_value)
    }
}
