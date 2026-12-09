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
#[derive(Clone)]
pub struct Program {
    pub(crate) sequence: Arc<SeqPlan>,
    /// The mixes of nested sequences played backward, made by the mixers of this program and
    /// kept for the others while it is.
    pub(crate) held: Arc<crate::mixer::Held>,
}

impl std::fmt::Debug for Program {
    /// The plan alone: what it holds is what any mixer of it would make again.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Program")
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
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
        let sequence = first_or(project, sequence)?;
        let mut planner = Planner::new(project, catalog, None);
        Ok(Self::of(planner.sequence(sequence, None)?.0))
    }

    fn of(sequence: Arc<SeqPlan>) -> Self {
        Self {
            sequence,
            held: Arc::default(),
        }
    }

    /// The sound of `sequence` as far as it can be mixed, and what could not be and was left
    /// out: a clip (its sound and effects), a track whose transitions cannot be, a bus's effect.
    /// For what hears one track, which a fault elsewhere should not silence; a render refuses
    /// what this leaves out ([`Self::new`]).
    pub fn lenient(
        project: &Project,
        catalog: &Catalog,
        sequence: Option<&str>,
    ) -> Result<(Self, Vec<PlanError>), PlanError> {
        let sequence = first_or(project, sequence)?;
        let mut planner = Planner::new(project, catalog, Some(Vec::new()));
        let (sequence, _) = planner.sequence(sequence, None)?;
        Ok((Self::of(sequence), planner.left.unwrap_or_default()))
    }

    /// How long the sequence is.
    pub fn duration(&self) -> Time {
        self.sequence.duration
    }

    /// The media files the sound reads, nested sequences' included, each once, in order.
    pub fn media(&self) -> Vec<&str> {
        fn walk<'a>(plan: &'a SeqPlan, into: &mut std::collections::BTreeSet<&'a str>) {
            for voice in plan.tracks.iter().flat_map(|track| &track.voices) {
                match &voice.source {
                    SourcePlan::Media(path) => {
                        into.insert(path);
                    }
                    SourcePlan::Nested(nested) => walk(nested, into),
                }
            }
        }
        let mut media = std::collections::BTreeSet::new();
        walk(&self.sequence, &mut media);
        media.into_iter().collect()
    }

    /// Where mixing samples `[from, to)` of the sequence reads each media file: spans of the
    /// file's samples, nested sequences' included, each widened by `margin` on both sides, as
    /// the stretch of the sequence each is read for is. That widening is what an effect looks
    /// ahead or a grain reaches back; a mixer reads further only where they reach further, so
    /// these are where to have a file's sound ready, not a bound on what is read.
    pub fn reads(&self, from: i64, to: i64, margin: i64) -> Vec<(&str, i64, i64)> {
        fn walk<'a>(
            plan: &'a SeqPlan,
            (from, to): (i64, i64),
            margin: i64,
            into: &mut Vec<(&'a str, i64, i64)>,
        ) {
            for voice in plan.tracks.iter().flat_map(|track| &track.voices) {
                let (lo, hi) = (voice.lo.max(from - margin), voice.hi.min(to + margin));
                if lo >= hi {
                    continue;
                }
                let (first, last) = voice.map.window(crate::time_of(lo), crate::time_of(hi));
                let span = (sample_of(first) - margin, sample_of(last) + margin);
                match &voice.source {
                    SourcePlan::Media(path) => into.push((path, span.0, span.1)),
                    SourcePlan::Nested(nested) => walk(nested, span, margin, into),
                }
            }
        }
        let mut reads = Vec::new();
        walk(&self.sequence, (from, to), margin, &mut reads);
        reads
    }

    /// The ids of the tracks heard, in order.
    pub fn tracks(&self) -> impl Iterator<Item = &str> {
        self.sequence.tracks.iter().map(|track| track.id.as_str())
    }

    /// Track `track` alone, as it feeds its bus: its clips with all they do to their sound, and
    /// none of the buses. `None` for a track that is not heard. It shares the mixes this
    /// program keeps.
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
            held: self.held.clone(),
        })
    }
}

/// Sequence `id` of `project`, or its first.
fn first_or<'a>(project: &'a Project, id: Option<&str>) -> Result<&'a Sequence, PlanError> {
    match id {
        Some(id) => project
            .sequence(id)
            .ok_or_else(|| PlanError::Invalid(format!("no sequence `{id}`"))),
        None => project
            .sequences
            .first()
            .ok_or_else(|| PlanError::Invalid("the project has no sequence".into())),
    }
}

struct Planner<'a> {
    project: &'a Project,
    catalog: &'a Catalog,
    /// The nested sequences being planned, outermost first; not the one planned first, which a
    /// render's graph does not count either.
    nesting: Vec<Id>,
    /// Nested sequences planned, by id and the angle they are heard by, each with how deep the
    /// sequences nested in it go (0 for none), so that one planned where it was shallow is
    /// planned again where reusing it would nest too deep.
    planned: HashMap<(Id, Option<Id>), (Arc<SeqPlan>, usize)>,
    /// What was left out, for a plan that leaves out what cannot be mixed rather than failing.
    left: Option<Vec<PlanError>>,
    /// How many were left out for where they were nested, which a plan reused elsewhere would
    /// not have to leave out.
    left_for_nesting: usize,
}

