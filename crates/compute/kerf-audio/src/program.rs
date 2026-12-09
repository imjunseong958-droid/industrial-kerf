//! A sequence's sound as the model says it: the clips heard, what each does to its sound, and
//! where it goes. Made once; a [`Mixer`](crate::Mixer) plays it from any sample.
//!
//! A clip is heard over its span with its crossfades' handles, kept inside its media or nested
//! sequence, as FFmpeg's lowering (`kerf_core::program`) hears it: the same tracks (sound tracks
//! that are on and not muted, or the one track a clip holding the sequence names as its angle),
//! the same crossfades, the same parameters with the catalog's defaults.

use crate::curve::Fade;
use crate::fx::EffectPlan;
use crate::sample_of;
use kerf_model::{
    Catalog, Clip, Content, Domain, Id, Param, Project, Sequence, Time, TimeMap, Track, TrackKind,
    Value,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Nested sequences deeper than this are refused, as a render refuses them.
const MAX_NESTING: usize = 16;

/// Why a sequence's sound cannot be planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    Invalid(String),
    /// A clip, transition, or bus uses what sound has no meaning for.
    Unsupported {
        entity: String,
        what: String,
    },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(what) => f.write_str(what),
            Self::Unsupported { entity, what } => write!(f, "{entity}: {what} cannot be mixed"),
        }
    }
}

impl std::error::Error for PlanError {}

fn unsupported(entity: &Id, what: impl Into<String>) -> PlanError {
    PlanError::Unsupported {
        entity: entity.to_string(),
        what: what.into(),
    }
}

/// A sequence's sound, ready to mix.
#[derive(Clone, Debug)]
pub struct Program {
    pub(crate) sequence: Arc<SeqPlan>,
}

/// A sequence's sound: its tracks heard and its buses.
#[derive(Debug)]
pub(crate) struct SeqPlan {
    pub tracks: Vec<TrackPlan>,
    /// Each before the bus it feeds.
    pub buses: Vec<BusPlan>,
    pub duration: Time,
}

#[derive(Clone, Debug)]
pub(crate) struct TrackPlan {
    pub id: Id,
    /// The bus it feeds, by place in [`SeqPlan::buses`]; `None` for the mix. `Some` of a place
    /// past the buses for a bus that is not there, which nothing hears.
    pub to: Option<usize>,
    /// By where they are first heard.
    pub voices: Vec<VoicePlan>,
}

#[derive(Debug)]
pub(crate) struct BusPlan {
    pub to: Option<usize>,
    pub gain: Param,
    pub pan: Param,
    pub effects: Vec<EffectPlan>,
}

/// What a clip plays.
#[derive(Clone, Debug)]
pub(crate) enum SourcePlan {
    Media(String),
    /// A nested sequence's own mix.
    Nested(Arc<SeqPlan>),
}

/// A clip as it is heard.
#[derive(Clone, Debug)]
pub(crate) struct VoicePlan {
    /// Samples of its sequence it is heard over, `[lo, hi)`.
    pub lo: i64,
    pub hi: i64,
    /// Where its span starts with the handle before it, which its grains are counted from.
    pub from: Time,
    /// Its first frame: the zero of its own time, which its keyframes are read at.
    pub start: Time,
    pub map: TimeMap<'static>,
    pub source: SourcePlan,
    pub gain: Param,
    pub pan: Param,
    pub effects: Vec<EffectPlan>,
    pub fade_in: Option<Fade>,
    pub fade_out: Option<Fade>,
}

impl Program {
    /// The sound of `sequence` of `project` (the first when `None`).
    pub fn new(
        project: &Project,
        catalog: &Catalog,
        sequence: Option<&str>,
    ) -> Result<Self, PlanError> {
        let sequence = match sequence {
            Some(id) => project
                .sequence(id)
                .ok_or_else(|| PlanError::Invalid(format!("no sequence `{id}`")))?,
            None => project
                .sequences
                .first()
                .ok_or_else(|| PlanError::Invalid("the project has no sequence".into()))?,
        };
        let mut planner = Planner {
            project,
            catalog,
            nesting: vec![sequence.id.clone()],
            planned: HashMap::new(),
        };
        Ok(Self {
            sequence: planner.sequence(sequence, None)?,
        })
    }

    /// How long the sequence is.
    pub fn duration(&self) -> Time {
        self.sequence.duration
    }

