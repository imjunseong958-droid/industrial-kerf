//! The sound of a `kerf-model` program, as an FFmpeg filter graph.
//!
//! Lowers the sound of one sequence of a project to a graph FFmpeg mixes;
//! the picture is the compositor's (`kerf-compose`). Times stay exact until
//! they are printed: every position and duration is computed in flicks and
//! written with nine decimals, and sound is placed by sample. Clip
//! properties, effects, and crossfades are lowered from their catalog
//! definitions; anything without a lowering is reported as
//! [`ProgramError::Unsupported`] naming the item, never silently dropped.
//!
//! - Sound comes only from audio tracks.
//! - An audio crossfade plays across its cut using the clips' handles and
//!   fades both sides.
//! - A nested sequence's sound is mixed and placed like a clip's.

use crate::overlay::{atempo_filters, fmt};
use kerf_model::time::FLICKS_PER_SECOND;
use kerf_model::{
    Bezier, Catalog, Clip, Content, Domain, Id, Interp, Param, Project, Rate, Sequence, Time,
    Track, TrackKind, Value,
};
use std::collections::HashMap;

mod sound;

pub use sound::{program_sound, LiveBus, ProgramSound, SoundCut};

/// Output audio sample rate.
pub const SAMPLE_RATE: u32 = 48_000;

/// Nested sequences deeper than this are refused.
const MAX_NESTING: usize = 16;

#[derive(Clone, Debug, Default)]
pub struct ProgramOptions {
    /// The sequence to render; the first one when absent.
    pub sequence: Option<String>,
    /// Render only `[from, to)` of the sequence, as an output starting at 0.
    pub range: Option<(Time, Time)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompiledProgram {
    /// `ffmpeg -y <inputs> -filter_complex <graph> -map [audio]`; the caller
    /// appends the picture's input, codec arguments, the rate, and the output.
    pub argv: Vec<String>,
    pub filter_complex: String,
    /// What the graph reads, in the order of its inputs.
    pub inputs: Vec<SoundInput>,
    /// The same graph for inputs that are already what [`decoded_filters`] makes of them:
    /// a render keeps each clip's sound decoded, and mixes from those.
    pub decoded_filter: String,
    /// The label of the mix in either graph.
    pub mixed: String,
    pub duration: Time,
    pub rate: Rate,
    pub width: u32,
    pub height: u32,
}

/// A stretch of a media file's sound that a graph reads: `span` of it from `seek`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundInput {
    pub path: String,
    pub seek: Time,
    pub span: Time,
}

impl SoundInput {
    /// What FFmpeg is told before `-i` to read it.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if self.seek.is_positive() {
            args.extend(["-ss".to_owned(), secs(self.seek)]);
        }
        args.extend(["-t".to_owned(), secs(self.span)]);
        args
    }
}

/// The filters every media clip's sound starts with: `span` of what its input decodes to, as
/// stereo floats at [`SAMPLE_RATE`]. Nothing of the clip but how much of the file it reads is
/// in them, so what they make can be kept for as long as the file is the same.
pub fn decoded_filters(span: Time) -> String {
    format!(
        "atrim=start=0:end={},asetpts=PTS-STARTPTS,\
         aformat=sample_fmts=fltp:sample_rates={SAMPLE_RATE}:channel_layouts=stereo",
        secs(span)
    )
}

impl CompiledProgram {
    /// The output rate as FFmpeg reads it, `num/den`.
    pub fn rate_arg(&self) -> String {
        rate_arg(self.rate)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProgramError {
    #[error("{0}")]
    Invalid(String),
    #[error("{entity}: {what} cannot be rendered yet")]
    Unsupported { entity: String, what: String },
}

impl ProgramError {
    fn unsupported(entity: &Id, what: impl Into<String>) -> Self {
        Self::Unsupported {
            entity: entity.to_string(),
            what: what.into(),
        }
    }

    /// The clip, transition, or sequence the error is about.
    pub fn entity(&self) -> Option<&str> {
        match self {
            Self::Unsupported { entity, .. } => Some(entity),
            Self::Invalid(_) => None,
        }
    }
}

type Result<T> = std::result::Result<T, ProgramError>;

/// The sequence a render reads: `id`, or the first.
pub fn program_sequence<'a>(project: &'a Project, id: Option<&str>) -> Result<&'a Sequence> {
    match id {
        Some(id) => project
            .sequence(id)
            .ok_or_else(|| ProgramError::Invalid(format!("no sequence `{id}`"))),
        None => project
            .sequences
            .first()
            .ok_or_else(|| ProgramError::Invalid("the project has no sequence".into())),
    }
}

/// Compile `project` to a filter graph.
pub fn compile_program(
    project: &Project,
    catalog: &Catalog,
    options: &ProgramOptions,
) -> Result<CompiledProgram> {
    // Looks draw as the built-ins they stand for.
    let expanded = kerf_model::look::expand(project, catalog).map_err(ProgramError::Invalid)?;
    let project = &expanded;
    let sequence = program_sequence(project, options.sequence.as_deref())?;
    let (from, to) = match options.range {
        Some((from, to)) => {
            if from.is_negative() || to <= from {
                return Err(ProgramError::Invalid(
                    "a render range needs 0 <= from < to".into(),
                ));
            }
            (from, to)
        }
        None => (Time::ZERO, sequence.duration()),
    };
    if !to.is_positive() {
        return Err(ProgramError::Invalid(format!(
            "sequence `{}` is empty",
            sequence.id
        )));
    }
    let mut graph = Graph::new(project, catalog);
    let audio = graph.mix(sequence, from, to, None)?;
    let (width, height) = canvas(sequence);
    let filter_complex = graph.parts.join(";\n");
    let mut decoded = graph.parts;
    for (part, filters) in graph.decoded {
        decoded[part] = filters;
    }
    let mut argv = vec!["ffmpeg".to_owned(), "-y".to_owned()];
    for input in &graph.inputs {
        argv.extend(input.args());
        argv.extend(["-i".to_owned(), input.path.clone()]);
    }
    argv.extend([
        "-filter_complex".to_owned(),
        filter_complex.replace('\n', ""),
    ]);
    argv.extend(["-map".to_owned(), format!("[{audio}]")]);
    Ok(CompiledProgram {
        argv,
        filter_complex,
        inputs: graph.inputs,
        decoded_filter: decoded.join(";"),
        mixed: audio,
        duration: to - from,
        rate: sequence.rate,
        width,
        height,
    })
}

