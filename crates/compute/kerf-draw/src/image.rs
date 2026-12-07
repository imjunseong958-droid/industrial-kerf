//! The working picture: premultiplied linear-light RGBA in floating point,
//! row by row, backed by the unified [`kerf_raster::FrameBuffer`].

pub use kerf_raster::{ColorEncoding, EwaParams, FrameBuffer, Image, Landing, Placement};