    /// The ids of the tracks heard, in order.
    pub fn tracks(&self) -> impl Iterator<Item = &str> {
        self.sequence.tracks.iter().map(|track| track.id.as_str())
    }

    /// Track `track` alone, as it feeds its bus: its clips with all they do to their sound, and
    /// none of the buses. `None` for a track that is not heard.
    pub fn track(&self, track: &str) -> Option<Self> {
        let plan = self.sequence.tracks.iter().find(|plan| plan.id == track)?;
        Some(Self {
            sequence: Arc::new(SeqPlan {
                tracks: vec![TrackPlan {
                    to: None,
                    ..plan.clone()
                }],
                buses: Vec::new(),
                duration: self.sequence.duration,
            }),
        })
    }
}

struct Planner<'a> {
    project: &'a Project,
    catalog: &'a Catalog,
    nesting: Vec<Id>,
    /// Nested sequences planned, by id and the angle they are heard by.
    planned: HashMap<(Id, Option<Id>), Arc<SeqPlan>>,
}

/// A clip as a track shows it: its span with transition handles and the crossfades it plays
/// through.
struct Shown<'a> {
    clip: &'a Clip,
    from: Time,
    to: Time,
    fade_in: Option<(Time, Time, bool)>,
    fade_out: Option<(Time, Time, bool)>,
}

/// Whether `track` is heard: as it says, unless a clip holding its sequence names one track,
/// which is heard even when muted, as the sound of a camera not in use may be.
fn heard(track: &Track, angle: Option<&Id>) -> bool {
    if track.kind != TrackKind::Audio {
        return false;
    }
    match angle {
        Some(angle) => track.id == *angle,
        None => track.enabled && !track.muted,
    }
}

impl<'a> Planner<'a> {
    fn sequence(
        &mut self,
        sequence: &'a Sequence,
        angle: Option<&Id>,
    ) -> Result<Arc<SeqPlan>, PlanError> {
        let order = sequence.buses_in_order();
        let place = |id: &Id| order.iter().position(|bus| bus.id == *id);
        let lost = order.len();
        let mut buses = Vec::with_capacity(order.len());
        for bus in &order {
            let mut effects = Vec::new();
            for effect in bus.effects.iter().filter(|effect| effect.enabled) {
                effects.push(EffectPlan::lower(self.catalog, effect).ok_or_else(|| {
                    unsupported(&bus.id, format!("effect `{}` on sound", effect.fx))
                })?);
            }
            buses.push(BusPlan {
                to: bus.to.as_ref().map(|to| place(to).unwrap_or(lost)),
                gain: self.prop(&bus.params, "gain"),
                pan: self.prop(&bus.params, "pan"),
                effects,
            });
        }
        let mut tracks = Vec::new();
        for track in sequence.tracks.iter().filter(|track| heard(track, angle)) {
            let mut voices = Vec::new();
            for item in self.shown(track, sequence)? {
                if item.clip.enabled
                    && let Some(voice) = self.voice(&item)?
                {
                    voices.push(voice);
                }
            }
            voices.sort_by_key(|voice| voice.lo);
            tracks.push(TrackPlan {
                id: track.id.clone(),
                to: track.bus.as_ref().map(|to| place(to).unwrap_or(lost)),
                voices,
            });
        }
        Ok(Arc::new(SeqPlan {
            tracks,
            buses,
            duration: sequence.duration(),
        }))
    }

    /// A property of a clip or bus, or the catalog's default.
    fn prop(&self, params: &kerf_model::Params, name: &str) -> Param {
        params.get(name).cloned().unwrap_or_else(|| {
            Param::Static(
                self.catalog
                    .prop(Domain::Audio, name)
                    .map_or(Value::Number(0.0), |def| def.default.clone()),
            )
        })
    }