/// Exact seconds with nine decimals and no trailing zeros.
pub fn secs(time: Time) -> String {
    let flicks = i128::from(time.flicks());
    let per = i128::from(FLICKS_PER_SECOND);
    let nanos = (flicks.abs() * 1_000_000_000 + per / 2) / per;
    let sign = if flicks < 0 && nanos != 0 { "-" } else { "" };
    let text = format!(
        "{sign}{}.{:09}",
        nanos / 1_000_000_000,
        nanos % 1_000_000_000
    );
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Samples at [`SAMPLE_RATE`] in `time`, rounded.
pub fn samples(time: Time) -> i64 {
    let flicks = i128::from(time.flicks()) * i128::from(SAMPLE_RATE);
    let per = i128::from(FLICKS_PER_SECOND);
    ((flicks + per / 2).div_euclid(per)) as i64
}

pub fn rate_arg(rate: Rate) -> String {
    format!("{}/{}", rate.num(), rate.den())
}

/// The sequence frame size, made even for 4:2:0 output.
pub fn canvas(sequence: &Sequence) -> (u32, u32) {
    let even = |value: u32| (value.max(2) / 2) * 2;
    (even(sequence.width), even(sequence.height))
}

/// How a clip enters across a transition.
#[derive(Clone, Copy)]
enum Reveal {
    /// A picture's transition, which sound does not fade through.
    Picture,
    Crossfade {
        equal_power: bool,
    },
}

/// A clip as a track shows it: its span with transition handles and the
/// transitions it fades through.
struct Shown<'a> {
    clip: &'a Clip,
    from: Time,
    to: Time,
    fade_in: Option<(Reveal, Time, Time)>,
    fade_out: Option<(Reveal, Time, Time)>,
}

/// The decoded part of a shown clip inside a window, in its sequence's time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Portion {
    /// First decoded timeline time. Material before `lo` is decoded only so
    /// a transition that began before the window fades correctly.
    pub decode: Time,
    /// The part shown or heard, `[lo, hi)`.
    pub lo: Time,
    pub hi: Time,
}

impl Portion {
    /// Clip-relative offset of the first decoded frame.
    pub fn offset(&self, clip: &Clip) -> Time {
        clip.time_at(self.decode)
    }
}

impl Shown<'_> {
    /// The part of the item inside `[from, to)`, kept inside the `length`
    /// of its media or nested sequence.
    fn portion(&self, length: Option<Time>, from: Time, to: Time) -> Option<Portion> {
        let item = self;
        let mut lo = item.from.max(from);
        let mut hi = item.to.min(to);
        // Keep the source inside the media or nested sequence.
        if let Some(ends) = length.and_then(|length| {
            item.clip
                .played_at(Time::ZERO)
                .zip(item.clip.played_at(length))
        }) {
            let (earliest, latest) = if item.clip.speed().is_reverse() {
                (ends.1, ends.0)
            } else {
                ends
            };
            lo = lo.max(earliest);
            hi = hi.min(latest);
        }
        if lo >= hi {
            return None;
        }
        let mut decode = lo;
        // An outgoing clip fades only in a crossfade.
        let fade_out = item
            .fade_out
            .filter(|(reveal, ..)| matches!(reveal, Reveal::Crossfade { .. }));
        for (_, start, end) in [item.fade_in, fade_out].into_iter().flatten() {
            if start < lo && lo < end {
                decode = decode.min(start.max(item.from));
            }
        }
        Some(Portion { decode, lo, hi })
    }
}

/// A clip's sound in a graph, and the samples of its window it sounds from and to.
struct Sounding {
    label: String,
    start: i64,
    end: i64,
}

struct Graph<'a> {
    project: &'a Project,
    catalog: &'a Catalog,
    next: u32,
    parts: Vec<String>,
    /// The parts that begin with [`decoded_filters`], by their place in `parts`, as they are
    /// without them.
    decoded: Vec<(usize, String)>,
    inputs: Vec<SoundInput>,
    input_index: HashMap<(String, i64, i64), usize>,
    nesting: Vec<Id>,
}

impl<'a> Graph<'a> {
    fn new(project: &'a Project, catalog: &'a Catalog) -> Self {
        Self {
            project,
            catalog,
            next: 0,
            parts: Vec::new(),
            decoded: Vec::new(),
            inputs: Vec::new(),
            input_index: HashMap::new(),
            nesting: Vec::new(),
        }
    }

    fn label(&mut self, prefix: &str) -> String {
        let label = format!("{prefix}{}", self.next);
        self.next += 1;
        label
    }

    fn input(&mut self, path: &str, seek: Time, span: Time) -> usize {
        let key = (path.to_owned(), seek.flicks(), span.flicks());
        if let Some(index) = self.input_index.get(&key) {
            return *index;
        }
        let index = self.inputs.len();
        self.inputs.push(SoundInput {
            path: path.to_owned(),
            seek,
            span,
        });
        self.input_index.insert(key, index);
        index
    }

