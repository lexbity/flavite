// `unsafe_code` is denied crate-wide; the single scoped exception is the
// `os_win` module (Windows filesystem primitives, windows-support spec
// Slice 1), which carries its own `#[allow(unsafe_code)]` and a SAFETY
// comment per block. Everything else stays unsafe-free.
#![deny(unsafe_code)]

//! Tier 1 — durability-critical. `Fs` trait, `atomic_write`, watcher wrapper,
//! path safety; `FaultFs` behind the `fault` cargo feature (§4.1, §10.6).
//!
//! # Crash models (§10.6.1)
//!
//! [`MemFs`] has separate volatile and durable state for both file bytes and
//! directory entries. `FaultFs` (behind the `fault` feature) wraps any [`Fs`]
//! with scriptable fault injection at modeled operation boundaries, supporting
//! both **ProcessCrash** (retain volatile state) and **PowerLoss** (revert to
//! durable state) models.

pub mod atomic;
pub mod fs;
// The lock module's Windows arm calls LockFileEx (unsafe); every other
// module in the crate stays unsafe-free under the crate-level deny.
#[allow(unsafe_code)]
pub mod lock;
pub mod mem;
pub mod os;
pub mod path;
pub mod watch;

#[cfg(feature = "fault")]
pub mod fault;

#[cfg(test)]
mod proptests;

pub use atomic::{
    CleanupReport, atomic_write, cleanup_orphan_temps, list_orphan_temps, read_prior_bytes,
};
pub use fs::{
    DirEntry, DisplacedObject, Fs, FsError, Metadata, Result, RetainedReplaceOutcome,
    RetainedReplaceRequest, hash_file,
};
pub use lock::{FileLock, LockError};
pub use mem::MemFs;
pub use os::OsFs;
pub use path::{fold_path_key, has_non_normal_components, lexical_canonicalize};

#[cfg(feature = "fault")]
pub use fault::{
    CrashMode, FaultBoundary, FaultContext, FaultFs, FaultKind, FaultPoint, FaultScript,
    PlannedFault, TraceEntry, TraceOutcome,
};
