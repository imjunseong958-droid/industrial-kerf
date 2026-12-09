//! A program played: a tree of nodes, each pulled block by block for the samples after the last.
//!
//! The mix is the sum of what feeds it, a bus the sum of what feeds it through its effects, gain,
//! and pan, a track the sum of its clips, and a clip its source through its speed, gain, pan,
//! effects, and crossfades. Every bus has one place it feeds, so the graph is a tree and each
//! node is pulled by one other, in order: what a node holds (its effects' state, its grains, a
//! nested sequence's own mixer) is all it needs to carry on, wherever a block starts.
//!
//! A node whose effects look ahead reads what feeds it that much ahead: it is primed with that
//! many samples when it starts, whose output (before its start) it lets go.

use crate::curve::{amplitude, number, pan};
use crate::fx::Chain;
use crate::program::{Program, SeqPlan, SourcePlan, VoicePlan};
use crate::source::{Library, Reader};
use crate::stretch::{Input, Stretch, HOP, WINDOW};
use crate::{sample_of, time_of, CHANNELS, RATE};
use kerf_model::{Param, Time, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// A program's sound from some sample on, block by block.
pub struct Mixer {
    root: SeqNode,
    /// What the program keeps, kept while this plays though the program may not be.
    _held: Arc<Held>,
}

impl Mixer {
    /// `program` mixed from sample `at` of its sequence on, media read from `library`.
    pub fn new(program: &Program, library: Arc<dyn Library>, at: i64) -> Self {
        let held = Arc::downgrade(&program.held);
        Self {
            root: SeqNode::new(program.sequence.clone(), library, at, &held),
            _held: program.held.clone(),
        }
    }

    /// The next `out.len() / 2` frames of the mix, interleaved stereo.
    pub fn pull(&mut self, out: &mut [f32]) {
        self.root.pull(out);
    }

    /// The sample the next frame pulled plays at.
    pub fn position(&self) -> i64 {
        self.root.cursor
    }
}

impl Program {
    /// `frames` of the mix from sample `from` on, in one pass.
    pub fn render(&self, library: Arc<dyn Library>, from: i64, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * CHANNELS];
        Mixer::new(self, library, from).pull(&mut out);
        out
    }
}

/// What feeds the mix or a bus.
enum Node {
    Track(TrackNode),
    Bus(BusNode),
}

impl Node {
    /// The next frames of this node into `out`, replacing what it held.
    fn pull(&mut self, out: &mut [f32]) {
        match self {
            Self::Track(track) => track.pull(out),
            Self::Bus(bus) => bus.pull(out),
        }
    }
}

/// The nodes that feed bus `to` (the mix when `None`) of `plan`, starting at `at`.
fn feeding(
    plan: &Arc<SeqPlan>,
    library: &Arc<dyn Library>,
    to: Option<usize>,
    at: i64,
    seen: &mut Vec<usize>,
    held: &Weak<Held>,
) -> Vec<Node> {
    let mut nodes = Vec::new();
    for (index, track) in plan.tracks.iter().enumerate() {
        if track.to == to {
            nodes.push(Node::Track(TrackNode::new(
                plan.clone(),
                index,
                library.clone(),
                at,
                held.clone(),
            )));
        }
    }
    for (index, bus) in plan.buses.iter().enumerate() {
        // A bus fed by one it feeds is heard by neither.
        if bus.to == to && !seen.contains(&index) {
            seen.push(index);
            let children = feeding(plan, library, Some(index), at, seen, held);
            nodes.push(Node::Bus(BusNode::new(plan.clone(), index, children, at)));
        }
    }
    nodes
}

/// A sequence's mix.
struct SeqNode {
    cursor: i64,
    inputs: Vec<Node>,
    scratch: Vec<f32>,
}

impl SeqNode {
    fn new(plan: Arc<SeqPlan>, library: Arc<dyn Library>, at: i64, held: &Weak<Held>) -> Self {
        Self {
            inputs: feeding(&plan, &library, None, at, &mut Vec::new(), held),
            cursor: at,
            scratch: Vec::new(),
        }
    }

