//! The audio effects of the catalog (`audio.*`), as processors with state of their own.
//!
//! Each effect reads its parameters at its owner's time (a clip's own time, a bus's sequence
//! time) every [`CONTROL`](crate::CONTROL) samples, counted from that time's zero, so the
//! samples a processor makes do not depend on where blocks start. One whose parameters do not
//! change is set once.
//!
//! The linear effects follow FFmpeg's lowering exactly (the same biquads, the same echoes);
//! the dynamics follow FFmpeg's detectors where its formulas are known
//! (`acompressor`, `agate`), and are Kerf's own where they are not
//! (the limiter, the de-esser, the denoiser), with the parameters they are lowered with.

mod biquad;
mod denoise;
mod dynamics;
mod echo;

use crate::curve::number;
use crate::{time_of, CONTROL};
use kerf_model::{Catalog, Param, Time, Value};

/// The kinds of effect the catalog has for sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Eq3,
    Eq,
    Limiter,
    Compressor,
    Gate,
    Deesser,
    Denoise,
    Delay,
    Reverb,
}

impl Kind {
    pub(crate) fn of(fx: &str) -> Option<Self> {
        Some(match fx {
            "audio.eq3" => Self::Eq3,
            "audio.eq" => Self::Eq,
            "audio.limiter" => Self::Limiter,
            "audio.compressor" => Self::Compressor,
            "audio.gate" => Self::Gate,
            "audio.deesser" => Self::Deesser,
            "audio.denoise" => Self::Denoise,
            "audio.delay" => Self::Delay,
            "audio.reverb" => Self::Reverb,
            _ => return None,
        })
    }

    fn fx(self) -> &'static str {
        match self {
            Self::Eq3 => "audio.eq3",
            Self::Eq => "audio.eq",
            Self::Limiter => "audio.limiter",
            Self::Compressor => "audio.compressor",
            Self::Gate => "audio.gate",
            Self::Deesser => "audio.deesser",
            Self::Denoise => "audio.denoise",
            Self::Delay => "audio.delay",
            Self::Reverb => "audio.reverb",
        }
    }

    /// Its parameters, in the order its processor reads them.
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Eq3 => &["low", "mid", "high"],
            Self::Eq => &["lowcut_hz", "presence_db"],
            Self::Limiter => &["limit_db", "release_ms"],
            Self::Compressor => &[
                "threshold_db",
                "ratio",
                "attack_ms",
                "release_ms",
                "makeup_db",
            ],
            Self::Gate => &["threshold_db", "ratio", "attack_ms", "release_ms"],
            Self::Deesser => &["amount"],
            Self::Denoise => &["reduction_db", "noise_db"],
            Self::Delay => &["time_ms", "feedback", "mix"],
            Self::Reverb => &["size", "mix"],
        }
    }
}

/// An effect as the model gives it, its parameters filled in from the catalog.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EffectPlan {
    kind: Kind,
    params: Vec<Param>,
}

impl EffectPlan {
    /// `effect` as a plan; `None` for one that is not a sound effect.
    pub(crate) fn lower(catalog: &Catalog, effect: &kerf_model::Effect) -> Option<Self> {
        let kind = Kind::of(effect.fx.as_str())?;
        let params = kind
            .names()
            .iter()
            .map(|name| {
                effect.params.get(*name).cloned().unwrap_or_else(|| {
                    Param::Static(
                        catalog
                            .fx(kind.fx())
                            .and_then(|fx| fx.find(name))
                            .map_or(Value::Number(0.0), |def| def.default.clone()),
                    )
                })
            })
            .collect();
        Some(Self { kind, params })
    }

    /// The value of each parameter at `at`; 0 for one that is not a number (an expression that
    /// divides by nought), which each effect then keeps inside its range.
    fn values(&self, at: Time, into: &mut Vec<f64>) {
        into.clear();
        into.extend(
            self.params
                .iter()
                .map(|param| finite(number(param, at, 0.0))),
        );
    }

    /// Whether parameter `index` is one number all through, and that number.
    fn fixed(&self, index: usize) -> Option<f64> {
        match &self.params[index] {
            Param::Static(value) => Some(value.as_number().unwrap_or(0.0)),
            param if !param.varies() => Some(number(param, Time::ZERO, 0.0)),
            _ => None,
        }
    }
}

/// What runs an effect on stereo samples. Its output is [`Processor::latency`] samples behind
/// its input; whatever holds it reads that much further ahead.
trait Processor: Send {
    /// Take the parameters' values (in [`Kind::names`] order) from here on.
    fn set(&mut self, values: &[f64]);
    /// How many samples its output is behind its input.
    fn latency(&self) -> usize {
        0
    }
    /// Run on interleaved stereo frames, in place.
    fn run(&mut self, frames: &mut [f32]);
}

