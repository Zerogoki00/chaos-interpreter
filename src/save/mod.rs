//! Versioned portable save/load snapshots (`schema_version = 1`).
//!
//! Captures and restores the full logical gameplay VM state (loaded chapter root paths & instance
//! IDs, foreground and worker stacks, waits, frame locals), variables (`$` scenario + `#` common +
//! RNG seed), engine `SystemState`, backlog, and scene objects (including transforms, pivots,
//! smoothing, tweens, transitions, choices, windows, fonts, sounds, movies, and inline compressed
//! `SCREEN`/`VIDEO`/`UserFile` surfaces).
//!
//! Live restoration (`Snapshot::restore`) is transactional: the entire restored VM, scene,
//! backlog, and scenario variable table are validated and reconstructed before mutating the
//! running VM, preserving live `#` common variables and global `ReadTextMap` progress while
//! leaving the VM untouched on any error.

mod capture;
mod codec;
mod restore;
mod scene;
mod schema;
#[cfg(test)]
mod tests;

pub use codec::GuestBytes;
pub use schema::*;

/// Current portable snapshot schema version.
pub const SCHEMA_VERSION: u32 = 1;
