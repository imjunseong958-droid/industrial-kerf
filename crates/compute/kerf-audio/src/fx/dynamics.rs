//! Effects whose gain follows the sound: the compressor, the gate and the de-esser (FFmpeg's
//! `acompressor`, `agate` and `deesser`), and Kerf's own limiter.

use super::Processor;
use crate::RATE;
use std::collections::VecDeque;

/// FFmpeg's attack and release coefficients for a time in milliseconds.
fn coefficient(ms: f64) -> f64 {
    (1.0 / (ms * f64::from(RATE) / 4000.0)).min(1.0)
}

/// The cubic Hermite through `(x0, p0)` and `(x1, p1)` with slopes `m0` and `m1`, at `x`.
fn hermite(x: f64, x0: f64, x1: f64, p0: f64, p1: f64, m0: f64, m1: f64) -> f64 {
    let width = x1 - x0;
    let t = (x - x0) / width;
    let (m0, m1) = (m0 * width, m1 * width);
    let (t2, t3) = (t * t, t * t * t);
    let ct0 = p0;
    let ct1 = m0;
    let ct2 = -3.0 * p0 - 2.0 * m0 + 3.0 * p1 - m1;
    let ct3 = 2.0 * p0 + m0 - 2.0 * p1 + m1;
    ct3 * t3 + ct2 * t2 + ct1 * t + ct0
}

/// The mean square of a stereo frame, as the detectors of FFmpeg's dynamics hear it with their
/// channels linked by their average and detection by RMS.
fn detected(left: f64, right: f64) -> f64 {
    let level = (left.abs() + right.abs()) / 2.0;
    level * level
}

/// The knee FFmpeg's compressor and gate soften their threshold over: 9 dB.
const KNEE: f64 = 2.828_43;

/// `audio.compressor`, as FFmpeg's `acompressor` with RMS detection, linked channels, and a
/// 9 dB soft knee: what rises over the threshold is brought down by the ratio.
#[derive(Default)]
pub(crate) struct Compressor {
    threshold: f64,
    ratio: f64,
    makeup: f64,
    attack: f64,
    release: f64,
    /// The detector's level, a mean square.
    slope: f64,
}

impl Processor for Compressor {
    fn set(&mut self, values: &[f64]) {
        let level = |db: f64| 10f64.powf(db / 20.0);
        self.threshold = level(super::printed(values[0].clamp(-60.0, 0.0)));
        self.ratio = super::printed(values[1].clamp(1.0, 20.0));
        self.attack = coefficient(super::printed(values[2].clamp(0.5, 500.0)));
        self.release = coefficient(super::printed(values[3].clamp(10.0, 2000.0)));
        self.makeup = level(super::printed(values[4].clamp(0.0, 24.0)));
    }

    fn run(&mut self, frames: &mut [f32]) {
        let thres = self.threshold.ln();
        let knee_start = (self.threshold / KNEE.sqrt()).ln();
        let knee_stop = (self.threshold * KNEE.sqrt()).ln();
        let lin_knee_start = self.threshold / KNEE.sqrt();
        let detect_at = lin_knee_start * lin_knee_start;
        let compressed_knee_stop = (knee_stop - thres) / self.ratio + thres;
        for frame in frames.as_chunks_mut::<2>().0 {
            let (left, right) = (f64::from(frame[0]), f64::from(frame[1]));
            let level = detected(left, right);
            let coefficient = if level > self.slope {
                self.attack
            } else {
                self.release
            };
            self.slope += (level - self.slope) * coefficient;
            let mut gain = 1.0;
            if self.slope > 0.0 && self.slope > detect_at {
                let slope = self.slope.ln() * 0.5;
                let mut out = (slope - thres) / self.ratio + thres;
                if KNEE > 1.0 && slope < knee_stop {
                    out = hermite(
                        slope,
                        knee_start,
                        knee_stop,
                        knee_start,
                        compressed_knee_stop,
                        1.0,
                        1.0 / self.ratio,
                    );
                }
                gain = (out - slope).exp();
            }
            let factor = gain * self.makeup;
            frame[0] = (left * factor) as f32;
            frame[1] = (right * factor) as f32;
        }
    }
}

/// `audio.gate`, as FFmpeg's `agate` with RMS detection, linked channels, a 9 dB soft knee, and
/// its range: what falls under the threshold is brought down by the ratio, by at most 24 dB.
#[derive(Default)]
pub(crate) struct Gate {
    threshold: f64,
    ratio: f64,
    attack: f64,
    release: f64,
    slope: f64,
}