    fn pull(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        sum(&mut self.inputs, out, &mut self.scratch);
        self.cursor += (out.len() / CHANNELS) as i64;
    }
}

/// `out` plus what each of `inputs` gives for as many frames.
fn sum(inputs: &mut [Node], out: &mut [f32], scratch: &mut Vec<f32>) {
    scratch.resize(out.len(), 0.0);
    for input in inputs {
        input.pull(scratch);
        for (into, sample) in out.iter_mut().zip(scratch.iter()) {
            *into += *sample;
        }
    }
}

/// The amplitude of a gain in decibels; silence for one that is not a number or is endless (an
/// expression that divides by nought), which would otherwise stay in every filter after it.
fn gain_of(db: f64) -> f64 {
    let factor = amplitude(db);
    if factor.is_finite() {
        factor
    } else {
        0.0
    }
}

/// Gain and pan, read at times counted from `origin`, on frames starting at sample `at`.
fn level(frames: &mut [f32], at: i64, origin: Time, gain: &Param, pan_param: &Param) {
    match gain {
        Param::Static(Value::Number(db)) => {
            if *db != 0.0 {
                let factor = gain_of(*db) as f32;
                for sample in frames.iter_mut() {
                    *sample *= factor;
                }
            }
        }
        Param::Static(_) => {}
        gain => {
            for (index, frame) in frames.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let time = time_of(at + index as i64) - origin;
                let factor = gain_of(number(gain, time, 0.0));
                frame[0] = (f64::from(frame[0]) * factor) as f32;
                frame[1] = (f64::from(frame[1]) * factor) as f32;
            }
        }
    }
    match pan_param {
        Param::Static(Value::Number(p)) => {
            if *p != 0.0 {
                let (l, r) = pan(*p);
                for frame in frames.as_chunks_mut::<2>().0 {
                    frame[0] *= l as f32;
                    frame[1] *= r as f32;
                }
            }
        }
        Param::Static(_) => {}
        pan_param => {
            for (index, frame) in frames.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let time = time_of(at + index as i64) - origin;
                let (l, r) = pan(number(pan_param, time, 0.0));
                frame[0] = (f64::from(frame[0]) * l) as f32;
                frame[1] = (f64::from(frame[1]) * r) as f32;
            }
        }
    }
}

/// A bus: what feeds it, summed, through its effects, gain, and pan.
struct BusNode {
    plan: Arc<SeqPlan>,
    index: usize,
    inputs: Vec<Node>,
    chain: Chain,
    /// The sample its next output frame plays at; its inputs are `latency` ahead.
    cursor: i64,
    primed: bool,
    scratch: Vec<f32>,
}

impl BusNode {
    fn new(plan: Arc<SeqPlan>, index: usize, inputs: Vec<Node>, at: i64) -> Self {
        // A bus's parameters are keyed from its sequence's start.
        let chain = Chain::new(&plan.buses[index].effects, Time::ZERO);
        Self {
            plan,
            index,
            inputs,
            chain,
            cursor: at,
            primed: false,
            scratch: Vec::new(),
        }
    }

    fn pull(&mut self, out: &mut [f32]) {
        let latency = self.chain.latency() as i64;
        if !self.primed {
            self.primed = true;
            if latency > 0 {
                let mut ahead = vec![0.0; latency as usize * CHANNELS];
                sum(&mut self.inputs, &mut ahead, &mut self.scratch);
                self.chain.run(&mut ahead, self.cursor);
            }
        }
        out.fill(0.0);
        sum(&mut self.inputs, out, &mut self.scratch);
        if !self.chain.is_empty() {
            self.chain.run(out, self.cursor + latency);
        }
        let plan = self.plan.clone();
        let bus = &plan.buses[self.index];
        level(out, self.cursor, Time::ZERO, &bus.gain, &bus.pan);
        self.cursor += (out.len() / CHANNELS) as i64;
    }
}

