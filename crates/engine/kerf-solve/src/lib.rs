//! 4D inverse solvers (adjoint fit, cage fit, camera tracking, interior flow, world frames/segment/sheet)
//! and media/audio analysis & QC.

pub mod adjoint_fit;
pub mod cage_fit;
pub mod camera_track;
pub mod eye;
pub mod flicker;
pub mod follows;
pub use kerf_track::homography_motion;
pub mod interior_flow;
pub mod loudness;
pub mod placed;
pub mod proxy;
pub mod qc;
pub mod sensor;
pub mod shows;
pub mod stands;
pub mod sync;
pub mod transcription;
pub mod unheard;
pub mod world_cage;
pub mod world_frames;
pub mod world_segment;
pub mod world_sheet;