/// How far FFmpeg's gate brings a sound down at most.
const RANGE: f64 = 0.061_25;

impl Processor for Gate {
    fn set(&mut self, values: &[f64]) {
        self.threshold = 10f64.powf(super::printed(values[0].clamp(-80.0, 0.0)) / 20.0);
        self.ratio = super::printed(values[1].clamp(1.0, 20.0));
        self.attack = coefficient(super::printed(values[2].clamp(0.5, 500.0)));
        self.release = coefficient(super::printed(values[3].clamp(10.0, 2000.0)));
    }

    fn run(&mut self, frames: &mut [f32]) {
        let threshold = self.threshold * self.threshold;
        let lin_knee_stop = threshold * KNEE.sqrt();
        let lin_knee_start = threshold / KNEE.sqrt();
        let thres = threshold.ln();
        let (knee_start, knee_stop) = (lin_knee_start.ln(), lin_knee_stop.ln());
        for frame in frames.as_chunks_mut::<2>().0 {
            let (left, right) = (f64::from(frame[0]), f64::from(frame[1]));
            let level = detected(left, right);
            let coefficient = if level > self.slope {
                self.attack
            } else {
                self.release
            };
            self.slope += (level - self.slope) * coefficient;
            let mut gain = 1.0;
            if self.slope > 0.0 && self.slope < lin_knee_stop {
                let slope = self.slope.ln();
                let mut out = (slope - thres) * self.ratio + thres;
                if KNEE > 1.0 && slope > knee_start {
                    out = hermite(
                        slope,
                        knee_start,
                        knee_stop,
                        (knee_start - thres) * self.ratio + thres,
                        knee_stop,
                        self.ratio,
                        1.0,
                    );
                }
                gain = (out - slope).exp().max(RANGE);
            }
            frame[0] = (left * gain) as f32;
            frame[1] = (right * gain) as f32;
        }
    }
}

/// How far the limiter looks ahead: 5 ms, FFmpeg's `alimiter` attack.
const LOOKAHEAD: usize = (RATE as usize) / 200;

/// `audio.limiter`: a peak limiter that looks [`LOOKAHEAD`] ahead, so no sample leaves it over
/// the limit, and that its output is that much behind its input says.
///
/// Each sample needs the gain `min(1, limit / peak)`. The gain applied is the least needed over
/// the samples ahead, averaged over the look-ahead so that it comes down along a ramp rather than
/// at once; every term of that average is a least over a window that holds the sample itself, so
/// the average is no more than what the sample needs. It comes back up with the release, as a
/// one-pole curve.
pub(crate) struct Limiter {
    limit: f64,
    release: f64,
    /// The frames that came in and have not gone out.
    delay: VecDeque<[f64; 2]>,
    /// The needed gains of the last `LOOKAHEAD + 1` frames, and the least of them by a
    /// monotonic queue of (index, gain).
    needed: VecDeque<(u64, f64)>,
    /// The least needed gains of the last `LOOKAHEAD` frames, summed for their average.
    least: VecDeque<f64>,
    sum: f64,
    gain: f64,
    count: u64,
}

impl Limiter {
    pub(crate) fn new() -> Self {
        Self {
            limit: 1.0,
            release: 1.0,
            delay: VecDeque::from(vec![[0.0; 2]; LOOKAHEAD]),
            needed: VecDeque::new(),
            least: VecDeque::from(vec![1.0; LOOKAHEAD]),
            sum: LOOKAHEAD as f64,
            gain: 1.0,
            count: 0,
        }
    }
}

impl Processor for Limiter {
    fn set(&mut self, values: &[f64]) {
        self.limit = 10f64.powf(values[0].clamp(-24.0, 0.0) / 20.0);
        let release_ms = values[1].clamp(1.0, 8000.0);
        self.release = 1.0 - (-1000.0 / (release_ms * f64::from(RATE))).exp();
    }

    fn latency(&self) -> usize {
        LOOKAHEAD
    }

