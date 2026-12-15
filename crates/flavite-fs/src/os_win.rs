//! Windows filesystem primitives for `OsFs` (windows-support spec, Slice 1;
//! decisions D-3 file identity, D-5 step 1 directory flush).
//!
//! This is the only module in the crate allowed `unsafe_code`: every Win32
//! call requires it, and each block carries its SAFETY argument. Patterns
//! mirror the already-reviewed probes in `xtask/src/spike_s3_fs.rs`
//! (`native_identity`, `fsync_dir_once`) so the probe evidence and the
//! production implementation stay directly comparable.

use std::io;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FlushFileBuffers, GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW,
};

use crate::fs::{FsError, Result};

/// `OPEN_EXISTING` creation disposition (windows-sys spells the named
/// constant only in some feature sets; the probe uses the literal too).
const OPEN_EXISTING: u32 = 3;
/// Win32 error for a missing path (`ERROR_FILE_NOT_FOUND`).
const ERROR_FILE_NOT_FOUND: i32 = 2;

/// RAII owner for a Win32 handle: closing is unconditional on drop, including
/// early returns inside the calls below.
struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `HandleGuard` is only constructed from a successful
        // `CreateFileW` (never `INVALID_HANDLE_VALUE`), is never cloned,
        // and is not sent across threads by the callers in this module.
        unsafe {
            _ = CloseHandle(self.0);
        }
    }
}

/// Encode `path` as a NUL-terminated UTF-16 buffer. Returns `None` when the
/// path contains an embedded NUL unit, which no Win32 path API can express
/// (callers surface this as `InvalidPath`, never truncate silently).
fn wide_path(path: &Path) -> Option<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

/// Open `path` (file or directory) with `FILE_FLAG_BACKUP_SEMANTICS` so
/// directories are openable, sharing read/write/delete so identity and
/// flush probes never fail merely because another handle is open.
fn open(path: &Path, access: u32) -> io::Result<HandleGuard> {
    let wide = wide_path(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains an embedded NUL: {}", path.display()),
        )
    })?;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the remaining
    // arguments are scalar constants / null pointers per the Win32 contract.
    // A non-null return that is not INVALID_HANDLE_VALUE is an owned handle,
    // transferred to `HandleGuard` which closes it exactly once.
    let handle: HANDLE = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(HandleGuard(handle))
    }
}