/// A track: its clips, each while it is heard.
struct TrackNode {
    plan: Arc<SeqPlan>,
    index: usize,
    library: Arc<dyn Library>,
    /// The next clip to open, by place in the track's voices.
    next: usize,
    voices: Vec<VoiceNode>,
    cursor: i64,
    held: Weak<Held>,
}

impl TrackNode {
    fn new(
        plan: Arc<SeqPlan>,
        index: usize,
        library: Arc<dyn Library>,
        at: i64,
        held: Weak<Held>,
    ) -> Self {
        Self {
            plan,
            index,
            library,
            next: 0,
            voices: Vec::new(),
            cursor: at,
            held,
        }
    }

    fn pull(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let frames = (out.len() / CHANNELS) as i64;
        let end = self.cursor + frames;
        let voices = &self.plan.tracks[self.index].voices;
        while let Some(voice) = voices.get(self.next) {
            if voice.lo >= end {
                break;
            }
            if voice.hi > self.cursor {
                self.voices.push(VoiceNode::new(
                    self.plan.clone(),
                    (self.index, self.next),
                    &self.library,
                    voice.lo.max(self.cursor),
                    &self.held,
                ));
            }
            self.next += 1;
        }
        for voice in &mut self.voices {
            voice.add(out, self.cursor);
        }
        self.voices.retain(|voice| voice.cursor < voice.hi);
        self.cursor = end;
    }
}

/// How a clip reads its source.
enum Play {
    /// Sample for sample, forward or backward.
    Direct,
    /// At another speed, by grains.
    Stretched(Stretch),
}

/// A clip, heard from where it opened.
struct VoiceNode {
    plan: Arc<SeqPlan>,
    at: (usize, usize),
    input: Input,
    play: Play,
    /// Where its grains and its input are counted from.
    anchor: i64,
    chain: Chain,
    /// The sample its next output frame plays at, and where it stops being heard.
    cursor: i64,
    hi: i64,
    /// The sample its source is read at next: `cursor` plus its effects' latency.
    reading: i64,
    primed: bool,
    /// What it made for the last block.
    sound: Vec<f32>,
}

/// What a voice reads when its media or nested sequence has nothing to give.
struct Silence;

impl Reader for Silence {
    fn read(&mut self, _first: i64, out: &mut [f32]) {
        out.fill(0.0);
    }
}

impl VoiceNode {
    fn new(
        plan: Arc<SeqPlan>,
        at: (usize, usize),
        library: &Arc<dyn Library>,
        open: i64,
        held: &Weak<Held>,
    ) -> Self {
        let voice = &plan.tracks[at.0].voices[at.1];
        let anchor = sample_of(voice.from);
        let origin = sample_of(voice.map.source(voice.from));
        let reverse = voice.map.is_reverse();
        let direct = voice
            .map
            .speed()
            .constant()
            .is_some_and(|ratio| ratio.value().abs() == 1.0);
        let first = open - anchor;
        let play = if direct {
            Play::Direct
        } else {
            Play::Stretched(Stretch::new(voice.hi - anchor, first))
        };
        let reader: Box<dyn Reader> = match &voice.source {
            SourcePlan::Media(path) => library.open(path).unwrap_or_else(|| Box::new(Silence)),
            SourcePlan::Nested(nested) => {
                // Where the nested mix is first read, so that it starts there as a render of
                // that window starts it; a reversed clip reads it down from its far end.
                let margin = if direct { 0 } else { (2 * WINDOW + HOP) as i64 };
                let floor = if reverse {
                    let last = if direct {
                        voice.hi - anchor
                    } else {
                        position(voice, voice.hi - anchor).ceil() as i64
                    };
                    origin - last - margin
                } else {
                    let near = if direct {
                        first
                    } else {
                        position(voice, first).floor() as i64
                    };
                    origin + near - margin
                };
                Box::new(Nested::new(nested, library, floor, reverse, held))
            }
        };
        let chain = Chain::new(&voice.effects, voice.start);
        let hi = voice.hi;
        Self {
            // Grains reach back; a clip read sample for sample never does.
            input: Input::new(reader, origin, reverse, !direct),
            plan,
            at,
            play,
            anchor,
            chain,
            cursor: open,
            hi,
            reading: open,
            primed: false,
            sound: Vec::new(),
        }
    }