    // ---- tracks --------------------------------------------------------------

    fn shown(&self, track: &'a Track, rate: Rate) -> Result<Vec<Shown<'a>>> {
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
            let (before, after) = transition.split_at_cut(rate);
            let (start, end) = (cut - before, cut + after);
            let reveal = match transition.fx.as_str() {
                "dip" => {
                    let middle = start + Time::from_flicks((end - start).flicks() / 2);
                    shown[from].to = middle;
                    shown[to].from = middle;
                    continue;
                }
                "dissolve" | "wipe" => Reveal::Picture,
                "crossfade" => Reveal::Crossfade {
                    equal_power: self.choice(&transition.params, "crossfade", "curve")
                        == "equal-power",
                },
                other => {
                    return Err(ProgramError::unsupported(
                        &transition.id,
                        format!("transition `{other}`"),
                    ));
                }
            };
            shown[from].to = end;
            shown[from].fade_out = Some((reveal, start, end));
            shown[to].from = start;
            shown[to].fade_in = Some((reveal, start, end));
        }
        Ok(shown)
    }

    /// The part of `item` inside `[from, to)`, with its source bounds.
    fn portion(&self, item: &Shown, from: Time, to: Time) -> Option<Portion> {
        item.portion(self.source_length(item.clip), from, to)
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

    /// The source interval a portion reads, in source order.
    fn source_window(clip: &Clip, start: Time, end: Time) -> Option<(Time, Time)> {
        Some(clip.time_map()?.window(start, end))
    }

    // ---- picture ---------------------------------------------------------------

    fn nested(&self, clip: &Clip, id: &Id) -> Result<&'a Sequence> {
        if self.nesting.len() >= MAX_NESTING || self.nesting.contains(id) {
            return Err(ProgramError::unsupported(
                &clip.id,
                "sequences nested this deep",
            ));
        }
        self.project.sequence(id.as_str()).ok_or_else(|| {
            ProgramError::Invalid(format!("clip `{}` uses missing sequence `{id}`", clip.id))
        })
    }

    // ---- sound -------------------------------------------------------------------

    /// The sound of a sequence window: stereo at [`SAMPLE_RATE`], starting at 0.
    fn mix(
        &mut self,
        sequence: &'a Sequence,
        from: Time,
        to: Time,
        angle: Option<&Id>,
    ) -> Result<String> {
        let duration = to - from;
        let bed = self.label("bed");
        self.parts.push(format!(
            "aevalsrc=0:c=stereo:s={SAMPLE_RATE}:d={}[{bed}]",
            secs(duration)
        ));
        let mut inputs = vec![bed];
        // What feeds each bus, by its id.
        let mut feeding: HashMap<Id, Vec<String>> = HashMap::new();
        for track in &sequence.tracks {
            if !heard(track, angle) {
                continue;
            }
            let items = self.shown(track, sequence.rate)?;
            let mut sounds = Vec::new();
            for item in &items {
                if !item.clip.enabled {
                    continue;
                }
                let Some(portion) = self.portion(item, from, to) else {
                    continue;
                };
                sounds.extend(self.sound(item, &portion, from)?);
            }
            for lane in self.lanes(sounds, samples(duration)) {
                match &track.bus {
                    Some(bus) => feeding.entry(bus.clone()).or_default().push(lane),
                    None => inputs.push(lane),
                }
            }
        }
        for bus in sequence.buses_in_order() {
            let Some(fed) = feeding.remove(&bus.id) else {
                continue;
            };
            let bed = self.label("bed");
            self.parts.push(format!(
                "aevalsrc=0:c=stereo:s={SAMPLE_RATE}:d={}[{bed}]",
                secs(duration)
            ));
            let label = self.label("bus");
            let filters = bus_filters(self.catalog, bus, from)?;
            self.parts.push(format!(
                "[{bed}]{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0,asetpts=N/SR/TB{}{}[{label}]",
                fed.iter().map(|input| format!("[{input}]")).collect::<String>(),
                fed.len() + 1,
                if filters.is_empty() { "" } else { "," },
                filters,
            ));
            match &bus.to {
                Some(to) => feeding.entry(to.clone()).or_default().push(label),
                None => inputs.push(label),
            }
        }
        let mixed = self.label("mix");
        self.parts.push(format!(
            "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0,atrim=duration={},asetpts=PTS-STARTPTS[{mixed}]",
            inputs.iter().map(|input| format!("[{input}]")).collect::<String>(),
            inputs.len(),
            secs(duration)
        ));
        Ok(mixed)
    }

