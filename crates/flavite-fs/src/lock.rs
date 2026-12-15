//! Cross-platform advisory file lock (windows-support spec Slice 2, D-4).
//!
//! This is the single locking primitive for the workspace: vault root
//! guards, UUID instance locks, and instance-running probes all go through
//! [`FileLock::try_acquire`]. The lock is held by the open file handle and
//! released by the OS when the process dies — by *any* means, including a
//! kill — so there is no stale-lock file, no PID bookkeeping, and no
//! steal-after-crash race to reason about. The lock *file* itself is an
//! empty, persistent artifact; only the held lock carries meaning.
//!
//! Platform mechanisms:
//! - Unix: `flock(LOCK_EX | LOCK_NB)` on an open fd (rustix).
//! - Windows: `LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)`
//!   over the whole file on an open handle (windows-sys).
//!
//! Windows `unsafe` is confined to this module (crate-level
//! `deny(unsafe_code)` with a module-scoped allow — see `lib.rs`).

use std::fmt;
use std::fs::OpenOptions;
use std::path::Path;

/// An exclusive advisory lock on a file, held until dropped (or process death).
#[derive(Debug)]
pub struct FileLock {
    // Held purely for the lock's lifetime; the OS releases it on close.
    _file: std::fs::File,
}

/// Why a lock acquisition failed.
#[derive(Debug)]
pub enum LockError {
    /// Another process (or another open handle) already holds the lock.
    AlreadyLocked,
    /// The lock could not be attempted (open/create or the locking syscall).
    Io(std::io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyLocked => write!(f, "file lock already held by another process"),
            Self::Io(error) => write!(f, "file lock I/O failed: {error}"),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyLocked => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for LockError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl FileLock {
    /// Try to acquire the exclusive lock on `path`, creating the file (and
    /// its parent directories) when absent.
    ///
    /// Fails immediately — never blocks — with [`LockError::AlreadyLocked`]
    /// when the lock is held. The returned lock is released on drop; the
    /// (empty) lock file remains on disk by design.
    pub fn try_acquire(path: &Path) -> Result<Self, LockError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Never truncate: the file is a lock target (possibly a legacy
            // PID-content file), only the held lock carries meaning.
            .truncate(false)
            .open(path)?;
        Self::lock_file(&file)?;
        Ok(Self { _file: file })
    }

    #[cfg(unix)]
    fn lock_file(file: &std::fs::File) -> Result<(), LockError> {
        use std::os::fd::AsFd;
        // Single rustix operation: LOCK_EX | LOCK_NB (its FlockOperation
        // enum has no combinable Exclusive/NonBlocking bitflags form).
        match rustix::fs::flock(
            file.as_fd(),
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        ) {
            Ok(()) => Ok(()),
            Err(error) => {
                let error = std::io::Error::from(error);
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    Err(LockError::AlreadyLocked)
                } else {
                    Err(LockError::Io(error))
                }
            }
        }
    }

    #[cfg(windows)]
    fn lock_file(file: &std::fs::File) -> Result<(), LockError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;
        const ERROR_LOCK_VIOLATION: i32 = 33;
        let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
        let mut overlapped = OVERLAPPED::default();
        // SAFETY: `handle` is a live, owned file handle from `OpenOptions`;
        // `overlapped` is a fully initialized (zeroed-by-default) struct that
        // outlives the call. With FAIL_IMMEDIATELY the call never blocks, so
        // the overlapped form's async-completion rules do not apply.
        let rc = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if rc != 0 {
            Ok(())
        } else {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
                Err(LockError::AlreadyLocked)
            } else {
                Err(LockError::Io(error))
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn lock_file(_file: &std::fs::File) -> Result<(), LockError> {
        Err(LockError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "advisory file locks unavailable on this platform",
        )))
    }
}