    fn voice(&self) -> &VoicePlan {
        &self.plan.tracks[self.at.0].voices[self.at.1]
    }

    /// The source through speed, gain, and pan for the next `out.len() / 2` samples read:
    /// silence once the clip is no longer heard.
    fn source(&mut self, out: &mut [f32]) {
        let frames = (out.len() / CHANNELS) as i64;
        let from = self.reading;
        let heard = (self.hi - from).clamp(0, frames);
        let (sounding, after) = out.split_at_mut(heard as usize * CHANNELS);
        after.fill(0.0);
        if heard > 0 {
            let k = from - self.anchor;
            match &mut self.play {
                Play::Direct => {
                    sounding.copy_from_slice(self.input.frames(k, k + heard));
                }
                Play::Stretched(stretch) => {
                    let plan = self.plan.clone();
                    let voice = &plan.tracks[self.at.0].voices[self.at.1];
                    stretch.fill(sounding, &mut self.input, |k| position(voice, k));
                }
            }
            let plan = self.plan.clone();
            let voice = &plan.tracks[self.at.0].voices[self.at.1];
            level(sounding, from, voice.start, &voice.gain, &voice.pan);
        }
        self.reading += frames;
    }

    /// Add this clip's sound to `out`, whose first frame plays at `at`, where it is heard.
    fn add(&mut self, out: &mut [f32], at: i64) {
        let end = (at + (out.len() / CHANNELS) as i64).min(self.hi);
        if end <= self.cursor {
            return;
        }
        let latency = self.chain.latency() as i64;
        if !self.primed {
            self.primed = true;
            if latency > 0 {
                let mut ahead = vec![0.0; latency as usize * CHANNELS];
                self.source(&mut ahead);
                self.chain.run(&mut ahead, self.cursor);
            }
        }
        let frames = end - self.cursor;
        // Kept from block to block, so that a block once as long allocates nothing.
        let mut sound = std::mem::take(&mut self.sound);
        sound.resize(frames as usize * CHANNELS, 0.0);
        let reading = self.reading;
        self.source(&mut sound);
        if !self.chain.is_empty() {
            self.chain.run(&mut sound, reading);
        }
        let voice = self.voice();
        let (fade_in, fade_out) = (voice.fade_in, voice.fade_out);
        if fade_in.is_some() || fade_out.is_some() {
            for (index, frame) in sound.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let n = self.cursor + index as i64;
                let mut gain = 1.0;
                if let Some(fade) = fade_in {
                    gain *= fade.gain(n, true);
                }
                if let Some(fade) = fade_out {
                    gain *= fade.gain(n, false);
                }
                frame[0] = (f64::from(frame[0]) * gain) as f32;
                frame[1] = (f64::from(frame[1]) * gain) as f32;
            }
        }
        let into = ((self.cursor - at) * CHANNELS as i64) as usize;
        for (out, sample) in out[into..].iter_mut().zip(&sound) {
            *out += *sample;
        }
        self.sound = sound;
        self.cursor = end;
    }
}

/// Which frame of its input a clip plays `k` frames after its anchor: how much source has played
/// by then since the anchor, in frames.
fn position(voice: &VoicePlan, k: i64) -> f64 {
    let speed = voice.map.speed();
    let zero = (voice.from - voice.start).seconds();
    let at = k as f64 / f64::from(RATE) + zero;
    (speed.played_seconds(at) - speed.played_seconds(zero)) * f64::from(RATE)
}