/// Fallible file identity: `(volume serial number, file index)` from
/// `GetFileInformationByHandle`. Opening follows symlinks, matching the
/// `Fs::metadata` identity contract ("a symlink alias to the same file
/// reports an identical pair", fs.rs).
pub(super) fn try_file_identity(path: &Path) -> io::Result<(u64, u64)> {
    let guard = open(path, FILE_READ_ATTRIBUTES)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `guard` holds a valid handle; `info` is a fully initialized,
    // writable struct that outlives the call.
    let ok = unsafe { GetFileInformationByHandle(guard.0, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// Infallible identity for `OsFs::metadata`: on any Win32 failure return
/// `(0, 0)` **and warn loudly** — a silent `(0, 0)` would collide every
/// vault's registry root key (spec D-3), which must be observable.
pub(super) fn file_identity(path: &Path) -> (u64, u64) {
    match try_file_identity(path) {
        Ok(identity) => identity,
        Err(error) => {
            tracing::warn!(
                target: "flavite.fs",
                event = "file_identity_failed",
                path = %path.display(),
                error = %error,
                "falling back to (0, 0) native identity; vault root keys may collide"
            );
            (0, 0)
        }
    }
}

/// Best-effort directory flush (spec D-5 step 1): open the directory and
/// `FlushFileBuffers` it. On real NTFS this is known to fail
/// (`ERROR_ACCESS_DENIED` from the probe evidence), so *every* failure past
/// a successful open maps to `FsyncUnsupported` — never fake success, never
/// a different error shape. A missing directory is `NotFound`, matching the
/// Unix arm's contract. The caller-side downgrade (Slice 3) decides what
/// `FsyncUnsupported` means on the save path; this fn stays honest.
pub(super) fn fsync_dir(path: &Path) -> Result<()> {
    let guard = match open(path, FILE_LIST_DIRECTORY) {
        Ok(guard) => guard,
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
            return Err(FsError::NotFound(path.to_path_buf()));
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
            return Err(FsError::InvalidPath(error.to_string()));
        }
        Err(error) => {
            return Err(FsError::FsyncUnsupported(format!(
                "failed to open dir {}: {error}",
                path.display()
            )));
        }
    };
    // SAFETY: `guard` holds a valid directory handle for the call duration.
    let ok = unsafe { FlushFileBuffers(guard.0) };
    if ok == 0 {
        Err(FsError::FsyncUnsupported(format!(
            "dir flush failed: {}",
            io::Error::last_os_error()
        )))
    } else {
        Ok(())
    }
}

/// Win32 codes with contract meaning for rename-replace (spec D-9).
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;

/// Classify a failed rename Win32 error into the typed `FsError` surface:
/// in-use destinations are `SharingViolation` (dest path), a missing
/// source is `NotFound` (source path), everything else is honest `Io`
/// carrying the numeric code. Pure mapping — unit-tested below on every
/// platform that compiles this module (i.e. Windows only; the behavioral
/// sharing test lives in `os_tests`, ignored until Slice 8).
fn map_rename_error(code: i32, from: &Path, to: &Path) -> FsError {
    match code {
        ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION => {
            FsError::SharingViolation(to.to_path_buf())
        }
        ERROR_FILE_NOT_FOUND => FsError::NotFound(from.to_path_buf()),
        _ => FsError::Io(format!(
            "failed to rename {} -> {}: win32 error {code}",
            from.display(),
            to.display()
        )),
    }
}

fn last_error_code() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Atomic rename-over per contract (spec D-9): `ReplaceFileW` when the
/// destination exists (atomic name swap preserving the destination's
/// identity/ACL merge), else `MoveFileExW(REPLACE_EXISTING|WRITE_THROUGH)`.
/// `ReplaceFileW` alone fails over a missing target, and a destination
/// deleted between the existence check and the call falls through to
/// `MoveFileExW` — never an error for that race.
pub(super) fn rename_replace(from: &Path, to: &Path) -> Result<()> {
    let invalid = |path: &Path| {
        FsError::InvalidPath(format!("path contains an embedded NUL: {}", path.display()))
    };
    let from_wide = wide_path(from).ok_or_else(|| invalid(from))?;
    let to_wide = wide_path(to).ok_or_else(|| invalid(to))?;

    if to.exists() {
        // SAFETY: both buffers are NUL-terminated and outlive the call;
        // flags=0 with null backup/callback is the documented
        // "replace, keep no backup" form.
        let ok = unsafe {
            ReplaceFileW(
                to_wide.as_ptr(),
                from_wide.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let code = last_error_code();
        if code != ERROR_FILE_NOT_FOUND {
            return Err(map_rename_error(code, from, to));
        }
        // Destination vanished concurrently: fall through to MoveFileExW.
    }

    // SAFETY: same buffer guarantees as above.
    let ok = unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(map_rename_error(last_error_code(), from, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_error_classification_is_typed() {
        let from = Path::new("from.md");
        let to = Path::new("to.md");
        for code in [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION] {
            assert!(
                matches!(map_rename_error(code, from, to), FsError::SharingViolation(ref p) if p == to),
                "code {code} must classify as sharing violation on the destination"
            );
        }
        assert!(matches!(
            map_rename_error(ERROR_FILE_NOT_FOUND, from, to),
            FsError::NotFound(ref p) if p == from
        ));
        assert!(matches!(
            map_rename_error(1234, from, to),
            FsError::Io(ref m) if m.contains("1234")
        ));
    }
}