    /// The sounds of one track as streams as long as the window, `total` samples: as few as
    /// hold them with no two of a stream sounding at once.
    ///
    /// A track's clips play one after another, so its sounds are laid end to end in one stream,
    /// each padded with silence up to the sample the next starts on, and two where a crossfade
    /// has a clip start before the one before it stops. A mix then sums a stream or two for each
    /// track, which takes as long as the program is; padding every clip out to the whole program
    /// and summing them all took that long for each clip.
    fn lanes(&mut self, mut sounds: Vec<Sounding>, total: i64) -> Vec<String> {
        sounds.sort_by_key(|sound| sound.start);
        let mut lanes: Vec<Vec<Sounding>> = Vec::new();
        for sound in sounds {
            match lanes
                .iter_mut()
                .find(|lane| lane.last().is_some_and(|last| last.end <= sound.start))
            {
                Some(lane) => lane.push(sound),
                None => lanes.push(vec![sound]),
            }
        }
        let mut labels = Vec::new();
        for lane in lanes {
            let mut pieces = Vec::new();
            // Silence up to the first, counted in samples as everything after it is.
            if lane[0].start > 0 {
                let gap = self.label("gap");
                self.parts.push(format!(
                    "anullsrc=r={SAMPLE_RATE}:cl=stereo,atrim=end_sample={}[{gap}]",
                    lane[0].start
                ));
                pieces.push(gap);
            }
            for (index, sound) in lane.iter().enumerate() {
                let until = lane.get(index + 1).map_or(total, |next| next.start);
                let length = until - sound.start;
                let piece = self.label("piece");
                self.parts.push(format!(
                    "[{}]apad=whole_len={length},atrim=end_sample={length}[{piece}]",
                    sound.label
                ));
                pieces.push(piece);
            }
            if let [only] = pieces.as_slice() {
                labels.push(only.clone());
                continue;
            }
            let label = self.label("lane");
            self.parts.push(format!(
                "{}concat=n={}:v=0:a=1[{label}]",
                pieces
                    .iter()
                    .map(|piece| format!("[{piece}]"))
                    .collect::<String>(),
                pieces.len()
            ));
            labels.push(label);
        }
        labels
    }

    /// A clip's sound inside a window that starts at `window`, not yet placed in it; nothing
    /// for a clip with no sound, or less than a sample of it.
    fn sound(&mut self, item: &Shown, portion: &Portion, window: Time) -> Result<Option<Sounding>> {
        let clip = item.clip;
        let (start, end) = (samples(portion.lo - window), samples(portion.hi - window));
        if end <= start {
            return Ok(None);
        }
        let mut read = None;
        let input = match &clip.content {
            Content::Media { media, .. } => {
                let media = self.project.media(media.as_str()).ok_or_else(|| {
                    ProgramError::Invalid(format!("clip `{}` uses missing media", clip.id))
                })?;
                if media.audio.is_none() {
                    return Ok(None);
                }
                let (start, end) = Self::source_window(clip, portion.decode, portion.hi)
                    .expect("media clips have a source window; generators and captions do not");
                let index = self.input(&media.path, start, end - start);
                read = Some(end - start);
                format!("{index}:a")
            }
            Content::Sequence {
                sequence: nested, ..
            } => {
                let nested = self.nested(clip, nested)?;
                let (start, end) = Self::source_window(clip, portion.decode, portion.hi)
                    .expect("sequence clips have a source window; generators and captions do not");
                self.nesting.push(nested.id.clone());
                let label = self.mix(nested, start, end, clip.angle.as_ref())?;
                self.nesting.pop();
                label
            }
            Content::Generator { .. } | Content::Caption { .. } => return Ok(None),
        };
        let filters = sound_filters(
            self.catalog,
            clip,
            Crossfade::of(item.fade_in),
            Crossfade::of(item.fade_out),
            portion,
        )?;
        let label = self.label("sound");
        if let Some(rest) = read
            .and_then(|span| filters.strip_prefix(&decoded_filters(span)))
            .and_then(|rest| rest.strip_prefix(','))
        {
            self.decoded
                .push((self.parts.len(), format!("[{input}]{rest}[{label}]")));
        }
        self.parts.push(format!("[{input}]{filters}[{label}]"));
        Ok(Some(Sounding { label, start, end }))
    }

    // ---- parameters ------------------------------------------------------------

    fn choice(&self, params: &kerf_model::Params, fx: &str, name: &str) -> String {
        match params.get(name) {
            Some(Param::Static(Value::Enum(choice))) => choice.clone(),
            _ => match self
                .catalog
                .fx(fx)
                .and_then(|def| def.find(name))
                .map(|d| &d.default)
            {
                Some(Value::Enum(choice)) => choice.clone(),
                _ => String::new(),
            },
        }
    }
}

/// How a clip's sound fades across a crossfade, over `[start, end)` of its
/// sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crossfade {
    pub start: Time,
    pub end: Time,
    /// An equal-power curve rather than a linear one.
    pub equal_power: bool,
}

impl Crossfade {
    fn of(fade: Option<(Reveal, Time, Time)>) -> Option<Self> {
        match fade? {
            (Reveal::Crossfade { equal_power }, start, end) => Some(Self {
                start,
                end,
                equal_power,
            }),
            _ => None,
        }
    }

    fn reveal(self) -> (Reveal, Time, Time) {
        (
            Reveal::Crossfade {
                equal_power: self.equal_power,
            },
            self.start,
            self.end,
        )
    }
}

/// The filters that make one audio clip's sound, as a render mixes it,
/// before it is placed on its sequence.
///
/// The clip is decoded from `portion.decode`, and `[portion.lo,
/// portion.hi)` of it is heard: the chain outputs stereo at
/// [`SAMPLE_RATE`] starting at `lo`. A media clip's chain reads its
/// decoded samples timed from the first one; a nested sequence's reads the
/// sequence's mix from the time decoded. `fade_in` and `fade_out` are the
/// crossfades it plays through.
/// Whether `track` is heard in a mix: as it says, unless a clip holding its sequence names one track,
/// which is heard even when muted, as the sound of a camera not in use may be.
fn heard(track: &kerf_model::Track, angle: Option<&Id>) -> bool {
    if track.kind != TrackKind::Audio {
        return false;
    }
    match angle {
        Some(angle) => track.id == *angle,
        None => track.enabled && !track.muted,
    }
}