fn processor(plan: &EffectPlan) -> Box<dyn Processor> {
    match plan.kind {
        Kind::Eq3 => Box::new(biquad::Eq3::new([
            plan.fixed(0) != Some(0.0),
            plan.fixed(1) != Some(0.0),
            plan.fixed(2) != Some(0.0),
        ])),
        Kind::Eq => Box::new(biquad::ChannelEq::new([
            plan.fixed(0).is_none_or(|lowcut| lowcut > 0.0),
            plan.fixed(1) != Some(0.0),
        ])),
        Kind::Limiter => Box::new(dynamics::Limiter::new()),
        Kind::Compressor => Box::new(dynamics::Compressor::default()),
        Kind::Gate => Box::new(dynamics::Gate::default()),
        Kind::Deesser => Box::new(dynamics::Deesser::new(plan.fixed(0) != Some(0.0))),
        Kind::Denoise => Box::new(denoise::Denoise::new()),
        Kind::Delay => Box::new(echo::Echo::delay()),
        Kind::Reverb => Box::new(echo::Echo::reverb()),
    }
}

/// An effect running, its parameters read at times counted from `origin`.
pub(crate) struct Effect {
    plan: EffectPlan,
    origin: Time,
    /// The sample of `origin`, which parameters are read again every CONTROL samples from.
    zero: i64,
    varies: bool,
    /// The values last set, once they are.
    set: bool,
    values: Vec<f64>,
    /// The values read at the latest control point, held so that reading them allocates
    /// nothing.
    read: Vec<f64>,
    processor: Box<dyn Processor>,
}

impl Effect {
    /// `plan` running, its parameters keyed to times counted from sample `origin`'s time.
    pub(crate) fn new(plan: &EffectPlan, origin: Time) -> Self {
        let count = plan.params.len();
        Self {
            varies: plan.params.iter().any(Param::varies),
            processor: processor(plan),
            plan: plan.clone(),
            origin,
            zero: crate::sample_of(origin),
            set: false,
            values: Vec::with_capacity(count),
            read: Vec::with_capacity(count),
        }
    }

    pub(crate) fn latency(&self) -> usize {
        self.processor.latency()
    }

    /// Run on interleaved stereo `frames`, the first of which is sample `at` of the sequence.
    pub(crate) fn run(&mut self, frames: &mut [f32], at: i64) {
        if !self.varies {
            if !self.set {
                self.plan.values(Time::ZERO, &mut self.values);
                self.processor.set(&self.values);
                self.set = true;
            }
            self.processor.run(frames);
            return;
        }
        let total = (frames.len() / 2) as i64;
        let mut done = 0;
        while done < total {
            let n = at + done;
            // Up to the next multiple of CONTROL counted from the origin's sample.
            let phase = (n - self.zero).rem_euclid(CONTROL);
            let until = (done + CONTROL - phase).min(total);
            if !self.set || phase == 0 {
                self.plan.values(time_of(n) - self.origin, &mut self.read);
                if !self.set || self.read != self.values {
                    self.processor.set(&self.read);
                    std::mem::swap(&mut self.read, &mut self.values);
                    self.set = true;
                }
            }
            self.processor
                .run(&mut frames[(done * 2) as usize..(until * 2) as usize]);
            done = until;
        }
    }
}

/// Effects run one after another, and how far behind their input the last one's output is.
pub(crate) struct Chain {
    effects: Vec<Effect>,
}

impl Chain {
    pub(crate) fn new(plans: &[EffectPlan], origin: Time) -> Self {
        Self {
            effects: plans.iter().map(|plan| Effect::new(plan, origin)).collect(),
        }
    }

    pub(crate) fn latency(&self) -> usize {
        self.effects.iter().map(Effect::latency).sum()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.effects.is_empty()
    }

    /// Run every effect on `frames`, whose first is sample `at` as the first effect hears it;
    /// each effect after one that delays hears it that much later.
    pub(crate) fn run(&mut self, frames: &mut [f32], at: i64) {
        let mut at = at;
        for effect in &mut self.effects {
            effect.run(frames, at);
            at -= effect.latency() as i64;
        }
    }
}

/// `value`, or 0 where it is not a finite number.
pub(crate) fn finite(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// What a filter or detector holds, flushed to nought once it has decayed 600 dB below full
/// scale, far past hearing, before it becomes subnormal and slow to compute with.
pub(crate) fn flushed(value: f64) -> f64 {
    if value.abs() < 1e-30 {
        0.0
    } else {
        value
    }
}

/// The value of a number as FFmpeg reads one Kerf writes with six decimals.
/// Written into a buffer on the stack, so that an effect whose parameters move allocates
/// nothing as it plays.
pub(crate) fn printed(value: f64) -> f64 {
    use std::fmt::Write;
    /// Room for any `f64` with six decimals: 309 digits before the point at most.
    struct Line {
        bytes: [u8; 330],
        len: usize,
    }
    impl Write for Line {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let end = self.len + text.len();
            self.bytes
                .get_mut(self.len..end)
                .ok_or(std::fmt::Error)?
                .copy_from_slice(text.as_bytes());
            self.len = end;
            Ok(())
        }
    }
    let mut line = Line {
        bytes: [0; 330],
        len: 0,
    };
    if write!(line, "{value:.6}").is_err() {
        return value;
    }
    std::str::from_utf8(&line.bytes[..line.len])
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(value)
}
