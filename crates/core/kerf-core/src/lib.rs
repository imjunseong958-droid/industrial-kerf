//! Lightweight, dependency-minimal editing primitives.
//!
//! This crate intentionally has no ffmpeg, native runtime, or vision
//! dependencies. It is the stable boundary shared by the native engine and
//! higher-level clients for deterministic program compilation.

pub mod overlay;
pub mod preview;
pub mod program;
pub mod raster;

/// Error returned when a sequence or clip cannot be composed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ComposeError {
    #[error("{0}")]
    Invalid(String),
    #[error("{entity}: {what} cannot be drawn yet")]
    Unsupported { entity: String, what: String },
}

impl ComposeError {
    /// The clip, transition, or sequence the error is about.
    pub fn entity(&self) -> Option<&str> {
        match self {
            Self::Unsupported { entity, .. } => Some(entity),
            Self::Invalid(_) => None,
        }
    }
}
