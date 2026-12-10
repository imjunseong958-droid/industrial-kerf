//! What every reader of a `kerf-model` program shares: which sequence it reads, how its times
//! are written for FFmpeg, and the rate its sound is mixed at.

use kerf_model::time::FLICKS_PER_SECOND;
use kerf_model::{Project, Rate, Sequence, Time};

/// Output audio sample rate.
pub const SAMPLE_RATE: u32 = 48_000;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProgramError {
    #[error("{0}")]
    Invalid(String),
    #[error("{entity}: {what} cannot be rendered yet")]
    Unsupported { entity: String, what: String },
}

impl ProgramError {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_and_samples_are_exact() {
        let ntsc = Rate::FPS_23_976;
        assert_eq!(secs(ntsc.time_of(1)), "0.041708333");
        assert_eq!(secs(ntsc.time_of(24_000)), "1001");
        assert_eq!(secs(Time::ZERO), "0");
        assert_eq!(secs(-Rate::FPS_24.time_of(12)), "-0.5");
        assert_eq!(samples(ntsc.time_of(1)), 2002);
        assert_eq!(samples(Rate::FPS_24.time_of(24)), 48_000);
    }
}
