//! Timeline Beat Grid & `snap=beat` targets derived from `state.media_indexes`.

use editor_state::model::Timeline;
use serde_json::Value;
use std::collections::BTreeMap;

/// Sequence-space beat, kick, and snare timestamps (seconds) collected from indexed media clips.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BeatGrid {
    pub beats: Vec<f64>,
    pub kicks: Vec<f64>,
    pub snares: Vec<f64>,
}

impl BeatGrid {
    pub fn is_empty(&self) -> bool {
        self.beats.is_empty() && self.kicks.is_empty() && self.snares.is_empty()
    }

    /// Deduplicated, sorted snap targets (in sequence seconds) across beats, kicks, and snares.
    pub fn all_targets(&self) -> Vec<f64> {
        let mut out = Vec::with_capacity(self.beats.len() + self.kicks.len() + self.snares.len());
        out.extend_from_slice(&self.beats);
        out.extend_from_slice(&self.kicks);
        out.extend_from_slice(&self.snares);
        dedup_sorted(&mut out, 1e-4);
        out
    }
}

fn read_times(obj: &Value, key: &str) -> Vec<f64> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_f64)
                .filter(|t| t.is_finite() && *t >= 0.0)
                .collect()
        })
        .unwrap_or_default()
}

fn dedup_sorted(times: &mut Vec<f64>, eps: f64) {
    times.sort_by(f64::total_cmp);
    let mut write = 0usize;
    for read in 0..times.len() {
        let t = times[read];
        if write == 0 || (t - times[write - 1]).abs() > eps {
            times[write] = t;
            write += 1;
        }
    }
    times.truncate(write);
}

/// Projects source-space `beats`, `kicks`, and `snares` from `media_indexes` onto
/// sequence-space timestamps for every enabled clip in `timeline` (respecting `source_in`,
/// `speed`, and clip span). Falls back to `onsets` when no explicit beats/drums exist.
pub fn collect_beat_grid(timeline: &Timeline, media_indexes: &BTreeMap<String, Value>) -> BeatGrid {
    let mut grid = BeatGrid::default();
    if media_indexes.is_empty() {
        return grid;
    }

    for track in &timeline.tracks {
        if !track.enabled || track.muted {
            continue;
        }
        for clip in &track.clips {
            if !clip.enabled || clip.duration <= 0.0 {
                continue;
            }
            let Some(source_id) = clip.source_id.as_deref().filter(|id| !id.is_empty()) else {
                continue;
            };
            let Some(index) = media_indexes.get(source_id) else {
                continue;
            };
            let speed = clip.speed.unwrap_or(1.0);
            if !speed.is_finite() || speed <= 0.0 {
                continue;
            }
            let src_in = clip.source_in.unwrap_or(0.0).max(0.0);
            let start = clip.timeline_start;
            let end = start + clip.duration;
            let project = |src_times: &[f64], dst: &mut Vec<f64>| {
                for &t_src in src_times {
                    if t_src + 1e-6 < src_in {
                        continue;
                    }
                    let t_seq = start + (t_src - src_in) / speed;
                    if t_seq >= start - 1e-6 && t_seq <= end + 1e-6 {
                        dst.push(t_seq.clamp(start, end));
                    }
                }
            };

            let beats = read_times(index, "beats");
            let kicks = read_times(index, "kicks");
            let snares = read_times(index, "snares");
            if beats.is_empty() && kicks.is_empty() && snares.is_empty() {
                let onsets = read_times(index, "onsets");
                project(&onsets, &mut grid.beats);
            } else {
                project(&beats, &mut grid.beats);
                project(&kicks, &mut grid.kicks);
                project(&snares, &mut grid.snares);
            }
        }
    }

    dedup_sorted(&mut grid.beats, 1e-3);
    dedup_sorted(&mut grid.kicks, 1e-3);
    dedup_sorted(&mut grid.snares, 1e-3);
    grid
}
