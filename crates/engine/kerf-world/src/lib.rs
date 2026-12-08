//! A picture's foreground, resized and cropped pictures (`kerf picture`), and the procedural
//! glTF scene builder (`kerf scene`). Pure Rust with zero FFmpeg or GPU dependencies.

pub mod picture;
mod resample;
pub mod scene_glb;