pub fn sound_filters(
    catalog: &Catalog,
    clip: &Clip,
    fade_in: Option<Crossfade>,
    fade_out: Option<Crossfade>,
    portion: &Portion,
) -> Result<String> {
    let mut filters = Vec::new();
    if let Content::Media { .. } = clip.content {
        let (start, end) = Graph::source_window(clip, portion.decode, portion.hi)
            .expect("media clips have a source window; generators and captions do not");
        filters.push(decoded_filters(end - start));
    }
    let speed = clip.speed();
    if speed.is_reverse() {
        filters.push("areverse".into());
    }
    // The sound of a ramp is made beforehand (`kerf_compose::ramps`), which leaves it at speed 1. One
    // that could not be keeps the length it should have, at its speed as one number.
    filters.extend(atempo_filters(speed.average(clip.duration)));
    let local = clip_time("t", portion.offset(clip));
    // Audio effects are still static-only, while clip `gain` and `pan` accept expressions too.
    if let Some((name, _)) = clip
        .props
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "gain" | "pan"))
        .chain(clip.effects.iter().flat_map(|effect| effect.params.iter()))
        .find(|(_, param)| matches!(param, Param::Expr(_)))
    {
        return Err(ProgramError::unsupported(
            &clip.id,
            format!("`{name}` as an expression: sound plays numbers and keyframes"),
        ));
    }
    push_gain_filter(
        &clip.id,
        &param(catalog, clip, Domain::Audio, "gain"),
        &local,
        &mut filters,
    )?;
    push_pan_filter(
        &clip.id,
        &param(catalog, clip, Domain::Audio, "pan"),
        &local,
        &mut filters,
    )?;
    filters.extend(audio_effects(catalog, clip)?);
    for (direction, fade) in [("in", fade_in), ("out", fade_out)] {
        let Some(Crossfade {
            start,
            end,
            equal_power,
        }) = fade
        else {
            continue;
        };
        // A fade in over before the first decoded sample leaves it all
        // heard.
        if direction == "in" && end <= portion.decode {
            continue;
        }
        filters.push(format!(
            "afade=t={direction}:st={}:d={}:curve={}",
            secs(start - portion.decode),
            secs(end - start),
            if equal_power { "qsin" } else { "tri" }
        ));
    }
    filters.push(format!(
        "atrim=start={}:duration={}",
        secs(portion.lo - portion.decode),
        secs(portion.hi - portion.lo)
    ));
    filters.push("asetpts=PTS-STARTPTS".into());
    Ok(filters.join(","))
}

/// The filters that start a sound `delay` samples into a stream `total`
/// long: how playback places a nested clip's sound inside its holder
/// (`sound`). A render lays a track's sounds end to end instead
/// ([`Graph::lanes`]).
fn place(delay: i64, total: Time) -> String {
    // `adelay` leaves the silence it adds before its first input frame
    // untimed, and times what follows from there, which `atrim` misreads
    // as the stream's end: count the samples instead.
    let delay = if delay > 0 {
        format!("adelay=delays={delay}S:all=1,asetpts=N/SR/TB,")
    } else {
        String::new()
    };
    format!(
        "{delay}apad,atrim=duration={},asetpts=PTS-STARTPTS",
        secs(total)
    )
}

/// The filters a clip's sound effects lower to, in order. A render and
/// playback both run these.
/// A bus's filters, for a stream timed from `from` on its sequence.
pub fn bus_filters(catalog: &Catalog, bus: &kerf_model::Bus, from: Time) -> Result<String> {
    let mut filters = audio_effects_of(catalog, &bus.id, &bus.effects)?;
    let local = clip_time("t", from);
    let number = |name: &str| -> Param {
        bus.params.get(name).cloned().unwrap_or_else(|| {
            Param::Static(
                catalog
                    .prop(Domain::Audio, name)
                    .map(|def| def.default.clone())
                    .unwrap_or(Value::Number(0.0)),
            )
        })
    };
    push_gain_filter(&bus.id, &number("gain"), &local, &mut filters)?;
    push_pan_filter(&bus.id, &number("pan"), &local, &mut filters)?;
    Ok(filters.join(","))
}

fn push_gain_filter(
    owner: &Id,
    gain: &Param,
    local: &str,
    filters: &mut Vec<String>,
) -> Result<()> {
    match gain {
        Param::Static(Value::Number(db)) if *db != 0.0 => {
            filters.push(format!("volume={}dB", fmt(*db)));
        }
        Param::Animated(_) => filters.push(format!(
            "volume='pow(10,({})/20)':eval=frame",
            expression(gain, local)
        )),
        Param::Expr(expr) => {
            let ff = expr.to_ffmpeg(local).ok_or_else(|| {
                ProgramError::unsupported(
                    owner,
                    "`gain` expression: sound expressions do not support `noise` or audio-reactive functions",
                )
            })?;
            filters.push(format!("volume='pow(10,({ff})/20)':eval=frame"));
        }
        _ => {}
    }
    Ok(())
}

