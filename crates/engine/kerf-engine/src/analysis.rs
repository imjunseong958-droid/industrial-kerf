//! Readings of a project's picture and sound, solvers that fit authored scenes to them, and the
//! scene builder, re-exported from [`kerf_world`] and [`kerf_solve`].

pub use kerf_solve::{
    adjoint_fit, cage_fit, camera_track, eye, flicker, follows, homography_motion,
    interaction_report, interior_flow, loudness, placed, proxy, qc, scene_match, sensor, shows,
    stands, sync, transcription, unheard, world_frames, world_segment, world_sheet,
};
pub use kerf_world::{picture, projection, scene_glb};
