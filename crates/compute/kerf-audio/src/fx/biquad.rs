//! Second-order filters as FFmpeg's `bass`, `treble`, `equalizer`, and `highpass` make them
//! (Robert Bristow-Johnson's cookbook), run in direct form I.

use super::Processor;
use crate::RATE;

/// What a biquad shapes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Shape {
    /// `bass`: a low shelf, `gain` dB below `freq`.
    LowShelf,
    /// `treble`: a high shelf.
    HighShelf,
    /// `equalizer`: a bell around `freq`.
    Peaking,
    /// `highpass` with two poles.
    Highpass,
}

/// How a biquad's width is given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Width {
    Q(f64),
    Octaves(f64),
}

/// A biquad's coefficients, normalized by `a0`, and its state for each channel.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    /// Last two inputs and outputs of each channel.
    state: [[f64; 4]; 2],
}

impl Biquad {
    /// Take the coefficients of `shape` at `freq` Hz, `gain` dB, and `width`, keeping state.
    pub(crate) fn design(&mut self, shape: Shape, freq: f64, gain: f64, width: Width) {
        let w0 = 2.0 * std::f64::consts::PI * freq / f64::from(RATE);
        let (sin, cos) = w0.sin_cos();
        let a = 10f64.powf(gain / 40.0);
        let alpha = match width {
            Width::Q(q) => sin / (2.0 * q),
            Width::Octaves(bw) => sin * ((2f64.ln() / 2.0) * bw * w0 / sin).sinh(),
        };
        let root = a.sqrt();
        let (b0, b1, b2, a0, a1, a2) = match shape {
            Shape::LowShelf => (
                a * ((a + 1.0) - (a - 1.0) * cos + 2.0 * root * alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - 2.0 * root * alpha),
                (a + 1.0) + (a - 1.0) * cos + 2.0 * root * alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - 2.0 * root * alpha,
            ),
            Shape::HighShelf => (
                a * ((a + 1.0) + (a - 1.0) * cos + 2.0 * root * alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - 2.0 * root * alpha),
                (a + 1.0) - (a - 1.0) * cos + 2.0 * root * alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - 2.0 * root * alpha,
            ),
            Shape::Peaking => (
                1.0 + alpha * a,
                -2.0 * cos,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos,
                1.0 - alpha / a,
            ),
            Shape::Highpass => (
                (1.0 + cos) / 2.0,
                -(1.0 + cos),
                (1.0 + cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
        };
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = a1 / a0;
        self.a2 = a2 / a0;
    }

    /// One sample of channel `channel` through the filter. What it holds back is flushed to
    /// nought once it decays past hearing ([`super::flushed`]), so silence stays cheap.
    pub(crate) fn tick(&mut self, channel: usize, x: f64) -> f64 {
        let [x1, x2, y1, y2] = self.state[channel];
        let y = super::flushed(
            self.b0 * x + self.b1 * x1 + self.b2 * x2 - self.a1 * y1 - self.a2 * y2,
        );
        self.state[channel] = [x, x1, y, y1];
        y
    }

    /// Forget what it has heard.
    fn reset(&mut self) {
        self.state = [[0.0; 4]; 2];
    }

    pub(crate) fn run(&mut self, frames: &mut [f32]) {
        for frame in frames.as_chunks_mut::<2>().0 {
            for (channel, sample) in frame.iter_mut().enumerate() {
                *sample = self.tick(channel, f64::from(*sample)) as f32;
            }
        }
    }
}

/// `audio.eq3`: a low shelf at 250 Hz, a bell an octave wide at 1 kHz, a high shelf at 4 kHz.
/// A band whose gain is 0 all through is left out, as FFmpeg's lowering leaves it out.
pub(crate) struct Eq3 {
    bands: [Option<Biquad>; 3],
}

impl Eq3 {
    pub(crate) fn new(active: [bool; 3]) -> Self {
        Self {
            bands: active.map(|on| on.then(Biquad::default)),
        }
    }
}

impl Processor for Eq3 {
    fn set(&mut self, values: &[f64]) {
        // FFmpeg's `bass` and `treble` at their width of 0.5 "Q": FFmpeg 9 designs a shelf with
        // √2 times the Q it is given (measured: its impulse responses at widths 0.3 to 2 are
        // RBJ shelves at Q = √2·w to the last bit).
        let shelf = Width::Q(0.5 * std::f64::consts::SQRT_2);
        let designs = [
            (Shape::LowShelf, 250.0, shelf),
            (Shape::Peaking, 1000.0, Width::Octaves(1.0)),
            (Shape::HighShelf, 4000.0, shelf),
        ];
        for ((band, (shape, freq, width)), gain) in self.bands.iter_mut().zip(designs).zip(values) {
            if let Some(band) = band {
                band.design(shape, freq, *gain, width);
            }
        }
    }

    fn run(&mut self, frames: &mut [f32]) {
        for band in self.bands.iter_mut().flatten() {
            band.run(frames);
        }
    }
}

/// `audio.eq`: a low cut (`highpass`, Q 0.707) and a presence bell at 3 kHz, Q 1. The low cut is
/// off at 0 Hz.
pub(crate) struct ChannelEq {
    lowcut: Option<Biquad>,
    presence: Option<Biquad>,
    /// Whether the low cut is on now.
    cutting: bool,
}

impl ChannelEq {
    pub(crate) fn new([lowcut, presence]: [bool; 2]) -> Self {
        Self {
            lowcut: lowcut.then(Biquad::default),
            presence: presence.then(Biquad::default),
            cutting: false,
        }
    }
}

impl Processor for ChannelEq {
    fn set(&mut self, values: &[f64]) {
        let (lowcut, presence) = (values[0], values[1]);
        let cutting = lowcut > 0.0;
        if let Some(filter) = &mut self.lowcut {
            // A low cut turned back on starts afresh, as one put in the chain then would,
            // not from what it held when it was turned off.
            if cutting && !self.cutting {
                filter.reset();
            }
            if cutting {
                filter.design(Shape::Highpass, lowcut, 0.0, Width::Q(0.707));
            }
        }
        self.cutting = cutting;
        if let Some(filter) = &mut self.presence {
            filter.design(Shape::Peaking, 3000.0, presence, Width::Q(1.0));
        }
    }

    fn run(&mut self, frames: &mut [f32]) {
        if let Some(filter) = &mut self.lowcut
            && self.cutting
        {
            filter.run(frames);
        }
        if let Some(filter) = &mut self.presence {
            filter.run(frames);
        }
    }
}