fn push_pan_filter(owner: &Id, pan: &Param, local: &str, filters: &mut Vec<String>) -> Result<()> {
    // 0 dB center-normalized cosine stereo balance law:
    //   L(p) = min(1, sqrt(2) * cos((p+1)*pi/4)), R(p) = min(1, sqrt(2) * sin((p+1)*pi/4)), p in [-1, 1].
    // Guarantees exact 0.000 dB unity gain at center (p = 0) across static, animated, and expression pan,
    // eliminating the -3.01 dB jump when animating or keying pan through center.
    match pan {
        Param::Static(Value::Number(p)) if *p != 0.0 => {
            let clamped = p.clamp(-1.0, 1.0);
            let angle = (clamped + 1.0) * std::f64::consts::FRAC_PI_4;
            let l = (std::f64::consts::SQRT_2 * angle.cos()).min(1.0);
            let r = (std::f64::consts::SQRT_2 * angle.sin()).min(1.0);
            filters.push(format!("pan=stereo|c0={}*c0|c1={}*c1", fmt(l), fmt(r)));
        }
        Param::Animated(_) => {
            let p = format!("clip(({}),-1,1)", expression(pan, local));
            filters.push(format!(
                "aeval='val(0)*min(1,sqrt(2)*cos(({p}+1)*PI/4))|val(1)*min(1,sqrt(2)*sin(({p}+1)*PI/4))':c=stereo"
            ));
        }
        Param::Expr(expr) => {
            let ff = expr.to_ffmpeg(local).ok_or_else(|| {
                ProgramError::unsupported(
                    owner,
                    "`pan` expression: sound expressions do not support `noise` or audio-reactive functions",
                )
            })?;
            let p = format!("clip(({ff}),-1,1)");
            filters.push(format!(
                "aeval='val(0)*min(1,sqrt(2)*cos(({p}+1)*PI/4))|val(1)*min(1,sqrt(2)*sin(({p}+1)*PI/4))':c=stereo"
            ));
        }
        _ => {}
    }
    Ok(())
}

fn audio_effects(catalog: &Catalog, clip: &Clip) -> Result<Vec<String>> {
    audio_effects_of(catalog, &clip.id, &clip.effects)
}

fn audio_effects_of(
    catalog: &Catalog,
    owner: &Id,
    effects: &[kerf_model::Effect],
) -> Result<Vec<String>> {
    let mut filters = Vec::new();
    for effect in effects.iter().filter(|effect| effect.enabled) {
        let value = |name: &str| -> Result<f64> {
            match effect.params.get(name) {
                None => Ok(catalog
                    .fx(effect.fx.as_str())
                    .and_then(|fx| fx.find(name))
                    .and_then(|def| match def.default {
                        Value::Number(n) => Some(n),
                        _ => None,
                    })
                    .unwrap_or(0.0)),
                Some(Param::Static(Value::Number(n))) => Ok(*n),
                Some(_) => Err(ProgramError::unsupported(
                    owner,
                    format!("animated `{}` {name}", effect.fx),
                )),
            }
        };
        match effect.fx.as_str() {
            "audio.eq3" => {
                let (low, mid, high) = (value("low")?, value("mid")?, value("high")?);
                if low != 0.0 {
                    filters.push(format!("bass=g={}:f=250", fmt(low)));
                }
                if mid != 0.0 {
                    filters.push(format!("equalizer=f=1000:t=o:w=1:g={}", fmt(mid)));
                }
                if high != 0.0 {
                    filters.push(format!("treble=g={}:f=4000", fmt(high)));
                }
            }
            "audio.eq" => {
                let (lowcut, presence) = (value("lowcut_hz")?, value("presence_db")?);
                if lowcut > 0.0 {
                    filters.push(format!("highpass=f={}", fmt(lowcut)));
                }
                if presence != 0.0 {
                    filters.push(format!("equalizer=f=3000:t=q:w=1:g={}", fmt(presence)));
                }
            }
            "audio.limiter" => {
                // `alimiter` takes the limit as a linear level. Its
                // auto-level, which would raise everything back up to the
                // limit, is off, and it makes up for its look-ahead so the
                // sound stays on the picture.
                let (limit, release) = (value("limit_db")?, value("release_ms")?);
                let level = 10f64.powf(limit.clamp(-24.0, 0.0) / 20.0);
                filters.push(format!(
                    "alimiter=limit={}:release={}:level=false:latency=true",
                    fmt(level),
                    fmt(release.clamp(1.0, 8000.0))
                ));
            }
            "audio.compressor" => {
                let level = |db: f64| fmt(10f64.powf(db / 20.0));
                filters.push(format!(
                    "acompressor=threshold={}:ratio={}:attack={}:release={}:makeup={}",
                    level(value("threshold_db")?.clamp(-60.0, 0.0)),
                    fmt(value("ratio")?.clamp(1.0, 20.0)),
                    fmt(value("attack_ms")?.clamp(0.5, 500.0)),
                    fmt(value("release_ms")?.clamp(10.0, 2000.0)),
                    level(value("makeup_db")?.clamp(0.0, 24.0)),
                ));
            }
            "audio.gate" => {
                filters.push(format!(
                    "agate=threshold={}:ratio={}:attack={}:release={}",
                    fmt(10f64.powf(value("threshold_db")?.clamp(-80.0, 0.0) / 20.0)),
                    fmt(value("ratio")?.clamp(1.0, 20.0)),
                    fmt(value("attack_ms")?.clamp(0.5, 500.0)),
                    fmt(value("release_ms")?.clamp(10.0, 2000.0)),
                ));
            }
            "audio.deesser" => {
                filters.push(format!(
                    "deesser=i={}",
                    fmt(value("amount")?.clamp(0.0, 1.0))
                ));
            }
            "audio.denoise" => {
                filters.push(format!(
                    "afftdn=nr={}:nf={}",
                    fmt(value("reduction_db")?.clamp(0.01, 60.0)),
                    fmt(value("noise_db")?.clamp(-80.0, -20.0))
                ));
            }
            "audio.delay" => {
                let time = value("time_ms")?.clamp(1.0, 5000.0);
                let feedback = value("feedback")?.clamp(0.0, 0.9);
                let mix = value("mix")?.clamp(0.0, 1.0);
                // Each echo as far again and as much softer, as many as are still worth hearing.
                let echoes: Vec<(f64, f64)> = (1..=6)
                    .map(|index| (time * f64::from(index), feedback.powi(index) * mix))
                    .filter(|(at, level)| *at <= 90_000.0 && *level >= 0.01)
                    .collect();
                if !echoes.is_empty() {
                    let list = |pick: fn(&(f64, f64)) -> f64| {
                        echoes
                            .iter()
                            .map(|echo| fmt(pick(echo)))
                            .collect::<Vec<_>>()
                            .join("|")
                    };
                    filters.push(format!(
                        "aecho=in_gain=1:out_gain=1:delays={}:decays={}",
                        list(|echo| echo.0),
                        list(|echo| echo.1)
                    ));
                }
            }
            "audio.reverb" => {
                let size = value("size")?.clamp(0.0, 1.0);
                let mix = value("mix")?.clamp(0.0, 1.0);
                if mix > 0.0 {
                    // Close reflections at times that share no factor, so that they do not ring.
                    let base = 12.0 + size * 60.0;
                    let steps = [1.0, 1.7, 2.3, 3.1, 4.3, 5.9];
                    let delays: Vec<String> = steps.iter().map(|step| fmt(base * step)).collect();
                    let decays: Vec<String> = steps
                        .iter()
                        .map(|step| fmt(mix * (0.8 + size * 0.15).powf(step * 2.0)))
                        .collect();
                    filters.push(format!(
                        "aecho=in_gain=1:out_gain=1:delays={}:decays={}",
                        delays.join("|"),
                        decays.join("|")
                    ));
                }
            }
            other => {
                return Err(ProgramError::unsupported(
                    owner,
                    format!("effect `{other}` on sound"),
                ))
            }
        }
    }
    Ok(filters)
}

