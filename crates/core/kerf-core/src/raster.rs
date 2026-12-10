//! What a clip's drawing reads of its place in a sequence: the seed its effects draw their
//! chance from.

/// The seed of a clip's effects: FNV-1a of its id, so random effects differ
/// between clips and are the same in a render, in playback, and in a
/// preview.
pub fn seed(id: &str) -> u32 {
    id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}