    fn run(&mut self, frames: &mut [f32]) {
        for frame in frames.as_chunks_mut::<2>().0 {
            let input = [f64::from(frame[0]), f64::from(frame[1])];
            let peak = input[0].abs().max(input[1].abs());
            let need = if peak > self.limit {
                self.limit / peak
            } else {
                1.0
            };
            // The least needed gain over this frame and the LOOKAHEAD before it.
            while self.needed.back().is_some_and(|(_, gain)| *gain >= need) {
                self.needed.pop_back();
            }
            self.needed.push_back((self.count, need));
            while self
                .needed
                .front()
                .is_some_and(|(at, _)| *at + (LOOKAHEAD as u64) < self.count)
            {
                self.needed.pop_front();
            }
            self.count += 1;
            let least = self.needed.front().map_or(1.0, |(_, gain)| *gain);
            self.sum += least - self.least.pop_front().unwrap_or(1.0);
            self.least.push_back(least);
            let ramp = self.sum / LOOKAHEAD as f64;
            // Down at once along the ramp, back up at the release.
            self.gain = if ramp < self.gain {
                ramp
            } else {
                self.gain + (ramp - self.gain) * self.release
            };
            self.delay.push_back(input);
            let out = self.delay.pop_front().unwrap_or([0.0; 2]);
            let gain = self.gain.min(1.0);
            frame[0] = (out[0] * gain) as f32;
            frame[1] = (out[1] * gain) as f32;
        }
    }
}

/// `audio.deesser`: FFmpeg's `deesser` (Chris Johnson's DeEss) at its default `max` and
/// `frequency`, with `amount` as its intensity.
///
/// Each channel's sound is split by a one-pole low-pass whose rate falls as the sample is loud,
/// and what is over it is divided by a ratio that rises fast with the third difference of the
/// sound (which an `s` has much of) and falls back slowly. Every other sample goes through a
/// second, independent filter and ratio, as FFmpeg's does. At `amount` 0 nothing changes.
pub(crate) struct Deesser {
    on: bool,
    amount: f64,
    channels: [DeessChannel; 2],
}

#[derive(Clone, Copy)]
struct DeessChannel {
    s1: f64,
    s2: f64,
    s3: f64,
    ratio: [f64; 2],
    low: [f64; 2],
    flip: bool,
}

impl Deesser {
    pub(crate) fn new(on: bool) -> Self {
        Self {
            on,
            amount: 0.0,
            channels: [DeessChannel {
                s1: 0.0,
                s2: 0.0,
                s3: 0.0,
                ratio: [1.0; 2],
                low: [0.0; 2],
                flip: false,
            }; 2],
        }
    }
}

impl Processor for Deesser {
    fn set(&mut self, values: &[f64]) {
        self.amount = values[0].clamp(0.0, 1.0);
    }

    fn run(&mut self, frames: &mut [f32]) {
        if !self.on {
            return;
        }
        // FFmpeg's defaults: `m` (max) 0.5, `f` (frequency) 0.5.
        let scale = f64::from(RATE) / 44_100.0;
        let intensity = self.amount.powi(5) * (8192.0 / scale);
        let most = 1.0 / 10f64.powf((0.5 - 1.0) * 48.0 / 20.0);
        let rate = 0.5f64.powi(2) / scale;
        for frame in frames.as_chunks_mut::<2>().0 {
            for (value, channel) in frame.iter_mut().zip(&mut self.channels) {
                let mut sample = f64::from(*value);
                channel.s3 = channel.s2;
                channel.s2 = channel.s1;
                channel.s1 = sample;
                let m1 = (channel.s1 - channel.s2) * ((channel.s1 - channel.s2) / 1.3);
                let m2 = (channel.s2 - channel.s3) * ((channel.s1 - channel.s2) / 1.3);
                let sense = (m1 - m2) * ((m1 - m2) / 1.3);
                let attack = 7.0 + sense * 1024.0;
                let sense = (1.0 + intensity * intensity * sense).min(intensity);
                let recovery = 1.0 + 0.01 / sense;
                let offset = 1.0 - sample.abs();
                let side = usize::from(!channel.flip);
                let low = &mut channel.low[side];
                *low = *low * (1.0 - offset * rate) + sample * (offset * rate);
                let ratio = &mut channel.ratio[side];
                *ratio = if *ratio < sense {
                    (*ratio * attack + sense) / (attack + 1.0)
                } else {
                    1.0 + (*ratio - 1.0) / recovery
                };
                *ratio = ratio.min(most);
                sample = *low + (sample - *low) / *ratio;
                channel.flip = !channel.flip;
                *value = sample as f32;
            }
        }
    }
}