/// A clip property, or its catalog default.
fn param(catalog: &Catalog, clip: &Clip, domain: Domain, name: &str) -> Param {
    clip.props.get(name).cloned().unwrap_or_else(|| {
        Param::Static(
            catalog
                .prop(domain, name)
                .map(|def| def.default.clone())
                .unwrap_or(Value::Number(0.0)),
        )
    })
}

/// A clip-time expression: `variable` plus `offset` seconds.
fn clip_time(variable: &str, offset: Time) -> String {
    if offset == Time::ZERO {
        variable.to_owned()
    } else if offset.is_negative() {
        format!("({variable}-{})", secs(-offset))
    } else {
        format!("({variable}+{})", secs(offset))
    }
}

/// How many straight pieces a curve becomes in an FFmpeg expression, which cannot solve a cubic.
const CURVE_PIECES: usize = 16;

/// Where a curve is at each end of its [`CURVE_PIECES`] pieces.
fn curve_points(curve: Bezier) -> Vec<f64> {
    (0..=CURVE_PIECES)
        .map(|piece| curve.at(piece as f64 / CURVE_PIECES as f64))
        .collect()
}

/// A curve as an FFmpeg expression of `u`, in straight pieces.
fn curve_expression(curve: Bezier, u: &str) -> String {
    let points = curve_points(curve);
    let mut expr = fmt(points[CURVE_PIECES]);
    for piece in (0..CURVE_PIECES).rev() {
        let (low, high) = (points[piece], points[piece + 1]);
        let across = format!("({u}*{CURVE_PIECES}-{piece})");
        expr = format!(
            "if(lt({u},{}),({}+({})*{across}),{expr})",
            fmt((piece + 1) as f64 / CURVE_PIECES as f64),
            fmt(low),
            fmt(high - low)
        );
    }
    format!("({expr})")
}