impl<'a> Planner<'a> {
    fn new(project: &'a Project, catalog: &'a Catalog, left: Option<Vec<PlanError>>) -> Self {
        Self {
            project,
            catalog,
            nesting: Vec::new(),
            planned: HashMap::new(),
            left,
            left_for_nesting: 0,
        }
    }

    /// Fail with `error`, or leave out what it is about.
    fn leave<T>(&mut self, error: PlanError, for_nesting: bool) -> Result<Option<T>, PlanError> {
        match &mut self.left {
            None => Err(error),
            Some(left) => {
                left.push(error);
                self.left_for_nesting += usize::from(for_nesting);
                Ok(None)
            }
        }
    }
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
    ) -> Result<(Arc<SeqPlan>, usize), PlanError> {
        let order = sequence.buses_in_order();
        let place = |id: &Id| order.iter().position(|bus| bus.id == *id);
        let lost = order.len();
        let mut buses = Vec::with_capacity(order.len());
        for bus in &order {
            let mut effects = Vec::new();
            for effect in bus.effects.iter().filter(|effect| effect.enabled) {
                match EffectPlan::lower(self.catalog, effect) {
                    Some(plan) => effects.push(plan),
                    None => {
                        let what = format!("effect `{}` on sound", effect.fx);
                        self.leave::<()>(unsupported(&bus.id, what), false)?;
                    }
                }
            }
            buses.push(BusPlan {
                to: bus.to.as_ref().map(|to| place(to).unwrap_or(lost)),
                gain: self.prop(&bus.params, "gain"),
                pan: self.prop(&bus.params, "pan"),
                effects,
            });
        }
        let mut tracks = Vec::new();
        // How deep the sequences nested in this one go.
        let mut depth = 0;
        for track in sequence.tracks.iter().filter(|track| heard(track, angle)) {
            let shown = match self.shown(track, sequence) {
                Ok(shown) => shown,
                Err(error) => {
                    self.leave::<()>(error, false)?;
                    continue;
                }
            };
            let mut voices = Vec::new();
            for item in shown {
                if item.clip.enabled
                    && let Some((voice, nested)) = self.voice(&item)?
                {
                    depth = depth.max(nested);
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
        let plan = SeqPlan {
            tracks,
            buses,
            duration: sequence.duration(),
        };
        Ok((Arc::new(plan), depth))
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

    /// A clip as it is heard, and how deep the sequences nested in what it plays go, counting
    /// it (0 for media); `None` for a clip not heard, which is not looked into further, as a
    /// render does not look into it.
    fn voice(&mut self, item: &Shown<'a>) -> Result<Option<(VoicePlan, usize)>, PlanError> {
        let clip = item.clip;
        let Some(map) = clip.time_map() else {
            return Ok(None);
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
        let (source, depth) = match &clip.content {
            Content::Media { media, .. } => {
                let Some(media) = self.project.media(media.as_str()) else {
                    let missing = format!("clip `{}` uses missing media", clip.id);
                    return self.leave(PlanError::Invalid(missing), false);
                };
                if media.audio.is_none() {
                    return Ok(None);
                }
                (SourcePlan::Media(media.path.clone()), 0)
            }
            Content::Sequence { sequence, .. } => {
                if self.nesting.len() >= MAX_NESTING || self.nesting.contains(sequence) {
                    let deep = unsupported(&clip.id, "sequences nested this deep");
                    return self.leave(deep, true);
                }
                let Some(nested) = self.project.sequence(sequence.as_str()) else {
                    let missing = format!("clip `{}` uses missing sequence `{sequence}`", clip.id);
                    return self.leave(PlanError::Invalid(missing), false);
                };
                let key = (sequence.clone(), clip.angle.clone());
                // Planned here, it would be planned one deeper than those planning it now.
                let room = MAX_NESTING - self.nesting.len() - 1;
                let (plan, depth) = match self.planned.get(&key) {
                    Some((plan, depth)) if *depth <= room => (plan.clone(), *depth),
                    reused => {
                        let reused = reused.is_some();
                        let left = self.left_for_nesting;
                        self.nesting.push(sequence.clone());
                        let planned = self.sequence(nested, clip.angle.as_ref());
                        self.nesting.pop();
                        let planned = planned?;
                        // Kept only as it would be planned anywhere.
                        if !reused && self.left_for_nesting == left {
                            self.planned.insert(key, planned.clone());
                        }
                        planned
                    }
                };
                (SourcePlan::Nested(plan), depth + 1)
            }
            Content::Generator { .. } | Content::Caption { .. } => return Ok(None),
        };
        let mut effects = Vec::new();
        for effect in clip.effects.iter().filter(|effect| effect.enabled) {
            match EffectPlan::lower(self.catalog, effect) {
                Some(plan) => effects.push(plan),
                None => {
                    let what = format!("effect `{}` on sound", effect.fx);
                    return self.leave(unsupported(&clip.id, what), false);
                }
            }
        }
        let fade = |fade: Option<(Time, Time, bool)>| {
            fade.map(|(start, end, equal_power)| Fade {
                start: sample_of(start),
                end: sample_of(end),
                equal_power,
            })
        };
        let voice = VoicePlan {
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
        };
        Ok(Some((voice, depth)))
    }
}