/// The mixes of nested sequences played backward that a program keeps, by the plan mixed, the
/// library it reads, and the sample it is mixed from: each the same whichever mixer made it.
/// Each holds its plan and library, so no other takes their place while it is kept.
#[derive(Default)]
pub(crate) struct Held(Mutex<HashMap<MixKey, Arc<Mutex<Mix>>>>);

/// Where a nested plan and a library are held, and the sample a mix of them starts at.
type MixKey = (usize, usize, i64);

/// A nested sequence's mix, rendered forward from `floor` as far as it is read.
struct Mix {
    plan: Arc<SeqPlan>,
    library: Arc<dyn Library>,
    held: Weak<Held>,
    floor: i64,
    mixer: Option<SeqNode>,
    /// Frames `[base, base + frames.len() / 2)` of the mix.
    base: i64,
    frames: Vec<f32>,
}

/// How much of a nested mix is rendered at once, and kept behind what is read.
const NESTED_CHUNK: i64 = 8192;

impl Mix {
    fn end(&self) -> i64 {
        self.base + (self.frames.len() / CHANNELS) as i64
    }

    /// Frames `[first, first + out.len() / 2)` of the mix; letting go of what is well behind
    /// them when `forget`.
    fn read(&mut self, first: i64, out: &mut [f32], forget: bool) {
        let last = first + (out.len() / CHANNELS) as i64;
        if self.mixer.is_none() || first < self.base {
            // Read before where it started: start again from there.
            let start = self.floor.min(first);
            let mixer = SeqNode::new(self.plan.clone(), self.library.clone(), start, &self.held);
            self.mixer = Some(mixer);
            self.base = start;
            self.frames.clear();
        }
        while self.end() < last {
            let from = self.frames.len();
            self.frames
                .resize(from + NESTED_CHUNK as usize * CHANNELS, 0.0);
            if let Some(mixer) = &mut self.mixer {
                mixer.pull(&mut self.frames[from..]);
            }
        }
        crate::source::copy_from(&self.frames, first - self.base, out);
        // Let go of a chunk at a time, so that what is kept moves seldom.
        if forget && first - 2 * NESTED_CHUNK > self.base {
            let drop = first - NESTED_CHUNK - self.base;
            self.frames.drain(..drop as usize * CHANNELS);
            self.base += drop;
        }
    }
}

/// A nested sequence's mix, read as a clip reads media. A clip that reads it forward mixes it as
/// it goes and lets go of what it has passed. One that reads it backward has had all of it
/// rendered by its first read, which the program keeps for every mixer of it to read: one that
/// starts anew (a picture drawing the sound about each of its frames, playback seeking) reads
/// what the first made.
struct Nested {
    mix: Arc<Mutex<Mix>>,
    reverse: bool,
}

impl Nested {
    fn new(
        plan: &Arc<SeqPlan>,
        library: &Arc<dyn Library>,
        floor: i64,
        reverse: bool,
        held: &Weak<Held>,
    ) -> Self {
        let mix = || {
            Arc::new(Mutex::new(Mix {
                plan: plan.clone(),
                library: library.clone(),
                held: held.clone(),
                floor,
                mixer: None,
                base: floor,
                frames: Vec::new(),
            }))
        };
        let kept = held.upgrade().filter(|_| reverse);
        let mix = match kept {
            Some(kept) => {
                let key = (
                    Arc::as_ptr(plan) as usize,
                    Arc::as_ptr(library).cast::<()>() as usize,
                    floor,
                );
                let mut kept = kept.0.lock().unwrap_or_else(PoisonError::into_inner);
                kept.entry(key).or_insert_with(mix).clone()
            }
            None => mix(),
        };
        Self { mix, reverse }
    }
}

impl Reader for Nested {
    fn read(&mut self, first: i64, out: &mut [f32]) {
        self.mix
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read(first, out, !self.reverse);
    }
}