/// A numeric parameter as an FFmpeg expression of clip time `tau`, with
/// the same interpolation curves as `Param::value_at`.
fn expression(param: &Param, tau: &str) -> String {
    let keys = match param {
        Param::Static(value) => return fmt(value.as_number().unwrap_or(0.0)),
        // The graph draws no expression: `no_expressions` refuses a clip that has one.
        Param::Expr(expression) => return fmt(expression.value_at(Time::ZERO)),
        Param::Animated(keys) => keys,
    };
    let value = |index: usize| keys[index].value.as_number().unwrap_or(0.0);
    let last = keys.len() - 1;
    let mut expr = fmt(value(last));
    for index in (0..last).rev() {
        let (left, right) = (&keys[index], &keys[index + 1]);
        let u = format!("(({tau}-{})/{})", secs(left.at), secs(right.at - left.at));
        let curve = match left.interp {
            Interp::Linear => u,
            Interp::Hold => "0".into(),
            Interp::EaseIn => format!("({u}*{u})"),
            Interp::EaseOut => format!("(1-(1-{u})*(1-{u}))"),
            Interp::Ease => format!("({u}*{u}*(3-2*{u}))"),
            Interp::Bezier(curve) => curve_expression(curve, &u),
        };
        let segment = format!(
            "({}+({})*{curve})",
            fmt(value(index)),
            fmt(value(index + 1) - value(index))
        );
        expr = format!("if(lt({tau},{}),{segment},{expr})", secs(right.at));
    }
    format!(
        "if(lt({tau},{}),{},{expr})",
        secs(keys[0].at),
        fmt(value(0))
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sound_effect_tests {
    use super::*;
    use kerf_lang::parse_document;

    /// The one clip of a document whose audio clip carries `effects`.
    fn clip_with(effects: &str) -> Clip {
        let text = format!(
            "kerf 1\nproject name=\"t\"\n\
             media m1 path=\"/media/a.wav\" rate=24 dur=00:01:00:00 audio=2ch@48000\n\
             sequence s1 rate=24 size=1920x1080 audio=48000\n\
             \x20 track A1 audio\n\
             \x20   clip a1 media=m1 src=0f at=0f dur=24f\n\
             {effects}"
        );
        let project = parse_document(&text, Catalog::builtin())
            .unwrap_or_else(|errors| panic!("{errors:?}"))
            .project;
        project.clip("a1").expect("a1").clone()
    }

    fn lowered(effects: &str) -> Vec<String> {
        audio_effects(Catalog::builtin(), &clip_with(effects)).expect("lowers")
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "a test runs the programs it checks, and git or FFmpeg to set itself up, and waits on each"
    )]
    fn ffmpeg_accepts_the_lowered_filters() {
        let chain = lowered(
            "      fx audio.eq lowcut_hz=80 presence_db=1.5\n      fx audio.limiter limit_db=-6 release_ms=200\n",
        )
        .join(",");
        let run = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:sample_rate=48000:duration=0.2")
            .args(["-af", &chain, "-f", "null", "-"])
            .output();
        let Ok(output) = run else {
            eprintln!("skipped: ffmpeg is not on PATH");
            return;
        };
        assert!(
            output.status.success(),
            "ffmpeg refused `{chain}`: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "verifies lowered audio expression gain and constant-power animated pan with real FFmpeg"
    )]
    fn audio_gain_expr_and_animated_constant_power_pan_lower_and_run_in_ffmpeg() {
        let clip = clip_with(
            "      set gain=(-4 + pulse(t, 128, 12) * (-6)) pan={0f:-0.8 12f:0.8:ease 24f:0:ease}\n",
        );
        let mut filters = Vec::new();
        push_gain_filter(&clip.id, &clip.props["gain"], "t", &mut filters)
            .expect("gain expr lowers");
        push_pan_filter(&clip.id, &clip.props["pan"], "t", &mut filters)
            .expect("animated pan lowers");
        assert!(filters[0].contains("volume=") && filters[0].contains("eval=frame"));
        assert!(filters[1].contains("aeval=") && filters[1].contains("cos("));

        let chain = filters.join(",");
        let run = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:sample_rate=48000:duration=0.3")
            .args([
                "-af",
                &format!("aformat=channel_layouts=stereo,{chain}"),
                "-f",
                "null",
                "-",
            ])
            .output();
        let Ok(output) = run else {
            eprintln!("skipped: ffmpeg is not on PATH");
            return;
        };
        assert!(
            output.status.success(),
            "ffmpeg refused `{chain}`: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // Expression pan also lowers, while unsupported `noise(...)` fails cleanly.
        let expr_clip = clip_with("      set pan=(sin(t*pi)*0.5)\n");
        let mut expr_filters = Vec::new();
        push_pan_filter(
            &expr_clip.id,
            &expr_clip.props["pan"],
            "t",
            &mut expr_filters,
        )
        .expect("expr pan lowers");
        assert!(expr_filters[0].contains("aeval="));

        let noise_clip = clip_with("      set gain=(noise(t)*3)\n");
        let mut noise_filters = Vec::new();
        assert!(push_gain_filter(
            &noise_clip.id,
            &noise_clip.props["gain"],
            "t",
            &mut noise_filters
        )
        .is_err());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "measures real FFmpeg RMS loudness to verify unity-center pan continuity"
    )]
    fn static_and_animated_pan_match_unity_center_and_balance_law() {
        let rms_db = |set_line: &str| -> Option<(f64, f64)> {
            let clip = clip_with(set_line);
            let mut filters = Vec::new();
            push_pan_filter(&clip.id, &clip.props["pan"], "t", &mut filters).expect("pan lowers");
            let af = if filters.is_empty() {
                "aformat=channel_layouts=stereo,astats=metadata=0:reset=0".to_owned()
            } else {
                format!(
                    "aformat=channel_layouts=stereo,{},astats=metadata=0:reset=0",
                    filters.join(",")
                )
            };
            let run = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-nostdin", "-f", "lavfi", "-i"])
                .arg("sine=frequency=440:sample_rate=48000:duration=0.3")
                .args(["-af", &af, "-f", "null", "-"])
                .output()
                .ok()?;
            assert!(
                run.status.success(),
                "ffmpeg failed on `{af}`: {}",
                String::from_utf8_lossy(&run.stderr)
            );
            let stderr = String::from_utf8_lossy(&run.stderr);
            let mut rms = Vec::new();
            for line in stderr.lines() {
                if let Some(rest) = line.split("RMS level dB:").nth(1)
                    && let Ok(val) = rest.trim().parse::<f64>()
                {
                    rms.push(val);
                }
            }
            // Channel 1, Channel 2, Overall -> return (L, R)
            (rms.len() >= 2).then(|| (rms[0], rms[1]))
        };

        let Some((s0_l, s0_r)) = rms_db("      set pan=0\n") else {
            eprintln!("skipped: ffmpeg is not on PATH");
            return;
        };
        let (a0_l, a0_r) = rms_db("      set pan={0f:0 24f:0}\n").unwrap();
        assert!(
            (s0_l - a0_l).abs() < 0.05 && (s0_r - a0_r).abs() < 0.05,
            "animated pan=0 must match static pan=0 unity gain: static=({s0_l:.3},{s0_r:.3}) vs anim=({a0_l:.3},{a0_r:.3})"
        );

        let (s5_l, s5_r) = rms_db("      set pan=0.5\n").unwrap();
        let (a5_l, a5_r) = rms_db("      set pan={0f:0.5 24f:0.5}\n").unwrap();
        assert!(
            (s5_l - a5_l).abs() < 0.05 && (s5_r - a5_r).abs() < 0.05,
            "animated pan=0.5 must match static pan=0.5 balance law: static=({s5_l:.3},{s5_r:.3}) vs anim=({a5_l:.3},{a5_r:.3})"
        );
    }
}