    fn shown(&self, track: &'a Track, sequence: &Sequence) -> Result<Vec<Shown<'a>>, PlanError> {
        let mut shown: Vec<Shown<'a>> = track
            .clips
            .iter()
            .map(|clip| Shown {
                clip,
                from: clip.start,
                to: clip.end(),
                fade_in: None,
                fade_out: None,
            })
            .collect();
        for transition in &track.transitions {
            let (Some(from), Some(to)) = (
                track.clip_index(transition.from.as_str()),
                track.clip_index(transition.to.as_str()),
            ) else {
                continue;
            };
            let cut = track.clips[from].end();
            let (before, after) = transition.split_at_cut(sequence.rate);
            let (start, end) = (cut - before, cut + after);
            let fade = match transition.fx.as_str() {
                // A picture's transition, which sound does not fade through.
                "kernel.transition" => None,
                "crossfade" => {
                    let curve = match transition.params.get("curve") {
                        Some(Param::Static(Value::Enum(curve))) => curve.clone(),
                        _ => match self
                            .catalog
                            .fx("crossfade")
                            .and_then(|def| def.find("curve"))
                            .map(|def| &def.default)
                        {
                            Some(Value::Enum(curve)) => curve.clone(),
                            _ => String::new(),
                        },
                    };
                    Some((start, end, curve == "equal-power"))
                }
                other => {
                    return Err(unsupported(&transition.id, format!("transition `{other}`")));
                }
            };
            shown[from].to = end;
            shown[from].fade_out = fade;
            shown[to].from = start;
            shown[to].fade_in = fade;
        }
        Ok(shown)
    }

    fn source_length(&self, clip: &Clip) -> Option<Time> {
        match &clip.content {
            Content::Media { media, .. } => self.project.media(media.as_str()).map(|m| m.duration),
            Content::Sequence { sequence, .. } => self
                .project
                .sequence(sequence.as_str())
                .map(Sequence::duration),
            Content::Generator { .. } | Content::Caption { .. } => None,
        }
    }

    fn voice(&mut self, item: &Shown<'a>) -> Result<Option<VoicePlan>, PlanError> {
        let clip = item.clip;
        let Some(map) = clip.time_map() else {
            return Ok(None);
        };
        let source = match &clip.content {
            Content::Media { media, .. } => {
                let media = self.project.media(media.as_str()).ok_or_else(|| {
                    PlanError::Invalid(format!("clip `{}` uses missing media", clip.id))
                })?;
                if media.audio.is_none() {
                    return Ok(None);
                }
                SourcePlan::Media(media.path.clone())
            }
            Content::Sequence { sequence, .. } => {
                if self.nesting.len() >= MAX_NESTING || self.nesting.contains(sequence) {
                    return Err(unsupported(&clip.id, "sequences nested this deep"));
                }
                let nested = self.project.sequence(sequence.as_str()).ok_or_else(|| {
                    PlanError::Invalid(format!(
                        "clip `{}` uses missing sequence `{sequence}`",
                        clip.id
                    ))
                })?;
                let key = (sequence.clone(), clip.angle.clone());
                let plan = match self.planned.get(&key) {
                    Some(plan) => plan.clone(),
                    None => {
                        self.nesting.push(sequence.clone());
                        let plan = self.sequence(nested, clip.angle.as_ref());
                        self.nesting.pop();
                        let plan = plan?;
                        self.planned.insert(key, plan.clone());
                        plan
                    }
                };
                SourcePlan::Nested(plan)
            }
            Content::Generator { .. } | Content::Caption { .. } => return Ok(None),
        };
        // Heard over its span, kept inside the length of its media or nested sequence.
        let (mut lo, mut hi) = (item.from, item.to);
        if let Some(length) = self.source_length(clip) {
            let ends = (map.played_at(Time::ZERO), map.played_at(length));
            let (earliest, latest) = if map.is_reverse() {
                (ends.1, ends.0)
            } else {
                ends
            };
            lo = lo.max(earliest);
            hi = hi.min(latest);
        }
        let (lo, hi) = (sample_of(lo), sample_of(hi));
        if lo >= hi {
            return Ok(None);
        }
        let mut effects = Vec::new();
        for effect in clip.effects.iter().filter(|effect| effect.enabled) {
            effects.push(EffectPlan::lower(self.catalog, effect).ok_or_else(|| {
                unsupported(&clip.id, format!("effect `{}` on sound", effect.fx))
            })?);
        }
        let fade = |fade: Option<(Time, Time, bool)>| {
            fade.map(|(start, end, equal_power)| Fade {
                start: sample_of(start),
                end: sample_of(end),
                equal_power,
            })
        };
        Ok(Some(VoicePlan {
            lo,
            hi,
            from: item.from,
            start: clip.start,
            map: map.into_owned(),
            source,
            gain: self.prop(&clip.props, "gain"),
            pan: self.prop(&clip.props, "pan"),
            effects,
            fade_in: fade(item.fade_in),
            fade_out: fade(item.fade_out),
        }))
    }
}
